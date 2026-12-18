use egui::{vec2, Context, Event, FullOutput, Key, Modifiers, Pos2, RawInput, Rect, Shape};
use skmix_config::{AppConfig, InputSourceConfig};
use skmix_core::{AudioBusId, ChannelId, ControlCommand, OutputId, OutputStatus};

use super::{devices, Console, Frame, Tab};
use crate::{Action, Devices};

#[test]
fn confirmed_rate_updates_an_open_draft_without_erasing_operator_edits() {
    let mut operator = Console::new(AppConfig::default());
    operator.settings(true);
    let editor = operator.settings.as_mut().unwrap();
    editor.draft.audio.aac_bitrate_kbps = 320;
    let mut accepted = operator.config.clone();
    accepted.encode.stream.set_bitrate_kbps(4400).unwrap();
    operator.restore(accepted);
    let editor = operator.settings.as_mut().unwrap();
    assert_eq!(editor.draft.encode.stream.bitrate_kbps, 4400);
    assert_eq!(editor.draft.audio.aac_bitrate_kbps, 320);
    editor.draft.encode.stream.set_bitrate_kbps(5200).unwrap();
    operator.restore(operator.config.clone());
    let editor = operator.settings.as_ref().unwrap();
    assert_eq!(editor.draft.encode.stream.bitrate_kbps, 5200);
}

fn frame(ctx: &Context, operator: &mut Console, key: Option<Key>) -> FullOutput {
    let events = key.map_or_else(Vec::new, |key| {
        [true, false]
            .map(|pressed| Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            })
            .to_vec()
    });
    let current = Frame::new(&operator.config);
    ctx.run(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1700., 925.))),
            events,
            ..RawInput::default()
        },
        |ctx| operator.draw(ctx, &current),
    )
}

#[test]
fn five_gpu_views_and_all_shortcuts_in_the_real_dashboard() {
    let ctx = Context::default();
    Console::style(&ctx);
    let mut operator = Console::new(AppConfig::default());
    for keys in [
        [Key::Num1, Key::Num2, Key::Num3, Key::Num4],
        [Key::F1, Key::F2, Key::F3, Key::F4],
    ] {
        for (key, id) in keys.into_iter().zip(ChannelId::ALL) {
            let paint = frame(&ctx, &mut operator, Some(key));
            assert!(
                matches!(operator.actions.as_slice(), [Action::Control(ControlCommand::Cut(channel))] if *channel==id)
            );
            operator.actions.clear();
            let clipped: Vec<_> = paint
                .shapes
                .iter()
                .filter_map(|s| {
                    if let Shape::Text(text) = &s.shape {
                        if text.galley.rect.width() > s.clip_rect.width() + 0.5 {
                            return Some((
                                text.galley.text(),
                                text.galley.rect.width(),
                                s.clip_rect.width(),
                            ));
                        }
                    }
                    None
                })
                .collect();
            assert!(clipped.is_empty(), "{clipped:?}");
            let views: Vec<_> = paint
                .shapes
                .iter()
                .filter_map(|s| {
                    if let Shape::Callback(cb) = &s.shape {
                        Some(cb.rect)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(views.len(), 5);
            for (i, view) in views.iter().enumerate() {
                assert!((view.width() / view.height() - 16. / 9.).abs() < 0.001);
                assert!(views[..i].iter().all(|other| !other.intersects(*view)));
            }
        }
    }
}

#[test]
fn editor_and_matrix_block_shortcuts_and_keep_credentials_masked() {
    let ctx = Context::default();
    Console::style(&ctx);
    let mut config = AppConfig::default();
    let secret = "operator-test-password";
    config.outputs.rtmp[0].stream_key = secret.into();
    config.outputs.srt.passphrase = Some(secret.into());
    let mut operator = Console::new(config);
    operator.settings(true);
    assert!(matches!(operator.actions.pop(), Some(Action::Refresh)));
    let paint = |operator: &mut Console| {
        let output = frame(&ctx, operator, Some(Key::Num3));
        assert!(operator.actions.is_empty());
        for command in output.shapes {
            if let Shape::Text(text) = command.shape {
                assert!(!text.galley.text().contains(secret));
            }
        }
    };
    for source in devices::sources(50) {
        operator.settings.as_mut().unwrap().draft.inputs[0].source = source;
        paint(&mut operator);
    }
    operator.settings.as_mut().unwrap().tab = Tab::Quality;
    paint(&mut operator);
    for id in OutputId::ALL {
        let editor = operator.settings.as_mut().unwrap();
        editor.tab = Tab::Outputs;
        editor.output = id;
        paint(&mut operator);
    }
    operator.settings(false);
    for i in 0..5 {
        operator.matrix = Some(i);
        paint(&mut operator);
    }
}

#[test]
fn refresh_does_not_replace_a_source_with_a_busy_device() {
    let mut operator = Console::new(AppConfig::default());
    let devices = Devices {
        decklink: vec![
            ("Busy".into(), 2, None, true),
            ("SDI 4".into(), 3, Some(1234), false),
        ],
        ..Devices::default()
    };
    let channel = ChannelId::ALL[2];
    operator.select_decklink(channel, 2, &devices);
    assert!(operator.actions.is_empty());
    operator.select_decklink(channel, 3, &devices);
    assert!(
        matches!(operator.actions.pop(), Some(Action::ApplyInput(id,input)) if id==channel && matches!(input.source, InputSourceConfig::DeckLink{device_index:3, device_persistent_id:Some(1234),..}))
    );
}

#[test]
fn modal_apply_validates_and_only_submits_the_selected_channel() {
    let ctx = Context::default();
    Console::style(&ctx);
    let mut operator = Console::new(AppConfig::default());
    operator.settings(true);
    operator.actions.clear();
    let expected = operator.config.clone();
    let draft = &mut operator.settings.as_mut().unwrap().draft;
    draft.inputs[0].label = "Uncommitted".into();
    draft.audio.aac_bitrate_kbps = 320;
    let id = ChannelId::ALL[1];
    let mut input = expected.inputs[1].clone();
    input.source = devices::sources(50)[7].clone();
    operator.rehearse_input(id, input.clone());
    let _ = frame(&ctx, &mut operator, None);
    assert!(operator.actions.is_empty());
    assert_eq!(operator.config, expected);
    input.source = devices::sources(50)[1].clone();
    operator.rehearse_input(id, input.clone());
    let _ = frame(&ctx, &mut operator, None);
    assert!(
        matches!(operator.actions.as_slice(),[Action::ApplyInput(channel,value)] if *channel==id && *value==input)
    );
    let mut updated = expected;
    updated.inputs[1] = input;
    assert_eq!(operator.config, updated);
}

#[test]
fn reserved_sdi_keeps_hot_routing_and_a_protected_stop_after_driver_failure() {
    let id = OutputId::Sdi;
    let mut cfg = AppConfig::default();
    cfg.outputs.sdi.enabled = true;
    let mut operator = Console::new(cfg);
    let mut view = Frame::new(&operator.config);
    let failed = OutputStatus::Error("unavailable".into());
    view.snapshot.outputs[id.index()].0 = failed.clone();
    operator.settings(true);
    let editor = operator.settings.as_ref().unwrap();
    assert!(editor.sdi_locked(&view));
    operator.settings(false);
    operator.actions.clear();
    operator.control(ControlCommand::SetOutputAudioBus(id, AudioBusId::BusB));
    assert_eq!(operator.config.outputs.audio_bus(id), AudioBusId::BusB);
    assert_eq!(
        operator.config.outputs.sdi.target,
        operator.started.sdi.target
    );
    operator.actions.clear();
    operator.output(id, &failed);
    assert!(operator.actions.is_empty());
    operator.output(id, &failed);
    assert!(matches!(
        operator.actions.as_slice(),
        [Action::Control(ControlCommand::StopOutput(OutputId::Sdi))]
    ));
    assert!(!operator.config.outputs.sdi.enabled);
    operator.settings(true);
    let editor = operator.settings.as_ref().unwrap();
    assert!(!editor.sdi_locked(&view));
    view.snapshot.outputs[id.index()].0 = OutputStatus::Running;
    assert!(editor.sdi_locked(&view));
}
