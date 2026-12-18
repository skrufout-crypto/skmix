use std::{
    fs::File,
    io::Write,
    thread,
    time::{Duration, Instant},
};

use inputs::Mp4LoopInput;
use skmix_core::{AudioFormat, InputReceiver, InputStatus, VideoFrame};

use super::{
    artifacts, begin, fixture, monitor::Monitor, pools, stop, verify_video, ID, POLL, STOP_LIMIT,
};

const FRAMES_PER_LOOP: u64 = 300;
const LOOPS: u64 = 120;
const LAST_SEAM: u64 = FRAMES_PER_LOOP * LOOPS;
const VIDEO_STEP: i64 = 1500;

#[derive(Default)]
struct Timeline {
    video: Option<(u64, i64)>,
    audio: Option<(u64, i64)>,
    video_count: u64,
    audio_count: u64,
    seams: u64,
    audio_seams: u64,
    last_step: i64,
    bad_steps: u64,
    backwards: u64,
    samples: i64,
    max_sample_offset: i64,
    max_av: i64,
}

impl Timeline {
    fn poll(&mut self, receiver: &InputReceiver) {
        // Both adapters timestamp immediately before publication. Merge the
        // lanes by that timestamp without assuming a 1:1 AAC/frame ratio.
        let mut video = receiver.video.take();
        for frame in receiver.audio.try_iter() {
            if video.is_none() {
                video = receiver.video.take();
            }
            if video
                .as_ref()
                .is_some_and(|v| v.capture_instant <= frame.capture_instant)
            {
                self.video_frame(&video.take().unwrap());
            }
            let pts = frame.pts.0;
            assert_eq!(frame.format, AudioFormat::STEREO_48K);
            assert!(frame.num_samples_per_channel > 0);
            if let Some((seq, last)) = self.audio {
                assert_eq!(frame.sequence, seq + 1);
                self.backwards += u64::from(pts <= last);
            }
            // A monotonic label alone cannot prove that AAC padding was trimmed.
            let expected_samples = (pts * 48_000 + 45_000) / 90_000;
            self.max_sample_offset = self
                .max_sample_offset
                .max((expected_samples - self.samples).abs());
            self.samples += i64::try_from(frame.num_samples_per_channel).unwrap();
            self.audio = Some((frame.sequence, pts));
            self.audio_count += 1;
            if pts > 0 && pts % 450_000 == 0 {
                self.audio_seams += 1;
            }
            self.compare();
        }
        if let Some(frame) = video {
            self.video_frame(&frame);
        }
    }

    fn video_frame(&mut self, frame: &VideoFrame) {
        let pts = frame.pts.0;
        if let Some((seq, last)) = self.video {
            assert!(frame.sequence > seq);
            self.last_step = pts - last;
            self.backwards += u64::from(pts <= last);
            let expected = i64::try_from(frame.sequence - seq).unwrap() * VIDEO_STEP;
            self.bad_steps += u64::from(self.last_step != expected);
            if frame.sequence % FRAMES_PER_LOOP == 0 && frame.sequence <= LAST_SEAM {
                // This is a captured pair of adjacent frames, never an inferred crossing.
                assert_eq!(
                    frame.sequence,
                    seq + 1,
                    "missed frame immediately before seam"
                );
                assert_eq!(self.last_step, VIDEO_STEP, "discontinuity at seam");
                self.seams += 1;
            }
        } else {
            verify_video(frame, 1920, 1080);
            assert_eq!((frame.sequence, pts), (0, 0));
        }
        self.video_count += 1;
        self.video = Some((frame.sequence, pts));
        self.compare();
    }

    fn compare(&mut self) {
        // Sample both live heads after every individual publication.
        if let (Some((_, video)), Some((_, audio))) = (self.video, self.audio) {
            self.max_av = self.max_av.max((video - audio).abs());
        }
    }
}

struct Report {
    csv: File,
    monitor: Monitor,
    baseline: Option<i64>,
    growth: i64,
}

impl Report {
    fn new() -> Self {
        let mut monitor = Monitor::new();
        println!("monitor warmup: {:?}", monitor.sample());
        let mut csv = File::create(artifacts().join("mp4_loop_10min_metrics.csv")).unwrap();
        writeln!(
            csv,
            "minute,elapsed_ms,mode,rss_bytes,rss_growth_bytes,handles,video_frames,audio_blocks,\
            loops,seams,video_pts_90k,audio_pts_90k,video_delta_90k,av_offset_90k,max_abs_av_90k,\
            non_monotonic,bad_steps,samples,max_sample_offset,video_overwrites,audio_drops,\
            video_in_use,audio_in_use,stop_us,audio_seams"
        )
        .unwrap();
        Self {
            csv,
            monitor,
            baseline: None,
            growth: 0,
        }
    }

    fn record(&mut self, minute: u64, observation: &Observation<'_>, stopped: Option<Duration>) {
        let resources = self.monitor.sample();
        let elapsed_ms = observation.start.elapsed().as_millis();
        let timeline = &observation.timeline;
        let (_, video) = timeline.video.unwrap();
        let (_, audio) = timeline.audio.unwrap();
        let rss = resources.rss_bytes;
        let growth = rss - *self.baseline.get_or_insert(rss);
        if stopped.is_none() {
            self.growth = growth;
        }
        let video_used = observation.pools.video.stats().in_use;
        let audio_used = observation.pools.audio.stats().in_use;
        let stop_us = stopped
            .map(|delay| delay.as_micros().to_string())
            .unwrap_or_default();
        writeln!(
            self.csv,
            "{minute},{elapsed_ms},{},{rss},{growth},{},{},{},{},{},{video},{audio},{},{},{},{},{},{},{},{},{},{video_used},{audio_used},{stop_us},{}",
            observation.mode, resources.handles, timeline.video_count, timeline.audio_count,
            observation.loops, timeline.seams, timeline.last_step, video - audio, timeline.max_av,
            timeline.backwards, timeline.bad_steps, timeline.samples, timeline.max_sample_offset,
            observation.overwritten, observation.dropped, timeline.audio_seams
        ).unwrap();
        self.csv.flush().unwrap();
        println!("minute={minute} elapsed_ms={elapsed_ms} mode={} rss_bytes={rss} growth_bytes={growth} \
            seams={} max_abs_av_90k={} max_sample_offset={} in_use={video_used}/{audio_used} \
            overwrites={} audio_drops={} stop_us={stop_us}", observation.mode, timeline.seams,
            timeline.max_av, timeline.max_sample_offset, observation.overwritten, observation.dropped);
    }
}

struct Observation<'a> {
    start: Instant,
    pools: &'a inputs::InputPools,
    mode: &'static str,
    timeline: Timeline,
    loops: u64,
    overwritten: u64,
    dropped: u64,
}

pub fn preflight() {
    let mut monitor = Monitor::new();
    let warm = monitor.sample();
    assert!(warm.rss_bytes > 0 && warm.handles > 0);
    let pools = pools();
    let mut input = Mp4LoopInput::new(ID, pools.clone(), fixture(), true);
    let mut timeline = Timeline::default();
    let receiver = begin(&mut input);
    let start = Instant::now();
    while timeline
        .video
        .is_none_or(|(seq, _)| seq < 2 * FRAMES_PER_LOOP + 5)
    {
        timeline.poll(&receiver);
        assert!(
            start.elapsed() < Duration::from_secs(18),
            "{:?}",
            receiver.status()
        );
        thread::sleep(POLL);
    }
    let mode = input.decode_mode();
    let loops = input.loops();
    let stopped = stop(&mut input, receiver, &pools);
    println!(
        "1080p60 hw_decode=true mode={mode} loops={loops} seams={} samples={} \
        max_sample_offset={} max_abs_av_90k={} stop={stopped:?} resources={:?}",
        timeline.seams,
        timeline.samples,
        timeline.max_sample_offset,
        timeline.max_av,
        monitor.sample()
    );
    assert_eq!(loops, 2);
    assert_eq!(timeline.seams, 2);
    assert_eq!(timeline.audio_seams, 2);
    assert_eq!(timeline.bad_steps + timeline.backwards, 0);
    assert!(timeline.samples > 480_000);
    assert!(timeline.max_sample_offset <= 1);
    assert!(timeline.max_av <= 3600);
    assert!(stopped <= STOP_LIMIT);
}

pub fn measure() {
    let path = fixture();
    let mut report = Report::new();
    let pools = pools();
    let hardware = std::env::var("SKMIX_MP4_SW").as_deref() != Ok("1");
    let mut input = Mp4LoopInput::new(ID, pools.clone(), path, hardware);
    let receiver = begin(&mut input);
    let mut observation = Observation {
        start: Instant::now(),
        pools: &pools,
        mode: "Pending",
        timeline: Timeline::default(),
        loops: 0,
        overwritten: 0,
        dropped: 0,
    };
    let mut minute = 1;
    loop {
        observation.timeline.poll(&receiver);
        let elapsed = observation.start.elapsed();
        assert!(
            elapsed < Duration::from_secs(625),
            "timeout: {:?}",
            receiver.status()
        );
        if let InputStatus::Error(message) = receiver.status() {
            panic!("playback failed: {message}");
        }
        // Capture at least three frames of pass 121, including the first
        // corresponding AAC block, before sampling RSS and stopping.
        let sequence = observation.timeline.video.map_or(0, |(seq, _)| seq);
        if sequence >= minute * 3600 + 2 {
            observation.mode = input.decode_mode();
            observation.loops = input.loops();
            observation.overwritten = receiver.video.stats().overwritten_drops;
            observation.dropped = receiver.audio_drops();
            report.record(minute, &observation, None);
            if minute == 10 {
                break;
            }
            minute += 1;
        }
        thread::sleep(POLL);
    }
    let stopped = stop(&mut input, receiver, &pools);
    report.record(10, &observation, Some(stopped));
    let result = &observation.timeline;
    println!(
        "10 min: hw_decode={hardware} mode={} rss_growth_bytes={} loops={} seams={} \
        non_monotonic={} bad_steps={} max_abs_av_90k={} stop={stopped:?}",
        observation.mode,
        report.growth,
        observation.loops,
        result.seams,
        result.backwards,
        result.bad_steps,
        result.max_av
    );
    assert!(matches!(observation.mode, "D3D11VA" | "VAAPI" | "SW"));
    assert!(observation.start.elapsed() >= Duration::from_secs(600));
    assert_eq!(observation.loops, LOOPS);
    assert_eq!(result.seams, LOOPS);
    assert_eq!(result.audio_seams, LOOPS);
    assert_eq!(result.backwards, 0);
    assert_eq!(result.bad_steps, 0);
    assert_eq!(observation.dropped, 0);
    assert!(result.max_av <= 3600);
    assert!(result.max_sample_offset <= 1);
    assert!(report.growth <= 10 * 1024 * 1024);
    assert!(stopped <= STOP_LIMIT);
}
