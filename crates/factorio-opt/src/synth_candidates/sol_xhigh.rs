//! Catalog-sized production graphs and a geometry/transport search for Nauvis.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use factorio_eval::beacon::LAB_SPEED_RESEARCH_BONUS_L6;
use factorio_eval::bridge::is_fluid_name;
use factorio_eval::flow::{solve_flow, FlowProblem, MachineGroup, ObjectiveSpec};
use factorio_layout::layout::{Net, NetKind, RecipeId};
use factorio_layout::proto::world_port;
use factorio_layout::IncrementalLayout;
use factorio_layout::{EntityId, EntitySpec, Layout, Modules, ProtoId, Rect, Role};
use rand::prelude::*;
use rand_chacha::ChaCha8Rng;
use rayon::prelude::*;

use crate::router::{AllowedModes, FreeFormRouter, ItemFlowDemand, RoutingProblem};
use crate::synth::{
    build_routing_problem_for_layout, default_machine_for_category, dominates_3d,
    normalized_hypervolume_3d, recipe_fluid_bindings, verify_and_evaluate_factory,
    FreeFormSynthesizer, SynthCandidate, SynthContext, PRODUCED_SCIENCE_PACKS,
};
use crate::ProductionRouter;

pub struct Candidate;

#[derive(Clone)]
struct Recipe {
    id: RecipeId,
    proto: ProtoId,
    slots: usize,
    prod: bool,
    crafts_per_pack: f64,
    base_rate: f64,
    ports: usize,
}

struct Design<'a, 'b> {
    ctx: &'a SynthContext<'b>,
    stop: Instant,
    recipes: Vec<Recipe>,
    affinity: Vec<Vec<f64>>,
    modules: [u8; 3], // productivity, speed, efficiency
    lab: ProtoId,
    beacon: ProtoId,
    profile: Vec<f64>,
}

impl<'a, 'b> Design<'a, 'b> {
    fn new(ctx: &'a SynthContext<'b>, stop: Instant) -> Option<Self> {
        let mut all = Vec::new();
        for (i, r) in ctx.recipes.recipes.iter().enumerate() {
            // A single oil topology fixes the oil multiproduct balance. Spare light oil
            // is cracked; all heavy oil not used in lubricant is cracked too.
            if r.name == "basic-oil-processing"
                || r.name.starts_with("solid-fuel-")
                || r.name == "rocket-fuel"
                || r.name.ends_with("-module-2")
            {
                continue;
            }
            let name = default_machine_for_category(&r.category);
            let e = ctx.catalog.entity(name)?;
            all.push(Recipe {
                id: i as RecipeId,
                proto: ctx.protos.id(name)?,
                slots: e.module_slots.unwrap_or(0) as usize,
                prod: r.productivity_eligible,
                crafts_per_pack: 0.0,
                base_rate: e.crafting_speed.unwrap_or(1.0) / r.energy_seconds,
                ports: recipe_fluid_bindings(&r.name).len(),
            });
        }
        let flow = solve_flow(&FlowProblem {
            recipes: ctx.recipes.recipes.clone(),
            groups: all
                .iter()
                .map(|r| MachineGroup {
                    recipe_index: r.id as usize,
                    machine_count: 1.0,
                    crafts_per_second_per_machine: 1e4,
                    productivity: if r.prod { r.slots as f64 * 0.06 } else { 0.0 },
                })
                .collect(),
            supplies: factorio_eval::nauvis_benchmark_supplies(1e9, 1e9, 1e9, 1e9),
            objective: ObjectiveSpec {
                produced_items: PRODUCED_SCIENCE_PACKS
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                imported_items: vec!["space-science-pack".into()],
            },
            sink_rate_cap_per_s: Some(1.0),
            transport_caps: vec![],
        })
        .ok()?;
        if flow.spm < 59.99 {
            return None;
        }
        for (r, g) in all.iter_mut().zip(flow.groups) {
            r.crafts_per_pack = g.rate_crafts_per_s;
        }
        all.retain(|r| r.crafts_per_pack > 1e-7);

        let mut affinity = vec![vec![0.0; all.len()]; all.len()];
        for (i, r) in all.iter().enumerate() {
            let def = ctx.recipes.get(r.id)?;
            for (item, amount) in &def.ingredients {
                for (j, other) in all.iter().enumerate() {
                    if i != j
                        && ctx
                            .recipes
                            .get(other.id)?
                            .results
                            .iter()
                            .any(|(x, _)| x == item)
                    {
                        let weight = if is_fluid_name(item) {
                            2.2
                        } else {
                            0.8 + (amount * r.crafts_per_pack).sqrt()
                        };
                        affinity[i][j] += weight;
                        affinity[j][i] += weight;
                    }
                }
            }
        }
        Some(Self {
            ctx,
            stop,
            recipes: all,
            affinity,
            modules: [
                ctx.protos.module_id("productivity-module-2")?,
                ctx.protos.module_id("speed-module-2")?,
                ctx.protos.module_id("efficiency-module-2")?,
            ],
            lab: ctx.protos.id("lab")?,
            beacon: ctx.protos.id("beacon")?,
            profile: ctx.catalog.entity("beacon")?.profile.clone(),
        })
    }

    fn speed_bonus(&self, count: usize, speed_modules: usize) -> f64 {
        if count == 0 {
            return 0.0;
        }
        let profile = self
            .profile
            .get(count - 1)
            .copied()
            .unwrap_or_else(|| 1.0 / (count as f64).sqrt());
        0.45 * profile * speed_modules as f64
    }

    fn modules(&self, r: &Recipe, speed: usize) -> Modules {
        let mut a = [self.modules[0]; 4];
        if !r.prod {
            for (i, m) in a.iter_mut().enumerate().take(r.slots) {
                *m = self.modules[if i < speed { 1 } else { 2 }];
            }
        }
        Modules::from_slice(&a[..r.slots])
    }

    fn capacity(&self, r: &Recipe, speed: usize, slot: Site) -> f64 {
        let own = if r.prod {
            -(r.slots as f64) * 0.10
        } else {
            speed.min(r.slots) as f64 * 0.30
        };
        r.base_rate * (1.0 + own + self.speed_bonus(slot.beacons, slot.speed))
    }
}

#[derive(Clone, Copy, Default)]
struct Site {
    x: i32,
    y: i32,
    beacons: usize,
    speed: usize,
}

#[derive(Clone, Copy)]
struct Knobs {
    target: f64,
    dx: i32,
    dy: i32,
    aspect: f64,
    fill: f64,
    beacon_speed: usize,
    lab_rows: usize,
    own_speed: usize,
    rim: i32,
    compact: f64,
    transport: u8,
}

impl Knobs {
    fn sample(ctx: &SynthContext<'_>, attempt: usize, rng: &mut ChaCha8Rng) -> Self {
        let style = attempt % 8;
        let target = ctx.min_spm
            * [1.10, 1.18, 1.25, 2.05, 1.42, 2.45, 2.8, 3.2][style]
            * rng.gen_range(0.95..1.16);
        Self {
            target,
            dx: if style == 1 {
                rng.gen_range(7..=9)
            } else if style >= 4 && rng.gen_bool(0.60) {
                6
            } else {
                rng.gen_range(5..=7)
            },
            dy: if style == 1 {
                rng.gen_range(7..=9)
            } else if style >= 4 && rng.gen_bool(0.70) {
                6
            } else {
                rng.gen_range(6..=7)
            },
            aspect: rng.gen_range(0.9..1.75),
            fill: [0.0, 0.12, 0.0, 0.48, 0.21, 0.74, 0.33, 0.83][style] * rng.gen_range(0.74..=1.0),
            beacon_speed: [0, 2, 0, 1, 1, 2, 1, 2][style],
            lab_rows: [0, 0, 0, 1, 0, 2, 1, 2][style],
            own_speed: [0, 3, 1, 1, 0, 4, 2, 3][style],
            rim: rng.gen_range(3..=5),
            compact: rng.gen_range(0.27..0.72),
            transport: match (attempt / 8 + style) % 16 {
                1 | 6 | 10 => 2,
                9 if target < 45.0 => 3,
                0 | 7 | 13 => 1,
                _ => 0,
            },
        }
    }

    fn mutate(mut self, ctx: &SynthContext<'_>, rng: &mut ChaCha8Rng) -> Self {
        match rng.gen_range(0..8) {
            0 => {
                self.target = (self.target * rng.gen_range(0.84..1.18))
                    .clamp(ctx.min_spm * 1.02, ctx.min_spm * 4.5)
            }
            1 => self.dx = (self.dx + rng.gen_range(-1..=1)).clamp(5, 9),
            2 => self.dy = (self.dy + rng.gen_range(-1..=1)).clamp(6, 9),
            3 => self.aspect = (self.aspect * rng.gen_range(0.8..1.25)).clamp(0.65, 2.5),
            4 => self.fill = (self.fill + rng.gen_range(-0.23..0.20)).clamp(0.0, 1.0),
            5 => {
                self.own_speed =
                    (self.own_speed as i32 + rng.gen_range(-1..=1)).clamp(0, 4) as usize
            }
            6 => {
                self.lab_rows = (self.lab_rows as i32 + rng.gen_range(-1..=1)).clamp(0, 2) as usize
            }
            _ => self.rim = (self.rim + rng.gen_range(-1..=1)).clamp(2, 6),
        }
        self
    }
}

struct Placement {
    layout: Layout,
    lab_heads: Vec<(EntityId, usize)>,
}

fn intersects_any(rect: Rect, rects: &[Rect]) -> bool {
    rects.iter().any(|r| rect.intersects(r))
}

fn place(d: &Design<'_, '_>, k: Knobs, rng: &mut ChaCha8Rng) -> Option<Placement> {
    let p = d.ctx.protos;
    let n = d.recipes.len();
    let empty = usize::MAX;
    let target = k.target * (1.0 / 60.0);
    let estimated = d
        .recipes
        .iter()
        .map(|r| {
            let speed = if r.prod {
                1.0 - 0.1 * r.slots as f64
            } else {
                1.0 + 0.30 * k.own_speed.min(r.slots) as f64
            };
            let beacon = d.speed_bonus(
                (k.fill * 3.0).round() as usize,
                (k.fill * 3.0).round() as usize * k.beacon_speed,
            );
            (target * r.crafts_per_pack / (r.base_rate * (speed + beacon)))
                .ceil()
                .max(1.0)
        })
        .sum::<f64>();
    let cols = ((estimated * k.aspect).sqrt().ceil() as i32).max(5);
    let rows = (estimated as i32 / cols + 1).max(4) + 3;
    let mut sites = Vec::new();
    let mut nodes = Vec::new();
    let mut anchors = Vec::new();
    for y in 0..rows - 1 {
        for x in 0..cols - 1 {
            if rng.gen::<f64>() < k.fill {
                anchors.push(Rect::new(k.rim + x * k.dx + 3, k.rim + y * k.dy + 3, 3, 3));
            }
        }
    }
    let center = (cols / 2, rows / 2 - 1);
    for y in 0..rows {
        for x in 0..cols {
            let (sx, sy) = (k.rim + x * k.dx, k.rim + y * k.dy);
            let rect = Rect::new(sx, sy, 3, 3);
            let beacons = anchors
                .iter()
                .filter(|a| a.expand(3).intersects(&rect))
                .count();
            sites.push(Site {
                x: sx,
                y: sy,
                beacons,
                speed: beacons * k.beacon_speed,
            });
            nodes.push(
                ((x - center.0).abs() + (y - center.1).abs()) as f64 + rng.gen_range(0.0..0.8),
            );
        }
    }

    let mut assign = vec![empty; sites.len()];
    let mut capacities = vec![0.0; n];
    let mut order: Vec<_> = (0..n).collect();
    order.shuffle(rng);
    // Larger footprints and higher fan-out get first choice of off-grid access.
    order.sort_by_key(|&i| {
        (
            std::cmp::Reverse(p.get(d.recipes[i].proto).width),
            std::cmp::Reverse(d.recipes[i].ports),
        )
    });
    for i in order {
        let r = &d.recipes[i];
        let (w, h) = p.get(r.proto).size(0);
        let need = target * r.crafts_per_pack;
        while capacities[i] < need - 1e-9 {
            let (j, _) = sites
                .iter()
                .enumerate()
                .filter(|&(j, s)| {
                    assign[j] == empty
                        && (w == 3 || !intersects_any(Rect::new(s.x, s.y, w, h), &anchors))
                })
                .map(|(j, s)| {
                    let cap = d.capacity(r, k.own_speed, *s);
                    let cap_gain = cap.min(need - capacities[i]);
                    let score = cap_gain / (need - capacities[i]) * 2.4
                        - nodes[j] * 0.12
                        - s.beacons as f64 * 0.025
                        + if w > 3 && j >= sites.len() - cols as usize {
                            0.30
                        } else {
                            0.0
                        };
                    (j, score)
                })
                .max_by(|a, b| a.1.total_cmp(&b.1))?;
            assign[j] = i;
            let mut s = sites[j];
            if w != 3 {
                s.beacons = anchors
                    .iter()
                    .filter(|a| a.expand(3).intersects(&Rect::new(s.x, s.y, w, h)))
                    .count();
                s.speed = s.beacons * k.beacon_speed;
                sites[j] = s;
            }
            capacities[i] += d.capacity(r, k.own_speed, s);
        }
    }

    let mut live = assign
        .iter()
        .enumerate()
        .filter_map(|(i, &r)| (r != empty).then_some(i))
        .collect::<Vec<_>>();
    let mut used: Vec<_> = live.iter().map(|&j| (j, assign[j])).collect();
    // Remove redundant machines before annealing. Use the same exact capacity target
    // when accepting recipe swaps between unlike beacon environments.
    used.shuffle(rng);
    for (j, i) in used {
        let cap = d.capacity(&d.recipes[i], k.own_speed, sites[j]);
        if capacities[i] - cap >= target * d.recipes[i].crafts_per_pack - 1e-9 {
            capacities[i] -= cap;
            assign[j] = empty;
        }
    }
    live.retain(|&j| assign[j] != empty);
    let fit = |a: usize, b: usize| {
        let sa = sites[a];
        let sb = sites[b];
        let dx = (sa.x - sb.x).abs();
        let dy = (sa.y - sb.y).abs();
        let adjacent = (dx == 0 && [4, 6].contains(&dy)) || (dy == 0 && [4, 6].contains(&dx));
        (1.0 + (dx + dy) as f64 / 6.0).ln() - if adjacent { 0.45 } else { 0.0 }
    };
    let mut iter = 0;
    let steps = live.len() * 75;
    while iter < steps {
        iter += 1;
        if iter % 256 == 0 && Instant::now() >= d.stop {
            return None;
        }
        let a = live[rng.gen_range(0..live.len())];
        let b = if rng.gen_bool(0.82) {
            live[rng.gen_range(0..live.len())]
        } else {
            rng.gen_range(0..sites.len())
        };
        let (i, j) = (assign[a], assign[b]);
        if i == j
            || p.get(d.recipes[i].proto).width != 3
            || (j != empty && p.get(d.recipes[j].proto).width != 3)
        {
            continue;
        }
        let ca = capacities[i] - d.capacity(&d.recipes[i], k.own_speed, sites[a])
            + d.capacity(&d.recipes[i], k.own_speed, sites[b]);
        if ca < target * d.recipes[i].crafts_per_pack - 1e-9 {
            continue;
        }
        let mut cb = 0.0;
        if j != empty {
            cb = capacities[j] - d.capacity(&d.recipes[j], k.own_speed, sites[b])
                + d.capacity(&d.recipes[j], k.own_speed, sites[a]);
            if cb < target * d.recipes[j].crafts_per_pack - 1e-9 {
                continue;
            }
        }
        let old_new = live
            .iter()
            .filter(|&&q| q != a && q != b)
            .map(|&q| {
                let w = d.affinity[i][assign[q]]
                    - if j == empty {
                        0.0
                    } else {
                        d.affinity[j][assign[q]]
                    };
                if w == 0.0 {
                    0.0
                } else {
                    w * (fit(b, q) - fit(a, q))
                }
            })
            .sum::<f64>()
            + if j == empty {
                (nodes[b] - nodes[a]) * k.compact
            } else {
                0.0
            };
        let temp = 0.85 * (1.0 - iter as f64 / steps as f64).powi(2) + 0.016;
        if old_new < 0.0 || rng.gen::<f64>() < (-old_new / temp).exp() {
            assign.swap(a, b);
            capacities[i] = ca;
            if j == empty {
                *live.iter_mut().find(|q| **q == a)? = b;
            } else {
                capacities[j] = cb;
            }
        }
    }

    // Drop the initial lattice: translate individual footprints, retaining
    // their recipe capacity and a one-tile perimeter for arms or sockets.
    let bounds = |j: usize, s: Site| {
        let (w, h) = p.get(d.recipes[assign[j]].proto).size(0);
        Rect::new(s.x, s.y, w, h)
    };
    let board_center = Site {
        x: k.rim + center.0 * k.dx,
        y: k.rim + center.1 * k.dy,
        ..Site::default()
    };
    let distance = |a: Site, b: Site| (a.x - b.x).abs() + (a.y - b.y).abs();
    for _ in 0..2 {
        live.shuffle(rng);
        for &j in &live {
            let i = assign[j];
            let recipe = &d.recipes[i];
            // Fluid-only pins are routed most reliably before changing their clearances.
            if recipe.ports > 0 {
                continue;
            }
            let current = sites[j];
            let old_cap = d.capacity(recipe, k.own_speed, current);
            let score = |s: Site| {
                let mut cost = 0.044 * distance(s, board_center) as f64;
                let r = bounds(j, s);
                for &other in &live {
                    let weight = d.affinity[i][assign[other]];
                    if j == other || weight == 0.0 {
                        continue;
                    }
                    let b = bounds(other, sites[other]);
                    let direct = (r.y0 < b.y1
                        && b.y0 < r.y1
                        && (r.x0 - b.x1 == 1 || b.x0 - r.x1 == 1))
                        || (r.x0 < b.x1 && b.x0 < r.x1 && (r.y0 - b.y1 == 1 || b.y0 - r.y1 == 1));
                    cost += weight
                        * (distance(s, sites[other]) as f64 * 0.050
                            - if direct { 0.5 } else { 0.0 });
                }
                cost
            };
            let mut best = (score(current), current, old_cap);
            for (dx, dy) in [
                (-2, 0),
                (-1, 0),
                (1, 0),
                (2, 0),
                (0, -2),
                (0, -1),
                (0, 1),
                (0, 2),
            ] {
                let mut s = Site {
                    x: current.x + dx,
                    y: current.y + dy,
                    ..current
                };
                let r = bounds(j, s);
                if intersects_any(r, &anchors)
                    || live
                        .iter()
                        .any(|&q| q != j && r.intersects(&bounds(q, sites[q]).expand(1)))
                {
                    continue;
                }
                if anchors.iter().any(|a| a.intersects(&r.expand(1))) && k.transport == 2 {
                    continue;
                }
                s.beacons = anchors
                    .iter()
                    .filter(|a| a.expand(3).intersects(&r))
                    .count();
                s.speed = s.beacons * k.beacon_speed;
                let cap = d.capacity(recipe, k.own_speed, s);
                if capacities[i] - old_cap + cap < target * recipe.crafts_per_pack - 1e-9 {
                    continue;
                }
                let fitness = score(s);
                if fitness < best.0 {
                    best = (fitness, s, cap);
                }
            }
            sites[j] = best.1;
            capacities[i] += best.2 - old_cap;
        }
    }
    let machines: Vec<_> = live.iter().map(|&j| bounds(j, sites[j])).collect();
    anchors.retain(|r| intersects_any(r.expand(3), &machines));
    let max_x = machines.iter().chain(&anchors).map(|r| r.x1).max()?;
    let max_y = machines.iter().chain(&anchors).map(|r| r.y1).max()?;
    let shift_x = k.rim - machines.iter().chain(&anchors).map(|r| r.x0).min()?;
    let shift_y = k.rim - machines.iter().chain(&anchors).map(|r| r.y0).min()?;

    let lab_speed =
        (1.0 + LAB_SPEED_RESEARCH_BONUS_L6) * (0.8 + d.speed_bonus(k.lab_rows, 2 * k.lab_rows));
    let labs = (k.target / lab_speed).ceil() as i32;
    let mut w = ((max_x + shift_x + k.rim + 1) / 2) * 2;
    if k.transport == 1 {
        w = w.max(52);
    }
    let mut h = max_y + shift_y + k.rim;
    let mut plant_rows = vec![0i32; h as usize];
    let mut plant_cols = vec![0i32; w as usize];
    // The science sink faces either axis and nests in unused edge space.
    for r in machines.iter().chain(&anchors) {
        for y in r.y0 + shift_y..r.y1 + shift_y {
            plant_rows[y as usize] = plant_rows[y as usize].max(r.x1 + shift_x);
        }
        for x in r.x0 + shift_x..r.x1 + shift_x {
            plant_cols[x as usize] = plant_cols[x as usize].max(r.y1 + shift_y);
        }
    }
    let prod_limit = if k.lab_rows == 2 { 8 } else { 12 };
    let row_pitch = if k.lab_rows == 0 {
        7
    } else {
        6 + 4 * k.lab_rows as i32
    };
    let above = if k.lab_rows == 0 { 0 } else { 4 };
    let below = if k.lab_rows == 2 { 7 } else { 3 };
    let mut best = None;
    for flip in [false, true] {
        let skyline = if flip { &plant_rows } else { &plant_cols };
        for line in 4..=prod_limit.min(labs) {
            let across = 4 * line + 3;
            let tall = above + row_pitch * ((labs - 1) / line) + below;
            for offset in (k.rim + 2..=(skyline.len() as i32 - across).max(k.rim + 2)).step_by(2) {
                let end = (offset + across).min(skyline.len() as i32);
                let foot = skyline[(offset - 2) as usize..end as usize]
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    + 4;
                let w0 = w.max(if flip {
                    foot + tall + k.rim
                } else {
                    offset + across
                });
                let h0 = h.max(if flip {
                    offset + across
                } else {
                    foot + tall + k.rim
                });
                let area = w0 * h0;
                let score = area as f64
                    + rng.gen_range(0.0..75.0)
                    + ((w0 as f64 / h0 as f64).ln().abs() * 100.0);
                if best.map_or(true, |(s, _, _, _, _, _, _)| score < s) {
                    best = Some((score, w0, h0, line, offset, foot + above, flip));
                }
            }
        }
    }
    let (_, bw, bh, line, lab_x, lab_y, flip) = best?;
    w = (bw + 1) & !1;
    h = ((bh + 1) & !1).max(if k.transport == 1 { 52 } else { 0 });
    let mut layout = Layout::new(w, h);
    let mut heads = vec![];
    let lab_arm = p.id("fast-inserter")?;
    let at = |proto, x, y, dir| {
        if flip {
            EntitySpec::new(proto, y, x, if dir == 12 { 0 } else { dir })
        } else {
            EntitySpec::new(proto, x, y, dir)
        }
    };
    for a in 0..labs {
        let x = lab_x + 4 * (a % line);
        let y = lab_y + row_pitch * (a / line);
        let id = layout
            .insert(p, at(d.lab, x, y, 0).with_modules(&[d.modules[0]; 2]))
            .ok()?;
        if a % line == 0 {
            heads.push((id, (labs - a).min(line) as usize));
        } else {
            layout.insert(p, at(lab_arm, x - 1, y + 1, 12)).ok()?;
        }
        if (a % line) % 2 == 0 {
            for dy in [-4, 4].into_iter().take(k.lab_rows) {
                layout
                    .insert(
                        p,
                        at(d.beacon, x + 2, y + dy, 0).with_modules(&[d.modules[1]; 2]),
                    )
                    .ok()?;
            }
        }
    }
    for r in anchors {
        let mods = (0..2)
            .map(|i| d.modules[if i < k.beacon_speed { 1 } else { 2 }])
            .collect::<Vec<_>>();
        layout
            .insert(
                p,
                EntitySpec::new(d.beacon, r.x0 + shift_x, r.y0 + shift_y, 0).with_modules(&mods),
            )
            .ok()?;
    }
    // Choose rotations with accessible outlets; reject bridges between distinct fluid sockets.
    let solids: Vec<_> = layout
        .ids()
        .map(|id| layout.rect(p, id))
        .chain(
            machines
                .iter()
                .map(|r| Rect::new(r.x0 + shift_x, r.y0 + shift_y, r.x1 - r.x0, r.y1 - r.y0)),
        )
        .collect();
    let mut contacts = Vec::<(i32, i32, u16)>::new();
    live.shuffle(rng);
    live.sort_by_key(|&s| std::cmp::Reverse(d.recipes[assign[s]].ports));
    for j in live {
        let r = &d.recipes[assign[j]];
        let s = sites[j];
        let spec = EntitySpec::new(r.proto, s.x + shift_x, s.y + shift_y, 0).with_recipe(r.id);
        let mut spec = EntitySpec {
            modules: d.modules(r, k.own_speed),
            ..spec
        };
        if r.ports > 0 {
            let mut best = None;
            for dir in [0, 4, 8, 12] {
                let mut pins = vec![];
                let mut score = rng.gen_range(0.0..1.8);
                let mut valid = true;
                for &(fb, f) in recipe_fluid_bindings(d.ctx.recipes.name(r.id)?) {
                    let pr = p.get(r.proto);
                    let source = pr.fluid_ports.iter().find(|x| x.fluidbox as usize == fb)?;
                    let port = world_port(pr, source, spec.x, spec.y, dir);
                    let (x, y) = port.target();
                    if x < 0
                        || y < 0
                        || x >= w
                        || y >= h
                        || solids.iter().any(|r| r.contains_tile(x, y))
                    {
                        valid = false;
                        break;
                    }
                    let mut near = 12;
                    for &(a, b, g) in &contacts {
                        let dist = (a - x).abs() + (b - y).abs();
                        if dist <= 1 && f != g {
                            valid = false;
                            break;
                        }
                        if f == g {
                            near = near.min(dist);
                        }
                    }
                    score -= near as f64 * 0.16;
                    if f <= 2 {
                        score -= x.min(y).min(w - 1 - x).min(h - 1 - y) as f64 * 0.12;
                    }
                    let (dx, dy) = factorio_layout::geometry::cardinal_vector(port.dir);
                    if solids.iter().any(|r| r.contains_tile(x + dx, y + dy)) {
                        score -= 2.3;
                    }
                    pins.push((x, y, f));
                }
                if valid && best.as_ref().map_or(true, |&(q, _, _)| score > q) {
                    best = Some((score, dir, pins));
                }
            }
            let (_, dir, pins) = best?;
            spec.dir = dir;
            contacts.extend(pins);
        }
        layout.insert(p, spec).ok()?;
    }
    Some(Placement {
        layout,
        lab_heads: heads,
    })
}

fn candidate(
    d: &Design<'_, '_>,
    k: Knobs,
    serial: usize,
    rng: &mut ChaCha8Rng,
) -> Option<(SynthCandidate, [f64; 3])> {
    if Instant::now() >= d.stop {
        return None;
    }
    let Placement { layout, lab_heads } = place(d, k, rng)?;
    let (mut problem, spm) = build_routing_problem_for_layout(
        &layout,
        d.ctx.catalog,
        d.ctx.protos,
        d.ctx.recipes,
        AllowedModes {
            bots: k.transport == 1,
            ..AllowedModes::default()
        },
    )?;
    if spm < d.ctx.min_spm || Instant::now() >= d.stop {
        return None;
    }
    let plumbed = (0..3).find_map(|retry| {
        if Instant::now() >= d.stop {
            return None;
        }
        Pipes::new(&problem, d.stop).route(&problem, serial + retry * 733, retry < 2)
    });
    if let Some(layout) = plumbed {
        problem.base_layout = layout;
        problem.fluid_demands.clear();
    } else if k.transport >= 2 {
        let plumbed = pipe_fallback(&mut problem)?;
        problem.base_layout = plumbed;
        problem.fluid_demands.clear();
    }
    if Instant::now() >= d.stop {
        return None;
    }
    let routed = if k.transport == 2 {
        route_spines(d, &mut problem, &lab_heads, spm, serial)?
    } else if k.transport == 3 {
        if Instant::now() + Duration::from_millis(1500) >= d.stop {
            return None;
        }
        assign_point_to_point(d, &mut problem, &lab_heads, spm, serial)?;
        ProductionRouter.route(&problem).layout
    } else {
        // The shared router is not interruptible. Avoid launching its long
        // belt rip-up passes late in the wall-clock budget.
        if Instant::now() + Duration::from_millis(1200) >= d.stop {
            return None;
        }
        for dem in &mut problem.item_demands {
            if PRODUCED_SCIENCE_PACKS.contains(&dem.item.as_str())
                || dem.item == "space-science-pack"
            {
                dem.consumers = lab_heads.iter().map(|&(id, _)| id).collect();
            }
        }
        problem.item_demands.sort_by(|a, b| {
            let aa = a.required_ips * rng_weight(&a.item, serial);
            let bb = b.required_ips * rng_weight(&b.item, serial);
            bb.total_cmp(&aa)
        });
        ProductionRouter.route(&problem).layout
    };
    let label = format!(
        "{}{}-{:04}",
        ["belt", "hybrid", "spine", "pairs"][k.transport as usize],
        k.beacon_speed,
        serial
    );
    grade_layout(d, label, routed, serial)
}

fn grade_layout(
    d: &Design<'_, '_>,
    label: String,
    routed: Layout,
    serial: usize,
) -> Option<(SynthCandidate, [f64; 3])> {
    if Instant::now() >= d.stop {
        return None;
    }
    let grade = verify_and_evaluate_factory(
        &label,
        &routed,
        d.ctx.catalog,
        d.ctx.protos,
        d.ctx.recipes,
        d.ctx.min_spm,
    );
    if !grade.valid {
        if debug_sample(serial) {
            eprintln!(
                "{label} {}x{} {:.1} {:.0}/{:.0}/{:.0} {:?}",
                routed.width,
                routed.height,
                grade.raw_lp_spm,
                grade.di_ips,
                grade.belt_ips,
                grade.bot_ips,
                grade.violations
            );
        }
        return None;
    }
    Some((
        SynthCandidate {
            label,
            layout: routed,
        },
        [
            grade.spm_per_1000_tiles,
            grade.spm_per_gw,
            grade.spm_per_inc_ms,
        ],
    ))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Tile(i32, i32);

impl Tile {
    fn step(self, d: u8, n: i32) -> Self {
        let (x, y) = factorio_layout::geometry::cardinal_vector(d);
        Self(self.0 + x * n, self.1 + y * n)
    }

    fn distance(self, b: Self) -> i32 {
        (self.0 - b.0).abs() + (self.1 - b.1).abs()
    }
}

const DIRS: [u8; 4] = [0, 4, 8, 12];
const LINE_RATE: f64 = 21.0; // Safe even if every producer loads the same lane.
const ARM_RATE: f64 = 12.0; // Leave headroom for belt pickup, not just swings.

#[derive(Clone, Copy)]
struct Dock {
    tile: Tile,
    arm: Option<(Tile, u8)>,
}

#[derive(Clone, Copy, Default)]
struct Cell {
    busy: bool,
    blocked: bool,
    belt: Option<(u8, bool)>, // direction and underground status
    tunnel: u8,
}

#[derive(Clone, Copy, Default)]
struct Visit {
    cost: i32,
    prior: usize,
    step: u8, // 0 for surface, 2..=9 for a tunnel
}

struct BeltBoard<'a> {
    p: &'a factorio_layout::ProtoTable,
    layout: Layout,
    cells: Vec<Cell>,
    visits: Vec<Visit>,
    stop: Instant,
}

impl<'a> BeltBoard<'a> {
    fn new(p: &'a factorio_layout::ProtoTable, layout: Layout, stop: Instant) -> Self {
        let mut cells = vec![Cell::default(); (layout.width * layout.height) as usize];
        for id in layout.ids() {
            for (x, y) in layout.rect(p, id).tiles() {
                cells[(y * layout.width + x) as usize].busy = true;
            }
        }
        let visits = vec![Visit::default(); cells.len() * 5];
        Self {
            p,
            layout,
            cells,
            visits,
            stop,
        }
    }

    fn index(&self, q: Tile) -> Option<usize> {
        let (w, h) = (self.layout.width, self.layout.height);
        (q.0 >= 0 && q.1 >= 0 && q.0 < w && q.1 < h).then(|| (q.1 * w + q.0) as usize)
    }

    fn tile(&self, idx: usize) -> Tile {
        let w = self.layout.width;
        Tile(idx as i32 % w, idx as i32 / w)
    }

    fn edge(&self, q: Tile) -> i32 {
        q.0.min(q.1)
            .min(self.layout.width - 1 - q.0)
            .min(self.layout.height - 1 - q.1)
    }

    fn free(&self, q: Tile) -> bool {
        self.index(q).is_some_and(|i| !self.cells[i].busy)
    }

    fn belt_free(&self, q: Tile) -> bool {
        self.index(q)
            .is_some_and(|i| !self.cells[i].busy && !self.cells[i].blocked)
    }

    fn center(&self, id: EntityId) -> Tile {
        let r = self.layout.rect(self.p, id);
        Tile((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2)
    }

    fn docks(&self, id: EntityId, outlet: bool) -> Vec<Dock> {
        let r = self.layout.rect(self.p, id);
        let mut out = Vec::with_capacity(12);
        for (x, y) in r.tiles() {
            for d in DIRS {
                let a = Tile(x, y).step(d, 1);
                let tile = a.step(d, 1);
                if self.free(a) && self.index(tile).is_some() {
                    out.push(Dock {
                        tile,
                        arm: Some((a, if outlet { d ^ 8 } else { d })),
                    });
                }
            }
        }
        out
    }

    fn add(&mut self, name: &str, tile: Tile, dir: u8, tag: u32) -> EntityId {
        let i = self.index(tile).unwrap();
        debug_assert!(!self.cells[i].busy);
        self.cells[i].busy = true;
        let mut s = EntitySpec::new(self.p.id(name).unwrap(), tile.0, tile.1, dir);
        s.tag = tag;
        self.layout.insert(self.p, s).unwrap()
    }

    fn arm(&mut self, dock: Dock, rate: f64) {
        if let Some((a, d)) = dock.arm {
            let kind = if rate <= 1.4 {
                "inserter"
            } else if rate <= 4.0 {
                "fast-inserter"
            } else {
                "bulk-inserter"
            };
            self.add(kind, a, d, 0);
        }
    }

    fn reserve(&mut self, arm: Option<(Tile, u8)>, busy: bool) {
        if let Some((a, _)) = arm {
            let i = self.index(a).unwrap();
            self.cells[i].busy = busy;
        }
    }

    // A directed A* state includes arrival direction. Tunnel edges include the
    // compulsory straight exit step, so the next state can legally turn.
    fn connect(
        &mut self,
        starts: &[Dock],
        goal: Tile,
        continuation: Option<u8>,
        merge: Option<u8>,
        external: bool,
    ) -> Option<(usize, Vec<(Tile, EntityId)>, u8)> {
        let gi = self.index(goal)?;
        let mut queue = BinaryHeap::new();
        self.visits.fill(Visit::default());
        let heuristic = |t: Tile| 2 * t.distance(goal);
        let mut origins = Vec::with_capacity(starts.len());
        for (s, dock) in starts.iter().enumerate() {
            let Some(q) = self.index(dock.tile) else {
                continue;
            };
            if continuation.is_none() && !self.belt_free(dock.tile) && !(q == gi && merge.is_some())
            {
                continue;
            }
            let state = q * 5 + continuation.map_or(4, |d| (d / 4) as usize);
            if self.visits[state].cost != 0 {
                continue;
            }
            self.visits[state] = Visit {
                cost: 1,
                prior: origins.len(),
                step: 0,
            };
            origins.push(s);
            queue.push(Reverse((
                heuristic(dock.tile) + 1,
                heuristic(dock.tile),
                1,
                state,
            )));
        }
        let mut popped = 0;
        while let Some(Reverse((_, _, cost, state))) = queue.pop() {
            if cost != self.visits[state].cost {
                continue;
            }
            popped += 1;
            if popped > 1650 || (popped % 128 == 0 && Instant::now() >= self.stop) {
                return None;
            }
            let i = state / 5;
            let tile = self.tile(i);
            let arrival = (state % 5) as u8 * 4;
            if i == gi {
                let mut edges = Vec::new();
                let mut pos = state;
                while self.visits[pos].cost != 1 {
                    let node = self.visits[pos];
                    let from = self.tile(node.prior / 5);
                    edges.push((from, (pos % 5) as u8 * 4, node.step));
                    pos = node.prior;
                }
                edges.reverse();
                let origin = origins[self.visits[pos].prior];
                let terminal = if merge.is_none() {
                    let d = DIRS.into_iter().find(|&d| {
                        if d == arrival ^ 8 {
                            return false;
                        }
                        self.index(goal.step(d, 1))
                            .is_some_and(|j| self.cells[j].belt.is_none())
                    })?;
                    Some(d)
                } else {
                    None
                };
                let mut parts = vec![];
                for &(p, d, jump) in &edges {
                    if jump > 0 {
                        parts.push((p, d, 1));
                        parts.push((p.step(d, jump as i32), d, 2));
                    } else {
                        parts.push((p, d, 0));
                    }
                }
                if let Some(d) = terminal {
                    parts.push((goal, d, 0));
                }
                if parts.iter().enumerate().any(|(j, (p, _, _))| {
                    (j > 0 && !self.belt_free(*p)) || parts[..j].iter().any(|s| s.0 == *p)
                }) {
                    return None;
                }
                // The first dock of an extension replaces the old terminal.
                if continuation.is_some() && !parts.is_empty() {
                    debug_assert_eq!(parts[0].0, starts[origin].tile);
                }
                let mut made = vec![];
                for (part, (p, d, kind)) in parts.into_iter().enumerate() {
                    let j = self.index(p).unwrap();
                    if part == 0 && continuation.is_some() {
                        self.cells[j].busy = false;
                    }
                    let name = if kind == 0 {
                        "express-transport-belt"
                    } else {
                        "express-underground-belt"
                    };
                    let id = self.add(name, p, d, (kind == 2) as u32);
                    self.cells[j].belt = Some((d, kind != 0));
                    made.push((p, id));
                }
                for (a, d, jump) in edges {
                    if jump > 0 {
                        let mask = 1 << ((d / 4) % 2);
                        for k in 0..=jump {
                            let j = self.index(a.step(d, k as i32)).unwrap();
                            self.cells[j].tunnel |= mask;
                        }
                    }
                }
                if let Some(d) = terminal {
                    let j = self.index(goal.step(d, 1)).unwrap();
                    self.cells[j].blocked = true;
                }
                return Some((origin, made, arrival));
            }
            for d in DIRS {
                if arrival < 16 && d == arrival ^ 8 {
                    continue;
                }
                let mask = 1 << ((d / 4) % 2);
                let can_jump = self.cells[i].tunnel & mask == 0;
                for jump in [0, 2, 3, 4, 5, 6, 7, 8, 9] {
                    let mut next = tile.step(d, 1);
                    if jump > 0 {
                        if !can_jump {
                            break;
                        }
                        if jump == 2
                            && self
                                .index(tile.step(d, 1))
                                .is_some_and(|j| self.cells[j].tunnel & mask != 0)
                        {
                            break;
                        }
                        let exit = tile.step(d, jump);
                        let Some(j) = self.index(exit) else {
                            break;
                        };
                        if self.cells[j].tunnel & mask != 0 {
                            break;
                        }
                        if !self.belt_free(exit) || self.edge(exit) == 0 {
                            continue;
                        }
                        next = exit.step(d, 1);
                    }
                    let Some(j) = self.index(next) else {
                        continue;
                    };
                    if j == gi && merge.is_some() {
                        if merge == Some(d ^ 8) {
                            continue;
                        }
                    } else if !self.belt_free(next)
                        || (self.edge(next) == 0 && (j != gi || !external))
                    {
                        continue;
                    }
                    let si = j * 5 + (d / 4) as usize;
                    // Slightly prefer tunnel-heavy paths; fewer belt entities and more surface room.
                    let g = cost
                        + if jump == 0 { 6 } else { 15 }
                        + if arrival < 16 && arrival != d { 1 } else { 0 };
                    if self.visits[si].cost > 0 && self.visits[si].cost <= g {
                        continue;
                    }
                    self.visits[si] = Visit {
                        cost: g,
                        prior: state,
                        step: jump as u8,
                    };
                    queue.push(Reverse((g + heuristic(next), heuristic(next), g, si)));
                }
            }
        }
        None
    }

    fn direct(&mut self, src: EntityId, dst: EntityId, rate: f64) -> bool {
        let r = self.layout.rect(self.p, dst);
        if let Some(d) = self
            .docks(src, true)
            .into_iter()
            .find(|d| r.contains_tile(d.tile.0, d.tile.1))
        {
            self.arm(d, rate);
            true
        } else {
            false
        }
    }

    fn inlet(&self, near: Tile) -> Vec<Dock> {
        let (w, h) = (self.layout.width, self.layout.height);
        let mut edge = vec![];
        for x in 1..w - 1 {
            edge.extend([Tile(x, 0), Tile(x, h - 1)]);
        }
        for y in 1..h - 1 {
            edge.extend([Tile(0, y), Tile(w - 1, y)]);
        }
        edge.sort_by_key(|t| t.distance(near));
        edge.into_iter()
            .filter(|q| self.belt_free(*q))
            .take(22)
            .map(|tile| Dock { tile, arm: None })
            .collect()
    }

    // Sink taps form a directed, single-item spine. Additional producers
    // side-load onto it; the lane budget is reserved for the whole spine.
    fn spine(
        &mut self,
        mut sources: Vec<Portion>,
        mut sinks: Vec<Portion>,
        item: u32,
    ) -> Option<()> {
        let external = sources.is_empty();
        let reference = self.center(sinks[0].id);
        sources.sort_by_key(|e| self.center(e.id).distance(reference));
        let root = if external {
            None
        } else {
            Some(sources.remove(0))
        };
        let mut tail: Option<(Tile, EntityId, u8)> = None;
        let mut first_tap = None;
        let mut trunk = Vec::new();
        let mut members = Vec::new();
        while !sinks.is_empty() {
            let near = tail
                .map(|t| t.0)
                .or_else(|| root.map(|r| self.center(r.id)))
                .unwrap_or(reference);
            sinks.sort_by_key(|e| self.center(e.id).distance(near));
            let mut routed = None;
            for (si, sink) in sinks.iter().enumerate().take(4) {
                let mut docks = self.docks(sink.id, false);
                if let Some(d) = docks.iter().find(|d| trunk.contains(&d.tile)) {
                    self.arm(*d, sink.rate);
                    routed = Some(si);
                    break;
                }
                docks.sort_by_key(|d| d.tile.distance(near));
                for dock in docks.into_iter().filter(|d| d.tile != near).take(12) {
                    if !self.belt_free(dock.tile) || self.edge(dock.tile) == 0 {
                        continue;
                    }
                    self.reserve(dock.arm, true);
                    let starts = if let Some((tile, _, _)) = tail {
                        vec![Dock { tile, arm: None }]
                    } else if let Some(r) = root {
                        self.docks(r.id, true)
                    } else {
                        self.inlet(dock.tile)
                    };
                    let mut branch = None;
                    if tail.is_some() || external {
                        branch =
                            self.connect(&starts, dock.tile, tail.map(|t| t.2), None, external);
                    } else {
                        let mut starts = starts;
                        starts.sort_by_key(|d| d.tile.distance(dock.tile));
                        for s in starts
                            .into_iter()
                            .filter(|s| s.tile != dock.arm.unwrap().0)
                            .take(5)
                        {
                            self.reserve(s.arm, true);
                            let res = self.connect(&[s], dock.tile, None, None, false);
                            self.reserve(s.arm, false);
                            if let Some((_, path, arr)) = res {
                                self.arm(s, root.unwrap().rate);
                                branch = Some((0, path, arr));
                                break;
                            }
                        }
                    }
                    self.reserve(dock.arm, false);
                    if let Some((_, path, arr)) = branch {
                        if let Some((t, id, _)) = tail {
                            self.layout.remove(id).ok()?;
                            // The continuation reserves a fresh forward spill tile. Old
                            // spill reservations are harmless and stay conservative.
                            trunk.retain(|&q| q != t);
                            members.retain(|&q| q != id);
                        }
                        let &(t, id) = path.last()?;
                        first_tap.get_or_insert(t);
                        tail = Some((t, id, arr));
                        for (q, id) in path {
                            trunk.push(q);
                            members.push(id);
                        }
                        self.arm(dock, sink.rate);
                        routed = Some(si);
                        break;
                    }
                }
                if routed.is_some() {
                    break;
                }
            }
            sinks.remove(routed?);
        }
        // Feed before the first withdrawal; a late merge can otherwise leave
        // an early sink starved even when the total line rate is sufficient.
        let prefix = trunk
            .iter()
            .position(|&q| Some(q) == first_tap)
            .map(|i| &trunk[..=i])?;
        for r in sources {
            let center = self.center(r.id);
            let mut docks = self.docks(r.id, true);
            if let Some(d) = docks.iter().find(|d| {
                prefix.contains(&d.tile)
                    && self
                        .index(d.tile)
                        .is_some_and(|i| self.cells[i].belt.is_some_and(|(_, ug)| !ug))
            }) {
                self.arm(*d, r.rate);
                continue;
            }
            let mut joins: Vec<_> = prefix
                .iter()
                .copied()
                .filter_map(|p| {
                    let (dir, ug) = self.cells[self.index(p)?].belt?;
                    (!ug).then_some((p, dir))
                })
                .collect();
            joins.sort_by_key(|(q, _)| center.distance(*q));
            let mut routed = false;
            for (q, d) in joins.into_iter().take(7) {
                docks.sort_by_key(|s| s.tile.distance(q));
                for &s in docks.iter().take(6) {
                    self.reserve(s.arm, true);
                    let res = self.connect(&[s], q, None, Some(d), false);
                    self.reserve(s.arm, false);
                    if let Some((_, path, _)) = res {
                        self.arm(s, r.rate);
                        members.extend(path.into_iter().map(|(_, id)| id));
                        routed = true;
                        break;
                    }
                }
                if routed {
                    break;
                }
            }
            if !routed {
                return None;
            }
        }
        self.layout.nets.push(Net {
            kind: NetKind::Belt,
            item: Some(item),
            members,
        });
        Some(())
    }
}

#[derive(Clone, Copy, Default)]
struct WetCell {
    socket: u16,
    pipe: u16,
    solid: bool,
    tunnel: u8,
    tree: bool,
}

#[derive(Clone, Copy)]
struct Pin {
    tile: Tile,
    direction: u8,
}

// Grow each fluid tree on its own surface-contact layer. A constrained socket
// may start underground immediately instead of needing an empty surface lead.
struct Pipes<'a> {
    layout: Layout,
    p: &'a factorio_layout::ProtoTable,
    cells: Vec<WetCell>,
    visits: Vec<Visit>,
    stop: Instant,
}

impl<'a> Pipes<'a> {
    fn new(problem: &RoutingProblem<'a>, stop: Instant) -> Self {
        let layout = problem.base_layout.clone();
        let p = problem.protos;
        let mut out = Self {
            cells: vec![WetCell::default(); (layout.width * layout.height) as usize],
            visits: vec![Visit::default(); (layout.width * layout.height) as usize],
            stop,
            layout,
            p,
        };
        for id in out.layout.ids() {
            for (x, y) in out.layout.rect(p, id).tiles() {
                let i = (y * out.layout.width + x) as usize;
                out.cells[i].solid = true;
            }
        }
        out
    }

    fn index(&self, q: Tile) -> Option<usize> {
        let (w, h) = (self.layout.width, self.layout.height);
        (q.0 >= 0 && q.1 >= 0 && q.0 < w && q.1 < h).then(|| (q.1 * w + q.0) as usize)
    }

    fn tile(&self, i: usize) -> Tile {
        let w = self.layout.width as usize;
        Tile((i % w) as i32, (i / w) as i32)
    }

    fn edge(&self, q: Tile) -> i32 {
        q.0.min(q.1)
            .min(self.layout.width - 1 - q.0)
            .min(self.layout.height - 1 - q.1)
    }

    fn surface(&self, q: Tile, f: u16) -> bool {
        self.index(q).is_some_and(|i| {
            let c = self.cells[i];
            c.pipe == f
                || (!c.solid
                    && [0, f].contains(&c.socket)
                    && DIRS.into_iter().all(|d| {
                        self.index(q.step(d, 1)).map_or(true, |j| {
                            let n = self.cells[j];
                            [0, f].contains(&n.pipe) && [0, f].contains(&n.socket)
                        })
                    }))
        })
    }

    fn add(&mut self, q: Tile, f: u16, dir: Option<u8>) -> Option<()> {
        let i = self.index(q)?;
        let c = &mut self.cells[i];
        if dir.is_none() && c.pipe == f {
            return Some(());
        }
        if c.solid {
            return None;
        }
        c.solid = true;
        if dir.is_none() {
            c.pipe = f;
        }
        let name = if dir.is_some() {
            "pipe-to-ground"
        } else {
            "pipe"
        };
        self.layout
            .insert(
                self.p,
                EntitySpec::new(self.p.id(name)?, q.0, q.1, dir.unwrap_or(0)).with_fluid(0, f),
            )
            .ok()?;
        Some(())
    }

    // Starting on a tree tile (for the inlet) or starting at an unconnected
    // machine socket (for a branch) are the same search with different goals.
    fn branch(
        &mut self,
        f: u16,
        pin: Pin,
        guide: Option<Tile>,
        tree: &mut Vec<Tile>,
    ) -> Option<()> {
        let is_inlet = guide.is_none();
        let start = self.index(pin.tile)?;
        let heuristic = |b: &Self, q: Tile| 3 * guide.map_or_else(|| b.edge(q), |g| q.distance(g));
        self.visits.fill(Visit::default());
        let mut queue = BinaryHeap::new();
        for &a in tree.iter() {
            let j = self.index(a)?;
            self.cells[j].tree = true;
        }
        if is_inlet {
            for &a in tree.iter() {
                let j = self.index(a)?;
                self.visits[j].cost = 1;
                queue.push(Reverse((1 + heuristic(self, a), 1, j)));
            }
        } else {
            self.visits[start].cost = 1;
            queue.push(Reverse((1 + heuristic(self, pin.tile), 1, start)));
        }
        let mut pops = 0;
        while let Some(Reverse((_, cost, i))) = queue.pop() {
            if self.visits[i].cost != cost {
                continue;
            }
            pops += 1;
            if pops > 2000 || (pops % 128 == 0 && Instant::now() >= self.stop) {
                return None;
            }
            let q = self.tile(i);
            if (is_inlet && self.edge(q) == 0)
                || (!is_inlet && self.cells[i].pipe == f && self.cells[i].tree)
            {
                let mut parts = Vec::new();
                let mut jumps = Vec::new();
                let mut v = i;
                while self.visits[v].cost != 1 {
                    let node = self.visits[v];
                    let fi = node.prior / 4;
                    let d = (node.prior % 4) as u8 * 4;
                    let u = self.tile(fi);
                    parts.push((self.tile(v), None));
                    if node.step > 0 {
                        let direct = node.step >= 16;
                        let jump = (node.step % 16) as i32;
                        let a = u.step(d, !direct as i32);
                        parts.push((a, Some(d ^ 8)));
                        parts.push((a.step(d, jump), Some(d)));
                        jumps.push((a, d, jump));
                    }
                    v = fi;
                }
                let direct_start = parts.iter().any(|&(q, dir)| q == pin.tile && dir.is_some());
                if !is_inlet && !direct_start {
                    parts.push((pin.tile, None));
                }
                if parts.iter().enumerate().any(|(j, (q, dir))| {
                    (dir.is_none() && !self.surface(*q, f))
                        || parts[..j].iter().any(|&(a, prev)| a == *q && prev != *dir)
                }) {
                    return None;
                }
                for (q, dir) in parts {
                    self.add(q, f, dir)?;
                    if dir.is_none() && !tree.contains(&q) {
                        tree.push(q);
                    }
                }
                for (a, d, n) in jumps {
                    for k in 0..=n {
                        let i = self.index(a.step(d, k))?;
                        self.cells[i].tunnel |= 1 << ((d / 4) % 2);
                    }
                }
                return Some(());
            }
            for d in DIRS {
                let direct = cost == 1 && !is_inlet && q == pin.tile && d == pin.direction;
                let axis = 1 << ((d / 4) % 2);
                let a = q.step(d, !direct as i32);
                let endpoint = |b: &Self, t: Tile, socket: u16| {
                    b.index(t).is_some_and(|j| {
                        let c = b.cells[j];
                        !c.solid && c.tunnel & axis == 0 && c.socket == socket
                    })
                };
                let can_jump = endpoint(self, a, if direct { f } else { 0 });
                for hop in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10] {
                    let mut v = q.step(d, 1);
                    if hop == 0 {
                        if cost == 1 && !is_inlet && !self.surface(q, f) {
                            continue;
                        }
                    } else {
                        if !can_jump {
                            break;
                        }
                        let z = a.step(d, hop);
                        let Some(j) = self.index(z) else {
                            break;
                        };
                        if self.cells[j].tunnel & axis != 0 {
                            break;
                        }
                        if !endpoint(self, z, 0) {
                            continue;
                        }
                        v = z.step(d, 1);
                    }
                    if !self.surface(v, f) {
                        continue;
                    }
                    let j = self.index(v)?;
                    // Inlet searches may traverse only their own inlet boundary;
                    // internal plumbing stays off the stamp seam.
                    if self.edge(v) == 0
                        && !is_inlet
                        && self.cells[j].socket != f
                        && self.cells[j].pipe != f
                    {
                        continue;
                    }
                    let g = cost
                        + if hop == 0 {
                            5
                        } else if direct {
                            10
                        } else {
                            15
                        };
                    if self.visits[j].cost > 0 && self.visits[j].cost <= g {
                        continue;
                    }
                    self.visits[j] = Visit {
                        cost: g,
                        prior: i * 4 + (d / 4) as usize,
                        step: hop as u8 + if hop > 0 && direct { 16 } else { 0 },
                    };
                    queue.push(Reverse((g + heuristic(self, v), g, j)));
                }
            }
        }
        None
    }

    // Reserve local breakouts before committing long trunks. A neighboring
    // fluid can no longer occupy the only escape from a machine's socket.
    fn breakout(&mut self, f: u16, pin: Pin, salt: usize) -> Option<Pin> {
        let q = pin.tile;
        let qi = self.index(q)?;
        if self.cells[qi].pipe == f {
            return Some(pin);
        }
        if self.cells[qi].solid {
            return None;
        }
        let mut choices = vec![];
        for d in DIRS {
            let v = q.step(d, 1);
            if self.surface(q, f) && self.surface(v, f) {
                choices.push((v, d, 0));
            }
        }
        let d = pin.direction;
        let axis = 1 << ((d / 4) % 2);
        for hop in 1..=10 {
            let z = q.step(d, hop);
            let Some(j) = self.index(z) else {
                break;
            };
            if (self.cells[j].tunnel | self.cells[qi].tunnel) & axis != 0 {
                break;
            }
            if self.cells[j].solid || self.cells[j].socket != 0 {
                continue;
            }
            let v = z.step(d, 1);
            if self.surface(v, f) {
                choices.push((v, d, hop));
            }
        }
        let best = choices.into_iter().max_by_key(|&(v, d, hop)| {
            let free = DIRS
                .into_iter()
                .filter(|&k| self.surface(v.step(k, 2), f))
                .count() as i32;
            let direction = if d == pin.direction { 2 } else { 0 };
            let burrow = if hop > 0 { -2 - hop / 4 } else { 0 };
            let noise = ((rng_weight(&format!("{}:{}", v.0, v.1), salt) - 0.5) * 4.0) as i32;
            free * 3 + direction + burrow + noise
        });
        if let Some((v, d, hop)) = best {
            if hop == 0 {
                self.add(q, f, None)?;
            } else {
                self.add(q, f, Some(d ^ 8))?;
                self.add(q.step(d, hop), f, Some(d))?;
                for k in 0..=hop {
                    let i = self.index(q.step(d, k))?;
                    self.cells[i].tunnel |= axis;
                }
            }
            self.add(v, f, None)?;
            Some(Pin {
                tile: v,
                direction: d,
            })
        } else if self.surface(q, f) {
            self.add(q, f, None)?;
            Some(pin)
        } else {
            None
        }
    }

    fn route(
        mut self,
        problem: &RoutingProblem<'_>,
        serial: usize,
        breakout: bool,
    ) -> Option<Layout> {
        let mut nets = Vec::new();
        for n in &problem.fluid_demands {
            let mut pins = vec![];
            for &(id, fb) in &n.endpoints {
                let p = self
                    .layout
                    .fluid_ports(self.p, id)
                    .find(|p| p.fluidbox == fb)?;
                let (x, y) = p.target();
                let tile = Tile(x, y);
                let i = self.index(tile)?;
                if self.cells[i].solid || ![0, n.fluid_id].contains(&self.cells[i].socket) {
                    return None;
                }
                self.cells[i].socket = n.fluid_id;
                if !pins.iter().any(|pin: &Pin| pin.tile == tile) {
                    pins.push(Pin {
                        tile,
                        direction: p.dir,
                    });
                }
            }
            pins.sort_by_key(|p| p.tile);
            nets.push((n.fluid_id, pins, n.requires_boundary_port));
        }
        if breakout {
            let mut sockets: Vec<_> = nets
                .iter()
                .enumerate()
                .flat_map(|(i, (f, pins, _))| {
                    pins.iter().enumerate().map(move |(j, p)| (i, j, *f, *p))
                })
                .collect();
            sockets.sort_by_key(|&(_, _, f, p)| {
                (
                    DIRS.into_iter()
                        .filter(|&d| self.surface(p.tile.step(d, 1), f))
                        .count(),
                    p.tile,
                )
            });
            for (i, j, f, p) in sockets {
                nets[i].1[j] = self.breakout(f, p, serial)?;
            }
        }
        // More constrained small nets get a chance before water monopolizes
        // channels; vary the ordering across independent placement attempts.
        nets.sort_by(|a, b| {
            let key = |(f, p, b): &(u16, Vec<Pin>, bool)| {
                (if *b { 1.0 } else { 0.0 })
                    + p.len() as f64 * 0.06
                    + rng_weight(&f.to_string(), serial * 19)
            };
            key(a).total_cmp(&key(b))
        });
        for (f, mut pins, boundary) in nets {
            let best = pins
                .iter()
                .enumerate()
                .filter(|(_, p)| self.surface(p.tile, f))
                .max_by_key(|(_, p)| {
                    let room = DIRS
                        .into_iter()
                        .filter(|&d| self.surface(p.tile.step(d, 1), f))
                        .count();
                    (room, if boundary { -self.edge(p.tile) } else { 0 })
                })?
                .0;
            let mut tree = vec![pins.remove(best).tile];
            self.add(tree[0], f, None)?;
            while !pins.is_empty() {
                let (_, idx, goal) = pins
                    .iter()
                    .enumerate()
                    .flat_map(|(j, p)| tree.iter().map(move |&q| (p.tile.distance(q), j, q)))
                    .min()?;
                let pin = pins.remove(idx);
                if tree.contains(&pin.tile) {
                    continue;
                }
                if self.branch(f, pin, Some(goal), &mut tree).is_none() {
                    if serial < 16 && debug_sample(serial) {
                        eprintln!(
                            "{serial} fluid {f} cannot escape {:?} toward {:?}",
                            pin.tile, goal
                        );
                    }
                    return None;
                }
            }
            if boundary && !tree.iter().any(|&q| self.edge(q) == 0) {
                self.branch(
                    f,
                    Pin {
                        tile: tree[0],
                        direction: 0,
                    },
                    None,
                    &mut tree,
                )?;
            }
        }
        Some(self.layout)
    }
}

#[derive(Clone, Copy)]
struct Portion {
    id: EntityId,
    rate: f64,
}

#[derive(Default)]
struct Commodity {
    sources: Vec<Portion>,
    sinks: Vec<Portion>,
}

fn expand_portions(portions: Vec<Portion>) -> Vec<Portion> {
    let mut out = vec![];
    for p in portions {
        let n = (p.rate / ARM_RATE).ceil() as usize;
        for _ in 0..n {
            out.push(Portion {
                rate: p.rate / n as f64,
                ..p
            });
        }
    }
    out
}

fn pipe_fallback(problem: &mut RoutingProblem<'_>) -> Option<Layout> {
    let demands = std::mem::take(&mut problem.item_demands);
    let mut layout = ProductionRouter.route(problem).layout;
    let check = crate::router::verify_routed_layout(problem, &layout, 0.0);
    problem.item_demands = demands;
    if check.fluid_sat_pct < 99.999 {
        return None;
    }
    let poles: Vec<_> = layout
        .ids()
        .filter(|&id| {
            matches!(
                problem.protos.get(layout.proto(id)).role,
                factorio_layout::Role::Substation { .. }
            )
        })
        .collect();
    for id in poles {
        layout.remove(id).ok()?;
    }
    Some(layout)
}

fn machine_flows<'a>(
    d: &'a Design<'_, '_>,
    problem: &RoutingProblem<'_>,
    heads: &[(EntityId, usize)],
    spm: f64,
) -> Option<BTreeMap<&'a str, Commodity>> {
    let p = d.ctx.protos;
    let mut inc = IncrementalLayout::from_layout(p.clone(), problem.base_layout.clone()).ok()?;
    let rep = inc.report();
    let mut rates: BTreeMap<RecipeId, Vec<Portion>> = BTreeMap::new();
    let head_count = heads.iter().map(|&(_, n)| n).sum::<usize>() as f64;
    for id in problem.base_layout.ids() {
        let Some(rid) = problem.base_layout.recipe(id) else {
            continue;
        };
        let r = d.recipes.iter().find(|r| r.id == rid)?;
        let count = rep.beacon_count[id as usize] as usize;
        let bonus = d
            .profile
            .get(count.saturating_sub(1))
            .copied()
            .unwrap_or(1.0);
        let raw = rep.beacon_effect[id as usize].speed as f64 * 1e-6;
        let own = problem
            .base_layout
            .modules(id)
            .iter()
            .map(|m| p.modules[m as usize].effect.speed as f64 * 0.001)
            .sum::<f64>();
        let rate = r.base_rate * (1.0 + own + raw * bonus);
        rates.entry(rid).or_default().push(Portion { id, rate });
    }
    let mut items: BTreeMap<&str, Commodity> = BTreeMap::new();
    for r in &d.recipes {
        let entrances = rates.get(&r.id)?;
        let cap = entrances.iter().map(|q| q.rate).sum::<f64>();
        let recipe = d.ctx.recipes.get(r.id)?;
        let required = r.crafts_per_pack * spm / 60.0;
        if required > cap + 1e-7 {
            return None;
        }
        let prod = if r.prod {
            1.0 + 0.06 * r.slots as f64
        } else {
            1.0
        };
        for machine in entrances {
            let crafts = machine.rate / cap * required;
            for (item, a) in &recipe.ingredients {
                if !is_fluid_name(item) {
                    items.entry(item).or_default().sinks.push(Portion {
                        id: machine.id,
                        rate: crafts * a,
                    });
                }
            }
            for (item, a) in &recipe.results {
                if !is_fluid_name(item) {
                    items.entry(item).or_default().sources.push(Portion {
                        id: machine.id,
                        rate: crafts * a * prod,
                    });
                }
            }
        }
    }
    for pack in PRODUCED_SCIENCE_PACKS
        .iter()
        .copied()
        .chain(["space-science-pack"])
    {
        let item = items.entry(pack).or_default();
        for &(id, n) in heads {
            item.sinks.push(Portion {
                id,
                rate: n as f64 / head_count * spm / 60.0,
            });
        }
    }
    Some(items)
}

fn assign_point_to_point(
    d: &Design<'_, '_>,
    problem: &mut RoutingProblem<'_>,
    heads: &[(EntityId, usize)],
    spm: f64,
    serial: usize,
) -> Option<()> {
    let mut edges = vec![];
    for (item, mut flow) in machine_flows(d, problem, heads, spm)? {
        if flow.sinks.is_empty() {
            continue;
        }
        if flow.sources.is_empty() {
            edges.extend(flow.sinks.into_iter().map(|s| (item, None, s)));
            continue;
        }
        let loc = |id| {
            let (x, y) = problem.base_layout.pos(id);
            Tile(x, y)
        };
        let mut pairs = flow
            .sources
            .iter()
            .enumerate()
            .flat_map(|(i, a)| {
                flow.sinks
                    .iter()
                    .enumerate()
                    .map(move |(j, b)| (loc(a.id).distance(loc(b.id)), i, j))
            })
            .collect::<Vec<_>>();
        pairs.sort_unstable();
        for (_, i, j) in pairs {
            let a = &mut flow.sources[i];
            let b = &mut flow.sinks[j];
            let rate = a.rate.min(b.rate);
            if rate < 1e-7 {
                continue;
            }
            edges.push((item, Some(a.id), Portion { rate, id: b.id }));
            a.rate -= rate;
            b.rate -= rate;
        }
        if flow.sinks.iter().any(|s| s.rate > 1e-6) {
            return None;
        }
    }
    let mut demands = edges
        .into_iter()
        .map(|(item, src, dst)| ItemFlowDemand {
            name: item.into(),
            item: item.into(),
            producers: src.into_iter().collect(),
            consumers: vec![dst.id],
            required_ips: dst.rate,
            allowed: AllowedModes {
                bots: false,
                ..AllowedModes::default()
            },
        })
        .collect::<Vec<_>>();
    demands.sort_by(|a, b| {
        let key = |q: &ItemFlowDemand| (q.required_ips + 0.2).sqrt() * rng_weight(&q.item, serial);
        key(b).total_cmp(&key(a))
    });
    problem.item_demands = demands;
    Some(())
}

fn route_spines(
    d: &Design<'_, '_>,
    problem: &mut RoutingProblem<'_>,
    heads: &[(EntityId, usize)],
    spm: f64,
    serial: usize,
) -> Option<Layout> {
    let items = machine_flows(d, problem, heads, spm)?;
    let p = d.ctx.protos;
    let mut board = BeltBoard::new(p, problem.base_layout.clone(), d.stop);
    // Reserve cheap direct-insertion edges first, elastically falling back to spines.
    let mut nets: Vec<_> = items
        .into_iter()
        .filter(|(_, c)| !c.sinks.is_empty())
        .collect();
    let sum = |p: &[Portion]| p.iter().map(|s| s.rate).sum::<f64>();
    nets.sort_by(|a, b| {
        let priority =
            |(s, c): &(&str, Commodity)| (1.0 + sum(&c.sinks)).sqrt() * rng_weight(s, serial);
        priority(b).total_cmp(&priority(a))
    });
    let external_by_machine: BTreeMap<_, Vec<_>> = board
        .layout
        .ids()
        .filter_map(|id| {
            let r = d.ctx.recipes.get(board.layout.recipe(id)?)?;
            let names = r
                .ingredients
                .iter()
                .filter_map(|(s, _)| {
                    crate::synth::EXTERNAL_SOLID_INPUTS
                        .contains(&s.as_str())
                        .then_some(s.as_str())
                })
                .collect::<Vec<_>>();
            Some((id, names))
        })
        .collect();
    for (_, c) in &mut nets {
        for sink in &mut c.sinks {
            c.sources
                .sort_by_key(|s| board.center(s.id).distance(board.center(sink.id)));
            for supply in &mut c.sources {
                let rate = sink.rate.min(supply.rate);
                if rate > 1e-6
                    && rate >= sink.rate.min(supply.rate.max(0.15)) * 0.6
                    && board.direct(supply.id, sink.id, rate)
                {
                    sink.rate -= rate;
                    supply.rate -= rate;
                }
                if sink.rate <= 1e-6 {
                    break;
                }
            }
        }
    }
    for (i, (item, c)) in nets.into_iter().enumerate() {
        let external = c.sources.is_empty();
        let mut sources = c
            .sources
            .into_iter()
            .filter(|e| e.rate > 1e-7)
            .collect::<Vec<_>>();
        let mut sinks = expand_portions(c.sinks.into_iter().filter(|e| e.rate > 1e-7).collect());
        while let Some(first) = sinks.pop() {
            let mut group = vec![first];
            let mut rate = first.rate;
            let q = board.center(first.id);
            sinks.sort_by_key(|e| Reverse(board.center(e.id).distance(q)));
            let other = |id| {
                external_by_machine
                    .get(&id)
                    .and_then(|a| a.iter().copied().find(|&s| s != item))
            };
            let mut mate = other(first.id);
            for j in (0..sinks.len()).rev() {
                let candidate = sinks[j];
                if rate + candidate.rate > LINE_RATE
                    || board.center(candidate.id).distance(q) > 22
                    || group.len() >= 10
                {
                    continue;
                }
                if external
                    && mate.is_some()
                    && other(candidate.id).is_some()
                    && mate != other(candidate.id)
                {
                    continue;
                }
                if external && mate.is_none() {
                    mate = other(candidate.id);
                }
                group.push(sinks.remove(j));
                rate += candidate.rate;
            }
            let mut taps = vec![];
            if !external {
                sources.sort_by_key(|e| board.center(e.id).distance(q));
                for s in &mut sources {
                    let used = rate.min(s.rate);
                    if used > 1e-7 {
                        taps.push(Portion {
                            id: s.id,
                            rate: used,
                        });
                    }
                    s.rate -= used;
                    rate -= used;
                    if rate < 1e-7 {
                        break;
                    }
                }
                if rate >= 1e-6 {
                    return None;
                }
            }
            if Instant::now() >= d.stop {
                return None;
            }
            if board
                .spine(expand_portions(taps), group, i as u32)
                .is_none()
            {
                if debug_sample(serial) {
                    eprintln!("{serial} spine failed {i}:{item}");
                }
                return None;
            }
        }
    }
    problem.fluid_demands.clear();
    problem.item_demands.clear();
    problem.base_layout = board.layout;
    Some(ProductionRouter.route(problem).layout)
}

// Re-time an already wired stamp. Trial edits never move fluid pins, docks or
// power connections; the official verifier re-solves the changed flow rates.
fn retune(
    d: &Design<'_, '_>,
    parent: &SynthCandidate,
    serial: usize,
    rng: &mut ChaCha8Rng,
) -> Option<(SynthCandidate, [f64; 3])> {
    let mut layout = parent.layout.clone();
    let p = d.ctx.protos;
    let labs: Vec<_> = layout
        .ids()
        .filter(|&id| layout.proto(id) == d.lab)
        .map(|id| layout.rect(p, id))
        .collect();
    let beacon_choices = layout.ids().filter(|&id| {
        layout.proto(id) == d.beacon && !intersects_any(layout.rect(p, id).expand(3), &labs)
    });
    let machine_choices = layout.ids().filter(|&id| {
        p.get(layout.proto(id)).role == Role::Machine
            && layout
                .recipe(id)
                .and_then(|id| d.ctx.recipes.get(id))
                .is_some_and(|r| !r.productivity_eligible)
    });
    let mut choices = beacon_choices.chain(machine_choices).collect::<Vec<_>>();
    let center = layout.rect(p, *choices.choose(rng)?);
    choices.sort_by_key(|&id| {
        let q = layout.rect(p, id);
        (center.x0 - q.x0).abs() + (center.y0 - q.y0).abs()
    });
    let up = rng.gen_bool(0.18);
    let mut edited = false;
    for id in choices.into_iter().take(rng.gen_range(1..=10)) {
        let s = layout.spec(id);
        if s.proto == d.beacon && !up && rng.gen_bool(0.17) {
            layout.remove(id).ok()?;
            edited = true;
            continue;
        }
        let from = d.modules[if up { 2 } else { 1 }];
        let to = d.modules[if up { 1 } else { 2 }];
        let mut modules = s.modules;
        if let Some(slot) = modules.0.iter_mut().find(|m| **m == from) {
            *slot = to;
            layout.set_modules(p, id, modules).ok()?;
            edited = true;
        }
    }
    if !edited {
        return None;
    }
    grade_layout(d, format!("tuned-{:05}", serial), layout, serial)
}

fn debug_sample(serial: usize) -> bool {
    serial < 80 && std::env::var_os("SOL_DEBUG").is_some()
}

fn rng_weight(name: &str, i: usize) -> f64 {
    let hash = name
        .bytes()
        .fold(i as u32, |a, b| a.wrapping_mul(16777619) ^ b as u32);
    0.5 + hash as f64 / u32::MAX as f64
}

#[derive(Clone)]
struct Elite {
    stamp: Arc<SynthCandidate>,
    score: [f64; 3],
    knobs: Knobs,
}

fn archive_insert(archive: &mut Vec<Elite>, elite: Elite) {
    let score = elite.score;
    if archive.iter().any(|e| {
        dominates_3d(e.score, score)
            || (0..3).all(|i| (e.score[i] - score[i]).abs() <= 1e-7 * score[i])
    }) {
        return;
    }
    archive.retain(|e| !dominates_3d(score, e.score));
    archive.push(elite);
    if archive.len() <= 18 {
        return;
    }
    // Remove the point whose absence leaves the largest exact volume,
    // preserving each single-objective champion.
    let points: Vec<_> = archive.iter().map(|e| e.score).collect();
    let ideal = std::array::from_fn(|j| points.iter().map(|p| p[j]).fold(1e-9, f64::max));
    let volume_without = |i| {
        normalized_hypervolume_3d(
            &points
                .iter()
                .enumerate()
                .filter_map(|(j, &p)| (i != j).then_some(p))
                .collect::<Vec<_>>(),
            ideal,
        )
    };
    let discard = (0..points.len())
        .filter(|&i| (0..3).all(|j| points[i][j] < ideal[j]))
        .max_by(|&a, &b| volume_without(a).total_cmp(&volume_without(b)));
    if let Some(i) = discard {
        archive.remove(i);
    }
}

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "sol_xhigh"
    }
    fn approach(&self) -> &'static str {
        "LP sizing, free-form placement annealing, fluid trees and item routing, with verified 3D Pareto evolution"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start = Instant::now();
        if !ctx.budget_secs.is_finite() || ctx.budget_secs <= 0.05 {
            return vec![];
        }
        // Every native search polls this deadline. Leave slack for final
        // independent evaluation and for the shared power router to finish.
        let stop = start + Duration::from_secs_f64(ctx.budget_secs * 0.95);
        let Some(design) = Design::new(ctx, stop) else {
            return vec![];
        };
        let archive = Mutex::new(Vec::<Elite>::new());
        let serial = AtomicUsize::new(0);
        // No batch barrier: a heavily obstructed placement should not stall
        // all the other workers while its longest path is being explored.
        let workers = rayon::current_num_threads().min(8);
        (0..workers).into_par_iter().for_each(|_| {
            while Instant::now() < stop {
                let i = serial.fetch_add(1, Ordering::Relaxed);
                let mut rng = ChaCha8Rng::seed_from_u64(
                    ctx.seed ^ ((i as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15)),
                );
                let parent = if i % 5 == 2 || i % 4 == 3 {
                    let options = archive.lock().unwrap();
                    let axis = (i / 4) % 3;
                    options
                        .iter()
                        .filter(|_| rng.gen_bool(0.55))
                        .max_by(|a, b| a.score[axis].total_cmp(&b.score[axis]))
                        .cloned()
                } else {
                    None
                };
                let knobs = match &parent {
                    Some(e) if i % 5 == 2 => e.knobs,
                    Some(e) => e.knobs.mutate(ctx, &mut rng),
                    None => Knobs::sample(ctx, i, &mut rng),
                };
                let result = match parent {
                    Some(e) if i % 5 == 2 => retune(&design, &e.stamp, i, &mut rng),
                    _ => candidate(&design, knobs, i, &mut rng),
                };
                if let Some((stamp, score)) = result {
                    archive_insert(
                        &mut archive.lock().unwrap(),
                        Elite {
                            stamp: Arc::new(stamp),
                            score,
                            knobs,
                        },
                    );
                }
            }
        });
        let mut points = archive.into_inner().unwrap();
        points.sort_by(|a, b| b.score[0].total_cmp(&a.score[0]));
        if std::env::var_os("SOL_DEBUG").is_some() {
            eprintln!("attempted {}", serial.into_inner());
        }
        points
            .into_iter()
            .map(|e| Arc::try_unwrap(e.stamp).unwrap_or_else(|s| s.as_ref().clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::verify_routed_layout;
    use factorio_data::Catalog;
    use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};

    #[test]
    fn one_boundary_spine_supplies_two_consumers_on_opposite_sides_of_an_obstacle() {
        let catalog = Catalog::load(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../data/catalog.json"
        )))
        .unwrap();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let mut layout = Layout::new(20, 16);
        let assembler = protos.id("assembling-machine-3").unwrap();
        let recipe = recipes.id("iron-gear-wheel").unwrap();
        let first = layout
            .insert(
                &protos,
                EntitySpec::new(assembler, 6, 4, 0).with_recipe(recipe),
            )
            .unwrap();
        let second = layout
            .insert(
                &protos,
                EntitySpec::new(assembler, 13, 8, 0).with_recipe(recipe),
            )
            .unwrap();
        // A beacon interrupts the straight surface route between the two sinks.
        layout
            .insert(
                &protos,
                EntitySpec::new(protos.id("beacon").unwrap(), 9, 6, 0),
            )
            .unwrap();
        let mut board = BeltBoard::new(
            &protos,
            layout.clone(),
            Instant::now() + Duration::from_secs(3),
        );
        board
            .spine(
                vec![],
                vec![
                    Portion {
                        id: first,
                        rate: 2.0,
                    },
                    Portion {
                        id: second,
                        rate: 2.0,
                    },
                ],
                0,
            )
            .unwrap();
        let problem = |base_layout, item_demands| RoutingProblem {
            scenario_id: "two-tap-spine".into(),
            description: String::new(),
            fluid_demands: vec![],
            item_demands,
            base_layout,
            require_internal_power: true,
            require_roboport_gap: true,
            catalog: &catalog,
            protos: &protos,
            recipes: &recipes,
        };
        let wired = ProductionRouter
            .route(&problem(board.layout, vec![]))
            .layout;
        // Check the sink taps separately so a sufficiently fast inserter on the
        // first machine cannot hide a missing connection to the second one.
        for id in [first, second] {
            let single = ItemFlowDemand {
                item: "iron-plate".into(),
                name: "iron".into(),
                producers: vec![],
                consumers: vec![id],
                required_ips: 2.0,
                allowed: AllowedModes {
                    bots: false,
                    belts: true,
                    direct_insertion: false,
                },
            };
            let check = verify_routed_layout(&problem(layout.clone(), vec![single]), &wired, 0.0);
            assert!(check.geometry_valid, "{:?}", check.violations);
            assert_eq!(check.item_throughput_pct, 100.0);
        }
    }
}
