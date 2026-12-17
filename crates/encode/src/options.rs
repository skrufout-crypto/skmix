use skmix_config::{RateControl, VideoBackend, VideoEncodeProfile};
use skmix_core::{FrameRate, MediaError};

#[cfg(test)]
mod tests;

mod negotiation;
pub(crate) use negotiation::{negotiate, Candidate, ORDER};

pub(crate) type Options = Vec<(&'static str, String)>;

/// 2.5 nominal frames, rounded down to whole bytes. Use the actual encode
/// cadence, which may differ from the Program monitor by a factor of two.
pub(crate) fn peak_bytes(kbps: u32, fps: FrameRate) -> u32 {
    kbps.saturating_mul(5_000) / (16 * fps.fps_num())
}

/// Translate profile fields to libavcodec private options. Generic bitrate,
/// VBV, colour and time-base controls are set on `AVCodecContext` separately.
pub(crate) fn video_options(
    p: &VideoEncodeProfile,
    compatible: bool,
) -> Result<Options, MediaError> {
    use RateControl::{Cqp, Crf};
    use VideoBackend::{Amf, Nvenc, Qsv, X264};
    if !(1..=10).contains(&p.keyint_sec)
        || !(500..=150_000).contains(&p.bitrate_kbps)
        || p.bframes > 4
        || p.lookahead_frames > 60
        || p.aq_mode > 3
        || p.crf.is_some_and(|x| !(0.0..=51.0).contains(&x))
        || (p.rate_control == Cqp && p.crf.is_some_and(|x| x.fract() != 0.0))
        || p.max_bitrate_kbps
            .is_some_and(|x| !(500..=150_000).contains(&x))
        || p.vbv_buffer_kbps
            .is_some_and(|x| !(500..=150_000).contains(&x))
    {
        return Err(MediaError::InvalidConfig(
            "encoder profile out of range".into(),
        ));
    }
    if (p.backend != X264 && p.rate_control == Crf) || (p.backend == Qsv && p.rate_control == Cqp) {
        return Err(MediaError::UnsupportedFormat);
    }
    match p.backend {
        X264 => x264(p),
        Nvenc => nvenc(p, compatible),
        Qsv => qsv(p, compatible),
        Amf => amf(p, compatible),
        VideoBackend::MediaFoundation | VideoBackend::Vaapi => system(p, compatible),
        VideoBackend::Auto => Err(MediaError::UnsupportedFormat),
    }
}
fn system(p: &VideoEncodeProfile, compatible: bool) -> Result<Options, MediaError> {
    let cbr = match p.rate_control {
        RateControl::Cbr => true,
        RateControl::Vbr => false,
        _ => return Err(MediaError::UnsupportedFormat),
    };
    if p.backend == VideoBackend::MediaFoundation {
        let mut args = vec![
            ("hw_encoding", "1".into()),
            ("rate_control", if cbr { "cbr" } else { "pc_vbr" }.into()),
        ];
        if !compatible {
            args.push(("scenario", "live_streaming".into()));
        }
        Ok(args)
    } else {
        Ok(vec![("rc_mode", if cbr { "CBR" } else { "VBR" }.into())])
    }
}

fn x264(p: &VideoEncodeProfile) -> Result<Options, MediaError> {
    use RateControl::{Cbr, Cqp, Crf, Vbr};
    let qp = p.crf.unwrap_or(21.0).round().to_string();
    let mut args = Vec::new();
    let preset = p.preset.as_str();
    if !matches!(
        preset,
        "ultrafast"
            | "superfast"
            | "veryfast"
            | "faster"
            | "fast"
            | "medium"
            | "slow"
            | "slower"
            | "veryslow"
            | "placebo"
    ) {
        return Err(MediaError::InvalidConfig("invalid x264 preset".into()));
    }
    args.push(("preset", p.preset.clone()));
    args.push(("forced-idr", "1".into()));
    if p.bframes == 0 && p.lookahead_frames == 0 {
        args.push(("tune", "zerolatency".into()));
    }
    args.push(("rc-lookahead", p.lookahead_frames.to_string()));
    args.push(("aq-mode", p.aq_mode.to_string()));
    args.push(("psy-rd", "1.0:0.15".into()));
    if p.aq_mode == 3 && p.rate_control != Cqp {
        args.push(("aq-strength", "0.9".into()));
        args.push(("deblock", "-1:-1".into()));
    }
    args.push((
        "mbtree",
        u8::from(p.lookahead_frames > 0 && p.rate_control != Cqp).to_string(),
    ));
    let mut params = String::from("force-cfr=1:scenecut=0:open-gop=0:annexb=1");
    if p.rate_control == Cbr {
        // libx264 has no hard access-unit size option. Reduce the I/P QP
        // bias instead of truncating NALs. A new HRD requires a new SPS.
        args.push(("nal-hrd", "cbr".into()));
        params.push_str(":filler=1:ipratio=1.1");
    }
    args.push(("x264-params", params));
    match p.rate_control {
        Crf => args.push(("crf", p.crf.unwrap_or(20.0).to_string())),
        Cqp => args.push(("qp", qp)),
        Cbr | Vbr => {}
    }

    Ok(args)
}

fn nvenc(p: &VideoEncodeProfile, compatible: bool) -> Result<Options, MediaError> {
    use RateControl::{Cbr, Cqp};
    let qp = p.crf.unwrap_or(21.0).round().to_string();
    let mut args = Vec::new();
    let preset = p.preset.as_str();
    let speed = match preset {
        "veryfast" | "fast" | "speed" => "p4",
        "medium" | "balanced" => "p5",
        "slow" | "quality" => "p7",
        v => v,
    };
    if !matches!(speed, "p1" | "p2" | "p3" | "p4" | "p5" | "p6" | "p7") {
        return Err(MediaError::InvalidConfig("invalid NVENC preset".into()));
    }
    args.push(("preset", if compatible { "p4" } else { speed }.into()));
    args.push(("forced-idr", "1".into()));
    args.push((
        "rc",
        match p.rate_control {
            Cbr => "cbr",
            Cqp => "constqp",
            _ => "vbr",
        }
        .into(),
    ));
    if p.rate_control == Cqp {
        args.push(("qp", qp));
    }
    if p.rate_control == Cbr {
        args.push(("strict_gop", "1".into()));
    }
    if !compatible {
        if p.rate_control == Cbr {
            args.push(("cbr_padding", "1".into()));
            args.push(("no-scenecut", "1".into()));
        }
        args.push((
            "multipass",
            if p.multipass { "fullres" } else { "disabled" }.into(),
        ));
        args.push(("rc-lookahead", p.lookahead_frames.to_string()));
        args.push(("spatial-aq", u8::from(p.aq_mode > 0).to_string()));
        if p.aq_mode > 0 {
            args.push(("aq-strength", "8".into()));
        }
        args.push(("temporal-aq", u8::from(p.aq_mode >= 2).to_string()));
        if p.bframes > 1 {
            args.push(("b_ref_mode", "middle".into()));
        }
        if p.bframes == 0 && p.lookahead_frames == 0 {
            args.push(("tune", "ull".into()));
            args.push(("zerolatency", "1".into()));
            args.push(("delay", "0".into()));
        }
    }

    Ok(args)
}

fn qsv(p: &VideoEncodeProfile, compatible: bool) -> Result<Options, MediaError> {
    use RateControl::Vbr;

    let mut args = Vec::new();
    let preset = p.preset.as_str();
    let speed = match preset {
        "p4" | "speed" => "veryfast",
        "p5" | "balanced" => "fast",
        "p7" | "quality" => "slow",
        v => v,
    };
    if !matches!(
        speed,
        "veryfast" | "faster" | "fast" | "medium" | "slow" | "slower" | "veryslow"
    ) {
        return Err(MediaError::InvalidConfig("invalid QSV preset".into()));
    }
    args.push(("preset", speed.into()));
    args.push(("forced_idr", "1".into()));
    if p.rate_control == RateControl::Cbr {
        // FFmpeg translates positive strict_std_compliance into QSV's
        // MFX_CODINGOPTION_ON for NalHrdConformance.
        args.push(("strict", "strict".into()));
        args.push(("adaptive_i", "0".into()));
    }
    if !compatible && p.rate_control == Vbr && p.lookahead_frames > 0 {
        args.push(("look_ahead", "1".into()));
        args.push(("look_ahead_depth", p.lookahead_frames.to_string()));
    }
    if p.lookahead_frames == 0 && p.bframes == 0 {
        args.push(("async_depth", "1".into()));
    }

    Ok(args)
}

fn amf(p: &VideoEncodeProfile, compatible: bool) -> Result<Options, MediaError> {
    use RateControl::{Cbr, Cqp};
    let qp = p.crf.unwrap_or(21.0).round().to_string();
    let mut args = Vec::new();
    let preset = p.preset.as_str();
    let speed = match preset {
        "p4" | "speed" | "veryfast" | "fast" => "speed",
        "p5" | "balanced" | "medium" => "balanced",
        "p7" | "quality" | "slow" => "quality",
        _ => return Err(MediaError::InvalidConfig("invalid AMF preset".into())),
    };
    args.push(("quality", speed.into()));
    args.push(("forced_idr", "1".into()));
    args.push((
        "rc",
        match p.rate_control {
            Cbr => "cbr",
            Cqp => "cqp",
            _ => "vbr_peak",
        }
        .into(),
    ));
    if p.rate_control == Cbr && !compatible {
        args.push(("enforce_hrd", "1".into()));
        args.push(("filler_data", "1".into()));
        args.push(("frame_skipping", "0".into()));
    }
    if p.rate_control == Cqp {
        for name in ["qp_i", "qp_p", "qp_b"] {
            args.push((name, qp.clone()));
        }
    }

    Ok(args)
}
