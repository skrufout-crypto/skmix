//! Opt-in end-to-end harness driven by `scripts/outputs_lab.py`.
//! Only synthetic inputs and loopback network addresses are used.
#![cfg(feature = "bench-live")]
#![forbid(unsafe_code)]

#[path = "broadcast/feed.rs"]
mod feed;
#[path = "broadcast/report.rs"]
mod report;
use outputs::live::Broadcast;
use serde_json::json;
use skmix_config::{
    AppConfig, LatencyPreset, RecordingContainer, RecordingMode, SrtMode, VideoBackend,
    VideoEncodeProfile,
};
use skmix_core::{FrameRate, OutputId, TelemetrySnapshot};
use std::{env, fs, io::Write, path::PathBuf, thread, time::Instant};

const FPS: FrameRate = FrameRate::Fps60;
const SECOND: u64 = 60;
const REC: OutputId = OutputId::Recorder;

struct Case {
    dir: PathBuf,
    seconds: u64,
    mode: String,
    preset: String,
}
impl Case {
    fn read() -> Self {
        let dir =
            PathBuf::from(env::var_os("SKMIX_LAB_DIR").expect("use an empty local output folder"));
        let seconds = env::var("SKMIX_LAB_SECONDS").unwrap().parse().unwrap();
        assert!((1..=86400).contains(&seconds));
        let mode = env::var("SKMIX_LAB_MODE").unwrap();
        let preset = env::var("SKMIX_LAB_PRESET").unwrap();
        Self {
            dir,
            seconds,
            mode,
            preset,
        }
    }
    fn mixed(&self) -> bool {
        matches!(
            self.mode.as_str(),
            "full" | "chaos" | "cycling" | "cycle_shared" | "smoke"
        )
    }
    fn cycle(&self) -> bool {
        matches!(self.mode.as_str(), "cycling" | "cycle_shared")
    }
    fn config(&self) -> AppConfig {
        let mut cfg = AppConfig::sports(FPS);
        let mode = self.mode.as_str();
        let mut stream = cfg.encode.stream.clone();
        let slow = matches!(self.preset.as_str(), "medium" | "slow" | "p7");
        cfg.encode.latency_preset = if slow {
            LatencyPreset::MaxQuality
        } else {
            LatencyPreset::Balanced
        };
        profile(&mut stream, &self.preset, 8000, slow);
        let mut archive = stream.clone();
        profile(&mut archive, "p5", 25000, false);
        cfg.encode.stream = stream;
        cfg.encode.recording_mode =
            if matches!(mode, "full" | "chaos" | "smoke" | "cycling" | "independent") {
                RecordingMode::Independent(archive)
            } else {
                RecordingMode::SameAsStream
            };
        let outputs = &mut cfg.outputs;
        let base: u16 = env::var("SKMIX_LAB_PORT").unwrap().parse().unwrap();
        for (i, dest) in outputs.rtmp.iter_mut().enumerate() {
            dest.url = format!("rtmp://127.0.0.1:{}/live", base + u16::try_from(i).unwrap());
            if i == 0 && mode == "tls" {
                dest.url = format!("rtmps://127.0.0.1:{}/live", base + 3);
            }
            dest.stream_key = env::var(format!("SKMIX_LAB_KEY{i}")).unwrap().into();
            dest.enabled = !matches!(mode, "mkv" | "mp4" | "listener" | "clip");
            dest.rw_timeout_ms = if mode == "stuck" { 30000 } else { 2000 };
        }
        let s = &mut outputs.srt;
        s.address = "127.0.0.1".into();
        s.port = base + 2;
        s.latency_ms = 120;
        s.mode = if mode == "listener" {
            SrtMode::Listener
        } else {
            SrtMode::Caller
        };
        s.passphrase = Some(env::var("SKMIX_LAB_PASSPHRASE").unwrap().into());
        s.enabled = !matches!(mode, "mkv" | "mp4" | "stuck" | "clip");
        outputs.ndi.enabled = matches!(mode, "full" | "chaos" | "smoke");
        outputs.ndi.sender_name = env::var("SKMIX_LAB_SENDER").unwrap();
        outputs.recording.enabled = !self.cycle() && mode != "listener";
        outputs.recording.output_dir.clone_from(&self.dir);
        outputs.recording.filename_template = "Program_%Y%m%d_%H%M%S".to_string();
        outputs.recording.container = if mode == "mp4" {
            RecordingContainer::FragmentedMp4
        } else {
            RecordingContainer::Mkv
        };
        cfg
    }
}
fn profile(p: &mut VideoEncodeProfile, preset: &str, rate: u32, slow: bool) {
    p.backend = match preset {
        "qsv" => VideoBackend::Qsv,
        "p4" | "p5" | "p7" => VideoBackend::Nvenc,
        _ => VideoBackend::X264,
    };
    if preset == "qsv" { "fast" } else { preset }.clone_into(&mut p.preset);
    p.bitrate_kbps = rate;
    p.max_bitrate_kbps = Some(rate);
    p.vbv_buffer_kbps = Some(2 * rate);
    p.bframes = if slow { 3 } else { 2 };
    p.lookahead_frames = if slow { 24 } else { 12 };
    p.aq_mode = if slow { 3 } else { 1 };
    p.multipass = slow && p.backend == VideoBackend::Nvenc;
}

fn control(live: &mut Broadcast, case: &Case, s: u64) {
    if case.cycle() && [3, 10, 17, 7, 14, 21].contains(&s) {
        let t = Instant::now();
        if s % 7 == 3 {
            live.start(REC).unwrap();
        } else {
            live.stop_output(REC).unwrap();
        }
        println!(
            "record_event={s} elapsed_us={} data={}",
            t.elapsed().as_micros(),
            report::output(live, REC)
        );
    }
}

#[test]
#[ignore = "requires local receivers, an explicitly selected lab and a hardware GPU"]
fn broadcast() {
    tracing_subscriber::fmt()
        .with_env_filter("info,encode=debug,outputs=debug,inputs=debug")
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init()
        .unwrap();
    let case = Case::read();
    let cfg = case.config();
    let (mut live, sink) = Broadcast::new(&cfg).unwrap();
    let pools = feed::Pools::new();
    let seconds = case.seconds;
    let mut snap = TelemetrySnapshot::new(skmix_core::ChannelId::ALL[0], FPS);
    let mut file = fs::File::create_new(case.dir.join("ticks.jsonl")).unwrap();
    live.start_enabled().unwrap();
    fs::write(case.dir.join("opened"), b"1").unwrap();
    let (tx, rx) = crossbeam_channel::bounded(80);
    let work = pools.clone();
    let dir = case.dir.clone();
    let mixed = case.mixed();
    let clip = case.mode == "clip";
    let handle = thread::Builder::new()
        .name("program-6".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let mut feed = feed::Feed::new(sink, tx, seconds, dir, work);
            if mixed {
                feed.mixed(&cfg);
            } else {
                feed.reference(clip);
            }
            feed.report()
        })
        .unwrap();
    let mut prev = 0;
    for msg in rx {
        live.service(&mut snap).unwrap();
        if msg.frame % SECOND != 0 {
            continue;
        }
        let s = msg.frame / SECOND;
        assert_eq!(prev + 1, s);
        prev = s;
        control(&mut live, &case, s);
        let data = report::sample(&live, &msg, &pools);
        writeln!(file, "{data}").unwrap();
        if s % 60 == 0 || s == 1 {
            println!("second={s} {data}");
        }
    }
    let counts = handle.join().unwrap();
    let t = Instant::now();
    let stop = live.stop();
    let stop_us = t.elapsed().as_micros();
    let last = report::summary(&live);
    let usage = pools.stats();
    let cleanup = Instant::now();
    drop(live);
    let end = json!({"seconds":seconds,"source":counts,"stop_us":stop_us,"cleanup_us":cleanup.elapsed().as_micros(),"pools":usage,"outputs":last,"clean_stop":stop.is_ok()});
    println!("result={end}");
    fs::write(case.dir.join("result.json"), end.to_string()).unwrap();
    stop.unwrap();
    assert!(stop_us <= 500_000, "stop took {stop_us} us");
    report::check(&case, &end);
    assert_eq!(prev, seconds);
    assert_eq!(pools.stats().0, 0);
    assert_eq!(pools.stats().1, 0);
    assert_eq!(counts["video"], seconds * SECOND);
    assert_eq!(counts["audio"], seconds * SECOND);
    assert_eq!(
        counts["uyvy"],
        if matches!(case.mode.as_str(), "full" | "chaos" | "smoke") {
            seconds * SECOND
        } else {
            0
        }
    );
}

#[test]
#[ignore = "loopback receiving side for the opt-in lab only"]
fn ndi_receive() {
    feed::receive(&Case::read());
}
