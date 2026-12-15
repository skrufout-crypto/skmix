//! Each optional native adapter owns its resource lifetimes internally.
#[cfg(feature = "aja-ntv2")]
#[allow(unsafe_code)]
pub(crate) mod aja;
#[cfg(feature = "decklink")]
#[allow(unsafe_code)]
pub(crate) mod decklink;
#[cfg(feature = "ffmpeg")]
#[allow(unsafe_code)]
pub(crate) mod ffmpeg;
#[cfg(feature = "ndi")]
#[allow(unsafe_code)]
pub(crate) mod ndi;
#[cfg(feature = "srt")]
#[allow(unsafe_code)]
pub(crate) mod srt;
