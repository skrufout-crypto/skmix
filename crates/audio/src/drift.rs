//! Inject two crystal offsets while declaring the same nominal 48 kHz.
//! Estimate residual A/V drift from the actual output waveform (quadrature
//! pilot), independently of both the reported PTS and the controller state.
use crate::{AudioEngine, TARGET_MS};
use skmix_core::{
    AudioFormat, AudioFrame, ClockTick, FramePool, FrameRate, HighPrecisionSleep, InputSender,
    MasterClock, Pts90k, SleepStrategy, VirtualClock,
};
use std::{
    f64::consts::TAU,
    fs::File,
    io::{self, BufWriter, Write},
    time::{Duration, Instant},
};

const PILOT: f64 = 20.0;
const FPS: FrameRate = FrameRate::Fps50;
// 36 ms reserve, 64 samples sinc lookahead and one sample to permit a
// short first packet. Sample zero in the FIFO corresponds to video PTS zero.
const PREROLL: usize = 1728 + 64 + 1;

struct Probe {
    hz: u32,
    signal: Vec<[f32; 2]>,
    position: usize,
    source: InputSender,
    packets: FramePool,
    engine: AudioEngine,
    peak_buf: f64,
    peak_av: f64,
}

impl Probe {
    fn new(hz: u32) -> Self {
        let pool = FramePool::new("probe", 2, 8 * FPS.samples_per_frame_48k());
        let (source, rx) = InputSender::new(4);
        let engine = AudioEngine::start(
            FPS,
            [
                rx.audio,
                crossbeam_channel::never(),
                crossbeam_channel::never(),
                crossbeam_channel::never(),
            ],
            pool,
        )
        .unwrap();
        let signal: Vec<_> = (0..hz)
            .map(|k| {
                let phase = TAU * PILOT * f64::from(k) / f64::from(hz);
                #[allow(clippy::cast_possible_truncation)]
                [phase.cos() as f32, phase.sin() as f32]
            })
            .collect();
        Self {
            hz,
            signal,
            position: 0,
            source,
            packets: FramePool::new("source", 2, (PREROLL + 961) * 8),
            engine,
            peak_buf: 0.0,
            peak_av: 0.0,
        }
    }

    fn tick(&mut self, tick: ClockTick, mode: &str, csv: &mut impl Write) {
        let n = u32::try_from(tick.frame_index).unwrap();
        let fps = FPS.fps_num();
        let endpoint =
            |i: u32| usize::try_from(u64::from(i) * u64::from(self.hz) / u64::from(fps)).unwrap();
        let need = endpoint(n + 1) - endpoint(n) + if n == 0 { PREROLL } else { 0 };
        let mut packet = self.packets.try_acquire().unwrap();
        for dst in packet.as_mut_slice()[..need * 8].chunks_exact_mut(8) {
            let [l, r] = self.signal[self.position];
            dst[..4].copy_from_slice(&l.to_le_bytes());
            dst[4..].copy_from_slice(&r.to_le_bytes());
            self.position = (self.position + 1) % self.signal.len();
        }
        let input = AudioFrame::new(
            packet.into_shared(),
            AudioFormat::STEREO_48K,
            need,
            Pts90k(0),
            tick.target_instant,
            tick.frame_index,
        )
        .unwrap();
        self.source.try_push_audio(input).unwrap();
        self.engine.tick(tick, [true, false, false, false]).unwrap();
        let frame = self
            .engine
            .output()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(frame.pts, tick.pts);
        assert_eq!(frame.num_samples_per_channel, FPS.samples_per_frame_48k());
        let last = (frame.num_samples_per_channel - 1) * 8;
        let pair = &frame.buffer.as_slice()[last..last + 8];
        let read = |s: &[u8]| f64::from(f32::from_le_bytes(s.try_into().unwrap()));
        let (x, y) = (read(&pair[..4]), read(&pair[4..]));
        assert!((x.hypot(y) - 1.0).abs() < 0.001, "pilot lost at tick {n}");
        let observed = y.atan2(x);
        let sample = ((n + 1) * (48_000 / fps) - 1) % 48_000;
        let phase = observed - TAU * PILOT * f64::from(sample) / 48_000.0;
        // Check the pilot every tick. A single whole-cycle slip is far
        // outside the bounded resampler correction possible in one block.
        let av_ms = phase.sin().atan2(phase.cos()) * 1_000.0 / (TAU * PILOT);
        let stats = self.engine.stats().inputs[0];
        self.peak_av = self.peak_av.max(av_ms.abs());
        self.peak_buf = self.peak_buf.max((stats.buffered_ms - TARGET_MS).abs());
        assert!(
            stats.ready && stats.underruns == 0 && stats.overruns == 0,
            "{n} {stats:?}"
        );
        assert!((0.998..=1.002).contains(&stats.ratio));
        assert!(
            self.peak_av <= 2.0 && self.peak_buf <= 5.0,
            "{n} {stats:?} {av_ms}"
        );
        if (n + 1) % fps == 0 {
            writeln!(
                csv,
                "{mode},{},{:.6},{},{:.6},{:.10},{av_ms:.6},{:.6},{:.6},{},{}",
                self.hz,
                (f64::from(self.hz) / 48_000.0 - 1.0) * 1.0e6,
                (n + 1) / fps,
                stats.buffered_ms,
                stats.ratio,
                self.peak_buf,
                self.peak_av,
                stats.underruns,
                stats.overruns
            )
            .unwrap();
        }
    }
}

fn exercise(mode: &str, seconds: u32, strategy: impl SleepStrategy, mut csv: impl Write) {
    let mut probes = [Probe::new(48_004), Probe::new(47_996)];
    writeln!(csv, "mode,actual_hz,ppm,second,buffer_ms,ratio,av_offset_ms,max_abs_buffer_error_ms,max_abs_av_ms,underruns,overruns").unwrap();
    let started = Instant::now();
    let mut clock = MasterClock::with_strategy(FPS, strategy);
    for _ in 0..seconds * FPS.fps_num() {
        let tick = clock.tick();
        assert_eq!(tick.missed_ticks, 0);
        for probe in &mut probes {
            probe.tick(tick, mode, &mut csv);
        }
    }
    let end = clock.tick();
    assert_eq!(end.frame_index, u64::from(seconds * FPS.fps_num()));
    csv.flush().unwrap();
    println!(
        "{mode}, {seconds} s, wall = {:?}, end tick = {}, max lateness = {} us",
        started.elapsed(),
        end.frame_index,
        clock.stats().max_lateness_us
    );
    for mut probe in probes {
        probe.engine.stop().unwrap();
        assert_eq!(probe.engine.stats().output_drops, 0);
        assert_eq!(probe.packets.stats().in_use, 0);
        let stats = probe.engine.stats().inputs[0];
        println!(
            "{} Hz, peak FIFO error = {:.6} ms, peak |AV| = {:.6} ms, {stats:?}",
            probe.hz, probe.peak_buf, probe.peak_av
        );
        if seconds > 30 {
            assert!((stats.ratio - 48_000.0 / f64::from(probe.hz)).abs() < 5e-6);
        }
    }
}

fn output() -> Box<dyn Write> {
    std::env::var_os("SKMIX_AUDIO_CSV").map_or_else(
        || Box::new(io::sink()) as Box<dyn Write>,
        |path| Box::new(BufWriter::new(File::create(path).unwrap())),
    )
}

#[test]
fn pll_short() {
    exercise("short", 2, VirtualClock::new(), io::sink());
}

#[test]
#[ignore = "30 minutes of virtual signal, run in release on CI"]
fn pll_30min_virtual() {
    exercise("virtual", 1_800, VirtualClock::new(), output());
}

#[test]
#[ignore = "5 minutes of real-time clock pacing"]
fn pll_5min_realtime() {
    exercise("realtime", 300, HighPrecisionSleep::default(), output());
}
