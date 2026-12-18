//! Phase 2 Bake-off B Track 1 synthesizer slot for `opus_med` (claude-code/claude-opus-5-5:medium).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "opus_med"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (claude-code/claude-opus-5-5:medium)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
