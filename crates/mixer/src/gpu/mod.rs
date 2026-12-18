//! Shared, off-screen compute backend. Device handles and 1080p surfaces are
//! stable throughout a session. A cut selects a binding, never a texture copy.

mod blend;
mod processing;
#[cfg(test)]
mod tests;
mod transfer;

use std::sync::Arc;

use skmix_config::{DitherMode, StreamFpsMode};
use skmix_core::{MediaError, VideoFrame};
use wgpu::{Adapter, Backends, BufferUsages as Usage, Device, Queue, TextureView};

use crate::{ProgramFrame, ProgramPools, RenderJob, SLATE};
use blend::StreamPack;
use processing::{Pipelines, Surface};
use transfer::{buffer, Readback, Timer, PACKED_BYTES, RING};

// A slow swapchain can hold the device fence across multiple 60p ticks.
// Reserve extra *upload* pages only for a views-only consumer. The packed
// download ring and its three-frame admission limit stay unchanged.
const VIEW_PAGES: usize = RING * 2;

/// Shared device and sampled 1920x1080 RGBA16F views for GUI and HDMI.
/// The pointers select live GPU surfaces, not immutable frame snapshots.
#[derive(Clone, Debug)]
pub struct GpuViews {
    pub instance: Arc<wgpu::Instance>,
    pub adapter: Arc<Adapter>,
    pub device: Arc<Device>,
    pub queue: Arc<Queue>,
    pub inputs: [Arc<TextureView>; 4],
    pub program: Arc<TextureView>,
}

#[cfg(feature = "mem-diag")]
impl GpuViews {
    /// Sample on a telemetry thread even when the GUI has taken the latest
    /// frame. A weak device reference cannot delay teardown of GPU resources.
    pub fn allocator_probe(&self) -> impl Fn() -> Option<[u64; 4]> + Send + Sync + 'static {
        let device = Arc::downgrade(&self.device);
        move || {
            let report = device.upgrade()?.generate_allocator_report()?;
            Some([
                report.total_allocated_bytes,
                report.total_reserved_bytes,
                report.allocations.len() as u64,
                report.blocks.len() as u64,
            ])
        }
    }
}

pub struct GpuBackend {
    instance: Arc<wgpu::Instance>,
    download: [bool; VIEW_PAGES],
    upload_pages: usize,
    adapter: Arc<Adapter>,
    device: Arc<Device>,
    queue: Arc<Queue>,
    pipelines: Pipelines,
    surfaces: [Surface; SLATE + 1],
    packed: wgpu::Buffer,
    stream: Option<StreamPack>,
    dither: [DitherMode; 2],
    timer: Option<Timer>,
    readbacks: [Readback; RING],
    first: usize,
    pending: usize,
}

fn open() -> Result<(wgpu::Instance, Adapter, Device, Queue), MediaError> {
    let order = if cfg!(target_os = "windows") {
        [Backends::DX12, Backends::VULKAN]
    } else {
        [Backends::VULKAN, Backends::METAL]
    };
    for backends in order {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let Some(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            }))
        else {
            continue;
        };
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            continue;
        }
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: adapter
                .limits()
                .max_storage_buffer_binding_size
                .min(256 << 20),
            ..wgpu::Limits::default()
        };
        let desc = wgpu::DeviceDescriptor {
            label: Some("SKMIX"),
            required_features: adapter.features() & wgpu::Features::TIMESTAMP_QUERY,
            required_limits: limits,
            ..Default::default()
        };
        match pollster::block_on(adapter.request_device(&desc, None)) {
            Ok((device, queue)) => {
                tracing::info!(name = %info.name, backend = ?info.backend, timestamps = !desc.required_features.is_empty(), "mixer GPU");
                return Ok((instance, adapter, device, queue));
            }
            Err(error) => tracing::warn!(%error, "GPU request failed"),
        }
    }
    Err(MediaError::DeviceUnavailable)
}

impl GpuBackend {
    /// Create a single hardware context, preferring DX12 on Windows and Vulkan on Linux.
    ///
    /// # Errors
    /// Returns an error if no hardware adapter can run the pipelines.
    pub fn new() -> Result<Self, MediaError> {
        let (instance, adapter, device, queue) = open()?;
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipelines = Pipelines::new(&device);
        let packed = buffer(
            &device,
            "NV12 + optional UYVY",
            PACKED_BYTES,
            Usage::STORAGE | Usage::COPY_SRC,
        );
        let surfaces = std::array::from_fn(|_| Surface::new(&device, &pipelines, &packed));
        let timer = Timer::new(&device, &queue);
        let readbacks = std::array::from_fn(|_| Readback::new(&device, false));
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            return Err(MediaError::Fatal(error.to_string()));
        }
        Ok(Self {
            instance: Arc::new(instance),
            adapter: Arc::new(adapter),
            download: [false; VIEW_PAGES],
            upload_pages: RING,
            device: Arc::new(device),
            queue: Arc::new(queue),
            pipelines,
            surfaces,
            packed,
            stream: None,
            dither: [DitherMode::StaticOrdered; 2],
            timer,
            readbacks,
            first: 0,
            pending: 0,
        })
    }

    pub(super) fn set_stream(
        &mut self,
        mode: StreamFpsMode,
        dither: [DitherMode; 2],
        pools: &ProgramPools,
    ) -> Result<(), MediaError> {
        debug_assert_eq!(self.pending, 0);
        self.dither = dither;
        let separate = mode == StreamFpsMode::HalfRateBlend || dither[0] != dither[1];
        let resize = separate != self.stream.is_some();
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        self.stream = separate.then(|| {
            pools.prepare_stream();
            StreamPack::new(
                &self.device,
                self.pipelines.nv12(dither[0]),
                &self.surfaces,
                mode,
            )
        });
        if resize {
            self.readbacks = std::array::from_fn(|_| Readback::new(&self.device, separate));
        }
        if let Some(error) = pollster::block_on(self.device.pop_error_scope()) {
            return Err(MediaError::Fatal(error.to_string()));
        }
        Ok(())
    }

    /// Copy a changed input into the mapped page owned by the next submission.
    /// The caller can release its frame immediately. Slot four holds the slate.
    ///
    /// # Errors
    /// Rejects invalid frames, unknown slots and a full transfer ring.
    pub fn upload(&mut self, slot: usize, frame: &VideoFrame) -> Result<(), MediaError> {
        let index = self.next()?;
        let surface = self
            .surfaces
            .get_mut(slot)
            .ok_or(MediaError::InvalidChannel(
                u8::try_from(slot).unwrap_or(u8::MAX),
            ))?;
        surface.upload(
            &self.device,
            &self.pipelines,
            index,
            self.upload_pages,
            frame,
        )
    }

    pub(super) fn capacity(&mut self, readback: bool) -> usize {
        if readback {
            return RING;
        }
        // Expand only while the live span is contiguous. A wrapped span
        // becomes contiguous again when its head reaches zero. Never move a
        // buffer which is being remapped by wgpu.
        if self.first + self.pending <= RING {
            self.upload_pages = VIEW_PAGES;
        }
        self.upload_pages
    }

    fn next(&self) -> Result<usize, MediaError> {
        if self.pending == self.upload_pages {
            return Err(MediaError::QueueFull);
        }
        Ok((self.first + self.pending) % self.upload_pages)
    }

    /// Submit queued image changes and pack the selected program.
    ///
    /// # Errors
    /// Returns queue pressure without waiting for any pending GPU work.
    pub fn submit(&mut self, job: RenderJob) -> Result<(), MediaError> {
        self.submit_for(job, true, [true; 2])
    }

    pub(super) fn submit_for(
        &mut self,
        job: RenderJob,
        readback: bool,
        lanes: [bool; 2],
    ) -> Result<(), MediaError> {
        let index = self.next()?;
        if readback && self.pending >= RING {
            return Err(MediaError::QueueFull);
        }
        self.download[index] = readback;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("SKMIX frame"),
            });
        for surface in &self.surfaces {
            surface.transfer(&mut encoder, index);
        }
        let stream = {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("unpack, Lanczos3, program"),
                timestamp_writes: if readback {
                    self.timer.as_ref().map(Timer::writes)
                } else {
                    None
                },
            });
            for surface in &self.surfaces {
                surface.process(&mut pass, &self.pipelines);
            }
            if readback {
                let [stream, record] = self.dither;
                let primary = if lanes[1] { record } else { stream };
                self.surfaces[job.source()].pack(&mut pass, &self.pipelines, job.uyvy, primary);
                self.stream
                    .as_mut()
                    .and_then(|b| b.record(&mut pass, self.pipelines.nv12(stream), job, lanes))
            } else {
                None
            }
        };
        let slot = &mut self.readbacks[index % RING];
        if readback {
            slot.copy(
                &mut encoder,
                &self.packed,
                self.timer.as_ref(),
                job.uyvy,
                stream,
            );
        }
        self.queue.submit([encoder.finish()]);
        for surface in &mut self.surfaces {
            surface.recycle(index);
        }
        if readback {
            slot.request(job, lanes);
        }
        self.pending += 1;
        Ok(())
    }

    pub(super) fn pending(&self) -> usize {
        self.pending
    }

    /// Nonblocking FIFO readback. The oldest slot is released even when an
    /// output buffer lease cannot be acquired.
    ///
    /// # Errors
    /// Returns mapping and pool errors for the oldest completed submission.
    pub fn poll(&mut self, pools: &ProgramPools) -> Result<Option<ProgramFrame>, MediaError> {
        if self.pending == 0 {
            return Ok(None);
        }
        self.device.poll(wgpu::Maintain::Poll);
        let index = self.first;
        // Upload pages must finish remapping even for GPU-only submissions.
        // Never consult an unused or stale download page for these frames.
        let mapped = if self.download[index] {
            self.readbacks[index % RING].ready()
        } else {
            Ok(true)
        };
        let ready = mapped.and_then(|mapped| {
            self.surfaces
                .iter()
                .try_fold(mapped, |ok, s| Ok(ok && s.ready(index)?))
        });
        if matches!(ready, Ok(false)) {
            return Ok(None);
        }
        self.first = (index + 1) % self.upload_pages;
        self.pending -= 1;
        ready?;
        if !self.download[index] {
            return Ok(None);
        }
        self.readbacks[index % RING]
            .take(self.timer.as_ref(), pools)
            .map(Some)
    }

    /// Clone handles only. Program aliases the selected input or the shared slate.
    #[must_use]
    pub fn views(&self, job: RenderJob) -> GpuViews {
        let inputs = std::array::from_fn(|i| {
            let source = if job.slates[i] { SLATE } else { i };
            Arc::clone(&self.surfaces[source].view)
        });
        GpuViews {
            instance: Arc::clone(&self.instance),
            adapter: Arc::clone(&self.adapter),
            device: Arc::clone(&self.device),
            queue: Arc::clone(&self.queue),
            program: Arc::clone(&inputs[job.program.index()]),
            inputs,
        }
    }
}
