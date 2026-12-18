//! Phase 2 Bake-off B Track 1 synthesizer slot for `ds_max_ctrl` (opencode-go/deepseek-v4.1-flash:max).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "ds_max_ctrl"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/deepseek-v4.1-flash:max)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
