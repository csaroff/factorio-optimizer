//! Blank-canvas anytime MOME optimizer (see `crate::anytime`) as a synth candidate.
use crate::anytime::{self, archive::Archive, Config};
use crate::synth::{FreeFormSynthesizer, SynthCandidate, SynthContext};

pub struct Candidate;
impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str { "anytime_mome" }
    fn approach(&self) -> &'static str { "Blank-canvas MOME + LNS over mutable fleet, rail yard, beacons and modules" }
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let c = anytime::ctx(ctx.catalog, ctx.protos, ctx.recipes);
        let cfg = Config {
            budget_secs: (ctx.budget_secs * 0.85 - 3.0).max(5.0),
            seed: ctx.seed,
            threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12),
            out: None,
            checkpoint_secs: 1e9,
            use_metal: true,
            quiet: true,
        };
        let a = anytime::run(&c, &cfg, Archive::default());
        a.global().into_iter().enumerate().filter_map(|(i, e)| {
            let mut g = e.genome.clone();
            anytime::realize::evaluate(&mut g, &c, "x").map(|(layout, _)| SynthCandidate {
                label: format!("m{i:02}-{}x{}-b{}", g.width, g.height, g.beacons.len()), layout,
            })
        }).collect()
    }
}
