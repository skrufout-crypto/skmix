use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use skmix_core::MediaError;
use socket2::SockAddr;

use super::{raw, SrtRuntime, SrtStats};
use crate::srt::SrtConfig;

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

fn host(config: &SrtConfig) -> &str {
    config
        .address
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
}

fn address(config: &SrtConfig, cancel: Option<&AtomicBool>) -> Result<SockAddr, MediaError> {
    let host = host(config);
    let port = config.port;
    let ip = match host {
        "" if cancel.is_none() => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        _ => {
            if let Ok(ip) = host.parse::<IpAddr>() {
                ip
            } else if let Some(stop) = cancel {
                // A platform resolver can outlive a channel. It holds no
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

pub(crate) struct SrtSocket {
    id: raw::SRTSOCKET,
    _runtime: SrtRuntime,
}

impl Drop for SrtSocket {
    fn drop(&mut self) {
        // SAFETY: The descriptor has exactly one owner. Its runtime guard is
        // still live and all reads on the channel thread have stopped.
        unsafe { raw::srt_close(self.id) };
    }
}

impl SrtSocket {
    fn new(config: &SrtConfig, caller: bool) -> Result<Self, MediaError> {
        let runtime = SrtRuntime::acquire()?;
        // SAFETY: Startup succeeded. Wrap every valid socket before any
        // fallible configuration so early returns always close it.
        let id = unsafe { raw::srt_create_socket() };
        checked(id, "create")?;
        let socket = Self {
            id,
            _runtime: runtime,
        };
        let latency = i32::try_from(config.latency_ms)
            .map_err(|_| MediaError::InvalidConfig("SRT latency out of range".into()))?;
        socket.integer(raw::SRTO_LATENCY, latency)?;
        socket.integer(raw::SRTO_CONNTIMEO, CONNECT_MS)?;
        socket.integer(raw::SRTO_RCVTIMEO, 35)?;
        socket.blocking(false)?;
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
            if caller {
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

    fn blocking(&self, enabled: bool) -> Result<(), MediaError> {
        // SAFETY: SRTO_RCVSYN is the SDK's one-byte bool, borrowed only
        // for the duration of this call on the owning socket thread.
        let rc = unsafe {
            raw::srt_setsockflag(self.id, raw::SRTO_RCVSYN, (&raw const enabled).cast(), 1)
        };
        checked(rc, "configure receive mode")
    }

    pub(crate) fn connect(config: &SrtConfig, stop: &AtomicBool) -> Result<Self, MediaError> {
        let address = address(config, Some(stop))?;
        let length = address_length(&address)?;
        let socket = Self::new(config, true)?;
        // SAFETY: socket2 supplies the OS-specific sockaddr and exact length.
        // RCVSYN is false; connect copies the peer address and starts asynchronously.
        let rc = unsafe { raw::srt_connect(socket.id, address.as_ptr().cast(), length) };
        checked(rc, "connect")?;
        let started = Instant::now();
        while !stop.load(Ordering::Acquire) {
            // SAFETY: The socket cannot close while this worker owns it.
            let state = unsafe { raw::srt_getsockstate(socket.id) };
            match state {
                raw::SRTS_CONNECTED => {
                    socket.blocking(true)?;
                    return Ok(socket);
                }
                raw::SRTS_CONNECTING if started.elapsed() < Duration::from_millis(750) => {
                    thread::sleep(POLL);
                }
                raw::SRTS_CONNECTING => return Err(MediaError::Timeout),
                _ => return Err(MediaError::SignalLost),
            }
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

    pub(super) fn receive(&mut self, data: &mut [u8]) -> Result<usize, MediaError> {
        let len = i32::try_from(data.len()).map_err(|_| MediaError::SizeOverflow)?;
        // SAFETY: Native recv can write at most len bytes into this uniquely
        // borrowed datagram buffer and cannot retain its address.
        let rc = unsafe { raw::srt_recvmsg(self.id, data.as_mut_ptr().cast(), len) };
        if rc < 0 && retryable() {
            return Err(MediaError::Timeout);
        }
        usize::try_from(rc)
            .ok()
            .filter(|&n| n > 0 && n <= data.len())
            .ok_or(MediaError::SignalLost)
    }

    pub(super) fn stats(&self, retransmitted: u64) -> Option<SrtStats> {
        // SAFETY: SRT_TRACEBSTATS is a C numeric record. Zero is valid for
        // every field. The live socket writes the record synchronously and
        // resets only interval counters. Totals remain cumulative.
        let sample = unsafe {
            let mut stats = std::mem::zeroed::<raw::SRT_TRACEBSTATS>();
            if raw::srt_bistats(self.id, &raw mut stats, 1, 1) < 0 {
                return None;
            }
            stats
        };
        let received = f64::from(u32::try_from(sample.pktRecv).unwrap_or(u32::MAX));
        let lost = f64::from(sample.pktRcvLoss.max(0));
        Some(SrtStats {
            rtt_ms: sample.msRTT,
            loss_pct: 100.0 * lost / (received + lost).max(1.0),
            mbps: sample.mbpsRecvRate,
            packets: sample.pktRecvTotal,
            loss_total: sample.pktRcvLossTotal,
            late_drop_total: sample.pktRcvDropTotal,
            retransmitted_total: retransmitted
                .saturating_add(u64::from(sample.pktRcvRetrans.max(0).unsigned_abs())),
        })
    }
}

pub(crate) struct Listener {
    socket: SrtSocket,
    stream_id: Option<String>,
}

impl Listener {
    pub(crate) fn bind(config: &SrtConfig) -> Result<Self, MediaError> {
        let address = address(config, None)?;
        let length = address_length(&address)?;
        let socket = SrtSocket::new(config, false)?;
        // SAFETY: The address is valid for its platform and borrowed only
        // during bind. The unique socket is live for both SDK calls.
        unsafe {
            checked(
                raw::srt_bind(socket.id, address.as_ptr().cast(), length),
                "bind",
            )?;
            checked(raw::srt_listen(socket.id, 1), "listen")?;
        }
        Ok(Self {
            socket,
            stream_id: config.stream_id.clone(),
        })
    }

    pub(crate) fn accept(&mut self, stop: &AtomicBool) -> Result<SrtSocket, MediaError> {
        while !stop.load(Ordering::Acquire) {
            // SAFETY: Listener is nonblocking, uniquely borrowed and live.
            // The optional peer address and length outputs are both omitted.
            let id = unsafe { raw::srt_accept(self.socket.id, ptr::null_mut(), ptr::null_mut()) };
            if id < 0 && retryable() {
                thread::sleep(POLL);
                continue;
            }
            checked(id, "accept")?;
            let socket = SrtSocket {
                id,
                _runtime: SrtRuntime::acquire()?,
            };
            if let Some(expected) = &self.stream_id {
                if !socket.matches_id(expected)? {
                    continue;
                }
            }
            socket.integer(raw::SRTO_RCVTIMEO, 35)?;
            socket.blocking(true)?;
            return Ok(socket);
        }
        Err(MediaError::Disconnected)
    }
}
