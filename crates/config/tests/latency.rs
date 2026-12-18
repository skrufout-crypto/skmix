#![forbid(unsafe_code)]
use serde_json::json;
use skmix_config::{
    AppConfig, DitherMode, EncodeConfig, FrameRate, LatencyPreset, RateControl, RecordingMode,
    StreamFpsMode, VideoBackend,
};

#[test]
fn v1_dither_defaults_and_explicit_settings_survive_edits() {
    let default = AppConfig::default();
    let old = toml::to_string(&default).unwrap();
    assert!(!old.contains("_dither"));
    let mut cfg = toml::from_str::<AppConfig>(&old).unwrap();
    assert_eq!(cfg, default);
    assert_eq!(cfg.schema_version, 1);
    assert_eq!(cfg.encode.stream_dither, DitherMode::Off);
    assert_eq!(cfg.encode.record_dither, DitherMode::StaticOrdered);
    cfg.encode.stream_dither = DitherMode::StaticOrdered;
    cfg.encode.record_dither = DitherMode::Off;
    cfg.encode.apply_sports_detail();
    cfg.encode.stream.set_bitrate_kbps(12_000).unwrap();
    assert_eq!(cfg.encode.stream_dither, DitherMode::StaticOrdered);
    assert_eq!(cfg.encode.record_dither, DitherMode::Off);
    let wire = toml::to_string(&cfg).unwrap();
    assert_eq!(cfg, toml::from_str(&wire).unwrap());
    assert!(toml::from_str::<AppConfig>(&wire.replace("StaticOrdered", "Animated")).is_err());
}

#[test]
fn profiles_inherit_only_omitted_latency_settings() {
    for (mode, b, look, aq, preset, multi) in [
        ("Low", 0, 0, 0, "p4", false),
        ("Balanced", 2, 15, 2, "p5", false),
        ("MaxQuality", 3, 32, 3, "p7", true),
        ("SportsDetail", 3, 28, 3, "p7", true),
    ] {
        let obj = json!({
            "latency_preset":mode,
            "stream":{"backend":"Nvenc","rate_control":"Cbr","bitrate_kbps":8000,"keyint_sec":2},
            "recording_mode":{"Independent":{
                "backend":"Nvenc","rate_control":"Cqp","qp":19,"bitrate_kbps":25000,"keyint_sec":2,
                "bframes":0,"lookahead_frames":0,"preset":"p4","multipass":false,"aq_mode":0
            }}
        });
        let config: EncodeConfig = serde_json::from_value(obj).unwrap();
        let s = &config.stream;
        assert_eq!(
            (
                s.bframes,
                s.lookahead_frames,
                s.aq_mode,
                s.preset.as_str(),
                s.multipass
            ),
            (b, look, aq, preset, multi)
        );
        let RecordingMode::Independent(p) = &config.recording_mode else {
            panic!("missing profile")
        };
        assert_eq!(
            (
                p.bframes,
                p.lookahead_frames,
                p.aq_mode,
                p.preset.as_str(),
                p.multipass
            ),
            (0, 0, 0, "p4", false)
        );
        assert_eq!(p.crf, Some(19.0));
        let wire = toml::to_string(&config).unwrap();
        assert_eq!(config, toml::from_str(&wire).unwrap());
    }
}

#[test]
fn v1_sessions_default_to_native_and_only_fast_projects_allow_division() {
    for (project, half) in [
        (FrameRate::Fps25, None),
        (FrameRate::Fps30, None),
        (FrameRate::Fps50, Some(FrameRate::Fps25)),
        (FrameRate::Fps60, Some(FrameRate::Fps30)),
    ] {
        let mut cfg = AppConfig::sports(project);
        let old = toml::to_string(&cfg).unwrap();
        assert!(!old.contains("stream_fps_mode"));
        let legacy = toml::from_str::<AppConfig>(&old).unwrap();
        let native = legacy.encode.stream_fps_mode;
        assert_eq!(native, StreamFpsMode::ProjectNative);
        assert_eq!(native.output_fps(project), project);
        for mode in [
            StreamFpsMode::HalfRateDecimate,
            StreamFpsMode::HalfRateBlend,
        ] {
            cfg.encode.stream_fps_mode = mode;
            let wire = toml::to_string(&cfg).unwrap();
            let loaded = toml::from_str::<AppConfig>(&wire).unwrap();
            assert_eq!(loaded, cfg);
            assert_eq!(loaded.schema_version, 1);
            if let Some(expected) = half {
                loaded.validate().unwrap();
                assert_eq!(mode.output_fps(project), expected);
            } else {
                assert_eq!(
                    loaded.validate().unwrap_err()[0].path,
                    "encode.stream_fps_mode"
                );
            }
        }
    }
}

#[test]
fn legacy_blend_survives_load_edit_save_and_backup_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.toml");
    let mut cfg = AppConfig::sports(FrameRate::Fps50);
    cfg.encode.stream_fps_mode = StreamFpsMode::HalfRateBlend;
    skmix_config::save_atomic(&path, &cfg).unwrap();
    let mut saved = skmix_config::load(&path).unwrap();
    assert_eq!(saved, cfg);
    saved.audio.aac_bitrate_kbps = 256;
    skmix_config::save_atomic(&path, &saved).unwrap();
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains(r#"stream_fps_mode = "HalfRateBlend""#));
    let loaded = skmix_config::load_with_fallback(&path).unwrap();
    assert!(!loaded.used_backup);
    assert_eq!(loaded.config, saved);

    saved.encode.stream_fps_mode = StreamFpsMode::HalfRateDecimate;
    skmix_config::save_atomic(&path, &saved).unwrap();
    assert_eq!(skmix_config::load(&path).unwrap(), saved);
    std::fs::write(&path, "invalid = [").unwrap();
    let recovered = skmix_config::load_with_fallback(&path).unwrap();
    assert!(recovered.used_backup);
    assert_eq!(recovered.config, loaded.config);
}

#[test]
fn sports_detail_keeps_independent_settings_and_explicit_edits() {
    for (backend, preset, multipass) in [
        (VideoBackend::Auto, "p7", true),
        (VideoBackend::Nvenc, "p7", true),
        (VideoBackend::X264, "medium", false),
    ] {
        let mut cfg = AppConfig::default().encode;
        let record = cfg.recording_mode.clone();
        cfg.stream_fps_mode = StreamFpsMode::HalfRateBlend;
        cfg.stream.backend = backend;
        cfg.stream.rate_control = RateControl::Vbr;
        cfg.stream.set_bitrate_kbps(4000).unwrap();
        cfg.stream.keyint_sec = 10;
        cfg.apply_sports_detail();
        assert_eq!(cfg.latency_preset, LatencyPreset::SportsDetail);
        assert_eq!(cfg.recording_mode, record);
        assert_eq!(cfg.stream_fps_mode, StreamFpsMode::HalfRateBlend);
        let p = &mut cfg.stream;
        assert_eq!(p.preset, preset);
        assert_eq!(p.multipass, multipass);
        assert_eq!(p.rate_control, RateControl::Cbr);
        assert_eq!(
            (p.keyint_sec, p.bframes, p.lookahead_frames, p.aq_mode),
            (2, 3, if multipass { 28 } else { 32 }, 3)
        );
        assert_eq!(p.bitrate_kbps, 4000);
        assert_eq!(p.max_bitrate_kbps, Some(4000));
        assert_eq!(p.vbv_buffer_kbps, Some(4000));
        p.multipass = false;
        p.lookahead_frames = 0;
        let toml = toml::to_string(&cfg).unwrap();
        assert_eq!(toml::from_str::<EncodeConfig>(&toml).unwrap(), cfg);
    }
}

#[test]
fn validate_supported_rate_controls_before_native_calls() {
    let mut c = AppConfig::default();
    c.encode.stream.backend = VideoBackend::Amf;
    c.encode.stream.rate_control = RateControl::Cqp;
    for qp in [0.0, 21.0, 51.0] {
        c.encode.stream.crf = Some(qp);
        c.validate().unwrap();
    }
    for qp in [0.5, -1.0, 52.0, f32::NAN] {
        c.encode.stream.crf = Some(qp);
        assert!(c.validate().is_err());
    }
    c.encode.stream.crf = None;
    c.encode.stream.backend = VideoBackend::Qsv;
    assert!(c.validate().is_err());
    c.encode.stream.rate_control = RateControl::Crf;
    assert!(c.validate().is_err());
    c.encode.stream.backend = VideoBackend::X264;
    c.validate().unwrap();
}
