//! H.264 rate accounting is shared across context boundaries. Never include
//! our filler NALs when checking whether a native rate update took effect.
use super::storage::Payloads;
use skmix_config::{RateControl, VideoEncodeProfile};
use skmix_core::{EncodedPacket, MediaError};

#[derive(Default)]
pub(super) struct Rate {
    // Budget in 1/720 byte units (kb/s * duration in 90 kHz ticks).
    balance: i64,
    scratch: Vec<u8>,
    padded: Payloads,
    test: Option<Test>,
}

struct Test {
    first_pts: i64,
    duration: u64,
    bits: u64,
}

impl Rate {
    pub fn start_if_needed(&mut self, pts: i64) -> bool {
        if self.test.is_some() {
            return false;
        }
        self.reset(Some(pts));
        true
    }
    pub fn end_test(&mut self) {
        self.test = None;
    }
    pub fn reset(&mut self, verify_at: Option<i64>) {
        self.balance = 0;
        self.test = verify_at.map(|first_pts| Test {
            first_pts,
            duration: 0,
            bits: 0,
        });
    }
    pub fn observe(&mut self, p: &EncodedPacket) {
        if let Some(t) = &mut self.test {
            // Exclude the IDR and first half second of VBV convergence.
            if p.pts.0.saturating_sub(t.first_pts) >= 45_000 {
                t.duration += p.duration_90k.unsigned_abs();
                t.bits += p.data.len() as u64 * 8;
            }
        }
    }
    pub fn verified(&mut self, profile: &VideoEncodeProfile) -> Option<bool> {
        let test = self.test.as_ref()?;
        if test.duration < 135_000 {
            return None;
        }
        let target = u64::from(profile.bitrate_kbps);
        let kbps = test.bits * 90 / test.duration;
        self.test = None;
        let ok = kbps.abs_diff(target) * 100 <= target * 15;
        if !ok {
            tracing::warn!(
                target,
                kbps,
                "native CBR change not confirmed, preparing a fresh context"
            );
        }
        Some(ok)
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

fn has_nal(data: &[u8], kind: u8) -> bool {
    data.windows(4)
        .any(|s| s[..3] == [0, 0, 1] && s[3] & 31 == kind)
}

pub(super) fn signature(bytes: &[u8]) -> Option<[u8; 3]> {
    bytes
        .windows(7)
        .find(|s| s[..3] == [0, 0, 1] && s[3] & 31 == 7)
        .map(|s| [s[4], s[5], s[6]])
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
            if !has_nal(&p.data, 7) || !has_nal(&p.data, 8) {
                let mut joined = Vec::with_capacity(header.len() + p.data.len());
                joined.extend_from_slice(header);
                joined.extend_from_slice(&p.data);
                p.data = std::sync::Arc::new(joined);
            }
            if let Some(prev) = self.dts {
                self.offset = prev
                    .checked_add(p.duration_90k)
                    .and_then(|next| next.checked_sub(p.dts.0))
                    .ok_or(MediaError::SizeOverflow)?;
            }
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
        assert_eq!(signature(&header), Some([100, 0, 42]));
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
    fn strict_budget_does_not_hide_an_ignored_native_update() {
        let mut profile = AppConfig::default().encode.stream;
        profile.rate_control = RateControl::Cbr;
        profile.set_bitrate_kbps(6000).unwrap();
        let mut rate = Rate::default();
        rate.reset(Some(0));
        let mut bytes = 0;
        for i in 0..120 {
            let mut p = packet(i);
            rate.observe(&p);
            rate.pad(&mut p, &profile);
            assert!(has_nal(&p.data, 12));
            bytes += p.data.len();
        }
        assert_eq!(bytes, 1_500_000);
        assert_eq!(rate.verified(&profile), Some(false));
        profile.rate_control = RateControl::Vbr;
        let mut p = packet(121);
        rate.pad(&mut p, &profile);
        assert_eq!(p.data.len(), 5);
    }
}
