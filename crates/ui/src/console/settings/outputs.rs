use egui::{ComboBox, DragValue, Ui};

use skmix_config::{
    DeckLinkDuplex, FrameRate, OutputsConfig, SdiOutputTarget as Target, SdiPixelFormat,
};
use skmix_core::{AudioBusId, OutputId};

use super::{
    devices, field, group, path, profiles, secret, select, text_input, Frame, HdmiMonitor,
    Settings, AMBER, DIM, SDI_LOCK,
};

const NAMES: [&str; 7] = ["RTMP 1", "RTMP 2", "REC", "SRT", "NDI", "SDI", "HDMI"];

impl Settings {
    pub(super) fn sdi_locked(&self, frame: &Frame) -> bool {
        let id = OutputId::Sdi;
        profiles::active(
            &self.draft.outputs,
            id,
            &frame.snapshot.outputs[id.index()].0,
        )
    }

    pub(super) fn outputs(
        &mut self,
        ui: &mut Ui,
        frame: &Frame,
        monitors: &[HdmiMonitor],
        started: &OutputsConfig,
    ) {
        self.project(ui, frame);
        self.select_output(ui);
        let status = &frame.snapshot.outputs[self.output.index()].0;
        if profiles::active(&self.draft.outputs, self.output, status) {
            match self.output {
                OutputId::Sdi => {
                    ui.colored_label(AMBER, SDI_LOCK);
                }
                OutputId::Hdmi => {
                    ui.colored_label(
                        DIM,
                        "Смена дисплея и звука HDMI применяется сразу после сохранения.",
                    );
                }
                id => {
                    let live = profiles::label(started, id);
                    ui.add(egui::Label::new(format!("Сейчас · {live}")).truncate())
                        .on_hover_text(live);
                    ui.colored_label(AMBER, "Параметры ниже применятся при следующем запуске выхода. Аудиошина меняется сразу.");
                }
            }
        }
        self.fields(ui, frame, monitors);
        group(ui, "Запуск и остановка выполняются с панели выходов");
    }

    fn project(&mut self, ui: &mut Ui, frame: &Frame) {
        let project = &mut self.draft.project;
        field(ui, "Проект", |ui| {
            ui.label("1920 × 1080");
            select(
                ui,
                "fps",
                &mut project.fps,
                &[
                    (FrameRate::Fps25, "25p"),
                    (FrameRate::Fps30, "30p"),
                    (FrameRate::Fps50, "50p"),
                    (FrameRate::Fps60, "60p"),
                ],
            );
            ui.colored_label(DIM, "Формат проекта применяется при перезапуске");
        });
        let mut slate = project.slate_image_path.clone().unwrap_or_default();
        path(ui, "Заглушка PNG", &mut slate);
        project.slate_image_path = (!slate.as_os_str().is_empty()).then_some(slate);
        devices::cpal(
            ui,
            "Внешний вход",
            &mut self.draft.audio.external_device_name,
            &frame.devices.audio_in,
            "Системный",
        );
        field(ui, "Цели LUFS", |ui| {
            for (bus, name) in self.draft.audio.buses.iter_mut().zip(["Master", "A", "B"]) {
                ui.label(name);
                ui.add(
                    DragValue::new(&mut bus.target_lufs)
                        .range(-36.0..=-6.0)
                        .speed(0.1)
                        .fixed_decimals(1),
                );
            }
            for (name, target) in [("EBU  −23", -23.), ("Stream  −14", -14.)] {
                if ui.button(name).clicked() {
                    for bus in &mut self.draft.audio.buses {
                        bus.target_lufs = target;
                    }
                }
            }
        });
        ui.separator();
    }

    fn select_output(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for id in OutputId::ALL {
                if ui
                    .add_sized(
                        [118., 32.],
                        egui::Button::new(NAMES[id.index()]).selected(self.output == id),
                    )
                    .clicked()
                {
                    self.output = id;
                    self.shown = false;
                }
            }
        });
    }

    fn fields(&mut self, ui: &mut Ui, frame: &Frame, monitors: &[HdmiMonitor]) {
        let lock_sdi = self.sdi_locked(frame);
        ui.push_id(self.output, |ui| {
            let outputs = &mut self.draft.outputs;
            let mut bus = outputs.audio_bus(self.output);
            field(ui, "Аудиошина", |ui| {
                select(
                    ui,
                    "bus",
                    &mut bus,
                    &[
                        (AudioBusId::Master, "Master"),
                        (AudioBusId::BusA, "Bus A"),
                        (AudioBusId::BusB, "Bus B"),
                    ],
                );
            });
            outputs.set_audio_bus(self.output, bus);
            match self.output {
                OutputId::Rtmp1 | OutputId::Rtmp2 => {
                    let sink = &mut outputs.rtmp[self.output.index()];
                    field(ui, "Название", |ui| {
                        text_input(ui, &mut sink.name, 360.);
                    });
                    field(ui, "RTMP / RTMPS URL", |ui| {
                        text_input(ui, &mut sink.url, 590.);
                    });
                    field(ui, "Ключ трансляции", |ui| {
                        secret(ui, &mut sink.stream_key, self.shown);
                        ui.checkbox(&mut self.shown, "Показать");
                    });
                    field(ui, "Тайм-аут", |ui| {
                        ui.add(DragValue::new(&mut sink.rw_timeout_ms).suffix(" мс"));
                    });
                }
                OutputId::Recorder => {
                    let rec = &mut outputs.recording;
                    path(ui, "Папка записи", &mut rec.output_dir);
                    field(ui, "Шаблон имени", |ui| {
                        text_input(ui, &mut rec.filename_template, 460.);
                    });
                    field(ui, "Резерв на диске", |ui| {
                        ui.add(DragValue::new(&mut rec.min_free_space_mb).suffix(" МиБ"));
                    });
                }
                OutputId::Srt => {
                    let s = &mut outputs.srt;
                    devices::srt(
                        ui,
                        &mut s.mode,
                        &mut s.address,
                        &mut s.port,
                        &mut s.latency_ms,
                        &mut s.passphrase,
                        &mut s.stream_id,
                    );
                }
                OutputId::Ndi => field(ui, "Имя отправителя", |ui| {
                    text_input(ui, &mut outputs.ndi.sender_name, 450.);
                }),
                OutputId::Sdi => {
                    ui.add_enabled_ui(!lock_sdi, |ui| {
                        sdi(ui, &frame.devices, &mut outputs.sdi.target);
                    });
                }
                OutputId::Hdmi => {
                    let sink = &mut outputs.hdmi;
                    field(ui, "Дисплей", |ui| {
                        ComboBox::from_id_salt("monitor")
                            .width(460.)
                            .selected_text(format!("Дисплей #{}", sink.monitor_index))
                            .show_ui(ui, |ui| {
                                for m in monitors {
                                    let caption = format!(
                                        "#{}    {}    {}×{}   {}",
                                        m.index,
                                        m.name.as_deref().unwrap_or(""),
                                        m.size.width,
                                        m.size.height,
                                        if m.primary { "Основной" } else { "" }
                                    );
                                    ui.selectable_value(&mut sink.monitor_index, m.index, caption);
                                }
                            });
                    });
                    devices::cpal(
                        ui,
                        "Звук HDMI",
                        &mut sink.audio_device_name,
                        &frame.devices.audio_out,
                        "Отключён",
                    );
                }
            }
        });
    }
}

fn sdi(ui: &mut Ui, devices: &crate::Devices, target: &mut Target) {
    let mut is_aja = matches!(target, Target::AjaCorvid { .. });
    let prior = is_aja;
    field(ui, "Адаптер", |ui| {
        select(
            ui,
            "target",
            &mut is_aja,
            &[(false, "DeckLink"), (true, "AJA Corvid")],
        );
    });
    if prior != is_aja {
        *target = if is_aja {
            Target::AjaCorvid {
                device_index: crate::policy::UNASSIGNED,
                device_serial: None,
                sdi_channel: 1,
                pixel_format: SdiPixelFormat::Uyvy8,
                preroll_frames: 3,
            }
        } else {
            Target::DeckLink {
                device_index: crate::policy::UNASSIGNED,
                device_persistent_id: None,
                duplex_mode: DeckLinkDuplex::Half,
                pixel_format: SdiPixelFormat::Uyvy8,
                preroll_frames: 3,
            }
        };
    }
    let depth = match target {
        Target::DeckLink {
            device_index,
            device_persistent_id,
            duplex_mode,
            pixel_format,
            preroll_frames,
        } => {
            devices::deck(ui, devices, device_index, device_persistent_id);
            devices::duplex(ui, duplex_mode);
            devices::pixel(ui, pixel_format);
            preroll_frames
        }
        Target::AjaCorvid {
            device_index,
            device_serial,
            sdi_channel,
            pixel_format,
            preroll_frames,
        } => {
            devices::aja(ui, devices, device_index, device_serial, sdi_channel);
            devices::pixel(ui, pixel_format);
            preroll_frames
        }
    };
    field(ui, "Буфер SDI", |ui| {
        ui.add(DragValue::new(depth).range(2..=5).suffix(" кадр."));
    });
}
