use skmix_config::{
    AppConfig, AudioSource, CapturePixelPref, DeckLinkDuplex, FrameRate, InputSourceConfig,
    LatencyPreset, OutputId, RateControl, RecordingContainer, RecordingMode, SdiOutputTarget,
    SdiPixelFormat, SecretString, SrtMode, VideoBackend, SCHEMA_VERSION,
};

fn srt(secret: &str, port: u16) -> InputSourceConfig {
    InputSourceConfig::Srt {
        mode: SrtMode::Listener,
        address: "0.0.0.0".into(),
        port,
        latency_ms: 120,
        passphrase: Some(secret.into()),
        stream_id: Some("camera".into()),
    }
}

fn decklink(index: u32, persistent_id: Option<i64>) -> InputSourceConfig {
    InputSourceConfig::DeckLink {
        device_index: index,
        device_persistent_id: persistent_id,
        duplex_mode: DeckLinkDuplex::Half,
        pixel_format: SdiPixelFormat::V210,
    }
}

fn aja(index: u32, serial: Option<&str>, channel: u8) -> InputSourceConfig {
    InputSourceConfig::AjaCorvid {
        device_index: index,
        device_serial: serial.map(str::to_owned),
        sdi_channel: channel,
        multi_format: true,
        pixel_format: SdiPixelFormat::Uyvy8,
    }
}

fn aja_target(index: u32, serial: Option<&str>, channel: u8, preroll: u8) -> SdiOutputTarget {
    SdiOutputTarget::AjaCorvid {
        device_index: index,
        device_serial: serial.map(str::to_owned),
        sdi_channel: channel,
        pixel_format: SdiPixelFormat::V210,
        preroll_frames: preroll,
    }
}

fn round_trip(config: &AppConfig) {
    config.validate().unwrap();
    let toml = toml::to_string_pretty(config).unwrap();
    let json = serde_json::to_string(config).unwrap();
    assert_eq!(toml::from_str::<AppConfig>(&toml).unwrap(), *config);
    assert_eq!(serde_json::from_str::<AppConfig>(&json).unwrap(), *config);
}

fn error_paths(config: &AppConfig) -> Vec<String> {
    config
        .validate()
        .unwrap_err()
        .into_iter()
        .map(|error| error.path)
        .collect()
}

#[test]
fn sports_defaults_are_offline_and_match_project_rate() {
    assert_eq!(AppConfig::default(), AppConfig::sports(FrameRate::Fps50));
    for fps in FrameRate::ALL {
        let config = AppConfig::sports(fps);
        assert_eq!(config.schema_version, SCHEMA_VERSION);
        assert_eq!(config.project.signal_lost_timeout_ms, 500);
        assert_eq!(config.audio.aac_bitrate_kbps, 256);
        assert_eq!(config.outputs.recording.min_free_space_mb, 500);
        assert_eq!(config.encode.latency_preset, LatencyPreset::MaxQuality);
        assert!(matches!(
            &config.encode.recording_mode,
            RecordingMode::Independent(p) if p.bitrate_kbps == 25_000
        ));
        assert!(OutputId::ALL
            .into_iter()
            .all(|id| !config.outputs.enabled(id)));
        for input in &config.inputs {
            assert!(matches!(
                input.source,
                InputSourceConfig::TestPattern { width: 1920, height: 1080, fps: rate, .. }
                    if rate == fps.fps_num()
            ));
        }
        round_trip(&config);
    }
}

#[test]
fn toml_and_json_round_trip_every_source_variant() {
    let mut config = AppConfig::default();
    config.project.slate_image_path = Some("assets/заставка.png".into());
    for source in [
        InputSourceConfig::Disabled,
        InputSourceConfig::Png {
            path: "assets/logo.png".into(),
        },
        InputSourceConfig::Mp4Loop {
            path: "loop.mp4".into(),
            hw_decode: true,
        },
        InputSourceConfig::H264Stream {
            url: "udp://127.0.0.1:1234".into(),
            rw_timeout_ms: 4000,
            hw_decode: false,
        },
        InputSourceConfig::Ndi {
            source_name: "Camera 1".into(),
            allow_low_bandwidth: true,
        },
        srt("0123456789", 9000),
        decklink(1, Some(-42)),
        aja(1, Some("A012"), 8),
        InputSourceConfig::CaptureDevice {
            device_name_or_id: "AJA U-TAP".into(),
            audio_device_name: Some("USB Audio".into()),
            preferred_format: CapturePixelPref::Yuy2,
            width: 1280,
            height: 720,
            fps: 30,
        },
    ] {
        config.inputs[0].source = source;
        round_trip(&config);
    }
}

#[test]
fn alternative_audio_encoding_and_output_modes_round_trip() {
    let mut config = AppConfig::default();
    config.audio.source = AudioSource::Channel(3);
    config.encode.recording_mode = RecordingMode::SameAsStream;
    config.encode.stream.backend = VideoBackend::Nvenc;
    config.encode.stream.rate_control = RateControl::Vbr;
    config.outputs.recording.container = RecordingContainer::FragmentedMp4;
    config.outputs.sdi.target = aja_target(0, Some("A44"), 4, 5);
    config.outputs.sdi.enabled = true;
    config.outputs.rtmp[1].enabled = true;
    assert!(config.outputs.enabled(OutputId::Rtmp2));
    assert!(config.outputs.enabled(OutputId::Sdi));
    assert!(!config.outputs.enabled(OutputId::Rtmp1));
    round_trip(&config);
    config.audio.source = AudioSource::ExternalCpal {
        device_name: "Line In".into(),
    };
    config.encode.stream.backend = VideoBackend::X264;
    config.encode.stream.rate_control = RateControl::Crf;
    config.encode.stream.crf = Some(18.5);
    round_trip(&config);
}

#[test]
fn rejects_unknown_fields_and_incorrect_array_lengths() {
    let original = serde_json::to_value(AppConfig::default()).unwrap();
    let mut value = original.clone();
    value["project"]["widht"] = 1920.into();
    assert!(serde_json::from_value::<AppConfig>(value).is_err());
    let mut inputs = original.clone();
    inputs["inputs"].as_array_mut().unwrap().pop();
    assert!(serde_json::from_value::<AppConfig>(inputs).is_err());
    let mut outputs = original;
    outputs["outputs"]["rtmp"].as_array_mut().unwrap().pop();
    assert!(serde_json::from_value::<AppConfig>(outputs).is_err());
}

#[test]
fn debug_hides_rtmp_and_both_srt_secrets_while_serialization_preserves_them() {
    let mut config = AppConfig::default();
    let key = "SECRET_TEST_KEY_123";
    let input = "secret-pass-input";
    let output = "secret-pass-output";
    config.outputs.rtmp[0].stream_key = SecretString::new(key);
    config.outputs.srt.passphrase = Some(output.into());
    config.inputs[0].source = srt(input, 1234);
    let debug = format!("{config:#?}");
    for secret in [key, input, output] {
        assert!(!debug.contains(secret));
    }
    assert_eq!(debug.matches("[REDACTED]").count(), 4);
    assert_eq!(config.outputs.rtmp[0].stream_key.expose_secret(), key);
    round_trip(&config);
}

#[test]
fn diagnostics_do_not_echo_malformed_urls_or_passphrases() {
    let mut config = AppConfig::default();
    config.outputs.srt.passphrase = Some("private".into());
    config.outputs.rtmp[0].url = "bad://private".into();
    for error in config.validate().unwrap_err() {
        assert!(!format!("{error} {error:?}").contains("private"));
    }
}

#[test]
fn collects_all_independent_project_audio_and_input_errors() {
    let mut config = AppConfig::sports(FrameRate::Fps60);
    config.schema_version = 2;
    config.project.width = 1280;
    config.project.height = 720;
    config.inputs[2].audio_channel_pair = 8;
    config.audio.source = AudioSource::Channel(4);
    config.audio.gain_db = f32::NAN;
    config.audio.aac_bitrate_kbps = 321;
    assert_eq!(
        error_paths(&config),
        [
            "schema_version",
            "project.width",
            "project.height",
            "inputs[2].audio_channel_pair",
            "audio.source",
            "audio.gain_db",
            "audio.aac_bitrate_kbps",
        ]
    );
}

#[test]
fn audio_limits_are_inclusive() {
    let mut config = AppConfig::default();
    for (channel, pair, gain, bitrate) in [(0, 0, -60.0, 128), (3, 7, 12.0, 320)] {
        config.audio.source = AudioSource::Channel(channel);
        config.inputs[0].audio_channel_pair = pair;
        config.audio.gain_db = gain;
        config.audio.aac_bitrate_kbps = bitrate;
        config.validate().unwrap();
    }
    for gain in [-60.1, 12.1, f32::INFINITY] {
        config.audio.gain_db = gain;
        assert_eq!(error_paths(&config), ["audio.gain_db"]);
    }
}

#[test]
fn rejects_invalid_rate_limits_in_both_profiles() {
    let mut config = AppConfig::default();
    config.encode.stream.bitrate_kbps = 499;
    config.encode.stream.max_bitrate_kbps = Some(150_001);
    config.encode.stream.vbv_buffer_kbps = Some(0);
    config.encode.stream.keyint_sec = 0;
    config.encode.stream.bframes = 5;
    config.encode.stream.lookahead_frames = 61;
    config.encode.recording_mode = RecordingMode::Independent(config.encode.stream.clone());
    let errors = error_paths(&config);
    assert_eq!(errors.len(), 12);
    for prefix in ["encode.stream.", "encode.recording_mode.Independent."] {
        assert_eq!(errors.iter().filter(|p| p.starts_with(prefix)).count(), 6);
    }
}

#[test]
fn accepts_encoding_boundaries() {
    let mut config = AppConfig::default();
    for (bitrate, keyint, bframes, lookahead) in [(500, 1, 0, 0), (150_000, 10, 4, 60)] {
        let profile = &mut config.encode.stream;
        profile.bitrate_kbps = bitrate;
        profile.max_bitrate_kbps = Some(bitrate);
        profile.vbv_buffer_kbps = Some(bitrate);
        profile.keyint_sec = keyint;
        profile.bframes = bframes;
        profile.lookahead_frames = lookahead;
        config.validate().unwrap();
    }
}

#[test]
fn srt_rejects_short_and_long_passphrases() {
    let mut config = AppConfig::default();
    for length in [0, 9, 80] {
        let secret = "s".repeat(length);
        config.inputs[0].source = srt(&secret, 1);
        config.outputs.srt.passphrase = Some(secret.into());
        assert_eq!(
            error_paths(&config),
            ["inputs[0].source.passphrase", "outputs.srt.passphrase"]
        );
    }
}

#[test]
fn srt_accepts_both_character_boundaries_and_maximum_port() {
    let mut config = AppConfig::default();
    config.inputs[0].source = srt(&"ж".repeat(10), 1);
    config.outputs.srt.passphrase = Some("s".repeat(79).into());
    config.outputs.srt.port = u16::MAX;
    round_trip(&config);
}

#[test]
fn srt_rejects_zero_port_on_inputs_and_outputs() {
    let mut config = AppConfig::default();
    config.inputs[1].source = srt("0123456789", 0);
    config.outputs.srt.port = 0;
    assert_eq!(
        error_paths(&config),
        ["inputs[1].source.port", "outputs.srt.port"]
    );
}

#[test]
fn validates_rtmp_and_rtmps_endpoints_even_when_disabled() {
    let mut config = AppConfig::default();
    for url in [
        "http://host/live",
        "rtmp://",
        "rtmp:///live",
        "rtmp://missing host",
        "rtmps://host:65536/app",
        "rtmps://host:0",
        "rtmp://[bad]/app",
    ] {
        config.outputs.rtmp[1].url = url.into();
        assert_eq!(error_paths(&config), ["outputs.rtmp[1].url"]);
    }
    for url in [
        "rtmp://host:1935/app",
        "rtmps://[::1]:443/live",
        "rtmps://host.example/live",
    ] {
        config.outputs.rtmp[1].url = url.into();
        config.validate().unwrap();
    }
}

#[test]
fn decklink_input_conflicts_by_index_or_persistent_id() {
    let mut config = AppConfig::default();
    config.inputs[0].source = decklink(0, Some(99));
    for other in [decklink(0, None), decklink(3, Some(99))] {
        config.inputs[2].source = other;
        let errors = config.validate().unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, "inputs[2].source");
        assert!(errors[0].message.contains("DeckLink"));
    }
}

#[test]
fn decklink_output_reserves_only_an_enabled_subdevice() {
    let mut config = AppConfig::default();
    config.inputs[0].source = decklink(1, Some(99));
    for (index, id) in [(1, None), (3, Some(99))] {
        config.outputs.sdi.target = SdiOutputTarget::DeckLink {
            device_index: index,
            device_persistent_id: id,
            duplex_mode: DeckLinkDuplex::Full,
            pixel_format: SdiPixelFormat::V210,
            preroll_frames: 2,
        };
        config.outputs.sdi.enabled = false;
        config.validate().unwrap();
        config.outputs.sdi.enabled = true;
        assert_eq!(error_paths(&config), ["outputs.sdi.target"]);
    }
}

#[test]
fn aja_inputs_conflict_by_index_or_serial_on_the_same_channel() {
    let mut config = AppConfig::default();
    config.inputs[1].source = aja(0, Some("A44"), 1);
    for other in [aja(0, None, 1), aja(1, Some("A44"), 1)] {
        config.inputs[2].source = other;
        assert_eq!(error_paths(&config), ["inputs[2].source"]);
    }
}

#[test]
fn aja_input_output_conflicts_and_rtmp_failure_report_together() {
    let mut config = AppConfig::default();
    config.inputs[0].source = aja(0, Some("A88"), 8);
    config.outputs.sdi.enabled = true;
    config.outputs.rtmp[0].url = "https://not-rtmp".into();
    for target in [aja_target(0, None, 8, 3), aja_target(2, Some("A88"), 8, 3)] {
        config.outputs.sdi.target = target;
        let errors = config.validate().unwrap_err();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].path, "outputs.rtmp[0].url");
        assert_eq!(errors[1].path, "outputs.sdi.target");
        assert!(errors[1].message.contains("AjaCorvid channel 8"));
        assert!(errors[1].message.contains("inputs[0].source"));
    }
}

#[test]
fn same_board_different_channels_and_absent_ids_are_distinct() {
    let mut config = AppConfig::default();
    config.inputs[0].source = aja(0, Some("A44"), 1);
    config.inputs[1].source = aja(0, Some("A44"), 2);
    config.inputs[2].source = decklink(0, None);
    config.inputs[3].source = decklink(1, None);
    config.outputs.sdi.enabled = true;
    config.outputs.sdi.target = aja_target(0, Some("A44"), 3, 3);
    config.validate().unwrap();
    config.inputs[0].source = aja(0, None, 1);
    config.inputs[1].source = aja(1, None, 1);
    config.validate().unwrap();
}

#[test]
fn every_duplicate_pair_is_reported() {
    let mut config = AppConfig::default();
    for input in &mut config.inputs {
        input.source = decklink(0, None);
    }
    config.outputs.sdi.enabled = true;
    // Five assignments to one subdevice produce ten different collisions.
    assert_eq!(config.validate().unwrap_err().len(), 10);
}

#[test]
fn aja_channel_and_output_preroll_limits_apply_before_enabling_hardware() {
    let mut config = AppConfig::default();
    for (channel, preroll) in [(0, 1), (9, 6)] {
        config.inputs[0].source = aja(0, None, channel);
        config.outputs.sdi.target = aja_target(1, None, channel, preroll);
        assert_eq!(
            error_paths(&config),
            [
                "inputs[0].source.sdi_channel",
                "outputs.sdi.target.preroll_frames",
                "outputs.sdi.target.sdi_channel",
            ]
        );
    }
}
