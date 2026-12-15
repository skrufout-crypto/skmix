//! Construction must not start a worker, open a path or contact the network.
#![forbid(unsafe_code)]
use inputs::{from_config, InputPools};
use skmix_config::InputSourceConfig as Source;
use skmix_core::{ChannelId, FramePool, FrameRate};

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
