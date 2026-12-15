use std::fs;

use skmix_config::{
    load, load_with_fallback, save_atomic, save_sports_template_atomic, sports_template, AppConfig,
    ConfigStorageError, FrameRate,
};
use tempfile::tempdir;

#[test]
fn template_export_obeys_format_and_keeps_previous_session() {
    let dir = tempdir().unwrap();
    for ext in ["toml", "json"] {
        let path = dir.path().join(format!("session.{ext}"));
        let backup = dir.path().join(format!("session.{ext}.bak"));
        save_atomic(&path, &AppConfig::default()).unwrap();
        let previous = fs::read(&path).unwrap();
        save_sports_template_atomic(&path, FrameRate::Fps60).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), previous);
        assert_eq!(load(&path).unwrap(), AppConfig::sports(FrameRate::Fps60));
        if ext == "toml" {
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                sports_template(FrameRate::Fps60)
            );
        }
    }
}

#[test]
fn replaces_existing_toml_and_rotates_exact_bytes_including_comments() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let backup = dir.path().join("session.toml.bak");
    let first = toml::to_string(&AppConfig::default()).unwrap();
    let original = format!("# Preserve operator notes\n{first}");
    fs::write(&path, &original).unwrap();
    let second = AppConfig::sports(FrameRate::Fps60);
    save_atomic(&path, &second).unwrap();
    let loaded = load_with_fallback(&path).unwrap();
    assert!(!loaded.used_backup);
    assert_eq!(loaded.config, second);
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    let bytes = fs::read(&path).unwrap();
    save_atomic(&path, &AppConfig::default()).unwrap();
    assert_eq!(fs::read(&backup).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn strict_load_rejects_bad_primary_recovery_does_not_rewrite_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let original = AppConfig::default();
    save_atomic(&path, &original).unwrap();
    save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).unwrap();
    fs::write(&path, "[project").unwrap();
    assert!(matches!(
        load(&path),
        Err(ConfigStorageError::InvalidToml(_))
    ));
    let loaded = load_with_fallback(&path).unwrap();
    assert!(loaded.used_backup);
    assert_eq!(loaded.config, original);
    assert_eq!(fs::read_to_string(&path).unwrap(), "[project");
}

#[test]
fn recovery_and_next_save_preserve_last_good_backup() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let backup = dir.path().join("session.toml.bak");
    let good = AppConfig::default();
    let previous = toml::to_string(&good).unwrap();
    fs::write(&backup, &previous).unwrap();
    assert!(load_with_fallback(&path).unwrap().used_backup);
    let mut invalid = good.clone();
    invalid.project.width = 720;
    let invalid = toml::to_string(&invalid).unwrap();
    for data in [invalid.as_bytes(), b"[project", &[0xff, 0xfe]] {
        fs::write(&path, data).unwrap();
        let recovered = load_with_fallback(&path).unwrap();
        assert!(recovered.used_backup);
        assert_eq!(recovered.config, good);
        save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), previous);
    }
}

#[test]
fn invalid_save_reports_every_field_without_changing_any_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let backup = dir.path().join("session.toml.bak");
    save_atomic(&path, &AppConfig::default()).unwrap();
    save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).unwrap();
    let before = fs::read(&path).unwrap();
    let before_backup = fs::read(&backup).unwrap();
    let mut invalid = AppConfig::default();
    invalid.project.height = 720;
    invalid.audio.gain_db = 20.0;
    let error = save_atomic(&path, &invalid).unwrap_err();
    assert!(error.to_string().contains("project.height"));
    assert!(error.to_string().contains("audio.gain_db"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read(&backup).unwrap(), before_backup);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn backup_failure_aborts_primary_replacement_and_cleans_temporary_files() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    save_atomic(&path, &AppConfig::default()).unwrap();
    let before = fs::read(&path).unwrap();
    fs::create_dir(dir.path().join("session.toml.bak")).unwrap();
    assert!(save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn json_backup_uses_original_format_and_secrets_survive_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.JSON");
    let mut config = AppConfig::default();
    config.outputs.rtmp[0].stream_key = "private-test-stream".into();
    config.outputs.srt.passphrase = Some("private-test-passphrase".into());
    save_atomic(&path, &config).unwrap();
    let json: AppConfig = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json, config);
    save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).unwrap();
    fs::write(&path, "{").unwrap();
    let recovered = load_with_fallback(&path).unwrap();
    assert!(recovered.used_backup);
    assert_eq!(recovered.config, config);
    assert!(!format!("{recovered:?}").contains("private-test"));
}

#[test]
fn malformed_primary_and_backup_cannot_echo_secrets_in_diagnostics() {
    let dir = tempdir().unwrap();
    for (ext, data) in [
        ("toml", "stream_key = \"private-test-stream"),
        ("json", r#"{"passphrase":"private-test-passphrase"}"#),
    ] {
        let path = dir.path().join(format!("session.{ext}"));
        let backup = dir.path().join(format!("session.{ext}.bak"));
        fs::write(&path, data).unwrap();
        fs::write(&backup, data).unwrap();
        let error = load_with_fallback(&path).unwrap_err();
        assert!(matches!(error, ConfigStorageError::Recovery { .. }));
        assert!(!format!("{error} {error:?}").contains("private-test"));
    }
}

#[cfg(windows)]
#[test]
fn windows_overwrite_survives_temporary_sharing_violation() {
    use std::{os::windows::fs::OpenOptionsExt, thread, time::Duration};

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.toml");
    save_atomic(&path, &AppConfig::default()).unwrap();
    let next = AppConfig::sports(FrameRate::Fps60);
    let handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    let holder = thread::spawn(move || {
        thread::sleep(Duration::from_millis(70));
        drop(handle);
    });
    save_atomic(&path, &next).unwrap();
    holder.join().unwrap();
    assert_eq!(load(&path).unwrap(), next);
}

#[cfg(unix)]
#[test]
fn unix_primary_and_backup_do_not_grant_group_or_world_access() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.json");
    save_atomic(&path, &AppConfig::default()).unwrap();
    save_atomic(&path, &AppConfig::sports(FrameRate::Fps60)).unwrap();
    for file in [path, dir.path().join("session.json.bak")] {
        assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
    }
}
