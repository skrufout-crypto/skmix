//! Non-blocking, timestamp-aligned fan-out to SDI and NDI. Write locks
//! cover only swapping one handle. Driver open, stop and join are outside.
use super::bus::{Ramp, Routes};
use mixer::UyvyDemand;
use parking_lot::{RwLock, RwLockReadGuard};
use skmix_core::{AudioFrame, MediaError, OutputId, OutputStatus, VideoFrame};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc,
    },
};

pub(super) struct Port<T> {
    worker: RwLock<Option<T>>,
    unmatched: AtomicU64,
    failed: AtomicBool,
}

impl<T> Default for Port<T> {
    fn default() -> Self {
        Self {
            worker: RwLock::new(None),
            unmatched: AtomicU64::default(),
            failed: AtomicBool::default(),
        }
    }
}

impl<T> Port<T> {
    pub(super) fn read(&self) -> RwLockReadGuard<'_, Option<T>> {
        self.worker.read()
    }
    pub(super) fn reset(&self, worker: T) {
        let mut slot = self.worker.write();
        self.unmatched.store(0, Relaxed);
        self.failed.store(false, Relaxed);
        *slot = Some(worker);
    }
    pub(super) fn failure(&self) {
        self.failed.store(true, Relaxed);
    }
    pub(super) fn status(&self, running: impl FnOnce(&T) -> bool, message: &str) -> OutputStatus {
        match self.read().as_ref() {
            Some(out) if running(out) => OutputStatus::Running,
            None if !self.failed.load(Relaxed) => OutputStatus::Stopped,
            _ => OutputStatus::Error(message.into()),
        }
    }
    pub(super) fn take(&self) -> Option<T> {
        self.worker.write().take()
    }
    pub(super) fn misses(&self) -> u64 {
        self.unmatched.load(Relaxed)
    }
    fn miss(&self) {
        if self.worker.try_read().is_some_and(|slot| slot.is_some()) {
            self.unmatched.fetch_add(1, Relaxed);
        }
    }
    fn deliver(&self, send: impl FnOnce(&T) -> Result<(), MediaError>) {
        if let Some(output) = self.worker.try_read() {
            if let Some(output) = &*output {
                // Both native workers account for rejected mailbox writes.
                if !matches!(
                    send(output),
                    Ok(()) | Err(MediaError::QueueFull | MediaError::Disconnected)
                ) {
                    self.unmatched.fetch_add(1, Relaxed);
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Ports {
    pub(super) demand: UyvyDemand,
    #[cfg(feature = "ndi")]
    pub(super) ndi: Port<crate::NdiOutput>,
    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    pub(super) sdi: Port<crate::sdi_out::SdiOutput>,
}
pub(super) struct RawControl(Arc<Ports>);

impl std::ops::Deref for RawControl {
    type Target = Ports;
    fn deref(&self) -> &Ports {
        &self.0
    }
}

impl RawControl {
    pub(super) fn new(routes: &Routes) -> (Self, RawSink) {
        let ports = Arc::new(Ports::default());
        let sink = RawSink {
            ports: ports.clone(),
            video: VecDeque::with_capacity(8),
            audio: VecDeque::with_capacity(8),
            #[cfg(feature = "ndi")]
            ndi: Ramp::new(OutputId::Ndi, routes),
            #[cfg(any(feature = "aja-ntv2", feature = "decklink"))]
            sdi: Ramp::new(OutputId::Sdi, routes),
        };
        (Self(ports), sink)
    }

    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    pub(super) fn write_sdi(
        &self,
        snapshot: &mut skmix_core::TelemetrySnapshot,
        s: crate::sdi_out::SdiStats,
    ) {
        use skmix_core::OutputMetrics;
        snapshot.sdi_drift_corrections = s.sdi_drift_corrections;
        let status = self
            .sdi
            .status(crate::sdi_out::SdiOutput::is_running, "SDI worker failed");
        snapshot.outputs[OutputId::Sdi.index()] = (
            status,
            OutputMetrics {
                packets_sent: s.scheduled,
                queued: s.queued,
                dropped_count: s.dropped + s.hw_dropped,
                ..OutputMetrics::default()
            },
        );
    }
}

pub(super) struct RawSink {
    ports: Arc<Ports>,
    video: VecDeque<VideoFrame>,
    audio: VecDeque<[AudioFrame; 3]>,
    #[cfg(feature = "ndi")]
    ndi: Ramp,
    #[cfg(any(feature = "aja-ntv2", feature = "decklink"))]
    sdi: Ramp,
}

impl RawSink {
    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    pub(super) fn scheduled(&self) -> bool {
        self.ports
            .sdi
            .worker
            .try_read()
            .is_some_and(|s| s.is_some())
    }

    pub(super) fn active(&self) -> bool {
        self.ports.demand.count() != 0
    }

    pub(super) fn video(&mut self, frame: Option<VideoFrame>) {
        if !self.active() {
            self.clear();
        } else if let Some(frame) = frame {
            self.video.push_back(frame);
            self.pair();
        }
    }
    pub(super) fn audio(&mut self, frame: [AudioFrame; 3]) {
        if self.active() {
            self.audio.push_back(frame);
            self.pair();
        } else {
            self.clear();
        }
    }
    fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        #[cfg(feature = "ndi")]
        self.ndi.reset();
        #[cfg(any(feature = "aja-ntv2", feature = "decklink"))]
        self.sdi.reset();
    }
    fn miss(&self) {
        #[cfg(feature = "ndi")]
        self.ports.ndi.miss();
        #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
        self.ports.sdi.miss();
    }
    fn pair(&mut self) {
        while let (Some(video), Some(audio)) = (self.video.front(), self.audio.front()) {
            match video.pts.0.cmp(&audio[0].pts.0) {
                std::cmp::Ordering::Equal => {
                    #[cfg(feature = "ndi")]
                    self.ports
                        .ndi
                        .deliver(|out| out.try_submit(video, &self.ndi.select(audio)?));
                    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
                    self.ports
                        .sdi
                        .deliver(|out| out.try_submit(video, &self.sdi.select(audio)?));
                    self.video.pop_front();
                    self.audio.pop_front();
                    continue;
                }
                std::cmp::Ordering::Less => {
                    self.video.pop_front();
                }
                std::cmp::Ordering::Greater => {
                    self.audio.pop_front();
                }
            }
            self.miss();
        }
        if self.video.len() >= 8 {
            self.video.pop_front();
            self.miss();
        }
        if self.audio.len() >= 8 {
            self.audio.pop_front();
            self.miss();
        }
    }
}
