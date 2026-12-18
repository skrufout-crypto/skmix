//! One D3D11VA texture array per MP4 decoder. `FFmpeg` detaches its frame
//! context on seek. Keep our own reference and renegotiate on every callback.
use super::{av, GPU};
use std::sync::{atomic::AtomicPtr, Mutex};

/// Owned `AVBufferRef`. The atomic pointer lets the locked slot move between
/// `FFmpeg` workers without an unsafe Send implementation.
#[derive(Default)]
struct Frames(AtomicPtr<av::AVBufferRef>);

impl Drop for Frames {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one reference or null, accepted by FFmpeg.
        unsafe { av::av_buffer_unref(self.0.get_mut()) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    device: usize,
    hardware: av::AVPixelFormat,
    software: av::AVPixelFormat,
    width: i32,
    height: i32,
    surfaces: i32,
}

impl Layout {
    fn required(spec: &mut av::AVHWFramesContext) -> Option<Self> {
        if spec.device_ctx.is_null()
            || spec.format != GPU.1
            || !(1..=61).contains(&spec.initial_pool_size)
            || spec.width <= 0
            || spec.height <= 0
        {
            return None;
        }
        // D3D11 supports at most 64 surfaces per array.
        // Match ff_decode_get_hw_frames_ctx. The helper has already accounted
        // for frame threading and extra_hw_frames, but not the three spare slots.
        spec.initial_pool_size = spec.initial_pool_size.checked_add(3)?;
        Some(Self {
            device: spec.device_ctx as usize,
            hardware: spec.format,
            software: spec.sw_format,
            width: spec.width,
            height: spec.height,
            surfaces: spec.initial_pool_size,
        })
    }
}

#[derive(Default)]
struct Slot {
    initialized: Option<(Layout, Frames)>,
    created: usize,
    reused: usize,
}

#[derive(Default)]
pub(super) struct Cache(Mutex<Slot>);

impl Cache {
    /// Called only from `get_format` after `FFmpeg` offered D3D11. Failure
    /// leaves the decoder free to allocate through its normal device path.
    #[allow(clippy::cast_ptr_alignment)]
    fn prepare(&self, ctx: &mut av::AVCodecContext) -> Option<()> {
        if ctx.hw_device_ctx.is_null() || !ctx.hw_frames_ctx.is_null() {
            return None;
        }
        let mut slot = self.0.try_lock().ok()?;
        let mut request = Frames::default();
        // SAFETY: this live H.264 context is negotiating GPU.1 on its own
        // device. The out pointer starts null and is released on every exit.
        let rc = unsafe {
            av::avcodec_get_hw_frames_parameters(ctx, ctx.hw_device_ctx, GPU.1, request.0.get_mut())
        };
        if rc < 0 {
            return None;
        }
        let raw = *request.0.get_mut();
        // SAFETY: the successful call returned a new uninitialized frame
        // context owned by request, accessed exclusively until initialization.
        let spec = unsafe {
            let data = raw.as_ref()?.data.cast::<av::AVHWFramesContext>();
            if !data.is_aligned() {
                return None;
            }
            data.as_mut()?
        };
        let layout = Layout::required(spec)?;
        let reuse = slot.initialized.as_ref().map(|(key, _)| *key) == Some(layout);
        if !reuse {
            // Release our old slot first. Any outstanding AVFrames retain
            // their original context until their own references are released.
            slot.initialized = None;
            // SAFETY: raw is the uniquely owned request configured above.
            if unsafe { av::av_hwframe_ctx_init(raw) } < 0 {
                return None;
            }
            // SAFETY: init succeeded. The reference remains live until
            // moved into the slot. Reject a driver-specific pool clamp.
            let array = unsafe { (*raw).data.cast::<av::AVHWFramesContext>() };
            // SAFETY: the initialized frame context lives in this reference.
            let actual = unsafe { (*array).initial_pool_size };
            if actual != layout.surfaces {
                return None;
            }
            slot.initialized = Some((layout, request));
            slot.created += 1;
        }
        let (_, cached) = slot.initialized.as_mut()?;
        // SAFETY: the slot retains its own live reference under the lock.
        // On success libavcodec takes the new reference, otherwise null
        // delegates allocation to the existing device as before.
        ctx.hw_frames_ctx = unsafe { av::av_buffer_ref(*cached.0.get_mut()) };
        if ctx.hw_frames_ctx.is_null() {
            return None;
        }
        slot.reused += usize::from(reuse);
        Some(())
    }

    fn release(&self) {
        if let Ok(mut slot) = self.0.lock() {
            slot.initialized = None;
        }
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        if let Ok(slot) = self.0.get_mut() {
            tracing::info!(
                created = slot.created,
                reused = slot.reused,
                "MP4 D3D11 frame array"
            );
        }
    }
}

/// # Safety
/// Caller is the D3D11 format selector installed by Codec with an optional
/// retained `Arc<Cache>` in opaque. `FFmpeg` must still own the callback context.
// SAFETY: call only from the registered callback while the owning codec is live.
pub(super) unsafe fn select(ctx: *mut av::AVCodecContext, hardware: bool) {
    // SAFETY: the codec retains its Arc until after avcodec_free_context.
    // The only non-null opaque we install here points to that shared cache.
    unsafe {
        if let Some(ctx) = ctx.as_mut() {
            if let Some(cache) = ctx.opaque.cast::<Cache>().as_ref() {
                if hardware {
                    let _ = cache.prepare(ctx);
                } else {
                    cache.release();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    fn spec() -> av::AVHWFramesContext {
        // SAFETY: C frame context with null pointers, zero counts and valid
        // YUV420P enum values. No API consumes this synthetic layout.
        let mut frames: av::AVHWFramesContext = unsafe { std::mem::zeroed() };
        frames.format = GPU.1;
        frames.sw_format = av::AVPixelFormat::AV_PIX_FMT_NV12;
        frames.width = 1280;
        frames.height = 720;
        frames.initial_pool_size = 17;
        frames.device_ctx = ptr::NonNull::dangling().as_ptr();
        frames
    }

    #[test]
    fn keeps_decoder_headroom_and_separates_layouts() {
        let first = Layout::required(&mut spec()).unwrap();
        assert_eq!(first.surfaces, 20);
        assert!(Layout::required(&mut spec()) == Some(first));
        let mut changed = spec();
        changed.height = 1088;
        assert!(Layout::required(&mut changed) != Some(first));
        changed = spec();
        changed.sw_format = av::AVPixelFormat::AV_PIX_FMT_P010LE;
        assert!(Layout::required(&mut changed) != Some(first));
        changed = spec();
        changed.initial_pool_size = 18;
        assert!(Layout::required(&mut changed) != Some(first));
    }

    #[test]
    fn invalid_or_dynamic_requests_use_normal_negotiation() {
        for count in [-1, 0, 62, i32::MAX] {
            let mut s = spec();
            s.initial_pool_size = count;
            assert!(Layout::required(&mut s).is_none());
        }
        let mut s = spec();
        s.device_ctx = ptr::null_mut();
        assert!(Layout::required(&mut s).is_none());
    }
}
