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
    /// Settings opened. Reuse the current session's encoder probe, if any.
    Refresh,
    /// Explicit operator request for a fresh hardware probe.
    Rescan,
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
    pub cadence: Cadence,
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
            cadence: Cadence::default(),
            gui_minimized: false,
            hdmi_active: false,
            hdmi_frames: 0,
        }
    }
}

/// Gaps between completed UI presents. These measure application submissions,
/// not physical scanout or delivery of Program frames.
#[derive(Default)]
pub struct Cadence {
    last: Option<std::time::Instant>,
    pub max_us: u64,
    pub resize_max_us: u64,
    pub resize_intervals: u64,
    pub resize_over_25ms: u64,
}

impl Cadence {
    pub(crate) fn pause(&mut self) {
        self.last = None;
    }

    pub(crate) fn presented(&mut self, now: std::time::Instant, resizing: bool) {
        if let Some(last) = self.last.replace(now) {
            let gap = now.saturating_duration_since(last);
            let us = u64::try_from(gap.as_micros()).unwrap_or(u64::MAX);
            self.max_us = self.max_us.max(us);
            if resizing {
                self.resize_intervals += 1;
                self.resize_max_us = self.resize_max_us.max(us);
                self.resize_over_25ms += u64::from(gap > std::time::Duration::from_millis(25));
            }
        }
    }
}

#[test]
fn cadence_tracks_slow_resize_presents_and_excludes_minimization() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut trace = Cadence::default();
    for (ms, resizing) in [(0, false), (25, true), (60, true), (100, false)] {
        trace.presented(start + Duration::from_millis(ms), resizing);
    }
    trace.pause();
    trace.presented(start + Duration::from_secs(30), true);
    assert_eq!(trace.max_us, 40_000);
    assert_eq!(trace.resize_intervals, 2);
    assert_eq!(trace.resize_over_25ms, 1);
    assert_eq!(trace.resize_max_us, 35_000);
}

/// Both methods run on the window thread. Use snapshots and nonblocking
/// commands only. Poll continues while the surface is minimized.
pub trait Host {
    fn poll(&mut self, frame: &mut Frame);
    fn send(&mut self, action: Action);
}
