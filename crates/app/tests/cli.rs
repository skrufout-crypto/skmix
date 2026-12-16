#![forbid(unsafe_code)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use skmix_config::{
    load, sports_template, AppConfig, FrameRate, InputSourceConfig, SdiOutputTarget,
    SdiPixelFormat, SecretString,
};
use tempfile::tempdir;

const KEY: &str = "SECRET_TEST_KEY_123";
const PASSPHRASE: &str = "srt-test-secret-456";

fn app(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_skmix"));
    command.current_dir(dir).env_remove("RUST_LOG");
    command
}

fn console(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{stdout}{stderr}")
}

fn read_daily_logs(dir: &Path) -> String {
    let mut text = String::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let date = name
            .strip_prefix("stream-app.")
            .and_then(|s| s.strip_suffix(".log"))
            .expect("daily file name");
        assert_eq!(date.len(), 10);
        for (index, byte) in date.bytes().enumerate() {
            if matches!(index, 4 | 7) {
                assert_eq!(byte, b'-');
            } else {
                assert!(byte.is_ascii_digit());
            }
        }
        text.push_str(&fs::read_to_string(entry.path()).unwrap());
    }
    text
}

fn assert_no_secrets(text: &str) {
    assert!(!text.contains(KEY));
    assert!(!text.contains(PASSPHRASE));
}

#[test]
fn dump_and_validate_both_sports_presets() {
    let dir = tempdir().unwrap();
    for (arg, rate) in [("50p", FrameRate::Fps50), ("60p", FrameRate::Fps60)] {
        let path = dir.path().join(format!("sports {arg}.toml"));
        let dump = app(dir.path())
            .args(["--dump-default-config", arg, "--out"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(dump.status.success(), "{}", console(&dump));
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, sports_template(rate));
        assert_eq!(load(&path).unwrap().project.fps, rate);
        let check = app(dir.path())
            .arg("--validate-config")
            .arg(&path)
            .output()
            .unwrap();
        assert!(check.status.success(), "{}", console(&check));
        assert!(console(&check).contains("Configuration valid"));
    }
}

#[test]
fn json_export_keeps_the_previous_session_when_replacing_it() {
    let dir = tempdir().unwrap();
    let export = |rate: &str| {
        let output = app(dir.path())
            .args(["--dump-default-config", rate, "--out", "session.json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", console(&output));
    };
    let path = dir.path().join("session.json");
    export("50p");
    let previous = fs::read(&path).unwrap();
    export("60p");
    assert_eq!(load(&path).unwrap().project.fps, FrameRate::Fps60);
    assert_eq!(
        fs::read(dir.path().join("session.json.bak")).unwrap(),
        previous
    );
}

#[test]
fn validation_reports_aja_conflict_and_bad_rtmp_even_with_backup_and_logging_off() {
    let dir = tempdir().unwrap();
    let mut config = AppConfig::default();
    config.inputs[0].source = InputSourceConfig::AjaCorvid {
        device_index: 0,
        device_serial: None,
        sdi_channel: 1,
        multi_format: false,
        pixel_format: SdiPixelFormat::V210,
    };
    config.outputs.sdi.enabled = true;
    config.outputs.sdi.target = SdiOutputTarget::AjaCorvid {
        device_index: 0,
        device_serial: None,
        sdi_channel: 1,
        pixel_format: SdiPixelFormat::V210,
        preroll_frames: 3,
    };
    config.outputs.rtmp[0].url = "http://localhost/live".into();
    config.outputs.rtmp[0].stream_key = SecretString::from(KEY);
    fs::write(
        dir.path().join("bad.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.path().join("bad.toml.bak"),
        sports_template(FrameRate::Fps50),
    )
    .unwrap();
    let output = app(dir.path())
        .env("RUST_LOG", "off")
        .args(["--validate-config", "bad.toml"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = console(&output);
    assert!(text.contains("outputs.rtmp[0].url"));
    assert!(text.contains("outputs.sdi.target"));
    assert!(text.contains("AjaCorvid"));
    assert_no_secrets(&text);
}

#[test]
fn daily_file_and_stdout_are_flushed_filtered_and_secret_free() {
    let dir = tempdir().unwrap();
    let mut config = AppConfig::default();
    config.outputs.rtmp[0].stream_key = SecretString::from(KEY);
    config.outputs.srt.passphrase = Some(SecretString::from(PASSPHRASE));
    fs::write(
        dir.path().join("session.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let output = app(dir.path())
        .env("RUST_LOG", "error")
        .args([
            "--config",
            "session.toml",
            "--headless",
            "--check-session",
            "--log-level",
            "debug",
            "--log-dir",
            "daily logs",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let logs = read_daily_logs(&dir.path().join("daily logs"));
    let stdout = String::from_utf8(output.stdout).unwrap();
    for text in [&logs, &stdout] {
        assert!(text.contains("DEBUG"));
        assert!(text.contains("headless=true"));
        assert!(text.contains("Session configuration loaded"));
        assert_no_secrets(text);
    }
    assert_no_secrets(&String::from_utf8_lossy(&output.stderr));
}

#[test]
fn startup_recovers_a_backup_but_explicit_validation_rejects_malformed_toml() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("session.toml"),
        format!("stream_key = \"{KEY}\" passphrase = \"{PASSPHRASE}\""),
    )
    .unwrap();
    fs::write(
        dir.path().join("session.toml.bak"),
        sports_template(FrameRate::Fps60),
    )
    .unwrap();
    let startup = app(dir.path())
        .args([
            "--config",
            "session.toml",
            "--check-session",
            "--log-level",
            "trace",
        ])
        .output()
        .unwrap();
    assert!(startup.status.success());
    let text = console(&startup);
    assert!(text.contains("used_backup=true"));
    assert!(text.contains("fps=60"));
    assert!(text.contains("WARN"));
    assert_no_secrets(&text);
    let validation = app(dir.path())
        .args(["--validate-config", "session.toml"])
        .output()
        .unwrap();
    assert!(!validation.status.success());
    assert_no_secrets(&console(&validation));
    let logs = read_daily_logs(&dir.path().join("logs"));
    assert!(logs.contains("WARN"));
    assert!(logs.contains("ERROR"));
    assert_no_secrets(&logs);
}

#[test]
fn environment_filter_and_target_directives_are_respected() {
    let dir = tempdir().unwrap();
    let quiet = app(dir.path())
        .arg("--check-session")
        .env("RUST_LOG", "warn")
        .output()
        .unwrap();
    assert!(quiet.status.success());
    assert_eq!(quiet.stdout, b"");
    let verbose = app(dir.path())
        .env("RUST_LOG", "app=debug")
        .args(["--check-session", "--log-level", "warn"])
        .output()
        .unwrap();
    assert!(verbose.status.success());
    assert!(console(&verbose).contains("DEBUG"));
    assert!(console(&verbose).contains("fps=50"));
}

#[test]
fn invalid_operations_are_rejected_before_io() {
    let dir = tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &["--dump-default-config", "50p"],
        &["--out", "missing.toml"],
        &["--dump-default-config", "25p", "--out", "invalid.toml"],
        &["--validate-config", "one.toml", "--config", "two.toml"],
        &["--log-level", "verbose"],
    ];
    for args in cases {
        let output = app(dir.path()).args(*args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
