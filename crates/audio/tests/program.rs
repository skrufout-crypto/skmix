#![forbid(unsafe_code)]

use audio::{AudioEngine, AudioProcessor, RAMP_SAMPLES};
use skmix_core::{
    AudioFormat, AudioFrame, AudioLevels, AudioSourceSelect, ChannelId, ControlCommand, FramePool,
    FrameRate, InputSender, MasterClock, MediaError, Pts90k, TelemetrySnapshot, VirtualClock,
};
use std::time::{Duration, Instant};

const A: ChannelId = ChannelId::ALL[0];
const B: ChannelId = ChannelId::ALL[1];
const BLOCK: usize = 800;

fn sample(frame: &AudioFrame, i: usize, side: usize) -> f32 {
    let start = i * 8 + side * 4;
    f32::from_le_bytes(
        frame.buffer.as_slice()[start..start + 4]
            .try_into()
            .unwrap(),
    )
}

fn prime(processor: &mut AudioProcessor) {
    processor.push_stereo(A, &[[0.25, 0.125]; 1792]);
    processor.push_stereo(B, &[[-0.25, -0.125]; 1792]);
}

fn block(processor: &mut AudioProcessor, clock: &mut MasterClock<VirtualClock>) -> AudioFrame {
    processor.push_stereo(A, &[[0.25, 0.125]; BLOCK]);
    processor.push_stereo(B, &[[-0.25, -0.125]; BLOCK]);
    processor.render(clock.tick(), [true; 4]).unwrap()
}

#[test]
fn afv_mute_gain_have_exact_five_ms_ramps_and_bounded_derivatives() {
    let fps = FrameRate::Fps60;
    let mut processor = AudioProcessor::new(fps, FramePool::new("audio", 2, 8 * BLOCK)).unwrap();
    let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
    prime(&mut processor);
    drop(block(&mut processor, &mut clock));
    let mut previous: f32 = 0.25;
    assert_eq!(RAMP_SAMPLES, 240);
    let mut clicks = 0;
    let mut max_step: f32 = 0.0;
    for (command, target) in [
        (ControlCommand::Cut(B), -0.25),
        (ControlCommand::SetAudioMute(true), 0.0),
        (ControlCommand::SetAudioMute(false), -0.25),
        (
            ControlCommand::SetAudioGainDb(12.0),
            -0.25 * 10.0_f32.powf(0.6),
        ),
        (ControlCommand::SetAudioGainDb(-60.0), -0.00025),
        (ControlCommand::SetAudioGainDb(0.0), -0.25),
        (
            ControlCommand::SetAudioSource(AudioSourceSelect::Channel(A)),
            0.25,
        ),
        (ControlCommand::Cut(B), 0.25),
        (
            ControlCommand::SetAudioSource(AudioSourceSelect::AudioFollowVideo),
            -0.25,
        ),
    ] {
        processor.command(command);
        let frame = block(&mut processor, &mut clock);
        let delta = (target - previous) / 240.0;
        for i in 0..BLOCK {
            let value = sample(&frame, i, 0);
            let step = value - previous;
            max_step = max_step.max(step.abs());
            let expected = if i < RAMP_SAMPLES { delta } else { 0.0 };
            if (step - expected).abs() > 2.0e-5 {
                clicks += 1;
            }
            assert!((sample(&frame, i, 1) - value * 0.5).abs() < 1e-5);
            previous = value;
        }
        assert!((sample(&frame, RAMP_SAMPLES - 1, 0) - target).abs() < 1e-5);
    }
    println!(
        "ramp samples = {RAMP_SAMPLES}, discontinuities = {clicks}, peak step = {max_step:.8}"
    );
    assert_eq!(clicks, 0);
}

#[test]
fn stereo_dbfs_peak_rms_and_loss_silence_reach_telemetry() {
    let fps = FrameRate::Fps60;
    let mut processor = AudioProcessor::new(fps, FramePool::new("audio", 3, 8 * BLOCK)).unwrap();
    let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
    prime(&mut processor);
    drop(block(&mut processor, &mut clock));
    drop(block(&mut processor, &mut clock));
    let mut snapshot = TelemetrySnapshot::new(A, fps);
    processor.stats().write_telemetry(&mut snapshot);
    for values in [snapshot.audio.peak_dbfs, snapshot.audio.rms_dbfs] {
        assert!((values[0] + 12.0412).abs() < 0.001);
        assert!((values[1] + 18.0618).abs() < 0.001);
    }
    let lost = [false, true, true, true];
    let fade = processor.render(clock.tick(), lost).unwrap();
    assert!((sample(&fade, 0, 0) - 0.25).abs() < 0.002);
    assert!(fade.buffer.as_slice()[RAMP_SAMPLES * 8..]
        .iter()
        .all(|&b| b == 0));
    let silence = processor.render(clock.tick(), lost).unwrap();
    assert!(silence.buffer.as_slice().iter().all(|&b| b == 0));
    processor.stats().write_telemetry(&mut snapshot);
    assert_eq!(snapshot.audio, AudioLevels::default());
    assert_eq!(processor.stats().selected, None);
    // No stale packet can survive a loss or be counted as an underrun.
    let priming = block(&mut processor, &mut clock);
    assert!(priming.buffer.as_slice().iter().all(|&b| b == 0));
    assert_eq!(processor.stats().inputs[0].underruns, 0);
}

#[test]
fn worker_clocks_every_project_rate_and_follows_cut_on_the_submitted_tick() {
    for fps in FrameRate::ALL {
        let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
        let count = fps.samples_per_frame_48k();
        let inputs = ChannelId::ALL.map(|_| InputSender::new(8));
        let raw = FramePool::new("raw", 4, 1920 * 8);
        let pool = FramePool::new("program", 10, count * 8);
        let mut engine = AudioEngine::start(
            fps,
            inputs.each_ref().map(|(_, rx)| rx.audio.clone()),
            pool.clone(),
        )
        .unwrap();
        for i in 0..8 {
            let tick = clock.tick();
            if i == 5 {
                engine.command(ControlCommand::Cut(B)).unwrap();
            }
            for (id, value) in [(A, 0.4_f32), (B, -0.3_f32)] {
                let mut buffer = raw.try_acquire().unwrap();
                for s in buffer.as_mut_slice().chunks_exact_mut(4) {
                    s.copy_from_slice(&value.to_le_bytes());
                }
                let frame = AudioFrame::new(
                    buffer.into_shared(),
                    AudioFormat::STEREO_48K,
                    count,
                    Pts90k(0),
                    Instant::now(),
                    i,
                )
                .unwrap();
                inputs[id.index()].0.try_push_audio(frame).unwrap();
            }
            engine.tick(tick, [true; 4]).unwrap();
            let out = engine
                .output()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert_eq!(out.format, AudioFormat::STEREO_48K);
            assert_eq!(out.sequence, i);
            assert_eq!(out.num_samples_per_channel, count);
            assert_eq!(out.pts, tick.pts);
            assert_eq!(out.capture_instant, tick.target_instant);
            if i >= 4 {
                let expected = if i < 5 { 0.4 } else { -0.3 };
                assert!((sample(&out, count - 1, 0) - expected).abs() < 1e-4);
            }
        }
        engine.stop().unwrap();
        engine.stop().unwrap();
        assert_eq!(engine.stats().ticks, 8);
        assert_eq!(engine.stats().output_drops, 0);
        assert_eq!(raw.stats().in_use, 0);
        assert_eq!(pool.stats().in_use, 0);
        assert!(matches!(
            engine.tick(clock.tick(), [true; 4]),
            Err(MediaError::Disconnected)
        ));
    }
}

#[test]
fn backpressure_is_counted_without_blocking_shutdown() {
    for capacity in [2, 10] {
        let fps = FrameRate::Fps50;
        let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
        let pool = FramePool::new("pressure", capacity, 960 * 8);
        let mut engine = AudioEngine::start(
            fps,
            std::array::from_fn(|_| crossbeam_channel::never()),
            pool.clone(),
        )
        .unwrap();
        for _ in 0..16 {
            engine.tick(clock.tick(), [false; 4]).unwrap();
        }
        engine.stop().unwrap();
        assert_eq!(engine.stats().ticks, 16);
        let kept = engine.output().try_iter().count();
        assert_eq!(kept, capacity.min(8));
        assert_eq!(engine.stats().output_drops, 16 - kept as u64);
        assert_eq!(pool.stats().in_use, 0);
    }
}

#[test]
fn malformed_ticks_and_small_buffers_are_rejected() {
    let fps = FrameRate::Fps25;
    let mut clock = MasterClock::with_strategy(fps, VirtualClock::new());
    let mut processor = AudioProcessor::new(fps, FramePool::new("bad", 1, 8)).unwrap();
    let tick = clock.tick();
    assert!(matches!(
        processor.render(tick, [true; 4]),
        Err(MediaError::BufferTooSmall { .. })
    ));
    assert!(matches!(
        processor.render(tick, [true; 4]),
        Err(MediaError::InvalidConfig(_))
    ));
    let mut wrong = clock.tick();
    wrong.pts.0 += 1;
    assert!(matches!(
        processor.render(wrong, [true; 4]),
        Err(MediaError::InvalidConfig(_))
    ));
}

#[test]
fn cameras_alone_never_attach_a_system_device() {
    let mut engine = AudioEngine::start(
        FrameRate::Fps60,
        std::array::from_fn(|_| crossbeam_channel::never()),
        FramePool::new("program", 2, BLOCK * 8),
    )
    .unwrap();
    engine.command(ControlCommand::Cut(B)).unwrap();
    #[cfg(not(feature = "cpal"))]
    assert!(matches!(
        engine.command(ControlCommand::SetAudioSource(
            AudioSourceSelect::ExternalCpal
        )),
        Err(MediaError::UnsupportedFormat)
    ));
    engine.stop().unwrap();
    #[cfg(feature = "cpal")]
    assert!(engine.cpal_stats().is_none());
}
