# Входы SKMIX и сборка с FFmpeg

`inputs` по умолчанию собирает TestPattern и PNG. Привязки C создаёт [ffmpeg-sys-next](https://docs.rs/crate/ffmpeg-sys-next/8.1.0/source/build.rs) только при включённом `ffmpeg`. Из корня workspace используйте `--features inputs/ffmpeg`, из пакета `-p inputs` или `-p app` достаточно `--features ffmpeg`. Для запуска сессии без окна используйте `cargo run --locked -p app --features ffmpeg -- --config session.toml --headless`. Для [пульта оператора](user_guide.md) соберите `app` с `--features gui`, который уже включает FFmpeg. Перед запуском проверьте включённые выходы и каталог записи.

**Никаких поставок SDK, заголовков, DLL, LIB, SO, архивов, медиа, реальных сессий или ключей в Git.** Для локальных файлов используйте исключённые `.local/` и `artifacts/` или каталоги вне проекта. Включите `git config --local core.hooksPath .githooks`. Проверьте индекс командами `git diff --cached --stat` и `git hook run pre-commit`.

## Проверка без FFmpeg

Для этой сборки достаточно Rust 1.82+ и системного линкера. Для проверки границы FFI понадобится Python 3.

```sh
cargo build --locked --workspace --no-default-features
cargo test --locked --workspace --no-default-features
cargo clippy --locked --workspace --all-targets --no-default-features -- -D warnings
python scripts/check_inputs_ffi.py
```

## Windows 11 Pro x64

1. Установите Visual Studio Build Tools с MSVC x64 и Windows SDK, Rust stable для `x86_64-pc-windows-msvc`, Python x64, 7-Zip и Git. Убедитесь, что `7z`, `curl.exe` и `python` доступны в PowerShell.
2. Выберите динамическую [сборку Gyan](https://www.gyan.dev/ffmpeg/builds/) с `include`, `lib` и `bin`. CI использует [8.0.1 full shared](https://github.com/GyanD/codexffmpeg/releases/tag/8.0.1). Одного файла `ffmpeg.exe` недостаточно. Команды установки выполняются один раз из корня проекта.

```powershell
$dev = Join-Path $PWD '.local\dev'
New-Item -ItemType Directory -Force -Path $dev | Out-Null
$name = 'ffmpeg-8.0.1-full_build-shared'
$zip = "$dev\$name.zip"
curl.exe -fsSL --retry 3 "https://github.com/GyanD/codexffmpeg/releases/download/8.0.1/$name.zip" -o $zip
if ($LASTEXITCODE -ne 0) { throw 'download failed' }
if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne 'e4a40b46e3a3f3e5f2ed28352bd1fd6c733ae3808a8743682ef7f0d4e20c7d51') { throw 'wrong archive' }
7z x $zip "-o$dev" -y
python -m pip install --target "$dev\clang" --only-binary=:all: libclang==18.1.1
```

3. В каждой новой оболочке задайте пути перед сборкой и запуском. Заголовки, импортные библиотеки и загружаемые DLL должны быть из одной поставки. Если меняете ABI, используйте отдельный `CARGO_TARGET_DIR`.

```powershell
$env:FFMPEG_DIR = "$PWD\.local\dev\ffmpeg-8.0.1-full_build-shared"
$env:LIBCLANG_PATH = "$PWD\.local\dev\clang\clang\native"
$env:PATH = "$env:FFMPEG_DIR\bin;$env:PATH"
where.exe ffmpeg
ffmpeg -version
ffmpeg -hide_banner -hwaccels
```

При `hw_decode = true` адаптер запрашивает D3D11VA. Фактический режим определяет формат полученного кадра. При отказе устройства вход возвращается к программному H.264. Наличие имени в `-hwaccels` само по себе не подтверждает работу GPU.

## Linux x64

На Ubuntu 24.04 установите динамические библиотеки вместе с заголовками. Для VA-API нужны драйвер производителя и доступ процесса к подходящему `/dev/dri/renderD*`. CI без GPU проверяет программный путь.

```sh
sudo apt-get update
sudo apt-get install -y build-essential clang libclang-dev pkg-config ffmpeg \
  libavformat-dev libavcodec-dev libavutil-dev libswresample-dev
pkg-config --modversion libavformat libavcodec libavutil libswresample
ffmpeg -version
ffmpeg -hide_banner -hwaccels
```

Для отдельного префикса укажите `FFMPEG_DIR` либо настройте `PKG_CONFIG_PATH` и поиск SO загрузчиком ОС. Проверяйте версии в том же окружении, где запускается тест.

## Локальная GPL + nonfree сборка для будущего кодирования

Для декодирования Этапа 2 достаточно штатных декодеров. CLI генерирует тесты через `libx264` и встроенный `aac`. В указанной Windows-поставке нет `libfdk_aac`. Для будущего кодировщика используйте внутренний, собранный организацией shared-комплект, например `D:\SDK\ffmpeg-gpl-nonfree-x64` с `bin`, `include`, `lib`. Направьте `FFMPEG_DIR` на этот префикс, добавьте его `bin` в начало `PATH`. Сборку с `--enable-nonfree` нельзя распространять. См. [лицензирование FFmpeg](https://github.com/FFmpeg/FFmpeg/blob/master/LICENSE.md) и [подключение внешних кодеков](https://ffmpeg.org/general.html).

Другой путь — [порт vcpkg](https://vcpkg.io/en/package/ffmpeg.html) с зафиксированной ревизией, совместимой с версией привязок. В отдельном каталоге vcpkg в classic mode выполните команды ниже. Учитывайте, что версия FFmpeg в текущей ветке vcpkg может быть новее поддерживаемой. Проверяйте `ports/ffmpeg/vcpkg.json`. Для сборки из исходников есть [рецепт с x264 и FDK AAC](sdk_setup.md).

```powershell
& "$env:VCPKG_ROOT\vcpkg.exe" install "ffmpeg[avcodec,avformat,swresample,network,ffmpeg,ffprobe,gpl,x264,nonfree,fdk-aac]:x64-windows"
$env:FFMPEG_DIR = "$env:VCPKG_ROOT\installed\x64-windows"
$env:PATH = "$env:FFMPEG_DIR\bin;$env:FFMPEG_DIR\tools\ffmpeg;$env:PATH"
ffmpeg -buildconf
ffmpeg -hide_banner -encoders | Select-String 'libx264|libfdk_aac'
```

## Сборка, контракты и контроль качества

```sh
cargo fmt --all -- --check
cargo build --locked --workspace --features inputs/ffmpeg
cargo clippy --locked --workspace --all-targets --features inputs/ffmpeg -- -D warnings
cargo test --locked --workspace --features inputs/ffmpeg -- --nocapture
```

`inputs::from_config(id, pools, source, project_rate)` создаёт остановленный `VideoInput`. `Disabled` возвращает `None`. При выключенной feature файловый MP4 и сетевой вход возвращают ошибку конфигурации. PNG использует частоту проекта. TestPattern использует свои размеры, fps и тон (1000 Гц в начальной сессии). MP4 сохраняет PTS источника, обрезает хвост AAC и прибавляет длительность файла при каждом переходе через EOF. Сырой Annex B без PTS использует частоту из VUI при наличии. Масштабирования и смены частоты кадров здесь нет.

- Видео поступает в `InputReceiver.video`, звук — в ограниченную очередь `audio`. Регулярно забирайте оба потока. Для 1080p60 можно взять пулы из [контракта ядра](core_contracts.md). Размер видеобуфера проверяйте через `compute_layout(256)` для исходного кадра. Тестовой таблице нужно не менее `ceil(48000/fps) × 8` байт на аудиоблок.
- Для многоканальной схемы оставляйте в аудиопуле место для блоков декодера и межпоточных очередей. При переполнении очередь считает дропы. `stop()` дожидается рабочего потока и освобождает его ссылки. Перед проверкой `stats().in_use` освободите кадры читателей и опустошите или удалите приёмник. Пул лениво возвращает разделяемые буферы.
- `MP4` принимает H.264 с AAC/PCM либо без звука. Потоковый вход принимает Annex B и MPEG-TS, в том числе по TCP, UDP, HTTP и RTSP с TCP-транспортом. Для [сетевых протоколов](https://ffmpeg.org/ffmpeg-protocols.html) задайте положительный `rw_timeout_ms`. Таймер прерывания обновляется для открытия, анализа и чтения. Точность остановки зависит от частоты вызова [AVIOInterruptCB](https://ffmpeg.org/doxygen/8.0/structAVIOInterruptCB.html) самим протоколом. Зависший системный DNS и драйверы проверяйте отдельно.
- `unsafe` разрешён только в `crates/inputs/src/ffi/ffmpeg`. Для каждого блока обязателен комментарий `// SAFETY:`. Указатели принадлежат рабочему потоку. На границу ядра выходят только Rust-кадры с буферами пула. Декодер отключает глобальный нативный лог FFmpeg, чтобы URL с секретами не попали в stderr.

## Воспроизведение приёмочных тестов

Из корня заранее создайте каталог `artifacts/Stage_02_Inputs_FFmpeg/media`. Выполните в нём команды без замены пользовательских файлов. Для повреждённого PNG короткий тест сам создаёт файл из произвольных байтов. Короткие тесты также генерируют 720p30 с моно AAC 44,1 кГц, тестовый MPEG-TS и PNG во временных каталогах.

```sh
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60 -f lavfi -i sine=frequency=1000:sample_rate=48000 -t 5 -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -colorspace bt709 -color_trc bt709 -color_primaries bt709 -c:a aac -ac 2 -ar 48000 -b:a 192k -movflags +faststart test_1080p60.mp4
ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=1000:sample_rate=48000 -t 5 -c:v libx264 -preset veryfast -pix_fmt yuv420p -g 30 -colorspace bt709 -color_trc bt709 -color_primaries bt709 -c:a aac -ac 2 -ar 48000 -b:a 192k -movflags +faststart test_720p30.mp4
ffmpeg -i test_720p30.mp4 -an -c:v copy -bsf:v h264_mp4toannexb -f h264 test_720p30.h264
ffmpeg -f lavfi -i smptehdbars=size=1920x1080 -frames:v 1 test_1080p.png
```

Вернитесь в корень проекта. Запускайте длительные проверки по отдельности. Для сравнения с программным MP4 укажите `SKMIX_MP4_SW=1`. Следующий запуск перезапишет одноимённые CSV и журнал сети.

```sh
cargo test --release --locked -p inputs --no-default-features --test software test_pattern_4x1080p60_5min -- --ignored --nocapture
cargo test --release --locked -p inputs --no-default-features --test software png_1080p60_1min -- --ignored --nocapture
cargo test --release --locked -p inputs --features ffmpeg --test ffmpeg mp4_fixture_seam -- --ignored --nocapture
cargo test --release --locked -p inputs --features ffmpeg --test ffmpeg mp4_loop_10min -- --ignored --nocapture
cargo test --release --locked -p inputs --features ffmpeg --test ffmpeg h264_reconnect -- --ignored --nocapture
cargo test --release --locked -p inputs --features ffmpeg --test stream_local -- --include-ignored --nocapture
```

Для PNG измеряйте процесс теста между `PNG_MEASURE_BEGIN` и `PNG_MEASURE_END`. Загрузка всей машины в процентах равна `100 × ΔCPU_seconds / (Δwall_seconds × число логических процессоров)`. При округлении системного счётчика до нуля сохраняйте также счётчики циклов процесса. В CSV для сравнения RSS берите строки 1 и 10 до остановки, без `stop_us`. Делите `max_abs_av_90k` на 90 для перевода в мс. Локальный источник сети принудительно завершается 5 раз на 3 с. Время восстановления измеряется от перезапуска, время потери — от принудительной остановки.
