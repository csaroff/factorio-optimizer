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
    "add_bottleneck", "prune_surplus", "rebalance", "move", "colocate", "lns_window", "compact",
    "dreamplace", "eff_power", "station", "track", "cargo", "beacon", "modules", "transport", "focus", "crossover",
];

/// Shared intermediate and oil recipes that need capacity headroom so surplus science-pack
/// assemblers do not starve sibling pack branches during live Factorio warmup.
const HEADROOM_RECIPES: &[&str] = &[
    "copper-cable", "electronic-circuit", "advanced-circuit", "processing-unit",
    "plastic-bar", "sulfur", "sulfuric-acid", "advanced-oil-processing",
    "heavy-oil-cracking", "light-oil-cracking", "iron-gear-wheel", "stone-brick",
    "iron-stick", "rail", "battery", "engine-unit", "electric-engine-unit",
    "low-density-structure", "flying-robot-frame", "productivity-module", "electric-furnace",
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

/// Analytical LP on an idealized (all-powered) layout: capacity-weighted per-recipe
/// utilization (`sum(rate) / sum(capacity)`) across heterogeneous beacon groups and SPM.
pub fn lp_report(layout: &Layout, ctx: &Ctx<'_>) -> Option<(f64, BTreeMap<String, (f64, bool)>)> {
    let mut powered = ctx.protos.clone();
    for p in &mut powered.entities {
        p.powered = false;
    }
    let mut clean = layout.clone();
    crate::synth::stamp_recipe_fluids(&mut clean, ctx.protos, ctx.recipes);
    let rep = evaluate_layout(&clean, &powered, ctx.catalog, ctx.recipes, &LayoutEvalConfig::default()).ok()?;
    let a = rep.analytical;
    let mut acc: BTreeMap<String, (f64, f64, bool)> = BTreeMap::new();
    for g in &a.flow.groups {
        let e = acc.entry(g.recipe.clone()).or_insert((0.0, 0.0, false));
        e.0 += g.rate_crafts_per_s;
        e.1 += g.capacity_crafts_per_s;
        e.2 |= g.binding;
    }
    let util = acc
        .into_iter()
        .map(|(r, (rate, cap, bind))| (r, (if cap > 1e-12 { (rate / cap).clamp(0.0, 1.0) } else { 0.0 }, bind)))
        .collect();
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
            super::realize::module_ids(p, m.modules, slots)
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
    // Live-parity headroom pass: add up to 8 headroom machines on the tightest shared
    // intermediates/oil (util > 0.94) so surplus science-pack branches cannot starve utility/prod packs.
    for _ in 0..8 {
        let Some((_, util)) = lp_report(&sizing_layout(ctx, &ms), ctx) else { break };
        let tight = HEADROOM_RECIPES
            .iter()
            .filter_map(|&r| util.get(r).map(|(u, _)| (r, *u)))
            .filter(|&(_, u)| u > 0.94)
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let Some((r, _)) = tight else { break };
        ms.push(MachineGene { x: 0, y: 0, dir: 0, recipe: Some(r.to_owned()), modules: nonprod, dock: 0 });
    }
    // Prune any grossly over-built science pack so it doesn't hoard shared circuits.
    if let Some((_, util)) = lp_report(&sizing_layout(ctx, &ms), ctx) {
        for &pk in PRODUCED_SCIENCE_PACKS {
            if util.get(pk).map_or(false, |(u, _)| *u < 0.62) {
                let cnt = ms.iter().filter(|m| m.recipe.as_deref() == Some(pk)).count();
                if cnt > 1 {
                    if let Some(idx) = ms.iter().rposition(|m| m.recipe.as_deref() == Some(pk)) {
                        ms.remove(idx);
                    }
                }
            }
        }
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

/// v2 imports: one dedicated station per external solid input, highest-demand first.
pub const V2_ITEMS: [&str; 6] = ["copper-plate", "iron-plate", "steel-plate", "stone", "coal", "space-science-pack"];

/// One single-item station: both wagons carry `item`. Metals get the most unload arms.
pub fn single_station(item: &str, track_idx: usize, x: i32, kind: StationKind) -> StationGene {
    let c = CargoGene { item: item.into(), weight: 100 };
    let heavy = matches!(item, "copper-plate" | "iron-plate");
    let arms = match (kind, heavy) {
        (StationKind::PullOffSiding, true) => (10, 10),
        (StationKind::PullOffSiding, false) => (6, 6),
        (StationKind::DirectThrough, true) => (5, 5),
        (StationKind::DirectThrough, false) => (4, 4),
    };
    StationGene { track_idx, x, kind, w1_cargo: vec![c.clone()], w2_cargo: vec![c], arms }
}

/// Footprint width of a station along its mainline (plus a 2-tile gap).
fn station_span(kind: StationKind) -> i32 {
    if kind == StationKind::PullOffSiding { 70 } else { 28 }
}
fn track_pitch(kinds: &[StationKind]) -> i32 {
    if kinds.contains(&StationKind::PullOffSiding) { 12 } else { 8 }
}

/// Lay out a v2 rail yard: `rows[t]` lists the station kinds on mainline `t`; items are
/// dealt across the stations in `V2_ITEMS` order. Grows the stamp to fit and returns the
/// yard height consumed at the top of the stamp.
pub fn build_yard(g: &mut FactoryGenome, rows: &[Vec<StationKind>], rng: &mut ChaCha8Rng) -> i32 {
    g.tracks.clear();
    g.stations.clear();
    let mut y = ((rng.gen_range(8..=14)) / 2) * 2;
    let mut item = 0usize;
    for (t, kinds) in rows.iter().enumerate() {
        g.tracks.push(y);
        let need: i32 = kinds.iter().map(|&k| station_span(k)).sum::<i32>() + 2;
        g.width = g.width.max(need + 4);
        let slack = (g.width - need).max(0);
        let mut x = 2 + ((rng.gen_range(0..=slack.min(20))) / 2) * 2;
        for &k in kinds {
            let name = V2_ITEMS[item % V2_ITEMS.len()];
            g.stations.push(single_station(name, t, x, k));
            x += station_span(k);
            item += 1;
        }
        y += track_pitch(kinds);
    }
    // Any item not yet covered rides an extra siding on a fresh track.
    while item < V2_ITEMS.len() {
        g.tracks.push(y);
        g.stations.push(single_station(V2_ITEMS[item], g.tracks.len() - 1, 2, StationKind::PullOffSiding));
        item += 1;
        y += 12;
    }
    y
}

/// Diverse Option C rail arrangements for cold starts.
fn random_rows(rng: &mut ChaCha8Rng) -> Vec<Vec<StationKind>> {
    use StationKind::{DirectThrough as D, PullOffSiding as P};
    match rng.gen_range(0..6) {
        0 | 1 => vec![vec![P, P]; 3],
        2 => vec![vec![D, D, D]; 2],
        3 => vec![vec![P, P], vec![D, D, D, D]],
        4 => vec![vec![D, D], vec![D, D], vec![D, D]],
        _ => vec![vec![P, P, P], vec![P, P, P]],
    }
}

/// Item still covered elsewhere if `si` were removed or changed.
fn item_covered_without(g: &FactoryGenome, si: usize) -> bool {
    let it = &g.stations[si].w1_cargo[0].item;
    g.stations.iter().enumerate().any(|(j, s)| j != si && s.w1_cargo.first().map_or(false, |c| &c.item == it))
}

/// Blank-canvas seed across 5 diverse regimes:
/// 0 = efficiency-beacon ultra-low-power (SPM/GW > 450+),
/// 1 = mixed SpeedEff power-density sweet spot,
/// 2 = compact DI/UPS focus,
/// 3 = high-density shared speed beacons,
/// 4 = high-SPM twin-station scale.
pub fn seed_genome(ctx: &Ctx<'_>, regime: usize, rng: &mut ChaCha8Rng) -> FactoryGenome {
    let reg = regime % 5;
    // Unbeaconed LP target: beaconed regimes (2/3/4) multiply machine speed by 2-3x, so
    // a 22-45 unbeaconed fleet produces 55-140 SPM once speed beacons are placed.
    let target = match reg {
        0 => rng.gen_range(32.0..44.0),
        1 => rng.gen_range(26.0..42.0),
        2 => rng.gen_range(22.0..38.0),
        3 => rng.gen_range(24.0..42.0),
        _ => rng.gen_range(34.0..54.0),
    };
    let nonprod = match reg {
        0 => ModuleChoice::Efficiency,
        1 => *[ModuleChoice::Efficiency, ModuleChoice::SpeedEff].choose(rng).unwrap(),
        2 => *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::SpeedEff].choose(rng).unwrap(),
        _ => ModuleChoice::Speed,
    };
    let mut machines = size_fleet(ctx, target, nonprod, rng);
    let spacing = match reg { 0 | 2 | 3 => rng.gen_range(0..=2), _ => rng.gen_range(1..=2) };
    let area: i32 = machines.iter().map(|m| { let s = footprint(ctx, m.recipe.as_deref()); (s + spacing) * (s + spacing + 3) }).sum();
    let bcn_density = match reg {
        // Efficiency-2 beacons need 4-6 beacons hitting each prod2 machine (shared by 6-8
        // machines) to push past 420-500+ SPM/GW under Factorio 2.1's 1/sqrt(n) scaling.
        0 => rng.gen_range(0.80..1.35),
        1 => rng.gen_range(0.55..1.05),
        2 => rng.gen_range(0.45..0.90),
        3 => rng.gen_range(0.70..1.35),
        _ => rng.gen_range(0.75..1.35),
    };
    let area = (area as f64 * (rng.gen_range(1.0..1.35) + bcn_density * 0.5)) as i32 + 1800;
    let aspect = rng.gen_range(0.75..1.45);
    let width = ((area as f64 * aspect).sqrt() as i32).clamp(96, 180);
    let height = (area / width).clamp(72, 148);
    let two = reg == 4 || (width >= 140 && rng.gen_bool(0.4));
    let mut g = FactoryGenome {
        width,
        height,
        tracks: vec![],
        stations: vec![],
        machines: vec![],
        beacons: vec![],
        spacing,
        beacon_clear: 2,
        allow_di: matches!(reg, 1 | 2 | 3) || rng.gen_bool(0.4),
        allow_belts: reg == 2 || rng.gen_bool(0.2),
        focus: match reg {
            0 => [0.05, 0.90, 0.05],
            1 => [0.25, 0.55, 0.20],
            2 => [0.20, 0.15, 0.65],
            3 => [0.75, 0.10, 0.15],
            _ => [0.60, 0.15, 0.25],
        },
    };
    let mut rows = random_rows(rng);
    if reg == 4 {
        // High-SPM: duplicate copper/iron stations on an extra siding mainline.
        rows.push(vec![StationKind::PullOffSiding, StationKind::PullOffSiding]);
    }
    let yard = build_yard(&mut g, &rows, rng);
    if reg == 4 {
        let n = g.stations.len();
        g.stations[n - 2] = single_station("copper-plate", g.tracks.len() - 1, g.stations[n - 2].x, StationKind::PullOffSiding);
        g.stations[n - 1] = single_station("iron-plate", g.tracks.len() - 1, g.stations[n - 1].x, StationKind::PullOffSiding);
    }
    g.height = (g.height + yard).min(180);
    let _ = two;
    let homes = recipe_homes(ctx, &g, rng);
    for m in &mut machines {
        m.dock = [0, 8][rng.gen_range(0..2)];
        let (hx, hy) = homes[&m.recipe];
        m.x = hx + rng.gen_range(-3..=3);
        // Production sits south of the rail yard so pipes never cross the mainlines.
        m.y = yard + (hy * (g.height - yard)) / g.height.max(1) + rng.gen_range(-3..=3);
    }
    // Labs and pack assemblers near the centre-ish; keep order deterministic.
    machines.sort_by_key(|m| (m.recipe.is_none(), m.recipe.clone()));
    let n_beacons = (machines.len() as f64 * bcn_density) as usize;
    for _ in 0..n_beacons {
        let m = machines.choose(rng).unwrap();
        let bmod = match reg {
            0 => ModuleChoice::Efficiency,
            1 => *[ModuleChoice::Efficiency, ModuleChoice::SpeedEff, ModuleChoice::Speed].choose(rng).unwrap(),
            _ => ModuleChoice::Speed,
        };
        g.beacons.push(BeaconGene { x: m.x + rng.gen_range(-6..=8), y: m.y + rng.gen_range(-6..=8), modules: bmod });
    }
    g.machines = machines;
    g.normalize();
    // Apply differentiable DREAMPlace continuous placement on 75% of cold-start seeds to
    // co-locate flow-coupled chains and crystallize high-sharing beacon islands cleanly.
    if rng.gen_bool(0.75) {
        super::dreamplace::optimize_genome(&mut g, ctx, 80, rng);
    }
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
            // Prefer trimming grossly over-built science pack assemblers first, and protect
            // shared intermediate/oil headroom (never prune HEADROOM_RECIPES above 0.78 util).
            let mut cands: Vec<(f64, String)> = util
                .map(|u| {
                    u.iter()
                        .filter(|(r, (x, _))| {
                            let is_shared = HEADROOM_RECIPES.contains(&r.as_str());
                            *x < if is_shared { 0.78 } else { 0.88 }
                        })
                        .map(|(r, (x, _))| (*x, r.clone()))
                        .collect()
                })
                .unwrap_or_default();
            cands.sort_by(|a, b| {
                let pa = PRODUCED_SCIENCE_PACKS.contains(&a.1.as_str());
                let pb = PRODUCED_SCIENCE_PACKS.contains(&b.1.as_str());
                pb.cmp(&pa).then(a.0.total_cmp(&b.0))
            });
            for (_, r) in cands.into_iter().take(4) {
                if g.machine_count(Some(&r)) > 1 && rng.gen_bool(0.75) {
                    if let Some(i) = g.machines.iter().rposition(|m| m.recipe.as_deref() == Some(r.as_str())) {
                        g.machines.remove(i);
                        break;
                    }
                }
            }
        }
        "rebalance" => {
            if let Some(u) = util {
                // Add headroom to the tightest shared upstream pool (prioritizing brick/gear/plastic/circuits).
                const PRIORITY_POOLS: &[(&str, f64)] = &[
                    ("stone-brick", 0.88),
                    ("iron-gear-wheel", 0.88),
                    ("plastic-bar", 0.90),
                    ("advanced-circuit", 0.90),
                    ("electronic-circuit", 0.90),
                ];
                let tight = PRIORITY_POOLS
                    .iter()
                    .filter_map(|&(r, thresh)| u.get(r).and_then(|(x, _)| (*x > thresh).then_some((r, *x - thresh))))
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(r, _)| r)
                    .or_else(|| {
                        HEADROOM_RECIPES
                            .iter()
                            .filter_map(|r| u.get(*r).map(|(x, _)| (*r, *x)))
                            .filter(|&(_, x)| x > 0.92)
                            .max_by(|a, b| a.1.total_cmp(&b.1))
                            .map(|(r, _)| r)
                    });
                if let Some(r) = tight {
                    let near: Vec<_> = g.machines.iter().filter(|m| m.recipe.as_deref() == Some(r)).collect();
                    let (x, y, modules) = near.choose(rng).map(|m| (m.x, m.y, m.modules)).unwrap_or((g.width / 2, g.height / 2, ModuleChoice::Speed));
                    g.machines.push(MachineGene { x: x + rng.gen_range(-6..=6), y: y + rng.gen_range(-6..=6), dir: 0, recipe: Some(r.to_owned()), modules, dock: [0, 8][rng.gen_range(0..2)] });
                }
                // Trim over-built science pack assemblers and red-circuit sinks that hoard during warmup.
                for &pk in PRODUCED_SCIENCE_PACKS {
                    if u.get(pk).map_or(false, |(x, _)| *x < 0.72) {
                        let cnt = g.machines.iter().filter(|m| m.recipe.as_deref() == Some(pk)).count();
                        if cnt > 1 {
                            if let Some(idx) = g.machines.iter().rposition(|m| m.recipe.as_deref() == Some(pk)) {
                                g.machines.remove(idx);
                            }
                        }
                    }
                }
                for &sink in &["productivity-module", "low-density-structure", "processing-unit", "electric-furnace"] {
                    if u.get(sink).map_or(false, |(x, _)| *x < 0.62) {
                        let cnt = g.machines.iter().filter(|m| m.recipe.as_deref() == Some(sink)).count();
                        if cnt > 1 {
                            if let Some(idx) = g.machines.iter().rposition(|m| m.recipe.as_deref() == Some(sink)) {
                                g.machines.remove(idx);
                            }
                        }
                    }
                }
            }
        }
        "focus" => {
            g.focus = *[
                [0.85, 0.08, 0.07],
                [0.06, 0.88, 0.06],
                [0.10, 0.10, 0.80],
                [0.45, 0.45, 0.10],
                [0.45, 0.10, 0.45],
            ]
            .choose(rng)
            .unwrap();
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
            let gap = if rng.gen_bool(0.55) { 3 } else { rng.gen_range(0..=4) };
            for (n, &i) in idx.iter().enumerate() {
                let row = n as i32 / cols;
                g.machines[i].x = x0 + (n as i32 % cols) * step;
                g.machines[i].y = y0 + (row / 2) * (9 + gap) + (row % 2) * 6;
                g.machines[i].dock = if row % 2 == 0 { 8 } else { 0 };
            }
            let n_pairs = ((idx.len() as i32 + cols - 1) / cols + 1) / 2;
            let mut bi = 0i32;
            for b in g.beacons.iter_mut().filter(|b| inside(b.x, b.y)) {
                if gap == 3 && n_pairs > 0 {
                    // Seat beacons directly in the 3-tile shared channels between row pairs.
                    let strip = bi % n_pairs.max(1);
                    let col = bi / n_pairs.max(1);
                    b.x = x0 + col * 3;
                    b.y = y0 + strip * 12 + 9;
                    bi += 1;
                } else {
                    b.x = x0 + rng.gen_range(0..k);
                    b.y = y0 + rng.gen_range(0..k);
                }
            }
        }
        "compact" => {
            // Shrink the bounding box: squeeze coordinates toward the origin, tighten
            // spacing toward flush (0), and trim dims.
            let f = rng.gen_range(0.86..0.96);
            let axis_x = rng.gen_bool(0.5);
            if rng.gen_bool(0.4) {
                g.spacing = g.spacing.saturating_sub(1);
            }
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
        "dreamplace" => {
            // Global continuous re-organization via differentiable homotopy placement.
            if rng.gen_bool(0.35) {
                g.spacing = g.spacing.saturating_sub(1);
            }
            super::dreamplace::optimize_genome(g, ctx, 75, rng);
        }
        "eff_power" => {
            // Specialize any high-sharing layout toward the ultra-low-power SPM/GW corner
            // using Efficiency-2 / SpeedEff beacons and Efficiency-2 non-prod machines.
            // Keep a fraction of SpeedEff/Speed beacons on smaller fleets so SPM stays >= 30.
            g.focus = [0.05, 0.90, 0.05];
            for m in &mut g.machines {
                m.modules = ModuleChoice::Efficiency;
            }
            let pure_ok = g.machines.len() >= 135;
            let mode = rng.gen_range(0..3);
            for b in &mut g.beacons {
                b.modules = match mode {
                    0 if pure_ok => ModuleChoice::Efficiency,
                    0 | 1 => if rng.gen_bool(0.75) { ModuleChoice::Efficiency } else { ModuleChoice::SpeedEff },
                    _ => if rng.gen_bool(0.65) { ModuleChoice::Efficiency } else { ModuleChoice::Speed },
                };
            }
        }
        "station" => {
            let si = rng.gen_range(0..g.stations.len());
            match rng.gen_range(0..5) {
                0 => g.stations[si].x += 2 * rng.gen_range(-6..=6),
                1 => {
                    let s = &mut g.stations[si];
                    s.kind = if s.kind == StationKind::PullOffSiding { StationKind::DirectThrough } else { StationKind::PullOffSiding };
                }
                2 => {
                    // Move the station onto another (or a brand-new) mainline.
                    if g.tracks.len() > 1 && rng.gen_bool(0.6) {
                        g.stations[si].track_idx = rng.gen_range(0..g.tracks.len());
                    } else {
                        let ty = g.tracks.iter().max().copied().unwrap_or(8) + 12;
                        g.tracks.push(ty);
                        g.stations[si].track_idx = g.tracks.len() - 1;
                        g.height += 12;
                    }
                    g.stations[si].x = rng.gen_range(0..g.width.max(1));
                }
                3 if g.stations.len() < 10 => {
                    // Redundant station for a high-demand metal on a new mainline.
                    let item = *["copper-plate", "iron-plate", "copper-plate", "iron-plate", "steel-plate", "stone"].choose(rng).unwrap();
                    let kind = if rng.gen_bool(0.7) { StationKind::PullOffSiding } else { StationKind::DirectThrough };
                    let ty = g.tracks.iter().max().copied().unwrap_or(8) + 12;
                    g.tracks.push(ty);
                    g.stations.push(single_station(item, g.tracks.len() - 1, rng.gen_range(2..=(g.width - 72).max(3)), kind));
                    g.height += 12;
                }
                _ => {
                    if item_covered_without(g, si) {
                        g.stations.remove(si);
                    }
                }
            }
        }
        "track" => {
            let ti = rng.gen_range(0..g.tracks.len());
            g.tracks[ti] += 2 * rng.gen_range(-6..=6);
        }
        "cargo" => {
            let si = rng.gen_range(0..g.stations.len());
            if rng.gen_bool(0.3) && g.stations.len() > 1 {
                // Swap items between two stations (coverage preserved).
                let sj = rng.gen_range(0..g.stations.len());
                let (a, b) = (g.stations[si].w1_cargo.clone(), g.stations[sj].w1_cargo.clone());
                g.stations[si].w1_cargo = b.clone();
                g.stations[si].w2_cargo = b;
                g.stations[sj].w1_cargo = a.clone();
                g.stations[sj].w2_cargo = a;
            } else {
                let s = &mut g.stations[si];
                s.arms = ((s.arms.0 as i32 + rng.gen_range(-2..=2)).max(1) as u8, (s.arms.1 as i32 + rng.gen_range(-2..=2)).max(1) as u8);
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
                g.beacons[i].modules = *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::SpeedEff, ModuleChoice::Empty].choose(rng).unwrap();
            }
            _ => {}
        },
        "modules" => {
            // Re-module a whole recipe family (non-prod recipes only matter).
            let choice = *[ModuleChoice::Speed, ModuleChoice::Efficiency, ModuleChoice::SpeedEff, ModuleChoice::Empty].choose(rng).unwrap();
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
