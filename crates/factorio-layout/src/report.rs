//! The validity report shared by the incremental engine and the brute-force
//! reference. Differential tests compare these field-for-field.

use crate::geometry::Rect;
use crate::proto::{Effect, EntityProto, ModuleProto, Role};

/// The four adjacent-copy offsets of a 2x2 stamp tiling. Together with their
/// negations they cover every adjacent pair (horizontal, vertical, both diagonals)
/// exactly once when applied to ordered entity pairs.
pub fn tiling_shifts(w: i32, h: i32) -> [(i32, i32); 4] {
    [(w, 0), (0, h), (w, h), (-w, h)]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub width: i32,
    pub height: i32,
    pub entities: u32,

    // Collision.
    /// Tiles covered by at least one object or rail.
    pub occupied_tiles: u64,
    /// Tiles with two objects or an object on a rail.
    pub conflict_tiles: u64,
    /// Sum over tiles of extra layers: `objects - 1 + [rail present]` where objects >= 1.
    pub overlap_excess: u64,

    // Stamp bounds and rail grid.
    pub out_of_bounds: u32,
    /// Entities on the 2-tile rail grid (rails, train stops).
    pub rail_entities: u32,
    pub rail_misaligned: u32,

    // Internal power.
    pub powered_entities: u32,
    /// Powered entities not covered by any substation inside the stamp.
    pub unpowered: u32,
    pub internal_substations: u32,
    /// Connected components of internal substations under wire reach.
    pub power_islands: u32,

    // Roboports.
    /// Violating (roboport, roboport, adjacent-copy) triples in the 2x2 tiling.
    pub roboport_zone_violations: u32,

    // Beacons.
    pub beaconed_machines: u32,
    /// Sum of per-machine beacon counts.
    pub beacon_links: u64,

    // Per-slot state (zero for dead slots and non-applicable entities).
    pub power_cover: Vec<u32>,
    pub beacon_count: Vec<u32>,
    /// Raw transmitted beacon effect, in millionths (before the 2.0 beacon profile).
    pub beacon_effect: Vec<Effect>,
}

impl Report {
    pub fn rail_odd_dims(&self) -> bool {
        self.rail_entities > 0 && (self.width % 2 != 0 || self.height % 2 != 0)
    }

    /// Every stampability invariant the contract requires.
    pub fn is_valid(&self) -> bool {
        self.violations().is_empty()
    }

    pub fn violations(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.conflict_tiles > 0 {
            v.push("collision");
        }
        if self.out_of_bounds > 0 {
            v.push("out_of_bounds");
        }
        if self.rail_misaligned > 0 {
            v.push("rail_misaligned");
        }
        if self.rail_odd_dims() {
            v.push("rail_odd_stamp_size");
        }
        if self.unpowered > 0 {
            v.push("unpowered");
        }
        if self.power_islands > 1 {
            v.push("power_islands");
        }
        if self.roboport_zone_violations > 0 {
            v.push("roboport_zone_gap");
        }
        v
    }
}

/// Speed/productivity/... multiplier per beacon from the Factorio 2.0 base
/// beacon profile (`1 / sqrt(n)`), applied to the raw summed effect.
pub fn beacon_profile(n: u32) -> f64 {
    if n == 0 {
        0.0
    } else {
        1.0 / (n as f64).sqrt()
    }
}

/// Effect a machine receives from `n` beacons whose raw transmissions sum to
/// `raw` (millionths), as fractions: `[speed, productivity, consumption, pollution]`.
pub fn received_beacon_effect(raw: &Effect, n: u32) -> [f64; 4] {
    let k = beacon_profile(n) * 1e-6;
    [raw.speed as f64 * k, raw.productivity as f64 * k, raw.consumption as f64 * k, raw.pollution as f64 * k]
}

/// Raw effect one beacon transmits, in millionths: allowed module effects times
/// distribution effectivity (permille).
pub fn beacon_transmission(p: &EntityProto, modules: impl Iterator<Item = u8>, mods: &[ModuleProto]) -> Effect {
    let Role::Beacon { distribution_effectivity_permille: k, .. } = p.role else {
        return Effect::default();
    };
    let mut sum = Effect::default();
    for m in modules {
        if let Some(mp) = mods.get(m as usize) {
            if mp.allowed_in_beacon {
                sum.add(&mp.effect);
            }
        }
    }
    Effect { speed: sum.speed * k, productivity: sum.productivity * k, consumption: sum.consumption * k, pollution: sum.pollution * k }
}

/// Substation supply box (`supply_expand` tiles around the footprint).
pub fn supply_rect(p: &EntityProto, r: Rect) -> Option<Rect> {
    match p.role {
        Role::Substation { supply_expand, .. } => Some(r.expand(supply_expand)),
        _ => None,
    }
}

pub fn beacon_rect(p: &EntityProto, r: Rect) -> Option<Rect> {
    match p.role {
        Role::Beacon { supply_distance, .. } => Some(r.expand(supply_distance)),
        _ => None,
    }
}

pub fn logistic_rect(p: &EntityProto, r: Rect) -> Option<Rect> {
    match p.role {
        Role::Roboport { logistic_expand, .. } => Some(r.expand(logistic_expand)),
        _ => None,
    }
}

pub fn construction_rect(p: &EntityProto, r: Rect) -> Option<Rect> {
    match p.role {
        Role::Roboport { construction_expand, .. } => Some(r.expand(construction_expand)),
        _ => None,
    }
}

/// Wire reach test between two substations, centers compared exactly in doubled coords.
pub fn wire_connected(pa: &EntityProto, a: Rect, b: Rect) -> bool {
    let Role::Substation { wire_reach, .. } = pa.role else {
        return false;
    };
    let (ax, ay) = a.center2();
    let (bx, by) = b.center2();
    let (dx, dy) = ((ax - bx) as i64, (ay - by) as i64);
    let reach2 = 2 * wire_reach as i64;
    dx * dx + dy * dy <= reach2 * reach2
}

/// Count violating ordered (a, b, shift) triples between two roboport zones.
pub fn zone_pair_violations(za: &Rect, zb: &Rect, w: i32, h: i32, gap: i32) -> u32 {
    tiling_shifts(w, h).iter().filter(|&&(dx, dy)| !za.separated_by(&zb.translate(dx, dy), gap)).count() as u32
}

pub const ROBOPORT_ZONE_GAP: i32 = 1;
