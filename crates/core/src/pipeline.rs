//! A single unread frame per input, and independent bounded FIFOs for outputs.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;

/// The first missing half-second is tolerated. An idle input has no signal history.
pub const SIGNAL_LOSS_TIMEOUT: Duration = Duration::from_millis(500);

/// An atomic snapshot of the slot, including replacements of unread frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotStats {
    pub pushed: u64,
    pub consumed: u64,
    pub overwritten_drops: u64,
    pub last_push_instant: Option<Instant>,
}

impl SlotStats {
    /// False until the first publication. Reading a frame never refreshes its age.
    #[must_use]
    pub fn is_signal_lost(&self, now: Instant) -> bool {
        self.last_push_instant
            .is_some_and(|last| now.saturating_duration_since(last) > SIGNAL_LOSS_TIMEOUT)
    }
}

#[derive(Debug)]
struct SlotState<T> {
    latest: Option<T>,
    stats: SlotStats,
}

/// A producer replaces any unread frame. All handles share one destructive reader
/// position, so multiple readers compete for frames.
#[derive(Debug)]
pub struct LatestFrameSlot<T> {
    state: Arc<Mutex<SlotState<T>>>,
}

impl<T> Clone for LatestFrameSlot<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T> Default for LatestFrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestFrameSlot<T> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SlotState {
                latest: None,
                stats: SlotStats::default(),
            })),
        }
    }

    /// Publish the new frame. Destructors, including pool returns, run outside the lock.
    pub fn push(&self, frame: T) {
        Self::publish(self.state.lock(), frame);
    }

    /// For device callbacks that must never wait for the consumer.
    pub(crate) fn try_push(&self, frame: T) -> bool {
        // A consumer may be finishing its pointer swap. Never park the
        // producer or wait for an unbounded interval in a device callback.
        for _ in 0..16 {
            if let Some(slot) = self.state.try_lock() {
                Self::publish(slot, frame);
                return true;
            }
            std::hint::spin_loop();
        }
        false
    }

    fn publish(mut slot: parking_lot::MutexGuard<'_, SlotState<T>>, frame: T) {
        let displaced = slot.latest.replace(frame);
        slot.stats.last_push_instant = Some(Instant::now());
        slot.stats.pushed += 1;
        if displaced.is_some() {
            slot.stats.overwritten_drops += 1;
        }
        drop(slot);
        drop(displaced);
    }

    /// Consume the most recent unread frame, if any.
    #[must_use]
    pub fn take(&self) -> Option<T> {
        self.take_with_stats().0
    }

    /// Read the frame and signal history in the same critical section.
    #[must_use]
    pub fn take_with_stats(&self) -> (Option<T>, SlotStats) {
        let mut slot = self.state.lock();
        let frame = slot.latest.take();
        if frame.is_some() {
            slot.stats.consumed += 1;
        }
        (frame, slot.stats)
    }

    #[must_use]
    pub fn stats(&self) -> SlotStats {
        self.state.lock().stats
    }

    #[must_use]
    pub fn last_push_instant(&self) -> Option<Instant> {
        self.stats().last_push_instant
    }

    #[must_use]
    pub fn is_signal_lost(&self, now: Instant) -> bool {
        self.stats().is_signal_lost(now)
    }
}

#[derive(Debug)]
struct QueueState<T> {
    sender: Sender<T>,
    receiver: Receiver<T>,
    dropped: AtomicU64,
    capacity: usize,
}

/// Each slow output needs its own queue. Clones access the same FIFO and counters.
#[derive(Debug)]
pub struct BoundedPacketQueue<T> {
    state: Arc<QueueState<T>>,
}

impl<T> Clone for BoundedPacketQueue<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T> BoundedPacketQueue<T> {
    /// Create a queue with a fixed number of packet slots.
    ///
    /// # Panics
    /// Panics for zero capacity because this API has no blocking rendezvous reader.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "packet queue requires positive capacity");
        let (sender, receiver) = bounded(capacity);
        Self {
            state: Arc::new(QueueState {
                sender,
                receiver,
                dropped: AtomicU64::new(0),
                capacity,
            }),
        }
    }

    /// Enqueue without waiting for space.
    ///
    /// # Errors
    /// Returns the rejected packet on overflow, preserving the queued packets in order.
    pub fn try_push(&self, packet: T) -> Result<(), T> {
        self.state.sender.try_send(packet).map_err(|error| {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            error.into_inner()
        })
    }

    #[must_use]
    pub fn try_pop(&self) -> Option<T> {
        self.state.receiver.try_recv().ok()
    }

    /// Counts rejected sends, even if a caller later retries a packet.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.state.dropped.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.state.receiver.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.state.receiver.is_empty()
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.state.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwrite_releases_the_old_frame_before_return() {
        let writer = LatestFrameSlot::new();
        let reader = writer.clone();
        let old = Arc::new(1);
        writer.push(Arc::clone(&old));
        assert_eq!(Arc::strong_count(&old), 2);
        writer.push(Arc::new(2));
        assert_eq!(Arc::strong_count(&old), 1);
        assert_eq!(reader.take().as_deref(), Some(&2));
        assert_eq!(reader.take(), None);
        let stats = writer.stats();
        assert_eq!(stats.pushed, 2);
        assert_eq!(stats.overwritten_drops, 1);
        assert_eq!(stats.consumed, 1);
    }

    #[test]
    fn signal_age_is_based_on_publication_even_after_consumption() {
        let slot = LatestFrameSlot::default();
        assert!(!slot.is_signal_lost(Instant::now()));
        slot.push(1);
        let last = slot.last_push_instant().unwrap();
        let (_, stats) = slot.take_with_stats();
        assert_eq!(stats.last_push_instant, Some(last));
        let boundary = last + SIGNAL_LOSS_TIMEOUT;
        assert!(!slot.is_signal_lost(boundary));
        assert!(slot.is_signal_lost(boundary + Duration::from_nanos(1)));
        slot.push(2);
        assert!(!slot.is_signal_lost(Instant::now()));
    }

    #[test]
    fn concurrent_reads_account_for_every_frame_without_reordering() {
        const COUNT: u64 = 10_000;
        let reader = LatestFrameSlot::new();
        let writer = reader.clone();
        let producer = std::thread::spawn(move || {
            for sequence in 1..=COUNT {
                writer.push(sequence);
            }
        });
        let mut last = 0;
        let mut read = || {
            let (frame, stats) = reader.take_with_stats();
            if let Some(sequence) = frame {
                assert!(sequence > last);
                assert_eq!(sequence, stats.pushed);
                last = sequence;
            }
            assert_eq!(stats.consumed + stats.overwritten_drops, stats.pushed);
        };
        while !producer.is_finished() {
            read();
            std::thread::yield_now();
        }
        producer.join().unwrap();
        read();
        assert_eq!(last, COUNT);
        assert_eq!(reader.stats().pushed, COUNT);
    }

    #[test]
    fn stalled_rtmp_cannot_back_up_recorder_srt_or_second_rtmp() {
        let stalled = BoundedPacketQueue::new(2);
        let active = [1, 4, 8].map(BoundedPacketQueue::new);
        for sequence in 0..64 {
            let packet = Arc::new(sequence);
            assert_eq!(stalled.try_push(Arc::clone(&packet)).is_ok(), sequence < 2);
            for output in &active {
                output.try_push(Arc::clone(&packet)).unwrap();
                if output.len() == output.capacity() {
                    for expected in sequence + 1 - output.capacity()..=sequence {
                        assert_eq!(output.try_pop().as_deref(), Some(&expected));
                    }
                }
            }
        }
        for output in active {
            assert_eq!(output.len(), 0);
            assert_eq!(output.dropped_count(), 0);
        }
        assert_eq!(stalled.dropped_count(), 62);
        assert_eq!(stalled.try_pop().as_deref(), Some(&0));
        assert_eq!(stalled.try_pop().as_deref(), Some(&1));
    }

    #[test]
    fn full_output_rejects_new_packet_without_disturbing_other_outputs() {
        #[derive(Debug, PartialEq)]
        struct Packet(u8);

        let slow = BoundedPacketQueue::new(2);
        let reader = slow.clone();
        let fast = BoundedPacketQueue::new(1);
        slow.try_push(Packet(1)).unwrap();
        slow.try_push(Packet(2)).unwrap();
        assert_eq!(slow.try_push(Packet(3)), Err(Packet(3)));
        fast.try_push(Packet(3)).unwrap();
        assert_eq!(fast.try_pop(), Some(Packet(3)));
        assert_eq!(fast.dropped_count(), 0);
        assert_eq!(reader.len(), reader.capacity());
        assert_eq!(reader.dropped_count(), 1);
        assert_eq!(reader.try_pop(), Some(Packet(1)));
        assert_eq!(reader.try_pop(), Some(Packet(2)));
        assert!(slow.is_empty());
        assert_eq!(reader.try_pop(), None);
    }
}
