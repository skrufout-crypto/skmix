//! Collect independent configuration issues before opening devices or sockets.

use std::net::Ipv6Addr;

use thiserror::Error;

use crate::{
    AppConfig, AudioSource, ChannelId, InputSourceConfig, RateControl, RecordingMode,
    SdiOutputTarget, SecretString, SrtMode, VideoBackend, VideoEncodeProfile, SCHEMA_VERSION,
};

/// A zero-based field path and a diagnostic that never echoes user data.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{path}: {message}")]
pub struct ConfigError {
    pub path: String,
    pub message: String,
}

impl AppConfig {
    /// Validate the complete typed session without hardware or network access.
    ///
    /// # Errors
    /// Returns every failed field check and every conflicting SDI assignment.
    pub fn validate(&self) -> Result<(), Vec<ConfigError>> {
        let mut checks = Checks::default();
        checks.require(
            self.schema_version == SCHEMA_VERSION,
            "schema_version",
            "expected schema version 1",
        );
        checks.require(self.project.width == 1920, "project.width", "expected 1920");
        checks.require(
            self.project.height == 1080,
            "project.height",
            "expected 1080",
        );
        for (index, input) in self.inputs.iter().enumerate() {
            checks.range(
                format!("inputs[{index}].audio_channel_pair"),
                input.audio_channel_pair,
                0,
                7,
            );
            checks.input(index, &input.source);
        }
        if let AudioSource::Channel(id) = self.audio.source {
            checks.require(
                ChannelId::new(id).is_ok(),
                "audio.source",
                "expected channel index 0..=3",
            );
        }
        checks.range("audio.gain_db", self.audio.gain_db, -60.0, 12.0);
        checks.range(
            "audio.aac_bitrate_kbps",
            self.audio.aac_bitrate_kbps,
            128,
            320,
        );
        for (i, input) in self.audio.inputs.iter().enumerate() {
            checks.range(
                format!("audio.inputs[{i}].gain_db"),
                input.gain_db,
                -60.0,
                12.0,
            );
        }
        for (i, bus) in self.audio.buses.iter().enumerate() {
            checks.range(
                format!("audio.buses[{i}].gain_db"),
                bus.gain_db,
                -60.0,
                12.0,
            );
            checks.range(
                format!("audio.buses[{i}].target_lufs"),
                bus.target_lufs,
                -36.0,
                -6.0,
            );
        }
        checks.profile("encode.stream", &self.encode.stream);
        if let RecordingMode::Independent(profile) = &self.encode.recording_mode {
            checks.profile("encode.recording_mode.Independent", profile);
        }
        for (index, output) in self.outputs.rtmp.iter().enumerate() {
            checks.require(
                valid_rtmp_url(&output.url),
                format!("outputs.rtmp[{index}].url"),
                "expected rtmp:// or rtmps:// with a valid host and optional port",
            );
        }
        let srt = &self.outputs.srt;
        checks.srt(
            "outputs.srt",
            srt.mode,
            &srt.address,
            srt.port,
            srt.passphrase.as_ref(),
        );
        checks.sdi(&self.outputs.sdi.target, self.outputs.sdi.enabled);
        if checks.errors.is_empty() {
            Ok(())
        } else {
            Err(checks.errors)
        }
    }
}

#[derive(Default)]
struct Checks<'a> {
    errors: Vec<ConfigError>,
    assignments: Vec<(String, Port<'a>)>,
}

impl<'a> Checks<'a> {
    fn require(&mut self, valid: bool, path: impl Into<String>, message: impl Into<String>) {
        if !valid {
            self.errors.push(ConfigError {
                path: path.into(),
                message: message.into(),
            });
        }
    }

    fn range<T: Copy + PartialOrd + std::fmt::Display>(
        &mut self,
        path: impl Into<String>,
        value: T,
        min: T,
        max: T,
    ) {
        if !(min..=max).contains(&value) {
            self.errors.push(ConfigError {
                path: path.into(),
                message: format!("expected {min}..={max}"),
            });
        }
    }

    fn profile(&mut self, path: &str, profile: &VideoEncodeProfile) {
        for (field, bitrate) in [
            ("bitrate_kbps", Some(profile.bitrate_kbps)),
            ("max_bitrate_kbps", profile.max_bitrate_kbps),
            ("vbv_buffer_kbps", profile.vbv_buffer_kbps),
        ] {
            if let Some(value) = bitrate {
                self.range(format!("{path}.{field}"), value, 500, 150_000);
            }
        }
        if let Some(crf) = profile.crf {
            self.require(
                (0.0..=51.0).contains(&crf)
                    && (profile.rate_control != RateControl::Cqp || crf.fract() == 0.0),
                format!("{path}.crf"),
                "expected 0..51 and an integer for CQP",
            );
        }
        self.range(format!("{path}.aq_mode"), profile.aq_mode, 0, 3);
        self.require(
            !matches!(
                (profile.backend, profile.rate_control),
                (VideoBackend::Qsv, RateControl::Cqp)
                    | (
                        VideoBackend::Nvenc | VideoBackend::Qsv | VideoBackend::Amf,
                        RateControl::Crf
                    )
            ),
            format!("{path}.rate_control"),
            "rate control unsupported by selected backend",
        );
        self.range(format!("{path}.keyint_sec"), profile.keyint_sec, 1, 10);
        self.range(format!("{path}.bframes"), profile.bframes, 0, 4);
        self.range(
            format!("{path}.lookahead_frames"),
            profile.lookahead_frames,
            0,
            60,
        );
    }

    fn srt(
        &mut self,
        path: &str,
        mode: SrtMode,
        address: &str,
        port: u16,
        passphrase: Option<&SecretString>,
    ) {
        if mode == SrtMode::Caller {
            self.require(
                !address.trim().is_empty(),
                format!("{path}.address"),
                "caller requires an address",
            );
        }
        self.range(format!("{path}.port"), port, 1, u16::MAX);
        if let Some(secret) = passphrase {
            self.require(
                (10..=79).contains(&secret.expose_secret().chars().count()),
                format!("{path}.passphrase"),
                "expected 10..=79 characters",
            );
        }
    }

    fn input(&mut self, index: usize, source: &'a InputSourceConfig) {
        let path = format!("inputs[{index}].source");
        match source {
            InputSourceConfig::Srt {
                mode,
                address,
                port,
                passphrase,
                ..
            } => {
                self.srt(&path, *mode, address, *port, passphrase.as_ref());
            }
            InputSourceConfig::DeckLink {
                device_index,
                device_persistent_id,
                ..
            } => {
                self.assign(path, Port::DeckLink(*device_index, *device_persistent_id));
            }
            InputSourceConfig::AjaCorvid {
                device_index,
                device_serial,
                sdi_channel,
                ..
            } => {
                self.assign(
                    path,
                    Port::Aja(*device_index, device_serial.as_deref(), *sdi_channel),
                );
            }
            InputSourceConfig::TestPattern {
                width, height, fps, ..
            }
            | InputSourceConfig::CaptureDevice {
                width, height, fps, ..
            } => {
                for (field, value) in [("width", width), ("height", height), ("fps", fps)] {
                    self.require(
                        *value > 0,
                        format!("{path}.{field}"),
                        "expected a positive value",
                    );
                }
            }
            InputSourceConfig::Disabled
            | InputSourceConfig::Png { .. }
            | InputSourceConfig::Mp4Loop { .. }
            | InputSourceConfig::H264Stream { .. }
            | InputSourceConfig::Ndi { .. } => {}
        }
    }

    fn sdi(&mut self, target: &'a SdiOutputTarget, enabled: bool) {
        let (port, preroll) = match target {
            SdiOutputTarget::DeckLink {
                device_index,
                device_persistent_id,
                preroll_frames,
                ..
            } => (
                Port::DeckLink(*device_index, *device_persistent_id),
                *preroll_frames,
            ),
            SdiOutputTarget::AjaCorvid {
                device_index,
                device_serial,
                sdi_channel,
                preroll_frames,
                ..
            } => (
                Port::Aja(*device_index, device_serial.as_deref(), *sdi_channel),
                *preroll_frames,
            ),
        };
        self.range("outputs.sdi.target.preroll_frames", preroll, 2, 5);
        if enabled {
            self.assign("outputs.sdi.target".into(), port);
        } else {
            self.check_port("outputs.sdi.target", port);
        }
    }

    fn check_port(&mut self, path: &str, port: Port<'_>) {
        if let Port::Aja(_, serial, channel) = port {
            self.range(format!("{path}.sdi_channel"), channel, 1, 8);
            if let Some(id) = serial {
                self.require(
                    !id.trim().is_empty(),
                    format!("{path}.device_serial"),
                    "expected a nonempty serial number",
                );
            }
        }
    }

    fn assign(&mut self, path: String, port: Port<'a>) {
        self.check_port(&path, port);
        for (previous, other) in &self.assignments {
            if port.conflicts_with(*other) {
                let device = match port {
                    Port::DeckLink(..) => "DeckLink subdevice".into(),
                    Port::Aja(_, _, channel) => format!("AjaCorvid channel {channel}"),
                };
                self.errors.push(ConfigError {
                    path: path.clone(),
                    message: format!("{device} conflicts with {previous}"),
                });
            }
        }
        self.assignments.push((path, port));
    }
}

#[derive(Clone, Copy)]
enum Port<'a> {
    DeckLink(u32, Option<i64>),
    Aja(u32, Option<&'a str>, u8),
}

impl Port<'_> {
    // Either identity is sufficient. Two absent persistent IDs do not match.
    fn conflicts_with(self, other: Self) -> bool {
        match (self, other) {
            (Self::DeckLink(a, id_a), Self::DeckLink(b, id_b)) => {
                a == b || (id_a.is_some() && id_a == id_b)
            }
            (Self::Aja(a, id_a, ch_a), Self::Aja(b, id_b, ch_b)) => {
                ch_a == ch_b
                    && (a == b || (id_a.is_some() && id_a.map(str::trim) == id_b.map(str::trim)))
            }
            _ => false,
        }
    }
}

fn valid_rtmp_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("rtmp://")
        .or_else(|| url.strip_prefix("rtmps://"))
    else {
        return false;
    };
    if rest
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let endpoint = authority.rsplit('@').next().unwrap_or_default();
    let valid_port = |text: &str| {
        text.bytes().all(|c| c.is_ascii_digit()) && text.parse::<u16>().is_ok_and(|port| port > 0)
    };
    if let Some(ipv6) = endpoint.strip_prefix('[') {
        return ipv6.split_once(']').is_some_and(|(address, suffix)| {
            address.parse::<Ipv6Addr>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(valid_port))
        });
    }
    let (host, port) = endpoint
        .split_once(':')
        .map_or((endpoint, None), |(h, p)| (h, Some(p)));
    !host.is_empty() && !host.contains(['[', ']']) && port.is_none_or(valid_port)
}
