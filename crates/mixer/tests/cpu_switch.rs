//! Routing and lifetime contracts on a host without a graphics adapter.
#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use mixer::{
    BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools, RenderJob,
    HEIGHT, NV12_BYTES, NV12_STRIDE, WIDTH,
};
use skmix_config::AppConfig;
use skmix_core::{
    AudioFrame, ChannelId, ClockTick, ColorMatrix, ColorRange, ControlCommand, FramePool,
    FrameRate, InputSender, InputStatus, MasterClock, MediaError, PixelFormat, Pts90k,
    TelemetrySnapshot, VideoFormat, VideoFrame, VirtualClock, BUFFER_ALIGNMENT,
};

const FORMAT: VideoFormat = VideoFormat {
    width: WIDTH,
    height: HEIGHT,
    pixel_format: PixelFormat::Nv12,
    color_matrix: ColorMatrix::Bt709,
    color_range: ColorRange::Limited,
    source_fps: Some(50.0),
};

fn input(pool: &FramePool, capture: Instant, level: u8) -> VideoFrame {
    let mut lease = pool.try_acquire().unwrap();
    let (y, uv) = lease
        .as_mut_slice()
        .split_at_mut(NV12_STRIDE * HEIGHT as usize);
    y.fill(level);
    uv.fill(128);
    VideoFrame::new(
        lease.into_shared(),
        FORMAT,
        BUFFER_ALIGNMENT,
        Pts90k(0),
        capture,
        0,
    )
    .unwrap()
}

fn publish(tx: &InputSender, pool: &FramePool, capture: Instant, level: u8) {
    tx.set_status(InputStatus::Active { format: FORMAT });
    tx.push_video(input(pool, capture, level));
}

fn check_output(frame: &ProgramFrame, tick: ClockTick, level: u8, packed: bool) {
    assert_eq!(frame.job.pts, tick.pts);
    assert_eq!(frame.job.instant, tick.target_instant);
    assert_eq!(frame.job.sequence, tick.frame_index);
    assert_eq!(frame.job.uyvy, packed);
    assert_eq!(frame.uyvy.is_some(), packed);
    assert!(frame.gpu_ns.is_none());
    assert_eq!(frame.nv12.buffer.as_slice()[0], level);
    if let Some(uyvy) = &frame.uyvy {
        assert_eq!(&uyvy.buffer.as_slice()[..4], &[128, level, 128, level]);
    }
    for plane in [&frame.nv12].into_iter().chain(frame.uyvy.iter()) {
        assert_eq!(plane.pts, tick.pts);
        assert_eq!(plane.capture_instant, tick.target_instant);
        assert_eq!(plane.sequence, tick.frame_index);
    }
}

#[derive(Default)]
struct Monitor {
    pending: Option<ClockTick>,
    frames: usize,
}

impl MixerSink for Monitor {
    fn audio(&mut self, _: AudioFrame) {}

    fn tick(&mut self, tick: ClockTick, job: Option<RenderJob>, snapshot: &TelemetrySnapshot) {
        assert!(self.pending.replace(tick).is_none());
        let job = job.unwrap();
        assert_eq!(job.program.index(), [0, 3][self.frames]);
        assert_eq!(job.program, snapshot.program);
        assert_eq!(job.slates, [false, true, true, false]);
        assert_eq!(snapshot.mixer.uploads, [1, 0, 0, 1]);
        assert_eq!(snapshot.mixer.program_drops, 0);
    }

    fn video(&mut self, frame: ProgramFrame) {
        assert_eq!(frame.job.program.index(), [0, 3][self.frames]);
        check_output(
            &frame,
            self.pending.take().unwrap(),
            [80, 190][self.frames],
            true,
        );
        self.frames += 1;
    }
}

#[test]
fn cut_takes_effect_on_this_tick_without_relabeling_previous_readback() {
    let mut config = AppConfig::sports(FrameRate::Fps50);
    // A debug renderer can spend more than the default timeout on a single frame.
    // The exact expiry boundary is tested separately with the virtual clock.
    config.project.signal_lost_timeout_ms = 60_000;
    let pools = ProgramPools::new(1);
    let source = FramePool::new("source", 2, NV12_BYTES);
    let audio = FramePool::new("audio", 8, 16_384);
    let engine =
        MixerEngine::new(&config.project, BackendChoice::Cpu, pools.clone(), true).unwrap();
    let [(tx0, rx0), (_tx1, rx1), (_tx2, rx2), (tx3, rx3)] =
        std::array::from_fn(|_| InputSender::new(4));
    let mut session =
        MixerSession::new(engine, [rx0, rx1, rx2, rx3], audio.clone(), &config.audio).unwrap();
    let telemetry = session.telemetry();
    let mut sink = Monitor::default();
    publish(&tx0, &source, Instant::now(), 80);
    publish(&tx3, &source, Instant::now(), 190);
    session.step([], &mut sink).unwrap();
    assert_eq!(source.stats().in_use, 0);
    let destination = ChannelId::ALL[3];
    session
        .step([ControlCommand::Cut(destination)], &mut sink)
        .unwrap();
    assert_eq!(telemetry.snapshot().program, destination);
    session.finish(&mut sink).unwrap();
    assert!(sink.pending.is_none());
    assert_eq!(sink.frames, 2);
    for pool in [source, pools.nv12, pools.uyvy, audio] {
        assert_eq!(pool.stats().in_use, 0);
    }
}

struct CutNotification(crossbeam_channel::Sender<()>);

#[cfg(not(feature = "cpal"))]
#[test]
fn both_control_paths_require_the_mixer_cpal_feature() {
    let config = AppConfig::sports(FrameRate::Fps50);
    let engine = MixerEngine::new(
        &config.project,
        BackendChoice::Cpu,
        ProgramPools::new(1),
        true,
    )
    .unwrap();
    let inputs = std::array::from_fn(|_| InputSender::new(1).1);
    let mut session = MixerSession::new(
        engine,
        inputs,
        FramePool::new("audio", 8, 16_384),
        &config.audio,
    )
    .unwrap();
    let command = ControlCommand::SetAudioSource(skmix_core::AudioSourceSelect::ExternalCpal);
    let (tx, _) = crossbeam_channel::bounded(1);
    let mut sink = CutNotification(tx);
    assert!(matches!(
        session.step([command.clone()], &mut sink),
        Err(MediaError::UnsupportedFormat)
    ));
    let mut worker = session.spawn(sink).unwrap();
    assert!(matches!(
        worker.command(command),
        Err(MediaError::UnsupportedFormat)
    ));
    worker.stop().unwrap();
}

impl MixerSink for CutNotification {
    fn audio(&mut self, _: AudioFrame) {}

    fn video(&mut self, frame: ProgramFrame) {
        if frame.job.program == ChannelId::ALL[2] {
            assert!(frame.job.slates[2]);
            assert_eq!(frame.nv12.buffer.as_slice()[0], 16);
            assert!(frame.uyvy.is_some());
            let _ = self.0.try_send(());
        }
    }
}

#[test]
fn worker_stop_joins_audio_and_releases_both_program_pools() {
    let config = AppConfig::sports(FrameRate::Fps50);
    let pools = ProgramPools::new(1);
    let audio = FramePool::new("audio", 8, 16_384);
    let engine =
        MixerEngine::new(&config.project, BackendChoice::Cpu, pools.clone(), true).unwrap();
    let inputs = std::array::from_fn(|_| InputSender::new(1).1);
    let session = MixerSession::new(engine, inputs, audio.clone(), &config.audio).unwrap();
    let (tx, rx) = crossbeam_channel::bounded(1);
    let mut worker = session.spawn(CutNotification(tx)).unwrap();
    let target = ChannelId::ALL[2];
    worker.command(ControlCommand::Cut(target)).unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    worker.stop().unwrap();
    let snapshot = worker.telemetry.snapshot();
    assert_eq!(snapshot.program, target);
    assert_eq!(snapshot.mixer.program_drops, 0);
    for pool in [pools.nv12, pools.uyvy, audio] {
        assert!(pool.stats().total_acquires > 0);
        assert_eq!(pool.stats().in_use, 0);
    }
}

#[test]
fn corrupt_layout_never_reaches_a_readback() {
    let project = AppConfig::sports(FrameRate::Fps50).project;
    let pools = ProgramPools::new(1);
    let mut engine = MixerEngine::new(&project, BackendChoice::Cpu, pools.clone(), false).unwrap();
    let mut clock = MasterClock::with_strategy(project.fps, VirtualClock::new());
    let source = FramePool::new("source", 1, NV12_BYTES);
    let (tx, rx) = InputSender::new(1);
    let inputs = [
        rx,
        InputSender::new(1).1,
        InputSender::new(1).1,
        InputSender::new(1).1,
    ];
    tx.set_status(InputStatus::Active { format: FORMAT });
    for damage in 0..4 {
        let tick = clock.tick();
        let mut frame = input(&source, tick.actual_instant, 90);
        match damage {
            0 => frame.valid_bytes -= 1,
            1 => frame.strides[0] = 1,
            2 => frame.plane_offsets[1] = 0,
            _ => frame.strides[1] = usize::MAX,
        }
        tx.push_video(frame);
        let err = engine.render(tick, &inputs).unwrap_err();
        match damage {
            0 => assert!(matches!(err, MediaError::BufferTooSmall { .. })),
            1 | 2 => assert!(matches!(err, MediaError::UnsupportedFormat)),
            _ => assert!(matches!(err, MediaError::SizeOverflow)),
        }
        assert_eq!(engine.pending(), 0);
        assert_eq!(engine.metrics().uploads, [0; 4]);
        assert_eq!(source.stats().in_use, 0);
    }
    assert_eq!(pools.nv12.stats().total_acquires, 0);
}

#[test]
fn missing_png_expires_to_black_then_same_sequence_recovers_and_signal_loss_is_immediate() {
    let dir = tempfile::tempdir().unwrap();
    let mut project = AppConfig::sports(FrameRate::Fps50).project;
    project.slate_image_path = Some(dir.path().join("missing.png"));
    assert_eq!(project.signal_lost_timeout_ms, 500);
    let pools = ProgramPools::new(1);
    let mut engine = MixerEngine::new(&project, BackendChoice::Cpu, pools.clone(), false).unwrap();
    let mut clock = MasterClock::with_strategy(project.fps, VirtualClock::new());
    let source = FramePool::new("source", 1, NV12_BYTES);
    let (tx, rx) = InputSender::new(1);
    let inputs = [
        rx,
        InputSender::new(1).1,
        InputSender::new(1).1,
        InputSender::new(1).1,
    ];
    let capture = clock.tick().actual_instant;
    for _ in 1..24 {
        clock.tick();
    }
    for (i, level) in [72, 72, 16, 170, 16].into_iter().enumerate() {
        let tick = clock.tick();
        match i {
            0 => publish(&tx, &source, capture, 72),
            // Same sequence and format, with poisoned bytes. At exactly 500 ms
            // the cached image is still eligible. By 520 ms it must expire.
            1 => publish(&tx, &source, capture, 216),
            3 => publish(&tx, &source, tick.actual_instant, 170),
            4 => tx.set_status(InputStatus::SignalLost),
            _ => {}
        }
        let packed = i == 1 || i == 3;
        engine.set_uyvy(packed);
        let job = engine.render(tick, &inputs).unwrap().unwrap();
        assert_eq!(job.slates, [level == 16, true, true, true]);
        let mut snapshot = TelemetrySnapshot::new(engine.program(), project.fps);
        engine.snapshot(&mut snapshot);
        assert_eq!(snapshot.inputs[0].0 == InputStatus::SignalLost, level == 16);
        assert_eq!(engine.metrics().uploads[0], if i < 3 { 1 } else { 2 });
        if i == 1 {
            assert_eq!(engine.metrics().repeats[0], 1);
        }
        assert_eq!(source.stats().in_use, 0);
        check_output(&engine.poll().unwrap().unwrap(), tick, level, packed);
    }
    assert_eq!(pools.nv12.stats().total_acquires, 5);
    assert_eq!(pools.uyvy.stats().total_acquires, 2);
    assert_eq!(pools.nv12.stats().in_use, 0);
    assert_eq!(pools.uyvy.stats().in_use, 0);
}

#[test]
#[ignore = "release: scale a PNG slate to 1080p and simulate a stalled SDI consumer"]
fn png_is_loaded_once_and_optional_consumer_pressure_never_leaks_half_a_pair() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slate.png");
    image::RgbaImage::from_pixel(16, 9, image::Rgba([255; 4]))
        .save(&path)
        .unwrap();
    let mut project = AppConfig::sports(FrameRate::Fps50).project;
    project.slate_image_path = Some(path.clone());
    let pools = ProgramPools::new(1);
    let mut engine = MixerEngine::new(&project, BackendChoice::Cpu, pools.clone(), true).unwrap();
    std::fs::remove_file(path).unwrap();
    let inputs = std::array::from_fn(|_| InputSender::new(1).1);
    let mut clock = MasterClock::with_strategy(project.fps, VirtualClock::new());
    let tick = clock.tick();
    engine.render(tick, &inputs).unwrap().unwrap();
    assert!(engine.render(clock.tick(), &inputs).unwrap().is_none());
    let frame = engine.poll().unwrap().unwrap();
    check_output(&frame, tick, 235, true);
    drop(frame.nv12);
    let stalled = frame.uyvy.unwrap();
    engine.render(clock.tick(), &inputs).unwrap().unwrap();
    assert!(engine.poll().unwrap().is_none());
    assert_eq!(engine.pending(), 0);
    assert_eq!(pools.nv12.stats().in_use, 0);
    assert_eq!(engine.metrics().program_drops, 2);
    engine.set_uyvy(false);
    let tick = clock.tick();
    engine.render(tick, &inputs).unwrap().unwrap();
    check_output(&engine.poll().unwrap().unwrap(), tick, 235, false);
    drop(stalled);
    assert_eq!(pools.uyvy.stats().in_use, 0);
    assert_eq!(pools.nv12.stats().in_use, 0);
}
