//! All callback state survives the final `avformat_close_input` call.

use std::{
    ffi::{c_void, CStr, CString},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use skmix_core::MediaError;

use super::{av, check, rescale, Packet, Time, TICKS};

struct Interrupt {
    stop: Arc<AtomicBool>,
    epoch: Instant,
    deadline_us: AtomicU64,
    timeout_us: u64,
}

impl Interrupt {
    fn now_us(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn arm(&self) -> Result<(), MediaError> {
        if self.stop.load(Ordering::Acquire) {
            return Err(MediaError::Disconnected);
        }
        self.deadline_us.store(
            self.now_us().saturating_add(self.timeout_us),
            Ordering::Release,
        );
        Ok(())
    }

    fn expired(&self) -> bool {
        self.now_us() >= self.deadline_us.load(Ordering::Acquire)
    }
}

extern "C" fn interrupt(opaque: *mut c_void) -> i32 {
    // SAFETY: Demux keeps the Arc's allocation alive through close, including
    // protocol worker teardown. Only atomic fields are updated concurrently.
    let state = unsafe { &*opaque.cast::<Interrupt>() };
    i32::from(state.stop.load(Ordering::Acquire) || state.expired())
}

struct Options(*mut av::AVDictionary);

impl Options {
    fn set(&mut self, key: &CStr, value: &CStr) -> Result<(), MediaError> {
        // SAFETY: Both strings are terminated. Flags 0 make the dictionary
        // own copies. Its sole owner may have its pointer replaced.
        let rc = unsafe { av::av_dict_set(&raw mut self.0, key.as_ptr(), value.as_ptr(), 0) };
        check(rc, "set demuxer option")
    }

    fn new(url: &str, mp4: bool, timeout_us: u64) -> Result<Self, MediaError> {
        let mut options = Self(ptr::null_mut());
        let network = ["tcp://", "udp://", "rtsp://", "http://", "https://"]
            .iter()
            .any(|scheme| url.starts_with(scheme));
        if mp4 && network {
            return Err(MediaError::UnsupportedFormat);
        }
        let formats: &CStr = if mp4 { c"mov,mp4" } else { c"h264,mpegts,rtsp" };
        options.set(c"format_whitelist", formats)?;
        if network {
            options.set(c"protocol_whitelist", c"tcp,udp,rtp,rtsp,http,https,tls")?;
            let timeout =
                CString::new(timeout_us.to_string()).map_err(|_| MediaError::SizeOverflow)?;
            options.set(c"rw_timeout", &timeout)?;
            options.set(c"probesize", c"262144")?;
            options.set(c"analyzeduration", c"150000")?;
            options.set(c"fpsprobesize", c"3")?;
            if url.starts_with("rtsp://") {
                options.set(c"rtsp_transport", c"tcp")?;
                options.set(c"timeout", &timeout)?;
            }
        } else {
            options.set(c"protocol_whitelist", c"file")?;
        }
        Ok(options)
    }
}

impl Drop for Options {
    fn drop(&mut self) {
        // SAFETY: Only unconsumed options remain. A null dictionary is valid.
        unsafe { av::av_dict_free(&raw mut self.0) };
    }
}

pub(super) struct Demux {
    ctx: *mut av::AVFormatContext,
    callback: Arc<Interrupt>,
    mp4: bool,
    #[cfg(feature = "srt")]
    avio: Option<crate::ffi::srt::Avio>,
}

impl Demux {
    pub(super) fn open(
        url: &str,
        mp4: bool,
        timeout: Duration,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let timeout_us =
            u64::try_from(timeout.as_micros()).map_err(|_| MediaError::SizeOverflow)?;
        let options = Options::new(url, mp4, timeout_us)?;
        Self::open_input(
            url,
            mp4,
            timeout_us,
            stop,
            options,
            #[cfg(feature = "srt")]
            None,
        )
    }

    #[cfg(feature = "srt")]
    pub(super) fn open_srt(
        avio: crate::ffi::srt::Avio,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let mut options = Options(ptr::null_mut());
        options.set(c"format_whitelist", c"mpegts")?;
        options.set(c"probesize", c"262144")?;
        options.set(c"analyzeduration", c"150000")?;
        options.set(c"fpsprobesize", c"3")?;
        Self::open_input("stream.ts", false, 1_500_000, stop, options, Some(avio))
    }

    fn open_input(
        url: &str,
        mp4: bool,
        timeout_us: u64,
        stop: Arc<AtomicBool>,
        mut options: Options,
        #[cfg(feature = "srt")] avio: Option<crate::ffi::srt::Avio>,
    ) -> Result<Self, MediaError> {
        static INIT: OnceLock<i32> = OnceLock::new();
        // SAFETY: Serialized process-wide init, before any adapter invokes
        // libavformat. The native logger could otherwise print credentials.
        let code = INIT.get_or_init(|| unsafe {
            av::av_log_set_level(av::AV_LOG_QUIET);
            av::avformat_network_init()
        });
        check(*code, "initialize network")?;
        let url =
            CString::new(url).map_err(|_| MediaError::InvalidConfig("NUL in source".into()))?;
        let callback = Arc::new(Interrupt {
            stop,
            epoch: Instant::now(),
            deadline_us: AtomicU64::new(0),
            timeout_us,
        });
        callback.arm()?;
        // SAFETY: No parameters. AVFormatContext is exclusively owned by Demux.
        let ctx = unsafe { av::avformat_alloc_context() };
        if ctx.is_null() {
            return Err(MediaError::Fatal("could not allocate demuxer".into()));
        }
        let mut input = Self {
            ctx,
            callback,
            mp4,
            #[cfg(feature = "srt")]
            avio,
        };
        // SAFETY: ctx is uniquely owned and live. The callback points into an
        // Arc allocation retained on success or error. open_input replaces
        // the context pointer with null on failure and consumes used options.
        // Optional custom IO is owned by input until after native close.
        let rc = unsafe {
            (*input.ctx).interrupt_callback = av::AVIOInterruptCB {
                callback: Some(interrupt),
                opaque: Arc::as_ptr(&input.callback).cast_mut().cast(),
            };
            let format = ptr::null();
            #[cfg(feature = "srt")]
            let format = input
                .avio
                .as_mut()
                .map_or(format, |io| io.attach(&mut *input.ctx));
            av::avformat_open_input(&raw mut input.ctx, url.as_ptr(), format, &raw mut options.0)
        };
        input.io_result(rc, "open input")?;
        input.callback.arm()?;
        // SAFETY: open_input succeeded. The stream tables are built under
        // exclusive access on the decoder thread. No per-codec options array.
        let rc = unsafe { av::avformat_find_stream_info(input.ctx, ptr::null_mut()) };
        input.io_result(rc, "probe input")?;
        Ok(input)
    }

    fn io_result(&self, rc: i32, operation: &str) -> Result<(), MediaError> {
        if self.stopped() {
            return Err(MediaError::Disconnected);
        }
        if self.callback.expired() || rc == av::AVERROR(libc::ETIMEDOUT) {
            return Err(MediaError::Timeout);
        }
        if !self.mp4 && rc < 0 {
            return Err(MediaError::Network(format!(
                "FFmpeg {operation} failed ({rc})"
            )));
        }
        check(rc, operation)
    }

    pub(super) fn stopped(&self) -> bool {
        self.callback.stop.load(Ordering::Acquire)
    }

    pub(super) fn stream(&self, kind: av::AVMediaType) -> Option<&av::AVStream> {
        // SAFETY: Only called after probing. FFmpeg selects a valid entry of
        // its stream table. The returned borrow cannot outlive this demuxer
        // or overlap a read/seek that may invalidate the entries.
        unsafe {
            let index = av::av_find_best_stream(self.ctx, kind, -1, -1, ptr::null_mut(), 0);
            let index = usize::try_from(index).ok()?;
            let stream = *(*self.ctx).streams.add(index);
            stream.as_ref()
        }
    }

    pub(super) fn origin(&self) -> Option<i64> {
        // SAFETY: ctx remains open and no concurrent read or seek is possible.
        let start = unsafe { (*self.ctx).start_time };
        (start != av::AV_NOPTS_VALUE).then(|| rescale(start, av::AV_TIME_BASE_Q, TICKS))
    }

    pub(super) fn duration(&self) -> Option<i64> {
        // SAFETY: Same thread, open context owned by self.
        let duration = unsafe { (*self.ctx).duration };
        (duration > 0).then(|| rescale(duration, av::AV_TIME_BASE_Q, TICKS))
    }

    pub(super) fn read(&mut self, packet: &mut Packet) -> Result<bool, MediaError> {
        self.callback.arm()?;
        loop {
            // SAFETY: Packet is a unique allocated object. Unref any previous
            // payload before passing the empty packet to the open demuxer.
            let rc = unsafe {
                av::av_packet_unref(packet.0);
                av::av_read_frame(self.ctx, packet.0)
            };
            if rc == av::AVERROR_EOF {
                return Ok(false);
            }
            if rc != av::AVERROR(libc::EAGAIN) || self.stopped() || self.callback.expired() {
                self.io_result(rc, "read packet")?;
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn rewind(&mut self, video: i32, time_base: Time) -> Result<(), MediaError> {
        self.callback.arm()?;
        let start = rescale(self.origin().unwrap_or(0), TICKS, time_base);
        // SAFETY: The decoder's original video index and time base belong to
        // this open file. Only the decoder thread owns and seeks its context.
        let rc = unsafe { av::av_seek_frame(self.ctx, video, start, av::AVSEEK_FLAG_BACKWARD) };
        self.io_result(rc, "seek to beginning")
    }
}

impl Drop for Demux {
    fn drop(&mut self) {
        // SAFETY: Unique owner. close_input tolerates null after a failed open.
        // The Arc backing the callback drops after all native I/O has stopped.
        unsafe { av::avformat_close_input(&raw mut self.ctx) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_expired_and_cancelled_operations_without_waiting() {
        let state = Interrupt {
            stop: Arc::new(AtomicBool::new(false)),
            epoch: Instant::now(),
            deadline_us: AtomicU64::new(0),
            timeout_us: 5_000_000,
        };
        let opaque = (&raw const state).cast_mut().cast();
        assert_eq!(interrupt(opaque), 1);
        state.arm().unwrap();
        assert_eq!(interrupt(opaque), 0);
        state.stop.store(true, Ordering::Release);
        assert_eq!(interrupt(opaque), 1);
        assert!(matches!(state.arm(), Err(MediaError::Disconnected)));
    }

    #[test]
    fn mp4_requires_a_local_source_and_rejects_embedded_nuls() {
        let open = |url| {
            Demux::open(
                url,
                true,
                Duration::from_secs(5),
                Arc::new(AtomicBool::new(false)),
            )
        };
        assert!(matches!(
            open("http://example.invalid/a.mp4"),
            Err(MediaError::UnsupportedFormat)
        ));
        assert!(matches!(
            open("test\0.mp4"),
            Err(MediaError::InvalidConfig(_))
        ));
    }
}
