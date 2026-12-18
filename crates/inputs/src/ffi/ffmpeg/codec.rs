use std::{
    ffi::CStr,
    ptr,
    sync::{atomic::AtomicPtr, Mutex, PoisonError},
};

use skmix_core::MediaError;

use super::{av, check, Frame, Packet, Time};

#[cfg(windows)]
mod frames;

#[cfg(windows)]
extern "C" fn select_loop_format(
    ctx: *mut av::AVCodecContext,
    formats: *const av::AVPixelFormat,
) -> av::AVPixelFormat {
    let choice = select_format(ctx, formats);
    // SAFETY: installed only on a live Windows MP4 codec retaining a
    // frames::Cache. Allocate only when D3D11 occurs in the offer list.
    unsafe { frames::select(ctx, choice == GPU.1) };
    choice
}

type Pix = av::AVPixelFormat;
type Device = av::AVHWDeviceType;

#[cfg(windows)]
const GPU: (Device, Pix) = (Device::AV_HWDEVICE_TYPE_D3D11VA, Pix::AV_PIX_FMT_D3D11);
#[cfg(not(windows))]
const GPU: (Device, Pix) = (Device::AV_HWDEVICE_TYPE_VAAPI, Pix::AV_PIX_FMT_VAAPI);

extern "C" fn select_format(_: *mut av::AVCodecContext, mut formats: *const Pix) -> Pix {
    let mut software = Pix::AV_PIX_FMT_NONE;
    // SAFETY: libavcodec supplies a read-only list terminated by AV_PIX_FMT_NONE
    // during the callback. No pointers escape and no mutable state is shared.
    unsafe {
        while *formats != Pix::AV_PIX_FMT_NONE {
            if *formats == GPU.1 {
                return GPU.1;
            }
            if matches!(
                *formats,
                Pix::AV_PIX_FMT_NV12 | Pix::AV_PIX_FMT_YUV420P | Pix::AV_PIX_FMT_YUVJ420P
            ) {
                software = *formats;
            }
            formats = formats.add(1);
        }
    }
    software
}

// Only the reference-counted hardware device is shared. Every access to
// the cache entry is protected by the same lock, including the final unref.
struct Cache {
    sessions: usize,
    device: AtomicPtr<av::AVBufferRef>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    sessions: 0,
    device: AtomicPtr::new(ptr::null_mut()),
});

/// Retain the lazily created `FFmpeg` hardware device across input swaps.
/// Software-only sessions do not allocate a device.
#[derive(Default)]
pub struct DecodeSession {
    retained: bool,
}

impl DecodeSession {
    #[must_use]
    pub fn retain() -> Self {
        CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions += 1;
        Self { retained: true }
    }
}

impl Drop for DecodeSession {
    fn drop(&mut self) {
        if self.retained {
            let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
            cache.sessions -= 1;
            if cache.sessions == 0 {
                // SAFETY: The lock gives exclusive access to this reference.
                // All remaining workers hold independent AVBufferRefs.
                unsafe { av::av_buffer_unref(cache.device.get_mut()) };
            }
        }
    }
}

/// One device reference for a channel worker. Each codec owns its own
/// reference, decode surfaces and frame pools, even on a reconnect.
pub(crate) struct DecodeDevice(*mut av::AVBufferRef);

impl Default for DecodeDevice {
    fn default() -> Self {
        Self(ptr::null_mut())
    }
}

impl DecodeDevice {
    fn prepare(&mut self) -> Result<(), MediaError> {
        if !self.0.is_null() {
            return Ok(());
        }
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = cache.sessions > 0;
        let root = cache.device.get_mut();
        // SAFETY: Only this function creates the root, while holding the
        // cache lock. The decoder always takes a separate counted reference.
        // Standalone users acquire a private reference without caching it.
        unsafe {
            if root.is_null() {
                let dst = if shared { &mut *root } else { &mut self.0 };
                check(
                    av::av_hwdevice_ctx_create(dst, GPU.0, ptr::null(), ptr::null_mut(), 0),
                    "open hardware decoder",
                )
                .map_err(|_| MediaError::DeviceUnavailable)?;
            }
            if shared {
                self.0 = av::av_buffer_ref(*root);
            }
        }
        if self.0.is_null() {
            return Err(MediaError::DeviceUnavailable);
        }
        Ok(())
    }
}

impl Drop for DecodeDevice {
    fn drop(&mut self) {
        // SAFETY: Null or the unique reference obtained from device creation.
        // Each live decoder retained an independent reference using av_buffer_ref.
        unsafe { av::av_buffer_unref(&raw mut self.0) };
    }
}

pub(super) struct Codec {
    ctx: *mut av::AVCodecContext,
    pub index: i32,
    pub base: Time,
    pub rate: Time,
    pub matrix: av::AVColorSpace,
    pub range: av::AVColorRange,
    pub gpu: bool,
    // Drop the array after avcodec_free_context has joined every worker.
    #[cfg(windows)]
    loop_frames: Option<std::sync::Arc<frames::Cache>>,
}

impl Codec {
    pub(super) fn open(
        stream: &av::AVStream,
        device: Option<&mut DecodeDevice>,
        is_mp4: bool,
    ) -> Result<Self, MediaError> {
        // SAFETY: The stream borrows the live probed demuxer. FFmpeg owns and
        // initializes its codec parameters until the next demuxer mutation.
        let parameters = unsafe { &*stream.codecpar };
        let id = parameters.codec_id;
        // SAFETY: avcodec_get_name returns a static terminated name for this ID.
        let name = unsafe { CStr::from_ptr(av::avcodec_get_name(id)) };
        let supported = match parameters.codec_type {
            av::AVMediaType::AVMEDIA_TYPE_VIDEO => id == av::AVCodecID::AV_CODEC_ID_H264,
            av::AVMediaType::AVMEDIA_TYPE_AUDIO => {
                id == av::AVCodecID::AV_CODEC_ID_AAC || name.to_bytes().starts_with(b"pcm_")
            }
            _ => false,
        };
        if !supported || stream.time_base.num <= 0 || stream.time_base.den <= 0 {
            return Err(MediaError::UnsupportedFormat);
        }
        // SAFETY: Returns a static decoder descriptor, checked before use.
        let decoder = unsafe { av::avcodec_find_decoder(id) };
        if decoder.is_null() {
            return Err(MediaError::UnsupportedFormat);
        }
        // SAFETY: Valid descriptor. The returned context is uniquely owned by Codec.
        let ctx = unsafe { av::avcodec_alloc_context3(decoder) };
        if ctx.is_null() {
            return Err(MediaError::Fatal("could not allocate decoder".into()));
        }
        #[cfg(not(windows))]
        let _ = is_mp4;
        let codec = Self {
            ctx,
            index: stream.index,
            base: stream.time_base,
            rate: [stream.avg_frame_rate, stream.r_frame_rate]
                .into_iter()
                .find(|rate| rate.num > 0 && rate.den > 0)
                .unwrap_or(Time { num: 25, den: 1 }),
            matrix: parameters.color_space,
            range: parameters.color_range,
            gpu: device.is_some(),
            #[cfg(windows)]
            loop_frames: (is_mp4 && device.is_some()).then(std::sync::Arc::default),
        };
        // SAFETY: New context, live parameters. The copy owns all extradata.
        // The channel retains the original device. Its live reference is
        // cloned for ctx, which frees the clone even if open fails. Only
        // native decoder workers call the selector. The optional loop cache
        // is stable and retained through codec teardown.
        let result = unsafe {
            check(
                av::avcodec_parameters_to_context(ctx, parameters),
                "copy codec parameters",
            )?;
            (*ctx).pkt_timebase = stream.time_base;
            (*ctx).thread_count = 2;
            (*ctx).thread_type = av::FF_THREAD_SLICE;
            if let Some(device) = device {
                device.prepare()?;
                (*ctx).hw_device_ctx = av::av_buffer_ref(device.0);
                if (*ctx).hw_device_ctx.is_null() {
                    return Err(MediaError::DeviceUnavailable);
                }
                (*ctx).get_format = Some(select_format);
                #[cfg(windows)]
                if let Some(cache) = &codec.loop_frames {
                    if (*ctx).opaque.is_null() {
                        (*ctx).opaque = std::sync::Arc::as_ptr(cache).cast_mut().cast();
                        (*ctx).get_format = Some(select_loop_format);
                    }
                }
            }
            av::avcodec_open2(ctx, decoder, ptr::null_mut())
        };
        check(result, "open codec")?;
        Ok(codec)
    }

    pub(super) fn sample_format(&self) -> av::AVSampleFormat {
        // SAFETY: The initialized decoder remains live on this worker.
        unsafe { (*self.ctx).sample_fmt }
    }

    pub(super) fn use_bitstream_rate(&mut self) {
        // SAFETY: Called after receiving a frame, on the owning worker. The
        // H.264 decoder has parsed the sequence header and its VUI timing.
        let rate = unsafe { (*self.ctx).framerate };
        if rate.num > 0 && rate.den > 0 {
            self.rate = rate;
        }
    }

    fn status(&self, rc: i32, operation: &str) -> Result<(), MediaError> {
        if rc == av::AVERROR_INVALIDDATA {
            return Err(MediaError::SignalLost);
        }
        if self.gpu && rc < 0 {
            return Err(MediaError::DeviceUnavailable);
        }
        check(rc, operation)
    }

    pub(super) fn send(&mut self, packet: Option<&Packet>) -> Result<(), MediaError> {
        let input = packet.map_or(ptr::null(), |p| p.0.cast_const());
        // SAFETY: The current packet stays live until send returns. Null is
        // the decoder drain request. The decoder takes any references it needs.
        let rc = unsafe { av::avcodec_send_packet(self.ctx, input) };
        self.status(rc, "send packet")
    }

    pub(super) fn receive(&mut self, frame: &mut Frame) -> Result<bool, MediaError> {
        // SAFETY: This worker exclusively owns the decoder and output frame.
        // receive_frame drops any previous frame reference before filling it.
        let rc = unsafe { av::avcodec_receive_frame(self.ctx, frame.0) };
        if rc == av::AVERROR(libc::EAGAIN) || rc == av::AVERROR_EOF {
            return Ok(false);
        }
        self.status(rc, "receive frame")?;
        Ok(true)
    }

    pub(super) fn flush(&mut self) {
        // SAFETY: No outstanding send/receive call on this live decoder.
        unsafe { av::avcodec_flush_buffers(self.ctx) };
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: Codec uniquely owns ctx and its optional hardware device.
        unsafe { av::avcodec_free_context(&raw mut self.ctx) };
    }
}

pub(super) fn hardware(frame: &Frame) -> bool {
    frame.data().format == GPU.1 as i32
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    allocation: (i32, i32),
    visible: (i32, i32),
    software: i32,
}
pub(super) struct Download {
    frame: Frame,
    layout: Option<Layout>,
}
impl Download {
    pub(super) fn new() -> Result<Self, MediaError> {
        Ok(Self {
            frame: Frame::new()?,
            layout: None,
        })
    }

    // FFmpeg exposes AVHWFramesContext through an AVBufferRef typed as a byte array.
    #[allow(clippy::cast_ptr_alignment)]
    pub(super) fn copy(&mut self, source: &Frame) -> Result<&av::AVFrame, MediaError> {
        let surface = source.data();
        // SAFETY: for a received HW frame the reference is kept alive by source. FFmpeg
        // defines the referent as AVHWFramesContext. Read only the layout, never store its address.
        let ctx = unsafe {
            surface.hw_frames_ctx.as_ref().and_then(|r| {
                let pointer = r.data.cast::<av::AVHWFramesContext>();
                if pointer.is_aligned() {
                    pointer.as_ref()
                } else {
                    None
                }
            })
        }
        .ok_or(MediaError::DeviceUnavailable)?;
        let current = Layout {
            allocation: (ctx.width, ctx.height),
            visible: (surface.width, surface.height),
            software: ctx.sw_format as i32,
        };
        let destination = self.frame.0;
        // SAFETY: only this decoder uses the destination. Reuse an FFmpeg-allocated frame
        // only if both the padded and visible dimensions and format match and it is writable.
        // On changes the library selects the transfer format and owns the new allocation.
        let status = unsafe {
            if self.layout != Some(current) || av::av_frame_is_writable(destination) != 1 {
                av::av_frame_unref(destination);
            }
            av::av_hwframe_transfer_data(destination, source.0, 0)
        };
        if status < 0 {
            self.layout = None;
            return Err(MediaError::DeviceUnavailable);
        }
        self.layout = Some(current);
        Ok(self.frame.data())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_only_offered_formats_and_falls_back_to_planar_video() {
        let end = Pix::AV_PIX_FMT_NONE;
        let sw = Pix::AV_PIX_FMT_YUV420P;
        for (offered, expected) in [
            ([sw, GPU.1, end], GPU.1),
            ([sw, end, end], sw),
            ([Pix::AV_PIX_FMT_RGB24, end, end], end),
        ] {
            assert_eq!(select_format(ptr::null_mut(), offered.as_ptr()), expected);
        }
    }
}
