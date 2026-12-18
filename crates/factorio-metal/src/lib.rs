//! Apple Metal compute acceleration and CPU parity verification.
//!
//! The crate provides a GPU evaluator for batches of free-form Factorio layouts
//! ([`MetalEvaluator`]) together with an exact scalar reference
//! ([`evaluate_cpu`]) that runs on the very same packed buffers, so the GPU can
//! be differentially verified against it.
//!
//! The whole pipeline is buffer-driven and stateless:
//!
//! * [`types::CandidateBatch`] flattens layouts into compact arrays of
//!   `#[repr(C)]`, `bytemuck::Pod` structs (candidate header with per-array
//!   offsets, packed machine, beacon, substation, roboport).
//! * `shaders/eval_batch.metal` evaluates one candidate per 128-thread
//!   threadgroup through a device-memory spatial index (16x16-tile bins), with
//!   the prelude generated from the Rust constants by [`shader`]. Capacities:
//!   1024 machines, 1024 beacons, 128 substations, 64 roboports, 256x256
//!   tiles, in ~3.5 KB of threadgroup memory.
//! * `src/metal_bridge.m` compiles that shader at runtime
//!   (`newLibraryWithSource:`) and dispatches it through
//!   `MTLResourceStorageModeShared` buffers (unified memory) plus a private
//!   scratch buffer for the spatial index.
//! * [`evaluate_cpu`] recomputes every score with plain scalar code, which is
//!   what the parity suite in `src/tests.rs` compares against.
//!
//! Per candidate the evaluator reports exact entity-pair collisions, internal
//! substation power coverage (external power never counts), roboport logistic
//! zone separation across the 2x2 tiling, beacon influence with Factorio's
//! `1/sqrt(n)` diminishing returns, and the resulting machine power / weighted
//! speed aggregates.
//!
//! [`layout_bridge::LayoutBridge`] converts real `factorio_layout::Layout`s
//! (machines, beacons, substations, roboports) into candidates, so
//! synthesizers can batch-score them on the GPU directly.
//!
//! For optimization over one fixed factory, [`proposals`] adds a shared-base
//! evaluator: the base state ([`proposals::CompiledGpuBase`]) is uploaded once
//! and 16-byte mutations ([`proposals::Proposal`]) - recipe swaps, beacon module
//! edits, machine module swaps - are scored one thread per proposal by
//! `shaders/eval_proposals.metal`, with
//! [`proposals::cpu_eval_proposals`] as the exact scalar reference.

pub mod cpu_ref;
pub mod layout_bridge;
pub mod proposal_bridge;
pub mod proposals;
pub mod shader;
pub mod types;

#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "macos")]
pub mod metal_proposals;

pub use cpu_ref::{evaluate_candidate, evaluate_cpu};
pub use layout_bridge::{nauvis_stats, Bridged, KindStats, LayoutBridge, NAUVIS_MACHINES};

#[cfg(target_os = "macos")]
pub use metal::MetalEvaluator;
#[cfg(target_os = "macos")]
pub use metal_proposals::MetalProposalEvaluator;

pub use proposal_bridge::{compiled_base_from_layout, ProposalBridge};
pub use proposals::{
    cpu_eval_proposal, cpu_eval_proposals, BaseBeaconSpec, BaseBuilder, BaseHeader, BaseMachine,
    BaseMachineSpec, BaseRecipe, BeaconLookup, CompiledGpuBase, Proposal, ProposalScore,
};

pub use types::{
    BeaconBonuses, CandidateBatch, CandidateHeader, CandidateLayout, EntityKind, GpuScore,
    MachineStats, PackedBeacon, PackedEntity, PackedRoboport, PackedSubstation, Rect,
};

/// Errors raised while building or evaluating a batch.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A layout exceeds one of the kernel's fixed per-candidate capacities.
    #[error("layout capacity exceeded: {what} = {got} > {max}")]
    Capacity {
        what: &'static str,
        got: usize,
        max: usize,
    },
    /// A layout is larger than the kernel can address.
    #[error("layout bounds {width}x{height} exceed the {max}x{max} kernel limit")]
    Bounds { width: u32, height: u32, max: u32 },
    /// A `factorio_layout::Layout` cannot be represented as a candidate.
    #[error("layout conversion: {0}")]
    Layout(String),
    /// The Metal bridge reported a failure.
    #[error("Metal bridge error: {0}")]
    Metal(String),
}

/// Convenience alias for crate results.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(all(test, target_os = "macos"))]
mod tests;
