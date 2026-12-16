//! The only CPU uploads are egui's geometry and its font atlas. Mixer
//! textures stay on the original device, even during a Cut or a slate.
use std::sync::Arc;

use egui::{Context, TextureId};
use egui_wgpu::{CallbackResources, CallbackTrait, Renderer, ScreenDescriptor};
use mixer::GpuViews;
use wgpu::{Device, FilterMode, TextureFormat, TextureView};
use winit::{dpi::PhysicalSize, window::Window};

use crate::{console::Console, Frame};

struct Video {
    pipeline: wgpu::RenderPipeline,
    groups: [wgpu::BindGroup; 5],
}

pub(crate) struct Viewport(pub usize);

impl CallbackTrait for Viewport {
    fn paint(
        &self,
        _: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        if let Some(video) = resources.get::<Video>() {
            pass.set_pipeline(&video.pipeline);
            pass.set_bind_group(0, &video.groups[self.0], &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

fn pipeline(device: &Device, target: TextureFormat) -> wgpu::RenderPipeline {
    // Match the explicit bind layout of egui-wgpu's native 2D textures.
    let texture = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("monitor image"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("multiview layout"),
        bind_group_layouts: &[&texture],
        push_constant_ranges: &[],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("multiview"),
        source: wgpu::ShaderSource::Wgsl(include_str!("picture.wgsl").into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("multiview"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("quad"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(if target.is_srgb() {
                "linear"
            } else {
                "encoded"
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

pub(super) struct Surface {
    output: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    textures: [TextureId; 5],
    views: [Arc<TextureView>; 5],
    device: Arc<Device>,
    dirty: bool,
}

fn views(gpu: &GpuViews) -> [Arc<TextureView>; 5] {
    let [a, b, c, d] = gpu.inputs.clone();
    [a, b, c, d, gpu.program.clone()]
}

impl Surface {
    pub fn compatible(&self, gpu: &GpuViews) -> bool {
        Arc::ptr_eq(&self.device, &gpu.device)
    }

    pub fn new(window: Arc<Window>, gpu: &GpuViews) -> Result<Self, String> {
        let size = window.inner_size();
        let output = gpu
            .instance
            .create_surface(window)
            .map_err(|e| e.to_string())?;
        let caps = output.get_capabilities(&gpu.adapter);
        let format = [
            TextureFormat::Bgra8Unorm,
            TextureFormat::Rgba8Unorm,
            TextureFormat::Bgra8UnormSrgb,
            TextureFormat::Rgba8UnormSrgb,
        ]
        .into_iter()
        .find(|f| caps.formats.contains(f))
        .ok_or("Unsupported multiview surface")?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width,
            height: size.height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .ok_or("Missing surface alpha mode")?,
            view_formats: vec![],
        };
        let device = gpu.device.clone();
        let mut renderer = Renderer::new(&device, format, None, 1, false);
        let views = views(gpu);
        let textures = std::array::from_fn(|i| {
            renderer.register_native_texture(&device, &views[i], FilterMode::Linear)
        });
        let groups = textures.map(|id| {
            renderer
                .texture(&id)
                .expect("just registered")
                .bind_group
                .clone()
        });
        renderer.callback_resources.insert(Video {
            pipeline: pipeline(&device, format),
            groups,
        });
        Ok(Self {
            output,
            config,
            renderer,
            textures,
            views,
            device,
            dirty: true,
        })
    }

    fn refresh(&mut self, gpu: &GpuViews) {
        for (i, view) in gpu.inputs.iter().chain([&gpu.program]).enumerate() {
            if Arc::ptr_eq(&self.views[i], view) {
                continue;
            }
            let id = self.textures[i];
            self.renderer.update_egui_texture_from_wgpu_texture(
                &self.device,
                view,
                FilterMode::Linear,
                id,
            );
            let group = self
                .renderer
                .texture(&id)
                .expect("registered view")
                .bind_group
                .clone();
            self.renderer
                .callback_resources
                .get_mut::<Video>()
                .expect("multiview")
                .groups[i] = group;
            self.views[i] = Arc::clone(view);
        }
    }

    fn acquire(&mut self, size: PhysicalSize<u32>) -> Result<Option<wgpu::SurfaceTexture>, String> {
        if size.width == 0
            || size.height == 0
            || size.width.max(size.height) > self.device.limits().max_texture_dimension_2d
        {
            return Ok(None);
        }
        if self.dirty || (size.width, size.height) != (self.config.width, self.config.height) {
            self.config.width = size.width;
            self.config.height = size.height;
            self.output.configure(&self.device, &self.config);
            self.dirty = false;
        }
        match self.output.get_current_texture() {
            Ok(view) => Ok(Some(view)),
            Err(wgpu::SurfaceError::Timeout) => Ok(None),
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.dirty = true;
                Ok(None)
            }
            Err(error) => Err(format!("Multiview surface: {error}")),
        }
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn draw(
        &mut self,
        window: &Window,
        state: &mut egui_winit::State,
        console: &mut Console,
        frame: &Frame,
        gpu: &GpuViews,
        dragging: bool,
    ) -> Result<bool, String> {
        let physical = window.inner_size();
        if physical.width == 0 || physical.height == 0 {
            return Ok(false);
        }
        // A live DXGI swapchain stretches its current buffer to the HWND.
        // Keep rendering on that canvas at full cadence. On Lost or Outdated
        // acquire marks the surface dirty, forcing a rebuild at the new size.
        let size = canvas(
            physical,
            PhysicalSize::new(self.config.width, self.config.height),
            dragging,
            self.dirty,
        );
        let Some(target) = self.acquire(size)? else {
            return Ok(false);
        };
        self.refresh(gpu);
        let ctx = state.egui_ctx().clone();
        scale(&ctx, size, window.scale_factor());
        let mut raw = state.take_egui_input(window);
        // Layout follows the physical client rect, even when the swapchain
        // is still the old size. Avoid rebuilding the font atlas on every move.
        let logical = dimensions(physical) / fit(physical);
        raw.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, logical));
        #[cfg(feature = "lab")]
        if let Some(script) = &mut console.rehearsal {
            script.events(&ctx, frame, &mut raw);
        }
        let full = ctx.run(raw, |ctx| console.draw(ctx, frame));
        state.handle_platform_output(window, full.platform_output);
        for (id, delta) in &full.textures_delta.set {
            self.renderer
                .update_texture(&self.device, &gpu.queue, *id, delta);
        }
        let screen = ScreenDescriptor {
            size_in_pixels: [size.width, size.height],
            pixels_per_point: full.pixels_per_point,
        };
        let mut paint = ctx.tessellate(full.shapes, full.pixels_per_point);
        if size != physical {
            fit_canvas(
                &mut paint,
                dimensions(size) / full.pixels_per_point / logical,
            );
        }
        let attachment = target
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("multiview"),
            });
        let commands =
            self.renderer
                .update_buffers(&self.device, &gpu.queue, &mut encoder, &paint, &screen);
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("operator"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &attachment,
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
            self.renderer
                .render(&mut pass.forget_lifetime(), &paint, &screen);
        }
        gpu.queue
            .submit(commands.into_iter().chain([encoder.finish()]));
        window.pre_present_notify();
        target.present();
        for id in &full.textures_delta.free {
            self.renderer.free_texture(id);
        }
        Ok(true)
    }
}

#[allow(clippy::cast_precision_loss)]
fn dimensions(size: PhysicalSize<u32>) -> egui::Vec2 {
    egui::vec2(size.width as f32, size.height as f32)
}

fn fit(size: PhysicalSize<u32>) -> f32 {
    let px = dimensions(size);
    (px.x / 1700.).min(px.y / 925.).clamp(0.45, 3.0)
}

/// Fit all controls at once, independent of OS scaling on each monitor.
#[allow(clippy::cast_possible_truncation)]
pub(super) fn scale(ctx: &Context, size: PhysicalSize<u32>, native_scale: f64) {
    let zoom = fit(size) / native_scale as f32;
    // The usual deferred zoom replaces the next input rect with the previous
    // window bounds for one pass. We own both the scale and the input rect,
    // so apply them together before egui-winit samples pointer coordinates.
    ctx.options_mut(|options| options.zoom_factor = zoom);
}

// Compensate for DXGI stretch in the egui geometry only. Video remains in
// VRAM. Mesh, scissor and native video callback must use the same transform.
fn fit_canvas(paint: &mut [egui::ClippedPrimitive], factor: egui::Vec2) {
    use egui::epaint::Primitive;
    let pos = |p: egui::Pos2| (p.to_vec2() * factor).to_pos2();
    let rect = |r: egui::Rect| egui::Rect::from_min_max(pos(r.min), pos(r.max));
    for part in paint {
        part.clip_rect = rect(part.clip_rect);
        match &mut part.primitive {
            Primitive::Mesh(mesh) => {
                for vertex in &mut mesh.vertices {
                    vertex.pos = pos(vertex.pos);
                }
            }
            Primitive::Callback(callback) => callback.rect = rect(callback.rect),
        }
    }
}

fn canvas(
    physical: PhysicalSize<u32>,
    configured: PhysicalSize<u32>,
    dragging: bool,
    dirty: bool,
) -> PhysicalSize<u32> {
    if dragging && !dirty && configured.width > 0 && configured.height > 0 {
        configured
    } else {
        physical
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resize_preserves_viewport_and_clip_on_release() {
        use egui::epaint::{PaintCallback, Primitive};
        let configured = PhysicalSize::new(1680, 940);
        for physical in [PhysicalSize::new(1024, 800), PhysicalSize::new(1600, 600)] {
            let ctx = Context::default();
            scale(&ctx, configured, 1.);
            let _ = ctx.run(egui::RawInput::default(), |_| {});
            let logical = dimensions(physical) / fit(physical);
            let area = egui::Rect::from_min_size(egui::pos2(16., 40.), egui::vec2(640., 360.));
            let mut paint = [egui::ClippedPrimitive {
                clip_rect: area,
                primitive: Primitive::Callback(PaintCallback {
                    rect: area,
                    callback: Arc::new(()),
                }),
            }];
            fit_canvas(
                &mut paint,
                dimensions(configured) / fit(configured) / logical,
            );
            let Primitive::Callback(video) = &paint[0].primitive else {
                unreachable!()
            };
            assert_eq!(video.rect, paint[0].clip_rect);
            let pixels =
                video.rect.size() * fit(configured) * dimensions(physical) / dimensions(configured);
            assert!((pixels - area.size() * fit(physical)).length() < 0.01);
            scale(&ctx, physical, 1.);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, logical)),
                ..Default::default()
            };
            // egui rounds its UI coordinates to a subpixel grid.
            let _ = ctx.run(input, |ui| {
                assert!((ui.screen_rect().size() - logical).length() < 0.05);
            });
        }
    }

    #[test]
    fn drag_keeps_presenting_until_settled_or_invalidated() {
        let old = PhysicalSize::new(1680, 940);
        for width in 960..1679 {
            let requested = PhysicalSize::new(width, 720);
            assert_eq!(canvas(requested, old, true, false), old);
            assert_eq!(canvas(requested, old, true, true), requested);
            assert_eq!(canvas(requested, old, false, false), requested);
            assert_eq!(
                canvas(requested, PhysicalSize::new(0, 0), true, false),
                requested
            );
        }
    }
}
