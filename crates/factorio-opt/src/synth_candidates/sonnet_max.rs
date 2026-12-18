//! Phase 2 Bake-off B Track 1 synthesizer slot for `sonnet_max` (claude-code/claude-sonnet-5-5:max).

use std::collections::HashMap;
use std::time::Instant;

use factorio_eval::beacon::{
    machine_physics, lab_rates, BeaconPhysics, MachineSpec, ModuleEffect, ModuleLoadout,
    MODULE_EFFICIENCY_2, MODULE_PRODUCTIVITY_2, MODULE_SPEED_2,
};
use factorio_eval::flow::ObjectiveSpec;
use factorio_eval::{
    evaluate_analytical, nauvis_benchmark_supplies, AnalyticalInput, LabSetup, LogisticsInput,
    MachineAssignment,
};
use factorio_layout::geometry::NORTH;
use factorio_layout::proto::ModuleId;
use factorio_layout::{EntitySpec, Layout};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, default_machine_for_category, pareto_indices_3d,
    verify_and_evaluate_factory, FactoryGrade, FreeFormSynthesizer, SynthCandidate, SynthContext,
    PRODUCED_SCIENCE_PACKS,
};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sonnet_max"
    }

    fn approach(&self) -> &'static str {
        "LP-sized machine fleets packed into beacon-sandwiched row strips (mutable W/H, corridor, beacon-mode, module mixes), routed by ProductionRouter, evolved by a parallel 3D-Pareto archive search"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        search(ctx)
    }
}

// ---------------------------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------------------------

/// Which two modules go in each beacon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BeaconMods {
    SpeedSpeed,
    SpeedEff,
    EffEff,
}

/// What non-productivity-eligible machines carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NpMods {
    Speed,
    Eff,
    Empty,
}

/// Beacon strip topology around machine rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BeaconMode {
    /// No beacons.
    None,
    /// Beacon strip above and below every machine row (n ~ 8 for continuous strips).
    Sandwich,
    /// Machine rows paired around one shared beacon strip (n ~ 4).
    Pair,
}

#[derive(Clone, Debug)]
struct Params {
    spm: f64,
    /// Horizontal gap between machines in a row.
    cv: i32,
    /// Vertical gap between a solid machine row and its adjacent strip.
    ch: i32,
    /// Vertical gap around fluid rows (pipe corridors).
    fg: i32,
    margin: i32,
    bmode: BeaconMode,
    bmods: BeaconMods,
    np: NpMods,
    /// Target inner width in tiles (rows wrap at this width).
    width: i32,
    seed: u64,
    /// Fleet oversizing factor.
    slack: f64,
    /// Beacon pitch along a strip (3 = contiguous).
    bpitch: i32,
    /// Assumed beacons-per-machine for sizing.
    n_assume: usize,
    shuffle: f64,
    /// Fill the horizontal gaps between machines with beacons (forces cv = 3).
    col: bool,
    /// Leave a beacon-sized hole every `hole` beacons in strips (substation sites); 0 = none.
    hole: i32,
}

// ---------------------------------------------------------------------------------------------
// Recipe plan
// ---------------------------------------------------------------------------------------------

/// All 35 recipes the factory instantiates, in rough production-flow order (used for locality).
const FLOW_ORDER: &[&str] = &[
    "heavy-oil-cracking",
    "light-oil-cracking",
    "lubricant",
    "sulfur",
    "sulfuric-acid",
    "plastic-bar",
    "battery",
    "electric-engine-unit",
    "engine-unit",
    "pipe",
    "iron-gear-wheel",
    "iron-stick",
    "flying-robot-frame",
    "low-density-structure",
    "processing-unit",
    "advanced-circuit",
    "electronic-circuit",
    "copper-cable",
    "stone-brick",
    "electric-furnace",
    "productivity-module",
    "rail",
    "firearm-magazine",
    "piercing-rounds-magazine",
    "grenade",
    "stone-wall",
    "transport-belt",
    "inserter",
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
];
const REFINERY_RECIPE: &str = "advanced-oil-processing";

struct Env<'a> {
    ctx: &'a SynthContext<'a>,
    prod2: ModuleId,
    speed2: ModuleId,
    eff2: ModuleId,
    beacon_phys: BeaconPhysics,
}

impl<'a> Env<'a> {
    fn new(ctx: &'a SynthContext<'a>) -> Self {
        let beacon_phys = if let Some(b) = ctx.catalog.entity("beacon") {
            let mut phys = BeaconPhysics::default();
            if let Some(eff) = b.distribution_effectivity {
                phys.distribution_effectivity = eff;
            }
            if !b.profile.is_empty() {
                phys.profile = Some(b.profile.clone());
            }
            phys
        } else {
            BeaconPhysics::default()
        };
        Env {
            ctx,
            prod2: ctx.protos.module_id("productivity-module-2").unwrap(),
            speed2: ctx.protos.module_id("speed-module-2").unwrap(),
            eff2: ctx.protos.module_id("efficiency-module-2").unwrap(),
            beacon_phys,
        }
    }

    fn machine_name(&self, recipe: &str) -> &'static str {
        let cat = self.ctx.catalog.recipes[recipe]
            .category
            .as_deref()
            .unwrap_or("crafting");
        default_machine_for_category(cat)
    }

    fn slots(&self, machine: &str) -> usize {
        self.ctx
            .catalog
            .entity(machine)
            .and_then(|e| e.module_slots)
            .unwrap_or(0) as usize
    }

    fn prod_eligible(&self, recipe: &str) -> bool {
        self.ctx.catalog.recipes[recipe].allow_productivity
    }

    /// Module ids carried by a machine running `recipe`.
    fn machine_mods(&self, recipe: &str, np: NpMods) -> Vec<ModuleId> {
        let m = self.machine_name(recipe);
        let slots = self.slots(m);
        if self.prod_eligible(recipe) {
            vec![self.prod2; slots]
        } else {
            match np {
                NpMods::Speed => vec![self.speed2; slots],
                NpMods::Eff => vec![self.eff2; slots],
                NpMods::Empty => vec![],
            }
        }
    }

    fn beacon_mods(&self, b: BeaconMods) -> Vec<ModuleId> {
        match b {
            BeaconMods::SpeedSpeed => vec![self.speed2; 2],
            BeaconMods::SpeedEff => vec![self.speed2, self.eff2],
            BeaconMods::EffEff => vec![self.eff2; 2],
        }
    }

    fn effect_of(&self, id: ModuleId) -> ModuleEffect {
        if id == self.prod2 {
            MODULE_PRODUCTIVITY_2
        } else if id == self.speed2 {
            MODULE_SPEED_2
        } else {
            MODULE_EFFICIENCY_2
        }
    }

    fn loadout(&self, mods: &[ModuleId], bmods: BeaconMods, n: usize) -> ModuleLoadout {
        ModuleLoadout {
            machine_modules: mods.iter().map(|&m| self.effect_of(m)).collect(),
            beacon_modules: if n > 0 {
                self.beacon_mods(bmods).iter().map(|&m| self.effect_of(m)).collect()
            } else {
                Vec::new()
            },
            beacons_per_machine: n,
            machines_per_beacon: 1,
        }
    }

    fn spec_of(&self, machine: &str) -> MachineSpec {
        if let Some(e) = self.ctx.catalog.entity(machine) {
            MachineSpec {
                base_crafting_speed: e.crafting_speed.unwrap_or(1.0),
                base_energy_watts: e.energy_usage_kw.unwrap_or(0.0) * 1000.0,
                idle_drain_watts: e.drain_kw.unwrap_or(0.0) * 1000.0,
                module_slots: e.module_slots.unwrap_or(0) as usize,
            }
        } else {
            MachineSpec::ASSEMBLING_MACHINE_3
        }
    }
}

/// Fleet plan: per recipe machine count plus lab count.
struct Fleet {
    counts: Vec<(&'static str, usize)>,
    labs: usize,
}

fn all_recipes() -> Vec<&'static str> {
    let mut v = vec![REFINERY_RECIPE];
    v.extend_from_slice(FLOW_ORDER);
    v
}

/// Size the fleet for `p.spm` using the exact LP with huge fleets (recover crafts/s per recipe).
fn size_fleet(env: &Env, p: &Params, n_by: &HashMap<String, usize>) -> Option<Fleet> {
    let ctx = env.ctx;
    let recipes = all_recipes();
    let mut assignments = Vec::new();
    let mut per_machine_cps = Vec::new();
    for &r in &recipes {
        let rid = ctx.recipes.id(r)? as usize;
        let mname = env.machine_name(r);
        let mods = env.machine_mods(r, p.np);
        let n = n_by.get(r).copied().unwrap_or(p.n_assume);
        let loadout = env.loadout(&mods, p.bmods, n);
        let spec = env.spec_of(mname);
        let phys = machine_physics(spec, &loadout, &env.beacon_phys, env.prod_eligible(r));
        let e = ctx.recipes.get(rid as u32)?.energy_seconds;
        per_machine_cps.push(phys.effective_crafting_speed / e);
        assignments.push(MachineAssignment {
            recipe_index: rid,
            machine_count: 1.0e6,
            machine: spec,
            loadout,
        });
    }
    let lab_mods = vec![env.prod2; 2];
    let lab_loadout = env.loadout(&lab_mods, p.bmods, n_by.get("lab").copied().unwrap_or(p.n_assume));
    let lr = lab_rates(60.0, 1.0, &lab_loadout, &env.beacon_phys, 1.0, 2.5);
    let lab_count = p.spm / lr.packs_per_minute_per_type;
    let input = AnalyticalInput {
        network: ctx.recipes.recipes.clone(),
        machines: assignments,
        lab: LabSetup {
            count: lab_count,
            loadout: lab_loadout,
        },
        beacon: env.beacon_phys.clone(),
        supplies: nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
        transport_caps: Vec::new(),
        objective: ObjectiveSpec {
            produced_items: PRODUCED_SCIENCE_PACKS.iter().map(|s| s.to_string()).collect(),
            imported_items: vec!["space-science-pack".to_string()],
        },
        unit_time_seconds: 60.0,
        packs_per_unit_per_type: 1.0,
        logistics: LogisticsInput::default(),
        ups_weights: None,
        footprint_tiles: 1.0,
    };
    let res = evaluate_analytical(&input).ok()?;
    let mut rate: HashMap<&str, f64> = HashMap::new();
    for g in &res.flow.groups {
        *rate.entry(g.recipe.as_str()).or_insert(0.0) += g.rate_crafts_per_s;
    }
    let mut counts = Vec::new();
    for (i, &r) in recipes.iter().enumerate() {
        let need = rate.get(r).copied().unwrap_or(0.0);
        let cnt = ((need / per_machine_cps[i]) * p.slack - 1e-9).ceil().max(1.0) as usize;
        counts.push((r, cnt));
    }
    let labs = ((lab_count * p.slack) - 1e-9).ceil().max(1.0) as usize;
    Some(Fleet { counts, labs })
}

// ---------------------------------------------------------------------------------------------
// Placement
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Item {
    name: &'static str, // recipe name, "lab" for labs
}

fn build_layout(env: &Env, p: &Params, fleet: &Fleet) -> Option<Layout> {
    let ctx = env.ctx;
    let protos = ctx.protos;
    let mut rng = StdRng::seed_from_u64(p.seed);

    // Fluid-touching 3x3 machines (chem plants + fluid assemblers) cluster in their own rows at the
    // top (near the water/crude boundary); refineries get 5-tall rows above them.
    let is_fluid = |r: &str| !crate::synth::recipe_fluid_bindings(r).is_empty();
    let mut fluid_small: Vec<Item> = Vec::new();
    let mut solid_small: Vec<Item> = Vec::new();
    let mut refs: Vec<Item> = Vec::new();
    for &(r, c) in &fleet.counts {
        for _ in 0..c {
            if r == REFINERY_RECIPE {
                refs.push(Item { name: r });
            } else if is_fluid(r) {
                fluid_small.push(Item { name: r });
            } else {
                solid_small.push(Item { name: r });
            }
        }
    }
    for _ in 0..fleet.labs {
        solid_small.push(Item { name: "lab" });
    }
    let jiggle = |v: &mut Vec<Item>, rng: &mut StdRng| {
        let n = v.len();
        for i in 0..n.saturating_sub(1) {
            if rng.gen::<f64>() < p.shuffle {
                let j = (i + 1 + rng.gen_range(0..4)).min(n - 1);
                v.swap(i, j);
            }
        }
    };
    jiggle(&mut fluid_small, &mut rng);
    jiggle(&mut solid_small, &mut rng);

    let cv = if p.col && p.bmode != BeaconMode::None { 3 } else { p.cv };
    let pitch3 = 3 + cv;
    let pitch5 = 5 + cv;
    // Pick the row width from the estimated total area so the stamp lands near the requested
    // aspect ratio (`p.width` doubles as a log-aspect knob: 60 = square).
    let n_small = (fluid_small.len() + solid_small.len()) as f64;
    let per_strip = match p.bmode {
        BeaconMode::None => 3.0 + p.ch as f64,
        BeaconMode::Sandwich => 6.0 + 2.0 * p.ch as f64,
        BeaconMode::Pair => 4.5 + 1.5 * p.ch as f64,
    };
    let est_area = n_small * pitch3 as f64 * per_strip + refs.len() as f64 * 30.0;
    let aspect = (p.width as f64 / 60.0).clamp(0.3, 3.0);
    let target_w = ((est_area * aspect).sqrt() as i32).max(pitch5 + 2);
    let cols3 = ((target_w + cv) / pitch3).max(1) as usize;
    let cols5 = ((target_w + cv) / pitch5).max(1) as usize;

    // Row plan: (is_refinery_row, is_fluid_row, items).
    let mut rows: Vec<(bool, bool, Vec<Item>)> = Vec::new();
    for ch in refs.chunks(cols5) {
        rows.push((true, true, ch.to_vec()));
    }
    for ch in fluid_small.chunks(cols3) {
        rows.push((false, true, ch.to_vec()));
    }
    for ch in solid_small.chunks(cols3) {
        rows.push((false, false, ch.to_vec()));
    }

    #[derive(Clone, Copy)]
    enum Strip {
        Machines(usize),
        Beacons,
    }
    // (kind, height, gap-to-neighbour requirement)
    let rh = |k: usize| if rows[k].0 { 5 } else { 3 };
    let gap_of = |s: &Strip| -> i32 {
        match s {
            Strip::Machines(k) if rows[*k].1 => p.fg,
            _ => p.ch,
        }
    };
    let mut strips: Vec<(Strip, i32)> = Vec::new();
    match p.bmode {
        BeaconMode::None => {
            for i in 0..rows.len() {
                strips.push((Strip::Machines(i), rh(i)));
            }
        }
        BeaconMode::Sandwich => {
            strips.push((Strip::Beacons, 3));
            for i in 0..rows.len() {
                strips.push((Strip::Machines(i), rh(i)));
                strips.push((Strip::Beacons, 3));
            }
        }
        BeaconMode::Pair => {
            // Fluid rows stay unpaired-on-top: pair rows only within the same class.
            let mut i = 0;
            while i < rows.len() {
                strips.push((Strip::Machines(i), rh(i)));
                if i + 1 < rows.len() && rows[i].1 == rows[i + 1].1 {
                    strips.push((Strip::Beacons, 3));
                    strips.push((Strip::Machines(i + 1), rh(i + 1)));
                    i += 2;
                } else {
                    strips.push((Strip::Beacons, 3));
                    i += 1;
                }
            }
        }
    }
    let gaps: Vec<i32> = (0..strips.len().saturating_sub(1))
        .map(|k| gap_of(&strips[k].0).max(gap_of(&strips[k + 1].0)))
        .collect();

    // Inner width actually used by machine rows.
    let row_w = |isr: bool, cnt: usize| -> i32 {
        let (s, pt) = if isr { (5, pitch5) } else { (3, pitch3) };
        if cnt == 0 {
            0
        } else {
            (cnt as i32 - 1) * pt + s
        }
    };
    let inner_w = rows
        .iter()
        .map(|(isr, _, v)| row_w(*isr, v.len()))
        .max()
        .unwrap_or(0)
        .max(3);

    let total_h: i32 = strips.iter().map(|s| s.1).sum::<i32>()
        + gaps.iter().sum::<i32>()
        + 2 * p.margin;
    let total_w = inner_w + 2 * p.margin;
    let mut layout = Layout::new(total_w, total_h);

    let mut y = p.margin;
    for (si, (strip, h)) in strips.iter().enumerate() {
        match strip {
            Strip::Machines(ri) => {
                let (isr, _, items) = &rows[*ri];
                let pt = if *isr { pitch5 } else { pitch3 };
                for (k, it) in items.iter().enumerate() {
                    let x = p.margin + k as i32 * pt;
                    let (pid, rid, mods) = if it.name == "lab" {
                        (protos.id("lab")?, None, vec![env.prod2; 2])
                    } else {
                        let mname = env.machine_name(it.name);
                        (
                            protos.id(mname)?,
                            Some(ctx.recipes.id(it.name)?),
                            env.machine_mods(it.name, p.np),
                        )
                    };
                    let mut spec = EntitySpec::new(pid, x, y, NORTH).with_modules(&mods);
                    if let Some(r) = rid {
                        spec = spec.with_recipe(r);
                    }
                    layout.insert(protos, spec).ok()?;
                    if p.col && !*isr && p.bmode != BeaconMode::None && k + 1 < items.len() {
                        let bid = protos.id("beacon")?;
                        let bm = env.beacon_mods(p.bmods);
                        layout
                            .insert(protos, EntitySpec::new(bid, x + 3, y, NORTH).with_modules(&bm))
                            .ok()?;
                    }
                }
            }
            Strip::Beacons => {
                let bid = protos.id("beacon")?;
                let bm = env.beacon_mods(p.bmods);
                let mut x = p.margin;
                let mut idx = 0;
                while x + 3 <= p.margin + inner_w {
                    let hole = p.hole > 0 && idx % p.hole == p.hole - 1;
                    if !hole {
                        layout
                            .insert(protos, EntitySpec::new(bid, x, y, NORTH).with_modules(&bm))
                            .ok()?;
                    }
                    idx += 1;
                    x += p.bpitch;
                }
            }
        }
        y += h + gaps.get(si).copied().unwrap_or(0);
    }
    Some(layout)
}

// ---------------------------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------------------------

struct Evaluated {
    grade: FactoryGrade,
    layout: Layout,
    params: Params,
}

/// Evaluate, widening the fluid corridors and retrying when a fluid net could not be routed.
fn evaluate(env: &Env, p0: &Params, time_left: f64) -> Result<Evaluated, String> {
    let mut p = p0.clone();
    let t = Instant::now();
    let mut last = evaluate_once(env, &p);
    for _ in 0..2 {
        // A retry costs about as much as the first attempt; only take it if it fits.
        if t.elapsed().as_secs_f64() * 1.3 > time_left - t.elapsed().as_secs_f64() {
            break;
        }
        match &last {
            Err(e) if e.contains("unconnected_fluids") && p.fg < 9 => {
                p.fg += 2;
                last = evaluate_once(env, &p);
            }
            _ => break,
        }
    }
    last
}

fn evaluate_once(env: &Env, p0: &Params) -> Result<Evaluated, String> {
    let ctx = env.ctx;
    let mut p = p0.clone();
    let mut base;
    let mut spm_lp = 0.0;
    let mut found = false;
    // Calibrate: measure the beacons that really reach each recipe's machines, then re-size.
    let mut n_by: HashMap<String, usize> = HashMap::new();
    for it in 0..6 {
        let fleet = size_fleet(env, &p, &n_by).ok_or("size_fail")?;
        base = build_layout(env, &p, &fleet).ok_or("layout_fail")?;
        let (n_meas, spm) = measure(env, &base).ok_or("lp_fail")?;
        spm_lp = spm;
        if spm >= p0.spm * 0.99 && spm <= p0.spm * 1.3 + 3.0 {
            found = true;
            break;
        }
        if n_meas != n_by && it < 3 {
            n_by = n_meas;
        } else {
            p.spm *= (p0.spm / spm.max(1.0)).clamp(0.5, 2.0) * 1.01;
        }
    }
    if !found {
        return Err(format!("calib_fail:{spm_lp:.1}"));
    }
    let fleet = size_fleet(env, &p, &n_by).ok_or("size_fail")?;
    let base = build_layout(env, &p, &fleet).ok_or("layout_fail")?;
    let p = &p;
    let allowed = AllowedModes {
        direct_insertion: true,
        belts: true,
        bots: false,
    };
    let (prob, spm) = build_routing_problem_for_layout(&base, ctx.catalog, ctx.protos, ctx.recipes, allowed)
        .ok_or("lp_fail")?;
    if spm < ctx.min_spm {
        return Err(format!("lp_spm_low:{spm:.1}"));
    }
    let routed = crate::ProductionRouter.route(&prob).layout;
    let grade = verify_and_evaluate_factory(
        &format!("sm_{:.0}spm", spm),
        &routed,
        ctx.catalog,
        ctx.protos,
        ctx.recipes,
        ctx.min_spm,
    );
    if !grade.valid {
        return Err(format!("invalid:{}", grade.violations.join(",")));
    }
    Ok(Evaluated {
        grade,
        layout: routed,
        params: p.clone(),
    })
}

/// Per-recipe mean beacon count (exact incremental report) and the unrouted LP SPM.
fn measure(env: &Env, base: &Layout) -> Option<(HashMap<String, usize>, f64)> {
    let ctx = env.ctx;
    let mut inc = factorio_layout::IncrementalLayout::from_layout(ctx.protos.clone(), base.clone()).ok()?;
    let rep = inc.report();
    let lab_pid = ctx.protos.id("lab")?;
    let mut acc: HashMap<String, (f64, f64)> = HashMap::new();
    for id in base.ids() {
        let key = if base.proto(id) == lab_pid {
            "lab".to_string()
        } else if let Some(r) = base.recipe(id) {
            ctx.recipes.name(r)?.to_string()
        } else {
            continue;
        };
        let e = acc.entry(key).or_insert((0.0, 0.0));
        e.0 += rep.beacon_count.get(id as usize).copied().unwrap_or(0) as f64;
        e.1 += 1.0;
    }
    let (_, spm) = build_routing_problem_for_layout(
        base,
        ctx.catalog,
        ctx.protos,
        ctx.recipes,
        AllowedModes::default(),
    )?;
    Some((acc.into_iter().map(|(k, (s, c))| (k, (s / c).floor() as usize)).collect(), spm))
}

fn obj(g: &FactoryGrade) -> [f64; 3] {
    [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms]
}

fn default_params() -> Params {
    Params {
        spm: 40.0,
        cv: 2,
        ch: 2,
        fg: 2,
        margin: 2,
        bmode: BeaconMode::Sandwich,
        bmods: BeaconMods::SpeedSpeed,
        np: NpMods::Speed,
        width: 60,
        seed: 1,
        slack: 1.0,
        bpitch: 3,
        n_assume: 6,
        shuffle: 0.0,
        col: false,
        hole: 0,
    }
}

/// Hand-picked anchors for the corners of the front (everything else comes from the search).
fn anchor_params(k: usize) -> Params {
    let mut p = default_params();
    p.seed = k as u64 + 11;
    match k % 9 {
        // Dense: speed-beaconed sandwich, tight corridors.
        0 => p.spm = 100.0,
        // Efficient: unbeaconed with efficiency modules in non-prod machines, wide corridors.
        1 => {
            p.spm = 60.0;
            p.bmode = BeaconMode::None;
            p.np = NpMods::Eff;
            p.ch = 5;
            p.fg = 6;
            p.cv = 3;
            p.n_assume = 0;
        }
        // Dense and fast at scale.
        2 => p.spm = 250.0,
        // Beacon columns between machines + shared strips: very few machines per SPM.
        3 => {
            p.spm = 150.0;
            p.bmode = BeaconMode::Pair;
            p.col = true;
            p.ch = 2;
        }
        4 => {
            p.spm = 150.0;
            p.bmode = BeaconMode::Sandwich;
            p.col = true;
            p.ch = 2;
        }
        // Compromise: speed+efficiency beacons.
        5 => {
            p.spm = 90.0;
            p.bmods = BeaconMods::SpeedEff;
            p.ch = 1;
        }
        6 => {
            p.spm = 180.0;
            p.bmode = BeaconMode::Pair;
            p.fg = 4;
        }
        7 => {
            p.spm = 40.0;
            p.ch = 1;
        }
        _ => {
            p.spm = 200.0;
            p.col = true;
            p.bmode = BeaconMode::Pair;
            p.ch = 2;
        }
    }
    p
}

fn random_params(rng: &mut StdRng) -> Params {
    let bmode = match rng.gen_range(0..10) {
        0 => BeaconMode::None,
        1..=5 => BeaconMode::Sandwich,
        _ => BeaconMode::Pair,
    };
    let spm = (30.0f64.ln() + rng.gen::<f64>() * (450.0f64.ln() - 30.0f64.ln())).exp();
    Params {
        spm,
        cv: rng.gen_range(0..=3),
        ch: if bmode == BeaconMode::None { rng.gen_range(2..=4) } else { rng.gen_range(1..=3) },
        fg: rng.gen_range(2..=4),
        margin: rng.gen_range(1..=3),
        bmode,
        bmods: match rng.gen_range(0..4) {
            0 => BeaconMods::SpeedEff,
            1 => BeaconMods::EffEff,
            _ => BeaconMods::SpeedSpeed,
        },
        np: match rng.gen_range(0..4) {
            0 => NpMods::Eff,
            1 => NpMods::Empty,
            _ => NpMods::Speed,
        },
        width: rng.gen_range(35..=120),
        seed: rng.gen(),
        slack: 1.0 + rng.gen::<f64>() * 0.15,
        bpitch: rng.gen_range(3..=6),
        n_assume: rng.gen_range(0..=8),
        shuffle: if rng.gen_bool(0.5) { 0.0 } else { rng.gen::<f64>() * 0.4 },
        col: bmode != BeaconMode::None && rng.gen_bool(0.4),
        hole: if rng.gen_bool(0.5) { 0 } else { rng.gen_range(3..=7) },
    }
}

fn mutate(p: &Params, rng: &mut StdRng) -> Params {
    let mut q = p.clone();
    for _ in 0..rng.gen_range(1..=3) {
        match rng.gen_range(0..16) {
            0 => q.spm = (q.spm * (0.7 + rng.gen::<f64>() * 0.6)).clamp(30.0, 600.0),
            1 => q.cv = (q.cv + rng.gen_range(-1..=1)).clamp(0, 4),
            2 => q.ch = (q.ch + rng.gen_range(-1..=1)).clamp(1, 4),
            3 => q.fg = (q.fg + rng.gen_range(-1..=1)).clamp(2, 5),
            14 => q.margin = (q.margin + rng.gen_range(-1..=1)).clamp(1, 4),
            4 => q.width = ((q.width as f64) * (0.8 + rng.gen::<f64>() * 0.4)) as i32,
            5 => q.seed = rng.gen(),
            6 => q.slack = (q.slack + (rng.gen::<f64>() - 0.5) * 0.1).clamp(1.0, 1.4),
            7 => q.n_assume = (q.n_assume as i32 + rng.gen_range(-2..=2)).clamp(0, 12) as usize,
            8 => q.shuffle = (q.shuffle + (rng.gen::<f64>() - 0.5) * 0.2).clamp(0.0, 0.6),
            9 => q.bmods = [BeaconMods::SpeedSpeed, BeaconMods::SpeedEff, BeaconMods::EffEff][rng.gen_range(0..3)],
            10 => q.np = [NpMods::Speed, NpMods::Eff, NpMods::Empty][rng.gen_range(0..3)],
            11 => q.bmode = [BeaconMode::None, BeaconMode::Sandwich, BeaconMode::Pair][rng.gen_range(0..3)],
            12 => q.col = !q.col && q.bmode != BeaconMode::None,
            13 => q.hole = if rng.gen_bool(0.3) { 0 } else { rng.gen_range(3..=7) },
            _ => q.bpitch = (q.bpitch + rng.gen_range(-1..=1)).clamp(3, 7),
        }
    }
    q.width = q.width.clamp(30, 180);
    q
}

/// Log-scaled reference used only to rank archive members for parent selection.
const REF: [f64; 3] = [30.0, 1000.0, 3000.0];

fn contribution_scores(front: &[[f64; 3]]) -> Vec<f64> {
    // Exclusive hypervolume contribution (normalized); cheap enough for small fronts.
    let all = crate::synth::normalized_hypervolume_3d(front, REF);
    (0..front.len())
        .map(|i| {
            let rest: Vec<[f64; 3]> = front
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != i)
                .map(|(_, p)| *p)
                .collect();
            all - crate::synth::normalized_hypervolume_3d(&rest, REF)
        })
        .collect()
}

fn search(ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
    use std::sync::Mutex;
    let t0 = Instant::now();
    let env = Env::new(ctx);
    let dbg = std::env::var("SONNET_DEBUG").is_ok();
    let deadline = ctx.budget_secs * 0.97;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).max(2);

    struct Shared {
        archive: Vec<Evaluated>,
        tried: usize,
        ok: usize,
        rng: StdRng,
    }
    let shared = Mutex::new(Shared {
        archive: Vec::new(),
        tried: 0,
        ok: 0,
        rng: StdRng::seed_from_u64(ctx.seed ^ 0x5eed_5011),
    });

    std::thread::scope(|sc| {
        for tid in 0..threads {
            let shared = &shared;
            let env = &env;
            sc.spawn(move || loop {
                let elapsed = t0.elapsed().as_secs_f64();
                if elapsed >= deadline {
                    break;
                }
                // Pick parameters under the lock.
                let mut p = {
                    let mut g = shared.lock().unwrap();
                    let g = &mut *g;
                    if g.tried < 9 {
                        anchor_params(g.tried)
                    } else if g.archive.len() < 3 || g.rng.gen_bool(0.2) {
                        random_params(&mut g.rng)
                    } else {
                        let pts: Vec<[f64; 3]> = g.archive.iter().map(|e| obj(&e.grade)).collect();
                        let sc = contribution_scores(&pts);
                        let total: f64 = sc.iter().sum::<f64>().max(1e-12);
                        let mut r = g.rng.gen::<f64>() * total;
                        let mut pick = 0;
                        for (j, v) in sc.iter().enumerate() {
                            r -= v;
                            if r <= 0.0 {
                                pick = j;
                                break;
                            }
                        }
                        let base = g.archive[pick].params.clone();
                        mutate(&base, &mut g.rng)
                    }
                };
                // Routing cost is ~quadratic in SPM (area x nets) and ~5x slower under full load:
                // keep every job inside the remaining wall-clock budget.
                // Retries (wider corridors) can double the cost, hence the 0.4 safety factor.
                let remaining = ctx.budget_secs * 0.95 - elapsed;
                let cap = (remaining * 0.3 / 1.5e-4).max(0.0).sqrt();
                if p.spm > cap {
                    p.spm = cap.max(30.0);
                } else if tid % 3 == 0 && elapsed < ctx.budget_secs * 0.3 {
                    // Early on, a third of the workers go for the biggest design that fits.
                    p.spm = p.spm.max(cap * 0.6);
                }
                if remaining < 2.0 {
                    break;
                }
                let t = Instant::now();
                let r = evaluate(env, &p, ctx.budget_secs * 0.95 - t0.elapsed().as_secs_f64());
                let dt = t.elapsed().as_secs_f64();
                let mut g = shared.lock().unwrap();
                g.tried += 1;
                match r {
                    Ok(e) => {
                        g.ok += 1;
                        if dbg {
                            eprintln!(
                                "[t{tid} {:.1}s] ok spm_t={:.0} dt={dt:.1}s {}x{} {:.2}/kT {:.0}/GW {:.0}/ms",
                                t0.elapsed().as_secs_f64(), p.spm, e.grade.width, e.grade.height,
                                e.grade.spm_per_1000_tiles, e.grade.spm_per_gw, e.grade.spm_per_inc_ms
                            );
                        }
                        g.archive.push(e);
                        let pts: Vec<[f64; 3]> = g.archive.iter().map(|e| obj(&e.grade)).collect();
                        let keep = pareto_indices_3d(&pts);
                        let mut keep_set = vec![false; g.archive.len()];
                        for i in keep {
                            keep_set[i] = true;
                        }
                        let mut i = 0;
                        g.archive.retain(|_| {
                            i += 1;
                            keep_set[i - 1]
                        });
                    }
                    Err(s) => {
                        if dbg {
                            eprintln!("[t{tid} {:.1}s] fail spm_t={:.0} dt={dt:.1}s {}", t0.elapsed().as_secs_f64(), p.spm, &s[..s.len().min(120)]);
                        }
                    }
                }
            });
        }
    });

    let g = shared.into_inner().unwrap();
    if dbg {
        let pts: Vec<[f64; 3]> = g.archive.iter().map(|e| obj(&e.grade)).collect();
        eprintln!(
            "done t={:.1}s tried={} ok={} pareto={} hv={:.4}",
            t0.elapsed().as_secs_f64(),
            g.tried,
            g.ok,
            g.archive.len(),
            crate::synth::normalized_hypervolume_3d(&pts, REF)
        );
    }
    if dbg {
        for e in &g.archive {
            let q = &e.params;
            eprintln!(
                "PARETO {:.2}/kT {:.0}/GW {:.0}/ms {}x{} | spm={:.0} cv={} ch={} fg={} mg={} {:?} {:?} {:?} col={} bp={} sh={:.2} w={} sl={:.2}",
                e.grade.spm_per_1000_tiles, e.grade.spm_per_gw, e.grade.spm_per_inc_ms, e.grade.width, e.grade.height,
                q.spm, q.cv, q.ch, q.fg, q.margin, q.bmode, q.bmods, q.np, q.col, q.bpitch, q.shuffle, q.width, q.slack
            );
        }
    }
    g.archive
        .into_iter()
        .map(|e| SynthCandidate {
            label: format!(
                "{}_{:?}_{:.0}spm",
                e.grade.label, e.params.bmode, e.grade.effective_spm
            ),
            layout: e.layout,
        })
        .collect()
}
