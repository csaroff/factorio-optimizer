// Objective-C implementation of the Metal bridge. Manual retain/release (no
// ARC) with an @autoreleasepool around every entry point: the context owns the
// device, queue, library and pipeline for its whole lifetime, while per-dispatch
// buffers are released as soon as the command buffer has completed.

#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <stdlib.h>
#include <string.h>

#include "metal_bridge.h"

struct FoptMetalContext {
    id<MTLDevice> device;                // +1 (Create rule)
    id<MTLCommandQueue> queue;            // +1 (new)
    id<MTLLibrary> library;               // +1 (new)
    id<MTLComputePipelineState> pipeline; // +1 (new)
    char *device_name;                   // strdup'd
};

static char *fopt_copy_string(NSString *string) {
    const char *utf8 = string != nil ? [string UTF8String] : "unknown error";
    if (utf8 == NULL) {
        utf8 = "unknown error";
    }
    size_t length = strlen(utf8);
    char *copy = (char *)malloc(length + 1);
    if (copy != NULL) {
        memcpy(copy, utf8, length + 1);
    }
    return copy;
}

static void fopt_set_error(char **out_error, NSString *message) {
    if (out_error != NULL) {
        *out_error = fopt_copy_string(message);
    }
}

void fopt_metal_error_free(char *error) {
    free(error);
}

FoptMetalContext *fopt_metal_context_create(const char *shader_source, char **out_error) {
    if (out_error != NULL) {
        *out_error = NULL;
    }
    if (shader_source == NULL) {
        fopt_set_error(out_error, @"shader source is NULL");
        return NULL;
    }

    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (device == nil) {
            fopt_set_error(out_error, @"no Metal device available");
            return NULL;
        }

        FoptMetalContext *ctx = (FoptMetalContext *)calloc(1, sizeof(FoptMetalContext));
        if (ctx == NULL) {
            fopt_set_error(out_error, @"out of memory allocating the Metal context");
            [device release];
            return NULL;
        }
        ctx->device = device; // owned: MTLCreateSystemDefaultDevice follows the Create rule

        ctx->queue = [device newCommandQueue];
        if (ctx->queue == nil) {
            fopt_set_error(out_error, @"failed to create a Metal command queue");
            fopt_metal_context_destroy(ctx);
            return NULL;
        }

        NSError *error = nil;
        MTLCompileOptions *options = [[MTLCompileOptions alloc] init];
        // Deterministic IEEE math: the parity suite compares this kernel against
        // the scalar CPU reference.
        if (@available(macOS 15.0, *)) {
            options.mathMode = MTLMathModeSafe;
        } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            options.fastMathEnabled = NO;
#pragma clang diagnostic pop
        }
        options.languageVersion = MTLLanguageVersion2_0;

        NSString *source = [NSString stringWithUTF8String:shader_source];
        id<MTLLibrary> library = [device newLibraryWithSource:source options:options error:&error];
        [options release];
        if (library == nil) {
            fopt_set_error(out_error, [NSString stringWithFormat:@"Metal shader compilation failed: %@",
                                                                [error localizedDescription]]);
            fopt_metal_context_destroy(ctx);
            return NULL;
        }
        ctx->library = library;

        id<MTLFunction> function = [library newFunctionWithName:@"eval_batch"];
        if (function == nil) {
            fopt_set_error(out_error, @"kernel function eval_batch not found in the compiled library");
            fopt_metal_context_destroy(ctx);
            return NULL;
        }

        id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:function
                                                                                    error:&error];
        [function release];
        if (pipeline == nil) {
            fopt_set_error(out_error, [NSString stringWithFormat:@"failed to build the compute pipeline: %@",
                                                                [error localizedDescription]]);
            fopt_metal_context_destroy(ctx);
            return NULL;
        }
        ctx->pipeline = pipeline;

        ctx->device_name = fopt_copy_string([device name]);
        return ctx;
    }
}

void fopt_metal_context_destroy(FoptMetalContext *ctx) {
    if (ctx == NULL) {
        return;
    }
    @autoreleasepool {
        if (ctx->pipeline != nil) {
            [ctx->pipeline release];
        }
        if (ctx->library != nil) {
            [ctx->library release];
        }
        if (ctx->queue != nil) {
            [ctx->queue release];
        }
        if (ctx->device != nil) {
            [ctx->device release];
        }
        free(ctx->device_name);
        free(ctx);
    }
}

const char *fopt_metal_device_name(const FoptMetalContext *ctx) {
    if (ctx == NULL || ctx->device_name == NULL) {
        return "unknown Metal device";
    }
    return ctx->device_name;
}

uint32_t fopt_metal_max_threads_per_group(const FoptMetalContext *ctx) {
    if (ctx == NULL || ctx->pipeline == nil) {
        return 0;
    }
    return (uint32_t)[ctx->pipeline maxTotalThreadsPerThreadgroup];
}

static id<MTLBuffer> fopt_new_buffer(id<MTLDevice> device, const void *bytes, size_t length) {
    // Metal rejects zero-length allocations; an empty array still needs a valid
    // buffer binding, so allocate one slot of scratch space.
    if (length == 0) {
        return [device newBufferWithLength:4 options:MTLResourceStorageModeShared];
    }
    return [device newBufferWithBytes:bytes length:length options:MTLResourceStorageModeShared];
}

int32_t fopt_metal_eval(FoptMetalContext *ctx,
                       uint32_t candidate_count,
                       const void *candidates, size_t candidates_bytes,
                       const void *entities, size_t entities_bytes,
                       const void *beacons, size_t beacons_bytes,
                       const void *substations, size_t substations_bytes,
                       const void *roboports, size_t roboports_bytes,
                       void *scores, size_t scores_bytes,
                       uint32_t threads_per_group,
                       char **out_error) {
    if (out_error != NULL) {
        *out_error = NULL;
    }
    if (ctx == NULL) {
        fopt_set_error(out_error, @"Metal context is NULL");
        return -1;
    }
    if (candidate_count == 0) {
        return 0;
    }
    if (threads_per_group == 0 ||
        threads_per_group > (uint32_t)[ctx->pipeline maxTotalThreadsPerThreadgroup]) {
        fopt_set_error(out_error, @"threads per threadgroup exceeds the pipeline limit");
        return -1;
    }

    @autoreleasepool {
        id<MTLBuffer> candidate_buffer = fopt_new_buffer(ctx->device, candidates, candidates_bytes);
        id<MTLBuffer> entity_buffer = fopt_new_buffer(ctx->device, entities, entities_bytes);
        id<MTLBuffer> beacon_buffer = fopt_new_buffer(ctx->device, beacons, beacons_bytes);
        id<MTLBuffer> substation_buffer = fopt_new_buffer(ctx->device, substations, substations_bytes);
        id<MTLBuffer> roboport_buffer = fopt_new_buffer(ctx->device, roboports, roboports_bytes);
        id<MTLBuffer> score_buffer = [ctx->device newBufferWithLength:scores_bytes
                                                             options:MTLResourceStorageModeShared];

        if (candidate_buffer == nil || entity_buffer == nil || beacon_buffer == nil ||
            substation_buffer == nil || roboport_buffer == nil || score_buffer == nil) {
            fopt_set_error(out_error, @"failed to allocate unified memory buffers");
            [candidate_buffer release];
            [entity_buffer release];
            [beacon_buffer release];
            [substation_buffer release];
            [roboport_buffer release];
            [score_buffer release];
            return -1;
        }

        id<MTLCommandBuffer> command_buffer = [ctx->queue commandBuffer];
        id<MTLComputeCommandEncoder> encoder = [command_buffer computeCommandEncoder];
        [encoder setComputePipelineState:ctx->pipeline];
        [encoder setBuffer:candidate_buffer offset:0 atIndex:0];
        [encoder setBuffer:entity_buffer offset:0 atIndex:1];
        [encoder setBuffer:beacon_buffer offset:0 atIndex:2];
        [encoder setBuffer:substation_buffer offset:0 atIndex:3];
        [encoder setBuffer:roboport_buffer offset:0 atIndex:4];
        [encoder setBuffer:score_buffer offset:0 atIndex:5];
        [encoder dispatchThreadgroups:MTLSizeMake(candidate_count, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(threads_per_group, 1, 1)];
        [encoder endEncoding];
        [command_buffer commit];
        [command_buffer waitUntilCompleted];

        int32_t status = 0;
        NSError *error = [command_buffer error];
        if (error != nil) {
            fopt_set_error(out_error, [NSString stringWithFormat:@"Metal command buffer failed: %@",
                                                                [error localizedDescription]]);
            status = -1;
        } else if (scores != NULL) {
            // Shared storage: the GPU wrote straight into host-visible memory.
            memcpy(scores, [score_buffer contents], scores_bytes);
        }

        [candidate_buffer release];
        [entity_buffer release];
        [beacon_buffer release];
        [substation_buffer release];
        [roboport_buffer release];
        [score_buffer release];
        return status;
    }
}
