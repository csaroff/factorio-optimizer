//! Bake-off A candidate router slot for `subq_high` (opencode-go/subq-savant-1.4-free:high).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "subq_high"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/subq-savant-1.4-free:high)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
