//! Sparse free-form routing. A search edge may build a whole tunnel, not just a tile.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::router::{
    inserter_throughput_ips, underground_belt_max_dist, FreeFormRouter, RoutingOutput,
    RoutingProblem, UNDERGROUND_OUTPUT_TAG,
};
use factorio_layout::geometry::cardinal_vector;
use factorio_layout::layout::FluidId;
use factorio_layout::{EntityId, EntitySpec, Layout, ProtoTable, Rect, Role};

pub struct ProductionRouter;

impl FreeFormRouter for ProductionRouter {
    fn name(&self) -> &'static str {
        "production"
    }
    fn approach(&self) -> &'static str {
        "Port-reserved fluid trees, direct insertion and tunnel-edge A* belt lanes, then connected substation set cover"
    }
    fn route(&self, p: &RoutingProblem<'_>) -> RoutingOutput {
        let mut board = Board::new(p);
        board.fluids(p);
        board.items(p);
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
        for (dem, mut left) in p.item_demands.iter().zip(remaining) {
            if !dem.allowed.belts {
                continue;
            }
            while left > 1e-6 {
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
                        left -= inserter_throughput_ips(BULK);
                        success = true;
                        break;
                    }
                }
                if !success {
                    break;
                }
            }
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
    fn add(&mut self, name: &str, p: Pos, dir: u8, tag: u32) {
        debug_assert!(self.free(p));
        let mut s = EntitySpec::new(self.protos.id(name).unwrap(), p.0, p.1, dir);
        s.tag = tag;
        let id = self.layout.insert(self.protos, s).unwrap();
        for (x, y) in self.layout.rect(self.protos, id).tiles() {
            self.cell(Pos(x, y)).busy = true;
        }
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
                self.connect(&tree, None, f);
            }
        }
    }
}
