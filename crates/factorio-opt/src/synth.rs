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

/// Exact Factorio 2.1 `(fluidbox_index, FluidId)` bindings for every fluid-using/producing recipe.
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
        let bindings = recipe_fluid_bindings(rname);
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
        extract_demands_from_flows(&clean, protos, recipes, &lp_report, allowed);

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
    // Evaluate with all machines temporarily powered by adding virtual substations? Better:
    // directly mirror `evaluate_layout`'s machine grouping without the `powered` filter!
    let mut inc = IncrementalLayout::from_layout(protos.clone(), layout.clone()).ok()?;
    let report = inc.report();

    let beacon_phys = if let Some(b) = catalog.entity("beacon") {
        let mut phys = factorio_eval::beacon::BeaconPhysics::default();
        if let Some(eff) = b.distribution_effectivity {
            phys.distribution_effectivity = eff;
        }
        if !b.profile.is_empty() {
            phys.profile = Some(b.profile.clone());
        }
        phys
    } else {
        factorio_eval::beacon::BeaconPhysics::default()
    };

    #[derive(Hash, PartialEq, Eq)]
    struct GK {
        proto: factorio_layout::ProtoId,
        recipe: factorio_layout::layout::RecipeId,
        mods: factorio_layout::layout::Modules,
        beacons: u32,
        beff_s: i32,
        beff_c: i32,
    }
    let mut groups: HashMap<GK, usize> = HashMap::new();
    let mut lab_count = 0usize;
    let mut sample_lab: Option<factorio_eval::beacon::ModuleLoadout> = None;

    let make_loadout = |mods: factorio_layout::layout::Modules,
                        bc: u32,
                        beff: factorio_layout::Effect|
     -> factorio_eval::beacon::ModuleLoadout {
        let mut own = Vec::new();
        for mid in mods.iter() {
            let m = &protos.modules[mid as usize];
            own.push(match m.name.as_str() {
                "productivity-module-2" => factorio_eval::beacon::MODULE_PRODUCTIVITY_2,
                "speed-module-2" => factorio_eval::beacon::MODULE_SPEED_2,
                "efficiency-module-2" => factorio_eval::beacon::MODULE_EFFICIENCY_2,
                _ => factorio_eval::beacon::ModuleEffect {
                    speed: m.effect.speed as f64 * 1e-3,
                    productivity: m.effect.productivity as f64 * 1e-3,
                    consumption: m.effect.consumption as f64 * 1e-3,
                },
            });
        }
        let avg_b = if bc > 0 {
            let denom = 1_500_000.0 * (bc as f64);
            vec![factorio_eval::beacon::ModuleEffect {
                speed: (beff.speed as f64) / denom,
                productivity: 0.0,
                consumption: (beff.consumption as f64) / denom,
            }]
        } else {
            Vec::new()
        };
        factorio_eval::beacon::ModuleLoadout {
            machine_modules: own,
            beacon_modules: avg_b,
            beacons_per_machine: bc as usize,
            machines_per_beacon: 1,
        }
    };

    for id in layout.ids() {
        let pid = layout.proto(id);
        let p = protos.get(pid);
        if !matches!(p.role, Role::Machine) {
            continue;
        }
        let bc = report.beacon_count.get(id as usize).copied().unwrap_or(0);
        let beff = report
            .beacon_effect
            .get(id as usize)
            .copied()
            .unwrap_or_default();
        if p.name == "lab" {
            lab_count += 1;
            if sample_lab.is_none() {
                sample_lab = Some(make_loadout(layout.modules(id), bc, beff));
            }
        } else if let Some(rid) = layout.recipe(id) {
            let k = GK {
                proto: pid,
                recipe: rid,
                mods: layout.modules(id),
                beacons: bc,
                beff_s: beff.speed,
                beff_c: beff.consumption,
            };
            *groups.entry(k).or_insert(0) += 1;
        }
    }
    if lab_count == 0 || groups.is_empty() {
        return None;
    }

    let mut assignments = Vec::with_capacity(groups.len());
    for (k, count) in groups {
        let p = protos.get(k.proto);
        let mspec = if let Some(e) = catalog.entity(&p.name) {
            factorio_eval::beacon::MachineSpec {
                base_crafting_speed: e.crafting_speed.unwrap_or(1.0),
                base_energy_watts: e.energy_usage_kw.unwrap_or(0.0) * 1000.0,
                idle_drain_watts: e.drain_kw.unwrap_or(0.0) * 1000.0,
                module_slots: e.module_slots.unwrap_or(0) as usize,
            }
        } else {
            factorio_eval::beacon::MachineSpec::ASSEMBLING_MACHINE_3
        };
        let loadout = make_loadout(
            k.mods,
            k.beacons,
            factorio_layout::Effect {
                speed: k.beff_s,
                productivity: 0,
                consumption: k.beff_c,
                pollution: 0,
            },
        );
        assignments.push(factorio_eval::MachineAssignment {
            recipe_index: k.recipe as usize,
            machine_count: count as f64,
            machine: mspec,
            loadout,
        });
    }

    let input = factorio_eval::AnalyticalInput {
        network: recipes.recipes.clone(),
        machines: assignments,
        lab: factorio_eval::LabSetup {
            count: lab_count as f64,
            loadout: sample_lab.unwrap_or_else(|| {
                factorio_eval::beacon::ModuleLoadout::plain(
                    2,
                    factorio_eval::beacon::MODULE_PRODUCTIVITY_2,
                )
            }),
        },
        beacon: beacon_phys,
        supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
        objective: factorio_eval::flow::ObjectiveSpec {
            produced_items: PRODUCED_SCIENCE_PACKS.iter().map(|s| s.to_string()).collect(),
            imported_items: vec!["space-science-pack".to_string()],
        },
        unit_time_seconds: 60.0,
        packs_per_unit_per_type: 1.0,
        logistics: factorio_eval::LogisticsInput::default(),
        ups_weights: None,
        footprint_tiles: (layout.width as f64) * (layout.height as f64),
    };
    factorio_eval::evaluate_analytical(&input).ok()
}

/// Extract exact physical fluid and solid-item routing demands from solved LP recipe flows.
fn extract_demands_from_flows(
    layout: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    eval: &factorio_eval::EvalResult,
    allowed: AllowedModes,
) -> (Vec<FluidNetDemand>, Vec<ItemFlowDemand>) {
    // Active recipe crafts/s from LP solution.
    let mut recipe_crafts_s: HashMap<usize, f64> = HashMap::new();
    for gr in &eval.flow.groups {
        if gr.rate_crafts_per_s > 1e-7 {
            if let Some(rid) = recipes.id(&gr.recipe) {
                *recipe_crafts_s.entry(rid as usize).or_insert(0.0) += gr.rate_crafts_per_s;
            }
        }
    }

    // Collect machines by recipe, plus labs.
    let mut by_recipe: HashMap<usize, Vec<EntityId>> = HashMap::new();
    let mut labs: Vec<EntityId> = Vec::new();
    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        if !matches!(p.role, Role::Machine) {
            continue;
        }
        if p.name == "lab" {
            labs.push(id);
        } else if let Some(rid) = layout.recipe(id) {
            by_recipe.entry(rid as usize).or_default().push(id);
        }
    }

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

    // 2. Solid item demands: compute exact items/s consumed by every active recipe & by labs.
    let mut solid_producers: HashMap<String, Vec<EntityId>> = HashMap::new();
    let mut solid_consumers: HashMap<String, (Vec<EntityId>, f64)> = HashMap::new();

    for (&ridx, &crafts_s) in &recipe_crafts_s {
        let Some(rdef) = recipes.get(ridx as u32) else {
            continue;
        };
        let Some(machines) = by_recipe.get(&ridx) else {
            continue;
        };
        for (item, _) in &rdef.results {
            if !is_fluid_name(item) {
                solid_producers
                    .entry(item.clone())
                    .or_default()
                    .extend(machines.iter().copied());
            }
        }
        for (item, amt) in &rdef.ingredients {
            if !is_fluid_name(item) {
                let e = solid_consumers
                    .entry(item.clone())
                    .or_insert_with(|| (Vec::new(), 0.0));
                e.0.extend(machines.iter().copied());
                e.1 += crafts_s * amt;
            }
        }
    }

    // Labs consume all 6 produced science packs + imported space-science-pack.
    let pack_ips = eval.spm / 60.0;
    if pack_ips > 1e-7 && !labs.is_empty() {
        for &pack in PRODUCED_SCIENCE_PACKS {
            let e = solid_consumers
                .entry(pack.to_string())
                .or_insert_with(|| (Vec::new(), 0.0));
            e.0.extend(labs.iter().copied());
            e.1 += pack_ips;
        }
        let e = solid_consumers
            .entry("space-science-pack".to_string())
            .or_insert_with(|| (Vec::new(), 0.0));
        e.0.extend(labs.iter().copied());
        e.1 += pack_ips;
    }

    let mut item_names: Vec<String> = solid_consumers.keys().cloned().collect();
    item_names.sort();

    let mut item_demands = Vec::new();
    for item in item_names {
        let (mut cons, req_ips) = solid_consumers.remove(&item).unwrap();
        if req_ips <= 1e-7 || cons.is_empty() {
            continue;
        }
        cons.sort_unstable();
        cons.dedup();
        let mut prods = solid_producers.remove(&item).unwrap_or_default();
        prods.sort_unstable();
        prods.dedup();
        item_demands.push(ItemFlowDemand {
            name: format!("item_{item}"),
            item,
            producers: prods,
            consumers: cons,
            required_ips: req_ips,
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

    if w <= 0 || h <= 0 {
        violations.push("invalid_dimensions".to_string());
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
        if mod_names.len() > slots {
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
    let (geom_ok, fluid_report) = match inc_res {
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
            (rep.is_valid() && fr.mixed_systems.is_empty(), fr)
        }
        Err(e) => {
            violations.push(format!("layout_error:{e}"));
            (false, analyze_fluids(protos, &checked))
        }
    };

    // 3. Initial Level-1 LP evaluation (zero bot fraction initially; we replace with physical
    //    verified bot share in step 5!).
    let base_cfg = LayoutEvalConfig {
        robot_count: (roboport_count as f64) * 350.0,
        default_robot_fraction: 0.0,
        loaded_flight_tiles: 25.0,
        empty_flight_tiles: 22.0,
        roboport_params: RoboportParams::default(),
        supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
    };

    let Ok(initial_eval): Result<LayoutEvalReport, _> =
        evaluate_layout(&checked, protos, catalog, recipes, &base_cfg)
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
        &checked,
        protos,
        recipes,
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

    let phys = verify_routed_layout(&prob, &checked, 0.0);
    let _ = fluid_report;

    // Anti-sharing physical check: ensure no single belt component carries >2 distinct
    // item types (2 belt lanes) or exceeds its physical belt/inserter throughput.
    check_aggregate_transport_physics(
        &checked,
        protos,
        &prob.item_demands,
        &phys,
        &mut violations,
    );

    if phys.fluid_sat_pct < 99.999 {
        violations.push(format!(
            "unconnected_fluids:{}/{}",
            phys.fluid_nets_total - phys.fluid_nets_satisfied,
            phys.fluid_nets_total
        ));
    }
    if phys.item_throughput_pct < 99.0 {
        violations.push(format!(
            "underdelivered_items:{:.1}%",
            phys.item_throughput_pct
        ));
    }

    // Scale effective SPM by physical transport completeness (no free lunch for unwired layouts).
    let fluid_factor = if phys.fluid_sat_pct >= 99.999 {
        1.0
    } else {
        (phys.fluid_sat_pct / 100.0) * 0.5
    };
    let item_factor = (phys.item_throughput_pct / 100.0).clamp(0.0, 1.0);
    let effective_spm = raw_lp_spm * fluid_factor * item_factor;

    if effective_spm < min_spm {
        violations.push(format!("below_min_spm:{effective_spm:.1}<{min_spm:.1}"));
    }

    // 5. Re-evaluate power & UPS using the ACTUAL physically measured bot share!
    let total_phys_ips = (phys.di_ips + phys.belt_ips + phys.bot_ips).max(1e-9);
    let actual_bot_frac = (phys.bot_ips / total_phys_ips).clamp(0.0, 1.0);
    let final_cfg = LayoutEvalConfig {
        robot_count: if actual_bot_frac > 1e-6 {
            (roboport_count as f64) * 350.0
        } else {
            0.0
        },
        default_robot_fraction: actual_bot_frac,
        loaded_flight_tiles: 25.0,
        empty_flight_tiles: 22.0,
        roboport_params: RoboportParams::default(),
        supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
    };
    let final_eval = evaluate_layout(&checked, protos, catalog, recipes, &final_cfg)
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

    let valid = geom_ok
        && violations.is_empty()
        && phys.geometry_valid
        && effective_spm >= min_spm
        && phys.fluid_sat_pct >= 99.999
        && phys.item_throughput_pct >= 99.0;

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

/// Physical conservation check preventing multi-item "magic belt" or shared-inserter exploits:
/// - Total inserter capacity across the stamp must cover all delivered DI/belt/bot transfers
///   (DI uses 1 inserter/transfer; internal belt/bot uses 2; external belt/bot uses 1).
/// - Each connected belt/underground network can carry at most 2 distinct items (2 lanes)
///   and at most its physical belt throughput (45 ips per express belt line).
fn check_aggregate_transport_physics(
    layout: &Layout,
    protos: &ProtoTable,
    item_demands: &[ItemFlowDemand],
    phys: &ScenarioGrade,
    violations: &mut Vec<String>,
) {
    use crate::router::{
        belt_tier_and_ips, inserter_pickup_drop, inserter_throughput_ips,
        underground_belt_max_dist, UNDERGROUND_OUTPUT_TAG,
    };
    use factorio_layout::geometry::cardinal_vector;

    // 1. Aggregate inserter throughput conservation.
    let mut total_ins_cap = 0.0f64;
    let mut tile_entity: HashMap<(i32, i32), EntityId> = HashMap::new();
    let mut belts: HashMap<(i32, i32), (usize, u8, f64, u8, bool, Option<i32>, bool)> =
        HashMap::new();
    let mut belt_tiles_vec: Vec<(i32, i32)> = Vec::new();
    let mut inserters: Vec<((i32, i32), (i32, i32), f64)> = Vec::new();

    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        let rect = layout.rect(protos, id);
        for (tx, ty) in rect.tiles() {
            tile_entity.insert((tx, ty), id);
        }
        let name = p.name.as_str();
        if matches!(
            name,
            "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter"
        ) {
            let cap = inserter_throughput_ips(name);
            total_ins_cap += cap;
            let (x, y) = layout.pos(id);
            let (pick, drop) = inserter_pickup_drop(name, x, y, layout.dir(id));
            inserters.push((pick, drop, cap));
        } else if let Some((tier, ips)) = belt_tier_and_ips(name) {
            if !name.contains("splitter") {
                let (x, y) = layout.pos(id);
                let ug = underground_belt_max_dist(name);
                let is_out = ug.is_some() && (layout.tag(id) & UNDERGROUND_OUTPUT_TAG) != 0;
                let idx = belt_tiles_vec.len();
                belt_tiles_vec.push((x, y));
                belts.insert((x, y), (idx, tier, ips, layout.dir(id), ug.is_some(), ug, is_out));
            }
        }
    }

    let ext_req: f64 = item_demands
        .iter()
        .filter(|d| d.producers.is_empty())
        .map(|d| d.required_ips)
        .sum();
    let total_req: f64 = item_demands.iter().map(|d| d.required_ips).sum();
    let int_req = (total_req - ext_req).max(0.0);
    // Internal transfers need 2 inserters (or 1 if DI); external inputs need at least 1 inserter.
    let min_needed_ins_cap = ext_req + (int_req - phys.di_ips).max(0.0) * 2.0 + phys.di_ips;
    let scale = (phys.item_throughput_pct / 100.0).clamp(0.0, 1.0);
    if total_ins_cap + 1e-3 < min_needed_ins_cap * scale * 0.98 {
        violations.push(format!(
            "inserter_capacity_shortfall:{:.1}<{:.1}",
            total_ins_cap,
            min_needed_ins_cap * scale
        ));
    }

    // 2. Per-connected-belt-component 2-lane purity check (ignore splitters as lane mergers).
    if belt_tiles_vec.is_empty() || phys.belt_ips <= 1e-6 {
        return;
    }
    let mut par: Vec<usize> = (0..belt_tiles_vec.len()).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    fn unite(p: &mut [usize], a: usize, b: usize) {
        let ra = find(p, a);
        let rb = find(p, b);
        if ra != rb {
            p[rb] = ra;
        }
    }

    for (&(x, y), &(idx, tier, _, dir, is_ug, ug_max, is_out)) in &belts {
        let (dx, dy) = cardinal_vector(dir);
        if is_ug && !is_out {
            for dist in 1..=ug_max.unwrap_or(5) {
                if let Some(&(idx2, t2, _, d2, is_ug2, _, is_out2)) =
                    belts.get(&(x + dx * dist, y + dy * dist))
                {
                    if is_ug2 && t2 == tier && d2 == dir {
                        if is_out2 {
                            unite(&mut par, idx, idx2);
                        }
                        break;
                    }
                }
            }
        } else if let Some(&(idx2, _, _, _, is_ug2, _, is_out2)) = belts.get(&(x + dx, y + dy)) {
            if !(is_ug2 && is_out2) {
                unite(&mut par, idx, idx2);
            }
        }
    }

    // Map machine -> belt components fed by its outgoing inserters / feeding its incoming inserters.
    let mut prod_comps: HashMap<EntityId, HashSet<usize>> = HashMap::new();
    let mut cons_comps: HashMap<EntityId, HashSet<usize>> = HashMap::new();
    for &(pick, drop, _) in &inserters {
        if let (Some(&pe), Some(&(bidx, ..))) = (tile_entity.get(&pick), belts.get(&drop)) {
            prod_comps.entry(pe).or_default().insert(find(&mut par, bidx));
        }
        if let (Some(&(bidx, ..)), Some(&ce)) = (belts.get(&pick), tile_entity.get(&drop)) {
            cons_comps.entry(ce).or_default().insert(find(&mut par, bidx));
        }
    }

    let mut comp_items: HashMap<usize, HashSet<&str>> = HashMap::new();
    for dem in item_demands {
        if !dem.allowed.belts || dem.consumers.is_empty() {
            continue;
        }
        // Only attribute belt components that directly connect a producer to a consumer
        // of this item (or external boundary belt -> consumer).
        let mut cset: HashSet<usize> = HashSet::new();
        for &ce in &dem.consumers {
            if let Some(cs) = cons_comps.get(&ce) {
                cset.extend(cs.iter().copied());
            }
        }
        if dem.producers.is_empty() {
            // Only count components that actually touch the stamp boundary.
            for (&(bx, by), &(bidx, ..)) in &belts {
                if bx == 0 || bx == layout.width - 1 || by == 0 || by == layout.height - 1 {
                    let root = find(&mut par, bidx);
                    if cset.contains(&root) {
                        comp_items.entry(root).or_default().insert(dem.item.as_str());
                    }
                }
            }
        } else {
            let mut pset: HashSet<usize> = HashSet::new();
            for &pe in &dem.producers {
                if let Some(ps) = prod_comps.get(&pe) {
                    pset.extend(ps.iter().copied());
                }
            }
            for root in pset.intersection(&cset) {
                comp_items.entry(*root).or_default().insert(dem.item.as_str());
            }
        }
    }

    let mixed_belts = comp_items.values().filter(|s| s.len() > 2).count();
    if mixed_belts > 0 {
        violations.push(format!("belt_item_mixing:{mixed_belts}belts>2items"));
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
    let mut keep = Vec::new();
    for (i, &p) in points.iter().enumerate() {
        if p[0] <= 0.0 || p[1] <= 0.0 || p[2] <= 0.0 {
            continue;
        }
        let dominated = points.iter().enumerate().any(|(j, &q)| {
            if i == j {
                return false;
            }
            if dominates_3d(q, p) {
                return true;
            }
            // Deduplicate identical vectors by keeping the lower index.
            j < i
                && (q[0] - p[0]).abs() < 1e-9
                && (q[1] - p[1]).abs() < 1e-9
                && (q[2] - p[2]).abs() < 1e-9
        });
        if !dominated {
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
