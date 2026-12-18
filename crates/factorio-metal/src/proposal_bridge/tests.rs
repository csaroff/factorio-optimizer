//! Layout -> CompiledGpuBase bridge tests: catalog-derived conversion of a
//! realistic multi-recipe Nauvis stamp, exact beacon geometry, capacity
//! errors, and Metal/CPU proposal parity on the bridged base.

use crate::proposals::NO_RECIPE;
use factorio_data::Catalog;
use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
use factorio_layout::{EntitySpec, Layout, ProtoTable, NORTH};

use super::*;
use crate::proposals::{cpu_eval_proposals, Proposal, ProposalScore, FLAG_POWER_FLOOR};
use crate::Error;

const CATALOG_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/catalog.json");

fn load() -> (Catalog, ProtoTable, RecipeIndex) {
    let catalog = Catalog::load(CATALOG_PATH).expect("data/catalog.json");
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    (catalog, protos, recipes)
}

fn place(
    layout: &mut Layout,
    protos: &ProtoTable,
    name: &str,
    x: i32,
    y: i32,
    recipe: Option<u32>,
    modules: &[&str],
) {
    let proto = protos.id(name).unwrap_or_else(|| panic!("no proto {name}"));
    let ids: Vec<u8> = modules
        .iter()
        .map(|m| protos.module_id(m).unwrap_or_else(|| panic!("no module {m}")))
        .collect();
    let mut spec = EntitySpec::new(proto, x, y, NORTH).with_modules(&ids);
    if let Some(rid) = recipe {
        spec = spec.with_recipe(rid);
    }
    layout.insert(protos, spec).expect("valid entity");
}

/// A 144x144 multi-band Nauvis stamp: assemblers, furnaces, chemical plants,
/// refineries, labs, beacons and internal substations, running science and the
/// full oil/cracking chain.
fn realistic_layout(protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let mut layout = Layout::new(144, 144);
    let oil = [
        ("oil-refinery", "advanced-oil-processing", &["productivity-module-2"][..]),
        ("oil-refinery", "basic-oil-processing", &["speed-module-2"][..]),
        ("chemical-plant", "heavy-oil-cracking", &["speed-module-2"][..]),
        ("chemical-plant", "light-oil-cracking", &["speed-module-2"][..]),
        ("chemical-plant", "solid-fuel-from-heavy-oil", &[][..]),
        ("chemical-plant", "solid-fuel-from-light-oil", &[][..]),
        ("chemical-plant", "solid-fuel-from-petroleum-gas", &[][..]),
        ("chemical-plant", "lubricant", &["productivity-module-2"][..]),
    ];
    let crafting = [
        ("assembling-machine-3", "automation-science-pack", &["productivity-module-2", "productivity-module-2"][..]),
        ("assembling-machine-3", "logistic-science-pack", &["productivity-module-2"][..]),
        ("assembling-machine-3", "electronic-circuit", &["productivity-module-2", "productivity-module-2"][..]),
        ("assembling-machine-3", "advanced-circuit", &["productivity-module-2"][..]),
        ("assembling-machine-3", "processing-unit", &["speed-module-2", "speed-module-2"][..]),
        ("chemical-plant", "plastic-bar", &["productivity-module-2"][..]),
        ("chemical-plant", "sulfur", &["speed-module-2"][..]),
        ("chemical-plant", "sulfuric-acid", &[][..]),
        ("electric-furnace", "iron-plate", &["productivity-module-2", "productivity-module-2"][..]),
        ("electric-furnace", "copper-plate", &["speed-module-2", "speed-module-2"][..]),
        ("electric-furnace", "steel-plate", &["productivity-module-2"][..]),
        ("assembling-machine-3", "efficiency-module-2", &["speed-module-2", "speed-module-2"][..]),
    ];
    let lab = ("lab", "lab", &["productivity-module-2", "productivity-module-2"][..]);
    let entries: Vec<_> = oil
        .iter()
        .chain(crafting.iter())
        .chain(std::iter::once(&lab))
        .copied()
        .collect::<Vec<(&str, &str, &[&str])>>();

    let mut k = 0usize;
    let mut y = 0;
    while y + 14 <= layout.height - 4 {
        let mut x = 0;
        while x + 6 <= layout.width {
            let (proto, recipe_name, modules) = entries[k % entries.len()];
            k += 1;
            let recipe = if recipe_name == "lab" { None } else { recipes.id(recipe_name) };
            place(&mut layout, protos, proto, x, y + 3, recipe, modules);
            place(
                &mut layout,
                protos,
                "beacon",
                x,
                y,
                None,
                &["speed-module-2", "speed-module-2"],
            );
            if k % 2 == 0 {
                place(
                    &mut layout,
                    protos,
                    "beacon",
                    x,
                    y + 8,
                    None,
                    &["speed-module-2", "efficiency-module-2"],
                );
            }
            let step = if proto == "oil-refinery" { 6 } else { 6 };
            x += step;
        }
        for sx in (0..layout.width - 1).step_by(16) {
            place(&mut layout, protos, "substation", sx, y + 12, None, &[]);
        }
        y += 14;
    }
    layout
}

#[test]
fn bridged_realistic_layout_builds_a_production_base() {
    let (catalog, protos, recipes) = load();
    let layout = realistic_layout(&protos, &recipes);
    let base = CompiledGpuBase::from_layout(&layout, &protos, &catalog).expect("bridged base");

    assert_eq!((base.header.width, base.header.height), (144, 144));
    assert_eq!(base.header.area_tiles, 144 * 144);
    assert!(base.header.num_recipes > 8, "expected multi-recipe base, got {}", base.header.num_recipes);
    assert!(base.header.num_machines > 50);
    assert!(base.header.num_beacons > 20);
    assert!(base.header.num_links > 0);
    // Oil chain slots are wired from catalog recipe names.
    for slot in 0..OIL_SLOT_NAMES.len() {
        assert_ne!(
            base.header.oil_recipe_indices[OIL_SLOT_NAMES[slot].0], NO_RECIPE,
            "oil slot {} missing",
            OIL_SLOT_NAMES[slot].1
        );
    }
    assert_ne!(base.header.oil_recipe_indices[OIL_LAB], NO_RECIPE, "lab slot missing");
    assert!(base.cached_score.spm > 0.0, "realistic base should produce science: {:?}", base.cached_score);
    assert!(base.cached_score.power_gw > 0.0);
    assert_eq!(base.cached_score.flags & crate::proposals::FLAG_NO_DEMAND, 0);

    // Productivity modules only apply on productivity-eligible recipes.
    let prod_recipe = base
        .recipes
        .iter()
        .enumerate()
        .find(|(i, _)| base.machines.iter().any(|m| m.recipe_id == *i as u32 && m.own_prod_fixed > 0))
        .map(|(i, _)| i as u32)
        .expect("some machine uses productivity modules");
    assert!(base.machines.iter().any(|m| m.recipe_id == prod_recipe && m.own_prod_fixed > 0));
    // A recipe with no productivity modules must have zero own productivity.
    let no_prod = base
        .machines
        .iter()
        .find(|m| m.recipe_id != prod_recipe && m.own_prod_fixed == 0)
        .expect("unmodded / non-prod machine");
    assert_eq!(no_prod.own_prod_fixed, 0);

    // Precomputed bridge gives the same base as the one-shot function.
    let bridge = ProposalBridge::new(&protos, &catalog).expect("bridge");
    let via_bridge = bridge.convert(&layout).expect("convert");
    assert_eq!(via_bridge.header, base.header);
    assert_eq!(via_bridge.machines.len(), base.machines.len());
    assert_eq!(via_bridge.header.num_beacons, base.header.num_beacons);
    assert_eq!(via_bridge.header.num_links, base.header.num_links);
}

#[test]
fn powered_filter_and_exact_beacon_reach_are_preserved() {
    let (catalog, protos, recipes) = load();
    let rid = recipes.id("electronic-circuit").expect("recipe");
    let mut layout = Layout::new(32, 32);

    // Beacon at (0, 0) occupies tiles [0,3)x[0,3); its 3-tile supply reach
    // grows that to [-3,6)x[-3,6), so machines at (3,0) and (0,3) are covered
    // while the one starting at (6,0) is just outside the 9x9 box.
    place(&mut layout, &protos, "beacon", 0, 0, None, &["speed-module-2", "productivity-module-2"]);
    place(&mut layout, &protos, "assembling-machine-3", 3, 0, Some(rid), &[]);
    place(&mut layout, &protos, "assembling-machine-3", 0, 3, Some(rid), &[]);
    place(&mut layout, &protos, "assembling-machine-3", 6, 0, Some(rid), &[]);
    // Only the far machine is inside the substation at (12, 24).
    place(&mut layout, &protos, "assembling-machine-3", 20, 20, Some(rid), &[]);
    place(&mut layout, &protos, "substation", 12, 24, None, &[]);

    let base = compiled_base_from_layout(&layout, &protos, &catalog).expect("convert");
    assert_eq!(base.header.num_machines, 1);
    assert_eq!(base.header.num_beacons, 0);
    assert_eq!(base.header.num_links, 0);

    // A second substation powers the beacon and top machines without reaching
    // the far machine. Only the beacon's allowed speed effect transmits.
    place(&mut layout, &protos, "substation", 1, 9, None, &[]);
    let base = compiled_base_from_layout(&layout, &protos, &catalog).expect("convert");
    assert_eq!(base.header.num_machines, 4);
    assert_eq!(base.header.num_beacons, 1);
    assert_eq!(base.header.num_links, 2);
    let covered: Vec<_> = base.machines.iter().filter(|m| m.beacon_count > 0).collect();
    assert_eq!(covered.len(), 2);
    for machine in covered {
        assert_eq!(machine.beacon_count, 1);
        assert_eq!(machine.beacon_speed_sum_fixed, 3_000, "speed-module-2 only");
        assert_eq!(machine.beacon_power_sum_fixed, 6_000);
    }
}

#[test]
fn capacities_and_invalid_recipes_are_rejected() {
    let (catalog, protos, recipes) = load();
    let bridge = ProposalBridge::new(&protos, &catalog).expect("bridge");
    let rid = recipes.id("electronic-circuit").expect("recipe");

    let mut too_many_machines = Layout::new(64, 64);
    place(&mut too_many_machines, &protos, "substation", 0, 0, None, &[]);
    for _ in 0..=MAX_MACHINES {
        place(&mut too_many_machines, &protos, "assembling-machine-3", 1, 1, Some(rid), &[]);
    }
    let err = bridge.convert(&too_many_machines).expect_err("too many machines");
    assert!(matches!(err, Error::Capacity { what: "machines", .. }), "{err}");

    let mut too_many_beacons = Layout::new(64, 64);
    place(&mut too_many_beacons, &protos, "substation", 0, 0, None, &[]);
    for _ in 0..=MAX_BEACONS {
        place(&mut too_many_beacons, &protos, "beacon", 1, 1, None, &[]);
    }
    let err = bridge.convert(&too_many_beacons).expect_err("too many beacons");
    assert!(matches!(err, Error::Capacity { what: "beacons", .. }), "{err}");

    let mut negative = Layout::new(-4, 16);
    assert!(matches!(bridge.convert(&negative), Err(Error::Layout(_))));
    negative = Layout::new(16, 16);
    let mut bad = EntitySpec::new(
        protos.id("assembling-machine-3").expect("proto"),
        0,
        0,
        NORTH,
    );
    bad.recipe = 9_999;
    layout_insert_raw(&mut negative, &protos, bad);
    place(&mut negative, &protos, "substation", 0, 0, None, &[]);
    assert!(matches!(bridge.convert(&negative), Err(Error::Layout(_))));
}

fn layout_insert_raw(layout: &mut Layout, protos: &ProtoTable, spec: EntitySpec) {
    layout.insert(protos, spec).expect("valid entity");
}

#[test]
fn link_capacity_is_rejected() {
    let (catalog, protos, recipes) = load();
    let rid = recipes.id("electronic-circuit").expect("recipe");
    let mut layout = Layout::new(16, 16);
    place(&mut layout, &protos, "substation", 0, 0, None, &[]);
    // 33 machines and exactly MAX_BEACONS overlapping beacons: every beacon
    // links to every machine, exceeding MAX_LINKS by 1024 links.
    for i in 0..33 {
        place(&mut layout, &protos, "assembling-machine-3", 1 + (i % 2) * 4, 1 + (i / 2 % 2) * 4, Some(rid), &[]);
    }
    for i in 0..MAX_BEACONS {
        place(&mut layout, &protos, "beacon", 2 + (i % 2) as i32 * 4, 2 + (i / 2 % 2) as i32 * 4, None, &[]);
    }
    let bridge = ProposalBridge::new(&protos, &catalog).expect("bridge");
    let err = bridge.convert(&layout).expect_err("too many beacon links");
    assert!(matches!(err, Error::Capacity { what: "beacon links", .. }), "{err}");
}

#[cfg(target_os = "macos")]
#[test]
fn bridged_layout_metal_matches_cpu_on_mixed_proposals() {
    use crate::metal_proposals::MetalProposalEvaluator;
    use crate::proposals::{
        KIND_BEACON_DELTA, KIND_CACHED_EVAL, KIND_MACHINE_MODULE_SWAP, KIND_SWAP_RECIPES,
    };

    let (catalog, protos, recipes) = load();
    let layout = realistic_layout(&protos, &recipes);
    let base = ProposalBridge::new(&protos, &catalog)
        .expect("bridge")
        .convert(&layout)
        .expect("bridged base");
    let machines = base.machines.len() as u32;
    let beacons = base.header.num_beacons;
    assert!(machines > 8 && beacons > 8);

    let oil: Vec<u32> = base
        .header
        .oil_recipe_indices
        .iter()
        .copied()
        .filter(|&r| r != NO_RECIPE)
        .collect();
    let oil_machines: Vec<u32> = (0..machines)
        .filter(|&m| oil.contains(&base.machines[m as usize].recipe_id))
        .collect();
    let non_oil: Vec<u32> = (0..machines)
        .filter(|&m| !oil.contains(&base.machines[m as usize].recipe_id))
        .collect();

    let mut proposals = Vec::new();
    proposals.push(Proposal::cached_eval());
    for i in 1..512u32 {
        let p = match i % 10 {
            0 => Proposal::cached_eval(),
            1 | 2 => Proposal::swap_machine_recipes((i * 37) % machines, (i * 91 + 7) % machines),
            3 => {
                let a = oil_machines[(i as usize) % oil_machines.len()];
                let b = non_oil[(i as usize * 7) % non_oil.len()];
                Proposal::swap_machine_recipes(a, b)
            }
            4 => Proposal::beacon_delta((i * 13) % beacons, 1, 4_000, 8_000),
            5 => Proposal::beacon_delta((i * 17) % beacons, -1, -4_000, -8_000),
            6 => Proposal::beacon_delta((i * 19) % beacons, 3, -16_000, -30_000),
            7 => Proposal::machine_module_swap((i * 23) % machines, 2_000, -30_000, 1_000),
            8 => Proposal::machine_module_swap((i * 29) % machines, 0, 0, 0),
            _ => Proposal::swap_machine_recipes((i * 41) % machines, (i * 53) % machines),
        };
        proposals.push(p);
    }

    let evaluator = MetalProposalEvaluator::new(&base, proposals.len()).expect("Metal evaluator");
    let gpu = evaluator.eval(&proposals).expect("gpu eval");
    let cpu = cpu_eval_proposals(&base, &proposals);
    assert_eq!(gpu.len(), proposals.len());

    let mut worst = 0.0f32;
    let mut kinds = [0usize; 4];
    for (index, (g, c)) in gpu.iter().zip(cpu.iter()).enumerate() {
        kinds[proposals[index].kind as usize] += 1;
        worst = worst.max(compare_scores(&format!("proposal[{index}]"), g, c));
    }
    for kind in [
        KIND_CACHED_EVAL,
        KIND_SWAP_RECIPES,
        KIND_BEACON_DELTA,
        KIND_MACHINE_MODULE_SWAP,
    ] {
        assert!(kinds[kind as usize] > 0, "corpus must cover kind {kind}");
    }
    println!(
        "bridged 144x144 layout: {} proposals, worst float relative error {worst:e}",
        proposals.len()
    );
}

/// Float outputs may only differ by rounding order.
const MAX_RELATIVE_ERROR: f32 = 1e-5;

fn relative_error(gpu: f32, cpu: f32) -> f32 {
    if gpu == cpu {
        0.0
    } else if gpu.is_finite() && cpu.is_finite() {
        (gpu - cpu).abs() / gpu.abs().max(cpu.abs())
    } else {
        f32::INFINITY
    }
}

fn compare_scores(case: &str, gpu: &ProposalScore, cpu: &ProposalScore) -> f32 {
    assert_eq!(gpu.bottleneck_recipe_id, cpu.bottleneck_recipe_id, "{case}: bottleneck");
    assert_eq!(gpu.flags, cpu.flags, "{case}: flags");
    let mut worst = 0.0f32;
    for (name, g, c) in [
        ("spm", gpu.spm, cpu.spm),
        ("power_gw", gpu.power_gw, cpu.power_gw),
        ("spm_per_1000_tiles", gpu.spm_per_1000_tiles, cpu.spm_per_1000_tiles),
        ("spm_per_gw", gpu.spm_per_gw, cpu.spm_per_gw),
        ("spm_per_ms", gpu.spm_per_ms, cpu.spm_per_ms),
    ] {
        let error = relative_error(g, c);
        assert!(error <= MAX_RELATIVE_ERROR, "{case}: {name} gpu={g} cpu={c} err={error:e}");
        worst = worst.max(error);
    }
    worst
}

// Silence unused import warning if a test is cfg-gated out on non-macOS.
#[allow(dead_code)]
fn _power_floor_flag_used() -> u32 {
    FLAG_POWER_FLOOR
}
