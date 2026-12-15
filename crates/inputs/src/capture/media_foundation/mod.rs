//! An asynchronous MF source reader. Only copied bytes cross the callback
//! boundary. The reader, source, activation and WASAPI objects stay in one MTA.

mod audio;
mod devices;
#[cfg(test)]
mod tests;

use std::{
    ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc, OnceLock,
    },
    time::Instant,
};

use skmix_core::{ColorMatrix, ColorRange, FramePool, MediaError};
use windows::{
    core::{implement, Error, HRESULT},
    Win32::{
        Media::MediaFoundation::{
            IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEvent, IMFMediaSource,
            IMFMediaType, IMFSample, IMFSourceReader, IMFSourceReaderCallback,
            IMFSourceReaderCallback_Impl, MFCreateAttributes, MFCreateSourceReaderFromMediaSource,
            MFShutdown, MFStartup, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_YUY2,
            MFSTARTUP_FULL, MF_E_INVALIDMEDIATYPE, MF_E_INVALIDTYPE, MF_E_NO_MORE_TYPES,
            MF_E_TOPO_CODEC_NOT_FOUND, MF_E_UNSUPPORTED_FORMAT, MF_E_UNSUPPORTED_RATE,
            MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
            MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_READWRITE_DISABLE_CONVERTERS,
            MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
            MF_SOURCE_READERF_ERROR, MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED,
            MF_SOURCE_READER_ASYNC_CALLBACK, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
        },
        System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    },
};

use super::{
    matches_rate, CaptureConfig, CaptureDevice, CaptureFormat, Mode, Output, Sample, Session, POLL,
};

const VIDEO: u32 = u32::from_ne_bytes(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0.to_ne_bytes());

fn unavailable(error: Error) -> MediaError {
    tracing::debug!(code = HRESULT::from(error).0, "capture API failure");
    MediaError::DeviceUnavailable
}

// This guard owns one process-wide MF reference, not a COM interface. A
// camera stop releases every device object but need not stop the platform.
pub(super) struct Foundation;

impl Foundation {
    pub(super) fn new() -> Result<Self, MediaError> {
        // SAFETY: Initialization runs outside all MF work queues. The guard
        // is only created on success and balances this reference in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(unavailable)?;
        Ok(Self)
    }
}

impl Drop for Foundation {
    fn drop(&mut self) {
        let start = Instant::now();
        // SAFETY: All our active sources are closed and callbacks carry no
        // guard. This balances one successful startup outside the MF queues.
        unsafe {
            let _ = MFShutdown();
        }
        tracing::debug!(
            elapsed_us = start.elapsed().as_micros(),
            "MF platform shutdown"
        );
    }
}

struct Runtime;

impl Runtime {
    fn new() -> Result<Self, MediaError> {
        // SAFETY: Balanced COM initialization on this worker, including S_FALSE.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(unavailable)?;
        }
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let start = Instant::now();
        // SAFETY: Last field on the MTA worker. Never called by an MF callback.
        unsafe {
            CoUninitialize();
        }
        tracing::debug!(elapsed_us = start.elapsed().as_micros(), "COM release");
    }
}

fn attributes() -> Result<IMFAttributes, MediaError> {
    let mut store = None;
    // SAFETY: The initialized slot takes ownership of the returned interface.
    unsafe { MFCreateAttributes(&raw mut store, 2) }.map_err(unavailable)?;
    store.ok_or(MediaError::DeviceUnavailable)
}

pub(super) fn enumerate() -> Result<Vec<CaptureDevice>, MediaError> {
    // The calling UI may be an STA. Never attempt to change its apartment.
    std::thread::Builder::new()
        .name("capture-enumerate".into())
        .spawn(|| {
            let _runtime = Runtime::new()?;
            let _foundation = Foundation::new()?;
            let endpoints = audio::endpoints().unwrap_or_default();
            let mut result = Vec::new();
            for activation in devices::sources()? {
                if let Ok(device) = devices::describe(&activation, &endpoints) {
                    result.push(device);
                }
            }
            Ok(result)
        })?
        .join()
        .map_err(|_| MediaError::DeviceUnavailable)?
}

struct ActiveSource(IMFActivate);

impl Drop for ActiveSource {
    fn drop(&mut self) {
        let start = Instant::now();
        // SAFETY: We own this activation. Shutdown releases its cached source,
        // including failures part-way through constructing the reader.
        unsafe {
            let _ = self.0.ShutdownObject();
        }
        tracing::debug!(
            elapsed_us = start.elapsed().as_micros(),
            "MF activation shutdown"
        );
    }
}

type Message = Result<Option<Sample>, MediaError>;

#[implement(IMFSourceReaderCallback)]
struct Callback {
    tx: SyncSender<Message>,
    mode: Arc<OnceLock<Mode>>,
    pool: FramePool,
    failed: Arc<AtomicBool>,
}

impl Callback {
    fn message(&self, status: HRESULT, flags: u32, sample: Option<&IMFSample>) -> Message {
        let terminal = MF_SOURCE_READERF_ENDOFSTREAM.0
            | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0
            | MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0;
        if flags & MF_SOURCE_READERF_ERROR.0.unsigned_abs() != 0 {
            // MF forbids further reader calls, including Flush. Publish this
            // before sending the error, even if stop has closed the channel.
            self.failed.store(true, Ordering::Release);
            Err(MediaError::DeviceUnavailable)
        } else if status.is_err() || flags & terminal.unsigned_abs() != 0 {
            Err(MediaError::SignalLost)
        } else if let (Some(mode), Some(sample)) = (self.mode.get(), sample) {
            copy_sample(sample, *mode, &self.pool).map(Some)
        } else {
            Ok(None)
        }
    }
}

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _: u32,
        flags: u32,
        _: i64,
        sample: Option<&IMFSample>,
    ) -> windows_core::Result<()> {
        let result = self.message(status, flags, sample);
        // One outstanding request. A closed receiver means stop or reconnect.
        let _ = self.tx.try_send(result);
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> windows_core::Result<()> {
        Ok(())
    }
    fn OnEvent(&self, _: u32, _: Option<&IMFMediaEvent>) -> windows_core::Result<()> {
        Ok(())
    }
}

struct Locked(IMFMediaBuffer);

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: The only constructor follows a successful Lock. All byte
        // views are temporary and have ended before this buffer is unlocked.
        unsafe {
            let _ = self.0.Unlock();
        }
    }
}

fn copy_sample(sample: &IMFSample, mode: Mode, pool: &FramePool) -> Result<Sample, MediaError> {
    let mut data = ptr::null_mut();
    let mut used = 0;
    let mut capacity = 0;
    // SAFETY: The MF callback lends the sample. Convert retains the contiguous
    // buffer and Lock initializes all three outputs for this callback thread.
    let _locked = unsafe {
        let buffer = sample.ConvertToContiguousBuffer().map_err(unavailable)?;
        buffer
            .Lock(&raw mut data, Some(&raw mut capacity), Some(&raw mut used))
            .map_err(unavailable)?;
        Locked(buffer)
    };
    if data.is_null() || used == 0 || used > capacity {
        return Err(MediaError::SignalLost);
    }
    // SAFETY: Lock guarantees used readable bytes in this buffer. No pointer
    // escapes copy and the guard unlocks after it on every return path.
    let bytes = unsafe { slice::from_raw_parts(data, used as usize) };
    mode.copy(bytes, pool)
}

fn parse(config: &CaptureConfig, native: &IMFMediaType) -> Option<Mode> {
    // SAFETY: The owned native media type has initialized attributes. Only
    // known GUIDs are queried, with optional stride and color metadata.
    let (subtype, size, rate, stride, matrix, range) = unsafe {
        (
            native.GetGUID(&MF_MT_SUBTYPE).ok()?,
            native.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
            native.GetUINT64(&MF_MT_FRAME_RATE).ok()?,
            native.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or_default(),
            native.GetUINT32(&MF_MT_YUV_MATRIX).ok(),
            native.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok(),
        )
    };
    if size != (u64::from(config.width) << 32 | u64::from(config.height)) {
        return None;
    }
    let numerator = u32::try_from(rate >> 32).ok()?;
    let denominator = u32::try_from(rate & u64::from(u32::MAX)).ok()?;
    let fps = f64::from(numerator) / f64::from(denominator);
    if !matches_rate(config.fps, fps) {
        return None;
    }
    let transport = if subtype == MFVideoFormat_NV12 {
        CaptureFormat::Nv12
    } else if subtype == MFVideoFormat_YUY2 {
        CaptureFormat::Yuy2
    } else if subtype == MFVideoFormat_MJPG {
        CaptureFormat::Mjpeg
    } else {
        return None;
    };
    let mut mode = Mode::new(config, transport, fps, stride as usize);
    if matrix == Some(1) {
        mode.format.color_matrix = ColorMatrix::Bt709;
    }
    if matrix == Some(2) {
        mode.format.color_matrix = ColorMatrix::Bt601;
    }
    if range == Some(1) {
        mode.format.color_range = ColorRange::Full;
    }
    Some(mode)
}

fn unsupported_mode(code: HRESULT) -> bool {
    matches!(
        code,
        MF_E_INVALIDMEDIATYPE
            | MF_E_INVALIDTYPE
            | MF_E_TOPO_CODEC_NOT_FOUND
            | MF_E_UNSUPPORTED_FORMAT
            | MF_E_UNSUPPORTED_RATE
    )
}

fn negotiate(reader: &IMFSourceReader, config: &CaptureConfig) -> Result<Mode, MediaError> {
    let mut candidates = Vec::new();
    let mut available = Vec::new();
    for index in 0..1024 {
        // SAFETY: VIDEO identifies the first video stream. MF owns the native
        // list and returns an owned type or MF_E_NO_MORE_TYPES at its end.
        let native = match unsafe { reader.GetNativeMediaType(VIDEO, index) } {
            Ok(native) => native,
            Err(error) if error.code() == MF_E_NO_MORE_TYPES => break,
            Err(error) => return Err(unavailable(error)),
        };
        if let Some(mode) = parse(config, &native) {
            candidates.push((mode, native.clone()));
        }
        available.push(native);
    }
    if available.is_empty() {
        return Err(MediaError::DeviceUnavailable);
    }
    for &wanted in CaptureFormat::order(config.preferred_format) {
        for (mode, native) in &candidates {
            if mode.transport != wanted {
                continue;
            }
            // SAFETY: The exact native descriptor belongs to this stream.
            // No read is outstanding while selecting and checking the mode.
            let current = unsafe {
                if let Err(error) = reader.SetCurrentMediaType(VIDEO, None, native) {
                    if unsupported_mode(error.code()) {
                        continue;
                    }
                    return Err(unavailable(error));
                }
                reader.GetCurrentMediaType(VIDEO).map_err(unavailable)?
            };
            if let Some(actual) = parse(config, &current).filter(|m| m.transport == wanted) {
                return Ok(actual);
            }
        }
    }
    // UnsupportedFormat is terminal. Report capabilities only on this path,
    // never on successful opens or during transient reconnect attempts.
    for native in available {
        // SAFETY: Each descriptor is still retained from GetNativeMediaType.
        // Optional attributes are copied by value without starting capture.
        let (subtype, size, rate) = unsafe {
            (
                native.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default(),
                native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or_default(),
                native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default(),
            )
        };
        let bytes = subtype.data1.to_le_bytes();
        let fourcc = if bytes.iter().all(u8::is_ascii_graphic) {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            format!("{subtype:?}")
        };
        let width = size >> 32;
        let height = size & u64::from(u32::MAX);
        let numerator = rate >> 32;
        let denominator = rate & u64::from(u32::MAX);
        tracing::info!(%fourcc, width, height, numerator, denominator, "available native capture mode");
    }
    Err(MediaError::UnsupportedFormat)
}

struct Connection {
    reader: Option<IMFSourceReader>,
    failed: Arc<AtomicBool>,
    rx: Receiver<Message>,
    audio: Option<audio::Capture>,
    mode: Mode,
    _activation: Option<ActiveSource>,
    _runtime: Runtime,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let start = Instant::now();
        if !self.failed.load(Ordering::Acquire) {
            // SAFETY: Async Flush cancels the one pending read. Callback state is
            // owned by MF, contains no reader pointer and can outlive this channel.
            unsafe {
                let _ = reader.Flush(VIDEO);
            }
        }
        let flushed = Instant::now();
        drop(reader);
        tracing::debug!(
            flush_us = flushed.duration_since(start).as_micros(),
            release_us = flushed.elapsed().as_micros(),
            "MF reader released"
        );
    }
}

impl Session for Connection {
    fn mode(&self) -> Mode {
        self.mode
    }

    fn read(&mut self, output: &mut Output) -> Message {
        if let Some(audio) = &self.audio {
            audio.pump(output)?;
        }
        let result = match self.rx.recv_timeout(POLL) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err(MediaError::DeviceUnavailable),
        };
        // A pool miss is local to this frame. Terminal MF events instead
        // release the reader and let the worker reopen the device.
        if !matches!(result, Ok(_) | Err(MediaError::PoolExhausted)) {
            return result;
        }
        let reader = self.reader.as_ref().ok_or(MediaError::Disconnected)?;
        // SAFETY: The previous request completed. Asynchronous mode requires
        // null outputs and delivers one event through the retained callback.
        unsafe { reader.ReadSample(VIDEO, 0, None, None, None, None) }.map_err(unavailable)?;
        result
    }
}

fn connect(
    config: &CaptureConfig,
    pool: &FramePool,
    runtime: Runtime,
    source: Option<ActiveSource>,
    create: impl FnOnce(&IMFAttributes, Option<&ActiveSource>) -> Result<IMFSourceReader, MediaError>,
    start_audio: impl FnOnce() -> Result<Option<audio::Capture>, MediaError>,
) -> Result<Connection, MediaError> {
    let attrs = attributes()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let selected = Arc::new(OnceLock::new());
    let failed = Arc::new(AtomicBool::new(false));
    let callback: IMFSourceReaderCallback = Callback {
        tx,
        mode: Arc::clone(&selected),
        pool: pool.clone(),
        failed: Arc::clone(&failed),
    }
    .into();
    // SAFETY: This worker owns the MTA, activation and attribute store. MF
    // retains callback and source references until the reader is released.
    unsafe {
        attrs
            .SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)
            .map_err(unavailable)?;
        attrs
            .SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1)
            .map_err(unavailable)?;
    }
    let reader = create(&attrs, source.as_ref())?;
    let mode = negotiate(&reader, config)?;
    let _ = selected.set(mode);
    let audio = start_audio()?;
    // SAFETY: The callback has its immutable mode and destination. The read
    // is asynchronous and all output arguments must remain null.
    unsafe { reader.ReadSample(VIDEO, 0, None, None, None, None) }.map_err(unavailable)?;
    Ok(Connection {
        reader: Some(reader),
        failed,
        rx,
        audio,
        mode,
        _activation: source,
        _runtime: runtime,
    })
}

pub(super) fn open(
    config: &CaptureConfig,
    pool: &FramePool,
    audio_enabled: bool,
) -> Result<impl Session, MediaError> {
    let runtime = Runtime::new()?;
    let endpoints = if audio_enabled {
        audio::endpoints().unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut matches = devices::sources()?.into_iter().filter_map(|source| {
        let info = devices::describe(&source, &endpoints).ok()?;
        (info.id == config.device_name_or_id || info.name == config.device_name_or_id)
            .then_some((source, info))
    });
    let (activation, info) = matches.next().ok_or(MediaError::DeviceUnavailable)?;
    if matches.next().is_some() {
        return Err(MediaError::InvalidConfig(
            "ambiguous device name, use the symbolic link".into(),
        ));
    }
    drop(matches);
    connect(
        config,
        pool,
        runtime,
        Some(ActiveSource(activation)),
        |attrs, source| {
            let source = source.ok_or(MediaError::DeviceUnavailable)?;
            // SAFETY: The activation and attribute store live for construction.
            // The reader retains the source and callback throughout streaming.
            unsafe {
                let media: IMFMediaSource = source.0.ActivateObject().map_err(unavailable)?;
                MFCreateSourceReaderFromMediaSource(&media, attrs).map_err(unavailable)
            }
        },
        move || {
            if !audio_enabled {
                return Ok(None);
            }
            config
                .audio_device_name
                .as_deref()
                .or(info.audio_device_id.as_deref())
                .map(|name| audio::Capture::new(&endpoints, name, config.audio_channel_pair))
                .transpose()
        },
    )
}
