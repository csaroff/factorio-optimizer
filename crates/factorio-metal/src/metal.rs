//! Safe Rust wrapper around the Objective-C Metal bridge (`src/metal_bridge.m`).
//!
//! [`MetalEvaluator`] owns one Metal device, command queue and compute pipeline.
//! Buffers are created in `MTLResourceStorageModeShared` (unified memory on
//! Apple silicon), so the kernel writes its scores straight into host-visible
//! memory and no blit or copy back is needed.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

use crate::types::{CandidateBatch, GpuScore, THREADS_PER_CANDIDATE};
use crate::{Error, Result};

/// Opaque `FoptMetalContext` from `metal_bridge.h`.
#[repr(C)]
struct FoptMetalContext {
    _private: [u8; 0],
}

extern "C" {
    fn fopt_metal_context_create(
        shader_source: *const c_char,
        out_error: *mut *mut c_char,
    ) -> *mut FoptMetalContext;
    fn fopt_metal_context_destroy(context: *mut FoptMetalContext);
    fn fopt_metal_device_name(context: *const FoptMetalContext) -> *const c_char;
    fn fopt_metal_max_threads_per_group(context: *const FoptMetalContext) -> u32;
    fn fopt_metal_static_threadgroup_memory(context: *const FoptMetalContext) -> u32;
    #[allow(clippy::too_many_arguments)]
    fn fopt_metal_eval(
        context: *mut FoptMetalContext,
        candidate_count: u32,
        candidates: *const c_void,
        candidates_bytes: usize,
        entities: *const c_void,
        entities_bytes: usize,
        beacons: *const c_void,
        beacons_bytes: usize,
        substations: *const c_void,
        substations_bytes: usize,
        roboports: *const c_void,
        roboports_bytes: usize,
        scores: *mut c_void,
        scores_bytes: usize,
        scratch_bytes: usize,
        threads_per_group: u32,
        out_error: *mut *mut c_char,
    ) -> i32;
    fn fopt_metal_error_free(error: *mut c_char);
}

/// Takes ownership of a bridge error string and frees it.
unsafe fn take_error(out_error: *mut c_char) -> String {
    if out_error.is_null() {
        return "unknown Metal error".to_string();
    }
    let message = CStr::from_ptr(out_error).to_string_lossy().into_owned();
    fopt_metal_error_free(out_error);
    message
}

/// A ready-to-use Metal compute pipeline for the batch evaluator.
pub struct MetalEvaluator {
    context: *mut FoptMetalContext,
    device_name: String,
    max_threads_per_group: u32,
    threadgroup_memory_bytes: u32,
}

impl MetalEvaluator {
    /// Compiles the kernel at runtime and builds the compute pipeline.
    pub fn new() -> Result<Self> {
        let source = CString::new(crate::shader::shader_source())
            .map_err(|_| Error::Metal("shader source contains a NUL byte".to_string()))?;
        let mut out_error: *mut c_char = ptr::null_mut();
        let context = unsafe { fopt_metal_context_create(source.as_ptr(), &mut out_error) };
        if context.is_null() {
            return Err(Error::Metal(unsafe { take_error(out_error) }));
        }
        let device_name = unsafe { CStr::from_ptr(fopt_metal_device_name(context)) }
            .to_string_lossy()
            .into_owned();
        let max_threads_per_group = unsafe { fopt_metal_max_threads_per_group(context) };
        let threadgroup_memory_bytes = unsafe { fopt_metal_static_threadgroup_memory(context) };
        let evaluator = Self { context, device_name, max_threads_per_group, threadgroup_memory_bytes };
        if (max_threads_per_group as usize) < THREADS_PER_CANDIDATE {
            return Err(Error::Metal(format!(
                "pipeline allows only {max_threads_per_group} threads per threadgroup, kernel needs {THREADS_PER_CANDIDATE}"
            )));
        }
        Ok(evaluator)
    }

    /// Name of the Metal device, e.g. `Apple M1 Pro`.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Largest threadgroup the pipeline accepts.
    pub fn max_threads_per_group(&self) -> u32 {
        self.max_threads_per_group
    }

    /// Static threadgroup memory the compiled kernel uses, in bytes.
    pub fn threadgroup_memory_bytes(&self) -> u32 {
        self.threadgroup_memory_bytes
    }

    /// Evaluates every candidate of `batch` on the GPU.
    pub fn eval(&self, batch: &CandidateBatch) -> Result<Vec<GpuScore>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let [candidates_bytes, entities_bytes, beacons_bytes, substations_bytes, roboports_bytes] =
            batch.buffer_bytes();
        let mut scores = vec![GpuScore::default(); batch.len()];
        let scores_bytes = std::mem::size_of_val(scores.as_slice());
        let mut out_error: *mut c_char = ptr::null_mut();
        let status = unsafe {
            fopt_metal_eval(
                self.context,
                batch.len() as u32,
                batch.candidates.as_ptr() as *const c_void,
                candidates_bytes,
                batch.entities.as_ptr() as *const c_void,
                entities_bytes,
                batch.beacons.as_ptr() as *const c_void,
                beacons_bytes,
                batch.substations.as_ptr() as *const c_void,
                substations_bytes,
                batch.roboports.as_ptr() as *const c_void,
                roboports_bytes,
                scores.as_mut_ptr() as *mut c_void,
                scores_bytes,
                batch.scratch_bytes(),
                THREADS_PER_CANDIDATE as u32,
                &mut out_error,
            )
        };
        if status != 0 {
            return Err(Error::Metal(unsafe { take_error(out_error) }));
        }
        Ok(scores)
    }
}

impl Drop for MetalEvaluator {
    fn drop(&mut self) {
        unsafe { fopt_metal_context_destroy(self.context) };
    }
}
