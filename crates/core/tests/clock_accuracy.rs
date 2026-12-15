#![forbid(unsafe_code)]
#![deny(clippy::all, clippy::pedantic)]

mod common;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

use skmix_core::{ClockTick, FrameRate, MasterClock};

use common::{artifact_path, quantiles_ns};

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
    let virtual_ci = std::env::var("SKMIX_VIRTUAL_CI").as_deref() == Ok("1");
    let policy = if cfg!(debug_assertions) {
        "debug_observe"
    } else if virtual_ci {
        "virtual_ci"
    } else if cfg!(windows) {
        "windows"
    } else {
        "observe"
    };
    let mut raw = BufWriter::new(File::create(artifact_path("clock_jitter_50p_60p.csv"))?);
    let mut summary = BufWriter::new(File::create(artifact_path("clock_jitter.csv"))?);
    writeln!(
        raw,
        "fps,frame_index,scheduled_ns,target_ns,actual_ns,lateness_ns,missed_ticks,pts_90k"
    )?;
    writeln!(
        summary,
        "os,policy,fps,samples,min_ns,p50_ns,p95_ns,p99_ns,max_ns,missed_ticks"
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
        let count = delays.len();
        let os = std::env::consts::OS;
        println!(
            "{fps}p {os}/{policy}: n={count} min/p50/p95/p99/max={min}/{p50}/{p95}/{p99}/{max} ns, missed={missed}"
        );
        writeln!(
            summary,
            "{os},{policy},{fps},{count},{min},{p50},{p95},{p99},{max},{missed}"
        )?;
        passed &= match policy {
            "windows" => p95 <= 300_000 && p99 <= 500_000,
            "virtual_ci" => p99 <= 2_000_000,
            _ => true,
        };
    }
    raw.flush()?;
    summary.flush()?;
    assert!(
        passed,
        "jitter exceeded {policy} limits (see clock_jitter.csv)"
    );
    Ok(())
}
