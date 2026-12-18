//! Bridge from a real [`factorio_layout::Layout`] to the GPU-ready
//! [`CompiledGpuBase`] scored by [`crate::MetalProposalEvaluator`].
//!
//! Synthesizers build a free-form layout; this module turns it into the packed
//! shared-base representation without hand-deriving recipe demands or beacon
//! adjacency:
//!
//! ```ignore
//! let catalog = Catalog::load("data/catalog.json")?;
//! let protos = factorio_eval::bridge::proto_table_from_catalog(&catalog);
//! let base = CompiledGpuBase::from_layout(&layout, &protos, &catalog)?;
//! let evaluator = MetalProposalEvaluator::new(&base, 1024)?;
//! ```
//!
//! Only entities that are inside the stamp's internal substation power grid
//! contribute: powered crafting machines and labs become base machines, powered
//! beacons project their allowed module effects onto exactly the machines whose
//! footprint intersects the beacon's `3x3 + 2*supply_distance` supply box (9x9
//! at the standard 3-tile reach), and powered non-machine entities add their
//! catalog fixed draw. Recipe definitions, craft times, science-pack DAG
//! demands, productivity eligibility, and machine stats come from
//! [`factorio_eval::bridge::RecipeIndex`] and [`factorio_data::Catalog`], so
//! the base tracks `data/catalog.json` instead of duplicating prototype
//! numbers.
//!
//! [ProposalBridge] precomputes the catalog-derived tables and converts many
//! layouts; [`CompiledGpuBase::from_layout`] and
//! [`compiled_base_from_layout`] are the one-shot conveniences.

use std::collections::HashMap;

use factorio_data::Catalog;
use factorio_eval::bridge::RecipeIndex;
use factorio_eval::flow::RecipeDef;
use factorio_layout::{Layout, ProtoTable, Role};

use crate::layout_bridge::LayoutBridge;
use crate::proposals::{
    fixed_to_f32, BaseBeaconSpec, BaseBuilder, BaseMachineSpec, BaseRecipe, BeaconLookup,
    CompiledGpuBase, FIXED_SCALE, MAX_BEACONS, MAX_LINKS, MAX_MACHINES, MAX_RECIPES, NO_RECIPE,
    OIL_ADVANCED, OIL_BASIC, OIL_HEAVY_CRACKING, OIL_LAB, OIL_LIGHT_CRACKING, OIL_LUBRICANT,
    OIL_SOLID_HEAVY, OIL_SOLID_LIGHT, OIL_SOLID_PETROLEUM,
};
use crate::types::EntityKind;
use crate::{Error, Result};

/// Prototype effects are permille (`300` = +30%); proposal fixed point is
/// [`FIXED_SCALE`] (`10_000` = 1.0).
const PERMILLE_TO_FIXED: i32 = (FIXED_SCALE / 1000) as i32;
const _: () = assert!(PERMILLE_TO_FIXED == 10);

/// Lab research cycle length in seconds (the canonical `factorio-eval`
/// laboratory cycle; a lab consumes one science-pack set per cycle).
const LAB_CYCLE_SECONDS: f64 = 60.0;

/// The eight oil-chain recipes wired into the proposal evaluator's closed-form
/// oil balance, by catalog name.
const OIL_SLOT_NAMES: [(usize, &str); 8] = [
    (OIL_ADVANCED, "advanced-oil-processing"),
    (OIL_BASIC, "basic-oil-processing"),
    (OIL_HEAVY_CRACKING, "heavy-oil-cracking"),
    (OIL_LIGHT_CRACKING, "light-oil-cracking"),
    (OIL_SOLID_HEAVY, "solid-fuel-from-heavy-oil"),
    (OIL_SOLID_LIGHT, "solid-fuel-from-light-oil"),
    (OIL_SOLID_PETROLEUM, "solid-fuel-from-petroleum-gas"),
    (OIL_LUBRICANT, "lubricant"),
];

/// The recipe slot a machine maps to in the bridged base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RecipeKey {
    Catalog(u32),
    Lab,
    Idle,
}

#[derive(Clone, Copy, Debug)]
struct RawMachine {
    recipe_id: u32,
    base_speed: i32,
    power_kw: f32,
    drain_kw: f32,
    own_speed: i32,
    own_power: i32,
    own_prod: i32,
    x: u16,
    y: u16,
    rect: factorio_layout::Rect,
}

#[derive(Clone, Copy, Debug)]
struct RawRecipe {
    key: RecipeKey,
}

/// Catalog-backed converter from free-form layouts to [`CompiledGpuBase`].
#[derive(Clone, Debug)]
pub struct ProposalBridge {
    bridge: LayoutBridge,
    recipes: RecipeIndex,
    protos: ProtoTable,
    catalog: Catalog,
}

impl ProposalBridge {
    /// Builds the bridge for `protos` using recipe definitions and machine
    /// stats from `catalog`. Geometry is validated against the kernel's fixed
    /// beacon/substation/roboport radii up front.
    pub fn new(protos: &ProtoTable, catalog: &Catalog) -> Result<Self> {
        Ok(Self {
            bridge: LayoutBridge::from_catalog(protos, catalog)?,
            recipes: RecipeIndex::from_catalog(catalog),
            protos: protos.clone(),
            catalog: catalog.clone(),
        })
    }

    /// Builds the bridge with a caller-supplied [`RecipeIndex`] (e.g. one whose
    /// ids already match the layouts a synthesizer emits).
    pub fn with_recipe_index(
        protos: &ProtoTable,
        catalog: &Catalog,
        recipes: RecipeIndex,
    ) -> Result<Self> {
        Ok(Self {
            bridge: LayoutBridge::from_catalog(protos, catalog)?,
            recipes,
            protos: protos.clone(),
            catalog: catalog.clone(),
        })
    }

    /// Converts one layout into the shared-base proposal representation.
    pub fn convert(&self, layout: &Layout) -> Result<CompiledGpuBase> {
        let (Ok(width), Ok(height)) = (u32::try_from(layout.width), u32::try_from(layout.height))
        else {
            return Err(Error::Layout(format!(
                "negative stamp size {}x{}",
                layout.width, layout.height
            )));
        };
        if width == 0 || height == 0 {
            return Err(Error::Layout(format!("stamp size must be positive, got {width}x{height}")));
        }
        if width.checked_mul(height).is_none() {
            return Err(Error::Layout(format!("stamp area overflows: {width}x{height}")));
        }

        let protos = &self.protos;
        let bounds = layout.bounds();
        let ids: Vec<_> = layout.ids().collect();

        // Internal substations: fully inside the stamp, exactly as the layout
        // engine counts internal power. Their expanded boxes define the grid.
        let mut supply_boxes = Vec::new();
        for &id in &ids {
            let proto = protos.get(layout.proto(id));
            if let Role::Substation { supply_expand, .. } = proto.role {
                let rect = layout.rect(protos, id);
                if bounds.contains_rect(&rect) {
                    supply_boxes.push(rect.expand(supply_expand));
                }
            }
        }
        let powered = |rect: factorio_layout::Rect| {
            supply_boxes.iter().any(|supply| supply.intersects(&rect))
        };

        let mut raw_machines: Vec<RawMachine> = Vec::new();
        let mut raw_beacons: Vec<(factorio_layout::Rect, i32, i32)> = Vec::new();
        let mut fixed_power_kw = 0.0f32;
        let mut recipe_keys: Vec<RecipeKey> = Vec::new();
        let mut recipe_ids: HashMap<RecipeKey, u32> = HashMap::new();
        let mut raw_recipes: Vec<RawRecipe> = Vec::new();
        let mut recipe_power_sum: Vec<f32> = Vec::new();
        let mut recipe_power_count: Vec<u32> = Vec::new();

        fn register_recipe(
            recipe_keys: &mut Vec<RecipeKey>,
            recipe_ids: &mut HashMap<RecipeKey, u32>,
            raw_recipes: &mut Vec<RawRecipe>,
            key: RecipeKey,
            raw: RawRecipe,
        ) -> Result<u32> {
            if let Some(&id) = recipe_ids.get(&key) {
                return Ok(id);
            }
            let id = recipe_keys.len() as u32;
            if recipe_keys.len() >= MAX_RECIPES {
                return Err(Error::Capacity {
                    what: "recipes",
                    got: recipe_keys.len() + 1,
                    max: MAX_RECIPES,
                });
            }
            recipe_keys.push(key);
            recipe_ids.insert(key, id);
            raw_recipes.push(raw);
            Ok(id)
        }

        for &id in &ids {
            let proto = protos.get(layout.proto(id));
            let rect = layout.rect(protos, id);
            let is_machine = proto.role == Role::Machine;
            let is_beacon = matches!(proto.role, Role::Beacon { .. });
            if (is_machine || is_beacon) && !powered(rect) {
                continue;
            }
            if !is_machine && !is_beacon {
                if proto.powered && powered(rect) {
                    if let Some(entity) = self.catalog.entity(&proto.name) {
                        fixed_power_kw += entity.energy_usage_kw.unwrap_or(0.0) as f32
                            + entity.drain_kw.unwrap_or(0.0) as f32;
                    }
                }
                continue;
            }

            let modules = layout.modules(id);
            if modules.count() > proto.module_slots as usize {
                return Err(Error::Layout(format!(
                    "entity {id} ({}) has {} modules but {} slots",
                    proto.name,
                    modules.count(),
                    proto.module_slots
                )));
            }

            if is_beacon {
                let Role::Beacon { supply_distance, .. } = proto.role else { unreachable!() };
                let (mut speed, mut power) = (0i32, 0i32);
                for mid in modules.iter() {
                    let module = protos.modules.get(mid as usize).ok_or_else(|| {
                        Error::Layout(format!("entity {id} references unknown module {mid}"))
                    })?;
                    if module.allowed_in_beacon {
                        speed += module.effect.speed.saturating_mul(PERMILLE_TO_FIXED);
                        power += module.effect.consumption.saturating_mul(PERMILLE_TO_FIXED);
                    }
                }
                raw_beacons.push((rect.expand(supply_distance), speed, power));
                continue;
            }

            // Machines: labs ignore their recipe field (research speed is the
            // lab stat); crafting machines with no recipe keep an idle slot so
            // machine/module proposals still address them.
            let kind = crate::layout_bridge::NAUVIS_MACHINES
                .iter()
                .find(|(name, _)| *name == proto.name)
                .map(|&(_, kind)| kind)
                .ok_or_else(|| Error::Layout(format!("unsupported machine prototype {}", proto.name)))?;
            let is_lab = kind == EntityKind::Lab;
            let key = if is_lab {
                RecipeKey::Lab
            } else {
                match layout.recipe(id) {
                    Some(rid) if self.recipes.get(rid).is_some() => RecipeKey::Catalog(rid),
                    Some(rid) => {
                        return Err(Error::Layout(format!(
                            "entity {id} references unknown recipe index {rid}"
                        )))
                    }
                    None => RecipeKey::Idle,
                }
            };
            let (energy_seconds, prod_eligible, base_stats) = match key {
                RecipeKey::Catalog(rid) => {
                    let def = self.recipes.get(rid).expect("checked above");
                    (def.energy_seconds.max(1e-9), def.productivity_eligible, kind)
                }
                RecipeKey::Lab => (LAB_CYCLE_SECONDS, true, kind),
                RecipeKey::Idle => (1.0, false, kind),
            };
            let recipe_id = register_recipe(
                &mut recipe_keys,
                &mut recipe_ids,
                &mut raw_recipes,
                key,
                RawRecipe { key },
            )?;
            while recipe_power_sum.len() <= recipe_id as usize {
                recipe_power_sum.push(0.0);
                recipe_power_count.push(0);
            }
            let (Ok(x), Ok(y)) = (u16::try_from(layout.pos(id).0), u16::try_from(layout.pos(id).1))
            else {
                return Err(Error::Layout(format!(
                    "entity {id} at {:?} is outside the u16 tile grid",
                    layout.pos(id)
                )));
            };

            let stats = self.bridge.kind_stats(base_stats);
            // Base machine speed is effective crafts/s: crafting speed divided
            // by the recipe's craft time (or the lab rate / research cycle).
            let base_speed = (stats.crafting_speed as f64 / energy_seconds
                * FIXED_SCALE as f64)
                .round()
                .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            let (mut own_speed, mut own_power, mut own_prod) = (0i32, 0i32, 0i32);
            for mid in modules.iter() {
                let module = protos.modules.get(mid as usize).ok_or_else(|| {
                    Error::Layout(format!("entity {id} references unknown module {mid}"))
                })?;
                own_speed += module.effect.speed.saturating_mul(PERMILLE_TO_FIXED);
                own_power += module.effect.consumption.saturating_mul(PERMILLE_TO_FIXED);
                if prod_eligible {
                    own_prod += module.effect.productivity.saturating_mul(PERMILLE_TO_FIXED);
                }
            }
            raw_machines.push(RawMachine {
                recipe_id,
                base_speed,
                power_kw: stats.power_kw,
                drain_kw: stats.drain_kw,
                own_speed,
                own_power,
                own_prod,
                x,
                y,
                rect,
            });
            recipe_power_sum[recipe_id as usize] += stats.power_kw;
            recipe_power_count[recipe_id as usize] += 1;
        }

        if raw_machines.len() > MAX_MACHINES {
            return Err(Error::Capacity {
                what: "machines",
                got: raw_machines.len(),
                max: MAX_MACHINES,
            });
        }
        if raw_beacons.len() > MAX_BEACONS {
            return Err(Error::Capacity {
                what: "beacons",
                got: raw_beacons.len(),
                max: MAX_BEACONS,
            });
        }

        // Exact beacon -> machine adjacency: machine footprint intersects the
        // beacon supply box (3x3 beacon + 3-tile reach = 9x9), matching
        // `factorio_layout`'s beacon_rect / beacon_links geometry.
        let mut beacon_specs = Vec::with_capacity(raw_beacons.len());
        let mut total_links = 0usize;
        for &(supply_box, speed, power) in &raw_beacons {
            let mut machines = Vec::new();
            for (index, machine) in raw_machines.iter().enumerate() {
                if supply_box.intersects(&machine.rect) {
                    machines.push(index as u32);
                }
            }
            total_links += machines.len();
            if total_links > MAX_LINKS {
                return Err(Error::Capacity {
                    what: "beacon links",
                    got: total_links,
                    max: MAX_LINKS,
                });
            }
            beacon_specs.push(BaseBeaconSpec::new(speed, power, machines));
        }

        // Recipe demands (crafts/s per SPM) from the catalog science-pack DAG.
        let (catalog_demands, petrol_demand_per_spm) = dag_demands(&self.recipes);

        // Effective capacities under the base beacon configuration, used only
        // to size the oil-chain plan when a recipe has no direct DAG demand.
        let lookup = BeaconLookup::new();
        let mut caps = vec![0.0f32; recipe_keys.len()];
        let mut beacon_count = vec![0u32; raw_machines.len()];
        let mut beacon_speed_sum = vec![0i64; raw_machines.len()];
        for beacon in &beacon_specs {
            for &machine in &beacon.machines {
                let i = machine as usize;
                beacon_count[i] += 1;
                beacon_speed_sum[i] += beacon.speed as i64;
            }
        }
        for (i, machine) in raw_machines.iter().enumerate() {
            let factor = lookup.factor(beacon_count[i]);
            let speed_sum = beacon_speed_sum[i].clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            let speed = fixed_to_f32(machine.base_speed)
                * (1.0
                    + fixed_to_f32(machine.own_speed)
                    + factor * fixed_to_f32(speed_sum))
                * (1.0 + fixed_to_f32(machine.own_prod));
            caps[machine.recipe_id as usize] += speed;
        }

        let mut demands = vec![0.0f32; recipe_keys.len()];
        for (local, raw) in raw_recipes.iter().enumerate() {
            demands[local] = match raw.key {
                RecipeKey::Catalog(rid) => catalog_demands[rid as usize],
                RecipeKey::Lab => 1.0 / LAB_CYCLE_SECONDS as f32,
                RecipeKey::Idle => 0.0,
            };
        }
        // Reference SPM from every directly demanded recipe; the oil-chain
        // recipes without a DAG demand are planned at full capacity at that
        // SPM so the closed-form oil balance tests their actual balance.
        let mut reference_spm = f32::INFINITY;
        for (local, raw) in raw_recipes.iter().enumerate() {
            if demands[local] > 0.0 && caps[local] > 0.0 {
                reference_spm = reference_spm.min(caps[local] / demands[local]);
            }
            let _ = raw;
        }
        if !reference_spm.is_finite() || reference_spm <= 0.0 {
            reference_spm = 60.0;
        }
        let is_oil_chain = |key: RecipeKey| match key {
            RecipeKey::Catalog(rid) => OIL_SLOT_NAMES
                .iter()
                .any(|&(_, name)| name == self.recipes.name(rid).unwrap_or("")),
            _ => false,
        };
        for (local, raw) in raw_recipes.iter().enumerate() {
            if demands[local] == 0.0 && caps[local] > 0.0 && is_oil_chain(raw.key) {
                demands[local] = caps[local] / reference_spm;
            }
        }

        let mut builder = BaseBuilder::new(width, height)
            .fixed_power_kw(fixed_power_kw)
            .petrol_demand_per_spm(petrol_demand_per_spm as f32);
        for (local, raw) in raw_recipes.iter().enumerate() {
            let _ = raw;
            let active_kw = if recipe_power_count[local] > 0 {
                recipe_power_sum[local] / recipe_power_count[local] as f32
            } else {
                0.0
            };
            // Own productivity modules are already folded into each machine's
            // cur_eff_speed, so the recipe-level multiplier stays 1.
            builder.push_recipe(BaseRecipe::new(demands[local], 1.0, active_kw));
        }
        for machine in &raw_machines {
            builder.push_machine(
                BaseMachineSpec::new(
                    machine.recipe_id,
                    machine.base_speed,
                    machine.power_kw,
                    machine.x,
                    machine.y,
                )
                .with_drain(machine.drain_kw)
                .with_modules(machine.own_speed, machine.own_power, machine.own_prod),
            );
        }
        for beacon in beacon_specs {
            builder.push_beacon(beacon);
        }
        for &(slot, name) in &OIL_SLOT_NAMES {
            if let Some(rid) = self.recipes.id(name) {
                if let Some(&local) = recipe_ids.get(&RecipeKey::Catalog(rid)) {
                    builder = builder.oil_recipe(slot, local);
                }
            }
        }
        if let Some(&lab) = recipe_ids.get(&RecipeKey::Lab) {
            builder = builder.oil_recipe(OIL_LAB, lab);
        }
        builder.build()
    }
}

/// Computes crafts/s per SPM for every catalog recipe from the science-pack
/// DAG, plus the petroleum-gas demand of the non-oil factory per SPM.
fn dag_demands(recipes: &RecipeIndex) -> (Vec<f32>, f64) {
    let defs: &[RecipeDef] = &recipes.recipes;
    let n = defs.len();
    let is_oil_balance = |def: &RecipeDef| {
        matches!(
            def.name.as_str(),
            "advanced-oil-processing"
                | "basic-oil-processing"
                | "heavy-oil-cracking"
                | "light-oil-cracking"
        )
    };
    let is_oil_sink = |def: &RecipeDef| def.name.starts_with("solid-fuel-from-");

    // Producer map excludes the multi-output / oil-balance recipes (their
    // stoichiometry is handled by the oil solver); first recipe wins otherwise.
    let mut producer: HashMap<&str, (usize, f64)> = HashMap::new();
    for (rs, def) in defs.iter().enumerate() {
        if is_oil_balance(def) || is_oil_sink(def) {
            continue;
        }
        for (item, amount) in &def.results {
            producer.entry(item.as_str()).or_insert((rs, amount.max(1e-9)));
        }
    }

    let mut craft = vec![0.0f64; n];
    for (rs, def) in defs.iter().enumerate() {
        for (item, amount) in &def.results {
            if item.ends_with("-science-pack") {
                craft[rs] += (1.0 / 60.0) / amount.max(1e-9);
            }
        }
    }

    // Propagate ingredient demands downstream while a recipe's craft demand
    // grows. The catalog DAG is acyclic, so `n` passes converge exactly.
    let mut propagated = vec![0.0f64; n];
    for _ in 0..=n {
        let mut changed = false;
        for (rs, def) in defs.iter().enumerate() {
            let delta = craft[rs] - propagated[rs];
            if delta.abs() <= 1e-12 {
                continue;
            }
            propagated[rs] = craft[rs];
            changed = true;
            for (ingredient, amount) in &def.ingredients {
                if let Some(&(prs, out)) = producer.get(ingredient.as_str()) {
                    craft[prs] += delta * amount / out;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let petrol_demand = defs
        .iter()
        .enumerate()
        .map(|(rs, def)| {
            let amount: f64 = def
                .ingredients
                .iter()
                .filter(|(ingredient, _)| ingredient == "petroleum-gas")
                .map(|(_, amount)| *amount)
                .sum();
            craft[rs] * amount
        })
        .sum();
    (craft.iter().map(|&c| c as f32).collect(), petrol_demand)
}

/// Convenience: converts `layout` using a fresh catalog-backed bridge.
pub fn compiled_base_from_layout(
    layout: &Layout,
    protos: &ProtoTable,
    catalog: &Catalog,
) -> Result<CompiledGpuBase> {
    ProposalBridge::new(protos, catalog)?.convert(layout)
}

impl CompiledGpuBase {
    /// Converts a [`Layout`] into the shared-base proposal representation,
    /// deriving recipe demands and machine stats from `catalog`.
    pub fn from_layout(layout: &Layout, protos: &ProtoTable, catalog: &Catalog) -> Result<Self> {
        compiled_base_from_layout(layout, protos, catalog)
    }
}

#[cfg(test)]
#[path = "proposal_bridge/tests.rs"]
mod tests;
