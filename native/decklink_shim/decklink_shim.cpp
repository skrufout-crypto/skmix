#include "decklink_shim.h"

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <oleauto.h>
#include "DeckLinkAPI_h.h"
#else
#include "DeckLinkAPI.h"
#endif

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <mutex>
#include <string>
#include <thread>

namespace {
using namespace std::chrono_literals;

struct Failure {
    int32_t code;
    const char* message;
    HRESULT result = S_OK;
};

void check(HRESULT result, const char* message, int32_t code = SKMIX_FAILURE) {
    if (result != S_OK)
        throw Failure{code, message, result};
}

#ifdef _WIN32
using Flag = BOOL;
struct Apartment {
    Apartment() {
        const HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        if (result != S_OK && result != S_FALSE)
            throw Failure{SKMIX_FAILURE, "DeckLink worker requires COM MTA", result};
    }
    ~Apartment() { CoUninitialize(); }
};
#else
using Flag = bool;
#endif

template<typename Action>
int32_t boundary(SkError* error, Action action) noexcept {
    if (error)
        *error = {};
    try {
#ifdef _WIN32
        Apartment com;
#endif
        action();
        return SKMIX_OK;
    } catch (const Failure& failure) {
        if (error) {
            if (failure.result == S_OK)
                std::snprintf(error->text, sizeof error->text, "%s", failure.message);
            else
                std::snprintf(error->text, sizeof error->text, "%s (0x%08x)",
                              failure.message, static_cast<unsigned>(failure.result));
        }
        return failure.code;
    } catch (...) {
        if (error)
            std::snprintf(error->text, sizeof error->text, "Unexpected DeckLink exception");
        return SKMIX_FAILURE;
    }
}

struct Release {
    template<typename T>
    void operator()(T* value) const noexcept { value->Release(); }
};
template<typename T> using Ref = std::unique_ptr<T, Release>;

template<typename T>
Ref<T> query(IUnknown* object, REFIID iid) {
    void* value = nullptr;
    if (object->QueryInterface(iid, &value) != S_OK)
        return {};
    return Ref<T>(static_cast<T*>(value));
}

Ref<IDeckLinkIterator> devices() {
#ifdef _WIN32
    void* raw = nullptr;
    check(CoCreateInstance(CLSID_CDeckLinkIterator, nullptr, CLSCTX_INPROC_SERVER,
                           IID_IDeckLinkIterator, &raw),
          "Desktop Video driver unavailable", SKMIX_UNAVAILABLE);
    return Ref<IDeckLinkIterator>(static_cast<IDeckLinkIterator*>(raw));
#else
    Ref<IDeckLinkIterator> iterator(CreateDeckLinkIteratorInstance());
    if (!iterator)
        throw Failure{SKMIX_UNAVAILABLE, "Desktop Video driver unavailable"};
    return iterator;
#endif
}

template<typename T, typename Iterator>
Ref<T> next(Iterator* iterator) {
    T* value = nullptr;
    const HRESULT result = iterator->Next(&value);
    if (result == S_FALSE)
        return {};
    check(result, "DeckLink enumeration failed");
    return Ref<T>(value);
}

struct Label {
#ifdef _WIN32
    BSTR value = nullptr;
    ~Label() { SysFreeString(value); }
    std::string utf8() const {
        if (!value)
            return {};
        const int chars = static_cast<int>(SysStringLen(value));
        const int bytes = WideCharToMultiByte(CP_UTF8, 0, value, chars, nullptr, 0, nullptr, nullptr);
        std::string result(bytes, '\0');
        if (bytes)
            WideCharToMultiByte(CP_UTF8, 0, value, chars, result.data(), bytes, nullptr, nullptr);
        return result;
    }
#else
    const char* value = nullptr;
    ~Label() { std::free(const_cast<char*>(value)); }
    std::string utf8() const { return value ? value : ""; }
#endif

    template<size_t N>
    void copy(char (&dest)[N]) const {
        const auto text = utf8();
        size_t bytes = text.size() < N ? text.size() : N - 1;
        while (bytes && (static_cast<unsigned char>(text[bytes]) & 0xC0) == 0x80)
            --bytes;
        std::memcpy(dest, text.data(), bytes);
        dest[bytes] = '\0';
    }
};

int64_t attribute(IUnknown* object, BMDDeckLinkAttributeID id) {
    auto attributes = query<IDeckLinkProfileAttributes>(object, IID_IDeckLinkProfileAttributes);
    int64_t value = 0;
    if (!attributes || attributes->GetInt(id, &value) != S_OK)
        throw Failure{SKMIX_UNAVAILABLE, "Required DeckLink profile attribute unavailable"};
    return value;
}

int64_t busy_state(IDeckLink* device) {
    const auto status = query<IDeckLinkStatus>(device, IID_IDeckLinkStatus);
    int64_t busy = 0;
    if (!status || status->GetInt(bmdDeckLinkStatusBusy, &busy) != S_OK)
        throw Failure{SKMIX_BUSY, "Cannot verify DeckLink device availability"};
    return busy;
}

SkDevice describe(IDeckLink* device, uint32_t index) {
    SkDevice info{};
    info.index = index;
    info.channels = 1; // One enumerated endpoint per sub-device.
    info.persistent_id = attribute(device, BMDDeckLinkPersistentID);
    Label display, model;
    check(device->GetDisplayName(&display.value), "Cannot read DeckLink display name");
    check(device->GetModelName(&model.value), "Cannot read DeckLink model");
    display.copy(info.name);
    model.copy(info.model);
    const auto duplex = attribute(device, BMDDeckLinkDuplex);
    info.full_duplex = duplex == bmdDuplexFull;
    info.inactive = duplex == bmdDuplexInactive;
    if (auto status = query<IDeckLinkStatus>(device, IID_IDeckLinkStatus)) {
        int64_t busy = 0;
        Flag locked = false;
        if (status->GetInt(bmdDeckLinkStatusBusy, &busy) == S_OK) {
            info.status_known = 1;
            info.busy = static_cast<uint32_t>(busy);
        }
        if (status->GetFlag(bmdDeckLinkStatusVideoInputSignalLocked, &locked) == S_OK)
            info.signal_locked = locked != 0;
    }
    return info;
}

Ref<IDeckLink> select_device(const SkConfig& config) {
    auto iterator = devices();
    uint32_t index = 0;
    while (auto device = next<IDeckLink>(iterator.get())) {
        if (config.has_persistent_id
                ? attribute(device.get(), BMDDeckLinkPersistentID) == config.persistent_id
                : index == config.index)
            return device;
        ++index;
    }
    throw Failure{SKMIX_UNAVAILABLE, "Requested DeckLink sub-device was not found"};
}

// Duo 2 and Quad 2 share a profile across a pair of physical connectors.
// Changing it would stop active capture/playback on the other endpoint.
void require_idle_group(IDeckLink* device, IDeckLinkProfile* target) {
    if (busy_state(device))
        throw Failure{SKMIX_BUSY, "DeckLink profile change would interrupt a busy device"};
    IDeckLinkProfileIterator* peers = nullptr;
    check(target->GetPeers(&peers), "Cannot verify other DeckLink profile members");
    Ref<IDeckLinkProfileIterator> iterator(peers);
    if (!iterator)
        throw Failure{SKMIX_BUSY, "Cannot verify DeckLink profile group"};
    while (auto peer = next<IDeckLinkProfile>(iterator.get())) {
        IDeckLink* raw = nullptr;
        check(peer->GetDevice(&raw), "Cannot identify DeckLink profile member");
        Ref<IDeckLink> other(raw);
        if (!other || busy_state(other.get()))
            throw Failure{SKMIX_BUSY, "Another port in this DeckLink profile is in use"};
    }
}

bool choose_duplex(IDeckLink* device, bool full, const SkSink& sink) {
    const auto wanted = full ? bmdDuplexFull : bmdDuplexHalf;
    if (attribute(device, BMDDeckLinkDuplex) == wanted)
        return true;
    auto manager = query<IDeckLinkProfileManager>(device, IID_IDeckLinkProfileManager);
    if (!manager)
        throw Failure{SKMIX_UNAVAILABLE, "Requested DeckLink duplex mode unavailable"};
    const auto id = full ? bmdProfileOneSubDeviceFullDuplex : bmdProfileTwoSubDevicesHalfDuplex;
    IDeckLinkProfile* raw = nullptr;
    check(manager->GetProfile(id, &raw), "Requested DeckLink profile unavailable", SKMIX_UNAVAILABLE);
    Ref<IDeckLinkProfile> target(raw);
    if (!target || attribute(target.get(), BMDDeckLinkDuplex) != wanted)
        throw Failure{SKMIX_INVALID, "Requested profile would deactivate this DeckLink port"};
    require_idle_group(device, target.get());
    if (sink.should_stop(sink.user))
        return false;
    check(target->SetActive(), "Cannot change DeckLink profile", SKMIX_BUSY);
    const auto deadline = std::chrono::steady_clock::now() + 3s;
    while (!sink.should_stop(sink.user)) {
        Flag active = false;
        if (target->IsActive(&active) == S_OK && active &&
            attribute(device, BMDDeckLinkDuplex) == wanted)
            return true;
        if (std::chrono::steady_clock::now() >= deadline)
            throw Failure{SKMIX_FAILURE, "DeckLink profile activation timed out"};
        std::this_thread::sleep_for(5ms);
    }
    return false;
}

// The SDK retains the frame. A modern video buffer needs a balanced read
// access even if mapping fails or the receiving application throws.
class VideoRead {
#ifdef SKMIX_DECKLINK_VIDEO_BUFFER
    Ref<IDeckLinkVideoBuffer> buffer;
    bool started = false;
#endif
public:
    const uint8_t* map(IDeckLinkVideoInputFrame* frame) {
        void* bytes = nullptr;
#ifdef SKMIX_DECKLINK_VIDEO_BUFFER
        buffer = query<IDeckLinkVideoBuffer>(frame, IID_IDeckLinkVideoBuffer);
        if (!buffer || buffer->StartAccess(bmdBufferAccessRead) != S_OK)
            return nullptr;
        started = true;
        const HRESULT result = buffer->GetBytes(&bytes);
#else
        const HRESULT result = frame->GetBytes(&bytes);
#endif
        return result == S_OK ? static_cast<const uint8_t*>(bytes) : nullptr;
    }

    ~VideoRead() {
#ifdef SKMIX_DECKLINK_VIDEO_BUFFER
        if (started)
            buffer->EndAccess(bmdBufferAccessRead);
#endif
    }
};

struct AudioSpec {
    uint32_t channels;
    uint32_t bits;
};

class Callback final : public IDeckLinkInputCallback {
    std::atomic<ULONG> references{1};
    std::atomic<bool> serving{false};
    const SkSink sink;
    const AudioSpec audio;

    HRESULT publish(IDeckLinkVideoInputFrame* video, IDeckLinkAudioInputPacket* packet) {
        SkFrame frame{};
        frame.video_pts90k = frame.audio_pts90k = -1;
        VideoRead read;
        if (video && (video->GetFlags() & bmdFrameHasNoInputSource)) {
            frame.no_signal = 1;
        } else if (video) {
            const auto format = video->GetPixelFormat();
            const auto width = video->GetWidth();
            const auto height = video->GetHeight();
            const auto stride = video->GetRowBytes();
            if ((format != bmdFormat8BitYUV && format != bmdFormat10BitYUV) ||
                width <= 0 || height <= 0 || stride <= 0)
                return E_FAIL;
            frame.width = static_cast<uint32_t>(width);
            frame.height = static_cast<uint32_t>(height);
            frame.stride = static_cast<uint32_t>(stride);
            frame.pixel_format = format == bmdFormat10BitYUV ? SKMIX_V210 : SKMIX_UYVY;
            const uint64_t fps = rate.load();
            frame.fps_num = static_cast<uint32_t>(fps >> 32);
            frame.fps_den = static_cast<uint32_t>(fps);
            BMDTimeValue stamp = 0, duration = 0;
            if (video->GetStreamTime(&stamp, &duration, 90000) == S_OK)
                frame.video_pts90k = stamp;
            frame.video = read.map(video);
            if (!frame.video)
                return E_FAIL;
        }
        if (packet && !frame.no_signal) {
            const auto samples = packet->GetSampleFrameCount();
            void* data = nullptr;
            if (samples > 0) {
                if (packet->GetBytes(&data) != S_OK || !data)
                    return E_FAIL;
                frame.audio = static_cast<const uint8_t*>(data);
                frame.audio_frames = static_cast<uint32_t>(samples);
                frame.audio_channels = audio.channels;
                frame.audio_bits = audio.bits;
                BMDTimeValue stamp = 0;
                if (packet->GetPacketTime(&stamp, 90000) == S_OK)
                    frame.audio_pts90k = stamp;
            }
        }
        if (frame.video || frame.no_signal || frame.audio)
            sink.frame(sink.user, &frame);
        return S_OK;
    }

public:
    std::atomic<bool> accepting{false}, failed{false};
    std::atomic<uint32_t> pending_mode{0};
    std::atomic<uint64_t> rate{0};

    Callback(const SkSink& output, AudioSpec pcm) : sink(output), audio(pcm) {}

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void** value) noexcept override {
        if (!value)
            return E_POINTER;
        *value = nullptr;
        const auto unknown = IID_IUnknown;
        if (std::memcmp(&id, &unknown, sizeof unknown) &&
            std::memcmp(&id, &IID_IDeckLinkInputCallback, sizeof unknown))
            return E_NOINTERFACE;
        *value = static_cast<IDeckLinkInputCallback*>(this);
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() noexcept override { return ++references; }
    ULONG STDMETHODCALLTYPE Release() noexcept override {
        const auto left = --references;
        if (!left)
            delete this;
        return left;
    }

    HRESULT STDMETHODCALLTYPE VideoInputFormatChanged(
        BMDVideoInputFormatChangedEvents, IDeckLinkDisplayMode* mode,
        BMDDetectedVideoInputFormatFlags) noexcept override {
        try {
            // Pause/Enable/Flush/Start can block. Only notify the worker here.
            if (mode)
                pending_mode.store(static_cast<uint32_t>(mode->GetDisplayMode()));
            return S_OK;
        } catch (...) {
            failed.store(true);
            return E_FAIL;
        }
    }

    HRESULT STDMETHODCALLTYPE VideoInputFrameArrived(
        IDeckLinkVideoInputFrame* video, IDeckLinkAudioInputPacket* packet) noexcept override {
        using Clock = std::chrono::steady_clock;
        const auto start = sink.elapsed ? Clock::now() : Clock::time_point{};
        // The SDK serializes frames. Also guard against a reentrant delivery:
        // exposing concurrent mutable Rust callback state would be unsound.
        if (serving.exchange(true)) {
            failed.store(true);
            return E_FAIL;
        }
        HRESULT result = S_OK;
        try {
            if (accepting.load()) {
                result = publish(video, packet);
                if (sink.elapsed) {
                    const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(
                        Clock::now() - start);
                    sink.elapsed(sink.user, static_cast<uint64_t>(elapsed.count()));
                }
            }
        } catch (...) {
            result = E_FAIL;
        }
        if (result != S_OK)
            failed.store(true);
        serving.store(false);
        return result;
    }

    void drain() const {
        // Seq-cst gate: the worker closes accepting before observing serving.
        // A delivery either acquired serving first and is waited out here,
        // or it sees the closed gate before it can touch the Rust context.
        while (serving.load())
            std::this_thread::yield();
    }
};

class Capture {
    Ref<IDeckLinkInput> input;
    Ref<Callback> callback;
    const BMDPixelFormat pixels;
    BMDDisplayMode current = bmdModeHD1080p50;
    bool video_enabled = false, audio_enabled = false, attached = false, started = false;

    AudioSpec enable_audio() {
        // Embedded PCM is interleaved by the SDK. Rust extracts the requested
        // stereo pair while the SDK packet is still borrowed by the callback.
        for (const uint32_t channels : {16u, 8u, 2u}) {
            for (const auto type : {bmdAudioSampleType32bitInteger, bmdAudioSampleType16bitInteger}) {
                if (input->EnableAudioInput(bmdAudioSampleRate48kHz, type, channels) == S_OK) {
                    audio_enabled = true;
                    return {channels, type == bmdAudioSampleType32bitInteger ? 32u : 16u};
                }
            }
        }
        throw Failure{SKMIX_FAILURE, "Cannot enable DeckLink 48 kHz embedded audio"};
    }

    void update_rate(BMDDisplayMode mode) {
        IDeckLinkDisplayMode* raw = nullptr;
        check(input->GetDisplayMode(mode, &raw), "Unknown DeckLink display mode");
        Ref<IDeckLinkDisplayMode> display(raw);
        BMDTimeValue duration = 0;
        BMDTimeScale scale = 0;
        check(display->GetFrameRate(&duration, &scale), "Cannot read DeckLink frame rate");
        if (duration <= 0 || duration > UINT32_MAX || scale <= 0 || scale > UINT32_MAX)
            throw Failure{SKMIX_FAILURE, "Invalid DeckLink frame rate"};
        callback->rate.store((static_cast<uint64_t>(scale) << 32) | static_cast<uint32_t>(duration));
    }

public:
    Capture(IDeckLink* device, bool v210)
        : input(query<IDeckLinkInput>(device, IID_IDeckLinkInput)),
          pixels(v210 ? bmdFormat10BitYUV : bmdFormat8BitYUV) {
        if (!input)
            throw Failure{SKMIX_UNAVAILABLE, "DeckLink port has no active input"};
        auto attrs = query<IDeckLinkProfileAttributes>(device, IID_IDeckLinkProfileAttributes);
        Flag detection = false;
        if (!attrs || attrs->GetFlag(BMDDeckLinkSupportsInputFormatDetection, &detection) != S_OK ||
            !detection)
            throw Failure{SKMIX_UNAVAILABLE, "DeckLink automatic format detection unavailable"};
    }

    void start(const SkSink& sink) {
        check(input->EnableVideoInput(current, pixels, bmdVideoInputEnableFormatDetection),
              "Cannot enable DeckLink video with automatic detection", SKMIX_BUSY);
        video_enabled = true;
        callback.reset(new Callback(sink, enable_audio()));
        update_rate(current);
        check(input->SetCallback(callback.get()), "Cannot register DeckLink input callback");
        attached = true;
        callback->accepting.store(true);
        check(input->StartStreams(), "Cannot start DeckLink streams");
        started = true;
    }

    void service() {
        if (callback->failed.load())
            throw Failure{SKMIX_FAILURE, "Cannot read DeckLink input frame"};
        const auto mode = static_cast<BMDDisplayMode>(callback->pending_mode.exchange(0));
        if (!mode || mode == bmdModeUnknown || mode == current)
            return;
        callback->accepting.store(false);
        check(input->PauseStreams(), "Cannot pause DeckLink for mode change");
        callback->drain();
        check(input->EnableVideoInput(mode, pixels, bmdVideoInputEnableFormatDetection),
              "Cannot switch DeckLink input mode");
        check(input->FlushStreams(), "Cannot flush DeckLink after mode change");
        update_rate(mode);
        current = mode;
        callback->accepting.store(true);
        check(input->StartStreams(), "Cannot resume DeckLink after mode change");
    }

    ~Capture() {
        if (callback)
            callback->accepting.store(false);
        if (attached)
            input->SetCallback(nullptr);
        if (started)
            input->StopStreams();
        if (callback)
            callback->drain();
        if (audio_enabled)
            input->DisableAudioInput();
        if (video_enabled)
            input->DisableVideoInput();
    }
};

// Serialize profile checks with other input opens. Only the worker acquires
// this lock and releases it as soon as the driver reports capture started.
std::mutex open_mutex;

} // namespace

extern "C" int32_t skmix_decklink_enumerate(SkDevice* out, uint32_t capacity,
                                            uint32_t* count, SkError* error) {
    return boundary(error, [&] {
        if (!count || (capacity && !out))
            throw Failure{SKMIX_INVALID, "Invalid DeckLink enumeration buffer"};
        *count = 0;
        auto iterator = devices();
        while (auto device = next<IDeckLink>(iterator.get())) {
            if (*count < capacity)
                out[*count] = describe(device.get(), *count);
            ++*count;
        }
    });
}

extern "C" int32_t skmix_decklink_run(const SkConfig* config, const SkSink* sink, SkError* error) {
    return boundary(error, [&] {
        if (!config || !sink || !sink->frame || !sink->should_stop ||
            config->pixel_format > SKMIX_V210 || config->full_duplex > 1)
            throw Failure{SKMIX_INVALID, "Invalid DeckLink input settings"};
        std::unique_lock<std::mutex> opening(open_mutex, std::defer_lock);
        while (!opening.try_lock()) {
            if (sink->should_stop(sink->user))
                return;
            std::this_thread::sleep_for(5ms);
        }
        if (sink->should_stop(sink->user))
            return;
        auto device = select_device(*config);
        if (!choose_duplex(device.get(), config->full_duplex != 0, *sink))
            return;
        const auto busy = busy_state(device.get());
        if ((busy & bmdDeviceCaptureBusy) ||
            (!config->full_duplex && (busy & bmdDevicePlaybackBusy)))
            throw Failure{SKMIX_BUSY, "DeckLink input already in use"};
        Capture capture(device.get(), config->pixel_format == SKMIX_V210);
        if (sink->should_stop(sink->user))
            return;
        capture.start(*sink);
        opening.unlock();
        while (!sink->should_stop(sink->user)) {
            capture.service();
            std::this_thread::sleep_for(5ms);
        }
    });
}
