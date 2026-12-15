use super::{av, Codec};
use crate::options::video_options;
use skmix_config::{AppConfig, RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{
    ColorMatrix, ColorRange, EncodedPacket, FrameRate, MediaError, PixelFormat, StreamKind,
    VideoFrame,
};

const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;

pub(super) fn has_idr(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .any(|s| s[..3] == [0, 0, 1] && s[3] & 31 == 5)
}

/// H.264 Main/High profile, 1920×1080p NV12, limited-range BT.709.
pub struct VideoEncoder {
    codec: Codec,
    duration: i64,
    previous: Option<i64>,
    degraded: bool,
}

impl VideoEncoder {
    /// Retry a rejected modern hardware configuration with basic options.
    /// # Errors
    /// Reports invalid settings, unavailable hardware or initialization errors.
    pub fn new(p: &VideoEncodeProfile, fps: FrameRate) -> Result<Self, MediaError> {
        match Self::open(p, fps, false) {
            Ok(v) => Ok(v),
            Err(error)
                if p.backend == VideoBackend::X264
                    || matches!(error, MediaError::DeviceUnavailable) =>
            {
                Err(error)
            }
            Err(error) => {
                tracing::warn!(backend=?p.backend,%error,"retrying without optional lookahead/AQ, multipass and B-reference options");
                Self::open(p, fps, true)
            }
        }
    }

    fn open(p: &VideoEncodeProfile, fps: FrameRate, compatible: bool) -> Result<Self, MediaError> {
        let name = match p.backend {
            VideoBackend::Nvenc => c"h264_nvenc",
            VideoBackend::Qsv => c"h264_qsv",
            VideoBackend::Amf => c"h264_amf",
            VideoBackend::X264 if cfg!(feature = "gpl-codecs") => c"libx264",
            VideoBackend::X264 => {
                return Err(MediaError::InvalidConfig("x264 requires gpl-codecs".into()))
            }
        };
        let params = video_options(p, compatible)?;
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
        ctx.max_b_frames = if compatible { 0 } else { i32::from(p.bframes) };
        if matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr) {
            ctx.bit_rate = i64::from(p.bitrate_kbps) * 1000;
            if p.rate_control == RateControl::Cbr {
                ctx.rc_min_rate = ctx.bit_rate;
                ctx.rc_max_rate = ctx.bit_rate;
            } else {
                let cap = p.max_bitrate_kbps.unwrap_or(p.bitrate_kbps * 2);
                ctx.rc_max_rate = i64::from(cap.max(p.bitrate_kbps)) * 1000;
            }
            ctx.rc_buffer_size =
                i32::try_from(p.vbv_buffer_kbps.unwrap_or(2 * p.bitrate_kbps) * 1000)
                    .map_err(|_| MediaError::UnsupportedFormat)?;
        } else {
            ctx.bit_rate = 0;
        }
        let frame = codec.frame();
        frame.width = 1920;
        frame.height = 1080;
        frame.format = av::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
        frame.color_primaries = av::AVColorPrimaries::AVCOL_PRI_BT709;
        frame.color_trc = av::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        frame.colorspace = av::AVColorSpace::AVCOL_SPC_BT709;
        frame.color_range = av::AVColorRange::AVCOL_RANGE_MPEG;
        for (k, v) in params {
            codec.set(k, &v)?;
        }
        codec.open()?;
        if !(codec.header.starts_with(&[0, 0, 0, 1]) || codec.header.starts_with(&[0, 0, 1])) {
            return Err(MediaError::UnsupportedFormat);
        }
        Ok(Self {
            codec,
            duration: fps.pts_increment_90khz(),
            previous: None,
            degraded: compatible,
        })
    }

    #[must_use]
    pub fn extradata(&self) -> &[u8] {
        &self.codec.header
    }
    #[must_use]
    pub const fn degraded(&self) -> bool {
        self.degraded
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
        frame.pts = src.pts.0 / self.duration;
        frame.pict_type = if force_idr || self.previous.is_none() {
            av::AVPictureType::AV_PICTURE_TYPE_I
        } else {
            av::AVPictureType::AV_PICTURE_TYPE_NONE
        };
        self.previous = Some(src.pts.0);
        self.codec.send(false, 0, self.duration, &mut emit)
    }

    /// # Errors
    /// Reports errors draining delayed B-frames and lookahead.
    pub fn flush(&mut self, mut emit: impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        self.codec.send(true, 0, self.duration, &mut emit)
    }

    fn probe(&mut self) -> Result<bool, MediaError> {
        let frame = self.codec.writable()?;
        frame.pts = 0;
        frame.pict_type = av::AVPictureType::AV_PICTURE_TYPE_I;
        for plane in 0..2 {
            let pitch = usize::try_from(frame.linesize[plane])
                .map_err(|_| MediaError::UnsupportedFormat)?;
            // SAFETY: The native NV12 allocation contains each full plane,
            // exclusively writable until submission to the codec.
            unsafe {
                frame.data[plane]
                    .write_bytes(if plane == 0 { 16 } else { 128 }, pitch * (HEIGHT >> plane));
            };
        }
        let mut idr = false;
        let mut record = |p: EncodedPacket| idr |= p.is_keyframe;
        self.codec.send(false, 0, self.duration, &mut record)?;
        self.flush(record)?;
        Ok(idr)
    }
}

/// Test actual submission and drain. A codec listed by `FFmpeg` may lack a
/// usable GPU or a working driver. Run this on a control thread.
#[must_use]
pub fn probe_available_encoders() -> Vec<VideoBackend> {
    let mut profile = AppConfig::default().encode.stream;
    profile.lookahead_frames = 0;
    profile.bframes = 0;
    profile.aq_mode = 0;
    profile.preset = "veryfast".into();
    [
        VideoBackend::Nvenc,
        VideoBackend::Qsv,
        VideoBackend::Amf,
        VideoBackend::X264,
    ]
    .into_iter()
    .filter(|&backend| {
        profile.backend = backend;
        VideoEncoder::new(&profile, FrameRate::Fps60)
            .and_then(|mut video| video.probe())
            .unwrap_or(false)
    })
    .collect()
}
