//! Track codec work separately from queueing and lookahead latency.
use super::{aac, EncoderStats, Lane};
use crate::VideoEncoder;
use skmix_config::VideoBackend;
use skmix_core::{EncodedPacket, FrameRate, Pts90k};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

/// Bounded nearest-rank p99. Keep fine bins for the normal range and
/// millisecond resolution for very slow frames, including a stalled driver.
struct Histogram {
    counts: Vec<u64>,
    samples: u64,
    quantum: u32,
}

impl Histogram {
    fn new(quantum: u32) -> Self {
        Self {
            counts: vec![0; 65536 + 16384],
            samples: 0,
            quantum,
        }
    }
    fn observe(&mut self, us: u32) {
        let fine = us.div_ceil(self.quantum);
        let index = if fine <= 65535 {
            fine
        } else {
            65535 + (us - 65535 * self.quantum).div_ceil(1000).min(16384)
        };
        self.counts[index as usize] += 1;
        self.samples += 1;
    }
    fn p99_ms(&self) -> f64 {
        let rank = (self.samples * 99).div_ceil(100);
        let mut acc = 0;
        for (i, n) in (0u32..).zip(&self.counts) {
            acc += n;
            if acc >= rank {
                let us = i.min(65535) * self.quantum + i.saturating_sub(65535) * 1000;
                return f64::from(us) / 1000.0;
            }
        }
        0.0
    }
}

fn micros(duration: Duration) -> u32 {
    u32::try_from(duration.as_micros()).unwrap_or(u32::MAX)
}

pub(super) struct Meter {
    pub(super) stats: EncoderStats,
    fps: u32,
    times: Histogram,
    delays: Histogram,
    window: Vec<u32>,
    bytes: u64,
    measured: Instant,
    rate: RollingRate,
    rejected: u64,
    pending: VecDeque<(Pts90k, Instant, u64)>,
    audio: VecDeque<aac::Unit>,
    origin: Option<Pts90k>,
    last_dts: Option<Pts90k>,
    overloaded: bool,
}
impl Meter {
    pub fn new(
        backend: VideoBackend,
        video: &VideoEncoder,
        audio: &aac::Header,
        fps: FrameRate,
    ) -> Self {
        Self {
            stats: EncoderStats {
                backend: Some(backend),
                effective: Some(Arc::clone(video.published_profile())),
                target_kbps: video.bitrate_kbps(),
                active: true,
                aac: audio.name,
                degraded: video.degraded(),
                ..EncoderStats::default()
            },
            fps: fps.fps_num(),
            times: Histogram::new(1),
            delays: Histogram::new(100),
            window: Vec::with_capacity(fps.fps_num() as usize),
            pending: VecDeque::with_capacity(256),
            audio: VecDeque::with_capacity(768),
            origin: None,
            last_dts: None,
            bytes: 0,
            measured: Instant::now(),
            rate: RollingRate::default(),
            rejected: 0,
            overloaded: false,
        }
    }

    pub fn reject_rate(&mut self) {
        self.rejected += 1;
    }

    pub fn sync_rate(&mut self, video: &VideoEncoder) {
        let s = &mut self.stats;
        s.pending = video.reconfig_pending();
        s.reconfig_failures = self.rejected + video.reconfig_failures();
        // Every accepted reconfiguration publishes a new immutable profile.
        // A VBV-only edit or TS-to-shared handover may keep both rate and mode.
        let profile = video.published_profile();
        if s.effective
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, profile))
        {
            if s.target_kbps != video.bitrate_kbps() {
                s.changes += 1;
            }
            s.target_kbps = video.bitrate_kbps();
            s.reconfig_mode = video.reconfig_mode();
            s.backend = Some(video.backend());
            s.degraded = video.degraded();
            s.effective = Some(Arc::clone(profile));
            tracing::info!(target=s.target_kbps, mode=?s.reconfig_mode, "video profile updated");
        }
    }

    pub fn begin(&mut self, pts: Pts90k, at: Instant) {
        self.origin.get_or_insert(pts);
        self.stats.frames += 1;
        // Keep a finite history even if a driver silently drops inputs.
        if self.pending.len() == 256 {
            self.pending.pop_front();
        }
        self.pending.push_back((pts, at, self.stats.frames));
    }

    pub fn frame_done(&mut self, duration: Duration) {
        let us = micros(duration);
        self.window.push(us);
        self.times.observe(us);
        let count = f64::from(u32::try_from(self.stats.frames).unwrap_or(u32::MAX));
        self.stats.avg_ms += (duration.as_secs_f64() * 1000.0 - self.stats.avg_ms) / count;
        if self.window.len() == self.fps as usize {
            self.publish();
        }
    }

    fn publish(&mut self) {
        self.stats.p99_ms = self.times.p99_ms();
        self.stats.delay_p99_ms = self.delays.p99_ms();
        let n = self.window.len();
        if n == 0 {
            return;
        }
        let index = (n * 99).div_ceil(100) - 1;
        self.stats.window_p99_ms = f64::from(*self.window.select_nth_unstable(index).1) / 1000.0;
        let count = f64::from(u32::try_from(n).unwrap_or(self.fps));
        self.stats.window_avg_ms =
            self.window.iter().copied().map(f64::from).sum::<f64>() / (1000.0 * count);
        // The number of encoded frames no longer implies one second when
        // the input queue drops work or a source temporarily stalls.
        let elapsed_us = u64::try_from(self.measured.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.stats.bitrate_kbps = self.bytes.saturating_mul(8000) / elapsed_us.max(1);
        self.measured = Instant::now();
        self.bytes = 0;
        self.window.clear();
        let load = self.stats.window_avg_ms > 1000.0 / f64::from(self.fps);
        if load && !self.overloaded {
            tracing::warn!(backend=?self.stats.backend,avg_ms=self.stats.window_avg_ms,"encoder work exceeds its real-time budget");
        }
        self.overloaded = load;
    }

    fn drain_audio(&mut self, lane: &Lane, limit: Pts90k) {
        while self.audio.front().is_some_and(|p| p.packet.dts <= limit) {
            if let Some(packet) = self.audio.pop_front() {
                // Suppress AAC encoder priming and any audio that predates
                // the first video presentation point of a recording.
                if self.origin.is_some_and(|pts| packet.packet.pts >= pts) {
                    self.stats.audio_packets += 1;
                    lane.emit(&packet.packet, Some(packet.recipients));
                }
            }
        }
    }

    pub fn video(&mut self, lane: &Lane, packet: EncodedPacket) {
        if let Some((_, at, seq)) = self
            .pending
            .iter()
            .position(|(pts, _, _)| *pts == packet.pts)
            .and_then(|i| self.pending.remove(i))
        {
            let delta = self.stats.frames.saturating_sub(seq);
            let delay = at.elapsed();
            self.delays.observe(micros(delay));
            self.stats.max_delay_frames = self.stats.max_delay_frames.max(delta);
            if self.stats.video_packets == 0 {
                self.stats.first_packet_ms = delay.as_secs_f64() * 1000.0;
                self.stats.first_delay_frames = delta;
            }
        }
        self.stats.video_packets += 1;
        if self.last_dts.is_some() {
            self.drain_audio(lane, packet.dts);
        }
        self.last_dts = Some(packet.dts);
        let bytes = packet.data.len() as u64;
        self.bytes += bytes;
        self.stats.actual_kbps = self.rate.push(packet.dts.0, packet.duration_90k, bytes);
        lane.emit(&std::sync::Arc::new(packet), None);
    }

    pub fn audio(&mut self, lane: &Lane, packet: aac::Unit) {
        if self.audio.len() >= 768 {
            self.audio.pop_front();
            lane.lost_a
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.audio.push_back(packet);
        if let Some(dts) = self.last_dts {
            self.drain_audio(lane, dts);
        }
    }
    pub fn finish(&mut self, lane: &Lane) {
        self.drain_audio(lane, Pts90k(i64::MAX));
        self.publish();
    }
}

/// Measure video bytes over the last two seconds of the decode timeline.
/// Wall-clock bursts during a flush and audio packets never enter this meter.
struct RollingRate {
    packets: VecDeque<(i64, u64)>,
    bytes: u64,
    first: Option<i64>,
}

impl Default for RollingRate {
    fn default() -> Self {
        Self {
            packets: VecDeque::with_capacity(121),
            bytes: 0,
            first: None,
        }
    }
}

impl RollingRate {
    fn push(&mut self, dts: i64, duration: i64, bytes: u64) -> u32 {
        let first = *self.first.get_or_insert(dts);
        let boundary = dts.saturating_sub(180_000);
        while self.packets.front().is_some_and(|(t, _)| *t <= boundary) || self.packets.len() >= 120
        {
            if let Some((_, size)) = self.packets.pop_front() {
                self.bytes -= size;
            }
        }
        self.packets.push_back((dts, bytes));
        self.bytes += bytes;
        let ticks = dts
            .saturating_sub(first)
            .saturating_add(duration)
            .clamp(1, 180_000);
        let ticks = u64::try_from(ticks).unwrap_or(1);
        u32::try_from((self.bytes * 720 + ticks / 2) / ticks).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rolling_rate_uses_two_seconds_of_video_time() {
        let mut r = super::RollingRate::default();
        for n in 0..100 {
            assert_eq!(r.push((n - 2) * 1800, 1800, 20_000), 8000);
        }
        for n in 100..200 {
            assert_eq!(
                r.push((n - 2) * 1800, 1800, 10_000),
                8000 - 40 * u32::try_from(n - 99).unwrap()
            );
        }
        assert_eq!(r.packets.len(), 100);
    }

    use super::Histogram;

    #[test]
    fn slow_frames_are_not_reported_as_65_ms() {
        let mut h = Histogram::new(1);
        for _ in 0..98 {
            h.observe(1_200);
        }
        h.observe(120_000);
        h.observe(400_000);
        assert!((120.0..121.0).contains(&h.p99_ms()));
    }
}
