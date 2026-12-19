//! Narrative scenario tests enforcing real Factorio 2.1.25 train ingress/egress.
//!
//! A stampable megabase must drop onto a real rail line without trapping its
//! trains inside a 24-tile dead-end stub:
//!   1. Every eastbound `train-stop` must sit on an unbroken edge-to-edge
//!      `straight-rail` corridor across the full stamp width `(0..W).step_by(2)`.
//!   2. The parked 1-2 train must sit cleanly inside the stamp (`sx >= 22`,
//!      `sx <= W - 4`) so adjacent tiled copies never clip each other.
//!   3. Real eastbound `rail-signal`s (`dir = WEST`, on the south/right side of
//!      the eastbound rail at `y = ry + 2`) must bracket the station (one rear
//!      signal at `x <= sx - 21`, one exit signal at `x >= sx + 2`) so 2x2
//!      tiled copies form deadlock-free signaled blocks.

use std::path::PathBuf;

use factorio_data::Catalog;
use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
use factorio_layout::geometry::{EAST, WEST};
use factorio_layout::{EntitySpec, Layout, ProtoTable};
use factorio_opt::router::{AllowedModes, FreeFormRouter};
use factorio_opt::synth::{
    build_routing_problem_for_layout, verify_and_evaluate_factory, DEFAULT_MIN_SPM,
};
use factorio_opt::synth_candidates::baseline;
use factorio_opt::ProductionRouter;

fn load_env() -> (Catalog, ProtoTable, RecipeIndex) {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("data/catalog.json");
    let catalog = Catalog::load(&p).expect("load data/catalog.json");
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    (catalog, protos, recipes)
}

const INLINE_ITEMS: [(&str, usize); 6] = [
    ("copper-plate", 2),
    ("iron-plate", 2),
    ("stone", 1),
    ("coal", 1),
    ("steel-plate", 1),
    ("space-science-pack", 1),
];
const RY: i32 = 150;

fn stop_xs(layout: &Layout, protos: &ProtoTable) -> Vec<i32> {
    let mut xs: Vec<i32> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "train-stop")
        .map(|id| layout.pos(id).0)
        .collect();
    xs.sort();
    xs
}

/// Rebuild the routed layout's mainline row: `full` lays an edge-to-edge rail
/// (otherwise only each stop's 24-tile stub), `signals` brackets every stop.
fn rebuild_row(layout: &Layout, protos: &ProtoTable, full: bool, signals: bool) -> Layout {
    let xs = stop_xs(layout, protos);
    let mut out = Layout::new(layout.width, layout.height);
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let (x, y) = layout.pos(id);
        if name == "rail-signal" || name == "rail-chain-signal" || (name == "straight-rail" && y == RY) {
            continue;
        }
        let mut spec = EntitySpec::new(layout.proto(id), x, y, layout.dir(id));
        if let Some(r) = layout.recipe(id) {
            spec = spec.with_recipe(r);
        }
        let mods: Vec<_> = layout.modules(id).iter().collect();
        if !mods.is_empty() {
            spec = spec.with_modules(&mods);
        }
        let new_id = out.insert(protos, spec).expect("clone entity");
        *out.logistics_mut(new_id) = layout.logistics(id).clone();
    }
    let pid_rail = protos.id("straight-rail").unwrap();
    for x in (0..out.width).step_by(2) {
        if full || xs.iter().any(|&sx| x >= sx - 22 && x <= sx) {
            out.insert(protos, EntitySpec::new(pid_rail, x, RY, EAST)).expect("rail row clear");
        }
    }
    if signals {
        let pid_sig = protos.id("rail-signal").unwrap();
        for &sx in &xs {
            // Right-hand side of the eastbound track (south), facing WEST.
            out.insert(protos, EntitySpec::new(pid_sig, sx - 21, RY + 2, WEST)).expect("rear signal");
            out.insert(protos, EntitySpec::new(pid_sig, sx + 2, RY + 2, WEST)).expect("exit signal");
        }
    }
    out
}

/// Routed baseline whose six single-item stations sit inline and serial on
/// one mainline below the machines: `===[Copper]==[Iron]==[Stone]==[Coal]==[Steel]==[Space]==`.
fn build_routed_baseline(catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let src = baseline::seed(catalog, protos, recipes);
    // Widen by four tiles so the sixth stop stays clear of the east stamp edge.
    let mut seed = Layout::new(148, src.height);
    for id in src.ids() {
        let (x, y) = src.pos(id);
        let mut spec = EntitySpec::new(src.proto(id), x, y, src.dir(id));
        if let Some(r) = src.recipe(id) {
            spec = spec.with_recipe(r);
        }
        let mods: Vec<_> = src.modules(id).iter().collect();
        if !mods.is_empty() {
            spec = spec.with_modules(&mods);
        }
        seed.insert(protos, spec).unwrap();
    }
    let pid_rail = protos.id("straight-rail").unwrap();
    let pid_stop = protos.id("train-stop").unwrap();
    let pid_wagon = protos.id("cargo-wagon").unwrap();
    let pid_arm = protos.id("bulk-inserter").unwrap();
    let pid_chest = protos.id("passive-provider-chest").unwrap();
    for x in (0..seed.width).step_by(2) {
        seed.insert(protos, EntitySpec::new(pid_rail, x, RY, EAST)).unwrap();
    }
    for (i, &(item, arms)) in INLINE_ITEMS.iter().enumerate() {
        let sx = 22 + 24 * i as i32;
        let stop = seed.insert(protos, EntitySpec::new(pid_stop, sx, RY + 2, EAST)).unwrap();
        seed.logistics_mut(stop).station = Some(format!("Nauvis {item}"));
        for dx in [12, 19] {
            let w = seed.insert(protos, EntitySpec::new(pid_wagon, sx - dx, RY, EAST)).unwrap();
            seed.logistics_mut(w).cargo.push((item.into(), 100));
            for a in 0..arms {
                let px = sx - dx + a as i32;
                let arm = seed.insert(protos, EntitySpec::new(pid_arm, px, RY - 1, 8)).unwrap();
                seed.logistics_mut(arm).filters.push(item.into());
                seed.insert(protos, EntitySpec::new(pid_chest, px, RY - 2, 0)).unwrap();
            }
        }
    }
    let (problem, _) =
        build_routing_problem_for_layout(&seed, catalog, protos, recipes, AllowedModes::default())
            .expect("complete production chain");
    rebuild_row(&ProductionRouter.route(&problem).layout, protos, true, true)
}

fn grade(label: &str, layout: &Layout) -> Vec<String> {
    let (catalog, protos, recipes) = load_env();
    verify_and_evaluate_factory(label, layout, &catalog, &protos, &recipes, DEFAULT_MIN_SPM).violations
}

#[test]
fn dead_end_train_station_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    // Only 24-tile stubs under each parked consist: no train can enter or leave.
    let v = grade("dead_end_station", &rebuild_row(&routed, &protos, false, true));
    assert!(
        v.iter().any(|v| v.contains("through_rail") || v.contains("incomplete_train_track")),
        "expected a through-rail violation, got: {v:?}"
    );
}

#[test]
fn unsignaled_through_rail_station_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    let v = grade("unsignaled", &rebuild_row(&routed, &protos, true, false));
    assert!(v.iter().any(|v| v.contains("rail_signal")), "expected a rail-signal violation, got: {v:?}");
}

#[test]
fn inline_serial_six_stop_mainline_is_legal_but_capped_by_serial_blocking() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    assert_eq!(stop_xs(&routed, &protos).len(), 6);
    // The topology itself is legal under Option C: no rail or cargo violation.
    // But six stops parked on one mainline block each other (1/12 duty), so the
    // 20 copper/s demand of a 30.8 SPM factory cannot be met on this geometry.
    let v = grade("inline_serial", &routed);
    assert!(!v.is_empty(), "expected the serial duty cycle to cap copper");
    assert!(
        v.iter().all(|v| v.starts_with("train_depot_throughput_exceeded")),
        "inline serial stops must only fail on throughput, got: {v:?}"
    );
}

#[test]
fn mixed_item_wagon_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let mut layout = build_routed_baseline(&catalog, &protos, &recipes);
    let wagon = layout.ids().find(|&id| protos.get(layout.proto(id)).name == "cargo-wagon").unwrap();
    layout.logistics_mut(wagon).cargo.push(("coal".into(), 100));
    let v = grade("mixed_wagon", &layout);
    assert!(v.iter().any(|v| v.starts_with("mixed_cargo_wagon")), "got: {v:?}");
}

#[test]
fn mixed_item_station_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let mut layout = build_routed_baseline(&catalog, &protos, &recipes);
    // The front wagon of the copper stop now carries iron: each wagon is pure,
    // but the stop serves two items, which the v2 contract forbids.
    let sx = stop_xs(&layout, &protos)[0];
    let front = layout
        .ids()
        .find(|&id| protos.get(layout.proto(id)).name == "cargo-wagon" && layout.pos(id) == (sx - 12, RY))
        .unwrap();
    layout.logistics_mut(front).cargo = vec![("iron-plate".into(), 100)];
    let v = grade("mixed_station", &layout);
    assert!(v.iter().any(|v| v == "mixed_cargo_station"), "got: {v:?}");
}

#[test]
fn baseline_pull_off_sidings_pass_v2() {
    let (catalog, protos, recipes) = load_env();
    let seed = baseline::seed(&catalog, &protos, &recipes);
    let (problem, _) =
        build_routing_problem_for_layout(&seed, &catalog, &protos, &recipes, AllowedModes::default()).unwrap();
    let routed = ProductionRouter.route(&problem).layout;
    // Six dedicated single-item stations, each on its own pull-off siding.
    assert_eq!(stop_xs(&routed, &protos).len(), 6);
    let v = grade("baseline", &routed);
    assert!(v.is_empty(), "got: {v:?}");
}

/// Routed baseline whose six stations each sit on a `ry + 6` pull-off siding.
fn routed_pull_off_baseline(catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let seed = baseline::seed(catalog, protos, recipes);
    let (problem, _) =
        build_routing_problem_for_layout(&seed, catalog, protos, recipes, AllowedModes::default()).unwrap();
    ProductionRouter.route(&problem).layout
}

/// Drop the south-west station one more rung, to `ry + 12`: its stop, consist,
/// loaders and siding signals move down six tiles onto a fresh rail rung. The
/// `ry + 6` siding stays in place as the ladder's middle rung. With
/// `keep_merge = false`, the `ry + 6` rung also loses its east merge curve, so
/// the new rung becomes a dead-end stub.
fn drop_station_one_rung(layout: &Layout, protos: &ProtoTable, keep_merge: bool) -> Layout {
    let stop = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "train-stop")
        .max_by_key(|&id| (layout.pos(id).1, -layout.pos(id).0))
        .unwrap();
    let (sx, sy) = layout.pos(stop);
    let y_side = sy - 2;
    let moved = |name: &str, (x, y): (i32, i32)| {
        !name.contains("rail") || name.contains("signal")
    } && x >= sx - 25 && x <= sx + 2 && (y_side - 3..=y_side + 3).contains(&y);
    let mut out = Layout::new(layout.width, layout.height);
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let (x, mut y) = layout.pos(id);
        if !keep_merge && name == "curved-rail-a" && y == y_side && x > sx {
            continue;
        }
        if moved(name, (x, y)) {
            y += 6;
        }
        let mut spec = EntitySpec::new(layout.proto(id), x, y, layout.dir(id));
        if let Some(r) = layout.recipe(id) {
            spec = spec.with_recipe(r);
        }
        let mods: Vec<_> = layout.modules(id).iter().collect();
        if !mods.is_empty() {
            spec = spec.with_modules(&mods);
        }
        let new_id = out.insert(protos, spec).expect("ladder rung clear");
        *out.logistics_mut(new_id) = layout.logistics(id).clone();
    }
    let pid_rail = protos.id("straight-rail").unwrap();
    for x in (sx - 22..=sx + 2).step_by(2) {
        out.insert(protos, EntitySpec::new(pid_rail, x, y_side + 6, EAST)).expect("rung rail clear");
    }
    out
}

#[test]
fn pull_off_siding_off_mainline_passes_imports() {
    let (catalog, protos, recipes) = load_env();
    let routed = routed_pull_off_baseline(&catalog, &protos, &recipes);
    let v = grade("pull_off", &routed);
    assert!(!v.iter().any(|v| v.contains("through_rail")), "got: {v:?}");
}

#[test]
fn stacked_ladder_siding_resolves_through_middle_rung() {
    let (catalog, protos, recipes) = load_env();
    let routed = routed_pull_off_baseline(&catalog, &protos, &recipes);
    // ry + 12 -> ry + 6 (split and merge curves on both rungs) -> unbroken ry.
    let v = grade("ladder", &drop_station_one_rung(&routed, &protos, true));
    assert!(!v.iter().any(|v| v.contains("through_rail")), "got: {v:?}");
}

#[test]
fn dead_end_ladder_stub_fails_closed() {
    let (catalog, protos, recipes) = load_env();
    let routed = routed_pull_off_baseline(&catalog, &protos, &recipes);
    // Without the merge curve, trains reaching ry + 12 can never leave.
    let v = grade("ladder_stub", &drop_station_one_rung(&routed, &protos, false));
    assert!(v.iter().any(|v| v == "incomplete_through_rail"), "got: {v:?}");
}
