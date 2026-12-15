#include "aja_shim.h"

#include "ajabase/system/process.h"
#include "ntv2card.h"
#include "ntv2formatdescriptor.h"
#include "ntv2signalrouter.h"
#include "ntv2utils.h"

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <exception>
#include <map>
#include <mutex>
#include <string>
#include <thread>

namespace {
using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;
static_assert(sizeof(ULWord) == 4, "NTV2 DMA words must be 32 bits");

struct Failure {
    int32_t code;
    const char *reason;
};

void check(bool ok, const char *reason, int32_t code = SKMIX_FAILURE) {
    if (!ok) throw Failure{code, reason};
}

template<class Work>
int32_t boundary(SkError *error, Work work) noexcept {
    if (error) *error = {};
    try {
        work();
        return SKMIX_OK;
    } catch (const Failure &e) {
        if (error) std::snprintf(error->text, sizeof error->text, "%s", e.reason);
        return e.code;
    } catch (const std::exception &e) {
        if (error) std::snprintf(error->text, sizeof error->text, "AJA: %s", e.what());
    } catch (...) {
        if (error) std::snprintf(error->text, sizeof error->text, "AJA: unexpected exception");
    }
    return SKMIX_FAILURE;
}

bool supported(NTV2DeviceID id) {
    switch (id) {
        case DEVICE_ID_CORVID24:
        case DEVICE_ID_CORVID44:
        case DEVICE_ID_CORVID44_GEN3:
        case DEVICE_ID_CORVID44_8KMK:
        case DEVICE_ID_CORVID44_8K:
        case DEVICE_ID_CORVID44_2X4K:
        case DEVICE_ID_CORVID44_PLNR:
        case DEVICE_ID_CORVID88:
        case DEVICE_ID_CORVID88_GEN3:
            return true;
        default:
            return false;
    }
}

UWord channels(CNTV2Card &card) {
    // Some firmware personalities expose more SDI spigots than independent
    // frame stores. Never alias two channels onto the same store or audio DMA.
    auto &f = card.features();
    return std::min({f.GetNumVideoInputs(), f.GetNumFrameStores(), f.GetNumAudioSystems()});
}

void open(CNTV2Card &card, const SkConfig &config) {
    if (!config.serial[0]) {
        check(config.index < card.MaxNumDevices() && card.Open(UWord(config.index)) &&
              supported(card.GetDeviceID()), "Corvid not found at device index", SKMIX_UNAVAILABLE);
    } else {
        check(std::memchr(config.serial, 0, sizeof config.serial) != nullptr,
              "Unterminated device serial", SKMIX_INVALID);
        std::string serial;
        for (UWord i = 0; i < card.MaxNumDevices(); ++i) {
            if (!card.Open(i)) continue;
            if (supported(card.GetDeviceID()) && card.GetSerialNumberString(serial) &&
                serial == config.serial) break;
            card.Close();
        }
        check(card.IsOpen(), "Corvid serial not present", SKMIX_UNAVAILABLE);
    }
    check(card.IsDeviceReady(), "Corvid is not ready", SKMIX_UNAVAILABLE);
    check(config.channel <= channels(card), "No independent SDI store for this channel", SKMIX_INVALID);
}

// Only configuration and teardown take this lock. Include channels waiting
// for cable lock in the reservation even when AutoCirculate isn't running.
struct Board {
    uint32_t mask = 0;
    NTV2TaskMode saved_task = NTV2_TASK_MODE_INVALID;
    bool saved_multi = false;
    bool changed_task = false;
    bool changed_multi = false;
};
std::mutex board_mutex;
std::map<UWord, Board> boards;

class Capture {
    CNTV2Card card;
    const SkConfig &config;
    const SkSink &sink;
    const NTV2Channel channel;
    const NTV2AudioSystem audio_system;
    const NTV2FrameBufferFormat pixels;
    const uint32_t bit;
    bool claimed = false, exclusive = false, subscribed = false, circulating = false;
    bool lost = false;
    bool was_enabled = false, restore_channel = false, restore_tx = false;
    bool restore_route = false;
    NTV2OutputXptID saved_route = NTV2_XptBlack;
    NTV2Mode saved_mode = NTV2_MODE_INVALID;
    NTV2Buffer video, audio;
    AUTOCIRCULATE_TRANSFER transfer;
    AUTOCIRCULATE_STATUS status;
    SkFrame frame{};
    static constexpr ULWord signature = 0x534b4d58; // SKMX

    void claim() {
        std::lock_guard<std::mutex> lock(board_mutex);
        auto &features = card.features();
        const bool multi = config.multi_format != 0;
        check(!multi || features.CanDoMultiFormat(), "Multi-format unavailable on this Corvid",
              SKMIX_INVALID);
        const auto index = card.GetIndexNumber();
        auto existing = boards.find(index);
        bool shared = existing != boards.end();
        check(!shared || !(existing->second.mask & bit), "SDI channel already reserved", SKMIX_BUSY);
        for (UWord i = 0; i < features.GetNumFrameStores(); ++i) {
            check(card.AutoCirculateGetStatus(NTV2Channel(i), status), "Cannot query AutoCirculate");
            if (status.IsStopped()) continue;
            check(i != UWord(channel) && status.GetAudioSystem() != audio_system,
                  "Frame store or audio system already in use", SKMIX_BUSY);
            shared = true;
        }
        bool current_multi = false;
        NTV2TaskMode task;
        check(card.GetTaskMode(task) &&
              (!features.CanDoMultiFormat() || card.GetMultiFormatMode(current_multi)),
              "Cannot query Corvid board mode");
        check(!shared || (multi && current_multi && task == NTV2_OEM_TASKS),
              "Cannot change global mode while another channel is active", SKMIX_BUSY);
        ULWord owner = 0;
        int32_t pid = 0;
        check(card.GetStreamingApplication(owner, pid), "Cannot query Corvid stream owner");
        check(!owner || !pid, "Corvid is reserved exclusively", SKMIX_BUSY);
        if (!multi) {
            exclusive = card.AcquireStreamForApplication(signature, int32_t(AJAProcess::GetPid()));
            check(exclusive, "Corvid in use by another application", SKMIX_BUSY);
        }
        auto &board = boards[index];
        board.mask |= bit;
        claimed = true;
        if (shared) return;
        board.saved_task = task;
        board.saved_multi = current_multi;
        if (task != NTV2_OEM_TASKS) {
            check(card.SetTaskMode(NTV2_OEM_TASKS), "Cannot select OEM task mode");
            board.changed_task = true;
        }
        if (current_multi != multi) {
            check(card.SetMultiFormatMode(multi), "Cannot configure multi-format");
            board.changed_multi = true;
        }
    }

    void configure() {
        // Preallocate page-aligned DMA storage for the largest supported raster
        // and a full 16-channel audio block, including SDI format changes.
        check(video.Allocate(6 * 1024 * 1024, true) && audio.Allocate(256 * 1024, true),
              "Cannot allocate Corvid DMA buffers");
        check(card.features().CanDoFrameBufferFormat(pixels), "Unsupported pixel format", SKMIX_INVALID);
        claim();
        check(card.IsChannelEnabled(channel, was_enabled) && card.GetMode(channel, saved_mode),
              "Cannot read frame store state");
        restore_channel = true;
        check(card.EnableChannel(channel) && card.SetMode(channel, NTV2_MODE_CAPTURE, false),
              "Cannot enable input frame store");
        if (card.features().HasBiDirectionalSDI()) {
            bool tx = false;
            check(card.GetSDITransmitEnable(channel, tx), "Cannot read SDI direction");
            if (tx) {
                check(card.SetSDITransmitEnable(channel, false), "Cannot select SDI receive mode");
                restore_tx = true;
            }
        }
        const auto input = GetFrameStoreInputXptFromChannel(channel);
        const auto source = GetSDIInputOutputXptFromChannel(channel);
        check(card.GetConnectedOutput(input, saved_route), "Cannot query SDI routing");
        if (source != saved_route) {
            check(card.Connect(input, source), "Cannot route SDI to its frame store");
            restore_route = true;
        }
        const auto max_channels = card.features().GetMaxAudioChannels();
        check(max_channels >= 8, "Missing 8-channel SDI audio", SKMIX_INVALID);
        frame.audio_channels = max_channels >= 16 ? 16 : 8;
        frame.audio_bits = 32;
        frame.pixel_format = config.pixel_format;
        check(card.SetAudioSystemInputSource(audio_system, NTV2_AUDIO_EMBEDDED,
                                             NTV2ChannelToEmbeddedAudioInput(channel)) &&
              card.SetNumberAudioChannels(frame.audio_channels, audio_system) &&
              card.SetAudioRate(NTV2_AUDIO_48K, audio_system) &&
              card.SetAudioBufferSize(NTV2_AUDIO_BUFFER_SIZE_4MB, audio_system) &&
              card.SetAudioLoopBack(NTV2_AUDIO_LOOPBACK_OFF, audio_system),
              "Cannot configure embedded audio");
        check(card.EnableInputInterrupt(channel) && card.SubscribeInputVerticalEvent(channel),
              "Cannot subscribe to input vertical interrupts");
        subscribed = true;
    }

    bool start(NTV2VideoFormat format) {
        if (!IsProgressivePicture(format) || !card.features().CanDoVideoFormat(format)) return false;
        const NTV2FormatDescriptor raster(format, pixels, NTV2_VANCMODE_OFF);
        if (!raster.IsValid() || raster.GetRasterWidth() > 1920 || raster.GetRasterHeight() > 1080 ||
            raster.GetTotalBytes() > video.GetByteCount()) return false;
        ULWord numerator = 0, denominator = 0;
        if (!GetFramesPerSecond(GetNTV2FrameRateFromVideoFormat(format), numerator, denominator))
            return false;
        frame.width = raster.GetRasterWidth();
        frame.height = raster.GetRasterHeight();
        frame.stride = raster.GetBytesPerRow();
        frame.fps_num = numerator;
        frame.fps_den = denominator;
        check(card.SetVideoFormat(format, false, false, channel) &&
              card.SetVANCMode(NTV2_VANCMODE_OFF, channel) &&
              card.SetFrameBufferFormat(channel, pixels, false), "Cannot set SDI input format");
        check(transfer.SetVideoBuffer(static_cast<ULWord *>(video.GetHostPointer()), raster.GetTotalBytes()) &&
              transfer.SetAudioBuffer(static_cast<ULWord *>(audio.GetHostPointer()), audio.GetByteCount()),
              "Cannot configure DMA transfer");
        // A frame count without a fixed start lets the SDK find an unused
        // contiguous range under its own device-memory allocation lock.
        check(card.AutoCirculateInitForInput(channel, 4, audio_system, 0), "Cannot allocate capture ring");
        circulating = true;
        check(card.AutoCirculateStart(channel), "Cannot start AutoCirculate");
        return true;
    }

    void abort_ring() {
        // Abort avoids waiting for another VBI on an unplugged source.
        if (circulating) {
            check(card.AutoCirculateStop(channel, true), "Cannot abort AutoCirculate");
            circulating = false;
        }
    }

    void publish() {
        const auto bytes = transfer.GetCapturedAudioByteCount();
        const auto block = frame.audio_channels * 4;
        check(bytes <= audio.GetByteCount() && bytes % block == 0, "Invalid SDI PCM transfer size");
        frame.video = static_cast<const uint8_t *>(video.GetHostPointer());
        frame.audio = bytes ? static_cast<const uint8_t *>(audio.GetHostPointer()) : nullptr;
        frame.audio_frames = bytes / block;
        // The frame stamp is the 64-bit, 48 kHz board clock at the capture
        // VBI. Both payloads originate from this exact AutoCirculate transfer.
        const auto ticks = transfer.GetTransferStatus().GetFrameStamp().acAudioClockTimeStamp;
        frame.video_pts90k = ticks ? int64_t(ticks * 15 / 8) : -1;
        frame.audio_pts90k = frame.video_pts90k;
        const auto started = Clock::now();
        sink.frame(sink.user, &frame);
        if (sink.elapsed) {
            const auto dt = std::chrono::duration_cast<std::chrono::nanoseconds>(Clock::now() - started);
            sink.elapsed(sink.user, uint64_t(dt.count()));
        }
        lost = false;
    }

    void signal_lost() {
        if (lost) return;
        SkFrame loss{};
        loss.no_signal = 1;
        loss.video_pts90k = loss.audio_pts90k = -1;
        sink.frame(sink.user, &loss);
        lost = true;
    }

    void release() {
        if (!claimed && !exclusive) return;
        std::lock_guard<std::mutex> lock(board_mutex);
        if (claimed) {
            auto iter = boards.find(card.GetIndexNumber());
            auto &board = iter->second;
            board.mask &= ~bit;
            if (!board.mask) {
                const Board saved = board;
                boards.erase(iter);
                bool idle = true;
                for (UWord i = 0; i < card.features().GetNumFrameStores() && idle; ++i)
                    idle = card.AutoCirculateGetStatus(NTV2Channel(i), status) && status.IsStopped();
                if (idle && saved.changed_multi) card.SetMultiFormatMode(saved.saved_multi);
                if (idle && saved.changed_task) card.SetTaskMode(saved.saved_task);
            }
        }
        if (exclusive) card.ReleaseStreamForApplication(signature, int32_t(AJAProcess::GetPid()));
    }

public:
    Capture(const SkConfig &cfg, const SkSink &callbacks)
        : config(cfg), sink(callbacks), channel(NTV2Channel(cfg.channel - 1)),
          audio_system(NTV2ChannelToAudioSystem(channel)),
          pixels(cfg.pixel_format == SKMIX_V210 ? NTV2_FBF_10BIT_YCBCR : NTV2_FBF_8BIT_YCBCR),
          bit(1u << (cfg.channel - 1)) {}
    Capture(const Capture &) = delete;
    Capture &operator=(const Capture &) = delete;

    ~Capture() noexcept {
        try { abort_ring(); } catch (...) {}
        try {
            if (subscribed) card.UnsubscribeInputVerticalEvent(channel);
            if (restore_route) card.Connect(GetFrameStoreInputXptFromChannel(channel), saved_route);
            if (restore_tx) card.SetSDITransmitEnable(channel, true);
            if (restore_channel) {
                card.SetMode(channel, saved_mode, false);
                if (!was_enabled) card.DisableChannel(channel);
            }
        } catch (...) {}
        try { release(); } catch (...) {}
    }

    void run() {
        open(card, config);
        configure();
        const auto source = NTV2ChannelToInputSource(channel);
        auto format = NTV2_FORMAT_UNKNOWN;
        auto candidate = NTV2_FORMAT_UNKNOWN;
        auto last_frame = Clock::now();
        auto next_probe = last_frame;
        while (!sink.should_stop(sink.user)) {
            const auto now = Clock::now();
            if (circulating && now - last_frame >= 500ms) {
                abort_ring();
                signal_lost();
                candidate = NTV2_FORMAT_UNKNOWN;
            }
            if (now >= next_probe || !circulating) {
                next_probe = now + 20ms;
                const auto detected = card.GetInputVideoFormat(source);
                if (detected != format || !circulating) {
                    abort_ring();
                    // Two matching reads suppress transient standards while the receiver locks.
                    if (detected != NTV2_FORMAT_UNKNOWN && detected == candidate && start(detected)) {
                        format = detected;
                        last_frame = Clock::now();
                    } else {
                        if (detected == NTV2_FORMAT_UNKNOWN || detected == candidate ||
                            now - last_frame >= 500ms) signal_lost();
                        candidate = detected;
                        std::this_thread::sleep_for(8ms);
                        continue;
                    }
                }
            }
            check(card.AutoCirculateGetStatus(channel, status), "Cannot read capture status");
            if (status.IsRunning() && status.HasAvailableInputFrame()) {
                if (!card.AutoCirculateTransfer(channel, transfer)) {
                    abort_ring();
                    signal_lost();
                    candidate = NTV2_FORMAT_UNKNOWN;
                    continue;
                }
                publish();
                last_frame = Clock::now();
            } else {
                std::this_thread::sleep_for(2ms);
            }
        }
        abort_ring();
    }
};
} // namespace

extern "C" int32_t skmix_aja_enumerate(SkDevice *out, uint32_t capacity, uint32_t *count, SkError *error) {
    return boundary(error, [&] {
        check(count && (out || !capacity), "Invalid enumeration storage", SKMIX_INVALID);
        *count = 0;
        for (UWord i = 0; i < CNTV2Card::MaxNumDevices(); ++i) {
            CNTV2Card card;
            if (!card.Open(i) || !supported(card.GetDeviceID())) continue;
            const auto n = (*count)++;
            if (n >= capacity) continue;
            auto &device = out[n];
            device = {};
            device.index = i;
            device.channels = channels(card);
            std::string serial;
            card.GetSerialNumberString(serial);
            std::snprintf(device.name, sizeof device.name, "%s", card.GetDisplayName().c_str());
            std::snprintf(device.model, sizeof device.model, "%s", card.GetModelName().c_str());
            std::snprintf(device.serial, sizeof device.serial, "%s", serial.c_str());
        }
    });
}

extern "C" int32_t skmix_aja_run(const SkConfig *config, const SkSink *sink, SkError *error) {
    return boundary(error, [&] {
        check(config && sink && sink->should_stop && sink->frame, "Missing capture arguments", SKMIX_INVALID);
        check(config->channel >= 1 && config->channel <= 8 && config->multi_format <= 1 &&
              (config->pixel_format == SKMIX_UYVY || config->pixel_format == SKMIX_V210),
              "Invalid Corvid channel or pixel format", SKMIX_INVALID);
        if (!sink->should_stop(sink->user)) Capture(*config, *sink).run();
    });
}
