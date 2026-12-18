//! Staged config edits. Only validated edits can leave the window thread.
mod devices;
mod outputs;
mod quality;

use ::outputs::hdmi_out::HdmiMonitor;
use egui::{vec2, Align, ComboBox, Layout, Modal, RichText, Ui};
use skmix_config::{AppConfig, InputChannelConfig, OutputsConfig, SecretString};
use skmix_core::{ChannelId, OutputId};

use super::{
    profiles,
    widgets::{ALERT, AMBER, BLUE, DIM, INK, OK},
    Console,
};
use crate::{diagnostics, running, Action, Frame};

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Inputs,
    Quality,
    Outputs,
}

pub(super) struct Settings {
    pub draft: AppConfig,
    pub channel: ChannelId,
    tab: Tab,
    output: OutputId,
    shown: bool,
    submitted: Option<ChannelId>,
    submit_next_frame: bool,
}

enum Choice {
    Dismiss,
    Refresh,
    Input(ChannelId, InputChannelConfig),
    Save,
}

const SDI_LOCK: &str = "Сначала остановите выход SDI. Аудиошину можно менять во время работы.";

impl Settings {
    pub fn new(draft: AppConfig) -> Self {
        Self {
            draft,
            channel: ChannelId::ALL[0],
            tab: Tab::Inputs,
            output: OutputId::Rtmp1,
            shown: false,
            submitted: None,
            submit_next_frame: false,
        }
    }

    fn header(&mut self, ui: &mut Ui, frame: &Frame, choice: &mut Option<Choice>) {
        ui.horizontal(|ui| {
            ui.heading("Настройки");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Закрыть").clicked() {
                    *choice = Some(Choice::Dismiss);
                }
                if ui
                    .add_enabled(!frame.devices.scanning, egui::Button::new("Обновить"))
                    .clicked()
                {
                    *choice = Some(Choice::Refresh);
                }
                let text = if frame.devices.scanning {
                    "Поиск устройств…"
                } else {
                    "Устройства и кодировщики"
                };
                ui.label(RichText::new(text).color(DIM));
            });
        });
        ui.separator();
        ui.horizontal(|ui| {
            let previous = self.tab;
            for (tab, name) in [
                (Tab::Inputs, "Входы"),
                (Tab::Quality, "Кодирование и качество"),
                (Tab::Outputs, "Выходы и проект"),
            ] {
                let button = ui.add_sized(
                    [289., 36.],
                    egui::Button::new(name).selected(tab == self.tab),
                );
                if tab == Tab::Quality {
                    super::lab::mark(&button, "quality");
                }
                if button.clicked() {
                    self.tab = tab;
                }
            }
            if self.tab != previous {
                self.shown = false;
            }
        });
        ui.add_space(6.);
    }

    fn inputs(&mut self, ui: &mut Ui, frame: &Frame) {
        let prior = self.channel;
        ui.horizontal(|ui| {
            for id in ChannelId::ALL {
                let name = format!("Канал {}", id.get() + 1);
                if ui
                    .add_sized(
                        [125., 32.],
                        egui::Button::new(name).selected(id == self.channel),
                    )
                    .clicked()
                {
                    self.channel = id;
                }
            }
            if self.channel == frame.snapshot.program {
                ui.colored_label(ALERT, "Этот канал сейчас в Program");
            }
        });
        if self.channel != prior {
            self.submitted = None;
        }
        ui.add_space(6.);
        ui.separator();
        let input = &mut self.draft.inputs[self.channel.index()];
        ui.push_id(self.channel, |ui| {
            devices::input(ui, input, self.draft.project.fps, &frame.devices);
        });
    }

    fn buttons(
        &mut self,
        ui: &mut Ui,
        current: &AppConfig,
        frame: &Frame,
        choice: &mut Option<Choice>,
    ) {
        ui.separator();
        let inputs_tab = self.tab == Tab::Inputs;
        let mut candidate = if inputs_tab {
            current.clone()
        } else {
            self.draft.clone()
        };
        let index = self.channel.index();
        if inputs_tab {
            candidate.inputs[index] = self.draft.inputs[index].clone();
        } else {
            candidate.inputs.clone_from(&current.inputs);
        }
        let mut errors = diagnostics(&candidate);
        // A pending Start may have succeeded while the modal was open.
        // Validate the target even when saving from the Quality tab.
        if self.sdi_locked(frame) && candidate.outputs.sdi.target != current.outputs.sdi.target {
            errors.push(SDI_LOCK.to_owned());
            if ui.button("Вернуть рабочие параметры SDI").clicked() {
                self.draft
                    .outputs
                    .sdi
                    .target
                    .clone_from(&current.outputs.sdi.target);
            }
        }
        for diagnostic in &errors {
            ui.colored_label(ALERT, diagnostic);
        }
        if errors.is_empty() {
            if inputs_tab {
                if self.submitted == Some(self.channel)
                    && candidate.inputs[index] == current.inputs[index]
                {
                    ui.colored_label(
                        OK,
                        "Запрос отправлен. Проверьте статус канала в мультиэкране.",
                    );
                } else {
                    ui.colored_label(
                        DIM,
                        "Меняется только выбранный канал. Остальные входы продолжают работу.",
                    );
                }
            } else if self.draft.inputs != current.inputs {
                ui.colored_label(
                    AMBER,
                    "Изменения входов применяются отдельно на вкладке «Входы».",
                );
            }
        }
        ui.horizontal(|ui| {
            let text = if inputs_tab {
                "Применить к каналу"
            } else {
                "Сохранить настройки"
            };
            let apply = egui::Button::new(RichText::new(text).color(INK))
                .fill(egui::Color32::from_rgb(28, 92, 155))
                .min_size(vec2(210., 36.));
            let queued = std::mem::take(&mut self.submit_next_frame);
            let submit = ui.add_enabled(errors.is_empty(), apply);
            if self.tab == Tab::Quality {
                super::lab::mark(&submit, "quality-apply");
            }
            let clicked = submit.clicked();
            if errors.is_empty() && (clicked || (queued && inputs_tab)) {
                if inputs_tab {
                    *choice = Some(Choice::Input(self.channel, candidate.inputs[index].clone()));
                    self.submitted = Some(self.channel);
                } else {
                    *choice = Some(Choice::Save);
                }
            }
            if ui.button("Отмена").clicked() {
                *choice = Some(Choice::Dismiss);
            }
        });
    }

    fn draw(
        &mut self,
        ctx: &egui::Context,
        current: &AppConfig,
        frame: &Frame,
        monitors: &[HdmiMonitor],
        started: &OutputsConfig,
    ) -> Option<Choice> {
        // The controller can restore a rejected command or close HDMI
        // while the editor is open. An old draft must not re-enable it.
        for id in OutputId::ALL {
            profiles::set_enabled(&mut self.draft.outputs, id, current.outputs.enabled(id));
        }
        let mut choice = None;
        let result = Modal::new("settings".into())
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(22))
            .backdrop_color(egui::Color32::from_black_alpha(112))
            .show(ctx, |ui| {
                ui.set_width(888.);
                self.header(ui, frame, &mut choice);
                let height = (ctx.screen_rect().height() - 347.).clamp(345., 610.);
                egui::ScrollArea::vertical()
                    .id_salt(self.tab as u8)
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_height(360.);
                        ui.push_id(self.tab as u8, |ui| match self.tab {
                            Tab::Inputs => self.inputs(ui, frame),
                            Tab::Quality => quality::editor(ui, &mut self.draft, &frame.devices),
                            Tab::Outputs => self.outputs(ui, frame, monitors, started),
                        });
                    });
                if self.tab == Tab::Quality {
                    ui.colored_label(OK, "В CBR и VBR битрейт меняется на ходу без остановки эфира.");
                }
                if self.tab != Tab::Inputs && frame.snapshot.outputs[..4].iter().any(|(s, _)| running(s))
                {
                    ui.colored_label(
                        AMBER,
                        "Смена кодировщика и профиля качества требует перезапуска связанных выходов.",
                    );
                }
                self.buttons(ui, current, frame, &mut choice);
            });
        if result.should_close() {
            Some(Choice::Dismiss)
        } else {
            choice
        }
    }
}

impl Console {
    /// Stage a rehearsal edit on the open form and exercise its actual
    /// submit handler, including live validation and per-channel scoping.
    pub(crate) fn rehearse_input(&mut self, id: ChannelId, input: InputChannelConfig) {
        if let Some(editor) = &mut self.settings {
            editor.tab = Tab::Inputs;
            editor.channel = id;
            editor.draft.inputs[id.index()] = input;
            editor.submit_next_frame = true;
        } else {
            self.apply_input(id, input);
        }
    }

    pub(super) fn editor(&mut self, ctx: &egui::Context, frame: &Frame) {
        let Some(mut settings) = self.settings.take() else {
            return;
        };
        let choice = settings.draw(ctx, &self.config, frame, &self.monitors, &self.started);
        match choice {
            Some(Choice::Dismiss) => return,
            Some(Choice::Refresh) => self.actions.push(Action::Rescan),
            Some(Choice::Input(id, input)) => self.apply_input(id, input),
            Some(Choice::Save) => {
                settings.draft.inputs.clone_from(&self.config.inputs);
                self.config = settings.draft;
                self.actions
                    .push(Action::Apply(Box::new(self.config.clone())));
                self.notify("Настройки переданы контроллеру".into());
                return;
            }
            None => {}
        }
        self.settings = Some(settings);
    }
}

fn field(ui: &mut Ui, name: &'static str, content: impl FnOnce(&mut Ui)) {
    ui.push_id(name, |ui| {
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(166., 29.),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(RichText::new(name).color(DIM));
                },
            );
            content(ui);
        });
    });
}

fn select<T: Copy + PartialEq>(
    ui: &mut Ui,
    key: &'static str,
    value: &mut T,
    choices: &[(T, &str)],
) {
    let title = choices
        .iter()
        .find(|(k, _)| k == value)
        .map_or("—", |x| x.1);
    ComboBox::from_id_salt(key)
        .selected_text(title)
        .show_ui(ui, |ui| {
            for &(item, text) in choices {
                ui.selectable_value(value, item, text);
            }
        });
}

fn text_input(ui: &mut Ui, value: &mut String, width: f32) {
    ui.add(egui::TextEdit::singleline(value).desired_width(width));
}

fn path(ui: &mut Ui, name: &'static str, buffer: &mut std::path::PathBuf) {
    field(ui, name, |ui| {
        let mut value = buffer.to_string_lossy().into_owned();
        if ui
            .add(egui::TextEdit::singleline(&mut value).desired_width(625.))
            .changed()
        {
            *buffer = value.into();
        }
    });
}

fn secret(ui: &mut Ui, key: &mut SecretString, shown: bool) {
    let mut temporary = key.expose_secret().to_owned();
    if ui
        .add(
            egui::TextEdit::singleline(&mut temporary)
                .password(!shown)
                .desired_width(435.),
        )
        .changed()
    {
        *key = temporary.into();
    }
}

fn group(ui: &mut Ui, title: &str) {
    ui.add_space(4.);
    ui.label(RichText::new(title).color(BLUE).strong());
}

#[cfg(test)]
mod tests;
