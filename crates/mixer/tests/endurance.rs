//! Opt-in GPU endurance fixture. Generated media stays local. Never records SDI payloads.
#![cfg(all(feature = "gpu", feature = "bench-mp4"))]
#![forbid(unsafe_code)]
#[path = "../../inputs/tests/common/ffmpeg_monitor.rs"]
mod monitor;
#[path = "endurance/report.rs"]
mod report;
use inputs::{InputPools, Mp4LoopInput, PngInput, TestPatternInput};
use mixer::{BackendChoice, MixerEngine, MixerSession, ProgramPools};
use report::{Probe, Report};
use skmix_config::AppConfig;
use skmix_core::{
    ChannelId, ControlCommand, FramePool, FrameRate, InputReceiver, InputSender, InputStatus,
    VideoInput,
};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const FPS: u64 = 60;
const PRIME: u64 = 240;

// OS queries (especially Windows process counters) may take a whole frame.
// The observer receives a sampling request, never a pixel lease.
struct Observer {
    tx: crossbeam_channel::Sender<()>,
    rx: crossbeam_channel::Receiver<monitor::Resources>,
    join: thread::JoinHandle<()>,
}

impl Observer {
    fn start() -> Self {
        let (tx, requests) = crossbeam_channel::bounded(8);
        let (results, rx) = crossbeam_channel::bounded(8);
        let join = thread::spawn(move || {
            let mut monitor = monitor::Monitor::new();
            for () in requests {
                if results.send(monitor.sample()).is_err() {
                    break;
                }
            }
        });
        Self { tx, rx, join }
    }

    fn request(&self) {
        self.tx.try_send(()).unwrap();
    }
    fn collect(&self) -> monitor::Resources {
        self.rx.recv_timeout(Duration::from_secs(3)).unwrap()
    }
    fn finish(self) {
        drop(self.tx);
        self.join.join().unwrap();
    }
}

#[cfg(windows)]
fn command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut process = std::process::Command::new(program);
    process.creation_flags(0x0800_0000);
    process
}

fn pools() -> [InputPools; 4] {
    [
        1280 * 720 * 4,
        1920 * 1080 * 4,
        5120 * 1080,
        1920 * 1080 * 4,
    ]
    .map(|size| InputPools {
        video: FramePool::new("bench-video", 8, size),
        audio: FramePool::new("bench-pcm", 32, 16384 * 8),
    })
}

fn fourth(pool: InputPools, path: PathBuf, live: bool) -> Box<dyn VideoInput> {
    let id = ChannelId::ALL[3];
    if !live {
        return Box::new(PngInput::new(id, pool, path, FrameRate::Fps60));
    }
    #[cfg(feature = "decklink-live")]
    {
        use inputs::DeckLinkInput;
        use skmix_config::{DeckLinkDuplex, InputSourceConfig, SdiPixelFormat};
        let serial = env::var("SKMIX_SDI_ID").unwrap().parse().unwrap();
        let devices = DeckLinkInput::enumerate().unwrap();
        let mut selected = devices
            .iter()
            .filter(|d| d.persistent_id == serial && !d.mock);
        let port = selected
            .next()
            .expect("explicit DeckLink hardware required");
        assert!(
            selected.next().is_none()
                && port.busy == Some(0)
                && !port.full_duplex
                && !port.inactive
        );
        let cfg = InputSourceConfig::DeckLink {
            device_index: port.index,
            device_persistent_id: Some(serial),
            duplex_mode: DeckLinkDuplex::Half,
            pixel_format: SdiPixelFormat::V210,
        };
        Box::new(DeckLinkInput::new(id, pool, &cfg, 0).unwrap())
    }
    #[cfg(not(feature = "decklink-live"))]
    panic!("enable mixer/decklink-live with an installed SDK")
}

fn start_inputs(
    pools: &[InputPools; 4],
    path: &Path,
    png: PathBuf,
    enabled: Arc<AtomicBool>,
    live: bool,
) -> ([Box<dyn VideoInput>; 4], [InputReceiver; 4]) {
    let mut inputs: [Box<dyn VideoInput>; 4] = [
        Box::new(
            TestPatternInput::new(ChannelId::ALL[0], pools[0].clone(), 1280, 720, 30, 440)
                .with_feed_enabled(enabled),
        ),
        Box::new(Mp4LoopInput::new(
            ChannelId::ALL[1],
            pools[1].clone(),
            path.to_owned(),
            false,
        )),
        Box::new(
            TestPatternInput::new(ChannelId::ALL[2], pools[2].clone(), 1920, 1080, 25, 880)
                .with_v210(),
        ),
        fourth(pools[3].clone(), png, live),
    ];
    let receivers = std::array::from_fn(|i| {
        let (tx, rx) = InputSender::new(24);
        inputs[i].start(tx).unwrap();
        rx
    });
    let start = Instant::now();
    for rx in &receivers {
        while rx.video.last_push_instant().is_none() {
            if let InputStatus::Error(err) = rx.status() {
                panic!("{err}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "No signal: {:?}",
                rx.status()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    (inputs, receivers)
}

struct Run {
    seconds: u64,
    live: bool,
    dir: PathBuf,
    feed: Arc<AtomicBool>,
    pools: [InputPools; 4],
    program: ProgramPools,
    audio: FramePool,
}

impl Run {
    fn new() -> Self {
        let live = env::var("SKMIX_LIVE_SDI").as_deref() == Ok("1");
        let seconds = env::var("SKMIX_MIX_SECONDS").map_or(1800, |v| v.parse().unwrap());
        assert!((24..=86400).contains(&seconds));
        let dir = PathBuf::from(env::var_os("SKMIX_MIX_DIR").expect("local folder with loop.mp4"));
        Self {
            seconds,
            live,
            dir,
            feed: Arc::new(AtomicBool::new(true)),
            pools: pools(),
            program: ProgramPools::new(6),
            audio: FramePool::new("bench-output-audio", 12, 1920 * 8),
        }
    }

    fn session(&self) -> (MixerSession, [Box<dyn VideoInput>; 4]) {
        let mut config = AppConfig::sports(FrameRate::Fps60);
        let png = self.dir.join("still.png");
        let slate = self.dir.join("slate.png");
        image::RgbaImage::from_pixel(1920, 1080, image::Rgba([30, 60, 220, 255]))
            .save(&png)
            .unwrap();
        image::RgbaImage::from_pixel(1920, 1080, image::Rgba([0, 255, 0, 255]))
            .save(&slate)
            .unwrap();
        config.project.slate_image_path = Some(slate);
        let mut engine = MixerEngine::new(
            &config.project,
            BackendChoice::Gpu,
            self.program.clone(),
            true,
        )
        .unwrap();
        // The first measured Cut must change the route, too.
        engine.cut(ChannelId::ALL[3]);
        let (inputs, rx) = start_inputs(
            &self.pools,
            &self.dir.join("loop.mp4"),
            png,
            self.feed.clone(),
            self.live,
        );
        let session = MixerSession::new(engine, rx, self.audio.clone(), &config.audio).unwrap();
        (session, inputs)
    }

    fn pool_totals(&self) -> (usize, u64) {
        self.pools
            .iter()
            .flat_map(|p| [&p.video, &p.audio])
            .chain([&self.program.nv12, &self.program.uyvy, &self.audio])
            .map(FramePool::stats)
            .fold((0, 0), |(n, f), p| (n + p.in_use, f + p.acquire_failures))
    }

    fn execute(self) {
        let monitor = Observer::start();
        monitor.request();
        let before = monitor.collect();
        let mut report = Report::new(self.seconds);
        let mut sink = Probe::new(self.seconds);
        let (mut session, mut inputs) = self.session();
        let telemetry = session.telemetry();
        let total = self.seconds * FPS;
        // Put the three interruptions inside the two-second shots of channel 1.
        let outages = [1, 3, 5].map(|n| (total * n / 6 / 480) * 480 + 8);
        println!(
            "seconds={} live={} outages={outages:?} before={before:?}",
            self.seconds, self.live
        );
        for i in 0..PRIME {
            if i == PRIME - 30 {
                monitor.request();
            }
            session.step([], &mut sink).unwrap();
        }
        let base = monitor.collect();
        sink.begin(&telemetry.snapshot());
        for i in 0..total {
            if outages.contains(&i) {
                sink.disconnect();
                self.feed.store(false, Ordering::Release);
            } else if i >= FPS && outages.contains(&(i - FPS)) {
                sink.reconnect();
                self.feed.store(true, Ordering::Release);
            }
            let cut = if i % 120 == 0 {
                let id = ChannelId::ALL[(i / 120 % 4) as usize];
                sink.issue_cut(id);
                Some(ControlCommand::Cut(id))
            } else {
                None
            };
            session.step(cut, &mut sink).unwrap();
            if i % FPS == FPS - 6 {
                monitor.request();
            }
            if i % FPS == FPS - 1 {
                let sec = (i + 1) / FPS;
                let snap = telemetry.snapshot();
                let (busy, failed) = self.pool_totals();
                report.second(
                    sec,
                    &sink,
                    &snap,
                    monitor.collect(),
                    busy,
                    failed,
                    &session.audio_stats(),
                );
            }
        }
        for input in &mut inputs {
            input.stop().unwrap();
        }
        drop(inputs);
        let audio = session.finish(&mut sink).unwrap();
        sink.release_views();
        let final_snapshot = telemetry.snapshot();
        monitor.request();
        let after = monitor.collect();
        monitor.finish();
        let (in_use, failures) = self.pool_totals();
        println!("after={after:?} in_use={in_use} failures={failures} audio_drops={} ticks={} input_overruns={:?} input_underruns={:?}",audio.output_drops,audio.ticks,audio.inputs.map(|l|l.overruns),audio.inputs.map(|l|l.underruns));
        report.complete(&sink, base, after, in_use, failures, &final_snapshot);
        if env::var("SKMIX_MIX_STRICT").as_deref() == Ok("1") {
            assert_eq!(audio.output_drops, 0);
            assert_eq!(in_use + usize::try_from(failures).unwrap(), 0);
            sink.verify(&final_snapshot);
        }
    }
}

#[test]
#[ignore = "Oper01 DX12 bench. Set SKMIX_MIX_DIR and generate the specified fixture."]
fn mixer_endurance() {
    thread::Builder::new()
        .name("skmix-program-bench".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| Run::new().execute())
        .unwrap()
        .join()
        .unwrap();
}
