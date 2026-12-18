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
fn nvenc_cbr_requests_padding_only_for_strict_ts() {
    let mut profile = AppConfig::default().encode.stream;
    profile.backend = VideoBackend::Nvenc;
    profile.preset = "p4".into();
    profile.rate_control = RateControl::Cbr;
    let mut ts = negotiate(&profile, FrameRate::Fps50, Ok).unwrap();
    ts.set_usage(Usage::TransportStream, FrameRate::Fps50);
    assert!(ts.options.contains(&("cbr_padding", "1".into())));
    assert!(!options(&profile, false).contains_key("cbr_padding"));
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

#[test]
fn shared_vbv_is_bounded_even_for_legacy_manual_limits() {
    let mut profile = AppConfig::default().encode.stream;
    profile.backend = VideoBackend::X264;
    profile.preset = "veryfast".into();
    profile.manual_vbv = true;
    for (vbv, capped) in [(500, 8000), (8500, 8500), (16_000, 12_000)] {
        profile.vbv_buffer_kbps = Some(vbv);
        profile.set_bitrate_kbps(8000).unwrap();
        let mut candidate = negotiate(&profile, FrameRate::Fps60, Ok).unwrap();
        candidate.set_usage(Usage::Shared, FrameRate::Fps60);
        assert_eq!(candidate.profile.vbv_buffer_kbps, Some(capped));
        assert_eq!(candidate.profile.max_bitrate_kbps, Some(8000));
        let mut archive = negotiate(&profile, FrameRate::Fps60, Ok).unwrap();
        archive.set_usage(Usage::Archive, FrameRate::Fps60);
        assert_eq!(archive.profile.vbv_buffer_kbps, Some(vbv));
    }
}

#[test]
fn sports_cbr_disables_scenecut_and_hrd_through_auto_fallback() {
    let mut cfg = AppConfig::default().encode;
    cfg.apply_sports_detail();
    let effective = |backend| {
        negotiate(&cfg.stream, FrameRate::Fps25, |c| {
            if c.profile.backend == backend {
                Ok(c.effective())
            } else {
                Err(MediaError::DeviceUnavailable)
            }
        })
        .unwrap()
    };
    let nv = effective(VideoBackend::Nvenc);
    let cpu = effective(VideoBackend::X264);
    assert!(!cpu
        .options
        .iter()
        .any(|(key, _)| matches!(*key, "cbr_filler" | "nal-hrd")));
    assert!(nv.options.contains(&("no-scenecut", "1".into())));
    for (profile, expected) in [
        (
            nv,
            [
                ("preset", "p7"),
                ("rc", "cbr"),
                ("strict_gop", "1"),
                ("multipass", "fullres"),
                ("spatial-aq", "1"),
                ("temporal-aq", "1"),
                ("aq-strength", "8"),
                ("rc-lookahead", "28"),
                ("bframes", "3"),
            ],
        ),
        (
            cpu,
            [
                ("preset", "medium"),
                (
                    "x264-params",
                    "force-cfr=1:scenecut=0:open-gop=0:annexb=1:ipratio=1.1",
                ),
                ("aq-mode", "3"),
                ("aq-strength", "0.9"),
                ("psy-rd", "1.0:0.15"),
                ("deblock", "-1:-1"),
                ("mbtree", "1"),
                ("rc-lookahead", "32"),
                ("bframes", "3"),
            ],
        ),
    ] {
        for (key, value) in expected {
            assert!(profile.options.contains(&(key, value.into())), "{key}");
        }
    }
}

#[test]
fn idr_budget_tracks_cfr_and_live_bitrate_with_explicit_driver_fallback() {
    for fps in FrameRate::ALL {
        for backend in [VideoBackend::Qsv, VideoBackend::Amf, VideoBackend::X264] {
            let mut profile = AppConfig::default().encode.stream;
            profile.backend = backend;
            profile.set_bitrate_kbps(4000).unwrap();
            let flag = if backend == VideoBackend::Amf {
                "max_au_size"
            } else {
                "rc_init_occupancy"
            };
            let mut candidate = negotiate(&profile, fps, Ok).unwrap();
            for kbps in [4000, 6000, 8000, 12000] {
                candidate.profile.set_bitrate_kbps(kbps).unwrap();
                candidate.bound_peak(fps);
                let expected = 2500 * kbps / fps.fps_num() / 8;
                let caps: Vec<_> = candidate
                    .options
                    .iter()
                    .filter(|(k, _)| *k == flag)
                    .collect();
                assert_eq!(caps.len(), 1);
                assert_eq!(caps[0].1, (expected * 8).to_string());
            }
            if backend == VideoBackend::X264 {
                continue;
            }
            let mut reduced = negotiate(&profile, fps, |candidate| {
                if candidate.options.iter().any(|(k, _)| *k == flag) {
                    Err(MediaError::UnsupportedFormat)
                } else {
                    Ok(candidate)
                }
            })
            .unwrap();
            reduced.bound_peak(fps);
            assert_eq!(reduced.downgraded, [flag]);
            assert!(!reduced.options.iter().any(|(k, _)| *k == flag));
        }
    }
}
