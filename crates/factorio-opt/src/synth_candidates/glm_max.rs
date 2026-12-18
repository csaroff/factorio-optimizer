//! Phase 2 Bake-off B Track 1 synthesizer slot for `glm_max` (opencode-go/glm-5.3:max).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "glm_max"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/glm-5.3:max)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
