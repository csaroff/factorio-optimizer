//! Phase 2 Bake-off B Track 1 synthesizer slot for `sonnet_max` (claude-code/claude-sonnet-5-5:max).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sonnet_max"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (claude-code/claude-sonnet-5-5:max)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
