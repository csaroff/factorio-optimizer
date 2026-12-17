//! Safe Rust wrapper around the Objective-C proposal bridge
//! (`src/metal_bridge.m`).
//!
//! [`MetalProposalEvaluator`] owns one Metal device, command queue, compute
//! pipeline and every buffer the shared-base kernel reads. The base state is
//! uploaded once at construction in `MTLResourceStorageModeShared` (unified
//! memory on Apple silicon) and the per-dispatch proposal / score buffers are
//! pre-allocated for `max_proposals`, so evaluating a batch allocates nothing:
//! it memcpys the proposals in, dispatches one thread per proposal and reads
//! the scores straight back out of shared memory.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

use crate::proposals::{CompiledGpuBase, Proposal, ProposalScore};
use crate::{Error, Result};

/// Opaque `FoptProposalContext` from `metal_bridge.h`.
#[repr(C)]
struct FoptProposalContext {
    _private: [u8; 0],
}

extern "C" {
    #[allow(clippy::too_many_arguments)]
    fn fopt_proposal_context_create(
        shader_source: *const c_char,
        header: *const c_void,
        header_bytes: usize,
        recipes: *const c_void,
        recipes_bytes: usize,
        machines: *const c_void,
        machines_bytes: usize,
        beacon_offsets: *const c_void,
        beacon_offsets_bytes: usize,
        beacon_machines: *const c_void,
        beacon_machines_bytes: usize,
        beacon_lookup: *const c_void,
        beacon_lookup_bytes: usize,
        base_ratio: *const c_void,
        base_ratio_bytes: usize,
        scale: *const c_void,
        scale_bytes: usize,
        order: *const c_void,
        order_bytes: usize,
        max_proposals: u32,
        out_error: *mut *mut c_char,
    ) -> *mut FoptProposalContext;
    fn fopt_proposal_context_destroy(context: *mut FoptProposalContext);
    fn fopt_proposal_device_name(context: *const FoptProposalContext) -> *const c_char;
    fn fopt_proposal_max_threads_per_group(context: *const FoptProposalContext) -> u32;
    fn fopt_proposal_eval(
        context: *mut FoptProposalContext,
        proposal_count: u32,
        proposals: *const c_void,
        proposals_bytes: usize,
        scores: *mut c_void,
        scores_bytes: usize,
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

/// Threads per threadgroup used by the one-thread-per-proposal kernel.
pub const PROPOSAL_THREADS_PER_GROUP: u32 = 256;

/// A ready-to-use Metal pipeline for the shared-base proposal evaluator.
pub struct MetalProposalEvaluator {
    context: *mut FoptProposalContext,
    device_name: String,
    max_threads_per_group: u32,
    max_proposals: usize,
}

impl MetalProposalEvaluator {
    /// Uploads `base` once and builds the pipeline, sized for `max_proposals`
    /// proposals per dispatch.
    pub fn new(base: &CompiledGpuBase, max_proposals: usize) -> Result<Self> {
        base.validate_counts()?;
        let max_proposals = max_proposals.max(1);
        let max_proposals_u32 = u32::try_from(max_proposals)
            .map_err(|_| Error::Metal("max_proposals does not fit in u32".to_string()))?;
        let source = CString::new(crate::shader::proposal_shader_source())
            .map_err(|_| Error::Metal("shader source contains a NUL byte".to_string()))?;
        let mut out_error: *mut c_char = ptr::null_mut();
        let context = unsafe {
            fopt_proposal_context_create(
                source.as_ptr(),
                &base.header as *const _ as *const c_void,
                std::mem::size_of_val(&base.header),
                base.recipes.as_ptr() as *const c_void,
                std::mem::size_of_val(base.recipes.as_slice()),
                base.machines.as_ptr() as *const c_void,
                std::mem::size_of_val(base.machines.as_slice()),
                base.beacon_offsets.as_ptr() as *const c_void,
                std::mem::size_of_val(base.beacon_offsets.as_slice()),
                base.beacon_machines.as_ptr() as *const c_void,
                std::mem::size_of_val(base.beacon_machines.as_slice()),
                &base.beacon_lookup as *const _ as *const c_void,
                std::mem::size_of_val(&base.beacon_lookup),
                base.base_ratio.as_ptr() as *const c_void,
                std::mem::size_of_val(base.base_ratio.as_slice()),
                base.scale.as_ptr() as *const c_void,
                std::mem::size_of_val(base.scale.as_slice()),
                base.order.as_ptr() as *const c_void,
                std::mem::size_of_val(base.order.as_slice()),
                max_proposals_u32,
                &mut out_error,
            )
        };
        if context.is_null() {
            return Err(Error::Metal(unsafe { take_error(out_error) }));
        }
        let device_name = unsafe { CStr::from_ptr(fopt_proposal_device_name(context)) }
            .to_string_lossy()
            .into_owned();
        let max_threads_per_group = unsafe { fopt_proposal_max_threads_per_group(context) };
        Ok(Self { context, device_name, max_threads_per_group, max_proposals })
    }

    /// Name of the Metal device, e.g. `Apple M1 Pro`.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Largest threadgroup the pipeline accepts.
    pub fn max_threads_per_group(&self) -> u32 {
        self.max_threads_per_group
    }

    /// Proposal capacity of the pre-allocated buffers.
    pub fn max_proposals(&self) -> usize {
        self.max_proposals
    }

    /// Threadgroup size used for dispatches.
    pub fn threads_per_group(&self) -> u32 {
        PROPOSAL_THREADS_PER_GROUP.min(self.max_threads_per_group).max(1)
    }

    /// Scores every proposal on the GPU.
    pub fn eval(&self, proposals: &[Proposal]) -> Result<Vec<ProposalScore>> {
        if proposals.is_empty() {
            return Ok(Vec::new());
        }
        if proposals.len() > self.max_proposals {
            return Err(Error::Capacity {
                what: "proposals",
                got: proposals.len(),
                max: self.max_proposals,
            });
        }
        let mut scores = vec![ProposalScore::default(); proposals.len()];
        let mut out_error: *mut c_char = ptr::null_mut();
        let status = unsafe {
            fopt_proposal_eval(
                self.context,
                proposals.len() as u32,
                proposals.as_ptr() as *const c_void,
                std::mem::size_of_val(proposals),
                scores.as_mut_ptr() as *mut c_void,
                std::mem::size_of_val(scores.as_slice()),
                self.threads_per_group(),
                &mut out_error,
            )
        };
        if status != 0 {
            return Err(Error::Metal(unsafe { take_error(out_error) }));
        }
        Ok(scores)
    }
}

impl Drop for MetalProposalEvaluator {
    fn drop(&mut self) {
        unsafe { fopt_proposal_context_destroy(self.context) };
    }
}
