//! Device probing is opt-in. The AAC test runs whenever `FFmpeg` is linked.
#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]
use encode::{probe_available_encoders, AudioEncoder, VideoEncoder};
use skmix_config::{AppConfig, VideoBackend};
use skmix_core::{
    AudioFormat, AudioFrame, EncodedPacket, FramePool, FrameRate, Pts90k, StreamKind,
};
use std::time::Instant;

fn audio_frame(index: u64) -> AudioFrame {
    let pool = FramePool::new("clip", 1, 6400);
    let mut lease = pool.try_acquire().unwrap();
    let amp = 10_f32.powf(1.5 / 20.0);
    for (i, s) in lease.as_mut_slice()[..6400].chunks_exact_mut(4).enumerate() {
        let v = match i % 5 {
            0 => amp,
            1 => -amp,
            2 => f32::NAN,
            3 => f32::INFINITY,
            _ => 0.0,
        };
        s.copy_from_slice(&v.to_le_bytes());
    }
    AudioFrame::new(
        lease.into_shared(),
        AudioFormat::STEREO_48K,
        800,
        Pts90k(i64::try_from(index).unwrap() * 1500),
        Instant::now(),
        index,
    )
    .unwrap()
}

// Build ADTS only for an explicit out-of-band decode check. The production
// encoder returns raw AAC and a separate AudioSpecificConfig.
fn dump_aac(packets: &[EncodedPacket]) {
    let Some(path) = std::env::var_os("SKMIX_AAC_DUMP") else {
        return;
    };
    let mut data = Vec::new();
    for pkt in packets {
        let len = u16::try_from(pkt.data.len() + 7).unwrap();
        assert!(len <= 8191);
        let [hi, lo] = (len << 5).to_be_bytes();
        data.extend_from_slice(&[
            0xff,
            0xf1,
            0x4c,
            0x80 | u8::try_from(len >> 11).unwrap(),
            hi,
            lo | 31,
            0xfc,
        ]);
        data.extend_from_slice(&pkt.data);
    }
    std::fs::write(path, data).unwrap();
}

#[test]
fn clip_nonfinite_and_overrange_then_flush_a_partial_block() {
    let mut encoder = AudioEncoder::new(192).unwrap();
    assert!(encoder.extradata().len() >= 2);
    let mut packets = Vec::new();
    for i in 0..61 {
        encoder
            .encode(&audio_frame(i), |p| packets.push(p))
            .unwrap();
    }
    encoder.flush(|p| packets.push(p)).unwrap();
    encoder.flush(|_| panic!("duplicate drain packet")).unwrap();
    assert!(encoder.encode(&audio_frame(62), |_| {}).is_err());
    assert_eq!(encoder.clipped_samples(), 61 * 1280);
    assert!(packets.len() >= 48);
    assert!(packets.iter().all(|p| p.kind == StreamKind::AudioAac
        && p.pts == p.dts
        && p.duration_90k == 1920
        && !p.data.is_empty()));
    assert!(packets.windows(2).all(|p| p[1].pts.0 - p[0].pts.0 == 1920));
    let end = packets.last().unwrap().pts.0 + 1920;
    assert!(end >= 61 * 1500);
    println!("AAC {} stereo 48000 Hz 192 kb/s +1.5 dBFS, NaN and infinity; channels counted independently; clipped_samples={} expected={} packets={} first_pts={} end_pts={} input_ticks={} duration=1920",encoder.name(),encoder.clipped_samples(),61*1280,packets.len(),packets[0].pts.0,end,61*1500);
    dump_aac(&packets);
}

#[test]
fn missing_pcm_is_replaced_with_silence_at_the_original_sample_positions() {
    let encode = |gap: bool| {
        let mut encoder = AudioEncoder::with_fdk_priority(192, false).unwrap();
        let mut packets = Vec::new();
        // Simulate a dropped mixer buffer. Timestamps are 0, 1500, 4500.
        for i in 0..4 {
            if gap && i == 2 {
                continue;
            }
            let mut input = audio_frame(i);
            if i == 2 {
                let mut silence = FramePool::new("silence", 1, 6400).try_acquire().unwrap();
                silence.as_mut_slice().fill(0);
                input.buffer = silence.into_shared();
            }
            encoder.encode(&input, |pkt| packets.push(pkt)).unwrap();
        }
        encoder.flush(|pkt| packets.push(pkt)).unwrap();
        assert_eq!(encoder.clipped_samples(), 3 * 1280);
        assert_eq!(packets.last().unwrap().pts.0 + 1920, 7680);
        packets
            .into_iter()
            .map(|p| (p.pts, p.data))
            .collect::<Vec<_>>()
    };
    assert_eq!(encode(true), encode(false));
}

#[test]
fn repeated_and_overlapping_pcm_does_not_move_the_clock() {
    let mut encoder = AudioEncoder::with_fdk_priority(192, false).unwrap();
    let mut packets = Vec::new();
    for pts in [0, 0, 750, 2250] {
        let mut frame = audio_frame(0);
        frame.pts = Pts90k(pts);
        encoder.encode(&frame, |p| packets.push(p)).unwrap();
    }
    // 800 + 0 + 400 + 800 = 2000 stereo samples. Four out of five
    // channel samples in the fixture need sanitization.
    encoder.flush(|p| packets.push(p)).unwrap();
    assert_eq!(encoder.clipped_samples(), 3200);
    assert_eq!(packets.last().unwrap().pts.0 + 1920, 3840);
}

#[test]
fn rounding_irregular_block_timestamps_does_not_accumulate_sample_errors() {
    let mut encoder = AudioEncoder::with_fdk_priority(192, false).unwrap();
    let mut frame = audio_frame(0);
    frame.num_samples_per_channel = 799;
    for i in 0..64 {
        frame.pts = Pts90k(37 + (i * 799 * 15 + 4) / 8);
        encoder.encode(&frame, |_| {}).unwrap();
    }
    encoder.flush(|_| {}).unwrap();
    // The last two channel samples in the 800-pair fixture are +inf and 0.
    assert_eq!(encoder.clipped_samples(), 64 * 1279);
}

#[test]
fn large_pcm_jump_skips_whole_aac_blocks_without_an_unbounded_fill() {
    let mut encoder = AudioEncoder::with_fdk_priority(192, false).unwrap();
    let mut packets = Vec::new();
    for i in [0, 6000, 6001] {
        encoder
            .encode(&audio_frame(i), |p| packets.push(p))
            .unwrap();
    }
    encoder.flush(|p| packets.push(p)).unwrap();
    assert!(packets.len() < 10);
    assert!(packets.windows(2).all(|p| p[1].pts.0 > p[0].pts.0));
    assert!(packets.last().unwrap().pts.0 + 1920 >= 6002 * 1500);
}

#[test]
fn native_aac_fallback_and_range_validation() {
    assert_eq!(
        AudioEncoder::with_fdk_priority(320, false).unwrap().name(),
        "aac"
    );
    assert!(AudioEncoder::new(128).is_ok());
    assert!(AudioEncoder::new(127).is_err());
    assert!(AudioEncoder::new(321).is_err());
}

#[test]
#[ignore = "hardware encoder probe on the broadcast workstation"]
fn hardware_probe() {
    let detected = probe_available_encoders();
    println!("probe_available_encoders = {detected:?}");
    let mut p = AppConfig::default().encode.stream;
    p.bitrate_kbps = 8000;
    p.max_bitrate_kbps = Some(8000);
    p.vbv_buffer_kbps = Some(16000);
    for (backend, preset, bframes, lookahead) in [
        (VideoBackend::Nvenc, "p7", 3, 32),
        (VideoBackend::Nvenc, "p4", 0, 0),
        (VideoBackend::Qsv, "fast", 0, 0),
        (VideoBackend::Amf, "balanced", 0, 0),
        (VideoBackend::X264, "medium", 3, 32),
        (VideoBackend::X264, "veryfast", 0, 0),
    ] {
        p.backend = backend;
        p.preset = preset.into();
        p.bframes = bframes;
        p.lookahead_frames = lookahead;
        p.multipass = preset == "p7";
        p.aq_mode = if lookahead > 0 { 3 } else { 0 };
        let result = VideoEncoder::new(&p, FrameRate::Fps60);
        match &result {
            Ok(v) => println!(
                "{backend:?} {preset} global_header={} degraded={}",
                v.extradata().len(),
                v.degraded()
            ),
            Err(e) => println!("{backend:?} {preset} unavailable: {e}"),
        }
        if detected.contains(&backend) {
            assert!(result.is_ok());
        }
    }
    assert_ne!(detected.len(), 0);
}
