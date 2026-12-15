//! Pure reconnect policy. The caller schedules the returned delay and owns I/O.

use std::time::Duration;

/// One state per input or output. Use distinct seeds to stagger simultaneous failures.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    attempt: u32,
    random: u64,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(0)
    }
}

impl ReconnectBackoff {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            attempt: 0,
            random: seed,
        }
    }

    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Base intervals 500 ms, 1 s, 2 s, 4 s, 8 s, then 10 s.
    #[must_use]
    pub fn base_delay(&self) -> Duration {
        Duration::from_millis((500_u64 << self.attempt.min(5)).min(10_000))
    }

    /// Advance on a transient connection failure. Uniform integer jitter
    /// within ±10%, bounded above by 10 seconds even after jitter.
    #[must_use]
    pub fn next_delay(&mut self) -> Duration {
        let base = u64::try_from(self.base_delay().as_millis()).unwrap_or(10_000);
        self.attempt = self.attempt.saturating_add(1);
        // LCG, using high bits only. Deterministic and independent of the OS clock.
        self.random = self
            .random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let low = base - base / 10;
        let high = (base + base / 10).min(10_000);
        Duration::from_millis(low + ((self.random >> 32) % (high - low + 1)))
    }

    /// Forget the failure streak after recovery without replaying identical jitter.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_reproducible_and_resettable() {
        let mut a = ReconnectBackoff::new(9);
        let mut b = a.clone();
        let mut other = ReconnectBackoff::new(10);
        let mut diverged = false;
        for base in [500, 1000, 2000, 4000, 8000, 10_000, 10_000] {
            assert_eq!(a.base_delay(), Duration::from_millis(base));
            let delay = a.next_delay();
            assert_eq!(delay, b.next_delay());
            diverged |= delay != other.next_delay();
            assert!(delay >= Duration::from_millis(base * 9 / 10));
            assert!(delay <= Duration::from_millis((base * 11 / 10).min(10_000)));
        }
        assert!(diverged);
        assert_eq!(a.attempt(), 7);
        a.attempt = u32::MAX;
        assert!(a.next_delay() <= Duration::from_secs(10));
        assert_eq!(a.attempt(), u32::MAX);
        a.reset();
        assert_eq!(a.attempt(), 0);
        assert_eq!(a.base_delay(), Duration::from_millis(500));
    }
}
