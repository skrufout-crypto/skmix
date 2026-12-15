#ifndef SKMIX_AJA_SHIM_H
#define SKMIX_AJA_SHIM_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Proposed ABI only. The adapter owns the handle. Catch all C++ exceptions
 * inside the adapter and return an error code. Zero means success. */
typedef struct skmix_aja_device skmix_aja_device;
int32_t skmix_aja_open(uint32_t device_index, skmix_aja_device **out_device);
int32_t skmix_aja_close(skmix_aja_device *device);

#ifdef __cplusplus
}
#endif
#endif
