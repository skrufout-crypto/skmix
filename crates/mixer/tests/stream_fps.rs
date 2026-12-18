//! The stream cadence must never replace Program, including during cuts.
#![forbid(unsafe_code)]

use mixer::{BackendChoice, MixerEngine, ProgramPools};
use skmix_config::{AppConfig, StreamFpsMode};
use skmix_core::{FrameRate, MediaError};

#[test]
fn decimation_shares_native_frames_and_blend_requires_a_gpu() {
    for rate in FrameRate::ALL {
        let project = AppConfig::sports(rate).project;
        let cpu =
            || MixerEngine::new(&project, BackendChoice::Cpu, ProgramPools::new(1), false).unwrap();
        assert!(matches!(
            cpu().with_stream_fps_mode(StreamFpsMode::HalfRateBlend),
            Err(MediaError::InvalidConfig(_))
        ));
        let engine = cpu().with_stream_fps_mode(StreamFpsMode::HalfRateDecimate);
        assert_eq!(engine.is_ok(), rate.fps_num() >= 50);
    }
}

#[cfg(feature = "gpu")]
mod gpu {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use mixer::{ProgramFrame, HEIGHT, NV12_BYTES, NV12_STRIDE, WIDTH};
    use skmix_core::{
        ChannelId, ClockTick, ColorMatrix, ColorRange, FramePool, InputSender, InputStatus,
        PixelFormat, Pts90k, VideoFormat, VideoFrame, BUFFER_ALIGNMENT,
    };

    use super::*;

    fn wait(engine: &mut MixerEngine) -> ProgramFrame {
        let start = Instant::now();
        loop {
            if let Some(frame) = engine.poll().unwrap() {
                return frame;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    fn publish(tx: &InputSender, pool: &FramePool, tick: ClockTick, level: u8) {
        let format = VideoFormat {
            width: WIDTH,
            height: HEIGHT,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: None,
        };
        let mut dst = pool.try_acquire().unwrap();
        let (y, uv) = dst
            .as_mut_slice()
            .split_at_mut(NV12_STRIDE * HEIGHT as usize);
        y.fill(level);
        uv.fill(128);
        tx.set_status(InputStatus::Active { format });
        tx.push_video(
            VideoFrame::new(
                dst.into_shared(),
                format,
                BUFFER_ALIGNMENT,
                tick.pts,
                tick.target_instant,
                tick.frame_index,
            )
            .unwrap(),
        );
    }

    fn check(rate: FrameRate, mode: StreamFpsMode) {
        let config = AppConfig::sports(rate);
        let pools = ProgramPools::new(1);
        let source = FramePool::new("source", 1, NV12_BYTES);
        let mut engine = MixerEngine::new(&config.project, BackendChoice::Gpu, pools.clone(), true)
            .unwrap()
            .with_stream_fps_mode(mode)
            .unwrap();
        let [(a, rx_a), (b, rx_b), (_, rx_c), (_, rx_d)] =
            std::array::from_fn(|_| InputSender::new(1));
        let inputs = [rx_a, rx_b, rx_c, rx_d];
        let start = Instant::now();
        let time = |i| start + Duration::from_nanos(i * rate.frame_duration_ns());
        let step = rate.pts_increment_90khz();
        // Same input overwritten in place, a cut inside a pair, two skipped
        // ticks, and then a valid pair. Exercise all three readback slots.
        let tests = [
            (0, 16),
            (1, 235),
            (2, 80),
            (3, 140),
            (4, 230),
            (7, 64),
            (8, 92),
            (9, 108),
        ];
        for batch in tests.chunks(3) {
            for &(i, level) in batch {
                let tick = ClockTick {
                    frame_index: i,
                    pts: Pts90k(i64::try_from(i).unwrap() * step),
                    scheduled_instant: time(i),
                    target_instant: time(i),
                    actual_instant: time(i),
                    missed_ticks: 0,
                    lateness_us: 0,
                };
                let channel = usize::from(i >= 3);
                engine.cut(ChannelId::ALL[channel]);
                engine.set_uyvy(i < 4);
                publish([&a, &b][channel], &source, tick, level);
                engine.render(tick, &inputs).unwrap().unwrap();
                let views = engine.views().unwrap();
                assert!(Arc::ptr_eq(&views.program, &views.inputs[channel]));
            }
            for &(i, level) in batch {
                let frame = wait(&mut engine);
                assert_eq!(frame.nv12.sequence, i);
                assert_eq!(frame.nv12.pts.0, i64::try_from(i).unwrap() * step);
                assert_eq!(
                    frame.nv12.format.source_fps,
                    Some(f64::from(rate.fps_num()))
                );
                assert!(frame.nv12.buffer.as_slice()[0].abs_diff(level) <= 1);
                assert_eq!(frame.uyvy.is_some(), i < 4);
                if let Some(uyvy) = frame.uyvy {
                    assert_eq!(uyvy.pts, frame.nv12.pts);
                    assert!(uyvy.buffer.as_slice()[1].abs_diff(level) <= 1);
                }
                if mode != StreamFpsMode::HalfRateBlend || !matches!(i, 1 | 3 | 9) {
                    assert!(frame.stream_nv12.is_none());
                    continue;
                }
                let stream = frame.stream_nv12.unwrap();
                assert_eq!(stream.sequence, i / 2);
                assert_eq!(stream.pts.0, frame.nv12.pts.0 - step);
                assert_eq!(stream.capture_instant, time(i - 1));
                assert_eq!(
                    stream.format.source_fps,
                    Some(f64::from(rate.fps_num() / 2))
                );
                let y = stream.buffer.as_slice();
                match i {
                    // Black + white must be dithered *after* averaging 125.5.
                    1 => assert_eq!(&y[..4], &[125, 126, 125, 126]),
                    3 => assert!(y[0].abs_diff(110) <= 1),
                    _ => assert!(y[0].abs_diff(100) <= 1),
                }
                assert_eq!(&y[stream.plane_offsets[1]..][..2], &[128, 128]);
            }
        }
        assert_eq!(engine.pending(), 0);
        assert_eq!(engine.metrics().program_drops, 0);
        for pool in [source, pools.nv12, pools.uyvy] {
            assert_eq!(pool.stats().in_use, 0);
        }
    }

    #[test]
    #[ignore = "requires a hardware GPU"]
    fn gpu_stream_rate_preserves_raw_outputs_and_pairs_before_dithering() {
        for rate in [FrameRate::Fps50, FrameRate::Fps60] {
            check(rate, StreamFpsMode::HalfRateBlend);
            check(rate, StreamFpsMode::HalfRateDecimate);
        }
    }
}
