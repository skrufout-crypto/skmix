#ifndef SKMIX_DECKLINK_SHIM_H
#define SKMIX_DECKLINK_SHIM_H

#include "../skmix_sdi.h"

#ifdef __cplusplus
extern "C" {
#endif

/* Read-only. *count is the total, even if capacity is zero. */
int32_t skmix_decklink_enumerate(SkDevice *out, uint32_t capacity,
                                uint32_t *count, SkError *error);

/* The calling worker owns the session. All frame borrows end before return. */
int32_t skmix_decklink_run(const SkConfig *config, const SkSink *sink, SkError *error);

/* See skmix_sdi.h for playback data layout and ownership. */
int32_t skmix_decklink_output_open(const SkOutputConfig *config, void **handle, SkError *error);
int32_t skmix_decklink_output_schedule(void *handle, const uint8_t *video, uint32_t stride,
                                    const int32_t *stereo, uint32_t audio_frames,
                                    uint64_t age_ns, SkError *error);
int32_t skmix_decklink_output_poll(void *handle, uint32_t advance, SkOutputStats *stats, SkError *error);
int32_t skmix_decklink_output_close(void *handle, SkError *error);

#ifdef __cplusplus
}
#endif
#endif
