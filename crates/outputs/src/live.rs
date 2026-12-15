//! Control plane for a live session. Pass the single returned sink to the
//! mixer thread. Device opens, joins and telemetry collection stay on the
//! controller thread. Every consumer has its own queue.
use crate::{OutputStats, OutputWorker};
use encode::{EncodeHandle, EncodePipeline, EncodeStats, EncoderStats};
use mixer::{MixerSink, ProgramFrame};
use skmix_config::{AppConfig, OutputsConfig, VideoBackend};
use skmix_core::{
    AudioFrame, BoundedPacketQueue, ControlCommand, EncodeMetrics, MediaError, OutputId,
    OutputMetrics, OutputStatus, RecordingMetrics, TelemetrySnapshot, TransportMetrics,
};
use std::time::{Duration, Instant};
#[cfg(feature = "ndi")]
use {
    crate::{NdiOutput, NdiStats},
    parking_lot::Mutex,
    skmix_core::VideoFrame,
    std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        },
    },
};

const PACKET_SLOTS: usize = 180;
const STOP_BUDGET: Duration = Duration::from_millis(485);

#[cfg(feature = "ndi")]
#[derive(Default)]
struct Raw {
    sender: Mutex<Option<NdiOutput>>,
    active: AtomicBool,
    unmatched: AtomicU64,
}

/// Only this half runs in the hot path. The two queues match asynchronous
/// readbacks to audio by timestamp and bound leases even on a missing lane.
pub struct ProgramSink {
    encoder: EncodeHandle,
    #[cfg(feature = "ndi")]
    raw: Arc<Raw>,
    #[cfg(feature = "ndi")]
    video: VecDeque<VideoFrame>,
    #[cfg(feature = "ndi")]
    audio: VecDeque<AudioFrame>,
}

#[cfg(feature = "ndi")]
impl ProgramSink {
    fn pair(&mut self) {
        while let (Some(video), Some(audio)) = (self.video.front(), self.audio.front()) {
            match video.pts.0.cmp(&audio.pts.0) {
                std::cmp::Ordering::Equal => {
                    let sender = self.raw.sender.lock();
                    if let Some(output) = sender.as_ref() {
                        // Failures are accounted for in the NDI sender.
                        let _ = output.try_submit(video, audio);
                    }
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
            self.raw.unmatched.fetch_add(1, Ordering::Relaxed);
        }
        if self.video.len() >= 8 {
            self.video.pop_front();
            self.raw.unmatched.fetch_add(1, Ordering::Relaxed);
        }
        if self.audio.len() >= 8 {
            self.audio.pop_front();
            self.raw.unmatched.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl MixerSink for ProgramSink {
    fn wants_uyvy(&self) -> Option<bool> {
        #[cfg(feature = "ndi")]
        return Some(self.raw.active.load(Ordering::Acquire));
        #[cfg(not(feature = "ndi"))]
        Some(false)
    }

    fn video(&mut self, frame: ProgramFrame) {
        let _ = self.encoder.try_video(&frame.nv12);
        #[cfg(feature = "ndi")]
        if self.raw.active.load(Ordering::Acquire) {
            if let Some(uyvy) = frame.uyvy {
                self.video.push_back(uyvy);
                self.pair();
            }
        } else {
            self.video.clear();
            self.audio.clear();
        }
    }

    fn audio(&mut self, frame: AudioFrame) {
        let _ = self.encoder.try_audio(&frame);
        #[cfg(feature = "ndi")]
        if self.raw.active.load(Ordering::Acquire) {
            self.audio.push_back(frame);
            self.pair();
        }
    }
}

/// Output lifetime is independent of the mixer. Call service regularly
/// from the control loop and stop after the final mixer readback.
pub struct Broadcast {
    cfg: OutputsConfig,
    encoders: EncodePipeline,
    workers: [Option<OutputWorker>; 4],
    last: [Option<OutputStats>; 4],
    // Keep libsrt initialized for subsequent output starts. Its process-wide
    // cleanup can take one second even with zero connected sockets.
    #[cfg(feature = "srt")]
    runtime: Option<crate::srt_out::SrtRuntime>,
    #[cfg(feature = "ndi")]
    raw: Arc<Raw>,
    #[cfg(feature = "ndi")]
    last_ndi: NdiStats,
    stopped: bool,
}

impl Broadcast {
    /// Build an idle session. Start configured destinations with `start_enabled`
    /// or use individual control commands.
    /// # Errors
    /// Returns configuration or worker creation errors.
    pub fn new(cfg: &AppConfig) -> Result<(Self, ProgramSink), MediaError> {
        let encoders =
            EncodePipeline::new(&cfg.encode, cfg.project.fps, cfg.audio.aac_bitrate_kbps)?;
        #[cfg(feature = "ndi")]
        let raw = Arc::new(Raw::default());
        let sink = ProgramSink {
            encoder: encoders.handle(),
            #[cfg(feature = "ndi")]
            raw: raw.clone(),
            #[cfg(feature = "ndi")]
            video: VecDeque::with_capacity(8),
            #[cfg(feature = "ndi")]
            audio: VecDeque::with_capacity(8),
        };
        Ok((
            Self {
                encoders,
                cfg: cfg.outputs.clone(),
                workers: std::array::from_fn(|_| None),
                last: std::array::from_fn(|_| None),
                #[cfg(feature = "srt")]
                runtime: None,
                #[cfg(feature = "ndi")]
                raw,
                #[cfg(feature = "ndi")]
                last_ndi: NdiStats::default(),
                stopped: false,
            },
            sink,
        ))
    }

    /// # Errors
    /// Each destination is attempted even if another cannot start.
    pub fn start_enabled(&mut self) -> Result<(), MediaError> {
        let mut result = Ok(());
        for id in OutputId::ALL.into_iter().take(5) {
            if self.cfg.enabled(id) {
                result = result.and(self.start(id));
            }
        }
        result
    }

    /// # Errors
    /// Returns local startup errors without disturbing active workers.
    pub fn start(&mut self, id: OutputId) -> Result<(), MediaError> {
        if self.stopped {
            return Err(MediaError::Disconnected);
        }
        #[cfg(feature = "ndi")]
        if id == OutputId::Ndi {
            if !self.raw.active.load(Ordering::Acquire) {
                let output = NdiOutput::start(&self.cfg.ndi)?;
                *self.raw.sender.lock() = Some(output);
                self.raw.unmatched.store(0, Ordering::Relaxed);
                self.raw.active.store(true, Ordering::Release);
            }
            return Ok(());
        }
        let worker = self
            .workers
            .get_mut(id.index())
            .ok_or(MediaError::UnsupportedFormat)?;
        if worker.is_some() {
            return Ok(());
        }
        #[cfg(feature = "srt")]
        if id == OutputId::Srt && self.runtime.is_none() {
            self.runtime = Some(crate::srt_out::SrtRuntime::acquire()?);
        }
        // Absorb short filesystem stalls without increasing network latency.
        let queue = BoundedPacketQueue::new(if id == OutputId::Recorder {
            512
        } else {
            PACKET_SLOTS
        });
        let codec = self.encoders.attach(id, queue.clone())?;
        match OutputWorker::start(id, &self.cfg, codec, queue) {
            Ok(active) => {
                *worker = Some(active);
                // attach() has requested an IDR for this lane only.
                Ok(())
            }
            Err(err) => {
                let _ = self.encoders.detach(id);
                Err(err)
            }
        }
    }

    /// # Errors
    /// Only output lifetime and encoder control commands are accepted.
    pub fn command(&mut self, cmd: &ControlCommand) -> Result<(), MediaError> {
        match cmd {
            ControlCommand::StartOutput(id) => self.start(*id),
            ControlCommand::StopOutput(id) => self.stop_output(*id),
            ControlCommand::RequestEncoderKeyframe => self.encoders.request_keyframe(),
            _ => Err(MediaError::UnsupportedFormat),
        }
    }

    #[must_use]
    pub fn encoders(&self) -> EncodeStats {
        self.encoders.stats()
    }

    #[must_use]
    pub fn output(&self, id: OutputId) -> Option<OutputStats> {
        let i = id.index();
        self.workers
            .get(i)?
            .as_ref()
            .map(OutputWorker::stats)
            .or_else(|| self.last[i].clone())
    }

    #[cfg(feature = "ndi")]
    #[must_use]
    pub fn ndi(&self) -> NdiStats {
        let mut stats = self
            .raw
            .sender
            .lock()
            .as_ref()
            .map_or(self.last_ndi, NdiOutput::stats);
        stats.dropped += self.raw.unmatched.load(Ordering::Relaxed);
        stats
    }

    /// Serve asynchronous IDR requests and merge the output measurements
    /// with a fresh mixer snapshot on the control plane.
    /// # Errors
    /// Reports an encoder failure after retiring its subscriptions.
    pub fn service(&mut self, snapshot: &mut TelemetrySnapshot) -> Result<(), MediaError> {
        // A recorder may finalize itself at the disk-space threshold. Retire
        // its encoder subscription, but retain its terminal status for the UI.
        let mut result = Ok(());
        for id in OutputId::ALL.into_iter().take(4) {
            if self.encoders.failed(id) {
                result = result.and(self.stop_output(id));
                if let Some(s) = &mut self.last[id.index()] {
                    s.status = OutputStatus::Error("encoder stopped after failure".into());
                }
            } else if self.workers[id.index()]
                .as_ref()
                .is_some_and(OutputWorker::is_finished)
                && self.stop_output(id).is_err()
            {
                tracing::warn!(?id, "output terminated with an error");
            }
        }
        let stats = self.encoders();
        snapshot.encoders = [metrics(&stats.stream), metrics(&stats.record)];
        let mut network_idr = None;
        for id in OutputId::ALL.into_iter().take(4) {
            if let Some(w) = &self.workers[id.index()] {
                if w.take_keyframe_request() && id != OutputId::Recorder {
                    network_idr = Some(id);
                }
            }
            if let Some(s) = self.output(id) {
                snapshot.outputs[id.index()] = (
                    s.status,
                    OutputMetrics {
                        packets_sent: s.packets,
                        bytes_sent: s.bytes,
                        bitrate_bps: s.bitrate_kbps * 1000,
                        queued: s.queued,
                        dropped_count: s.dropped,
                        reconnects: s.reconnects,
                    },
                );
                if id == OutputId::Recorder {
                    snapshot.recording = RecordingMetrics {
                        path: s.path,
                        duration_ms: s.duration_ms,
                        bytes: s.bytes,
                        free_bytes: s.free_bytes,
                        low_space: s.free_bytes < 2 * 1024 * 1024 * 1024,
                    };
                }
                if id == OutputId::Srt {
                    snapshot.srt = TransportMetrics {
                        rtt_ms: s.rtt_ms,
                        loss_pct: s.loss_pct,
                        mbps: s.mbps,
                    };
                }
            }
        }
        #[cfg(feature = "ndi")]
        {
            let n = self.ndi();
            snapshot.outputs[OutputId::Ndi.index()] = (
                if self.raw.active.load(Ordering::Acquire) {
                    OutputStatus::Running
                } else {
                    OutputStatus::Stopped
                },
                OutputMetrics {
                    packets_sent: n.frames,
                    bytes_sent: n.bytes,
                    queued: n.queued,
                    dropped_count: n.dropped,
                    ..OutputMetrics::default()
                },
            );
        }
        if let Some(id) = network_idr {
            self.encoders.request_keyframe_for(id)?;
        }
        result
    }

    fn finish_worker(&mut self, id: OutputId, deadline: Instant) -> Result<(), MediaError> {
        let Some(mut out) = self.workers[id.index()].take() else {
            return Ok(());
        };
        let result = out.stop_until(deadline);
        self.last[id.index()] = Some(out.stats());
        result
    }

    /// # Errors
    /// Propagates encoder drain, transport or finalization errors.
    pub fn stop_output(&mut self, id: OutputId) -> Result<(), MediaError> {
        #[cfg(feature = "ndi")]
        if id == OutputId::Ndi {
            self.raw.active.store(false, Ordering::Release);
            let output = self.raw.sender.lock().take();
            if let Some(mut worker) = output {
                let result = worker.stop();
                self.last_ndi = worker.stats();
                return result;
            }
            return Ok(());
        }
        if self
            .workers
            .get(id.index())
            .ok_or(MediaError::UnsupportedFormat)?
            .is_none()
        {
            return Ok(());
        }
        let deadline = Instant::now() + STOP_BUDGET;
        self.encoders
            .detach(id)
            .and(self.finish_worker(id, deadline))
    }

    /// Flush both encoders before disconnecting any of their sinks.
    /// # Errors
    /// Joins all workers, retaining the first error.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        let deadline = Instant::now() + STOP_BUDGET;
        std::thread::scope(|scope| {
            let mut joins = Vec::new();
            #[cfg(feature = "ndi")]
            {
                self.raw.active.store(false, Ordering::Release);
                let last = &mut self.last_ndi;
                let output = self.raw.sender.lock().take();
                if let Some(mut out) = output {
                    joins.push(scope.spawn(move || {
                        let stop = out.stop_until(deadline);
                        *last = out.stats();
                        stop
                    }));
                }
            }
            let mut result = self.encoders.stop();
            tracing::debug!(
                remaining_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
                "encoders drained"
            );
            for (slot, last) in self.workers.iter_mut().zip(&mut self.last) {
                if let Some(mut out) = slot.take() {
                    joins.push(scope.spawn(move || {
                        let stop = out.stop_until(deadline);
                        *last = Some(out.stats());
                        stop
                    }));
                }
            }
            for handle in joins {
                result = result.and(handle.join().unwrap_or(Err(MediaError::Disconnected)));
            }
            result
        })
    }
}

impl Drop for Broadcast {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn metrics(s: &EncoderStats) -> EncodeMetrics {
    EncodeMetrics {
        backend: s.backend.map(|b| match b {
            VideoBackend::Nvenc => "h264_nvenc",
            VideoBackend::X264 => "libx264",
            VideoBackend::Qsv => "h264_qsv",
            VideoBackend::Amf => "h264_amf",
        }),
        audio_codec: s.active.then_some(s.aac),
        avg_ms: s.window_avg_ms,
        p99_ms: s.window_p99_ms,
        bitrate_kbps: s.bitrate_kbps,
        dropped_audio: s.dropped_audio,
        dropped_video: s.dropped_video,
        clipped_samples: s.clipped_samples,
    }
}
