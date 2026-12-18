//! Phase 2 Bake-off B Track 1 synthesizer slot for `astra_high` (openai/gpt-6.3-astra:high).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "astra_high"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (openai/gpt-6.3-astra:high)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
