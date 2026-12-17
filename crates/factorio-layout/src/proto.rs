//! Minimal entity-geometry descriptor table.
//!
//! This is the only prototype knowledge the layout engine needs: footprints,
//! collision layers, rail-grid alignment, fluidbox ports, module slots, and the
//! supply/zone parameters of substations, beacons and roboports. It is a plain
//! data table so it can be filled from `factorio_data::Catalog` later; the
//! built-in [`ProtoTable::base_2_0`] mirrors Factorio 2.0 base-game values for
//! everything the benchmark contract allows.

use serde::{Deserialize, Serialize};

use crate::geometry::{rotate_dir, Direction, Rect, EAST, NORTH, SOUTH, WEST};

pub type ProtoId = u16;
pub type ModuleId = u8;

/// What an entity collides with. Rails do not collide with other rails (crossings
/// and curve overlaps are legal) but every object collides with rails and objects.
/// `None` entities (rolling stock) ride on rails and take no tile occupancy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layer {
    Object,
    Rail,
    None,
}

/// Engine-relevant role. Everything else (belts, chests, inserters...) is `Plain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Plain,
    /// Crafting machine or lab: receives beacon effects.
    Machine,
    /// `supply_expand`: tiles added on every side of the footprint (2x2 + 8 = 18x18).
    /// `wire_reach`: max center-to-center wire distance in tiles.
    Substation { supply_expand: i32, wire_reach: i32 },
    /// `supply_distance`: tiles around the footprint (3x3 + 3 = 9x9).
    /// `distribution_effectivity_permille`: 1500 for the 2.0 base beacon.
    Beacon { supply_distance: i32, distribution_effectivity_permille: i32 },
    /// Zone sizes as tiles added around the footprint (4x4 + 23 = 50x50 logistic,
    /// 4x4 + 53 = 110x110 construction).
    Roboport { logistic_expand: i32, construction_expand: i32 },
}

/// A fluidbox connection on the north-facing footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FluidPort {
    /// Tile inside the north-oriented footprint, relative to its top-left.
    pub tile: (u8, u8),
    /// Direction the connection faces (connects to the neighbouring tile that way).
    pub dir: Direction,
    /// Ports sharing a fluidbox index on one entity are the same fluid volume.
    pub fluidbox: u8,
    /// `Some(max_distance)` for pipe-to-ground underground connections.
    pub underground: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntityProto {
    pub name: String,
    /// Footprint in tiles when facing north.
    pub width: u8,
    pub height: u8,
    pub layer: Layer,
    pub role: Role,
    /// Consumes electricity, so must be covered by an internal substation.
    pub powered: bool,
    /// Placement grid: 1 for normal entities, 2 for rails and train stops.
    pub grid: u8,
    /// Accepts the 8 intermediate directions (rails only).
    pub allows_diagonal: bool,
    /// Footprint is an axis-aligned approximation of a non-rectangular collision box.
    pub approx_footprint: bool,
    pub module_slots: u8,
    pub fluid_ports: Vec<FluidPort>,
}

impl EntityProto {
    pub fn new(name: &str, width: u8, height: u8) -> Self {
        EntityProto {
            name: name.to_string(),
            width,
            height,
            layer: Layer::Object,
            role: Role::Plain,
            powered: false,
            grid: 1,
            allows_diagonal: false,
            approx_footprint: false,
            module_slots: 0,
            fluid_ports: Vec::new(),
        }
    }
    fn powered(mut self) -> Self {
        self.powered = true;
        self
    }
    fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }
    fn modules(mut self, slots: u8) -> Self {
        self.module_slots = slots;
        self
    }
    fn ports(mut self, ports: &[(u8, u8, Direction, u8)]) -> Self {
        self.fluid_ports = ports
            .iter()
            .map(|&(tx, ty, dir, fluidbox)| FluidPort { tile: (tx, ty), dir, fluidbox, underground: None })
            .collect();
        self
    }
    fn rail(mut self, approx: bool) -> Self {
        self.layer = Layer::Rail;
        self.grid = 2;
        self.allows_diagonal = true;
        self.approx_footprint = approx;
        self
    }

    /// Footprint size after rotation.
    #[inline]
    pub fn size(&self, dir: Direction) -> (i32, i32) {
        if (dir / 4) % 2 == 1 {
            (self.height as i32, self.width as i32)
        } else {
            (self.width as i32, self.height as i32)
        }
    }

    /// Tile rectangle for an entity whose rotated footprint's top-left tile is `(x, y)`.
    #[inline]
    pub fn footprint(&self, x: i32, y: i32, dir: Direction) -> Rect {
        let (w, h) = self.size(dir);
        Rect::new(x, y, w, h)
    }

    pub fn accepts_beacons(&self) -> bool {
        self.role == Role::Machine
    }
}

/// Module effects in permille (`300` = +30%).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Effect {
    pub speed: i32,
    pub productivity: i32,
    pub consumption: i32,
    pub pollution: i32,
}

impl Effect {
    pub fn add(&mut self, o: &Effect) {
        self.speed += o.speed;
        self.productivity += o.productivity;
        self.consumption += o.consumption;
        self.pollution += o.pollution;
    }
    pub fn sub(&mut self, o: &Effect) {
        self.speed -= o.speed;
        self.productivity -= o.productivity;
        self.consumption -= o.consumption;
        self.pollution -= o.pollution;
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModuleProto {
    pub name: String,
    pub effect: Effect,
    /// Base-game beacons reject effects they do not allow (productivity).
    pub allowed_in_beacon: bool,
}

/// A world-space fluid connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorldPort {
    pub tile: (i32, i32),
    pub dir: Direction,
    pub fluidbox: u8,
    pub underground: Option<u8>,
}

impl WorldPort {
    /// Tile this port connects into.
    pub fn target(&self) -> (i32, i32) {
        let (dx, dy) = crate::geometry::cardinal_vector(self.dir);
        (self.tile.0 + dx, self.tile.1 + dy)
    }
}

/// Rotate a north-oriented port onto a footprint at `(x, y)` facing `dir`.
pub fn world_port(proto: &EntityProto, port: &FluidPort, x: i32, y: i32, dir: Direction) -> WorldPort {
    let q = (dir / 4) % 4;
    // Rotating clockwise maps tile (tx, ty) of a w*h box to (h-1-ty, tx) of an h*w box.
    let (mut tx, mut ty) = (port.tile.0 as i32, port.tile.1 as i32);
    let (mut w, mut h) = (proto.width as i32, proto.height as i32);
    for _ in 0..q {
        let ntx = h - 1 - ty;
        ty = tx;
        tx = ntx;
        std::mem::swap(&mut w, &mut h);
    }
    WorldPort {
        tile: (x + tx, y + ty),
        dir: rotate_dir(port.dir, q),
        fluidbox: port.fluidbox,
        underground: port.underground,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProtoTable {
    pub entities: Vec<EntityProto>,
    pub modules: Vec<ModuleProto>,
}

impl ProtoTable {
    pub fn push(&mut self, p: EntityProto) -> ProtoId {
        self.entities.push(p);
        (self.entities.len() - 1) as ProtoId
    }
    pub fn push_module(&mut self, m: ModuleProto) -> ModuleId {
        self.modules.push(m);
        (self.modules.len() - 1) as ModuleId
    }
    #[inline]
    pub fn get(&self, id: ProtoId) -> &EntityProto {
        &self.entities[id as usize]
    }
    pub fn id(&self, name: &str) -> Option<ProtoId> {
        self.entities.iter().position(|p| p.name == name).map(|i| i as ProtoId)
    }
    pub fn module_id(&self, name: &str) -> Option<ModuleId> {
        self.modules.iter().position(|m| m.name == name).map(|i| i as ModuleId)
    }
    /// Largest footprint side; bounds spatial-hash query padding.
    pub fn max_dim(&self) -> i32 {
        self.entities.iter().map(|p| p.width.max(p.height) as i32).max().unwrap_or(1)
    }

    /// Factorio 2.0 base-game geometry for every entity the benchmark contract allows.
    pub fn base_2_0() -> Self {
        let mut t = ProtoTable::default();
        // machine(name, square size, module slots)
        let machine = |name: &str, size: u8, slots: u8| {
            EntityProto::new(name, size, size).powered().role(Role::Machine).modules(slots)
        };
        // Assembler fluidboxes exist for every recipe here; the fluid checker only
        // sees fluids a caller assigns, so non-fluid recipes are unaffected.
        t.push(machine("assembling-machine-3", 3, 4).ports(&[(1, 0, NORTH, 0), (1, 2, SOUTH, 1)]));
        t.push(machine("electric-furnace", 3, 2));
        // Chemical plant: inputs on the north edge, outputs on the south edge.
        t.push(machine("chemical-plant", 3, 3).ports(&[
            (0, 0, NORTH, 0),
            (2, 0, NORTH, 1),
            (0, 2, SOUTH, 2),
            (2, 2, SOUTH, 3),
        ]));
        // Oil refinery (5x5): two inputs on the south edge, three outputs on the north.
        t.push(machine("oil-refinery", 5, 3).ports(&[
            (1, 4, SOUTH, 0),
            (3, 4, SOUTH, 1),
            (0, 0, NORTH, 2),
            (2, 0, NORTH, 3),
            (4, 0, NORTH, 4),
        ]));
        t.push(machine("lab", 3, 2));
        t.push(
            EntityProto::new("beacon", 3, 3)
                .powered()
                .modules(2)
                .role(Role::Beacon { supply_distance: 3, distribution_effectivity_permille: 1500 }),
        );
        t.push(EntityProto::new("substation", 2, 2).role(Role::Substation { supply_expand: 8, wire_reach: 18 }));
        t.push(
            EntityProto::new("roboport", 4, 4)
                .powered()
                .role(Role::Roboport { logistic_expand: 23, construction_expand: 53 }),
        );
        for name in [
            "wooden-chest",
            "iron-chest",
            "steel-chest",
            "passive-provider-chest",
            "active-provider-chest",
            "requester-chest",
            "buffer-chest",
            "storage-chest",
            "transport-belt",
            "fast-transport-belt",
            "express-transport-belt",
            "underground-belt",
            "fast-underground-belt",
            "express-underground-belt",
            "rail-signal",
            "rail-chain-signal",
            "constant-combinator",
        ] {
            t.push(EntityProto::new(name, 1, 1));
        }
        for name in ["inserter", "fast-inserter", "long-handed-inserter", "bulk-inserter"] {
            t.push(EntityProto::new(name, 1, 1).powered());
        }
        for name in ["splitter", "fast-splitter", "express-splitter"] {
            t.push(EntityProto::new(name, 2, 1));
        }
        for name in ["arithmetic-combinator", "decider-combinator", "selector-combinator"] {
            t.push(EntityProto::new(name, 1, 2).powered());
        }
        t.push(EntityProto::new("pipe", 1, 1).ports(&[(0, 0, NORTH, 0), (0, 0, EAST, 0), (0, 0, SOUTH, 0), (0, 0, WEST, 0)]));
        let mut ptg = EntityProto::new("pipe-to-ground", 1, 1).ports(&[(0, 0, NORTH, 0), (0, 0, SOUTH, 0)]);
        ptg.fluid_ports[1].underground = Some(10);
        t.push(ptg);
        // Pumps separate fluid systems: input and output are different fluidboxes.
        t.push(EntityProto::new("pump", 1, 2).powered().ports(&[(0, 0, NORTH, 1), (0, 1, SOUTH, 0)]));
        t.push(EntityProto::new("storage-tank", 3, 3).ports(&[
            (0, 0, NORTH, 0),
            (0, 0, WEST, 0),
            (2, 2, EAST, 0),
            (2, 2, SOUTH, 0),
        ]));
        t.push(EntityProto::new("straight-rail", 2, 2).rail(false));
        t.push(EntityProto::new("curved-rail-a", 2, 6).rail(true));
        t.push(EntityProto::new("curved-rail-b", 4, 6).rail(true));
        t.push(EntityProto::new("half-diagonal-rail", 4, 4).rail(true));
        let mut stop = EntityProto::new("train-stop", 2, 2);
        stop.grid = 2;
        t.push(stop);
        for name in ["locomotive", "cargo-wagon"] {
            let mut v = EntityProto::new(name, 2, 6);
            v.layer = Layer::None;
            v.allows_diagonal = true;
            v.approx_footprint = true;
            t.push(v);
        }

        let module = |name: &str, speed, productivity, consumption, pollution, beacon| ModuleProto {
            name: name.to_string(),
            effect: Effect { speed, productivity, consumption, pollution },
            allowed_in_beacon: beacon,
        };
        t.push_module(module("speed-module-2", 300, 0, 600, 0, true));
        t.push_module(module("efficiency-module-2", 0, 0, -400, 0, true));
        t.push_module(module("productivity-module-2", -100, 60, 600, 70, false));
        t
    }
}
