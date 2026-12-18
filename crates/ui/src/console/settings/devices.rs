use egui::{ComboBox, DragValue, Ui};

use skmix_config::{
    CapturePixelPref as Capture, DeckLinkDuplex as Duplex, FrameRate, InputChannelConfig,
    InputSourceConfig as Source, SdiPixelFormat as Pixel, SecretString, SrtMode,
};
use skmix_core::ChannelId;

use super::{field, group, path, secret, select, text_input, Console, AMBER, DIM};
use crate::Devices;

fn name(source: &Source) -> &'static str {
    match source {
        Source::Disabled => "Отключён",
        Source::TestPattern { .. } => "TestPattern",
        Source::Png { .. } => "PNG",
        Source::Mp4Loop { .. } => "MP4 Loop",
        Source::H264Stream { .. } => "H.264 Stream",
        Source::Ndi { .. } => "NDI",
        Source::Srt { .. } => "SRT",
        Source::DeckLink { .. } => "DeckLink",
        Source::AjaCorvid { .. } => "AJA Corvid",
        Source::CaptureDevice { .. } => "Устройство захвата",
    }
}

pub(super) fn sources(fps: u32) -> [Source; 10] {
    [
        Source::Disabled,
        Source::TestPattern {
            width: 1920,
            height: 1080,
            fps,
            tone_hz: 1000,
        },
        Source::Png {
            path: std::path::PathBuf::default(),
        },
        Source::Mp4Loop {
            path: std::path::PathBuf::default(),
            hw_decode: true,
        },
        Source::H264Stream {
            url: String::new(),
            rw_timeout_ms: 5000,
            hw_decode: true,
        },
        Source::Ndi {
            source_name: String::new(),
            allow_low_bandwidth: false,
        },
        Source::Srt {
            mode: SrtMode::Caller,
            address: "127.0.0.1".into(),
            port: 9000,
            latency_ms: 120,
            passphrase: None,
            stream_id: None,
        },
        Source::DeckLink {
            device_index: crate::policy::UNASSIGNED,
            device_persistent_id: None,
            duplex_mode: Duplex::Half,
            pixel_format: Pixel::Uyvy8,
        },
        Source::AjaCorvid {
            device_index: crate::policy::UNASSIGNED,
            device_serial: None,
            sdi_channel: 1,
            multi_format: true,
            pixel_format: Pixel::Uyvy8,
        },
        Source::CaptureDevice {
            device_name_or_id: String::new(),
            audio_device_name: None,
            preferred_format: Capture::AutoUncompressedFirst,
            width: 1920,
            height: 1080,
            fps,
        },
    ]
}

fn dimensions(ui: &mut Ui, width: &mut u32, height: &mut u32, fps: &mut u32) {
    field(ui, "Формат", |ui| {
        ui.add(DragValue::new(width).range(1..=8192));
        ui.label("×");
        ui.add(DragValue::new(height).range(1..=4320));
        ui.label("при");
        ui.add(DragValue::new(fps).range(1..=240).suffix(" fps"));
    });
}

pub(super) fn cpal(
    ui: &mut Ui,
    label: &'static str,
    value: &mut Option<String>,
    options: &[String],
    none: &str,
) {
    field(ui, label, |ui| {
        ComboBox::from_id_salt(label)
            .width(508.)
            .selected_text(value.as_deref().unwrap_or(none))
            .show_ui(ui, |ui| {
                ui.selectable_value(value, None, none);
                for item in options {
                    ui.selectable_value(value, Some(item.clone()), item);
                }
            });
    });
}

fn capture(ui: &mut Ui, source: &mut Source, devices: &Devices) {
    let Source::CaptureDevice {
        device_name_or_id,
        audio_device_name,
        preferred_format,
        width,
        height,
        fps,
    } = source
    else {
        return;
    };
    field(ui, "Видеоустройство", |ui| {
        let title = devices
            .capture
            .iter()
            .find(|item| item.1 == *device_name_or_id)
            .map_or(device_name_or_id.as_str(), |item| item.0.as_str());
        ComboBox::from_id_salt("capture")
            .width(494.)
            .selected_text(if title.is_empty() {
                "Выберите устройство"
            } else {
                title
            })
            .show_ui(ui, |ui| {
                for (name, id) in &devices.capture {
                    ui.selectable_value(device_name_or_id, id.clone(), name);
                }
            });
    });
    field(ui, "Идентификатор", |ui| {
        text_input(ui, device_name_or_id, 494.);
    });
    cpal(
        ui,
        "Звук",
        audio_device_name,
        &devices.audio_in,
        "Системный",
    );
    field(ui, "Захват", |ui| {
        select(
            ui,
            "pixel",
            preferred_format,
            &[
                (Capture::AutoUncompressedFirst, "Авто"),
                (Capture::Nv12, "NV12"),
                (Capture::Yuy2, "YUY2"),
                (Capture::Mjpeg, "MJPEG"),
            ],
        );
    });
    dimensions(ui, width, height, fps);
}

pub(super) fn deck(ui: &mut Ui, devices: &Devices, index: &mut u32, id: &mut Option<i64>) {
    field(ui, "Порт DeckLink", |ui| {
        let found = devices
            .decklink
            .iter()
            .find(|(_, i, p, _)| id.map_or(*i == *index, |k| *p == Some(k)));
        let title = found.map_or_else(
            || {
                if *index == crate::policy::UNASSIGNED {
                    "Выберите свободный порт".to_owned()
                } else {
                    format!("Порт #{} · нет в списке", *index)
                }
            },
            |v| v.0.clone(),
        );
        ComboBox::from_id_salt("port")
            .width(410.)
            .selected_text(title)
            .show_ui(ui, |ui| {
                if devices.decklink.is_empty() {
                    ui.label("Список пуст. Обновите устройства.");
                }
                for (name, device, pid, busy) in &devices.decklink {
                    let text = if *busy {
                        format!("{name} · занят")
                    } else {
                        name.clone()
                    };
                    if ui
                        .add_enabled(!*busy, egui::Button::new(text).selected(*index == *device))
                        .clicked()
                    {
                        *index = *device;
                        *id = *pid;
                    }
                }
            });
        if found.is_some_and(|item| item.3) {
            ui.colored_label(AMBER, "Занят");
        }
    });
}

pub(super) fn aja(
    ui: &mut Ui,
    devices: &Devices,
    index: &mut u32,
    serial: &mut Option<String>,
    channel: &mut u8,
) {
    field(ui, "Плата AJA", |ui| {
        let found = devices.aja.iter().find(|(_, i, _, _)| i == index);
        let title = found.map_or("Выберите устройство", |v| v.0.as_str());
        ComboBox::from_id_salt("board")
            .width(410.)
            .selected_text(title)
            .show_ui(ui, |ui| {
                for (name, device, id, count) in &devices.aja {
                    if ui.selectable_label(*device == *index, name).clicked() {
                        *index = *device;
                        serial.clone_from(id);
                        *channel = (*channel).min((*count).clamp(1, 8));
                    }
                }
            });
    });
    field(ui, "Канал SDI", |ui| {
        let count = devices
            .aja
            .iter()
            .find(|v| v.1 == *index)
            .map_or(8, |v| v.3.clamp(1, 8));
        ComboBox::from_id_salt("channel")
            .selected_text(channel.to_string())
            .show_ui(ui, |ui| {
                for n in 1..=count {
                    ui.selectable_value(channel, n, n.to_string());
                }
            });
    });
}

pub(super) fn pixel(ui: &mut Ui, format: &mut Pixel) {
    field(ui, "Пиксельный формат", |ui| {
        select(
            ui,
            "depth",
            format,
            &[
                (Pixel::Uyvy8, "UYVY · 8 bit"),
                (Pixel::V210, "V210 · 10 bit"),
            ],
        );
    });
}

pub(super) fn duplex(ui: &mut Ui, mode: &mut Duplex) {
    field(ui, "Профиль порта", |ui| {
        select(
            ui,
            "duplex",
            mode,
            &[(Duplex::Half, "Half duplex"), (Duplex::Full, "Full duplex")],
        );
    });
}

pub(super) fn srt(
    ui: &mut Ui,
    mode: &mut SrtMode,
    address: &mut String,
    port: &mut u16,
    latency: &mut u32,
    passphrase: &mut Option<SecretString>,
    stream_id: &mut Option<String>,
) {
    field(ui, "Режим", |ui| {
        select(
            ui,
            "mode",
            mode,
            &[(SrtMode::Caller, "Caller"), (SrtMode::Listener, "Listener")],
        );
    });
    field(ui, "Адрес и порт", |ui| {
        text_input(ui, address, 315.);
        ui.add(DragValue::new(port).range(1..=u16::MAX));
    });
    field(ui, "Задержка", |ui| {
        ui.add(DragValue::new(latency).suffix(" мс"));
    });
    field(ui, "Passphrase", |ui| {
        let mut key = passphrase.clone().unwrap_or_default();
        secret(ui, &mut key, false);
        *passphrase = (!key.expose_secret().is_empty()).then_some(key);
        ui.colored_label(DIM, "10–79 символов");
    });
    field(ui, "Stream ID", |ui| {
        let mut id = stream_id.clone().unwrap_or_default();
        text_input(ui, &mut id, 435.);
        *stream_id = (!id.is_empty()).then_some(id);
    });
}

pub(super) fn input(
    ui: &mut Ui,
    input: &mut InputChannelConfig,
    fps: FrameRate,
    devices: &Devices,
) {
    field(ui, "Название", |ui| {
        text_input(ui, &mut input.label, 390.);
    });
    field(ui, "Источник", |ui| {
        ComboBox::from_id_salt("kind")
            .width(242.)
            .selected_text(name(&input.source))
            .show_ui(ui, |ui| {
                for choice in sources(fps.fps_num()) {
                    let selected = name(&choice) == name(&input.source);
                    if ui.selectable_label(selected, name(&choice)).clicked() && !selected {
                        input.source = choice;
                    }
                }
            });
        ui.label("Звук");
        let tracks = |i: u8| format!("{}–{}", i * 2 + 1, i * 2 + 2);
        ComboBox::from_id_salt("pair")
            .width(85.)
            .selected_text(tracks(input.audio_channel_pair))
            .show_ui(ui, |ui| {
                for id in 0..8 {
                    ui.selectable_value(&mut input.audio_channel_pair, id, tracks(id));
                }
            });
    });
    group(ui, name(&input.source));
    source_fields(ui, &mut input.source, devices);
}

fn source_fields(ui: &mut Ui, source: &mut Source, devices: &Devices) {
    match source {
        Source::Disabled => {
            ui.colored_label(DIM, "На этом канале будет показана заглушка.");
        }
        Source::TestPattern {
            width,
            height,
            fps,
            tone_hz,
        } => {
            dimensions(ui, width, height, fps);
            field(ui, "Тестовый тон", |ui| {
                ui.add(DragValue::new(tone_hz).range(0..=23_999).suffix(" Гц"));
            });
        }
        Source::Png { path: p } => path(ui, "Файл PNG", p),
        Source::Mp4Loop { path: p, hw_decode } => {
            path(ui, "Файл MP4", p);
            field(ui, "Декодирование", |ui| {
                ui.checkbox(hw_decode, "Аппаратное");
            });
        }
        Source::H264Stream {
            url,
            rw_timeout_ms,
            hw_decode,
        } => {
            field(ui, "URL", |ui| text_input(ui, url, 625.));
            field(ui, "Тайм-аут", |ui| {
                ui.add(DragValue::new(rw_timeout_ms).suffix(" мс"));
            });
            field(ui, "Декодирование", |ui| {
                ui.checkbox(hw_decode, "Аппаратное");
            });
        }
        Source::Ndi {
            source_name,
            allow_low_bandwidth,
        } => {
            field(ui, "В сети", |ui| {
                ComboBox::from_id_salt("ndi")
                    .width(510.)
                    .selected_text("Выбрать обнаруженный источник")
                    .show_ui(ui, |ui| {
                        if devices.ndi.is_empty() {
                            ui.label("Источники не найдены");
                        }
                        for item in &devices.ndi {
                            ui.selectable_value(source_name, item.clone(), item);
                        }
                    });
            });
            field(ui, "Имя NDI", |ui| text_input(ui, source_name, 495.));
            field(ui, "Поток", |ui| {
                ui.checkbox(allow_low_bandwidth, "Разрешить низкий битрейт");
            });
        }
        Source::Srt {
            mode,
            address,
            port,
            latency_ms,
            passphrase,
            stream_id,
        } => srt(ui, mode, address, port, latency_ms, passphrase, stream_id),
        Source::DeckLink {
            device_index,
            device_persistent_id,
            duplex_mode,
            pixel_format,
        } => {
            deck(ui, devices, device_index, device_persistent_id);
            duplex(ui, duplex_mode);
            pixel(ui, pixel_format);
        }
        Source::AjaCorvid {
            device_index,
            device_serial,
            sdi_channel,
            multi_format,
            pixel_format,
        } => {
            aja(ui, devices, device_index, device_serial, sdi_channel);
            field(ui, "Формат", |ui| {
                ui.checkbox(multi_format, "Multi-format");
            });
            pixel(ui, pixel_format);
        }
        Source::CaptureDevice { .. } => capture(ui, source, devices),
    }
}

impl Console {
    pub(crate) fn select_decklink(&mut self, channel: ChannelId, index: u32, devices: &Devices) {
        if let Some((_, device, persistent, _)) =
            devices.decklink.iter().find(|v| v.1 == index && !v.3)
        {
            let mut input = self.config.inputs[channel.index()].clone();
            input.source = Source::DeckLink {
                device_index: *device,
                device_persistent_id: *persistent,
                duplex_mode: Duplex::Half,
                pixel_format: Pixel::Uyvy8,
            };
            self.rehearse_input(channel, input);
        } else {
            self.notify("Указанный порт DeckLink недоступен".into());
        }
    }
}
