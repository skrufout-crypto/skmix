//! Independent codec owners. Only a short sender swap is shared with the
//! mixer. Device probing, initialisation, flushing and joins are off that path.
use crate::{AudioEncoder, CodecConfig, PacketQueue, VideoEncoder};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use parking_lot::{Mutex, RwLock};
use skmix_config::{EncodeConfig, RecordingMode, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    AudioFrame, EncodedPacket, FrameRate, MediaError, OutputId, StreamKind, VideoFrame,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
mod meter;
#[cfg(test)]
mod tests;
use meter::Meter;

const MAX_PENDING: usize = 16;
const DRAIN_LIMIT: Duration = Duration::from_millis(300);
type Routes = [Option<PacketQueue>; 4];

#[derive(Default, Debug, Clone, Copy)]
pub struct EncoderStats {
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

#[derive(Default, Debug, Clone, Copy)]
pub struct EncodeStats {
    pub stream: EncoderStats,
    pub record: EncoderStats,
}

enum Work {
    Video(VideoFrame, Instant, bool),
    Audio(AudioFrame),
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
    lost_v: AtomicU64,
    lost_a: AtomicU64,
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

    fn emit(&self, packet: EncodedPacket) {
        let packet = Arc::new(packet);
        for (index, route) in self.outputs.read().iter().enumerate() {
            let Some(queue) = route else { continue };
            if index == OutputId::Recorder.index() && !self.boundary.lock().accept(&packet) {
                continue;
            }
            // The individual queue records overflow. Never retry a failed
            // write here: a slow receiver must not inhibit another receiver.
            let _ = queue.try_push(packet.clone());
        }
    }

    fn stats(&self) -> EncoderStats {
        let mut stats = *self.meter.lock();
        stats.active &= self.tx.read().is_some();
        stats.dropped_video = self.lost_v.load(Ordering::Relaxed);
        stats.dropped_audio = self.lost_a.load(Ordering::Relaxed);
        stats
    }
}

#[derive(Clone, Default)]
pub struct EncodeHandle {
    lanes: [Arc<Lane>; 2],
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
        self.submit(|l| l.send(|| Work::Audio(frame.clone()), &l.lost_a))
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
        EncodeStats {
            stream: self.handle.lanes[0].stats(),
            record: self.handle.lanes[1].stats(),
        }
    }

    fn target(&self, id: OutputId) -> Result<(usize, &VideoEncodeProfile), MediaError> {
        match id {
            OutputId::Rtmp1 | OutputId::Rtmp2 | OutputId::Srt => Ok((0, &self.cfg.stream)),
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
        ctrl.workers[index]
            .as_ref()
            .is_some_and(|worker| worker.failed(lane))
            && lane.outputs.read()[id.index()].is_some()
    }

    /// # Errors
    /// Unsupported destinations and failures opening a codec are local to
    /// the attempted attachment. No native contexts cross thread boundaries.
    pub fn attach(&self, id: OutputId, queue: PacketQueue) -> Result<CodecConfig, MediaError> {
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
        let (config, tx) = if let Some(worker) = slot {
            (worker.config.clone(), None)
        } else {
            let (worker, tx) = spawn(lane, profile.clone(), self.fps, self.audio_kbps, index)?;
            let config = worker.config.clone();
            *slot = Some(worker);
            (config, Some(tx))
        };
        if id == OutputId::Recorder {
            *lane.boundary.lock() = RecordBoundary::default();
        }
        lane.outputs.write()[id.index()] = Some(queue);
        lane.key.store(true, Ordering::Release);
        // Publish the worker only after its first destination is installed.
        if tx.is_some() {
            *lane.tx.write() = tx;
        }
        Ok(config)
    }

    /// # Errors
    /// Last detachment drains delayed packets for at most 300 ms. A timeout
    /// revokes the routes and prevents reuse until the worker has exited.
    pub fn detach(&self, id: OutputId) -> Result<(), MediaError> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        let (index, _) = self.target(id)?;
        let mut ctrl = self.control.lock();
        let lane = &self.handle.lanes[index];
        let mut routes = lane.outputs.write();
        if routes[id.index()].is_none() {
            return Ok(());
        }
        if routes.iter().flatten().count() > 1 {
            if id == OutputId::Recorder
                && !ctrl.workers[index].as_ref().is_some_and(|w| w.failed(lane))
            {
                let mut tail = lane.boundary.lock();
                tail.closing = true;
                tail.done = tail.end.is_none();
                drop(tail);
                drop(routes);
                // The caller is the control thread. Neither the mixer nor
                // the stream worker waits here or needs the control mutex.
                while !lane.boundary.lock().done && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                routes = lane.outputs.write();
            }
            routes[id.index()] = None;
            return Ok(());
        }
        drop(routes);
        lane.tx.write().take();
        join(&mut ctrl.workers[index], lane, deadline)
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
        for lane in &self.handle.lanes {
            lane.tx.write().take();
        }
        let mut result = Ok(());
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
    audio_kbps: u32,
    index: usize,
) -> Result<(Worker, Sender<Work>), MediaError> {
    let (tx, rx) = bounded(MAX_PENDING);
    let (startup, ready) = bounded(1);
    let shared = lane.clone();
    let join = thread::Builder::new()
        .name(["stream-encoder", "record-encoder"][index].into())
        .spawn(move || {
            let video = VideoEncoder::new(&profile, fps)?;
            let audio = AudioEncoder::new(audio_kbps)?;
            let mut meter = Meter::new(profile.backend, &video, &audio, fps);
            *shared.meter.lock() = meter.stats;
            startup
                .send(CodecConfig {
                    fps,
                    video_extradata: video.extradata().to_vec(),
                    audio_extradata: audio.extradata().to_vec(),
                    video_kbps: profile.bitrate_kbps,
                    audio_kbps,
                })
                .map_err(|_| MediaError::Disconnected)?;
            let result = run(&shared, &rx, video, audio, &mut meter);
            meter.stats.active = false;
            *shared.meter.lock() = meter.stats;
            if let Err(ref error) = result {
                tracing::error!(%error,"encoder worker stopped");
            }
            result
        })?;
    if let Ok(config) = ready.recv() {
        lane.lost_v.store(0, Ordering::Relaxed);
        lane.lost_a.store(0, Ordering::Relaxed);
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
    mut audio: AudioEncoder,
    meter: &mut Meter,
) -> Result<(), MediaError> {
    for event in rx {
        match event {
            Work::Video(frame, at, key) => {
                meter.begin(frame.pts, at);
                let start = Instant::now();
                video.encode(&frame, key, |pkt| meter.video(lane, pkt))?;
                meter.frame_done(start.elapsed());
            }
            Work::Audio(frame) => {
                audio.encode(&frame, |pkt| meter.audio(lane, pkt))?;
                meter.stats.clipped_samples = audio.clipped_samples();
            }
        }
        *lane.meter.lock() = meter.stats;
    }
    video.flush(|pkt| meter.video(lane, pkt))?;
    audio.flush(|pkt| meter.audio(lane, pkt))?;
    meter.finish(lane);
    Ok(())
}
