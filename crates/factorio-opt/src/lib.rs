//! Multi-objective factory synthesis optimizer: free-form routing (Bake-off A)
//! and structural search / ALNS / MAP-Elites / NSGA-II (Bake-off B).

pub mod production_router;
pub mod router;
pub mod scenarios;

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
}
