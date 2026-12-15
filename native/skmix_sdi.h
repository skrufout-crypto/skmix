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
#endif
#endif
