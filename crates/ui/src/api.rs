use mixer::GpuViews;
use outputs::hdmi_out::HdmiFeed;
use skmix_config::{AppConfig, InputChannelConfig, VideoBackend};
use skmix_core::{ChannelId, ControlCommand, TelemetrySnapshot};

/// Complete results produced off the window thread by a single refresh.
#[derive(Clone, Default)]
pub struct Devices {
    pub ndi: Vec<String>,
    /// (display name, stable id)
    pub capture: Vec<(String, String)>,
    pub audio_in: Vec<String>,
    pub audio_out: Vec<String>,
    /// (display name, SDK index, persistent id, busy or unavailable)
    pub decklink: Vec<(String, u32, Option<i64>, bool)>,
    /// (display name, SDK index, serial, channel count)
    pub aja: Vec<(String, u32, Option<String>, u8)>,
    pub encoders: Vec<VideoBackend>,
    pub scanning: bool,
}

/// Commands cross the same boundary for human and scripted operators.
/// Neither this enum nor its payloads should be logged as debug text.
pub enum Action {
    Control(ControlCommand),
    ApplyInput(ChannelId, InputChannelConfig),
    Apply(Box<AppConfig>),
    Refresh,
    Hdmi(Option<HdmiFeed>),
}

/// Optional operator rehearsal. Numbers for Shortcuts are one-based;
/// Matrix uses an index into the five audio inputs.
pub enum Script {
    Shortcuts(u8),
    Route(skmix_core::OutputId, skmix_core::AudioBusId),
    DeckLink(ChannelId, u32),
    Settings(bool),
    Matrix(usize),
    Resize(u32, u32),
    Minimized(bool),
    Hdmi(bool),
    ApplyInput(ChannelId, InputChannelConfig),
    Gain(f32),
    Mute(bool),
    Close,
}

/// One copy, owned by the UI. Host updates only the fields that changed.
/// GPU handles refer to the current Program route and four stable sources.
pub struct Frame {
    pub snapshot: TelemetrySnapshot,
    pub gpu: Option<GpuViews>,
    pub devices: Devices,
    pub sdi_depth: u32,
    /// Sanitized status or error text consumed by the UI.
    pub notice: Option<String>,
    pub close: bool,
    pub script: Option<Script>,
    /// Optional accepted/recovered config sent once after a controller change.
    pub restored: Option<Box<AppConfig>>,
    pub gui_fps: f64,
    pub gui_frames: u64,
    pub gui_minimized: bool,
    pub hdmi_active: bool,
    pub hdmi_frames: u64,
}

impl Frame {
    pub(super) fn new(config: &AppConfig) -> Self {
        Self {
            snapshot: TelemetrySnapshot::new(ChannelId::ALL[0], config.project.fps),
            gpu: None,
            devices: Devices::default(),
            sdi_depth: 0,
            notice: None,
            close: false,
            script: None,
            restored: None,
            gui_fps: 0.,
            gui_frames: 0,
            gui_minimized: false,
            hdmi_active: false,
            hdmi_frames: 0,
        }
    }
}

/// Both methods run on the window thread. Use snapshots and nonblocking
/// commands only. Poll continues while the surface is minimized.
pub trait Host {
    fn poll(&mut self, frame: &mut Frame);
    fn send(&mut self, action: Action);
}
