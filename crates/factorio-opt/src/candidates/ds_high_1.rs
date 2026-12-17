//! Bake-off A candidate router slot for `ds_high_1` (opencode-go/deepseek-v4.1-flash:high).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "ds_high_1"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/deepseek-v4.1-flash:high)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
