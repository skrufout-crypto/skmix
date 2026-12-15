use crate::{AppConfig, FrameRate};

/// Generate a ready-to-load TOML session. Examples are complete replacements
/// for the fields of one [inputs.source] table, never extra active inputs.
///
/// # Panics
/// Only if a built-in configuration cannot be represented in TOML.
#[must_use]
pub fn sports_template(fps: FrameRate) -> String {
    let body = toml::to_string_pretty(&AppConfig::sports(fps))
        .expect("built-in sports sessions are TOML serializable");
    let rate = fps.fps_num();
    format!(
        r#"# SKMIX  •  1080p{rate}  •  BT.709  •  stereo 48 kHz
# All outputs are disabled. Keep keys in a private copy outside this repository.
# Replace the contents of ONE [inputs.source] table with ONE example below.
#
# Blackmagic DeckLink Duo 2 / Quad 2
# kind = "DeckLink"
# device_index = 0
# duplex_mode = "Half"
# pixel_format = "V210"
#
# AJA Corvid 44 / 88
# kind = "AjaCorvid"
# device_index = 0
# sdi_channel = 1
# multi_format = true
# pixel_format = "Uyvy8"
#
# AJA U-TAP / USB capture
# kind = "CaptureDevice"
# device_name_or_id = "AJA U-TAP"
# preferred_format = "AutoUncompressedFirst"
# width = 1920
# height = 1080
# fps = {rate}
#
# NDI
# kind = "Ndi"
# source_name = "CAMERA-PC (CAM 1)"
# allow_low_bandwidth = false
#
# SRT
# kind = "Srt"
# mode = "Caller"
# address = "192.0.2.10"
# port = 9000
# latency_ms = 120

{body}"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InputSourceConfig;

    #[test]
    fn commented_examples_can_replace_a_source() {
        let template = sports_template(FrameRate::Fps60);
        let mut count = 0;
        for block in template.split("\n#\n").filter(|s| s.contains("# kind = ")) {
            let code: String = block
                .lines()
                .skip(1)
                .map_while(|line| line.strip_prefix("# "))
                .collect::<Vec<_>>()
                .join("\n");
            let source: InputSourceConfig = toml::from_str(&code).unwrap();
            let mut session = AppConfig::default();
            session.inputs[0].source = source;
            session.validate().unwrap();
            count += 1;
        }
        assert_eq!(count, 5);
    }

    #[test]
    fn checked_in_sessions_match_the_generator() {
        for (rate, file) in [
            (
                FrameRate::Fps50,
                include_str!("../../../configs/default_sports_1080p50.toml"),
            ),
            (
                FrameRate::Fps60,
                include_str!("../../../configs/default_sports_1080p60.toml"),
            ),
        ] {
            assert_eq!(file, sports_template(rate));
            toml::from_str::<AppConfig>(file)
                .unwrap()
                .validate()
                .unwrap();
        }
    }
}
