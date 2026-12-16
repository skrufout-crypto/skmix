//! Shared frame metadata. Strides, offsets and buffer lengths are in bytes.

use std::{mem::size_of, sync::Arc, time::Instant};

use serde::{Deserialize, Serialize};

use crate::{error::MediaError, pool::PooledBuffer};

/// Zero-based physical input. The same range check applies to deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct ChannelId(u8);

impl ChannelId {
    pub const ALL: [Self; 4] = [Self(0), Self(1), Self(2), Self(3)];

    /// # Errors
    /// Returns [`MediaError::InvalidChannel`] for indices outside `0..4`.
    pub const fn new(index: u8) -> Result<Self, MediaError> {
        if index < 4 {
            Ok(Self(index))
        } else {
            Err(MediaError::InvalidChannel(index))
        }
    }

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl TryFrom<u8> for ChannelId {
    type Error = MediaError;

    fn try_from(index: u8) -> Result<Self, Self::Error> {
        Self::new(index)
    }
}

impl From<ChannelId> for u8 {
    fn from(id: ChannelId) -> Self {
        id.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameRate {
    Fps25,
    Fps30,
    Fps50,
    Fps60,
}

impl FrameRate {
    pub const ALL: [Self; 4] = [Self::Fps25, Self::Fps30, Self::Fps50, Self::Fps60];

    #[must_use]
    pub const fn fps_num(self) -> u32 {
        match self {
            Self::Fps25 => 25,
            Self::Fps30 => 30,
            Self::Fps50 => 50,
            Self::Fps60 => 60,
        }
    }

    #[must_use]
    pub const fn pts_increment_90khz(self) -> i64 {
        90_000 / self.fps_num() as i64
    }

    /// Number of samples in each channel, before interleaving.
    #[must_use]
    pub const fn samples_per_frame_48k(self) -> usize {
        48_000 / self.fps_num() as usize
    }

    /// Truncated duration of one frame. Compute deadlines from the absolute
    /// frame index to retain fractional nanoseconds at 30 and 60 fps.
    #[must_use]
    pub const fn frame_duration_ns(self) -> u64 {
        1_000_000_000 / self.fps_num() as u64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pts90k(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Nv12,
    Uyvy422,
    Yuyv422,
    Bgra8,
    Rgba8,
    V210,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorMatrix {
    Bt709,
    Bt601,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRange {
    Limited,
    Full,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub color_matrix: ColorMatrix,
    pub color_range: ColorRange,
    /// Optional source metadata, independent of the project time base.
    pub source_fps: Option<f64>,
}

// Bytewise fps identity keeps Eq reflexive even for unvalidated NaN metadata.
// Frame construction accepts only positive finite rates.
impl PartialEq for VideoFormat {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.pixel_format == other.pixel_format
            && self.color_matrix == other.color_matrix
            && self.color_range == other.color_range
            && self.source_fps.map(f64::to_bits) == other.source_fps.map(f64::to_bits)
    }
}

impl Eq for VideoFormat {}

/// Unused planes have zero stride and offset. The final row includes padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneLayout {
    pub strides: [usize; 3],
    pub plane_offsets: [usize; 3],
    pub total_bytes: usize,
}

// Both the hardware's 128-byte stride and the caller's row alignment apply.
// Since 128 is a power of two, their GCD is the common power-of-two factor.
fn v210_alignment(row_align: usize) -> Result<usize, MediaError> {
    const NATIVE: usize = 128;
    let gcd = 1 << row_align.trailing_zeros().min(NATIVE.trailing_zeros());
    (row_align / gcd)
        .checked_mul(NATIVE)
        .ok_or(MediaError::SizeOverflow)
}

impl VideoFormat {
    /// Compute the contiguous plane layout for any positive row alignment in bytes.
    /// Pass 1 for native packing or 256 for GPU uploads. V210 uses the least
    /// common multiple of the requested alignment and 128 bytes.
    ///
    /// # Errors
    /// Rejects empty images, odd YUV dimensions, invalid source rates,
    /// zero alignment and sizes that cannot fit in a Rust byte slice.
    pub fn compute_layout(&self, row_align: usize) -> Result<PlaneLayout, MediaError> {
        if row_align == 0 {
            return Err(MediaError::InvalidAlignment(row_align));
        }
        if self
            .source_fps
            .is_some_and(|fps| !fps.is_finite() || fps <= 0.0)
        {
            return Err(MediaError::InvalidSourceFps);
        }
        let width = self.width as usize;
        let height = self.height as usize;
        let yuv = !matches!(self.pixel_format, PixelFormat::Bgra8 | PixelFormat::Rgba8);
        if width == 0 || height == 0 || (yuv && (width % 2 != 0 || height % 2 != 0)) {
            return Err(MediaError::InvalidDimensions {
                width: self.width,
                height: self.height,
                pixel_format: self.pixel_format,
            });
        }

        let (groups, group_bytes, alignment) = match self.pixel_format {
            PixelFormat::Nv12 => (width, 1, row_align),
            PixelFormat::Uyvy422 | PixelFormat::Yuyv422 => (width, 2, row_align),
            PixelFormat::Bgra8 | PixelFormat::Rgba8 => (width, 4, row_align),
            PixelFormat::V210 => (width.div_ceil(6), 16, v210_alignment(row_align)?),
        };
        let stride = groups
            .checked_mul(group_bytes)
            .and_then(|bytes| bytes.checked_next_multiple_of(alignment))
            .ok_or(MediaError::SizeOverflow)?;
        let first = stride.checked_mul(height).ok_or(MediaError::SizeOverflow)?;
        let (uv_stride, uv_offset, total_bytes) = if self.pixel_format == PixelFormat::Nv12 {
            let total = first
                .checked_add(first / 2)
                .ok_or(MediaError::SizeOverflow)?;
            (stride, first, total)
        } else {
            (0, 0, first)
        };
        if isize::try_from(total_bytes).is_err() {
            return Err(MediaError::SizeOverflow);
        }
        Ok(PlaneLayout {
            strides: [stride, uv_stride, 0],
            plane_offsets: [0, uv_offset, 0],
            total_bytes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
}

impl AudioFormat {
    pub const STEREO_48K: Self = Self {
        sample_rate: 48_000,
        channels: 2,
    };
}

fn check_capacity(buffer: &PooledBuffer, required: usize) -> Result<(), MediaError> {
    let available = buffer.len();
    if available < required {
        Err(MediaError::BufferTooSmall {
            required,
            available,
        })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub buffer: Arc<PooledBuffer>,
    pub format: VideoFormat,
    pub strides: [usize; 3],
    pub plane_offsets: [usize; 3],
    pub valid_bytes: usize,
    pub pts: Pts90k,
    pub capture_instant: Instant,
    pub sequence: u64,
}

impl VideoFrame {
    /// Wrap a buffer filled according to [`VideoFormat::compute_layout`].
    ///
    /// # Errors
    /// Returns a layout error or [`MediaError::BufferTooSmall`] if the
    /// supplied storage cannot hold all planes, including row padding.
    pub fn new(
        buffer: Arc<PooledBuffer>,
        format: VideoFormat,
        row_align: usize,
        pts: Pts90k,
        capture_instant: Instant,
        sequence: u64,
    ) -> Result<Self, MediaError> {
        let layout = format.compute_layout(row_align)?;
        check_capacity(&buffer, layout.total_bytes)?;
        Ok(Self {
            buffer,
            format,
            strides: layout.strides,
            plane_offsets: layout.plane_offsets,
            valid_bytes: layout.total_bytes,
            pts,
            capture_instant,
            sequence,
        })
    }
}

/// Interleaved L/R little-endian f32 samples.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub buffer: Arc<PooledBuffer>,
    pub format: AudioFormat,
    pub num_samples_per_channel: usize,
    pub pts: Pts90k,
    pub capture_instant: Instant,
    pub sequence: u64,
}

impl AudioFrame {
    /// # Errors
    /// Rejects empty blocks, formats other than 48 kHz stereo, byte count
    /// overflow and buffers too small to hold both channels.
    pub fn new(
        buffer: Arc<PooledBuffer>,
        format: AudioFormat,
        num_samples_per_channel: usize,
        pts: Pts90k,
        capture_instant: Instant,
        sequence: u64,
    ) -> Result<Self, MediaError> {
        if format != AudioFormat::STEREO_48K || num_samples_per_channel == 0 {
            return Err(MediaError::InvalidAudioFormat);
        }
        let required = num_samples_per_channel
            .checked_mul(size_of::<[f32; 2]>())
            .filter(|&bytes| isize::try_from(bytes).is_ok())
            .ok_or(MediaError::SizeOverflow)?;
        check_capacity(&buffer, required)?;
        Ok(Self {
            buffer,
            format,
            num_samples_per_channel,
            pts,
            capture_instant,
            sequence,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    VideoH264,
    AudioAac,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// Ignored on the shared H.264 stream.
    pub audio_bus: crate::AudioBusId,
    pub kind: StreamKind,
    pub data: Arc<Vec<u8>>,
    pub pts: Pts90k,
    pub dts: Pts90k,
    pub duration_90k: i64,
    pub is_keyframe: bool,
    pub sequence: u64,
}

#[cfg(test)]
mod tests {
    use serde::de::value::{Error, U8Deserializer};

    use super::*;
    use crate::pool::FramePool;

    fn video(pixel_format: PixelFormat, width: u32, height: u32) -> VideoFormat {
        VideoFormat {
            width,
            height,
            pixel_format,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(60.0),
        }
    }

    #[test]
    fn channel_id_checks_every_byte_including_serde_input() {
        for raw in 0..=u8::MAX {
            let id = ChannelId::new(raw);
            let deserialized = ChannelId::deserialize(U8Deserializer::<Error>::new(raw));
            if raw < 4 {
                let expected = ChannelId::ALL[usize::from(raw)];
                assert_eq!(id.unwrap(), expected);
                assert_eq!(deserialized.unwrap(), expected);
                assert_eq!(u8::from(expected), raw);
                assert_eq!(expected.index(), usize::from(raw));
            } else {
                assert!(matches!(id, Err(MediaError::InvalidChannel(_))));
                assert!(deserialized.is_err());
            }
        }
    }

    #[test]
    fn project_time_bases_are_exact() {
        for (rate, fps, pts, samples, ns) in [
            (FrameRate::Fps25, 25, 3600, 1920, 40_000_000),
            (FrameRate::Fps30, 30, 3000, 1600, 33_333_333),
            (FrameRate::Fps50, 50, 1800, 960, 20_000_000),
            (FrameRate::Fps60, 60, 1500, 800, 16_666_666),
        ] {
            assert_eq!(rate.fps_num(), fps);
            assert_eq!(rate.pts_increment_90khz(), pts);
            assert_eq!(rate.samples_per_frame_48k(), samples);
            assert_eq!(rate.frame_duration_ns(), ns);
        }
    }

    #[test]
    fn full_hd_with_gpu_row_padding() {
        let nv12 = video(PixelFormat::Nv12, 1920, 1080);
        assert_eq!(
            nv12.compute_layout(256).unwrap(),
            PlaneLayout {
                strides: [2048, 2048, 0],
                plane_offsets: [0, 2_211_840, 0],
                total_bytes: 3_317_760,
            }
        );
        assert_eq!(nv12.compute_layout(1).unwrap().total_bytes, 3_110_400);
        for (pixel_format, stride, total_bytes) in [
            (PixelFormat::Uyvy422, 3840, 4_147_200),
            (PixelFormat::Yuyv422, 3840, 4_147_200),
            (PixelFormat::Bgra8, 7680, 8_294_400),
            (PixelFormat::Rgba8, 7680, 8_294_400),
            (PixelFormat::V210, 5120, 5_529_600),
        ] {
            assert_eq!(
                video(pixel_format, 1920, 1080).compute_layout(256).unwrap(),
                PlaneLayout {
                    strides: [stride, 0, 0],
                    plane_offsets: [0; 3],
                    total_bytes,
                }
            );
        }
    }

    #[test]
    fn v210_rounds_partial_groups_up_then_pads_to_native_or_gpu_stride() {
        for (width, native, gpu) in [(48, 128, 256), (50, 256, 256), (98, 384, 512)] {
            let format = video(PixelFormat::V210, width, 2);
            assert_eq!(format.compute_layout(1).unwrap().strides[0], native);
            assert_eq!(format.compute_layout(128).unwrap().strides[0], native);
            assert_eq!(format.compute_layout(256).unwrap().strides[0], gpu);
        }
    }

    #[test]
    fn arbitrary_alignment_uses_the_smallest_legal_stride_in_every_format() {
        for (pixel_format, packed) in [
            (PixelFormat::Nv12, 50),
            (PixelFormat::Uyvy422, 100),
            (PixelFormat::Yuyv422, 100),
            (PixelFormat::Bgra8, 200),
            (PixelFormat::Rgba8, 200),
            (PixelFormat::V210, 144),
        ] {
            let format = video(pixel_format, 50, 6);
            for alignment in [1, 3, 5, 24, 96, 128, 192, 256, 257] {
                let layout = format.compute_layout(alignment).unwrap();
                // Independent reference: walk multiples of the requested stride.
                let stride = (alignment..)
                    .step_by(alignment)
                    .find(|&n| n >= packed && (pixel_format != PixelFormat::V210 || n % 128 == 0))
                    .unwrap();
                if pixel_format == PixelFormat::Nv12 {
                    assert_eq!(layout.strides, [stride, stride, 0]);
                    assert_eq!(layout.plane_offsets, [0, stride * 6, 0]);
                    assert_eq!(layout.total_bytes, stride * 9);
                } else {
                    assert_eq!(layout.strides, [stride, 0, 0]);
                    assert_eq!(layout.plane_offsets, [0; 3]);
                    assert_eq!(layout.total_bytes, stride * 6);
                }
            }
        }
    }

    #[test]
    fn v210_alignment_checks_lcm_overflow_after_dividing_by_the_gcd() {
        let format = video(PixelFormat::V210, 1920, 2);
        assert_eq!(format.compute_layout(192).unwrap().strides[0], 5376);
        // Multiplication before division would incorrectly overflow here.
        let huge = usize::MAX / 128 + 1;
        assert_eq!(format.compute_layout(huge).unwrap().total_bytes, huge * 2);
        assert!(matches!(
            format.compute_layout(huge + 1),
            Err(MediaError::SizeOverflow)
        ));
    }

    #[test]
    fn rejects_invalid_dimensions_alignment_and_overflow() {
        for pixel_format in [
            PixelFormat::Nv12,
            PixelFormat::Uyvy422,
            PixelFormat::Yuyv422,
            PixelFormat::V210,
        ] {
            for (width, height) in [(0, 2), (2, 0), (3, 2), (2, 3)] {
                assert!(matches!(
                    video(pixel_format, width, height).compute_layout(1),
                    Err(MediaError::InvalidDimensions { .. })
                ));
            }
        }
        for pixel_format in [PixelFormat::Bgra8, PixelFormat::Rgba8] {
            let odd = video(pixel_format, 3, 5);
            assert_eq!(odd.compute_layout(8).unwrap().total_bytes, 80);
            assert_eq!(odd.compute_layout(3).unwrap().total_bytes, 60);
            assert!(matches!(
                odd.compute_layout(0),
                Err(MediaError::InvalidAlignment(0))
            ));
            assert!(matches!(
                odd.compute_layout(usize::MAX),
                Err(MediaError::SizeOverflow)
            ));
        }
        let largest_even = u32::MAX - 1;
        for pixel_format in [PixelFormat::Rgba8, PixelFormat::Nv12] {
            assert!(matches!(
                video(pixel_format, largest_even, largest_even).compute_layout(1),
                Err(MediaError::SizeOverflow)
            ));
        }
    }

    #[test]
    fn malformed_rates_preserve_equality_but_fail_validation() {
        let mut format = video(PixelFormat::Nv12, 8, 2);
        format.source_fps = None;
        assert!(format.compute_layout(1).is_ok());
        for fps in [0.0, -25.0, f64::NAN, f64::INFINITY] {
            format.source_fps = Some(fps);
            let copy = format;
            assert_eq!(format, copy);
            assert!(matches!(
                format.compute_layout(1),
                Err(MediaError::InvalidSourceFps)
            ));
        }
    }

    #[test]
    fn video_checks_capacity_including_padded_chroma() {
        let pool = FramePool::new("nv12", 1, 768);
        let now = Instant::now();
        let frame = |width| {
            VideoFrame::new(
                pool.try_acquire_shared().unwrap(),
                video(PixelFormat::Nv12, width, 2),
                256,
                Pts90k(1500),
                now,
                1,
            )
        };
        assert!(matches!(
            frame(3),
            Err(MediaError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            frame(258),
            Err(MediaError::BufferTooSmall {
                required: 1536,
                available: 768
            })
        ));
        let valid = frame(254).unwrap();
        assert_eq!(valid.strides, [256, 256, 0]);
        assert_eq!(valid.plane_offsets, [0, 512, 0]);
        assert_eq!(valid.valid_bytes, 768);
        assert_eq!(
            (valid.pts, valid.capture_instant, valid.sequence),
            (Pts90k(1500), now, 1)
        );
    }

    #[test]
    fn audio_checks_stereo_format_and_both_channels() {
        let pool = FramePool::new("audio", 1, 6400);
        let stereo = AudioFormat::STEREO_48K;
        let frame = |format, samples| {
            AudioFrame::new(
                pool.try_acquire_shared().unwrap(),
                format,
                samples,
                Pts90k(0),
                Instant::now(),
                0,
            )
        };
        for format in [
            AudioFormat {
                channels: 1,
                ..stereo
            },
            AudioFormat {
                sample_rate: 44_100,
                ..stereo
            },
        ] {
            assert!(matches!(
                frame(format, 800),
                Err(MediaError::InvalidAudioFormat)
            ));
        }
        assert!(matches!(
            frame(stereo, 0),
            Err(MediaError::InvalidAudioFormat)
        ));
        for impossible in [usize::MAX, usize::MAX / 8] {
            assert!(matches!(
                frame(stereo, impossible),
                Err(MediaError::SizeOverflow)
            ));
        }
        assert!(matches!(
            frame(stereo, 801),
            Err(MediaError::BufferTooSmall {
                required: 6408,
                available: 6400
            })
        ));
        assert_eq!(frame(stereo, 800).unwrap().num_samples_per_channel, 800);
    }

    #[test]
    fn audio_frame_shares_interleaved_stereo_and_preserves_capture_metadata() {
        let pool = FramePool::new("audio", 1, 16);
        let mut writer = pool.try_acquire().unwrap();
        let samples = [0.25_f32, -0.5, 0.75, -1.0];
        for (bytes, sample) in writer.as_mut_slice().chunks_exact_mut(4).zip(samples) {
            bytes.copy_from_slice(&sample.to_le_bytes());
        }
        let captured = Instant::now();
        let frame = AudioFrame::new(
            writer.into_shared(),
            AudioFormat::STEREO_48K,
            2,
            Pts90k(3000),
            captured,
            2,
        )
        .unwrap();
        let consumer = frame.clone();
        assert!(Arc::ptr_eq(&frame.buffer, &consumer.buffer));
        drop(frame);
        assert_eq!(consumer.format, AudioFormat::STEREO_48K);
        assert_eq!(consumer.pts, Pts90k(3000));
        assert_eq!(consumer.capture_instant, captured);
        assert_eq!(consumer.sequence, 2);
        for (bytes, sample) in consumer.buffer.as_slice().chunks_exact(4).zip(samples) {
            assert_eq!(bytes, sample.to_le_bytes());
        }
        drop(consumer);
        assert_eq!(pool.stats().in_use, 0);
    }

    #[test]
    fn encoded_packet_fanout_shares_payload_and_retains_independent_pts_dts() {
        for (kind, dts, duration, keyframe) in [
            (StreamKind::VideoH264, Pts90k(-3000), 1500, true),
            (StreamKind::AudioAac, Pts90k(0), 1920, false),
        ] {
            let packet = EncodedPacket {
                audio_bus: crate::AudioBusId::Master,
                kind,
                data: Arc::new(vec![1, 2, 3]),
                pts: Pts90k(0),
                dts,
                duration_90k: duration,
                is_keyframe: keyframe,
                sequence: 17,
            };
            let copy = packet.clone();
            assert!(Arc::ptr_eq(&packet.data, &copy.data));
            drop(packet);
            assert_eq!(copy.kind, kind);
            assert_eq!(copy.data.as_slice(), [1, 2, 3]);
            assert_eq!((copy.pts, copy.dts), (Pts90k(0), dts));
            assert_eq!(copy.duration_90k, duration);
            assert_eq!(copy.is_keyframe, keyframe);
            assert_eq!(copy.sequence, 17);
        }
    }
}
