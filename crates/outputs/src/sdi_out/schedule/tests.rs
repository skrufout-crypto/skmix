use super::*;

#[test]
fn pcm_is_saturated_and_nonfinite_is_silenced() {
    let source = [
        -1.5_f32,
        -1.0,
        -0.5,
        0.5,
        1.0,
        1.5,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    let bytes = source
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect::<Vec<_>>();
    let mut dst = [0; 9];
    assert_eq!(pcm32(&bytes, &mut dst), 5);
    assert_eq!(
        dst,
        [
            i32::MIN,
            i32::MIN,
            -(1 << 30),
            1 << 30,
            i32::MAX,
            i32::MAX,
            0,
            0,
            0
        ]
    );
}

#[test]
fn splice_preserves_stereo_endpoints_without_a_discontinuity() {
    let left = [i32::MIN, i32::MAX].repeat(800);
    let right = [i32::MAX, i32::MIN].repeat(800);
    let mut out = vec![0; left.len()];
    splice(&left, &right, &mut out);
    assert_eq!(out[..2], left[..2]);
    assert_eq!(out[1598..], right[1598..]);
    for pair in out.windows(4).step_by(2) {
        assert!(pair[0] < pair[2] && pair[1] > pair[3]);
        assert!(pair[2] - pair[0] < 5_380_000);
        assert!(pair[1] - pair[3] < 5_380_000);
    }
}

#[test]
#[allow(clippy::decimal_bitwise_operands)]
fn v210_expands_limited_codes_and_ignores_row_padding() {
    let mut input = vec![0xff; 2 * 4096];
    input[..12].copy_from_slice(&[128, 16, 128, 235, 96, 42, 124, 99, 110, 30, 78, 20]);
    input[4096..4099].copy_from_slice(&[95, 98, 102]);
    let mut packed = vec![0; 2 * V210_ROW];
    expand_v210(&input, 4096, &mut packed);
    let word = |i| u32::from_le_bytes(packed[i..i + 4].try_into().unwrap());
    assert_eq!(word(0), 512 | (64 << 10) | (512 << 20));
    assert_eq!(word(4), 940 | (384 << 10) | (168 << 20));
    assert_eq!(word(8), 496 | (396 << 10) | (440 << 20));
    assert_eq!(word(12), 120 | (312 << 10) | (80 << 20));
    assert_eq!(word(V210_ROW), 380 | (392 << 10) | (408 << 20));
}

#[cfg(any(
    all(feature = "decklink", decklink_output_mock),
    all(feature = "aja-ntv2", aja_output_mock)
))]
mod mock {
    use super::*;
    use crate::sdi_out::SdiOutput;
    use skmix_config::{SdiOutputConfig, SdiOutputTarget, SdiPixelFormat};
    use skmix_core::{FramePool, Pts90k, RawVideoOutput, VideoFormat};
    use std::time::Duration;

    fn hour(name: &str, target: &SdiOutputTarget) {
        const TICKS: u64 = 3600 * 60;
        let bytes = vec![0; 1080 * V210_ROW];
        let stereo = vec![0; 1600];
        let mut cfg = Config::new(target, FrameRate::Fps60, 8).unwrap();
        let s = Scheduler::new(&cfg);
        let mut partial = Counters {
            started: 0,
            buffered_video: 1,
            buffered_audio: 266,
            ..Counters::default()
        };
        assert!(!s.needs_repeat(&partial, 0));
        partial.started = 1;
        assert!(s.needs_repeat(&partial, 0));
        partial.buffered_audio = 267;
        assert_eq!(s.needs_repeat(&partial, 0), cfg.preroll == 3);
        for ppm in [-60, 60] {
            cfg.mock_ppm = ppm;
            let mut board = cfg.open().unwrap();
            let mut scheduler = Scheduler::new(&cfg);
            for tick in 1..=TICKS {
                let frame = Picture {
                    bytes: &bytes,
                    stride: 5120,
                    tick: Instant::now(),
                };
                scheduler.submit(&mut *board, frame, &stereo).unwrap();
                let s = scheduler.stats;
                assert_eq!(s.started, tick >= u64::from(cfg.preroll));
                if s.started {
                    assert!(s.buffered_video.abs_diff(cfg.preroll) <= 1);
                } else {
                    assert_eq!(u64::from(s.buffered_video), tick);
                }
                assert_eq!(s.buffered_audio, s.buffered_video * 800);
                assert_eq!(s.completed + u64::from(s.buffered_video), s.scheduled);
            }
            let s = scheduler.stats;
            assert_eq!(s.frames, TICKS);
            assert_eq!(s.underruns + s.late + s.hw_dropped, 0);
            assert_eq!(s.scheduled, TICKS + s.repeats - s.skips);
            assert_eq!(s.sdi_drift_corrections, 12);
            assert_eq!(
                (s.repeats, s.skips),
                if ppm > 0 { (12, 0) } else { (0, 12) }
            );
            let then = Instant::now();
            board.close().unwrap();
            let close = then.elapsed();
            assert!(close <= Duration::from_millis(200));
            println!("mock {name} ppm={ppm:+} preroll={} frames={} depth={}..{} repeat={} skip={} underrun={} close_us={}",
                cfg.preroll, s.frames, s.min_depth, s.max_depth, s.repeats, s.skips, s.underruns, close.as_micros());
        }
    }

    fn lifecycle(name: &str, target: SdiOutputTarget, same_port: SdiOutputTarget) {
        let cfg = SdiOutputConfig {
            audio_bus: skmix_core::AudioBusId::Master,
            enabled: true,
            target,
        };
        let demand = mixer::UyvyDemand::default();
        let conflict = SdiOutputConfig {
            audio_bus: skmix_core::AudioBusId::Master,
            enabled: true,
            target: same_port,
        };
        let pixel_format = if Config::new(&cfg.target, FrameRate::Fps60, 2)
            .unwrap()
            .v210()
        {
            PixelFormat::V210
        } else {
            PixelFormat::Uyvy422
        };
        for fps in FrameRate::ALL {
            let video_pool = FramePool::new("program", 1, 1080 * V210_ROW);
            let audio_pool = FramePool::new("embedded", 1, 1920 * 8);
            assert!(matches!(
                SdiOutput::start_with_demand(&cfg, fps, &demand),
                Err(MediaError::DeviceUnavailable)
            ));
            assert_eq!(demand.count(), 0);
            let mut output = SdiOutput::start_mock_with_demand(&cfg, fps, &demand).unwrap();
            let error = SdiOutput::start_mock_with_demand(&conflict, fps, &demand)
                .err()
                .unwrap();
            assert!(error.to_string().contains("busy"));
            assert_eq!(demand.count(), 1);
            let sender = output.sender();
            let now = Instant::now();
            let video = VideoFrame::new(
                video_pool.try_acquire_shared().unwrap(),
                VideoFormat {
                    width: 1920,
                    height: 1080,
                    pixel_format,
                    color_matrix: ColorMatrix::Bt709,
                    color_range: ColorRange::Limited,
                    source_fps: Some(f64::from(fps.fps_num())),
                },
                1,
                Pts90k(0),
                now,
                0,
            )
            .unwrap();
            let mut audio = AudioFrame::new(
                audio_pool.try_acquire_shared().unwrap(),
                AudioFormat::STEREO_48K,
                fps.samples_per_frame_48k(),
                Pts90k(0),
                now,
                0,
            )
            .unwrap();
            let mut malformed = video.clone();
            malformed.valid_bytes -= 1;
            assert!(sender.try_submit(&malformed, &audio).is_err());
            drop(malformed);
            audio.pts = Pts90k(1);
            assert!(sender.try_submit(&video, &audio).is_err());
            audio.pts = Pts90k(0);
            RawVideoOutput::write_frame(&mut output, &video, &audio).unwrap();
            sender.try_submit(&video, &audio).unwrap();
            sender.try_submit(&video, &audio).unwrap();
            let then = Instant::now();
            output.stop().unwrap();
            let elapsed = then.elapsed();
            assert!(elapsed <= Duration::from_millis(200));
            assert_eq!(demand.count(), 0);
            assert_eq!(output.stats().scheduled, 3);
            assert_eq!(output.stats().queued, 0);
            assert_eq!(
                output.stats().audio_samples,
                3 * fps.samples_per_frame_48k() as u64
            );
            assert!(!output.is_running());
            RawVideoOutput::start(&mut output).unwrap();
            assert!(matches!(
                sender.try_submit(&video, &audio),
                Err(MediaError::Disconnected)
            ));
            output.stop().unwrap();
            drop(video);
            drop(audio);
            assert_eq!(video_pool.stats().in_use, 0);
            assert_eq!(audio_pool.stats().in_use, 0);
            println!(
                "mock {name} fps={} conflict=busy in_use=0 stop_us={}",
                fps.fps_num(),
                elapsed.as_micros()
            );
        }
    }

    #[cfg(all(feature = "decklink", decklink_output_mock))]
    fn decklink(device_index: u32, id: Option<i64>, preroll_frames: u8) -> SdiOutputTarget {
        SdiOutputTarget::DeckLink {
            device_index,
            device_persistent_id: id,
            duplex_mode: skmix_config::DeckLinkDuplex::Half,
            pixel_format: SdiPixelFormat::Uyvy8,
            preroll_frames,
        }
    }

    #[cfg(all(feature = "decklink", decklink_output_mock))]
    #[test]
    fn decklink_distinguishes_late_readback_from_clock_drift() {
        let target = decklink(10, None, 3);
        for fps in FrameRate::ALL {
            let cfg = Config::new(&target, fps, 2).unwrap();
            let s = Scheduler::new(&cfg);
            let block = 48_000 / fps.fps_num();
            let period = fps.frame_duration_ns() + 1;
            let mut state = Counters {
                started: 1,
                buffered_video: 1,
                buffered_audio: block - 1,
                ..Counters::default()
            };
            assert!(!s.needs_repeat(&state, period));
            assert!(s.needs_repeat(&state, 0));
            state.buffered_audio = 3 * block / 4;
            assert!(s.needs_repeat(&state, period * 2));
            state.buffered_video = 2;
            state.buffered_audio = 7 * block / 4;
            assert!(s.needs_repeat(&state, 0));
            assert!(!s.needs_repeat(&state, period / 4));
            state.buffered_video = 0;
            assert!(s.needs_repeat(&state, period));
        }
    }

    #[cfg(all(feature = "decklink", decklink_output_mock))]
    #[test]
    fn decklink_hour_both_directions() {
        for depth in [2, 3] {
            hour("DeckLink", &decklink(10, None, depth));
        }
    }

    #[cfg(all(feature = "decklink", decklink_output_mock))]
    #[test]
    fn decklink_collision_by_persistent_id_and_stop() {
        lifecycle(
            "DeckLink",
            decklink(11, None, 3),
            decklink(8, Some(1011), 2),
        );
    }

    #[cfg(all(feature = "aja-ntv2", aja_output_mock))]
    fn corvid(
        device_index: u32,
        serial: Option<String>,
        sdi_channel: u8,
        preroll_frames: u8,
    ) -> SdiOutputTarget {
        SdiOutputTarget::AjaCorvid {
            device_index,
            device_serial: serial,
            sdi_channel,
            pixel_format: SdiPixelFormat::V210,
            preroll_frames,
        }
    }

    #[cfg(all(feature = "aja-ntv2", aja_output_mock))]
    #[test]
    fn corvid_hour_both_directions() {
        for depth in [2, 3] {
            hour("Corvid", &corvid(2, None, 7, depth));
        }
    }

    #[cfg(all(feature = "aja-ntv2", aja_output_mock))]
    #[test]
    fn corvid_collision_by_serial_independent_channel_and_stop() {
        let cfg = Config::new(&corvid(2, None, 1, 2), FrameRate::Fps60, 2).unwrap();
        let mut other_channel = cfg.open().unwrap();
        lifecycle(
            "Corvid",
            corvid(2, None, 8, 3),
            corvid(3, Some("MOCK-2".into()), 8, 2),
        );
        other_channel.close().unwrap();
        let channel_missing = Config::new(&corvid(3, None, 8, 2), FrameRate::Fps50, 2).unwrap();
        assert!(channel_missing.open().is_err());
    }
}
