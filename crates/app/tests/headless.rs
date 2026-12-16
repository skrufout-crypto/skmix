#![forbid(unsafe_code)]

use serde_json::Value;
use skmix_config::{save_atomic, AppConfig, FrameRate, InputSourceConfig};
use std::{fs, path::Path, process::Command};

fn session() -> AppConfig {
    let mut cfg = AppConfig::sports(FrameRate::Fps25);
    for input in &mut cfg.inputs {
        input.source = InputSourceConfig::Disabled;
    }
    cfg.inputs[0].source = InputSourceConfig::TestPattern {
        width: 320,
        height: 180,
        fps: 25,
        tone_hz: 1000,
    };
    cfg
}

fn run(dir: &Path, cfg: &AppConfig, seconds: u64) {
    save_atomic(&dir.join("session.toml"), cfg).unwrap();
    start_existing(dir, cfg, seconds);
}

fn start_existing(dir: &Path, cfg: &AppConfig, seconds: u64) {
    let result = Command::new(env!("CARGO_BIN_EXE_skmix"))
        .current_dir(dir)
        .env_remove("RUST_LOG")
        .args([
            "--headless",
            "--cpu",
            "--config",
            "session.toml",
            "--metrics",
            "session.jsonl",
            "--seconds",
        ])
        .arg(seconds.to_string())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let metrics = fs::read_to_string(dir.join("session.jsonl")).unwrap();
    let rows: Vec<Value> = metrics
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows[0]["gui"], false);
    let end = rows.last().unwrap();
    assert_eq!(end["kind"], "stop");
    assert_eq!(end["in_use"], 0);
    assert_eq!(end["pool_failures"], 0);
    assert_eq!(end["ticks"].as_u64().unwrap(), seconds * 25);
    assert!(rows
        .iter()
        .any(|r| r["kind"] == "tick" && r["active"][0] == true && r["gui_frames"] == 0));
    assert_eq!(skmix_config::load(&dir.join("session.toml")).unwrap(), *cfg);
}

#[test]
fn headless_uses_the_program_clock_and_returns_all_leases() {
    let dir = tempfile::tempdir().unwrap();
    run(dir.path(), &session(), 1);
}

#[cfg(feature = "gpl-codecs")]
#[test]
fn headless_finalizes_h264_and_aac_before_exit() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = session();
    cfg.encode.recording_mode = skmix_config::RecordingMode::SameAsStream;
    cfg.encode.latency_preset = skmix_config::LatencyPreset::Low;
    let profile = &mut cfg.encode.stream;
    profile.preset = "ultrafast".into();
    profile.bframes = 0;
    profile.lookahead_frames = 0;
    profile.aq_mode = 0;
    cfg.outputs.recording.enabled = true;
    cfg.outputs.recording.output_dir = dir.path().to_owned();
    run(dir.path(), &cfg, 3);
    let movie = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "mkv"))
        .unwrap();
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "json",
        ])
        .arg(movie)
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let metadata: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let streams = metadata["streams"].as_array().unwrap();
    for codec in ["h264", "aac"] {
        assert!(streams.iter().any(|s| s["codec_name"] == codec));
    }
    assert!(
        metadata["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            > 0.
    );
}

#[test]
fn closing_flushes_the_latest_bus_matrix_and_all_output_routes_before_relaunch() {
    use app::{AppController, Launch, Request};
    use skmix_config::{AudioBusId, ChannelMatrix2x2, OutputId};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let original = session();
    save_atomic(&path, &original).unwrap();
    let mut next = original.clone();
    next.audio.inputs[0].channel_matrix = ChannelMatrix2x2::MONO_L;
    next.audio.inputs[0].send_a = true;
    next.audio.inputs[3].send_b = true;
    // Keep EXT configured but unrouted. A base/headless build has no cpal
    // feature and CI runners must not have to open a microphone.
    next.audio.inputs[4].channel_matrix = ChannelMatrix2x2::MONO_R;
    next.audio.inputs[4].gain_db = -9.;
    next.audio.buses[1].gain_db = -4.5;
    next.audio.buses[2].target_lufs = -14.;
    for id in OutputId::ALL {
        let bus = if id.index() % 2 == 0 {
            AudioBusId::BusA
        } else {
            AudioBusId::BusB
        };
        next.outputs.set_audio_bus(id, bus);
    }
    let control = AppController::start(
        original.clone(),
        Launch {
            backend: mixer::BackendChoice::Cpu,
            session: Some(path.clone()),
            ..Launch::default()
        },
    )
    .unwrap();
    control
        .send(Request::Apply(Box::new(next.clone())))
        .unwrap();
    control.request_stop();
    assert_eq!(control.wait().unwrap().in_use, 0);
    assert_eq!(skmix_config::load(&path).unwrap(), next);
    let backup = fs::read_to_string(path.with_extension("toml.bak")).unwrap();
    assert_eq!(toml::from_str::<AppConfig>(&backup).unwrap(), original);
    start_existing(dir.path(), &next, 1);
}
