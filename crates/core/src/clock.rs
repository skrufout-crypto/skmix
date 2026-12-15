//! A single mixer thread owns the clock. All deadlines use the original epoch.

use std::time::{Duration, Instant};

use spin_sleep::{SpinSleeper, SpinStrategy};

use crate::media::{FrameRate, Pts90k};

const NS_PER_SEC: u128 = 1_000_000_000;

/// Both methods must use the same monotonic time base.
pub trait SleepStrategy: Send + Sync {
    fn now(&self) -> Instant;

    /// Return the actual wake time, never earlier than `deadline`.
    fn sleep_until(&mut self, deadline: Instant) -> Instant;
}

/// Sleep natively until the final 1.5 ms, then spin to the absolute deadline.
#[derive(Debug, Clone, Copy)]
pub struct HighPrecisionSleep(SpinSleeper);

impl Default for HighPrecisionSleep {
    fn default() -> Self {
        Self(SpinSleeper::new(1_500_000).with_spin_strategy(SpinStrategy::SpinLoopHint))
    }
}

impl SleepStrategy for HighPrecisionSleep {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep_until(&mut self, deadline: Instant) -> Instant {
        self.0.sleep_until(deadline);
        self.now()
    }
}

/// Deterministic wait strategy. No system time reads after construction.
#[derive(Debug, Clone, Copy)]
pub struct VirtualClock(Instant);

impl Default for VirtualClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl VirtualClock {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Simulate work on the mixer thread.
    ///
    /// # Panics
    /// Panics if the resulting time cannot be represented by `Instant`.
    pub fn advance(&mut self, duration: Duration) {
        self.0 += duration;
    }
}

impl SleepStrategy for VirtualClock {
    fn now(&self) -> Instant {
        self.0
    }

    fn sleep_until(&mut self, deadline: Instant) -> Instant {
        self.0 = self.0.max(deadline);
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockTick {
    pub frame_index: u64,
    pub pts: Pts90k,
    /// Deadline requested before the wait, including any mixer overrun.
    pub scheduled_instant: Instant,
    /// Grid time for the emitted frame, after skipping obsolete frames.
    pub target_instant: Instant,
    pub actual_instant: Instant,
    /// Delay relative to `scheduled_instant`, truncated to microseconds.
    pub lateness_us: u64,
    /// Frames skipped by this call only.
    pub missed_ticks: u64,
}

impl ClockTick {
    #[must_use]
    pub fn lateness_ns(&self) -> u64 {
        let delay = self.actual_instant.duration_since(self.scheduled_instant);
        u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockStats {
    pub fps: FrameRate,
    /// Total frames actually emitted.
    pub ticks: u64,
    /// Total skipped deadlines since clock creation.
    pub missed_ticks: u64,
    pub lateness_us: u64,
    pub max_lateness_us: u64,
}

impl ClockStats {
    #[must_use]
    pub fn new(fps: FrameRate) -> Self {
        Self {
            fps,
            ticks: 0,
            missed_ticks: 0,
            lateness_us: 0,
            max_lateness_us: 0,
        }
    }
}

/// Frame zero is due immediately at construction.
#[derive(Debug)]
pub struct MasterClock<S = HighPrecisionSleep> {
    epoch: Instant,
    strategy: S,
    stats: ClockStats,
}

impl MasterClock {
    #[must_use]
    pub fn new(fps: FrameRate) -> Self {
        Self::with_strategy(fps, HighPrecisionSleep::default())
    }
}

impl<S: SleepStrategy> MasterClock<S> {
    #[must_use]
    pub fn with_strategy(fps: FrameRate, strategy: S) -> Self {
        Self {
            epoch: strategy.now(),
            strategy,
            stats: ClockStats::new(fps),
        }
    }

    pub fn strategy_mut(&mut self) -> &mut S {
        &mut self.strategy
    }

    #[must_use]
    pub fn stats(&self) -> ClockStats {
        self.stats
    }

    fn deadline(&self, index: u64) -> Instant {
        let fps = u128::from(self.stats.fps.fps_num());
        let ns = u128::from(index) * NS_PER_SEC / fps;
        let seconds = u64::try_from(ns / NS_PER_SEC).expect("seconds cannot exceed frame index");
        let fraction = u32::try_from(ns % NS_PER_SEC).expect("subsecond nanoseconds fit u32");
        self.epoch + Duration::new(seconds, fraction)
    }

    // Invert the floored grid, including exact fractional-frame boundaries.
    // floor(i * 1e9 / fps) <= t iff i * 1e9 <= (t + 1) * fps - 1.
    fn due_index(&self, instant: Instant) -> u64 {
        let elapsed_ns = instant.duration_since(self.epoch).as_nanos();
        let fps = u128::from(self.stats.fps.fps_num());
        u64::try_from(((elapsed_ns + 1) * fps - 1) / NS_PER_SEC).expect("elapsed frames fit u64")
    }

    /// Wait once, emit the newest due frame and skip obsolete deadlines in O(1).
    ///
    /// # Panics
    /// Panics if the platform time range or the signed 90 kHz timeline is
    /// exhausted (more than three million years of PTS), or a custom sleep
    /// strategy violates its contract by returning before the deadline.
    pub fn tick(&mut self) -> ClockTick {
        let expected = self.stats.ticks + self.stats.missed_ticks;
        let scheduled_instant = self.deadline(expected);
        let actual_instant = self.strategy.sleep_until(scheduled_instant);
        assert!(actual_instant >= scheduled_instant, "premature clock wake");
        let frame_index = self.due_index(actual_instant);
        let missed_ticks = frame_index - expected;
        let target_instant = if missed_ticks == 0 {
            scheduled_instant
        } else {
            self.deadline(frame_index)
        };
        let delay = actual_instant.duration_since(scheduled_instant);
        let lateness_us = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        let pts = i128::from(frame_index) * i128::from(self.stats.fps.pts_increment_90khz());
        let pts = Pts90k(i64::try_from(pts).expect("90 kHz timeline exhausted"));
        self.stats.ticks += 1;
        self.stats.missed_ticks += missed_ticks;
        self.stats.lateness_us = lateness_us;
        self.stats.max_lateness_us = self.stats.max_lateness_us.max(lateness_us);
        ClockTick {
            frame_index,
            pts,
            scheduled_instant,
            target_instant,
            actual_instant,
            lateness_us,
            missed_ticks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_preserves_full_lateness_and_skips_obsolete_frames() {
        let mut clock = MasterClock::with_strategy(FrameRate::Fps50, VirtualClock::new());
        let epoch = clock.tick().target_instant;
        clock.strategy_mut().advance(Duration::from_millis(105));
        let late = clock.tick();
        assert_eq!(late.frame_index, 5);
        assert_eq!(late.pts, Pts90k(9_000));
        assert_eq!(late.scheduled_instant, epoch + Duration::from_millis(20));
        assert_eq!(late.target_instant, epoch + Duration::from_millis(100));
        assert_eq!(late.lateness_us, 85_000);
        assert_eq!(late.lateness_ns(), 85_000_000);
        assert_eq!(late.missed_ticks, 4);
        assert_eq!(clock.stats().lateness_us, 85_000);
        let next = clock.tick();
        assert_eq!(next.frame_index, 6);
        assert_eq!(next.actual_instant, epoch + Duration::from_millis(120));
        assert_eq!(next.missed_ticks, 0);
        assert_eq!(clock.stats().ticks, 3);
        assert_eq!(clock.stats().missed_ticks, 4);
        assert_eq!(clock.stats().lateness_us, 0);
        assert_eq!(clock.stats().max_lateness_us, 85_000);
    }

    #[test]
    fn exact_floor_boundary_at_60p_does_not_repeat_a_tick() {
        for (elapsed, index) in [(33_333_332, 1), (33_333_333, 2), (33_333_334, 2)] {
            let mut clock = MasterClock::with_strategy(FrameRate::Fps60, VirtualClock::new());
            clock.tick();
            clock.strategy_mut().advance(Duration::from_nanos(elapsed));
            let tick = clock.tick();
            assert_eq!(tick.frame_index, index);
            assert_eq!(tick.missed_ticks, index - 1);
            assert!(clock.tick().actual_instant > tick.actual_instant);
        }
    }

    #[test]
    fn repeated_overruns_keep_the_original_epoch_even_beyond_u64_products() {
        // Even at 25p, the product index * 1_000_000_000 no longer fits u64.
        const STALL: Duration = Duration::from_secs(800_000_000);
        for rate in FrameRate::ALL {
            let mut clock = MasterClock::with_strategy(rate, VirtualClock::new());
            let fps = u64::from(rate.fps_num());
            let epoch = clock.tick().target_instant;
            clock.strategy_mut().advance(STALL);
            let late = clock.tick();
            let index = STALL.as_secs() * fps;
            assert_eq!(late.frame_index, index);
            assert_eq!(late.target_instant, epoch + STALL);
            assert_eq!(late.missed_ticks, index - 1);
            assert_eq!(late.pts, Pts90k(72_000_000_000_000));

            clock.strategy_mut().advance(Duration::from_secs(1));
            let later = clock.tick();
            assert_eq!(later.missed_ticks, fps - 1);
            assert_eq!(later.frame_index, index + fps);
            assert_eq!(clock.stats().missed_ticks, index + fps - 2);
            let next = clock.tick();
            assert_eq!(next.missed_ticks, 0);
            assert_eq!(next.lateness_ns(), 0);
            assert_eq!(next.frame_index, index + fps + 1);
            assert_eq!(
                next.actual_instant.duration_since(later.actual_instant),
                Duration::from_nanos(rate.frame_duration_ns())
            );
        }
    }
}
