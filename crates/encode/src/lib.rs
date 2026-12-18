//! H.264 and AAC encoding. Device contexts never leave their owning thread.
#![deny(unsafe_code)]

use skmix_core::{BoundedPacketQueue, EncodedPacket, FrameRate};
use std::sync::Arc;

mod annex_b;
pub use annex_b::avc_parameter_sets;

#[cfg(feature = "ffmpeg")]
mod ffi;
#[cfg(feature = "ffmpeg")]
mod options;
#[cfg(feature = "ffmpeg")]
pub use ffi::ffmpeg::{
    probe_available_encoders, refresh_available_encoders, AudioEncoder, VideoEncoder,
};
#[cfg(feature = "ffmpeg")]
mod pipeline;
#[cfg(feature = "ffmpeg")]
pub use pipeline::{EncodeHandle, EncodePipeline, EncodeStats, EncoderStats};

/// Stable stream description, also usable by standalone muxer adapters.
/// H.264 is Annex B, AAC uses `AudioSpecificConfig` without ADTS headers.
#[derive(Clone, Debug)]
pub struct CodecConfig {
    pub fps: FrameRate,
    pub video_extradata: Vec<u8>,
    pub audio_extradata: Vec<u8>,
    pub video_kbps: u32,
    pub audio_kbps: u32,
}

pub type PacketQueue = BoundedPacketQueue<Arc<EncodedPacket>>;

/// Build-time selections for diagnostics. Runtime SDK availability is separate.
pub const REQUESTED_FEATURES: &[&str] = &[
    #[cfg(feature = "ffmpeg")]
    "ffmpeg",
    #[cfg(feature = "gpl-codecs")]
    "gpl-codecs",
];

/// A panel step preserves the operator's current VBV policy. A settings form
/// can change that policy at the same time as the target rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferRequest {
    Keep,
    Auto,
    Manual(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitrateRequest {
    pub kbps: u32,
    pub buffer: BufferRequest,
}
