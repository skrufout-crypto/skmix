//! Bridge complete SRT messages to an unseekable MPEG-TS byte stream.

use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use ffmpeg_sys_next as av;
use skmix_core::MediaError;

use super::{SrtSocket, SrtStats};

// A publisher can wait for an IDR before emitting the first TS packet.
// Cover a one-second GOP plus the negotiated playout delay, within the
// existing demux probe deadline. Stop is still checked after each socket poll.
const FIRST_PAYLOAD_TIMEOUT: Duration = Duration::from_millis(1500);
const IDLE_TIMEOUT: Duration = Duration::from_millis(400);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

struct Reader {
    socket: SrtSocket,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<SrtStats>>,
    last_sample: Instant,
    retransmitted: u64,
    // Live SRT payloads are at most 1456 bytes. FFmpeg may ask for fewer
    // than a message, so keep its remaining bytes until the next callback.
    message: [u8; 2048],
    offset: usize,
    end: usize,
    terminal: Option<i32>,
}

impl Reader {
    fn fill(&mut self) -> Result<(), i32> {
        let started = Instant::now();
        // end is zero only before the first nonempty datagram. Consuming a
        // message advances offset without clearing end.
        let timeout = if self.end == 0 {
            FIRST_PAYLOAD_TIMEOUT
        } else {
            IDLE_TIMEOUT
        };
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(av::AVERROR_EXIT);
            }
            if self.offset < self.end {
                return Ok(());
            }
            match self.socket.receive(&mut self.message) {
                Ok(n) => {
                    self.offset = 0;
                    self.end = n;
                    if self.last_sample.elapsed() >= SAMPLE_INTERVAL {
                        // Native sampling resets pktRcvRetrans. Preserve the running
                        // total even if a concurrent reader owns the snapshot.
                        if let Some(sample) = self.socket.stats(self.retransmitted) {
                            self.retransmitted = sample.retransmitted_total;
                            if let Ok(mut stats) = self.stats.try_lock() {
                                *stats = sample;
                                self.last_sample = Instant::now();
                            }
                        }
                    }
                    return Ok(());
                }
                Err(MediaError::Timeout) if started.elapsed() < timeout => {}
                Err(MediaError::Timeout) => return Err(av::AVERROR(libc::ETIMEDOUT)),
                Err(_) => return Err(av::AVERROR_EOF),
            }
        }
    }
}

extern "C" fn read_packet(opaque: *mut c_void, dst: *mut u8, size: i32) -> i32 {
    if size <= 0 || dst.is_null() || opaque.is_null() {
        return av::AVERROR(libc::EINVAL);
    }
    // SAFETY: Avio retains the boxed reader at a stable address. The
    // MPEG-TS demuxer reads synchronously on the channel's sole decoder
    // thread. No other access to this reader exists during the callback.
    let reader = unsafe { &mut *opaque.cast::<Reader>() };
    // The demuxer can ask for more data several times after an I/O failure,
    // especially during probing. Once a connection fails it is never reused.
    if let Some(code) = reader.terminal {
        return code;
    }
    if let Err(code) = reader.fill() {
        reader.terminal = Some(code);
        return code;
    }
    let count = (reader.end - reader.offset).min(usize::try_from(size).unwrap_or_default());
    // SAFETY: FFmpeg provides size writable bytes distinct from our message.
    // fill verifies the received length and offset advances only by the
    // copied amount. Neither pointer escapes the callback.
    unsafe {
        std::ptr::copy_nonoverlapping(reader.message.as_ptr().add(reader.offset), dst, count);
    }
    reader.offset += count;
    i32::try_from(count).unwrap_or(av::AVERROR(libc::EINVAL))
}

pub(in crate::ffi) struct Avio {
    ctx: *mut av::AVIOContext,
    reader: *mut Reader,
    format: *const av::AVInputFormat,
}

impl Avio {
    pub(in crate::ffi) fn new(
        socket: SrtSocket,
        stop: Arc<AtomicBool>,
        stats: Arc<Mutex<SrtStats>>,
    ) -> Result<Self, MediaError> {
        const BUFFER: i32 = 32_768;
        // SAFETY: This static descriptor belongs to the loaded libavformat.
        let format = unsafe { av::av_find_input_format(c"mpegts".as_ptr()) };
        if format.is_null() {
            return Err(MediaError::UnsupportedFormat);
        }
        let reader = Box::new(Reader {
            socket,
            stop,
            stats,
            last_sample: Instant::now(),
            retransmitted: 0,
            message: [0; 2048],
            offset: 0,
            end: 0,
            terminal: None,
        });
        // SAFETY: The buffer is allocated by av_malloc for exactly BUFFER
        // bytes. The boxed opaque reader is retained at the same address
        // through avio_context_free. No seek/write callbacks are installed.
        let (ctx, reader) = unsafe {
            let buffer = av::av_malloc(BUFFER.unsigned_abs() as usize);
            if buffer.is_null() {
                return Err(MediaError::Fatal(
                    "could not allocate SRT AVIO buffer".into(),
                ));
            }
            let reader = Box::into_raw(reader);
            let ctx = av::avio_alloc_context(
                buffer.cast(),
                BUFFER,
                0,
                reader.cast(),
                Some(read_packet),
                None,
                None,
            );
            if ctx.is_null() {
                av::av_free(buffer);
                drop(Box::from_raw(reader));
                return Err(MediaError::Fatal(
                    "could not allocate SRT AVIO context".into(),
                ));
            }
            (ctx, reader)
        };
        Ok(Self {
            ctx,
            reader,
            format,
        })
    }

    pub(in crate::ffi) fn attach(
        &mut self,
        input: &mut av::AVFormatContext,
    ) -> *const av::AVInputFormat {
        input.pb = self.ctx;
        input.flags |= av::AVFMT_FLAG_CUSTOM_IO;
        self.format
    }
}

impl Drop for Avio {
    fn drop(&mut self) {
        // SAFETY: Demux closes the AVFormatContext first. Custom IO remains
        // caller-owned. Free the current (possibly replaced) buffer and the
        // context exactly once, then recover the reader and close its socket.
        unsafe {
            av::av_free((*self.ctx).buffer.cast());
            av::avio_context_free(&raw mut self.ctx);
            drop(Box::from_raw(self.reader));
        }
    }
}
