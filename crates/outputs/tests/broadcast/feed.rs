use super::{Case, FPS, SECOND};
use mixer::{
    BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools, RenderJob,
};
use outputs::live::ProgramSink;
use serde_json::{json, Value};
use skmix_config::AppConfig;
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ClockTick, ColorMatrix, ColorRange, ControlCommand,
    FramePool, InputSender, MasterClock, PixelFormat, TelemetrySnapshot, VideoFormat, VideoFrame,
    VideoInput,
};
use skmix_inputs::{InputPools, Mp4LoopInput, NdiFinder, NdiInput, TestPatternInput};
use std::{
    env,
    fs::{self, File},
    io::{Read, Seek},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

const BYTES: usize = 1920 * 1080 * 3 / 2;
#[derive(Clone)]
pub(super) struct Pools {
    program: ProgramPools,
    audio: FramePool,
    source: [InputPools; 2],
}
impl Pools {
    pub fn new() -> Self {
        Self {
            program: ProgramPools::new(20),
            audio: FramePool::new("program-pcm", 96, 800 * 8),
            source: std::array::from_fn(|_| InputPools {
                video: FramePool::new("input-video", 6, 1920 * 1080 * 4),
                audio: FramePool::new("input-pcm", 32, 16384 * 8),
            }),
        }
    }
    pub fn stats(&self) -> (usize, u64) {
        self.source
            .iter()
            .flat_map(|x| [&x.video, &x.audio])
            .chain([&self.program.nv12, &self.program.uyvy, &self.audio])
            .map(FramePool::stats)
            .fold((0, 0), |(u, f), s| (u + s.in_use, f + s.acquire_failures))
    }
}
#[derive(Default, Clone, Copy)]
pub(super) struct Tick {
    pub frame: u64,
    pub video: u64,
    pub audio: u64,
    pub uyvy: u64,
    pub missed: u64,
    pub drops: u64,
    pub gaps: u64,
    pub cuts: u64,
    pub mp4: u64,
    pub slate: u64,
    pub late_us: u64,
    pub cpu_ns: u64,
    pub gpu_ns: u64,
}

pub(super) struct Feed {
    sink: ProgramSink,
    tx: crossbeam_channel::Sender<Tick>,
    dir: PathBuf,
    total: u64,
    pools: Pools,
    stats: Tick,
    last: Option<u64>,
    start: Instant,
}
impl Feed {
    pub fn new(
        sink: ProgramSink,
        tx: crossbeam_channel::Sender<Tick>,
        seconds: u64,
        dir: PathBuf,
        pools: Pools,
    ) -> Self {
        Self {
            sink,
            tx,
            dir,
            total: seconds * SECOND,
            pools,
            stats: Tick::default(),
            last: None,
            start: Instant::now(),
        }
    }
    fn begin(&mut self) {
        fs::write(self.dir.join("go"), b"1").unwrap();
        self.start = Instant::now();
    }
    pub fn report(&self) -> Value {
        let s = self.stats;
        json!({"elapsed":self.start.elapsed().as_secs_f64(),"video":s.video,"audio":s.audio,"uyvy":s.uyvy,
        "missed":s.missed,"drops":s.drops,"gaps":s.gaps,"cuts":s.cuts,"mp4":s.mp4,"slate":s.slate,"late_us":s.late_us,
        "uyvy_pool":self.pools.program.uyvy.stats().total_acquires})
    }
    pub fn mixed(&mut self, cfg: &AppConfig) {
        let engine = MixerEngine::new(
            &cfg.project,
            BackendChoice::Gpu,
            self.pools.program.clone(),
            false,
        )
        .unwrap()
        .with_encode(&cfg.encode)
        .unwrap();
        if cfg.outputs.ndi.enabled {
            // Wait for DX12 pipeline creation before connecting the loopback
            // receiver. Its signal-loss timeout is only 500 ms.
            fs::write(self.dir.join("mixer-ready"), b"1").unwrap();
            let start = Instant::now();
            while !self.dir.join("peer").is_file() {
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(5));
            }
        }
        let mut sources: [Box<dyn VideoInput>; 2] = [
            Box::new(TestPatternInput::new(
                ChannelId::ALL[0],
                self.pools.source[0].clone(),
                1280,
                720,
                30,
                440,
            )),
            Box::new(Mp4LoopInput::new(
                ChannelId::ALL[1],
                self.pools.source[1].clone(),
                env::var_os("SKMIX_LAB_MP4").unwrap().into(),
                false,
            )),
        ];
        let rx = std::array::from_fn(|i| {
            let (tx, rx) = InputSender::new(24);
            if i < 2 {
                rx.video.set_consumer_rate(Some(FPS));
                sources[i].start(tx).unwrap();
            }
            rx
        });
        let start = Instant::now();
        while rx[..2]
            .iter()
            .any(|r| r.video.last_push_instant().is_none())
        {
            assert!(start.elapsed() < Duration::from_secs(8));
            thread::sleep(Duration::from_millis(1));
        }
        let mut session =
            MixerSession::new(engine, rx, self.pools.audio.clone(), &cfg.audio).unwrap();
        self.begin();
        for i in 0..self.total {
            let cut = if i > 0 && i % (5 * SECOND) == 0 {
                self.stats.cuts += 1;
                Some(ControlCommand::Cut(
                    ChannelId::ALL[usize::from((i / (5 * SECOND)) % 2 != 0)],
                ))
            } else {
                None
            };
            session.step(cut, self).unwrap();
        }
        for input in &mut sources {
            input.stop().unwrap();
        }
        let audio = session.finish(self).unwrap();
        assert_eq!(audio.output_drops, 0);
    }
    pub fn reference(&mut self, clip: bool) {
        let mut raw = File::open(env::var_os("SKMIX_LAB_RAW").unwrap()).unwrap();
        let count = raw.metadata().unwrap().len() / BYTES as u64;
        assert!(count > 0);
        let format = VideoFormat {
            width: 1920,
            height: 1080,
            pixel_format: PixelFormat::Nv12,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            source_fps: Some(60.0),
        };
        let mut samples = [0_f32; 1600];
        let mut phase = 0_f32;
        let level = if clip {
            10.0_f32.powf(1.5 / 20.0)
        } else {
            0.25
        };
        self.begin();
        let mut clock = MasterClock::new(FPS);
        for i in 0..self.total {
            let t = clock.tick();
            if i % count == 0 {
                raw.rewind().unwrap();
            }
            let mut nv = self.pools.program.nv12.try_acquire().unwrap();
            raw.read_exact(&mut nv.as_mut_slice()[..BYTES]).unwrap();
            let nv12 = VideoFrame::new(
                nv.into_shared(),
                format,
                1,
                t.pts,
                t.target_instant,
                t.frame_index,
            )
            .unwrap();
            for pair in samples.chunks_exact_mut(2) {
                pair.fill(phase.sin() * level);
                phase = (phase + 0.057_595_864) % std::f32::consts::TAU;
            }
            if clip {
                samples[0] = f32::NAN;
                samples[1] = f32::INFINITY;
            }
            let mut pcm = self.pools.audio.try_acquire().unwrap();
            pcm.as_mut_slice()[..6400].copy_from_slice(bytemuck::cast_slice(&samples));
            let audio = AudioFrame::new(
                pcm.into_shared(),
                AudioFormat::STEREO_48K,
                800,
                t.pts,
                t.target_instant,
                t.frame_index,
            )
            .unwrap();
            let job = RenderJob {
                sequence: t.frame_index,
                pts: t.pts,
                instant: t.target_instant,
                program: ChannelId::ALL[0],
                slates: [false; 4],
                uyvy: false,
                fps: FPS,
            };
            self.video(ProgramFrame {
                job,
                nv12_lanes: [true; 2],
                nv12,
                stream_nv12: None,
                uyvy: None,
                gpu_ns: None,
            });
            self.audio(audio);
            self.count(t);
        }
    }
    fn count(&mut self, t: ClockTick) {
        self.stats.frame += 1;
        self.stats.missed += t.missed_ticks;
        self.stats.late_us = self.stats.late_us.max(t.lateness_us);
        if self.stats.frame % 6 == 0 {
            self.tx.try_send(self.stats).unwrap();
        }
    }
}

impl MixerSink for Feed {
    fn nv12_lanes(&self) -> [bool; 2] {
        self.sink.nv12_lanes()
    }

    fn wants_uyvy(&self) -> Option<bool> {
        self.sink.wants_uyvy()
    }
    fn video(&mut self, frame: ProgramFrame) {
        self.stats.video += 1;
        self.stats.uyvy += u64::from(frame.uyvy.is_some());
        if let Some(last) = self.last.replace(frame.job.sequence) {
            self.stats.gaps += frame.job.sequence.saturating_sub(last + 1);
        }
        self.sink.video(frame);
    }
    fn audio(&mut self, frame: AudioFrame) {
        self.stats.audio += 1;
        self.sink.audio(frame);
    }
    fn tick(&mut self, t: ClockTick, _: Option<RenderJob>, s: &TelemetrySnapshot) {
        self.stats.cpu_ns = s.mixer.cpu_p99_ns;
        self.stats.gpu_ns = s.mixer.gpu_p99_ns.unwrap_or_default();
        self.stats.slate += u64::from(s.mixer.slates[s.program.index()]);
        self.stats.mp4 = s.inputs[1].1.video.overwritten_drops;
        self.stats.drops = s.mixer.program_drops;
        self.count(t);
    }
}

pub(super) fn receive(case: &Case) {
    let target = env::var("SKMIX_LAB_SENDER").unwrap();
    let mut finder = NdiFinder::new().unwrap();
    let start = Instant::now();
    let name = loop {
        if let Some(name) = finder
            .sources(Duration::from_millis(120))
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(&format!("({target})")))
        {
            break name;
        }
        assert!(start.elapsed() < Duration::from_secs(30));
    };
    let pool = InputPools {
        video: FramePool::new("ndi-test", 4, 1920 * 1080 * 4),
        audio: FramePool::new("ndi-a", 24, 65536),
    };
    let mut input = NdiInput::new(ChannelId::ALL[0], pool.clone(), name, false, 0);
    let (tx, rx) = InputSender::new(16);
    while !case.dir.join("mixer-ready").exists() {
        assert!(start.elapsed() < Duration::from_secs(30));
        thread::sleep(Duration::from_millis(10));
    }
    input.start(tx).unwrap();
    thread::sleep(Duration::from_millis(220));
    fs::write(case.dir.join("peer"), b"1").unwrap();
    let (mut video, mut samples) = (0_u64, 0_u64);
    let mut last_check = Instant::now();
    loop {
        if let Some(v) = rx.video.take() {
            assert_eq!((v.format.width, v.format.height), (1920, 1080));
            video += 1;
        }
        for a in rx.audio.try_iter() {
            samples += a.num_samples_per_channel as u64;
        }
        if last_check.elapsed() > Duration::from_millis(100) {
            if case.dir.join("done").exists()
                || start.elapsed() > Duration::from_secs(case.seconds + 60)
            {
                break;
            }
            last_check = Instant::now();
        }
        if let Ok(a) = rx.audio.recv_timeout(Duration::from_micros(400)) {
            samples += a.num_samples_per_channel as u64;
        }
    }
    input.stop().unwrap();
    println!(
        "ndi_receive_video={video} samples={samples} sdk_drops={}/{} slot={} queue={}",
        input.dropped_frames(),
        input.dropped_audio_frames(),
        rx.video.stats().overwritten_drops,
        rx.audio_drops()
    );
    assert!(video > 0 && samples > 0);
}
