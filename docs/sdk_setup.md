# Подготовка SDK для SKMIX

Сборка Cargo по умолчанию обходится без SDK, драйверов плат и CMake. Для входов Этапа 2 используйте [инструкцию по сборке с FFmpeg](build_ffmpeg.md). Флаги передаются из `app` и отражаются в журнале уровня `debug`. Храните SDK и результаты сборки вне Git. Зафиксируйте используемый релиз, архитектуру x64 и версию драйвера станции.

## FFmpeg и H.264 с AAC

Скачайте [исходники FFmpeg](https://ffmpeg.org/download.html). Подготовьте x64-библиотеки x264 и Fraunhofer FDK AAC, заголовки и файлы pkg-config под выбранный компилятор. Для Linux или совместимого окружения сборки MSYS2 задайте локальный префикс и выполните в дереве FFmpeg следующие команды.

```sh
export PKG_CONFIG_PATH="$DEPS/lib/pkgconfig:$PKG_CONFIG_PATH"
./configure --prefix="$FFMPEG_PREFIX" --enable-shared --disable-static \
  --enable-gpl --enable-libx264 --enable-nonfree --enable-libfdk-aac
make -j4
make install
"$FFMPEG_PREFIX/bin/ffmpeg" -buildconf
"$FFMPEG_PREFIX/bin/ffmpeg" -encoders
```

Проверьте наличие `libx264` и `libfdk_aac`. При интеграции передайте адаптеру `include`, `lib` и каталог динамических библиотек той же сборки. Профили NVENC, QSV и AMF проверяйте на реальной видеокарте с соответствующим драйвером. Сборку с `--enable-nonfree` держите внутри компании и не публикуйте бинарники в GitHub Releases. См. [подключение внешних библиотек](https://ffmpeg.org/general.html) и [лицензионные ограничения FFmpeg](https://github.com/FFmpeg/FFmpeg/blob/master/LICENSE.md). Флаг Cargo — `gpl-codecs`.

## NDI SDK 6

Получите [NDI SDK](https://ndi.video/for-developers/ndi-sdk/) и установите совместимый Runtime ветки 6 на каждой станции. Для адаптера `ndi` подготовьте заголовок `Processing.NDI.Lib.h` и библиотеку x64 из одной поставки. При [динамической загрузке](https://docs.ndi.video/all/developing-with-ndi/sdk/dynamic-loading-of-ndi-libraries) проверяйте версию и доступность функций до открытия источников. Вызовите `NDIlib_initialize`, проверьте результат, освободите приёмники и отправители до `NDIlib_destroy`. Порядок описан в [документации NDI](https://docs.ndi.video/all/developing-with-ndi/sdk/startup-and-shutdown).

## Haivision SRT 1.5

Выберите конкретный [релиз libsrt 1.5.x](https://github.com/Haivision/srt/releases) и установите зависимости из [руководства по сборке](https://github.com/Haivision/srt/blob/master/docs/build/build.md), включая OpenSSL для шифрования. Выполните в каталоге исходников SRT следующие команды.

```sh
cmake -S . -B build -DENABLE_ENCRYPTION=ON -DCMAKE_BUILD_TYPE=Release
cmake --build build --config Release
cmake --install build --config Release --prefix "$SRT_PREFIX"
```

Будущий адаптер `srt` использует заголовки и библиотеку из этого префикса. Проверьте соединение локальной пары Caller и Listener, одинаковые настройки шифрования и обработку разрыва. Перед передачей пароля в нативную библиотеку проверьте ограничения [SRTO_PASSPHRASE](https://github.com/Haivision/srt/blob/master/docs/API/API-socket-options.md#srto_passphrase) в единицах конкретной версии SDK. Схема v1 считает символы Unicode.

## Blackmagic Desktop Video SDK

Загрузите [Desktop Video SDK](https://www.blackmagicdesign.com/developer/product/capture-and-playback) и совместимый драйвер. В Desktop Video Setup проверьте профиль и привязку разъёмов. [Профиль DeckLink](https://sdk-doc.blackmagicdesign.com/decklink-sdk/HighLevel/profiles.html) может быть общим у пары субдевайсов. На следующем этапе сверяйте ID и режимы через перечисление устройств при запуске. Для Windows подготовьте интерфейсы COM из поставки SDK, для Linux — заголовки и диспетчер SDK. Флаг — `decklink`.

```powershell
$env:DECKLINK_SDK_DIR = 'D:\SDK\DeckLink'
cmake -S native/decklink_shim -B target/native/decklink
```

## AJA Corvid PCIe

Для флага `aja-ntv2` возьмите [libajantv2 под MIT](https://github.com/aja-video/libajantv2) и совместимый драйвер платы. Сверьте перечень поддерживаемых карт и параметры проекта с README выбранной версии. Соберите библиотеку под тот же x64 toolchain, что и будущий адаптер.

```powershell
$env:AJA_NTV2_SDK_DIR = 'D:\SDK\libajantv2'
cmake -S $env:AJA_NTV2_SDK_DIR -B target/ntv2 -DCMAKE_BUILD_TYPE=Release
cmake --build target/ntv2 --config Release
cmake -S native/aja_shim -B target/native/aja
```

Проверьте серийный номер, каналы, режим multi-format и одновременную работу входов с выходом. U-TAP относится к `capture` и использует Media Foundation на Windows либо V4L2 на Linux.

## Что проверяет CMake сейчас

Обе локальные цели типа `INTERFACE` проверяют путь к SDK, если он задан. Они не собирают драйверы и не экспортируют работающие функции. Контракты [DeckLink](../native/decklink_shim/README.md) и [AJA](../native/aja_shim/README.md) используют C ABI, непрозрачный дескриптор и коды возврата. Исключения C++ должны перехватываться внутри адаптера. Единственное локальное разрешение `unsafe` находится на модуле `inputs::ffi::ffmpeg`.
