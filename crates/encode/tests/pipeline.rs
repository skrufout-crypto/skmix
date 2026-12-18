//! Exercise the real asynchronous paths on CPU without a GPU or a network.
#![cfg(feature = "gpl-codecs")]
#![forbid(unsafe_code)]
use encode::{EncodePipeline, PacketQueue, VideoEncoder};
use skmix_config::{AppConfig, EncodeConfig, RecordingMode, StreamFpsMode, VideoBackend};
use skmix_core::{
    AudioFormat, AudioFrame, ColorMatrix, ColorRange, FramePool, FrameRate, OutputId, PixelFormat,
    Pts90k, StreamKind, VideoFormat, VideoFrame,
};
use std::sync::Arc;
use std::time::Instant;

fn cpu() -> EncodeConfig {
    let mut cfg = AppConfig::default().encode;
    cfg.stream.backend = VideoBackend::X264;
    cfg.stream.preset = "ultrafast".into();
    cfg.stream.bframes = 0;
    cfg.stream.lookahead_frames = 0;
    cfg.stream.aq_mode = 0;
    cfg.recording_mode = RecordingMode::SameAsStream;
    cfg
}

fn video() -> VideoFrame {
    video_luma(16)
}

fn video_luma(luma: u8) -> VideoFrame {
    let mut lease = FramePool::new("padded video", 1, 2048 * 1620)
        .try_acquire()
        .unwrap();
    let (y, uv) = lease.as_mut_slice().split_at_mut(2048 * 1080);
    y.fill(luma);
    uv.fill(128);
    VideoFrame::new(
        lease.into_shared(),
        VideoFormat {
            width: 1920,
            height: 1080,
            pixel_format: PixelFormat::Nv12,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            source_fps: Some(60.0),
        },
        256,
        Pts90k(0),
        Instant::now(),
        0,
    )
    .unwrap()
}

fn audio() -> AudioFrame {
    audio_block(800)
}

fn audio_block(samples: usize) -> AudioFrame {
    let mut lease = FramePool::new("stereo", 1, samples * 8)
        .try_acquire()
        .unwrap();
    lease.as_mut_slice().fill(0);
    AudioFrame::new(
        lease.into_shared(),
        AudioFormat::STEREO_48K,
        samples,
        Pts90k(0),
        Instant::now(),
        0,
    )
    .unwrap()
}

fn check_clock(queue: &PacketQueue, fps: FrameRate, end: i64) {
    let mut video_pts = 0;
    let mut audio_pts = 0;
    while let Some(p) = queue.try_pop() {
        assert_eq!(p.dts, p.pts);
        match p.kind {
            StreamKind::VideoH264 => {
                assert_eq!(p.duration_90k, fps.pts_increment_90khz());
                assert_eq!(p.pts.0, video_pts);
                video_pts += p.duration_90k;
            }
            StreamKind::AudioAac => {
                assert_eq!(p.duration_90k, 1920);
                assert_eq!(p.pts.0, audio_pts);
                audio_pts += p.duration_90k;
            }
        }
    }
    assert_eq!(queue.dropped_count(), 0);
    assert_eq!((video_pts, audio_pts), (end, end));
}

#[test]
fn half_rate_streams_preserve_aac_and_the_independent_archive_clock() {
    // Both spans are exact multiples of 1024 PCM samples. AAC tail padding
    // cannot mask a drift, duplicate or omitted block.
    for (project, ticks) in [(FrameRate::Fps50, 16), (FrameRate::Fps60, 32)] {
        for mode in [
            StreamFpsMode::HalfRateDecimate,
            StreamFpsMode::HalfRateBlend,
        ] {
            let mut cfg = cpu();
            cfg.stream_fps_mode = mode;
            cfg.recording_mode = RecordingMode::Independent(cfg.stream.clone());
            let mut pipe = EncodePipeline::new(&cfg, project, 192).unwrap();
            let stream = PacketQueue::new(128);
            let record = PacketQueue::new(128);
            let half = mode.output_fps(project);
            assert_eq!(
                pipe.attach(OutputId::Rtmp1, stream.clone()).unwrap().fps,
                half
            );
            assert_eq!(
                pipe.attach(OutputId::Recorder, record.clone()).unwrap().fps,
                project
            );
            // Staging a different configuration cannot retime an open lane.
            cfg.stream_fps_mode = StreamFpsMode::ProjectNative;
            pipe.configure(&cfg, 192).unwrap();
            assert_eq!(
                pipe.attach(OutputId::Srt, PacketQueue::new(128))
                    .unwrap()
                    .fps,
                half
            );
            let mut native = video();
            let mut blend = video();
            let mut pcm = audio_block(project.samples_per_frame_48k());
            let step = project.pts_increment_90khz();
            let deadline = Instant::now() + std::time::Duration::from_secs(8);
            for n in 0..ticks {
                // Limit simulated ticks in flight on both asynchronous queues.
                while Arc::strong_count(&pcm.buffer) > 31 || pipe.stats().record.frames + 4 < n {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                native.pts = Pts90k(i64::try_from(n).unwrap() * step);
                pcm.pts = native.pts;
                let pair = if mode == StreamFpsMode::HalfRateBlend && n % 2 == 1 {
                    blend.pts = Pts90k(native.pts.0 - step);
                    Some(&blend)
                } else {
                    None
                };
                pipe.try_video_pair(&native, pair).unwrap();
                pipe.try_audio(&pcm).unwrap();
            }
            pipe.stop().unwrap();
            let end = i64::try_from(ticks).unwrap() * step;
            check_clock(&stream, half, end);
            check_clock(&record, project, end);
            let stats = pipe.stats();
            assert_eq!(stats.stream.dropped_audio + stats.stream.dropped_video, 0);
            assert_eq!(stats.record.dropped_audio + stats.record.dropped_video, 0);
        }
    }
}

#[test]
fn shared_recorder_inherits_stable_sps_and_half_rate_when_joining_late() {
    let mut cfg = cpu();
    cfg.stream_fps_mode = StreamFpsMode::HalfRateDecimate;
    let pipe = EncodePipeline::new(&cfg, FrameRate::Fps50, 192).unwrap();
    let stream = PacketQueue::new(128);
    let original = pipe.attach(OutputId::Rtmp1, stream.clone()).unwrap();
    let mut frame = video();
    pipe.try_video(&frame).unwrap();
    let deadline = Instant::now() + std::time::Duration::from_secs(8);
    while pipe.stats().stream.frames == 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    pipe.set_stream_bitrate_kbps(4000).unwrap();
    while pipe.stats().stream.target_kbps != 4000 {
        assert!(Instant::now() < deadline);
        assert_eq!(pipe.stats().stream.reconfig_failures, 0);
        frame.pts.0 += 1800;
        pipe.try_video(&frame).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    let recorder = PacketQueue::new(8);
    let joined = pipe.attach(OutputId::Recorder, recorder.clone()).unwrap();
    let first_pts = (frame.pts.0 / 3600 + 1) * 3600;
    assert_eq!(joined.fps, FrameRate::Fps25);
    assert_eq!(joined.video_kbps, 4000);
    assert_eq!(joined.video_extradata, original.video_extradata);
    assert_eq!(
        pipe.stats().stream.reconfig_mode,
        Some(skmix_core::BitrateReconfigMode::InPlace)
    );
    for _ in 0..2 {
        frame.pts.0 += 1800;
        pipe.try_video(&frame).unwrap();
    }
    pipe.stop().unwrap();
    let idr = recorder.try_pop().unwrap();
    assert!(idr.is_keyframe);
    assert_eq!(idr.duration_90k, 3600);
    assert_eq!(idr.pts.0, first_pts);
    assert!(recorder.is_empty());
    assert!(std::iter::from_fn(|| stream.try_pop()).any(|p| Arc::ptr_eq(&p, &idr)));
}

#[test]
fn x264_cbr_rate_steps_and_hard_cuts_leave_the_idr_grid_and_sps_unchanged() {
    use skmix_core::BitrateReconfigMode;
    let mut profile = cpu().stream;
    profile.set_bitrate_kbps(8000).unwrap();
    profile.keyint_sec = 2;
    profile.bframes = 2;
    profile.lookahead_frames = 4;
    let fps = FrameRate::Fps50;
    let mut enc = VideoEncoder::new(&profile, fps).unwrap();
    let header = enc.extradata().to_vec();
    let sets = encode::avc_parameter_sets(&header).unwrap();
    assert_eq!(sets.0[3], 42);
    let mut frames = [video_luma(16), video_luma(235)];
    let mut packets = Vec::new();
    for i in 0..204 {
        let frame = &mut frames[(i / 7) % 2];
        frame.pts = Pts90k(i64::try_from(i).unwrap() * fps.pts_increment_90khz());
        let update = match i {
            29 => Some(6000),
            74 => Some(4000),
            138 => Some(7000),
            _ => None,
        };
        if let Some(rate) = update {
            enc.request_bitrate(rate).unwrap();
        }
        enc.encode(frame, false, |p| packets.push(p)).unwrap();
        if let Some(rate) = update {
            assert_eq!(enc.reconfig_mode(), Some(BitrateReconfigMode::InPlace));
            assert_eq!(enc.bitrate_kbps(), rate);
            assert!(!enc.reconfig_pending());
            assert_eq!(enc.extradata(), header);
        }
    }
    enc.flush(|p| packets.push(p)).unwrap();
    assert_eq!(packets.len(), 204);
    let mut idrs = Vec::new();
    for packet in packets {
        assert!(!packet
            .data
            .windows(4)
            .any(|w| w[..3] == [0, 0, 1] && w[3] & 31 == 12));
        if packet.is_keyframe {
            idrs.push(packet.pts.0);
            assert_eq!(encode::avc_parameter_sets(&packet.data), Some(sets));
        }
    }
    assert_eq!(idrs, [0, 180_000, 360_000]);
}

#[test]
fn same_rate_vbv_edits_and_srt_handover_refresh_the_published_profile() {
    use encode::{BitrateRequest, BufferRequest};
    use skmix_core::BitrateReconfigMode::{HotSwap, InPlace};
    let mut cfg = cpu();
    cfg.stream.set_bitrate_kbps(8000).unwrap();
    let mut frame = video();
    for (id, mode) in [(OutputId::Rtmp1, InPlace), (OutputId::Srt, HotSwap)] {
        let pipe = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
        pipe.attach(id, PacketQueue::new(8)).unwrap();
        let mut previous = pipe.stats().stream.effective.unwrap();
        for (i, vbv) in [(1, 9000), (2, 10_000)] {
            let edit = BitrateRequest {
                kbps: 8000,
                buffer: BufferRequest::Manual(vbv),
            };
            pipe.request_rates([Some(edit), None]).unwrap();
            pipe.request_keyframe_for(id).unwrap();
            frame.pts = Pts90k(i * 1500);
            pipe.try_video(&frame).unwrap();
            let deadline = Instant::now() + std::time::Duration::from_secs(3);
            while pipe.stats().stream.pending {
                assert!(Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let stats = pipe.stats().stream;
            assert_eq!(stats.changes, 0);
            assert_eq!(stats.reconfig_mode, Some(mode));
            let updated = stats.effective.unwrap();
            assert!(!Arc::ptr_eq(&previous, &updated));
            assert!(updated
                .options
                .contains(&("vbv_buffer_kbps", vbv.to_string())));
            previous = updated;
        }
        if id == OutputId::Srt {
            assert!(previous.options.contains(&("nal-hrd", "cbr".into())));
            pipe.attach(OutputId::Rtmp1, PacketQueue::new(8)).unwrap();
            let shared = pipe.stats().stream;
            assert_eq!(shared.reconfig_mode, Some(HotSwap));
            assert_eq!(shared.changes, 0);
            pipe.detach(OutputId::Rtmp1).unwrap();
            assert_eq!(pipe.stats().stream.effective, shared.effective);
            assert!(!shared
                .effective
                .unwrap()
                .options
                .iter()
                .any(|(key, _)| matches!(*key, "nal-hrd" | "cbr_filler")));
        }
        pipe.stop().unwrap();
    }
}

#[test]
fn late_rtmp_drains_strict_ts_b_frames_and_starts_with_clean_parameter_sets() {
    let mut cfg = cpu();
    cfg.stream.bframes = 2;
    cfg.stream.lookahead_frames = 4;
    let pipe = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    let srt = PacketQueue::new(64);
    let rtmp = PacketQueue::new(64);
    let first = pipe.attach(OutputId::Srt, srt.clone()).unwrap();
    let mut frame = video();
    for i in 0..15 {
        frame.pts = Pts90k(i * 1500);
        pipe.try_video(&frame).unwrap();
    }
    let joined = pipe.attach(OutputId::Rtmp1, rtmp.clone()).unwrap();
    assert_ne!(joined.video_extradata, first.video_extradata);
    let shared = VideoEncoder::new(&cfg.stream, FrameRate::Fps60).unwrap();
    assert_eq!(joined.video_extradata, shared.extradata());
    for i in 15..30 {
        frame.pts = Pts90k(i * 1500);
        pipe.try_video(&frame).unwrap();
    }
    pipe.stop().unwrap();
    let idr = rtmp.try_pop().unwrap();
    assert!(idr.is_keyframe);
    assert_eq!(idr.pts.0, 15 * 1500);
    assert_eq!(
        encode::avc_parameter_sets(&idr.data),
        encode::avc_parameter_sets(shared.extradata())
    );
    let packets: Vec<_> = std::iter::from_fn(|| srt.try_pop()).collect();
    assert_eq!(packets.len(), 30);
    assert!(Arc::ptr_eq(&idr, &packets[15]));
    assert!(packets.windows(2).all(|w| w[1].dts.0 - w[0].dts.0 == 1500));
    let mut pts: Vec<_> = packets.iter().map(|p| p.pts.0).collect();
    pts.sort_unstable();
    assert_eq!(pts, (0..30).map(|i| i * 1500).collect::<Vec<_>>());
}

#[test]
fn targeted_idr_does_not_change_the_independent_archive_gop() {
    let mut cfg = cpu();
    cfg.recording_mode = RecordingMode::Independent(cfg.stream.clone());
    let pipe = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    assert!(pipe.request_keyframe_for(OutputId::Rtmp1).is_err());
    let stream = PacketQueue::new(8);
    let record = PacketQueue::new(8);
    pipe.attach(OutputId::Rtmp1, stream.clone()).unwrap();
    pipe.attach(OutputId::Recorder, record.clone()).unwrap();
    let mut frame = video();
    for i in 0..5 {
        if i == 3 {
            pipe.request_keyframe_for(OutputId::Rtmp1).unwrap();
        }
        frame.pts = Pts90k(i * 1500);
        pipe.try_video(&frame).unwrap();
    }
    pipe.stop().unwrap();
    for i in 0..5 {
        assert_eq!(stream.try_pop().unwrap().is_keyframe, i == 0 || i == 3);
        assert_eq!(record.try_pop().unwrap().is_keyframe, i == 0);
    }
}

#[test]
fn failed_encoder_rejects_reuse_until_all_subscriptions_are_retired() {
    let pipe = EncodePipeline::new(&cpu(), FrameRate::Fps60, 192).unwrap();
    pipe.attach(OutputId::Rtmp1, PacketQueue::new(8)).unwrap();
    pipe.attach(OutputId::Recorder, PacketQueue::new(8))
        .unwrap();
    let mut invalid = video();
    invalid.pts = Pts90k(1);
    pipe.try_video(&invalid).unwrap();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !pipe.failed(OutputId::Rtmp1) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(pipe.failed(OutputId::Recorder));
    assert!(!pipe.failed(OutputId::Ndi));
    assert!(!pipe.failed(OutputId::Rtmp2));
    assert!(matches!(
        pipe.attach(OutputId::Rtmp2, PacketQueue::new(8)),
        Err(skmix_core::MediaError::Disconnected)
    ));
    pipe.detach(OutputId::Rtmp1).unwrap();
    assert!(pipe.detach(OutputId::Recorder).is_err());
    assert!(!pipe.failed(OutputId::Recorder));
    let live = PacketQueue::new(8);
    pipe.attach(OutputId::Rtmp2, live.clone()).unwrap();
    pipe.try_video(&video()).unwrap();
    pipe.stop().unwrap();
    assert!(live.try_pop().unwrap().is_keyframe);
}

#[test]
fn padded_nv12_b_frames_and_forced_idr_preserve_project_clock() {
    let mut cfg = cpu();
    cfg.stream.bframes = 2;
    cfg.stream.lookahead_frames = 4;
    let mut frame = video();
    let mut enc = VideoEncoder::new(&cfg.stream, FrameRate::Fps60).unwrap();
    assert!(!enc.degraded());
    assert!(enc.extradata().windows(4).any(|s| s == [0, 0, 1, 0x67]));
    let mut bad = frame.clone();
    bad.strides[0] = usize::MAX;
    assert!(enc.encode(&bad, false, |_| {}).is_err());
    let mut packets = Vec::new();
    for i in 0..15 {
        frame.pts = Pts90k(i * 1500);
        enc.encode(&frame, i == 9, |p| packets.push(p)).unwrap();
    }
    assert!(enc.encode(&frame, false, |_| {}).is_err());
    enc.flush(|p| packets.push(p)).unwrap();
    assert_eq!(packets.len(), 15);
    assert!(packets[0].is_keyframe);
    assert!(packets[0].dts.0 < 0);
    assert!(packets.windows(2).all(|w| w[1].dts.0 - w[0].dts.0 == 1500));
    assert!(packets
        .iter()
        .all(|p| p.duration_90k == 1500 && p.kind == StreamKind::VideoH264));
    let mut pts: Vec<_> = packets.iter().map(|p| p.pts.0).collect();
    pts.sort_unstable();
    assert_eq!(pts, (0..15).map(|i| i * 1500).collect::<Vec<_>>());
    assert!(packets
        .iter()
        .any(|p| p.pts == Pts90k(9 * 1500) && p.is_keyframe));
}

#[test]
fn same_as_stream_shares_packets_and_isolates_a_stalled_output() {
    let pipe = EncodePipeline::new(&cpu(), FrameRate::Fps60, 192).unwrap();
    let handle = pipe.handle();
    let mut v = video();
    let mut a = audio();
    handle.try_video(&v).unwrap();
    assert!(!pipe.stats().stream.active);
    let stalled = PacketQueue::new(1);
    let stream = PacketQueue::new(32);
    let recorder = PacketQueue::new(32);
    let srt = PacketQueue::new(32);
    let info = pipe.attach(OutputId::Rtmp1, stalled.clone()).unwrap();
    assert!(pipe.attach(OutputId::Ndi, stalled.clone()).is_err());
    assert!(pipe.attach(OutputId::Rtmp1, stalled.clone()).is_err());
    for (id, q) in [
        (OutputId::Rtmp2, &stream),
        (OutputId::Recorder, &recorder),
        (OutputId::Srt, &srt),
    ] {
        let config = pipe.attach(id, q.clone()).unwrap();
        assert_eq!(config.video_extradata, info.video_extradata);
        assert_eq!(config.audio_extradata, info.audio_extradata);
    }
    assert!(pipe.stats().stream.active);
    assert!(!pipe.stats().record.active);
    for i in 0..6 {
        if i == 3 {
            handle.request_keyframe().unwrap();
        }
        v.pts = Pts90k(i * 1500);
        a.pts = v.pts;
        handle.try_video(&v).unwrap();
        handle.try_audio(&a).unwrap();
    }
    pipe.stop().unwrap();
    pipe.stop().unwrap();
    assert!(pipe.attach(OutputId::Rtmp1, stalled.clone()).is_err());
    let stats = pipe.stats();
    assert!(!stats.stream.active);
    assert_eq!(stats.stream.video_packets, 6);
    assert_eq!(stats.record.frames, 0);
    assert_eq!(stats.stream.dropped_audio + stats.stream.dropped_video, 0);
    assert_eq!(Arc::strong_count(&v.buffer), 1);
    assert_eq!(Arc::strong_count(&a.buffer), 1);
    assert_eq!(
        stalled.dropped_count() + 1,
        stats.stream.video_packets + stats.stream.audio_packets
    );
    assert!(stalled.try_pop().unwrap().is_keyframe);
    let mut audio_end = 0;
    let mut idr_pts = Vec::new();
    while let Some(p) = stream.try_pop() {
        for q in [&recorder, &srt] {
            let other = q.try_pop().unwrap();
            assert!(Arc::ptr_eq(&p, &other));
            assert!(Arc::ptr_eq(&p.data, &other.data));
        }
        if p.kind == StreamKind::AudioAac {
            assert!(p.pts.0 >= 0);
            audio_end = p.pts.0 + p.duration_90k;
        } else if p.is_keyframe {
            idr_pts.push(p.pts.0);
        }
    }
    assert_eq!(idr_pts, vec![0, 4500]);
    assert!(audio_end >= 6 * 1500);
    assert!(recorder.is_empty() && srt.is_empty());
}

#[test]
fn independent_recording_restarts_without_reopening_stream() {
    let mut cfg = cpu();
    let mut record = cfg.stream.clone();
    record.bitrate_kbps = 30_000;
    cfg.recording_mode = RecordingMode::Independent(record);
    let pipe = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    let mut v = video();
    let stream = PacketQueue::new(32);
    pipe.attach(OutputId::Rtmp1, stream.clone()).unwrap();
    for i in 0..2 {
        v.pts = Pts90k(i * 3000);
        pipe.try_video(&v).unwrap();
        let recorder = PacketQueue::new(8);
        let rc = pipe.attach(OutputId::Recorder, recorder.clone()).unwrap();
        assert_eq!(rc.video_kbps, 30_000);
        assert!(pipe.stats().record.active);
        v.pts.0 += 1500;
        pipe.try_video(&v).unwrap();
        pipe.detach(OutputId::Recorder).unwrap();
        assert!(!pipe.stats().record.active);
        assert!(pipe.stats().stream.active);
        assert_eq!(recorder.len(), 1);
        let packet = recorder.try_pop().unwrap();
        assert_eq!(packet.pts, v.pts);
        assert!(packet.is_keyframe);
    }
    pipe.detach(OutputId::Rtmp1).unwrap();
    assert!(!pipe.stats().stream.active);
    assert_eq!(stream.len(), 4);
    for i in 0..4 {
        let pkt = stream.try_pop().unwrap();
        assert_eq!(pkt.pts, Pts90k(i * 1500));
        assert_eq!(pkt.is_keyframe, i == 0);
    }
}

fn tones(pool: &FramePool, n: i32) -> [AudioFrame; 3] {
    [1000.0, 440.0, 2000.0].map(|hz| {
        let mut lease = pool.try_acquire().unwrap();
        for (i, pair) in (0..800).zip(lease.as_mut_slice().chunks_exact_mut(8)) {
            let time = f64::from(n * 800 + i) / 48_000.0;
            #[allow(clippy::cast_possible_truncation)]
            let value = (0.2 * (time * hz * std::f64::consts::TAU).sin()) as f32;
            pair[..4].copy_from_slice(&value.to_le_bytes());
            pair[4..].copy_from_slice(&value.to_le_bytes());
        }
        AudioFrame::new(
            lease.into_shared(),
            AudioFormat::STEREO_48K,
            800,
            Pts90k(i64::from(n) * 1500),
            Instant::now(),
            n.unsigned_abs().into(),
        )
        .unwrap()
    })
}

fn tick(
    pipe: &EncodePipeline,
    pool: &FramePool,
    v: &mut VideoFrame,
    mix: &[AudioFrame; 3],
    n: i32,
) {
    let deadline = Instant::now() + std::time::Duration::from_secs(8);
    // The test produces PCM much faster than the media clock. Video and AAC
    // drain independently. Each submitted mix holds three leases. Allow six
    // history mixes, the current block and up to four mixes in flight.
    while pipe.stats().stream.frames + 4 < u64::from(n.unsigned_abs())
        || pool.stats().in_use > 3 * (6 + 1 + 4)
    {
        assert!(Instant::now() < deadline, "encoder stalled");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    v.pts = mix[0].pts;
    pipe.try_video(v).unwrap();
    pipe.try_audio_buses(mix).unwrap();
}

#[test]
fn three_distinct_aac_streams_match_isolated_codecs_and_share_one_video() {
    use skmix_core::AudioBusId;
    let pipe = EncodePipeline::new(&cpu(), FrameRate::Fps60, 192).unwrap();
    let mut v = video();
    let queues = AudioBusId::ALL.map(|bus| {
        let q = PacketQueue::new(128);
        pipe.attach_bus(OutputId::ALL[bus.index()], q.clone(), bus)
            .unwrap();
        q
    });
    let clone_q = PacketQueue::new(128);
    pipe.attach_bus(OutputId::Srt, clone_q.clone(), AudioBusId::BusA)
        .unwrap();
    assert_eq!(pipe.stats().active_video_encoders, 1);
    assert_eq!(pipe.stats().active_aac_encoders, 3);
    let pool = FramePool::new("tones", 96, 6400);
    let mut refs = AudioBusId::ALL.map(|_| (encode::AudioEncoder::new(192).unwrap(), Vec::new()));
    for n in 0..48 {
        let mix = tones(&pool, n);
        tick(&pipe, &pool, &mut v, &mix, n);
        for ((enc, reference), block) in refs.iter_mut().zip(&mix) {
            enc.encode(block, |p| reference.push(p)).unwrap();
        }
    }
    pipe.stop().unwrap();
    assert_eq!(
        pipe.stats().active_video_encoders + pipe.stats().active_aac_encoders,
        0
    );
    assert_eq!(pool.stats().in_use, 0);
    let mut common = Vec::new();
    for (i, ((mut enc, mut reference), q)) in refs.into_iter().zip(queues).enumerate() {
        enc.flush(|p| reference.push(p)).unwrap();
        let mut expected = reference.into_iter().filter(|p| p.pts.0 >= 0);
        let mut video_index = 0;
        let mut audio_count = 0;
        while let Some(p) = q.try_pop() {
            if i == 1 {
                assert!(Arc::ptr_eq(&p, &clone_q.try_pop().unwrap()));
            }
            if p.kind == StreamKind::VideoH264 {
                if i == 0 {
                    common.push(p);
                } else {
                    assert!(Arc::ptr_eq(&p, &common[video_index]));
                }
                video_index += 1;
            } else {
                let target = expected.next().unwrap();
                assert_eq!(p.audio_bus, AudioBusId::ALL[i]);
                assert_eq!(p.pts, target.pts);
                assert_eq!(p.data, target.data, "unexpected signal on bus {i}");
                audio_count += 1;
            }
        }
        assert_eq!(video_index, 48);
        assert!(expected.next().is_none());
        assert!(audio_count >= 37);
    }
    assert!(clone_q.is_empty());
    assert_eq!(
        pipe.stats().stream.dropped_audio + pipe.stats().stream.dropped_video,
        0
    );
    println!("Stream H264=1 AAC=3, 1000/440/2000 Hz: packets byte-exact vs three isolated AAC encoders. RTMP2+SRT share BusA. 48 video packets shared across four subscriptions, drops=0.");
}

#[test]
fn hot_subscriptions_preserve_the_aac_grid_when_a_bus_restarts() {
    use skmix_core::AudioBusId;
    let pipe = EncodePipeline::new(&cpu(), FrameRate::Fps60, 192).unwrap();
    let mut v = video();
    let pool = FramePool::new("tones", 96, 6400);
    let q = PacketQueue::new(200);
    pipe.attach(OutputId::Rtmp1, PacketQueue::new(200)).unwrap();
    pipe.attach_bus(OutputId::Rtmp2, q.clone(), AudioBusId::BusA)
        .unwrap();
    let mut invalid = tones(&pool, 0);
    invalid[1].pts = Pts90k(1);
    assert!(pipe.try_audio_buses(&invalid).is_err());
    drop(invalid);
    for n in 0..80 {
        if n == 21 {
            pipe.set_audio_bus(OutputId::Rtmp2, AudioBusId::Master)
                .unwrap();
            assert_eq!(pipe.stats().active_aac_encoders, 1);
        } else if n == 41 {
            pipe.set_audio_bus(OutputId::Rtmp2, AudioBusId::BusA)
                .unwrap();
            assert_eq!(pipe.stats().active_aac_encoders, 2);
        }
        tick(&pipe, &pool, &mut v, &tones(&pool, n), n);
    }
    pipe.stop().unwrap();
    let mut seq = Vec::new();
    let mut previous = None;
    let mut videos = 0;
    while let Some(p) = q.try_pop() {
        if p.kind == StreamKind::AudioAac {
            if let Some(last) = previous {
                assert_eq!(p.pts.0, last + 1920);
            }
            previous = Some(p.pts.0);
            seq.push(p.audio_bus);
        } else {
            videos += 1;
        }
    }
    seq.dedup();
    assert_eq!(
        seq,
        [AudioBusId::BusA, AudioBusId::Master, AudioBusId::BusA]
    );
    assert_eq!(videos, 80);
    assert_eq!(pipe.stats().stream.dropped_audio, 0);
    assert_eq!(pipe.stats().stream.dropped_video, 0);
    println!("AAC BusA -> Master -> cold BusA: continuous 1920 PTS step, 80/80 H264");
}

#[test]
fn independent_video_reuses_the_same_bus_until_last_consumer_detaches() {
    use skmix_core::AudioBusId;
    let mut cfg = cpu();
    cfg.recording_mode = RecordingMode::Independent(cfg.stream.clone());
    let mut pipe = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    pipe.attach_bus(OutputId::Recorder, PacketQueue::new(32), AudioBusId::BusB)
        .unwrap();
    pipe.attach_bus(OutputId::Rtmp1, PacketQueue::new(32), AudioBusId::BusB)
        .unwrap();
    assert_eq!(pipe.stats().active_video_encoders, 2);
    assert_eq!(pipe.stats().active_aac_encoders, 1);
    pipe.configure(&cpu(), 256).unwrap();
    pipe.detach(OutputId::Recorder).unwrap();
    assert_eq!(pipe.stats().active_video_encoders, 1);
    assert_eq!(pipe.stats().active_aac_encoders, 1);
    pipe.detach(OutputId::Rtmp1).unwrap();
    assert_eq!(pipe.stats().active_aac_encoders, 0);
    let info = pipe
        .attach(OutputId::Recorder, PacketQueue::new(32))
        .unwrap();
    assert_eq!(info.audio_kbps, 256);
    assert!(!pipe.stats().record.active);
    pipe.stop().unwrap();
}

#[test]
fn failed_aac_session_can_be_started_again_after_detach() {
    let pipe = EncodePipeline::new(&cpu(), FrameRate::Fps60, 192).unwrap();
    let id = OutputId::Rtmp1;
    pipe.attach(id, PacketQueue::new(8)).unwrap();
    let mut bad = audio();
    bad.format.channels = 1;
    pipe.try_audio(&bad).unwrap();
    let deadline = Instant::now() + std::time::Duration::from_secs(3);
    while !pipe.failed(id) {
        assert!(
            Instant::now() < deadline,
            "AAC must reject a malformed frame"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(pipe.detach(id).is_err());
    pipe.attach(id, PacketQueue::new(8)).unwrap();
    pipe.try_video(&video()).unwrap();
    pipe.try_audio(&audio()).unwrap();
    pipe.stop().unwrap();
    assert_eq!(pipe.stats().stream.video_packets, 1);
    assert!(pipe.stats().stream.audio_packets >= 1);
}

#[test]
fn live_rate_changes_preserve_subscribers_and_independent_timestamps() {
    let mut cfg = cpu();
    cfg.stream.set_bitrate_kbps(8000).unwrap();
    cfg.recording_mode = RecordingMode::Independent(cfg.stream.clone());
    let enc = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    let queues = [
        OutputId::Rtmp1,
        OutputId::Rtmp2,
        OutputId::Srt,
        OutputId::Recorder,
    ]
    .map(|id| {
        let q = PacketQueue::new(32);
        enc.attach(id, q.clone()).unwrap();
        q
    });
    let mut f = video();
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    for i in 0..170 {
        if i == 4 {
            assert!(enc.set_stream_bitrate_kbps(499).is_err());
            assert!(enc.set_record_bitrate_kbps(150_001).is_err());
            enc.set_stream_bitrate_kbps(4400).unwrap();
        }
        if i == 12 {
            enc.set_record_bitrate_kbps(7000).unwrap();
        }
        f.pts = Pts90k(i * 1500);
        enc.try_video(&f).unwrap();
        while queues.iter().any(PacketQueue::is_empty) {
            assert!(Instant::now() < deadline, "output stalled at frame {i}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let [first, second, srt, mkv] = queues.each_ref().map(|q| q.try_pop().unwrap());
        assert!(Arc::ptr_eq(&first, &second) && Arc::ptr_eq(&first, &srt));
        assert!(!Arc::ptr_eq(&first, &mkv));
        for packet in [first, mkv] {
            assert_eq!(packet.pts, f.pts);
            assert_eq!(packet.dts, f.pts);
        }
    }
    enc.stop().unwrap();
    let stats = enc.stats();
    for (s, rate) in [(&stats.stream, 4400), (&stats.record, 7000)] {
        assert_eq!(s.target_kbps, rate);
        assert_eq!(s.changes, 1);
        assert_eq!(s.reconfig_failures, 0);
        assert_eq!(s.dropped_video, 0);
        assert_eq!(s.video_packets, 170);
        assert!(s.reconfig_mode.is_some());
    }
}

#[test]
fn shared_recording_cannot_override_the_stream_bitrate() {
    let cfg = cpu();
    let enc = EncodePipeline::new(&cfg, FrameRate::Fps60, 192).unwrap();
    assert!(enc.set_stream_bitrate_kbps(8000).is_err());
    enc.attach(OutputId::Recorder, PacketQueue::new(8)).unwrap();
    assert!(enc.set_record_bitrate_kbps(4400).is_err());
    assert_eq!(enc.stats().stream.target_kbps, cfg.stream.bitrate_kbps);
    assert!(!enc.stats().record.active);
    enc.stop().unwrap();
}
