// C bridge to the Metal compute stack.
//
// The Rust side owns no Objective-C objects: it holds an opaque pointer and
// talks to the handful of functions below. Every entry point wraps its work in
// an @autoreleasepool and hands ownership of error strings back to the caller
// (free with fopt_metal_error_free).

#ifndef FOPT_METAL_BRIDGE_H
#define FOPT_METAL_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct FoptMetalContext FoptMetalContext;

// Compiles `shader_source` at runtime and builds the compute pipeline. Returns
// NULL on failure and, when `out_error` is non-NULL, stores a heap-allocated
// message there.
FoptMetalContext *fopt_metal_context_create(const char *shader_source, char **out_error);

void fopt_metal_context_destroy(FoptMetalContext *ctx);

// Human readable GPU name, e.g. "Apple M1 Pro". Never NULL for a live context.
const char *fopt_metal_device_name(const FoptMetalContext *ctx);

// Largest threadgroup the pipeline accepts.
uint32_t fopt_metal_max_threads_per_group(const FoptMetalContext *ctx);

// Enqueues one dispatch with `candidate_count` threadgroups of
// `threads_per_group` threads and copies the scores back out of shared memory.
// Returns 0 on success, -1 on failure (with `out_error` set).
int32_t fopt_metal_eval(FoptMetalContext *ctx,
                       uint32_t candidate_count,
                       const void *candidates, size_t candidates_bytes,
                       const void *entities, size_t entities_bytes,
                       const void *beacons, size_t beacons_bytes,
                       const void *substations, size_t substations_bytes,
                       const void *roboports, size_t roboports_bytes,
                       void *scores, size_t scores_bytes,
                       uint32_t threads_per_group,
                       char **out_error);

void fopt_metal_error_free(char *error);

#ifdef __cplusplus
}
#endif

#endif
