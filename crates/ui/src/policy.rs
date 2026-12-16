use std::time::{Duration, Instant};

use skmix_config::{
    AppConfig, ConfigError, InputChannelConfig, InputSourceConfig as Source,
    SdiOutputTarget as Port,
};
use skmix_core::{ChannelId, ControlCommand, OutputId, OutputStatus};

/// Logical shortcut after layout-dependent keyboard decoding.
#[must_use]
pub fn shortcut(number: u8, editing: bool, repeat: bool, modified: bool) -> Option<ChannelId> {
    if editing || repeat || modified {
        return None;
    }
    ChannelId::new(number.checked_sub(1)?).ok()
}

#[must_use]
pub const fn running(status: &OutputStatus) -> bool {
    matches!(
        status,
        OutputStatus::Starting | OutputStatus::Running | OutputStatus::Reconnecting { .. }
    )
}

#[derive(Default)]
pub struct StopGuard(Option<(OutputId, Instant)>);

impl StopGuard {
    const WINDOW: Duration = Duration::from_millis(2400);

    pub fn clear(&mut self) {
        self.0 = None;
    }

    #[must_use]
    pub fn armed(&self, id: OutputId, now: Instant) -> bool {
        self.0.is_some_and(|(key, when)| {
            key == id && now.saturating_duration_since(when) < Self::WINDOW
        })
    }

    /// The second click must be on the very same output. Switching to
    /// another tile or a new connection cancels the previous intent.
    pub fn click(
        &mut self,
        id: OutputId,
        status: &OutputStatus,
        now: Instant,
    ) -> Option<ControlCommand> {
        self.click_active(id, running(status), now)
    }

    pub(crate) fn click_active(
        &mut self,
        id: OutputId,
        active: bool,
        now: Instant,
    ) -> Option<ControlCommand> {
        if !active {
            self.clear();
            return Some(ControlCommand::StartOutput(id));
        }
        if matches!(id, OutputId::Ndi | OutputId::Hdmi) || self.armed(id, now) {
            self.clear();
            return Some(ControlCommand::StopOutput(id));
        }
        self.0 = Some((id, now));
        None
    }
}

/// Validate against the working session, including output port reservations.
/// A channel change must never commit pending edits from another tab.
///
/// # Errors
/// Returns the complete list of invalid fields in the candidate session.
pub fn replace_input(
    config: &mut AppConfig,
    id: ChannelId,
    input: InputChannelConfig,
) -> Result<(), Vec<ConfigError>> {
    let mut next = config.clone();
    next.inputs[id.index()] = input;
    let errors = form_errors(&next);
    if !errors.is_empty() {
        return Err(errors);
    }
    *config = next;
    Ok(())
}

#[must_use]
pub fn diagnostics(config: &AppConfig) -> Vec<String> {
    form_errors(config)
        .into_iter()
        .map(|error| error.to_string())
        .collect()
}

// An editor starts an unassigned hardware source at this index. It must
// never silently pick the first (potentially busy) connector on the card.
pub(crate) const UNASSIGNED: u32 = u32::MAX;

fn form_errors(config: &AppConfig) -> Vec<ConfigError> {
    let mut errors = config.validate().err().unwrap_or_default();
    for (index, input) in config.inputs.iter().enumerate() {
        let message = match &input.source {
            Source::Png { path } | Source::Mp4Loop { path, .. } if path.as_os_str().is_empty() => {
                "Укажите путь к файлу"
            }
            Source::H264Stream { url, .. } if url.trim().is_empty() => "Укажите адрес потока",
            Source::Ndi { source_name, .. } if source_name.trim().is_empty() => {
                "Выберите или укажите источник NDI"
            }
            Source::CaptureDevice {
                device_name_or_id, ..
            } if device_name_or_id.trim().is_empty() => "Укажите устройство захвата",
            Source::DeckLink {
                device_index: UNASSIGNED,
                ..
            }
            | Source::AjaCorvid {
                device_index: UNASSIGNED,
                ..
            } => "Выберите свободный вход SDI",
            _ => continue,
        };
        errors.push(ConfigError {
            path: format!("inputs[{index}].source"),
            message: message.into(),
        });
    }
    if matches!(
        config.outputs.sdi.target,
        Port::DeckLink {
            device_index: UNASSIGNED,
            ..
        } | Port::AjaCorvid {
            device_index: UNASSIGNED,
            ..
        }
    ) {
        errors.push(ConfigError {
            path: "outputs.sdi.target".into(),
            message: "Выберите свободный выход SDI".into(),
        });
    }
    errors
}
