use cpal::traits::{DeviceTrait, HostTrait};
use parking_lot::Mutex;
use skmix_config::AppConfig;
use skmix_core::MediaError;
use std::{
    sync::{atomic::Ordering, Arc},
    thread::{self, JoinHandle},
};
use ui::{Action, Devices, Frame, Host};

use crate::{
    controller::{Panel, Port, WindowStats},
    AppController, Launch, Request, Shutdown,
};

pub(crate) fn discover(
    state: Arc<Mutex<Panel>>,
    refresh: bool,
) -> Result<JoinHandle<()>, MediaError> {
    Ok(thread::Builder::new()
        .name("skmix-discovery".into())
        .spawn(move || {
            let mut found = Devices {
                encoders: if refresh {
                    encode::refresh_available_encoders()
                } else {
                    encode::probe_available_encoders()
                },
                ..Devices::default()
            };
            let audio = cpal::default_host();
            if let Ok(devices) = audio.input_devices() {
                found.audio_in = devices.filter_map(|d| d.name().ok()).collect();
            }
            if let Ok(devices) = audio.output_devices() {
                found.audio_out = devices.filter_map(|d| d.name().ok()).collect();
            }
            #[cfg(feature = "decklink")]
            if let Ok(cards) = inputs::DeckLinkInput::enumerate() {
                found.decklink = cards
                    .into_iter()
                    .filter(|d| !d.mock)
                    .map(|d| {
                        (
                            d.name,
                            d.index,
                            Some(d.persistent_id),
                            d.inactive || d.busy != Some(0),
                        )
                    })
                    .collect();
            }
            #[cfg(feature = "aja-ntv2")]
            if let Ok(cards) = inputs::AjaCorvidInput::enumerate() {
                found.aja = cards
                    .into_iter()
                    .filter(|d| !d.mock && !d.inactive)
                    .map(|d| {
                        (
                            d.name,
                            d.index,
                            (!d.serial.is_empty()).then_some(d.serial),
                            u8::try_from(d.channels).unwrap_or(8),
                        )
                    })
                    .collect();
            }
            #[cfg(feature = "capture")]
            if let Ok(list) = inputs::capture::enumerate() {
                found.capture = list.into_iter().map(|d| (d.name, d.id)).collect();
            }
            #[cfg(feature = "ndi")]
            if let Ok(mut finder) = inputs::NdiFinder::new() {
                for _ in 0..5 {
                    if let Ok(list) = finder.sources(std::time::Duration::from_millis(250)) {
                        found.ndi = list;
                    }
                }
            }
            state.lock().devices = Some(found);
        })?)
}

struct WindowHost {
    port: Port,
    retry: bool,
    #[cfg(feature = "lab")]
    plan: crate::rehearsal::Plan,
}
impl Host for WindowHost {
    fn poll(&mut self, frame: &mut Frame) {
        if let Some(mut view) = self.port.state.try_lock() {
            view.window = WindowStats {
                max_gap_us: frame.cadence.max_us,
                resize_max_us: frame.cadence.resize_max_us,
                resize_intervals: frame.cadence.resize_intervals,
                resize_over_25ms: frame.cadence.resize_over_25ms,
                frames: frame.gui_frames,
                fps: frame.gui_fps,
                minimized: frame.gui_minimized,
                hdmi: frame.hdmi_active,
                presents: frame.hdmi_frames,
            };
            frame.snapshot.clone_from(&view.snapshot);
            frame.sdi_depth = view.depth;
            if let Some(d) = view.devices.take() {
                frame.devices = d;
            }
            if let Some(notice) = view.notice.take() {
                frame.notice = Some(notice.into());
            }
            if let Some(next) = view.restored.take() {
                frame.restored = Some(next);
            }
        }
        if let Some(mut latest) = self.port.views.try_lock() {
            if let Some(views) = latest.take() {
                frame.gpu = Some(views);
            }
        }
        // A queue-full event means the optimistic UI state is no longer
        // authoritative. Request a snapshot in FIFO order after pending
        // commands, retrying only the snapshot (never an operator action).
        if self.retry && self.port.send(Request::Restore).is_ok() {
            self.retry = false;
        }
        frame.close |= self.port.quit.load(Ordering::Acquire);
        #[cfg(feature = "lab")]
        self.plan.poll(&self.port, frame);
    }
    fn send(&mut self, action: Action) {
        let command = match action {
            Action::Control(c) => Request::Control(c),
            Action::ApplyInput(id, input) => Request::ApplyInput(id, input),
            Action::Apply(cfg) => Request::Apply(cfg),
            Action::Refresh => Request::Discover,
            Action::Rescan => Request::Rescan,
            Action::Hdmi(feed) => Request::Hdmi(feed),
        };
        self.retry |= self.port.send(command).is_err();
    }
}

/// Run the UI and secondary HDMI surface on the calling thread. Always join
/// the control plane, including when a surface cannot be created.
/// # Errors
/// Returns a startup, rendering or finalization failure.
pub fn run_gui(
    config: AppConfig,
    options: Launch,
    #[cfg(feature = "lab")] rehearsal: Option<crate::Scenario>,
) -> Result<Shutdown, MediaError> {
    #[cfg(feature = "lab")]
    let plan = crate::rehearsal::Plan::new(rehearsal, &config);
    let controller = AppController::start(config.clone(), options)?;
    let host = WindowHost {
        port: controller.port.clone(),
        retry: false,
        #[cfg(feature = "lab")]
        plan,
    };
    let rendered = ui::run(config, host);
    controller.request_stop();
    let stopped = controller.wait();
    rendered.map_err(|_| MediaError::DeviceUnavailable)?;
    stopped
}
