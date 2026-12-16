use egui::{ComboBox, DragValue, Ui};
use skmix_config::{
    AppConfig, LatencyPreset as Delay, RateControl as Rate, RecordingContainer as Container,
    RecordingMode, VideoBackend as Backend, VideoEncodeProfile as Profile, VIDEO_KBPS,
};

use super::{field, group, select, text_input, AMBER, DIM};
use crate::Devices;

const MODES: [(Rate, &str); 4] = [
    (Rate::Cbr, "CBR"),
    (Rate::Vbr, "VBR"),
    (Rate::Crf, "CRF"),
    (Rate::Cqp, "CQP"),
];

fn name(backend: Backend) -> &'static str {
    match backend {
        Backend::Auto => "Авто",
        Backend::Nvenc => "NVENC",
        Backend::Qsv => "QSV",
        Backend::Amf => "AMF",
        Backend::MediaFoundation => "MF H.264",
        Backend::Vaapi => "VA-API",
        Backend::X264 => "x264",
    }
}

fn preset(p: &mut Profile, delay: Delay) {
    let (bframes, lookahead, aq, level) = match delay {
        Delay::Low => (0, 0, 0, 0),
        Delay::Balanced => (2, 15, 2, 1),
        Delay::MaxQuality => (3, 32, 3, 2),
    };
    let values = match p.backend {
        Backend::Nvenc => ["p4", "p5", "p7"],
        Backend::Amf | Backend::MediaFoundation | Backend::Vaapi => {
            ["speed", "balanced", "quality"]
        }
        Backend::Auto | Backend::Qsv | Backend::X264 => ["veryfast", "fast", "medium"],
    };
    p.preset = values[level].into();
    p.bframes = bframes;
    p.lookahead_frames = lookahead;
    p.aq_mode = aq;
    p.multipass = delay == Delay::MaxQuality && p.backend == Backend::Nvenc;
}

fn optional(ui: &mut Ui, title: &str, v: &mut Option<u32>, start: u32) {
    field(ui, title, |ui| {
        let mut enabled = v.is_some();
        if ui.checkbox(&mut enabled, "").changed() {
            *v = enabled.then_some(start);
        }
        if let Some(value) = v {
            ui.add(DragValue::new(value).speed(50.).suffix(" kbps"));
        }
    });
}

fn backend(ui: &mut Ui, p: &mut Profile, devices: &Devices, delay: Delay) {
    let prior = p.backend;
    field(ui, "Кодировщик", |ui| {
        ComboBox::from_id_salt("backend")
            .selected_text(name(p.backend))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut p.backend, Backend::Auto, name(Backend::Auto))
                    .on_hover_text("Первый доступный аппаратный кодировщик или x264");
                for &backend in &devices.encoders {
                    if backend != Backend::Auto {
                        ui.selectable_value(&mut p.backend, backend, name(backend))
                            .on_hover_ui(|ui| {
                                let modes = MODES
                                    .into_iter()
                                    .filter(|(mode, _)| backend.supports_rate_control(*mode))
                                    .map(|(_, label)| label)
                                    .collect::<Vec<_>>();
                                ui.label(modes.join(" · "));
                            });
                    }
                }
                if devices.encoders.is_empty() {
                    ui.label("Обновите список устройств");
                }
            });
    });
    if p.backend != Backend::Auto && !devices.scanning && !devices.encoders.contains(&p.backend) {
        ui.colored_label(AMBER, "Кодировщик не обнаружен");
    }
    if prior != p.backend {
        preset(p, delay);
    }
}

fn bitrate(ui: &mut Ui, p: &mut Profile, stream: bool) {
    let before = (p.bitrate_kbps, p.rate_control, p.manual_vbv);
    field(ui, "Управление", |ui| {
        let current = MODES
            .iter()
            .find(|(mode, _)| *mode == p.rate_control)
            .map_or("—", |(_, label)| *label);
        ComboBox::from_id_salt("rate")
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (mode, label) in MODES {
                    if p.backend.supports_rate_control(mode) {
                        ui.selectable_value(&mut p.rate_control, mode, label);
                    }
                }
            });
    });
    field(ui, "Битрейт", |ui| {
        let response = ui.add_enabled(
            matches!(p.rate_control, Rate::Cbr | Rate::Vbr),
            DragValue::new(&mut p.bitrate_kbps)
                .range(VIDEO_KBPS)
                .speed(50.)
                .suffix(" kbps"),
        );
        if stream {
            super::super::lab::mark(&response, "quality-rate");
        }
    });
    if p.rate_control == Rate::Cbr {
        field(ui, "Макс. битрейт", |ui| {
            ui.label(format!("{} kbps", p.bitrate_kbps));
            ui.checkbox(&mut p.manual_vbv, "Ручной VBV");
        });
        if before != (p.bitrate_kbps, p.rate_control, p.manual_vbv) {
            // DragValue already constrains the displayed rate to VIDEO_KBPS.
            let _ = p.set_bitrate_kbps(p.bitrate_kbps);
        }
        field(ui, "Буфер VBV", |ui| {
            if p.manual_vbv {
                let limit = p.cbr_buffer_limit();
                let value = p.vbv_buffer_kbps.get_or_insert(p.bitrate_kbps);
                ui.add(
                    DragValue::new(value)
                        .speed(50.)
                        .range(500..=limit)
                        .suffix(" kbps"),
                );
                ui.label(format!("≤ {limit}"));
            } else {
                ui.label(format!("{} kbps", p.bitrate_kbps));
            }
        });
        return;
    }
    optional(ui, "Макс. битрейт", &mut p.max_bitrate_kbps, p.bitrate_kbps);
    let start = p.cbr_buffer_limit();
    optional(ui, "Буфер VBV", &mut p.vbv_buffer_kbps, start);
}

fn profile(ui: &mut Ui, p: &mut Profile, devices: &Devices, delay: Delay, stream: bool) {
    backend(ui, p, devices, delay);
    bitrate(ui, p, stream);
    field(ui, "CRF / QP", |ui| {
        let mut enabled = p.crf.is_some();
        if ui.checkbox(&mut enabled, "").changed() {
            p.crf = enabled.then_some(20.);
        }
        if let Some(value) = &mut p.crf {
            ui.add(
                DragValue::new(value)
                    .range(0.0..=51.0)
                    .speed(if p.rate_control == Rate::Cqp { 1. } else { 0.1 }),
            );
        }
    });
    field(ui, "Preset", |ui| text_input(ui, &mut p.preset, 142.));
    field(ui, "Ключевой кадр", |ui| {
        ui.add(DragValue::new(&mut p.keyint_sec).range(1..=10).suffix(" с"));
    });
    field(ui, "B-кадры", |ui| {
        ui.add(DragValue::new(&mut p.bframes).range(0..=4));
    });
    field(ui, "Lookahead", |ui| {
        ui.add(DragValue::new(&mut p.lookahead_frames).range(0..=60));
    });
    field(ui, "AQ / Multipass", |ui| {
        ui.add(DragValue::new(&mut p.aq_mode).range(0..=3));
        ui.checkbox(&mut p.multipass, "Multipass");
    });
}

pub(super) fn editor(ui: &mut Ui, cfg: &mut AppConfig, devices: &Devices) {
    let enc = &mut cfg.encode;
    let prior = enc.latency_preset;
    field(ui, "Профиль задержки", |ui| {
        select(
            ui,
            "delay",
            &mut enc.latency_preset,
            &[
                (Delay::Low, "Low"),
                (Delay::Balanced, "Balanced"),
                (Delay::MaxQuality, "MaxQuality"),
            ],
        );
        ui.label("AAC");
        ui.add(
            DragValue::new(&mut cfg.audio.aac_bitrate_kbps)
                .range(128..=320)
                .suffix(" kbps"),
        );
    });
    if prior != enc.latency_preset {
        preset(&mut enc.stream, enc.latency_preset);
        if let RecordingMode::Independent(p) = &mut enc.recording_mode {
            preset(p, enc.latency_preset);
        }
    }
    let mut own = matches!(enc.recording_mode, RecordingMode::Independent(_));
    let before = own;
    field(ui, "Запись", |ui| {
        select(
            ui,
            "mode",
            &mut own,
            &[(false, "SameAsStream"), (true, "Independent")],
        );
        select(
            ui,
            "container",
            &mut cfg.outputs.recording.container,
            &[(Container::Mkv, "MKV"), (Container::FragmentedMp4, "fMP4")],
        );
    });
    if own != before {
        enc.recording_mode = if own {
            RecordingMode::Independent(enc.stream.clone())
        } else {
            RecordingMode::SameAsStream
        };
    }
    ui.separator();
    ui.columns(2, |columns| {
        group(&mut columns[0], "ЭФИР");
        profile(
            &mut columns[0],
            &mut enc.stream,
            devices,
            enc.latency_preset,
            true,
        );
        group(&mut columns[1], "ЗАПИСЬ");
        if let RecordingMode::Independent(p) = &mut enc.recording_mode {
            profile(&mut columns[1], p, devices, enc.latency_preset, false);
        } else {
            columns[1].colored_label(
                DIM,
                "Общий видеопоток эфира. Шину звука выберите на выходе REC.",
            );
        }
    });
}
