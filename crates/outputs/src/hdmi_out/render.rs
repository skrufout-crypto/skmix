//! wgpu rendering resources live on the viewport thread. Sampling a new
//! Program route changes the binding only; no staging buffer is involved.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use mixer::GpuViews;
use skmix_core::MediaError;
use wgpu::{Device, SurfaceConfiguration, TextureFormat, TextureView};
use winit::{dpi::PhysicalSize, window::Window};

use super::{pacing::Pacer, HdmiStats};

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn format(formats: &[TextureFormat]) -> Result<TextureFormat, MediaError> {
    use TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8Unorm, Rgba8UnormSrgb};
    [Bgra8Unorm, Rgba8Unorm, Bgra8UnormSrgb, Rgba8UnormSrgb]
        .into_iter()
        .find(|f| formats.contains(f))
        .ok_or(MediaError::UnsupportedFormat)
}

// Surface dimensions are validated against the device limit before conversion.
#[allow(clippy::cast_precision_loss)]
fn viewport(width: u32, height: u32) -> [f32; 4] {
    let (w, h) = (width as f32, height as f32);
    let scale = (w / 16.0).min(h / 9.0);
    let (pw, ph) = ((16.0 * scale).min(w), (9.0 * scale).min(h));
    [(w - pw) * 0.5, (h - ph) * 0.5, pw, ph]
}

fn pipeline(device: &Device, target: TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("HDMI Program"),
        source: wgpu::ShaderSource::Wgsl(include_str!("program.wgsl").into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("HDMI viewport"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("triangle"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(if target.is_srgb() {
                "linear_out"
            } else {
                "encoded_out"
            }),
            targets: &[Some(target.into())],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

pub(super) struct Renderer {
    pub window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: SurfaceConfiguration,
    gpu: GpuViews,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    route: Option<(Arc<TextureView>, wgpu::BindGroup)>,
    size: PhysicalSize<u32>,
    pacer: Pacer,
}

impl Renderer {
    pub fn new(window: Arc<Window>, gpu: &GpuViews) -> Result<Self, MediaError> {
        let surface = gpu
            .instance
            .create_surface(window.clone())
            .map_err(|e| MediaError::InvalidConfig(format!("HDMI surface: {e}")))?;
        let caps = surface.get_capabilities(&gpu.adapter);
        if !caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            return Err(MediaError::DeviceUnavailable);
        }
        let size = window.inner_size();
        let config = SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: format(&caps.formats)?,
            width: size.width,
            height: size.height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .ok_or(MediaError::UnsupportedFormat)?,
            view_formats: vec![],
        };
        let device = &gpu.device;
        let pipeline = pipeline(device, config.format);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("HDMI bilinear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let mut renderer = Self {
            window,
            surface,
            config,
            gpu: gpu.clone(),
            pipeline,
            sampler,
            route: None,
            size,
            pacer: Pacer::new(None),
        };
        renderer.configure()?;
        Ok(renderer)
    }

    fn drawable(&self) -> bool {
        self.size.width > 0 && self.size.height > 0
    }

    fn configure(&mut self) -> Result<(), MediaError> {
        if self.drawable() {
            if self.size.width.max(self.size.height)
                > self.gpu.device.limits().max_texture_dimension_2d
            {
                return Err(MediaError::UnsupportedFormat);
            }
            self.config.width = self.size.width;
            self.config.height = self.size.height;
            self.surface.configure(&self.gpu.device, &self.config);
            self.pacer = Pacer::new(
                self.window
                    .current_monitor()
                    .and_then(|m| m.refresh_rate_millihertz()),
            );
        }
        Ok(())
    }

    pub fn resize(
        &mut self,
        size: PhysicalSize<u32>,
        stats: &mut HdmiStats,
    ) -> Result<(), MediaError> {
        if size != self.size {
            self.size = size;
            self.configure()?;
            stats.reconfigures += u64::from(self.drawable());
        }
        Ok(())
    }

    fn bind(&mut self, program: Arc<TextureView>) -> &wgpu::BindGroup {
        if self
            .route
            .as_ref()
            .is_some_and(|(view, _)| !Arc::ptr_eq(view, &program))
        {
            self.route = None;
        }
        &self
            .route
            .get_or_insert_with(|| {
                let group = self
                    .gpu
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("Program TextureView"),
                        layout: &self.pipeline.get_bind_group_layout(0),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&program),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&self.sampler),
                            },
                        ],
                    });
                (program, group)
            })
            .1
    }

    pub fn draw(&mut self, views: GpuViews, stats: &mut HdmiStats) -> Result<bool, MediaError> {
        if !Arc::ptr_eq(&self.gpu.device, &views.device)
            || !Arc::ptr_eq(&self.gpu.queue, &views.queue)
        {
            return Err(MediaError::InvalidConfig(
                "HDMI requires the mixer device and queue".into(),
            ));
        }
        if !self.drawable() {
            stats.suspended += 1;
            return Ok(false);
        }
        let acquire = Instant::now();
        if !self.pacer.ready(acquire) {
            stats.pacing_skips += 1;
            return Ok(false);
        }
        let result = self.surface.get_current_texture();
        stats.last_calls.acquire_us = micros(acquire.elapsed());
        let frame = match result {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Timeout) => {
                stats.timeouts += 1;
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                stats.surface_errors += 1;
                self.size = self.window.inner_size();
                self.configure()?;
                stats.reconfigures += u64::from(self.drawable());
                return Ok(false);
            }
            Err(e) => {
                stats.surface_errors += 1;
                return Err(MediaError::Fatal(format!("HDMI surface: {e}")));
            }
        };
        let target = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("HDMI"),
            });
        {
            let [x, y, w, h] = viewport(self.size.width, self.size.height);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Program → HDMI"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, self.bind(views.program), &[]);
            pass.draw(0..3, 0..1);
        }
        let commands = encoder.finish();
        let submit = Instant::now();
        self.gpu.queue.submit([commands]);
        stats.last_calls.submit_us = micros(submit.elapsed());
        self.window.pre_present_notify();
        let present = Instant::now();
        frame.present();
        let completed = Instant::now();
        self.pacer.completed(completed, stats.last_calls.acquire_us);
        stats.last_calls.present_us = micros(completed.duration_since(present));
        stats.presented += 1;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_program_shaders_validate_without_an_adapter() {
        use wgpu::naga::{
            front::wgsl::parse_str,
            valid::{Capabilities, ValidationFlags, Validator},
            ShaderStage::{Fragment, Vertex},
        };
        let module = parse_str(include_str!("program.wgsl")).unwrap();
        Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap();
        for (name, stage) in [
            ("triangle", Vertex),
            ("encoded_out", Fragment),
            ("linear_out", Fragment),
        ] {
            assert!(module
                .entry_points
                .iter()
                .any(|entry| entry.name == name && entry.stage == stage));
        }
    }

    #[test]
    fn only_sdr_formats_and_prefer_encoded_code_values() {
        use TextureFormat::{Bgra8UnormSrgb, Rgba16Float, Rgba8Unorm};
        assert_eq!(format(&[Bgra8UnormSrgb, Rgba8Unorm]).unwrap(), Rgba8Unorm);
        assert_eq!(format(&[Bgra8UnormSrgb]).unwrap(), Bgra8UnormSrgb);
        assert!(format(&[Rgba16Float]).is_err());
    }
    #[test]
    fn letterbox_and_pillarbox_are_symmetric() {
        for (size, expected) in [
            ((1920, 1080), [0., 0., 1920., 1080.]),
            ((1920, 1200), [0., 60., 1920., 1080.]),
            ((2560, 1080), [320., 0., 1920., 1080.]),
            ((1080, 1920), [0., 656.25, 1080., 607.5]),
        ] {
            for (p, q) in viewport(size.0, size.1).into_iter().zip(expected) {
                assert!((p - q).abs() < 0.001);
            }
        }
    }
}
