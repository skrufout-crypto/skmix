//! This binary runs only this test. Count allocations across all threads.
#![forbid(unsafe_code)]
use audio::AudioProcessor;
use skmix_core::{
    AudioBusId, AudioInputId, ChannelId, ControlCommand, FramePool, FrameRate, MasterClock,
    VirtualClock,
};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};
use std::{
    alloc::System,
    hint::black_box,
    time::{Duration, Instant},
};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

#[test]
fn five_plls_three_mixes_true_peak_and_lufs_allocate_nothing() {
    const TICKS: usize = if cfg!(debug_assertions) { 80 } else { 3600 };
    let pool = FramePool::new("five", 6, 800 * 8);
    let mut p = AudioProcessor::new(FrameRate::Fps60, pool.clone()).unwrap();
    let mut clock = MasterClock::with_strategy(FrameRate::Fps60, VirtualClock::new());
    for id in AudioInputId::ALL {
        p.command(ControlCommand::SetInputAfv(id, false));
        for b in AudioBusId::ALL {
            p.command(ControlCommand::SetInputBusSend(id, b, true));
        }
    }
    let tone: [[f32; 2]; 800] = std::array::from_fn(|i| {
        let v = (f32::from(u16::try_from(i).unwrap()) * std::f32::consts::TAU / 48.0).sin() * 0.1;
        [v, -v]
    });
    let mut times = vec![Duration::ZERO; TICKS];
    let mut run = |i: usize| {
        p.command(ControlCommand::Cut(ChannelId::ALL[i % 4]));
        if i % 61 == 0 {
            p.command(ControlCommand::ResetBusIntegratedLufs(AudioBusId::BusB));
        }
        p.command(ControlCommand::SetBusMute(AudioBusId::Master, i % 9 == 0));
        for id in AudioInputId::ALL {
            p.push_input(id, &tone);
        }
        let frames = p.render_buses(clock.tick(), [true; 4]).unwrap();
        black_box(frames);
        black_box(p.stats());
    };
    for i in 0..16 {
        run(i);
    }
    let measured = Region::new(ALLOCATOR);
    for (i, t) in times.iter_mut().enumerate() {
        let start = Instant::now();
        run(i);
        *t = start.elapsed();
    }
    let delta = measured.change();
    assert_eq!(delta.allocations, 0);
    assert_eq!(delta.reallocations, 0);
    assert_eq!(delta.deallocations, 0);
    times.sort_unstable();
    let p99 = times[(TICKS * 99).div_ceil(100) - 1];
    let avg = times.iter().sum::<Duration>() / u32::try_from(TICKS).unwrap();
    let max = times[TICKS - 1];
    println!("audio_5x3 ticks={TICKS} rate=60 allocations={} reallocations={} deallocations={} mean_us={:.3} p99_us={:.3} max_us={:.3} in_use={}",delta.allocations,delta.reallocations,delta.deallocations,avg.as_secs_f64()*1e6,p99.as_secs_f64()*1e6,max.as_secs_f64()*1e6,pool.stats().in_use);
    assert_eq!(pool.stats().in_use, 0);
    assert_eq!(pool.stats().total_acquires, ((TICKS + 16) * 3) as u64);
    assert!(p.stats().inputs.iter().all(|l| l.ready));
    assert!(p.stats().buses[1].integrated_lufs.is_finite());
    if !cfg!(debug_assertions) && std::env::var_os("SKMIX_TIMING_GATE").is_some() {
        assert!(p99 <= Duration::from_micros(500));
    }
}
