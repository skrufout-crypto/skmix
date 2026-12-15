//! Video and audio encoders. SDK integration is deferred to the adapter stage.
#![forbid(unsafe_code)]

/// Build-time selections for diagnostics. Runtime SDK availability is separate.
pub const REQUESTED_FEATURES: &[&str] = &[
    #[cfg(feature = "gpl-codecs")]
    "gpl-codecs",
];
