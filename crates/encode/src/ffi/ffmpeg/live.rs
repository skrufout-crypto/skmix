use super::{
    rate::{Rate, Timeline},
    video::RawVideo,
};
use crate::options::{Candidate, Usage};
use skmix_config::{RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    BitrateReconfigMode, EffectiveEncodeProfile, EncodedPacket, FrameRate, MediaError, VideoFrame,
};
use std::{sync::Arc, time::Instant};

enum Change {
    Native(Candidate),
    Replace(Candidate),
}

/// H.264 encoder with continuous stream identity across live rate changes.
pub struct VideoEncoder {
    active: Option<RawVideo>,
    synced: Candidate,
    effective: Arc<EffectiveEncodeProfile>,
    header: Vec<u8>,
    fps: FrameRate,
    next: Option<Change>,
    splice: bool,
    gop_position: u32,
    mode: Option<BitrateReconfigMode>,
    failures: u64,
    batch: Vec<EncodedPacket>,
    rate: Rate,
    timeline: Timeline,
    previous: Option<i64>,
    flushed: bool,
}

impl VideoEncoder {
    /// Resolve Auto and negotiate device-specific flags on the codec thread.
    /// # Errors
    /// Reports invalid settings, unavailable hardware or initialization errors.
    pub fn new(p: &VideoEncodeProfile, fps: FrameRate) -> Result<Self, MediaError> {
        Self::with_usage(p, fps, Usage::Shared)
    }

    pub(crate) fn with_usage(
        p: &VideoEncodeProfile,
        fps: FrameRate,
        usage: Usage,
    ) -> Result<Self, MediaError> {
        let raw = RawVideo::new(p, fps, usage)?;
        let effective = Arc::new(raw.candidate.effective());
        tracing::info!(?effective, "H.264 profile opened");
        Ok(Self {
            synced: raw.candidate.clone(),
            effective,
            header: raw.extradata().to_vec(),
            active: Some(raw),
            fps,
            next: None,
            splice: false,
            gop_position: 0,
            mode: None,
            failures: 0,
            batch: Vec::with_capacity(2),
            rate: Rate::default(),
            timeline: Timeline::default(),
            previous: None,
            flushed: false,
        })
    }

    /// Called by the owner after graphics startup, before the media clock.
    /// This is a no-op on a running, replaced or already drained encoder.
    pub(crate) fn preroll(&mut self) -> Result<(), MediaError> {
        if self.previous.is_none() && !self.flushed && !self.reconfig_pending() {
            if let Some(raw) = &mut self.active {
                raw.preroll()?;
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn extradata(&self) -> &[u8] {
        &self.header
    }
    #[must_use]
    pub fn degraded(&self) -> bool {
        !self.effective.downgraded.is_empty()
    }
    #[must_use]
    pub fn effective(&self) -> &EffectiveEncodeProfile {
        &self.effective
    }
    pub(crate) fn published_profile(&self) -> &Arc<EffectiveEncodeProfile> {
        &self.effective
    }
    #[must_use]
    pub fn backend(&self) -> VideoBackend {
        self.synced.profile.backend
    }
    #[must_use]
    pub fn bitrate_kbps(&self) -> u32 {
        self.synced.profile.bitrate_kbps
    }
    #[must_use]
    pub fn reconfig_mode(&self) -> Option<BitrateReconfigMode> {
        self.mode
    }
    #[must_use]
    pub fn reconfig_pending(&self) -> bool {
        self.next.is_some()
    }
    #[must_use]
    pub fn reconfig_failures(&self) -> u64 {
        self.failures
    }

    pub(crate) fn replacing(&self, key: bool) -> bool {
        matches!(self.next, Some(Change::Replace(_)))
            && (self.gop_position == 0 || key || self.splice)
    }

    pub(crate) fn dedicated_ts(&self) -> bool {
        self.synced.usage == Usage::TransportStream
    }

    /// Stage a bitrate request. Updates that reset the GOP wait for the next
    /// keyframe boundary. Native x264 updates run on the next submission.
    /// # Errors
    /// Rejects an invalid rate, a busy or closed lane and constant quality modes.
    pub fn request_bitrate(&mut self, kbps: u32) -> Result<(), MediaError> {
        if self.reconfig_pending() {
            return Err(MediaError::QueueFull);
        }
        self.request_rate(crate::BitrateRequest {
            kbps,
            buffer: crate::BufferRequest::Keep,
        })
    }

    pub(crate) fn request_rate(&mut self, edit: crate::BitrateRequest) -> Result<(), MediaError> {
        let kbps = edit.kbps;
        if self.flushed {
            return Err(MediaError::Disconnected);
        }
        let mut next = self.synced.clone();
        let p = &mut next.profile;
        if !matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr) {
            return Err(MediaError::UnsupportedFormat);
        }
        if p.rate_control == RateControl::Cbr {
            match edit.buffer {
                crate::BufferRequest::Keep => {}
                crate::BufferRequest::Auto => p.manual_vbv = false,
                crate::BufferRequest::Manual(buffer) => {
                    p.manual_vbv = true;
                    p.vbv_buffer_kbps = Some(buffer);
                }
            }
        }
        p.set_bitrate_kbps(kbps)?;
        next.limit_vbv();
        // The panel may send several steps within a single GOP. Keep the
        // newest one, including when a watchdog recovery is already due.
        if matches!(self.next, Some(Change::Replace(_))) {
            self.next = Some(Change::Replace(next));
            return Ok(());
        }
        if next.profile == self.synced.profile {
            self.next = None;
            return Ok(());
        }
        // HRD can signal the old VBV in SPS. A strict TS sequence therefore
        // changes at an IDR. Without HRD FFmpeg reads all three VBV fields
        // before encoding the next frame, without resetting the GOP.
        self.next = Some(match next.profile.backend {
            VideoBackend::Nvenc | VideoBackend::X264
                if next.usage != Usage::TransportStream
                    || next.profile.rate_control == RateControl::Vbr =>
            {
                Change::Native(next)
            }
            _ => Change::Replace(next),
        });
        Ok(())
    }

    fn emit(&mut self, emit: &mut impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        for mut packet in self.batch.drain(..) {
            self.timeline.emit(&mut packet, &self.header)?;
            if self.synced.usage == Usage::TransportStream {
                self.rate.pad(&mut packet, &self.synced.profile);
            }
            emit(packet);
        }
        Ok(())
    }

    fn drain(&mut self, emit: &mut impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        self.active
            .as_mut()
            .ok_or(MediaError::Disconnected)?
            .flush(|p| self.batch.push(p))?;
        self.emit(emit)
    }

    fn publish(&mut self, mode: BitrateReconfigMode, started: Instant) {
        self.mode = Some(mode);
        self.effective = Arc::new(self.synced.effective());
        tracing::info!(?mode, elapsed_us = started.elapsed().as_micros(),profile=?self.effective,"H.264 rate change applied");
    }

    // Drain all delayed B pictures to EOF before even opening a new
    // context. A driver may have only one free hardware session.
    fn replace(
        &mut self,
        mut next: Candidate,
        emit: &mut impl FnMut(EncodedPacket),
    ) -> Result<bool, MediaError> {
        let started = Instant::now();
        next.bound_peak(self.fps);
        self.drain(emit)?;
        self.active = None;
        let (raw, accepted) = match RawVideo::open(next, self.fps) {
            Ok(raw) => (raw, true),
            Err(error) => {
                self.failures += 1;
                tracing::warn!(%error, "replacement rejected, reopening previous encoder");
                (RawVideo::open(self.synced.clone(), self.fps)?, false)
            }
        };
        let old = crate::avc_parameter_sets(&self.header);
        let new = crate::avc_parameter_sets(raw.extradata());
        tracing::info!(
            sps_changed = old.map(|pair| pair.0) != new.map(|pair| pair.0),
            extradata_changed = old != new,
            "H.264 replacement parameter sets"
        );
        self.header = raw.extradata().to_vec();
        self.synced = raw.candidate.clone();
        self.active = Some(raw);
        self.rate.reset();
        self.splice = true;
        self.publish(BitrateReconfigMode::HotSwap, started);
        Ok(accepted)
    }

    /// The first SRT subscriber can own a strict TS encoder. Promote it once
    /// on a late RTMP/recorder join, before exposing a shared sequence header.
    pub(crate) fn share(
        &mut self,
        mut emit: impl FnMut(EncodedPacket),
    ) -> Result<bool, MediaError> {
        if !self.dedicated_ts() {
            return Ok(true);
        }
        let mut next = match self.next.take() {
            Some(Change::Native(c) | Change::Replace(c)) => c,
            None => self.synced.clone(),
        };
        next.set_usage(Usage::Shared, self.fps);
        self.replace(next, &mut emit)
    }

    fn submit(
        &mut self,
        src: &VideoFrame,
        key: bool,
        edit: Option<Candidate>,
    ) -> Result<(), MediaError> {
        let raw = self.active.as_mut().ok_or(MediaError::Disconnected)?;
        let Some(next) = edit else {
            return raw.encode(src, key, |p| self.batch.push(p));
        };
        // AVCodecContext writes and the matching send_frame happen only on
        // this owner thread. A negative send without output permits one
        // resubmission of the original frame, never a retry after receive.
        let started = Instant::now();
        raw.reconfigure(&next.profile)?;
        if let Err(error) = raw.encode(src, key, |p| self.batch.push(p)) {
            if !raw.rejected_input() || !self.batch.is_empty() {
                return Err(error);
            }
            tracing::warn!(%error, "native bitrate rejected, resubmitting at previous rate");
            raw.reconfigure(&self.synced.profile)?;
            raw.encode(src, key, |p| self.batch.push(p))?;
            self.next = Some(Change::Replace(next));
            return Ok(());
        }
        if next.profile.backend == VideoBackend::Nvenc
            && next.profile.rate_control == RateControl::Cbr
        {
            raw.arm_watchdog(src.pts.0, next.profile.bitrate_kbps);
        }
        self.synced = next;
        self.rate.reset();
        self.publish(BitrateReconfigMode::InPlace, started);
        Ok(())
    }

    /// # Errors
    /// Requires a valid Program frame on the project clock grid with
    /// increasing input PTS. Emits zero or more packets in decode order.
    pub fn encode(
        &mut self,
        src: &VideoFrame,
        force_idr: bool,
        mut emit: impl FnMut(EncodedPacket),
    ) -> Result<(), MediaError> {
        if self.flushed {
            return Err(MediaError::Disconnected);
        }
        if self.previous.is_some_and(|last| last >= src.pts.0) {
            return Err(MediaError::InvalidConfig(
                "invalid encoder video timestamp".into(),
            ));
        }
        // The NVENC wrapper forces IDR when updating VBV. Defer that edit
        // and any full reopen to a natural GOP boundary. Count submissions,
        // not delayed packets, and restart on explicit reconnect requests.
        let boundary = self.gop_position == 0 || force_idr || self.splice;
        let in_place =
            self.backend() == VideoBackend::X264 && matches!(self.next, Some(Change::Native(_)));
        let change = if boundary || in_place {
            self.next.take()
        } else {
            None
        };
        let native = match change {
            Some(Change::Replace(next)) => {
                self.replace(next, &mut emit)?;
                None
            }
            Some(Change::Native(next)) => Some(next),
            None => None,
        };
        if std::mem::take(&mut self.splice) {
            self.timeline.splice(src.pts.0);
        }
        self.submit(src, force_idr, native)?;
        let gop = self.fps.fps_num() * self.synced.profile.keyint_sec;
        self.gop_position = (if boundary { 1 } else { self.gop_position + 1 }) % gop;
        self.previous = Some(src.pts.0);
        self.emit(&mut emit)?;
        if self.next.is_none() && self.active.as_mut().is_some_and(RawVideo::take_stalled) {
            tracing::warn!("NVENC watchdog requested one bitrate recovery");
            self.next = Some(Change::Replace(self.synced.clone()));
        }
        Ok(())
    }

    /// # Errors
    /// Reports errors draining delayed B-frames and lookahead.
    pub fn flush(&mut self, mut emit: impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        if self.flushed {
            return Ok(());
        }
        self.flushed = true;
        self.next = None;
        self.drain(&mut emit)
    }
}

#[cfg(all(test, feature = "gpl-codecs"))]
mod tests {
    use super::*;
    use skmix_config::AppConfig;
    use skmix_core::{ColorMatrix, ColorRange, FramePool, PixelFormat, Pts90k, VideoFormat};
    use std::time::Instant;

    #[test]
    fn rejected_native_submission_retries_exact_frame_and_swaps_without_a_gap() {
        // VBR still supports native x264 reconfiguration.
        check_bitrate_transition(FrameRate::Fps60, true);
    }

    #[test]
    fn x264_strict_ts_replaces_hrd_at_an_idr_and_preserves_half_rate_cfr() {
        for fps in [FrameRate::Fps25, FrameRate::Fps30] {
            check_bitrate_transition(fps, false);
        }
    }

    fn check_bitrate_transition(fps: FrameRate, reject_native: bool) {
        let duration = fps.pts_increment_90khz();
        let mut p = AppConfig::default().encode.stream;
        p.backend = VideoBackend::X264;
        p.rate_control = if reject_native {
            RateControl::Vbr
        } else {
            RateControl::Cbr
        };
        p.preset = "ultrafast".into();
        p.aq_mode = 0;
        p.bframes = 0;
        p.lookahead_frames = 0;
        p.set_bitrate_kbps(8000).unwrap();
        let usage = if reject_native {
            Usage::Shared
        } else {
            Usage::TransportStream
        };
        let mut encoder = VideoEncoder::with_usage(&p, fps, usage).unwrap();
        let initial = encoder.extradata().to_vec();
        let mut lease = FramePool::new("mock rejection", 1, 1920 * 1620)
            .try_acquire()
            .unwrap();
        let (y, uv) = lease.as_mut_slice().split_at_mut(1920 * 1080);
        y.fill(16);
        uv.fill(128);
        let mut frame = VideoFrame::new(
            lease.into_shared(),
            VideoFormat {
                width: 1920,
                height: 1080,
                pixel_format: PixelFormat::Nv12,
                color_matrix: ColorMatrix::Bt709,
                color_range: ColorRange::Limited,
                source_fps: Some(f64::from(fps.fps_num())),
            },
            1,
            Pts90k(0),
            Instant::now(),
            0,
        )
        .unwrap();
        let mut packets = Vec::new();
        encoder.encode(&frame, false, |p| packets.push(p)).unwrap();
        encoder
            .request_rate(crate::BitrateRequest {
                kbps: 4400,
                buffer: crate::BufferRequest::Manual(5200),
            })
            .unwrap();
        let mut submitted = 1;
        if reject_native {
            let raw = encoder.active.as_mut().unwrap();
            raw.fail_next_submission = true;
            frame.pts = Pts90k(duration);
            encoder.encode(&frame, false, |p| packets.push(p)).unwrap();
            submitted += 1;
        }
        assert_eq!(encoder.bitrate_kbps(), 8000);
        assert!(encoder.reconfig_pending());
        let gop_frames = (fps.fps_num() * p.keyint_sec) as usize;
        while encoder.reconfig_pending() {
            assert!(submitted <= gop_frames);
            frame.pts.0 += duration;
            encoder.encode(&frame, false, |p| packets.push(p)).unwrap();
            submitted += 1;
        }
        encoder.flush(|p| packets.push(p)).unwrap();
        assert_eq!(encoder.bitrate_kbps(), 4400);
        if !reject_native {
            assert!(encoder.synced.profile.manual_vbv);
            assert_eq!(encoder.synced.profile.vbv_buffer_kbps, Some(5200));
        }
        assert_eq!(encoder.reconfig_mode(), Some(BitrateReconfigMode::HotSwap));
        assert_eq!(submitted, gop_frames + 1);
        assert_eq!(packets.len(), submitted);
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.sequence, i as u64);
            assert_eq!(p.pts, p.dts);
            assert_eq!(p.pts.0, i64::try_from(i).unwrap() * duration);
            assert_eq!(p.duration_90k, duration);
        }
        let first = packets.last().unwrap();
        assert!(first.is_keyframe);
        assert_eq!(
            crate::avc_parameter_sets(&first.data).unwrap(),
            crate::avc_parameter_sets(encoder.extradata()).unwrap()
        );
        assert_eq!(initial == encoder.extradata(), reject_native);
    }
}
