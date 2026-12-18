//! Phase 2 Bake-off B Track 1 synthesizer slot for `sol_xhigh` (openai/gpt-6.2-sol:xhigh).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sol_xhigh"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (openai/gpt-6.2-sol:xhigh)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
