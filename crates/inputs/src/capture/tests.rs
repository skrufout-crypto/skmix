use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

fn config() -> CaptureConfig {
    CaptureConfig {
        device_name_or_id: "mock".into(),
        audio_device_name: None,
        preferred_format: CapturePixelPref::AutoUncompressedFirst,
        width: 4,
        height: 2,
        fps: 60,
        audio_channel_pair: 0,
    }
}

fn pools() -> InputPools {
    InputPools {
        video: FramePool::new("mock camera", 3, 768),
        audio: FramePool::new("mock audio", 4, 16),
    }
}

#[test]
fn transport_preference_is_strict_and_rate_aware() {
    use CaptureFormat::{Mjpeg, Nv12, Yuy2};
    assert_eq!(
        CaptureFormat::order(CapturePixelPref::AutoUncompressedFirst),
        &[Nv12, Yuy2, Mjpeg]
    );
    assert_eq!(CaptureFormat::order(CapturePixelPref::Nv12), &[Nv12]);
    assert_eq!(CaptureFormat::order(CapturePixelPref::Yuy2), &[Yuy2]);
    assert_eq!(CaptureFormat::order(CapturePixelPref::Mjpeg), &[Mjpeg]);
    assert!(matches_rate(60, 60_000.0 / 1001.0));
    assert!(!matches_rate(60, 30.0));
    assert!(!matches_rate(50, f64::INFINITY));
}

#[test]
fn nv12_keeps_native_chroma_and_ignores_row_padding() {
    let pools = pools();
    let mode = Mode::new(&config(), CaptureFormat::Nv12, 60.0, 6);
    let bytes = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0, 9, 10, 11, 12];
    let Sample::Raw(frame) = mode.copy(&bytes, &pools.video).unwrap() else {
        panic!()
    };
    assert_eq!(frame.strides, [256, 256, 0]);
    assert_eq!(frame.plane_offsets, [0, 512, 0]);
    assert_eq!(&frame.buffer.as_slice()[..4], &[1, 2, 3, 4]);
    assert_eq!(&frame.buffer.as_slice()[256..260], &[5, 6, 7, 8]);
    assert_eq!(&frame.buffer.as_slice()[512..516], &[9, 10, 11, 12]);
    assert!(matches!(
        mode.copy(&bytes[..15], &pools.video),
        Err(MediaError::SignalLost)
    ));
    drop(frame);
    assert_eq!(pools.video.stats().in_use, 0);
}

#[test]
fn yuy2_packed_input_reports_truncation_and_pool_pressure() {
    let pool = FramePool::new("packed", 1, 512);
    let mode = Mode::new(&config(), CaptureFormat::Yuy2, 60.0, 10);
    let data: Vec<u8> = (0..16).collect();
    let Sample::Raw(frame) = mode.copy(&data, &pool).unwrap() else {
        panic!()
    };
    assert_eq!(frame.format.pixel_format, PixelFormat::Yuyv422);
    assert_eq!(&frame.buffer.as_slice()[256..264], &data[8..]);
    assert!(matches!(
        mode.copy(&data, &pool),
        Err(MediaError::PoolExhausted)
    ));
    drop(frame);
    assert!(matches!(
        mode.copy(&data[..15], &pool),
        Err(MediaError::SignalLost)
    ));
    let small = FramePool::new("small", 1, 256);
    assert!(matches!(
        mode.copy(&data, &small),
        Err(MediaError::BufferTooSmall { .. })
    ));
    assert_eq!(small.stats().in_use, 0);
}

#[test]
fn audio_pair_selection_interleaves_and_preserves_sample_clock() {
    let (sender, rx) = InputSender::new(4);
    let pools = pools();
    let mut output = Output::new(sender, pools.clone(), 1);
    let input = [
        0.0, 0.0, 0.25, -0.25, 0.0, 0.0, 0.5, -0.5, 0.0, 0.0, 0.75, -0.75,
    ];
    output.audio(&input, 4).unwrap();
    let frames: Vec<_> = rx.audio.try_iter().collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].pts, Pts90k(0));
    assert_eq!(frames[1].pts, Pts90k(3));
    let bytes: Vec<_> = frames
        .iter()
        .flat_map(|f| {
            f.buffer.as_slice()[..f.num_samples_per_channel * 8]
                .iter()
                .copied()
        })
        .collect();
    let expected: Vec<_> = [0.25_f32, -0.25, 0.5, -0.5, 0.75, -0.75]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    assert_eq!(bytes, expected);
    drop(frames);
    assert_eq!(pools.audio.stats().in_use, 0);
    assert!(matches!(
        output.audio(&[0.0; 2], 2),
        Err(MediaError::InvalidConfig(_))
    ));
}

#[test]
fn pcm_discontinuity_respects_elapsed_time_and_previous_end() {
    let (sender, rx) = InputSender::new(4);
    let mut output = Output::new(sender, pools(), 0);
    let origin = output.origin;
    output.audio(&[0.0; 4], 2).unwrap();
    output.reset_audio_clock(origin);
    output.audio(&[0.0; 4], 2).unwrap();
    output.reset_audio_clock(origin + Duration::from_secs(2));
    output.audio(&[0.0; 4], 2).unwrap();
    let packets: Vec<_> = rx.audio.try_iter().map(|f| (f.sequence, f.pts.0)).collect();
    assert_eq!(packets, [(0, 0), (1, 3), (2, 180_000)]);
}

struct FakeCamera {
    closed: Arc<AtomicUsize>,
    sent: bool,
    initial: bool,
}

impl Session for FakeCamera {
    fn mode(&self) -> Mode {
        let format = if self.initial {
            CaptureFormat::Nv12
        } else {
            CaptureFormat::Yuy2
        };
        Mode::new(&config(), format, 60.0, 0)
    }

    fn read(&mut self, output: &mut Output) -> Result<Option<Sample>, MediaError> {
        thread::sleep(POLL);
        output.audio(&[0.25, -0.25], 2)?;
        if self.sent {
            return Ok(None);
        }
        self.sent = true;
        self.mode().copy(&[42; 16], &output.pools.video).map(Some)
    }
}

impl Drop for FakeCamera {
    fn drop(&mut self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn video_watchdog_releases_and_reopens_while_audio_continues() {
    let pools = pools();
    let (sender, rx) = InputSender::new(8);
    let closed = Arc::new(AtomicUsize::new(0));
    let watcher = Arc::clone(&closed);
    let selected = Selection::default();
    let mut worker = Worker::new(ChannelId::ALL[0]);
    let leases = pools.clone();
    worker
        .start(sender, move |tx, stop| {
            let mut initial = true;
            run(
                Output::new(tx, leases, 0),
                &stop,
                &selected,
                ReconnectBackoff::default(),
                || {
                    Ok(FakeCamera {
                        closed: Arc::clone(&watcher),
                        sent: false,
                        initial: std::mem::take(&mut initial),
                    })
                },
            )
        })
        .unwrap();
    let start = Instant::now();
    let mut loss = false;
    let mut retry = false;
    let mut first = None;
    loop {
        drop(rx.audio.try_recv());
        match rx.status() {
            InputStatus::Active { .. } => {
                if let Some(frame) = rx.video.take() {
                    if let Some(pts) = first {
                        assert!(frame.pts > pts);
                        assert_eq!(frame.sequence, 1);
                        assert_eq!(frame.format.pixel_format, PixelFormat::Yuyv422);
                        break;
                    }
                    assert_eq!(frame.format.pixel_format, PixelFormat::Nv12);
                    first = Some(frame.pts);
                }
            }
            InputStatus::SignalLost => {
                assert!(start.elapsed() >= SIGNAL_LOSS_TIMEOUT);
                assert_eq!(closed.load(Ordering::SeqCst), 1);
                loss = true;
            }
            InputStatus::Reconnecting { .. } => retry = true,
            _ => {}
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "watchdog failed: {:?}",
            rx.status()
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert!(loss && retry);
    let started = Instant::now();
    worker.stop().unwrap();
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    drop(rx);
    assert_eq!(pools.video.stats().in_use + pools.audio.stats().in_use, 0);
}
