//! Camera packets already contain one complete JPEG. Use the same libavcodec
//! as playback, with the safe bindings for packet submission and plane views.
use std::time::Instant;

use ffmpeg_next::{codec, color, decoder, format::Pixel, frame, Packet};
use skmix_core::{
    ColorMatrix, ColorRange, FramePool, MediaError, PixelFormat, Pts90k, VideoFormat, VideoFrame,
    BUFFER_ALIGNMENT,
};

pub(crate) struct MjpegDecoder {
    video: decoder::Video,
    width: u32,
    height: u32,
}

fn average(a: u8, b: u8) -> u8 {
    (a & b) + ((a ^ b) >> 1)
}

impl MjpegDecoder {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        let codec = decoder::find(codec::Id::MJPEG).ok_or(MediaError::UnsupportedFormat)?;
        let video = codec::Context::new_with_codec(codec)
            .decoder()
            .video()
            .map_err(|_| MediaError::UnsupportedFormat)?;
        Ok(Self {
            video,
            width,
            height,
        })
    }

    pub(crate) fn decode(
        &mut self,
        jpeg: &[u8],
        pool: &FramePool,
    ) -> Result<VideoFrame, MediaError> {
        if jpeg.is_empty() || jpeg.len() > 32 * 1024 * 1024 {
            return Err(MediaError::UnsupportedFormat);
        }
        let mut frame = frame::Video::empty();
        self.video
            .send_packet(&Packet::copy(jpeg))
            .and_then(|()| self.video.receive_frame(&mut frame))
            .map_err(|_| MediaError::SignalLost)?;
        if frame.width() != self.width || frame.height() != self.height {
            return Err(MediaError::UnsupportedFormat);
        }
        let format = VideoFormat {
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Nv12,
            color_matrix: match frame.color_space() {
                color::Space::BT709 => ColorMatrix::Bt709,
                color::Space::BT470BG | color::Space::SMPTE170M => ColorMatrix::Bt601,
                _ if self.height >= 720 => ColorMatrix::Bt709,
                _ => ColorMatrix::Bt601,
            },
            color_range: if frame.color_range() == color::Range::MPEG {
                ColorRange::Limited
            } else {
                ColorRange::Full
            },
            source_fps: None,
        };
        let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
        let mut lease = pool.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let available = lease.len();
        let data = lease.as_mut_slice().get_mut(..layout.total_bytes).ok_or(
            MediaError::BufferTooSmall {
                required: layout.total_bytes,
                available,
            },
        )?;
        let (y, uv) = data.split_at_mut(layout.plane_offsets[1]);
        let width = self.width as usize;
        let (dx, dy) = match frame.format() {
            Pixel::YUVJ420P | Pixel::YUV420P => (1, 1),
            Pixel::YUVJ422P | Pixel::YUV422P => (1, 2),
            Pixel::YUVJ444P | Pixel::YUV444P => (2, 2),
            _ => return Err(MediaError::UnsupportedFormat),
        };
        if frame.planes() < 3
            || (0..3).any(|p| frame.stride(p) < if p == 0 { width } else { width / 2 * dx })
        {
            return Err(MediaError::UnsupportedFormat);
        }
        for (src, dst) in frame
            .data(0)
            .chunks_exact(frame.stride(0))
            .zip(y.chunks_exact_mut(layout.strides[0]))
        {
            dst[..width].copy_from_slice(&src[..width]);
        }
        // Only subsample chroma. Luma and image dimensions are unchanged.
        for p in 1..=2 {
            let stride = frame.stride(p);
            for (src, dst) in frame
                .data(p)
                .chunks_exact(stride * dy)
                .zip(uv.chunks_exact_mut(layout.strides[1]))
            {
                for (i, pair) in dst[..width].chunks_exact_mut(2).enumerate() {
                    let x = i * dx;
                    let a = average(src[x], src[x + dx - 1]);
                    let b = x + (dy - 1) * stride;
                    pair[p - 1] = average(a, average(src[b], src[b + dx - 1]));
                }
            }
        }
        VideoFrame::new(
            lease.into_shared(),
            format,
            BUFFER_ALIGNMENT,
            Pts90k(0),
            Instant::now(),
            0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::jpeg::JpegEncoder, ExtendedColorType};

    #[test]
    fn native_jpeg_to_pooled_nv12() {
        let pool = FramePool::new("jpeg", 1, 256 * 24);
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode(&[80; 32 * 16 * 3], 32, 16, ExtendedColorType::Rgb8)
            .unwrap();
        let mut decoder = MjpegDecoder::new(32, 16).unwrap();
        let frame = decoder.decode(&jpeg, &pool).unwrap();
        assert_eq!(frame.format.pixel_format, PixelFormat::Nv12);
        assert_eq!(frame.strides[..2], [256, 256]);
        assert!(frame.buffer.as_slice()[15 * 256 + 31].abs_diff(80) < 3);
        assert!(frame.buffer.as_slice()[23 * 256 + 31].abs_diff(128) < 3);
        drop(frame);
        assert!(MjpegDecoder::new(64, 16)
            .unwrap()
            .decode(&jpeg, &pool)
            .is_err());
        assert_eq!(pool.stats().in_use, 0);
    }
}
