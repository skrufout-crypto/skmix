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

Адаптер `srt` использует заголовки и библиотеку из этого префикса. Проверьте соединение локальной пары Caller и Listener, одинаковые настройки шифрования и обработку разрыва. Перед передачей пароля в нативную библиотеку проверьте ограничения [SRTO_PASSPHRASE](https://github.com/Haivision/srt/blob/master/docs/API/API-socket-options.md#srto_passphrase) в единицах конкретной версии SDK. Схема v1 считает символы Unicode.

## Аппаратные входы

Для DeckLink и AJA Corvid используйте [инструкции Этапа 4](capture_hardware.md). Cargo собирает собственные C++17 адаптеры с установленными SDK через `DECKLINK_SDK_DIR` и `AJA_NTV2_SDK_DIR`. Независимые тестовые реализации используют [тот же C ABI](../native/skmix_sdi.h). Драйверы и SDK хранятся отдельно.

U-TAP и другие UVC-устройства относятся к `capture`. Адаптеры используют Media Foundation и WASAPI на Windows, V4L2 и ALSA на Linux. Границы разрешённых FFI-модулей проверяет [скрипт аудита](../scripts/check_inputs_ffi.py).
