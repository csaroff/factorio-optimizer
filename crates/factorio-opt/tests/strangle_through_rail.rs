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

/// Helper: strip any `straight-rail` tiles outside the 24-tile stop stub `[sx-22..=sx]`
/// and remove all `rail-signal`s so the layout represents a dead-end parked dock.
fn make_dead_end_station(layout: &Layout, protos: &ProtoTable) -> Layout {
    let mut out = Layout::new(layout.width, layout.height);
    let stop = layout
        .ids()
        .find(|&id| protos.get(layout.proto(id)).name == "train-stop")
        .expect("layout must have a train-stop");
    let (sx, sy) = layout.pos(stop);
    let ry = sy - 2;

    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let (x, y) = layout.pos(id);
        if name == "rail-signal" || name == "rail-chain-signal" {
            continue;
        }
        if name == "straight-rail" && y == ry && (x < sx - 22 || x > sx) {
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
    out
}

/// Helper: extend the existing eastbound station's track edge-to-edge along its
/// rail row `ry` (clearing only nothing—expects an unobstructed row) and optionally
/// place rear + exit eastbound `rail-signal`s (`dir = WEST`, `y = ry + 2`).
fn make_through_rail_station(layout: &Layout, protos: &ProtoTable, with_signals: bool) -> Layout {
    let mut out = Layout::new(layout.width, layout.height);
    let stop = layout
        .ids()
        .find(|&id| protos.get(layout.proto(id)).name == "train-stop")
        .expect("layout must have a train-stop");
    let (sx, sy) = layout.pos(stop);
    let ry = sy - 2;

    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let (x, y) = layout.pos(id);
        if name == "rail-signal" || name == "rail-chain-signal" {
            continue;
        }
        if name == "straight-rail" && y == ry {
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
        out.insert(protos, EntitySpec::new(pid_rail, x, ry, EAST))
            .expect("through-rail corridor must be clear edge-to-edge");
    }

    if with_signals {
        let pid_sig = protos.id("rail-signal").unwrap();
        // Right-hand side of eastbound track is south (y = ry + 2 = sy), facing WEST (dir 12).
        out.insert(protos, EntitySpec::new(pid_sig, sx - 21, sy, WEST))
            .expect("place rear eastbound rail-signal");
        out.insert(protos, EntitySpec::new(pid_sig, sx + 2, sy, WEST))
            .expect("place exit eastbound rail-signal");
    }

    out
}

/// Build a routed baseline factory whose station sits on an unobstructed row at the
/// bottom of the 144x144 grid so we can toggle dead-end vs through-rail cleanly.
fn build_routed_baseline(catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let mut seed = baseline::seed(catalog, protos, recipes);
    // Pre-place an eastbound station near the bottom open corridor (y = 134, stop at x = 72)
    // so both dead-end and through-rail variants have an unobstructed corridor.
    let pid_rail = protos.id("straight-rail").unwrap();
    let pid_stop = protos.id("train-stop").unwrap();
    let pid_wagon = protos.id("cargo-wagon").unwrap();
    let pid_arm = protos.id("bulk-inserter").unwrap();
    let pid_chest = protos.id("passive-provider-chest").unwrap();
    let ry = 132i32;
    let sx = 72i32;
    for dx in (0..=22).step_by(2) {
        seed.insert(protos, EntitySpec::new(pid_rail, sx - dx, ry, EAST))
            .expect("place rail stub");
    }
    let stop = seed
        .insert(protos, EntitySpec::new(pid_stop, sx, ry + 2, EAST))
        .expect("place train-stop");
    seed.logistics_mut(stop).station = Some("Nauvis imports".into());
    for (dx, items, arms) in [
        (
            12,
            &[("iron-plate", 70u32), ("copper-plate", 100), ("steel-plate", 20)][..],
            &["iron-plate", "iron-plate", "copper-plate", "copper-plate", "steel-plate"][..],
        ),
        (
            19,
            &[("coal", 100u32), ("stone", 100), ("space-science-pack", 100)][..],
            &["coal", "stone", "space-science-pack"][..],
        ),
    ] {
        let w = seed
            .insert(protos, EntitySpec::new(pid_wagon, sx - dx, ry, EAST))
            .expect("place cargo-wagon");
        for &(item, weight) in items {
            seed.logistics_mut(w).cargo.push((item.into(), weight));
        }
        for (i, &item) in arms.iter().enumerate() {
            let px = sx - dx + i as i32;
            let arm = seed
                .insert(protos, EntitySpec::new(pid_arm, px, ry - 1, 8))
                .expect("place wagon unload arm");
            seed.logistics_mut(arm).filters.push(item.into());
            seed.insert(protos, EntitySpec::new(pid_chest, px, ry - 2, 0))
                .expect("place wagon unload chest");
        }
    }
    let (problem, _) = build_routing_problem_for_layout(
        &seed,
        catalog,
        protos,
        recipes,
        AllowedModes::default(),
    )
    .expect("complete production chain");
    ProductionRouter.route(&problem).layout
}

#[test]
fn dead_end_train_station_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    let dead_end = make_dead_end_station(&routed, &protos);

    let g = verify_and_evaluate_factory(
        "dead_end_station",
        &dead_end,
        &catalog,
        &protos,
        &recipes,
        DEFAULT_MIN_SPM,
    );
    assert!(
        !g.valid,
        "a 24-tile dead-end train stub where no train can enter or leave must be rejected, got valid=true (spm={:.1})",
        g.effective_spm
    );
    assert!(
        g.violations
            .iter()
            .any(|v| v.contains("through_rail") || v.contains("incomplete_train_track")),
        "expected a through-rail violation, got: {:?}",
        g.violations
    );
}

#[test]
fn unsignaled_through_rail_station_is_rejected() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    let unsignaled = make_through_rail_station(&routed, &protos, false);

    let g = verify_and_evaluate_factory(
        "unsignaled_through_rail",
        &unsignaled,
        &catalog,
        &protos,
        &recipes,
        DEFAULT_MIN_SPM,
    );
    assert!(
        !g.valid,
        "a through-rail station without entry/exit rail-signals must be rejected so 2x2 trains cannot deadlock"
    );
    assert!(
        g.violations.iter().any(|v| v.contains("rail_signal")),
        "expected a rail-signal violation, got: {:?}",
        g.violations
    );
}

#[test]
fn signaled_through_rail_station_is_accepted() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    let signaled = make_through_rail_station(&routed, &protos, true);

    let g = verify_and_evaluate_factory(
        "signaled_through_rail",
        &signaled,
        &catalog,
        &protos,
        &recipes,
        DEFAULT_MIN_SPM,
    );
    assert!(
        g.valid,
        "a properly signaled edge-to-edge through-rail 7-science factory must pass, got violations: {:?}",
        g.violations
    );
    assert!(g.effective_spm >= DEFAULT_MIN_SPM);
}

#[test]
fn undersized_wagon_slot_allocation_triggers_train_throughput_violation() {
    let (catalog, protos, recipes) = load_env();
    let routed = build_routed_baseline(&catalog, &protos, &recipes);
    let mut signaled = make_through_rail_station(&routed, &protos, true);

    // Shrink copper-plate's cargo weight to the minimum legal value (16) while
    // iron/steel stay at 100, leaving copper with only 3 of 40 wagon slots
    // (~300 plates per train -> swap/depot ceiling well below 30.8 SPM demand).
    for id in signaled.ids().collect::<Vec<_>>() {
        if protos.get(signaled.proto(id)).name == "cargo-wagon" {
            for (item, weight) in &mut signaled.logistics_mut(id).cargo {
                if item == "copper-plate" {
                    *weight = 16;
                }
            }
        }
    }

    let g = verify_and_evaluate_factory(
        "starved_wagon_slots",
        &signaled,
        &catalog,
        &protos,
        &recipes,
        DEFAULT_MIN_SPM,
    );
    assert!(
        !g.valid,
        "a wagon with too few copper-plate slots to sustain live train turnaround must be rejected"
    );
    assert!(
        g.violations
            .iter()
            .any(|v| v.contains("train_depot_throughput_exceeded:copper-plate")),
        "expected train_depot_throughput_exceeded:copper-plate, got: {:?}",
        g.violations
    );
}
