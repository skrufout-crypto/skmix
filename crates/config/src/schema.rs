//! Versioned, hardware-independent session data. No SDK probing during parsing.

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{AudioBusId, AudioConfig, ChannelId, FrameRate, OutputId};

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
#[serde(from = "WireEncode")]
pub struct EncodeConfig {
    pub latency_preset: LatencyPreset,
    #[serde(skip_serializing_if = "StreamFpsMode::is_native")]
    pub stream_fps_mode: StreamFpsMode,
    #[serde(skip_serializing_if = "DitherMode::is_off")]
    pub stream_dither: DitherMode,
    /// Only the independent recording lane has its own NV12 conversion.
    #[serde(skip_serializing_if = "DitherMode::is_ordered")]
    pub record_dither: DitherMode,
    pub stream: VideoEncodeProfile,
    pub recording_mode: RecordingMode,
}

/// Quantization of the GPU mixer output. No frame-dependent noise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DitherMode {
    Off,
    StaticOrdered,
}

impl DitherMode {
    // Omit defaults so old v1 readers with deny_unknown_fields still load
    // the built-in sessions and files saved without explicit overrides.
    #[must_use]
    pub const fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }

    #[must_use]
    pub const fn is_ordered(&self) -> bool {
        matches!(self, Self::StaticOrdered)
    }
}

/// Applies only to the shared stream encoder (including `SameAsStream`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamFpsMode {
    #[default]
    ProjectNative,
    HalfRateDecimate,
    /// Experimental GPU path retained for sessions saved by earlier versions.
    /// The standard operator controls do not offer it for new selections.
    HalfRateBlend,
}

impl StreamFpsMode {
    #[must_use]
    pub const fn is_native(&self) -> bool {
        matches!(self, Self::ProjectNative)
    }

    /// Runtime compatibility includes experimental modes from saved sessions.
    #[must_use]
    pub const fn supports(self, project: FrameRate) -> bool {
        self.is_native() || matches!(project, FrameRate::Fps50 | FrameRate::Fps60)
    }

    /// Invalid half-rate combinations are rejected during validation.
    #[must_use]
    pub const fn output_fps(self, project: FrameRate) -> FrameRate {
        match (self, project) {
            (Self::ProjectNative, _) => project,
            (_, FrameRate::Fps50 | FrameRate::Fps25) => FrameRate::Fps25,
            (_, FrameRate::Fps60 | FrameRate::Fps30) => FrameRate::Fps30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LatencyPreset {
    Low,
    Balanced,
    MaxQuality,
    SportsDetail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoBackend {
    Auto,
    X264,
    Nvenc,
    Qsv,
    Amf,
    MediaFoundation,
    Vaapi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateControl {
    Cbr,
    Vbr,
    Crf,
    Cqp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoEncodeProfile {
    pub backend: VideoBackend,
    pub rate_control: RateControl,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: Option<u32>,
    pub vbv_buffer_kbps: Option<u32>,
    /// Only an explicit opt-in permits a custom CBR buffer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_vbv: bool,
    /// CRF, or the constant quantizer when using CQP.
    #[serde(alias = "qp")]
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

// Keep the public concrete profile and existing serialized files stable.
// Only omitted fields inherit latency defaults. An explicit zero or false
// must survive a round trip, including the independent recording profile.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEncode {
    latency_preset: LatencyPreset,
    #[serde(default)]
    stream_fps_mode: StreamFpsMode,
    #[serde(default = "stream_dither")]
    stream_dither: DitherMode,
    #[serde(default = "record_dither")]
    record_dither: DitherMode,
    stream: WireProfile,
    recording_mode: WireRecording,
}

const fn stream_dither() -> DitherMode {
    DitherMode::Off
}

const fn record_dither() -> DitherMode {
    DitherMode::StaticOrdered
}

#[derive(Deserialize)]
enum WireRecording {
    SameAsStream,
    Independent(WireProfile),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireProfile {
    backend: VideoBackend,
    rate_control: RateControl,
    bitrate_kbps: u32,
    max_bitrate_kbps: Option<u32>,
    vbv_buffer_kbps: Option<u32>,
    #[serde(default)]
    manual_vbv: bool,
    #[serde(alias = "qp")]
    crf: Option<f32>,
    keyint_sec: u32,
    bframes: Option<u8>,
    lookahead_frames: Option<u16>,
    preset: Option<String>,
    aq_mode: Option<u8>,
    multipass: Option<bool>,
}

impl LatencyPreset {
    fn defaults(self, backend: VideoBackend) -> (u8, u16, u8, &'static str, bool) {
        let (bframes, lookahead, aq, level) = match self {
            Self::Low => (0, 0, 0, 0),
            Self::Balanced => (2, 15, 2, 1),
            // NV_ENC_RC_PARAMS limits depth to 31 minus the B-frame count.
            Self::SportsDetail if matches!(backend, VideoBackend::Nvenc | VideoBackend::Auto) => {
                (3, 28, 3, 2)
            }
            Self::MaxQuality | Self::SportsDetail => (3, 32, 3, 2),
        };
        let presets = match backend {
            VideoBackend::Auto if self == Self::SportsDetail => ["p4", "p5", "p7"],
            VideoBackend::Nvenc => ["p4", "p5", "p7"],
            VideoBackend::Auto | VideoBackend::X264 | VideoBackend::Qsv => {
                ["veryfast", "fast", "medium"]
            }
            VideoBackend::Amf | VideoBackend::MediaFoundation | VideoBackend::Vaapi => {
                ["speed", "balanced", "quality"]
            }
        };
        let preset = presets[level];
        (bframes, lookahead, aq, preset, preset == "p7")
    }
}

impl WireProfile {
    fn resolve(self, latency: LatencyPreset) -> VideoEncodeProfile {
        let (bframes, lookahead, aq, preset, multipass) = latency.defaults(self.backend);
        let mut profile = VideoEncodeProfile {
            backend: self.backend,
            rate_control: self.rate_control,
            bitrate_kbps: self.bitrate_kbps,
            max_bitrate_kbps: self.max_bitrate_kbps,
            vbv_buffer_kbps: self.vbv_buffer_kbps,
            manual_vbv: self.manual_vbv,
            crf: self.crf,
            keyint_sec: self.keyint_sec,
            bframes: self.bframes.unwrap_or(bframes),
            lookahead_frames: self.lookahead_frames.unwrap_or(lookahead),
            preset: self.preset.unwrap_or_else(|| preset.into()),
            aq_mode: self.aq_mode.unwrap_or(aq),
            multipass: self.multipass.unwrap_or(multipass),
        };
        profile.normalize_cbr();
        profile
    }
}

impl From<WireEncode> for EncodeConfig {
    fn from(raw: WireEncode) -> Self {
        let latency_preset = raw.latency_preset;
        Self {
            latency_preset,
            stream_fps_mode: raw.stream_fps_mode,
            stream_dither: raw.stream_dither,
            record_dither: raw.record_dither,
            stream: raw.stream.resolve(latency_preset),
            recording_mode: match raw.recording_mode {
                WireRecording::SameAsStream => RecordingMode::SameAsStream,
                WireRecording::Independent(p) => {
                    RecordingMode::Independent(p.resolve(latency_preset))
                }
            },
        }
    }
}

impl VideoEncodeProfile {
    /// Apply a UI selection. File loading instead preserves explicit values
    /// and uses the same defaults only for omitted quality settings.
    pub fn apply_latency_preset(&mut self, latency: LatencyPreset) {
        let (bframes, lookahead, aq, preset, multipass) = latency.defaults(self.backend);
        self.bframes = bframes;
        self.lookahead_frames = lookahead;
        self.aq_mode = aq;
        self.preset = preset.into();
        self.multipass = multipass;
        if latency == LatencyPreset::SportsDetail {
            self.rate_control = RateControl::Cbr;
            self.manual_vbv = false;
            self.crf = None;
            self.keyint_sec = 2;
            self.normalize_cbr();
        }
    }
}

impl EncodeConfig {
    /// Apply a complete broadcast profile without altering the selected
    /// backend, bitrate, frame-rate mode or independent recording settings.
    pub fn apply_sports_detail(&mut self) {
        self.latency_preset = LatencyPreset::SportsDetail;
        self.stream.apply_latency_preset(self.latency_preset);
    }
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
    #[serde(default)]
    pub audio_bus: AudioBusId,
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
    #[serde(default)]
    pub audio_bus: AudioBusId,
    pub enabled: bool,
    pub output_dir: PathBuf,
    pub container: RecordingContainer,
    pub filename_template: String,
    pub min_free_space_mb: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SrtOutputConfig {
    #[serde(default)]
    pub audio_bus: AudioBusId,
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
    #[serde(default)]
    pub audio_bus: AudioBusId,
    pub enabled: bool,
    pub sender_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdiOutputConfig {
    #[serde(default)]
    pub audio_bus: AudioBusId,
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
    #[serde(default)]
    pub audio_bus: AudioBusId,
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
            audio: AudioConfig::default(),
            encode: EncodeConfig {
                latency_preset: LatencyPreset::MaxQuality,
                stream_fps_mode: StreamFpsMode::ProjectNative,
                stream_dither: stream_dither(),
                record_dither: record_dither(),
                stream: sports_profile(12_000),
                recording_mode: RecordingMode::Independent(sports_profile(25_000)),
            },
            outputs: sports_outputs(),
        }
    }
}

fn sports_profile(bitrate_kbps: u32) -> VideoEncodeProfile {
    VideoEncodeProfile {
        backend: VideoBackend::Auto,
        rate_control: RateControl::Cbr,
        bitrate_kbps,
        max_bitrate_kbps: Some(bitrate_kbps),
        vbv_buffer_kbps: Some(bitrate_kbps),
        manual_vbv: false,
        crf: None,
        keyint_sec: 2,
        bframes: 3,
        lookahead_frames: 32,
        preset: "medium".into(),
        aq_mode: 3,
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
            audio_bus: AudioBusId::Master,
            enabled: false,
            name: name.into(),
            url: url.into(),
            stream_key: SecretString::default(),
            rw_timeout_ms: 5000,
        }),
        recording: RecordingOutputConfig {
            audio_bus: AudioBusId::Master,
            enabled: false,
            output_dir: "recordings".into(),
            container: RecordingContainer::Mkv,
            filename_template: "SKMIX_%Y%m%d_%H%M%S".into(),
            min_free_space_mb: 500,
        },
        srt: SrtOutputConfig {
            audio_bus: AudioBusId::Master,
            enabled: false,
            mode: SrtMode::Caller,
            address: "127.0.0.1".into(),
            port: 9000,
            latency_ms: 120,
            passphrase: None,
            stream_id: None,
        },
        ndi: NdiOutputConfig {
            audio_bus: AudioBusId::Master,
            enabled: false,
            sender_name: "SKMIX".into(),
        },
        sdi: SdiOutputConfig {
            audio_bus: AudioBusId::Master,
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
            audio_bus: AudioBusId::Master,
            enabled: false,
            monitor_index: 0,
            audio_device_name: None,
        },
    }
}
