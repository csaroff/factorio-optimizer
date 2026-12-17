//! Bake-off A candidate router slot for `opus_med` (claude-code/claude-opus-5-5:medium).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "opus_med"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (claude-code/claude-opus-5-5:medium)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
