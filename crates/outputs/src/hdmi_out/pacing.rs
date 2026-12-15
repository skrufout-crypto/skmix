//! wgpu 24 holds a shared device fence across DXGI swapchain acquisition.
//! Avoid reacquiring a full FIFO immediately after a delayed Present. Only
//! fresh mixer notifications drive this gate. No retries, sleeps or repeats.
use std::time::{Duration, Instant};

pub(super) struct Pacer {
    completed: Option<Instant>,
    guard: Duration,
}

impl Pacer {
    pub fn new(refresh_millihertz: Option<u32>) -> Self {
        // On Windows 59.95 Hz can be reported as 59000. Use this estimate
        // only for an admission guard, never as the presentation clock.
        // Leave about 4.7 ms of slack at 60p. A normal tick passes intact.
        let rate = refresh_millihertz
            .filter(|&hz| hz > 0)
            .unwrap_or(60_000)
            .clamp(24_000, 60_000);
        Self {
            completed: None,
            guard: Duration::from_nanos(720_000_000_000 / u64::from(rate)),
        }
    }

    pub fn ready(&self, now: Instant) -> bool {
        self.completed
            .is_none_or(|last| now.saturating_duration_since(last) >= self.guard)
    }

    pub fn completed(&mut self, now: Instant) {
        self.completed = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_notifications_never_retry_or_advance_the_deadline() {
        let start = Instant::now();
        let mut pacer = Pacer::new(None);
        assert!(pacer.ready(start));
        pacer.completed(start);
        for ms in [0, 1, 7, 11] {
            assert!(!pacer.ready(start + Duration::from_millis(ms)));
        }
        assert!(pacer.ready(start + Duration::from_millis(12)));
        pacer.completed(start + Duration::from_millis(34));
        assert!(!pacer.ready(start + Duration::from_millis(35)));
        assert!(pacer.ready(start + Duration::from_millis(50)));
    }

    #[test]
    fn native_program_rates_do_not_skip_on_a_sixty_hz_display() {
        for fps in [25_u64, 30, 50, 60] {
            let start = Instant::now();
            let mut pacer = Pacer::new(Some(60_000));
            for i in 0..fps * 10 {
                let now = start + Duration::from_nanos(i * 1_000_000_000 / fps);
                assert!(pacer.ready(now));
                pacer.completed(now + Duration::from_micros(450));
            }
        }
    }

    #[test]
    fn fractional_display_drift_is_shed_before_the_fifo_can_stall_a_mixer_tick() {
        // 15 minutes of 60p vs a simulated 59.95 Hz FIFO with two slots.
        let start = Instant::now();
        let mut pacer = Pacer::new(Some(59_000));
        let mut draws = 0_u64;
        let mut longest_wait = Duration::ZERO;
        for n in 0..54_000_u64 {
            let now = start + Duration::from_nanos(n * 1_000_000_000 / 60);
            if pacer.ready(now) {
                let next_slot = start
                    + Duration::from_nanos(draws.saturating_sub(1) * 1_000_000_000_000 / 59_950);
                let wait = next_slot.saturating_duration_since(now);
                longest_wait = longest_wait.max(wait);
                pacer.completed(now + wait + Duration::from_micros(250));
                draws += 1;
            }
        }
        assert!((43..=46).contains(&(54_000 - draws)));
        assert!(longest_wait < Duration::from_millis(5));
    }
}
