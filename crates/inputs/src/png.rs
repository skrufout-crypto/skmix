//! Static native-size PNG, decoded once per start. Publication only clones Arcs.

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use image::{codecs::png::PngDecoder, ColorType, DynamicImage, ImageDecoder, Limits};
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, FrameRate, InputSender, InputStatus, MediaError,
    PooledBuffer, VideoFormat, VideoFrame, VideoInput, BUFFER_ALIGNMENT,
};

use crate::{
    test_pattern::{frame_time, rgba_format, send_audio, writable},
    worker::{StopToken, Worker},
    InputPools,
};

pub struct PngInput {
    worker: Worker,
    pools: InputPools,
    path: PathBuf,
    fps: FrameRate,
}

impl PngInput {
    #[must_use]
    pub fn new(id: ChannelId, pools: InputPools, path: PathBuf, fps: FrameRate) -> Self {
        Self {
            worker: Worker::new(id),
            pools,
            path,
            fps,
        }
    }
}

impl VideoInput for PngInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        let pools = self.pools.clone();
        let path = self.path.clone();
        let fps = self.fps;
        self.worker
            .start(sender, move |tx, stop| run(&path, fps, &pools, &tx, &stop))
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

fn png_error(error: &image::ImageError) -> MediaError {
    MediaError::InvalidConfig(format!("PNG decode failed: {error}"))
}

fn decode(
    path: &Path,
    fps: FrameRate,
    buffer: &mut PooledBuffer,
) -> Result<VideoFormat, MediaError> {
    let file = File::open(path)
        .map_err(|error| MediaError::InvalidConfig(format!("cannot open PNG: {error}")))?;
    let decoder = PngDecoder::with_limits(BufReader::new(file), Limits::default())
        .map_err(|error| png_error(&error))?;
    let (width, height) = decoder.dimensions();
    let format = rgba_format(width, height, fps.fps_num());
    let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
    let output = writable(buffer, layout.total_bytes)?;
    let packed = width as usize * 4;
    let stride = layout.strides[0];
    if decoder.color_type() == ColorType::Rgba8 {
        // Decode directly into the lease. Expand padded rows backwards in place.
        decoder
            .read_image(&mut output[..packed * height as usize])
            .map_err(|error| png_error(&error))?;
        if packed != stride {
            for y in (0..height as usize).rev() {
                output.copy_within(y * packed..(y + 1) * packed, y * stride);
                output[y * stride + packed..(y + 1) * stride].fill(0);
            }
        }
    } else {
        // Normalise grayscale, RGB and 16-bit samples at startup only.
        let rgba = DynamicImage::from_decoder(decoder)
            .map_err(|error| png_error(&error))?
            .into_rgba8();
        for (row, src) in output
            .chunks_exact_mut(stride)
            .zip(rgba.as_raw().chunks_exact(packed))
        {
            row[..packed].copy_from_slice(src);
            row[packed..].fill(0);
        }
    }
    Ok(format)
}

fn run(
    path: &Path,
    fps: FrameRate,
    pools: &InputPools,
    tx: &InputSender,
    stop: &StopToken,
) -> Result<(), MediaError> {
    if stop.is_stopped() {
        return Ok(());
    }
    let mut buffer = pools.video.try_acquire().ok_or(MediaError::PoolExhausted)?;
    let format = decode(path, fps, &mut buffer)?;
    let pixels = buffer.into_shared();
    let count = fps.samples_per_frame_48k();
    let mut silence = pools.audio.try_acquire().ok_or(MediaError::PoolExhausted)?;
    writable(&mut silence, count * 8)?.fill(0);
    let silence = silence.into_shared();
    tx.set_status(InputStatus::Active { format });
    let epoch = Instant::now();
    for sequence in 0.. {
        let (elapsed, pts) = frame_time(sequence, fps.fps_num())?;
        // No busy wait for still images.
        if !stop.wait_until(epoch + elapsed) {
            break;
        }
        let capture = Instant::now();
        tx.push_file_video(VideoFrame::new(
            Arc::clone(&pixels),
            format,
            BUFFER_ALIGNMENT,
            pts,
            capture,
            sequence,
        )?);
        send_audio(
            tx,
            AudioFrame::new(
                Arc::clone(&silence),
                AudioFormat::STEREO_48K,
                count,
                pts,
                capture,
                sequence,
            )?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::FramePool;

    #[test]
    fn undersized_pool_rejects_native_png_before_decoding_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        image::RgbaImage::new(65, 1).save(&path).unwrap();
        let pool = FramePool::new("tiny", 1, 256);
        let mut lease = pool.try_acquire().unwrap();
        lease.as_mut_slice().fill(42);
        assert!(matches!(
            decode(&path, FrameRate::Fps60, &mut lease),
            Err(MediaError::BufferTooSmall {
                required: 512,
                available: 256
            })
        ));
        assert!(lease.as_slice().iter().all(|&v| v == 42));
    }
}
