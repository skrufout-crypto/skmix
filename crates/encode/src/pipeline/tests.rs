use super::*;
use skmix_config::AppConfig;

#[test]
fn expired_drain_revokes_routes_and_quarantines_the_worker() {
    let pipe = EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap();
    let lane = &pipe.handle.lanes[0];
    lane.outputs.write()[0] = Some(PacketQueue::new(8));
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
