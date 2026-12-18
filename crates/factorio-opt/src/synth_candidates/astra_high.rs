//! Grow pipe trees and physical transfers first, then balance production on the residual footprint.

use crate::synth::{
    default_machine_for_category, recipe_fluid_bindings, stamp_recipe_fluids,
    verify_and_evaluate_factory, FreeFormSynthesizer, SynthCandidate, SynthContext,
    EXTERNAL_SOLID_INPUTS, PRODUCED_SCIENCE_PACKS,
};
use factorio_eval::{
    bridge::is_fluid_name,
    flow::{solve_flow, FlowProblem, MachineGroup, ObjectiveSpec},
};
use factorio_layout::{proto::world_port, EntitySpec, Layout, ProtoId, ProtoTable};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    time::{Duration, Instant},
};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "astra_high"
    }
    fn approach(&self) -> &'static str {
        "Parallel pipe-tree growth, flow-sized direct insertion and marginal beacon packing with 3D hypervolume selection"
    }
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        search(ctx)
    }
}

struct Rng(u64);
impl Rng {
    fn pick(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 as u128 * n as u128) >> 64) as usize
    }
    fn unit(&mut self) -> f64 {
        self.pick(1 << 24) as f64 / 16777216.
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.pick(i + 1));
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Debug)]
struct P(i32, i32);
const DIR: [P; 4] = [P(0, -1), P(1, 0), P(0, 1), P(-1, 0)];
impl P {
    fn step(self, d: usize, n: i32) -> Self {
        P(self.0 + n * DIR[d].0, self.1 + n * DIR[d].1)
    }
    fn add(self, b: P) -> Self {
        P(self.0 + b.0, self.1 + b.1)
    }
    fn sub(self, b: P) -> Self {
        P(self.0 - b.0, self.1 - b.1)
    }
    fn dist(self, b: P) -> i32 {
        (self.0 - b.0).abs() + (self.1 - b.1).abs()
    }
    fn touches(self, b: P) -> bool {
        (self.0 - b.0).abs() <= 5 && (self.1 - b.1).abs() <= 5
    }
}

struct Process {
    proto: ProtoId,
    slots: usize,
    prod: bool,
    // Machine-seconds and output transfers for one set of science packs.
    work: f64,
    ips: f64,
    size: i32,
    pins: [Vec<(P, usize)>; 4],
    sinks: Vec<usize>,
}
impl Process {
    fn base(&self, speed: usize) -> f64 {
        if self.prod {
            1. - 0.1 * self.slots as f64
        } else {
            1. + 0.3 * speed as f64
        }
    }
    fn wet(&self) -> bool {
        !self.pins[0].is_empty()
    }
}
struct Model<'a> {
    pt: &'a ProtoTable,
    jobs: Vec<Process>,
    lab: usize,
    wet: Vec<usize>,
    feeds: Vec<(usize, f64)>,
    prod: u8,
    speed: u8,
    eff: u8,
    beacon: ProtoId,
    pipe: ProtoId,
    ground: ProtoId,
    sub: ProtoId,
    belt: ProtoId,
    arm: ProtoId,
    bonus: [f64; 24],
}
impl<'a> Model<'a> {
    fn new(ctx: &SynthContext<'a>) -> Self {
        let pt = ctx.protos;
        let idx = ctx.recipes;
        let id = |n: &str| idx.id(n).unwrap() as usize;
        let lab = idx.recipes.len();
        let mut jobs = Vec::new();
        let mut groups = Vec::new();
        for (i, r) in idx.recipes.iter().enumerate() {
            let name = default_machine_for_category(&r.category);
            let proto = pt.id(name).unwrap();
            let spec = pt.get(proto);
            let slots = spec.module_slots as usize;
            let pins = std::array::from_fn(|d| {
                recipe_fluid_bindings(&r.name)
                    .iter()
                    .map(|&(fb, f)| {
                        let port = spec
                            .fluid_ports
                            .iter()
                            .find(|x| x.fluidbox as usize == fb)
                            .unwrap();
                        let (x, y) = world_port(spec, port, 0, 0, d as u8 * 4).target();
                        (P(x, y), f as usize)
                    })
                    .collect()
            });
            let speed = ctx.catalog.entity(name).unwrap().crafting_speed.unwrap();
            jobs.push(Process {
                proto,
                slots,
                prod: r.productivity_eligible,
                work: r.energy_seconds / speed,
                ips: 0.,
                size: spec.width as i32,
                pins,
                sinks: vec![],
            });
            // One advanced-oil path with both crackers makes every intermediate balance unique.
            if r.name != "basic-oil-processing" && !r.name.starts_with("solid-fuel") {
                groups.push(MachineGroup {
                    recipe_index: i,
                    machine_count: 100.,
                    crafts_per_second_per_machine: 1.,
                    productivity: if r.productivity_eligible {
                        0.06 * slots as f64
                    } else {
                        0.
                    },
                });
            }
        }
        let flow = solve_flow(&FlowProblem {
            recipes: idx.recipes.clone(),
            groups,
            supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
            transport_caps: vec![],
            objective: ObjectiveSpec {
                produced_items: PRODUCED_SCIENCE_PACKS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                imported_items: vec!["space-science-pack".into()],
            },
            sink_rate_cap_per_s: Some(1.),
        })
        .unwrap();
        let demand = |item: &str| {
            let v = flow.items.iter().find(|v| v.item == item).unwrap();
            (v.consumed_by_recipes_per_s + v.consumed_by_sink_per_s) / flow.sink_rate_packs_per_s
        };
        let mut work = vec![0.; lab];
        for g in &flow.groups {
            work[id(&g.recipe)] = g.rate_crafts_per_s / flow.sink_rate_packs_per_s;
        }
        for (i, j) in jobs.iter_mut().enumerate() {
            j.work *= work[i];
            if j.work < 1e-8 {
                j.work = 0.;
                continue;
            }
            for (item, _) in &idx.recipes[i].results {
                if is_fluid_name(item) {
                    continue;
                }
                j.ips = demand(item);
                if PRODUCED_SCIENCE_PACKS.contains(&item.as_str()) {
                    j.sinks.push(lab);
                }
                for (s, r) in idx.recipes.iter().enumerate() {
                    if work[s] > 1e-8 && r.ingredients.iter().any(|(n, _)| n == item) {
                        j.sinks.push(s);
                    }
                }
            }
        }
        jobs.push(Process {
            proto: pt.id("lab").unwrap(),
            slots: 2,
            prod: true,
            work: 60. / 3.5,
            ips: 0.,
            size: 3,
            pins: Default::default(),
            sinks: vec![],
        });
        // Prefer high volume consumers at the boundary. Each inlet gets a dedicated belt tile.
        let feeds = EXTERNAL_SOLID_INPUTS
            .iter()
            .zip([
                id("electronic-circuit"),
                id("copper-cable"),
                id("engine-unit"),
                id("grenade"),
                id("stone-brick"),
                lab,
            ])
            .map(|(item, s)| (s, demand(item)))
            .collect();
        let wet = [
            "advanced-oil-processing",
            "heavy-oil-cracking",
            "light-oil-cracking",
            "lubricant",
            "sulfur",
            "sulfuric-acid",
            "battery",
            "processing-unit",
            "electric-engine-unit",
            "plastic-bar",
        ]
        .map(id)
        .to_vec();
        let profile = &ctx.catalog.entity("beacon").unwrap().profile;
        Self {
            pt,
            jobs,
            lab,
            wet,
            feeds,
            bonus: std::array::from_fn(|n| {
                if n == 0 {
                    0.
                } else {
                    0.9 * n as f64 * profile[n - 1]
                }
            }),
            prod: pt.module_id("productivity-module-2").unwrap(),
            speed: pt.module_id("speed-module-2").unwrap(),
            eff: pt.module_id("efficiency-module-2").unwrap(),
            beacon: pt.id("beacon").unwrap(),
            pipe: pt.id("pipe").unwrap(),
            ground: pt.id("pipe-to-ground").unwrap(),
            sub: pt.id("substation").unwrap(),
            belt: pt.id("express-transport-belt").unwrap(),
            arm: pt.id("bulk-inserter").unwrap(),
        }
    }
}

#[derive(Clone, Copy)]
struct Policy {
    rate: f64, // complete science sets per second
    wet: usize,
    dry: f64,
    speed: usize,
    width: i32,
    conserve: bool,
}
#[derive(Clone, Copy, Default)]
struct Tile {
    kind: u8, // empty, fluid (1..=7), occupied
    near: u8, // adjacent surface fluids
    tunnel: u8,
}
#[derive(Clone, Copy)]
struct Machine {
    p: P,
    r: usize,
    dir: usize,
}
#[derive(Clone)]
struct Board<'a> {
    m: &'a Model<'a>,
    plan: Policy,
    w: i32,
    h: i32,
    cells: Vec<Tile>,
    trees: [Vec<P>; 8],
    equipment: Vec<EntitySpec>,
    machines: Vec<Machine>,
    beacons: Vec<P>,
    bottom: i32,
    stop: Instant,
}
impl<'a> Board<'a> {
    fn new(m: &'a Model<'a>, plan: Policy, stop: Instant) -> Self {
        let w = plan.width;
        let h = (((plan.rate * 2350. + 2000.) / w as f64) as i32 + 40).max(100);
        let mut b = Self {
            m,
            plan,
            w,
            h,
            cells: vec![Tile::default(); (w * h) as usize],
            trees: Default::default(),
            equipment: vec![],
            machines: vec![],
            beacons: vec![],
            bottom: 0,
            stop,
        };
        // Reserve a connected cover up front. The vertical extent remains elastic.
        let cols = (w + 17) / 18;
        let first = if plan.width % 12 == 0 { 8 } else { 6 };
        for i in 0..cols {
            let x = (w - 2) / 2 + (i * 2 + 1 - cols) * 9;
            for y in (first..h - 1).step_by(18) {
                b.mark(P(x, y), 2, 9);
                b.equipment.push(EntitySpec::new(m.sub, x, y, 0));
            }
        }
        b
    }
    fn index(&self, p: P) -> usize {
        (p.1 * self.w + p.0) as usize
    }
    fn inside(&self, p: P) -> bool {
        p.0 >= 0 && p.0 < self.w && p.1 >= 0 && p.1 < self.h
    }
    fn free(&self, p: P) -> bool {
        self.inside(p) && self.cells[self.index(p)].kind == 0
    }
    fn fits(&self, p: P, s: i32) -> bool {
        p.0 >= 0
            && p.1 >= 0
            && p.0 + s <= self.w
            && p.1 + s <= self.h
            && (p.1..p.1 + s).all(|y| {
                let i = self.index(P(p.0, y));
                self.cells[i..i + s as usize].iter().all(|t| t.kind == 0)
            })
    }
    fn mark(&mut self, p: P, s: i32, v: u8) {
        for y in p.1..p.1 + s {
            let i = self.index(P(p.0, y));
            for t in &mut self.cells[i..i + s as usize] {
                t.kind = v;
            }
        }
    }
    fn add(&mut self, p: P, proto: ProtoId, dir: usize) {
        self.mark(p, 1, 9);
        self.bottom = self.bottom.max(p.1 + 1);
        self.equipment
            .push(EntitySpec::new(proto, p.0, p.1, dir as u8 * 4));
    }
    fn machine(&mut self, p: P, r: usize, dir: usize) {
        let s = self.m.jobs[r].size;
        self.mark(p, s, 9);
        self.bottom = self.bottom.max(p.1 + s);
        self.machines.push(Machine { p, r, dir });
    }
    fn beacon(&mut self, p: P) {
        self.mark(p, 3, 9);
        self.beacons.push(p);
        self.bottom = self.bottom.max(p.1 + 3);
    }
    fn hits(&self, p: P, s: i32) -> usize {
        self.beacons
            .iter()
            .filter(|b| b.0 >= p.0 - 5 && b.1 >= p.1 - 5 && b.0 < p.0 + s + 3 && b.1 < p.1 + s + 3)
            .count()
    }
    fn pipe_ok(&self, p: P, f: usize) -> bool {
        if !self.inside(p) {
            return false;
        }
        let t = self.cells[self.index(p)];
        t.kind == f as u8 || (t.kind == 0 && t.near & !(1 << f) == 0)
    }
    fn pipe(&mut self, p: P, f: usize) {
        self.add(p, self.m.pipe, 0);
        self.mark(p, 1, f as u8);
        self.trees[f].push(p);
        for d in 0..4 {
            let q = p.step(d, 1);
            if self.inside(q) {
                let i = self.index(q);
                self.cells[i].near |= 1 << f;
            }
        }
    }

    // Search between surface junctions. A tunnel step includes both buried ends;
    // perpendicular crossings are allowed but collinear runs may never overlap.
    fn connect(&mut self, start: P, f: usize) -> bool {
        if self.trees[f].is_empty() || self.cells[self.index(start)].kind == f as u8 {
            return true;
        }
        let goal = *self.trees[f].iter().min_by_key(|q| q.dist(start)).unwrap();
        let mut heap = BinaryHeap::new();
        // A local window keeps failed paths cheap even on large stamps.
        let ymax = (start.1.max(goal.1) + 18).min(self.h);
        let ymin = (start.1.min(goal.1) - 18).max(0);
        let width = self.w;
        let index = |p: P| ((p.1 - ymin) * width + p.0) as usize;
        let mut path = vec![(i32::MAX, 0u8, 0u8); ((ymax - ymin) * self.w) as usize];
        path[index(start)].0 = 0;
        heap.push(Reverse((0, 0, start)));
        let mut steps = 0;
        while let Some(Reverse((_, cost, p))) = heap.pop() {
            if cost > path[index(p)].0 {
                continue;
            }
            if self.cells[self.index(p)].kind == f as u8 {
                let mut q = p;
                while q != start {
                    let (_, d, k) = path[index(q)];
                    let (d, k) = (d as usize, k as i32);
                    if k > 1 {
                        let z = q.step(d, -1);
                        let a = q.step(d, 1 - k);
                        if !self.free(z) || !self.free(a) {
                            return false;
                        }
                        self.add(a, self.m.ground, d ^ 2);
                        self.add(z, self.m.ground, d);
                        for j in 1..k {
                            let i = self.index(q.step(d, -j));
                            if self.cells[i].tunnel & (1 << (d % 2)) != 0 {
                                return false;
                            }
                            self.cells[i].tunnel |= 1 << (d % 2);
                        }
                    }
                    q = q.step(d, -k);
                    if !self.free(q) {
                        return false;
                    }
                    self.pipe(q, f);
                }
                return true;
            }
            steps += 1;
            if steps > 125 {
                break;
            }
            for d in 0..4 {
                for k in 1..=12 {
                    let v = p.step(d, k);
                    if !self.inside(v) || v.1 < ymin || v.1 >= ymax {
                        break;
                    }
                    if k > 1 {
                        let end = p.step(d, k - 1);
                        if self.cells[self.index(end)].tunnel & (1 << (d % 2)) != 0 {
                            break;
                        }
                        if k == 2 || !self.free(end) {
                            continue;
                        }
                    }
                    if self.pipe_ok(v, f) {
                        let w = cost + if k == 1 { 6 } else { 16 + k };
                        let entry = &mut path[index(v)];
                        if w < entry.0 {
                            *entry = (w, d as u8, k as u8);
                            let h = if self.cells[self.index(v)].kind == f as u8 {
                                0
                            } else {
                                3 * v.dist(goal)
                            };
                            heap.push(Reverse((w + h, w, v)));
                        }
                    }
                    if k == 1 && !self.free(v) {
                        break;
                    }
                }
            }
        }
        false
    }
    fn attach(&mut self, p: P, r: usize, d: usize, rng: &mut Rng) -> bool {
        self.machine(p, r, d);
        let mut ports = self.m.jobs[r].pins[d].clone();
        rng.shuffle(&mut ports);
        // Protect all sockets while routing any one of them.
        for &(offset, f) in &ports {
            let q = p.add(offset);
            if self.free(q) {
                self.mark(q, 1, 10);
            }
            for side in 0..4 {
                let a = q.step(side, 1);
                if self.inside(a) {
                    let i = self.index(a);
                    self.cells[i].near |= 1 << f;
                }
            }
        }
        for (offset, f) in ports {
            let q = p.add(offset);
            if self.cells[self.index(q)].kind == 10 {
                self.mark(q, 1, 0);
            }
            if !self.pipe_ok(q, f) {
                return false;
            }
            if self.trees[f].is_empty() {
                self.pipe(q, f);
            } else if !self.connect(q, f) {
                return false;
            }
        }
        true
    }
    fn plant(&mut self, r: usize, rng: &mut Rng) -> bool {
        let j = &self.m.jobs[r];
        let mut choices = Vec::new();
        if self.machines.is_empty() {
            for x in 0..=self.w - j.size {
                let p = P(x, 1);
                if self.fits(p, j.size) {
                    choices.push(((x - self.w / 2).abs() + rng.pick(20) as i32, p, 2));
                }
            }
        } else {
            // Propose offsets around a live pipe of the most constrained net.
            let (pin, &(_, f)) = j.pins[0]
                .iter()
                .enumerate()
                .filter(|(_, (_, f))| !self.trees[*f].is_empty())
                .min_by_key(|(_, (_, f))| self.trees[*f].len())
                .unwrap();
            let tree = &self.trees[f];
            for _ in 0..if j.size == 5 { 1600 } else { 560 } {
                let d = rng.pick(4);
                let a = tree[rng.pick(tree.len())];
                let radius = if rng.pick(3) == 0 { 4 } else { 12 };
                let delta = 2 * radius + 1;
                let q = match rng.pick(5) {
                    0 => a,
                    1 | 2 => a.step(rng.pick(4), 1 + rng.pick(12) as i32),
                    _ => a.add(P(
                        rng.pick(delta) as i32 - radius as i32,
                        rng.pick(delta) as i32 - radius as i32,
                    )),
                };
                let p = q.sub(j.pins[d][pin].0);
                if p.1 < 0 || !self.fits(p, j.size) {
                    continue;
                }
                let mut score = p.1 * 2 + rng.pick(26) as i32;
                let mut ok = true;
                for &(off, f) in &j.pins[d] {
                    let z = p.add(off);
                    if !self.pipe_ok(z, f) {
                        ok = false;
                        break;
                    }
                    score += self.trees[f]
                        .iter()
                        .map(|v| {
                            let k = v.dist(z);
                            if k <= 1 {
                                k * 10
                            } else if k <= 12 && (v.0 == z.0 || v.1 == z.1) {
                                14 + k
                            } else {
                                18 + k * 4
                            }
                        })
                        .min()
                        .unwrap_or(0);
                }
                if ok {
                    let hits = self.hits(p, j.size);
                    score -= hits.min(self.plan.wet) as i32 * 32;
                    score += hits.saturating_sub(self.plan.wet) as i32 * 20;
                    choices.push((score, p, d));
                }
            }
        }
        choices.sort_unstable();
        let mut seen = vec![];
        let copies = self.machines.iter().filter(|a| a.r == r).count();
        let lanes = ((j.ips * self.plan.rate / 27.69).ceil() as usize)
            .saturating_sub(copies * 3)
            .min(3);
        for (_, p, d) in choices {
            if seen.contains(&(p, d)) {
                continue;
            }
            if seen.len() >= 16 {
                break;
            }
            seen.push((p, d));
            if Instant::now() >= self.stop {
                return false;
            }
            let mut trial = self.clone();
            if trial.attach(p, r, d, rng) {
                // The last bit of space at a chemical plant can be the only
                // way to get its output out. Route before closing with beacons.
                if lanes > 0 && trial.link(r, lanes, rng) != lanes {
                    continue;
                }
                *self = trial;
                return true;
            }
        }
        false
    }
    fn boost(&mut self, k: usize, n: usize, rng: &mut Rng) {
        let Machine { p, r, .. } = self.machines[k];
        let s = self.m.jobs[r].size;
        for _ in self.hits(p, s)..n {
            let mut best = None;
            for y in (p.1 - 5).max(0)..p.1 + s + 3 {
                for x in (p.0 - 5).max(0)..p.0 + s + 3 {
                    let b = P(x, y);
                    if !self.fits(b, 3) {
                        continue;
                    }
                    let mut score = rng.pick(26) as i32;
                    // Preserve exits on small fluid trees. A refinery's outer
                    // ports have an easy escape; the center one often doesn't.
                    for tree in &self.trees {
                        if tree.len() > 4 {
                            continue;
                        }
                        for &q in tree {
                            if (q.0 - x - 1).abs() <= 4 && (q.1 - y - 1).abs() <= 4 {
                                for d in 0..4 {
                                    let u = q.step(d, 1);
                                    if u.0 >= x && u.0 < x + 3 && u.1 >= y && u.1 < y + 3 {
                                        score -= 34;
                                    }
                                }
                            }
                        }
                    }
                    // Prefer contacts to slivers of space around new beacons.
                    for side in 0..4 {
                        for c in Self::face(b, side) {
                            if !self.free(c) {
                                score += 3;
                            }
                        }
                    }
                    for a in &self.machines {
                        if b.touches(a.p) {
                            score += if self.hits(a.p, self.m.jobs[a.r].size) < n {
                                12
                            } else {
                                -16
                            };
                        }
                    }
                    if best.map_or(true, |(v, _)| score > v) {
                        best = Some((score, b))
                    }
                }
            }
            if let Some((_, b)) = best {
                self.beacon(b)
            } else {
                break;
            }
        }
    }
    fn capacity(&self, r: usize) -> f64 {
        let j = &self.m.jobs[r];
        self.machines
            .iter()
            .filter(|a| a.r == r)
            .map(|a| j.base(self.plan.speed) + self.m.bonus[self.hits(a.p, j.size)])
            .sum()
    }
    fn fluids(&mut self, rng: &mut Rng) -> bool {
        let mut wet = self.m.wet.clone();
        rng.shuffle(&mut wet[2..5]);
        rng.shuffle(&mut wet[6..]);
        for &r in &wet {
            let j = &self.m.jobs[r];
            let target = j.work * self.plan.rate;
            if target < 1e-8 {
                continue;
            }
            while self.capacity(r) + 1e-7 < target {
                if !self.plant(r, rng) {
                    return false;
                }
                let k = self.machines.iter().rposition(|a| a.r == r).unwrap();
                let mut n = self.plan.wet;
                // Avoid sealing all five refinery outlets before the cracking
                // tree can grow. Seek exposure from previously placed beacons.
                if j.size == 5 {
                    n = n.min(5);
                }
                if self.plan.dry < 2. {
                    let missing = target - self.capacity(r);
                    let hits = self.hits(self.machines[k].p, j.size);
                    while n > hits && self.m.bonus[n - 1] - self.m.bonus[hits] + 1e-7 >= missing {
                        n -= 1;
                    }
                }
                self.boost(k, n, rng);
            }
        }
        true
    }

    // The routing contract is a hypergraph: one transfer demand per material,
    // with sets of producers and consumers. Size parallel lanes by the total rate.
    fn inputs(&mut self, rng: &mut Rng) -> bool {
        let mut feeds = self.m.feeds.clone();
        rng.shuffle(&mut feeds);
        for (r, rate) in feeds {
            let mut left = (rate * self.plan.rate / 27.69).ceil() as usize;
            while left > 0 {
                let mut best = None;
                for d in [0, 1, 3] {
                    let length = if d == 0 { self.w } else { self.h - 1 };
                    for i in 0..length - 2 {
                        let p = match d {
                            0 => P(i, 2),
                            1 => P(self.w - 5, i),
                            _ => P(2, i),
                        };
                        if !self.fits(p, 3) {
                            continue;
                        }
                        let arms = Self::face(p, d)
                            .into_iter()
                            .filter(|&q| self.free(q) && self.free(q.step(d, 1)))
                            .collect::<Vec<_>>();
                        if arms.is_empty() {
                            continue;
                        }
                        let cost = p.1 + rng.pick(10) as i32 - 14 * arms.len().min(left) as i32;
                        if best.as_ref().map_or(true, |(c, _, _, _)| cost < *c) {
                            best = Some((cost, p, d, arms));
                        }
                        if d != 0 && p.1 > self.bottom + 12 {
                            break;
                        }
                    }
                }
                let Some((_, p, d, arms)) = best else {
                    return false;
                };
                self.machine(p, r, 0);
                for q in arms.into_iter().take(left) {
                    self.add(q, self.m.arm, d);
                    self.add(q.step(d, 1), self.m.belt, d ^ 2);
                    left -= 1;
                }
            }
        }
        true
    }
    fn face(p: P, d: usize) -> [P; 3] {
        let center = p.add(P(1, 1)).step(d, 2);
        [center, center.step(d ^ 1, 1), center.step(d ^ 1, -1)]
    }
    fn link(&mut self, r: usize, left: usize, rng: &mut Rng) -> usize {
        let j = &self.m.jobs[r];
        let mut best = None;
        for &a in &self.machines {
            let source = a.r == r;
            if !source && (!j.sinks.contains(&a.r) || j.wet()) {
                continue;
            }
            let mut dirs = [0, 1, 2, 3];
            rng.shuffle(&mut dirs);
            for d in dirs {
                for offset in [0, 1, -1, 2, -2] {
                    let q = a.p.step(d, 4).step(d ^ 1, offset);
                    if !self.fits(q, 3) {
                        continue;
                    }
                    let arms = Self::face(a.p, d)
                        .into_iter()
                        .filter(|&z| {
                            let t = z.step(d, 1).sub(q);
                            t.0 >= 0 && t.1 >= 0 && t.0 < 3 && t.1 < 3 && self.free(z)
                        })
                        .collect::<Vec<_>>();
                    if arms.is_empty() {
                        continue;
                    }
                    let cost = q.1 / 2 + rng.pick(15) as i32 - 40 * left.min(arms.len()) as i32;
                    if best.as_ref().map_or(true, |(c, _, _, _, _)| cost < *c) {
                        best = Some((cost, source, q, d, arms));
                    }
                }
            }
        }
        if let Some((_, source, q, d, arms)) = best {
            let new = if source {
                let Some(s) = j
                    .sinks
                    .iter()
                    .copied()
                    .filter(|&s| !self.m.jobs[s].wet())
                    .max_by_key(|&s| {
                        let job = &self.m.jobs[s];
                        let count = self.machines.iter().filter(|a| a.r == s).count();
                        ((self.plan.rate * job.work / (count + 1) as f64) * 100.) as i32
                    })
                else {
                    return 0;
                };
                s
            } else {
                r
            };
            self.machine(q, new, 0);
            let n = arms.len().min(left);
            for z in arms.into_iter().take(n) {
                self.add(z, self.m.arm, if source { d ^ 2 } else { d });
            }
            return n;
        }
        0
    }
    fn solids(&mut self, rng: &mut Rng) -> bool {
        if !self.inputs(rng) {
            return false;
        }
        let mut edges: Vec<_> = self
            .m
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| !j.wet() && j.ips > 0.)
            .map(|(i, _)| i)
            .collect();
        rng.shuffle(&mut edges);
        while !edges.is_empty() {
            // Grow out from already placed endpoints first, leaving isolated
            // components to nucleate in the next free pocket.
            let i = (0..edges.len())
                .max_by_key(|&i| {
                    let j = &self.m.jobs[edges[i]];
                    if self
                        .machines
                        .iter()
                        .any(|a| a.r == edges[i] || j.sinks.contains(&a.r))
                    {
                        2
                    } else {
                        1
                    }
                })
                .unwrap();
            let r = edges.swap_remove(i);
            let j = &self.m.jobs[r];
            let mut left = (j.ips * self.plan.rate / 27.69).ceil() as usize;
            while left > 0 {
                let n = self.link(r, left, rng);
                if n == 0 {
                    let mut seed = None;
                    for y in 0..self.h - 3 {
                        let x0 = rng.pick((self.w - 2) as usize) as i32;
                        for x in 0..self.w - 2 {
                            let p = P((x + x0) % (self.w - 2), y);
                            if self.fits(p, 3)
                                && (0..4).any(|d| {
                                    self.fits(p.step(d, 4), 3)
                                        && Self::face(p, d).iter().all(|&a| self.free(a))
                                })
                            {
                                seed = Some(p);
                                break;
                            }
                        }
                        if seed.is_some() {
                            break;
                        }
                    }
                    let Some(p) = seed else { return false };
                    self.machine(p, r, 0);
                } else {
                    left -= n;
                }
            }
        }
        true
    }

    // Fill the remainder with a maximal set of disjoint sites. Sites don't
    // have roles yet: solve beacon sharing before assigning work to the seats.
    fn pack(&mut self, rng: &mut Rng) -> bool {
        let m = self.m;
        let plan = self.plan;
        let mut slots = vec![];
        let mut row = 0;
        let max_sites = (195. * plan.rate + 50.) as usize;
        let structured = rng.pick(2) == 0;
        let stagger = plan.dry > 1.4 || rng.pick(2) == 1;
        while row + 3 <= self.h && slots.len() < max_sites {
            let flip = rng.pick(2) > 0;
            let mut count = 0;
            // Below the irregular placements, align the sparse substation
            // holes with a packing pass. Alternating offsets exposes up to
            // four neighbors across a seam instead of just three.
            let clear = structured && row >= self.bottom;
            let shift = if stagger && row / 3 % 2 == 0 {
                if clear {
                    2
                } else {
                    1
                }
            } else {
                0
            };
            for i in shift..self.w - 2 {
                if clear && (i - shift) % 3 != 0 {
                    continue;
                }
                let x = if !clear && flip { self.w - 3 - i } else { i };
                let p = P(x, row);
                if self.fits(p, 3) {
                    self.mark(p, 3, 8);
                    slots.push(p);
                    count += 1;
                }
            }
            row += if clear || count * 3 == self.w { 3 } else { 1 };
        }
        let mut deficit: Vec<_> = m
            .jobs
            .iter()
            .enumerate()
            .map(|(i, j)| {
                if j.wet() {
                    0.
                } else {
                    j.work * plan.rate - self.capacity(i)
                }
            })
            .collect();
        let target = plan.dry;
        let speed = plan.speed;
        // An efficiency-loaded non-prod machine and an unboosted lab are
        // cheap to run. Let them buy seats outside beacon reach, leaving
        // the shared speed bonuses to the power-hungry prod machines.
        let mut reserve = 0;
        let mut n0 = 0;
        for (i, &v) in deficit.iter().enumerate() {
            let j = &m.jobs[i];
            if plan.conserve && (i == m.lab || !j.prod) {
                reserve += (v.max(0.) / j.base(speed)).ceil() as usize;
            } else {
                n0 += (v.max(0.) / (j.base(speed) + 0.9 * target.sqrt())).ceil() as usize;
            }
        }
        let mut in_use = vec![false; slots.len()];
        let mut hits: Vec<_> = slots.iter().map(|&p| self.hits(p, 3)).collect();
        let mut fixed: Vec<_> = self
            .machines
            .iter()
            .map(|a| self.hits(a.p, m.jobs[a.r].size))
            .collect();
        let mut limit =
            (reserve + n0 + ((n0 + self.machines.len() / 2) as f64 * target / 8.) as usize)
                .min(slots.len());
        // Sparse influence lists keep the marginal search quadratic rather than cubic.
        let mut neighbors = vec![vec![]; slots.len()];
        for (i, &p) in slots.iter().enumerate() {
            for k in i + 1..slots.len() {
                if slots[k].1 > p.1 + 5 {
                    break;
                }
                if slots[k].touches(p) {
                    neighbors[k].push(i);
                    neighbors[i].push(k);
                }
            }
        }
        let assigned: Vec<Vec<_>> = slots
            .iter()
            .map(|&p| {
                self.machines
                    .iter()
                    .enumerate()
                    .filter_map(|(k, a)| p.touches(a.p).then_some(k))
                    .collect()
            })
            .collect();
        let mut chosen = 0;
        let mut order = vec![];
        for _ in 0..8 {
            // Greedily maximize marginal useful speed. Penalize erasing a
            // good seat and avoid blanket speed coverage in low-watt plans.
            let lit = limit.saturating_sub(reserve);
            let desired =
                (((lit + self.machines.len() / 2) as f64 * target / (9. + target)).round()
                    as usize)
                    .min(limit);
            let mut queue = BinaryHeap::new();
            let jitter: Vec<_> = (0..limit).map(|_| rng.unit() * 0.12).collect();
            for i in 0..lit {
                if !in_use[i] {
                    queue.push((i32::MAX, i));
                }
            }
            // Diminishing marginal returns: lazily refresh only sites at
            // the head of the queue instead of rescoring the entire sheet.
            while chosen < desired {
                if Instant::now() >= self.stop {
                    return false;
                }
                let Some((_, i)) = queue.pop() else { break };
                let gain = |n: usize| {
                    let excess = (n as f64 + 1. - target).clamp(0., 1.);
                    (m.bonus[n + 1] - m.bonus[n]) * (1. - 1.25 * excess)
                };
                let mut score = jitter[i] - m.bonus[hits[i]] * 0.36;
                for &k in &neighbors[i] {
                    if k < lit && !in_use[k] {
                        score += gain(hits[k]);
                    }
                }
                for &k in &assigned[i] {
                    let r = self.machines[k].r;
                    let j = &m.jobs[r];
                    score += if j.wet() || (!j.prod && speed <= 1) {
                        -0.24
                    } else if deficit[r] < 0. {
                        0.
                    } else {
                        gain(fixed[k])
                    };
                }
                let key = (score * 10000.) as i32;
                if queue.peek().map_or(false, |&(v, _)| v > key) {
                    queue.push((key, i));
                    continue;
                }
                if score < 0. && target < 2. {
                    break;
                }
                let p = slots[i];
                in_use[i] = true;
                chosen += 1;
                self.beacon(p);
                for &k in &neighbors[i] {
                    hits[k] += 1;
                }
                for (k, a) in self.machines.iter().enumerate() {
                    if p.touches(a.p) {
                        let n = fixed[k];
                        fixed[k] += 1;
                        deficit[a.r] -= m.bonus[n + 1] - m.bonus[n];
                    }
                }
            }
            let mut need = deficit.clone();
            order.clear();
            let mut pool: Vec<_> = (0..limit).filter(|&i| !in_use[i]).collect();
            pool.sort_unstable_by_key(|&i| (hits[i], Reverse(i)));
            // Give labs a common speed grade (the analytical lab bank
            // takes one loadout), with the inlet labs included in its mean.
            let mut bins = [0usize; 24];
            for &i in &pool {
                bins[hits[i]] += 1
            }
            let l = m.lab;
            let labs: Vec<_> = self
                .machines
                .iter()
                .enumerate()
                .filter(|(_, a)| a.r == l)
                .map(|(k, _)| fixed[k])
                .collect();
            let lab_hits = if plan.conserve {
                0
            } else {
                (0..bins.len())
                    .rev()
                    .filter(|&n| {
                        let missing = labs.iter().map(|&k| m.bonus[n] - m.bonus[k]).sum::<f64>();
                        let extra = (n + 1..bins.len())
                            .map(|k| bins[k] as f64 * (m.bonus[k] - m.bonus[n]))
                            .sum::<f64>();
                        bins[n] > 0
                            && extra >= missing - 1e-8
                            && bins[n..].iter().sum::<usize>() as f64 * (0.8 + m.bonus[n])
                                >= need[l] + missing.abs()
                    })
                    .min_by_key(|&n| ((n as f64 - target * 0.85).abs() * 100.) as usize)
                    .unwrap_or(0)
            };
            // Replace enough seats with faster ones to compensate for slow inlet labs.
            let cap = 0.8 + m.bonus[lab_hits];
            let mut missing = labs
                .iter()
                .map(|&n| m.bonus[lab_hits] - m.bonus[n])
                .sum::<f64>();
            let mut count = (plan.rate * m.jobs[l].work / cap).ceil() as i32 - labs.len() as i32;
            pool.reverse();
            pool.retain(|&i| {
                let n = hits[i];
                if count > 0 && (n == lab_hits || (n > lab_hits && missing > 1e-8)) {
                    missing -= m.bonus[n] - m.bonus[lab_hits];
                    count -= 1;
                    need[l] -= 0.8 + m.bonus[n];
                    order.push((i, l));
                    false
                } else {
                    true
                }
            });
            pool.reverse();
            if plan.conserve {
                // Match unboosted positions to the cheap load first.
                pool.retain(|&i| {
                    if hits[i] > 0 {
                        return true;
                    }
                    if let Some(r) = need
                        .iter()
                        .enumerate()
                        .position(|(r, &n)| n > 1e-7 && !m.jobs[r].prod)
                    {
                        need[r] -= m.jobs[r].base(speed);
                        order.push((i, r));
                        false
                    } else {
                        true
                    }
                });
            }
            for i in pool.into_iter().rev() {
                let bonus = m.bonus[hits[i]];
                let mut best = None;
                for (r, &v) in need.iter().enumerate() {
                    if v <= 1e-7 {
                        continue;
                    }
                    let j = &m.jobs[r];
                    let cap = j.base(speed) + bonus;
                    let score = if v <= cap + 1e-7 {
                        2. - (cap - v) / cap
                    } else {
                        0.85 + 0.001 * v
                    } + if j.prod && hits[i] > 0 { 0.5 } else { 0. };
                    if best.map_or(true, |(s, _)| score > s) {
                        best = Some((score, r));
                    }
                }
                let Some((_, r)) = best else { break };
                need[r] -= m.jobs[r].base(speed) + bonus;
                order.push((i, r));
            }
            let lack: usize = need
                .iter()
                .enumerate()
                .map(|(r, &v)| {
                    ((v - 1e-7).max(0.) / (m.jobs[r].base(speed) + 0.9 * target.sqrt())).ceil()
                        as usize
                })
                .sum();
            if lack == 0 {
                for &(i, r) in &order {
                    self.machine(slots[i], r, 0);
                }
                return true;
            }
            if limit == slots.len() {
                break;
            }
            let step = (lack as f64 * (1. + target / 10.)).ceil() as usize;
            limit = (limit + step).min(slots.len());
        }
        false
    }
    fn finish(&self, ctx: &SynthContext<'_>) -> Option<Layout> {
        let m = self.m;
        let first = self.equipment[0].y;
        let h = ((self.bottom + 1) / 2 * 2).max((self.bottom + 7 - first) / 18 * 18 + first + 2);
        let mut layout = Layout::new(self.w, h);
        for &s in &self.equipment {
            if s.proto != m.sub || s.y + 2 <= h {
                layout.insert(m.pt, s).ok()?;
            }
        }
        for &b in &self.beacons {
            layout
                .insert(
                    m.pt,
                    EntitySpec::new(m.beacon, b.0, b.1, 0).with_modules(&[m.speed, m.speed]),
                )
                .ok()?;
        }
        let mut machines = self.machines.clone();
        let labs: Vec<_> = machines
            .iter()
            .enumerate()
            .filter(|(_, a)| a.r == m.lab)
            .map(|(i, a)| (i, self.hits(a.p, 3)))
            .collect();
        let mean = labs.iter().map(|&(_, n)| m.bonus[n]).sum::<f64>() / labs.len() as f64;
        let &(first, _) = labs
            .iter()
            .filter(|&&(_, n)| m.bonus[n] <= mean + 1e-8)
            .max_by_key(|&&(_, n)| n)?;
        machines.swap(0, first);
        for a in machines {
            let j = &m.jobs[a.r];
            let mut mods = [if j.prod { m.prod } else { m.eff }; 4];
            if !j.prod {
                mods[..self.plan.speed.min(j.slots)].fill(m.speed);
            }
            let mut spec = EntitySpec::new(j.proto, a.p.0, a.p.1, (a.dir * 4) as u8)
                .with_modules(&mods[..j.slots]);
            if a.r != m.lab {
                spec.recipe = a.r as u32;
            }
            layout.insert(m.pt, spec).ok()?;
        }
        stamp_recipe_fluids(&mut layout, m.pt, ctx.recipes);
        Some(layout)
    }
}

type Point = ([f64; 3], SynthCandidate);
fn retain(front: &mut Vec<Point>, point: Point) {
    let beats = |a: [f64; 3], b: [f64; 3]| (0..3).all(|i| a[i] >= b[i] - 1e-8);
    if !front.iter().any(|q| beats(q.0, point.0)) {
        front.retain(|q| !beats(point.0, q.0));
        front.push(point);
    }
}
// Each worker keeps its own archive. Reuse a routed wet core across multiple
// coverage targets and module policies rather than rerouting every proposal.
fn worker(ctx: &SynthContext<'_>, m: &Model<'_>, stop: Instant, k: usize) -> Vec<Point> {
    let mut rng = Rng(ctx
        .seed
        .wrapping_add(123456789)
        .wrapping_mul(9827351 + k as u64 * 90127)
        | 1);
    let mut front = vec![];
    let mut tries = 0;
    let mut seeds: Vec<Board<'_>> = vec![];
    while Instant::now() < stop {
        tries += 1;
        let (rate, wet) = if seeds.is_empty() {
            (1.2 + rng.unit() * 2.5, 1 + rng.pick(3))
        } else {
            let wet = match (tries + k) % 8 {
                0 => 1,
                1 => 2,
                2 | 3 => 3,
                4 => 4,
                5 => 5,
                6 => 6,
                _ => 7,
            };
            let max = if wet >= 3 { 14.5 } else { 11.5 };
            (5. + rng.unit() * (max - 5.), wet)
        };
        let rate = rate.max(ctx.min_spm / 60. + 0.01);
        let width = (rate * 1300.).sqrt() * (0.7 + 0.55 * rng.unit());
        let plan = Policy {
            rate,
            wet,
            dry: wet as f64,
            speed: 1,
            width: ((width as i32 + 5) / 6 * 6).max(42),
            conserve: false,
        };
        let mut core = Board::new(m, plan, stop);
        if !core.fluids(&mut rng) {
            if seeds.is_empty() || rng.pick(10) != 0 {
                continue;
            }
            core = seeds[rng.pick(seeds.len())].clone();
        } else {
            // Score fragmentation by the area not recoverable as dry seats.
            let utility = |b: &Board<'_>| {
                let mut scratch = b.clone();
                let mut loss = scratch.bottom * scratch.w;
                for y in 0..scratch.bottom - 2 {
                    for x in 0..scratch.w - 2 {
                        let p = P(x, y);
                        if scratch.fits(p, 3) {
                            scratch.mark(p, 3, 8);
                            loss -= 9;
                        }
                    }
                }
                (loss as f64 + 450.) / b.plan.rate
            };
            if let Some(old) = seeds.iter_mut().find(|b| b.plan.wet == wet) {
                if utility(&core) < utility(old) {
                    *old = core.clone();
                }
            } else {
                seeds.push(core.clone());
            }
        }
        let wet = core.plan.wet;
        let rate = core.plan.rate;
        for variant in 0..4 {
            if Instant::now() >= stop {
                break;
            }
            let (dry, speed) = match variant {
                3 if wet >= 3 && rng.pick(2) == 0 => (8. + rng.unit() * 13., 4),
                0 => match wet {
                    1 => (1., rng.pick(2)),
                    2 => (1.4 + rng.unit() * 0.5, 1),
                    3 => (2. + rng.unit() * 0.8, 1 + rng.pick(3)),
                    4 => (3. + rng.unit(), 3),
                    5 => (4. + rng.unit() * 2., 4),
                    6 => (7. + rng.unit() * 3., 4),
                    _ => (11. + rng.unit() * 5., 4),
                },
                1 if wet < 3 => (1. + rng.unit() * 0.5, 1),
                2 if wet < 4 => (if wet == 1 { 1. } else { 1. + rng.unit() * 1.3 }, 1),
                2 if wet >= 5 => (4.5 + rng.unit() * 3., 4),
                1 if wet > 4 => (8. + rng.unit() * 8., 4),
                1 => (2. + rng.unit() * 1.5, 4),
                _ => (1.65 + rng.unit() * 2., 1 + rng.pick(4)),
            };
            let mut b = core.clone();
            b.plan.dry = dry;
            b.plan.speed = speed;
            b.plan.conserve = wet <= 3
                && (variant == 2 || (variant == 0 && wet == 1) || variant == 3 && speed == 1);
            if !b.solids(&mut rng)
                || Instant::now() >= stop
                || !b.pack(&mut rng)
                || Instant::now() >= stop
            {
                continue;
            }
            let Some(layout) = b.finish(ctx) else {
                continue;
            };
            if Instant::now() >= stop {
                break;
            }
            let g = verify_and_evaluate_factory(
                "probe",
                &layout,
                ctx.catalog,
                ctx.protos,
                ctx.recipes,
                ctx.min_spm,
            );
            if g.valid {
                let mode = if b.plan.conserve { "eco" } else { "mix" };
                let label = format!("{mode}{wet}-d{dry:.1}-s{speed}-{:03.0}-{k}", rate * 60.);
                retain(
                    &mut front,
                    (
                        [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms],
                        SynthCandidate { label, layout },
                    ),
                );
            }
        }
    }
    front
}

// Thin near-duplicates by marginal hypervolume, always preserving the extrema.
// Sweep descending UPS slices; each contribution is the uncovered area below
// the new rectangle at that slice.
fn shortlist(mut front: Vec<Point>) -> Vec<SynthCandidate> {
    const KEEP: usize = 32;
    front.sort_by(|a, b| b.0[2].total_cmp(&a.0[2]));
    let mut keep = vec![false; front.len()];
    for axis in 0..3 {
        if let Some(i) =
            (0..front.len()).max_by(|&a, &b| front[a].0[axis].total_cmp(&front[b].0[axis]))
        {
            keep[i] = true;
        }
    }
    let mut selected = keep.iter().filter(|&&x| x).count();
    while selected < front.len().min(KEEP) {
        let chosen: Vec<_> = front
            .iter()
            .zip(&keep)
            .filter_map(|(p, &on)| on.then_some(p.0))
            .collect();
        let mut extra = vec![0.; front.len()];
        let mut skyline: Vec<[f64; 3]> = vec![];
        for j in 0..=chosen.len() {
            let high = if j == 0 {
                f64::INFINITY
            } else {
                chosen[j - 1][2]
            };
            let low = if j == chosen.len() { 0. } else { chosen[j][2] };
            for (i, &([x, y, z], _)) in front.iter().enumerate() {
                if keep[i] || z <= low {
                    continue;
                }
                let mut left = 0.;
                let mut area = 0.;
                for &[a, b, _] in &skyline {
                    area += (x.min(a) - left) * (y - b).max(0.);
                    left = x.min(a);
                    if left >= x {
                        break;
                    }
                }
                extra[i] += (area + (x - left) * y) * (z.min(high) - low);
            }
            if let Some(&p) = chosen.get(j) {
                skyline.retain(|q| q[0] > p[0] || q[1] > p[1]);
                if !skyline.iter().any(|q| q[0] >= p[0] && q[1] >= p[1]) {
                    skyline.push(p);
                    skyline.sort_by(|a, b| a[0].total_cmp(&b[0]));
                }
            }
        }
        let Some(i) = (0..front.len())
            .filter(|&i| !keep[i])
            .max_by(|&a, &b| extra[a].total_cmp(&extra[b]))
        else {
            break;
        };
        keep[i] = true;
        selected += 1;
    }
    front
        .into_iter()
        .zip(keep)
        .filter_map(|((_, c), on)| on.then_some(c))
        .collect()
}
fn search(ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
    let stop = Instant::now()
        + Duration::from_secs_f64(
            (ctx.budget_secs - (ctx.budget_secs * 0.03).clamp(0.12, 0.8)).max(0.),
        );
    let model = &Model::new(ctx);
    let mut front = vec![];
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..std::thread::available_parallelism()
            .map_or(4, usize::from)
            .min(8))
            .map(|k| s.spawn(move || worker(ctx, model, stop, k)))
            .collect();
        for handle in workers {
            for p in handle.join().unwrap() {
                retain(&mut front, p);
            }
        }
    });
    shortlist(front)
}

#[cfg(test)]
mod tests {
    use super::*;
    use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};

    #[test]
    fn a_fresh_stamp_runs_the_whole_science_chain() {
        let catalog = factorio_data::Catalog::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/catalog.json"),
        )
        .unwrap();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let ctx = SynthContext {
            catalog: &catalog,
            protos: &protos,
            recipes: &recipes,
            min_spm: 30.,
            seed: 719,
            budget_secs: 2.,
        };
        // Give the planner only the catalog, not a routed seed or a preferred stamp size.
        let plans = Candidate.synthesize(&ctx);
        assert!(!plans.is_empty());
        for plan in plans {
            // Rebuild demands independently: neither the planner's rate nor its routing estimates count.
            let g = crate::synth::verify_and_evaluate_factory(
                &plan.label,
                &plan.layout,
                &catalog,
                &protos,
                &recipes,
                ctx.min_spm,
            );
            assert!(g.valid, "{:?}", g.violations);
            assert!(g.di_ips > 0. && g.belt_ips > 0.);
        }
    }
}
