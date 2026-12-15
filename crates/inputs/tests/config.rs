//! Construction must not start a worker, open a path or contact the network.
#![forbid(unsafe_code)]
use inputs::{from_config, InputPools};
use skmix_config::InputSourceConfig as Source;
use skmix_core::{ChannelId, FramePool, FrameRate};

#[test]
fn network_adapters_are_lazy_and_respect_build_features() {
    let id = ChannelId::ALL[0];
    let pools = pools();
    let mut channel = skmix_config::InputChannelConfig {
        label: "camera".into(),
        audio_channel_pair: 7,
        source: Source::Ndi {
            source_name: "studio".into(),
            allow_low_bandwidth: true,
        },
    };
    let create = |item: &skmix_config::InputChannelConfig| {
        inputs::from_channel_config(id, pools.clone(), item, FrameRate::Fps60)
    };
    let ndi = create(&channel);
    assert_eq!(ndi.is_ok(), cfg!(feature = "ndi"));
    if let Ok(input) = ndi {
        assert_eq!(input.unwrap().channel(), id);
    }
    channel.audio_channel_pair = 8;
    assert!(
        matches!(create(&channel), Err(skmix_core::MediaError::InvalidConfig(s)) if s.contains("pair"))
    );
    channel.audio_channel_pair = 0;
    channel.source = Source::Srt {
        mode: skmix_config::SrtMode::Listener,
        address: "127.0.0.1".into(),
        port: 9000,
        latency_ms: 120,
        passphrase: None,
        stream_id: None,
    };
    let srt = create(&channel);
    assert_eq!(srt.is_ok(), cfg!(feature = "srt"));
    if let Ok(input) = srt {
        assert_eq!(input.unwrap().channel(), id);
    }
    assert_eq!(pools.video.stats().total_acquires, 0);
    assert_eq!(pools.audio.stats().total_acquires, 0);
}

fn pools() -> InputPools {
    InputPools {
        video: FramePool::new("factory-video", 1, 256),
        audio: FramePool::new("factory-audio", 1, 256),
    }
}

#[test]
fn disabled_and_software_sources_are_lazy() {
    let pools = pools();
    let id = ChannelId::ALL[2];
    let create = |source: &Source| from_config(id, pools.clone(), source, FrameRate::Fps50);
    assert!(create(&Source::Disabled).unwrap().is_none());
    for src in [
        Source::TestPattern {
            width: 1280,
            height: 720,
            fps: 30,
            tone_hz: 1000,
        },
        Source::Png {
            path: "absent.png".into(),
        },
    ] {
        assert_eq!(create(&src).unwrap().unwrap().channel(), id);
    }
    assert_eq!(pools.video.stats().total_acquires, 0);
    assert_eq!(pools.audio.stats().total_acquires, 0);
}

#[test]
fn file_and_network_sources_follow_the_feature_flag() {
    let id = ChannelId::ALL[3];
    for src in [
        Source::Mp4Loop {
            path: "absent.mp4".into(),
            hw_decode: true,
        },
        Source::H264Stream {
            url: "tcp://127.0.0.1:1".into(),
            rw_timeout_ms: 500,
            hw_decode: false,
        },
    ] {
        let adapter = from_config(id, pools(), &src, FrameRate::Fps60);
        #[cfg(feature = "ffmpeg")]
        assert_eq!(adapter.unwrap().unwrap().channel(), id);
        #[cfg(not(feature = "ffmpeg"))]
        assert!(
            matches!(adapter, Err(skmix_core::MediaError::InvalidConfig(msg)) if msg.contains("ffmpeg"))
        );
    }
}
