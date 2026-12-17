//! Bake-off A candidate router slot for `neon_med` (antigravity/gemini-4-neon:medium).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "neon_med"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (antigravity/gemini-4-neon:medium)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
