//! Device-local resources. Only a change of geometry, packing or colorimetry
//! rebuilds the input bindings. The five 1080p surfaces live for the session.

use std::sync::Arc;

use skmix_config::DitherMode;
use skmix_core::{ColorMatrix, ColorRange, MediaError, PixelFormat, VideoFrame};
use wgpu::{
    util::{BufferInitDescriptor, DeviceExt},
    BindGroup, BindingResource, Buffer, BufferUsages as Usage, ComputePass, ComputePipeline,
    Device, TextureView,
};

use super::transfer::{buffer, Page, RING};
use crate::{
    cpu::scale::{fit, Axis},
    HEIGHT, WIDTH,
};

fn texture(device: &Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("R'G'B' 16F"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

pub(super) fn surface(device: &Device, width: u32, height: u32) -> TextureView {
    texture(device, width, height).create_view(&wgpu::TextureViewDescriptor::default())
}

pub(super) fn pipeline(
    device: &Device,
    shader: &wgpu::ShaderModule,
    entry: &str,
) -> ComputePipeline {
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(entry),
        layout: None,
        module: shader,
        entry_point: Some(entry),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    })
}

pub(super) struct Pipelines {
    decode: ComputePipeline,
    horizontal: ComputePipeline,
    vertical: ComputePipeline,
    pack: [ComputePipeline; 4],
}

impl Pipelines {
    pub(super) fn new(device: &Device) -> Self {
        let unpack = device.create_shader_module(wgpu::include_wgsl!("unpack.wgsl"));
        let scale = device.create_shader_module(wgpu::include_wgsl!("scale.wgsl"));
        let pack = device.create_shader_module(wgpu::include_wgsl!("pack.wgsl"));
        Self {
            decode: pipeline(device, &unpack, "decode"),
            horizontal: pipeline(device, &scale, "horizontal"),
            vertical: pipeline(device, &scale, "vertical"),
            pack: [
                pipeline(device, &pack, "nv12"),
                pipeline(device, &pack, "nv12_uyvy"),
                pipeline(device, &pack, "nv12_off"),
                pipeline(device, &pack, "nv12_uyvy_off"),
            ],
        }
    }

    pub(super) fn nv12(&self, mode: DitherMode) -> &ComputePipeline {
        &self.pack[pack_index(mode, false)]
    }
}

fn pack_index(mode: DitherMode, uyvy: bool) -> usize {
    2 * usize::from(mode.is_off()) + usize::from(uyvy)
}

pub(super) fn bindings<const N: usize>(
    device: &Device,
    pipeline: &ComputePipeline,
    resources: [BindingResource<'_>; N],
) -> BindGroup {
    let mut index = 0;
    let entries = resources.map(|resource| {
        let entry = wgpu::BindGroupEntry {
            binding: index,
            resource,
        };
        index += 1;
        entry
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("video"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &entries,
    })
}

pub(super) fn dispatch(
    pass: &mut ComputePass<'_>,
    program: &ComputePipeline,
    group: &BindGroup,
    w: u32,
    h: u32,
) {
    pass.set_pipeline(program);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: u32,
    height: u32,
    bytes: u64,
    params: [u32; 8],
}

impl Layout {
    fn new(frame: &VideoFrame, limits: &wgpu::Limits) -> Result<Self, MediaError> {
        crate::validate_frame(frame)?;
        let f = frame.format;
        let bytes = (frame.valid_bytes as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        if bytes > u64::from(limits.max_storage_buffer_binding_size)
            || f.width.max(f.height) > limits.max_texture_dimension_2d
        {
            return Err(MediaError::UnsupportedFormat);
        }
        let format = match f.pixel_format {
            PixelFormat::Nv12 => 0,
            PixelFormat::Uyvy422 => 1,
            PixelFormat::Yuyv422 => 2,
            PixelFormat::Bgra8 => 3,
            PixelFormat::Rgba8 => 4,
            PixelFormat::V210 => 5,
        };
        let checked = |n| u32::try_from(n).map_err(|_| MediaError::SizeOverflow);
        let params = [
            format,
            u32::from(f.color_matrix == ColorMatrix::Bt601),
            u32::from(f.color_range == ColorRange::Full),
            checked(frame.strides[0])?,
            checked(frame.plane_offsets[0])?,
            checked(frame.strides[1])?,
            checked(frame.plane_offsets[1])?,
            0,
        ];
        Ok(Self {
            width: f.width,
            height: f.height,
            bytes,
            params,
        })
    }
}

struct Scale {
    horizontal: BindGroup,
    vertical: BindGroup,
    fitted_width: u32,
}

fn coefficients(device: &Device, axis: &Axis, rect: [u32; 4]) -> Buffer {
    let pitch = axis.taps + 2;
    let mut words = Vec::with_capacity(5 + pitch as usize * axis.first.len());
    words.extend(rect);
    words.push(pitch);
    for (i, row) in axis.weights.chunks_exact(axis.taps as usize).enumerate() {
        words.extend([axis.first[i], axis.counts[i]]);
        words.extend(row.iter().map(|w| w.to_bits()));
    }
    device.create_buffer_init(&BufferInitDescriptor {
        label: Some("Lanczos3"),
        contents: bytemuck::cast_slice(&words),
        usage: Usage::STORAGE,
    })
}

impl Scale {
    fn new(
        device: &Device,
        pipelines: &Pipelines,
        input: &TextureView,
        output: &TextureView,
        layout: Layout,
    ) -> Self {
        let rect = fit(layout.width, layout.height, WIDTH, HEIGHT);
        let [_, _, w, h] = rect;
        let middle = surface(device, w, layout.height);
        let x = coefficients(device, &Axis::new(layout.width, w), rect);
        let y = coefficients(device, &Axis::new(layout.height, h), rect);
        Self {
            horizontal: bindings(
                device,
                &pipelines.horizontal,
                [
                    BindingResource::TextureView(input),
                    x.as_entire_binding(),
                    BindingResource::TextureView(&middle),
                ],
            ),
            vertical: bindings(
                device,
                &pipelines.vertical,
                [
                    BindingResource::TextureView(&middle),
                    y.as_entire_binding(),
                    BindingResource::TextureView(output),
                ],
            ),
            fitted_width: w,
        }
    }
}

struct Source {
    layout: Layout,
    pages: Vec<Page>,
    raw: Buffer,
    decode: BindGroup,
    scale: Option<Scale>,
}

impl Source {
    fn new(device: &Device, pipelines: &Pipelines, output: &TextureView, layout: Layout) -> Self {
        let raw = buffer(
            device,
            "native frame",
            layout.bytes,
            Usage::STORAGE | Usage::COPY_DST,
        );
        let uniform = device.create_buffer_init(&BufferInitDescriptor {
            label: Some("native format"),
            contents: bytemuck::cast_slice(&layout.params),
            usage: Usage::UNIFORM,
        });
        // Native sources write the exported surface directly. There is no
        // intermediate image, resampling, or GPU copy for this path.
        let original = (layout.width != WIDTH || layout.height != HEIGHT)
            .then(|| surface(device, layout.width, layout.height));
        let decode = bindings(
            device,
            &pipelines.decode,
            [
                raw.as_entire_binding(),
                uniform.as_entire_binding(),
                BindingResource::TextureView(original.as_ref().unwrap_or(output)),
            ],
        );
        let scale = original
            .as_ref()
            .map(|view| Scale::new(device, pipelines, view, output, layout));
        Self {
            layout,
            pages: Vec::with_capacity(RING),
            raw,
            decode,
            scale,
        }
    }
}

pub(super) struct Surface {
    pub(super) view: Arc<TextureView>,
    writable: TextureView,
    output: [BindGroup; 4],
    source: Option<Source>,
    dirty: bool,
}

impl Surface {
    pub(super) fn new(device: &Device, pipelines: &Pipelines, packed: &Buffer) -> Self {
        let image = texture(device, WIDTH, HEIGHT);
        let writable = image.create_view(&wgpu::TextureViewDescriptor {
            usage: Some(wgpu::TextureUsages::STORAGE_BINDING),
            ..Default::default()
        });
        let view = Arc::new(image.create_view(&wgpu::TextureViewDescriptor {
            usage: Some(wgpu::TextureUsages::TEXTURE_BINDING),
            ..Default::default()
        }));
        let output = std::array::from_fn(|i| {
            bindings(
                device,
                &pipelines.pack[i],
                [
                    BindingResource::TextureView(&view),
                    packed.as_entire_binding(),
                ],
            )
        });
        Self {
            view,
            writable,
            output,
            source: None,
            dirty: false,
        }
    }

    pub(super) fn upload(
        &mut self,
        device: &Device,
        pipelines: &Pipelines,
        index: usize,
        page_count: usize,
        frame: &VideoFrame,
    ) -> Result<(), MediaError> {
        let layout = Layout::new(frame, &device.limits())?;
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.layout != layout)
        {
            self.source = Some(Source::new(device, pipelines, &self.writable, layout));
        }
        let source = self.source.as_mut().ok_or(MediaError::DeviceUnavailable)?;
        if source.pages.len() < page_count {
            source
                .pages
                .resize_with(page_count, || Page::upload(device, layout.bytes));
        }
        source.pages[index].write(&frame.buffer.as_slice()[..frame.valid_bytes])?;
        self.dirty = true;
        Ok(())
    }

    pub(super) fn transfer(&self, encoder: &mut wgpu::CommandEncoder, i: usize) {
        if let Some(source) = self.source.as_ref().filter(|_| self.dirty) {
            source.pages[i].copy_to(encoder, &source.raw);
        }
    }

    pub(super) fn process(&self, pass: &mut ComputePass<'_>, pipelines: &Pipelines) {
        let Some(source) = self.source.as_ref().filter(|_| self.dirty) else {
            return;
        };
        let layout = source.layout;
        dispatch(
            pass,
            &pipelines.decode,
            &source.decode,
            layout.width,
            layout.height,
        );
        if let Some(scale) = &source.scale {
            dispatch(
                pass,
                &pipelines.horizontal,
                &scale.horizontal,
                scale.fitted_width,
                layout.height,
            );
            dispatch(pass, &pipelines.vertical, &scale.vertical, WIDTH, HEIGHT);
        }
    }

    pub(super) fn pack(
        &self,
        pass: &mut ComputePass<'_>,
        pipelines: &Pipelines,
        uyvy: bool,
        mode: DitherMode,
    ) {
        let i = pack_index(mode, uyvy);
        dispatch(
            pass,
            &pipelines.pack[i],
            &self.output[i],
            WIDTH / 4,
            HEIGHT / 2,
        );
    }

    pub(super) fn recycle(&mut self, i: usize) {
        if let Some(source) = self.source.as_ref().filter(|_| self.dirty) {
            source.pages[i].remap(wgpu::MapMode::Write);
        }
        self.dirty = false;
    }

    pub(super) fn ready(&self, i: usize) -> Result<bool, MediaError> {
        self.source
            .as_ref()
            .and_then(|source| source.pages.get(i))
            .map_or(Ok(true), Page::ready)
    }
}
