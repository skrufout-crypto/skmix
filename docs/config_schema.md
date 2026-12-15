# Конфигурация SKMIX версии 1

Начните с [1080p50](../configs/default_sports_1080p50.toml) или [1080p60](../configs/default_sports_1080p60.toml). В обеих сессиях четыре тестовых источника и семь выключенных выходов. Перенесите рабочую копию в закрытый каталог. Для экспорта JSON укажите файл с расширением `.json`.

```sh
cargo run -p app -- --dump-default-config 50p --out session.toml
cargo run -p app -- --validate-config session.toml --log-level info
cargo run -p app -- --config session.toml --headless
```

Корневые поля — `schema_version = 1`, `project`, `inputs`, `audio`, `encode`, `outputs`. TOML и JSON используют одинаковые имена с учётом регистра. Обязательные поля задаются явно. Значения по умолчанию формирует `AppConfig::default()`. Необязательные поля отмечены ниже знаком `?`, в TOML их можно опустить, в JSON допустим также `null`. Лишние поля и неверное число элементов отклоняются при чтении.

## Проект и нумерация

| Поле project | Значение |
|---|---|
| width, height | Строго 1920 и 1080. Прогрессивная развёртка, BT.709 |
| fps | Fps25, Fps30, Fps50 (по умолчанию) или Fps60 |
| slate_image_path? | Путь к статической заставке при пропадании сигнала |
| signal_lost_timeout_ms | Порог потери сигнала в миллисекундах, обычно 500 |

Операторские входы 1–4 соответствуют индексам 0–3. Каждая из четырёх секций `[[inputs]]` содержит `label`, `audio_channel_pair` и вложенную таблицу `[inputs.source]`. Стереопара 0 выбирает дорожки 1–2, пара 7 — 15–16. Нумерация SDI у AJA начинается с 1. Индексы устройства и входа не связаны между собой.

## Источники

Выберите один `kind` и укажите только поля выбранного варианта в `[inputs.source]`. Примеры замены находятся в комментариях эталонных TOML. Все значения `fps` источника — положительные целые числа.

| kind | Поля |
|---|---|
| Disabled | Дополнительных полей нет, позиция в массиве сохраняется |
| TestPattern | width, height, fps, tone_hz |
| Png | path |
| Mp4Loop | path, hw_decode для зацикленного H.264 |
| H264Stream | url, rw_timeout_ms, hw_decode |
| Ndi | source_name, allow_low_bandwidth |
| Srt | mode, address, port, latency_ms, passphrase?, stream_id? |
| DeckLink | device_index, device_persistent_id?, duplex_mode, pixel_format |
| AjaCorvid | device_index, device_serial?, sdi_channel, multi_format, pixel_format |
| CaptureDevice | device_name_or_id, audio_device_name?, preferred_format, width, height, fps |

Для AJA U-TAP и USB/PCIe-захвата используйте `CaptureDevice` с предпочтением `AutoUncompressedFirst`, `Nv12`, `Yuy2` или `Mjpeg`. Для SDI выбирайте `Uyvy8` либо `V210`, для DeckLink дополнительно `Half` или `Full`.

## Проверка портов SDI

Совпадение любого известного идентификатора считается достаточным для конфликта. Для DeckLink это одинаковый `device_index` или одинаковый заданный `device_persistent_id` логического субдевайса. Для AJA это одинаковый `sdi_channel` в сочетании с одинаковым индексом платы или заданным серийным номером. Два отсутствующих ID не означают совпадения. Выключенный выход не занимает порт. При включении выход проверяется против всех четырёх входов.

| Пример одной станции | Входы 1–4 | Возможный SDI-выход |
|---|---|---|
| DeckLink Duo 2 в Half | Индексы 0, 1, 2, 3 | Свободных субдевайсов не осталось |
| DeckLink Quad 2 в Half | Индексы 0, 1, 2, 3 | Индекс 4 после проверки доступности |
| Corvid 44, плата 0 | Каналы 1, 2, 3, 4 | Освободите один канал или выберите другую плату |
| Corvid 88, плата 0 | Каналы 1, 2, 3, 4 | Канал 5 после проверки доступности |

Таблица показывает пример распределения после инвентаризации. Физические разъёмы, число каналов конкретной Corvid 24/44/44 12G/88, возможности multi-format и [профили DeckLink](https://sdk-doc.blackmagicdesign.com/decklink-sdk/HighLevel/profiles.html) сверяйте с драйвером. Схема проверяет диапазон AJA 1–8 и логические конфликты без опроса оборудования.

Пример замены источника первого входа и назначения выхода на соседний канал той же платы приведён ниже. Замените соответствующие таблицы в сессии, сохранив остальные три входа.

```toml
[inputs.source]
kind = "AjaCorvid"
device_index = 0
device_serial = "EXAMPLE-BOARD"
sdi_channel = 1
multi_format = true
pixel_format = "V210"

[outputs.sdi]
enabled = true

[outputs.sdi.target]
kind = "AjaCorvid"
device_index = 0
device_serial = "EXAMPLE-BOARD"
sdi_channel = 2
pixel_format = "V210"
preroll_frames = 3
```

Если заменить выходной канал на 1, проверка укажет на `outputs.sdi.target` и `inputs[0].source`. Смена индекса устройства при прежнем серийном номере конфликт не снимает.

## Звук

В `[audio]` задайте `source = "AudioFollowVideo"`, `source = { Channel = 0 }` или `source = { ExternalCpal = { device_name = "USB Audio" } }`. Первое значение следует за программой, второе фиксирует источник 0–3. Аудиотракт — стерео 48 кГц. `gain_db` допускает от −60 до +12 дБ, `muted` — логическое значение, `aac_bitrate_kbps` — 128–320, исходно 256.

## Кодирование H.264 и запись

В `[encode]` выберите `latency_preset` из Low, Balanced, MaxQuality. В шаблонах используется MaxQuality. Эфирный профиль `[encode.stream]` по умолчанию использует 12 000 кбит/с. Независимый архив `[encode.recording_mode.Independent]` — 25 000 кбит/с. Для ремультиплексирования удалите таблицу Independent и задайте `recording_mode = "SameAsStream"` внутри `[encode]` перед вложенными таблицами.

| Поле профиля | Значения |
|---|---|
| backend, rate_control | X264, Nvenc, Qsv, Amf и Cbr, Vbr, Crf соответственно |
| bitrate_kbps, max_bitrate_kbps?, vbv_buffer_kbps? | Каждое заданное значение от 500 до 150 000 |
| crf? | Конечное число, аппаратную поддержку проверяет адаптер |
| keyint_sec, bframes, lookahead_frames | 1–10 секунд, 0–4 и 0–60 кадров соответственно |
| preset, aq_mode, multipass | Строка пресета, режим AQ (u8), логический переключатель |

## Выходы

У каждого выхода есть `enabled`. Настройки форматов, адресов и диапазонов проверяются и для выключенных выходов.

- Ровно две таблицы `[[outputs.rtmp]]` содержат `name`, `url` с префиксом `rtmp://` или `rtmps://` и узлом, отдельный `stream_key` и `rw_timeout_ms`.
- `[outputs.recording]` задаёт `output_dir`, `container` (Mkv или FragmentedMp4), `filename_template` и `min_free_space_mb` (500 в шаблоне).
- `[outputs.srt]` использует те же поля подключения, что и вход Srt. Режим Caller требует адрес, Listener может слушать локальный интерфейс. Порт 1–65535, задержка `latency_ms` в миллисекундах. Необязательная `passphrase` должна содержать 10–79 символов. Для работы без пароля опустите поле.
- `[outputs.ndi]` задаёт `sender_name`.
- `[outputs.sdi.target]` содержит `kind` DeckLink либо AjaCorvid и поля соответствующего источника без `multi_format`. Дополнительно обязателен `preroll_frames` от 2 до 5.
- `[outputs.hdmi]` указывает `monitor_index` и необязательный `audio_device_name`.

## Восстановление и диагностика

`--validate-config` проверяет только названный файл. После успешного разбора `AppConfig::validate` возвращает все нарушения за проход. Ошибки синтаксиса или типов, включая выход за диапазон u16, прерывают разбор раньше, чем можно получить типизированную сессию. Диагностика указывает позицию без исходной строки.

`--config` при ошибке чтения, разбора или валидации пробует `<файл>.bak`. Восстановление оставляет файлы без изменений. При записи `save_atomic` валидирует новую сессию и сохраняет в резервную копию только прежний валидный файл. Обе замены по очереди используют отдельные временные файлы в том же каталоге, `sync_all`, закрытие и переименование. На Windows предусмотрены повторы при блокировке. На Unix синхронизируется также каталог. Предполагаются существующий локальный каталог и один пишущий процесс. Резервная и основная копии обновляются отдельными атомарными операциями.

`SecretString` скрывает ключи RTMP и пароли SRT в Debug. Сериализация сохраняет их открытым текстом. Защищайте права доступа к рабочему каталогу и копиям. Не помещайте секреты в URL, названия и другие обычные строки. Журнал `stream-app.YYYY-MM-DD.log` меняется ежедневно по UTC. `--log-level` меняет общий уровень `RUST_LOG`, точечные фильтры модулей сохраняют приоритет.
