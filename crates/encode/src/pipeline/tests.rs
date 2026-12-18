use super::*;
use skmix_config::AppConfig;
use skmix_core::{ColorMatrix, ColorRange, FramePool, PixelFormat, Pts90k, VideoFormat};

fn nv12(pts: i64) -> VideoFrame {
    let lease = FramePool::new("cadence", 1, 6).try_acquire().unwrap();
    VideoFrame::new(
        lease.into_shared(),
        VideoFormat {
            width: 2,
            height: 2,
            pixel_format: PixelFormat::Nv12,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            source_fps: Some(50.0),
        },
        1,
        Pts90k(pts),
        Instant::now(),
        0,
    )
    .unwrap()
}

#[test]
fn independent_recording_never_receives_the_stream_quantizer() {
    for mode in [
        StreamFpsMode::ProjectNative,
        StreamFpsMode::HalfRateDecimate,
    ] {
        let handle = EncodeHandle::default();
        let (stream_tx, stream_rx) = bounded(4);
        let (record_tx, record_rx) = bounded(4);
        *handle.lanes[0].tx.write() = Some(Ingress::new(
            stream_tx,
            mode,
            mode.output_fps(FrameRate::Fps50),
        ));
        *handle.lanes[1].tx.write() = Some(Ingress::new(
            record_tx,
            StreamFpsMode::ProjectNative,
            FrameRate::Fps50,
        ));
        assert_eq!(handle.video_lanes(), [true, true]);
        let native = nv12(0);
        let stream = nv12(0);
        handle.try_video_pair(&native, Some(&stream)).unwrap();
        let Work::Video(frame, _, _) = stream_rx.try_recv().unwrap() else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(&frame.buffer, &stream.buffer));
        let Work::Video(frame, _, _) = record_rx.try_recv().unwrap() else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(&frame.buffer, &native.buffer));
        handle
            .try_video_lanes(&stream, None, [true, false])
            .unwrap();
        assert!(record_rx.is_empty());
        assert_eq!(stream_rx.len(), 1);
        assert!(handle.try_video_pair(&native, Some(&nv12(1800))).is_err());
        assert_eq!(record_rx.len(), 1);
        assert_eq!(stream_rx.len(), 1);
    }
}

#[test]
fn rejected_or_skipped_pairs_keep_the_idr_and_do_not_interrupt_native_recording() {
    let handle = EncodeHandle::default();
    let (stream_tx, stream_rx) = bounded(4);
    let (record_tx, record_rx) = bounded(4);
    *handle.lanes[0].tx.write() = Some(Ingress::new(
        stream_tx,
        StreamFpsMode::HalfRateBlend,
        FrameRate::Fps25,
    ));
    *handle.lanes[1].tx.write() = Some(Ingress::new(
        record_tx,
        StreamFpsMode::ProjectNative,
        FrameRate::Fps50,
    ));
    handle.request_keyframe().unwrap();
    let native = nv12(0);
    let blend = nv12(3600);
    handle.try_video(&native).unwrap();
    assert!(handle.try_video_pair(&nv12(1800), Some(&blend)).is_err());
    handle.try_video(&nv12(3600)).unwrap();
    handle.try_video_pair(&nv12(5400), Some(&blend)).unwrap();
    assert_eq!(stream_rx.len(), 1);
    let Work::Video(frame, _, key) = stream_rx.try_recv().unwrap() else {
        unreachable!()
    };
    assert!(key);
    assert_eq!(frame.pts, blend.pts);
    assert!(Arc::ptr_eq(&frame.buffer, &blend.buffer));
    assert_eq!(handle.lanes[0].stats().dropped_video, 1);
    assert_eq!(record_rx.len(), 4);
    let Work::Video(first, _, key) = record_rx.try_recv().unwrap() else {
        unreachable!()
    };
    assert!(key);
    assert!(Arc::ptr_eq(&first.buffer, &native.buffer));
    assert_eq!(handle.lanes[1].stats().dropped_video, 0);
}

#[test]
fn decimation_locks_to_program_pts_even_after_a_late_attach_or_tick_gap() {
    for (project, half) in [
        (FrameRate::Fps50, FrameRate::Fps25),
        (FrameRate::Fps60, FrameRate::Fps30),
    ] {
        let ingress = Ingress::new(bounded(1).0, StreamFpsMode::HalfRateDecimate, half);
        for n in [1, 2, 4, 5, 6, 1_000_000] {
            let frame = nv12(n * project.pts_increment_90khz());
            let Some(chosen) = ingress.select(&frame, None).unwrap() else {
                assert_eq!(n % 2, 1);
                continue;
            };
            assert_eq!(n % 2, 0);
            assert_eq!(chosen.pts.0, n / 2 * half.pts_increment_90khz());
            assert!(Arc::ptr_eq(&chosen.buffer, &frame.buffer));
        }
        assert!(ingress.select(&nv12(1), None).is_err());
    }
}

#[test]
fn late_subscriber_ignores_queued_idrs_and_audio_without_muting_the_live_stream() {
    let handle = EncodeHandle::default();
    let lane = &handle.lanes[0];
    let (sender, rx) = bounded(8);
    let live = PacketQueue::new(8);
    let record = PacketQueue::new(2);
    lane.subscribe(
        OutputId::Rtmp1,
        1,
        live.clone(),
        Some(Ingress::new(
            sender,
            StreamFpsMode::HalfRateDecimate,
            FrameRate::Fps25,
        )),
    );
    // Keep an entire GOP and another IDR in the mailbox until REC joins.
    for i in 0..8 {
        if i == 4 {
            handle.request_keyframe().unwrap();
        }
        handle.try_video(&nv12(i * 1800)).unwrap();
    }
    lane.subscribe(OutputId::Recorder, 2, record.clone(), None);
    handle.try_video(&nv12(14_400)).unwrap();
    handle.try_video(&nv12(16_200)).unwrap();
    handle.try_video(&nv12(18_000)).unwrap();
    assert_eq!(rx.len(), 6);
    for (n, event) in rx.try_iter().enumerate() {
        let Work::Video(frame, _, key) = event else {
            unreachable!()
        };
        assert_eq!(key, matches!(n, 0 | 2 | 4));
        let mut packet = EncodedPacket {
            kind: StreamKind::VideoH264,
            audio_bus: AudioBusId::Master,
            data: Arc::default(),
            pts: frame.pts,
            dts: frame.pts,
            duration_90k: 3600,
            is_keyframe: key,
            sequence: n as u64,
        };
        if n == 3 {
            packet.kind = StreamKind::AudioAac;
            lane.emit(&Arc::new(packet.clone()), Some([0, 0, 2, 0]));
            packet.kind = StreamKind::VideoH264;
        }
        let packet = Arc::new(packet);
        lane.emit(&packet, None);
        assert!(Arc::ptr_eq(&packet, &live.try_pop().unwrap()));
        if n < 4 {
            assert!(record.is_empty());
        } else {
            assert!(Arc::ptr_eq(&packet, &record.try_pop().unwrap()));
        }
    }
    assert_eq!(record.dropped_count(), 0);
}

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

fn mock_worker(packets_done: Receiver<bool>, join: JoinHandle<Result<(), MediaError>>) -> Worker {
    Worker {
        packets_done,
        config: Arc::new(Mutex::new(CodecConfig {
            fps: FrameRate::Fps60,
            video_extradata: Vec::new(),
            audio_extradata: Vec::new(),
            video_kbps: 8000,
            audio_kbps: 192,
        })),
        join,
        retiring: false,
    }
}

#[test]
fn pending_srt_promotion_allows_shutdown_and_cannot_publish_after_revocation() {
    let pipe =
        Arc::new(EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap());
    let lane = &pipe.handle.lanes[0];
    let (tx, rx) = bounded(1);
    lane.subscribe(
        OutputId::Srt,
        1,
        PacketQueue::new(8),
        Some(Ingress::new(
            tx,
            StreamFpsMode::ProjectNative,
            FrameRate::Fps60,
        )),
    );
    lane.meter.lock().active = true;
    let (notify, packets_done) = bounded(1);
    let (queued, ready) = bounded(1);
    let worker_lane = lane.clone();
    let join = thread::spawn(move || {
        let Work::Share(deadline, ack) = rx.recv().unwrap() else {
            unreachable!()
        };
        queued.send(deadline).unwrap();
        // Simulate work queued behind a video submission until stop
        // disconnects the lane. Even a late success cannot install a route.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ));
        assert!(!worker_lane.promotion_active(deadline));
        let _ = ack.send(Ok(()));
        notify.send(true).unwrap();
        Ok(())
    });
    pipe.control.lock().workers[0] = Some(mock_worker(packets_done, join));
    let attaching = pipe.clone();
    let waiter = thread::spawn(move || attaching.attach(OutputId::Rtmp1, PacketQueue::new(8)));
    let deadline = ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(lane.promotion_active(deadline));
    assert!(matches!(
        pipe.attach(OutputId::Rtmp2, PacketQueue::new(8)),
        Err(MediaError::QueueFull)
    ));
    pipe.stop().unwrap();
    assert!(matches!(
        waiter.join().unwrap(),
        Err(MediaError::Disconnected)
    ));
    assert!(lane.outputs.read().iter().all(Option::is_none));
}

#[test]
fn expired_srt_promotion_cannot_start_a_handover() {
    let lane = Lane::default();
    let expired = Instant::now();
    *lane.promotion.lock() = Some(expired);
    assert!(!lane.promotion_active(expired));
    let other = expired + Duration::from_secs(3);
    assert!(!lane.promotion_active(other));
}

#[test]
fn sink_shutdown_overlaps_teardown_only_after_both_encoders_flush() {
    let pipe = EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap();
    let (release, gate) = bounded(2);
    let (complete, completed) = bounded(2);
    for slot in &mut pipe.control.lock().workers {
        let (notify, packets_done) = bounded(1);
        let complete = complete.clone();
        let gate = gate.clone();
        let join = thread::spawn(move || {
            complete.send(()).unwrap();
            notify.send(true).unwrap();
            // This models a blocked native destructor. A synchronous join
            // before starting sink shutdown would miss the deadline.
            gate.recv_timeout(Duration::from_secs(2))
                .map_err(|_| MediaError::Timeout)
        });
        *slot = Some(mock_worker(packets_done, join));
    }
    pipe.stop_with_drain(Instant::now() + STOP_LIMIT, || {
        assert_eq!(completed.len(), 2);
        release.send(()).unwrap();
        release.send(()).unwrap();
    })
    .unwrap();
    assert!(pipe.control.lock().workers.iter().all(Option::is_none));
}

#[test]
fn failed_flush_revokes_routes_before_sink_shutdown_and_propagates_the_error() {
    let pipe = EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap();
    let lane = &pipe.handle.lanes[0];
    lane.subscribe(OutputId::Rtmp1, 1, PacketQueue::new(8), None);
    let (notify, packets_done) = bounded(1);
    let join = thread::spawn(move || {
        notify.send(false).unwrap();
        Err(MediaError::Disconnected)
    });
    pipe.control.lock().workers[0] = Some(mock_worker(packets_done, join));
    let mut closed = false;
    let result = pipe.stop_with_drain(Instant::now() + STOP_LIMIT, || {
        assert!(lane.outputs.read().iter().all(Option::is_none));
        closed = true;
    });
    assert!(closed);
    assert!(matches!(result, Err(MediaError::Disconnected)));
}

#[test]
fn expired_drain_revokes_routes_and_quarantines_the_worker() {
    let pipe = EncodePipeline::new(&AppConfig::default().encode, FrameRate::Fps60, 192).unwrap();
    let lane = &pipe.handle.lanes[0];
    lane.subscribe(OutputId::Rtmp1, 1, PacketQueue::new(8), None);
    let (release, gate) = bounded(1);
    let worker = mock_worker(
        bounded(1).1,
        thread::spawn(move || gate.recv().map_err(|_| MediaError::Disconnected)),
    );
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
