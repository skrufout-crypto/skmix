//! Both surfaces are owned by this single winit event loop. Device and
//! network work is delegated to the controller via nonblocking commands.

#[cfg(windows)]
mod repaint;
mod surface;
pub(crate) use surface::Viewport;

use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Context, ViewportId};
use outputs::hdmi_out::{self, GpuHdmiOutput, HdmiMode};
use skmix_config::{AppConfig, HdmiOutputConfig};
use skmix_core::{ControlCommand, OutputId, OutputStatus};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

use crate::{console::Console, Action, Frame, Host, Script};
use surface::Surface;

const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 60);

enum Wake {
    Hdmi,
    #[cfg(windows)]
    Repaint,
}

/// Run on the main OS thread. The caller retains responsibility for
/// shutting down the controller on either success or failure.
///
/// # Errors
/// Returns platform or GPU initialization and fatal presentation failures.
pub fn run(config: AppConfig, host: impl Host + 'static) -> Result<(), String> {
    let events = EventLoop::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let now = Instant::now();
    let mut app = Application {
        host,
        proxy: events.create_proxy(),
        frame: Frame::new(&config),
        console: Console::new(config),
        main: None,
        hdmi: None,
        hdmi_error: false,
        error: None,
        #[cfg(not(windows))]
        deadline: now,
        #[cfg(windows)]
        repaint: repaint::Clock::start(events.create_proxy())?,
        sample: now,
        sample_count: 0,
    };
    events.run_app(&mut app).map_err(|e| e.to_string())?;
    app.error.map_or(Ok(()), Err)
}

struct MainWindow {
    window: Arc<Window>,
    state: egui_winit::State,
    surface: Option<Surface>,
    resize_at: Option<Instant>,
    #[cfg(windows)]
    sizing: bool,
}

impl MainWindow {
    #[allow(clippy::cast_possible_truncation)]
    fn create(events: &ActiveEventLoop) -> Result<Self, String> {
        let mut attributes = Window::default_attributes()
            .with_title("SKMIX · Эфир")
            .with_theme(Some(winit::window::Theme::Dark))
            .with_inner_size(PhysicalSize::new(1680, 940))
            .with_min_inner_size(PhysicalSize::new(960, 540))
            .with_maximized(true);
        // Never flash a laboratory window over an on-air primary display.
        if std::env::var_os("SKMIX_LAB_SECONDARY").as_deref() == Some(std::ffi::OsStr::new("1")) {
            let primary = events
                .primary_monitor()
                .ok_or("primary display unavailable")?;
            let monitor = events
                .available_monitors()
                .find(|m| *m != primary)
                .ok_or("secondary display unavailable")?;
            let origin = monitor.position();
            let size = monitor.size();
            if size.width < 1024 || size.height < 640 {
                return Err("secondary display too small".into());
            }
            attributes = attributes
                .with_maximized(false)
                .with_active(false)
                .with_inner_size(PhysicalSize::new(
                    1680.min(size.width - 64),
                    940.min(size.height - 100),
                ))
                .with_position(winit::dpi::PhysicalPosition::new(
                    origin.x + 24,
                    origin.y + 40,
                ));
        }
        let window = Arc::new(
            events
                .create_window(attributes)
                .map_err(|e| e.to_string())?,
        );
        let ctx = Context::default();
        Console::style(&ctx);
        surface::scale(&ctx, window.inner_size(), window.scale_factor());
        let state = egui_winit::State::new(
            ctx,
            ViewportId::ROOT,
            &*window,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        Ok(Self {
            window,
            state,
            surface: None,
            resize_at: None,
            #[cfg(windows)]
            sizing: false,
        })
    }

    fn draw(&mut self, console: &mut Console, frame: &Frame) -> Result<bool, String> {
        let Some(gpu) = frame.gpu.as_ref() else {
            return Ok(false);
        };
        // Keep presenting video during border drags. Only delay swapchain
        // recreation; each resize must not reset a timer that inhibits painting.
        let dragging = self
            .resize_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(90));
        // A pause between two very small movements can last seconds.
        // Wait for the outer event loop before rebuilding the swapchain.
        #[cfg(windows)]
        let dragging = self.sizing || dragging;
        if !dragging {
            self.resize_at = None;
        }
        if self.surface.as_ref().is_none_or(|s| !s.compatible(gpu)) {
            self.surface = Some(Surface::new(self.window.clone(), gpu)?);
            console.adapter_name = gpu.adapter.get_info().name;
            self.state
                .egui_ctx()
                .set_fonts(egui::FontDefinitions::default());
        }
        self.surface.as_mut().expect("created").draw(
            &self.window,
            &mut self.state,
            console,
            frame,
            gpu,
            dragging,
        )
    }

    fn key(&mut self, number: u8) {
        let key = match number {
            1 => egui::Key::Num1,
            2 => egui::Key::Num2,
            3 => egui::Key::Num3,
            4 => egui::Key::Num4,
            _ => return,
        };
        for pressed in [true, false] {
            self.state.egui_input_mut().events.push(egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
    }
}

struct Application<H> {
    host: H,
    proxy: EventLoopProxy<Wake>,
    frame: Frame,
    console: Console,
    main: Option<MainWindow>,
    hdmi: Option<(GpuHdmiOutput, HdmiOutputConfig)>,
    hdmi_error: bool,
    error: Option<String>,
    #[cfg(not(windows))]
    deadline: Instant,
    #[cfg(windows)]
    repaint: repaint::Clock,
    sample: Instant,
    sample_count: u32,
}

impl<H: Host> Application<H> {
    fn stop_hdmi(&mut self, failed: bool) {
        self.console.config.outputs.hdmi.enabled = false;
        self.hdmi_error = failed;
        self.frame.hdmi_active = false;
        if let Some((mut output, _)) = self.hdmi.take() {
            self.frame.hdmi_frames = output.stats().presented;
            output.stop();
        }
        self.host.send(Action::Hdmi(None));
        if failed {
            self.console
                .notify("HDMI недоступен. Проверьте монитор и аудиоустройство.".into());
        }
    }

    fn sync_hdmi(&mut self, events: &ActiveEventLoop) {
        let cfg = &self.console.config.outputs.hdmi;
        let Some(gpu) = self.frame.gpu.as_ref() else {
            return;
        };
        if !cfg.enabled {
            if self.hdmi.is_some() {
                self.stop_hdmi(false);
            }
            return;
        }
        if let Some((output, old)) = &self.hdmi {
            if old.monitor_index == cfg.monitor_index
                && old.audio_device_name == cfg.audio_device_name
            {
                output.write_telemetry(&mut self.frame.snapshot);
                self.frame.hdmi_frames = output.stats().presented;
                return;
            }
        }
        if let Some((mut previous, _)) = self.hdmi.take() {
            previous.stop();
            self.host.send(Action::Hdmi(None));
        }
        let proxy = self.proxy.clone();
        let create =
            hdmi_out::create_window(events, cfg, HdmiMode::Borderless).and_then(|window| {
                GpuHdmiOutput::new(window, gpu, cfg, move || {
                    let _ = proxy.send_event(Wake::Hdmi);
                })
            });
        if let Ok(output) = create {
            self.host.send(Action::Hdmi(Some(output.feed())));
            self.frame.hdmi_active = true;
            self.hdmi_error = false;
            self.hdmi = Some((output, cfg.clone()));
        } else {
            self.stop_hdmi(true);
        }
    }

    fn dispatch(&mut self) {
        for action in self.console.actions.drain(..) {
            match action {
                Action::Control(ControlCommand::StartOutput(OutputId::Hdmi)) => {
                    self.console.config.outputs.hdmi.enabled = true;
                }
                Action::Control(ControlCommand::StopOutput(OutputId::Hdmi)) => {
                    self.console.config.outputs.hdmi.enabled = false;
                }
                other => self.host.send(other),
            }
        }
    }

    fn rehearse(&mut self, command: Script) {
        let Some(main) = &mut self.main else {
            return;
        };
        match command {
            Script::Shortcuts(n) => main.key(n),
            Script::Route(id, bus) => self
                .console
                .control(ControlCommand::SetOutputAudioBus(id, bus)),
            Script::DeckLink(id, index) => {
                self.console.select_decklink(id, index, &self.frame.devices);
            }
            Script::Resize(w, h) => {
                main.window.set_maximized(false);
                let _ = main.window.request_inner_size(PhysicalSize::new(w, h));
            }
            Script::Minimized(value) => main.window.set_minimized(value),
            Script::Close => self.frame.close = true,
            Script::Settings(open) => self.console.settings(open),
            Script::Matrix(i) => self.console.matrix = (i < 5).then_some(i),
            Script::Gain(db) => self.console.control(ControlCommand::SetAudioGainDb(db)),
            Script::Mute(value) => self.console.control(ControlCommand::SetAudioMute(value)),
            Script::Hdmi(on) => self.console.config.outputs.hdmi.enabled = on,
            Script::ApplyInput(id, input) => self.console.rehearse_input(id, input),
        }
    }

    fn tick(&mut self, events: &ActiveEventLoop, now: Instant) {
        if self.main.is_none() {
            return;
        }
        self.host.poll(&mut self.frame);
        if let Some(config) = self.frame.restored.take() {
            self.console.config = *config;
        }
        if let Some(message) = self.frame.notice.take() {
            self.console.notify(message);
        }
        if let Some(command) = self.frame.script.take() {
            self.rehearse(command);
        }
        if self.frame.close {
            events.exit();
            return;
        }
        self.dispatch();
        self.sync_hdmi(events);
        if self.hdmi_error {
            self.frame.snapshot.outputs[OutputId::Hdmi.index()].0 =
                OutputStatus::Error("HDMI".into());
        }
        if let Some(main) = &self.main {
            self.frame.gui_minimized =
                main.window.is_minimized().unwrap_or(false) || main.window.inner_size().height == 0;
            if self.frame.gui_minimized {
                self.frame.cadence.pause();
            }
            if !self.frame.gui_minimized {
                main.window.request_redraw();
            }
        }
        let duration = now.saturating_duration_since(self.sample);
        if duration >= Duration::from_secs(1) {
            self.frame.gui_fps = f64::from(self.sample_count) / duration.as_secs_f64();
            self.sample_count = 0;
            self.sample = now;
            self.console.monitors = hdmi_out::monitors(events);
            if self
                .hdmi
                .as_ref()
                .is_some_and(|(output, _)| !output.monitor_connected(events))
            {
                self.stop_hdmi(true);
            }
        }
    }
}

impl<H: Host> ApplicationHandler<Wake> for Application<H> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.main.is_none() {
            self.console.monitors = hdmi_out::monitors(events);
            match MainWindow::create(events) {
                Ok(window) => self.main = Some(window),
                Err(message) => {
                    self.error = Some(message);
                    events.exit();
                }
            }
        }
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        self.main = None;
        if self.hdmi.is_some() {
            self.stop_hdmi(false);
        }
    }

    fn user_event(&mut self, events: &ActiveEventLoop, wake: Wake) {
        #[cfg(not(windows))]
        let _ = (events, wake);
        #[cfg(windows)]
        if matches!(wake, Wake::Repaint) {
            self.repaint.received();
            self.tick(events, Instant::now());
            return;
        }
        if self
            .hdmi
            .as_mut()
            .is_some_and(|(output, _)| output.present_latest().is_err())
        {
            self.stop_hdmi(true);
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some((output, _)) = &mut self.hdmi {
            if Some(id) == output.window_id() {
                match event {
                    WindowEvent::CloseRequested | WindowEvent::Destroyed => self.stop_hdmi(false),
                    WindowEvent::Resized(size) if output.resize(size).is_err() => {
                        self.stop_hdmi(true);
                    }
                    _ => {}
                }
                return;
            }
        }
        let Some(main) = &mut self.main else {
            return;
        };
        if main.window.id() != id {
            return;
        }
        let _ = main.state.on_window_event(&main.window, &event);
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => events.exit(),
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    main.resize_at = Some(Instant::now());
                    #[cfg(windows)]
                    {
                        main.sizing = true;
                    }
                    #[cfg(not(windows))]
                    main.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested if !self.frame.gui_minimized => {
                let resizing = main.resize_at.is_some();
                match main.draw(&mut self.console, &self.frame) {
                    Ok(true) => {
                        if self.frame.snapshot.clock.ticks > 0 {
                            self.frame.cadence.presented(Instant::now(), resizing);
                        }
                        self.sample_count += 1;
                        self.frame.gui_frames += 1;
                        self.dispatch();
                    }
                    Ok(false) => {}
                    Err(error) => {
                        self.error = Some(error);
                        events.exit();
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(windows)]
    fn about_to_wait(&mut self, _: &ActiveEventLoop) {
        if let Some(main) = &mut self.main {
            main.sizing = false;
        }
    }

    #[cfg(not(windows))]
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.deadline {
            self.deadline += PERIOD;
            if self.deadline <= now {
                self.deadline = now + PERIOD;
            }
            self.tick(events, now);
        }
        events.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(self.deadline));
    }
}
