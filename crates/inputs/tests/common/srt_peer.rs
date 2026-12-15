use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    io::{self, Write},
    path::Path,
    process::{Child, Stdio},
    sync::{Mutex, OnceLock},
};

use inputs::SrtConfig;
use skmix_config::{SecretString, SrtMode};

use super::command;

const STREAM_ID: &str = "skmix-loopback";

// A disposable per-process value. Never include a real deployment credential
// in this test, including via environment variables or the command line.
fn key() -> &'static SecretString {
    static TEST_KEY: OnceLock<SecretString> = OnceLock::new();
    TEST_KEY.get_or_init(|| {
        let state = RandomState::new();
        SecretString::new(format!(
            "{:016x}{:016x}",
            state.hash_one(0_u8),
            state.hash_one(1_u8)
        ))
    })
}

#[derive(Default)]
struct Scan {
    bytes: u64,
    matches: usize,
    tail: Vec<u8>,
}

static TRACE: OnceLock<Mutex<Scan>> = OnceLock::new();

struct Writer;

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut scan = TRACE.get().unwrap().lock().unwrap();
        scan.bytes += u64::try_from(data.len()).unwrap();
        let marker = key().expose_secret().as_bytes();
        scan.tail.extend_from_slice(data);
        scan.matches += scan
            .tail
            .windows(marker.len())
            .filter(|&window| window == marker)
            .count();
        // Also detect a split write, without retaining a ten-minute trace in RAM.
        let consumed = scan.tail.len().saturating_sub(marker.len() - 1);
        scan.tail.drain(..consumed);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn enable_scan() {
    static SUBSCRIBER: OnceLock<()> = OnceLock::new();
    SUBSCRIBER.get_or_init(|| {
        TRACE.get_or_init(Mutex::default);
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(|| Writer)
            .try_init()
            .unwrap();
    });
    tracing::debug!(credential = ?key(), "checking encrypted loopback");
}

pub fn verify_scan() -> u64 {
    let scan = TRACE.get().unwrap().lock().unwrap();
    assert!(scan.bytes > 0, "debug capture never received data");
    assert_eq!(scan.matches, 0, "sensitive data in debug trace");
    scan.bytes
}

pub fn verify_text(text: &str) {
    assert!(
        !text.contains(key().expose_secret()),
        "sensitive diagnostic"
    );
}

pub fn config(mode: SrtMode, port: u16) -> SrtConfig {
    SrtConfig {
        mode,
        address: "127.0.0.1".into(),
        port,
        latency_ms: 120,
        passphrase: Some(key().clone()),
        stream_id: Some(STREAM_ID.into()),
    }
}

fn quiet_ffmpeg() -> std::process::Command {
    let mut ffmpeg = command("ffmpeg");
    ffmpeg
        .env_remove("FFREPORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args(["-nostdin", "-hide_banner", "-loglevel", "quiet"]);
    ffmpeg
}

pub fn generate(path: &Path) {
    let status = quiet_ffmpeg()
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=60",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=48000",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "30",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
        ])
        .arg(path)
        .status()
        .expect("FFmpeg CLI is required");
    assert!(status.success(), "fixture generation failed");
}

pub struct Peer(Child);

impl Peer {
    pub fn spawn(receiver: SrtMode, port: u16, path: &Path) -> Self {
        let mode = match receiver {
            SrtMode::Caller => "listener",
            SrtMode::Listener => "caller",
        };
        let endpoint = format!(
            "srt://127.0.0.1:{port}?mode={mode}&transtype=live&latency=120000&pkt_size=1316\
             &pbkeylen=16&enforced_encryption=1&streamid={STREAM_ID}&passphrase={}",
            key().expose_secret()
        );
        // Both fixtures are 60p without B-frames. Generate a continuous TS
        // timeline on the sender so MP4 edit-list priming does not introduce
        // extra timestamp gaps on every -stream_loop boundary. No re-encoding.
        let process = quiet_ffmpeg()
            .args(["-re", "-stream_loop", "-1", "-i"])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-c",
                "copy",
                "-bsf:v",
                "h264_mp4toannexb,setts=ts=N*1500:duration=1500:time_base=1/90000",
                "-bsf:a",
                "setts=ts=N*1920:duration=1920:time_base=1/90000",
                "-muxdelay",
                "0",
                "-flush_packets",
                "1",
                "-f",
                "mpegts",
            ])
            .arg(endpoint)
            .spawn()
            .expect("cannot start local sender");
        Self(process)
    }

    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    pub fn check(&mut self) {
        assert!(self.0.try_wait().unwrap().is_none(), "local sender exited");
    }

    pub fn kill(mut self) {
        self.check();
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
