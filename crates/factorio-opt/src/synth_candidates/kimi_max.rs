//! Phase 2 Bake-off B Track 1 synthesizer slot for `kimi_max` (opencode-go/kimi-k3.1-pro:max).

use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "kimi_max"
    }

    fn approach(&self) -> &'static str {
        "unimplemented stub (opencode-go/kimi-k3.1-pro:max)"
    }

    fn synthesize(&self, _ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        Vec::new()
    }
}
