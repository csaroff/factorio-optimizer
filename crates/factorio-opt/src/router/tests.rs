//! Regression tests for `verify_factory_routes` (strict conserved physical verifier).

use std::path::PathBuf;

use factorio_data::Catalog;
use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
use factorio_layout::geometry::{EAST, NORTH, SOUTH, WEST};
use factorio_layout::layout::EntityId;
use factorio_layout::{EntitySpec, Layout, ProtoTable};

use super::{
    verify_factory_routes, AllowedModes, ItemFlowDemand, RoutingProblem, UNDERGROUND_OUTPUT_TAG,
};

struct TestEnv {
    catalog: Catalog,
    protos: ProtoTable,
    recipes: RecipeIndex,
}

impl TestEnv {
    fn load() -> Self {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p.pop();
        p.push("data/catalog.json");
        let catalog = Catalog::load(&p).expect("load data/catalog.json");
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        Self {
            catalog,
            protos,
            recipes,
        }
    }

    fn place(&self, layout: &mut Layout, name: &str, x: i32, y: i32, dir: u8) -> EntityId {
        let pid = self
            .protos
            .id(name)
            .unwrap_or_else(|| panic!("unknown proto {name}"));
        layout
            .insert(&self.protos, EntitySpec::new(pid, x, y, dir))
            .unwrap_or_else(|e| panic!("insert {name} at ({x},{y}): {e}"))
    }

    fn place_tagged(
        &self,
        layout: &mut Layout,
        name: &str,
        x: i32,
        y: i32,
        dir: u8,
        tag: u32,
    ) -> EntityId {
        let pid = self
            .protos
            .id(name)
            .unwrap_or_else(|| panic!("unknown proto {name}"));
        let mut spec = EntitySpec::new(pid, x, y, dir);
        spec.tag = tag;
        layout
            .insert(&self.protos, spec)
            .unwrap_or_else(|e| panic!("insert {name} at ({x},{y}): {e}"))
    }

    fn place_substation(&self, layout: &mut Layout, x: i32, y: i32) -> EntityId {
        self.place(layout, "substation", x, y, NORTH)
    }

    fn problem<'a>(
        &'a self,
        id: &str,
        layout: &Layout,
        demands: Vec<ItemFlowDemand>,
    ) -> RoutingProblem<'a> {
        RoutingProblem {
            scenario_id: id.to_string(),
            description: String::new(),
            base_layout: layout.clone(),
            fluid_demands: Vec::new(),
            item_demands: demands,
            require_internal_power: true,
            require_roboport_gap: false,
            catalog: &self.catalog,
            protos: &self.protos,
            recipes: &self.recipes,
        }
    }
}

/// Bug #01: Boundary belts, empty steel chests, and unfed passive providers must NOT
/// materialize imported items in strict mode.
#[test]
fn strict_rejects_magic_external_sources() {
    let env = TestEnv::load();

    // Case 1: Boundary inward belt + bulk inserter into a lab (no train wagon).
    let mut l1 = Layout::new(16, 16);
    env.place_substation(&mut l1, 6, 6);
    env.place(&mut l1, "transport-belt", 0, 4, EAST);
    env.place(&mut l1, "transport-belt", 1, 4, EAST);
    // Inserter at (2,4) facing WEST picks from (1,4) and drops into lab at (3,4).
    env.place(&mut l1, "bulk-inserter", 2, 4, WEST);
    let lab1 = env.place(&mut l1, "lab", 3, 3, NORTH);

    let p1 = env.problem(
        "magic_boundary_belt",
        &l1,
        vec![ItemFlowDemand {
            name: "space_pack".into(),
            item: "space-science-pack".into(),
            producers: vec![],
            consumers: vec![lab1],
            required_ips: 1.0,
            allowed: AllowedModes::default(),
        }],
    );
    let g1 = verify_factory_routes(&p1, &l1, 0.0);
    assert!(g1.geometry_valid, "violations: {:?}", g1.violations);
    assert_eq!(g1.item_delivered_ips, 0.0, "boundary belt must deliver 0");
    assert_eq!(g1.min_demand_fraction, 0.0);

    // Case 2: Empty interior steel chest -> bulk inserter -> belt -> bulk inserter -> lab.
    let mut l2 = Layout::new(16, 16);
    env.place_substation(&mut l2, 6, 8);
    env.place(&mut l2, "steel-chest", 2, 4, NORTH);
    env.place(&mut l2, "bulk-inserter", 3, 4, WEST); // picks (2,4), drops (4,4)
    env.place(&mut l2, "transport-belt", 4, 4, EAST);
    env.place(&mut l2, "bulk-inserter", 5, 4, WEST); // picks (4,4), drops (6,4)
    let lab2 = env.place(&mut l2, "lab", 6, 3, NORTH);

    let p2 = env.problem(
        "magic_steel_chest",
        &l2,
        vec![ItemFlowDemand {
            name: "space_pack".into(),
            item: "space-science-pack".into(),
            producers: vec![],
            consumers: vec![lab2],
            required_ips: 1.0,
            allowed: AllowedModes::default(),
        }],
    );
    let g2 = verify_factory_routes(&p2, &l2, 0.0);
    assert_eq!(g2.item_delivered_ips, 0.0, "empty steel chest must deliver 0");

    // Case 3: Unfed passive provider in roboport range + requester with valid filter + robots.
    let mut l3 = Layout::new(60, 60);
    env.place_substation(&mut l3, 25, 25);
    let rp = env.place(&mut l3, "roboport", 20, 20, NORTH);
    l3.logistics_mut(rp).robots = 100;
    env.place(&mut l3, "passive-provider-chest", 28, 22, NORTH);
    let req = env.place(&mut l3, "requester-chest", 30, 22, NORTH);
    l3.logistics_mut(req)
        .requests
        .push(("space-science-pack".into(), 100));
    env.place(&mut l3, "bulk-inserter", 31, 22, WEST); // picks (30,22), drops (32,22)
    let lab3 = env.place(&mut l3, "lab", 32, 21, NORTH);

    let p3 = env.problem(
        "magic_unfed_provider",
        &l3,
        vec![ItemFlowDemand {
            name: "space_pack".into(),
            item: "space-science-pack".into(),
            producers: vec![],
            consumers: vec![lab3],
            required_ips: 1.0,
            allowed: AllowedModes::default(),
        }],
    );
    let g3 = verify_factory_routes(&p3, &l3, 0.0);
    assert_eq!(
        g3.item_delivered_ips, 0.0,
        "unfed passive provider must deliver 0"
    );
}

/// Bug #01 & #20: Real eastbound cargo-wagon on rails -> filtered bulk arm -> passive provider
/// -> bots -> filtered requester -> lab delivers 100% regardless of rail/wagon insertion order.
/// Unfiltered or wrong-filter wagon arm, or missing wagon cargo, delivers 0.
#[test]
fn strict_wagon_unload_requires_cargo_and_filtered_arm_order_independent() {
    let env = TestEnv::load();

    for wagon_first in [false, true] {
        let mut l = Layout::new(60, 60);
        // Stop center (X=31, Y=23) -> rail centers (even, 20) from 10..=32.
        // Wagon center (X-10=21, Y-3=20) -> 6x2 EAST footprint at x=18..24, y=19..21.
        env.place_substation(&mut l, 20, 26);
        env.place_substation(&mut l, 30, 26);
        let rp = env.place(&mut l, "roboport", 24, 28, NORTH);
        l.logistics_mut(rp).robots = 100;

        let place_rails = |layout: &mut Layout| {
            for rx in (10..=32).step_by(2) {
                env.place(layout, "straight-rail", rx, 20, EAST);
            }
        };
        let wagon = if wagon_first {
            let w = env.place(&mut l, "cargo-wagon", 18, 20, EAST);
            place_rails(&mut l);
            w
        } else {
            place_rails(&mut l);
            env.place(&mut l, "cargo-wagon", 18, 20, EAST)
        };
        l.logistics_mut(wagon)
            .cargo
            .push(("space-science-pack".into(), 100));

        // Filtered bulk arm at (19, 22) facing NORTH: picks (19, 21) [wagon], drops (19, 23) [prov].
        let arm = env.place(&mut l, "bulk-inserter", 19, 22, NORTH);
        l.logistics_mut(arm)
            .filters
            .push("space-science-pack".into());
        env.place(&mut l, "passive-provider-chest", 19, 23, NORTH);

        // Requester -> bulk arm -> lab (clear of rails at y=20..22).
        let req = env.place(&mut l, "requester-chest", 30, 24, NORTH);
        l.logistics_mut(req)
            .requests
            .push(("space-science-pack".into(), 100));
        env.place(&mut l, "bulk-inserter", 31, 24, WEST);
        let lab = env.place(&mut l, "lab", 32, 23, NORTH);

        let prob = env.problem(
            "compliant_wagon",
            &l,
            vec![ItemFlowDemand {
                name: "space_pack".into(),
                item: "space-science-pack".into(),
                producers: vec![],
                consumers: vec![lab],
                required_ips: 10.0,
                allowed: AllowedModes::default(),
            }],
        );
        let g = verify_factory_routes(&prob, &l, 0.0);
        assert!(g.geometry_valid, "violations: {:?}", g.violations);
        assert!(
            (g.item_delivered_ips - 10.0).abs() < 1e-6,
            "wagon_first={wagon_first}: expected 10.0, got {}",
            g.item_delivered_ips
        );
        assert!((g.min_demand_fraction - 1.0).abs() < 1e-6);

        // Removing the inserter filter must drop delivery to 0.
        let mut l_unfiltered = l.clone();
        l_unfiltered.logistics_mut(arm).filters.clear();
        let g_unf = verify_factory_routes(&prob, &l_unfiltered, 0.0);
        assert_eq!(g_unf.item_delivered_ips, 0.0, "unfiltered wagon arm must deliver 0");

        // Removing the wagon cargo must drop delivery to 0.
        let mut l_empty = l.clone();
        l_empty.logistics_mut(wagon).cargo.clear();
        let g_emp = verify_factory_routes(&prob, &l_empty, 0.0);
        assert_eq!(g_emp.item_delivered_ips, 0.0, "empty wagon must deliver 0");
    }
}

/// Bug #05 & #23: Bots require nonzero robots in roboports, matching requester filters,
/// no buffer->requester shortcuts, and obey fleet throughput caps.
#[test]
fn strict_bots_require_fleet_and_requests_and_no_buffer_bypass() {
    let env = TestEnv::load();
    let mut l = Layout::new(60, 60);
    env.place_substation(&mut l, 20, 20);
    env.place_substation(&mut l, 32, 20);
    let rp = env.place(&mut l, "roboport", 24, 24, NORTH);

    // Producer machine -> bulk arm -> passive provider.
    let prod = env.place(&mut l, "assembling-machine-3", 14, 19, NORTH);
    env.place(&mut l, "bulk-inserter", 17, 20, WEST); // picks (16,20) [prod], drops (18,20)
    env.place(&mut l, "passive-provider-chest", 18, 20, NORTH);

    // Requester -> bulk arm -> consumer machine.
    let req = env.place(&mut l, "requester-chest", 34, 20, NORTH);
    env.place(&mut l, "bulk-inserter", 35, 20, WEST); // picks (34,20), drops (36,20)
    let cons = env.place(&mut l, "assembling-machine-3", 36, 19, NORTH);

    let prob = env.problem(
        "bot_checks",
        &l,
        vec![ItemFlowDemand {
            name: "iron_gear".into(),
            item: "iron-gear-wheel".into(),
            producers: vec![prod],
            consumers: vec![cons],
            required_ips: 10.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: false,
                bots: true,
            },
        }],
    );

    // 1. Zero robots + no request => 0.
    let g0 = verify_factory_routes(&prob, &l, 0.0);
    assert_eq!(g0.bot_ips, 0.0);

    // 2. Robots present, but requester has no filter => 0.
    let mut l_noreq = l.clone();
    l_noreq.logistics_mut(rp).robots = 100;
    let g1 = verify_factory_routes(&prob, &l_noreq, 0.0);
    assert_eq!(g1.bot_ips, 0.0, "requester without filter must deliver 0");

    // 3. Requester has filter, but 0 robots => 0.
    let mut l_nobots = l.clone();
    l_nobots
        .logistics_mut(req)
        .requests
        .push(("iron-gear-wheel".into(), 100));
    let g2 = verify_factory_routes(&prob, &l_nobots, 0.0);
    assert_eq!(g2.bot_ips, 0.0, "zero robots must deliver 0");

    // 4. Only 1 robot over 16 tiles => fleet caps delivery well below 10.0 ips.
    let mut l_onebot = l_nobots.clone();
    l_onebot.logistics_mut(rp).robots = 1;
    let g3 = verify_factory_routes(&prob, &l_onebot, 0.0);
    assert!(g3.bot_ips > 0.0 && g3.bot_ips < 5.0, "1 robot got {}", g3.bot_ips);
    assert!(g3.min_demand_fraction < 0.5);

    // 5. Plenty of robots + filter => full 10.0 ips.
    let mut l_ok = l_nobots.clone();
    l_ok.logistics_mut(rp).robots = 100;
    let g4 = verify_factory_routes(&prob, &l_ok, 0.0);
    assert!((g4.bot_ips - 10.0).abs() < 1e-6, "got {}", g4.bot_ips);
    assert!((g4.min_demand_fraction - 1.0).abs() < 1e-6);
}

/// Bug #02: One unsatisfied small demand alongside a large satisfied demand must yield
/// `min_demand_fraction == 0.0` and identify the bottleneck demand.
#[test]
fn strict_reports_min_demand_fraction_and_bottleneck() {
    let env = TestEnv::load();
    let mut l = Layout::new(20, 20);
    env.place_substation(&mut l, 8, 8);
    let p1 = env.place(&mut l, "assembling-machine-3", 2, 4, NORTH);
    env.place(&mut l, "bulk-inserter", 5, 5, WEST); // DI: picks (4,5)[p1], drops (6,5)[c1]
    let c1 = env.place(&mut l, "assembling-machine-3", 6, 4, NORTH);
    let lab = env.place(&mut l, "lab", 12, 4, NORTH); // completely disconnected

    let prob = env.problem(
        "min_fraction",
        &l,
        vec![
            ItemFlowDemand {
                name: "copper_cable".into(),
                item: "copper-cable".into(),
                producers: vec![p1],
                consumers: vec![c1],
                required_ips: 20.0,
                allowed: AllowedModes::default(),
            },
            ItemFlowDemand {
                name: "space_pack".into(),
                item: "space-science-pack".into(),
                producers: vec![],
                consumers: vec![lab],
                required_ips: 0.1,
                allowed: AllowedModes::default(),
            },
        ],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert!(g.item_throughput_pct > 99.0);
    assert_eq!(g.min_demand_fraction, 0.0);
    assert_eq!(g.bottleneck_demand.as_deref(), Some("space_pack"));
}

/// Bug #03 & #17: Single yellow belt bottleneck + two downstream pickups + disconnected
/// producer must NOT duplicate capacity or exceed single-lane drop rate (7.5/s).
#[test]
fn strict_conserves_belt_bottleneck_and_single_lane_drop() {
    let env = TestEnv::load();
    let mut l = Layout::new(24, 16);
    env.place_substation(&mut l, 10, 10);

    // Producer 1 drops onto yellow belt (5,5) going EAST -> right lane (7.5/s max).
    let p1 = env.place(&mut l, "assembling-machine-3", 1, 4, NORTH);
    env.place(&mut l, "bulk-inserter", 4, 5, WEST); // picks (3,5)[p1], drops (5,5) parallel -> lane 1
    for x in 5..=11 {
        env.place(&mut l, "transport-belt", x, 5, EAST);
    }
    // Two downstream consumers picking from the same yellow belt!
    env.place(&mut l, "bulk-inserter", 8, 6, NORTH); // picks (8,5), drops (8,7)
    let c1 = env.place(&mut l, "assembling-machine-3", 7, 7, NORTH);
    env.place(&mut l, "bulk-inserter", 11, 6, NORTH); // picks (11,5), drops (11,7)
    let c2 = env.place(&mut l, "assembling-machine-3", 10, 7, NORTH);

    // Disconnected second producer dropping onto an isolated belt tile!
    let p2 = env.place(&mut l, "assembling-machine-3", 16, 4, NORTH);
    env.place(&mut l, "bulk-inserter", 19, 5, WEST);
    env.place(&mut l, "transport-belt", 20, 5, EAST);

    let prob = env.problem(
        "conserved_neck",
        &l,
        vec![ItemFlowDemand {
            name: "plates".into(),
            item: "iron-plate".into(),
            producers: vec![p1, p2],
            consumers: vec![c1, c2],
            required_ips: 30.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: true,
                bots: false,
            },
        }],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    // p1 drops onto a single lane of a yellow belt -> max 7.5/s (p2 is disconnected!).
    assert!(
        (g.belt_ips - 7.5).abs() < 1e-6,
        "expected exactly 7.5/s through single yellow lane, got {}",
        g.belt_ips
    );
}

/// Bug #18: Head-on belts (East facing West) must transfer 0.0 items/s.
#[test]
fn strict_rejects_head_on_belts() {
    let env = TestEnv::load();
    let mut l = Layout::new(16, 16);
    env.place_substation(&mut l, 7, 7);

    let p1 = env.place(&mut l, "assembling-machine-3", 1, 4, NORTH);
    env.place(&mut l, "bulk-inserter", 4, 5, WEST); // drops (5,5)
    env.place(&mut l, "transport-belt", 5, 5, EAST);
    env.place(&mut l, "transport-belt", 6, 5, WEST); // HEAD-ON!
    env.place(&mut l, "bulk-inserter", 7, 5, WEST); // picks (6,5), drops (8,5)
    let c1 = env.place(&mut l, "assembling-machine-3", 8, 4, NORTH);

    let prob = env.problem(
        "head_on",
        &l,
        vec![ItemFlowDemand {
            name: "head_on_item".into(),
            item: "iron-plate".into(),
            producers: vec![p1],
            consumers: vec![c1],
            required_ips: 5.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: true,
                bots: false,
            },
        }],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert_eq!(g.belt_ips, 0.0, "head-on belts must deliver 0");
}

/// Bug #18: Side-loading into a straight yellow belt with a rear feed shares a single
/// 7.5/s near lane, while opposite-lane dual-item belts carry 7.5/s on each lane (15/s total).
#[test]
fn strict_side_load_and_dual_lane_purity() {
    let env = TestEnv::load();

    // Part A: Two different items dropped onto OPPOSITE lanes of a yellow belt -> both get 7.5/s!
    let mut l = Layout::new(20, 20);
    env.place_substation(&mut l, 9, 9);

    // Main belt (5,8) -> (10,8) going EAST.
    // Lane 0 (left/north) fed from SOUTH (inserter at (5,9) facing SOUTH picks (5,10), drops (5,8)).
    // Lane 1 (right/south) fed from NORTH (inserter at (6,7) facing NORTH picks (6,6), drops (6,8)).
    for x in 5..=10 {
        env.place(&mut l, "transport-belt", x, 8, EAST);
    }
    let p_a = env.place(&mut l, "assembling-machine-3", 4, 10, NORTH);
    env.place(&mut l, "bulk-inserter", 5, 9, SOUTH); // picks (5,10)[p_a], drops (5,8) -> lane 0 (north/left)

    let p_b = env.place(&mut l, "assembling-machine-3", 5, 4, NORTH);
    env.place(&mut l, "bulk-inserter", 6, 7, NORTH); // picks (6,6)[p_b], drops (6,8) -> lane 1 (south/right)

    // Two consumers picking from (9,8) and (10,8).
    env.place(&mut l, "bulk-inserter", 9, 9, NORTH); // picks (9,8), drops (9,10)
    let c_a = env.place(&mut l, "assembling-machine-3", 8, 10, NORTH);

    env.place(&mut l, "bulk-inserter", 10, 7, SOUTH); // picks (10,8), drops (10,6)
    let c_b = env.place(&mut l, "assembling-machine-3", 9, 4, NORTH);

    let prob = env.problem(
        "dual_lane",
        &l,
        vec![
            ItemFlowDemand {
                name: "item_a".into(),
                item: "iron-plate".into(),
                producers: vec![p_a],
                consumers: vec![c_a],
                required_ips: 7.5,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
            ItemFlowDemand {
                name: "item_b".into(),
                item: "copper-plate".into(),
                producers: vec![p_b],
                consumers: vec![c_b],
                required_ips: 7.5,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
        ],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert!(
        (g.belt_ips - 15.0).abs() < 1e-6,
        "opposite lanes should deliver 15.0 total, got {}",
        g.belt_ips
    );
    assert!((g.min_demand_fraction - 1.0).abs() < 1e-6);

    // Part B: Two different items dropped onto the SAME lane -> second item is blocked (no mixed lane)!
    let mut l3 = Layout::new(20, 20);
    env.place_substation(&mut l3, 9, 9);
    for x in 5..=12 {
        env.place(&mut l3, "transport-belt", x, 8, EAST);
    }
    let pa3 = env.place(&mut l3, "assembling-machine-3", 4, 4, NORTH);
    env.place(&mut l3, "bulk-inserter", 5, 7, NORTH); // drops (5,8) lane 1
    let pb3 = env.place(&mut l3, "assembling-machine-3", 7, 4, NORTH);
    env.place(&mut l3, "bulk-inserter", 8, 7, NORTH); // drops (8,8) lane 1

    env.place(&mut l3, "bulk-inserter", 9, 9, NORTH); // drops (9,10)
    let ca3 = env.place(&mut l3, "assembling-machine-3", 7, 10, NORTH);
    env.place(&mut l3, "bulk-inserter", 11, 9, NORTH); // drops (11,10)
    let cb3 = env.place(&mut l3, "assembling-machine-3", 10, 10, NORTH);

    let prob3 = env.problem(
        "same_lane_conflict",
        &l3,
        vec![
            ItemFlowDemand {
                name: "item_a".into(),
                item: "iron-plate".into(),
                producers: vec![pa3],
                consumers: vec![ca3],
                required_ips: 5.0,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
            ItemFlowDemand {
                name: "item_b".into(),
                item: "copper-plate".into(),
                producers: vec![pb3],
                consumers: vec![cb3],
                required_ips: 5.0,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
        ],
    );
    let g3 = verify_factory_routes(&prob3, &l3, 0.0);
    assert!(
        g3.belt_ips <= 7.5 + 1e-6 && g3.min_demand_fraction == 0.0,
        "mixed single lane must block second item: belt_ips={}, min_frac={}",
        g3.belt_ips,
        g3.min_demand_fraction
    );
}

/// Bug #18: Splitter conserves total flow across outputs (1-in 2-out yellow splitter
/// delivers at most 7.5/s on one lane, never 15/s or 30/s) and preserves lanes.
#[test]
fn strict_splitter_conserves_capacity_and_underground_rejects_rear_output() {
    let env = TestEnv::load();
    let mut l = Layout::new(20, 20);
    env.place_substation(&mut l, 9, 9);

    // Producer drops onto yellow belt (5,6) EAST -> enters splitter at (6,6..8) EAST.
    // Wait: EAST-facing splitter is 1 wide x 2 tall (rect x=6..7, y=6..8).
    let p1 = env.place(&mut l, "assembling-machine-3", 1, 5, NORTH);
    env.place(&mut l, "bulk-inserter", 4, 6, WEST); // picks (3,6)[p1], drops (5,6) lane 1
    env.place(&mut l, "transport-belt", 5, 6, EAST);
    env.place(&mut l, "splitter", 6, 6, EAST); // occupies (6,6) and (6,7)
    env.place(&mut l, "transport-belt", 7, 6, EAST);
    env.place(&mut l, "transport-belt", 7, 7, EAST);

    // Consumer 1 picks from top exit (7,6); Consumer 2 picks from bottom exit (7,7).
    env.place(&mut l, "bulk-inserter", 7, 5, SOUTH); // picks (7,6), drops (7,4)
    let c1 = env.place(&mut l, "assembling-machine-3", 6, 2, NORTH);
    env.place(&mut l, "bulk-inserter", 7, 8, NORTH); // picks (7,7), drops (7,9)
    let c2 = env.place(&mut l, "assembling-machine-3", 6, 9, NORTH);

    let prob = env.problem(
        "splitter_conservation",
        &l,
        vec![
            ItemFlowDemand {
                name: "split_top".into(),
                item: "iron-plate".into(),
                producers: vec![p1],
                consumers: vec![c1],
                required_ips: 7.5,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
            ItemFlowDemand {
                name: "split_bot".into(),
                item: "iron-plate".into(),
                producers: vec![p1],
                consumers: vec![c2],
                required_ips: 7.5,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            },
        ],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    // Input is only 1 lane of a yellow belt (7.5/s), so total across both outputs <= 7.5/s!
    assert!(
        (g.belt_ips - 7.5).abs() < 1e-6,
        "splitter must conserve 7.5/s input across both outputs, got {}",
        g.belt_ips
    );

    // Underground output cannot be fed from behind.
    let mut l_ug = Layout::new(16, 16);
    env.place_substation(&mut l_ug, 7, 7);
    let pu = env.place(&mut l_ug, "assembling-machine-3", 1, 4, NORTH);
    env.place(&mut l_ug, "bulk-inserter", 4, 5, WEST);
    env.place(&mut l_ug, "transport-belt", 5, 5, EAST);
    env.place_tagged(
        &mut l_ug,
        "underground-belt",
        6,
        5,
        EAST,
        UNDERGROUND_OUTPUT_TAG,
    );
    env.place(&mut l_ug, "bulk-inserter", 7, 5, WEST); // picks (6,5), drops (8,5)
    let cu = env.place(&mut l_ug, "assembling-machine-3", 8, 4, NORTH);

    let prob_ug = env.problem(
        "ug_rear_blocked",
        &l_ug,
        vec![ItemFlowDemand {
            name: "ug_item".into(),
            item: "iron-plate".into(),
            producers: vec![pu],
            consumers: vec![cu],
            required_ips: 5.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: true,
                bots: false,
            },
        }],
    );
    let g_ug = verify_factory_routes(&prob_ug, &l_ug, 0.0);
    assert_eq!(g_ug.belt_ips, 0.0, "belt must not feed rear of underground output");
}

/// Conserved inserter capacity across two demands sharing a single DI inserter.
#[test]
fn strict_conserves_shared_di_inserter_across_demands() {
    let env = TestEnv::load();
    let mut l = Layout::new(16, 16);
    env.place_substation(&mut l, 7, 7);
    let p1 = env.place(&mut l, "assembling-machine-3", 2, 4, NORTH);
    // Single fast-inserter (6.92 ips) between p1 and c1.
    env.place(&mut l, "fast-inserter", 5, 5, WEST);
    let c1 = env.place(&mut l, "assembling-machine-3", 6, 4, NORTH);

    let prob = env.problem(
        "shared_di",
        &l,
        vec![
            ItemFlowDemand {
                name: "d1".into(),
                item: "iron-plate".into(),
                producers: vec![p1],
                consumers: vec![c1],
                required_ips: 5.0,
                allowed: AllowedModes::default(),
            },
            ItemFlowDemand {
                name: "d2".into(),
                item: "copper-plate".into(),
                producers: vec![p1],
                consumers: vec![c1],
                required_ips: 5.0,
                allowed: AllowedModes::default(),
            },
        ],
    );
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert!(
        (g.di_ips - 6.92).abs() < 1e-6,
        "shared fast-inserter must cap total at 6.92, got {}",
        g.di_ips
    );
    assert!(g.min_demand_fraction < 1.0);
}

/// Bug #18: Side-loading into a straight yellow belt with a rear feed shares a single
/// 7.5/s near lane; a true 90-degree bend (no rear feed) preserves both lanes (15/s).
#[test]
fn strict_side_load_vs_true_bend_and_underground_tunnel() {
    let env = TestEnv::load();

    // Case 1: Rear feed onto lane 1 + side feed from south (also into lane 1) => total <= 7.5/s!
    let mut l1 = Layout::new(20, 20);
    env.place_substation(&mut l1, 9, 9);
    for x in 5..=10 {
        env.place(&mut l1, "transport-belt", x, 8, EAST);
    }
    let pr = env.place(&mut l1, "assembling-machine-3", 1, 7, NORTH);
    env.place(&mut l1, "bulk-inserter", 4, 8, WEST); // drops (5,8) lane 1 (south/right)

    // Side belt at (7,9) NORTH feeding into (7,8) EAST (which has rear feed (6,8)).
    env.place(&mut l1, "transport-belt", 7, 9, NORTH);
    let ps = env.place(&mut l1, "assembling-machine-3", 6, 11, NORTH);
    env.place(&mut l1, "bulk-inserter", 7, 10, SOUTH); // picks (7,11)[ps], drops (7,9)

    // Consumer picks from (10,8).
    env.place(&mut l1, "bulk-inserter", 10, 7, SOUTH); // picks (10,8), drops (10,6)
    let c1 = env.place(&mut l1, "assembling-machine-3", 9, 4, NORTH);

    let prob1 = env.problem(
        "side_load_same_lane",
        &l1,
        vec![ItemFlowDemand {
            name: "plates".into(),
            item: "iron-plate".into(),
            producers: vec![pr, ps],
            consumers: vec![c1],
            required_ips: 15.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: true,
                bots: false,
            },
        }],
    );
    let g1 = verify_factory_routes(&prob1, &l1, 0.0);
    assert!(
        (g1.belt_ips - 7.5).abs() < 1e-6,
        "rear lane 1 + south side-load into lane 1 must cap at 7.5/s, got {}",
        g1.belt_ips
    );

    // Case 2: True 90-degree bend (no rear feed at (7,8)) preserves BOTH lanes (15/s total)!
    let mut l2 = Layout::new(20, 20);
    env.place_substation(&mut l2, 9, 9);
    // Belt goes NORTH from (7,10) -> (7,9) -> bends EAST at (7,8) -> (8,8) -> (9,8).
    env.place(&mut l2, "transport-belt", 7, 10, NORTH);
    env.place(&mut l2, "transport-belt", 7, 9, NORTH);
    env.place(&mut l2, "transport-belt", 7, 8, EAST); // TRUE BEND (no rear at (6,8))!
    env.place(&mut l2, "transport-belt", 8, 8, EAST);
    env.place(&mut l2, "transport-belt", 9, 8, EAST);

    // Feed BOTH lanes of (7,10) NORTH:
    // Left lane (west) fed from east: inserter at (8,10) facing EAST picks (9,10), drops (7,10) -> lane 0!
    // Right lane (east) fed from west: inserter at (6,10) facing WEST picks (5,10), drops (7,10) -> lane 1!
    let p_w = env.place(&mut l2, "assembling-machine-3", 3, 9, NORTH);
    env.place(&mut l2, "bulk-inserter", 6, 10, WEST); // picks (5,10)[p_w], drops (7,10) lane 1
    let p_e = env.place(&mut l2, "assembling-machine-3", 9, 9, NORTH);
    env.place(&mut l2, "bulk-inserter", 8, 10, EAST); // picks (9,10)[p_e], drops (7,10) lane 0

    // Consumer picks from (9,8) (bulk inserter picks from both lanes up to 15/s on yellow!).
    env.place(&mut l2, "bulk-inserter", 9, 7, SOUTH); // picks (9,8), drops (9,6)
    let c2 = env.place(&mut l2, "assembling-machine-3", 8, 4, NORTH);

    let prob2 = env.problem(
        "true_bend_dual_lane",
        &l2,
        vec![ItemFlowDemand {
            name: "plates".into(),
            item: "iron-plate".into(),
            producers: vec![p_w, p_e],
            consumers: vec![c2],
            required_ips: 15.0,
            allowed: AllowedModes {
                direct_insertion: false,
                belts: true,
                bots: false,
            },
        }],
    );
    let g2 = verify_factory_routes(&prob2, &l2, 0.0);
    assert!(
        (g2.belt_ips - 15.0).abs() < 1e-6,
        "true bend must preserve both lanes (15.0/s), got {}",
        g2.belt_ips
    );

    // Case 3: Matching underground-belt tunnel (dist=4 <= 5) delivers; dist=6 (> 5) delivers 0.
    for (gap, expect_ips) in [(4, 7.5), (6, 0.0)] {
        let mut lu = Layout::new(24, 16);
        env.place_substation(&mut lu, 10, 10);
        let pu = env.place(&mut lu, "assembling-machine-3", 1, 4, NORTH);
        env.place(&mut lu, "bulk-inserter", 4, 5, WEST); // drops (5,5)
        env.place(&mut lu, "transport-belt", 5, 5, EAST);
        env.place(&mut lu, "underground-belt", 6, 5, EAST); // input
        env.place_tagged(
            &mut lu,
            "underground-belt",
            6 + gap,
            5,
            EAST,
            UNDERGROUND_OUTPUT_TAG,
        );
        env.place(&mut lu, "bulk-inserter", 6 + gap + 1, 5, WEST);
        let cu = env.place(&mut lu, "assembling-machine-3", 6 + gap + 2, 4, NORTH);

        let prob_u = env.problem(
            "ug_dist",
            &lu,
            vec![ItemFlowDemand {
                name: "ug".into(),
                item: "iron-plate".into(),
                producers: vec![pu],
                consumers: vec![cu],
                required_ips: 7.5,
                allowed: AllowedModes {
                    direct_insertion: false,
                    belts: true,
                    bots: false,
                },
            }],
        );
        let gu = verify_factory_routes(&prob_u, &lu, 0.0);
        assert!(
            (gu.belt_ips - expect_ips).abs() < 1e-6,
            "ug gap={gap}: expected {expect_ips}, got {}",
            gu.belt_ips
        );
    }
}

/// Full 6-item dual-wagon train standard: stop at odd (X,Y), rails (even,Y-3) X-21..=X+1,
/// two eastbound cargo-wagons at (X-10,Y-3) and (X-17,Y-3), 3 items x 100 each, 1 filtered
/// bulk arm per item to passive provider -> bots -> 6 filtered requesters -> consumers.
#[test]
fn strict_full_six_item_dual_wagon_train_standard() {
    let env = TestEnv::load();
    let mut l = Layout::new(64, 64);

    // Stop top-left (34, 22) [grid-2 even] -> center (35, 23) odd.
    // Rails top-left (even, 20) [grid-2 even] from 14..=36.
    // Wagons at top-left (22, 20) and (15, 20) (6x2 EAST footprints).
    let x_stop = 35;
    let y_stop = 23;
    env.place(&mut l, "train-stop", x_stop - 1, y_stop - 1, EAST);
    for rx in ((x_stop - 21)..=(x_stop + 1)).step_by(2) {
        env.place(&mut l, "straight-rail", rx, y_stop - 3, EAST);
    }

    let w1 = env.place(&mut l, "cargo-wagon", x_stop - 10 - 3, y_stop - 3, EAST);
    let w2 = env.place(&mut l, "cargo-wagon", x_stop - 17 - 3, y_stop - 3, EAST);

    let w1_items = ["space-science-pack", "stone", "coal"];
    let w2_items = ["steel-plate", "copper-plate", "iron-plate"];
    for &it in &w1_items {
        l.logistics_mut(w1).cargo.push((it.into(), 100));
    }
    for &it in &w2_items {
        l.logistics_mut(w2).cargo.push((it.into(), 100));
    }

    // Power + roboport with 300 robots (substations cover both wagon unloaders and y=36..41 consumers).
    env.place_substation(&mut l, 18, 26);
    env.place_substation(&mut l, 30, 26);
    env.place_substation(&mut l, 42, 26);
    env.place_substation(&mut l, 18, 34);
    env.place_substation(&mut l, 30, 34);
    env.place_substation(&mut l, 42, 34);
    let rp = env.place(&mut l, "roboport", 24, 29, NORTH);
    l.logistics_mut(rp).robots = 150;
    let rp2 = env.place(&mut l, "roboport", 34, 29, NORTH);
    l.logistics_mut(rp2).robots = 150;

    // 1 filtered bulk arm per item -> passive provider on south side of each wagon (y=22 -> chest y=23).
    for (i, &it) in w1_items.iter().enumerate() {
        let ax = (x_stop - 10 - 2) + (i as i32);
        let arm = env.place(&mut l, "bulk-inserter", ax, y_stop - 1, NORTH);
        l.logistics_mut(arm).filters.push(it.into());
        env.place(&mut l, "passive-provider-chest", ax, y_stop, NORTH);
    }
    for (i, &it) in w2_items.iter().enumerate() {
        let ax = (x_stop - 17 - 2) + (i as i32);
        let arm = env.place(&mut l, "bulk-inserter", ax, y_stop - 1, NORTH);
        l.logistics_mut(arm).filters.push(it.into());
        env.place(&mut l, "passive-provider-chest", ax, y_stop, NORTH);
    }

    // 6 consumers with filtered requester chests.
    let all_items = [
        "space-science-pack",
        "stone",
        "coal",
        "steel-plate",
        "copper-plate",
        "iron-plate",
    ];
    let mut demands = Vec::new();
    for (i, &it) in all_items.iter().enumerate() {
        let cx = 14 + (i as i32) * 5;
        let cy = 36;
        let req = env.place(&mut l, "requester-chest", cx + 1, cy, NORTH);
        l.logistics_mut(req).requests.push((it.into(), 100));
        env.place(&mut l, "bulk-inserter", cx + 1, cy + 1, NORTH); // picks (cx+1,cy), drops (cx+1,cy+2)
        let cons = env.place(&mut l, "assembling-machine-3", cx, cy + 2, NORTH);
        demands.push(ItemFlowDemand {
            name: format!("import_{it}"),
            item: it.into(),
            producers: vec![],
            consumers: vec![cons],
            required_ips: 5.0,
            allowed: AllowedModes::default(),
        });
    }

    let prob = env.problem("full_6_item_train", &l, demands);
    let g = verify_factory_routes(&prob, &l, 0.0);
    assert!(g.geometry_valid, "violations: {:?}", g.violations);
    assert!(
        (g.bot_ips - 30.0).abs() < 1e-6,
        "expected 30.0 ips across 6 train items, got {}",
        g.bot_ips
    );
    assert!((g.min_demand_fraction - 1.0).abs() < 1e-6);
    assert!(g.bottleneck_demand.is_none());
}

