use egui::{ComboBox, DragValue, Ui};
use skmix_config::{
    AppConfig, DitherMode, FrameRate, LatencyPreset as Delay, RateControl as Rate,
    RecordingContainer as Container, RecordingMode, StreamFpsMode as Fps, VideoBackend as Backend,
    VideoEncodeProfile as Profile, VIDEO_KBPS,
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
    p.apply_latency_preset(delay);
}

fn optional(ui: &mut Ui, title: &'static str, v: &mut Option<u32>, start: u32) {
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

fn stream_rate(ui: &mut Ui, mode: &mut Fps, fps: FrameRate) {
    // A legacy Blend session keeps its value until an operator deliberately
    // selects a standard mode. Opening the form must never rewrite the draft.
    field(ui, "Частота эфира", |ui| {
        ui.selectable_value(
            mode,
            Fps::ProjectNative,
            format!("{}p · Native", fps.fps_num()),
        )
        .on_hover_text("Все кадры Program");
        if Fps::HalfRateDecimate.supports(fps) {
            ui.selectable_value(
                mode,
                Fps::HalfRateDecimate,
                format!("{}p · Decimate", fps.fps_num() / 2),
            )
            .on_hover_text("Первый кадр каждой пары, без смешивания");
        }
        ui.colored_label(DIM, "После перезапуска");
    });
    if *mode == Fps::HalfRateBlend {
        ui.colored_label(
            AMBER,
            "В сессии сохранён экспериментальный GPU Blend. Возможны двойные контуры на движении.",
        );
    }
    if !mode.supports(fps) {
        ui.colored_label(AMBER, "Для этой частоты проекта выберите Native.");
    } else if *mode == Fps::HalfRateBlend {
        ui.colored_label(
            AMBER,
            "Для эфира выберите Native или Decimate, сохраните настройки и перезапустите SKMIX.",
        );
    }
}

fn dither(ui: &mut Ui, mode: &mut DitherMode) {
    field(ui, "Дизеринг GPU", |ui| {
        select(
            ui,
            "dither",
            mode,
            &[
                (DitherMode::Off, "Выкл."),
                (DitherMode::StaticOrdered, "Статический"),
            ],
        );
        ui.colored_label(DIM, "После перезапуска")
            .on_hover_text("Матрица Байера 4×4. Для эфира рекомендуется от 10 Мбит/с.");
    });
}

pub(super) fn editor(ui: &mut Ui, cfg: &mut AppConfig, devices: &Devices) {
    let enc = &mut cfg.encode;
    stream_rate(ui, &mut enc.stream_fps_mode, cfg.project.fps);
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
                (Delay::SportsDetail, "Спорт · детализация"),
            ],
        );
        ui.label("AAC");
        ui.add(
            DragValue::new(&mut cfg.audio.aac_bitrate_kbps)
                .range(128..=320)
                .suffix(" kbps"),
        );
    });
    if prior != enc.latency_preset && enc.latency_preset == Delay::SportsDetail {
        enc.apply_sports_detail();
    } else if prior != enc.latency_preset {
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
        dither(&mut columns[0], &mut enc.stream_dither);
        profile(
            &mut columns[0],
            &mut enc.stream,
            devices,
            enc.latency_preset,
            true,
        );
        group(&mut columns[1], "ЗАПИСЬ");
        if let RecordingMode::Independent(p) = &mut enc.recording_mode {
            dither(&mut columns[1], &mut enc.record_dither);
            profile(&mut columns[1], p, devices, enc.latency_preset, false);
        } else {
            columns[1].colored_label(
                DIM,
                "Общий видеопоток эфира. Шину звука выберите на выходе REC.",
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use egui::{CentralPanel, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Shape};

    use super::*;

    fn draw(
        ctx: &Context,
        mode: &mut Fps,
        fps: FrameRate,
        click: Option<(Pos2, bool)>,
    ) -> Vec<(String, Pos2)> {
        let mut input = RawInput::default();
        if let Some((pos, pressed)) = click {
            input.events.push(Event::PointerMoved(pos));
            input.events.push(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        let output = ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| stream_rate(ui, mode, fps));
        });
        output
            .shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect().center(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn shared_recording_hides_its_own_gpu_dither_without_resetting_it() {
        let mut cfg = AppConfig::default();
        cfg.encode.stream_dither = DitherMode::StaticOrdered;
        cfg.encode.record_dither = DitherMode::Off;
        for expected in [2, 1] {
            let before = cfg.encode.clone();
            let output = Context::default().run(RawInput::default(), |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    editor(ui, &mut cfg, &Devices::default());
                });
            });
            let controls = output.shapes.iter().filter(
                |s| matches!(&s.shape, Shape::Text(t) if t.galley.text() == "Дизеринг GPU"),
            );
            assert_eq!(controls.count(), expected);
            assert_eq!(cfg.encode, before);
            cfg.encode.recording_mode = RecordingMode::SameAsStream;
        }
    }

    #[test]
    fn normal_controls_only_offer_native_and_supported_decimation() {
        for fps in FrameRate::ALL {
            let mut mode = Fps::ProjectNative;
            let labels = draw(&Context::default(), &mut mode, fps, None);
            assert!(labels.iter().any(|(s, _)| s.ends_with("· Native")));
            assert_eq!(
                labels.iter().any(|(s, _)| s.ends_with("· Decimate")),
                fps.fps_num() >= 50
            );
            assert!(!labels.iter().any(|(s, _)| s.contains("Blend")));
            assert_eq!(mode, Fps::ProjectNative);
        }
    }

    #[test]
    fn legacy_blend_is_retained_until_a_standard_mode_is_clicked() {
        for (fps, target, label) in [
            (FrameRate::Fps50, Fps::HalfRateDecimate, "25p · Decimate"),
            (FrameRate::Fps60, Fps::ProjectNative, "60p · Native"),
            // A project-rate edit must also require an explicit choice.
            (FrameRate::Fps25, Fps::ProjectNative, "25p · Native"),
        ] {
            let ctx = Context::default();
            let mut mode = Fps::HalfRateBlend;
            let labels = draw(&ctx, &mut mode, fps, None);
            assert_eq!(mode, Fps::HalfRateBlend);
            assert!(labels
                .iter()
                .any(|(s, _)| s.contains("экспериментальный GPU Blend")));
            let (_, pos) = labels.iter().find(|(s, _)| s == label).unwrap();
            for pressed in [true, false] {
                draw(&ctx, &mut mode, fps, Some((*pos, pressed)));
            }
            assert_eq!(mode, target);
            let updated = draw(&ctx, &mut mode, fps, None);
            assert!(!updated.iter().any(|(s, _)| s.contains("Blend")));
        }
    }
}
