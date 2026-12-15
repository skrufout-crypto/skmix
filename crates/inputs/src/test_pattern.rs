//! Native-resolution RGBA or 10-bit V210 test card and phase-continuous stereo tone.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ColorMatrix, ColorRange, InputSender, InputStatus,
    MediaError, PixelFormat, PooledBuffer, Pts90k, VideoFormat, VideoFrame, VideoInput,
    BUFFER_ALIGNMENT,
};

use crate::{
    worker::{StopToken, Worker},
    InputPools,
};

pub struct TestPatternInput {
    worker: Worker,
    pools: InputPools,
    pattern: Pattern,
    enabled: Option<Arc<AtomicBool>>,
}

#[derive(Clone, Copy)]
struct Pattern {
    v210: bool,
    width: u32,
    height: u32,
    fps: u32,
    tone_hz: u32,
}

impl TestPatternInput {
    #[must_use]
    pub fn new(
        id: ChannelId,
        pools: InputPools,
        width: u32,
        height: u32,
        fps: u32,
        tone_hz: u32,
    ) -> Self {
        Self {
            worker: Worker::new(id),
            enabled: None,
            pools,
            pattern: Pattern {
                v210: false,
                width,
                height,
                fps,
                tone_hz,
            },
        }
    }

    /// Use a moving, native 10-bit luma ramp with alternating chroma bars.
    /// The audio clock and source pacing are identical to the RGBA test card.
    #[must_use]
    pub fn with_v210(mut self) -> Self {
        self.pattern.v210 = true;
        self
    }

    /// Simulate an interrupted cable without sending a status hint to the
    /// downstream watchdog. PTS and the oscillator continue while muted.
    #[must_use]
    pub fn with_feed_enabled(mut self, enabled: Arc<AtomicBool>) -> Self {
        self.enabled = Some(enabled);
        self
    }
}

impl VideoInput for TestPatternInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        let pattern = self.pattern;
        let enabled = self.enabled.clone();
        let pools = self.pools.clone();
        self.worker.start(sender, move |tx, stop| {
            pattern.run(&pools, &tx, &stop, enabled.as_deref())
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

pub(super) fn rgba_format(width: u32, height: u32, fps: u32) -> VideoFormat {
    VideoFormat {
        width,
        height,
        pixel_format: PixelFormat::Rgba8,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Full,
        source_fps: Some(f64::from(fps)),
    }
}

pub(super) fn writable(
    buffer: &mut PooledBuffer,
    required: usize,
) -> Result<&mut [u8], MediaError> {
    let available = buffer.len();
    buffer
        .as_mut_slice()
        .get_mut(..required)
        .ok_or(MediaError::BufferTooSmall {
            required,
            available,
        })
}

/// All three time bases derive from the same frame boundary.
fn boundary(sequence: u64, units: u32, fps: u32) -> u128 {
    u128::from(sequence) * u128::from(units) / u128::from(fps)
}

pub(super) fn frame_time(sequence: u64, fps: u32) -> Result<(Duration, Pts90k), MediaError> {
    let ns = u64::try_from(boundary(sequence, 1_000_000_000, fps))
        .map_err(|_| MediaError::SizeOverflow)?;
    let pts =
        i64::try_from(boundary(sequence, 90_000, fps)).map_err(|_| MediaError::SizeOverflow)?;
    Ok((Duration::from_nanos(ns), Pts90k(pts)))
}

pub(super) fn send_audio(sender: &InputSender, audio: AudioFrame) -> Result<(), MediaError> {
    match sender.try_push_audio(audio) {
        // The sender counts drops. A full audio queue must not stall video.
        Err(MediaError::QueueFull) => Ok(()),
        result => result,
    }
}

impl Pattern {
    fn run(
        self,
        pools: &InputPools,
        tx: &InputSender,
        stop: &StopToken,
        enabled: Option<&AtomicBool>,
    ) -> Result<(), MediaError> {
        if !(1..=48_000).contains(&self.fps) {
            return Err(MediaError::InvalidSourceFps);
        }
        if self.tone_hz >= 24_000 {
            return Err(MediaError::InvalidConfig(
                "test tone must be below 24 kHz".into(),
            ));
        }
        let mut format = rgba_format(self.width, self.height, self.fps);
        if self.v210 {
            format.pixel_format = PixelFormat::V210;
            format.color_range = ColorRange::Limited;
        }
        let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
        let mut first = pools.video.try_acquire().ok_or(MediaError::PoolExhausted)?;
        writable(&mut first, layout.total_bytes)?;
        let mut first = Some(first);
        let bars = if self.v210 {
            Bars::ten_bit(self.width, layout.strides[0])
        } else {
            Bars::new(self.width as usize, layout.strides[0])
        };
        let period = Duration::from_nanos(1_000_000_000 / u64::from(self.fps));
        let mut epoch = Instant::now();
        for sequence in 0.. {
            if stop.is_stopped() {
                break;
            }
            let (elapsed, pts) = frame_time(sequence, self.fps)?;
            let deadline = epoch + elapsed;
            // Prepare ahead of publication. Pressure on either pool is independent.
            let mut video = first.take().or_else(|| pools.video.try_acquire());
            if let Some(data) = &mut video {
                let pixels = writable(data, layout.total_bytes)?;
                bars.draw(pixels, self, sequence);
            }
            let mut audio = pools.audio.try_acquire();
            let mut count = 0;
            if let Some(data) = &mut audio {
                count = self.write_tone(data, sequence)?;
            }
            if !stop.wait_precise(deadline) {
                break;
            }
            let capture = Instant::now();
            let late = capture.saturating_duration_since(deadline);
            // After a long OS stall retain the next sequence without a catch-up burst.
            if late > period / 2 {
                epoch += late;
            }
            if sequence == 0 {
                tx.set_status(InputStatus::Active { format });
            }
            if enabled.is_some_and(|v| !v.load(Ordering::Acquire)) {
                continue;
            }
            if let Some(data) = video {
                tx.push_video(VideoFrame::new(
                    data.into_shared(),
                    format,
                    BUFFER_ALIGNMENT,
                    pts,
                    capture,
                    sequence,
                )?);
            }
            if let Some(data) = audio {
                send_audio(
                    tx,
                    AudioFrame::new(
                        data.into_shared(),
                        AudioFormat::STEREO_48K,
                        count,
                        pts,
                        capture,
                        sequence,
                    )?,
                )?;
            }
        }
        Ok(())
    }

    fn write_tone(self, data: &mut PooledBuffer, sequence: u64) -> Result<usize, MediaError> {
        // The difference of consecutive boundaries also covers rates such as 29p.
        let start = boundary(sequence, 48_000, self.fps);
        let end = boundary(sequence + 1, 48_000, self.fps);
        let count = usize::try_from(end - start).map_err(|_| MediaError::SizeOverflow)?;
        let samples = writable(data, count * 8)?;
        let mut phase =
            u32::try_from(start * u128::from(self.tone_hz) % 48_000).expect("phase is below 48000");
        for pair in samples.chunks_exact_mut(8) {
            let phase_f32 = f32::from(u16::try_from(phase).expect("phase is below 48000"));
            let sample = (phase_f32 * (std::f32::consts::TAU / 48_000.0)).sin() * 0.125;
            let bytes = sample.to_le_bytes();
            pair[..4].copy_from_slice(&bytes);
            pair[4..].copy_from_slice(&bytes);
            phase = (phase + self.tone_hz) % 48_000;
        }
        Ok(count)
    }
}

// SMPTE 75% bars, reverse blue-check strip, -I / white / +Q / black and PLUGE.
const GREY: [u8; 3] = [191; 3];
const BLUE: [u8; 3] = [0, 0, 191];
const CYAN: [u8; 3] = [0, 191, 191];
const MAGENTA: [u8; 3] = [191, 0, 191];
const BLACK: [u8; 3] = [0; 3];
const TOP: [[u8; 3]; 7] = [
    GREY,
    [191, 191, 0],
    CYAN,
    [0, 191, 0],
    MAGENTA,
    [191, 0, 0],
    BLUE,
];
const MIDDLE: [[u8; 3]; 7] = [BLUE, BLACK, MAGENTA, BLACK, CYAN, BLACK, GREY];

struct Bars {
    rows: [Vec<u8>; 3],
    stride: usize,
}

impl Bars {
    fn ten_bit(width: u32, stride: usize) -> Self {
        let mut rows = std::array::from_fn(|_| vec![0; stride]);
        for (row, (cb, cr)) in rows.iter_mut().zip([(512, 512), (408, 608), (616, 416)]) {
            let word = |a: u32, b: u32, c: u32| (a | b << 10 | c << 20).to_le_bytes();
            for (x, group) in (0..width).step_by(6).zip(row.chunks_exact_mut(16)) {
                let y = |dx: u32| 64 + (x + dx).min(width - 1) * 876 / (width - 1);
                for (bytes, data) in group.chunks_exact_mut(4).zip([
                    word(cb, y(0), cr),
                    word(y(1), cb, y(2)),
                    word(cr, y(3), cb),
                    word(y(4), cr, y(5)),
                ]) {
                    bytes.copy_from_slice(&data);
                }
            }
        }
        Self { rows, stride }
    }

    fn new(width: usize, stride: usize) -> Self {
        let mut rows = std::array::from_fn(|_| vec![0; stride]);
        for x in 0..width {
            let bar = 7 * x / width;
            // Full-range RGBA clips below-black. Keep a visible near-black step.
            let lower = match 84 * x / width {
                0..=14 => [0, 33, 76],
                15..=29 => [255; 3],
                30..=44 => [50, 0, 106],
                64..=67 => [5; 3],
                68..=71 => [10; 3],
                _ => BLACK,
            };
            for (row, rgb) in rows.iter_mut().zip([TOP[bar], MIDDLE[bar], lower]) {
                row[4 * x..4 * x + 3].copy_from_slice(&rgb);
                row[4 * x + 3] = 255;
            }
        }
        Self { rows, stride }
    }

    fn draw(&self, pixels: &mut [u8], pattern: Pattern, sequence: u64) {
        let width = pattern.width as usize;
        let height = pattern.height as usize;
        let marker = usize::try_from(sequence % u64::from(pattern.fps)).expect("phase fits usize")
            * width
            / pattern.fps as usize;
        let end = (marker + (width / 240).max(1)).min(width);
        for (y, row) in pixels.chunks_exact_mut(self.stride).enumerate() {
            let strip = usize::from(y >= 2 * height / 3) + usize::from(y >= 3 * height / 4);
            row.copy_from_slice(&self.rows[strip]);
            if pattern.v210 {
                // White group: Cb/Cr at 512, luma at 940, high two bits clear.
                let start = marker / 6 * 16;
                let a = (0x200_u32 | 0x3ac << 10 | 0x200 << 20).to_le_bytes();
                let b = (0x3ac_u32 | 0x200 << 10 | 0x3ac << 20).to_le_bytes();
                for (dst, src) in row[start..start + 16].chunks_exact_mut(4).zip([a, b, a, b]) {
                    dst.copy_from_slice(&src);
                }
            } else {
                row[4 * marker..4 * end].fill(255);
            }
        }
        if !pattern.v210 {
            draw_number(pixels, self.stride, width, height, sequence);
        }
    }
}

fn draw_number(pixels: &mut [u8], stride: usize, width: usize, height: usize, mut number: u64) {
    // Decimal 3x5 glyphs, least significant digit at the right edge.
    const DIGITS: [[u8; 5]; 10] = [
        [7, 5, 5, 5, 7],
        [2, 6, 2, 2, 7],
        [7, 1, 7, 4, 7],
        [7, 1, 7, 1, 7],
        [5, 5, 7, 1, 1],
        [7, 4, 7, 1, 7],
        [7, 4, 7, 5, 7],
        [7, 1, 2, 2, 2],
        [7, 5, 7, 5, 7],
        [7, 5, 7, 1, 7],
    ];
    let scale = (width / 100).min(height / 48).clamp(1, 12);
    if height < 7 * scale {
        return;
    }
    let mut right = width.saturating_sub(scale);
    while right >= 4 * scale {
        let digit = usize::try_from(number % 10).expect("decimal digit fits usize");
        right -= 4 * scale;
        for y in 0..5 * scale {
            let bits = DIGITS[digit][y / scale];
            let offset = (height - 6 * scale + y) * stride + right * 4;
            for col in 0..4 {
                let start = offset + col * scale * 4;
                let region = &mut pixels[start..start + 4 * scale];
                if bits & (8 >> col) == 0 {
                    for pixel in region.chunks_exact_mut(4) {
                        pixel.copy_from_slice(&[0, 0, 0, 255]);
                    }
                } else {
                    region.fill(255);
                }
            }
        }
        number /= 10;
        if number == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::FramePool;

    #[test]
    fn ten_bit_pattern_is_padded_v210_with_moving_white_marker() {
        let pattern = Pattern {
            v210: true,
            width: 1920,
            height: 12,
            fps: 25,
            tone_hz: 0,
        };
        let bars = Bars::ten_bit(1920, 5120);
        let mut pixels = vec![255; 5120 * 12];
        bars.draw(&mut pixels, pattern, 0);
        let first =
            |pixels: &[u8]| (u32::from_le_bytes(pixels[..4].try_into().unwrap()) >> 10) & 1023;
        assert_eq!(first(&pixels), 940);
        bars.draw(&mut pixels, pattern, 1);
        assert_eq!(first(&pixels), 64);
        assert!(pixels.chunks_exact(4).all(|word| word[3] < 64));
    }

    #[test]
    fn fractional_frame_boundaries_preserve_tone_phase_and_exact_sample_total() {
        let pattern = Pattern {
            v210: false,
            width: 321,
            height: 181,
            fps: 29,
            tone_hz: 997,
        };
        let pool = FramePool::new("tone", 1, 1656 * 8);
        let mut block = pool.try_acquire().unwrap();
        let mut samples = 0_u32;
        for frame in 0..29 {
            let count = pattern.write_tone(&mut block, frame).unwrap();
            assert!(matches!(count, 1655 | 1656));
            let (elapsed, pts) = frame_time(frame, pattern.fps).unwrap();
            assert_eq!(pts.0, i64::try_from(frame * 90_000 / 29).unwrap());
            assert_eq!(elapsed.as_nanos(), u128::from(frame * 1_000_000_000 / 29));
            for pair in block.as_slice()[..count * 8].chunks_exact(8) {
                let expected =
                    0.125 * (std::f64::consts::TAU * f64::from(samples) * 997.0 / 48_000.0).sin();
                let left = f32::from_le_bytes(pair[..4].try_into().unwrap());
                assert!((f64::from(left) - expected).abs() < 1e-7);
                assert_eq!(pair[..4], pair[4..]);
                samples += 1;
            }
        }
        assert_eq!(samples, 48_000);
        assert_eq!(
            frame_time(29, 29).unwrap(),
            (Duration::from_secs(1), Pts90k(90_000))
        );
    }

    #[test]
    fn number_changes_after_marker_wrap_and_padding_is_clear() {
        let pattern = Pattern {
            v210: false,
            width: 321,
            height: 181,
            fps: 29,
            tone_hz: 0,
        };
        let bars = Bars::new(321, 1536);
        let mut first = vec![255; 1536 * 181];
        let mut later = first.clone();
        bars.draw(&mut first, pattern, 0);
        bars.draw(&mut later, pattern, 29);
        assert_eq!(first[..1536 * 150], later[..1536 * 150]);
        assert_ne!(first[1536 * 150..], later[1536 * 150..]);
        assert!(later
            .chunks_exact(1536)
            .all(|row| row[321 * 4..].iter().all(|&b| b == 0)));
    }
}
