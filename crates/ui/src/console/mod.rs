mod bitrate;
pub(crate) mod lab;
mod profiles;
mod settings;
mod sound;
mod video;
mod widgets;

use std::time::{Duration, Instant};

use egui::{vec2, CentralPanel, Context, Event, Key, Rect, Ui};
use outputs::hdmi_out::HdmiMonitor;
use skmix_config::{AppConfig, InputChannelConfig, OutputsConfig, StreamFpsMode};
use skmix_core::{ChannelId, ControlCommand, OutputId, OutputStatus};
use widgets::{
    cell, clock, edge, key, left, number, BACK, BLUE, BORDER, DIM, FACE, HEAD, INK, PANEL,
};

use crate::{diagnostics, replace_input, running, shortcut, Action, Frame, StopGuard};
use profiles::{active, set_enabled};
use settings::Settings;

pub(crate) struct Console {
    pub config: AppConfig,
    /// Connection parameters pinned at Start. The session can already
    /// describe the next connection while the previous one is on air.
    started: OutputsConfig,
    stream_mode: StreamFpsMode,
    pub monitors: Vec<HdmiMonitor>,
    pub adapter_name: String,
    pub actions: Vec<Action>,
    pub matrix: Option<usize>,
    settings: Option<Settings>,
    notice: Option<(String, Instant)>,
    live: Option<Instant>,
    stop: StopGuard,
    bitrate: bitrate::RateBar,
    #[cfg(feature = "lab")]
    pub(crate) rehearsal: Option<lab::Rehearsal>,
}

impl Console {
    pub fn new(config: AppConfig) -> Self {
        Self {
            started: config.outputs.clone(),
            stream_mode: config.encode.stream_fps_mode,
            config,
            monitors: Vec::new(),
            adapter_name: String::new(),
            actions: Vec::new(),
            matrix: None,
            settings: None,
            notice: None,
            live: None,
            stop: StopGuard::default(),
            bitrate: bitrate::RateBar::default(),
            #[cfg(feature = "lab")]
            rehearsal: lab::Rehearsal::requested(),
        }
    }

    pub fn style(ctx: &Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(INK);
        visuals.window_fill = PANEL;
        visuals.panel_fill = BACK;
        visuals.extreme_bg_color = BACK;
        visuals.faint_bg_color = HEAD;
        visuals.selection.bg_fill = egui::Color32::from_rgb(35, 91, 144);
        visuals.widgets.inactive.bg_fill = FACE;
        visuals.widgets.inactive.weak_bg_fill = FACE;
        visuals.window_stroke = egui::Stroke::new(1_f32, BORDER);
        visuals.hyperlink_color = BLUE;
        ctx.set_visuals(visuals);
        ctx.style_mut(|s| {
            s.spacing.item_spacing = vec2(8., 7.);
            s.spacing.interact_size = vec2(36., 29.);
            s.spacing.button_padding = vec2(10., 5.);
            s.spacing.combo_width = 154.;
            s.spacing.slider_width = 162.;
            s.text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(15.));
            s.text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(15.));
        });
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
    }

    pub fn notify(&mut self, message: String) {
        self.notice = Some((message, Instant::now()));
    }

    /// An acknowledgement can arrive while a different settings tab is open.
    /// Don't let Save resurrect a previous rate if that profile was untouched.
    pub fn restore(&mut self, config: AppConfig) {
        if let Some(editor) = &mut self.settings {
            let draft = &mut editor.draft.encode;
            if draft.stream == self.config.encode.stream {
                draft.stream.clone_from(&config.encode.stream);
            }
            if draft.recording_mode == self.config.encode.recording_mode {
                draft
                    .recording_mode
                    .clone_from(&config.encode.recording_mode);
            }
        }
        self.config = config;
    }

    pub fn settings(&mut self, open: bool) {
        self.stop.clear();
        self.matrix = None;
        self.settings = open.then(|| Settings::new(self.config.clone()));
        if open {
            self.actions.push(Action::Refresh);
        }
    }

    pub fn apply_input(&mut self, id: ChannelId, input: InputChannelConfig) {
        if let Err(errors) = replace_input(&mut self.config, id, input.clone()) {
            self.notify(errors[0].to_string());
            return;
        }
        if let Some(editor) = &mut self.settings {
            editor.draft.inputs[id.index()] = input.clone();
            editor.channel = id;
        }
        self.actions.push(Action::ApplyInput(id, input));
        self.notify(format!(
            "Канал {} · запрос на замену отправлен",
            id.get() + 1
        ));
    }

    pub fn control(&mut self, command: ControlCommand) {
        self.config.apply_audio_command(&command);
        if let Some(editor) = &mut self.settings {
            editor.draft.apply_audio_command(&command);
        }
        self.actions.push(Action::Control(command));
    }

    fn output(&mut self, id: OutputId, status: &OutputStatus) {
        let is_active = active(&self.config.outputs, id, status);
        let Some(command) = self.stop.click_active(id, is_active, Instant::now()) else {
            return;
        };
        let on = matches!(command, ControlCommand::StartOutput(_));
        let old = self.config.outputs.enabled(id);
        set_enabled(&mut self.config.outputs, id, on);
        if on {
            if let Some(error) = diagnostics(&self.config).into_iter().next() {
                set_enabled(&mut self.config.outputs, id, old);
                self.notify(error);
                return;
            }
            profiles::capture(&mut self.started, &self.config.outputs, id);
        }
        self.control(command);
    }

    fn keys(&mut self, ctx: &Context) {
        // Check focus before the editor can consume Enter and relinquish it.
        if self.settings.is_some() || self.matrix.is_some() || ctx.wants_keyboard_input() {
            return;
        }
        let cut = ctx.input(|input| {
            input.events.iter().rev().find_map(|event| {
                let Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = event
                else {
                    return None;
                };
                let n = match key {
                    Key::Num1 | Key::F1 => 1,
                    Key::Num2 | Key::F2 => 2,
                    Key::Num3 | Key::F3 => 3,
                    Key::Num4 | Key::F4 => 4,
                    _ => return None,
                };
                shortcut(n, false, *repeat, !modifiers.is_none())
            })
        });
        if let Some(channel) = cut {
            self.control(ControlCommand::Cut(channel));
        }
    }

    pub fn draw(&mut self, ctx: &Context, frame: &Frame) {
        if ctx.output(|o| o.num_completed_passes) == 0 {
            self.keys(ctx);
        }
        if frame.snapshot.outputs.iter().any(|(s, _)| running(s)) {
            self.live.get_or_insert_with(Instant::now);
        } else {
            self.live = None;
        }
        CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BACK))
            .show(ctx, |ui| {
                if self.settings.is_some() || self.matrix.is_some() {
                    ui.disable();
                }
                self.dashboard(ui, frame);
            });
        if self.settings.is_some() {
            self.editor(ctx, frame);
        }
        if let Some(id) = self.matrix {
            self.crosspoints(ctx, id);
        }
    }

    fn dashboard(&mut self, ui: &mut Ui, frame: &Frame) {
        let rect = ui.max_rect();
        let width = (rect.width() - 28.)
            .min((rect.height() - 400.) * 3.55 + 60.)
            .max(1640.);
        let x = rect.center().x - width / 2.;
        let header = cell(x, rect.top(), width, 48.);
        self.title(ui, frame, header);
        let height = ((width - 28.) * 9. / 32. + 53.).min(rect.height() - 372.);
        let video = cell(x, header.bottom(), width, height);
        self.monitors(ui, frame, video);
        let panel = cell(
            x,
            video.bottom() + 12.,
            width,
            (rect.bottom() - video.bottom() - 24.).min(392.),
        );
        let cut = cell(panel.left(), panel.top(), 196., panel.height());
        let outputs = cell(panel.right() - 478., panel.top(), 478., panel.height());
        let audio = cell(
            cut.right() + 10.,
            panel.top(),
            outputs.left() - cut.right() - 20.,
            panel.height(),
        );
        self.cuts(ui, frame, cut);
        self.sound(ui, frame, audio);
        self.outputs(ui, frame, outputs);
    }

    fn title(&mut self, ui: &Ui, frame: &Frame, rect: Rect) {
        let (x, y, right) = (rect.left(), rect.top(), rect.right());
        left(ui, cell(x, y, 36., 48.), "SK", 25., INK);
        left(ui, cell(x + 31., y, 61., 48.), "MIX", 25., BLUE);
        let bar = cell(x + 93., y + 13., 1., 22.);
        ui.painter().rect_filled(bar, 0, BORDER);
        let snap = &frame.snapshot;
        let stream = self.stream_mode.output_fps(snap.clock.fps).fps_num();
        let project = snap.clock.fps.fps_num();
        let details = "Program и поток H.264 · BT.709 · 48 кГц";
        let (mode, color, tooltip) = match self.stream_mode {
            StreamFpsMode::ProjectNative => (format!("1080p{project} / Native {stream}p"), DIM, details),
            StreamFpsMode::HalfRateDecimate => (format!("1080p{project} / Decimate {stream}p"), DIM, details),
            StreamFpsMode::HalfRateBlend => (
                format!("1080p{project} / Blend {stream}p · эксперимент"),
                widgets::AMBER,
                "Активен экспериментальный GPU Blend из старой сессии. В разделе «Кодирование и качество» выберите Native или Decimate, сохраните настройки и перезапустите SKMIX.",
            ),
        };
        let area = cell(x + 110., y, 264., 48.);
        left(ui, area, mode, 15., color);
        ui.interact(area, ui.id().with("stream-mode"), egui::Sense::hover())
            .on_hover_text(tooltip);
        if let Some((message, _)) = self
            .notice
            .as_ref()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(8))
        {
            let area = cell(x + 384., y + 7., rect.width() - 994., 34.);
            ui.painter().rect_filled(area, 4, HEAD);
            edge(ui, area, BORDER);
            left(ui, area.shrink2(vec2(10., 0.)), message, 14., INK);
            ui.interact(area, ui.id().with("notice"), egui::Sense::hover())
                .on_hover_text(message);
        }
        left(
            ui,
            cell(right - 598., y, 256., 48.),
            &self.adapter_name,
            14.,
            DIM,
        );
        let counts = format!(
            "H.264  {}     AAC  {}",
            snap.active_video_encoders, snap.active_aac_encoders
        );
        left(ui, cell(right - 340., y, 126., 48.), counts, 14., INK);
        number(
            ui,
            cell(right - 211., y, 92., 48.),
            format!("{:.1} UI", frame.gui_fps),
            14.,
            DIM,
        );
        let settings = key(
            ui,
            cell(right - 108., y + 8., 108., 32.),
            "settings",
            "Настройки",
            None,
        );
        lab::mark(&settings, "settings");
        if settings.clicked() {
            self.settings(true);
        }
    }

    fn timer(&self) -> String {
        clock(self.live.map_or(0, |t| t.elapsed().as_secs()))
    }
}
