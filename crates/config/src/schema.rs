//! Versioned, hardware-independent session data. No SDK probing during parsing.

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ChannelId, FrameRate, OutputId};

pub const SCHEMA_VERSION: u32 = 1;

/// Redacts diagnostic output. TOML and JSON contain the original value.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub schema_version: u32,
    pub project: ProjectConfig,
    pub inputs: [InputChannelConfig; 4],
    pub audio: AudioConfig,
    pub encode: EncodeConfig,
    pub outputs: OutputsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub fps: FrameRate,
    pub width: u32,
    pub height: u32,
    pub slate_image_path: Option<PathBuf>,
    pub signal_lost_timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputChannelConfig {
    pub label: String,
    /// Zero-based stereo pair, e.g. pair 1 selects tracks 3 and 4.
    pub audio_channel_pair: u8,
    pub source: InputSourceConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SrtMode {
    Caller,
    Listener,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeckLinkDuplex {
    Half,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SdiPixelFormat {
    Uyvy8,
    V210,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapturePixelPref {
    AutoUncompressedFirst,
    Nv12,
    Yuy2,
    Mjpeg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum InputSourceConfig {
    Disabled,
    TestPattern {
        width: u32,
        height: u32,
        fps: u32,
        tone_hz: u32,
    },
    Png {
        path: PathBuf,
    },
    Mp4Loop {
        path: PathBuf,
        hw_decode: bool,
    },
    H264Stream {
        url: String,
        rw_timeout_ms: u64,
        hw_decode: bool,
    },
    Ndi {
        source_name: String,
        allow_low_bandwidth: bool,
    },
    Srt {
        mode: SrtMode,
        address: String,
        port: u16,
        latency_ms: u32,
        passphrase: Option<SecretString>,
        stream_id: Option<String>,
    },
    DeckLink {
        device_index: u32,
        device_persistent_id: Option<i64>,
        duplex_mode: DeckLinkDuplex,
        pixel_format: SdiPixelFormat,
    },
    AjaCorvid {
        device_index: u32,
        device_serial: Option<String>,
        sdi_channel: u8,
        multi_format: bool,
        pixel_format: SdiPixelFormat,
    },
    CaptureDevice {
        device_name_or_id: String,
        audio_device_name: Option<String>,
        preferred_format: CapturePixelPref,
        width: u32,
        height: u32,
        fps: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioConfig {
    pub source: AudioSource,
    pub gain_db: f32,
    pub muted: bool,
    pub aac_bitrate_kbps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AudioSource {
    /// Zero-based wire representation. Validation uses the core channel type.
    Channel(u8),
    AudioFollowVideo,
    ExternalCpal {
        device_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeConfig {
    pub latency_preset: LatencyPreset,
    pub stream: VideoEncodeProfile,
    pub recording_mode: RecordingMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LatencyPreset {
    Low,
    Balanced,
    MaxQuality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoBackend {
    X264,
    Nvenc,
    Qsv,
    Amf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateControl {
    Cbr,
    Vbr,
    Crf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoEncodeProfile {
    pub backend: VideoBackend,
    pub rate_control: RateControl,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: Option<u32>,
    pub vbv_buffer_kbps: Option<u32>,
    pub crf: Option<f32>,
    pub keyint_sec: u32,
    pub bframes: u8,
    pub lookahead_frames: u16,
    pub preset: String,
    pub aq_mode: u8,
    pub multipass: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecordingMode {
    SameAsStream,
    Independent(VideoEncodeProfile),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputsConfig {
    pub rtmp: [RtmpOutputConfig; 2],
    pub recording: RecordingOutputConfig,
    pub srt: SrtOutputConfig,
    pub ndi: NdiOutputConfig,
    pub sdi: SdiOutputConfig,
    pub hdmi: HdmiOutputConfig,
}

impl OutputsConfig {
    #[must_use]
    pub fn enabled(&self, id: OutputId) -> bool {
        match id {
            OutputId::Rtmp1 => self.rtmp[0].enabled,
            OutputId::Rtmp2 => self.rtmp[1].enabled,
            OutputId::Recorder => self.recording.enabled,
            OutputId::Srt => self.srt.enabled,
            OutputId::Ndi => self.ndi.enabled,
            OutputId::Sdi => self.sdi.enabled,
            OutputId::Hdmi => self.hdmi.enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtmpOutputConfig {
    pub enabled: bool,
    pub name: String,
    pub url: String,
    pub stream_key: SecretString,
    pub rw_timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordingContainer {
    Mkv,
    FragmentedMp4,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingOutputConfig {
    pub enabled: bool,
    pub output_dir: PathBuf,
    pub container: RecordingContainer,
    pub filename_template: String,
    pub min_free_space_mb: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SrtOutputConfig {
    pub enabled: bool,
    pub mode: SrtMode,
    pub address: String,
    pub port: u16,
    pub latency_ms: u32,
    pub passphrase: Option<SecretString>,
    pub stream_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NdiOutputConfig {
    pub enabled: bool,
    pub sender_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdiOutputConfig {
    pub enabled: bool,
    pub target: SdiOutputTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum SdiOutputTarget {
    DeckLink {
        device_index: u32,
        device_persistent_id: Option<i64>,
        duplex_mode: DeckLinkDuplex,
        pixel_format: SdiPixelFormat,
        preroll_frames: u8,
    },
    AjaCorvid {
        device_index: u32,
        device_serial: Option<String>,
        sdi_channel: u8,
        pixel_format: SdiPixelFormat,
        preroll_frames: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HdmiOutputConfig {
    pub enabled: bool,
    pub monitor_index: u32,
    pub audio_device_name: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::sports(FrameRate::Fps50)
    }
}

impl AppConfig {
    /// Offline sports preset. All inputs are synthetic and all sinks start disabled.
    #[must_use]
    pub fn sports(fps: FrameRate) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            project: ProjectConfig {
                fps,
                width: 1920,
                height: 1080,
                slate_image_path: None,
                signal_lost_timeout_ms: 500,
            },
            inputs: ChannelId::ALL.map(|id| InputChannelConfig {
                label: format!("Input {}", id.get() + 1),
                audio_channel_pair: 0,
                source: InputSourceConfig::TestPattern {
                    width: 1920,
                    height: 1080,
                    fps: fps.fps_num(),
                    tone_hz: [440, 660, 880, 1000][id.index()],
                },
            }),
            audio: AudioConfig {
                source: AudioSource::AudioFollowVideo,
                gain_db: 0.0,
                muted: false,
                aac_bitrate_kbps: 256,
            },
            encode: EncodeConfig {
                latency_preset: LatencyPreset::MaxQuality,
                stream: sports_profile(12_000),
                recording_mode: RecordingMode::Independent(sports_profile(25_000)),
            },
            outputs: sports_outputs(),
        }
    }
}

fn sports_profile(bitrate_kbps: u32) -> VideoEncodeProfile {
    VideoEncodeProfile {
        backend: VideoBackend::X264,
        rate_control: RateControl::Cbr,
        bitrate_kbps,
        max_bitrate_kbps: Some(bitrate_kbps),
        vbv_buffer_kbps: Some(2 * bitrate_kbps),
        crf: None,
        keyint_sec: 2,
        bframes: 2,
        lookahead_frames: 40,
        preset: "medium".into(),
        aq_mode: 2,
        multipass: false,
    }
}

fn sports_outputs() -> OutputsConfig {
    OutputsConfig {
        rtmp: [
            ("RTMP 1", "rtmp://localhost/live"),
            ("RTMP 2", "rtmps://localhost/live"),
        ]
        .map(|(name, url)| RtmpOutputConfig {
            enabled: false,
            name: name.into(),
            url: url.into(),
            stream_key: SecretString::default(),
            rw_timeout_ms: 5000,
        }),
        recording: RecordingOutputConfig {
            enabled: false,
            output_dir: "recordings".into(),
            container: RecordingContainer::Mkv,
            filename_template: "SKMIX_%Y%m%d_%H%M%S".into(),
            min_free_space_mb: 500,
        },
        srt: SrtOutputConfig {
            enabled: false,
            mode: SrtMode::Caller,
            address: "127.0.0.1".into(),
            port: 9000,
            latency_ms: 120,
            passphrase: None,
            stream_id: None,
        },
        ndi: NdiOutputConfig {
            enabled: false,
            sender_name: "SKMIX".into(),
        },
        sdi: SdiOutputConfig {
            enabled: false,
            target: SdiOutputTarget::DeckLink {
                device_index: 0,
                device_persistent_id: None,
                duplex_mode: DeckLinkDuplex::Half,
                pixel_format: SdiPixelFormat::V210,
                preroll_frames: 3,
            },
        },
        hdmi: HdmiOutputConfig {
            enabled: false,
            monitor_index: 0,
            audio_device_name: None,
        },
    }
}
