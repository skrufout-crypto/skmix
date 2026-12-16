use super::*;
use skmix_config::{load, SdiOutputTarget, SdiPixelFormat};
use skmix_core::{ColorMatrix, ColorRange, PixelFormat, VideoFormat};

#[test]
fn live_sdi_port_cannot_be_freed_by_an_editor_draft() {
    let mut current = AppConfig::default();
    current.outputs.sdi.enabled = true;
    let mut next = current.clone();
    next.outputs.sdi.enabled = false;
    next.outputs.sdi.target = SdiOutputTarget::AjaCorvid {
        device_index: 1,
        device_serial: None,
        sdi_channel: 2,
        pixel_format: SdiPixelFormat::Uyvy8,
        preroll_frames: 3,
    };
    assert!(matches!(validate_draft(&current, &mut next),
        Err(MediaError::InvalidConfig(reason)) if reason == SDI_LOCKED));
    let mut same_port = current.clone();
    same_port.outputs.sdi.enabled = false;
    validate_draft(&current, &mut same_port).unwrap();
    assert!(same_port.outputs.sdi.enabled);
    current.outputs.sdi.enabled = false;
    validate_draft(&current, &mut next).unwrap();
    assert!(!next.outputs.sdi.enabled);
}

#[test]
fn terminal_output_errors_are_distinct_from_reconnecting_and_stale_failures() {
    let mut cfg = AppConfig::default();
    let id = OutputId::Rtmp1;
    let mut frame = TelemetrySnapshot::new(ChannelId::ALL[0], cfg.project.fps);
    set_enabled(&mut cfg, id, true);
    for status in [
        OutputStatus::Starting,
        OutputStatus::Running,
        OutputStatus::Reconnecting { attempt: 9 },
        OutputStatus::Stopped,
    ] {
        frame.outputs[id.index()].0 = status;
        assert!(!output_failure(&cfg, &frame, false));
    }
    frame.outputs[id.index()].0 = OutputStatus::Error("transport".into());
    assert!(output_failure(&cfg, &frame, false));
    set_enabled(&mut cfg, id, false);
    assert!(!output_failure(&cfg, &frame, false));
    assert!(output_failure(&cfg, &frame, true));
}

#[test]
fn explicit_same_source_apply_retries_lost_inputs_but_renaming_never_restarts() {
    let cfg = AppConfig::default();
    let id = ChannelId::ALL[1];
    let input = &cfg.inputs[id.index()];
    let mut frame = TelemetrySnapshot::new(ChannelId::ALL[0], cfg.project.fps);
    frame.mixer.slates[id.index()] = false;
    for status in [
        InputStatus::Idle,
        InputStatus::SignalLost,
        InputStatus::Reconnecting { attempt: 1 },
        InputStatus::Error("startup failed".into()),
    ] {
        frame.inputs[id.index()].0 = status;
        assert!(needs_start(input, input, inactive(&frame, id)));
        assert!(!needs_start(input, input, false));
    }
    frame.inputs[id.index()].0 = InputStatus::Active {
        format: VideoFormat {
            width: 1920,
            height: 1080,
            source_fps: None,
            pixel_format: PixelFormat::Nv12,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
        },
    };
    assert!(!needs_start(input, input, inactive(&frame, id)));
    frame.mixer.slates[id.index()] = true;
    assert!(needs_start(input, input, inactive(&frame, id)));
    let mut renamed = input.clone();
    renamed.label = "Replay".into();
    assert!(!needs_start(input, &renamed, true));
    renamed.audio_channel_pair = 2;
    assert!(needs_start(input, &renamed, false));
    renamed.source = InputSourceConfig::Disabled;
    assert!(!needs_start(&renamed, &renamed, true));
}

#[test]
fn failed_storage_schedules_retry_until_the_latest_version_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("blocked");
    let file = parent.join("skmix.toml");
    std::fs::write(&parent, b"not a directory").unwrap();
    let mut config = AppConfig::default();
    let now = Instant::now();
    let mut due = Some(now);
    assert!(!persist_session(&config, Some(&file), &mut due));
    assert!(due.unwrap() >= now + Duration::from_secs(1));
    std::fs::remove_file(&parent).unwrap();
    std::fs::create_dir(&parent).unwrap();
    config.inputs[0].label = "Updated".into();
    assert!(persist_session(&config, Some(&file), &mut due));
    assert!(due.is_none());
    assert_eq!(load(&file).unwrap(), config);
}

#[test]
fn full_fifo_rejects_the_entire_mix_and_reverse_delta_undoes_only_an_applied_prefix() {
    let old = AppConfig::default();
    let mut next = old.clone();
    next.audio.inputs[0].muted = true;
    next.audio.inputs[1].gain_db = -6.0;
    next.audio.buses[1].muted = true;
    let commands = audio_delta(&old, &next);
    let (tx, rx) = bounded(commands.len());
    tx.try_send(ControlCommand::Cut(ChannelId::ALL[2])).unwrap();
    assert!(matches!(
        queue_audio(&tx, &old, &next, commands.clone()),
        Err(MediaError::QueueFull)
    ));
    assert_eq!(rx.len(), 1);
    let undo = audio_delta(&next, &old);
    for accepted in 0..=commands.len() {
        let mut partial = old.clone();
        for cmd in commands
            .iter()
            .take(accepted)
            .chain(undo.iter().take(accepted))
        {
            partial.apply_audio_command(cmd);
        }
        assert_eq!(partial, old);
    }
}
