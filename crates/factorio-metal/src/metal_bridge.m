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
        // MSL 2.3 (macOS 11, every Apple silicon Mac) for the SIMD-group
        // reductions in eval_batch.
        options.languageVersion = MTLLanguageVersion2_3;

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

uint32_t fopt_metal_static_threadgroup_memory(const FoptMetalContext *ctx) {
    if (ctx == NULL || ctx->pipeline == nil) {
        return 0;
    }
    return (uint32_t)[ctx->pipeline staticThreadgroupMemoryLength];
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
                       size_t scratch_bytes,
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
        // GPU-only scratch for the per-candidate spatial index.
        id<MTLBuffer> scratch_buffer = [ctx->device newBufferWithLength:(scratch_bytes > 0 ? scratch_bytes : 8)
                                                               options:MTLResourceStorageModePrivate];

        if (candidate_buffer == nil || entity_buffer == nil || beacon_buffer == nil ||
            substation_buffer == nil || roboport_buffer == nil || score_buffer == nil ||
            scratch_buffer == nil) {
            fopt_set_error(out_error, @"failed to allocate unified memory buffers");
            [candidate_buffer release];
            [entity_buffer release];
            [beacon_buffer release];
            [substation_buffer release];
            [roboport_buffer release];
            [score_buffer release];
            [scratch_buffer release];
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
        [encoder setBuffer:scratch_buffer offset:0 atIndex:6];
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
        [scratch_buffer release];
        return status;
    }
}

// ---------------------------------------------------------------------------
// Shared-base proposal evaluator
// ---------------------------------------------------------------------------

struct FoptProposalContext {
    id<MTLDevice> device;                // +1 (Create rule)
    id<MTLCommandQueue> queue;            // +1 (new)
    id<MTLLibrary> library;               // +1 (new)
    id<MTLComputePipelineState> pipeline; // +1 (new)
    id<MTLBuffer> header;                 // base state, uploaded once
    id<MTLBuffer> recipes;
    id<MTLBuffer> machines;
    id<MTLBuffer> beacon_offsets;
    id<MTLBuffer> beacon_machines;
    id<MTLBuffer> beacon_lookup;
    id<MTLBuffer> base_ratio;
    id<MTLBuffer> scale;
    id<MTLBuffer> order;
    id<MTLBuffer> proposals;              // reused every dispatch
    id<MTLBuffer> scores;
    uint32_t max_proposals;
    char *device_name;                   // strdup'd
};

// Compiles `source` and builds the pipeline for `function_name`. Returns nil on
// failure (with `out_error` set) and hands the library to the caller.
static id<MTLComputePipelineState> fopt_compile_kernel(id<MTLDevice> device,
                                                      const char *source_utf8,
                                                      const char *function_name,
                                                      id<MTLLibrary> *out_library,
                                                      char **out_error) {
    *out_library = nil;
    NSError *error = nil;
    MTLCompileOptions *options = [[MTLCompileOptions alloc] init];
    // Deterministic IEEE math: the parity suites compare these kernels against
    // scalar CPU references.
    if (@available(macOS 15.0, *)) {
        options.mathMode = MTLMathModeSafe;
    } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        options.fastMathEnabled = NO;
#pragma clang diagnostic pop
    }
    options.languageVersion = MTLLanguageVersion2_0;

    NSString *source = [NSString stringWithUTF8String:source_utf8];
    id<MTLLibrary> library = [device newLibraryWithSource:source options:options error:&error];
    [options release];
    if (library == nil) {
        fopt_set_error(out_error, [NSString stringWithFormat:@"Metal shader compilation failed: %@",
                                                            [error localizedDescription]]);
        return nil;
    }

    id<MTLFunction> function = [library newFunctionWithName:[NSString stringWithUTF8String:function_name]];
    if (function == nil) {
        fopt_set_error(out_error, [NSString stringWithFormat:@"kernel function %s not found in the compiled library",
                                                            function_name]);
        [library release];
        return nil;
    }
    id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:function
                                                                                error:&error];
    [function release];
    if (pipeline == nil) {
        fopt_set_error(out_error, [NSString stringWithFormat:@"failed to build the compute pipeline: %@",
                                                            [error localizedDescription]]);
        [library release];
        return nil;
    }
    *out_library = library;
    return pipeline;
}

void fopt_proposal_context_destroy(FoptProposalContext *ctx) {
    if (ctx == NULL) {
        return;
    }
    @autoreleasepool {
        [ctx->proposals release];
        [ctx->scores release];
        [ctx->order release];
        [ctx->scale release];
        [ctx->base_ratio release];
        [ctx->beacon_lookup release];
        [ctx->beacon_machines release];
        [ctx->beacon_offsets release];
        [ctx->machines release];
        [ctx->recipes release];
        [ctx->header release];
        [ctx->pipeline release];
        [ctx->library release];
        [ctx->queue release];
        [ctx->device release];
        free(ctx->device_name);
        free(ctx);
    }
}

FoptProposalContext *fopt_proposal_context_create(
    const char *shader_source,
    const void *header, size_t header_bytes,
    const void *recipes, size_t recipes_bytes,
    const void *machines, size_t machines_bytes,
    const void *beacon_offsets, size_t beacon_offsets_bytes,
    const void *beacon_machines, size_t beacon_machines_bytes,
    const void *beacon_lookup, size_t beacon_lookup_bytes,
    const void *base_ratio, size_t base_ratio_bytes,
    const void *scale, size_t scale_bytes,
    const void *order, size_t order_bytes,
    uint32_t max_proposals,
    char **out_error) {
    if (out_error != NULL) {
        *out_error = NULL;
    }
    if (shader_source == NULL) {
        fopt_set_error(out_error, @"shader source is NULL");
        return NULL;
    }
    if (max_proposals == 0) {
        fopt_set_error(out_error, @"max_proposals must be positive");
        return NULL;
    }

    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (device == nil) {
            fopt_set_error(out_error, @"no Metal device available");
            return NULL;
        }

        FoptProposalContext *ctx = (FoptProposalContext *)calloc(1, sizeof(FoptProposalContext));
        if (ctx == NULL) {
            fopt_set_error(out_error, @"out of memory allocating the Metal context");
            [device release];
            return NULL;
        }
        ctx->device = device;

        ctx->queue = [device newCommandQueue];
        if (ctx->queue == nil) {
            fopt_set_error(out_error, @"failed to create a Metal command queue");
            fopt_proposal_context_destroy(ctx);
            return NULL;
        }

        ctx->pipeline = fopt_compile_kernel(device, shader_source, "eval_proposals",
                                            &ctx->library, out_error);
        if (ctx->pipeline == nil) {
            fopt_proposal_context_destroy(ctx);
            return NULL;
        }

        ctx->header = fopt_new_buffer(device, header, header_bytes);
        ctx->recipes = fopt_new_buffer(device, recipes, recipes_bytes);
        ctx->machines = fopt_new_buffer(device, machines, machines_bytes);
        ctx->beacon_offsets = fopt_new_buffer(device, beacon_offsets, beacon_offsets_bytes);
        ctx->beacon_machines = fopt_new_buffer(device, beacon_machines, beacon_machines_bytes);
        ctx->beacon_lookup = fopt_new_buffer(device, beacon_lookup, beacon_lookup_bytes);
        ctx->base_ratio = fopt_new_buffer(device, base_ratio, base_ratio_bytes);
        ctx->scale = fopt_new_buffer(device, scale, scale_bytes);
        ctx->order = fopt_new_buffer(device, order, order_bytes);
        ctx->proposals = [device newBufferWithLength:(NSUInteger)max_proposals * 16
                                             options:MTLResourceStorageModeShared];
        ctx->scores = [device newBufferWithLength:(NSUInteger)max_proposals * 32
                                          options:MTLResourceStorageModeShared];
        ctx->max_proposals = max_proposals;
        ctx->device_name = fopt_copy_string([device name]);

        if (ctx->header == nil || ctx->recipes == nil || ctx->machines == nil ||
            ctx->beacon_offsets == nil || ctx->beacon_machines == nil ||
            ctx->beacon_lookup == nil || ctx->base_ratio == nil || ctx->scale == nil ||
            ctx->order == nil || ctx->proposals == nil || ctx->scores == nil) {
            fopt_set_error(out_error, @"failed to allocate unified memory buffers");
            fopt_proposal_context_destroy(ctx);
            return NULL;
        }
        return ctx;
    }
}

const char *fopt_proposal_device_name(const FoptProposalContext *ctx) {
    if (ctx == NULL || ctx->device_name == NULL) {
        return "unknown Metal device";
    }
    return ctx->device_name;
}

uint32_t fopt_proposal_max_threads_per_group(const FoptProposalContext *ctx) {
    if (ctx == NULL || ctx->pipeline == nil) {
        return 0;
    }
    return (uint32_t)[ctx->pipeline maxTotalThreadsPerThreadgroup];
}

int32_t fopt_proposal_eval(FoptProposalContext *ctx,
                           uint32_t proposal_count,
                           const void *proposals, size_t proposals_bytes,
                           void *scores, size_t scores_bytes,
                           uint32_t threads_per_group,
                           char **out_error) {
    if (out_error != NULL) {
        *out_error = NULL;
    }
    if (ctx == NULL) {
        fopt_set_error(out_error, @"Metal proposal context is NULL");
        return -1;
    }
    if (proposal_count == 0) {
        return 0;
    }
    if (proposal_count > ctx->max_proposals) {
        fopt_set_error(out_error, @"proposal count exceeds the pre-allocated batch size");
        return -1;
    }
    if (proposals_bytes > (size_t)ctx->max_proposals * 16 ||
        scores_bytes > (size_t)ctx->max_proposals * 32) {
        fopt_set_error(out_error, @"proposal or score buffer exceeds the pre-allocated batch size");
        return -1;
    }
    if (threads_per_group == 0 ||
        threads_per_group > (uint32_t)[ctx->pipeline maxTotalThreadsPerThreadgroup]) {
        fopt_set_error(out_error, @"threads per threadgroup exceeds the pipeline limit");
        return -1;
    }

    @autoreleasepool {
        memcpy([ctx->proposals contents], proposals, proposals_bytes);

        id<MTLCommandBuffer> command_buffer = [ctx->queue commandBuffer];
        id<MTLComputeCommandEncoder> encoder = [command_buffer computeCommandEncoder];
        [encoder setComputePipelineState:ctx->pipeline];
        [encoder setBuffer:ctx->header offset:0 atIndex:0];
        [encoder setBuffer:ctx->recipes offset:0 atIndex:1];
        [encoder setBuffer:ctx->machines offset:0 atIndex:2];
        [encoder setBuffer:ctx->beacon_offsets offset:0 atIndex:3];
        [encoder setBuffer:ctx->beacon_machines offset:0 atIndex:4];
        [encoder setBuffer:ctx->beacon_lookup offset:0 atIndex:5];
        [encoder setBuffer:ctx->proposals offset:0 atIndex:6];
        [encoder setBuffer:ctx->scores offset:0 atIndex:7];
        [encoder setBuffer:ctx->base_ratio offset:0 atIndex:8];
        [encoder setBuffer:ctx->scale offset:0 atIndex:9];
        [encoder setBuffer:ctx->order offset:0 atIndex:10];
        [encoder setBytes:&proposal_count length:sizeof(proposal_count) atIndex:11];
        NSUInteger groups = (proposal_count + threads_per_group - 1) / threads_per_group;
        [encoder dispatchThreadgroups:MTLSizeMake(groups, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(threads_per_group, 1, 1)];
        [encoder endEncoding];
        [command_buffer commit];
        [command_buffer waitUntilCompleted];

        NSError *error = [command_buffer error];
        if (error != nil) {
            fopt_set_error(out_error, [NSString stringWithFormat:@"Metal command buffer failed: %@",
                                                                [error localizedDescription]]);
            return -1;
        }
        if (scores != NULL) {
            // Shared storage: the GPU wrote straight into host-visible memory.
            memcpy(scores, [ctx->scores contents], scores_bytes);
        }
        return 0;
    }
}
