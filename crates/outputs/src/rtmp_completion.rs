//! A TCP write completion only confirms local kernel acceptance. On Windows,
//! closing immediately after `SD_SEND` can reset the peer if it sends a late
//! RTMP acknowledgement. Keep the read direction open past operator stop.
use std::{
    io::{self, Read},
    net::TcpStream,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

const MAX_PENDING: usize = 16;
const READ_LIMIT: Duration = Duration::from_millis(4800);
const EXIT_LIMIT: Duration = Duration::from_secs(5);

/// Summary of outbound RTMP connections retired since the previous exit wait.
/// A timeout means orderly peer shutdown could not be confirmed.
#[derive(Clone, Copy, Default, Debug)]
pub struct RtmpCompletion {
    pub completed: usize,
    pub failed: usize,
    pub timed_out: usize,
    pub pending: usize,
    pub elapsed_ms: u64,
}

impl RtmpCompletion {
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.failed == 0 && self.timed_out == 0 && self.pending == 0
    }
}

#[derive(Default)]
struct Registry {
    state: Mutex<RtmpCompletion>,
    changed: Condvar,
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

impl Registry {
    fn register(&self) -> io::Result<Tail<'_>> {
        let mut state = self.state.lock();
        if state.pending >= MAX_PENDING {
            return Err(io::Error::other("too many closing RTMP connections"));
        }
        state.pending += 1;
        Ok(Tail {
            owner: self,
            deadline: Instant::now() + READ_LIMIT,
            outcome: Outcome::Failed,
        })
    }

    fn wait(&self, budget: Duration) -> RtmpCompletion {
        let started = Instant::now();
        let mut state = self.state.lock();
        while state.pending > 0 {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            self.changed.wait_for(&mut state, remaining);
        }
        let mut report = *state;
        *state = RtmpCompletion {
            pending: report.pending,
            ..RtmpCompletion::default()
        };
        report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        report
    }
}

enum Outcome {
    Fin,
    Failed,
    Timeout,
}

pub(crate) struct Tail<'a> {
    owner: &'a Registry,
    deadline: Instant,
    outcome: Outcome,
}

impl Tail<'static> {
    pub(crate) fn register() -> io::Result<Self> {
        registry().register()
    }
}

impl Tail<'_> {
    /// The socket is already nonblocking and half-closed. No controller,
    /// packet queue, credentials, trace file or encoder is retained here.
    pub(crate) fn read_to_fin(mut self, mut socket: TcpStream) {
        let mut bytes = [0u8; 8192];
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.outcome = Outcome::Timeout;
                break;
            }
            match socket.read(&mut bytes) {
                Ok(0) => {
                    self.outcome = Outcome::Fin;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    tracing::warn!(
                        os_error = e.raw_os_error().unwrap_or_default(),
                        "RTMP socket failed after send shutdown"
                    );
                    break;
                }
            }
        }
        drop(socket);
    }
}

impl Drop for Tail<'_> {
    fn drop(&mut self) {
        let mut state = self.owner.state.lock();
        state.pending -= 1;
        match self.outcome {
            Outcome::Fin => state.completed += 1,
            Outcome::Failed => state.failed += 1,
            Outcome::Timeout => state.timed_out += 1,
        }
        self.owner.changed.notify_all();
    }
}

/// Call once on process exit after stopping all controllers, outside the UI
/// event loop. All unfinished RTMP sockets share one five-second wait budget.
#[must_use]
pub fn wait_for_rtmp_completion() -> RtmpCompletion {
    let report = registry().wait(EXIT_LIMIT);
    tracing::info!(
        completed = report.completed,
        failed = report.failed,
        timed_out = report.timed_out,
        pending = report.pending,
        elapsed_ms = report.elapsed_ms,
        "RTMP exit wait"
    );
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn registry_is_bounded_and_wait_shares_one_budget() {
        let pending = Registry::default();
        let mut leases: Vec<_> = (0..MAX_PENDING)
            .map(|_| pending.register().unwrap())
            .collect();
        assert!(pending.register().is_err());
        let report = pending.wait(Duration::from_millis(20));
        assert_eq!(report.pending, MAX_PENDING);
        assert!(report.elapsed_ms < 250 && !report.is_success());
        leases[0].outcome = Outcome::Fin;
        leases[1].outcome = Outcome::Timeout;
        drop(leases);
        let result = pending.wait(Duration::ZERO);
        assert_eq!(
            (
                result.completed,
                result.timed_out,
                result.failed,
                result.pending
            ),
            (1, 1, MAX_PENDING - 2, 0)
        );
        assert!(!result.is_success());
        assert!(pending.wait(Duration::ZERO).is_success());
    }

    #[test]
    fn late_reset_after_send_shutdown_is_reported_at_exit() {
        use std::io::Write;
        let pending = Registry::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        socket.write_all(b"terminal-packet").unwrap();
        socket.set_nonblocking(true).unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let tail = pending.register().unwrap();
        thread::scope(|scope| {
            scope.spawn(move || tail.read_to_fin(socket));
            socket2::SockRef::from(&peer)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(peer);
            let result = pending.wait(Duration::from_secs(2));
            assert_eq!(
                (
                    result.completed,
                    result.failed,
                    result.timed_out,
                    result.pending
                ),
                (0, 1, 0, 0)
            );
            assert!(!result.is_success());
        });
    }

    #[test]
    fn peer_silence_after_shutdown_is_a_timeout_not_a_reset() {
        let pending = Registry::default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut tail = pending.register().unwrap();
        tail.deadline = Instant::now() + Duration::from_millis(30);
        tail.read_to_fin(socket);
        let result = pending.wait(Duration::ZERO);
        assert_eq!(
            (
                result.completed,
                result.timed_out,
                result.failed,
                result.pending
            ),
            (0, 1, 0, 0)
        );
    }
}
