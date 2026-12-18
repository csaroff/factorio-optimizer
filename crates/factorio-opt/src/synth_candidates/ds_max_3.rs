//! Phase 2 Bake-off B v2 Track 1 synthesizer slot for `ds_max_3` (opencode-go/deepseek-v4.1-flash:max #3).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "ds_max_3"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/deepseek-v4.1-flash:max #3)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
