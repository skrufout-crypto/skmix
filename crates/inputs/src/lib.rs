//! Native-resolution capture sources. Each running input owns one OS thread.
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]

use skmix_config::InputSourceConfig;
use skmix_core::{ChannelId, FramePool, FrameRate, MediaError, VideoInput};

pub mod png;
pub mod test_pattern;
mod worker;
pub use png::PngInput;
pub use test_pattern::TestPatternInput;

#[cfg(feature = "ffmpeg")]
mod ffi;
#[cfg(feature = "ffmpeg")]
pub mod h264_stream;
#[cfg(feature = "ffmpeg")]
pub mod mp4_loop;
#[cfg(feature = "ffmpeg")]
mod playback;
#[cfg(feature = "ffmpeg")]
pub use h264_stream::H264StreamInput;
#[cfg(feature = "ffmpeg")]
pub use mp4_loop::Mp4LoopInput;

/// Share these handles with the engine to read pool counters after shutdown.
#[derive(Clone)]
pub struct InputPools {
    pub video: FramePool,
    pub audio: FramePool,
}

/// Create a stopped input. Disabled lanes don't start a thread or consume a pool.
/// The project rate paces only stills. All moving sources keep their native rate.
///
/// # Errors
/// Unsupported or disabled build features return a configuration error.
pub fn from_config(
    id: ChannelId,
    pools: InputPools,
    source: &InputSourceConfig,
    project_rate: FrameRate,
) -> Result<Option<Box<dyn VideoInput>>, MediaError> {
    let adapter: Box<dyn VideoInput> = match source {
        InputSourceConfig::Disabled => return Ok(None),
        InputSourceConfig::TestPattern {
            width,
            height,
            fps,
            tone_hz,
        } => Box::new(TestPatternInput::new(
            id, pools, *width, *height, *fps, *tone_hz,
        )),
        InputSourceConfig::Png { path } => {
            Box::new(PngInput::new(id, pools, path.clone(), project_rate))
        }
        #[cfg(feature = "ffmpeg")]
        InputSourceConfig::Mp4Loop { path, hw_decode } => {
            Box::new(Mp4LoopInput::new(id, pools, path.clone(), *hw_decode))
        }
        #[cfg(feature = "ffmpeg")]
        InputSourceConfig::H264Stream {
            url,
            rw_timeout_ms,
            hw_decode,
        } => Box::new(H264StreamInput::new(
            id,
            pools,
            url.clone(),
            *rw_timeout_ms,
            *hw_decode,
        )),
        #[cfg(not(feature = "ffmpeg"))]
        InputSourceConfig::Mp4Loop { .. } | InputSourceConfig::H264Stream { .. } => {
            return Err(MediaError::InvalidConfig(
                "enable the ffmpeg feature for this source".into(),
            ))
        }
        _ => return Err(MediaError::UnsupportedFormat),
    };
    Ok(Some(adapter))
}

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
    #[cfg(feature = "capture")]
    "capture",
];
