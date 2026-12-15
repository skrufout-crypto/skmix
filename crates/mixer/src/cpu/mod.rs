//! Safe, headless program renderer. Each slot owns a reusable copy of the
//! source bytes. Only the selected, changed image is decoded and resampled.

mod color;
pub(crate) mod scale;

use skmix_core::{MediaError, VideoFormat, VideoFrame};

use crate::{validate_frame, ProgramFrame, ProgramPools, RenderJob, HEIGHT, SLATE, WIDTH};
use color::Conversion;
use scale::Axis;

type Pixel = [f32; 3];
const BLACK: Pixel = [16.0, 128.0, 128.0];
const PIXELS: usize = WIDTH as usize * HEIGHT as usize;

struct Image {
    format: VideoFormat,
    strides: [usize; 3],
    offsets: [usize; 3],
    bytes: Vec<u8>,
    resize: Option<Resize>,
}

impl Image {
    fn line(&self, plane: usize, row: usize) -> &[u8] {
        let stride = self.strides[plane];
        let start = self.offsets[plane] + row * stride;
        &self.bytes[start..start + stride]
    }

    fn render(&self, dest: &mut [Pixel], scratch: &mut [Pixel]) {
        let conversion = Conversion::new(self.format);
        if let Some(resize) = &self.resize {
            resize.render(self, &conversion, dest, scratch);
        } else {
            // Native 1080p never touches the filter or intermediate surface.
            for (y, line) in dest.chunks_exact_mut(WIDTH as usize).enumerate() {
                conversion.row(self, y, line);
            }
        }
    }
}

struct Resize {
    rect: [usize; 4],
    columns: Axis,
    rows: Axis,
}

impl Resize {
    fn for_source(format: VideoFormat) -> Option<Self> {
        if (format.width, format.height) == (WIDTH, HEIGHT) {
            return None;
        }
        let rect = scale::fit(format.width, format.height, WIDTH, HEIGHT);
        Some(Self {
            rect: rect.map(|n| n as usize),
            columns: Axis::new(format.width, rect[2]),
            rows: Axis::new(format.height, rect[3]),
        })
    }

    fn render(
        &self,
        image: &Image,
        conversion: &Conversion,
        dest: &mut [Pixel],
        scratch: &mut [Pixel],
    ) {
        let [left, top, width, height] = self.rect;
        let (line, filtered) = scratch.split_at_mut(image.format.width as usize);
        let filtered = &mut filtered[..width * image.format.height as usize];
        for (y, target) in filtered.chunks_exact_mut(width).enumerate() {
            conversion.row(image, y, line);
            for (x, pixel) in target.iter_mut().enumerate() {
                let (start, kernel) = self.columns.window(x);
                let mut value = [0.0; 3];
                for (&weight, &sample) in kernel.iter().zip(&line[start..]) {
                    accumulate(&mut value, sample, weight);
                }
                *pixel = value;
            }
        }
        if width != WIDTH as usize || height != HEIGHT as usize {
            dest.fill(BLACK);
        }
        for y in 0..height {
            let offset = (top + y) * WIDTH as usize + left;
            let target = &mut dest[offset..offset + width];
            target.fill([0.0; 3]);
            let (start, kernel) = self.rows.window(y);
            // Each contributing row is consumed consecutively for cache locality.
            for (&weight, row) in kernel
                .iter()
                .zip(filtered[start * width..].chunks_exact(width))
            {
                for (value, &sample) in target.iter_mut().zip(row) {
                    accumulate(value, sample, weight);
                }
            }
        }
    }
}

impl Axis {
    fn window(&self, index: usize) -> (usize, &[f32]) {
        let start = self.first[index] as usize;
        let offset = self.taps as usize * index;
        (
            start,
            &self.weights[offset..offset + self.counts[index] as usize],
        )
    }
}

fn accumulate(value: &mut Pixel, sample: Pixel, weight: f32) {
    value[0] += sample[0] * weight;
    value[1] += sample[1] * weight;
    value[2] += sample[2] * weight;
}

/// CPU renderer with a single submitted frame and a shared scaling workspace.
pub struct CpuBackend {
    slots: [Option<Image>; SLATE + 1],
    scratch: Vec<Pixel>,
    program: Vec<Pixel>,
    current: Option<usize>,
    pending: Option<RenderJob>,
}

impl CpuBackend {
    /// # Errors
    /// Returns an error if the program workspace cannot be allocated.
    pub fn new() -> Result<Self, MediaError> {
        let mut program = Vec::new();
        program
            .try_reserve_exact(PIXELS)
            .map_err(|_| MediaError::SizeOverflow)?;
        program.resize(PIXELS, BLACK);
        Ok(Self {
            slots: std::array::from_fn(|_| None),
            scratch: Vec::new(),
            program,
            current: None,
            pending: None,
        })
    }

    /// Replace the source stored in this slot without retaining a capture lease.
    /// Storage grows on the first frame or a new, larger geometry.
    ///
    /// # Errors
    /// Rejects invalid slots, malformed source layouts or allocation failure.
    pub fn upload(&mut self, slot: usize, frame: &VideoFrame) -> Result<(), MediaError> {
        let target = self
            .slots
            .get_mut(slot)
            .ok_or(MediaError::UnsupportedFormat)?;
        validate_frame(frame)?;
        let format = frame.format;
        let new_shape = target.as_ref().is_none_or(|old| {
            (old.format.width, old.format.height) != (format.width, format.height)
        });
        let resize = if new_shape {
            let resize = Resize::for_source(format);
            if let Some(resize) = &resize {
                let needed = format.width as usize + resize.rect[2] * format.height as usize;
                let additional = needed.saturating_sub(self.scratch.len());
                if additional != 0 {
                    self.scratch
                        .try_reserve_exact(additional)
                        .map_err(|_| MediaError::SizeOverflow)?;
                    self.scratch.resize(needed, [0.0; 3]);
                }
            }
            resize
        } else {
            None
        };
        let image = if let Some(image) = target.as_mut() {
            image
                .bytes
                .try_reserve_exact(frame.valid_bytes.saturating_sub(image.bytes.len()))
                .map_err(|_| MediaError::SizeOverflow)?;
            if new_shape {
                image.resize = resize;
            }
            image
        } else {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(frame.valid_bytes)
                .map_err(|_| MediaError::SizeOverflow)?;
            target.insert(Image {
                format,
                strides: frame.strides,
                offsets: frame.plane_offsets,
                bytes,
                resize,
            })
        };
        image.bytes.clear();
        image
            .bytes
            .extend_from_slice(&frame.buffer.as_slice()[..frame.valid_bytes]);
        image.strides = frame.strides;
        image.offsets = frame.plane_offsets;
        image.format = format;
        if self.current == Some(slot) {
            self.current = None;
        }
        Ok(())
    }

    /// Snapshot the selected program. Later uploads cannot change this job.
    ///
    /// # Errors
    /// Returns queue pressure or a missing input if no source was uploaded.
    pub fn submit(&mut self, job: RenderJob) -> Result<(), MediaError> {
        if self.pending.is_some() {
            return Err(MediaError::QueueFull);
        }
        let slot = job.source();
        if self.current != Some(slot) {
            let source = self.slots[slot].as_ref().ok_or(MediaError::SignalLost)?;
            source.render(&mut self.program, &mut self.scratch);
            self.current = Some(slot);
        }
        self.pending = Some(job);
        Ok(())
    }

    /// Pack a pending submission into the caller's aligned output pools.
    ///
    /// # Errors
    /// Propagates output pool capacity and layout errors.
    pub fn poll(&mut self, pools: &ProgramPools) -> Result<Option<ProgramFrame>, MediaError> {
        let Some(job) = self.pending.take() else {
            return Ok(None);
        };
        pools
            .pack(job, None, |nv12, uyvy| {
                color::pack(&self.program, nv12, uyvy);
            })
            .map(Some)
    }
}
