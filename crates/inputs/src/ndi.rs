//! NDI reception. Source names use the exact form returned by the finder.
use std::{
    ffi::CString,
    path::PathBuf,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};

use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, InputSender, InputStatus, MediaError, Pts90k,
    ReconnectBackoff, VideoFormat, VideoFrame, VideoInput, BUFFER_ALIGNMENT, SIGNAL_LOSS_TIMEOUT,
};

pub use crate::ffi::ndi::{NdiFinder, NdiLifecycle};
use crate::{
    ffi::ndi::{Frame, NdiReceiver, Planes, Runtime},
    worker::{StopToken, Worker},
    InputPools,
};

#[derive(Default)]
struct Counters {
    channels: AtomicU32,
    video_drops: AtomicU64,
    audio_drops: AtomicU64,
}

pub struct NdiInput {
    worker: Worker,
    pools: InputPools,
    source_name: String,
    low: bool,
    pair: u8,
    runtime: Option<PathBuf>,
    // Keep process-wide SDK initialization separate from stopping reception.
    // The last adapter/finder releases it when the object itself is dropped.
    runtime_hold: Option<Runtime>,
    still: bool,
    counters: Arc<Counters>,
}

impl NdiInput {
    #[must_use]
    pub fn new(
        id: ChannelId,
        pools: InputPools,
        source_name: String,
        allow_low_bandwidth: bool,
        audio_channel_pair: u8,
    ) -> Self {
        Self {
            worker: Worker::new(id),
            pools,
            source_name,
            low: allow_low_bandwidth,
            pair: audio_channel_pair,
            runtime: None,
            runtime_hold: None,
            still: false,
            counters: Arc::default(),
        }
    }

    /// Select a trusted NDI runtime by absolute file path.
    #[must_use]
    pub fn with_runtime_path(mut self, path: PathBuf) -> Self {
        self.runtime = Some(path);
        self
    }

    /// Opt in for still-image senders that publish only changes. After the
    /// first picture, live audio can maintain the connection. No frames
    /// are repeated or synthesized and the video slot keeps its original age.
    #[must_use]
    pub fn with_still_source(mut self, enabled: bool) -> Self {
        self.still = enabled;
        self
    }

    /// Video frames dropped by the SDK. Pool and slot drops are separate.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.counters.video_drops.load(Relaxed)
    }

    #[must_use]
    pub fn dropped_audio_frames(&self) -> u64 {
        self.counters.audio_drops.load(Relaxed)
    }

    #[must_use]
    pub fn audio_channels(&self) -> u32 {
        self.counters.channels.load(Relaxed)
    }
}

impl VideoInput for NdiInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        if self.pair > 7 || self.source_name.trim().is_empty() {
            return Err(MediaError::InvalidConfig(
                "invalid NDI name or audio pair".into(),
            ));
        }
        let name = CString::new(self.source_name.as_str())
            .map_err(|_| MediaError::InvalidConfig("invalid NDI name".into()))?;
        let runtime = Runtime::load(self.runtime.as_deref()).inspect_err(|error| {
            sender.set_status(InputStatus::Error(error.to_string()));
        })?;
        let low = self.low;
        let pair = self.pair;
        let still = self.still;
        self.runtime_hold = Some(runtime.clone());
        let pools = self.pools.clone();
        let counters = Arc::clone(&self.counters);
        self.worker.start(sender, move |tx, stop| {
            let mut receiver = NdiReceiver::new(runtime, name, low)?;
            let mut stream = Stream::new(&pools, &tx, &counters, pair);
            stream.run(&mut receiver, &stop, still)
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

// Convert absolute 100-ns boundaries before differencing to avoid rounding drift.
// Both tracks share the first valid sender epoch. A restarted sender may reset it.
#[derive(Default)]
struct Track {
    raw: Option<i64>,
    last: Option<i64>,
    step: i64,
    sequence: u64,
}

impl Track {
    fn stamp(&mut self, time: Option<i64>, origin: &mut Option<i64>, step: i64) -> Pts90k {
        let raw = time.map(|v| v / 1000 * 9 + (v % 1000) * 9 / 1000);
        let pts = match self.last {
            None => raw.map_or(0, |v| (v - *origin.get_or_insert(v)).clamp(0, 90_000)),
            Some(last) => {
                let delta = raw
                    .zip(self.raw)
                    .map(|(v, prev)| v - prev)
                    .filter(|&d| (1..=180_000).contains(&d))
                    .unwrap_or(self.step);
                last.saturating_add(delta)
            }
        };
        self.raw = raw;
        self.last = Some(pts);
        self.step = step.max(1);
        Pts90k(pts)
    }
}

struct Stream<'a> {
    pools: &'a InputPools,
    tx: &'a InputSender,
    counters: &'a Counters,
    pair: u8,
    origin: Option<i64>,
    video: Track,
    audio: Track,
    last_audio_pts: Option<i64>,
    format: Option<VideoFormat>,
    converter: Resampler,
}

impl<'a> Stream<'a> {
    fn new(pools: &'a InputPools, tx: &'a InputSender, counters: &'a Counters, pair: u8) -> Self {
        counters.channels.store(0, Relaxed);
        counters.audio_drops.store(0, Relaxed);
        counters.video_drops.store(0, Relaxed);
        Self {
            pools,
            tx,
            counters,
            pair,
            origin: None,
            video: Track::default(),
            audio: Track::default(),
            last_audio_pts: None,
            format: None,
            converter: Resampler::default(),
        }
    }

    fn run(
        &mut self,
        receiver: &mut NdiReceiver,
        stop: &StopToken,
        still: bool,
    ) -> Result<(), MediaError> {
        let mut last_signal = Instant::now();
        let mut published = None;
        let mut retry = ReconnectBackoff::default();
        let mut next_retry = None;
        while !stop.is_stopped() {
            let mut failed = false;
            match receiver.capture() {
                Frame::Video(frame) => {
                    let now = Instant::now();
                    last_signal = now;
                    next_retry = None;
                    retry.reset();
                    let pts = self
                        .video
                        .stamp(frame.time(), &mut self.origin, frame.step());
                    let sequence = self.video.sequence;
                    self.video.sequence += 1;
                    if let Some(mut data) = self.pools.video.try_acquire() {
                        let format = frame.copy(&mut data)?;
                        drop(frame);
                        // The SDK may deliver several buffered pictures in a
                        // burst. Bound catch-up at 250 fps after freeing the
                        // native frame, without changing its capture time or PTS.
                        if let Some(last) = published {
                            if !stop.wait_precise(last + Duration::from_millis(4)) {
                                break;
                            }
                        }
                        if self.format != Some(format) {
                            self.format = Some(format);
                            self.tx.set_status(InputStatus::Active { format });
                        }
                        self.tx.push_video(VideoFrame::new(
                            data.into_shared(),
                            format,
                            BUFFER_ALIGNMENT,
                            pts,
                            now,
                            sequence,
                        )?);
                        published = Some(Instant::now());
                    }
                }
                Frame::Audio(frame) => {
                    if still && self.format.is_some() {
                        last_signal = Instant::now();
                    }
                    self.send_audio(&frame.planes(self.pair)?)?;
                }
                Frame::Error => failed = true,
                Frame::Other => {}
            }
            let (video, audio) = receiver.dropped();
            self.counters.video_drops.store(video, Relaxed);
            self.counters.audio_drops.store(audio, Relaxed);
            let now = Instant::now();
            if self.format.is_none() {
                receiver.refresh(false)?;
            }
            if failed || now.duration_since(last_signal) > SIGNAL_LOSS_TIMEOUT {
                match next_retry {
                    None => {
                        self.format = None;
                        self.tx.set_status(InputStatus::SignalLost);
                        next_retry = Some(now + retry.next_delay());
                    }
                    Some(due) if now >= due => {
                        self.tx.set_status(InputStatus::Reconnecting {
                            attempt: retry.attempt(),
                        });
                        receiver.refresh(true)?;
                        next_retry = Some(now + retry.next_delay());
                    }
                    Some(_) => {}
                }
                // Continue capturing during backoff: NDI re-discovers by name
                // autonomously. A failed native handle can return immediately.
                if failed && !stop.wait_until(now + Duration::from_millis(25)) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn send_audio(&mut self, planes: &Planes<'_>) -> Result<(), MediaError> {
        let channels = planes.channels;
        if self.counters.channels.swap(channels, Relaxed) != channels
            && channels < (u32::from(self.pair) + 1) * 2
        {
            tracing::warn!(
                channels,
                requested_pair = self.pair,
                "NDI stereo pair missing, using first stereo pair or silence for mono"
            );
        }
        let now = Instant::now();
        let count = self.converter.output_count(planes);
        let mut offset = 0;
        let pts = self
            .audio
            .stamp(planes.time, &mut self.origin, ticks(count));
        while offset < count {
            let Some(mut data) = self.pools.audio.try_acquire() else {
                break;
            };
            let samples = (count - offset).min(data.len() / 8);
            if samples == 0 {
                return Err(MediaError::BufferTooSmall {
                    required: 8,
                    available: data.len(),
                });
            }
            self.converter
                .write(planes, offset, &mut data.as_mut_slice()[..samples * 8]);
            let raw_pts = pts.0.saturating_add(ticks(offset));
            let block_pts = self
                .last_audio_pts
                .map_or(raw_pts, |last| raw_pts.max(last.saturating_add(1)));
            self.last_audio_pts = Some(block_pts);
            let audio = AudioFrame::new(
                data.into_shared(),
                AudioFormat::STEREO_48K,
                samples,
                Pts90k(block_pts),
                now,
                self.audio.sequence,
            )?;
            self.audio.sequence += 1;
            match self.tx.try_push_audio(audio) {
                Err(MediaError::QueueFull) | Ok(()) => {}
                Err(error) => return Err(error),
            }
            offset += samples;
        }
        self.converter.advance(planes);
        Ok(())
    }
}

fn ticks(samples: usize) -> i64 {
    i64::try_from(samples).expect("audio frame bounded to one second") * 15 / 8
}

/// Retain the last stereo pair and the fractional clock across packet boundaries.
#[derive(Default)]
struct Resampler {
    rate: u32,
    remainder: usize,
    previous: [f32; 2],
}

impl Resampler {
    fn output_count(&mut self, planes: &Planes<'_>) -> usize {
        if self.rate != planes.rate {
            self.rate = planes.rate;
            self.remainder = 0;
            self.previous = [planes.left[0], planes.right[0]];
        }
        (self.remainder + planes.left.len() * 48_000) / self.rate as usize
    }

    fn advance(&mut self, planes: &Planes<'_>) {
        self.remainder = (self.remainder + planes.left.len() * 48_000) % self.rate as usize;
        let last = planes.left.len() - 1;
        self.previous = [planes.left[last], planes.right[last]];
    }

    fn write(&self, planes: &Planes<'_>, offset: usize, output: &mut [u8]) {
        if planes.channels == 1 {
            output.fill(0);
            return;
        }
        for (index, pair) in output.chunks_exact_mut(8).enumerate() {
            let position = (index + offset + 1) * self.rate as usize - self.remainder - 1;
            let current = position / 48_000;
            let fraction = u16::try_from(position % 48_000 + 1).expect("fraction fits u16");
            let interpolate = |values: &[f32], previous: f32| {
                if fraction == 48_000 {
                    return values[current];
                }
                let a = if current == 0 {
                    previous
                } else {
                    values[current - 1]
                };
                a + (values[current] - a) * (f32::from(fraction) / 48_000.0)
            };
            pair[..4].copy_from_slice(&interpolate(planes.left, self.previous[0]).to_le_bytes());
            pair[4..].copy_from_slice(&interpolate(planes.right, self.previous[1]).to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::FramePool;
    use tracing_subscriber::prelude::*;

    // Both tests can be the first to hit the same process-wide tracing
    // callsite. Serialize registration against the thread-local subscriber
    // change so its interest cannot be cached from the other test.
    static MISSING_PAIR_LOG: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn both_tracks_share_epoch_and_protect_against_sender_reset() {
        let mut origin = None;
        let mut video = Track::default();
        let mut audio = Track::default();
        let base = 17_973_020_180_410_172;
        assert_eq!(video.stamp(Some(base), &mut origin, 1500), Pts90k(0));
        assert_eq!(
            audio.stamp(Some(base + 100_000), &mut origin, 900),
            Pts90k(900)
        );
        assert_eq!(
            video.stamp(Some(base + 10_000_000), &mut origin, 1500),
            Pts90k(90_000)
        );
        for (i, time) in [Some(1), Some(base), None, Some(1)].into_iter().enumerate() {
            let expected = 91_500 + i64::try_from(i).unwrap() * 1500;
            assert_eq!(video.stamp(time, &mut origin, 1500), Pts90k(expected));
        }
    }

    #[test]
    fn resampling_keeps_phase_and_samples_across_packets() {
        fn convert(input: &[f32], batch: usize) -> Vec<u8> {
            let mut converter = Resampler::default();
            let mut output = Vec::new();
            for samples in input.chunks(batch) {
                let planes = Planes {
                    left: samples,
                    right: samples,
                    channels: 2,
                    rate: 44_100,
                    time: None,
                };
                let start = output.len();
                output.resize(start + converter.output_count(&planes) * 8, 0);
                converter.write(&planes, 0, &mut output[start..]);
                converter.advance(&planes);
            }
            output
        }

        let input: Vec<_> = (0_u16..44_100).map(f32::from).collect();
        let reference = convert(&input, input.len());
        assert_eq!(reference.len(), 48_000 * 8);
        assert_eq!(convert(&input, 571), reference);
    }

    #[test]
    fn stereo_interleaves_in_pool_sized_chunks_and_mono_falls_back_to_silence() {
        let _log = MISSING_PAIR_LOG.lock().unwrap();
        let pools = InputPools {
            video: FramePool::new("unused", 1, 1),
            audio: FramePool::new("stereo", 2, 16),
        };
        let (sender, receiver) = InputSender::new(2);
        let counters = Counters::default();
        let mut stream = Stream::new(&pools, &sender, &counters, 1);
        let data = [
            [0.1, 0.2, 0.3],
            [0.4, 0.5, 0.6],
            [0.25, 0.5, 0.75],
            [-0.25, -0.5, -0.75],
        ];
        let select = |channels, stamp| {
            Planes::select(channels, 1, 48_000, Some(stamp), |i| &data[i as usize])
        };
        let planes = select(4, 1_000_000);
        stream.send_audio(&planes).unwrap();
        let mut bytes = Vec::new();
        let mut stamps = Vec::new();
        for frame in receiver.audio.try_iter() {
            stamps.push(frame.pts.0);
            bytes.extend_from_slice(&frame.buffer.as_slice()[..frame.num_samples_per_channel * 8]);
        }
        let expected = [0.25_f32, -0.25, 0.5, -0.5, 0.75, -0.75]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(bytes, expected);
        assert_eq!(stamps, [0, 3]);
        stream.send_audio(&select(1, 1_000_120)).unwrap();
        for frame in receiver.audio.try_iter() {
            stamps.push(frame.pts.0);
            assert!(frame.buffer.as_slice()[..frame.num_samples_per_channel * 8]
                .iter()
                .all(|&b| b == 0));
        }
        assert_eq!(stamps, [0, 3, 4, 5]);
        assert_eq!(pools.audio.stats().in_use, 0);
        assert_eq!(pools.audio.stats().acquire_failures, 0);
    }

    #[test]
    fn missing_pair_warns_once_per_channel_count_change() {
        struct CountWarnings(Arc<AtomicU32>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountWarnings {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if event.metadata().level() == &tracing::Level::WARN {
                    self.0.fetch_add(1, Relaxed);
                }
            }
        }

        let _log = MISSING_PAIR_LOG.lock().unwrap();
        let warnings = Arc::new(AtomicU32::new(0));
        let subscriber = tracing_subscriber::registry().with(CountWarnings(Arc::clone(&warnings)));
        let _scope = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let pools = InputPools {
            video: FramePool::new("unused", 1, 1),
            audio: FramePool::new("small", 1, 8),
        };
        let (sender, receiver) = InputSender::new(1);
        let counters = Counters::default();
        let mut stream = Stream::new(&pools, &sender, &counters, 1);
        for (channels, count) in [(4, 0), (2, 1), (2, 1), (1, 2), (4, 2), (2, 3)] {
            let planes = Planes::select(channels, 1, 48_000, None, |_| &[1.]);
            stream.send_audio(&planes).unwrap();
            drop(receiver.audio.try_recv().unwrap());
            assert_eq!(warnings.load(Relaxed), count);
        }
    }
}
