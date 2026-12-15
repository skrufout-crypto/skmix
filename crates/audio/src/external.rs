//! Device lifetime is confined to a supervisor thread. Its callback only
//! converts a channel pair and publishes fixed-size packets to a bounded FIFO.
use crate::lane::{Lane, Stereo};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use crossbeam_queue::ArrayQueue;
use skmix_core::{FrameRate, MediaError, ReconnectBackoff};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const PACKET_LEN: usize = 256;

#[derive(Debug, Clone, Copy, Default)]
pub struct CpalStats {
    pub connected: bool,
    pub input_hz: u32,
    pub channels: u32,
    pub callbacks: u64,
    /// Captured sample frames, before sample-rate conversion.
    pub frames: u64,
    pub dropped_frames: u64,
    pub retries: u64,
}

#[derive(Default)]
struct Counters {
    connected: AtomicBool,
    input_hz: AtomicU32,
    channels: AtomicU32,
    callbacks: AtomicU64,
    frames: AtomicU64,
    dropped_frames: AtomicU64,
    retries: AtomicU64,
}

struct Packet {
    data: [Stereo; PACKET_LEN],
    len: usize,
}

struct StreamData {
    queue: ArrayQueue<Packet>,
    failed: AtomicBool,
}

impl StreamData {
    fn new() -> Self {
        Self {
            queue: ArrayQueue::new(128),
            failed: AtomicBool::new(false),
        }
    }

    fn capture<T: SizedSample>(&self, data: &[T], channels: usize, counters: &Counters)
    where
        f32: FromSample<T>,
    {
        for chunk in data.chunks(PACKET_LEN * channels) {
            let mut packet = Packet {
                data: [[0.0; 2]; PACKET_LEN],
                len: chunk.len() / channels,
            };
            for (dest, source) in packet.data.iter_mut().zip(chunk.chunks_exact(channels)) {
                let left = source[0].to_sample::<f32>();
                let right = source.get(1).map_or(left, |s| s.to_sample::<f32>());
                *dest = [left, right];
            }
            if let Err(lost) = self.queue.push(packet) {
                counters.dropped_frames.fetch_add(lost.len as u64, Relaxed);
            }
        }
        counters
            .frames
            .fetch_add((data.len() / channels) as u64, Relaxed);
        counters.callbacks.fetch_add(1, Relaxed);
    }
}

struct Session {
    data: Arc<StreamData>,
    lane: Lane,
}

type Pending = Arc<ArrayQueue<Session>>;

pub(crate) struct Reader {
    pending: Pending,
    data: Option<Arc<StreamData>>,
}

impl Reader {
    pub(crate) fn drain(&mut self, lane: &mut Lane) {
        // A fresh device may have an entirely different native clock. The
        // supervisor prebuilds its filter bank and never reuses old packets.
        if let Some(session) = self.pending.pop() {
            *lane = session.lane;
            self.data = Some(session.data);
        }
        if let Some(data) = &self.data {
            if data.failed.load(Relaxed) {
                lane.clear();
                self.data = None;
                return;
            }
            for _ in 0..data.queue.len() {
                if let Some(packet) = data.queue.pop() {
                    lane.push_samples(&packet.data[..packet.len]);
                }
            }
        }
    }
}

fn build<T: SizedSample>(
    device: &Device,
    config: &StreamConfig,
    stream: &Arc<StreamData>,
    counters: Arc<Counters>,
) -> Result<Stream, MediaError>
where
    f32: FromSample<T>,
{
    let packets = Arc::clone(stream);
    let fail = Arc::clone(stream);
    let channels = usize::from(config.channels);
    device
        .build_input_stream(
            config,
            move |data: &[T], _| packets.capture(data, channels, &counters),
            move |_| fail.failed.store(true, Relaxed),
            None,
        )
        .map_err(|_| MediaError::DeviceUnavailable)
}

fn open(
    fps: FrameRate,
    name: Option<&str>,
    counters: &Arc<Counters>,
    pending: &Pending,
) -> Result<(Stream, Arc<StreamData>), MediaError> {
    let host = cpal::default_host();
    let device = if let Some(name) = name {
        host.input_devices()
            .map_err(|_| MediaError::DeviceUnavailable)?
            .find(|dev| dev.name().as_deref().ok() == Some(name))
    } else {
        host.default_input_device()
    }
    .ok_or(MediaError::DeviceUnavailable)?;
    let supported = device
        .default_input_config()
        .map_err(|_| MediaError::DeviceUnavailable)?;
    let config = supported.config();
    if config.channels == 0 {
        return Err(MediaError::InvalidAudioFormat);
    }
    let lane = Lane::new(fps, config.sample_rate.0)?;
    let data = Arc::new(StreamData::new());
    let builder = match supported.sample_format() {
        SampleFormat::I8 => build::<i8>,
        SampleFormat::I16 => build::<i16>,
        SampleFormat::I32 => build::<i32>,
        SampleFormat::I64 => build::<i64>,
        SampleFormat::U8 => build::<u8>,
        SampleFormat::U16 => build::<u16>,
        SampleFormat::U32 => build::<u32>,
        SampleFormat::U64 => build::<u64>,
        SampleFormat::F32 => build::<f32>,
        SampleFormat::F64 => build::<f64>,
        _ => return Err(MediaError::UnsupportedFormat),
    };
    let stream = builder(&device, &config, &data, Arc::clone(counters))?;
    stream.play().map_err(|_| MediaError::DeviceUnavailable)?;
    counters.input_hz.store(config.sample_rate.0, Relaxed);
    counters.channels.store(u32::from(config.channels), Relaxed);
    pending.force_push(Session {
        data: Arc::clone(&data),
        lane,
    });
    Ok((stream, data))
}

fn supervise(
    fps: FrameRate,
    name: Option<&str>,
    counters: &Arc<Counters>,
    pending: &Pending,
    stop: &Receiver<()>,
) {
    let mut backoff = ReconnectBackoff::new(4);
    loop {
        let mut last_frames = counters.frames.load(Relaxed);
        if let Ok((stream, data)) = open(fps, name, counters, pending) {
            let mut last_packet = Instant::now();
            let mut stopping = false;
            while !data.failed.load(Relaxed) && last_packet.elapsed() < Duration::from_secs(2) {
                if stop.recv_timeout(Duration::from_millis(20)) != Err(RecvTimeoutError::Timeout) {
                    stopping = true;
                    break;
                }
                let frames = counters.frames.load(Relaxed);
                if frames != last_frames {
                    backoff.reset();
                    counters.connected.store(true, Relaxed);
                    last_frames = frames;
                    last_packet = Instant::now();
                }
            }
            data.failed.store(true, Relaxed);
            counters.connected.store(false, Relaxed);
            drop(stream);
            if stopping {
                break;
            }
        }
        counters.retries.fetch_add(1, Relaxed);
        if stop.recv_timeout(backoff.next_delay()) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
}

/// Enumerate device names for use with [`crate::AudioEngine::start_with_cpal`].
pub struct CpalInput {
    counters: Arc<Counters>,
    pending: Pending,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl CpalInput {
    /// # Errors
    /// Returns device unavailable if the host cannot enumerate inputs.
    pub fn devices() -> Result<Vec<String>, MediaError> {
        Ok(cpal::default_host()
            .input_devices()
            .map_err(|_| MediaError::DeviceUnavailable)?
            .filter_map(|device| device.name().ok())
            .collect())
    }

    pub(crate) fn start(fps: FrameRate, name: Option<String>) -> Result<Self, MediaError> {
        let counters = Arc::new(Counters::default());
        let pending = Arc::new(ArrayQueue::new(1));
        let events = Arc::clone(&counters);
        let devices = Arc::clone(&pending);
        let (stop, listen) = bounded(1);
        let worker = thread::Builder::new()
            .name("skmix-cpal".into())
            .spawn(move || supervise(fps, name.as_deref(), &events, &devices, &listen))?;
        Ok(Self {
            counters,
            pending,
            stop,
            worker: Some(worker),
        })
    }

    pub(crate) fn reader(&self) -> Reader {
        Reader {
            pending: Arc::clone(&self.pending),
            data: None,
        }
    }

    pub(crate) fn stats(&self) -> CpalStats {
        let c = &self.counters;
        CpalStats {
            connected: c.connected.load(Relaxed),
            input_hz: c.input_hz.load(Relaxed),
            channels: c.channels.load(Relaxed),
            callbacks: c.callbacks.load(Relaxed),
            frames: c.frames.load(Relaxed),
            dropped_frames: c.dropped_frames.load(Relaxed),
            retries: c.retries.load(Relaxed),
        }
    }

    pub(crate) fn stop(&mut self) -> Result<(), MediaError> {
        if let Some(worker) = self.worker.take() {
            let _ = self.stop.try_send(());
            worker
                .join()
                .map_err(|_| MediaError::Fatal("cpal worker panicked".into()))?;
        }
        Ok(())
    }
}

impl Drop for CpalInput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioProcessor;
    use skmix_core::{AudioSourceSelect, ControlCommand, FramePool, MasterClock, VirtualClock};

    #[test]
    fn callback_converts_mono_and_only_the_front_pair_and_counts_pressure() {
        let data = StreamData::new();
        let counters = Counters::default();
        data.capture(&[-16_384_i16; 257], 1, &counters);
        data.capture(&[0.25_f64, -0.5, 0.75, 1.0], 4, &counters);
        let first = data.queue.pop().unwrap();
        assert_eq!(first.len, 256);
        assert!(first.data.iter().flatten().all(|s| (s + 0.5).abs() < 1e-6));
        assert_eq!(data.queue.pop().unwrap().len, 1);
        let [left, right] = data.queue.pop().unwrap().data[0];
        assert!((left - 0.25).abs() < 1e-6 && (right + 0.5).abs() < 1e-6);
        assert_eq!(counters.frames.load(Relaxed), 258);
        for _ in 0..=data.queue.capacity() {
            data.capture(&[128_u8; 12], 2, &counters);
        }
        assert_eq!(counters.dropped_frames.load(Relaxed), 6);
    }

    #[test]
    fn replacing_device_changes_rate_and_discards_old_samples() {
        let fps = FrameRate::Fps50;
        let pool = FramePool::new("external", 2, 960 * 8);
        let mut processor = AudioProcessor::new(fps, pool).unwrap();
        processor.command(ControlCommand::SetAudioSource(
            AudioSourceSelect::ExternalCpal,
        ));
        let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
        let mut reader = Reader {
            pending: Arc::new(ArrayQueue::new(1)),
            data: None,
        };
        let counters = Counters::default();
        for rate in [44_100, 48_000, 96_000] {
            let data = Arc::new(StreamData::new());
            reader.pending.force_push(Session {
                data: Arc::clone(&data),
                lane: Lane::new(fps, rate).unwrap(),
            });
            let packet = vec![8192_i16; rate as usize / 50];
            for i in 0..10 {
                data.capture(&packet, 1, &counters);
                reader.drain(&mut processor.lanes[4]);
                let frame = processor.render(clock.tick(), [false; 4]).unwrap();
                if i > 3 {
                    let stats = processor.stats();
                    assert_eq!(frame.num_samples_per_channel, 960);
                    assert_eq!(stats.selected, Some(4));
                    assert_eq!(stats.inputs[4].input_hz, rate);
                    assert!((stats.inputs[4].ratio - 48_000.0 / f64::from(rate)).abs() < 0.001);
                    for rms in stats.levels.rms_dbfs {
                        assert!((rms + 12.0412).abs() < 0.002);
                    }
                }
            }
            data.capture(&packet, 1, &counters);
            data.failed.store(true, Relaxed);
            reader.drain(&mut processor.lanes[4]);
            let muted = processor.render(clock.tick(), [false; 4]).unwrap();
            assert_eq!(processor.stats().selected, None);
            assert!(muted.buffer.as_slice()[8 * crate::RAMP_SAMPLES..]
                .iter()
                .all(|&b| b == 0));
        }
    }
}
