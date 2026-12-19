//! Track 1 candidate synthesizers for Phase 2 Bake-off B v2 (one isolated file per entry).

pub mod anytime_mome;
pub mod baseline;
pub mod astra_xhigh;
pub mod sol_high;
pub mod ds_max_1;
pub mod ds_max_2;
pub mod ds_max_3;

use crate::synth::FreeFormSynthesizer;

pub fn all_candidates() -> Vec<Box<dyn FreeFormSynthesizer>> {
    vec![
        Box::new(baseline::Candidate),
        Box::new(astra_xhigh::Candidate),
        Box::new(sol_high::Candidate),
        Box::new(ds_max_1::Candidate),
        Box::new(ds_max_2::Candidate),
        Box::new(ds_max_3::Candidate),
        Box::new(anytime_mome::Candidate),
    ]
}

pub fn find_candidate(name: &str) -> Option<Box<dyn FreeFormSynthesizer>> {
    all_candidates().into_iter().find(|c| c.name() == name)
}
