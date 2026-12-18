use super::avc::{Framing, Video};
use super::*;
use skmix_core::{AudioBusId, FrameRate, Pts90k};

fn codec() -> CodecConfig {
    // Annex B from a synthetic 1080p50 x264 frame.
    CodecConfig {
        fps: FrameRate::Fps50,
        video_extradata: vec![
            0, 0, 0, 1, 103, 100, 0, 42, 172, 217, 64, 120, 2, 39, 229, 192, 68, 0, 0, 3, 0, 4, 0,
            0, 3, 1, 144, 60, 96, 198, 88, 0, 0, 0, 1, 104, 239, 143, 203,
        ],
        audio_extradata: vec![0x11, 0x90],
        video_kbps: 8000,
        audio_kbps: 192,
    }
}

fn idr(mut annex_b: Vec<u8>, n: u32) -> EncodedPacket {
    // Only the NAL type is needed to exercise FLV packetization.
    annex_b.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]);
    let ts = Pts90k(i64::from(n) * 1800);
    EncodedPacket {
        audio_bus: AudioBusId::Master,
        kind: StreamKind::VideoH264,
        data: Arc::new(annex_b),
        pts: ts,
        dts: ts,
        duration_90k: 1800,
        is_keyframe: true,
        sequence: u64::from(n),
    }
}

#[test]
fn flv_writes_new_sequence_header_only_before_changed_idr() {
    let codec = codec();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stream.flv");
    let mut mux = Muxer::new(Format::Flv, &codec, Arc::default(), u64::MAX)
        .unwrap()
        .attach(Sink::File(File::create(&path).unwrap()), Format::Flv)
        .unwrap();
    let initial = mux.video.initial(&codec.video_extradata);
    assert_eq!(&initial[..6], &[1, 100, 0, 42, 0xff, 0xe1]);
    assert!(initial.ends_with(&[0xfd, 0xf8, 0xf8, 0]));
    for (n, level) in [42, 42, 41, 41, 42].into_iter().enumerate() {
        // A shorter Annex B start code must not trigger a configuration change.
        let mut data = codec.video_extradata[1..].to_vec();
        data[6] = level;
        mux.write(&idr(data, u32::try_from(n).unwrap()), 0).unwrap();
    }
    mux.finish().unwrap();
    drop(mux);

    let file = std::fs::read(path).unwrap();
    let mut tags = &file[13..]; // File header and PreviousTagSize0.
    let mut order = Vec::new();
    while !tags.is_empty() {
        let size = |i| u32::from_be_bytes([0, tags[i], tags[i + 1], tags[i + 2]]);
        let body = &tags[11..11 + usize::try_from(size(1)).unwrap()];
        if tags[0] == 9 && body[1] <= 1 {
            assert_eq!(body[0], 0x17);
            // Sequence header: AVCDecoderConfigurationRecord level_idc.
            // Video packet: level_idc in the first length-prefixed SPS.
            let level = if body[1] == 0 {
                assert_eq!(body[5], 1);
                assert!(body.ends_with(&[0xfd, 0xf8, 0xf8, 0]));
                body[8]
            } else {
                assert!(body.ends_with(&[0, 0, 0, 3, 0x65, 0x88, 0x84]));
                body[12]
            };
            order.push((size(4), body[1], level));
        }
        tags = &tags[11 + body.len() + 4..];
    }
    assert_eq!(
        order,
        [
            (0, 0, 42),
            (0, 1, 42),
            (20, 1, 42),
            (40, 0, 41),
            (40, 1, 41),
            (60, 1, 41),
            (80, 0, 42),
            (80, 1, 42),
        ]
    );
}

fn materialize(framing: Framing, packet: &EncodedPacket) -> Vec<u8> {
    let len = framing.size(&packet.data).unwrap();
    let mut bytes = Vec::with_capacity(len);
    framing
        .parts(&packet.data, |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert_eq!(bytes.len(), len);
    bytes
}

#[test]
fn avc_framing_keeps_escaped_bytes_and_the_shared_access_unit() {
    let source = vec![0, 0, 0, 1, 6, 0, 0, 3, 1, 0x80];
    let packet = idr(source, 0);
    let initial = packet.data.as_ref().clone();
    let codec = codec();
    let mut flv = Video::new(Format::Flv, &codec.video_extradata);
    let (mode, extra) = flv.prepare(&packet).unwrap();
    assert_eq!(mode, Framing::LengthPrefixed);
    assert!(extra.is_none());
    assert_eq!(
        materialize(mode, &packet),
        [0, 0, 0, 6, 6, 0, 0, 3, 1, 0x80, 0, 0, 0, 3, 0x65, 0x88, 0x84]
    );
    assert!(mode.size(&[0, 0, 1]).is_err());
    for format in [Format::Mkv, Format::Mp4] {
        let mut file = Video::new(format, &codec.video_extradata);
        let (mode, extra) = file.prepare(&packet).unwrap();
        assert_eq!(materialize(mode, &packet), initial);
        assert!(extra.is_none());
    }
    assert_eq!(*packet.data, initial);
}

#[test]
fn flv_pps_changes_are_local_and_annex_b_fallback_updates_framing() {
    // Main profile, no High-profile extension in its configuration record.
    let header = [0, 0, 1, 0x67, 77, 0, 42, 0x80, 0, 0, 1, 0x68, 0x80];
    let mut a = Video::new(Format::Flv, &header);
    let mut b = Video::new(Format::Flv, &header);
    assert_eq!(
        a.initial(&header),
        [1, 77, 0, 42, 0xff, 0xe1, 0, 5, 0x67, 77, 0, 42, 0x80, 1, 0, 2, 0x68, 0x80]
    );
    let mut next = header.to_vec();
    *next.last_mut().unwrap() = 0x81;
    let packet = idr(next.clone(), 1);
    let (mode, extra) = a.prepare(&packet).unwrap();
    assert_eq!(mode, Framing::LengthPrefixed);
    assert!(extra.unwrap().ends_with(&[0x68, 0x81]));
    assert!(a.prepare(&packet).unwrap().1.is_none());
    assert!(b.prepare(&packet).unwrap().1.is_some());

    // A profile with extra SPS data must stay on the native muxer path.
    next[6] = 41;
    next.extend_from_slice(&[0, 0, 1, 0x6d, 0x80]);
    let mut native = Video::new(Format::Flv, &next);
    assert_eq!(native.initial(&next), next);
    let other = idr(next, 2);
    assert_eq!(native.prepare(&other).unwrap().0, Framing::Plain);
    let (mode, extra) = a.prepare(&other).unwrap();
    assert_eq!(mode, Framing::Plain);
    assert!(extra.unwrap().ends_with(&[0x6d, 0x80]));
    assert_eq!(materialize(mode, &other), *other.data);
    let (mode, extra) = a.prepare(&packet).unwrap();
    assert_eq!(mode, Framing::LengthPrefixed);
    assert_eq!(extra.unwrap()[0], 1);
}

#[cfg(feature = "srt")]
#[test]
fn ts_supplies_one_aud_only_for_video_that_lacks_it() {
    let codec = codec();
    let mut ts = Video::new(Format::Ts, &codec.video_extradata);
    let mut packet = idr(codec.video_extradata.clone(), 0);
    let (mode, extra) = ts.prepare(&packet).unwrap();
    assert_eq!(mode, Framing::PrefixAud);
    let result = materialize(mode, &packet);
    assert_eq!(&result[..6], &[0, 0, 0, 1, 9, 0xf0]);
    assert_eq!(&result[6..], packet.data.as_slice());
    assert!(extra.is_none());
    packet.kind = StreamKind::AudioAac;
    assert_eq!(ts.prepare(&packet).unwrap().0, Framing::Plain);
    for delimiter in [vec![0, 0, 0, 1, 9, 0xf0], vec![0, 0, 1, 9, 0x10]] {
        let mut units = codec.video_extradata.clone();
        units.extend_from_slice(&delimiter);
        let existing = idr(units, 1);
        let (mode, extra) = ts.prepare(&existing).unwrap();
        assert_eq!(materialize(mode, &existing), *existing.data);
        assert!(extra.is_none());
    }
}
