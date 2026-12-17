//! Exact incremental validity engine.
//!
//! Every mutation is expressed as `detach(id)` (undo all of the entity's
//! contributions), a raw IR change, then `attach(id)` (re-apply them). Each step
//! touches only the entity's footprint tiles and the entities inside its supply,
//! beacon or zone neighbourhood, found through spatial hashes. Stamp resizes are
//! the one O(N) operation: bounds containment flips for everyone.
//!
//! The derived state is exactly what [`crate::reference::recompute_from_scratch`]
//! computes, and the differential tests assert field-for-field equality.

use crate::geometry::{Direction, Rect};
use crate::layout::{EntityId, EntitySpec, FluidId, Layout, LayoutError, Modules, RecipeId};
use crate::proto::{Effect, EntityProto, Layer, ProtoId, ProtoTable, Role};
use crate::report::{
    beacon_rect, beacon_transmission, logistic_rect, supply_rect, wire_connected, zone_pair_violations, Report,
    ROBOPORT_ZONE_GAP,
};
use crate::spatial::{SpatialHash, TileCount, TileGrid};

#[derive(Clone, Debug)]
pub struct IncrementalLayout {
    protos: ProtoTable,
    layout: Layout,

    grid: TileGrid,
    occupied_tiles: u64,
    conflict_tiles: u64,
    overlap_excess: u64,

    /// Every live entity, keyed by footprint top-left.
    all: SpatialHash,
    /// Substations whose footprint lies inside the stamp.
    internal_subs: SpatialHash,
    beacons: SpatialHash,
    roboports: Vec<EntityId>,

    // Per-slot derived state.
    oob: Vec<bool>,
    power_cover: Vec<u32>,
    beacon_count: Vec<u32>,
    beacon_effect: Vec<Effect>,
    /// Transmission each beacon applied when attached (subtracted exactly on detach).
    beacon_tx: Vec<Effect>,

    out_of_bounds: u32,
    rail_entities: u32,
    rail_misaligned: u32,
    powered_entities: u32,
    unpowered: u32,
    internal_substations: u32,
    beaconed_machines: u32,
    beacon_links: u64,
    roboport_zone_violations: u32,
    /// Cached island count; `None` after the internal substation set changes.
    power_islands: Option<u32>,

    // Query padding derived from the prototype table.
    pad: i32,
    max_supply_expand: i32,
    max_beacon_distance: i32,
}

impl IncrementalLayout {
    pub fn new(protos: ProtoTable, width: i32, height: i32) -> Self {
        let mut max_supply_expand = 0;
        let mut max_beacon_distance = 0;
        for p in &protos.entities {
            match p.role {
                Role::Substation { supply_expand, .. } => max_supply_expand = max_supply_expand.max(supply_expand),
                Role::Beacon { supply_distance, .. } => max_beacon_distance = max_beacon_distance.max(supply_distance),
                _ => {}
            }
        }
        IncrementalLayout {
            pad: protos.max_dim(),
            grid: TileGrid::new(Rect::new(-16, -16, width.max(1) + 32, height.max(1) + 32)),
            protos,
            layout: Layout::new(width, height),
            occupied_tiles: 0,
            conflict_tiles: 0,
            overlap_excess: 0,
            all: SpatialHash::default(),
            internal_subs: SpatialHash::default(),
            beacons: SpatialHash::default(),
            roboports: Vec::new(),
            oob: Vec::new(),
            power_cover: Vec::new(),
            beacon_count: Vec::new(),
            beacon_effect: Vec::new(),
            beacon_tx: Vec::new(),
            out_of_bounds: 0,
            rail_entities: 0,
            rail_misaligned: 0,
            powered_entities: 0,
            unpowered: 0,
            internal_substations: 0,
            beaconed_machines: 0,
            beacon_links: 0,
            roboport_zone_violations: 0,
            power_islands: Some(0),
            max_supply_expand,
            max_beacon_distance,
        }
    }

    /// Build from an existing IR (slot ids are preserved, nets carried over).
    pub fn from_layout(protos: ProtoTable, layout: Layout) -> Result<Self, LayoutError> {
        let mut inc = IncrementalLayout::new(protos, layout.width, layout.height);
        // Replay slots in order so ids match; dead slots are inserted then removed.
        let mut dead = Vec::new();
        for slot in 0..layout.slot_count() as EntityId {
            if layout.is_alive(slot) {
                inc.add(layout.spec(slot))?;
            } else {
                let placeholder = EntitySpec::new(0, 0, 0, 0);
                inc.add(placeholder)?;
                dead.push(slot);
            }
        }
        for slot in dead.into_iter().rev() {
            inc.remove(slot)?;
        }
        inc.layout.nets = layout.nets;
        Ok(inc)
    }

    pub fn protos(&self) -> &ProtoTable {
        &self.protos
    }
    pub fn layout(&self) -> &Layout {
        &self.layout
    }
    pub fn into_layout(self) -> Layout {
        self.layout
    }
    /// Nets are annotations with no derived state, so direct access is safe.
    pub fn nets_mut(&mut self) -> &mut Vec<crate::layout::Net> {
        &mut self.layout.nets
    }

    // ---------------------------------------------------------------- mutations

    pub fn add(&mut self, spec: EntitySpec) -> Result<EntityId, LayoutError> {
        let id = self.layout.insert(&self.protos, spec)?;
        let n = self.layout.slot_count();
        if self.oob.len() < n {
            self.oob.resize(n, false);
            self.power_cover.resize(n, 0);
            self.beacon_count.resize(n, 0);
            self.beacon_effect.resize(n, Effect::default());
            self.beacon_tx.resize(n, Effect::default());
        }
        self.attach(id);
        Ok(id)
    }

    pub fn remove(&mut self, id: EntityId) -> Result<EntitySpec, LayoutError> {
        self.layout.check(id)?;
        self.detach(id);
        self.layout.remove(id)
    }

    pub fn move_to(&mut self, id: EntityId, x: i32, y: i32) -> Result<(), LayoutError> {
        self.layout.check(id)?;
        self.detach(id);
        self.layout.set_pos(id, x, y)?;
        self.attach(id);
        Ok(())
    }

    pub fn translate(&mut self, id: EntityId, dx: i32, dy: i32) -> Result<(), LayoutError> {
        self.layout.check(id)?;
        let (x, y) = self.layout.pos(id);
        self.move_to(id, x + dx, y + dy)
    }

    /// Rotate in place, keeping the footprint's top-left tile fixed.
    pub fn rotate(&mut self, id: EntityId, dir: Direction) -> Result<(), LayoutError> {
        self.layout.check(id)?;
        let p = self.protos.get(self.layout.proto(id));
        if dir >= 16 || (!p.allows_diagonal && dir % 4 != 0) {
            return Err(LayoutError::BadDirection(dir));
        }
        self.detach(id);
        self.layout.set_dir(&self.protos, id, dir)?;
        self.attach(id);
        Ok(())
    }

    pub fn set_modules(&mut self, id: EntityId, modules: Modules) -> Result<(), LayoutError> {
        self.layout.check(id)?;
        let slots = self.protos.get(self.layout.proto(id)).module_slots as usize;
        if modules.count() > slots {
            return Err(LayoutError::TooManyModules { slots, given: modules.count() });
        }
        // Only beacons derive state from modules; machines' own modules are IR data.
        let is_beacon = self.is_beacon(id);
        if is_beacon {
            self.beacon_unlink(id);
        }
        self.layout.set_modules(&self.protos, id, modules)?;
        if is_beacon {
            self.beacon_link(id);
        }
        Ok(())
    }

    pub fn set_recipe(&mut self, id: EntityId, recipe: Option<RecipeId>) -> Result<(), LayoutError> {
        self.layout.set_recipe(id, recipe)
    }
    pub fn set_fluid(&mut self, id: EntityId, fluidbox: u8, fluid: FluidId) -> Result<(), LayoutError> {
        self.layout.set_fluid(id, fluidbox, fluid)
    }
    pub fn set_tag(&mut self, id: EntityId, tag: u32) -> Result<(), LayoutError> {
        self.layout.set_tag(id, tag)
    }

    /// Change the stamp size. O(N): containment and substation internality may flip.
    pub fn resize(&mut self, width: i32, height: i32) -> Result<(), LayoutError> {
        if width <= 0 || height <= 0 {
            return Err(LayoutError::BadSize(width, height));
        }
        let new_bounds = Rect::new(0, 0, width, height);
        let ids: Vec<EntityId> = self.layout.ids().collect();
        // Substations leaving the stamp stop powering anything.
        for &id in &ids {
            if self.is_substation(id) && !self.oob[id as usize] && !new_bounds.contains_rect(&self.rect(id)) {
                self.sub_unlink(id);
            }
        }
        self.layout.width = width;
        self.layout.height = height;
        for &id in &ids {
            let was = self.oob[id as usize];
            let now = !new_bounds.contains_rect(&self.rect(id));
            if was != now {
                self.oob[id as usize] = now;
                if now {
                    self.out_of_bounds += 1;
                } else {
                    self.out_of_bounds -= 1;
                    if self.is_substation(id) {
                        self.sub_link(id);
                    }
                }
            }
        }
        self.roboport_zone_violations = 0;
        for (i, &a) in self.roboports.iter().enumerate() {
            let za = self.zone(a);
            for &b in &self.roboports[i..] {
                let zb = self.zone(b);
                let v = zone_pair_violations(&za, &zb, width, height, ROBOPORT_ZONE_GAP);
                self.roboport_zone_violations += if a == b { v } else { v + zone_pair_violations(&zb, &za, width, height, ROBOPORT_ZONE_GAP) };
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ queries

    pub fn width(&self) -> i32 {
        self.layout.width
    }
    pub fn height(&self) -> i32 {
        self.layout.height
    }
    pub fn tile(&self, x: i32, y: i32) -> TileCount {
        self.grid.get(x, y)
    }
    pub fn occupied_tiles(&self) -> u64 {
        self.occupied_tiles
    }
    pub fn conflict_tiles(&self) -> u64 {
        self.conflict_tiles
    }
    pub fn overlap_excess(&self) -> u64 {
        self.overlap_excess
    }
    pub fn out_of_bounds(&self) -> u32 {
        self.out_of_bounds
    }
    pub fn unpowered(&self) -> u32 {
        self.unpowered
    }
    pub fn power_cover(&self, id: EntityId) -> u32 {
        self.power_cover[id as usize]
    }
    pub fn beacon_count(&self, id: EntityId) -> u32 {
        self.beacon_count[id as usize]
    }
    /// Raw summed beacon transmission (millionths); see [`crate::report::received_beacon_effect`].
    pub fn beacon_effect(&self, id: EntityId) -> Effect {
        self.beacon_effect[id as usize]
    }
    pub fn roboport_zone_violations(&self) -> u32 {
        self.roboport_zone_violations
    }

    /// Would an entity placed here overlap anything (or leave the stamp)? O(area).
    pub fn placement_conflicts(&self, proto: ProtoId, x: i32, y: i32, dir: Direction) -> bool {
        let p = self.protos.get(proto);
        let r = p.footprint(x, y, dir);
        if !self.layout.bounds().contains_rect(&r) {
            return true;
        }
        match p.layer {
            Layer::None => false,
            Layer::Object => r.tiles().any(|(tx, ty)| self.grid.get(tx, ty).occupied()),
            Layer::Rail => r.tiles().any(|(tx, ty)| self.grid.get(tx, ty).object > 0),
        }
    }

    /// Visit live entities whose footprint intersects `r`.
    pub fn entities_in(&self, r: &Rect, mut f: impl FnMut(EntityId)) {
        self.all.candidates(r, self.pad, |e| {
            if self.rect(e).intersects(r) {
                f(e)
            }
        });
    }

    /// Number of connected internal substation networks (wire reach). Cached.
    pub fn power_islands(&mut self) -> u32 {
        if let Some(n) = self.power_islands {
            return n;
        }
        let subs: Vec<EntityId> =
            self.layout.ids().filter(|&id| self.is_substation(id) && !self.oob[id as usize]).collect();
        let mut seen = vec![false; self.layout.slot_count()];
        let mut islands = 0;
        let mut stack = Vec::new();
        for &s in &subs {
            if seen[s as usize] {
                continue;
            }
            islands += 1;
            seen[s as usize] = true;
            stack.push(s);
            while let Some(a) = stack.pop() {
                let (pa, ra) = (self.protos.get(self.layout.proto(a)), self.rect(a));
                let reach = match pa.role {
                    Role::Substation { wire_reach, .. } => wire_reach,
                    _ => 0,
                };
                self.internal_subs.candidates(&ra.expand(reach + 1), self.pad, |b| {
                    if !seen[b as usize] && wire_connected(pa, ra, self.rect(b)) {
                        seen[b as usize] = true;
                        stack.push(b);
                    }
                });
            }
        }
        self.power_islands = Some(islands);
        islands
    }

    pub fn report(&mut self) -> Report {
        let islands = self.power_islands();
        let n = self.layout.slot_count();
        let alive = |i: usize| self.layout.is_alive(i as EntityId);
        Report {
            width: self.layout.width,
            height: self.layout.height,
            entities: self.layout.len() as u32,
            occupied_tiles: self.occupied_tiles,
            conflict_tiles: self.conflict_tiles,
            overlap_excess: self.overlap_excess,
            out_of_bounds: self.out_of_bounds,
            rail_entities: self.rail_entities,
            rail_misaligned: self.rail_misaligned,
            powered_entities: self.powered_entities,
            unpowered: self.unpowered,
            internal_substations: self.internal_substations,
            power_islands: islands,
            roboport_zone_violations: self.roboport_zone_violations,
            beaconed_machines: self.beaconed_machines,
            beacon_links: self.beacon_links,
            power_cover: (0..n).map(|i| if alive(i) { self.power_cover[i] } else { 0 }).collect(),
            beacon_count: (0..n).map(|i| if alive(i) { self.beacon_count[i] } else { 0 }).collect(),
            beacon_effect: (0..n).map(|i| if alive(i) { self.beacon_effect[i] } else { Effect::default() }).collect(),
        }
    }

    pub fn is_valid(&mut self) -> bool {
        self.report().is_valid()
    }

    // ---------------------------------------------------------------- internals

    #[inline]
    fn proto_of(&self, id: EntityId) -> &EntityProto {
        self.protos.get(self.layout.proto(id))
    }
    #[inline]
    fn rect(&self, id: EntityId) -> Rect {
        self.layout.rect(&self.protos, id)
    }
    fn is_substation(&self, id: EntityId) -> bool {
        matches!(self.proto_of(id).role, Role::Substation { .. })
    }
    fn is_beacon(&self, id: EntityId) -> bool {
        matches!(self.proto_of(id).role, Role::Beacon { .. })
    }
    fn zone(&self, id: EntityId) -> Rect {
        logistic_rect(self.proto_of(id), self.rect(id)).expect("roboport")
    }

    fn attach(&mut self, id: EntityId) {
        let i = id as usize;
        let p = self.proto_of(id).clone_header();
        let r = self.rect(id);
        let (x, y) = self.layout.pos(id);
        self.all.insert(id, x, y);
        self.occupy(&r, p.layer, true);

        let oob = !self.layout.bounds().contains_rect(&r);
        self.oob[i] = oob;
        self.out_of_bounds += oob as u32;
        if p.grid == 2 {
            self.rail_entities += 1;
            self.rail_misaligned += (x.rem_euclid(2) != 0 || y.rem_euclid(2) != 0) as u32;
        }

        if p.powered {
            self.powered_entities += 1;
            let mut cover = 0;
            let q = r.expand(self.max_supply_expand);
            self.internal_subs.candidates(&q, self.pad, |s| {
                let sp = self.protos.get(self.layout.proto(s));
                if supply_rect(sp, self.layout.rect(&self.protos, s)).is_some_and(|sr| sr.intersects(&r)) {
                    cover += 1;
                }
            });
            self.power_cover[i] = cover;
            self.unpowered += (cover == 0) as u32;
        }
        if matches!(p.role, Role::Substation { .. }) && !oob {
            self.sub_link(id);
        }

        if p.role == Role::Machine {
            let mut count = 0;
            let mut eff = Effect::default();
            let q = r.expand(self.max_beacon_distance);
            self.beacons.candidates(&q, self.pad, |b| {
                let bp = self.protos.get(self.layout.proto(b));
                if beacon_rect(bp, self.layout.rect(&self.protos, b)).is_some_and(|br| br.intersects(&r)) {
                    count += 1;
                    eff.add(&self.beacon_tx[b as usize]);
                }
            });
            self.beacon_count[i] = count;
            self.beacon_effect[i] = eff;
            self.beacon_links += count as u64;
            self.beaconed_machines += (count > 0) as u32;
        }
        if matches!(p.role, Role::Beacon { .. }) {
            self.beacon_link(id);
        }

        if matches!(p.role, Role::Roboport { .. }) {
            self.roboports.push(id);
            self.roboport_zone_violations += self.roboport_delta(id);
        }
    }

    fn detach(&mut self, id: EntityId) {
        let i = id as usize;
        let p = self.proto_of(id).clone_header();
        let r = self.rect(id);
        let (x, y) = self.layout.pos(id);

        if matches!(p.role, Role::Roboport { .. }) {
            self.roboport_zone_violations -= self.roboport_delta(id);
            let k = self.roboports.iter().position(|&e| e == id).expect("roboport tracked");
            self.roboports.swap_remove(k);
        }
        if matches!(p.role, Role::Beacon { .. }) {
            self.beacon_unlink(id);
        }
        if p.role == Role::Machine {
            let count = self.beacon_count[i];
            self.beacon_links -= count as u64;
            self.beaconed_machines -= (count > 0) as u32;
            self.beacon_count[i] = 0;
            self.beacon_effect[i] = Effect::default();
        }
        if matches!(p.role, Role::Substation { .. }) && !self.oob[i] {
            self.sub_unlink(id);
        }
        if p.powered {
            self.powered_entities -= 1;
            self.unpowered -= (self.power_cover[i] == 0) as u32;
            self.power_cover[i] = 0;
        }
        if p.grid == 2 {
            self.rail_entities -= 1;
            self.rail_misaligned -= (x.rem_euclid(2) != 0 || y.rem_euclid(2) != 0) as u32;
        }
        self.out_of_bounds -= self.oob[i] as u32;
        self.oob[i] = false;
        self.occupy(&r, p.layer, false);
        self.all.remove(id, x, y);
    }

    /// Add or remove one footprint from the tile grid, diffing aggregate counters.
    fn occupy(&mut self, r: &Rect, layer: Layer, add: bool) {
        if layer == Layer::None {
            return;
        }
        let (mut occ, mut conf, mut excess) = (0i64, 0i64, 0i64);
        self.grid.update(r, |c| {
            let before = *c;
            match (layer, add) {
                (Layer::Object, true) => c.object += 1,
                (Layer::Object, false) => c.object -= 1,
                (Layer::Rail, true) => c.rail += 1,
                (Layer::Rail, false) => c.rail -= 1,
                (Layer::None, _) => {}
            }
            occ += c.occupied() as i64 - before.occupied() as i64;
            conf += c.conflict() as i64 - before.conflict() as i64;
            excess += tile_excess(*c) as i64 - tile_excess(before) as i64;
        });
        self.occupied_tiles = (self.occupied_tiles as i64 + occ) as u64;
        self.conflict_tiles = (self.conflict_tiles as i64 + conf) as u64;
        self.overlap_excess = (self.overlap_excess as i64 + excess) as u64;
    }

    /// Start powering: substation becomes internal at its current position.
    fn sub_link(&mut self, id: EntityId) {
        self.sub_apply(id, true);
        let (x, y) = self.layout.pos(id);
        self.internal_subs.insert(id, x, y);
        self.internal_substations += 1;
        self.power_islands = None;
    }

    fn sub_unlink(&mut self, id: EntityId) {
        self.sub_apply(id, false);
        let (x, y) = self.layout.pos(id);
        self.internal_subs.remove(id, x, y);
        self.internal_substations -= 1;
        self.power_islands = None;
    }

    fn sub_apply(&mut self, id: EntityId, add: bool) {
        let sr = supply_rect(self.proto_of(id), self.rect(id)).expect("substation");
        let mut hits = Vec::new();
        self.entities_in(&sr, |e| {
            if self.proto_of(e).powered {
                hits.push(e)
            }
        });
        for e in hits {
            let c = &mut self.power_cover[e as usize];
            if add {
                *c += 1;
                if *c == 1 {
                    self.unpowered -= 1;
                }
            } else {
                *c -= 1;
                if *c == 0 {
                    self.unpowered += 1;
                }
            }
        }
    }

    fn beacon_link(&mut self, id: EntityId) {
        let tx = {
            let p = self.proto_of(id);
            beacon_transmission(p, self.layout.modules(id).iter(), &self.protos.modules)
        };
        self.beacon_tx[id as usize] = tx;
        self.beacon_apply(id, true);
        let (x, y) = self.layout.pos(id);
        self.beacons.insert(id, x, y);
    }

    fn beacon_unlink(&mut self, id: EntityId) {
        self.beacon_apply(id, false);
        self.beacon_tx[id as usize] = Effect::default();
        let (x, y) = self.layout.pos(id);
        self.beacons.remove(id, x, y);
    }

    fn beacon_apply(&mut self, id: EntityId, add: bool) {
        let br = beacon_rect(self.proto_of(id), self.rect(id)).expect("beacon");
        let tx = self.beacon_tx[id as usize];
        let mut hits = Vec::new();
        self.entities_in(&br, |e| {
            if self.proto_of(e).role == Role::Machine {
                hits.push(e)
            }
        });
        for e in hits {
            let i = e as usize;
            if add {
                self.beacon_count[i] += 1;
                self.beacon_effect[i].add(&tx);
                self.beacon_links += 1;
                self.beaconed_machines += (self.beacon_count[i] == 1) as u32;
            } else {
                self.beacon_count[i] -= 1;
                self.beacon_effect[i].sub(&tx);
                self.beacon_links -= 1;
                self.beaconed_machines -= (self.beacon_count[i] == 0) as u32;
            }
        }
    }

    /// Violations contributed by roboport `id` against itself and every other
    /// tracked roboport (both orderings). O(roboports).
    fn roboport_delta(&self, id: EntityId) -> u32 {
        let (w, h) = (self.layout.width, self.layout.height);
        let za = self.zone(id);
        let mut v = zone_pair_violations(&za, &za, w, h, ROBOPORT_ZONE_GAP);
        for &b in &self.roboports {
            if b != id {
                let zb = self.zone(b);
                v += zone_pair_violations(&za, &zb, w, h, ROBOPORT_ZONE_GAP)
                    + zone_pair_violations(&zb, &za, w, h, ROBOPORT_ZONE_GAP);
            }
        }
        v
    }
}

/// Extra layers stacked on a tile beyond the first.
#[inline]
pub(crate) fn tile_excess(c: TileCount) -> u32 {
    if c.object == 0 {
        0
    } else {
        c.object_excess() + (c.rail > 0) as u32
    }
}

/// The handful of prototype fields `attach`/`detach` need, copied so the borrow
/// of `self.protos` ends before mutation.
#[derive(Clone, Copy)]
struct Header {
    layer: Layer,
    role: Role,
    powered: bool,
    grid: u8,
}

impl EntityProto {
    fn clone_header(&self) -> Header {
        Header { layer: self.layer, role: self.role, powered: self.powered, grid: self.grid }
    }
}
