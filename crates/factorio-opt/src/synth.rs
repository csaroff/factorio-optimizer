//! Frozen Phase 2 Bake-off B interface, physical 7-science verifier, routing bridge,
//! and exact 3D Pareto / Hypervolume scoring for free-form Factorio 2.1 synthesis.
//!
//! Every candidate synthesizer implements [`FreeFormSynthesizer`] in its own file under
//! `crates/factorio-opt/src/synth_candidates/<slug>.rs` and returns a set of complete,
//! stampable, physically wired Nauvis 7-science factory layouts exploring the 3-objective
//! Pareto frontier:
//!   1. `spm_per_1000_tiles` (density over full rectangular `W * H`)
//!   2. `spm_per_gw`         (electrical efficiency)
//!   3. `spm_per_inc_ms`     (UPS efficiency)

mod contract;
use std::collections::{HashMap, HashSet};

use factorio_data::Catalog;
use factorio_eval::bridge::{
    evaluate_layout, is_fluid_name, LayoutEvalConfig, LayoutEvalReport, RecipeIndex,
};
use factorio_eval::logistics::RoboportParams;
use factorio_layout::fluid::analyze_fluids;
use factorio_layout::layout::{EntityId, FluidId, Layout, NO_FLUID};
use factorio_layout::proto::{ProtoTable, Role};
use factorio_layout::IncrementalLayout;
use serde::{Deserialize, Serialize};

use crate::router::{
    verify_routed_layout, AllowedModes, FluidNetDemand, FreeFormRouter, ItemFlowDemand,
    RoutingProblem, ScenarioGrade,
};

/// Canonical FluidId assignments shared by the routing bridge and physical verifier.
pub const FLUID_WATER: FluidId = 1;
pub const FLUID_CRUDE_OIL: FluidId = 2;
pub const FLUID_HEAVY_OIL: FluidId = 3;
pub const FLUID_LIGHT_OIL: FluidId = 4;
pub const FLUID_PETROLEUM: FluidId = 5;
pub const FLUID_LUBRICANT: FluidId = 6;
pub const FLUID_SULFURIC_ACID: FluidId = 7;

/// Minimum sustained SPM required for a factory to count as valid (prevents 1-SPM micro-toys).
pub const DEFAULT_MIN_SPM: f64 = 30.0;

/// Raw external solid items supplied by 1-2 trains under `spec/benchmark_contract.json`.
pub const EXTERNAL_SOLID_INPUTS: &[&str] = &[
    "iron-plate",
    "copper-plate",
    "steel-plate",
    "coal",
    "stone",
    "space-science-pack",
];

/// Science packs produced internally by the stamp.
pub const PRODUCED_SCIENCE_PACKS: &[&str] = &[
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
];

/// Map a Factorio fluid name to its canonical `FluidId`.
pub fn fluid_name_to_id(name: &str) -> Option<FluidId> {
    match name {
        "water" => Some(FLUID_WATER),
        "crude-oil" => Some(FLUID_CRUDE_OIL),
        "heavy-oil" => Some(FLUID_HEAVY_OIL),
        "light-oil" => Some(FLUID_LIGHT_OIL),
        "petroleum-gas" => Some(FLUID_PETROLEUM),
        "lubricant" => Some(FLUID_LUBRICANT),
        "sulfuric-acid" => Some(FLUID_SULFURIC_ACID),
        _ => None,
    }
}

/// Primary Factorio 2.1 `(fluidbox_index, FluidId)` bindings (one port per distinct fluid)
/// used when generating routing endpoints for each fluid-using/producing recipe.
pub fn recipe_fluid_bindings(recipe_name: &str) -> &'static [(usize, FluidId)] {
    match recipe_name {
        "advanced-oil-processing" => &[
            (0, FLUID_WATER),
            (1, FLUID_CRUDE_OIL),
            (2, FLUID_HEAVY_OIL),
            (3, FLUID_LIGHT_OIL),
            (4, FLUID_PETROLEUM),
        ],
        "basic-oil-processing" => &[(1, FLUID_CRUDE_OIL), (4, FLUID_PETROLEUM)],
        "heavy-oil-cracking" => &[(0, FLUID_WATER), (1, FLUID_HEAVY_OIL), (2, FLUID_LIGHT_OIL)],
        "light-oil-cracking" => &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)],
        "lubricant" => &[(0, FLUID_HEAVY_OIL), (2, FLUID_LUBRICANT)],
        "plastic-bar" => &[(0, FLUID_PETROLEUM)],
        "sulfur" => &[(0, FLUID_WATER), (1, FLUID_PETROLEUM)],
        "sulfuric-acid" => &[(0, FLUID_WATER), (2, FLUID_SULFURIC_ACID)],
        "battery" => &[(0, FLUID_SULFURIC_ACID)],
        "solid-fuel-from-heavy-oil" => &[(0, FLUID_HEAVY_OIL)],
        "solid-fuel-from-light-oil" => &[(0, FLUID_LIGHT_OIL)],
        "solid-fuel-from-petroleum-gas" => &[(0, FLUID_PETROLEUM)],
        "electric-engine-unit" => &[(0, FLUID_LUBRICANT)],
        "processing-unit" => &[(0, FLUID_SULFURIC_ACID)],
        _ => &[],
    }
}

/// Complete Factorio 2.1 `(fluidbox_index, FluidId)` port bindings including merged
/// same-direction ports on chemical plants running 1-input or 1-output recipes.
///
/// In Factorio 2.0/2.1, a chemical plant with a single fluid input or output merges
/// both input ports (`fb[0]`, `fb[1]`) or both output ports (`fb[2]`, `fb[3]`) into
/// one shared fluidbox. Stamping every merged port prevents foreign pipes from
/// touching the secondary port and mixing fluids in-engine.
pub fn recipe_all_fluid_ports(recipe_name: &str) -> &'static [(usize, FluidId)] {
    match recipe_name {
        "heavy-oil-cracking" => &[
            (0, FLUID_WATER),
            (1, FLUID_HEAVY_OIL),
            (2, FLUID_LIGHT_OIL),
            (3, FLUID_LIGHT_OIL),
        ],
        "light-oil-cracking" => &[
            (0, FLUID_WATER),
            (1, FLUID_LIGHT_OIL),
            (2, FLUID_PETROLEUM),
            (3, FLUID_PETROLEUM),
        ],
        "lubricant" => &[
            (0, FLUID_HEAVY_OIL),
            (1, FLUID_HEAVY_OIL),
            (2, FLUID_LUBRICANT),
            (3, FLUID_LUBRICANT),
        ],
        "plastic-bar" => &[(0, FLUID_PETROLEUM), (1, FLUID_PETROLEUM)],
        "sulfuric-acid" => &[
            (0, FLUID_WATER),
            (1, FLUID_WATER),
            (2, FLUID_SULFURIC_ACID),
            (3, FLUID_SULFURIC_ACID),
        ],
        "battery" => &[(0, FLUID_SULFURIC_ACID), (1, FLUID_SULFURIC_ACID)],
        "solid-fuel-from-heavy-oil" => &[(0, FLUID_HEAVY_OIL), (1, FLUID_HEAVY_OIL)],
        "solid-fuel-from-light-oil" => &[(0, FLUID_LIGHT_OIL), (1, FLUID_LIGHT_OIL)],
        "solid-fuel-from-petroleum-gas" => &[(0, FLUID_PETROLEUM), (1, FLUID_PETROLEUM)],
        _ => recipe_fluid_bindings(recipe_name),
    }
}

/// Default crafting entity prototype for a recipe category under the benchmark contract.
pub fn default_machine_for_category(category: &str) -> &'static str {
    match category {
        "oil-processing" => "oil-refinery",
        "chemistry" => "chemical-plant",
        "smelting" => "electric-furnace",
        _ => "assembling-machine-3",
    }
}

/// Populate `layout`'s machine fluidbox assignments in place from each machine's recipe.
///
/// Helpful when constructing an unrouted machine placement before calling
/// [`build_routing_problem_for_layout`] and [`crate::ProductionRouter`].
pub fn stamp_recipe_fluids(layout: &mut Layout, protos: &ProtoTable, recipes: &RecipeIndex) {
    let ids: Vec<EntityId> = layout.ids().collect();
    for id in ids {
        let Some(rid) = layout.recipe(id) else {
            continue;
        };
        let Some(rname) = recipes.name(rid) else {
            continue;
        };
        let bindings = recipe_all_fluid_ports(rname);
        if bindings.is_empty() {
            continue;
        }
        let max_fb = protos
            .get(layout.proto(id))
            .fluid_ports
            .iter()
            .map(|p| p.fluidbox as usize + 1)
            .max()
            .unwrap_or(0);
        for fb in 0..max_fb.min(5) {
            let _ = layout.set_fluid(id, fb as u8, NO_FLUID);
        }
        for &(fb, fid) in bindings {
            if fb < max_fb && fb < 5 {
                let _ = layout.set_fluid(id, fb as u8, fid);
            }
        }
    }
}

/// Context passed into each Bake-off B synthesizer.
pub struct SynthContext<'a> {
    pub catalog: &'a Catalog,
    pub protos: &'a ProtoTable,
    pub recipes: &'a RecipeIndex,
    /// Soft wall-clock compute budget in seconds (60.0s in official grading).
    pub budget_secs: f64,
    /// Deterministic base seed.
    pub seed: u64,
    /// Minimum physically verified sustained SPM required for validity (`30.0`).
    pub min_spm: f64,
}

/// One complete, physically wired factory candidate returned by a synthesizer.
#[derive(Clone, Debug)]
pub struct SynthCandidate {
    pub label: String,
    pub layout: Layout,
}

/// Frozen trait every Bake-off B candidate must implement.
pub trait FreeFormSynthesizer: Send + Sync {
    fn name(&self) -> &'static str;
    fn approach(&self) -> &'static str;
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate>;
}

/// Diagnostics returned alongside a routed layout by [`route_with_diagnostics`].
#[derive(Clone, Debug)]
pub struct RoutingDiagnostics {
    pub geometry_valid: bool,
    pub fluid_sat_pct: f64,
    pub item_throughput_pct: f64,
    pub added_tiles: u64,
    pub di_ips: f64,
    pub belt_ips: f64,
    pub bot_ips: f64,
    pub bot_charging_utilization: f64,
    pub route_ms: f64,
    pub violations: Vec<String>,
}

/// Run any [`FreeFormRouter`] (e.g., [`crate::ProductionRouter`]) and return the routed
/// layout plus physical verification diagnostics for congestion-driven feedback loops.
pub fn route_with_diagnostics(
    router: &dyn FreeFormRouter,
    problem: &RoutingProblem<'_>,
) -> (Layout, RoutingDiagnostics) {
    let t0 = std::time::Instant::now();
    let out = router.route(problem);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let g: ScenarioGrade = verify_routed_layout(problem, &out.layout, ms);
    let diag = RoutingDiagnostics {
        geometry_valid: g.geometry_valid,
        fluid_sat_pct: g.fluid_sat_pct,
        item_throughput_pct: g.item_throughput_pct,
        added_tiles: g.added_tiles,
        di_ips: g.di_ips,
        belt_ips: g.belt_ips,
        bot_ips: g.bot_ips,
        bot_charging_utilization: g.bot_charging_utilization,
        route_ms: g.route_ms,
        violations: g.violations,
    };
    (out.layout, diag)
}

/// Build a complete physical [`RoutingProblem`] from an unrouted machine+beacon `Layout`.
///
/// Solves the exact 41-recipe simplex LP for the placed machines/beacons/labs to obtain
/// sustained per-recipe item and fluid flows, then emits:
/// - Every required [`FluidNetDemand`] (with `requires_boundary_port = true` for `crude-oil`
///   and `water`, and internal producer+consumer endpoints for intermediate fluids).
/// - Every required [`ItemFlowDemand`] (all solid recipe-to-recipe edges, all 6 external raw
///   solid inputs, and all 6 produced science packs -> labs).
///
/// Returns `None` if the placed machine mix has zero achievable LP SPM (e.g. missing a
/// required science-pack recipe or labs).
pub fn build_routing_problem_for_layout<'a>(
    base_layout: &Layout,
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
    allowed: AllowedModes,
) -> Option<(RoutingProblem<'a>, f64)> {
    // Ensure fluidbox assignments are populated on a clean copy.
    let mut clean = base_layout.clone();
    stamp_recipe_fluids(&mut clean, protos, recipes);

    // Solve unconstrained LP (ignoring power on unrouted machines by evaluating an idealized
    // power-covered copy? Instead, compute analytical LP directly from placed machines!).
    let lp_report = solve_unrouted_lp(&clean, catalog, protos, recipes)?;
    let target_spm = lp_report.spm;
    if target_spm <= 1e-6 {
        return None;
    }

    let (fluid_demands, item_demands) =
        extract_demands_from_flows(&clean, protos, recipes, catalog, &lp_report, allowed);

    Some((
        RoutingProblem {
            scenario_id: "synth_layout".to_string(),
            description: format!("free-form {}x{} ({:.1} SPM)", clean.width, clean.height, target_spm),
            base_layout: clean,
            fluid_demands,
            item_demands,
            require_internal_power: true,
            require_roboport_gap: true,
            catalog,
            protos,
            recipes,
        },
        target_spm,
    ))
}

/// Solve the analytical LP assuming all placed machines/labs are powered (useful BEFORE
/// substations are placed by the router).
fn solve_unrouted_lp(
    layout: &Layout,
    catalog: &Catalog,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
) -> Option<factorio_eval::EvalResult> {
    // Reuse the evaluator's per-entity beacon/lab calculations. A seed doesn't yet
    // have a power network; bypass only that check, never the final verification.
    let mut powered = protos.clone();
    for p in &mut powered.entities {
        p.powered = false;
    }
    evaluate_layout(layout, &powered, catalog, recipes, &LayoutEvalConfig::default())
        .ok().map(|report| report.analytical)
}

/// Split recipe rates among identical-productivity machines in proportion to actual
/// speed. This keeps both endpoints of each transfer tied to the same LP dispatch.
fn extract_demands_from_flows(
    layout: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    catalog: &Catalog,
    eval: &factorio_eval::EvalResult,
    allowed: AllowedModes,
) -> (Vec<FluidNetDemand>, Vec<ItemFlowDemand>) {
    use std::collections::BTreeMap;
    let mut recipe_crafts_s = BTreeMap::<usize, f64>::new();
    for gr in &eval.flow.groups {
        if gr.rate_crafts_per_s > 1e-9 {
            if let Some(rid) = recipes.id(&gr.recipe) {
                *recipe_crafts_s.entry(rid as usize).or_default() += gr.rate_crafts_per_s;
            }
        }
    }

    let report = IncrementalLayout::from_layout(protos.clone(), layout.clone()).unwrap().report();
    let mut by_recipe = BTreeMap::<usize, Vec<EntityId>>::new();
    let mut labs = Vec::new();
    let mut speed = vec![0.; layout.slot_count()];
    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        if p.role != Role::Machine { continue; }
        let i = id as usize;
        let n = report.beacon_count[i] as usize;
        let profile = catalog.entity("beacon").and_then(|b| b.profile.get(n.saturating_sub(1)))
            .copied().unwrap_or_else(|| 1. / (n.max(1) as f64).sqrt());
        let own: i32 = layout.modules(id).iter().map(|m| protos.modules[m as usize].effect.speed).sum();
        speed[i] = (1. + f64::from(own) * 1e-3 + f64::from(report.beacon_effect[i].speed) * profile * 1e-6).max(0.2);
        if p.name == "lab" {
            labs.push(id);
        } else if let Some(rid) = layout.recipe(id) {
            by_recipe.entry(rid as usize).or_default().push(id);
        }
    }
    let shares = |ids: &[EntityId]| {
        let total: f64 = ids.iter().map(|&id| speed[id as usize]).sum();
        ids.iter().map(|&id| (id, speed[id as usize] / total)).collect::<Vec<_>>()
    };

    // 1. Fluid demands: every active machine carrying a fluidbox participates in that fluid net.
    let mut fluid_eps: HashMap<FluidId, Vec<(EntityId, u8)>> = HashMap::new();
    for (&ridx, machines) in &by_recipe {
        if recipe_crafts_s.get(&ridx).copied().unwrap_or(0.0) <= 1e-7 {
            continue;
        }
        let Some(rname) = recipes.name(ridx as u32) else {
            continue;
        };
        let bindings = recipe_fluid_bindings(rname);
        for &(fb, fid) in bindings {
            for &mid in machines {
                fluid_eps.entry(fid).or_default().push((mid, fb as u8));
            }
        }
    }

    let mut fluid_demands = Vec::new();
    let mut fids: Vec<FluidId> = fluid_eps.keys().copied().collect();
    fids.sort_unstable();
    for fid in fids {
        let eps = fluid_eps.remove(&fid).unwrap_or_default();
        if eps.is_empty() {
            continue;
        }
        let requires_boundary = fid == FLUID_WATER || fid == FLUID_CRUDE_OIL;
        if !requires_boundary && eps.len() < 2 {
            continue;
        }
        let fname = match fid {
            FLUID_WATER => "water",
            FLUID_CRUDE_OIL => "crude-oil",
            FLUID_HEAVY_OIL => "heavy-oil",
            FLUID_LIGHT_OIL => "light-oil",
            FLUID_PETROLEUM => "petroleum-gas",
            FLUID_LUBRICANT => "lubricant",
            FLUID_SULFURIC_ACID => "sulfuric-acid",
            _ => "fluid",
        };
        fluid_demands.push(FluidNetDemand {
            name: format!("fluid_{fname}"),
            fluid_id: fid,
            endpoints: eps,
            requires_boundary_port: requires_boundary,
        });
    }

    // Aggregate producers across ALL recipes that output each item, weighted by
    // actual output rate (`rate * result_amount * (1 + prod) * share`). Multiple
    // recipes producing the same item must normalize together, not per-recipe.
    let mut producer_weights = BTreeMap::<String, BTreeMap<EntityId, f64>>::new();
    let mut sink_totals = BTreeMap::<(String, EntityId), f64>::new();
    for (&rid, &rate) in &recipe_crafts_s {
        let recipe = &recipes.recipes[rid];
        for (id, share) in shares(&by_recipe[&rid]) {
            let prod_mult = 1.0
                + layout
                    .modules(id)
                    .iter()
                    .filter_map(|m| protos.modules.get(m as usize))
                    .map(|m| f64::from(m.effect.productivity) * 1e-3)
                    .sum::<f64>();
            for (name, amount) in &recipe.results {
                if !is_fluid_name(name) {
                    *producer_weights
                        .entry(name.clone())
                        .or_default()
                        .entry(id)
                        .or_default() += rate * amount * prod_mult * share;
                }
            }
            for (name, amount) in &recipe.ingredients {
                if !is_fluid_name(name) {
                    *sink_totals.entry((name.clone(), id)).or_default() += rate * amount * share;
                }
            }
        }
    }
    for (lab, share) in shares(&labs) {
        for &name in PRODUCED_SCIENCE_PACKS.iter().chain([&"space-science-pack"]) {
            *sink_totals.entry((name.to_string(), lab)).or_default() += eval.spm / 60. * share;
        }
    }
    let mut item_demands = Vec::new();
    for ((item, sink), ips) in sink_totals {
        let mut weighted: Vec<(EntityId, f64)> = producer_weights
            .get(&item)
            .map(|m| m.iter().map(|(&id, &w)| (id, w)).collect())
            .unwrap_or_default();
        // Deterministic ordering by descending actual output weight, then ID.
        weighted.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let producers: Vec<EntityId> = weighted.into_iter().map(|(id, _)| id).collect();
        item_demands.push(ItemFlowDemand {
            name: format!("{item}:{sink}"),
            item,
            producers,
            consumers: vec![sink],
            required_ips: ips,
            allowed,
        });
    }
    (fluid_demands, item_demands)
}

/// Complete independent evaluation of a synthesized 7-science factory.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FactoryGrade {
    pub label: String,
    pub valid: bool,
    pub violations: Vec<String>,
    pub width: i32,
    pub height: i32,
    pub area_tiles: u64,
    pub entity_count: usize,
    pub machine_count: usize,
    pub beacon_count: usize,
    pub substation_count: usize,
    pub roboport_count: usize,
    pub raw_lp_spm: f64,
    pub fluid_sat_pct: f64,
    pub item_throughput_pct: f64,
    pub effective_spm: f64,
    pub total_power_mw: f64,
    pub incremental_ms_per_tick: f64,
    pub spm_per_1000_tiles: f64,
    pub spm_per_gw: f64,
    pub spm_per_inc_ms: f64,
    pub di_ips: f64,
    pub belt_ips: f64,
    pub bot_ips: f64,
    pub bot_charging_utilization: f64,
}

/// Verify each of the four 2x2 stamp copies has at least one substation within
/// the live harness's 18-tile wire reach of the external perimeter big-pole ring
/// (4 tiles outside the full 2x2 grid). Interior-only substations die in live.
fn external_power_reach_violations(layout: &Layout, protos: &ProtoTable) -> Vec<String> {
    use factorio_layout::Role;
    let w = layout.width;
    let h = layout.height;
    if w <= 0 || h <= 0 {
        return Vec::new();
    }
    let margin = 4.0f64;
    let full_w = 2.0 * w as f64;
    let full_h = 2.0 * h as f64;
    let left_x = -margin;
    let right_x = full_w + margin;
    let top_y = -margin;
    let bottom_y = full_h + margin;
    let step = 24.0f64;
    let mut ring: Vec<(f64, f64)> = Vec::new();
    let mut add_segment = |x1: f64, y1: f64, x2: f64, y2: f64, include_start: bool, include_end: bool| {
        let (dx, dy) = (x2 - x1, y2 - y1);
        let dist = (dx * dx + dy * dy).sqrt();
        let n = (dist / step).ceil().max(1.0) as i32;
        let start_k = if include_start { 0 } else { 1 };
        let end_k = if include_end { n } else { n - 1 };
        for k in start_k..=end_k {
            let t = k as f64 / n as f64;
            ring.push((x1 + dx * t, y1 + dy * t));
        }
    };
    add_segment(left_x, top_y, right_x, top_y, true, true);
    add_segment(right_x, top_y, right_x, bottom_y, false, true);
    add_segment(right_x, bottom_y, left_x, bottom_y, false, true);
    add_segment(left_x, bottom_y, left_x, top_y, false, false);

    let subs: Vec<(f64, f64)> = layout
        .ids()
        .filter(|&id| matches!(protos.get(layout.proto(id)).role, Role::Substation { .. }))
        .map(|id| layout.center(protos, id))
        .collect();
    let offsets = [(0.0, 0.0), (w as f64, 0.0), (0.0, h as f64), (w as f64, h as f64)];
    let mut out = Vec::new();
    for (ci, &(ox, oy)) in offsets.iter().enumerate() {
        let reachable = subs.iter().any(|&(sx, sy)| {
            let (gx, gy) = (sx + ox, sy + oy);
            ring.iter().any(|&(px, py)| {
                let dx = px - gx;
                let dy = py - gy;
                dx * dx + dy * dy <= 18.0 * 18.0 + 1e-4
            })
        });
        if !reachable {
            out.push(format!("external_power_unreachable:copy{ci}"));
        }
    }
    out
}

fn is_allowed_contract_entity(name: &str) -> bool {
    matches!(
        name,
        "assembling-machine-3"
            | "electric-furnace"
            | "chemical-plant"
            | "oil-refinery"
            | "lab"
            | "beacon"
            | "substation"
            | "roboport"
            | "passive-provider-chest"
            | "active-provider-chest"
            | "requester-chest"
            | "buffer-chest"
            | "storage-chest"
            | "steel-chest"
            | "iron-chest"
            | "wooden-chest"
            | "inserter"
            | "fast-inserter"
            | "long-handed-inserter"
            | "bulk-inserter"
            | "transport-belt"
            | "fast-transport-belt"
            | "express-transport-belt"
            | "underground-belt"
            | "fast-underground-belt"
            | "express-underground-belt"
            | "splitter"
            | "fast-splitter"
            | "express-splitter"
            | "pipe"
            | "pipe-to-ground"
            | "pump"
            | "storage-tank"
            | "straight-rail"
            | "curved-rail-a"
            | "curved-rail-b"
            | "half-diagonal-rail"
            | "train-stop"
            | "rail-signal"
            | "rail-chain-signal"
            | "locomotive"
            | "cargo-wagon"
            | "arithmetic-combinator"
            | "decider-combinator"
            | "constant-combinator"
            | "selector-combinator"
    )
}

fn recipe_matches_entity(entity_name: &str, category: &str) -> bool {
    match entity_name {
        "oil-refinery" => category == "oil-processing",
        "chemical-plant" => category == "chemistry",
        "electric-furnace" => category == "smelting",
        "assembling-machine-3" => matches!(
            category,
            "crafting" | "advanced-crafting" | "crafting-with-fluid" | "basic-crafting"
        ),
        _ => false,
    }
}

/// Official independent verifier & 3-objective evaluator for any Bake-off B layout.
///
/// Enforces every contract constraint, geometry/power/roboport/fluid-mixing invariant,
/// exact 41-recipe simplex LP with `1/√n` beacon math, AND exact physical fluid & solid
/// transport delivery (DI -> belts/undergrounds/splitters -> 2 MW-capped bots).
pub fn verify_and_evaluate_factory(
    label: &str,
    layout: &Layout,
    catalog: &Catalog,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    min_spm: f64,
) -> FactoryGrade {
    let mut violations = Vec::new();
    let w = layout.width;
    let h = layout.height;
    let area_tiles = (w.max(0) as u64) * (h.max(0) as u64);

    if w <= 0 || h <= 0 || area_tiles > 4_000_000 || layout.ids().any(|id| {
        let (x,y) = layout.pos(id);
        x < 0 || y < 0 || x >= w || y >= h || layout.proto(id) as usize >= protos.entities.len()
            || layout.modules(id).iter().any(|mid| mid as usize >= protos.modules.len())
    }) {
        return zero_grade(label, vec!["invalid_geometry_or_module".into()], w, h, area_tiles, layout.len(), 0, 0, 0, 0);
    }
    if let Err(reason) = contract::check_imports(layout, protos, recipes) {
        violations.push(reason);
    }

    // 1. Contract compliance: entities, recipe categories, mandatory Prod 2, max Tier 2 modules.
    let mut machine_count = 0usize;
    let mut beacon_count = 0usize;
    let mut substation_count = 0usize;
    let mut roboport_count = 0usize;

    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        if !is_allowed_contract_entity(&p.name) {
            violations.push(format!("disallowed_entity:{}", p.name));
            continue;
        }
        match p.role {
            Role::Machine => machine_count += 1,
            Role::Beacon { .. } => beacon_count += 1,
            Role::Substation { .. } => substation_count += 1,
            Role::Roboport { .. } => roboport_count += 1,
            _ => {}
        }

        let mods = layout.modules(id);
        let slots = catalog
            .entity(&p.name)
            .and_then(|e| e.module_slots)
            .unwrap_or(0) as usize;
        let mut mod_names = Vec::new();
        for mid in mods.iter() {
            let mname = protos.modules[mid as usize].name.as_str();
            if !matches!(
                mname,
                "productivity-module-2" | "speed-module-2" | "efficiency-module-2"
            ) {
                violations.push(format!("disallowed_module:{mname}"));
            }
            mod_names.push(mname);
        }
        if layout.recipe(id).is_some_and(|rid| p.role != Role::Machine || p.name == "lab" || recipes.get(rid).is_none()) {
            violations.push(format!("invalid_recipe:{id}"));
        }
        if mods.0.iter().skip(slots).any(|&mid|mid != factorio_layout::layout::NO_MODULE) || mod_names.len() > slots {
            violations.push(format!("too_many_modules:{}", p.name));
        }

        if p.name == "lab" {
            // Mandatory Prod 2 in all lab slots.
            if mod_names.len() != slots
                || !mod_names.iter().all(|&m| m == "productivity-module-2")
            {
                violations.push("lab_missing_mandatory_prod2".to_string());
            }
        } else if matches!(p.role, Role::Machine) {
            if let Some(rid) = layout.recipe(id) {
                if let Some(rname) = recipes.name(rid) {
                    if let Some(rcat) = catalog.recipes.get(rname) {
                        let cat_str = rcat.category.as_deref().unwrap_or("crafting");
                        if !recipe_matches_entity(&p.name, cat_str) {
                            violations.push(format!("bad_recipe_machine:{rname}@{}", p.name));
                        }
                        if rcat.allow_productivity {
                            if mod_names.len() != slots
                                || !mod_names.iter().all(|&m| m == "productivity-module-2")
                            {
                                violations.push(format!("missing_mandatory_prod2:{rname}"));
                            }
                        } else if mod_names.iter().any(|&m| m == "productivity-module-2") {
                            violations.push(format!("illegal_prod2:{rname}"));
                        }
                    }
                }
            }
        } else if matches!(p.role, Role::Beacon { .. })
            && mod_names.iter().any(|&m| m == "productivity-module-2")
        {
            violations.push("illegal_beacon_prod2".to_string());
        }
    }

    // Deduplicate verbose contract violation strings.
    let mut seen_v = HashSet::new();
    violations.retain(|v| seen_v.insert(v.clone()));

    // Normalize fluidbox tags on a clone so analysis matches machine recipes accurately.
    let mut checked = layout.clone();
    stamp_recipe_fluids(&mut checked, protos, recipes);

    // 2. Hard geometry & stampability gate.
    let inc_res = IncrementalLayout::from_layout(protos.clone(), checked.clone());
    match inc_res {
        Ok(mut inc) => {
            let rep = inc.report();
            if rep.conflict_tiles > 0 {
                violations.push(format!("collision:{}tiles", rep.conflict_tiles));
            }
            if rep.out_of_bounds > 0 {
                violations.push(format!("out_of_bounds:{}", rep.out_of_bounds));
            }
            if rep.rail_misaligned > 0 || rep.rail_odd_dims() {
                violations.push("rail_misaligned".to_string());
            }
            if rep.unpowered > 0 {
                violations.push(format!("unpowered:{}", rep.unpowered));
            }
            if rep.internal_substations == 0 {
                violations.push("no_internal_substations".to_string());
            }
            if rep.power_islands > 1 {
                violations.push(format!("power_islands:{}", rep.power_islands));
            }
            if rep.roboport_zone_violations > 0 {
                violations.push(format!("roboport_gap:{}", rep.roboport_zone_violations));
            }
            let fr = analyze_fluids(protos, &checked);
            if !fr.mixed_systems.is_empty() {
                violations.push(format!("fluid_mixing:{}", fr.mixed_systems.len()));
            }

        }
        Err(e) => {
            violations.push(format!("layout_error:{e}"));

        }
    };

    for msg in external_power_reach_violations(&checked, protos) {
        violations.push(msg);
    }
    if let Err(reason) = factorio_layout::verify_tiled_fluids(&checked, protos, FLUID_WATER, FLUID_CRUDE_OIL) {
        violations.push(reason);
    }
    if !violations.is_empty() {
        return zero_grade(label, violations, w, h, area_tiles, layout.len(), machine_count, beacon_count, substation_count, roboport_count);
    }
    let active = contract::wired_machines(&checked, protos, recipes);
    let robot_count: f64 = checked.ids().map(|id| f64::from(checked.logistics(id).robots)).sum();

    // 3. Initial Level-1 LP evaluation (zero bot fraction initially; we replace with physical
    //    verified bot share in step 5!).
    let base_cfg = LayoutEvalConfig {
        robot_count,
        default_robot_fraction: 0.0,
        loaded_flight_tiles: 25.0,
        empty_flight_tiles: 22.0,
        measured_loaded_flight_tiles: None,
        roboport_params: RoboportParams::default(),
        supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
    };

    let Ok(initial_eval): Result<LayoutEvalReport, _> =
        evaluate_layout(&active, protos, catalog, recipes, &base_cfg)
    else {
        violations.push("lp_eval_failed".to_string());
        return zero_grade(
            label,
            violations,
            w,
            h,
            area_tiles,
            checked.len(),
            machine_count,
            beacon_count,
            substation_count,
            roboport_count,
        );
    };

    let raw_lp_spm = initial_eval.analytical.spm;
    if raw_lp_spm <= 1e-6 {
        violations.push("zero_lp_spm".to_string());
        return zero_grade(
            label,
            violations,
            w,
            h,
            area_tiles,
            checked.len(),
            machine_count,
            beacon_count,
            substation_count,
            roboport_count,
        );
    }

    // 4. Physical fluid + solid item transport verification using Bake-off A's exact verifier!
    let (fluid_demands, item_demands) = extract_demands_from_flows(
        &active,
        protos,
        recipes,
        catalog,
        &initial_eval.analytical,
        AllowedModes::default(),
    );

    let prob = RoutingProblem {
        scenario_id: label.to_string(),
        description: String::new(),
        base_layout: checked.clone(),
        fluid_demands,
        item_demands,
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    };

    let phys = crate::router::verify_factory_routes(&prob, &checked, 0.0);
    if phys.fluid_sat_pct < 99.999 {
        violations.push(format!(
            "unconnected_fluids:{}/{}",
            phys.fluid_nets_total - phys.fluid_nets_satisfied,
            phys.fluid_nets_total
        ));
    }
    if let Err(msg) = contract::check_train_throughput(&checked, protos, catalog, &prob.item_demands) {
        violations.push(msg);
    }
    let item_factor = phys.min_demand_fraction.clamp(0., 1.);
    if item_factor < 1. - 1e-7 {
        violations.push(format!("underdelivered_items:{:?}:{:.4}%", phys.bottleneck_demand, item_factor*100.));
    }
    let effective_spm = if phys.fluid_nets_satisfied == phys.fluid_nets_total && phys.geometry_valid {
        raw_lp_spm * item_factor
    } else { 0. };

    if effective_spm < min_spm {
        violations.push(format!("below_min_spm:{effective_spm:.1}<{min_spm:.1}"));
    }

    // 5. Re-evaluate power & UPS using the ACTUAL physically measured bot share!
    let total_phys_ips = (phys.di_ips + phys.belt_ips + phys.bot_ips).max(1e-9);
    let actual_bot_frac = (phys.bot_ips / total_phys_ips).clamp(0.0, 1.0);
    let measured_loaded = if phys.bot_loaded_flight_tiles > 0.0 {
        Some(phys.bot_loaded_flight_tiles)
    } else {
        None
    };
    let final_cfg = LayoutEvalConfig {
        robot_count: if actual_bot_frac > 1e-6 {
            robot_count
        } else {
            0.0
        },
        default_robot_fraction: actual_bot_frac,
        loaded_flight_tiles: 25.0,
        empty_flight_tiles: 22.0,
        measured_loaded_flight_tiles: measured_loaded,
        roboport_params: RoboportParams::default(),
        supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
    };
    let final_eval = evaluate_layout(&active, protos, catalog, recipes, &final_cfg)
        .unwrap_or(initial_eval);

    let total_power_mw = (final_eval.analytical.power.total_w * 1e-6).max(1e-9);
    let inc_ms = final_eval.analytical.ups.incremental_ms.max(1e-6);

    let spm_per_1000_tiles = if area_tiles > 0 {
        1000.0 * effective_spm / (area_tiles as f64)
    } else {
        0.0
    };
    let spm_per_gw = effective_spm / (total_power_mw * 1e-3);
    let spm_per_inc_ms = effective_spm / inc_ms;

    let valid = violations.is_empty()
        && phys.geometry_valid
        && effective_spm >= min_spm
        && phys.fluid_sat_pct >= 99.999
        && item_factor >= 1. - 1e-7;

    FactoryGrade {
        label: label.to_string(),
        valid,
        violations,
        width: w,
        height: h,
        area_tiles,
        entity_count: checked.len(),
        machine_count,
        beacon_count,
        substation_count,
        roboport_count,
        raw_lp_spm,
        fluid_sat_pct: phys.fluid_sat_pct,
        item_throughput_pct: phys.item_throughput_pct,
        effective_spm,
        total_power_mw,
        incremental_ms_per_tick: inc_ms,
        spm_per_1000_tiles,
        spm_per_gw,
        spm_per_inc_ms,
        di_ips: phys.di_ips,
        belt_ips: phys.belt_ips,
        bot_ips: phys.bot_ips,
        bot_charging_utilization: phys.bot_charging_utilization,
    }
}

#[allow(clippy::too_many_arguments)]
fn zero_grade(
    label: &str,
    violations: Vec<String>,
    width: i32,
    height: i32,
    area_tiles: u64,
    entity_count: usize,
    machine_count: usize,
    beacon_count: usize,
    substation_count: usize,
    roboport_count: usize,
) -> FactoryGrade {
    FactoryGrade {
        label: label.to_string(),
        valid: false,
        violations,
        width,
        height,
        area_tiles,
        entity_count,
        machine_count,
        beacon_count,
        substation_count,
        roboport_count,
        raw_lp_spm: 0.0,
        fluid_sat_pct: 0.0,
        item_throughput_pct: 0.0,
        effective_spm: 0.0,
        total_power_mw: 0.0,
        incremental_ms_per_tick: 0.0,
        spm_per_1000_tiles: 0.0,
        spm_per_gw: 0.0,
        spm_per_inc_ms: 0.0,
        di_ips: 0.0,
        belt_ips: 0.0,
        bot_ips: 0.0,
        bot_charging_utilization: 0.0,
    }
}

/// Returns true if 3D point `a` weakly dominates `b` and strictly beats it in >= 1 axis.
#[inline]
pub fn dominates_3d(a: [f64; 3], b: [f64; 3]) -> bool {
    a[0] >= b[0]
        && a[1] >= b[1]
        && a[2] >= b[2]
        && (a[0] > b[0] || a[1] > b[1] || a[2] > b[2])
}

/// Return indices of non-dominated points (deduplicating identical objective vectors).
pub fn pareto_indices_3d(points: &[[f64; 3]]) -> Vec<usize> {
    let eligible = |p: &[f64; 3]| p.iter().all(|x| x.is_finite() && *x > 0.);
    let mut keep: Vec<usize> = Vec::new();
    for (i, &p) in points.iter().enumerate() {
        if !eligible(&p) || points.iter().any(|q| eligible(q) && dominates_3d(*q, p)) {
            continue;
        }
        // Only another surviving point can suppress a near-duplicate.
        if !keep.iter().any(|&j| (0..3).all(|k| (points[j][k] - p[k]).abs() < 1e-9)) {
            keep.push(i);
        }
    }
    keep
}

/// Exact 3D Hypervolume dominated by `points` above origin `(0, 0, 0)`, normalized by `ideal`.
///
/// Sweep-line over `z` descending while maintaining the exact 2D staircase area in `(x, y)`.
/// Returns a value in `[0.0, 1.0]` when all points lie within `[0, ideal]`.
pub fn normalized_hypervolume_3d(points: &[[f64; 3]], ideal: [f64; 3]) -> f64 {
    if points.is_empty() || ideal[0] <= 0.0 || ideal[1] <= 0.0 || ideal[2] <= 0.0 {
        return 0.0;
    }
    let mut pts: Vec<[f64; 3]> = pareto_indices_3d(points)
        .into_iter()
        .map(|i| {
            let p = points[i];
            [
                (p[0] / ideal[0]).max(0.0),
                (p[1] / ideal[1]).max(0.0),
                (p[2] / ideal[2]).max(0.0),
            ]
        })
        .collect();
    if pts.is_empty() {
        return 0.0;
    }
    // Sort by z descending.
    pts.sort_by(|a, b| b[2].partial_cmp(&a[2]).unwrap_or(std::cmp::Ordering::Equal));

    // Exact 2D staircase area of a set of (x, y) points above (0, 0).
    let area_2d = |xy: &[(f64, f64)]| -> f64 {
        let mut s: Vec<(f64, f64)> = xy.to_vec();
        s.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut area = 0.0;
        let mut max_y = 0.0;
        for (x, y) in s {
            if y > max_y {
                area += x * (y - max_y);
                max_y = y;
            }
        }
        area
    };

    let mut hv = 0.0;
    let mut active_xy: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
    for i in 0..pts.len() {
        active_xy.push((pts[i][0], pts[i][1]));
        let z_hi = pts[i][2];
        let z_lo = if i + 1 < pts.len() { pts[i + 1][2] } else { 0.0 };
        if z_hi > z_lo {
            hv += (z_hi - z_lo) * area_2d(&active_xy);
        }
    }
    hv
}
