#ifndef SKMIX_AJA_SHIM_H
#define SKMIX_AJA_SHIM_H

#include "../skmix_sdi.h"

#ifdef __cplusplus
extern "C" {
#endif

/* Writes up to capacity records. count receives the total number available.
 * The index is the SDK's physical device index, even on mixed-model hosts. */
int32_t skmix_aja_enumerate(SkDevice *out, uint32_t capacity, uint32_t *count, SkError *error);

/* Synchronous capture. channel is one-based. A non-empty serial overrides
 * index. Callbacks run on this thread and never outlive this function. */
int32_t skmix_aja_run(const SkConfig *config, const SkSink *sink, SkError *error);

/* See skmix_sdi.h for playback data layout and ownership. */
int32_t skmix_aja_output_open(const SkOutputConfig *config, void **handle, SkError *error);
int32_t skmix_aja_output_schedule(void *handle, const uint8_t *video, uint32_t stride,
                                    const int32_t *stereo, uint32_t audio_frames,
                                    uint64_t age_ns, SkError *error);
int32_t skmix_aja_output_poll(void *handle, uint32_t advance, SkOutputStats *stats, SkError *error);
int32_t skmix_aja_output_close(void *handle, SkError *error);

#ifdef __cplusplus
}
#endif
#endif
