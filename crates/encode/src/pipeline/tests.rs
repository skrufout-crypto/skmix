use super::*;
use skmix_config::AppConfig;

#[test]
fn shared_recording_keeps_late_b_frames_and_the_nearest_audio_boundary() {
    let mut tail = RecordBoundary::default();
    let packet = |kind, pts, dts, duration_90k| EncodedPacket {
        audio_bus: skmix_core::AudioBusId::Master,
        kind,
        data: Arc::default(),
        pts: skmix_core::Pts90k(pts),
        dts: skmix_core::Pts90k(dts),
        duration_90k,
        is_keyframe: false,
        sequence: 0,
    };
    let video = |pts, dts| packet(StreamKind::VideoH264, pts, dts, 1500);
    let audio = |pts| packet(StreamKind::AudioAac, pts, pts, 1920);
    assert!(tail.accept(&video(0, -3000)));
    assert!(tail.accept(&video(4500, -1500)));
    tail.closing = true;
    assert!(tail.accept(&video(1500, 0)));
    assert!(tail.accept(&video(3000, 1500)));
    assert!(!tail.accept(&video(9000, 3000)));
    assert!(tail.accept(&audio(3840)));
    assert!(!tail.accept(&audio(5760)));
    assert!(!tail.done);
    assert!(!tail.accept(&video(6000, 6000)));
    assert!(tail.done);
}

#[test]
fn expired_drain_revokes_routes_and_quarantines_the_worker() {
    let pipe = EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap();
    let lane = &pipe.handle.lanes[0];
    lane.outputs.write()[0] = Some(Destination {
        token: 1,
        queue: PacketQueue::new(8),
    });
    let (release, gate) = bounded(1);
    let worker = Worker {
        config: CodecConfig {
            fps: FrameRate::Fps60,
            video_extradata: Vec::new(),
            audio_extradata: Vec::new(),
            video_kbps: 8000,
            audio_kbps: 192,
        },
        join: thread::spawn(move || gate.recv().map_err(|_| MediaError::Disconnected)),
        retiring: false,
    };
    {
        let mut ctrl = pipe.control.lock();
        ctrl.workers[0] = Some(worker);
        assert!(matches!(
            join(&mut ctrl.workers[0], lane, Instant::now()),
            Err(MediaError::Timeout)
        ));
    }
    assert!(lane.outputs.read().iter().all(Option::is_none));
    assert!(matches!(
        pipe.attach(OutputId::Rtmp2, PacketQueue::new(8)),
        Err(MediaError::Timeout)
    ));
    assert!(lane.outputs.read().iter().all(Option::is_none));
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pipe.control.lock().workers[0]
        .as_ref()
        .unwrap()
        .join
        .is_finished()
    {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    pipe.stop().unwrap();
    assert!(pipe.control.lock().workers[0].is_none());
}
