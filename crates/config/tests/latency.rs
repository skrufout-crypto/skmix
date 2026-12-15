#![forbid(unsafe_code)]
use serde_json::json;
use skmix_config::{AppConfig, EncodeConfig, RateControl, RecordingMode, VideoBackend};

#[test]
fn profiles_inherit_only_omitted_latency_settings() {
    for (mode, b, look, aq, preset, multi) in [
        ("Low", 0, 0, 0, "p4", false),
        ("Balanced", 2, 15, 2, "p5", false),
        ("MaxQuality", 3, 32, 3, "p7", true),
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
