//! Candidate routers for Phase 2 Bake-off A (one isolated file per agent).

pub mod ds_max_1;
pub mod ds_max_2;
pub mod ds_high_1;
pub mod ds_high_2;
pub mod ds_low_1;
pub mod opus_med;
pub mod sonnet_med;
pub mod glm_high;
pub mod subq_high;
pub mod subq_max;
pub mod astra_med;
pub mod neon_med;
pub mod hydrogen_med;

use crate::router::FreeFormRouter;

pub fn all_candidates() -> Vec<Box<dyn FreeFormRouter>> {
    vec![
        Box::new(ds_max_1::Candidate),
        Box::new(ds_max_2::Candidate),
        Box::new(ds_high_1::Candidate),
        Box::new(ds_high_2::Candidate),
        Box::new(ds_low_1::Candidate),
        Box::new(opus_med::Candidate),
        Box::new(sonnet_med::Candidate),
        Box::new(glm_high::Candidate),
        Box::new(subq_high::Candidate),
        Box::new(subq_max::Candidate),
        Box::new(astra_med::Candidate),
        Box::new(neon_med::Candidate),
        Box::new(hydrogen_med::Candidate),
    ]
}

pub fn find_candidate(name: &str) -> Option<Box<dyn FreeFormRouter>> {
    all_candidates().into_iter().find(|c| c.name() == name)
}
