//! Isolated compressed and uncompressed output workers.
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]

// Both directions share a single copy of each C++ shim, including its
// per-device exclusion state. The native libraries are linked by inputs.
#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
use skmix_inputs as _;

#[cfg(feature = "aja-ntv2")]
pub mod aja_out;
#[cfg(feature = "hdmi")]
pub mod hdmi_out;
#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
pub mod sdi_out;

#[cfg(any(
    feature = "ffmpeg",
    feature = "ndi",
    feature = "decklink",
    feature = "aja-ntv2"
))]
mod ffi;
#[cfg(feature = "ffmpeg")]
pub mod live;
#[cfg(any(feature = "srt", feature = "ndi"))]
mod runtime;
#[cfg(any(feature = "srt", feature = "ndi"))]
pub use runtime::RuntimeGuards;
#[cfg(feature = "ffmpeg")]
pub mod recorder;
#[cfg(feature = "ffmpeg")]
mod rtmp_completion;
#[cfg(feature = "ffmpeg")]
pub use rtmp_completion::{wait_for_rtmp_completion, RtmpCompletion};
#[cfg(feature = "ffmpeg")]
mod rtmp_trace;
#[cfg(feature = "ffmpeg")]
mod rtmp_transport;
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
    #[cfg(feature = "hdmi")]
    "hdmi",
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
