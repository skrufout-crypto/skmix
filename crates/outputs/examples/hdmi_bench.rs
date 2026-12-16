//! Standalone shell only. Run "list", "baseline 60", "window 900 0" or
//! "fullscreen 900 1". The optional last argument is an exact audio device name.
#![forbid(unsafe_code)]

use std::{
    env,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use mixer::{
    BackendChoice, GpuViews, MixerEngine, MixerSession, MixerSink, ProgramFrame, ProgramPools,
    RenderJob,
};
use outputs::hdmi_out::{
    create_window, monitors, GpuHdmiOutput, HdmiCallTimes, HdmiFeed, HdmiMode, HdmiStats,
};
use serde_json::json;
use skmix_config::{AppConfig, HdmiOutputConfig};
use skmix_core::{
    AudioFrame, ChannelId, ClockTick, FramePool, FrameRate, InputSender, InputStatus, MediaError,
    TelemetrySnapshot, VideoInput,
};
use skmix_inputs::{InputPools, TestPatternInput};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::WindowId,
};

const FPS: u32 = 60;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    List,
    Baseline,
    Display(HdmiMode),
}

struct Options {
    mode: Mode,
    seconds: u32,
    hdmi: HdmiOutputConfig,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut args = env::args().skip(1);
        let mode =
            match args.next().as_deref() {
                Some("list") => Mode::List,
                Some("baseline") => Mode::Baseline,
                Some("window") => Mode::Display(HdmiMode::Windowed),
                Some("fullscreen") => Mode::Display(HdmiMode::Borderless),
                _ => return Err(
                    "hdmi_bench list | baseline SEC | window|fullscreen SEC MONITOR [AUDIO_DEVICE]"
                        .into(),
                ),
            };
        let seconds = args
            .next()
            .as_deref()
            .unwrap_or("900")
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=86400).contains(n))
            .ok_or("seconds must be 1..86400")?;
        let monitor_index = args
            .next()
            .as_deref()
            .unwrap_or("0")
            .parse()
            .map_err(|_| "invalid index")?;
        let hdmi = HdmiOutputConfig {
            audio_bus: skmix_core::AudioBusId::Master,
            enabled: matches!(mode, Mode::Display(_)),
            monitor_index,
            audio_device_name: args.next(),
        };
        if args.next().is_some() || (!hdmi.enabled && hdmi.audio_device_name.is_some()) {
            return Err("unexpected argument".into());
        }
        Ok(Self {
            mode,
            seconds,
            hdmi,
        })
    }
}

struct Sample {
    snapshot: TelemetrySnapshot,
    elapsed_us: u128,
    views: u64,
    callbacks: u64,
    mixer_cpu_max_ns: u64,
}

enum Message {
    Frame,
    Second(Box<Sample>),
    Done(Result<(u64, usize), MediaError>),
}

struct Sink {
    feed: Option<HdmiFeed>,
    views: u64,
    callbacks: u64,
    mixer_cpu_max_ns: u64,
}

impl MixerSink for Sink {
    fn wants_uyvy(&self) -> Option<bool> {
        Some(false)
    }
    fn wants_nv12(&self) -> bool {
        false
    }
    fn video(&mut self, _: ProgramFrame) {
        self.callbacks += 1;
    }
    fn audio(&mut self, frame: AudioFrame) {
        if let Some(feed) = &self.feed {
            let _ = feed.submit_audio(&frame);
        }
    }
    fn views(&mut self, views: GpuViews) {
        self.views += 1;
        if let Some(feed) = &self.feed {
            feed.submit_views(views);
        }
    }

    fn tick(&mut self, _: ClockTick, _: Option<RenderJob>, snapshot: &TelemetrySnapshot) {
        // Wall time after MasterClock::tick(), including waits for the shared device.
        self.mixer_cpu_max_ns = self.mixer_cpu_max_ns.max(snapshot.mixer.cpu_ns);
    }
}

struct Run {
    engine: MixerEngine,
    pools: ProgramPools,
    feed: Option<HdmiFeed>,
    proxy: EventLoopProxy<Message>,
    closed: Arc<AtomicBool>,
    seconds: u32,
}

impl Run {
    fn drive(self) -> Result<(u64, usize), MediaError> {
        let cfg = AppConfig::sports(FrameRate::Fps60);
        let source = InputPools {
            video: FramePool::new("hdmi-pattern", 4, 1920 * 1080 * 4),
            audio: FramePool::new("hdmi-tone", 12, 16384),
        };
        let audio = FramePool::new("hdmi-program", 12, 16384);
        let mut pattern =
            TestPatternInput::new(ChannelId::ALL[0], source.clone(), 1920, 1080, FPS, 440);
        let [(tx, rx0), (_b, rx1), (_c, rx2), (_d, rx3)] =
            std::array::from_fn(|_| InputSender::new(8));
        let mut sink = Sink {
            feed: self.feed,
            views: 0,
            callbacks: 0,
            mixer_cpu_max_ns: 0,
        };
        pattern.start(tx)?;
        let ready = Instant::now();
        while !matches!(rx0.status(), InputStatus::Active { .. }) {
            if ready.elapsed() > Duration::from_secs(2) {
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut session =
            MixerSession::new(self.engine, [rx0, rx1, rx2, rx3], audio.clone(), &cfg.audio)?;
        let telemetry = session.telemetry();
        let start = Instant::now();
        for i in 1..=self.seconds * FPS {
            if self.closed.load(Ordering::Acquire) {
                break;
            }
            session.step([], &mut sink)?;
            if i % FPS == 0 {
                self.proxy
                    .send_event(Message::Second(Box::new(Sample {
                        snapshot: telemetry.snapshot(),
                        elapsed_us: start.elapsed().as_micros(),
                        views: sink.views,
                        callbacks: sink.callbacks,
                        mixer_cpu_max_ns: std::mem::take(&mut sink.mixer_cpu_max_ns),
                    })))
                    .map_err(|_| MediaError::Disconnected)?;
            }
        }
        // Keep the mixer alive after the viewport is detached. Its stale
        // feed must be a cheap no-op, including for the final audio blocks.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.closed.load(Ordering::Acquire) {
            if Instant::now() > deadline {
                return Err(MediaError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let before = telemetry.snapshot().clock.ticks;
        for _ in 0..6 {
            session.step([], &mut sink)?;
        }
        pattern.stop()?;
        session.finish(&mut sink)?;
        drop(pattern);
        let in_use = [
            source.video,
            source.audio,
            self.pools.nv12,
            self.pools.uyvy,
            audio,
        ]
        .iter()
        .map(|pool| pool.stats().in_use)
        .sum();
        Ok((telemetry.snapshot().clock.ticks - before, in_use))
    }
}

#[derive(Default, Clone, Copy)]
struct Peaks {
    calls: HdmiCallTimes,
    mixer_cpu_max_ns: u64,
}

impl Peaks {
    fn observe(&mut self, calls: HdmiCallTimes) {
        self.calls.acquire_us = self.calls.acquire_us.max(calls.acquire_us);
        self.calls.submit_us = self.calls.submit_us.max(calls.submit_us);
        self.calls.present_us = self.calls.present_us.max(calls.present_us);
    }

    fn print(self, mut row: serde_json::Value) {
        row["mixer_cpu_max_ns"] = json!(self.mixer_cpu_max_ns);
        row["acquire_max_us"] = json!(self.calls.acquire_us);
        row["submit_max_us"] = json!(self.calls.submit_us);
        row["present_max_us"] = json!(self.calls.present_us);
        println!("{row}");
    }
}

#[derive(Default)]
struct Timing {
    previous: Option<Instant>,
    intervals: Vec<u64>,
    offset: usize,
    recent: Peaks,
    lifetime: Peaks,
}

impl Timing {
    fn present(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.previous.replace(now) {
            self.intervals
                .push(u64::try_from((now - last).as_micros()).unwrap_or(u64::MAX));
        }
    }

    fn stats(&mut self, whole: bool) -> (u64, u64) {
        let start = if whole { 0 } else { self.offset };
        self.offset = self.intervals.len();
        let data = &mut self.intervals[start..];
        if data.is_empty() {
            return (0, 0);
        }
        data.sort_unstable();
        (
            data[(99 * data.len()).div_ceil(100) - 1],
            data[data.len() - 1],
        )
    }
}

struct App {
    opts: Options,
    proxy: EventLoopProxy<Message>,
    output: Option<GpuHdmiOutput>,
    worker: Option<thread::JoinHandle<()>>,
    closed: Arc<AtomicBool>,
    timing: Timing,
    result: Result<(), String>,
}

impl App {
    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<(), MediaError> {
        let cfg = AppConfig::sports(FrameRate::Fps60);
        let pools = ProgramPools::new(2);
        let engine = MixerEngine::new(&cfg.project, BackendChoice::Gpu, pools.clone(), false)?;
        let gpu = engine
            .initial_views()
            .ok_or(MediaError::DeviceUnavailable)?;
        let info = gpu.adapter.get_info();
        let mut size = None;
        let mut hz = None;
        let mut name = None;
        if let Mode::Display(mode) = self.opts.mode {
            let window = create_window(event_loop, &self.opts.hdmi, mode)?;
            let physical = window.inner_size();
            size = Some([physical.width, physical.height]);
            if let Some(m) = window.current_monitor() {
                hz = m.refresh_rate_millihertz();
                name = m.name();
            }
            let proxy = self.proxy.clone();
            self.output = Some(GpuHdmiOutput::new(
                window,
                &gpu,
                &self.opts.hdmi,
                move || {
                    let _ = proxy.send_event(Message::Frame);
                },
            )?);
        }
        println!(
            "{}",
            json!({
                "kind":"init","pid":std::process::id(),"seconds":self.opts.seconds,
                "mode":format!("{:?}",self.opts.mode),"monitor_index":self.opts.hdmi.monitor_index,
                "monitor":name,"refresh_millihertz":hz,"size":size,"present_mode":self.output.as_ref().map(|_|"Fifo"),
                "adapter":info.name,"backend":format!("{:?}",info.backend),"audio":self.opts.hdmi.audio_device_name.is_some(),
            })
        );
        let run = Run {
            engine,
            pools,
            feed: self.output.as_ref().map(GpuHdmiOutput::feed),
            proxy: self.proxy.clone(),
            closed: self.closed.clone(),
            seconds: self.opts.seconds,
        };
        let proxy = self.proxy.clone();
        self.worker = Some(
            thread::Builder::new()
                .name("skmix-hdmi-mixer".into())
                .spawn(move || {
                    let result = run.drive();
                    let _ = proxy.send_event(Message::Done(result));
                })?,
        );
        Ok(())
    }

    fn stats(&self) -> HdmiStats {
        self.output
            .as_ref()
            .map(GpuHdmiOutput::stats)
            .unwrap_or_default()
    }

    fn close(&mut self, why: &str) {
        if !self.closed.load(Ordering::Acquire) {
            let start = Instant::now();
            if let Some(out) = self.output.as_mut() {
                out.stop();
            }
            let micros = start.elapsed().as_micros();
            self.closed.store(true, Ordering::Release);
            let (p99, max) = self.timing.stats(true);
            let s = self.stats();
            self.timing.lifetime.print(
                json!({"kind":"stop","reason":why,"stop_us":micros,
                    "interval_p99_us":p99,"interval_max_us":max,"interval_count":self.timing.intervals.len(),
                    "submitted":s.submitted,"presented":s.presented,"coalesced":s.coalesced,"pacing_skips":s.pacing_skips,
                    "timeouts":s.timeouts,"suspended":s.suspended,"surface_errors":s.surface_errors,"reconfigures":s.reconfigures,
                })
            );
        }
    }

    fn report(&mut self, event_loop: &ActiveEventLoop, sample: &Sample) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let snapshot = &sample.snapshot;
        let second = snapshot.clock.ticks / u64::from(FPS);
        let s = self.stats();
        let (p99, max) = self.timing.stats(false);
        let a = s.audio.unwrap_or_default();
        self.timing.recent.mixer_cpu_max_ns = sample.mixer_cpu_max_ns;
        self.timing.lifetime.mixer_cpu_max_ns = self
            .timing
            .lifetime
            .mixer_cpu_max_ns
            .max(sample.mixer_cpu_max_ns);
        std::mem::take(&mut self.timing.recent).print(
            json!({
                "kind":"tick","second":second,"elapsed_us":sample.elapsed_us,"fps":snapshot.actual_fps,
                "ticks":snapshot.clock.ticks,"missed_ticks":snapshot.clock.missed_ticks,"late_max_us":snapshot.clock.max_lateness_us,
                "views":sample.views,"video_callbacks":sample.callbacks,
                "program_drops":snapshot.mixer.program_drops,"nv12_readbacks":snapshot.mixer.nv12_readbacks,
                "uyvy_readbacks":snapshot.mixer.uyvy_readbacks,"source_uploads":snapshot.mixer.uploads[0],
                "input_gaps":snapshot.mixer.input_gaps[0],"input_repeats":snapshot.mixer.repeats[0],"slate":snapshot.mixer.slates[0],
                "submitted":s.submitted,"presented":s.presented,"coalesced":s.coalesced,"pacing_skips":s.pacing_skips,"suspended":s.suspended,
                "surface_errors":s.surface_errors,"timeouts":s.timeouts,"reconfigures":s.reconfigures,
                "interval_p99_us":p99,"interval_max_us":max,"audio_failed":a.failed,"audio_underruns":a.underruns,
                "audio_overflows":a.overflows,"audio_written":a.frames_written,"audio_buffered":a.frames_buffered,
            })
        );
        if self
            .output
            .as_ref()
            .is_some_and(|out| !out.monitor_connected(event_loop))
        {
            self.close("unplug");
        } else if second == u64::from(self.opts.seconds) {
            self.close("complete");
        }
    }
}

impl ApplicationHandler<Message> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.worker.is_some() {
            return;
        }
        if self.opts.mode == Mode::List {
            for m in monitors(event_loop) {
                println!(
                    "{}",
                    json!({"kind":"monitor","index":m.index,"name":m.name,
                    "primary":m.primary,"size":[m.size.width,m.size.height],"refresh_millihertz":m.refresh_millihertz})
                );
            }
            event_loop.exit();
        } else if let Err(e) = self.start(event_loop) {
            self.result = Err(e.to_string());
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Message) {
        match event {
            Message::Frame => {
                if let Some(out) = &mut self.output {
                    if self.closed.load(Ordering::Acquire) {
                        return;
                    }
                    let result = out.present_latest();
                    let calls = out.stats().last_calls;
                    self.timing.recent.observe(calls);
                    self.timing.lifetime.observe(calls);
                    match result {
                        Ok(true) => self.timing.present(),
                        Ok(false) => {}
                        Err(e) => {
                            self.result = Err(e.to_string());
                            self.close("renderer_error");
                        }
                    }
                }
            }
            Message::Second(sample) => self.report(event_loop, &sample),
            Message::Done(result) => {
                self.close("mixer_exit");
                match result {
                    Ok((after, in_use)) => println!(
                        "{}",
                        json!({"kind":"done","post_close_ticks":after,"in_use":in_use})
                    ),
                    Err(err) => self.result = Err(err.to_string()),
                }
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(out) = self.output.as_mut().filter(|o| o.window_id() == Some(id)) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => self.close("window_closed"),
            WindowEvent::Resized(size) => {
                if let Err(err) = out.resize(size) {
                    self.result = Err(err.to_string());
                    self.close("resize_error");
                }
            }
            _ => {}
        }
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        self.close("suspended");
    }
}

fn main() -> Result<(), String> {
    let opts = Options::parse()?;
    let event_loop = EventLoop::<Message>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let mut app = App {
        opts,
        proxy: event_loop.create_proxy(),
        output: None,
        worker: None,
        closed: Arc::new(AtomicBool::new(false)),
        timing: Timing::default(),
        result: Ok(()),
    };
    let run = event_loop.run_app(&mut app);
    app.closed.store(true, Ordering::Release);
    if let Some(worker) = app.worker {
        worker.join().map_err(|_| "mixer thread panicked")?;
    }
    run.map_err(|e| e.to_string())?;
    app.result
}
