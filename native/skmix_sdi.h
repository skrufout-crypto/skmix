#ifndef SKMIX_SDI_H
#define SKMIX_SDI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* SKMIX-owned C interface. No vendor types cross this boundary.
 * The caller zeroes all structs. Fixed strings are terminated UTF-8.
 * A run owns the device from open through shutdown. It must join callbacks
 * before returning. Only should_stop may run concurrently with a frame. */
enum { SKMIX_UYVY = 0, SKMIX_V210 = 1 };
enum { SKMIX_OK = 0, SKMIX_UNAVAILABLE = 1, SKMIX_INVALID = 2,
       SKMIX_BUSY = 3, SKMIX_FAILURE = 4 };
typedef struct { char text[512]; } SkError;
typedef struct {
    int64_t persistent_id;
    uint32_t index, channels;
    char name[256], model[128], serial[128];
    uint32_t status_known, busy, signal_locked, full_duplex, inactive;
} SkDevice;
typedef struct {
    int64_t persistent_id;
    uint32_t index, has_persistent_id, full_duplex, channel, multi_format, pixel_format;
    char serial[128];
} SkConfig;

/* Playback handles are thread-affine. Open, schedule, poll and close on the
 * same OS worker. A successful open must be paired with exactly one close.
 * The handle is consumed even when close reports an error.
 *
 * schedule borrows 1080 rows of video (at least 3840/5120 bytes per row)
 * and 48000/fps stereo sample frames of signed 32-bit interleaved PCM.
 * The shim copies both before returning. Output channels above L/R are
 * silent. age_ns is the elapsed time since the mixer tick, measured at
 * submission. Playback starts automatically after preroll submissions.
 *
 * poll(0) is observational. poll(1) also advances a mock by one MasterClock
 * period once started. Real hardware ignores advance and requires ppm=0.
 * In the accelerated mock, video may be null to simulate a DMA transfer.
 */
typedef struct {
    SkConfig device;
    uint32_t fps, preroll, audio_channels;
    int32_t mock_ppm;
} SkOutputConfig;

typedef struct {
    uint64_t scheduled, completed, underruns, late, dropped;
    uint64_t latency_ns, max_latency_ns;
    uint32_t buffered_video, buffered_audio, started;
} SkOutputStats;

/* Valid only during the callback. Positive strides. Video absence and
 * signal loss are different: no_signal=1 means SDI unlocked; a null video
 * pointer with no_signal=0 may carry standalone audio. PCM is little-endian,
 * interleaved signed 16 or 32 bit at 48000 Hz. Use -1 for unknown PTS. */
typedef struct {
    const uint8_t *video, *audio;
    int64_t video_pts90k, audio_pts90k;
    uint32_t width, height, stride, fps_num, fps_den, pixel_format, no_signal;
    uint32_t audio_frames, audio_channels, audio_bits;
} SkFrame;
typedef struct {
    void *user;
    int32_t (*should_stop)(void *user);
    void (*frame)(void *user, const SkFrame *frame);
    void (*elapsed)(void *user, uint64_t nanos); /* optional duration observer */
} SkSink;
#ifdef __cplusplus
}

inline bool sk_valid_output(const SkOutputConfig &config) noexcept {
    return (config.fps == 25 || config.fps == 30 || config.fps == 50 || config.fps == 60) &&
           config.preroll >= 2 && config.preroll <= 5 && config.device.pixel_format <= SKMIX_V210 &&
           (config.audio_channels == 2 || config.audio_channels == 8);
}

inline uint32_t sk_row_bytes(const SkOutputConfig &config) noexcept {
    return config.device.pixel_format == SKMIX_UYVY ? 3840 : 5120;
}

inline void sk_copy_pcm(int32_t *target, const int32_t *stereo, uint32_t count,
                        uint32_t channels) noexcept {
    for (uint32_t i = 0; i < count; ++i) {
        *target++ = *stereo++;
        *target++ = *stereo++;
        for (uint32_t c = 2; c < channels; ++c) *target++ = 0;
    }
}
#endif
#endif
