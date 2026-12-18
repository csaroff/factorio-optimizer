//! Multi-objective factory synthesis optimizer: free-form routing (Bake-off A)
//! and structural search / ALNS / MAP-Elites / NSGA-II (Bake-off B).

pub mod production_router;
pub mod router;
pub mod scenarios;
pub mod synth;
pub mod synth_candidates;

pub use production_router::ProductionRouter;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use factorio_data::Catalog;
    use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
    use factorio_layout::IncrementalLayout;

    use crate::router::verify_routed_layout;
    use crate::scenarios::build_bakeoff_a_scenarios;

    fn load_catalog() -> Catalog {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p.pop();
        p.push("data/catalog.json");
        Catalog::load(&p).expect("load data/catalog.json")
    }

    #[test]
    fn all_12_bakeoff_a_scenarios_have_valid_collision_free_seeds() {
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let scenarios = build_bakeoff_a_scenarios(&catalog, &protos, &recipes);
        assert_eq!(scenarios.len(), 12);
        for s in &scenarios {
            let mut inc = IncrementalLayout::from_layout(protos.clone(), s.base_layout.clone())
                .unwrap_or_else(|e| panic!("scenario {} invalid layout: {e}", s.scenario_id));
            let rep = inc.report();
            assert_eq!(
                rep.conflict_tiles, 0,
                "scenario {} seed has collisions",
                s.scenario_id
            );
            assert_eq!(
                rep.out_of_bounds, 0,
                "scenario {} seed has out-of-bounds entities",
                s.scenario_id
            );
            // Smoke-check verifier on unmodified seed.
            let g = verify_routed_layout(s, &s.base_layout, 0.0);
            assert!(g.seed_preserved);
        }
    }

    #[test]
    fn production_router_solves_all_12_scenarios_with_full_validity_and_throughput() {
        use crate::router::FreeFormRouter;
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let scenarios = build_bakeoff_a_scenarios(&catalog, &protos, &recipes);
        let router = crate::ProductionRouter;

        for sc in &scenarios {
            let out = router.route(sc);
            let g = verify_routed_layout(sc, &out.layout, 0.0);
            assert!(
                g.geometry_valid,
                "scenario {} invalid: {:?}",
                sc.scenario_id, g.violations
            );
            assert!(
                (g.fluid_sat_pct - 100.0).abs() < 1e-6,
                "scenario {} fluid {}%",
                sc.scenario_id,
                g.fluid_sat_pct
            );
            assert!(
                (g.item_throughput_pct - 100.0).abs() < 1e-6,
                "scenario {} item {}%",
                sc.scenario_id,
                g.item_throughput_pct
            );
        }
    }

    #[test]
    fn production_router_bot_fallback_respects_2x2_gap_and_2mw_charging_cap() {
        use crate::router::{AllowedModes, FreeFormRouter};
        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let mut scenarios = build_bakeoff_a_scenarios(&catalog, &protos, &recipes);
        let router = crate::ProductionRouter;

        let bot_only = AllowedModes {
            direct_insertion: false,
            belts: false,
            bots: true,
        };
        let mut legal_bot_delivered = 0usize;

        for sc in &mut scenarios {
            // Force every item demand onto logistics robots so the fallback path is exercised.
            for dem in &mut sc.item_demands {
                dem.allowed = bot_only;
            }
            let out = router.route(sc);
            let g = verify_routed_layout(sc, &out.layout, 0.0);

            // Hard validity must hold even on stamps too small for a 50x50 roboport.
            assert!(
                g.geometry_valid,
                "bot-only {} invalid: {:?}",
                sc.scenario_id, g.violations
            );

            let fits_roboport = sc.base_layout.width >= 51 && sc.base_layout.height >= 51;
            if fits_roboport && !sc.item_demands.is_empty() {
                assert!(
                    (g.item_throughput_pct - 100.0).abs() < 1e-6,
                    "bot-only {} delivered only {:.1}% (charge util {:.2})",
                    sc.scenario_id,
                    g.item_throughput_pct,
                    g.bot_charging_utilization
                );
                assert!(
                    g.bot_charging_utilization <= 1.0 + 1e-6,
                    "bot-only {} exceeded 2 MW/roboport cap: util={:.2}",
                    sc.scenario_id,
                    g.bot_charging_utilization
                );
                legal_bot_delivered += 1;
            }
        }
        assert_eq!(legal_bot_delivered, 6);
    }

    #[test]
    fn hypervolume_3d_matches_exact_analytical_volume() {
        use crate::synth::normalized_hypervolume_3d;
        // Two non-dominated points inside unit cube [0,1]^3:
        // A = (0.5, 1.0, 0.5) -> vol 0.25
        // B = (1.0, 0.5, 0.5) -> vol 0.25, overlap with A = 0.5*0.5*0.5 = 0.125 -> union = 0.375
        // C = (0.5, 0.5, 1.0) -> adds 0.5 * 0.5 * (1.0 - 0.5) = 0.125 -> total = 0.500
        let pts = [[0.5, 1.0, 0.5], [1.0, 0.5, 0.5], [0.5, 0.5, 1.0]];
        let hv = normalized_hypervolume_3d(&pts, [1.0, 1.0, 1.0]);
        assert!((hv - 0.5).abs() < 1e-9, "expected 0.5, got {hv}");
    }

    #[test]
    fn bakeoff_b_verifier_accepts_routed_7pack_factory_and_rejects_unwired() {
        use crate::router::{AllowedModes, FreeFormRouter};
        use crate::synth::{
            build_routing_problem_for_layout, default_machine_for_category,
            verify_and_evaluate_factory, DEFAULT_MIN_SPM,
        };
        use factorio_layout::{EntitySpec, Layout};
        use factorio_layout::geometry::NORTH;

        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let prod2 = protos.module_id("productivity-module-2").unwrap();
        let spd2 = protos.module_id("speed-module-2").unwrap();

        // Build a minimal spaced 7-science machine set (~45-55 SPM, unbeaconed + Prod 2)
        // with plenty of routing room.
        let plan: &[(&str, usize)] = &[
            ("advanced-oil-processing", 5),
            ("heavy-oil-cracking", 3),
            ("light-oil-cracking", 5),
            ("lubricant", 2),
            ("sulfur", 2),
            ("sulfuric-acid", 2),
            ("plastic-bar", 5),
            ("battery", 4),
            ("stone-brick", 10),
            ("copper-cable", 18),
            ("electronic-circuit", 14),
            ("advanced-circuit", 18),
            ("processing-unit", 10),
            ("iron-gear-wheel", 6),
            ("iron-stick", 3),
            ("pipe", 2),
            ("engine-unit", 8),
            ("electric-engine-unit", 4),
            ("flying-robot-frame", 8),
            ("low-density-structure", 16),
            ("transport-belt", 2),
            ("inserter", 2),
            ("firearm-magazine", 2),
            ("piercing-rounds-magazine", 5),
            ("grenade", 8),
            ("stone-wall", 2),
            ("rail", 4),
            ("electric-furnace", 3),
            ("productivity-module", 5),
            ("automation-science-pack", 8),
            ("logistic-science-pack", 9),
            ("military-science-pack", 8),
            ("chemical-science-pack", 18),
            ("production-science-pack", 11),
            ("utility-science-pack", 11),
        ];

        let mut layout = Layout::new(150, 150);
        let mut x = 6i32;
        let mut y = 6i32;
        for &(rname, count) in plan {
            let rcat = &catalog.recipes[rname];
            let mname = default_machine_for_category(rcat.category.as_deref().unwrap_or("crafting"));
            let pid = protos.id(mname).unwrap();
            let rid = recipes.id(rname).unwrap();
            let slots = catalog.entity(mname).unwrap().module_slots.unwrap_or(0) as usize;
            let m = if rcat.allow_productivity { prod2 } else { spd2 };
            let mods = vec![m; slots];
            let (fw, _fh) = protos.get(pid).size(NORTH);
            for _ in 0..count {
                if x + fw + 6 > layout.width {
                    x = 6;
                    y += 8;
                }
                layout
                    .insert(
                        &protos,
                        EntitySpec::new(pid, x, y, NORTH)
                            .with_recipe(rid)
                            .with_modules(&mods),
                    )
                    .expect("place machine");
                x += fw + 4;
            }
        }
        // Add 35 labs with mandatory Prod 2.
        let pid_lab = protos.id("lab").unwrap();
        for _ in 0..35 {
            if x + 9 > layout.width {
                x = 6;
                y += 8;
            }
            layout
                .insert(
                    &protos,
                    EntitySpec::new(pid_lab, x, y, NORTH).with_modules(&[prod2, prod2]),
                )
                .expect("place lab");
            x += 7;
        }

        // Unwired factory MUST be rejected by the physical verifier.
        let unwired_grade =
            verify_and_evaluate_factory("unwired", &layout, &catalog, &protos, &recipes, DEFAULT_MIN_SPM);
        assert!(!unwired_grade.valid, "unwired factory must not pass verifier");

        // Wire it via build_routing_problem_for_layout + ProductionRouter.
        let (prob, target_spm) = build_routing_problem_for_layout(
            &layout,
            &catalog,
            &protos,
            &recipes,
            AllowedModes::default(),
        )
        .expect("LP yields positive target SPM");
        assert!(target_spm >= DEFAULT_MIN_SPM, "target_spm={target_spm}");

        let out = crate::ProductionRouter.route(&prob);
        let grade = verify_and_evaluate_factory(
            "routed_baseline",
            &out.layout,
            &catalog,
            &protos,
            &recipes,
            DEFAULT_MIN_SPM,
        );
        eprintln!(
            "Baseline 7-pack: valid={} spm={:.1} MW={:.1} ms={:.4} | /1kT={:.2} /GW={:.1} /ms={:.1} violations={:?}",
            grade.valid,
            grade.effective_spm,
            grade.total_power_mw,
            grade.incremental_ms_per_tick,
            grade.spm_per_1000_tiles,
            grade.spm_per_gw,
            grade.spm_per_inc_ms,
            grade.violations
        );
        assert!(grade.valid, "routed baseline invalid: {:?}", grade.violations);
        assert!(grade.effective_spm >= DEFAULT_MIN_SPM);
        assert!((grade.fluid_sat_pct - 100.0).abs() < 1e-6);
        assert!(grade.item_throughput_pct >= 99.0);
    }
}
