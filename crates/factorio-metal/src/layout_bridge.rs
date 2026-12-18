//! Bridge from the free-form [`factorio_layout::Layout`] IR to the packed
//! [`CandidateLayout`] the Metal batch evaluator scores.
//!
//! Synthesizers build and mutate real `Layout`s; this module turns them into
//! GPU-ready candidates without hand-packing structs:
//!
//! ```ignore
//! let protos = ProtoTable::base_2_0();
//! let bridge = LayoutBridge::nauvis(&protos)?;
//! let batch = bridge.batch(&layouts)?;
//! let scores = MetalEvaluator::new()?.eval(&batch)?;
//! ```
//!
//! What gets packed:
//!
//! * machines (`Role::Machine`): `assembling-machine-3`, `electric-furnace`,
//!   `chemical-plant`, `oil-refinery`, `lab`, `centrifuge`, with crafting
//!   speed, power and drain from the Factorio 2.1 Nauvis catalog and their own
//!   module speed / productivity / consumption effects (all modules, including
//!   productivity modules in machines);
//! * beacons, with the raw sum of their beacon-allowed module effects (the
//!   kernel applies the 1.5 distribution effectivity and `1/sqrt(n)` itself);
//! * substations and roboports.
//!
//! Every other entity (belts, inserters, chests, pipes, rails, ...) is outside
//! the batch evaluator's model and is skipped; [`LayoutBridge::convert`]
//! reports how many. A prototype table whose geometry disagrees with the
//! kernel's fixed radii is rejected up front instead of scoring silently wrong.

use factorio_data::Catalog;
use factorio_layout::{Layout, ProtoId, ProtoTable, Role};

use crate::types::{
    BeaconBonuses, CandidateBatch, CandidateLayout, EntityKind, MachineStats, PackedBeacon,
    PackedEntity, PackedRoboport, PackedSubstation, BEACON_EFFECTIVITY, BEACON_SIZE,
    BEACON_SUPPLY_MARGIN, ROBOPORT_LOGISTIC_MARGIN, ROBOPORT_SIZE, SUBSTATION_SIZE,
    SUBSTATION_SUPPLY_MARGIN,
};
use crate::{Error, Result};

/// Base (module-free) stats of one machine kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KindStats {
    /// `crafting_speed`; for labs `researching_speed * (1 + laboratory-speed
    /// research bonus)`, as canonical `factorio-eval` runs them.
    pub crafting_speed: f32,
    /// Active power draw at 100% consumption, kW.
    pub power_kw: f32,
    /// Always-on drain, kW.
    pub drain_kw: f32,
}

/// Every machine kind the bridge maps, by prototype name.
pub const NAUVIS_MACHINES: [(&str, EntityKind); 6] = [
    ("assembling-machine-3", EntityKind::AssemblingMachine3),
    ("electric-furnace", EntityKind::ElectricFurnace),
    ("chemical-plant", EntityKind::ChemicalPlant),
    ("oil-refinery", EntityKind::OilRefinery),
    ("lab", EntityKind::Lab),
    ("centrifuge", EntityKind::Centrifuge),
];

/// Lab speed multiplier of the contract's research level: `1 +
/// laboratory-speed` (research-speed 1..6, `+250%`), the default canonical
/// `factorio-eval` uses when the catalog carries no research bonus.
pub const NAUVIS_LAB_SPEED: f32 = 1.0 + factorio_eval::beacon::LAB_SPEED_RESEARCH_BONUS_L6 as f32;

/// Factorio 2.1 Nauvis stats (`data/catalog.json`; the centrifuge is not in
/// the catalog and uses the game's 350 kW with a 1/30 drain, 11.67 kW). Labs
/// include the contract's `laboratory-speed` research ([`NAUVIS_LAB_SPEED`]).
pub const fn nauvis_stats(kind: EntityKind) -> KindStats {
    match kind {
        EntityKind::AssemblingMachine3 => KindStats { crafting_speed: 1.25, power_kw: 375.0, drain_kw: 12.5 },
        EntityKind::ElectricFurnace => KindStats { crafting_speed: 2.0, power_kw: 180.0, drain_kw: 6.0 },
        EntityKind::ChemicalPlant => KindStats { crafting_speed: 1.0, power_kw: 210.0, drain_kw: 7.0 },
        EntityKind::OilRefinery => KindStats { crafting_speed: 1.0, power_kw: 420.0, drain_kw: 14.0 },
        EntityKind::Lab => KindStats { crafting_speed: NAUVIS_LAB_SPEED, power_kw: 60.0, drain_kw: 0.0 },
        EntityKind::Centrifuge => KindStats { crafting_speed: 1.0, power_kw: 350.0, drain_kw: 11.666_667 },
    }
}

/// How the bridge treats one prototype.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Class {
    Machine(EntityKind),
    Beacon,
    Substation,
    Roboport,
    Skip,
}

/// Module effects as fractions (`0.3` = +30%).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ModuleFx {
    speed: f32,
    prod: f32,
    consumption: f32,
    allowed_in_beacon: bool,
}

/// What [`LayoutBridge::convert`] produced.
#[derive(Clone, Debug, PartialEq)]
pub struct Bridged {
    pub candidate: CandidateLayout,
    /// Live entities outside the batch model (belts, inserters, rails, ...).
    pub skipped: usize,
}

/// Prototype-table-specific converter; build once, convert many layouts.
#[derive(Clone, Debug)]
pub struct LayoutBridge {
    classes: Vec<Class>,
    stats: [KindStats; NAUVIS_MACHINES.len()],
    modules: Vec<ModuleFx>,
}

impl LayoutBridge {
    /// Bridge over `protos` with the built-in Factorio 2.1 Nauvis stats.
    pub fn nauvis(protos: &ProtoTable) -> Result<Self> {
        let stats = NAUVIS_MACHINES.map(|(_, kind)| nauvis_stats(kind));
        Self::with_stats(protos, stats)
    }

    /// Bridge whose machine stats come from a loaded catalog; kinds missing
    /// from the catalog (the centrifuge) keep their Nauvis defaults. Labs get
    /// the catalog's `laboratory-speed` research bonus, falling back to the
    /// contract level like canonical `factorio-eval`.
    pub fn from_catalog(protos: &ProtoTable, catalog: &Catalog) -> Result<Self> {
        let lab_bonus = catalog
            .research_bonus("laboratory-speed")
            .unwrap_or(factorio_eval::beacon::LAB_SPEED_RESEARCH_BONUS_L6);
        let stats = NAUVIS_MACHINES.map(|(name, kind)| {
            let fallback = nauvis_stats(kind);
            let Some(spec) = catalog.entity(name) else { return fallback };
            let speed = if kind == EntityKind::Lab {
                let base = spec.extra.get("researching_speed").and_then(|v| v.as_f64()).unwrap_or(1.0);
                Some(base * (1.0 + lab_bonus))
            } else {
                spec.crafting_speed
            };
            KindStats {
                crafting_speed: speed.map_or(fallback.crafting_speed, |v| v as f32),
                power_kw: spec.energy_usage_kw.map_or(fallback.power_kw, |v| v as f32),
                drain_kw: spec.drain_kw.map_or(fallback.drain_kw, |v| v as f32),
            }
        });
        Self::with_stats(protos, stats)
    }

    /// Overrides the stats of one machine kind (e.g. labs with research
    /// speed bonuses).
    pub fn set_stats(&mut self, kind: EntityKind, stats: KindStats) -> &mut Self {
        let slot = NAUVIS_MACHINES.iter().position(|&(_, k)| k == kind).expect("every kind is mapped");
        self.stats[slot] = stats;
        self
    }

    /// Base (module-free) stats of one machine kind, as resolved from the
    /// prototype table's catalog (or the Nauvis defaults when absent).
    pub(crate) fn kind_stats(&self, kind: EntityKind) -> KindStats {
        let slot = NAUVIS_MACHINES.iter().position(|&(_, k)| k == kind).expect("every kind is mapped");
        self.stats[slot]
    }

    fn with_stats(protos: &ProtoTable, stats: [KindStats; NAUVIS_MACHINES.len()]) -> Result<Self> {
        let mut classes = Vec::with_capacity(protos.entities.len());
        for proto in &protos.entities {
            let square = |edge: i32| proto.width as i32 == edge && proto.height as i32 == edge;
            let mismatch = |what: &str| {
                Error::Layout(format!("prototype {} does not match the kernel's {what}", proto.name))
            };
            let class = match proto.role {
                Role::Machine => {
                    let kind = NAUVIS_MACHINES
                        .iter()
                        .find(|(name, _)| *name == proto.name)
                        .map(|&(_, kind)| kind)
                        .ok_or_else(|| Error::Layout(format!("unsupported machine prototype {}", proto.name)))?;
                    let (w, h) = kind.footprint();
                    if !square(w as i32) || w != h {
                        return Err(mismatch("machine footprint"));
                    }
                    Class::Machine(kind)
                }
                Role::Beacon { supply_distance, distribution_effectivity_permille } => {
                    if !square(BEACON_SIZE)
                        || supply_distance != BEACON_SUPPLY_MARGIN
                        || distribution_effectivity_permille as f32 != BEACON_EFFECTIVITY * 1000.0
                    {
                        return Err(mismatch("beacon geometry"));
                    }
                    Class::Beacon
                }
                Role::Substation { supply_expand, .. } => {
                    if !square(SUBSTATION_SIZE) || supply_expand != SUBSTATION_SUPPLY_MARGIN {
                        return Err(mismatch("substation geometry"));
                    }
                    Class::Substation
                }
                Role::Roboport { logistic_expand, .. } => {
                    if !square(ROBOPORT_SIZE) || logistic_expand != ROBOPORT_LOGISTIC_MARGIN {
                        return Err(mismatch("roboport geometry"));
                    }
                    Class::Roboport
                }
                Role::Plain => Class::Skip,
            };
            classes.push(class);
        }
        let modules = protos
            .modules
            .iter()
            .map(|m| ModuleFx {
                speed: m.effect.speed as f32 / 1000.0,
                prod: m.effect.productivity as f32 / 1000.0,
                consumption: m.effect.consumption as f32 / 1000.0,
                allowed_in_beacon: m.allowed_in_beacon,
            })
            .collect();
        Ok(Self { classes, stats, modules })
    }

    fn class(&self, proto: ProtoId) -> Class {
        self.classes.get(proto as usize).copied().unwrap_or(Class::Skip)
    }

    /// Converts one layout. Entities keep their slot order within each class,
    /// so candidate slot `k` of a class is the `k`-th live entity of it.
    pub fn convert(&self, layout: &Layout) -> Result<Bridged> {
        let (Ok(width), Ok(height)) = (u32::try_from(layout.width), u32::try_from(layout.height)) else {
            return Err(Error::Layout(format!("negative stamp size {}x{}", layout.width, layout.height)));
        };
        let mut candidate = CandidateLayout::new(width, height);
        let mut skipped = 0;
        for id in layout.ids() {
            let class = self.class(layout.proto(id));
            if class == Class::Skip {
                skipped += 1;
                continue;
            }
            let (x, y) = layout.pos(id);
            let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
                return Err(Error::Layout(format!("entity {id} at ({x}, {y}) is outside the u16 tile grid")));
            };
            let modules = layout.modules(id);
            match class {
                Class::Machine(kind) => {
                    let base = self.stats[NAUVIS_MACHINES.iter().position(|&(_, k)| k == kind).unwrap_or(0)];
                    let (mut speed, mut prod, mut consumption) = (0.0f32, 0.0f32, 0.0f32);
                    for m in modules.iter() {
                        if let Some(fx) = self.modules.get(m as usize) {
                            speed += fx.speed;
                            prod += fx.prod;
                            consumption += fx.consumption;
                        }
                    }
                    // Factorio sums own and beacon speed effects, so own speed
                    // goes in the additive slot rather than into base_speed.
                    let stats =
                        MachineStats::new(base.crafting_speed, prod, base.power_kw, base.drain_kw, consumption)
                            .with_own_speed_bonus(speed);
                    candidate.push_machine(PackedEntity::new(kind, x, y, stats));
                }
                Class::Beacon => {
                    let mut bonuses = BeaconBonuses::new(0.0, 0.0, 0.0);
                    for m in modules.iter() {
                        if let Some(fx) = self.modules.get(m as usize).filter(|fx| fx.allowed_in_beacon) {
                            bonuses.speed += fx.speed;
                            bonuses.prod += fx.prod;
                            bonuses.consumption += fx.consumption;
                        }
                    }
                    candidate.push_beacon(PackedBeacon::new(x, y, bonuses));
                }
                Class::Substation => {
                    candidate.push_substation(PackedSubstation::new(x, y));
                }
                Class::Roboport => {
                    candidate.push_roboport(PackedRoboport::new(x, y));
                }
                Class::Skip => unreachable!("skipped above"),
            }
        }
        candidate.validate()?;
        Ok(Bridged { candidate, skipped })
    }

    /// Converts and packs many layouts into one GPU batch.
    pub fn batch(&self, layouts: &[Layout]) -> Result<CandidateBatch> {
        let mut batch = CandidateBatch::new();
        for layout in layouts {
            batch.push(&self.convert(layout)?.candidate)?;
        }
        Ok(batch)
    }
}

impl CandidateLayout {
    /// Converts a [`Layout`] with the built-in Nauvis stats. Build a
    /// [`LayoutBridge`] once instead when converting many layouts.
    pub fn from_layout(protos: &ProtoTable, layout: &Layout) -> Result<Self> {
        Ok(LayoutBridge::nauvis(protos)?.convert(layout)?.candidate)
    }
}

#[cfg(test)]
#[path = "layout_bridge/tests.rs"]
mod tests;
