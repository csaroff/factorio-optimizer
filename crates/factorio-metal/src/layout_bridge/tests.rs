//! Layout bridge: conversion rules, cross-checks against the layout engine's
//! own brute-force reference, and GPU parity on real `Layout`s up to the
//! 256x256 / 1024-machine / 1024-beacon capacity.

use factorio_data::Catalog;
use factorio_layout::{
    recompute_from_scratch, EntityProto, EntitySpec, IncrementalLayout, Layer, Layout, ProtoTable, Role, NORTH,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::*;
use crate::cpu_ref::evaluate_cpu;
use crate::types::{GpuScore, MAX_ROBOPORTS, MAX_SUBSTATIONS, MAX_WIDTH};

/// Base 2.0 geometry plus the centrifuge, which the stock table omits.
fn protos() -> ProtoTable {
    let mut table = ProtoTable::base_2_0();
    let mut centrifuge = EntityProto::new("centrifuge", 3, 3);
    centrifuge.layer = Layer::Object;
    centrifuge.role = Role::Machine;
    centrifuge.powered = true;
    centrifuge.module_slots = 2;
    table.push(centrifuge);
    table
}

fn place(layout: &mut Layout, protos: &ProtoTable, name: &str, x: i32, y: i32, modules: &[&str]) {
    let proto = protos.id(name).unwrap_or_else(|| panic!("no proto {name}"));
    let ids: Vec<u8> = modules.iter().map(|m| protos.module_id(m).expect("module")).collect();
    layout.insert(protos, EntitySpec::new(proto, x, y, NORTH).with_modules(&ids)).expect("valid entity");
}

fn cpu(candidate: &CandidateLayout) -> GpuScore {
    evaluate_cpu(&CandidateBatch::from_layouts(std::slice::from_ref(candidate)).expect("valid"))[0]
}

/// A realistic dense block of 14-row bands: a beacon row, a row of machines
/// (every Nauvis kind, refineries included), a second beacon row, an inserter
/// row the bridge skips and a substation row; roboports along the bottom.
fn science_block(protos: &ProtoTable, width: i32, height: i32, kinds: &[&str], beacon_rows: bool) -> Layout {
    let mut layout = Layout::new(width, height);
    let prod = ["productivity-module-2"; 4];
    let mut k = 0;
    let mut y = 0;
    while y + 14 <= height - 4 {
        let mut x = 0;
        while x + 5 <= width {
            let kind = kinds[k % kinds.len()];
            k += 1;
            let size = if kind == "oil-refinery" { 5 } else { 3 };
            let slots = protos.get(protos.id(kind).expect("proto")).module_slots as usize;
            place(&mut layout, protos, kind, x, y + 3, &prod[..slots.min(4)]);
            if beacon_rows {
                place(&mut layout, protos, "beacon", x, y, &["speed-module-2", "speed-module-2"]);
                if k % 2 == 0 {
                    place(&mut layout, protos, "beacon", x, y + 8, &["speed-module-2", "efficiency-module-2"]);
                }
            }
            place(&mut layout, protos, "fast-inserter", x + 1, y + 11, &[]);
            x += size;
        }
        for sx in (0..width - 1).step_by(16) {
            place(&mut layout, protos, "substation", sx, y + 12, &[]);
        }
        y += 14;
    }
    for rx in (0..width - 3).step_by(48) {
        place(&mut layout, protos, "roboport", rx, height - 4, &[]);
    }
    layout
}

#[test]
fn modules_and_stats_follow_the_factorio_rules() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    let mut layout = Layout::new(32, 32);
    place(&mut layout, &protos, "assembling-machine-3", 0, 0, &["speed-module-2", "productivity-module-2"]);
    place(&mut layout, &protos, "centrifuge", 10, 0, &[]);
    // Productivity is not allowed in beacons: it must be dropped there.
    place(&mut layout, &protos, "beacon", 0, 10, &["speed-module-2", "productivity-module-2"]);
    place(&mut layout, &protos, "substation", 20, 20, &[]);
    place(&mut layout, &protos, "roboport", 24, 24, &[]);
    place(&mut layout, &protos, "transport-belt", 5, 5, &[]);
    place(&mut layout, &protos, "inserter", 6, 6, &[]);

    let bridged = bridge.convert(&layout).expect("convert");
    assert_eq!(bridged.skipped, 2, "belt and inserter are outside the batch model");
    let c = &bridged.candidate;
    assert_eq!((c.width, c.height), (32, 32));
    assert_eq!((c.machines.len(), c.beacons.len(), c.substations.len(), c.roboports.len()), (2, 1, 1, 1));

    let am3 = c.machines[0];
    assert_eq!(am3.kind, EntityKind::AssemblingMachine3 as u16);
    assert_eq!(am3.base_speed, 1.25);
    assert!((am3.own_speed_bonus - (0.3 - 0.1)).abs() < 1e-6, "speed-2 + prod-2 speed");
    assert!((am3.base_prod - 0.06).abs() < 1e-6);
    assert!((am3.consumption_bonus - 1.2).abs() < 1e-6);
    assert_eq!((am3.base_power_kw, am3.idle_drain_kw), (375.0, 12.5));

    let centrifuge = c.machines[1];
    assert_eq!(centrifuge.kind, EntityKind::Centrifuge as u16);
    assert_eq!((centrifuge.x, centrifuge.y), (10, 0));
    assert_eq!(centrifuge.base_power_kw, 350.0);

    let beacon = c.beacons[0];
    assert!((beacon.speed_bonus - 0.3).abs() < 1e-6);
    assert_eq!(beacon.prod_bonus, 0.0);
    assert!((beacon.consumption_bonus - 0.6).abs() < 1e-6, "only the speed module transmits");

    // from_layout is the one-shot convenience over the same bridge.
    assert_eq!(&CandidateLayout::from_layout(&protos, &layout).expect("convert"), c);
}

#[test]
fn catalog_stats_match_the_built_in_nauvis_table() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/catalog.json");
    let catalog = Catalog::load(path).expect("data/catalog.json");
    let protos = protos();
    let from_catalog = LayoutBridge::from_catalog(&protos, &catalog).expect("bridge");
    let built_in = LayoutBridge::nauvis(&protos).expect("bridge");
    assert_eq!(from_catalog.stats, built_in.stats, "built-in stats drifted from data/catalog.json");
}

#[test]
fn every_nauvis_machine_maps_to_its_kind_and_footprint() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    for (name, kind) in NAUVIS_MACHINES {
        let mut layout = Layout::new(16, 16);
        place(&mut layout, &protos, name, 2, 3, &[]);
        let candidate = bridge.convert(&layout).expect("convert").candidate;
        assert_eq!(candidate.machines.len(), 1, "{name}");
        let machine = candidate.machines[0];
        assert_eq!(machine.kind, kind as u16, "{name}");
        let proto = protos.get(protos.id(name).expect("proto"));
        let (w, h) = kind.footprint();
        assert_eq!((w as u8, h as u8), (proto.width, proto.height), "{name} footprint");
        let stats = nauvis_stats(kind);
        assert_eq!(machine.base_speed, stats.crafting_speed, "{name}");
        assert_eq!(machine.base_power_kw, stats.power_kw, "{name}");
    }
}

#[test]
fn unrepresentable_layouts_are_rejected() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");

    let mut negative = Layout::new(16, 16);
    place(&mut negative, &protos, "assembling-machine-3", -1, 0, &[]);
    assert!(matches!(bridge.convert(&negative), Err(Error::Layout(_))));

    let oversized = Layout::new(MAX_WIDTH as i32 + 1, 16);
    assert!(matches!(bridge.convert(&oversized), Err(Error::Bounds { .. })));

    let mut crowded = Layout::new(64, 64);
    for _ in 0..=MAX_ROBOPORTS {
        place(&mut crowded, &protos, "roboport", 0, 0, &[]);
    }
    assert!(matches!(bridge.convert(&crowded), Err(Error::Capacity { what: "roboports", .. })));

    // A prototype table with different supply geometry cannot be scored by
    // the fixed-radius kernel.
    let mut odd = protos.clone();
    let beacon = odd.id("beacon").expect("beacon") as usize;
    odd.entities[beacon].role = Role::Beacon { supply_distance: 4, distribution_effectivity_permille: 1500 };
    assert!(matches!(LayoutBridge::nauvis(&odd), Err(Error::Layout(_))));

    let mut unknown = protos.clone();
    let mut am2 = EntityProto::new("assembling-machine-2", 3, 3);
    am2.role = Role::Machine;
    unknown.push(am2);
    assert!(matches!(LayoutBridge::nauvis(&unknown), Err(Error::Layout(_))));
}

/// The batch rules and the layout engine's independent brute-force reference
/// agree wherever their definitions coincide (in-bounds, bridged entities).
#[test]
fn cpu_reference_agrees_with_the_layout_engine() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    let mut layout = science_block(&protos, 144, 144, &["assembling-machine-3", "chemical-plant", "oil-refinery", "lab"], true);
    // Drop the skipped entities: the layout engine counts their power and tiles.
    let skipped: Vec<_> = layout.ids().filter(|&id| protos.get(layout.proto(id)).role == Role::Plain).collect();
    for id in skipped {
        layout.remove(id).expect("remove");
    }
    let report = recompute_from_scratch(&protos, &layout);
    let score = cpu(&bridge.convert(&layout).expect("convert").candidate);
    assert_eq!(report.conflict_tiles, 0, "fixture must be collision-free");
    assert_eq!(score.collision_pairs, 0);
    assert_eq!(score.unpowered_count, report.unpowered);
    assert_eq!(score.total_beacon_links as u64, report.beacon_links);
    assert_eq!(score.occupied_tiles as u64, report.occupied_tiles);
    assert!(score.total_beacon_links > 0 && report.powered_entities > 100);
}

/// Roboport zone violations as the layout engine counts them: the
/// incremental report and the brute-force reference must agree too.
fn engine_roboport_violations(protos: &ProtoTable, layout: &Layout) -> u32 {
    let reference = recompute_from_scratch(protos, layout).roboport_zone_violations;
    let mut incremental = IncrementalLayout::from_layout(protos.clone(), layout.clone()).expect("incremental");
    let report = incremental.report().roboport_zone_violations;
    assert_eq!(reference, report, "layout engine disagrees with itself");
    report
}

fn roboport_layout(protos: &ProtoTable, width: i32, height: i32, ports: &[(i32, i32)]) -> Layout {
    let mut layout = Layout::new(width, height);
    for &(x, y) in ports {
        place(&mut layout, protos, "roboport", x, y, &[]);
    }
    layout
}

/// `baseline` runs one bot network per stamp: neighbouring roboports must
/// have touching or overlapping zones, or bots cannot cross between them.
/// The batch evaluator compared distinct roboports at offset (0, 0), so it
/// rejected exactly the networks a bot factory needs.
#[test]
fn a_connected_intra_stamp_network_is_legal() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    // A 2x2 grid of roboports 50 tiles apart: their 50x50 zones tile the
    // middle of a 144x144 stamp, and the outer zones keep a 27-tile gap to
    // the neighbouring copies.
    let layout = roboport_layout(&protos, 144, 144, &[(40, 40), (90, 40), (40, 90), (90, 90)]);
    assert_eq!(engine_roboport_violations(&protos, &layout), 0);
    let score = cpu(&bridge.convert(&layout).expect("convert").candidate);
    assert_eq!(score.roboport_violations, 0, "overlapping zones inside one stamp are one network");
}

/// Zones that come too close across the stamp border break the tiling, in
/// every direction. The batch evaluator only shifted the lower-index zone by
/// (+W, 0), (0, +H) and (+W, +H), so it missed the anti-diagonal.
#[test]
fn zones_too_close_across_any_stamp_border_are_violations() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    // Bottom-left and top-right corners: the bottom-left zone shifted by
    // (+W, -H) overlaps the top-right one.
    let layout = roboport_layout(&protos, 144, 144, &[(0, 118), (118, 0)]);
    let expected = engine_roboport_violations(&protos, &layout);
    assert!(expected > 0, "the layout engine rejects the anti-diagonal");
    let score = cpu(&bridge.convert(&layout).expect("convert").candidate);
    assert_eq!(score.roboport_violations, expected, "anti-diagonal tiling neighbour");

    // Left and right edges: only the horizontal neighbour copies collide.
    let layout = roboport_layout(&protos, 144, 144, &[(0, 70), (118, 70)]);
    let expected = engine_roboport_violations(&protos, &layout);
    assert!(expected > 0);
    assert_eq!(cpu(&bridge.convert(&layout).expect("convert").candidate).roboport_violations, expected);
}

/// Random roboport fields, scored by the batch rules and by the layout
/// engine: the counts must be identical, not just agree on zero.
#[test]
fn roboport_violations_match_the_layout_engine_on_random_fields() {
    let protos = protos();
    let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
    let mut rng = StdRng::seed_from_u64(0x0B07_5EED);
    let mut nonzero = 0;
    for _ in 0..300 {
        let layout = random_roboport_field(&protos, &mut rng);
        let expected = engine_roboport_violations(&protos, &layout);
        let score = cpu(&bridge.convert(&layout).expect("convert").candidate);
        assert_eq!(score.roboport_violations, expected, "{}x{} {:?}", layout.width, layout.height, roboports_of(&protos, &layout));
        nonzero += (expected > 0) as u32;
    }
    assert!(nonzero > 50 && nonzero < 290, "corpus should mix legal and illegal fields, got {nonzero}");
}

fn random_roboport_field(protos: &ProtoTable, rng: &mut StdRng) -> Layout {
    let width = rng.gen_range(48..=256);
    let height = rng.gen_range(48..=256);
    let count = rng.gen_range(1..=10);
    let ports: Vec<(i32, i32)> =
        (0..count).map(|_| (rng.gen_range(0..=width - 4), rng.gen_range(0..=height - 4))).collect();
    roboport_layout(protos, width, height, &ports)
}

fn roboports_of(protos: &ProtoTable, layout: &Layout) -> Vec<(i32, i32)> {
    layout.ids().filter(|&id| protos.get(layout.proto(id)).name == "roboport").map(|id| layout.pos(id)).collect()
}

/// Canonical `factorio-eval` runs labs at `researching_speed * (1 +
/// laboratory-speed)`, 3.5 for the contract's research level. The bridge
/// used the bare 1.0, understating lab throughput 3.5x against assemblers.
#[test]
fn labs_run_at_the_researched_speed() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/catalog.json");
    let catalog = Catalog::load(path).expect("data/catalog.json");
    let protos = protos();
    let bonus = catalog.research_bonus("laboratory-speed").expect("contract research level");
    let expected = (1.0 + bonus) as f32;
    assert_eq!(expected, 3.5);

    let mut layout = Layout::new(16, 16);
    place(&mut layout, &protos, "lab", 2, 2, &[]);
    for bridge in [LayoutBridge::nauvis(&protos), LayoutBridge::from_catalog(&protos, &catalog)] {
        let lab = bridge.expect("bridge").convert(&layout).expect("convert").candidate.machines[0];
        assert_eq!(lab.base_speed, expected);
    }
}

#[cfg(target_os = "macos")]
mod gpu {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::metal::MetalEvaluator;

    fn assert_parity(case: &str, gpu: &GpuScore, cpu: &GpuScore) -> f32 {
        assert_eq!(
            (gpu.collision_pairs, gpu.unpowered_count, gpu.roboport_violations, gpu.total_beacon_links, gpu.occupied_tiles, gpu.area_tiles),
            (cpu.collision_pairs, cpu.unpowered_count, cpu.roboport_violations, cpu.total_beacon_links, cpu.occupied_tiles, cpu.area_tiles),
            "{case}: integer outputs"
        );
        let mut worst = 0.0f32;
        for (g, c) in [(gpu.total_power_kw, cpu.total_power_kw), (gpu.total_weighted_speed, cpu.total_weighted_speed)] {
            let error = if g == c { 0.0 } else { (g - c).abs() / g.abs().max(c.abs()) };
            assert!(error <= 1e-5, "{case}: gpu {g} cpu {c} relative error {error:e}");
            worst = worst.max(error);
        }
        worst
    }

    /// 1000 machines + 1000 beacons on 256x256 from a real `Layout`, plus a
    /// realistic 144x144 stamp, scored on the GPU and the CPU reference.
    #[test]
    fn bridged_layouts_score_identically_on_metal() {
        let protos = protos();
        let bridge = LayoutBridge::nauvis(&protos).expect("bridge");

        let mut stress = Layout::new(256, 256);
        let kinds = ["assembling-machine-3", "electric-furnace", "chemical-plant", "lab", "centrifuge"];
        for i in 0..1000 {
            let (col, row) = ((i % 64) as i32, (i / 64) as i32);
            place(&mut stress, &protos, kinds[i % kinds.len()], col * 4, row * 8, &["speed-module-2"]);
            place(&mut stress, &protos, "beacon", col * 4, row * 8 + 4, &["speed-module-2", "efficiency-module-2"]);
        }
        for i in 0..MAX_SUBSTATIONS as i32 {
            place(&mut stress, &protos, "substation", (i % 64) * 4, 132 + (i / 64) * 2, &[]);
        }
        for i in 0..MAX_ROBOPORTS as i32 {
            place(&mut stress, &protos, "roboport", i * 4, 250, &[]);
        }
        // A deliberately overlapping cluster so collisions are exercised too.
        for k in 0..8 {
            place(&mut stress, &protos, "oil-refinery", 100 + k, 140 + k, &[]);
        }

        let realistic = science_block(
            &protos,
            144,
            144,
            &["assembling-machine-3", "electric-furnace", "chemical-plant", "oil-refinery", "lab", "centrifuge"],
            true,
        );

        let layouts = vec![stress, realistic];
        let batch = bridge.batch(&layouts).expect("batch");
        assert_eq!(batch.header(0).machine_count, 1008);
        assert_eq!(batch.header(0).beacon_count, 1000);
        println!(
            "bridged: stress {}x{} with {} entities, realistic 144x144 with {} machines / {} beacons / {} substations / {} roboports",
            batch.header(0).width,
            batch.header(0).height,
            batch.header(0).entity_count(),
            batch.header(1).machine_count,
            batch.header(1).beacon_count,
            batch.header(1).substation_count,
            batch.header(1).roboport_count
        );

        let evaluator = MetalEvaluator::new().expect("Metal evaluator");
        let gpu = evaluator.eval(&batch).expect("gpu");
        let cpu = evaluate_cpu(&batch);
        let mut worst = 0.0f32;
        for (i, (g, c)) in gpu.iter().zip(&cpu).enumerate() {
            worst = worst.max(assert_parity(&format!("bridged[{i}]"), g, c));
        }
        // Refineries k and k+d (5x5, diagonal step 1) overlap for d <= 4: 7+6+5+4.
        assert_eq!(cpu[0].collision_pairs, 22, "stacked refinery cluster");
        assert!(cpu[0].total_beacon_links >= 2000 && cpu[1].total_beacon_links > 0);
        println!("bridged parity: stress {:?}\n                realistic {:?}\n  worst float relative error {worst:e}", cpu[0], cpu[1]);
    }

    /// The roboport rules on the GPU: the connected network, the border
    /// cases and the random fields all score like the layout engine.
    #[test]
    fn metal_roboport_violations_match_the_layout_engine() {
        let protos = protos();
        let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
        let mut layouts = vec![
            roboport_layout(&protos, 144, 144, &[(40, 40), (90, 40), (40, 90), (90, 90)]),
            roboport_layout(&protos, 144, 144, &[(0, 118), (118, 0)]),
            roboport_layout(&protos, 144, 144, &[(0, 70), (118, 70)]),
        ];
        let mut rng = StdRng::seed_from_u64(0x0B07_6E0);
        layouts.extend((0..253).map(|_| random_roboport_field(&protos, &mut rng)));
        let batch = bridge.batch(&layouts).expect("batch");
        let gpu = MetalEvaluator::new().expect("Metal evaluator").eval(&batch).expect("gpu");
        let cpu = evaluate_cpu(&batch);
        let mut total = 0;
        for (i, layout) in layouts.iter().enumerate() {
            assert_parity(&format!("roboports[{i}]"), &gpu[i], &cpu[i]);
            assert_eq!(gpu[i].roboport_violations, engine_roboport_violations(&protos, layout), "roboports[{i}]");
            total += gpu[i].roboport_violations;
        }
        assert_eq!(gpu[0].roboport_violations, 0, "connected network");
        println!("roboport parity: {} fields, {total} violations, GPU == CPU == IncrementalLayout", layouts.len());
    }

    /// Bake-off-shaped throughput: many 144x144 stamp variants converted from
    /// real layouts, plus the full-capacity 256x256 stress layout.
    #[test]
    fn bridged_batch_throughput() {
        let protos = protos();
        let bridge = LayoutBridge::nauvis(&protos).expect("bridge");
        let evaluator = MetalEvaluator::new().expect("Metal evaluator");

        let kinds = ["assembling-machine-3", "electric-furnace", "chemical-plant", "oil-refinery", "lab", "centrifuge"];
        let template = science_block(&protos, 144, 144, &kinds, true);
        // Candidates: the template nudged by a different stamp size each time.
        let layouts: Vec<Layout> = (0..1024i32)
            .map(|i| {
                let mut variant = template.clone();
                variant.width = 140 + i % 9;
                variant.height = 140 + i / 9 % 9;
                variant
            })
            .collect();
        let start = Instant::now();
        let batch = bridge.batch(&layouts).expect("batch");
        let convert = start.elapsed();
        let entities = batch.header(0).entity_count();

        let gpu = evaluator.eval(&batch).expect("warmup");
        let mut gpu_best = Duration::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            evaluator.eval(&batch).expect("gpu");
            gpu_best = gpu_best.min(start.elapsed());
        }
        let start = Instant::now();
        let cpu = evaluate_cpu(&batch);
        let cpu_elapsed = start.elapsed();
        for (i, (g, c)) in gpu.iter().zip(&cpu).enumerate() {
            assert_parity(&format!("throughput[{i}]"), g, c);
        }
        let rate = |d: Duration| batch.len() as f64 / d.as_secs_f64();
        println!(
            "bridged throughput: {} Layout->candidate conversions in {:.1} ms ({:.0}/s); {} candidates x {entities} entities on ~144x144",
            layouts.len(),
            convert.as_secs_f64() * 1e3,
            rate(convert),
            batch.len()
        );
        println!(
            "  GPU {:.2} ms ({:.0} candidates/s)  CPU single thread {:.2} ms ({:.0} candidates/s)  speedup {:.1}x",
            gpu_best.as_secs_f64() * 1e3,
            rate(gpu_best),
            cpu_elapsed.as_secs_f64() * 1e3,
            rate(cpu_elapsed),
            cpu_elapsed.as_secs_f64() / gpu_best.as_secs_f64()
        );
        assert!(gpu_best < cpu_elapsed, "Metal must beat the single-thread CPU reference");
    }
}
