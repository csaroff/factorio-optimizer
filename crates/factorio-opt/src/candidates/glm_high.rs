//! Bake-off A candidate router slot for `glm_high` (opencode-go/glm-5.3:high).

use crate::router::{FreeFormRouter, RoutingOutput, RoutingProblem};

pub struct Candidate;

impl FreeFormRouter for Candidate {
    fn name(&self) -> &'static str {
        "glm_high"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/glm-5.3:high)"
    }

    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput {
        RoutingOutput {
            layout: problem.base_layout.clone(),
        }
    }
}
