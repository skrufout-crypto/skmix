//! Each optional native adapter owns its resource lifetimes internally.
#[cfg(feature = "ffmpeg")]
#[allow(unsafe_code)]
pub(crate) mod ffmpeg;
#[cfg(feature = "ndi")]
#[allow(unsafe_code)]
pub(crate) mod ndi;
#[cfg(feature = "srt")]
#[allow(unsafe_code)]
pub(crate) mod srt;
