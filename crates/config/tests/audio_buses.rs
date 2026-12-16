#![forbid(unsafe_code)]
use skmix_config::{AppConfig, AudioBusId, AudioInputId, AudioSource, ChannelMatrix2x2, OutputId};
use skmix_core::{AudioSourceSelect, ControlCommand as Cmd};

#[test]
fn legacy_toml_and_json_recover_source_levels_and_master_only_outputs() {
    let mut old = AppConfig::default();
    old.audio.gain_db = -7.0;
    old.audio.muted = true;
    for (source, sends) in [
        (AudioSource::Channel(2), [false, false, true, false, false]),
        (
            AudioSource::AudioFollowVideo,
            [true, true, true, true, false],
        ),
        (
            AudioSource::ExternalCpal {
                device_name: "selected".into(),
            },
            [false, false, false, false, true],
        ),
    ] {
        old.audio.source = source;
        let mut wire = serde_json::to_value(&old).unwrap();
        let audio = wire["audio"].as_object_mut().unwrap();
        audio.remove("inputs");
        audio.remove("buses");
        audio.remove("external_device_name");
        let outputs = &mut wire["outputs"];
        for i in [0, 1] {
            outputs["rtmp"][i]
                .as_object_mut()
                .unwrap()
                .remove("audio_bus");
        }
        for name in ["srt", "recording", "ndi", "hdmi", "sdi"] {
            outputs[name].as_object_mut().unwrap().remove("audio_bus");
        }
        let imported: AppConfig = serde_json::from_value(wire).unwrap();
        let original = toml::to_string(&old).unwrap();
        let mut legacy: toml::Value = toml::from_str(&original).unwrap();
        let audio = legacy["audio"].as_table_mut().unwrap();
        audio.remove("inputs");
        audio.remove("buses");
        let legacy = toml::to_string(&legacy).unwrap();
        let raw = legacy
            .lines()
            .filter(|l| !l.starts_with("audio_bus "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(toml::from_str::<AppConfig>(&raw).unwrap(), imported);
        imported.validate().unwrap();
        assert_eq!(imported.audio.inputs.map(|c| c.send_master), sends);
        assert!(imported.audio.inputs.iter().all(|c| !c.send_a && !c.send_b));
        assert_eq!(
            imported.audio.buses[0].gain_db.to_bits(),
            (-7.0_f32).to_bits()
        );
        assert!(imported.audio.buses[0].muted);
        assert!(imported
            .audio
            .buses
            .iter()
            .all(|b| (b.target_lufs + 23.0).abs() < f32::EPSILON));
        assert!(OutputId::ALL
            .iter()
            .all(|&id| imported.outputs.audio_bus(id) == AudioBusId::Master));
        if sends[4] {
            let mut session = imported;
            session.apply_audio_command(&Cmd::SetAudioSource(AudioSourceSelect::AudioFollowVideo));
            session.apply_audio_command(&Cmd::SetAudioSource(AudioSourceSelect::ExternalCpal));
            let updated = toml::to_string(&session).unwrap();
            let saved = toml::from_str::<AppConfig>(&updated).unwrap();
            assert_eq!(
                saved.audio.external_device_name.as_deref(),
                Some("selected")
            );
            assert!(saved.audio.inputs[4].send_master);
        }
    }
}

#[test]
fn routing_session_roundtrip_and_command_aliases() {
    let mut session = AppConfig::default();
    let input = AudioInputId::ALL[1];
    let bus = AudioBusId::BusB;
    for command in [
        Cmd::SetInputBusSend(input, bus, true),
        Cmd::SetInputChannelMatrix(input, ChannelMatrix2x2::MONO_L),
        Cmd::SetAudioSource(AudioSourceSelect::Channel(skmix_core::ChannelId::ALL[1])),
        Cmd::SetInputGainDb(input, 6.0),
        Cmd::SetBusMute(bus, true),
        Cmd::SetAudioGainDb(-9.0),
        Cmd::SetBusMute(AudioBusId::Master, true),
    ] {
        session.apply_audio_command(&command);
    }
    session.audio.external_device_name = Some("Mic 3".into());
    session.audio.buses[1].target_lufs = -14.0;
    for id in OutputId::ALL {
        session.apply_audio_command(&Cmd::SetOutputAudioBus(id, bus));
        assert_eq!(session.outputs.audio_bus(id), bus);
    }
    assert!(session.audio.inputs[1].send_b && session.audio.inputs[1].send_master);
    assert!(!session.audio.inputs[0].send_master);
    assert!(session.audio.muted && session.audio.buses[0].muted);
    assert_eq!(
        session.audio.gain_db.to_bits(),
        session.audio.buses[0].gain_db.to_bits()
    );
    session.validate().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("buses.toml");
    skmix_config::save_atomic(&path, &AppConfig::default()).unwrap();
    skmix_config::save_atomic(&path, &session).unwrap();
    assert_eq!(skmix_config::load(&path).unwrap(), session);
    assert!(dir.path().join("buses.toml.bak").is_file());
    let broken = toml::to_string(&session).unwrap().replace("BusB", "BusC");
    assert!(toml::from_str::<AppConfig>(&broken).is_err());
    session.audio.inputs[4].gain_db = 13.0;
    session.audio.buses[2].gain_db = f32::NAN;
    session.audio.buses[1].target_lufs = -36.01;
    assert_eq!(session.validate().unwrap_err().len(), 3);
}
