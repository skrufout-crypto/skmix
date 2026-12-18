//! Optional stream-only pass. Both quantizers sample RGBA16F directly.
//! Only the blend path needs history and a second RGBA16F surface.

use skmix_config::StreamFpsMode;
use wgpu::{
    BindGroup, BindingResource::TextureView, Buffer, BufferUsages as Usage, ComputePass,
    ComputePipeline, Device,
};

use super::{
    processing::{bindings, dispatch, pipeline, surface, Surface},
    transfer::buffer,
};
use crate::{RenderJob, HEIGHT, NV12_BYTES, SLATE, WIDTH};

struct Blend {
    remember: ComputePipeline,
    average: ComputePipeline,
    sources: [(BindGroup, BindGroup); SLATE + 1],
    pack: BindGroup,
    first: Option<RenderJob>,
}

enum Source {
    Direct([BindGroup; SLATE + 1]),
    Blend(Box<Blend>),
}

pub(super) struct StreamPack {
    source: Source,
    packed: Buffer,
    mode: StreamFpsMode,
}

pub(super) struct StreamFrame<'a> {
    pub(super) job: RenderJob,
    pub(super) packed: &'a Buffer,
}

impl StreamPack {
    pub(super) fn new(
        device: &Device,
        kernel: &ComputePipeline,
        sources: &[Surface; SLATE + 1],
        mode: StreamFpsMode,
    ) -> Self {
        let packed = buffer(
            device,
            "stream NV12",
            NV12_BYTES as u64,
            Usage::STORAGE | Usage::COPY_SRC,
        );
        let source = if mode == StreamFpsMode::HalfRateBlend {
            Source::Blend(Box::new(Blend::new(device, kernel, sources, &packed)))
        } else {
            Source::Direct(std::array::from_fn(|i| {
                bindings(
                    device,
                    kernel,
                    [TextureView(&sources[i].view), packed.as_entire_binding()],
                )
            }))
        };
        Self {
            source,
            packed,
            mode,
        }
    }

    pub(super) fn record(
        &mut self,
        pass: &mut ComputePass<'_>,
        kernel: &ComputePipeline,
        job: RenderJob,
        lanes: [bool; 2],
    ) -> Option<StreamFrame<'_>> {
        let [stream, record] = lanes;
        if !stream {
            return None;
        }
        let (job, group) = match &mut self.source {
            Source::Direct(groups) => {
                // A lone stream already owns the primary NV12 conversion.
                if !record
                    || (self.mode == StreamFpsMode::HalfRateDecimate && job.sequence % 2 != 0)
                {
                    return None;
                }
                (job, &groups[job.source()])
            }
            Source::Blend(blend) => (blend.record(pass, job)?, &blend.pack),
        };
        dispatch(pass, kernel, group, WIDTH / 4, HEIGHT / 2);
        Some(StreamFrame {
            job,
            packed: &self.packed,
        })
    }
}

impl Blend {
    fn new(
        device: &Device,
        kernel: &ComputePipeline,
        sources: &[Surface; SLATE + 1],
        packed: &Buffer,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("blend.wgsl"));
        let remember = pipeline(device, &shader, "remember");
        let average = pipeline(device, &shader, "average");
        let history = surface(device, WIDTH, HEIGHT);
        let result = surface(device, WIDTH, HEIGHT);
        let sources = std::array::from_fn(|i| {
            let current = &sources[i].view;
            (
                bindings(
                    device,
                    &remember,
                    [TextureView(current), TextureView(&history)],
                ),
                bindings(
                    device,
                    &average,
                    [
                        TextureView(current),
                        TextureView(&result),
                        TextureView(&history),
                    ],
                ),
            )
        });
        let pack = bindings(
            device,
            kernel,
            [TextureView(&result), packed.as_entire_binding()],
        );
        Self {
            remember,
            average,
            sources,
            pack,
            first: None,
        }
    }

    fn record(&mut self, pass: &mut ComputePass<'_>, job: RenderJob) -> Option<RenderJob> {
        let (save, mix) = &self.sources[job.source()];
        if job.sequence % 2 == 0 {
            self.first = Some(job);
            dispatch(pass, &self.remember, save, WIDTH, HEIGHT);
            return None;
        }
        let job = stream_job(self.first.take()?, job)?;
        dispatch(pass, &self.average, mix, WIDTH, HEIGHT);
        Some(job)
    }
}

// A skipped clock tick, a views-only submission or a missed download must
// not pair a stale surface with a later tick or shift the stream cadence.
fn stream_job(first: RenderJob, second: RenderJob) -> Option<RenderJob> {
    if first.fps != second.fps
        || first.sequence.checked_add(1)? != second.sequence
        || first.pts.0.checked_add(first.fps.pts_increment_90khz())? != second.pts.0
    {
        return None;
    }
    Some(RenderJob {
        sequence: first.sequence / 2,
        fps: StreamFpsMode::HalfRateBlend.output_fps(first.fps),
        uyvy: false,
        ..first
    })
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use skmix_core::{ChannelId, FrameRate, Pts90k};

    use super::*;

    #[test]
    fn blend_pairs_cannot_cross_discontinuities_or_accumulate_roundoff() {
        for fps in [FrameRate::Fps50, FrameRate::Fps60] {
            let start = Instant::now();
            let job = |i: u32| RenderJob {
                sequence: u64::from(i),
                fps,
                pts: Pts90k(i64::from(i) * fps.pts_increment_90khz()),
                instant: start,
                program: ChannelId::ALL[0],
                slates: [false; 4],
                uyvy: true,
            };
            for i in [0, 1, 2, 8 * 3600 * fps.fps_num() / 2] {
                let stamp = stream_job(job(i * 2), job(i * 2 + 1)).unwrap();
                assert_eq!(stamp.sequence, u64::from(i));
                assert_eq!(stamp.pts.0, i64::from(i) * stamp.fps.pts_increment_90khz());
                assert_eq!(stamp.fps.fps_num() * 2, fps.fps_num());
                assert!(!stamp.uyvy);
            }
            assert!(stream_job(job(0), job(3)).is_none());
            assert!(stream_job(
                job(0),
                RenderJob {
                    pts: Pts90k(0),
                    ..job(1)
                }
            )
            .is_none());
        }
    }
}
