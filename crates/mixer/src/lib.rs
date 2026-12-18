//! Single-clock, four-channel mixer. The engine is also usable without a window or a GPU.
#![forbid(unsafe_code)]

use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};

use skmix_core::{
    ChannelId, ColorMatrix, ColorRange, FramePool, FrameRate, MediaError, PixelFormat, Pts90k,
    VideoFormat, VideoFrame, BUFFER_ALIGNMENT,
};

pub mod cpu;
mod demand;
pub use demand::{UyvyDemand, UyvyLease};
mod engine;
mod session;
pub use engine::{BackendChoice, MixerEngine};
pub use session::{MixerSession, MixerSink, MixerThread};
#[cfg(feature = "gpu")]
pub mod gpu;
#[cfg(feature = "gpu")]
pub use gpu::GpuViews;

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const SLATE: usize = 4;
pub const NV12_STRIDE: usize = 2048;
pub const UYVY_STRIDE: usize = 3840;
pub const NV12_BYTES: usize = NV12_STRIDE * HEIGHT as usize * 3 / 2;
pub const UYVY_BYTES: usize = UYVY_STRIDE * HEIGHT as usize;

/// Metadata travels through the readback ring with the submitted frame, never
/// with the later clock tick that happens to complete the transfer.
#[derive(Clone, Copy, Debug)]
pub struct RenderJob {
    pub sequence: u64,
    pub pts: Pts90k,
    pub instant: Instant,
    pub program: ChannelId,
    pub slates: [bool; 4],
    pub uyvy: bool,
    pub fps: FrameRate,
}

impl RenderJob {
    #[must_use]
    pub const fn source(self) -> usize {
        let index = self.program.index();
        if self.slates[index] {
            SLATE
        } else {
            index
        }
    }

    fn wrap(
        self,
        buf: skmix_core::PooledBuffer,
        pixel_format: PixelFormat,
    ) -> Result<VideoFrame, MediaError> {
        let format = VideoFormat {
            width: WIDTH,
            height: HEIGHT,
            pixel_format,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(f64::from(self.fps.fps_num())),
        };
        VideoFrame::new(
            buf.into_shared(),
            format,
            BUFFER_ALIGNMENT,
            self.pts,
            self.instant,
            self.sequence,
        )
    }
}

#[derive(Clone, Debug)]
pub struct ProgramFrame {
    pub job: RenderJob,
    /// Lanes requested when submitted, in stream / independent record order.
    pub nv12_lanes: [bool; 2],
    /// Full-rate Program. Uses the independent quantizer while REC is active.
    pub nv12: VideoFrame,
    /// Stream-only quantization, or the result of GPU blend on the second
    /// tick of a pair, stamped with its first PTS and half-rate sequence.
    pub stream_nv12: Option<VideoFrame>,
    pub uyvy: Option<VideoFrame>,
    pub gpu_ns: Option<u64>,
}

#[derive(Clone)]
pub struct ProgramPools {
    pub nv12: FramePool,
    pub uyvy: FramePool,
    stream: Arc<OnceLock<FramePool>>,
}

impl ProgramPools {
    /// # Panics
    /// The capacity of each pool must be nonzero.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            nv12: FramePool::new("program-nv12", capacity, NV12_BYTES),
            uyvy: FramePool::new("program-uyvy", capacity, UYVY_BYTES),
            stream: Arc::default(),
        }
    }

    /// Created once before playback only for separate stream conversions.
    #[must_use]
    pub fn stream_nv12(&self) -> Option<&FramePool> {
        self.stream.get()
    }

    #[cfg(feature = "gpu")]
    fn prepare_stream(&self) {
        self.stream
            .get_or_init(|| FramePool::new("stream-nv12", self.nv12.stats().capacity, NV12_BYTES));
    }

    /// Acquire both leases before touching either plane. A full optional
    /// consumer cannot cause a partially published pair.
    ///
    /// # Errors
    /// Returns pool pressure, invalid layout or undersized storage.
    pub fn pack(
        &self,
        job: RenderJob,
        gpu_ns: Option<u64>,
        write: impl FnOnce(&mut [u8], Option<&mut [u8]>),
    ) -> Result<ProgramFrame, MediaError> {
        let mut yuv = self.nv12.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let mut packed = if job.uyvy {
            Some(self.uyvy.try_acquire().ok_or(MediaError::PoolExhausted)?)
        } else {
            None
        };
        let plane = |buf: &mut skmix_core::PooledBuffer, size| {
            if buf.len() < size {
                Err(MediaError::BufferTooSmall {
                    required: size,
                    available: buf.len(),
                })
            } else {
                Ok(())
            }
        };
        plane(&mut yuv, NV12_BYTES)?;
        if let Some(ref mut p) = packed {
            plane(p, UYVY_BYTES)?;
        }
        write(
            &mut yuv.as_mut_slice()[..NV12_BYTES],
            packed.as_mut().map(|p| &mut p.as_mut_slice()[..UYVY_BYTES]),
        );
        Ok(ProgramFrame {
            job,
            nv12_lanes: [true; 2],
            nv12: job.wrap(yuv, PixelFormat::Nv12)?,
            stream_nv12: None,
            uyvy: packed
                .map(|p| job.wrap(p, PixelFormat::Uyvy422))
                .transpose()?,
            gpu_ns,
        })
    }
}

/// Validate plane lengths before indexing Rust slices or sending offsets to WGSL.
///
/// # Errors
/// Invalid dimensions, fps, overlapping NV12 planes, arithmetic overflow or
/// a plane outside the initialized portion of the lease are rejected.
pub fn validate_frame(frame: &VideoFrame) -> Result<(), MediaError> {
    let f = frame.format;
    if f.width > 8192 || f.height > 4320 {
        return Err(MediaError::UnsupportedFormat);
    }
    let minimum = f.compute_layout(1)?;
    let available = frame.buffer.len().min(frame.valid_bytes);
    let mut end = 0;
    for (index, &stride) in minimum.strides.iter().enumerate().take(2) {
        if stride == 0 {
            break;
        }
        let rows = (f.height as usize) >> index;
        if frame.strides[index] < stride || frame.plane_offsets[index] < end {
            return Err(MediaError::UnsupportedFormat);
        }
        end = frame.strides[index]
            .checked_mul(rows)
            .and_then(|n| n.checked_add(frame.plane_offsets[index]))
            .ok_or(MediaError::SizeOverflow)?;
        if end > available {
            return Err(MediaError::BufferTooSmall {
                required: end,
                available,
            });
        }
    }
    if frame.valid_bytes > frame.buffer.len() {
        return Err(MediaError::BufferTooSmall {
            required: frame.valid_bytes,
            available,
        });
    }
    Ok(())
}
