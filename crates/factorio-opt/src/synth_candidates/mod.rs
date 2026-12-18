//! Track 1 candidate synthesizers for Phase 2 Bake-off B (one isolated file per model).

pub mod baseline;
pub mod astra_med;
pub mod astra_high;
pub mod opus_med;
pub mod sonnet_max;
pub mod glm_max;
pub mod sol_xhigh;
pub mod kimi_max;
pub mod ds_max_ctrl;

use crate::synth::FreeFormSynthesizer;

pub fn all_candidates() -> Vec<Box<dyn FreeFormSynthesizer>> {
    vec![
        Box::new(baseline::Candidate),
        Box::new(astra_med::Candidate),
        Box::new(astra_high::Candidate),
        Box::new(opus_med::Candidate),
        Box::new(sonnet_max::Candidate),
        Box::new(glm_max::Candidate),
        Box::new(sol_xhigh::Candidate),
        Box::new(kimi_max::Candidate),
        Box::new(ds_max_ctrl::Candidate),
    ]
}

pub fn find_candidate(name: &str) -> Option<Box<dyn FreeFormSynthesizer>> {
    all_candidates().into_iter().find(|c| c.name() == name)
}
