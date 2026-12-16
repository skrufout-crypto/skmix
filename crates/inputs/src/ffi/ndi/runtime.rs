//! Minimal x64 C ABI of the NDI 6 receiver, finder and v2 data descriptors.
//! Keep the library loaded until the last native object has been destroyed.

use std::{
    env,
    ffi::{c_char, c_void},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use libloading::Library;
use skmix_core::MediaError;

pub(super) type Handle = *mut c_void;

#[repr(C)]
pub(super) struct Source {
    pub name: *const c_char,
    pub url: *const c_char,
}

#[repr(C)]
pub(super) struct Settings {
    pub source: Source,
    pub color: i32,
    pub bandwidth: i32,
    pub fields: bool,
    pub receiver_name: *const c_char,
}

#[repr(C)]
pub(super) struct Video {
    pub width: i32,
    pub height: i32,
    pub fourcc: u32,
    pub numerator: i32,
    pub denominator: i32,
    aspect: f32,
    scan: i32,
    pub timecode: i64,
    pub data: *const u8,
    pub stride: i32,
    metadata: *const c_char,
    pub timestamp: i64,
}

// Raw pointers do not implement Default on the workspace MSRV.
impl Video {
    pub(super) const EMPTY: Self = Self {
        width: 0,
        height: 0,
        fourcc: 0,
        numerator: 0,
        denominator: 0,
        aspect: 0.,
        scan: 0,
        timecode: 0,
        data: ptr::null(),
        stride: 0,
        metadata: ptr::null(),
        timestamp: 0,
    };
}

#[repr(C)]
pub(super) struct Audio {
    pub rate: i32,
    pub channels: i32,
    pub samples: i32,
    pub timecode: i64,
    pub data: *const f32,
    pub stride: i32,
    metadata: *const c_char,
    pub timestamp: i64,
}

impl Audio {
    pub(super) const EMPTY: Self = Self {
        rate: 0,
        channels: 0,
        samples: 0,
        timecode: 0,
        data: ptr::null(),
        stride: 0,
        metadata: ptr::null(),
        timestamp: 0,
    };
}

#[repr(C)]
#[derive(Default)]
pub(super) struct Performance {
    pub video: i64,
    pub audio: i64,
    metadata: i64,
}

pub(super) struct Api {
    _library: Library,
    loaded_from: PathBuf,
    destroy: unsafe extern "C" fn(),
    pub find_create: unsafe extern "C" fn(*const c_void) -> Handle,
    pub find_destroy: unsafe extern "C" fn(Handle),
    pub find_wait: unsafe extern "C" fn(Handle, u32) -> bool,
    pub find_current: unsafe extern "C" fn(Handle, *mut u32) -> *const Source,
    pub create: unsafe extern "C" fn(*const Settings) -> Handle,
    pub close: unsafe extern "C" fn(Handle),
    pub connect: unsafe extern "C" fn(Handle, *const Source),
    pub capture: unsafe extern "C" fn(Handle, *mut Video, *mut Audio, *mut c_void, u32) -> i32,
    pub free_video: unsafe extern "C" fn(Handle, *const Video),
    pub free_audio: unsafe extern "C" fn(Handle, *const Audio),
    pub performance: unsafe extern "C" fn(Handle, *mut Performance, *mut Performance),
}

fn candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        const DLL: &str = "Processing.NDI.Lib.x64.dll";
        for key in ["NDI_RUNTIME_DIR_V6", "NDI_RUNTIME_DIR_V5"] {
            if let Some(dir) = env::var_os(key) {
                paths.push(PathBuf::from(dir).join(DLL));
            }
        }
        if let Some(dir) = env::var_os("NDI_SDK_DIR") {
            paths.push(PathBuf::from(dir).join("Bin/x64").join(DLL));
        }
        let base = PathBuf::from(
            env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()),
        );
        for dir in [
            "NDI/NDI 6 Runtime",
            "NDI/NDI 6 Tools/Runtime",
            "NDI/NDI 5 Runtime",
            "NDI/NDI 5 Tools/Runtime",
        ] {
            paths.push(base.join(dir).join(DLL));
        }
        paths.retain(|path| path.is_absolute() && path.is_file());
    }
    #[cfg(not(windows))]
    {
        for key in ["NDI_RUNTIME_DIR_V6", "NDI_RUNTIME_DIR_V5"] {
            if let Some(dir) = env::var_os(key) {
                paths.push(PathBuf::from(dir).join("libndi.so.6"));
            }
        }
        paths.extend([PathBuf::from("libndi.so.6"), PathBuf::from("libndi.so")]);
    }
    paths
}

fn missing() -> MediaError {
    MediaError::Network("NDI Runtime not found or incompatible (SDK 6)".into())
}

impl Api {
    fn open(path: &Path) -> Result<Self, MediaError> {
        // SAFETY: Only a trusted, locally administered NDI runtime is supported.
        // No path comes from a remote source. Initialization is serialized.
        let library = unsafe { Library::new(path) }.map_err(|_| missing())?;
        // SAFETY: Every symbol has the NDI SDK's C ABI. The function pointers
        // are copied into an object owning the library, never exposed by value.
        // Resolve all fallible symbols before initializing the process runtime.
        unsafe {
            let initialize = *library
                .get::<unsafe extern "C" fn() -> bool>(b"NDIlib_initialize\0")
                .map_err(|_| missing())?;
            let api = Self {
                loaded_from: canonical_path(path),
                destroy: *library.get(b"NDIlib_destroy\0").map_err(|_| missing())?,
                find_create: *library
                    .get(b"NDIlib_find_create_v2\0")
                    .map_err(|_| missing())?,
                find_destroy: *library
                    .get(b"NDIlib_find_destroy\0")
                    .map_err(|_| missing())?,
                find_wait: *library
                    .get(b"NDIlib_find_wait_for_sources\0")
                    .map_err(|_| missing())?,
                find_current: *library
                    .get(b"NDIlib_find_get_current_sources\0")
                    .map_err(|_| missing())?,
                create: *library
                    .get(b"NDIlib_recv_create_v3\0")
                    .map_err(|_| missing())?,
                close: *library
                    .get(b"NDIlib_recv_destroy\0")
                    .map_err(|_| missing())?,
                connect: *library
                    .get(b"NDIlib_recv_connect\0")
                    .map_err(|_| missing())?,
                capture: *library
                    .get(b"NDIlib_recv_capture_v2\0")
                    .map_err(|_| missing())?,
                free_video: *library
                    .get(b"NDIlib_recv_free_video_v2\0")
                    .map_err(|_| missing())?,
                free_audio: *library
                    .get(b"NDIlib_recv_free_audio_v2\0")
                    .map_err(|_| missing())?,
                performance: *library
                    .get(b"NDIlib_recv_get_performance\0")
                    .map_err(|_| missing())?,
                _library: library,
            };
            if !initialize() {
                return Err(MediaError::Network(
                    "NDI Runtime initialization failed".into(),
                ));
            }
            Ok(api)
        }
    }
}

// Acquiring a session and releasing references are serialized. Existing
// owners can clone a session, so only a sole owner can destroy the runtime.
static SESSION: Mutex<Weak<Api>> = Mutex::new(Weak::new());

fn canonical_path(path: &Path) -> PathBuf {
    // A bare soname on Linux can resolve in the system loader only.
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

#[derive(Clone)]
pub(crate) struct Runtime(Option<Arc<Api>>);

/// Keep the initialized process runtime alive across finder, capture and
/// sender restarts. The three roles must load the same native library.
pub struct NdiLifecycle(Runtime);

impl NdiLifecycle {
    /// # Errors
    /// The installed NDI runtime is missing or incompatible.
    pub fn load() -> Result<Self, MediaError> {
        Runtime::load(None).map(Self)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0.api().loaded_from
    }
}

impl Runtime {
    pub(crate) fn load(path: Option<&Path>) -> Result<Self, MediaError> {
        let mut current = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(explicit) = path {
            if !explicit.is_absolute() || !explicit.is_file() {
                return Err(missing());
            }
        }
        if let Some(api) = current.upgrade() {
            if path.is_some_and(|explicit| canonical_path(explicit) != api.loaded_from) {
                return Err(MediaError::Network(
                    "a different NDI Runtime is active".into(),
                ));
            }
            return Ok(Self(Some(api)));
        }
        let api = match path {
            Some(file) => Api::open(file)?,
            None => candidates()
                .into_iter()
                .find_map(|file| Api::open(&file).ok())
                .ok_or_else(missing)?,
        };
        let api = Arc::new(api);
        *current = Arc::downgrade(&api);
        Ok(Self(Some(api)))
    }

    pub(super) fn api(&self) -> &Api {
        self.0.as_deref().expect("library is live until drop")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _guard = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(api) = self.0.take() {
            if Arc::strong_count(&api) == 1 {
                // SAFETY: All native objects were closed before dropping their
                // references. This is the final owner and the library is live.
                unsafe { (api.destroy)() };
            }
            drop(api);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn sdk_6_x64_layout() {
        assert_eq!(size_of::<Source>(), 16);
        assert_eq!(size_of::<Settings>(), 40);
        assert_eq!(offset_of!(Settings, receiver_name), 32);
        assert_eq!(size_of::<Performance>(), 24);
        assert_eq!(size_of::<Video>(), 72);
        assert_eq!(offset_of!(Video, data), 40);
        assert_eq!(offset_of!(Video, timestamp), 64);
        assert_eq!(size_of::<Audio>(), 56);
        assert_eq!(offset_of!(Audio, data), 24);
        assert_eq!(offset_of!(Audio, timestamp), 48);
    }
}
