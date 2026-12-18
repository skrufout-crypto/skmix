//! Windows H.264 file loops. Drain the first lap conventionally to verify
//! one decoded picture per MP4 video sample. On subsequent laps, a keyframe
//! can release the last delayed B pictures without dismantling the decoder.
//! AAC and the resampler still drain fully. No frame or packet cache grows.
use super::{av, Decoder, MediaError, Phase};

const MAX_REORDER: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Sample {
    pts: i64,
    dts: i64,
    position: i64,
    size: i32,
    flags: i32,
}

impl From<&av::AVPacket> for Sample {
    fn from(p: &av::AVPacket) -> Self {
        Self {
            pts: p.pts,
            dts: p.dts,
            position: p.pos,
            size: p.size,
            flags: p.flags,
        }
    }
}

#[derive(Default)]
pub(super) struct LoopBoundary {
    pub(super) eligible: bool,
    prefix: [Option<Sample>; MAX_REORDER],
    expected: Option<u64>,
    sent: u64,
    primed: u64,
    skip: u64,
    keeping: bool,
}

impl LoopBoundary {
    pub fn new(eligible: bool) -> Self {
        Self {
            eligible,
            ..Self::default()
        }
    }

    pub fn video_packet(&mut self, packet: &av::AVPacket) -> Result<bool, MediaError> {
        if self.sent == 0 && packet.flags & av::AV_PKT_FLAG_KEY == 0 {
            self.eligible = false;
        }
        if packet.pts == av::AV_NOPTS_VALUE {
            self.eligible = false;
        }
        if self.eligible {
            if let Some(slot) = usize::try_from(self.sent)
                .ok()
                .and_then(|i| self.prefix.get_mut(i))
            {
                if self.expected.is_none() {
                    *slot = Some(Sample::from(packet));
                } else if *slot != Some(Sample::from(packet)) {
                    self.eligible = false;
                }
            }
        }
        self.sent += 1;
        if self.skip != 0 {
            // A second seek returned a different sample after lookahead.
            // Never mix the primed pictures with the changed stream.
            if !self.eligible {
                return Err(MediaError::SignalLost);
            }
            self.skip -= 1;
            return Ok(false);
        }
        Ok(true)
    }

    pub fn discard_extra(&mut self, sequence: u64) -> bool {
        if self.keeping && sequence >= self.sent {
            self.eligible = false;
            return true;
        }
        false
    }

    fn matches_prefix(&self, packet: &av::AVPacket) -> bool {
        usize::try_from(self.primed)
            .ok()
            .and_then(|index| self.prefix.get(index))
            .is_some_and(|p| *p == Some(Sample::from(packet)))
    }

    fn can_continue(&self, pictures: u64) -> bool {
        self.eligible
            && self.expected == Some(self.sent)
            && self.sent > 16
            && self
                .sent
                .checked_sub(pictures)
                .is_some_and(|left| left <= 16)
    }

    pub fn restart(&mut self, pictures: u64) -> bool {
        if self.expected.is_none() && self.sent == pictures {
            self.expected = Some(pictures);
        } else if self.expected != Some(pictures) || pictures != self.sent {
            self.eligible = false;
        }
        let keep = self.keeping && self.eligible;
        self.skip = if keep { self.primed } else { 0 };
        self.primed = 0;
        self.sent = 0;
        self.keeping = false;
        keep
    }
}

impl Decoder {
    pub(super) fn finish_video(&mut self) -> Result<(), MediaError> {
        if self.boundary.can_continue(self.sequence) {
            self.boundary.keeping = true;
            if self.sequence < self.boundary.sent {
                self.demux.rewind(self.video.index, self.video.base)?;
            }
            self.phase = Phase::PrimeVideo;
        } else {
            self.video.send(None)?;
            self.phase = Phase::DrainVideo;
        }
        Ok(())
    }

    /// The real rewind reads every audio packet from the start. Only skip
    /// video samples that were already accepted during this bounded lookahead.
    pub(super) fn prime_video(&mut self) -> Result<(), MediaError> {
        if self.sequence >= self.boundary.sent {
            self.phase = Phase::DrainAudio;
            return Ok(());
        }
        if self.boundary.primed < 16 {
            for _ in 0..128 {
                if !self.demux.read(&mut self.packet)? {
                    break;
                }
                if self.packet.data().stream_index == self.video.index {
                    if !self.boundary.matches_prefix(self.packet.data()) {
                        break;
                    }
                    self.video.send(Some(&self.packet))?;
                    self.boundary.primed += 1;
                    self.phase = Phase::TailVideo;
                    return Ok(());
                }
            }
        }
        // Unexpected interleaving or changed content. Drain and flush in
        // the usual way before reading the next lap from the original seek.
        self.boundary.eligible = false;
        self.video.send(None)?;
        self.phase = Phase::DrainVideo;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeat_keeps_exact_b_frames_pts_and_audio() {
        use super::super::Decoded;
        use skmix_core::FramePool;
        use std::{process::Command, sync::Arc, time::Duration};

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("loop.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "1.2",
                "-c:v",
                "libx264",
                "-bf",
                "3",
                "-g",
                "36",
                "-c:a",
                "aac",
            ])
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success());
        let video = FramePool::new("video", 2, 1024 * 1024);
        let audio = FramePool::new("audio", 2, 65536);
        for hardware in [false, cfg!(windows)] {
            let mut decoder = Decoder::open(
                file.to_str().unwrap(),
                true,
                hardware,
                Duration::from_secs(5),
                Arc::default(),
            )
            .unwrap();
            // Exercise the same delayed drain on CI's software decoder.
            decoder.boundary.eligible = true;
            let mut reference = Vec::new();
            for lap in 0..5 {
                let mut pictures = Vec::new();
                let mut samples = 0;
                while let Some(frame) = decoder.next(&video, &audio).unwrap() {
                    match frame {
                        Decoded::Video(v) => {
                            let hash = v.buffer.as_slice()[..v.strides[0] * 360]
                                .chunks_exact(v.strides[0])
                                .flat_map(|line| line[..640].iter().step_by(23))
                                .fold(0_u64, |sum, &x| {
                                    sum.wrapping_mul(31).wrapping_add(u64::from(x))
                                });
                            pictures.push((v.pts.0, hash));
                        }
                        Decoded::Audio(a) => samples += a.num_samples_per_channel,
                    }
                }
                assert_eq!(pictures.len(), 36);
                assert!(samples >= 57_000);
                if lap == 0 {
                    reference.clone_from(&pictures);
                } else {
                    assert_eq!(pictures, reference, "lap {lap}");
                }
                if lap > 0 && (!hardware || decoder.hardware()) {
                    assert!(decoder.boundary.keeping);
                }
                decoder.rewind().unwrap();
            }
            assert_eq!(video.stats().in_use + audio.stats().in_use, 0);
            if !cfg!(windows) {
                break;
            }
        }
    }

    #[test]
    fn only_a_verified_repeating_sample_count_can_keep_the_decoder() {
        let mut b = LoopBoundary {
            sent: 120,
            ..LoopBoundary::new(true)
        };
        assert!(!b.can_continue(118));
        assert!(!b.restart(120));
        b.sent = 120;
        assert!(b.can_continue(118));
        assert!(!b.can_continue(90));
        b.keeping = true;
        b.primed = 2;
        assert!(b.restart(120));
        assert_eq!(b.skip, 2);
        b.sent = 110;
        assert!(!b.can_continue(108));
        assert!(!b.restart(110));
        assert_eq!(b.skip, 0);
    }
}
