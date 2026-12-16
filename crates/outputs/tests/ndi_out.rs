//! Real loopback uses a unique synthetic source and retains no media.
#![cfg(feature = "ndi")]
#![forbid(unsafe_code)]
use std::{
    thread,
    time::{Duration, Instant},
};

use outputs::NdiOutput;
use skmix_config::NdiOutputConfig;
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ColorMatrix, ColorRange, FramePool, InputSender,
    MediaError, PixelFormat, Pts90k, RawVideoOutput, VideoFormat, VideoFrame, VideoInput,
    BUFFER_ALIGNMENT,
};
use skmix_inputs::{InputPools, NdiFinder, NdiInput};

const VIDEO_BYTES: usize = 1920 * 1080 * 2;
const AUDIO_BYTES: usize = 800 * 8;

fn frames(pools: &InputPools) -> (VideoFrame, AudioFrame) {
    let mut lease = pools.video.try_acquire().unwrap();
    for pair in lease.as_mut_slice().chunks_exact_mut(4) {
        pair.copy_from_slice(&[128, 128, 128, 128]);
    }
    let mut pcm = pools.audio.try_acquire().unwrap();
    for pair in pcm.as_mut_slice().chunks_exact_mut(8) {
        pair[..4].copy_from_slice(&0.25f32.to_le_bytes());
        pair[4..].copy_from_slice(&(-0.5f32).to_le_bytes());
    }
    let capture = Instant::now();
    let video = VideoFrame::new(
        lease.into_shared(),
        VideoFormat {
            width: 1920,
            height: 1080,
            pixel_format: PixelFormat::Uyvy422,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(60.0),
        },
        BUFFER_ALIGNMENT,
        Pts90k(0),
        capture,
        0,
    )
    .unwrap();
    let audio = AudioFrame::new(
        pcm.into_shared(),
        AudioFormat::STEREO_48K,
        800,
        Pts90k(0),
        capture,
        0,
    )
    .unwrap();
    (video, audio)
}

#[test]
fn unavailable_or_invalid_output_does_not_retain_media() {
    let pools = InputPools {
        video: FramePool::new("tx-video", 1, VIDEO_BYTES),
        audio: FramePool::new("tx-pcm", 1, AUDIO_BYTES),
    };
    let (v, a) = frames(&pools);
    for name in ["", "  ", "invalid\0name"] {
        let mut output = NdiOutput::new(&NdiOutputConfig {
            audio_bus: skmix_core::AudioBusId::Master,
            enabled: true,
            sender_name: name.into(),
        });
        assert!(matches!(
            RawVideoOutput::start(&mut output),
            Err(MediaError::InvalidConfig(_))
        ));
        assert!(matches!(
            output.try_submit(&v, &a),
            Err(MediaError::Disconnected)
        ));
        output.stop().unwrap();
        assert_eq!(output.stats().frames, 0);
    }
    drop((v, a));
    assert_eq!(pools.video.stats().in_use + pools.audio.stats().in_use, 0);
}

fn discover(tag: &str) -> String {
    let mut finder = NdiFinder::new().unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let suffix = format!("({tag})");
    while Instant::now() < deadline {
        let found = finder.sources(Duration::from_millis(200)).unwrap();
        let mut ours = found.into_iter().filter(|n| n.ends_with(&suffix));
        if let Some(name) = ours.next() {
            assert!(ours.next().is_none(), "test sender must be unique");
            return name;
        }
    }
    panic!("Loopback source did not appear");
}

#[test]
#[ignore = "Requires NDI 6 runtime. Publishes a temporary synthetic local test pattern."]
fn ndi_real_loopback() {
    let tag = format!("SKMIX Synthetic {}", std::process::id());
    let mut output = NdiOutput::start(&NdiOutputConfig {
        audio_bus: skmix_core::AudioBusId::Master,
        enabled: true,
        sender_name: tag.clone(),
    })
    .unwrap();
    let name = discover(&tag);
    let outgoing = InputPools {
        video: FramePool::new("tx-video", 1, VIDEO_BYTES),
        audio: FramePool::new("tx-pcm", 1, AUDIO_BYTES),
    };
    let incoming = InputPools {
        video: FramePool::new("rx-video", 4, VIDEO_BYTES * 2),
        audio: FramePool::new("rx-pcm", 24, AUDIO_BYTES * 4),
    };
    let mut input = NdiInput::new(ChannelId::ALL[0], incoming.clone(), name, false, 0);
    let (tx, rx) = InputSender::new(16);
    input.start(tx).unwrap();
    let (mut video, mut audio) = frames(&outgoing);
    let mut wrong = audio.clone();
    wrong.pts.0 = 1;
    assert!(matches!(
        output.try_submit(&video, &wrong),
        Err(MediaError::InvalidConfig(_))
    ));
    drop(wrong);
    let mut received = 0;
    let mut stereo = 0;
    let mut sent = 0;
    let mut last_pts = None;
    let mut last_audio = None;
    let mut warm = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(16) {
        if start.elapsed() >= Duration::from_secs(sent) / 60 {
            video.sequence = sent;
            audio.sequence = sent;
            video.pts = Pts90k(i64::try_from(sent).unwrap() * 1500);
            audio.pts = video.pts;
            output.try_submit(&video, &audio).unwrap();
            sent += 1;
        }
        if let Some(v) = rx.video.take() {
            assert_eq!(
                (
                    v.format.width,
                    v.format.height,
                    v.format.pixel_format,
                    v.format.source_fps
                ),
                (1920, 1080, PixelFormat::Uyvy422, Some(60.0))
            );
            assert!(v.buffer.as_slice()[1].abs_diff(128) <= 4);
            assert!(last_pts.is_none_or(|t| t < v.pts.0));
            last_pts = Some(v.pts.0);
            received += 1;
        }
        for a in rx.audio.try_iter() {
            assert_eq!(a.format, AudioFormat::STEREO_48K);
            assert!(last_audio.is_none_or(|t| t < a.pts.0));
            last_audio = Some(a.pts.0);
            let samples = &a.buffer.as_slice()[..a.num_samples_per_channel * 8];
            let l = f32::from_le_bytes(samples[..4].try_into().unwrap());
            let r = f32::from_le_bytes(samples[4..8].try_into().unwrap());
            assert!((l - 0.25).abs() < 0.0001 && (r + 0.5).abs() < 0.0001);
            stereo += 1;
        }
        if stereo > 0 && received > 0 && sent - *warm.get_or_insert(sent) >= 180 {
            break;
        }
        thread::sleep(Duration::from_micros(400));
    }
    let stats = output.stats();
    let closing = Instant::now();
    output.stop().unwrap();
    let stop = closing.elapsed();
    input.stop().unwrap();
    let sent_stats = output.stats();
    println!("NDI real loopback UYVY1080p60+48k stereo L=0.25 R=-0.5, sent={sent} received_with_preroll={received} audio={stereo} connections={} dropped={} sdk_drops={}/{} slot={} queue={} stop={stop:?}",stats.connections,sent_stats.dropped,input.dropped_frames(),input.dropped_audio_frames(),rx.video.stats().overwritten_drops,rx.audio_drops());
    assert!(received >= 170 && stereo >= 170);
    assert_eq!(input.audio_channels(), 2);
    assert_eq!(sent_stats.frames, sent);
    assert_eq!(sent_stats.audio_frames, sent);
    assert_eq!(sent_stats.dropped, 0);
    assert!(stats.connections > 0);
    assert!(stop <= Duration::from_millis(500));
    drop((rx, input, video, audio));
    let now = Instant::now();
    drop(output);
    println!("NDI final runtime release={:?}", now.elapsed());
    for pool in [
        incoming.audio,
        incoming.video,
        outgoing.audio,
        outgoing.video,
    ] {
        assert_eq!(pool.stats().in_use, 0);
        assert_eq!(pool.stats().acquire_failures, 0);
    }
}
