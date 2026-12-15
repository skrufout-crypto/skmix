//! Private AVIO for exclusive Rust file handles and MPEG-TS over libsrt.
use std::{
    ffi::c_void,
    fs::File,
    io::{Seek, SeekFrom, Write},
    ptr, slice,
};

#[cfg(feature = "srt")]
use crate::ffi::srt::SrtSocket;
use ffmpeg_sys_next as av;
use skmix_core::MediaError;

pub(super) enum Sink {
    File(File),
    #[cfg(feature = "srt")]
    Srt(SrtSocket),
}

impl Sink {
    fn write(&mut self, data: &[u8]) -> Result<(), MediaError> {
        match self {
            Self::File(file) => file.write_all(data).map_err(Into::into),
            #[cfg(feature = "srt")]
            Self::Srt(socket) => {
                if data.len() % 188 != 0 {
                    return Err(MediaError::UnsupportedFormat);
                }
                for chunk in data.chunks(1316) {
                    socket.send(chunk)?;
                }
                Ok(())
            }
        }
    }
}

// FFmpeg 6's write callback accepts a mutable buffer. FFmpeg 7+ uses const.
// The bindings select the exact signature at compile time, without an ABI cast.
trait WriteCallback {
    fn callback() -> Self;
}

impl WriteCallback for unsafe extern "C" fn(*mut c_void, *mut u8, i32) -> i32 {
    fn callback() -> Self {
        extern "C" fn write(opaque: *mut c_void, data: *mut u8, size: i32) -> i32 {
            write_packet(opaque, data, size)
        }
        write
    }
}

impl WriteCallback for unsafe extern "C" fn(*mut c_void, *const u8, i32) -> i32 {
    fn callback() -> Self {
        write_packet
    }
}

extern "C" fn write_packet(opaque: *mut c_void, data: *const u8, size: i32) -> i32 {
    if size <= 0 || data.is_null() || opaque.is_null() {
        return av::AVERROR(libc::EINVAL);
    }
    // SAFETY: AVIO supplies size initialized bytes. Its opaque pointer refers to
    // the unique boxed sink, accessed synchronously on the mux thread only.
    let result = unsafe {
        let sink = &mut *opaque.cast::<Sink>();
        sink.write(slice::from_raw_parts(data, size.unsigned_abs() as usize))
    };
    if result.is_ok() {
        size
    } else {
        av::AVERROR(libc::EIO)
    }
}

extern "C" fn seek(opaque: *mut c_void, offset: i64, whence: i32) -> i64 {
    let error = i64::from(av::AVERROR(libc::EIO));
    if opaque.is_null() {
        return error;
    }
    // SAFETY: The seek callback is installed only for a live boxed File sink.
    // No other thread or Rust borrow accesses it during this call.
    let position = match unsafe { &mut *opaque.cast::<Sink>() } {
        Sink::File(file) => match whence & !av::AVSEEK_FORCE {
            av::AVSEEK_SIZE => file.metadata().map(|m| m.len()),
            libc::SEEK_SET if offset >= 0 => file.seek(SeekFrom::Start(offset.unsigned_abs())),
            libc::SEEK_CUR => file.seek(SeekFrom::Current(offset)),
            libc::SEEK_END => file.seek(SeekFrom::End(offset)),
            _ => return error,
        },
        #[cfg(feature = "srt")]
        Sink::Srt(_) => return error,
    };
    position
        .ok()
        .and_then(|n| i64::try_from(n).ok())
        .unwrap_or(error)
}

pub(super) struct Avio {
    pub(super) ctx: *mut av::AVIOContext,
    sink: *mut Sink,
}

impl Avio {
    pub(super) fn new(sink: Sink) -> Result<Self, MediaError> {
        let seekable = matches!(sink, Sink::File(_));
        // A 25 Mb/s one-second Matroska cluster fits into one sequential OS
        // write on removable drives. FFmpeg flushes every complete cluster.
        let size: i32 = if seekable { 4 * 1024 * 1024 } else { 1316 };
        // SAFETY: AVIO gets av_malloc memory and a stable opaque pointer. The
        // successful context owns neither the sink nor the current buffer.
        // Both failure paths release every allocation made so far.
        unsafe {
            let buffer = av::av_malloc(size.unsigned_abs() as usize);
            if buffer.is_null() {
                return Err(MediaError::PoolExhausted);
            }
            let sink = Box::into_raw(Box::new(sink));
            let ctx = av::avio_alloc_context(
                buffer.cast(),
                size,
                1,
                sink.cast(),
                None,
                Some(WriteCallback::callback()),
                if seekable { Some(seek) } else { None },
            );
            if ctx.is_null() {
                drop(Box::from_raw(sink));
                av::av_free(buffer);
                return Err(MediaError::PoolExhausted);
            }
            Ok(Self { ctx, sink })
        }
    }

    pub(super) fn sink(&mut self) -> &mut Sink {
        // SAFETY: The box remains alive until Drop. Exclusive access to the
        // enclosing muxer prevents a callback during this borrow.
        unsafe { &mut *self.sink }
    }
}

impl Drop for Avio {
    fn drop(&mut self) {
        // SAFETY: The format context is already gone. Release the current AVIO
        // buffer before its context and reclaim exactly the original box.
        unsafe {
            av::av_free((*self.ctx).buffer.cast());
            (*self.ctx).buffer = ptr::null_mut();
            av::avio_context_free(&raw mut self.ctx);
            drop(Box::from_raw(self.sink));
        }
    }
}
