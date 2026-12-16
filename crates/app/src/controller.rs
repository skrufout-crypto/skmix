use crate::{
    channels::Channels,
    monitor::Monitor,
    program::{Change, Program},
};
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use skmix_config::{save_atomic, AppConfig, InputChannelConfig};
use skmix_core::{
    AudioBusId, AudioInputId, ChannelId, ControlCommand, MediaError, OutputId, OutputStatus,
    TelemetrySnapshot,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// No credentials, frame payloads or native handles are logged.
pub struct Launch {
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
    channels: Channels,
    cfg: AppConfig,
    launched: skmix_config::ProjectConfig,
    options: Launch,
    save_at: Option<Instant>,
    monitor: Monitor,
    state: Arc<Mutex<Panel>>,
    errors: [bool; 7],
    #[cfg(feature = "gui")]
    discovery: Option<JoinHandle<()>>,
}

impl Session {
    fn start(
        cfg: AppConfig,
        options: Launch,
    ) -> Result<(Self, Port, Receiver<Request>), MediaError> {
        if !options.graphical && cfg.outputs.hdmi.enabled {
            return Err(MediaError::InvalidConfig(
                "HDMI requires a window session".into(),
            ));
        }
        #[cfg(not(feature = "ffmpeg"))]
        if OutputId::ALL.iter().any(|id| cfg.outputs.enabled(*id)) {
            return Err(MediaError::UnsupportedFormat);
        }
        let mut monitor = Monitor::open(options.metrics.as_deref())?;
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
        let (actions, requests) = bounded(128);
        let port = Port {
            state: state.clone(),
            quit: options.quit.clone(),
            actions,
            clock: program.commands.clone(),
            #[cfg(feature = "gui")]
            views: program.views.clone(),
        };
        monitor.start(&cfg, options.graphical);
        Ok((
            Self {
                program,
                #[cfg(feature = "ffmpeg")]
                broadcast,
                channels,
                launched: cfg.project.clone(),
                cfg,
                options,
                save_at: None,
                monitor,
                state,
                errors,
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
        while !self.options.quit.load(Ordering::Acquire) && !self.program.finished() {
            if let Ok(req) = rx.recv_timeout(Duration::from_millis(6)) {
                self.accept(req);
            }
            for req in rx.try_iter().take(16) {
                self.accept(req);
            }
            let ticks = self.publish(false);
            if target.is_some_and(|t| ticks >= t) {
                break;
            }
            if self.save_at.is_some_and(|t| t <= Instant::now()) {
                self.persist();
            }
        }
        // Drain commands issued immediately before closing the main window.
        self.options.quit.store(true, Ordering::Release);
        for req in rx.try_iter() {
            self.accept(req);
        }
        let started = Instant::now();
        let mut result = self.program.stop();
        result = result.and(self.channels.stop());
        #[cfg(feature = "ffmpeg")]
        {
            result = result.and(self.broadcast.stop());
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
        self.monitor.end(summary);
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
        Ok(summary)
    }

    fn publish(&mut self, final_sample: bool) -> u64 {
        let mut next = self.program.telemetry.snapshot();
        #[cfg(feature = "ffmpeg")]
        if self.broadcast.service(&mut next).is_err() {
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
        let ticks = next.clock.ticks;
        self.monitor.sample(&next, win, depth, final_sample);
        let mut state = self.state.lock();
        state.snapshot = next;
        state.depth = depth;
        ticks
    }

    fn persist(&mut self) -> bool {
        self.save_at = None;
        if let Some(path) = &self.options.session {
            if save_atomic(path, &self.cfg).is_err() {
                self.state.lock().notice = Some("Не удалось сохранить конфигурацию");
                tracing::error!("Session save failed");
                return false;
            }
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
                _ => "control",
            },
            Request::ApplyInput(..) => "input",
            Request::Apply(_) => "config",
            #[cfg(feature = "gui")]
            Request::Hdmi(_) => "hdmi",
            #[cfg(feature = "gui")]
            Request::Discover => "discovery",
            #[cfg(feature = "lab")]
            Request::RestartSrt => "restart_srt",
        };
        let res = self.handle(request);
        self.monitor.action(tag, now.elapsed(), res.is_ok());
        if let Ok(dirty) = res {
            if dirty {
                self.save_at = Some(Instant::now() + Duration::from_millis(220));
            }
        } else {
            let mut view = self.state.lock();
            view.notice =
                Some("Изменения отклонены. Проверьте настройки и доступность устройства.");
            view.restored = Some(Box::new(self.cfg.clone()));
            tracing::warn!(action = tag, "Control rejected");
        }
    }
    fn handle(&mut self, request: Request) -> Result<bool, MediaError> {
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
                self.apply(next)?;
                Ok(true)
            }
            Request::Apply(next) => {
                self.apply(*next)?;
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
            Request::Discover => {
                if self.discovery.as_ref().is_none_or(JoinHandle::is_finished) {
                    #[cfg(feature = "ndi")]
                    let _ = self.channels.runtimes.ndi();
                    self.discovery = Some(crate::window::discover(self.state.clone())?);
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

    fn replace(&mut self, id: ChannelId, channel: &InputChannelConfig) -> Result<(), MediaError> {
        let r = self.channels.start(id, channel)?;
        self.program
            .changes
            .send_timeout(Change::Input(id, r), Duration::from_millis(100))
            .map_err(|_| MediaError::QueueFull)
    }
    fn apply(&mut self, mut next: AppConfig) -> Result<(), MediaError> {
        // Only the explicit output buttons may change on-air state.
        for id in OutputId::ALL {
            set_enabled(&mut next, id, self.cfg.outputs.enabled(id));
        }
        next.validate()
            .map_err(|_| MediaError::InvalidConfig("invalid session".into()))?;
        let old = self.cfg.clone();
        let mut changed = Vec::new();
        let result = (|| {
            for id in ChannelId::ALL {
                let i = id.index();
                if next.inputs[i].source != old.inputs[i].source
                    || next.inputs[i].audio_channel_pair != old.inputs[i].audio_channel_pair
                {
                    changed.push(id);
                    self.replace(id, &next.inputs[i])?;
                }
            }
            #[cfg(feature = "ffmpeg")]
            {
                let mut live = next.clone();
                live.project = self.launched.clone();
                self.broadcast.configure(&live)?;
            }
            for cmd in audio_delta(&old, &next) {
                self.program
                    .commands
                    .send_timeout(cmd, Duration::from_millis(100))
                    .map_err(|_| MediaError::QueueFull)?;
            }
            Ok(())
        })();
        if result.is_err() {
            for id in changed {
                let _ = self.replace(id, &old.inputs[id.index()]);
            }
            return result;
        }
        self.state.lock().notice = Some(
            if self.launched != next.project
                || next.audio.external_device_name != old.audio.external_device_name
            {
                "Параметры проекта и устройство ввода вступят в силу при перезапуске"
            } else {
                "Настройки применены"
            },
        );
        self.cfg = next;
        Ok(())
    }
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
