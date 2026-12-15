//! Opt-in live NDI → GPU Program + AFV. Receivers never retain media or source names.
#![cfg(all(feature = "gpu", feature = "bench-ndi"))]
#![forbid(unsafe_code)]

use std::{
    env,
    time::{Duration, Instant},
};

use audio::AudioStats;
use inputs::{InputPools, NdiFinder, NdiInput};
use mixer::{
    BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools, RenderJob,
    HEIGHT, NV12_BYTES, NV12_STRIDE, UYVY_BYTES, UYVY_STRIDE, WIDTH,
};
use skmix_config::{AppConfig, AudioSource};
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ClockTick, ColorMatrix, ColorRange, FramePool, FrameRate,
    InputSender, InputStatus, PixelFormat, TelemetrySnapshot, VideoFormat, VideoFrame, VideoInput,
};

const CH0: ChannelId = ChannelId::ALL[0];
const RATE: FrameRate = FrameRate::Fps60;
const FPS: u32 = RATE.fps_num();

fn discover() -> String {
    let name = env::var("SKMIX_NDI_SOURCE")
        .unwrap_or_else(|_| panic!("set SKMIX_NDI_SOURCE to an exact source name"));
    assert!(!name.trim().is_empty() && !name.contains('\0'));
    let mut finder = NdiFinder::new().expect("NDI runtime required");
    let start = Instant::now();
    loop {
        let names = finder
            .sources(Duration::from_millis(250))
            .expect("NDI discovery");
        let matches = names.iter().filter(|n| **n == name).count();
        assert!(matches < 2, "ambiguous exact NDI source");
        if matches == 1 {
            println!(
                "finder_exact=true discover_ms={}",
                start.elapsed().as_millis()
            );
            return name;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "selected NDI source absent"
        );
    }
}

#[derive(Default)]
struct Track {
    count: u64,
    gaps: u64,
    last: Option<u64>,
}

impl Track {
    fn observe(&mut self, sequence: u64, pts: i64, first: u64) {
        let expected = self.last.map_or(first, |n| n + 1);
        assert!(sequence >= expected, "non-monotonic Program sequence");
        self.gaps += sequence - expected;
        assert_eq!(
            pts,
            i64::try_from(sequence).unwrap() * RATE.pts_increment_90khz()
        );
        self.last = Some(sequence);
        self.count += 1;
    }
}

fn check_video(
    frame: &VideoFrame,
    job: RenderJob,
    pixel: PixelFormat,
    stride: usize,
    bytes: usize,
) {
    let format = frame.format;
    assert_eq!((format.width, format.height), (WIDTH, HEIGHT));
    assert_eq!(format.source_fps, Some(f64::from(FPS)));
    assert_eq!(format.pixel_format, pixel);
    assert_eq!(format.color_matrix, ColorMatrix::Bt709);
    assert_eq!(format.color_range, ColorRange::Limited);
    assert_eq!((frame.strides[0], frame.valid_bytes), (stride, bytes));
    assert_eq!((frame.sequence, frame.pts), (job.sequence, job.pts));
}

#[derive(Default)]
struct Probe {
    first: Option<u64>,
    latest: u64,
    video: Track,
    pcm: Track,
    peak: [f32; 2],
    silent: u64,
    slates: u64,
    inactive: u64,
    missed: u64,
    changes: u64,
    source: Option<VideoFormat>,
    cpu: Vec<u64>,
    gpu: Vec<u64>,
}

impl Probe {
    fn begin(&mut self, base: &TelemetrySnapshot, ticks: u32) {
        let InputStatus::Active { format } = &base.inputs[0].0 else {
            panic!("NDI video inactive after warmup");
        };
        assert!(format.width > 0 && format.height > 0);
        assert!(format
            .source_fps
            .is_some_and(|fps| fps.is_finite() && fps > 0.0));
        assert!(!base.mixer.slates[0]);
        self.first = Some(self.latest + 1);
        self.source = Some(*format);
        self.cpu.reserve_exact(ticks as usize);
        self.gpu.reserve_exact(ticks as usize);
        println!("input={format:?} program=1920x1080p60 nv12=true uyvy=true afv=CH0");
    }
}

impl MixerSink for Probe {
    fn video(&mut self, frame: ProgramFrame) {
        let job = frame.job;
        let Some(first) = self.first.filter(|&n| job.sequence >= n) else {
            return;
        };
        assert_eq!(job.program, CH0);
        assert_eq!(job.fps, RATE);
        self.video.observe(job.sequence, job.pts.0, first);
        check_video(&frame.nv12, job, PixelFormat::Nv12, NV12_STRIDE, NV12_BYTES);
        assert_eq!(frame.nv12.strides[1], NV12_STRIDE);
        assert_eq!(frame.nv12.plane_offsets[1], NV12_STRIDE * HEIGHT as usize);
        check_video(
            frame.uyvy.as_ref().unwrap(),
            job,
            PixelFormat::Uyvy422,
            UYVY_STRIDE,
            UYVY_BYTES,
        );
        if let Some(ns) = frame.gpu_ns {
            self.gpu.push(ns);
        }
    }

    fn audio(&mut self, frame: AudioFrame) {
        let Some(first) = self.first.filter(|&n| frame.sequence >= n) else {
            return;
        };
        self.pcm.observe(frame.sequence, frame.pts.0, first);
        assert_eq!(frame.format, AudioFormat::STEREO_48K);
        assert_eq!(frame.num_samples_per_channel, 800);
        let mut silent = true;
        for pair in frame.buffer.as_slice()[..800 * 8].chunks_exact(8) {
            for (peak, sample) in self.peak.iter_mut().zip(pair.chunks_exact(4)) {
                let value = f32::from_le_bytes(sample.try_into().unwrap());
                assert!(value.is_finite());
                *peak = peak.max(value.abs());
                silent &= value == 0.0;
            }
        }
        self.silent += u64::from(silent);
    }

    fn tick(&mut self, tick: ClockTick, job: Option<RenderJob>, snapshot: &TelemetrySnapshot) {
        self.latest = tick.frame_index;
        if self.first.is_none() {
            return;
        }
        assert_eq!(snapshot.program, CH0);
        assert!(snapshot.inputs[1..]
            .iter()
            .all(|(s, _)| matches!(s, InputStatus::Idle)));
        assert_eq!(&snapshot.mixer.slates[1..], &[true; 3]);
        if let Some(job) = job {
            assert_eq!(job.program, CH0);
            assert_eq!(job.slates, snapshot.mixer.slates);
        }
        if let InputStatus::Active { format } = &snapshot.inputs[0].0 {
            self.changes += u64::from(Some(*format) != self.source);
        } else {
            self.inactive += 1;
        }
        self.slates += u64::from(snapshot.mixer.slates[0]);
        self.missed += tick.missed_ticks;
        self.cpu.push(snapshot.mixer.cpu_ns);
    }
}

fn percentiles(values: &mut [u64]) -> Option<[u64; 4]> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some([50, 95, 99, 100].map(|p| values[(p * values.len()).div_ceil(100) - 1]))
}

struct Baseline {
    snapshot: TelemetrySnapshot,
    audio: AudioStats,
    sdk: [u64; 2],
}

fn sdk_drops(input: &NdiInput) -> [u64; 2] {
    [input.dropped_frames(), input.dropped_audio_frames()]
}

impl Baseline {
    fn report(&self, end: &Self, probe: &mut Probe, ticks: u32, elapsed: Duration) {
        let a = self.snapshot.inputs[0].1;
        let b = end.snapshot.inputs[0].1;
        let old = self.snapshot.mixer;
        let new = end.snapshot.mixer;
        let lane = end.audio.inputs[0];
        let warm = self.audio.inputs[0];
        let drops = new.program_drops - old.program_drops;
        let audio_drops = end.audio.output_drops - self.audio.output_drops;
        let elapsed_s = elapsed.as_secs_f64();
        let pushed = b.video.pushed - a.video.pushed;
        let uploads = new.uploads[0] - old.uploads[0];
        println!("ticks={ticks} elapsed_s={elapsed_s:.6} actual_fps={:.4} missed={} inactive={} slate_ticks={} format_mismatch_ticks={}",
            f64::from(ticks) / elapsed_s, probe.missed, probe.inactive, probe.slates, probe.changes);
        println!("input_pushed={pushed} input_fps={:.4} consumed={} uploads={uploads} repeats={} sequence_gaps={} overwrites={} contention={} reconnects={} input_pcm_queue_drops={} sdk_video_drops={} sdk_audio_drops={}",
            f64::from(u32::try_from(pushed).unwrap()) / elapsed_s,
            b.video.consumed - a.video.consumed, new.repeats[0] - old.repeats[0],
            new.input_gaps[0] - old.input_gaps[0], b.video.overwritten_drops - a.video.overwritten_drops,
            new.slot_contention[0] - old.slot_contention[0], b.reconnects - a.reconnects,
            b.audio_drops - a.audio_drops, end.sdk[0].saturating_sub(self.sdk[0]), end.sdk[1].saturating_sub(self.sdk[1]));
        println!("program_video={} video_gaps={} program_drops={drops} pcm_blocks={} pcm_gaps={} pcm_drops={audio_drops} samples_per_channel={} peak_lr={:?} peak_dbfs_lr={:?} nonzero_blocks={} silent_blocks={}",
            probe.video.count, probe.video.gaps, probe.pcm.count, probe.pcm.gaps, probe.pcm.count * 800,
            probe.peak, probe.peak.map(|v|20.0*v.log10()), probe.pcm.count - probe.silent, probe.silent);
        println!("audio_underrun={} audio_overrun={} buffered_ms={:.3} ratio={:.8} consumed_samples={} selected={:?}",
            lane.underruns - warm.underruns, lane.overruns - warm.overruns, lane.buffered_ms, lane.ratio,
            lane.consumed - warm.consumed, end.audio.selected);
        println!(
            "p50_p95_p99_max_cpu_ns={:?} gpu_samples={} p50_p95_p99_max_gpu_ns={:?}",
            percentiles(&mut probe.cpu),
            probe.gpu.len(),
            percentiles(&mut probe.gpu)
        );
        assert!(uploads > 0);
        assert_eq!(
            probe.slates + probe.inactive + probe.changes + probe.missed,
            0
        );
        assert_eq!(probe.video.count, u64::from(ticks));
        assert_eq!(probe.pcm.count, u64::from(ticks));
        assert_eq!(probe.video.gaps + probe.pcm.gaps + drops + audio_drops, 0);
        assert_eq!(end.audio.selected, Some(0));
        assert!(
            probe.peak.iter().all(|&v| v > 0.0),
            "both Program channels must carry audio"
        );
    }
}

#[test]
#[ignore = "real hardware GPU and exact SKMIX_NDI_SOURCE required"]
fn ndi_program() {
    let seconds = env::var("SKMIX_NDI_SECONDS").map_or(300_u32, |v| v.parse().unwrap());
    assert!((1..=300).contains(&seconds));
    let ticks = seconds * FPS;
    let selected = discover();
    let mut config = AppConfig::sports(RATE);
    config.audio.source = AudioSource::AudioFollowVideo;
    let program = ProgramPools::new(4);
    let pcm = FramePool::new("program-pcm", 12, 800 * 8);
    let native = InputPools {
        video: FramePool::new("ndi-live", 4, 3840 * 2160 * 4),
        audio: FramePool::new("ndi-live-pcm", 32, 65_536),
    };
    let mut input = NdiInput::new(CH0, native.clone(), selected, false, 0);
    let (tx, rx) = InputSender::new(24);
    let idle = || InputSender::new(1).1;
    let engine =
        MixerEngine::new(&config.project, BackendChoice::Gpu, program.clone(), true).unwrap();
    let mut session = MixerSession::new(
        engine,
        [rx, idle(), idle(), idle()],
        pcm.clone(),
        &config.audio,
    )
    .unwrap();
    let telemetry = session.telemetry();
    let mut probe = Probe::default();
    assert!(input.start(tx).is_ok(), "NDI start failed");
    // Prime the real clock, GPU ring and audio FIFO. Allow discovery-to-video
    // delay without counting startup silence or delayed warmup readbacks.
    let ready = Instant::now();
    loop {
        session.step([], &mut probe).unwrap();
        let snapshot = telemetry.snapshot();
        if !snapshot.mixer.slates[0] && input.audio_channels() >= 2 {
            break;
        }
        assert!(
            !matches!(snapshot.inputs[0].0, InputStatus::Error(_)),
            "NDI input failed"
        );
        assert!(
            ready.elapsed() < Duration::from_secs(15),
            "no live stereo NDI signal"
        );
    }
    for _ in 0..FPS * 2 {
        session.step([], &mut probe).unwrap();
    }
    let base = Baseline {
        snapshot: telemetry.snapshot(),
        audio: session.audio_stats(),
        sdk: sdk_drops(&input),
    };
    probe.begin(&base.snapshot, ticks);
    let start = Instant::now();
    for _ in 0..ticks {
        session.step([], &mut probe).unwrap();
    }
    let elapsed = start.elapsed();
    let stop = Instant::now();
    input.stop().unwrap();
    let stop_us = stop.elapsed().as_micros();
    let audio = session.finish(&mut probe).unwrap();
    let end = Baseline {
        snapshot: telemetry.snapshot(),
        audio,
        sdk: sdk_drops(&input),
    };
    println!(
        "ndi_audio_channels={} ndi_stop_us={stop_us}",
        input.audio_channels()
    );
    drop(input);
    let pools = [native.video, native.audio, program.nv12, program.uyvy, pcm].map(|p| p.stats());
    let used = pools.map(|s| s.in_use);
    let failures = pools.map(|s| s.acquire_failures);
    println!("pools=[input_video,input_audio,nv12,uyvy,pcm] after_stop_in_use={used:?} acquire_failures={failures:?} peak_in_use={:?}",pools.map(|s|s.peak_in_use));
    base.report(&end, &mut probe, ticks, elapsed);
    assert_eq!(used, [0; 5]);
    assert_eq!(failures, [0; 5]);
}
