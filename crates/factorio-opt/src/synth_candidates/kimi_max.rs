//! Free-form multi-objective Nauvis factory synthesis for `kimi_max`.

use std::collections::HashSet;

use crate::router::{AllowedModes, FreeFormRouter, RoutingProblem};
use crate::synth::{
    build_routing_problem_for_layout, default_machine_for_category, recipe_fluid_bindings,
    verify_and_evaluate_factory, FreeFormSynthesizer, SynthCandidate, SynthContext,
};
use crate::ProductionRouter;
use factorio_layout::{EntityId, EntitySpec, Layout, ProtoTable, Role, NORTH};

/// Required active unbeaconed machines at 30 SPM from the exact material balance.
/// Non-productivity recipes are expressed at their Speed2 operating point.
const ACTIVE_30: &[(&str, f64)] = &[
    ("advanced-oil-processing", 3.077),
    ("heavy-oil-cracking", 0.828),
    ("light-oil-cracking", 3.156),
    ("lubricant", 0.159),
    ("sulfur", 0.366),
    ("sulfuric-acid", 0.115),
    ("plastic-bar", 3.310),
    ("battery", 1.050),
    ("stone-brick", 8.001),
    ("copper-cable", 8.410),
    ("electronic-circuit", 5.244),
    ("advanced-circuit", 15.371),
    ("processing-unit", 2.891),
    ("iron-gear-wheel", 0.755),
    ("iron-stick", 0.542),
    ("pipe", 0.144),
    ("engine-unit", 5.276),
    ("electric-engine-unit", 1.166),
    ("flying-robot-frame", 2.891),
    ("low-density-structure", 6.504),
    ("transport-belt", 0.037),
    ("inserter", 0.073),
    ("firearm-magazine", 0.073),
    ("piercing-rounds-magazine", 0.220),
    ("grenade", 0.587),
    ("stone-wall", 0.073),
    ("rail", 0.367),
    ("electric-furnace", 0.244),
    ("productivity-module", 0.733),
    ("automation-science-pack", 2.688),
    ("logistic-science-pack", 3.226),
    ("military-science-pack", 2.688),
    ("chemical-science-pack", 6.452),
    ("production-science-pack", 3.763),
    ("utility-science-pack", 3.763),
];

#[derive(Clone, Copy, PartialEq)]
enum NonProdModules {
    Speed,
    Efficiency,
}

#[derive(Clone, Copy, PartialEq)]
enum BeaconMode {
    None,
    AllOne,
    AllTwo,
    AllThree,
    Am3One,
}

#[derive(Clone, Copy)]
struct Design {
    label: &'static str,
    width: i32,
    horizontal_gap: i32,
    vertical_gap: i32,
    labs: usize,
    target_spm: f64,
    nonprod: NonProdModules,
    beacons: BeaconMode,
    beacon_labs: bool,
    anneal: u32,
    seed: u64,
}

fn recipe_class(ctx: &SynthContext<'_>, recipe: &str) -> u8 {
    let rdef = &ctx.catalog.recipes[recipe];
    let category = rdef.category.as_deref().unwrap_or("crafting");
    let machine = default_machine_for_category(category);
    if machine == "assembling-machine-3" && rdef.allow_productivity {
        1
    } else if machine == "assembling-machine-3" {
        2
    } else {
        0
    }
}

fn is_am3_beacon_recipe(ctx: &SynthContext<'_>, recipe: &str) -> bool {
    recipe_class(ctx, recipe) == 1
}

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn index(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Swap equal-footprint machines to minimize solved-flow wirelength. The graph
/// comes from the LP demands, not from a hand-arranged production district.
fn anneal_topology(
    layout: &mut Layout,
    problem: &RoutingProblem<'_>,
    include_labs: bool,
    iterations: u32,
    seed: u64,
) {
    let mut edges = Vec::<(EntityId, EntityId, f64)>::new();
    for demand in &problem.item_demands {
        if demand.producers.is_empty() || demand.consumers.is_empty() {
            continue;
        }
        let share = demand.required_ips.min(45.0)
            / (demand.producers.len() * demand.consumers.len()) as f64;
        for &a in &demand.producers {
            for &b in &demand.consumers {
                if a != b {
                    edges.push((a, b, share));
                }
            }
        }
    }
    let mut fluid_pairs = HashSet::new();
    for net in &problem.fluid_demands {
        let mut ids: Vec<_> = net.endpoints.iter().map(|ep| ep.0).collect();
        ids.sort_unstable();
        ids.dedup();
        let share = 12.0 / (ids.len() * ids.len().saturating_sub(1)).max(1) as f64;
        for (i, &a) in ids.iter().enumerate() {
            for &b in &ids[i + 1..] {
                if fluid_pairs.insert((a, b)) {
                    edges.push((a, b, share));
                }
            }
        }
    }
    let protos = problem.protos;
    let movable: Vec<_> = layout
        .ids()
        .filter(|&id| {
            let p = protos.get(layout.proto(id));
            p.size(NORTH) == (3, 3)
                && matches!(p.role, Role::Machine)
                && (include_labs || p.name != "lab")
        })
        .collect();
    if movable.len() < 2 || edges.is_empty() {
        return;
    }
    let mut positions: Vec<_> = (0..layout.slot_count())
        .map(|i| {
            let id = i as EntityId;
            layout.is_alive(id).then(|| layout.pos(id)).unwrap_or((0, 0))
        })
        .collect();
    let edge_cost = |(a, b, w): (EntityId, EntityId, f64), pos: &[(i32, i32)]| {
        let pa = pos[a as usize];
        let pb = pos[b as usize];
        let dx = (pa.0 - pb.0).abs();
        let dy = (pa.1 - pb.1).abs();
        let distance = (dx + dy) as f64;
        // A four-tile cardinal pitch is a real bulk-DI opportunity.
        let di_bonus = if dx + dy == 4 && (dx == 0 || dy == 0) {
            6.0 * w
        } else {
            0.0
        };
        w * distance - di_bonus
    };
    let mut incident = vec![Vec::<usize>::new(); layout.slot_count()];
    for (index, &(a, b, _)) in edges.iter().enumerate() {
        incident[a as usize].push(index);
        incident[b as usize].push(index);
    }
    let mut rng = Rng(seed.max(1));
    let mut current = edges
        .iter()
        .map(|&edge| edge_cost(edge, &positions))
        .sum::<f64>();
    let mut best = current;
    let mut best_positions = positions.clone();
    let mut seen = vec![0u32; edges.len()];
    let mut touched = Vec::new();
    for iteration in 0..iterations {
        let a = movable[rng.index(movable.len())];
        let b = movable[rng.index(movable.len())];
        if a == b {
            continue;
        }
        let stamp = iteration + 1;
        touched.clear();
        let mut before = 0.0;
        for &id in &[a, b] {
            for &index in &incident[id as usize] {
                if seen[index] != stamp {
                    seen[index] = stamp;
                    touched.push(index);
                    before += edge_cost(edges[index], &positions);
                }
            }
        }
        positions.swap(a as usize, b as usize);
        let after = touched
            .iter()
            .map(|&index| edge_cost(edges[index], &positions))
            .sum::<f64>();
        let next = current + after - before;
        let temperature = 4.0 * (1.0 - iteration as f64 / iterations.max(1) as f64) + 0.03;
        if next <= current || rng.unit() < ((current - next) / temperature).exp() {
            current = next;
            if next < best {
                best = next;
                best_positions.clone_from(&positions);
            }
        } else {
            positions.swap(a as usize, b as usize);
        }
    }
    for &id in &movable {
        let (x, y) = best_positions[id as usize];
        layout.set_pos(id, x, y).unwrap();
    }
}

fn insert_beacon(protos: &ProtoTable, layout: &mut Layout, x: i32, y: i32, speed2: u8) {
    let beacon = protos.id("beacon").unwrap();
    layout
        .insert(
            protos,
            EntitySpec::new(beacon, x, y, NORTH).with_modules(&[speed2, speed2]),
        )
        .unwrap();
}

fn add_beacons(ctx: &SynthContext<'_>, layout: &mut Layout, design: Design) {
    if design.beacons == BeaconMode::None {
        return;
    }
    let speed2 = ctx.protos.module_id("speed-module-2").unwrap();
    let mut entries = Vec::new();
    for id in layout.ids() {
        let p = ctx.protos.get(layout.proto(id));
        if !matches!(p.role, Role::Machine) {
            continue;
        }
        if design.beacons == BeaconMode::Am3One {
            let eligible = layout
                .recipe(id)
                .and_then(|rid| ctx.recipes.name(rid))
                .is_some_and(|name| is_am3_beacon_recipe(ctx, name));
            if !eligible {
                continue;
            }
        }
        let (x, y) = layout.pos(id);
        let (w, _) = p.size(NORTH);
        entries.push((id, x, y, w));
    }
    entries.sort_unstable_by_key(|entry| (entry.2, entry.1));
    let mut rows: Vec<Vec<(EntityId, i32, i32, i32)>> = Vec::new();
    for entry in entries {
        if rows.last().map_or(true, |row| row[0].2 != entry.2) {
            rows.push(Vec::new());
        }
        rows.last_mut().unwrap().push(entry);
    }
    for row in &mut rows {
        match design.beacons {
            BeaconMode::AllTwo | BeaconMode::AllThree => {
                let first = row[0];
                insert_beacon(ctx.protos, layout, first.1 - 3, first.2, speed2);
                for pair in row.windows(2) {
                    let a = pair[0];
                    let b = pair[1];
                    let gap = b.1 - a.1 - a.3;
                    if gap >= 3 {
                        insert_beacon(
                            ctx.protos,
                            layout,
                            a.1 + a.3 + (gap - 3) / 2,
                            a.2,
                            speed2,
                        );
                    }
                }
                let last = row[row.len() - 1];
                insert_beacon(ctx.protos, layout, last.1 + last.3, last.2, speed2);
            }
            BeaconMode::AllOne | BeaconMode::Am3One => {
                for pair in row.chunks(2) {
                    if pair.len() == 2 {
                        let a = pair[0];
                        let b = pair[1];
                        let gap = b.1 - a.1 - a.3;
                        if gap >= 3 {
                            insert_beacon(
                                ctx.protos,
                                layout,
                                a.1 + a.3 + (gap - 3) / 2,
                                a.2,
                                speed2,
                            );
                        }
                    } else {
                        let a = pair[0];
                        insert_beacon(ctx.protos, layout, a.1 + a.3, a.2, speed2);
                    }
                }
            }
            BeaconMode::None => {}
        }
    }
    if design.beacons == BeaconMode::AllThree {
        let solid_rows: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                row.iter().all(|entry| {
                    layout
                        .recipe(entry.0)
                        .and_then(|rid| ctx.recipes.name(rid))
                        .map_or(true, |name| recipe_fluid_bindings(name).is_empty())
                })
            })
            .collect();
        for pair in solid_rows.chunks(2) {
            let mut xs: Vec<i32> = pair
                .iter()
                .flat_map(|row| row.iter().map(|entry| entry.1))
                .collect();
            xs.sort_unstable();
            xs.dedup();
            let y = pair[0][0].2 + 3;
            for x in xs {
                insert_beacon(ctx.protos, layout, x, y, speed2);
            }
        }
    }
}

fn build_design(ctx: &SynthContext<'_>, design: Design) -> Layout {
    let prod2 = ctx.protos.module_id("productivity-module-2").unwrap();
    let speed2 = ctx.protos.module_id("speed-module-2").unwrap();
    let eff2 = ctx.protos.module_id("efficiency-module-2").unwrap();
    let nonprod = match design.nonprod {
        NonProdModules::Speed => speed2,
        NonProdModules::Efficiency => eff2,
    };
    let mut layout = Layout::new(design.width, 256);
    let mut recipes: Vec<_> = ACTIVE_30.iter().copied().collect();
    if design.beacons == BeaconMode::Am3One {
        recipes.sort_by_key(|&(recipe, _)| recipe_class(ctx, recipe));
    } else if design.beacons == BeaconMode::AllThree {
        recipes.sort_by_key(|&(recipe, _)| recipe_fluid_bindings(recipe).is_empty());
    }
    let (mut x, mut y) = (6, 6);
    let mut row_height = 0;
    let mut row_machine_count = 0usize;
    let mut current_class = None;
    for (recipe, active) in recipes {
        let rdef = &ctx.catalog.recipes[recipe];
        let category = rdef.category.as_deref().unwrap_or("crafting");
        let machine = default_machine_for_category(category);
        let class = recipe_class(ctx, recipe);
        let placement_class = if design.beacons == BeaconMode::AllThree {
            u8::from(!recipe_fluid_bindings(recipe).is_empty())
        } else {
            class
        };
        if matches!(design.beacons, BeaconMode::Am3One | BeaconMode::AllThree)
            && current_class.is_some_and(|previous| previous != placement_class)
            && x > 6
        {
            x = 6;
            y += row_height + design.vertical_gap;
            row_height = 0;
            row_machine_count = 0;
        }
        current_class = Some(placement_class);
        let pid = ctx.protos.id(machine).unwrap();
        let rid = ctx.recipes.id(recipe).unwrap();
        let slots = ctx.catalog.entity(machine).unwrap().module_slots.unwrap_or(0) as usize;
        let module = if rdef.allow_productivity { prod2 } else { nonprod };
        let modules = vec![module; slots];
        let reference_speed = if !rdef.allow_productivity {
            2.2
        } else if slots == 3 {
            0.7
        } else {
            0.6
        };
        let own_speed = if !rdef.allow_productivity && design.nonprod == NonProdModules::Efficiency {
            1.0
        } else {
            reference_speed
        };
        let beacon_count: f64 = match design.beacons {
            BeaconMode::None => 0.0,
            BeaconMode::AllOne => 1.0,
            BeaconMode::AllTwo => 2.0,
            BeaconMode::AllThree if recipe_fluid_bindings(recipe).is_empty() => 3.0,
            BeaconMode::AllThree => 2.0,
            BeaconMode::Am3One if class == 1 => 1.0,
            BeaconMode::Am3One => 0.0,
        };
        let speedup = (own_speed + 0.9 * beacon_count.sqrt()) / reference_speed;
        let scaled_active = active * design.target_spm / 30.0;
        let count = ((scaled_active / speedup) - 1e-9).ceil().max(1.0) as usize;
        let (fw, fh) = ctx.protos.get(pid).size(NORTH);
        for _ in 0..count {
            if x + fw + 6 > layout.width {
                x = 6;
                y += row_height + design.vertical_gap;
                row_height = 0;
                row_machine_count = 0;
            }
            layout
                .insert(
                    ctx.protos,
                    EntitySpec::new(pid, x, y, NORTH)
                        .with_recipe(rid)
                        .with_modules(&modules),
                )
                .unwrap();
            row_height = row_height.max(fh);
            let paired = design.beacons == BeaconMode::AllOne
                || (design.beacons == BeaconMode::Am3One && class == 1);
            let gap = if paired && row_machine_count % 2 == 0 {
                design.horizontal_gap
            } else if paired {
                1
            } else if design.beacons == BeaconMode::Am3One {
                design.horizontal_gap.min(2)
            } else {
                design.horizontal_gap
            };
            x += fw + gap;
            row_machine_count += 1;
        }
    }
    if !design.beacon_labs && x > 6 {
        y += row_height + design.vertical_gap;
        x = 6;
        row_height = 0;
        row_machine_count = 0;
    }
    let lab = ctx.protos.id("lab").unwrap();
    for _ in 0..design.labs {
        if x + 9 > layout.width {
            x = 6;
            y += row_height + design.vertical_gap;
            row_height = 0;
            row_machine_count = 0;
        }
        layout
            .insert(
                ctx.protos,
                EntitySpec::new(lab, x, y, NORTH).with_modules(&[prod2, prod2]),
            )
            .unwrap();
        row_height = row_height.max(3);
        let paired = design.beacons == BeaconMode::AllOne;
        let gap = if paired && row_machine_count % 2 == 0 {
            design.horizontal_gap
        } else if paired {
            1
        } else if design.beacons == BeaconMode::Am3One {
            design.horizontal_gap.min(2)
        } else {
            design.horizontal_gap
        };
        x += 3 + gap;
        row_machine_count += 1;
    }

    if design.anneal > 0 {
        if let Some((problem, _)) = build_routing_problem_for_layout(
            &layout,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            AllowedModes::default(),
        ) {
            anneal_topology(
                &mut layout,
                &problem,
                design.beacon_labs,
                design.anneal,
                ctx.seed ^ design.seed,
            );
        }
    }
    add_beacons(ctx, &mut layout, design);
    let max_bottom = layout
        .ids()
        .map(|id| layout.rect(ctx.protos, id).y1)
        .max()
        .unwrap_or(1);
    layout.height = max_bottom + 6;
    layout
}

fn crop_margins(layout: &mut Layout, protos: &ProtoTable) {
    let Some(first) = layout.ids().next() else {
        return;
    };
    let first_rect = layout.rect(protos, first);
    let (mut min_x, mut min_y) = (first_rect.x0, first_rect.y0);
    let (mut max_x, mut max_y) = (first_rect.x1, first_rect.y1);
    for id in layout.ids() {
        let r = layout.rect(protos, id);
        min_x = min_x.min(r.x0);
        min_y = min_y.min(r.y0);
        max_x = max_x.max(r.x1);
        max_y = max_y.max(r.y1);
    }
    if min_x == 0 && min_y == 0 && max_x == layout.width && max_y == layout.height {
        return;
    }
    let ids: Vec<_> = layout.ids().collect();
    for id in ids {
        let (x, y) = layout.pos(id);
        layout.set_pos(id, x - min_x, y - min_y).unwrap();
    }
    layout.width = max_x - min_x;
    layout.height = max_y - min_y;
}

fn synthesize_design(ctx: &SynthContext<'_>, design: Design) -> Option<SynthCandidate> {
    let mut best: Option<(f64, SynthCandidate)> = None;
    let attempts = if design.label == "am3-hybrid-mega" { 6 } else { 4 };
    for attempt in 0..attempts {
        let mut trial = design;
        trial.seed = design.seed + attempt * 23;
        if design.label == "am3-hybrid-mega" && attempt >= 2 {
            trial.vertical_gap = 7;
        }
        let base = build_design(ctx, trial);
        let (problem, target_spm) = build_routing_problem_for_layout(
            &base,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            AllowedModes::default(),
        )?;
        eprintln!(
            "kimi {}: {}x{} {} seeds, LP {:.1} SPM, routing",
            design.label,
            base.width,
            base.height,
            base.len(),
            target_spm
        );
        let uncropped = ProductionRouter.route(&problem).layout;
        let mut routed = uncropped.clone();
        crop_margins(&mut routed, ctx.protos);
        let cropped = routed.width != uncropped.width || routed.height != uncropped.height;
        let mut grade = verify_and_evaluate_factory(
            design.label,
            &routed,
            ctx.catalog,
            ctx.protos,
            ctx.recipes,
            ctx.min_spm,
        );
        if !grade.valid && cropped {
            routed = uncropped;
            grade = verify_and_evaluate_factory(
                design.label,
                &routed,
                ctx.catalog,
                ctx.protos,
                ctx.recipes,
                ctx.min_spm,
            );
        }
        eprintln!(
            "kimi {}: valid={} spm={:.1} MW={:.1} ms={:.3} objectives=({:.2},{:.1},{:.1}) {:?}",
            design.label,
            grade.valid,
            grade.effective_spm,
            grade.total_power_mw,
            grade.incremental_ms_per_tick,
            grade.spm_per_1000_tiles,
            grade.spm_per_gw,
            grade.spm_per_inc_ms,
            grade.violations
        );
        if grade.valid {
            let score = grade.spm_per_1000_tiles / 12.0
                + grade.spm_per_gw / 350.0
                + grade.spm_per_inc_ms / 800.0;
            if best.as_ref().map_or(true, |(best_score, _)| score > *best_score) {
                best = Some((
                    score,
                    SynthCandidate {
                        label: design.label.to_string(),
                        layout: routed,
                    },
                ));
            }
        }
        if target_spm < ctx.min_spm || (design.anneal == 0 && grade.valid) {
            break;
        }
    }
    best.map(|(_, candidate)| candidate)
}

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "kimi_max"
    }

    fn approach(&self) -> &'static str {
        "Flow-balanced sizing, topology annealing, selective beacons, and physically verified Pareto search"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let anneal = if ctx.budget_secs >= 40.0 { 30_000 } else { 8_000 };
        let bases = [
            Design {
                label: "am3-hybrid-eff",
                width: 88,
                horizontal_gap: 3,
                vertical_gap: 3,
                labs: 13,
                target_spm: 35.1,
                nonprod: NonProdModules::Efficiency,
                beacons: BeaconMode::Am3One,
                beacon_labs: false,
                anneal: 0,
                seed: 1,
            },
            Design {
                label: "annealed-eff",
                width: 92,
                horizontal_gap: 1,
                vertical_gap: 3,
                labs: 13,
                target_spm: 35.1,
                nonprod: NonProdModules::Efficiency,
                beacons: BeaconMode::None,
                beacon_labs: true,
                anneal,
                seed: 2,
            },
            Design {
                label: "annealed-speed",
                width: 92,
                horizontal_gap: 1,
                vertical_gap: 3,
                labs: 13,
                target_spm: 35.1,
                nonprod: NonProdModules::Speed,
                beacons: BeaconMode::None,
                beacon_labs: true,
                anneal,
                seed: 3,
            },
            Design {
                label: "one-beacon",
                width: 84,
                horizontal_gap: 3,
                vertical_gap: 3,
                labs: 6,
                target_spm: 34.0,
                nonprod: NonProdModules::Speed,
                beacons: BeaconMode::AllOne,
                beacon_labs: true,
                anneal,
                seed: 4,
            },
            Design {
                label: "two-beacon-dense",
                width: 84,
                horizontal_gap: 3,
                vertical_gap: 3,
                labs: 5,
                target_spm: 40.0,
                nonprod: NonProdModules::Speed,
                beacons: BeaconMode::AllTwo,
                beacon_labs: true,
                anneal,
                seed: 5,
            },
            Design {
                label: "three-beacon-ups",
                width: 84,
                horizontal_gap: 3,
                vertical_gap: 5,
                labs: 5,
                target_spm: 40.0,
                nonprod: NonProdModules::Speed,
                beacons: BeaconMode::AllThree,
                beacon_labs: true,
                anneal: 0,
                seed: 7,
            },
            Design {
                label: "balanced-roomy",
                width: 120,
                horizontal_gap: 4,
                vertical_gap: 5,
                labs: 13,
                target_spm: 35.1,
                nonprod: NonProdModules::Efficiency,
                beacons: BeaconMode::None,
                beacon_labs: false,
                anneal: 0,
                seed: 6,
            },
        ];
        let mut designs = Vec::new();
        for design in bases {
            let scalable = matches!(
                design.beacons,
                BeaconMode::Am3One | BeaconMode::AllOne | BeaconMode::AllTwo | BeaconMode::AllThree
            );
            if design.beacons == BeaconMode::Am3One
                || (ctx.budget_secs < 40.0
                    && matches!(
                        design.beacons,
                        BeaconMode::AllOne | BeaconMode::AllTwo | BeaconMode::AllThree
                    ))
            {
                designs.push(design);
            }
            if ctx.budget_secs >= 40.0 && scalable {
                let lab_rate = match design.beacons {
                    BeaconMode::None | BeaconMode::Am3One => 2.8,
                    BeaconMode::AllOne => 3.5 * 1.7,
                    BeaconMode::AllTwo => 3.5 * (0.8 + 0.9 * 2.0f64.sqrt()),
                    BeaconMode::AllThree => 3.5 * (0.8 + 0.9 * 3.0f64.sqrt()),
                };
                for (level, multiplier) in [(3u64, 3.0), (9, 9.0)] {
                    if level == 3 && design.beacons != BeaconMode::Am3One {
                        continue;
                    }
                    let mut scaled = design;
                    scaled.label = match (design.label, level) {
                        ("am3-hybrid-eff", 3) => "am3-hybrid-large",
                        ("am3-hybrid-eff", 9) => "am3-hybrid-mega",
                        ("one-beacon", 9) => "one-beacon-mega",
                        ("two-beacon-dense", 9) => "two-beacon-mega",
                        ("three-beacon-ups", 9) => "three-beacon-mega",
                        _ => unreachable!(),
                    };
                    scaled.target_spm *= multiplier;
                    scaled.width = match (design.beacons, level) {
                        (BeaconMode::Am3One, 3) => 140,
                        (BeaconMode::Am3One, 9) => 220,
                        (_, 9) => 200,
                        _ => unreachable!(),
                    };
                    scaled.vertical_gap = match design.beacons {
                        BeaconMode::Am3One | BeaconMode::AllThree => 5,
                        _ => 4,
                    };
                    scaled.anneal /= match level {
                        3 => 2,
                        9 => 3,
                        _ => 4,
                    };
                    scaled.seed += (level / 3) * 100;
                    scaled.labs = (scaled.target_spm / lab_rate).ceil() as usize;
                    designs.push(scaled);
                }
            }
        }
        let mut out = Vec::new();
        let started = std::time::Instant::now();
        for design in designs {
            if started.elapsed().as_secs_f64() > ctx.budget_secs * 0.82 {
                break;
            }
            if let Some(candidate) = synthesize_design(ctx, design) {
                out.push(candidate);
            }
        }
        out
    }
}
