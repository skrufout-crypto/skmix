use super::{
    rate::{signature, Rate, Timeline},
    remote::{Opening, Prepared, Remote, Replacements},
    video::RawVideo,
};
use crate::options::Candidate;
use skmix_config::{RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    BitrateReconfigMode, EffectiveEncodeProfile, EncodedPacket, FrameRate, MediaError, VideoFrame,
};

enum Active {
    Local(Box<RawVideo>),
    Worker(Remote),
}
impl Active {
    fn submit(
        &mut self,
        src: Option<&VideoFrame>,
        key: bool,
        batch: &mut Vec<EncodedPacket>,
    ) -> Result<(), MediaError> {
        match self {
            Self::Worker(remote) => remote.submit(src, key, batch),
            Self::Local(raw) => match src {
                Some(frame) => raw.encode(frame, key, |p| batch.push(p)),
                None => raw.flush(|p| batch.push(p)),
            },
        }
    }
}

/// H.264 encoder with continuous stream identity across live rate changes.
pub struct VideoEncoder {
    active: Active,
    synced: Candidate,
    effective: EffectiveEncodeProfile,
    header: Vec<u8>,
    fps: FrameRate,
    trial: Option<VideoEncodeProfile>,
    opening: Option<Opening>,
    mode: Option<BitrateReconfigMode>,
    failures: u64,
    batch: Vec<EncodedPacket>,
    rate: Rate,
    timeline: Timeline,
    previous: Option<i64>,
    flushed: bool,
    // Rust drops fields in declaration order. Disconnect both active and
    // pending channels before waiting for native codec destruction.
    replacements: Replacements,
}

impl VideoEncoder {
    /// Resolve Auto and negotiate device-specific flags on the codec thread.
    /// # Errors
    /// Reports invalid settings, unavailable hardware or initialization errors.
    pub fn new(p: &VideoEncodeProfile, fps: FrameRate) -> Result<Self, MediaError> {
        let raw = RawVideo::new(p, fps)?;
        let effective = raw.candidate.effective();
        tracing::info!(?effective, "H.264 profile opened");
        Ok(Self {
            synced: raw.candidate.clone(),
            effective,
            header: raw.extradata().to_vec(),
            active: Active::Local(Box::new(raw)),
            fps,
            trial: None,
            opening: None,
            mode: None,
            failures: 0,
            batch: Vec::with_capacity(2),
            rate: Rate::default(),
            timeline: Timeline::default(),
            previous: None,
            flushed: false,
            replacements: Replacements::default(),
        })
    }

    /// Called by the owner after graphics startup, before the media clock.
    /// This is a no-op on a running, replaced or already drained encoder.
    pub(crate) fn preroll(&mut self) -> Result<(), MediaError> {
        if self.previous.is_none() && !self.flushed && !self.reconfig_pending() {
            if let Active::Local(raw) = &mut self.active {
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
        self.trial.is_some() || self.opening.is_some()
    }
    #[must_use]
    pub fn reconfig_failures(&self) -> u64 {
        self.failures
    }

    /// Apply a bitrate request immediately before the next submission. A
    /// candidate is published only on successful adoption by the active lane.
    /// # Errors
    /// Rejects an invalid rate, a busy or closed lane and constant quality modes.
    pub fn request_bitrate(&mut self, kbps: u32) -> Result<(), MediaError> {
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
        if self.reconfig_pending() {
            return Err(MediaError::QueueFull);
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
        if *p == self.synced.profile {
            return Ok(());
        }
        if let Active::Local(raw) = &mut self.active {
            // libx264 freezes VBV when NAL HRD is signalled in SPS.
            // Replace it at an IDR just like QSV, whose MFX session can
            // become unusable after a rejected in-place buffer reset.
            if p.backend == VideoBackend::Nvenc
                || (p.backend == VideoBackend::X264 && p.rate_control == RateControl::Vbr)
            {
                raw.reconfigure(p)?;
                self.trial = Some(next.profile);
                return Ok(());
            }
        }
        next.bound_peak(self.fps);
        self.opening = Some(self.replacements.start(next, self.fps)?);
        Ok(())
    }

    fn rejected(&mut self, error: &MediaError) {
        self.failures += 1;
        tracing::warn!(%error,"replacement encoder rejected, retaining current lane");
        if self.trial.take().is_some() {
            if let Active::Local(raw) = &mut self.active {
                let _ = raw.reconfigure(&self.synced.profile);
            }
            self.rate.reset(None);
        }
    }
    fn rollback(&mut self, src: &VideoFrame, err: MediaError) -> Result<(), MediaError> {
        let Active::Local(raw) = &mut self.active else {
            return Err(err);
        };
        // Only a negative send_frame (no packet received) permits a retry.
        // Never repeat a frame on receive errors or partial delivery.
        if !raw.rejected_input() || !self.batch.is_empty() {
            return Err(err);
        }
        let Some(trial) = self.trial.take() else {
            return Err(err);
        };
        tracing::warn!(%err,"native bitrate rejected, resubmitting original frame at previous rate");
        self.rate.reset(None);
        raw.reconfigure(&self.synced.profile)?;
        if let Err(retry) = raw.encode(src, true, |p| self.batch.push(p)) {
            if !raw.rejected_input() || !self.batch.is_empty() {
                return Err(retry);
            }
            // Some drivers invalidate the context on a failed native
            // reconfiguration. Recreate the last known working configuration
            // only in this exceptional path, leaving all muxers attached.
            let mut restored = RawVideo::open(self.synced.clone(), self.fps)?;
            if signature(restored.extradata()) != signature(&self.header) {
                return Err(retry);
            }
            restored.encode(src, true, |p| self.batch.push(p))?;
            self.timeline.splice(src.pts.0);
            self.header = restored.extradata().to_vec();
            **raw = restored;
        }
        let mut next = self.synced.clone();
        next.profile = trial;
        match self.replacements.start(next, self.fps) {
            Ok(worker) => self.opening = Some(worker),
            Err(error) => self.rejected(&error),
        }
        Ok(())
    }

    fn replacement(&mut self, src: &VideoFrame) -> Option<(Prepared, Vec<EncodedPacket>)> {
        let result = self.opening.as_ref()?.poll()?;
        self.opening = None;
        let result = result.and_then(|mut prepared| {
            // An encoder that silently changed profile, constraints or level
            // cannot be spliced into an established FLV / MP4 track.
            if signature(&prepared.header).is_none()
                || signature(&prepared.header) != signature(&self.header)
            {
                return Err(MediaError::UnsupportedFormat);
            }
            let mut first = Vec::with_capacity(2);
            prepared.remote.submit(Some(src), true, &mut first)?;
            if first
                .first()
                .is_some_and(|p| !p.is_keyframe || p.pts != src.pts)
            {
                return Err(MediaError::UnsupportedFormat);
            }
            Ok((prepared, first))
        });
        match result {
            Ok(ready) => Some(ready),
            Err(error) => {
                self.rejected(&error);
                None
            }
        }
    }
    fn publish(&mut self, mode: BitrateReconfigMode) {
        self.mode = Some(mode);
        self.effective = self.synced.effective();
        tracing::info!(?mode,profile=?self.effective,"H.264 rate change applied");
    }

    fn emit(&mut self, emit: &mut impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        let profile = self.trial.as_ref().unwrap_or(&self.synced.profile);
        for mut packet in self.batch.drain(..) {
            self.timeline.emit(&mut packet, &self.header)?;
            self.rate.observe(&packet);
            self.rate.pad(&mut packet, profile);
            emit(packet);
        }
        Ok(())
    }

    fn verify(&mut self) {
        if self.opening.is_some() {
            return;
        }
        let Some(p) = self.trial.as_ref() else {
            return;
        };
        let verdict = if p.rate_control == RateControl::Cbr {
            self.rate.verified(p)
        } else {
            Some(true)
        };
        match verdict {
            Some(true) => {
                self.synced.profile = p.clone();
                self.trial = None;
                self.rate.end_test();
                self.publish(BitrateReconfigMode::InPlace);
            }
            Some(false) => {
                let mut next = self.synced.clone();
                next.profile = p.clone();
                match self.replacements.start(next, self.fps) {
                    Ok(opening) => self.opening = Some(opening),
                    Err(error) => self.rejected(&error),
                }
            }
            None => {}
        }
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
        if let Some((prepared, first)) = self.replacement(src) {
            // The replacement accepted the boundary frame. Drain only the
            // previous context (never any muxer, queue or transport).
            self.active.submit(None, false, &mut self.batch)?;
            self.emit(&mut emit)?;
            self.active = Active::Worker(prepared.remote);
            self.header = prepared.header;
            self.synced = prepared.candidate;
            self.trial = None;
            self.rate.reset(None);
            self.timeline.splice(src.pts.0);
            self.batch = first;
            self.publish(BitrateReconfigMode::HotSwap);
        } else {
            let switch = self.opening.is_none()
                && self.trial.is_some()
                && self.rate.start_if_needed(src.pts.0);
            if let Err(error) = self
                .active
                .submit(Some(src), force_idr || switch, &mut self.batch)
            {
                if !switch {
                    return Err(error);
                }
                self.rollback(src, error)?;
            }
        }
        self.previous = Some(src.pts.0);
        self.emit(&mut emit)?;
        self.verify();
        Ok(())
    }

    /// # Errors
    /// Reports errors draining delayed B-frames and lookahead.
    pub fn flush(&mut self, mut emit: impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        if self.flushed {
            return Ok(());
        }
        self.flushed = true;
        self.opening = None;
        self.active.submit(None, false, &mut self.batch)?;
        self.emit(&mut emit)
    }
}

#[cfg(all(test, feature = "gpl-codecs"))]
mod tests {
    use super::*;
    use skmix_config::AppConfig;
    use skmix_core::{ColorMatrix, ColorRange, FramePool, PixelFormat, Pts90k, VideoFormat};
    use std::time::{Duration, Instant};

    #[test]
    fn rejected_native_submission_retries_exact_frame_and_swaps_without_a_gap() {
        // VBR still supports native x264 reconfiguration.
        check_bitrate_transition(FrameRate::Fps60, true);
    }

    #[test]
    fn x264_cbr_replaces_hrd_at_an_idr_and_preserves_half_rate_cfr() {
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
        let mut encoder = VideoEncoder::new(&p, fps).unwrap();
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
            let Active::Local(raw) = &mut encoder.active else {
                panic!("expected initial local codec")
            };
            raw.fail_next_submission = true;
            frame.pts = Pts90k(duration);
            encoder.encode(&frame, false, |p| packets.push(p)).unwrap();
            submitted += 1;
        }
        assert_eq!(encoder.bitrate_kbps(), 8000);
        assert!(encoder.reconfig_pending());
        let deadline = Instant::now() + Duration::from_secs(5);
        while encoder.reconfig_pending() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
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
        assert_eq!(packets.len(), submitted);
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.sequence, i as u64);
            assert_eq!(p.pts, p.dts);
            assert_eq!(p.pts.0, i64::try_from(i).unwrap() * duration);
            assert_eq!(p.duration_90k, duration);
        }
        let first = packets.last().unwrap();
        assert!(first.is_keyframe && signature(&first.data).is_some());
    }
}
