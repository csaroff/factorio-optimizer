//! Phase 2 Bake-off B v2 Track 1 synthesizer slot for `astra_xhigh` (openai/gpt-6.3-astra:xhigh).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "astra_xhigh"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (openai/gpt-6.3-astra:xhigh)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
