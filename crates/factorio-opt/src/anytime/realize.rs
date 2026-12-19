//! Deterministic `FactoryGenome -> Layout` realization, then routing + verification.
//! No coordinates are fixed: every rail, machine and beacon position comes from
//! the genome, with spiral nudging when two genes collide.
use factorio_data::Catalog;
use factorio_eval::bridge::RecipeIndex;
use factorio_layout::{EntitySpec, Layout, ProtoTable};

use super::genome::{FactoryGenome, ModuleChoice, StationKind};
use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{build_routing_problem_for_layout, default_machine_for_category, verify_and_evaluate_factory, FactoryGrade};

pub struct Ctx<'a> {
    pub catalog: &'a Catalog,
    pub protos: &'a ProtoTable,
    pub recipes: &'a RecipeIndex,
}

/// Per-tile occupancy. `hard` blocks everything; `keep` blocks machines/beacons
/// (routing room around machines) but not rails.
struct Grid {
    w: i32,
    h: i32,
    hard: Vec<bool>,
}

impl Grid {
    fn new(w: i32, h: i32) -> Self {
        Self { w, h, hard: vec![false; (w * h) as usize] }
    }
    fn free_rect(&self, x: i32, y: i32, rw: i32, rh: i32) -> bool {
        if x < 0 || y < 0 || x + rw > self.w || y + rh > self.h {
            return false;
        }
        (y..y + rh).all(|ty| (x..x + rw).all(|tx| !self.hard[(ty * self.w + tx) as usize]))
    }
    fn mark(&mut self, x: i32, y: i32, rw: i32, rh: i32) {
        for ty in y.max(0)..(y + rh).min(self.h) {
            for tx in x.max(0)..(x + rw).min(self.w) {
                self.hard[(ty * self.w + tx) as usize] = true;
            }
        }
    }
}

pub fn machine_proto<'a>(ctx: &Ctx<'a>, recipe: Option<&str>) -> &'static str {
    match recipe {
        None => "lab",
        Some(r) => default_machine_for_category(ctx.catalog.recipes[r].category.as_deref().unwrap_or("crafting")),
    }
}

pub fn footprint(ctx: &Ctx<'_>, recipe: Option<&str>) -> i32 {
    let pid = ctx.protos.id(machine_proto(ctx, recipe)).unwrap();
    ctx.protos.get(pid).size(0).0
}

/// Spiral search for the nearest free square of side `size` (+`pad` keep-out) to `(x, y)`.
fn spiral(grid: &Grid, x: i32, y: i32, size: i32, pad: i32, max_r: i32) -> Option<(i32, i32)> {
    for r in 0..=max_r {
        for dy in -r..=r {
            for dx in -r..=r {
                if dx.abs() != r && dy.abs() != r {
                    continue;
                }
                let (cx, cy) = (x + dx, y + dy);
                if grid.free_rect(cx - pad, cy - pad, size + 2 * pad, size + 2 * pad) && grid.free_rect(cx, cy, size, size) {
                    return Some((cx, cy));
                }
            }
        }
    }
    None
}

fn module_name(m: ModuleChoice) -> Option<&'static str> {
    match m {
        ModuleChoice::Speed => Some("speed-module-2"),
        ModuleChoice::Efficiency => Some("efficiency-module-2"),
        ModuleChoice::Empty => None,
    }
}

/// Rect reserved for a station (x0, y0, w, h) plus its parked-stop x.
fn station_rect(kind: StationKind, x: i32, y_main: i32) -> (i32, i32, i32, i32) {
    match kind {
        StationKind::PullOffSiding => (x - 1, y_main, 68, 10),
        StationKind::DirectThrough => (x, y_main - 2, 26, 6),
    }
}

/// Place rails, stations, wagons, unload arms and buffer chests. Returns false if a
/// station does not fit (genome rejected rather than silently moved far away).
fn place_rails(g: &FactoryGenome, ctx: &Ctx<'_>, layout: &mut Layout, grid: &mut Grid) -> bool {
    let p = ctx.protos;
    let id = |n: &str| p.id(n).unwrap();
    let w = g.width;
    // Validate station boxes first: inside stamp and mutually disjoint.
    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
    for s in &g.stations {
        let y_main = g.tracks[s.track_idx];
        let r = station_rect(s.kind, s.x, y_main);
        let stop_x = match s.kind {
            StationKind::PullOffSiding => s.x + 42,
            StationKind::DirectThrough => s.x + 22,
        };
        if r.0 < 0 || r.1 < 0 || r.0 + r.2 > w || r.1 + r.3 > g.height || stop_x < 22 || stop_x > w - 4 {
            return false;
        }
        if rects.iter().any(|o| r.0 < o.0 + o.2 && o.0 < r.0 + r.2 && r.1 < o.1 + o.3 && o.1 < r.1 + r.3) {
            return false;
        }
        rects.push(r);
    }
    // Tracks must not overlap each other's station boxes / rails.
    for (i, &ty) in g.tracks.iter().enumerate() {
        for (j, s) in g.stations.iter().enumerate() {
            if s.track_idx != i {
                let r = rects[j];
                if ty + 3 > r.1 && ty - 1 < r.1 + r.3 {
                    return false;
                }
            }
        }
        for &ty2 in &g.tracks[..i] {
            if (ty - ty2).abs() < 4 {
                return false;
            }
        }
    }
    for &ty in &g.tracks {
        for rx in (0..w).step_by(2) {
            layout.insert(p, EntitySpec::new(id("straight-rail"), rx, ty, 4)).unwrap();
        }
        grid.mark(0, ty - 1, w, 4);
    }
    for (s, r) in g.stations.iter().zip(&rects) {
        let y_main = g.tracks[s.track_idx];
        grid.mark(r.0, r.1, r.2, r.3);
        let (x, y_rail) = match s.kind {
            StationKind::PullOffSiding => {
                let sx = s.x;
                let y_side = y_main + 6;
                let mut add = |n: &str, x: i32, y: i32, d: u8| {
                    layout.insert(p, EntitySpec::new(id(n), x, y, d)).unwrap();
                };
                add("curved-rail-a", sx + 1, y_main, 6);
                add("half-diagonal-rail", sx + 8, y_main + 2, 6);
                add("half-diagonal-rail", sx + 12, y_main + 4, 6);
                add("curved-rail-a", sx + 15, y_side, 14);
                for rx in (sx + 20..=sx + 44).step_by(2) {
                    add("straight-rail", rx, y_side, 4);
                }
                add("curved-rail-a", sx + 45, y_side, 4);
                add("half-diagonal-rail", sx + 52, y_main + 4, 4);
                add("half-diagonal-rail", sx + 56, y_main + 2, 4);
                add("curved-rail-a", sx + 59, y_main, 12);
                add("rail-chain-signal", sx - 1, y_main + 2, 12);
                add("rail-signal", sx + 20, y_main + 2, 12);
                add("rail-chain-signal", sx + 44, y_main + 2, 12);
                add("rail-signal", sx + 65, y_main + 2, 12);
                let x = sx + 20;
                add("rail-signal", x + 1, y_side + 2, 12);
                add("rail-chain-signal", x + 24, y_side + 2, 12);
                (x, y_side)
            }
            StationKind::DirectThrough => {
                let x = s.x;
                layout.insert(p, EntitySpec::new(id("rail-signal"), x + 1, y_main + 2, 12)).unwrap();
                layout.insert(p, EntitySpec::new(id("rail-signal"), x + 24, y_main + 2, 12)).unwrap();
                (x, y_main)
            }
        };
        let stop = layout.insert(p, EntitySpec::new(id("train-stop"), x + 22, y_rail + 2, 4)).unwrap();
        layout.logistics_mut(stop).station = Some("Nauvis imports".into());
        for (dx, cargo, arms) in [(10, &s.w1_cargo, s.arms.0), (3, &s.w2_cargo, s.arms.1)] {
            if cargo.is_empty() {
                return false;
            }
            let wagon = layout.insert(p, EntitySpec::new(id("cargo-wagon"), x + dx, y_rail, 4)).unwrap();
            for c in cargo {
                layout.logistics_mut(wagon).cargo.push((c.item.clone(), c.weight));
            }
            // Arms split across cargo items in proportion to weight (at least one each).
            let n = (arms as usize).max(cargo.len()).min(5);
            let total: u32 = cargo.iter().map(|c| c.weight).sum();
            let mut filters: Vec<&str> = cargo.iter().map(|c| c.item.as_str()).collect();
            let mut order: Vec<_> = cargo.iter().collect();
            order.sort_by_key(|c| std::cmp::Reverse(c.weight));
            let mut k = 0;
            while filters.len() < n {
                let c = order[k % order.len()];
                if c.weight * 5 >= total || k >= order.len() {
                    filters.push(c.item.as_str());
                }
                k += 1;
            }
            filters.sort_by_key(|f| cargo.iter().position(|c| c.item == *f));
            for (i, item) in filters.iter().enumerate() {
                let px = x + dx + i as i32;
                let arm = layout.insert(p, EntitySpec::new(id("bulk-inserter"), px, y_rail - 1, 8)).unwrap();
                layout.logistics_mut(arm).filters.push((*item).to_owned());
                layout.insert(p, EntitySpec::new(id("passive-provider-chest"), px, y_rail - 2, 0)).unwrap();
            }
        }
    }
    true
}

/// Realize the unrouted base layout (rails + stations + machines + beacons + power anchors).
/// Also writes resolved coordinates back into the genome so later mutations start from
/// the actual geometry (Lamarckian repair).
pub fn realize_base(g: &mut FactoryGenome, ctx: &Ctx<'_>) -> Option<Layout> {
    g.normalize();
    let p = ctx.protos;
    let mut layout = Layout::new(g.width, g.height);
    let mut grid = Grid::new(g.width, g.height);
    if !place_rails(g, ctx, &mut layout, &mut grid) {
        return None;
    }
    // Power anchors near each corner: the live harness feeds each 2x2 copy from an
    // external pole ring, so one substation must sit within 18 tiles of the edge.
    let sub = p.id("substation").unwrap();
    for (cx, cy) in [(3, 3), (g.width - 5, 3), (3, g.height - 5), (g.width - 5, g.height - 5)] {
        if let Some((x, y)) = spiral(&grid, cx, cy, 2, 0, 8) {
            layout.insert(p, EntitySpec::new(sub, x, y, 0)).unwrap();
            grid.mark(x, y, 2, 2);
        }
    }
    let prod2 = p.module_id("productivity-module-2").unwrap();
    let pad = g.spacing;
    // Machines: hard footprint, plus a keep-out pad checked against existing hard tiles.
    // We mark the machine footprint and a 2-tile dock ring as hard so later machines
    // keep `spacing` and beacons never eat the inserter+chest docks.
    let mut placed = Vec::with_capacity(g.machines.len());
    for m in g.machines.iter_mut() {
        let rname = m.recipe.as_deref();
        let pname = machine_proto(ctx, rname);
        let pid = p.id(pname).unwrap();
        let size = p.get(pid).size(0).0;
        let (x, y) = spiral(&grid, m.x, m.y, size, pad, 60)?;
        m.x = x;
        m.y = y;
        let slots = ctx.catalog.entity(pname).and_then(|e| e.module_slots).unwrap_or(0) as usize;
        let mods: Vec<u8> = match rname {
            None => vec![prod2; slots],
            Some(r) if ctx.catalog.recipes[r].allow_productivity => vec![prod2; slots],
            Some(_) => module_name(m.modules).map(|n| vec![p.module_id(n).unwrap(); slots]).unwrap_or_default(),
        };
        let mut spec = EntitySpec::new(pid, x, y, if size == 3 { m.dir } else { 0 }).with_modules(&mods);
        if let Some(r) = rname {
            spec = spec.with_recipe(ctx.recipes.id(r)?);
        }
        layout.insert(p, spec).ok()?;
        placed.push((x, y, size));
        grid.mark(x, y, size, size);
    }
    // Dock rings become hard only after all machines are in (pad already kept them apart).
    let clear = g.beacon_clear.max(2);
    for &(x, y, s) in &placed {
        grid.mark(x - clear, y - clear, s + 2 * clear, s + 2 * clear);
    }
    let beacon = p.id("beacon").unwrap();
    for b in g.beacons.iter_mut() {
        let Some((x, y)) = spiral(&grid, b.x, b.y, 3, 0, 6) else { continue };
        b.x = x;
        b.y = y;
        let mods: Vec<u8> = module_name(b.modules).map(|n| vec![p.module_id(n).unwrap(); 2]).unwrap_or_default();
        layout.insert(p, EntitySpec::new(beacon, x, y, 0).with_modules(&mods)).ok()?;
        grid.mark(x, y, 3, 3);
    }
    Some(layout)
}

/// Full pipeline: realize, route with the shared production router, verify with the
/// frozen independent verifier.
pub fn evaluate(g: &mut FactoryGenome, ctx: &Ctx<'_>, label: &str) -> Option<(Layout, FactoryGrade)> {
    let base = realize_base(g, ctx)?;
    let allowed = AllowedModes { direct_insertion: g.allow_di, belts: g.allow_belts, bots: true };
    let (problem, _) = build_routing_problem_for_layout(&base, ctx.catalog, ctx.protos, ctx.recipes, allowed)?;
    let mut routed = crate::ProductionRouter.route(&problem).layout;
    scale_live_logistics(&mut routed, ctx, &problem);
    let grade = verify_and_evaluate_factory(label, &routed, ctx.catalog, ctx.protos, ctx.recipes, crate::synth::DEFAULT_MIN_SPM);
    Some((routed, grade))
}

/// Scale requester chest request counts to ~12 seconds of each connected machine's
/// flow (preventing beaconed assemblers from running dry between robot flights) and
/// size roboport fleets proportionally to total bot flow so high-SPM stamps never
/// starve on the router's default 50-robot-per-port seed.
fn scale_live_logistics(
    routed: &mut Layout,
    ctx: &Ctx<'_>,
    problem: &crate::router::RoutingProblem<'_>,
) {
    use std::collections::HashMap;
    use factorio_layout::Role;
    use crate::router::inserter_pickup_drop;

    // Sum per-(consumer, item) required ips from the LP routing demands.
    let mut consumer_ips: HashMap<(factorio_layout::EntityId, &str), f64> = HashMap::new();
    let mut total_ips = 0.0f64;
    for d in &problem.item_demands {
        if d.consumers.is_empty() {
            continue;
        }
        total_ips += d.required_ips;
        let share = d.required_ips / d.consumers.len() as f64;
        for &cid in &d.consumers {
            *consumer_ips.entry((cid, d.item.as_str())).or_default() += share;
        }
    }

    // Map each tile to its entity so we can link requester chests -> inserters -> consumers.
    let mut tile_ent: HashMap<(i32, i32), factorio_layout::EntityId> = HashMap::new();
    let mut roboports = Vec::new();
    for id in routed.ids() {
        let name = ctx.protos.get(routed.proto(id)).name.as_str();
        if name == "roboport" {
            roboports.push(id);
        }
        if matches!(name, "straight-rail" | "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" | "cargo-wagon" | "locomotive") {
            continue;
        }
        for xy in routed.rect(ctx.protos, id).tiles() {
            tile_ent.insert(xy, id);
        }
    }

    // Collect consumer rate per (requester_chest, item).
    let mut req_rate: HashMap<(factorio_layout::EntityId, String), f64> = HashMap::new();
    for id in routed.ids() {
        let aname = ctx.protos.get(routed.proto(id)).name.as_str();
        if !matches!(aname, "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter") {
            continue;
        }
        let (ax, ay) = routed.pos(id);
        let (pick, drop) = inserter_pickup_drop(aname, ax, ay, routed.dir(id));
        let (Some(&src), Some(&dst)) = (tile_ent.get(&pick), tile_ent.get(&drop)) else {
            continue;
        };
        if !matches!(ctx.protos.get(routed.proto(src)).name.as_str(), "requester-chest" | "buffer-chest") {
            continue;
        }
        if ctx.protos.get(routed.proto(dst)).role != Role::Machine {
            continue;
        }
        for (item, _) in &routed.logistics(src).requests {
            if let Some(&rate) = consumer_ips.get(&(dst, item.as_str())) {
                *req_rate.entry((src, item.clone())).or_default() += rate;
            }
        }
    }

    for id in routed.ids().collect::<Vec<_>>() {
        if !matches!(ctx.protos.get(routed.proto(id)).name.as_str(), "requester-chest" | "buffer-chest") {
            continue;
        }
        let mut reqs = routed.logistics(id).requests.clone();
        let mut changed = false;
        for (item, count) in &mut reqs {
            let rate = req_rate.get(&(id, item.clone())).copied().unwrap_or(0.0);
            let want = if item.ends_with("-science-pack") {
                (*count).max(8)
            } else {
                let buffered = (rate * 12.0).ceil() as u32;
                (*count).max(buffered).clamp(2, 400)
            };
            if want > *count {
                *count = want;
                changed = true;
            }
        }
        if changed {
            routed.logistics_mut(id).requests = reqs;
        }
    }

    // Scale roboport robot counts cleanly for higher-SPM stamps (still <= 200 per port).
    if !roboports.is_empty() {
        let desired_total = (total_ips * 4.5).ceil() as u32;
        let per_port = ((desired_total + roboports.len() as u32 - 1) / roboports.len() as u32).clamp(50, 200);
        for rp in roboports {
            routed.logistics_mut(rp).robots = per_port;
        }
    }
}
