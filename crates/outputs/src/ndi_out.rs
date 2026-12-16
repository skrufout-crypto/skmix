//! An NDI consumer has one bounded queue of paired video and audio leases.
//! The calling thread only validates metadata, clones Arcs and tries to enqueue.
//! A slow network cannot block the mixer or delay other outputs.

use std::{
    ffi::CString,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Sender, TrySendError};
use skmix_config::NdiOutputConfig;
use skmix_core::{AudioFrame, MediaError, OutputId, RawVideoOutput, VideoFrame};

use crate::ffi::ndi::{validate, Native, Runtime};

const CAPACITY: usize = 4;
type Pair = (VideoFrame, AudioFrame);

/// Counts accepted by the local SDK. Bytes are active uncompressed media
/// bytes, excluding row padding and unrelated to the NDI network bitrate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NdiStats {
    pub frames: u64,
    pub audio_frames: u64,
    pub dropped: u64,
    pub queued: usize,
    pub connections: u32,
    pub bytes: u64,
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    dropped: AtomicU64,
    connections: AtomicU32,
    bytes: AtomicU64,
}

struct Worker {
    tx: Sender<Pair>,
    join: JoinHandle<Result<(), MediaError>>,
}

/// A restartable sender with a thread-confined NDI handle.
pub struct NdiSender {
    name: String,
    demand: Option<mixer::UyvyLease>,
    counters: Arc<Counters>,
    worker: Option<Worker>,
    // Keep global SDK teardown outside stop(). A timed-out worker also owns
    // a runtime guard until it releases all borrowed frames.
    runtime: Option<Runtime>,
}

/// Raw Program consumer for the output service.
pub type NdiOutput = NdiSender;

impl NdiSender {
    /// Create a stopped output suitable for the raw video output trait.
    #[must_use]
    pub fn new(cfg: &NdiOutputConfig) -> Self {
        Self {
            name: cfg.sender_name.clone(),
            demand: None,
            counters: Arc::default(),
            worker: None,
            runtime: None,
        }
    }

    /// Wait for sender creation before requesting UYVY from the mixer.
    ///
    /// # Errors
    /// Invalid name, unavailable runtime, SDK creation or worker failure.
    pub fn start(cfg: &NdiOutputConfig) -> Result<Self, MediaError> {
        let mut output = Self::new(cfg);
        RawVideoOutput::start(&mut output)?;
        Ok(output)
    }

    /// Subscribe to packed Program frames after the sender is operational.
    /// # Errors
    /// Returns the same errors as [`Self::start`].
    pub fn start_with_demand(
        cfg: &NdiOutputConfig,
        demand: &mixer::UyvyDemand,
    ) -> Result<Self, MediaError> {
        let mut output = Self::start(cfg)?;
        output.demand = Some(demand.acquire());
        Ok(output)
    }

    /// CI uses the normal mailbox and validation with an in-process SDK sink.
    #[cfg(all(test, feature = "ffmpeg", feature = "decklink", decklink_output_mock))]
    pub(crate) fn loopback(demand: &mixer::UyvyDemand) -> Self {
        let mut output = Self::new(&NdiOutputConfig {
            audio_bus: skmix_core::AudioBusId::Master,
            enabled: true,
            sender_name: "NDI test".into(),
        });
        let (tx, rx) = bounded::<Pair>(CAPACITY);
        let counters = output.counters.clone();
        let join = thread::spawn(move || {
            for pair in rx {
                drop(pair);
                counters.frames.fetch_add(1, Relaxed);
            }
            Ok(())
        });
        output.worker = Some(Worker { tx, join });
        output.demand = Some(demand.acquire());
        output
    }

    /// Submit both tracks atomically. This never waits for the worker.
    ///
    /// # Errors
    /// Incomplete pair, invalid frame, full queue or disconnected worker.
    pub fn try_submit(&self, video: &VideoFrame, audio: &AudioFrame) -> Result<(), MediaError> {
        let worker = self.worker.as_ref().ok_or(MediaError::Disconnected)?;
        validate(video, audio)?;
        worker
            .tx
            .try_send((video.clone(), audio.clone()))
            .map_err(|error| {
                self.counters.dropped.fetch_add(1, Relaxed);
                match error {
                    TrySendError::Full(_) => MediaError::QueueFull,
                    TrySendError::Disconnected(_) => MediaError::Disconnected,
                }
            })
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.join.is_finished())
    }

    #[must_use]
    pub fn stats(&self) -> NdiStats {
        let frames = self.counters.frames.load(Relaxed);
        NdiStats {
            frames,
            audio_frames: frames,
            dropped: self.counters.dropped.load(Relaxed),
            queued: self.worker.as_ref().map_or(0, |w| w.tx.len()),
            connections: self.counters.connections.load(Relaxed),
            bytes: self.counters.bytes.load(Relaxed),
        }
    }

    /// Finish accepted pairs and release all frame leases before returning.
    ///
    /// # Errors
    /// Worker failure or panic.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.stop_until(Instant::now() + Duration::from_millis(450))
    }

    pub(crate) fn stop_until(&mut self, deadline: Instant) -> Result<(), MediaError> {
        self.demand = None;
        if let Some(worker) = self.worker.take() {
            drop(worker.tx);
            while !worker.join.is_finished() {
                if Instant::now() >= deadline {
                    // This worker owns its native handle and its SDK guard.
                    // Do not share counters with a subsequent restart.
                    let stats = self.stats();
                    self.counters = Arc::new(Counters {
                        frames: stats.frames.into(),
                        dropped: stats.dropped.into(),
                        bytes: stats.bytes.into(),
                        connections: 0.into(),
                    });
                    return Err(MediaError::Timeout);
                }
                thread::sleep(Duration::from_millis(1));
            }
            let result = worker.join.join();
            self.counters.connections.store(0, Relaxed);
            result.map_err(|_| MediaError::Fatal("NDI worker panicked".into()))??;
        }
        Ok(())
    }
}

impl RawVideoOutput for NdiSender {
    fn id(&self) -> OutputId {
        OutputId::Ndi
    }

    fn start(&mut self) -> Result<(), MediaError> {
        if self.worker.is_some() {
            return Ok(());
        }
        if self.name.trim().is_empty() {
            return Err(MediaError::InvalidConfig("empty NDI sender name".into()));
        }
        let name = CString::new(self.name.as_str())
            .map_err(|_| MediaError::InvalidConfig("invalid NDI sender name".into()))?;
        let runtime = Runtime::load()?;
        self.runtime = Some(runtime.clone());
        let (tx, rx) = bounded::<Pair>(CAPACITY);
        let (ready, opened) = bounded(1);
        let counters = Arc::clone(&self.counters);
        let join = thread::Builder::new()
            .name("skmix-ndi-send".into())
            .spawn(move || {
                let mut native = Native::open(runtime, name)?;
                ready.send(()).map_err(|_| MediaError::Disconnected)?;
                for (video, audio) in rx {
                    let peers = native.send(&video, &audio)?;
                    let bytes = u64::from(video.format.width) * u64::from(video.format.height) * 2
                        + audio.num_samples_per_channel as u64 * 8;
                    counters.connections.store(peers, Relaxed);
                    counters.bytes.fetch_add(bytes, Relaxed);
                    counters.frames.fetch_add(1, Relaxed);
                }
                Ok(())
            })?;
        if opened.recv().is_err() {
            join.join()
                .map_err(|_| MediaError::Fatal("NDI initialization panicked".into()))??;
            return Err(MediaError::Disconnected);
        }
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

impl Drop for NdiSender {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
