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
    assert!(!sink.wants_nv12());
    let mut snapshot = TelemetrySnapshot::new(ChannelId::ALL[0], fps);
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
        if sequence == 2 {
            control
                .command(&ControlCommand::SetOutputAudioBus(
                    OutputId::Ndi,
                    AudioBusId::BusA,
                ))
                .unwrap();
            control.service(&mut snapshot).unwrap();
            assert_eq!(
                snapshot.outputs[OutputId::Ndi.index()].0,
                OutputStatus::Running
            );
            assert!(!sink.wants_nv12());
        }
        sink.audio(audio);
        sink.video(video);
        if sequence < 11 {
            wait_for(|| control.sdi().frames == sequence + 1);
        }
        // Both workers retain a lease on the same frame. The synthetic
        // producer runs without a media clock, so pace it against both
        // consumers before it can exhaust the four-slot pool.
        if sequence < 5 {
            wait_for(|| control.ndi().frames == sequence + 1);
        }
        if sequence == 4 {
            control.stop_output(OutputId::Ndi).unwrap();
            assert_eq!(demand.count(), 1);
        }
        if sequence == 10 {
            control.stop_output(OutputId::Sdi).unwrap();
            assert_eq!(demand.count(), 0);
        }
    }
    control.stop().unwrap();
    assert_stopped(&mut control);
    assert_eq!(pools.uyvy.stats().total_acquires, 11);
    assert_eq!(
        pools.uyvy.stats().in_use + pools.nv12.stats().in_use + pcm.stats().in_use,
        0
    );
    println!("NDI + SDI leases 0→1→2→1→0, NDI=5 SDI=11, drops=0, in_use=0");
}

fn assert_stopped(control: &mut Broadcast) {
    let mut snapshot = TelemetrySnapshot::new(ChannelId::ALL[0], FrameRate::Fps60);
    control.service(&mut snapshot).unwrap();
    assert_eq!(
        snapshot.outputs[OutputId::Ndi.index()].0,
        OutputStatus::Stopped
    );
    assert_eq!(
        snapshot.outputs[OutputId::Sdi.index()].0,
        OutputStatus::Stopped
    );
    assert_eq!(snapshot.outputs[OutputId::Ndi.index()].1.packets_sent, 5);
    assert_eq!(
        snapshot.outputs[OutputId::Sdi.index()].1.packets_sent,
        control.sdi().scheduled
    );
    assert_eq!(
        snapshot.active_aac_encoders + snapshot.active_video_encoders,
        0
    );
    assert_eq!(control.ndi().frames, 5);
    assert_eq!(control.sdi().frames, 11);
    assert_eq!(
        control.ndi().dropped + control.sdi().dropped + control.sdi().underruns,
        0
    );
}

#[cfg(feature = "bench-live")]
#[test]
fn explicit_record_ignores_autostart_flag_and_retains_final_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let fps = FrameRate::Fps60;
    let mut cfg = AppConfig::sports(fps);
    cfg.encode.stream.backend = VideoBackend::X264;
    cfg.encode.stream.preset = "ultrafast".into();
    cfg.encode.stream.bframes = 0;
    cfg.encode.stream.lookahead_frames = 0;
    cfg.encode.stream.aq_mode = 0;
    cfg.encode.recording_mode = skmix_config::RecordingMode::SameAsStream;
    cfg.outputs.recording.enabled = false;
    cfg.outputs.recording.output_dir = dir.path().to_path_buf();
    cfg.outputs.recording.min_free_space_mb = 500;
    let id = OutputId::Recorder;
    let (mut control, mut sink) = Broadcast::new(&cfg).unwrap();
    let mut snapshot = TelemetrySnapshot::new(ChannelId::ALL[0], fps);
    assert!(!sink.wants_nv12());
    control.command(&ControlCommand::StartOutput(id)).unwrap();
    control.service(&mut snapshot).unwrap();
    assert!(sink.wants_nv12());
    assert_eq!(
        (snapshot.active_video_encoders, snapshot.active_aac_encoders),
        (1, 1)
    );
    let video = ProgramPools::new(4);
    let pcm = FramePool::new("mock-rec-audio", 12, 6400);
    for sequence in 0..4 {
        let instant = Instant::now();
        let pts = Pts90k(i64::try_from(sequence).unwrap() * 1500);
        let job = RenderJob {
            sequence,
            pts,
            instant,
            program: ChannelId::ALL[0],
            slates: [false; 4],
            uyvy: false,
            fps,
        };
        sink.video(video.pack(job, None, |buf, _| buf.fill(16)).unwrap());
        sink.audio(
            AudioFrame::new(
                pcm.try_acquire_shared().unwrap(),
                AudioFormat::STEREO_48K,
                800,
                pts,
                instant,
                sequence,
            )
            .unwrap(),
        );
    }
    control.command(&ControlCommand::StopOutput(id)).unwrap();
    control.stop().unwrap();
    control.service(&mut snapshot).unwrap();
    assert!(!sink.wants_nv12());
    assert_eq!(
        (snapshot.active_video_encoders, snapshot.active_aac_encoders),
        (0, 0)
    );
    assert_eq!(snapshot.outputs[id.index()].0, OutputStatus::Stopped);
    assert!(snapshot.outputs[id.index()].1.packets_sent > 4);
    assert_eq!(control.encoders().stream.video_packets, 4);
    assert_eq!(control.output(id).unwrap().video, 4);
    assert!(snapshot.recording.bytes > 0);
    assert_eq!(video.nv12.stats().in_use + pcm.stats().in_use, 0);
}
