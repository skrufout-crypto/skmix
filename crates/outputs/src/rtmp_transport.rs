//! Transport under `FFmpeg`'s RTMP protocol. Its packet writer buffers a whole
//! FLV tag before emitting chunks, so pacing above that layer is insufficient.
//! A one-client loopback socket keeps AVIO private state opaque. TLS, SNI,
//! certificate checks and application authentication stay inside `FFmpeg`.
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver};
use parking_lot::Mutex;
use skmix_core::MediaError;
use socket2::{Domain, Socket, Type};

use crate::rtmp_completion::Tail;
use crate::rtmp_trace::{Trace, Window};

const LOCAL_BUFFER: usize = 64 * 1024;
// Keep congestion visible in the bounded application queue. Linux reports
// twice the requested SO_SNDBUF (subject to the host's wmem_max limit).
const SEND_BUFFER: usize = if cfg!(target_os = "linux") {
    512 * 1024
} else {
    1024 * 1024
};
const DRAIN: Duration = Duration::from_millis(150);

pub(crate) struct Endpoint<'a> {
    tls: bool,
    auth: &'a str,
    host: &'a str,
    port: u16,
    path: &'a str,
    tc_url: String,
}

impl<'a> Endpoint<'a> {
    pub(crate) fn parse(url: &'a str) -> Result<Self, MediaError> {
        fn invalid() -> MediaError {
            MediaError::InvalidConfig("invalid RTMP endpoint".into())
        }
        let (scheme, address) = url.split_once("://").ok_or_else(invalid)?;
        let tls = match scheme {
            "rtmps" => true,
            "rtmp" => false,
            _ => return Err(invalid()),
        };
        let (authority, path) =
            address.split_at(address.find(['/', '?', '#']).unwrap_or(address.len()));
        let (auth, remote) = authority.split_at(authority.rfind('@').map_or(0, |n| n + 1));
        let (host, suffix) = if let Some(ip) = remote.strip_prefix('[') {
            let (ip, suffix) = ip.split_once(']').ok_or_else(invalid)?;
            ip.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
            (ip, suffix)
        } else {
            remote.split_at(remote.find(':').unwrap_or(remote.len()))
        };
        if host.is_empty()
            || url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return Err(invalid());
        }
        let port = if suffix.is_empty() {
            if tls {
                443
            } else {
                1935
            }
        } else {
            suffix
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p != 0)
                .ok_or_else(invalid)?
        };
        let path = path.trim_end_matches('/');
        Ok(Self {
            tls,
            auth,
            host,
            port,
            path,
            tc_url: format!("{scheme}://{remote}{path}"),
        })
    }

    pub(crate) fn verify_host(&self) -> Option<&str> {
        self.tls.then_some(self.host)
    }

    pub(crate) fn tc_url(&self) -> &str {
        &self.tc_url
    }

    pub(crate) fn local(&self, port: u16) -> String {
        // Numeric addresses suppress SNI in several FFmpeg TLS backends.
        // For TLS use localhost + verifyhost=original DNS name instead.
        let (scheme, host) = if self.tls {
            ("rtmps", "localhost")
        } else {
            ("rtmp", "127.0.0.1")
        };
        format!("{scheme}://{}{host}:{port}{}", self.auth, self.path)
    }
}

pub(crate) struct Bridge {
    pub(crate) port: u16,
    control: Arc<AtomicBool>,
    done: Receiver<io::Result<()>>,
    plain_close: Option<Arc<Mutex<bool>>>,
}

impl Bridge {
    pub(crate) fn abort(&self) {
        self.control.store(true, Ordering::Release);
    }

    /// Once the trailer is flushed, plain RTMP close only writes commands.
    /// Synchronize with any in-flight feedback write before AVIO closes its
    /// socket. Unread loopback replies can otherwise cause a reset on Windows.
    /// TLS shutdown still needs the return path.
    pub(crate) fn begin_close(&self) {
        if let Some(close) = &self.plain_close {
            *close.lock() = true;
        }
    }

    /// Called only after AVIO has closed the local writer. Confirm that the
    /// entire relay tail reached the remote socket or report the failure.
    pub(crate) fn finish(self) -> Result<(), MediaError> {
        match self.done.recv_timeout(DRAIN) {
            Ok(result) => result.map_err(MediaError::Io),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(MediaError::Disconnected),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(MediaError::Timeout),
        }
    }

    pub(crate) fn start(
        endpoint: &Endpoint<'_>,
        timeout: Duration,
        video: Arc<AtomicU32>,
        audio: u32,
        trace: Trace,
        drain: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        socket.set_recv_buffer_size(LOCAL_BUFFER)?;
        socket.bind(&std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())?;
        socket.listen(1)?;
        socket.set_nonblocking(true)?;
        let listener = TcpListener::from(socket);
        let port = listener.local_addr()?.port();
        let control = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(Mutex::new(false));
        let (tx, done) = bounded(1);
        let driver = Driver {
            control: control.clone(),
            closing: closing.clone(),
            trace,
            video,
            audio,
            timeout,
            drain,
            host: endpoint.host.to_owned(),
            port: endpoint.port,
        };
        thread::Builder::new()
            .name("rtmp-tcp".into())
            .spawn(move || {
                // Register before signalling stop so process exit cannot
                // race ahead of a still-draining TCP send buffer.
                let retired = driver.run(listener).and_then(|socket| {
                    socket
                        .map(|peer| Tail::register().map(|tail| (tail, peer)))
                        .transpose()
                });
                let (result, tail) = match retired {
                    Ok(tail) => (Ok(()), tail),
                    Err(e) => {
                        if !driver.control.load(Ordering::Acquire) {
                            driver.trace.socket_error(&e);
                        }
                        (Err(e), None)
                    }
                };
                driver.control.store(true, Ordering::Release);
                drop(driver);
                let _ = tx.send(result);
                drop(tx);
                if let Some((tail, remote)) = tail {
                    tail.read_to_fin(remote);
                }
            })?;
        Ok(Self {
            port,
            control,
            done,
            plain_close: (!endpoint.tls).then_some(closing),
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Also covers a failed handshake and a timed-out drain.
        self.control.store(true, Ordering::Release);
    }
}

struct Driver {
    drain: Arc<AtomicBool>,
    control: Arc<AtomicBool>,
    closing: Arc<Mutex<bool>>,
    trace: Trace,
    video: Arc<AtomicU32>,
    audio: u32,
    timeout: Duration,
    host: String,
    port: u16,
}

/// Match only the original destination hostname. A missing or invalid
/// requested address must never silently select the OS default route.
fn source_ip(
    host: &str,
    selected: Option<&str>,
    source: Option<&str>,
) -> io::Result<Option<IpAddr>> {
    if !selected.is_some_and(|name| host.eq_ignore_ascii_case(name)) {
        return Ok(None);
    }
    let ip = source
        .and_then(|s| s.parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .filter(|ip| {
            !ip.is_unspecified() && !ip.is_multicast() && *ip != IpAddr::V4(Ipv4Addr::BROADCAST)
        })
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(Some(ip))
}

impl Driver {
    fn connect(&self) -> io::Result<TcpStream> {
        let source = source_ip(
            &self.host,
            std::env::var("SKMIX_RTMP_BIND_HOST").ok().as_deref(),
            std::env::var("SKMIX_RTMP_BIND_IP").ok().as_deref(),
        )?;
        self.connect_with_source(source)
    }

    fn connect_with_source(&self, source: Option<IpAddr>) -> io::Result<TcpStream> {
        // Name resolution and connect can block; neither owns the output
        // worker. A cancelled attempt cannot start forwarding on late return.
        let start = Instant::now();
        let addresses = (self.host.as_str(), self.port).to_socket_addrs()?;
        let mut last = io::ErrorKind::AddrNotAvailable.into();
        for address in addresses {
            if source.is_some_and(|ip| ip.is_ipv4() != address.is_ipv4()) {
                continue;
            }
            if self.control.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let remaining = self.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
            if let Some(ip) = source {
                socket.bind(&SocketAddr::new(ip, 0).into())?;
            }
            socket.set_send_buffer_size(SEND_BUFFER)?;
            socket.set_nodelay(true)?;
            socket.set_write_timeout(Some(self.timeout))?;
            match socket.connect_timeout(&address.into(), remaining) {
                Ok(()) => {
                    let bytes = i64::try_from(socket.send_buffer_size()?).unwrap_or(i64::MAX);
                    if !(524_288..=1_048_576).contains(&bytes) {
                        tracing::warn!(sndbuf = bytes, "RTMP send buffer outside 512–1024 KiB");
                    }
                    if self.control.load(Ordering::Acquire) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    let stream = TcpStream::from(socket);
                    stream.set_nonblocking(true)?;
                    self.trace.socket(bytes, i64::from(stream.nodelay()?));
                    return Ok(stream);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn run(&self, listener: TcpListener) -> io::Result<Option<TcpStream>> {
        let local = loop {
            if self.control.load(Ordering::Acquire) {
                return Ok(None);
            }
            match listener.accept() {
                Ok((client, _)) => break client,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        };
        drop(listener);
        // Never block waiting for server feedback. A successful upload must
        // not wait for the remote application to close its read half.
        local.set_nonblocking(true)?;
        local.set_nodelay(true)?;
        let remote = self.connect()?;
        self.exchange(&local, &remote)?;
        Ok(self.drain.load(Ordering::Acquire).then_some(remote))
    }

    fn exchange(&self, mut source: &TcpStream, mut sink: &TcpStream) -> io::Result<()> {
        let epoch = Instant::now();
        let mut window = Window::default();
        let mut pace = Pacer::default();
        let mut buffer = [0; 16 * 1024];
        let mut pending = 0..0;
        let mut blocked = None;
        let mut feedback = Feedback::new();
        while !self.control.load(Ordering::Acquire) {
            let draining = self.drain.load(Ordering::Acquire);
            {
                let closing = self.closing.lock();
                if !*closing {
                    feedback.poll(sink, source, draining)?;
                }
            }
            if pending.is_empty() {
                match source.read(&mut buffer) {
                    Ok(0) => {
                        // EOF from local AVIO is authoritative once every
                        // preceding byte has reached the remote send buffer.
                        return sink.shutdown(Shutdown::Write);
                    }
                    Ok(count) => {
                        // Check after reading: AVIO could start close between
                        // the feedback poll and the first command arriving.
                        pending = if *self.closing.lock() {
                            0..collect_close(source, &mut buffer, count)?
                        } else {
                            0..count
                        };
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            // The encoder may flush its entire lookahead on detach.
            // Expedite just this finite tail into the kernel send buffer.
            let mut rate = self
                .video
                .load(Ordering::Relaxed)
                .saturating_add(self.audio);
            if draining {
                rate = rate.max(96_000);
            }
            let granted = pace.allow(micros(epoch.elapsed()), rate, pending.len());
            if granted == 0 {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            match sink.write(&buffer[pending.start..pending.start + granted]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(sent) => {
                    blocked = None;
                    pace.spend(sent);
                    pending.start += sent;
                    if self.trace.enabled() {
                        let kbps = window.update(micros(epoch.elapsed()), sent as u64);
                        self.trace.wire(sent as u64, kbps, draining);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if blocked.get_or_insert_with(Instant::now).elapsed() >= self.timeout {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::Interrupted.into())
    }
}

// FCUnpublish and deleteStream are separate native writes. If we immediately
// forward the first, the server can close before receiving the second. Fill
// just the current bounded send block up to local EOF. A large queued tail
// still streams out block by block. Preserve both EOF and reset semantics.
fn collect_close(mut local: &TcpStream, block: &mut [u8], mut used: usize) -> io::Result<usize> {
    let start = Instant::now();
    while used < block.len() {
        match local.read(&mut block[used..]) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if start.elapsed() >= DRAIN {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(used)
}

struct Feedback {
    bytes: [u8; 8192],
    pending: std::ops::Range<usize>,
    closed: bool,
}

impl Feedback {
    fn new() -> Self {
        Self {
            bytes: [0; 8192],
            pending: 0..0,
            closed: false,
        }
    }

    fn poll(
        &mut self,
        mut remote: &TcpStream,
        mut local: &TcpStream,
        draining: bool,
    ) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        if self.pending.is_empty() {
            match remote.read(&mut self.bytes) {
                Ok(0) => {
                    // A clean server FIN permits writes in the other direction.
                    self.closed = true;
                    let _ = local.shutdown(Shutdown::Write);
                    return Ok(());
                }
                Ok(n) => self.pending = 0..n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        match local.write(&self.bytes[self.pending.clone()]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => self.pending.start += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // Late responses have no local reader after AVIO closes.
            Err(_) if draining => self.closed = true,
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Token bucket in microbytes. Allow 7% for protocol overhead and recovery,
/// but never accumulate more than 18 ms of credit while idle or blocked.
#[derive(Default)]
struct Pacer {
    last: Option<u64>,
    credit: u64,
}

impl Pacer {
    fn allow(&mut self, now_us: u64, kbps: u32, wanted: usize) -> usize {
        let bytes_sec = u64::from(kbps.max(1)) * 125 * 107 / 100;
        let elapsed = self
            .last
            .replace(now_us)
            .map_or(18_000, |t| now_us.saturating_sub(t).min(18_000));
        self.credit = (self.credit + elapsed * bytes_sec).min(18_000 * bytes_sec);
        let available = usize::try_from(self.credit / 1_000_000).unwrap_or(usize::MAX);
        // Avoid spending every tiny fraction of regenerated credit on one
        // small TCP segment when send() itself takes a few microseconds.
        let slice = usize::try_from((bytes_sec / 500).max(1)).unwrap_or(usize::MAX);
        if available < wanted.min(slice).min(8192) {
            return 0;
        }
        wanted.min(available).min(8192)
    }

    fn spend(&mut self, bytes: usize) {
        self.credit -= bytes as u64 * 1_000_000;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_address_requires_an_exact_case_insensitive_hostname() {
        let host = "ingest.example.test";
        assert_eq!(source_ip(host, None, None).unwrap(), None);
        assert_eq!(source_ip(host, None, Some("bad")).unwrap(), None);
        for other in [
            "other.example.test",
            "example.test",
            "*.example.test",
            "ingest.example.test:1935",
            "ingest.example.test.",
        ] {
            assert_eq!(source_ip(host, Some(other), Some("bad")).unwrap(), None);
        }
        let selected = Some("INGEST.Example.Test");
        let ipv4 = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(source_ip(host, selected, Some("127.0.0.1")).unwrap(), ipv4);
        assert_eq!(
            source_ip(host, selected, Some("::1")).unwrap(),
            Some(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST))
        );
        for source in [
            None,
            Some(""),
            Some("bad"),
            Some("0.0.0.0"),
            Some("::"),
            Some("::ffff:0.0.0.0"),
            Some("224.0.0.1"),
            Some("255.255.255.255"),
        ] {
            assert_eq!(
                source_ip(host, selected, source).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn matching_bind_uses_a_local_port_and_cannot_fallback_across_families() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let driver = Driver {
            drain: Arc::default(),
            control: Arc::default(),
            closing: Arc::default(),
            trace: Trace::default(),
            video: Arc::new(AtomicU32::new(4000)),
            audio: 192,
            timeout: Duration::from_secs(2),
            host: Ipv4Addr::LOCALHOST.to_string(),
            port: server.local_addr().unwrap().port(),
        };
        let wrong = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        assert_eq!(
            driver.connect_with_source(Some(wrong)).unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
        let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let client = driver.connect_with_source(Some(source)).unwrap();
        assert_eq!(client.local_addr().unwrap().ip(), source);
        assert_ne!(client.local_addr().unwrap().port(), 0);
    }

    #[test]
    fn wan_send_buffer_is_bounded_after_connect() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let driver = Driver {
            drain: Arc::default(),
            control: Arc::default(),
            closing: Arc::default(),
            trace: Trace::default(),
            video: Arc::new(AtomicU32::new(8000)),
            audio: 192,
            timeout: Duration::from_secs(2),
            host: Ipv4Addr::LOCALHOST.to_string(),
            port: server.local_addr().unwrap().port(),
        };
        let client = driver.connect_with_source(None).unwrap();
        let actual = socket2::SockRef::from(&client).send_buffer_size().unwrap();
        println!("SO_SNDBUF requested={SEND_BUFFER} actual={actual} bytes");
        assert!(client.nodelay().unwrap());
        assert!((524_288..=1_048_576).contains(&SEND_BUFFER));
        assert!(actual <= 1_048_576);
        // On Linux an unprivileged process cannot raise the host ceiling.
        #[cfg(not(target_os = "linux"))]
        assert!(actual >= 524_288);
    }

    #[test]
    fn tls_uses_the_original_host_and_never_switches_to_plaintext() {
        let endpoint = Endpoint::parse("rtmps://account:fake@example.test:4443/live/").unwrap();
        assert_eq!(endpoint.verify_host(), Some("example.test"));
        assert_eq!(endpoint.tc_url(), "rtmps://example.test:4443/live");
        assert_eq!(
            endpoint.local(32000),
            "rtmps://account:fake@localhost:32000/live"
        );
        assert_eq!(endpoint.port, 4443);
        assert_eq!(
            Endpoint::parse("rtmps://example.test/live").unwrap().port,
            443
        );
        let ipv6 = Endpoint::parse("rtmp://[::1]/live").unwrap();
        assert_eq!(ipv6.host, "::1");
        assert_eq!(ipv6.port, 1935);
        assert_eq!(ipv6.local(33000), "rtmp://127.0.0.1:33000/live");
        assert!(Endpoint::parse("rtmp://example.test:0/live").is_err());
    }

    #[test]
    fn token_bucket_smooths_a_large_idr_and_follows_live_rates() {
        for rate in [4000, 6000, 8000, 12_000] {
            let mut pacer = Pacer::default();
            let mut pending = 200 * 1024;
            let mut peak = 0;
            let mut window = Window::default();
            for us in (0..500_000).step_by(2_000) {
                loop {
                    let allowed = pacer.allow(us, rate, pending);
                    if allowed == 0 {
                        break;
                    }
                    pacer.spend(allowed);
                    pending -= allowed;
                    peak = peak.max(window.update(us, allowed as u64));
                }
                if us == 0 {
                    assert!(pending > 160 * 1024);
                }
            }
            assert_eq!(pending, 0);
            assert!(peak <= u64::from(rate) * 127 / 100);
            let low = pacer.allow(1_000_000, 4000, 100_000);
            pacer.spend(low);
            let high = pacer.allow(1_005_000, 12_000, 100_000);
            assert!(high > pacer.allow(1_005_000, 2000, 100_000));
        }
    }

    fn loopback_pair() -> (Bridge, TcpStream, TcpStream, Arc<AtomicBool>) {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket2::SockRef::from(&server)
            .set_recv_buffer_size(65536)
            .unwrap();
        let url = format!("rtmp://{}/live", server.local_addr().unwrap());
        let target = Endpoint::parse(&url).unwrap();
        let timeout = Duration::from_secs(3);
        let drain = Arc::new(AtomicBool::new(false));
        let bridge = Bridge::start(
            &target,
            timeout,
            Arc::new(AtomicU32::new(4000)),
            192,
            Trace::default(),
            drain.clone(),
        )
        .unwrap();
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.port)).unwrap();
        client.set_read_timeout(Some(timeout)).unwrap();
        client.set_write_timeout(Some(timeout)).unwrap();
        server.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let peer = loop {
            if let Ok((peer, _)) = server.accept() {
                break peer;
            }
            assert!(start.elapsed() < timeout);
            thread::sleep(Duration::from_millis(5));
        };
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(timeout)).unwrap();
        peer.set_write_timeout(Some(timeout)).unwrap();
        (bridge, client, peer, drain)
    }

    #[test]
    fn loopback_paces_and_drains_exact_bytes_in_both_directions() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        peer.write_all(b"ack").unwrap();
        let mut ack = [0; 3];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(ack, *b"ack");
        let body = vec![0x21; 128 * 1024];
        let now = Instant::now();
        client.write_all(&body).unwrap();
        let mut received = vec![0; body.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(body, received);
        assert!(now.elapsed() >= Duration::from_millis(175));
        drain.store(true, Ordering::Release);
        client.write_all(&body).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).unwrap();
        assert_eq!(body, tail);
        bridge.finish().unwrap();
    }

    #[test]
    fn slow_reader_with_late_ack_receives_the_entire_kernel_send_buffer() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        drain.store(true, Ordering::Release);
        let body = vec![0x31; 860_160];
        let start = Instant::now();
        client.write_all(&body).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        bridge.finish().unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));

        let mut received = Vec::new();
        let mut buffer = [0; 8192];
        let mut ack = false;
        loop {
            let count = peer.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            received.extend_from_slice(&buffer[..count]);
            if !ack && received.len() >= 500_000 {
                peer.write_all(&[0x41; 16]).unwrap();
                ack = true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        peer.shutdown(Shutdown::Write).unwrap();
        assert!(ack);
        assert_eq!(received.len(), body.len());
        assert_eq!(received, body);
    }

    #[test]
    fn closing_groups_commands_and_keeps_late_acks_off_the_local_socket() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        drain.store(true, Ordering::Release);
        // Final media can still depend on feedback, even after drain starts.
        peer.write_all(b"ack").unwrap();
        let mut ack = [0; 3];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"ack");

        bridge.begin_close();
        client.write_all(b"FCUnpublish").unwrap();
        peer.write_all(b"late").unwrap();
        thread::sleep(Duration::from_millis(10));
        peer.set_nonblocking(true).unwrap();
        client.set_nonblocking(true).unwrap();
        for socket in [&peer, &client] {
            let err = socket.peek(&mut [0]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        }
        peer.set_nonblocking(false).unwrap();
        client.set_nonblocking(false).unwrap();
        client.write_all(b"deleteStream").unwrap();
        drop(client);
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"FCUnpublishdeleteStream");
        peer.shutdown(Shutdown::Write).unwrap();
        bridge.finish().unwrap();
    }

    #[test]
    fn closing_preserves_a_tail_larger_than_one_relay_block() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        drain.store(true, Ordering::Release);
        bridge.begin_close();
        let data = vec![0x51; 3 * 16 * 1024 + 19];
        client.write_all(&data).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, data);
        peer.shutdown(Shutdown::Write).unwrap();
        bridge.finish().unwrap();
    }

    #[test]
    fn remote_fin_still_allows_the_complete_trailer() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        drain.store(true, Ordering::Release);
        client.write_all(b"tail").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"tail");
        bridge.finish().unwrap();
    }

    #[test]
    fn real_tcp_reset_during_drain_is_not_a_successful_shutdown() {
        let (bridge, mut client, mut peer, drain) = loopback_pair();
        client.write_all(b"prefix").unwrap();
        let mut received = [0; 6];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, *b"prefix");
        drain.store(true, Ordering::Release);
        socket2::SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(peer);
        let start = Instant::now();
        while !bridge.control.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }
        let failure = bridge.finish().unwrap_err();
        assert!(
            matches!(failure,MediaError::Io(e) if matches!(e.kind(),io::ErrorKind::ConnectionReset|io::ErrorKind::ConnectionAborted|io::ErrorKind::BrokenPipe))
        );
    }

    #[test]
    fn final_status_propagates_socket_fault_worker_exit_and_drain_timeout() {
        fn bridge() -> (Bridge, crossbeam_channel::Sender<io::Result<()>>) {
            let (send, done) = bounded(1);
            (
                Bridge {
                    port: 0,
                    control: Arc::default(),
                    done,
                    plain_close: None,
                },
                send,
            )
        }

        let (failed, tx) = bridge();
        tx.send(Err(io::ErrorKind::ConnectionReset.into())).unwrap();
        assert!(
            matches!(failed.finish(),Err(MediaError::Io(e)) if e.kind()==io::ErrorKind::ConnectionReset)
        );

        let (gone, tx) = bridge();
        drop(tx);
        assert!(matches!(gone.finish(), Err(MediaError::Disconnected)));

        let (blocked, _tx) = bridge();
        let control = blocked.control.clone();
        let started = Instant::now();
        assert!(matches!(blocked.finish(), Err(MediaError::Timeout)));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(control.load(Ordering::Acquire));
    }
}
