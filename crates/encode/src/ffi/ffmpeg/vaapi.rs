//! VA-API consumes hardware surfaces, never a system-memory NV12 frame.
//! The codec owns the `AVHWFramesContext`. Reuse an `AVFrame` descriptor and let
//! libavutil recycle each surface when the driver releases its references.
use super::{av, check};
use skmix_core::MediaError;
use std::ptr;

pub(super) struct Upload(*mut av::AVFrame);

impl Drop for Upload {
    fn drop(&mut self) {
        // SAFETY: The only owner of the frame returned by av_frame_alloc.
        unsafe { av::av_frame_free(&raw mut self.0) };
    }
}

impl Upload {
    pub fn create(ctx: &mut av::AVCodecContext) -> Result<Self, MediaError> {
        let mut device = ptr::null_mut();
        // SAFETY: Output slot is valid, null device/options request FFmpeg's
        // default VA display or DRM render node, with no external pointers.
        let rc = unsafe {
            av::av_hwdevice_ctx_create(
                &raw mut device,
                av::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        if rc < 0 || device.is_null() {
            return Err(MediaError::DeviceUnavailable);
        }
        // SAFETY: The frames context takes its own reference to this live
        // device. AVCodecContext releases the returned reference on all exits.
        unsafe {
            ctx.hw_frames_ctx = av::av_hwframe_ctx_alloc(device);
            av::av_buffer_unref(&raw mut device);
        }
        if ctx.hw_frames_ctx.is_null() {
            return Err(MediaError::DeviceUnavailable);
        }
        // SAFETY: A newly allocated, exclusively owned frames reference
        // contains an aligned AVHWFramesContext, mutable until init.
        unsafe {
            #[allow(clippy::cast_ptr_alignment)] // The alignment is checked immediately below.
            let pool = (*ctx.hw_frames_ctx).data.cast::<av::AVHWFramesContext>();
            if pool.is_null() || !pool.is_aligned() {
                return Err(MediaError::UnsupportedFormat);
            }
            let pool = &mut *pool;
            pool.format = av::AVPixelFormat::AV_PIX_FMT_VAAPI;
            pool.sw_format = av::AVPixelFormat::AV_PIX_FMT_NV12;
            pool.width = ctx.width;
            pool.height = ctx.height;
            pool.initial_pool_size = 8 + ctx.max_b_frames;
            ctx.pix_fmt = pool.format;
            check(
                av::av_hwframe_ctx_init(ctx.hw_frames_ctx),
                "creating VA surfaces",
            )?;
        }
        // SAFETY: No input pointers, the returned descriptor is immediately owned.
        let frame = unsafe { av::av_frame_alloc() };
        if frame.is_null() {
            return Err(MediaError::DeviceUnavailable);
        }
        Ok(Self(frame))
    }

    pub fn transfer(
        &mut self,
        pool: *mut av::AVBufferRef,
        input: *const av::AVFrame,
    ) -> Result<*const av::AVFrame, MediaError> {
        // SAFETY: Both descriptors belong to this encoder. Source storage
        // is live NV12, pool is initialized for this exact size and format.
        // avcodec_send_frame retains a separate reference if it needs one.
        unsafe {
            av::av_frame_unref(self.0);
            check(
                av::av_hwframe_get_buffer(pool, self.0, 0),
                "acquiring VA surface",
            )?;
            check(
                av::av_hwframe_transfer_data(self.0, input, 0),
                "uploading VA frame",
            )?;
            check(
                av::av_frame_copy_props(self.0, input),
                "copying VA frame properties",
            )?;
        }
        Ok(self.0)
    }
}
