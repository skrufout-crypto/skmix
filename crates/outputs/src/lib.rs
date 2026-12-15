//! Isolated compressed and uncompressed output workers.
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]

#[cfg(any(feature = "ffmpeg", feature = "ndi"))]
mod ffi;
#[cfg(feature = "ffmpeg")]
pub mod live;
#[cfg(feature = "ffmpeg")]
pub mod recorder;
#[cfg(feature = "ffmpeg")]
mod worker;
#[cfg(feature = "ffmpeg")]
pub use recorder::RecorderOutput;
#[cfg(feature = "ffmpeg")]
pub use worker::{OutputStats, OutputWorker};
#[cfg(feature = "ndi")]
pub mod ndi_out;
#[cfg(feature = "ndi")]
pub use ndi_out::{NdiOutput, NdiSender, NdiStats};
#[cfg(feature = "srt")]
pub mod srt_out;
#[cfg(feature = "srt")]
pub use srt_out::SrtOutput;

/// Build-time selections for diagnostics. Runtime SDK availability is separate.
pub const REQUESTED_FEATURES: &[&str] = &[
    #[cfg(feature = "ffmpeg")]
    "ffmpeg",
    #[cfg(feature = "ndi")]
    "ndi",
    #[cfg(feature = "srt")]
    "srt",
    #[cfg(feature = "decklink")]
    "decklink",
    #[cfg(feature = "aja-ntv2")]
    "aja-ntv2",
];
