//! Tests for the shared-base proposal evaluator: a realistic Nauvis base, the
//! exact CPU reference checks, Metal/CPU differential fuzzing and throughput.
//!
//! Run with `cargo test -p factorio-metal --release -- --nocapture` to see the
//! parity summary and the M1 Pro proposal throughput.

use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::{
    cpu_eval_proposal, cpu_eval_proposals, fixed_to_f32, pack_i16_pair, unpack_i16_hi,
    unpack_i16_lo, BaseBeaconSpec, BaseBuilder, BaseMachineSpec, BaseRecipe, BeaconLookup,
    CompiledGpuBase, Proposal, ProposalScore, FLAG_NO_DEMAND, FLAG_OIL_JAM, FLAG_OIL_LIMITED,
    FLAG_POWER_FLOOR, KIND_BEACON_DELTA, KIND_CACHED_EVAL, KIND_MACHINE_MODULE_SWAP,
    KIND_SWAP_RECIPES, MAX_BEACONS, MAX_LINKS, MAX_MACHINES, MAX_RECIPES, NO_RECIPE, OIL_ADVANCED, OIL_BASIC,
    OIL_HEAVY_CRACKING, OIL_LAB, OIL_LIGHT_CRACKING, OIL_LUBRICANT, OIL_SOLID_HEAVY,
    OIL_SOLID_LIGHT, OIL_SOLID_PETROLEUM,
};

/// Float outputs may only differ by rounding order between GPU and CPU.
const MAX_RELATIVE_ERROR: f32 = 1e-5;

/// Relative error, treating exact equality (including 0 vs 0) as zero.
fn relative_error(gpu: f32, cpu: f32) -> f32 {
    if gpu == cpu {
        0.0
    } else if gpu.is_finite() && cpu.is_finite() {
        (gpu - cpu).abs() / gpu.abs().max(cpu.abs())
    } else {
        f32::INFINITY
    }
}

/// Asserts full parity of one proposal score and returns the worst float error.
fn compare_scores(case: &str, gpu: &ProposalScore, cpu: &ProposalScore) -> f32 {
    assert_eq!(
        gpu.bottleneck_recipe_id, cpu.bottleneck_recipe_id,
        "{case}: bottleneck gpu={} cpu={} (spm gpu={} cpu={})",
        gpu.bottleneck_recipe_id, cpu.bottleneck_recipe_id, gpu.spm, cpu.spm
    );
    assert_eq!(gpu.flags, cpu.flags, "{case}: flags gpu={:#x} cpu={:#x}", gpu.flags, cpu.flags);
    let mut worst = 0.0f32;
    for (name, gpu_value, cpu_value) in [
        ("spm", gpu.spm, cpu.spm),
        ("power_gw", gpu.power_gw, cpu.power_gw),
        ("spm_per_1000_tiles", gpu.spm_per_1000_tiles, cpu.spm_per_1000_tiles),
        ("spm_per_gw", gpu.spm_per_gw, cpu.spm_per_gw),
        ("spm_per_ms", gpu.spm_per_ms, cpu.spm_per_ms),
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

// ---------------------------------------------------------------------------
// A realistic ~100x100 Nauvis base: 41 science + oil recipes, ~240 machines,
// 60 beacons, ~150 SPM.
// ---------------------------------------------------------------------------

/// One line of the realistic base: recipe name, SPM it is sized for, machines,
/// machine crafting speed (fixed point), active power, own productivity.
struct RecipeLine {
    name: &'static str,
    /// Ratio the line is nominally sized for; beacons only raise it.
    target_spm: f32,
    machines: u32,
    speed: i32,
    power_kw: f32,
    prod: i32,
}

/// 41 recipes of a Nauvis science base, oil chain included.
const RECIPE_LINES: [RecipeLine; 41] = [
    // Science packs and the lab sink.
    RecipeLine { name: "automation-science-pack", target_spm: 100.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "logistic-science-pack", target_spm: 100.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "military-science-pack", target_spm: 115.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "chemical-science-pack", target_spm: 100.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "production-science-pack", target_spm: 110.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "utility-science-pack", target_spm: 105.0, machines: 4, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "space-science-pack", target_spm: 125.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "lab", target_spm: 90.0, machines: 10, speed: 15_000, power_kw: 400.0, prod: 0 },
    // Circuits and components.
    RecipeLine { name: "electronic-circuit", target_spm: 90.0, machines: 18, speed: 12_500, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "advanced-circuit", target_spm: 100.0, machines: 12, speed: 12_500, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "processing-unit", target_spm: 120.0, machines: 10, speed: 12_500, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "copper-cable", target_spm: 95.0, machines: 10, speed: 20_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "iron-gear-wheel", target_spm: 90.0, machines: 14, speed: 20_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "iron-stick", target_spm: 150.0, machines: 4, speed: 20_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "steel-plate", target_spm: 115.0, machines: 10, speed: 10_000, power_kw: 186.0, prod: 0 },
    RecipeLine { name: "iron-plate", target_spm: 90.0, machines: 18, speed: 20_000, power_kw: 186.0, prod: 0 },
    RecipeLine { name: "copper-plate", target_spm: 90.0, machines: 18, speed: 20_000, power_kw: 186.0, prod: 0 },
    RecipeLine { name: "plastic-bar", target_spm: 100.0, machines: 12, speed: 10_000, power_kw: 210.0, prod: 1_000 },
    RecipeLine { name: "sulfur", target_spm: 135.0, machines: 3, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "sulfuric-acid", target_spm: 130.0, machines: 3, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "battery", target_spm: 140.0, machines: 3, speed: 10_000, power_kw: 210.0, prod: 1_000 },
    RecipeLine { name: "engine-unit", target_spm: 150.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "electric-engine-unit", target_spm: 145.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "flying-robot-frame", target_spm: 155.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "low-density-structure", target_spm: 125.0, machines: 3, speed: 10_000, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "speed-module", target_spm: 170.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "speed-module-2", target_spm: 185.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "productivity-module", target_spm: 175.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "productivity-module-2", target_spm: 190.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "efficiency-module", target_spm: 195.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "electric-furnace", target_spm: 210.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    RecipeLine { name: "rocket-fuel", target_spm: 160.0, machines: 3, speed: 10_000, power_kw: 375.0, prod: 1_000 },
    RecipeLine { name: "rocket-part", target_spm: 225.0, machines: 2, speed: 10_000, power_kw: 375.0, prod: 0 },
    // Oil chain: refineries, crackers, solid fuel, lubricant.
    RecipeLine { name: "advanced-oil-processing", target_spm: 185.0, machines: 8, speed: 8_000, power_kw: 455.0, prod: 0 },
    RecipeLine { name: "basic-oil-processing", target_spm: 280.0, machines: 2, speed: 8_000, power_kw: 455.0, prod: 0 },
    RecipeLine { name: "heavy-oil-cracking", target_spm: 140.0, machines: 12, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "light-oil-cracking", target_spm: 140.0, machines: 12, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "solid-fuel-from-heavy-oil", target_spm: 155.0, machines: 2, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "solid-fuel-from-light-oil", target_spm: 155.0, machines: 2, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "solid-fuel-from-petroleum-gas", target_spm: 155.0, machines: 2, speed: 10_000, power_kw: 210.0, prod: 0 },
    RecipeLine { name: "lubricant", target_spm: 170.0, machines: 3, speed: 10_000, power_kw: 210.0, prod: 0 },
];

/// The compiled realistic base plus its recipe name -> index table.
struct RealisticBase {
    base: CompiledGpuBase,
    index: Vec<(&'static str, u32)>,
}

impl RealisticBase {
    fn machine_count(&self) -> usize {
        self.base.machines.len()
    }
}

/// Builds the 100x100 base: machines spread over the 41 recipe lines, 60
/// beacons covering 9 machines each, oil chain wired into the balance.
fn realistic_base() -> RealisticBase {
    let mut builder = BaseBuilder::new(100, 100);
    let mut index = Vec::new();
    for line in &RECIPE_LINES {
        // Productivity is folded into the machine, so capacity is
        // `machines * speed * (1 + prod)`.
        let capacity = line.machines as f32 * fixed_to_f32(line.speed) * (1.0 + fixed_to_f32(line.prod));
        let demand = capacity / line.target_spm;
        let id = builder.push_recipe(BaseRecipe::new(demand, 1.0, line.power_kw * 0.5));
        index.push((line.name, id));
    }

    // Machines: one block per recipe line, laid out on a 100x100 grid.
    let mut slot = 0u16;
    for line in &RECIPE_LINES {
        let recipe = index
            .iter()
            .find(|(name, _)| *name == line.name)
            .expect("recipe line registered")
            .1;
        for i in 0..line.machines {
            let x = (slot as u32 * 4) % 96;
            let y = ((slot as u32 / 24) * 4 + (i % 2)) % 96;
            builder.push_machine(
                BaseMachineSpec::new(recipe, line.speed, line.power_kw, x as u16, y as u16)
                    .with_drain(if line.power_kw > 300.0 { 7.5 } else { 3.0 })
                    .with_modules(0, 0, line.prod),
            );
            slot += 1;
        }
    }
    let machine_count = slot as u32;

    // 60 beacons, each covering 9 machines; every seventh is an efficiency
    // beacon so the power floor is exercised.
    for b in 0..60u32 {
        let (speed, power) = if b % 7 == 6 { (-2_000, -12_000) } else { (4_000, 8_000) };
        // Round-robin over the machine list: every machine ends up covered by
        // a handful of beacons spread across the whole beacon range, so the
        // speed and efficiency beacons mix instead of clustering.
        let machines = (0..9)
            .map(|k| ((b as usize + k * 60) % machine_count as usize) as u32)
            .collect();
        builder.push_beacon(BaseBeaconSpec::new(speed, power, machines));
    }

    builder = builder
        .fixed_power_kw(180.0)
        .robot_power_kw(90.0)
        .ups_cost_ms(1.6)
        .petrol_demand_per_spm(0.5);
    for (slot_index, name) in [
        (OIL_ADVANCED, "advanced-oil-processing"),
        (OIL_BASIC, "basic-oil-processing"),
        (OIL_HEAVY_CRACKING, "heavy-oil-cracking"),
        (OIL_LIGHT_CRACKING, "light-oil-cracking"),
        (OIL_SOLID_HEAVY, "solid-fuel-from-heavy-oil"),
        (OIL_SOLID_LIGHT, "solid-fuel-from-light-oil"),
        (OIL_SOLID_PETROLEUM, "solid-fuel-from-petroleum-gas"),
        (OIL_LUBRICANT, "lubricant"),
        (OIL_LAB, "lab"),
    ] {
        let recipe = index.iter().find(|(n, _)| *n == name).expect("oil recipe registered").1;
        builder = builder.oil_recipe(slot_index, recipe);
    }

    RealisticBase { base: builder.build().expect("valid realistic base"), index }
}

/// A tiny hand-built base: one machine per recipe, no beacons.
fn tiny_base() -> CompiledGpuBase {
    let mut builder = BaseBuilder::new(16, 16);
    let assembler = builder.push_recipe(BaseRecipe::new(1.0, 1.0, 100.0));
    let smelter = builder.push_recipe(BaseRecipe::new(2.0, 1.0, 90.0));
    builder.push_machine(BaseMachineSpec::new(assembler, 10_000, 375.0, 0, 0));
    builder.push_machine(BaseMachineSpec::new(smelter, 20_000, 180.0, 3, 3));
    builder.build().expect("valid tiny base")
}

// ---------------------------------------------------------------------------
// CPU-only checks
// ---------------------------------------------------------------------------

#[test]
fn realistic_base_has_the_expected_shape() {
    let realistic = realistic_base();
    let base = &realistic.base;
    assert_eq!(base.header.width, 100);
    assert_eq!(base.header.height, 100);
    assert_eq!(base.header.area_tiles, 10_000);
    assert_eq!(base.header.num_recipes, 41);
    assert_eq!(realistic.index.len(), 41);
    assert_eq!(realistic.machine_count(), 240);
    assert_eq!(base.header.num_beacons, 60);
    assert_eq!(base.header.num_links, 540);
    // The cached evaluation of the base is a real ~150 SPM factory.
    let spm = base.cached_score.spm;
    println!("realistic base: {spm:.3} SPM, {:.4} GW", base.cached_score.power_gw);
    assert!((120.0..=180.0).contains(&spm), "expected ~150 SPM, got {spm}");
    assert!(base.cached_score.power_gw > 0.0);
    assert_eq!(base.cached_score.flags & FLAG_NO_DEMAND, 0);
}

#[test]
fn cached_proposal_reproduces_the_base_score() {
    let realistic = realistic_base();
    let score = cpu_eval_proposal(&realistic.base, Proposal::cached_eval());
    assert_eq!(score.spm, realistic.base.cached_score.spm);
    assert_eq!(score.bottleneck_recipe_id, realistic.base.cached_score.bottleneck_recipe_id);
    assert_eq!(score.flags, realistic.base.cached_score.flags);
    assert_eq!(score.power_gw, realistic.base.cached_score.power_gw);
}

#[test]
fn out_of_range_proposals_fall_back_to_the_base() {
    let realistic = realistic_base();
    let base = &realistic.base;
    for proposal in [
        Proposal::swap_machine_recipes(u32::MAX, 0),
        Proposal::beacon_delta(base.header.num_beacons as u32 + 5, 1, 4_000, 8_000),
        Proposal::machine_module_swap(MAX_MACHINES as u32, 0, 0, 0),
    ] {
        let score = cpu_eval_proposal(base, proposal);
        assert_eq!(score.spm, base.cached_score.spm);
        assert_eq!(score.bottleneck_recipe_id, base.cached_score.bottleneck_recipe_id);
    }
}

#[test]
fn swapping_identical_recipes_changes_nothing() {
    let realistic = realistic_base();
    let base = &realistic.base;
    // Two machines of the same recipe line.
    let a = 0u32;
    let b = (0..base.machines.len() as u32)
        .find(|&m| m != a && base.machines[m as usize].recipe_id == base.machines[a as usize].recipe_id)
        .expect("a second machine of the same recipe");
    let score = cpu_eval_proposal(base, Proposal::swap_machine_recipes(a, b));
    assert_eq!(score.spm, base.cached_score.spm);
    assert_eq!(score.power_gw, base.cached_score.power_gw);
}

#[test]
fn recipe_swap_moves_capacity_between_recipies() {
    let base = tiny_base();
    // The assembler (recipe 0, output 1.0) swaps with the smelter (recipe 1,
    // output 2.0): recipe 0 gains 2.0 and loses 1.0, recipe 1 the reverse.
    let score = cpu_eval_proposal(&base, Proposal::swap_machine_recipes(0, 1));
    // Recipe 0: cap 1.0 + 1.0 = 2.0, demand 1.0 -> 2.0 SPM.
    // Recipe 1: cap 2.0 - 1.0 = 1.0, demand 2.0 -> 0.5 SPM.
    assert!((score.spm - 0.5).abs() < 1e-6, "spm {}", score.spm);
    assert_eq!(score.bottleneck_recipe_id, 1);
    // Swapping back and forth is symmetric.
    let back = cpu_eval_proposal(&base, Proposal::swap_machine_recipes(1, 0));
    assert_eq!(back.spm, score.spm);
}

#[test]
fn module_swap_hits_the_power_floor() {
    let mut builder = BaseBuilder::new(16, 16);
    let recipe = builder.push_recipe(BaseRecipe::new(1.0, 1.0, 100.0));
    builder.push_machine(BaseMachineSpec::new(recipe, 10_000, 1000.0, 0, 0));
    builder.push_beacon(BaseBeaconSpec::new(0, 8_000, vec![0]));
    let base = builder.build().expect("valid base");

    let normal = cpu_eval_proposal(&base, Proposal::machine_module_swap(0, 0, 0, 0));
    assert_eq!(normal.flags & FLAG_POWER_FLOOR, 0);
    // -300% consumption bonus clamps the multiplier at 20%.
    let floored = cpu_eval_proposal(&base, Proposal::machine_module_swap(0, 0, -30_000, 0));
    assert_ne!(floored.flags & FLAG_POWER_FLOOR, 0);
    // 1000 kW * 0.2 instead of 1000 kW * (1 + 1.5 * 0.8).
    assert!((floored.power_gw - 0.0002).abs() < 1e-7, "power {}", floored.power_gw);
}

#[test]
fn beacon_factor_uses_the_reciprocal_sqrt_profile() {
    let mut builder = BaseBuilder::new(16, 16);
    let recipe = builder.push_recipe(BaseRecipe::new(1.0, 1.0, 100.0));
    builder.push_machine(BaseMachineSpec::new(recipe, 10_000, 375.0, 0, 0));
    // Four identical beacons on one machine: factor = 1.5 / sqrt(4) = 0.75.
    for _ in 0..4 {
        builder.push_beacon(BaseBeaconSpec::new(4_000, 8_000, vec![0]));
    }
    let base = builder.build().expect("valid base");
    let machine = base.machines[0];
    assert_eq!(machine.beacon_count, 4);
    // speed = 1.0 * (1 + 0.75 * (4 * 0.4)) = 2.2
    assert!((machine.cur_eff_speed - 2.2).abs() < 1e-6, "speed {}", machine.cur_eff_speed);
    // power = 375 * (1 + 0.75 * (4 * 0.8)) = 1275
    assert!((machine.cur_active_power_kw - 1275.0).abs() < 1e-3);

    // Removing one beacon updates the table lookup, not a linear subtraction.
    let removed = cpu_eval_proposal(&base, Proposal::beacon_delta(0, -1, -4_000, -8_000));
    // Now 3 beacons: factor 1.5/sqrt(3).
    let factor = 1.5 / (3.0f32).sqrt();
    let expected = 375.0 * (1.0 + factor * (3.0 * 0.8)) + 0.0;
    assert!((removed.power_gw * 1e6 - expected).abs() < 1e-2, "power {}", removed.power_gw * 1e6);
}

#[test]
fn heavy_oil_without_a_sink_jams_the_refinery() {
    let mut builder = BaseBuilder::new(32, 32);
    let adv = builder.push_recipe(BaseRecipe::new(0.1, 1.0, 400.0));
    builder.push_machine(BaseMachineSpec::new(adv, 10_000, 400.0, 0, 0));
    let base = builder.oil_recipe(OIL_ADVANCED, adv).build().expect("valid base");

    let score = cpu_eval_proposal(&base, Proposal::cached_eval());
    assert_eq!(score.spm, 0.0, "heavy oil with no consumer must throttle the refinery");
    assert_ne!(score.flags & FLAG_OIL_JAM, 0);
    assert_ne!(score.flags & FLAG_OIL_LIMITED, 0);
}

#[test]
fn heavy_cracking_unlocks_the_refinery() {
    let mut builder = BaseBuilder::new(32, 32);
    let adv = builder.push_recipe(BaseRecipe::new(0.1, 1.0, 400.0));
    let hc = builder.push_recipe(BaseRecipe::new(0.0, 1.0, 200.0));
    let lc = builder.push_recipe(BaseRecipe::new(0.0, 1.0, 200.0));
    builder.push_machine(BaseMachineSpec::new(adv, 10_000, 400.0, 0, 0));
    builder.push_machine(BaseMachineSpec::new(hc, 10_000, 200.0, 4, 4));
    builder.push_machine(BaseMachineSpec::new(lc, 10_000, 200.0, 8, 8));
    builder.push_machine(BaseMachineSpec::new(lc, 10_000, 200.0, 12, 12));
    let base = builder
        .oil_recipe(OIL_ADVANCED, adv)
        .oil_recipe(OIL_HEAVY_CRACKING, hc)
        .oil_recipe(OIL_LIGHT_CRACKING, lc)
        .build()
        .expect("valid base");

    let score = cpu_eval_proposal(&base, Proposal::cached_eval());
    // Heavy: 25 * 0.1 = 2.5/s per SPM against 40 * 1.0 cracking -> 16 SPM.
    // Light: 30 * (2 - 1) / (45*0.1 + 0.75*2.5) = 30 / 6.375 = 4.7 SPM.
    println!("oil chain spm {:.3} flags {:#x} bottleneck {}", score.spm, score.flags, score.bottleneck_recipe_id);
    assert!(score.spm > 0.0);
    assert!(score.spm < 10.0);
    assert_eq!(score.bottleneck_recipe_id, hc, "light oil absorption is the bottleneck");
}

#[test]
fn capacity_limits_are_enforced() {
    let mut builder = BaseBuilder::new(16, 16);
    for _ in 0..=MAX_RECIPES {
        builder.push_recipe(BaseRecipe::new(1.0, 1.0, 1.0));
    }
    let error = builder.build().expect_err("too many recipes");
    assert!(error.to_string().contains("recipes"), "error {error}");

    let mut builder = BaseBuilder::new(16, 16);
    let recipe = builder.push_recipe(BaseRecipe::new(1.0, 1.0, 1.0));
    for _ in 0..=MAX_MACHINES {
        builder.push_machine(BaseMachineSpec::new(recipe, 10_000, 1.0, 0, 0));
    }
    let error = builder.build().expect_err("too many machines");
    assert!(error.to_string().contains("machines"), "error {error}");

    let mut builder = BaseBuilder::new(16, 16);
    let recipe = builder.push_recipe(BaseRecipe::new(1.0, 1.0, 1.0));
    builder.push_machine(BaseMachineSpec::new(recipe, 10_000, 1.0, 0, 0));
    for _ in 0..=MAX_BEACONS {
        builder.push_beacon(BaseBeaconSpec::new(4_000, 8_000, vec![0]));
    }
    let error = builder.build().expect_err("too many beacons");
    assert!(error.to_string().contains("beacons"), "error {error}");
}

#[test]
fn fixed_point_helpers_round_trip() {
    for (lo, hi) in [(0i16, 0i16), (4_000, 8_000), (-2_000, -12_000), (i16::MIN, i16::MAX)] {
        let packed = pack_i16_pair(lo, hi);
        assert_eq!(unpack_i16_lo(packed), lo as i32);
        assert_eq!(unpack_i16_hi(packed), hi as i32);
    }
    assert_eq!(fixed_to_f32(10_000), 1.0);
    assert_eq!(fixed_to_f32(-5_000), -0.5);
    let lookup = BeaconLookup::new();
    assert_eq!(lookup.inv_sqrt_of(1), 1.0);
    assert!((lookup.inv_sqrt_of(4) - 0.5).abs() < 1e-7);
    assert_eq!(lookup.inv_sqrt_of(0), 0.0);
    // Beyond the table the last entry clamps.
    assert_eq!(lookup.inv_sqrt_of(1_000), lookup.inv_sqrt_of(100));
}

#[test]
fn no_demand_is_reported_as_zero_spm() {
    let mut builder = BaseBuilder::new(8, 8);
    let recipe = builder.push_recipe(BaseRecipe::new(0.0, 1.0, 10.0));
    builder.push_machine(BaseMachineSpec::new(recipe, 10_000, 10.0, 0, 0));
    let base = builder.build().expect("valid base");
    let score = cpu_eval_proposal(&base, Proposal::cached_eval());
    assert_eq!(score.spm, 0.0);
    assert_eq!(score.bottleneck_recipe_id, NO_RECIPE);
    assert_ne!(score.flags & FLAG_NO_DEMAND, 0);
}

// ---------------------------------------------------------------------------
// Metal differential fuzzing
// ---------------------------------------------------------------------------

/// Deterministic mixed proposal corpus: cached evaluations, recipe swaps,
/// beacon module edits and machine module swaps, biased toward the oil chain
/// and the power floor edge cases.
fn mixed_proposals(base: &CompiledGpuBase, count: usize, seed: u64) -> Vec<Proposal> {
    let mut rng = StdRng::seed_from_u64(seed);
    let machines = base.machines.len() as u32;
    let beacons = base.header.num_beacons;
    let oil: Vec<u32> = base
        .header
        .oil_recipe_indices
        .iter()
        .copied()
        .filter(|&r| r != NO_RECIPE)
        .collect();

    // Indices of machines running oil recipes, for jam-oriented swaps.
    let oil_machines: Vec<u32> = (0..machines)
        .filter(|&m| oil.contains(&base.machines[m as usize].recipe_id))
        .collect();
    let non_oil_machines: Vec<u32> = (0..machines)
        .filter(|&m| !oil.contains(&base.machines[m as usize].recipe_id))
        .collect();

    let mut proposals = Vec::with_capacity(count);
    for i in 0..count {
        let choice = i % 16;
        let proposal = match choice {
            // Cached evaluation of the base.
            0 => Proposal::cached_eval(),
            // Recipe swap between two random machines.
            1 | 2 | 3 => Proposal::swap_machine_recipes(
                rng.gen_range(0..machines),
                rng.gen_range(0..machines),
            ),
            // Oil chain boundary: a refinery gets a non-oil recipe (jam).
            4 => {
                if oil_machines.is_empty() || non_oil_machines.is_empty() {
                    Proposal::cached_eval()
                } else {
                    Proposal::swap_machine_recipes(
                        oil_machines[rng.gen_range(0..oil_machines.len())],
                        non_oil_machines[rng.gen_range(0..non_oil_machines.len())],
                    )
                }
            }
            // Oil chain boundary: two oil machines trade recipes.
            5 => {
                if oil_machines.len() < 2 {
                    Proposal::cached_eval()
                } else {
                    Proposal::swap_machine_recipes(
                        oil_machines[rng.gen_range(0..oil_machines.len())],
                        oil_machines[rng.gen_range(0..oil_machines.len())],
                    )
                }
            }
            // Beacon module added.
            6 | 7 => Proposal::beacon_delta(
                rng.gen_range(0..beacons),
                1,
                *[4_000, 2_000, 0].get(rng.gen_range(0..3)).expect("in range"),
                *[8_000, 4_000, -12_000].get(rng.gen_range(0..3)).expect("in range"),
            ),
            // Beacon module removed (possibly the last one).
            8 | 9 => Proposal::beacon_delta(
                rng.gen_range(0..beacons),
                -1,
                *[-4_000, -2_000, 0].get(rng.gen_range(0..3)).expect("in range"),
                *[-8_000, -4_000, 12_000].get(rng.gen_range(0..3)).expect("in range"),
            ),
            // Extreme beacon edit: drives the 20% power floor.
            10 => Proposal::beacon_delta(rng.gen_range(0..beacons), 3, -16_000, -30_000),
            // Machine module swaps, including floor-clamping ones.
            11 | 12 => Proposal::machine_module_swap(
                rng.gen_range(0..machines),
                rng.gen_range(-1_000..=4_000),
                rng.gen_range(-30_000..=8_000),
                rng.gen_range(0..=2_000),
            ),
            // Beacon with no module change: pure count change.
            13 => Proposal::beacon_delta(rng.gen_range(0..beacons), 1, 0, 0),
            // Beacon removal with module change on a heavily beacond machine.
            14 => {
                let m = (0..machines)
                    .max_by_key(|&m| base.machines[m as usize].beacon_count)
                    .expect("machines");
                Proposal::machine_module_swap(m, 2_000, 1_000, 1_000)
            }
            // Last machine slot (bounds).
            _ => Proposal::machine_module_swap(machines - 1, 0, 0, 0),
        };
        proposals.push(proposal);
    }
    // Pin one of each kind so the corpus always covers all four paths.
    proposals[0] = Proposal::cached_eval();
    proposals[1] = Proposal::swap_machine_recipes(0, machines - 1);
    proposals[2] = Proposal::beacon_delta(0, 1, 4_000, 8_000);
    proposals[3] = Proposal::machine_module_swap(0, 0, -30_000, 0);
    proposals
}

#[cfg(target_os = "macos")]
#[test]
fn metal_matches_cpu_over_16384_mixed_proposals() {
    use crate::metal_proposals::MetalProposalEvaluator;

    let realistic = realistic_base();
    let base = &realistic.base;
    let proposals = mixed_proposals(base, 16_384, 0x5EED_1234_ABCD);
    let evaluator = MetalProposalEvaluator::new(base, proposals.len()).expect("Metal proposal evaluator");
    println!(
        "Metal device: {} (max {} threads/threadgroup, {} proposals)",
        evaluator.device_name(),
        evaluator.max_threads_per_group(),
        evaluator.max_proposals()
    );
    let gpu_scores = evaluator.eval(&proposals).expect("gpu evaluation");
    let cpu_scores = cpu_eval_proposals(base, &proposals);
    assert_eq!(gpu_scores.len(), proposals.len());

    let mut worst = 0.0f32;
    let mut kinds = [0usize; 4];
    for (index, (gpu, cpu)) in gpu_scores.iter().zip(cpu_scores.iter()).enumerate() {
        kinds[proposals[index].kind as usize] += 1;
        worst = worst.max(compare_scores(&format!("proposal[{index}]"), gpu, cpu));
    }
    println!(
        "proposal parity: {} proposals (cached {}, swap {}, beacon {}, module {}), worst float relative error {worst:e}",
        proposals.len(), kinds[0], kinds[1], kinds[2], kinds[3]
    );
    assert_eq!(kinds[KIND_CACHED_EVAL as usize] + kinds[KIND_SWAP_RECIPES as usize] + kinds[KIND_BEACON_DELTA as usize] + kinds[KIND_MACHINE_MODULE_SWAP as usize], proposals.len());
    for kind in [KIND_CACHED_EVAL, KIND_SWAP_RECIPES, KIND_BEACON_DELTA, KIND_MACHINE_MODULE_SWAP] {
        assert!(kinds[kind as usize] > 0, "corpus must cover kind {kind}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn benchmark_proposal_throughput_262k() {
    use crate::metal_proposals::MetalProposalEvaluator;

    let realistic = realistic_base();
    let base = &realistic.base;
    const BATCH: usize = 262_144;
    let proposals = mixed_proposals(base, BATCH, 0xFEED_262_144);
    let evaluator = MetalProposalEvaluator::new(base, BATCH).expect("Metal proposal evaluator");

    // Warm up: the first dispatch pays for pipeline setup.
    let gpu_scores = evaluator.eval(&proposals).expect("gpu warmup");

    const REPEATS: u32 = 10;
    let mut gpu_times = Vec::with_capacity(REPEATS as usize);
    for _ in 0..REPEATS {
        let start = Instant::now();
        evaluator.eval(&proposals).expect("gpu evaluation");
        gpu_times.push(start.elapsed());
    }
    let gpu_best = gpu_times.iter().copied().min().unwrap_or(Duration::MAX);
    gpu_times.sort();
    let gpu_median = gpu_times[gpu_times.len() / 2];

    // Single-threaded CPU over the same batch (one run, it is the slow side).
    let cpu_start = Instant::now();
    let cpu_scores = cpu_eval_proposals(base, &proposals);
    let cpu_elapsed = cpu_start.elapsed();

    // Throughput numbers are only meaningful if both sides still agree.
    let mut worst = 0.0f32;
    for (index, (gpu, cpu)) in gpu_scores.iter().zip(cpu_scores.iter()).enumerate() {
        worst = worst.max(compare_scores(&format!("bench[{index}]"), gpu, cpu));
    }

    let ns_per_proposal = |elapsed: Duration| elapsed.as_secs_f64() * 1e9 / BATCH as f64;
    let millions_per_second = |elapsed: Duration| BATCH as f64 / elapsed.as_secs_f64() / 1e6;
    println!("benchmark: {BATCH} mixed proposals on a 100x100 base (240 machines, 60 beacons)");
    println!(
        "  GPU {} best  : {:>8.3} ms  {:>8.3} ns/proposal  {:>8.2} M proposals/sec",
        evaluator.device_name(),
        gpu_best.as_secs_f64() * 1e3,
        ns_per_proposal(gpu_best),
        millions_per_second(gpu_best)
    );
    println!(
        "  GPU {} median: {:>8.3} ms  {:>8.3} ns/proposal  {:>8.2} M proposals/sec",
        evaluator.device_name(),
        gpu_median.as_secs_f64() * 1e3,
        ns_per_proposal(gpu_median),
        millions_per_second(gpu_median)
    );
    println!(
        "  CPU single thread: {:>8.3} ms  {:>8.3} ns/proposal",
        cpu_elapsed.as_secs_f64() * 1e3,
        ns_per_proposal(cpu_elapsed)
    );
    println!(
        "  speedup (best): {:.1}x   worst float relative error: {worst:e}",
        cpu_elapsed.as_secs_f64() / gpu_best.as_secs_f64()
    );
    assert!(
        gpu_best < cpu_elapsed,
        "GPU {:?} should beat single-thread CPU {:?}",
        gpu_best,
        cpu_elapsed
    );
}



/// A base at every proposal capacity at once: 1024 machines, 1024 beacons,
/// 32 links per beacon (32768 links, the cap) and 64 recipes, the shape of a
/// full 256x256 megabase stamp.
fn full_capacity_base() -> CompiledGpuBase {
    let mut builder = BaseBuilder::new(256, 256);
    let recipes: Vec<u32> = (0..MAX_RECIPES)
        .map(|r| builder.push_recipe(BaseRecipe::new(0.05 + 0.01 * r as f32, 1.0, 150.0 + r as f32)))
        .collect();
    for m in 0..MAX_MACHINES {
        let recipe = recipes[m % recipes.len()];
        builder.push_machine(
            BaseMachineSpec::new(recipe, 12_500, 375.0, ((m % 64) * 4) as u16, ((m / 64) * 8) as u16)
                .with_drain(12.5)
                .with_modules(-1_000 * (m % 2) as i32, 2_400, 400 * (m % 3) as i32),
        );
    }
    let links_per_beacon = MAX_LINKS / MAX_BEACONS;
    for b in 0..MAX_BEACONS {
        let (speed, power) = if b % 5 == 4 { (0, -8_000) } else { (6_000, 12_000) };
        let machines = (0..links_per_beacon).map(|k| ((b + k * 37) % MAX_MACHINES) as u32).collect();
        builder.push_beacon(BaseBeaconSpec::new(speed, power, machines));
    }
    builder.fixed_power_kw(500.0).robot_power_kw(200.0).ups_cost_ms(4.0).build().expect("full-capacity base")
}

#[test]
fn full_capacity_base_fits_every_limit() {
    let base = full_capacity_base();
    assert_eq!(base.machines.len(), MAX_MACHINES);
    assert_eq!(base.header.num_beacons as usize, MAX_BEACONS);
    assert_eq!(base.header.num_links as usize, MAX_LINKS);
    assert_eq!(base.header.num_recipes as usize, MAX_RECIPES);
    assert!(base.cached_score.spm > 0.0);
}

#[cfg(target_os = "macos")]
#[test]
fn metal_matches_cpu_at_full_proposal_capacity() {
    use crate::metal_proposals::MetalProposalEvaluator;

    let base = full_capacity_base();
    const BATCH: usize = 65_536;
    let proposals = mixed_proposals(&base, BATCH, 0x00C0_FFEE_1024);
    let evaluator = MetalProposalEvaluator::new(&base, BATCH).expect("Metal proposal evaluator");
    let gpu_scores = evaluator.eval(&proposals).expect("gpu warmup");

    let mut gpu_best = Duration::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        evaluator.eval(&proposals).expect("gpu evaluation");
        gpu_best = gpu_best.min(start.elapsed());
    }
    let start = Instant::now();
    let cpu_scores = cpu_eval_proposals(&base, &proposals);
    let cpu_elapsed = start.elapsed();

    let mut worst = 0.0f32;
    for (index, (gpu, cpu)) in gpu_scores.iter().zip(cpu_scores.iter()).enumerate() {
        worst = worst.max(compare_scores(&format!("full[{index}]"), gpu, cpu));
    }
    let rate = |d: Duration| BATCH as f64 / d.as_secs_f64() / 1e6;
    println!(
        "full-capacity proposals: {BATCH} on 1024 machines / 1024 beacons / {} links / {} recipes",
        base.header.num_links, base.header.num_recipes
    );
    println!(
        "  GPU {:.3} ms ({:.2} M proposals/s)  CPU single thread {:.3} ms ({:.2} M proposals/s)  worst float relative error {worst:e}",
        gpu_best.as_secs_f64() * 1e3,
        rate(gpu_best),
        cpu_elapsed.as_secs_f64() * 1e3,
        rate(cpu_elapsed)
    );
    assert!(gpu_best < cpu_elapsed, "GPU {gpu_best:?} should beat single-thread CPU {cpu_elapsed:?}");
}
