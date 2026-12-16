use super::widgets::BORDER;
use super::{
    sound::{meters, route},
    widgets::{
        cell, center, clock, edge, hit, key, left, number, pill, row, section, warn, ALERT, AMBER,
        DIM, FACE, HEAD, HOVER, INK, OK, RED,
    },
    Console,
};
use crate::{native::Viewport, running, Frame};
use egui::{pos2, vec2, Color32, Rect, Stroke, StrokeKind, Ui};
use skmix_config::{RecordingContainer, SdiOutputTarget};
use skmix_core::{ChannelId, ControlCommand, InputStatus, OutputId, OutputStatus};
use std::time::Instant;

const NAMES: [&str; 7] = ["RTMP 1", "RTMP 2", "REC", "SRT", "NDI", "SDI", "HDMI"];

fn status(input: &InputStatus) -> (&'static str, Color32) {
    match input {
        InputStatus::Active { .. } => ("OK", OK),
        InputStatus::Idle => ("OFF", DIM),
        InputStatus::Connecting | InputStatus::Reconnecting { .. } => ("RECONNECT", AMBER),
        InputStatus::SignalLost | InputStatus::Error(_) => ("LOST", ALERT),
    }
}

fn display(ui: &Ui, area: Rect, index: usize, bar: f32, live: bool) {
    let paint = ui.painter();
    paint.rect_filled(
        area,
        3,
        if live {
            Color32::from_rgb(54, 24, 32)
        } else {
            HEAD
        },
    );
    let video = Rect::from_min_max(area.min + vec2(2., bar + 2.), area.max - vec2(2., 2.));
    paint.rect_filled(video, 0, Color32::BLACK);
    let scale = (video.width() / 16.).min(video.height() / 9.);
    let viewport = Rect::from_center_size(video.center(), vec2(16., 9.) * scale);
    paint.add(egui_wgpu::Callback::new_paint_callback(
        viewport,
        Viewport(index),
    ));
    paint.rect_stroke(
        area,
        3,
        Stroke::new(
            if live { 2.5_f32 } else { 1. },
            if live { RED } else { BORDER },
        ),
        StrokeKind::Inside,
    );
}

fn input_meta(input: &InputStatus, fps: f64) -> String {
    if let InputStatus::Active { format } = input {
        let rate = if fps > 0. {
            fps
        } else {
            format.source_fps.unwrap_or_default()
        };
        if rate > 0. {
            format!("{}×{}  {rate:.1}p", format.width, format.height)
        } else {
            format!("{}×{}", format.width, format.height)
        }
    } else {
        String::new()
    }
}

impl Console {
    pub(super) fn monitors(&mut self, ui: &Ui, frame: &Frame, area: Rect) {
        let snapshot = &frame.snapshot;
        let pgm_w = (area.height() - 38.) * 16. / 9. + 4.;
        let width = (area.width() - pgm_w - 16.) / 2.;
        let height = (area.height() - 8.) / 2.;
        for id in ChannelId::ALL {
            let i = id.index();
            let x = area.left() + f32::from(id.get() % 2) * (width + 8.);
            let y = area.top() + f32::from(id.get() / 2) * (height + 8.);
            let tile = cell(x, y, width, height);
            let active = id == snapshot.program;
            display(ui, tile, i, 26., active);
            let (input, metrics) = &snapshot.inputs[i];
            let (name, color) = status(input);
            let label = &self.config.inputs[i].label;
            ui.painter().rect_filled(
                cell(x + 4., y + 4., 25., 22.),
                3,
                if active { RED } else { FACE },
            );
            center(ui, cell(x + 4., y + 4., 25., 22.), id.get() + 1, 16., INK);
            let tag_width = if name == "RECONNECT" { 90. } else { 46. };
            left(
                ui,
                cell(x + 37., y + 1., width - 223. - tag_width, 26.),
                label,
                15.,
                INK,
            );
            pill(
                ui,
                cell(tile.right() - 180. - tag_width, y + 4., tag_width, 21.),
                name,
                color,
            );
            center(
                ui,
                cell(tile.right() - 178., y + 1., 123., 26.),
                input_meta(input, metrics.fps),
                13.,
                DIM,
            );
            meters(
                ui,
                cell(tile.right() - 51., y + 8., 42., 12.),
                snapshot.audio_inputs[i].levels,
            );
            let response = hit(ui, tile, ("input", i));
            if response.hovered() && !active {
                edge(ui, tile, DIM);
            }
            if response.clicked() {
                self.control(ControlCommand::Cut(id));
            }
        }
        let program = cell(area.right() - pgm_w, area.top(), pgm_w, area.height());
        display(ui, program, 4, 34., true);
        let (x, y) = (program.left(), program.top());
        let banner = cell(x + 5., y + 5., 88., 26.);
        ui.painter().rect_filled(banner, 3, RED);
        center(ui, banner, "ON AIR", 15., INK);
        left(
            ui,
            cell(x + 106., y + 1., 130., 34.),
            format!("PROGRAM   {}", snapshot.program.get() + 1),
            15.,
            INK,
        );
        left(
            ui,
            cell(x + 237., y + 1., 142., 34.),
            format!("1920×1080p{}", snapshot.clock.fps.fps_num()),
            15.,
            DIM,
        );
        number(
            ui,
            cell(x + 376., y + 1., 98., 34.),
            format!("{:.2} fps", snapshot.actual_fps),
            14.,
            INK,
        );
        for (start, label, count) in [
            (488., "DROP", snapshot.mixer.program_drops),
            (595., "MISS", snapshot.clock.missed_ticks),
        ] {
            left(
                ui,
                cell(x + start, y + 1., 98., 34.),
                format!("{label}  {count}"),
                14.,
                warn(count),
            );
        }
        number(
            ui,
            cell(program.right() - 117., y + 1., 106., 34.),
            self.timer(),
            19.,
            INK,
        );
    }

    pub(super) fn cuts(&mut self, ui: &Ui, frame: &Frame, area: Rect) {
        let r = section(ui, area, "ПРЯМОЙ CUT");
        let width = (r.width() - 8.) * 0.5;
        let height = (r.height() - 8.) * 0.5;
        for id in ChannelId::ALL {
            let x = r.left() + f32::from(id.get() % 2) * (width + 8.);
            let y = r.top() + f32::from(id.get() / 2) * (height + 8.);
            let rect = cell(x, y, width, height);
            let response = hit(ui, rect, ("cut", id));
            let active = id == frame.snapshot.program;
            let color = if active {
                RED
            } else if response.hovered() {
                HOVER
            } else {
                FACE
            };
            let paint = ui.painter();
            paint.rect_filled(rect, 6, color);
            let top = rect.left_top() + vec2(6., 1.);
            paint.line_segment(
                [top, pos2(rect.right() - 6., top.y)],
                Stroke::new(1_f32, Color32::from_white_alpha(34)),
            );
            number(
                ui,
                cell(x, y + 3., width, 22.),
                format!("F{}", id.get() + 1),
                12.,
                if active { INK } else { DIM },
            );
            number(
                ui,
                cell(x, y + 21., width, height - 47.),
                id.get() + 1,
                40.,
                INK,
            );
            center(
                ui,
                cell(x + 5., rect.bottom() - 27., width - 10., 21.),
                &self.config.inputs[id.index()].label,
                13.,
                INK,
            );
            if response.clicked() {
                self.control(ControlCommand::Cut(id));
            }
        }
    }

    pub(super) fn outputs(&mut self, ui: &Ui, frame: &Frame, area: Rect) {
        let r = section(ui, area, "ВЫХОДЫ");
        left(
            ui,
            cell(area.right() - 330., area.top(), 322., 34.),
            "Стоп эфира — повторным нажатием",
            13.,
            DIM,
        );
        let now = Instant::now();
        for (n, id) in (0u8..).zip(OutputId::ALL) {
            let (status, _) = &frame.snapshot.outputs[id.index()];
            let on = running(status);
            let (badge, color) = match status {
                OutputStatus::Stopped => ("OFF", DIM),
                OutputStatus::Starting => ("START", AMBER),
                OutputStatus::Running => ("ON", OK),
                OutputStatus::Reconnecting { .. } => ("RETRY", AMBER),
                OutputStatus::Error(_) => ("ERROR", ALERT),
            };
            let tile = row(ui, r, n, 7);
            let (x, y, right) = (tile.left(), tile.center().y, tile.right());
            let (details, warning) = self.details(frame, id);
            let label = cell(x, y - 15., 63., 30.);
            left(
                ui,
                label,
                NAMES[id.index()],
                15.,
                if id == OutputId::Recorder && on {
                    ALERT
                } else {
                    INK
                },
            );
            pill(ui, cell(x + 62., y - 11., 47., 22.), badge, color);
            let info = cell(x + 117., y - 17., r.width() - 300., 34.);
            let detail_color = if warning {
                AMBER
            } else if on {
                INK
            } else {
                DIM
            };
            let mut lines = details.lines();
            let first = lines.next().unwrap_or("");
            if let Some(second) = lines.next() {
                left(
                    ui,
                    cell(info.left(), y - 16., info.width(), 16.),
                    first,
                    12.,
                    detail_color,
                );
                left(
                    ui,
                    cell(info.left(), y, info.width(), 16.),
                    second,
                    12.,
                    detail_color,
                );
            } else {
                left(ui, info, first, 13., detail_color);
            }
            ui.interact(
                info,
                ui.make_persistent_id(("details", id)),
                egui::Sense::hover(),
            )
            .on_hover_text(details);
            let current = self.config.outputs.audio_bus(id);
            if let Some(bus) = route(ui, cell(right - 175., y - 13., 93., 26.), n, current) {
                self.control(ControlCommand::SetOutputAudioBus(id, bus));
            }
            let armed = on && self.stop.armed(id, now);
            let (text, bg) = if armed {
                ("СТОП?", Some(RED))
            } else if on {
                ("Стоп", None)
            } else {
                ("Старт", None)
            };
            let button = cell(right - 75., y - 13., 75., 26.);
            if key(ui, button, ("toggle", id), text, bg).clicked() {
                self.output(id, status);
            }
            if on && !armed {
                ui.painter()
                    .rect_filled(cell(button.left(), y - 9., 2., 18.), 1, color);
            }
        }
    }

    fn details(&self, frame: &Frame, id: OutputId) -> (String, bool) {
        let snap = &frame.snapshot;
        let (_, m) = &snap.outputs[id.index()];
        let outputs = &self.config.outputs;
        let mut warning = m.dropped_count > 0;
        let message = match id {
            OutputId::Rtmp1 | OutputId::Rtmp2 => {
                format!("{} kbps  ·  DROP {}", m.bitrate_bps / 1000, m.dropped_count)
            }
            OutputId::Recorder => {
                let rec = &snap.recording;
                let kind = match outputs.recording.container {
                    RecordingContainer::Mkv => "MKV",
                    RecordingContainer::FragmentedMp4 => "fMP4",
                };
                warning |= rec.low_space
                    || (rec.path.is_some() && rec.free_bytes < 2 * 1024 * 1024 * 1024);
                let free = if rec.path.is_some() {
                    format!("{} ГиБ своб.", rec.free_bytes >> 30)
                } else {
                    String::from("—")
                };
                format!(
                    "{kind}  {}  {} kbps\n{} МиБ  ·  {free}",
                    clock(rec.duration_ms / 1000),
                    m.bitrate_bps / 1000,
                    rec.bytes >> 20
                )
            }
            OutputId::Srt => format!(
                "{:?}  {:.0} ms  {:.2}%",
                outputs.srt.mode, snap.srt.rtt_ms, snap.srt.loss_pct
            ),
            OutputId::Ndi => outputs.ndi.sender_name.clone(),
            OutputId::Sdi => {
                let port = match outputs.sdi.target {
                    SdiOutputTarget::DeckLink { device_index, .. } => {
                        format!("DeckLink {}", device_index.saturating_add(1))
                    }
                    SdiOutputTarget::AjaCorvid {
                        device_index,
                        sdi_channel,
                        ..
                    } => format!("AJA {} · CH {sdi_channel}", device_index.saturating_add(1)),
                };
                format!(
                    "{port}   Q {}   Δ {}",
                    frame.sdi_depth, snap.sdi_drift_corrections
                )
            }
            OutputId::Hdmi => format!("Дисплей #{}", outputs.hdmi.monitor_index),
        };
        (message, warning)
    }
}
