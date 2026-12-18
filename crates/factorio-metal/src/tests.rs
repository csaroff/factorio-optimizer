//! Differential parity suite and throughput benchmark.
//!
//! Every layout is evaluated twice - once by the Metal kernel and once by the
//! scalar reference in `src/cpu_ref.rs` - over the *same* packed buffers.
//! Integer outputs must match bit for bit; float outputs may differ only by
//! rounding-order noise, bounded by `MAX_RELATIVE_ERROR`.
//!
//! Run with `cargo test -p factorio-metal --release -- --nocapture` to see the
//! parity summary and the M1 Pro throughput numbers (including the
//! expanded-capacity 256x256 stress layouts).

use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::cpu_ref::{evaluate_candidate, evaluate_cpu};
use crate::metal::MetalEvaluator;
use crate::types::{
    THREADGROUP_BYTES, BeaconBonuses, CandidateBatch, CandidateLayout, EntityKind, GpuScore, MachineStats,
    PackedBeacon, PackedEntity, PackedRoboport, PackedSubstation, MAX_BEACONS, MAX_HEIGHT,
    MAX_MACHINES, MAX_ROBOPORTS, MAX_SUBSTATIONS, MAX_WIDTH,
};

/// Float outputs of the kernel are only allowed to differ by rounding order.
const MAX_RELATIVE_ERROR: f32 = 1e-5;

const KINDS: [EntityKind; 6] = [
    EntityKind::AssemblingMachine3,
    EntityKind::ElectricFurnace,
    EntityKind::ChemicalPlant,
    EntityKind::OilRefinery,
    EntityKind::Lab,
    EntityKind::Centrifuge,
];

/// Beacon module fills used by the generators, including a consumption bonus
/// that drives the power multiplier into the 20% floor.
const BEACON_FILLS: [BeaconBonuses; 5] = [
    BeaconBonuses::new(0.6, 0.0, 1.2),   // 2x speed-module-2
    BeaconBonuses::new(0.0, 0.12, 0.8),  // 2x productivity-module-2
    BeaconBonuses::new(-0.2, 0.0, -0.8), // efficiency heavy: hits the 20% floor
    BeaconBonuses::new(0.3, 0.06, 0.4),  // mixed
    BeaconBonuses::new(0.0, 0.0, -0.8),
];

/// Relative error between two floats, treating exact equality as zero error.
fn relative_error(gpu: f32, cpu: f32) -> f32 {
    if gpu == cpu {
        0.0
    } else {
        (gpu - cpu).abs() / gpu.abs().max(cpu.abs())
    }
}

/// Asserts full parity of one candidate and returns the worst float error.
fn compare_scores(case: &str, gpu: &GpuScore, cpu: &GpuScore) -> f32 {
    assert_eq!(gpu.collision_pairs, cpu.collision_pairs, "{case}: collision_pairs");
    assert_eq!(gpu.unpowered_count, cpu.unpowered_count, "{case}: unpowered_count");
    assert_eq!(gpu.roboport_violations, cpu.roboport_violations, "{case}: roboport_violations");
    assert_eq!(gpu.total_beacon_links, cpu.total_beacon_links, "{case}: total_beacon_links");
    assert_eq!(gpu.occupied_tiles, cpu.occupied_tiles, "{case}: occupied_tiles");
    assert_eq!(gpu.area_tiles, cpu.area_tiles, "{case}: area_tiles");
    let mut worst = 0.0f32;
    for (name, gpu_value, cpu_value) in [
        ("total_power_kw", gpu.total_power_kw, cpu.total_power_kw),
        ("total_weighted_speed", gpu.total_weighted_speed, cpu.total_weighted_speed),
    ] {
        let error = relative_error(gpu_value, cpu_value);
        assert!(
            error <= MAX_RELATIVE_ERROR,
            "{case}: {name} gpu={gpu_value} cpu={cpu_value} relative error {error:e}"
        );
        worst = worst.max(error);
    }
    worst
}

fn assert_close(actual: f32, expected: f32, label: &str) {
    let tolerance = 1e-4 * expected.abs().max(1.0);
    assert!(
        (actual - expected).abs() <= tolerance,
        "{label}: {actual} != {expected} (tolerance {tolerance})"
    );
}

/// Evaluates one layout on the CPU reference.
fn cpu_score(layout: &CandidateLayout) -> GpuScore {
    let batch = CandidateBatch::from_layouts(std::slice::from_ref(layout)).expect("valid layout");
    evaluate_cpu(&batch)[0]
}

fn machine(kind: EntityKind, x: u16, y: u16) -> PackedEntity {
    PackedEntity::new(kind, x, y, MachineStats::default())
}

fn beacon(x: u16, y: u16, fill: BeaconBonuses) -> PackedBeacon {
    PackedBeacon::new(x, y, fill)
}

/// Hand-built layouts, one per interesting edge of the model.
fn adversarial_layouts() -> Vec<(&'static str, CandidateLayout)> {
    let mut cases = Vec::new();

    cases.push(("empty", CandidateLayout::new(32, 32)));

    let mut layout = CandidateLayout::new(16, 16);
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 4, 4));
    cases.push(("single-machine", layout));

    let mut layout = CandidateLayout::new(16, 16);
    for x in [0u16, 3, 6] {
        layout.push_machine(machine(EntityKind::AssemblingMachine3, x, 0));
    }
    cases.push(("touching-machines", layout));

    let mut layout = CandidateLayout::new(16, 16);
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 0, 0));
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 2, 0));
    cases.push(("overlapping-machines", layout));

    let mut layout = CandidateLayout::new(16, 16);
    layout.push_machine(machine(EntityKind::OilRefinery, 0, 0));
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 4, 4));
    cases.push(("refinery-footprint", layout));

    // 16 beacons all touching one machine, every one of them powered by one
    // of four substations around the block (only powered beacons transmit).
    let mut layout = CandidateLayout::new(64, 64);
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 20, 20));
    for x in [15u16, 18, 21, 24] {
        for y in [15u16, 18, 21, 24] {
            layout.push_beacon(beacon(x, y, BeaconBonuses::default()));
        }
    }
    for (x, y) in [(12u16, 12u16), (27, 12), (12, 27), (27, 27)] {
        layout.push_substation(PackedSubstation::new(x, y));
    }
    cases.push(("beacon-max", layout));

    // One tile inside / outside the 18x18 supply box of an internal substation.
    for (name, machine_x) in [("substation-edge-inside", 15u16), ("substation-edge-outside", 18)] {
        let mut layout = CandidateLayout::new(32, 32);
        layout.push_substation(PackedSubstation::new(8, 8));
        layout.push_machine(machine(EntityKind::AssemblingMachine3, machine_x, 8));
        cases.push((name, layout));
    }

    // Substation straddling the stamp border: its footprint leaves the stamp,
    // so it must not supply power at all.
    let mut layout = CandidateLayout::new(32, 32);
    layout.push_substation(PackedSubstation::new(31, 31));
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 30, 30));
    cases.push(("substation-outside-stamp", layout));

    // Roboport logistic zones across the wraparound: gap 0 vs gap 1.
    for (name, width, second_x) in
        [("roboport-wrap-gap-0", 50u32, None), ("roboport-wrap-gap-1", 51, None)]
    {
        let mut layout = CandidateLayout::new(width, 64);
        layout.push_roboport(PackedRoboport::new(0, 0));
        if let Some(x) = second_x {
            layout.push_roboport(PackedRoboport::new(x, 0));
        }
        cases.push((name, layout));
    }
    // Two roboports far apart in the base copy but one tile too close once the
    // stamp repeats horizontally.
    for (name, second_x) in [("roboport-two-gap-1", 77u16), ("roboport-two-gap-0", 78)] {
        let mut layout = CandidateLayout::new(128, 128);
        layout.push_roboport(PackedRoboport::new(0, 0));
        layout.push_roboport(PackedRoboport::new(second_x, 0));
        cases.push((name, layout));
    }

    // Consumption bonus beyond -80%: the 20% floor has to clamp.
    for (name, beacon_count) in [("efficiency-floor-1", 1u16), ("efficiency-floor-4", 4)] {
        let mut layout = CandidateLayout::new(32, 32);
        layout.push_substation(PackedSubstation::new(14, 14));
        layout.push_machine(machine(EntityKind::AssemblingMachine3, 10, 10));
        for i in 0..beacon_count {
            layout.push_beacon(beacon(9 + i * 3, 10, BeaconBonuses::new(0.0, 0.0, -0.8)));
        }
        cases.push((name, layout));
    }

    // Everything outside the stamp: occupancy must clip to zero while the
    // collision check still sees the entities.
    let mut layout = CandidateLayout::new(16, 16);
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 20, 20));
    layout.push_machine(machine(EntityKind::AssemblingMachine3, 21, 21));
    cases.push(("entities-outside-stamp", layout));

    // Capacity limit: every slot used at the maximum addressable size, on a
    // collision-free grid so every phase sees real work.
    cases.push(("full-capacity", full_capacity_layout()));

    // Entities far outside the stamp, at the edge of the u16 grid: they land
    // in the kernel's overflow bin and must still collide with each other.
    let mut layout = CandidateLayout::new(MAX_WIDTH, MAX_HEIGHT);
    for (x, y) in [(65_530u16, 65_530u16), (65_532, 65_531), (255, 255), (256, 254), (253, 256)] {
        layout.push_machine(machine(EntityKind::OilRefinery, x, y));
    }
    layout.push_beacon(beacon(65_534, 65_533, BeaconBonuses::default()));
    layout.push_beacon(beacon(258, 258, BeaconBonuses::default()));
    layout.push_substation(PackedSubstation::new(254, 254));
    layout.push_substation(PackedSubstation::new(65_000, 3));
    layout.push_roboport(PackedRoboport::new(252, 252));
    cases.push(("far-outside-stamp", layout));

    // Bin borders: pairs straddling every 16-tile bin edge at the maximum
    // interaction reach (substation supply 8 + 2x2 footprint, beacon supply 3).
    let mut layout = CandidateLayout::new(MAX_WIDTH, MAX_HEIGHT);
    for edge in (16u16..256).step_by(16) {
        layout.push_substation(PackedSubstation::new(edge - 2, edge - 2));
        layout.push_machine(machine(EntityKind::AssemblingMachine3, edge + 8, edge - 1));
        layout.push_machine(machine(EntityKind::AssemblingMachine3, edge + 9, 3));
        layout.push_beacon(beacon(edge - 5, 3, BeaconBonuses::default()));
        layout.push_beacon(beacon(edge + 1, edge + 5, BEACON_FILLS[2]));
    }
    cases.push(("bin-borders", layout));

    cases
}

fn random_stats(rng: &mut StdRng) -> MachineStats {
    MachineStats::new(
        rng.gen_range(0.5..=2.5),
        rng.gen_range(0.0..=0.4),
        rng.gen_range(50.0..=500.0),
        rng.gen_range(0.0..=20.0),
        rng.gen_range(-0.6..=0.6),
    )
    .with_own_speed_bonus(rng.gen_range(-0.3..=1.2))
}

/// Every slot of every entity array used, collision-free, on a 256x256 stamp:
/// 1024 machines and 1024 beacons interleaved on a 4-tile pitch (machine rows
/// at y = 8r, beacon rows at y = 8r + 4), then a band of substations and a
/// row of roboports along the bottom.
fn full_capacity_layout() -> CandidateLayout {
    let mut layout = CandidateLayout::new(MAX_WIDTH, MAX_HEIGHT);
    for i in 0..MAX_MACHINES {
        let (col, row) = ((i % 64) as u16, (i / 64) as u16);
        let kind = [
            EntityKind::AssemblingMachine3,
            EntityKind::ElectricFurnace,
            EntityKind::ChemicalPlant,
            EntityKind::Lab,
            EntityKind::Centrifuge,
        ][i % 5];
        let stats = MachineStats::default().with_own_speed_bonus(0.1 * (i % 3) as f32);
        layout.push_machine(PackedEntity::new(kind, col * 4, row * 8, stats));
        layout.push_beacon(beacon(col * 4, row * 8 + 4, BEACON_FILLS[i % BEACON_FILLS.len()]));
    }
    // Substations: 2x2 blocks in rows y = 132 and 134 (64 per row).
    for i in 0..MAX_SUBSTATIONS as u16 {
        layout.push_substation(PackedSubstation::new((i % 64) * 4, 132 + (i / 64) * 2));
    }
    // Roboports: one 4x4 row along the bottom edge.
    for i in 0..MAX_ROBOPORTS as u16 {
        layout.push_roboport(PackedRoboport::new(i * 4, 250));
    }
    assert_eq!(layout.machines.len(), MAX_MACHINES);
    assert_eq!(layout.beacons.len(), MAX_BEACONS);
    layout
}

/// A randomized layout; `index` steers the shape so the corpus sweeps empty,
/// sparse, dense, out-of-bounds and fully-stacked layouts.
fn random_layout(rng: &mut StdRng, index: usize) -> CandidateLayout {
    let width = rng.gen_range(8..=MAX_WIDTH);
    let height = rng.gen_range(8..=MAX_HEIGHT);
    let mut layout = CandidateLayout::new(width, height);
    let dense = index % 5 == 0;
    let stacked = index % 11 == 0;
    let span_x = width + 4;
    let span_y = height + 4;

    let position = |rng: &mut StdRng| -> (u16, u16) {
        if stacked {
            (0, 0)
        } else {
            (rng.gen_range(0..span_x) as u16, rng.gen_range(0..span_y) as u16)
        }
    };

    let machine_count = if dense { rng.gen_range(32..=MAX_MACHINES) } else { rng.gen_range(0..=12) };
    for _ in 0..machine_count {
        let kind = KINDS[rng.gen_range(0..KINDS.len())];
        let (x, y) = position(rng);
        layout.push_machine(PackedEntity::new(kind, x, y, random_stats(rng)));
    }

    let beacon_count = if dense { rng.gen_range(0..=MAX_BEACONS) } else { rng.gen_range(0..=4) };
    for _ in 0..beacon_count {
        let fill = BEACON_FILLS[rng.gen_range(0..BEACON_FILLS.len())];
        let (x, y) = position(rng);
        layout.push_beacon(beacon(x, y, fill));
    }

    let substation_count = if dense { rng.gen_range(0..=MAX_SUBSTATIONS) } else { rng.gen_range(0..=3) };
    for _ in 0..substation_count {
        let (x, y) = position(rng);
        layout.push_substation(PackedSubstation::new(x, y));
    }

    let roboport_count = rng.gen_range(0..=MAX_ROBOPORTS);
    for _ in 0..roboport_count {
        let (x, y) = position(rng);
        layout.push_roboport(PackedRoboport::new(x, y));
    }

    layout
}

/// A benchmark layout: exactly 64 entities in a 64x64 stamp.
fn benchmark_layout(rng: &mut StdRng) -> CandidateLayout {
    let mut layout = CandidateLayout::new(64, 64);
    for _ in 0..50 {
        let kind = KINDS[rng.gen_range(0..KINDS.len())];
        layout.push_machine(PackedEntity::new(
            kind,
            rng.gen_range(0..62) as u16,
            rng.gen_range(0..62) as u16,
            random_stats(rng),
        ));
    }
    for _ in 0..8 {
        let fill = BEACON_FILLS[rng.gen_range(0..BEACON_FILLS.len())];
        layout.push_beacon(beacon(rng.gen_range(0..62) as u16, rng.gen_range(0..62) as u16, fill));
    }
    for _ in 0..4 {
        layout.push_substation(PackedSubstation::new(
            rng.gen_range(0..62) as u16,
            rng.gen_range(0..62) as u16,
        ));
    }
    for _ in 0..2 {
        layout.push_roboport(PackedRoboport::new(
            rng.gen_range(0..60) as u16,
            rng.gen_range(0..60) as u16,
        ));
    }
    assert_eq!(layout.entity_count(), 64);
    layout
}

/// The kernel is dispatched with one threadgroup per candidate.
const PARITY_BATCH: usize = 128;

#[test]
fn cpu_gpu_parity_over_random_and_adversarial_layouts() {
    let evaluator = MetalEvaluator::new().expect("Metal evaluator");
    println!(
        "Metal device: {} (max {} threads/threadgroup)",
        evaluator.device_name(),
        evaluator.max_threads_per_group()
    );

    let mut rng = StdRng::seed_from_u64(0x0BAD_F00D_CAFE_BEEF);
    let mut layouts = adversarial_layouts();
    for index in 0..1024 {
        layouts.push(("random", random_layout(&mut rng, index)));
    }

    let mut worst_error = 0.0f32;
    let mut checked = 0usize;
    for chunk in layouts.chunks(PARITY_BATCH) {
        let batch_layouts: Vec<CandidateLayout> =
            chunk.iter().map(|(_, layout)| layout.clone()).collect();
        let batch = CandidateBatch::from_layouts(&batch_layouts).expect("valid batch");
        let gpu_scores = evaluator.eval(&batch).expect("gpu evaluation");
        let cpu_scores = evaluate_cpu(&batch);
        assert_eq!(gpu_scores.len(), chunk.len());
        for ((name, _), (gpu, cpu)) in chunk.iter().zip(gpu_scores.iter().zip(cpu_scores.iter())) {
            let case = format!("{name}[{checked}]");
            worst_error = worst_error.max(compare_scores(&case, gpu, cpu));
            checked += 1;
        }
    }

    println!("parity: {checked} layouts, worst float relative error {worst_error:e}");
    assert!(checked >= 1000, "expected at least 1000 layouts, checked {checked}");
}

#[test]
fn cpu_reference_matches_hand_computed_expectations() {
    let cases = adversarial_layouts();
    let score = |name: &str| -> GpuScore {
        let layout = cases
            .iter()
            .find(|(case_name, _)| *case_name == name)
            .unwrap_or_else(|| panic!("missing adversarial case {name}"))
            .1
            .clone();
        cpu_score(&layout)
    };

    let empty = score("empty");
    assert_eq!(empty.collision_pairs, 0);
    assert_eq!(empty.unpowered_count, 0);
    assert_eq!(empty.roboport_violations, 0);
    assert_eq!(empty.total_beacon_links, 0);
    assert_eq!(empty.occupied_tiles, 0);
    assert_eq!(empty.area_tiles, 32 * 32);
    assert_eq!(empty.total_power_kw, 0.0);
    assert_eq!(empty.total_weighted_speed, 0.0);

    let single = score("single-machine");
    assert_eq!(single.collision_pairs, 0);
    assert_eq!(single.unpowered_count, 1, "nothing supplies power without a substation");
    assert_eq!(single.occupied_tiles, 9);
    // An unpowered machine neither crafts nor draws power.
    assert_eq!(single.total_power_kw, 0.0, "single unpowered machine power");
    assert_eq!(single.total_weighted_speed, 0.0, "single unpowered machine speed");

    let touching = score("touching-machines");
    assert_eq!(touching.collision_pairs, 0, "edge-adjacent footprints do not collide");
    assert_eq!(touching.occupied_tiles, 27);

    let overlapping = score("overlapping-machines");
    assert_eq!(overlapping.collision_pairs, 1);
    assert_eq!(overlapping.occupied_tiles, 15, "two 3x3s offset by 2 share a 3-tile column");

    let refinery = score("refinery-footprint");
    assert_eq!(refinery.collision_pairs, 1, "5x5 refinery overlaps the 3x3 machine");
    assert_eq!(refinery.occupied_tiles, 25 + 9 - 1);

    let beacons = score("beacon-max");
    assert_eq!(beacons.unpowered_count, 0);
    assert_eq!(beacons.total_beacon_links, 16);
    // 1.5 * (1/sqrt(16)) * 16 beacons = 6.0 effect multiplier.
    assert_close(beacons.total_weighted_speed, 1.25 * (1.0 + 6.0 * 0.6), "beacon speed");
    // Full duty: the boosted machine plus 16 beacons at 480 kW each.
    assert_close(beacons.total_power_kw, 375.0 * (1.0 + 6.0 * 1.2) + 12.5 + 16.0 * 480.0, "beacon power");

    let inside = score("substation-edge-inside");
    assert_eq!(inside.unpowered_count, 0, "machine touching the supply box is powered");
    let outside = score("substation-edge-outside");
    assert_eq!(outside.unpowered_count, 1, "one tile further is not powered");

    let straddling = score("substation-outside-stamp");
    assert_eq!(straddling.unpowered_count, 1, "external substations never supply power");

    assert_eq!(score("roboport-wrap-gap-0").roboport_violations, 1);
    assert_eq!(score("roboport-wrap-gap-1").roboport_violations, 0);
    assert_eq!(score("roboport-two-gap-1").roboport_violations, 0);
    assert_eq!(score("roboport-two-gap-0").roboport_violations, 1);

    let floor_one = score("efficiency-floor-1");
    assert_close(floor_one.total_power_kw, 375.0 * 0.20 + 12.5 + 480.0, "20% power floor (1 beacon)");
    let floor_four = score("efficiency-floor-4");
    assert_close(floor_four.total_power_kw, 375.0 * 0.20 + 12.5 + 4.0 * 480.0, "20% power floor (4 beacons)");

    let outside_stamp = score("entities-outside-stamp");
    assert_eq!(outside_stamp.occupied_tiles, 0, "nothing covers the stamp");
    assert_eq!(outside_stamp.collision_pairs, 1, "collisions ignore the stamp border");

    let full = score("full-capacity");
    assert_eq!(full.area_tiles, MAX_WIDTH * MAX_HEIGHT);
    assert!(full.occupied_tiles > 0);
}

#[test]
fn benchmark_throughput_10k_layouts() {
    let evaluator = MetalEvaluator::new().expect("Metal evaluator");
    let mut rng = StdRng::seed_from_u64(0xFEED_FACE);
    let layouts: Vec<CandidateLayout> = (0..10_000).map(|_| benchmark_layout(&mut rng)).collect();
    let batch = CandidateBatch::from_layouts(&layouts).expect("valid batch");
    let candidates = batch.len();

    // Warm up: the first dispatch pays for pipeline setup.
    let gpu_scores = evaluator.eval(&batch).expect("gpu warmup");

    // Best of N: other work on the machine can only make a run slower, so the
    // minimum is the most stable estimate of the real throughput.
    const GPU_REPEATS: u32 = 20;
    let mut gpu_best = Duration::MAX;
    for _ in 0..GPU_REPEATS {
        let start = Instant::now();
        evaluator.eval(&batch).expect("gpu evaluation");
        gpu_best = gpu_best.min(start.elapsed());
    }
    let gpu_elapsed = gpu_best;

    const CPU_REPEATS: u32 = 3;
    let mut cpu_best = Duration::MAX;
    let mut cpu_scores = Vec::new();
    for _ in 0..CPU_REPEATS {
        let start = Instant::now();
        cpu_scores = evaluate_cpu(&batch);
        cpu_best = cpu_best.min(start.elapsed());
    }
    let cpu_elapsed = cpu_best;

    // Throughput numbers are only meaningful if both sides still agree.
    let mut worst_error = 0.0f32;
    for (index, (gpu, cpu)) in gpu_scores.iter().zip(cpu_scores.iter()).enumerate() {
        worst_error = worst_error.max(compare_scores(&format!("bench[{index}]"), gpu, cpu));
    }

    let per_second = |elapsed: Duration| candidates as f64 / elapsed.as_secs_f64();
    println!("benchmark: {candidates} layouts x 64 entities (one candidate per threadgroup)");
    println!(
        "  GPU {}: {:>8.3} ms  {:>12.0} candidates/sec",
        evaluator.device_name(),
        gpu_elapsed.as_secs_f64() * 1e3,
        per_second(gpu_elapsed)
    );
    println!(
        "  CPU single thread: {:>8.3} ms  {:>12.0} candidates/sec",
        cpu_elapsed.as_secs_f64() * 1e3,
        per_second(cpu_elapsed)
    );
    println!(
        "  speedup: {:.2}x   worst float relative error: {worst_error:e}",
        cpu_elapsed.as_secs_f64() / gpu_elapsed.as_secs_f64()
    );
}

/// The single-candidate CPU path must agree with the batched one.
#[test]
fn candidate_at_a_time_matches_batch() {
    let mut rng = StdRng::seed_from_u64(42);
    let layouts: Vec<CandidateLayout> = (0..32).map(|i| random_layout(&mut rng, i)).collect();
    let batch = CandidateBatch::from_layouts(&layouts).expect("valid batch");
    let batched = evaluate_cpu(&batch);
    for (index, expected) in batched.iter().enumerate() {
        assert_eq!(&evaluate_candidate(&batch, index), expected, "candidate {index}");
    }
}

/// The kernel's threadgroup footprint must not grow with the entity
/// capacities: it has to fit Apple's 32 KB limit with room for several
/// resident threadgroups per core.
#[test]
fn threadgroup_memory_stays_small_at_full_capacity() {
    let evaluator = MetalEvaluator::new().expect("Metal evaluator");
    let bytes = evaluator.threadgroup_memory_bytes() as usize;
    println!(
        "eval_batch threadgroup memory: {bytes} bytes (static estimate {THREADGROUP_BYTES}), capacities {MAX_MACHINES} machines / {MAX_BEACONS} beacons / {MAX_SUBSTATIONS} substations / {MAX_ROBOPORTS} roboports on {MAX_WIDTH}x{MAX_HEIGHT}"
    );
    assert!(bytes <= 32 * 1024, "threadgroup memory {bytes} exceeds 32 KB");
    assert!(bytes <= 8 * 1024, "threadgroup memory {bytes} should stay well under 8 KB for occupancy");
    assert!(bytes >= THREADGROUP_BYTES, "static estimate {THREADGROUP_BYTES} exceeds the real {bytes}");
}

// ---------------------------------------------------------------------------
// Bughunt v2 narratives: power gating, full-duty power, speed floor
// ---------------------------------------------------------------------------

/// Scores one layout on both sides, demands parity, and returns the score so
/// the narrative can check it against the canonical rule. Checking the GPU
/// result as well as `cpu_ref` matters: the two shared every bug below.
fn score_on_both(case: &str, layout: &CandidateLayout) -> GpuScore {
    let evaluator = MetalEvaluator::new().expect("Metal evaluator");
    let batch = CandidateBatch::from_layouts(std::slice::from_ref(layout)).expect("valid layout");
    let gpu = evaluator.eval(&batch).expect("gpu")[0];
    let cpu = evaluate_cpu(&batch)[0];
    compare_scores(case, &gpu, &cpu);
    gpu
}

/// The Factorio 2.1 assembling-machine-3 with no modules.
const AM3: MachineStats = MachineStats::new(1.25, 0.0, 375.0, 12.5, 0.0);

/// Canonical `factorio-eval` skips unpowered machines outright and only lets
/// powered beacons transmit. The batch evaluator used to credit both, so a
/// search could buy speed with an unpowered beacon and only pay the
/// `unpowered_count` penalty.
#[test]
fn unpowered_machines_and_beacons_contribute_nothing() {
    let mut layout = CandidateLayout::new(64, 64);
    // One internal substation: its 18x18 supply box spans tiles 2..=19.
    layout.push_substation(PackedSubstation::new(10, 10));
    // Machine A sits at the right edge of the supply box, so it is powered.
    layout.push_machine(PackedEntity::new(EntityKind::AssemblingMachine3, 17, 12, AM3));
    // Machine C is far from any substation.
    layout.push_machine(PackedEntity::new(EntityKind::AssemblingMachine3, 40, 40, AM3));
    // Two speed beacons reach A; only the left one is inside the supply box.
    layout.push_beacon(beacon(14, 12, BeaconBonuses::new(0.6, 0.0, 1.2)));
    layout.push_beacon(beacon(20, 12, BeaconBonuses::new(0.6, 0.0, 1.2)));
    // One powered and one unpowered roboport.
    layout.push_roboport(PackedRoboport::new(4, 4));
    layout.push_roboport(PackedRoboport::new(50, 50));

    let score = score_on_both("power-gating", &layout);
    assert_eq!(score.unpowered_count, 3, "machine C, the right beacon and the far roboport");
    // Links stay geometric (the layout engine's `beacon_links`): both beacons
    // reach A even though only one of them transmits.
    assert_eq!(score.total_beacon_links, 2);

    // A sees exactly one powered beacon: factor 1.5 / sqrt(1).
    let a_speed = 1.25 * (1.0 + 1.5 * 0.6);
    assert_close(score.total_weighted_speed, a_speed, "only A crafts, boosted by the powered beacon");
    // Full-duty power: A at +180% consumption plus drain, one powered beacon
    // (480 kW) and one powered roboport (50 kW). C, the unpowered beacon and
    // the unpowered roboport draw nothing.
    let a_power = 375.0 * (1.0 + 1.5 * 1.2) + 12.5;
    assert_close(score.total_power_kw, a_power + 480.0 + 50.0, "powered entities only");
}

/// A 1024-beacon stamp used to look 491 MW cheaper on the GPU than under
/// `grade_synth`, which bills every powered beacon at 480 kW even when it
/// serves no machine.
#[test]
fn powered_beacons_and_roboports_are_billed_even_when_idle() {
    let mut layout = CandidateLayout::new(32, 32);
    layout.push_substation(PackedSubstation::new(14, 14));
    layout.push_beacon(beacon(10, 10, BeaconBonuses::default()));
    layout.push_beacon(beacon(18, 18, BeaconBonuses::default()));
    layout.push_roboport(PackedRoboport::new(8, 18));

    let score = score_on_both("idle-beacons", &layout);
    assert_eq!(score.unpowered_count, 0);
    assert_close(score.total_power_kw, 2.0 * 480.0 + 50.0, "two idle beacons and a roboport");
    assert_eq!(score.total_weighted_speed, 0.0);
}

/// Factorio clamps the speed multiplier at -80%, like the consumption
/// multiplier. Without the floor a machine with a large speed penalty
/// produced negative throughput.
#[test]
fn speed_multiplier_is_floored_at_20_percent() {
    let mut layout = CandidateLayout::new(32, 32);
    layout.push_substation(PackedSubstation::new(10, 10));
    let crippled = AM3.with_own_speed_bonus(-1.5);
    layout.push_machine(PackedEntity::new(EntityKind::AssemblingMachine3, 12, 12, crippled));

    let score = score_on_both("speed-floor", &layout);
    assert_close(score.total_weighted_speed, 1.25 * 0.20, "speed floor");
    assert_close(score.total_power_kw, 375.0 + 12.5, "consumption is untouched");
}

/// Hand-packed machines default to the assembling-machine-3, whose drain is
/// 12.5 kW in the catalog and in `nauvis_stats`.
#[test]
fn default_machine_matches_the_catalog_assembler() {
    let stats = crate::layout_bridge::nauvis_stats(EntityKind::AssemblingMachine3);
    let machine = PackedEntity::default();
    assert_eq!(
        (machine.base_speed, machine.base_power_kw, machine.idle_drain_kw),
        (stats.crafting_speed, stats.power_kw, stats.drain_kw)
    );
}

/// A dense 256x256 stress layout of about 1000 entities: machines and beacons
/// randomly scattered (so collisions, partial beacon cover and power gaps all
/// occur), with substations and roboports.
fn stress_layout(rng: &mut StdRng) -> CandidateLayout {
    let mut layout = CandidateLayout::new(MAX_WIDTH, MAX_HEIGHT);
    for _ in 0..520 {
        let kind = KINDS[rng.gen_range(0..KINDS.len())];
        layout.push_machine(PackedEntity::new(kind, rng.gen_range(0..252), rng.gen_range(0..252), random_stats(rng)));
    }
    for _ in 0..400 {
        let fill = BEACON_FILLS[rng.gen_range(0..BEACON_FILLS.len())];
        layout.push_beacon(beacon(rng.gen_range(0..254), rng.gen_range(0..254), fill));
    }
    for _ in 0..64 {
        layout.push_substation(PackedSubstation::new(rng.gen_range(0..255), rng.gen_range(0..255)));
    }
    for _ in 0..16 {
        layout.push_roboport(PackedRoboport::new(rng.gen_range(0..253), rng.gen_range(0..253)));
    }
    layout
}

/// Throughput at the expanded capacities: 1000-entity 256x256 stress layouts
/// and the 2240-entity all-slots layout.
#[test]
fn benchmark_throughput_at_expanded_capacity() {
    let evaluator = MetalEvaluator::new().expect("Metal evaluator");
    let mut rng = StdRng::seed_from_u64(0x0256_0256);
    let mut cases: Vec<(&str, Vec<CandidateLayout>)> = Vec::new();
    cases.push(("1000-entity 256x256 stress", (0..512).map(|_| stress_layout(&mut rng)).collect()));
    cases.push(("2240-entity full capacity", vec![full_capacity_layout(); 128]));

    for (name, layouts) in cases {
        let batch = CandidateBatch::from_layouts(&layouts).expect("valid batch");
        let gpu_scores = evaluator.eval(&batch).expect("gpu warmup");
        let mut gpu_best = Duration::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            evaluator.eval(&batch).expect("gpu evaluation");
            gpu_best = gpu_best.min(start.elapsed());
        }
        let start = Instant::now();
        let cpu_scores = evaluate_cpu(&batch);
        let cpu_elapsed = start.elapsed();
        let mut worst = 0.0f32;
        for (index, (gpu, cpu)) in gpu_scores.iter().zip(&cpu_scores).enumerate() {
            worst = worst.max(compare_scores(&format!("{name}[{index}]"), gpu, cpu));
        }
        let rate = |d: Duration| batch.len() as f64 / d.as_secs_f64();
        println!(
            "benchmark {name}: {} candidates, collisions/candidate {}, beacon links {}",
            batch.len(),
            cpu_scores[0].collision_pairs,
            cpu_scores[0].total_beacon_links
        );
        println!(
            "  GPU {:>8.3} ms {:>10.0} candidates/s   CPU single thread {:>9.3} ms {:>8.0} candidates/s   speedup {:.0}x   worst rel err {worst:e}",
            gpu_best.as_secs_f64() * 1e3,
            rate(gpu_best),
            cpu_elapsed.as_secs_f64() * 1e3,
            rate(cpu_elapsed),
            cpu_elapsed.as_secs_f64() / gpu_best.as_secs_f64()
        );
        assert!(gpu_best < cpu_elapsed, "{name}: GPU slower than CPU");
    }
}
