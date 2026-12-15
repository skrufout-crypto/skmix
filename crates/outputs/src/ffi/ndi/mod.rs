//! Synchronous SDK calls are confined to the NDI worker. No raw address,
//! borrowed descriptor or library symbol crosses the thread boundary.
#![forbid(unsafe_op_in_unsafe_fn)]

use std::{
    env,
    ffi::{c_char, c_void, CString},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use libloading::Library;
use skmix_core::{AudioFormat, AudioFrame, FrameRate, MediaError, PixelFormat, VideoFrame};

type Handle = *mut c_void;

#[repr(C)]
struct Settings {
    name: *const c_char,
    groups: *const c_char,
    clock_video: bool,
    clock_audio: bool,
}

#[repr(C)]
struct Video {
    width: i32,
    height: i32,
    fourcc: u32,
    numerator: i32,
    denominator: i32,
    aspect: f32,
    scan: i32,
    timecode: i64,
    data: *const u8,
    stride: i32,
    metadata: *const c_char,
    timestamp: i64,
}

#[repr(C)]
struct Audio {
    rate: i32,
    channels: i32,
    samples: i32,
    timecode: i64,
    data: *const f32,
    stride: i32,
    metadata: *const c_char,
    timestamp: i64,
}

struct Api {
    _library: Library,
    destroy: unsafe extern "C" fn(),
    create: unsafe extern "C" fn(*const Settings) -> Handle,
    close: unsafe extern "C" fn(Handle),
    video: unsafe extern "C" fn(Handle, *const Video),
    audio: unsafe extern "C" fn(Handle, *const Audio),
    connections: unsafe extern "C" fn(Handle, u32) -> i32,
}

fn candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        const DLL: &str = "Processing.NDI.Lib.x64.dll";
        if let Some(dir) = env::var_os("NDI_RUNTIME_DIR_V6") {
            paths.push(PathBuf::from(dir).join(DLL));
        }
        if let Some(dir) = env::var_os("NDI_SDK_DIR") {
            paths.push(PathBuf::from(dir).join("Bin/x64").join(DLL));
        }
        let base = PathBuf::from(
            env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()),
        );
        for dir in ["NDI/NDI 6 Runtime", "NDI/NDI 6 Tools/Runtime"] {
            paths.push(base.join(dir).join(DLL));
        }
        paths.retain(|path| path.is_absolute() && path.is_file());
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = env::var_os("NDI_RUNTIME_DIR_V6")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            paths.push(dir.join("libndi.so.6"));
        }
        paths.push(PathBuf::from("libndi.so.6"));
    }
    paths
}

impl Api {
    fn open(path: &Path) -> Option<Self> {
        // SAFETY: Load only the configured local SDK, installed runtime or
        // Linux system soname. No path is taken from media or network input.
        let library = unsafe { Library::new(path) }.ok()?;
        // SAFETY: These function signatures and repr(C) descriptors match
        // the NDI 6 x64 C API. Resolve every symbol before initialization.
        // Owning the library keeps all pointers valid through destruction.
        unsafe {
            let initialize = *library
                .get::<unsafe extern "C" fn() -> bool>(b"NDIlib_initialize\0")
                .ok()?;
            let api = Self {
                destroy: *library.get(b"NDIlib_destroy\0").ok()?,
                create: *library.get(b"NDIlib_send_create\0").ok()?,
                close: *library.get(b"NDIlib_send_destroy\0").ok()?,
                video: *library.get(b"NDIlib_send_send_video_v2\0").ok()?,
                audio: *library.get(b"NDIlib_send_send_audio_v2\0").ok()?,
                connections: *library.get(b"NDIlib_send_get_no_connections\0").ok()?,
                _library: library,
            };
            initialize().then_some(api)
        }
    }
}

// Serialize acquisition and the last release. Receiver and sender runtimes
// each pair one SDK initialize with one destroy.
static ACTIVE: Mutex<Weak<Api>> = Mutex::new(Weak::new());

#[derive(Clone)]
pub(crate) struct Runtime(Option<Arc<Api>>);

impl Runtime {
    pub(crate) fn load() -> Result<Self, MediaError> {
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(api) = active.upgrade() {
            return Ok(Self(Some(api)));
        }
        let api = candidates()
            .iter()
            .find_map(|path| Api::open(path))
            .ok_or_else(|| MediaError::Network("NDI 6 Runtime missing or incompatible".into()))?;
        let api = Arc::new(api);
        *active = Arc::downgrade(&api);
        Ok(Self(Some(api)))
    }

    fn api(&self) -> &Api {
        self.0.as_deref().expect("live NDI session")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _lock = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(api) = self.0.take() {
            if Arc::strong_count(&api) == 1 {
                // SAFETY: Final initialized owner. No native sender remains
                // and this thread still holds the library and session lock.
                unsafe { (api.destroy)() };
            }
        }
    }
}

const MAX_SAMPLES: usize = FrameRate::Fps25.samples_per_frame_48k();

pub(crate) struct Native {
    runtime: Runtime,
    handle: Handle,
    _name: CString,
    planes: [f32; MAX_SAMPLES * 2],
}

pub(crate) fn validate(
    video: &VideoFrame,
    audio: &AudioFrame,
) -> Result<(FrameRate, i64), MediaError> {
    if video.sequence != audio.sequence || video.pts != audio.pts {
        return Err(MediaError::InvalidConfig(
            "NDI tracks must share a tick".into(),
        ));
    }
    let timecode = timecode(video.pts.0)?;
    let format = video.format;
    if format.pixel_format != PixelFormat::Uyvy422 || format.width > 8192 || format.height > 4320 {
        return Err(MediaError::UnsupportedFormat);
    }
    let minimum = format.compute_layout(1)?.strides[0];
    let stride = video.strides[0];
    if stride < minimum || i32::try_from(stride).is_err() {
        return Err(MediaError::UnsupportedFormat);
    }
    let end = stride
        .checked_mul(format.height as usize)
        .and_then(|n| n.checked_add(video.plane_offsets[0]))
        .ok_or(MediaError::SizeOverflow)?;
    let available = video.buffer.len().min(video.valid_bytes);
    if end > available {
        return Err(MediaError::BufferTooSmall {
            required: end,
            available,
        });
    }
    let rate = FrameRate::ALL
        .into_iter()
        .find(|f| f.samples_per_frame_48k() == audio.num_samples_per_channel)
        .ok_or(MediaError::InvalidAudioFormat)?;
    if audio.format != AudioFormat::STEREO_48K
        || audio.buffer.len() < audio.num_samples_per_channel * 8
    {
        return Err(MediaError::InvalidAudioFormat);
    }
    if format
        .source_fps
        .is_some_and(|fps| (fps - f64::from(rate.fps_num())).abs() > 0.001 || !fps.is_finite())
    {
        return Err(MediaError::InvalidSourceFps);
    }
    Ok((rate, timecode))
}

fn planar(samples: &[u8], target: &mut [f32]) {
    let (left, right) = target.split_at_mut(samples.len() / 8);
    for ((pair, l), r) in samples.chunks_exact(8).zip(left).zip(right) {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        *l = finite(f32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]));
        *r = finite(f32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]));
    }
}

// Both tracks use the same positive epoch. Round absolute 90 kHz boundaries
// up to 100 ns units so converting them back by truncation recovers exact PTS.
fn timecode(pts: i64) -> Result<i64, MediaError> {
    if pts < 0 {
        return Err(MediaError::UnsupportedFormat);
    }
    i64::try_from((i128::from(pts) * 1000 + 8) / 9 + 10_000_000)
        .map_err(|_| MediaError::SizeOverflow)
}

impl Native {
    pub(crate) fn open(runtime: Runtime, name: CString) -> Result<Self, MediaError> {
        let settings = Settings {
            name: name.as_ptr(),
            groups: ptr::null(),
            clock_video: false,
            clock_audio: false,
        };
        // SAFETY: The settings and NUL-terminated name are valid during
        // creation. Retain the name and SDK until the handle is destroyed.
        let handle = unsafe { (runtime.api().create)(&raw const settings) };
        if handle.is_null() {
            return Err(MediaError::Network("NDI sender creation failed".into()));
        }
        Ok(Self {
            runtime,
            handle,
            _name: name,
            planes: [0.; MAX_SAMPLES * 2],
        })
    }

    pub(crate) fn send(&mut self, frame: &VideoFrame, pcm: &AudioFrame) -> Result<u32, MediaError> {
        let (fps, timecode) = validate(frame, pcm)?;
        let count = pcm.num_samples_per_channel;
        planar(&pcm.buffer.as_slice()[..count * 8], &mut self.planes);
        let samples = i32::try_from(count).map_err(|_| MediaError::SizeOverflow)?;
        let audio = Audio {
            rate: 48_000,
            channels: 2,
            samples,
            timecode,
            data: self.planes.as_ptr(),
            stride: samples * 4,
            metadata: ptr::null(),
            timestamp: 0,
        };
        let checked = |n| i32::try_from(n).map_err(|_| MediaError::SizeOverflow);
        let video = Video {
            width: checked(frame.format.width)?,
            height: checked(frame.format.height)?,
            fourcc: u32::from_le_bytes(*b"UYVY"),
            numerator: checked(fps.fps_num())?,
            denominator: 1,
            aspect: 0.0, // Square pixels.
            scan: 1,     // NDIlib_frame_format_type_progressive
            timecode,
            data: frame.buffer.as_slice()[frame.plane_offsets[0]..].as_ptr(),
            stride: i32::try_from(frame.strides[0]).map_err(|_| MediaError::SizeOverflow)?,
            metadata: ptr::null(),
            timestamp: 0,
        };
        let api = self.runtime.api();
        // SAFETY: Both synchronous v2 functions read the descriptors and
        // data only until return. validate checked every row and PCM extent.
        // The worker exclusively owns the sender, its planes and live SDK.
        let count = unsafe {
            (api.video)(self.handle, &raw const video);
            (api.audio)(self.handle, &raw const audio);
            (api.connections)(self.handle, 0)
        };
        Ok(count.unsigned_abs())
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: Sole owner on the worker thread. Every synchronous frame
        // submission has finished, and the library is still loaded.
        unsafe { (self.runtime.api().close)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn sdk_6_x64_layout() {
        assert_eq!(size_of::<Settings>(), 24);
        assert_eq!(offset_of!(Settings, clock_video), 16);
        assert_eq!(size_of::<Video>(), 72);
        assert_eq!(offset_of!(Video, data), 40);
        assert_eq!(size_of::<Audio>(), 56);
        assert_eq!(offset_of!(Audio, data), 24);
    }

    #[test]
    fn stereo_planes_share_a_drift_free_clock() {
        let input = [0.25_f32, -0.5, 0.75, f32::NAN];
        let mut output = [0.0; 4];
        planar(
            &input
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
            &mut output,
        );
        assert_eq!(
            output.map(f32::to_bits),
            [0.25_f32, 0.75, -0.5, 0.0].map(f32::to_bits)
        );
        for fps in FrameRate::ALL {
            for n in [0, 1, 2, 3, 111_111] {
                let pts = n * fps.pts_increment_90khz();
                assert_eq!((timecode(pts).unwrap() - 10_000_000) * 9 / 1000, pts);
            }
        }
    }

    #[test]
    fn missing_runtime_does_not_panic() {
        let missing = env::temp_dir().join("skmix-no-ndi-here").join("missing");
        assert!(Api::open(&missing).is_none());
    }

    #[test]
    fn reject_invalid_descriptors_before_enqueue() {
        use skmix_core::{ColorMatrix, ColorRange, FramePool, Pts90k, VideoFormat};
        let pool = FramePool::new("ndi-test", 2, 800 * 8);
        let now = std::time::Instant::now();
        let mut video = VideoFrame::new(
            pool.try_acquire().unwrap().into_shared(),
            VideoFormat {
                width: 8,
                height: 2,
                pixel_format: PixelFormat::Uyvy422,
                color_matrix: ColorMatrix::Bt709,
                color_range: ColorRange::Limited,
                source_fps: Some(60.0),
            },
            1,
            Pts90k(0),
            now,
            0,
        )
        .unwrap();
        let mut audio = AudioFrame::new(
            pool.try_acquire().unwrap().into_shared(),
            AudioFormat::STEREO_48K,
            800,
            Pts90k(0),
            now,
            0,
        )
        .unwrap();
        assert!(validate(&video, &audio).is_ok());
        video.valid_bytes -= 1;
        assert!(matches!(
            validate(&video, &audio),
            Err(MediaError::BufferTooSmall { .. })
        ));
        video.valid_bytes += 1;
        video.plane_offsets[0] = usize::MAX;
        assert!(matches!(
            validate(&video, &audio),
            Err(MediaError::SizeOverflow)
        ));
        video.plane_offsets[0] = 0;
        audio.num_samples_per_channel = 960;
        assert!(matches!(
            validate(&video, &audio),
            Err(MediaError::InvalidAudioFormat)
        ));
        audio.num_samples_per_channel = 800;
        video.pts = Pts90k(-1);
        audio.pts = video.pts;
        assert!(matches!(
            validate(&video, &audio),
            Err(MediaError::UnsupportedFormat)
        ));
    }
}
