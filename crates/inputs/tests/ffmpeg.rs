//! Fast tests create isolated media with the `FFmpeg` CLI. The ignored tests
//! use the stage fixtures and must run separately for process-wide measurements.
#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]

#[path = "common/ffmpeg_loop.rs"]
mod looping;
#[path = "common/ffmpeg_monitor.rs"]
mod monitor;
#[path = "common/ffmpeg_network.rs"]
mod network;

use std::{
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use inputs::{H264StreamInput, InputPools, Mp4LoopInput};
use skmix_core::{
    AudioFormat, ChannelId, ColorMatrix, ColorRange, FramePool, InputReceiver, InputSender,
    InputStatus, PixelFormat, VideoFrame, VideoInput,
};

const ID: ChannelId = ChannelId::ALL[0];
const STOP_LIMIT: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_micros(500);

fn artifacts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/Stage_02_Inputs_FFmpeg")
}

fn fixture() -> PathBuf {
    let path = artifacts().join("media/test_1080p60.mp4");
    assert!(path.is_file(), "missing fixture {}", path.display());
    path
}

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

fn ffmpeg() -> Command {
    let mut cli = command("ffmpeg");
    cli.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    cli
}

fn synthesize(path: &Path, with_audio: bool) {
    let mut cli = ffmpeg();
    cli.args(["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30"]);
    if with_audio {
        cli.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=44100",
            "-ac",
            "1",
            "-c:a",
            "aac",
        ]);
    }
    let output = cli
        .args([
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-bf",
            "2",
        ])
        .arg(path)
        .output()
        .expect("FFmpeg CLI with libx264 required");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn pools() -> InputPools {
    InputPools {
        video: FramePool::new("nv12", 10, 2048 * 1080 * 3 / 2),
        audio: FramePool::new("stereo", 24, 64 * 1024),
    }
}

fn begin(input: &mut impl VideoInput) -> InputReceiver {
    let (sender, receiver) = InputSender::new(24);
    assert_eq!(input.channel(), ID);
    assert_eq!(receiver.status(), InputStatus::Idle);
    input.start(sender).unwrap();
    receiver
}

fn stop(input: &mut impl VideoInput, receiver: InputReceiver, pools: &InputPools) -> Duration {
    let start = Instant::now();
    input.stop().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(receiver.status(), InputStatus::Idle);
    drop(receiver);
    for pool in [&pools.video, &pools.audio] {
        let stats = pool.stats();
        assert_eq!(stats.in_use, 0, "{}: {stats:?}", pool.name());
        assert_eq!(stats.acquire_failures, 0, "{}: {stats:?}", pool.name());
    }
    elapsed
}

fn verify_video(frame: &VideoFrame, width: u32, height: u32) {
    let format = frame.format;
    assert_eq!((format.width, format.height), (width, height));
    assert_eq!(format.pixel_format, PixelFormat::Nv12);
    assert_eq!(format.color_matrix, ColorMatrix::Bt709);
    assert_eq!(format.color_range, ColorRange::Limited);
    let layout = format.compute_layout(256).unwrap();
    assert_eq!(frame.strides, layout.strides);
    assert_eq!(frame.plane_offsets, layout.plane_offsets);
    assert_eq!(frame.valid_bytes, layout.total_bytes);
    assert_eq!(frame.buffer.as_slice().as_ptr() as usize % 256, 0);
    let data = frame.buffer.as_slice();
    assert!(data[..width as usize].iter().any(|&v| v != data[0]));
    let uv = layout.plane_offsets[1];
    assert!(data[uv..uv + width as usize].iter().any(|&v| v != data[uv]));
}

#[test]
fn mp4_preserves_720p30_repeats_in_real_time_and_resamples_mono_aac() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test_720p30.mp4");
    synthesize(&path, true);
    let pools = pools();
    let mut input = Mp4LoopInput::new(ID, pools.clone(), path, false);
    let rx = begin(&mut input);
    let start = Instant::now();
    let mut first = None;
    let mut last = None;
    let mut tone = false;
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "{:?}",
            rx.status()
        );
        for audio in rx.audio.try_iter() {
            assert_eq!(audio.format, AudioFormat::STEREO_48K);
            let samples = audio.num_samples_per_channel;
            assert!(samples > 0);
            for pair in audio.buffer.as_slice()[..samples * 8].chunks_exact(8) {
                let left = f32::from_le_bytes(pair[..4].try_into().unwrap());
                let right = f32::from_le_bytes(pair[4..].try_into().unwrap());
                assert!(left.is_finite() && (left - right).abs() < 0.0001);
                tone |= left.abs() > 0.01;
            }
        }
        if let Some(frame) = rx.video.take() {
            if first.is_none() {
                verify_video(&frame, 1280, 720);
                first = Some(Instant::now());
            }
            if let Some((seq, pts)) = last {
                assert!(frame.sequence > seq);
                let span = i64::try_from(frame.sequence - seq).unwrap();
                assert_eq!(frame.pts.0 - pts, span * 3000);
            }
            last = Some((frame.sequence, frame.pts.0));
            if frame.sequence >= 32 {
                break;
            }
        }
        thread::sleep(POLL);
    }
    let elapsed = first.unwrap().elapsed();
    assert!(
        elapsed >= Duration::from_millis(850),
        "unpaced: {elapsed:?}"
    );
    assert!(tone);
    assert_eq!(input.decode_mode(), "SW");
    assert!(input.loops() >= 1);
    assert_eq!(rx.audio_drops(), 0);
    let stopped = stop(&mut input, rx, &pools);
    println!("720p30 MP4, 44.1 kHz mono to 48 kHz stereo: elapsed={elapsed:?} stop={stopped:?}");
    assert!(stopped <= STOP_LIMIT);
}

#[test]
fn raw_annex_b_keeps_native_dimensions_and_hw_or_software_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test_720p30.h264");
    synthesize(&path, false);
    let pools = pools();
    let mut input =
        H264StreamInput::new(ID, pools.clone(), path.to_str().unwrap().into(), 3000, true);
    let rx = begin(&mut input);
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            rx.status()
        );
        if let Some(frame) = rx.video.take() {
            verify_video(&frame, 1280, 720);
            break;
        }
        thread::sleep(POLL);
    }
    let mode = input.decode_mode();
    let stopped = stop(&mut input, rx, &pools);
    println!("Annex-B 720p30 hw_decode=true mode={mode} stop={stopped:?}");
    assert!(matches!(mode, "D3D11VA" | "VAAPI" | "SW"));
    assert!(stopped <= STOP_LIMIT);
}

#[test]
fn silent_socket_and_closed_port_are_interruptible() {
    network::check_stop(&mut std::io::stdout());
}

#[test]
#[ignore = "short preflight on the same fixtures, before the 10-minute run"]
fn mp4_fixture_seam() {
    looping::preflight();
}

#[test]
#[ignore = "10 minutes and the 5-second 1080p60 H.264 + AAC fixture"]
fn mp4_loop_10min() {
    looping::measure();
}

#[test]
#[ignore = "exclusive RSS/handle observer and a local TCP MPEG-TS source killed five times"]
fn h264_reconnect() {
    network::measure();
}
