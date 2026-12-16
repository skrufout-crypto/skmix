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
