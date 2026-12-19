//! Cold-start seeding (LP sizing + flow-affinity placement) and free-form mutation /
//! crossover operators. Recipe sets, footprints and rates all come from the catalog.
use std::collections::{BTreeMap, BTreeSet};

use factorio_eval::bridge::{evaluate_layout, LayoutEvalConfig};
use factorio_layout::{EntitySpec, Layout};
use rand::seq::SliceRandom;
use rand::Rng;
use rand_chacha::ChaCha8Rng;

use super::genome::*;
use super::realize::{footprint, machine_proto, Ctx};
use crate::synth::{EXTERNAL_SOLID_INPUTS, PRODUCED_SCIENCE_PACKS};

pub const OPS: &[&str] = &[
    "add_bottleneck", "prune_surplus", "move", "colocate", "lns_window", "compact",
    "station", "track", "cargo", "beacon", "modules", "transport", "crossover",
];

/// Recipes needed to make every produced science pack from external inputs,
/// derived by walking the catalog backwards. A crude-only single-product recipe is
/// dropped when a multi-product crude recipe exists (it is dominated).
pub fn required_recipes(ctx: &Ctx<'_>) -> Vec<String> {
    let cat = ctx.catalog;
    let crude_multi = cat.recipes.values().any(|r| r.ingredients.iter().any(|i| i.name == "crude-oil") && r.results.len() > 1);
    let mut need: Vec<String> = PRODUCED_SCIENCE_PACKS.iter().map(|s| s.to_string()).collect();
    let mut seen = BTreeSet::new();
    let mut out = BTreeSet::new();
    while let Some(item) = need.pop() {
        if !seen.insert(item.clone()) || EXTERNAL_SOLID_INPUTS.contains(&item.as_str()) || item == "water" || item == "crude-oil" {
            continue;
        }
        for (name, r) in &cat.recipes {
            if !r.results.iter().any(|o| o.name == item) || ctx.recipes.id(name).is_none() {
                continue;
            }
            if crude_multi && r.results.len() == 1 && r.ingredients.iter().any(|i| i.name == "crude-oil") {
                continue;
            }
            // Skip recipes whose only purpose is a byproduct sink no pack needs (solid fuel etc.)
            out.insert(name.clone());
            for i in &r.ingredients {
                need.push(i.name.clone());
            }
        }
    }
    out.into_iter().collect()
}

/// Analytical LP on an idealized (all-powered) layout: per-recipe utilization and SPM.
pub fn lp_report(layout: &Layout, ctx: &Ctx<'_>) -> Option<(f64, BTreeMap<String, (f64, bool)>)> {
    let mut powered = ctx.protos.clone();
    for p in &mut powered.entities {
        p.powered = false;
    }
    let mut clean = layout.clone();
    crate::synth::stamp_recipe_fluids(&mut clean, ctx.protos, ctx.recipes);
    let rep = evaluate_layout(&clean, &powered, ctx.catalog, ctx.recipes, &LayoutEvalConfig::default()).ok()?;
    let a = rep.analytical;
    let util = a.flow.groups.iter().map(|g| (g.recipe.clone(), (g.utilization, g.binding))).collect();
    Some((a.spm, util))
}

/// Abstract layout with one machine per gene on a sparse grid (no beacons) for sizing.
fn sizing_layout(ctx: &Ctx<'_>, machines: &[MachineGene]) -> Layout {
    let side = ((machines.len() as f64).sqrt().ceil() as i32 + 1) * 8;
    let mut l = Layout::new(side.max(16), side.max(16));
    let p = ctx.protos;
    let prod2 = p.module_id("productivity-module-2").unwrap();
    for (i, m) in machines.iter().enumerate() {
        let cols = side / 8;
        let (x, y) = ((i as i32 % cols) * 8 + 1, (i as i32 / cols) * 8 + 1);
        let pname = machine_proto(ctx, m.recipe.as_deref());
        let pid = p.id(pname).unwrap();
        let slots = ctx.catalog.entity(pname).and_then(|e| e.module_slots).unwrap_or(0) as usize;
        let prod = m.recipe.as_deref().map_or(true, |r| ctx.catalog.recipes[r].allow_productivity);
        let mods: Vec<u8> = if prod {
            vec![prod2; slots]
        } else {
            match m.modules {
                ModuleChoice::Speed => vec![p.module_id("speed-module-2").unwrap(); slots],
                ModuleChoice::Efficiency => vec![p.module_id("efficiency-module-2").unwrap(); slots],
                ModuleChoice::Empty => vec![],
            }
        };
        let mut spec = EntitySpec::new(pid, x, y, 0).with_modules(&mods);
        if let Some(r) = &m.recipe {
            spec = spec.with_recipe(ctx.recipes.id(r).unwrap());
        }
        l.insert(p, spec).unwrap();
    }
    l
}

/// Greedy LP-guided fleet sizing: repeatedly add one machine to the binding recipe
/// (lowest capacity/demand) until the idealized LP reaches `target_spm`, then add
/// `headroom` extra machines to every recipe the pack assemblers can saturate.
pub fn size_fleet(ctx: &Ctx<'_>, target_spm: f64, nonprod: ModuleChoice, rng: &mut ChaCha8Rng) -> Vec<MachineGene> {
    let mut ms: Vec<MachineGene> = required_recipes(ctx)
        .into_iter()
        .map(|r| MachineGene { x: 0, y: 0, dir: 0, recipe: Some(r), modules: nonprod, dock: 0 })
        .collect();
    ms.push(MachineGene { x: 0, y: 0, dir: 0, recipe: None, modules: nonprod, dock: 0 });
    for _ in 0..400 {
        let Some((spm, util)) = lp_report(&sizing_layout(ctx, &ms), ctx) else { break };
        if spm >= target_spm {
            break;
        }
        // Binding recipe = highest utilization; labs when nothing binds.
        let pick = util.iter().filter(|(_, (u, _))| *u > 0.999).map(|(r, _)| r.clone()).collect::<Vec<_>>();
        let lab_bound = pick.is_empty();
        let choice = pick.choose(rng).cloned();
        let recipe = if lab_bound { None } else { choice };
        ms.push(MachineGene { x: 0, y: 0, dir: 0, recipe, modules: nonprod, dock: 0 });
    }
    ms
}

/// Recipe "home" positions from dependency depth along a serpentine over the free
/// canvas. Pure function of the recipe graph and genome dims (no fixed rows).
fn recipe_homes(ctx: &Ctx<'_>, g: &FactoryGenome, rng: &mut ChaCha8Rng) -> BTreeMap<Option<String>, (i32, i32)> {
    let mut depth: BTreeMap<String, usize> = BTreeMap::new();
    let recs = required_recipes(ctx);
    for _ in 0..12 {
        for r in &recs {
            let d = ctx.catalog.recipes[r].ingredients.iter().filter_map(|i| {
                recs.iter().filter(|o| ctx.catalog.recipes[*o].results.iter().any(|x| x.name == i.name)).map(|o| depth.get(o).copied().unwrap_or(0) + 1).max()
            }).max().unwrap_or(0);
            depth.insert(r.clone(), d);
        }
    }
    let mut order: Vec<(usize, f64, Option<String>)> = recs.iter().map(|r| (depth[r], rng.gen::<f64>(), Some(r.clone()))).collect();
    order.push((99, 0.0, None));
    order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let n = order.len() as i32;
    let cols = ((n as f64).sqrt() * (g.width as f64 / g.height as f64).sqrt()).ceil().max(1.0) as i32;
    let rows = (n + cols - 1) / cols;
    let mut homes = BTreeMap::new();
    for (i, (_, _, r)) in order.into_iter().enumerate() {
        let (row, mut col) = (i as i32 / cols, i as i32 % cols);
        if row % 2 == 1 {
            col = cols - 1 - col;
        }
        let x = 4 + (g.width - 8) * col / cols + (g.width - 8) / (2 * cols);
        let y = 4 + (g.height - 8) * row / rows.max(1) + (g.height - 8) / (2 * rows.max(1));
        homes.insert(r, (x, y));
    }
    homes
}

pub fn default_station(ctx: &Ctx<'_>, track_idx: usize, x: i32, kind: StationKind) -> StationGene {
    let _ = ctx;
    let c = |i: &str, w| CargoGene { item: i.into(), weight: w };
    StationGene {
        track_idx,
        x,
        kind,
        w1_cargo: vec![c("iron-plate", 70), c("copper-plate", 100), c("steel-plate", 20)],
        w2_cargo: vec![c("coal", 100), c("stone", 100), c("space-science-pack", 100)],
        arms: (5, 3),
    }
}

/// Blank-canvas seed for one regime (0 = efficiency / unbeaconed, 1 = DI/belt hybrid,
/// 2 = moderate beacons, 3 = dense beacons).
pub fn seed_genome(ctx: &Ctx<'_>, regime: usize, rng: &mut ChaCha8Rng) -> FactoryGenome {
    let target = match regime {
        0 => rng.gen_range(32.0..45.0),
        1 => rng.gen_range(32.0..55.0),
        2 => rng.gen_range(35.0..70.0),
        _ => rng.gen_range(40.0..90.0),
    };
    let nonprod = match regime {
        0 => ModuleChoice::Efficiency,
        1 => *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::Empty].choose(rng).unwrap(),
        _ => ModuleChoice::Speed,
    };
    let mut machines = size_fleet(ctx, target, nonprod, rng);
    let spacing = rng.gen_range(1..=3);
    let area: i32 = machines.iter().map(|m| { let s = footprint(ctx, m.recipe.as_deref()); (s + spacing) * (s + spacing + 3) }).sum();
    let bcn_density = match regime { 0 => 0.0, 1 => rng.gen_range(0.0..0.2), 2 => rng.gen_range(0.3..0.7), _ => rng.gen_range(0.8..1.6) };
    let area = (area as f64 * (rng.gen_range(0.85..1.3) + bcn_density * 0.5)) as i32 + 1200;
    let aspect = rng.gen_range(0.7..1.5);
    let width = ((area as f64 * aspect).sqrt() as i32).clamp(96, 158);
    let height = (area / width).clamp(64, 142);
    let two = width >= 140 && rng.gen_bool(0.5);
    let mut g = FactoryGenome {
        width,
        height,
        tracks: vec![],
        stations: vec![],
        machines: vec![],
        beacons: vec![],
        spacing,
        beacon_clear: 2,
        allow_di: regime == 1 || rng.gen_bool(0.3),
        allow_belts: regime == 1 || rng.gen_bool(0.2),
        focus: match regime { 0 => [0.1, 0.8, 0.1], 1 => [0.2, 0.3, 0.5], 2 => [0.5, 0.25, 0.25], _ => [0.8, 0.1, 0.1] },
    };
    let ty = ((rng.gen_range(6..(height / 3).max(7))) / 2) * 2;
    g.tracks.push(ty);
    let kind = if rng.gen_bool(0.6) { StationKind::PullOffSiding } else { StationKind::DirectThrough };
    let span = if kind == StationKind::PullOffSiding { 68 } else { 26 };
    g.stations.push(default_station(ctx, 0, rng.gen_range(2..=(width - span - 4).max(3)), kind));
    if two {
        // Second station on its own track; split cargo by item so each wagon is specialized.
        let ty2 = ty + rng.gen_range(14..30);
        g.tracks.push(ty2);
        g.stations.push(default_station(ctx, 1, rng.gen_range(2..=(width - 72).max(3)), StationKind::PullOffSiding));
        g.height += 16;
    }
    let homes = recipe_homes(ctx, &g, rng);
    for m in &mut machines {
        m.dock = [0, 8][rng.gen_range(0..2)];
        let (hx, hy) = homes[&m.recipe];
        m.x = hx + rng.gen_range(-3..=3);
        m.y = hy + rng.gen_range(-3..=3);
    }
    // Labs and pack assemblers near the centre-ish; keep order deterministic.
    machines.sort_by_key(|m| (m.recipe.is_none(), m.recipe.clone()));
    let n_beacons = (machines.len() as f64 * bcn_density) as usize;
    let bmod = if regime == 0 { ModuleChoice::Efficiency } else { ModuleChoice::Speed };
    for _ in 0..n_beacons {
        let m = machines.choose(rng).unwrap();
        g.beacons.push(BeaconGene { x: m.x + rng.gen_range(-6..=8), y: m.y + rng.gen_range(-6..=8), modules: bmod });
    }
    g.machines = machines;
    g.normalize();
    g
}

fn recipe_items(ctx: &Ctx<'_>, r: &str) -> (Vec<String>, Vec<String>) {
    let d = &ctx.catalog.recipes[r];
    (d.ingredients.iter().map(|i| i.name.clone()).collect(), d.results.iter().map(|o| o.name.clone()).collect())
}

/// Apply one named operator. `other` is a second parent for crossover.
/// `util` is the LP utilization map of the parent (binding recipes, surplus).
pub fn mutate(
    ctx: &Ctx<'_>,
    g: &mut FactoryGenome,
    op: &str,
    other: Option<&FactoryGenome>,
    util: Option<&BTreeMap<String, (f64, bool)>>,
    rng: &mut ChaCha8Rng,
) {
    match op {
        "add_bottleneck" => {
            // LP dual guidance: binding recipes are the ones whose extra capacity raises SPM.
            let binding: Vec<String> = util.map(|u| u.iter().filter(|(_, (x, b))| *b || *x > 0.995).map(|(r, _)| r.clone()).collect()).unwrap_or_default();
            let n = rng.gen_range(1..=3);
            for _ in 0..n {
                let recipe = if binding.is_empty() || rng.gen_bool(0.25) { None } else { binding.choose(rng).cloned() };
                let near = g.machines.iter().filter(|m| m.recipe == recipe).collect::<Vec<_>>();
                let (x, y) = near.choose(rng).map(|m| (m.x, m.y)).unwrap_or((g.width / 2, g.height / 2));
                let modules = g.machines.iter().find(|m| m.recipe.as_deref().is_some_and(|r| !ctx.catalog.recipes[r].allow_productivity)).map(|m| m.modules).unwrap_or(ModuleChoice::Speed);
                g.machines.push(MachineGene { x: x + rng.gen_range(-8..=8), y: y + rng.gen_range(-8..=8), dir: 0, recipe, modules, dock: [0, 8][rng.gen_range(0..2)] });
            }
            if rng.gen_bool(0.5) {
                g.width += 2;
            } else {
                g.height += 2;
            }
        }
        "prune_surplus" => {
            // Drop a machine of the least-utilized recipe that has >1 machine.
            let mut cands: Vec<(f64, String)> = util.map(|u| u.iter().map(|(r, (x, _))| (*x, r.clone())).collect()).unwrap_or_default();
            cands.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, r) in cands.into_iter().take(4) {
                if g.machine_count(Some(&r)) > 1 && rng.gen_bool(0.7) {
                    if let Some(i) = g.machines.iter().rposition(|m| m.recipe.as_deref() == Some(r.as_str())) {
                        g.machines.remove(i);
                        break;
                    }
                }
            }
        }
        "move" => {
            for _ in 0..rng.gen_range(1..6) {
                if rng.gen_bool(0.8) || g.beacons.is_empty() {
                    let i = rng.gen_range(0..g.machines.len());
                    g.machines[i].x += rng.gen_range(-10..=10);
                    g.machines[i].y += rng.gen_range(-10..=10);
                    g.machines[i].dir = [0, 4, 8, 12][rng.gen_range(0..4)];
                    if rng.gen_bool(0.3) {
                        g.machines[i].dock = [0, 4, 8, 12][rng.gen_range(0..4)];
                    }
                } else {
                    let i = rng.gen_range(0..g.beacons.len());
                    g.beacons[i].x += rng.gen_range(-6..=6);
                    g.beacons[i].y += rng.gen_range(-6..=6);
                }
            }
        }
        "colocate" => {
            // Pull a producer next to one of its consumers (emergent DI / short bot trips).
            let i = rng.gen_range(0..g.machines.len());
            let Some(r) = g.machines[i].recipe.clone() else { return };
            let (_, outs) = recipe_items(ctx, &r);
            let consumers: Vec<usize> = (0..g.machines.len()).filter(|&j| {
                j != i && match &g.machines[j].recipe {
                    Some(c) => recipe_items(ctx, c).0.iter().any(|x| outs.contains(x)),
                    None => outs.iter().any(|o| o.ends_with("science-pack")),
                }
            }).collect();
            if let Some(&j) = consumers.choose(rng) {
                // Exactly one free tile between footprints along a shared edge: realization
                // wires bulk inserters across it (emergent DI). Docks face away from the gap.
                let sj = footprint(ctx, g.machines[j].recipe.as_deref());
                let si = footprint(ctx, Some(r.as_str()));
                let k = rng.gen_range(0..4);
                let (dx, dy, dock) = [(sj + 1, 0, 0), (-si - 1, 0, 0), (0, sj + 1, 8), (0, -si - 1, 0)][k];
                g.machines[i].x = g.machines[j].x + dx;
                g.machines[i].y = g.machines[j].y + dy;
                g.machines[i].dock = dock;
                if k >= 2 {
                    g.machines[j].dock = 8 - dock;
                }
                g.allow_di = true;
            }
        }
        "lns_window" => {
            // Destroy a k x k window and repack its machines around the window centroid
            // in a tight random order; beacons inside the window are re-proposed nearby.
            let k = rng.gen_range(16..40);
            let (x0, y0) = (rng.gen_range(0..g.width), rng.gen_range(0..g.height));
            let inside = |x: i32, y: i32| x >= x0 && x < x0 + k && y >= y0 && y < y0 + k;
            let mut idx: Vec<usize> = (0..g.machines.len()).filter(|&i| inside(g.machines[i].x, g.machines[i].y)).collect();
            idx.shuffle(rng);
            // Repack as facing row pairs: the upper row docks south, the lower north, so
            // both share one 3-tile alley; `gap` free rows between pairs host beacons.
            let cols = (idx.len() as f64).sqrt().ceil().max(1.0) as i32;
            let step = 3 + g.spacing;
            let gap = rng.gen_range(0..=4);
            for (n, &i) in idx.iter().enumerate() {
                let row = n as i32 / cols;
                g.machines[i].x = x0 + (n as i32 % cols) * step;
                g.machines[i].y = y0 + (row / 2) * (9 + gap) + (row % 2) * 6;
                g.machines[i].dock = if row % 2 == 0 { 8 } else { 0 };
            }
            for b in g.beacons.iter_mut().filter(|b| inside(b.x, b.y)) {
                b.x = x0 + rng.gen_range(0..k);
                b.y = y0 + rng.gen_range(0..k);
            }
        }
        "compact" => {
            // Shrink the bounding box: squeeze coordinates toward the origin and trim dims.
            let f = rng.gen_range(0.88..0.97);
            let axis_x = rng.gen_bool(0.5);
            for m in &mut g.machines {
                if axis_x { m.x = (m.x as f64 * f) as i32 } else { m.y = (m.y as f64 * f) as i32 }
            }
            for b in &mut g.beacons {
                if axis_x { b.x = (b.x as f64 * f) as i32 } else { b.y = (b.y as f64 * f) as i32 }
            }
            if axis_x {
                g.width = (g.width as f64 * f) as i32;
                for s in &mut g.stations { s.x = (s.x as f64 * f) as i32; }
            } else {
                g.height = (g.height as f64 * f) as i32;
                for t in &mut g.tracks { *t = (*t as f64 * f) as i32; }
            }
        }
        "station" => {
            let si = rng.gen_range(0..g.stations.len());
            match rng.gen_range(0..4) {
                0 => g.stations[si].x += rng.gen_range(-12..=12),
                1 => {
                    let s = &mut g.stations[si];
                    s.kind = if s.kind == StationKind::PullOffSiding { StationKind::DirectThrough } else { StationKind::PullOffSiding };
                }
                2 if g.stations.len() < 3 => {
                    // Add a station: same track (if room) or a new track.
                    let mut s = g.stations[si].clone();
                    if rng.gen_bool(0.5) {
                        g.tracks.push(g.tracks[s.track_idx] + rng.gen_range(14..30));
                        s.track_idx = g.tracks.len() - 1;
                        g.height += 14;
                    } else {
                        s.x = rng.gen_range(0..g.width);
                    }
                    g.stations.push(s);
                }
                _ if g.stations.len() > 1 => {
                    g.stations.remove(si);
                }
                _ => {}
            }
        }
        "track" => {
            let ti = rng.gen_range(0..g.tracks.len());
            g.tracks[ti] += 2 * rng.gen_range(-6..=6);
        }
        "cargo" => {
            let si = rng.gen_range(0..g.stations.len());
            let s = &mut g.stations[si];
            match rng.gen_range(0..3) {
                0 => {
                    let all: Vec<&mut CargoGene> = s.w1_cargo.iter_mut().chain(s.w2_cargo.iter_mut()).collect();
                    let n = all.len();
                    let c = all.into_iter().nth(rng.gen_range(0..n)).unwrap();
                    c.weight = (c.weight as i32 + rng.gen_range(-30..=30)).clamp(16, 100) as u32;
                }
                1 => {
                    // Move one cargo item between wagons.
                    if rng.gen_bool(0.5) && s.w1_cargo.len() > 1 {
                        let c = s.w1_cargo.remove(rng.gen_range(0..s.w1_cargo.len()));
                        s.w2_cargo.push(c);
                    } else if s.w2_cargo.len() > 1 {
                        let c = s.w2_cargo.remove(rng.gen_range(0..s.w2_cargo.len()));
                        s.w1_cargo.push(c);
                    }
                }
                _ => {
                    s.arms = ((s.arms.0 as i32 + rng.gen_range(-1..=1)) as u8, (s.arms.1 as i32 + rng.gen_range(-1..=1)) as u8);
                }
            }
        }
        "beacon" => match rng.gen_range(0..3) {
            0 => {
                let m = g.machines.choose(rng).unwrap().clone();
                let modules = g.beacons.first().map(|b| b.modules).unwrap_or(ModuleChoice::Speed);
                for _ in 0..rng.gen_range(1..4) {
                    g.beacons.push(BeaconGene { x: m.x + rng.gen_range(-6..=8), y: m.y + rng.gen_range(-6..=8), modules });
                }
            }
            1 if !g.beacons.is_empty() => {
                for _ in 0..rng.gen_range(1..4).min(g.beacons.len()) {
                    let i = rng.gen_range(0..g.beacons.len());
                    g.beacons.swap_remove(i);
                }
            }
            _ if !g.beacons.is_empty() => {
                let i = rng.gen_range(0..g.beacons.len());
                g.beacons[i].modules = *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::Empty].choose(rng).unwrap();
            }
            _ => {}
        },
        "modules" => {
            // Re-module a whole recipe family (non-prod recipes only matter).
            let choice = *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::Empty].choose(rng).unwrap();
            let i = rng.gen_range(0..g.machines.len());
            let r = g.machines[i].recipe.clone();
            for m in g.machines.iter_mut().filter(|m| m.recipe == r) {
                m.modules = choice;
            }
        }
        "transport" => match rng.gen_range(0..3) {
            0 => g.allow_di = !g.allow_di,
            1 => g.allow_belts = !g.allow_belts,
            _ => g.spacing += if rng.gen_bool(0.5) { 1 } else { -1 },
        },
        "crossover" => {
            let Some(o) = other else { return };
            match rng.gen_range(0..3) {
                // Rail yard from B.
                0 => {
                    g.tracks = o.tracks.clone();
                    g.stations = o.stations.clone();
                }
                // Module profile + beacons from B (geometry kept, beacons spiral-repaired).
                1 => {
                    g.beacons = o.beacons.clone();
                    let prof: BTreeMap<Option<String>, ModuleChoice> = o.machines.iter().map(|m| (m.recipe.clone(), m.modules)).collect();
                    for m in &mut g.machines {
                        if let Some(&c) = prof.get(&m.recipe) { m.modules = c; }
                    }
                }
                // Machine mix of one recipe family from B.
                _ => {
                    let r = o.machines.choose(rng).unwrap().recipe.clone();
                    g.machines.retain(|m| m.recipe != r);
                    g.machines.extend(o.machines.iter().filter(|m| m.recipe == r).cloned());
                }
            }
        }
        _ => {}
    }
    g.normalize();
}
