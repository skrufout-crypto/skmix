//! Opt-in, bounded, asynchronous diagnostics. Payloads, endpoints and native
//! log strings never cross the channel. The sampler sees a blocked writer too.
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use encode::PacketQueue;
use skmix_core::{EncodedPacket, MediaError, OutputId, StreamKind};

const SAMPLE: Duration = Duration::from_millis(100);
const HEADER: &str = "elapsed_us,event,reason,averror,count,kind,pts,dts,bytes,idr_kib,write_us,queued,capacity,overflow_total,kbps_100ms,peak_kbps_100ms,timeout_ms,sndbuf,nodelay,p50_ms,p95_ms,p99_ms,max_ms,wire_bytes,wire_peak_kbps_100ms,wire_peak_incl_drain_kbps_100ms,socket_os_error";

#[derive(Clone, Copy, Default)]
struct Fault {
    reason: &'static str,
    code: i32,
}

impl Fault {
    fn from_error(error: &MediaError) -> Self {
        // Only accept the numeric token produced by ffi::ffmpeg::check.
        let code = match error {
            MediaError::Network(s) => s
                .strip_prefix("mux I/O failed (")
                .and_then(|v| v.strip_suffix(')'))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            _ => 0,
        };
        let reason = match error {
            MediaError::QueueFull => "queue_overflow",
            MediaError::UnsupportedFormat => "invalid_packet",
            MediaError::SizeOverflow => "size_overflow",
            MediaError::Timeout => "timeout",
            MediaError::Disconnected => "disconnected",
            MediaError::PoolExhausted => "pool_exhausted",
            _ if code == -libc::ETIMEDOUT || code == -10060 => "ETIMEDOUT",
            _ if code == -libc::ECONNRESET || code == -10054 => "ECONNRESET",
            _ if code == -libc::EPIPE => "EPIPE",
            _ if code == -libc::ECONNREFUSED || code == -10061 => "ECONNREFUSED",
            _ if code == -libc::EINVAL => "EINVAL",
            _ if code == ffmpeg_sys_next::AVERROR_EXIT => "interrupt",
            _ if code == ffmpeg_sys_next::AVERROR_EOF => "EOF",
            _ => "io_error",
        };
        Self { reason, code }
    }
}

#[derive(Default)]
struct Event {
    name: &'static str,
    fault: Fault,
    count: u64,
    kind: &'static str,
    pts: i64,
    dts: i64,
    bytes: u64,
    idr: u64,
    latency: Option<u64>,
    socket: Option<(i64, i64)>,
    timeout: u64,
    socket_error: i32,
}

impl Event {
    fn packet(name: &'static str, p: &EncodedPacket) -> Self {
        let video = p.kind == StreamKind::VideoH264;
        let bytes = p.data.len() as u64;
        let idr = crate::worker::has_idr(p);
        Self {
            name,
            count: 1,
            bytes,
            pts: p.pts.0,
            dts: p.dts.0,
            idr: if idr { bytes } else { 0 },
            kind: if video { "video" } else { "audio" },
            ..Self::default()
        }
    }
}

struct Row {
    at: Instant,
    queued: usize,
    overflow: u64,
    event: Event,
}

#[derive(Default)]
struct Wire {
    bytes: AtomicU64,
    peak: AtomicU64,
    full_peak: AtomicU64,
}

struct Channel {
    wire: Arc<Wire>,
    tx: Sender<Row>,
    done: Receiver<()>,
    missed: AtomicU64,
    queue: PacketQueue,
}

#[derive(Clone, Default)]
pub(crate) struct Trace(Option<Arc<Channel>>);

impl Trace {
    pub(crate) fn start(id: OutputId, queue: &PacketQueue) -> Self {
        if !matches!(id, OutputId::Rtmp1 | OutputId::Rtmp2) {
            return Self::default();
        }
        let Some(dir) = std::env::var_os("SKMIX_RTMP_TRACE_DIR").filter(|s| !s.is_empty()) else {
            return Self::default();
        };
        let dir = PathBuf::from(dir);
        let (tx, rx) = bounded(4096);
        let (ack, done) = bounded(1);
        let samples = queue.clone();
        let wire = Arc::new(Wire::default());
        let counters = wire.clone();
        let launch = thread::Builder::new()
            .name("rtmp-trace".to_owned())
            .spawn(move || {
                let path = dir.join(format!("rtmp{}.csv", id.index() + 1));
                let result = fs::create_dir_all(dir)
                    .and_then(|()| File::create_new(path))
                    .and_then(|file| {
                        collect(
                            &samples,
                            &rx,
                            &counters,
                            BufWriter::with_capacity(65_536, file),
                        )
                    });
                if result.is_err() {
                    tracing::warn!(?id, "RTMP trace write failed (use a fresh directory)");
                }
                let _ = ack.send(());
            });
        if launch.is_err() {
            tracing::warn!(?id, "RTMP trace thread unavailable");
            return Self::default();
        }
        Self(Some(Arc::new(Channel {
            wire,
            tx,
            done,
            missed: AtomicU64::default(),
            queue: queue.clone(),
        })))
    }

    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    fn emit(&self, event: Event) {
        if let Some(ch) = &self.0 {
            let row = snapshot(&ch.queue, event);
            if ch.tx.try_send(row).is_err() {
                ch.missed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn opening(&self, timeout: u64) {
        self.emit(Event {
            name: "open",
            timeout,
            ..Event::default()
        });
    }

    pub(crate) fn socket(&self, sndbuf: i64, nodelay: i64) {
        self.emit(Event {
            name: "socket",
            socket: Some((sndbuf, nodelay)),
            ..Event::default()
        });
    }

    pub(crate) fn drain(&self) {
        self.emit(Event {
            name: "drain",
            ..Event::default()
        });
    }

    pub(crate) fn wire(&self, bytes: u64, kbps: u64, draining: bool) {
        if let Some(ch) = &self.0 {
            ch.wire.bytes.fetch_add(bytes, Ordering::Relaxed);
            if !draining {
                ch.wire.peak.fetch_max(kbps, Ordering::Relaxed);
            }
            ch.wire.full_peak.fetch_max(kbps, Ordering::Relaxed);
        }
    }

    pub(crate) fn socket_error(&self, error: &io::Error) {
        let reason = match error.kind() {
            io::ErrorKind::ConnectionReset => "ECONNRESET",
            io::ErrorKind::ConnectionAborted => "ECONNABORTED",
            io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "ETIMEDOUT",
            io::ErrorKind::BrokenPipe => "EPIPE",
            _ => "socket_error",
        };
        self.emit(Event {
            name: "socket_error",
            fault: Fault { reason, code: 0 },
            socket_error: error.raw_os_error().unwrap_or_default(),
            ..Event::default()
        });
    }

    pub(crate) fn skip(&self, packet: &EncodedPacket) {
        if self.enabled() {
            let mut e = Event::packet("skip", packet);
            e.fault.reason = "idr_gate";
            self.emit(e);
        }
    }

    pub(crate) fn write(
        &self,
        p: &EncodedPacket,
        latency: Option<u64>,
        error: Option<&MediaError>,
    ) {
        if !self.enabled() {
            return;
        }
        let mut e = Event::packet("write", p);
        e.latency = latency;
        if let Some(err) = error {
            e.name = "drop";
            e.fault = Fault::from_error(err);
            if p.pts < p.dts || p.duration_90k < 0 {
                e.fault.reason = "invalid_pts_dts";
            }
        }
        self.emit(e);
    }

    pub(crate) fn dropped(&self, reason: &'static str, count: u64) {
        self.emit(Event {
            name: "drop",
            count,
            fault: Fault { reason, code: 0 },
            ..Event::default()
        });
    }

    pub(crate) fn finalize_error(&self, error: &MediaError) {
        self.emit(Event {
            name: "finalize_error",
            count: 1,
            fault: Fault::from_error(error),
            ..Event::default()
        });
    }

    pub(crate) fn retry(&self, error: Option<&MediaError>) {
        self.emit(Event {
            name: "retry",
            count: 1,
            fault: error.map(Fault::from_error).unwrap_or_default(),
            ..Event::default()
        });
    }

    pub(crate) fn finish(&self) {
        if let Some(ch) = &self.0 {
            let count = ch.missed.load(Ordering::Relaxed);
            let end = snapshot(
                &ch.queue,
                Event {
                    name: "summary",
                    count,
                    ..Event::default()
                },
            );
            if ch.tx.send_timeout(end, Duration::from_millis(10)).is_err()
                || ch.done.recv_timeout(Duration::from_millis(50)).is_err()
                || count > 0
            {
                tracing::warn!(count, "RTMP trace incomplete");
            }
        }
    }
}

fn snapshot(queue: &PacketQueue, event: Event) -> Row {
    Row {
        at: Instant::now(),
        queued: queue.len(),
        overflow: queue.dropped_count(),
        event,
    }
}

// A distinct-key map of native write times grows throughout a long trace.
// Keep exact counts through 8 ms, then use millisecond bins through 16 s
// and one overflow bin. The maximum remains exact for the whole session.
const FINE_US: u64 = 8_000;
const MAX_MS: u64 = 16_000;
const OVERFLOW: u64 = FINE_US + MAX_MS - FINE_US / 1000 + 1;

struct Rates {
    writes: Box<[u64]>,
    total: u64,
    max_us: u64,
    window: Window,
    peak: u64,
}

impl Default for Rates {
    fn default() -> Self {
        Self {
            writes: vec![0; usize::try_from(OVERFLOW + 1).unwrap()].into_boxed_slice(),
            total: 0,
            max_us: 0,
            window: Window::default(),
            peak: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct Window {
    window: VecDeque<(u64, u64)>,
    bytes: u64,
}
impl Window {
    pub(crate) fn update(&mut self, now: u64, bytes: u64) -> u64 {
        if bytes != 0 {
            self.window.push_back((now, bytes));
            self.bytes += bytes;
        }
        while self
            .window
            .front()
            .is_some_and(|(t, _)| now.saturating_sub(*t) >= 100_000)
        {
            if let Some((_, n)) = self.window.pop_front() {
                self.bytes -= n;
            }
        }
        self.bytes * 8 / 100
    }
}

impl Rates {
    fn update(&mut self, now: u64, e: &Event) -> u64 {
        if let Some(us) = e.latency {
            let bin = us.min(FINE_US) + us.saturating_sub(FINE_US).div_ceil(1000);
            self.writes[usize::try_from(bin.min(OVERFLOW)).unwrap()] += 1;
            self.total += 1;
            self.max_us = self.max_us.max(us);
        }
        let kbps = self
            .window
            .update(now, if e.name == "write" { e.bytes } else { 0 });
        self.peak = self.peak.max(kbps);
        kbps
    }

    fn percentile(&self, p: u64) -> u64 {
        if p == 100 {
            return self.max_us;
        }
        let rank = (self.total * p).div_ceil(100);
        let mut count = 0;
        for (bin, &n) in (0u64..).zip(&self.writes) {
            count += n;
            if count >= rank {
                let upper = bin.min(FINE_US) + bin.saturating_sub(FINE_US) * 1000;
                return if bin == OVERFLOW {
                    self.max_us
                } else {
                    upper.min(self.max_us)
                };
            }
        }
        0
    }
}

#[derive(Default)]
struct Causes {
    timestamps: [Option<i64>; 2],
    last_drop: Option<Fault>,
    socket: Option<(&'static str, i32)>,
    draining: bool,
}

impl Causes {
    fn classify(&mut self, e: &mut Event) {
        if e.name == "open" {
            self.timestamps = [None; 2];
            self.last_drop = None;
            self.socket = None;
        }
        if e.name == "drain" {
            self.draining = true;
        }
        if e.name == "socket_error" {
            self.socket = Some((e.fault.reason, e.socket_error));
        }
        if e.latency.is_some() {
            let previous = &mut self.timestamps[usize::from(e.kind == "audio")];
            if previous.is_some_and(|last| last >= e.dts) && matches!(e.fault.reason, "" | "EINVAL")
            {
                e.fault.reason = "non_monotonic_dts";
            }
            *previous = Some(e.dts);
        }
        if e.fault.reason == "interrupt" {
            e.fault.reason = if self.draining {
                "stop_interrupt"
            } else {
                "io_deadline"
            };
        }
        if e.name == "retry" {
            if let Some(fault) = self.last_drop.take() {
                e.fault = fault;
            }
        }
        if matches!(e.name, "retry" | "finalize_error") || (e.name == "drop" && !e.kind.is_empty())
        {
            // The local AVIO leg can report EOF after the WAN socket has
            // already returned its more specific OS error. Keep both codes.
            if let Some((reason, code)) = self.socket {
                e.fault.reason = reason;
                e.socket_error = code;
            }
            if e.name == "drop" {
                self.last_drop = Some(e.fault);
            }
        }
    }
}

fn collect(
    queue: &PacketQueue,
    rx: &Receiver<Row>,
    wire: &Wire,
    mut out: impl Write,
) -> io::Result<()> {
    let epoch = Instant::now();
    let mut next = epoch + SAMPLE;
    let mut rates = Rates::default();
    let mut overflow = 0;
    let mut socket = (-1, -1);
    let mut timeout = 0;
    let mut causes = Causes::default();
    let capacity = queue.capacity();
    writeln!(out, "{HEADER}")?;
    loop {
        let row = match rx.recv_deadline(next) {
            Ok(row) => row,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {
                next = Instant::now() + SAMPLE;
                snapshot(
                    queue,
                    Event {
                        name: "sample",
                        ..Event::default()
                    },
                )
            }
        };
        let elapsed =
            u64::try_from(row.at.saturating_duration_since(epoch).as_micros()).unwrap_or(u64::MAX);
        let mut e = row.event;
        if e.name == "open" {
            timeout = e.timeout;
            socket = (-1, -1);
        }
        if let Some(new) = e.socket {
            socket = new;
        }
        causes.classify(&mut e);
        let kbps = rates.update(elapsed, &e);
        let queued = row.queued;
        let bytes = wire.bytes.load(Ordering::Relaxed);
        let peak = wire.peak.load(Ordering::Relaxed);
        let full = wire.full_peak.load(Ordering::Relaxed);
        if row.overflow > overflow {
            let lost = row.overflow - overflow;
            overflow = row.overflow;
            writeln!(out,"{elapsed},drop,queue_overflow,0,{lost},,0,0,0,0,,{queued},{capacity},{overflow},{kbps},{},{timeout},{},{},,,,,{bytes},{peak},{full},0",rates.peak,socket.0,socket.1)?;
        }
        let idr = f64::from(u32::try_from(e.idr).unwrap_or(u32::MAX)) / 1024.0;
        write!(
            out,
            "{elapsed},{},{},{},{},{},{},{},{},{idr:.3},",
            e.name, e.fault.reason, e.fault.code, e.count, e.kind, e.pts, e.dts, e.bytes
        )?;
        if let Some(us) = e.latency {
            write!(out, "{us}")?;
        }
        write!(
            out,
            ",{queued},{capacity},{overflow},{kbps},{},{timeout},{},{}",
            rates.peak, socket.0, socket.1
        )?;
        if e.name == "summary" {
            for p in [50, 95, 99, 100] {
                let us = rates.percentile(p);
                write!(out, ",{}.{:03}", us / 1000, us % 1000)?;
            }
            writeln!(out, ",{bytes},{peak},{full},0")?;
            return out.flush();
        }
        writeln!(out, ",,,,,{bytes},{peak},{full},{}", e.socket_error)?;
        if e.name == "sample" || e.name == "retry" {
            out.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_write_percentiles_and_sliding_peak_include_boundary_rules() {
        let mut rates = Rates::default();
        for n in 1..=100 {
            let e = Event {
                name: "write",
                bytes: 1000,
                latency: Some(n),
                ..Event::default()
            };
            rates.update(n * 1000, &e);
        }
        assert_eq!(
            [50, 95, 99, 100].map(|p| rates.percentile(p)),
            [50, 95, 99, 100]
        );
        assert_eq!(rates.peak, 8000);
        assert_eq!(rates.update(101_000, &Event::default()), 7920);
        assert_eq!(rates.update(200_000, &Event::default()), 0);
    }

    #[test]
    fn trace_histogram_is_bounded_even_for_distinct_write_latencies() {
        let mut rates = Rates::default();
        let bins = rates.writes.len();
        for us in 1..=100_000 {
            rates.update(
                us,
                &Event {
                    latency: Some(us),
                    ..Event::default()
                },
            );
        }
        assert_eq!(rates.percentile(8), FINE_US);
        assert_eq!(rates.percentile(99), 99_000);
        for _ in 0..2000 {
            rates.update(
                200_000,
                &Event {
                    latency: Some(19_000_123),
                    ..Event::default()
                },
            );
        }
        assert_eq!(rates.percentile(99), 19_000_123);
        assert_eq!(rates.percentile(100), 19_000_123);
        assert_eq!(rates.writes.len(), bins);
        assert_eq!(rates.writes.iter().sum::<u64>(), 102_000);
    }

    #[test]
    fn wan_error_is_retained_alongside_avio_eof_on_retry() {
        let mut state = Causes::default();
        state.classify(&mut Event {
            name: "socket_error",
            fault: Fault {
                reason: "ECONNRESET",
                code: 0,
            },
            socket_error: 10054,
            ..Event::default()
        });
        let mut retry = Event {
            name: "retry",
            fault: Fault {
                reason: "EOF",
                code: ffmpeg_sys_next::AVERROR_EOF,
            },
            ..Event::default()
        };
        state.classify(&mut retry);
        assert_eq!(retry.socket_error, 10054);
        assert_eq!(retry.fault.reason, "ECONNRESET");
        assert_eq!(retry.fault.code, ffmpeg_sys_next::AVERROR_EOF);
        state.classify(&mut Event {
            name: "open",
            ..Event::default()
        });
        let mut drop = Event {
            name: "drop",
            kind: "audio",
            fault: Fault {
                reason: "invalid_pts_dts",
                code: 0,
            },
            ..Event::default()
        };
        state.classify(&mut drop);
        let mut retry = Event {
            name: "retry",
            ..Event::default()
        };
        state.classify(&mut retry);
        assert_eq!(retry.fault.reason, "invalid_pts_dts");
        assert_eq!(retry.socket_error, 0);
    }

    #[test]
    fn trace_never_emits_native_strings_and_retains_cause() {
        for (code, cause) in [
            (-libc::ETIMEDOUT, "ETIMEDOUT"),
            (-10054, "ECONNRESET"),
            (-libc::EPIPE, "EPIPE"),
        ] {
            let fault = Fault::from_error(&MediaError::Network(format!("mux I/O failed ({code})")));
            assert_eq!((fault.reason, fault.code), (cause, code));
        }
        let queue = PacketQueue::new(8);
        let (tx, rx) = bounded(4);
        let fault = Fault::from_error(&MediaError::Network("rtmp://fake/sentinel-secret".into()));
        let mut row = snapshot(
            &queue,
            Event {
                name: "retry",
                fault,
                ..Event::default()
            },
        );
        row.overflow = 3;
        tx.send(row).unwrap();
        tx.send(snapshot(
            &queue,
            Event {
                name: "summary",
                ..Event::default()
            },
        ))
        .unwrap();
        drop(tx);
        let mut bytes = Vec::new();
        collect(&queue, &rx, &Wire::default(), &mut bytes).unwrap();
        let csv = String::from_utf8(bytes).unwrap();
        assert!(!csv.contains("sentinel"));
        assert!(csv.contains(",drop,queue_overflow,0,3,"));
        assert!(csv.contains(",retry,io_error,0,"));
        for row in csv.lines() {
            assert_eq!(row.split(',').count(), HEADER.split(',').count(), "{row}");
        }
    }
}
