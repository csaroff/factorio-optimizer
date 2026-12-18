//! Single-source-of-truth wiring between `factorio-data`, `factorio-layout`,
//! and `factorio-eval`.
//!
//! Populates `factorio_layout::ProtoTable` and `factorio_eval::flow::RecipeDef`
//! directly from `data/catalog.json`, exports any free-form `Layout` to a valid
//! Factorio 2.0/2.1 `Blueprint`, and evaluates any `Layout` with full geometric
//! validation (`IncrementalLayout` + `analyze_fluids`) plus analytical physics
//! (`evaluate_analytical`).

use std::collections::{BTreeMap, HashMap, HashSet};

use factorio_data::{
    Blueprint, BlueprintBuilder, BlueprintEntity, Catalog, EntityFilter, InsertPlan,
    LogisticFilter, LogisticSection, Position, RequestFilters, FACTORIO_2_1_25_VERSION,
};
use factorio_layout::fluid::{analyze_fluids, FluidReport};
use factorio_layout::layout::{RecipeId, MAX_FLUIDBOXES, NO_MODULE};
use factorio_layout::proto::{FluidPort, ModuleId, ModuleProto};
use factorio_layout::{
    EntityId, EntityProto, EntitySpec, IncrementalLayout, Layer, Layout, Logistics, Modules,
    ProtoId, ProtoTable, Report, Role, EAST, NORTH, SOUTH, WEST,
};

use crate::beacon::{
    BeaconPhysics, MachineSpec, ModuleLoadout, LAB_SPEED_RESEARCH_BONUS_L6, MODULE_EFFICIENCY_2,
    MODULE_PRODUCTIVITY_2, MODULE_SPEED_2,
};
use crate::flow::{CapScope, ObjectiveSpec, RecipeDef, Supply};
use crate::logistics::{RoboportParams, RobotParams};
use crate::{AnalyticalInput, EvalError, EvalResult, LabSetup, LogisticsInput, MachineAssignment};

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
            "curved-rail-a" | "curved-rail-b" => {
                // Factorio 2.0+ curved rail centers sit on mixed (even, odd) / (odd, even)
                // coordinates depending on orientation; keep rail layer collision without
                // forcing even top-left coordinates.
                proto.layer = Layer::Rail;
                proto.grid = 1;
                proto.allows_diagonal = true;
                proto.approx_footprint = true;
            }
            "half-diagonal-rail" => {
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
                // Pumps have one prototype fluidbox with directed connections:
                // preserve `flow_direction` as separate input (0) / output (1)
                // fluidboxes so a reversed pump blocks producer -> consumer flow.
                let fluidbox = if name == "pump" {
                    match conn.flow_direction.as_deref() {
                        Some("output") => 1,
                        Some("input") => 0,
                        _ => fb_idx as u8,
                    }
                } else {
                    fb_idx as u8
                };
                ports.push(FluidPort {
                    tile: (tx_u8, ty_u8),
                    dir,
                    fluidbox,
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
        let mut plans = Vec::new();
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
            for mid in mod_ids {
                let Some(mproto) = protos.modules.get(mid as usize) else {
                    continue;
                };
                let mut plan = InsertPlan::new(mproto.name.as_str());
                for stack in &by_mod[&mid] {
                    plan = plan.with_inventory(mod_inv, *stack, 1);
                }
                plans.push(plan);
            }
        }

        let log = layout.logistics(id);
        // Roboport logistic robot slots: defines.inventory.roboport_robot = 1, 50 per stack.
        if p.name == "roboport" && log.robots > 0 {
            let mut plan = InsertPlan::new("logistic-robot");
            let mut remaining = log.robots;
            let mut stack_idx: i32 = 0;
            while remaining > 0 {
                let chunk = remaining.min(50);
                plan = plan.with_inventory(1, stack_idx, chunk);
                remaining -= chunk;
                stack_idx += 1;
            }
            plans.push(plan);
        }

        // Cargo wagon / container inventory plans: defines.inventory.cargo_wagon = 1 (chest = 1).
        if !log.cargo.is_empty() {
            let mut stack_idx: i32 = 0;
            for (item_name, qty) in &log.cargo {
                if *qty == 0 || item_name.is_empty() {
                    continue;
                }
                let stack_limit = item_stack_size(item_name);
                let mut plan = InsertPlan::new(item_name.as_str());
                let mut remaining = *qty;
                while remaining > 0 {
                    let chunk = remaining.min(stack_limit);
                    plan = plan.with_inventory(1, stack_idx, chunk);
                    remaining -= chunk;
                    stack_idx += 1;
                }
                plans.push(plan);
            }
        }

        if !plans.is_empty() {
            ent = ent.with_items(plans);
        }

        // Requester / buffer chest logistic request sections.
        if !log.requests.is_empty() {
            let filters: Vec<LogisticFilter> = log
                .requests
                .iter()
                .enumerate()
                .map(|(idx, (item_name, count))| LogisticFilter {
                    index: Some((idx + 1) as u32),
                    name: Some(item_name.clone()),
                    quality: Some("normal".to_string()),
                    comparator: Some("=".to_string()),
                    count: Some(*count),
                    signal: None,
                    extra: Default::default(),
                })
                .collect();
            ent = ent.with_request_filters(RequestFilters {
                sections: vec![LogisticSection {
                    index: 1,
                    filters,
                    group: None,
                    active: Some(true),
                    extra: Default::default(),
                }],
                extra: Default::default(),
            });
        }

        // Inserter / entity filters.
        if !log.filters.is_empty() {
            ent.use_filters = Some(true);
            ent.filters = Some(
                log.filters
                    .iter()
                    .enumerate()
                    .map(|(idx, item_name)| EntityFilter {
                        index: Some((idx + 1) as u32),
                        name: Some(item_name.clone()),
                        quality: Some("normal".to_string()),
                        comparator: Some("=".to_string()),
                        ..Default::default()
                    })
                    .collect(),
            );
        }

        // Train stop station name.
        if let Some(ref station) = log.station {
            ent.station = Some(station.clone());
        }

        // Chest inventory slot limit (bar).
        if let Some(bar) = log.bar {
            ent.bar = Some(bar);
        }

        builder.push_entity(ent);
    }

    builder.build()
}

fn item_stack_size(name: &str) -> u32 {
    match name {
        "stone" | "coal" | "logistic-robot" | "construction-robot" | "wood" | "iron-ore"
        | "copper-ore" | "uranium-ore" => 50,
        "space-science-pack" => 2000,
        "automation-science-pack"
        | "logistic-science-pack"
        | "military-science-pack"
        | "chemical-science-pack"
        | "production-science-pack"
        | "utility-science-pack" => 200,
        "steel-plate" | "copper-plate" | "iron-plate" | "plastic-bar" | "sulfur"
        | "electronic-circuit" | "advanced-circuit" | "processing-unit" | "battery"
        | "low-density-structure" | "copper-cable" | "iron-gear-wheel" | "iron-stick" => 100,
        _ => 50,
    }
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
    let mut parsed: Vec<(EntitySpec, Logistics, i32, i32, i32, i32)> =
        Vec::with_capacity(bp.entities.len());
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
        let mut log = Logistics::default();

        if let Some(ref rname) = ent.recipe {
            if let Some(rid) = recipes.id(rname) {
                spec = spec.with_recipe(rid);
            }
        }
        if let Some(ref plans) = ent.items {
            let mut mods = Vec::new();
            for plan in plans {
                let count: u32 = if plan.items.in_inventory.is_empty() {
                    1
                } else {
                    plan.items.in_inventory.iter().map(|i| i.count.max(1)).sum()
                };
                if let Some(mid) = protos.module_id(&plan.id.name) {
                    for _ in 0..count {
                        if mods.len() < p.module_slots as usize {
                            mods.push(mid);
                        }
                    }
                } else if p.name == "roboport" && plan.id.name == "logistic-robot" {
                    log.robots = log.robots.saturating_add(count);
                } else if !plan.id.name.is_empty() {
                    if let Some(entry) = log.cargo.iter_mut().find(|(n, _)| n == &plan.id.name) {
                        entry.1 = entry.1.saturating_add(count);
                    } else {
                        log.cargo.push((plan.id.name.clone(), count));
                    }
                }
            }
            if !mods.is_empty() {
                spec = spec.with_modules(&mods);
            }
        }
        if let Some(ref rf) = ent.request_filters {
            for section in &rf.sections {
                if section.active == Some(false) {
                    continue;
                }
                for f in &section.filters {
                    let name = f
                        .name
                        .as_deref()
                        .or_else(|| f.signal.as_ref().map(|s| s.name.as_str()));
                    if let Some(item_name) = name {
                        if !item_name.is_empty() {
                            log.requests.push((item_name.to_string(), f.count.unwrap_or(1)));
                        }
                    }
                }
            }
        }
        if ent.use_filters != Some(false) {
            if let Some(ref filters) = ent.filters {
                for f in filters {
                    let name = f
                        .name
                        .as_deref()
                        .or_else(|| f.signal.as_ref().map(|s| s.name.as_str()));
                    if let Some(item_name) = name {
                        if !item_name.is_empty() {
                            log.filters.push(item_name.to_string());
                        }
                    }
                }
            }
        }
        if let Some(ref station) = ent.station {
            log.station = Some(station.clone());
        }
        // Encode underground-belt output mode in tag bit 0 (0 = input, 1 = output)
        // so round-trips and physical belt verifiers preserve underground direction.
        if ent.entity_type.as_deref() == Some("output") {
            spec.tag = 1;
        }
        if let Some(bar) = ent.bar {
            log.bar = Some(bar);
        }

        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + fw);
        max_y = max_y.max(y + fh);
        parsed.push((spec, log, x, y, x + fw, y + fh));
    }

    let (w, h) = if let Some(snap) = bp.snap_to_grid {
        ((snap.x.round() as i32).max(1), (snap.y.round() as i32).max(1))
    } else if !parsed.is_empty() {
        ((max_x - min_x).max(1), (max_y - min_y).max(1))
    } else {
        (1, 1)
    };

    let (shift_x, shift_y) = if normalize_origin && !parsed.is_empty() {
        if bp.snap_to_grid.is_some() {
            if let Some(rel) = bp.position_relative_to_grid {
                let rx = -rel.x.round() as i32;
                let ry = -rel.y.round() as i32;
                if min_x + rx >= 0 && min_y + ry >= 0 && max_x + rx <= w && max_y + ry <= h {
                    (rx, ry)
                } else if min_x >= 0 && min_y >= 0 && max_x <= w && max_y <= h {
                    (0, 0)
                } else {
                    (-min_x, -min_y)
                }
            } else if min_x >= 0 && min_y >= 0 && max_x <= w && max_y <= h {
                // Preserve positive margins within the explicit snap rectangle.
                (0, 0)
            } else {
                (-min_x, -min_y)
            }
        } else {
            (-min_x, -min_y)
        }
    } else {
        (0, 0)
    };

    let mut layout = Layout::new(w, h);
    for (mut spec, log, _, _, _, _) in parsed {
        spec.x += shift_x;
        spec.y += shift_y;
        if let Ok(id) = layout.insert(protos, spec) {
            *layout.logistics_mut(id) = log;
        }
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
    /// Flow-weighted router distance when available; overrides the per-machine
    /// nearest-provider heuristic in `evaluate_layout`.
    pub measured_loaded_flight_tiles: Option<f64>,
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
            measured_loaded_flight_tiles: None,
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

    #[derive(Hash, PartialEq, Eq)]
    struct LabGroupKey {
        proto: ProtoId,
        mods: Modules,
        beacons: u32,
        beff_s: i32,
        beff_c: i32,
    }

    // Count distinct powered beacons and detect whether any beacon is unpowered.
    // IncrementalLayout includes unpowered beacons in report.beacon_count/beacon_effect,
    // so if any beacon is unpowered we compute powered-only beacon incidence for machines/labs.
    let mut distinct_powered_beacons = 0.0f64;
    let mut has_unpowered_beacon = false;
    let mut powered_beacon_tx: Vec<(factorio_layout::Rect, factorio_layout::Effect)> = Vec::new();
    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        if let Role::Beacon {
            supply_distance,
            distribution_effectivity_permille,
        } = p.role
        {
            let powered =
                !p.powered || report.power_cover.get(id as usize).copied().unwrap_or(0) > 0;
            if powered {
                distinct_powered_beacons += 1.0;
                let br = layout.rect(protos, id).expand(supply_distance);
                let mut sum = factorio_layout::Effect::default();
                for mid in layout.modules(id).iter() {
                    if let Some(mp) = protos.modules.get(mid as usize) {
                        if mp.allowed_in_beacon {
                            sum.add(&mp.effect);
                        }
                    }
                }
                let tx = factorio_layout::Effect {
                    speed: sum.speed * distribution_effectivity_permille,
                    productivity: sum.productivity * distribution_effectivity_permille,
                    consumption: sum.consumption * distribution_effectivity_permille,
                    pollution: sum.pollution * distribution_effectivity_permille,
                };
                powered_beacon_tx.push((br, tx));
            } else {
                has_unpowered_beacon = true;
            }
        }
    }

    let mut machine_groups: HashMap<GroupKey, usize> = HashMap::new();
    let mut lab_group_counts: HashMap<LabGroupKey, usize> = HashMap::new();
    let mut lab_count = 0usize;
    let mut sample_lab_loadout: Option<ModuleLoadout> = None;

    let mut roboport_count = 0.0;
    let mut inserter_count = 0.0;
    let mut inserter_drain_w = 0.0;
    let mut belt_tiles = 0.0;
    let mut train_count = 0.0;
    let mut logistic_chest_count = 0.0;
    let mut requester_chest_count = 0.0;
    let mut fluid_entity_count = 0.0;
    let mut arm_capacities_ips: Vec<f64> = Vec::new();

    // Track every machine center per recipe for per-machine nearest-provider
    // robot flight distance (deterministic order).
    let mut recipe_machines: BTreeMap<RecipeId, Vec<(f64, f64)>> = BTreeMap::new();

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
                let (b_cnt, b_eff) = if has_unpowered_beacon {
                    let mr = layout.rect(protos, id);
                    let mut cnt = 0u32;
                    let mut eff = factorio_layout::Effect::default();
                    for (br, tx) in &powered_beacon_tx {
                        if br.intersects(&mr) {
                            cnt += 1;
                            eff.add(tx);
                        }
                    }
                    (cnt, eff)
                } else {
                    (
                        report.beacon_count.get(id as usize).copied().unwrap_or(0),
                        report
                            .beacon_effect
                            .get(id as usize)
                            .copied()
                            .unwrap_or_default(),
                    )
                };

                if p.name == "lab" {
                    let key = LabGroupKey {
                        proto: pid,
                        mods: layout.modules(id),
                        beacons: b_cnt,
                        beff_s: b_eff.speed,
                        beff_c: b_eff.consumption,
                    };
                    *lab_group_counts.entry(key).or_insert(0) += 1;
                    lab_count += 1;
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
                    recipe_machines.entry(rid).or_default().push((cx, cy));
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
                    arm_capacities_ips.push(arm_capacity_ips(n));
                } else if n.contains("belt") || n.contains("splitter") {
                    belt_tiles += (p.width as f64) * (p.height as f64);
                } else if n == "locomotive" {
                    train_count += 1.0;
                } else if n.contains("requester-chest") || n.contains("buffer-chest") {
                    requester_chest_count += 1.0;
                } else if n.contains("provider-chest") || n.contains("storage-chest") {
                    logistic_chest_count += 1.0;
                } else if matches!(n, "pipe" | "pipe-to-ground" | "pump" | "storage-tank") {
                    fluid_entity_count += 1.0;
                }
            }
        }
    }

    // Sort machine groups deterministically so LP column order does not depend on HashMap seeding.
    let mut sorted_machine_groups: Vec<(GroupKey, usize)> = machine_groups.into_iter().collect();
    sorted_machine_groups.sort_by(|(a, _), (b, _)| {
        (a.recipe, a.proto, a.beacons, a.beff_s, a.beff_c, a.mods.0).cmp(&(
            b.recipe,
            b.proto,
            b.beacons,
            b.beff_s,
            b.beff_c,
            b.mods.0,
        ))
    });

    let mut assignments = Vec::with_capacity(sorted_machine_groups.len());
    for (k, count) in sorted_machine_groups {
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

    // Build exact per-group lab specs so heterogeneous lab beacon/module loadouts
    // get exact summed speed, productivity, and active/idle power.
    let mut sorted_lab_groups: Vec<(LabGroupKey, usize)> = lab_group_counts.into_iter().collect();
    sorted_lab_groups.sort_by(|(a, _), (b, _)| {
        (a.proto, a.beacons, a.beff_s, a.beff_c, a.mods.0).cmp(&(
            b.proto,
            b.beacons,
            b.beff_s,
            b.beff_c,
            b.mods.0,
        ))
    });
    let mut lab_groups = Vec::with_capacity(sorted_lab_groups.len());
    for (k, count) in sorted_lab_groups {
        let p = protos.get(k.proto);
        let lspec = machine_spec_from_catalog(catalog, &p.name);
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
        if sample_lab_loadout.is_none() {
            sample_lab_loadout = Some(loadout.clone());
        }
        lab_groups.push(crate::LabGroup {
            count: count as f64,
            machine: lspec,
            loadout,
        });
    }

    let lab_setup = LabSetup {
        count: lab_count as f64,
        loadout: sample_lab_loadout
            .unwrap_or_else(|| ModuleLoadout::plain(2, MODULE_PRODUCTIVITY_2)),
    };

    // Estimate mean loaded flight distance from per-machine nearest-provider
    // distances (immune to centroid collapse on symmetric rings). A router's
    // flow-weighted measured distance overrides this when available.
    let mut loaded_dist = config.loaded_flight_tiles;
    if let Some(measured) = config.measured_loaded_flight_tiles {
        if measured.is_finite() && measured > 0.0 {
            loaded_dist = measured.max(3.0);
        }
    } else {
        let mut producer_positions: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
        for (&rid, positions) in &recipe_machines {
            if let Some(rdef) = recipes.get(rid) {
                for (out_item, _) in &rdef.results {
                    if is_fluid_name(out_item) {
                        continue;
                    }
                    producer_positions
                        .entry(out_item.as_str())
                        .or_default()
                        .extend(positions.iter().copied());
                }
            }
        }
        let mut dist_sum = 0.0;
        let mut pairs = 0.0f64;
        for (&rid, positions) in &recipe_machines {
            let Some(rdef) = recipes.get(rid) else { continue };
            for (in_item, amount) in &rdef.ingredients {
                if is_fluid_name(in_item) {
                    continue;
                }
                let Some(provs) = producer_positions.get(in_item.as_str()) else { continue };
                let weight = amount.max(1.0);
                for &(cx, cy) in positions {
                    let nearest = provs
                        .iter()
                        .map(|&(px, py)| ((cx - px).powi(2) + (cy - py).powi(2)).sqrt())
                        .fold(f64::INFINITY, f64::min);
                    if nearest.is_finite() {
                        dist_sum += nearest * weight;
                        pairs += weight;
                    }
                }
            }
        }
        if pairs > 0.0 {
            loaded_dist = (dist_sum / pairs).max(3.0);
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
            arm_capacities_ips,
            train_count,
            logistic_chest_count,
            requester_chest_count,
            fluid_entity_count,
            fluid_endpoint_count: Some(fluid_endpoint_count(layout, protos, &fluids)),
        },
        ups_weights: None,
        footprint_tiles: (layout.width as f64) * (layout.height as f64),
    };

    let beacon_watts_each = catalog
        .entity("beacon")
        .and_then(|e| e.energy_usage_kw)
        .map(|kw| kw * 1000.0)
        .unwrap_or(crate::beacon::BEACON_ENERGY_WATTS);
    let lab_research_bonus = catalog
        .research_bonus("laboratory-speed")
        .unwrap_or(LAB_SPEED_RESEARCH_BONUS_L6);
    let overrides = crate::ExactLayoutOverrides {
        distinct_beacon_count: Some(distinct_powered_beacons),
        beacon_watts_each: Some(beacon_watts_each),
        lab_groups: Some(lab_groups),
        lab_speed_research_bonus: Some(lab_research_bonus),
    };

    let analytical = crate::evaluate_analytical_with_overrides(&analytical_input, &overrides)?;
    Ok(LayoutEvalReport {
        geometry: report,
        fluids,
        analytical,
    })
}

/// Full-rotation items/s of one arm at the contract's research levels.
fn arm_capacity_ips(name: &str) -> f64 {
    use crate::logistics::{bulk_inserter_stack, inserter_items_per_s, standard_inserter_stack, InserterKind};
    match name {
        "bulk-inserter" | "stack-inserter" => inserter_items_per_s(InserterKind::Bulk, bulk_inserter_stack(), 0.0),
        "fast-inserter" => inserter_items_per_s(InserterKind::Fast, standard_inserter_stack(), 0.0),
        "long-handed-inserter" => inserter_items_per_s(InserterKind::LongHanded, standard_inserter_stack(), 0.0),
        _ => inserter_items_per_s(InserterKind::Standard, standard_inserter_stack(), 0.0),
    }
}

/// Connected fluidboxes owned by machines and pumps: the endpoints the engine's
/// fluid segments update. Pipes, undergrounds and tanks are counted separately
/// as `fluid_entities`.
fn fluid_endpoint_count(layout: &Layout, protos: &ProtoTable, fluids: &FluidReport) -> f64 {
    let mut ends = HashSet::new();
    for &(a, b) in &fluids.connections {
        for (id, fb) in [a, b] {
            let p = protos.get(layout.proto(id));
            if p.role == Role::Machine || p.name == "pump" {
                ends.insert((id, fb));
            }
        }
    }
    ends.len() as f64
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn load_catalog() -> Catalog {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/catalog.json");
        Catalog::load(&path).expect("load data/catalog.json")
    }

    #[test]
    fn roundtrip_executable_logistics_plans_and_margins() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);

        // 60x60 stamp with intentional positive margins around all entities.
        let mut layout = Layout::new(60, 60);

        let pid_req = protos.id("requester-chest").unwrap();
        let pid_port = protos.id("roboport").unwrap();
        let pid_ins = protos.id("bulk-inserter").unwrap();
        let pid_stop = protos.id("train-stop").unwrap();
        let pid_wagon = protos.id("cargo-wagon").unwrap();

        // Requester chest at (10, 12) with multiple logistic requests.
        let req_id = layout
            .insert(&protos, EntitySpec::new(pid_req, 10, 12, NORTH))
            .unwrap();
        layout.logistics_mut(req_id).requests = vec![
            ("iron-plate".to_string(), 200),
            ("copper-plate".to_string(), 150),
        ];

        // Roboport at (28, 28) with 125 logistic robots -> must split into 50-robot slots (50, 50, 25).
        let port_id = layout
            .insert(&protos, EntitySpec::new(pid_port, 28, 28, NORTH))
            .unwrap();
        layout.logistics_mut(port_id).robots = 125;

        // Filtered bulk inserter at (14, 12) facing SOUTH.
        let ins_id = layout
            .insert(&protos, EntitySpec::new(pid_ins, 14, 12, SOUTH))
            .unwrap();
        layout.logistics_mut(ins_id).filters = vec!["iron-plate".to_string()];

        // Train stop at (22, 4) -> center (23, 5) with station name.
        let stop_id = layout
            .insert(&protos, EntitySpec::new(pid_stop, 22, 4, EAST))
            .unwrap();
        layout.logistics_mut(stop_id).station = Some("Drop-East".to_string());

        // Eastbound cargo wagon at center (13, 2) -> top-left (10, 1) with 3 items x 100.
        let wagon_id = layout
            .insert(&protos, EntitySpec::new(pid_wagon, 10, 1, EAST))
            .unwrap();
        layout.logistics_mut(wagon_id).cargo = vec![
            ("space-science-pack".to_string(), 100),
            ("stone".to_string(), 100),
            ("coal".to_string(), 100),
        ];

        let bp = layout_to_blueprint(&layout, &protos, &recipes, "logistics-roundtrip");

        // Verify blueprint JSON carries exact executable plans.
        let bp_req = bp.entities.iter().find(|e| e.name == "requester-chest").unwrap();
        let rf = bp_req.request_filters.as_ref().expect("request_filters");
        assert_eq!(rf.sections.len(), 1);
        assert_eq!(rf.sections[0].filters.len(), 2);
        assert_eq!(rf.sections[0].filters[0].name.as_deref(), Some("iron-plate"));
        assert_eq!(rf.sections[0].filters[0].count, Some(200));

        let bp_port = bp.entities.iter().find(|e| e.name == "roboport").unwrap();
        let port_plans = bp_port.items.as_ref().expect("roboport robot plan");
        assert_eq!(port_plans.len(), 1);
        assert_eq!(port_plans[0].id.name, "logistic-robot");
        let slots: Vec<(u32, i32, u32)> = port_plans[0]
            .items
            .in_inventory
            .iter()
            .map(|s| (s.inventory, s.stack, s.count))
            .collect();
        assert_eq!(slots, vec![(1, 0, 50), (1, 1, 50), (1, 2, 25)]);

        let bp_ins = bp.entities.iter().find(|e| e.name == "bulk-inserter").unwrap();
        assert_eq!(bp_ins.use_filters, Some(true));
        assert_eq!(
            bp_ins.filters.as_ref().unwrap()[0].name.as_deref(),
            Some("iron-plate")
        );

        let bp_stop = bp.entities.iter().find(|e| e.name == "train-stop").unwrap();
        assert_eq!(bp_stop.station.as_deref(), Some("Drop-East"));

        let bp_wagon = bp.entities.iter().find(|e| e.name == "cargo-wagon").unwrap();
        // Cargo wagon rotated EAST has 5x2 tile footprint from (10, 1) -> center (12.5, 2.0).
        assert_eq!(bp_wagon.position, Position::new(12.5, 2.0));
        let wagon_plans = bp_wagon.items.as_ref().expect("wagon cargo plans");
        assert_eq!(wagon_plans.len(), 3);
        // Distinct stack indices across all cargo items in the wagon (inventory 1).
        let mut used_stacks = HashSet::new();
        for plan in wagon_plans {
            for inv in &plan.items.in_inventory {
                assert_eq!(inv.inventory, 1);
                assert!(used_stacks.insert(inv.stack), "duplicate wagon stack {}", inv.stack);
            }
        }

        // Roundtrip through wire string AND normalize_origin=true must preserve margins + all logistics!
        let encoded = bp.encode();
        let decoded = Blueprint::decode(&encoded).unwrap();
        let rt = blueprint_to_layout(&decoded, &protos, &recipes, true);

        assert_eq!(rt.width, 60);
        assert_eq!(rt.height, 60);
        assert_eq!(rt.len(), layout.len());

        // Margins preserved: entities stayed at their exact coordinates (not shifted to 0,0).
        let find_by_name = |l: &Layout, name: &str| {
            l.ids()
                .find(|&id| protos.get(l.proto(id)).name == name)
                .unwrap()
        };
        let rt_req = find_by_name(&rt, "requester-chest");
        assert_eq!(rt.pos(rt_req), (10, 12));
        assert_eq!(rt.logistics(rt_req), layout.logistics(req_id));

        let rt_port = find_by_name(&rt, "roboport");
        assert_eq!(rt.pos(rt_port), (28, 28));
        assert_eq!(rt.logistics(rt_port), layout.logistics(port_id));

        let rt_ins = find_by_name(&rt, "bulk-inserter");
        assert_eq!(rt.pos(rt_ins), (14, 12));
        assert_eq!(rt.dir(rt_ins), SOUTH);
        assert_eq!(rt.logistics(rt_ins), layout.logistics(ins_id));

        let rt_stop = find_by_name(&rt, "train-stop");
        assert_eq!(rt.pos(rt_stop), (22, 4));
        assert_eq!(rt.logistics(rt_stop), layout.logistics(stop_id));

        let rt_wagon = find_by_name(&rt, "cargo-wagon");
        assert_eq!(rt.pos(rt_wagon), (10, 1));
        assert_eq!(rt.dir(rt_wagon), EAST);
        assert_eq!(rt.logistics(rt_wagon), layout.logistics(wagon_id));

        // Second export matches first export identically.
        let bp2 = layout_to_blueprint(&rt, &protos, &recipes, "logistics-roundtrip");
        assert_eq!(bp2, bp);
    }

    #[test]
    fn train_standard_eastbound_alignment_and_roundtrip() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);

        // Horizontal eastbound stop center (X, Y) both odd integers: (25, 7).
        let stop_x = 25i32;
        let stop_y = 7i32;
        let rail_y = stop_y - 2; // Rail centres are odd, just like the stop.
        let mut layout = Layout::new(32, 16);

        let pid_stop = protos.id("train-stop").unwrap();
        let pid_rail = protos.id("straight-rail").unwrap();
        let pid_wagon = protos.id("cargo-wagon").unwrap();
        let pid_ins = protos.id("bulk-inserter").unwrap();
        let pid_prov = protos.id("passive-provider-chest").unwrap();

        // Stop center (25, 7) -> 2x2 top-left (24, 6).
        let sid = layout
            .insert(&protos, EntitySpec::new(pid_stop, stop_x - 1, stop_y - 1, EAST))
            .unwrap();
        layout.logistics_mut(sid).station = Some("Supply-In".to_string());

        let mut rx = stop_x - 22;
        while rx <= stop_x {
            assert_eq!(rx % 2, 1);
            assert_eq!(rail_y % 2, 1);
            layout
                .insert(&protos, EntitySpec::new(pid_rail, rx - 1, rail_y - 1, EAST))
                .unwrap();
            rx += 2;
        }

        // Half-tile centres at seven-tile spacing, leaving one length for the locomotive.
        let w1_items = [
            ("space-science-pack", 100u32),
            ("stone", 100u32),
            ("coal", 100u32),
        ];
        let w2_items = [
            ("steel-plate", 100u32),
            ("copper-plate", 100u32),
            ("iron-plate", 100u32),
        ];

        for (wagon_cx, items) in [(stop_x - 10, &w1_items), (stop_x - 17, &w2_items)] {
            // The 5x2 eastbound footprint is centred at wagon_cx - 0.5.
            let wid = layout
                .insert(
                    &protos,
                    EntitySpec::new(pid_wagon, wagon_cx - 3, rail_y - 1, EAST),
                )
                .unwrap();
            layout.logistics_mut(wid).cargo = items
                .iter()
                .map(|(name, qty)| ((*name).to_string(), *qty))
                .collect();

            // 1 filtered bulk arm per item unloading south into a passive provider chest.
            for (idx, (item_name, _)) in items.iter().enumerate() {
                let ix = (wagon_cx - 2) + idx as i32;
                let iy = rail_y + 1; // directly south of wagon rect [rail_y-1, rail_y+1)
                let ins_id = layout
                    .insert(&protos, EntitySpec::new(pid_ins, ix, iy, NORTH))
                    .unwrap();
                layout.logistics_mut(ins_id).filters = vec![(*item_name).to_string()];
                layout
                    .insert(&protos, EntitySpec::new(pid_prov, ix, iy + 1, NORTH))
                    .unwrap();
            }
        }

        // IncrementalLayout must accept the entire eastbound train standard with zero rail misalignment or conflicts.
        let mut inc = IncrementalLayout::from_layout(protos.clone(), layout.clone()).unwrap();
        let rep = inc.report();
        assert_eq!(rep.out_of_bounds, 0, "out_of_bounds");
        assert_eq!(rep.conflict_tiles, 0, "conflict_tiles");
        assert_eq!(rep.rail_misaligned, 0, "rail_misaligned");
        assert!(!rep.rail_odd_dims(), "even stamp dims required for rails");

        // Export to blueprint and verify exact Factorio centers.
        let bp = layout_to_blueprint(&layout, &protos, &recipes, "train-standard");
        let stop_ent = bp.entities.iter().find(|e| e.name == "train-stop").unwrap();
        assert_eq!(stop_ent.position, Position::new(stop_x as f64, stop_y as f64));

        let mut rail_xs: Vec<f64> = bp
            .entities
            .iter()
            .filter(|e| e.name == "straight-rail")
            .map(|e| {
                assert_eq!(e.position.y, rail_y as f64);
                e.position.x
            })
            .collect();
        rail_xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let expected_rails: Vec<f64> = ((stop_x - 22)..=stop_x)
            .step_by(2)
            .map(|v| v as f64)
            .collect();
        assert_eq!(rail_xs, expected_rails);

        let mut wagon_centers: Vec<(f64, f64)> = bp
            .entities
            .iter()
            .filter(|e| e.name == "cargo-wagon")
            .map(|e| (e.position.x, e.position.y))
            .collect();
        wagon_centers.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        assert_eq!(
            wagon_centers,
            vec![
                ((stop_x - 17) as f64 - 0.5, rail_y as f64),
                ((stop_x - 10) as f64 - 0.5, rail_y as f64),
            ]
        );

        // Full encode -> decode -> blueprint_to_layout -> layout_to_blueprint roundtrip.
        let decoded = Blueprint::decode(&bp.encode()).unwrap();
        let rt = blueprint_to_layout(&decoded, &protos, &recipes, true);
        let bp2 = layout_to_blueprint(&rt, &protos, &recipes, "train-standard");
        assert_eq!(bp2, bp);
    }
}

#[cfg(test)]
mod eval_regression_tests {
    use super::*;
    use crate::beacon::BEACON_ENERGY_WATTS;
    use std::path::PathBuf;

    fn load_catalog() -> Catalog {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p.pop();
        p.push("data/catalog.json");
        Catalog::load(&p).expect("load data/catalog.json")
    }

    #[test]
    fn beacon_billing_counts_distinct_powered_beacons_once() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);

        let pid_sub = protos.id("substation").unwrap();
        let pid_am3 = protos.id("assembling-machine-3").unwrap();
        let pid_bcn = protos.id("beacon").unwrap();
        let rid_gear = recipes.id("iron-gear-wheel").unwrap();
        let m_spd2 = protos.module_id("speed-module-2").unwrap();

        let cfg = LayoutEvalConfig {
            default_robot_fraction: 0.0,
            ..LayoutEvalConfig::default()
        };

        // Scenario A: two powered AM3s sharing a single powered beacon must incur 480 kW,
        // not 960 kW (two beacon-to-machine links).
        let mut shared = Layout::new(24, 24);
        shared.insert(&protos, EntitySpec::new(pid_sub, 10, 10, NORTH)).unwrap();
        shared
            .insert(
                &protos,
                EntitySpec::new(pid_bcn, 10, 12, NORTH).with_modules(&[m_spd2, m_spd2]),
            )
            .unwrap();
        shared
            .insert(&protos, EntitySpec::new(pid_am3, 7, 12, NORTH).with_recipe(rid_gear))
            .unwrap();
        shared
            .insert(&protos, EntitySpec::new(pid_am3, 13, 12, NORTH).with_recipe(rid_gear))
            .unwrap();

        let res_shared = evaluate_layout(&shared, &protos, &catalog, &recipes, &cfg).unwrap();
        assert!(
            (res_shared.analytical.power.beacon_w - BEACON_ENERGY_WATTS).abs() < 1e-3,
            "1 shared beacon must bill {} W, got {} W",
            BEACON_ENERGY_WATTS,
            res_shared.analytical.power.beacon_w
        );

        // Scenario B: two powered beacons serving zero machines still draw 2 * 480 kW = 960 kW.
        let mut idle_beacons = Layout::new(24, 24);
        idle_beacons.insert(&protos, EntitySpec::new(pid_sub, 10, 10, NORTH)).unwrap();
        idle_beacons
            .insert(
                &protos,
                EntitySpec::new(pid_bcn, 6, 12, NORTH).with_modules(&[m_spd2, m_spd2]),
            )
            .unwrap();
        idle_beacons
            .insert(
                &protos,
                EntitySpec::new(pid_bcn, 14, 12, NORTH).with_modules(&[m_spd2, m_spd2]),
            )
            .unwrap();

        let res_idle = evaluate_layout(&idle_beacons, &protos, &catalog, &recipes, &cfg).unwrap();
        assert!(
            (res_idle.analytical.power.beacon_w - 2.0 * BEACON_ENERGY_WATTS).abs() < 1e-3,
            "2 powered beacons with 0 machines must bill {} W, got {} W",
            2.0 * BEACON_ENERGY_WATTS,
            res_idle.analytical.power.beacon_w
        );

        // Scenario C: an unpowered beacon outside substation reach whose aura overlaps a powered
        // lab must draw 0 W and transmit no speed bonus to the lab.
        let pid_lab = protos.id("lab").unwrap();
        let m_prod2 = protos.module_id("productivity-module-2").unwrap();
        // Substation at (2, 10) covers x in [0..12), y in [2..20).
        // Lab at (9, 10) occupies x in [9..12) -> powered.
        // Beacon at (12, 10) occupies x in [12..15) -> outside substation reach (unpowered),
        // but its 9x9 effect box [9..18) overlaps the lab at [9..12).
        let mut unpowered_bcn = Layout::new(30, 30);
        unpowered_bcn.insert(&protos, EntitySpec::new(pid_sub, 2, 10, NORTH)).unwrap();
        unpowered_bcn
            .insert(
                &protos,
                EntitySpec::new(pid_lab, 9, 10, NORTH).with_modules(&[m_prod2, m_prod2]),
            )
            .unwrap();
        unpowered_bcn
            .insert(
                &protos,
                EntitySpec::new(pid_bcn, 12, 10, NORTH).with_modules(&[m_spd2, m_spd2]),
            )
            .unwrap();

        let res_unp = evaluate_layout(&unpowered_bcn, &protos, &catalog, &recipes, &cfg).unwrap();
        assert!(
            res_unp.analytical.power.beacon_w.abs() < 1e-6,
            "unpowered beacon must bill 0 W, got {} W",
            res_unp.analytical.power.beacon_w
        );
        // Unbeaconed lab with 2x Prod 2 & Lab Speed 6: 3.5 * 0.8 = 2.8 packs/min.
        assert!(
            (res_unp.analytical.lab.packs_per_minute_per_type - 2.8).abs() < 1e-6,
            "unpowered beacon must not buff lab speed: expected 2.8, got {}",
            res_unp.analytical.lab.packs_per_minute_per_type
        );
    }

    #[test]
    fn heterogeneous_labs_have_exact_speed_productivity_and_power() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);

        let pid_lab = protos.id("lab").unwrap();
        let pid_bcn = protos.id("beacon").unwrap();
        let m_prod2 = protos.module_id("productivity-module-2").unwrap();
        let m_spd2 = protos.module_id("speed-module-2").unwrap();

        // Start from the valid ~150 SPM sample layout so all 6 produced science packs have
        // ample production capacity, then strip all existing labs and beacons and place two
        // heterogeneous labs so the labs are 100% the bottleneck.
        let mut base = build_sample_150spm_layout(&catalog, &protos, &recipes);
        let strip_ids: Vec<EntityId> = base
            .ids()
            .filter(|&id| {
                let name = protos.get(base.proto(id)).name.as_str();
                name == "lab" || name == "beacon"
            })
            .collect();
        for id in strip_ids {
            base.remove(id).unwrap();
        }

        let mut occ = vec![false; (base.width * base.height) as usize];
        for id in base.ids() {
            let r = base.rect(&protos, id);
            for y in r.y0.max(0)..r.y1.min(base.height) {
                for x in r.x0.max(0)..r.x1.min(base.width) {
                    occ[(y * base.width + x) as usize] = true;
                }
            }
        }
        let is_free = |occ: &[bool], x: i32, y: i32, w: i32, h: i32| -> bool {
            if x < 0 || y < 0 || x + w > base.width || y + h > base.height {
                return false;
            }
            for dy in 0..h {
                for dx in 0..w {
                    if occ[((y + dy) * base.width + (x + dx)) as usize] {
                        return false;
                    }
                }
            }
            true
        };

        // Pick a 6x3 free block for [Lab B (3x3) | Beacon (3x3)] and a distant 3x3 for Lab A.
        let mut lab_b_pos = None;
        'outer_b: for y in 0..base.height - 3 {
            for x in 0..base.width - 6 {
                if is_free(&occ, x, y, 6, 3) {
                    lab_b_pos = Some((x, y));
                    break 'outer_b;
                }
            }
        }
        let (bx, by) = lab_b_pos.expect("free 6x3 block for Lab B + Beacon");
        let bcn_pos = (bx + 3, by);

        let mut lab_a_pos = None;
        'outer_a: for y in (0..base.height - 3).rev() {
            for x in (0..base.width - 3).rev() {
                // Keep Lab A strictly outside the beacon's 9x9 effect box [bcn_x-3..bcn_x+6).
                if (x + 3 <= bcn_pos.0 - 3 || x >= bcn_pos.0 + 6 || y + 3 <= bcn_pos.1 - 3 || y >= bcn_pos.1 + 6)
                    && is_free(&occ, x, y, 3, 3)
                {
                    lab_a_pos = Some((x, y));
                    break 'outer_a;
                }
            }
        }
        let (ax, ay) = lab_a_pos.expect("free 3x3 block for isolated Lab A");

        let cfg = LayoutEvalConfig {
            default_robot_fraction: 0.0,
            ..LayoutEvalConfig::default()
        };

        // Build two layouts with identical entities but opposite lab insertion order (A then B vs B then A).
        let mut layout_ab = base.clone();
        layout_ab
            .insert(&protos, EntitySpec::new(pid_bcn, bcn_pos.0, bcn_pos.1, NORTH).with_modules(&[m_spd2, m_spd2]))
            .unwrap();
        layout_ab
            .insert(&protos, EntitySpec::new(pid_lab, ax, ay, NORTH).with_modules(&[m_prod2, m_prod2]))
            .unwrap();
        layout_ab
            .insert(&protos, EntitySpec::new(pid_lab, bx, by, NORTH).with_modules(&[m_spd2, m_spd2]))
            .unwrap();

        let mut layout_ba = base.clone();
        layout_ba
            .insert(&protos, EntitySpec::new(pid_bcn, bcn_pos.0, bcn_pos.1, NORTH).with_modules(&[m_spd2, m_spd2]))
            .unwrap();
        layout_ba
            .insert(&protos, EntitySpec::new(pid_lab, bx, by, NORTH).with_modules(&[m_spd2, m_spd2]))
            .unwrap();
        layout_ba
            .insert(&protos, EntitySpec::new(pid_lab, ax, ay, NORTH).with_modules(&[m_prod2, m_prod2]))
            .unwrap();

        // Lab A (2x Prod 2, 0 beacons):
        //   speed_mult = 1.0 - 0.20 = 0.80 -> 3.5 * 0.80 = 2.8 packs/min, prod = 0.12
        //   active_w = 60_000 * (1.0 + 1.20) = 132_000 W
        // Lab B (2x Speed 2, 1 beacon with 2x Speed 2):
        //   beacon_speed = 1.5 * 1.0 * 0.60 = 0.90
        //   speed_mult = 1.0 + 0.60 + 0.90 = 2.50 -> 3.5 * 2.50 = 8.75 packs/min, prod = 0.0
        //   beacon_cons = 1.5 * 1.0 * 1.20 = 1.80
        //   active_w = 60_000 * (1.0 + 1.20 + 1.80) = 240_000 W
        let expected_spm = 2.8 + 8.75; // 11.55 SPM
        let expected_units = 2.8 * 1.12 + 8.75 * 1.0; // 11.886 research units/min

        let eval_ab = evaluate_layout(&layout_ab, &protos, &catalog, &recipes, &cfg).unwrap();
        let eval_ba = evaluate_layout(&layout_ba, &protos, &catalog, &recipes, &cfg).unwrap();

        assert!(
            (eval_ab.analytical.spm - expected_spm).abs() < 1e-6,
            "heterogeneous labs AB SPM: expected {}, got {}",
            expected_spm,
            eval_ab.analytical.spm
        );
        assert!(
            (eval_ba.analytical.spm - expected_spm).abs() < 1e-6,
            "heterogeneous labs BA SPM: expected {}, got {}",
            expected_spm,
            eval_ba.analytical.spm
        );
        assert!(
            (eval_ab.analytical.research_units_per_min - expected_units).abs() < 1e-6,
            "heterogeneous labs research_units_per_min: expected {}, got {}",
            expected_units,
            eval_ab.analytical.research_units_per_min
        );
        assert!(
            (eval_ab.analytical.power.total_w - eval_ba.analytical.power.total_w).abs() < 1e-3,
            "lab insertion order changed power: AB={} W vs BA={} W",
            eval_ab.analytical.power.total_w,
            eval_ba.analytical.power.total_w
        );
        assert!(
            (eval_ab.analytical.power.beacon_w - BEACON_ENERGY_WATTS).abs() < 1e-3,
            "expected 1 beacon = {} W, got {} W",
            BEACON_ENERGY_WATTS,
            eval_ab.analytical.power.beacon_w
        );

        let mut layout_a_only = base.clone();
        layout_a_only
            .insert(&protos, EntitySpec::new(pid_bcn, bcn_pos.0, bcn_pos.1, NORTH).with_modules(&[m_spd2, m_spd2]))
            .unwrap();
        layout_a_only
            .insert(&protos, EntitySpec::new(pid_lab, ax, ay, NORTH).with_modules(&[m_prod2, m_prod2]))
            .unwrap();
        let eval_a_only = evaluate_layout(&layout_a_only, &protos, &catalog, &recipes, &cfg).unwrap();
        let non_lab_w_per_spm = (eval_a_only.analytical.power.machine_active_w - 132_000.0) / 2.8;
        let expected_ab_machine_active_w = non_lab_w_per_spm * expected_spm + (132_000.0 + 240_000.0);
        assert!(
            (eval_ab.analytical.power.machine_active_w - expected_ab_machine_active_w).abs() < 1.0,
            "heterogeneous labs active power mismatch: expected {} W, got {} W",
            expected_ab_machine_active_w,
            eval_ab.analytical.power.machine_active_w
        );

        // Zero labs -> 0 SPM and 0 active power.
        let eval_zero = evaluate_layout(&base, &protos, &catalog, &recipes, &cfg).unwrap();
        assert!(eval_zero.analytical.spm.abs() < 1e-9);
        assert!(eval_zero.analytical.power.machine_active_w.abs() < 1e-6);
    }

    #[test]
    fn sample_150spm_layout_bills_distinct_beacons_once_and_matches_compiled_power() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let layout = build_sample_150spm_layout(&catalog, &protos, &recipes);

        let physical_beacons = layout
            .ids()
            .filter(|&id| matches!(protos.get(layout.proto(id)).role, Role::Beacon { .. }))
            .count();

        let cfg = LayoutEvalConfig {
            robot_count: 2000.0,
            default_robot_fraction: 0.0,
            ..LayoutEvalConfig::default()
        };
        let eval = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg).unwrap();
        assert!(
            (eval.analytical.power.beacon_w - (physical_beacons as f64) * BEACON_ENERGY_WATTS)
                .abs()
                < 1e-3,
            "expected {} physical beacons ({} W), got {} W",
            physical_beacons,
            (physical_beacons as f64) * BEACON_ENERGY_WATTS,
            eval.analytical.power.beacon_w
        );

        let mut cg = crate::compiled::CompiledGraph::rebuild(&layout, &protos, &catalog, &recipes);
        cg.base_loaded_tiles_per_set = 0.0;
        let fast = cg.eval_cached();
        let eval_mw = eval.analytical.power.total_w * 1e-6;
        let rel_pwr_err = (fast.power_mw - eval_mw).abs() / eval_mw.max(1e-9);
        // CompiledGraph uses average per-recipe utilization while the simplex LP can pick
        // a different heterogeneous-beacon vertex (~1% delta); beacon_w above is exact.
        assert!(
            rel_pwr_err < 0.02,
            "CompiledGraph power ({:.4} MW) diverged from evaluate_layout ({:.4} MW), rel_err={:.3e}",
            fast.power_mw,
            eval_mw,
            rel_pwr_err
        );
    }

    /// Red-team finding (P1-2 / #15): the old proxy priced arms as
    /// `inserter_count * avg_machine_utilization`, so bolting idle dummy machines onto a
    /// working stamp diluted the average and *lowered* modeled ms/tick; beacons and pipes
    /// were free. Real Factorio never runs faster because more entities exist.
    #[test]
    fn adding_idle_machines_beacons_or_pipes_never_lowers_modeled_ups() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        // A real producing stamp with arms, labs, beacons and oil fluid systems.
        let base = build_sample_150spm_layout(&catalog, &protos, &recipes);
        let cfg = LayoutEvalConfig { robot_count: 2000.0, ..LayoutEvalConfig::default() };
        let ups = |layout: &Layout| {
            let eval = evaluate_layout(layout, &protos, &catalog, &recipes, &cfg).unwrap();
            (eval.analytical.spm, eval.analytical.ups.incremental_ms)
        };
        let (spm0, ms0) = ups(&base);
        assert!(spm0 > 0.0 && ms0 > 0.0);

        // Grow a 100x100 stamp to give the dummies free room to the east.
        let mut grown = Layout::new(base.width + 60, base.height);
        for id in base.ids() {
            let mut spec = base.spec(id);
            spec.tag = 0;
            let nid = grown.insert(&protos, spec).unwrap();
            *grown.logistics_mut(nid) = base.logistics(id).clone();
        }
        // Same machines and flow; every later step compares against this grown stamp.
        let (spm_g, ms_g) = ups(&grown);
        assert!((spm_g - spm0).abs() < 1e-9);

        let sub = protos.id("substation").unwrap();
        let am3 = protos.id("assembling-machine-3").unwrap();
        let beacon = protos.id("beacon").unwrap();
        let pipe = protos.id("pipe").unwrap();
        let spd2 = protos.module_id("speed-module-2").unwrap();
        let wall = recipes.id("stone-wall").unwrap();
        let x0 = base.width + 2;
        // Power the dummy field so they count as placed, powered entities.
        for (x, y) in [(x0 + 8, 8), (x0 + 26, 8), (x0 + 44, 8), (x0 + 8, 26), (x0 + 26, 26), (x0 + 44, 26)] {
            grown.insert(&protos, EntitySpec::new(sub, x, y, NORTH)).unwrap();
        }
        let (_, ms_powered) = ups(&grown);
        assert!(ms_powered >= ms_g - 1e-12);

        // Step 1: 24 idle assemblers with an unrelated recipe and no arms.
        let mut idle = grown.clone();
        for i in 0..24 {
            let (x, y) = (x0 + 1 + (i % 12) * 4, 1 + (i / 12) * 4);
            idle.insert(&protos, EntitySpec::new(am3, x, y, NORTH).with_recipe(wall)).unwrap();
        }
        let (spm1, ms1) = ups(&idle);
        assert!((spm1 - spm0).abs() < 1e-6, "dummies must not change throughput");
        assert!(ms1 > ms_powered, "idle machines lowered UPS cost: {ms1} <= {ms_powered}");

        // Step 2: 12 beacons with speed modules, touching nothing that works.
        let mut beaconed = idle.clone();
        for i in 0..12 {
            beaconed
                .insert(&protos, EntitySpec::new(beacon, x0 + 1 + i * 4, 12, NORTH).with_modules(&[spd2, spd2]))
                .unwrap();
        }
        let (_, ms2) = ups(&beaconed);
        assert!(ms2 > ms1, "beacons were free: {ms2} <= {ms1}");

        // Step 3: a 40-tile pipe run.
        let mut piped = beaconed.clone();
        for i in 0..40 {
            piped.insert(&protos, EntitySpec::new(pipe, x0 + 1 + i, 20, NORTH)).unwrap();
        }
        let (_, ms3) = ups(&piped);
        assert!(ms3 > ms2, "pipes were free: {ms3} <= {ms2}");
    }
}
