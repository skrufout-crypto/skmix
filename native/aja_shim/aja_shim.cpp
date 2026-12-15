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
#include <memory>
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

void open(CNTV2Card &card, const SkConfig &config, bool playback = false) {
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
    auto &features = card.features();
    const auto count = playback ? std::min({features.GetNumVideoOutputs(), features.GetNumFrameStores(),
                                           features.GetNumAudioSystems()}) : channels(card);
    check(config.channel <= count, "No independent SDI store for this channel", SKMIX_INVALID);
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

// Input and output use a single reservation table, including the time
// between configuring a channel and starting its AutoCirculate engine.
class Channel {
protected:
    CNTV2Card card;
    const SkConfig config;
    const NTV2Channel channel;
    const NTV2AudioSystem audio_system;
    const NTV2FrameBufferFormat pixels;
    const uint32_t bit;
    bool claimed = false, exclusive = false, subscribed = false, circulating = false;
    AUTOCIRCULATE_STATUS status;
    static constexpr ULWord signature = 0x534b4d58; // SKMX

    explicit Channel(const SkConfig &cfg)
        : config(cfg), channel(NTV2Channel(cfg.channel - 1)),
          audio_system(NTV2ChannelToAudioSystem(channel)),
          pixels(cfg.pixel_format == SKMIX_V210 ? NTV2_FBF_10BIT_YCBCR : NTV2_FBF_8BIT_YCBCR),
          bit(1u << (cfg.channel - 1)) {}
    Channel(const Channel &) = delete;
    Channel &operator=(const Channel &) = delete;

    void claim(bool playback = false) {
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
            // A capture on a different frame store can still be connected
            // to the physical input we would switch to transmit mode.
            if (playback) {
                NTV2OutputXptID source;
                if (status.IsInput()) {
                    check(card.GetConnectedOutput(GetFrameStoreInputXptFromChannel(NTV2Channel(i)), source),
                          "Cannot inspect active input route", SKMIX_BUSY);
                    check(source != GetSDIInputOutputXptFromChannel(channel),
                          "SDI connector feeds an active capture", SKMIX_BUSY);
                } else {
                    check(card.GetConnectedOutput(GetSDIOutputInputXpt(channel), source),
                          "Cannot inspect active output route", SKMIX_BUSY);
                    check(source != GetFrameStoreOutputXptFromChannel(NTV2Channel(i)),
                          "SDI connector carries another output", SKMIX_BUSY);
                }
            }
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

    ~Channel() noexcept {
        try { release(); } catch (...) {}
    }
};

class Capture : private Channel {
    const SkSink &sink;
    bool lost = false;
    bool was_enabled = false, restore_channel = false, restore_tx = false;
    bool restore_route = false;
    NTV2OutputXptID saved_route = NTV2_XptBlack;
    NTV2Mode saved_mode = NTV2_MODE_INVALID;
    NTV2Buffer video, audio;
    AUTOCIRCULATE_TRANSFER transfer;
    SkFrame frame{};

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

public:
    Capture(const SkConfig &cfg, const SkSink &callbacks) : Channel(cfg), sink(callbacks) {}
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

namespace {

NTV2VideoFormat output_format(uint32_t fps) {
    switch (fps) {
    case 25: return NTV2_FORMAT_1080p_2500;
    case 30: return NTV2_FORMAT_1080p_3000;
    case 50: return NTV2_FORMAT_1080p_5000_A;
    case 60: return NTV2_FORMAT_1080p_6000_A;
    default: throw Failure{SKMIX_INVALID, "Unsupported Corvid output rate"};
    }
}

class Playback : private Channel {
    const SkOutputConfig settings;
    const NTV2VideoFormat format;
    NTV2Buffer video, audio;
    AUTOCIRCULATE_TRANSFER transfer;
    uint64_t scheduled = 0;
    bool started = false, restore = false, restore_tx = false;
    // The Corvid DMA layout uses eight 32-bit words even for a stereo mix.
    static constexpr uint32_t audio_width = 8;
    struct {
        NTV2OutputXptID route;
        NTV2Mode mode;
        NTV2Standard standard;
        NTV2VideoFormat format;
        NTV2FrameBufferFormat pixels;
        NTV2VANCMode vanc;
        NTV2AudioSystem embedder;
        NTV2AudioRate rate;
        NTV2AudioBufferSize size;
        NTV2AudioLoopBack loop;
        ULWord channels;
        bool enabled, audio_enabled, tx;
    } saved{};

    void save_state() {
        bool capturing = false, playing = false;
        check(card.IsAudioInputRunning(audio_system, capturing) &&
              card.IsAudioOutputRunning(audio_system, playing),
              "Cannot verify Corvid audio system availability", SKMIX_BUSY);
        check(!capturing && !playing, "Corvid audio system is in use", SKMIX_BUSY);
        check(card.GetConnectedOutput(GetSDIOutputInputXpt(channel), saved.route) &&
              card.GetSDIOutputStandard(UWord(channel), saved.standard) &&
              card.IsChannelEnabled(channel, saved.enabled) && card.GetMode(channel, saved.mode) &&
              card.GetVideoFormat(saved.format, channel) &&
              card.GetFrameBufferFormat(channel, saved.pixels) &&
              card.GetVANCMode(saved.vanc, channel) &&
              card.GetSDIOutputAudioSystem(channel, saved.embedder) &&
              card.GetSDIOutputAudioEnabled(channel, saved.audio_enabled) &&
              card.GetNumberAudioChannels(saved.channels, audio_system) &&
              card.GetAudioRate(saved.rate, audio_system) &&
              card.GetAudioBufferSize(saved.size, audio_system) &&
              card.GetAudioLoopBack(saved.loop, audio_system) &&
              (!card.features().HasBiDirectionalSDI() || card.GetSDITransmitEnable(channel, saved.tx)),
              "Cannot save Corvid output configuration");
        restore = true;
    }

    void route() {
        check(card.EnableChannel(channel) && card.SetMode(channel, NTV2_MODE_DISPLAY, false) &&
              card.SetVideoFormat(format, false, false, channel) &&
              card.SetVANCMode(NTV2_VANCMODE_OFF, channel) &&
              card.SetFrameBufferFormat(channel, pixels, false),
              "Cannot configure Corvid output frame store");
        check(card.SetNumberAudioChannels(audio_width, audio_system) &&
              card.SetAudioRate(NTV2_AUDIO_48K, audio_system) &&
              card.SetAudioBufferSize(NTV2_AUDIO_BUFFER_SIZE_4MB, audio_system) &&
              card.SetAudioLoopBack(NTV2_AUDIO_LOOPBACK_OFF, audio_system) &&
              card.SetSDIOutputAudioSystem(channel, audio_system) &&
              card.SetSDIOutputAudioEnabled(channel, true),
              "Cannot configure Corvid embedded audio");
        // Configure only the selected destination. In particular do not clear
        // routing, change the reference, or gang any adjacent frame stores.
        if (card.features().HasBiDirectionalSDI() && !saved.tx) {
            check(card.SetSDITransmitEnable(channel, true), "Cannot select SDI transmit mode");
            restore_tx = true;
        }
        check(card.Connect(GetSDIOutputInputXpt(channel), GetFrameStoreOutputXptFromChannel(channel)) &&
              card.SetSDIOutputStandard(UWord(channel), GetNTV2StandardFromVideoFormat(format)),
              "Cannot connect frame store to SDI output");
    }

    void buffers() {
        const NTV2FormatDescriptor raster(format, pixels, NTV2_VANCMODE_OFF);
        const uint32_t bytes = sk_row_bytes(settings) * 1080;
        const uint32_t pcm = (48000 / settings.fps) * audio_width * 4;
        check(raster.IsValid() && raster.GetBytesPerRow() == sk_row_bytes(settings) &&
              raster.GetTotalBytes() == bytes, "Unexpected Corvid playback stride", SKMIX_INVALID);
        check(video.Allocate(bytes, true) && audio.Allocate(pcm, true) &&
              transfer.SetVideoBuffer(static_cast<ULWord *>(video.GetHostPointer()), bytes) &&
              transfer.SetAudioBuffer(static_cast<ULWord *>(audio.GetHostPointer()), pcm),
              "Cannot allocate page-aligned Corvid playback buffers");
    }

public:
    explicit Playback(const SkOutputConfig &cfg)
        : Channel(cfg.device), settings(cfg), format(output_format(cfg.fps)) {}

    void enable() {
        open(card, config, true);
        auto &f = card.features();
        check(f.CanDoVideoFormat(format) && f.CanDoFrameBufferFormat(pixels) &&
              f.GetMaxAudioChannels() >= audio_width, "Unsupported Corvid SDI format", SKMIX_INVALID);
        buffers();
        claim(true);
        save_state();
        route();
        check(card.EnableOutputInterrupt(channel) && card.SubscribeOutputVerticalEvent(channel),
              "Cannot subscribe to Corvid output vertical event");
        subscribed = true;
        // A count without an explicit frame range lets the SDK allocate
        // *free* board memory. Leave room for both a repeat and DMA.
        check(card.AutoCirculateInitForOutput(channel, UWord(settings.preroll + 3), audio_system, 0),
              "Cannot allocate Corvid output ring");
        circulating = true;
    }

    void schedule(const uint8_t *src, uint32_t stride, const int32_t *stereo, uint32_t count) {
        const uint32_t row = sk_row_bytes(settings);
        check(src && stride >= row && stereo && count == 48000 / settings.fps,
              "Invalid Corvid video frame or stereo PCM block", SKMIX_INVALID);
        check(card.AutoCirculateGetStatus(channel, status) && status.CanAcceptMoreOutputFrames(),
              "Corvid output ring unavailable or full");
        auto *dst = static_cast<uint8_t *>(video.GetHostPointer());
        if (stride == row) {
            std::memcpy(dst, src, size_t(row) * 1080);
        } else {
            for (size_t y = 0; y < 1080; ++y)
                std::memcpy(dst + y * row, src + y * stride, row);
        }
        sk_copy_pcm(static_cast<int32_t *>(audio.GetHostPointer()), stereo, count, audio_width);
        // Video and embedded audio have one DMA submission and one lifetime.
        check(card.AutoCirculateTransfer(channel, transfer), "Corvid output DMA failed");
        if (++scheduled == settings.preroll) {
            check(card.AutoCirculateStart(channel), "Cannot start Corvid playback");
            started = true;
        }
    }

    SkOutputStats snapshot() {
        check(card.AutoCirculateGetStatus(channel, status) && !status.IsStopped(),
              "Cannot read active Corvid output status");
        SkOutputStats result{};
        result.scheduled = scheduled;
        result.started = started;
        result.completed = status.GetProcessedFrameCount();
        result.underruns = result.dropped = status.GetDroppedFrameCount();
        result.buffered_video = started ? status.GetBufferLevel() : uint32_t(scheduled);
        // AutoCirculate has a single packet ring for video + PCM. There is
        // no independent audio depth or completion callback timestamp here.
        result.buffered_audio = result.buffered_video * (48000 / settings.fps);
        return result;
    }

    bool shutdown() noexcept {
        bool ok = true;
        auto attempt = [&](auto action) {
            try { if (!action()) ok = false; }
            catch (...) { ok = false; }
        };
        if (circulating) {
            attempt([&] { return card.AutoCirculateStop(channel, true); });
            circulating = false;
        }
        if (subscribed) {
            attempt([&] { return card.UnsubscribeOutputVerticalEvent(channel); });
            subscribed = false;
        }
        if (restore) {
            restore = false;
            if (restore_tx) attempt([&] { return card.SetSDITransmitEnable(channel, false); });
            attempt([&] { return card.Connect(GetSDIOutputInputXpt(channel), saved.route); });
            attempt([&] { return card.SetSDIOutputStandard(UWord(channel), saved.standard); });
            attempt([&] { return card.SetSDIOutputAudioSystem(channel, saved.embedder); });
            attempt([&] { return card.SetSDIOutputAudioEnabled(channel, saved.audio_enabled); });
            attempt([&] { return card.SetAudioLoopBack(saved.loop, audio_system); });
            attempt([&] { return card.SetAudioBufferSize(saved.size, audio_system); });
            attempt([&] { return card.SetAudioRate(saved.rate, audio_system); });
            attempt([&] { return card.SetNumberAudioChannels(saved.channels, audio_system); });
            attempt([&] { return card.SetMode(channel, saved.mode, false); });
            attempt([&] { return card.SetVideoFormat(saved.format, false, false, channel); });
            attempt([&] { return card.SetVANCMode(saved.vanc, channel); });
            attempt([&] { return card.SetFrameBufferFormat(channel, saved.pixels, false); });
            if (!saved.enabled) attempt([&] { return card.DisableChannel(channel); });
        }
        return ok;
    }

    ~Playback() { shutdown(); }
};

} // namespace

extern "C" int32_t skmix_aja_output_open(const SkOutputConfig *config, void **handle, SkError *error) {
    return boundary(error, [&] {
        if (handle) *handle = nullptr;
        check(config && handle && sk_valid_output(*config) && !config->mock_ppm &&
              config->device.channel >= 1 && config->device.channel <= 8 &&
              config->device.multi_format == 1, "Expected independent Corvid multi-format channel",
              SKMIX_INVALID);
        auto playback = std::make_unique<Playback>(*config);
        playback->enable();
        *handle = playback.release();
    });
}

extern "C" int32_t skmix_aja_output_schedule(
    void *handle, const uint8_t *video, uint32_t stride, const int32_t *stereo,
    uint32_t audio_frames, uint64_t, SkError *error) {
    return boundary(error, [&] {
        check(handle, "Missing Corvid playback session", SKMIX_INVALID);
        static_cast<Playback *>(handle)->schedule(video, stride, stereo, audio_frames);
    });
}

extern "C" int32_t skmix_aja_output_poll(void *handle, uint32_t advance,
                                        SkOutputStats *stats, SkError *error) {
    return boundary(error, [&] {
        check(handle && stats && advance <= 1, "Invalid Corvid poll", SKMIX_INVALID);
        *stats = static_cast<Playback *>(handle)->snapshot();
    });
}

extern "C" int32_t skmix_aja_output_close(void *handle, SkError *error) {
    return boundary(error, [&] {
        std::unique_ptr<Playback> playback(static_cast<Playback *>(handle));
        if (playback) check(playback->shutdown(), "Cannot cleanly disable Corvid playback");
    });
}
