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
        let sp = eff("speed-module-2");
        let ef = eff("efficiency-module-2");
        let choices = [
            (ModuleChoice::Speed, sp.speed * 4, sp.consumption * 4),
            (ModuleChoice::Efficiency, ef.speed * 4, ef.consumption * 4),
            (ModuleChoice::SpeedEff, sp.speed * 2 + ef.speed * 2, sp.consumption * 2 + ef.consumption * 2),
            (ModuleChoice::Empty, 0, 0),
        ];
        let k = FIXED_SCALE / 1000;
        let mut props = vec![Proposal::cached_eval()];
        let mut meta = vec![None];
        for (mi, m) in base.machines.iter().enumerate() {
            if m.own_prod_fixed != 0 {
                continue;
            }
            for &(c, sp_sum, co_sum) in &choices {
                props.push(Proposal::machine_module_swap(mi as u32, sp_sum * k, co_sum * k, 0));
                meta.push(Some((mi, c)));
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

/// Layout-level beacon search on the batch kernel: one candidate per beacon removal and
/// per (free 3x3 site, speed/efficiency) addition, all scored in one GPU batch. The
/// best non-overlapping moves by marginal weighted-speed vs power (genome focus) are
/// written back into the genome; full routing + verification still decides.
pub struct BeaconSearch {
    bridge: Option<factorio_metal::LayoutBridge>,
    pub use_metal: bool,
}

#[cfg(target_os = "macos")]
thread_local! {
    static METAL: Option<factorio_metal::MetalEvaluator> = factorio_metal::MetalEvaluator::new().ok();
}

impl BeaconSearch {
    pub fn new(ctx: &Ctx<'_>, use_metal: bool) -> Self {
        Self { bridge: factorio_metal::LayoutBridge::from_catalog(ctx.protos, ctx.catalog).ok(), use_metal }
    }

    fn score(&self, batch: &factorio_metal::CandidateBatch) -> (Vec<factorio_metal::GpuScore>, bool) {
        #[cfg(target_os = "macos")]
        if self.use_metal {
            if let Some(s) = METAL.with(|m| m.as_ref().and_then(|m| m.eval(batch).ok())) {
                return (s, true);
            }
        }
        (factorio_metal::evaluate_cpu(batch), false)
    }

    pub fn polish(&self, ctx: &Ctx<'_>, g: &mut FactoryGenome, routed: &Layout, rng: &mut impl rand::Rng) -> (u64, bool) {
        use factorio_layout::Role;
        use factorio_metal::{BeaconBonuses, PackedBeacon};
        let Some(bridge) = &self.bridge else { return (0, false) };
        let Ok(b0) = bridge.convert(routed) else { return (0, false) };
        let base = b0.candidate;
        let p = ctx.protos;
        let (w, h) = (routed.width, routed.height);
        let mut occ = vec![false; (w * h) as usize];
        let mut machines = Vec::new();
        for id in routed.ids() {
            let r = routed.rect(p, id);
            for (x, y) in r.tiles() {
                if x >= 0 && y >= 0 && x < w && y < h {
                    occ[(y * w + x) as usize] = true;
                }
            }
            if p.get(routed.proto(id)).role == Role::Machine {
                machines.push(r);
            }
        }
        let fx = |n: &str| {
            let e = p.modules[p.module_id(n).unwrap() as usize].effect;
            (e.speed as f32 / 1000.0, e.consumption as f32 / 1000.0)
        };
        let (s1, c1) = fx("speed-module-2");
        let (e1, ce1) = fx("efficiency-module-2");
        let beacon_mods = [
            (ModuleChoice::Speed, BeaconBonuses::new(2.0 * s1, 0.0, 2.0 * c1)),
            (ModuleChoice::Efficiency, BeaconBonuses::new(2.0 * e1, 0.0, 2.0 * ce1)),
            (ModuleChoice::SpeedEff, BeaconBonuses::new(s1 + e1, 0.0, c1 + ce1)),
        ];
        // Candidate sites: free 3x3 squares whose 9x9 supply box touches >= 2 machines.
        let mut sites = Vec::new();
        for y in 0..h - 2 {
            for x in 0..w - 2 {
                if !(y..y + 3).all(|ty| (x..x + 3).all(|tx| !occ[(ty * w + tx) as usize])) {
                    continue;
                }
                let sup = factorio_layout::Rect::new(x - 3, y - 3, 9, 9);
                let n = machines.iter().filter(|m| m.intersects(&sup)).count();
                if n >= 2 {
                    sites.push((n, rng.gen::<u32>(), x, y));
                }
            }
        }
        sites.sort_by_key(|s| (std::cmp::Reverse(s.0), s.1));
        sites.truncate(110);

        #[derive(Clone, Copy)]
        enum BMove {
            Remove(usize),
            Swap(usize, ModuleChoice),
            Add(i32, i32, ModuleChoice),
        }
        let mut cands = vec![base.clone()];
        let mut meta: Vec<Option<BMove>> = vec![None];
        for (i, b) in base.beacons.iter().enumerate() {
            let mut c = base.clone();
            c.beacons.remove(i);
            cands.push(c);
            meta.push(Some(BMove::Remove(i)));
            // Also evaluate swapping this beacon's module mix (Speed / Efficiency / SpeedEff).
            if base.beacons.len() <= 80 || i % 2 == 0 {
                for &(mc, bon) in &beacon_mods {
                    let mut c = base.clone();
                    c.beacons[i] = PackedBeacon::new(b.x, b.y, bon);
                    cands.push(c);
                    meta.push(Some(BMove::Swap(i, mc)));
                }
            }
        }
        for &(_, _, x, y) in &sites {
            for &(mc, bon) in &beacon_mods {
                if cands.len() >= 512 {
                    break;
                }
                let mut cand = base.clone();
                cand.beacons.push(PackedBeacon::new(x as u16, y as u16, bon));
                cands.push(cand);
                meta.push(Some(BMove::Add(x, y, mc)));
            }
        }
        if cands.len() > 512 {
            cands.truncate(512);
            meta.truncate(512);
        }
        let mut batch = factorio_metal::CandidateBatch::new();
        for c in &cands {
            if batch.push(c).is_err() {
                return (0, false);
            }
        }
        let (scores, gpu) = self.score(&batch);
        let s0 = scores[0];
        let ws0 = s0.total_weighted_speed.max(1e-3) as f64;
        let pw0 = s0.total_power_kw.max(1.0) as f64;
        // Scalarize: density wants weighted speed, power wants speed per kW, UPS wants
        // fewer entities (removals are mildly rewarded).
        let val = |s: &factorio_metal::GpuScore, mv: Option<BMove>| {
            if s.collision_pairs > s0.collision_pairs || s.unpowered_count > s0.unpowered_count + 1 {
                return f64::NEG_INFINITY;
            }
            let ws = s.total_weighted_speed as f64 / ws0;
            let eff = (s.total_weighted_speed as f64 / s.total_power_kw.max(1.0) as f64) / (ws0 / pw0);
            let ups_nudge = match mv {
                Some(BMove::Add(..)) => -0.004,
                Some(BMove::Remove(..)) => 0.004,
                _ => 0.0,
            };
            g.focus[0] * ws + g.focus[1] * eff + g.focus[2] * (ws + ups_nudge)
        };
        let v0 = val(&s0, None);
        let mut ranked: Vec<(f64, usize)> = (1..scores.len()).map(|i| (val(&scores[i], meta[i]) - v0, i)).collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut used: Vec<(i32, i32)> = Vec::new();
        let mut removed = Vec::new();
        let mut swapped = std::collections::HashSet::new();
        for &(dv, i) in ranked.iter().take(16) {
            if dv <= 1e-4 {
                break;
            }
            match meta[i].unwrap() {
                BMove::Add(x, y, mc) => {
                    if used.iter().any(|&(ux, uy)| (ux - x).abs() < 3 && (uy - y).abs() < 3) {
                        continue;
                    }
                    used.push((x, y));
                    g.beacons.push(super::genome::BeaconGene { x, y, modules: mc });
                }
                BMove::Remove(bi) => {
                    if swapped.insert(bi) {
                        removed.push(bi);
                    }
                }
                BMove::Swap(bi, mc) => {
                    if swapped.insert(bi) {
                        let (bx, by) = (base.beacons[bi].x as i32, base.beacons[bi].y as i32);
                        if let Some(b) = g.beacons.iter_mut().find(|b| b.x == bx && b.y == by) {
                            b.modules = mc;
                        }
                    }
                }
            }
        }
        for bi in removed {
            let (bx, by) = (base.beacons[bi].x as i32, base.beacons[bi].y as i32);
            if let Some(k) = g.beacons.iter().position(|b| b.x == bx && b.y == by) {
                g.beacons.remove(k);
            }
        }
        (cands.len() as u64, gpu)
    }
}
