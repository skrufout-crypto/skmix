//! Control plane for a live session. Pass the single returned sink to the
//! mixer thread. Device opens, joins and telemetry collection stay on the
//! controller thread. Every consumer has its own queue.
#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
use crate::sdi_out::{SdiOutput, SdiStats};
#[cfg(feature = "ndi")]
use crate::{NdiOutput, NdiStats};
use crate::{OutputStats, OutputWorker};
use encode::{EncodeHandle, EncodePipeline, EncodeStats, EncoderStats};
use mixer::{MixerSink, ProgramFrame};
use skmix_config::{AppConfig, OutputsConfig, VideoBackend};
use skmix_core::{
    AudioBusId, AudioFrame, BoundedPacketQueue, ControlCommand, EncodeMetrics, MediaError,
    OutputId, OutputMetrics, OutputStatus, RecordingMetrics, TelemetrySnapshot, TransportMetrics,
};
use std::time::{Duration, Instant};
#[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
#[path = "live_raw.rs"]
mod raw;
#[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
use raw::{RawControl, RawSink};

#[cfg(all(test, feature = "ndi", feature = "decklink", decklink_output_mock))]
#[path = "live_shared_test.rs"]
mod shared_test;

#[cfg(any(
    feature = "ndi",
    feature = "decklink",
    feature = "aja-ntv2",
    feature = "hdmi"
))]
#[path = "live_bus.rs"]
mod bus;

const STOP_BUDGET: Duration = Duration::from_millis(485);

// 60p + 48 kHz AAC use at most 107 packets per second on average.
// Only the recorder needs headroom for multi-second disk stalls. All
// consumers still read immediately and have the same shutdown budget.
const fn packet_slots(id: OutputId) -> usize {
    match id {
        OutputId::Recorder => 1024,
        OutputId::Rtmp1 | OutputId::Rtmp2 => 512,
        _ => 180,
    }
}

fn stop_step(
    component: &'static str,
    output: Option<OutputId>,
    deadline: Instant,
    action: impl FnOnce() -> Result<(), MediaError>,
) -> Result<(), MediaError> {
    let start = Instant::now();
    let result = action();
    let end = Instant::now();
    tracing::info!(
        component,
        ?output,
        budget_us = deadline.saturating_duration_since(start).as_micros(),
        elapsed_us = end.duration_since(start).as_micros(),
        remaining_us = deadline.saturating_duration_since(end).as_micros(),
        ok = result.is_ok(),
        timed_out = matches!(&result, Err(MediaError::Timeout)),
        "broadcast shutdown step"
    );
    result
}

/// Only this half runs in the hot path. Pairing of raw tracks is shared
/// across all uncompressed consumers, separately from the packet encoder.
pub struct ProgramSink {
    encoder: EncodeHandle,
    #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
    raw: RawSink,
    #[cfg(feature = "hdmi")]
    hdmi: Option<crate::hdmi_out::HdmiFeed>,
    #[cfg(feature = "hdmi")]
    hdmi_bus: bus::Ramp,
}

#[cfg(feature = "hdmi")]
impl ProgramSink {
    /// The window and the event loop stay on the application thread.
    pub fn set_hdmi(&mut self, feed: Option<crate::hdmi_out::HdmiFeed>) {
        self.hdmi_bus.reset();
        self.hdmi = feed;
    }
}

impl MixerSink for ProgramSink {
    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    fn early_delivery(&self) -> bool {
        self.raw.scheduled()
    }

    fn wants_nv12(&self) -> bool {
        self.encoder.needs_video()
    }

    fn nv12_lanes(&self) -> [bool; 2] {
        self.encoder.video_lanes()
    }

    fn wants_uyvy(&self) -> Option<bool> {
        #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
        return Some(self.raw.active());
        #[cfg(not(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2")))]
        Some(false)
    }

    fn video(&mut self, frame: ProgramFrame) {
        let _ =
            self.encoder
                .try_video_lanes(&frame.nv12, frame.stream_nv12.as_ref(), frame.nv12_lanes);
        #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
        self.raw.video(frame.uyvy);
    }

    fn audio(&mut self, frame: AudioFrame) {
        self.audio_buses([frame.clone(), frame.clone(), frame]);
    }
    fn audio_buses(&mut self, frames: [AudioFrame; 3]) {
        let _ = self.encoder.try_audio_buses(&frames);
        #[cfg(feature = "hdmi")]
        if let Some(feed) = &self.hdmi {
            if let Ok(frame) = self.hdmi_bus.select(&frames) {
                let _ = feed.submit_audio(&frame);
            }
        }
        #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
        self.raw.audio(frames);
    }

    #[cfg(feature = "hdmi")]
    fn views(&mut self, views: mixer::GpuViews) {
        if let Some(feed) = &self.hdmi {
            feed.submit_views(views);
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
    #[cfg(any(feature = "srt", feature = "ndi"))]
    runtime: crate::RuntimeGuards,
    #[cfg(any(
        feature = "ndi",
        feature = "decklink",
        feature = "aja-ntv2",
        feature = "hdmi"
    ))]
    routes: bus::Routes,
    #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
    raw: RawControl,
    fps: skmix_core::FrameRate,
    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    last_sdi: SdiStats,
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
        #[cfg(any(
            feature = "ndi",
            feature = "decklink",
            feature = "aja-ntv2",
            feature = "hdmi"
        ))]
        let routes = bus::Routes::new(&cfg.outputs);
        let encoders =
            EncodePipeline::new(&cfg.encode, cfg.project.fps, cfg.audio.aac_bitrate_kbps)?;
        #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
        let (raw, consumer) = RawControl::new(&routes);
        let sink = ProgramSink {
            encoder: encoders.handle(),
            #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
            raw: consumer,
            #[cfg(feature = "hdmi")]
            hdmi: None,
            #[cfg(feature = "hdmi")]
            hdmi_bus: bus::Ramp::new(OutputId::Hdmi, &routes),
        };
        Ok((
            Self {
                encoders,
                cfg: cfg.outputs.clone(),
                workers: std::array::from_fn(|_| None),
                last: std::array::from_fn(|_| None),
                #[cfg(any(feature = "srt", feature = "ndi"))]
                runtime: crate::RuntimeGuards::default(),
                #[cfg(any(
                    feature = "ndi",
                    feature = "decklink",
                    feature = "aja-ntv2",
                    feature = "hdmi"
                ))]
                routes,
                #[cfg(any(feature = "ndi", feature = "decklink", feature = "aja-ntv2"))]
                raw,
                fps: cfg.project.fps,
                #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
                last_sdi: SdiStats::default(),
                #[cfg(feature = "ndi")]
                last_ndi: NdiStats::default(),
                stopped: false,
            },
            sink,
        ))
    }

    /// Apply a validated draft without restarting existing transports.
    /// New addresses, recording paths and encoder profiles are picked up at
    /// the next start. The audio route of each live output changes now.
    /// # Errors
    /// Changing the project clock requires restarting the session. A failed
    /// bus activation leaves that destination on its previous mix.
    pub fn configure(&mut self, cfg: &AppConfig) -> Result<(), MediaError> {
        if self.fps != cfg.project.fps {
            return Err(MediaError::InvalidConfig(
                "output session requires a fixed project clock".into(),
            ));
        }
        self.encoders
            .configure(&cfg.encode, cfg.audio.aac_bitrate_kbps)?;
        for id in OutputId::ALL {
            self.set_audio_bus(id, cfg.outputs.audio_bus(id))?;
        }
        self.cfg.clone_from(&cfg.outputs);
        Ok(())
    }

    /// # Errors
    /// A closed session or an AAC startup failure. Idle routes are staged.
    pub fn set_audio_bus(&mut self, id: OutputId, bus: AudioBusId) -> Result<(), MediaError> {
        if self.stopped {
            return Err(MediaError::Disconnected);
        }
        if self.cfg.audio_bus(id) != bus {
            if self.workers.get(id.index()).is_some_and(Option::is_some) {
                self.encoders.set_audio_bus(id, bus)?;
            }
            #[cfg(any(
                feature = "ndi",
                feature = "decklink",
                feature = "aja-ntv2",
                feature = "hdmi"
            ))]
            self.routes.set(id, bus);
            self.cfg.set_audio_bus(id, bus);
        }
        Ok(())
    }

    /// # Errors
    /// Each destination is attempted even if another cannot start.
    pub fn start_enabled(&mut self) -> Result<(), MediaError> {
        let mut result = Ok(());
        for id in OutputId::ALL.into_iter().take(6) {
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
        #[cfg(any(feature = "ndi", feature = "srt"))]
        self.runtime.ensure(id)?;
        #[cfg(feature = "ndi")]
        if id == OutputId::Ndi {
            if self.raw.ndi.read().is_none() {
                let output = NdiOutput::start_with_demand(&self.cfg.ndi, &self.raw.demand)?;
                self.raw.ndi.reset(output);
            }
            return Ok(());
        }
        #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
        if id == OutputId::Sdi {
            if self.raw.sdi.read().is_none() {
                let output =
                    SdiOutput::start_with_demand(&self.cfg.sdi, self.fps, &self.raw.demand)?;
                self.raw.sdi.reset(output);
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
        let queue = BoundedPacketQueue::new(packet_slots(id));
        let codec = self
            .encoders
            .attach_bus(id, queue.clone(), self.cfg.audio_bus(id))?;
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
            ControlCommand::SetOutputAudioBus(id, bus) => self.set_audio_bus(*id, *bus),
            ControlCommand::StartOutput(id) => self.start(*id),
            ControlCommand::StopOutput(id) => self.stop_output(*id),
            ControlCommand::RequestEncoderKeyframe => self.encoders.request_keyframe(),
            ControlCommand::SetStreamBitrateKbps(rate) => {
                self.encoders.set_stream_bitrate_kbps(*rate)
            }
            ControlCommand::SetRecordBitrateKbps(rate) => {
                self.encoders.set_record_bitrate_kbps(*rate)
            }
            _ => Err(MediaError::UnsupportedFormat),
        }
    }

    /// Complete device warmup on the owning encoder threads before clock start.
    /// # Errors
    /// Returns any preflight error from the video encoders.
    pub fn preroll(&self) -> Result<(), MediaError> {
        self.encoders.preroll()
    }

    /// Apply both active lane requests from one operator edit.
    /// # Errors
    /// An inactive encoder or invalid target rejects the complete batch.
    pub fn request_rates(
        &self,
        rates: [Option<encode::BitrateRequest>; 2],
    ) -> Result<(), MediaError> {
        self.encoders.request_rates(rates)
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
            .ndi
            .read()
            .as_ref()
            .map_or(self.last_ndi, NdiOutput::stats);
        stats.dropped += self.raw.ndi.misses();
        stats
    }

    #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
    #[must_use]
    pub fn sdi(&self) -> SdiStats {
        let mut stats = self
            .raw
            .sdi
            .read()
            .as_ref()
            .map_or(self.last_sdi, SdiOutput::stats);
        stats.dropped += self.raw.sdi.misses();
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
        #[cfg(feature = "ndi")]
        if self
            .raw
            .ndi
            .read()
            .as_ref()
            .is_some_and(|out| !out.is_running())
        {
            result = result.and(self.stop_output(OutputId::Ndi));
            self.raw.ndi.failure();
        }
        #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
        if self
            .raw
            .sdi
            .read()
            .as_ref()
            .is_some_and(|out| !out.is_running())
        {
            result = result.and(self.stop_output(OutputId::Sdi));
            self.raw.sdi.failure();
        }
        let stats = self.encoders();
        publish_bitrates(snapshot, &stats);
        let mut network_idr = None;
        for id in OutputId::ALL.into_iter().take(4) {
            if let Some(w) = &self.workers[id.index()] {
                w.set_rtmp_bitrate_kbps(stats.stream.target_kbps);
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
                self.raw
                    .ndi
                    .status(NdiOutput::is_running, "NDI worker failed"),
                OutputMetrics {
                    packets_sent: n.frames,
                    bytes_sent: n.bytes,
                    queued: n.queued,
                    dropped_count: n.dropped,
                    ..OutputMetrics::default()
                },
            );
        }
        #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
        self.raw.write_sdi(snapshot, self.sdi());
        if let Some(id) = network_idr {
            self.encoders.request_keyframe_for(id)?;
        }
        result
    }

    fn finish_worker(&mut self, id: OutputId, deadline: Instant) -> Result<(), MediaError> {
        let Some(mut out) = self.workers[id.index()].take() else {
            return Ok(());
        };
        let result = stop_step("out.stop_until", Some(id), deadline, || {
            out.stop_until(deadline)
        });
        self.last[id.index()] = Some(out.stats());
        result
    }

    /// # Errors
    /// Propagates encoder drain, transport or finalization errors.
    pub fn stop_output(&mut self, id: OutputId) -> Result<(), MediaError> {
        #[cfg(feature = "ndi")]
        if id == OutputId::Ndi {
            let output = self.raw.ndi.take();
            if let Some(mut worker) = output {
                let result = worker.stop().inspect_err(|_| self.raw.ndi.failure());
                self.last_ndi = worker.stats();
                return result;
            }
            return Ok(());
        }
        #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
        if id == OutputId::Sdi {
            if let Some(mut out) = self.raw.sdi.take() {
                let result = out.stop().inspect_err(|_| self.raw.sdi.failure());
                self.last_sdi = out.stats();
                return result;
            }
            return Ok(());
        }
        let Some(worker) = self
            .workers
            .get(id.index())
            .ok_or(MediaError::UnsupportedFormat)?
            .as_ref()
        else {
            return Ok(());
        };
        let deadline = Instant::now() + STOP_BUDGET;
        worker.begin_drain();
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
                let last = &mut self.last_ndi;
                let port = &self.raw.ndi;
                let output = self.raw.ndi.take();
                if let Some(mut out) = output {
                    joins.push(scope.spawn(move || {
                        let stop =
                            stop_step("out.stop_until", Some(OutputId::Ndi), deadline, || {
                                out.stop_until(deadline)
                            })
                            .inspect_err(|_| port.failure());
                        *last = out.stats();
                        stop
                    }));
                }
            }
            #[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
            if let Some(mut out) = self.raw.sdi.take() {
                let last = &mut self.last_sdi;
                let port = &self.raw.sdi;
                joins.push(scope.spawn(move || {
                    let result =
                        stop_step("out.stop", Some(OutputId::Sdi), deadline, || out.stop())
                            .inspect_err(|_| port.failure());
                    *last = out.stats();
                    result
                }));
            }
            for worker in self.workers.iter().flatten() {
                worker.begin_drain();
            }
            let slots = self.workers.iter_mut().zip(&mut self.last);
            let pending = &mut joins;
            let close_sinks = move || {
                for (index, (slot, last)) in slots.enumerate() {
                    if let Some(mut out) = slot.take() {
                        let id = OutputId::ALL[index];
                        pending.push(scope.spawn(move || {
                            let stop = stop_step("out.stop_until", Some(id), deadline, || {
                                out.stop_until(deadline)
                            });
                            *last = Some(out.stats());
                            stop
                        }));
                    }
                }
            };
            let mut result = stop_step("encoders.stop", None, deadline, || {
                self.encoders.stop_with_drain(deadline, close_sinks)
            });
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

fn publish_bitrates(snapshot: &mut TelemetrySnapshot, stats: &EncodeStats) {
    snapshot.active_video_encoders = stats.active_video_encoders;
    snapshot.active_aac_encoders = stats.active_aac_encoders;
    snapshot.encoders = [metrics(&stats.stream), metrics(&stats.record)];
    let stream = &stats.stream;
    snapshot.target_stream_bitrate_kbps = stream.target_kbps;
    snapshot.actual_stream_bitrate_kbps = stream.actual_kbps;
    snapshot.effective_stream_backend = if stream.active {
        stream.effective.clone()
    } else {
        None
    };
    snapshot.bitrate_reconfig_mode = stream.reconfig_mode;
    snapshot.bitrate_changes_count = stream.changes;
    snapshot.bitrate_reconfig_failures = stream.reconfig_failures;
    snapshot.bitrate_reconfig_pending = stream.active && stream.pending;
    let record = &stats.record;
    snapshot.target_record_bitrate_kbps = record.target_kbps;
    snapshot.actual_record_bitrate_kbps = record.actual_kbps;
    snapshot.effective_record_backend = if record.active {
        record.effective.clone()
    } else {
        None
    };
    snapshot.record_bitrate_reconfig_mode = record.reconfig_mode;
    snapshot.record_bitrate_changes_count = record.changes;
    snapshot.record_bitrate_reconfig_failures = record.reconfig_failures;
    snapshot.record_bitrate_reconfig_pending = record.active && record.pending;
}

fn metrics(s: &EncoderStats) -> EncodeMetrics {
    EncodeMetrics {
        backend: s.backend.map(|b| match b {
            VideoBackend::Nvenc => "h264_nvenc",
            VideoBackend::X264 => "libx264",
            VideoBackend::Qsv => "h264_qsv",
            VideoBackend::Amf => "h264_amf",
            VideoBackend::MediaFoundation => "h264_mf",
            VideoBackend::Vaapi => "h264_vaapi",
            VideoBackend::Auto => "auto",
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

#[test]
fn recorder_holds_nine_seconds_at_60p_without_expanding_network_queues() {
    use std::sync::Arc;
    let recorder = BoundedPacketQueue::new(packet_slots(OutputId::Recorder));
    let network = BoundedPacketQueue::new(packet_slots(OutputId::Rtmp1));
    assert_eq!(recorder.capacity(), 1024);
    assert_eq!(network.capacity(), 512);
    assert_eq!(packet_slots(OutputId::Rtmp2), 512);
    assert_eq!(packet_slots(OutputId::Srt), 180);

    // Pause just the file consumer, then drain its entire backlog in order.
    let burst = 9 * (60 + 47);
    for sequence in 0..burst {
        let packet = Arc::new(sequence);
        recorder.try_push(packet.clone()).unwrap();
        network.try_push(packet.clone()).unwrap();
        assert!(Arc::ptr_eq(&network.try_pop().unwrap(), &packet));
    }
    assert_eq!(recorder.len(), burst);
    for sequence in 0..burst {
        let packet = recorder.try_pop().unwrap();
        assert_eq!(Arc::try_unwrap(packet), Ok(sequence));
    }
    assert!(recorder.is_empty());
    assert_eq!(recorder.dropped_count() + network.dropped_count(), 0);
}
