//! Portable software sources. Run the two wall-clock endurance tests in release.
#![forbid(unsafe_code)]

use std::{
    fs,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use image::{Rgb, RgbImage, Rgba, RgbaImage};
use inputs::{InputPools, PngInput, TestPatternInput};
use skmix_core::{
    AudioFrame, ChannelId, FramePool, FrameRate, InputReceiver, InputSender, InputStatus,
    PixelFormat, Pts90k, VideoFrame, VideoInput,
};
use tempfile::tempdir;

const HD_BYTES: usize = 1920 * 1080 * 4;

fn pools(size: usize) -> InputPools {
    InputPools {
        video: FramePool::new("source-video", 4, size),
        audio: FramePool::new("source-audio", 8, 1920 * 8),
    }
}

fn start(input: &mut impl VideoInput) -> InputReceiver {
    let (tx, rx) = InputSender::new(4);
    input.start(tx).unwrap();
    rx
}

fn stop(input: &mut impl VideoInput, rx: &InputReceiver, pools: &InputPools) -> Duration {
    let before = Instant::now();
    input.stop().unwrap();
    let elapsed = before.elapsed();
    assert!(
        elapsed <= Duration::from_millis(200),
        "stop took {elapsed:?}"
    );
    assert_eq!(rx.status(), InputStatus::Idle);
    drop(rx.video.take());
    while rx.audio.try_recv().is_ok() {}
    assert_eq!(pools.video.stats().in_use, 0);
    assert_eq!(pools.audio.stats().in_use, 0);
    elapsed
}

// Each audio notification follows publication of the corresponding video frame.
// The consumer parks on the bounded channel instead of polling the video slot.
fn pair(rx: &InputReceiver) -> (VideoFrame, AudioFrame) {
    let audio = rx
        .audio
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|error| panic!("audio receive: {error}, status={:?}", rx.status()));
    let video = rx.video.take().expect("video before audio");
    assert_eq!(video.sequence, audio.sequence);
    assert_eq!(video.pts, audio.pts);
    assert_eq!(video.capture_instant, audio.capture_instant);
    assert_eq!(video.format.pixel_format, PixelFormat::Rgba8);
    assert_eq!(video.buffer.as_slice().as_ptr() as usize % 256, 0);
    assert_eq!(video.strides[0] % 256, 0);
    (video, audio)
}

fn no_drops(rx: &InputReceiver, pools: &InputPools) {
    let stats = rx.video.stats();
    assert_eq!(stats.overwritten_drops, 0);
    assert_eq!(stats.pushed, stats.consumed);
    assert_eq!(rx.audio_drops(), 0);
    assert_eq!(pools.video.stats().acquire_failures, 0);
    assert_eq!(pools.audio.stats().acquire_failures, 0);
}

#[test]
fn pattern_stop_interrupts_a_one_second_frame_wait() {
    let pools = InputPools {
        video: FramePool::new("tiny-video", 3, 256),
        audio: FramePool::new("second", 3, 48_000 * 8),
    };
    let mut input = TestPatternInput::new(ChannelId::ALL[0], pools.clone(), 1, 1, 1, 1000);
    let rx = start(&mut input);
    assert_eq!(pair(&rx).1.num_samples_per_channel, 48_000);
    thread::sleep(Duration::from_millis(20));
    stop(&mut input, &rx, &pools);
}

#[test]
fn pattern_720p30_preserves_geometry_and_moves_marker() {
    let pools = pools(1280 * 720 * 4);
    let id = ChannelId::ALL[2];
    let mut input = TestPatternInput::new(id, pools.clone(), 1280, 720, 30, 1000);
    assert_eq!(input.channel(), id);
    let rx = start(&mut input);
    for sequence in 0..3 {
        let (video, audio) = pair(&rx);
        assert_eq!(video.format.source_fps, Some(30.0));
        assert_eq!((video.format.width, video.format.height), (1280, 720));
        assert_eq!(video.pts, Pts90k(sequence * 3000));
        assert_eq!(audio.num_samples_per_channel, 1600);
        let pixels = video.buffer.as_slice();
        let pos = usize::try_from(sequence).unwrap() * 1280 / 30 * 4;
        assert_eq!(pixels[pos..pos + 4], [255; 4]);
        assert_eq!(pixels[800..804], [191, 191, 0, 255]);
        let tone = audio.buffer.as_slice();
        assert!(tone[..128].iter().any(|&v| v != 0));
        for sample in tone[..1600 * 8].chunks_exact(8) {
            assert_eq!(sample[..4], sample[4..]);
        }
    }
    stop(&mut input, &rx, &pools);
    no_drops(&rx, &pools);
}

#[test]
fn png_keeps_odd_dimensions_padding_alpha_and_silent_audio() {
    let dir = tempdir().unwrap();
    for alpha in [true, false] {
        let path = dir.path().join("still.png");
        if alpha {
            RgbaImage::from_fn(71, 13, |_, y| Rgba([u8::try_from(y).unwrap(), 10, 20, 30]))
                .save(&path)
                .unwrap();
        } else {
            RgbImage::from_fn(71, 13, |_, y| Rgb([u8::try_from(y).unwrap(), 10, 20]))
                .save(&path)
                .unwrap();
        }
        let pools = pools(512 * 13);
        let mut input = PngInput::new(
            ChannelId::ALL[1],
            pools.clone(),
            path.clone(),
            FrameRate::Fps25,
        );
        let rx = start(&mut input);
        let (first, audio) = pair(&rx);
        fs::remove_file(path).unwrap();
        assert_eq!((first.format.width, first.format.height), (71, 13));
        assert_eq!(first.strides[0], 512);
        let data = first.buffer.as_slice();
        assert_eq!(
            data[12 * 512..12 * 512 + 4],
            [12, 10, 20, if alpha { 30 } else { 255 }]
        );
        assert!(data[284..512].iter().all(|&b| b == 0));
        assert_eq!(audio.num_samples_per_channel, 1920);
        assert!(audio.buffer.as_slice()[..1920 * 8].iter().all(|&b| b == 0));
        let (next, next_audio) = pair(&rx);
        assert_eq!(next.pts, Pts90k(3600));
        assert!(Arc::ptr_eq(&first.buffer, &next.buffer));
        assert!(Arc::ptr_eq(&audio.buffer, &next_audio.buffer));
        drop((first, next, audio, next_audio));
        stop(&mut input, &rx, &pools);
        assert_eq!(pools.video.stats().total_acquires, 1);
        assert_eq!(pools.audio.stats().total_acquires, 1);
    }
}

#[test]
fn missing_and_corrupt_png_report_error_and_release_leases() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("unavailable.png");
    let pools = pools(256);
    for label in ["cannot open PNG", "PNG decode failed"] {
        let mut input = PngInput::new(
            ChannelId::ALL[0],
            pools.clone(),
            path.clone(),
            FrameRate::Fps60,
        );
        let rx = start(&mut input);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let InputStatus::Error(message) = rx.status() {
                assert!(message.contains(label), "{message}");
                break;
            }
            assert!(Instant::now() < deadline, "status={:?}", rx.status());
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(rx.video.stats().pushed, 0);
        stop(&mut input, &rx, &pools);
        fs::write(&path, "broken image").unwrap();
    }
}

fn pattern_lane(id: ChannelId, pools: &InputPools) {
    let mut input = TestPatternInput::new(id, pools.clone(), 1920, 1080, 60, 1000);
    let rx = start(&mut input);
    let mut first = None;
    for sequence in 0..=18_000 {
        let (video, audio) = pair(&rx);
        assert_eq!(video.sequence, sequence);
        assert_eq!(video.pts, Pts90k(i64::try_from(sequence).unwrap() * 1500));
        assert_eq!(video.valid_bytes, HD_BYTES);
        assert_eq!(audio.num_samples_per_channel, 800);
        first.get_or_insert(video.capture_instant);
    }
    let elapsed = first.unwrap().elapsed();
    let stopped = stop(&mut input, &rx, pools);
    let stats = rx.video.stats();
    println!(
        "TEST_PATTERN ch={} elapsed={elapsed:?} intervals=18000 fps=60 sequence_gaps=0 pts_errors=0 \
         video_drops={} audio_drops={} stop={stopped:?} video={:?} audio={:?}",
        id.get() + 1, stats.overwritten_drops, rx.audio_drops(), pools.video.stats(), pools.audio.stats()
    );
    no_drops(&rx, pools);
    assert!((Duration::from_secs(299)..=Duration::from_secs(303)).contains(&elapsed));
}

#[test]
#[ignore = "five-minute four-source endurance run"]
fn test_pattern_4x1080p60_5min() {
    let lanes = ChannelId::ALL.map(|id| (id, pools(HD_BYTES)));
    println!("TEST_PATTERN_BEGIN pid={}", std::process::id());
    thread::scope(|scope| {
        for (id, pools) in lanes {
            scope.spawn(move || pattern_lane(id, &pools));
        }
    });
}

#[test]
#[ignore = "one-minute zero-copy and process CPU measurement"]
fn png_1080p60_1min() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("card.png");
    RgbaImage::from_pixel(1920, 1080, Rgba([210, 80, 63, 255]))
        .save(&path)
        .unwrap();
    let pools = pools(HD_BYTES);
    let mut input = PngInput::new(ChannelId::ALL[0], pools.clone(), path, FrameRate::Fps60);
    let rx = start(&mut input);
    let (first, silence) = pair(&rx);
    let epoch = first.capture_instant;
    println!("PNG_MEASURE_BEGIN pid={}", std::process::id());
    for sequence in 1..=3600 {
        let (video, audio) = pair(&rx);
        assert_eq!(video.sequence, sequence);
        assert_eq!(video.pts, Pts90k(i64::try_from(sequence).unwrap() * 1500));
        assert_eq!(video.valid_bytes, HD_BYTES);
        assert_eq!(audio.num_samples_per_channel, 800);
        assert!(Arc::ptr_eq(&first.buffer, &video.buffer));
        assert!(Arc::ptr_eq(&silence.buffer, &audio.buffer));
    }
    let elapsed = epoch.elapsed();
    drop((first, silence));
    let stopped = stop(&mut input, &rx, &pools);
    println!(
        "PNG_MEASURE_END pid={} elapsed={elapsed:?} intervals=3600 fps=60 stop={stopped:?} \
         same_pixel_arc=true video={:?} audio={:?}",
        std::process::id(),
        pools.video.stats(),
        pools.audio.stats()
    );
    assert_eq!(pools.video.stats().total_acquires, 1);
    assert_eq!(pools.audio.stats().total_acquires, 1);
    no_drops(&rx, &pools);
    assert!((Duration::from_secs(59)..=Duration::from_secs(61)).contains(&elapsed));
}
