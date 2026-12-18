//! Level-1 analytical evaluator: modules/beacons, sustained flow LP,
//! logistics, power, and the three benchmark objectives, bundled behind
//! [`evaluate_analytical`].
//!
//! The input structs here are self-contained (they carry the Factorio
//! prototype numbers as plain data) so Phase 1 can populate them from
//! `factorio-data` without touching this crate's math.

pub mod beacon;
pub mod bridge;
pub mod compiled;
pub mod flow;
pub mod logistics;

use beacon::{
    lab_rates, machine_physics, BeaconPhysics, LabRates, LAB_SPEED_RESEARCH_BONUS_L6, BEACON_ENERGY_WATTS,
    ModuleLoadout, MODULE_PRODUCTIVITY_2, MODULE_SPEED_2,
};
use flow::{
    solve_flow, CapScope, FlowProblem, FlowReport, MachineGroup, ObjectiveSpec, RecipeDef, Supply,
};
use logistics::{
    analyze_robot_network, power_breakdown, ups_proxy, MachinePowerEntry, PowerBreakdown,
    PowerInputs, RoboportParams, RobotNetworkReport, RobotParams, UpsReport,
};
use serde::{Deserialize, Serialize};

/// Top-level evaluation errors.
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("the LP is unbounded: no finite cap limits the objective")]
    Unbounded,
    #[error("simplex exceeded its iteration safety cap")]
    Cycled,
    #[error("externally supplied item {item:?} is also produced by a recipe")]
    ExternalItemProduced { item: String },
    #[error("imported objective item {item:?} has no supply entry")]
    MissingSupply { item: String },
    #[error("objective item {item:?} is also listed as an external supply")]
    ObjectiveItemAlsoSupplied { item: String },
    #[error("unknown item {item:?}")]
    UnknownItem { item: String },
    #[error("unknown recipe {recipe:?}")]
    UnknownRecipe { recipe: String },
    #[error("machine assignment references recipe index {index}, out of range")]
    RecipeIndexOutOfRange { index: usize },
}

/// One fleet of identical machines dedicated to a recipe of the network.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MachineAssignment {
    pub recipe_index: usize,
    pub machine_count: f64,
    pub machine: beacon::MachineSpec,
    pub loadout: ModuleLoadout,
}

/// Labs: count plus module/beacon loadout.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabSetup {
    pub count: f64,
    pub loadout: ModuleLoadout,
}

/// One group of identical labs (same prototype spec, modules, and beacon coverage).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LabGroup {
    pub count: f64,
    pub machine: beacon::MachineSpec,
    pub loadout: ModuleLoadout,
}

/// Exact physical overrides from a concrete `Layout` (distinct powered beacons,
/// heterogeneous per-lab groups, catalog lab research bonus, and beacon wattage).
/// Abstract presets leave all fields `None`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExactLayoutOverrides {
    /// Physical count of distinct powered beacons to bill once.
    pub distinct_beacon_count: Option<f64>,
    /// Power draw per beacon in watts (`None` uses `BEACON_ENERGY_WATTS`).
    pub beacon_watts_each: Option<f64>,
    /// Exact per-group lab loadouts (replaces homogeneous `input.lab` when `Some`).
    pub lab_groups: Option<Vec<LabGroup>>,
    /// Force-level `laboratory-speed` research bonus (`None` uses `LAB_SPEED_RESEARCH_BONUS_L6`).
    pub lab_speed_research_bonus: Option<f64>,
}

/// Logistics side of the stamp.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogisticsInput {
    pub robot_count: f64,
    pub roboport_count: f64,
    pub robot_params: RobotParams,
    pub roboport_params: RoboportParams,
    /// Average loaded/empty legs of a robot delivery trip.
    pub loaded_flight_tiles: f64,
    pub empty_flight_tiles: f64,
    /// Per-item share of that item's total consumption carried by robots.
    pub robot_delivered_fraction: Vec<(String, f64)>,
    /// Sum of all inserter idle drains (kind mix is the caller's business).
    pub inserter_drain_watts: f64,
    /// Feature inputs for the UPS proxy.
    pub belt_tiles: f64,
    pub inserter_count: f64,
    /// Full-rotation items/s of every placed arm. The proxy loads the solved
    /// solid item flow onto these to count busy arms.
    pub arm_capacities_ips: Vec<f64>,
    pub train_count: f64,
    /// Provider/storage logistic chests (requesters are counted separately).
    pub logistic_chest_count: f64,
    /// Requester and buffer chests.
    pub requester_chest_count: f64,
    /// Pipes, pipes-to-ground, pumps and storage tanks.
    pub fluid_entity_count: f64,
    /// Connected fluidboxes on machines and pumps. `None` estimates 4 per
    /// chemistry/oil machine (abstract presets without a layout).
    pub fluid_endpoint_count: Option<f64>,
}

impl Default for LogisticsInput {
    fn default() -> Self {
        LogisticsInput {
            robot_count: 0.0,
            roboport_count: 0.0,
            robot_params: RobotParams::default(),
            roboport_params: RoboportParams::default(),
            loaded_flight_tiles: 0.0,
            empty_flight_tiles: 0.0,
            robot_delivered_fraction: Vec::new(),
            inserter_drain_watts: 0.0,
            belt_tiles: 0.0,
            inserter_count: 0.0,
            arm_capacities_ips: Vec::new(),
            train_count: 0.0,
            logistic_chest_count: 0.0,
            requester_chest_count: 0.0,
            fluid_entity_count: 0.0,
            fluid_endpoint_count: None,
        }
    }
}

/// Full analytical input: network, machines, labs, supplies, logistics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnalyticalInput {
    pub network: Vec<RecipeDef>,
    pub machines: Vec<MachineAssignment>,
    pub lab: LabSetup,
    pub beacon: BeaconPhysics,
    pub supplies: Vec<Supply>,
    pub transport_caps: Vec<(CapScope, f64)>,
    pub objective: ObjectiveSpec,
    /// Benchmark technology unit time (60 s) and packs per unit per type (1).
    pub unit_time_seconds: f64,
    pub packs_per_unit_per_type: f64,
    pub logistics: LogisticsInput,
    /// Calibrated UPS weights; `None` uses the built-in defaults.
    pub ups_weights: Option<Vec<(String, f64)>>,
    /// Full stamp rectangle, width * height, in tiles.
    pub footprint_tiles: f64,
}

/// Everything the benchmark scores, plus the tracked secondary metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalResult {
    /// Sustained complete-pack SPM (packs per minute of each type).
    pub spm: f64,
    /// Research units completed per minute (SPM boosted by lab productivity).
    pub research_units_per_min: f64,
    pub spm_per_1000_tiles: f64,
    pub spm_per_gw: f64,
    pub spm_per_incremental_ms: f64,
    pub flow: FlowReport,
    pub lab: LabRates,
    pub power: PowerBreakdown,
    pub logistics: RobotNetworkReport,
    pub ups: UpsReport,
}

/// Evaluate one stamp configuration analytically.
pub fn evaluate_analytical(input: &AnalyticalInput) -> Result<EvalResult, EvalError> {
    evaluate_analytical_with_overrides(input, &ExactLayoutOverrides::default())
}

/// Evaluate one stamp configuration analytically with optional exact physical
/// overrides (distinct powered beacons and heterogeneous per-lab groups).
pub fn evaluate_analytical_with_overrides(
    input: &AnalyticalInput,
    overrides: &ExactLayoutOverrides,
) -> Result<EvalResult, EvalError> {
    // --- Machine physics and LP groups ------------------------------------
    let mut groups: Vec<MachineGroup> = Vec::with_capacity(input.machines.len());
    let mut power_entries: Vec<MachinePowerEntry> = Vec::with_capacity(input.machines.len());
    let mut estimated_beacons = 0.0;
    let mut estimated_fluid_endpoints = 0.0;
    for assignment in &input.machines {
        let recipe = input
            .network
            .get(assignment.recipe_index)
            .ok_or(EvalError::RecipeIndexOutOfRange { index: assignment.recipe_index })?;
        let physics = machine_physics(
            assignment.machine,
            &assignment.loadout,
            &input.beacon,
            recipe.productivity_eligible,
        );
        let crafts_per_s = physics.effective_crafting_speed / recipe.energy_seconds.max(1e-9);
        groups.push(MachineGroup {
            recipe_index: assignment.recipe_index,
            machine_count: assignment.machine_count,
            crafts_per_second_per_machine: crafts_per_s,
            productivity: physics.productivity,
        });
        power_entries.push(MachinePowerEntry {
            active_watts: physics.active_power_watts,
            idle_drain_watts: physics.idle_drain_watts,
            utilization: 0.0, // filled in after the LP solve
            count: assignment.machine_count,
        });
        estimated_beacons += shared_beacon_count(
            assignment.machine_count,
            &assignment.loadout,
        );
        if recipe.category == "chemistry" || recipe.category == "oil-processing" {
            // 2 input + 2 output fluidboxes is a good per-machine estimate.
            estimated_fluid_endpoints += assignment.machine_count * 4.0;
        }
    }

    // --- Labs ---------------------------------------------------------------
    let lab_speed_bonus = overrides
        .lab_speed_research_bonus
        .unwrap_or(LAB_SPEED_RESEARCH_BONUS_L6);
    let mut lab_power_entries: Vec<MachinePowerEntry> = Vec::new();
    let total_lab_count: f64;
    let sink_cap_per_s: f64;
    let lab: LabRates;

    if let Some(lab_groups) = &overrides.lab_groups {
        let mut count_sum = 0.0;
        let mut packs_per_min_sum = 0.0;
        let mut units_per_min_sum = 0.0;
        let mut eff_speed_sum = 0.0;
        for lg in lab_groups {
            if lg.count <= 0.0 {
                continue;
            }
            let lp = machine_physics(lg.machine, &lg.loadout, &input.beacon, true);
            let lr = lab_rates(
                input.unit_time_seconds,
                input.packs_per_unit_per_type,
                &lg.loadout,
                &input.beacon,
                lg.machine.base_crafting_speed,
                lab_speed_bonus,
            );
            count_sum += lg.count;
            packs_per_min_sum += lg.count * lr.packs_per_minute_per_type;
            units_per_min_sum += lg.count * lr.research_units_per_minute;
            eff_speed_sum += lg.count * lr.effective_speed;
            lab_power_entries.push(MachinePowerEntry {
                active_watts: lp.active_power_watts,
                idle_drain_watts: lp.idle_drain_watts,
                utilization: 0.0,
                count: lg.count,
            });
            estimated_beacons += shared_beacon_count(lg.count, &lg.loadout);
        }
        total_lab_count = count_sum;
        sink_cap_per_s = packs_per_min_sum / 60.0;
        if count_sum > 0.0 {
            let avg_eff_speed = eff_speed_sum / count_sum;
            let avg_packs_per_min = packs_per_min_sum / count_sum;
            let avg_units_per_min = units_per_min_sum / count_sum;
            let eff_productivity = if packs_per_min_sum > 0.0 {
                (units_per_min_sum / packs_per_min_sum) - 1.0
            } else {
                0.0
            };
            lab = LabRates {
                effective_speed: avg_eff_speed,
                unit_time_effective_seconds: if avg_eff_speed > 0.0 {
                    input.unit_time_seconds / avg_eff_speed
                } else {
                    f64::INFINITY
                },
                packs_per_minute_per_type: avg_packs_per_min,
                research_units_per_minute: avg_units_per_min,
                productivity: eff_productivity,
            };
        } else {
            lab = LabRates {
                effective_speed: 0.0,
                unit_time_effective_seconds: f64::INFINITY,
                packs_per_minute_per_type: 0.0,
                research_units_per_minute: 0.0,
                productivity: 0.0,
            };
        }
    } else {
        let lab_physics =
            machine_physics(beacon::MachineSpec::LAB, &input.lab.loadout, &input.beacon, true);
        lab = lab_rates(
            input.unit_time_seconds,
            input.packs_per_unit_per_type,
            &input.lab.loadout,
            &input.beacon,
            beacon::MachineSpec::LAB.base_crafting_speed,
            lab_speed_bonus,
        );
        total_lab_count = input.lab.count;
        sink_cap_per_s = input.lab.count * lab.packs_per_minute_per_type / 60.0;
        estimated_beacons += shared_beacon_count(input.lab.count, &input.lab.loadout);
        lab_power_entries.push(MachinePowerEntry {
            active_watts: lab_physics.active_power_watts,
            idle_drain_watts: lab_physics.idle_drain_watts,
            utilization: 0.0,
            count: input.lab.count,
        });
    }

    let total_beacons = overrides
        .distinct_beacon_count
        .unwrap_or(estimated_beacons);
    let beacon_watts_each = overrides.beacon_watts_each.unwrap_or(BEACON_ENERGY_WATTS);

    // --- Flow LP ------------------------------------------------------------
    let problem = FlowProblem {
        recipes: input.network.clone(),
        groups,
        supplies: input.supplies.clone(),
        objective: input.objective.clone(),
        sink_rate_cap_per_s: Some(sink_cap_per_s),
        transport_caps: input.transport_caps.clone(),
    };
    let flow = solve_flow(&problem)?;
    let sink_rate = flow.sink_rate_packs_per_s;

    // Fill machine utilizations from the solve (groups line up 1:1 with
    // assignments), then labs scale with the sink rate.
    let mut active_machines = 0.0;
    let mut machine_count_total = total_lab_count;
    for (entry, group_report) in power_entries.iter_mut().zip(&flow.groups) {
        entry.utilization = group_report.utilization;
        active_machines += entry.count * entry.utilization;
        machine_count_total += entry.count;
    }
    let lab_utilization = if sink_cap_per_s > 0.0 {
        (sink_rate / sink_cap_per_s).clamp(0.0, 1.0)
    } else {
        0.0
    };
    active_machines += total_lab_count * lab_utilization;
    for mut entry in lab_power_entries {
        entry.utilization = lab_utilization;
        power_entries.push(entry);
    }

    // --- Logistics ----------------------------------------------------------
    let mut robot_demand_items_per_s = 0.0;
    for (item, fraction) in &input.logistics.robot_delivered_fraction {
        if let Some(report) = flow.items.iter().find(|i| &i.item == item) {
            let consumed = report.consumed_by_recipes_per_s + report.consumed_by_sink_per_s;
            robot_demand_items_per_s += consumed * fraction.clamp(0.0, 1.0);
        }
    }
    let robot_report = analyze_robot_network(
        input.logistics.robot_count,
        input.logistics.roboport_count,
        &input.logistics.robot_params,
        &input.logistics.roboport_params,
        &logistics::RobotDemand {
            items_per_s: robot_demand_items_per_s,
            loaded_flight_tiles: input.logistics.loaded_flight_tiles,
            empty_flight_tiles: input.logistics.empty_flight_tiles,
        },
    );

    // --- Power --------------------------------------------------------------
    let power = power_breakdown(&PowerInputs {
        machines: power_entries,
        beacon_count: total_beacons,
        beacon_watts_each,
        roboport_count: input.logistics.roboport_count,
        roboport_params: input.logistics.roboport_params,
        robot_charging_w: robot_report.charging_demand_w,
        inserter_drain_w: input.logistics.inserter_drain_watts,
    });

    // --- UPS proxy ------------------------------------------------------------
    // Every solid item moved into or out of a machine or lab, and every import
    // unloaded from a wagon, is one arm transfer. This is the physical work the
    // arms do; it depends on the solved flow only, never on how many idle
    // machines share the stamp.
    let arm_items_per_s: f64 = flow
        .items
        .iter()
        .filter(|i| !bridge::is_fluid_name(&i.item))
        .map(|i| i.produced_per_s + i.consumed_by_recipes_per_s + i.consumed_by_sink_per_s + i.import_per_s)
        .sum();
    let active_inserters =
        logistics::active_inserter_equivalents(arm_items_per_s, &input.logistics.arm_capacities_ips);
    let ups = ups_proxy(
        vec![
            ("active_machines".to_string(), active_machines),
            (
                "idle_machines".to_string(),
                (machine_count_total - active_machines).max(0.0),
            ),
            ("inserters".to_string(), input.logistics.inserter_count),
            ("active_inserters".to_string(), active_inserters),
            ("beacons".to_string(), total_beacons),
            ("belt_tiles".to_string(), input.logistics.belt_tiles),
            ("fluid_entities".to_string(), input.logistics.fluid_entity_count),
            (
                "fluid_endpoints".to_string(),
                input.logistics.fluid_endpoint_count.unwrap_or(estimated_fluid_endpoints),
            ),
            ("active_robots".to_string(), robot_report.active_robots),
            ("requester_chests".to_string(), input.logistics.requester_chest_count),
            ("roboports".to_string(), input.logistics.roboport_count),
            ("logistic_chests".to_string(), input.logistics.logistic_chest_count),
            ("trains".to_string(), input.logistics.train_count),
        ],
        input.ups_weights.as_deref(),
    );

    // --- Objectives ------------------------------------------------------------
    let spm = flow.spm;
    let spm_per_1000_tiles = if input.footprint_tiles > 0.0 {
        spm * 1000.0 / input.footprint_tiles
    } else {
        f64::INFINITY
    };
    let spm_per_gw = if power.total_gw > 1e-12 { spm / power.total_gw } else { f64::INFINITY };
    let spm_per_incremental_ms =
        if ups.incremental_ms > 1e-12 { spm / ups.incremental_ms } else { f64::INFINITY };

    Ok(EvalResult {
        spm,
        research_units_per_min: spm * (1.0 + lab.productivity),
        spm_per_1000_tiles,
        spm_per_gw,
        spm_per_incremental_ms,
        flow,
        lab,
        power,
        logistics: robot_report,
        ups,
    })
}

/// Total distinct beacons for `machines` machines each covered by
/// `beacons_per_machine` beacons that each serve `machines_per_beacon`
/// machines.
fn shared_beacon_count(machines: f64, loadout: &ModuleLoadout) -> f64 {
    if loadout.beacons_per_machine == 0 {
        return 0.0;
    }
    machines * loadout.beacons_per_machine as f64 / loadout.machines_per_beacon.max(1) as f64
}

// ---------------------------------------------------------------------------
// Nauvis benchmark preset (Factorio 2.1.25 base prototypes)
// ---------------------------------------------------------------------------

/// The complete Nauvis 7-pack production network with exact 2.1.25 recipe
/// numbers (ingredients, yields, crafting times, productivity eligibility,
/// categories). Kept as plain data so Phase 1 can replace it with values
/// extracted from `factorio-data`.
pub fn nauvis_recipe_network() -> Vec<RecipeDef> {
    let r = |name: &str, category: &str, energy: f64, prod: bool,
             ingredients: &[(&str, f64)], results: &[(&str, f64)]| RecipeDef {
        name: name.to_string(),
        category: category.to_string(),
        energy_seconds: energy,
        ingredients: ingredients.iter().map(|(i, a)| (i.to_string(), *a)).collect(),
        results: results.iter().map(|(i, a)| (i.to_string(), *a)).collect(),
        productivity_eligible: prod,
    };
    vec![
        r("iron-gear-wheel", "crafting", 0.5, true,
            &[("iron-plate", 2.0)], &[("iron-gear-wheel", 1.0)]),
        r("copper-cable", "crafting", 0.5, true,
            &[("copper-plate", 1.0)], &[("copper-cable", 2.0)]),
        r("electronic-circuit", "crafting", 0.5, true,
            &[("iron-plate", 1.0), ("copper-cable", 3.0)], &[("electronic-circuit", 1.0)]),
        r("transport-belt", "crafting", 0.5, false,
            &[("iron-plate", 1.0), ("iron-gear-wheel", 1.0)], &[("transport-belt", 2.0)]),
        r("inserter", "crafting", 0.5, false,
            &[("electronic-circuit", 1.0), ("iron-gear-wheel", 1.0), ("iron-plate", 1.0)],
            &[("inserter", 1.0)]),
        r("firearm-magazine", "crafting", 1.0, false,
            &[("iron-plate", 4.0)], &[("firearm-magazine", 1.0)]),
        r("piercing-rounds-magazine", "crafting", 6.0, false,
            &[("firearm-magazine", 2.0), ("steel-plate", 1.0), ("copper-plate", 2.0)],
            &[("piercing-rounds-magazine", 2.0)]),
        r("grenade", "crafting", 8.0, false,
            &[("iron-plate", 5.0), ("coal", 10.0)], &[("grenade", 1.0)]),
        r("stone-brick", "smelting", 3.2, true,
            &[("stone", 2.0)], &[("stone-brick", 1.0)]),
        r("stone-wall", "crafting", 0.5, false,
            &[("stone-brick", 5.0)], &[("stone-wall", 1.0)]),
        r("iron-stick", "crafting", 0.5, true,
            &[("iron-plate", 1.0)], &[("iron-stick", 2.0)]),
        r("rail", "crafting", 0.5, false,
            &[("stone", 1.0), ("iron-stick", 1.0), ("steel-plate", 1.0)], &[("rail", 2.0)]),
        r("pipe", "crafting", 0.5, false,
            &[("iron-plate", 1.0)], &[("pipe", 1.0)]),
        r("engine-unit", "advanced-crafting", 10.0, true,
            &[("steel-plate", 1.0), ("iron-gear-wheel", 1.0), ("pipe", 2.0)], &[("engine-unit", 1.0)]),
        r("electric-furnace", "crafting", 5.0, false,
            &[("steel-plate", 10.0), ("advanced-circuit", 5.0), ("stone-brick", 10.0)],
            &[("electric-furnace", 1.0)]),
        r("productivity-module", "crafting", 15.0, false,
            &[("advanced-circuit", 5.0), ("electronic-circuit", 5.0)], &[("productivity-module", 1.0)]),
        r("advanced-circuit", "crafting", 6.0, true,
            &[("electronic-circuit", 2.0), ("plastic-bar", 2.0), ("copper-cable", 4.0)],
            &[("advanced-circuit", 1.0)]),
        r("plastic-bar", "chemistry", 1.0, true,
            &[("petroleum-gas", 20.0), ("coal", 1.0)], &[("plastic-bar", 2.0)]),
        r("sulfur", "chemistry", 1.0, true,
            &[("water", 30.0), ("petroleum-gas", 30.0)], &[("sulfur", 2.0)]),
        r("sulfuric-acid", "chemistry", 1.0, true,
            &[("sulfur", 5.0), ("iron-plate", 1.0), ("water", 100.0)], &[("sulfuric-acid", 50.0)]),
        r("battery", "chemistry", 4.0, true,
            &[("sulfuric-acid", 20.0), ("iron-plate", 1.0), ("copper-plate", 1.0)], &[("battery", 1.0)]),
        r("lubricant", "chemistry", 1.0, true,
            &[("heavy-oil", 10.0)], &[("lubricant", 10.0)]),
        r("electric-engine-unit", "crafting-with-fluid", 10.0, true,
            &[("engine-unit", 1.0), ("lubricant", 15.0), ("electronic-circuit", 2.0)],
            &[("electric-engine-unit", 1.0)]),
        r("flying-robot-frame", "crafting", 20.0, true,
            &[("electric-engine-unit", 1.0), ("battery", 2.0), ("steel-plate", 1.0),
             ("electronic-circuit", 3.0)], &[("flying-robot-frame", 1.0)]),
        r("processing-unit", "crafting-with-fluid", 10.0, true,
            &[("electronic-circuit", 20.0), ("advanced-circuit", 2.0), ("sulfuric-acid", 5.0)],
            &[("processing-unit", 1.0)]),
        r("low-density-structure", "crafting", 15.0, true,
            &[("steel-plate", 2.0), ("copper-plate", 20.0), ("plastic-bar", 5.0)],
            &[("low-density-structure", 1.0)]),
        r("basic-oil-processing", "oil-processing", 5.0, true,
            &[("crude-oil", 100.0)], &[("petroleum-gas", 45.0)]),
        r("advanced-oil-processing", "oil-processing", 5.0, true,
            &[("water", 50.0), ("crude-oil", 100.0)],
            &[("heavy-oil", 25.0), ("light-oil", 45.0), ("petroleum-gas", 55.0)]),
        r("heavy-oil-cracking", "chemistry", 2.0, true,
            &[("water", 30.0), ("heavy-oil", 40.0)], &[("light-oil", 30.0)]),
        r("light-oil-cracking", "chemistry", 2.0, true,
            &[("water", 30.0), ("light-oil", 30.0)], &[("petroleum-gas", 20.0)]),
        r("solid-fuel-from-heavy-oil", "chemistry", 1.0, true,
            &[("heavy-oil", 20.0)], &[("solid-fuel", 1.0)]),
        r("solid-fuel-from-light-oil", "chemistry", 1.0, true,
            &[("light-oil", 10.0)], &[("solid-fuel", 1.0)]),
        r("solid-fuel-from-petroleum-gas", "chemistry", 1.0, true,
            &[("petroleum-gas", 20.0)], &[("solid-fuel", 1.0)]),
        r("rocket-fuel", "crafting-with-fluid", 15.0, true,
            &[("solid-fuel", 10.0), ("light-oil", 10.0)], &[("rocket-fuel", 1.0)]),
        r("automation-science-pack", "crafting", 5.0, true,
            &[("copper-plate", 1.0), ("iron-gear-wheel", 1.0)], &[("automation-science-pack", 1.0)]),
        r("logistic-science-pack", "crafting", 6.0, true,
            &[("inserter", 1.0), ("transport-belt", 1.0)], &[("logistic-science-pack", 1.0)]),
        r("military-science-pack", "crafting", 10.0, true,
            &[("piercing-rounds-magazine", 1.0), ("grenade", 1.0), ("stone-wall", 2.0)],
            &[("military-science-pack", 2.0)]),
        r("chemical-science-pack", "crafting", 24.0, true,
            &[("engine-unit", 2.0), ("advanced-circuit", 3.0), ("sulfur", 1.0)],
            &[("chemical-science-pack", 2.0)]),
        r("production-science-pack", "crafting", 21.0, true,
            &[("electric-furnace", 1.0), ("productivity-module", 1.0), ("rail", 30.0)],
            &[("production-science-pack", 3.0)]),
        r("utility-science-pack", "crafting", 21.0, true,
            &[("low-density-structure", 3.0), ("processing-unit", 2.0), ("flying-robot-frame", 1.0)],
            &[("utility-science-pack", 3.0)]),
    ]
}

/// Standard external supplies for the benchmark: plates/coal/stone by 1-2
/// train, crude oil and water by pipe, space packs by train.
pub fn nauvis_benchmark_supplies(
    plates_per_s: f64,
    crude_oil_per_s: f64,
    water_per_s: f64,
    space_packs_per_s: f64,
) -> Vec<Supply> {
    let s = |item: &str, cap: f64| Supply { item: item.to_string(), max_rate_per_s: cap };
    vec![
        s("iron-plate", plates_per_s),
        s("copper-plate", plates_per_s),
        s("steel-plate", plates_per_s),
        s("coal", plates_per_s),
        s("stone", plates_per_s),
        s("crude-oil", crude_oil_per_s),
        s("water", water_per_s),
        s("space-science-pack", space_packs_per_s),
    ]
}

/// Build a benchmark-conformant Nauvis input:
/// * every recipe gets `machines_per_recipe` machines of the right type
///   (AM3 / electric furnace / chemical plant / oil refinery by category);
/// * productivity-eligible machines are filled with productivity-module-2
///   (the benchmark mandate), non-eligible ones with speed-module-2;
/// * beacons carry 2x speed-module-2 and are shared between
///   `machines_per_beacon` machines;
/// * labs get 2x productivity-module-2 (plus the same beacons) and
///   laboratory-speed-6 research.
pub fn nauvis_benchmark_input(
    machines_per_recipe: f64,
    lab_count: f64,
    beacons_per_machine: usize,
    machines_per_beacon: usize,
    supplies: Vec<Supply>,
    footprint_tiles: f64,
) -> AnalyticalInput {
    let network = nauvis_recipe_network();
    let mut machines = Vec::with_capacity(network.len());
    for (index, recipe) in network.iter().enumerate() {
        let spec = match recipe.category.as_str() {
            "smelting" => beacon::MachineSpec::ELECTRIC_FURNACE,
            "chemistry" => beacon::MachineSpec::CHEMICAL_PLANT,
            "oil-processing" => beacon::MachineSpec::OIL_REFINERY,
            _ => beacon::MachineSpec::ASSEMBLING_MACHINE_3,
        };
        // The benchmark mandates prod-2 everywhere it works; everything else
        // runs speed-2 instead (prod modules cannot even be inserted into
        // machines running non-eligible recipes).
        let filler = if recipe.productivity_eligible { MODULE_PRODUCTIVITY_2 } else { MODULE_SPEED_2 };
        let loadout = ModuleLoadout {
            machine_modules: vec![filler; spec.module_slots],
            beacon_modules: vec![MODULE_SPEED_2; 2],
            beacons_per_machine,
            machines_per_beacon,
        };
        machines.push(MachineAssignment {
            recipe_index: index,
            machine_count: machines_per_recipe,
            machine: spec,
            loadout,
        });
    }
    let lab = LabSetup {
        count: lab_count,
        loadout: ModuleLoadout {
            machine_modules: vec![MODULE_PRODUCTIVITY_2; 2],
            beacon_modules: vec![MODULE_SPEED_2; 2],
            beacons_per_machine,
            machines_per_beacon,
        },
    };
    let objective = ObjectiveSpec {
        produced_items: vec![
            "automation-science-pack".to_string(),
            "logistic-science-pack".to_string(),
            "military-science-pack".to_string(),
            "chemical-science-pack".to_string(),
            "production-science-pack".to_string(),
            "utility-science-pack".to_string(),
        ],
        imported_items: vec!["space-science-pack".to_string()],
    };
    AnalyticalInput {
        network,
        machines,
        lab,
        beacon: BeaconPhysics::default(),
        supplies,
        transport_caps: Vec::new(),
        objective,
        unit_time_seconds: 60.0,
        packs_per_unit_per_type: 1.0,
        logistics: LogisticsInput::default(),
        ups_weights: None,
        footprint_tiles,
    }
}

/// Full-network LP used by the flow-module speed test.
#[cfg(test)]
pub(crate) fn nauvis_full_flow_problem_for_tests() -> FlowProblem {
    let input = nauvis_benchmark_input(
        200.0,
        60.0,
        0,
        1,
        nauvis_benchmark_supplies(f64::INFINITY, f64::INFINITY, f64::INFINITY, 100.0),
        10_000.0,
    );
    let mut groups: Vec<MachineGroup> = Vec::with_capacity(input.machines.len());
    for assignment in &input.machines {
        let recipe = &input.network[assignment.recipe_index];
        let physics = machine_physics(
            assignment.machine,
            &assignment.loadout,
            &input.beacon,
            recipe.productivity_eligible,
        );
        groups.push(MachineGroup {
            recipe_index: assignment.recipe_index,
            machine_count: assignment.machine_count,
            crafts_per_second_per_machine: physics.effective_crafting_speed / recipe.energy_seconds,
            productivity: physics.productivity,
        });
    }
    let lab = lab_rates(
        input.unit_time_seconds,
        input.packs_per_unit_per_type,
        &input.lab.loadout,
        &input.beacon,
        beacon::MachineSpec::LAB.base_crafting_speed,
        LAB_SPEED_RESEARCH_BONUS_L6,
    );
    FlowProblem {
        recipes: input.network,
        groups,
        supplies: input.supplies,
        objective: input.objective,
        sink_rate_cap_per_s: Some(input.lab.count * lab.packs_per_minute_per_type / 60.0),
        transport_caps: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-8, "{a} vs {b}");
    }

    fn baseline_input(labs: f64) -> AnalyticalInput {
        nauvis_benchmark_input(
            200.0,
            labs,
            0, // no beacons in the baseline
            1,
            nauvis_benchmark_supplies(f64::INFINITY, f64::INFINITY, f64::INFINITY, 100.0),
            10_000.0,
        )
    }

    #[test]
    fn benchmark_baseline_is_lab_limited() {
        // 60 labs * 2.8 packs/min each = 168 SPM (Lab Speed 6 + 2x prod-2).
        let input = baseline_input(60.0);
        let result = evaluate_analytical(&input).unwrap();
        close(result.spm, 168.0);
        // Research completes 12% faster than packs are consumed.
        close(result.research_units_per_min, 168.0 * 1.12);
        close(result.lab.effective_speed, 2.8);
        // Lab capacity is the binding bottleneck.
        let sink_binding = result.flow.bottlenecks.iter().any(|b| matches!(b, flow::Bottleneck::SinkCapacity { .. }));
        assert!(sink_binding, "bottlenecks: {:?}", result.flow.bottlenecks);
        // Space packs arrive at exactly the sink rate.
        let space = result.flow.items.iter().find(|i| i.item == "space-science-pack").unwrap();
        close(space.import_per_s, 168.0 / 60.0);
        // All six packs are produced at exactly the sink rate.
        for pack in &input.objective.produced_items {
            let report = result.flow.items.iter().find(|i| &i.item == pack).unwrap();
            close(report.produced_per_s, 168.0 / 60.0);
            close(report.consumed_by_sink_per_s, 168.0 / 60.0);
            assert!(report.utilization < 1.0);
        }
        // Machine capacity is ample: every group below 100%.
        assert!(result.flow.groups.iter().all(|g| g.utilization < 1.0));
    }

    #[test]
    fn objectives_are_consistent_with_reports() {
        let input = baseline_input(60.0);
        let result = evaluate_analytical(&input).unwrap();
        close(result.spm_per_1000_tiles, result.spm * 1000.0 / 10_000.0);
        close(result.spm_per_gw, result.spm / result.power.total_gw);
        assert!(result.spm_per_gw > 0.0);
        assert!(result.power.total_w > 0.0);
        // Machine active power is utilization-scaled: with every group idle
        // part of the time, active draw is strictly below the max envelope.
        let envelope: f64 = result
            .flow
            .groups
            .iter()
            .map(|g| g.capacity_crafts_per_s)
            .sum();
        assert!(envelope > 0.0);
        // Baseline has no beacons and no robots.
        close(result.power.beacon_w, 0.0);
        close(result.power.robot_charging_w, 0.0);
        assert!(result.spm_per_incremental_ms > 0.0);
        // Resources per science set are populated for every external input.
        for item in ["iron-plate", "copper-plate", "steel-plate", "coal", "stone", "crude-oil", "water"] {
            assert!(
                result.flow.input_resources_per_science_set.iter().any(|(i, _)| i == item),
                "missing {item} in resources per set"
            );
        }
    }

    #[test]
    fn beaconed_benchmark_hits_higher_lab_rate() {
        // 4 beacons per machine, each shared by 4 machines, 2x speed-2 in
        // each beacon. Labs: speed multiplier 1 - 0.2 + 4 * (0.6 * 1.5 * 0.5)
        // = 2.6 -> effective speed 3.5 * 2.6 = 9.1 -> 60 labs = 546 SPM.
        let input = nauvis_benchmark_input(
            200.0,
            60.0,
            4,
            4,
            nauvis_benchmark_supplies(f64::INFINITY, f64::INFINITY, f64::INFINITY, 100.0),
            10_000.0,
        );
        let result = evaluate_analytical(&input).unwrap();
        close(result.lab.effective_speed, 9.1);
        close(result.spm, 546.0);
        close(result.research_units_per_min, 546.0 * 1.12);
        // Beacon count: 40 recipes * 200 machines * 4 / 4 + 60 labs * 4 / 4.
        close(result.power.beacon_w, (40.0 * 200.0 + 60.0) * BEACON_ENERGY_WATTS);
        // All machine groups keep headroom at this SPM.
        assert!(result.flow.groups.iter().all(|g| g.utilization < 1.0));
    }

    #[test]
    fn supply_cap_binds_and_is_reported() {
        // Iron-plate delivery capped at 10/s: the whole base throttles to it.
        let mut input = baseline_input(60.0);
        for supply in input.supplies.iter_mut() {
            if supply.item == "iron-plate" {
                supply.max_rate_per_s = 10.0;
            }
        }
        let result = evaluate_analytical(&input).unwrap();
        assert!(result.spm < 60.0, "spm {}", result.spm);
        let iron_binding = result.flow.bottlenecks.iter().any(|b| matches!(
            b,
            flow::Bottleneck::SupplyCap { item, utilization, .. }
                if item == "iron-plate" && *utilization > 1.0 - 1e-9
        ));
        assert!(iron_binding, "bottlenecks: {:?}", result.flow.bottlenecks);
        let iron = result.flow.items.iter().find(|i| i.item == "iron-plate").unwrap();
        close(iron.import_per_s, 10.0);
    }

    #[test]
    fn robot_logistics_feed_the_power_breakdown() {
        // Everything moves by robot: 40+40 tile trips, 200 robots,
        // 5 roboports. The charging demand must show up in the power total.
        let mut input = baseline_input(60.0);
        input.logistics.robot_count = 200.0;
        input.logistics.roboport_count = 5.0;
        input.logistics.loaded_flight_tiles = 40.0;
        input.logistics.empty_flight_tiles = 40.0;
        input.logistics
            .robot_delivered_fraction
            .push(("automation-science-pack".to_string(), 1.0));
        let result = evaluate_analytical(&input).unwrap();
        // 168/min automation packs = 2.8 items/s robot demand.
        close(result.logistics.demand_items_per_s, 168.0 / 60.0);
        // 0.7 trips/s * flight energy (distance + 3 kW airborne drain).
        let trip_energy =
            80.0 * 5_000.0 + (80.0 / 10.2) * logistics::ROBOT_AIRBORNE_DRAIN_W;
        close(result.logistics.charging_demand_w, (168.0 / 60.0 / 4.0) * trip_energy);
        assert!(!result.logistics.charging_congested);
        assert!(result.power.robot_charging_w > 0.0);
        // Roboport idle draw joins the breakdown.
        close(result.power.roboport_base_w, 5.0 * 50_000.0);
    }

    #[test]
    fn out_of_range_recipe_index_is_an_error() {
        let mut input = baseline_input(60.0);
        input.machines.push(MachineAssignment {
            recipe_index: 999,
            machine_count: 1.0,
            machine: beacon::MachineSpec::ASSEMBLING_MACHINE_3,
            loadout: ModuleLoadout::empty(),
        });
        assert!(matches!(
            evaluate_analytical(&input),
            Err(EvalError::RecipeIndexOutOfRange { .. })
        ));
    }

    #[test]
    fn external_item_double_production_is_an_error() {
        // Someone both supplies iron plates by train and smelts them inside.
        let input = AnalyticalInput {
            network: nauvis_recipe_network(),
            machines: Vec::new(),
            lab: LabSetup { count: 1.0, loadout: ModuleLoadout::empty() },
            beacon: BeaconPhysics::default(),
            supplies: vec![Supply { item: "iron-plate".to_string(), max_rate_per_s: 10.0 }],
            transport_caps: Vec::new(),
            objective: ObjectiveSpec {
                produced_items: vec![],
                imported_items: vec!["iron-plate".to_string()],
            },
            unit_time_seconds: 60.0,
            packs_per_unit_per_type: 1.0,
            logistics: LogisticsInput::default(),
            ups_weights: None,
            footprint_tiles: 100.0,
        };
        // The preset network does not produce iron-plate (plates arrive by
        // train), so this specific combination is actually fine; instead,
        // verify the guard directly with a synthetic network.
        let mut input = input;
        input.network = vec![RecipeDef {
            name: "iron-plate-smelting".to_string(),
            category: "smelting".to_string(),
            energy_seconds: 3.2,
            ingredients: vec![("iron-ore".to_string(), 1.0)],
            results: vec![("iron-plate".to_string(), 1.0)],
            productivity_eligible: true,
        }];
        input.machines.push(MachineAssignment {
            recipe_index: 0,
            machine_count: 1.0,
            machine: beacon::MachineSpec::ELECTRIC_FURNACE,
            loadout: ModuleLoadout::empty(),
        });
        assert!(matches!(
            evaluate_analytical(&input),
            Err(EvalError::ExternalItemProduced { .. })
        ));
    }

    #[test]
    fn overrides_bill_distinct_beacons_and_exact_heterogeneous_labs() {
        // Minimal 1-item imported sink so non-lab machine active power is strictly 0 W.
        let mut input = AnalyticalInput {
            network: Vec::new(),
            machines: Vec::new(),
            lab: LabSetup {
                count: 2.0,
                loadout: ModuleLoadout::plain(2, MODULE_PRODUCTIVITY_2),
            },
            beacon: BeaconPhysics::default(),
            supplies: vec![Supply {
                item: "space-science-pack".to_string(),
                max_rate_per_s: 100.0,
            }],
            transport_caps: Vec::new(),
            objective: ObjectiveSpec {
                produced_items: Vec::new(),
                imported_items: vec!["space-science-pack".to_string()],
            },
            unit_time_seconds: 60.0,
            packs_per_unit_per_type: 1.0,
            logistics: LogisticsInput::default(),
            ups_weights: None,
            footprint_tiles: 100.0,
        };

        // Group A: 1 unbeaconed lab with 2x Prod 2 -> 2.8 packs/min, prod 0.12, 132 kW active.
        // Group B: 1 lab with 2x Speed 2 and 4 beacons (2x Speed 2 each):
        //   beacon_speed = 4 * 1.5 * 0.5 * 0.60 = +1.80 -> speed_mult = 1 + 0.60 + 1.80 = 3.40
        //   packs/min = 3.5 * 3.40 = 11.9, prod 0.0
        //   beacon_cons = 4 * 1.5 * 0.5 * 1.20 = +3.60 -> cons_mult = 1 + 1.20 + 3.60 = 5.80
        //   active_w = 60_000 * 5.80 = 348 kW.
        let lab_a = LabGroup {
            count: 1.0,
            machine: beacon::MachineSpec::LAB,
            loadout: ModuleLoadout::plain(2, MODULE_PRODUCTIVITY_2),
        };
        let lab_b = LabGroup {
            count: 1.0,
            machine: beacon::MachineSpec::LAB,
            loadout: ModuleLoadout {
                machine_modules: vec![MODULE_SPEED_2; 2],
                beacon_modules: vec![MODULE_SPEED_2; 2],
                beacons_per_machine: 4,
                machines_per_beacon: 1,
            },
        };

        // At 100% lab utilization, distinct_beacon_count = 3 (overrides the 4-link estimate).
        let overrides = ExactLayoutOverrides {
            distinct_beacon_count: Some(3.0),
            beacon_watts_each: Some(BEACON_ENERGY_WATTS),
            lab_groups: Some(vec![lab_a.clone(), lab_b.clone()]),
            lab_speed_research_bonus: Some(LAB_SPEED_RESEARCH_BONUS_L6),
        };
        let full = evaluate_analytical_with_overrides(&input, &overrides).unwrap();
        close(full.spm, 2.8 + 11.9);
        close(full.research_units_per_min, 2.8 * 1.12 + 11.9 * 1.0);
        close(full.power.machine_active_w, 132_000.0 + 348_000.0);
        close(full.power.beacon_w, 3.0 * BEACON_ENERGY_WATTS);

        // At 50% lab utilization (cap space-science-pack to half of 14.7 SPM = 7.35/60 packs/s).
        input.supplies = vec![Supply {
            item: "space-science-pack".to_string(),
            max_rate_per_s: (2.8 + 11.9) * 0.5 / 60.0,
        }];
        let half = evaluate_analytical_with_overrides(&input, &overrides).unwrap();
        close(half.spm, (2.8 + 11.9) * 0.5);
        close(half.research_units_per_min, (2.8 * 1.12 + 11.9) * 0.5);
        close(half.power.machine_active_w, (132_000.0 + 348_000.0) * 0.5);
        close(half.power.beacon_w, 3.0 * BEACON_ENERGY_WATTS);

        // Zero lab groups -> 0 SPM, 0 lab active power.
        let zero_overrides = ExactLayoutOverrides {
            distinct_beacon_count: Some(0.0),
            beacon_watts_each: Some(BEACON_ENERGY_WATTS),
            lab_groups: Some(Vec::new()),
            lab_speed_research_bonus: Some(0.0),
        };
        let zero = evaluate_analytical_with_overrides(&input, &zero_overrides).unwrap();
        close(zero.spm, 0.0);
        close(zero.research_units_per_min, 0.0);
        close(zero.power.machine_active_w, 0.0);
        close(zero.power.beacon_w, 0.0);
    }
}
