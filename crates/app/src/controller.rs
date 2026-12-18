use crate::{
    channels::Channels,
    monitor::Monitor,
    program::{Change, Program},
};
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use skmix_config::{save_atomic, AppConfig, InputChannelConfig, InputSourceConfig};
use skmix_core::{
    AudioBusId, AudioInputId, ChannelId, ControlCommand, InputReceiver, InputStatus, MediaError,
    OutputId, OutputStatus, TelemetrySnapshot,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(feature = "ffmpeg")]
mod bitrate;
mod qualification;

const SDI_LOCKED: &str = "Сначала остановите выход SDI, затем измените его настройки.";
const ROLLBACK_FAILED: &str =
    "Не удалось полностью восстановить настройки. Проверьте источники и шины.";

#[cfg(test)]
#[path = "controller_tests.rs"]
mod tests;

/// No credentials, frame payloads or native handles are logged.
pub struct Launch {
    /// Explicit local validation run. Never inferred from a loaded profile.
    pub qualify_local: bool,
    pub backend: mixer::BackendChoice,
    pub session: Option<PathBuf>,
    pub metrics: Option<PathBuf>,
    pub seconds: Option<u64>,
    pub quit: Arc<AtomicBool>,
    pub graphical: bool,
}
impl Default for Launch {
    fn default() -> Self {
        Self {
            qualify_local: false,
            backend: mixer::BackendChoice::Auto,
            session: None,
            metrics: None,
            seconds: None,
            quit: Arc::default(),
            graphical: false,
        }
    }
}
pub enum Request {
    Control(ControlCommand),
    ApplyInput(ChannelId, InputChannelConfig),
    Apply(Box<AppConfig>),
    #[cfg(feature = "gui")]
    Discover,
    #[cfg(feature = "gui")]
    Rescan,
    /// Ordered behind accepted edits, including those still in the queue.
    #[cfg(feature = "gui")]
    Restore,
    #[cfg(feature = "lab")]
    RestartSrt,
    #[cfg(feature = "gui")]
    Hdmi(Option<outputs::hdmi_out::HdmiFeed>),
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Shutdown {
    pub ticks: u64,
    pub in_use: usize,
    pub failures: u64,
    pub stop_us: u128,
}
#[derive(Default, Clone, Copy)]
pub(crate) struct WindowStats {
    pub max_gap_us: u64,
    pub resize_max_us: u64,
    pub resize_intervals: u64,
    pub resize_over_25ms: u64,
    pub frames: u64,
    pub fps: f64,
    pub minimized: bool,
    pub hdmi: bool,
    pub presents: u64,
}
pub(crate) struct Panel {
    pub snapshot: TelemetrySnapshot,
    pub depth: u32,
    pub window: WindowStats,
    pub notice: Option<&'static str>,
    pub restored: Option<Box<AppConfig>>,
    #[cfg(feature = "gui")]
    pub devices: Option<ui::Devices>,
}

#[derive(Clone)]
pub(crate) struct Port {
    pub state: Arc<Mutex<Panel>>,
    pub quit: Arc<AtomicBool>,
    #[cfg(feature = "gui")]
    pub views: crate::program::Views,
    actions: Sender<Request>,
    clock: Sender<ControlCommand>,
}
impl Port {
    pub fn send(&self, req: Request) -> Result<(), MediaError> {
        if self.quit.load(Ordering::Acquire) {
            return Err(MediaError::Disconnected);
        }
        // Cut must never queue behind connection setup, a disk sync or device stop.
        if let Request::Control(cmd @ ControlCommand::Cut(_)) = req {
            return self.clock.try_send(cmd).map_err(|_| MediaError::QueueFull);
        }
        self.actions
            .try_send(req)
            .map_err(|_| MediaError::QueueFull)
    }
}

pub struct AppController {
    pub(crate) port: Port,
    worker: Option<JoinHandle<Result<Shutdown, MediaError>>>,
}

impl AppController {
    /// Start all media workers before entering the window loop.
    /// # Errors
    /// Invalid profiles or unavailable required resources fail startup.
    pub fn start(config: AppConfig, options: Launch) -> Result<Self, MediaError> {
        config
            .validate()
            .map_err(|_| MediaError::InvalidConfig("session validation failed".into()))?;
        let (ready, rx) = bounded(1);
        let worker = thread::Builder::new()
            .name("skmix-control".into())
            .spawn(move || {
                let quit = options.quit.clone();
                let result =
                    Session::start(config, options).and_then(|(mut session, port, requests)| {
                        let _ = ready.send(port);
                        session.run(&requests)
                    });
                quit.store(true, Ordering::Release);
                result
            })?;
        match rx.recv() {
            Ok(port) => Ok(Self {
                port,
                worker: Some(worker),
            }),
            Err(_) => Err(worker
                .join()
                .ok()
                .and_then(Result::err)
                .unwrap_or(MediaError::Disconnected)),
        }
    }
    /// # Errors
    /// Feedback is bounded, caller must retry if the control queue is full.
    pub fn send(&self, req: Request) -> Result<(), MediaError> {
        self.port.send(req)
    }
    #[must_use]
    pub fn snapshot(&self) -> Option<TelemetrySnapshot> {
        self.port.state.try_lock().map(|s| s.snapshot.clone())
    }
    pub fn request_stop(&self) {
        self.port.quit.store(true, Ordering::Release);
    }
    /// # Errors
    /// Returns any runtime, finalization or pool leak failure.
    pub fn wait(mut self) -> Result<Shutdown, MediaError> {
        self.join()
    }
    fn join(&mut self) -> Result<Shutdown, MediaError> {
        self.worker
            .take()
            .ok_or(MediaError::Disconnected)?
            .join()
            .map_err(|_| MediaError::Fatal("control thread failed".into()))?
    }
}
impl Drop for AppController {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.request_stop();
            let _ = self.join();
        }
    }
}

struct Session {
    program: Program,
    #[cfg(feature = "ffmpeg")]
    broadcast: outputs::live::Broadcast,
    #[cfg(feature = "ffmpeg")]
    rates: [Option<bitrate::Pending>; 2],
    channels: Channels,
    cfg: AppConfig,
    launched: skmix_config::ProjectConfig,
    stream_mode: skmix_config::StreamFpsMode,
    dither: [skmix_config::DitherMode; 2],
    options: Launch,
    save_at: Option<Instant>,
    monitor: Monitor,
    state: Arc<Mutex<Panel>>,
    errors: [bool; 7],
    headless_error: bool,
    #[cfg(feature = "gui")]
    discovery: Option<JoinHandle<()>>,
}

impl Session {
    fn start(
        cfg: AppConfig,
        options: Launch,
    ) -> Result<(Self, Port, Receiver<Request>), MediaError> {
        if options.qualify_local {
            qualification::validate(&cfg, &options)?;
        }
        if !options.graphical && cfg.outputs.hdmi.enabled {
            return Err(MediaError::InvalidConfig(
                "HDMI requires a window session".into(),
            ));
        }
        #[cfg(not(feature = "ffmpeg"))]
        if OutputId::ALL.iter().any(|id| cfg.outputs.enabled(*id)) {
            return Err(MediaError::UnsupportedFormat);
        }
        let monitor = Monitor::open(&options)?;
        let (mut channels, receivers) = Channels::open(&cfg)?;
        #[cfg(feature = "ffmpeg")]
        let (mut broadcast, sink) = outputs::live::Broadcast::new(&cfg)?;
        let mut errors = [false; 7];
        for id in OutputId::ALL
            .into_iter()
            .take(6)
            .filter(|id| cfg.outputs.enabled(*id))
        {
            let result = prepare(&mut channels, id);
            #[cfg(feature = "ffmpeg")]
            let result = result.and_then(|()| broadcast.start(id));
            if let Err(e) = result {
                tracing::error!(?id, "Output startup failed");
                if !options.graphical {
                    return Err(e);
                }
                errors[id.index()] = true;
            }
        }
        #[cfg(feature = "ffmpeg")]
        {
            // Leave room for a cold driver submission of up to half a second at 60p.
            let stats = broadcast.encoders();
            if [stats.stream.backend, stats.record.backend]
                .contains(&Some(skmix_config::VideoBackend::Qsv))
            {
                channels.pools.program.nv12 =
                    skmix_core::FramePool::new("program-nv12", 32, mixer::NV12_BYTES);
            }
        }
        let program = Program::spawn(
            &cfg,
            options.backend,
            receivers,
            &channels.pools,
            options.seconds,
            #[cfg(feature = "ffmpeg")]
            sink,
        )?;
        let state = Arc::new(Mutex::new(Panel {
            snapshot: program.telemetry.snapshot(),
            depth: 0,
            window: WindowStats::default(),
            notice: None,
            restored: None,
            #[cfg(feature = "gui")]
            devices: None,
        }));
        #[cfg(all(windows, feature = "mem-diag", feature = "gui"))]
        monitor.attach(&program.views);
        let (actions, requests) = bounded(128);
        let port = Port {
            state: state.clone(),
            quit: options.quit.clone(),
            actions,
            clock: program.commands.clone(),
            #[cfg(feature = "gui")]
            views: program.views.clone(),
        };

        Ok((
            Self {
                program,
                #[cfg(feature = "ffmpeg")]
                broadcast,
                #[cfg(feature = "ffmpeg")]
                rates: [None, None],
                channels,
                launched: cfg.project.clone(),
                stream_mode: cfg.encode.stream_fps_mode,
                dither: [cfg.encode.stream_dither, cfg.encode.record_dither],
                cfg,
                options,
                save_at: None,
                monitor,
                state,
                errors,
                headless_error: false,
                #[cfg(feature = "gui")]
                discovery: None,
            },
            port,
            requests,
        ))
    }
    fn run(&mut self, rx: &Receiver<Request>) -> Result<Shutdown, MediaError> {
        let fps = u64::from(self.launched.fps.fps_num());
        let target = self.options.seconds.map(|s| s.saturating_mul(fps));
        let mut exercise = self
            .options
            .qualify_local
            .then(|| qualification::Plan::new(fps, self.options.seconds.unwrap_or_default()));
        let mut execution = skmix_platform::Execution::default();
        let startup = Instant::now();
        let mut started = false;
        #[cfg(feature = "lab")]
        let rate_test = !self.options.graphical
            && std::env::var_os("SKMIX_LAB_BITRATE").as_deref() == Some(std::ffi::OsStr::new("1"));
        #[cfg(feature = "lab")]
        let mut steps = [(20, 6000, 4000), (40, 4000, 7000), (60, 7000, 8000)]
            .into_iter()
            .filter(|_| rate_test)
            .peekable();
        while !self.options.quit.load(Ordering::Acquire) && !self.program.finished() {
            if let Ok(req) = rx.recv_timeout(Duration::from_millis(6)) {
                self.accept(req);
            }
            for req in rx.try_iter().take(16) {
                self.accept(req);
            }
            if !started {
                let ready = !self.options.graphical || self.state.lock().window.frames >= 12;
                // A minimized or occluded window cannot hold the media clock indefinitely.
                if !ready && startup.elapsed() < Duration::from_secs(3) {
                    continue;
                }
                if !ready {
                    tracing::warn!("Window preroll timed out");
                }
                #[cfg(feature = "ffmpeg")]
                self.broadcast.preroll()?;
                self.monitor.start(&self.cfg, self.options.graphical);
                started = self.program.start_clock();
            }
            let ticks = self.publish(false);
            if let Some(plan) = &mut exercise {
                if let Some(action) = plan.next(ticks) {
                    #[cfg(all(windows, feature = "mem-diag"))]
                    self.monitor.command(ticks, &action);
                    tracing::info!(ticks, ?action, "Local qualification");
                    self.accept(Request::Control(action));
                }
            }
            #[cfg(feature = "lab")]
            if let Some((_, rate, record)) = steps.next_if(|(at, _, _)| ticks >= at * fps) {
                self.accept(Request::Control(ControlCommand::SetStreamBitrateKbps(rate)));
                if std::env::var_os("SKMIX_LAB_INDEPENDENT").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
                {
                    self.accept(Request::Control(ControlCommand::SetRecordBitrateKbps(
                        record,
                    )));
                }
            }
            execution.set_live(self.state.lock().snapshot.outputs.iter().any(|(s, _)| {
                matches!(
                    s,
                    OutputStatus::Starting
                        | OutputStatus::Running
                        | OutputStatus::Reconnecting { .. }
                )
            }));
            if target.is_some_and(|t| ticks >= t) {
                self.monitor.last_sample();
                break;
            }
            if self.save_at.is_some_and(|t| t <= Instant::now()) {
                self.persist();
            }
        }
        self.shutdown(rx)
    }

    fn shutdown(&mut self, rx: &Receiver<Request>) -> Result<Shutdown, MediaError> {
        // Drain commands issued immediately before closing the main window.
        self.options.quit.store(true, Ordering::Release);
        for req in rx.try_iter() {
            self.accept(req);
        }
        let started = Instant::now();
        let mut result = shutdown_step("program.stop", || self.program.stop());
        result = result.and(shutdown_step("channels.stop", || self.channels.stop()));
        #[cfg(feature = "ffmpeg")]
        {
            result = result.and(shutdown_step("broadcast.stop", || self.broadcast.stop()));
        }
        let ticks = self.publish(true);
        let (in_use, failures) = self.channels.pools.counts();
        let summary = Shutdown {
            ticks,
            in_use,
            failures,
            stop_us: started.elapsed().as_micros(),
        };
        if self.save_at.is_some() && !self.persist() {
            result = result.and(Err(MediaError::Fatal("session save failed".into())));
        }
        result = result.and(shutdown_step("monitor.end", || self.monitor.end(summary)));
        #[cfg(feature = "gui")]
        if let Some(worker) = self.discovery.take() {
            let _ = worker.join();
        }
        result?;
        if in_use != 0 {
            return Err(MediaError::Fatal(
                "retained frame leases after shutdown".into(),
            ));
        }
        if self.headless_error {
            return Err(MediaError::Fatal(
                "output failed during headless session".into(),
            ));
        }
        Ok(summary)
    }

    fn publish(&mut self, final_sample: bool) -> u64 {
        let mut next = self.program.telemetry.snapshot();
        #[cfg(feature = "ffmpeg")]
        let service_failed = self.broadcast.service(&mut next).is_err();
        #[cfg(not(feature = "ffmpeg"))]
        let service_failed = false;
        #[cfg(feature = "ffmpeg")]
        self.settle_rates(&next);
        if service_failed {
            self.state.lock().notice = Some("Ошибка выхода. Проверьте подключение.");
        }
        #[cfg(all(feature = "ffmpeg", any(feature = "decklink", feature = "aja-ntv2")))]
        let depth = self.broadcast.sdi().buffered_video;
        #[cfg(not(all(feature = "ffmpeg", any(feature = "decklink", feature = "aja-ntv2"))))]
        let depth = 0;
        for (i, p) in self.channels.pools.sources.iter().enumerate() {
            next.pools.inputs[i] = p.video.stats();
        }
        for (e, out) in self.errors.iter().zip(&mut next.outputs) {
            if *e {
                out.0 = OutputStatus::Error("Unavailable".into());
            }
        }
        let win = self.state.lock().window;
        if win.hdmi {
            next.outputs[OutputId::Hdmi.index()].0 = OutputStatus::Running;
        }
        if !self.options.graphical {
            let failed_before = self.headless_error;
            self.headless_error |= output_failure(&self.cfg, &next, service_failed);
            // A rejected Publish may reconnect right up to teardown. A clean
            // worker cancellation is not a successful headless transmission.
            #[cfg(feature = "ffmpeg")]
            if final_sample {
                for id in [OutputId::Rtmp1, OutputId::Rtmp2] {
                    if self.cfg.outputs.enabled(id) && next.outputs[id.index()].1.packets_sent == 0
                    {
                        self.headless_error = true;
                        tracing::warn!(output = ?id, "no RTMP packets sent before shutdown");
                    }
                }
            }
            if self.headless_error && !failed_before {
                tracing::warn!(
                    ticks = next.clock.ticks,
                    service_failed,
                    final_sample,
                    "headless output failure latched"
                );
            }
        }
        let ticks = next.clock.ticks;
        self.monitor.sample(
            &next,
            win,
            depth,
            final_sample,
            self.channels.pools.counts(),
        );
        let mut state = self.state.lock();
        state.snapshot = next;
        state.depth = depth;
        ticks
    }

    fn persist(&mut self) -> bool {
        if !persist_session(
            &self.cfg,
            self.options.session.as_deref(),
            &mut self.save_at,
        ) {
            self.state.lock().notice = Some("Не удалось сохранить конфигурацию. Повтор через 1 с.");
            tracing::error!("Session save failed");
            return false;
        }
        true
    }

    fn accept(&mut self, request: Request) {
        let now = Instant::now();
        let tag = match &request {
            Request::Control(c) => match c {
                ControlCommand::StartOutput(_) => "start",
                ControlCommand::StopOutput(_) => "stop",
                ControlCommand::SetOutputAudioBus(..) => "route",
                ControlCommand::SetStreamBitrateKbps(_) => "stream_bitrate",
                ControlCommand::SetRecordBitrateKbps(_) => "record_bitrate",
                _ => "control",
            },
            Request::ApplyInput(..) => "input",
            Request::Apply(_) => "config",
            #[cfg(feature = "gui")]
            Request::Hdmi(_) => "hdmi",
            #[cfg(feature = "gui")]
            Request::Discover | Request::Rescan => "discovery",
            #[cfg(feature = "gui")]
            Request::Restore => "restore",
            #[cfg(feature = "lab")]
            Request::RestartSrt => "restart_srt",
        };
        let res = self.handle(request);
        self.monitor.action(tag, now.elapsed(), res.is_ok());
        match res {
            Ok(true) => {
                self.save_at = Some(Instant::now() + Duration::from_millis(220));
                // A later accepted edit must not be overwritten by an older
                // rollback that is still waiting for the GUI to poll.
                if let Some(pending) = self.state.lock().restored.as_deref_mut() {
                    pending.clone_from(&self.cfg);
                }
            }
            Ok(false) => {}
            Err(error) => {
                self.restore_ui(match &error {
                    MediaError::InvalidConfig(reason) if reason == SDI_LOCKED => SDI_LOCKED,
                    MediaError::Fatal(reason) if reason == ROLLBACK_FAILED => ROLLBACK_FAILED,
                    _ => "Изменения отклонены. Проверьте настройки и доступность устройства.",
                });
                tracing::warn!(action = tag, "Control rejected");
            }
        }
    }
    fn restore_ui(&self, message: &'static str) {
        let mut view = self.state.lock();
        view.notice = Some(message);
        view.restored = Some(Box::new(self.cfg.clone()));
    }

    fn handle(&mut self, request: Request) -> Result<bool, MediaError> {
        if self.options.qualify_local
            && matches!(
                request,
                Request::ApplyInput(..)
                    | Request::Apply(_)
                    | Request::Control(ControlCommand::StartOutput(_))
            )
        {
            return Err(MediaError::InvalidConfig(
                "Local qualification locks input and output routes".into(),
            ));
        }
        match request {
            #[cfg(feature = "lab")]
            Request::RestartSrt => {
                self.control(&ControlCommand::StopOutput(OutputId::Srt))?;
                self.control(&ControlCommand::StartOutput(OutputId::Srt))
            }
            Request::Control(c) => self.control(&c),
            Request::ApplyInput(id, input) => {
                let mut next = self.cfg.clone();
                next.inputs[id.index()] = input;
                self.apply(next, Some(id))?;
                Ok(true)
            }
            Request::Apply(next) => {
                self.apply(*next, None)?;
                Ok(true)
            }
            #[cfg(feature = "gui")]
            Request::Hdmi(feed) => {
                let enabled = feed.is_some();
                self.program
                    .changes
                    .try_send(Change::Hdmi(feed))
                    .map_err(|_| MediaError::QueueFull)?;
                self.cfg.outputs.hdmi.enabled = enabled;
                Ok(true)
            }
            #[cfg(feature = "gui")]
            Request::Restore => {
                self.restore_ui("Очередь занята. Изменение не применено. Повторите действие.");
                Ok(false)
            }
            #[cfg(feature = "gui")]
            Request::Discover | Request::Rescan => {
                if self.discovery.as_ref().is_none_or(JoinHandle::is_finished) {
                    #[cfg(feature = "ndi")]
                    let _ = self.channels.runtimes.ndi();
                    self.discovery = Some(crate::window::discover(
                        self.state.clone(),
                        matches!(request, Request::Rescan),
                    )?);
                }
                Ok(false)
            }
        }
    }

    fn control(&mut self, c: &ControlCommand) -> Result<bool, MediaError> {
        match *c {
            ControlCommand::StartOutput(id) | ControlCommand::StopOutput(id) => {
                let start = matches!(c, ControlCommand::StartOutput(_));
                let mut next = self.cfg.clone();
                set_enabled(&mut next, id, start);
                if start {
                    next.validate()
                        .map_err(|_| MediaError::InvalidConfig("invalid output".into()))?;
                    prepare(&mut self.channels, id)?;
                }
                let result = self.output(c);
                self.errors[id.index()] = result.is_err();
                result?;
                self.cfg = next;
                return Ok(true);
            }
            #[cfg(feature = "ffmpeg")]
            ControlCommand::SetStreamBitrateKbps(rate) => return self.change_bitrate(0, rate),
            #[cfg(feature = "ffmpeg")]
            ControlCommand::SetRecordBitrateKbps(rate) => return self.change_bitrate(1, rate),
            #[cfg(not(feature = "ffmpeg"))]
            ControlCommand::SetStreamBitrateKbps(_) | ControlCommand::SetRecordBitrateKbps(_) => {
                return Err(MediaError::UnsupportedFormat)
            }
            ControlCommand::SetOutputAudioBus(..) | ControlCommand::RequestEncoderKeyframe => {
                self.output(c)?;
            }
            _ => self
                .program
                .commands
                .try_send(c.clone())
                .map_err(|_| MediaError::QueueFull)?,
        }
        self.cfg.apply_audio_command(c);
        Ok(!matches!(
            c,
            ControlCommand::Cut(_)
                | ControlCommand::ResetBusIntegratedLufs(_)
                | ControlCommand::RequestEncoderKeyframe
        ))
    }
    #[cfg(feature = "ffmpeg")]
    fn output(&mut self, c: &ControlCommand) -> Result<(), MediaError> {
        self.broadcast.command(c)
    }
    #[cfg(not(feature = "ffmpeg"))]
    fn output(&self, _: &ControlCommand) -> Result<(), MediaError> {
        if self.program.finished() {
            Err(MediaError::Disconnected)
        } else {
            Err(MediaError::UnsupportedFormat)
        }
    }

    fn publish_input(&self, id: ChannelId, input: InputReceiver) -> Result<(), MediaError> {
        self.program
            .changes
            .send_timeout(Change::Input(id, input), Duration::from_millis(100))
            .map_err(|_| MediaError::QueueFull)
    }

    #[cfg(feature = "ffmpeg")]
    fn configure_live(&mut self, config: &AppConfig) -> Result<(), MediaError> {
        let mut live = config.clone();
        live.project.clone_from(&self.launched);
        // The mixer and encoders must agree on the same pair phase throughout
        // this session, including output restarts after a saved profile edit.
        live.encode.stream_fps_mode = self.stream_mode;
        [live.encode.stream_dither, live.encode.record_dither] = self.dither;
        self.broadcast.configure(&live)
    }

    fn apply(&mut self, mut next: AppConfig, manual: Option<ChannelId>) -> Result<(), MediaError> {
        validate_draft(&self.cfg, &mut next)?;
        #[cfg(feature = "ffmpeg")]
        let rates = self.rates_from_form(&mut next);
        let old = self.cfg.clone();
        let commands = audio_delta(&old, &next);
        check_space(&self.program.commands, commands.len())?;
        let mut prepared = Vec::new();
        for id in ChannelId::ALL {
            let i = id.index();
            let retry = manual == Some(id)
                && (!self.channels.attached(id)
                    || inactive(&self.program.telemetry.snapshot(), id));
            if needs_start(&old.inputs[i], &next.inputs[i], retry) {
                prepared.push(self.channels.prepare_input(id, &next.inputs[i])?);
            }
        }
        check_space(&self.program.changes, prepared.len())?;
        #[cfg(feature = "ffmpeg")]
        let configure = old.encode != next.encode
            || old.outputs != next.outputs
            || old.audio.aac_bitrate_kbps != next.audio.aac_bitrate_kbps;
        let mut changed = Vec::new();
        let result = (|| {
            #[cfg(feature = "ffmpeg")]
            if configure {
                self.configure_live(&next)?;
            }
            for input in prepared {
                let id = input.id;
                changed.push((id, self.channels.attached(id)));
                let rx = self.channels.activate(input)?;
                self.publish_input(id, rx)?;
            }
            queue_audio(&self.program.commands, &old, &next, commands)?;
            #[cfg(feature = "ffmpeg")]
            self.queue_form_rates(rates)?;
            Ok(())
        })();
        if let Err(error) = result {
            let mut failed = false;
            #[cfg(feature = "ffmpeg")]
            if configure {
                failed |= self.configure_live(&old).is_err();
            }
            for (id, attached) in changed.into_iter().rev() {
                failed |= self
                    .channels
                    .restore(id, &old.inputs[id.index()], attached)
                    .and_then(|input| self.publish_input(id, input))
                    .is_err();
            }
            return Err(if failed {
                MediaError::Fatal(ROLLBACK_FAILED.into())
            } else {
                error
            });
        }
        self.state.lock().notice = Some(
            if self.launched != next.project
                || self.stream_mode != next.encode.stream_fps_mode
                || self.dither != [next.encode.stream_dither, next.encode.record_dither]
                || next.audio.external_device_name != old.audio.external_device_name
            {
                "Проект, частота эфира, дизеринг и устройство ввода изменятся после перезапуска"
            } else {
                "Настройки применены"
            },
        );
        self.cfg = next;
        Ok(())
    }
}

fn validate_draft(current: &AppConfig, next: &mut AppConfig) -> Result<(), MediaError> {
    // Saving a form cannot stop an output or release an active SDI port.
    if current.outputs.sdi.enabled && current.outputs.sdi.target != next.outputs.sdi.target {
        return Err(MediaError::InvalidConfig(SDI_LOCKED.into()));
    }
    for id in OutputId::ALL {
        set_enabled(next, id, current.outputs.enabled(id));
    }
    next.validate()
        .map_err(|_| MediaError::InvalidConfig("invalid session".into()))
}

fn persist_session(cfg: &AppConfig, path: Option<&Path>, due: &mut Option<Instant>) -> bool {
    let failed = path.is_some_and(|p| save_atomic(p, cfg).is_err());
    *due = failed.then(|| Instant::now() + Duration::from_secs(1));
    !failed
}

fn shutdown_step(
    component: &'static str,
    action: impl FnOnce() -> Result<(), MediaError>,
) -> Result<(), MediaError> {
    let start = Instant::now();
    let result = action();
    tracing::info!(
        component,
        elapsed_us = start.elapsed().as_micros(),
        ok = result.is_ok(),
        timed_out = matches!(&result, Err(MediaError::Timeout)),
        "shutdown step"
    );
    result
}

fn output_failure(cfg: &AppConfig, snapshot: &TelemetrySnapshot, service_failed: bool) -> bool {
    service_failed
        || OutputId::ALL.into_iter().any(|id| {
            cfg.outputs.enabled(id)
                && matches!(snapshot.outputs[id.index()].0, OutputStatus::Error(_))
        })
}

fn inactive(snapshot: &TelemetrySnapshot, id: ChannelId) -> bool {
    snapshot.mixer.slates[id.index()]
        || !matches!(snapshot.inputs[id.index()].0, InputStatus::Active { .. })
}

fn needs_start(old: &InputChannelConfig, next: &InputChannelConfig, retry: bool) -> bool {
    old.source != next.source
        || old.audio_channel_pair != next.audio_channel_pair
        || (retry && old == next && !matches!(next.source, InputSourceConfig::Disabled))
}

fn check_space<T>(queue: &Sender<T>, count: usize) -> Result<(), MediaError> {
    if queue
        .capacity()
        .is_some_and(|n| n.saturating_sub(queue.len()) < count)
    {
        return Err(MediaError::QueueFull);
    }
    Ok(())
}

fn queue_audio(
    queue: &Sender<ControlCommand>,
    old: &AppConfig,
    next: &AppConfig,
    commands: Vec<ControlCommand>,
) -> Result<(), MediaError> {
    // Cut shares this queue and can make a previously sufficient capacity
    // check stale. Compensate only the prefix accepted by the audio path.
    check_space(queue, commands.len())?;
    let timeout = Duration::from_millis(100);
    let deadline = Instant::now() + timeout;
    for (sent, cmd) in commands.into_iter().enumerate() {
        if queue.send_deadline(cmd, deadline).is_err() {
            let until = Instant::now() + timeout;
            for undo in audio_delta(next, old).into_iter().take(sent) {
                queue
                    .send_deadline(undo, until)
                    .map_err(|_| MediaError::Fatal(ROLLBACK_FAILED.into()))?;
            }
            return Err(MediaError::QueueFull);
        }
    }
    Ok(())
}

fn set_enabled(cfg: &mut AppConfig, id: OutputId, on: bool) {
    let out = &mut cfg.outputs;
    match id {
        OutputId::Rtmp1 => out.rtmp[0].enabled = on,
        OutputId::Rtmp2 => out.rtmp[1].enabled = on,
        OutputId::Recorder => out.recording.enabled = on,
        OutputId::Srt => out.srt.enabled = on,
        OutputId::Ndi => out.ndi.enabled = on,
        OutputId::Sdi => out.sdi.enabled = on,
        OutputId::Hdmi => out.hdmi.enabled = on,
    }
}
#[cfg_attr(
    not(any(feature = "srt", feature = "ndi")),
    allow(clippy::unnecessary_wraps)
)]
fn prepare(channels: &mut Channels, id: OutputId) -> Result<(), MediaError> {
    #[cfg(not(any(feature = "srt", feature = "ndi")))]
    let _ = channels;
    match id {
        #[cfg(feature = "ndi")]
        OutputId::Ndi => channels.runtimes.ndi(),
        #[cfg(feature = "srt")]
        OutputId::Srt => channels.runtimes.srt(),
        _ => Ok(()),
    }
}
fn audio_delta(old: &AppConfig, next: &AppConfig) -> Vec<ControlCommand> {
    let mut list = Vec::new();
    for id in AudioInputId::ALL {
        let a = old.audio.inputs[id.index()];
        let b = next.audio.inputs[id.index()];
        if a.channel_matrix != b.channel_matrix {
            list.push(ControlCommand::SetInputChannelMatrix(id, b.channel_matrix));
        }
        if a.afv != b.afv {
            list.push(ControlCommand::SetInputAfv(id, b.afv));
        }
        if a.muted != b.muted {
            list.push(ControlCommand::SetInputMute(id, b.muted));
        }
        if a.gain_db.to_bits() != b.gain_db.to_bits() {
            list.push(ControlCommand::SetInputGainDb(id, b.gain_db));
        }
        for bus in AudioBusId::ALL {
            let i = bus.index();
            if a.sends()[i] != b.sends()[i] {
                list.push(ControlCommand::SetInputBusSend(id, bus, b.sends()[i]));
            }
        }
    }
    for id in AudioBusId::ALL {
        let a = old.audio.buses[id.index()];
        let b = next.audio.buses[id.index()];
        if a.muted != b.muted {
            list.push(ControlCommand::SetBusMute(id, b.muted));
        }
        if a.gain_db.to_bits() != b.gain_db.to_bits() {
            list.push(ControlCommand::SetBusGainDb(id, b.gain_db));
        }
    }
    list
}
