//! SDI Program sinks. One controller owns one worker. Only the worker opens
//! the board, submits DMA transfers and stops it. The mixer sends paired Arc
//! leases to a bounded, three-frame mailbox using nonblocking operations.
pub(crate) mod abi;
mod schedule;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use mixer::UyvyDemand;
use parking_lot::Mutex;
use skmix_config::{SdiOutputConfig, SdiOutputTarget};
use skmix_core::{AudioFrame, FrameRate, MediaError, OutputId, RawVideoOutput, VideoFrame};

use self::{
    abi::Config,
    schedule::{Converter, Scheduler},
};

const CAPACITY: usize = 3;
const STOP_BUDGET: Duration = Duration::from_millis(185);
type Pair = (VideoFrame, AudioFrame);

/// Snapshot of the last delivery. Closing a device can flush queued frames.
/// 'completed' and the board depths exclude the final driver teardown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SdiStats {
    /// Program pairs processed, including controlled skips.
    pub frames: u64,
    pub scheduled: u64,
    pub completed: u64,
    pub audio_samples: u64,
    pub clipped_samples: u64,
    pub underruns: u64,
    pub late: u64,
    pub hw_dropped: u64,
    /// Rejected submissions to the bounded mailbox.
    pub dropped: u64,
    pub queued: usize,
    pub sdi_drift_corrections: u64,
    pub repeats: u64,
    pub skips: u64,
    /// Tick-to-completion latency reported by the shim.
    pub latency_ns: u64,
    /// Age of a Program pair before entering the native scheduler.
    pub max_submit_age_ns: u64,
    /// Counts above 5, 10 and 15 ms respectively (cumulative).
    pub submit_age_over: [u64; 3],
    pub max_latency_ns: u64,
    pub buffered_video: u32,
    pub buffered_audio: u32,
    pub min_depth: u32,
    pub max_depth: u32,
    /// Whether this run reached the end of preroll.
    pub started: bool,
}

#[derive(Default)]
struct Status {
    accepting: AtomicBool,
    dropped: AtomicU64,
    last: Mutex<SdiStats>,
}

/// The producer never acquires the stats mutex or enters a board API while
/// submitting. Clones remain tied to a single run, even after restart.
#[derive(Clone)]
pub struct SdiSender {
    fps: FrameRate,
    v210: bool,
    state: Arc<Status>,
    tx: Weak<Sender<Pair>>,
}

impl SdiSender {
    /// # Errors
    /// Invalid or unpaired media, stopped hardware or full mailbox.
    pub fn try_submit(&self, video: &VideoFrame, audio: &AudioFrame) -> Result<(), MediaError> {
        if !self.state.accepting.load(Ordering::Acquire) {
            return Err(MediaError::Disconnected);
        }
        schedule::validate(video, audio, self.fps, self.v210)?;
        let tx = self.tx.upgrade().ok_or(MediaError::Disconnected)?;
        tx.try_send((video.clone(), audio.clone()))
            .map_err(|error| {
                self.state.dropped.fetch_add(1, Ordering::Relaxed);
                match error {
                    TrySendError::Full(_) => MediaError::QueueFull,
                    TrySendError::Disconnected(_) => MediaError::Disconnected,
                }
            })
    }

    #[must_use]
    pub fn stats(&self) -> SdiStats {
        let mut stats = *self.state.last.lock();
        stats.queued = self.tx.upgrade().map_or(0, |tx| tx.len());
        stats.dropped = self.state.dropped.load(Ordering::Relaxed);
        stats
    }
}

struct Worker {
    // Only the controller owns a persistent strong reference. A stale
    // producer cannot hold this FIFO or its unread leases open after stop.
    tx: Arc<Sender<Pair>>,
    join: JoinHandle<Result<(), MediaError>>,
}

struct Session {
    state: Arc<Status>,
    rx: Receiver<Pair>,
    demand: UyvyDemand,
}

impl Session {
    fn run(&self, config: &Config, ready: &Sender<()>) -> Result<(), MediaError> {
        let mut port = config.open()?;
        let mut scheduler = Scheduler::new(config);
        let mut converter = Converter::new(config);
        let lease = self.demand.acquire();
        self.state.accepting.store(true, Ordering::Release);
        ready.send(()).map_err(|_| MediaError::Disconnected)?;
        // Stop closes admission first. Drain accepted pairs before closing
        // the board, even when a cloned producer outlives this session.
        let result = self.rx.iter().try_for_each(|(video, audio)| {
            converter.send(&mut *port, &mut scheduler, &video, &audio)?;
            *self.state.last.lock() = scheduler.stats;
            Ok(())
        });
        self.state.accepting.store(false, Ordering::Release);
        drop(lease);
        result.and(port.close())
    }
}

/// A restartable `DeckLink` or Corvid output selected by `SdiOutputConfig`.
/// Settings are checked before the first transfer. No implicit routing or
/// fallback to a different device is allowed.
pub struct SdiOutput {
    target: SdiOutputTarget,
    simulated: bool,
    channels: u8,
    demand: UyvyDemand,
    sender: SdiSender,
    worker: Option<Worker>,
}

impl SdiOutput {
    fn check_backend(target: &SdiOutputTarget, simulated: bool) -> Result<(), MediaError> {
        let is_mock = match target {
            #[cfg(feature = "decklink")]
            SdiOutputTarget::DeckLink { .. } => cfg!(decklink_output_mock),
            #[cfg(feature = "aja-ntv2")]
            SdiOutputTarget::AjaCorvid { .. } => cfg!(aja_output_mock),
            #[cfg(not(all(feature = "decklink", feature = "aja-ntv2")))]
            _ => {
                return Err(MediaError::InvalidConfig(
                    "SDI backend was not compiled".into(),
                ))
            }
        };
        if is_mock != simulated {
            return Err(MediaError::DeviceUnavailable);
        }
        Ok(())
    }

    /// Build a stopped output. The caller decides when to honor 'enabled'.
    #[must_use]
    pub fn new(cfg: &SdiOutputConfig, fps: FrameRate) -> Self {
        Self {
            target: cfg.target.clone(),
            simulated: false,
            channels: 2,
            demand: UyvyDemand::default(),
            sender: SdiSender {
                fps,
                v210: false,
                state: Arc::default(),
                tx: Weak::new(),
            },
            worker: None,
        }
    }

    /// Explicit opt-in to a simulated board. Production starts fail closed
    /// when the requested SDK was absent at build time.
    ///
    /// # Errors
    /// Missing feature or a physical shim.
    pub fn new_mock(cfg: &SdiOutputConfig, fps: FrameRate) -> Result<Self, MediaError> {
        Self::check_backend(&cfg.target, true)?;
        let mut output = Self::new(cfg, fps);
        output.simulated = true;
        Ok(output)
    }

    /// Select two or eight physical channels, with L/R on channels one and two.
    #[must_use]
    pub fn with_audio_channels(mut self, channels: u8) -> Self {
        self.channels = channels;
        self
    }

    /// Subscribe to a shared readback request on successful open.
    #[must_use]
    pub fn with_demand(mut self, demand: &UyvyDemand) -> Self {
        self.demand = demand.clone();
        self
    }

    /// # Errors
    /// Configuration, disabled backend, occupied port or native initialization.
    pub fn start(cfg: &SdiOutputConfig, fps: FrameRate) -> Result<Self, MediaError> {
        let mut output = Self::new(cfg, fps);
        RawVideoOutput::start(&mut output)?;
        Ok(output)
    }

    /// # Errors
    /// As for [`Self::start`]. A rejected open never changes the readback count.
    pub fn start_with_demand(
        cfg: &SdiOutputConfig,
        fps: FrameRate,
        demand: &UyvyDemand,
    ) -> Result<Self, MediaError> {
        let mut output = Self::new(cfg, fps).with_demand(demand);
        RawVideoOutput::start(&mut output)?;
        Ok(output)
    }

    /// # Errors
    /// As for [`Self::new_mock`], invalid mock settings or an occupied port.
    pub fn start_mock_with_demand(
        cfg: &SdiOutputConfig,
        fps: FrameRate,
        demand: &UyvyDemand,
    ) -> Result<Self, MediaError> {
        let mut output = Self::new_mock(cfg, fps)?.with_demand(demand);
        RawVideoOutput::start(&mut output)?;
        Ok(output)
    }

    #[must_use]
    pub fn sender(&self) -> SdiSender {
        self.sender.clone()
    }

    /// # Errors
    /// See [`SdiSender::try_submit`].
    pub fn try_submit(&self, video: &VideoFrame, audio: &AudioFrame) -> Result<(), MediaError> {
        self.sender.try_submit(video, audio)
    }

    #[must_use]
    pub fn stats(&self) -> SdiStats {
        self.sender.stats()
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.sender.state.accepting.load(Ordering::Acquire)
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.join.is_finished())
    }

    /// # Errors
    /// Reports native scheduling/close failures and a blocked driver as timeout.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.stop_until(Instant::now() + STOP_BUDGET)
    }

    pub(crate) fn stop_until(&mut self, deadline: Instant) -> Result<(), MediaError> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        let deadline = deadline.min(Instant::now() + STOP_BUDGET);
        self.sender.state.accepting.store(false, Ordering::Release);
        drop(worker.tx);
        while !worker.join.is_finished() {
            if Instant::now() >= deadline {
                // A stuck driver keeps its own handle. Never tear it down
                // concurrently or claim that its hardware was released.
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
        worker
            .join
            .join()
            .map_err(|_| MediaError::Fatal("SDI worker panicked".into()))?
    }
}

impl RawVideoOutput for SdiOutput {
    fn id(&self) -> OutputId {
        OutputId::Sdi
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.is_running() {
            return Ok(());
        }
        self.stop()?;
        Self::check_backend(&self.target, self.simulated)?;
        let cfg = Config::new(&self.target, self.sender.fps, self.channels)?;
        let (tx, rx) = bounded(CAPACITY);
        let (ready, opened) = bounded(1);
        let state = Arc::<Status>::default();
        let session = Session {
            state: state.clone(),
            rx,
            demand: self.demand.clone(),
        };
        let join = thread::Builder::new()
            .name("skmix-sdi-send".into())
            .spawn(move || session.run(&cfg, &ready))?;
        if opened.recv().is_err() {
            join.join()
                .map_err(|_| MediaError::Fatal("SDI initialization panicked".into()))??;
            return Err(MediaError::Disconnected);
        }
        let tx = Arc::new(tx);
        self.sender = SdiSender {
            fps: self.sender.fps,
            v210: cfg.v210(),
            state,
            tx: Arc::downgrade(&tx),
        };
        self.worker = Some(Worker { tx, join });
        Ok(())
    }

    fn write_frame(&mut self, video: &VideoFrame, audio: &AudioFrame) -> Result<(), MediaError> {
        self.try_submit(video, audio)
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        Self::stop(self)
    }
}

impl Drop for SdiOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// Concrete device entry points fail closed if the UI selected the opposite
// vendor. Their underlying worker, depth controller and telemetry are shared.
macro_rules! device_output {
    ($name:ident, $variant:ident) => {
        pub struct $name($crate::sdi_out::SdiOutput);

        impl $name {
            /// # Errors
            /// Returns an error if the requested hardware class differs.
            pub fn new(
                cfg: &skmix_config::SdiOutputConfig,
                fps: skmix_core::FrameRate,
            ) -> Result<Self, skmix_core::MediaError> {
                if !matches!(&cfg.target, skmix_config::SdiOutputTarget::$variant { .. }) {
                    return Err(skmix_core::MediaError::InvalidConfig(
                        concat!("expected ", stringify!($variant), " output").into(),
                    ));
                }
                Ok(Self($crate::sdi_out::SdiOutput::new(cfg, fps)))
            }

            /// # Errors
            /// Invalid settings, unsupported hardware or occupied device.
            pub fn start_with_demand(
                cfg: &skmix_config::SdiOutputConfig,
                fps: skmix_core::FrameRate,
                demand: &mixer::UyvyDemand,
            ) -> Result<Self, skmix_core::MediaError> {
                let mut output = Self::new(cfg, fps)?;
                output.0 = output.0.with_demand(demand);
                skmix_core::RawVideoOutput::start(&mut output)?;
                Ok(output)
            }

            /// # Errors
            /// Invalid settings, unsupported hardware or occupied device.
            pub fn start(
                cfg: &skmix_config::SdiOutputConfig,
                fps: skmix_core::FrameRate,
            ) -> Result<Self, skmix_core::MediaError> {
                Self::start_with_demand(cfg, fps, &mixer::UyvyDemand::default())
            }

            /// # Errors
            /// Driver failure or stop deadline exceeded.
            pub fn stop(&mut self) -> Result<(), skmix_core::MediaError> {
                self.0.stop()
            }
        }

        impl std::ops::Deref for $name {
            type Target = $crate::sdi_out::SdiOutput;
            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl skmix_core::RawVideoOutput for $name {
            fn id(&self) -> skmix_core::OutputId {
                skmix_core::OutputId::Sdi
            }
            fn start(&mut self) -> Result<(), skmix_core::MediaError> {
                skmix_core::RawVideoOutput::start(&mut self.0)
            }
            fn write_frame(
                &mut self,
                video: &skmix_core::VideoFrame,
                audio: &skmix_core::AudioFrame,
            ) -> Result<(), skmix_core::MediaError> {
                self.0.try_submit(video, audio)
            }
            fn stop(&mut self) -> Result<(), skmix_core::MediaError> {
                self.0.stop()
            }
        }
    };
}

#[cfg(feature = "aja-ntv2")]
pub(crate) use device_output;
#[cfg(feature = "decklink")]
device_output!(DeckLinkOutput, DeckLink);

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_core::{
        AudioFormat, ColorMatrix, ColorRange, FramePool, PixelFormat, Pts90k, VideoFormat,
    };

    #[test]
    fn stalled_board_rejects_fourth_pair_and_stale_sender_holds_no_leases() {
        let (tx, rx) = bounded(CAPACITY);
        let tx = Arc::new(tx);
        let sender = SdiSender {
            fps: FrameRate::Fps60,
            v210: false,
            state: Arc::default(),
            tx: Arc::downgrade(&tx),
        };
        sender.state.accepting.store(true, Ordering::Release);
        let vp = FramePool::new("program", 1, 1080 * 3840);
        let ap = FramePool::new("audio", 1, 800 * 8);
        let now = Instant::now();
        let video = VideoFrame::new(
            vp.try_acquire_shared().unwrap(),
            VideoFormat {
                width: 1920,
                height: 1080,
                pixel_format: PixelFormat::Uyvy422,
                color_matrix: ColorMatrix::Bt709,
                color_range: ColorRange::Limited,
                source_fps: None,
            },
            1,
            Pts90k(0),
            now,
            0,
        )
        .unwrap();
        let audio = AudioFrame::new(
            ap.try_acquire_shared().unwrap(),
            AudioFormat::STEREO_48K,
            800,
            Pts90k(0),
            now,
            0,
        )
        .unwrap();
        for _ in 0..3 {
            sender.try_submit(&video, &audio).unwrap();
        }
        assert!(matches!(
            sender.try_submit(&video, &audio),
            Err(MediaError::QueueFull)
        ));
        assert_eq!((sender.stats().queued, sender.stats().dropped), (3, 1));
        drop(video);
        drop(audio);
        // A driver failure can disconnect the receiver with unread pairs.
        drop(rx);
        drop(tx);
        assert_eq!(sender.stats().queued, 0);
        assert_eq!(vp.stats().in_use + ap.stats().in_use, 0);
    }
}
