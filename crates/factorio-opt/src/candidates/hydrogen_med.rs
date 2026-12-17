//! Bake-off A candidate router slot for `hydrogen_med` (antigravity/gemini-4-hydrogen:medium).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "hydrogen_med"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (antigravity/gemini-4-hydrogen:medium)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
