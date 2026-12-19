//! Reproduce-first strangle tests for bughunt v2.
//!
//! Every test asserts the desired post-fix contract and MUST fail on d9183d9.
//! Keep these tests fixture-only; production fixes land in a later commit.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use factorio_data::Catalog;
use factorio_eval::bridge::{
    evaluate_layout, layout_to_blueprint, proto_table_from_catalog, RecipeIndex, LayoutEvalConfig,
};
use factorio_layout::fluid::analyze_fluids;
use factorio_layout::geometry::{EAST, NORTH, SOUTH, WEST};
use factorio_layout::layout::{EntityId, Layout};
use factorio_layout::{EntitySpec, ProtoTable};
use factorio_opt::hybrid_smoke;
use factorio_opt::router::{
    verify_factory_routes, AllowedModes, FreeFormRouter, ItemFlowDemand, RoutingProblem,
};
use factorio_opt::synth::{
    build_routing_problem_for_layout, verify_and_evaluate_factory, FactoryGrade, DEFAULT_MIN_SPM,
};
use factorio_opt::ProductionRouter;

fn load_original() -> (Catalog, ProtoTable, RecipeIndex) {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("data/catalog.json");
    let catalog = Catalog::load(&p).expect("load data/catalog.json");
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    (catalog, protos, recipes)
}

fn baseline_layout(catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let seed = factorio_opt::synth_candidates::baseline::seed(catalog, protos, recipes);
    let (prob, _) = build_routing_problem_for_layout(
        &seed,
        catalog,
        protos,
        recipes,
        AllowedModes::default(),
    )
    .expect("baseline routing problem");
    ProductionRouter.route(&prob).layout
}

fn grade(label: &str, layout: &Layout, catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> FactoryGrade {
    verify_and_evaluate_factory(label, layout, catalog, protos, recipes, DEFAULT_MIN_SPM)
}

/// Copy every entity, shifted, into a larger stamp. Preserves logistics metadata.
fn pad_layout(src: &Layout, protos: &ProtoTable, pad: i32) -> Layout {
    let mut out = Layout::new(src.width + 2 * pad, src.height + 2 * pad);
    for id in src.ids() {
        let mut spec = src.spec(id);
        spec.x += pad;
        spec.y += pad;
        let log = src.logistics(id).clone();
        let nid = out.insert(protos, spec).expect("insert padded entity");
        *out.logistics_mut(nid) = log;
    }
    // Carry every old boundary fluid pipe straight out to the new stamp edge so
    // the only broken invariant is the interior-only power reachability.
    let pipe = protos.id("pipe").unwrap();
    let boundary: Vec<(i32, i32, u8)> = src
        .ids()
        .filter(|&id| protos.get(src.proto(id)).name == "pipe")
        .filter_map(|id| {
            let (x, y) = src.pos(id);
            let side = if x == 0 { Some(0) } else if x == src.width - 1 { Some(1) } else if y == 0 { Some(2) } else if y == src.height - 1 { Some(3) } else { None };
            side.map(|s| (x, y, s))
        })
        .collect();
    for (x, y, side) in boundary {
        let (sx, sy) = (x + pad, y + pad);
        let push = |tx: i32, ty: i32, out: &mut Layout| {
            if tx >= 0 && ty >= 0 && tx < out.width && ty < out.height
                && !out.ids().any(|id| out.rect(protos, id).contains_tile(tx, ty))
            {
                let _ = out.insert(protos, EntitySpec::new(pipe, tx, ty, NORTH));
            }
        };
        match side {
            0 => for k in 1..=pad { push(sx - k, sy, &mut out); },
            1 => for k in 1..=pad { push(sx + k, sy, &mut out); },
            2 => for k in 1..=pad { push(sx, sy - k, &mut out); },
            _ => for k in 1..=pad { push(sx, sy + k, &mut out); },
        }
    }
    out
}

fn mutate_passive_bar(src: &Layout, protos: &ProtoTable, bar: Option<u32>) -> Layout {
    let mut out = src.clone();
    let ids: Vec<EntityId> = out.ids().collect();
    for id in ids {
        if protos.get(out.proto(id)).name == "passive-provider-chest" {
            out.logistics_mut(id).bar = bar;
        }
    }
    out
}

fn mutate_requests_one(src: &Layout, protos: &ProtoTable) -> Layout {
    let mut out = src.clone();
    let ids: Vec<EntityId> = out.ids().collect();
    for id in ids {
        if protos.get(out.proto(id)).name == "requester-chest" {
            let log = out.logistics_mut(id);
            for (_, count) in &mut log.requests {
                *count = 1;
            }
        }
    }
    out
}

fn mutate_wagon_counts_one(src: &Layout, protos: &ProtoTable) -> Layout {
    let mut out = src.clone();
    let ids: Vec<EntityId> = out.ids().collect();
    for id in ids {
        if protos.get(out.proto(id)).name == "cargo-wagon" {
            let log = out.logistics_mut(id);
            for (_, count) in &mut log.cargo {
                *count = 1;
            }
        }
    }
    out
}

/// Replace a straight pipe pair in an active petroleum/light fluid path with a
/// pump pointing backwards (against producer -> consumer flow).
fn mutate_backwards_pump(
    src: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
) -> Option<Layout> {
    let mut layout = src.clone();
    factorio_opt::synth::stamp_recipe_fluids(&mut layout, protos, recipes);
    let fluid = analyze_fluids(protos, &layout);
    let mut adj: HashMap<EntityId, Vec<EntityId>> = HashMap::new();
    let mut node_adj: HashMap<(EntityId, u8), Vec<(EntityId, u8)>> = HashMap::new();
    for &((a, fa), (b, fb)) in &fluid.connections {
        if a != b {
            adj.entry(a).or_default().push(b);
            adj.entry(b).or_default().push(a);
        }
        node_adj.entry((a, fa)).or_default().push((b, fb));
        node_adj.entry((b, fb)).or_default().push((a, fa));
    }
    let pipes: HashSet<EntityId> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "pipe")
        .collect();
    // Reachable fluid id from each pipe (pipes are untagged; fluids live on machines).
    let reach = |start: EntityId, node_adj: &HashMap<(EntityId, u8), Vec<(EntityId, u8)>>| -> u16 {
        let mut seen = HashSet::new();
        let mut q = vec![(start, 0u8)];
        while let Some(k) = q.pop() {
            if !seen.insert(k) { continue; }
            let f = layout.fluids(k.0)[k.1 as usize];
            if f > 0 { return f; }
            q.extend(node_adj.get(&k).into_iter().flatten().copied());
        }
        0
    };
    // Find a straight two-pipe run on an active fluid line where each pipe's
    // non-partner neighbor connects collinearly (pipe, underground, or machine).
    let mut chosen = None;
    let mut sorted_pipes: Vec<EntityId> = pipes.iter().copied().collect();
    sorted_pipes.sort_unstable();
    'search: for &a in &sorted_pipes {
        let (ax, ay) = layout.pos(a);
        for &(dx, dy) in &[(1, 0), (0, 1)] {
            let Some(b) = sorted_pipes
                .iter()
                .copied()
                .find(|&id| layout.pos(id) == (ax + dx, ay + dy))
            else {
                continue;
            };
            let na = adj.get(&a).map(|v| v.as_slice()).unwrap_or(&[]);
            let nb = adj.get(&b).map(|v| v.as_slice()).unwrap_or(&[]);
            if na.len() != 2 || nb.len() != 2 || !na.contains(&b) || !nb.contains(&a) {
                continue;
            }
            let a_other = na.iter().copied().find(|&n| n != b).unwrap();
            let b_other = nb.iter().copied().find(|&n| n != a).unwrap();
            // Verify a's other neighbor touches tile (ax - dx, ay - dy) and b's
            // other neighbor touches (ax + 2*dx, ay + 2*dy) so a 1x2 pump matches
            // both ports cleanly.
            let a_ok = layout.rect(protos, a_other).contains_tile(ax - dx, ay - dy);
            let b_ok = layout.rect(protos, b_other).contains_tile(ax + 2 * dx, ay + 2 * dy);
            if !a_ok || !b_ok {
                continue;
            }
            let fid = reach(a, &node_adj);
            if fid >= 3 {
                chosen = Some((a, b, fid, dx, dy));
                break 'search;
            }
        }
    }
    let (a, b, fid, dx, dy) = chosen?;
    let (ax, ay) = layout.pos(a);
    let (bx, by) = layout.pos(b);
    // Find a producer machine of this fluid and compare distances to a/b.
    let mut producer_node = None;
    for id in layout.ids() {
        if protos.get(layout.proto(id)).role != factorio_layout::Role::Machine { continue; }
        let Some(rid) = layout.recipe(id) else { continue };
        let Some(def) = recipes.get(rid) else { continue };
        if !def.results.iter().any(|(n, _)| factorio_opt::synth::fluid_name_to_id(n) == Some(fid)) { continue; }
        for fb in 0u8..5 {
            if layout.fluids(id)[fb as usize] == fid && node_adj.contains_key(&(id, fb)) {
                producer_node = Some((id, fb));
                break;
            }
        }
        if producer_node.is_some() { break; }
    }
    let dir_to_b = if let Some(p) = producer_node {
        let dist = |target: EntityId| -> i32 {
            let mut seen = HashSet::new();
            let mut q = VecDeque::new();
            q.push_back((p, 0i32));
            while let Some((u, d)) = q.pop_front() {
                if u.0 == target && u.1 == 0 { return d; }
                if !seen.insert(u) { continue; }
                for &v in node_adj.get(&u).into_iter().flatten() {
                    q.push_back((v, d + 1));
                }
            }
            i32::MAX
        };
        if dist(a) <= dist(b) { (dx, dy) } else { (-dx, -dy) }
    } else { (dx, dy) };
    let forward_dir = match dir_to_b {
        (1, 0) => EAST, (-1, 0) => WEST, (0, 1) => SOUTH, (0, -1) => NORTH, _ => EAST,
    };
    let reverse_dir = (forward_dir + 8) % 16;
    layout.remove(a).ok()?;
    layout.remove(b).ok()?;
    let mx = ax.min(bx);
    let my = ay.min(by);
    let mut pump = layout.insert(protos, EntitySpec::new(protos.id("pump")?, ax, ay, reverse_dir)).ok()?;
    let r = layout.rect(protos, pump);
    if r.x0 != mx || r.y0 != my {
        let _ = layout.remove(pump);
        pump = layout.insert(protos, EntitySpec::new(protos.id("pump")?, ax + (mx - r.x0), ay + (my - r.y0), reverse_dir)).ok()?;
    }
    let _ = layout.set_fluid(pump, 0, fid);
    let _ = layout.set_fluid(pump, 1, fid);
    if std::env::var("DBG_PUMP").is_ok() {
        eprintln!("PUMP a=({ax},{ay}) b=({bx},{by}) dir={reverse_dir} rect={:?} ports={:?}", layout.rect(protos,pump), layout.fluid_ports(protos,pump).map(|p|(p.tile,p.dir,p.target(),p.fluidbox)).collect::<Vec<_>>());
    }
    // Pump is powered; add a substation in the existing wire island covering it.
    let center = layout.center(protos, pump);
    let subs: Vec<(i32, i32)> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "substation")
        .map(|id| layout.pos(id))
        .collect();
    let occupied = |l: &Layout, x: i32, y: i32| l.ids().any(|id| l.rect(protos, id).contains_tile(x, y));
    'site: for sy in 0..layout.height - 2 {
        for sx in 0..layout.width - 2 {
            if rect_check(&layout, protos, sx, sy) { continue; }
            let covers = (center.0 - (sx as f64 + 1.0)).abs() <= 9.0 && (center.1 - (sy as f64 + 1.0)).abs() <= 9.0;
            if !covers { continue; }
            let wire_ok = subs.iter().any(|&(px, py)| {
                let dx = (sx - px) as i64; let dy = (sy - py) as i64;
                dx * dx + dy * dy <= 18 * 18
            });
            if !wire_ok { continue; }
            let _ = layout.insert(protos, EntitySpec::new(protos.id("substation")?, sx, sy, NORTH));
            break 'site;
        }
    }
    let _ = occupied;
    Some(layout)
}

fn ring_centroid_layout(
    catalog: &Catalog,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
) -> Layout {
    // Take the baseline machine set but redistribute every recipe's machines
    // evenly around concentric 40-tile-ish rings so every recipe centroid is the
    // same center. A real robot trip remains ~40+ tiles; centroid math collapses
    // it to the 3-tile floor.
    let seed = factorio_opt::synth_candidates::baseline::seed(catalog, protos, recipes);
    let mut layout = Layout::new(144, 144);
    // Power grid covering the whole stamp.
    for y in (8..=136).step_by(16) {
        for x in (8..=136).step_by(16) {
            if x + 2 <= 144 && y + 2 <= 144 {
                let _ = layout.insert(
                    protos,
                    EntitySpec::new(protos.id("substation").unwrap(), x, y, NORTH),
                );
            }
        }
    }
    let mut by_recipe: BTreeMap<u32, Vec<EntitySpec>> = BTreeMap::new();
    for id in seed.ids() {
        if let Some(rid) = seed.recipe(id) {
            if protos.get(seed.proto(id)).role == factorio_layout::Role::Machine && seed.proto(id) != protos.id("lab").unwrap() {
                by_recipe.entry(rid).or_default().push(seed.spec(id));
            }
        }
    }
    let center = 72.0f64;
    let mut ring_idx = 0usize;
    for (_rid, mut specs) in by_recipe {
        let n = specs.len();
        let base_angle = ring_idx as f64 * 0.37;
        ring_idx += 1;
        for i in 0..n {
            // All machines of a recipe sit on one regular polygon around the
            // shared center, so each recipe centroid coincides with the center.
            let radius = if n == 1 { 0.0 } else { 30.0 };
            let angle = base_angle + std::f64::consts::TAU * i as f64 / n as f64;
            let x = (center + radius * angle.cos()).round() as i32 - 1;
            let y = (center + radius * angle.sin()).round() as i32 - 1;
            let mut spec = specs.remove(0);
            spec.x = x.clamp(0, 141);
            spec.y = y.clamp(0, 141);
            layout.insert(protos, spec).expect("ring machine");
        }
    }
    // Labs on a centered ring too, with Prod 2, so LP sink is positive.
    let prod2 = protos.module_id("productivity-module-2").unwrap();
    for i in 0..8 {
        let angle = std::f64::consts::TAU * i as f64 / 8.0;
        let x = (center + 20.0 * angle.cos()).round() as i32 - 1;
        let y = (center + 20.0 * angle.sin()).round() as i32 - 1;
        layout
            .insert(
                protos,
                EntitySpec::new(protos.id("lab").unwrap(), x, y, NORTH)
                    .with_modules(&[prod2, prod2]),
            )
            .unwrap();
    }
    layout
}

#[test]
fn hybrid_smoke_passes_rust_and_matches_live() {
    let (catalog, protos, recipes, layout) = hybrid_smoke::build_smoke();
    // The fixture must actually exercise all four missing baseline features.
    let mut di_pairs = 0usize;
    let mut solid_recipes = HashSet::new();
    for id in layout.ids() {
        let name = &protos.get(layout.proto(id)).name;
        if name == "beacon" {
            // covered below via grade.beacon_count
        }
        if let Some(r) = layout.recipe(id).and_then(|r| recipes.name(r)) {
            if r.starts_with("solid-fuel-from-") {
                solid_recipes.insert(r.to_string());
            }
        }
        if name == "inserter" || name == "bulk-inserter" || name == "fast-inserter" || name == "long-handed-inserter" {
            let (x, y) = layout.pos(id);
            let (pick, drop) = factorio_opt::router::inserter_pickup_drop(name, x, y, layout.dir(id));
            if let (Some(a), Some(b)) = (
                layout.ids().find(|&e| layout.rect(&protos, e).contains_tile(pick.0, pick.1)),
                layout.ids().find(|&e| layout.rect(&protos, e).contains_tile(drop.0, drop.1)),
            ) {
                let ra = layout.recipe(a).and_then(|r| recipes.name(r));
                let rb = layout.recipe(b).and_then(|r| recipes.name(r));
                if ra == Some("battery") && rb == Some("flying-robot-frame") {
                    di_pairs += 1;
                }
            }
        }
    }
    assert!(di_pairs >= 1, "hybrid fixture must contain battery DI into flying-frame");
    assert_eq!(solid_recipes.len(), 2, "hybrid must run both solid-fuel recipes");
    let g = grade("hybrid_smoke", &layout, &catalog, &protos, &recipes);
    eprintln!("hybrid_smoke grade: valid={} spm={:.2} item={:.3}% di={:.1} belt={:.1} bot={:.1} violations={:?}",
        g.valid, g.effective_spm, g.item_throughput_pct, g.di_ips, g.belt_ips, g.bot_ips, g.violations);
    assert!(g.valid, "hybrid smoke must pass post-fix verifier: {:?}", g.violations);
    assert!(g.item_throughput_pct >= 99.999, "item delivery {}", g.item_throughput_pct);
    assert!(g.di_ips > 0.0, "DI flow missing");
    assert!(g.belt_ips > 0.0, "belt flow missing");
    assert!(g.beacon_count >= 1, "beacons missing");
    assert!(g.roboport_count >= 2, "multiple connected roboports missing");
}

#[test]
fn interior_only_substations_rejected_by_rust() {
    let (catalog, protos, recipes) = load_original();
    let valid = baseline_layout(&catalog, &protos, &recipes);
    let padded = pad_layout(&valid, &protos, 20);
    let g = grade("interior_only_power", &padded, &catalog, &protos, &recipes);
    eprintln!("interior_only_power grade: valid={} spm={:.2} violations={:?}", g.valid, g.effective_spm, g.violations);
    assert!(!g.valid, "interior-only substations must be rejected (live 2x2 has 0 SPM)");
}

#[test]
fn bar_zero_rejected_and_bar_one_works_live() {
    let (catalog, protos, recipes) = load_original();
    let valid = baseline_layout(&catalog, &protos, &recipes);
    let zero = mutate_passive_bar(&valid, &protos, Some(0));
    let g = grade("bar_zero", &zero, &catalog, &protos, &recipes);
    assert!(!g.valid, "chest bar=0 must be rejected");
    // Live side: bar=1 is exported and validated in harness/strangle_live.py.
}

#[test]
fn tiny_request_and_wagon_counts_rejected() {
    let (catalog, protos, recipes) = load_original();
    let valid = baseline_layout(&catalog, &protos, &recipes);
    let req = mutate_requests_one(&valid, &protos);
    let g1 = grade("requests_one", &req, &catalog, &protos, &recipes);
    eprintln!("requests_one grade valid={} reasons={:?}", g1.valid, g1.violations);
    assert!(!g1.valid, "requester count=1 must be rejected as too small");
    let wagon = mutate_wagon_counts_one(&valid, &protos);
    let g2 = grade("wagon_one", &wagon, &catalog, &protos, &recipes);
    eprintln!("wagon_one grade valid={} reasons={:?}", g2.valid, g2.violations);
    assert!(!g2.valid, "wagon cargo count=1 must be rejected as too small");
}

#[test]
fn ring_centroid_robot_flight_cannot_collapse_to_3_tiles() {
    let (catalog, protos, recipes) = load_original();
    let layout = ring_centroid_layout(&catalog, &protos, &recipes);
    let cfg = LayoutEvalConfig {
        robot_count: 1000.0,
        default_robot_fraction: 1.0,
        ..LayoutEvalConfig::default()
    };
    let report = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg)
        .expect("ring layout evaluates");
    let trip_s = report.analytical.logistics.round_trip_flight_s;
    eprintln!(
        "ring centroid: round_trip_flight_s={:.3} active_robots={:.1}",
        trip_s, report.analytical.logistics.active_robots
    );
    // A 40-tile-radius shared-center ring still has real trips of tens of tiles;
    // the centroid heuristic collapses them to 3 tiles loaded + 2.55 empty (~0.54s).
    let modeled_loaded = trip_s * report.analytical.logistics.flight_speed_tiles_per_s / 1.85;
    assert!(
        modeled_loaded > 10.0,
        "modeled robot flight collapsed to {:.2} tiles (3.0 floor bug)",
        modeled_loaded
    );
}

#[test]
fn cross_seam_head_on_belt_rejected() {
    let (catalog, protos, recipes) = load_original();
    let valid = baseline_layout(&catalog, &protos, &recipes);
    let mut broken = valid.clone();
    let w = broken.width;
    let h = broken.height;
    // Find free boundary tiles on opposite local edges at the same y and place
    // outward-facing belts so they flow head-on across the 2x2 seam.
    let mut site = None;
    'outer: for y in 0..h {
        let free = |layout: &Layout, x: i32, y: i32| {
            !layout
                .ids()
                .any(|id| layout.rect(&protos, id).contains_tile(x, y))
        };
        if free(&broken, 0, y) && free(&broken, w - 1, y) {
            site = Some(y);
            break 'outer;
        }
    }
    let y = site.expect("free seam row");
    let belt = protos.id("express-transport-belt").unwrap();
    broken.insert(&protos, EntitySpec::new(belt, 0, y, WEST)).unwrap();
    broken.insert(&protos, EntitySpec::new(belt, w - 1, y, EAST)).unwrap();
    let g = grade("cross_seam_head_on", &broken, &catalog, &protos, &recipes);
    eprintln!("cross_seam_head_on grade valid={} violations={:?}", g.valid, g.violations);
    assert!(!g.valid, "head-on belts colliding across the 2x2 seam must be rejected");
}

#[test]
fn backwards_pump_rejected() {
    let (catalog, protos, recipes) = load_original();
    let valid = baseline_layout(&catalog, &protos, &recipes);
    let broken = mutate_backwards_pump(&valid, &protos, &recipes).expect("find active 2-pipe trunk");
    let g = grade("backwards_pump", &broken, &catalog, &protos, &recipes);
    eprintln!("backwards_pump grade valid={} spm={:.2} fluid={:.1} item={:.2} violations={:?}", g.valid, g.effective_spm, g.fluid_sat_pct, g.item_throughput_pct, g.violations);
    assert!(!g.valid, "reversed pump in an active fluid trunk must be rejected");
}

#[test]
fn adjacent_non_overlapping_roboports_not_connected() {
    let (catalog, protos, recipes) = load_original();
    let mut l = Layout::new(100, 100);
    let sub = protos.id("substation").unwrap();
    l.insert(&protos, EntitySpec::new(sub, 30, 34, NORTH)).unwrap();
    l.insert(&protos, EntitySpec::new(sub, 80, 34, NORTH)).unwrap();
    // Logistic zones: left roboport (23,40) -> x0=0,x1=50; right (73,40)
    // -> x0=50,x1=100. They touch at the exclusive edge x==50 without sharing a tile.
    let rp = protos.id("roboport").unwrap();
    let left_rp = l.insert(&protos, EntitySpec::new(rp, 23, 40, NORTH)).unwrap();
    l.logistics_mut(left_rp).robots = 50;
    let right_rp = l.insert(&protos, EntitySpec::new(rp, 73, 40, NORTH)).unwrap();
    l.logistics_mut(right_rp).robots = 50;

    let am3 = protos.id("assembling-machine-3").unwrap();
    let prod = l
        .insert(
            &protos,
            EntitySpec::new(am3, 31, 40, NORTH)
                .with_recipe(recipes.id("copper-cable").unwrap())
                .with_modules(&[protos.module_id("productivity-module-2").unwrap(); 4]),
        )
        .unwrap();
    l.insert(&protos, EntitySpec::new(protos.id("passive-provider-chest").unwrap(), 35, 40, NORTH)).unwrap();
    l.insert(&protos, EntitySpec::new(protos.id("bulk-inserter").unwrap(), 34, 40, WEST)).unwrap();

    let cons = l
        .insert(
            &protos,
            EntitySpec::new(am3, 79, 40, NORTH)
                .with_recipe(recipes.id("electronic-circuit").unwrap())
                .with_modules(&[protos.module_id("productivity-module-2").unwrap(); 4]),
        )
        .unwrap();
    let req = l.insert(&protos, EntitySpec::new(protos.id("requester-chest").unwrap(), 77, 40, NORTH)).unwrap();
    l.logistics_mut(req).requests.push(("copper-cable".into(), 100));
    l.insert(&protos, EntitySpec::new(protos.id("bulk-inserter").unwrap(), 78, 40, WEST)).unwrap();

    let prob = RoutingProblem {
        scenario_id: "touching_roboports".into(),
        description: String::new(),
        base_layout: l.clone(),
        fluid_demands: Vec::new(),
        item_demands: vec![ItemFlowDemand {
            name: "cable".into(),
            item: "copper-cable".into(),
            producers: vec![prod],
            consumers: vec![cons],
            required_ips: 1.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: false,
                bots: true,
            },
        }],
        require_internal_power: false,
        require_roboport_gap: false,
        catalog: &catalog,
        protos: &protos,
        recipes: &recipes,
    };
    let g = verify_factory_routes(&prob, &l, 0.0);
    eprintln!("touching roboports delivered={} frac={}", g.item_delivered_ips, g.min_demand_fraction);
    assert!(
        g.item_delivered_ips < 0.5,
        "edge-touching roboport boxes must not form one logistic network (delivered {})",
        g.item_delivered_ips
    );
}

/// Live 2x2 Factorio 2.1.25 runs show robot round-trips (loaded leg + empty dispatch +
/// charging detour + non-nearest provider selection) draw ~3.2x the nearest-provider
/// loaded hop energy, not 1.85x. A single roboport (2.0 MW charging) servicing 16 ips
/// across a 30-tile hop saturates its 4 charging pads in live Factorio and must report
/// charging_utilization >= 0.95 (rather than falsely looking uncongested at ~0.59).
#[test]
fn calibrated_robot_charging_catches_live_congested_stamp() {
    let (catalog, protos, recipes) = load_original();
    let mut l = Layout::new(90, 90);
    let rp = l.insert(&protos, EntitySpec::new(protos.id("roboport").unwrap(), 42, 38, NORTH)).unwrap();
    l.logistics_mut(rp).robots = 200;
    let sub = protos.id("substation").unwrap();
    for sx in [26, 42, 58] {
        l.insert(&protos, EntitySpec::new(sub, sx, 44, NORTH)).unwrap();
    }

    let am3 = protos.id("assembling-machine-3").unwrap();
    let prod = l
        .insert(
            &protos,
            EntitySpec::new(am3, 24, 39, NORTH)
                .with_recipe(recipes.id("copper-cable").unwrap())
                .with_modules(&[protos.module_id("productivity-module-2").unwrap(); 4]),
        )
        .unwrap();
    // Output chest at x=28, requester chest at x=58 -> 30-tile loaded hop inside one roboport.
    l.insert(&protos, EntitySpec::new(protos.id("bulk-inserter").unwrap(), 27, 40, WEST)).unwrap();
    l.insert(&protos, EntitySpec::new(protos.id("passive-provider-chest").unwrap(), 28, 40, NORTH)).unwrap();

    let cons = l
        .insert(
            &protos,
            EntitySpec::new(am3, 60, 39, NORTH)
                .with_recipe(recipes.id("electronic-circuit").unwrap())
                .with_modules(&[protos.module_id("productivity-module-2").unwrap(); 4]),
        )
        .unwrap();
    let req = l.insert(&protos, EntitySpec::new(protos.id("requester-chest").unwrap(), 58, 40, NORTH)).unwrap();
    l.logistics_mut(req).requests.push(("copper-cable".into(), 200));
    l.insert(&protos, EntitySpec::new(protos.id("bulk-inserter").unwrap(), 59, 40, WEST)).unwrap();

    let prob = RoutingProblem {
        scenario_id: "calibrated_charging".into(),
        description: String::new(),
        base_layout: l.clone(),
        fluid_demands: Vec::new(),
        item_demands: vec![ItemFlowDemand {
            name: "cable".into(),
            item: "copper-cable".into(),
            producers: vec![prod],
            consumers: vec![cons],
            required_ips: 16.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: false,
                bots: true,
            },
        }],
        require_internal_power: false,
        require_roboport_gap: false,
        catalog: &catalog,
        protos: &protos,
        recipes: &recipes,
    };
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert!(
        g.bot_charging_utilization >= 0.95,
        "16 ips over 30 tiles on 1 roboport saturates live Factorio charging pads, \
         but verifier under-estimated utilization at {:.3}",
        g.bot_charging_utilization
    );
}

/// Ignored helper invoked by `harness/strangle_live.py` to export blueprints and
/// Rust grades for the real 2x2 headless Factorio scorecard.
#[test]
#[ignore]
fn export_strangle_live_cases() {
    let out_dir = std::env::var("STRANGLE_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("harness/runtime/strangle_before/cases"));
    std::fs::create_dir_all(&out_dir).unwrap();
    let (catalog, protos, recipes) = load_original();
    let write = |name: &str, layout: &Layout, cat: &Catalog, pr: &ProtoTable, rc: &RecipeIndex| {
        let bp = layout_to_blueprint(layout, pr, rc, name);
        std::fs::write(out_dir.join(format!("{name}.bp")), factorio_data::encode_blueprint(&bp)).unwrap();
        let g = verify_and_evaluate_factory(name, layout, cat, pr, rc, DEFAULT_MIN_SPM);
        std::fs::write(out_dir.join(format!("{name}.grade.json")), serde_json::to_string_pretty(&g).unwrap()).unwrap();
    };
    let baseline = baseline_layout(&catalog, &protos, &recipes);
    // Hybrid uses the extended catalog for Rust grading/blueprint export.
    let (ext_cat, ext_protos, ext_recipes, hybrid) = hybrid_smoke::build_smoke();
    write("hybrid_smoke", &hybrid, &ext_cat, &ext_protos, &ext_recipes);
    write("baseline", &baseline, &catalog, &protos, &recipes);
    write("interior_power", &pad_layout(&baseline, &protos, 20), &catalog, &protos, &recipes);
    write("bar_one", &mutate_passive_bar(&baseline, &protos, Some(1)), &catalog, &protos, &recipes);
    write("requests_one", &mutate_requests_one(&baseline, &protos), &catalog, &protos, &recipes);
    write("wagon_one", &mutate_wagon_counts_one(&baseline, &protos), &catalog, &protos, &recipes);
    if let Some(pump) = mutate_backwards_pump(&baseline, &protos, &recipes) {
        write("backwards_pump", &pump, &catalog, &protos, &recipes);
    }
    let g = verify_and_evaluate_factory("hybrid_smoke", &hybrid, &ext_cat, &ext_protos, &ext_recipes, DEFAULT_MIN_SPM);
    eprintln!("EXPORTED hybrid_smoke grade: valid={} spm={:.2} item={:.3}% di={:.1} belt={:.1} bot={:.1} violations={:?}",
        g.valid, g.effective_spm, g.item_throughput_pct, g.di_ips, g.belt_ips, g.bot_ips, g.violations);
}

fn rect_check(layout: &Layout, protos: &ProtoTable, x: i32, y: i32) -> bool {
    (x..x + 2).any(|px| (y..y + 2).any(|py| layout.ids().any(|id| layout.rect(protos, id).contains_tile(px, py))))
}
