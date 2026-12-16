//! Native-resolution capture sources. Each running input owns one OS thread.
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]

use skmix_config::{InputChannelConfig, InputSourceConfig};
use skmix_core::{ChannelId, FramePool, FrameRate, MediaError, VideoInput};

#[cfg(feature = "capture")]
pub mod capture;
pub mod png;
#[cfg(feature = "capture")]
pub use capture::{CaptureConfig, CaptureDevice, CaptureInput};
pub mod test_pattern;
mod worker;
pub use png::PngInput;
pub use test_pattern::TestPatternInput;

#[cfg(any(
    feature = "ffmpeg",
    feature = "ndi",
    feature = "decklink",
    feature = "aja-ntv2"
))]
mod ffi;
#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
pub mod sdi;
#[cfg(feature = "aja-ntv2")]
pub use sdi::AjaCorvidInput;
#[cfg(feature = "decklink")]
pub use sdi::DeckLinkInput;
#[cfg(feature = "ndi")]
pub mod ndi;
#[cfg(feature = "ndi")]
pub use ndi::{NdiFinder, NdiInput};
#[cfg(feature = "srt")]
pub mod srt;
#[cfg(feature = "srt")]
pub use srt::{SrtConfig, SrtInput, SrtStats};
#[cfg(feature = "ffmpeg")]
pub mod h264_stream;
#[cfg(feature = "ffmpeg")]
pub mod mp4_loop;
#[cfg(feature = "ffmpeg")]
mod playback;
#[cfg(feature = "ffmpeg")]
pub use ffi::ffmpeg::DecodeSession;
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
    create(id, pools, source, project_rate, 0)
}

/// Build from a full channel, including its zero-based audio pair.
///
/// # Errors
/// Rejects invalid pair indices, unavailable features and unsupported sources.
pub fn from_channel_config(
    id: ChannelId,
    pools: InputPools,
    channel: &InputChannelConfig,
    project_rate: FrameRate,
) -> Result<Option<Box<dyn VideoInput>>, MediaError> {
    create(
        id,
        pools,
        &channel.source,
        project_rate,
        channel.audio_channel_pair,
    )
}

#[allow(clippy::too_many_lines)]
fn create(
    id: ChannelId,
    pools: InputPools,
    source: &InputSourceConfig,
    project_rate: FrameRate,
    audio_pair: u8,
) -> Result<Option<Box<dyn VideoInput>>, MediaError> {
    if audio_pair > 7 {
        return Err(MediaError::InvalidConfig(
            "audio pair must be in 0..=7".into(),
        ));
    }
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
        #[cfg(feature = "ndi")]
        InputSourceConfig::Ndi {
            source_name,
            allow_low_bandwidth,
        } => Box::new(NdiInput::new(
            id,
            pools,
            source_name.clone(),
            *allow_low_bandwidth,
            audio_pair,
        )),
        #[cfg(feature = "srt")]
        InputSourceConfig::Srt {
            mode,
            address,
            port,
            latency_ms,
            passphrase,
            stream_id,
        } => Box::new(SrtInput::new(
            id,
            pools,
            SrtConfig {
                mode: *mode,
                address: address.clone(),
                port: *port,
                latency_ms: *latency_ms,
                passphrase: passphrase.clone(),
                stream_id: stream_id.clone(),
            },
        )),
        #[cfg(not(feature = "ndi"))]
        InputSourceConfig::Ndi { .. } => {
            return Err(MediaError::InvalidConfig(
                "enable the ndi feature for this source".into(),
            ))
        }
        #[cfg(not(feature = "srt"))]
        InputSourceConfig::Srt { .. } => {
            return Err(MediaError::InvalidConfig(
                "enable the srt feature for this source".into(),
            ))
        }
        #[cfg(feature = "capture")]
        InputSourceConfig::CaptureDevice {
            device_name_or_id,
            audio_device_name,
            preferred_format,
            width,
            height,
            fps,
        } => Box::new(CaptureInput::new(
            id,
            pools,
            CaptureConfig {
                device_name_or_id: device_name_or_id.clone(),
                audio_device_name: audio_device_name.clone(),
                preferred_format: *preferred_format,
                width: *width,
                height: *height,
                fps: *fps,
                audio_channel_pair: audio_pair,
            },
        )),
        #[cfg(not(feature = "capture"))]
        InputSourceConfig::CaptureDevice { .. } => return Err(MediaError::UnsupportedFormat),
        #[cfg(feature = "decklink")]
        InputSourceConfig::DeckLink { .. } => {
            Box::new(DeckLinkInput::new(id, pools, source, audio_pair)?)
        }
        #[cfg(not(feature = "decklink"))]
        InputSourceConfig::DeckLink { .. } => return Err(MediaError::UnsupportedFormat),
        #[cfg(feature = "aja-ntv2")]
        InputSourceConfig::AjaCorvid { .. } => {
            Box::new(AjaCorvidInput::new(id, pools, source, audio_pair)?)
        }
        #[cfg(not(feature = "aja-ntv2"))]
        InputSourceConfig::AjaCorvid { .. } => return Err(MediaError::UnsupportedFormat),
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
