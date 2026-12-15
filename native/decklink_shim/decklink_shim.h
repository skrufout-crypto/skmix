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

/* A future playback API will use a separate opaque handle. It can reuse
 * the enumerated persistent ID without exposing vendor types or input state. */
typedef struct SkDeckLinkOutput SkDeckLinkOutput;

#ifdef __cplusplus
}
#endif
#endif
