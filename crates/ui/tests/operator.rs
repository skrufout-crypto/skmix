#![forbid(unsafe_code)]
use std::time::{Duration, Instant};

use skmix_config::{AppConfig, DeckLinkDuplex, InputSourceConfig, SdiPixelFormat};
use skmix_core::{ChannelId, ControlCommand, OutputId, OutputStatus};
use ui::{diagnostics, replace_input, shortcut, StopGuard};

#[test]
fn no_shortcuts_while_typing_or_repeating() {
    for number in 1..=4 {
        assert_eq!(
            shortcut(number, false, false, false),
            Some(ChannelId::ALL[usize::from(number - 1)])
        );
        assert_eq!(shortcut(number, true, false, false), None);
        assert_eq!(shortcut(number, false, true, false), None);
        assert_eq!(shortcut(number, false, false, true), None);
    }
    assert!(shortcut(0, false, false, false).is_none());
    assert!(shortcut(5, false, false, false).is_none());
}

#[test]
fn one_click_starts_but_stopping_needs_same_tile_inside_confirmation_window() {
    let mut guard = StopGuard::default();
    let now = Instant::now();
    for id in OutputId::ALL {
        assert!(
            matches!(guard.click(id, &OutputStatus::Stopped, now), Some(ControlCommand::StartOutput(key)) if key == id)
        );
        if !matches!(id, OutputId::Ndi | OutputId::Hdmi) {
            assert!(guard.click(id, &OutputStatus::Running, now).is_none());
            assert!(guard.armed(id, now));
            assert!(guard
                .click(
                    id,
                    &OutputStatus::Reconnecting { attempt: 1 },
                    now + Duration::from_secs(3)
                )
                .is_none());
        }
        assert!(
            matches!(guard.click(id, &OutputStatus::Running, now + Duration::from_millis(3400)), Some(ControlCommand::StopOutput(key)) if key == id)
        );
        assert!(!guard.armed(id, now));
    }
    for id in [OutputId::Rtmp1, OutputId::Rtmp2, OutputId::Rtmp1] {
        assert!(guard.click(id, &OutputStatus::Running, now).is_none());
    }
}

#[test]
fn port_conflict_is_transactional_and_form_diagnostics_do_not_echo_keys() {
    let mut session = AppConfig::default();
    session.outputs.sdi.enabled = true;
    let original = session.clone();
    let mut input = session.inputs[1].clone();
    input.source = InputSourceConfig::DeckLink {
        device_index: 0,
        device_persistent_id: None,
        duplex_mode: DeckLinkDuplex::Half,
        pixel_format: SdiPixelFormat::Uyvy8,
    };
    assert!(replace_input(&mut session, ChannelId::ALL[1], input).is_err());
    assert_eq!(session, original);
    session.outputs.srt.passphrase = Some("private".into());
    let errors = diagnostics(&session).join(" ");
    assert!(errors.contains("passphrase") && !errors.contains("private"));
}
