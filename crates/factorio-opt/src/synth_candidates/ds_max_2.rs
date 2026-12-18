//! Phase 2 Bake-off B v2 Track 1 synthesizer for `ds_max_2`.
//!
//! Algorithm: exact recipe-chain demand propagation + beacon/module policy ->
//! compact uniform 8x8 machine cells (shared speed-beacon lattice) with a
//! reserved rail/service strip and 9x9 refinery band -> ProductionRouter
//! connects fluids/DI/bots/station/power -> multi-objective sweep over SPM
//! targets, module/beacon policies and aspect ratios, with internal physical
//! verification and Pareto retention.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, verify_and_evaluate_factory, FactoryGrade,
    FreeFormSynthesizer, SynthCandidate, SynthContext,
};
use crate::ProductionRouter;
use factorio_layout::geometry::NORTH;
use factorio_layout::layout::{EntityId, Layout};
use factorio_layout::{EntitySpec, ProtoTable};

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "ds_max_2"
    }

    fn approach(&self) -> &'static str {
        "Recipe-demand planner + uniform 4-beacon 8x8 machine lattice with refinery band and reserved rail strip, ProductionRouter wiring, and verified multi-objective sweep"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start = Instant::now();
        let deadline = Duration::from_secs_f64((ctx.budget_secs * 0.86).max(1.0));
        let mut out: Vec<SynthCandidate> = Vec::new();
        let mut seen: Vec<[f64; 3]> = Vec::new();

        let cfgs = candidate_configs();
        for (ci, cfg) in cfgs.into_iter().enumerate() {
            if !out.is_empty() && start.elapsed() > deadline {
                break;
            }
            let Some(layout) = build_candidate(ctx, &cfg) else {
                continue;
            };
            let label = format!(
                "{}{}_spm{:.0}_c{}_b{}",
                if cfg.eff_nonprod { "eff" } else { "spd" },
                if cfg.beacon { "B" } else { "0" },
                cfg.target_spm,
                cfg.cols,
                ci
            );
            let g: FactoryGrade = verify_and_evaluate_factory(
                &label,
                &layout,
                ctx.catalog,
                ctx.protos,
                ctx.recipes,
                ctx.min_spm,
            );
            if !g.valid {
                if ci < 6 {
                    eprintln!("DBG invalid {label}: {:?}", &g.violations[..g.violations.len().min(5)]);
                }
                continue;
            }
            let obj = [
                g.spm_per_1000_tiles,
                g.spm_per_gw,
                g.spm_per_inc_ms,
            ];
            // Keep all non-dominated points (plus a few near-duplicate checks).
            if seen
                .iter()
                .any(|&q| q[0] >= obj[0] - 1e-9 && q[1] >= obj[1] - 1e-9 && q[2] >= obj[2] - 1e-9)
            {
                continue;
            }
            seen.retain(|q| !(obj[0] >= q[0] - 1e-9 && obj[1] >= q[1] - 1e-9 && obj[2] >= q[2] - 1e-9));
            seen.push(obj);
            out.push(SynthCandidate { label, layout });
            // Stop early if we have a rich frontier and are near the soft budget.
            if start.elapsed().as_secs_f64() > ctx.budget_secs * 0.72 && out.len() >= 6 {
                break;
            }
        }
        out
    }
}

#[derive(Clone, Copy)]
struct Cfg {
    target_spm: f64,
    cols: usize,
    beacon: bool,
    eff_nonprod: bool,
    machine_slack: f64,
    lab_slack: f64,
}

fn candidate_configs() -> Vec<Cfg> {
    let mut v = Vec::new();
    // High density / UPS interior: speed modules + shared beacon lattice.
    for &(spm, cols, slack) in &[
        (70.0, 9usize, 1.06),
        (100.0, 11, 1.06),
        (55.0, 8, 1.05),
        (130.0, 12, 1.07),
        (85.0, 10, 1.08),
        (45.0, 7, 1.05),
        (160.0, 14, 1.07),
        (200.0, 16, 1.08),
        (35.0, 7, 1.04),
        (115.0, 13, 1.10),
        (250.0, 18, 1.08),
        (75.0, 11, 1.05),
    ] {
        v.push(Cfg {
            target_spm: spm,
            cols,
            beacon: true,
            eff_nonprod: false,
            machine_slack: slack,
            lab_slack: 1.08,
        });
    }
    // Power frontier: efficiency modules on non-prod-eligible machines, no beacons.
    for &(spm, cols) in &[
        (40.0, 8usize),
        (55.0, 9),
        (70.0, 10),
        (30.0, 7),
        (90.0, 12),
        (120.0, 14),
    ] {
        v.push(Cfg {
            target_spm: spm,
            cols,
            beacon: false,
            eff_nonprod: true,
            machine_slack: 1.06,
            lab_slack: 1.10,
        });
    }
    // Intermediate trade-off: speed-module non-prod without beacons.
    for &(spm, cols) in &[(45.0, 8usize), (65.0, 10), (85.0, 11)] {
        v.push(Cfg {
            target_spm: spm,
            cols,
            beacon: false,
            eff_nonprod: false,
            machine_slack: 1.06,
            lab_slack: 1.08,
        });
    }
    v
}

fn build_candidate(ctx: &SynthContext<'_>, cfg: &Cfg) -> Option<Layout> {
    let prod2 = ctx.protos.module_id("productivity-module-2")?;
    let spd2 = ctx.protos.module_id("speed-module-2")?;
    let eff2 = ctx.protos.module_id("efficiency-module-2")?;
    let plan = plan_counts(ctx, cfg)?;
    // Dimensions: top service strip (station), refinery band (9x9 cells),
    // 4-row spacer for the extra top beacon row, then 8x8 machine cells.
    let cols = cfg.cols.max(6);
    let w = 4 + 8 * cols;
    let ref_per_row = (w / 9).max(1);
    let ref_rows = ((plan.refineries.len() + ref_per_row - 1) / ref_per_row).max(1);
    let origin_y = 10 + 9 * ref_rows + 4;
    let total_machines: usize = plan.machines.iter().map(|(_, c)| *c).sum();
    let cell_rows = ((total_machines + plan.labs + cols - 1) / cols).max(1);
    let h = origin_y + 8 * cell_rows;
    let mut layout = Layout::new(w as i32, h as i32);

    let mut occupied = vec![false; (w * h) as usize];
    let mark = |occ: &mut Vec<bool>, x: i32, y: i32, fw: i32, fh: i32| {
        for ty in y..y + fh {
            for tx in x..x + fw {
                if tx >= 0 && ty >= 0 && tx < w as i32 && ty < h as i32 {
                    occ[(ty * w as i32 + tx) as usize] = true;
                }
            }
        }
    };
    let free_rect = |occ: &Vec<bool>, x: i32, y: i32, fw: i32, fh: i32| -> bool {
        if x < 0 || y < 0 || x + fw > w as i32 || y + fh > h as i32 {
            return false;
        }
        (y..y + fh).all(|ty| (x..x + fw).all(|tx| !occ[(ty * w as i32 + tx) as usize]))
    };

    // 1. Refineries band (5x5 machines + two shared beacons per 9x9 cell).
    let pid_ref = ctx.protos.id("oil-refinery")?;
    let rid_ref = ctx.recipes.id("advanced-oil-processing")?;
    let ref_mods = vec![prod2; 3];
    for (ri, _count) in plan.refineries.iter().enumerate() {
        let cx = (ri % ref_per_row) * 9;
        let cy = 10 + (ri / ref_per_row) * 9;
        if !free_rect(&occupied, cx as i32, cy as i32, 5, 5) {
            continue;
        }
        layout
            .insert(
                ctx.protos,
                EntitySpec::new(pid_ref, cx as i32, cy as i32, NORTH)
                    .with_recipe(rid_ref)
                    .with_modules(&ref_mods),
            )
            .ok()?;
        mark(&mut occupied, cx as i32, cy as i32, 5, 5);
        if cfg.beacon {
            for &(bx, by) in &[(cx + 6, cy), (cx + 6, cy + 6)] {
                if free_rect(&occupied, bx as i32, by as i32, 3, 3) {
                    layout
                        .insert(
                            ctx.protos,
                            EntitySpec::new(ctx.protos.id("beacon")?, bx as i32, by as i32, NORTH)
                                .with_modules(&[spd2, spd2]),
                        )
                        .ok()?;
                    mark(&mut occupied, bx as i32, by as i32, 3, 3);
                }
            }
        }
    }

    // 2. Uniform beacon lattice covering every 8x8 machine cell with exactly 4 beacons.
    if cfg.beacon {
        let pid_beacon = ctx.protos.id("beacon")?;
        for bj in -1..cell_rows as i32 {
            for bi in -1..cols as i32 {
                let bx = 4 + 8 * bi + 4;
                let by = origin_y as i32 + 8 * bj + 4;
                // Only place beacons that touch the machine-grid rectangle (avoid
                // spilling into the reserved refinery/station bands).
                if bx < 0 || by < 0 || bx + 3 > w as i32 || by + 3 > h as i32 {
                    continue;
                }
                if !free_rect(&occupied, bx, by, 3, 3) {
                    continue;
                }
                layout
                    .insert(
                        ctx.protos,
                        EntitySpec::new(pid_beacon, bx, by, NORTH).with_modules(&[spd2, spd2]),
                    )
                    .ok()?;
                mark(&mut occupied, bx, by, 3, 3);
            }
        }
    }

    // 3. 3x3 machines in the 8x8 lattice.
    let mut machine_idx = 0usize;
    for (rname, count) in &plan.machines {
        let (proto_name, mods) = machine_proto_and_mods(ctx, rname, cfg, prod2, spd2, eff2)?;
        let pid = ctx.protos.id(&proto_name)?;
        let Some(rid) = ctx.recipes.id(rname) else { continue };
        for _ in 0..*count {
            if machine_idx >= cols * cell_rows {
                break;
            }
            let ci = machine_idx % cols;
            let cj = machine_idx / cols;
            machine_idx += 1;
            let x = (4 + 8 * ci) as i32;
            let y = origin_y as i32 + 8 * cj as i32;
            // Skip if a beacon/substation somehow occupies the cell (should not happen).
            if !free_rect(&occupied, x, y, 3, 3) {
                continue;
            }
            layout
                .insert(
                    ctx.protos,
                    EntitySpec::new(pid, x, y, NORTH)
                        .with_recipe(rid)
                        .with_modules(&mods),
                )
                .ok()?;
            mark(&mut occupied, x, y, 3, 3);
        }
    }

    // 4. Labs (mandatory Prod 2 in both slots).
    let pid_lab = ctx.protos.id("lab")?;
    let lab_mods = vec![prod2; 2];
    for _ in 0..plan.labs {
        if machine_idx >= cols * cell_rows {
            break;
        }
        let ci = machine_idx % cols;
        let cj = machine_idx / cols;
        machine_idx += 1;
        let x = (4 + 8 * ci) as i32;
        let y = origin_y as i32 + 8 * cj as i32;
        if !free_rect(&occupied, x, y, 3, 3) {
            continue;
        }
        layout
            .insert(
                ctx.protos,
                EntitySpec::new(pid_lab, x, y, NORTH).with_modules(&lab_mods),
            )
            .ok()?;
        mark(&mut occupied, x, y, 3, 3);
    }

    // 5. Corner substations guarantee external power tie-in for all 4 copies
    // and seed the single connected power island (router adds the rest).
    let pid_sub = ctx.protos.id("substation")?;
    let corners = [
        (0i32, 0i32),
        (w as i32 - 2, 0),
        (0, h as i32 - 2),
        (w as i32 - 2, h as i32 - 2),
    ];
    for (tx, ty) in corners {
        'search: for rad in 0..14i32 {
            for dy in -rad..=rad {
                for dx in -rad..=rad {
                    if dx.abs() != rad && dy.abs() != rad {
                        continue;
                    }
                    let x = tx + dx;
                    let y = ty + dy;
                    if free_rect(&occupied, x, y, 2, 2) {
                        layout
                            .insert(ctx.protos, EntitySpec::new(pid_sub, x, y, NORTH))
                            .ok()?;
                        mark(&mut occupied, x, y, 2, 2);
                        break 'search;
                    }
                }
            }
        }
    }

    // 6. Route fluids, solid logistics (consolidated bots), station, fleet, power.
    let (mut problem, _spm) = build_routing_problem_for_layout(
        &layout,
        ctx.catalog,
        ctx.protos,
        ctx.recipes,
        AllowedModes::default(),
    )?;
    // Keep the router's factory path (all demands allow bots) so it creates
    // the filtered wagon unload arms, provider/requester chests, station and fleet.
    problem.scenario_id = "synth_layout".to_string();
    let mut routed = ProductionRouter.route(&problem).layout;

    // Fill every roboport's fleet; max 350 per the contract.
    let rp_ids: Vec<EntityId> = routed
        .ids()
        .filter(|&id| ctx.protos.get(routed.proto(id)).name == "roboport")
        .collect();
    for id in rp_ids {
        routed.logistics_mut(id).robots = 350;
    }

    Some(routed)
}

fn machine_proto_and_mods(
    ctx: &SynthContext<'_>,
    rname: &str,
    cfg: &Cfg,
    prod2: u8,
    spd2: u8,
    eff2: u8,
) -> Option<(String, Vec<u8>)> {
    let rspec = ctx.catalog.recipe(rname)?;
    let cat = rspec.category.as_deref().unwrap_or("crafting");
    let proto = match cat {
        "smelting" => "electric-furnace",
        "chemistry" => "chemical-plant",
        "oil-processing" => "oil-refinery",
        _ => "assembling-machine-3",
    };
    let slots = ctx.catalog.entity(proto)?.module_slots.unwrap_or(0) as usize;
    let mods = if rspec.allow_productivity {
        vec![prod2; slots]
    } else if cfg.eff_nonprod {
        vec![eff2; slots]
    } else {
        vec![spd2; slots]
    };
    Some((proto.to_string(), mods))
}

struct Plan {
    /// All 3x3 production recipes with integer machine counts.
    machines: Vec<(String, usize)>,
    /// Number of oil refineries.
    refineries: Vec<usize>,
    /// Number of labs.
    labs: usize,
}

fn plan_counts(ctx: &SynthContext<'_>, cfg: &Cfg) -> Option<Plan> {
    // Topological order from science packs down to raw inputs.
    const TOPO: &[&str] = &[
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
        "low-density-structure",
        "processing-unit",
        "flying-robot-frame",
        "electric-engine-unit",
        "lubricant",
        "battery",
        "sulfuric-acid",
        "sulfur",
        "electric-furnace",
        "productivity-module",
        "advanced-circuit",
        "plastic-bar",
        "engine-unit",
        "pipe",
        "rail",
        "iron-stick",
        "stone-wall",
        "stone-brick",
        "grenade",
        "piercing-rounds-magazine",
        "firearm-magazine",
        "inserter",
        "transport-belt",
        "electronic-circuit",
        "copper-cable",
        "iron-gear-wheel",
    ];
    let packs = [
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
    ];
    let target_sps = cfg.target_spm / 60.0;
    let mut demand = BTreeMap::<String, f64>::new();
    for p in packs {
        demand.insert(p.to_string(), target_sps);
    }

    let slot_of = |rname: &str| -> usize {
        let cat = ctx
            .catalog
            .recipe(rname)
            .and_then(|r| r.category.clone())
            .unwrap_or_else(|| "crafting".into());
        let proto = match cat.as_str() {
            "smelting" => "electric-furnace",
            "chemistry" => "chemical-plant",
            "oil-processing" => "oil-refinery",
            _ => "assembling-machine-3",
        };
        ctx.catalog
            .entity(proto)
            .and_then(|e| e.module_slots)
            .unwrap_or(0) as usize
    };
    let own_speed_mult = |rname: &str| -> f64 {
        let Some(r) = ctx.catalog.recipe(rname) else { return 1.0 };
        let slots = slot_of(rname) as f64;
        if r.allow_productivity {
            1.0 - 0.10 * slots
        } else if cfg.eff_nonprod {
            1.0 // efficiency modules have no speed effect
        } else {
            1.0 + 0.30 * slots
        }
    };
    let speed_mult = |rname: &str| -> f64 {
        let mut m = own_speed_mult(rname);
        if cfg.beacon {
            let n = if rname == "advanced-oil-processing" { 2.0f64 } else { 4.0f64 };
            m += 0.9 * n.sqrt();
        }
        m.max(0.2)
    };
    let base_speed = |rname: &str| -> f64 {
        let cat = ctx
            .catalog
            .recipe(rname)
            .and_then(|r| r.category.as_deref())
            .unwrap_or("crafting");
        match cat {
            "smelting" => 2.0,
            "chemistry" | "oil-processing" => 1.0,
            _ => 1.25,
        }
    };
    let prod_bonus = |rname: &str| -> f64 {
        let Some(r) = ctx.catalog.recipe(rname) else { return 0.0 };
        if r.allow_productivity {
            0.06 * slot_of(rname) as f64
        } else {
            0.0
        }
    };

    let mut crafts = BTreeMap::<String, f64>::new();
    for &rname in TOPO {
        let rspec = ctx.catalog.recipe(rname)?;
        let main_out = rspec
            .results
            .iter()
            .find(|res| {
                res.name != "water"
                    && !matches!(
                        res.name.as_str(),
                        "heavy-oil" | "light-oil" | "petroleum-gas" | "sulfuric-acid" | "lubricant"
                    )
                    || res.name == rname
            })
            .or_else(|| rspec.results.first())?;
        let dem = demand.get(&main_out.name).copied().unwrap_or(0.0);
        if dem <= 0.0 {
            continue;
        }
        let out_amt = main_out.amount.unwrap_or(1.0) * (1.0 + prod_bonus(rname));
        let c = dem / out_amt.max(1e-9);
        crafts.insert(rname.to_string(), c);
        for ing in &rspec.ingredients {
            *demand.entry(ing.name.clone()).or_default() += c * ing.amount;
        }
    }

    // Oil chain: advanced oil + heavy cracking + light cracking balancing
    // lubricant heavy demand and petroleum demand (all oil recipes have 3 prod2 slots).
    let p_oil = 1.18f64;
    let heavy_lube = demand.get("heavy-oil").copied().unwrap_or(0.0);
    let petrol_req = demand.get("petroleum-gas").copied().unwrap_or(0.0);
    let petrol_per_adv =
        55.0 * p_oil + (2.0 / 3.0) * p_oil * (45.0 * p_oil + 0.75 * p_oil * 25.0 * p_oil);
    let petrol_lost_to_lube = 0.5 * p_oil * p_oil * heavy_lube;
    let c_adv = ((petrol_req + petrol_lost_to_lube) / petrol_per_adv)
        .max(heavy_lube / (25.0 * p_oil))
        * 1.10;
    let c_hc = ((25.0 * p_oil * c_adv - heavy_lube).max(0.0)) / 40.0 * 1.18;
    let c_lc = (45.0 * p_oil * c_adv + 30.0 * p_oil * c_hc) / 30.0 * 1.18;
    crafts.insert("advanced-oil-processing".into(), c_adv);
    crafts.insert("heavy-oil-cracking".into(), c_hc);
    crafts.insert("light-oil-cracking".into(), c_lc);

    // Convert craft rates to integer machine counts.
    let mut refineries = Vec::new();
    let mut machines = Vec::new();
    let push_recipe = |rname: &str, c: f64, vec_target: &mut Vec<(String, usize)>, refs: &mut Vec<usize>| {
        if c <= 1e-9 {
            return;
        }
        let energy = ctx
            .catalog
            .recipe(rname)
            .and_then(|r| r.energy_required)
            .unwrap_or(0.5)
            .max(1e-6);
        let cpm = base_speed(rname) * speed_mult(rname) / energy;
        let n = ((c / cpm * cfg.machine_slack).ceil() as usize).max(1);
        if rname == "advanced-oil-processing" {
            for _ in 0..n {
                refs.push(0);
            }
        } else {
            vec_target.push((rname.to_string(), n));
        }
    };
    for &rname in TOPO {
        if let Some(&c) = crafts.get(rname) {
            push_recipe(rname, c, &mut machines, &mut refineries);
        }
    }
    push_recipe(
        "advanced-oil-processing",
        c_adv,
        &mut machines,
        &mut refineries,
    );
    push_recipe(
        "heavy-oil-cracking",
        crafts.get("heavy-oil-cracking").copied().unwrap_or(0.0),
        &mut machines,
        &mut refineries,
    );
    push_recipe(
        "light-oil-cracking",
        crafts.get("light-oil-cracking").copied().unwrap_or(0.0),
        &mut machines,
        &mut refineries,
    );

    // Labs: 2x prod2 mandatory; base 3.5x lab-speed research bonus.
    let mut lab_speed_mult = 0.8;
    if cfg.beacon {
        lab_speed_mult += 0.9 * 4.0f64.sqrt();
    }
    let packs_per_min = 3.5 * lab_speed_mult;
    let labs = ((cfg.target_spm * cfg.lab_slack / packs_per_min).ceil() as usize).max(1);
    Some(Plan {
        machines,
        refineries,
        labs,
    })
}

// Keep unused import warning-free while convenient during development.
#[allow(dead_code)]
fn _touch(_: EntityId, _: &ProtoTable) {}
