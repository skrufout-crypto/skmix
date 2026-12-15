// Built once per missing SDK. Exercise the same ABI and buffer lifetimes as
// the hardware adapters, including short rows of padding and clock resets.
#if defined(SKMIX_DECKLINK) == defined(SKMIX_AJA)
#error "Select exactly one SDI backend"
#elif defined(SKMIX_DECKLINK)
#include "decklink_shim/decklink_shim.h"
#define MOCK_ENUMERATE skmix_decklink_enumerate
#define MOCK_RUN skmix_decklink_run
#define MOCK_OPEN skmix_decklink_output_open
#define MOCK_SCHEDULE skmix_decklink_output_schedule
#define MOCK_POLL skmix_decklink_output_poll
#define MOCK_CLOSE skmix_decklink_output_close
#else
#include "aja_shim/aja_shim.h"
#define MOCK_ENUMERATE skmix_aja_enumerate
#define MOCK_RUN skmix_aja_run
#define MOCK_OPEN skmix_aja_output_open
#define MOCK_SCHEDULE skmix_aja_output_schedule
#define MOCK_POLL skmix_aja_output_poll
#define MOCK_CLOSE skmix_aja_output_close
#endif

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <exception>
#include <memory>
#include <thread>
#include <vector>

namespace {
using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;

#if defined(SKMIX_DECKLINK)
constexpr uint32_t device_count = 12;

SkDevice device(uint32_t index) {
    SkDevice result{};
    const auto model = index < 4 ? "DeckLink Duo 2" : "DeckLink Quad 2";
    const unsigned port = index < 4 ? index + 1 : index - 3;
    result.index = index;
    result.channels = 1;
    result.persistent_id = 1000 + index;
    result.status_known = 1;
    result.signal_locked = 1;
    std::snprintf(result.model, sizeof result.model, "%s", model);
    std::snprintf(result.name, sizeof result.name, "%s (%u)", model, port);
    return result;
}

bool matches(const SkConfig &config, const SkDevice &entry) {
    return config.has_persistent_id ? config.persistent_id == entry.persistent_id
                                    : config.index == entry.index;
}
#else
constexpr uint32_t device_count = 4;

SkDevice device(uint32_t index) {
    constexpr const char *models[] = {"Corvid 44", "Corvid 44 12G", "Corvid 88", "Corvid 24"};
    SkDevice result{};
    result.index = index;
    result.channels = index == 2 ? 8 : 4;
    std::snprintf(result.model, sizeof result.model, "%s", models[index]);
    std::snprintf(result.name, sizeof result.name, "%s (%u)", models[index], unsigned(index + 1));
    std::snprintf(result.serial, sizeof result.serial, "MOCK-%u", unsigned(index));
    return result;
}

bool matches(const SkConfig &config, const SkDevice &entry) {
    return config.serial[0] ? std::strncmp(config.serial, entry.serial, sizeof config.serial) == 0
                            : config.index == entry.index;
}
#endif

// Different capture tests may observe the same simulated source concurrently.
// Playback exclusively owns an endpoint and excludes all such captures.
std::atomic<int32_t> occupancy[device_count][8]{};
struct Reservation {
    std::atomic<int32_t> *slot = nullptr;

    bool claim(uint32_t index, const SkConfig &config, bool output) {
#if defined(SKMIX_DECKLINK)
        (void)config;
        auto &port = occupancy[index][0];
#else
        auto &port = occupancy[index][config.channel - 1];
#endif
        auto old = port.load();
        do {
            if (old < 0 || (output && old)) return false;
        } while (!port.compare_exchange_weak(old, output ? -1 : old + 1));
        slot = &port;
        return true;
    }
    ~Reservation() {
        if (!slot) return;
        if (slot->load() < 0) slot->store(0);
        else slot->fetch_sub(1);
    }
};

struct Playback {
    const SkOutputConfig config;
    Reservation claim;
    SkOutputStats stats{};
    uint32_t phase = 0;
    uint64_t ticks = 0;
    // Audio and video consume the same clock. A FIFO of tick origins keeps
    // completion latency measurable without copying hours of synthetic frames.
    struct Origin { uint64_t ticks, age_ns; };
    std::array<Origin, 10> ring{};

    explicit Playback(const SkOutputConfig &cfg) : config(cfg) {}

    void advance() {
        if (!stats.started) return;
        ++ticks;
        phase += uint32_t(1000000 + config.mock_ppm);
        while (phase >= 1000000) {
            phase -= 1000000;
            if (!stats.buffered_video) {
                ++stats.underruns;
                continue;
            }
            const auto &origin = ring[stats.completed % ring.size()];
            stats.latency_ns = origin.age_ns + (ticks - origin.ticks) * 1000000000 / config.fps;
            stats.max_latency_ns = std::max(stats.max_latency_ns, stats.latency_ns);
            ++stats.completed;
            --stats.buffered_video;
            stats.buffered_audio -= 48000 / config.fps;
        }
    }
};

int32_t fail(SkError *error, int32_t code, const char *message) noexcept {
    if (error) std::snprintf(error->text, sizeof error->text, "%s", message);
    return code;
}

template<class Work>
int32_t boundary(SkError *error, Work work) noexcept {
    if (error) *error = {};
    try {
        return work();
    } catch (const std::exception &e) {
        return fail(error, SKMIX_FAILURE, e.what());
    } catch (...) {
        return fail(error, SKMIX_FAILURE, "Unexpected SDI mock exception");
    }
}

bool wait(const SkSink &sink, Clock::time_point deadline) {
    while (!sink.should_stop(sink.user)) {
        const auto now = Clock::now();
        if (now >= deadline) return true;
        std::this_thread::sleep_until(std::min(deadline, now + 3ms));
    }
    return false;
}

template<class Sample>
void stream(const SkSink &sink, uint32_t pixel_format) {
    constexpr uint32_t height = 1080;
    constexpr uint32_t channels = 16;
    const uint32_t row = pixel_format == SKMIX_UYVY ? 3840 : 5120;
    const uint32_t stride = row + 64;
    std::vector<uint8_t> video(size_t(stride) * height, 0xff);
    for (uint32_t y = 0; y < height; ++y)
        std::memset(video.data() + size_t(y) * stride, int((y + 1) % 251), row);

    // Exactly representable in both PCM widths after normalization to f32.
    constexpr int unit = sizeof(Sample) == 2 ? 2048 : 134217728;
    std::vector<Sample> audio((48000 / 25) * channels);
    for (size_t i = 0; i < audio.size(); i += 2) {
        const int value = (int((i % channels) / 2) + 1) * unit;
        audio[i] = Sample(value);
        audio[i + 1] = Sample(-value);
    }

    SkFrame frame{};
    frame.video = video.data();
    frame.audio = reinterpret_cast<const uint8_t *>(audio.data());
    frame.width = 1920;
    frame.height = height;
    frame.stride = stride;
    frame.pixel_format = pixel_format;
    frame.fps_den = 1;
    frame.audio_channels = channels;
    frame.audio_bits = sizeof(Sample) * 8;

    auto deadline = Clock::now();
    const auto burst = [&](uint32_t fps, uint32_t count) {
        const auto period = std::chrono::milliseconds(1000 / fps);
        frame.fps_num = fps;
        frame.audio_frames = 48000 / fps;
        // Every format/lock transition starts a new device timestamp epoch.
        for (int64_t n = 0; !count || n < count; ++n) {
            if (!wait(sink, deadline)) return false;
            frame.video_pts90k = frame.audio_pts90k = n * (90000 / fps);
            const auto start = Clock::now();
            sink.frame(sink.user, &frame);
            if (sink.elapsed) {
                const auto dt = std::chrono::duration_cast<std::chrono::nanoseconds>(Clock::now() - start);
                sink.elapsed(sink.user, uint64_t(dt.count()));
            }
            deadline += period;
            const auto now = Clock::now();
            if (deadline <= now) deadline = now + period;
        }
        return true;
    };

    if (!burst(25, 5) || !burst(50, 5) || !wait(sink, deadline)) return;
    SkFrame loss{};
    loss.no_signal = 1;
    loss.video_pts90k = loss.audio_pts90k = -1;
    sink.frame(sink.user, &loss);
    deadline = Clock::now() + 120ms;
    if (!burst(50, 5)) return;
    // Deliberately omit the loss flag this time to exercise the watchdog.
    deadline = Clock::now() + 650ms;
    burst(50, 0);
}
} // namespace

extern "C" int32_t MOCK_ENUMERATE(SkDevice *out, uint32_t capacity, uint32_t *count, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        if (!count || (!out && capacity))
            return fail(error, SKMIX_INVALID, "Invalid SDI enumeration storage");
        *count = device_count;
        for (uint32_t i = 0; i < std::min(capacity, device_count); ++i) {
            out[i] = device(i);
#if defined(SKMIX_DECKLINK)
            const auto owners = occupancy[i][0].load();
            out[i].busy = owners < 0 ? 2 : (owners > 0 ? 1 : 0);
#endif
        }
        return SKMIX_OK;
    });
}

extern "C" int32_t MOCK_RUN(const SkConfig *config, const SkSink *sink, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        if (!config || !sink || !sink->frame || !sink->should_stop)
            return fail(error, SKMIX_INVALID, "Missing SDI capture arguments");
        if (config->pixel_format != SKMIX_UYVY && config->pixel_format != SKMIX_V210)
            return fail(error, SKMIX_INVALID, "Unsupported SDI pixel format");
        for (uint32_t i = 0; i < device_count; ++i) {
            const auto entry = device(i);
            if (!matches(*config, entry)) continue;
#if defined(SKMIX_AJA)
            if (!config->channel || config->channel > entry.channels)
                return fail(error, SKMIX_INVALID, "SDI channel not available on this Corvid");
#endif
            if (sink->should_stop(sink->user)) return SKMIX_OK;
            Reservation claim;
            if (!claim.claim(i, *config, false))
                return fail(error, SKMIX_BUSY, "SDI port is in use for playback");
            if (config->pixel_format == SKMIX_UYVY) stream<int16_t>(*sink, SKMIX_UYVY);
            else stream<int32_t>(*sink, SKMIX_V210);
            return SKMIX_OK;
        }
        return fail(error, SKMIX_UNAVAILABLE, "SDI device not found");
    });
}

extern "C" int32_t MOCK_OPEN(const SkOutputConfig *config, void **handle, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        if (handle) *handle = nullptr;
        if (!config || !handle || !sk_valid_output(*config) ||
            config->mock_ppm < -10000 || config->mock_ppm > 10000)
            return fail(error, SKMIX_INVALID, "Invalid SDI playback settings");
        const auto &selector = config->device;
        for (uint32_t i = 0; i < device_count; ++i) {
            const auto entry = device(i);
            if (!matches(selector, entry)) continue;
#if defined(SKMIX_AJA)
            if (!selector.channel || selector.channel > entry.channels || selector.multi_format != 1)
                return fail(error, SKMIX_INVALID, "Expected independent Corvid multi-format channel");
#else
            if (selector.full_duplex > 1)
                return fail(error, SKMIX_INVALID, "Invalid DeckLink duplex mode");
#endif
            auto playback = std::make_unique<Playback>(*config);
            if (!playback->claim.claim(i, selector, true))
                return fail(error, SKMIX_BUSY, "SDI port already in use");
            *handle = playback.release();
            return SKMIX_OK;
        }
        return fail(error, SKMIX_UNAVAILABLE, "SDI device not found");
    });
}

extern "C" int32_t MOCK_SCHEDULE(void *handle, const uint8_t *video, uint32_t stride,
                                 const int32_t *stereo, uint32_t audio_frames,
                                 uint64_t age_ns, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        auto *p = static_cast<Playback *>(handle);
        if (!p || (video && stride < sk_row_bytes(p->config)) ||
            !stereo || audio_frames != 48000 / p->config.fps)
            return fail(error, SKMIX_INVALID, "Invalid SDI frame or stereo PCM block");
        auto &s = p->stats;
        if (s.buffered_video >= p->ring.size())
            return fail(error, SKMIX_FAILURE, "SDI playback buffer full");
        p->ring[s.scheduled % p->ring.size()] = {p->ticks, age_ns};
        ++s.scheduled;
        ++s.buffered_video;
        s.buffered_audio += audio_frames;
        if (s.buffered_video >= p->config.preroll) s.started = 1;
        return SKMIX_OK;
    });
}

extern "C" int32_t MOCK_POLL(void *handle, uint32_t advance, SkOutputStats *stats, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        auto *p = static_cast<Playback *>(handle);
        if (!p || !stats || advance > 1)
            return fail(error, SKMIX_INVALID, "Invalid SDI playback poll");
        if (advance) p->advance();
        *stats = p->stats;
        return SKMIX_OK;
    });
}

extern "C" int32_t MOCK_CLOSE(void *handle, SkError *error) {
    return boundary(error, [&]() -> int32_t {
        delete static_cast<Playback *>(handle);
        return SKMIX_OK;
    });
}
