//! Size the production graph against realized beacon fields, then wire the selected sites.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use factorio_layout::geometry::cardinal_vector;
use factorio_layout::layout::{FluidId, RecipeId};
use factorio_layout::{
    EntityId, EntitySpec, Layer, Layout, Modules, Rect, EAST, NORTH, SOUTH, WEST,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng as SmallRng;
use rayon::prelude::*;

use crate::router::{FluidNetDemand, FreeFormRouter, RoutingProblem};
use crate::synth::{
    default_machine_for_category, dominates_3d, fluid_name_to_id, recipe_fluid_bindings,
    stamp_recipe_fluids, verify_and_evaluate_factory, FactoryGrade, FreeFormSynthesizer,
    SynthCandidate, SynthContext, FLUID_CRUDE_OIL, FLUID_WATER, PRODUCED_SCIENCE_PACKS,
};
use crate::ProductionRouter;

const DIRS: [u8; 4] = [NORTH, EAST, SOUTH, WEST];
const OIL: [&str; 3] = [
    "advanced-oil-processing",
    "heavy-oil-cracking",
    "light-oil-cracking",
];
const OIL_INTERMEDIATES: [&str; 3] = ["heavy-oil", "light-oil", "petroleum-gas"];
const BULK: &str = "bulk-inserter";
const PROVIDER: &str = "passive-provider-chest";
const REQUESTER: &str = "requester-chest";

type Pt = (i32, i32);
fn step(p: Pt, d: u8, k: i32) -> Pt {
    let (dx, dy) = cardinal_vector(d);
    (p.0 + k * dx, p.1 + k * dy)
}
fn sq(a: Pt, b: Pt) -> i32 {
    (a.0 - b.0).pow(2) + (a.1 - b.1).pow(2)
}
fn dist(a: Pt, b: Pt) -> f64 {
    f64::from(sq(a, b)).sqrt()
}
fn center(r: Rect) -> Pt {
    ((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2)
}

pub struct Candidate;

#[derive(Clone, Copy, Debug)]
struct Design {
    w: i32,
    h: i32,
    wet: i32,
    wet_pitch: i32,
    split_wet: bool,
    pitch: i32,
    aisle: i32,
    station_x: i32,
    station_y: i32,
    field: u8,
    nonprod: usize,
    target: f64,
    margin: f64,
    direct: bool,
    belt: bool,
    share: bool,
}

impl Design {
    fn sample(rng: &mut SmallRng, trial: usize, min_spm: f64) -> Self {
        let field = (trial % 5) as u8;
        let target = min_spm
            * rng.gen_range(
                1.04..match field {
                    0 | 1 => 1.9,
                    _ => 3.15,
                },
            );
        let wet = rng.gen_range(26..=39) & !1;
        let w = rng.gen_range(58..=104) & !1;
        let h = rng.gen_range(54..=100) & !1;
        Self {
            w,
            h,
            wet,
            wet_pitch: rng.gen_range(7..=9),
            split_wet: rng.gen_bool(0.8),
            pitch: if rng.gen_bool(0.83) { 4 } else { 5 },
            aisle: rng.gen_range(3..=5),
            station_x: (w / 2 + rng.gen_range(-9..=9) - 8).clamp(4, w - 29) & !1,
            station_y: (h / 2 + rng.gen_range(-12..=12)) & !1,
            field,
            nonprod: rng.gen_range(0..=3),
            target,
            margin: rng.gen_range(1.035..1.12),
            direct: rng.gen_bool(0.94),
            belt: rng.gen_bool(0.65),
            share: true,
        }
    }

    fn mutate(self, rng: &mut SmallRng, min_spm: f64) -> Self {
        let mut d = self;
        for _ in 0..rng.gen_range(1..=4) {
            match rng.gen_range(0..16) {
                0 => d.w = (d.w + 2 * rng.gen_range(-5..=5)).clamp(52, 126),
                1 => d.h = (d.h + 2 * rng.gen_range(-5..=5)).clamp(52, 126),
                2 => d.wet = (d.wet + 2 * rng.gen_range(-2..=2)).clamp(18, d.w - 18),
                3 => d.wet_pitch = rng.gen_range(7..=10),
                4 => d.aisle = rng.gen_range(3..=5),
                5 => d.station_x += 2 * rng.gen_range(-3..=3),
                6 => d.station_y += 2 * rng.gen_range(-3..=3),
                7 => d.field = rng.gen_range(0..5),
                8 => d.target = (d.target * rng.gen_range(0.83..1.23)).clamp(min_spm * 1.012, 140.),
                9 => d.nonprod = rng.gen_range(0..=4),
                10 => d.margin = rng.gen_range(1.025..1.14),
                11 => d.belt = !d.belt,
                12 => d.direct = !d.direct,
                13 => d.share = rng.gen_bool(0.9),
                14 => d.split_wet = !d.split_wet,
                _ => d.pitch = rng.gen_range(4..=5),
            }
        }
        d.station_x = d.station_x.clamp(2, (d.w - 26) & !1);
        d.station_y = d.station_y.clamp(8, (d.h - 10) & !1);
        d.wet = d.wet.min(d.w - 18);
        d
    }

    fn name(self) -> &'static str {
        ["bare", "frugal", "mixed", "fast", "dense"][self.field as usize]
    }
}

struct Entry {
    design: Design,
    point: [f64; 3],
    candidate: SynthCandidate,
}

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sol_high"
    }

    fn approach(&self) -> &'static str {
        "Beacon-aware reverse sizing, flow-weighted packing and hybrid wiring in a Pareto-driven search"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start = Instant::now();
        let deadline = start + Duration::from_secs_f64((ctx.budget_secs - 0.3).max(0.));
        let graph = Graph::new(ctx);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(6)
            .build()
            .unwrap();
        let mut archive = Vec::<Entry>::new();
        let mut niches = [None::<(Design, f64)>; 5];
        let mut rng = SmallRng::seed_from_u64(ctx.seed);
        let mut trial = 0;
        let debug = std::env::var_os("SOL_TRACE").is_some();
        while Instant::now() + Duration::from_millis(180) < deadline {
            let proposals: Vec<_> = (0..12)
                .map(|_| {
                    trial += 1;
                    let d = if !archive.is_empty() && rng.gen_bool(0.62) {
                        archive[rng.gen_range(0..archive.len())]
                            .design
                            .mutate(&mut rng, ctx.min_spm)
                    } else if let Some((parent, _)) =
                        niches[trial % niches.len()].filter(|_| rng.gen_bool(0.7))
                    {
                        let mut child = parent.mutate(&mut rng, ctx.min_spm);
                        child.field = parent.field;
                        child
                    } else {
                        Design::sample(&mut rng, trial, ctx.min_spm)
                    };
                    (trial, d, rng.gen::<u64>())
                })
                .collect();
            let batch: Vec<_> = pool.install(|| {
                proposals
                    .into_par_iter()
                    .filter_map(|(i, d, seed)| {
                        if Instant::now() + Duration::from_millis(180) >= deadline {
                            return None;
                        }
                        let mut rng = SmallRng::seed_from_u64(seed);
                        let label = format!("{}-{i:04}", d.name());
                        let layout = match build(ctx, &graph, d, &mut rng) {
                            Ok(l) => l,
                            Err(e) => {
                                if debug {
                                    eprintln!("{label} {d:?} build: {e}");
                                }
                                return None;
                            }
                        };
                        let g = verify_and_evaluate_factory(
                            &label,
                            &layout,
                            ctx.catalog,
                            ctx.protos,
                            ctx.recipes,
                            ctx.min_spm,
                        );
                        if debug {
                            if g.valid {
                                eprintln!(
                                    "{label} {:?} {:.1} SPM {:.2} charge",
                                    objectives(&g),
                                    g.effective_spm,
                                    g.bot_charging_utilization
                                );
                            } else {
                                eprintln!("{label} {d:?}: {:?}", g.violations);
                            }
                        }
                        (g.valid && g.bot_charging_utilization <= 0.66).then(|| Entry {
                            design: d,
                            point: objectives(&g),
                            candidate: SynthCandidate { label, layout },
                        })
                    })
                    .collect()
            });
            for e in batch {
                let score = e.point.iter().product::<f64>();
                let niche = &mut niches[e.design.field as usize];
                if niche.map_or(true, |(_, incumbent)| score > incumbent) {
                    *niche = Some((e.design, score));
                }
                if archive
                    .iter()
                    .any(|a| a.point == e.point || dominates_3d(a.point, e.point))
                {
                    continue;
                }
                archive.retain(|a| !dominates_3d(e.point, a.point));
                archive.push(e);
            }
        }
        archive.sort_by(|a, b| b.point[0].total_cmp(&a.point[0]));
        archive.into_iter().map(|e| e.candidate).collect()
    }
}

fn objectives(g: &FactoryGrade) -> [f64; 3] {
    [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms]
}

/// The solid (and acid/lubricant) precursor graph is acyclic. Oil is sized as its
/// own coupled balance, not as three independent suppliers of petroleum gas.
struct Graph {
    order: Vec<RecipeId>,
}

impl Graph {
    fn new(ctx: &SynthContext<'_>) -> Self {
        let producers: BTreeMap<_, _> = ctx
            .recipes
            .recipes
            .iter()
            .enumerate()
            .filter(|(_, r)| r.results.len() == 1)
            .map(|(id, r)| (r.results[0].0.as_str(), id as RecipeId))
            .collect();
        fn visit(
            ctx: &SynthContext<'_>,
            id: RecipeId,
            producers: &BTreeMap<&str, RecipeId>,
            seen: &mut BTreeSet<RecipeId>,
            order: &mut Vec<RecipeId>,
        ) {
            if !seen.insert(id) {
                return;
            }
            for (ingredient, _) in &ctx.recipes.get(id).unwrap().ingredients {
                if !OIL_INTERMEDIATES.contains(&ingredient.as_str()) {
                    if let Some(&producer) = producers.get(ingredient.as_str()) {
                        visit(ctx, producer, producers, seen, order);
                    }
                }
            }
            order.push(id);
        }
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        for pack in PRODUCED_SCIENCE_PACKS {
            visit(ctx, producers[pack], &producers, &mut seen, &mut order);
        }
        order.reverse();
        Self { order }
    }
}

struct Board<'a, 'b> {
    ctx: &'a SynthContext<'b>,
    layout: Layout,
    tiles: Vec<Option<EntityId>>,
}

impl<'a, 'b> Board<'a, 'b> {
    fn new(ctx: &'a SynthContext<'b>, layout: Layout) -> Self {
        let mut b = Self {
            ctx,
            tiles: vec![None; (layout.width * layout.height) as usize],
            layout,
        };
        for id in b.layout.ids().collect::<Vec<_>>() {
            b.mark(id);
        }
        b
    }

    fn index(&self, p: Pt) -> usize {
        (p.1 * self.layout.width + p.0) as usize
    }
    fn inside(&self, p: Pt) -> bool {
        self.layout.bounds().contains_tile(p.0, p.1)
    }
    fn at(&self, p: Pt) -> Option<EntityId> {
        self.inside(p).then(|| self.tiles[self.index(p)]).flatten()
    }
    fn free(&self, p: Pt) -> bool {
        self.inside(p) && self.at(p).is_none()
    }
    fn clear(&self, r: Rect) -> bool {
        r.tiles().all(|p| self.free(p))
    }
    fn rect(&self, id: EntityId) -> Rect {
        self.layout.rect(self.ctx.protos, id)
    }
    fn name(&self, id: EntityId) -> &str {
        &self.ctx.protos.get(self.layout.proto(id)).name
    }
    fn mark(&mut self, id: EntityId) {
        if self.ctx.protos.get(self.layout.proto(id)).layer == Layer::None {
            return;
        }
        for p in self.rect(id).tiles() {
            let i = self.index(p);
            self.tiles[i] = Some(id);
        }
    }
    fn insert(&mut self, spec: EntitySpec) -> EntityId {
        let id = self.layout.insert(self.ctx.protos, spec).unwrap();
        self.mark(id);
        id
    }
    fn add(&mut self, name: &str, p: Pt, dir: u8) -> EntityId {
        self.insert(EntitySpec::new(
            self.ctx.protos.id(name).unwrap(),
            p.0,
            p.1,
            dir,
        ))
    }
    fn arm(&mut self, p: Pt, dir: u8, item: Option<&str>) {
        let id = self.add(BULK, p, dir);
        if let Some(item) = item {
            self.layout.logistics_mut(id).filters.push(item.into());
        }
    }
}

fn station(b: &mut Board<'_, '_>, x: i32, y: i32) -> BTreeMap<&'static str, Vec<Pt>> {
    for dx in (0..24).step_by(2) {
        b.add("straight-rail", (x + dx, y), EAST);
    }
    let stop = b.add("train-stop", (x + 22, y + 2), EAST);
    b.layout.logistics_mut(stop).station = Some("Nauvis imports".into());
    let mut imports = BTreeMap::new();
    // Put the most heavily used raw materials on adjacent wagon unloaders.
    for (dx, items) in [
        (3, ["iron-plate", "steel-plate", "stone"]),
        (10, ["copper-plate", "coal", "space-science-pack"]),
    ] {
        let wagon = b.add("cargo-wagon", (x + dx, y), EAST);
        for (i, item) in items.into_iter().enumerate() {
            b.layout.logistics_mut(wagon).cargo.push((item.into(), 100));
            let px = x + dx + 1 + i as i32;
            let terminals = imports.entry(item).or_insert_with(Vec::new);
            for (arm_y, chest_y, dir) in [(y - 1, y - 2, SOUTH), (y + 2, y + 3, NORTH)] {
                if dir == NORTH && item == "space-science-pack" {
                    continue;
                }
                b.arm((px, arm_y), dir, Some(item));
                let chest = b.add(PROVIDER, (px, chest_y), NORTH);
                b.layout.logistics_mut(chest).bar = Some(2);
                terminals.push((px, chest_y));
            }
        }
    }
    imports
}

/// A segmented transverse inlet reaches *both* outer columns after tiling. Put the
/// tap near the wet cluster; the rest is an underground thru-line, not a surface bus.
fn inlet(b: &mut Board<'_, '_>, y: i32, tap: i32, fluid: FluidId) -> EntityId {
    let last = b.layout.width - 1;
    let mut joints = vec![0, tap, last];
    let spans = [(0, tap), (tap, last)];
    for (a, z) in spans {
        let n = (z - a + 9) / 10;
        for i in 1..n {
            joints.push(a + i * (z - a) / n);
        }
    }
    joints.sort_unstable();
    for &x in &joints {
        b.insert(
            EntitySpec::new(b.ctx.protos.id("pipe").unwrap(), x, y, NORTH).with_fluid(0, fluid),
        );
    }
    let ground = b.ctx.protos.id("pipe-to-ground").unwrap();
    for xy in joints.windows(2) {
        let (l, r) = (xy[0], xy[1]);
        if r - l <= 3 {
            for x in l + 1..r {
                b.insert(
                    EntitySpec::new(b.ctx.protos.id("pipe").unwrap(), x, y, NORTH)
                        .with_fluid(0, fluid),
                );
            }
        } else {
            b.insert(EntitySpec::new(ground, l + 1, y, WEST).with_fluid(0, fluid));
            b.insert(EntitySpec::new(ground, r - 1, y, EAST).with_fluid(0, fluid));
        }
    }
    let tap_y = if y < b.layout.height / 2 {
        y + 1
    } else {
        y - 1
    };
    b.insert(
        EntitySpec::new(b.ctx.protos.id("pipe").unwrap(), tap, tap_y, NORTH).with_fluid(0, fluid),
    )
}

#[derive(Clone, Copy)]
struct Site {
    pos: Pt,
    size: i32,
    wet: bool,
    boost: f64,
    noise: f64,
}

#[derive(Clone)]
struct Machine {
    id: EntityId,
    recipe: Option<RecipeId>,
    cap: f64,
    run: f64,
    prod: f64,
}

struct Packing<'a, 'b> {
    b: Board<'a, 'b>,
    d: Design,
    sites: Vec<Site>,
    machines: Vec<Machine>,
    wanted: BTreeMap<&'a str, f64>,
    hints: BTreeMap<&'a str, Vec<(Pt, f64)>>,
    imports: BTreeMap<&'static str, Vec<Pt>>,
    beacons: Vec<EntityId>,
}

impl<'a, 'b: 'a> Packing<'a, 'b> {
    fn new(
        ctx: &'a SynthContext<'b>,
        d: Design,
        rng: &mut SmallRng,
    ) -> (Self, [(FluidId, EntityId); 2]) {
        let mut b = Board::new(ctx, Layout::new(d.w, d.h));
        let imports = station(&mut b, d.station_x, d.station_y);
        let water = inlet(&mut b, 1, d.wet / 3, FLUID_WATER);
        let crude = inlet(&mut b, d.h - 2, d.wet / 2, FLUID_CRUDE_OIL);
        let yard = Rect::new(d.station_x - 1, d.station_y - 4, 26, 9);
        let mut sites = Vec::new();
        let wet_offset = rng.gen_range(0..=1);
        let mut y = 4 + rng.gen_range(0..=1);
        let mut push = |x, y, size, wet| {
            let r = Rect::new(x, y, size, size);
            if !yard.intersects(&r) && b.clear(r) {
                sites.push(Site {
                    pos: (x, y),
                    size,
                    wet,
                    boost: 0.,
                    noise: rng.gen_range(-2.0..2.0),
                });
            }
        };
        for (row, y) in (5 + wet_offset..=d.h - 9)
            .step_by(d.wet_pitch as usize)
            .enumerate()
        {
            for (col, x) in (3..d.wet - 4).step_by(d.wet_pitch as usize).enumerate() {
                if d.split_wet && col > 0 && (col + row) % 3 != 0 {
                    push(x + 1, y + 1, 3, true);
                } else {
                    push(x, y, 5, true);
                }
            }
        }
        let mut row = 0;
        while y <= d.h - 7 {
            let shift = if d.pitch == 5 { row % 2 } else { 0 };
            for x in (d.wet + shift..d.w - 3).step_by(d.pitch as usize) {
                push(x, y, 3, false);
            }
            y += 3 + if row % 2 == 0 { 3 } else { d.aisle };
            row += 1;
        }
        let mut out = Self {
            b,
            d,
            sites,
            machines: Vec::new(),
            wanted: BTreeMap::new(),
            hints: BTreeMap::new(),
            imports,
            beacons: Vec::new(),
        };
        out.field(yard, rng);
        (out, [(FLUID_WATER, water), (FLUID_CRUDE_OIL, crude)])
    }

    /// Select beacon positions by marginal coverage on the available sockets.
    /// Keep physical docks away from beacons and leave most wet aisles open.
    fn field(&mut self, yard: Rect, rng: &mut SmallRng) {
        let d = self.d;
        if d.field == 0 {
            return;
        }
        let p = self.b.ctx.protos;
        let speed = p.module_id("speed-module-2").unwrap();
        let eff = p.module_id("efficiency-module-2").unwrap();
        let mut positions = Vec::new();
        let mut counts = vec![0usize; self.sites.len()];
        let mut fast = vec![0usize; self.sites.len()];
        let site_rect = |s: Site| Rect::new(s.pos.0, s.pos.1, s.size, s.size);
        for y in 3..d.h - 5 {
            for x in 2..d.w - 4 {
                let r = Rect::new(x, y, 3, 3);
                if r.intersects(&yard) || !self.b.clear(r) {
                    continue;
                }
                if self.sites.iter().any(|&s| r.intersects(&site_rect(s))) {
                    continue;
                }
                let hits: Vec<_> = self
                    .sites
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &s)| {
                        let sr = site_rect(s);
                        r.expand(3).intersects(&sr).then_some(i)
                    })
                    .collect();
                if hits.len() >= 2 {
                    positions.push((r, hits, rng.gen_range(0.0..0.25)));
                }
            }
        }
        let limit = self.sites.len()
            * match d.field {
                1 | 2 => 39,
                3 => 38,
                _ => 58,
            }
            / 100;
        for iteration in 0..limit {
            let modules = match d.field {
                1 => [eff, eff],
                2 if iteration % 5 == 0 => [eff, eff],
                2 if iteration % 5 <= 2 => [speed, eff],
                2 => [speed, speed],
                3 => [speed, speed],
                _ if iteration % 5 == 4 => [eff, eff],
                _ => [speed, speed],
            };
            let mut best = None;
            for (i, (_, hits, noise)) in positions.iter().enumerate() {
                let score = noise
                    + hits
                        .iter()
                        .map(|&j| {
                            let s = self.sites[j];
                            let marginal = [1., 0.49, 0.26, 0.10, 0.][counts[j].min(4)];
                            marginal * if s.wet { 0.63 } else { 1. }
                        })
                        .sum::<f64>();
                if best.map_or(true, |(v, _)| score > v) {
                    best = Some((score, i));
                }
            }
            let Some((score, i)) = best else {
                break;
            };
            if score < 1.2 {
                break;
            }
            let (r, hits, _) = positions.swap_remove(i);
            for j in hits {
                counts[j] += 1;
                fast[j] += modules.iter().filter(|&&m| m == speed).count();
            }
            positions.retain(|(rr, _, _)| !rr.intersects(&r.expand(1)));
            let id = self.b.insert(
                EntitySpec::new(p.id("beacon").unwrap(), r.x0, r.y0, NORTH).with_modules(&modules),
            );
            self.beacons.push(id);
        }
        for (i, site) in self.sites.iter_mut().enumerate() {
            // A smaller wet machine is centered inside its five-tile envelope; its
            // exact incidence is recomputed at assignment, not inferred from this bound.
            site.boost = 0.45 * fast[i] as f64 / (counts[i].max(1) as f64).sqrt();
        }
    }

    fn boost(&self, r: Rect) -> f64 {
        let p = self.b.ctx.protos;
        let mut n = 0usize;
        let mut speed = 0.;
        for &id in &self.beacons {
            if self.b.rect(id).expand(3).intersects(&r) {
                n += 1;
                speed += self
                    .b
                    .layout
                    .modules(id)
                    .iter()
                    .map(|m| f64::from(p.modules[m as usize].effect.speed) * 0.0015)
                    .sum::<f64>();
            }
        }
        speed
            * self
                .b
                .ctx
                .catalog
                .entity("beacon")
                .unwrap()
                .profile
                .get(n.saturating_sub(1))
                .copied()
                .unwrap_or_else(|| 1. / (n.max(1) as f64).sqrt())
    }

    fn group(
        &mut self,
        recipe: Option<RecipeId>,
        desired: f64,
        full: bool,
        rng: &mut SmallRng,
    ) -> Result<f64, &'static str> {
        let ctx = self.b.ctx;
        let r = recipe.and_then(|id| ctx.recipes.get(id));
        let name = r.map_or("lab", |r| default_machine_for_category(&r.category));
        let entity = ctx.catalog.entity(name).unwrap();
        let pid = ctx.protos.id(name).unwrap();
        let slots = entity.module_slots.unwrap_or(0) as usize;
        let mut ids = Vec::new();
        if r.map_or(true, |r| r.productivity_eligible) {
            ids.resize(
                slots,
                ctx.protos.module_id("productivity-module-2").unwrap(),
            );
        } else {
            ids.resize(
                slots.min(self.d.nonprod),
                ctx.protos.module_id("speed-module-2").unwrap(),
            );
            ids.resize(slots, ctx.protos.module_id("efficiency-module-2").unwrap());
        }
        let mods = Modules::from_slice(&ids);
        let own = |getter: fn(&factorio_layout::Effect) -> i32| {
            ids.iter()
                .map(|&m| f64::from(getter(&ctx.protos.modules[m as usize].effect)) * 1e-3)
                .sum::<f64>()
        };
        let prod = 1. + own(|e| e.productivity);
        let own_speed = 1. + own(|e| e.speed);
        let base_rate = r.map_or_else(
            || {
                (1. + ctx
                    .catalog
                    .research_bonus("laboratory-speed")
                    .unwrap_or(2.5))
                    / 60.
            },
            |r| entity.crafting_speed.unwrap() / r.energy_seconds,
        );
        let wet = r.is_some_and(|r| !recipe_fluid_bindings(&r.name).is_empty());
        let size = ctx.protos.get(pid).size(NORTH).0;
        let mut picks = Vec::new();
        let mut total = 0.;
        while total + 1e-8 < desired {
            let mut best = None;
            for (i, s) in self.sites.iter().enumerate() {
                if wet != s.wet || size > s.size {
                    continue;
                }
                let offset = (s.size - size) / 2;
                let point = (s.pos.0 + offset, s.pos.1 + offset);
                let c = (point.0 + size / 2, point.1 + size / 2);
                let boost = if size == s.size {
                    s.boost
                } else {
                    self.boost(Rect::new(point.0, point.1, size, size))
                };
                let speed = (own_speed + boost).max(0.2);
                let capacity = base_rate * speed;
                let mut cost = 0.;
                let mut weight = 0.;
                let mut local = 0.0f64;
                if let Some(r) = r {
                    for (item, amount) in &r.results {
                        if let Some(hints) = self.hints.get(item.as_str()) {
                            // Favor local delivery, but include the center of demand so
                            // replicas do not all collapse onto one lucky consumer.
                            let near = hints
                                .iter()
                                .map(|&(p, _)| dist(p, c))
                                .fold(f64::INFINITY, f64::min);
                            let flow: f64 = hints.iter().map(|&(_, w)| w).sum();
                            let mean = hints.iter().map(|&(p, w)| dist(p, c) * w).sum::<f64>()
                                / flow.max(1e-6);
                            let w = amount.sqrt().min(7.);
                            cost += w * (0.76 * near + 0.24 * mean);
                            weight += w;
                            if self.d.direct || self.d.belt {
                                for &(p, rate) in hints {
                                    let dx = (p.0 - c.0).abs();
                                    let dy = (p.1 - c.1).abs();
                                    let di = self.d.direct
                                        && ((dx == 4 && dy <= 2) || (dy == 4 && dx <= 2));
                                    let lane = self.d.belt
                                        && ((dy == 6 && dx <= 6) || (dx == 6 && dy <= 6));
                                    if di || lane {
                                        local = local
                                            .max(1.8 + 3.2 * (rate.min(capacity * amount)).sqrt());
                                    }
                                }
                            }
                        }
                    }
                    for (item, amount) in &r.ingredients {
                        if let Some(ps) = self.imports.get(item.as_str()) {
                            let w = 0.65 * amount.sqrt();
                            cost +=
                                w * ps.iter().map(|&p| dist(c, p)).fold(f64::INFINITY, f64::min);
                            weight += w;
                        }
                    }
                }
                let hub = (self.d.station_x + 9, self.d.station_y - 2);
                let cost = (cost + 0.33 * dist(c, hub)) / (weight + 0.33);
                let adjacency = picks.last().map_or(0.0, |&(_, p, _)| dist(c, p));
                let spare_refinery_slot = wet && self.d.split_wet && s.size > size;
                let score = -cost - 0.08 * adjacency + 13. * speed.ln() + local + s.noise
                    - if spare_refinery_slot { 5. } else { 0. };
                if best.map_or(true, |(v, _, _, _)| score > v) {
                    best = Some((score, i, point, capacity));
                }
            }
            let Some((_, i, point, cap)) = best else {
                return Err(if wet { "wet slots" } else { "dry slots" });
            };
            self.sites.swap_remove(i);
            // An empty assembler is placed before its recipe by the live stamper.
            // In Factorio it is not rotatable until the fluid recipe is installed.
            let dir = if let Some(r) = r.filter(|_| wet && name != "assembling-machine-3") {
                let proto = ctx.protos.get(pid);
                let offset = rng.gen_range(0..DIRS.len());
                (0..DIRS.len())
                    .map(|i| DIRS[(i + offset) % DIRS.len()])
                    .max_by_key(|&dir| {
                        proto
                            .fluid_ports
                            .iter()
                            .map(|port| {
                                if !recipe_fluid_bindings(&r.name)
                                    .iter()
                                    .any(|&(fb, _)| fb == port.fluidbox as usize)
                                {
                                    return 0;
                                }
                                let p = factorio_layout::proto::world_port(
                                    proto, port, point.0, point.1, dir,
                                );
                                if !self.b.free(p.target()) {
                                    -120
                                } else if self.b.free(step(p.target(), p.dir, 1)) {
                                    0
                                } else {
                                    -1
                                }
                            })
                            .sum::<i32>()
                    })
                    .unwrap()
            } else {
                NORTH
            };
            let mut spec = EntitySpec::new(pid, point.0, point.1, dir);
            spec.modules = mods;
            if let Some(recipe) = recipe {
                spec.recipe = recipe;
            }
            let id = self.b.insert(spec);
            picks.push((id, center(self.b.rect(id)), cap));
            total += cap;
        }
        let run = if full { total } else { desired / self.d.margin };
        for (id, p, cap) in picks {
            let actual = run * cap / total;
            if let Some(r) = r {
                for (item, amount) in &r.ingredients {
                    *self.wanted.entry(item).or_default() += actual * amount;
                    self.hints
                        .entry(item)
                        .or_default()
                        .push((p, actual * amount));
                }
            } else {
                for &item in PRODUCED_SCIENCE_PACKS {
                    *self.wanted.entry(item).or_default() += actual;
                    self.hints.entry(item).or_default().push((p, actual));
                }
            }
            self.machines.push(Machine {
                id,
                recipe,
                cap,
                run: actual,
                prod,
            });
        }
        Ok(total)
    }

    fn produce(&mut self, graph: &Graph, rng: &mut SmallRng) -> Result<(), &'static str> {
        self.group(None, self.d.target / 60., true, rng)?;
        for &id in &graph.order {
            let ctx = self.b.ctx;
            let r = ctx.recipes.get(id).unwrap();
            let (item, amount) = &r.results[0];
            let supply = self.wanted.get(item.as_str()).copied().unwrap_or(0.);
            if supply <= 0. {
                continue;
            }
            let full = PRODUCED_SCIENCE_PACKS.contains(&item.as_str());
            let n = ctx
                .catalog
                .entity(default_machine_for_category(&r.category))
                .unwrap()
                .module_slots
                .unwrap_or(0);
            let prod = if r.productivity_eligible {
                1. + f64::from(n) * 0.06
            } else {
                1.
            };
            self.group(
                Some(id),
                supply / (amount * prod) * if full { 1.00001 } else { self.d.margin },
                full,
                rng,
            )?;
        }
        let want = |item: &str| self.wanted.get(item).copied().unwrap_or(0.);
        // Refinery -> heavy cracker -> light cracker. Solve gas after subtracting
        // the heavy fluid reserved for electric engines' lubricant.
        let heavy = want("heavy-oil");
        let gas = want("petroleum-gas");
        let p = 1.18;
        let aop = (gas + heavy * (30. * p / 40.) * (20. * p / 30.))
            / (55. * p + (45. * p + 25. * p * (30. * p / 40.)) * (20. * p / 30.));
        let aop = aop.max(heavy / (25. * p));
        let hoc = (aop * 25. * p - heavy) / 40.;
        let loc = (aop * 45. * p + hoc * 30. * p) / 30.;
        for (name, rate) in OIL.into_iter().zip([aop, hoc, loc]) {
            self.group(
                Some(self.b.ctx.recipes.id(name).unwrap()),
                rate * self.d.margin * 1.06,
                false,
                rng,
            )?;
        }
        Ok(())
    }
}

fn problem<'a>(
    ctx: &SynthContext<'a>,
    base_layout: Layout,
    fluid_demands: Vec<FluidNetDemand>,
) -> RoutingProblem<'a> {
    RoutingProblem {
        scenario_id: "sol_high:physical".into(),
        description: String::new(),
        base_layout,
        fluid_demands,
        item_demands: Vec::new(),
        require_internal_power: true,
        require_roboport_gap: true,
        catalog: ctx.catalog,
        protos: ctx.protos,
        recipes: ctx.recipes,
    }
}

fn fluid_route(p: &Packing<'_, '_>, taps: [(FluidId, EntityId); 2]) -> Layout {
    let mut base = p.b.layout.clone();
    let ctx = p.b.ctx;
    stamp_recipe_fluids(&mut base, ctx.protos, ctx.recipes);
    let mut endpoints = BTreeMap::<FluidId, Vec<(EntityId, u8)>>::new();
    for m in &p.machines {
        if let Some(r) = m.recipe.and_then(|id| ctx.recipes.name(id)) {
            for &(fb, f) in recipe_fluid_bindings(r) {
                endpoints.entry(f).or_default().push((m.id, fb as u8));
            }
        }
    }
    for (f, id) in taps {
        endpoints.entry(f).or_default().push((id, 0));
    }
    let nets = endpoints
        .into_iter()
        .map(|(fluid_id, endpoints)| FluidNetDemand {
            name: fluid_id.to_string(),
            fluid_id,
            endpoints,
            requires_boundary_port: false,
        })
        .collect();
    let mut layout = ProductionRouter.route(&problem(ctx, base, nets)).layout;
    // The shared router also places poles; wait until the logistics terminals are fixed.
    for id in layout
        .ids()
        .filter(|&id| ctx.protos.get(layout.proto(id)).name == "substation")
        .collect::<Vec<_>>()
    {
        layout.remove(id).unwrap();
    }
    layout
}

#[derive(Clone, Copy)]
struct Dock {
    arm: Pt,
    chest: Pt,
    dir: u8,
}
fn docks(b: &Board<'_, '_>, m: EntityId) -> Vec<Dock> {
    docks_at(b, m, 1)
}

fn docks_at(b: &Board<'_, '_>, m: EntityId, reach: i32) -> Vec<Dock> {
    let r = b.rect(m);
    let mut list = Vec::new();
    for d in DIRS {
        for p in r.tiles() {
            if r.contains_tile(step(p, d, 1).0, step(p, d, 1).1) {
                continue;
            }
            let arm = step(p, d, reach);
            let chest = step(p, d, 2 * reach);
            if b.free(arm) && b.inside(chest) {
                list.push(Dock { arm, chest, dir: d });
            }
        }
    }
    list
}

fn ports(b: &mut Board<'_, '_>, d: Design, count: usize) -> Result<Vec<Rect>, &'static str> {
    let mut zones = Vec::<Rect>::new();
    let mut locs = Vec::<Pt>::new();
    let mut choices = Vec::new();
    for y in 24..=d.h - 28 {
        for x in 24..=d.w - 28 {
            let r = Rect::new(x, y, 4, 4);
            if b.clear(r) {
                choices.push(r);
            }
        }
    }
    let aim = (d.station_x + 9, d.station_y - 1);
    while locs.len() < count {
        let coverage_aim = if locs.len() < 4 {
            [
                (24, 24),
                (d.w - 28, d.h - 28),
                (24, d.h - 28),
                (d.w - 28, 24),
            ][locs.len()]
        } else {
            aim
        };
        let best = choices
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                zones.is_empty() || zones.iter().any(|z| !z.separated_by(&r.expand(23), 1))
            })
            .min_by_key(|(_, r)| {
                let p = (r.x0, r.y0);
                let near = locs.iter().map(|&q| sq(p, q)).min().unwrap_or(100);
                sq(p, coverage_aim) + (130 - near).max(0) * 2
            })
            .map(|(i, _)| i);
        let Some(i) = best else {
            break;
        };
        let r = choices.swap_remove(i);
        let p = (r.x0, r.y0);
        let id = b.add("roboport", p, NORTH);
        b.layout.logistics_mut(id).robots = 105;
        locs.push(p);
        zones.push(r.expand(23));
        choices.retain(|rr| !r.intersects(rr));
    }
    if zones.is_empty() {
        return Err("roboport land");
    }
    Ok(zones)
}

type Inputs<'a> = BTreeMap<EntityId, Vec<(&'a str, f64, f64)>>;
type Outputs<'a> = BTreeMap<EntityId, (&'a str, f64)>;

struct Lane<'a> {
    item: &'a str,
    from: EntityId,
    to: EntityId,
    a: Dock,
    b: Dock,
    dir: u8,
    tiles: Vec<Pt>,
    peak: f64,
    value: f64,
}

fn belt_named(name: &str) -> bool {
    name.ends_with("transport-belt")
}

// Short lanes provide a second local primitive when producer and consumer miss
// a direct swing. Never allow two constructed lanes to side-load one another.
fn lane_clear(b: &Board<'_, '_>, a: Dock, z: Dock, dir: u8, tiles: &[Pt]) -> bool {
    if a.arm == z.arm || !b.free(a.arm) || !b.free(z.arm) {
        return false;
    }
    let adjacent_belt = |p| b.at(p).is_some_and(|id| belt_named(b.name(id)));
    tiles.iter().all(|&p| {
        b.free(p) && p != a.arm && p != z.arm && DIRS.iter().all(|&d| !adjacent_belt(step(p, d, 1)))
    }) && {
        let p = step(z.chest, dir, 1);
        b.inside(p) && !adjacent_belt(p)
    }
}

fn wire_lanes(
    b: &mut Board<'_, '_>,
    ins: &mut Inputs<'_>,
    out: &mut Outputs<'_>,
    machines: &BTreeMap<EntityId, &Machine>,
) {
    let mut lanes = Vec::new();
    for (&from, &(item, capacity)) in out.iter() {
        let starts = docks(b, from);
        for (&to, inputs) in ins.iter() {
            let Some(&(_, count, rate)) = inputs.iter().find(|&&(s, _, _)| s == item) else {
                continue;
            };
            let peak = count * machines[&to].cap;
            if peak * 1.05 > capacity
                || peak > 12.0
                || sq(center(b.rect(from)), center(b.rect(to))) > 144
            {
                continue;
            }
            for a in starts.iter().copied().filter(|s| b.free(s.chest)) {
                for z in docks(b, to).into_iter().filter(|s| b.free(s.chest)) {
                    let dx = z.chest.0 - a.chest.0;
                    let dy = z.chest.1 - a.chest.1;
                    let length = dx.abs() + dy.abs();
                    if (dx != 0 && dy != 0) || length > 6 {
                        continue;
                    }
                    let dir = if dx > 0 {
                        EAST
                    } else if dx < 0 {
                        WEST
                    } else if dy > 0 {
                        SOUTH
                    } else if dy < 0 {
                        NORTH
                    } else {
                        (a.dir + 4) % 16
                    };
                    let tiles = (0..=length)
                        .map(|n| step(a.chest, dir, n))
                        .collect::<Vec<_>>();
                    if lane_clear(b, a, z, dir, &tiles) {
                        let saved_request = if inputs.len() == 1 { 2. } else { 0. };
                        let value = saved_request + (rate * (1.1 + 0.18 * length as f64)).sqrt()
                            - 0.33 * length as f64;
                        if value > 0.5 {
                            lanes.push(Lane {
                                item,
                                from,
                                to,
                                a,
                                b: z,
                                dir,
                                tiles,
                                peak,
                                value,
                            });
                        }
                    }
                }
            }
        }
    }
    lanes.sort_by(|a, b| b.value.total_cmp(&a.value));
    for l in lanes {
        let remaining = &mut out.get_mut(&l.from).unwrap().1;
        if l.peak * 1.05 > *remaining || !lane_clear(b, l.a, l.b, l.dir, &l.tiles) {
            continue;
        }
        let inputs = ins.get_mut(&l.to).unwrap();
        let Some(i) = inputs.iter().position(|&(s, _, _)| s == l.item) else {
            continue;
        };
        *remaining -= l.peak;
        inputs.swap_remove(i);
        let tier = if l.peak <= 4.5 {
            "transport-belt"
        } else if l.peak <= 8.5 {
            "fast-transport-belt"
        } else {
            "express-transport-belt"
        };
        for p in l.tiles {
            b.add(tier, p, l.dir);
        }
        b.arm(l.a.arm, l.a.dir ^ 8, Some(l.item));
        b.arm(l.b.arm, l.b.dir, Some(l.item));
    }
}

fn solid_route(
    b: &mut Board<'_, '_>,
    machines: &[Machine],
    d: Design,
    zones: &[Rect],
) -> Result<(), &'static str> {
    let recipes = b.ctx.recipes;
    let place: BTreeMap<_, _> = machines.iter().map(|m| (m.id, m)).collect();
    let mut ins = Inputs::new();
    let mut out = Outputs::new();
    for m in machines {
        if let Some(id) = m.recipe {
            let r = recipes.get(id).unwrap();
            let input = r
                .ingredients
                .iter()
                .filter(|(s, _)| fluid_name_to_id(s).is_none())
                .map(|(s, a)| (s.as_str(), *a, a * m.run))
                .collect();
            ins.insert(m.id, input);
            if let Some((item, a)) = r
                .results
                .iter()
                .find(|(s, _)| fluid_name_to_id(s).is_none())
            {
                out.insert(m.id, (item, a * m.cap * m.prod));
            }
        } else {
            ins.insert(
                m.id,
                PRODUCED_SCIENCE_PACKS
                    .iter()
                    .copied()
                    .chain(["space-science-pack"])
                    .map(|s| (s, 1., m.run))
                    .collect(),
            );
        }
    }
    let full_outputs = out.clone();
    if d.direct {
        let mut links = Vec::new();
        for (&id, &(item, cap)) in &out {
            for reach in [1, 2] {
                for dock in docks_at(b, id, reach) {
                    let Some(sink) = b.at(dock.chest) else {
                        continue;
                    };
                    let Some(inputs) = ins.get(&sink) else {
                        continue;
                    };
                    let Some((_, a, rate)) = inputs.iter().find(|(s, _, _)| *s == item) else {
                        continue;
                    };
                    let peak = a * place[&sink].cap;
                    if cap > 1.03 * peak && peak < if reach == 1 { 20. } else { 2.7 } {
                        links.push((
                            rate * 1.2 + 0.65 - 0.15 * f64::from(reach),
                            id,
                            sink,
                            dock,
                            item,
                            peak,
                            reach,
                        ));
                    }
                }
            }
        }
        links.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, id, sink, dock, item, peak, reach) in links {
            let Some(remaining) = out.get_mut(&id) else {
                continue;
            };
            if !b.free(dock.arm) || remaining.1 < peak * 1.03 {
                continue;
            }
            let inputs = ins.get_mut(&sink).unwrap();
            if let Some(i) = inputs.iter().position(|&(s, _, _)| s == item) {
                remaining.1 -= peak;
                inputs.swap_remove(i);
                if reach == 1 {
                    b.arm(dock.arm, dock.dir ^ 8, Some(item));
                } else {
                    let id = b.add("long-handed-inserter", dock.arm, dock.dir ^ 8);
                    b.layout.logistics_mut(id).filters.push(item.into());
                }
            }
        }
    }
    if d.belt {
        wire_lanes(b, &mut ins, &mut out, &place);
    }
    let bot_items: BTreeSet<_> = ins.values().flatten().map(|&(item, _, _)| item).collect();
    let mut wired = BTreeSet::new();
    for m in machines {
        for t in docks(b, m.id) {
            wired.insert(t.chest);
        }
    }
    // One request inventory can feed both sides of a three-tile aisle. Schedule
    // the most constrained terminal first and favor a mate without a long detour.
    let covered = |p: Pt| zones.iter().any(|z| z.contains_tile(p.0, p.1));
    let mut jobs: Vec<_> = machines.iter().map(|m| m.id).collect();
    jobs.sort_by_key(|&id| {
        docks(b, id)
            .iter()
            .filter(|t| covered(t.chest) && b.free(t.chest))
            .count()
    });
    for id in jobs {
        let inputs = &ins[&id];
        let output = out.get(&id).copied().filter(|(item, residual)| {
            bot_items.contains(item) || *residual == full_outputs[&id].1
        });
        let ds = docks(b, id);
        if !inputs.is_empty() {
            let pick = ds
                .iter()
                .filter(|s| covered(s.chest))
                .filter_map(|s| {
                    let existing = b.at(s.chest);
                    if existing.is_some_and(|id| !d.share || b.name(id) != REQUESTER) {
                        return None;
                    }
                    if output.is_some()
                        && !ds.iter().any(|t| {
                            t.arm != s.arm
                                && t.chest != s.chest
                                && t.chest != s.arm
                                && t.arm != s.chest
                                && covered(t.chest)
                                && b.free(t.chest)
                        })
                    {
                        return None;
                    }
                    let mut value = if existing.is_some() { 20 } else { 0 };
                    if d.share && existing.is_none() {
                        let arm = step(s.chest, s.dir, 1);
                        let remote = step(arm, s.dir, 1);
                        if b.free(arm)
                            && b.at(remote)
                                .is_some_and(|m| place.contains_key(&m) && !ins[&m].is_empty())
                        {
                            value += 6;
                        }
                    }
                    let neighbors = DIRS
                        .iter()
                        .filter(|&&dir| b.free(step(s.chest, dir, 1)))
                        .count();
                    Some((value + neighbors as i32, s, existing))
                })
                .max_by_key(|&(v, _, _)| v)
                .ok_or("request dock")?;
            let (_, s, existing) = pick;
            let chest = existing.unwrap_or_else(|| b.add(REQUESTER, s.chest, NORTH));
            // Buffer enough for several trips in flight, but don't hoard slow
            // intermediates in a science branch that has already filled up.
            for &(item, amount, rate) in inputs {
                let n = (rate * 12.).max(amount * 2.2).ceil().max(4.).min(360.) as u32;
                let req = &mut b.layout.logistics_mut(chest).requests;
                if let Some((_, count)) = req.iter_mut().find(|(s, _)| s == item) {
                    *count += n;
                } else {
                    req.push((item.to_owned(), n));
                }
            }
            b.arm(s.arm, s.dir, None);
        }
        if let Some((item, _)) = output {
            let s = ds
                .iter()
                .filter(|s| covered(s.chest) && b.free(s.arm) && b.free(s.chest))
                .max_by_key(|s| {
                    let (item, _) = output.unwrap();
                    let nearest = machines
                        .iter()
                        .filter(|m| ins[&m.id].iter().any(|&(s, _, _)| s == item))
                        .map(|m| sq(center(b.rect(m.id)), s.chest))
                        .min()
                        .unwrap_or(0);
                    -(nearest as f64).sqrt() as i32 - if wired.contains(&s.arm) { 3 } else { 0 }
                })
                .ok_or("provider dock")?;
            let chest = b.add(PROVIDER, s.chest, NORTH);
            b.layout.logistics_mut(chest).bar = Some(1);
            b.arm(s.arm, s.dir ^ 8, Some(item));
        }
    }
    Ok(())
}

fn build(
    ctx: &SynthContext<'_>,
    graph: &Graph,
    d: Design,
    rng: &mut SmallRng,
) -> Result<Layout, &'static str> {
    let (mut p, taps) = Packing::new(ctx, d, rng);
    p.produce(graph, rng)?;
    // Empty beacon coverage costs money but changes no machine's rate.
    for &id in &p.beacons {
        if !p
            .machines
            .iter()
            .any(|m| p.b.rect(id).expand(3).intersects(&p.b.rect(m.id)))
        {
            p.b.layout.remove(id).unwrap();
        }
    }
    let routed = fluid_route(&p, taps);
    let mut b = Board::new(ctx, routed);
    let count = (p.machines.len() / 6).clamp(9, 26);
    let zones = ports(&mut b, d, count)?;
    solid_route(&mut b, &p.machines, d, &zones)?;
    // Give the connected set cover an edge anchor for the external ring in each copy.
    for (x, y) in [(3, 3), (d.w - 5, d.h - 5)] {
        let site = (2..d.h - 3)
            .flat_map(|yy| (2..d.w - 3).map(move |xx| (xx, yy)))
            .filter(|&(xx, yy)| {
                xx.abs_diff(x) <= 7 && yy.abs_diff(y) <= 7 && b.clear(Rect::new(xx, yy, 2, 2))
            })
            .min_by_key(|&a| sq(a, (x, y)));
        if let Some(s) = site {
            b.add("substation", s, NORTH);
        }
    }
    Ok(ProductionRouter
        .route(&problem(ctx, b.layout, Vec::new()))
        .layout)
}
