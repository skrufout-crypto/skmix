//! The queue is the only handoff between the encoder and the muxer. Each
//! destination opens, writes, reconnects and finalizes on its own OS thread.
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use encode::{CodecConfig, PacketQueue};
use parking_lot::Mutex;
use skmix_config::{OutputsConfig, RecordingOutputConfig, RtmpOutputConfig};
use skmix_core::{
    EncodedOutput, EncodedPacket, MediaError, OutputId, OutputStatus, ReconnectBackoff, StreamKind,
};

use crate::{ffi::ffmpeg::Muxer, recorder::RecorderOutput, rtmp_trace::Trace};

#[derive(Clone, Copy, Default)]
pub(crate) struct SrtSample {
    pub rtt_ms: f64,
    pub loss_pct: f64,
    pub mbps: f64,
    pub sent: i64,
    pub lost: i32,
    pub retransmitted: i32,
    pub dropped: i32,
}

/// Only counters, a local recording path and redacted errors leave the worker.
#[derive(Debug, Clone)]
pub struct OutputStats {
    pub status: OutputStatus,
    pub packets: u64,
    pub video: u64,
    pub audio: u64,
    pub bytes: u64,
    pub dropped: u64,
    pub skipped: u64,
    pub reconnects: u64,
    pub queued: usize,
    pub bitrate_kbps: u64,
    pub path: Option<PathBuf>,
    pub free_bytes: u64,
    pub duration_ms: u64,
    pub rtt_ms: f64,
    pub loss_pct: f64,
    pub mbps: f64,
    pub first_idr: bool,
    /// Last valid libsrt sample. Socket counters reset on each reconnect.
    pub srt_sent: i64,
    pub srt_loss_reports: i32,
    pub srt_retransmitted: i32,
    pub srt_late_drops: i32,
}

impl Default for OutputStats {
    fn default() -> Self {
        Self {
            status: OutputStatus::Stopped,
            packets: 0,
            video: 0,
            audio: 0,
            bytes: 0,
            dropped: 0,
            skipped: 0,
            reconnects: 0,
            queued: 0,
            bitrate_kbps: 0,
            path: None,
            free_bytes: 0,
            duration_ms: 0,
            rtt_ms: 0.0,
            loss_pct: 0.0,
            mbps: 0.0,
            first_idr: false,
            srt_sent: 0,
            srt_loss_reports: 0,
            srt_retransmitted: 0,
            srt_late_drops: 0,
        }
    }
}

impl OutputStats {
    fn apply_srt(&mut self, s: SrtSample) {
        self.rtt_ms = s.rtt_ms;
        self.loss_pct = s.loss_pct;
        self.mbps = s.mbps;
        self.srt_sent = s.sent;
        self.srt_loss_reports = s.lost;
        self.srt_retransmitted = s.retransmitted;
        self.srt_late_drops = s.dropped;
    }

    // A worker can return from blocked I/O after the controller's deadline.
    // A late packet or successful teardown must not erase the timeout.
    fn set_status(&mut self, status: OutputStatus) {
        if !matches!(self.status, OutputStatus::Error(_)) {
            self.status = status;
        }
    }
}

enum Destination {
    Rtmp(RtmpOutputConfig),
    Recording(RecordingOutputConfig),
    #[cfg(feature = "srt")]
    Srt(skmix_config::SrtOutputConfig),
}

impl Destination {
    fn new(id: OutputId, cfg: &OutputsConfig) -> Result<Self, MediaError> {
        match id {
            OutputId::Rtmp1 | OutputId::Rtmp2 => {
                let target = &cfg.rtmp[id.index()];
                if !(target.url.starts_with("rtmp://") || target.url.starts_with("rtmps://"))
                    || target.url.contains('\0')
                    || target.stream_key.expose_secret().contains('\0')
                {
                    return Err(MediaError::InvalidConfig("invalid RTMP endpoint".into()));
                }
                Ok(Self::Rtmp(target.clone()))
            }
            OutputId::Recorder => Ok(Self::Recording(cfg.recording.clone())),
            #[cfg(feature = "srt")]
            OutputId::Srt => Ok(Self::Srt(cfg.srt.clone())),
            _ => Err(MediaError::UnsupportedFormat),
        }
    }

    fn open(&self, codec: &CodecConfig, link: &Shared) -> Result<Connection, MediaError> {
        let cancel = Arc::clone(&link.cancel);
        let mut file = None;
        let mux = match self {
            Self::Rtmp(config) => Muxer::rtmp(
                config,
                codec,
                cancel,
                &link.trace,
                link.rtmp_rate.clone(),
                link.drain.clone(),
            )?,
            Self::Recording(config) => {
                let (record, handle) = RecorderOutput::create(config)?;
                let mux = Muxer::file(handle, config.container, codec, cancel)?;
                {
                    let mut stats = link.stats.lock();
                    stats.free_bytes = record.free;
                    stats.path = Some(record.path.clone());
                }
                file = Some(record);
                mux
            }
            #[cfg(feature = "srt")]
            Self::Srt(config) => Muxer::srt(config, codec, cancel)?,
        };
        Ok(Connection {
            mux,
            file,
            gate: IdGate::default(),
            measured: Instant::now(),
            payload: 0,
        })
    }
}

pub(crate) fn has_idr(packet: &EncodedPacket) -> bool {
    packet.kind == StreamKind::VideoH264
        && packet.is_keyframe
        && packet
            .data
            .windows(4)
            .any(|p| p[..3] == [0, 0, 1] && p[3] & 31 == 5)
}

/// Both timestamps are taken from the same access unit. The presentation
/// boundary excludes older AAC, including negative codec priming. The decode
/// boundary preserves the original composition offset when B-frames are in use.
#[derive(Default)]
struct IdGate {
    start: Option<(i64, i64)>,
    boundary: Option<(i64, i64)>,
    recovering: bool,
}

impl IdGate {
    fn resync(&mut self) {
        self.boundary = None;
        self.recovering = true;
    }

    fn accept(&mut self, packet: &EncodedPacket) -> Option<i64> {
        let video = packet.kind == StreamKind::VideoH264;
        if self.boundary.is_none() && has_idr(packet) {
            let boundary = (packet.pts.0, packet.dts.0);
            self.boundary = Some(boundary);
            self.start.get_or_insert(boundary);
            self.recovering = false;
        }
        let (_, origin) = self.start?;
        let (first, earliest) = self.boundary?;
        // Pick the nearest AAC boundary after the IDR in decode order.
        // Never introduce a negative DTS when there is no B-frame offset.
        (video
            || (packet.dts.0 >= earliest
                && packet.pts.0.saturating_add(packet.duration_90k / 2) >= first))
            .then_some(origin)
    }
}

struct Connection {
    mux: Muxer,
    file: Option<RecorderOutput>,
    gate: IdGate,
    measured: Instant,
    payload: u64,
}

impl Connection {
    fn write(
        &mut self,
        packet: &EncodedPacket,
        shared: &Shared,
        backoff: &mut ReconnectBackoff,
    ) -> Result<(), MediaError> {
        let Some(origin) = self.gate.accept(packet) else {
            if self.gate.recovering {
                shared.stats.lock().dropped += 1;
                shared.trace.dropped("awaiting_recovery_idr", 1);
            } else {
                shared.stats.lock().skipped += 1;
                shared.trace.skip(packet);
            }
            return Ok(());
        };
        let result = self.mux.write(packet, origin);
        shared
            .trace
            .write(packet, self.mux.write_us, result.as_ref().err());
        result?;
        backoff.reset();
        let bytes = packet.data.len() as u64;
        self.payload += bytes;
        let mut stats = shared.stats.lock();
        stats.packets += 1;
        if self.file.is_none() {
            stats.bytes += bytes;
        }
        if packet.kind == StreamKind::AudioAac {
            stats.audio += 1;
        } else {
            stats.first_idr = true;
            stats.video += 1;
            stats.set_status(OutputStatus::Running);
            if let Some((first, _)) = self.gate.start {
                let elapsed = packet
                    .pts
                    .0
                    .saturating_sub(first)
                    .saturating_add(packet.duration_90k);
                stats.duration_ms = stats
                    .duration_ms
                    .max(u64::try_from(elapsed).unwrap_or(0) / 90);
            }
        }
        Ok(())
    }

    fn sample(&mut self, link: &Shared) -> Result<(), MediaError> {
        let elapsed = self.measured.elapsed();
        if elapsed < Duration::from_secs(1) {
            return Ok(());
        }
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let kbps = self.payload.saturating_mul(8) / ms;
        self.payload = 0;
        self.measured = Instant::now();
        let sample = self.mux.srt_stats();
        {
            let mut stats = link.stats.lock();
            stats.bitrate_kbps = kbps;
            if let Some(s) = sample {
                stats.apply_srt(s);
            }
        }
        if let Some(file) = &mut self.file {
            let ready = file.can_continue()?;
            let bytes = std::fs::metadata(&file.path)?.len();
            let mut stats = link.stats.lock();
            stats.free_bytes = file.free;
            stats.bytes = bytes;
            if !ready {
                return Err(MediaError::Fatal(
                    "recording finalized at free-space threshold".into(),
                ));
            }
        }
        Ok(())
    }

    fn run(
        &mut self,
        link: &Shared,
        backoff: &mut ReconnectBackoff,
        mut initial: u64,
    ) -> Result<(), MediaError> {
        loop {
            self.sample(link)?;
            let dropped = link.queue.dropped_count();
            if dropped != initial {
                initial = dropped;
                link.recover_overflow(&mut self.gate)?;
                continue;
            }
            if let Some(packet) = link.queue.try_pop() {
                if let Err(e) = self.write(&packet, link, backoff) {
                    link.stats.lock().dropped += 1;
                    return Err(e);
                }
            } else if link.closing() {
                return Ok(());
            } else {
                thread::park_timeout(Duration::from_millis(1));
            }
        }
    }

    fn finish(&mut self, link: &Shared) -> Result<(), MediaError> {
        self.mux.finish()?;
        if let Some(file) = &self.file {
            let bytes = std::fs::metadata(&file.path)?.len();
            link.stats.lock().bytes = bytes;
        }
        Ok(())
    }
}

struct Shared {
    rtmp_rate: Arc<AtomicU32>,
    drain: Arc<AtomicBool>,
    trace: Trace,
    id: OutputId,
    stats: Mutex<OutputStats>,
    queue: PacketQueue,
    stop: AtomicBool,
    cancel: Arc<AtomicBool>,
    force_idr: AtomicBool,
}

impl Shared {
    fn closing(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn recover_overflow(&self, gate: &mut IdGate) -> Result<(), MediaError> {
        if !matches!(self.id, OutputId::Rtmp1 | OutputId::Rtmp2) {
            return Err(MediaError::QueueFull);
        }
        // Failed pushes leave a hole after the old FIFO contents.
        // Keep this TCP session and its original timestamp origin.
        self.discard("stale_gop");
        gate.resync();
        self.force_idr.store(true, Ordering::Release);
        self.stats.lock().first_idr = false;
        Ok(())
    }

    fn discard(&self, reason: &'static str) {
        let mut dropped = 0;
        // Bound each pass even if the encoder remains active.
        for _ in 0..self.queue.capacity() {
            if self.queue.try_pop().is_none() {
                break;
            }
            dropped += 1;
        }
        self.stats.lock().dropped += dropped;
        if dropped != 0 {
            self.trace.dropped(reason, dropped);
        }
    }

    fn serve(
        &self,
        target: &Destination,
        codec: &CodecConfig,
        ready: &Sender<Result<(), MediaError>>,
    ) -> Result<(), MediaError> {
        let file = matches!(target, Destination::Recording(_));
        let mut before_open = self.queue.dropped_count();
        if !file {
            let _ = ready.send(Ok(()));
        }
        let mut backoff = ReconnectBackoff::new(self.id.index() as u64);
        loop {
            if self.closing() && !file {
                return Ok(());
            }
            let mut established_rtmp = false;
            let fault = match target.open(codec, self) {
                Ok(mut conn) => {
                    established_rtmp = matches!(target, Destination::Rtmp(_));
                    // A long handshake may leave an older IDR in front of a
                    // gap. Keep this snapshot through the first read so that a
                    // concurrent overflow during discard is detected as well.
                    let after_open = self.queue.dropped_count();
                    if file && after_open != before_open {
                        let _ = ready.send(Err(MediaError::QueueFull));
                        conn.finish(self)?;
                        return Err(MediaError::QueueFull);
                    }
                    if file {
                        let _ = ready.send(Ok(()));
                    }
                    if after_open != before_open || self.stats.lock().reconnects > 0 {
                        self.discard("post_handshake");
                    }
                    if self.id == OutputId::Srt {
                        self.stats.lock().apply_srt(SrtSample::default());
                    }
                    self.force_idr.store(true, Ordering::Release);
                    let writing = conn.run(self, &mut backoff, after_open);
                    let finalized = conn.finish(self);
                    let outcome = writing.and(finalized);
                    if file {
                        return outcome;
                    }
                    outcome
                }
                Err(e) if file => {
                    let _ = ready.send(Err(e));
                    return Ok(());
                }
                Err(e) => Err(e),
            };
            if self.closing() {
                // A cancelled handshake has no accepted media. Once connected,
                // errors in write, trailer, native close or relay drain matter.
                if established_rtmp {
                    if let Err(error) = &fault {
                        self.trace.finalize_error(error);
                    }
                    return fault;
                }
                return Ok(());
            }
            if let Err(MediaError::InvalidConfig(message)) = fault {
                return Err(MediaError::InvalidConfig(message));
            }
            let delay = backoff.next_delay();
            self.trace.retry(fault.as_ref().err());
            let attempt = backoff.attempt();
            {
                let mut stats = self.stats.lock();
                stats.set_status(OutputStatus::Reconnecting { attempt });
                stats.reconnects += 1;
                stats.first_idr = false;
                stats.bitrate_kbps = 0;
            }
            tracing::warn!(id=?self.id, attempt, "output disconnected, reconnecting");
            self.discard("retry_backlog");
            let until = Instant::now() + delay;
            while !self.closing() && Instant::now() < until {
                thread::park_timeout(until.saturating_duration_since(Instant::now()));
            }
            before_open = self.queue.dropped_count();
        }
    }
}

/// Controller-side handle. Only the worker touches native pointers.
pub struct OutputWorker {
    shared: Arc<Shared>,
    done: Receiver<Result<(), MediaError>>,
    worker: Option<JoinHandle<()>>,
    #[cfg(feature = "srt")]
    _runtime: Option<crate::srt_out::SrtRuntime>,
}

impl OutputWorker {
    /// Start an independent packet consumer. Recorder creation is acknowledged
    /// after opening the container. Network connection attempts run in the background.
    ///
    /// For an RTMP diagnostic session set `SKMIX_RTMP_TRACE_DIR` to a new
    /// directory. Each output creates its own `rtmp1.csv` or `rtmp2.csv`.
    /// The summary count is the number of lost trace events. Packet peaks
    /// measure encoded payload. Wire peaks measure TCP writes before the
    /// final drain, with a separate column covering the complete session.
    /// # Errors
    /// Invalid setup, missing transport or recording creation failure.
    pub fn start(
        id: OutputId,
        cfg: &OutputsConfig,
        codec: CodecConfig,
        queue: PacketQueue,
    ) -> Result<Self, MediaError> {
        let target = Destination::new(id, cfg)?;
        #[cfg(feature = "srt")]
        let runtime = if id == OutputId::Srt {
            Some(crate::srt_out::SrtRuntime::acquire()?)
        } else {
            None
        };
        let shared = Arc::new(Shared {
            rtmp_rate: Arc::new(AtomicU32::new(codec.video_kbps)),
            drain: Arc::new(AtomicBool::new(false)),
            trace: Trace::start(id, &queue),
            id,
            queue,
            stats: Mutex::new(OutputStats {
                status: OutputStatus::Starting,
                ..OutputStats::default()
            }),
            stop: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
            force_idr: AtomicBool::new(false),
        });
        let (notify, done) = bounded(1);
        let (ready, init) = bounded(1);
        let state = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name(format!("output-{id:?}"))
            .spawn(move || {
                let result = state.serve(&target, &codec, &ready);
                state.discard("shutdown");
                state.trace.finish();
                state.stats.lock().set_status(if result.is_err() {
                    OutputStatus::Error("output stopped after failure".into())
                } else {
                    OutputStatus::Stopped
                });
                let _ = notify.send(result);
            })?;
        let mut this = Self {
            shared,
            worker: Some(worker),
            done,
            #[cfg(feature = "srt")]
            _runtime: runtime,
        };
        if let Err(e) = init.recv().map_err(|_| MediaError::Disconnected)? {
            let _ = this.stop();
            return Err(e);
        }
        Ok(this)
    }

    pub(crate) fn set_rtmp_bitrate_kbps(&self, kbps: u32) {
        if matches!(self.shared.id, OutputId::Rtmp1 | OutputId::Rtmp2) && kbps > 0 {
            self.shared.rtmp_rate.store(kbps, Ordering::Relaxed);
        }
    }

    pub(crate) fn begin_drain(&self) {
        if matches!(self.shared.id, OutputId::Rtmp1 | OutputId::Rtmp2)
            && !self.shared.drain.swap(true, Ordering::AcqRel)
        {
            self.shared.trace.drain();
        }
    }

    #[must_use]
    pub fn stats(&self) -> OutputStats {
        let mut stats = self.shared.stats.lock().clone();
        stats.queued = self.shared.queue.len();
        stats.dropped += self.shared.queue.dropped_count();
        stats
    }

    /// Also becomes true on autonomous exit (e.g. low recording space).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    #[must_use]
    pub fn take_keyframe_request(&self) -> bool {
        self.shared.force_idr.swap(false, Ordering::AcqRel)
    }

    /// Drain normal traffic first. Cancel blocked AVIO or SRT calls if the
    /// worker cannot make forward progress within the grace period.
    /// # Errors
    /// Returns finalization failures and missed shutdown deadlines.
    pub fn stop(&mut self) -> Result<(), MediaError> {
        self.stop_until(Instant::now() + Duration::from_millis(435))
    }

    pub(crate) fn stop_until(&mut self, deadline: Instant) -> Result<(), MediaError> {
        if self.worker.is_none() {
            return Ok(());
        }
        self.begin_drain();
        self.shared.stop.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
        let grace = if matches!(
            self.shared.id,
            OutputId::Rtmp1 | OutputId::Rtmp2 | OutputId::Srt
        ) {
            200
        } else {
            70
        };
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let outcome = match self
            .done
            .recv_timeout(remaining().min(Duration::from_millis(grace)))
        {
            Err(RecvTimeoutError::Timeout) => {
                self.shared.cancel.store(true, Ordering::Release);
                self.done.recv_timeout(remaining())
            }
            r => r,
        };
        if matches!(outcome, Err(RecvTimeoutError::Timeout)) {
            self.shared.stats.lock().status = OutputStatus::Error("output stop timed out".into());
            self.worker.take();
            return Err(MediaError::Timeout);
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| MediaError::Fatal("output worker panicked".into()))?;
        }
        outcome.map_err(|_| MediaError::Disconnected)?
    }
}

impl Drop for OutputWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl EncodedOutput for OutputWorker {
    fn id(&self) -> OutputId {
        self.shared.id
    }
    fn start(&mut self) -> Result<(), MediaError> {
        if self.worker.is_some() && !self.shared.closing() {
            Ok(())
        } else {
            Err(MediaError::Disconnected)
        }
    }
    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<(), MediaError> {
        if self.shared.closing() || self.is_finished() {
            return Err(MediaError::Disconnected);
        }
        self.shared
            .queue
            .try_push(Arc::new(packet.clone()))
            .map_err(|_| MediaError::QueueFull)
    }
    fn stop(&mut self) -> Result<(), MediaError> {
        OutputWorker::stop(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_config::AppConfig;
    use skmix_core::{FrameRate, Pts90k};

    #[test]
    fn srt_counters_are_socket_totals_not_additive_intervals() {
        let mut stats = OutputStats {
            packets: 15,
            ..OutputStats::default()
        };
        for n in [10_i32, 20, 20] {
            stats.apply_srt(SrtSample {
                sent: i64::from(n * 10),
                lost: n,
                retransmitted: n + 2,
                dropped: 1,
                ..SrtSample::default()
            });
        }
        assert_eq!(
            (
                stats.srt_sent,
                stats.srt_loss_reports,
                stats.srt_retransmitted,
                stats.srt_late_drops
            ),
            (200, 20, 22, 1)
        );
        stats.apply_srt(SrtSample::default());
        assert_eq!(
            (
                stats.srt_sent,
                stats.srt_retransmitted,
                stats.srt_late_drops
            ),
            (0, 0, 0)
        );
        assert_eq!(stats.packets, 15);
    }

    fn setup() -> CodecConfig {
        CodecConfig {
            fps: FrameRate::Fps60,
            video_extradata: vec![0, 0, 0, 1, 0x67, 0x64, 0, 40],
            audio_extradata: vec![0x11, 0x90],
            video_kbps: 8000,
            audio_kbps: 192,
        }
    }

    #[test]
    fn gate_requires_a_real_idr_and_preserves_decode_offset() {
        let mut gate = IdGate::default();
        let mut packet = EncodedPacket {
            audio_bus: skmix_core::AudioBusId::Master,
            kind: StreamKind::VideoH264,
            data: Arc::new(vec![0, 0, 0, 1, 0x41]),
            pts: Pts90k(90_000),
            dts: Pts90k(87_000),
            duration_90k: 1500,
            is_keyframe: true,
            sequence: 0,
        };
        assert_eq!(gate.accept(&packet), None);
        packet.data = Arc::new(vec![0, 0, 1, 0x65]);
        assert_eq!(gate.accept(&packet), Some(87_000));
        packet.kind = StreamKind::AudioAac;
        packet.pts = Pts90k(88_000);
        packet.dts = packet.pts;
        packet.duration_90k = 1920;
        assert_eq!(gate.accept(&packet), None);
        packet.pts = Pts90k(89_999);
        packet.dts = packet.pts;
        assert_eq!(gate.accept(&packet), Some(87_000));
        packet.pts = Pts90k(90_000);
        assert_eq!(gate.accept(&packet), Some(87_000));
    }

    #[test]
    fn rtmp_queue_absorbs_four_seconds_then_resyncs_without_reconnecting() {
        let queue = PacketQueue::new(512);
        let mut link = Shared {
            id: OutputId::Rtmp1,
            queue: queue.clone(),
            rtmp_rate: Arc::new(AtomicU32::new(4000)),
            drain: Arc::default(),
            trace: Trace::default(),
            stats: Mutex::new(OutputStats {
                first_idr: true,
                ..OutputStats::default()
            }),
            stop: AtomicBool::default(),
            cancel: Arc::default(),
            force_idr: AtomicBool::default(),
        };
        let packet = Arc::new(EncodedPacket {
            audio_bus: skmix_core::AudioBusId::Master,
            kind: StreamKind::VideoH264,
            data: Arc::new(vec![0, 0, 1, 0x65]),
            dts: Pts90k(99_000),
            pts: Pts90k(102_000),
            duration_90k: 1500,
            is_keyframe: true,
            sequence: 0,
        });
        let mut gate = IdGate::default();
        assert_eq!(gate.accept(&packet), Some(99_000));
        // Reserve capacity for 60 H.264 and ceil(48000/1024) AAC packets/s.
        for _ in 0..4 * (60 + 47) {
            queue.try_push(packet.clone()).unwrap();
        }
        assert_eq!(queue.dropped_count(), 0);
        while queue.try_push(packet.clone()).is_ok() {}
        assert_eq!(queue.dropped_count(), 1);
        link.recover_overflow(&mut gate).unwrap();
        assert!(queue.is_empty());
        assert!(gate.recovering);
        assert!(link.force_idr.load(Ordering::Acquire));
        assert_eq!(link.stats.lock().dropped, 512);
        assert_eq!(link.stats.lock().reconnects, 0);
        assert!(!link.stats.lock().first_idr);
        assert!(!link.cancel.load(Ordering::Acquire));
        for id in [OutputId::Recorder, OutputId::Srt] {
            link.id = id;
            assert!(matches!(
                link.recover_overflow(&mut gate),
                Err(MediaError::QueueFull)
            ));
        }
    }

    #[test]
    fn reject_insufficient_space_before_creating_a_recording() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default().outputs;
        cfg.recording.output_dir = dir.path().to_owned();
        cfg.recording.min_free_space_mb = u64::MAX;
        assert!(
            OutputWorker::start(OutputId::Recorder, &cfg, setup(), PacketQueue::new(1)).is_err()
        );
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn invalid_endpoint_does_not_expose_credentials() {
        let mut cfg = AppConfig::default().outputs;
        let secret = "invalid\0test-only-key";
        cfg.rtmp[0].stream_key = secret.into();
        let result = OutputWorker::start(OutputId::Rtmp1, &cfg, setup(), PacketQueue::new(2));
        let err = result.err().unwrap();
        assert!(!format!("{err:?} {err}").contains("test-only-key"));
    }

    #[test]
    fn stalled_handshake_is_interrupted_without_waiting_for_socket_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = AppConfig::default().outputs;
        cfg.rtmp[1].url = format!("rtmp://{}/live", listener.local_addr().unwrap());
        cfg.rtmp[1].stream_key = "local-probe".into();
        cfg.rtmp[1].rw_timeout_ms = 30_000;
        let mut worker =
            OutputWorker::start(OutputId::Rtmp2, &cfg, setup(), PacketQueue::new(180)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut peer, _) = loop {
            if let Ok(accepted) = listener.accept() {
                break accepted;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        // Winsock can inherit the nonblocking listener's mode on accept.
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut data = [0u8; 1];
        std::io::Read::read_exact(&mut peer, &mut data).unwrap();
        let before = Instant::now();
        worker.stop().unwrap();
        let stop = before.elapsed();
        println!("stalled_rtmp_stop_us={}", stop.as_micros());
        assert!(stop <= Duration::from_millis(500));
        assert_eq!(worker.stats().status, OutputStatus::Stopped);
    }
}
