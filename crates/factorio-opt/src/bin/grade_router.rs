//! Official Bake-off A grading harness for free-form Factorio 2.1 routers.
//!
//! Usage:
//!   cargo run --release -p factorio-opt --bin grade_router -- <candidate_slug>
//!   cargo run --release -p factorio-opt --bin grade_router -- --all [--json out.json]
//!   cargo run --release -p factorio-opt --bin grade_router -- --export <slug> <scenario_id> <out.bp>

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use factorio_data::{encode_blueprint, Catalog};
use factorio_eval::bridge::{layout_to_blueprint, proto_table_from_catalog, RecipeIndex};
use factorio_opt::candidates::{all_candidates, find_candidate};
use factorio_opt::router::{verify_routed_layout, FreeFormRouter, ScenarioGrade};
use factorio_opt::scenarios::build_bakeoff_a_scenarios;
use serde::Serialize;

#[derive(Serialize)]
struct CandidateSummary {
    name: String,
    approach: String,
    valid_scenarios: usize,
    total_scenarios: usize,
    mean_score: f64,
    mean_fluid_sat_pct: f64,
    mean_item_tput_pct: f64,
    total_di_ips: f64,
    total_belt_ips: f64,
    total_bot_ips: f64,
    total_added_tiles: u64,
    total_route_ms: f64,
    scenarios: Vec<ScenarioGrade>,
}

fn load_catalog() -> Catalog {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("data/catalog.json");
    Catalog::load(&p).expect("load data/catalog.json")
}

fn grade_one(
    router: &dyn FreeFormRouter,
    scenarios: &[factorio_opt::router::RoutingProblem<'_>],
) -> CandidateSummary {
    let mut grades = Vec::with_capacity(scenarios.len());
    let mut valid = 0usize;
    let mut score_sum = 0.0;
    let mut fluid_sum = 0.0;
    let mut item_sum = 0.0;
    let mut di_sum = 0.0;
    let mut belt_sum = 0.0;
    let mut bot_sum = 0.0;
    let mut added_tiles = 0u64;
    let mut total_ms = 0.0;

    for sc in scenarios {
        let t0 = Instant::now();
        let out = router.route(sc);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let g = verify_routed_layout(sc, &out.layout, ms);
        if g.geometry_valid {
            valid += 1;
        }
        score_sum += g.score;
        fluid_sum += g.fluid_sat_pct;
        item_sum += g.item_throughput_pct;
        di_sum += g.di_ips;
        belt_sum += g.belt_ips;
        bot_sum += g.bot_ips;
        added_tiles += g.added_tiles;
        total_ms += g.route_ms;
        grades.push(g);
    }

    let n = scenarios.len().max(1) as f64;
    CandidateSummary {
        name: router.name().to_string(),
        approach: router.approach().to_string(),
        valid_scenarios: valid,
        total_scenarios: scenarios.len(),
        mean_score: score_sum / n,
        mean_fluid_sat_pct: fluid_sum / n,
        mean_item_tput_pct: item_sum / n,
        total_di_ips: di_sum,
        total_belt_ips: belt_sum,
        total_bot_ips: bot_sum,
        total_added_tiles: added_tiles,
        total_route_ms: total_ms,
        scenarios: grades,
    }
}

fn print_detail(s: &CandidateSummary) {
    println!("=== Candidate: {} ({}) ===", s.name, s.approach);
    println!(
        "{:<28} {:>5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8}  Violations",
        "Scenario", "Valid", "Score", "Fluid%", "Item%", "DI/B/R", "Tiles+", "ms"
    );
    println!("{}", "-".repeat(104));
    for g in &s.scenarios {
        let mix = format!("{:.0}/{:.0}/{:.0}", g.di_ips, g.belt_ips, g.bot_ips);
        let v = if g.violations.is_empty() {
            "-".to_string()
        } else {
            g.violations.join(",")
        };
        println!(
            "{:<28} {:>5} {:>7.2} {:>6.1}% {:>6.1}% {:>7} {:>7} {:>8.2}  {}",
            g.scenario_id,
            if g.geometry_valid { "YES" } else { "NO" },
            g.score,
            g.fluid_sat_pct,
            g.item_throughput_pct,
            mix,
            g.added_tiles,
            g.route_ms,
            v
        );
    }
    println!("{}", "-".repeat(104));
    println!(
        "SUMMARY: valid={}/{} | mean_score={:.2}/100 | fluid={:.1}% | item={:.1}% | tiles+={} | total_ms={:.2}",
        s.valid_scenarios,
        s.total_scenarios,
        s.mean_score,
        s.mean_fluid_sat_pct,
        s.mean_item_tput_pct,
        s.total_added_tiles,
        s.total_route_ms
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let catalog = load_catalog();
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    let scenarios = build_bakeoff_a_scenarios(&catalog, &protos, &recipes);

    if args.is_empty() || args[0] == "--all" {
        let mut results: Vec<CandidateSummary> = all_candidates()
            .into_iter()
            .map(|c| grade_one(c.as_ref(), &scenarios))
            .collect();
        results.sort_by(|a, b| {
            b.mean_score
                .partial_cmp(&a.mean_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        println!(
            "{:<14} {:>6} {:>7} {:>7} {:>7} {:>8} {:>9}  Approach",
            "Candidate", "Valid", "Score", "Fluid%", "Item%", "Tiles+", "Total ms"
        );
        println!("{}", "-".repeat(96));
        for r in &results {
            println!(
                "{:<14} {:>2}/{:<3} {:>7.2} {:>6.1}% {:>6.1}% {:>8} {:>9.2}  {}",
                r.name,
                r.valid_scenarios,
                r.total_scenarios,
                r.mean_score,
                r.mean_fluid_sat_pct,
                r.mean_item_tput_pct,
                r.total_added_tiles,
                r.total_route_ms,
                r.approach
            );
        }

        if let Some(pos) = args.iter().position(|a| a == "--json") {
            if let Some(out_path) = args.get(pos + 1) {
                let text = serde_json::to_string_pretty(&results).expect("serialize");
                fs::write(out_path, text).expect("write json");
                println!("\nWrote JSON scoreboard to {out_path}");
            }
        }
    } else if args[0] == "--export" && args.len() >= 4 {
        let slug = &args[1];
        let sc_id = &args[2];
        let out_path = &args[3];
        let cand = find_candidate(slug).unwrap_or_else(|| panic!("unknown candidate {slug}"));
        let sc = scenarios
            .iter()
            .find(|s| s.scenario_id == *sc_id)
            .unwrap_or_else(|| panic!("unknown scenario {sc_id}"));
        let out = cand.route(sc);
        let bp = layout_to_blueprint(&out.layout, &protos, &recipes, format!("{slug}-{sc_id}"));
        let encoded = encode_blueprint(&bp);
        fs::write(out_path, encoded).expect("write bp");
        println!("Exported {slug} / {sc_id} -> {out_path}");
    } else {
        let slug = &args[0];
        let cand = find_candidate(slug).unwrap_or_else(|| panic!("unknown candidate {slug}"));
        let summary = grade_one(cand.as_ref(), &scenarios);
        print_detail(&summary);
    }
}
