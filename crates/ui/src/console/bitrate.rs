//! Manual, per-encoder live rate controls. The number beside the arrow is
//! measured output. Editing the slider never sends a command on its own.
use egui::{Align, Rect, Response, Slider, TextEdit, Ui, UiBuilder};
use skmix_config::{RateControl, RecordingMode, VideoBackend, VideoEncodeProfile, VIDEO_KBPS};
use skmix_core::{BitrateReconfigMode, ControlCommand, EffectiveEncodeProfile, TelemetrySnapshot};

use super::{
    lab,
    widgets::{cell, center, key, left, pill, ALERT, AMBER, BLUE, DIM, INK, OK},
    Console,
};
use crate::Frame;

#[derive(Default)]
pub(super) struct RateBar {
    record: bool,
    fields: [RateEdit; 2],
}

#[derive(Default)]
struct RateEdit {
    text: String,
    previous_target: u32,
    failures: u64,
    sent: Option<f64>,
}

struct Reading<'a> {
    target: u32,
    actual: u32,
    active: Option<&'a EffectiveEncodeProfile>,
    mode: Option<BitrateReconfigMode>,
    pending: bool,
    failures: u64,
}

impl<'a> Reading<'a> {
    fn new(snapshot: &'a TelemetrySnapshot, record: bool, profile: &VideoEncodeProfile) -> Self {
        let mut reading = if record {
            Self {
                target: snapshot.target_record_bitrate_kbps,
                actual: snapshot.actual_record_bitrate_kbps,
                active: snapshot.effective_record_backend.as_deref(),
                mode: snapshot.record_bitrate_reconfig_mode,
                pending: snapshot.record_bitrate_reconfig_pending,
                failures: snapshot.record_bitrate_reconfig_failures,
            }
        } else {
            Self {
                target: snapshot.target_stream_bitrate_kbps,
                actual: snapshot.actual_stream_bitrate_kbps,
                active: snapshot.effective_stream_backend.as_deref(),
                mode: snapshot.bitrate_reconfig_mode,
                pending: snapshot.bitrate_reconfig_pending,
                failures: snapshot.bitrate_reconfig_failures,
            }
        };
        // The final sample stays in telemetry for the drain report. Once the
        // lane is detached, controls must follow the next startup profile.
        if reading.active.is_none() {
            reading.target = profile.bitrate_kbps;
            reading.actual = 0;
            reading.pending = false;
            reading.mode = None;
        } else if reading.target == 0 {
            reading.target = profile.bitrate_kbps;
        }
        reading
    }

    fn badge(&self, ui: &Ui, area: Rect, configured: VideoBackend) {
        let (name, color) = if let Some(active) = self.active {
            let label = match (active.backend, active.preset.as_str()) {
                ("NVENC", preset) => format!("NVENC {}", preset.to_ascii_uppercase()),
                ("MF H.264", _) | (_, "default" | "") => active.backend.to_owned(),
                (code, preset) => format!("{code} {preset}"),
            };
            let color = if active.downgraded.is_empty() {
                OK
            } else {
                AMBER
            };
            (label, color)
        } else {
            (format!("{configured:?}"), DIM)
        };
        pill(ui, area, &name, color);
        ui.interact(area, ui.id().with("encoder"), egui::Sense::hover())
            .on_hover_ui(|ui| {
                if let Some(active) = self.active {
                    ui.label(format!("{} · {}", active.backend, active.preset));
                    if !active.downgraded.is_empty() {
                        ui.colored_label(
                            AMBER,
                            format!("Снятые опции · {}", active.downgraded.join(", ")),
                        );
                    }
                    if let Some(mode) = self.mode {
                        ui.label(format!("Последняя смена · {mode:?}"));
                    }
                    for (key, value) in &active.options {
                        if matches!(
                            *key,
                            "max_bitrate_kbps"
                                | "vbv_buffer_kbps"
                                | "bframes"
                                | "multipass"
                                | "rc-lookahead"
                        ) {
                            ui.label(format!("{key} · {value}"));
                        }
                    }
                } else {
                    ui.label("Профиль выбран. Кодировщик пока не запущен.");
                }
            });
    }
}

impl RateEdit {
    fn ready(&self, now: f64) -> bool {
        self.sent.is_none_or(|last| now - last >= 0.5)
    }

    fn field(&mut self, ui: &mut Ui, rect: Rect) -> Response {
        ui.put(
            rect,
            TextEdit::singleline(&mut self.text)
                .horizontal_align(Align::Center)
                .font(egui::FontId::monospace(15.))
                .vertical_align(Align::Center)
                .desired_width(rect.width()),
        )
    }

    fn parse(&self) -> Option<u32> {
        self.text
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| VIDEO_KBPS.contains(v))
    }

    fn draw(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        reading: &Reading<'_>,
        mode: RateControl,
    ) -> Option<u32> {
        let now = ui.input(|input| input.time);
        if self.previous_target != reading.target || self.failures != reading.failures {
            self.previous_target = reading.target;
            self.failures = reading.failures;
            self.text = reading.target.to_string();
        }
        let x = rect.left();
        let y = rect.top();
        let enabled = matches!(mode, RateControl::Cbr | RateControl::Vbr);
        let allowed = enabled && !reading.pending && self.ready(now);
        let value = match (enabled, reading.actual) {
            (false, _) => format!("{mode:?}"),
            (true, 0) => format!("{} → —", reading.target),
            (_, actual) => format!("{} → {actual}", reading.target),
        };
        let meter = cell(x, y, 158., 19.);
        center(
            ui,
            meter,
            value,
            14.,
            if reading.pending { AMBER } else { INK },
        );
        ui.interact(meter, ui.id().with("measured"), egui::Sense::hover())
            .on_hover_text(if enabled {
                "Цель → средний видеобитрейт за 2 с, кбит/с"
            } else {
                "Битрейт можно менять в режимах CBR и VBR"
            });
        if !allowed {
            ui.disable();
        }
        let mut slider = self.parse().unwrap_or(reading.target);
        ui.spacing_mut().slider_width = 154.;
        ui.spacing_mut().interact_size.y = 17.;
        if ui
            .put(
                cell(x + 2., y + 19., 154., 17.),
                Slider::new(&mut slider, VIDEO_KBPS)
                    .show_value(false)
                    .logarithmic(true)
                    .step_by(50.),
            )
            .changed()
        {
            self.text = slider.to_string();
        }
        let minus = key(ui, cell(x + 169., y + 4., 50., 28.), "minus", "−500", None);
        let field = self.field(ui, cell(x + 225., y + 4., 80., 28.));
        lab::mark(&field, "panel-rate");
        let plus = key(ui, cell(x + 311., y + 4., 50., 28.), "plus", "+500", None);
        let draft = self.parse();
        if draft.is_none() {
            super::widgets::edge(ui, field.rect, ALERT);
            field
                .clone()
                .on_hover_text("Допустимый диапазон 500–150 000 кбит/с");
        }
        let apply = key(
            ui,
            cell(x + 368., y + 4., 94., 28.),
            "apply",
            if reading.pending {
                "Смена…"
            } else {
                "Применить"
            },
            (allowed && draft.is_some_and(|v| v != reading.target)).then_some(BLUE),
        );
        lab::mark(&apply, "panel-apply");
        let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let next = if minus.clicked() {
            reading.target.saturating_sub(500).max(*VIDEO_KBPS.start())
        } else if plus.clicked() {
            reading.target.saturating_add(500).min(*VIDEO_KBPS.end())
        } else if entered || apply.clicked() {
            draft?
        } else {
            return None;
        };
        if !allowed || next == reading.target {
            return None;
        }
        self.sent = Some(now);
        self.text = next.to_string();
        Some(next)
    }
}

impl Console {
    pub(super) fn rate_controls(&mut self, ui: &mut Ui, frame: &Frame, area: Rect) {
        let x = area.left();
        let y = area.top();
        left(ui, cell(x + 88., y, 70., 34.), "Стоп ×2", 13., DIM);
        let bar = &mut self.bitrate;
        let independent = match &self.config.encode.recording_mode {
            RecordingMode::Independent(p) => Some(p),
            RecordingMode::SameAsStream => None,
        };
        let pick = cell(x + 150., y + 5., 188., 24.);
        if independent.is_some() {
            left(ui, cell(x + 145., y, 91., 34.), "Битрейт, kbps", 13., INK);
            for (record, label, title, offset, width) in [
                (false, "Эфир", "Битрейт эфира (kbps)", 237., 53.),
                (true, "REC", "Битрейт независимой записи (kbps)", 294., 44.),
            ] {
                if key(
                    ui,
                    cell(x + offset, y + 5., width, 24.),
                    ("lane", record),
                    label,
                    (bar.record == record).then_some(BLUE),
                )
                .on_hover_text(title)
                .clicked()
                {
                    bar.record = record;
                }
            }
        } else {
            bar.record = false;
            center(ui, pick, "Битрейт эфира (kbps)", 14., INK);
        }
        let profile = independent
            .filter(|_| bar.record)
            .unwrap_or(&self.config.encode.stream);
        let reading = Reading::new(&frame.snapshot, bar.record, profile);
        reading.badge(ui, cell(x + 345., y + 5., 125., 24.), profile.backend);
        let row = cell(x + 8., y + 37., 462., 36.);
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(("bitrate", bar.record))
                .max_rect(row),
        );
        if let Some(rate) = bar.fields[usize::from(bar.record)].draw(
            &mut child,
            row,
            &reading,
            profile.rate_control,
        ) {
            let command = if bar.record {
                ControlCommand::SetRecordBitrateKbps(rate)
            } else {
                ControlCommand::SetStreamBitrateKbps(rate)
            };
            self.control(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;
    use egui::{Context, Event, RawInput};
    use skmix_config::AppConfig;

    fn point(
        ctx: &Context,
        operator: &mut Console,
        frame: &Frame,
        time: f64,
        click: Option<(f32, f32)>,
    ) {
        for pressed in [true, false] {
            let mut raw = RawInput {
                time: Some(if pressed { time } else { time + 0.01 }),
                ..RawInput::default()
            };
            if let Some((x, y)) = click {
                let pos = egui::pos2(x, y);
                raw.events.push(Event::PointerMoved(pos));
                raw.events.push(Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    operator.rate_controls(ui, frame, cell(10., 10., 478., 300.));
                });
            });
        }
    }

    #[test]
    fn detached_lane_shows_offline_edits_instead_of_the_previous_session() {
        let mut cfg = AppConfig::default();
        let mut frame = Frame::new(&cfg);
        let s = &mut frame.snapshot;
        s.target_stream_bitrate_kbps = 8000;
        s.actual_stream_bitrate_kbps = 7920;
        s.bitrate_reconfig_pending = true;
        s.bitrate_reconfig_mode = Some(BitrateReconfigMode::HotSwap);
        s.target_record_bitrate_kbps = 18000;
        s.actual_record_bitrate_kbps = 17960;
        s.record_bitrate_reconfig_pending = true;
        s.record_bitrate_reconfig_mode = Some(BitrateReconfigMode::InPlace);
        cfg.encode.stream.set_bitrate_kbps(4400).unwrap();
        let RecordingMode::Independent(record) = &mut cfg.encode.recording_mode else {
            panic!("expected an independent recording profile")
        };
        record.set_bitrate_kbps(12000).unwrap();
        for (is_record, profile) in [(false, &cfg.encode.stream), (true, &*record)] {
            let reading = Reading::new(s, is_record, profile);
            assert_eq!(reading.target, profile.bitrate_kbps);
            assert_eq!(reading.actual, 0);
            assert!(reading.active.is_none() && reading.mode.is_none() && !reading.pending);
        }
        s.effective_stream_backend = Some(EffectiveEncodeProfile::default().into());
        let live = Reading::new(s, false, &cfg.encode.stream);
        assert_eq!((live.target, live.actual), (8000, 7920));
        assert!(live.pending);
    }

    #[test]
    fn separate_record_controls_throttle_steps_and_leave_stream_alone() {
        let ctx = Context::default();
        Console::style(&ctx);
        let mut operator = Console::new(AppConfig::default());
        let mut frame = Frame::new(&operator.config);
        frame.snapshot.effective_record_backend = Some(EffectiveEncodeProfile::default().into());
        frame.snapshot.target_record_bitrate_kbps = 4550;
        point(&ctx, &mut operator, &frame, 0., None);
        point(&ctx, &mut operator, &frame, 0.1, Some((322., 28.)));
        assert!(operator.bitrate.record);
        let plus = Some((354., 64.));
        let minus = Some((210., 64.));
        point(&ctx, &mut operator, &frame, 0.2, plus);
        assert!(matches!(
            operator.actions.pop(),
            Some(Action::Control(ControlCommand::SetRecordBitrateKbps(5050)))
        ));
        point(&ctx, &mut operator, &frame, 0.3, minus);
        assert!(operator.actions.is_empty());
        frame.snapshot.record_bitrate_reconfig_pending = true;
        point(&ctx, &mut operator, &frame, 1.0, minus);
        assert!(operator.actions.is_empty());
        frame.snapshot.record_bitrate_reconfig_pending = false;
        point(&ctx, &mut operator, &frame, 1.1, None);
        point(&ctx, &mut operator, &frame, 1.2, minus);
        assert!(matches!(
            operator.actions.pop(),
            Some(Action::Control(ControlCommand::SetRecordBitrateKbps(4050)))
        ));
        operator.config.encode.recording_mode = RecordingMode::SameAsStream;
        point(&ctx, &mut operator, &frame, 1.4, None);
        assert!(!operator.bitrate.record);
    }

    #[test]
    fn slider_waits_for_confirmation_and_invalid_input_stays_local() {
        let ctx = Context::default();
        Console::style(&ctx);
        let mut operator = Console::new(AppConfig::default());
        let frame = Frame::new(&operator.config);
        let apply = Some((421., 65.));
        point(&ctx, &mut operator, &frame, 0., None);
        point(&ctx, &mut operator, &frame, 0.1, Some((49., 74.)));
        let staged = operator.bitrate.fields[0].parse().unwrap();
        assert_ne!(staged, operator.config.encode.stream.bitrate_kbps);
        assert!(operator.actions.is_empty());
        point(&ctx, &mut operator, &frame, 0.2, apply);
        assert!(
            matches!(operator.actions.pop(),Some(Action::Control(ControlCommand::SetStreamBitrateKbps(k))) if k == staged)
        );
        operator.bitrate.fields[0].text = "150001".into();
        point(&ctx, &mut operator, &frame, 1., apply);
        operator.bitrate.fields[0].text = "0".into();
        point(&ctx, &mut operator, &frame, 2., apply);
        assert!(operator.actions.is_empty());
    }
}
