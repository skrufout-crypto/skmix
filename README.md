# SKMIX

[![Workspace CI](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml/badge.svg)](https://github.com/skrufout-crypto/skmix/actions/workflows/ci.yml)

SKMIX — Rust-проект для спортивных трансляций с четырьмя входами и прямым переключением программы. На Этапе 1 доступны создание, проверка и восстановление сессии, журналирование, медиаядро и синтетические испытания. CLI завершает работу после проверки. Захват, микшер, вывод и операторский экран пока не запускаются.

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
- `audio`, `mixer`, `ui` и адаптеры пока представлены каркасами. Все девять пакетов запрещают `unsafe`.

В `core`, `config`, `audio`, `mixer`, `ui` и `app` сохраняется безусловный `forbid(unsafe_code)`. Только при вводе FFI с Этапа 2 для `inputs`, `encode` и `outputs` предусмотрен переход на `deny(unsafe_code)` по умолчанию. Сначала потребуется согласовать наследование workspace.lints, так как родительский forbid нельзя ослабить внутри модуля. Локальное разрешение допускается только в проверенных подмодулях `ffi` с описанными инвариантами владения, времени жизни и потоков. Публичный API адаптеров остаётся безопасным.

[Схема сессии](docs/config_schema.md) · [Подготовка SDK и C ABI](docs/sdk_setup.md) · [1080p50](configs/default_sports_1080p50.toml) · [1080p60](configs/default_sports_1080p60.toml)
