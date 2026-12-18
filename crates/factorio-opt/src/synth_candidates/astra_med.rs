//! Flow-scaled packing with an explicit market for beacon coverage and DI sites.
use crate::{
    router::{AllowedModes, FreeFormRouter},
    synth::*,
    ProductionRouter,
};
use factorio_eval::flow::{solve_flow, FlowProblem, MachineGroup, ObjectiveSpec};
use factorio_layout::{EntitySpec, Layout, ProtoId, NORTH, SOUTH};
use rayon::prelude::*;
use std::time::Instant;

pub struct Candidate;
struct Rand(u64);
impl Rand {
    fn pick(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 as usize) % n
    }
    fn unit(&mut self) -> f64 {
        self.pick(1000000) as f64 / 1000000.
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in 1..v.len() {
            v.swap(i, self.pick(i + 1))
        }
    }
}
struct Job {
    pid: ProtoId,
    slots: usize,
    prod: bool,
    work: f64,
    wet: usize,
    inputs: Vec<usize>,
}
struct Model {
    jobs: Vec<Job>,
    boost: [f64; 16],
    prod: u8,
    speed: u8,
    eff: u8,
    beacon: ProtoId,
}
impl Model {
    fn new(c: &SynthContext) -> Self {
        let recipes = &c.recipes.recipes;
        let mut jobs = vec![];
        let mut groups = vec![];
        for (i, r) in recipes.iter().enumerate() {
            let name = default_machine_for_category(&r.category);
            let e = c.catalog.entity(name).unwrap();
            let slots = e.module_slots.unwrap() as usize;
            let prod = r.productivity_eligible;
            // Exclude alternate petroleum paths: the resulting material balance has a unique ray.
            if r.name != "basic-oil-processing" {
                groups.push(MachineGroup {
                    recipe_index: i,
                    machine_count: 1000.,
                    crafts_per_second_per_machine: 1.,
                    productivity: if prod { 0.06 * slots as f64 } else { 0. },
                })
            }
            let inputs = r
                .ingredients
                .iter()
                .filter_map(|(n, _)| c.recipes.id(n).map(|k| k as usize))
                .collect();
            jobs.push(Job {
                pid: c.protos.id(name).unwrap(),
                slots,
                prod,
                work: r.energy_seconds / e.crafting_speed.unwrap(),
                wet: recipe_fluid_bindings(&r.name).len(),
                inputs,
            });
        }
        let report = solve_flow(&FlowProblem {
            recipes: recipes.clone(),
            groups,
            supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
            objective: ObjectiveSpec {
                produced_items: PRODUCED_SCIENCE_PACKS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                imported_items: vec!["space-science-pack".into()],
            },
            sink_rate_cap_per_s: Some(1.),
            transport_caps: vec![],
        })
        .unwrap();
        for (j, r) in jobs.iter_mut().zip(recipes) {
            j.work *= report
                .groups
                .iter()
                .find(|g| g.recipe == r.name)
                .map_or(0., |g| g.rate_crafts_per_s)
                / report.spm;
        }
        jobs.push(Job {
            pid: c.protos.id("lab").unwrap(),
            slots: 2,
            prod: true,
            work: 1. / 3.5,
            wet: 0,
            inputs: PRODUCED_SCIENCE_PACKS
                .iter()
                .map(|s| c.recipes.id(s).unwrap() as usize)
                .collect(),
        });
        let b = c.catalog.entity("beacon").unwrap();
        let mut boost = [0.; 16];
        for (i, v) in boost.iter_mut().enumerate().skip(1) {
            *v = 0.6 * b.distribution_effectivity.unwrap() * b.profile[i - 1] * i as f64;
        }
        let module = |s| c.protos.module_id(s).unwrap();
        Self {
            jobs,
            boost,
            prod: module("productivity-module-2"),
            speed: module("speed-module-2"),
            eff: module("efficiency-module-2"),
            beacon: c.protos.id("beacon").unwrap(),
        }
    }
    fn place(&self, c: &SynthContext, l: &mut Layout, i: usize, p: Site, d: u8, fast: usize) {
        let mut spec = if let Some(j) = self.jobs.get(i) {
            let mut mods = vec![if j.prod { self.prod } else { self.eff }; j.slots];
            if !j.prod {
                mods[..fast].fill(self.speed)
            }
            EntitySpec::new(j.pid, p.x, p.y, d).with_modules(&mods)
        } else {
            EntitySpec::new(self.beacon, p.x, p.y, d).with_modules(&[self.speed; 2])
        };
        if i + 1 < self.jobs.len() {
            spec = spec.with_recipe(i as u32)
        }
        l.insert(c.protos, spec).unwrap();
    }
}
#[derive(Clone, Copy, Debug)]
struct Site {
    x: i32,
    y: i32,
    hits: usize,
    dock: bool,
}
impl Site {
    fn new(x: i32, y: i32) -> Self {
        Self {
            x,
            y,
            hits: 0,
            dock: false,
        }
    }
}
#[derive(Clone, Copy, Debug)]
struct Params {
    target: f64,
    share: f64,
    wet: usize,
    fast: usize,
    space: usize,
    stagger: bool,
    economy: bool,
    stack: bool,
    compact: bool,
}
const BCN: usize = 1000;
impl Model {
    fn pack(&self, c: &SynthContext, r: &mut Rand, a: Params) -> Option<Layout> {
        let mut need: Vec<_> = self.jobs.iter().map(|j| j.work * a.target).collect();
        let mut wet: Vec<_> = (0..need.len())
            .filter(|&i| need[i] > 1e-7 && self.jobs[i].wet > 0)
            .collect();
        r.shuffle(&mut wet);
        wet.sort_by_key(|&i| std::cmp::Reverse(self.jobs[i].wet));
        let oil = wet[0];
        // The first chain determines width; grow height only as needed.
        let mut l = Layout::new(1, 1);
        // Grow shelves to the current flow, leaving perpendicular channels at the sockets.
        let mut y = 3 + r.pick(2) as i32;
        let mut x = 1;
        let mut last = false;
        let mut width = 0;
        let mut next = 0;
        let mut row = 0;
        let mut prev_multi = true;
        while next < wet.len() {
            let i = wet[next];
            let j = &self.jobs[i];
            let size = if i == oil { 5 } else { 3 };
            let add = !last || a.wet >= 2;
            // Stack two transmitters along a refinery's five-tile side for
            // high-UPS points. Keep both ends clear for the socket fanout.
            let stack = a.stack && i == oil;
            let links = if stack { 4 } else { a.wet };
            let flank = |l: &mut Layout, x| {
                if stack {
                    for dy in [-1, 2] {
                        self.place(c, l, BCN, Site::new(x, y + dy), NORTH, 0);
                    }
                } else {
                    self.place(c, l, BCN, Site::new(x, y + (size - 3) / 2), NORTH, 0);
                }
            };
            if (width == 0 && i != oil)
                || (width > 0 && x + size + if add { 3 } else { 0 } > width - 1)
            {
                if width == 0 {
                    width = (x + 1).max(39 + r.pick(15) as i32);
                    let pitch = if a.space == 0 { 3 } else { 4 };
                    width += (7 + i32::from(a.stagger) - width).rem_euclid(pitch);
                }
                y += if row == 0 {
                    9 + r.pick(3) as i32
                } else if prev_multi {
                    7 + r.pick(2) as i32
                } else {
                    5 + r.pick(2) as i32
                };
                row += 1;
                prev_multi = false;
                x = 1 + r.pick(3) as i32;
                last = false;
                continue;
            }
            // Adjacent refineries expose unlike outputs on consecutive tiles.
            if !add && x > 3 && (j.wet > 1 || prev_multi) {
                x += 1;
            }
            if add {
                flank(&mut l, x);
                x += 3;
            }
            let base = 1. - 0.1 * j.slots as f64;
            // When the next link would cross a shelf break, close this chain now.
            let end = need[i] <= base + self.boost[links] + 1e-7;
            let tail = (end && (i == oil || next + 1 == wet.len()))
                || (width > 0 && x + size + 6 + i32::from(!add) > width - 1);
            let close = tail
                && (a.wet == 2 || (!add && a.wet == 1))
                && (width == 0 || x + size + 3 <= width);
            let hits = if tail && !close {
                usize::from(add)
            } else {
                links
            };
            let dir = if row == 0 || j.wet > 1 || prev_multi || row % 2 == 1 {
                NORTH
            } else {
                SOUTH
            };
            self.place(c, &mut l, i, Site::new(x, y), dir, 0);
            x += size;
            if close {
                flank(&mut l, x);
                x += 3;
            }
            prev_multi |= j.wet > 1;
            last = add;
            need[i] -= base + self.boost[hits];
            if need[i] < 1e-7 {
                next += 1;
            }
            if !add && j.wet == 1 {
                x += 1;
            }
        }
        if x > width + 1 {
            return None;
        }
        l.width = width;
        let dry: Vec<_> = (0..need.len()).filter(|&i| need[i] > 1e-7).collect();
        let mut sites = vec![];
        let mut sy = y + if prev_multi || row % 2 == 0 { 6 } else { 4 };
        let pitch = if a.space == 0 { 3 } else { 4 };
        let mut rows = 0;
        let mut target = 0.;
        for &i in &dry {
            let j = &self.jobs[i];
            target += if j.prod {
                (need[i] / (0.6 + 0.9 * (a.share * 8.).sqrt())).max(1.)
            } else {
                (need[i] / (1. + 0.3 * a.fast as f64)).ceil()
            };
        }
        target = target / (1. - a.share) * 0.92;
        loop {
            let mut sx = 2 + i32::from(a.stagger && rows % 2 == 1);
            while sx + 3 <= width - 2 {
                sites.push(Site::new(sx, sy));
                sx += if a.space == 1 && r.pick(3) != 0 {
                    3
                } else {
                    pitch
                };
            }
            rows += 1;
            l.height = sy + 5;
            // Periodic corridors let the router place substations. Between
            // them, vary the number of one-tile insertion seams.
            sy += match (a.space, rows % 4) {
                (_, 0) => 5,
                (0, _) if a.compact => 3,
                (0, 1 | 3) | (1, 3) => 3,
                (3, 2) => 5,
                _ => 4,
            };
            if (sites.len() as f64) < target {
                continue;
            }
            let mut base = l.clone();
            if self.fill(c, r, a, &mut base, &sites, &dry, &need) {
                return Some(base);
            }
            if sites.len() as f64 > target * 1.7 + 80. {
                return None;
            }
        }
    }
    fn fill(
        &self,
        c: &SynthContext,
        r: &mut Rand,
        a: Params,
        l: &mut Layout,
        sites: &[Site],
        dry: &[usize],
        work: &[f64],
    ) -> bool {
        let mut slots = sites.to_vec();
        let n = (slots.len() as f64 * a.share).round() as usize;
        // Greedy coverage auction: value first links most, discount repeated hits.
        let mut near = vec![vec![]; sites.len()];
        for (i, s) in sites.iter().enumerate() {
            for (k, t) in sites.iter().enumerate().skip(i + 1) {
                if t.y - s.y > 5 {
                    break;
                }
                if (t.x - s.x).abs() <= 5 {
                    near[i].push(k);
                    near[k].push(i)
                }
            }
        }
        // Identify two-tile docks before assigning recipes. A singleton producer
        // without a direct neighbour needs somewhere to put a belt and arm.
        for (i, s) in slots.iter_mut().enumerate() {
            s.dock = s.x == 2
                || s.x + 5 <= l.width && s.x + 8 > l.width
                || [-1, 1].iter().any(|&side| {
                    near[i].iter().all(|&k| {
                        (sites[k].x - s.x).abs() >= 3
                            || !(1..5).contains(&((sites[k].y - s.y) * side))
                    })
                });
        }
        let mut used = vec![false; sites.len()];
        // An unboosted lab costs very little. For the power extreme
        // leave the edge of the stamp outside beacon reach.
        let quiet = if a.economy {
            ((work[self.jobs.len() - 1] / 0.8).ceil() as i32 * 3 + l.width - 5) / (l.width - 4)
        } else {
            0
        };
        let cutoff = l.height - 5 - 4 * quiet;
        for _ in 0..n {
            let mut best = 0;
            let mut high = f64::NEG_INFINITY;
            for (k, s) in slots.iter().enumerate() {
                if used[k] {
                    continue;
                }
                if quiet > 0 && s.y > cutoff {
                    continue;
                }
                let mut v = r.unit() * 1.1 - self.boost[s.hits] - if s.dock { 0.28 } else { 0. };
                for &i in &near[k] {
                    if !used[i] {
                        let h = slots[i].hits;
                        v += self.boost[h + 1] - self.boost[h]
                    }
                }
                if v > high {
                    high = v;
                    best = k;
                }
            }
            if !high.is_finite() {
                return false;
            }
            used[best] = true;
            for &i in &near[best] {
                slots[i].hits += 1;
            }
            self.place(c, l, BCN, slots[best], NORTH, 0);
        }
        let mut free: Vec<_> = slots
            .into_iter()
            .zip(used)
            .filter_map(|(s, b)| (!b).then_some(s))
            .collect();
        let mut remaining = work.to_vec();
        let lab = self.jobs.len() - 1;
        let mut order = vec![lab];
        let mut seen = vec![false; work.len()];
        seen[lab] = true;
        let mut pos: Vec<Vec<Site>> = vec![vec![]; work.len()];
        let mut parent = vec![lab; work.len()];
        let mut k = 0;
        while k < order.len() {
            let i = order[k];
            k += 1;
            let mut ins = self.jobs[i].inputs.clone();
            r.shuffle(&mut ins);
            for t in ins {
                if !seen[t] && dry.contains(&t) {
                    seen[t] = true;
                    parent[t] = i;
                    order.push(t)
                }
            }
        }
        for &i in dry {
            if !seen[i] {
                order.push(i)
            }
        }
        // Give all labs the same rate, and check that the whole batch fits.
        let mut counts = [0usize; 16];
        for s in &free {
            counts[s.hits] += 1;
        }
        for i in order {
            let j = &self.jobs[i];
            let mut lab_hits = None;
            while remaining[i] > 1e-7 {
                let mut high = f64::NEG_INFINITY;
                let mut idx = None;
                for (k, s) in free.iter().enumerate() {
                    if lab_hits.is_some_and(|h| s.hits != h) {
                        continue;
                    }
                    let mut v = r.unit()
                        + if a.economy && j.slots == 2 {
                            -4. * s.hits as f64
                        } else if j.prod {
                            self.boost[s.hits] * 3.
                        } else {
                            -(s.hits as f64) * 1.5
                        };
                    if i == lab
                        && lab_hits.is_none()
                        && counts[s.hits] as f64 * (0.8 + self.boost[s.hits]) < remaining[i]
                    {
                        continue;
                    }
                    if pos[i].is_empty() && s.dock {
                        v += if remaining[i] < 3. { 3. } else { 1. };
                    }
                    if pos[i].is_empty() && i != lab {
                        for t in &pos[parent[i]] {
                            let dx = (s.x - t.x).abs();
                            let dy = (s.y - t.y).abs();
                            if dx == 4 && dy < 3 || dy == 4 && dx < 3 {
                                v += 10.;
                                break;
                            }
                            if dx + dy <= 6 {
                                v += 1.
                            }
                        }
                    }
                    if v > high {
                        high = v;
                        idx = Some(k)
                    }
                }
                let Some(idx) = idx else { return false };
                let s = free.swap_remove(idx);
                pos[i].push(s);
                if i == lab {
                    lab_hits = Some(s.hits)
                }
                let base = if j.prod {
                    1. - j.slots as f64 * 0.1
                } else {
                    1.
                };
                let speed = base + self.boost[s.hits];
                let fast = if j.prod {
                    0
                } else {
                    (((remaining[i] - speed) / 0.3 - 1e-7).ceil() as usize).min(a.fast)
                };
                remaining[i] -= speed + 0.3 * fast as f64;
                self.place(c, l, i, s, NORTH, fast);
            }
        }
        true
    }
}

type Entry = ([f64; 3], SynthCandidate);
fn keep(front: &mut Vec<Entry>, e: Entry) {
    if front.iter().any(|p| dominates_3d(p.0, e.0) || p.0 == e.0) {
        return;
    }
    front.retain(|p| !dominates_3d(e.0, p.0));
    front.push(e);
}
// Keep the extremes, then add the layout covering the most as-yet
// uncovered volume. Coordinates need no normalization for this comparison:
// normalizing by the same ideal scales every volume by a common factor.
fn representatives(mut pool: Vec<Entry>, start: Instant, budget: f64) -> Vec<SynthCandidate> {
    if pool.len() <= 30 || start.elapsed().as_secs_f64() > budget - 0.30 {
        pool.sort_by(|a, b| b.0[1].total_cmp(&a.0[1]));
        return pool.into_iter().map(|e| e.1).collect();
    }
    let mut selected = Vec::new();
    let mut points = Vec::new();
    let mut volume = 0.;
    while !pool.is_empty() && selected.len() < 30 {
        let axis = selected.len();
        let mut best = 0;
        let mut high = f64::NEG_INFINITY;
        for (i, (p, _)) in pool.iter().enumerate() {
            if axis >= 3 && i % 32 == 0 && start.elapsed().as_secs_f64() > budget - 0.10 {
                break;
            }
            let score = if axis < 3 {
                p[axis]
            } else {
                // Volume of the intersection with the selected boxes.
                let overlap: Vec<_> = points
                    .iter()
                    .map(|q: &[f64; 3]| std::array::from_fn(|d| q[d].min(p[d])))
                    .collect();
                p.iter().product::<f64>() - normalized_hypervolume_3d(&overlap, [1.; 3])
            };
            if score > high {
                high = score;
                best = i;
            }
        }
        if axis >= 3 && (high < volume * 0.0001 || start.elapsed().as_secs_f64() > budget - 0.10) {
            break;
        }
        let (p, cand) = pool.swap_remove(best);
        points.push(p);
        volume = normalized_hypervolume_3d(&points, [1.; 3]);
        selected.push((p[1], cand));
    }
    selected.sort_by(|a, b| b.0.total_cmp(&a.0));
    selected.into_iter().map(|(_, c)| c).collect()
}
impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "astra_med"
    }
    fn approach(&self) -> &'static str {
        "Parallel LP sizing, staggered packing with marginal beacon bids and dependency-guided insertion, then greedy 3D hypervolume selection"
    }
    fn synthesize(&self, c: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start = Instant::now();
        let m = Model::new(c);
        // Leave room for in-flight routes, archive merge, and volume selection.
        let budget = c.budget_secs - (c.budget_secs * 0.04).min(1.5);
        let all: Vec<_> = (0..rayon::current_num_threads())
            .into_par_iter()
            .map(|id| {
                let mut r = Rand((c.seed ^ ((id + 1) as u64 * 87654321)) | 1);
                let mut front = vec![];
                // On a busy host, reserve another slow iteration rather than
                // assuming fixed millisecond latency for the router and verifier.
                let mut reserve: f64 = 0.;
                let mut previous = Instant::now();
                while start.elapsed().as_secs_f64() + reserve < budget {
                    reserve = (reserve * 0.95)
                        .max(previous.elapsed().as_secs_f64() * 1.8)
                        .min(budget * 0.22);
                    previous = Instant::now();
                    let economy = r.pick(8) == 0;
                    let space = if r.pick(4) == 0 { 1 + r.pick(3) } else { 0 };
                    let a = Params {
                        target: if economy {
                            215. + r.unit() * 200.
                        } else {
                            260. + r.unit() * 235.
                        },
                        share: if economy {
                            0.064 + 0.036 * r.unit()
                        } else {
                            0.102 + r.unit().powi(2) * 0.54
                        },
                        wet: if economy && r.pick(2) == 0 { 1 } else { 2 },
                        fast: if economy { r.pick(2) } else { 1 + r.pick(4) },
                        space,
                        stagger: space == 0 && r.pick(5) != 0,
                        economy,
                        stack: !economy && r.pick(3) != 0,
                        compact: space == 0 && r.pick(2) == 0,
                    };
                    let Some(l) = m.pack(c, &mut r, a) else {
                        continue;
                    };
                    if start.elapsed().as_secs_f64() + reserve >= budget {
                        break;
                    }
                    let Some((mut p, spm)) = build_routing_problem_for_layout(
                        &l,
                        c.catalog,
                        c.protos,
                        c.recipes,
                        AllowedModes {
                            bots: false,
                            ..Default::default()
                        },
                    ) else {
                        continue;
                    };
                    if spm < c.min_spm {
                        continue;
                    }
                    for f in &mut p.fluid_demands {
                        f.endpoints.sort_unstable();
                    }
                    if start.elapsed().as_secs_f64() >= budget {
                        break;
                    }
                    let out = ProductionRouter.route(&p);
                    if start.elapsed().as_secs_f64() >= budget {
                        break;
                    }
                    let g = verify_and_evaluate_factory(
                        "",
                        &out.layout,
                        c.catalog,
                        c.protos,
                        c.recipes,
                        c.min_spm,
                    );
                    if g.valid {
                        keep(
                            &mut front,
                            (
                                [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms],
                                SynthCandidate {
                                    label: format!(
                                        "{}spm-{}b-{}",
                                        g.effective_spm.round() as usize,
                                        g.beacon_count,
                                        if a.economy {
                                            "eco"
                                        } else if a.stack {
                                            "stack"
                                        } else if a.compact {
                                            "tight"
                                        } else if a.stagger {
                                            "offset"
                                        } else {
                                            "open"
                                        }
                                    ),
                                    layout: out.layout,
                                },
                            ),
                        );
                    }
                }
                front
            })
            .collect();
        let mut front = vec![];
        for e in all.into_iter().flatten() {
            keep(&mut front, e)
        }
        representatives(front, start, c.budget_secs)
    }
}
