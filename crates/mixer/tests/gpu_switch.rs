//! End-to-end GPU test of a live cut, loss, same-sequence recovery and repeat.
#![cfg(feature = "gpu")]
#![forbid(unsafe_code)]

use std::{sync::Arc, time::Instant};

use mixer::{
    gpu::GpuViews, BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools,
    RenderJob, HEIGHT, NV12_BYTES, NV12_STRIDE, WIDTH,
};
use skmix_config::AppConfig;
use skmix_core::{
    AudioFrame, ChannelId, ClockTick, ColorMatrix, ColorRange, ControlCommand, FramePool,
    FrameRate, InputSender, InputStatus, PixelFormat, Pts90k, TelemetrySnapshot, VideoFormat,
    VideoFrame, BUFFER_ALIGNMENT,
};

const CUTS: [usize; 6] = [0, 1, 0, 1, 1, 2];
const EXPECTED_Y: [u8; 6] = [64, 128, 64, 16, 192, 16];

fn publish(tx: &InputSender, pool: &FramePool, y: u8) {
    let format = VideoFormat {
        width: WIDTH,
        height: HEIGHT,
        pixel_format: PixelFormat::Nv12,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: Some(60.0),
    };
    let mut buffer = pool.try_acquire().unwrap();
    let (luma, chroma) = buffer
        .as_mut_slice()
        .split_at_mut(NV12_STRIDE * HEIGHT as usize);
    luma.fill(y);
    chroma.fill(128);
    // Same sequence with deliberately different bytes. The mixer must not
    // resubmit this frame unless the channel suffered a signal loss.
    let frame = VideoFrame::new(
        buffer.into_shared(),
        format,
        BUFFER_ALIGNMENT,
        Pts90k(0),
        Instant::now(),
        0,
    )
    .unwrap();
    tx.set_status(InputStatus::Active { format });
    tx.push_video(frame);
}

#[derive(Default)]
struct Monitor {
    initial: Option<GpuViews>,
    ticks: usize,
    frames: usize,
    views: usize,
}

impl MixerSink for Monitor {
    fn audio(&mut self, _: AudioFrame) {}

    fn video(&mut self, frame: ProgramFrame) {
        assert_eq!(frame.job.program.index(), CUTS[self.frames]);
        let y = frame.nv12.buffer.as_slice()[0];
        assert!(
            y.abs_diff(EXPECTED_Y[self.frames]) <= 1,
            "frame {} luma={y}",
            self.frames
        );
        assert_eq!(frame.job.pts, frame.nv12.pts);
        self.frames += 1;
    }

    fn views(&mut self, current: GpuViews) {
        let first = self.initial.get_or_insert_with(|| {
            let info = current.adapter.get_info();
            println!("adapter={} backend={:?}", info.name, info.backend);
            #[cfg(windows)]
            assert_eq!(info.backend, wgpu::Backend::Dx12);
            current.clone()
        });
        assert!(Arc::ptr_eq(&first.device, &current.device));
        assert!(Arc::ptr_eq(&first.adapter, &current.adapter));
        assert!(Arc::ptr_eq(&first.queue, &current.queue));
        let selected = CUTS[self.views];
        assert!(Arc::ptr_eq(&current.program, &current.inputs[selected]));
        assert!(!Arc::ptr_eq(&first.inputs[0], &first.inputs[1]));
        assert!(!Arc::ptr_eq(&first.inputs[1], &first.inputs[2]));
        assert!(Arc::ptr_eq(&first.inputs[2], &first.inputs[3]));
        for (index, current) in current.inputs.iter().enumerate() {
            let expected = if self.views == 3 && index == 1 {
                2
            } else {
                index
            };
            assert!(Arc::ptr_eq(current, &first.inputs[expected]));
        }
        self.views += 1;
    }

    fn tick(&mut self, _: ClockTick, job: Option<RenderJob>, snapshot: &TelemetrySnapshot) {
        let job = job.unwrap();
        assert_eq!(job.program.index(), CUTS[self.ticks]);
        assert_eq!(job.program, snapshot.program);
        assert_eq!(job.slates, [false, self.ticks == 3, true, true]);
        let metrics = snapshot.mixer;
        let expected_uploads = if self.ticks < 4 { 1 } else { 2 };
        assert_eq!(metrics.uploads, [1, expected_uploads, 0, 0]);
        assert_eq!(metrics.program_drops, 0);
        println!(
            "tick={} program={} uploads={:?} slates={:?}",
            self.ticks,
            job.program.index(),
            metrics.uploads,
            job.slates
        );
        self.ticks += 1;
    }
}

#[test]
#[ignore = "requires a hardware GPU, DX12 on Windows"]
fn shared_views_follow_cut_and_repeat_without_upload() {
    let config = AppConfig::sports(FrameRate::Fps60);
    let pools = ProgramPools::new(4);
    let source = FramePool::new("source", 2, NV12_BYTES);
    let audio = FramePool::new("audio", 8, 16_384);
    let engine =
        MixerEngine::new(&config.project, BackendChoice::Gpu, pools.clone(), false).unwrap();
    let [(tx0, rx0), (tx1, rx1), (_tx2, rx2), (_tx3, rx3)] =
        std::array::from_fn(|_| InputSender::new(4));
    let mut session =
        MixerSession::new(engine, [rx0, rx1, rx2, rx3], audio.clone(), &config.audio).unwrap();
    let mut sink = Monitor::default();
    publish(&tx0, &source, 64);
    publish(&tx1, &source, 128);
    for (i, channel) in CUTS.into_iter().enumerate() {
        match i {
            1 => {
                publish(&tx0, &source, 220);
                publish(&tx1, &source, 220);
            }
            3 => tx1.set_status(InputStatus::SignalLost),
            4 => publish(&tx1, &source, 192),
            _ => {}
        }
        session
            .step([ControlCommand::Cut(ChannelId::ALL[channel])], &mut sink)
            .unwrap();
        assert_eq!(source.stats().in_use, 0);
    }
    session.finish(&mut sink).unwrap();
    assert_eq!([sink.ticks, sink.frames, sink.views], [CUTS.len(); 3]);
    for pool in [source, pools.nv12, pools.uyvy, audio] {
        assert_eq!(pool.stats().in_use, 0);
    }
    println!("ticks=6 frames=6 views=6 stable_context=true shared_program=true in_use=0");
}
