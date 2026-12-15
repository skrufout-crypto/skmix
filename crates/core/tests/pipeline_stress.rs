//! Fifteen seconds of synthetic 1080p60 capture with full-frame memory copies.
#![forbid(unsafe_code)]
#![deny(clippy::all, clippy::pedantic)]

mod common;

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    ops::Range,
    thread,
    time::{Duration, Instant},
};

use skmix_core::{
    ChannelId, ClockTick, ColorMatrix, ColorRange, FramePool, FrameRate, HighPrecisionSleep,
    LatestFrameSlot, MasterClock, PixelFormat, PoolPresets, PoolStats, Pts90k, SleepStrategy,
    SlotStats, VideoFormat, VideoFrame, SIGNAL_LOSS_TIMEOUT,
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
    format: VideoFormat,
    source: Vec<u8>,
    pool: FramePool,
    slot: LatestFrameSlot<VideoFrame>,
}

struct Reading {
    sequence: Option<u64>,
    slot: SlotStats,
    pool: PoolStats,
    signal_lost: bool,
    observed: Instant,
    age: Option<Duration>,
}

struct Sample {
    tick: ClockTick,
    inputs: [Reading; 4],
}

struct Run {
    epoch: Instant,
    samples: Vec<Sample>,
    // Producer timestamps for frames 359 and 420, even if the mixer misses either.
    edges: [Option<Instant>; 2],
}

impl Camera {
    fn new(id: ChannelId, preset: &PoolPresets) -> Self {
        let channel = id.index();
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
        let spec = if format.pixel_format == PixelFormat::V210 {
            preset.v210_inputs[channel]
        } else {
            preset.inputs[channel]
        };
        Self {
            id,
            format,
            source: vec![id.get(); bytes],
            pool: spec.build(),
            slot: LatestFrameSlot::new(),
        }
    }

    fn produce(&self, start: Instant) -> [Option<Instant>; 2] {
        let channel = self.id.index();
        let mut edges = [None; 2];
        let mut timer = HighPrecisionSleep::default();
        // Independent camera phases and repeatable input jitter of up to ±1 ms.
        let phase_us = [2_000, 5_000, 8_000, 11_000][channel];
        let amplitude_us = [100, 250, 500, 1_000][channel];
        let mut seed = 1 + u64::from(self.id.get());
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
            let payload = &mut buffer.as_mut_slice()[..self.source.len()];
            payload.copy_from_slice(&self.source);
            payload[..8].copy_from_slice(&sequence.to_le_bytes());
            let pts = Pts90k(i64::try_from(sequence).unwrap() * RATE.pts_increment_90khz());
            let frame = VideoFrame::new(
                buffer.into_shared(),
                self.format,
                256,
                pts,
                capture,
                sequence,
            )
            .unwrap();
            self.slot.push(frame);
            if channel == LOST_CHANNEL {
                if sequence == BLACKOUT.start - 1 {
                    edges[0] = self.slot.last_push_instant();
                } else if sequence == BLACKOUT.end {
                    edges[1] = self.slot.last_push_instant();
                }
            }
        }
        edges
    }

    fn read(&self) -> Reading {
        let (frame, slot) = self.slot.take_with_stats();
        // A producer can publish between the clock wake and the actual slot read.
        let observed = Instant::now();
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
            signal_lost: slot.is_signal_lost(observed),
            observed,
            age: slot
                .last_push_instant
                .map(|last| observed.duration_since(last)),
        }
    }
}

fn run(cameras: &[Camera; 4]) -> Run {
    // Share frame zero across all four timelines, independent of OS thread launch order.
    let (release, starts) = crossbeam_channel::bounded(cameras.len());
    let mut samples = Vec::with_capacity(usize::try_from(FRAMES).unwrap());
    thread::scope(|scope| {
        let workers = cameras.each_ref().map(|camera| {
            let starts = &starts;
            scope.spawn(move || camera.produce(starts.recv().unwrap()))
        });
        let mut clock = MasterClock::new(RATE);
        let mut tick = clock.tick();
        let epoch = tick.scheduled_instant;
        for _ in cameras {
            release.send(epoch).unwrap();
        }
        loop {
            if tick.frame_index != 0 {
                let inputs = cameras.each_ref().map(Camera::read);
                samples.push(Sample { tick, inputs });
            }
            if tick.frame_index >= FRAMES {
                break;
            }
            tick = clock.tick();
        }
        let edges = workers.map(|worker| worker.join().unwrap())[LOST_CHANNEL];
        Run {
            epoch,
            samples,
            edges,
        }
    })
}

fn write_inputs(
    out: &mut impl Write,
    prefix: &str,
    inputs: &[Reading; 4],
    run: &Run,
) -> io::Result<()> {
    let relative_ns = |time: Instant| time.duration_since(run.epoch).as_nanos().to_string();
    for (channel, input) in inputs.iter().enumerate() {
        let sequence = input
            .sequence
            .map(|value| value.to_string())
            .unwrap_or_default();
        let legacy_micros = input
            .age
            .map(|age| age.as_micros().to_string())
            .unwrap_or_default();
        let age_ns = input
            .age
            .map(|age| age.as_nanos().to_string())
            .unwrap_or_default();
        let slot = &input.slot;
        let pool = &input.pool;
        let observed_ns = relative_ns(input.observed);
        let push_ns = slot.last_push_instant.map(relative_ns).unwrap_or_default();
        let edges = if channel == LOST_CHANNEL {
            run.edges
        } else {
            [None; 2]
        };
        let [before_ns, after_ns] = edges.map(|edge| edge.map(relative_ns).unwrap_or_default());
        writeln!(
            out,
            "{prefix},{channel},{:?},{sequence},{legacy_micros},{},{},{},{},{},{},{},{},{},\
             {},{observed_ns},{push_ns},{age_ns},{before_ns},{after_ns}",
            FORMATS[channel],
            input.signal_lost,
            slot.pushed,
            slot.consumed,
            slot.overwritten_drops,
            pool.capacity,
            pool.in_use,
            pool.peak_in_use,
            pool.total_acquires,
            pool.acquire_failures,
            channel + 1
        )?;
    }
    Ok(())
}

fn write_csv(run: &Run, drained: &[Reading; 4]) -> io::Result<()> {
    let path = common::artifact_path("stress_metrics.csv");
    let mut out = BufWriter::new(File::create(&path)?);
    writeln!(
        out,
        "snapshot,frame_index,pts90k,lateness_ns,missed_ticks,channel,pixel_format,sequence,\
         last_push_age_us,signal_lost,pushed,consumed,overwritten_drops,capacity,in_use,\
         peak_in_use,total_acquires,acquire_failures,channel_number,observed_ns,last_push_ns,\
         last_push_age_ns,pre_loss_push_ns,post_loss_push_ns"
    )?;
    for sample in &run.samples {
        let tick = &sample.tick;
        let prefix = format!(
            "tick,{},{},{},{}",
            tick.frame_index,
            tick.pts.0,
            tick.lateness_ns(),
            tick.missed_ticks
        );
        write_inputs(&mut out, &prefix, &sample.inputs, run)?;
    }
    write_inputs(&mut out, "drained,,,,", drained, run)?;
    out.flush()?;
    println!("stress CSV: {}", path.display());
    Ok(())
}

fn check_outage(run: &Run) {
    let [before, after] = run
        .edges
        .map(|edge| edge.expect("both sides of the blackout were published"));
    let gap = after.duration_since(before);
    let samples = &run.samples;
    let first = samples
        .iter()
        .position(|sample| sample.inputs[LOST_CHANNEL].signal_lost)
        .expect("channel #3 never reported SignalLost");
    let recovered = samples[first..]
        .iter()
        .position(|sample| !sample.inputs[LOST_CHANNEL].signal_lost)
        .map(|offset| first + offset)
        .expect("channel #3 did not recover");
    let lost = &samples[first].inputs[LOST_CHANNEL];
    let resumed = &samples[recovered].inputs[LOST_CHANNEL];
    let scheduled_ns =
        u128::from(BLACKOUT.end - BLACKOUT.start) * 1_000_000_000 / u128::from(RATE.fps_num());
    let age = lost.observed.duration_since(before);
    println!(
        "channel #3 V210: missing_sequences={BLACKOUT:?} scheduled_blackout_ns={scheduled_ns} \
         publish_gap_ns={} first_lost_tick={} first_lost_age_ns={} lost_ticks={} \
         first_recovered_tick={} recovery_sequence={:?} observed_lost_ns={} recovery_latency_ns={}",
        gap.as_nanos(),
        samples[first].tick.frame_index,
        age.as_nanos(),
        recovered - first,
        samples[recovered].tick.frame_index,
        resumed.sequence,
        resumed.observed.duration_since(lost.observed).as_nanos(),
        resumed.observed.duration_since(after).as_nanos()
    );
    assert_eq!(scheduled_ns, 1_000_000_000);
    assert!(gap > SIGNAL_LOSS_TIMEOUT);
    assert!(age > SIGNAL_LOSS_TIMEOUT);
    assert!(resumed.sequence.is_some_and(|seq| seq >= BLACKOUT.end));
    assert!(resumed.observed >= after);
    for (index, sample) in samples.iter().enumerate() {
        let input = &sample.inputs[LOST_CHANNEL];
        assert_eq!(input.signal_lost, (first..recovered).contains(&index));
        if input.signal_lost {
            assert_eq!(input.slot.pushed, BLACKOUT.start);
            assert_eq!(input.slot.last_push_instant, Some(before));
        }
        if let Some(seq) = input.sequence {
            assert!(!BLACKOUT.contains(&seq));
        }
        for reading in &sample.inputs {
            assert_eq!(
                reading.signal_lost,
                reading
                    .age
                    .is_some_and(|age| age > Duration::from_millis(500))
            );
        }
    }
}

#[test]
fn four_cameras_and_one_second_of_signal_loss() -> io::Result<()> {
    let preset = PoolPresets::for_sports_1080p();
    let cameras = ChannelId::ALL.map(|id| Camera::new(id, &preset));
    let run = run(&cameras);
    let drained = cameras.each_ref().map(Camera::read);
    write_csv(&run, &drained)?;
    let samples = &run.samples;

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
    let acquired: u64 = drained.iter().map(|input| input.pool.total_acquires).sum();
    let in_use: usize = drained.iter().map(|input| input.pool.in_use).sum();
    let failed: u64 = drained
        .iter()
        .map(|input| input.pool.acquire_failures)
        .sum();
    let overwritten: u64 = drained
        .iter()
        .map(|input| input.slot.overwritten_drops)
        .sum();
    println!("drained: total_acquires={acquired} in_use={in_use} acquire_failures={failed} overwritten_drops={overwritten}");
    for (channel, input) in drained.iter().enumerate() {
        let lost = samples
            .iter()
            .filter(|s| s.inputs[channel].signal_lost)
            .count();
        println!(
            "channel #{} {:?} lost_ticks={lost} pushed={} consumed={} overwritten={} pool={:?}",
            channel + 1,
            FORMATS[channel],
            input.slot.pushed,
            input.slot.consumed,
            input.slot.overwritten_drops,
            input.pool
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
    check_outage(&run);
    Ok(())
}
