//! Strict conserved physical route verifier for factory layouts (`verify_factory_routes`).
//!
//! Enforces Factorio 2.1.25 transport physics without magic external sources:
//! - External solid imports come ONLY from `cargo-wagon` entities with matching `cargo`
//!   unloaded via powered, explicitly filtered inserters into `passive-provider-chest`s
//!   (or directly onto belts). Boundary belts and empty/unfed chests supply 0.
//! - Layer-separated indexing so rails never clobber rolling-stock pickup tiles.
//! - Conserved capacities across ALL demands on every inserter, belt lane, splitter port,
//!   chest interface, and roboport network.
//! - Lane-level (left/right) directed belt graph with head-on rejection, true bends vs
//!   side-loading, underground hood masks, lane-preserving splitters, and single-item
//!   lane purity.
//! - Realistic belt drop (single-lane capped) and pickup rates.
//! - Logistics robots require nonzero `robots` in connected roboports, matching `requests`
//!   on requester/buffer chests, no buffer->requester/buffer->buffer shortcuts, and enforce
//!   both fleet cycle-time capacity and 2.0 MW/roboport charging capacity with
//!   capacity-weighted distances.
//! - Reports exact per-demand `min_demand_fraction` and `bottleneck_demand`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use factorio_eval::logistics::{
    ROBOPORT_BASE_POWER_W, ROBOPORT_CHARGING_CAPACITY_W, ROBOT_BASE_SPEED_TILES_PER_S,
    ROBOT_ENERGY_PER_TILE_J, WORKER_ROBOT_CARGO_L3, WORKER_ROBOT_SPEED_BONUS_L5,
};
use factorio_layout::fluid::analyze_fluids;
use factorio_layout::geometry::{cardinal_vector, Direction, Rect};
use factorio_layout::layout::{EntityId, MAX_FLUIDBOXES};
use factorio_layout::{IncrementalLayout, Layer, Layout, ProtoTable, Role};

use super::{
    belt_tier_and_ips, inserter_pickup_drop, inserter_throughput_ips, underground_belt_max_dist,
    RoutingProblem, ScenarioGrade, UNDERGROUND_OUTPUT_TAG,
};

const EPS: f64 = 1e-9;
const INF: f64 = 1e12;
/// 50 J/tick flight drain = 3,000 W while airborne (Factorio 2.1.25 logistic-robot prototype).
const ROBOT_FLIGHT_DRAIN_W: f64 = 3_000.0;
/// Single roboport charging pad power (500 kW).
const ROBOPORT_PAD_POWER_W: f64 = 500_000.0;
/// Robot speed with worker-robots-speed 5 (+240% => 10.2 tiles/s).
const ROBOT_SPEED_TILES_PER_S: f64 =
    ROBOT_BASE_SPEED_TILES_PER_S * (1.0 + WORKER_ROBOT_SPEED_BONUS_L5);

#[inline]
fn opposite_dir(d: Direction) -> Direction {
    (d + 8) % 16
}

/// Which lane (`0` = left, `1` = right relative to belt travel direction) an inserter at
/// `ins_pos` drops onto at `belt_pos` moving in `belt_dir`.
///
/// In Factorio 2.1, perpendicular inserters drop onto the far lane; parallel inserters
/// drop onto the right lane (lane 1).
#[inline]
fn drop_lane_for_inserter(ins_pos: (i32, i32), belt_pos: (i32, i32), belt_dir: Direction) -> u8 {
    let (bdx, bdy) = cardinal_vector(belt_dir);
    let rx = belt_pos.0 - ins_pos.0;
    let ry = belt_pos.1 - ins_pos.1;
    // Right-hand vector of belt travel direction is (-bdy, bdx).
    let side = rx * (-bdy) + ry * bdx;
    if side < 0 {
        0
    } else {
        1
    }
}

#[inline]
fn inserter_allows_item(filters: &[String], item: &str, require_explicit: bool) -> bool {
    if require_explicit {
        !filters.is_empty() && filters.iter().any(|f| f == item)
    } else {
        filters.is_empty() || filters.iter().any(|f| f == item)
    }
}

#[inline]
fn has_cargo(cargo: &[(String, u32)], item: &str) -> bool {
    cargo.iter().any(|(k, q)| k == item && *q > 0)
}

#[inline]
fn has_request(requests: &[(String, u32)], item: &str) -> bool {
    requests.iter().any(|(k, q)| k == item && *q > 0)
}

#[inline]
fn is_strict_provider_chest(name: &str) -> bool {
    name == "passive-provider-chest"
        || name == "active-provider-chest"
        || name == "storage-chest"
}

#[inline]
fn is_requester_chest(name: &str) -> bool {
    name == "requester-chest" || name == "buffer-chest"
}

// ---------------------------------------------------------------------------
// Dinic max-flow engine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Edge {
    to: usize,
    rev: usize,
    cap: f64,
    init_cap: f64,
}

struct Dinic {
    adj: Vec<Vec<Edge>>,
}

impl Dinic {
    fn new(n: usize) -> Self {
        Self {
            adj: vec![Vec::new(); n],
        }
    }

    fn add_node(&mut self) -> usize {
        let id = self.adj.len();
        self.adj.push(Vec::new());
        id
    }

    /// Add directed edge `u -> v` with capacity `cap`. Returns `(u, edge_idx)` for reading flow.
    fn add_edge(&mut self, u: usize, v: usize, cap: f64) -> (usize, usize) {
        let idx = self.adj[u].len();
        let rev = self.adj[v].len();
        self.adj[u].push(Edge {
            to: v,
            rev,
            cap,
            init_cap: cap,
        });
        self.adj[v].push(Edge {
            to: u,
            rev: idx,
            cap: 0.0,
            init_cap: 0.0,
        });
        (u, idx)
    }

    #[inline]
    fn edge_flow(&self, handle: (usize, usize)) -> f64 {
        let e = &self.adj[handle.0][handle.1];
        (e.init_cap - e.cap).max(0.0)
    }

    fn max_flow(&mut self, s: usize, t: usize) -> f64 {
        let n = self.adj.len();
        let mut level = vec![-1i32; n];
        let mut total = 0.0f64;
        loop {
            level.fill(-1);
            level[s] = 0;
            let mut q = VecDeque::new();
            q.push_back(s);
            while let Some(u) = q.pop_front() {
                for e in &self.adj[u] {
                    if e.cap > EPS && level[e.to] < 0 {
                        level[e.to] = level[u] + 1;
                        q.push_back(e.to);
                    }
                }
            }
            if level[t] < 0 {
                break;
            }
            let mut ptr = vec![0usize; n];
            loop {
                let pushed = self.dfs(s, t, INF, &level, &mut ptr);
                if pushed <= EPS {
                    break;
                }
                total += pushed;
            }
        }
        total
    }

    fn dfs(&mut self, u: usize, t: usize, pushed: f64, level: &[i32], ptr: &mut [usize]) -> f64 {
        if u == t || pushed <= EPS {
            return pushed;
        }
        while ptr[u] < self.adj[u].len() {
            let i = ptr[u];
            let (to, cap, rev) = {
                let e = &self.adj[u][i];
                (e.to, e.cap, e.rev)
            };
            if level[to] == level[u] + 1 && cap > EPS {
                let tr = self.dfs(to, t, pushed.min(cap), level, ptr);
                if tr > EPS {
                    self.adj[u][i].cap -= tr;
                    self.adj[to][rev].cap += tr;
                    return tr;
                }
            }
            ptr[u] += 1;
        }
        0.0
    }
}

// ---------------------------------------------------------------------------
// Internal indexing structs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct BeltTile {
    tier: u8,
    ips: f64,
    dir: Direction,
    is_ug: bool,
    ug_max: Option<i32>,
    is_out: bool,
}

#[derive(Clone, Copy)]
struct SplitterInfo {
    ips: f64,
    dir: Direction,
    rect: Rect,
}

#[derive(Clone)]
struct InserterInfo {
    id: EntityId,
    pos: (i32, i32),
    pick: (i32, i32),
    drop: (i32, i32),
    max_ips: f64,
    filters: Vec<String>,
}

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

/// Reject outward edge-facing belts/underground outputs/splitters whose target
/// tile in an adjacent 2x2 stamp copy holds a belt facing head-on or perpendicular
/// (side-load/mixed-lane seam collision).
fn cross_seam_belt_violations(layout: &Layout, protos: &ProtoTable) -> Vec<String> {
    let w = layout.width;
    let h = layout.height;
    if w <= 0 || h <= 0 {
        return Vec::new();
    }
    let mut tiles: BTreeMap<(i32, i32), (Direction, bool)> = BTreeMap::new();
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let Some(_) = belt_tier_and_ips(name) else { continue };
        let rect = layout.rect(protos, id);
        let dir = layout.dir(id);
        let is_splitter = name.contains("splitter");
        let is_ug_out = name.contains("underground") && (layout.tag(id) & UNDERGROUND_OUTPUT_TAG) != 0;
        if name.contains("underground") && !is_ug_out {
            // Underground inputs go under the surface; they do not emit forward.
            for (tx, ty) in rect.tiles() {
                tiles.insert((tx, ty), (dir, true));
            }
            continue;
        }
        for (tx, ty) in rect.tiles() {
            tiles.insert((tx, ty), (dir, is_splitter));
        }
    }
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let offsets = [(0i32, 0i32), (w, 0), (0, h), (w, h)];
    for &(ox, oy) in &offsets {
        let copy_x = ox / w;
        let copy_y = oy / h;
        for (&(sx, sy), &(dir, _)) in &tiles {
            let (dx, dy) = cardinal_vector(dir);
            let (tx, ty) = (sx + dx, sy + dy);
            let (gx, gy) = (ox + tx, oy + ty);
            if gx < 0 || gy < 0 || gx >= 2 * w || gy >= 2 * h {
                continue;
            }
            let ncx = gx.div_euclid(w);
            let ncy = gy.div_euclid(h);
            if ncx == copy_x && ncy == copy_y {
                continue; // intra-stamp edge handled by the lane graph
            }
            let nx = gx.rem_euclid(w);
            let ny = gy.rem_euclid(h);
            let Some(&(ndir, _)) = tiles.get(&(nx, ny)) else { continue };
            let kind = if ndir == opposite_dir(dir) {
                "head_on"
            } else if ndir != dir {
                "side_load"
            } else {
                continue;
            };
            let key = format!("cross_seam_{kind}_belt:{sx},{sy}->{nx},{ny}");
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
    }
    out
}

/// Strict conserved physical verification of a routed factory `Layout`.
///
/// Same parameters and return type as [`super::verify_routed_layout`], intended for
/// full factory validation (no magic external supplies, conserved capacities across all
/// demands, lane-level belt/underground/splitter physics, requester filters, robot fleet
/// & charging caps, and exact per-demand `min_demand_fraction`).
pub fn verify_factory_routes(
    problem: &RoutingProblem<'_>,
    routed: &Layout,
    route_ms: f64,
) -> ScenarioGrade {
    let protos = problem.protos;
    let w = problem.base_layout.width;
    let h = problem.base_layout.height;

    let mut violations = Vec::new();

    // 1. Check stamp dimensions unchanged and all seed entities preserved intact (incl. tag).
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
                || a.tag != b.tag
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
        violations.push(format!("collisions:{}", report.conflict_tiles));
    }
    if report.out_of_bounds > 0 {
        violations.push(format!("out_of_bounds:{}", report.out_of_bounds));
    }
    if report.rail_misaligned > 0 {
        violations.push(format!("rail_misaligned:{}", report.rail_misaligned));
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

    // Seam collision check: outward edge belts/undergrounds/splitters must not
    // feed head-on or side-load into a belt in the neighbouring 2x2 copy.
    for msg in cross_seam_belt_violations(routed, protos) {
        violations.push(msg);
    }

    // 3. Physical fluid verification (exact connected fluid components + no fluid mixing).
    let fluid_report = analyze_fluids(protos, routed);
    if !fluid_report.mixed_systems.is_empty() {
        violations.push(format!("fluid_mixing:{}", fluid_report.mixed_systems.len()));
    }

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
    for &((ea, fa), (eb, fb)) in &fluid_report.connections {
        let na = get_node((ea, fa), &mut uf_idx, &mut uf_parent);
        let nb = get_node((eb, fb), &mut uf_idx, &mut uf_parent);
        uf_union(&mut uf_parent, na, nb);
    }

    let mut boundary_components: HashSet<usize> = HashSet::new();
    let mut boundary_nodes: Vec<usize> = Vec::new();
    for id in routed.ids() {
        let p = protos.get(routed.proto(id));
        if p.name == "pipe" || p.name == "pipe-to-ground" {
            let (x, y) = routed.pos(id);
            if x == 0 || x == w - 1 || y == 0 || y == h - 1 {
                let node = get_node((id, 0), &mut uf_idx, &mut uf_parent);
                let root = uf_find(&mut uf_parent, node);
                boundary_components.insert(root);
                boundary_nodes.push(node);
            }
        }
    }
    for fd in &problem.fluid_demands {
        for ep in &fd.endpoints {
            if routed.is_alive(ep.0) && (ep.1 as usize) < MAX_FLUIDBOXES {
                get_node(*ep, &mut uf_idx, &mut uf_parent);
            }
        }
    }

    // Directed fluid graph: ordinary pipe links are bidirectional, while a pump
    // only conducts from its input fluidbox (0) to its output fluidbox (1).
    let mut dir_adj: Vec<Vec<usize>> = vec![Vec::new(); uf_parent.len()];
    for &((ea, fa), (eb, fb)) in &fluid_report.connections {
        let na = uf_idx[&(ea, fa)];
        let nb = uf_idx[&(eb, fb)];
        if ea == eb && protos.get(routed.proto(ea)).name == "pump" {
            // Pump flow runs from its output fluidbox (1) to input (0) in the
            // entity's north-oriented port layout; rotation preserves the
            // geometry, so a reversed pump blocks producer -> consumer paths.
            if fa == 0 && fb == 1 {
                dir_adj[nb].push(na);
            } else if fb == 0 && fa == 1 {
                dir_adj[na].push(nb);
            }
        } else {
            dir_adj[na].push(nb);
            dir_adj[nb].push(na);
        }
    }
    let reach_from = |starts: &[usize]| -> Vec<bool> {
        let mut seen = vec![false; dir_adj.len()];
        let mut q = VecDeque::new();
        for &s in starts {
            if !seen[s] {
                seen[s] = true;
                q.push_back(s);
            }
        }
        while let Some(u) = q.pop_front() {
            for &v in &dir_adj[u] {
                if !seen[v] {
                    seen[v] = true;
                    q.push_back(v);
                }
            }
        }
        seen
    };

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
                if !routed.is_alive(ep.0) || (ep.1 as usize) >= MAX_FLUIDBOXES {
                    ok = false;
                    break;
                }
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
                ok = root_opt
                    .map(|r| boundary_components.contains(&r))
                    .unwrap_or(false);
            }
            // Directed producer/boundary -> consumer reachability through pumps.
            if ok {
                let fluid_name = match fd.fluid_id {
                    1 => Some("water"),
                    2 => Some("crude-oil"),
                    3 => Some("heavy-oil"),
                    4 => Some("light-oil"),
                    5 => Some("petroleum-gas"),
                    6 => Some("lubricant"),
                    7 => Some("sulfuric-acid"),
                    _ => None,
                };
                let mut producers: Vec<usize> = Vec::new();
                let mut consumers: Vec<usize> = Vec::new();
                if let Some(fluid_name) = fluid_name {
                    for &ep in &fd.endpoints {
                        let Some(&node) = uf_idx.get(&ep) else { continue };
                        let Some(rdef) = routed.recipe(ep.0).and_then(|rid| problem.recipes.get(rid)) else {
                            continue;
                        };
                        if rdef.results.iter().any(|(n, _)| n == fluid_name) {
                            producers.push(node);
                        }
                        if rdef.ingredients.iter().any(|(n, _)| n == fluid_name) {
                            consumers.push(node);
                        }
                    }
                }
                producers.sort_unstable();
                producers.dedup();
                consumers.sort_unstable();
                consumers.dedup();
                if !consumers.is_empty() {
                    if fd.requires_boundary_port {
                        let root = root_opt;
                        let sources: Vec<usize> = boundary_nodes
                            .iter()
                            .copied()
                            .filter(|&n| Some(uf_find(&mut uf_parent, n)) == root)
                            .collect();
                        if sources.is_empty() {
                            ok = false;
                        } else {
                            let seen = reach_from(&sources);
                            if consumers.iter().any(|&c| !seen[c]) {
                                ok = false;
                            }
                        }
                    } else if !producers.is_empty() {
                        for &p in &producers {
                            let seen = reach_from(&[p]);
                            if consumers.iter().any(|&c| !seen[c]) {
                                ok = false;
                                break;
                            }
                        }
                    }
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

    // 4. Layer-separated physical entity indexing.
    // Separate `wagon_tile` from ground `tile_entity` so rails never clobber wagons.
    let mut tile_entity: HashMap<(i32, i32), EntityId> = HashMap::with_capacity(routed.len() * 2);
    let mut wagon_tile: HashMap<(i32, i32), EntityId> = HashMap::new();
    let mut roboports: Vec<(EntityId, Rect, u32)> = Vec::new();
    let mut inserters: Vec<InserterInfo> = Vec::new();
    let mut belts: BTreeMap<(i32, i32), BeltTile> = BTreeMap::new();
    let mut splitters: BTreeMap<EntityId, SplitterInfo> = BTreeMap::new();
    let mut splitter_tile: HashMap<(i32, i32), EntityId> = HashMap::new();

    for id in routed.ids() {
        let p = protos.get(routed.proto(id));
        let rect = routed.rect(protos, id);
        let powered = !p.powered || report.power_cover.get(id as usize).copied().unwrap_or(0) > 0;
        let name = p.name.as_str();

        if name == "cargo-wagon" {
            for ty in rect.y0..rect.y1 {
                for tx in rect.x0..rect.x1 {
                    wagon_tile.insert((tx, ty), id);
                }
            }
            continue;
        }
        // Skip rails and locomotives from ground pickup/drop layer so they never overwrite
        // wagons or adjacent ground entities.
        if p.layer == Layer::Rail || p.layer == Layer::None {
            continue;
        }

        for ty in rect.y0..rect.y1 {
            for tx in rect.x0..rect.x1 {
                tile_entity.insert((tx, ty), id);
            }
        }

        if let Role::Roboport {
            logistic_expand, ..
        } = p.role
        {
            if powered {
                let lrect = Rect {
                    x0: rect.x0 - logistic_expand,
                    y0: rect.y0 - logistic_expand,
                    x1: rect.x1 + logistic_expand,
                    y1: rect.y1 + logistic_expand,
                };
                let bots = routed.logistics(id).robots;
                roboports.push((id, lrect, bots));
            }
        } else if name == "inserter"
            || name == "fast-inserter"
            || name == "long-handed-inserter"
            || name == "bulk-inserter"
        {
            if powered {
                let pos = routed.pos(id);
                let (pick, drop) = inserter_pickup_drop(name, pos.0, pos.1, routed.dir(id));
                let max_ips = inserter_throughput_ips(name);
                let filters = routed.logistics(id).filters.clone();
                inserters.push(InserterInfo {
                    id,
                    pos,
                    pick,
                    drop,
                    max_ips,
                    filters,
                });
            }
        } else if let Some((tier, ips)) = belt_tier_and_ips(name) {
            if name.contains("splitter") {
                splitters.insert(
                    id,
                    SplitterInfo {
                        ips,
                        dir: routed.dir(id),
                        rect,
                    },
                );
                for ty in rect.y0..rect.y1 {
                    for tx in rect.x0..rect.x1 {
                        splitter_tile.insert((tx, ty), id);
                    }
                }
            } else {
                let (x, y) = routed.pos(id);
                let ug = underground_belt_max_dist(name);
                let is_out = ug.is_some() && (routed.tag(id) & UNDERGROUND_OUTPUT_TAG) != 0;
                belts.insert(
                    (x, y),
                    BeltTile {
                        tier,
                        ips,
                        dir: routed.dir(id),
                        is_ug: ug.is_some(),
                        ug_max: ug,
                        is_out,
                    },
                );
            }
        }
    }

    // Build connected roboport networks (50x50 logistic zones touching or overlapping).
    let mut rp_parent: Vec<usize> = (0..roboports.len()).collect();
    for i in 0..roboports.len() {
        for j in (i + 1)..roboports.len() {
            let a = roboports[i].1;
            let b = roboports[j].1;
            if a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0 {
                uf_union(&mut rp_parent, i, j);
            }
        }
    }
    let mut net_rp_count: HashMap<usize, f64> = HashMap::new();
    let mut net_robot_count: HashMap<usize, u32> = HashMap::new();
    for (i, &(_, _, bots)) in roboports.iter().enumerate() {
        let root = uf_find(&mut rp_parent, i);
        *net_rp_count.entry(root).or_insert(0.0) += 1.0;
        *net_robot_count.entry(root).or_insert(0) += bots;
    }
    let chest_rp_net = |x: i32, y: i32, par: &mut [usize]| -> Option<usize> {
        for (i, &(_, lr, _)) in roboports.iter().enumerate() {
            if x >= lr.x0 && x < lr.x1 && y >= lr.y0 && y < lr.y1 {
                return Some(uf_find(par, i));
            }
        }
        None
    };

    // 5. Build exact lane-level directed belt + underground + splitter adjacency.
    // Helper: does tile `from` output a surface belt stream in direction `expected_dir`?
    let feeds_forward = |from: (i32, i32), expected_dir: Direction| -> bool {
        if let Some(bt) = belts.get(&from) {
            if bt.is_ug && !bt.is_out {
                return false; // underground input goes underground, not forward on surface
            }
            return bt.dir == expected_dir;
        }
        if let Some(&sid) = splitter_tile.get(&from) {
            return splitters[&sid].dir == expected_dir;
        }
        false
    };

    // Determine which normal belt tiles are true 90-degree bends (no rear feed, single side feed).
    let mut true_bends: HashSet<(i32, i32)> = HashSet::new();
    for (&(vx, vy), bt) in &belts {
        if bt.is_ug {
            continue; // underground belts never bend
        }
        let (vdx, vdy) = cardinal_vector(bt.dir);
        let rear_feeds = feeds_forward((vx - vdx, vy - vdy), bt.dir);
        if rear_feeds {
            continue;
        }
        // Left neighbor is at (vx + vdy, vy - vdx), feeding RIGHT-ward = dir (bt.dir + 4) % 16?
        // Check: for EAST (4, vec (1,0)): left is NORTH (0,-1), feeding SOUTH (8, vec (0,1)).
        // For dir d, right-turn dir is (d + 4) % 16, left-turn dir is (d + 12) % 16.
        let left_dir_into_v = (bt.dir + 4) % 16;
        let right_dir_into_v = (bt.dir + 12) % 16;
        let (ldx, ldy) = cardinal_vector(left_dir_into_v);
        let (rdx, rdy) = cardinal_vector(right_dir_into_v);
        let left_feeds = feeds_forward((vx - ldx, vy - ldy), left_dir_into_v);
        let right_feeds = feeds_forward((vx - rdx, vy - rdy), right_dir_into_v);
        if left_feeds ^ right_feeds {
            true_bends.insert((vx, vy));
        }
    }

    // Directed lane edges: ((u_tile, u_lane), (v_tile, v_lane)).
    let mut lane_edges: Vec<(((i32, i32), u8), ((i32, i32), u8))> = Vec::new();

    let emit_surface_step = |u: (i32, i32),
                             u_dir: Direction,
                             out: &mut Vec<(((i32, i32), u8), ((i32, i32), u8))>| {
        let (udx, udy) = cardinal_vector(u_dir);
        let v = (u.0 + udx, u.1 + udy);
        if let Some(vt) = belts.get(&v) {
            if vt.dir == opposite_dir(u_dir) {
                // Head-on collision: no transfer!
                return;
            }
            if vt.dir == u_dir {
                if vt.is_ug && vt.is_out {
                    // Cannot feed rear of underground output!
                    return;
                }
                out.push(((u, 0), (v, 0)));
                out.push(((u, 1), (v, 1)));
            } else {
                // Perpendicular entry into `v`.
                let (vdx, vdy) = cardinal_vector(vt.dir);
                // Side of `v` that `u` enters: u_dir dot v_right > 0 => entering from left (lane 0).
                let side = udx * (-vdy) + udy * vdx;
                let near_lane: u8 = if side > 0 { 0 } else { 1 };
                if true_bends.contains(&v) {
                    // True bend preserves both lanes.
                    out.push(((u, 0), (v, 0)));
                    out.push(((u, 1), (v, 1)));
                } else if vt.is_ug {
                    // Underground hood blocks one of `u`'s two lanes.
                    let (urx, ury) = (-udy, udx); // right side of u (lane 1)
                    let dot = urx * vdx + ury * vdy;
                    let open_lane: u8 = if vt.is_out {
                        // Output: front half open, back half hooded.
                        if dot > 0 { 1 } else { 0 }
                    } else {
                        // Input: back half open, front half hooded.
                        if dot > 0 { 0 } else { 1 }
                    };
                    out.push(((u, open_lane), (v, near_lane)));
                } else {
                    // Normal belt side-load: both lanes of `u` merge into `v`'s single near lane.
                    out.push(((u, 0), (v, near_lane)));
                    out.push(((u, 1), (v, near_lane)));
                }
            }
        } else if let Some(&sid) = splitter_tile.get(&v) {
            let sp = splitters[&sid];
            if sp.dir == u_dir {
                // Same-direction rear entry into splitter half.
                out.push(((u, 0), (v, 0)));
                out.push(((u, 1), (v, 1)));
            }
        }
    };

    for (&u, bt) in &belts {
        if bt.is_ug && !bt.is_out {
            // Underground input: pair with first matching same-tier, same-dir underground.
            let (dx, dy) = cardinal_vector(bt.dir);
            let max_d = bt.ug_max.unwrap_or(5);
            for dist in 1..=max_d {
                let v = (u.0 + dx * dist, u.1 + dy * dist);
                if let Some(vt) = belts.get(&v) {
                    if vt.is_ug && vt.tier == bt.tier && vt.dir == bt.dir {
                        if vt.is_out {
                            lane_edges.push(((u, 0), (v, 0)));
                            lane_edges.push(((u, 1), (v, 1)));
                        }
                        break;
                    }
                }
            }
        } else {
            emit_surface_step(u, bt.dir, &mut lane_edges);
        }
    }
    for sp in splitters.values() {
        for sy in sp.rect.y0..sp.rect.y1 {
            for sx in sp.rect.x0..sp.rect.x1 {
                emit_surface_step((sx, sy), sp.dir, &mut lane_edges);
            }
        }
    }

    // Helper: belt/splitter tile metadata (ips, dir).
    let belt_or_splitter_info = |tile: (i32, i32)| -> Option<(f64, Direction)> {
        if let Some(bt) = belts.get(&tile) {
            Some((bt.ips, bt.dir))
        } else if let Some(&sid) = splitter_tile.get(&tile) {
            let sp = splitters[&sid];
            Some((sp.ips, sp.dir))
        } else {
            None
        }
    };

    // 6. Conserved resource pools across ALL demands.
    let mut rem_ins_cap: HashMap<EntityId, f64> =
        inserters.iter().map(|ins| (ins.id, ins.max_ips)).collect();
    let mut rem_lane_cap: HashMap<((i32, i32), u8), f64> = HashMap::new();
    for (&tile, bt) in &belts {
        rem_lane_cap.insert((tile, 0), bt.ips * 0.5);
        rem_lane_cap.insert((tile, 1), bt.ips * 0.5);
    }
    for (&tile, &sid) in &splitter_tile {
        let half_ips = splitters[&sid].ips * 0.5;
        rem_lane_cap.insert((tile, 0), half_ips);
        rem_lane_cap.insert((tile, 1), half_ips);
    }
    // At most one item type may occupy a belt/splitter lane (prevents mixed-lane jamming).
    let mut lane_item: HashMap<((i32, i32), u8), String> = HashMap::new();

    // Index inserter endpoints cleanly.
    let mut di_inserters: HashMap<(EntityId, EntityId), Vec<usize>> = HashMap::new();
    let mut prod_to_belt_ins: HashMap<EntityId, Vec<(usize, (i32, i32), u8, f64)>> = HashMap::new();
    let mut belt_to_cons_ins: HashMap<EntityId, Vec<(usize, (i32, i32), f64)>> = HashMap::new();
    let mut prod_to_prov_ins: HashMap<EntityId, Vec<(usize, EntityId, usize, (f64, f64))>> =
        HashMap::new();
    let mut req_to_cons_ins: HashMap<EntityId, Vec<(usize, EntityId, usize, (f64, f64))>> =
        HashMap::new();
    // Wagon unloaders:
    // - wagon -> passive-provider-chest (for bots or chest->belt)
    // - wagon -> belt (if directly belt-unloaded with explicit filter)
    let mut wagon_to_prov_ins: Vec<(usize, EntityId, EntityId, Option<usize>, (f64, f64))> =
        Vec::new();
    let mut wagon_to_belt_ins: Vec<(usize, EntityId, (i32, i32), u8, f64)> = Vec::new();
    let mut chest_to_belt_ins: HashMap<EntityId, Vec<(usize, (i32, i32), u8, f64)>> =
        HashMap::new();

    for (idx, ins) in inserters.iter().enumerate() {
        let pick_wagon = wagon_tile.get(&ins.pick).copied();
        let src_ent = tile_entity.get(&ins.pick).copied();
        let dst_ent = tile_entity.get(&ins.drop).copied();
        let drop_belt = belt_or_splitter_info(ins.drop);
        let pick_belt = belt_or_splitter_info(ins.pick);

        // Wagon unload takes priority on pickup from a cargo-wagon tile.
        if let Some(wid) = pick_wagon {
            if let Some(de) = dst_ent {
                let dp = protos.get(routed.proto(de));
                if dp.name == "passive-provider-chest" {
                    let (cx, cy) = routed.pos(de);
                    let net = chest_rp_net(cx, cy, &mut rp_parent);
                    wagon_to_prov_ins.push((idx, wid, de, net, routed.center(protos, de)));
                }
            } else if let Some((bips, bdir)) = drop_belt {
                let dl = drop_lane_for_inserter(ins.pos, ins.drop, bdir);
                wagon_to_belt_ins.push((idx, wid, ins.drop, dl, bips * 0.5));
            }
            continue;
        }

        if let (Some(se), Some(de)) = (src_ent, dst_ent) {
            if se != de {
                let sp = protos.get(routed.proto(se));
                let dp = protos.get(routed.proto(de));
                if sp.role == Role::Machine && dp.role == Role::Machine {
                    di_inserters.entry((se, de)).or_default().push(idx);
                } else if sp.role == Role::Machine && is_strict_provider_chest(&dp.name) {
                    let (cx, cy) = routed.pos(de);
                    if let Some(net) = chest_rp_net(cx, cy, &mut rp_parent) {
                        prod_to_prov_ins.entry(se).or_default().push((
                            idx,
                            de,
                            net,
                            routed.center(protos, de),
                        ));
                    }
                } else if is_requester_chest(&sp.name) && dp.role == Role::Machine {
                    let (cx, cy) = routed.pos(se);
                    if let Some(net) = chest_rp_net(cx, cy, &mut rp_parent) {
                        req_to_cons_ins.entry(de).or_default().push((
                            idx,
                            se,
                            net,
                            routed.center(protos, se),
                        ));
                    }
                }
            }
        }

        if let (Some(se), Some((bips, bdir))) = (src_ent, drop_belt) {
            let sp = protos.get(routed.proto(se));
            let dl = drop_lane_for_inserter(ins.pos, ins.drop, bdir);
            if sp.role == Role::Machine {
                prod_to_belt_ins
                    .entry(se)
                    .or_default()
                    .push((idx, ins.drop, dl, bips * 0.5));
            } else if sp.name == "passive-provider-chest" {
                chest_to_belt_ins
                    .entry(se)
                    .or_default()
                    .push((idx, ins.drop, dl, bips * 0.5));
            }
        }

        if let (Some((bips, _)), Some(de)) = (pick_belt, dst_ent) {
            if protos.get(routed.proto(de)).role == Role::Machine {
                belt_to_cons_ins
                    .entry(de)
                    .or_default()
                    .push((idx, ins.pick, bips));
            }
        }
    }

    // 7. Per-demand tracking.
    let num_demands = problem.item_demands.len();
    let mut remaining: Vec<f64> = problem
        .item_demands
        .iter()
        .map(|d| d.required_ips.max(0.0))
        .collect();
    let mut delivered: Vec<f64> = vec![0.0; num_demands];
    let mut total_di_ips = 0.0f64;
    let mut total_belt_ips = 0.0f64;
    let mut total_bot_ips = 0.0f64;

    // 7A. Conserved Direct Insertion (proportional split if multiple demands contend for an arm).
    let mut ins_di_contenders: BTreeMap<EntityId, Vec<(usize, f64)>> = BTreeMap::new();
    for (di, dem) in problem.item_demands.iter().enumerate() {
        if remaining[di] <= EPS
            || !dem.allowed.direct_insertion
            || dem.producers.is_empty()
            || dem.consumers.is_empty()
        {
            continue;
        }
        let mut matched_arms: Vec<EntityId> = Vec::new();
        for &pe in &dem.producers {
            for &ce in &dem.consumers {
                if let Some(arm_idxs) = di_inserters.get(&(pe, ce)) {
                    for &ai in arm_idxs {
                        let ins = &inserters[ai];
                        if inserter_allows_item(&ins.filters, &dem.item, false) {
                            matched_arms.push(ins.id);
                        }
                    }
                }
            }
        }
        matched_arms.sort_unstable();
        matched_arms.dedup();
        if !matched_arms.is_empty() {
            let share = remaining[di] / (matched_arms.len() as f64);
            for iid in matched_arms {
                ins_di_contenders.entry(iid).or_default().push((di, share));
            }
        }
    }
    for (iid, contenders) in ins_di_contenders {
        let cap = rem_ins_cap.get(&iid).copied().unwrap_or(0.0);
        if cap <= EPS {
            continue;
        }
        let total_want: f64 = contenders.iter().map(|&(_, w)| w).sum();
        let scale = if total_want > cap {
            cap / total_want
        } else {
            1.0
        };
        let mut used_total = 0.0;
        for (di, want) in contenders {
            let give = (want * scale).min(remaining[di]).min((cap - used_total).max(0.0));
            if give > EPS {
                remaining[di] -= give;
                delivered[di] += give;
                total_di_ips += give;
                used_total += give;
            }
        }
        if let Some(rc) = rem_ins_cap.get_mut(&iid) {
            *rc = (*rc - used_total).max(0.0);
        }
    }

    // 7B. Conserved Lane-Level Belt + Underground + Splitter Max-Flow (grouped by item).
    let mut belt_demands_by_item: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (di, dem) in problem.item_demands.iter().enumerate() {
        if remaining[di] > EPS && dem.allowed.belts && !dem.consumers.is_empty() {
            belt_demands_by_item
                .entry(dem.item.as_str())
                .or_default()
                .push(di);
        }
    }

    for (item, dem_indices) in belt_demands_by_item {
        let mut dinic = Dinic::new(2);
        let src = 0usize;
        let snk = 1usize;

        // Allocate in/out nodes for every belt lane compatible with `item`.
        let mut belt_lane_nodes: HashMap<((i32, i32), u8), (usize, usize, (usize, usize))> =
            HashMap::new();
        for (&tile, _) in &belts {
            for lane in 0u8..2 {
                let key = (tile, lane);
                if let Some(owner) = lane_item.get(&key) {
                    if owner != item {
                        continue;
                    }
                }
                let cap = rem_lane_cap.get(&key).copied().unwrap_or(0.0);
                if cap <= EPS {
                    continue;
                }
                let n_in = dinic.add_node();
                let n_out = dinic.add_node();
                let eh = dinic.add_edge(n_in, n_out, cap);
                belt_lane_nodes.insert(key, (n_in, n_out, eh));
            }
        }

        // Allocate splitter lane hubs + input/output port nodes (preserving lane 0 and lane 1).
        let mut splitter_lane_nodes: HashMap<
            ((i32, i32), u8),
            (usize, usize, (usize, usize), (usize, usize)),
        > = HashMap::new();
        for (&_sid, sp) in &splitters {
            for lane in 0u8..2 {
                let hub = dinic.add_node();
                for sy in sp.rect.y0..sp.rect.y1 {
                    for sx in sp.rect.x0..sp.rect.x1 {
                        let key = ((sx, sy), lane);
                        if let Some(owner) = lane_item.get(&key) {
                            if owner != item {
                                continue;
                            }
                        }
                        let cap = rem_lane_cap.get(&key).copied().unwrap_or(0.0);
                        if cap <= EPS {
                            continue;
                        }
                        let n_in = dinic.add_node();
                        let n_out = dinic.add_node();
                        let eh_in = dinic.add_edge(n_in, hub, cap);
                        let eh_out = dinic.add_edge(hub, n_out, cap);
                        splitter_lane_nodes.insert(key, (n_in, n_out, eh_in, eh_out));
                    }
                }
            }
        }

        let get_in = |k: ((i32, i32), u8)| -> Option<usize> {
            belt_lane_nodes
                .get(&k)
                .map(|v| v.0)
                .or_else(|| splitter_lane_nodes.get(&k).map(|v| v.0))
        };
        let get_out = |k: ((i32, i32), u8)| -> Option<usize> {
            belt_lane_nodes
                .get(&k)
                .map(|v| v.1)
                .or_else(|| splitter_lane_nodes.get(&k).map(|v| v.1))
        };

        // Add all directed lane edges.
        for &(u_key, v_key) in &lane_edges {
            if let (Some(u_out), Some(v_in)) = (get_out(u_key), get_in(v_key)) {
                dinic.add_edge(u_out, v_in, INF);
            }
        }

        let mut ins_edge_handles: Vec<(EntityId, (usize, usize))> = Vec::new();

        // Internal producer sources for `item`.
        let mut prod_budget: BTreeMap<EntityId, f64> = BTreeMap::new();
        let mut has_external_demand = false;
        for &di in &dem_indices {
            let dem = &problem.item_demands[di];
            if dem.producers.is_empty() {
                has_external_demand = true;
            } else {
                for &pe in &dem.producers {
                    *prod_budget.entry(pe).or_insert(0.0) += remaining[di];
                }
            }
        }
        for (pe, budget) in prod_budget {
            let Some(arms) = prod_to_belt_ins.get(&pe) else {
                continue;
            };
            let p_node = dinic.add_node();
            dinic.add_edge(src, p_node, budget);
            for &(ai, drop_tile, drop_lane, lane_cap) in arms {
                let ins = &inserters[ai];
                if !inserter_allows_item(&ins.filters, item, false) {
                    continue;
                }
                let cap = rem_ins_cap
                    .get(&ins.id)
                    .copied()
                    .unwrap_or(0.0)
                    .min(lane_cap);
                if cap <= EPS {
                    continue;
                }
                if let Some(target_in) = get_in((drop_tile, drop_lane)) {
                    let eh = dinic.add_edge(p_node, target_in, cap);
                    ins_edge_handles.push((ins.id, eh));
                }
            }
        }

        // Strict external wagon sources for `item` (ONLY wagon with cargo -> filtered arm).
        if has_external_demand {
            let mut chest_nodes: BTreeMap<EntityId, usize> = BTreeMap::new();
            for &(ai, wid, cid, _net, _pos) in &wagon_to_prov_ins {
                if !has_cargo(&routed.logistics(wid).cargo, item) {
                    continue;
                }
                let ins = &inserters[ai];
                if !inserter_allows_item(&ins.filters, item, true) {
                    continue;
                }
                let cap = rem_ins_cap.get(&ins.id).copied().unwrap_or(0.0);
                if cap <= EPS {
                    continue;
                }
                let c_node = *chest_nodes.entry(cid).or_insert_with(|| dinic.add_node());
                let eh = dinic.add_edge(src, c_node, cap);
                ins_edge_handles.push((ins.id, eh));
            }
            for (cid, c_node) in chest_nodes {
                if let Some(arms) = chest_to_belt_ins.get(&cid) {
                    for &(ai, drop_tile, drop_lane, lane_cap) in arms {
                        let ins = &inserters[ai];
                        if !inserter_allows_item(&ins.filters, item, false) {
                            continue;
                        }
                        let cap = rem_ins_cap
                            .get(&ins.id)
                            .copied()
                            .unwrap_or(0.0)
                            .min(lane_cap);
                        if cap <= EPS {
                            continue;
                        }
                        if let Some(target_in) = get_in((drop_tile, drop_lane)) {
                            let eh = dinic.add_edge(c_node, target_in, cap);
                            ins_edge_handles.push((ins.id, eh));
                        }
                    }
                }
            }
            // Direct wagon -> filtered arm -> belt (if present).
            for &(ai, wid, drop_tile, drop_lane, lane_cap) in &wagon_to_belt_ins {
                if !has_cargo(&routed.logistics(wid).cargo, item) {
                    continue;
                }
                let ins = &inserters[ai];
                if !inserter_allows_item(&ins.filters, item, true) {
                    continue;
                }
                let cap = rem_ins_cap
                    .get(&ins.id)
                    .copied()
                    .unwrap_or(0.0)
                    .min(lane_cap);
                if cap <= EPS {
                    continue;
                }
                if let Some(target_in) = get_in((drop_tile, drop_lane)) {
                    let eh = dinic.add_edge(src, target_in, cap);
                    ins_edge_handles.push((ins.id, eh));
                }
            }
        }

        // Consumer sinks for `item` (share pickup inserter nodes across demands).
        let mut pickup_ins_out: HashMap<EntityId, usize> = HashMap::new();
        let mut demand_sink_edges: Vec<(usize, (usize, usize))> = Vec::new();

        for &di in &dem_indices {
            let dem = &problem.item_demands[di];
            let d_node = dinic.add_node();
            let d_eh = dinic.add_edge(d_node, snk, remaining[di]);
            demand_sink_edges.push((di, d_eh));

            for &ce in &dem.consumers {
                let Some(arms) = belt_to_cons_ins.get(&ce) else {
                    continue;
                };
                for &(ai, pick_tile, belt_ips) in arms {
                    let ins = &inserters[ai];
                    if !inserter_allows_item(&ins.filters, item, false) {
                        continue;
                    }
                    let cap = rem_ins_cap
                        .get(&ins.id)
                        .copied()
                        .unwrap_or(0.0)
                        .min(belt_ips);
                    if cap <= EPS {
                        continue;
                    }
                    let out_node = *pickup_ins_out.entry(ins.id).or_insert_with(|| {
                        let n_in = dinic.add_node();
                        let n_out = dinic.add_node();
                        let eh = dinic.add_edge(n_in, n_out, cap);
                        ins_edge_handles.push((ins.id, eh));
                        for lane in 0u8..2 {
                            if let Some(tile_out) = get_out((pick_tile, lane)) {
                                dinic.add_edge(tile_out, n_in, INF);
                            }
                        }
                        n_out
                    });
                    dinic.add_edge(out_node, d_node, INF);
                }
            }
        }

        // Solve max-flow for `item`.
        let flowed = dinic.max_flow(src, snk);
        if flowed > EPS {
            for (di, eh) in demand_sink_edges {
                let got = dinic.edge_flow(eh).min(remaining[di]);
                if got > EPS {
                    remaining[di] -= got;
                    delivered[di] += got;
                    total_belt_ips += got;
                }
            }
            for (iid, eh) in ins_edge_handles {
                let used = dinic.edge_flow(eh);
                if used > EPS {
                    if let Some(rc) = rem_ins_cap.get_mut(&iid) {
                        *rc = (*rc - used).max(0.0);
                    }
                }
            }
            for (key, (_, _, eh)) in belt_lane_nodes {
                let used = dinic.edge_flow(eh);
                if used > EPS {
                    if let Some(rc) = rem_lane_cap.get_mut(&key) {
                        *rc = (*rc - used).max(0.0);
                    }
                    lane_item.insert(key, item.to_string());
                }
            }
            for (key, (_, _, eh_in, eh_out)) in splitter_lane_nodes {
                let used = dinic.edge_flow(eh_in).max(dinic.edge_flow(eh_out));
                if used > EPS {
                    if let Some(rc) = rem_lane_cap.get_mut(&key) {
                        *rc = (*rc - used).max(0.0);
                    }
                    lane_item.insert(key, item.to_string());
                }
            }
        }
    }

    // 7C. Conserved Logistics Robots (requester filters, robot fleet, capacity-weighted distance,
    //     2.0 MW/roboport charging cap, and strict wagon->filtered-arm->passive-provider imports).
    struct BotAlloc {
        di: usize,
        net: usize,
        ips: f64,
        dist: f64,
    }
    let mut bot_allocs: Vec<BotAlloc> = Vec::new();
    let mut bot_watts_by_net: HashMap<usize, f64> = HashMap::new();
    let mut bot_fleet_by_net: HashMap<usize, f64> = HashMap::new();

    for (di, dem) in problem.item_demands.iter().enumerate() {
        if remaining[di] <= EPS || !dem.allowed.bots || dem.consumers.is_empty() {
            continue;
        }
        let item = dem.item.as_str();

        // Collect available provider inserters per roboport network.
        // Entry: (ins_id, chest_center)
        let mut provs_by_net: BTreeMap<usize, Vec<(EntityId, (f64, f64))>> = BTreeMap::new();
        if dem.producers.is_empty() {
            // Strict external import: ONLY cargo-wagon with cargo -> filtered arm -> passive provider.
            for &(ai, wid, _cid, net_opt, pos) in &wagon_to_prov_ins {
                let Some(net) = net_opt else { continue };
                if net_robot_count.get(&net).copied().unwrap_or(0) == 0 {
                    continue;
                }
                if !has_cargo(&routed.logistics(wid).cargo, item) {
                    continue;
                }
                let ins = &inserters[ai];
                if !inserter_allows_item(&ins.filters, item, true) {
                    continue;
                }
                if rem_ins_cap.get(&ins.id).copied().unwrap_or(0.0) > EPS {
                    provs_by_net.entry(net).or_default().push((ins.id, pos));
                }
            }
        } else {
            for &pe in &dem.producers {
                if let Some(arms) = prod_to_prov_ins.get(&pe) {
                    for &(ai, _cid, net, pos) in arms {
                        if net_robot_count.get(&net).copied().unwrap_or(0) == 0 {
                            continue;
                        }
                        let ins = &inserters[ai];
                        if !inserter_allows_item(&ins.filters, item, false) {
                            continue;
                        }
                        if rem_ins_cap.get(&ins.id).copied().unwrap_or(0.0) > EPS {
                            provs_by_net.entry(net).or_default().push((ins.id, pos));
                        }
                    }
                }
            }
        }

        // Collect available requester inserters per roboport network (requiring matching request!).
        let mut reqs_by_net: BTreeMap<usize, Vec<(EntityId, (f64, f64))>> = BTreeMap::new();
        for &ce in &dem.consumers {
            if let Some(arms) = req_to_cons_ins.get(&ce) {
                for &(ai, cid, net, pos) in arms {
                    if net_robot_count.get(&net).copied().unwrap_or(0) == 0 {
                        continue;
                    }
                    if !has_request(&routed.logistics(cid).requests, item) {
                        continue;
                    }
                    let ins = &inserters[ai];
                    if !inserter_allows_item(&ins.filters, item, false) {
                        continue;
                    }
                    if rem_ins_cap.get(&ins.id).copied().unwrap_or(0.0) > EPS {
                        reqs_by_net.entry(net).or_default().push((ins.id, pos));
                    }
                }
            }
        }

        // Build all same-network (distance, net, prov_ins, req_ins) pairs and match shortest-first
        // for exact capacity-weighted distance!
        let mut pairs: Vec<(f64, usize, EntityId, EntityId)> = Vec::new();
        for (&net, reqs) in &reqs_by_net {
            if let Some(provs) = provs_by_net.get(&net) {
                for &(p_ins, (px, py)) in provs {
                    for &(r_ins, (rx, ry)) in reqs {
                        let dist = ((px - rx).powi(2) + (py - ry).powi(2)).sqrt().max(1.0);
                        pairs.push((dist, net, p_ins, r_ins));
                    }
                }
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)).then(a.3.cmp(&b.3)));

        for (dist, net, p_ins, r_ins) in pairs {
            if remaining[di] <= EPS {
                break;
            }
            let p_cap = rem_ins_cap.get(&p_ins).copied().unwrap_or(0.0);
            let r_cap = rem_ins_cap.get(&r_ins).copied().unwrap_or(0.0);
            let flow = remaining[di].min(p_cap).min(r_cap);
            if flow <= EPS {
                continue;
            }
            *rem_ins_cap.get_mut(&p_ins).unwrap() -= flow;
            *rem_ins_cap.get_mut(&r_ins).unwrap() -= flow;
            remaining[di] -= flow;

            // Exact trip cycle time & energy (calibrated 3.20x loaded hop, 5 kJ/tile + 3 kW flight drain).
            let d_rt = dist * super::ROBOT_ROUND_TRIP_FACTOR;
            let t_fly = d_rt / ROBOT_SPEED_TILES_PER_S;
            let e_trip = d_rt * ROBOT_ENERGY_PER_TILE_J + ROBOT_FLIGHT_DRAIN_W * t_fly;
            let t_chg = e_trip / ROBOPORT_PAD_POWER_W;
            let trips_s = flow / WORKER_ROBOT_CARGO_L3;
            let watts = trips_s * e_trip;
            let robots_needed = trips_s * (t_fly + t_chg);

            *bot_watts_by_net.entry(net).or_insert(0.0) += watts;
            *bot_fleet_by_net.entry(net).or_insert(0.0) += robots_needed;
            bot_allocs.push(BotAlloc { di, net, ips: flow, dist });
        }
    }

    // Enforce both roboport charging cap (2.0 MW/port) and robot fleet cap per network.
    let mut net_scale: BTreeMap<usize, f64> = BTreeMap::new();
    let mut max_charge_util = 0.0f64;
    let mut total_charging_kw = 0.0f64;

    for (&net, &watts) in &bot_watts_by_net {
        let rps = net_rp_count.get(&net).copied().unwrap_or(0.0);
        let cap_w = rps * ROBOPORT_CHARGING_CAPACITY_W;
        let charge_util = if cap_w > EPS {
            watts / cap_w
        } else {
            f64::INFINITY
        };
        if charge_util > max_charge_util {
            max_charge_util = charge_util;
        }
        let fleet_needed = bot_fleet_by_net.get(&net).copied().unwrap_or(0.0);
        let robots_avail = net_robot_count.get(&net).copied().unwrap_or(0) as f64;
        let fleet_util = if robots_avail > EPS {
            fleet_needed / robots_avail
        } else if fleet_needed > EPS {
            f64::INFINITY
        } else {
            0.0
        };
        let util = charge_util.max(fleet_util);
        let scale = if util > 1.0 { 1.0 / util } else { 1.0 };
        total_charging_kw += (watts * scale) * 1e-3;
        net_scale.insert(net, scale);
    }

    let mut bot_dist_num = 0.0f64;
    let mut bot_dist_den = 0.0f64;
    for alloc in bot_allocs {
        let scale = net_scale.get(&alloc.net).copied().unwrap_or(0.0);
        let got = alloc.ips * scale;
        delivered[alloc.di] += got;
        total_bot_ips += got;
        if got > EPS {
            bot_dist_num += got * alloc.dist;
            bot_dist_den += got;
        }
    }
    let bot_loaded_flight_tiles = if bot_dist_den > EPS {
        bot_dist_num / bot_dist_den
    } else {
        0.0
    };

    // 8. Summarize totals and exact per-demand `min_demand_fraction`.
    let total_req_ips: f64 = problem
        .item_demands
        .iter()
        .map(|d| d.required_ips.max(0.0))
        .sum();
    let total_deliv_ips: f64 = delivered.iter().sum();

    let mut min_demand_fraction = 1.0f64;
    let mut bottleneck_demand: Option<String> = None;
    for (di, dem) in problem.item_demands.iter().enumerate() {
        if dem.required_ips > EPS {
            let frac = (delivered[di] / dem.required_ips).clamp(0.0, 1.0);
            if frac < min_demand_fraction {
                min_demand_fraction = frac;
                bottleneck_demand = Some(dem.name.clone());
            }
        }
    }
    if min_demand_fraction >= 1.0 - 1e-9 {
        bottleneck_demand = None;
    }

    let item_throughput_pct = if total_req_ips <= EPS {
        100.0
    } else {
        (100.0 * total_deliv_ips / total_req_ips).clamp(0.0, 100.0)
    };

    // 9. Added overhead (entities, tiles, power) — subtract base layout baseline.
    let added_entities = routed.len().saturating_sub(problem.base_layout.len());
    let mut base_inc = IncrementalLayout::from_layout(protos.clone(), problem.base_layout.clone())
        .expect("base layout valid");
    let base_tiles = base_inc.report().occupied_tiles;
    let added_tiles = report.occupied_tiles.saturating_sub(base_tiles);

    let mut base_rps = 0usize;
    let mut base_ins = 0usize;
    for id in problem.base_layout.ids() {
        let p = protos.get(problem.base_layout.proto(id));
        if matches!(p.role, Role::Roboport { .. }) {
            base_rps += 1;
        } else if matches!(
            p.name.as_str(),
            "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter"
        ) {
            base_ins += 1;
        }
    }
    let added_rps = roboports.len().saturating_sub(base_rps);
    let added_ins = inserters.len().saturating_sub(base_ins);
    let added_power_kw = (added_rps as f64) * (ROBOPORT_BASE_POWER_W * 1e-3)
        + total_charging_kw
        + (added_ins as f64) * 1.0;

    // 10. Composite deterministic score [0..100].
    let geometry_valid = seed_preserved && violations.is_empty();
    let free_tiles = ((w as u64) * (h as u64)).saturating_sub(base_tiles).max(1);
    let tile_ratio = (added_tiles as f64) / (free_tiles as f64);
    let compactness_pts = 5.0 * (1.0 - tile_ratio.min(1.0)).max(0.0);
    let speed_pts = 2.5 * (1.0 / (1.0 + route_ms / 25.0));
    let power_pts = 2.5 * (1.0 / (1.0 + added_power_kw / 1000.0));

    let raw_score = 20.0
        + 0.35 * fluid_sat_pct
        + 0.35 * (min_demand_fraction * 100.0)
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
        min_demand_fraction,
        bottleneck_demand,
        di_ips: total_di_ips,
        belt_ips: total_belt_ips,
        bot_ips: total_bot_ips,
        bot_charging_utilization: max_charge_util,
        bot_loaded_flight_tiles,
        added_entities,
        added_tiles,
        added_power_kw,
        route_ms,
        score,
    }
}
