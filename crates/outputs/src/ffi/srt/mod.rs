//! Exclusive owner of an SRT live sender. Nonblocking calls, including
//! connect and accept, keep cancellation independent of network timeouts.
#![forbid(unsafe_op_in_unsafe_fn)]

mod runtime;
#[cfg(test)]
mod tests;
pub(crate) use runtime::SrtRuntime;

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
#[allow(clippy::upper_case_acronyms)]
mod raw {
    include!(concat!(env!("OUT_DIR"), "/srt_bindings.rs"));
}

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use skmix_core::MediaError;
use socket2::SockAddr;

use skmix_config::{SrtMode, SrtOutputConfig};

const CONNECT_MS: i32 = 750;
const POLL: Duration = Duration::from_millis(10);
const MAX_SID: usize = 512;

fn last_error() -> i32 {
    // SAFETY: Reads only this thread's SRT error code. Do not fetch the
    // native error text since it can include connection parameters.
    unsafe { raw::srt_getlasterror(ptr::null_mut()) }
}

fn checked(rc: i32, action: &str) -> Result<(), MediaError> {
    if rc < 0 {
        Err(MediaError::Network(format!(
            "SRT {action} failed ({})",
            last_error()
        )))
    } else {
        Ok(())
    }
}

fn retryable() -> bool {
    let error = i64::from(last_error());
    error == i64::from(raw::SRT_EASYNCRCV) || error == i64::from(raw::SRT_ETIMEOUT)
}

fn host(config: &SrtOutputConfig) -> &str {
    config
        .address
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
}

fn address(config: &SrtOutputConfig, cancel: Option<&AtomicBool>) -> Result<SockAddr, MediaError> {
    let host = host(config);
    let port = config.port;
    let ip = match host {
        "" if cancel.is_none() => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        _ => {
            if let Ok(ip) = host.parse::<IpAddr>() {
                ip
            } else if let Some(stop) = cancel {
                // A platform resolver can outlive a connection. It holds no
                // socket, runtime guard, secret, callback or channel reference.
                let host = host.to_owned();
                let (tx, rx) = mpsc::sync_channel(1);
                thread::Builder::new()
                    .name("srt-resolve".into())
                    .spawn(move || {
                        let result = (host.as_str(), port)
                            .to_socket_addrs()
                            .ok()
                            .and_then(|mut addresses| addresses.next());
                        let _ = tx.send(result);
                    })?;
                let started = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    match rx.recv_timeout(POLL) {
                        Ok(Some(address)) => return Ok(address.into()),
                        Err(mpsc::RecvTimeoutError::Timeout)
                            if started.elapsed() < Duration::from_millis(750) => {}
                        _ => {
                            return Err(MediaError::Network("SRT address resolution failed".into()))
                        }
                    }
                }
                return Err(MediaError::Disconnected);
            } else {
                return Err(MediaError::InvalidConfig(
                    "SRT listener needs a local IP address".into(),
                ));
            }
        }
    };
    Ok(SocketAddr::new(ip, port).into())
}

fn address_length(address: &SockAddr) -> Result<i32, MediaError> {
    i32::try_from(i64::from(address.len())).map_err(|_| MediaError::SizeOverflow)
}

/// One live connection. The muxer opens a new connection after any send failure.
pub struct SrtSocket {
    id: raw::SRTSOCKET,
    stop: Arc<AtomicBool>,
    _runtime: SrtRuntime,
    last_write: Option<Instant>,
}

impl Drop for SrtSocket {
    fn drop(&mut self) {
        self.drain();
        // SAFETY: The native socket has exactly one owner. Its runtime
        // guard remains live until the nonblocking close has returned.
        unsafe { raw::srt_close(self.id) };
    }
}

impl SrtSocket {
    fn new(config: &SrtOutputConfig, stop: &Arc<AtomicBool>) -> Result<Self, MediaError> {
        let runtime = SrtRuntime::acquire()?;
        // SAFETY: Startup succeeded. Wrap every valid socket before any
        // fallible configuration so early returns always close it.
        let id = unsafe { raw::srt_create_socket() };
        checked(id, "create")?;
        let socket = Self {
            id,
            stop: Arc::clone(stop),
            _runtime: runtime,
            last_write: None,
        };
        let latency = i32::try_from(config.latency_ms)
            .map_err(|_| MediaError::InvalidConfig("SRT latency out of range".into()))?;
        socket.integer(raw::SRTO_LATENCY, latency)?;
        socket.integer(raw::SRTO_CONNTIMEO, CONNECT_MS)?;
        socket.integer(raw::SRTO_PAYLOADSIZE, 1316)?;
        socket.integer(raw::SRTO_PEERIDLETIMEO, 1500)?;
        socket.boolean(raw::SRTO_SENDER, true)?;
        socket.boolean(raw::SRTO_ENFORCEDENCRYPTION, true)?;
        socket.boolean(raw::SRTO_SNDSYN, false)?;
        socket.boolean(raw::SRTO_RCVSYN, false)?;
        if let Some(secret) = &config.passphrase {
            let bytes = secret.expose_secret().as_bytes();
            if !(10..=79).contains(&bytes.len()) || bytes.contains(&0) {
                return Err(MediaError::InvalidConfig(
                    "SRT requires 10–79 non-NUL passphrase bytes".into(),
                ));
            }
            socket.integer(raw::SRTO_PBKEYLEN, 16)?;
            socket.string(raw::SRTO_PASSPHRASE, bytes)?;
        }
        if let Some(stream) = &config.stream_id {
            if stream.len() > MAX_SID || stream.as_bytes().contains(&0) {
                return Err(MediaError::InvalidConfig("invalid SRT stream ID".into()));
            }
            if config.mode == SrtMode::Caller {
                socket.string(raw::SRTO_STREAMID, stream.as_bytes())?;
            }
        }
        Ok(socket)
    }

    fn integer(&self, option: raw::SRT_SOCKOPT, value: i32) -> Result<(), MediaError> {
        // SAFETY: Only int32 options are passed here. SRT copies the value
        // synchronously from this aligned stack slot on the socket owner thread.
        let rc = unsafe { raw::srt_setsockflag(self.id, option, (&raw const value).cast(), 4) };
        checked(rc, "set integer option")
    }

    fn string(&self, option: raw::SRT_SOCKOPT, value: &[u8]) -> Result<(), MediaError> {
        let len = i32::try_from(value.len()).map_err(|_| MediaError::SizeOverflow)?;
        // SAFETY: Both string options accept a length-delimited byte array
        // which remains live throughout this call and is copied by SRT.
        let rc = unsafe { raw::srt_setsockflag(self.id, option, value.as_ptr().cast(), len) };
        checked(rc, "set string option")
    }

    fn boolean(&self, option: raw::SRT_SOCKOPT, value: bool) -> Result<(), MediaError> {
        // SAFETY: These flags take a one-byte SDK boolean copied during this call.
        let rc = unsafe { raw::srt_setsockflag(self.id, option, (&raw const value).cast(), 1) };
        checked(rc, "set boolean option")
    }

    /// Open a Caller, or wait for one matching peer in Listener mode.
    ///
    /// # Errors
    /// Invalid setup, failed handshake, timeout or cancellation.
    pub fn connect(config: &SrtOutputConfig, stop: &Arc<AtomicBool>) -> Result<Self, MediaError> {
        if stop.load(Ordering::Acquire) {
            return Err(MediaError::Disconnected);
        }
        if config.port == 0 || (config.mode == SrtMode::Caller && host(config).is_empty()) {
            return Err(MediaError::InvalidConfig("invalid SRT endpoint".into()));
        }
        let caller = config.mode == SrtMode::Caller;
        let endpoint = address(config, caller.then_some(stop.as_ref()))?;
        let socket = Self::new(config, stop)?;
        if caller {
            socket.dial(&endpoint)
        } else {
            socket.accept(&endpoint, config.stream_id.as_deref())
        }
    }

    fn dial(self, address: &SockAddr) -> Result<Self, MediaError> {
        let length = address_length(address)?;
        // SAFETY: This socket is live. The OS-specific sockaddr and length
        // are borrowed only during initiation of the asynchronous connection.
        let rc = unsafe { raw::srt_connect(self.id, address.as_ptr().cast(), length) };
        checked(rc, "connect")?;
        let started = Instant::now();
        while !self.stop.load(Ordering::Acquire) {
            // SAFETY: The socket cannot be closed during this exclusive operation.
            let state = unsafe { raw::srt_getsockstate(self.id) };
            match state {
                raw::SRTS_CONNECTED => return Ok(self),
                raw::SRTS_CONNECTING if started.elapsed() < Duration::from_millis(750) => {
                    thread::sleep(POLL);
                }
                raw::SRTS_CONNECTING => return Err(MediaError::Timeout),
                _ => return Err(MediaError::SignalLost),
            }
        }
        Err(MediaError::Disconnected)
    }

    fn accept(&self, address: &SockAddr, stream: Option<&str>) -> Result<Self, MediaError> {
        let length = address_length(address)?;
        // SAFETY: The sockaddr from socket2 has the correct platform layout
        // and size. Both calls operate on the still-owned listener.
        unsafe {
            checked(
                raw::srt_bind(self.id, address.as_ptr().cast(), length),
                "bind",
            )?;
            checked(raw::srt_listen(self.id, 1), "listen")?;
        }
        while !self.stop.load(Ordering::Acquire) {
            // SAFETY: Nonblocking accept on a live listener. Peer address
            // and length are optional and omitted as a pair.
            let id = unsafe { raw::srt_accept(self.id, ptr::null_mut(), ptr::null_mut()) };
            if id < 0 && retryable() {
                thread::sleep(POLL);
                continue;
            }
            checked(id, "accept")?;
            let socket = Self {
                id,
                stop: Arc::clone(&self.stop),
                _runtime: SrtRuntime::acquire()?,
                last_write: None,
            };
            if let Some(expected) = stream {
                if !socket.matches_id(expected)? {
                    continue;
                }
            }
            socket.boolean(raw::SRTO_SNDSYN, false)?;
            return Ok(socket);
        }
        Err(MediaError::Disconnected)
    }

    fn matches_id(&self, expected: &str) -> Result<bool, MediaError> {
        let mut bytes = [0u8; MAX_SID + 1];
        let mut size = i32::try_from(bytes.len()).map_err(|_| MediaError::SizeOverflow)?;
        // SAFETY: The accepted socket is live. Storage has room for the full
        // SDK stream ID and terminator. Both output pointers stay local.
        let rc = unsafe {
            raw::srt_getsockflag(
                self.id,
                raw::SRTO_STREAMID,
                bytes.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        checked(rc, "read stream ID")?;
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(&bytes[..len] == expected.as_bytes())
    }

    /// Send 1–7 whole MPEG-TS packets as one SRT live message.
    ///
    /// # Errors
    /// Returns malformed input, cancellation, sustained buffer pressure or link loss.
    pub fn send(&mut self, data: &[u8]) -> Result<(), MediaError> {
        if !valid_datagram(data) {
            return Err(MediaError::UnsupportedFormat);
        }
        let size = i32::try_from(data.len()).map_err(|_| MediaError::SizeOverflow)?;
        let started = Instant::now();
        while !self.stop.load(Ordering::Acquire) {
            // SAFETY: The SDK synchronously copies at most size immutable
            // bytes. SNDSYN is false and this worker owns the live connection.
            let sent = unsafe { raw::srt_sendmsg(self.id, data.as_ptr().cast(), size, -1, 1) };
            if sent == size {
                self.last_write = Some(Instant::now());
                return Ok(());
            }
            if sent >= 0 || i64::from(last_error()) != i64::from(raw::SRT_EASYNCSND) {
                return Err(MediaError::SignalLost);
            }
            if started.elapsed() >= Duration::from_millis(250) {
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_millis(2));
        }
        Err(MediaError::Disconnected)
    }

    fn integer_option(&self, option: raw::SRT_SOCKOPT) -> Option<i32> {
        let mut value = 0i32;
        let mut size = 4;
        // SAFETY: The caller selects an i32 socket option. The live socket
        // writes into an aligned four-byte slot during this synchronous call.
        let rc = unsafe {
            raw::srt_getsockflag(self.id, option, (&raw mut value).cast(), &raw mut size)
        };
        (rc == 0 && size == 4).then_some(value)
    }

    /// True only when the live sender negotiated AES-128 and the peer
    /// reported a successful key exchange.
    #[must_use]
    pub fn aes128_active(&self) -> bool {
        self.integer_option(raw::SRTO_PBKEYLEN) == Some(16)
            && self
                .integer_option(raw::SRTO_SNDKMSTATE)
                .is_some_and(|state| i64::from(state) == i64::from(raw::SRT_KM_S_SECURED))
    }

    fn drain(&self) {
        let Some(last) = self.last_write else {
            return;
        };
        // A successful srt_sendmsg only enqueues data. Allow the peer's
        // timestamp-based receiver to play out the end of a healthy stream
        // before closing, within a bounded part of the 500 ms stop budget.
        let Some(delay) = self.integer_option(raw::SRTO_PEERLATENCY) else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(220);
        let playout = Duration::from_millis(u64::from(delay.max(0).unsigned_abs()) + 25);
        while Instant::now() < deadline {
            // SAFETY: Only this connection owner accesses the live handle.
            if unsafe { raw::srt_getsockstate(self.id) } != raw::SRTS_CONNECTED {
                break;
            }
            if last.elapsed() >= playout && self.integer_option(raw::SRTO_SNDDATA) == Some(0) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// RTT (ms), loss (%) and sending rate (Mbit/s) since the previous sample.
    #[must_use]
    pub fn stats(&mut self) -> (f64, f64, f64) {
        self.sample()
            .map_or((0.0, 0.0, 0.0), |s| (s.rtt_ms, s.loss_pct, s.mbps))
    }

    pub(crate) fn sample(&mut self) -> Option<crate::worker::SrtSample> {
        // SAFETY: The C record contains only numeric fields. The SDK
        // overwrites this zeroed stack allocation synchronously, clearing
        // interval counters without resetting cumulative statistics.
        let sample = unsafe {
            let mut stats = std::mem::zeroed::<raw::SRT_TRACEBSTATS>();
            if raw::srt_bistats(self.id, &raw mut stats, 1, 1) < 0 {
                return None;
            }
            stats
        };
        let sent = f64::from(u32::try_from(sample.pktSent).unwrap_or(u32::MAX));
        let lost = f64::from(sample.pktSndLoss.max(0));
        Some(crate::worker::SrtSample {
            rtt_ms: sample.msRTT,
            loss_pct: (100.0 * lost / sent.max(1.0)).min(100.0),
            mbps: sample.mbpsSendRate,
            sent: sample.pktSentTotal,
            lost: sample.pktSndLossTotal,
            retransmitted: sample.pktRetransTotal,
            dropped: sample.pktSndDropTotal,
        })
    }
}

fn valid_datagram(data: &[u8]) -> bool {
    (188..=1316).contains(&data.len())
        && data.len() % 188 == 0
        && data.chunks_exact(188).all(|p| p[0] == 0x47)
}

#[test]
fn transport_accepts_only_complete_synced_packets() {
    let mut bytes = [0x47; 188 * 8];
    for size in 0..=bytes.len() {
        assert_eq!(
            valid_datagram(&bytes[..size]),
            size % 188 == 0 && (1..=7).contains(&(size / 188))
        );
    }
    bytes[188] = 0;
    assert!(!valid_datagram(&bytes[..1316]));
}
