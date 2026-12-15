//! Encrypted loopback acceptance. Run each endurance test in a separate
//! process so the two RSS and handle measurements remain independent.
#![cfg(feature = "srt")]
#![forbid(unsafe_code)]

#[path = "common/srt_measure.rs"]
mod measure;
#[path = "common/ffmpeg_monitor.rs"]
mod monitor;
#[path = "common/srt_peer.rs"]
mod peer;
#[path = "common/srt_reader.rs"]
mod reader;

use std::{
    net::UdpSocket,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use inputs::{InputPools, SrtInput};
use skmix_config::SrtMode;
use skmix_core::{ChannelId, FramePool, InputReceiver, InputSender, InputStatus, VideoInput};

use peer::{config, Peer};
use reader::{Counts, Reader};

const ID: ChannelId = ChannelId::ALL[0];
const STOP: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(1);

fn command(program: &str) -> Command {
    let mut process = Command::new(program);
    process.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    process
}

fn pools(size: usize) -> InputPools {
    InputPools {
        video: FramePool::new("nv12", 12, size),
        audio: FramePool::new("stereo", 32, 64 * 1024),
    }
}

fn free_port() -> u16 {
    UdpSocket::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn check_status(rx: &InputReceiver) -> InputStatus {
    let status = rx.status();
    if let InputStatus::Error(message) = &status {
        peer::verify_text(message);
        panic!("SRT worker returned an error");
    }
    status
}

fn idle_stop(mode: SrtMode) -> Duration {
    let mut input = SrtInput::new(ID, pools(256), config(mode, free_port()));
    let (tx, rx) = InputSender::new(1);
    assert!(input.start(tx).is_ok(), "cannot start SRT input");
    thread::sleep(Duration::from_millis(75));
    assert!(matches!(
        check_status(&rx),
        InputStatus::Connecting | InputStatus::Reconnecting { .. } | InputStatus::SignalLost
    ));
    let before = Instant::now();
    assert!(input.stop().is_ok(), "idle stop failed");
    let elapsed = before.elapsed();
    assert_eq!(check_status(&rx), InputStatus::Idle);
    println!("{mode:?} idle stop={elapsed:?}");
    assert!(elapsed <= STOP);
    elapsed
}

struct Lane {
    input: SrtInput,
    rx: Arc<InputReceiver>,
    reader: Reader,
    pools: InputPools,
}

impl Lane {
    fn start(mode: SrtMode, port: u16, path: &Path, dimensions: (u32, u32)) -> (Self, Peer) {
        let size = if dimensions.0 == 1920 {
            2048 * 1080
        } else {
            512 * 180
        };
        let pools = pools(size * 3 / 2);
        let mut input = SrtInput::new(ID, pools.clone(), config(mode, port));
        let (tx, rx) = InputSender::new(32);
        let rx = Arc::new(rx);
        let reader = Reader::spawn(Arc::clone(&rx), dimensions);
        let waiting = (mode == SrtMode::Caller).then(|| Peer::spawn(mode, port, path));
        if waiting.is_some() {
            thread::sleep(Duration::from_millis(180));
        }
        assert!(input.start(tx).is_ok(), "cannot start SRT input");
        let mut source = waiting.unwrap_or_else(|| {
            thread::sleep(Duration::from_millis(100));
            Peer::spawn(mode, port, path)
        });
        let lane = Self {
            input,
            rx,
            reader,
            pools,
        };
        lane.wait_active(&mut source, Instant::now(), Counts::default());
        (lane, source)
    }

    fn wait_active(
        &self,
        source: &mut Peer,
        started: Instant,
        previous: Counts,
    ) -> (Duration, Duration) {
        let mut active = None;
        loop {
            source.check();
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no SRT video and audio"
            );
            if matches!(check_status(&self.rx), InputStatus::Active { .. }) {
                let ready = *active.get_or_insert_with(|| started.elapsed());
                let counts = self.reader.read();
                if counts.video.frames > previous.video.frames
                    && counts.audio.frames > previous.audio.frames
                {
                    return (ready, started.elapsed());
                }
            }
            thread::sleep(POLL);
        }
    }

    fn stop(mut self) -> (Duration, Counts) {
        let start = Instant::now();
        assert!(self.input.stop().is_ok(), "active stop failed");
        let elapsed = start.elapsed();
        let counts = self.reader.finish();
        assert_eq!(check_status(&self.rx), InputStatus::Idle);
        assert_eq!(self.rx.video.stats().consumed, counts.video.frames);
        drop(self.rx);
        for pool in [&self.pools.video, &self.pools.audio] {
            assert_eq!(pool.stats().in_use, 0);
            assert_eq!(pool.stats().acquire_failures, 0);
        }
        (elapsed, counts)
    }
}

fn encrypted(mode: SrtMode) {
    peer::enable_scan();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("burst.mp4");
    peer::generate(&path);
    let (lane, _source) = Lane::start(mode, free_port(), &path, (320, 180));
    let start = Instant::now();
    loop {
        let counts = lane.reader.read();
        if counts.video.frames >= 40 && lane.input.stats().packets > 0 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "stalled encrypted session"
        );
        thread::sleep(POLL);
    }
    let stats = lane.input.stats();
    let (elapsed, counts) = lane.stop();
    println!(
        "{mode:?} video={} audio={} packets={} stop={elapsed:?} debug_bytes={} secret_matches=0",
        counts.video.frames,
        counts.audio.frames,
        stats.packets,
        peer::verify_scan()
    );
    assert!(counts.audible);
    assert_eq!(counts.audio.non_monotonic + counts.video.non_monotonic, 0);
    assert!(elapsed <= STOP);
}

#[test]
fn encrypted_caller() {
    encrypted(SrtMode::Caller);
}

#[test]
fn encrypted_listener() {
    encrypted(SrtMode::Listener);
}

#[test]
fn rejected_settings_do_not_echo_the_secret() {
    peer::enable_scan();
    let mut settings = config(SrtMode::Listener, free_port());
    // Include the disposable marker in the invalid value so a diagnostic
    // that echoes any complete credential fails the same scan as a live call.
    let marker = settings
        .passphrase
        .as_ref()
        .unwrap()
        .expose_secret()
        .repeat(3);
    settings.passphrase = Some(skmix_config::SecretString::new(marker));
    let mut input = SrtInput::new(ID, pools(256), settings);
    let (tx, rx) = InputSender::new(1);
    assert!(input.start(tx).is_ok());
    let begin = Instant::now();
    loop {
        if let InputStatus::Error(message) = rx.status() {
            peer::verify_text(&message);
            assert!(message.contains("passphrase"));
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(3));
        thread::sleep(POLL);
    }
    let _ = input.stop();
    peer::verify_scan();
}

#[test]
fn stop_connect_and_accept_without_a_peer() {
    peer::enable_scan();
    idle_stop(SrtMode::Caller);
    idle_stop(SrtMode::Listener);
    peer::verify_scan();
}

#[test]
#[ignore = "1080p60 fixture and port 9001"]
fn caller_preflight() {
    measure::run(SrtMode::Caller, false);
}

#[test]
#[ignore = "1080p60 fixture and port 9000"]
fn listener_preflight() {
    measure::run(SrtMode::Listener, false);
}

#[test]
#[ignore = "10 minutes and five sender failures on port 9001"]
fn caller_10min() {
    measure::run(SrtMode::Caller, true);
}

#[test]
#[ignore = "10 minutes and five sender failures on port 9000"]
fn listener_10min() {
    measure::run(SrtMode::Listener, true);
}
