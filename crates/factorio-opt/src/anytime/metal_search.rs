//! Fast inner module polish: score a batch of per-recipe module swaps (speed2 /
//! eff2 / empty on non-prod machines) on the shared-base proposal kernel before
//! committing to full routing + verification. Metal on macOS, CPU reference otherwise.
use factorio_layout::Layout;
use factorio_metal::proposals::{cpu_eval_proposals, CompiledGpuBase, Proposal, FIXED_SCALE};
use factorio_metal::ProposalBridge;

use super::genome::{FactoryGenome, ModuleChoice};
use super::realize::Ctx;

pub struct Accel {
    bridge: Option<ProposalBridge>,
    pub use_metal: bool,
}

impl Accel {
    pub fn new(ctx: &Ctx<'_>, use_metal: bool) -> Self {
        let bridge = ProposalBridge::with_recipe_index(ctx.protos, ctx.catalog, ctx.recipes.clone()).ok();
        Self { bridge, use_metal }
    }

    fn score(&self, base: &CompiledGpuBase, props: &[Proposal]) -> (Vec<factorio_metal::proposals::ProposalScore>, bool) {
        #[cfg(target_os = "macos")]
        if self.use_metal {
            if let Ok(ev) = factorio_metal::MetalProposalEvaluator::new(base, props.len()) {
                if let Ok(s) = ev.eval(props) {
                    return (s, true);
                }
            }
        }
        (cpu_eval_proposals(base, props), false)
    }

    /// Try every (non-prod recipe family, module choice) swap on the realized base and
    /// apply the best by the genome's focus scalarization. Returns proposals scored and
    /// whether the GPU was used.
    pub fn polish(&self, ctx: &Ctx<'_>, g: &mut FactoryGenome, base_layout: &Layout) -> (u64, bool) {
        let Some(bridge) = &self.bridge else { return (0, false) };
        let Ok(base) = bridge.convert(base_layout) else { return (0, false) };
        // Machine order in the base follows layout ids filtered to powered machines;
        // map back by recipe id.
        let p = ctx.protos;
        let eff = |name: &str| p.modules[p.module_id(name).unwrap() as usize].effect;
        let choices = [
            (ModuleChoice::Speed, eff("speed-module-2")),
            (ModuleChoice::Efficiency, eff("efficiency-module-2")),
            (ModuleChoice::Empty, Default::default()),
        ];
        let k = FIXED_SCALE / 1000;
        let mut props = vec![Proposal::cached_eval()];
        let mut meta = vec![None];
        for (mi, m) in base.machines.iter().enumerate() {
            if m.own_prod_fixed != 0 {
                continue;
            }
            for (c, e) in &choices {
                let slots = 4;
                props.push(Proposal::machine_module_swap(mi as u32, e.speed * slots * k, e.consumption * slots * k, 0));
                meta.push(Some((mi, *c)));
            }
        }
        let (scores, gpu) = self.score(&base, &props);
        let s0 = scores[0];
        let val = |s: &factorio_metal::proposals::ProposalScore| {
            if s.spm < s0.spm * 0.98 {
                return f64::NEG_INFINITY;
            }
            g.focus[0] * s.spm as f64 / s0.spm.max(1e-6) as f64
                + g.focus[1] * s.spm_per_gw as f64 / s0.spm_per_gw.max(1e-6) as f64
                + g.focus[2] * s.spm_per_ms as f64 / s0.spm_per_ms.max(1e-6) as f64
        };
        let base_val = val(&s0);
        let best = (1..scores.len()).max_by(|&a, &b| val(&scores[a]).total_cmp(&val(&scores[b])));
        if let Some(i) = best {
            if val(&scores[i]) > base_val + 1e-3 {
                let (mi, c) = meta[i].unwrap();
                let rid = base.machines[mi].recipe_id;
                // Apply to every non-prod gene sharing that base recipe slot.
                let names: Vec<Option<String>> = base_layout
                    .ids()
                    .filter(|&id| p.get(base_layout.proto(id)).role == factorio_layout::Role::Machine)
                    .map(|id| base_layout.recipe(id).and_then(|r| ctx.recipes.name(r)).map(str::to_owned))
                    .collect();
                if let Some(Some(target)) = base.machines.iter().zip(&names).find(|(bm, _)| bm.recipe_id == rid).map(|(_, n)| n.clone()) {
                    for m in g.machines.iter_mut().filter(|m| m.recipe.as_deref() == Some(target.as_str())) {
                        m.modules = c;
                    }
                }
            }
        }
        (props.len() as u64, gpu)
    }
}
