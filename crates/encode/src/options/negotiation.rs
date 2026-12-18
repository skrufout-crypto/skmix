//! Ordered capability negotiation. No candidate can alter the output dimensions,
//! rate-control family, frame rate or colour contract.
use super::{peak_bytes, video_options, Options, RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{EffectiveEncodeProfile, FrameRate, MediaError};
use VideoBackend::{Amf, Auto, MediaFoundation, Nvenc, Qsv, Vaapi, X264};

pub(crate) const ORDER: &[VideoBackend] = &[
    Nvenc,
    Qsv,
    Amf,
    #[cfg(windows)]
    MediaFoundation,
    #[cfg(target_os = "linux")]
    Vaapi,
    X264,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Usage {
    Shared,
    TransportStream,
    Archive,
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub profile: VideoEncodeProfile,
    pub options: Options,
    pub downgraded: Vec<&'static str>,
    pub usage: Usage,
}

impl Candidate {
    pub fn set_usage(&mut self, usage: Usage, fps: FrameRate) {
        self.usage = usage;
        if self.profile.rate_control != RateControl::Cbr {
            return;
        }
        self.options.retain(|(key, _)| {
            !matches!(
                *key,
                "nal-hrd" | "cbr_padding" | "strict" | "enforce_hrd" | "filler_data"
            )
        });
        if usage == Usage::TransportStream {
            match self.profile.backend {
                X264 => self.options.push(("nal-hrd", "cbr".into())),
                Nvenc if !self.downgraded.contains(&"cbr_padding") => {
                    self.options.push(("cbr_padding", "1".into()));
                }
                Qsv => self.options.push(("strict", "strict".into())),
                Amf => {
                    self.options.push(("enforce_hrd", "1".into()));
                    self.options.push(("filler_data", "1".into()));
                }
                _ => {}
            }
        }
        self.limit_vbv();
        self.bound_peak(fps);
    }

    pub fn limit_vbv(&mut self) {
        let p = &mut self.profile;
        if self.usage == Usage::Shared && p.rate_control == RateControl::Cbr {
            let target = p.bitrate_kbps;
            p.vbv_buffer_kbps = Some(
                p.vbv_buffer_kbps
                    .unwrap_or(target)
                    .clamp(target, target * 3 / 2),
            );
        }
    }

    /// AMF exposes a per-access-unit limit. x264 and QSV expose the initial
    /// CPB credit (first IDR only). Intel's `MaxFrameSizeI` is ignored in CBR
    /// and the `FFmpeg` NVENC wrapper does not consume `rc_init_occupancy`.
    pub fn bound_peak(&mut self, fps: FrameRate) {
        if self.profile.rate_control != RateControl::Cbr {
            return;
        }
        let bits = peak_bytes(self.profile.bitrate_kbps, fps) * 8;
        let (key, value) = match self.profile.backend {
            Qsv | X264 => {
                let vbv = self
                    .profile
                    .vbv_buffer_kbps
                    .unwrap_or(self.profile.bitrate_kbps);
                ("rc_init_occupancy", bits.min(vbv * 1000))
            }
            Amf => ("max_au_size", bits),
            _ => return,
        };
        if self.downgraded.contains(&key) {
            return;
        }
        self.options.retain(|(k, _)| *k != key);
        self.options.push((key, value.to_string()));
    }

    pub fn effective(&self) -> EffectiveEncodeProfile {
        let p = &self.profile;
        let backend = match p.backend {
            Nvenc => "NVENC",
            Qsv => "QSV",
            Amf => "AMF",
            MediaFoundation => "MF H.264",
            Vaapi => "VAAPI",
            X264 => "x264",
            Auto => unreachable!("Auto is resolved before opening"),
        };
        let preset = self
            .options
            .iter()
            .find(|(k, _)| matches!(*k, "preset" | "quality" | "scenario"))
            .map_or_else(|| "default".into(), |(_, value)| value.clone());
        let mut options = self.options.clone();
        options.push(("bframes", p.bframes.to_string()));
        if matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr) {
            options.push(("bitrate_kbps", p.bitrate_kbps.to_string()));
            options.push((
                "max_bitrate_kbps",
                p.max_bitrate_kbps
                    .unwrap_or(p.bitrate_kbps * 2)
                    .max(p.bitrate_kbps)
                    .to_string(),
            ));
            options.push((
                "vbv_buffer_kbps",
                p.vbv_buffer_kbps.unwrap_or(p.bitrate_kbps * 2).to_string(),
            ));
        }
        if self.usage == Usage::TransportStream && p.rate_control == RateControl::Cbr {
            options.push(("cbr_filler", "H.264 type 12 if needed".into()));
        }
        EffectiveEncodeProfile {
            backend,
            preset,
            downgraded: self.downgraded.clone(),
            options,
        }
    }
    fn remove(&mut self, flag: &'static str, label: &'static str) {
        if let Some(i) = self.options.iter().position(|(key, _)| *key == flag) {
            let (_, value) = self.options.remove(i);
            if value != "0" && value != "disabled" {
                self.drop_label(label);
            }
        }
    }
    pub fn drop_label(&mut self, label: &'static str) {
        if !self.downgraded.contains(&label) {
            self.downgraded.push(label);
        }
    }

    fn relax(&mut self, step: u8) -> Result<(), MediaError> {
        match step {
            1 => {
                self.remove("rc_init_occupancy", "rc_init_occupancy");
                self.remove("max_au_size", "max_au_size");
                self.remove("b_ref_mode", "b_ref_mode");
            }
            2 => {
                self.remove("multipass", "multipass");
                self.profile.multipass = false;
            }
            3 => {
                self.remove("temporal-aq", "temporal_aq");
                self.remove("rc-lookahead", "rc-lookahead");
                self.remove("look_ahead", "rc-lookahead");
                self.remove("look_ahead_depth", "rc-lookahead");
                self.profile.lookahead_frames = 0;
                self.profile.aq_mode = self.profile.aq_mode.min(1);
            }
            _ => {
                if self.profile.bframes > 0 {
                    self.drop_label("bframes");
                }
                self.profile.bframes = 0;
                self.profile.aq_mode = 0;
                self.profile.preset = match self.profile.backend {
                    Nvenc => "p4",
                    Amf | Qsv => "balanced",
                    _ => "default",
                }
                .into();
                let basic = video_options(&self.profile, true)?;
                for (key, value) in self.options.clone() {
                    if value != "0" && !basic.iter().any(|(k, v)| *k == key && v == &value) {
                        self.drop_label(key);
                    }
                }
                self.options = basic;
            }
        }
        Ok(())
    }
}

fn candidates<T>(
    p: &VideoEncodeProfile,
    fps: FrameRate,
    mut open: impl FnMut(Candidate) -> Result<T, MediaError>,
) -> Result<T, MediaError> {
    let mut profile = p.clone();
    profile.normalize_cbr();
    let mut candidate = Candidate {
        options: video_options(&profile, false)?,
        profile,
        downgraded: Vec::new(),
        usage: Usage::Shared,
    };
    candidate.bound_peak(fps);
    let mut result = open(candidate.clone());
    if p.backend == X264 {
        return result;
    }
    for step in 1..=4 {
        if matches!(result, Ok(_) | Err(MediaError::DeviceUnavailable)) {
            break;
        }
        let previous = (candidate.profile.bframes, candidate.options.clone());
        candidate.relax(step)?;
        if previous.0 != candidate.profile.bframes || previous.1 != candidate.options {
            result = open(candidate.clone());
        }
    }
    result
}

fn select<T>(
    requested: &VideoEncodeProfile,
    fps: FrameRate,
    order: &[VideoBackend],
    mut open: impl FnMut(Candidate) -> Result<T, MediaError>,
) -> Result<T, MediaError> {
    if requested.backend != Auto {
        return candidates(requested, fps, open);
    }
    let mut last = MediaError::DeviceUnavailable;
    for &backend in order {
        let mut profile = requested.clone();
        profile.backend = backend;
        if backend == X264 {
            if requested.preset == "p7" && requested.lookahead_frames == 28 {
                profile.lookahead_frames = 32;
            }
            profile.preset = if requested.preset == "p7" {
                "medium"
            } else {
                "veryfast"
            }
            .into();
        }
        match candidates(&profile, fps, &mut open) {
            Ok(encoder) => return Ok(encoder),
            Err(error) => {
                tracing::debug!(?backend,%error,"Auto encoder unavailable");
                last = error;
            }
        }
    }
    Err(last)
}

pub(crate) fn negotiate<T>(
    requested: &VideoEncodeProfile,
    fps: FrameRate,
    open: impl FnMut(Candidate) -> Result<T, MediaError>,
) -> Result<T, MediaError> {
    select(requested, fps, ORDER, open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skmix_config::AppConfig;

    #[test]
    fn pascal_keeps_accepted_quality_flags() {
        let mut p = AppConfig::default().encode.stream;
        p.backend = Nvenc;
        p.bframes = 3;
        p.preset = "p7".into();
        p.multipass = true;
        p.aq_mode = 3;
        p.lookahead_frames = 24;
        let mut attempts = 0;
        let effective = negotiate(&p, FrameRate::Fps60, |c| {
            attempts += 1;
            if c.options
                .iter()
                .any(|(k, _)| matches!(*k, "multipass" | "b_ref_mode"))
            {
                Err(MediaError::UnsupportedFormat)
            } else {
                Ok(c.effective())
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(effective.backend, "NVENC");
        assert_eq!(effective.preset, "p7");
        assert_eq!(effective.downgraded, ["b_ref_mode", "multipass"]);
        assert!(effective.options.contains(&("temporal-aq", "1".into())));
    }

    #[test]
    fn old_device_can_reject_lookahead_and_bframes() {
        let mut p = AppConfig::default().encode.stream;
        p.backend = Nvenc;
        p.bframes = 2;
        p.preset = "p7".into();
        p.aq_mode = 3;
        p.lookahead_frames = 32;
        let effective = negotiate(&p, FrameRate::Fps60, |c| {
            if c.profile.bframes > 0 {
                Err(MediaError::UnsupportedFormat)
            } else {
                Ok(c.effective())
            }
        })
        .unwrap();
        assert_eq!(effective.preset, "p4");
        for key in ["bframes", "rc-lookahead", "temporal_aq", "preset"] {
            assert!(effective.downgraded.contains(&key));
        }
    }

    #[test]
    fn hardware_order_and_explicit_choice_are_distinct() {
        let mut p = AppConfig::default().encode.stream;
        p.preset = "veryfast".into();
        p.backend = Auto;
        p.rate_control = RateControl::Cbr;
        for chosen in [MediaFoundation, Vaapi, X264] {
            let mut tried = Vec::new();
            let order = [Nvenc, Qsv, Amf, MediaFoundation, Vaapi, X264];
            let c = select(&p, FrameRate::Fps60, &order, |c| {
                tried.push(c.profile.backend);
                if c.profile.backend == chosen {
                    Ok(c)
                } else {
                    Err(MediaError::DeviceUnavailable)
                }
            })
            .unwrap();
            assert_eq!(
                tried,
                order[..=order.iter().position(|&b| b == chosen).unwrap()]
            );
            match chosen {
                MediaFoundation => assert!(c.options.contains(&("hw_encoding", "1".into()))),
                Vaapi => assert!(c.options.contains(&("rc_mode", "CBR".into()))),
                X264 => assert_eq!(c.effective().preset, "veryfast"),
                _ => unreachable!(),
            }
        }
        p.backend = Nvenc;
        assert!(negotiate(&p, FrameRate::Fps60, |c| {
            assert_eq!(c.profile.backend, Nvenc);
            Err::<(), _>(MediaError::DeviceUnavailable)
        })
        .is_err());
    }
}
