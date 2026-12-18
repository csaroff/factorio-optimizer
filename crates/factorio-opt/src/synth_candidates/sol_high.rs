//! Phase 2 Bake-off B v2 Track 1 synthesizer slot for `sol_high` (openai/gpt-6.2-sol:high).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sol_high"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (openai/gpt-6.2-sol:high)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
