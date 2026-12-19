//! Frozen Bake-off A interface and independent physical verifier for free-form
//! Factorio 2.1 belt / pipe / direct-insertion / logistics-robot routing.
//!
//! Nothing here assumes rows, districts, or templates. Every scenario gives an
//! arbitrary free-form placement of production machines (and optional beacons /
//! rails / obstacles) plus required fluid and item flows. Candidate routers must
//! place real physical Factorio entities (pipes, pipe-to-ground, belts,
//! underground belts, splitters, inserters, logistic chests, substations,
//! roboports) without moving or deleting any fixed seed entity.
//!
//! `verify_routed_layout` independently inspects the ACTUAL physical entities
//! placed in the returned `Layout` — self-reported metadata is never trusted.

use std::collections::{HashMap, HashSet, VecDeque};

use factorio_data::Catalog;
use factorio_eval::bridge::RecipeIndex;
use factorio_eval::logistics::{
    ROBOPORT_BASE_POWER_W, ROBOPORT_CHARGING_CAPACITY_W, ROBOT_ENERGY_PER_TILE_J,
};
use factorio_layout::fluid::analyze_fluids;
use factorio_layout::geometry::{cardinal_vector, Direction, Rect};
use factorio_layout::layout::{EntityId, FluidId};
use factorio_layout::{IncrementalLayout, Layout, ProtoTable, Role};
use serde::{Deserialize, Serialize};

mod strict;
pub use strict::verify_factory_routes;

#[cfg(test)]
mod tests;

/// Tag bit 0 on underground belts: `0` = input (goes underground), `1` = output (emerges).
pub const UNDERGROUND_OUTPUT_TAG: u32 = 1;

/// Empirically calibrated robot round-trip distance multiplier relative to the
/// nearest-provider loaded hop (accounts for empty dispatch leg, charging detours,
/// and non-nearest provider pulls observed in live 2x2 Factorio 2.1.25 runs).
pub const ROBOT_ROUND_TRIP_FACTOR: f64 = 3.20;

/// Exact Factorio 2.1.25 inserter pickup and drop tile coordinates.
///
/// Verified against `data-raw-dump.json`:
/// - `NORTH (0)`: pickup `(0, -reach)`, drop `(0, +reach)`
/// - `EAST (4)`:  pickup `(+reach, 0)`, drop `(-reach, 0)`
/// - `SOUTH (8)`: pickup `(0, +reach)`, drop `(0, -reach)`
/// - `WEST (12)`: pickup `(-reach, 0)`, drop `(+reach, 0)`
/// where `reach = 2` for `long-handed-inserter` and `1` for other inserters.
#[inline]
pub fn inserter_pickup_drop(
    proto_name: &str,
    x: i32,
    y: i32,
    dir: Direction,
) -> ((i32, i32), (i32, i32)) {
    let reach = if proto_name == "long-handed-inserter" {
        2
    } else {
        1
    };
    let (dx, dy) = cardinal_vector(dir);
    ((x + dx * reach, y + dy * reach), (x - dx * reach, y - dy * reach))
}

/// Sustained items/s capacity of an inserter at Nauvis capacity bonus 7
/// (bulk stack = 12, non-bulk stack = 3).
#[inline]
pub fn inserter_throughput_ips(proto_name: &str) -> f64 {
    match proto_name {
        "bulk-inserter" => 27.69, // stack 12, chest/machine-to-machine ~27.7/s
        "fast-inserter" => 6.92,  // stack 3, ~2.31 swings/s
        "long-handed-inserter" => 3.60, // stack 3, ~1.20 swings/s
        "inserter" => 2.50,       // stack 3, ~0.83 swings/s
        _ => 0.0,
    }
}

/// Belt tier (1=yellow, 2=red, 3=blue) and dual-lane throughput (items/s).
#[inline]
pub fn belt_tier_and_ips(proto_name: &str) -> Option<(u8, f64)> {
    match proto_name {
        "transport-belt" | "underground-belt" | "splitter" => Some((1, 15.0)),
        "fast-transport-belt" | "fast-underground-belt" | "fast-splitter" => Some((2, 30.0)),
        "express-transport-belt" | "express-underground-belt" | "express-splitter" => {
            Some((3, 45.0))
        }
        _ => None,
    }
}

/// Maximum center-to-center tile jump distance for underground belts (exact 2.1.25 values).
#[inline]
pub fn underground_belt_max_dist(proto_name: &str) -> Option<i32> {
    match proto_name {
        "underground-belt" => Some(5),
        "fast-underground-belt" => Some(7),
        "express-underground-belt" => Some(9),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedModes {
    pub direct_insertion: bool,
    pub belts: bool,
    pub bots: bool,
}

impl Default for AllowedModes {
    fn default() -> Self {
        Self {
            direct_insertion: true,
            belts: true,
            bots: true,
        }
    }
}

/// One required unmixed fluid network connecting machine fluidboxes (and
/// optionally an external boundary pipe for `water` / `crude-oil`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FluidNetDemand {
    pub name: String,
    pub fluid_id: FluidId,
    /// `(entity_id, fluidbox_index)` endpoints that MUST belong to the same connected fluid system.
    pub endpoints: Vec<(EntityId, u8)>,
    /// If true, at least one `pipe` / `pipe-to-ground` in this fluid system must touch
    /// the outer stamp boundary (`x == 0 || x == W-1 || y == 0 || y == H-1`) to receive
    /// external `water` or `crude-oil`.
    pub requires_boundary_port: bool,
}

/// One required solid-item flow from a set of producer machines to a set of
/// consumer machines (or from/to external logistics/rail endpoints).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemFlowDemand {
    pub name: String,
    pub item: String,
    /// Producer entity IDs (empty means external train/border chest supply inside stamp).
    pub producers: Vec<EntityId>,
    /// Consumer entity IDs (empty means sink/export).
    pub consumers: Vec<EntityId>,
    /// Required sustained flow in items/second.
    pub required_ips: f64,
    /// Permitted transport mechanisms for this demand.
    pub allowed: AllowedModes,
}

/// Complete input passed to every Bake-off A candidate router.
pub struct RoutingProblem<'a> {
    pub scenario_id: String,
    pub description: String,
    /// Free-form initial layout containing fixed production machines, beacons,
    /// and any fixed rails/obstacles. Candidate routers MUST NOT move, rotate,
    /// re-recipe, re-module, or delete any entity present in `base_layout`.
    pub base_layout: Layout,
    pub fluid_demands: Vec<FluidNetDemand>,
    pub item_demands: Vec<ItemFlowDemand>,
    /// Whether the router must also ensure 100% internal-only substation power
    /// coverage (and single connected power island) for all powered entities.
    pub require_internal_power: bool,
    /// Whether any placed roboports must satisfy the 2x2 stamp logistic-zone >= 1 tile gap.
    pub require_roboport_gap: bool,
    pub catalog: &'a Catalog,
    pub protos: &'a ProtoTable,
    pub recipes: &'a RecipeIndex,
}

/// Output returned by a candidate router.
#[derive(Clone, Debug)]
pub struct RoutingOutput {
    pub layout: Layout,
}

/// Trait implemented by every Bake-off A candidate in `src/candidates/<slug>.rs`.
pub trait FreeFormRouter: Send + Sync {
    fn name(&self) -> &'static str;
    fn approach(&self) -> &'static str;
    fn route(&self, problem: &RoutingProblem<'_>) -> RoutingOutput;
}

/// Detailed, independently verified metrics for one routed scenario.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioGrade {
    pub scenario_id: String,
    pub seed_preserved: bool,
    pub geometry_valid: bool,
    pub violations: Vec<String>,
    pub fluid_nets_total: usize,
    pub fluid_nets_satisfied: usize,
    pub fluid_sat_pct: f64,
    pub fluid_mixed_systems: usize,
    pub item_demands_total: usize,
    pub item_required_ips: f64,
    pub item_delivered_ips: f64,
    pub item_throughput_pct: f64,
    #[serde(default)]
    pub min_demand_fraction: f64,
    #[serde(default)]
    pub bottleneck_demand: Option<String>,
    pub di_ips: f64,
    pub belt_ips: f64,
    pub bot_ips: f64,
    pub bot_charging_utilization: f64,
    #[serde(default)]
    pub bot_loaded_flight_tiles: f64,
    pub added_entities: usize,
    pub added_tiles: u64,
    pub added_power_kw: f64,
    pub route_ms: f64,
    /// Composite scenario score in `[0.0, 100.0]`.
    pub score: f64,
}

/// Independent physical verification of a routed `Layout` against `RoutingProblem`.
pub fn verify_routed_layout(
    problem: &RoutingProblem<'_>,
    routed: &Layout,
    route_ms: f64,
) -> ScenarioGrade {
    let protos = problem.protos;
    let w = problem.base_layout.width;
    let h = problem.base_layout.height;

    let mut violations = Vec::new();

    // 1. Check stamp dimensions unchanged and all seed entities preserved intact.
    let mut seed_preserved = routed.width == w && routed.height == h;
    if !seed_preserved {
        violations.push("dimensions_changed".to_string());
    }
    if seed_preserved {
        for sid in problem.base_layout.ids() {
            if !routed.is_alive(sid) {
                seed_preserved = false;
                violations.push(format!("seed_deleted:{sid}"));
                break;
            }
            let a = problem.base_layout.spec(sid);
            let b = routed.spec(sid);
            if a.proto != b.proto
                || a.x != b.x
                || a.y != b.y
                || a.dir != b.dir
                || a.recipe != b.recipe
                || a.modules != b.modules
            {
                seed_preserved = false;
                violations.push(format!("seed_mutated:{sid}"));
                break;
            }
        }
    }

    // 2. Hard Factorio 2.1 geometry check via IncrementalLayout.
    let mut inc = IncrementalLayout::from_layout(protos.clone(), routed.clone())
        .expect("routed layout uses valid prototypes");
    let report = inc.report();
    if report.conflict_tiles > 0 {
        violations.push(format!("collision:{}tiles", report.conflict_tiles));
    }
    if report.out_of_bounds > 0 {
        violations.push(format!("out_of_bounds:{}", report.out_of_bounds));
    }
    if report.rail_misaligned > 0 || report.rail_odd_dims() {
        violations.push("rail_misaligned".to_string());
    }
    if problem.require_internal_power {
        if report.unpowered > 0 {
            violations.push(format!("unpowered:{}", report.unpowered));
        }
        if report.power_islands > 1 {
            violations.push(format!("power_islands:{}", report.power_islands));
        }
    }
    if problem.require_roboport_gap && report.roboport_zone_violations > 0 {
        violations.push(format!("roboport_gap:{}", report.roboport_zone_violations));
    }

    // 3. Physical fluid verification (exact connected fluid components + no fluid mixing).
    let fluid_report = analyze_fluids(protos, routed);
    if !fluid_report.mixed_systems.is_empty() {
        violations.push(format!("fluid_mixing:{}", fluid_report.mixed_systems.len()));
    }

    // Build union-find over `(EntityId, fluidbox)` from `fluid_report.connections`.
    let mut uf_idx: HashMap<(EntityId, u8), usize> = HashMap::new();
    let mut uf_parent: Vec<usize> = Vec::new();
    let get_node = |k: (EntityId, u8),
                    map: &mut HashMap<(EntityId, u8), usize>,
                    par: &mut Vec<usize>|
     -> usize {
        if let Some(&i) = map.get(&k) {
            i
        } else {
            let i = par.len();
            par.push(i);
            map.insert(k, i);
            i
        }
    };
    fn uf_find(par: &mut [usize], mut x: usize) -> usize {
        while par[x] != x {
            par[x] = par[par[x]];
            x = par[x];
        }
        x
    }
    fn uf_union(par: &mut [usize], a: usize, b: usize) {
        let ra = uf_find(par, a);
        let rb = uf_find(par, b);
        if ra != rb {
            par[rb] = ra;
        }
    }

    for &((ea, fa), (eb, fb)) in &fluid_report.connections {
        let na = get_node((ea, fa), &mut uf_idx, &mut uf_parent);
        let nb = get_node((eb, fb), &mut uf_idx, &mut uf_parent);
        uf_union(&mut uf_parent, na, nb);
    }

    // Also record which fluid components have a pipe/pipe-to-ground touching the stamp edge.
    let mut boundary_components: HashSet<usize> = HashSet::new();
    for id in routed.ids() {
        let p = protos.get(routed.proto(id));
        if p.name == "pipe" || p.name == "pipe-to-ground" {
            let (x, y) = routed.pos(id);
            if x == 0 || x == w - 1 || y == 0 || y == h - 1 {
                if let Some(&node) = uf_idx.get(&(id, 0)) {
                    let root = uf_find(&mut uf_parent, node);
                    boundary_components.insert(root);
                }
            }
        }
    }

    let mut fluid_nets_satisfied = 0usize;
    if fluid_report.mixed_systems.is_empty() {
        for fd in &problem.fluid_demands {
            if fd.endpoints.is_empty() {
                fluid_nets_satisfied += 1;
                continue;
            }
            let mut root_opt: Option<usize> = None;
            let mut ok = true;
            for &ep in &fd.endpoints {
                // Verify endpoint carries expected fluid (or unassigned) and connects.
                let ep_fluid = routed.fluids(ep.0)[ep.1 as usize];
                if ep_fluid != 0 && ep_fluid != fd.fluid_id {
                    ok = false;
                    break;
                }
                if let Some(&node) = uf_idx.get(&ep) {
                    let r = uf_find(&mut uf_parent, node);
                    if let Some(prev) = root_opt {
                        if prev != r {
                            ok = false;
                            break;
                        }
                    } else {
                        root_opt = Some(r);
                    }
                } else if fd.endpoints.len() > 1 || fd.requires_boundary_port {
                    ok = false;
                    break;
                }
            }
            if ok && fd.requires_boundary_port {
                if let Some(r) = root_opt {
                    if !boundary_components.contains(&r) {
                        ok = false;
                    }
                } else {
                    ok = false;
                }
            }
            if ok {
                fluid_nets_satisfied += 1;
            }
        }
    }

    let fluid_sat_pct = if problem.fluid_demands.is_empty() {
        100.0
    } else {
        100.0 * (fluid_nets_satisfied as f64) / (problem.fluid_demands.len() as f64)
    };

    // 4. Physical item verification: DI, Belts/Undergrounds/Splitters, Logistics Robots.
    // Index tile -> entity ID for fast pickup/drop lookup.
    let mut tile_entity: HashMap<(i32, i32), EntityId> = HashMap::with_capacity(routed.len() * 2);
    let mut roboports: Vec<(EntityId, Rect, (f64, f64))> = Vec::new();
    let mut inserters: Vec<(EntityId, &'static str, (i32, i32), (i32, i32), f64)> = Vec::new();
    let mut belts: HashMap<(i32, i32), (EntityId, u8, f64, Direction, bool, Option<i32>, bool)> =
        HashMap::new(); // (id, tier, ips, dir, is_ug, ug_max_dist, is_output)
    let mut splitters: HashMap<EntityId, (u8, f64, Direction, Rect)> = HashMap::new();

    for id in routed.ids() {
        let p = protos.get(routed.proto(id));
        let rect = routed.rect(protos, id);
        let powered = !p.powered || report.power_cover.get(id as usize).copied().unwrap_or(0) > 0;
        for ty in rect.y0..rect.y1 {
            for tx in rect.x0..rect.x1 {
                tile_entity.insert((tx, ty), id);
            }
        }
        let name = p.name.as_str();
        if let Role::Roboport { logistic_expand, .. } = p.role {
            if powered {
                let lrect = Rect {
                    x0: rect.x0 - logistic_expand,
                    y0: rect.y0 - logistic_expand,
                    x1: rect.x1 + logistic_expand,
                    y1: rect.y1 + logistic_expand,
                };
                let c = routed.center(protos, id);
                roboports.push((id, lrect, c));
            }
        } else if name == "inserter"
            || name == "fast-inserter"
            || name == "long-handed-inserter"
            || name == "bulk-inserter"
        {
            if powered {
                let (x, y) = routed.pos(id);
                let (pick, drop) = inserter_pickup_drop(name, x, y, routed.dir(id));
                let ips = inserter_throughput_ips(name);
                let static_name = match name {
                    "bulk-inserter" => "bulk-inserter",
                    "fast-inserter" => "fast-inserter",
                    "long-handed-inserter" => "long-handed-inserter",
                    _ => "inserter",
                };
                inserters.push((id, static_name, pick, drop, ips));
            }
        } else if let Some((tier, ips)) = belt_tier_and_ips(name) {
            if name.contains("splitter") {
                splitters.insert(id, (tier, ips, routed.dir(id), rect));
            } else {
                let (x, y) = routed.pos(id);
                let ug = underground_belt_max_dist(name);
                let is_out = ug.is_some() && (routed.tag(id) & UNDERGROUND_OUTPUT_TAG) != 0;
                belts.insert((x, y), (id, tier, ips, routed.dir(id), ug.is_some(), ug, is_out));
            }
        }
    }

    // Build roboport connected logistic networks (two roboports share a network if their
    // 50x50 orange logistic boxes touch or overlap!).
    let mut rp_parent: Vec<usize> = (0..roboports.len()).collect();
    for i in 0..roboports.len() {
        for j in (i + 1)..roboports.len() {
            let a = roboports[i].1;
            let b = roboports[j].1;
            if a.x0 <= b.x1 && a.x1 >= b.x0 && a.y0 <= b.y1 && a.y1 >= b.y0 {
                uf_union(&mut rp_parent, i, j);
            }
        }
    }
    let chest_rp_net = |x: i32, y: i32, par: &mut [usize]| -> Option<usize> {
        for (i, &(_, lr, _)) in roboports.iter().enumerate() {
            if x >= lr.x0 && x < lr.x1 && y >= lr.y0 && y < lr.y1 {
                return Some(uf_find(par, i));
            }
        }
        None
    };

    // Build directed belt adjacency: tile -> list of `(next_tile, cap_ips)`.
    let mut belt_adj: HashMap<(i32, i32), Vec<((i32, i32), f64)>> = HashMap::new();
    for (&(x, y), &(_id, tier, ips, dir, is_ug, ug_max, is_out)) in &belts {
        let (dx, dy) = cardinal_vector(dir);
        if is_ug && !is_out {
            // Underground input: search forward up to `ug_max` for first matching output.
            let max_d = ug_max.unwrap_or(5);
            for dist in 1..=max_d {
                let nx = x + dx * dist;
                let ny = y + dy * dist;
                if let Some(&(_, t2, ips2, d2, is_ug2, _, is_out2)) = belts.get(&(nx, ny)) {
                    if is_ug2 && t2 == tier && d2 == dir {
                        if is_out2 {
                            belt_adj.entry((x, y)).or_default().push(((nx, ny), ips.min(ips2)));
                        }
                        break;
                    }
                }
            }
        } else {
            // Normal belt or underground output: steps 1 tile forward to belt/underground-input/splitter.
            let nx = x + dx;
            let ny = y + dy;
            if let Some(&(_, _, ips2, _, is_ug2, _, is_out2)) = belts.get(&(nx, ny)) {
                if !(is_ug2 && is_out2) {
                    belt_adj.entry((x, y)).or_default().push(((nx, ny), ips.min(ips2)));
                }
            } else if let Some(&eid) = tile_entity.get(&(nx, ny)) {
                if let Some(&(_, s_ips, s_dir, s_rect)) = splitters.get(&eid) {
                    if s_dir == dir {
                        // Entering splitter: flow passes to all splitter tiles and exits forward.
                        let cap = ips.min(s_ips);
                        for sy in s_rect.y0..s_rect.y1 {
                            for sx in s_rect.x0..s_rect.x1 {
                                belt_adj.entry((x, y)).or_default().push(((sx, sy), cap));
                            }
                        }
                    }
                }
            }
        }
    }
    // Splitter internal -> forward tile edges.
    for (&_sid, &(_tier, s_ips, s_dir, s_rect)) in &splitters {
        let (dx, dy) = cardinal_vector(s_dir);
        for sy in s_rect.y0..s_rect.y1 {
            for sx in s_rect.x0..s_rect.x1 {
                let nx = sx + dx;
                let ny = sy + dy;
                if let Some(&(_, _, ips2, _, is_ug2, _, is_out2)) = belts.get(&(nx, ny)) {
                    if !(is_ug2 && is_out2) {
                        belt_adj
                            .entry((sx, sy))
                            .or_default()
                            .push(((nx, ny), s_ips.min(ips2)));
                    }
                } else if let Some(&eid) = tile_entity.get(&(nx, ny)) {
                    if let Some(&(_, s2_ips, s2_dir, s2_rect)) = splitters.get(&eid) {
                        if s2_dir == s_dir {
                            for sy2 in s2_rect.y0..s2_rect.y1 {
                                for sx2 in s2_rect.x0..s2_rect.x1 {
                                    belt_adj
                                        .entry((sx, sy))
                                        .or_default()
                                        .push(((sx2, sy2), s_ips.min(s2_ips)));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let is_provider_chest = |name: &str| -> bool {
        name == "passive-provider-chest"
            || name == "active-provider-chest"
            || name == "buffer-chest"
            || name == "storage-chest"
    };
    let is_requester_chest = |name: &str| -> bool {
        name == "requester-chest" || name == "buffer-chest"
    };

    // Index inserter connections:
    // - DI edges: (src_entity, dst_entity) -> total_ips
    // - Producer -> belt tile: src_entity -> Vec<(belt_tile, ips)>
    // - Belt tile -> consumer: dst_entity -> Vec<(belt_tile, ips)>
    // - Producer -> provider chest: src_entity -> Vec<(chest_id, rp_net, (cx,cy), ips)>
    // - Requester chest -> consumer: dst_entity -> Vec<(chest_id, rp_net, (cx,cy), ips)>
    let mut di_cap: HashMap<(EntityId, EntityId), f64> = HashMap::new();
    let mut prod_to_belt: HashMap<EntityId, Vec<((i32, i32), f64)>> = HashMap::new();
    let mut belt_to_cons: HashMap<EntityId, Vec<((i32, i32), f64)>> = HashMap::new();
    let mut prod_to_prov: HashMap<EntityId, Vec<(usize, (f64, f64), f64)>> = HashMap::new();
    let mut req_to_cons: HashMap<EntityId, Vec<(usize, (f64, f64), f64)>> = HashMap::new();
    let mut free_providers: Vec<(usize, (f64, f64), f64)> = Vec::new();
    let mut free_belt_sources: Vec<((i32, i32), f64)> = Vec::new();

    for &(_iid, _iname, pick, drop, ips) in &inserters {
        let src_ent = tile_entity.get(&pick).copied();
        let dst_ent = tile_entity.get(&drop).copied();
        let drop_is_belt = belts.contains_key(&drop)
            || dst_ent.map(|e| splitters.contains_key(&e)).unwrap_or(false);
        let pick_is_belt = belts.contains_key(&pick)
            || src_ent.map(|e| splitters.contains_key(&e)).unwrap_or(false);

        if let (Some(se), Some(de)) = (src_ent, dst_ent) {
            if se != de {
                let sp = protos.get(routed.proto(se));
                let dp = protos.get(routed.proto(de));
                if sp.role == Role::Machine && dp.role == Role::Machine {
                    *di_cap.entry((se, de)).or_insert(0.0) += ips;
                } else if sp.role == Role::Machine && is_provider_chest(&dp.name) {
                    let (cx, cy) = routed.pos(de);
                    if let Some(net) = chest_rp_net(cx, cy, &mut rp_parent) {
                        prod_to_prov
                            .entry(se)
                            .or_default()
                            .push((net, routed.center(protos, de), ips));
                    }
                } else if is_requester_chest(&sp.name) && dp.role == Role::Machine {
                    let (cx, cy) = routed.pos(se);
                    if let Some(net) = chest_rp_net(cx, cy, &mut rp_parent) {
                        req_to_cons
                            .entry(de)
                            .or_default()
                            .push((net, routed.center(protos, se), ips));
                    }
                } else if (sp.name == "steel-chest" || is_provider_chest(&sp.name)) && drop_is_belt {
                    free_belt_sources.push((drop, ips));
                }
            }
        }
        if let Some(se) = src_ent {
            if protos.get(routed.proto(se)).role == Role::Machine && drop_is_belt {
                prod_to_belt.entry(se).or_default().push((drop, ips));
            }
        }
        if let Some(de) = dst_ent {
            if protos.get(routed.proto(de)).role == Role::Machine && pick_is_belt {
                belt_to_cons.entry(de).or_default().push((pick, ips));
            }
        }
    }

    // Standalone provider/storage chests inside roboport range can serve external-input demands.
    for id in routed.ids() {
        let p = protos.get(routed.proto(id));
        if is_provider_chest(&p.name) {
            let (cx, cy) = routed.pos(id);
            if let Some(net) = chest_rp_net(cx, cy, &mut rp_parent) {
                free_providers.push((net, routed.center(protos, id), 45.0));
            }
        }
    }

    // Evaluate each ItemFlowDemand across allowed transport modes (DI -> Belt -> Bot priority).
    let mut total_req_ips = 0.0f64;
    let mut total_deliv_ips = 0.0f64;
    let mut total_di_ips = 0.0f64;
    let mut total_belt_ips = 0.0f64;
    let mut total_bot_ips = 0.0f64;
    let mut bot_flight_watts_per_net: HashMap<usize, f64> = HashMap::new();
    let mut bot_demand_per_net: HashMap<usize, Vec<f64>> = HashMap::new();

    // First pass: DI & Belt delivery, and raw Bot requests per network.
    let mut per_demand_bot_alloc: Vec<(usize, f64, f64)> = Vec::new(); // (rp_net, bot_ips, dist_tiles)

    for dem in &problem.item_demands {
        total_req_ips += dem.required_ips;
        let mut remaining = dem.required_ips;

        // A. Direct Insertion
        if dem.allowed.direct_insertion && !dem.producers.is_empty() && !dem.consumers.is_empty() {
            let mut di_avail = 0.0;
            for &pe in &dem.producers {
                for &ce in &dem.consumers {
                    if let Some(&cap) = di_cap.get(&(pe, ce)) {
                        di_avail += cap;
                    }
                }
            }
            let used = remaining.min(di_avail);
            total_di_ips += used;
            total_deliv_ips += used;
            remaining -= used;
        }

        // B. Physical Belt + Underground + Splitter Reachability (BFS widest-path capacity)
        if remaining > 1e-6 && dem.allowed.belts && !dem.consumers.is_empty() {
            let mut start_tiles: Vec<((i32, i32), f64)> = Vec::new();
            if dem.producers.is_empty() {
                start_tiles.extend(free_belt_sources.iter().copied());
                // Also allow boundary belts (external belt feeds at x==0/W-1 or y==0/H-1).
                for (&(bx, by), &(_, _, bips, _, _, _, _)) in &belts {
                    if bx == 0 || bx == w - 1 || by == 0 || by == h - 1 {
                        start_tiles.push(((bx, by), bips));
                    }
                }
            } else {
                for &pe in &dem.producers {
                    if let Some(v) = prod_to_belt.get(&pe) {
                        start_tiles.extend(v.iter().copied());
                    }
                }
            }

            let mut target_tiles: HashMap<(i32, i32), f64> = HashMap::new();
            for &ce in &dem.consumers {
                if let Some(v) = belt_to_cons.get(&ce) {
                    for &(t, cap) in v {
                        *target_tiles.entry(t).or_insert(0.0) += cap;
                    }
                }
            }

            if !start_tiles.is_empty() && !target_tiles.is_empty() {
                // Propagate max bottleneck flow from producer drop tiles along directed belt graph.
                let mut best_cap: HashMap<(i32, i32), f64> = HashMap::new();
                let mut q: VecDeque<(i32, i32)> = VecDeque::new();
                let mut total_source_cap = 0.0f64;
                for (st, cap) in start_tiles {
                    total_source_cap += cap;
                    let entry = best_cap.entry(st).or_insert(0.0);
                    *entry += cap;
                    q.push_back(st);
                }
                while let Some(u) = q.pop_front() {
                    let cu = best_cap[&u];
                    if let Some(edges) = belt_adj.get(&u) {
                        for &(v, ecap) in edges {
                            let cand = cu.min(ecap);
                            let entry = best_cap.entry(v).or_insert(0.0);
                            if cand > *entry + 1e-6 {
                                *entry = cand;
                                q.push_back(v);
                            }
                        }
                    }
                }
                let mut reached_sink_cap = 0.0f64;
                for (tt, sink_ins_cap) in target_tiles {
                    if let Some(&arr) = best_cap.get(&tt) {
                        reached_sink_cap += arr.min(sink_ins_cap);
                    }
                }
                let belt_avail = reached_sink_cap.min(total_source_cap);
                let used = remaining.min(belt_avail);
                total_belt_ips += used;
                total_deliv_ips += used;
                remaining -= used;
            }
        }

        // C. Logistics Robots (within same connected roboport network, subject to 2.0 MW charging cap)
        if remaining > 1e-6 && dem.allowed.bots && !dem.consumers.is_empty() {
            let mut provs: Vec<(usize, (f64, f64), f64)> = Vec::new();
            if dem.producers.is_empty() {
                provs.extend(free_providers.iter().copied());
            } else {
                for &pe in &dem.producers {
                    if let Some(v) = prod_to_prov.get(&pe) {
                        provs.extend(v.iter().copied());
                    }
                }
            }
            let mut reqs: Vec<(usize, (f64, f64), f64)> = Vec::new();
            for &ce in &dem.consumers {
                if let Some(v) = req_to_cons.get(&ce) {
                    reqs.extend(v.iter().copied());
                }
            }

            // Group by roboport network ID.
            let mut prov_by_net: HashMap<usize, (f64, Vec<(f64, f64)>)> = HashMap::new();
            for (net, pos, cap) in provs {
                let e = prov_by_net.entry(net).or_insert((0.0, Vec::new()));
                e.0 += cap;
                e.1.push(pos);
            }
            let mut req_by_net: HashMap<usize, (f64, Vec<(f64, f64)>)> = HashMap::new();
            for (net, pos, cap) in reqs {
                let e = req_by_net.entry(net).or_insert((0.0, Vec::new()));
                e.0 += cap;
                e.1.push(pos);
            }

            let mut best_net = None;
            let mut best_cap = 0.0f64;
            let mut best_dist = 10.0f64;
            for (net, (rcap, rpos)) in &req_by_net {
                if let Some((pcap, ppos)) = prov_by_net.get(net) {
                    let cap = rcap.min(*pcap);
                    if cap > best_cap {
                        // Mean nearest provider -> requester distance.
                        let mut dsum = 0.0;
                        for &(rx, ry) in rpos {
                            let dmin = ppos
                                .iter()
                                .map(|&(px, py)| ((rx - px).powi(2) + (ry - py).powi(2)).sqrt())
                                .fold(f64::INFINITY, f64::min);
                            dsum += dmin.max(1.0);
                        }
                        best_cap = cap;
                        best_dist = dsum / (rpos.len() as f64);
                        best_net = Some(*net);
                    }
                }
            }

            if let Some(net) = best_net {
                let want = remaining.min(best_cap);
                let trips_s = want / 4.0;
                let watts = trips_s * (best_dist * ROBOT_ROUND_TRIP_FACTOR) * ROBOT_ENERGY_PER_TILE_J;
                *bot_flight_watts_per_net.entry(net).or_insert(0.0) += watts;
                bot_demand_per_net.entry(net).or_default().push(want);
                per_demand_bot_alloc.push((net, want, best_dist));
            }
        }
    }

    // Apply empirical 2.0 MW/roboport charging cap per connected roboport network!
    let mut rp_count_by_net: HashMap<usize, f64> = HashMap::new();
    for i in 0..roboports.len() {
        let root = uf_find(&mut rp_parent, i);
        *rp_count_by_net.entry(root).or_insert(0.0) += 1.0;
    }

    let mut max_charge_util = 0.0f64;
    let mut total_charging_kw = 0.0f64;
    for (net, watts) in &bot_flight_watts_per_net {
        let rps = rp_count_by_net.get(net).copied().unwrap_or(0.0);
        let cap_w = rps * ROBOPORT_CHARGING_CAPACITY_W;
        let util = if cap_w > 0.0 { watts / cap_w } else { f64::INFINITY };
        if util > max_charge_util {
            max_charge_util = util;
        }
        let scale = if util > 1.0 { 1.0 / util } else { 1.0 };
        total_charging_kw += (watts * scale) * 1e-3;
        if let Some(wants) = bot_demand_per_net.get(net) {
            for &w_ips in wants {
                let delivered = w_ips * scale;
                total_bot_ips += delivered;
                total_deliv_ips += delivered;
            }
        }
    }
    let _ = per_demand_bot_alloc;

    let item_throughput_pct = if total_req_ips <= 0.0 {
        100.0
    } else {
        (100.0 * total_deliv_ips / total_req_ips).clamp(0.0, 100.0)
    };

    // 5. Added overhead (entities, tiles, power).
    let added_entities = routed.len().saturating_sub(problem.base_layout.len());
    let mut base_inc = IncrementalLayout::from_layout(protos.clone(), problem.base_layout.clone())
        .expect("base layout valid");
    let base_tiles = base_inc.report().occupied_tiles;
    let added_tiles = report.occupied_tiles.saturating_sub(base_tiles);

    let added_power_kw = (roboports.len() as f64) * (ROBOPORT_BASE_POWER_W * 1e-3)
        + total_charging_kw
        + (inserters.len() as f64) * 1.0;

    // 6. Composite deterministic score [0..100]:
    // - If seed is mutated or geometry invalid: severe penalty (capped at <= 25 pts).
    // - Otherwise:
    //   * 20 pts: hard validity (0 collisions, 0 mixing, internal power, 2x2 roboport gap)
    //   * 35 pts: fluid network satisfaction (0..35)
    //   * 35 pts: physical item throughput delivered (0..35)
    //   *  5 pts: tile compactness bonus (fewer added tiles relative to free area)
    //   *  5 pts: speed & power efficiency bonus (faster routing & lower added power)
    let geometry_valid = seed_preserved && violations.is_empty();
    let free_tiles = ((w * h) as u64).saturating_sub(base_tiles).max(1);
    let tile_ratio = (added_tiles as f64) / (free_tiles as f64);
    let compactness_pts = 5.0 * (1.0 - tile_ratio.min(1.0)).max(0.0);
    let speed_pts = 2.5 * (1.0 / (1.0 + route_ms / 25.0));
    let power_pts = 2.5 * (1.0 / (1.0 + added_power_kw / 1000.0));

    let raw_score = 20.0
        + 0.35 * fluid_sat_pct
        + 0.35 * item_throughput_pct
        + compactness_pts
        + speed_pts
        + power_pts;

    let score = if !seed_preserved {
        0.0
    } else if !geometry_valid {
        (0.25 * (0.5 * fluid_sat_pct + 0.5 * item_throughput_pct)).min(25.0)
    } else {
        raw_score
    };

    ScenarioGrade {
        scenario_id: problem.scenario_id.clone(),
        seed_preserved,
        geometry_valid,
        violations,
        fluid_nets_total: problem.fluid_demands.len(),
        fluid_nets_satisfied,
        fluid_sat_pct,
        fluid_mixed_systems: fluid_report.mixed_systems.len(),
        item_demands_total: problem.item_demands.len(),
        item_required_ips: total_req_ips,
        item_delivered_ips: total_deliv_ips,
        item_throughput_pct,
        min_demand_fraction: (item_throughput_pct / 100.0).clamp(0.0, 1.0),
        bottleneck_demand: None,
        di_ips: total_di_ips,
        belt_ips: total_belt_ips,
        bot_ips: total_bot_ips,
        bot_charging_utilization: max_charge_util,
        bot_loaded_flight_tiles: 0.0,
        added_entities,
        added_tiles,
        added_power_kw,
        route_ms,
        score,
    }
}
