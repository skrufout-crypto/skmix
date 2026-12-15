//! Keep this test in its own executable. The allocator observes every thread.
#![forbid(unsafe_code)]

use std::{alloc::System, hint::black_box};

use mixer::{BackendChoice, MixerEngine, ProgramPools, HEIGHT, NV12_BYTES, WIDTH};
use skmix_config::AppConfig;
use skmix_core::{
    ChannelId, ColorMatrix, ColorRange, FramePool, FrameRate, InputSender, InputStatus,
    MasterClock, PixelFormat, TelemetrySnapshot, VideoFormat, VideoFrame, VirtualClock,
    BUFFER_ALIGNMENT,
};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
#[ignore = "release: render four live lanes, including 720p upscaling, through repeated cuts"]
fn stable_formats_do_not_allocate_after_warmup() {
    let project = AppConfig::sports(FrameRate::Fps60).project;
    let mut clock = MasterClock::with_strategy(project.fps, VirtualClock::new());
    let pools = ProgramPools::new(1);
    let mut engine = MixerEngine::new(&project, BackendChoice::Cpu, pools.clone(), true).unwrap();
    let source = FramePool::new("source", 4, NV12_BYTES);
    let [(tx0, rx0), (tx1, rx1), (tx2, rx2), (tx3, rx3)] =
        std::array::from_fn(|_| InputSender::new(1));
    let senders = [tx0, tx1, tx2, tx3];
    let inputs = [rx0, rx1, rx2, rx3];
    let mut snapshot = TelemetrySnapshot::new(ChannelId::ALL[0], project.fps);
    let formats = ChannelId::ALL.map(|id| {
        let (width, height) = if id.index() == 3 {
            (1280, 720)
        } else {
            (WIDTH, HEIGHT)
        };
        let format = VideoFormat {
            width,
            height,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(60.0),
        };
        senders[id.index()].set_status(InputStatus::Active { format });
        format
    });
    let mut cycle = || {
        for id in ChannelId::ALL {
            let tick = clock.tick();
            for (sender, format) in senders.iter().zip(formats) {
                let mut lease = source.try_acquire().unwrap();
                lease.as_mut_slice().fill(128);
                let frame = VideoFrame::new(
                    lease.into_shared(),
                    format,
                    BUFFER_ALIGNMENT,
                    tick.pts,
                    tick.actual_instant,
                    tick.frame_index,
                )
                .unwrap();
                sender.push_video(frame);
            }
            engine.cut(id);
            let job = engine.render(tick, &inputs).unwrap().unwrap();
            assert_eq!(job.source(), id.index());
            engine.snapshot(&mut snapshot);
            let frame = engine.poll().unwrap().unwrap();
            assert!(frame.uyvy.is_some());
            black_box(frame);
        }
    };
    cycle();
    let region = Region::new(ALLOCATOR);
    for _ in 0..3 {
        cycle();
    }
    let delta = region.change();
    assert_eq!(delta.allocations, 0);
    assert_eq!(delta.reallocations, 0);
    assert_eq!(delta.deallocations, 0);
    assert_eq!(engine.metrics().uploads, [16; 4]);
    assert_eq!(engine.metrics().program_drops, 0);
    assert_eq!(source.stats().in_use, 0);
    for pool in [pools.nv12, pools.uyvy] {
        assert_eq!(pool.stats().in_use, 0);
        assert_eq!(pool.stats().total_acquires, 16);
    }
    println!(
        "measured_ticks=12 uploads=48 allocations={} reallocations={} deallocations={}",
        delta.allocations, delta.reallocations, delta.deallocations
    );
}
