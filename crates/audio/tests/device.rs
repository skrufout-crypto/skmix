#![cfg(feature = "cpal")]
#![forbid(unsafe_code)]

use audio::{AudioEngine, CpalInput};
use skmix_core::{AudioSourceSelect, ControlCommand, FramePool, FrameRate, MasterClock};
use std::time::{Duration, Instant};

/// This exercise opens the default system capture device. Only counters and
/// timing are reported. Samples never leave the process.
#[test]
#[ignore = "requires an available, authorized system capture device for 5 minutes"]
fn cpal_5min_capture() {
    let devices = CpalInput::devices().unwrap();
    println!("capture device count = {}", devices.len());
    assert_ne!(devices.len(), 0);
    let fps = FrameRate::Fps50;
    let pool = FramePool::new("program", 10, 1920 * 8);
    let mut engine = AudioEngine::start_with_cpal(
        fps,
        std::array::from_fn(|_| crossbeam_channel::never()),
        pool.clone(),
        None,
    )
    .unwrap();
    engine
        .command(ControlCommand::SetAudioSource(
            AudioSourceSelect::ExternalCpal,
        ))
        .unwrap();
    let started = Instant::now();
    let mut clock = MasterClock::new(fps);
    let mut capturing: Option<(Instant, u64)> = None;
    loop {
        let tick = clock.tick();
        engine.tick(tick, [false; 4]).unwrap();
        let audio = engine
            .output()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(audio.num_samples_per_channel, 960);
        assert_eq!(audio.pts, tick.pts);
        let capture = engine.cpal_stats().unwrap();
        if let Some((at, initial)) = capturing {
            assert!(capture.connected, "capture interrupted: {capture:?}");
            let elapsed = Instant::now().duration_since(at);
            if elapsed >= Duration::from_secs(300) {
                let count = capture.frames - initial;
                let nominal = u64::from(capture.input_hz) * 300;
                println!(
                    "capture = {capture:?}, duration = {elapsed:?}, measured frames = {count}"
                );
                assert!(count.abs_diff(nominal) < nominal / 100);
                break;
            }
        } else if capture.connected && engine.stats().selected == Some(4) {
            println!("capture started = {capture:?}");
            capturing = Some((Instant::now(), capture.frames));
        } else {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no input: {capture:?}"
            );
        }
    }
    let capture = engine.cpal_stats().unwrap();
    let before = Instant::now();
    engine.stop().unwrap();
    let stop = before.elapsed();
    let stats = engine.stats();
    println!(
        "stop = {stop:?}, ticks = {}, output drops = {}, missed ticks = {}, external = {:?}",
        stats.ticks,
        stats.output_drops,
        clock.stats().missed_ticks,
        stats.inputs[4]
    );
    assert!(stop <= Duration::from_millis(200));
    assert_eq!(capture.dropped_frames, 0);
    assert_eq!(capture.retries, 0);
    assert_eq!(stats.output_drops, 0);
    assert_eq!(stats.inputs[4].underruns, 0);
    assert_eq!(stats.inputs[4].overruns, 0);
    assert_eq!(pool.stats().in_use, 0);
}
