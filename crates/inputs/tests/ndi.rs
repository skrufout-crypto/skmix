//! Test Patterns is a local, opt-in live source. CI never needs the NDI runtime.
#![cfg(feature = "ndi")]
#![forbid(unsafe_code)]

use inputs::{InputPools, NdiFinder, NdiInput, TestPatternInput};
use skmix_core::{
    AudioFormat, ChannelId, ColorMatrix, FramePool, InputReceiver, InputSender, InputStatus,
    PixelFormat, VideoInput,
};
use std::{
    thread,
    time::{Duration, Instant},
};

const ID: ChannelId = ChannelId::ALL[0];

fn pools() -> InputPools {
    InputPools {
        video: FramePool::new("network", 4, 1920 * 1080 * 4),
        audio: FramePool::new("ndi-audio", 24, 65536),
    }
}

#[test]
fn missing_runtime_is_local_to_this_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-such-ndi-library");
    assert!(matches!(
        NdiFinder::load_from(&path),
        Err(skmix_core::MediaError::Network(_))
    ));
    let pools = pools();
    let mut other = TestPatternInput::new(ChannelId::ALL[1], pools.clone(), 320, 180, 60, 1000);
    let (a, b) = InputSender::new(8);
    other.start(a).unwrap();
    let (tx, rx) = InputSender::new(4);
    let mut input =
        NdiInput::new(ID, pools.clone(), "offline".into(), false, 0).with_runtime_path(path);
    let err = input.start(tx).unwrap_err();
    assert!(err.is_recoverable() && err.to_string().contains("NDI"));
    assert!(matches!(rx.status(), InputStatus::Error(_)));
    input.stop().unwrap();
    assert!(b.audio.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(b.video.take().is_some());
    other.stop().unwrap();
    drop(b);
    assert_eq!(pools.video.stats().in_use + pools.audio.stats().in_use, 0);
}

fn discover() -> String {
    let mut finder = NdiFinder::new().unwrap();
    let expected = std::env::var("SKMIX_NDI_SOURCE").ok();
    let partial = std::env::var("SKMIX_NDI_MATCH")
        .unwrap_or_else(|_| "test pattern".to_owned())
        .to_ascii_lowercase();
    let start = Instant::now();
    loop {
        let sources = finder.sources(Duration::from_millis(250)).unwrap();
        let candidates = sources
            .iter()
            .filter(|n| {
                expected.as_ref().map_or_else(
                    || n.to_ascii_lowercase().contains(&partial),
                    |exact| *n == exact,
                )
            })
            .collect::<Vec<_>>();
        assert!(
            candidates.len() < 2,
            "select the exact Test Patterns name with SKMIX_NDI_SOURCE"
        );
        if let Some(name) = candidates.first() {
            println!(
                "NdiFinder found the selected source in {:?}",
                start.elapsed()
            );
            return (*name).clone();
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no Test Patterns among {} sources",
            sources.len()
        );
    }
}

struct Lane {
    input: NdiInput,
    rx: InputReceiver,
    pools: InputPools,
    last_video: Option<i64>,
    last_audio: Option<i64>,
    count: u64,
    audio: u64,
    peak: f32,
    gaps: u64,
    last_seq: Option<u64>,
    last_capture: Option<Instant>,
}

impl Lane {
    fn open(pair: u8) -> Self {
        let pools = pools();
        let (tx, rx) = InputSender::new(16);
        let name = discover();
        let still = name.to_ascii_lowercase().contains("test pattern");
        let mut input =
            NdiInput::new(ID, pools.clone(), name, false, pair).with_still_source(still);
        input.start(tx).unwrap();
        Self {
            input,
            rx,
            pools,
            last_video: None,
            last_audio: None,
            count: 0,
            audio: 0,
            peak: 0.,
            gaps: 0,
            last_seq: None,
            last_capture: None,
        }
    }

    fn poll(&mut self) {
        if let Some(v) = self.rx.video.take() {
            assert!(self.last_video.is_none_or(|t| t < v.pts.0));
            if let Some(seq) = self.last_seq {
                self.gaps += v.sequence - seq - 1;
            }
            self.last_seq = Some(v.sequence);
            self.last_capture = Some(v.capture_instant);
            if self.count == 0 {
                println!("first video: {:?}, stride={}", v.format, v.strides[0]);
                assert_eq!((v.format.width, v.format.height), (1920, 1080));
                assert_eq!(v.format.source_fps, Some(60.0));
                assert_eq!(v.format.color_matrix, ColorMatrix::Bt709);
                assert!(matches!(
                    v.format.pixel_format,
                    PixelFormat::Uyvy422 | PixelFormat::Bgra8
                ));
                assert_eq!(v.strides[0] % 256, 0);
                assert_eq!(v.buffer.as_slice().as_ptr() as usize % 256, 0);
                assert!(v.buffer.as_slice()[..3840].iter().any(|&b| b != 0));
            }
            self.last_video = Some(v.pts.0);
            self.count += 1;
        }
        for a in self.rx.audio.try_iter() {
            assert!(self.last_audio.is_none_or(|t| t < a.pts.0));
            assert_eq!(a.format, AudioFormat::STEREO_48K);
            self.last_audio = Some(a.pts.0);
            for s in a.buffer.as_slice()[..a.num_samples_per_channel * 8].chunks_exact(4) {
                let sample = f32::from_le_bytes(s.try_into().unwrap());
                assert!(sample.is_finite());
                self.peak = self.peak.max(sample.abs());
            }
            self.audio += 1;
        }
        if let InputStatus::Error(error) = self.rx.status() {
            panic!("NDI: {error}")
        }
        // Avoid sleeping across the expected 60 Hz publication. This
        // test-only polling cost is included in the process CPU measurement.
        if self.last_capture.is_some_and(|t| {
            (Duration::from_millis(4)..Duration::from_millis(32)).contains(&t.elapsed())
        }) {
            let now = Instant::now();
            while now.elapsed() < Duration::from_micros(80) {
                std::hint::spin_loop();
            }
        } else {
            thread::sleep(Duration::from_micros(250));
        }
    }

    fn receive(&mut self, frames: u64) {
        let start = Instant::now();
        let limit = self.count + frames;
        while self.count < limit || self.audio == 0 {
            self.poll();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "status={:?}, frames={}, audio={}",
                self.rx.status(),
                self.count,
                self.audio
            );
        }
    }

    fn stop(mut self) -> Duration {
        let start = Instant::now();
        self.input.stop().unwrap();
        let elapsed = start.elapsed();
        println!("NDI frames={} audio={} channels={} peak={} sdk_drops={}/{} slot={} queue={} gaps={} stop={elapsed:?}",self.count,self.audio,self.input.audio_channels(),self.peak,self.input.dropped_frames(),self.input.dropped_audio_frames(),self.rx.video.stats().overwritten_drops,self.rx.audio_drops(),self.gaps);
        assert!(self.peak > 0.0001);
        assert_eq!(self.rx.status(), InputStatus::Idle);
        drop(self.rx);
        println!(
            "video={:?} audio={:?}",
            self.pools.video.stats(),
            self.pools.audio.stats()
        );
        for pool in [&self.pools.video, &self.pools.audio] {
            assert_eq!(pool.stats().in_use, 0);
            assert_eq!(pool.stats().acquire_failures, 0);
        }
        assert!(elapsed <= Duration::from_millis(200));
        elapsed
    }
}

#[test]
#[ignore = "live NDI Test Patterns 1080p60 with 1 kHz tone"]
fn test_patterns_audio_pairs() {
    for pair in [0, 1] {
        let mut lane = Lane::open(pair);
        lane.receive(3);
        println!(
            "requested pair {pair}, source channels={}",
            lane.input.audio_channels()
        );
        lane.stop();
    }
}

#[cfg(windows)]
#[path = "common/ndi_windows.rs"]
mod counters;

#[test]
#[ignore = "restart the selected Test Patterns sender three times after READY"]
fn ndi_three_restarts() {
    fn epoch_ms() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    }
    let mut lane = Lane::open(0);
    lane.receive(3);
    for cycle in 1..=3 {
        println!("READY cycle={cycle} ms={}", epoch_ms());
        let start = Instant::now();
        let mut lost = false;
        let mut retry = false;
        let mut previous = (0, 0);
        loop {
            lane.poll();
            assert!(
                start.elapsed() < Duration::from_secs(240),
                "restart timeout"
            );
            match lane.rx.status() {
                InputStatus::SignalLost if !lost => {
                    println!("SignalLost cycle={cycle} ms={}", epoch_ms());
                    lost = true;
                    previous = (lane.count, lane.audio);
                }
                InputStatus::Reconnecting { .. } if !retry => {
                    assert!(lost, "missed SignalLost");
                    println!("Reconnecting cycle={cycle} ms={}", epoch_ms());
                    retry = true;
                }
                InputStatus::Active { .. } if lost && lane.count > previous.0 => {
                    println!("Active cycle={cycle} ms={}", epoch_ms());
                    while lane.audio <= previous.1 {
                        assert!(start.elapsed() < Duration::from_secs(240));
                        lane.poll();
                    }
                    println!("FreshAV cycle={cycle} ms={}", epoch_ms());
                    break;
                }
                _ => {}
            }
        }
    }
    lane.stop();
}

#[cfg(windows)]
#[test]
#[ignore = "Windows live source, one process per 15-minute measurement"]
fn ndi_15min() {
    use std::{io::Write, path::Path};
    let motion = std::env::var_os("SKMIX_NDI_MOTION").is_some();
    let label = if motion { "motion" } else { "patterns" };
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/Stage_03_Inputs_NDI_SRT");
    std::fs::create_dir_all(&dir).unwrap();
    let name = std::env::var("SKMIX_NDI_TRIAL").unwrap_or_else(|_| label.into());
    assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let mut csv = std::fs::File::create(dir.join(format!("ndi_{name}.csv"))).unwrap();
    writeln!(csv,"source,minute,wall_ms,reported_fps,observed_fps,frames,audio_blocks,channels,sdk_video_drops,sdk_audio_drops,slot_overwrites,audio_queue_drops,sequence_gaps,cpu_ticks_100ns,logical_cpus,cpu_percent,rss_bytes,growth_bytes,video_in_use,audio_in_use,stop_us").unwrap();
    let mut monitor = counters::Sampler::new();
    monitor.sample();
    let mut lane = Lane::open(0);
    lane.receive(2);
    let pools = lane.pools.clone();
    let (_, mut ticks, n) = monitor.sample();
    let start = Instant::now();
    let mut count = lane.count;
    let mut baseline = None;
    let mut last_time = Duration::ZERO;
    let mut growth = 0;
    let mut peak_cpu = 0_u64;
    let mut actual_millifps = 0;
    for minute in 1..=15 {
        while start.elapsed() < Duration::from_secs(minute * 60) {
            lane.poll();
            assert!(
                matches!(lane.rx.status(), InputStatus::Active { .. }),
                "unexpected loss"
            );
        }
        let (rss, current_ticks, _) = monitor.sample();
        let t = start.elapsed();
        let interval = t.saturating_sub(last_time);
        let ms = u64::try_from(interval.as_millis()).unwrap();
        let cpu_ticks = u64::try_from(current_ticks - ticks).unwrap();
        let milli_percent = cpu_ticks * 10 / (ms * u64::try_from(n).unwrap());
        peak_cpu = peak_cpu.max(milli_percent);
        growth = rss - *baseline.get_or_insert(rss);
        actual_millifps = (lane.count - count) * 1_000_000 / ms;
        let row=format!("{label},{minute},{},60,{}.{:03},{},{},{},{},{},{},{},{},{cpu_ticks},{n},{}.{:03},{rss},{growth},{},{},",
            t.as_millis(),actual_millifps/1000,actual_millifps%1000,lane.count,lane.audio,lane.input.audio_channels(),
            lane.input.dropped_frames(),lane.input.dropped_audio_frames(),lane.rx.video.stats().overwritten_drops,
            lane.rx.audio_drops(),lane.gaps,milli_percent/1000,milli_percent%1000,pools.video.stats().in_use,pools.audio.stats().in_use);
        println!("{row}");
        writeln!(csv, "{row}").unwrap();
        count = lane.count;
        ticks = current_ticks;
        last_time = t;
    }
    let drops = lane.input.dropped_frames()
        + lane.input.dropped_audio_frames()
        + lane.rx.video.stats().overwritten_drops
        + lane.rx.audio_drops();
    let gaps = lane.gaps;
    let stop = lane.stop();
    writeln!(
        csv,
        "{label},stop,{},60,,,,,,,,,,,,,,,{},{},{}",
        start.elapsed().as_millis(),
        pools.video.stats().in_use,
        pools.audio.stats().in_use,
        stop.as_micros()
    )
    .unwrap();
    assert!(growth <= 10 * 1024 * 1024);
    assert!(peak_cpu <= 5000);
    assert_eq!((drops, gaps), (0, 0));
    if motion {
        assert!((59_000..=61_000).contains(&actual_millifps));
    }
}
