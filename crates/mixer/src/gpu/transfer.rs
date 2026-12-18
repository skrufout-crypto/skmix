//! A transfer slot belongs to one submission until all its mappings complete.
//! CPU access to a mapped page never overlaps a GPU copy.

use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};

use skmix_core::{MediaError, PixelFormat};
use wgpu::{Buffer, BufferUsages as Usage, CommandEncoder, Device, MapMode};

use super::blend::StreamFrame;
use crate::{ProgramFrame, ProgramPools, RenderJob, NV12_BYTES, UYVY_BYTES};

pub(super) const RING: usize = 3;
pub(super) const PACKED_BYTES: u64 = (NV12_BYTES + UYVY_BYTES) as u64;
const TIMING_BYTES: u64 = 16;
const PENDING: u8 = 0;
const MAPPED: u8 = 1;
const FAILED: u8 = 2;

pub(super) fn buffer(device: &Device, name: &str, size: u64, usage: Usage) -> Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(name),
        size,
        usage,
        mapped_at_creation: usage.contains(Usage::MAP_WRITE),
    })
}

pub(super) struct Page {
    buffer: Buffer,
    status: Arc<AtomicU8>,
}

impl Page {
    pub(super) fn upload(device: &Device, bytes: u64) -> Self {
        Self {
            buffer: buffer(device, "upload", bytes, Usage::MAP_WRITE | Usage::COPY_SRC),
            status: Arc::new(AtomicU8::new(MAPPED)),
        }
    }

    pub(super) fn write(&self, bytes: &[u8]) -> Result<(), MediaError> {
        if !self.ready()? {
            return Err(MediaError::QueueFull);
        }
        let mut target = self.buffer.slice(..).get_mapped_range_mut();
        let (body, padding) = target.split_at_mut(bytes.len());
        body.copy_from_slice(bytes);
        padding.fill(0);
        Ok(())
    }

    pub(super) fn copy_to(&self, encoder: &mut CommandEncoder, raw: &Buffer) {
        self.buffer.unmap();
        encoder.copy_buffer_to_buffer(&self.buffer, 0, raw, 0, raw.size());
    }

    pub(super) fn ready(&self) -> Result<bool, MediaError> {
        match self.status.load(Ordering::Acquire) {
            PENDING => Ok(false),
            MAPPED => Ok(true),
            _ => Err(MediaError::DeviceUnavailable),
        }
    }

    pub(super) fn remap(&self, mode: MapMode) {
        self.status.store(PENDING, Ordering::Release);
        let state = Arc::clone(&self.status);
        self.buffer.slice(..).map_async(mode, move |result| {
            state.store(
                if result.is_ok() { MAPPED } else { FAILED },
                Ordering::Release,
            );
        });
    }
}

pub(super) struct Timer {
    queries: wgpu::QuerySet,
    resolve: Buffer,
    period_ns: f64,
}

impl Timer {
    pub(super) fn new(device: &Device, queue: &wgpu::Queue) -> Option<Self> {
        device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
            .then(|| Self {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("video timestamps"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                }),
                resolve: buffer(
                    device,
                    "timestamps",
                    TIMING_BYTES,
                    Usage::QUERY_RESOLVE | Usage::COPY_SRC,
                ),
                period_ns: f64::from(queue.get_timestamp_period()),
            })
    }

    pub(super) fn writes(&self) -> wgpu::ComputePassTimestampWrites<'_> {
        wgpu::ComputePassTimestampWrites {
            query_set: &self.queries,
            beginning_of_pass_write_index: Some(0),
            end_of_pass_write_index: Some(1),
        }
    }

    fn elapsed(&self, bytes: &[u8]) -> Option<u64> {
        let start = u64::from_ne_bytes(bytes[..8].try_into().ok()?);
        let stop = u64::from_ne_bytes(bytes[8..].try_into().ok()?);
        let ticks = u32::try_from(stop.checked_sub(start)?).ok()?;
        let time = Duration::try_from_secs_f64(f64::from(ticks) * self.period_ns * 1e-9).ok()?;
        u64::try_from(time.as_nanos()).ok()
    }
}

pub(super) struct Readback {
    page: Page,
    job: Option<(RenderJob, [bool; 2])>,
    stream: Option<RenderJob>,
}

impl Readback {
    pub(super) fn new(device: &Device, separate: bool) -> Self {
        let stream_bytes = if separate { NV12_BYTES as u64 } else { 0 };
        Self {
            page: Page {
                buffer: buffer(
                    device,
                    "program readback",
                    PACKED_BYTES + TIMING_BYTES + stream_bytes,
                    Usage::MAP_READ | Usage::COPY_DST,
                ),
                status: Arc::new(AtomicU8::new(PENDING)),
            },
            job: None,
            stream: None,
        }
    }

    pub(super) fn copy(
        &mut self,
        encoder: &mut CommandEncoder,
        packed: &Buffer,
        timer: Option<&Timer>,
        uyvy: bool,
        stream: Option<StreamFrame<'_>>,
    ) {
        let bytes = if uyvy {
            PACKED_BYTES
        } else {
            NV12_BYTES as u64
        };
        encoder.copy_buffer_to_buffer(packed, 0, &self.page.buffer, 0, bytes);
        if let Some(timer) = timer {
            encoder.resolve_query_set(&timer.queries, 0..2, &timer.resolve, 0);
            encoder.copy_buffer_to_buffer(
                &timer.resolve,
                0,
                &self.page.buffer,
                bytes,
                TIMING_BYTES,
            );
        }
        // Both outputs share one asynchronous mapping and one GPU fence.
        self.stream = stream.map(|frame| {
            encoder.copy_buffer_to_buffer(
                frame.packed,
                0,
                &self.page.buffer,
                bytes + TIMING_BYTES,
                NV12_BYTES as u64,
            );
            frame.job
        });
    }

    pub(super) fn request(&mut self, job: RenderJob, lanes: [bool; 2]) {
        self.job = Some((job, lanes));
        self.page.remap(MapMode::Read);
    }

    pub(super) fn ready(&self) -> Result<bool, MediaError> {
        self.page.ready()
    }

    pub(super) fn take(
        &mut self,
        timer: Option<&Timer>,
        pools: &ProgramPools,
    ) -> Result<ProgramFrame, MediaError> {
        let (job, lanes) = self.job.take().ok_or(MediaError::Disconnected)?;
        let size = NV12_BYTES + if job.uyvy { UYVY_BYTES } else { 0 };
        let bytes = self.page.buffer.slice(..).get_mapped_range();
        let gpu_ns = timer.and_then(|t| t.elapsed(&bytes[size..size + 16]));
        let frame = pools.pack(job, gpu_ns, |nv12, uyvy| {
            nv12.copy_from_slice(&bytes[..NV12_BYTES]);
            if let Some(uyvy) = uyvy {
                uyvy.copy_from_slice(&bytes[NV12_BYTES..size]);
            }
        });
        let stream = self.stream.take();
        let frame = frame.and_then(|mut native| {
            native.nv12_lanes = lanes;
            let Some(stamp) = stream else {
                return Ok(native);
            };
            let pool = pools.stream_nv12().ok_or(MediaError::Disconnected)?;
            if let Some(mut dst) = pool.try_acquire() {
                let start = size + 16;
                dst.as_mut_slice()
                    .copy_from_slice(&bytes[start..start + NV12_BYTES]);
                native.stream_nv12 = Some(stamp.wrap(dst, PixelFormat::Nv12)?);
            } else {
                // Never drop or block independent recording on a slow encoder.
                // Nor substitute its quantizer for the missing stream frame.
                native.nv12_lanes[0] = false;
                let drops = pool.stats().acquire_failures;
                if drops.is_power_of_two() {
                    tracing::warn!(drops, "stream NV12 pool exhausted");
                }
            }
            Ok(native)
        });
        drop(bytes);
        self.page.buffer.unmap();
        frame
    }
}
