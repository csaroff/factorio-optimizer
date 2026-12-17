//! Bake-off A candidate router slot for `astra_med` (openai/gpt-6.3-astra:medium).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "astra_med"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (openai/gpt-6.3-astra:medium)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
