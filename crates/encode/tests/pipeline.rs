//! Exercise the real asynchronous paths on CPU without a GPU or a network.
#![cfg(feature = "gpl-codecs")]
#![forbid(unsafe_code)]
use encode::{EncodePipeline, PacketQueue, VideoEncoder};
use skmix_config::{AppConfig, EncodeConfig, RecordingMode, VideoBackend};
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
    let mut lease = FramePool::new("padded video", 1, 2048 * 1620)
        .try_acquire()
        .unwrap();
    let (y, uv) = lease.as_mut_slice().split_at_mut(2048 * 1080);
    y.fill(16);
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
    let mut lease = FramePool::new("stereo", 1, 6400).try_acquire().unwrap();
    lease.as_mut_slice().fill(0);
    AudioFrame::new(
        lease.into_shared(),
        AudioFormat::STEREO_48K,
        800,
        Pts90k(0),
        Instant::now(),
        0,
    )
    .unwrap()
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
