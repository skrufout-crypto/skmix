//! End-to-end file tests. Requires the shared `FFmpeg` build, x264 and CLI tools.
#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]

use std::{
    env, fs,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use encode::{AudioEncoder, CodecConfig, PacketQueue, VideoEncoder};
use outputs::OutputWorker;
use serde_json::Value;
use skmix_config::{AppConfig, RecordingContainer};
use skmix_core::{
    AudioFormat, AudioFrame, ColorMatrix, ColorRange, EncodedPacket, FramePool, FrameRate,
    OutputId, PixelFormat, Pts90k, StreamKind, VideoFormat, VideoFrame,
};

const FPS: FrameRate = FrameRate::Fps60;
const FRAMES: u32 = 240;

// Build a small deterministic stream with B-frames and four complete GOPs.
// MPEG presentation and decode times differ at the first access unit.
fn packets() -> (CodecConfig, Vec<Arc<EncodedPacket>>) {
    let mut profile = AppConfig::sports(FPS).encode.stream;
    // Auto may select hardware that negotiates away the B-frames this fixture tests.
    profile.backend = skmix_config::VideoBackend::X264;
    profile.preset = "ultrafast".into();
    profile.bframes = 2;
    profile.lookahead_frames = 10;
    profile.keyint_sec = 1;
    profile.bitrate_kbps = 25_000;
    profile.max_bitrate_kbps = Some(profile.bitrate_kbps);
    let mut video = VideoEncoder::new(&profile, FPS).unwrap();
    let mut audio = AudioEncoder::new(192).unwrap();
    let codec = CodecConfig {
        fps: FPS,
        video_extradata: video.extradata().to_vec(),
        audio_extradata: audio.extradata().to_vec(),
        video_kbps: profile.bitrate_kbps,
        audio_kbps: 192,
    };
    let format = VideoFormat {
        width: 1920,
        height: 1080,
        pixel_format: PixelFormat::Nv12,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: Some(60.0),
    };
    let bytes = format.compute_layout(256).unwrap().total_bytes;
    let vp = FramePool::new("source", 1, bytes);
    let ap = FramePool::new("sound", 1, 6400);
    let mut pcm = ap.try_acquire().unwrap();
    for (i, p) in pcm.as_mut_slice().chunks_exact_mut(8).enumerate() {
        let v = if i % 48 < 24 { 0.25_f32 } else { -0.25 };
        p[..4].copy_from_slice(&v.to_le_bytes());
        p[4..].copy_from_slice(&v.to_le_bytes());
    }
    let sound = pcm.into_shared();
    let mut packets = Vec::new();
    let mut emit = |packet| packets.push(Arc::new(packet));
    for n in 0..FRAMES {
        let seq = u64::from(n);
        let pts = Pts90k(i64::from(n) * 1500);
        let mut frame = vp.try_acquire().unwrap();
        frame.as_mut_slice().fill(128);
        let start = usize::try_from(n % 200).unwrap() * 2048;
        frame.as_mut_slice()[start..start + 2048 * 16].fill(235);
        let src =
            VideoFrame::new(frame.into_shared(), format, 256, pts, Instant::now(), seq).unwrap();
        video.encode(&src, n % 60 == 0, &mut emit).unwrap();
        let block = AudioFrame::new(
            sound.clone(),
            AudioFormat::STEREO_48K,
            800,
            pts,
            Instant::now(),
            seq,
        )
        .unwrap();
        audio.encode(&block, &mut emit).unwrap();
    }
    video.flush(&mut emit).unwrap();
    audio.flush(&mut emit).unwrap();
    packets.sort_by_key(|p| (p.dts, p.kind == StreamKind::AudioAac));
    let first = packets
        .iter()
        .find(|p| p.kind == StreamKind::VideoH264)
        .unwrap();
    assert!(first.is_keyframe && first.dts < first.pts);
    println!(
        "video=x264 audio={} initial_dts={} initial_pts={}",
        audio.name(),
        first.dts.0,
        first.pts.0
    );
    (codec, packets)
}

fn record(dir: &Path, container: RecordingContainer, crash: bool) {
    let (codec, data) = packets();
    let mut cfg = AppConfig::default().outputs;
    dir.clone_into(&mut cfg.recording.output_dir);
    cfg.recording.container = container;
    cfg.recording.filename_template = "program".into();
    let queue = PacketQueue::new(data.len() + 1);
    let mut output = OutputWorker::start(OutputId::Recorder, &cfg, codec, queue.clone()).unwrap();
    let mut marked = false;
    for packet in data {
        queue.try_push(packet).unwrap();
        if crash {
            thread::sleep(Duration::from_millis(4));
            if !marked && output.stats().video >= 193 {
                fs::write(dir.join("active"), "recording").unwrap();
                marked = true;
            }
        }
    }
    assert!(!crash, "the supervising test must terminate this process");
    let start = Instant::now();
    output.stop().unwrap();
    let stop = start.elapsed();
    let stats = output.stats();
    assert!(stats.first_idr);
    assert_eq!(stats.video, u64::from(FRAMES));
    assert_eq!(stats.dropped, 0);
    assert_eq!(
        stats.bytes,
        fs::metadata(stats.path.unwrap()).unwrap().len()
    );
    println!(
        "container={container:?} frames={} bytes={} stop_us={}",
        stats.video,
        stats.bytes,
        stop.as_micros()
    );
    assert!(stop < Duration::from_millis(500));
}

fn seconds(packet: &Value) -> f64 {
    packet["pts_time"].as_str().unwrap().parse().unwrap()
}

// These tiny fixtures always use 32-bit box lengths. Inspect only top-level
// boxes so incidental text in the encoded payload cannot count as a fragment.
fn check_fragments(file: &Path) {
    let data = fs::read(file).unwrap();
    let mut boxes = data.as_slice();
    let mut fragments = 0;
    while !boxes.is_empty() {
        let len = u32::from_be_bytes(boxes[..4].try_into().unwrap());
        assert!(len >= 8);
        match &boxes[4..8] {
            b"moof" => fragments += 1,
            b"mfra" => panic!("unexpected recording-wide fragment index"),
            _ => {}
        }
        boxes = &boxes[usize::try_from(len).unwrap()..];
    }
    assert!(fragments >= 3);
}

fn inspect(file: &Path, crash: bool) {
    if file.extension().is_some_and(|ext| ext == "mp4") && !crash {
        check_fragments(file);
    }
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_packets",
            "-of",
            "json",
        ])
        .arg(file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let streams = result["streams"].as_array().unwrap();
    let video = &streams[0];
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["pix_fmt"], "yuv420p");
    assert_eq!(video["color_range"], "tv");
    for key in ["color_space", "color_transfer", "color_primaries"] {
        assert_eq!(video[key], "bt709");
    }
    assert_eq!(video["r_frame_rate"], "60/1");
    assert_eq!(streams[1]["codec_name"], "aac");
    assert_eq!(streams[1]["channels"], 2);
    assert_eq!(streams[1]["sample_rate"], "48000");
    let packets = result["packets"].as_array().unwrap();
    let mut times = Vec::new();
    let mut audio = Vec::new();
    let mut last = [i64::MIN; 2];
    for packet in packets {
        let track = usize::from(packet["codec_type"] == "audio");
        if let Some(dts) = packet["dts"].as_i64() {
            assert!(dts > last[track]);
            assert!(packet["pts"].as_i64().unwrap() >= dts);
            last[track] = dts;
        }
        if track == 0 {
            if times.is_empty() {
                assert!(packet["flags"].as_str().unwrap().contains('K'));
            }
            times.push(seconds(packet));
        } else {
            audio.push(seconds(packet));
        }
    }
    times.sort_by(f64::total_cmp);
    let start_delta = audio[0] - times[0];
    let end_delta = (audio.last().unwrap() + 1024. / 48000.) - (times.last().unwrap() + 1. / 60.);
    println!(
        "extension={} crash={crash} video={} aac={} start_skew_ms={:.3} end_skew_ms={:.3}",
        file.extension().unwrap().to_string_lossy(),
        times.len(),
        audio.len(),
        start_delta * 1000.,
        end_delta * 1000.
    );
    // At least three full 60-frame GOPs were submitted before termination.
    // Reading only the first one or two would hide a missing final fragment.
    assert!(times.len() >= 180);
    assert!(start_delta.abs() < 0.015);
    assert!(times
        .windows(2)
        .all(|p| (p[1] - p[0] - 1. / 60.).abs() < 0.0011));
    if !crash {
        assert_eq!(times.len(), usize::try_from(FRAMES).unwrap());
        assert!(end_delta.abs() < 0.015);
    }
    let decode = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
        .arg(file)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        decode.status.success(),
        "{}",
        String::from_utf8_lossy(&decode.stderr)
    );
    println!("ffprobe_ok=true decode_ok=true");
}

const FORMATS: [(RecordingContainer, &str); 2] = [
    (RecordingContainer::Mkv, "mkv"),
    (RecordingContainer::FragmentedMp4, "mp4"),
];

#[test]
#[cfg_attr(
    not(feature = "bench-live"),
    ignore = "needs encode/gpl-codecs, ffprobe and ffmpeg"
)]
fn verify_container_timestamps_and_finalization() {
    for (container, ext) in FORMATS {
        let dir = tempfile::tempdir().unwrap();
        record(dir.path(), container, false);
        inspect(&dir.path().join(format!("program.{ext}")), false);
    }
}

#[test]
#[ignore = "spawns and abruptly stops its own recorder subprocess on the test stand"]
fn abrupt_shutdown_preserves_complete_fragments() {
    const CHILD: &str = "SKMIX_KILL_TEST_CHILD";
    if let Some(mode) = env::var_os(CHILD) {
        let dir = env::current_dir().unwrap();
        assert!(dir.join("fixture").is_file());
        let target = FORMATS.iter().find(|(_, ext)| mode == *ext).unwrap();
        record(&dir, target.0, true);
        return;
    }
    for (_, ext) in FORMATS {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fixture"), "temporary recording").unwrap();
        let mut child = Command::new(env::current_exe().unwrap())
            .current_dir(dir.path())
            .args([
                "--ignored",
                "--nocapture",
                "--exact",
                "abrupt_shutdown_preserves_complete_fragments",
            ])
            .env(CHILD, ext)
            .spawn()
            .unwrap();
        let limit = Instant::now() + Duration::from_secs(30);
        while !dir.path().join("active").is_file() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child failed to record 193 frames"
            );
            if Instant::now() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                panic!("recording startup exceeded deadline");
            }
            thread::sleep(Duration::from_millis(5));
        }
        // Child::kill maps to TerminateProcess on Windows. The child has
        // emitted at least three GOPs and is still writing the fourth.
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        println!("terminated={status} extension={ext}");
        inspect(&dir.path().join(format!("program.{ext}")), true);
    }
}
