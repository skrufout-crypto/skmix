//! Shared, off-screen compute backend. Device handles and 1080p surfaces are
//! stable throughout a session. A cut selects a binding, never a texture copy.

mod processing;
#[cfg(test)]
mod tests;
mod transfer;

use std::sync::Arc;

use skmix_core::{MediaError, VideoFrame};
use wgpu::{Adapter, Backends, BufferUsages as Usage, Device, Queue, TextureView};

use crate::{ProgramFrame, ProgramPools, RenderJob, SLATE};
use processing::{Pipelines, Surface};
use transfer::{buffer, Readback, Timer, PACKED_BYTES, RING};

/// Shared device and sampled 1920x1080 RGBA16F views for GUI and HDMI.
/// The pointers select live GPU surfaces, not immutable frame snapshots.
#[derive(Clone, Debug)]
pub struct GpuViews {
    pub adapter: Arc<Adapter>,
    pub device: Arc<Device>,
    pub queue: Arc<Queue>,
    pub inputs: [Arc<TextureView>; 4],
    pub program: Arc<TextureView>,
}

pub struct GpuBackend {
    adapter: Arc<Adapter>,
    device: Arc<Device>,
    queue: Arc<Queue>,
    pipelines: Pipelines,
    surfaces: [Surface; SLATE + 1],
    packed: wgpu::Buffer,
    timer: Option<Timer>,
    readbacks: [Readback; RING],
    first: usize,
    pending: usize,
}

fn open() -> Result<(Adapter, Device, Queue), MediaError> {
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
                return Ok((adapter, device, queue));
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
        let (adapter, device, queue) = open()?;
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
        let readbacks = std::array::from_fn(|_| Readback::new(&device));
        if let Some(error) = pollster::block_on(device.pop_error_scope()) {
            return Err(MediaError::Fatal(error.to_string()));
        }
        Ok(Self {
            adapter: Arc::new(adapter),
            device: Arc::new(device),
            queue: Arc::new(queue),
            pipelines,
            surfaces,
            packed,
            timer,
            readbacks,
            first: 0,
            pending: 0,
        })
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
        surface.upload(&self.device, &self.pipelines, index, frame)
    }

    fn next(&self) -> Result<usize, MediaError> {
        if self.pending == RING {
            return Err(MediaError::QueueFull);
        }
        Ok((self.first + self.pending) % RING)
    }

    /// Submit queued image changes and pack the selected program.
    ///
    /// # Errors
    /// Returns queue pressure without waiting for any pending GPU work.
    pub fn submit(&mut self, job: RenderJob) -> Result<(), MediaError> {
        let index = self.next()?;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("SKMIX frame"),
            });
        for surface in &self.surfaces {
            surface.transfer(&mut encoder, index);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("unpack, Lanczos3, program"),
                timestamp_writes: self.timer.as_ref().map(Timer::writes),
            });
            for surface in &self.surfaces {
                surface.process(&mut pass, &self.pipelines);
            }
            self.surfaces[job.source()].pack(&mut pass, &self.pipelines, job.uyvy);
        }
        let slot = &mut self.readbacks[index];
        slot.copy(&mut encoder, &self.packed, self.timer.as_ref(), job.uyvy);
        self.queue.submit([encoder.finish()]);
        for surface in &mut self.surfaces {
            surface.recycle(index);
        }
        slot.request(job);
        self.pending += 1;
        Ok(())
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
        let ready = self.readbacks[index].ready().and_then(|mapped| {
            self.surfaces
                .iter()
                .try_fold(mapped, |ok, s| Ok(ok && s.ready(index)?))
        });
        if matches!(ready, Ok(false)) {
            return Ok(None);
        }
        self.first = (index + 1) % RING;
        self.pending -= 1;
        ready?;
        self.readbacks[index]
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
            adapter: Arc::clone(&self.adapter),
            device: Arc::clone(&self.device),
            queue: Arc::clone(&self.queue),
            program: Arc::clone(&inputs[job.program.index()]),
            inputs,
        }
    }
}
