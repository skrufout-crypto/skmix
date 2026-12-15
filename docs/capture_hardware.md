# Аппаратные входы SKMIX

Входы работают в исходном разрешении. Интерфейс движка — `inputs::from_channel_config` с отдельными `ChannelId` и `InputPools` для каждого тракта. Запуск асинхронный. После `start` проверяйте `InputReceiver::status()`, включая ошибки открытия. Забирайте последний кадр и опустошайте звуковую очередь. После `stop` освободите кадры и приёмник до проверки `pool.stats().in_use`.

## Сборка и безопасный выбор

Поддерживаются Windows 11 x64 с MSVC и Linux x64 с C++17. Нужен Rust stable. Базовый путь без нативных адаптеров проверяется с Rust 1.82. На Windows установите Visual Studio Build Tools с компонентами C++ и Windows SDK. На Ubuntu пригодятся `build-essential cmake pkg-config libudev-dev`. SDK, прошивки, драйверы и конфигурации станции храните вне Git.

```sh
cargo build --locked --workspace --no-default-features
cargo test --locked -p inputs --test sdi_mock -- --nocapture
cargo test --locked -p inputs --no-default-features --features decklink --test sdi_mock
cargo test --locked -p inputs --no-default-features --features aja-ntv2 --test sdi_mock
python scripts/check_inputs_ffi.py
```

Вторая команда при отсутствии обеих переменных SDK запускает две группы проверок. Пакет `inputs` включает оба флага SDI по умолчанию. В `app` флаги включаются отдельно. Сборка с заданным, но некорректным путём завершается ошибкой. В сборке без SDK методы `enumerate` помечают записи `mock = true`. Фабрика и `new` отказывают в физическом захвате, синтетика доступна только через `new_mock`. В сборке с SDK `new_mock` отказывает. Для каждого адаптера выбор независим.

### Контракт SDI

[Собственные типы C ABI](../native/skmix_sdi.h) не зависят от заголовков поставщиков. Синхронный вызов `run` живёт на рабочем потоке до отмены и завершения всех обратных вызовов. Структуры видео и звука заимствуются на время одного вызова. Исключения C++ преобразуются в код и текст. В Rust только модули `ffi/decklink` и `ffi/aja` имеют доступ к нативным указателям SDI. Настройка воспроизведения описана в [руководстве по выходам SDI и HDMI](sdi_hdmi_output.md).

| Пиксели 1920×1080 | Полезные байты строки | Размер кадра в пуле |
|---|---:|---:|
| Uyvy422 / Yuyv422 | 3840 | 4 147 200 |
| V210 | 5120 | 5 529 600 |
| Nv12 | 1920 | 3 317 760 с шагом 2048 |

Используйте `PoolPresets::for_sports_1080p().v210_inputs` для V210. Учитывайте 256-байтное выравнивание каждой строки. Обработка SDI не масштабирует кадр и не понижает разрядность. При совпадении шага строки одна непрерывная копия заменяет построчный цикл. Публикация ограничена по времени, занятый слот или исчерпание пула отражаются в `rejected`. Контрольный поток принимает уведомления о формате и потере сигнала. После 500 мс тишины либо явного флага потери состояние переходит в `SignalLost` без пересоздания входа.

Звук хранится как чередующиеся f32 L/R 48 кГц. `audio_channel_pair = 0` выбирает 1–2, `1` выбирает 3–4, `7` выбирает 15–16. Проверьте, сколько каналов реально отдаёт устройство. Для недоступной пары не подставляется другая дорожка. У SDI ведутся отдельные счётчики ошибок звука и пропущенных интервалов PTS. При смене стандарта или сбросе аппаратного счётчика новая эпоха продолжает общую шкалу 90 кГц.

## DeckLink

Скачайте [Desktop Video и Desktop Video SDK](https://www.blackmagicdesign.com/developer/products/capture-and-playback/sdk-and-software). Установите драйвер и проверьте карту в Desktop Video Setup. На Windows нужен `Win/include/DeckLinkAPI.idl`, MIDL генерирует COM-интерфейсы в каталоге сборки Cargo. На Linux нужны `Linux/include/DeckLinkAPI.h` и `DeckLinkAPIDispatch.cpp`, а при запуске — установленный Desktop Video с библиотекой драйвера. Можно указать прямо каталог с интерфейсами. Используйте абсолютный путь и одну версию файлов SDK.

```powershell
$env:DECKLINK_SDK_DIR = 'D:\SDK\DeckLink'
cargo build --locked -p inputs --no-default-features --features decklink
```

```sh
export DECKLINK_SDK_DIR="$HOME/sdk/DeckLink"
cargo build --locked -p inputs --no-default-features --features decklink
```

Сначала вызовите `DeckLinkInput::enumerate()`. Для сохранения привязки используйте `device_persistent_id`. При указанном ID подмена устройства по индексу исключена. Привязка разъёмов одной карты по [таблице профилей Blackmagic](https://sdk-doc.blackmagicdesign.com/decklink-sdk/HighLevel/profiles.html) приведена ниже.

| Плата | Half, SDI по возрастанию индекса от 0 | Full, вход / парный выход |
|---|---|---|
| Duo 2 | 1, 3, 2, 4 | 1/2, 3/4. Индексы 2 и 3 неактивны |
| Quad 2 | 1, 3, 5, 7, 2, 4, 6, 8 | 1/2, 3/4, 5/6, 7/8. Индексы 4–7 неактивны |

Для независимых входов задайте `duplex_mode = "Half"`. Изменение профиля затрагивает оба разъёма группы. Перед изменением адаптер проверяет занятость всех её участников. При занятом порте или недоступном статусе смена отклоняется. Не меняйте профиль в эфире. При `Full` учитывайте назначение второго разъёма. Маска `busy` использует значения 1 для захвата и 2 для воспроизведения. Перед началом захвата `signal_locked = false` ещё не доказывает отсутствие сигнала.

Автоопределение формата включено на входе. Уведомление о смене стандарта передаётся рабочему потоку для переоткрытия видеорежима. На Windows поток инициализирует COM MTA. При остановке адаптер закрывает доступ к обработчику, снимает callback до StopStreams и освобождает объекты COM после выхода активного обработчика.

## AJA Corvid

Установите драйвер AJA, совместимый с платой и прошивкой. Для [libajantv2 18.0.0, MIT](https://github.com/aja-video/libajantv2/releases/tag/ntv2_18_0_0) используйте отдельную папку вне проекта. В ней выполните команды ниже. На Windows используйте консоль x64 MSVC. На Linux предварительно установите `libudev-dev` и опустите аргумент `-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL`.

```sh
git clone --depth 1 --branch ntv2_18_0_0 https://github.com/aja-video/libajantv2.git
cmake -S libajantv2 -B aja-build -DCMAKE_BUILD_TYPE=Release -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL -DAJANTV2_DISABLE_DEMOS=ON -DAJANTV2_DISABLE_DRIVER=ON -DAJANTV2_DISABLE_TESTS=ON -DAJANTV2_DISABLE_TOOLS=ON -DAJANTV2_DISABLE_PLUGIN_LOAD=ON -DAJANTV2_DISABLE_RDMA=ON -DAJANTV2_BUILD_SHARED=OFF
cmake --build aja-build --config Release --parallel 4
cmake --install aja-build --config Release --prefix ./aja-install
```

Укажите абсолютный путь установки с `include/libajantv2` и статической библиотекой в `lib` или `lib64`. Для Windows нужна Release с `/MD`. Вернитесь в корень SKMIX.

```powershell
$env:AJA_NTV2_SDK_DIR = 'D:\SDK\aja-install'
cargo build --locked -p inputs --no-default-features --features aja-ntv2
```

```sh
export AJA_NTV2_SDK_DIR="$HOME/sdk/aja-install"
cargo build --locked -p inputs --no-default-features --features aja-ntv2
```

`AjaCorvidInput::enumerate()` показывает доступные независимые тракты, ограниченные числом SDI-входов, FrameStore и AudioSystem. Используйте `device_serial` и `sdi_channel` от 1 до числа доступных трактов. Для Corvid 44/88 задайте `multi_format = true` на всех совместно работающих входах. Например, входы SDI 1 и 3 занимают FrameStore 1 и 3, со своими AudioSystem и кольцами AutoCirculate. Общая таблица маршрутов не очищается. Несовместимая смена общего режима при активном соседнем канале отклоняется. У Corvid 44 12G проверяйте активную прошивку. Для Corvid 24 используйте `multi_format = false`.

## USB и PCIe

Для `capture` подготовьте [FFmpeg и libclang](build_ffmpeg.md). На Ubuntu дополнительно установите `libasound2-dev linux-libc-dev`. На Windows используются [MFEnumDeviceSources](https://learn.microsoft.com/en-us/windows/win32/medfound/enumerating-video-capture-devices), [асинхронный Source Reader](https://learn.microsoft.com/en-us/windows/win32/medfound/using-the-source-reader-in-asynchronous-mode) и WASAPI. Выбирайте стабильный symbolic link, особенно у двух одинаковых карт. Для звука укажите точное имя или ID WASAPI. Автоматический выбор требует единственного совпадения по ContainerId или имени. В Linux выбирайте `/dev/videoN` из `capture::enumerate()` и при необходимости укажите ALSA PCM в `audio_device_name`, например `plughw:CARD=Capture,DEV=0`. Используется [перебор V4L2](https://docs.kernel.org/userspace-api/media/v4l/vidioc-enum-fmt.html) и одноплоскостное API mmap.

В `AutoUncompressedFirst` сравниваются точные размеры и частота, включая 29,97 и 59,94 для запросов 30 и 60. Порядок выбора — NV12, затем YUY2/YUYV, затем MJPEG. Явная настройка выбирает только указанный транспорт. MJPEG декодируется libavcodec в NV12 без изменения геометрии. При зависании или отключении читатель пересоздаётся с задержкой `ReconnectBackoff`. Наличие аудиопакетов не продлевает срок ожидания видео.

| Устройство | Режим проверки | Состояние |
|---|---|---|
| [AJA U-TAP SDI](https://www.aja.com/products/u-tap-sdi) | USB 3, 1080p50/60, NV12 или YUY2, стерео | Требуется физическая проверка конкретной версии и драйвера |
| USB 2.0, включая карты на MS2109 | Родное разрешение и частота, MJPEG при отсутствии несжатого режима | Требуется физическая карта. Формат нельзя вывести только из названия модели |
| Виртуальная NDI Webcam | YUY2 1280×720, 30000/1001 | Выбор режима проверен в Windows. Не подтверждает работу U-TAP |

## Протокол стенда

Перечисление устройств не меняет профили. Чтобы собрать только один адаптер, укажите его флаг и `--no-default-features`.

```sh
cargo test --locked -p inputs --release --test hardware enumerate -- --ignored --exact --nocapture
cargo test --locked -p inputs --no-default-features --features capture --release --test capture list_devices -- --ignored --exact --nocapture
```

Пример для свободного Half-порта. Вместо `<ID>` подставьте десятичный persistent ID из перечисления. Для Corvid задайте драйвер `aja`, серийный номер и `SKMIX_SDI_CHANNEL`. При работе с mock используйте `SKMIX_SDI_MOCK=1` без переменных SDK.

```powershell
$env:SKMIX_SDI_DRIVER = 'decklink'
$env:SKMIX_SDI_ID = '<ID>'
$env:SKMIX_SDI_SECONDS = '900'
$env:SKMIX_SDI_PIXEL = 'UYVY'
$env:SKMIX_SDI_PAIR = '0'
cargo test --release --locked -p inputs --test hardware bench -- --ignored --exact --nocapture
```

Повторите с `V210` и парой `1`. Для проверки повторного открытия задайте `SKMIX_SDI_CYCLES=5` и сократите длительность. Измеряйте после прогрева и отдельно фиксируйте время открытия. Сравнивайте начальный и конечный RSS, максимум, хендлы, потери PTS, замены непрочитанных кадров и отказы пула. Время callback DeckLink включает получение адреса кадра в SDK и обработку в Rust, AJA — обработку после DMA. В отдельном прогоне выполните смену частоты 25 ↔ 50/60 и три отключения кабеля. Для времени от физической коммутации нужны независимые метки события. Интервал между статусами сам по себе включает время отключения.

```powershell
$env:SKMIX_CAPTURE_DEVICE = '<symbolic link или имя>'
$env:SKMIX_CAPTURE_WIDTH = '1920'
$env:SKMIX_CAPTURE_HEIGHT = '1080'
$env:SKMIX_CAPTURE_FPS = '50'
$env:SKMIX_CAPTURE_SECONDS = '900'
$env:SKMIX_CAPTURE_REQUIRE_RAW = '1'
$env:SKMIX_CAPTURE_REQUIRE_AUDIO = '1'
cargo test --release --locked -p inputs --no-default-features --features capture --test capture capture_five_restarts -- --ignored --exact --nocapture
cargo test --release --locked -p inputs --no-default-features --features capture --test capture capture_live -- --ignored --exact --nocapture
cargo test --release --locked -p inputs --no-default-features --features capture --test capture capture_hotplug -- --ignored --exact --nocapture
```

Для недорогой карты задайте 600 секунд, `SKMIX_CAPTURE_REQUIRE_RAW=0` и собственную частоту. В тесте `capture_hotplug` отключайте и подключайте USB только после `READY`. Протоколы сохраняйте вне Git. CI на отдельной виртуальной машине Ubuntu пробует создать одноразовую камеру v4l2loopback. Если подходящий модуль ядра недоступен, это отражается в сводке как SKIP.

## Как читать результаты

Обычный `bench` собирает метрики даже при запланированных отключениях. Его успешное завершение подтверждает корректность кадров, остановку и возврат буферов. Для непрерывных физических испытаний добавьте `SKMIX_SDI_STRICT=1`. Тогда тест требует не менее 900 секунд, не менее 50 кадров в секунду с допуском на граничный кадр, присутствие аудио, отсутствие потерь и превышений 2 мс, рост RSS не выше 10 МиБ. Полученный нулевой PCM подтверждает доставку пакетов. Для проверки маршрутизации нужны разные тоны на парах.

На Windows `CaptureInput::stop` освобождает источник, reader, аудиоклиент и завершает рабочий поток. Одна ссылка на платформу Media Foundation остаётся у адаптера между перезапусками. Последний `MFShutdown` при уничтожении адаптера измеряйте отдельно. Для проверки без звука задайте `SKMIX_CAPTURE_DISABLE_AUDIO=1` и снимите требование аудио.
