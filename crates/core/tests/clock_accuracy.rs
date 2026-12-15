#![forbid(unsafe_code)]
#![deny(clippy::all, clippy::pedantic)]

mod common;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use skmix_core::{ClockTick, FrameRate, MasterClock, Pts90k, SleepStrategy, VirtualClock};

use common::{artifact_path, quantiles_ns};

// Do not run four million virtual ticks concurrently with the live measurement.
static MEASUREMENT: Mutex<()> = Mutex::new(());

#[test]
fn virtual_million_frames_has_zero_pts_audio_and_deadline_drift() {
    const FRAMES: u64 = 1_000_000;
    let _guard = MEASUREMENT.lock().unwrap_or_else(PoisonError::into_inner);
    for rate in FrameRate::ALL {
        let mut clock = MasterClock::with_strategy(rate, VirtualClock::new());
        let fps = u64::from(rate.fps_num());
        let epoch = clock.strategy_mut().now();
        let mut samples = 0_u64;
        let mut pts = 0_i64;
        for index in 0..FRAMES {
            let tick = clock.tick();
            assert_eq!(tick.frame_index, index);
            assert_eq!(tick.pts, Pts90k(pts));
            assert_eq!(tick.target_instant, tick.actual_instant);
            let ns = tick.actual_instant.duration_since(epoch).as_nanos();
            assert_eq!(ns, u128::from(index * 1_000_000_000 / fps));
            samples += u64::try_from(rate.samples_per_frame_48k()).unwrap();
            pts += rate.pts_increment_90khz();
        }
        let pts_drift = i128::from(pts) - i128::from(FRAMES * 90_000 / fps);
        let audio_drift = i128::from(samples) - i128::from(FRAMES * 48_000 / fps);
        println!(
            "{fps}p: frames={FRAMES}, pts={pts}, samples={samples}, drift={pts_drift}/{audio_drift}"
        );
        assert_eq!((pts_drift, audio_drift), (0, 0));
        assert_eq!(clock.stats().missed_ticks, 0);
        assert_eq!(clock.stats().ticks, FRAMES);
        assert_eq!(clock.stats().max_lateness_us, 0);
    }
}

fn exceedances_ns(delays: &[u64]) -> [usize; 4] {
    [300_000, 500_000, 1_000_000, 2_000_000]
        .map(|limit| delays.iter().filter(|&&ns| ns > limit).count())
}

#[test]
fn nearest_rank_and_strict_thresholds_include_every_outlier() {
    let reversed: Vec<_> = (1..=100).rev().collect();
    assert_eq!(quantiles_ns(&reversed), [1, 50, 95, 99, 100]);
    let delays = [300_000, 500_000, 1_000_000, 2_000_000, 2_000_001];
    assert_eq!(exceedances_ns(&delays), [4, 3, 2, 1]);
}

// Generic CI variables never relax the local Windows acceptance limits.
fn limits(
    debug: bool,
    windows: bool,
    virtual_ci: Option<&str>,
) -> (&'static str, Option<u64>, Option<u64>) {
    match (debug, windows, virtual_ci) {
        (true, _, _) => ("debug_observe", None, None),
        (_, _, Some("1")) => ("virtual_ci", None, Some(2_000_000)),
        (_, true, _) => ("windows", Some(300_000), Some(500_000)),
        _ => ("observe", None, None),
    }
}

#[test]
fn release_ci_threshold_requires_explicit_opt_in() {
    for flag in [None, Some("0"), Some("true"), Some("")] {
        assert_eq!(
            limits(false, true, flag),
            ("windows", Some(300_000), Some(500_000))
        );
    }
    for windows in [false, true] {
        assert_eq!(
            limits(false, windows, Some("1")),
            ("virtual_ci", None, Some(2_000_000))
        );
        assert_eq!(
            limits(true, windows, Some("1")),
            ("debug_observe", None, None)
        );
    }
}

fn measure(rate: FrameRate) -> (Instant, Vec<ClockTick>) {
    let count = rate.fps_num() * 15;
    let mut samples = Vec::with_capacity(usize::try_from(count).unwrap());
    let mut clock = MasterClock::new(rate);
    let mut tick = clock.tick();
    let epoch = tick.scheduled_instant;
    // Exclude the immediately due frame zero, but retain any startup overrun.
    if tick.frame_index > 0 {
        samples.push(tick);
    }
    while tick.frame_index < u64::from(count) {
        tick = clock.tick();
        assert!(tick.actual_instant >= tick.target_instant);
        samples.push(tick);
    }
    let stats = clock.stats();
    assert_eq!(stats.ticks + stats.missed_ticks, tick.frame_index + 1);
    (epoch, samples)
}

#[test]
fn clock_accuracy_50p_60p() -> std::io::Result<()> {
    let _guard = MEASUREMENT.lock().unwrap_or_else(PoisonError::into_inner);
    let (policy, limit95, limit99) = limits(
        cfg!(debug_assertions),
        cfg!(windows),
        std::env::var("SKMIX_VIRTUAL_CI").ok().as_deref(),
    );
    let mut raw = BufWriter::new(File::create(artifact_path("clock_jitter_50p_60p.csv"))?);
    let mut summary = BufWriter::new(File::create(artifact_path("clock_jitter.csv"))?);
    writeln!(
        raw,
        "fps,frame_index,scheduled_ns,target_ns,actual_ns,lateness_ns,missed_ticks,pts_90k"
    )?;
    writeln!(
        summary,
        "os,policy,fps,samples,min_ns,p50_ns,p95_ns,p99_ns,max_ns,missed_ticks,\
         max_frame_index,gt_300us,gt_500us,gt_1000us,gt_2000us"
    )?;
    let mut passed = true;
    for rate in [FrameRate::Fps50, FrameRate::Fps60] {
        let fps = rate.fps_num();
        let (epoch, ticks) = measure(rate);
        let mut missed = 0;
        for tick in &ticks {
            missed += tick.missed_ticks;
            writeln!(
                raw,
                "{fps},{},{},{},{},{},{},{}",
                tick.frame_index,
                tick.scheduled_instant.duration_since(epoch).as_nanos(),
                tick.target_instant.duration_since(epoch).as_nanos(),
                tick.actual_instant.duration_since(epoch).as_nanos(),
                tick.lateness_ns(),
                tick.missed_ticks,
                tick.pts.0
            )?;
        }
        let delays: Vec<_> = ticks.iter().map(ClockTick::lateness_ns).collect();
        let [min, p50, p95, p99, max] = quantiles_ns(&delays);
        let [gt300, gt500, gt1000, gt2000] = exceedances_ns(&delays);
        // Use the first occurrence when several frames share the maximum.
        let max_frame = ticks[delays.iter().position(|&ns| ns == max).unwrap()].frame_index;
        let count = delays.len();
        let os = std::env::consts::OS;
        println!(
            "{fps}p {os}/{policy}: n={count} min/p50/p95/p99/max={min}/{p50}/{p95}/{p99}/{max} ns, \
             missed={missed}, max_frame_index={max_frame}, \
             above 300/500/1000/2000 us={gt300}/{gt500}/{gt1000}/{gt2000}"
        );
        writeln!(
            summary,
            "{os},{policy},{fps},{count},{min},{p50},{p95},{p99},{max},{missed},\
             {max_frame},{gt300},{gt500},{gt1000},{gt2000}"
        )?;
        passed &=
            limit95.is_none_or(|limit| p95 <= limit) && limit99.is_none_or(|limit| p99 <= limit);
    }
    raw.flush()?;
    summary.flush()?;
    assert!(
        passed,
        "jitter exceeded {policy} limits (see clock_jitter.csv)"
    );
    Ok(())
}
