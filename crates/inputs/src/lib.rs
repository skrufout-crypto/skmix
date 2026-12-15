//! Input device adapters. SDK integration is deferred to the adapter stage.
#![forbid(unsafe_code)]

/// Build-time selections for diagnostics. Runtime SDK availability is separate.
pub const REQUESTED_FEATURES: &[&str] = &[
    #[cfg(feature = "ndi")]
    "ndi",
    #[cfg(feature = "srt")]
    "srt",
    #[cfg(feature = "decklink")]
    "decklink",
    #[cfg(feature = "aja-ntv2")]
    "aja-ntv2",
    #[cfg(feature = "capture")]
    "capture",
];
