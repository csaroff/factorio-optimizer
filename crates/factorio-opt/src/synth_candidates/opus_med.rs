//! Phase 2 Bake-off B Track 1 synthesizer slot for `opus_med` (claude-code/claude-opus-5-5:medium).
//!
//! Pipeline per candidate "genome" (target SPM, module/beacon policy, gap/channel geometry, aspect):
//! 1. Analytic sizing: bottom-up crafts/s for all 6 packs (+ closed-form oil/cracking balance),
//!    machine counts from module + expected beacon speed, labs from lab speed.
//! 2. Variable-pitch table placement: every machine/beacon/lab gets a cell in an R x C table whose
//!    column widths / row heights / gaps are derived from the contents (refinery columns widen,
//!    fluid rows get pipe gaps, periodic channels host belts and substations). Simulated annealing
//!    swaps cells to minimise area + DI-adjacency / belt distance + fluid-net spread - beacon value.
//! 3. Sizing fixed point: realised beacon coverage feeds back into machine counts (re-anneal).
//! 4. `ProductionRouter` wires fluids, DI, belts, bots and substations; the official verifier scores.
//! 5. Rayon-parallel evolutionary loop keeps a 3D Pareto archive of verified factories.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use factorio_layout::layout::RecipeId;
use factorio_layout::{EntitySpec, Layout, ProtoId, Rect};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;

use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, default_machine_for_category, dominates_3d,
    recipe_fluid_bindings, stamp_recipe_fluids, verify_and_evaluate_factory, FreeFormSynthesizer,
    SynthCandidate, SynthContext, PRODUCED_SCIENCE_PACKS,
};
use crate::ProductionRouter;

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "opus_med"
    }

    fn approach(&self) -> &'static str {
        "Analytic sizing + SA variable-pitch cell placement (DI/beacon/fluid/area cost) + ProductionRouter, rayon evolutionary 3D Pareto archive"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        run(ctx)
    }
}

// ---------------------------------------------------------------------------------------------
// Static recipe data
// ---------------------------------------------------------------------------------------------

const RECIPES: &[&str] = &[
    "iron-gear-wheel",
    "copper-cable",
    "electronic-circuit",
    "transport-belt",
    "inserter",
    "firearm-magazine",
    "piercing-rounds-magazine",
    "grenade",
    "stone-brick",
    "stone-wall",
    "iron-stick",
    "rail",
    "pipe",
    "engine-unit",
    "electric-furnace",
    "productivity-module",
    "advanced-circuit",
    "plastic-bar",
    "sulfur",
    "sulfuric-acid",
    "battery",
    "lubricant",
    "electric-engine-unit",
    "flying-robot-frame",
    "processing-unit",
    "low-density-structure",
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
    "advanced-oil-processing",
    "heavy-oil-cracking",
    "light-oil-cracking",
];

#[derive(Clone)]
struct RInfo {
    rid: RecipeId,
    name: &'static str,
    proto: ProtoId,
    size: i32,
    slots: usize,
    base_speed: f64,
    energy: f64,
    prod_ok: bool,
    fluid: bool,
    ingredients: Vec<(String, f64)>,
    results: Vec<(String, f64)>,
}

struct Db {
    r: Vec<RInfo>,
    lab: ProtoId,
    beacon: ProtoId,
    m_prod: u8,
    m_speed: u8,
    m_eff: u8,
    profile: Vec<f64>,
    idx_aop: usize,
    idx_hc: usize,
    idx_lc: usize,
}

fn is_fluid(n: &str) -> bool {
    matches!(
        n,
        "water" | "crude-oil" | "heavy-oil" | "light-oil" | "petroleum-gas" | "lubricant" | "sulfuric-acid"
    )
}

impl Db {
    fn new(ctx: &SynthContext<'_>) -> Option<Db> {
        let mut r = Vec::new();
        for &name in RECIPES {
            let rid = ctx.recipes.id(name)?;
            let def = ctx.recipes.get(rid)?;
            let cat = def.category.as_str();
            let mname = default_machine_for_category(cat);
            let proto = ctx.protos.id(mname)?;
            let e = ctx.catalog.entity(mname)?;
            r.push(RInfo {
                rid,
                name,
                proto,
                size: ctx.protos.get(proto).width as i32,
                slots: e.module_slots.unwrap_or(0) as usize,
                base_speed: e.crafting_speed.unwrap_or(1.0),
                energy: def.energy_seconds,
                prod_ok: def.productivity_eligible,
                fluid: !recipe_fluid_bindings(name).is_empty(),
                ingredients: def.ingredients.clone(),
                results: def.results.clone(),
            });
        }
        let profile = ctx
            .catalog
            .entity("beacon")
            .map(|b| b.profile.clone())
            .unwrap_or_default();
        let pos = |n: &str| RECIPES.iter().position(|&x| x == n).unwrap();
        Some(Db {
            r,
            lab: ctx.protos.id("lab")?,
            beacon: ctx.protos.id("beacon")?,
            m_prod: ctx.protos.module_id("productivity-module-2")?,
            m_speed: ctx.protos.module_id("speed-module-2")?,
            m_eff: ctx.protos.module_id("efficiency-module-2")?,
            profile,
            idx_aop: pos("advanced-oil-processing"),
            idx_hc: pos("heavy-oil-cracking"),
            idx_lc: pos("light-oil-cracking"),
        })
    }

    fn prof(&self, n: usize) -> f64 {
        if n == 0 {
            0.0
        } else if n <= self.profile.len() {
            self.profile[n - 1]
        } else {
            1.0 / (n as f64).sqrt()
        }
    }

    fn prod(&self, i: usize) -> f64 {
        if self.r[i].prod_ok {
            0.06 * self.r[i].slots as f64
        } else {
            0.0
        }
    }

    /// Crafts/s required per recipe for `spm` of each produced pack (oil chain balanced exactly).
    fn crafts_needed(&self, spm: f64) -> Vec<f64> {
        let mut rate: HashMap<String, f64> = HashMap::new();
        for p in PRODUCED_SCIENCE_PACKS {
            rate.insert(p.to_string(), spm / 60.0);
        }
        // Producer map (excluding oil block recipes).
        let mut producer: HashMap<&str, usize> = HashMap::new();
        for (i, r) in self.r.iter().enumerate() {
            if i == self.idx_aop || i == self.idx_hc || i == self.idx_lc {
                continue;
            }
            for (it, _) in &r.results {
                producer.insert(it.as_str(), i);
            }
        }
        // Topological order via DFS from packs.
        let mut order: Vec<usize> = Vec::new();
        let mut seen = vec![false; self.r.len()];
        fn dfs(
            db: &Db,
            item: &str,
            producer: &HashMap<&str, usize>,
            seen: &mut [bool],
            order: &mut Vec<usize>,
        ) {
            let Some(&i) = producer.get(item) else { return };
            if seen[i] {
                return;
            }
            seen[i] = true;
            for (ing, _) in &db.r[i].ingredients {
                dfs(db, ing, producer, seen, order);
            }
            order.push(i);
        }
        for p in PRODUCED_SCIENCE_PACKS {
            dfs(self, p, &producer, &mut seen, &mut order);
        }
        order.reverse();
        let mut crafts = vec![0.0; self.r.len()];
        for &i in &order {
            let r = &self.r[i];
            let (item, y) = &r.results[0];
            let need = rate.get(item).copied().unwrap_or(0.0);
            let c = need / (y * (1.0 + self.prod(i)));
            crafts[i] = c;
            for (ing, a) in &r.ingredients {
                *rate.entry(ing.clone()).or_insert(0.0) += c * a;
            }
        }
        // Oil block.
        let pet = rate.get("petroleum-gas").copied().unwrap_or(0.0);
        let hd = rate.get("heavy-oil").copied().unwrap_or(0.0);
        let pr = 1.0 + self.prod(self.idx_aop);
        let pc = 1.0 + self.prod(self.idx_hc);
        let (h, l, g) = (25.0 * pr, 45.0 * pr, 55.0 * pr);
        // pet(x) = g x + (20 pc / 30) * (l x + 0.75 pc (h x - hd))
        let k = 20.0 * pc / 30.0;
        let a = g + k * (l + 0.75 * pc * h);
        let b = k * 0.75 * pc * hd;
        let x = ((pet + b) / a).max(hd / h);
        crafts[self.idx_aop] = x;
        let hc = ((h * x - hd) / 40.0).max(0.0);
        crafts[self.idx_hc] = hc;
        let light = l * x + 30.0 * pc * hc;
        crafts[self.idx_lc] = light / 30.0;
        crafts
    }
}

// ---------------------------------------------------------------------------------------------
// Genome
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Genome {
    spm: f64,
    /// Beacons per production machine (0 = unbeaconed).
    beacon_ratio: f64,
    /// Beacon module mix: number of speed modules per beacon (0..=2), rest efficiency.
    beacon_speed: u8,
    /// Modules for non-productivity recipes: 0 empty, 1 speed, 2 efficiency.
    nonprod_mod: u8,
    /// Expected beacons per beaconed machine (planning).
    exp_beacons: f64,
    gap: i32,
    fluid_gap: i32,
    chan_every: i32,
    chan_w: i32,
    margin: i32,
    aspect: f64,
    empty_frac: f64,
    /// Beacon labs too.
    beacon_labs: bool,
    prune_beacons: bool,
    /// 0 = DI + belts (+ bot fallback), 1 = DI + bots only.
    logistics: u8,
    area_w: f64,
    beacon_w: f64,
    tight: bool,
    sa_ops: f64,
    seed: u64,
}

impl Genome {
    fn random(rng: &mut ChaCha8Rng, seed: u64) -> Genome {
        let beaconed = rng.gen_bool(0.6);
        Genome {
            spm: 31.0 + rng.gen::<f64>().powi(2) * 70.0,
            beacon_ratio: if beaconed { rng.gen_range(0.3..2.0) } else { 0.0 },
            beacon_speed: [2u8, 2, 1, 0][rng.gen_range(0..4)],
            nonprod_mod: rng.gen_range(0..3),
            exp_beacons: rng.gen_range(1.0..6.0),
            gap: rng.gen_range(1..=2),
            fluid_gap: 3,
            chan_every: rng.gen_range(2..=5),
            chan_w: rng.gen_range(2..=4),
            margin: rng.gen_range(1..=3),
            aspect: rng.gen_range(0.7..1.5),
            empty_frac: rng.gen_range(0.0..0.12),
            beacon_labs: rng.gen_bool(0.5),
            prune_beacons: rng.gen_bool(0.5),
            logistics: 0,
            area_w: rng.gen_range(0.04..0.25),
            beacon_w: rng.gen_range(4.0..20.0),
            tight: rng.gen_bool(0.5),
            sa_ops: 1.5e7,
            seed,
        }
    }

    fn mutate(&self, rng: &mut ChaCha8Rng, seed: u64) -> Genome {
        let mut g = self.clone();
        g.seed = seed;
        let n = rng.gen_range(1..=3);
        for _ in 0..n {
            match rng.gen_range(0..18) {
                17 => g.tight = !g.tight,
                14 => g.area_w = (g.area_w * rng.gen_range(0.7..1.4)).clamp(0.02, 0.5),
                15 => g.beacon_w = (g.beacon_w * rng.gen_range(0.7..1.4)).clamp(1.0, 40.0),
                16 => g.fluid_gap = rng.gen_range(2..=3),
                12 => g.prune_beacons = !g.prune_beacons,
                13 => g.beacon_labs = !g.beacon_labs,
                0 => g.spm = (g.spm * rng.gen_range(0.85..1.18)).clamp(30.5, 130.0),
                1 => {
                    g.beacon_ratio = if g.beacon_ratio == 0.0 {
                        rng.gen_range(0.3..0.8)
                    } else {
                        (g.beacon_ratio * rng.gen_range(0.75..1.3)).clamp(0.0, 2.5)
                    }
                }
                2 => g.beacon_speed = rng.gen_range(0..=2),
                3 => g.nonprod_mod = rng.gen_range(0..3),
                4 => g.exp_beacons = (g.exp_beacons + rng.gen_range(-0.7..0.7)).clamp(0.5, 6.0),
                5 => g.gap = rng.gen_range(1..=2),
                6 => g.fluid_gap = 3,
                7 => g.chan_every = rng.gen_range(2..=6),
                8 => g.chan_w = rng.gen_range(2..=4),
                9 => g.margin = rng.gen_range(1..=3),
                10 => g.aspect = (g.aspect * rng.gen_range(0.85..1.18)).clamp(0.5, 2.0),
                _ => g.empty_frac = (g.empty_frac + rng.gen_range(-0.04..0.04)).clamp(0.0, 0.2),
            }
        }
        g
    }
}

// ---------------------------------------------------------------------------------------------
// Placement model
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Machine(usize),
    Lab,
    Beacon,
}

struct Link {
    producers: Vec<usize>,
    consumers: Vec<usize>,
    weight: f64,
}

struct FluidNet {
    members: Vec<usize>,
    boundary: bool,
}

struct Placer<'a> {
    db: &'a Db,
    g: &'a Genome,
    kinds: Vec<Kind>,
    load: Vec<f64>,
    rows: usize,
    cols: usize,
    cell_of: Vec<usize>,
    at: Vec<usize>,
    links: Vec<Link>,
    ext: Vec<(Vec<usize>, f64)>,
    fluids: Vec<FluidNet>,
    beacons: Vec<usize>,
    crafts: Vec<f64>,
    counts: Vec<usize>,
    n_labs: usize,
    // scratch
    rects: Vec<Rect>,
    wh: (i32, i32),
}

const NONE: usize = usize::MAX;

fn rect_gap(a: &Rect, b: &Rect) -> i32 {
    let dx = (b.x0 - a.x1).max(a.x0 - b.x1).max(0);
    let dy = (b.y0 - a.y1).max(a.y0 - b.y1).max(0);
    dx + dy
}

/// True if a bulk inserter (gap 1) or long inserter (gap 3) can link the two rects directly.
fn di_ok(a: &Rect, b: &Rect) -> bool {
    let ox = a.x0.max(b.x0) < a.x1.min(b.x1);
    let oy = a.y0.max(b.y0) < a.y1.min(b.y1);
    if oy {
        let g = (b.x0 - a.x1).max(a.x0 - b.x1);
        if g == 1 || g == 3 {
            return true;
        }
    }
    if ox {
        let g = (b.y0 - a.y1).max(a.y0 - b.y1);
        if g == 1 || g == 3 {
            return true;
        }
    }
    false
}

impl<'a> Placer<'a> {
    fn size_of(&self, k: Kind) -> i32 {
        match k {
            Kind::Machine(i) => self.db.r[i].size,
            _ => 3,
        }
    }
    fn is_fluid(&self, k: Kind) -> bool {
        matches!(k, Kind::Machine(i) if self.db.r[i].fluid)
    }

    /// Compute entity rects and stamp size from the current cell assignment.
    fn geometry(&mut self) {
        let (r, c) = (self.rows, self.cols);
        let mut cw = vec![0i32; c];
        let mut rh = vec![0i32; r];
        let mut cf = vec![false; c];
        let mut rf = vec![false; r];
        for cell in 0..r * c {
            let e = self.at[cell];
            if e == NONE {
                continue;
            }
            let k = self.kinds[e];
            let s = self.size_of(k);
            let (ri, ci) = (cell / c, cell % c);
            cw[ci] = cw[ci].max(s);
            rh[ri] = rh[ri].max(s);
            if self.is_fluid(k) {
                cf[ci] = true;
                rf[ri] = true;
            }
        }
        let g = self.g;
        // Boundary needs an inserter gap only if some row/column pairs two non-beacon entities.
        let solid = |e: usize| e != NONE && self.kinds[e] != Kind::Beacon;
        let mut col_need = vec![!g.tight; c];
        let mut row_need = vec![!g.tight; r];
        if g.tight {
            for ri in 0..r {
                for ci in 0..c {
                    let e = self.at[ri * c + ci];
                    if !solid(e) {
                        continue;
                    }
                    // next non-empty column in this row
                    let mut cj = ci + 1;
                    while cj < c && cw[cj] == 0 {
                        cj += 1;
                    }
                    if cj < c && solid(self.at[ri * c + cj]) {
                        col_need[ci] = true;
                    }
                    let mut rj = ri + 1;
                    while rj < r && rh[rj] == 0 {
                        rj += 1;
                    }
                    if rj < r && solid(self.at[rj * c + ci]) {
                        row_need[ri] = true;
                    }
                }
            }
        }
        let gap_after = |i: usize, n: usize, f: &[bool], sz: &[i32], need: &[bool]| -> i32 {
            if i + 1 >= n || sz[i] == 0 {
                return 0;
            }
            let mut v = if need[i] { g.gap } else { 0 };
            if f[i] || f[i + 1] {
                v = v.max(g.fluid_gap);
            }
            if g.chan_every > 0 && (i as i32 + 1) % g.chan_every == 0 {
                v = v.max(g.chan_w);
            }
            v
        };
        let mut cx = vec![0i32; c];
        let mut x = g.margin;
        for i in 0..c {
            cx[i] = x;
            x += cw[i] + gap_after(i, c, &cf, &cw, &col_need);
        }
        let w = x + g.margin;
        let mut ry = vec![0i32; r];
        let mut y = g.margin;
        for i in 0..r {
            ry[i] = y;
            y += rh[i] + gap_after(i, r, &rf, &rh, &row_need);
        }
        let h = y + g.margin;
        for e in 0..self.kinds.len() {
            let cell = self.cell_of[e];
            let (ri, ci) = (cell / c, cell % c);
            let s = self.size_of(self.kinds[e]);
            let ox = (cw[ci] - s) / 2;
            let oy = (rh[ri] - s) / 2;
            self.rects[e] = Rect::new(cx[ci] + ox, ry[ri] + oy, s, s);
        }
        self.wh = (w, h);
    }

    fn cost(&mut self) -> f64 {
        self.geometry();
        let (w, h) = self.wh;
        let area = (w * h) as f64;
        let mut cost = area * self.g.area_w;
        let dist = |a: &Rect, b: &Rect| -> f64 {
            if di_ok(a, b) {
                0.0
            } else {
                (rect_gap(a, b) + 3) as f64
            }
        };
        for l in &self.links {
            let mut best = f64::MAX;
            let mut per = 0.0;
            for &c in &l.consumers {
                let mut bc = f64::MAX;
                for &p in &l.producers {
                    let d = dist(&self.rects[p], &self.rects[c]);
                    bc = bc.min(d);
                }
                best = best.min(bc);
                per += bc.min(30.0);
            }
            cost += l.weight * best + 0.15 * per / (l.consumers.len() as f64).sqrt();
        }
        for (cons, wgt) in &self.ext {
            let mut best = f64::MAX;
            for &c in cons {
                let r = &self.rects[c];
                let d = r.x0.min(r.y0).min(w - r.x1).min(h - r.y1) as f64;
                best = best.min(d);
            }
            cost += wgt * best * 0.3;
        }
        for f in &self.fluids {
            let (mut sx, mut sy) = (0i64, 0i64);
            for &a in &f.members {
                let (cx, cy) = self.rects[a].center2();
                sx += cx as i64;
                sy += cy as i64;
            }
            let m = f.members.len().max(1) as i64;
            let (mx, my) = (sx / m, sy / m);
            let mut s = 0.0;
            for &a in &f.members {
                let (cx, cy) = self.rects[a].center2();
                s += 0.25 * (((cx as i64 - mx).abs() + (cy as i64 - my).abs()) as f64);
            }
            if f.boundary {
                let mut best = f64::MAX;
                for &a in &f.members {
                    let r = &self.rects[a];
                    best = best.min(r.x0.min(r.y0).min(w - r.x1).min(h - r.y1) as f64);
                }
                s += best;
            }
            cost += 0.6 * s;
        }
        // Exact beacon coverage via cell neighbourhoods -> per-recipe capacity shortfall.
        let mut nb = vec![0usize; self.kinds.len()];
        for &b in &self.beacons {
            let cell = self.cell_of[b];
            if self.at[cell] != b {
                continue;
            }
            let reach = self.rects[b].expand(3);
            let (ri, ci) = ((cell / self.cols) as i64, (cell % self.cols) as i64);
            for dr in -1i64..=1 {
                for dc in -1i64..=1 {
                    let (rr, cc) = (ri + dr, ci + dc);
                    if (dr == 0 && dc == 0)
                        || rr < 0
                        || cc < 0
                        || rr >= self.rows as i64
                        || cc >= self.cols as i64
                    {
                        continue;
                    }
                    let e = self.at[(rr as usize) * self.cols + cc as usize];
                    if e != NONE
                        && matches!(self.kinds[e], Kind::Machine(_) | Kind::Lab)
                        && reach.intersects(&self.rects[e])
                    {
                        nb[e] += 1;
                    }
                }
            }
        }
        if !self.beacons.is_empty() {
            let db = self.db;
            let g = self.g;
            let mut cap = vec![0.0; db.r.len()];
            let mut lab = 0.0;
            for e in 0..self.kinds.len() {
                match self.kinds[e] {
                    Kind::Machine(i) => cap[i] += machine_rate(db, g, i, nb[e] as f64),
                    Kind::Lab => lab += lab_rate_spm(db, g, nb[e] as f64),
                    _ => {}
                }
            }
            let mut short = 0.0;
            let mut surplus = 0.0;
            for i in 0..db.r.len() {
                let need = self.crafts[i];
                if need > 1e-9 {
                    let r = cap[i] / need;
                    if r < 1.0 {
                        short += (1.0 - r) * self.counts[i] as f64;
                    } else {
                        surplus += (r - 1.0).min(1.0) * need / machine_rate(db, g, i, 0.0);
                    }
                }
            }
            if g.spm > 0.0 {
                let r = lab / g.spm;
                if r < 1.0 {
                    short += (1.0 - r) * self.n_labs as f64;
                } else {
                    surplus += (r - 1.0).min(1.0) * g.spm / lab_rate_spm(db, g, 0.0);
                }
            }
            cost += g.beacon_w * (6.0 * short - surplus);
        }
        cost
    }

    fn anneal(&mut self, rng: &mut ChaCha8Rng, iters: usize, max_secs: f64) {
        let n_cells = self.rows * self.cols;
        let mut cur = self.cost();
        let t0 = (cur.abs() * 0.01).max(5.0);
        let start = Instant::now();
        let mut frac = 0.0f64;
        for it in 0..iters {
            if it % 128 == 0 {
                frac = it as f64 / iters as f64;
                if start.elapsed().as_secs_f64() > max_secs {
                    break;
                }
            }
            let t = t0 * (1.0 - frac).powi(2) + 0.05;
            let a = rng.gen_range(0..n_cells);
            // Bias to local swaps.
            let b = if rng.gen_bool(0.7) {
                let (ra, ca) = ((a / self.cols) as i64, (a % self.cols) as i64);
                let rr = (ra + rng.gen_range(-2..=2)).clamp(0, self.rows as i64 - 1);
                let cc = (ca + rng.gen_range(-2..=2)).clamp(0, self.cols as i64 - 1);
                (rr as usize) * self.cols + cc as usize
            } else {
                rng.gen_range(0..n_cells)
            };
            if a == b {
                continue;
            }
            let (ea, eb) = (self.at[a], self.at[b]);
            if ea == NONE && eb == NONE {
                continue;
            }
            if ea != NONE && eb != NONE && self.kinds[ea] == self.kinds[eb] {
                continue;
            }
            self.swap(a, b);
            let nc = self.cost();
            let d = nc - cur;
            if d <= 0.0 || rng.gen::<f64>() < (-d / t).exp() {
                cur = nc;
            } else {
                self.swap(a, b);
            }
        }
        self.geometry();
    }

    fn swap(&mut self, a: usize, b: usize) {
        let (ea, eb) = (self.at[a], self.at[b]);
        self.at[a] = eb;
        self.at[b] = ea;
        if ea != NONE {
            self.cell_of[ea] = b;
        }
        if eb != NONE {
            self.cell_of[eb] = a;
        }
    }

    /// Remove surplus machines (and optionally beacons) while the exact realised capacity still
    /// supports `target` SPM. Removed entities leave empty cells; empty rows/columns collapse.
    fn prune(&mut self, target: f64, beacons_too: bool) {
        let db = self.db;
        let g = self.g;
        let crafts = db.crafts_needed(target);
        let alive = |s: &Self, e: usize| s.at[s.cell_of[e]] == e;
        let rates = |s: &Self, nb: &[usize]| -> (Vec<f64>, f64) {
            let mut cap = vec![0.0; db.r.len()];
            let (mut lab_n, mut lab_min) = (0.0, f64::MAX);
            for e in 0..s.kinds.len() {
                if !alive(s, e) {
                    continue;
                }
                match s.kinds[e] {
                    Kind::Machine(i) => cap[i] += machine_rate(db, g, i, nb[e] as f64),
                    Kind::Lab => {
                        lab_n += 1.0;
                        lab_min = lab_min.min(lab_rate_spm(db, g, nb[e] as f64));
                    }
                    _ => {}
                }
            }
            (cap, if lab_n > 0.0 { lab_n * lab_min } else { 0.0 })
        };
        let feasible = |cap: &[f64], lab: f64| -> bool {
            lab >= target * 0.999 && (0..cap.len()).all(|i| cap[i] >= crafts[i] * 0.999)
        };
        let mut nb = self.beacon_counts_alive();
        if beacons_too {
            // Beacons in ascending order of covered load.
            let mut order: Vec<(f64, usize)> = self
                .beacons
                .iter()
                .filter(|&&b| alive(self, b))
                .map(|&b| {
                    let reach = self.rects[b].expand(3);
                    let v: f64 = (0..self.kinds.len())
                        .filter(|&e| alive(self, e) && reach.intersects(&self.rects[e]))
                        .map(|e| self.load[e])
                        .sum();
                    (v, b)
                })
                .collect();
            order.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            for (_, b) in order {
                let reach = self.rects[b].expand(3);
                let covered: Vec<usize> = (0..self.kinds.len())
                    .filter(|&e| {
                        alive(self, e)
                            && matches!(self.kinds[e], Kind::Machine(_) | Kind::Lab)
                            && reach.intersects(&self.rects[e])
                    })
                    .collect();
                for &e in &covered {
                    nb[e] -= 1;
                }
                let (cap, lab) = rates(self, &nb);
                if feasible(&cap, lab) {
                    let c = self.cell_of[b];
                    self.at[c] = NONE;
                } else {
                    for &e in &covered {
                        nb[e] += 1;
                    }
                }
            }
        }
        // Surplus machines / labs: drop slowest first.
        let (mut cap, mut lab) = rates(self, &nb);
        let mut order: Vec<(f64, usize)> = (0..self.kinds.len())
            .filter(|&e| alive(self, e))
            .filter_map(|e| match self.kinds[e] {
                Kind::Machine(i) => Some((machine_rate(db, g, i, nb[e] as f64), e)),
                Kind::Lab => Some((lab_rate_spm(db, g, nb[e] as f64), e)),
                _ => None,
            })
            .collect();
        order.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        for (r, e) in order {
            match self.kinds[e] {
                Kind::Machine(i) => {
                    if cap[i] - r >= crafts[i] * 0.999 && cap[i] - r > 0.0 {
                        cap[i] -= r;
                        let c = self.cell_of[e];
                        self.at[c] = NONE;
                    }
                }
                Kind::Lab => {
                    let _ = r;
                    let c = self.cell_of[e];
                    self.at[c] = NONE;
                    let (_, l2) = rates(self, &nb);
                    if l2 >= target * 0.999 {
                        lab = l2;
                    } else {
                        self.at[c] = e;
                    }
                }
                _ => {}
            }
        }
        let _ = lab;
        // Beacons now covering nothing.
        for &b in &self.beacons.clone() {
            if !alive(self, b) {
                continue;
            }
            let reach = self.rects[b].expand(3);
            let any = (0..self.kinds.len()).any(|e| {
                alive(self, e)
                    && matches!(self.kinds[e], Kind::Machine(_) | Kind::Lab)
                    && reach.intersects(&self.rects[e])
            });
            if !any {
                let c = self.cell_of[b];
                self.at[c] = NONE;
            }
        }
        self.geometry();
    }

    fn beacon_counts_alive(&self) -> Vec<usize> {
        let alive = |e: usize| self.at[self.cell_of[e]] == e;
        let mut nb = vec![0usize; self.kinds.len()];
        for &b in &self.beacons {
            if !alive(b) {
                continue;
            }
            let reach = self.rects[b].expand(3);
            for e in 0..self.kinds.len() {
                if alive(e)
                    && matches!(self.kinds[e], Kind::Machine(_) | Kind::Lab)
                    && reach.intersects(&self.rects[e])
                {
                    nb[e] += 1;
                }
            }
        }
        nb
    }

    /// Beacons covering each entity (exact, from rects).
    fn beacon_counts(&self) -> Vec<usize> {
        let mut nb = vec![0usize; self.kinds.len()];
        for &b in &self.beacons {
            let reach = self.rects[b].expand(3);
            for e in 0..self.kinds.len() {
                if matches!(self.kinds[e], Kind::Machine(_) | Kind::Lab)
                    && reach.intersects(&self.rects[e])
                {
                    nb[e] += 1;
                }
            }
        }
        nb
    }
}

// ---------------------------------------------------------------------------------------------
// Build one candidate
// ---------------------------------------------------------------------------------------------

struct Plan {
    counts: Vec<usize>,
    labs: usize,
    beacons: usize,
}

fn module_speed(db: &Db, g: &Genome, i: usize) -> f64 {
    let r = &db.r[i];
    if r.prod_ok {
        -0.1 * r.slots as f64
    } else if g.nonprod_mod == 1 {
        0.3 * r.slots as f64
    } else {
        0.0
    }
}

fn beacon_speed(db: &Db, g: &Genome, n: usize) -> f64 {
    if n == 0 {
        return 0.0;
    }
    0.3 * g.beacon_speed as f64 * 1.5 * db.prof(n) * n as f64
}

fn machine_rate(db: &Db, g: &Genome, i: usize, nb: f64) -> f64 {
    // crafts/s per machine with (fractional) nb beacons.
    let n_lo = nb.floor() as usize;
    let frac = nb - n_lo as f64;
    let bs = beacon_speed(db, g, n_lo) * (1.0 - frac) + beacon_speed(db, g, n_lo + 1) * frac;
    let r = &db.r[i];
    let sm = (1.0 + module_speed(db, g, i) + bs).max(0.2);
    r.base_speed * sm / r.energy
}

fn lab_rate_spm(db: &Db, g: &Genome, nb: f64) -> f64 {
    let n_lo = nb.floor() as usize;
    let frac = nb - n_lo as f64;
    let bs = beacon_speed(db, g, n_lo) * (1.0 - frac) + beacon_speed(db, g, n_lo + 1) * frac;
    3.5 * (1.0 - 0.2 + bs).max(0.2)
}

fn plan(db: &Db, g: &Genome, exp_nb: &[f64], lab_nb: f64) -> Plan {
    let crafts = db.crafts_needed(g.spm);
    let mut counts = vec![0usize; db.r.len()];
    let mut total = 0usize;
    for i in 0..db.r.len() {
        let rate = machine_rate(db, g, i, exp_nb[i]);
        let need = crafts[i] / rate;
        counts[i] = ((need - 0.03).ceil() as usize).max(1);
        total += counts[i];
    }
    let labs = ((g.spm / lab_rate_spm(db, g, lab_nb)) - 0.02).ceil().max(1.0) as usize;
    let beacons = (g.beacon_ratio * (total + if g.beacon_labs { labs } else { 0 }) as f64).round()
        as usize;
    Plan {
        counts,
        labs,
        beacons,
    }
}

fn build_placer<'a>(db: &'a Db, g: &'a Genome, p: &Plan, rng: &mut ChaCha8Rng) -> Placer<'a> {
    let crafts = db.crafts_needed(g.spm);
    let mut kinds = Vec::new();
    let mut load = Vec::new();
    for (i, &c) in p.counts.iter().enumerate() {
        // Load per machine ~ fraction of recipe work (beacon value weighting).
        let unb = crafts[i] / machine_rate(db, g, i, 0.0);
        for _ in 0..c {
            kinds.push(Kind::Machine(i));
            load.push((unb / c as f64).min(1.5));
        }
    }
    for _ in 0..p.labs {
        kinds.push(Kind::Lab);
        load.push(if g.beacon_labs { 0.8 } else { 0.0 });
    }
    for _ in 0..p.beacons {
        kinds.push(Kind::Beacon);
        load.push(0.0);
    }
    let n = kinds.len();
    let n_cells = ((n as f64) * (1.0 + g.empty_frac)).ceil() as usize;
    let cols = ((n_cells as f64 * g.aspect).sqrt().ceil() as usize).max(2);
    let rows = n_cells.div_ceil(cols).max(2);
    let total_cells = rows * cols;

    // Links: item -> producers/consumers.
    let mut prod_of: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut cons_of: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut flow: HashMap<&str, f64> = HashMap::new();
    for (e, k) in kinds.iter().enumerate() {
        if let Kind::Machine(i) = *k {
            for (it, _) in &db.r[i].results {
                prod_of.entry(it.as_str()).or_default().push(e);
            }
            for (it, a) in &db.r[i].ingredients {
                cons_of.entry(it.as_str()).or_default().push(e);
                *flow.entry(it.as_str()).or_insert(0.0) +=
                    crafts[i] * a / p.counts[i].max(1) as f64;
            }
        } else if *k == Kind::Lab {
            for pk in PRODUCED_SCIENCE_PACKS {
                cons_of.entry(pk).or_default().push(e);
            }
        }
    }
    let mut links = Vec::new();
    let mut ext = Vec::new();
    let mut items: Vec<&&str> = cons_of.keys().collect();
    items.sort();
    for it in items {
        if is_fluid(it) {
            continue;
        }
        let cons = cons_of[*it].clone();
        let f = flow.get(*it).copied().unwrap_or(g.spm / 60.0);
        let lanes = (f * cons.len() as f64 / 27.0).ceil().max(1.0);
        match prod_of.get(*it) {
            Some(pr) => links.push(Link {
                producers: pr.clone(),
                consumers: cons,
                weight: 4.0 + lanes,
            }),
            None => ext.push((cons, 1.0 + lanes)),
        }
    }
    // Fluid nets.
    let mut fl: HashMap<u16, Vec<usize>> = HashMap::new();
    for (e, k) in kinds.iter().enumerate() {
        if let Kind::Machine(i) = *k {
            for &(_, fid) in recipe_fluid_bindings(db.r[i].name) {
                fl.entry(fid).or_default().push(e);
            }
        }
    }
    let mut fids: Vec<u16> = fl.keys().copied().collect();
    fids.sort();
    let fluids = fids
        .into_iter()
        .map(|f| FluidNet {
            members: fl[&f].clone(),
            boundary: f == crate::synth::FLUID_WATER || f == crate::synth::FLUID_CRUDE_OIL,
        })
        .collect();
    let beacons: Vec<usize> = (0..n).filter(|&e| kinds[e] == Kind::Beacon).collect();

    // Random initial assignment.
    let mut cells: Vec<usize> = (0..total_cells).collect();
    for i in (1..cells.len()).rev() {
        let j = rng.gen_range(0..=i);
        cells.swap(i, j);
    }
    let mut at = vec![NONE; total_cells];
    let mut cell_of = vec![0usize; n];
    for e in 0..n {
        at[cells[e]] = e;
        cell_of[e] = cells[e];
    }
    Placer {
        db,
        g,
        kinds,
        load,
        rows,
        cols,
        cell_of,
        at,
        links,
        ext,
        fluids,
        beacons,
        crafts: crafts.clone(),
        counts: p.counts.clone(),
        n_labs: p.labs,
        rects: vec![Rect::new(0, 0, 0, 0); n],
        wh: (0, 0),
    }
}

fn realize(ctx: &SynthContext<'_>, db: &Db, g: &Genome, pl: &Placer<'_>, rng: &mut ChaCha8Rng) -> Layout {
    let (w, h) = pl.wh;
    let mut layout = Layout::new(w, h);
    let nb = pl.beacon_counts_alive();
    let mut order: Vec<usize> = (0..pl.kinds.len()).collect();
    order.sort_by_key(|&e| (pl.kinds[e] != Kind::Lab, nb[e]));
    for e in order {
        if pl.at[pl.cell_of[e]] != e {
            continue;
        }
        let r = pl.rects[e];
        match pl.kinds[e] {
            Kind::Machine(i) => {
                let ri = &db.r[i];
                let dir = if ri.fluid { [0u8, 4, 8, 12][rng.gen_range(0..4)] } else { 0 };
                let m = if ri.prod_ok {
                    Some(db.m_prod)
                } else {
                    match g.nonprod_mod {
                        1 => Some(db.m_speed),
                        2 => Some(db.m_eff),
                        _ => None,
                    }
                };
                let mut spec = EntitySpec::new(ri.proto, r.x0, r.y0, dir).with_recipe(ri.rid);
                if let Some(m) = m {
                    spec = spec.with_modules(&vec![m; ri.slots]);
                }
                let _ = layout.insert(ctx.protos, spec);
            }
            Kind::Lab => {
                let spec = EntitySpec::new(db.lab, r.x0, r.y0, 0).with_modules(&[db.m_prod, db.m_prod]);
                let _ = layout.insert(ctx.protos, spec);
            }
            Kind::Beacon => {
                let mods: Vec<u8> = (0..2)
                    .map(|k| if k < g.beacon_speed { db.m_speed } else { db.m_eff })
                    .collect();
                let spec = EntitySpec::new(db.beacon, r.x0, r.y0, 0).with_modules(&mods);
                let _ = layout.insert(ctx.protos, spec);
            }
        }
    }
    stamp_recipe_fluids(&mut layout, ctx.protos, ctx.recipes);
    layout
}

#[derive(Clone)]
struct Scored {
    obj: [f64; 3],
    label: String,
    layout: Layout,
    genome: Genome,
}

/// Realised SPM supported by the exact beacon coverage of the placement, plus the effective
/// per-recipe beacon count (for re-sizing) and the mean lab beacon count.
fn realized_capacity(db: &Db, g: &Genome, pl: &Placer<'_>) -> (f64, Vec<f64>, f64) {
    let nb = pl.beacon_counts();
    let crafts = db.crafts_needed(g.spm);
    let mut cap = vec![0.0; db.r.len()];
    let mut cnt = vec![0.0; db.r.len()];
    let mut lab_cap = f64::MAX;
    let (mut ls, mut lc) = (0.0, 0.0);
    for e in 0..pl.kinds.len() {
        match pl.kinds[e] {
            Kind::Machine(i) => {
                cap[i] += machine_rate(db, g, i, nb[e] as f64);
                cnt[i] += 1.0;
            }
            Kind::Lab => {
                lab_cap = f64::min(lab_cap, lab_rate_spm(db, g, nb[e] as f64));
                ls += nb[e] as f64;
                lc += 1.0;
            }
            _ => {}
        }
    }
    let mut ratio: f64 = if lc > 0.0 { lab_cap * lc / g.spm } else { 0.0 };
    let mut eff_nb = vec![0.0; db.r.len()];
    for i in 0..db.r.len() {
        if crafts[i] > 1e-9 {
            ratio = ratio.min(cap[i] / crafts[i]);
        }
        if cnt[i] > 0.0 {
            let mean_rate = cap[i] / cnt[i];
            let (mut lo, mut hi) = (0.0, 16.0);
            for _ in 0..30 {
                let mid = 0.5 * (lo + hi);
                if machine_rate(db, g, i, mid) < mean_rate {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            eff_nb[i] = lo;
        }
    }
    (g.spm * ratio, eff_nb, if lc > 0.0 { ls / lc } else { 0.0 })
}

fn build_candidate(ctx: &SynthContext<'_>, db: &Db, g: &Genome) -> Result<Scored, String> {
    let tb = Instant::now();
    let mut rng = ChaCha8Rng::seed_from_u64(g.seed);
    let beaconed = g.beacon_ratio > 0.0;
    let mut exp_nb = vec![if beaconed { g.exp_beacons } else { 0.0 }; db.r.len()];
    let mut lab_nb = if beaconed && g.beacon_labs { g.exp_beacons } else { 0.0 };
    let mut placer_opt = None;
    let mut real = 0.0;
    for _round in 0..4 {
        let p = plan(db, g, &exp_nb, lab_nb);
        let mut pl = build_placer(db, g, &p, &mut rng);
        let ta = Instant::now();
        let work = pl.links.iter().map(|l| l.producers.len() * l.consumers.len()).sum::<usize>()
            + pl.fluids.iter().map(|f| f.members.len()).sum::<usize>()
            + pl.kinds.len() * 3;
        let iters = ((g.sa_ops / work.max(1) as f64) as usize).clamp(2000, 40000);
        pl.anneal(&mut rng, iters, 3.0);
        if std::env::var("OPUS_MED_DEBUG").is_ok() {
            let pairs: usize = pl.links.iter().map(|l| l.producers.len() * l.consumers.len()).sum();
            let fp: usize = pl.fluids.iter().map(|f| f.members.len() * f.members.len()).sum();
            eprintln!("anneal {:.2}s n={} pairs={} fp={} cells={}", ta.elapsed().as_secs_f64(), pl.kinds.len(), pairs, fp, pl.rows * pl.cols);
        }
        let (real_spm, eff, lnb) = realized_capacity(db, g, &pl);
        if real_spm >= ctx.min_spm + 0.3 {
            real = real_spm;
            placer_opt = Some(pl);
            break;
        }
        for i in 0..db.r.len() {
            exp_nb[i] = exp_nb[i].min(eff[i]);
        }
        lab_nb = lab_nb.min(lnb);
    }
    if std::env::var("OPUS_MED_DEBUG").is_ok() {
        eprintln!("place {:.2}s", tb.elapsed().as_secs_f64());
    }
    let Some(mut pl) = placer_opt else {
        return Err("sizing_not_converged".into());
    };
    let target = g.spm.min(real * 0.998).max(ctx.min_spm + 0.3);
    pl.prune(target, g.prune_beacons);
    let t_place = tb.elapsed().as_secs_f64();
    let base = realize(ctx, db, g, &pl, &mut rng);
    let label = format!(
        "s{:.0}b{:.2}m{}{}g{}{}L{}",
        g.spm, g.beacon_ratio, g.beacon_speed, g.nonprod_mod, g.gap, g.chan_every, g.logistics
    );
    let mut last_err = String::new();
    for attempt in 0..6 {
        let mut layout = base.clone();
        if attempt > 0 {
            // Re-rotate a random subset of fluid machines.
            let ids: Vec<u32> = layout.ids().collect();
            for id in ids {
                let Some(rid) = layout.recipe(id) else { continue };
                let Some(rn) = ctx.recipes.name(rid) else { continue };
                if !recipe_fluid_bindings(rn).is_empty() && rng.gen_bool(0.5) {
                    let d = [0u8, 4, 8, 12][rng.gen_range(0..4)];
                    let _ = layout.set_dir(ctx.protos, id, d);
                }
            }
        }
        let Some((mut problem, lp_spm)) = build_routing_problem_for_layout(
            &layout,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            AllowedModes {
                direct_insertion: true,
                belts: g.logistics == 0,
                bots: true,
            },
        ) else {
            return Err("no_lp".into());
        };
        if lp_spm < ctx.min_spm {
            return Err(format!("lp_spm {lp_spm:.1}"));
        }
        if attempt > 0 {
            // Permute fluid net routing order.
            let n = problem.fluid_demands.len();
            for i in (1..n).rev() {
                let j = rng.gen_range(0..=i);
                problem.fluid_demands.swap(i, j);
            }
        }
        let tr = Instant::now();
        let routed = ProductionRouter.route(&problem).layout;
        let t_route = tr.elapsed().as_secs_f64();
        let ff = fluid_failures(&problem, &routed, ctx);
        if !ff.is_empty() && std::env::var("OPUS_MED_DUMP").is_ok() {
            let _ = std::fs::write(format!("/tmp/opus_fail_{}.txt", g.seed % 1000), ascii(ctx, &routed) + &format!("\n{ff:?}"));
        }
        if !ff.is_empty() {
            last_err = format!("fluid {ff:?}");
            continue;
        }
        let grade = verify_and_evaluate_factory(
            &label,
            &routed,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            ctx.min_spm,
        );
        if !grade.valid {
            last_err = format!(
                "{} place={t_place:.2}s route={t_route:.2}s lp={lp_spm:.1}",
                grade.violations.join(","),
            );
            continue;
        }
        return Ok(Scored {
            obj: [grade.spm_per_1000_tiles, grade.spm_per_gw, grade.spm_per_inc_ms],
            label: format!("{label}a{attempt}"),
            layout: routed,
            genome: g.clone(),
        });
    }
    Err(format!("{last_err} place={t_place:.2}s"))
}

// ---------------------------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------------------------

fn insert_archive(archive: &mut Vec<Scored>, s: Scored) -> bool {
    if archive
        .iter()
        .any(|a| dominates_3d(a.obj, s.obj) || a.obj == s.obj)
    {
        return false;
    }
    archive.retain(|a| !dominates_3d(s.obj, a.obj));
    archive.push(s);
    true
}

fn run(ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
    let t0 = Instant::now();
    let Some(db) = Db::new(ctx) else {
        return Vec::new();
    };
    let deadline = ctx.budget_secs * 0.88 - 1.5;
    let archive: Mutex<Vec<Scored>> = Mutex::new(Vec::new());
    let verbose = std::env::var("OPUS_MED_DEBUG").is_ok();
    let mut gen = 0u64;
    let batch = rayon::current_num_threads().max(2) * 2;
    let mut master = ChaCha8Rng::seed_from_u64(ctx.seed ^ 0x0505_ed);
    while t0.elapsed().as_secs_f64() < deadline {
        let genomes: Vec<Genome> = {
            let arch = archive.lock().unwrap();
            (0..batch)
                .map(|k| {
                    let seed = master.gen::<u64>() ^ (gen * 1000 + k as u64);
                    if arch.len() >= 3 && master.gen_bool(0.65) {
                        let parent = &arch[master.gen_range(0..arch.len())].genome;
                        parent.mutate(&mut master, seed)
                    } else {
                        Genome::random(&mut master, seed)
                    }
                })
                .collect()
        };
        gen += 1;
        let results: Vec<Result<Scored, String>> = genomes
            .par_iter()
            .map(|g| {
                if t0.elapsed().as_secs_f64() > deadline + 2.0 {
                    return Err("timeout".into());
                }
                build_candidate(ctx, &db, g)
            })
            .collect();
        let mut arch = archive.lock().unwrap();
        for r in results {
            match r {
                Ok(s) => {
                    if verbose {
                        eprintln!("OK {} {:?}", s.label, s.obj);
                    }
                    insert_archive(&mut arch, s);
                }
                Err(e) => {
                    if verbose {
                        eprintln!("ERR {}", &e[..e.len().min(400)]);
                    }
                }
            }
        }
    }
    let arch = archive.into_inner().unwrap();
    if verbose {
        for a in &arch {
            eprintln!("ARCH {:6.2} {:6.1} {:6.1} {:?}", a.obj[0], a.obj[1], a.obj[2], a.genome);
        }
    }
    if std::env::var("OPUS_MED_DUMP").is_ok() {
        if let Some(best) = arch.iter().max_by(|a, b| a.obj[0].partial_cmp(&b.obj[0]).unwrap()) {
            let _ = std::fs::write("/tmp/opus_best_density.txt", ascii(ctx, &best.layout));
        }
        if let Some(best) = arch.iter().max_by(|a, b| a.obj[2].partial_cmp(&b.obj[2]).unwrap()) {
            let _ = std::fs::write("/tmp/opus_best_ups.txt", ascii(ctx, &best.layout));
        }
    }
    arch.into_iter()
        .map(|s| SynthCandidate {
            label: s.label,
            layout: s.layout,
        })
        .collect()
}

fn fluid_failures(p: &crate::router::RoutingProblem<'_>, routed: &Layout, ctx: &SynthContext<'_>) -> Vec<String> {
    let fr = factorio_layout::fluid::analyze_fluids(ctx.protos, routed);
    let mut par: HashMap<(u32, u8), (u32, u8)> = HashMap::new();
    fn find(par: &mut HashMap<(u32, u8), (u32, u8)>, x: (u32, u8)) -> (u32, u8) {
        let mut r = x;
        while let Some(&n) = par.get(&r) {
            if n == r {
                break;
            }
            r = n;
        }
        r
    }
    for &(a, b) in &fr.connections {
        let ra = find(&mut par, a);
        let rb = find(&mut par, b);
        if ra != rb {
            par.insert(ra, rb);
        }
    }
    let mut out = Vec::new();
    for d in &p.fluid_demands {
        let roots: std::collections::HashSet<_> = d.endpoints.iter().map(|&e| find(&mut par, e)).collect();
        if roots.len() > 1 {
            out.push(format!("{}:{}comp/{}eps", d.name, roots.len(), d.endpoints.len()));
        }
    }
    out
}

#[allow(dead_code)]
fn ascii(ctx: &SynthContext<'_>, l: &Layout) -> String {
    let (w, h) = (l.width as usize, l.height as usize);
    let mut g = vec![vec!['.'; w]; h];
    for id in l.ids() {
        let p = ctx.protos.get(l.proto(id));
        let r = l.rect(ctx.protos, id);
        let c = match p.name.as_str() {
            "assembling-machine-3" => 'A',
            "chemical-plant" => 'C',
            "oil-refinery" => 'R',
            "electric-furnace" => 'F',
            "lab" => 'L',
            "beacon" => 'B',
            "substation" => 'S',
            "pipe" => '+',
            "pipe-to-ground" => 'u',
            "bulk-inserter" => 'i',
            "long-handed-inserter" => 'l',
            "express-transport-belt" => '=',
            "express-underground-belt" => 'U',
            "roboport" => 'P',
            n if n.contains("chest") => 'c',
            _ => '?',
        };
        for (x, y) in r.tiles() {
            if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                g[y as usize][x as usize] = c;
            }
        }
    }
    g.into_iter().map(|r| r.into_iter().collect::<String>()).collect::<Vec<_>>().join("\n")
}
