use egui::{pos2, vec2, Align2, Color32, Context, Modal, Rect, RichText, Sense, Stroke, Ui};
use skmix_config::AudioInputConfig;
use skmix_core::{
    AudioBusId as Bus, AudioInputId as Source, AudioLevels, AudioSourceSelect, ChannelId,
    ChannelMatrix2x2 as Matrix, ControlCommand as Control,
};

use super::{
    widgets::{
        cell, center, key, left, number, row, section, ALERT, AMBER, BACK, BLUE, BUSES, DIM, FACE,
        INK, OK, RED,
    },
    Console,
};
use crate::Frame;

const BUS_KEYS: [&str; 3] = ["M", "A", "B"];
const NAMES: [&str; 3] = ["MASTER", "BUS A", "BUS B"];
const PRESETS: [(&str, Matrix, &str); 5] = [
    ("ST", Matrix::STEREO, "Стерео"),
    ("L", Matrix::MONO_L, "Левый в оба канала"),
    ("R", Matrix::MONO_R, "Правый в оба канала"),
    ("SW", Matrix::SWAP, "Поменять L и R"),
    ("SUM", Matrix::MONO_SUM, "Полусумма L и R в оба канала"),
];

fn db(v: f32) -> String {
    if v.is_finite() && v > -100. {
        format!("{v:.1}")
    } else {
        "−∞".into()
    }
}

fn fraction(v: f32) -> f32 {
    ((v + 60.) / 60.).clamp(0., 1.)
}

fn level_color(v: f32) -> Color32 {
    if v >= -1. {
        ALERT
    } else if v >= -9. {
        AMBER
    } else {
        OK
    }
}

/// RMS is the bright core. A dimmer extension and the marker show peak.
pub(super) fn meters(ui: &Ui, r: Rect, levels: AudioLevels) {
    let paint = ui.painter();
    let height = (r.height() - 2.) * 0.5;
    for (i, y) in [(0, r.top()), (1, r.center().y + 1.)] {
        let rect = cell(r.left(), y, r.width(), height);
        paint.rect_filled(rect, 1, BACK);
        let peak = levels.peak_dbfs[i];
        let x = rect.left() + fraction(peak) * r.width();
        paint.rect_filled(
            cell(r.right() - r.width() / 60., y, r.width() / 60., height),
            0,
            Color32::from_rgb(124, 47, 51),
        );
        if peak > -60. {
            let color = level_color(peak);
            paint.rect_filled(
                cell(r.left(), y, x - r.left(), height),
                1,
                color.gamma_multiply(0.52),
            );
            paint.rect_filled(
                cell(
                    r.left(),
                    y,
                    r.width() * fraction(levels.rms_dbfs[i]),
                    height,
                ),
                1,
                color,
            );
            paint.rect_filled(cell(x - 1.6, y, 1.6, height), 0, color);
        }
    }
}

fn labeled_meter(ui: &Ui, r: Rect, levels: AudioLevels, source: u8) {
    for (y, l) in [(r.top(), "L"), (r.center().y + 1., "R")] {
        left(ui, cell(r.left(), y, 10., 11.), l, 10., DIM);
    }
    meters(
        ui,
        cell(
            r.left() + 11.,
            r.top() + 2.,
            r.width() - 11.,
            r.height() - 4.,
        ),
        levels,
    );
    let [l, rms_r] = levels.rms_dbfs;
    let [p, q] = levels.peak_dbfs;
    ui.interact(r, ui.id().with(("meter", source)), Sense::hover())
        .on_hover_text(format!(
            "L / R   ·   dBFS\nPeak    {}   /   {}\nRMS     {}   /   {}",
            db(p),
            db(q),
            db(l),
            db(rms_r)
        ));
}

fn fader(ui: &Ui, r: Rect, id: u8, gain: f32) -> Option<f32> {
    let track = cell(r.left() + 6., r.center().y - 2., r.width() - 60., 4.);
    let action = ui
        .interact(
            cell(r.left(), r.top(), r.width() - 48., r.height()),
            ui.id().with(("fader", id)),
            Sense::click_and_drag(),
        )
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
    let pos = |value: f32| track.left() + track.width() * (value + 60.) / 72.;
    let color = if gain > 0. { AMBER } else { BLUE };
    let painter = ui.painter();
    painter.rect_filled(track, 2, BACK);
    painter.rect_filled(
        cell(track.left(), track.top(), pos(gain) - track.left(), 4.),
        2,
        color,
    );
    painter.line_segment(
        [
            pos2(pos(0.), r.center().y - 6.),
            pos2(pos(0.), r.center().y + 6.),
        ],
        Stroke::new(1_f32, DIM),
    );
    painter.rect_filled(
        cell(pos(gain) - 4., r.center().y - 8., 8., 16.),
        2,
        if action.dragged() { color } else { INK },
    );
    let reset = cell(r.right() - 46., r.top(), 46., r.height());
    let zero = ui
        .interact(reset, ui.id().with(("gain reset", id)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Сбросить усиление в 0 дБ");
    if zero.hovered() {
        painter.rect_filled(reset, 3, FACE);
    }
    number(
        ui,
        reset,
        format!("{gain:+.1}"),
        13.,
        if gain > 0. { AMBER } else { INK },
    );
    if zero.clicked() || action.double_clicked() {
        return Some(0.);
    }
    if action.dragged() || action.clicked() {
        return action.interact_pointer_pos().map(|p| {
            let f = ((p.x - track.left()) / track.width()).clamp(0., 1.);
            (f * 720.).round() / 10. - 60.
        });
    }
    None
}

fn selectors(ui: &Ui, r: Rect, id: u8, active: [bool; 3]) -> Option<Bus> {
    let mut next = None;
    let width = (r.width() - 6.) / 3.;
    for (index, bus) in (0u8..).zip(Bus::ALL) {
        let i = bus.index();
        let k = cell(
            r.left() + f32::from(index) * (width + 3.),
            r.top(),
            width,
            r.height(),
        );
        if key(
            ui,
            k,
            ("bus", id, i),
            BUS_KEYS[i],
            active[i].then_some(BUSES[i]),
        )
        .on_hover_text(NAMES[i])
        .clicked()
        {
            next = Some(bus);
        }
    }
    next
}

pub(super) fn route(ui: &Ui, r: Rect, id: u8, current: Bus) -> Option<Bus> {
    selectors(ui, r, id + 5, Bus::ALL.map(|b| b == current))
}

fn selection(inputs: &[AudioInputConfig; 5]) -> Option<u8> {
    let afv = inputs.iter().take(4).all(|s| s.send_master && s.afv) && !inputs[4].send_master;
    if afv {
        return Some(4);
    }
    let mut routed = (0u8..).zip(inputs).filter(|(_, s)| s.send_master);
    let (n, s) = routed.next()?;
    if routed.next().is_some() || s.afv {
        return None;
    }
    Some(if n == 4 { 5 } else { n })
}

fn matrix_text(m: Matrix) -> &'static str {
    PRESETS.iter().find(|p| p.1 == m).map_or("L/R", |p| p.0)
}

impl Console {
    pub(super) fn sound(&mut self, ui: &Ui, frame: &Frame, area: Rect) {
        let inputs = cell(area.left(), area.top(), area.width() * 0.55, area.height());
        let mix = cell(
            inputs.right() + 10.,
            area.top(),
            area.width() - inputs.width() - 10.,
            area.height(),
        );
        let strips = section(ui, inputs, "ВХОДЫ   /   48 kHz");
        let active = selection(&self.config.audio.inputs);
        let x = inputs.right() - 242.;
        left(ui, cell(x - 90., area.top(), 86., 34.), "MASTER", 13., DIM);
        for (n, title) in (0u8..).zip(["1", "2", "3", "4", "AFV", "EXT"]) {
            let offset = if n < 4 {
                36. * f32::from(n)
            } else {
                144. + 45. * f32::from(n - 4)
            };
            let k = cell(
                x + offset,
                area.top() + 5.,
                if n < 4 { 32. } else { 41. },
                24.,
            );
            if key(
                ui,
                k,
                ("source", n),
                title,
                (active == Some(n)).then_some(BLUE),
            )
            .on_hover_text("Источник Master. Перенастроит посылы M и AFV.")
            .clicked()
            {
                self.control(Control::SetAudioSource(match n {
                    4 => AudioSourceSelect::AudioFollowVideo,
                    5 => AudioSourceSelect::ExternalCpal,
                    _ => AudioSourceSelect::Channel(ChannelId::ALL[usize::from(n)]),
                }));
            }
        }
        for (n, id) in (0u8..).zip(Source::ALL) {
            self.input_strip(ui, frame, row(ui, strips, n, 5), id, n);
        }

        let buses = section(ui, mix, "ШИНЫ   /   LUFS");
        left(
            ui,
            cell(mix.right() - 212., area.top(), 204., 34.),
            "M  400 мс     S  3 с     I  интегр.",
            13.,
            DIM,
        );
        for (n, id) in (0u8..).zip(Bus::ALL) {
            self.mix_strip(ui, frame, row(ui, buses, n, 3), id, n);
        }
    }

    fn input_strip(&mut self, ui: &Ui, frame: &Frame, r: Rect, id: Source, n: u8) {
        let cfg = self.config.audio.inputs[id.index()];
        let (x, y, right) = (r.left(), r.center().y, r.right());
        let rctl = |x, w| cell(x, y - 14., w, 28.);
        let label = match id {
            Source::Channel(ch) => format!("CH {}", ch.get() + 1),
            Source::ExternalCpal => "EXT".into(),
        };
        left(ui, rctl(x + 2., 41.), label, 15., INK);
        labeled_meter(
            ui,
            cell(x + 45., y - 12., 74., 24.),
            frame.snapshot.audio_inputs[id.index()].levels,
            n,
        );
        let sends = cfg.sends();
        if let Some(bus) = selectors(ui, rctl(x + 128., 89.), n, sends) {
            self.control(Control::SetInputBusSend(id, bus, !sends[bus.index()]));
        }
        if n < 4
            && key(
                ui,
                rctl(x + 222., 42.),
                ("afv", id),
                "AFV",
                cfg.afv.then_some(OK),
            )
            .on_hover_text("Звук следует за видео")
            .clicked()
        {
            self.control(Control::SetInputAfv(id, !cfg.afv));
        }
        let matrix = matrix_text(cfg.channel_matrix);
        if key(
            ui,
            rctl(x + 269., 44.),
            ("matrix", id),
            matrix,
            (matrix != "ST").then_some(AMBER),
        )
        .on_hover_text("Матрица L/R")
        .clicked()
        {
            self.matrix = Some(id.index());
        }
        if let Some(gain) = fader(ui, rctl(x + 318., r.width() - 378.), n, cfg.gain_db) {
            self.control(Control::SetInputGainDb(id, gain));
        }
        if key(
            ui,
            rctl(right - 55., 55.),
            ("mute", id),
            "MUTE",
            cfg.muted.then_some(RED),
        )
        .clicked()
        {
            self.control(Control::SetInputMute(id, !cfg.muted));
        }
    }

    fn mix_strip(&mut self, ui: &Ui, frame: &Frame, area: Rect, id: Bus, slot: u8) {
        let (x, y, right) = (area.left(), area.center().y, area.right());
        let index = id.index();
        let cfg = self.config.audio.buses[index];
        let levels = frame.snapshot.audio_buses[index];
        let color = BUSES[index];
        left(
            ui,
            cell(x + 2., y - 38., 70., 22.),
            NAMES[index],
            15.,
            color,
        );
        for (start, label, value) in [
            (72., "M", levels.momentary_lufs),
            (147., "S", levels.short_term_lufs),
            (222., "I", levels.integrated_lufs),
        ] {
            left(ui, cell(x + start, y - 38., 16., 22.), label, 13., DIM);
            number(
                ui,
                cell(x + start + 14., y - 38., 48., 22.),
                db(value),
                15.,
                if value > -1. { ALERT } else { INK },
            );
        }
        let clips = levels.clipped_samples;
        let over = levels.true_peak_dbtp.iter().any(|&v| v > -1.);
        center(
            ui,
            cell(x + 285., y - 38., area.width() - 318., 22.),
            format!("CLIP {clips}"),
            12.,
            if over || clips > 0 { ALERT } else { DIM },
        );
        if key(
            ui,
            cell(right - 27., y - 38., 27., 22.),
            ("integrated", index),
            "R",
            None,
        )
        .on_hover_text("Сбросить Integrated LUFS")
        .clicked()
        {
            self.control(Control::ResetBusIntegratedLufs(id));
        }
        loudness_meter(
            ui,
            cell(x + 2., y - 10., area.width() - 56., 9.),
            levels.momentary_lufs,
            cfg.target_lufs,
            color,
        );
        let [left_peak, right_peak] = levels.true_peak_dbtp;
        ui.interact(
            Rect::from_min_max(pos2(x, y - 13.), pos2(right, y + 3.)),
            ui.id().with(("lufs", index)),
            Sense::hover(),
        )
        .on_hover_text(format!(
            "−60 … 0 LUFS    Цель {:.1} LUFS\nTrue Peak L / R   {} / {} dBTP\nКлиппинг   {clips}",
            cfg.target_lufs,
            db(left_peak),
            db(right_peak)
        ));
        labeled_meter(ui, cell(x + 2., y + 8., 114., 24.), levels.levels, slot + 5);
        if let Some(gain) = fader(
            ui,
            cell(x + 126., y + 5., area.width() - 209., 30.),
            slot + 5,
            cfg.gain_db,
        ) {
            self.control(Control::SetBusGainDb(id, gain));
        }
        if key(
            ui,
            cell(right - 75., y + 6., 75., 29.),
            ("mute bus", index),
            "MUTE",
            cfg.muted.then_some(RED),
        )
        .clicked()
        {
            self.control(Control::SetBusMute(id, !cfg.muted));
        }
    }

    pub(super) fn crosspoints(&mut self, ctx: &Context, index: usize) {
        let id = Source::ALL[index];
        let mut m = self.config.audio.inputs[index].channel_matrix;
        let modal = egui::Id::new(("crosspoints", index));
        let result = Modal::new(modal)
            .area(Modal::default_area(modal).anchor(
                Align2::CENTER_CENTER,
                vec2(
                    -ctx.screen_rect().width() * 0.19,
                    ctx.screen_rect().height() * 0.10,
                ),
            ))
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(18))
            .backdrop_color(Color32::from_black_alpha(42))
            .show(ctx, |ui| {
                ui.set_width(362.);
                let name = if index == 4 {
                    "EXT".to_owned()
                } else {
                    format!("CH {}", index + 1)
                };
                ui.heading(format!("{name}    /    Матрица L/R"));
                ui.separator();
                ui.horizontal(|ui| {
                    for (title, preset, tip) in PRESETS {
                        let button = egui::Button::new(title)
                            .selected(m == preset)
                            .min_size(vec2(64., 30.));
                        if ui.add(button).on_hover_text(tip).clicked() {
                            m = preset;
                        }
                    }
                });
                ui.add_space(5.);
                egui::Grid::new("matrix grid")
                    .min_col_width(105.)
                    .spacing(vec2(12., 8.))
                    .show(ui, |ui| {
                        ui.label("");
                        ui.label(RichText::new("Выход L").color(BLUE));
                        ui.label(RichText::new("Выход R").color(BLUE));
                        ui.end_row();
                        ui.label("Вход L");
                        ui.checkbox(&mut m.l_to_l, "L → L");
                        ui.checkbox(&mut m.l_to_r, "L → R");
                        ui.end_row();
                        ui.label("Вход R");
                        ui.checkbox(&mut m.r_to_l, "R → L");
                        ui.checkbox(&mut m.r_to_r, "R → R");
                        ui.end_row();
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Сумма двух каналов × 0,5").color(DIM));
                    ui.add_space(44.);
                    ui.button("Готово").clicked()
                })
                .inner
            });
        if m != self.config.audio.inputs[index].channel_matrix {
            self.control(Control::SetInputChannelMatrix(id, m));
        }
        if result.inner || result.should_close() {
            self.matrix = None;
        }
    }
}

fn loudness_meter(ui: &Ui, meter: Rect, signal: f32, target_lufs: f32, color: Color32) {
    let p = ui.painter();
    let marker = |v: f32| meter.left() + fraction(v) * meter.width();
    p.rect_filled(meter, 1, BACK);

    p.rect_filled(
        cell(
            meter.left(),
            meter.top(),
            marker(signal) - meter.left(),
            meter.height(),
        ),
        1,
        if signal > -1. { ALERT } else { color },
    );
    p.rect_filled(
        cell(marker(-1.), meter.top(), meter.width() / 60., 9.),
        0,
        RED,
    );
    let target = marker(target_lufs);
    p.rect_filled(
        cell(
            target - meter.width() / 60.,
            meter.top() - 2.,
            meter.width() / 30.,
            13.,
        ),
        1,
        OK.gamma_multiply(0.48),
    );
    for v in [-60., -48., -36., -24., -12., 0.] {
        p.line_segment(
            [
                pos2(marker(v), meter.top()),
                pos2(marker(v), meter.bottom()),
            ],
            Stroke::new(1_f32, Color32::from_black_alpha(140)),
        );
    }
    p.line_segment(
        [
            pos2(target, meter.top() - 2.),
            pos2(target, meter.bottom() + 2.),
        ],
        Stroke::new(1.5_f32, OK),
    );
    center(
        ui,
        cell(meter.right() + 5., meter.top() - 6., 49., 20.),
        format!("{target_lufs:.0} LU"),
        12.,
        OK,
    );
}
