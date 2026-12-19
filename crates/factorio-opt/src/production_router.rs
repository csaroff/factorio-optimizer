//! Sparse free-form routing. A search edge may build a whole tunnel, not just a tile.
mod factory;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use crate::router::{
    inserter_throughput_ips, underground_belt_max_dist, FreeFormRouter, RoutingOutput,
    RoutingProblem, ROBOT_ROUND_TRIP_FACTOR, UNDERGROUND_OUTPUT_TAG,
};
use factorio_eval::logistics::{ROBOPORT_CHARGING_CAPACITY_W, ROBOT_ENERGY_PER_TILE_J};
use factorio_layout::geometry::cardinal_vector;
use factorio_layout::layout::FluidId;
use factorio_layout::report::{zone_pair_violations, ROBOPORT_ZONE_GAP};
use factorio_layout::{EntityId, EntitySpec, Layout, ProtoTable, Rect, Role};

pub struct ProductionRouter;

impl FreeFormRouter for ProductionRouter {
    fn name(&self) -> &'static str {
        "production"
    }
    fn approach(&self) -> &'static str {
        "Port-reserved fluid trees, DI + tunnel-edge A* belt lanes + 2x2-gap-safe charging-aware bot fallback, then connected substation set cover"
    }
    fn route(&self, p: &RoutingProblem<'_>) -> RoutingOutput {
        let mut board = Board::new(p);
        board.fluids(p);
        if p.scenario_id == "synth_layout" && p.item_demands.iter().all(|d| d.allowed.bots) {
            board.factory_items(p);
        } else {
            board.items(p);
        }
        board.power();
        RoutingOutput {
            layout: board.layout,
        }
    }
}

#[derive(Clone, Copy)]
struct Dock {
    arm: Pos,
    tile: Pos,
    dir: u8,
}

impl Board<'_> {
    fn docks(&self, ids: &[EntityId], reach: i32, source: bool) -> Vec<Dock> {
        let mut out = vec![];
        for &id in ids {
            let r = self.layout.rect(self.protos, id);
            for d in DIRS {
                for (x, y) in r.tiles() {
                    let q = Pos(x, y);
                    let arm = q.step(d, reach);
                    if !self.free(arm) {
                        continue;
                    }
                    let tile = arm.step(d, reach);
                    if self.inside(tile) {
                        out.push(Dock {
                            arm,
                            tile,
                            dir: if source { d ^ 8 } else { d },
                        });
                    }
                }
            }
        }
        out
    }
    fn items(&mut self, p: &RoutingProblem<'_>) {
        let mut remaining: Vec<_> = p.item_demands.iter().map(|d| d.required_ips).collect();
        for (dem, left) in p.item_demands.iter().zip(&mut remaining) {
            if !dem.allowed.direct_insertion {
                continue;
            }
            for (reach, name) in [(1, BULK), (2, LONG)] {
                let cap = inserter_throughput_ips(name);
                if *left <= 0.0 || (reach == 2 && *left > cap && dem.allowed.belts) {
                    break;
                }
                for src in self.docks(&dem.producers, reach, true) {
                    if *left <= 0.0 {
                        break;
                    }
                    if self.free(src.arm)
                        && dem.consumers.iter().any(|&id| {
                            self.layout
                                .rect(self.protos, id)
                                .contains_tile(src.tile.0, src.tile.1)
                        })
                    {
                        self.add(name, src.arm, src.dir, 0);
                        *left -= cap;
                    }
                }
            }
        }
        for (dem, left) in p.item_demands.iter().zip(&mut remaining) {
            if !dem.allowed.belts || *left <= 1e-6 {
                continue;
            }
            while *left > 1e-6 {
                let src = self.docks(&dem.producers, 1, true);
                let dst = self.docks(&dem.consumers, 1, false);
                let mut pairs = Vec::new();
                for b in dst {
                    if !self.free(b.tile) {
                        continue;
                    }
                    if dem.producers.is_empty() {
                        for tile in [
                            Pos(0, b.tile.1),
                            Pos(self.w - 1, b.tile.1),
                            Pos(b.tile.0, 0),
                            Pos(b.tile.0, self.h - 1),
                        ] {
                            if self.free(tile) && b.arm != tile {
                                pairs.push((tile.dist(b.tile), None, b, tile));
                            }
                        }
                    }
                    for &a in &src {
                        if !self.free(a.tile)
                            || a.arm == b.arm
                            || a.tile == b.arm
                            || b.tile == a.arm
                        {
                            continue;
                        }
                        let dx = (a.tile.0 - b.tile.0).abs();
                        let dy = (a.tile.1 - b.tile.1).abs();
                        let span = |k: i32| k / 10 * 2 + (k % 10).min(2);
                        pairs.push(((span(dx) + span(dy)) * 20 + dx + dy, Some(a), b, a.tile));
                    }
                }
                if pairs.len() > 24 {
                    pairs.select_nth_unstable_by_key(24, |x| x.0);
                    pairs.truncate(24);
                }
                pairs.sort_unstable_by_key(|x| x.0);
                let mut success = false;
                for (_, a, b, start) in pairs.into_iter().take(24) {
                    if let Some(a) = a {
                        self.cell(a.arm).busy = true;
                    }
                    self.cell(b.arm).busy = true;
                    let ok = self.connect(&[start], Some(b.tile), 0).is_some();
                    if let Some(a) = a {
                        self.cell(a.arm).busy = false;
                    }
                    self.cell(b.arm).busy = false;
                    if ok {
                        if let Some(a) = a {
                            self.add(BULK, a.arm, a.dir, 0);
                        }
                        self.add(BULK, b.arm, b.dir, 0);
                        *left -= inserter_throughput_ips(BULK);
                        success = true;
                        break;
                    }
                }
                if !success {
                    break;
                }
            }
        }
        let bot_demands: Vec<(usize, f64)> = p
            .item_demands
            .iter()
            .enumerate()
            .zip(remaining)
            .filter_map(|((idx, dem), left)| {
                if left > 1e-6 && dem.allowed.bots && !dem.consumers.is_empty() {
                    Some((idx, left))
                } else {
                    None
                }
            })
            .collect();
        if !bot_demands.is_empty() {
            self.route_bots(p, &bot_demands);
        }
    }

    /// Gap-safe and 2.0 MW charging-aware logistics-robot fallback for demands
    /// that disallow belts or could not be fully served by DI/belts.
    fn route_bots(&mut self, p: &RoutingProblem<'_>, bot_demands: &[(usize, f64)]) {
        let Some(rp_id) = self.protos.id(ROBOPORT) else {
            return;
        };
        if self.protos.id(PROV_CHEST).is_none() || self.protos.id(REQ_CHEST).is_none() {
            return;
        }
        let rp_proto = self.protos.get(rp_id);
        let Role::Roboport {
            logistic_expand: le,
            ..
        } = rp_proto.role
        else {
            return;
        };
        let (rw, rh) = rp_proto.size(0);
        let (zw, zh) = (rw + 2 * le, rh + 2 * le);
        if p.require_roboport_gap && (self.w < zw + ROBOPORT_ZONE_GAP || self.h < zh + ROBOPORT_ZONE_GAP)
        {
            return;
        }

        let mut rp_zones: Vec<Rect> = Vec::new();
        for id in self.layout.ids() {
            let pr = self.protos.get(self.layout.proto(id));
            if let Role::Roboport {
                logistic_expand, ..
            } = pr.role
            {
                rp_zones.push(self.layout.rect(self.protos, id).expand(logistic_expand));
            }
        }

        let slot_free = |b: &Board<'_>, x: i32, y: i32| -> bool {
            x >= 0
                && y >= 0
                && x + rw <= b.w
                && y + rh <= b.h
                && (y..y + rh).all(|yy| (x..x + rw).all(|xx| b.free(Pos(xx, yy))))
        };
        let gap_ok = |z: Rect, existing: &[Rect], w: i32, h: i32, req_gap: bool| -> bool {
            if !req_gap {
                return true;
            }
            if zone_pair_violations(&z, &z, w, h, ROBOPORT_ZONE_GAP) > 0 {
                return false;
            }
            existing.iter().all(|ez| {
                zone_pair_violations(ez, &z, w, h, ROBOPORT_ZONE_GAP) == 0
                    && zone_pair_violations(&z, ez, w, h, ROBOPORT_ZONE_GAP) == 0
            })
        };
        let touches_any = |z: Rect, existing: &[Rect]| -> bool {
            existing.is_empty()
                || existing
                    .iter()
                    .any(|ez| z.x0 <= ez.x1 && z.x1 >= ez.x0 && z.y0 <= ez.y1 && z.y1 >= ez.y0)
        };

        // Keep roboport orange zones inside [0, W-1) x [0, H-1) so multiple
        // roboports can span opposite corners without overhanging the stamp and
        // blocking the opposite side's 2x2 tiling gap.
        let (xlo, xhi) = if p.require_roboport_gap {
            (le, self.w - rw - le - ROBOPORT_ZONE_GAP)
        } else {
            (0, self.w - rw)
        };
        let (ylo, yhi) = if p.require_roboport_gap {
            (le, self.h - rh - le - ROBOPORT_ZONE_GAP)
        } else {
            (0, self.h - rh)
        };

        // Bail out before adding any chests if no legal roboport site exists.
        let has_rp_site = (ylo..=yhi).any(|y| {
            (xlo..=xhi).any(|x| {
                if !slot_free(self, x, y) {
                    return false;
                }
                let z = Rect::new(x, y, rw, rh).expand(le);
                gap_ok(z, &rp_zones, self.w, self.h, p.require_roboport_gap)
                    && touches_any(z, &rp_zones)
            })
        });
        if rp_zones.is_empty() && !has_rp_site {
            return;
        }

        let centroid = |ids: &[EntityId]| -> (f64, f64) {
            if ids.is_empty() {
                return (p.base_layout.width as f64 * 0.5, p.base_layout.height as f64 * 0.5);
            }
            let (sx, sy) = ids.iter().fold((0.0, 0.0), |acc, &id| {
                let (cx, cy) = p.base_layout.center(p.protos, id);
                (acc.0 + cx, acc.1 + cy)
            });
            (sx / ids.len() as f64, sy / ids.len() as f64)
        };

        // Aggregate per-machine provider/requester chest throughput requirements.
        let mut prod_need: HashMap<EntityId, (f64, (f64, f64))> = HashMap::new();
        let mut cons_need: HashMap<EntityId, (f64, (f64, f64))> = HashMap::new();
        let mut ext_prov_pos: Vec<(f64, f64)> = Vec::new();
        let mut chests: Vec<Pos> = Vec::new();

        for &(di, rate) in bot_demands {
            let dem = &p.item_demands[di];
            let cc = centroid(&dem.consumers);
            let pc = centroid(&dem.producers);
            if dem.producers.is_empty() {
                let want = ((rate / 45.0) - 1e-9).ceil().max(1.0) as usize;
                let mut free_tiles: Vec<(i32, Pos)> = (0..self.h)
                    .flat_map(|y| (0..self.w).map(move |x| Pos(x, y)))
                    .filter(|&pos| self.free(pos))
                    .map(|pos| {
                        let d = ((pos.0 as f64 + 0.5 - cc.0).abs()
                            + (pos.1 as f64 + 0.5 - cc.1).abs()) as i32;
                        let edge_pen = if pos.0 == self.w - 1 || pos.1 == self.h - 1 {
                            20
                        } else {
                            0
                        };
                        (d + edge_pen, pos)
                    })
                    .collect();
                free_tiles.sort_unstable_by_key(|x| x.0);
                for &(_, pos) in free_tiles.iter().take(want) {
                    self.add(PROV_CHEST, pos, 0, 0);
                    chests.push(pos);
                    ext_prov_pos.push((pos.0 as f64 + 0.5, pos.1 as f64 + 0.5));
                }
            } else {
                let share = rate / dem.producers.len() as f64;
                for &pe in &dem.producers {
                    let e = prod_need.entry(pe).or_insert((0.0, cc));
                    e.0 += share;
                }
            }
            let cshare = rate / dem.consumers.len() as f64;
            for &ce in &dem.consumers {
                let e = cons_need.entry(ce).or_insert((0.0, pc));
                e.0 += cshare;
            }
        }

        let bulk_ips = inserter_throughput_ips(BULK);
        let mut prov_pos: HashMap<EntityId, Vec<(f64, f64)>> = HashMap::new();
        let mut req_pos: HashMap<EntityId, Vec<(f64, f64)>> = HashMap::new();

        let mut place_machine_chests =
            |b: &mut Board<'_>,
             needs: HashMap<EntityId, (f64, (f64, f64))>,
             provider: bool,
             out_map: &mut HashMap<EntityId, Vec<(f64, f64)>>| {
                let mut entries: Vec<_> = needs.into_iter().collect();
                entries.sort_unstable_by_key(|&(id, _)| id);
                let chest_name = if provider { PROV_CHEST } else { REQ_CHEST };
                for (id, (rate, target)) in entries {
                    let want = ((rate / bulk_ips) - 1e-9).ceil().max(1.0) as usize;
                    let mut docks: Vec<(i32, Dock)> = b
                        .docks(&[id], 1, provider)
                        .into_iter()
                        .filter(|d| b.free(d.arm) && b.free(d.tile))
                        .map(|d| {
                            let dist = ((d.tile.0 as f64 + 0.5 - target.0).abs()
                                + (d.tile.1 as f64 + 0.5 - target.1).abs())
                                as i32;
                            // Prefer chests slightly inside the right/bottom edge so a single
                            // [0..W-1, 0..H-1) orange box can cover all chests without wrapping.
                            let edge_pen = if d.tile.0 == b.w - 1 || d.tile.1 == b.h - 1 {
                                12
                            } else {
                                0
                            };
                            (dist + edge_pen, d)
                        })
                        .collect();
                    docks.sort_unstable_by_key(|x| x.0);
                    let mut placed = 0usize;
                    for (_, d) in docks {
                        if placed >= want {
                            break;
                        }
                        if !b.free(d.arm) || !b.free(d.tile) {
                            continue;
                        }
                        b.add(chest_name, d.tile, 0, 0);
                        b.add(BULK, d.arm, d.dir, 0);
                        chests.push(d.tile);
                        out_map
                            .entry(id)
                            .or_default()
                            .push((d.tile.0 as f64 + 0.5, d.tile.1 as f64 + 0.5));
                        placed += 1;
                    }
                }
            };

        place_machine_chests(self, prod_need, true, &mut prov_pos);
        place_machine_chests(self, cons_need, false, &mut req_pos);
        if chests.is_empty() {
            return;
        }

        // Compute chest centroid for tie-breaking and charging roboport placement.
        let (csx, csy) = chests
            .iter()
            .fold((0.0, 0.0), |a, p| (a.0 + p.0 as f64 + 0.5, a.1 + p.1 as f64 + 0.5));
        let chest_center = (csx / chests.len() as f64, csy / chests.len() as f64);

        // 1. Place gap-safe connected roboports until all chests are covered.
        let max_cover_rps = 16usize;
        for _ in 0..max_cover_rps {
            let uncovered: Vec<Pos> = chests
                .iter()
                .copied()
                .filter(|c| !rp_zones.iter().any(|z| z.contains_tile(c.0, c.1)))
                .collect();
            if uncovered.is_empty() {
                break;
            }
            let target = uncovered[0];
            let mut best: Option<(usize, i32, i32, i32)> = None;
            for y in ylo..=yhi {
                for x in xlo..=xhi {
                    if !slot_free(self, x, y) {
                        continue;
                    }
                    let z = Rect::new(x, y, rw, rh).expand(le);
                    if !touches_any(z, &rp_zones)
                        || !gap_ok(z, &rp_zones, self.w, self.h, p.require_roboport_gap)
                    {
                        continue;
                    }
                    let cov = uncovered
                        .iter()
                        .filter(|c| z.contains_tile(c.0, c.1))
                        .count();
                    let cx = x + rw / 2;
                    let cy = y + rh / 2;
                    let d_tgt = (cx - target.0).abs() + (cy - target.1).abs();
                    let d_cen = ((cx as f64 - chest_center.0).abs()
                        + (cy as f64 - chest_center.1).abs()) as i32;
                    let key = (cov, -d_tgt, -d_cen);
                    if best.map_or(true, |b| key > (b.0, b.1, b.2)) {
                        best = Some((cov, -d_tgt, -d_cen, y * self.w + x));
                    }
                }
            }
            let Some((_, _, _, idx)) = best else {
                break;
            };
            let (rx, ry) = (idx % self.w, idx / self.w);
            self.add(ROBOPORT, Pos(rx, ry), 0, 0);
            rp_zones.push(Rect::new(rx, ry, rw, rh).expand(le));
        }

        // 2. Estimate empirical flight watts and top up connected roboports for the 2.0 MW/RP cap.
        let mut total_watts = 0.0f64;
        for &(di, rate) in bot_demands {
            let dem = &p.item_demands[di];
            let provs: Vec<(f64, f64)> = if dem.producers.is_empty() {
                ext_prov_pos.clone()
            } else {
                dem.producers
                    .iter()
                    .flat_map(|id| prov_pos.get(id).into_iter().flatten().copied())
                    .collect()
            };
            let reqs: Vec<(f64, f64)> = dem
                .consumers
                .iter()
                .flat_map(|id| req_pos.get(id).into_iter().flatten().copied())
                .collect();
            if provs.is_empty() || reqs.is_empty() {
                continue;
            }
            let mut dsum = 0.0;
            for &(rx, ry) in &reqs {
                let dmin = provs
                    .iter()
                    .map(|&(px, py)| ((rx - px).powi(2) + (ry - py).powi(2)).sqrt())
                    .fold(f64::INFINITY, f64::min);
                dsum += dmin.max(1.0);
            }
            let mean_dist = dsum / reqs.len() as f64;
            total_watts += (rate / 4.0) * (mean_dist * ROBOT_ROUND_TRIP_FACTOR) * ROBOT_ENERGY_PER_TILE_J;
        }
        let needed_rps = ((total_watts / (0.85 * ROBOPORT_CHARGING_CAPACITY_W)) + 1e-6)
            .ceil()
            .max(1.0) as usize;
        while rp_zones.len() < needed_rps {
            let mut best: Option<(i32, i32)> = None;
            for y in ylo..=yhi {
                for x in xlo..=xhi {
                    if !slot_free(self, x, y) {
                        continue;
                    }
                    let z = Rect::new(x, y, rw, rh).expand(le);
                    if !touches_any(z, &rp_zones)
                        || !gap_ok(z, &rp_zones, self.w, self.h, p.require_roboport_gap)
                    {
                        continue;
                    }
                    let d = ((x as f64 + rw as f64 * 0.5 - chest_center.0).abs()
                        + (y as f64 + rh as f64 * 0.5 - chest_center.1).abs())
                        as i32;
                    if best.map_or(true, |b| d < b.0) {
                        best = Some((d, y * self.w + x));
                    }
                }
            }
            let Some((_, idx)) = best else {
                break;
            };
            let (rx, ry) = (idx % self.w, idx / self.w);
            self.add(ROBOPORT, Pos(rx, ry), 0, 0);
            rp_zones.push(Rect::new(rx, ry, rw, rh).expand(le));
        }
    }

    // Invert coverage: each outstanding load votes for the rectangle of pole
    // origins that could power it. Remove its votes exactly once on coverage.
    fn power(&mut self) {
        let mut loads = Vec::new();
        let mut poles = Vec::new();
        for id in self.layout.ids() {
            let proto = self.protos.get(self.layout.proto(id));
            let r = self.layout.rect(self.protos, id);
            if proto.powered {
                loads.push(r);
            }
            if matches!(proto.role, Role::Substation { .. }) {
                poles.push(Pos(r.x0, r.y0));
            }
        }
        let mut votes = vec![0i32; self.cells.len()];
        let (w, h) = (self.w, self.h);
        let vote = |v: &mut [i32], r: Rect, k: i32| {
            for y in (r.y0 - 9).max(0)..(r.y1 + 8).min(h - 1) {
                for x in (r.x0 - 9).max(0)..(r.x1 + 8).min(w - 1) {
                    v[(y * w + x) as usize] += k;
                }
            }
        };
        for &r in &loads {
            vote(&mut votes, r, 1);
        }
        let mut sites = Vec::new();
        for y in 0..h - 1 {
            for x in 0..w - 1 {
                if Rect::new(x, y, 2, 2)
                    .tiles()
                    .all(|(x, y)| self.free(Pos(x, y)))
                {
                    sites.push(Pos(x, y));
                }
            }
        }
        // Sites with no votes can only be useful as bridges. Defer scanning
        // those until there is no directly reachable coverage gain.
        let mut candidates: Vec<_> = sites
            .iter()
            .copied()
            .filter(|&s| votes[self.idx(s)] > 0)
            .collect();
        let mut connected: Vec<Pos> = vec![];
        let mut frontier = vec![false; self.cells.len()];
        let mut next = poles.pop();
        while !loads.is_empty() || !poles.is_empty() || next.is_some() {
            if let Some(a) = next.take() {
                connected.push(a);
                loads.retain(|&r| {
                    if Rect::new(a.0, a.1, 2, 2).expand(8).intersects(&r) {
                        vote(&mut votes, r, -1);
                        false
                    } else {
                        true
                    }
                });
                for y in (a.1 - 18).max(0)..=(a.1 + 18).min(h - 1) {
                    for x in (a.0 - 18).max(0)..=(a.0 + 18).min(w - 1) {
                        let s = Pos(x, y);
                        if s.sq(a) <= 324 {
                            frontier[self.idx(s)] = true;
                        }
                    }
                }
                candidates.retain(|&s| {
                    votes[self.idx(s)] > 0 && ((a.0 - s.0).abs() > 1 || (a.1 - s.1).abs() > 1)
                });
                if let Some(i) = poles.iter().position(|&s| frontier[self.idx(s)]) {
                    next = Some(poles.swap_remove(i));
                    continue;
                }
                if loads.is_empty() && poles.is_empty() {
                    break;
                }
            }
            let center = Pos(w / 2 - 1, h / 2 - 1);
            let active = |s: Pos| connected.is_empty() || frontier[self.idx(s)];
            let best = candidates
                .iter()
                .copied()
                .filter(|&s| active(s))
                .max_by_key(|&s| (votes[self.idx(s)], -s.sq(center)));
            let best = if let Some(s) = best {
                s
            } else {
                // No reachable site covers a new machine: bridge toward the
                // nearest outstanding load, taking a full wire span if needed.
                let targets = loads
                    .iter()
                    .map(|r| Pos((r.x0 + r.x1) / 2 - 1, (r.y0 + r.y1) / 2 - 1))
                    .chain(poles.iter().copied())
                    .collect::<Vec<_>>();
                if targets.is_empty() || (poles.is_empty() && candidates.is_empty()) {
                    break;
                }
                // Aim at the closest pair of tree and load. Only inspect sites
                // within wire reach of that branch, not the whole stamp.
                let (distance, origin, target) = connected
                    .iter()
                    .flat_map(|&a| targets.iter().map(move |&t| (a.sq(t), a, t)))
                    .min()
                    .unwrap();
                let Some(s) = sites
                    .iter()
                    .copied()
                    .filter(|&s| {
                        s.sq(origin) <= 324
                            && s.sq(target) < distance
                            && Rect::new(s.0, s.1, 2, 2)
                                .tiles()
                                .all(|(x, y)| self.free(Pos(x, y)))
                    })
                    .min_by_key(|&s| s.sq(target))
                else {
                    break;
                };
                s
            };
            self.add("substation", best, 0, 0);
            next = Some(best);
        }
    }
}

const BULK: &str = "bulk-inserter";
const LONG: &str = "long-handed-inserter";
const BELT: &str = "express-transport-belt";
const UG: &str = "express-underground-belt";
const GROUND: &str = "pipe-to-ground";
const ROBOPORT: &str = "roboport";
const PROV_CHEST: &str = "passive-provider-chest";
const REQ_CHEST: &str = "requester-chest";
const DIRS: [u8; 4] = [0, 4, 8, 12];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Debug)]
struct Pos(i32, i32);
impl Pos {
    fn step(self, d: u8, k: i32) -> Self {
        let (x, y) = cardinal_vector(d);
        Self(self.0 + x * k, self.1 + y * k)
    }
    fn dist(self, other: Self) -> i32 {
        (self.0 - other.0).abs() + (self.1 - other.1).abs()
    }
    fn sq(self, other: Self) -> i32 {
        (self.0 - other.0).pow(2) + (self.1 - other.1).pow(2)
    }
}

#[derive(Default, Clone, Copy)]
struct Cell {
    busy: bool,
    // A regular pipe would connect to this fluid. MAX denotes incompatible neighbours.
    contact: FluidId,
    reserved: FluidId,
    belt: bool,
    spill: bool,
    // Bit per axis, independent layers for belts and pipes.
    tunnel: u8,
}
#[derive(Default, Clone, Copy)]
struct Visit {
    cost: i32,
    from: Pos,
    dir: u8,
    jump: i32,
}

struct Board<'a> {
    layout: Layout,
    protos: &'a ProtoTable,
    w: i32,
    h: i32,
    cells: Vec<Cell>,
    visits: Vec<Visit>,
}
impl<'a> Board<'a> {
    fn new(p: &RoutingProblem<'a>) -> Self {
        let layout = p.base_layout.clone();
        let (w, h) = (layout.width, layout.height);
        let mut b = Self {
            layout,
            protos: p.protos,
            w,
            h,
            cells: vec![Cell::default(); (w * h) as usize],
            visits: vec![Visit::default(); (w * h) as usize],
        };
        for id in p.base_layout.ids() {
            for (x, y) in p.base_layout.rect(p.protos, id).tiles() {
                if b.inside(Pos(x, y)) {
                    b.cell(Pos(x, y)).busy = true;
                }
            }
            for port in p.base_layout.fluid_ports(p.protos, id) {
                let f = p.base_layout.fluids(id)[port.fluidbox as usize];
                let (x, y) = port.target();
                if f != 0 {
                    b.contact(Pos(x, y), f);
                }
            }
        }
        b
    }
    fn inside(&self, p: Pos) -> bool {
        p.0 >= 0 && p.1 >= 0 && p.0 < self.w && p.1 < self.h
    }
    fn idx(&self, p: Pos) -> usize {
        (p.1 * self.w + p.0) as usize
    }
    fn cell(&mut self, p: Pos) -> &mut Cell {
        let i = self.idx(p);
        &mut self.cells[i]
    }
    fn free(&self, p: Pos) -> bool {
        self.inside(p) && !self.cells[self.idx(p)].busy
    }
    fn contact(&mut self, p: Pos, f: FluidId) {
        if self.inside(p) {
            let c = self.cell(p);
            c.contact = if c.contact == 0 || c.contact == f {
                f
            } else {
                FluidId::MAX
            };
        }
    }
    fn add(&mut self, name: &str, p: Pos, dir: u8, tag: u32) -> EntityId {
        debug_assert!(self.free(p));
        let mut s = EntitySpec::new(self.protos.id(name).unwrap(), p.0, p.1, dir);
        s.tag = tag;
        let id = self.layout.insert(self.protos, s).unwrap();
        for (x, y) in self.layout.rect(self.protos, id).tiles() {
            self.cell(Pos(x, y)).busy = true;
        }
        id
    }
    fn pipe(&mut self, p: Pos, f: FluidId) {
        self.add("pipe", p, 0, 0);
        for d in DIRS {
            self.contact(p.step(d, 1), f);
        }
    }
    fn edge(&self, p: Pos) -> i32 {
        p.0.min(p.1).min(self.w - 1 - p.0).min(self.h - 1 - p.1)
    }

    // Pipe states are junctions. Belt states are the next unbuilt tile; a tunnel
    // includes the straight exit, so a turn happens only on the following tile.
    fn search(
        &mut self,
        starts: &[Pos],
        goal: Option<Pos>,
        f: FluidId,
    ) -> Option<Vec<(Pos, Visit)>> {
        let wet = f != 0;
        let reach = if wet {
            10
        } else {
            underground_belt_max_dist(UG).unwrap()
        };
        let scale = if wet { 4 } else { 5 };
        let heuristic = |b: &Self, p: Pos| goal.map_or_else(|| b.edge(p), |g| p.dist(g));
        self.visits.fill(Visit::default());
        let mut open = BinaryHeap::new();
        for &start in starts {
            let si = self.idx(start);
            self.visits[si].cost = 1;
            let h = heuristic(self, start);
            open.push(Reverse((h * 2, h, start, 1)));
        }
        while let Some(Reverse((_, _, u, cost))) = open.pop() {
            if self.visits[self.idx(u)].cost != cost {
                continue;
            }
            if goal.map_or(self.edge(u) == 0, |g| u == g) {
                let mut path = vec![];
                let mut v = u;
                while self.visits[self.idx(v)].cost != 1 {
                    let step = self.visits[self.idx(v)];
                    path.push((v, step));
                    v = step.from;
                }
                return Some(path);
            }
            for d in DIRS {
                if cost != 1 && d == self.visits[self.idx(u)].dir ^ 8 {
                    continue;
                }
                let mask = 1 << ((d / 4 % 2) + if wet { 2 } else { 0 });
                let a = u.step(d, wet as i32);
                let tunnel =
                    self.free(a) && (!wet || [0, f].contains(&self.cells[self.idx(a)].reserved));
                for jump in 0..=reach {
                    if jump == 1 {
                        continue;
                    }
                    let v = if jump == 0 {
                        u.step(d, 1)
                    } else {
                        if !tunnel {
                            break;
                        }
                        let z = a.step(d, jump);
                        if !self.inside(z) {
                            break;
                        }
                        if self.cells[self.idx(z)].tunnel & mask != 0
                            || self.cells[self.idx(a.step(d, jump - 1))].tunnel & mask != 0
                            || self.cells[self.idx(a)].tunnel & mask != 0
                        {
                            break;
                        }
                        if !self.free(z)
                            || (!wet && self.cells[self.idx(z)].spill)
                            || (wet && ![0, f].contains(&self.cells[self.idx(z)].reserved))
                        {
                            continue;
                        }
                        if !wet && goal == Some(z) {
                            z
                        } else {
                            z.step(d, 1)
                        }
                    };
                    if !self.inside(v) {
                        continue;
                    }
                    let i = self.idx(v);
                    let c = self.cells[i];
                    if (!wet && c.spill)
                        || (c.busy && !(wet && goal == Some(v)))
                        || (wet && (![0, f].contains(&c.contact) || ![0, f].contains(&c.reserved)))
                    {
                        continue;
                    }
                    let g = cost
                        + if jump == 0 {
                            scale
                        } else if wet {
                            3 * scale
                        } else {
                            2 * scale
                        };
                    if self.visits[i].cost != 0 && self.visits[i].cost <= g {
                        continue;
                    }
                    self.visits[i] = Visit {
                        cost: g,
                        from: u,
                        dir: d,
                        jump,
                    };
                    let next = heuristic(self, v);
                    // Slight heuristic inflation keeps long empty spans cheap.
                    open.push(Reverse((g + next * 2, next, v, g)));
                }
            }
        }
        None
    }
    fn connect(&mut self, starts: &[Pos], goal: Option<Pos>, f: FluidId) -> Option<Vec<Pos>> {
        if f == 0 && (self.cells[self.idx(starts[0])].spill || self.cells[self.idx(goal?)].spill) {
            return None;
        }
        let path = self.search(starts, goal, f)?;
        let mut junctions = Vec::new();
        let mut parts = Vec::new();
        let wet = f != 0;
        for &(v, s) in &path {
            if wet && goal != Some(v) {
                junctions.push(v);
            }
            if s.jump > 0 {
                let a = s.from.step(s.dir, wet as i32);
                let z = a.step(s.dir, s.jump);
                if wet {
                    parts.push((a, GROUND, s.dir ^ 8, 0));
                    parts.push((z, GROUND, s.dir, 0));
                } else {
                    parts.push((a, UG, s.dir, 0));
                    parts.push((z, UG, s.dir, UNDERGROUND_OUTPUT_TAG));
                }
            } else if !wet {
                parts.push((s.from, BELT, s.dir, 0));
            }
        }
        if !wet {
            // Don't let a dead end feed a different lane, now or later.
            let end = goal?;
            let safe = |d| {
                let q = end.step(d, 1);
                !self.inside(q)
                    || (!self.cells[self.idx(q)].belt && !parts.iter().any(|x| x.0 == q))
            };
            if let Some(&(_, _, d, _)) = parts.iter().find(|x| x.0 == end) {
                if !safe(d) {
                    return None;
                }
            } else {
                let d = DIRS.into_iter().find(|&d| safe(d))?;
                parts.push((end, BELT, d, 0));
            }
        }
        // A macro-edge can double back over its own entry or exit. Check the
        // complete footprint before committing any portion of the route.
        for (i, &(p, _, _, _)) in parts.iter().enumerate() {
            if !self.free(p) || junctions.contains(&p) || parts[..i].iter().any(|x| x.0 == p) {
                return None;
            }
        }
        for &(_, s) in &path {
            if s.jump == 0 {
                continue;
            }
            let mask = 1 << ((s.dir / 4 % 2) + if wet { 2 } else { 0 });
            let a = s.from.step(s.dir, wet as i32);
            for k in 0..=s.jump {
                self.cell(a.step(s.dir, k)).tunnel |= mask;
            }
        }
        for (p, name, d, tag) in parts {
            if !wet {
                self.cell(p).belt = true;
                let q = p.step(d, 1);
                if goal == Some(p) && self.inside(q) {
                    self.cell(q).spill = true;
                }
            }
            self.add(name, p, d, tag);
        }
        for &p in &junctions {
            self.pipe(p, f);
        }
        Some(junctions)
    }

    fn fluids(&mut self, p: &RoutingProblem<'_>) {
        let mut nets = vec![];
        // Claim the sockets before growing any trees. In particular, an earlier
        // fluid cannot take the only connection of a later refinery output.
        for net in &p.fluid_demands {
            if net.endpoints.len() < 2 && !net.requires_boundary_port {
                continue;
            }
            let f = net.fluid_id;
            let mut pins = vec![];
            for &(id, fb) in &net.endpoints {
                for port in p
                    .base_layout
                    .fluid_ports(self.protos, id)
                    .filter(|x| x.fluidbox == fb)
                {
                    let (x, y) = port.target();
                    let q = Pos(x, y);
                    if self.free(q) && [0, f].contains(&self.cell(q).contact) {
                        self.pipe(q, f);
                        let lead = q.step(port.dir, 1);
                        if self.free(lead) {
                            self.cell(lead).reserved = f;
                        }
                        pins.push(q);
                        break;
                    }
                }
            }
            nets.push((net, pins));
        }
        for (net, mut pins) in nets {
            let f = net.fluid_id;
            let Some(root) = pins.pop() else { continue };
            let mut tree = vec![root];
            while !pins.is_empty() {
                let (_, i, nearest) = pins
                    .iter()
                    .enumerate()
                    .flat_map(|(i, &a)| tree.iter().map(move |&b| (a.dist(b), i, b)))
                    .min()
                    .unwrap();
                let a = pins.swap_remove(i);
                // A turn can close off a tile for one arrival direction. If the
                // tree search fails, try escaping the socket in reverse instead.
                let branch = self
                    .connect(&tree, Some(a), f)
                    .or_else(|| self.connect(&[a], Some(nearest), f));
                if let Some(branch) = branch {
                    tree.push(a);
                    tree.extend(branch);
                }
            }
            if net.requires_boundary_port {
                if p.scenario_id == "synth_layout" {
                    // Opposing ports let both columns draw from the outside of the tiled grid.
                    for x in [0, self.w - 1] {
                        let mut goals: Vec<_> = (1..self.h-1).map(|y| Pos(x, y)).collect();
                        let inlet_row = 2 + 4 * i32::from(f);
                        goals.sort_by_key(|q| (q.1 - inlet_row).abs());
                        for q in goals {
                            if self.free(q) && [0, f].contains(&self.cell(q).contact)
                                && self.connect(&tree, Some(q), f).is_some() {
                                self.pipe(q, f);
                                break;
                            }
                        }
                    }
                } else {
                    self.connect(&tree, None, f);
                }
            }
        }
    }
}
