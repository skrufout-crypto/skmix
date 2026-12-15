use super::*;
use mixer::{ProgramPools, RenderJob};
use skmix_config::{DeckLinkDuplex, SdiOutputTarget, SdiPixelFormat};
use skmix_core::{AudioFormat, ChannelId, FramePool, FrameRate, Pts90k};
use std::thread;

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !condition() {
        assert!(Instant::now() < deadline, "raw consumer stalled");
        thread::sleep(Duration::from_micros(100));
    }
}

#[test]
fn shared_uyvy_survives_ndi_stop_and_releases_last_consumer() {
    let fps = FrameRate::Fps60;
    let mut cfg = AppConfig::sports(fps);
    cfg.outputs.sdi.target = SdiOutputTarget::DeckLink {
        device_index: 1,
        device_persistent_id: Some(1001),
        duplex_mode: DeckLinkDuplex::Half,
        pixel_format: SdiPixelFormat::Uyvy8,
        preroll_frames: 3,
    };
    let (mut control, mut sink) = Broadcast::new(&cfg).unwrap();
    let demand = control.raw.demand.clone();
    assert_eq!(sink.wants_uyvy(), Some(false));
    control.raw.ndi.reset(NdiOutput::loopback(&demand));
    assert_eq!(demand.count(), 1);
    control
        .raw
        .sdi
        .reset(SdiOutput::start_mock_with_demand(&cfg.outputs.sdi, fps, &demand).unwrap());
    assert_eq!(demand.count(), 2);

    let pools = ProgramPools::new(4);
    let pcm = FramePool::new("mock audio", 4, 6400);
    for sequence in 0..12 {
        let pts = Pts90k(i64::try_from(sequence).unwrap() * 1500);
        let instant = Instant::now();
        let job = RenderJob {
            sequence,
            pts,
            instant,
            program: ChannelId::ALL[0],
            slates: [false; 4],
            uyvy: sink.wants_uyvy().unwrap(),
            fps,
        };
        assert_eq!(job.uyvy, sequence < 11);
        let video = pools.pack(job, None, |_, _| {}).unwrap();
        let audio = AudioFrame::new(
            pcm.try_acquire_shared().unwrap(),
            AudioFormat::STEREO_48K,
            800,
            pts,
            instant,
            sequence,
        )
        .unwrap();
        sink.audio(audio);
        sink.video(video);
        if sequence < 11 {
            wait_for(|| control.sdi().frames == sequence + 1);
        }
        if sequence == 4 {
            wait_for(|| control.ndi().frames == 5);
            control.stop_output(OutputId::Ndi).unwrap();
            assert_eq!(demand.count(), 1);
        }
        if sequence == 10 {
            control.stop_output(OutputId::Sdi).unwrap();
            assert_eq!(demand.count(), 0);
        }
    }
    control.stop().unwrap();
    assert_eq!(control.ndi().frames, 5);
    assert_eq!(control.sdi().frames, 11);
    assert_eq!(
        control.ndi().dropped + control.sdi().dropped + control.sdi().underruns,
        0
    );
    assert_eq!(pools.uyvy.stats().total_acquires, 11);
    assert_eq!(
        pools.uyvy.stats().in_use + pools.nv12.stats().in_use + pcm.stats().in_use,
        0
    );
    println!("NDI + SDI leases 0→1→2→1→0, NDI=5 SDI=11, drops=0, in_use=0");
}
