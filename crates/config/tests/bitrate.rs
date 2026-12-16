#![forbid(unsafe_code)]
use skmix_config::{AppConfig, RateControl, RecordingMode, VideoBackend, SCHEMA_VERSION};

#[test]
fn legacy_limits_are_repaired_on_load_for_both_lanes() {
    let mut old = AppConfig::default();
    old.encode.stream.backend = VideoBackend::Nvenc;
    old.encode.stream.bitrate_kbps = 4400;
    old.encode.stream.max_bitrate_kbps = Some(8400);
    old.encode.stream.vbv_buffer_kbps = Some(24360);
    old.encode.recording_mode = RecordingMode::Independent(old.encode.stream.clone());
    let errors = old.validate().unwrap_err();
    assert_eq!(errors.len(), 4);
    let wire = toml::to_string(&old).unwrap();
    assert!(!wire.contains("manual_vbv"));
    let cfg: AppConfig = toml::from_str(&wire).unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    let p = &cfg.encode.stream;
    assert_eq!(p.backend, VideoBackend::Nvenc);
    assert_eq!(p.max_bitrate_kbps, Some(4400));
    assert_eq!(p.vbv_buffer_kbps, Some(4400));
    assert_eq!(
        cfg.encode.recording_mode,
        RecordingMode::Independent(p.clone())
    );
}

#[test]
fn live_cbr_edits_are_atomic_and_reset_both_limits() {
    let mut p = AppConfig::default().encode.stream;
    assert_eq!(p.backend, VideoBackend::Auto);
    for kbps in [500, 150_000, 8000, 6000, 4000, 7000] {
        p.set_bitrate_kbps(kbps).unwrap();
        assert_eq!(p.max_bitrate_kbps, Some(kbps));
        assert_eq!(p.vbv_buffer_kbps, Some(kbps));
        assert!(!p.normalize_cbr());
    }
    let saved = p.clone();
    for invalid in [0, 499, 150_001, u32::MAX] {
        assert!(p.set_bitrate_kbps(invalid).is_err());
        assert_eq!(p, saved);
    }
}

#[test]
fn explicit_vbv_survives_reload_but_obeys_the_two_second_ceiling() {
    let mut cfg = AppConfig::default();
    cfg.encode.stream.manual_vbv = true;
    cfg.encode.stream.vbv_buffer_kbps = Some(9600);
    let mut restored: AppConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(restored, cfg);
    let p = &mut restored.encode.stream;
    p.set_bitrate_kbps(5800).unwrap();
    assert_eq!(p.vbv_buffer_kbps, Some(9600));
    p.set_bitrate_kbps(4400).unwrap();
    assert_eq!(p.vbv_buffer_kbps, Some(8800));
    p.manual_vbv = false;
    p.set_bitrate_kbps(4400).unwrap();
    assert_eq!(p.vbv_buffer_kbps, Some(4400));
}

#[test]
fn hardware_names_round_trip_and_vbr_remains_independent() {
    for backend in [
        VideoBackend::Auto,
        VideoBackend::MediaFoundation,
        VideoBackend::Vaapi,
    ] {
        let mut cfg = AppConfig::default();
        let p = &mut cfg.encode.stream;
        p.backend = backend;
        p.rate_control = RateControl::Vbr;
        p.max_bitrate_kbps = Some(12_000);
        p.vbv_buffer_kbps = Some(24_000);
        p.set_bitrate_kbps(4000).unwrap();
        assert_eq!(p.max_bitrate_kbps, Some(12_000));
        assert_eq!(p.vbv_buffer_kbps, Some(24_000));
        cfg.validate().unwrap();
        assert_eq!(
            cfg,
            toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap()
        );
    }
}
