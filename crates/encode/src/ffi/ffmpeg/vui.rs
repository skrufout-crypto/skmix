//! Some hardware MFTs omit colour information even when the input is tagged.
//! Keep the container's AVC configuration and any in-band SPS in agreement.
use super::{av, check};
use skmix_core::MediaError;
use std::{
    ffi::{c_char, c_int, c_void},
    ptr,
};

// ffmpeg-sys-next 8.1 does not bind libavcodec/bsf.h. These are the public
// fields up to time_base_in. The object itself is always allocated by FFmpeg.
#[repr(C)]
struct Context {
    class: *const av::AVClass,
    filter: *const c_void,
    private: *mut c_void,
    input: *mut av::AVCodecParameters,
    output: *mut av::AVCodecParameters,
    time_base_in: av::AVRational,
}

// SAFETY: Signatures and C layout above match the public libavcodec/bsf.h ABI.
// The existing avcodec import library supplies all six functions.
extern "C" {
    fn av_bsf_get_by_name(name: *const c_char) -> *const c_void;
    fn av_bsf_alloc(filter: *const c_void, ctx: *mut *mut Context) -> c_int;
    fn av_bsf_init(ctx: *mut Context) -> c_int;
    fn av_bsf_send_packet(ctx: *mut Context, packet: *mut av::AVPacket) -> c_int;
    fn av_bsf_receive_packet(ctx: *mut Context, packet: *mut av::AVPacket) -> c_int;
    fn av_bsf_free(ctx: *mut *mut Context);
}

pub(super) struct Vui(*mut Context);
impl Drop for Vui {
    fn drop(&mut self) {
        // SAFETY: We own the returned reference, including after a failed init.
        unsafe { av_bsf_free(&raw mut self.0) };
    }
}
impl Vui {
    pub fn new(ctx: &av::AVCodecContext) -> Result<(Self, Vec<u8>), MediaError> {
        // SAFETY: Constant encoder name and valid output slot. All fields are
        // initialized by av_bsf_alloc. avcodec_parameters_from_context copies
        // the live context metadata, so the filter retains no Rust references.
        unsafe {
            let filter = av_bsf_get_by_name(c"h264_metadata".as_ptr());
            if filter.is_null() {
                return Err(MediaError::UnsupportedFormat);
            }
            let mut raw = ptr::null_mut();
            check(
                av_bsf_alloc(filter, &raw mut raw),
                "allocating H.264 metadata filter",
            )?;
            let owner = Self(raw);
            (*raw).time_base_in = ctx.time_base;
            check(
                av::avcodec_parameters_from_context((*raw).input, ctx),
                "copying sequence header",
            )?;
            for (name, value) in [
                (c"colour_primaries", 1),
                (c"transfer_characteristics", 1),
                (c"matrix_coefficients", 1),
                (c"video_full_range_flag", 0),
                (c"level", i64::from(ctx.level)),
            ] {
                check(
                    av::av_opt_set_int((*raw).private, name.as_ptr(), value, 0),
                    "setting BT.709 VUI",
                )?;
            }
            // H.264 VUI counts two ticks per progressive frame. Derive
            // timing from this codec's rate, never from the Program clock.
            // Preserve fixed_frame_rate_flag. Some MFTs leave it clear and
            // h264_metadata would reject the inferred low_delay_hrd_flag
            // if only the former were overwritten.
            check(
                av::av_opt_set_q(
                    (*raw).private,
                    c"tick_rate".as_ptr(),
                    av::AVRational {
                        num: 2 * ctx.framerate.num,
                        den: ctx.framerate.den,
                    },
                    0,
                ),
                "setting H.264 frame timing",
            )?;
            check(av_bsf_init(raw), "initializing BT.709 VUI")?;
            let output = &*(*raw).output;
            let size = usize::try_from(output.extradata_size)
                .map_err(|_| MediaError::UnsupportedFormat)?;
            if output.extradata.is_null() || !(1..=1_048_576).contains(&size) {
                return Err(MediaError::UnsupportedFormat);
            }
            let header = std::slice::from_raw_parts(output.extradata, size).to_vec();
            Ok((owner, header))
        }
    }

    pub fn apply(&mut self, packet: *mut av::AVPacket) -> Result<(), MediaError> {
        // SAFETY: A successful send takes the owned packet and resets its
        // descriptor. h264_metadata is one-in/one-out without latency.
        unsafe {
            check(av_bsf_send_packet(self.0, packet), "filtering AVC")?;
            check(av_bsf_receive_packet(self.0, packet), "receiving AVC")
        }
    }
}
