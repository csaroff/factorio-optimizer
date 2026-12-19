//! Multi-objective factory synthesis optimizer: free-form routing (Bake-off A)
//! and structural search / ALNS / MAP-Elites / NSGA-II (Bake-off B).

pub mod anytime;
pub mod hybrid_smoke;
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

            // Stamps >= 55x55 fit >= 2 non-overlapping 2x2-gap-safe roboports and must
            // hit 100% delivery under the calibrated 3.20x robot charging cap; 54x54
            // (`04_tight_roboport_boundary`) has room for only one roboport (2.0 MW).
            let fits_multi_rp = sc.base_layout.width >= 55 && sc.base_layout.height >= 55;
            if fits_multi_rp && !sc.item_demands.is_empty() {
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
            } else if sc.scenario_id == "04_tight_roboport_boundary" {
                assert!(
                    g.item_throughput_pct > 70.0,
                    "single-roboport 04_tight_roboport_boundary delivered only {:.1}%",
                    g.item_throughput_pct
                );
            }
        }
        assert_eq!(legal_bot_delivered, 5);
    }

    #[test]
    fn a_later_strict_improvement_survives_near_duplicates_and_invalid_scores() {
        let best = [1.0 + 1e-10, 2., 3.];
        let points = [[1., 2., 3.], best, best, [f64::INFINITY; 3], [f64::NAN; 3]];
        assert_eq!(crate::synth::pareto_indices_3d(&points), vec![1]);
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
            build_routing_problem_for_layout,
            verify_and_evaluate_factory, DEFAULT_MIN_SPM,
        };

        let catalog = load_catalog();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let layout = crate::synth_candidates::baseline::seed(&catalog, &protos, &recipes);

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
        assert!(grade.item_throughput_pct >= 99.999);

        // The space pack is a tiny fraction of total throughput, but research stops without it.
        let mut broken = out.layout.clone();
        let wagons: Vec<_> = broken.ids().filter(|&id| protos.get(broken.proto(id)).name == "cargo-wagon").collect();
        assert_eq!(wagons.len(), 12);
        for id in wagons {
            broken.remove(id).unwrap();
        }
        let stranded = verify_and_evaluate_factory("no_imports", &broken, &catalog, &protos, &recipes, DEFAULT_MIN_SPM);
        assert!(!stranded.valid);
        assert_eq!(stranded.effective_spm, 0.0);
    }
}
