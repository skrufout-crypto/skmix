use std::{sync::atomic::Ordering::Relaxed, time::Instant};

use super::{abi::Frame, Session};
use skmix_core::{
    AudioFormat, AudioFrame, ColorMatrix, ColorRange, MediaError, PixelFormat, Pts90k, VideoFormat,
    VideoFrame, BUFFER_ALIGNMENT, SIGNAL_LOSS_TIMEOUT,
};

#[derive(Default)]
pub(super) struct Stream {
    epoch: Option<(i64, i64)>,
    last: Option<(Instant, i64, VideoFormat)>,
    video_seq: u64,
    audio_seq: u64,
    next_video: i64,
    next_audio: i64,
    video_remainder: i64,
    audio_remainder: i64,
    min_video: i64,
    min_audio: i64,
}

impl Stream {
    pub(super) fn reset(&mut self) {
        self.epoch = None;
        self.last = None;
        self.video_remainder = 0;
        self.audio_remainder = 0;
    }

    fn timestamp(&mut self, raw: i64, next: i64, minimum: i64) -> Pts90k {
        if raw < 0 {
            return Pts90k(next);
        }
        let (base, start) = *self
            .epoch
            .get_or_insert((raw, self.next_video.max(self.next_audio)));
        Pts90k(start.saturating_add(raw.saturating_sub(base)).max(minimum))
    }

    fn video_time(&mut self, raw: i64, num: i64, den: i64) -> Pts90k {
        // A 59.94 Hz source alternates 1501 and 1502 ticks. A rounded
        // nominal period must never be a lower bound for real timestamps.
        let pts = self.timestamp(raw, self.next_video, self.min_video);
        self.min_video = pts.0.saturating_add(1);
        let total = 90_000 * den + self.video_remainder;
        self.next_video = pts.0.saturating_add((total / num).max(1));
        self.video_remainder = total % num;
        pts
    }

    pub(super) fn video(
        &mut self,
        session: &Session,
        f: &Frame,
        src: &[u8],
        now: Instant,
    ) -> Result<VideoFormat, MediaError> {
        if f.pixel_format != session.expected {
            return Err(MediaError::UnsupportedFormat);
        }
        let format = VideoFormat {
            width: f.width,
            height: f.height,
            pixel_format: if f.pixel_format == 0 {
                PixelFormat::Uyvy422
            } else {
                PixelFormat::V210
            },
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(f64::from(f.fps_num) / f64::from(f.fps_den)),
        };
        let duration =
            (90_000 * i64::from(f.fps_den) + i64::from(f.fps_num) / 2) / i64::from(f.fps_num);
        if duration == 0 {
            return Err(MediaError::InvalidSourceFps);
        }
        if let Some((at, raw, mode)) = self.last {
            let delta = f.video_pts.saturating_sub(raw);
            if format != mode
                || now.duration_since(at) > SIGNAL_LOSS_TIMEOUT
                || (raw >= 0 && delta <= 0)
            {
                self.reset();
            } else if raw >= 0 && delta > duration * 3 / 2 {
                let gaps = delta.saturating_add(duration / 2) / duration - 1;
                session.metrics.gaps.fetch_add(gaps.unsigned_abs(), Relaxed);
            }
        }
        let pts = self.video_time(f.video_pts, i64::from(f.fps_num), i64::from(f.fps_den));
        self.last = Some((now, f.video_pts, format));
        let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
        let stride = f.stride as usize;
        let width = format.compute_layout(1)?.strides[0];
        if stride < width {
            return Err(MediaError::UnsupportedFormat);
        }
        let mut lease = session
            .pools
            .video
            .try_acquire()
            .ok_or(MediaError::PoolExhausted)?;
        let available = lease.len();
        let dst = lease.as_mut_slice().get_mut(..layout.total_bytes).ok_or(
            MediaError::BufferTooSmall {
                required: layout.total_bytes,
                available,
            },
        )?;
        let copying = Instant::now();
        if stride == layout.strides[0] && stride == width {
            dst.copy_from_slice(src);
        } else {
            for (to, from) in dst
                .chunks_exact_mut(layout.strides[0])
                .zip(src.chunks_exact(stride))
            {
                to[..width].copy_from_slice(&from[..width]);
                to[width..].fill(0);
            }
        }
        Session::time_phase(copying, &session.metrics.copy);
        let frame = VideoFrame::new(
            lease.into_shared(),
            format,
            BUFFER_ALIGNMENT,
            pts,
            now,
            self.video_seq,
        )?;
        self.video_seq += 1;
        if !session.sender.try_push_video(frame) {
            return Err(MediaError::QueueFull);
        }
        Ok(format)
    }

    pub(super) fn audio(
        &mut self,
        session: &Session,
        f: &Frame,
        pcm: &[u8],
        now: Instant,
    ) -> Result<(), MediaError> {
        let channels = f.audio_channels as usize;
        if session.pair * 2 + 1 >= channels {
            return Err(MediaError::InvalidAudioFormat);
        }
        let step = f.audio_bits as usize / 8;
        let offset = session.pair * 2 * step;
        let mut pts = self.timestamp(f.audio_pts, self.next_audio, self.min_audio);
        // DMA may batch multiple audio periods. Split to fit the 1920-sample
        // pool preset and carry the fractional 90 kHz tick between blocks.
        for chunk in pcm.chunks(channels * step * 1920) {
            let mut lease = session
                .pools
                .audio
                .try_acquire()
                .ok_or(MediaError::PoolExhausted)?;
            let samples = chunk.len() / (channels * step);
            let available = lease.len();
            let out =
                lease
                    .as_mut_slice()
                    .get_mut(..samples * 8)
                    .ok_or(MediaError::BufferTooSmall {
                        required: samples * 8,
                        available,
                    })?;
            for (sample, stereo) in chunk
                .chunks_exact(channels * step)
                .zip(out.chunks_exact_mut(8))
            {
                let pair = &sample[offset..];
                for (bytes, dst) in pair.chunks_exact(step).zip(stereo.chunks_exact_mut(4)) {
                    #[allow(clippy::cast_precision_loss)]
                    let value = if step == 2 {
                        f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0
                    } else {
                        i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                            / 2_147_483_648.0
                    };
                    dst.copy_from_slice(&value.to_le_bytes());
                }
            }
            let audio = AudioFrame::new(
                lease.into_shared(),
                AudioFormat::STEREO_48K,
                samples,
                pts,
                now,
                self.audio_seq,
            )?;
            self.audio_seq += 1;
            self.min_audio = pts.0.saturating_add(1);
            let ticks = i64::try_from(samples).map_err(|_| MediaError::SizeOverflow)? * 15
                + self.audio_remainder;
            self.next_audio = pts.0.saturating_add(ticks / 8);
            self.audio_remainder = ticks % 8;
            pts = Pts90k(self.next_audio);
            session.sender.try_push_audio(audio)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_fractional_rate_with_and_without_hardware_timestamps() {
        let mut stamped = Stream::default();
        let mut synthesized = Stream::default();
        for n in 0..=54_000 {
            let expected = n * 3003 / 2;
            assert_eq!(
                stamped.video_time(900_000 + expected, 60_000, 1001),
                Pts90k(expected)
            );
            assert_eq!(synthesized.video_time(-1, 60_000, 1001), Pts90k(expected));
        }
        let next = stamped.next_video;
        stamped.reset();
        assert_eq!(stamped.video_time(0, 25, 1), Pts90k(next));
        assert_eq!(stamped.video_time(3600, 25, 1), Pts90k(next + 3600));
    }
}
