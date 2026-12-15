//! HDMI viewport for an existing winit event loop. Construct it from
//! `ApplicationHandler::resumed`, wake the event loop with an `EventLoopProxy`,
//! then call `present_latest` on the window thread. The mixer only publishes
//! handles and PCM; FIFO acquisition never runs on its clock thread.
#![forbid(unsafe_code)]

mod audio;
mod pacing;
mod render;

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

use crossbeam_queue::ArrayQueue;
use mixer::{GpuViews, MixerSink, ProgramFrame};
use skmix_config::HdmiOutputConfig;
use skmix_core::{
    AudioFrame, MediaError, OutputId, OutputMetrics, OutputStatus, TelemetrySnapshot,
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event_loop::ActiveEventLoop,
    monitor::MonitorHandle,
    window::{Fullscreen, Window, WindowId},
};

pub use audio::HdmiAudioStats;
use render::Renderer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdmiMode {
    Windowed,
    Borderless,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HdmiMonitor {
    pub index: u32,
    pub name: Option<String>,
    pub size: PhysicalSize<u32>,
    pub refresh_millihertz: Option<u32>,
    pub primary: bool,
}

/// Resolve indices on this event loop immediately before opening the window.
/// The desktop layout can change after a disconnect.
#[must_use]
pub fn monitors(event_loop: &ActiveEventLoop) -> Vec<HdmiMonitor> {
    let primary = event_loop.primary_monitor();
    (0..)
        .zip(event_loop.available_monitors())
        .map(|(index, m)| HdmiMonitor {
            index,
            name: m.name(),
            size: m.size(),
            refresh_millihertz: m.refresh_rate_millihertz(),
            primary: primary.as_ref() == Some(&m),
        })
        .collect()
}

/// Optional window factory for a dedicated Program viewport. The caller
/// can instead pass an existing window to [`GpuHdmiOutput::new`].
///
/// # Errors
/// A missing monitor or window creation failure. No fallback to another screen.
pub fn create_window(
    event_loop: &ActiveEventLoop,
    config: &HdmiOutputConfig,
    mode: HdmiMode,
) -> Result<Arc<Window>, MediaError> {
    let monitor = event_loop
        .available_monitors()
        .nth(config.monitor_index as usize)
        .ok_or(MediaError::DeviceUnavailable)?;
    let attrs = Window::default_attributes()
        .with_title("SKMIX · Program")
        .with_active(false);
    let attrs = match mode {
        HdmiMode::Borderless => attrs.with_fullscreen(Some(Fullscreen::Borderless(Some(monitor)))),
        HdmiMode::Windowed => {
            let origin = monitor.position();
            let size = monitor.size();
            let scale = (size.width.saturating_sub(64) / 16)
                .min(size.height.saturating_sub(128) / 9)
                .clamp(1, 120);
            let centered = |size: u32, span: u32| {
                i32::try_from(size.saturating_sub(span) / 2).unwrap_or_default()
            };
            attrs
                .with_inner_size(PhysicalSize::new(scale * 16, scale * 9))
                .with_position(PhysicalPosition::new(
                    origin.x.saturating_add(centered(size.width, scale * 16)),
                    origin.y.saturating_add(centered(size.height, scale * 9)),
                ))
        }
    };
    event_loop
        .create_window(attrs)
        .map(Arc::new)
        .map_err(|e| MediaError::InvalidConfig(format!("HDMI window: {e}")))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdmiCallTimes {
    pub acquire_us: u64,
    pub submit_us: u64,
    pub present_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdmiStats {
    pub submitted: u64,
    pub presented: u64,
    /// Newer Program aliases superseded the previous alias before the UI sampled it.
    pub coalesced: u64,
    /// A frame was retired before contacting a saturated FIFO.
    pub pacing_skips: u64,
    /// Wall time of each wgpu call in the most recent presentation attempt.
    pub last_calls: HdmiCallTimes,
    pub timeouts: u64,
    pub suspended: u64,
    pub surface_errors: u64,
    pub reconfigures: u64,
    pub audio: Option<HdmiAudioStats>,
}

struct Bridge {
    active: AtomicBool,
    submitted: AtomicU64,
    coalesced: AtomicU64,
    views: ArrayQueue<GpuViews>,
    wake: Box<dyn Fn() + Send + Sync>,
    samples: Option<Arc<audio::Ring>>,
}

/// Cloneable, bounded mixer-side endpoint. Use directly as a GPU-only
/// [`MixerSink`], or forward the two submit methods from a composite sink.
/// Never request a readback just to service this endpoint.
#[derive(Clone)]
pub struct HdmiFeed(Arc<Bridge>);

impl HdmiFeed {
    /// Called only from the post-submit `views()` callback. A live texture
    /// aliases its next update, so queuing a history of views is misleading.
    pub fn submit_views(&self, gpu: GpuViews) {
        let b = &self.0;
        if !b.active.load(Ordering::Acquire) {
            return;
        }
        b.submitted.fetch_add(1, Ordering::Relaxed);
        let replaced = b.views.force_push(gpu).is_some();
        if !b.active.load(Ordering::Acquire) {
            b.views.pop();
        } else if replaced {
            b.coalesced.fetch_add(1, Ordering::Relaxed);
        } else {
            (b.wake)();
        }
    }

    /// # Errors
    /// Returns an error if stopped, the audio device fails or the block is malformed.
    pub fn submit_audio(&self, frame: &AudioFrame) -> Result<(), MediaError> {
        if !self.0.active.load(Ordering::Acquire) {
            return Err(MediaError::Disconnected);
        }
        if let Some(ring) = &self.0.samples {
            ring.push(frame)?;
        }
        Ok(())
    }
}

impl MixerSink for HdmiFeed {
    fn video(&mut self, _: ProgramFrame) {}
    fn wants_uyvy(&self) -> Option<bool> {
        Some(false)
    }
    fn wants_nv12(&self) -> bool {
        false
    }
    fn audio(&mut self, frame: AudioFrame) {
        let _ = self.submit_audio(&frame);
    }
    fn views(&mut self, gpu: GpuViews) {
        self.submit_views(gpu);
    }
}

/// Event-loop-owned resources for one viewport. No `EventLoop` is created by
/// this module. Forward resize events, check `monitor_connected` periodically
/// and call `stop` on `CloseRequested`, `Destroyed`, suspension or unplug.
pub struct GpuHdmiOutput {
    renderer: Option<Renderer>,
    target: Option<MonitorHandle>,
    stream: Option<cpal::Stream>,
    feed: HdmiFeed,
    stats: HdmiStats,
}

impl GpuHdmiOutput {
    /// Use the same Instance, Adapter, Device and Queue as the mixer.
    /// The wake callback must be nonblocking, e.g. send a winit user event.
    ///
    /// # Errors
    /// Unsupported presentation capabilities or a selected audio endpoint
    /// that cannot play 48 kHz stereo. No implicit default audio route.
    pub fn new(
        window: Arc<Window>,
        gpu: &GpuViews,
        config: &HdmiOutputConfig,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, MediaError> {
        let target = match window.fullscreen() {
            Some(Fullscreen::Borderless(Some(monitor))) => Some(monitor),
            _ => window.current_monitor(),
        };
        let renderer = Renderer::new(window, gpu)?;
        let (stream, samples) = match config.audio_device_name.as_deref() {
            None => (None, None),
            Some(name) => {
                let (stream, ring) = audio::open(name)?;
                (Some(stream), Some(ring))
            }
        };
        let feed = HdmiFeed(Arc::new(Bridge {
            active: AtomicBool::new(true),
            submitted: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            views: ArrayQueue::new(1),
            wake: Box::new(wake),
            samples,
        }));
        Ok(Self {
            renderer: Some(renderer),
            target,
            stream,
            feed,
            stats: HdmiStats::default(),
        })
    }

    #[must_use]
    pub fn feed(&self) -> HdmiFeed {
        self.feed.clone()
    }

    #[must_use]
    pub fn window_id(&self) -> Option<WindowId> {
        self.renderer.as_ref().map(|r| r.window.id())
    }

    /// Compare handles, not indices that may be reassigned to another screen.
    #[must_use]
    pub fn monitor_connected(&self, event_loop: &ActiveEventLoop) -> bool {
        self.renderer.is_some()
            && self
                .target
                .as_ref()
                .is_none_or(|monitor| event_loop.available_monitors().any(|m| &m == monitor))
    }

    /// Forward physical pixel dimensions. Zero-sized surfaces pause presentation.
    ///
    /// # Errors
    /// Returns a device limit error or Disconnected after stop.
    pub fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), MediaError> {
        self.renderer
            .as_mut()
            .ok_or(MediaError::Disconnected)?
            .resize(size, &mut self.stats)
    }

    /// Render once on the window thread. Returns false on an empty mailbox,
    /// pacing skip, timeout, minimized window or swap chain recovery.
    ///
    /// # Errors
    /// A disconnected output, incompatible device or unrecoverable surface failure.
    pub fn present_latest(&mut self) -> Result<bool, MediaError> {
        self.stats.last_calls = HdmiCallTimes::default();
        let renderer = self.renderer.as_mut().ok_or(MediaError::Disconnected)?;
        let Some(views) = self.feed.0.views.pop() else {
            return Ok(false);
        };
        renderer.draw(views, &mut self.stats)
    }

    #[must_use]
    pub fn stats(&self) -> HdmiStats {
        let bridge = &self.feed.0;
        HdmiStats {
            submitted: bridge.submitted.load(Ordering::Relaxed),
            coalesced: bridge.coalesced.load(Ordering::Relaxed),
            audio: bridge.samples.as_ref().map(|ring| ring.stats()),
            ..self.stats
        }
    }

    pub fn write_telemetry(&self, snapshot: &mut TelemetrySnapshot) {
        let stats = self.stats();
        let output = if self.renderer.is_none() {
            OutputStatus::Stopped
        } else if stats.audio.is_some_and(|s| s.failed) {
            OutputStatus::Error("HDMI audio disconnected".into())
        } else {
            OutputStatus::Running
        };
        snapshot.outputs[OutputId::Hdmi.index()] = (
            output,
            OutputMetrics {
                packets_sent: stats.presented,
                queued: self.feed.0.views.len(),
                dropped_count: stats.coalesced
                    + stats.pacing_skips
                    + stats.timeouts
                    + stats.surface_errors
                    + stats.suspended,
                ..OutputMetrics::default()
            },
        );
    }

    /// Detach without stopping the mixer, its queue, or the host event loop.
    /// The host controls the lifetime of any other `Arc<Window>` it holds.
    pub fn stop(&mut self) {
        self.feed.0.active.store(false, Ordering::Release);
        self.feed.0.views.pop();
        self.stream = None;
        self.renderer = None;
    }
}

impl Drop for GpuHdmiOutput {
    fn drop(&mut self) {
        self.stop();
    }
}
