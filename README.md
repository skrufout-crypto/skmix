# SKMIX

[![Workspace CI](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml/badge.svg)](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml)

SKMIX — Rust-проект для спортивных трансляций с четырьмя входами и прямым переключением программы. [Микшер и стереотракт](docs/color_and_audio_pipeline.md) формируют Program 1080p и звук 48 кГц на общей шкале времени. [Кодирование и выходы](docs/encoding_quality.md) поддерживают два независимых RTMP/RTMPS, запись MKV или фрагментированного MP4, SRT и NDI. Приложение запускается с [пультом оператора](docs/user_guide.md) или в автономном режиме `--headless`. Оба режима читают один формат сессии.

| Флаг пакета `inputs` | Источники | Подготовка |
|---|---|---|
| `--no-default-features` | Тестовая таблица и PNG | Rust и системный линкер |
| `ffmpeg` | Циклический MP4 и потоки H.264 | [FFmpeg и libclang](docs/build_ffmpeg.md) |
| `ndi` | Поиск и приём NDI, выбор стереопары | [NDI Runtime 6](docs/sdk_ndi_srt.md#ndi-6) при запуске источника |
| `srt` | H.264 и AAC по SRT, шифрование и переподключение | [Haivision libsrt 1.5.x](docs/sdk_ndi_srt.md#srt-15x), автоматически включает `ffmpeg` |
| `decklink` | Duo 2 и Quad 2 | [Desktop Video SDK](docs/capture_hardware.md#decklink) либо C++17 mock |
| `aja-ntv2` | Corvid 44, 44 12G, 88, 24 | [libajantv2](docs/capture_hardware.md#aja-corvid) либо C++17 mock |
| `capture` | USB и PCIe, U-TAP | [Media Foundation или V4L2](docs/capture_hardware.md#usb-и-pcie), FFmpeg для MJPEG |

В пакете `inputs` по умолчанию включены два флага SDI, чтобы обычный `cargo test` выполнял обе группы тестов C ABI. Приложение `app` подключает только явно выбранные флаги. При отсутствии SDK конструкторы физических входов сообщают об ошибке. Синтетические кадры доступны только через явный вызов `new_mock`.

## Быстрый старт

Используйте Rust stable x64 с Cargo, rustfmt и Clippy. Базовая сборка без дополнительных функций совместима с Rust 1.82. Для графической сборки используйте актуальный stable. На Windows нужен линкер MSVC с Windows SDK, на Linux — системный компилятор и линкер. Отдельные SDK видеоплат не требуются.

```sh
cargo build --locked --workspace --no-default-features
cargo run -p app -- --validate-config configs/default_sports_1080p50.toml --log-level info
cargo run -p app -- --dump-default-config 60p --out session.toml
cargo run --locked -p app -- --config session.toml --headless --seconds 60 --log-dir logs --log-level debug
```

Команда экспорта заменяет указанный файл и сохраняет предыдущую валидную сессию в `.bak`. Примеры не содержат рабочих ключей. Храните реальные сессии и резервные копии вне публичного репозитория.

### Пульт оператора

Для графического запуска подготовьте [FFmpeg и libclang](docs/build_ffmpeg.md), драйверы GPU и системные библиотеки звука. В Ubuntu для звука нужны `pkg-config` и `libasound2-dev`. В следующем примере используется файл `session.toml`, созданный выше. Перед запуском проверьте, какие выходы включены в сессии.

```sh
cargo build --locked --release -p app --features gui
cargo run --locked --release -p app --features gui -- --config session.toml
```

Флаг `gui` включает GPU, HDMI, FFmpeg и аудиоустройства. Добавляйте нужные источники и выходы через запятую, например `--features gui,ndi,srt,decklink`. Для этого подготовьте [NDI и SRT](docs/sdk_ndi_srt.md) и [DeckLink](docs/capture_hardware.md). В режиме `--headless` отключите HDMI в сессии. Для остановки нажмите Ctrl+C и дождитесь завершения записи.

## Проверки

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-default-features -- -D warnings
cargo test --workspace --no-default-features
python scripts/check_inputs_ffi.py
```

В тестах ядра есть два 15-секундных прогона часов и 15-секундная имитация четырёх входов. Локальные метрики создаются в `artifacts/debug/`. CI проверяет Windows и Ubuntu, а также совместимость с Rust 1.82. [Приёмочные тесты release и контракты ядра](docs/core_contracts.md) описывают точность, аллокации и бюджет памяти.

### Аппаратные выходы Этапа 7

[Выходы SDI и HDMI](docs/sdi_hdmi_output.md) подключаются к Program через флаги `decklink`, `aja-ntv2` и `hdmi`. Перед включением SDI проверьте доступность порта и согласуйте маршрут. Расширение HDMI использует окно общего цикла winit. Запуск отдельных тестовых окон и измерение возврата по счётчику кадров описаны в руководстве.

### Аппаратные входы Этапа 4

[Подготовка SDK, схемы коммутации и протокол стенда](docs/capture_hardware.md). Здесь перечислены команды отдельных проверок. Последняя требует установленных библиотек FFmpeg и системных компонентов захвата.

```sh
cargo test --locked -p inputs --test sdi_mock
cargo test --locked -p inputs --no-default-features --features capture
```

### Сетевые входы Этапа 3

Первая команда проверяет NDI даже на машине без Runtime. Для второй подготовьте libsrt и FFmpeg по [инструкции для Windows и Linux](docs/sdk_ndi_srt.md). Тесты SRT сами запускают локальный FFmpeg и создают одноразовый пароль.

```sh
cargo test --locked -p inputs --features ndi
cargo test --locked -p inputs --features srt --test srt -- --nocapture
```

Для проверки 1080p60, восстановления после обрывов и потребления ресурсов см. [прогоны с реальными источниками](docs/sdk_ndi_srt.md#приёмочные-прогоны).

## Защита публичного репозитория

Храните рабочие сессии, ключи и поставки SDK вне Git. В `configs/` разрешены только два сгенерированных шаблона с пустыми ключами. Из заголовков в Git входят только собственные декларации C ABI для AJA и DeckLink. Не вставляйте код поставщика в эти файлы.

После клонирования включите проверку индекса в этом репозитории и убедитесь, что она проходит.

```sh
git config --local core.hooksPath .githooks
git hook run pre-commit
```

Хук проверяет файлы, добавленные даже через `git add -f`, и заполненные поля ключей в шаблонах. CI повторяет проверку после отправки. Проверяйте состав коммита до push. Исключения по имени не защищают от произвольной вставки секрета в исходный код или обхода хука.

## Устройство проекта

- `core` экспортирует библиотеку `skmix_core`. В ней находятся идентификаторы, медиаформаты, часы, буферы и контракты потоков.
- `config` экспортирует `skmix_config`. Схема TOML и JSON использует `ChannelId`, `FrameRate`, `OutputId` из ядра.
- `app` управляет сессией, входами и выходами, принимает команды пульта и сохраняет настройки. Флаги `ndi`, `srt`, `decklink`, `aja-ntv2` передаются в `inputs` и `outputs`, `capture` — в `inputs`, `hdmi` — в `outputs`, `gpl-codecs` — в `encode`.
- `inputs::from_channel_config` создаёт вход из полной конфигурации канала, включая `audio_channel_pair`. Для `inputs::from_config` достаточно конфигурации источника, стереопара по умолчанию — 0.
- `mixer` использует DX12 или Vulkan через wgpu. Без флага `gpu` работает CPU-бэкенд. `audio` поддерживает AFV и внешний вход через `cpal`. Для сборки с `cpal` в Ubuntu установите `libasound2-dev` и `pkg-config`.
- `encode` формирует H.264 + AAC. `outputs::live::Broadcast` управляет выходами и возвращает `ProgramSink` для микшера. `ui` показывает четыре входа и Program из памяти GPU, управляет матрицами L/R и шинами Master, A и B. Пульт и HDMI используют общий цикл событий winit.

В `core`, `config`, `audio`, `mixer`, `ui` и `app` сохраняется безусловный `forbid(unsafe_code)`. В `inputs` действует `deny(unsafe_code)` с локальными разрешениями в `src/ffi/ffmpeg`, `src/ffi/ndi`, `src/ffi/srt`, `src/ffi/decklink`, `src/ffi/aja`, `src/capture/media_foundation` и `src/capture/v4l2`. CI проверяет расположение блоков и пояснения `// SAFETY:`. В `encode` разрешение ограничено `src/ffi/ffmpeg`, в `outputs` оно действует в `src/ffi/ffmpeg`, `src/ffi/srt`, `src/ffi/ndi`, `src/ffi/decklink` и `src/ffi/aja`. Публичный API адаптеров безопасен.

[Схема сессии](docs/config_schema.md) · [Подготовка SDK и C ABI](docs/sdk_setup.md) · [1080p50](configs/default_sports_1080p50.toml) · [1080p60](configs/default_sports_1080p60.toml)
