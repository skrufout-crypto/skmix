//! All objects are created, used and released on the same thread.
use ffmpeg_sys_next as av;
use skmix_core::{EncodedPacket, MediaError, Pts90k, StreamKind};
use std::{
    ffi::{CStr, CString},
    ptr,
    sync::Once,
};

mod audio;
mod live;
mod nvenc;
mod rate;
mod storage;
mod vaapi;
mod video;
#[cfg(windows)]
mod vui;

pub use audio::AudioEncoder;
pub use live::VideoEncoder;
pub use video::{probe_available_encoders, refresh_available_encoders};

struct Codec {
    descriptor: *const av::AVCodec,
    ctx: *mut av::AVCodecContext,
    frame: *mut av::AVFrame,
    packet: *mut av::AVPacket,
    header: Vec<u8>,
    storage: storage::Payloads,
    clean: Option<crate::annex_b::Cleaner>,
    watchdog: rate::Watchdog,
    output: StreamKind,
    sequence: u64,
    flushed: bool,
    rejected_input: bool,
    // Rust drops fields after Codec::drop has closed and joined the encoder.
    nvenc: Option<std::sync::Arc<nvenc::Buffers>>,
    upload: Option<vaapi::Upload>,
    #[cfg(windows)]
    vui: Option<vui::Vui>,
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: Each object belongs exclusively to this wrapper. All free
        // functions accept a pointer to a null handle on partial construction.
        unsafe {
            av::av_packet_free(&raw mut self.packet);
            av::av_frame_free(&raw mut self.frame);
            av::avcodec_free_context(&raw mut self.ctx);
        }
    }
}

fn check(code: i32, action: &str) -> Result<(), MediaError> {
    if code < 0 {
        return Err(MediaError::Fatal(format!(
            "FFmpeg {action} failed ({code})"
        )));
    }
    Ok(())
}

impl Codec {
    fn new(name: &CStr, output: StreamKind) -> Result<Self, MediaError> {
        static QUIET: Once = Once::new();
        QUIET.call_once(|| {
            // SAFETY: Set a constant process-wide log threshold, no callback
            // or user data is installed. Other adapters use the same policy.
            unsafe { av::av_log_set_level(av::AV_LOG_QUIET) };
        });
        // SAFETY: Name is a live NUL-terminated static codec identifier.
        let codec = unsafe { av::avcodec_find_encoder_by_name(name.as_ptr()) };
        if codec.is_null() {
            return Err(MediaError::DeviceUnavailable);
        }
        // SAFETY: Codec descriptor is static and checked. Store all returned
        // handles immediately so partial allocation follows the same Drop.
        let mut result = unsafe {
            Self {
                descriptor: codec,
                ctx: av::avcodec_alloc_context3(codec),
                frame: av::av_frame_alloc(),
                packet: av::av_packet_alloc(),
                header: Vec::new(),
                storage: storage::Payloads::default(),
                clean: None,
                watchdog: rate::Watchdog::default(),
                output,
                sequence: 0,
                flushed: false,
                rejected_input: false,
                nvenc: None,
                upload: None,
                #[cfg(windows)]
                vui: None,
            }
        };
        if result.ctx.is_null() || result.frame.is_null() || result.packet.is_null() {
            return Err(MediaError::Fatal("FFmpeg allocation failed".into()));
        }
        if name == c"h264_nvenc" {
            nvenc::Buffers::install(&mut result);
        }
        Ok(result)
    }

    fn context(&mut self) -> &mut av::AVCodecContext {
        // SAFETY: Allocated non-null context is owned for the duration of this exclusive borrow.
        unsafe { &mut *self.ctx }
    }

    fn frame(&mut self) -> &mut av::AVFrame {
        // SAFETY: Allocated non-null frame is owned for the duration of this exclusive borrow.
        unsafe { &mut *self.frame }
    }

    fn set(&mut self, key: &'static str, value: &str) -> Result<bool, MediaError> {
        let k = CString::new(key).map_err(|_| MediaError::UnsupportedFormat)?;
        let v = CString::new(value).map_err(|_| MediaError::UnsupportedFormat)?;
        // SAFETY: The codec context has a valid AVClass and both strings
        // remain alive for the synchronous assignment, which copies the value.
        let rc = unsafe {
            av::av_opt_set(
                self.ctx.cast(),
                k.as_ptr(),
                v.as_ptr(),
                av::AV_OPT_SEARCH_CHILDREN,
            )
        };
        // Keep the remaining options on builds predating these switches.
        if rc == av::AVERROR_OPTION_NOT_FOUND
            && matches!(key, "cbr_padding" | "pa_scene_change_detection_enable")
        {
            tracing::warn!(
                key,
                "optional encoder switch unavailable in this FFmpeg build"
            );
            return Ok(false);
        }
        if rc < 0 {
            return Err(MediaError::InvalidConfig(format!(
                "unsupported encoder option {key} ({rc})"
            )));
        }
        Ok(true)
    }

    fn open(&mut self) -> Result<(), MediaError> {
        self.context().flags |= i32::try_from(av::AV_CODEC_FLAG_GLOBAL_HEADER)
            .map_err(|_| MediaError::UnsupportedFormat)?;
        // SAFETY: Context matches this encoder. Options have been set before
        // first open. Any callback state in opaque stays alive through close.
        let rc = unsafe { av::avcodec_open2(self.ctx, self.descriptor, ptr::null_mut()) };
        check(rc, "opening encoder")?;
        let ctx = self.context();
        let len = usize::try_from(ctx.extradata_size).map_err(|_| MediaError::UnsupportedFormat)?;
        if ctx.extradata.is_null() || len == 0 || len > 1_048_576 {
            return Err(MediaError::UnsupportedFormat);
        }
        // SAFETY: A successfully opened GLOBAL_HEADER context owns exactly
        // this many readable bytes. Copy them before freeing the context.
        self.header = unsafe { std::slice::from_raw_parts(ctx.extradata, len) }.to_vec();
        // SAFETY: Frame format and either dimensions or sample count/channel
        // layout were filled in by the audio or video constructor.
        let rc = unsafe { av::av_frame_get_buffer(self.frame, 32) };
        check(rc, "allocating input frame")
    }

    fn writable(&mut self) -> Result<&mut av::AVFrame, MediaError> {
        if self.flushed {
            return Err(MediaError::Disconnected);
        }
        // SAFETY: The frame is live. FFmpeg detaches any storage still
        // referenced by a delayed encoder before allowing writes.
        let rc = unsafe { av::av_frame_make_writable(self.frame) };
        check(rc, "getting writable frame")?;
        Ok(self.frame())
    }

    fn send(
        &mut self,
        flush: bool,
        base: i64,
        multiplier: i64,
        emit: &mut impl FnMut(EncodedPacket),
    ) -> Result<(), MediaError> {
        if self.flushed {
            return Ok(());
        }
        let frame = if flush {
            ptr::null()
        } else if self.upload.is_some() {
            let pool = self.context().hw_frames_ctx;
            self.upload
                .as_mut()
                .ok_or(MediaError::UnsupportedFormat)?
                .transfer(pool, self.frame)?
        } else {
            self.frame.cast_const()
        };
        // SAFETY: Live open context, initialized writable frame or a single
        // null drain marker. FFmpeg retains its own references on success.
        let rc = unsafe { av::avcodec_send_frame(self.ctx, frame) };
        self.rejected_input = rc < 0 && !flush;
        check(rc, "submitting frame")?;
        self.flushed = flush;
        loop {
            // SAFETY: Packet was allocated by av_packet_alloc. Receive
            // unreferences the previous packet and writes into this handle.
            let rc = unsafe { av::avcodec_receive_packet(self.ctx, self.packet) };
            if rc == av::AVERROR_EOF || (!flush && rc == av::AVERROR(libc::EAGAIN)) {
                break;
            }
            check(rc, "receiving packet")?;
            #[cfg(windows)]
            if let Some(vui) = &mut self.vui {
                vui.apply(self.packet)?;
            }
            // SAFETY: Successful receive initializes a live packet whose
            // data remains valid up to the next receive/unref.
            let pkt = unsafe { &*self.packet };
            let size = usize::try_from(pkt.size).map_err(|_| MediaError::UnsupportedFormat)?;
            if pkt.data.is_null()
                || size == 0
                || pkt.pts == av::AV_NOPTS_VALUE
                || pkt.dts == av::AV_NOPTS_VALUE
            {
                return Err(MediaError::UnsupportedFormat);
            }
            // SAFETY: FFmpeg reports a positive i32 payload length and a
            // non-null pointer. Copy once for all Arc fan-out consumers.
            let payload = unsafe { std::slice::from_raw_parts(pkt.data, size) };
            let payload = if let Some(clean) = &mut self.clean {
                clean.clean(payload)?
            } else {
                payload
            };
            if payload.is_empty() {
                return Err(MediaError::UnsupportedFormat);
            }
            let bytes = self.storage.copy(payload);
            let time = |value: i64| {
                let delta = if self.output == StreamKind::AudioAac {
                    // Convert absolute sample positions once, including
                    // negative encoder priming. 1024 samples = 1920 ticks.
                    (i128::from(value) * 90_000 + 24_000).div_euclid(48_000)
                } else {
                    i128::from(value) * i128::from(multiplier)
                };
                i64::try_from(i128::from(base) + delta)
                    .map(Pts90k)
                    .map_err(|_| MediaError::SizeOverflow)
            };
            let pts = time(pkt.pts)?;
            let dts = time(pkt.dts)?;
            // Measure actual driver output before removing hardware filler
            // or adding TS padding. Static pictures must not mimic stuck VBV.
            self.watchdog.observe(dts.0, multiplier, size);
            let key = self.output == StreamKind::VideoH264
                && (pkt.flags & av::AV_PKT_FLAG_KEY) != 0
                && video::has_idr(&bytes);
            let packet = EncodedPacket {
                audio_bus: skmix_core::AudioBusId::Master,
                kind: self.output,
                data: bytes,
                pts,
                dts,
                duration_90k: multiplier,
                is_keyframe: key,
                sequence: self.sequence,
            };
            self.sequence += 1;
            emit(packet);
        }
        Ok(())
    }
}
