//! Real devices are opt-in. Set `SKMIX_CAPTURE_DEVICE` to a name or stable ID.
#![cfg(feature = "capture")]
#![forbid(unsafe_code)]

#[path = "common/ffmpeg_monitor.rs"]
mod monitor;

use std::{
    env, thread,
    time::{Duration, Instant, SystemTime},
};

use inputs::{
    capture::{enumerate, CaptureFormat},
    CaptureConfig, CaptureInput, InputPools,
};
use skmix_config::CapturePixelPref;
use skmix_core::{
    AudioFormat, ChannelId, FramePool, InputReceiver, InputSender, InputStatus, PixelFormat,
    VideoInput,
};

#[cfg(windows)]
fn command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut child = std::process::Command::new(program);
    child.creation_flags(0x0800_0000);
    child
}

fn pools(width: u32, height: u32) -> InputPools {
    let row = (width as usize * 2).next_multiple_of(256);
    InputPools {
        video: FramePool::new("camera", 6, row * height as usize),
        audio: FramePool::new("capture audio", 24, 65536),
    }
}

fn settings(name: String) -> CaptureConfig {
    CaptureConfig {
        device_name_or_id: name,
        audio_device_name: None,
        width: 1920,
        height: 1080,
        fps: 60,
        preferred_format: CapturePixelPref::AutoUncompressedFirst,
        audio_channel_pair: 0,
    }
}

fn number(key: &str, default: u32) -> u32 {
    env::var(key).map_or(default, |v| v.parse().unwrap())
}

fn config() -> CaptureConfig {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(if env::var_os("SKMIX_CAPTURE_DEBUG").is_some() {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .try_init();
    let mut cfg =
        settings(env::var("SKMIX_CAPTURE_DEVICE").expect("select a device by name or ID"));
    cfg.width = number("SKMIX_CAPTURE_WIDTH", cfg.width);
    cfg.height = number("SKMIX_CAPTURE_HEIGHT", cfg.height);
    cfg.fps = number("SKMIX_CAPTURE_FPS", cfg.fps);
    cfg.audio_device_name = env::var("SKMIX_CAPTURE_AUDIO").ok();
    cfg.audio_channel_pair = u8::try_from(number("SKMIX_CAPTURE_PAIR", 0)).unwrap();
    cfg.preferred_format = match env::var("SKMIX_CAPTURE_FORMAT").as_deref() {
        Ok("NV12") => CapturePixelPref::Nv12,
        Ok("YUY2" | "YUYV") => CapturePixelPref::Yuy2,
        Ok("MJPEG" | "MJPG") => CapturePixelPref::Mjpeg,
        Err(_) | Ok("AUTO") => CapturePixelPref::AutoUncompressedFirst,
        _ => panic!("select NV12, YUY2, MJPEG or AUTO"),
    };
    cfg
}

fn camera(pools: &InputPools, cfg: &CaptureConfig) -> CaptureInput {
    CaptureInput::new(ChannelId::ALL[0], pools.clone(), cfg.clone())
        .with_audio(number("SKMIX_CAPTURE_DISABLE_AUDIO", 0) == 0)
}

fn stop(input: &mut CaptureInput, rx: InputReceiver, pools: &InputPools) -> Duration {
    let started = Instant::now();
    input.stop().unwrap();
    let elapsed = started.elapsed();
    assert_eq!(rx.status(), InputStatus::Idle);
    drop(rx);
    let video = pools.video.stats();
    let audio = pools.audio.stats();
    println!(
        "transport={:?} stop_us={} video={video:?} audio={audio:?}",
        input.selected_format(),
        elapsed.as_micros()
    );
    assert_eq!((video.in_use, audio.in_use), (0, 0));
    assert_eq!((video.acquire_failures, audio.acquire_failures), (0, 0));
    assert!(elapsed <= Duration::from_millis(200));
    elapsed
}

#[test]
fn unavailable_device_stops_during_backoff() {
    let pools = pools(16, 16);
    let mut input = CaptureInput::new(
        ChannelId::ALL[0],
        pools.clone(),
        settings("/dev/video4294967000".into()),
    )
    .with_audio(false);
    let (tx, rx) = InputSender::new(1);
    input.start(tx).unwrap();
    let start = Instant::now();
    while !matches!(rx.status(), InputStatus::Reconnecting { .. }) {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "{:?}",
            rx.status()
        );
        thread::sleep(Duration::from_millis(4));
    }
    stop(&mut input, rx, &pools);
}

#[test]
#[ignore = "enumerate native video devices on this host"]
fn list_devices() {
    let devices = enumerate().unwrap();
    println!("capture devices={}", devices.len());
    for (index, device) in devices.iter().enumerate() {
        println!(
            "[{index}] name={} id={} associated_audio={:?}",
            device.name, device.id, device.audio_device_name
        );
    }
}

#[derive(Default)]
struct Counts {
    video: u64,
    audio: u64,
    samples: u64,
    last_video: Option<i64>,
    last_audio: Option<i64>,
    max_skew: i64,
    peak: f32,
}

impl Counts {
    fn poll(&mut self, rx: &InputReceiver, cfg: &CaptureConfig) {
        if let InputStatus::Error(error) = rx.status() {
            panic!("capture: {error}");
        }
        if let Some(frame) = rx.video.take() {
            if self.video == 0 {
                println!("first video={:?} stride={}", frame.format, frame.strides[0]);
            }
            assert_eq!(
                (frame.format.width, frame.format.height),
                (cfg.width, cfg.height)
            );
            assert!(matches!(
                frame.format.pixel_format,
                PixelFormat::Nv12 | PixelFormat::Yuyv422
            ));
            assert_eq!(frame.strides[0] % 256, 0);
            assert_eq!(frame.buffer.as_slice().as_ptr() as usize % 256, 0);
            assert!(self.last_video.is_none_or(|pts| frame.pts.0 > pts));
            self.last_video = Some(frame.pts.0);
            self.video += 1;
        }
        for frame in rx.audio.try_iter() {
            assert_eq!(frame.format, AudioFormat::STEREO_48K);
            assert!(self.last_audio.is_none_or(|t| frame.pts.0 > t));
            self.last_audio = Some(frame.pts.0);
            self.audio += 1;
            self.samples += frame.num_samples_per_channel as u64;
            for sample in
                frame.buffer.as_slice()[..frame.num_samples_per_channel * 8].chunks_exact(4)
            {
                let v = f32::from_le_bytes(sample.try_into().unwrap());
                assert!(v.is_finite());
                self.peak = self.peak.max(v.abs());
            }
        }
        if let (Some(v), Some(a)) = (self.last_video, self.last_audio) {
            self.max_skew = self.max_skew.max((v - a).abs());
        }
        thread::sleep(Duration::from_micros(450));
    }

    fn ready(&mut self, input: &CaptureInput, rx: &InputReceiver, cfg: &CaptureConfig) {
        let start = Instant::now();
        let audio = number("SKMIX_CAPTURE_REQUIRE_AUDIO", 0) != 0;
        while self.video < 5 || (audio && self.audio == 0) {
            self.poll(rx, cfg);
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "status={:?}, frames={}, audio={}",
                rx.status(),
                self.video,
                self.audio
            );
        }
        if number("SKMIX_CAPTURE_REQUIRE_RAW", 0) != 0 {
            assert!(matches!(
                input.selected_format(),
                Some(CaptureFormat::Nv12 | CaptureFormat::Yuy2)
            ));
        }
        println!(
            "ready_ms={} native={:?} video={} audio={}",
            start.elapsed().as_millis(),
            input.selected_format(),
            self.video,
            self.audio
        );
    }
}

#[test]
#[ignore = "real or virtual camera, five complete connection cycles"]
fn capture_five_restarts() {
    let cfg = config();
    let pools = pools(cfg.width, cfg.height);
    let mut input = camera(&pools, &cfg);
    let mut monitor = monitor::Monitor::new();
    println!("before={:?}", monitor.sample());
    let mut worst = Duration::ZERO;
    let mut handles = Vec::new();
    let mut rss = Vec::new();
    for cycle in 1..=5 {
        let (tx, rx) = InputSender::new(16);
        input.start(tx).unwrap();
        Counts::default().ready(&input, &rx, &cfg);
        worst = worst.max(stop(&mut input, rx, &pools));
        thread::sleep(Duration::from_millis(300));
        let sample = monitor.sample();
        handles.push(sample.handles);
        rss.push(sample.rss_bytes);
        println!("cycle={cycle} after_stop={sample:?}");
    }
    println!(
        "max_stop_us={} handles={handles:?} rss={rss:?}",
        worst.as_micros()
    );
    drop(input);
    println!("after_adapter_drop={:?}", monitor.sample());
}

#[test]
#[ignore = "stop a selected device waiting for its first frame, before the watchdog"]
fn capture_stalled_stop() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .try_init();
    let cfg = config();
    let pools = pools(cfg.width, cfg.height);
    let mut input = camera(&pools, &cfg);
    let (tx, rx) = InputSender::new(16);
    let start = Instant::now();
    input.start(tx).unwrap();
    while input.selected_format().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "status={:?}",
            rx.status()
        );
        thread::sleep(Duration::from_millis(2));
    }
    let selected = start.elapsed();
    thread::sleep(Duration::from_millis(100));
    println!(
        "selected_ms={} waiting_status={:?}",
        selected.as_millis(),
        rx.status()
    );
    assert!(matches!(rx.status(), InputStatus::Connecting));
    assert!(rx.video.take().is_none(), "requires a silent camera");
    stop(&mut input, rx, &pools);
}

#[test]
#[ignore = "real or virtual camera endurance"]
fn capture_live() {
    let cfg = config();
    let pools = pools(cfg.width, cfg.height);
    let mut input = camera(&pools, &cfg);
    let (tx, rx) = InputSender::new(32);
    let mut monitor = monitor::Monitor::new();
    println!("before={:?}", monitor.sample());
    input.start(tx).unwrap();
    let mut counts = Counts::default();
    counts.ready(&input, &rx, &cfg);
    let start = Instant::now();
    let seconds = u64::from(number("SKMIX_CAPTURE_SECONDS", 600));
    assert!(seconds > 0);
    let baseline = monitor.sample();
    let initial_frames = counts.video;
    println!("active_baseline={baseline:?}");
    let mut growth = 0;
    let period = if seconds < 60 { 5 } else { 60 };
    for end in (period..seconds)
        .step_by(usize::try_from(period).unwrap())
        .chain([seconds])
    {
        while start.elapsed() < Duration::from_secs(end) {
            counts.poll(&rx, &cfg);
            assert!(
                matches!(rx.status(), InputStatus::Active { .. }),
                "unexpected loss"
            );
        }
        let elapsed = start.elapsed().as_secs_f64();
        let resources = monitor.sample();
        growth = resources.rss_bytes - baseline.rss_bytes;
        let fresh = counts.video - initial_frames;
        let fps = f64::from(u32::try_from(fresh).unwrap()) / elapsed;
        println!("seconds={end} elapsed={elapsed:.3} fresh_frames={fresh} fps={fps:.3} video={} audio={} samples={} peak={} max_skew_ticks={} slot={} audio_drops={} rss_growth={growth} {resources:?}",
            counts.video, counts.audio, counts.samples, counts.peak, counts.max_skew, rx.video.stats().overwritten_drops, rx.audio_drops());
    }
    let drops = rx.video.stats().overwritten_drops + rx.audio_drops();
    stop(&mut input, rx, &pools);
    println!("after_stop={:?}", monitor.sample());
    drop(input);
    println!("after_adapter_drop={:?}", monitor.sample());
    assert_eq!(drops, 0);
    assert!(growth <= 10 * 1024 * 1024);
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

#[test]
#[ignore = "remove and reconnect the selected camera three times after READY"]
fn capture_hotplug() {
    let cfg = config();
    let pools = pools(cfg.width, cfg.height);
    let mut input = camera(&pools, &cfg);
    let (tx, rx) = InputSender::new(16);
    input.start(tx).unwrap();
    let mut counts = Counts::default();
    counts.ready(&input, &rx, &cfg);
    for cycle in 1..=3 {
        println!("READY cycle={cycle} ms={}", epoch_ms());
        let started = Instant::now();
        let mut previous = None;
        loop {
            counts.poll(&rx, &cfg);
            assert!(started.elapsed() < Duration::from_secs(240));
            match rx.status() {
                InputStatus::SignalLost if previous.is_none() => {
                    println!("SignalLost cycle={cycle} ms={}", epoch_ms());
                    previous = Some((counts.video, counts.audio));
                }
                InputStatus::Active { .. }
                    if previous.is_some_and(|(v, a)| {
                        counts.video > v
                            && (number("SKMIX_CAPTURE_REQUIRE_AUDIO", 0) == 0 || counts.audio > a)
                    }) =>
                {
                    println!("Active cycle={cycle} ms={}", epoch_ms());
                    break;
                }
                _ => {}
            }
        }
    }
    stop(&mut input, rx, &pools);
}
