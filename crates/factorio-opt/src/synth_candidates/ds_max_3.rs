//! Free-form 3-objective 7-science factorio synthesizer for `ds_max_3`.
//!
//! Architecture: LP-driven machine sizing over several module/beacon profiles,
//! dense 6x6 (3x3 machines) and 8x8 (oil refineries) beacon-lattice packing with
//! roboport reserve cells, then production-router fluid/power/bot routing.

use factorio_eval::beacon::{
    BeaconPhysics, MachineSpec, ModuleLoadout, MODULE_EFFICIENCY_2,
    MODULE_PRODUCTIVITY_2, MODULE_SPEED_2,
};
use factorio_eval::{evaluate_analytical, AnalyticalInput, LabSetup, LogisticsInput, MachineAssignment};
use factorio_eval::flow::ObjectiveSpec;
use factorio_layout::geometry::{EAST, NORTH};
use factorio_layout::{EntitySpec, Layout, ProtoTable, Role};

use crate::production_router::ProductionRouter;
use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, default_machine_for_category, stamp_recipe_fluids,
    FreeFormSynthesizer, SynthCandidate, SynthContext,
};

const RECIPES: &[&str] = &[
    "advanced-oil-processing",
    "heavy-oil-cracking",
    "light-oil-cracking",
    "lubricant",
    "sulfur",
    "sulfuric-acid",
    "plastic-bar",
    "battery",
    "stone-brick",
    "copper-cable",
    "electronic-circuit",
    "advanced-circuit",
    "processing-unit",
    "iron-gear-wheel",
    "iron-stick",
    "pipe",
    "engine-unit",
    "electric-engine-unit",
    "flying-robot-frame",
    "low-density-structure",
    "transport-belt",
    "inserter",
    "firearm-magazine",
    "piercing-rounds-magazine",
    "grenade",
    "stone-wall",
    "rail",
    "electric-furnace",
    "productivity-module",
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
];

#[derive(Clone, Copy)]
enum ModMode {
    Speed,
    Efficiency,
    None,
}

#[derive(Clone, Copy)]
struct Profile {
    name: &'static str,
    nonprod: ModMode,
    beacon: ModMode,
    labs: usize,
    margin: f64,
}

const PROFILES: &[Profile] = &[
    Profile { name: "speed_s", nonprod: ModMode::Speed, beacon: ModMode::Speed, labs: 9, margin: 1.10 },
    Profile { name: "speed_m", nonprod: ModMode::Speed, beacon: ModMode::Speed, labs: 12, margin: 1.10 },
    Profile { name: "speed_l", nonprod: ModMode::Speed, beacon: ModMode::Speed, labs: 16, margin: 1.10 },
    Profile { name: "speed_xl", nonprod: ModMode::Speed, beacon: ModMode::Speed, labs: 22, margin: 1.10 },
    Profile { name: "eff_s", nonprod: ModMode::Efficiency, beacon: ModMode::Efficiency, labs: 12, margin: 1.10 },
    Profile { name: "eff_m", nonprod: ModMode::Efficiency, beacon: ModMode::Efficiency, labs: 18, margin: 1.10 },
    Profile { name: "eff_l", nonprod: ModMode::Efficiency, beacon: ModMode::Efficiency, labs: 26, margin: 1.10 },
    Profile { name: "mix_speed_eff", nonprod: ModMode::Speed, beacon: ModMode::Efficiency, labs: 12, margin: 1.10 },
    Profile { name: "mix_eff_speed", nonprod: ModMode::Efficiency, beacon: ModMode::Speed, labs: 14, margin: 1.10 },
    Profile { name: "mix_speed_none", nonprod: ModMode::Speed, beacon: ModMode::None, labs: 12, margin: 1.10 },
];

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "ds_max_3"
    }

    fn approach(&self) -> &'static str {
        "LP-sized 7-science profiles packed on shared-beacon lattices with reserve roboport cells and routed fluids/bots"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let mut out = Vec::new();
        for p in PROFILES {
            if let Some(layout) = build_profile(ctx, *p) {
                out.push(SynthCandidate {
                    label: format!("{}_{}x{}", p.name, layout.width, layout.height),
                    layout,
                });
            }
        }
        out
    }
}

fn mod_effect(mode: ModMode) -> Option<factorio_eval::beacon::ModuleEffect> {
    match mode {
        ModMode::Speed => Some(MODULE_SPEED_2),
        ModMode::Efficiency => Some(MODULE_EFFICIENCY_2),
        ModMode::None => None,
    }
}

fn spec_for(category: &str) -> MachineSpec {
    match category {
        "smelting" => MachineSpec::ELECTRIC_FURNACE,
        "chemistry" => MachineSpec::CHEMICAL_PLANT,
        "oil-processing" => MachineSpec::OIL_REFINERY,
        _ => MachineSpec::ASSEMBLING_MACHINE_3,
    }
}

/// Compute integer machine counts for each recipe at the profile's lab-limited SPM.
fn size_machines(ctx: &SynthContext<'_>, p: &Profile) -> Vec<(usize, usize)> {
    let network = ctx.recipes.recipes.clone();
    let mut machines = Vec::new();
    let mut recipe_ids = Vec::new();
    let nonprod_mod = mod_effect(p.nonprod);
    let beacon_mod = mod_effect(p.beacon);
    let probe_count = 64.0;
    for &name in RECIPES {
        let Some(rid) = ctx.recipes.id(name) else { continue };
        let r = &ctx.recipes.recipes[rid as usize];
        let spec = spec_for(&r.category);
        let mut mods = Vec::new();
        if r.productivity_eligible {
            mods.extend(std::iter::repeat(MODULE_PRODUCTIVITY_2).take(spec.module_slots));
        } else if let Some(m) = nonprod_mod {
            mods.extend(std::iter::repeat(m).take(spec.module_slots));
        }
        let beacon_modules = beacon_mod.map(|m| vec![m, m]).unwrap_or_default();
        let has_beacon = !beacon_modules.is_empty();
        let loadout = ModuleLoadout {
            machine_modules: mods,
            beacon_modules,
            beacons_per_machine: if has_beacon { 4 } else { 0 },
            machines_per_beacon: 4,
        };
        let recipe_index = rid as usize;
        machines.push(MachineAssignment {
            recipe_index,
            machine_count: probe_count,
            machine: spec,
            loadout,
        });
        recipe_ids.push(recipe_index);
    }
    let lab_beacon_mods = beacon_mod.map(|m| vec![m, m]).unwrap_or_default();
    let lab = LabSetup {
        count: p.labs as f64,
        loadout: ModuleLoadout {
            machine_modules: vec![MODULE_PRODUCTIVITY_2; 2],
            beacon_modules: lab_beacon_mods.clone(),
            beacons_per_machine: if lab_beacon_mods.is_empty() { 0 } else { 4 },
            machines_per_beacon: 4,
        },
    };
    let objective = ObjectiveSpec {
        produced_items: vec![
            "automation-science-pack".into(),
            "logistic-science-pack".into(),
            "military-science-pack".into(),
            "chemical-science-pack".into(),
            "production-science-pack".into(),
            "utility-science-pack".into(),
        ],
        imported_items: vec!["space-science-pack".into()],
    };
    let supplies = factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9);
    let input = AnalyticalInput {
        network,
        machines,
        lab,
        beacon: BeaconPhysics::default(),
        supplies,
        transport_caps: Vec::new(),
        objective,
        unit_time_seconds: 60.0,
        packs_per_unit_per_type: 1.0,
        logistics: LogisticsInput::default(),
        ups_weights: None,
        footprint_tiles: 1.0,
    };
    let Ok(eval) = evaluate_analytical(&input) else {
        return Vec::new();
    };
    let mut counts = Vec::new();
    for (i, &recipe_index) in recipe_ids.iter().enumerate() {
        let group = &eval.flow.groups[i];
        let cap_per_machine = group.capacity_crafts_per_s / probe_count;
        let needed = if cap_per_machine > 1e-9 {
            group.rate_crafts_per_s / cap_per_machine
        } else {
            0.0
        };
        if needed > 1e-6 {
            let count = ((needed * p.margin).ceil() as usize).max(1);
            counts.push((recipe_index, count));
        }
    }
    counts
}


fn build_profile(ctx: &SynthContext<'_>, p: Profile) -> Option<Layout> {
    let counts = size_machines(ctx, &p);
    if counts.is_empty() {
        return None;
    }

    // Split 3x3 machines and 5x5 refineries.
    let mut small: Vec<(usize, usize)> = Vec::new(); // (recipe id or usize::MAX for lab, count)
    let mut refineries: Vec<(usize, usize)> = Vec::new();
    for (rid, count) in counts {
        let name = ctx.recipes.name(rid as u32)?;
        let rcat = &ctx.catalog.recipes[name];
        if rcat.category.as_deref() == Some("oil-processing") {
            refineries.push((rid as usize, count));
        } else {
            small.push((rid as usize, count));
        }
    }
    let n_small: usize = small.iter().map(|x| x.1).sum::<usize>() + p.labs;
    let n_ref: usize = refineries.iter().map(|x| x.1).sum();

    // Keep narrow stamps (<=60 wide) so the production router's roboport search
    // windows all intersect one reserved vertical corridor of 6x6 empty cells.
    let ox = 4usize;
    let oy_small = 14usize;
    let rcols = if n_ref == 0 {
        0
    } else {
        let mut c = 1usize;
        while c < n_ref && 8 * c <= 6 * 9 {
            c += 1;
        }
        c.min(n_ref)
    };
    let rrows = if n_ref == 0 { 0 } else { (n_ref + rcols - 1) / rcols };
    let mut best: Option<(i64, usize, usize)> = None;
    for cols in 8usize..=9 {
        let mut placed = 0usize;
        let mut r = 0usize;
        while placed < n_small {
            for c in 0..cols {
                if placed >= n_small {
                    break;
                }
                if !(c == 3 && r % 3 == 2) {
                    placed += 1;
                }
            }
            r += 1;
        }
        let rows = r;
        let w_small = 6 * cols + 6;
        let w_ref = if n_ref == 0 { 0 } else { 8 * rcols + 6 };
        let w = w_small.max(w_ref).max(28).max(51) as i64;
        let h_small_end = oy_small + 6 * rows + 2;
        let oy_ref_try = oy_small + 6 * rows + 4;
        let h_ref_end = if n_ref == 0 { 0 } else { oy_ref_try + 8 * rrows + 2 };
        let h = h_small_end.max(h_ref_end).max(51) as i64;
        let score = w * h + ((w - h).abs() as f64 * 0.5) as i64;
        if best.map_or(true, |(bs, _, _)| score < bs) {
            best = Some((score, cols, rows));
        }
    }
    let (_, cols, rows) = best?;
    let w_small = 6 * cols + 6;
    let w_ref = if n_ref == 0 { 0 } else { 8 * rcols + 6 };
    let oy_ref = oy_small + 6 * rows + 4;
    let h_ref_end = if n_ref == 0 { 0 } else { oy_ref + 8 * rrows + 2 };
    let width = w_small.max(w_ref).max(28).max(51) as i32;
    let height = (oy_small + 6 * rows + 2).max(h_ref_end).max(51) as i32;
    let ox = ox as i32;
    let oy_small = oy_small as i32;
    let oy_ref = oy_ref as i32;
    let hole = |c: usize, r: usize| (c == 3 || (cols >= 9 && c == 4)) && r % 3 == 2;

    let mut layout = Layout::new(width, height);
    // Reserve-and-place roboports inside the empty hole cells ourselves so the
    // router's fleet pass finds no ambiguous alternative sites.
    let rp_proto = ctx.protos.id("roboport")?;
    let mut rp_ids = Vec::new();
    for r in 0..rows {
        if r % 3 != 2 {
            continue;
        }
        for c in 0..cols {
            if !hole(c, r) {
                continue;
            }
            let rx = ox + 6 * c as i32 + 2;
            let ry = oy_small + 6 * r as i32 + 1;
            if rx + 4 <= width && ry + 4 <= height && rx >= 23 && ry >= 23
                && rx + 27 <= width && ry + 27 <= height
            {
                if let Ok(id) = layout.insert(
                    ctx.protos,
                    EntitySpec::new(rp_proto, rx, ry, NORTH),
                ) {
                    rp_ids.push(id);
                }
            }
        }
    }
    // Non-powered plain chest wall along the stamp perimeter (with controlled
    // fluid inlet rows) prevents fluid trees from hugging tile boundaries and
    // mixing across tiled seams.
    let chest = ctx.protos.id("wooden-chest")?;
    {
        for y in 0..height {
            if y == 6 || y == 14 {
                continue;
            }
            for x in [0, width - 1] {
                let _ = layout.insert(ctx.protos, EntitySpec::new(chest, x, y, NORTH));
            }
        }
        for x in 0..width {
            for y in [0, height - 1] {
                if x == 0 || x == width - 1 {
                    continue;
                }
                let _ = layout.insert(ctx.protos, EntitySpec::new(chest, x, y, NORTH));
            }
        }
    }
    place_station(&mut layout, ctx.protos);

    let prod2 = ctx.protos.module_id("productivity-module-2")?;
    let spd2 = ctx.protos.module_id("speed-module-2")?;
    let eff2 = ctx.protos.module_id("efficiency-module-2")?;
    let nonprod_mod = match p.nonprod {
        ModMode::Speed => Some(spd2),
        ModMode::Efficiency => Some(eff2),
        ModMode::None => None,
    };
    let beacon_mod = match p.beacon {
        ModMode::Speed => Some(spd2),
        ModMode::Efficiency => Some(eff2),
        ModMode::None => None,
    };

    // Flatten small machines including labs.
    enum Item {
        Recipe(usize),
        Lab,
    }
    let mut items: Vec<Item> = Vec::with_capacity(n_small);
    for (rid, count) in &small {
        for _ in 0..*count {
            items.push(Item::Recipe(*rid));
        }
    }
    for _ in 0..p.labs {
        items.push(Item::Lab);
    }

    // Place small machines on the 6x6 cell lattice, skipping reserve holes.
    let mut occupied_small = vec![vec![false; cols]; rows];
    let mut idx = 0usize;
    for r in 0..rows {
        for c in 0..cols {
            if idx >= items.len() {
                break;
            }
            if hole(c, r) {
                continue;
            }
            let x = ox + 6 * c as i32;
            let y = oy_small + 6 * r as i32;
            let spec = match &items[idx] {
                Item::Lab => {
                    let pid = ctx.protos.id("lab")?;
                    EntitySpec::new(pid, x, y, NORTH).with_modules(&[prod2, prod2])
                }
                Item::Recipe(rid) => {
                    let name = ctx.recipes.name(*rid as u32)?;
                    let rcat = &ctx.catalog.recipes[name];
                    let mname = default_machine_for_category(
                        rcat.category.as_deref().unwrap_or("crafting"),
                    );
                    let pid = ctx.protos.id(mname)?;
                    let slots = ctx
                        .catalog
                        .entity(mname)
                        .and_then(|e| e.module_slots)
                        .unwrap_or(0) as usize;
                    let m = if rcat.allow_productivity {
                        prod2
                    } else {
                        nonprod_mod.unwrap_or(prod2)
                    };
                    let mods = vec![m; slots];
                    EntitySpec::new(pid, x, y, NORTH)
                        .with_recipe(*rid as u32)
                        .with_modules(&mods)
                }
            };
            layout.insert(ctx.protos, spec).ok()?;
            occupied_small[r][c] = true;
            idx += 1;
        }
    }

    // Place refinery machines on the 8x8 lattice.
    let mut occupied_ref = vec![vec![false; rcols.max(1)]; rrows.max(1)];
    let mut ridx = 0usize;
    for (rid, count) in &refineries {
        let name = ctx.recipes.name(*rid as u32)?;
        let rcat = &ctx.catalog.recipes[name];
        let mname = default_machine_for_category(rcat.category.as_deref().unwrap_or("crafting"));
        let pid = ctx.protos.id(mname)?;
        let slots = ctx
            .catalog
            .entity(mname)
            .and_then(|e| e.module_slots)
            .unwrap_or(0) as usize;
        let m = if rcat.allow_productivity { prod2 } else { nonprod_mod.unwrap_or(prod2) };
        let mods = vec![m; slots];
        for _ in 0..*count {
            let r = ridx / rcols;
            let c = ridx % rcols;
            let x = ox + 8 * c as i32;
            let y = oy_ref + 8 * r as i32;
            layout
                .insert(
                    ctx.protos,
                    EntitySpec::new(pid, x, y, NORTH)
                        .with_recipe(*rid as u32)
                        .with_modules(&mods),
                )
                .ok()?;
            occupied_ref[r][c] = true;
            ridx += 1;
        }
    }

    // Place shared beacons covering 2x2 machine-cell blocks. Skip reserve holes.
    let bpid = ctx.protos.id("beacon")?;
    if let Some(bm) = beacon_mod {
        let bmods = [bm, bm];
        for k in -1i32..cols as i32 {
            for l in -1i32..rows as i32 {
                let kc = k.clamp(0, cols as i32 - 1) as usize;
                let lc = l.clamp(0, rows as i32 - 1) as usize;
                let mut covers = false;
                for (dc, dr) in [(0i32, 0i32), (1, 0), (0, 1), (1, 1)] {
                    let ci = k + dc;
                    let rj = l + dr;
                    if ci >= 0 && rj >= 0 {
                        let (ci, rj) = (ci as usize, rj as usize);
                        if ci < cols && rj < rows && occupied_small[rj][ci] {
                            covers = true;
                        }
                    }
                }
                if !covers {
                    continue;
                }
                // A reserve hole owns its whole 6x6 cell; keep it empty for roboports.
                if k >= 0
                    && l >= 0
                    && (k as usize) < cols
                    && (l as usize) < rows
                    && hole(kc, lc)
                {
                    continue;
                }
                let bx = ox + 6 * k + 3;
                let by = oy_small + 6 * l + 3;
                layout
                    .insert(
                        ctx.protos,
                        EntitySpec::new(bpid, bx, by, NORTH).with_modules(&bmods),
                    )
                    .ok()?;
            }
        }
        for k in -1i32..rcols as i32 {
            for l in -1i32..rrows as i32 {
                let mut covers = false;
                for (dc, dr) in [(0i32, 0i32), (1, 0), (0, 1), (1, 1)] {
                    let ci = k + dc;
                    let rj = l + dr;
                    if ci >= 0 && rj >= 0 {
                        let (ci, rj) = (ci as usize, rj as usize);
                        if ci < rcols && rj < rrows && occupied_ref[rj][ci] {
                            covers = true;
                        }
                    }
                }
                if !covers {
                    continue;
                }
                let bx = ox + 8 * k + 5;
                let by = oy_ref + 8 * l + 5;
                layout
                    .insert(
                        ctx.protos,
                        EntitySpec::new(bpid, bx, by, NORTH).with_modules(&bmods),
                    )
                    .ok()?;
            }
        }
    }

    let (prob, _spm) = build_routing_problem_for_layout(
        &layout,
        ctx.catalog,
        ctx.protos,
        ctx.recipes,
        AllowedModes::default(),
    )?;
    let mut routed = ProductionRouter.route(&prob).layout;
    let rp_ids: Vec<_> = routed
        .ids()
        .filter(|&id| matches!(ctx.protos.get(routed.proto(id)).role, Role::Roboport { .. }))
        .collect();
    for id in rp_ids {
        if routed.logistics(id).robots < 350 {
            routed.logistics_mut(id).robots = 350;
        }
    }
    stamp_recipe_fluids(&mut routed, ctx.protos, ctx.recipes);
    Some(routed)
}

fn place_station(layout: &mut Layout, protos: &ProtoTable) {
    const INPUTS: &[&str] = &[
        "iron-plate",
        "copper-plate",
        "steel-plate",
        "coal",
        "stone",
        "space-science-pack",
    ];
    let x = 2i32;
    let y = 6i32;
    for dx in (0..24).step_by(2) {
        let pid = protos.id("straight-rail").unwrap();
        let _ = layout.insert(protos, EntitySpec::new(pid, x + dx, y, EAST));
    }
    let stop = layout
        .insert(
            protos,
            EntitySpec::new(protos.id("train-stop").unwrap(), x + 22, y + 2, EAST),
        )
        .unwrap();
    layout.logistics_mut(stop).station = Some("Nauvis imports".into());
    for (dx, items) in [10, 3].into_iter().zip(INPUTS.chunks(3)) {
        let wagon = layout
            .insert(
                protos,
                EntitySpec::new(protos.id("cargo-wagon").unwrap(), x + dx, y, EAST),
            )
            .unwrap();
        for (i, &item) in items.iter().enumerate() {
            layout.logistics_mut(wagon).cargo.push((item.into(), 100));
            let px = x + dx + 1 + i as i32;
            let arm = layout
                .insert(
                    protos,
                    EntitySpec::new(protos.id("bulk-inserter").unwrap(), px, y - 1, 8),
                )
                .unwrap();
            layout.logistics_mut(arm).filters.push(item.into());
            layout
                .insert(
                    protos,
                    EntitySpec::new(
                        protos.id("passive-provider-chest").unwrap(),
                        px,
                        y - 2,
                        NORTH,
                    ),
                )
                .unwrap();
        }
    }
}
