//! Rate accounting, MPEG-TS padding and continuity across H.264 encoders.
use super::storage::Payloads;
use skmix_config::{RateControl, VideoEncodeProfile};
use skmix_core::{EncodedPacket, MediaError};

#[derive(Default)]
pub(super) struct Rate {
    // Budget in 1/720 byte units (kb/s * duration in 90 kHz ticks).
    balance: i64,
    scratch: Vec<u8>,
    padded: Payloads,
}

/// Monitor a native NVENC CBR change independently of the control queue.
/// The driver can report successful reconfiguration but keep its old VBV.
#[derive(Default)]
pub(super) struct Watchdog {
    target: u32,
    start: i64,
    duration: u64,
    bytes: u64,
    missed: bool,
    stalled: bool,
}

impl Watchdog {
    pub fn arm(&mut self, pts: i64, target: u32) {
        *self = Self {
            target,
            start: pts.saturating_add(2 * 90_000),
            ..Self::default()
        };
    }

    pub fn observe(&mut self, dts: i64, duration: i64, bytes: usize) {
        if self.target == 0 || dts < self.start {
            return;
        }
        // Every supported frame rate divides ten seconds exactly.
        self.duration += duration.unsigned_abs();
        self.bytes += bytes as u64;
        if self.duration < 10 * 90_000 {
            return;
        }
        let actual = self.bytes * 720;
        let expected = u64::from(self.target) * self.duration;
        let missed = actual.abs_diff(expected) * 4 > expected;
        if missed {
            tracing::warn!(
                target = self.target,
                kbps = actual / self.duration,
                repeated = self.missed,
                "NVENC bitrate outside 25% tolerance"
            );
        }
        if missed && self.missed {
            self.stalled = true;
            self.target = 0;
        }
        self.missed = missed;
        self.bytes = 0;
        self.duration = 0;
    }

    pub fn take_stalled(&mut self) -> bool {
        std::mem::take(&mut self.stalled)
    }
}

impl Rate {
    pub fn reset(&mut self) {
        self.balance = 0;
    }

    pub fn pad(&mut self, p: &mut EncodedPacket, profile: &VideoEncodeProfile) {
        if profile.rate_control != RateControl::Cbr {
            return;
        }
        let budget = i64::from(profile.bitrate_kbps) * p.duration_90k;
        self.balance += budget - i64::try_from(p.data.len()).unwrap_or(i64::MAX / 720) * 720;
        // A large IDR spends future budget. Never make a late packet larger
        // to compensate for data missing before a rate switch.
        if self.balance < 6 * 720 {
            return;
        }
        let size = usize::try_from(self.balance / 720).unwrap_or_default();
        self.scratch.clear();
        self.scratch.extend_from_slice(&p.data);
        // Annex B start code, nal_unit_type=12, ff bytes, rbsp_trailing_bits.
        self.scratch.extend_from_slice(&[0, 0, 0, 1, 12]);
        self.scratch.resize(p.data.len() + size - 1, 0xff);
        self.scratch.push(0x80);
        self.balance %= 720;
        p.data = self.padded.copy(&self.scratch);
    }
}

#[derive(Default)]
pub(super) struct Timeline {
    sequence: u64,
    dts: Option<i64>,
    offset: i64,
    splice: Option<i64>,
}

#[cfg(test)]
fn has_nal(data: &[u8], kind: u8) -> bool {
    data.windows(4)
        .any(|s| s[..3] == [0, 0, 1] && s[3] & 31 == kind)
}

impl Timeline {
    pub fn splice(&mut self, first_pts: i64) {
        self.splice = Some(first_pts);
    }
    pub fn emit(&mut self, p: &mut EncodedPacket, header: &[u8]) -> Result<(), MediaError> {
        if let Some(first) = self.splice.take() {
            if !p.is_keyframe || p.pts.0 != first {
                return Err(MediaError::UnsupportedFormat);
            }
            if let Some(prev) = self.dts {
                self.offset = prev
                    .checked_add(p.duration_90k)
                    .and_then(|next| next.checked_sub(p.dts.0))
                    .ok_or(MediaError::SizeOverflow)?;
            }
        }
        // Each muxer independently compares the pair against its last
        // sequence header, including after a reconnect or a dropped IDR.
        if p.is_keyframe && crate::avc_parameter_sets(&p.data).is_none() {
            let mut joined = Vec::with_capacity(header.len() + p.data.len());
            joined.extend_from_slice(header);
            joined.extend_from_slice(&p.data);
            p.data = std::sync::Arc::new(joined);
        }
        let dts = p
            .dts
            .0
            .checked_add(self.offset)
            .ok_or(MediaError::SizeOverflow)?;
        if self.dts.is_some_and(|last| last >= dts) || dts > p.pts.0 {
            return Err(MediaError::UnsupportedFormat);
        }
        self.dts = Some(dts);
        p.dts.0 = dts;
        p.sequence = self.sequence;
        self.sequence += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_config::AppConfig;
    use skmix_core::{AudioBusId, Pts90k, StreamKind};

    fn packet(frame: i64) -> EncodedPacket {
        EncodedPacket {
            kind: StreamKind::VideoH264,
            audio_bus: AudioBusId::Master,
            pts: Pts90k(frame * 1500),
            dts: Pts90k(frame * 1500),
            duration_90k: 1500,
            sequence: 0,
            data: std::sync::Arc::new(vec![0, 0, 1, 0x65, 0xaa]),
            is_keyframe: true,
        }
    }

    #[test]
    fn replacement_injects_parameter_sets_and_preserves_decode_order() {
        let mut clock = Timeline::default();
        let header = [0, 0, 0, 1, 0x67, 100, 0, 42, 0, 0, 1, 0x68, 1];
        assert_eq!(crate::avc_parameter_sets(&header).unwrap().0[3], 42);
        clock.emit(&mut packet(29), &header).unwrap();
        clock.splice(45_000);
        let mut p = packet(30);
        p.dts.0 -= 1500;
        clock.emit(&mut p, &header).unwrap();
        assert_eq!(p.sequence, 1);
        assert!(p.data.starts_with(&header));
        assert_eq!(p.dts.0, p.pts.0);
        let mut bad = packet(31);
        bad.is_keyframe = false;
        clock.splice(46_500);
        assert!(clock.emit(&mut bad, &header).is_err());
    }

    #[test]
    fn half_rate_splice_preserves_reordered_pts_through_the_last_delayed_b_pictures() {
        // The 25p handover at PTS 5_752_800 has three frames of decode
        // delay. A reference picture may precede the last two B pictures.
        // Only a fully drained GOP must be contiguous in presentation order.
        let header = [0, 0, 0, 1, 0x67, 100, 0, 42, 0, 0, 1, 0x68, 1];
        let presentation = [1, 0, 3, 2, 5, 4, 6, 8, 7, 10, 9, 12, 11, 15, 13, 14];
        for duration in [3600, 3000] {
            for new_delay in [3, 2] {
                let mut timeline = Timeline::default();
                let mut pts = Vec::new();
                let base = 1592 * duration;
                for (i, index) in presentation.into_iter().enumerate() {
                    if i == 6 {
                        timeline.splice(base + 6 * duration);
                    }
                    let mut p = packet(0);
                    let n = i64::try_from(i).unwrap();
                    let delay = if i < 6 { 3 } else { new_delay };
                    p.duration_90k = duration;
                    p.pts = Pts90k(base + index * duration);
                    p.dts = Pts90k(base + (n - delay) * duration);
                    p.is_keyframe = i == 6;
                    if !p.is_keyframe {
                        p.data = std::sync::Arc::new(vec![0, 0, 1, 0x41, 0xaa]);
                    }
                    timeline.emit(&mut p, &header).unwrap();
                    assert_eq!(p.sequence, i as u64);
                    assert_eq!(p.dts.0, base + (n - 3) * duration);
                    assert_eq!(p.pts.0, base + index * duration);
                    assert_eq!(p.data.starts_with(&header), i == 6);
                    pts.push(p.pts.0);
                }
                pts.sort_unstable();
                assert!(pts.windows(2).all(|pair| pair[1] - pair[0] == duration));
            }
        }
    }

    #[test]
    fn strict_transport_stream_budget() {
        let mut profile = AppConfig::default().encode.stream;
        profile.rate_control = RateControl::Cbr;
        profile.set_bitrate_kbps(6000).unwrap();
        let mut rate = Rate::default();
        rate.reset();
        let mut bytes = 0;
        for i in 0..120 {
            let mut p = packet(i);
            rate.pad(&mut p, &profile);
            assert!(has_nal(&p.data, 12));
            bytes += p.data.len();
        }
        assert_eq!(bytes, 1_500_000);
        profile.rate_control = RateControl::Vbr;
        let mut p = packet(121);
        rate.pad(&mut p, &profile);
        assert_eq!(p.data.len(), 5);
    }

    #[test]
    fn nvenc_watchdog_needs_two_complete_consecutive_bad_windows_and_fires_once() {
        for size in [14_999, 25_001] {
            let mut dog = Watchdog::default();
            dog.arm(0, 8000);
            // 50p target = 20,000 B/frame. Exclude two seconds of warmup,
            // ignore exact +/-25%, and break the streak on a good window.
            for i in -10..100 {
                dog.observe(i * 1800, 1800, size);
            }
            let mut n = 100;
            for bytes in [size, 15_000, size, 25_000, size, 20_000, size, size] {
                for _ in 0..500 {
                    dog.observe(n * 1800, 1800, bytes);
                    n += 1;
                    assert_eq!(dog.take_stalled(), n == 4100);
                }
            }
            for _ in 0..1000 {
                dog.observe(n * 1800, 1800, size);
                n += 1;
            }
            assert!(!dog.take_stalled());
            dog.arm(n * 1800, 4000);
            for _ in 0..1000 {
                dog.observe(n * 1800, 1800, 20_000);
                n += 1;
            }
            dog.arm(n * 1800, 7000);
            for _ in 0..600 {
                dog.observe(n * 1800, 1800, 20_000);
                n += 1;
            }
            assert!(!dog.take_stalled());
        }
    }
}
