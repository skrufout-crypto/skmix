//! An adapter owns a single joinable worker. Nothing native crosses this boundary.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use skmix_core::{
    ChannelId, HighPrecisionSleep, InputSender, InputStatus, MediaError, SleepStrategy,
};

#[derive(Clone)]
pub(crate) struct StopToken(pub(crate) Arc<AtomicBool>);

impl StopToken {
    pub(crate) fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Interruptible low-CPU pacing for stills and reconnect delays.
    pub(crate) fn wait_until(&self, deadline: Instant) -> bool {
        self.wait(deadline, false)
    }

    pub(crate) fn wait_precise(&self, deadline: Instant) -> bool {
        self.wait(deadline, true)
    }

    fn wait(&self, deadline: Instant, precise: bool) -> bool {
        while !self.is_stopped() {
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return true;
            }
            if remaining > Duration::from_millis(32) {
                // Leave the final period to the high-resolution timer. unpark()
                // interrupts even a multi-second backoff or a low-rate source.
                thread::park_timeout(remaining.saturating_sub(Duration::from_millis(20)));
            } else if precise {
                HighPrecisionSleep::default().sleep_until(deadline);
            } else {
                thread::sleep(remaining);
            }
        }
        false
    }
}

pub(crate) struct Worker {
    channel: ChannelId,
    running: Option<(StopToken, JoinHandle<()>, InputSender)>,
}

impl Worker {
    pub(crate) fn new(channel: ChannelId) -> Self {
        Self {
            channel,
            running: None,
        }
    }

    pub(crate) fn channel(&self) -> ChannelId {
        self.channel
    }

    pub(crate) fn start(
        &mut self,
        sender: InputSender,
        task: impl FnOnce(InputSender, StopToken) -> Result<(), MediaError> + Send + 'static,
    ) -> Result<(), MediaError> {
        if self.running.is_some() {
            return Err(MediaError::InvalidConfig("input already started".into()));
        }
        let stop = StopToken(Arc::new(AtomicBool::new(false)));
        let cancellation = stop.clone();
        let tx = sender.clone();
        sender.set_status(InputStatus::Connecting);
        let handle = thread::Builder::new()
            .name(format!("skmix-input-{}", self.channel.get() + 1))
            .spawn(move || {
                let report = tx.clone();
                let result = task(tx, cancellation.clone());
                if !cancellation.is_stopped() {
                    if let Err(error) = result {
                        report.set_status(InputStatus::Error(error.to_string()));
                    }
                }
            })
            .map_err(|error| {
                sender.set_status(InputStatus::Error("cannot start input thread".into()));
                MediaError::Io(error)
            })?;
        self.running = Some((stop, handle, sender));
        Ok(())
    }

    pub(crate) fn stop(&mut self) -> Result<(), MediaError> {
        if let Some((stop, handle, sender)) = self.running.take() {
            stop.0.store(true, Ordering::Release);
            handle.thread().unpark();
            if handle.join().is_err() {
                sender.set_status(InputStatus::Error("input thread panicked".into()));
                return Err(MediaError::Fatal("input thread panicked".into()));
            }
            sender.set_status(InputStatus::Idle);
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_worker_joins_and_can_be_restarted() {
        let mut worker = Worker::new(ChannelId::ALL[0]);
        for _ in 0..2 {
            let (tx, rx) = InputSender::new(1);
            let (ready, barrier) = std::sync::mpsc::sync_channel(0);
            worker
                .start(tx.clone(), move |_, token| {
                    ready.send(()).unwrap();
                    assert!(!token.wait_until(Instant::now() + Duration::from_secs(5)));
                    Ok(())
                })
                .unwrap();
            barrier.recv().unwrap();
            assert!(worker.start(tx, |_, _| Ok(())).is_err());
            let start = Instant::now();
            worker.stop().unwrap();
            assert!(start.elapsed() < Duration::from_millis(200));
            assert_eq!(rx.status(), InputStatus::Idle);
            worker.stop().unwrap();
        }
    }
}
