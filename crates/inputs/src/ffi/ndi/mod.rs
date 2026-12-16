//! Thread-local finder and capture handles. Only owned names and copied media
//! cross into the rest of the application.
mod runtime;

use std::{
    ffi::{CStr, CString},
    path::Path,
    ptr, slice,
    time::Duration,
};

pub use runtime::NdiLifecycle;
pub(crate) use runtime::Runtime;
use runtime::{Audio, Handle, Performance, Settings, Source, Video};
use skmix_core::{
    ColorMatrix, ColorRange, MediaError, PixelFormat, PooledBuffer, VideoFormat, BUFFER_ALIGNMENT,
};

/// A finder owns its current source list. Use on one discovery thread.
pub struct NdiFinder {
    runtime: Runtime,
    handle: Handle,
}

impl std::fmt::Debug for NdiFinder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("NdiFinder").finish_non_exhaustive()
    }
}

impl NdiFinder {
    /// Discover local and network sources with the system NDI runtime.
    ///
    /// # Errors
    /// Returns an error when the runtime or finder is unavailable.
    pub fn new() -> Result<Self, MediaError> {
        Self::create(Runtime::load(None)?)
    }

    /// Use a trusted, locally installed runtime at an absolute file path.
    ///
    /// # Errors
    /// Returns an error for missing/incompatible runtimes or creation failure.
    pub fn load_from(path: &Path) -> Result<Self, MediaError> {
        Self::create(Runtime::load(Some(path))?)
    }

    fn create(runtime: Runtime) -> Result<Self, MediaError> {
        // SAFETY: Null requests default settings including local sources.
        // The finder retains the initialized runtime until destruction.
        let handle = unsafe { (runtime.api().find_create)(ptr::null()) };
        if handle.is_null() {
            return Err(MediaError::Network("NDI finder creation failed".into()));
        }
        Ok(Self { runtime, handle })
    }

    /// Wait for a discovery change or the timeout, then snapshot the names.
    ///
    /// # Errors
    /// Returns an error on an invalid native list or an excessive timeout.
    pub fn sources(&mut self, timeout: Duration) -> Result<Vec<String>, MediaError> {
        let entries = self.current(timeout)?;
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            if !entry.name.is_null() {
                // SAFETY: Each NDI name is NUL-terminated and remains owned
                // by the finder while we copy it into a Rust String.
                let name = unsafe { CStr::from_ptr(entry.name) };
                names.push(name.to_string_lossy().into_owned());
            }
        }
        Ok(names)
    }

    fn current(&mut self, timeout: Duration) -> Result<&[Source], MediaError> {
        let api = self.runtime.api();
        let millis = u32::try_from(timeout.as_millis()).map_err(|_| MediaError::SizeOverflow)?;
        let mut count = 0;
        // SAFETY: This finder is exclusively borrowed and remains live. The
        // SDK owns the resulting array until its next query or destruction.
        let sources = unsafe {
            (api.find_wait)(self.handle, millis);
            (api.find_current)(self.handle, &raw mut count)
        };
        if count == 0 {
            return Ok(&[]);
        }
        if sources.is_null() {
            return Err(MediaError::Network("invalid NDI discovery list".into()));
        }
        // SAFETY: The SDK reports exactly count initialized source entries.
        // No subsequent finder call occurs while borrowing them.
        let entries = unsafe { slice::from_raw_parts(sources, count as usize) };
        Ok(entries)
    }

    fn address(&mut self, name: &CStr) -> Result<Option<CString>, MediaError> {
        for entry in self.current(Duration::ZERO)? {
            if entry.name.is_null() || entry.url.is_null() {
                continue;
            }
            // SAFETY: Both strings are NUL-terminated by the SDK. The finder's
            // exclusive borrow outlives the comparison and the owned URL copy.
            unsafe {
                if CStr::from_ptr(entry.name) == name {
                    return Ok(Some(CStr::from_ptr(entry.url).to_owned()));
                }
            }
        }
        Ok(None)
    }
}

impl Drop for NdiFinder {
    fn drop(&mut self) {
        // SAFETY: Sole owner on the discovery thread. No source views escaped.
        unsafe { (self.runtime.api().find_destroy)(self.handle) };
    }
}

pub(crate) struct NdiReceiver {
    runtime: Runtime,
    handle: Handle,
    name: CString,
    finder: NdiFinder,
    url: Option<CString>,
}

impl NdiReceiver {
    pub(crate) fn new(runtime: Runtime, name: CString, low: bool) -> Result<Self, MediaError> {
        let mut finder = NdiFinder::create(runtime.clone())?;
        let url = finder.address(&name)?;
        let settings = Settings {
            source: Source {
                name: name.as_ptr(),
                url: url.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            },
            color: 1, // NDIlib_recv_color_format_UYVY_BGRA
            bandwidth: if low { 0 } else { 100 },
            fields: false,
            receiver_name: ptr::null(),
        };
        // SAFETY: The SDK copies settings during creation. We retain the source
        // string and initialized API for the entire lifetime of this receiver.
        let handle = unsafe { (runtime.api().create)(&raw const settings) };
        if handle.is_null() {
            return Err(MediaError::Network("NDI receiver creation failed".into()));
        }
        Ok(Self {
            runtime,
            handle,
            name,
            finder,
            url,
        })
    }

    pub(crate) fn refresh(&mut self, force: bool) -> Result<(), MediaError> {
        let url = self.finder.address(&self.name)?;
        if !force && url == self.url {
            return Ok(());
        }
        let source = Source {
            name: self.name.as_ptr(),
            url: url.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
        };
        // SAFETY: No frame guards can overlap this exclusive borrow. The SDK
        // consumes the descriptor immediately. Its name remains live.
        unsafe { (self.runtime.api().connect)(self.handle, &raw const source) };
        self.url = url;
        Ok(())
    }

    pub(crate) fn dropped(&self) -> (u64, u64) {
        let mut dropped = Performance::default();
        // SAFETY: Receiver belongs to this worker. Null skips total counters,
        // and the SDK only writes the dropped structure during this call.
        unsafe { (self.runtime.api().performance)(self.handle, ptr::null_mut(), &raw mut dropped) };
        (dropped.video.unsigned_abs(), dropped.audio.unsigned_abs())
    }

    pub(crate) fn capture(&mut self) -> Frame<'_> {
        let mut video = Video::EMPTY;
        let mut audio = Audio::EMPTY;
        // SAFETY: Exclusive live handle, two writable v2 descriptors and no
        // metadata request. Only the tagged output is borrowed and freed.
        let kind = unsafe {
            (self.runtime.api().capture)(
                self.handle,
                &raw mut video,
                &raw mut audio,
                ptr::null_mut(),
                50,
            )
        };
        match kind {
            1 => Frame::Video(VideoGuard {
                receiver: self,
                frame: video,
            }),
            2 => Frame::Audio(AudioGuard {
                receiver: self,
                frame: audio,
            }),
            4 => Frame::Error,
            _ => Frame::Other,
        }
    }
}

impl Drop for NdiReceiver {
    fn drop(&mut self) {
        // SAFETY: Captures borrow the handle, so all SDK frames have already
        // been returned. The runtime and source name outlive this destructor.
        unsafe { (self.runtime.api().close)(self.handle) };
    }
}

pub(crate) enum Frame<'a> {
    Video(VideoGuard<'a>),
    Audio(AudioGuard<'a>),
    Other,
    Error,
}

pub(crate) struct VideoGuard<'a> {
    receiver: &'a NdiReceiver,
    frame: Video,
}

pub(crate) struct AudioGuard<'a> {
    receiver: &'a NdiReceiver,
    frame: Audio,
}

impl Drop for VideoGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: This guard owns exactly one video descriptor from this
        // receiver, which remains alive until the guard is dropped.
        unsafe {
            (self.receiver.runtime.api().free_video)(self.receiver.handle, &raw const self.frame);
        };
    }
}

impl Drop for AudioGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: All planar borrows have ended. This unique guard returns
        // its corresponding v2 audio descriptor to the original live receiver.
        unsafe {
            (self.receiver.runtime.api().free_audio)(self.receiver.handle, &raw const self.frame);
        };
    }
}

fn timestamp(timecode: i64, fallback: i64) -> Option<i64> {
    [timecode, fallback]
        .into_iter()
        .find(|&v| v != i64::MAX && v > 0)
}

impl VideoGuard<'_> {
    pub(crate) fn time(&self) -> Option<i64> {
        timestamp(self.frame.timecode, self.frame.timestamp)
    }

    pub(crate) fn step(&self) -> i64 {
        90_000 * i64::from(self.frame.denominator.max(1)) / i64::from(self.frame.numerator.max(1))
    }

    pub(crate) fn copy(&self, output: &mut PooledBuffer) -> Result<VideoFormat, MediaError> {
        let src = &self.frame;
        let width = u32::try_from(src.width).map_err(|_| MediaError::UnsupportedFormat)?;
        let height = u32::try_from(src.height).map_err(|_| MediaError::UnsupportedFormat)?;
        let (pixel_format, color_range, bytes) = match &src.fourcc.to_le_bytes() {
            b"UYVY" => (PixelFormat::Uyvy422, ColorRange::Limited, 2),
            b"BGRA" => (PixelFormat::Bgra8, ColorRange::Full, 4),
            _ => return Err(MediaError::UnsupportedFormat),
        };
        let format = VideoFormat {
            width,
            height,
            pixel_format,
            color_matrix: if height >= 720 {
                ColorMatrix::Bt709
            } else {
                ColorMatrix::Bt601
            },
            color_range,
            source_fps: (src.numerator > 0 && src.denominator > 0)
                .then(|| f64::from(src.numerator) / f64::from(src.denominator)),
        };
        let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
        let used = width as usize * bytes;
        if src.data.is_null() || (src.stride.unsigned_abs() as usize) < used {
            return Err(MediaError::UnsupportedFormat);
        }
        let available = output.len();
        let pixels = output.as_mut_slice().get_mut(..layout.total_bytes).ok_or(
            MediaError::BufferTooSmall {
                required: layout.total_bytes,
                available,
            },
        )?;
        for (y, row) in pixels.chunks_exact_mut(layout.strides[0]).enumerate() {
            let offset = isize::try_from(y)
                .map_err(|_| MediaError::SizeOverflow)?
                .checked_mul(src.stride as isize)
                .ok_or(MediaError::SizeOverflow)?;
            // SAFETY: A live SDK frame provides height initialized scanlines
            // at the signed byte stride. Borrow only visible bytes in each
            // validated row and copy before the frame guard is released.
            let line = unsafe { slice::from_raw_parts(src.data.offset(offset), used) };
            row[..used].copy_from_slice(line);
            row[used..].fill(0);
        }
        Ok(format)
    }
}

pub(crate) struct Planes<'a> {
    pub left: &'a [f32],
    pub right: &'a [f32],
    pub channels: u32,
    pub rate: u32,
    pub time: Option<i64>,
}

impl<'a> Planes<'a> {
    pub(crate) fn select(
        channels: u32,
        pair: u8,
        rate: u32,
        time: Option<i64>,
        plane: impl Fn(u32) -> &'a [f32],
    ) -> Self {
        let first = 2 * u32::from(pair);
        let (left, right) = if first + 1 < channels {
            (first, first + 1)
        } else {
            (0, u32::from(channels > 1))
        };
        Self {
            left: plane(left),
            right: plane(right),
            channels,
            rate,
            time,
        }
    }
}

impl AudioGuard<'_> {
    pub(crate) fn planes(&self, pair: u8) -> Result<Planes<'_>, MediaError> {
        let src = &self.frame;
        if src.data.is_null()
            || !src.data.is_aligned()
            || src.channels < 1
            || !(1..=src.rate).contains(&src.samples)
            || !(1..=384_000).contains(&src.rate)
            || (src.channels > 1 && (src.stride < src.samples * 4 || src.stride % 4 != 0))
        {
            return Err(MediaError::InvalidAudioFormat);
        }
        let channels = src.channels.unsigned_abs();
        let plane = |index: u32| {
            assert!(index < channels);
            let offset = index as usize * (src.stride.unsigned_abs() as usize / 4);
            // SAFETY: The exclusive capture guard keeps every selected channel
            // live. Only aligned f32 planes within the reported channel count
            // are read, excluding inter-plane padding. No mutable aliases exist.
            unsafe {
                slice::from_raw_parts(src.data.add(offset), src.samples.unsigned_abs() as usize)
            }
        };
        Ok(Planes::select(
            channels,
            pair,
            src.rate.unsigned_abs(),
            timestamp(src.timecode, src.timestamp),
            plane,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_selection_never_reads_an_incomplete_pair() {
        let data =
            std::array::from_fn::<_, 16, _>(|index| [f32::from(u8::try_from(index).unwrap())]);
        for (channels, pair, expected) in [
            (16, 7, (14, 15)),
            (4, 1, (2, 3)),
            (3, 1, (0, 1)),
            (1, 0, (0, 0)),
        ] {
            let selected = Planes::select(channels, pair, 48_000, None, |i| {
                assert!(i < channels);
                &data[i as usize]
            });
            assert_eq!(selected.left, &data[expected.0]);
            assert_eq!(selected.right, &data[expected.1]);
        }
    }
}
