//! Video depth control and click-free splicing of embedded stereo PCM.
use super::{
    abi::{Config, Counters, Playback},
    SdiStats,
};
use skmix_core::{
    AudioFormat, AudioFrame, ColorMatrix, ColorRange, FrameRate, MediaError, PixelFormat,
    VideoFrame,
};
use std::time::Instant;

const HEIGHT: usize = 1080;
const V210_ROW: usize = 5120;

pub(super) fn validate(
    video: &VideoFrame,
    audio: &AudioFrame,
    fps: FrameRate,
    v210: bool,
) -> Result<(), MediaError> {
    let f = video.format;
    if f.width != 1920
        || f.height != 1080
        || f.color_matrix != ColorMatrix::Bt709
        || f.color_range != ColorRange::Limited
        || !(f.pixel_format == PixelFormat::Uyvy422
            || (v210 && f.pixel_format == PixelFormat::V210))
        || f.source_fps
            .is_some_and(|rate| (rate - f64::from(fps.fps_num())).abs() > 0.001)
        || video.pts != audio.pts
    {
        return Err(MediaError::UnsupportedFormat);
    }
    mixer::validate_frame(video)?;
    let samples = fps.samples_per_frame_48k();
    if audio.format != AudioFormat::STEREO_48K
        || audio.num_samples_per_channel != samples
        || audio.buffer.len() < samples * 8
    {
        return Err(MediaError::InvalidAudioFormat);
    }
    Ok(())
}

// Six UYVY pixels become four little-endian v210 words. Scaling by four
// preserves BT.709 limited-range codes (16 -> 64, 235 -> 940). Direct v210
// submissions bypass the expansion and preserve all ten source bits.
fn expand_v210(src: &[u8], stride: usize, dst: &mut [u8]) {
    for (row, packed) in src.chunks_exact(stride).zip(dst.chunks_exact_mut(V210_ROW)) {
        for (samples, word) in row[..3840].chunks_exact(3).zip(packed.chunks_exact_mut(4)) {
            let code = u32::from(samples[0]) << 2
                | u32::from(samples[1]) << 12
                | u32::from(samples[2]) << 22;
            word.copy_from_slice(&code.to_le_bytes());
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
fn pcm32(src: &[u8], dst: &mut [i32]) -> u64 {
    let mut clipped = 0;
    for (bytes, sample) in src.chunks_exact(4).zip(dst) {
        let x = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let value = if x.is_finite() {
            if x.abs() > 1.0 {
                clipped += 1;
            }
            x.clamp(-1.0, 1.0)
        } else {
            clipped += 1;
            0.0
        };
        // Rust's saturating float conversion maps +1 exactly to i32::MAX.
        *sample = (value * 2_147_483_648.0) as i32;
    }
    clipped
}

// A linear envelope common to L/R guarantees convex weights even for
// correlated full-scale inputs. Both endpoints match the adjacent blocks.
#[allow(clippy::cast_possible_truncation)]
fn splice(start: &[i32], end: &[i32], target: &mut [i32]) {
    let span = i64::try_from(target.len() / 2 - 1).expect("at most 1920 pairs");
    for (n, out) in target.iter_mut().enumerate() {
        let pos = i64::try_from(n / 2).expect("at most 1920 pairs");
        *out = ((i64::from(start[n]) * (span - pos) + i64::from(end[n]) * pos) / span) as i32;
    }
}

#[derive(Clone, Copy)]
struct Picture<'a> {
    bytes: &'a [u8],
    stride: u32,
    tick: Instant,
}

impl Picture<'_> {
    fn schedule(self, port: &mut dyn Playback, samples: &[i32]) -> Result<(), MediaError> {
        let age_ns = u64::try_from(self.tick.elapsed().as_nanos()).unwrap_or(u64::MAX);
        port.schedule(self.bytes, self.stride, samples, age_ns)
    }
}

pub(super) struct Scheduler {
    pub(super) stats: SdiStats,
    target: u32,
    pcm_clock: bool,
    previous: Vec<i32>,
    blended: Vec<i32>,
    skipped: bool,
}

impl Scheduler {
    pub(super) fn new(cfg: &Config) -> Self {
        Self {
            stats: SdiStats::default(),
            target: cfg.preroll,
            pcm_clock: cfg.has_pcm_clock(),
            previous: vec![0; cfg.samples() * 2],
            blended: vec![0; cfg.samples() * 2],
            skipped: false,
        }
    }

    fn observe(&mut self, current: &Counters) {
        let s = &mut self.stats;
        s.scheduled = current.scheduled;
        s.completed = current.completed;
        s.underruns = current.underruns;
        s.hw_dropped = current.dropped;
        s.late = current.late;
        s.latency_ns = current.latency_ns;
        s.max_latency_ns = current.max_latency_ns;
        s.buffered_video = current.buffered_video;
        s.buffered_audio = current.buffered_audio;
        s.audio_samples = current.scheduled * (self.previous.len() as u64 / 2);
        // Only include steady-state post-enqueue samples. The initial ramp
        // is intentional and the final close can flush pending frames.
        if current.started != 0 {
            s.min_depth = if s.started {
                s.min_depth.min(current.buffered_video)
            } else {
                current.buffered_video
            };
            s.max_depth = s.max_depth.max(current.buffered_video);
            s.started = true;
        }
    }

    fn needs_repeat(&self, before: &Counters, age_ns: u64) -> bool {
        if before.started == 0 {
            return false;
        }
        let block = (self.previous.len() / 2) as u64;
        let pcm = u64::from(before.buffered_audio);
        if self.pcm_clock && self.target == 3 && matches!(before.buffered_video, 1 | 2) {
            // Project the remaining PCM back to the Program tick. A single
            // late GPU readback can temporarily lower the depth by one even
            // with healthy clocks. Cap the credit at one frame. Keep at least
            // 3/4 frame for DMA and restore depth before the next long tick.
            let elapsed = (age_ns.saturating_mul(48_000) / 1_000_000_000).min(block);
            if before.buffered_video == 1 && (pcm * 4 < 3 * block || elapsed * 4 < 3 * block) {
                return true;
            }
            return (pcm + elapsed) * 4 <= 7 * block;
        }
        // At the minimum preroll the final video frame may already be on
        // the wire. Use the PCM phase to correct *before* running out of DMA
        // time. Integer-depth boards report a full block and never enter it.
        let low_pcm = self.target == 2 && before.buffered_video == 1 && pcm * 3 < block;
        before.buffered_video < self.target - 1 || low_pcm
    }

    fn submit(
        &mut self,
        port: &mut dyn Playback,
        picture: Picture<'_>,
        pcm: &[i32],
    ) -> Result<(), MediaError> {
        let before = port.poll(true)?;
        self.stats.frames += 1;
        // The hardware usually consumes one frame since the last submit.
        // Control the *projected* post-submit depth. The upper dead band
        // avoids chasing the fractional phase of the completion callback.
        if before.started != 0 && before.buffered_video > self.target {
            if !self.skipped {
                self.previous.copy_from_slice(pcm);
            }
            self.skipped = true;
            self.stats.skips += 1;
            self.stats.sdi_drift_corrections += 1;
            self.observe(&before);
            return Ok(());
        }
        let age = u64::try_from(picture.tick.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let repeat = self.needs_repeat(&before, age);
        self.stats.max_submit_age_ns = self.stats.max_submit_age_ns.max(age);
        for (i, threshold) in [5_000_000, 10_000_000, 15_000_000].into_iter().enumerate() {
            self.stats.submit_age_over[i] += u64::from(age > threshold);
        }
        if self.skipped {
            // Compress two adjacent blocks into one without a hard cut.
            splice(&self.previous, pcm, &mut self.blended);
            picture.schedule(port, &self.blended)?;
            self.skipped = false;
        } else if repeat {
            // Insert a bridge from the start of this block to the end of
            // the preceding block, followed by this unmodified block.
            splice(pcm, &self.previous, &mut self.blended);
            picture.schedule(port, &self.blended)?;
            picture.schedule(port, pcm)?;
            self.stats.repeats += 1;
            self.stats.sdi_drift_corrections += 1;
        } else {
            picture.schedule(port, pcm)?;
        }
        self.previous.copy_from_slice(pcm);
        self.observe(&port.poll(false)?);
        Ok(())
    }
}

pub(super) struct Converter {
    packed: Vec<u8>,
    pcm: Vec<i32>,
}

impl Converter {
    pub(super) fn new(cfg: &Config) -> Self {
        Self {
            packed: if cfg.v210() {
                vec![0; HEIGHT * V210_ROW]
            } else {
                Vec::new()
            },
            pcm: vec![0; cfg.samples() * 2],
        }
    }

    /// The mailbox only accepts validated immutable frame pairs.
    pub(super) fn send(
        &mut self,
        port: &mut dyn Playback,
        scheduler: &mut Scheduler,
        video: &VideoFrame,
        audio: &AudioFrame,
    ) -> Result<(), MediaError> {
        let raw = &video.buffer.as_slice()[video.plane_offsets[0]..video.valid_bytes];
        let (bytes, stride) =
            if video.format.pixel_format == PixelFormat::Uyvy422 && !self.packed.is_empty() {
                expand_v210(raw, video.strides[0], &mut self.packed);
                (self.packed.as_slice(), V210_ROW)
            } else {
                (raw, video.strides[0])
            };
        scheduler.stats.clipped_samples += pcm32(audio.buffer.as_slice(), &mut self.pcm);
        let picture = Picture {
            bytes,
            stride: u32::try_from(stride).map_err(|_| MediaError::SizeOverflow)?,
            tick: video.capture_instant,
        };
        scheduler.submit(port, picture, &self.pcm)
    }
}

#[cfg(test)]
mod tests;
