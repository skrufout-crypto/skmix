//! Independent HDMI clock. The callback never waits on the mixer, retains
//! no audio pool leases and does not allocate or log on the audio thread.
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    Arc,
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SampleRate, SizedSample, Stream, StreamConfig,
};
use crossbeam_queue::ArrayQueue;
use skmix_core::{AudioFormat, AudioFrame, MediaError};

type Pair = [f32; 2];
const RATE: u32 = 48_000;
const TARGET: usize = 2_880; // 60 ms, enough for a full 25p block plus 20 ms jitter
const CAPACITY: usize = 4 * TARGET;
const FADE: f32 = 1.0 / 128.0;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdmiAudioStats {
    pub frames_buffered: usize,
    pub frames_written: u64,
    pub underruns: u64,
    pub overflows: u64,
    pub failed: bool,
}

pub(super) struct Ring {
    frames: ArrayQueue<Pair>,
    written: AtomicU64,
    underruns: AtomicU64,
    overflows: AtomicU64,
    failed: AtomicBool,
}

fn finite(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

impl Ring {
    pub fn new() -> Self {
        Self {
            frames: ArrayQueue::new(CAPACITY),
            written: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            overflows: AtomicU64::new(0),
            failed: AtomicBool::new(false),
        }
    }

    pub fn push(&self, frame: &AudioFrame) -> Result<(), MediaError> {
        if self.failed.load(Relaxed) {
            return Err(MediaError::Disconnected);
        }
        let bytes = frame
            .num_samples_per_channel
            .checked_mul(8)
            .and_then(|n| frame.buffer.as_slice().get(..n))
            .ok_or(MediaError::InvalidAudioFormat)?;
        if frame.format != AudioFormat::STEREO_48K || bytes.is_empty() {
            return Err(MediaError::InvalidAudioFormat);
        }
        let pairs = bytemuck::try_cast_slice::<_, Pair>(bytes)
            .map_err(|_| MediaError::InvalidAudioFormat)?;
        let mut overflows = 0;
        for pair in pairs {
            overflows += u64::from(self.frames.force_push(pair.map(finite)).is_some());
        }
        if overflows != 0 {
            self.overflows.fetch_add(overflows, Relaxed);
        }
        Ok(())
    }

    pub fn stats(&self) -> HdmiAudioStats {
        HdmiAudioStats {
            frames_buffered: self.frames.len(),
            frames_written: self.written.load(Relaxed),
            underruns: self.underruns.load(Relaxed),
            overflows: self.overflows.load(Relaxed),
            failed: self.failed.load(Relaxed),
        }
    }
}

#[derive(Default)]
struct Playback {
    pair: Option<(Pair, Pair)>,
    last: Pair,
    gain: f32,
    phase: f64,
    step_adjust: f64,
}

impl Playback {
    fn next(&mut self, ring: &Ring) -> Pair {
        if let Some((mut a, mut b)) = self.pair {
            // Reserve enough queued audio to ramp to zero before a failed read.
            if ring.frames.len() < 128 {
                self.gain = (self.gain - FADE).max(0.0);
            } else {
                self.gain = (self.gain + FADE).min(1.0);
            }
            #[allow(clippy::cast_possible_truncation)]
            let t = self.phase as f32;
            self.last = std::array::from_fn(|i| (a[i] + (b[i] - a[i]) * t) * self.gain);
            self.phase += 1.0 + self.step_adjust;
            while self.phase >= 1.0 {
                let Some(next) = ring.frames.pop() else {
                    ring.underruns.fetch_add(1, Relaxed);
                    self.pair = None;
                    self.gain = 0.0;
                    return self.last;
                };
                a = b;
                b = next;
                self.phase -= 1.0;
            }
            self.pair = Some((a, b));
            self.last
        } else {
            [0.; 2]
        }
    }

    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        ring: &Ring,
        out: &mut [T],
        channels: usize,
    ) {
        let n = out.len() / channels;
        let level = ring.frames.len();
        // Keep a full period plus one extra delivery available with large ALSA periods.
        let target = TARGET.max(2 * n).min(CAPACITY - 2);
        if self.pair.is_none() && level >= target {
            self.pair = ring.frames.pop().zip(ring.frames.pop());
            self.phase = 0.0;
            self.step_adjust = 0.0;
        }
        // Low-pass occupancy error; positive = gently consume more source samples.
        // Bound both the rate error (1000 ppm) and changes between callbacks.
        let error =
            i32::try_from(level).unwrap_or_default() - i32::try_from(target).unwrap_or_default();
        let wanted = (f64::from(error) * 0.000_000_5).clamp(-0.001, 0.001);
        self.step_adjust += (wanted - self.step_adjust) * 0.02;
        for dst in out.chunks_exact_mut(channels) {
            let [l, r] = self.next(ring);
            dst[0] = T::from_sample(l);
            dst[1] = T::from_sample(r);
            dst[2..].fill(T::EQUILIBRIUM);
        }
        ring.written.fetch_add(n as u64, Relaxed);
    }
}

fn build<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    cfg: &StreamConfig,
    ring: &Arc<Ring>,
) -> Result<Stream, MediaError> {
    let channels = usize::from(cfg.channels);
    let read = Arc::clone(ring);
    let errors = Arc::clone(ring);
    let mut playback = Playback::default();
    device
        .build_output_stream(
            cfg,
            move |data: &mut [T], _| playback.render(&read, data, channels),
            move |_| errors.failed.store(true, Relaxed),
            None,
        )
        .map_err(|e| MediaError::InvalidConfig(format!("HDMI audio: {e}")))
}

pub(super) fn open(name: &str) -> Result<(Stream, Arc<Ring>), MediaError> {
    let host = cpal::default_host();
    let mut devices = host
        .output_devices()
        .map_err(|_| MediaError::DeviceUnavailable)?
        .filter(|d| d.name().is_ok_and(|n| n == name));
    let device = devices.next().ok_or(MediaError::DeviceUnavailable)?;
    if devices.next().is_some() {
        return Err(MediaError::InvalidConfig(
            "ambiguous HDMI audio device".into(),
        ));
    }
    let supported = device
        .supported_output_configs()
        .map_err(|_| MediaError::DeviceUnavailable)?
        .filter(|c| {
            c.channels() >= 2 && c.min_sample_rate().0 <= RATE && c.max_sample_rate().0 >= RATE
        })
        .filter(|c| {
            matches!(
                c.sample_format(),
                SampleFormat::F32 | SampleFormat::I16 | SampleFormat::I32 | SampleFormat::U16
            )
        })
        .min_by_key(|c| (c.channels(), c.sample_format() != SampleFormat::F32))
        .ok_or(MediaError::UnsupportedFormat)?
        .with_sample_rate(SampleRate(RATE));
    let config = supported.config();
    let ring = Arc::new(Ring::new());
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, &ring),
        SampleFormat::I16 => build::<i16>(&device, &config, &ring),
        SampleFormat::I32 => build::<i32>(&device, &config, &ring),
        SampleFormat::U16 => build::<u16>(&device, &config, &ring),
        _ => Err(MediaError::UnsupportedFormat),
    }?;
    stream.play().map_err(|_| MediaError::DeviceUnavailable)?;
    Ok((stream, ring))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::{FramePool, Pts90k};
    use std::time::Instant;

    #[test]
    fn clips_front_pair_and_releases_leases_even_if_device_stalls() {
        let pool = FramePool::new("hdmi", 1, 16);
        let mut data = pool.try_acquire().unwrap();
        data.as_mut_slice().copy_from_slice(bytemuck::cast_slice(&[
            1.2_f32,
            -1.7,
            f32::NAN,
            f32::INFINITY,
        ]));
        let frame = AudioFrame::new(
            data.into_shared(),
            AudioFormat::STEREO_48K,
            2,
            Pts90k(0),
            Instant::now(),
            0,
        )
        .unwrap();
        let ring = Ring::new();
        for _ in 0..=CAPACITY / 2 {
            ring.push(&frame).unwrap();
        }
        drop(frame);
        assert_eq!(pool.stats().in_use, 0);
        assert_eq!(ring.stats().overflows, 2);
        assert_eq!(ring.frames.pop(), Some([1.0, -1.0]));
        assert_eq!(ring.frames.pop(), Some([0., 0.]));
    }

    #[test]
    fn starvation_fades_rebuffers_and_silences_unused_channels() {
        let ring = Ring::new();
        let mut player = Playback::default();
        let mut out = [1.0_f32; 480 * 8];
        player.render(&ring, &mut out, 8);
        assert!(out.iter().all(|v| v.abs() < f32::EPSILON));
        for cycle in 1..=2 {
            for _ in 0..TARGET {
                ring.frames.push([1.0, -1.0]).unwrap();
            }
            player.render(&ring, &mut out, 8);
            assert!(out[8 * 200] > 0.999 && out[8 * 200 + 1] < -0.999);
            assert!(out
                .chunks_exact(8)
                .all(|s| s[2..].iter().all(|v| v.abs() < f32::EPSILON)));
            for _ in 0..7 {
                player.render(&ring, &mut out, 8);
            }
            assert!(out.iter().all(|v| v.abs() < f32::EPSILON));
            assert_eq!(ring.stats().underruns, cycle);
        }
    }

    #[test]
    fn pll_consumes_faster_when_the_fifo_grows_and_slower_when_it_shrinks() {
        let ring = Ring::new();
        for _ in 0..TARGET + 1000 {
            ring.frames.push([0., 0.]).unwrap();
        }
        let mut p = Playback::default();
        let mut out = [0_i16; 2 * 480];
        p.render(&ring, &mut out, 2);
        assert!(p.step_adjust > 0.);
        for _ in 0..5 {
            p.render(&ring, &mut out, 2);
        }
        assert!(p.step_adjust < 0.);
        assert_eq!(ring.stats().underruns, 0);
    }
}
