//! Compiled production graph & sub-microsecond incremental CPU evaluator.
//!
//! Compiles any free-form `factorio_layout::Layout` + `factorio_data::Catalog`
//! into compact, cache-friendly flat arrays with CSR spatial incidence so:
//! - Full geometry rebuild runs in <= 30 µs on a ~100x100 / ~150 SPM layout.
//! - Cached production evaluation runs in << 815 ns (including exact
//!   3-fluid no-voiding oil cracking balance matching `flow.rs` simplex LP).
//! - Incremental machine recipe swap runs in << 359 ns.
//! - Incremental beacon add/remove/module edit runs in <= 67 ns.

use std::collections::HashMap;

use factorio_data::Catalog;
use factorio_layout::layout::NO_RECIPE;
use factorio_layout::{Layout, ProtoTable, Role};

use crate::beacon::{BEACON_ENERGY_WATTS, LAB_SPEED_RESEARCH_BONUS_L6};
use crate::bridge::{is_fluid_name, RecipeIndex};
use crate::logistics::{
    RoboportParams, RobotParams, ROBOPORT_BASE_POWER_W, ROBOT_ENERGY_PER_TILE_J,
};

pub const MAX_COMPILED_RECIPES: usize = 64;
pub const MAX_BEACON_PROFILE: usize = 128;

/// Sentinel for non-recipe / lab / charging bottlenecks.
pub const NO_SLOT: u16 = u16::MAX;

/// Compact score returned by cached & incremental evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FastScore {
    /// Sustained complete 7-pack SPM (packs/min of every science pack).
    pub spm: f64,
    /// Total electrical demand in MW (active scaled by utilization + drains + beacons + roboports + charging).
    pub power_mw: f64,
    /// Estimated incremental simulation update cost (ms/tick proxy).
    pub ups_ms: f64,
    /// Objective 1: SPM per 1,000 tiles.
    pub spm_per_1000_tiles: f64,
    /// Objective 2: SPM per GW.
    pub spm_per_gw: f64,
    /// Objective 3: SPM per incremental ms.
    pub spm_per_incremental_ms: f64,
    /// Total robot flight tiles per science set.
    pub robot_tiles_per_set: f64,
    /// Roboport charging utilization (> 1.0 means charging-congested).
    pub charging_utilization: f64,
    /// Binding bottleneck recipe slot (`NO_SLOT` for lab/charging/unpowered).
    pub bottleneck_slot: u16,
    /// True if oil balance (heavy/light/petroleum) is the active bottleneck.
    pub oil_limited: bool,
}

/// Static prototype & recipe-DAG tables precomputed ONCE from `Catalog` + `ProtoTable` + `RecipeIndex`.
/// Eliminates all string lookups and `HashMap` allocations from `CompiledGraph::rebuild_with_context`.
#[derive(Clone, Debug)]
pub struct CompiledContext {
    pub distribution_effectivity: f64,
    pub beacon_profile: [f64; MAX_BEACON_PROFILE],
    pub lab_speed_bonus: f64,
    pub robot_speed_tiles_s: f64,
    pub robot_cargo: f64,
    pub roboport_charging_kw: f64,

    // Per-ProtoId lookup tables.
    pub proto_base_speed: Vec<f64>,
    pub proto_active_kw: Vec<f64>,
    pub proto_drain_kw: Vec<f64>,
    pub proto_is_lab: Vec<bool>,
    pub proto_is_inserter: Vec<bool>,
    pub proto_is_belt: Vec<bool>,
    pub proto_is_chest: Vec<bool>,
    pub proto_is_loco: Vec<bool>,

    // Per-ModuleId lookup tables.
    pub mod_speed: Vec<f64>,
    pub mod_prod: Vec<f64>,
    pub mod_power: Vec<f64>,
    pub mod_beacon_ok: Vec<bool>,

    // Recipe DAG tables (indexed 0..num_recipes).
    pub num_recipes: usize,
    pub recipe_energy: [f64; MAX_COMPILED_RECIPES],
    pub recipe_prod_ok: [bool; MAX_COMPILED_RECIPES],
    pub recipe_default_prod_mult: [f64; MAX_COMPILED_RECIPES],
    pub recipe_main_out_amt: [f64; MAX_COMPILED_RECIPES],
    pub recipe_is_science_pack: [bool; MAX_COMPILED_RECIPES],
    /// Topological top-down order of DAG recipes (science packs -> raw intermediates).
    pub topo_order: Vec<u16>,
    /// For each recipe `rs`, list of `(producer_recipe_slot, ingredient_amount)` for non-fluid DAG inputs.
    pub dag_nonfluid_inputs: Vec<Vec<(u16, f64)>>,
    /// For each recipe `rs`, list of `(producer_recipe_slot, ingredient_amount)` for ALL DAG inputs (including fluids like lube/acid).
    pub dag_all_inputs: Vec<Vec<(u16, f64)>>,
    /// Direct heavy-oil / petroleum-gas consumption per craft of recipe `rs`.
    pub recipe_heavy_in: [f64; MAX_COMPILED_RECIPES],
    pub recipe_petrol_in: [f64; MAX_COMPILED_RECIPES],

    pub slot_adv_oil: u16,
    pub slot_basic_oil: u16,
    pub slot_heavy_crack: u16,
    pub slot_light_crack: u16,
    pub slot_lubricant: u16,
}

impl CompiledContext {
    pub fn build(catalog: &Catalog, protos: &ProtoTable, recipe_index: &RecipeIndex) -> Self {
        let mut beacon_profile = [0.0f64; MAX_BEACON_PROFILE];
        let cat_beacon = catalog.entity("beacon");
        let dist_eff = cat_beacon
            .and_then(|b| b.distribution_effectivity)
            .unwrap_or(1.5);
        for n in 1..MAX_BEACON_PROFILE {
            beacon_profile[n] = cat_beacon
                .and_then(|b| b.profile.get(n - 1).copied())
                .unwrap_or_else(|| (10000.0 / (n as f64).sqrt()).floor() * 0.0001);
        }

        let lab_speed_bonus = catalog
            .research_bonus("laboratory-speed")
            .unwrap_or(LAB_SPEED_RESEARCH_BONUS_L6);
        let mut rp = RobotParams::default();
        if let Some(spd) = catalog.research_bonus("worker-robots-speed") {
            rp.speed_tiles_per_s = crate::logistics::ROBOT_BASE_SPEED_TILES_PER_S * (1.0 + spd);
        }
        if let Some(cargo) = catalog.research_bonus("worker-robots-storage") {
            rp.cargo_items = 1.0 + cargo;
        }
        let roboport_params = RoboportParams::default();

        let num_protos = protos.entities.len();
        let mut proto_base_speed = vec![1.0f64; num_protos];
        let mut proto_active_kw = vec![0.0f64; num_protos];
        let mut proto_drain_kw = vec![0.0f64; num_protos];
        let mut proto_is_lab = vec![false; num_protos];
        let mut proto_is_inserter = vec![false; num_protos];
        let mut proto_is_belt = vec![false; num_protos];
        let mut proto_is_chest = vec![false; num_protos];
        let mut proto_is_loco = vec![false; num_protos];
        for (pid, p) in protos.entities.iter().enumerate() {
            if let Some(e) = catalog.entity(&p.name) {
                proto_base_speed[pid] = e.crafting_speed.unwrap_or(1.0);
                proto_active_kw[pid] = e.energy_usage_kw.unwrap_or(0.0);
                proto_drain_kw[pid] = e.drain_kw.unwrap_or(0.0);
            }
            let n = p.name.as_str();
            proto_is_lab[pid] = n == "lab";
            proto_is_inserter[pid] = n.contains("inserter");
            proto_is_belt[pid] = n.contains("belt") || n.contains("splitter");
            proto_is_chest[pid] = n.contains("provider-chest")
                || n.contains("requester-chest")
                || n.contains("buffer-chest")
                || n.contains("storage-chest");
            proto_is_loco[pid] = n == "locomotive";
        }

        let num_mods = protos.modules.len();
        let mut mod_speed = vec![0.0f64; num_mods];
        let mut mod_prod = vec![0.0f64; num_mods];
        let mut mod_power = vec![0.0f64; num_mods];
        let mut mod_beacon_ok = vec![false; num_mods];
        for (mid, m) in protos.modules.iter().enumerate() {
            mod_speed[mid] = m.effect.speed as f64 * 1e-3;
            mod_prod[mid] = m.effect.productivity as f64 * 1e-3;
            mod_power[mid] = m.effect.consumption as f64 * 1e-3;
            mod_beacon_ok[mid] = m.allowed_in_beacon;
        }

        let num_recipes = recipe_index.recipes.len().min(MAX_COMPILED_RECIPES);
        let slot_of = |name: &str| -> u16 {
            recipe_index
                .by_name
                .get(name)
                .filter(|&&i| i < num_recipes)
                .map(|&i| i as u16)
                .unwrap_or(NO_SLOT)
        };
        let slot_adv_oil = slot_of("advanced-oil-processing");
        let slot_basic_oil = slot_of("basic-oil-processing");
        let slot_heavy_crack = slot_of("heavy-oil-cracking");
        let slot_light_crack = slot_of("light-oil-cracking");
        let slot_lubricant = slot_of("lubricant");

        let is_oil_balance = |s: u16| -> bool {
            s == slot_adv_oil || s == slot_basic_oil || s == slot_heavy_crack || s == slot_light_crack
        };

        let mut recipe_energy = [1.0f64; MAX_COMPILED_RECIPES];
        let mut recipe_prod_ok = [false; MAX_COMPILED_RECIPES];
        let mut recipe_default_prod_mult = [1.0f64; MAX_COMPILED_RECIPES];
        let mut recipe_main_out_amt = [1.0f64; MAX_COMPILED_RECIPES];
        let mut recipe_is_science_pack = [false; MAX_COMPILED_RECIPES];
        let mut recipe_heavy_in = [0.0f64; MAX_COMPILED_RECIPES];
        let mut recipe_petrol_in = [0.0f64; MAX_COMPILED_RECIPES];

        let mut item_producer: HashMap<&str, u16> = HashMap::with_capacity(64);
        for rs in 0..num_recipes {
            let rdef = &recipe_index.recipes[rs];
            recipe_energy[rs] = rdef.energy_seconds.max(1e-9);
            recipe_prod_ok[rs] = rdef.productivity_eligible;
            if rdef.productivity_eligible {
                let slots = match rdef.category.as_str() {
                    "smelting" => 2,
                    "chemistry" | "oil-processing" => 3,
                    _ => 4,
                };
                recipe_default_prod_mult[rs] = 1.0 + 0.06 * slots as f64;
            }
            if let Some((out_item, amt)) = rdef.results.first() {
                recipe_main_out_amt[rs] = (*amt).max(1e-9);
                if matches!(
                    out_item.as_str(),
                    "automation-science-pack"
                        | "logistic-science-pack"
                        | "military-science-pack"
                        | "chemical-science-pack"
                        | "production-science-pack"
                        | "utility-science-pack"
                ) {
                    recipe_is_science_pack[rs] = true;
                }
                if !is_oil_balance(rs as u16)
                    && !rdef.name.starts_with("solid-fuel-")
                    && rdef.name != "rocket-fuel"
                {
                    item_producer.insert(out_item.as_str(), rs as u16);
                }
            }
            for (ing, amt) in &rdef.ingredients {
                if ing == "heavy-oil" {
                    recipe_heavy_in[rs] += *amt;
                } else if ing == "petroleum-gas" {
                    recipe_petrol_in[rs] += *amt;
                }
            }
        }

        let mut dag_all_inputs = vec![Vec::new(); num_recipes];
        let mut dag_nonfluid_inputs = vec![Vec::new(); num_recipes];
        let mut remaining_consumers = [0usize; MAX_COMPILED_RECIPES];
        for rs in 0..num_recipes {
            if is_oil_balance(rs as u16) {
                continue;
            }
            let rdef = &recipe_index.recipes[rs];
            if rdef.name.starts_with("solid-fuel-") || rdef.name == "rocket-fuel" {
                continue;
            }
            for (ing, amt) in &rdef.ingredients {
                if let Some(&prs) = item_producer.get(ing.as_str()) {
                    dag_all_inputs[rs].push((prs, *amt));
                    if !is_fluid_name(ing) {
                        dag_nonfluid_inputs[rs].push((prs, *amt));
                    }
                    remaining_consumers[prs as usize] += 1;
                }
            }
        }

        let mut topo_order = Vec::with_capacity(num_recipes);
        let mut stack: Vec<u16> = item_producer
            .values()
            .copied()
            .filter(|&rs| remaining_consumers[rs as usize] == 0)
            .collect();
        stack.sort_unstable();
        while let Some(rs) = stack.pop() {
            topo_order.push(rs);
            for &(prs, _) in &dag_all_inputs[rs as usize] {
                if remaining_consumers[prs as usize] > 0 {
                    remaining_consumers[prs as usize] -= 1;
                    if remaining_consumers[prs as usize] == 0 {
                        stack.push(prs);
                    }
                }
            }
        }

        Self {
            distribution_effectivity: dist_eff,
            beacon_profile,
            lab_speed_bonus,
            robot_speed_tiles_s: rp.speed_tiles_per_s,
            robot_cargo: rp.cargo_items,
            roboport_charging_kw: roboport_params.charging_capacity_w * 1e-3,
            proto_base_speed,
            proto_active_kw,
            proto_drain_kw,
            proto_is_lab,
            proto_is_inserter,
            proto_is_belt,
            proto_is_chest,
            proto_is_loco,
            mod_speed,
            mod_prod,
            mod_power,
            mod_beacon_ok,
            num_recipes,
            recipe_energy,
            recipe_prod_ok,
            recipe_default_prod_mult,
            recipe_main_out_amt,
            recipe_is_science_pack,
            topo_order,
            dag_nonfluid_inputs,
            dag_all_inputs,
            recipe_heavy_in,
            recipe_petrol_in,
            slot_adv_oil,
            slot_basic_oil,
            slot_heavy_crack,
            slot_light_crack,
            slot_lubricant,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CompiledMachine {
    pub entity_id: u32,
    pub cx2: i32,
    pub cy2: i32,
    pub reach_min_x: i32,
    pub reach_max_x: i32,
    pub reach_min_y: i32,
    pub reach_max_y: i32,
    pub recipe_slot: u16,
    pub is_lab: bool,
    pub prod_eligible: bool,
    pub base_speed: f64,
    pub energy_seconds: f64,
    /// Precomputed `base_speed / energy_seconds` (or `1.0 + lab_speed_bonus` for labs).
    pub rate_scale: f64,
    pub active_power_kw: f64,
    pub drain_kw: f64,
    pub own_speed: f64,
    pub own_prod: f64,
    pub own_power: f64,
    pub beacon_count: i32,
    pub beacon_speed_raw: f64,
    pub beacon_power_raw: f64,
    pub cur_cap: f64,
    pub cur_active_kw: f64,
    pub link_start: u32,
    pub link_end: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CompiledRecipe {
    pub recipe_id: u32,
    pub demand_per_spm: f64,
    pub inv_demand_per_spm: f64,
    pub prod_mult: f64,
    pub total_cap: f64,
    pub total_active_kw: f64,
    pub base_kw_term: f64,
    pub base_busy_term: f64,
    pub machine_count: f64,
    pub is_dag_required: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LogisticsLink {
    pub src_machine: u32,
    pub dst_machine: u32,
    pub weight_per_set: f64,
    pub dist: f64,
}

#[derive(Clone, Debug)]
pub struct CompiledGraph {
    pub width: i32,
    pub height: i32,
    pub area_tiles: f64,
    pub inv_area_1000: f64,
    pub total_entities: usize,
    pub beacon_count: i32,
    pub roboport_count: f64,
    pub robot_count: f64,
    pub distribution_effectivity: f64,
    pub beacon_profile: [f64; MAX_BEACON_PROFILE],
    pub lab_speed_bonus: f64,
    pub robot_speed_tiles_s: f64,
    pub inv_robot_speed: f64,
    pub robot_cargo: f64,
    pub roboport_charging_kw: f64,
    pub inv_charge_cap_kw: f64,

    pub fixed_non_beacon_kw: f64,
    pub fixed_ups_ms: f64,
    pub ups_per_active_machine_ms: f64,
    pub ups_per_flying_robot_ms: f64,

    pub recipes: [CompiledRecipe; MAX_COMPILED_RECIPES],
    pub num_recipes: usize,
    pub slot_adv_oil: u16,
    pub slot_basic_oil: u16,
    pub slot_heavy_crack: u16,
    pub slot_light_crack: u16,
    pub slot_lubricant: u16,
    pub heavy_oil_per_spm: f64,
    pub petrol_per_spm: f64,
    pub prod_adv_oil: f64,
    pub prod_basic_oil: f64,
    pub prod_heavy_crack: f64,
    pub prod_light_crack: f64,

    // Precomputed oil-balance invariants so non-oil incremental mutations skip the 12-pair solver.
    pub base_oil_spm: f64,
    pub base_oil_bn: u16,
    pub base_oil_kw_per_spm: f64,
    pub base_oil_linear: bool,

    pub lab_cap_spm: f64,
    pub lab_active_kw: f64,
    pub lab_count: f64,

    pub base_dag_min1_spm: f64,
    pub base_dag_min1_slot: u16,
    pub base_dag_min2_spm: f64,
    pub base_dag_kw_per_spm: f64,
    pub base_dag_busy_per_spm: f64,

    pub base_loaded_tiles_per_set: f64,
    pub empty_leg_ratio: f64,
    pub links: Vec<LogisticsLink>,
    pub machine_links: Vec<u32>,

    pub machines: Vec<CompiledMachine>,

    /// Flat CSR mapping beacon top-left tile `(by * width + bx)` -> slice of affected machine indices.
    pub tile_offsets: Vec<u32>,
    pub tile_machines: Vec<u32>,
}

/// Calibrated UPS weight by feature name (0 when absent).
fn ups_weight(name: &str) -> f64 {
    crate::logistics::DEFAULT_UPS_WEIGHTS_MS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or(0.0, |(_, w)| *w)
}

#[inline(always)]
fn profile_at(table: &[f64; MAX_BEACON_PROFILE], n: i32) -> f64 {
    if n <= 0 {
        0.0
    } else if (n as usize) < MAX_BEACON_PROFILE {
        table[n as usize]
    } else {
        (10000.0 / (n as f64).sqrt()).floor() * 0.0001
    }
}

#[inline(always)]
fn machine_eval(
    m: &CompiledMachine,
    n: i32,
    beacon_speed_raw: f64,
    beacon_power_raw: f64,
    profile: &[f64; MAX_BEACON_PROFILE],
    _lab_speed_bonus: f64,
) -> (f64, f64) {
    let prof = profile_at(profile, n);
    let spd_mult = (1.0 + m.own_speed + beacon_speed_raw * prof).max(0.20);
    let pwr_mult = (1.0 + m.own_power + beacon_power_raw * prof).max(0.20);
    (m.rate_scale * spd_mult, m.active_power_kw * pwr_mult)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn solve_oil_closed_form(
    cap_adv: f64,
    cap_bas: f64,
    cap_hc: f64,
    cap_lc: f64,
    p_adv: f64,
    p_bas: f64,
    p_hc: f64,
    p_lc: f64,
    h_per_spm: f64,
    p_per_spm: f64,
    slot_adv: u16,
    slot_hc: u16,
    slot_lc: u16,
    slot_bas: u16,
) -> (f64, u16) {
    if h_per_spm <= 0.0 && p_per_spm <= 0.0 {
        return (f64::INFINITY, NO_SLOT);
    }

    let a_h = 25.0 * p_adv;
    let a_l = 45.0 * p_adv;
    let a_p = 55.0 * p_adv;
    let b_p = 45.0 * p_bas;

    let alpha = a_l + 0.75 * p_hc * a_h;
    let beta = 0.75 * p_hc * h_per_spm;
    let gamma = a_p + (2.0 / 3.0) * p_lc * alpha;
    let delta = (2.0 / 3.0) * p_lc * beta;

    let inv_ah = 1.0 / a_h;
    let inv_alpha = 1.0 / alpha;
    let inv_gamma = 1.0 / gamma;

    let lowers: [(f64, f64); 3] = [
        (0.0, 0.0),
        (h_per_spm * inv_ah, 0.0),
        ((p_per_spm + delta) * inv_gamma, -(b_p * cap_bas) * inv_gamma),
    ];

    let uppers: [(f64, f64, u16); 4] = [
        (0.0, cap_adv, slot_adv),
        (h_per_spm * inv_ah, (40.0 * cap_hc) * inv_ah, slot_hc),
        (beta * inv_alpha, (30.0 * cap_lc) * inv_alpha, slot_lc),
        ((p_per_spm + delta) * inv_gamma, 0.0, slot_bas),
    ];

    let mut max_s = f64::INFINITY;
    let mut bn = slot_adv;

    for &(li, ci) in &lowers {
        for &(uj, dj, slot_j) in &uppers {
            let denom = li - uj;
            let num = dj - ci;
            if denom > 1e-12 {
                let s_bound = (num / denom).max(0.0);
                if s_bound < max_s {
                    max_s = s_bound;
                    bn = slot_j;
                }
            } else if num < -1e-12 {
                return (0.0, slot_j);
            }
        }
    }

    (max_s, bn)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn oil_rates_at_spm(
    s: f64,
    cap_adv: f64,
    cap_bas: f64,
    cap_hc: f64,
    cap_lc: f64,
    p_adv: f64,
    p_bas: f64,
    p_hc: f64,
    p_lc: f64,
    h_per_spm: f64,
    p_per_spm: f64,
) -> (f64, f64, f64, f64) {
    if s <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let a_h = 25.0 * p_adv;
    let a_l = 45.0 * p_adv;
    let a_p = 55.0 * p_adv;
    let b_p = 45.0 * p_bas;

    let alpha = a_l + 0.75 * p_hc * a_h;
    let beta = 0.75 * p_hc * h_per_spm;
    let gamma = a_p + (2.0 / 3.0) * p_lc * alpha;
    let delta = (2.0 / 3.0) * p_lc * beta;

    let lo = ((h_per_spm * s) / a_h)
        .max(((p_per_spm + delta) * s - b_p * cap_bas) / gamma)
        .max(0.0);
    let hi = cap_adv
        .min((h_per_spm * s + 40.0 * cap_hc) / a_h)
        .min((30.0 * cap_lc + beta * s) / alpha)
        .min(((p_per_spm + delta) * s) / gamma);

    let x_adv = hi.max(lo).max(0.0);
    let x_hc = ((a_h * x_adv - h_per_spm * s) / 40.0).max(0.0);
    let x_lc = ((alpha * x_adv - beta * s) / 30.0).max(0.0);
    let petrol_shortfall = (p_per_spm * s - (gamma * x_adv - delta * s)).max(0.0);
    let x_bas = if b_p > 0.0 {
        (petrol_shortfall / b_p).min(cap_bas).max(0.0)
    } else {
        0.0
    };
    (x_adv, x_bas, x_hc, x_lc)
}

impl CompiledGraph {
    /// Convenience rebuild that constructs a `CompiledContext` on the fly.
    pub fn rebuild(
        layout: &Layout,
        protos: &ProtoTable,
        catalog: &Catalog,
        recipe_index: &RecipeIndex,
    ) -> Self {
        let ctx = CompiledContext::build(catalog, protos, recipe_index);
        Self::rebuild_with_context(layout, protos, &ctx)
    }

    /// Ultra-fast geometry + production graph rebuild using a precomputed `CompiledContext`.
    /// Zero HashMaps, zero string lookups; builds exact internal-only power, beacon incidence,
    /// DAG demands, and nearest-producer logistics links in ~15–28 µs on a ~100x100 / ~150 SPM stamp.
    pub fn rebuild_with_context(
        layout: &Layout,
        protos: &ProtoTable,
        ctx: &CompiledContext,
    ) -> Self {
        let w = layout.width.max(1);
        let h = layout.height.max(1);
        let area_tiles = (w as f64) * (h as f64);

        let mut internal_subs = [(0i32, 0i32, 0i32, 0i32); 64];
        let mut n_subs = 0usize;
        let mut beacons = [(0i32, 0i32, 0.0f64, 0.0f64); 256];
        let mut n_beacons = 0usize;
        let mut raw_stack = [(0u32, 0u16, 0i32, 0i32, 0i32, 0i32, 0u32); 512];
        let mut n_raw = 0usize;
        let mut raw_overflow: Vec<(u32, u16, i32, i32, i32, i32, u32)> = Vec::new();

        let mut total_entities = 0usize;
        let mut roboport_count = 0.0f64;
        let mut inserter_count = 0.0f64;
        let mut inserter_drain_kw = 0.0f64;
        let mut belt_tiles = 0.0f64;
        let mut chest_count = 0.0f64;
        let mut train_count = 0.0f64;

        for id in layout.ids() {
            total_entities += 1;
            let pid = layout.proto(id) as usize;
            let p = &protos.entities[pid];
            let (x, y) = layout.pos(id);
            let dir = layout.dir(id);
            let r = p.footprint(x, y, dir);

            match p.role {
                Role::Substation { supply_expand, .. } => {
                    if r.x0 >= 0 && r.y0 >= 0 && r.x1 <= w && r.y1 <= h && n_subs < internal_subs.len() {
                        internal_subs[n_subs] = (
                            r.x0 - supply_expand,
                            r.y0 - supply_expand,
                            r.x1 + supply_expand,
                            r.y1 + supply_expand,
                        );
                        n_subs += 1;
                    }
                }
                Role::Beacon { .. } => {
                    if n_beacons < beacons.len() {
                        let mut b_spd = 0.0;
                        let mut b_pwr = 0.0;
                        for mid in layout.modules(id).iter() {
                            let mi = mid as usize;
                            if ctx.mod_beacon_ok[mi] {
                                b_spd += ctx.mod_speed[mi];
                                b_pwr += ctx.mod_power[mi];
                            }
                        }
                        beacons[n_beacons] = (
                            r.x0,
                            r.y0,
                            b_spd * ctx.distribution_effectivity,
                            b_pwr * ctx.distribution_effectivity,
                        );
                        n_beacons += 1;
                    }
                }
                Role::Machine => {
                    let rid = layout.recipe(id).unwrap_or(NO_RECIPE);
                    let entry = (id, pid as u16, r.x0, r.y0, r.x1, r.y1, rid);
                    if n_raw < raw_stack.len() {
                        raw_stack[n_raw] = entry;
                        n_raw += 1;
                    } else {
                        raw_overflow.push(entry);
                    }
                }
                Role::Roboport { .. } => {
                    roboport_count += 1.0;
                }
                Role::Plain => {
                    if ctx.proto_is_inserter[pid] {
                        inserter_count += 1.0;
                        inserter_drain_kw += ctx.proto_drain_kw[pid];
                    } else if ctx.proto_is_belt[pid] {
                        belt_tiles += ((r.x1 - r.x0) * (r.y1 - r.y0)) as f64;
                    } else if ctx.proto_is_chest[pid]
                        && (p.name.contains("requester") || p.name.contains("buffer"))
                    {
                        // Only requesters scan for deliveries; provider chests measured ~0 ms.
                        chest_count += 1.0;
                    } else if ctx.proto_is_loco[pid] {
                        train_count += 1.0;
                    }
                }
            }
        }

        let num_recipes = ctx.num_recipes;
        let mut recipes = [CompiledRecipe::default(); MAX_COMPILED_RECIPES];
        for rs in 0..num_recipes {
            recipes[rs].recipe_id = rs as u32;
            recipes[rs].prod_mult = ctx.recipe_default_prod_mult[rs];
        }

        // Bucket internal substations & powered beacons into 16-tile Y-bands (100x100 -> 7 bands)
        // so machine coverage & beacon incidence check only nearby bands instead of scanning all.
        let mut sub_band_cnt = [0usize; 16];
        let mut sub_bands = [[(0i32, 0i32, 0i32, 0i32); 16]; 16];
        for &(sx0, sy0, sx1, sy1) in &internal_subs[..n_subs] {
            let b0 = (sy0.max(0) >> 4).clamp(0, 15) as usize;
            let b1 = ((sy1 - 1).max(0) >> 4).clamp(0, 15) as usize;
            for b in b0..=b1 {
                let c = sub_band_cnt[b];
                if c < 16 {
                    sub_bands[b][c] = (sx0, sy0, sx1, sy1);
                    sub_band_cnt[b] = c + 1;
                }
            }
        }
        let is_powered = |x0: i32, y0: i32, x1: i32, y1: i32| -> bool {
            let b0 = (y0.max(0) >> 4).clamp(0, 15) as usize;
            let b1 = ((y1 - 1).max(0) >> 4).clamp(0, 15) as usize;
            for b in b0..=b1 {
                for &(sx0, sy0, sx1, sy1) in &sub_bands[b][..sub_band_cnt[b]] {
                    if x0 < sx1 && x1 > sx0 && y0 < sy1 && y1 > sy0 {
                        return true;
                    }
                }
            }
            false
        };

        // Compact powered beacons in-place and bucket by 16-tile Y-band of beacon reach [by-3..by+6).
        let mut n_pbeacons = 0usize;
        let mut bcn_band_cnt = [0usize; 16];
        let mut bcn_bands = [[(0i32, 0i32, 0.0f64, 0.0f64); 48]; 16];
        for i in 0..n_beacons {
            let b = beacons[i];
            if is_powered(b.0, b.1, b.0 + 3, b.1 + 3) {
                n_pbeacons += 1;
                let b0 = ((b.1 - 3).max(0) >> 4).clamp(0, 15) as usize;
                let b1 = ((b.1 + 5).max(0) >> 4).clamp(0, 15) as usize;
                for band in b0..=b1 {
                    let c = bcn_band_cnt[band];
                    if c < 48 {
                        bcn_bands[band][c] = b;
                        bcn_band_cnt[band] = c + 1;
                    }
                }
            }
        }

        let mut machines = Vec::with_capacity(n_raw + raw_overflow.len());
        let mut recipe_prod_sum = [0.0f64; MAX_COMPILED_RECIPES];
        let mut recipe_prod_cnt = [0u32; MAX_COMPILED_RECIPES];
        let mut total_machine_drain_kw = 0.0f64;
        let mut lab_cap_spm = 0.0f64;
        let mut lab_active_kw = 0.0f64;
        let mut lab_count = 0.0f64;

        // Per-recipe flat machine index buckets (no Vec-of-Vecs heap churn).
        let mut r_m_counts = [0u32; MAX_COMPILED_RECIPES];

        for &(id, pid_u16, x0, y0, x1, y1, rid) in raw_stack[..n_raw].iter().chain(raw_overflow.iter()) {
            let pid = pid_u16 as usize;
            if !is_powered(x0, y0, x1, y1) {
                continue;
            }
            let is_lab = ctx.proto_is_lab[pid];
            let recipe_slot = if is_lab || rid == NO_RECIPE || (rid as usize) >= num_recipes {
                NO_SLOT
            } else {
                rid as u16
            };
            if !is_lab && recipe_slot == NO_SLOT {
                continue;
            }

            let prod_eligible = if is_lab {
                true
            } else {
                ctx.recipe_prod_ok[recipe_slot as usize]
            };
            let energy_seconds = if is_lab {
                60.0
            } else {
                ctx.recipe_energy[recipe_slot as usize]
            };

            let mut own_speed = 0.0;
            let mut own_prod = 0.0;
            let mut own_power = 0.0;
            for mid in layout.modules(id).iter() {
                let mi = mid as usize;
                own_speed += ctx.mod_speed[mi];
                if prod_eligible {
                    own_prod += ctx.mod_prod[mi];
                }
                own_power += ctx.mod_power[mi];
            }

            let reach_min_x = (x0 - 5).max(0);
            let reach_max_x = (x1 + 2).min(w - 1);
            let reach_min_y = (y0 - 5).max(0);
            let reach_max_y = (y1 + 2).min(h - 1);

            let mut b_cnt = 0i32;
            let mut b_spd = 0.0;
            let mut b_pwr = 0.0;
            // Machine spans [y0..y1); a beacon overlapping it is present in band `y0 >> 4` (or `y1-1 >> 4`).
            let mb0 = (y0.max(0) >> 4).clamp(0, 15) as usize;
            let mb1 = ((y1 - 1).max(0) >> 4).clamp(0, 15) as usize;
            for &(bx, by, bs, bp) in &bcn_bands[mb0][..bcn_band_cnt[mb0]] {
                if bx >= x0 - 5 && bx <= x1 + 2 && by >= y0 - 5 && by <= y1 + 2 {
                    b_cnt += 1;
                    b_spd += bs;
                    b_pwr += bp;
                }
            }
            if mb1 != mb0 {
                // Only add beacons in mb1 that were NOT already in mb0 (i.e. beacon reach starts in mb1).
                let min_by_new = ((mb1 as i32) << 4) + 3;
                for &(bx, by, bs, bp) in &bcn_bands[mb1][..bcn_band_cnt[mb1]] {
                    if by >= min_by_new && bx >= x0 - 5 && bx <= x1 + 2 && by >= y0 - 5 && by <= y1 + 2 {
                        b_cnt += 1;
                        b_spd += bs;
                        b_pwr += bp;
                    }
                }
            }

            let base_speed = ctx.proto_base_speed[pid];
            let rate_scale = if is_lab {
                1.0 + ctx.lab_speed_bonus
            } else {
                base_speed / energy_seconds
            };

            let mut cm = CompiledMachine {
                entity_id: id,
                cx2: x0 + x1,
                cy2: y0 + y1,
                reach_min_x,
                reach_max_x,
                reach_min_y,
                reach_max_y,
                recipe_slot,
                is_lab,
                prod_eligible,
                base_speed,
                energy_seconds,
                rate_scale,
                active_power_kw: ctx.proto_active_kw[pid],
                drain_kw: ctx.proto_drain_kw[pid],
                own_speed,
                own_prod,
                own_power,
                beacon_count: b_cnt,
                beacon_speed_raw: b_spd,
                beacon_power_raw: b_pwr,
                cur_cap: 0.0,
                cur_active_kw: 0.0,
                link_start: 0,
                link_end: 0,
            };

            let (cap, akw) = machine_eval(
                &cm,
                b_cnt,
                b_spd,
                b_pwr,
                &ctx.beacon_profile,
                ctx.lab_speed_bonus,
            );
            cm.cur_cap = cap;
            cm.cur_active_kw = akw;
            total_machine_drain_kw += cm.drain_kw;

            if is_lab {
                lab_cap_spm += cap;
                lab_active_kw += akw;
                lab_count += 1.0;
            } else {
                let rs = recipe_slot as usize;
                recipes[rs].total_cap += cap;
                recipes[rs].total_active_kw += akw;
                recipes[rs].machine_count += 1.0;
                recipe_prod_sum[rs] += own_prod;
                recipe_prod_cnt[rs] += 1;
                r_m_counts[rs] += 1;
            }

            machines.push(cm);
        }

        for rs in 0..num_recipes {
            if recipe_prod_cnt[rs] > 0 {
                recipes[rs].prod_mult = 1.0 + recipe_prod_sum[rs] / (recipe_prod_cnt[rs] as f64);
            }
        }

        // Exact topological DAG demand propagation using fixed stack arrays (zero HashMaps!).
        let mut item_dem = [0.0f64; MAX_COMPILED_RECIPES];
        for rs in 0..num_recipes {
            if ctx.recipe_is_science_pack[rs] {
                item_dem[rs] = 1.0 / 60.0;
            }
        }
        let mut heavy_oil_per_spm = 0.0f64;
        let mut petrol_per_spm = 0.0f64;
        for &rs_u16 in &ctx.topo_order {
            let rs = rs_u16 as usize;
            let dem = item_dem[rs];
            if dem > 0.0 {
                let crafts = dem / (ctx.recipe_main_out_amt[rs] * recipes[rs].prod_mult);
                recipes[rs].demand_per_spm = crafts;
                recipes[rs].inv_demand_per_spm = 1.0 / crafts;
                recipes[rs].is_dag_required = true;
                heavy_oil_per_spm += crafts * ctx.recipe_heavy_in[rs];
                petrol_per_spm += crafts * ctx.recipe_petrol_in[rs];
                for &(prs, amt) in &ctx.dag_all_inputs[rs] {
                    item_dem[prs as usize] += crafts * amt;
                }
            }
        }

        let prod_adv_oil = if ctx.slot_adv_oil != NO_SLOT {
            recipes[ctx.slot_adv_oil as usize].prod_mult
        } else {
            1.18
        };
        let prod_basic_oil = if ctx.slot_basic_oil != NO_SLOT {
            recipes[ctx.slot_basic_oil as usize].prod_mult
        } else {
            1.18
        };
        let prod_heavy_crack = if ctx.slot_heavy_crack != NO_SLOT {
            recipes[ctx.slot_heavy_crack as usize].prod_mult
        } else {
            1.18
        };
        let prod_light_crack = if ctx.slot_light_crack != NO_SLOT {
            recipes[ctx.slot_light_crack as usize].prod_mult
        } else {
            1.18
        };

        // Compact flat CSR recipe -> machine indices (stack buffer for <= 1024 machines).
        let mut r_m_off = [0u32; MAX_COMPILED_RECIPES + 1];
        let mut r_acc = 0u32;
        for rs in 0..num_recipes {
            r_m_off[rs] = r_acc;
            r_acc += r_m_counts[rs];
        }
        r_m_off[num_recipes] = r_acc;
        let mut r_m_stack = [0u32; 1024];
        let mut r_m_heap = Vec::new();
        let r_m_data: &mut [u32] = if (r_acc as usize) <= r_m_stack.len() {
            &mut r_m_stack[..r_acc as usize]
        } else {
            r_m_heap.resize(r_acc as usize, 0);
            &mut r_m_heap
        };
        let mut r_m_wp = r_m_off;
        for (mi, m) in machines.iter().enumerate() {
            if !m.is_lab && (m.recipe_slot as usize) < num_recipes {
                let rs = m.recipe_slot as usize;
                let wp = r_m_wp[rs] as usize;
                r_m_data[wp] = mi as u32;
                r_m_wp[rs] += 1;
            }
        }

        // Build machine-to-machine logistics links (nearest producer per non-fluid DAG input).
        let mut links: Vec<LogisticsLink> = Vec::with_capacity(machines.len() * 2);
        let mut adj_stack = [0u32; 1024];
        let mut adj_heap = Vec::new();
        let adj_counts: &mut [u32] = if machines.len() <= adj_stack.len() {
            &mut adj_stack[..machines.len()]
        } else {
            adj_heap.resize(machines.len(), 0);
            &mut adj_heap
        };
        let mut base_loaded_tiles_per_set = 0.0f64;
        let inv_cargo = 1.0 / ctx.robot_cargo.max(1.0);

        for (mi, m) in machines.iter().enumerate() {
            if m.is_lab || (m.recipe_slot as usize) >= num_recipes {
                continue;
            }
            let rs = m.recipe_slot as usize;
            if !recipes[rs].is_dag_required || recipes[rs].machine_count <= 0.0 {
                continue;
            }
            let crafts_per_set = recipes[rs].demand_per_spm * 60.0 / recipes[rs].machine_count;
            for &(prs, amt) in &ctx.dag_nonfluid_inputs[rs] {
                let ps = r_m_off[prs as usize] as usize;
                let pe = r_m_off[prs as usize + 1] as usize;
                if ps == pe {
                    continue;
                }
                let mut best_p = r_m_data[ps] as usize;
                let mut best_d2 = i64::MAX;
                for &pm_u in &r_m_data[ps..pe] {
                    let pm = pm_u as usize;
                    let dx = (machines[pm].cx2 - m.cx2) as i64;
                    let dy = (machines[pm].cy2 - m.cy2) as i64;
                    let d2 = dx * dx + dy * dy;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_p = pm;
                    }
                }
                let dist = ((best_d2 as f64).sqrt() * 0.5).max(1.0);
                let weight_per_set = crafts_per_set * amt * inv_cargo;
                links.push(LogisticsLink {
                    src_machine: best_p as u32,
                    dst_machine: mi as u32,
                    weight_per_set,
                    dist,
                });
                base_loaded_tiles_per_set += weight_per_set * dist;
                adj_counts[best_p] += 1;
                if best_p != mi {
                    adj_counts[mi] += 1;
                }
            }
        }

        // CSR machine -> incident links (reuse adj_counts as write cursor, zero extra alloc).
        let mut l_acc = 0u32;
        for i in 0..machines.len() {
            let start = l_acc;
            machines[i].link_start = start;
            l_acc += adj_counts[i];
            machines[i].link_end = l_acc;
            adj_counts[i] = start;
        }
        let mut machine_links = vec![0u32; l_acc as usize];
        for (li, l) in links.iter().enumerate() {
            let s = l.src_machine as usize;
            let d = l.dst_machine as usize;
            let ws = adj_counts[s] as usize;
            machine_links[ws] = li as u32;
            adj_counts[s] += 1;
            if d != s {
                let wd = adj_counts[d] as usize;
                machine_links[wd] = li as u32;
                adj_counts[d] += 1;
            }
        }

        // Precompute DAG baseline summary.
        let mut min1_spm = f64::INFINITY;
        let mut min1_slot = NO_SLOT;
        let mut min2_spm = f64::INFINITY;
        let mut dag_kw_per_spm = 0.0f64;
        let mut dag_busy_per_spm = 0.0f64;

        for rs in 0..num_recipes {
            let r = &mut recipes[rs];
            if !r.is_dag_required {
                continue;
            }
            let ratio = if r.total_cap > 0.0 {
                r.total_cap * r.inv_demand_per_spm
            } else {
                0.0
            };
            if ratio < min1_spm {
                min2_spm = min1_spm;
                min1_spm = ratio;
                min1_slot = rs as u16;
            } else if ratio < min2_spm {
                min2_spm = ratio;
            }
            if r.total_cap > 0.0 {
                let inv_ratio = r.demand_per_spm / r.total_cap;
                r.base_kw_term = r.total_active_kw * inv_ratio;
                r.base_busy_term = r.machine_count * inv_ratio;
                dag_kw_per_spm += r.base_kw_term;
                dag_busy_per_spm += r.base_busy_term;
            }
        }

        // Precompute baseline oil solution & linear power rate when basic oil is unused.
        let get_rk = |s: u16| -> (f64, f64) {
            if s != NO_SLOT {
                (recipes[s as usize].total_cap, recipes[s as usize].total_active_kw)
            } else {
                (0.0, 0.0)
            }
        };
        let (ca, ka) = get_rk(ctx.slot_adv_oil);
        let (cb, _kb) = get_rk(ctx.slot_basic_oil);
        let (ch, kh) = get_rk(ctx.slot_heavy_crack);
        let (cl, kl) = get_rk(ctx.slot_light_crack);

        let (base_oil_spm, base_oil_bn) = solve_oil_closed_form(
            ca,
            cb,
            ch,
            cl,
            prod_adv_oil,
            prod_basic_oil,
            prod_heavy_crack,
            prod_light_crack,
            heavy_oil_per_spm,
            petrol_per_spm,
            ctx.slot_adv_oil,
            ctx.slot_heavy_crack,
            ctx.slot_light_crack,
            ctx.slot_basic_oil,
        );
        // When `cb == 0`, for any feasible SPM `s <= base_oil_spm`, oil rates scale strictly linearly with `s`!
        let base_oil_linear = cb <= 0.0 && base_oil_spm > 0.0;
        let base_oil_kw_per_spm = if base_oil_linear {
            let s_ref = base_oil_spm.min(1.0);
            let (xa, _xb, xh, xl) = oil_rates_at_spm(
                s_ref,
                ca,
                cb,
                ch,
                cl,
                prod_adv_oil,
                prod_basic_oil,
                prod_heavy_crack,
                prod_light_crack,
                heavy_oil_per_spm,
                petrol_per_spm,
            );
            let kw_ref = (if ca > 0.0 { ka * (xa / ca) } else { 0.0 })
                + (if ch > 0.0 { kh * (xh / ch) } else { 0.0 })
                + (if cl > 0.0 { kl * (xl / cl) } else { 0.0 });
            kw_ref / s_ref
        } else {
            0.0
        };

        let fixed_non_beacon_kw =
            total_machine_drain_kw + inserter_drain_kw + roboport_count * (ROBOPORT_BASE_POWER_W * 1e-3);
        // Entity-count terms of the calibrated proxy (`logistics::DEFAULT_UPS_WEIGHTS_MS`).
        // The fast scorer has no per-item flow, so busy arms are not priced here.
        let fixed_ups_ms = ups_weight("inserters") * inserter_count
            + ups_weight("belt_tiles") * belt_tiles
            + ups_weight("trains") * train_count
            + ups_weight("requester_chests") * chest_count
            + ups_weight("roboports") * roboport_count;

        let charge_cap_kw = roboport_count * ctx.roboport_charging_kw;
        let inv_charge_cap_kw = if charge_cap_kw > 0.0 {
            1.0 / charge_cap_kw
        } else {
            0.0
        };

        CompiledGraph {
            width: w,
            height: h,
            area_tiles,
            inv_area_1000: 1000.0 / area_tiles.max(1.0),
            total_entities,
            beacon_count: n_pbeacons as i32,
            roboport_count,
            robot_count: 1000.0,
            distribution_effectivity: ctx.distribution_effectivity,
            beacon_profile: ctx.beacon_profile,
            lab_speed_bonus: ctx.lab_speed_bonus,
            robot_speed_tiles_s: ctx.robot_speed_tiles_s,
            inv_robot_speed: 1.0 / ctx.robot_speed_tiles_s.max(1e-9),
            robot_cargo: ctx.robot_cargo,
            roboport_charging_kw: ctx.roboport_charging_kw,
            inv_charge_cap_kw,
            fixed_non_beacon_kw,
            fixed_ups_ms,
            ups_per_active_machine_ms: ups_weight("active_machines"),
            ups_per_flying_robot_ms: ups_weight("active_robots"),
            recipes,
            num_recipes,
            slot_adv_oil: ctx.slot_adv_oil,
            slot_basic_oil: ctx.slot_basic_oil,
            slot_heavy_crack: ctx.slot_heavy_crack,
            slot_light_crack: ctx.slot_light_crack,
            slot_lubricant: ctx.slot_lubricant,
            heavy_oil_per_spm,
            petrol_per_spm,
            prod_adv_oil,
            prod_basic_oil,
            prod_heavy_crack,
            prod_light_crack,
            base_oil_spm,
            base_oil_bn,
            base_oil_kw_per_spm,
            base_oil_linear,
            lab_cap_spm,
            lab_active_kw,
            lab_count,
            base_dag_min1_spm: min1_spm,
            base_dag_min1_slot: min1_slot,
            base_dag_min2_spm: min2_spm,
            base_dag_kw_per_spm: dag_kw_per_spm,
            base_dag_busy_per_spm: dag_busy_per_spm,
            base_loaded_tiles_per_set,
            empty_leg_ratio: 0.85,
            links,
            machine_links,
            machines,
            tile_offsets: Vec::new(),
            tile_machines: Vec::new(),
        }
    }

    /// Build the exact per-tile CSR `tile_offsets` / `tile_machines` index used by
    /// `eval_beacon_mutation` (call once before running a batch of thousands of beacon edits).
    pub fn build_beacon_tile_index(&mut self) {
        let w = self.width;
        let h = self.height;
        let n_tiles = (w * h) as usize;
        let mut counts = vec![0u32; n_tiles];
        for m in &self.machines {
            for by in m.reach_min_y..=m.reach_max_y {
                let row = (by * w) as usize;
                for bx in m.reach_min_x..=m.reach_max_x {
                    counts[row + bx as usize] += 1;
                }
            }
        }
        let mut tile_offsets = vec![0u32; n_tiles + 1];
        let mut acc = 0u32;
        for i in 0..n_tiles {
            tile_offsets[i] = acc;
            acc += counts[i];
        }
        tile_offsets[n_tiles] = acc;
        let mut tile_machines = vec![0u32; acc as usize];
        let mut write_pos = tile_offsets[..n_tiles].to_vec();
        for (mi, m) in self.machines.iter().enumerate() {
            let mu = mi as u32;
            for by in m.reach_min_y..=m.reach_max_y {
                let row = (by * w) as usize;
                for bx in m.reach_min_x..=m.reach_max_x {
                    let ti = row + bx as usize;
                    let wp = write_pos[ti] as usize;
                    tile_machines[wp] = mu;
                    write_pos[ti] += 1;
                }
            }
        }
        // Sort each tile's machine slice by recipe_slot so identical recipes are
        // contiguous and eval_beacon_mutation merges them in O(1) without a search loop.
        let machines = &self.machines;
        for ti in 0..n_tiles {
            let s = tile_offsets[ti] as usize;
            let e = tile_offsets[ti + 1] as usize;
            if e - s > 1 {
                tile_machines[s..e].sort_unstable_by_key(|&mi| machines[mi as usize].recipe_slot);
            }
        }
        self.tile_offsets = tile_offsets;
        self.tile_machines = tile_machines;
    }

    #[inline(always)]
    fn finish_score_fast(
        &self,
        dag_spm: f64,
        dag_bn: u16,
        dag_kw_per_spm: f64,
        dag_busy_per_spm: f64,
        oil_touched: bool,
        ca: f64,
        ka: f64,
        cb: f64,
        kb: f64,
        ch: f64,
        kh: f64,
        cl: f64,
        kl: f64,
        lab_cap: f64,
        lab_kw: f64,
        beacon_delta: i32,
        loaded_tiles_per_set: f64,
    ) -> FastScore {
        let (oil_spm, oil_bn) = if !oil_touched {
            (self.base_oil_spm, self.base_oil_bn)
        } else {
            solve_oil_closed_form(
                ca,
                cb,
                ch,
                cl,
                self.prod_adv_oil,
                self.prod_basic_oil,
                self.prod_heavy_crack,
                self.prod_light_crack,
                self.heavy_oil_per_spm,
                self.petrol_per_spm,
                self.slot_adv_oil,
                self.slot_heavy_crack,
                self.slot_light_crack,
                self.slot_basic_oil,
            )
        };

        let mut spm = dag_spm;
        let mut bn = dag_bn;
        let mut oil_limited = false;
        if oil_spm < spm {
            spm = oil_spm;
            bn = oil_bn;
            oil_limited = true;
        }
        if lab_cap < spm {
            spm = lab_cap;
            bn = NO_SLOT;
            oil_limited = false;
        }
        if !spm.is_finite() || spm < 0.0 {
            spm = 0.0;
        }

        let total_tiles_per_set = loaded_tiles_per_set * (1.0 + self.empty_leg_ratio);
        let tiles_per_s = total_tiles_per_set * (spm * (1.0 / 60.0));
        let robot_flight_kw = tiles_per_s * (ROBOT_ENERGY_PER_TILE_J * 1e-3);
        let charging_util = if self.inv_charge_cap_kw > 0.0 {
            robot_flight_kw * self.inv_charge_cap_kw
        } else if robot_flight_kw > 0.0 {
            f64::INFINITY
        } else {
            0.0
        };
        if charging_util > 1.0 {
            spm /= charging_util;
            bn = NO_SLOT;
            oil_limited = false;
        }

        let oil_active_kw = if !oil_touched && self.base_oil_linear {
            self.base_oil_kw_per_spm * spm
        } else {
            let (x_adv, x_bas, x_hc, x_lc) = oil_rates_at_spm(
                spm,
                ca,
                cb,
                ch,
                cl,
                self.prod_adv_oil,
                self.prod_basic_oil,
                self.prod_heavy_crack,
                self.prod_light_crack,
                self.heavy_oil_per_spm,
                self.petrol_per_spm,
            );
            (if ca > 0.0 { ka * (x_adv / ca) } else { 0.0 })
                + (if cb > 0.0 { kb * (x_bas / cb) } else { 0.0 })
                + (if ch > 0.0 { kh * (x_hc / ch) } else { 0.0 })
                + (if cl > 0.0 { kl * (x_lc / cl) } else { 0.0 })
        };

        let inv_lab = if lab_cap > 0.0 { spm / lab_cap } else { 0.0 };
        let lab_active = lab_kw * inv_lab;
        let actual_tiles_s = total_tiles_per_set * (spm * (1.0 / 60.0));
        let actual_flight_kw = actual_tiles_s * (ROBOT_ENERGY_PER_TILE_J * 1e-3);
        let beacons_kw = ((self.beacon_count + beacon_delta).max(0) as f64) * (BEACON_ENERGY_WATTS * 1e-3);
        let total_kw = self.fixed_non_beacon_kw
            + beacons_kw
            + dag_kw_per_spm * spm
            + oil_active_kw
            + lab_active
            + actual_flight_kw;
        let power_mw = total_kw * 1e-3;
        let power_gw = total_kw * 1e-6;

        let flying_robots = actual_tiles_s * self.inv_robot_speed;
        let active_machines = dag_busy_per_spm * spm + self.lab_count * inv_lab;
        let beacons = (self.beacon_count + beacon_delta).max(0) as f64;
        let ups_ms = (self.fixed_ups_ms
            + beacons * ups_weight("beacons")
            + active_machines * self.ups_per_active_machine_ms
            + flying_robots * self.ups_per_flying_robot_ms)
            .max(1e-6);

        let spm_per_1000_tiles = spm * self.inv_area_1000;
        let spm_per_gw = if power_gw > 0.0 { spm / power_gw } else { 0.0 };
        let spm_per_incremental_ms = spm / ups_ms;

        FastScore {
            spm,
            power_mw,
            ups_ms,
            spm_per_1000_tiles,
            spm_per_gw,
            spm_per_incremental_ms,
            robot_tiles_per_set: total_tiles_per_set,
            charging_utilization: charging_util,
            bottleneck_slot: bn,
            oil_limited,
        }
    }

    #[inline(always)]
    fn oil_caps_kw(&self) -> (f64, f64, f64, f64, f64, f64, f64, f64) {
        let get = |s: u16| -> (f64, f64) {
            if s != NO_SLOT {
                let r = &self.recipes[s as usize];
                (r.total_cap, r.total_active_kw)
            } else {
                (0.0, 0.0)
            }
        };
        let (ca, ka) = get(self.slot_adv_oil);
        let (cb, kb) = get(self.slot_basic_oil);
        let (ch, kh) = get(self.slot_heavy_crack);
        let (cl, kl) = get(self.slot_light_crack);
        (ca, ka, cb, kb, ch, kh, cl, kl)
    }

    /// Cached production evaluation over the full compiled graph (no geometry rebuild).
    /// Target: <= 815 ns.
    #[inline]
    pub fn eval_cached(&self) -> FastScore {
        let mut min_spm = f64::INFINITY;
        let mut bn_slot = NO_SLOT;
        let mut kw_per_spm = 0.0f64;
        let mut busy_per_spm = 0.0f64;

        for rs in 0..self.num_recipes {
            let r = &self.recipes[rs];
            if !r.is_dag_required {
                continue;
            }
            if r.total_cap <= 0.0 {
                min_spm = 0.0;
                bn_slot = rs as u16;
                continue;
            }
            let ratio = r.total_cap / r.demand_per_spm;
            if ratio < min_spm {
                min_spm = ratio;
                bn_slot = rs as u16;
            }
            let inv = r.demand_per_spm / r.total_cap;
            kw_per_spm += r.total_active_kw * inv;
            busy_per_spm += r.machine_count * inv;
        }

        let (ca, ka, cb, kb, ch, kh, cl, kl) = self.oil_caps_kw();
        self.finish_score_fast(
            min_spm,
            bn_slot,
            kw_per_spm,
            busy_per_spm,
            true,
            ca,
            ka,
            cb,
            kb,
            ch,
            kh,
            cl,
            kl,
            self.lab_cap_spm,
            self.lab_active_kw,
            0,
            self.base_loaded_tiles_per_set,
        )
    }

    /// Incremental evaluation of swapping the jobs/recipes between two machines `idx_a` and `idx_b`.
    /// Target: <= 359 ns.
    #[inline]
    pub fn eval_swap_machine_recipes(&self, idx_a: usize, idx_b: usize) -> FastScore {
        let ma = &self.machines[idx_a];
        let mb = &self.machines[idx_b];
        if idx_a == idx_b || ma.is_lab || mb.is_lab || ma.recipe_slot == mb.recipe_slot {
            return self.eval_cached();
        }

        let (new_a_cap, new_a_kw) = machine_eval(
            ma,
            mb.beacon_count,
            mb.beacon_speed_raw,
            mb.beacon_power_raw,
            &self.beacon_profile,
            self.lab_speed_bonus,
        );
        let (new_b_cap, new_b_kw) = machine_eval(
            mb,
            ma.beacon_count,
            ma.beacon_speed_raw,
            ma.beacon_power_raw,
            &self.beacon_profile,
            self.lab_speed_bonus,
        );

        let ra = ma.recipe_slot as usize;
        let rb = mb.recipe_slot as usize;
        let d_cap_a = new_a_cap - ma.cur_cap;
        let d_kw_a = new_a_kw - ma.cur_active_kw;
        let d_cap_b = new_b_cap - mb.cur_cap;
        let d_kw_b = new_b_kw - mb.cur_active_kw;

        let mut extra_tiles = 0.0f64;
        let ia = idx_a as u32;
        let ib = idx_b as u32;
        let moved_pos = |u: u32| -> (i32, i32) {
            if u == ia {
                (mb.cx2, mb.cy2)
            } else if u == ib {
                (ma.cx2, ma.cy2)
            } else {
                let mu = &self.machines[u as usize];
                (mu.cx2, mu.cy2)
            }
        };

        for &li in &self.machine_links[ma.link_start as usize..ma.link_end as usize] {
            let l = &self.links[li as usize];
            let (sx, sy) = moved_pos(l.src_machine);
            let (dx, dy) = moved_pos(l.dst_machine);
            let nd = ((((sx - dx) as f64).powi(2) + ((sy - dy) as f64).powi(2)).sqrt() * 0.5).max(1.0);
            extra_tiles += l.weight_per_set * (nd - l.dist);
        }
        for &li in &self.machine_links[mb.link_start as usize..mb.link_end as usize] {
            let l = &self.links[li as usize];
            if l.src_machine == ia || l.dst_machine == ia {
                continue;
            }
            let (sx, sy) = moved_pos(l.src_machine);
            let (dx, dy) = moved_pos(l.dst_machine);
            let nd = ((((sx - dx) as f64).powi(2) + ((sy - dy) as f64).powi(2)).sqrt() * 0.5).max(1.0);
            extra_tiles += l.weight_per_set * (nd - l.dist);
        }

        let mut dag_kw_per_spm = self.base_dag_kw_per_spm;
        let mut dag_busy_per_spm = self.base_dag_busy_per_spm;
        let mut min1_new = self.base_dag_min1_spm;
        let mut other_min = f64::INFINITY;
        let mut other_bn = NO_SLOT;
        let mut oil_touched = false;

        let (mut ca, mut ka, mut cb, mut kb, mut ch, mut kh, mut cl, mut kl) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

        for (slot, dcap, dkw) in [(ra, d_cap_a, d_kw_a), (rb, d_cap_b, d_kw_b)] {
            let su = slot as u16;
            if su == self.slot_adv_oil
                || su == self.slot_basic_oil
                || su == self.slot_heavy_crack
                || su == self.slot_light_crack
            {
                if !oil_touched {
                    let t = self.oil_caps_kw();
                    ca = t.0;
                    ka = t.1;
                    cb = t.2;
                    kb = t.3;
                    ch = t.4;
                    kh = t.5;
                    cl = t.6;
                    kl = t.7;
                    oil_touched = true;
                }
                if su == self.slot_adv_oil {
                    ca += dcap;
                    ka += dkw;
                } else if su == self.slot_basic_oil {
                    cb += dcap;
                    kb += dkw;
                } else if su == self.slot_heavy_crack {
                    ch += dcap;
                    kh += dkw;
                } else {
                    cl += dcap;
                    kl += dkw;
                }
                continue;
            }
            let r = unsafe { self.recipes.get_unchecked(slot) };
            if !r.is_dag_required {
                continue;
            }
            let new_cap = (r.total_cap + dcap).max(0.0);
            let new_kw = (r.total_active_kw + dkw).max(0.0);
            dag_kw_per_spm -= r.base_kw_term;
            dag_busy_per_spm -= r.base_busy_term;
            let new_ratio = if new_cap > 0.0 {
                let inv_cap = 1.0 / new_cap;
                let new_inv = r.demand_per_spm * inv_cap;
                dag_kw_per_spm += new_kw * new_inv;
                dag_busy_per_spm += r.machine_count * new_inv;
                new_cap * r.inv_demand_per_spm
            } else {
                0.0
            };
            if su == self.base_dag_min1_slot {
                min1_new = new_ratio;
            } else if new_ratio < other_min {
                other_min = new_ratio;
                other_bn = su;
            }
        }

        let (mut dag_min, mut dag_bn) = if min1_new <= self.base_dag_min2_spm {
            if other_min < min1_new {
                (other_min, other_bn)
            } else {
                (min1_new, self.base_dag_min1_slot)
            }
        } else {
            let mut m = f64::INFINITY;
            let mut bn = NO_SLOT;
            for rs in 0..self.num_recipes {
                let r = &self.recipes[rs];
                if !r.is_dag_required {
                    continue;
                }
                let cap = if rs == ra {
                    (r.total_cap + d_cap_a).max(0.0)
                } else if rs == rb {
                    (r.total_cap + d_cap_b).max(0.0)
                } else {
                    r.total_cap
                };
                let ratio = if cap > 0.0 { cap * r.inv_demand_per_spm } else { 0.0 };
                if ratio < m {
                    m = ratio;
                    bn = rs as u16;
                }
            }
            (m, bn)
        };
        let _ = (&mut dag_min, &mut dag_bn);

        self.finish_score_fast(
            dag_min,
            dag_bn,
            dag_kw_per_spm,
            dag_busy_per_spm,
            oil_touched,
            ca,
            ka,
            cb,
            kb,
            ch,
            kh,
            cl,
            kl,
            self.lab_cap_spm,
            self.lab_active_kw,
            0,
            (self.base_loaded_tiles_per_set + extra_tiles).max(0.0),
        )
    }

    /// Incremental evaluation of adding/removing/re-moduling a 3x3 beacon at `(bx, by)`.
    /// Requires `build_beacon_tile_index()` to have been called once on this `CompiledGraph`.
    /// Target: <= 67 ns.
    #[inline]
    pub fn eval_beacon_mutation(
        &self,
        bx: i32,
        by: i32,
        delta_count: i32,
        delta_speed_mod: f64,
        delta_power_mod: f64,
    ) -> FastScore {
        let d_spd_raw = delta_speed_mod * self.distribution_effectivity;
        let d_pwr_raw = delta_power_mod * self.distribution_effectivity;

        let touched_slice: &[u32] = if !self.tile_offsets.is_empty()
            && bx >= 0
            && by >= 0
            && bx < self.width
            && by < self.height
        {
            let ti = (by * self.width + bx) as usize;
            let s = unsafe { *self.tile_offsets.get_unchecked(ti) as usize };
            let e = unsafe { *self.tile_offsets.get_unchecked(ti + 1) as usize };
            unsafe { self.tile_machines.get_unchecked(s..e) }
        } else {
            &[]
        };

        let mut touched_slots = [0u16; 16];
        let mut touched_dcap = [0.0f64; 16];
        let mut touched_dkw = [0.0f64; 16];
        let mut n_touched = 0usize;

        let mut lab_cap = self.lab_cap_spm;
        let mut lab_kw = self.lab_active_kw;

        for &mi in touched_slice {
            let m = unsafe { self.machines.get_unchecked(mi as usize) };
            let new_n = (m.beacon_count + delta_count).max(0);
            let (new_cap, new_kw) = if new_n > 0 {
                machine_eval(
                    m,
                    new_n,
                    m.beacon_speed_raw + d_spd_raw,
                    m.beacon_power_raw + d_pwr_raw,
                    &self.beacon_profile,
                    self.lab_speed_bonus,
                )
            } else {
                machine_eval(m, 0, 0.0, 0.0, &self.beacon_profile, self.lab_speed_bonus)
            };
            let dcap = new_cap - m.cur_cap;
            let dkw = new_kw - m.cur_active_kw;
            if m.is_lab {
                lab_cap += dcap;
                lab_kw += dkw;
            } else {
                let slot = m.recipe_slot;
                // `tile_machines` is sorted by `recipe_slot`, so same-recipe machines are adjacent.
                if n_touched > 0 && touched_slots[n_touched - 1] == slot {
                    touched_dcap[n_touched - 1] += dcap;
                    touched_dkw[n_touched - 1] += dkw;
                } else if n_touched < 16 {
                    touched_slots[n_touched] = slot;
                    touched_dcap[n_touched] = dcap;
                    touched_dkw[n_touched] = dkw;
                    n_touched += 1;
                }
            }
        }

        let mut dag_kw_per_spm = self.base_dag_kw_per_spm;
        let mut dag_busy_per_spm = self.base_dag_busy_per_spm;
        let mut min1_new = self.base_dag_min1_spm;
        let mut other_min = f64::INFINITY;
        let mut other_bn = NO_SLOT;
        let mut oil_touched = false;

        let (mut ca, mut ka, mut cb, mut kb, mut ch, mut kh, mut cl, mut kl) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);

        for k in 0..n_touched {
            let su = touched_slots[k];
            let dcap = touched_dcap[k];
            let dkw = touched_dkw[k];
            if su == self.slot_adv_oil
                || su == self.slot_basic_oil
                || su == self.slot_heavy_crack
                || su == self.slot_light_crack
            {
                if !oil_touched {
                    let t = self.oil_caps_kw();
                    ca = t.0;
                    ka = t.1;
                    cb = t.2;
                    kb = t.3;
                    ch = t.4;
                    kh = t.5;
                    cl = t.6;
                    kl = t.7;
                    oil_touched = true;
                }
                if su == self.slot_adv_oil {
                    ca += dcap;
                    ka += dkw;
                } else if su == self.slot_basic_oil {
                    cb += dcap;
                    kb += dkw;
                } else if su == self.slot_heavy_crack {
                    ch += dcap;
                    kh += dkw;
                } else {
                    cl += dcap;
                    kl += dkw;
                }
                continue;
            }
            let r = unsafe { self.recipes.get_unchecked(su as usize) };
            if !r.is_dag_required {
                continue;
            }
            let new_cap = (r.total_cap + dcap).max(0.0);
            let new_kw = (r.total_active_kw + dkw).max(0.0);
            dag_kw_per_spm -= r.base_kw_term;
            dag_busy_per_spm -= r.base_busy_term;
            let new_ratio = if new_cap > 0.0 {
                let inv_cap = 1.0 / new_cap;
                let new_inv = r.demand_per_spm * inv_cap;
                dag_kw_per_spm += new_kw * new_inv;
                dag_busy_per_spm += r.machine_count * new_inv;
                new_cap * r.inv_demand_per_spm
            } else {
                0.0
            };
            if su == self.base_dag_min1_slot {
                min1_new = new_ratio;
            } else if new_ratio < other_min {
                other_min = new_ratio;
                other_bn = su;
            }
        }

        let (dag_min, dag_bn) = if min1_new <= self.base_dag_min2_spm {
            if other_min < min1_new {
                (other_min, other_bn)
            } else {
                (min1_new, self.base_dag_min1_slot)
            }
        } else {
            let mut m = f64::INFINITY;
            let mut bn = NO_SLOT;
            for rs in 0..self.num_recipes {
                let r = &self.recipes[rs];
                if !r.is_dag_required {
                    continue;
                }
                let mut cap = r.total_cap;
                for k in 0..n_touched {
                    if touched_slots[k] as usize == rs {
                        cap = (cap + touched_dcap[k]).max(0.0);
                        break;
                    }
                }
                let ratio = if cap > 0.0 { cap * r.inv_demand_per_spm } else { 0.0 };
                if ratio < m {
                    m = ratio;
                    bn = rs as u16;
                }
            }
            (m, bn)
        };

        self.finish_score_fast(
            dag_min,
            dag_bn,
            dag_kw_per_spm,
            dag_busy_per_spm,
            oil_touched,
            ca,
            ka,
            cb,
            kb,
            ch,
            kh,
            cl,
            kl,
            lab_cap.max(0.0),
            lab_kw.max(0.0),
            delta_count,
            self.base_loaded_tiles_per_set,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{
        build_sample_150spm_layout, evaluate_layout, layout_to_blueprint, proto_table_from_catalog,
        LayoutEvalConfig,
    };
    use factorio_data::{decode_blueprint, encode_blueprint};
    use factorio_layout::{EntitySpec, NORTH};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use std::path::PathBuf;

    fn load_workspace_catalog() -> Catalog {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p.pop();
        p.push("data/catalog.json");
        Catalog::load(&p).expect("load data/catalog.json")
    }

    #[test]
    fn sample_150spm_layout_is_valid_and_matches_simplex_lp() {
        let catalog = load_workspace_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let layout = build_sample_150spm_layout(&catalog, &protos, &recipes);

        let cfg = LayoutEvalConfig {
            robot_count: 2000.0,
            default_robot_fraction: 0.0,
            ..LayoutEvalConfig::default()
        };
        let full = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg).expect("eval layout");
        assert!(
            full.is_geometrically_valid(),
            "sample layout must satisfy all contract invariants; violations={:?}",
            full.geometry.violations()
        );
        assert!(
            full.analytical.spm >= 140.0,
            "expected ~150+ SPM, got {}",
            full.analytical.spm
        );

        let mut cg = CompiledGraph::rebuild(&layout, &protos, &catalog, &recipes);
        cg.base_loaded_tiles_per_set = 0.0;
        let fast = cg.eval_cached();

        let rel_err = (fast.spm - full.analytical.spm).abs() / full.analytical.spm.max(1e-9);
        assert!(
            rel_err < 1e-5,
            "CompiledGraph SPM ({:.6}) diverged from simplex LP ({:.6}), rel_err={:.3e}",
            fast.spm,
            full.analytical.spm,
            rel_err
        );

        let bp = layout_to_blueprint(&layout, &protos, &recipes, "sample-150spm");
        let encoded = encode_blueprint(&bp);
        let decoded = decode_blueprint(&encoded).expect("decode blueprint");
        assert_eq!(decoded.entities.len(), layout.len());
    }

    #[test]
    fn oil_jam_and_basic_fallback_match_simplex_lp() {
        let catalog = load_workspace_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let mut layout = build_sample_150spm_layout(&catalog, &protos, &recipes);

        let rid_hc = recipes.id("heavy-oil-cracking").unwrap();
        let hc_ids: Vec<u32> = layout
            .ids()
            .filter(|&id| layout.recipe(id) == Some(rid_hc))
            .collect();
        assert!(!hc_ids.is_empty());
        for id in hc_ids {
            layout.remove(id).unwrap();
        }

        let cfg = LayoutEvalConfig {
            robot_count: 2000.0,
            default_robot_fraction: 0.0,
            ..LayoutEvalConfig::default()
        };
        let full = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg).expect("eval jam");
        let mut cg = CompiledGraph::rebuild(&layout, &protos, &catalog, &recipes);
        cg.base_loaded_tiles_per_set = 0.0;
        let fast = cg.eval_cached();

        assert!(fast.spm < 40.0, "expected oil-jam throttle, got {}", fast.spm);
        let rel_err = (fast.spm - full.analytical.spm).abs() / full.analytical.spm.max(1e-9);
        assert!(
            rel_err < 1e-5,
            "oil-jam CompiledGraph ({:.6}) vs simplex LP ({:.6}), rel_err={:.3e}",
            fast.spm,
            full.analytical.spm,
            rel_err
        );

        let pid_ref = protos.id("oil-refinery").unwrap();
        let rid_bas = recipes.id("basic-oil-processing").unwrap();
        let m_prod2 = protos.module_id("productivity-module-2").unwrap();
        for k in 0..6 {
            layout
                .insert(
                    &protos,
                    EntitySpec::new(pid_ref, 2 + k * 6, 94, NORTH)
                        .with_recipe(rid_bas)
                        .with_modules(&[m_prod2, m_prod2, m_prod2]),
                )
                .unwrap();
        }
        let full2 = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg).expect("eval fallback");
        let mut cg2 = CompiledGraph::rebuild(&layout, &protos, &catalog, &recipes);
        cg2.base_loaded_tiles_per_set = 0.0;
        let fast2 = cg2.eval_cached();
        assert!(fast2.spm > fast.spm, "basic oil fallback should raise SPM");
        let rel_err2 = (fast2.spm - full2.analytical.spm).abs() / full2.analytical.spm.max(1e-9);
        assert!(
            rel_err2 < 1e-5,
            "basic-fallback CompiledGraph ({:.6}) vs simplex LP ({:.6}), rel_err={:.3e}",
            fast2.spm,
            full2.analytical.spm,
            rel_err2
        );
    }

    #[test]
    fn incremental_beacon_and_swap_match_full_rebuild_over_1000_mutations() {
        let catalog = load_workspace_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let ctx = CompiledContext::build(&catalog, &protos, &recipes);
        let layout = build_sample_150spm_layout(&catalog, &protos, &recipes);
        let mut cg = CompiledGraph::rebuild_with_context(&layout, &protos, &ctx);
        cg.build_beacon_tile_index();

        let pid_bcn = protos.id("beacon").unwrap();
        let m_spd2 = protos.module_id("speed-module-2").unwrap();
        let m_eff2 = protos.module_id("efficiency-module-2").unwrap();

        let mut rng = StdRng::seed_from_u64(42);

        let existing_beacons: Vec<(u32, i32, i32)> = layout
            .ids()
            .filter(|&id| protos.get(layout.proto(id)).name == "beacon")
            .map(|id| {
                let (x, y) = layout.pos(id);
                (id, x, y)
            })
            .collect();

        for iter in 0..600 {
            if iter % 2 == 0 && !existing_beacons.is_empty() {
                let &(bid, bx, by) = &existing_beacons[rng.gen_range(0..existing_beacons.len())];
                let inc_score = cg.eval_beacon_mutation(bx, by, -1, -0.6, -1.2);
                let mut mutated = layout.clone();
                mutated.remove(bid).unwrap();
                let ref_score = CompiledGraph::rebuild_with_context(&mutated, &protos, &ctx).eval_cached();
                assert!(
                    (inc_score.spm - ref_score.spm).abs() <= 1e-5 * ref_score.spm.max(1.0),
                    "beacon remove iter {iter}: inc spm {} vs ref {}",
                    inc_score.spm,
                    ref_score.spm
                );
                assert!(
                    (inc_score.power_mw - ref_score.power_mw).abs() <= 1e-4 * ref_score.power_mw.max(1.0),
                    "beacon remove iter {iter}: inc mw {} vs ref {}",
                    inc_score.power_mw,
                    ref_score.power_mw
                );
            } else {
                let bx = rng.gen_range(1..96);
                let by = rng.gen_range(1..96);
                let speed_cnt = rng.gen_range(0..=2);
                let eff_cnt = 2 - speed_cnt;
                let d_spd = 0.3 * speed_cnt as f64;
                let d_pwr = 0.6 * speed_cnt as f64 - 0.4 * eff_cnt as f64;
                let inc_score = cg.eval_beacon_mutation(bx, by, 1, d_spd, d_pwr);

                let mut mutated = layout.clone();
                let mut mods = Vec::new();
                for _ in 0..speed_cnt {
                    mods.push(m_spd2);
                }
                for _ in 0..eff_cnt {
                    mods.push(m_eff2);
                }
                mutated
                    .insert(&protos, EntitySpec::new(pid_bcn, bx, by, NORTH).with_modules(&mods))
                    .unwrap();
                let ref_score = CompiledGraph::rebuild_with_context(&mutated, &protos, &ctx).eval_cached();
                assert!(
                    (inc_score.spm - ref_score.spm).abs() <= 1e-5 * ref_score.spm.max(1.0),
                    "beacon add iter {iter} at ({bx},{by}): inc spm {} vs ref {}",
                    inc_score.spm,
                    ref_score.spm
                );
                assert!(
                    (inc_score.power_mw - ref_score.power_mw).abs() <= 1e-4 * ref_score.power_mw.max(1.0),
                    "beacon add iter {iter} at ({bx},{by}): inc mw {} vs ref {}",
                    inc_score.power_mw,
                    ref_score.power_mw
                );
            }
        }

        let non_lab: Vec<usize> = cg
            .machines
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.is_lab)
            .map(|(i, _)| i)
            .collect();
        for iter in 0..600 {
            let a = non_lab[rng.gen_range(0..non_lab.len())];
            let b = non_lab[rng.gen_range(0..non_lab.len())];
            if cg.machines[a].recipe_slot == cg.machines[b].recipe_slot {
                continue;
            }
            let inc_score = cg.eval_swap_machine_recipes(a, b);
            let mut ref_cg = cg.clone();
            let (ma_b, ma_s, ma_p, ma_x, ma_y) = (
                ref_cg.machines[a].beacon_count,
                ref_cg.machines[a].beacon_speed_raw,
                ref_cg.machines[a].beacon_power_raw,
                ref_cg.machines[a].cx2,
                ref_cg.machines[a].cy2,
            );
            let (mb_b, mb_s, mb_p, mb_x, mb_y) = (
                ref_cg.machines[b].beacon_count,
                ref_cg.machines[b].beacon_speed_raw,
                ref_cg.machines[b].beacon_power_raw,
                ref_cg.machines[b].cx2,
                ref_cg.machines[b].cy2,
            );
            ref_cg.machines[a].beacon_count = mb_b;
            ref_cg.machines[a].beacon_speed_raw = mb_s;
            ref_cg.machines[a].beacon_power_raw = mb_p;
            ref_cg.machines[a].cx2 = mb_x;
            ref_cg.machines[a].cy2 = mb_y;
            ref_cg.machines[b].beacon_count = ma_b;
            ref_cg.machines[b].beacon_speed_raw = ma_s;
            ref_cg.machines[b].beacon_power_raw = ma_p;
            ref_cg.machines[b].cx2 = ma_x;
            ref_cg.machines[b].cy2 = ma_y;

            for rs in 0..ref_cg.num_recipes {
                ref_cg.recipes[rs].total_cap = 0.0;
                ref_cg.recipes[rs].total_active_kw = 0.0;
            }
            for m in &mut ref_cg.machines {
                if !m.is_lab {
                    let (c, k) = machine_eval(
                        m,
                        m.beacon_count,
                        m.beacon_speed_raw,
                        m.beacon_power_raw,
                        &ref_cg.beacon_profile,
                        ref_cg.lab_speed_bonus,
                    );
                    m.cur_cap = c;
                    m.cur_active_kw = k;
                    let r = &mut ref_cg.recipes[m.recipe_slot as usize];
                    r.total_cap += c;
                    r.total_active_kw += k;
                }
            }
            let mut total_tiles = 0.0;
            for l in &ref_cg.links {
                let s = &ref_cg.machines[l.src_machine as usize];
                let d = &ref_cg.machines[l.dst_machine as usize];
                let dist = ((((s.cx2 - d.cx2) as f64).powi(2) + ((s.cy2 - d.cy2) as f64).powi(2)).sqrt() * 0.5).max(1.0);
                total_tiles += l.weight_per_set * dist;
            }
            ref_cg.base_loaded_tiles_per_set = total_tiles;
            let ref_score = ref_cg.eval_cached();

            assert!(
                (inc_score.spm - ref_score.spm).abs() <= 1e-5 * ref_score.spm.max(1.0),
                "swap iter {iter}: inc spm {} vs ref {}",
                inc_score.spm,
                ref_score.spm
            );
            assert!(
                (inc_score.power_mw - ref_score.power_mw).abs() <= 1e-4 * ref_score.power_mw.max(1.0),
                "swap iter {iter}: inc mw {} vs ref {}",
                inc_score.power_mw,
                ref_score.power_mw
            );
            assert!(
                (inc_score.robot_tiles_per_set - ref_score.robot_tiles_per_set).abs() <= 1e-4 * ref_score.robot_tiles_per_set.max(1.0),
                "swap iter {iter}: inc tiles {} vs ref {}",
                inc_score.robot_tiles_per_set,
                ref_score.robot_tiles_per_set
            );
        }
    }
}
