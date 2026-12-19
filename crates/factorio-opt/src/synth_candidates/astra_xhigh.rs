//! Synthesis by capacity matching on a variable-width, two-sided logistics lattice.
use crate::synth::{
    default_machine_for_category, dominates_3d, stamp_recipe_fluids, verify_and_evaluate_factory,
    FreeFormSynthesizer, SynthCandidate, SynthContext, EXTERNAL_SOLID_INPUTS,
    PRODUCED_SCIENCE_PACKS,
};
use factorio_eval::{
    bridge::is_fluid_name,
    flow::{solve_flow, FlowProblem, MachineGroup, ObjectiveSpec},
};
use factorio_layout::{EntityId, EntitySpec, Layout, EAST, NORTH, SOUTH, WEST};
use rand::{seq::SliceRandom, Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::time::Instant;

pub struct Candidate;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "v1 mixed-cargo contract archive"]
    fn a_cold_start_finds_a_stampable_tradeoff() {
        let catalog = factorio_data::Catalog::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/catalog.json"),
        )
        .unwrap();
        let protos = factorio_eval::bridge::proto_table_from_catalog(&catalog);
        let recipes = factorio_eval::bridge::RecipeIndex::from_catalog(&catalog);
        // No seed blueprint or external service: even a short search should find a complete chain.
        let ctx = SynthContext {
            catalog: &catalog,
            protos: &protos,
            recipes: &recipes,
            budget_secs: 2.,
            min_spm: 30.,
            seed: 42,
        };
        let results = Candidate.synthesize(&ctx);
        assert!(!results.is_empty());
        for c in results {
            // An occupied west station must leave an uninterrupted path to the east copy.
            let positions = |name: &str| {
                c.layout.ids().filter(|&id| protos.get(c.layout.proto(id)).name == name)
                    .map(|id| c.layout.pos(id)).collect::<Vec<_>>()
            };
            let rails = positions("straight-rail");
            let stops = positions("train-stop");
            assert!(!stops.is_empty());
            for (_, y) in stops {
                assert!((0..c.layout.width).step_by(2).all(|x| rails.contains(&(x, y - 8))));
                assert!(!rails.contains(&(0, y - 2)));
            }
            // Re-import through the independent verifier, including its four-copy fluid checks.
            let g = verify_and_evaluate_factory(
                &c.label,
                &c.layout,
                &catalog,
                &protos,
                &recipes,
                ctx.min_spm,
            );
            assert!(g.valid, "{:?}", g.violations);
            assert!(g.spm_per_1000_tiles > 10. && g.bot_charging_utilization < 0.9);
        }
    }
}

const OIL: &str = "advanced-oil-processing";
const HEAVY: &str = "heavy-oil-cracking";
const LIGHT: &str = "light-oil-cracking";
const CABLE: &str = "copper-cable";
const GREEN: &str = "electronic-circuit";
const LAB: &str = "lab";
const ARM: &str = "bulk-inserter";
const OUT: &str = "passive-provider-chest";
const REQ: &str = "requester-chest";
type Rng8 = ChaCha8Rng;

// Work is measured in unmodified machine speed units per SPM. Productivities
// are fixed by contract, so the material balance only needs to be solved once.
struct Job {
    name: String,
    proto: String,
    work: f64,
    base: f64,
    prod: bool,
    slots: usize,
    inputs: Vec<(String, f64, f64)>, // name, batch size, items/s per unit speed
}

struct Model {
    jobs: Vec<Job>,
    dry: Vec<usize>,
    lab: usize,
    cable: usize,
    green: usize,
    profile: Vec<f64>,
    prod: u8,
    speed: u8,
    eff: u8,
}

impl Model {
    // Do not let swaps spend the commissioning reserve. Wall and furnace
    // production compete for bricks while the two science buffers fill.
    fn requirement(&self, i: usize, d: Design) -> (f64, f64) {
        let j = &self.jobs[i];
        if i == self.cable {
            return (j.work - self.jobs[self.green].work * 3. / 2.48, d.margin);
        }
        let reserve = match j.name.as_str() {
            LAB => 1.,
            "stone-brick" => 1.17,
            "production-science-pack" | "military-science-pack" => 1.025,
            name if name.ends_with("-science-pack") => 1.012,
            _ => d.margin,
        };
        (j.work, reserve)
    }

    fn new(ctx: &SynthContext) -> Self {
        let recipes = &ctx.recipes.recipes;
        let mut jobs = Vec::new();
        let mut groups = Vec::new();
        for (i, r) in recipes.iter().enumerate() {
            let proto = default_machine_for_category(&r.category);
            let machine = ctx.catalog.entity(proto).unwrap();
            let slots = machine.module_slots.unwrap() as usize;
            let prod = r.productivity_eligible;
            let rate = machine.crafting_speed.unwrap() / r.energy_seconds;
            if r.name != "basic-oil-processing" {
                groups.push(MachineGroup {
                    recipe_index: i,
                    machine_count: 10000.,
                    crafts_per_second_per_machine: rate,
                    productivity: if prod { 0.06 * slots as f64 } else { 0. },
                });
            }
            jobs.push(Job {
                name: r.name.clone(),
                proto: proto.into(),
                work: 0.,
                base: if prod { 1. - 0.1 * slots as f64 } else { 1. },
                slots,
                prod,
                inputs: r
                    .ingredients
                    .iter()
                    .filter(|(n, _)| !is_fluid_name(n))
                    .map(|(n, q)| (n.clone(), *q, q * rate))
                    .collect(),
            });
        }
        let solution = solve_flow(&FlowProblem {
            recipes: recipes.clone(),
            groups,
            supplies: factorio_eval::nauvis_benchmark_supplies(1e6, 1e6, 1e6, 1e6),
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
        let id = |s: &str| ctx.recipes.id(s).unwrap() as usize;
        for g in solution.groups {
            let i = id(&g.recipe);
            jobs[i].work = g.rate_crafts_per_s * recipes[i].energy_seconds
                / ctx
                    .catalog
                    .entity(&jobs[i].proto)
                    .unwrap()
                    .crafting_speed
                    .unwrap()
                / 60.;
        }
        let lab = jobs.len();
        jobs.push(Job {
            name: LAB.into(),
            proto: LAB.into(),
            work: 1. / 3.5,
            base: 0.8,
            slots: 2,
            prod: true,
            inputs: PRODUCED_SCIENCE_PACKS
                .iter()
                .chain([&"space-science-pack"])
                .map(|n| (n.to_string(), 1., 3.5 / 60.))
                .collect(),
        });
        let dry = (0..=lab)
            .filter(|&i| {
                jobs[i].work > 1e-8 && crate::synth::recipe_fluid_bindings(&jobs[i].name).is_empty()
            })
            .collect();
        let module = |s| ctx.protos.module_id(s).unwrap();
        Self {
            jobs,
            dry,
            lab,
            cable: id(CABLE),
            green: id(GREEN),
            profile: ctx.catalog.entity("beacon").unwrap().profile.clone(),
            prod: module("productivity-module-2"),
            speed: module("speed-module-2"),
            eff: module("efficiency-module-2"),
        }
    }
}

#[derive(Clone, Copy)]
struct Socket {
    x: i32,
    y: i32,
    side: i32, // side pointing toward inventory
    bonus: f64,
    job: usize,
    speeds: usize,
    direct: bool,
}

const VACANT: usize = usize::MAX;
impl Socket {
    fn new(x: i32, y: i32, side: i32) -> Self {
        Self {
            x,
            y,
            side,
            job: VACANT,
            bonus: 0.,
            speeds: 0,
            direct: false,
        }
    }
    fn arm(self) -> i32 {
        self.y + 1 + 2 * self.side
    }
    fn chest(self) -> i32 {
        self.y + 1 + 3 * self.side
    }
    fn speed(self, m: &Model) -> f64 {
        m.jobs[self.job].base + self.bonus + self.speeds as f64 * 0.3
    }
}

struct Board<'a> {
    ctx: &'a SynthContext<'a>,
    m: &'a Model,
    layout: Layout,
    taken: Vec<bool>,
    beacons: Vec<(i32, i32, i32)>,
    fixed: Vec<Socket>,
    free: Vec<Socket>,
    pairs: Vec<(Socket, Socket)>,
    imports: Vec<(String, i32, i32)>,
    ports: usize,
}

#[derive(Clone, Copy, Debug)]
struct Design {
    w: i32,
    bands: i32,
    refs: i32,
    heavy: i32,
    light: i32,
    train: i32,
    slim: i32,
    apron: bool,
    direct: i32,
    speed: f64,
    fill: f64,
    phase: i32,
    margin: f64,
}

impl<'a> Board<'a> {
    fn new(ctx: &'a SynthContext<'a>, m: &'a Model, d: Design) -> Self {
        let h = 58 + d.bands * 12;
        Self {
            ctx,
            m,
            layout: Layout::new(d.w, h),
            taken: vec![false; (d.w * h) as usize],
            beacons: Vec::new(),
            fixed: Vec::new(),
            free: Vec::new(),
            pairs: Vec::new(),
            imports: Vec::new(),
            ports: 0,
        }
    }

    fn clear(&self, x: i32, y: i32, w: i32, h: i32) -> bool {
        let stride = self.layout.width;
        x >= 0
            && y >= 0
            && x + w <= stride
            && y + h <= self.layout.height
            && (y..y + h).all(|j| (x..x + w).all(|i| !self.taken[(j * stride + i) as usize]))
    }
    fn put(&mut self, n: &str, x: i32, y: i32, dir: u8) -> Option<EntityId> {
        let p = self.ctx.protos;
        let proto = p.id(n)?;
        let (w, h) = p.get(proto).size(dir);
        if n != "cargo-wagon" {
            if !self.clear(x, y, w, h) {
                return None;
            }
            for j in y..y + h {
                for i in x..x + w {
                    self.taken[(j * self.layout.width + i) as usize] = true;
                }
            }
        }
        self.layout
            .insert(p, EntitySpec::new(proto, x, y, dir))
            .ok()
    }
    fn pipe(&mut self, x: i32, y: i32) -> Option<()> {
        self.put("pipe", x, y, NORTH)?;
        Some(())
    }
    fn row(&mut self, x0: i32, x1: i32, y: i32) -> Option<()> {
        for x in x0..=x1 {
            self.pipe(x, y)?;
        }
        Some(())
    }
    fn rise(&mut self, x: i32, y0: i32, y1: i32) -> Option<()> {
        for y in y0..=y1 {
            self.pipe(x, y)?;
        }
        Some(())
    }
    fn jump(&mut self, x: i32, y0: i32, y1: i32) -> Option<()> {
        self.put("pipe-to-ground", x, y0, NORTH)?;
        self.put("pipe-to-ground", x, y1, SOUTH)?;
        Some(())
    }
    fn pole(&mut self, x: i32, y: i32) -> Option<()> {
        self.put("substation", x, y, NORTH)?;
        Some(())
    }
    fn beacon(&mut self, x: i32, y: i32, k: i32) -> Option<()> {
        let id = self.put("beacon", x, y, NORTH)?;
        let m = self.m;
        let mods = match k {
            0 => [m.eff, m.eff],
            1 => [m.speed, m.eff],
            _ => [m.speed, m.speed],
        };
        self.layout
            .set_modules(
                self.ctx.protos,
                id,
                factorio_layout::Modules::from_slice(&mods),
            )
            .ok()?;
        self.beacons.push((x, y, k));
        Some(())
    }
    fn bonus(&self, x: i32, y: i32, size: i32) -> f64 {
        let mut n = 0;
        let mut k = 0;
        for &(a, b, c) in &self.beacons {
            if a >= x - 5 && b >= y - 5 && a < x + size + 3 && b < y + size + 3 {
                n += 1;
                k += c;
            }
        }
        if n == 0 {
            0.
        } else {
            0.45 * k as f64 * self.m.profile[n - 1]
        }
    }
    fn machine(&mut self, s: Socket, dir: u8) -> Option<EntityId> {
        let j = &self.m.jobs[s.job];
        let id = self.put(&j.proto, s.x, s.y, dir)?;
        if s.job != self.m.lab {
            self.layout.set_recipe(id, Some(s.job as u32)).ok()?;
        }
        let mut mods = [if j.prod { self.m.prod } else { self.m.eff }; 4];
        mods[..s.speeds].fill(self.m.speed);
        self.layout
            .set_modules(
                self.ctx.protos,
                id,
                factorio_layout::Modules::from_slice(&mods[..j.slots]),
            )
            .ok()?;
        Some(id)
    }
    fn process(&mut self, name: &str, x: i32, y: i32, dir: u8) -> Option<()> {
        let job = self.ctx.recipes.id(name)? as usize;
        let mut s = Socket::new(x, y, 1);
        s.job = job;
        self.machine(s, dir)?;
        self.fixed.push(s);
        Some(())
    }

    // Water and crude run clear across the stamp. Vertical underground
    // feeders let a continuous speed row straddle *both* input trunks.
    fn refinery(&mut self, d: Design) -> Option<()> {
        let w = d.w;
        let h = 6 + 5 * d.refs;
        let l = h + 2 + 3 * d.heavy;
        let g = l + 2 + 3 * d.light;
        if g + 8 > w {
            return None;
        }
        self.row(0, w - 1, 0)?;
        self.row(0, w - 1, 2)?;
        for x in (6..h).step_by(5) {
            self.process(OIL, x, 8, SOUTH)?;
            self.jump(x + 1, 1, 7)?;
            self.jump(x + 3, 3, 7)?;
            self.pipe(x + 4, 13)?;
            self.jump(x + 2, 13, 15)?;
            self.jump(x, 13, 17)?;
        }
        // Branch the three fractions at successively greater depths.
        self.row(0, h, 14)?;
        self.row(8, l, 16)?;
        self.row(6, g, 18)?;
        for (start, end, job, out) in [(h, l, HEAVY, 15), (l, g, LIGHT, 17)] {
            self.rise(start, 4, out - 2)?;
            self.row(start + 1, end - 2, 4)?;
            for x in (start + 1..end - 1).step_by(3) {
                self.process(job, x, 10, NORTH)?;
                self.jump(x + 2, 5, 9)?;
                self.jump(x, 3, 9)?;
                self.jump(x, 13, out)?;
            }
        }
        self.rise(g, 4, 17)?;
        self.row(g + 1, g + 3, 4)?;
        self.jump(g + 3, 5, 9)?;
        self.jump(g + 1, 3, 9)?;
        self.jump(g + 6, 3, 9)?;
        self.process("sulfur", g + 1, 10, NORTH)?;
        self.process("sulfuric-acid", g + 4, 10, NORTH)?;
        self.rise(g + 6, 13, 19)?;
        self.process("lubricant", 0, 15, NORTH)?;
        self.row(0, 4, 18)?;
        // Power holes are selected before filling the remaining contiguous
        // runs with beacons. Cracking can receive a second bank from below.
        let mut prev = -5;
        for target in (6..w + 7).step_by(15) {
            let x = (prev + 3..=(prev + 18).min(w - 2))
                .filter(|&x| self.clear(x, if x + 2 <= h { 5 } else { 6 }, 2, 2))
                .min_by_key(|x| (target.min(w - 3) - x).abs())?;
            self.pole(x, if x + 2 <= h { 5 } else { 6 })?;
            prev = x;
            if w - x <= 10 {
                break;
            }
        }
        for x in 2 + d.phase..=w - 5 {
            let y = if x + 3 <= h { 4 } else { 6 };
            if self.clear(x, y, 3, 3) {
                self.beacon(x, y, 2)?;
            }
        }
        for x in l + 1..=g - 3 {
            if self.clear(x, 14, 3, 3) {
                self.beacon(x, 14, 2)?;
            }
        }
        // Sulfur is a solid hand-off; the acid plant still needs an iron arm.
        self.beacon(g + 1, 15, 2)?;
        self.beacon(3, 15, 2)?;
        Some(())
    }

    // The whole corridor is reserved before production placement. The two
    // curved junctions overlap the uninterrupted main track on the rail layer.
    fn station(&mut self, main: i32, metals: bool, extra: bool) -> Option<()> {
        let split = 2 * ((self.layout.width - 64) / 4);
        let y = main + 6;
        for x in (0..self.layout.width).step_by(2) {
            self.put("straight-rail", x, main, EAST)?;
        }
        for dx in (20..=44).step_by(2) {
            self.put("straight-rail", split + dx, y, EAST)?;
        }
        let p = self.ctx.protos;
        for (dx, dy, dir) in [
            (1, 0, 6), (8, 2, 6), (12, 4, 6), (15, 6, 14),
            (45, 6, 4), (52, 4, 4), (56, 2, 4), (59, 0, 12),
        ] {
            let rail = if dy == 0 || dy == 6 { "curved-rail-a" } else { "half-diagonal-rail" };
            self.layout.insert(p, EntitySpec::new(p.id(rail)?, split + dx, main + dy, dir)).ok()?;
        }
        for (dx, row, chain) in [
            (-1, main, true), (20, main, false), (44, main, true),
            (65, main, false), (21, y, false), (44, y, true),
        ] {
            let n = if chain { "rail-chain-signal" } else { "rail-signal" };
            self.put(n, split + dx, row + 2, WEST)?;
        }
        let x = split + 20;
        let stop = self.put("train-stop", x + 22, y + 2, EAST)?;
        self.layout.logistics_mut(stop).station = Some(if metals { "Metals" } else { "Materials" }.into());

        // Each unique item costs an equal share of a wagon's ten depot
        // loaders. Keep copper and iron pure to saturate both loading banks.
        let vans = if metals {
            [[1; 10], [0; 10]]
        } else {
            [if extra { [4, 4, 4, 1, 1, 4, 4, 4, 1, 1] } else { [4; 10] }, [2, 3, 2, 3, 5, 3, 2, 3, 2, 3]]
        };
        for (dx, items) in [3, 10].into_iter().zip(vans) {
            let wagon = self.put("cargo-wagon", x + dx, y, EAST)?;
            for (i, k) in items.into_iter().enumerate() {
                let name = EXTERNAL_SOLID_INPUTS[k];
                if !items[..i].contains(&k) {
                    let weight = [100, if metals { 100 } else { 30 }, 54, 100, 100, 16][k];
                    self.layout.logistics_mut(wagon).cargo.push((name.into(), weight));
                }
                let px = x + dx + (i % 5) as i32;
                let (ay, cy, dir) = if i < 5 {
                    (y - 1, y - 2, SOUTH)
                } else {
                    (y + 2, y + 3, NORTH)
                };
                let a = self.put(ARM, px, ay, dir)?;
                self.layout.logistics_mut(a).filters.push(name.into());
                let out = self.put(OUT, px, cy, NORTH)?;
                self.layout.logistics_mut(out).bar = Some(if k == 5 { 1 } else if metals { 4 } else { 9 });
                self.imports.push((name.to_string(), px, cy));
            }
        }
        Some(())
    }

    // The four by four charging pads occupy an interior rectangle. Service
    // alleys are shared with the substation grid, never with another stamp.
    fn lattice(&mut self, d: Design, rng: &mut Rng8) -> Option<()> {
        let w = d.w;
        let north = if d.train == 1 { 54 } else { 42 };
        self.station(north, true, false)?;
        let south = 68 + 12 * (d.bands - 3);
        self.station(south, false, true)?;
        let mid = w / 2;
        let left = 24;
        let right = w - left;
        let poles = [6, left - 3, mid - 1, right + 1, w - 8];

        // Split the charging field around a short central production aisle.
        for x in [left, left + 4, right - 8, right - 4] {
            for i in 0..3*(d.bands-1) {
                if i / 3 == d.slim && (x == left + 4 || x == right - 8) { continue; }
                let y = 30 + 4 * i + if 30 + 4*i >= north { 10 } else { 0 };
                let id = self.put("roboport", x, y, NORTH)?;
                self.layout.logistics_mut(id).robots = 54;
                self.ports += 1;
            }
        }
        // Two bays between the rails, beside the locomotives.
        for y in [north, south] {
            for dx in [36, 40] {
                let id = self.put("roboport", 2*((w-64)/4) + dx, y + 2, NORTH)?;
                self.layout.logistics_mut(id).robots = 54;
                self.ports += 1;
            }
        }
        for y in [27, north + 10, south + 10, south + 22].into_iter().chain(
            (1..d.bands).map(|b| if 27+12*b < north { 27+12*b } else { 40+12*b })
        ) {
            if y != 27 { for &x in &poles {
                self.pole(x, y)?;
            } }
            let mut x = if y==27 { d.phase } else { 0 };
            while x + 3 <= w {
                if !self.clear(x, y, 3, 3) {
                    x += 1;
                    continue;
                }
                let count = if y == 27 {
                    2
                } else {
                    (2. * d.speed + rng.gen::<f64>()).floor() as i32
                };
                if y == 27 || rng.gen::<f64>() < d.fill {
                    self.beacon(x, y, count)?;
                }
                x += 3;
            }
        }
        // Last row of chemistry: leave power sockets between groups of four.
        // Reserve the acid manifold only as far as its westernmost sink.
        let mut low = Vec::new();
        for &x in &poles {
            self.pole(x, 21)?;
        }
        let mut x = 0;
        while x + 3 <= (right + 23).min(w) {
            if !self.clear(x, 22, 3, 3) {
                x += 1;
                continue;
            }
            let mut s = Socket::new(x, 22, 1);
            s.bonus = self.bonus(x, 22, 3);
            low.push(s);
            x += 3;
        }
        let acid = 6 + 5 * d.refs + 2 + 3 * d.heavy + 2 + 3 * d.light + 6;
        let mut upper = f64::INFINITY;
        let mut available = vec![0.; self.m.jobs.len()];
        for s in &self.fixed {
            let j = &self.m.jobs[s.job];
            let bonus = self.bonus(s.x, s.y, if j.name == OIL { 5 } else { 3 });
            available[s.job] += j.base + bonus;
        }
        for (i, &v) in available.iter().enumerate() {
            if v > 0. {
                upper = upper.min(v / self.m.jobs[i].work);
            }
        }
        let estimate = (d.w * 2 * d.bands - (d.bands-1)*32) as f64 / 3.
            * (0.42 + 0.64 * d.speed * d.fill.sqrt());
        let target = upper.min(estimate * 1.06) * d.margin;
        let mut index = 0;
        for name in [
            "electric-engine-unit",
            "plastic-bar",
            "processing-unit",
            "battery",
        ] {
            let job = self.ctx.recipes.id(name)? as usize;
            let j = &self.m.jobs[job];
            let mut capacity = 0.;
            let first = index;
            while capacity < target * j.work || (name == "electric-engine-unit" && index < 2) {
                let mut s = *low.get(index)?;
                s.job = job;
                let tx = s.x
                    + if name == "plastic-bar" || name == "battery" {
                        0
                    } else {
                        1
                    };
                match name {
                    "electric-engine-unit" => {
                        self.pipe(tx, 21)?;
                        if first == index {
                            self.pipe(1, 19)?;
                        }
                    }
                    "plastic-bar" => {
                        if tx > acid - 6 {
                            return None;
                        }
                        self.rise(tx, 19, 21)?;
                    }
                    _ => self.pipe(tx, 21)?,
                }
                capacity += s.speed(self.m);
                self.machine(s, NORTH)?;
                self.fixed.push(s);
                index += 1;
            }
            if name == "electric-engine-unit" {
                self.row(1, low[index - 1].x + 1, 20)?;
            }
            if name == "processing-unit" {
                self.row(low[first].x + 1, acid.max(low.last()?.x + 2), 20)?;
            }
        }
        self.free.extend_from_slice(&low[index..]);

        if d.apron {
            for y in [north, south] {
                for x in [1, 4, 7, w-10, w-7, w-4] {
                    let mut s = Socket::new(x,y+7,-1);
                    s.bonus = self.bonus(s.x, s.y, 3);
                    self.free.push(s);
                }
            }
        }
        let mut want = d.direct;
        let first = (north-30)/12;
        for b in [first, first-1, 4 - 2*first].into_iter().chain(3..d.bands) {
            let y = if 30 + 12*b < north { 30+12*b } else if b == d.bands - 1 { south + 13 } else { 43+12*b };
            let east = (right + 23).min(w - 1);
            let mut regions = vec![(1, east)];
            if b < d.bands - 1 {
                let bank = if b == d.slim { 4 } else { 8 };
                regions = vec![(1, left), (right, east), (left + bank, right - bank)];
            }
            if regions.len() == 3 { regions.rotate_right(1); }
            for (lo, hi) in regions {
                let mut x = lo;
                // Reserve one tile between neighboring process columns for
                // paired cable -> circuit arms. Rank the two possible directions.
                let n = if b <= 2 {
                    want.min((hi - lo) / 7).min(if b==first && hi==left { 1 } else { 2 })
                } else {
                    0
                };
                let begin = lo + if hi == left { 3 * ((hi - lo - 7 * n) / 3) } else { 0 };
                while x + 3 <= hi {
                    if x == begin && n > 0 {
                        for _ in 0..n {
                            for (sy, side) in [(y, 1), (y + 6, -1)] {
                                let mut a = Socket::new(x, sy, side);
                                let mut c = Socket::new(x + 4, sy, side);
                                a.bonus = self.bonus(x, sy, 3);
                                c.bonus = self.bonus(x + 4, sy, 3);
                                if a.bonus < c.bonus {
                                    std::mem::swap(&mut a, &mut c);
                                }
                                a.job = self.m.cable;
                                c.job = self.m.green;
                                a.direct = true;
                                c.direct = true;
                                self.pairs.push((a, c));
                            }
                            x += 7;
                            want -= 1;
                        }
                        continue;
                    }
                    for (sy, side) in [(y, 1), (y + 6, -1)] {
                        let mut s = Socket::new(x, sy, side);
                        s.bonus = self.bonus(x, sy, 3);
                        self.free.push(s);
                    }
                    x += 3;
                }
            }
        }
        Some(())
    }

    // A wirelength pass restricted to isorate swaps: moving a recipe between
    // equivalent fields cannot undo the coverage / machine-count solution.
    // Rebuild the nearest-provider graph periodically to let clusters split.
    fn localize(&mut self, rng: &mut Rng8, target: f64, d: Design) {
        let m = self.m;
        let mut nodes = self.free.clone();
        let n = nodes.len();
        nodes.extend(self.fixed.iter().copied());
        for &(a, b) in &self.pairs {
            nodes.push(a);
            nodes.push(b);
        }
        let mut sources = std::collections::HashMap::<&str, Vec<usize>>::new();
        let mut positions = Vec::new();
        let mut perm: Vec<_> = (0..n).collect();
        let mut slack = vec![0.; m.jobs.len()];
        for i in 0..n {
            let s = nodes[i];
            if s.job != VACANT {
                slack[s.job] += s.speed(m);
            }
        }
        for (i, v) in slack.iter_mut().enumerate() {
            let (work, reserve) = m.requirement(i, d);
            *v = (*v - target * work * reserve).max(0.);
        }
        for (i, s) in nodes.iter().enumerate() {
            positions.push(((s.x + 1) as f32, s.chest() as f32));
            if s.job != VACANT && !(s.direct && s.job == m.cable) {
                sources.entry(&m.jobs[s.job].name).or_default().push(i);
            }
        }
        for (name, x, y) in &self.imports {
            sources.entry(name).or_default().push(positions.len());
            positions.push((*x as f32, *y as f32));
        }
        let dist =
            |(x, y): (f32, f32), (u, v): (f32, f32)| ((x - u) * (x - u) + (y - v) * (y - v)).sqrt();
        let mut graph = vec![Vec::<(usize, f32)>::new(); nodes.len()];
        for round in 0..9 {
            for v in &mut graph {
                v.clear();
            }
            for (i, s) in nodes.iter().enumerate() {
                if s.job == VACANT {
                    continue;
                }
                for (item, _, q) in &m.jobs[s.job].inputs {
                    if s.direct && item == CABLE {
                        continue;
                    }
                    let Some(src) = sources.get(item.as_str()) else {
                        continue;
                    };
                    let j = *src
                        .iter()
                        .min_by_key(|&&j| (dist(positions[i], positions[j]) * 10.) as i32)
                        .unwrap();
                    let wt = (q * s.speed(m)).min(12.) as f32;
                    graph[i].push((j, wt));
                    if j < n {
                        graph[j].push((i, wt));
                    }
                }
            }
            for _ in 0..n * 20 {
                let i = rng.gen_range(0..n);
                let j = rng.gen_range(0..n);
                let a = nodes[i].job;
                let b = nodes[j].job;
                if a == b {
                    continue;
                }
                let gain = nodes[perm[j]].bonus - nodes[perm[i]].bonus;
                if (a != VACANT && slack[a] + gain < -1e-6)
                    || (b != VACANT && slack[b] - gain < -1e-6) {
                    continue;
                }
                let delta = |a: usize, b: usize| {
                    graph[a]
                        .iter()
                        .filter(|e| e.0 != b)
                        .map(|&(k, w)| {
                            w * (dist(positions[b], positions[k])
                                - dist(positions[a], positions[k]))
                        })
                        .sum::<f32>()
                };
                if delta(i, j) + delta(j, i) <= (8 - round) as f32 * rng.gen::<f32>() * 1.4 {
                    if a != VACANT { slack[a] += gain; }
                    if b != VACANT { slack[b] -= gain; }
                    positions.swap(i, j);
                    perm.swap(i, j);
                }
            }
        }
        for (i, s) in self.free.iter_mut().enumerate() {
            let dest = nodes[perm[i]];
            s.x = dest.x;
            s.y = dest.y;
            s.side = dest.side;
            s.bonus = dest.bonus;
        }
    }

    fn assign(&mut self, d: Design, rng: &mut Rng8) -> Option<f64> {
        let m = self.m;
        let mut cap = vec![0.; m.jobs.len()];
        for &s in &self.fixed {
            let j = &m.jobs[s.job];
            cap[s.job] += j.base + self.bonus(s.x, s.y, if j.name == OIL { 5 } else { 3 });
        }
        let mut hi = f64::INFINITY;
        for (i, &c) in cap.iter().enumerate() {
            if c > 0. {
                hi = hi.min(c / m.jobs[i].work);
            }
        }
        // The material LP pools all copper cable. In the real geometry a
        // dedicated machine can serve only its neighbor. Charge each chain
        // against the slower end, and size red-circuit cable separately.
        let ratio = 3. / (2. * 1.24);
        let pairs: f64 = self
            .pairs
            .iter()
            .map(|&(a, b)| b.speed(m).min(a.speed(m) / ratio))
            .sum();
        hi = hi.min(pairs / m.jobs[m.green].work / d.margin);
        // Two copies draw from each depot. Leave room for the empty train
        // to clear the depot and its loaded successor to brake into the siding.
        hi = hi.min(if d.bands == 5 { 169. } else { 161. });
        if hi < self.ctx.min_spm {
            return None;
        }
        let mut jobs = m.dry.clone();
        jobs.retain(|&i| i != m.green);
        let mut best = None;
        let mut lo = 0.;
        for step in 0..10 {
            let target = if step == 0 { hi } else { (lo + hi) / 2. };
            let mut slots = self.free.clone();
            slots.shuffle(rng);
            jobs.shuffle(rng);
            jobs.sort_by_key(|&i| {
                let j = &m.jobs[i];
                if i == m.lab || j.name.ends_with("-science-pack") {
                    0
                } else if !j.prod {
                    1
                } else {
                    2
                }
            });
            let mut left = slots.len();
            let mut ok = true;
            for &i in &jobs {
                let j = &m.jobs[i];
                let (work, reserve) = m.requirement(i, d);
                let mut need = target * work * reserve;
                // Avoid relying on a mixed inventory arm doing a full stack
                // on every swing, especially for brick/steel/circuit batches.
                let ips: f64 = j.inputs.iter().map(|p| p.2).sum();
                let mut count = (need * ips / 13.5).ceil() as i32;
                while need > 1e-7 || count > 0 {
                    if left == 0 {
                        ok = false;
                        break;
                    }
                    let mut pick = 0;
                    let mut score = f64::INFINITY;
                    let mut speeds = 0;
                    for (k, s) in slots[..left].iter().enumerate() {
                        let extra = if j.prod {
                            0
                        } else {
                            (((need - j.base - s.bonus) / 0.3).ceil().max(0.) as usize).min(j.slots)
                        };
                        let v = j.base + s.bonus + extra as f64 * 0.3;
                        let mut loss = if v >= need {
                            v - need + 0.06 * extra as f64
                        } else {
                            6. + need.min(4.) - v
                        };
                        // Leave a close fit for the final two machines. A surplus
                        // science line can otherwise monopolize shared supplies
                        // until its output buffer fills, minutes after startup.
                        if i == m.lab || j.name.ends_with("-science-pack") {
                            if v < need && need - v <= 2.4 {
                                for t in &slots[..left] {
                                    let excess = v + j.base + t.bonus - need;
                                    if excess >= 0. {
                                        loss = loss.min(3. + excess);
                                    }
                                }
                            }
                        }
                        if loss < score {
                            pick = k;
                            score = loss;
                            speeds = extra;
                        }
                    }
                    left -= 1;
                    slots.swap(left, pick);
                    let s = &mut slots[left];
                    s.job = i;
                    s.speeds = speeds;
                    need -= s.speed(m);
                    count -= 1;
                }
                if !ok {
                    break;
                }
            }
            if ok {
                lo = target;
                best = Some(slots);
                if step == 0 {
                    break;
                }
            } else {
                hi = target;
            }
        }
        self.free = best?;
        if lo < self.ctx.min_spm || lo > self.ports as f64 * 4.9 {
            return None;
        }
        Some(lo)
    }

    fn wire(
        &mut self,
        s: Socket,
        rate: f64,
        requests: &mut std::collections::BTreeMap<(i32, i32), Vec<(String, u32)>>,
    ) -> Option<()> {
        let j = &self.m.jobs[s.job];
        let dir = if s.side > 0 { SOUTH } else { NORTH };
        let outx = s.x + if s.side > 0 { 0 } else { 2 };
        if s.job != self.m.lab && !(s.direct && s.job == self.m.cable) && j.name != "sulfuric-acid"
        {
            self.put(ARM, outx, s.arm(), (dir + 8) % 16)?;
            let id = self.put(OUT, outx, s.chest(), NORTH)?;
            self.layout.logistics_mut(id).bar = Some(1);
        }
        if !j.inputs.is_empty() {
            let x = s.x + 1;
            let arm = self.put(ARM, x, s.arm(), dir)?;
            if j.proto == "electric-furnace" {
                self.layout.logistics_mut(arm).filters.push("stone".into());
            }
            let req = requests.entry((x, s.chest())).or_default();
            for (item, batch, q) in &j.inputs {
                if s.direct && item == CABLE {
                    continue;
                }
                let amount = if s.job == self.m.lab {
                    4
                } else {
                    let seconds = if matches!(item.as_str(), "stone" | "stone-brick" | "steel-plate" | "stone-wall" | "electric-furnace" | "piercing-rounds-magazine") { 19. } else { 12. };
                    (rate * q * seconds).max(batch * 2.).max(6.).ceil() as u32
                };
                if let Some(t) = req.iter_mut().find(|t| t.0 == *item) {
                    t.1 += amount;
                } else {
                    req.push((item.clone(), amount));
                }
            }
        }
        Some(())
    }

    fn finish(mut self, target: f64) -> Option<Layout> {
        let mut work = vec![0.; self.m.jobs.len()];
        let mut machines = Vec::new();
        for &s in &self.fixed {
            if !matches!(
                self.m.jobs[s.job].name.as_str(),
                OIL | HEAVY | LIGHT | "lubricant"
            ) {
                machines.push(s);
            }
        }
        for i in 0..self.pairs.len() {
            let (a, c) = self.pairs[i];
            let dir = if a.x < c.x { WEST } else { EAST };
            for dy in 0..2 {
                self.put(ARM, a.x.min(c.x) + 3, a.y + dy, dir)?;
            }
            machines.extend([a, c]);
        }
        let start = machines.len();
        machines.extend(self.free.iter().copied().filter(|s| s.job != VACANT));
        for (i, s) in machines.iter_mut().enumerate() {
            if i >= start || s.direct {
                self.machine(*s, NORTH)?;
            }
            s.bonus = self.bonus(s.x, s.y, 3);
            work[s.job] += s.speed(self.m);
        }
        let mut req = std::collections::BTreeMap::new();
        for s in machines {
            let j = &self.m.jobs[s.job];
            let rate = s.speed(self.m) * (target * j.work / work[s.job]).min(1.);
            self.wire(s, rate, &mut req)?;
        }
        for ((x, y), items) in req {
            let id = self.put(REQ, x, y, NORTH)?;
            self.layout.logistics_mut(id).requests = items;
        }
        stamp_recipe_fluids(&mut self.layout, self.ctx.protos, self.ctx.recipes);
        Some(self.layout)
    }
}

type Elite = ([f64; 3], SynthCandidate);
fn retain(front: &mut Vec<Elite>, new: Elite) {
    if front
        .iter()
        .any(|(v, _)| *v == new.0 || dominates_3d(*v, new.0))
    {
        return;
    }
    front.retain(|(v, _)| !dominates_3d(new.0, *v));
    front.push(new);
}

fn search(ctx: &SynthContext, m: &Model, t: Instant, seed: u64) -> Vec<Elite> {
    let mut rng = Rng8::seed_from_u64(seed);
    let mut front = Vec::new();
    let mut attempts = 0;
    // A verification already in progress cannot be interrupted. Reserve tail
    // time for descheduled workers, their last LP solves and the archive merge.
    let cutoff = (ctx.budget_secs * 0.94 - 0.05).max(0.);
    while t.elapsed().as_secs_f64() < cutoff {
        let bands = if rng.gen_bool(0.8) { 4 } else { 5 };
        let speed = [1., 1., 1., 1., 0.97, 0.92][rng.gen_range(0..6)];
        let refs = 6;
        let heavy = (refs + 2) / 3;
        let light = refs;
        let w = [74,74,72,72,76][rng.gen_range(0..5)];
        let d = Design {
            w: w + (w % 2),
            bands,
            refs,
            heavy,
            light,
            train: if bands == 5 { 0 } else { 1 },
            slim: rng.gen_range(0..=bands),
            apron: rng.gen_bool(0.5),
            direct: bands+1,
            speed,
            fill: rng.gen_range(0.96..=1.),
            phase: rng.gen_range(0..=2),
            margin: rng.gen_range(1.05..=1.10),
        };
        let mut b = Board::new(ctx, m, d);
        attempts += 1;
        if b.refinery(d).is_none() {
            continue;
        }
        if b.lattice(d, &mut rng).is_none() {
            continue;
        }
        let Some(target) = b.assign(d, &mut rng) else {
            continue;
        };
        b.localize(&mut rng, target, d);
        let Some(layout) = b.finish(target) else {
            continue;
        };
        let label = format!(
            "{}{}{}-{}x{}-s{}-{}-{}",
            d.train, if d.apron { "a" } else { "b" },
            d.slim,
            d.w,
            layout.height,
            (d.speed * 100.) as i32,
            seed.wrapping_sub(ctx.seed),
            attempts
        );
        if t.elapsed().as_secs_f64() >= cutoff {
            break;
        }
        let g = verify_and_evaluate_factory(
            &label,
            &layout,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            ctx.min_spm,
        );

        if !g.valid || g.bot_charging_utilization > 0.75 || g.effective_spm > target * 1.01 {
            continue;
        }
        retain(
            &mut front,
            (
                [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms],
                SynthCandidate { label, layout },
            ),
        );
    }
    front
}

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "astra_xhigh"
    }
    fn approach(&self) -> &'static str {
        "Twin bypass yards, unit-flow sizing, folded oil, direct circuits and shared-request placement"
    }
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start = Instant::now();
        let model = Model::new(ctx);
        let mut front = Vec::new();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..5)
                .map(|i| {
                    let m = &model;
                    scope.spawn(move || search(ctx, m, start, ctx.seed.wrapping_add(i)))
                })
                .collect();
            for worker in workers {
                for elite in worker.join().unwrap() {
                    retain(&mut front, elite);
                }
            }
        });
        front.sort_by(|a, b| b.0[0].total_cmp(&a.0[0]));
        front.into_iter().map(|(_, c)| c).collect()
    }
}
