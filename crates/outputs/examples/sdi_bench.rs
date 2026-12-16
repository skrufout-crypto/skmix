//! Explicit, operator-routed bench. Never guesses a port or selects a profile.
//! See `docs/sdi_hdmi_output.md`. Synthetic clips only (also published to NDI).
#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#[path = "sdi_bench/loopback.rs"]
mod loopback;

use loopback::ReturnPath;
use mixer::{BackendChoice, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools};
use outputs::live::{Broadcast, ProgramSink};
use serde_json::{json, Value};
use skmix_config::{AppConfig, DeckLinkDuplex, SdiOutputTarget, SdiPixelFormat};
use skmix_core::{
    AudioFrame, ChannelId, ControlCommand, FramePool, FrameRate, InputSender, MediaError, OutputId,
    OutputStatus, TelemetrySnapshot, VideoInput,
};
use skmix_inputs::{DeckLinkInput, InputPools, Mp4LoopInput, TestPatternInput};
use std::{
    env,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

struct Case {
    cfg: AppConfig,
    clip: PathBuf,
    seconds: u32,
    return_id: Option<i64>,
}

impl Case {
    fn parse() -> Result<Self, String> {
        let usage = "sdi_bench OUTPUT_PERSISTENT_ID FPS SECONDS PREROLL SYNTHETIC.mp4 [INPUT_PERSISTENT_ID]";
        let mut args = env::args().skip(1);
        let id = args
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or(usage)?;
        let fps = args
            .next()
            .and_then(|s| s.parse().ok())
            .and_then(|f: u32| FrameRate::ALL.into_iter().find(|r| r.fps_num() == f))
            .ok_or(usage)?;
        let seconds = args
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| (1..=86400).contains(n))
            .ok_or(usage)?;
        let preroll_frames = args
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|n| (2..=3).contains(n))
            .ok_or(usage)?;
        let clip = PathBuf::from(args.next().ok_or(usage)?);
        if !clip.is_file() {
            return Err("missing test clip".into());
        }
        let return_id = args
            .next()
            .map(|s| s.parse::<i64>())
            .transpose()
            .map_err(|_| usage)?;
        if return_id == Some(id) || args.next().is_some() {
            return Err(usage.into());
        }
        if return_id.is_some() && env::var("SKMIX_DECKLINK_NO_PROFILE_CHANGE").as_deref() != Ok("1")
        {
            return Err("loopback requires SKMIX_DECKLINK_NO_PROFILE_CHANGE=1".into());
        }
        let ports = DeckLinkInput::enumerate().map_err(|e| e.to_string())?;
        let mut matches = ports.iter().filter(|d| d.persistent_id == id && !d.mock);
        let device = matches.next().ok_or("no matching hardware")?;
        if matches.next().is_some()
            || device.busy != Some(0)
            || device.full_duplex
            || device.inactive
        {
            return Err("requested output must be a unique idle half-duplex port".into());
        }
        let mut cfg = AppConfig::sports(fps);
        cfg.outputs.sdi.enabled = true;
        cfg.outputs.sdi.target = SdiOutputTarget::DeckLink {
            device_index: device.index,
            device_persistent_id: Some(id),
            duplex_mode: DeckLinkDuplex::Half,
            pixel_format: SdiPixelFormat::Uyvy8,
            preroll_frames,
        };
        cfg.outputs.ndi.enabled = true;
        cfg.outputs.ndi.sender_name = format!("SKMIX SDI Test {}", std::process::id());
        Ok(Self {
            cfg,
            clip,
            seconds,
            return_id,
        })
    }
}

struct Sink {
    program: ProgramSink,
    path: Option<ReturnPath>,
    received: u64,
    slates: u64,
    cuts: u32,
    marker_errors: u32,
}

impl MixerSink for Sink {
    fn early_delivery(&self) -> bool {
        self.program.early_delivery()
    }
    fn wants_uyvy(&self) -> Option<bool> {
        self.program.wants_uyvy()
    }
    fn audio(&mut self, frame: AudioFrame) {
        self.program.audio(frame);
    }
    fn video(&mut self, mut frame: ProgramFrame) {
        self.received += 1;
        self.slates += u64::from(frame.job.slates[frame.job.program.index()]);
        if let (Some(path), Some(video)) = (&mut self.path, &mut frame.uyvy) {
            if path.mark(video).is_err() {
                self.marker_errors += 1;
            }
        }
        self.program.video(frame);
    }
}

impl Sink {
    fn report(&self, snap: &TelemetrySnapshot, outputs: &Broadcast) -> Value {
        let s = outputs.sdi();
        let ndi = outputs.ndi();
        json!({
            "ticks":snap.clock.ticks,"missed":snap.clock.missed_ticks,"late_us":snap.clock.max_lateness_us,
            "fps":snap.actual_fps,"program":self.received,"slates":self.slates,"cuts":self.cuts,
            "uyvy":snap.mixer.uyvy_readbacks,"program_drops":snap.mixer.program_drops,
            "audio_drops":snap.mixer.audio_output_drops,"marker_errors":self.marker_errors,
            "sdi_frames":s.frames,"scheduled":s.scheduled,"completed":s.completed,
            "underruns":s.underruns,"late":s.late,"hw_drops":s.hw_dropped,
            "queue_drops":s.dropped,"queued":s.queued,"depth":s.buffered_video,
            "depth_min":s.min_depth,"depth_max":s.max_depth,"buffered_audio":s.buffered_audio,
            "audio_samples":s.audio_samples,"clipped":s.clipped_samples,
            "drift_corrections":s.sdi_drift_corrections,"repeats":s.repeats,"skips":s.skips,
            "max_submit_age_ns":s.max_submit_age_ns,"submit_age_over_ms":s.submit_age_over,
            "latency_ns":s.latency_ns,"max_latency_ns":s.max_latency_ns,
            "ndi_frames":ndi.frames,"ndi_drops":ndi.dropped,"return":self.path.as_ref().map(ReturnPath::report),
        })
    }
}

struct Media {
    program: ProgramPools,
    audio: FramePool,
    sources: [InputPools; 2],
}

impl Media {
    fn new() -> Self {
        Self {
            program: ProgramPools::new(12),
            audio: FramePool::new("program-audio", 96, 1920 * 8),
            sources: std::array::from_fn(|_| InputPools {
                video: FramePool::new("input", 6, 1920 * 1080 * 4),
                audio: FramePool::new("source-audio", 32, 16384 * 8),
            }),
        }
    }

    fn counts(&self) -> (usize, u64) {
        self.sources
            .iter()
            .flat_map(|x| [&x.video, &x.audio])
            .chain([&self.program.nv12, &self.program.uyvy, &self.audio])
            .map(FramePool::stats)
            .fold((0, 0), |(n, f), p| (n + p.in_use, f + p.acquire_failures))
    }
}

type Sources = [Box<dyn VideoInput>; 2];

fn open_sources(
    case: &Case,
    pools: &Media,
    engine: MixerEngine,
) -> Result<(Sources, MixerSession), MediaError> {
    let cfg = &case.cfg;
    let rate = cfg.project.fps;
    let mut sources: [Box<dyn VideoInput>; 2] = [
        Box::new(TestPatternInput::new(
            ChannelId::ALL[0],
            pools.sources[0].clone(),
            1280,
            720,
            30,
            440,
        )),
        Box::new(Mp4LoopInput::new(
            ChannelId::ALL[1],
            pools.sources[1].clone(),
            case.clip.clone(),
            false,
        )),
    ];
    let mut rx = Vec::new();
    for index in 0..4 {
        let (tx, receiver) = InputSender::new(24);
        if let Some(input) = sources.get_mut(index) {
            receiver.video.set_consumer_rate(Some(rate));
            input.start(tx)?;
        }
        rx.push(receiver);
    }
    let start = Instant::now();
    while rx[..2]
        .iter()
        .any(|r| r.video.last_push_instant().is_none())
    {
        if start.elapsed() > Duration::from_secs(8) {
            return Err(MediaError::Timeout);
        }
        thread::sleep(Duration::from_millis(1));
    }
    let session = MixerSession::new(
        engine,
        rx.try_into().map_err(|_| MediaError::Disconnected)?,
        pools.audio.clone(),
        &cfg.audio,
    )?;
    Ok((sources, session))
}

fn play(case: &Case) -> Result<(), MediaError> {
    let pools = Media::new();
    let cfg = &case.cfg;
    let rate = cfg.project.fps;
    let fps = rate.fps_num();
    let engine = MixerEngine::new(
        &cfg.project,
        BackendChoice::Gpu,
        pools.program.clone(),
        false,
    )?;
    let adapter = engine
        .initial_views()
        .ok_or(MediaError::DeviceUnavailable)?
        .adapter
        .get_info();
    let (mut outputs, program) = Broadcast::new(cfg)?;
    let path = case
        .return_id
        .map(|id| ReturnPath::open(id, rate))
        .transpose()?;
    let mut sink = Sink {
        program,
        path,
        received: 0,
        slates: 0,
        cuts: 0,
        marker_errors: 0,
    };
    outputs.start_enabled()?;
    let (mut sources, mut session) = open_sources(case, &pools, engine)?;
    let telemetry = session.telemetry();
    println!(
        "{}",
        json!({"kind":"init","adapter":adapter.name,"fps":fps,"seconds":case.seconds,"pid":std::process::id()})
    );
    let epoch = Instant::now();
    for frame in 0..case.seconds * fps {
        let cut = if frame > 0 && frame % (5 * fps) == 0 {
            sink.cuts += 1;
            Some(ControlCommand::Cut(
                ChannelId::ALL[(sink.cuts % 2) as usize],
            ))
        } else {
            None
        };
        if let Some(path) = &mut sink.path {
            path.poll();
        }
        session.step(cut, &mut sink)?;
        if let Some(path) = &mut sink.path {
            path.poll();
        }
        if (frame + 1) % fps == 0 {
            let mut snap = telemetry.snapshot();
            outputs.service(&mut snap)?;
            let mut data = sink.report(&snap, &outputs);
            data["second"] = json!((frame + 1) / fps);
            data["kind"] = json!("tick");
            data["elapsed_us"] = json!(epoch.elapsed().as_micros());
            println!("{data}");
            if snap.outputs[OutputId::Sdi.index()].0 != OutputStatus::Running {
                break;
            }
        }
    }
    session.finish(&mut sink)?;
    let start = Instant::now();
    outputs.stop_output(OutputId::Sdi)?;
    let stop_us = start.elapsed().as_micros();
    outputs.stop()?;
    for input in &mut sources {
        input.stop()?;
    }
    drop(sources);
    if let Some(path) = &mut sink.path {
        path.stop()?;
    }
    let mut data = sink.report(&telemetry.snapshot(), &outputs);
    data["kind"] = json!("stop");
    data["stop_us"] = json!(stop_us);
    let extra = sink.path.as_ref().map_or(0, ReturnPath::in_use);
    drop(sink);
    drop(outputs);
    let (used, failures) = pools.counts();
    data["in_use"] = json!(used + extra);
    data["pool_failures"] = json!(failures);
    println!("{data}");
    Ok(())
}

fn main() -> Result<(), String> {
    play(&Case::parse()?).map_err(|e| e.to_string())
}
