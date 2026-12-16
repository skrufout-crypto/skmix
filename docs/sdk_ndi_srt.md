# NDI и SRT на Windows 11 и Linux x64

На Этапе 3 сетевые источники работают в библиотеке `inputs`. Для запуска нужны вызовы `VideoInput::start` и `stop` или интеграционные тесты ниже. CLI проверяет сессию. Включение флага сборки само по себе захват не запускает.

Все команды Cargo выполняйте из корня проекта с Rust stable x64. Держите SDK, архивы и исполняемые файлы вне Git. Локальные каталоги `.local/` и `artifacts/` исключены из индекса. Рабочие сессии и их резервные копии храните вне репозитория.

| Что проверяем | Флаг для `-p inputs` | Что потребуется |
|---|---|---|
| Тестовая таблица и PNG | `--no-default-features` | Rust и линкер |
| MP4 и H.264 | `--features ffmpeg` | [FFmpeg и libclang](build_ffmpeg.md) |
| Поиск и приём NDI | `--features ndi` | Для сборки достаточно Rust и линкера. Для подключения нужен NDI Runtime 6 |
| MPEG-TS по SRT | `--features srt` | libsrt 1.5.x и зависимости `ffmpeg`. Для тестов также нужен FFmpeg CLI с SRT, libx264 и AAC |

## NDI 6

### Windows 11 x64

1. Установите [NDI Tools 6 для Windows](https://ndi.video/tools/) с Runtime, Test Patterns и Studio Monitor. Для стенда с готовым Runtime этого достаточно. Для разработки с примерами и заголовками установите также [NDI SDK 6](https://ndi.video/for-developers/ndi-sdk/) для Windows по инструкции установщика.
2. Проверьте путь к 64-разрядной библиотеке. В примере указан стандартный каталог Tools. Для установки в другой каталог замените путь.

```powershell
$env:NDI_RUNTIME_DIR_V6 = "$env:ProgramFiles\NDI\NDI 6 Tools\Runtime"
Get-Item "$env:NDI_RUNTIME_DIR_V6\Processing.NDI.Lib.x64.dll"
```

3. Если используете DLL из SDK, задайте `NDI_SDK_DIR` равным корню установленного SDK. В нём должен существовать файл `Bin\x64\Processing.NDI.Lib.x64.dll`. Чтобы выбрать именно эту копию, можно задать `$env:NDI_RUNTIME_DIR_V6 = "$env:NDI_SDK_DIR\Bin\x64"`.

[Загрузчик](../crates/inputs/src/ffi/ndi/runtime.rs) сначала проверяет `NDI_RUNTIME_DIR_V6`, затем `NDI_RUNTIME_DIR_V5`, `NDI_SDK_DIR\Bin\x64` и стандартные каталоги Runtime и Tools в `Program Files\NDI`. На Windows принимаются абсолютные пути к существующим файлам. Приложение может явно выбрать доверенную библиотеку через `NdiFinder::load_from` и `NdiInput::with_runtime_path`. До освобождения последнего владельца все каналы процесса используют одну копию Runtime.

### Ubuntu 24.04 x64

Скачайте архив [NDI SDK 6 для Linux](https://ndi.video/for-developers/ndi-sdk/) и поместите его в `$HOME/Downloads`. Для обнаружения источников установите и запустите [зависимости Avahi](https://docs.ndi.video/all/developing-with-ndi/sdk/platform-considerations). Распакуйте SDK в домашнем каталоге и ознакомьтесь с условиями поставщика в интерактивном установщике.

```sh
sudo apt-get update
sudo apt-get install -y build-essential avahi-daemon libavahi-client3 libavahi-common3
sudo systemctl start avahi-daemon
systemctl is-active avahi-daemon
mkdir -p "$HOME/ndi6"
(
  cd "$HOME/ndi6" || exit 1
  tar -xzf "$HOME/Downloads/Install_NDI_SDK_v6_Linux.tar.gz"
  sh ./Install_NDI_SDK_v6_Linux.sh
)
export NDI_SDK_DIR="$HOME/ndi6/NDI SDK for Linux"
export NDI_RUNTIME_DIR_V6="$NDI_SDK_DIR/lib/x86_64-linux-gnu"
ls -l "$NDI_RUNTIME_DIR_V6/libndi.so.6"
```

Если структура архива отличается, укажите в `NDI_RUNTIME_DIR_V6` каталог, непосредственно содержащий `libndi.so.6` для x86-64. На Linux этот путь проверяется первым, затем `NDI_RUNTIME_DIR_V5` и системные имена `libndi.so.6`, `libndi.so`. Для проверки через Test Patterns запустите NDI Tools на Windows в той же сети.

### Настройка канала

В рабочей копии [сессии](config_schema.md) замените один из четырёх блоков `[[inputs]]`. Скопируйте полное имя из `NdiFinder::sources` с сохранением регистра. Низкую полосу запрашивайте только при необходимости, поскольку она может изменить разрешение входного сигнала.

```toml
[[inputs]]
label = "Камера 1"
audio_channel_pair = 0

[inputs.source]
kind = "Ndi"
source_name = "STUDIO (Camera 1)"
allow_low_bandwidth = false
```

Используйте `inputs::from_channel_config` для передачи `audio_channel_pair`. Пара 0 выбирает каналы 1–2, пара 1 — 3–4, пара 7 — 15–16. Если запрошенной пары нет, вход предупреждает и берёт первую стереопару. Для моно он выдаёт тишину. Видео сохраняет размеры источника и поступает в UYVY или BGRA с выровненным на 256 байт шагом строки. Звук приводится к 48 кГц, стерео, `f32`.

Для статичных передатчиков с непрерывным звуком есть явная опция `NdiInput::new(…).with_still_source(true)`. После первого изображения звук поддерживает состояние `Active`. Дубликаты кадров не создаются, время последнего видеокадра сохраняется. По умолчанию для обычных камер включён контроль потери видео. В TOML опция статичного режима отсутствует.

## SRT 1.5.x

Флаг `srt` включает `ffmpeg`. [Сценарий сборки](../crates/inputs/build.rs) создаёт Rust-привязки через bindgen в `OUT_DIR` по заголовкам установленной библиотеки. Он проверяет версию 1.5.x. При заданном `SRT_DIR` нужен префикс с `include/srt/srt.h` и `lib`. Без этой переменной используется `pkg-config` с модулем `srt`.

### Windows 11 x64 и официальный комплект Haivision

Сначала подготовьте [динамический FFmpeg и libclang](build_ffmpeg.md#windows-11-pro-x64), задайте `FFMPEG_DIR`, `LIBCLANG_PATH` и добавьте `$env:FFMPEG_DIR\bin` в `PATH`. Нужны MSVC x64, Windows SDK, 7-Zip и `curl.exe`. На стенде использовался [релиз Haivision 1.5.7](https://github.com/Haivision/srt/releases/tag/v1.5.7). Команды проверяют SHA-256 и извлекают файлы без запуска установщика.

```powershell
$dev = Join-Path $PWD '.local\dev'
New-Item -ItemType Directory -Force -Path $dev | Out-Null
$archive = "$dev\libsrt-1.5.7.exe"
curl.exe -fsSL --retry 3 'https://github.com/Haivision/srt/releases/download/v1.5.7/libsrt-1.5.7.exe' -o $archive
if ($LASTEXITCODE -ne 0) { throw 'SRT download failed' }
if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne 'ce71c6635794b93a011410775358ed1f18276fbf51024339597400f04bec0f7e') {
    throw 'Unexpected SRT digest'
}
$env:SRT_DIR = "$dev\srt"
7z x $archive "-o$env:SRT_DIR" 'include\*' 'lib\Release-x64\*' 'libsrt.props' 'LICENSE.txt' -r -y -bso0
if ($LASTEXITCODE -ne 0) { throw 'SRT extraction failed' }
Get-Item "$env:SRT_DIR\include\srt\srt.h"
Get-ChildItem "$env:SRT_DIR\lib\Release-x64" -Filter '*.lib'
```

В каждом новом окне PowerShell восстановите окружение FFmpeg и `$env:SRT_DIR = "$PWD\.local\dev\srt"`. В этом варианте MSVC связывает статические `srt.lib`, `libssl.lib` и `libcrypto.lib` из `lib\Release-x64` и системные библиотеки Windows. Для SRT отдельная DLL не нужна. DLL FFmpeg должны оставаться доступными.

### Windows x64 и vcpkg

Для установки через [порт libsrt](https://vcpkg.io/en/package/libsrt.html) выберите версию 1.5.x в используемой ревизии vcpkg. В классическом режиме с установленным `VCPKG_ROOT` выполните команды для динамического триплета.

```powershell
& "$env:VCPKG_ROOT\vcpkg.exe" install libsrt:x64-windows
if ($LASTEXITCODE -ne 0) { throw 'vcpkg install failed' }
$env:SRT_DIR = "$env:VCPKG_ROOT\installed\x64-windows"
$env:PATH = "$env:SRT_DIR\bin;$env:PATH"
Get-Item "$env:SRT_DIR\include\srt\srt.h", "$env:SRT_DIR\lib\srt.lib"
Get-ChildItem "$env:SRT_DIR\bin" -Filter '*srt*.dll'
```

Этот вариант использует импортную библиотеку из `lib`. Во время работы системе нужны DLL SRT и OpenSSL из `bin`. После смены варианта линковки удобно задать отдельный `CARGO_TARGET_DIR`.

### Ubuntu 24.04 x64

Установите [libsrt-openssl-dev](https://packages.ubuntu.com/noble/libsrt-openssl-dev) и заголовки FFmpeg. В Ubuntu пакет SRT находится в репозитории Universe. Системный libavformat может загружать вариант SRT с GnuTLS. Для входа используем отдельный статический архив libsrt.a с OpenSSL и скрываем его символы при линковке тестов.

```sh
sudo apt-get update
sudo apt-get install -y build-essential clang libclang-dev pkg-config ffmpeg \
  libavformat-dev libavcodec-dev libavutil-dev libswresample-dev libsrt-openssl-dev libssl-dev
unset SRT_DIR FFMPEG_DIR
pkg-config --modversion srt libavformat libavcodec libavutil libswresample
pkg-config --cflags --libs srt
```

### Подключение и диагностика

Пример локального приёмника без пароля для отдельной тестовой сессии.

```toml
[[inputs]]
label = "SRT 1"
audio_channel_pair = 0

[inputs.source]
kind = "Srt"
mode = "Listener"
address = "127.0.0.1"
port = 9000
latency_ms = 120
stream_id = "camera-1"
```

- `Listener` принимает одно соединение на локальном UDP-порту. Укажите IP интерфейса или `localhost`. Пустой адрес открывает все IPv4-интерфейсы. После отключения клиента слушающий сокет остаётся открыт.
- `Caller` подключается к указанному IP или DNS-имени и повторяет попытки по `ReconnectBackoff`. Передатчик должен работать в противоположном режиме. В поле `address` передайте только адрес хоста. Задержка 120 мс соответствует `latency=120000` в URL FFmpeg.
- `stream_id` необязателен. Caller отправляет его, Listener при заданном значении проверяет точное совпадение. Максимум 512 байт без NUL.
- Для AES-128 добавьте `passphrase` в закрытую сессию и настройте тот же секрет на передатчике. Валидатор ожидает 10–79 символов, адаптер проверяет также 10–79 байт UTF-8 без NUL. `SecretString` скрывает пароль в Debug. Сериализация TOML и JSON и резервные копии сохраняют пароль открытым текстом. Не помещайте его в URL, журналы или отчёты.

Вход подаёт MPEG-TS через собственный `AVIOContext` в декодер FFmpeg. H.264 поступает в NV12 без масштабирования, AAC — в стерео 48 кГц `f32`. При отказе D3D11VA или VA-API предусмотрен программный путь. Для явного выбора CPU используйте `SrtInput::with_hw_decode(false)`. Текущий режим показывает `decode_mode()`, статистику сокета — `stats()`. При приёме данных примерно каждые 250 мс обновляются RTT, доля потерь и скорость. Счётчик пакетов накопительный в пределах соединения.

Подключение ограничено 750 мс, ожидание клиента проверяет остановку каждые 10 мс. Чтение сокета ждёт до 35 мс за попытку. Первое сообщение MPEG-TS можно ждать до 1,5 с. Это даёт отправителю время дождаться IDR при GOP длиной 1 с и задержке SRT 250 мс. Когда поток уже начался, после паузы около 400 мс AVIO запоминает ошибку, чтобы повторные запросы демультиплексора завершались сразу. Для открытия и анализа потока FFmpeg действует отдельный лимит 1,5 с на операцию. Для каждого нового соединения создаётся новый декодер, а временная шкала канала продолжается. После закрытия последнего сокета освобождение глобальных ресурсов libsrt может завершиться в фоне после возврата `stop()`.

## Быстрые проверки

[CI](../.github/workflows/ci.yml) отдельно проверяет сборки без дополнительных флагов, с `ffmpeg`, `ndi` и `srt`. Сборка с `ndi` не линкуется с проприетарным Runtime. Тест отсутствующей библиотеки передаёт заведомо неверный абсолютный путь и проверяет, что другой канал продолжает работать.

```sh
cargo test --locked -p inputs --no-default-features
cargo test --locked -p inputs --features ndi
cargo test --locked -p inputs --features ndi --test ndi missing_runtime_is_local_to_this_input -- --exact
```

После подготовки FFmpeg и libsrt проверьте наличие протокола `srt`, кодировщиков `libx264`, `aac` и фильтров битового потока `h264_mp4toannexb`, `setts` у того экземпляра FFmpeg, который разрешается через `PATH`.

```sh
ffmpeg -hide_banner -protocols
ffmpeg -hide_banner -encoders
ffmpeg -hide_banner -bsfs
cargo test --locked -p inputs --features ffmpeg
cargo test --locked -p inputs --features srt --test srt -- --nocapture
cargo clippy --locked --workspace --all-targets --features inputs/ndi,inputs/srt -- -D warnings
cargo test --locked --workspace --features inputs/ndi,inputs/srt
python scripts/check_inputs_ffi.py
```

Короткие [тесты SRT](../crates/inputs/tests/srt.rs) сами создают видео 320×180, запускают FFmpeg на свободных локальных портах в обоих режимах, проверяют шифрование, телеметрию, звук, монотонность PTS и остановку без собеседника. Для проверки утечек создаётся случайный пароль на процесс. Тест сканирует сообщения уровня debug и ошибки на совпадения. Значение передаётся локальному FFmpeg в аргументах процесса и может быть видно в системном списке процессов. Используйте только автоматически созданный одноразовый секрет.

## Проверка потерь SRT и длительной передачи RTMP и RTMPS

Нужны libsrt, сборка FFmpeg с libx264, ffprobe, OpenSSL и Python 3.10 или новее. Для файлов двух приёмников RTMP подготовьте около 3 ГиБ на быстром локальном диске. Запустите из корня проекта в отдельных новых каталогах. На Windows добавьте к имени бинарника в аргументе `--binary` расширение `.exe`, если оно требуется в вашей среде.

```sh
cargo build --locked --release -p outputs --features srt --example network_bench
python scripts/network_lab.py srt --work .local/loss-check
python scripts/network_lab.py rtmp --work .local/tls-check
```

При нестандартном пути к программе OpenSSL передайте `--openssl` и полный путь. Скрипт использует только 127.0.0.1 и временные порты. Системные параметры сети и хранилище сертификатов остаются без изменений.

- Восемь секунд тестового H.264 1080p60 без B-кадров и стерео AAC 48 кГц повторяются с непрерывными PTS. Измеряется передача уже закодированных пакетов через штатный `OutputWorker`. На входе SRT работает программный декодер.
- SRT проверяется пятью сериями по 40 с с задержкой 250 мс. На интервале от 4 до 34 с локальный UDP-ретранслятор независимо в каждом направлении отбрасывает 1, 3 или 5 процентов датаграмм с заданной вероятностью. Каждая оставшаяся датаграмма задерживается на 20 ± 20 мс с равномерным распределением. Фактические потери и задержки смотрите в `*.relay.json`. Отдельно проверяются полные обрывы на 5 и 15 с с восьмой секунды. Время восстановления отсчитывается от конца обрыва до получения первого нового декодированного кадра.
- В `loss*-outage*.json` поля `reported` и `late` читаются из `srt_bistats`. Переупорядочение датаграмм может вызвать дополнительные запросы повторной отправки. Отдельно отслеживаются номера пакетов, потерянных при первой передаче и пропущенных ретранслятором при повторе. Счётчики сокета обнуляются при переподключении. Проверяйте возврат обоих потоков, фазы PTS и опоздания. `av_phase_drift_ms` показывает разность накопленных отклонений видео и аудио от шагов 1 500 и 1 920 тактов на шкале 90 кГц в непрерывном участке. Начальное смещение звука проверяется отдельно.
- RTMP передаётся 1 800 с, RTMPS через TLS 1.3 передаётся первые 608 с. Для TLS создаётся временный сертификат, доверенный только процессу теста. Файл `tx.log` содержит счётчики выходов, `received.json` содержит параметры TLS и результаты проверки всех принятых пакетов через ffprobe. Скрипт ожидает 108 000 и 36 480 кадров видео, 84 375 и 28 500 пакетов AAC. Проверяйте нулевые потери и переподключения на обоих выходах.

## Приёмочные прогоны

Длинные тесты помечены `#[ignore]`. Запускайте каждый отдельной командой в режиме release. Каталог метрик — `artifacts/Stage_03_Inputs_NDI_SRT/`. Перед повторением сохраните нужные журналы, поскольку тесты перезаписывают одноимённые файлы.

### NDI с реальным источником

1. На Windows откройте NDI Tools → Test Patterns. Выберите 1920×1080p60, BT.709 и включите тон 1 кГц. Проверьте изображение и звук в Studio Monitor. Выключите лишние приёмники перед замером нагрузки.
2. По умолчанию [тест](../crates/inputs/tests/ndi.rs) ищет в имени подстроку `test pattern`. При нескольких совпадениях задайте `SKMIX_NDI_SOURCE` равным полному имени из Finder. Можно задать подстроку через `SKMIX_NDI_MATCH`. Точное имя имеет приоритет.
3. Проверьте стереопары и восстановление. При двух каналах источник позволяет проверить возврат к первой паре. Для проверки раздельного содержимого пар 0 и 1 нужен передатчик с четырьмя каналами и различимыми сигналами.

```sh
cargo test --locked -p inputs --release --features ndi --test ndi test_patterns_audio_pairs -- --ignored --exact --nocapture
cargo test --locked -p inputs --release --features ndi --test ndi ndi_three_restarts -- --ignored --exact --nocapture
```

В тесте перезапуска после каждого `READY` остановите передатчик. Дождитесь `SignalLost` и `Reconnecting`, запишите время старта передатчика в миллисекундах Unix и включите его с прежним именем. Сопоставьте эту отметку с `Active` и `FreshAV` в журнале. Цель для восстановления — до 3 с с момента повторного запуска. Повторите три раза. Время ручного простоя учитывайте отдельно.

**Статичная таблица и поток 60p измеряются отдельно.** На стенде NDI Tools Test Patterns маркировал источник как 60p, но отправлял примерно одно статичное изображение в секунду с непрерывным звуком. Для источников с `test pattern` в имени тест включает `with_still_source(true)`. Сверяйте заявленную `reported_fps` и измеренную `observed_fps` в CSV. Такой прогон проверяет удержание статичной картинки и звук. Для проверки пропускной способности 60p нужен передатчик, реально выдающий 60 кадров в секунду.

15-минутный замер с системными счётчиками доступен на Windows. Для статичной таблицы в чистой сессии PowerShell выполните первую команду. Затем выберите реальный динамический источник 1080p60 со звуком, заменив пример имени, и запустите второй замер.

```powershell
cargo test --locked -p inputs --release --features ndi --test ndi ndi_15min -- --ignored --exact --nocapture

$env:SKMIX_NDI_SOURCE = 'STUDIO (Camera 1)'
$env:SKMIX_NDI_MOTION = '1'
cargo test --locked -p inputs --release --features ndi --test ndi ndi_15min -- --ignored --exact --nocapture
Remove-Item Env:SKMIX_NDI_MOTION, Env:SKMIX_NDI_SOURCE
```

Ожидаемые файлы — `ndi_patterns.csv` и `ndi_motion.csv`. Переменная `SKMIX_NDI_TRIAL` меняет суффикс имени файла, допустимы латинские буквы, цифры и подчёркивание. В CSV отдельно указаны пропуски SDK, перезаписи видеослота, переполнение аудиоочереди, разрывы последовательности, CPU, RSS и занятые буферы. Проверяйте все минутные интервалы. Критерии для динамического сигнала — 60 кадров/с, отсутствие потерь, CPU процесса до 5% от общей мощности, рост RSS от первой до последней минуты до 10 МиБ.

### SRT с реальным FFmpeg

Создайте тестовый ролик из корня проекта. Имя файла `test_1080p60_10m.mp4` фиксировано. Внутри 32 секунды H.264 1080p60 CBR 10 Мбит/с без B-кадров и AAC 48 кГц. [Тестовый передатчик](../crates/inputs/tests/common/srt_peer.rs) зацикливает ролик, задаёт непрерывные метки времени и передаёт MPEG-TS без повторного кодирования.

В PowerShell подготовьте каталог.

```powershell
$art = 'artifacts/Stage_03_Inputs_NDI_SRT'
New-Item -ItemType Directory -Force -Path "$art/media" | Out-Null
```

В Bash подготовьте тот же каталог.

```sh
art=artifacts/Stage_03_Inputs_NDI_SRT
mkdir -p "$art/media"
```

Следующая команда подходит для обеих оболочек. Если файл уже существует, используйте его или сохраните под другим именем перед генерацией.

```sh
ffmpeg -hide_banner -loglevel error -nostdin -f lavfi -i testsrc2=size=1920x1080:rate=60 -f lavfi -i sine=frequency=1000:sample_rate=48000 -t 32 -frames:a 1500 -c:v libx264 -preset veryfast -tune zerolatency -b:v 10000k -minrate 10000k -maxrate 10000k -bufsize 20000k -x264-params 'nal-hrd=cbr:force-cfr=1:scenecut=0' -threads 6 -pix_fmt yuv420p -g 30 -colorspace bt709 -color_trc bt709 -color_primaries bt709 -c:a aac -ac 2 -ar 48000 -b:a 192k -movflags +faststart "$art/media/test_1080p60_10m.mp4"
```

Освободите UDP-порты 9000 и 9001 на `127.0.0.1`. Приёмник Listener использует 9000, Caller подключается к передатчику на 9001. Задержка 120 мс, AES-128. Сначала выполните короткие проверки с одним обрывом, затем обе серии по 10 минут с пятью перезапусками FFmpeg в каждой. Управление передатчиком автоматическое.

```sh
cargo test --locked -p inputs --release --features srt --test srt listener_preflight -- --ignored --exact --nocapture
cargo test --locked -p inputs --release --features srt --test srt caller_preflight -- --ignored --exact --nocapture
cargo test --locked -p inputs --release --features srt --test srt listener_10min -- --ignored --exact --nocapture
cargo test --locked -p inputs --release --features srt --test srt caller_10min -- --ignored --exact --nocapture
```

Сопоставьте `srt_listener.log` и `srt_caller.log`. Короткие проверки записаны с суффиксом `_preflight`. В каждом длинном прогоне проверьте следующие показатели.

| Показатель | Критерий |
|---|---|
| Штатная передача | 0 потерь кадров, 0 обратных скачков PTS, рост RSS до 10 МиБ от первой до десятой минуты |
| Пять обрывов | `max_loss_us` ≤ 1 500 000 от остановки отправителя |
| Пять восстановлений | `max_active_us` и `max_fresh_av_us` ≤ 3 000 000 от повторного запуска |
| Ресурсы | Стабильное число дескрипторов, после остановки `port_released=true`, `in_use=0/0` |
| Секреты | `secret_matches=0` при ненулевом объёме проверенных debug-сообщений |

Для обоих типов входа целевое время `stop()` — до 200 мс. Оно включает завершение рабочего потока и закрытие его сокетов. Последний экземпляр адаптера при уничтожении синхронно освобождает общую библиотеку. Это может занять больше времени, поэтому не удаляйте последний адаптер в цикле отрисовки. Тест SRT выдерживает ещё 1,75 с перед контрольным замером хендлов и проверкой повторной привязки порта.
