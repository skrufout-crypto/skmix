# SKMIX

[![Workspace CI](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml/badge.svg)](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml)

SKMIX — Rust-проект для спортивных трансляций с четырьмя входами и прямым переключением программы. На Этапе 2 библиотека `inputs` выдаёт тестовую таблицу, PNG и, с флагом `ffmpeg`, циклический MP4 и потоки H.264. CLI создаёт, проверяет и восстанавливает сессии. Захват в CLI, микшер, вывод и операторский экран пока не запускаются.

## Быстрый старт

Используйте Rust stable x64 с Cargo, rustfmt и Clippy. Минимальный Rust для сборки — 1.82. На Windows нужен линкер MSVC с Windows SDK, на Linux — системный компилятор и линкер. Отдельные SDK видеоплат не требуются.

```sh
cargo build --locked --workspace --no-default-features
cargo run -p app -- --validate-config configs/default_sports_1080p50.toml --log-level info
cargo run -p app -- --dump-default-config 60p --out session.toml
cargo run -p app -- --config session.toml --headless --log-dir logs --log-level debug
```

Команда экспорта заменяет указанный файл и сохраняет предыдущую валидную сессию в `.bak`. Примеры не содержат рабочих ключей. Храните реальные сессии и резервные копии вне публичного репозитория.

## Проверки

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-default-features -- -D warnings
cargo test --workspace --no-default-features
python scripts/check_inputs_ffi.py
```

В тестах ядра есть два 15-секундных прогона часов и 15-секундная имитация четырёх входов. Локальные метрики создаются в `artifacts/debug/`. CI проверяет Windows и Ubuntu, а также совместимость с Rust 1.82. [Приёмочные тесты release и контракты ядра](docs/core_contracts.md) описывают точность, аллокации и бюджет памяти.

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
- `app` связывает CLI, конфигурацию и журналирование. Флаги `ndi`, `srt`, `decklink`, `aja-ntv2` передаются в `inputs` и `outputs`, `capture` — в `inputs`, `gpl-codecs` — в `encode`.
- `inputs::from_config` строит канал по конфигурации сессии. [Установка FFmpeg и нагрузочные тесты](docs/build_ffmpeg.md) описывают обе сборки и проверку входов.
- `audio`, `mixer`, `ui`, `encode` и `outputs` пока представлены каркасами.

В `core`, `config`, `audio`, `mixer`, `ui` и `app` сохраняется безусловный `forbid(unsafe_code)`. В `inputs` действует `deny(unsafe_code)` с единственным разрешением для `src/ffi/ffmpeg`. CI проверяет расположение каждого блока и пояснения `// SAFETY:`. В `encode` и `outputs` остаётся `forbid` до появления собственных FFI-модулей. Публичный API адаптеров безопасен.

[Схема сессии](docs/config_schema.md) · [Подготовка SDK и C ABI](docs/sdk_setup.md) · [1080p50](configs/default_sports_1080p50.toml) · [1080p60](configs/default_sports_1080p60.toml)
