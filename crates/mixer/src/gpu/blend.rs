//! Optional stream-only pass. Inputs, Program and its raw outputs stay on
//! the master grid. Two fixed RGBA16F surfaces cover all outstanding pairs
//! because each submission copies its packed output before the next dispatch.

use skmix_config::StreamFpsMode;
use skmix_core::FramePool;
use wgpu::{
    BindGroup, BindingResource::TextureView, Buffer, BufferUsages as Usage, ComputePass,
    ComputePipeline, Device,
};

use super::{
    processing::{bindings, dispatch, pipeline, surface, Pipelines, Surface},
    transfer::buffer,
};
use crate::{RenderJob, HEIGHT, NV12_BYTES, SLATE, WIDTH};

pub(super) struct Blend {
    remember: ComputePipeline,
    average: ComputePipeline,
    sources: [(BindGroup, BindGroup); SLATE + 1],
    pack: BindGroup,
    packed: Buffer,
    pool: FramePool,
    first: Option<RenderJob>,
}

pub(super) struct BlendFrame<'a> {
    pub(super) job: RenderJob,
    pub(super) packed: &'a Buffer,
    pub(super) pool: &'a FramePool,
}

impl Blend {
    pub(super) fn new(
        device: &Device,
        pipelines: &Pipelines,
        sources: &[Surface; SLATE + 1],
        capacity: usize,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("blend.wgsl"));
        let remember = pipeline(device, &shader, "remember");
        let average = pipeline(device, &shader, "average");
        let history = surface(device, WIDTH, HEIGHT);
        let result = surface(device, WIDTH, HEIGHT);
        let packed = buffer(
            device,
            "half-rate NV12",
            NV12_BYTES as u64,
            Usage::STORAGE | Usage::COPY_SRC,
        );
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
            &pipelines.pack[0],
            [TextureView(&result), packed.as_entire_binding()],
        );
        Self {
            remember,
            average,
            sources,
            pack,
            packed,
            pool: FramePool::new("stream-blend-nv12", capacity, NV12_BYTES),
            first: None,
        }
    }

    pub(super) fn record(
        &mut self,
        pass: &mut ComputePass<'_>,
        pipelines: &Pipelines,
        job: RenderJob,
    ) -> Option<BlendFrame<'_>> {
        let (save, mix) = &self.sources[job.source()];
        if job.sequence % 2 == 0 {
            self.first = Some(job);
            dispatch(pass, &self.remember, save, WIDTH, HEIGHT);
            return None;
        }
        let job = stream_job(self.first.take()?, job)?;
        dispatch(pass, &self.average, mix, WIDTH, HEIGHT);
        dispatch(pass, &pipelines.pack[0], &self.pack, WIDTH / 4, HEIGHT / 2);
        Some(BlendFrame {
            job,
            packed: &self.packed,
            pool: &self.pool,
        })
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
