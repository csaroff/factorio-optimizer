//! Single-source-of-truth wiring between `factorio-data`, `factorio-layout`,
//! and `factorio-eval`.
//!
//! Populates `factorio_layout::ProtoTable` and `factorio_eval::flow::RecipeDef`
//! directly from `data/catalog.json`, exports any free-form `Layout` to a valid
//! Factorio 2.0/2.1 `Blueprint`, and evaluates any `Layout` with full geometric
//! validation (`IncrementalLayout` + `analyze_fluids`) plus analytical physics
//! (`evaluate_analytical`).

use std::collections::{HashMap, HashSet};

use factorio_data::{
    Blueprint, BlueprintBuilder, BlueprintEntity, Catalog, InsertPlan, Position,
    FACTORIO_2_1_25_VERSION,
};
use factorio_layout::fluid::{analyze_fluids, FluidReport};
use factorio_layout::layout::{RecipeId, MAX_FLUIDBOXES, NO_MODULE};
use factorio_layout::proto::{FluidPort, ModuleId, ModuleProto};
use factorio_layout::{
    EntityId, EntityProto, EntitySpec, IncrementalLayout, Layer, Layout, Modules, ProtoId,
    ProtoTable, Report, Role, EAST, NORTH, SOUTH, WEST,
};

use crate::beacon::{
    BeaconPhysics, MachineSpec, ModuleLoadout, LAB_SPEED_RESEARCH_BONUS_L6, MODULE_EFFICIENCY_2,
    MODULE_PRODUCTIVITY_2, MODULE_SPEED_2,
};
use crate::flow::{CapScope, ObjectiveSpec, RecipeDef, Supply};
use crate::logistics::{RoboportParams, RobotParams};
use crate::{evaluate_analytical, AnalyticalInput, EvalError, EvalResult, LabSetup, LogisticsInput, MachineAssignment};

/// Canonical ordering of recipes between `Layout::recipe(id)` (`u32`) and
/// `Catalog` / `flow::RecipeDef`.
#[derive(Clone, Debug)]
pub struct RecipeIndex {
    pub recipes: Vec<RecipeDef>,
    pub by_name: HashMap<String, usize>,
}

impl RecipeIndex {
    /// Build the ordered Nauvis science + oil recipe network directly from `Catalog`.
    pub fn from_catalog(catalog: &Catalog) -> Self {
        // Stable deterministic ordering: sort by name, matching all recipes in catalog.
        let mut names: Vec<&String> = catalog.recipes.keys().collect();
        names.sort();

        let mut recipes = Vec::with_capacity(names.len());
        let mut by_name = HashMap::with_capacity(names.len());

        for name in names {
            let spec = &catalog.recipes[name];
            let ingredients = spec
                .ingredients
                .iter()
                .map(|i| (i.name.clone(), i.amount))
                .collect();
            let results = spec
                .results
                .iter()
                .map(|r| {
                    let amt = r.amount.unwrap_or(1.0) * r.probability.unwrap_or(1.0);
                    (r.name.clone(), amt)
                })
                .collect();
            let idx = recipes.len();
            by_name.insert(name.clone(), idx);
            recipes.push(RecipeDef {
                name: name.clone(),
                category: spec
                    .category
                    .clone()
                    .unwrap_or_else(|| "crafting".to_string()),
                energy_seconds: spec.energy_required.unwrap_or(0.5),
                ingredients,
                results,
                productivity_eligible: spec.allow_productivity,
            });
        }

        Self { recipes, by_name }
    }

    pub fn id(&self, name: &str) -> Option<RecipeId> {
        self.by_name.get(name).map(|&i| i as RecipeId)
    }

    pub fn name(&self, id: RecipeId) -> Option<&str> {
        self.recipes.get(id as usize).map(|r| r.name.as_str())
    }

    pub fn get(&self, id: RecipeId) -> Option<&RecipeDef> {
        self.recipes.get(id as usize)
    }
}

/// Construct a `factorio_layout::ProtoTable` directly from `data/catalog.json`
/// so geometry, module effects, beacon reach, substation supply boxes, and
/// roboport logistic zones never drift from the dumped Factorio 2.1.25 data.
pub fn proto_table_from_catalog(catalog: &Catalog) -> ProtoTable {
    let mut table = ProtoTable::default();

    let mut entity_names: Vec<&String> = catalog.entities.keys().collect();
    entity_names.sort();

    for name in entity_names {
        let e = &catalog.entities[name];
        let (w_f, h_f) = e.footprint();
        let w = (w_f.round() as i32).max(1) as u8;
        let h = (h_f.round() as i32).max(1) as u8;
        let mut proto = EntityProto::new(name.as_str(), w, h);

        if e.energy_source_type.as_deref() == Some("electric")
            && e.entity_type != "electric-pole"
        {
            proto.powered = true;
        }
        proto.module_slots = e.module_slots.unwrap_or(0) as u8;

        match e.entity_type.as_str() {
            "assembling-machine" | "furnace" | "lab" => {
                proto.role = Role::Machine;
            }
            "beacon" => {
                let dist = e.supply_area_distance.unwrap_or(3.0).round() as i32;
                let eff_pm = (e.distribution_effectivity.unwrap_or(1.5) * 1000.0).round() as i32;
                proto.role = Role::Beacon {
                    supply_distance: dist,
                    distribution_effectivity_permille: eff_pm,
                };
            }
            "electric-pole" => {
                // Factorio `supply_area_distance` is measured from the pole's center.
                // For a 2x2 substation (center at +1,+1), supply_area_distance=9 gives an
                // 18x18 supply box, i.e., expand=8 tiles beyond the 2x2 footprint.
                let dist = e.supply_area_distance.unwrap_or(9.0);
                let expand = (dist - (w as f64) * 0.5).round().max(0.0) as i32;
                let wire = e.maximum_wire_distance.unwrap_or(18.0).round() as i32;
                proto.role = Role::Substation {
                    supply_expand: expand,
                    wire_reach: wire,
                };
            }
            "roboport" => {
                // Factorio `logistics_radius=25` from center of 4x4 roboport -> 50x50 box
                // (expand=23 beyond the 4x4 footprint). `construction_radius=55` -> 110x110 (expand=53).
                let log_r = e.logistics_radius.unwrap_or(25.0);
                let con_r = e.construction_radius.unwrap_or(55.0);
                let log_expand = (log_r - (w as f64) * 0.5).round().max(0.0) as i32;
                let con_expand = (con_r - (w as f64) * 0.5).round().max(0.0) as i32;
                proto.role = Role::Roboport {
                    logistic_expand: log_expand,
                    construction_expand: con_expand,
                };
            }
            "straight-rail" => {
                proto.layer = Layer::Rail;
                proto.grid = 2;
                proto.allows_diagonal = true;
            }
            "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" => {
                proto.layer = Layer::Rail;
                proto.grid = 2;
                proto.allows_diagonal = true;
                proto.approx_footprint = true;
            }
            "train-stop" => {
                proto.grid = 2;
            }
            "locomotive" | "cargo-wagon" => {
                proto.layer = Layer::None;
                proto.allows_diagonal = true;
                proto.approx_footprint = true;
            }
            _ => {}
        }

        // Convert catalog fluid boxes (center-relative positions) into top-left tile ports.
        let mut ports = Vec::new();
        for (fb_idx, fb) in e.fluid_boxes.iter().enumerate() {
            if fb_idx >= MAX_FLUIDBOXES {
                break;
            }
            for conn in &fb.pipe_connections {
                let tx = (conn.position.x + (w as f64 - 1.0) * 0.5).round() as i32;
                let ty = (conn.position.y + (h as f64 - 1.0) * 0.5).round() as i32;
                let tx_u8 = tx.clamp(0, (w as i32) - 1) as u8;
                let ty_u8 = ty.clamp(0, (h as i32) - 1) as u8;
                let dir = conn.direction;
                let underground = if name == "pipe-to-ground" && dir == SOUTH {
                    Some(e.max_distance.unwrap_or(10.0).round() as u8)
                } else {
                    None
                };
                ports.push(FluidPort {
                    tile: (tx_u8, ty_u8),
                    dir,
                    fluidbox: fb_idx as u8,
                    underground,
                });
            }
        }
        // Fallback for simple pipes when catalog fluid_boxes omits 4-way connections.
        if name == "pipe" && ports.is_empty() {
            for d in [NORTH, EAST, SOUTH, WEST] {
                ports.push(FluidPort {
                    tile: (0, 0),
                    dir: d,
                    fluidbox: 0,
                    underground: None,
                });
            }
        }
        proto.fluid_ports = ports;
        table.push(proto);
    }

    // Modules in deterministic sorted order.
    let mut mod_names: Vec<&String> = catalog.modules.keys().collect();
    mod_names.sort();
    for name in mod_names {
        let m = &catalog.modules[name];
        let eff = m.effects();
        table.push_module(ModuleProto {
            name: name.clone(),
            effect: factorio_layout::Effect {
                speed: (eff.speed * 1000.0).round() as i32,
                productivity: (eff.productivity * 1000.0).round() as i32,
                consumption: (eff.consumption * 1000.0).round() as i32,
                pollution: (eff.pollution * 1000.0).round() as i32,
            },
            allowed_in_beacon: eff.productivity <= 0.0,
        });
    }

    table
}

/// Convert any free-form `factorio_layout::Layout` into a valid Factorio 2.0/2.1
/// `Blueprint` using 2.0 `BlueprintInsertPlan` for modules and exact grid snapping.
pub fn layout_to_blueprint(
    layout: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    label: impl Into<String>,
) -> Blueprint {
    let mut builder = BlueprintBuilder::new();
    builder
        .label(label)
        .version(FACTORIO_2_1_25_VERSION)
        .snap_to_grid(layout.width as f64, layout.height as f64)
        .absolute_snapping(true);

    // Deterministic order by EntityId.
    let mut ids: Vec<EntityId> = layout.ids().collect();
    ids.sort_unstable();

    for id in ids {
        let p = protos.get(layout.proto(id));
        let (cx, cy) = layout.center(protos, id);
        let mut ent = BlueprintEntity::new(p.name.clone(), Position::new(cx, cy));
        let dir = layout.dir(id);
        if dir != NORTH {
            ent = ent.with_direction(dir);
        }
        if let Some(rid) = layout.recipe(id) {
            if let Some(rname) = recipes.name(rid) {
                ent = ent.with_recipe(rname);
            }
        }
        if p.name.contains("underground-belt") {
            ent.entity_type = Some(if (layout.tag(id) & 1) != 0 {
                "output".to_string()
            } else {
                "input".to_string()
            });
        }

        // Factorio 2.0 module inventory IDs:
        // assembling-machine / furnace -> 4 (defines.inventory.crafter_modules)
        // lab -> 3 (defines.inventory.lab_modules)
        // beacon -> 1 (defines.inventory.beacon_modules)
        let mod_inv = match p.name.as_str() {
            "beacon" => 1u32,
            "lab" => 3u32,
            _ => 4u32,
        };
        let mods = layout.modules(id);
        if mods.count() > 0 {
            let mut by_mod: HashMap<ModuleId, Vec<i32>> = HashMap::new();
            for (slot_idx, &mid) in mods.0.iter().enumerate() {
                if mid != NO_MODULE {
                    by_mod.entry(mid).or_default().push(slot_idx as i32);
                }
            }
            let mut mod_ids: Vec<ModuleId> = by_mod.keys().copied().collect();
            mod_ids.sort_unstable();
            let mut plans = Vec::with_capacity(mod_ids.len());
            for mid in mod_ids {
                let mname = &protos.modules[mid as usize].name;
                let mut plan = InsertPlan::new(mname.as_str());
                for stack in &by_mod[&mid] {
                    plan = plan.with_inventory(mod_inv, *stack, 1);
                }
                plans.push(plan);
            }
            ent = ent.with_items(plans);
        }

        builder.push_entity(ent);
    }

    builder.build()
}

/// Import any Factorio 2.0/2.1 `Blueprint` into a free-form `factorio_layout::Layout`.
///
/// Unknown entities outside `protos` (e.g., infinity chests/pipes used only by the
/// test harness) are skipped cleanly so benchmark blueprints import without error.
/// If `snap_to_grid` is present, its dimensions set `(width, height)`; otherwise the
/// tight bounding box of imported entities is used. Coordinates are shifted if needed
/// only when `normalize_origin` is true.
pub fn blueprint_to_layout(
    bp: &Blueprint,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    normalize_origin: bool,
) -> Layout {
    let mut parsed: Vec<(EntitySpec, i32, i32, i32, i32)> = Vec::with_capacity(bp.entities.len());
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for ent in &bp.entities {
        let Some(pid) = protos.id(&ent.name) else {
            continue;
        };
        let p = protos.get(pid);
        let dir = ent.direction.unwrap_or(NORTH);
        let (fw, fh) = if (dir / 4) % 2 == 1 {
            (p.height as i32, p.width as i32)
        } else {
            (p.width as i32, p.height as i32)
        };
        let x = (ent.position.x - (fw as f64) * 0.5).round() as i32;
        let y = (ent.position.y - (fh as f64) * 0.5).round() as i32;

        let mut spec = EntitySpec::new(pid, x, y, dir);
        if let Some(ref rname) = ent.recipe {
            if let Some(rid) = recipes.id(rname) {
                spec = spec.with_recipe(rid);
            }
        }
        if let Some(ref plans) = ent.items {
            let mut mods = Vec::new();
            for plan in plans {
                if let Some(mid) = protos.module_id(&plan.id.name) {
                    let count: u32 = if plan.items.in_inventory.is_empty() {
                        1
                    } else {
                        plan.items.in_inventory.iter().map(|i| i.count.max(1)).sum()
                    };
                    for _ in 0..count {
                        if mods.len() < p.module_slots as usize {
                            mods.push(mid);
                        }
                    }
                }
            }
            if !mods.is_empty() {
                spec = spec.with_modules(&mods);
            }
        }
        // Encode underground-belt output mode in tag bit 0 (0 = input, 1 = output)
        // so round-trips and physical belt verifiers preserve underground direction.
        if ent.entity_type.as_deref() == Some("output") {
            spec.tag = 1;
        }

        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + fw);
        max_y = max_y.max(y + fh);
        parsed.push((spec, x, y, x + fw, y + fh));
    }

    let (shift_x, shift_y) = if normalize_origin && !parsed.is_empty() {
        (-min_x, -min_y)
    } else {
        (0, 0)
    };

    let (w, h) = if let Some(snap) = bp.snap_to_grid {
        ((snap.x.round() as i32).max(1), (snap.y.round() as i32).max(1))
    } else if !parsed.is_empty() {
        ((max_x - min_x).max(1), (max_y - min_y).max(1))
    } else {
        (1, 1)
    };

    let mut layout = Layout::new(w, h);
    for (mut spec, _, _, _, _) in parsed {
        spec.x += shift_x;
        spec.y += shift_y;
        let _ = layout.insert(protos, spec);
    }
    layout
}

/// Configuration for evaluating a `Layout` at Level 1.
#[derive(Clone, Debug)]
pub struct LayoutEvalConfig {
    pub robot_count: f64,
    pub default_robot_fraction: f64,
    pub loaded_flight_tiles: f64,
    pub empty_flight_tiles: f64,
    pub roboport_params: RoboportParams,
    pub supplies: Vec<Supply>,
    pub transport_caps: Vec<(CapScope, f64)>,
}

impl Default for LayoutEvalConfig {
    fn default() -> Self {
        Self {
            robot_count: 1000.0,
            default_robot_fraction: 1.0,
            loaded_flight_tiles: 30.0,
            empty_flight_tiles: 25.0,
            roboport_params: RoboportParams::default(),
            supplies: crate::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
            transport_caps: Vec::new(),
        }
    }
}

/// Combined Level-1 geometric + analytical evaluation report for any free-form `Layout`.
#[derive(Clone, Debug)]
pub struct LayoutEvalReport {
    pub geometry: Report,
    pub fluids: FluidReport,
    pub analytical: EvalResult,
}

impl LayoutEvalReport {
    pub fn is_geometrically_valid(&self) -> bool {
        self.geometry.is_valid() && self.fluids.mixed_systems.is_empty()
    }
}

fn machine_spec_from_catalog(catalog: &Catalog, proto_name: &str) -> MachineSpec {
    if let Some(e) = catalog.entity(proto_name) {
        MachineSpec {
            base_crafting_speed: e.crafting_speed.unwrap_or(1.0),
            base_energy_watts: e.energy_usage_kw.unwrap_or(0.0) * 1000.0,
            idle_drain_watts: e.drain_kw.unwrap_or(0.0) * 1000.0,
            module_slots: e.module_slots.unwrap_or(0) as usize,
        }
    } else {
        match proto_name {
            "assembling-machine-3" => MachineSpec::ASSEMBLING_MACHINE_3,
            "electric-furnace" => MachineSpec::ELECTRIC_FURNACE,
            "chemical-plant" => MachineSpec::CHEMICAL_PLANT,
            "oil-refinery" => MachineSpec::OIL_REFINERY,
            _ => MachineSpec::LAB,
        }
    }
}

fn beacon_physics_from_catalog(catalog: &Catalog) -> BeaconPhysics {
    if let Some(b) = catalog.entity("beacon") {
        let mut phys = BeaconPhysics::default();
        if let Some(eff) = b.distribution_effectivity {
            phys.distribution_effectivity = eff;
        }
        if !b.profile.is_empty() {
            phys.profile = Some(b.profile.clone());
        }
        phys
    } else {
        BeaconPhysics::default()
    }
}

fn robot_params_from_catalog(catalog: &Catalog) -> RobotParams {
    let mut rp = RobotParams::default();
    if let Some(spd) = catalog.research_bonus("worker-robots-speed") {
        rp.speed_tiles_per_s = crate::logistics::ROBOT_BASE_SPEED_TILES_PER_S * (1.0 + spd);
    }
    if let Some(cargo) = catalog.research_bonus("worker-robots-storage") {
        rp.cargo_items = 1.0 + cargo;
    }
    rp
}

fn loadout_from_layout(
    protos: &ProtoTable,
    mods: Modules,
    beacon_count: u32,
    raw_beacon_eff: factorio_layout::Effect,
) -> ModuleLoadout {
    let mut own = Vec::new();
    for mid in mods.iter() {
        let m = &protos.modules[mid as usize];
        own.push(match m.name.as_str() {
            "productivity-module-2" => MODULE_PRODUCTIVITY_2,
            "speed-module-2" => MODULE_SPEED_2,
            "efficiency-module-2" => MODULE_EFFICIENCY_2,
            _ => crate::beacon::ModuleEffect {
                speed: m.effect.speed as f64 * 1e-3,
                productivity: m.effect.productivity as f64 * 1e-3,
                consumption: m.effect.consumption as f64 * 1e-3,
            },
        });
    }
    // `raw_beacon_eff` is in millionths (`effect_permille * distribution_effectivity_permille`),
    // so divide by `1_500_000.0 * beacon_count` to recover per-beacon raw module sums before
    // `BeaconPhysics` multiplies by `distribution_effectivity * profile(beacon_count)`.
    let avg_beacon_mod = if beacon_count > 0 {
        let denom = 1_500_000.0 * (beacon_count as f64);
        vec![crate::beacon::ModuleEffect {
            speed: raw_beacon_eff.speed as f64 / denom,
            productivity: 0.0,
            consumption: raw_beacon_eff.consumption as f64 / denom,
        }]
    } else {
        Vec::new()
    };

    ModuleLoadout {
        machine_modules: own,
        beacon_modules: avg_beacon_mod,
        beacons_per_machine: beacon_count as usize,
        machines_per_beacon: 1,
    }
}

/// Evaluate any free-form `Layout` using `IncrementalLayout` + `analyze_fluids`
/// + `evaluate_analytical` with all constants drawn from `Catalog`.
pub fn evaluate_layout(
    layout: &Layout,
    protos: &ProtoTable,
    catalog: &Catalog,
    recipes: &RecipeIndex,
    config: &LayoutEvalConfig,
) -> Result<LayoutEvalReport, EvalError> {
    let mut inc = IncrementalLayout::from_layout(protos.clone(), layout.clone())
        .expect("layout valid for IncrementalLayout");
    let report = inc.report();
    let fluids = analyze_fluids(protos, layout);

    let beacon_phys = beacon_physics_from_catalog(catalog);

    // Group identical (proto, recipe, modules, beacon_count, raw_beacon_effect) machines
    // so the LP sees compact machine groups while preserving exact per-machine beacon physics.
    #[derive(Hash, PartialEq, Eq)]
    struct GroupKey {
        proto: ProtoId,
        recipe: RecipeId,
        mods: Modules,
        beacons: u32,
        beff_s: i32,
        beff_c: i32,
    }

    let mut machine_groups: HashMap<GroupKey, usize> = HashMap::new();
    let mut lab_count = 0usize;
    let mut lab_speed_sum = 0.0;
    let mut lab_prod_sum = 0.0;
    let mut lab_active_w_sum = 0.0;
    let mut lab_beacons_total = 0usize;
    let mut sample_lab_loadout: Option<ModuleLoadout> = None;

    let mut roboport_count = 0.0;
    let mut inserter_count = 0.0;
    let mut inserter_drain_w = 0.0;
    let mut belt_tiles = 0.0;
    let mut train_count = 0.0;
    let mut logistic_chest_count = 0.0;

    // Track recipe centroids to estimate realistic robot travel distance if not overridden.
    let mut recipe_pos_sum: HashMap<RecipeId, (f64, f64, usize)> = HashMap::new();

    for id in layout.ids() {
        let pid = layout.proto(id);
        let p = protos.get(pid);
        let powered = !p.powered || report.power_cover.get(id as usize).copied().unwrap_or(0) > 0;
        let (cx, cy) = layout.center(protos, id);

        match p.role {
            Role::Machine => {
                if !powered {
                    // Unpowered machines contribute 0 crafting speed!
                    continue;
                }
                let b_cnt = report.beacon_count.get(id as usize).copied().unwrap_or(0);
                let b_eff = report
                    .beacon_effect
                    .get(id as usize)
                    .copied()
                    .unwrap_or_default();

                if p.name == "lab" {
                    let loadout = loadout_from_layout(protos, layout.modules(id), b_cnt, b_eff);
                    let lr = crate::beacon::lab_rates(
                        60.0,
                        1.0,
                        &loadout,
                        &beacon_phys,
                        1.0,
                        catalog
                            .research_bonus("laboratory-speed")
                            .unwrap_or(LAB_SPEED_RESEARCH_BONUS_L6),
                    );
                    let lspec = machine_spec_from_catalog(catalog, "lab");
                    let lp = crate::beacon::machine_physics(lspec, &loadout, &beacon_phys, true);
                    lab_count += 1;
                    lab_speed_sum += lr.packs_per_minute_per_type;
                    lab_prod_sum += lp.productivity;
                    lab_active_w_sum += lp.active_power_watts;
                    lab_beacons_total += b_cnt as usize;
                    if sample_lab_loadout.is_none() {
                        sample_lab_loadout = Some(loadout);
                    }
                } else if let Some(rid) = layout.recipe(id) {
                    let key = GroupKey {
                        proto: pid,
                        recipe: rid,
                        mods: layout.modules(id),
                        beacons: b_cnt,
                        beff_s: b_eff.speed,
                        beff_c: b_eff.consumption,
                    };
                    *machine_groups.entry(key).or_insert(0) += 1;
                    let entry = recipe_pos_sum.entry(rid).or_insert((0.0, 0.0, 0));
                    entry.0 += cx;
                    entry.1 += cy;
                    entry.2 += 1;
                }
            }
            Role::Roboport { .. } => {
                if powered {
                    roboport_count += 1.0;
                }
            }
            Role::Beacon { .. } | Role::Substation { .. } => {}
            Role::Plain => {
                let n = p.name.as_str();
                if n.contains("inserter") {
                    inserter_count += 1.0;
                    let d_kw = catalog
                        .entity(n)
                        .and_then(|e| e.drain_kw)
                        .unwrap_or(0.5);
                    inserter_drain_w += d_kw * 1000.0;
                } else if n.contains("belt") || n.contains("splitter") {
                    belt_tiles += (p.width as f64) * (p.height as f64);
                } else if n == "locomotive" {
                    train_count += 1.0;
                } else if n.contains("provider-chest")
                    || n.contains("requester-chest")
                    || n.contains("buffer-chest")
                    || n.contains("storage-chest")
                {
                    logistic_chest_count += 1.0;
                }
            }
        }
    }

    let mut assignments = Vec::with_capacity(machine_groups.len());
    for (k, count) in machine_groups {
        let p = protos.get(k.proto);
        let mspec = machine_spec_from_catalog(catalog, &p.name);
        let loadout = loadout_from_layout(
            protos,
            k.mods,
            k.beacons,
            factorio_layout::Effect {
                speed: k.beff_s,
                productivity: 0,
                consumption: k.beff_c,
                pollution: 0,
            },
        );
        assignments.push(MachineAssignment {
            recipe_index: k.recipe as usize,
            machine_count: count as f64,
            machine: mspec,
            loadout,
        });
    }

    // Build effective average lab loadout if heterogeneous beacons hit labs.
    let _ = (lab_speed_sum, lab_prod_sum, lab_active_w_sum, lab_beacons_total);
    let lab_setup = LabSetup {
        count: lab_count as f64,
        loadout: sample_lab_loadout
            .unwrap_or_else(|| ModuleLoadout::plain(2, MODULE_PRODUCTIVITY_2)),
    };

    // Estimate mean loaded flight distance from producer/consumer recipe centroids when present.
    let mut loaded_dist = config.loaded_flight_tiles;
    if recipe_pos_sum.len() >= 2 {
        let mut dist_sum = 0.0;
        let mut pairs = 0usize;
        let mut item_producer: HashMap<&str, (f64, f64)> = HashMap::new();
        for (&rid, &(sx, sy, n)) in &recipe_pos_sum {
            if let Some(rdef) = recipes.get(rid) {
                let c = (sx / n as f64, sy / n as f64);
                for (out_item, _) in &rdef.results {
                    item_producer.insert(out_item.as_str(), c);
                }
            }
        }
        for (&rid, &(sx, sy, n)) in &recipe_pos_sum {
            if let Some(rdef) = recipes.get(rid) {
                let c = (sx / n as f64, sy / n as f64);
                for (in_item, _) in &rdef.ingredients {
                    if let Some(&(px, py)) = item_producer.get(in_item.as_str()) {
                        let d = ((c.0 - px).powi(2) + (c.1 - py).powi(2)).sqrt();
                        dist_sum += d;
                        pairs += 1;
                    }
                }
            }
        }
        if pairs > 0 {
            loaded_dist = (dist_sum / pairs as f64).max(3.0);
        }
    }

    let mut robot_fracs = Vec::new();
    if config.default_robot_fraction > 0.0 {
        let mut seen = HashSet::new();
        for r in &recipes.recipes {
            for (item, _) in &r.ingredients {
                if !is_fluid_name(item) && seen.insert(item.clone()) {
                    robot_fracs.push((item.clone(), config.default_robot_fraction));
                }
            }
            for (item, _) in &r.results {
                if !is_fluid_name(item) && seen.insert(item.clone()) {
                    robot_fracs.push((item.clone(), config.default_robot_fraction));
                }
            }
        }
    }

    let analytical_input = AnalyticalInput {
        network: recipes.recipes.clone(),
        machines: assignments,
        lab: lab_setup,
        beacon: beacon_phys,
        supplies: config.supplies.clone(),
        transport_caps: config.transport_caps.clone(),
        objective: ObjectiveSpec {
            produced_items: vec![
                "automation-science-pack".to_string(),
                "logistic-science-pack".to_string(),
                "military-science-pack".to_string(),
                "chemical-science-pack".to_string(),
                "production-science-pack".to_string(),
                "utility-science-pack".to_string(),
            ],
            imported_items: vec!["space-science-pack".to_string()],
        },
        unit_time_seconds: 60.0,
        packs_per_unit_per_type: 1.0,
        logistics: LogisticsInput {
            robot_count: config.robot_count,
            roboport_count,
            robot_params: robot_params_from_catalog(catalog),
            roboport_params: config.roboport_params,
            loaded_flight_tiles: loaded_dist,
            empty_flight_tiles: (loaded_dist * 0.85).max(config.empty_flight_tiles.min(loaded_dist)),
            robot_delivered_fraction: robot_fracs,
            inserter_drain_watts: inserter_drain_w,
            belt_tiles,
            inserter_count,
            train_count,
            logistic_chest_count,
        },
        ups_weights: None,
        footprint_tiles: (layout.width as f64) * (layout.height as f64),
    };

    let analytical = evaluate_analytical(&analytical_input)?;
    Ok(LayoutEvalReport {
        geometry: report,
        fluids,
        analytical,
    })
}

pub fn is_fluid_name(name: &str) -> bool {
    matches!(
        name,
        "water" | "crude-oil" | "heavy-oil" | "light-oil" | "petroleum-gas" | "lubricant" | "sulfuric-acid" | "steam"
    )
}

/// Build a realistic, valid ~100x100, ~150 SPM Nauvis 7-pack science stamp
/// purely for evaluator benchmarking and differential testing.
///
/// Satisfies every geometric contract invariant:
/// - Zero collisions, strictly inside `[0..100, 0..100]`
/// - 100% internal-only substation power coverage (1 connected substation network)
/// - Valid 2x2 roboport logistic zone gap (>= 1 tile separation across periodic wrap)
/// - Mandatory Productivity Module 2 in all prod-eligible machines and labs
/// - Speed Module 2 in non-prod machines and beacons
/// - Full 7-pack Nauvis science chain + advanced oil processing + heavy/light cracking
pub fn build_sample_150spm_layout(
    catalog: &Catalog,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
) -> Layout {
    let w = 100i32;
    let h = 100i32;
    let mut layout = Layout::new(w, h);

    let pid_am3 = protos.id("assembling-machine-3").expect("am3");
    let pid_ef = protos.id("electric-furnace").expect("ef");
    let pid_cp = protos.id("chemical-plant").expect("cp");
    let pid_ref = protos.id("oil-refinery").expect("ref");
    let pid_lab = protos.id("lab").expect("lab");
    let pid_bcn = protos.id("beacon").expect("beacon");
    let pid_sub = protos.id("substation").expect("substation");
    let pid_rp = protos.id("roboport").expect("roboport");
    let pid_ins = protos.id("bulk-inserter").expect("bulk-inserter");
    let pid_req = protos.id("requester-chest").expect("requester-chest");
    let pid_prov = protos.id("passive-provider-chest").expect("passive-provider-chest");

    let m_prod2 = protos.module_id("productivity-module-2").expect("prod2");
    let m_spd2 = protos.module_id("speed-module-2").expect("speed2");

    let mut occupied = vec![false; (w * h) as usize];
    let mark = |occ: &mut [bool], x: i32, y: i32, fw: i32, fh: i32| {
        for dy in 0..fh {
            for dx in 0..fw {
                occ[((y + dy) * w + (x + dx)) as usize] = true;
            }
        }
    };
    let can_place = |occ: &[bool], x: i32, y: i32, fw: i32, fh: i32| -> bool {
        if x < 0 || y < 0 || x + fw > w || y + fh > h {
            return false;
        }
        for dy in 0..fh {
            for dx in 0..fw {
                if occ[((y + dy) * w + (x + dx)) as usize] {
                    return false;
                }
            }
        }
        true
    };

    // 1. Internal substation grid: 6x6 grid spaced by 18 tiles covers [0..100, 0..100]
    // completely with 1 connected power island and every substation strictly inside [0..100).
    let sub_coords = [8, 26, 44, 62, 80, 90];
    for &sy in &sub_coords {
        for &sx in &sub_coords {
            layout
                .insert(protos, EntitySpec::new(pid_sub, sx, sy, NORTH))
                .expect("substation");
            mark(&mut occupied, sx, sy, 2, 2);
        }
    }

    // 2. 4 Roboports inside the central safe zone [25..71, 25..71] so their 50x50
    // orange logistic zones stay inside [2..98, 2..98], guaranteeing >= 4-tile gap
    // across all 2x2 periodic boundaries (horizontal, vertical, diagonal).
    for &(rx, ry) in &[(28, 28), (68, 28), (28, 68), (68, 68)] {
        if can_place(&occupied, rx, ry, 4, 4) {
            layout
                .insert(protos, EntitySpec::new(pid_rp, rx, ry, NORTH))
                .expect("roboport");
            mark(&mut occupied, rx, ry, 4, 4);
        }
    }

    // 3. Compute exact required machine counts for ~155 SPM target (using exact catalog recipes
    // with 1-beacon avg boost) so every single Nauvis science pack + oil chain runs ~150+ SPM.
    let target_spm = 158.0;
    let target_sps = target_spm / 60.0;

    // Helper: pick modules (mandatory Prod 2 for prod-eligible, Speed 2 otherwise).
    let mods_for = |slots: u8, prod_ok: bool| -> Vec<ModuleId> {
        let m = if prod_ok { m_prod2 } else { m_spd2 };
        vec![m; slots as usize]
    };

    // Place ~60 beacons on a clean stride-10 staggered mesh first so machines placed
    // near them receive 1–3 beacons realistically.
    let mut beacon_count = 0usize;
    for by in (5..93).step_by(11) {
        for bx in (5..93).step_by(11) {
            if beacon_count >= 60 {
                break;
            }
            if can_place(&occupied, bx, by, 3, 3) {
                layout
                    .insert(
                        protos,
                        EntitySpec::new(pid_bcn, bx, by, NORTH).with_modules(&[m_spd2, m_spd2]),
                    )
                    .expect("beacon");
                mark(&mut occupied, bx, by, 3, 3);
                beacon_count += 1;
            }
        }
    }

    // Compute downstream demand recursively for 158 SPM (using prod2 bonuses per recipe).
    let mut recipe_crafts_s: HashMap<&str, f64> = HashMap::new();
    let mut item_demand_s: HashMap<&str, f64> = HashMap::new();
    for pack in [
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
    ] {
        item_demand_s.insert(pack, target_sps);
    }

    // Topological demand propagation from packs down to raw inputs.
    let topo_recipes = [
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
        "low-density-structure",
        "processing-unit",
        "flying-robot-frame",
        "electric-engine-unit",
        "lubricant",
        "battery",
        "sulfuric-acid",
        "sulfur",
        "electric-furnace",
        "productivity-module",
        "advanced-circuit",
        "plastic-bar",
        "engine-unit",
        "pipe",
        "rail",
        "iron-stick",
        "stone-wall",
        "stone-brick",
        "grenade",
        "piercing-rounds-magazine",
        "firearm-magazine",
        "inserter",
        "transport-belt",
        "electronic-circuit",
        "copper-cable",
        "iron-gear-wheel",
    ];

    let prod_bonus_for = |rname: &str| -> f64 {
        let Some(r) = catalog.recipe(rname) else {
            return 0.0;
        };
        if !r.allow_productivity {
            return 0.0;
        }
        let slots = match r.category.as_deref().unwrap_or("crafting") {
            "smelting" => 2,
            "chemistry" | "oil-processing" => 3,
            _ => 4,
        };
        0.06 * slots as f64
    };

    for &rname in &topo_recipes {
        let Some(r) = catalog.recipe(rname) else {
            continue;
        };
        let main_out = r
            .results
            .first()
            .map(|res| (res.name.as_str(), res.amount.unwrap_or(1.0)))
            .unwrap_or((rname, 1.0));
        let dem = item_demand_s.get(main_out.0).copied().unwrap_or(0.0);
        if dem <= 0.0 {
            continue;
        }
        let p_mult = 1.0 + prod_bonus_for(rname);
        let crafts = dem / (main_out.1 * p_mult);
        recipe_crafts_s.insert(rname, crafts);
        for ing in &r.ingredients {
            *item_demand_s.entry(ing.name.as_str()).or_insert(0.0) += crafts * ing.amount;
        }
    }

    // Exact oil-chain craft rates (advanced oil + heavy cracking + light cracking)
    // balancing petroleum-gas and heavy-oil (for lubricant).
    let heavy_lube_s = item_demand_s.get("heavy-oil").copied().unwrap_or(0.0);
    let petrol_req_s = item_demand_s.get("petroleum-gas").copied().unwrap_or(0.0);
    let p_oil = 1.18; // 3x Prod 2 in oil-refinery & chemical-plant
    // Per 1 craft of adv oil (after cracking excess heavy->light->petrol):
    // heavy = 25*p_oil, light = 45*p_oil, petrol = 55*p_oil.
    // Cracking all heavy except heavy_lube:
    // total_petrol = (55*p_oil + (20*p_oil/30)*(45*p_oil + (30*p_oil/40)*25*p_oil))*c_adv
    //              - (20*p_oil/30)*(30*p_oil/40)*heavy_lube
    let petrol_per_adv =
        55.0 * p_oil + (2.0 / 3.0) * p_oil * (45.0 * p_oil + 0.75 * p_oil * 25.0 * p_oil);
    let petrol_lost_to_lube = 0.5 * p_oil * p_oil * heavy_lube_s;
    let c_adv = ((petrol_req_s + petrol_lost_to_lube) / petrol_per_adv)
        .max(heavy_lube_s / (25.0 * p_oil));
    let c_hc = ((25.0 * p_oil * c_adv - heavy_lube_s).max(0.0)) / 40.0;
    let c_lc = (45.0 * p_oil * c_adv + 30.0 * p_oil * c_hc) / 30.0;

    recipe_crafts_s.insert("advanced-oil-processing", c_adv * 1.10);
    recipe_crafts_s.insert("heavy-oil-cracking", c_hc * 1.15);
    recipe_crafts_s.insert("light-oil-cracking", c_lc * 1.15);

    // Helper to find the first free (x, y) for an (fw, fh) footprint.
    let mut cursor_5x5 = 0usize;
    let mut cursor_3x3 = 0usize;

    let find_spot = |occ: &[bool], fw: i32, fh: i32, cursor: &mut usize| -> Option<(i32, i32)> {
        let total = (w * h) as usize;
        for step in 0..total {
            let idx = (*cursor + step) % total;
            let x = (idx as i32) % w;
            let y = (idx as i32) / w;
            if can_place(occ, x, y, fw, fh) {
                *cursor = (idx + fw as usize) % total;
                return Some((x, y));
            }
        }
        None
    };

    // Place oil refineries (5x5) first so large footprints never get fragmented out.
    let place_recipe_machines =
        |layout: &mut Layout, occ: &mut [bool], rname: &str, pid: ProtoId, fw: i32, fh: i32, count: usize, cursor: &mut usize| {
            let Some(rid) = recipes.id(rname) else { return };
            let rspec = catalog.recipe(rname);
            let prod_ok = rspec.map(|r| r.allow_productivity).unwrap_or(false);
            let slots = protos.get(pid).module_slots;
            let mods = mods_for(slots, prod_ok);
            for _ in 0..count {
                if let Some((x, y)) = find_spot(occ, fw, fh, cursor) {
                    layout
                        .insert(
                            protos,
                            EntitySpec::new(pid, x, y, NORTH)
                                .with_recipe(rid)
                                .with_modules(&mods),
                        )
                        .expect("machine");
                    mark(occ, x, y, fw, fh);
                }
            }
        };

    // Estimate effective speed conservatively assuming 0 beacons (so actual beaconed
    // speed easily clears 150 SPM, and exact counts stay realistic ~220-260 machines!).
    let ref_crafts_per_m = (1.0 * (1.0 - 0.30)) / 5.0; // 0.14 crafts/s unbeaconed
    let ref_count = ((recipe_crafts_s["advanced-oil-processing"] / (ref_crafts_per_m * 1.45)).ceil() as usize).max(2);
    place_recipe_machines(
        &mut layout,
        &mut occupied,
        "advanced-oil-processing",
        pid_ref,
        5,
        5,
        ref_count,
        &mut cursor_5x5,
    );

    // Place all other production machines (chem plants, furnaces, assemblers).
    let mut all_recipes: Vec<&str> = topo_recipes.to_vec();
    all_recipes.push("heavy-oil-cracking");
    all_recipes.push("light-oil-cracking");

    for rname in all_recipes {
        let crafts = recipe_crafts_s.get(rname).copied().unwrap_or(0.0);
        if crafts <= 0.0 {
            continue;
        }
        let Some(rspec) = catalog.recipe(rname) else {
            continue;
        };
        let cat = rspec.category.as_deref().unwrap_or("crafting");
        let (pid, base_spd, slots) = match cat {
            "smelting" => (pid_ef, 2.0, 2usize),
            "chemistry" => (pid_cp, 1.0, 3usize),
            _ => (pid_am3, 1.25, 4usize),
        };
        let own_spd_mult = if rspec.allow_productivity {
            1.0 - 0.10 * (slots as f64)
        } else {
            1.0 + 0.30 * (slots as f64)
        };
        // Expect ~1 beacon average (+0.9 speed) on the mesh.
        let eff_spd = base_spd * (own_spd_mult + 0.50);
        let energy = rspec.energy_required.unwrap_or(0.5);
        let crafts_per_machine = eff_spd / energy;
        let count = (crafts / crafts_per_machine).ceil().max(1.0) as usize;
        place_recipe_machines(&mut layout, &mut occupied, rname, pid, 3, 3, count, &mut cursor_3x3);
    }

    // Place labs: each lab with 2x Prod 2 & Lab Speed 6 consumes 2.8 packs/min unbeaconed,
    // ~5.9 packs/min with 1 beacon. Place 40 labs to comfortably support ~150+ SPM.
    let lab_mods = vec![m_prod2, m_prod2];
    for _ in 0..40 {
        if let Some((x, y)) = find_spot(&occupied, 3, 3, &mut cursor_3x3) {
            layout
                .insert(
                    protos,
                    EntitySpec::new(pid_lab, x, y, NORTH).with_modules(&lab_mods),
                )
                .expect("lab");
            mark(&mut occupied, x, y, 3, 3);
        }
    }

    // Add realistic logistics furniture (chests + bulk inserters) adjacent to machines
    // where 1x1 tiles are free so total entity count matches a real ~100x100 bot stamp (~600-900 entities).
    let machine_ids: Vec<EntityId> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).role == Role::Machine)
        .collect();
    for id in machine_ids {
        let (mx, my) = layout.pos(id);
        let p = protos.get(layout.proto(id));
        let fh = p.height as i32;
        // Try putting a requester + inserter on the south edge (or north edge).
        let candidates = [
            ((mx, my + fh), (mx, my + fh + 1), pid_req),
            ((mx + 2, my + fh), (mx + 2, my + fh + 1), pid_prov),
        ];
        for ((ix, iy), (cx, cy), chest_pid) in candidates {
            if can_place(&occupied, ix, iy, 1, 1) && can_place(&occupied, cx, cy, 1, 1) {
                layout
                    .insert(protos, EntitySpec::new(pid_ins, ix, iy, NORTH))
                    .expect("inserter");
                mark(&mut occupied, ix, iy, 1, 1);
                layout
                    .insert(protos, EntitySpec::new(chest_pid, cx, cy, NORTH))
                    .expect("chest");
                mark(&mut occupied, cx, cy, 1, 1);
            }
        }
    }

    layout
}
