use super::{av, vaapi, Codec};
use crate::options::{negotiate, Candidate, Usage, ORDER};
use skmix_config::{AppConfig, RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    ColorMatrix, ColorRange, EncodedPacket, FrameRate, MediaError, PixelFormat, StreamKind,
    VideoFrame,
};
use std::sync::Mutex;

const OPEN_PREROLL: i64 = 16;
const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;

pub(super) fn has_idr(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .any(|s| s[..3] == [0, 0, 1] && s[3] & 31 == 5)
}

pub(super) struct RawVideo {
    codec: Codec,
    duration: i64,
    previous: Option<i64>,
    #[cfg(all(test, feature = "gpl-codecs"))]
    pub fail_next_submission: bool,
    preroll: i64,
    base: i64,
    pub candidate: Candidate,
}

fn rates(ctx: &mut av::AVCodecContext, p: &VideoEncodeProfile) -> Result<(), MediaError> {
    if matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr) {
        ctx.bit_rate = i64::from(p.bitrate_kbps) * 1000;
        if p.rate_control == RateControl::Cbr {
            ctx.rc_min_rate = ctx.bit_rate;
            ctx.rc_max_rate = ctx.bit_rate;
        } else {
            let cap = p.max_bitrate_kbps.unwrap_or(p.bitrate_kbps * 2);
            ctx.rc_max_rate = i64::from(cap.max(p.bitrate_kbps)) * 1000;
        }
        ctx.rc_buffer_size = i32::try_from(p.vbv_buffer_kbps.unwrap_or(2 * p.bitrate_kbps) * 1000)
            .map_err(|_| MediaError::UnsupportedFormat)?;
    } else {
        ctx.bit_rate = 0;
    }

    Ok(())
}

impl RawVideo {
    pub fn new(p: &VideoEncodeProfile, fps: FrameRate, usage: Usage) -> Result<Self, MediaError> {
        negotiate(p, fps, |mut candidate| {
            candidate.set_usage(usage, fps);
            Self::open(candidate, fps)
        })
    }

    pub fn open(mut candidate: Candidate, fps: FrameRate) -> Result<Self, MediaError> {
        let p = &candidate.profile;
        let name = match p.backend {
            VideoBackend::Nvenc => c"h264_nvenc",
            VideoBackend::Qsv => c"h264_qsv",
            VideoBackend::Amf => c"h264_amf",
            VideoBackend::MediaFoundation if cfg!(windows) => c"h264_mf",
            VideoBackend::Vaapi if cfg!(target_os = "linux") => c"h264_vaapi",
            VideoBackend::X264 if cfg!(feature = "gpl-codecs") => c"libx264",
            VideoBackend::X264 => {
                return Err(MediaError::InvalidConfig("x264 requires gpl-codecs".into()))
            }
            _ => return Err(MediaError::DeviceUnavailable),
        };
        let mut codec = Codec::new(name, StreamKind::VideoH264)?;
        let ctx = codec.context();
        let frequency = i32::try_from(fps.fps_num()).map_err(|_| MediaError::UnsupportedFormat)?;
        ctx.width = 1920;
        ctx.height = 1080;
        ctx.sample_aspect_ratio = av::AVRational { num: 1, den: 1 };
        ctx.pix_fmt = av::AVPixelFormat::AV_PIX_FMT_NV12;
        ctx.time_base = av::AVRational {
            num: 1,
            den: frequency,
        };
        ctx.framerate = av::AVRational {
            num: frequency,
            den: 1,
        };
        ctx.color_primaries = av::AVColorPrimaries::AVCOL_PRI_BT709;
        ctx.color_trc = av::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        ctx.colorspace = av::AVColorSpace::AVCOL_SPC_BT709;
        ctx.color_range = av::AVColorRange::AVCOL_RANGE_MPEG;
        ctx.gop_size =
            i32::try_from(p.keyint_sec).map_err(|_| MediaError::UnsupportedFormat)? * frequency;
        ctx.flags |= i32::from_ne_bytes(av::AV_CODEC_FLAG_CLOSED_GOP.to_ne_bytes());
        let level = if frequency > 30 { 42 } else { 40 };
        ctx.level = level;
        ctx.max_b_frames = i32::from(p.bframes);
        rates(ctx, p)?;
        if p.backend == VideoBackend::Vaapi {
            codec.upload = Some(vaapi::Upload::create(ctx)?);
        }
        let frame = codec.frame();
        frame.width = 1920;
        frame.height = 1080;
        frame.format = av::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
        frame.color_primaries = av::AVColorPrimaries::AVCOL_PRI_BT709;
        frame.color_trc = av::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        frame.colorspace = av::AVColorSpace::AVCOL_SPC_BT709;
        frame.color_range = av::AVColorRange::AVCOL_RANGE_MPEG;
        // Some wrappers read only their private level option.
        candidate.options.retain(|(k, _)| *k != "level");
        candidate.options.push(("level", level.to_string()));
        let mut unavailable = Vec::new();
        for (k, v) in &candidate.options {
            if !codec.set(k, v)? {
                unavailable.push(*k);
            }
        }
        codec.open()?;
        #[cfg(windows)]
        if p.backend == VideoBackend::MediaFoundation {
            let (filter, header) = super::vui::Vui::new(codec.context())?;
            codec.header = header;
            codec.vui = Some(filter);
        }
        if candidate.usage != Usage::TransportStream && p.backend != VideoBackend::X264 {
            let mut clean = crate::annex_b::Cleaner::default();
            codec.header = clean.clean(&codec.header)?.to_vec();
            codec.clean = Some(clean);
        }
        if crate::avc_parameter_sets(&codec.header).is_none() {
            return Err(MediaError::UnsupportedFormat);
        }
        for key in unavailable {
            candidate.options.retain(|(k, _)| *k != key);
            candidate.drop_label(key);
        }
        let low_qsv = candidate.profile.backend == VideoBackend::Qsv
            && candidate.profile.bframes == 0
            && candidate.profile.lookahead_frames == 0;
        let mut raw = Self {
            codec,
            duration: fps.pts_increment_90khz(),
            previous: None,
            candidate,
            #[cfg(all(test, feature = "gpl-codecs"))]
            fail_next_submission: false,
            preroll: 0,
            base: 0,
        };
        // MFX may defer device initialization to the first submission. Prime
        // this exact context on the owner thread before publishing readiness.
        if low_qsv {
            raw.prime(OPEN_PREROLL)?;
        }
        Ok(raw)
    }

    fn prime(&mut self, frames: i64) -> Result<(), MediaError> {
        let began = std::time::Instant::now();
        for index in 0..frames {
            self.black(self.preroll, index == 0)?;
            self.codec.send(false, 0, self.duration, &mut |_| {})?;
            self.preroll += 1;
        }
        tracing::info!(
            elapsed_ms = began.elapsed().as_millis(),
            frames,
            total_frames = self.preroll,
            "QSV I/P preroll complete"
        );
        Ok(())
    }

    /// The Intel device may have idled while the mixer opened its adapter.
    /// Submit one I/P pair after GPU initialization, before the clock starts.
    pub fn preroll(&mut self) -> Result<(), MediaError> {
        if self.previous.is_none() && self.preroll == OPEN_PREROLL {
            self.prime(2)?;
        }
        Ok(())
    }

    pub fn extradata(&self) -> &[u8] {
        &self.codec.header
    }
    pub fn reconfigure(&mut self, profile: &VideoEncodeProfile) -> Result<(), MediaError> {
        rates(self.codec.context(), profile)
    }

    pub fn rejected_input(&self) -> bool {
        self.codec.rejected_input
    }

    pub fn arm_watchdog(&mut self, pts: i64, target: u32) {
        self.codec.watchdog.arm(pts, target);
    }

    pub fn take_stalled(&mut self) -> bool {
        self.codec.watchdog.take_stalled()
    }

    /// # Errors
    /// Requires a valid Program frame on the project clock grid, with
    /// monotone input PTS. Emits zero or more packets in decode order.
    pub fn encode(
        &mut self,
        src: &VideoFrame,
        force_idr: bool,
        mut emit: impl FnMut(EncodedPacket),
    ) -> Result<(), MediaError> {
        let format = src.format;
        if format.width != 1920
            || format.height != 1080
            || format.pixel_format != PixelFormat::Nv12
            || format.color_matrix != ColorMatrix::Bt709
            || format.color_range != ColorRange::Limited
        {
            return Err(MediaError::UnsupportedFormat);
        }
        if src.pts.0 % self.duration != 0 || self.previous.is_some_and(|last| last >= src.pts.0) {
            return Err(MediaError::InvalidConfig(
                "invalid encoder video timestamp".into(),
            ));
        }
        if self.previous.is_none() && self.preroll > 0 {
            self.base = src
                .pts
                .0
                .checked_sub(self.preroll * self.duration)
                .ok_or(MediaError::SizeOverflow)?;
        }
        let frame = self.codec.writable()?;
        for plane in 0..2 {
            let rows = HEIGHT >> plane;
            let stride = src.strides[plane];
            let offset = src.plane_offsets[plane];
            let len = stride
                .checked_mul(rows - 1)
                .and_then(|v| v.checked_add(WIDTH))
                .ok_or(MediaError::SizeOverflow)?;
            let end = offset.checked_add(len).ok_or(MediaError::SizeOverflow)?;
            let input = src
                .buffer
                .as_slice()
                .get(offset..end)
                .filter(|_| stride >= WIDTH && end <= src.valid_bytes)
                .ok_or(MediaError::UnsupportedFormat)?;
            let pitch = usize::try_from(frame.linesize[plane])
                .map_err(|_| MediaError::UnsupportedFormat)?;
            if pitch < WIDTH || frame.data[plane].is_null() {
                return Err(MediaError::UnsupportedFormat);
            }
            let dst = frame.data[plane];
            // SAFETY: An exclusively writable NV12 AVFrame owns pitch bytes
            // per row, allocated separately from the input pool. The checked
            // input extent includes WIDTH bytes even for the final row.
            // Initialize the native buffer without borrowing unwritten bytes.
            unsafe {
                if pitch == WIDTH && stride == WIDTH {
                    std::ptr::copy_nonoverlapping(input.as_ptr(), dst, input.len());
                } else {
                    for (row, from) in input.chunks(stride).enumerate() {
                        std::ptr::copy_nonoverlapping(from.as_ptr(), dst.add(row * pitch), WIDTH);
                    }
                }
            }
        }
        frame.pts = src
            .pts
            .0
            .checked_sub(self.base)
            .ok_or(MediaError::SizeOverflow)?
            / self.duration;
        frame.pict_type = if force_idr || self.previous.is_none() {
            av::AVPictureType::AV_PICTURE_TYPE_I
        } else {
            av::AVPictureType::AV_PICTURE_TYPE_NONE
        };
        #[cfg(all(test, feature = "gpl-codecs"))]
        if std::mem::take(&mut self.fail_next_submission) {
            self.codec.rejected_input = true;
            return Err(MediaError::Fatal("mock send_frame rejection".into()));
        }
        let began = std::time::Instant::now();
        self.send(false, &mut emit)?;
        let elapsed = began.elapsed();
        if elapsed.as_millis() > 50 {
            tracing::warn!(backend=?self.candidate.profile.backend,pts=src.pts.0,elapsed_ms=elapsed.as_millis(),"slow H.264 submission");
        }
        self.previous = Some(src.pts.0);
        Ok(())
    }

    /// # Errors
    /// Reports errors draining delayed B-frames and lookahead.
    pub fn flush(&mut self, mut emit: impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        self.send(true, &mut emit)
    }

    fn send(
        &mut self,
        flush: bool,
        emit: &mut impl FnMut(EncodedPacket),
    ) -> Result<(), MediaError> {
        // Exclude delayed dummy surfaces too. Keep AAC and video on the
        // original project clock, even after opening mid-stream.
        let skip = self.preroll;
        let first = self.base + skip * self.duration;
        self.codec
            .send(flush, self.base, self.duration, &mut |packet| {
                if skip == 0 || packet.pts.0 >= first {
                    emit(packet);
                }
            })
    }

    fn black(&mut self, pts: i64, force_idr: bool) -> Result<(), MediaError> {
        let frame = self.codec.writable()?;
        frame.pts = pts;
        frame.pict_type = if force_idr {
            av::AVPictureType::AV_PICTURE_TYPE_I
        } else {
            av::AVPictureType::AV_PICTURE_TYPE_NONE
        };
        for plane in 0..2 {
            let pitch = usize::try_from(frame.linesize[plane])
                .map_err(|_| MediaError::UnsupportedFormat)?;
            if frame.data[plane].is_null() || pitch < WIDTH {
                return Err(MediaError::UnsupportedFormat);
            }
            // SAFETY: The native NV12 allocation contains each full plane,
            // exclusively writable until submission to the codec.
            unsafe {
                frame.data[plane]
                    .write_bytes(if plane == 0 { 16 } else { 128 }, pitch * (HEIGHT >> plane));
            };
        }
        Ok(())
    }

    fn probe(&mut self) -> Result<bool, MediaError> {
        self.black(self.preroll, true)?;
        let mut idr = false;
        let mut record = |p: EncodedPacket| idr |= p.is_keyframe;
        self.send(false, &mut record)?;
        self.flush(record)?;
        Ok(idr)
    }
}

// Serialize refreshes. The UI schedules this function on its discovery worker.
static PROBE: Mutex<Option<Vec<VideoBackend>>> = Mutex::new(None);

fn discover() -> Vec<VideoBackend> {
    let mut profile = AppConfig::default().encode.stream;
    profile.lookahead_frames = 0;
    profile.bframes = 0;
    profile.aq_mode = 0;
    profile.preset = "veryfast".into();
    profile.rate_control = RateControl::Cbr;
    profile.multipass = false;
    ORDER
        .iter()
        .copied()
        .filter(|&backend| {
            profile.backend = backend;
            RawVideo::new(&profile, FrameRate::Fps60, Usage::Shared)
                .and_then(|mut video| video.probe())
                .unwrap_or(false)
        })
        .collect()
}

/// Return session-cached devices after testing one real 1080p60 submission
/// and drain. Call on the background discovery thread, never the UI thread.
#[must_use]
pub fn probe_available_encoders() -> Vec<VideoBackend> {
    let mut cache = PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.get_or_insert_with(discover).clone()
}

/// Recheck availability after a driver or device change on a discovery worker.
#[must_use]
pub fn refresh_available_encoders() -> Vec<VideoBackend> {
    let mut cache = PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.insert(discover()).clone()
}
