//! Fifteen seconds of synthetic 1080p60 capture with full-frame memory copies.
#![forbid(unsafe_code)]
#![deny(clippy::all, clippy::pedantic)]

mod common;

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    ops::Range,
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

use skmix_core::{
    ChannelId, ClockTick, ColorMatrix, ColorRange, FramePool, FrameRate, HighPrecisionSleep,
    LatestFrameSlot, MasterClock, PixelFormat, PoolPresets, PoolStats, Pts90k, SleepStrategy,
    SlotStats, VideoFormat, VideoFrame,
};

const RATE: FrameRate = FrameRate::Fps60;
const FRAMES: u64 = 15 * 60;
const LOST_CHANNEL: usize = 2;
const BLACKOUT: Range<u64> = 360..420;
const FORMATS: [PixelFormat; 4] = [
    PixelFormat::Nv12,
    PixelFormat::Uyvy422,
    PixelFormat::V210,
    PixelFormat::Rgba8,
];

struct Camera {
    id: ChannelId,
    pool: FramePool,
    slot: LatestFrameSlot<VideoFrame>,
}

struct Reading {
    sequence: Option<u64>,
    slot: SlotStats,
    pool: PoolStats,
    signal_lost: bool,
    age_us: Option<u128>,
}

struct Sample {
    tick: ClockTick,
    inputs: [Reading; 4],
}

impl Camera {
    fn produce(&self, ready: &Barrier) {
        let channel = self.id.index();
        let format = VideoFormat {
            width: 1920,
            height: 1080,
            pixel_format: FORMATS[channel],
            color_matrix: ColorMatrix::Bt709,
            color_range: if channel == 3 {
                ColorRange::Full
            } else {
                ColorRange::Limited
            },
            source_fps: Some(60.0),
        };
        let bytes = format.compute_layout(256).unwrap().total_bytes;
        let mut source = vec![self.id.get(); bytes];
        let mut timer = HighPrecisionSleep::default();
        // Independent camera phases and repeatable input jitter of up to ±1 ms.
        let phase_us = [2_000, 5_000, 8_000, 11_000][channel];
        let amplitude_us = [100, 250, 500, 1_000][channel];
        let mut seed = 1 + u64::from(self.id.get());
        ready.wait();
        let start = Instant::now();
        for sequence in 0..FRAMES {
            if channel == LOST_CHANNEL && BLACKOUT.contains(&sequence) {
                continue;
            }
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let offset = phase_us - amplitude_us + (seed >> 32) % (2 * amplitude_us + 1);
            let grid = Duration::from_nanos(sequence * 1_000_000_000 / u64::from(RATE.fps_num()));
            let capture = timer.sleep_until(start + grid + Duration::from_micros(offset));
            let Some(mut buffer) = self.pool.try_acquire() else {
                // Keep all four cameras running. Check every failure counter after the CSV is saved.
                continue;
            };
            source[..8].copy_from_slice(&sequence.to_le_bytes());
            buffer.as_mut_slice()[..bytes].copy_from_slice(&source);
            let pts = Pts90k(i64::try_from(sequence).unwrap() * RATE.pts_increment_90khz());
            let frame =
                VideoFrame::new(buffer.into_shared(), format, 256, pts, capture, sequence).unwrap();
            self.slot.push(frame);
        }
    }

    fn read(&self, now: Instant) -> Reading {
        let (frame, slot) = self.slot.take_with_stats();
        let sequence = frame.map(|frame| {
            let data = frame.buffer.as_slice();
            assert_eq!(data[..8], frame.sequence.to_le_bytes());
            assert_eq!(data[frame.valid_bytes - 1], self.id.get());
            frame.sequence
        });
        Reading {
            sequence,
            slot,
            pool: self.pool.stats(),
            signal_lost: slot.is_signal_lost(now),
            age_us: slot
                .last_push_instant
                .map(|last| now.saturating_duration_since(last).as_micros()),
        }
    }
}

fn run(cameras: &[Camera; 4]) -> Vec<Sample> {
    let ready = Barrier::new(cameras.len() + 1);
    let mut samples = Vec::with_capacity(usize::try_from(FRAMES).unwrap());
    thread::scope(|scope| {
        for camera in cameras {
            let ready = &ready;
            scope.spawn(move || camera.produce(ready));
        }
        ready.wait();
        let mut clock = MasterClock::new(RATE);
        loop {
            let tick = clock.tick();
            if tick.frame_index == 0 {
                continue;
            }
            let inputs = cameras
                .each_ref()
                .map(|camera| camera.read(tick.actual_instant));
            samples.push(Sample { tick, inputs });
            if tick.frame_index >= FRAMES {
                break;
            }
        }
    });
    samples
}

fn write_inputs(out: &mut impl Write, prefix: &str, inputs: &[Reading; 4]) -> io::Result<()> {
    for (channel, input) in inputs.iter().enumerate() {
        let sequence = input
            .sequence
            .map(|value| value.to_string())
            .unwrap_or_default();
        let age = input
            .age_us
            .map(|value| value.to_string())
            .unwrap_or_default();
        let slot = &input.slot;
        let pool = &input.pool;
        writeln!(
            out,
            "{prefix},{channel},{:?},{sequence},{age},{},{},{},{},{},{},{},{},{}",
            FORMATS[channel],
            input.signal_lost,
            slot.pushed,
            slot.consumed,
            slot.overwritten_drops,
            pool.capacity,
            pool.in_use,
            pool.peak_in_use,
            pool.total_acquires,
            pool.acquire_failures
        )?;
    }
    Ok(())
}

fn write_csv(samples: &[Sample], drained: &[Reading; 4]) -> io::Result<()> {
    let path = common::artifact_path("stress_metrics.csv");
    let mut out = BufWriter::new(File::create(&path)?);
    writeln!(
        out,
        "snapshot,frame_index,pts90k,lateness_ns,missed_ticks,channel,pixel_format,sequence,\
         last_push_age_us,signal_lost,pushed,consumed,overwritten_drops,capacity,in_use,\
         peak_in_use,total_acquires,acquire_failures"
    )?;
    for sample in samples {
        let tick = &sample.tick;
        let prefix = format!(
            "tick,{},{},{},{}",
            tick.frame_index,
            tick.pts.0,
            tick.lateness_ns(),
            tick.missed_ticks
        );
        write_inputs(&mut out, &prefix, &sample.inputs)?;
    }
    write_inputs(&mut out, "drained,,,,", drained)?;
    out.flush()?;
    println!("stress CSV: {}", path.display());
    Ok(())
}

#[test]
fn four_cameras_and_one_second_of_signal_loss() -> io::Result<()> {
    let preset = PoolPresets::for_sports_1080p();
    let cameras = ChannelId::ALL.map(|id| Camera {
        id,
        pool: preset.inputs[id.index()].build(),
        slot: LatestFrameSlot::new(),
    });
    let samples = run(&cameras);
    let drained = cameras.each_ref().map(|camera| camera.read(Instant::now()));
    write_csv(&samples, &drained)?;

    let delays: Vec<_> = samples
        .iter()
        .map(|sample| sample.tick.lateness_ns())
        .collect();
    let missed: u64 = samples.iter().map(|sample| sample.tick.missed_ticks).sum();
    let [min, p50, p95, p99, max] = common::quantiles_ns(&delays);
    println!(
        "4x1080p60: ticks={} missed={missed} jitter_ns min={min} p50={p50} p95={p95} p99={p99} max={max}",
        samples.len()
    );
    for (channel, input) in drained.iter().enumerate() {
        let lost = samples
            .iter()
            .filter(|s| s.inputs[channel].signal_lost)
            .count();
        println!(
            "channel={channel} lost_ticks={lost} pushed={} consumed={} overwritten={} pool={:?}",
            input.slot.pushed, input.slot.consumed, input.slot.overwritten_drops, input.pool
        );
        assert_eq!(input.pool.in_use, 0);
        assert_eq!(input.pool.acquire_failures, 0);
        assert_eq!(input.pool.total_acquires, input.slot.pushed);
        assert_eq!(
            input.slot.pushed,
            input.slot.consumed + input.slot.overwritten_drops
        );
        assert_eq!(lost > 0, channel == LOST_CHANNEL);
        assert!(!input.signal_lost);
        let expected = if channel == LOST_CHANNEL {
            FRAMES - (BLACKOUT.end - BLACKOUT.start)
        } else {
            FRAMES
        };
        assert_eq!(input.slot.pushed, expected);
    }
    let loss = samples
        .iter()
        .position(|s| s.inputs[LOST_CHANNEL].signal_lost)
        .unwrap();
    assert!(samples[loss].inputs[LOST_CHANNEL].age_us.unwrap() >= 500_000);
    assert!(samples[loss + 1..].iter().any(|sample| {
        let reading = &sample.inputs[LOST_CHANNEL];
        !reading.signal_lost && reading.sequence.is_some_and(|seq| seq >= BLACKOUT.end)
    }));
    Ok(())
}
