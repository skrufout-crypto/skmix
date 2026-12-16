use super::*;
use skmix_config::AppConfig;

fn options(
    profile: &VideoEncodeProfile,
    compatible: bool,
) -> std::collections::HashMap<&'static str, String> {
    video_options(profile, compatible)
        .unwrap()
        .into_iter()
        .collect()
}

#[test]
fn amf_maps_speed_balanced_quality_and_each_rate_control() {
    let mut p = AppConfig::default().encode.stream;
    p.backend = VideoBackend::Amf;
    p.crf = Some(18.0);
    for (preset, rate, rc) in [
        ("speed", RateControl::Cbr, "cbr"),
        ("balanced", RateControl::Vbr, "vbr_peak"),
        ("quality", RateControl::Cqp, "cqp"),
    ] {
        p.preset = preset.to_owned();
        p.rate_control = rate;
        let map = options(&p, false);
        assert_eq!(map["quality"], preset);
        assert_eq!(map["rc"], rc);
        for k in ["qp_i", "qp_p", "qp_b"] {
            assert_eq!(
                map.get(k).map(String::as_str),
                (rate == RateControl::Cqp).then_some("18")
            );
        }
    }
    p.crf = Some(20.5);
    assert!(video_options(&p, false).is_err());
}

#[test]
fn nvenc_quality_speed_and_compatibility_retry() {
    let mut p = AppConfig::default().encode.stream;
    p.backend = VideoBackend::Nvenc;
    p.preset = "p7".into();
    p.bframes = 3;
    p.lookahead_frames = 32;
    p.aq_mode = 3;
    p.multipass = true;
    let map = options(&p, false);
    assert_eq!(map["preset"], "p7");
    let retry = options(&p, true);
    for (k, v) in [
        ("multipass", "fullres"),
        ("rc-lookahead", "32"),
        ("spatial-aq", "1"),
        ("temporal-aq", "1"),
        ("b_ref_mode", "middle"),
    ] {
        assert_eq!(map[k], v);
        assert!(!retry.contains_key(k));
    }
    p.preset = "p4".into();
    p.bframes = 0;
    p.lookahead_frames = 0;
    p.multipass = false;
    let map = options(&p, false);
    assert_eq!(map["preset"], "p4");
    assert_eq!(map["multipass"], "disabled");
    assert_eq!(map["tune"], "ull");
    assert_eq!(map["delay"], "0");
    assert_eq!(map["zerolatency"], "1");
}

#[test]
fn nvenc_cbr_requests_padding_only_for_native_cbr() {
    let mut profile = AppConfig::default().encode.stream;
    profile.backend = VideoBackend::Nvenc;
    profile.preset = "p4".into();
    profile.rate_control = RateControl::Cbr;
    assert_eq!(options(&profile, false)["cbr_padding"], "1");
    assert!(!options(&profile, true).contains_key("cbr_padding"));
    for mode in [RateControl::Cqp, RateControl::Vbr] {
        profile.rate_control = mode;
        assert!(!options(&profile, false).contains_key("cbr_padding"));
    }
}

#[test]
fn nvenc_ull_requires_no_reordering_and_no_lookahead() {
    let mut profile = AppConfig::default().encode.stream;
    profile.backend = VideoBackend::Nvenc;
    profile.preset = "p7".into();
    for (b, look, compatible) in [(1, 0, false), (0, 1, false), (0, 0, true)] {
        profile.bframes = b;
        profile.lookahead_frames = look;
        let args = options(&profile, compatible);
        for key in ["tune", "delay", "zerolatency"] {
            assert!(!args.contains_key(key));
        }
    }
}

#[test]
fn qsv_lookahead_and_minimum_latency() {
    let mut p = AppConfig::default().encode.stream;
    p.backend = VideoBackend::Qsv;
    p.preset = "fast".into();
    p.rate_control = RateControl::Vbr;
    p.lookahead_frames = 15;
    let map = options(&p, false);
    assert_eq!(map["look_ahead_depth"], "15");
    assert_eq!(map["forced_idr"], "1");
    assert!(!options(&p, true).contains_key("look_ahead"));
    p.rate_control = RateControl::Cbr;
    p.lookahead_frames = 0;
    p.bframes = 0;
    assert_eq!(options(&p, false)["async_depth"], "1");
    p.rate_control = RateControl::Cqp;
    assert!(video_options(&p, false).is_err());
}

#[test]
fn x264_detail_profile_and_constant_quality() {
    let mut p = AppConfig::default().encode.stream;
    p.backend = VideoBackend::X264;
    p.preset = "slow".into();
    p.rate_control = RateControl::Crf;
    p.crf = Some(18.5);
    p.lookahead_frames = 32;
    p.aq_mode = 3;
    let map = options(&p, false);
    for (k, v) in [
        ("preset", "slow"),
        ("crf", "18.5"),
        ("aq-mode", "3"),
        ("mbtree", "1"),
        ("psy-rd", "1.0:0.15"),
    ] {
        assert_eq!(map[k], v);
    }
    assert!(map["x264-params"].contains("force-cfr=1"));
    p.preset = "invalid".into();
    assert!(video_options(&p, false).is_err());
}
