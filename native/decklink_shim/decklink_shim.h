#ifndef SKMIX_DECKLINK_SHIM_H
#define SKMIX_DECKLINK_SHIM_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Proposed ABI only. The adapter owns the handle. Catch all C++ exceptions
 * inside the adapter and return an error code. Zero means success. */
typedef struct skmix_decklink_device skmix_decklink_device;
int32_t skmix_decklink_open(uint32_t device_index, skmix_decklink_device **out_device);
int32_t skmix_decklink_close(skmix_decklink_device *device);

#ifdef __cplusplus
}
#endif
#endif
