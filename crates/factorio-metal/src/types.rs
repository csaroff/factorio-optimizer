//! Packed, GPU-ready layout data shared by the Metal kernel and the CPU
//! reference.
//!
//! Everything here is `#[repr(C)]` + [`bytemuck::Pod`] so a slice of these
//! structs can be handed to Metal as-is (unified memory, zero copy) and read
//! back by [`crate::cpu_ref`] from the exact same bytes. The field order is
//! mirrored by the struct declarations at the top of `shaders/eval_batch.metal`
//! and the constants below are injected into that shader as a generated prelude
//! (see `src/shader.rs`), so the two sides cannot silently drift.
//!
//! ## Coordinate system
//!
//! The layout is a `width x height` rectangle of tiles. An entity placed at
//! `(x, y)` with footprint `(w, h)` occupies the inclusive rectangle
//! `[x .. x + w - 1] x [y .. y + h - 1]`. Entity coordinates are unsigned and
//! may legally stick out of the candidate rectangle: the stampability checks
//! treat that as a bad layout, but the score still has to be well defined.

use bytemuck::{Pod, Zeroable};

/// Machine slots per candidate. Machines are the entities that receive beacon
/// effects and consume power.
pub const MAX_MACHINES: usize = 1024;
/// Beacon slots per candidate.
pub const MAX_BEACONS: usize = 1024;
/// Substation slots per candidate.
pub const MAX_SUBSTATIONS: usize = 128;
/// Roboport slots per candidate.
pub const MAX_ROBOPORTS: usize = 64;
/// Total flattened entity slots per candidate (machines, then beacons, then
/// substations, then roboports).
pub const MAX_ENTITIES: usize = MAX_MACHINES + MAX_BEACONS + MAX_SUBSTATIONS + MAX_ROBOPORTS;

/// Widest candidate the tile bitset in the kernel can address.
pub const MAX_WIDTH: u32 = 256;
/// Tallest candidate the tile bitset in the kernel can address.
pub const MAX_HEIGHT: u32 = 256;
/// 32-bit words per tile row of the occupancy bitset.
pub const BITSET_ROW_WORDS: usize = (MAX_WIDTH as usize).div_ceil(32);

/// Threads cooperating on one candidate (one threadgroup per candidate, four
/// 32-wide SIMD groups).
pub const THREADS_PER_CANDIDATE: usize = 128;

/// Largest footprint edge of any entity the kernel knows (the 5x5 refinery).
pub const MAX_FOOTPRINT: i32 = 5;
/// The kernel buckets entities by their top-left tile into square bins of
/// `1 << BIN_SHIFT` tiles. Every interaction (overlap, beacon supply,
/// substation supply) reaches at most one bin away, so a 3x3 bin neighbourhood
/// finds every partner exactly.
pub const BIN_SHIFT: u32 = 4;
/// Bin edge in tiles.
pub const BIN_SIZE: i32 = 1 << BIN_SHIFT;
/// Bins per axis: one per 16 tiles of the stamp plus an overflow bin. Anchors
/// beyond the stamp are clamped into the overflow bin, which stays exact:
/// a clamped anchor is `>= MAX_WIDTH`, more than a bin away from anything two
/// bins further in.
pub const BINS_PER_AXIS: usize = (MAX_WIDTH as usize >> BIN_SHIFT) + 1;
/// Total bins per candidate.
pub const BIN_COUNT: usize = BINS_PER_AXIS * BINS_PER_AXIS;
/// Tile rows per occupancy band: the kernel counts occupancy one band at a
/// time so the threadgroup bitset stays at `BAND_ROWS * BITSET_ROW_WORDS`
/// words regardless of the stamp height.
pub const BAND_ROWS: u32 = 64;
/// 32-bit words of the per-band threadgroup occupancy bitset.
pub const BAND_WORDS: usize = BAND_ROWS as usize * BITSET_ROW_WORDS;
/// SIMD groups per threadgroup (Apple GPUs run 32-wide SIMD groups).
pub const SIMD_GROUPS: usize = THREADS_PER_CANDIDATE / 32;

/// 32-bit words of the per-candidate "powered" bitset (one bit per entity
/// index), which gates machine output and beacon transmission.
pub const POWERED_WORDS: usize = MAX_ENTITIES.div_ceil(32);

/// Static threadgroup memory of `eval_batch`, mirrored from the
/// `threadgroup` declarations in the shader (bin table, lane bins, band
/// bitset, powered bitset, SIMD-group partials). The pipeline reports the real
/// number; the tests check both against the 32 KB Apple limit.
pub const THREADGROUP_BYTES: usize = BIN_COUNT * 4
    + THREADS_PER_CANDIDATE * 2
    + BAND_WORDS * 4
    + POWERED_WORDS * 4
    + SIMD_GROUPS * 5 * 4
    + SIMD_GROUPS * 2 * 4;
const _: () = assert!(THREADGROUP_BYTES <= 8 * 1024);
const _: () = assert!(BAND_ROWS % BIN_SIZE as u32 == 0 && THREADS_PER_CANDIDATE % 32 == 0);

/// Beacon footprint edge (standard 3x3 beacon).
pub const BEACON_SIZE: i32 = 3;
/// Beacon supply box grows the 3x3 footprint by this much: 9x9 total.
pub const BEACON_SUPPLY_MARGIN: i32 = 3;
/// Substation footprint edge (2x2).
pub const SUBSTATION_SIZE: i32 = 2;
/// Substation supply box grows the 2x2 footprint by this much: 18x18 total.
pub const SUBSTATION_SUPPLY_MARGIN: i32 = 8;
/// Roboport footprint edge (4x4).
pub const ROBOPORT_SIZE: i32 = 4;
/// Logistic zone grows the 4x4 footprint by this much: 50x50 total.
pub const ROBOPORT_LOGISTIC_MARGIN: i32 = 23;
/// Required empty-tile gap between logistic zones of adjacent stamps.
pub const MIN_LOGISTIC_GAP_TILES: i32 = 1;

/// Beacon `distribution_effectivity` in Factorio 2.x.
pub const BEACON_EFFECTIVITY: f32 = 1.5;
/// Floor of the power consumption multiplier (a machine can never draw less
/// than 20% of its base power).
pub const MIN_POWER_FACTOR: f32 = 0.20;
/// Floor of the crafting speed multiplier (Factorio clamps speed at -80%).
pub const MIN_SPEED_FACTOR: f32 = 0.20;
/// Draw of one powered beacon, kW (`factorio_eval::beacon::BEACON_ENERGY_WATTS`).
pub const BEACON_POWER_KW: f32 = 480.0;
/// Base draw of one powered roboport, kW
/// (`factorio_eval::logistics::ROBOPORT_BASE_POWER_W`); robot charging is not
/// modelled by the batch evaluator.
pub const ROBOPORT_POWER_KW: f32 = 50.0;

// The margins above are the documented box sizes reduced to a growth radius;
// these assertions keep the two descriptions honest.
const _: () = assert!(BEACON_SIZE + 2 * BEACON_SUPPLY_MARGIN == 9);
const _: () = assert!(SUBSTATION_SIZE + 2 * SUBSTATION_SUPPLY_MARGIN == 18);
const _: () = assert!(ROBOPORT_SIZE + 2 * ROBOPORT_LOGISTIC_MARGIN == 50);

// Bin exactness: two entities interact only when their anchors are at most
// `MAX_FOOTPRINT - 1 + margin` tiles apart; that must fit in one bin so the
// 3x3 neighbourhood is enough. The substation margin is the widest reach.
const _: () = assert!(MAX_FOOTPRINT - 1 + SUBSTATION_SUPPLY_MARGIN <= BIN_SIZE);
const _: () = assert!(MAX_FOOTPRINT - 1 + BEACON_SUPPLY_MARGIN <= BIN_SIZE);
const _: () = assert!(ROBOPORT_SIZE <= MAX_FOOTPRINT && BEACON_SIZE <= MAX_FOOTPRINT);
const _: () = assert!(MAX_WIDTH == MAX_HEIGHT && MAX_WIDTH % BIN_SIZE as u32 == 0);
// Entity indices are packed into 16 bits of the kernel's sorted entries.
const _: () = assert!(MAX_ENTITIES < (1 << 16));

/// Machine kinds the evaluator understands.
///
/// The discriminant is part of the GPU contract (`FOPT_KIND_*` in the shader
/// prelude), so the values must stay stable.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntityKind {
    AssemblingMachine3 = 0,
    ElectricFurnace = 1,
    ChemicalPlant = 2,
    OilRefinery = 3,
    Lab = 4,
    Centrifuge = 5,
}

/// Discriminant of [`EntityKind::OilRefinery`], mirrored into the shader.
pub const KIND_OIL_REFINERY: u16 = EntityKind::OilRefinery as u16;

impl EntityKind {
    /// Footprint `(width, height)` in tiles.
    pub const fn footprint(self) -> (u16, u16) {
        match self {
            EntityKind::OilRefinery => (5, 5),
            EntityKind::AssemblingMachine3
            | EntityKind::ElectricFurnace
            | EntityKind::ChemicalPlant
            | EntityKind::Lab
            | EntityKind::Centrifuge => (3, 3),
        }
    }

    /// Decodes a raw discriminant; unknown values fall back to the 3x3 default
    /// so a corrupted buffer can never read out of bounds.
    pub const fn from_raw(raw: u16) -> Self {
        match raw {
            1 => EntityKind::ElectricFurnace,
            2 => EntityKind::ChemicalPlant,
            3 => EntityKind::OilRefinery,
            4 => EntityKind::Lab,
            5 => EntityKind::Centrifuge,
            _ => EntityKind::AssemblingMachine3,
        }
    }
}

/// A tile-aligned rectangle, inclusive on both ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    /// Rectangle covering `w x h` tiles with `(x, y)` as the top-left tile.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x0: x, y0: y, x1: x + w - 1, y1: y + h - 1 }
    }

    /// True when the two rectangles share at least one tile.
    pub const fn overlaps(self, other: Rect) -> bool {
        self.x0 <= other.x1 && other.x0 <= self.x1 && self.y0 <= other.y1 && other.y0 <= self.y1
    }

    /// Grows the rectangle by `by` tiles on every side.
    pub const fn grown(self, by: i32) -> Rect {
        Rect { x0: self.x0 - by, y0: self.y0 - by, x1: self.x1 + by, y1: self.y1 + by }
    }

    /// True when `self` fully contains `other`.
    pub const fn contains(self, other: Rect) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && self.x1 >= other.x1 && self.y1 >= other.y1
    }

    /// Intersection with `[0, 0, width - 1, height - 1]`, or `None` if empty.
    pub const fn clipped(self, width: i32, height: i32) -> Option<Rect> {
        let x0 = if self.x0 > 0 { self.x0 } else { 0 };
        let y0 = if self.y0 > 0 { self.y0 } else { 0 };
        let x1 = if self.x1 < width - 1 { self.x1 } else { width - 1 };
        let y1 = if self.y1 < height - 1 { self.y1 } else { height - 1 };
        if x0 > x1 || y0 > y1 {
            None
        } else {
            Some(Rect { x0, y0, x1, y1 })
        }
    }

    /// Number of tiles in the rectangle (empty when inverted).
    pub const fn area(self) -> u32 {
        if self.x1 < self.x0 || self.y1 < self.y0 {
            0
        } else {
            ((self.x1 - self.x0 + 1) * (self.y1 - self.y0 + 1)) as u32
        }
    }
}

/// Per-candidate header: dimensions, entity counts and where the candidate's
/// entities start in each (compact, unpadded) batch array.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct CandidateHeader {
    pub width: u32,
    pub height: u32,
    pub machine_count: u32,
    pub beacon_count: u32,
    pub substation_count: u32,
    pub roboport_count: u32,
    /// First index of this candidate in [`CandidateBatch::entities`].
    pub machine_offset: u32,
    /// First index of this candidate in [`CandidateBatch::beacons`].
    pub beacon_offset: u32,
    /// First index of this candidate in [`CandidateBatch::substations`].
    pub substation_offset: u32,
    /// First index of this candidate in [`CandidateBatch::roboports`].
    pub roboport_offset: u32,
    /// First slot of this candidate in the kernel's per-entity scratch buffer
    /// (sum of the entity counts of all earlier candidates).
    pub entity_offset: u32,
    pub pad0: u32,
}

impl CandidateHeader {
    /// Total live entities (machines + beacons + substations + roboports).
    pub const fn entity_count(&self) -> u32 {
        self.machine_count + self.beacon_count + self.substation_count + self.roboport_count
    }

    /// Area of the stamp rectangle in tiles.
    pub const fn area_tiles(&self) -> u32 {
        self.width * self.height
    }
}

/// A machine: a beacon receiver and power consumer.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct PackedEntity {
    pub x: u16,
    pub y: u16,
    pub kind: u16,
    pub pad0: u16,
    /// Crafting speed before beacons (see [`Self::own_speed_bonus`] for how
    /// own speed modules may be expressed instead).
    pub base_speed: f32,
    /// Productivity including the machine's own productivity modules.
    pub base_prod: f32,
    /// Active power draw at 100% consumption, including own modules.
    pub base_power_kw: f32,
    /// Always-on drain added after the consumption multiplier.
    pub idle_drain_kw: f32,
    /// Consumption bonus of the machine's own modules, added to the beacon
    /// bonus before the 20% floor is applied.
    pub consumption_bonus: f32,
    /// Speed bonus of the machine's own modules, added to the beacon speed
    /// bonus (Factorio sums all speed effects): the speed multiplier is
    /// `1 + own_speed_bonus + beacon speed`. Callers that prefer to fold their
    /// modules into `base_speed` leave this at zero.
    pub own_speed_bonus: f32,
    pub pad1: [u32; 2],
}

impl Default for PackedEntity {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            kind: EntityKind::AssemblingMachine3 as u16,
            pad0: 0,
            base_speed: 1.25,
            base_prod: 0.0,
            base_power_kw: 375.0,
            idle_drain_kw: 12.5,
            consumption_bonus: 0.0,
            own_speed_bonus: 0.0,
            pad1: [0; 2],
        }
    }
}

impl PackedEntity {
    pub fn new(kind: EntityKind, x: u16, y: u16, stats: MachineStats) -> Self {
        Self {
            x,
            y,
            kind: kind as u16,
            pad0: 0,
            base_speed: stats.base_speed,
            base_prod: stats.base_prod,
            base_power_kw: stats.base_power_kw,
            idle_drain_kw: stats.idle_drain_kw,
            consumption_bonus: stats.consumption_bonus,
            own_speed_bonus: stats.own_speed_bonus,
            pad1: [0; 2],
        }
    }

    /// Footprint rectangle of this machine.
    pub fn rect(&self) -> Rect {
        let (w, h) = EntityKind::from_raw(self.kind).footprint();
        Rect::new(self.x as i32, self.y as i32, w as i32, h as i32)
    }

    /// Machine stats of this entity.
    pub fn stats(&self) -> MachineStats {
        MachineStats {
            base_speed: self.base_speed,
            base_prod: self.base_prod,
            base_power_kw: self.base_power_kw,
            idle_drain_kw: self.idle_drain_kw,
            consumption_bonus: self.consumption_bonus,
            own_speed_bonus: self.own_speed_bonus,
        }
    }
}

/// Machine stats as they come out of the prototype catalog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MachineStats {
    pub base_speed: f32,
    pub base_prod: f32,
    pub base_power_kw: f32,
    pub idle_drain_kw: f32,
    pub consumption_bonus: f32,
    /// See [`PackedEntity::own_speed_bonus`].
    pub own_speed_bonus: f32,
}

impl Default for MachineStats {
    fn default() -> Self {
        PackedEntity::default().stats()
    }
}

impl MachineStats {
    pub const fn new(
        base_speed: f32,
        base_prod: f32,
        base_power_kw: f32,
        idle_drain_kw: f32,
        consumption_bonus: f32,
    ) -> Self {
        Self { base_speed, base_prod, base_power_kw, idle_drain_kw, consumption_bonus, own_speed_bonus: 0.0 }
    }

    /// Sets the own-module speed bonus that is summed with the beacon bonus.
    pub const fn with_own_speed_bonus(mut self, own_speed_bonus: f32) -> Self {
        self.own_speed_bonus = own_speed_bonus;
        self
    }
}

/// A beacon with the summed module bonuses it projects.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct PackedBeacon {
    pub x: u16,
    pub y: u16,
    pub pad0: u32,
    pub speed_bonus: f32,
    pub prod_bonus: f32,
    pub consumption_bonus: f32,
    pub pad1: u32,
}

impl Default for PackedBeacon {
    fn default() -> Self {
        // Two speed-module-2s: the most common beacon fill.
        Self { x: 0, y: 0, pad0: 0, speed_bonus: 0.6, prod_bonus: 0.0, consumption_bonus: 1.2, pad1: 0 }
    }
}

impl PackedBeacon {
    pub fn new(x: u16, y: u16, bonuses: BeaconBonuses) -> Self {
        Self {
            x,
            y,
            pad0: 0,
            speed_bonus: bonuses.speed,
            prod_bonus: bonuses.prod,
            consumption_bonus: bonuses.consumption,
            pad1: 0,
        }
    }

    /// Beacon footprint rectangle.
    pub fn rect(&self) -> Rect {
        Rect::new(self.x as i32, self.y as i32, BEACON_SIZE, BEACON_SIZE)
    }

    /// 9x9 supply area (touching any tile of a machine applies the effect).
    pub fn supply_rect(&self) -> Rect {
        self.rect().grown(BEACON_SUPPLY_MARGIN)
    }

    /// Module bonuses of this beacon.
    pub fn bonuses(&self) -> BeaconBonuses {
        BeaconBonuses {
            speed: self.speed_bonus,
            prod: self.prod_bonus,
            consumption: self.consumption_bonus,
        }
    }
}

/// Summed module effects a beacon projects onto its neighbours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BeaconBonuses {
    pub speed: f32,
    pub prod: f32,
    pub consumption: f32,
}

impl Default for BeaconBonuses {
    fn default() -> Self {
        PackedBeacon::default().bonuses()
    }
}

impl BeaconBonuses {
    pub const fn new(speed: f32, prod: f32, consumption: f32) -> Self {
        Self { speed, prod, consumption }
    }
}

/// A 2x2 substation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct PackedSubstation {
    pub x: u16,
    pub y: u16,
    pub pad0: u32,
}

impl PackedSubstation {
    pub fn new(x: u16, y: u16) -> Self {
        Self { x, y, pad0: 0 }
    }

    pub fn rect(&self) -> Rect {
        Rect::new(self.x as i32, self.y as i32, SUBSTATION_SIZE, SUBSTATION_SIZE)
    }

    /// 18x18 supply area centered on the 2x2 footprint.
    pub fn supply_rect(&self) -> Rect {
        self.rect().grown(SUBSTATION_SUPPLY_MARGIN)
    }
}

/// A 4x4 roboport.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct PackedRoboport {
    pub x: u16,
    pub y: u16,
    pub pad0: u32,
}

impl PackedRoboport {
    pub fn new(x: u16, y: u16) -> Self {
        Self { x, y, pad0: 0 }
    }

    pub fn rect(&self) -> Rect {
        Rect::new(self.x as i32, self.y as i32, ROBOPORT_SIZE, ROBOPORT_SIZE)
    }

    /// 50x50 orange logistic zone centered on the 4x4 footprint.
    pub fn logistic_rect(&self) -> Rect {
        self.rect().grown(ROBOPORT_LOGISTIC_MARGIN)
    }
}

/// Everything the kernel writes back for one candidate.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GpuScore {
    /// Unordered entity pairs whose footprints share a tile.
    pub collision_pairs: u32,
    /// Power-consuming entities not covered by an internal substation.
    pub unpowered_count: u32,
    /// Tiling shifts at which two logistic zones come too close, counted like
    /// `factorio_layout::Report::roboport_zone_violations`: every roboport
    /// pair against the 8 neighbouring stamp copies, each roboport against 4
    /// of its own copies. Zones of one stamp may overlap (one bot network).
    pub roboport_violations: u32,
    /// Sum over machines of the number of beacons whose supply box reaches
    /// them, powered or not (the layout engine's `beacon_links`).
    pub total_beacon_links: u32,
    /// Tiles of the stamp covered by at least one entity.
    pub occupied_tiles: u32,
    /// `width * height`.
    pub area_tiles: u32,
    /// Full-duty power upper bound in kW: every powered machine at 100%
    /// activity (consumption-scaled active power plus drain), every powered
    /// beacon at 480 kW and every powered roboport at its 50 kW base draw.
    /// Unpowered entities draw nothing; robot charging is not included.
    pub total_power_kw: f32,
    /// Sum of `speed * (1 + productivity)` over powered machines, counting
    /// only powered beacons.
    pub total_weighted_speed: f32,
}

/// One candidate layout in host-friendly (unpadded) form.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CandidateLayout {
    pub width: u32,
    pub height: u32,
    pub machines: Vec<PackedEntity>,
    pub beacons: Vec<PackedBeacon>,
    pub substations: Vec<PackedSubstation>,
    pub roboports: Vec<PackedRoboport>,
}

impl CandidateLayout {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, ..Self::default() }
    }

    pub fn push_machine(&mut self, machine: PackedEntity) -> &mut Self {
        self.machines.push(machine);
        self
    }

    pub fn push_beacon(&mut self, beacon: PackedBeacon) -> &mut Self {
        self.beacons.push(beacon);
        self
    }

    pub fn push_substation(&mut self, substation: PackedSubstation) -> &mut Self {
        self.substations.push(substation);
        self
    }

    pub fn push_roboport(&mut self, roboport: PackedRoboport) -> &mut Self {
        self.roboports.push(roboport);
        self
    }

    /// Checks the kernel's fixed capacities and the addressable bounds.
    pub fn validate(&self) -> crate::Result<()> {
        use crate::Error;
        let counts = [
            ("machines", self.machines.len(), MAX_MACHINES),
            ("beacons", self.beacons.len(), MAX_BEACONS),
            ("substations", self.substations.len(), MAX_SUBSTATIONS),
            ("roboports", self.roboports.len(), MAX_ROBOPORTS),
        ];
        for (what, got, max) in counts {
            if got > max {
                return Err(Error::Capacity { what, got, max });
            }
        }
        if self.width > MAX_WIDTH || self.height > MAX_HEIGHT {
            return Err(Error::Bounds {
                width: self.width,
                height: self.height,
                max: MAX_WIDTH.max(MAX_HEIGHT),
            });
        }
        Ok(())
    }

    /// Total live entities.
    pub fn entity_count(&self) -> usize {
        self.machines.len() + self.beacons.len() + self.substations.len() + self.roboports.len()
    }
}

/// A batch of candidates flattened into the exact buffers the kernel reads.
///
/// Entities are stored compactly (no padding slots): each candidate's
/// machines, beacons, substations and roboports are contiguous runs located by
/// the offsets in its [`CandidateHeader`]. A 300-entity stamp therefore costs
/// 300 entities of upload, not the 2240-slot worst case.
#[derive(Clone, Debug, Default)]
pub struct CandidateBatch {
    pub candidates: Vec<CandidateHeader>,
    pub entities: Vec<PackedEntity>,
    pub beacons: Vec<PackedBeacon>,
    pub substations: Vec<PackedSubstation>,
    pub roboports: Vec<PackedRoboport>,
    /// Sum of every candidate's entity count (size of the kernel scratch).
    pub total_entities: usize,
}

impl CandidateBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Flattens layouts into a batch, validating each one.
    pub fn from_layouts(layouts: &[CandidateLayout]) -> crate::Result<Self> {
        let mut batch = Self::new();
        for layout in layouts {
            batch.push(layout)?;
        }
        Ok(batch)
    }

    /// Appends one layout.
    pub fn push(&mut self, layout: &CandidateLayout) -> crate::Result<()> {
        layout.validate()?;
        self.candidates.push(CandidateHeader {
            width: layout.width,
            height: layout.height,
            machine_count: layout.machines.len() as u32,
            beacon_count: layout.beacons.len() as u32,
            substation_count: layout.substations.len() as u32,
            roboport_count: layout.roboports.len() as u32,
            machine_offset: self.entities.len() as u32,
            beacon_offset: self.beacons.len() as u32,
            substation_offset: self.substations.len() as u32,
            roboport_offset: self.roboports.len() as u32,
            entity_offset: self.total_entities as u32,
            pad0: 0,
        });
        self.entities.extend_from_slice(&layout.machines);
        self.beacons.extend_from_slice(&layout.beacons);
        self.substations.extend_from_slice(&layout.substations);
        self.roboports.extend_from_slice(&layout.roboports);
        self.total_entities += layout.entity_count();
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Header of candidate `candidate`.
    pub fn header(&self, candidate: usize) -> &CandidateHeader {
        &self.candidates[candidate]
    }

    /// Machine `slot` of candidate `candidate`.
    pub fn machine(&self, candidate: usize, slot: usize) -> &PackedEntity {
        &self.entities[self.header(candidate).machine_offset as usize + slot]
    }

    /// Beacon `slot` of candidate `candidate`.
    pub fn beacon(&self, candidate: usize, slot: usize) -> &PackedBeacon {
        &self.beacons[self.header(candidate).beacon_offset as usize + slot]
    }

    /// Substation `slot` of candidate `candidate`.
    pub fn substation(&self, candidate: usize, slot: usize) -> &PackedSubstation {
        &self.substations[self.header(candidate).substation_offset as usize + slot]
    }

    /// Roboport `slot` of candidate `candidate`.
    pub fn roboport(&self, candidate: usize, slot: usize) -> &PackedRoboport {
        &self.roboports[self.header(candidate).roboport_offset as usize + slot]
    }

    /// Byte ranges of the buffers, as the Metal bridge expects them.
    pub fn buffer_bytes(&self) -> [usize; 5] {
        [
            std::mem::size_of_val(self.candidates.as_slice()),
            std::mem::size_of_val(self.entities.as_slice()),
            std::mem::size_of_val(self.beacons.as_slice()),
            std::mem::size_of_val(self.substations.as_slice()),
            std::mem::size_of_val(self.roboports.as_slice()),
        ]
    }

    /// Bytes of device scratch the kernel needs for its spatial index (one
    /// 8-byte sorted entry per entity).
    pub fn scratch_bytes(&self) -> usize {
        self.total_entities * SCRATCH_ENTRY_BYTES
    }
}

/// Size of one kernel scratch entry (`uint2`: packed anchor + index/size).
pub const SCRATCH_ENTRY_BYTES: usize = 8;
