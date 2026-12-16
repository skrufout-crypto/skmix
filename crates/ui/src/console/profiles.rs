//! Separate connection settings from the hot selectors and audio routes.
//! Never format a whole profile, URL, passphrase or stream key for the UI.
use skmix_config::{OutputsConfig, RecordingContainer, SdiOutputTarget};
use skmix_core::{OutputId, OutputStatus};

use crate::running;

/// An SDI reservation survives a driver error until an explicit Stop.
/// Keep the protected stop button accessible even if no frames arrive.
pub(super) fn active(cfg: &OutputsConfig, id: OutputId, status: &OutputStatus) -> bool {
    running(status) || (id == OutputId::Sdi && cfg.sdi.enabled)
}

pub(super) fn set_enabled(cfg: &mut OutputsConfig, id: OutputId, enabled: bool) {
    match id {
        OutputId::Rtmp1 | OutputId::Rtmp2 => cfg.rtmp[id.index()].enabled = enabled,
        OutputId::Recorder => cfg.recording.enabled = enabled,
        OutputId::Srt => cfg.srt.enabled = enabled,
        OutputId::Ndi => cfg.ndi.enabled = enabled,
        OutputId::Sdi => cfg.sdi.enabled = enabled,
        OutputId::Hdmi => cfg.hdmi.enabled = enabled,
    }
}

pub(super) fn capture(live: &mut OutputsConfig, config: &OutputsConfig, id: OutputId) {
    match id {
        OutputId::Rtmp1 | OutputId::Rtmp2 => {
            live.rtmp[id.index()].clone_from(&config.rtmp[id.index()]);
        }
        OutputId::Recorder => live.recording.clone_from(&config.recording),
        OutputId::Srt => live.srt.clone_from(&config.srt),
        OutputId::Ndi => live.ndi.clone_from(&config.ndi),
        OutputId::Sdi => live.sdi.clone_from(&config.sdi),
        // HDMI switches screens and devices in the same event loop.
        OutputId::Hdmi => {}
    }
}

pub(super) fn pending(live: &mut OutputsConfig, config: &OutputsConfig, id: OutputId) -> bool {
    // These controls are always applied independently of the connection.
    live.set_audio_bus(id, config.audio_bus(id));
    set_enabled(live, id, config.enabled(id));
    match id {
        OutputId::Rtmp1 | OutputId::Rtmp2 => live.rtmp[id.index()] != config.rtmp[id.index()],
        OutputId::Recorder => live.recording != config.recording,
        OutputId::Srt => live.srt != config.srt,
        OutputId::Ndi => live.ndi != config.ndi,
        OutputId::Sdi | OutputId::Hdmi => false,
    }
}

pub(super) fn label(config: &OutputsConfig, id: OutputId) -> String {
    match id {
        OutputId::Rtmp1 | OutputId::Rtmp2 => config.rtmp[id.index()].name.clone(),
        OutputId::Recorder => match config.recording.container {
            RecordingContainer::Mkv => "MKV".into(),
            RecordingContainer::FragmentedMp4 => "fMP4".into(),
        },
        OutputId::Srt => format!("{:?} · порт {}", config.srt.mode, config.srt.port),
        OutputId::Ndi => config.ndi.sender_name.clone(),
        OutputId::Sdi => match config.sdi.target {
            SdiOutputTarget::DeckLink { device_index, .. } => {
                format!("DeckLink {}", device_index.saturating_add(1))
            }
            SdiOutputTarget::AjaCorvid {
                device_index,
                sdi_channel,
                ..
            } => format!("AJA {} · CH {sdi_channel}", device_index.saturating_add(1)),
        },
        OutputId::Hdmi => format!("Дисплей #{}", config.hdmi.monitor_index),
    }
}
