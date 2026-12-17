//! 12 frozen, genuinely free-form, unaligned Nauvis routing scenarios for Bake-off A.
//!
//! Every scenario contains placed production machines (and optional beacons/rails)
//! at irregular, non-templated coordinates and rotations, plus explicit fluid and
//! item flow demands. Candidate routers must satisfy all demands physically without
//! moving or deleting any seed entity.

use factorio_data::Catalog;
use factorio_eval::bridge::RecipeIndex;
use factorio_layout::geometry::{EAST, NORTH, SOUTH, WEST};
use factorio_layout::layout::{EntityId, FluidId};
use factorio_layout::{EntitySpec, Layout, ProtoTable};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::router::{AllowedModes, FluidNetDemand, ItemFlowDemand, RoutingProblem};

// Canonical fluid IDs used across Bake-off A scenarios.
pub const FLUID_WATER: FluidId = 1;
pub const FLUID_CRUDE_OIL: FluidId = 2;
pub const FLUID_HEAVY_OIL: FluidId = 3;
pub const FLUID_LIGHT_OIL: FluidId = 4;
pub const FLUID_PETROLEUM: FluidId = 5;
pub const FLUID_LUBRICANT: FluidId = 6;
pub const FLUID_SULFURIC_ACID: FluidId = 7;

fn add_machine(
    layout: &mut Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    proto_name: &str,
    x: i32,
    y: i32,
    dir: u8,
    recipe_name: Option<&str>,
    mod_name: Option<&str>,
    fluids: &[(usize, FluidId)],
) -> EntityId {
    let pid = protos.id(proto_name).unwrap_or_else(|| panic!("proto {proto_name}"));
    let slots = protos.get(pid).module_slots as usize;
    let mut spec = EntitySpec::new(pid, x, y, dir);
    if let Some(rn) = recipe_name {
        if let Some(rid) = recipes.id(rn) {
            spec = spec.with_recipe(rid);
        }
    }
    if let Some(mn) = mod_name {
        if let Some(mid) = protos.module_id(mn) {
            let mods = vec![mid; slots];
            spec = spec.with_modules(&mods);
        }
    }
    for &(fb, fid) in fluids {
        spec = spec.with_fluid(fb, fid);
    }
    layout.insert(protos, spec).expect("insert seed entity")
}

/// Build all 12 Bake-off A scenarios deterministically.
pub fn build_bakeoff_a_scenarios<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> Vec<RoutingProblem<'a>> {
    vec![
        s01_di_cluster(catalog, protos, recipes),
        s02_oil_rotated_refineries(catalog, protos, recipes),
        s03_dense_belt_corridor(catalog, protos, recipes),
        s04_tight_roboport_boundary(catalog, protos, recipes),
        s05_hybrid_chemical_science(catalog, protos, recipes),
        s06_beaconed_maze(catalog, protos, recipes),
        s07_high_flow_charging_trap(catalog, protos, recipes),
        s08_internal_power_gauntlet(catalog, protos, recipes),
        s09_multi_fluid_5way(catalog, protos, recipes),
        s10_sparse_long_haul(catalog, protos, recipes),
        s11_full_6pack_medium(catalog, protos, recipes),
        s12_full_150spm_cloud(catalog, protos, recipes),
    ]
}

/// 01: Irregular copper-cable -> electronic-circuit -> advanced-circuit cluster.
/// Some machines are 1 tile apart (ideal for DI), others offset (belts/long-handed).
fn s01_di_cluster<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(34, 30);
    let c1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 4, 4, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let c2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 4, 11, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let c3 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 12, 18, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    // 1-tile gap from c1 and c2 -> direct insertion possible!
    let ec1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 8, 4, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let ec2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 8, 11, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    // Offset downstream advanced circuits (needs belts or long-handed + belts).
    let ac1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 20, 6, NORTH, Some("advanced-circuit"), Some("productivity-module-2"), &[]);
    let ac2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 24, 16, NORTH, Some("advanced-circuit"), Some("productivity-module-2"), &[]);
    let _b1 = add_machine(&mut l, protos, recipes, "beacon", 14, 8, NORTH, None, Some("speed-module-2"), &[]);

    RoutingProblem {
        scenario_id: "01_di_cluster".into(),
        description: "Free-form copper-cable -> green -> red circuit cluster (DI + belt hybrid, no bots allowed)".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand {
                name: "cable_to_ec1".into(),
                item: "copper-cable".into(),
                producers: vec![c1],
                consumers: vec![ec1],
                required_ips: 15.0,
                allowed: AllowedModes { direct_insertion: true, belts: true, bots: false },
            },
            ItemFlowDemand {
                name: "cable_to_ec2".into(),
                item: "copper-cable".into(),
                producers: vec![c2],
                consumers: vec![ec2],
                required_ips: 15.0,
                allowed: AllowedModes { direct_insertion: true, belts: true, bots: false },
            },
            ItemFlowDemand {
                name: "cable_to_ac".into(),
                item: "copper-cable".into(),
                producers: vec![c3],
                consumers: vec![ac1, ac2],
                required_ips: 8.0,
                allowed: AllowedModes { direct_insertion: true, belts: true, bots: false },
            },
            ItemFlowDemand {
                name: "ec_to_ac".into(),
                item: "electronic-circuit".into(),
                producers: vec![ec1, ec2],
                consumers: vec![ac1, ac2],
                required_ips: 6.0,
                allowed: AllowedModes { direct_insertion: true, belts: true, bots: false },
            },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 02: 3 oil refineries at DIFFERENT rotations (NORTH, EAST, SOUTH) + heavy/light cracking
/// + lubricant chemical plants. Must connect 5 distinct fluids + boundary water/crude-oil
/// with ZERO fluid mixing!
fn s02_oil_rotated_refineries<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(44, 40);
    // Oil refinery fluidboxes: 0=water, 1=crude-oil (inputs), 2=heavy, 3=light, 4=petroleum (outputs).
    let ref_fluids = [
        (0, FLUID_WATER),
        (1, FLUID_CRUDE_OIL),
        (2, FLUID_HEAVY_OIL),
        (3, FLUID_LIGHT_OIL),
        (4, FLUID_PETROLEUM),
    ];
    let r1 = add_machine(&mut l, protos, recipes, "oil-refinery", 6, 6, NORTH, Some("advanced-oil-processing"), Some("productivity-module-2"), &ref_fluids);
    let r2 = add_machine(&mut l, protos, recipes, "oil-refinery", 20, 5, EAST, Some("advanced-oil-processing"), Some("productivity-module-2"), &ref_fluids);
    let r3 = add_machine(&mut l, protos, recipes, "oil-refinery", 33, 8, SOUTH, Some("advanced-oil-processing"), Some("productivity-module-2"), &ref_fluids);

    // Chemical plants: fluidboxes 0,1 inputs (north edge), 2,3 outputs (south edge).
    // Heavy cracking: 0=water, 1=heavy-oil -> 2=light-oil.
    let hc1 = add_machine(&mut l, protos, recipes, "chemical-plant", 8, 24, NORTH, Some("heavy-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_HEAVY_OIL), (2, FLUID_LIGHT_OIL)]);
    // Light cracking: 0=water, 1=light-oil -> 2=petroleum.
    let lc1 = add_machine(&mut l, protos, recipes, "chemical-plant", 22, 26, WEST, Some("light-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)]);
    let lc2 = add_machine(&mut l, protos, recipes, "chemical-plant", 32, 26, EAST, Some("light-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)]);
    // Lubricant: 0=heavy-oil -> 2=lubricant.
    let lube = add_machine(&mut l, protos, recipes, "chemical-plant", 4, 33, SOUTH, Some("lubricant"), Some("productivity-module-2"), &[(0, FLUID_HEAVY_OIL), (2, FLUID_LUBRICANT)]);

    RoutingProblem {
        scenario_id: "02_oil_rotated_refineries".into(),
        description: "3 differently-rotated refineries (N/E/S) + rotated cracking & lube chem plants, 5 unmixed fluids + boundary feeds".into(),
        base_layout: l,
        fluid_demands: vec![
            FluidNetDemand {
                name: "water_supply".into(),
                fluid_id: FLUID_WATER,
                endpoints: vec![(r1, 0), (r2, 0), (r3, 0), (hc1, 0), (lc1, 0), (lc2, 0)],
                requires_boundary_port: true,
            },
            FluidNetDemand {
                name: "crude_oil_supply".into(),
                fluid_id: FLUID_CRUDE_OIL,
                endpoints: vec![(r1, 1), (r2, 1), (r3, 1)],
                requires_boundary_port: true,
            },
            FluidNetDemand {
                name: "heavy_oil_net".into(),
                fluid_id: FLUID_HEAVY_OIL,
                endpoints: vec![(r1, 2), (r2, 2), (r3, 2), (hc1, 1), (lube, 0)],
                requires_boundary_port: false,
            },
            FluidNetDemand {
                name: "light_oil_net".into(),
                fluid_id: FLUID_LIGHT_OIL,
                endpoints: vec![(r1, 3), (r2, 3), (r3, 3), (hc1, 2), (lc1, 1), (lc2, 1)],
                requires_boundary_port: false,
            },
            FluidNetDemand {
                name: "petroleum_net".into(),
                fluid_id: FLUID_PETROLEUM,
                endpoints: vec![(r1, 4), (r2, 4), (r3, 4), (lc1, 2), (lc2, 2)],
                requires_boundary_port: false,
            },
        ],
        item_demands: vec![],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 03: Pure belt/DI corridor (no bots permitted) with crossing item flows requiring underground belts.
fn s03_dense_belt_corridor<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(42, 34);
    // Crossing topology: top-left gear -> bottom-right belt & inserter;
    // bottom-left cable/ec -> top-right inserter & green science!
    let g1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 4, 4, NORTH, Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let g2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 4, 10, NORTH, Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let cab = add_machine(&mut l, protos, recipes, "assembling-machine-3", 4, 24, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let ec = add_machine(&mut l, protos, recipes, "assembling-machine-3", 10, 24, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let belt = add_machine(&mut l, protos, recipes, "assembling-machine-3", 28, 24, NORTH, Some("transport-belt"), Some("speed-module-2"), &[]);
    let ins = add_machine(&mut l, protos, recipes, "assembling-machine-3", 28, 6, NORTH, Some("inserter"), Some("speed-module-2"), &[]);
    let sci = add_machine(&mut l, protos, recipes, "assembling-machine-3", 36, 15, NORTH, Some("logistic-science-pack"), Some("productivity-module-2"), &[]);
    // Central obstacle beacons forcing underground weaving.
    let _b1 = add_machine(&mut l, protos, recipes, "beacon", 18, 12, NORTH, None, Some("speed-module-2"), &[]);
    let _b2 = add_machine(&mut l, protos, recipes, "beacon", 18, 18, NORTH, None, Some("speed-module-2"), &[]);

    let no_bots = AllowedModes { direct_insertion: true, belts: true, bots: false };
    RoutingProblem {
        scenario_id: "03_dense_belt_corridor".into(),
        description: "Crossing belt flows around central beacons (bots forbidden; needs underground belts)".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "cable_to_ec".into(), item: "copper-cable".into(), producers: vec![cab], consumers: vec![ec], required_ips: 12.0, allowed: no_bots },
            ItemFlowDemand { name: "gear_to_belt".into(), item: "iron-gear-wheel".into(), producers: vec![g1, g2], consumers: vec![belt], required_ips: 10.0, allowed: no_bots },
            ItemFlowDemand { name: "gear_to_ins".into(), item: "iron-gear-wheel".into(), producers: vec![g1, g2], consumers: vec![ins], required_ips: 8.0, allowed: no_bots },
            ItemFlowDemand { name: "ec_to_ins".into(), item: "electronic-circuit".into(), producers: vec![ec], consumers: vec![ins], required_ips: 8.0, allowed: no_bots },
            ItemFlowDemand { name: "belt_to_sci".into(), item: "transport-belt".into(), producers: vec![belt], consumers: vec![sci], required_ips: 5.0, allowed: no_bots },
            ItemFlowDemand { name: "ins_to_sci".into(), item: "inserter".into(), producers: vec![ins], consumers: vec![sci], required_ips: 5.0, allowed: no_bots },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 04: 54x54 stamp — roboport 50x50 orange zone ONLY fits inside x in [24..26], y in [24..26]
/// to maintain >= 1 tile gap across 2x2 wraparound! Tests exact roboport placement awareness.
fn s04_tight_roboport_boundary<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(54, 54);
    let m1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 5, 5, NORTH, Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let m2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 45, 6, NORTH, Some("automation-science-pack"), Some("productivity-module-2"), &[]);
    let m3 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 6, 45, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let m4 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 44, 44, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let lab1 = add_machine(&mut l, protos, recipes, "lab", 25, 8, NORTH, None, Some("productivity-module-2"), &[]);
    let lab2 = add_machine(&mut l, protos, recipes, "lab", 25, 42, NORTH, None, Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "04_tight_roboport_boundary".into(),
        description: "54x54 stamp with ultra-tight 2x2 roboport placement window [24..26, 24..26]".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "gear_to_red".into(), item: "iron-gear-wheel".into(), producers: vec![m1], consumers: vec![m2], required_ips: 6.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "cable_to_ec".into(), item: "copper-cable".into(), producers: vec![m3], consumers: vec![m4], required_ips: 10.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "red_to_labs".into(), item: "automation-science-pack".into(), producers: vec![m2], consumers: vec![lab1, lab2], required_ips: 4.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 05: Hybrid chemical science cluster (petroleum + water pipes + engines + red circuits + sulfur + blue science).
fn s05_hybrid_chemical_science<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(56, 46);
    let r1 = add_machine(&mut l, protos, recipes, "oil-refinery", 5, 6, NORTH, Some("basic-oil-processing"), Some("productivity-module-2"), &[(1, FLUID_CRUDE_OIL), (4, FLUID_PETROLEUM)]);
    let sul = add_machine(&mut l, protos, recipes, "chemical-plant", 16, 6, EAST, Some("sulfur"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_PETROLEUM)]);
    let pla = add_machine(&mut l, protos, recipes, "chemical-plant", 16, 14, SOUTH, Some("plastic-bar"), Some("productivity-module-2"), &[(0, FLUID_PETROLEUM)]);
    let pipe_m = add_machine(&mut l, protos, recipes, "assembling-machine-3", 6, 26, NORTH, Some("pipe"), Some("speed-module-2"), &[]);
    let gear_m = add_machine(&mut l, protos, recipes, "assembling-machine-3", 6, 32, NORTH, Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let eng1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 14, 28, NORTH, Some("engine-unit"), Some("productivity-module-2"), &[]);
    let eng2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 20, 28, NORTH, Some("engine-unit"), Some("productivity-module-2"), &[]);
    let ac = add_machine(&mut l, protos, recipes, "assembling-machine-3", 30, 14, NORTH, Some("advanced-circuit"), Some("productivity-module-2"), &[]);
    let blue1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 42, 16, NORTH, Some("chemical-science-pack"), Some("productivity-module-2"), &[]);
    let blue2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 42, 24, NORTH, Some("chemical-science-pack"), Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "05_hybrid_chemical_science".into(),
        description: "Hybrid fluid + solid chemical-science cluster (refinery, rotated chem plants, engines, red circuits, blue packs)".into(),
        base_layout: l,
        fluid_demands: vec![
            FluidNetDemand { name: "crude_in".into(), fluid_id: FLUID_CRUDE_OIL, endpoints: vec![(r1, 1)], requires_boundary_port: true },
            FluidNetDemand { name: "water_in".into(), fluid_id: FLUID_WATER, endpoints: vec![(sul, 0)], requires_boundary_port: true },
            FluidNetDemand { name: "petrol_net".into(), fluid_id: FLUID_PETROLEUM, endpoints: vec![(r1, 4), (sul, 1), (pla, 0)], requires_boundary_port: false },
        ],
        item_demands: vec![
            ItemFlowDemand { name: "pipe_to_eng".into(), item: "pipe".into(), producers: vec![pipe_m], consumers: vec![eng1, eng2], required_ips: 4.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "gear_to_eng".into(), item: "iron-gear-wheel".into(), producers: vec![gear_m], consumers: vec![eng1, eng2], required_ips: 2.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "plastic_to_ac".into(), item: "plastic-bar".into(), producers: vec![pla], consumers: vec![ac], required_ips: 4.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "eng_to_blue".into(), item: "engine-unit".into(), producers: vec![eng1, eng2], consumers: vec![blue1, blue2], required_ips: 2.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ac_to_blue".into(), item: "advanced-circuit".into(), producers: vec![ac], consumers: vec![blue1, blue2], required_ips: 3.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "sulfur_to_blue".into(), item: "sulfur".into(), producers: vec![sul], consumers: vec![blue1, blue2], required_ips: 1.5, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 06: Dense beaconed maze leaving narrow 1-2 tile corridors (tests underground weaving + long inserters).
fn s06_beaconed_maze<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(44, 36);
    // Place irregular beacons creating tight 2-tile channels.
    for &(bx, by) in &[(10, 4), (10, 14), (10, 24), (22, 8), (22, 18), (22, 28), (32, 12), (32, 22)] {
        add_machine(&mut l, protos, recipes, "beacon", bx, by, NORTH, None, Some("speed-module-2"), &[]);
    }
    let f1 = add_machine(&mut l, protos, recipes, "electric-furnace", 4, 6, NORTH, Some("stone-brick"), Some("productivity-module-2"), &[]);
    let f2 = add_machine(&mut l, protos, recipes, "electric-furnace", 4, 22, NORTH, Some("stone-brick"), Some("productivity-module-2"), &[]);
    let w1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 16, 10, NORTH, Some("stone-wall"), Some("speed-module-2"), &[]);
    let g1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 16, 22, NORTH, Some("grenade"), Some("speed-module-2"), &[]);
    let pm = add_machine(&mut l, protos, recipes, "assembling-machine-3", 27, 4, NORTH, Some("piercing-rounds-magazine"), Some("speed-module-2"), &[]);
    let mil = add_machine(&mut l, protos, recipes, "assembling-machine-3", 37, 16, NORTH, Some("military-science-pack"), Some("productivity-module-2"), &[]);

    let no_bots = AllowedModes { direct_insertion: true, belts: true, bots: false };
    RoutingProblem {
        scenario_id: "06_beaconed_maze".into(),
        description: "Dense beacon maze with narrow corridors (bots disabled; tests underground belt & long-inserter weaving)".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "brick_to_wall".into(), item: "stone-brick".into(), producers: vec![f1, f2], consumers: vec![w1], required_ips: 8.0, allowed: no_bots },
            ItemFlowDemand { name: "wall_to_mil".into(), item: "stone-wall".into(), producers: vec![w1], consumers: vec![mil], required_ips: 4.0, allowed: no_bots },
            ItemFlowDemand { name: "gren_to_mil".into(), item: "grenade".into(), producers: vec![g1], consumers: vec![mil], required_ips: 2.0, allowed: no_bots },
            ItemFlowDemand { name: "ammo_to_mil".into(), item: "piercing-rounds-magazine".into(), producers: vec![pm], consumers: vec![mil], required_ips: 2.0, allowed: no_bots },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 07: High-volume copper cable + iron gear flow where naive 100% bots hits the 2.0 MW
/// roboport charging wall! Hybrid DI/belts for bulk items + bots for low-volume items wins.
fn s07_high_flow_charging_trap<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(58, 58);
    // 6 cable assemblers paired near 4 green circuit assemblers on the west side,
    // plus distant processing units on the east side.
    let mut cables = Vec::new();
    let mut ecs = Vec::new();
    for i in 0..4 {
        let y = 6 + i * 11;
        cables.push(add_machine(&mut l, protos, recipes, "assembling-machine-3", 6, y, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]));
        ecs.push(add_machine(&mut l, protos, recipes, "assembling-machine-3", 10, y, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]));
    }
    let pu1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 48, 12, NORTH, Some("processing-unit"), Some("productivity-module-2"), &[]);
    let pu2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 48, 36, NORTH, Some("processing-unit"), Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "07_high_flow_charging_trap".into(),
        description: "High-volume cable (120/s) + green circuit (60/s) flow where naive 100% bots saturates the 2.0 MW roboport charging cap".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "cable_bulk".into(), item: "copper-cable".into(), producers: cables, consumers: ecs.clone(), required_ips: 100.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ec_to_pu".into(), item: "electronic-circuit".into(), producers: ecs, consumers: vec![pu1, pu2], required_ips: 50.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 08: 80x80 irregular layout with machines hugging all 4 corners and edges.
/// Every corner machine must be powered by strictly internal substations forming 1 connected island!
fn s08_internal_power_gauntlet<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(80, 80);
    // Corner-hugging machines right at (0,0), (77,0), (0,77), (77,77) and center.
    let nw = add_machine(&mut l, protos, recipes, "assembling-machine-3", 0, 0, NORTH, Some("iron-stick"), Some("productivity-module-2"), &[]);
    let ne = add_machine(&mut l, protos, recipes, "assembling-machine-3", 77, 0, NORTH, Some("rail"), Some("speed-module-2"), &[]);
    let sw = add_machine(&mut l, protos, recipes, "electric-furnace", 0, 77, NORTH, Some("stone-brick"), Some("productivity-module-2"), &[]);
    let se = add_machine(&mut l, protos, recipes, "assembling-machine-3", 77, 77, NORTH, Some("electric-furnace"), Some("speed-module-2"), &[]);
    let mid = add_machine(&mut l, protos, recipes, "assembling-machine-3", 38, 38, NORTH, Some("production-science-pack"), Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "08_internal_power_gauntlet".into(),
        description: "80x80 corner-hugging machines requiring connected internal-only substation coverage + long-range routing".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "stick_to_rail".into(), item: "iron-stick".into(), producers: vec![nw], consumers: vec![ne], required_ips: 4.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "brick_to_ef".into(), item: "stone-brick".into(), producers: vec![sw], consumers: vec![se], required_ips: 4.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "rail_to_purple".into(), item: "rail".into(), producers: vec![ne], consumers: vec![mid], required_ips: 6.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ef_to_purple".into(), item: "electric-furnace".into(), producers: vec![se], consumers: vec![mid], required_ips: 1.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 09: Cramped 46x42 multi-fluid chemical + assembler block with 5 simultaneous fluids
/// (water, heavy-oil, petroleum, sulfuric-acid, lubricant) + solid links. Zero fluid mixing!
fn s09_multi_fluid_5way<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(46, 42);
    let r1 = add_machine(&mut l, protos, recipes, "oil-refinery", 5, 5, NORTH, Some("advanced-oil-processing"), Some("productivity-module-2"), &[
        (0, FLUID_WATER), (1, FLUID_CRUDE_OIL), (2, FLUID_HEAVY_OIL), (3, FLUID_LIGHT_OIL), (4, FLUID_PETROLEUM),
    ]);
    let sul = add_machine(&mut l, protos, recipes, "chemical-plant", 16, 6, NORTH, Some("sulfur"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_PETROLEUM)]);
    let acid = add_machine(&mut l, protos, recipes, "chemical-plant", 26, 6, EAST, Some("sulfuric-acid"), Some("productivity-module-2"), &[(0, FLUID_WATER), (2, FLUID_SULFURIC_ACID)]);
    let bat = add_machine(&mut l, protos, recipes, "chemical-plant", 36, 14, SOUTH, Some("battery"), Some("productivity-module-2"), &[(0, FLUID_SULFURIC_ACID)]);
    let pu = add_machine(&mut l, protos, recipes, "assembling-machine-3", 28, 24, WEST, Some("processing-unit"), Some("productivity-module-2"), &[(0, FLUID_SULFURIC_ACID)]);
    let lube = add_machine(&mut l, protos, recipes, "chemical-plant", 8, 22, EAST, Some("lubricant"), Some("productivity-module-2"), &[(0, FLUID_HEAVY_OIL), (2, FLUID_LUBRICANT)]);
    let eeng = add_machine(&mut l, protos, recipes, "assembling-machine-3", 18, 30, SOUTH, Some("electric-engine-unit"), Some("productivity-module-2"), &[(0, FLUID_LUBRICANT)]);

    RoutingProblem {
        scenario_id: "09_multi_fluid_5way".into(),
        description: "Cramped 46x42 5-fluid block (water, crude, heavy, petrol, acid, lube) + solid sulfur/battery links".into(),
        base_layout: l,
        fluid_demands: vec![
            FluidNetDemand { name: "water".into(), fluid_id: FLUID_WATER, endpoints: vec![(r1, 0), (sul, 0), (acid, 0)], requires_boundary_port: true },
            FluidNetDemand { name: "crude".into(), fluid_id: FLUID_CRUDE_OIL, endpoints: vec![(r1, 1)], requires_boundary_port: true },
            FluidNetDemand { name: "heavy".into(), fluid_id: FLUID_HEAVY_OIL, endpoints: vec![(r1, 2), (lube, 0)], requires_boundary_port: false },
            FluidNetDemand { name: "petrol".into(), fluid_id: FLUID_PETROLEUM, endpoints: vec![(r1, 4), (sul, 1)], requires_boundary_port: false },
            FluidNetDemand { name: "acid".into(), fluid_id: FLUID_SULFURIC_ACID, endpoints: vec![(acid, 2), (bat, 0), (pu, 0)], requires_boundary_port: false },
            FluidNetDemand { name: "lube".into(), fluid_id: FLUID_LUBRICANT, endpoints: vec![(lube, 2), (eeng, 0)], requires_boundary_port: false },
        ],
        item_demands: vec![
            ItemFlowDemand { name: "sulfur_to_acid".into(), item: "sulfur".into(), producers: vec![sul], consumers: vec![acid], required_ips: 3.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 10: Sparse 96x96 long-haul layout with 4 distant clusters (belt trunks vs robot power).
fn s10_sparse_long_haul<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let mut l = Layout::new(96, 96);
    let c1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 8, 8, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let c2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 14, 8, NORTH, Some("copper-cable"), Some("productivity-module-2"), &[]);
    let ec1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 80, 10, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let ec2 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 80, 18, NORTH, Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let g1 = add_machine(&mut l, protos, recipes, "assembling-machine-3", 10, 82, NORTH, Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let sci = add_machine(&mut l, protos, recipes, "assembling-machine-3", 82, 82, NORTH, Some("automation-science-pack"), Some("productivity-module-2"), &[]);
    let lab = add_machine(&mut l, protos, recipes, "lab", 46, 46, NORTH, None, Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "10_sparse_long_haul".into(),
        description: "96x96 sparse layout with ~70-tile hops testing belt-vs-bot efficiency & connected internal power".into(),
        base_layout: l,
        fluid_demands: vec![],
        item_demands: vec![
            ItemFlowDemand { name: "cable_long".into(), item: "copper-cable".into(), producers: vec![c1, c2], consumers: vec![ec1, ec2], required_ips: 35.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "gear_long".into(), item: "iron-gear-wheel".into(), producers: vec![g1], consumers: vec![sci], required_ips: 12.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "pack_to_lab".into(), item: "automation-science-pack".into(), producers: vec![sci], consumers: vec![lab], required_ips: 3.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 11: Medium 74x74 free-form mini-science factory (~35 machines, irregular randomized placement,
/// oil + cracking + 6 science packs + labs).
fn s11_full_6pack_medium<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let w = 74i32;
    let h = 74i32;
    let mut l = Layout::new(w, h);
    let mut rng = StdRng::seed_from_u64(110011);
    let mut occ = vec![false; (w * h) as usize];

    let mut try_place = |l: &mut Layout, proto: &str, fw: i32, fh: i32, dir_opt: Option<u8>, rec: Option<&str>, md: Option<&str>, fluids: &[(usize, FluidId)]| -> EntityId {
        let dirs = [NORTH, EAST, SOUTH, WEST];
        let dir = dir_opt.unwrap_or_else(|| dirs[rng.gen_range(0..4)]);
        for _ in 0..2000 {
            let x = rng.gen_range(4..(w - fw - 4));
            let y = rng.gen_range(4..(h - fh - 4));
            // Leave 3-tile breathing buffer around seed machines so free-form routing is guaranteed feasible.
            let mut ok = true;
            for dy in -3..(fh + 3) {
                for dx in -3..(fw + 3) {
                    let nx = x + dx;
                    let ny = y + dy;
                    if nx >= 0 && ny >= 0 && nx < w && ny < h && occ[(ny * w + nx) as usize] {
                        ok = false;
                        break;
                    }
                }
                if !ok { break; }
            }
            if ok {
                for dy in 0..fh {
                    for dx in 0..fw {
                        occ[((y + dy) * w + (x + dx)) as usize] = true;
                    }
                }
                return add_machine(l, protos, recipes, proto, x, y, dir, rec, md, fluids);
            }
        }
        panic!("could not place {proto} in s11");
    };

    let r1 = try_place(&mut l, "oil-refinery", 5, 5, None, Some("advanced-oil-processing"), Some("productivity-module-2"), &[
        (0, FLUID_WATER), (1, FLUID_CRUDE_OIL), (2, FLUID_HEAVY_OIL), (3, FLUID_LIGHT_OIL), (4, FLUID_PETROLEUM),
    ]);
    let hc = try_place(&mut l, "chemical-plant", 3, 3, None, Some("heavy-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_HEAVY_OIL), (2, FLUID_LIGHT_OIL)]);
    let lc = try_place(&mut l, "chemical-plant", 3, 3, None, Some("light-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)]);
    let pla = try_place(&mut l, "chemical-plant", 3, 3, None, Some("plastic-bar"), Some("productivity-module-2"), &[(0, FLUID_PETROLEUM)]);
    let sul = try_place(&mut l, "chemical-plant", 3, 3, None, Some("sulfur"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_PETROLEUM)]);
    let lube = try_place(&mut l, "chemical-plant", 3, 3, None, Some("lubricant"), Some("productivity-module-2"), &[(0, FLUID_HEAVY_OIL), (2, FLUID_LUBRICANT)]);

    let gear = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("iron-gear-wheel"), Some("productivity-module-2"), &[]);
    let cable = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("copper-cable"), Some("productivity-module-2"), &[]);
    let ec = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("electronic-circuit"), Some("productivity-module-2"), &[]);
    let ac = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("advanced-circuit"), Some("productivity-module-2"), &[]);
    let belt = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("transport-belt"), Some("speed-module-2"), &[]);
    let ins = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("inserter"), Some("speed-module-2"), &[]);
    let eng = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("engine-unit"), Some("productivity-module-2"), &[]);
    let eeng = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("electric-engine-unit"), Some("productivity-module-2"), &[(0, FLUID_LUBRICANT)]);

    let p_red = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("automation-science-pack"), Some("productivity-module-2"), &[]);
    let p_grn = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("logistic-science-pack"), Some("productivity-module-2"), &[]);
    let p_blu = try_place(&mut l, "assembling-machine-3", 3, 3, Some(NORTH), Some("chemical-science-pack"), Some("productivity-module-2"), &[]);
    let lab1 = try_place(&mut l, "lab", 3, 3, Some(NORTH), None, Some("productivity-module-2"), &[]);
    let lab2 = try_place(&mut l, "lab", 3, 3, Some(NORTH), None, Some("productivity-module-2"), &[]);

    RoutingProblem {
        scenario_id: "11_full_6pack_medium".into(),
        description: "74x74 randomized free-form mini-science factory with rotated oil/chem + solid chains + labs".into(),
        base_layout: l,
        fluid_demands: vec![
            FluidNetDemand { name: "water".into(), fluid_id: FLUID_WATER, endpoints: vec![(r1, 0), (hc, 0), (lc, 0), (sul, 0)], requires_boundary_port: true },
            FluidNetDemand { name: "crude".into(), fluid_id: FLUID_CRUDE_OIL, endpoints: vec![(r1, 1)], requires_boundary_port: true },
            FluidNetDemand { name: "heavy".into(), fluid_id: FLUID_HEAVY_OIL, endpoints: vec![(r1, 2), (hc, 1), (lube, 0)], requires_boundary_port: false },
            FluidNetDemand { name: "light".into(), fluid_id: FLUID_LIGHT_OIL, endpoints: vec![(r1, 3), (hc, 2), (lc, 1)], requires_boundary_port: false },
            FluidNetDemand { name: "petrol".into(), fluid_id: FLUID_PETROLEUM, endpoints: vec![(r1, 4), (lc, 2), (pla, 0), (sul, 1)], requires_boundary_port: false },
            FluidNetDemand { name: "lube".into(), fluid_id: FLUID_LUBRICANT, endpoints: vec![(lube, 2), (eeng, 0)], requires_boundary_port: false },
        ],
        item_demands: vec![
            ItemFlowDemand { name: "cable_ec".into(), item: "copper-cable".into(), producers: vec![cable], consumers: vec![ec], required_ips: 12.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ec_ac".into(), item: "electronic-circuit".into(), producers: vec![ec], consumers: vec![ac, ins, eeng], required_ips: 8.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "pla_ac".into(), item: "plastic-bar".into(), producers: vec![pla], consumers: vec![ac], required_ips: 4.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "gear_all".into(), item: "iron-gear-wheel".into(), producers: vec![gear], consumers: vec![p_red, belt, ins, eng], required_ips: 10.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "belt_grn".into(), item: "transport-belt".into(), producers: vec![belt], consumers: vec![p_grn], required_ips: 3.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ins_grn".into(), item: "inserter".into(), producers: vec![ins], consumers: vec![p_grn], required_ips: 3.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "blu_in".into(), item: "advanced-circuit".into(), producers: vec![ac], consumers: vec![p_blu], required_ips: 3.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "eng_blu".into(), item: "engine-unit".into(), producers: vec![eng], consumers: vec![p_blu, eeng], required_ips: 2.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "sul_blu".into(), item: "sulfur".into(), producers: vec![sul], consumers: vec![p_blu], required_ips: 1.5, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "packs_to_labs".into(), item: "automation-science-pack".into(), producers: vec![p_red, p_grn, p_blu], consumers: vec![lab1, lab2], required_ips: 6.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}

/// 12: Large 100x100 free-form unrouted ~150 SPM cloud (~70 production machines + beacons,
/// multi-fluid oil + acid + lube + high-throughput science flows). Full speed & scalability test.
fn s12_full_150spm_cloud<'a>(
    catalog: &'a Catalog,
    protos: &'a ProtoTable,
    recipes: &'a RecipeIndex,
) -> RoutingProblem<'a> {
    let w = 100i32;
    let h = 100i32;
    let mut l = Layout::new(w, h);
    let mut rng = StdRng::seed_from_u64(150150);
    let mut occ = vec![false; (w * h) as usize];

    let mut try_place = |l: &mut Layout, proto: &str, fw: i32, fh: i32, dir_opt: Option<u8>, rec: Option<&str>, md: Option<&str>, fluids: &[(usize, FluidId)], pad: i32| -> EntityId {
        let dirs = [NORTH, EAST, SOUTH, WEST];
        let dir = dir_opt.unwrap_or_else(|| dirs[rng.gen_range(0..4)]);
        for _ in 0..4000 {
            let x = rng.gen_range(3..(w - fw - 3));
            let y = rng.gen_range(3..(h - fh - 3));
            let mut ok = true;
            for dy in -pad..(fh + pad) {
                for dx in -pad..(fw + pad) {
                    let nx = x + dx;
                    let ny = y + dy;
                    if nx >= 0 && ny >= 0 && nx < w && ny < h && occ[(ny * w + nx) as usize] {
                        ok = false;
                        break;
                    }
                }
                if !ok { break; }
            }
            if ok {
                for dy in 0..fh {
                    for dx in 0..fw {
                        occ[((y + dy) * w + (x + dx)) as usize] = true;
                    }
                }
                return add_machine(l, protos, recipes, proto, x, y, dir, rec, md, fluids);
            }
        }
        panic!("could not place {proto} in s12");
    };

    let mut refs = Vec::new();
    for _ in 0..3 {
        refs.push(try_place(&mut l, "oil-refinery", 5, 5, None, Some("advanced-oil-processing"), Some("productivity-module-2"), &[
            (0, FLUID_WATER), (1, FLUID_CRUDE_OIL), (2, FLUID_HEAVY_OIL), (3, FLUID_LIGHT_OIL), (4, FLUID_PETROLEUM),
        ], 3));
    }
    let hc1 = try_place(&mut l, "chemical-plant", 3, 3, None, Some("heavy-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_HEAVY_OIL), (2, FLUID_LIGHT_OIL)], 3);
    let lc1 = try_place(&mut l, "chemical-plant", 3, 3, None, Some("light-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)], 3);
    let lc2 = try_place(&mut l, "chemical-plant", 3, 3, None, Some("light-oil-cracking"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_LIGHT_OIL), (2, FLUID_PETROLEUM)], 3);
    let pla1 = try_place(&mut l, "chemical-plant", 3, 3, None, Some("plastic-bar"), Some("productivity-module-2"), &[(0, FLUID_PETROLEUM)], 3);
    let pla2 = try_place(&mut l, "chemical-plant", 3, 3, None, Some("plastic-bar"), Some("productivity-module-2"), &[(0, FLUID_PETROLEUM)], 3);
    let sul = try_place(&mut l, "chemical-plant", 3, 3, None, Some("sulfur"), Some("productivity-module-2"), &[(0, FLUID_WATER), (1, FLUID_PETROLEUM)], 3);
    let acid = try_place(&mut l, "chemical-plant", 3, 3, None, Some("sulfuric-acid"), Some("productivity-module-2"), &[(0, FLUID_WATER), (2, FLUID_SULFURIC_ACID)], 3);
    let lube = try_place(&mut l, "chemical-plant", 3, 3, None, Some("lubricant"), Some("productivity-module-2"), &[(0, FLUID_HEAVY_OIL), (2, FLUID_LUBRICANT)], 3);

    // Beacons sprinkled freely.
    for _ in 0..12 {
        let _ = try_place(&mut l, "beacon", 3, 3, Some(NORTH), None, Some("speed-module-2"), &[], 2);
    }

    let mut place_many = |l: &mut Layout, n: usize, proto: &str, rec: Option<&str>, md: &str, fl: &[(usize, FluidId)]| -> Vec<EntityId> {
        (0..n).map(|_| try_place(l, proto, 3, 3, Some(NORTH), rec, Some(md), fl, 2)).collect()
    };

    let cables = place_many(&mut l, 6, "assembling-machine-3", Some("copper-cable"), "productivity-module-2", &[]);
    let ecs = place_many(&mut l, 5, "assembling-machine-3", Some("electronic-circuit"), "productivity-module-2", &[]);
    let acs = place_many(&mut l, 4, "assembling-machine-3", Some("advanced-circuit"), "productivity-module-2", &[]);
    let pus = place_many(&mut l, 3, "assembling-machine-3", Some("processing-unit"), "productivity-module-2", &[(0, FLUID_SULFURIC_ACID)]);
    let gears = place_many(&mut l, 4, "assembling-machine-3", Some("iron-gear-wheel"), "productivity-module-2", &[]);
    let lds = place_many(&mut l, 3, "assembling-machine-3", Some("low-density-structure"), "productivity-module-2", &[]);
    let eengs = place_many(&mut l, 2, "assembling-machine-3", Some("electric-engine-unit"), "productivity-module-2", &[(0, FLUID_LUBRICANT)]);
    let packs = place_many(&mut l, 6, "assembling-machine-3", Some("utility-science-pack"), "productivity-module-2", &[]);
    let labs = place_many(&mut l, 8, "lab", None, "productivity-module-2", &[]);

    let mut water_eps = vec![(hc1, 0), (lc1, 0), (lc2, 0), (sul, 0), (acid, 0)];
    let mut crude_eps = Vec::new();
    let mut heavy_eps = vec![(hc1, 1), (lube, 0)];
    let mut light_eps = vec![(hc1, 2), (lc1, 1), (lc2, 1)];
    let mut petrol_eps = vec![(lc1, 2), (lc2, 2), (pla1, 0), (pla2, 0), (sul, 1)];
    for &r in &refs {
        water_eps.push((r, 0));
        crude_eps.push((r, 1));
        heavy_eps.push((r, 2));
        light_eps.push((r, 3));
        petrol_eps.push((r, 4));
    }
    let mut acid_eps = vec![(acid, 2)];
    for &p in &pus { acid_eps.push((p, 0)); }
    let mut lube_eps = vec![(lube, 2)];
    for &e in &eengs { lube_eps.push((e, 0)); }

    RoutingProblem {
        scenario_id: "12_full_150spm_cloud".into(),
        description: "100x100 free-form 150-SPM stress cloud (64 machines+beacons, 7 unmixed fluids, high-volume hybrid item flows)".into(),
        base_layout: l,
        fluid_demands: vec![
            FluidNetDemand { name: "water".into(), fluid_id: FLUID_WATER, endpoints: water_eps, requires_boundary_port: true },
            FluidNetDemand { name: "crude".into(), fluid_id: FLUID_CRUDE_OIL, endpoints: crude_eps, requires_boundary_port: true },
            FluidNetDemand { name: "heavy".into(), fluid_id: FLUID_HEAVY_OIL, endpoints: heavy_eps, requires_boundary_port: false },
            FluidNetDemand { name: "light".into(), fluid_id: FLUID_LIGHT_OIL, endpoints: light_eps, requires_boundary_port: false },
            FluidNetDemand { name: "petrol".into(), fluid_id: FLUID_PETROLEUM, endpoints: petrol_eps, requires_boundary_port: false },
            FluidNetDemand { name: "acid".into(), fluid_id: FLUID_SULFURIC_ACID, endpoints: acid_eps, requires_boundary_port: false },
            FluidNetDemand { name: "lube".into(), fluid_id: FLUID_LUBRICANT, endpoints: lube_eps, requires_boundary_port: false },
        ],
        item_demands: vec![
            ItemFlowDemand { name: "cable_to_ec".into(), item: "copper-cable".into(), producers: cables.clone(), consumers: ecs.clone(), required_ips: 80.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "cable_to_ac".into(), item: "copper-cable".into(), producers: cables, consumers: acs.clone(), required_ips: 25.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ec_to_ac_pu".into(), item: "electronic-circuit".into(), producers: ecs, consumers: [acs.clone(), pus.clone()].concat(), required_ips: 55.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "pla_to_ac_lds".into(), item: "plastic-bar".into(), producers: vec![pla1, pla2], consumers: [acs.clone(), lds.clone()].concat(), required_ips: 20.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "ac_to_pu".into(), item: "advanced-circuit".into(), producers: acs, consumers: pus.clone(), required_ips: 12.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "sulfur_to_acid".into(), item: "sulfur".into(), producers: vec![sul], consumers: vec![acid], required_ips: 6.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "gear_to_packs".into(), item: "iron-gear-wheel".into(), producers: gears, consumers: packs.clone(), required_ips: 15.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "pu_lds_to_packs".into(), item: "processing-unit".into(), producers: [pus, lds].concat(), consumers: packs.clone(), required_ips: 12.0, allowed: AllowedModes::default() },
            ItemFlowDemand { name: "packs_to_labs".into(), item: "utility-science-pack".into(), producers: packs, consumers: labs, required_ips: 18.0, allowed: AllowedModes::default() },
        ],
        require_internal_power: true,
        require_roboport_gap: true,
        catalog,
        protos,
        recipes,
    }
}
