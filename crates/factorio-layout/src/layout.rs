//! Free-form layout IR.
//!
//! Entities live in slot-indexed structure-of-arrays storage: every attribute is
//! its own dense `Vec` indexed by [`EntityId`]. Removal frees a slot for reuse, so
//! ids stay small and arrays stay dense enough to upload as flat GPU buffers.
//! Nothing here constrains geometry: no rows, districts or templates. Each entity
//! has its own position, direction, recipe, modules, fluids and tag, and the
//! stamp `width`/`height` are ordinary mutable variables.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::geometry::{is_cardinal, Direction, Rect};
use crate::proto::{ModuleId, ProtoId, ProtoTable, WorldPort};

/// Slot index. Slots are reused after removal.
pub type EntityId = u32;
/// Opaque recipe id (the catalog decides what it means).
pub type RecipeId = u32;
/// Opaque fluid id; `0` means "unassigned".
pub type FluidId = u16;

pub const NO_RECIPE: RecipeId = RecipeId::MAX;
pub const NO_MODULE: ModuleId = ModuleId::MAX;
pub const NO_FLUID: FluidId = 0;
pub const MAX_MODULES: usize = 4;
pub const MAX_FLUIDBOXES: usize = 5;

/// Up to four inserted modules; empty slots hold [`NO_MODULE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Modules(pub [ModuleId; MAX_MODULES]);

impl Default for Modules {
    fn default() -> Self {
        Modules([NO_MODULE; MAX_MODULES])
    }
}

impl Modules {
    pub fn from_slice(ids: &[ModuleId]) -> Self {
        let mut m = Modules::default();
        for (slot, &id) in m.0.iter_mut().zip(ids) {
            *slot = id;
        }
        m
    }
    pub fn iter(&self) -> impl Iterator<Item = ModuleId> + '_ {
        self.0.iter().copied().filter(|&m| m != NO_MODULE)
    }
    pub fn count(&self) -> usize {
        self.iter().count()
    }
}

/// How items or fluids move between members. Annotation only: nets never restrict
/// where entities may be placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NetKind {
    /// Inserter directly between two machines/chests.
    DirectInsertion,
    Belt,
    Pipe,
    LogisticRobots,
    RailStation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Net {
    pub kind: NetKind,
    /// Opaque item/fluid id carried by the net, if dedicated.
    pub item: Option<u32>,
    pub members: Vec<EntityId>,
}

/// Per-entity executable logistics metadata (requests, robot fleet, filters,
/// cargo inventory, and train-stop station name).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Logistics {
    pub requests: Vec<(String, u32)>,
    pub robots: u32,
    pub filters: Vec<String>,
    pub cargo: Vec<(String, u32)>,
    pub station: Option<String>,
    /// Optional chest inventory bar limit (number of unlocked slots) for fast back-pressure.
    pub bar: Option<u32>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error("unknown prototype {0}")]
    UnknownProto(ProtoId),
    #[error("direction {0} is not valid for this entity")]
    BadDirection(Direction),
    #[error("entity {0} does not exist")]
    NoEntity(EntityId),
    #[error("entity has only {slots} module slots, got {given}")]
    TooManyModules { slots: usize, given: usize },
    #[error("fluidbox {0} out of range")]
    BadFluidbox(u8),
    #[error("stamp size must be positive, got {0}x{1}")]
    BadSize(i32, i32),
}

/// A plain value describing one entity, used for insertion and export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitySpec {
    pub proto: ProtoId,
    /// Top-left tile of the rotated footprint.
    pub x: i32,
    pub y: i32,
    pub dir: Direction,
    pub recipe: RecipeId,
    pub modules: Modules,
    pub fluids: [FluidId; MAX_FLUIDBOXES],
    /// Free user metadata (e.g. optimizer group id).
    pub tag: u32,
}

impl EntitySpec {
    pub fn new(proto: ProtoId, x: i32, y: i32, dir: Direction) -> Self {
        EntitySpec {
            proto,
            x,
            y,
            dir,
            recipe: NO_RECIPE,
            modules: Modules::default(),
            fluids: [NO_FLUID; MAX_FLUIDBOXES],
            tag: 0,
        }
    }
    pub fn with_modules(mut self, ids: &[ModuleId]) -> Self {
        self.modules = Modules::from_slice(ids);
        self
    }
    pub fn with_recipe(mut self, recipe: RecipeId) -> Self {
        self.recipe = recipe;
        self
    }
    pub fn with_fluid(mut self, fluidbox: usize, fluid: FluidId) -> Self {
        self.fluids[fluidbox] = fluid;
        self
    }
}

/// GPU-friendly flat record (`#[repr(C)]`, 24 bytes, no padding).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlatEntity {
    pub x: i32,
    pub y: i32,
    pub w: u16,
    pub h: u16,
    pub proto: u16,
    pub dir: u8,
    pub module_count: u8,
    pub recipe: u32,
    pub tag: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    proto: Vec<ProtoId>,
    x: Vec<i32>,
    y: Vec<i32>,
    dir: Vec<Direction>,
    alive: Vec<bool>,
    recipe: Vec<RecipeId>,
    modules: Vec<Modules>,
    fluids: Vec<[FluidId; MAX_FLUIDBOXES]>,
    tag: Vec<u32>,
    #[serde(default)]
    logistics: Vec<Logistics>,
    free: Vec<EntityId>,
    len: usize,
    pub nets: Vec<Net>,
}

impl Layout {
    pub fn new(width: i32, height: i32) -> Self {
        Layout { width, height, ..Default::default() }
    }

    /// Stamp rectangle `[0, W) x [0, H)`.
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
    /// Live entity count.
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Number of slots (live + free); per-entity arrays have this length.
    pub fn slot_count(&self) -> usize {
        self.alive.len()
    }
    #[inline]
    pub fn is_alive(&self, id: EntityId) -> bool {
        self.alive.get(id as usize).copied().unwrap_or(false)
    }
    pub fn ids(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.alive.iter().enumerate().filter(|(_, &a)| a).map(|(i, _)| i as EntityId)
    }

    #[inline]
    pub fn proto(&self, id: EntityId) -> ProtoId {
        self.proto[id as usize]
    }
    #[inline]
    pub fn pos(&self, id: EntityId) -> (i32, i32) {
        (self.x[id as usize], self.y[id as usize])
    }
    #[inline]
    pub fn dir(&self, id: EntityId) -> Direction {
        self.dir[id as usize]
    }
    pub fn recipe(&self, id: EntityId) -> Option<RecipeId> {
        Some(self.recipe[id as usize]).filter(|&r| r != NO_RECIPE)
    }
    #[inline]
    pub fn modules(&self, id: EntityId) -> Modules {
        self.modules[id as usize]
    }
    #[inline]
    pub fn fluids(&self, id: EntityId) -> [FluidId; MAX_FLUIDBOXES] {
        self.fluids[id as usize]
    }
    pub fn tag(&self, id: EntityId) -> u32 {
        self.tag[id as usize]
    }
    #[inline]
    pub fn logistics(&self, id: EntityId) -> &Logistics {
        &self.logistics[id as usize]
    }
    #[inline]
    pub fn logistics_mut(&mut self, id: EntityId) -> &mut Logistics {
        &mut self.logistics[id as usize]
    }
    #[inline]
    pub fn rect(&self, protos: &ProtoTable, id: EntityId) -> Rect {
        let i = id as usize;
        protos.get(self.proto[i]).footprint(self.x[i], self.y[i], self.dir[i])
    }
    /// Factorio world position of the entity center (blueprint export).
    pub fn center(&self, protos: &ProtoTable, id: EntityId) -> (f64, f64) {
        let (cx, cy) = self.rect(protos, id).center2();
        (cx as f64 / 2.0, cy as f64 / 2.0)
    }
    pub fn spec(&self, id: EntityId) -> EntitySpec {
        let i = id as usize;
        EntitySpec {
            proto: self.proto[i],
            x: self.x[i],
            y: self.y[i],
            dir: self.dir[i],
            recipe: self.recipe[i],
            modules: self.modules[i],
            fluids: self.fluids[i],
            tag: self.tag[i],
        }
    }
    /// World-space fluid connections, rotated with the entity.
    pub fn fluid_ports<'a>(&self, protos: &'a ProtoTable, id: EntityId) -> impl Iterator<Item = WorldPort> + 'a {
        let i = id as usize;
        let p = protos.get(self.proto[i]);
        let (x, y, d) = (self.x[i], self.y[i], self.dir[i]);
        p.fluid_ports.iter().map(move |port| crate::proto::world_port(p, port, x, y, d))
    }

    pub fn validate_spec(protos: &ProtoTable, s: &EntitySpec) -> Result<(), LayoutError> {
        let p = protos.entities.get(s.proto as usize).ok_or(LayoutError::UnknownProto(s.proto))?;
        check_dir(p.allows_diagonal, s.dir)?;
        let given = s.modules.count();
        if given > p.module_slots as usize {
            return Err(LayoutError::TooManyModules { slots: p.module_slots as usize, given });
        }
        Ok(())
    }

    // Raw mutators. They do not maintain any derived state; use
    // `IncrementalLayout` for mutation with exact incremental validity.

    pub fn insert(&mut self, protos: &ProtoTable, s: EntitySpec) -> Result<EntityId, LayoutError> {
        Self::validate_spec(protos, &s)?;
        self.len += 1;
        if let Some(id) = self.free.pop() {
            self.write(id as usize, s);
            return Ok(id);
        }
        self.proto.push(s.proto);
        self.x.push(s.x);
        self.y.push(s.y);
        self.dir.push(s.dir);
        self.alive.push(true);
        self.recipe.push(s.recipe);
        self.modules.push(s.modules);
        self.fluids.push(s.fluids);
        self.tag.push(s.tag);
        self.logistics.push(Logistics::default());
        Ok((self.alive.len() - 1) as EntityId)
    }

    fn write(&mut self, i: usize, s: EntitySpec) {
        self.proto[i] = s.proto;
        self.x[i] = s.x;
        self.y[i] = s.y;
        self.dir[i] = s.dir;
        self.alive[i] = true;
        self.recipe[i] = s.recipe;
        self.modules[i] = s.modules;
        self.fluids[i] = s.fluids;
        self.tag[i] = s.tag;
        self.logistics[i] = Logistics::default();
    }

    pub fn remove(&mut self, id: EntityId) -> Result<EntitySpec, LayoutError> {
        self.check(id)?;
        let spec = self.spec(id);
        self.alive[id as usize] = false;
        self.logistics[id as usize] = Logistics::default();
        self.free.push(id);
        self.len -= 1;
        for net in &mut self.nets {
            net.members.retain(|&m| m != id);
        }
        Ok(spec)
    }

    pub fn set_pos(&mut self, id: EntityId, x: i32, y: i32) -> Result<(), LayoutError> {
        self.check(id)?;
        self.x[id as usize] = x;
        self.y[id as usize] = y;
        Ok(())
    }

    pub fn set_dir(&mut self, protos: &ProtoTable, id: EntityId, dir: Direction) -> Result<(), LayoutError> {
        self.check(id)?;
        check_dir(protos.get(self.proto[id as usize]).allows_diagonal, dir)?;
        self.dir[id as usize] = dir;
        Ok(())
    }

    pub fn set_modules(&mut self, protos: &ProtoTable, id: EntityId, modules: Modules) -> Result<(), LayoutError> {
        self.check(id)?;
        let slots = protos.get(self.proto[id as usize]).module_slots as usize;
        if modules.count() > slots {
            return Err(LayoutError::TooManyModules { slots, given: modules.count() });
        }
        self.modules[id as usize] = modules;
        Ok(())
    }

    pub fn set_recipe(&mut self, id: EntityId, recipe: Option<RecipeId>) -> Result<(), LayoutError> {
        self.check(id)?;
        self.recipe[id as usize] = recipe.unwrap_or(NO_RECIPE);
        Ok(())
    }

    pub fn set_fluid(&mut self, id: EntityId, fluidbox: u8, fluid: FluidId) -> Result<(), LayoutError> {
        self.check(id)?;
        let slot = self.fluids[id as usize].get_mut(fluidbox as usize).ok_or(LayoutError::BadFluidbox(fluidbox))?;
        *slot = fluid;
        Ok(())
    }

    pub fn set_tag(&mut self, id: EntityId, tag: u32) -> Result<(), LayoutError> {
        self.check(id)?;
        self.tag[id as usize] = tag;
        Ok(())
    }

    pub fn add_net(&mut self, net: Net) -> usize {
        self.nets.push(net);
        self.nets.len() - 1
    }

    pub fn check(&self, id: EntityId) -> Result<(), LayoutError> {
        if self.is_alive(id) {
            Ok(())
        } else {
            Err(LayoutError::NoEntity(id))
        }
    }

    /// Dense flat export of live entities (slot order).
    pub fn to_flat(&self, protos: &ProtoTable) -> Vec<FlatEntity> {
        self.ids()
            .map(|id| {
                let i = id as usize;
                let (w, h) = protos.get(self.proto[i]).size(self.dir[i]);
                FlatEntity {
                    x: self.x[i],
                    y: self.y[i],
                    w: w as u16,
                    h: h as u16,
                    proto: self.proto[i],
                    dir: self.dir[i],
                    module_count: self.modules[i].count() as u8,
                    recipe: self.recipe[i],
                    tag: self.tag[i],
                }
            })
            .collect()
    }
}

fn check_dir(allows_diagonal: bool, dir: Direction) -> Result<(), LayoutError> {
    if dir >= 16 || (!allows_diagonal && !is_cardinal(dir)) {
        Err(LayoutError::BadDirection(dir))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod logistics_tests {
    use super::*;
    use crate::geometry::NORTH;
    use crate::proto::ProtoTable;

    #[test]
    fn logistics_defaults_mutates_and_resets_on_slot_reuse() {
        let protos = ProtoTable::base_2_0();
        let pid = protos.id("requester-chest").expect("requester-chest");
        let mut layout = Layout::new(10, 10);

        let id0 = layout.insert(&protos, EntitySpec::new(pid, 1, 1, NORTH)).unwrap();
        assert_eq!(layout.logistics(id0), &Logistics::default());

        {
            let log = layout.logistics_mut(id0);
            log.requests.push(("iron-plate".to_string(), 200));
            log.robots = 150;
            log.filters.push("copper-plate".to_string());
            log.cargo.push(("stone".to_string(), 100));
            log.station = Some("Supply-1".to_string());
        }
        let cloned = layout.logistics(id0).clone();
        assert_eq!(cloned.requests, vec![("iron-plate".to_string(), 200)]);
        assert_eq!(cloned.robots, 150);
        assert_eq!(cloned.filters, vec!["copper-plate".to_string()]);
        assert_eq!(cloned.cargo, vec![("stone".to_string(), 100)]);
        assert_eq!(cloned.station.as_deref(), Some("Supply-1"));

        // Removing and reusing the slot must clear stale logistics metadata.
        layout.remove(id0).unwrap();
        let id_reused = layout.insert(&protos, EntitySpec::new(pid, 2, 2, NORTH)).unwrap();
        assert_eq!(id_reused, id0);
        assert_eq!(layout.logistics(id_reused), &Logistics::default());
    }
}
