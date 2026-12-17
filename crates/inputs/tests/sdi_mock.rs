//! Exercises the native callback boundary without opening installed hardware.
#![cfg(any(
    all(feature = "decklink", skmix_decklink_mock),
    all(feature = "aja-ntv2", skmix_aja_mock)
))]
#![forbid(unsafe_code)]

use std::{
    thread,
    time::{Duration, Instant},
};

use inputs::{sdi::SdiStats, InputPools};
use skmix_config::{InputSourceConfig, SdiPixelFormat};
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ColorMatrix, ColorRange, FramePool, InputReceiver,
    InputSender, InputStatus, MediaError, PixelFormat, Pts90k, VideoFrame, VideoInput,
    SIGNAL_LOSS_TIMEOUT,
};

const FIRST: ChannelId = ChannelId::ALL[0];
const SECOND: ChannelId = ChannelId::ALL[1];
const LIMIT: Duration = Duration::from_secs(5);

fn pools() -> InputPools {
    InputPools {
        video: FramePool::new("mock SDI video", 3, 5120 * 1080),
        audio: FramePool::new("mock SDI PCM", 16, 1920 * 8),
    }
}

fn start(input: &mut impl VideoInput) -> InputReceiver {
    let (tx, rx) = InputSender::new(16);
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
    assert_eq!(rx.audio_drops(), 0);
    for stats in [pools.video.stats(), pools.audio.stats()] {
        assert_eq!(stats.in_use, 0);
        assert_eq!(stats.acquire_failures, 0);
    }
    elapsed
}

fn rejected_selector(input: &mut impl VideoInput, pools: &InputPools) {
    let rx = start(input);
    let deadline = Instant::now() + LIMIT;
    loop {
        match rx.status() {
            InputStatus::Error(message) => {
                assert!(message.contains("SDI error"), "{message}");
                break;
            }
            InputStatus::Connecting if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            other => panic!("invalid device selector returned {other:?}"),
        }
    }
    assert_eq!(rx.video.stats().pushed, 0);
    assert!(rx.audio.try_recv().is_err());
    stop(input, &rx, pools);
}

// Device time resets at frames 5, 10 and 15. Both published tracks must
// retain the same exact 90 kHz timeline through all three resets.
fn expected_pts(sequence: u64) -> Pts90k {
    let n = i64::try_from(sequence).unwrap();
    Pts90k(n.min(5) * 3600 + (n - 5).max(0) * 1800)
}

fn check_video(frame: &VideoFrame, pixel: PixelFormat) {
    let expected_fps = if frame.sequence < 5 { 25.0 } else { 50.0 };
    assert_eq!(frame.pts, expected_pts(frame.sequence));
    assert_eq!(frame.format.source_fps, Some(expected_fps));
    assert_eq!(frame.format.pixel_format, pixel);
    assert_eq!((frame.format.width, frame.format.height), (1920, 1080));
    assert_eq!(frame.format.color_matrix, ColorMatrix::Bt709);
    assert_eq!(frame.format.color_range, ColorRange::Limited);
    let stride = if pixel == PixelFormat::V210 {
        5120
    } else {
        3840
    };
    assert_eq!(frame.strides, [stride, 0, 0]);
    assert_eq!(frame.plane_offsets, [0; 3]);
    assert_eq!(frame.valid_bytes, 1080 * stride);
    let bytes = &frame.buffer.as_slice()[..frame.valid_bytes];
    assert_eq!(bytes.as_ptr() as usize % 256, 0);
    // Compare every row, including its last active byte. The 64 bytes of
    // 0xff padding on the native side must never shift the following row.
    for (row, line) in bytes.chunks_exact(stride).enumerate() {
        let value = u8::try_from((row + 1) % 251).unwrap();
        assert!(line == &[value; 5120][..stride], "bad active row {row}");
    }
}

fn check_audio(frame: &AudioFrame, pair: u8) {
    assert_eq!(frame.pts, expected_pts(frame.sequence));
    assert_eq!(frame.format, AudioFormat::STEREO_48K);
    let samples = if frame.sequence < 5 { 1920 } else { 960 };
    assert_eq!(frame.num_samples_per_channel, samples);
    let value = f32::from(pair + 1) / 16.0;
    let pcm = &frame.buffer.as_slice()[..samples * 8];
    assert_eq!(pcm.as_ptr() as usize % 256, 0);
    for stereo in pcm.chunks_exact(8) {
        assert_eq!(stereo[..4], value.to_le_bytes());
        assert_eq!(stereo[4..], (-value).to_le_bytes());
    }
}

#[derive(Default)]
struct Observation {
    transitions: Vec<(u32, Instant)>,
    last_video: Option<(u64, Instant)>,
    audio_blocks: u64,
    epochs: [bool; 4],
    loss_delays: Vec<Duration>,
}

impl Observation {
    fn read(&mut self, rx: &InputReceiver, pixel: PixelFormat, pair: u8) {
        // Frame delivery precedes status delivery. Observe the two streams
        // independently so the next control poll can publish any new mode.
        let mode = match rx.status() {
            InputStatus::Active { format } => {
                assert_eq!(format.pixel_format, pixel);
                match format.source_fps {
                    Some(25.0) => 25,
                    Some(50.0) => 50,
                    other => panic!("unexpected source rate {other:?}"),
                }
            }
            InputStatus::SignalLost => 0,
            InputStatus::Connecting if self.transitions.is_empty() => return,
            other => panic!("unexpected SDI status {other:?}"),
        };
        if self.transitions.last().map(|t| t.0) != Some(mode) {
            let now = Instant::now();
            if mode == 0 {
                self.loss_delays
                    .push(now.duration_since(self.last_video.unwrap().1));
            }
            self.transitions.push((mode, now));
        }
        // The SDI mock submits one audio block after each video publication.
        // Wait for that signal before taking the slot. Polling an empty slot
        // every millisecond can itself cause a nonblocking callback to fail.
        // Status polling above must continue during both signal losses.
        let previous_blocks = self.audio_blocks;
        for audio in rx.audio.try_iter() {
            assert_eq!(audio.sequence, self.audio_blocks);
            check_audio(&audio, pair);
            self.audio_blocks += 1;
        }
        if self.audio_blocks == previous_blocks {
            return;
        }
        if let Some(video) = rx.video.take() {
            check_video(&video, pixel);
            if let Some((previous, _)) = self.last_video {
                assert!(video.sequence > previous);
            }
            self.epochs[usize::try_from((video.sequence / 5).min(3)).unwrap()] = true;
            self.last_video = Some((video.sequence, video.capture_instant));
        }
    }
}

fn script<T: VideoInput>(
    input: &mut T,
    pools: &InputPools,
    pixel: PixelFormat,
    pair: u8,
    stats: fn(&T) -> SdiStats,
) {
    let mut observation = Observation::default();
    let began = Instant::now();
    let rx = start(input);
    while observation.audio_blocks < 18 || observation.last_video.is_none_or(|(n, _)| n < 17) {
        assert!(
            began.elapsed() < LIMIT,
            "timeout at {:?}",
            observation.transitions
        );
        observation.read(&rx, pixel, pair);
        thread::sleep(Duration::from_millis(1));
    }
    let elapsed = stop(input, &rx, pools);
    let stats = stats(input);
    let history = &observation.transitions;
    let modes: Vec<_> = history.iter().map(|t| t.0).collect();
    assert_eq!(modes, [25, 50, 0, 50, 0, 50]);
    assert_eq!(observation.epochs, [true; 4]);
    assert!(observation.loss_delays[0] < SIGNAL_LOSS_TIMEOUT);
    assert!(observation.loss_delays[1] >= SIGNAL_LOSS_TIMEOUT);
    let recoveries = [history[3].1 - history[2].1, history[5].1 - history[4].1];
    assert!(recoveries.iter().all(|&d| d <= Duration::from_millis(1500)));
    assert_eq!(
        stats.no_signal, 1,
        "second loss must come from the watchdog"
    );
    assert!(stats.callbacks >= 18 && stats.max_callback_ns > 0);
    assert_eq!(stats.callbacks, rx.video.stats().pushed);
    assert_eq!(
        (stats.rejected, stats.audio_errors, stats.video_gaps),
        (0, 0, 0)
    );
    println!(
        "{} mock {pixel:?} pair={pair} total_ms={} loss={:?} recover={recoveries:?} stop_us={} latest_overwrites={} in_use=0/0 {stats:?}",
        std::any::type_name::<T>(), began.elapsed().as_millis(), observation.loss_delays,
        elapsed.as_micros(), rx.video.stats().overwritten_drops,
    );
}

fn live_pair(rx: &InputReceiver, pixel: PixelFormat, pair: u8) -> u64 {
    let audio = rx.audio.recv_timeout(LIMIT).unwrap();
    check_audio(&audio, pair);
    let video = rx.video.take().expect("video before audio");
    check_video(&video, pixel);
    video.sequence
}

fn independent<T: VideoInput>(left: &mut T, right: &mut T, a: &InputPools, b: &InputPools) {
    assert_eq!((left.channel(), right.channel()), (FIRST, SECOND));
    let mut longest = Duration::ZERO;
    for _ in 0..5 {
        let rx = start(left);
        let peer = start(right);
        live_pair(&rx, PixelFormat::Uyvy422, 1);
        let first = live_pair(&peer, PixelFormat::V210, 7);
        longest = longest.max(stop(left, &rx, a));
        // A stopped sibling must not tear down the remaining input. Await
        // video posted after stop, ignoring any queued earlier audio blocks.
        let deadline = Instant::now() + LIMIT;
        let stopped = Instant::now();
        loop {
            assert!(Instant::now() < deadline, "sibling lost capture");
            if let Some(v) = peer.video.take() {
                if v.capture_instant > stopped {
                    assert!(v.sequence > first);
                    check_video(&v, PixelFormat::V210);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        longest = longest.max(stop(right, &peer, b));
    }
    println!(
        "{} mock dual cycles=5 max_stop_us={} in_use=0/0",
        std::any::type_name::<T>(),
        longest.as_micros()
    );
}

#[cfg(all(feature = "decklink", skmix_decklink_mock))]
mod decklink {
    use super::*;
    use inputs::DeckLinkInput as Input;
    use skmix_config::DeckLinkDuplex;

    fn source(index: u32, id: Option<i64>, pixel_format: SdiPixelFormat) -> InputSourceConfig {
        InputSourceConfig::DeckLink {
            device_index: index,
            device_persistent_id: id,
            duplex_mode: if id.is_some() {
                DeckLinkDuplex::Full
            } else {
                DeckLinkDuplex::Half
            },
            pixel_format,
        }
    }

    #[test]
    fn undersized_v210_pool_reports_the_required_size() {
        let mut p = pools();
        p.video = FramePool::new("incorrect 8-bit preset", 2, 3840 * 1080);
        let cfg = source(3, None, SdiPixelFormat::V210);
        let mut input = Input::new_mock(FIRST, p.clone(), &cfg, 0).unwrap();
        let rx = start(&mut input);
        let until = Instant::now() + LIMIT;
        loop {
            if let InputStatus::Error(message) = rx.status() {
                assert!(message.contains("5529600"), "{message}");
                break;
            }
            assert!(Instant::now() < until, "unexpected {:?}", rx.status());
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(rx.video.stats().pushed, 0);
        stop(&mut input, &rx, &p);
    }

    #[test]
    fn subdevices_and_persistent_id_precedence() {
        let list = Input::enumerate().unwrap();
        assert_eq!(list.len(), 12);
        for (i, entry) in list.iter().enumerate() {
            assert!(entry.mock && !entry.name.is_empty());
            assert_eq!(entry.index as usize, i);
            assert_eq!(entry.channels, 1);
            assert_eq!(
                entry.model,
                if i < 4 {
                    "DeckLink Duo 2"
                } else {
                    "DeckLink Quad 2"
                }
            );
            assert_eq!(entry.persistent_id, 1000 + i64::try_from(i).unwrap());
        }
        let p = pools();
        let valid = source(0, None, SdiPixelFormat::Uyvy8);
        assert!(matches!(
            Input::new(FIRST, p.clone(), &valid, 0),
            Err(MediaError::DeviceUnavailable)
        ));
        assert!(Input::new_mock(FIRST, p.clone(), &valid, 8).is_err());
        for cfg in [
            source(0, Some(999), SdiPixelFormat::V210),
            source(12, None, SdiPixelFormat::Uyvy8),
        ] {
            rejected_selector(&mut Input::new_mock(FIRST, p.clone(), &cfg, 0).unwrap(), &p);
        }
    }

    #[test]
    fn format_change_two_losses_and_audio() {
        let p = pools();
        for (native, pixel, pair) in [
            (SdiPixelFormat::Uyvy8, PixelFormat::Uyvy422, 0),
            (SdiPixelFormat::V210, PixelFormat::V210, 7),
        ] {
            let cfg = source(99, Some(1011), native);
            let mut input = Input::new_mock(FIRST, p.clone(), &cfg, pair).unwrap();
            script(&mut input, &p, pixel, pair, Input::stats);
        }
    }

    #[test]
    fn two_ports_five_start_stop_cycles() {
        let (a, b) = (pools(), pools());
        let mut left =
            Input::new_mock(FIRST, a.clone(), &source(0, None, SdiPixelFormat::Uyvy8), 1).unwrap();
        let mut right =
            Input::new_mock(SECOND, b.clone(), &source(1, None, SdiPixelFormat::V210), 7).unwrap();
        independent(&mut left, &mut right, &a, &b);
    }
}

#[cfg(all(feature = "aja-ntv2", skmix_aja_mock))]
mod aja {
    use super::*;
    use inputs::AjaCorvidInput as Input;

    fn source(
        index: u32,
        serial: Option<&str>,
        sdi_channel: u8,
        pixel_format: SdiPixelFormat,
    ) -> InputSourceConfig {
        InputSourceConfig::AjaCorvid {
            device_index: index,
            device_serial: serial.map(str::to_owned),
            sdi_channel,
            multi_format: true,
            pixel_format,
        }
    }

    #[test]
    fn models_serial_precedence_and_channel_bounds() {
        let list = Input::enumerate().unwrap();
        let expected = [
            ("Corvid 44", 4),
            ("Corvid 44 12G", 4),
            ("Corvid 88", 8),
            ("Corvid 24", 4),
        ];
        assert_eq!(list.len(), expected.len());
        for (i, (entry, (model, count))) in list.iter().zip(expected).enumerate() {
            assert!(entry.mock && !entry.name.is_empty());
            assert_eq!(entry.index as usize, i);
            assert_eq!(entry.serial, format!("MOCK-{i}"));
            assert_eq!(entry.model, model);
            assert_eq!(entry.channels, count);
        }
        let p = pools();
        let valid = source(0, None, 1, SdiPixelFormat::Uyvy8);
        assert!(matches!(
            Input::new(FIRST, p.clone(), &valid, 0),
            Err(MediaError::DeviceUnavailable)
        ));
        assert!(Input::new_mock(FIRST, p.clone(), &valid, 8).is_err());
        for channel in [0, 9] {
            let cfg = source(2, None, channel, SdiPixelFormat::V210);
            assert!(Input::new_mock(FIRST, p.clone(), &cfg, 0).is_err());
        }
        for cfg in [
            source(0, Some("MOCK-4"), 1, SdiPixelFormat::V210),
            source(2, Some("MOCK-0"), 5, SdiPixelFormat::Uyvy8),
        ] {
            rejected_selector(&mut Input::new_mock(FIRST, p.clone(), &cfg, 0).unwrap(), &p);
        }
    }

    #[test]
    fn format_change_two_losses_and_audio() {
        let p = pools();
        for (native, pixel, pair) in [
            (SdiPixelFormat::Uyvy8, PixelFormat::Uyvy422, 0),
            (SdiPixelFormat::V210, PixelFormat::V210, 7),
        ] {
            let cfg = source(99, Some("MOCK-2"), 8, native);
            let mut input = Input::new_mock(FIRST, p.clone(), &cfg, pair).unwrap();
            script(&mut input, &p, pixel, pair, Input::stats);
        }
    }

    #[test]
    fn two_channels_on_same_card_five_start_stop_cycles() {
        let (a, b) = (pools(), pools());
        let mut left = Input::new_mock(
            FIRST,
            a.clone(),
            &source(2, None, 1, SdiPixelFormat::Uyvy8),
            1,
        )
        .unwrap();
        let mut right = Input::new_mock(
            SECOND,
            b.clone(),
            &source(2, None, 8, SdiPixelFormat::V210),
            7,
        )
        .unwrap();
        independent(&mut left, &mut right, &a, &b);
    }
}
