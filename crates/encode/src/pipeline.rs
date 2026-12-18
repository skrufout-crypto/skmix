//! Independent codec owners. Only a short sender swap is shared with the
//! mixer. Device probing, initialisation, flushing and joins are off that path.
use crate::{options::Usage, CodecConfig, PacketQueue, VideoEncoder};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::{Mutex, MutexGuard, RwLock};
use skmix_config::{EncodeConfig, RecordingMode, StreamFpsMode, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    AudioBusId, AudioFrame, EncodedPacket, FramePool, FrameRate, MediaError, OutputId, StreamKind,
    VideoFrame,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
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
// P7 with lookahead can still own 39 frames at EOS. Allow a replacement
// encoder the same flush budget as a local one, leaving time for teardown.
pub(crate) const DRAIN_LIMIT: Duration = Duration::from_millis(350);
const STOP_LIMIT: Duration = Duration::from_millis(450);
type Routes = [Option<Destination>; 4];

struct Destination {
    token: u64,
    queue: PacketQueue,
    submitted_before_attach: i64,
    started: AtomicBool,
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
    Share(Instant, Sender<Result<(), MediaError>>),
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

/// A lane's cadence and sender are published atomically. Staging the next
/// session cannot change the timing of an already attached muxer.
struct Ingress {
    sender: Sender<Work>,
    mode: StreamFpsMode,
    fps: FrameRate,
    seen: AtomicBool,
    latest_pts: AtomicI64,
    handover: Option<FramePool>,
}

impl Ingress {
    fn new(sender: Sender<Work>, mode: StreamFpsMode, fps: FrameRate) -> Self {
        Self {
            sender,
            mode,
            fps,
            seen: AtomicBool::new(false),
            latest_pts: AtomicI64::new(i64::MIN),
            handover: None,
        }
    }

    fn select<'a>(
        &self,
        native: &'a VideoFrame,
        stream: Option<&'a VideoFrame>,
    ) -> Result<Option<&'a VideoFrame>, MediaError> {
        if self.mode.is_native() {
            let frame = stream.unwrap_or(native);
            if frame.pts != native.pts {
                return Err(MediaError::InvalidConfig("unaligned stream PTS".into()));
            }
            return Ok(Some(frame));
        }
        // Use the common clock, not the number of frames in this queue.
        // A late attach or lost tick must never invert the phase of a pair.
        let period = self.fps.pts_increment_90khz();
        let phase = native.pts.0.rem_euclid(period);
        if phase != 0 && phase != period / 2 {
            return Err(MediaError::InvalidConfig("unaligned Program PTS".into()));
        }
        let frame = if self.mode == StreamFpsMode::HalfRateDecimate {
            if phase != 0 {
                return Ok(None);
            }
            stream.unwrap_or(native)
        } else {
            let first = !self.seen.swap(true, Ordering::Relaxed);
            // The first half of a pair may predate the first subscription.
            if phase == 0 || (first && stream.is_none()) {
                return Ok(None);
            }
            stream.ok_or(MediaError::UnsupportedFormat)?
        };
        if frame.pts.0.checked_add(phase) != Some(native.pts.0) {
            return Err(MediaError::InvalidConfig("unaligned stream PTS".into()));
        }
        Ok(Some(frame))
    }
}

#[derive(Default)]
struct Lane {
    tx: RwLock<Option<Ingress>>,
    outputs: RwLock<Routes>,
    boundary: Mutex<RecordBoundary>,
    // Reserve only this SRT lane while the codec owner promotes it.
    promotion: Mutex<Option<Instant>>,
    meter: Mutex<EncoderStats>,
    key: AtomicBool,
    // Coalesce edits without consuming a video/audio slot.
    requested: Mutex<Option<crate::BitrateRequest>>,
    lost_v: AtomicU64,
    lost_a: AtomicU64,
    clips: AtomicU64,
}
impl Lane {
    // A cold QSV session can take 1s to open after the old GOP is
    // drained. The mixer has just 16 Program buffers. Copy only during a
    // slow hardware handover, using temporary storage owned by this lane.
    fn begin_handover(&self, backend: VideoBackend) -> bool {
        let fraction = match backend {
            VideoBackend::Qsv => 3,
            VideoBackend::MediaFoundation => 1,
            _ => return false,
        };
        let Some(fps) = self.tx.read().as_ref().map(|t| t.fps.fps_num()) else {
            return false;
        };
        let capacity = (fps * fraction).div_ceil(3) as usize;
        let spare = FramePool::new("encoder-handover", capacity, 2048 * 1620);
        if let Some(tx) = self.tx.write().as_mut() {
            tx.handover = Some(spare);
        }
        true
    }

    fn end_handover(&self) {
        // Never allocate or release the payloads under the ingress lock.
        let spare = self.tx.write().as_mut().and_then(|tx| tx.handover.take());
        drop(spare);
    }

    fn share_if_srt_only(&self, ctrl: &mut MutexGuard<'_, Controller>) -> Result<(), MediaError> {
        let routes = self.outputs.read();
        if routes[OutputId::Srt.index()].is_none() || routes.iter().flatten().count() != 1 {
            return Ok(());
        }
        drop(routes);
        let mut reserved = self.promotion.lock();
        if reserved.is_some() {
            return Err(MediaError::QueueFull);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let (ack, result) = bounded(1);
        self.tx
            .read()
            .as_ref()
            .ok_or(MediaError::Disconnected)?
            .sender
            .try_send(Work::Share(deadline, ack))
            .map_err(|e| match e {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            })?;
        *reserved = Some(deadline);
        drop(reserved);
        // Shutdown and final detachment must remain able to revoke the
        // reservation and drain the worker while this caller is waiting.
        let answer = MutexGuard::unlocked(ctrl, || result.recv_deadline(deadline));
        let mut reserved = self.promotion.lock();
        if *reserved != Some(deadline) {
            return Err(MediaError::Disconnected);
        }
        *reserved = None;
        match answer {
            Ok(result) => result,
            Err(error) if error.is_timeout() => Err(MediaError::Timeout),
            Err(_) => Err(MediaError::Disconnected),
        }
    }

    fn promotion_active(&self, deadline: Instant) -> bool {
        *self.promotion.lock() == Some(deadline) && Instant::now() < deadline
    }

    fn send(
        &self,
        build: impl FnOnce(&Ingress) -> Result<Option<Work>, MediaError>,
        dropped: &AtomicU64,
    ) -> Result<(), MediaError> {
        let guard = self.tx.read();
        let Some(tx) = guard.as_ref() else {
            return Ok(());
        };
        let Some(mut work) = build(tx).inspect_err(|_| {
            dropped.fetch_add(1, Ordering::Relaxed);
        })?
        else {
            return Ok(());
        };
        let pts = match &mut work {
            Work::Video(frame, _, _) => {
                if let Some(mut lease) = tx.handover.as_ref().and_then(FramePool::try_acquire) {
                    if let (Some(dst), Some(src)) = (
                        lease.as_mut_slice().get_mut(..frame.valid_bytes),
                        frame.buffer.as_slice().get(..frame.valid_bytes),
                    ) {
                        dst.copy_from_slice(src);
                        frame.buffer = lease.into_shared();
                    }
                }
                Some(frame.pts.0)
            }
            _ => None,
        };
        tx.sender.try_send(work).map_err(|error| {
            if matches!(error, TrySendError::Full(Work::Video(_, _, true))) {
                self.key.store(true, Ordering::Release);
            }
            dropped.fetch_add(1, Ordering::Relaxed);
            match error {
                TrySendError::Full(_) => MediaError::QueueFull,
                TrySendError::Disconnected(_) => MediaError::Disconnected,
            }
        })?;
        if let Some(pts) = pts {
            tx.latest_pts.store(pts, Ordering::Relaxed);
        }
        Ok(())
    }

    fn subscribe(&self, id: OutputId, token: u64, queue: PacketQueue, tx: Option<Ingress>) {
        // Taking the write guard pairs with send's read guard. No video
        // submission can slip between this PTS cut and the IDR request.
        let mut active = self.tx.write();
        let submitted_before_attach = active.as_ref().map_or(i64::MIN, |ingress| {
            ingress.latest_pts.load(Ordering::Relaxed)
        });
        self.outputs.write()[id.index()] = Some(Destination {
            token,
            queue,
            submitted_before_attach,
            started: AtomicBool::new(false),
        });
        self.key.store(true, Ordering::Release);
        if tx.is_some() {
            *active = tx;
        }
    }

    fn emit(&self, packet: &Arc<EncodedPacket>, recipients: Option<[u64; 4]>) {
        for (index, route) in self.outputs.read().iter().enumerate() {
            let Some(dest) = route else { continue };
            if recipients.is_some_and(|tokens| tokens[index] != dest.token) {
                continue;
            }
            // Lookahead and pending work can still produce pictures from
            // the previous GOP, including an older IDR. Only a new route
            // waits for a fresh IDR. Existing destinations stay continuous.
            let started = dest.started.load(Ordering::Relaxed);
            if !started
                && (packet.kind != StreamKind::VideoH264
                    || !packet.is_keyframe
                    || packet.pts.0 <= dest.submitted_before_attach)
            {
                continue;
            }
            if index == OutputId::Recorder.index() && !self.boundary.lock().accept(packet) {
                continue;
            }
            // The individual queue records overflow. Never retry a failed
            // write here: a slow receiver must not inhibit another receiver.
            if dest.queue.try_push(packet.clone()).is_ok() && !started {
                dest.started.store(true, Ordering::Relaxed);
            }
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
        self.video_lanes().contains(&true)
    }

    /// Sample before packing. Stream (including shared recording), then
    /// independent recording. Never block the clock on an output change.
    #[must_use]
    pub fn video_lanes(&self) -> [bool; 2] {
        self.lanes
            .each_ref()
            .map(|lane| lane.tx.try_read().is_none_or(|tx| tx.is_some()))
    }
    /// # Errors
    /// A busy or failed encoder rejected the frame. Other lanes still receive it.
    pub fn try_video(&self, frame: &VideoFrame) -> Result<(), MediaError> {
        self.try_video_pair(frame, None)
    }

    /// Submit every Program tick. GPU Blend supplies the result of a pair
    /// alongside the second tick, timestamped at the first one. Decimation
    /// and native streaming share Program unless a stream frame was supplied.
    /// # Errors
    /// Reports a missing blend, invalid PTS or lane pressure independently
    /// of delivery to the native recording lane.
    pub fn try_video_pair(
        &self,
        native: &VideoFrame,
        stream: Option<&VideoFrame>,
    ) -> Result<(), MediaError> {
        self.try_video_lanes(native, stream, [true; 2])
    }

    /// Route a completed GPU readback only to the lanes it was packed for.
    /// A newly attached consumer must not get a previous tick's other dither.
    /// # Errors
    /// See [`Self::try_video_pair`].
    pub fn try_video_lanes(
        &self,
        native: &VideoFrame,
        stream: Option<&VideoFrame>,
        lanes: [bool; 2],
    ) -> Result<(), MediaError> {
        // Associate a request with the first submission *after* the command.
        // Already queued frames can then finish without moving the IDR back.
        let mut result = Ok(());
        for ((l, enabled), alternate) in self.lanes.iter().zip(lanes).zip([stream, None]) {
            if !enabled {
                continue;
            }
            result = result.and(l.send(
                |tx| {
                    let Some(selected) = tx.select(native, alternate)? else {
                        return Ok(None);
                    };
                    let mut frame = selected.clone();
                    if !tx.mode.is_native() {
                        frame.format.source_fps = Some(f64::from(tx.fps.fps_num()));
                    }
                    Ok(Some(Work::Video(
                        frame,
                        Instant::now(),
                        l.key.swap(false, Ordering::AcqRel),
                    )))
                },
                &l.lost_v,
            ));
        }
        result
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
    config: Arc<Mutex<CodecConfig>>,
    packets_done: Receiver<bool>,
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
    fn check_rates(cfg: &EncodeConfig, fps: FrameRate, audio_kbps: u32) -> Result<(), MediaError> {
        if !cfg.stream_fps_mode.supports(fps) {
            return Err(MediaError::InvalidConfig(
                "half-rate streaming requires a 50p or 60p project".into(),
            ));
        }
        if !(128..=320).contains(&audio_kbps) {
            return Err(MediaError::InvalidConfig(
                "AAC bitrate outside 128..320 kbps".into(),
            ));
        }
        Ok(())
    }

    /// No codecs or threads are started until a sink attaches.
    /// # Errors
    /// Rejects unsupported project/stream combinations or AAC rates.
    pub fn new(cfg: &EncodeConfig, fps: FrameRate, audio_kbps: u32) -> Result<Self, MediaError> {
        Self::check_rates(cfg, fps, audio_kbps)?;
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
                    .sender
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
    /// Rejects unsupported project/stream combinations or AAC rates.
    pub fn configure(&mut self, cfg: &EncodeConfig, audio_kbps: u32) -> Result<(), MediaError> {
        Self::check_rates(cfg, self.fps, audio_kbps)?;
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
                tracing::warn!(
                    timed_out = matches!(error, MediaError::Timeout),
                    "retired encoder exited with an error"
                );
            }
        }
        if slot.as_ref().is_some_and(|worker| worker.failed(lane)) {
            return Err(MediaError::Disconnected);
        }
        if lane.outputs.read()[id.index()].is_some() {
            return Err(MediaError::InvalidConfig("output already attached".into()));
        }
        lane.share_if_srt_only(&mut ctrl)?;
        if ctrl.stopped || ctrl.workers[index].as_ref().is_some_and(|w| w.failed(lane)) {
            return Err(MediaError::Disconnected);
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
            let mut config = worker.config.lock().clone();
            config.audio_kbps = audio.bitrate;
            config.audio_extradata = audio.data;
            (config, None)
        } else {
            let mode = if index == 0 {
                self.cfg.stream_fps_mode
            } else {
                StreamFpsMode::ProjectNative
            };
            let fps = mode.output_fps(self.fps);
            let mut profile = profile.clone();
            if !mode.is_native() {
                profile.keyint_sec = 2;
            }
            let usage = if index == 1 {
                Usage::Archive
            } else if id == OutputId::Srt {
                Usage::TransportStream
            } else {
                Usage::Shared
            };
            let (worker, tx) =
                spawn(lane, profile, fps, audio, index, usage).inspect_err(|_| {
                    let _ = self.handle.audio.remove(id);
                })?;
            let config = worker.config.lock().clone();
            *slot = Some(worker);
            (config, Some(Ingress::new(tx, mode, fps)))
        };
        if id == OutputId::Recorder {
            *lane.boundary.lock() = RecordBoundary::default();
        }
        lane.subscribe(id, token, queue, tx);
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
    /// Last detachment drains delayed packets for at most 350 ms. A timeout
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
        lane.promotion.lock().take();
        let audio = self.handle.audio.remove(id);
        lane.tx.write().take();
        audio.and(join(&mut ctrl.workers[index], lane, deadline))
    }

    /// # Errors
    /// Signals input backpressure or a disconnected worker.
    pub fn try_video(&self, frame: &VideoFrame) -> Result<(), MediaError> {
        self.handle.try_video(frame)
    }
    /// See [`EncodeHandle::try_video_pair`].
    /// # Errors
    /// Reports missing frames, timing errors or lane pressure.
    pub fn try_video_pair(
        &self,
        native: &VideoFrame,
        stream: Option<&VideoFrame>,
    ) -> Result<(), MediaError> {
        self.handle.try_video_pair(native, stream)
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

    /// Drain all packets within 350 ms. Once all packets are ready, native
    /// teardown may continue up to 450 ms from the beginning of shutdown.
    /// # Errors
    /// Reports codec or thread failure, or a missed shared deadline.
    pub fn stop(&self) -> Result<(), MediaError> {
        self.stop_with_drain(Instant::now() + STOP_LIMIT, || {})
    }

    /// Launch sink shutdown once the last packets are queued. Native codec
    /// destruction can then overlap the network drain and file trailer.
    /// The callback must return promptly and must not re-enter this pipeline.
    /// # Errors
    /// Reports codec or thread failure, or a missed shared deadline. On
    /// failure the callback runs after the affected routes are revoked.
    pub fn stop_with_drain(
        &self,
        deadline: Instant,
        start_outputs: impl FnOnce(),
    ) -> Result<(), MediaError> {
        let started = Instant::now();
        let drain_by = deadline.min(started + DRAIN_LIMIT);
        let mut ctrl = self.control.lock();
        let first = !ctrl.stopped;
        ctrl.stopped = true;
        for lane in &self.handle.lanes {
            lane.promotion.lock().take();
        }
        let audio_start = Instant::now();
        let audio = ctrl.audio.stop(&self.handle.audio, drain_by);
        if first || audio.is_err() {
            tracing::info!(
                elapsed_us = audio_start.elapsed().as_micros(),
                lock_us = audio_start.duration_since(started).as_micros(),
                limit_us = DRAIN_LIMIT.as_micros(),
                ok = audio.is_ok(),
                timed_out = matches!(&audio, Err(MediaError::Timeout)),
                "AAC drain"
            );
        }
        for lane in &self.handle.lanes {
            lane.tx.write().take();
        }
        let flushed = audio.is_ok()
            && ctrl.workers.iter().flatten().all(|worker| {
                !worker.retiring && worker.packets_done.recv_deadline(drain_by) == Ok(true)
            });
        if flushed {
            start_outputs();
            self.join_workers(&mut ctrl, started, deadline.min(started + STOP_LIMIT))
        } else {
            // A failed or tardy producer must not write into a closing sink.
            // Preserve the original deadline, quarantine and first error.
            let result = audio.and(self.join_workers(&mut ctrl, started, drain_by));
            start_outputs();
            result
        }
    }

    fn join_workers(
        &self,
        ctrl: &mut Controller,
        started: Instant,
        deadline: Instant,
    ) -> Result<(), MediaError> {
        let mut result = Ok(());
        for (i, (worker, lane)) in ctrl.workers.iter_mut().zip(&self.handle.lanes).enumerate() {
            let joining = Instant::now();
            let active = worker.is_some();
            let joined = join(worker, lane, deadline);
            if active {
                tracing::info!(
                    lane = ["stream", "record"][i],
                    budget_us = deadline.saturating_duration_since(joining).as_micros(),
                    elapsed_us = joining.elapsed().as_micros(),
                    total_us = started.elapsed().as_micros(),
                    ok = joined.is_ok(),
                    timed_out = matches!(&joined, Err(MediaError::Timeout)),
                    "video encoder join"
                );
            }
            result = result.and(joined);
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
            let pending = lane
                .meter
                .try_lock()
                .map(|s| s.frames.saturating_sub(s.video_packets));
            tracing::warn!(
                worker = w.join.thread().name().unwrap_or("video"),
                retiring = w.retiring,
                deadline_expired = remaining.is_zero(),
                pending_video = ?pending,
                "encoder drain incomplete"
            );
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
    usage: Usage,
) -> Result<(Worker, Sender<Work>), MediaError> {
    // Each pending video tick can also produce a packet on three buses.
    let depth = match profile.backend {
        VideoBackend::Qsv | VideoBackend::Auto => 60,
        VideoBackend::MediaFoundation => 32,
        _ => MAX_PENDING,
    };
    let (tx, rx) = bounded(depth * 4);
    let (startup, ready) = bounded(1);
    let (drained, packets_done) = bounded(1);
    let shared = lane.clone();
    let join = thread::Builder::new()
        .name(["stream-encoder", "record-encoder"][index].into())
        .spawn(move || {
            let mut video = VideoEncoder::with_usage(&profile, fps, usage)?;
            let mut meter = Meter::new(video.backend(), &video, &audio, fps);
            *shared.meter.lock() = meter.stats.clone();
            let config = Arc::new(Mutex::new(CodecConfig {
                fps,
                video_extradata: video.extradata().to_vec(),
                audio_extradata: audio.data,
                video_kbps: profile.bitrate_kbps,
                audio_kbps: audio.bitrate,
            }));
            startup
                .send(config.clone())
                .map_err(|_| MediaError::Disconnected)?;
            let result = run(&shared, &rx, &mut video, &mut meter, &config);
            meter.stats.active = false;
            *shared.meter.lock() = meter.stats.clone();
            // run has emitted all delayed video and the remaining AAC tail.
            // Release native objects only on this thread, after notification.
            let _ = drained.send(result.is_ok());
            let teardown = Instant::now();
            drop(video);
            tracing::info!(
                worker = ["stream", "record"][index],
                elapsed_us = teardown.elapsed().as_micros(),
                "video codec released"
            );
            if let Err(ref error) = result {
                tracing::error!(
                    timed_out = matches!(error, MediaError::Timeout),
                    "encoder worker stopped"
                );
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
                packets_done,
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
    video: &mut VideoEncoder,
    meter: &mut Meter,
    config: &Mutex<CodecConfig>,
) -> Result<(), MediaError> {
    let mut staging = false;
    for event in rx {
        match event {
            Work::Video(frame, at, key) => {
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
                meter.begin(frame.pts, at);
                let start = Instant::now();
                let changing = video.reconfig_pending();
                if !staging && video.replacing(key) {
                    staging = lane.begin_handover(video.backend());
                }
                video.encode(&frame, key, |pkt| meter.video(lane, pkt))?;
                if changing && !video.reconfig_pending() {
                    // A CBR change can replace the HRD in SPS. Late
                    // subscribers need that header along with the new rate.
                    let mut cfg = config.lock();
                    cfg.video_kbps = video.bitrate_kbps();
                    cfg.video_extradata = video.extradata().to_vec();
                }
                meter.sync_rate(video);
                meter.frame_done(start.elapsed());
            }
            Work::Audio(unit) => meter.audio(lane, unit),
            Work::Share(deadline, ack) => {
                if !staging && video.dedicated_ts() && lane.promotion_active(deadline) {
                    staging = lane.begin_handover(video.backend());
                }
                // A stale request must never drain a still-live SRT stream.
                // Check again after any temporary handover pool allocation.
                if lane.promotion_active(deadline) {
                    let accepted = video.share(|pkt| meter.video(lane, pkt))?;
                    {
                        let mut cfg = config.lock();
                        cfg.video_kbps = video.bitrate_kbps();
                        cfg.video_extradata = video.extradata().to_vec();
                    }
                    meter.sync_rate(video);
                    // attach() can read telemetry as soon as the acknowledgement
                    // arrives, including when there are no subsequent frames.
                    *lane.meter.lock() = meter.stats.clone();
                    let _ = ack.send(if accepted {
                        Ok(())
                    } else {
                        Err(MediaError::UnsupportedFormat)
                    });
                } else {
                    let _ = ack.send(Err(MediaError::Timeout));
                }
            }
            Work::Preroll(ack) => {
                let _ = ack.send(video.preroll());
            }
        }
        if staging && rx.len() < 4 {
            lane.end_handover();
            staging = false;
        }
        *lane.meter.lock() = meter.stats.clone();
    }
    let flush = Instant::now();
    let thread = thread::current();
    let worker = thread.name().unwrap_or("video");
    tracing::info!(
        worker,
        pending_video = meter.stats.frames.saturating_sub(meter.stats.video_packets),
        "video flush started"
    );
    let flushed = video.flush(|pkt| meter.video(lane, pkt));
    tracing::info!(
        worker,
        elapsed_us = flush.elapsed().as_micros(),
        pending_video = meter.stats.frames.saturating_sub(meter.stats.video_packets),
        ok = flushed.is_ok(),
        timed_out = matches!(&flushed, Err(MediaError::Timeout)),
        "video flush finished"
    );
    flushed?;
    meter.finish(lane);
    Ok(())
}
