//! Independent codec owners. Only a short sender swap is shared with the
//! mixer. Device probing, initialisation, flushing and joins are off that path.
use crate::{CodecConfig, PacketQueue, VideoEncoder};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::{Mutex, RwLock};
use skmix_config::{EncodeConfig, RecordingMode, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    AudioBusId, AudioFrame, EncodedPacket, FrameRate, MediaError, OutputId, StreamKind, VideoFrame,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
mod aac;
mod meter;
#[cfg(test)]
mod tests;
use meter::Meter;

const MAX_PENDING: usize = 16;
const DRAIN_LIMIT: Duration = Duration::from_millis(300);
type Routes = [Option<Destination>; 4];

struct Destination {
    token: u64,
    queue: PacketQueue,
}

#[derive(Default, Debug, Clone)]
pub struct EncoderStats {
    pub effective: Option<Arc<skmix_core::EffectiveEncodeProfile>>,
    pub target_kbps: u32,
    pub actual_kbps: u32,
    pub reconfig_mode: Option<skmix_core::BitrateReconfigMode>,
    pub changes: u64,
    pub reconfig_failures: u64,
    pub pending: bool,
    pub active: bool,
    pub backend: Option<VideoBackend>,
    pub aac: &'static str,
    pub degraded: bool,
    pub frames: u64,
    pub video_packets: u64,
    pub audio_packets: u64,
    pub dropped_video: u64,
    pub dropped_audio: u64,
    pub clipped_samples: u64,
    pub avg_ms: f64,
    pub p99_ms: f64,
    pub window_avg_ms: f64,
    pub window_p99_ms: f64,
    pub bitrate_kbps: u64,
    pub first_packet_ms: f64,
    pub first_delay_frames: u64,
    pub delay_p99_ms: f64,
    pub max_delay_frames: u64,
}

#[derive(Default, Debug, Clone)]
pub struct EncodeStats {
    pub active_video_encoders: u8,
    pub active_aac_encoders: u8,
    pub stream: EncoderStats,
    pub record: EncoderStats,
}

enum Work {
    Preroll(Sender<Result<(), MediaError>>),
    Video(VideoFrame, Instant, bool),
    Audio(aac::Unit),
}

/// When the shared recorder leaves, a reference picture may already be on
/// disk while preceding B pictures are still in the encoder. Freeze the last
/// presentation boundary and keep routing just the missing tail to this file.
#[derive(Default)]
struct RecordBoundary {
    end: Option<i64>,
    closing: bool,
    done: bool,
}

impl RecordBoundary {
    fn accept(&mut self, packet: &EncodedPacket) -> bool {
        if self.closing {
            let Some(end) = self.end else { return false };
            if packet.kind == StreamKind::VideoH264 {
                // Audio through this DTS has already been dispatched by Meter.
                self.done |= packet.dts.0 >= end;
                return packet.pts.0 < end;
            }
            return packet.pts.0.saturating_add(packet.duration_90k / 2) < end;
        }
        if packet.kind == StreamKind::VideoH264 {
            let next = packet.pts.0.saturating_add(packet.duration_90k);
            self.end = Some(self.end.map_or(next, |old| old.max(next)));
        }
        true
    }
}

#[derive(Default)]
struct Lane {
    tx: RwLock<Option<Sender<Work>>>,
    outputs: RwLock<Routes>,
    boundary: Mutex<RecordBoundary>,
    meter: Mutex<EncoderStats>,
    key: AtomicBool,
    // Coalesce edits without consuming a video/audio slot.
    requested: Mutex<Option<crate::BitrateRequest>>,
    lost_v: AtomicU64,
    lost_a: AtomicU64,
    clips: AtomicU64,
}
impl Lane {
    fn send(&self, build: impl FnOnce() -> Work, dropped: &AtomicU64) -> Result<(), MediaError> {
        let guard = self.tx.read();
        let Some(tx) = guard.as_ref() else {
            return Ok(());
        };
        tx.try_send(build()).map_err(|error| {
            if matches!(error, TrySendError::Full(Work::Video(_, _, true))) {
                self.key.store(true, Ordering::Release);
            }
            dropped.fetch_add(1, Ordering::Relaxed);
            match error {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            }
        })
    }

    fn emit(&self, packet: &Arc<EncodedPacket>, recipients: Option<[u64; 4]>) {
        for (index, route) in self.outputs.read().iter().enumerate() {
            let Some(dest) = route else { continue };
            if recipients.is_some_and(|tokens| tokens[index] != dest.token) {
                continue;
            }
            if index == OutputId::Recorder.index() && !self.boundary.lock().accept(packet) {
                continue;
            }
            // The individual queue records overflow. Never retry a failed
            // write here: a slow receiver must not inhibit another receiver.
            let _ = dest.queue.try_push(packet.clone());
        }
    }

    fn stats(&self) -> EncoderStats {
        let requested = self.requested.lock();
        let mut stats = self.meter.lock().clone();
        stats.pending |= requested.is_some();
        drop(requested);
        stats.active &= self.tx.read().is_some();
        stats.dropped_video = self.lost_v.load(Ordering::Relaxed);
        stats.clipped_samples = self.clips.load(Ordering::Relaxed);
        stats.dropped_audio = self.lost_a.load(Ordering::Relaxed);
        stats
    }
}

#[derive(Clone, Default)]
pub struct EncodeHandle {
    lanes: [Arc<Lane>; 2],
    audio: Arc<aac::Port>,
}
impl EncodeHandle {
    /// A GPU viewport needs a packed host frame only when an encoding lane
    /// has an active consumer. Conservatively keep it during startup.
    #[must_use]
    pub fn needs_video(&self) -> bool {
        self.lanes
            .iter()
            .any(|lane| lane.tx.try_read().is_none_or(|tx| tx.is_some()))
    }

    fn submit(
        &self,
        mut send: impl FnMut(&Lane) -> Result<(), MediaError>,
    ) -> Result<(), MediaError> {
        let mut result = Ok(());
        for lane in &self.lanes {
            result = result.and(send(lane));
        }
        result
    }
    /// # Errors
    /// A busy or failed encoder rejected the frame. Other lanes still receive it.
    pub fn try_video(&self, frame: &VideoFrame) -> Result<(), MediaError> {
        // Associate a request with the first submission *after* the command.
        // Already queued frames can then finish without moving the IDR back.
        self.submit(|l| {
            l.send(
                || {
                    Work::Video(
                        frame.clone(),
                        Instant::now(),
                        l.key.swap(false, Ordering::AcqRel),
                    )
                },
                &l.lost_v,
            )
        })
    }
    /// # Errors
    /// Returns per-ingest pressure or a worker failure without waiting.
    pub fn try_audio(&self, frame: &AudioFrame) -> Result<(), MediaError> {
        self.try_audio_buses(&std::array::from_fn(|_| frame.clone()))
    }

    /// Submit one aligned stereo block per bus in Master/A/B order.
    /// # Errors
    /// Rejects inconsistent timestamps, a full mailbox or a failed worker.
    pub fn try_audio_buses(&self, mix: &[AudioFrame; 3]) -> Result<(), MediaError> {
        if mix.iter().any(|f| {
            f.pts != mix[0].pts || f.num_samples_per_channel != mix[0].num_samples_per_channel
        }) {
            return Err(MediaError::InvalidAudioFormat);
        }
        self.audio.submit(mix, &self.lanes)
    }
    /// # Errors
    /// A controller may issue this before the first consumer attaches.
    /// The request is coalesced with the initial IDR.
    pub fn request_keyframe(&self) -> Result<(), MediaError> {
        for lane in &self.lanes {
            lane.key.store(true, Ordering::Release);
        }
        Ok(())
    }
}

struct Worker {
    config: CodecConfig,
    join: JoinHandle<Result<(), MediaError>>,
    retiring: bool,
}

impl Worker {
    fn failed(&self, lane: &Lane) -> bool {
        self.retiring || self.join.is_finished() || !lane.meter.lock().active
    }
}

struct Controller {
    token: u64,
    audio: aac::Owner,
    workers: [Option<Worker>; 2],
    stopped: bool,
}

pub struct EncodePipeline {
    cfg: EncodeConfig,
    fps: FrameRate,
    audio_kbps: u32,
    handle: EncodeHandle,
    control: Mutex<Controller>,
}

impl EncodePipeline {
    /// No codecs or threads are started until a sink attaches.
    /// # Errors
    /// Rejects unsupported AAC rates.
    pub fn new(cfg: &EncodeConfig, fps: FrameRate, audio_kbps: u32) -> Result<Self, MediaError> {
        if !(128..=320).contains(&audio_kbps) {
            return Err(MediaError::InvalidConfig(
                "AAC bitrate outside 128..320 kbps".into(),
            ));
        }
        Ok(Self {
            cfg: cfg.clone(),
            fps,
            audio_kbps,
            handle: EncodeHandle::default(),
            control: Mutex::new(Controller {
                workers: [None, None],
                audio: aac::Owner::default(),
                token: 0,
                stopped: false,
            }),
        })
    }
    #[must_use]
    pub fn handle(&self) -> EncodeHandle {
        self.handle.clone()
    }
    #[must_use]
    pub fn stats(&self) -> EncodeStats {
        let [stream, record] = self.handle.lanes.each_ref().map(|lane| lane.stats());
        EncodeStats {
            active_video_encoders: u8::from(stream.active) + u8::from(record.active),
            active_aac_encoders: self.handle.audio.count(),
            stream,
            record,
        }
    }

    /// Warm up cold QSV devices after GPU setup and before starting the clock.
    /// # Errors
    /// Reports lost workers, startup timeout or an encoder error.
    pub fn preroll(&self) -> Result<(), MediaError> {
        for lane in &self.handle.lanes {
            let stats = lane.stats();
            if stats.active && stats.backend == Some(VideoBackend::Qsv) {
                let (ack, result) = bounded(1);
                lane.tx
                    .read()
                    .as_ref()
                    .ok_or(MediaError::Disconnected)?
                    .try_send(Work::Preroll(ack))
                    .map_err(|e| match e {
                        TrySendError::Full(_) => MediaError::QueueFull,
                        TrySendError::Disconnected(_) => MediaError::Disconnected,
                    })?;
                result
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|_| MediaError::Timeout)??;
            }
        }
        Ok(())
    }

    /// Queue a frame-boundary change on the shared stream lane.
    /// # Errors
    /// Rejects invalid targets and inactive workers.
    pub fn set_stream_bitrate_kbps(&self, kbps: u32) -> Result<(), MediaError> {
        self.set_rate(0, kbps)
    }

    /// The independent archive is never implicitly routed to the shared stream.
    /// # Errors
    /// Rejects invalid targets and missing independent recording workers.
    pub fn set_record_bitrate_kbps(&self, kbps: u32) -> Result<(), MediaError> {
        self.set_rate(1, kbps)
    }

    fn set_rate(&self, index: usize, kbps: u32) -> Result<(), MediaError> {
        let mut rates = [None; 2];
        rates[index] = Some(crate::BitrateRequest {
            kbps,
            buffer: crate::BufferRequest::Keep,
        });
        self.request_rates(rates)
    }

    /// Check both owners before dispatching either edit from one settings form.
    /// No attach or detach can interleave with these checks.
    /// # Errors
    /// Invalid targets and unavailable lanes leave both requests untouched.
    pub fn request_rates(
        &self,
        rates: [Option<crate::BitrateRequest>; 2],
    ) -> Result<(), MediaError> {
        let ctrl = self.control.lock();
        for (index, rate) in rates.iter().enumerate() {
            let Some(edit) = rate else { continue };
            if !(500..=150_000).contains(&edit.kbps) {
                return Err(MediaError::InvalidConfig(
                    "bitrate outside 500..150000 kbps".into(),
                ));
            }
            if ctrl.stopped
                || ctrl.workers[index]
                    .as_ref()
                    .is_none_or(|worker| worker.failed(&self.handle.lanes[index]))
            {
                return Err(MediaError::Disconnected);
            }
        }
        for (lane, rate) in self.handle.lanes.iter().zip(rates) {
            if let Some(edit) = rate {
                *lane.requested.lock() = Some(edit);
            }
        }
        Ok(())
    }

    /// Stage new profiles for the next codec startup. Existing lanes and
    /// active recording subscriptions retain their original identities.
    /// # Errors
    /// Rejects an invalid AAC bitrate.
    pub fn configure(&mut self, cfg: &EncodeConfig, audio_kbps: u32) -> Result<(), MediaError> {
        if !(128..=320).contains(&audio_kbps) {
            return Err(MediaError::InvalidConfig(
                "AAC bitrate outside 128..320 kbps".into(),
            ));
        }
        self.cfg.clone_from(cfg);
        self.audio_kbps = audio_kbps;
        Ok(())
    }

    fn target(&self, id: OutputId) -> Result<(usize, &VideoEncodeProfile), MediaError> {
        match id {
            OutputId::Rtmp1 | OutputId::Rtmp2 | OutputId::Srt => Ok((0, &self.cfg.stream)),
            OutputId::Recorder if self.handle.lanes[0].outputs.read()[id.index()].is_some() => {
                Ok((0, &self.cfg.stream))
            }
            OutputId::Recorder if self.handle.lanes[1].outputs.read()[id.index()].is_some() => {
                Ok((1, &self.cfg.stream))
            }
            OutputId::Recorder => match &self.cfg.recording_mode {
                RecordingMode::Independent(p) => Ok((1, p)),
                RecordingMode::SameAsStream => Ok((0, &self.cfg.stream)),
            },
            _ => Err(MediaError::UnsupportedFormat),
        }
    }

    /// True for every attached output whose encoder has failed. The control
    /// loop can retire these subscriptions individually via [`Self::detach`].
    #[must_use]
    pub fn failed(&self, id: OutputId) -> bool {
        let Ok((index, _)) = self.target(id) else {
            return false;
        };
        let ctrl = self.control.lock();
        let lane = &self.handle.lanes[index];
        (ctrl.audio.failed()
            || ctrl.workers[index]
                .as_ref()
                .is_some_and(|worker| worker.failed(lane)))
            && lane.outputs.read()[id.index()].is_some()
    }

    /// # Errors
    /// Unsupported destinations and failures opening a codec are local to
    /// the attempted attachment. No native contexts cross thread boundaries.
    pub fn attach(&self, id: OutputId, queue: PacketQueue) -> Result<CodecConfig, MediaError> {
        self.attach_bus(id, queue, AudioBusId::Master)
    }

    /// Subscribe to a shared H.264 lane and the requested AAC bus.
    /// # Errors
    /// Returns codec, backpressure and configuration errors before publishing the route.
    pub fn attach_bus(
        &self,
        id: OutputId,
        queue: PacketQueue,
        bus: AudioBusId,
    ) -> Result<CodecConfig, MediaError> {
        let (index, profile) = self.target(id)?;
        let mut ctrl = self.control.lock();
        if ctrl.stopped {
            return Err(MediaError::Disconnected);
        }
        let lane = &self.handle.lanes[index];
        let slot = &mut ctrl.workers[index];
        if slot.as_ref().is_some_and(|w| w.retiring) {
            // A timed-out worker still owns the native contexts. It may
            // finish later but must never see a subsequent generation's routes.
            if slot.as_ref().is_some_and(|w| !w.join.is_finished()) {
                return Err(MediaError::Timeout);
            }
            if let Err(error) = join(slot, lane, Instant::now()) {
                tracing::warn!(%error, "retired encoder exited with an error");
            }
        }
        if slot.as_ref().is_some_and(|worker| worker.failed(lane)) {
            return Err(MediaError::Disconnected);
        }
        if lane.outputs.read()[id.index()].is_some() {
            return Err(MediaError::InvalidConfig("output already attached".into()));
        }
        ctrl.audio.start(&self.handle.audio, &self.handle.lanes)?;
        ctrl.token = ctrl.token.wrapping_add(1).max(1);
        let token = ctrl.token;
        let audio = self.handle.audio.subscribe(
            id,
            aac::Route {
                bus,
                lane: index,
                token,
            },
            self.audio_kbps,
        )?;
        let slot = &mut ctrl.workers[index];
        let (config, tx) = if let Some(worker) = slot {
            {
                let mut config = worker.config.clone();
                config.video_kbps = lane.meter.lock().target_kbps;
                (config, None)
            }
        } else {
            let (worker, tx) =
                spawn(lane, profile.clone(), self.fps, audio, index).inspect_err(|_| {
                    let _ = self.handle.audio.remove(id);
                })?;
            let config = worker.config.clone();
            *slot = Some(worker);
            (config, Some(tx))
        };
        if id == OutputId::Recorder {
            *lane.boundary.lock() = RecordBoundary::default();
        }
        lane.outputs.write()[id.index()] = Some(Destination { token, queue });
        lane.key.store(true, Ordering::Release);
        // Publish the worker only after its first destination is installed.
        if tx.is_some() {
            *lane.tx.write() = tx;
        }
        Ok(config)
    }

    /// Switch at the next complete AAC access unit, preserving video and transport state.
    /// # Errors
    /// Rejects raw destinations, detached or failed workers and codec failures.
    pub fn set_audio_bus(&self, id: OutputId, bus: AudioBusId) -> Result<(), MediaError> {
        let (index, _) = self.target(id)?;
        let ctrl = self.control.lock();
        let lane = &self.handle.lanes[index];
        let token = lane.outputs.read()[id.index()]
            .as_ref()
            .ok_or(MediaError::Disconnected)?
            .token;
        if ctrl.workers[index].as_ref().is_none_or(|w| w.failed(lane)) {
            return Err(MediaError::Disconnected);
        }
        self.handle.audio.subscribe(
            id,
            aac::Route {
                bus,
                lane: index,
                token,
            },
            self.audio_kbps,
        )?;
        Ok(())
    }

    /// # Errors
    /// Last detachment drains delayed packets for at most 300 ms. A timeout
    /// revokes the routes and prevents reuse until the worker has exited.
    pub fn detach(&self, id: OutputId) -> Result<(), MediaError> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        let (index, _) = self.target(id)?;
        let mut ctrl = self.control.lock();
        let lane = &self.handle.lanes[index];
        if lane.outputs.read()[id.index()].is_none() {
            return Ok(());
        }
        if lane.outputs.read().iter().flatten().count() > 1 {
            if id == OutputId::Recorder
                && !ctrl.workers[index].as_ref().is_some_and(|w| w.failed(lane))
            {
                let mut tail = lane.boundary.lock();
                tail.closing = true;
                tail.done = tail.end.is_none();
                drop(tail);
                // The caller is the control thread. Neither the mixer nor
                // the stream worker waits here or needs the control mutex.
                while !lane.boundary.lock().done && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            let result = self.handle.audio.remove(id);
            lane.outputs.write()[id.index()] = None;
            return result;
        }
        let audio = self.handle.audio.remove(id);
        lane.tx.write().take();
        audio.and(join(&mut ctrl.workers[index], lane, deadline))
    }

    /// # Errors
    /// Signals input backpressure or a disconnected worker.
    pub fn try_video(&self, frame: &VideoFrame) -> Result<(), MediaError> {
        self.handle.try_video(frame)
    }
    /// # Errors
    /// Signals input backpressure or a disconnected worker.
    pub fn try_audio(&self, frame: &AudioFrame) -> Result<(), MediaError> {
        self.handle.try_audio(frame)
    }
    /// # Errors
    /// Returns PCM validation or backpressure failures.
    pub fn try_audio_buses(&self, mix: &[AudioFrame; 3]) -> Result<(), MediaError> {
        self.handle.try_audio_buses(mix)
    }

    /// # Errors
    /// Propagates keyframe request failure.
    pub fn request_keyframe(&self) -> Result<(), MediaError> {
        self.handle.request_keyframe()
    }

    /// Request an IDR on the profile serving this output only. A network
    /// reconnect should not force a new GOP in an independent archive.
    /// # Errors
    /// Rejects raw destinations, detached subscriptions and failed workers.
    pub fn request_keyframe_for(&self, id: OutputId) -> Result<(), MediaError> {
        let (index, _) = self.target(id)?;
        let ctrl = self.control.lock();
        let lane = &self.handle.lanes[index];
        if ctrl.workers[index]
            .as_ref()
            .is_none_or(|worker| worker.failed(lane))
            || lane.outputs.read()[id.index()].is_none()
        {
            return Err(MediaError::Disconnected);
        }
        lane.key.store(true, Ordering::Release);
        Ok(())
    }

    /// Close both producers before joining either worker, permitting parallel
    /// drains of the lookahead buffers. Output consumers are still running.
    /// # Errors
    /// Reports codec or thread failure, or a timeout if the two workers
    /// do not finish within their shared 300 ms budget.
    pub fn stop(&self) -> Result<(), MediaError> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        let mut ctrl = self.control.lock();
        ctrl.stopped = true;
        let mut result = ctrl.audio.stop(&self.handle.audio, deadline);
        for lane in &self.handle.lanes {
            lane.tx.write().take();
        }
        for (worker, lane) in ctrl.workers.iter_mut().zip(&self.handle.lanes) {
            result = result.and(join(worker, lane, deadline));
        }
        result
    }
}

impl Drop for EncodePipeline {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn join(worker: &mut Option<Worker>, lane: &Lane, deadline: Instant) -> Result<(), MediaError> {
    let Some(w) = worker.as_mut() else {
        return Ok(());
    };
    while !w.join.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if w.retiring || remaining.is_zero() {
            // Never interrupt a native library in the middle of a call.
            // The thread retains its own Arc and releases all codecs on exit.
            w.retiring = true;
            *lane.outputs.write() = Routes::default();
            return Err(MediaError::Timeout);
        }
        thread::sleep(remaining.min(Duration::from_millis(1)));
    }
    let result = worker.take().ok_or(MediaError::Disconnected)?.join.join();
    *lane.outputs.write() = Routes::default();
    lane.meter.lock().active = false;
    result.map_err(|_| MediaError::Fatal("encoder worker panicked".into()))?
}

fn spawn(
    lane: &Arc<Lane>,
    profile: VideoEncodeProfile,
    fps: FrameRate,
    audio: aac::Header,
    index: usize,
) -> Result<(Worker, Sender<Work>), MediaError> {
    // Each pending video tick can also produce a packet on three buses.
    let depth = match profile.backend {
        VideoBackend::Qsv | VideoBackend::Auto => 32,
        _ => MAX_PENDING,
    };
    let (tx, rx) = bounded(depth * 4);
    let (startup, ready) = bounded(1);
    let shared = lane.clone();
    let join = thread::Builder::new()
        .name(["stream-encoder", "record-encoder"][index].into())
        .spawn(move || {
            let video = VideoEncoder::new(&profile, fps)?;
            let mut meter = Meter::new(video.backend(), &video, &audio, fps);
            *shared.meter.lock() = meter.stats.clone();
            startup
                .send(CodecConfig {
                    fps,
                    video_extradata: video.extradata().to_vec(),
                    audio_extradata: audio.data,
                    video_kbps: profile.bitrate_kbps,
                    audio_kbps: audio.bitrate,
                })
                .map_err(|_| MediaError::Disconnected)?;
            let result = run(&shared, &rx, video, &mut meter);
            meter.stats.active = false;
            *shared.meter.lock() = meter.stats.clone();
            if let Err(ref error) = result {
                tracing::error!(%error,"encoder worker stopped");
            }
            result
        })?;
    if let Ok(config) = ready.recv() {
        *lane.requested.lock() = None;
        lane.lost_v.store(0, Ordering::Relaxed);
        lane.lost_a.store(0, Ordering::Relaxed);
        lane.clips.store(0, Ordering::Relaxed);
        Ok((
            Worker {
                config,
                join,
                retiring: false,
            },
            tx,
        ))
    } else {
        join.join()
            .map_err(|_| MediaError::Fatal("encoder startup panicked".into()))??;
        Err(MediaError::Disconnected)
    }
}

fn run(
    lane: &Lane,
    rx: &Receiver<Work>,
    mut video: VideoEncoder,
    meter: &mut Meter,
) -> Result<(), MediaError> {
    for event in rx {
        match event {
            Work::Video(frame, at, key) => {
                if !video.reconfig_pending() {
                    let requested = lane.requested.try_lock().and_then(|mut slot| {
                        let edit = slot.take()?;
                        lane.meter.lock().pending = true;
                        Some(edit)
                    });
                    if let Some(rate) = requested {
                        if let Err(error) = video.request_rate(rate) {
                            meter.reject_rate();
                            tracing::warn!(?rate, %error, "encoder kept previous bitrate");
                        }
                    }
                }
                meter.begin(frame.pts, at);
                let start = Instant::now();
                video.encode(&frame, key, |pkt| meter.video(lane, pkt))?;
                meter.sync_rate(&video);
                meter.frame_done(start.elapsed());
            }
            Work::Audio(unit) => meter.audio(lane, unit),
            Work::Preroll(ack) => {
                let _ = ack.send(video.preroll());
            }
        }
        *lane.meter.lock() = meter.stats.clone();
    }
    video.flush(|pkt| meter.video(lane, pkt))?;
    meter.finish(lane);
    Ok(())
}
