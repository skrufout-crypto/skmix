//! Opt-in bench. The mock path never touches a real SDK. Physical runs
//! require a specific idle port, selected by its persistent identity.
#![cfg(any(feature = "decklink", feature = "aja-ntv2"))]
#![forbid(unsafe_code)]
#[path = "common/ffmpeg_monitor.rs"]
mod monitor;

use inputs::{sdi::SdiStats, InputPools};
use monitor::Monitor;
use skmix_config::{InputSourceConfig, SdiPixelFormat};
use skmix_core::{
    ChannelId, FramePool, InputReceiver, InputSender, InputStatus, PixelFormat, VideoInput,
};
use std::{
    env, thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
fn command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut process = std::process::Command::new(program);
    process.creation_flags(0x0800_0000);
    process
}

#[test]
#[ignore = "read-only SDI inventory"]
fn enumerate() {
    #[cfg(feature = "decklink")]
    println!("{:?}", inputs::DeckLinkInput::enumerate().unwrap());
    #[cfg(feature = "aja-ntv2")]
    println!("{:?}", inputs::AjaCorvidInput::enumerate().unwrap());
}

trait Meter: VideoInput {
    fn read(&self) -> SdiStats;
}
#[cfg(feature = "decklink")]
impl Meter for inputs::DeckLinkInput {
    fn read(&self) -> SdiStats {
        self.stats()
    }
}
#[cfg(feature = "aja-ntv2")]
impl Meter for inputs::AjaCorvidInput {
    fn read(&self) -> SdiStats {
        self.stats()
    }
}
macro_rules! device {
    ($name:ident,$pool:expr,$source:expr,$pair:expr,$mock:expr) => {{
        use inputs::$name;

        let constructor = if $mock { $name::new_mock } else { $name::new };
        Box::new(constructor(ChannelId::ALL[0], $pool.clone(), &$source, $pair).unwrap())
    }};
}

fn open(pools: &InputPools, mode: SdiPixelFormat, pair: u8, mock: bool) -> Box<dyn Meter> {
    match env::var("SKMIX_SDI_DRIVER").unwrap().as_str() {
        #[cfg(feature = "decklink")]
        "decklink" => {
            let id = if mock {
                1003
            } else {
                env::var("SKMIX_SDI_ID").unwrap().parse().unwrap()
            };
            let devices = inputs::DeckLinkInput::enumerate().unwrap();
            let matches: Vec<_> = devices
                .iter()
                .filter(|d| d.persistent_id == id && d.mock == mock)
                .collect();
            assert_eq!(matches.len(), 1);
            let d = matches[0];
            assert!(
                d.busy == Some(0) && !d.full_duplex && !d.inactive,
                "expected free half-duplex port"
            );
            let cfg = InputSourceConfig::DeckLink {
                device_index: d.index,
                device_persistent_id: Some(id),
                duplex_mode: skmix_config::DeckLinkDuplex::Half,
                pixel_format: mode,
            };
            device!(DeckLinkInput, pools, cfg, pair, mock)
        }
        #[cfg(feature = "aja-ntv2")]
        "aja" => {
            let serial = if mock {
                "MOCK-2".into()
            } else {
                env::var("SKMIX_SDI_ID").unwrap()
            };
            let channel = if mock {
                8
            } else {
                env::var("SKMIX_SDI_CHANNEL").unwrap().parse().unwrap()
            };
            let cfg = InputSourceConfig::AjaCorvid {
                device_index: 0,
                device_serial: Some(serial),
                sdi_channel: channel,
                multi_format: true,
                pixel_format: mode,
            };
            device!(AjaCorvidInput, pools, cfg, pair, mock)
        }
        _ => panic!("set SKMIX_SDI_DRIVER to decklink or aja"),
    }
}

#[derive(Default)]
struct Readings {
    frames: u64,
    audio: u64,
    samples: u64,
    peak: f32,
    last_v: Option<i64>,
    last_a: Option<i64>,
    state: Option<InputStatus>,
    last_frame: Option<Instant>,
    losses: u32,
    changes: u32,
}

impl Readings {
    fn poll(&mut self, rx: &InputReceiver, start: Instant, expected: PixelFormat) {
        let status = rx.status();
        if let InputStatus::Error(ref error) = status {
            panic!("{error}");
        }
        if self.state.as_ref() != Some(&status) {
            if matches!(self.state, Some(InputStatus::Active { .. })) {
                if status == InputStatus::SignalLost {
                    self.losses += 1;
                } else {
                    self.changes += 1;
                }
            }
            println!(
                "elapsed_ms={} status={status:?} last_video_ms={:?}",
                start.elapsed().as_millis(),
                self.last_frame.map(|t| t.elapsed().as_millis())
            );
            self.state = Some(status);
        }
        if let Some(frame) = rx.video.take() {
            assert_eq!(frame.format.pixel_format, expected);
            assert_eq!((frame.format.width, frame.format.height), (1920, 1080));
            assert_eq!(
                frame.strides[0],
                if expected == PixelFormat::V210 {
                    5120
                } else {
                    3840
                }
            );
            assert_eq!((frame.buffer.as_slice().as_ptr() as usize) % 256, 0);
            assert!(self.last_v.is_none_or(|t| t < frame.pts.0));
            self.last_v = Some(frame.pts.0);
            self.last_frame = Some(frame.capture_instant);
            self.frames += 1;
        }
        for audio in rx.audio.try_iter() {
            assert!(self.last_a.is_none_or(|t| t < audio.pts.0));
            self.last_a = Some(audio.pts.0);
            self.audio += 1;
            self.samples += audio.num_samples_per_channel as u64;
            for x in audio.buffer.as_slice()[..audio.num_samples_per_channel * 8].chunks_exact(4) {
                let sample = f32::from_le_bytes(x.try_into().unwrap());
                assert!(sample.is_finite());
                self.peak = self.peak.max(sample.abs());
            }
        }
    }
}

#[test]
#[ignore = "set SKMIX_SDI_DRIVER, SKMIX_SDI_ID, SKMIX_SDI_SECONDS, SKMIX_SDI_PIXEL, SKMIX_SDI_PAIR"]
fn bench() {
    let mock = env::var("SKMIX_SDI_MOCK").as_deref() == Ok("1");
    let (mode, expected) = match env::var("SKMIX_SDI_PIXEL").unwrap().as_str() {
        "V210" => (SdiPixelFormat::V210, PixelFormat::V210),
        "UYVY" => (SdiPixelFormat::Uyvy8, PixelFormat::Uyvy422),
        _ => panic!("set SKMIX_SDI_PIXEL to UYVY or V210"),
    };
    let pair = env::var("SKMIX_SDI_PAIR").unwrap().parse().unwrap();
    let seconds = env::var("SKMIX_SDI_SECONDS").unwrap().parse().unwrap();
    let cycles = env::var("SKMIX_SDI_CYCLES")
        .unwrap_or_else(|_| "1".into())
        .parse::<u32>()
        .unwrap();
    let pools = InputPools {
        video: FramePool::new("bench", 6, 5120 * 1080),
        audio: FramePool::new("audio", 32, 1920 * 8),
    };
    let mut monitor = Monitor::new();
    println!(
        "mock={mock} pixel={mode:?} pair={pair} before={:?}",
        monitor.sample()
    );
    for cycle in 1..=cycles {
        let mut input = open(&pools, mode, pair, mock);
        let (tx, rx) = InputSender::new(32);
        let mut r = Readings::default();
        let start = Instant::now();
        input.start(tx).unwrap();
        let warmup = if seconds >= 30 {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(100)
        };
        while r.frames < 5 || start.elapsed() < warmup {
            r.poll(&rx, start, expected);
            assert!(start.elapsed() < Duration::from_secs(10), "no signal");
            thread::sleep(Duration::from_micros(500));
        }
        let baseline = monitor.sample();
        let steady = Instant::now();
        let initial = r.frames;
        let mut progress = 60;
        let mut high = baseline.rss_bytes;
        while steady.elapsed() < Duration::from_secs(seconds) {
            r.poll(&rx, start, expected);
            if steady.elapsed().as_secs() >= progress {
                let sample = monitor.sample();
                high = high.max(sample.rss_bytes);
                println!(
                    "steady_s={progress} frames={} {sample:?} {:?}",
                    r.frames,
                    input.read()
                );
                progress += 60;
            }
            thread::sleep(Duration::from_micros(500));
        }
        let end = monitor.sample();
        let stop = Instant::now();
        input.stop().unwrap();
        let stop_us = stop.elapsed().as_micros();
        let slot = rx.video.stats();
        let audio_drops = rx.audio_drops();
        drop(rx);
        let stats = input.read();
        drop(input);
        let after = monitor.sample();
        let in_use = pools.video.stats().in_use + pools.audio.stats().in_use;
        println!("cycle={cycle} seconds={seconds} steady_frames={} frames={} audio={} samples={} peak={:.9} losses={} changes={} overwritten={} audio_drops={audio_drops} stop_us={stop_us} in_use={in_use} {stats:?}",r.frames-initial,r.frames,r.audio,r.samples,r.peak,r.losses,r.changes,slot.overwritten_drops);
        println!(
            "baseline={baseline:?} end={end:?} growth={} high_growth={} after={after:?}",
            end.rss_bytes - baseline.rss_bytes,
            high.max(end.rss_bytes) - baseline.rss_bytes
        );
        println!(
            "active_handle_delta={}",
            end.handles.abs_diff(baseline.handles)
        );
        assert!(stop_us <= 200_000);
        assert_eq!(in_use, 0);
        if env::var("SKMIX_SDI_STRICT").as_deref() == Ok("1") {
            assert!(!mock && seconds >= 900, "use a sustained live source");
            assert!(r.frames - initial >= seconds * 50 - 1);
            assert_eq!(r.losses + r.changes, 0);
            assert_eq!(
                stats.video_gaps + stats.rejected + slot.overwritten_drops,
                0
            );
            assert!(r.samples > 0);
            assert_eq!(stats.audio_errors + audio_drops, 0);
            assert!(high.max(end.rss_bytes) - baseline.rss_bytes <= 10 * 1024 * 1024);
            assert_eq!(stats.callbacks_over_2ms, 0);
        }
    }
}
