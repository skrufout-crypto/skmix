//! Optional physical return path. Marker copies belong exclusively to the
//! bench. The production SDI sender always receives immutable Program leases.
use serde_json::{json, Value};
use skmix_config::{DeckLinkDuplex, InputSourceConfig, SdiPixelFormat};
use skmix_core::{
    AudioFrame, ChannelId, FramePool, FrameRate, InputReceiver, InputSender, InputStatus,
    MediaError, PixelFormat, VideoFrame, VideoInput,
};
use skmix_inputs::{DeckLinkInput, InputPools};
use std::time::Instant;

const ROW: usize = 1920 * 2;
const BYTES: usize = ROW * 1080;
const START_X: usize = 192;
const CELL: usize = 16;
const BANDS: [usize; 2] = [168, 864];
const HISTORY: usize = 256;

// 32-bit sequence and CRC-16/CCITT over a domain tag and four sequence bytes.
// One light and one dark module per bit keep the average luminance constant.
fn code(sequence: u32) -> u64 {
    let mut crc = 0xffff_u16;
    for byte in b"SKMIX".iter().copied().chain(sequence.to_be_bytes()) {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            let xor = if crc & 0x8000 == 0 { 0 } else { 0x1021 };
            crc = (crc << 1) ^ xor;
        }
    }
    (u64::from(sequence) << 16) | u64::from(crc)
}

fn stamp(bytes: &mut [u8], sequence: u32) {
    let bits = code(sequence);
    let mut stripe = [128_u8; 48 * 2 * CELL * 2];
    for (i, cell) in stripe.chunks_exact_mut(CELL * 2).enumerate() {
        let one = (bits >> (47 - i / 2)) & 1 != 0;
        let y = if one == (i % 2 == 0) { 235 } else { 16 };
        for luma in cell[1..].iter_mut().step_by(2) {
            *luma = y;
        }
    }
    for top in BANDS {
        for y in top..top + 48 {
            let offset = y * ROW + START_X * 2;
            bytes[offset..offset + stripe.len()].copy_from_slice(&stripe);
        }
    }
}

fn decode(bytes: &[u8], stride: usize, width: usize, height: usize) -> Option<u32> {
    if width < 640 || height < 360 || stride < width * 2 || bytes.len() / stride < height {
        return None;
    }
    // Sample the central region of each module, avoiding scaler ringing and
    // black-level shifts. Opposing polarities must have significant contrast.
    BANDS.into_iter().find_map(|top| {
        let sum = |module: usize| {
            let x = (START_X + module * CELL + CELL / 2) * width / 1920;
            let mut s = 0_i32;
            for dy in [14, 23, 32] {
                let y = (top + dy) * height / 1080;
                for col in x - 1..=x + 1 {
                    s += i32::from(bytes[y * stride + col * 2 + 1]);
                }
            }
            s
        };
        let mut bits = 0_u64;
        for i in 0..48 {
            let diff = sum(2 * i) - sum(2 * i + 1);
            if diff.abs() < 9 * 56 {
                return None;
            }
            bits = (bits << 1) | u64::from(diff > 0);
        }
        let sequence = u32::try_from(bits >> 16).ok()?;
        (bits == code(sequence)).then_some(sequence)
    })
}

#[derive(Default)]
struct Audio {
    blocks: u64,
    samples: u64,
    peaks: [f32; 2],
    clipped: u64,
    nonfinite: u64,
    previous: [f32; 2],
    max_edge: f32,
    edge_jumps: u64,
    max_step: f32,
    jumps: u64,
}

impl Audio {
    fn observe(&mut self, frame: &AudioFrame) {
        let data = &frame.buffer.as_slice()[..frame.num_samples_per_channel * 8];
        for (i, bytes) in data.chunks_exact(4).enumerate() {
            let channel = i % 2;
            let x = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if !x.is_finite() {
                self.nonfinite += 1;
                continue;
            }
            self.peaks[channel] = self.peaks[channel].max(x.abs());
            self.clipped += u64::from(x.abs() >= 32767.0 / 32768.0);
            if i >= 2 || self.samples > 0 {
                let step = (x - self.previous[channel]).abs();
                self.max_step = self.max_step.max(step);
                self.jumps += u64::from(step > 0.25);
                if i < 2 {
                    self.max_edge = self.max_edge.max(step);
                    self.edge_jumps += u64::from(step > 0.25);
                }
            }
            self.previous[channel] = x;
        }
        self.blocks += 1;
        self.samples += frame.num_samples_per_channel as u64;
    }

    fn report(&self) -> Value {
        json!({
            "blocks": self.blocks, "samples_per_channel": self.samples, "peak_lr": self.peaks,
            "at_full_scale": self.clipped, "nonfinite": self.nonfinite,
            "max_step": self.max_step, "steps_over_025": self.jumps,
            "max_block_edge": self.max_edge, "block_edges_over_025": self.edge_jumps
        })
    }
}

struct Delays {
    // Nearest 50 microseconds. The last bin counts latencies of 5 s or more.
    bins: Vec<u32>,
    count: u64,
    max_ms: f64,
}

impl Delays {
    fn observe(&mut self, elapsed: std::time::Duration) {
        let ms = elapsed.as_secs_f64() * 1000.0;
        self.max_ms = self.max_ms.max(ms);
        let bin = usize::try_from((elapsed.as_micros() + 25) / 50).unwrap_or(usize::MAX);
        self.bins[bin.min(100_000)] += 1;
        self.count += 1;
    }

    fn percentile(&self, rank: u64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        let mut left = (self.count * rank).div_ceil(100);
        for (i, count) in self.bins.iter().enumerate() {
            left = left.saturating_sub(u64::from(*count));
            if left == 0 {
                return Some(f64::from(u32::try_from(i).ok()?) / 20.0);
            }
        }
        None
    }
}

pub struct ReturnPath {
    input: DeckLinkInput,
    rx: InputReceiver,
    capture: InputPools,
    marked: FramePool,
    fps: FrameRate,
    input_fps: Option<f64>,
    stamps: [Option<(u32, Instant)>; HISTORY],
    marked_count: u64,
    received: u64,
    decoded: u64,
    repeats: u64,
    previous: Option<u32>,
    latency: Delays,
    audio: Audio,
    error: Option<String>,
}

impl ReturnPath {
    /// # Errors
    /// Requires a unique, free, active, physical half-duplex port.
    pub fn open(persistent_id: i64, fps: FrameRate) -> Result<Self, MediaError> {
        if DeckLinkInput::IS_MOCK {
            return Err(MediaError::DeviceUnavailable);
        }
        let mut devices = DeckLinkInput::enumerate()?
            .into_iter()
            .filter(|d| d.persistent_id == persistent_id);
        let device = devices.next().ok_or(MediaError::DeviceUnavailable)?;
        if devices.next().is_some()
            || device.mock
            || device.inactive
            || device.full_duplex
            || device.busy != Some(0)
        {
            return Err(MediaError::InvalidConfig(
                "return SDI port unavailable, ambiguous, busy or not half duplex".into(),
            ));
        }
        let capture = InputPools {
            video: FramePool::new("return-video", 4, BYTES),
            audio: FramePool::new("return-audio", 36, 1920 * 8),
        };
        let mut input = DeckLinkInput::new(
            ChannelId::ALL[0],
            capture.clone(),
            &InputSourceConfig::DeckLink {
                device_index: device.index,
                device_persistent_id: Some(persistent_id),
                duplex_mode: DeckLinkDuplex::Half,
                pixel_format: SdiPixelFormat::Uyvy8,
            },
            0,
        )?;
        let (tx, rx) = InputSender::new(32);
        let marked = FramePool::new("loopback-marker", 8, BYTES);
        input.start(tx)?;
        Ok(Self {
            input,
            rx,
            capture,
            marked,
            fps,
            input_fps: None,
            stamps: [None; HISTORY],
            marked_count: 0,
            received: 0,
            decoded: 0,
            repeats: 0,
            previous: None,
            latency: Delays {
                bins: vec![0; 100_001],
                count: 0,
                max_ms: 0.0,
            },
            audio: Audio::default(),
            error: None,
        })
    }

    /// # Errors
    /// Requires an intact 1080p UYVY frame and a free bench-only lease.
    pub fn mark(&mut self, frame: &mut VideoFrame) -> Result<(), MediaError> {
        if frame.format.pixel_format != PixelFormat::Uyvy422
            || frame.format.width != 1920
            || frame.format.height != 1080
        {
            return Err(MediaError::UnsupportedFormat);
        }
        mixer::validate_frame(frame)?;
        let mut lease = self.marked.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let source = &frame.buffer.as_slice()[frame.plane_offsets[0]..frame.valid_bytes];
        let stride = frame.strides[0];
        let dst = lease.as_mut_slice();
        if stride == ROW {
            dst.copy_from_slice(&source[..BYTES]);
        } else {
            for (row, src) in dst.chunks_exact_mut(ROW).zip(source.chunks_exact(stride)) {
                row.copy_from_slice(&src[..ROW]);
            }
        }
        let id = u32::try_from(frame.sequence).map_err(|_| MediaError::SizeOverflow)?;
        stamp(dst, id);
        self.stamps[id as usize % HISTORY] = Some((id, frame.capture_instant));
        self.marked_count += 1;
        frame.buffer = lease.into_shared();
        frame.strides = [ROW, 0, 0];
        frame.plane_offsets = [0; 3];
        frame.valid_bytes = BYTES;
        Ok(())
    }

    fn observe(&mut self, frame: &VideoFrame) {
        self.received += 1;
        self.input_fps = frame.format.source_fps;
        let data = &frame.buffer.as_slice()[frame.plane_offsets[0]..frame.valid_bytes];
        let Some(id) = decode(
            data,
            frame.strides[0],
            frame.format.width as usize,
            frame.format.height as usize,
        ) else {
            return;
        };
        self.decoded += 1;
        if self.previous == Some(id) {
            self.repeats += 1;
            return;
        }
        let Some((sent, origin)) = self.stamps[id as usize % HISTORY] else {
            return;
        };
        if sent != id {
            return;
        }
        if let Some(elapsed) = frame.capture_instant.checked_duration_since(origin) {
            self.latency.observe(elapsed);
            self.previous = Some(id);
            self.stamps[id as usize % HISTORY] = None;
        }
    }

    pub fn poll(&mut self) {
        if let Some(frame) = self.rx.video.take() {
            self.observe(&frame);
        }
        while let Ok(block) = self.rx.audio.try_recv() {
            if self.latency.count > 0 {
                self.audio.observe(&block);
            }
        }
        if let InputStatus::Error(message) = self.rx.status() {
            self.error = Some(message);
        }
    }

    #[must_use]
    pub fn report(&self) -> Value {
        let driver = self.input.stats();
        let slot = self.rx.video.stats();
        let fps = f64::from(self.fps.fps_num());
        let p50 = self.latency.percentile(50);
        let p99 = self.latency.percentile(99);
        let max = (self.latency.count > 0).then_some(self.latency.max_ms);
        json!({
            "project_fps": self.fps.fps_num(), "input_fps": self.input_fps,
            "marked": self.marked_count, "received": self.received, "decoded": self.decoded,
            "matched": self.latency.count, "repeated_markers": self.repeats,
            "p50_ms": p50, "p99_ms": p99, "max_ms": max,
            "p50_frames": p50.map(|x| x * fps / 1000.0),
            "p99_frames": p99.map(|x| x * fps / 1000.0),
            "max_frames": max.map(|x| x * fps / 1000.0),
            "audio_after_lock": self.audio.report(),
            "overwritten": slot.overwritten_drops, "audio_drops": self.rx.audio_drops(),
            "callbacks": driver.callbacks, "no_signal": driver.no_signal, "video_gaps": driver.video_gaps,
            "rejected": driver.rejected, "audio_errors": driver.audio_errors, "error": self.error,
        })
    }

    /// # Errors
    /// Capture worker termination failed or it reported a driver error.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.poll();
        self.input.stop()?;
        self.poll();
        if let Some(error) = &self.error {
            return Err(MediaError::Fatal(error.clone()));
        }
        Ok(())
    }

    #[must_use]
    pub fn in_use(&self) -> usize {
        self.capture.video.stats().in_use
            + self.capture.audio.stats().in_use
            + self.marked.stats().in_use
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_survives_level_change_and_an_overlay_but_rejects_bad_crc() {
        let mut pixels = vec![128; BYTES];
        let id = 0xdead_beef;
        stamp(&mut pixels, id);
        pixels[..ROW * 540].fill(40);
        for y in pixels[1..].iter_mut().step_by(2) {
            *y = 24 + *y / 2;
        }
        assert_eq!(decode(&pixels, ROW, 1920, 1080), Some(id));
        for y in BANDS[1]..BANDS[1] + 48 {
            let line = &mut pixels[y * ROW + START_X * 2..];
            for i in 0..CELL * 2 {
                line.swap(i, i + CELL * 2);
            }
        }
        assert_eq!(decode(&pixels, ROW, 1920, 1080), None);
    }
}
