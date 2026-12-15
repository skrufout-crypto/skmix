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

#ifdef __cplusplus
}
#endif
#endif
