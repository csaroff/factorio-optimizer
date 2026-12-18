//! Official Bake-off B grading harness for free-form Nauvis 7-science synthesizers.
//!
//! Usage:
//!   cargo run --release -p factorio-opt --bin grade_synth -- <slug> [--budget 20] [--export-dir out_dir]
//!   cargo run --release -p factorio-opt --bin grade_synth -- --all [--budget 60] [--json out.json] [--export-dir out_dir]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use factorio_data::{encode_blueprint, Catalog};
use factorio_eval::bridge::{layout_to_blueprint, proto_table_from_catalog, RecipeIndex};
use factorio_opt::synth::{
    dominates_3d, normalized_hypervolume_3d, pareto_indices_3d, verify_and_evaluate_factory,
    FactoryGrade, FreeFormSynthesizer, SynthCandidate, SynthContext, DEFAULT_MIN_SPM,
};
use factorio_opt::synth_candidates::{all_candidates, find_candidate};
use serde::Serialize;

/// Fixed reference scale for standalone single-candidate HV feedback during development:
/// `[SPM / 1000 tiles, SPM / GW, SPM / incremental ms]`.
const REF_SCALE: [f64; 3] = [30.0, 1000.0, 3000.0];

#[derive(Serialize)]
struct SynthSummary {
    name: String,
    approach: String,
    budget_secs: f64,
    elapsed_secs: f64,
    returned_count: usize,
    valid_count: usize,
    pareto_count: usize,
    best_spm_per_1k_tiles: f64,
    best_spm_per_gw: f64,
    best_spm_per_inc_ms: f64,
    ref_hv: f64,
    global_norm_hv: f64,
    union_pareto_contributions: usize,
    pareto_grades: Vec<FactoryGrade>,
    invalid_samples: Vec<(String, Vec<String>)>,
}

fn load_catalog() -> Catalog {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("data/catalog.json");
    Catalog::load(&p).expect("load data/catalog.json")
}

fn obj_vec(g: &FactoryGrade) -> [f64; 3] {
    [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms]
}

fn run_one(
    synth: &dyn FreeFormSynthesizer,
    catalog: &Catalog,
    protos: &factorio_layout::ProtoTable,
    recipes: &RecipeIndex,
    budget_secs: f64,
    seed: u64,
    export_dir: Option<&Path>,
) -> (SynthSummary, Vec<(FactoryGrade, SynthCandidate)>) {
    let ctx = SynthContext {
        catalog,
        protos,
        recipes,
        budget_secs,
        seed,
        min_spm: DEFAULT_MIN_SPM,
    };
    let t0 = Instant::now();
    let returned = synth.synthesize(&ctx);
    let elapsed_secs = t0.elapsed().as_secs_f64();

    let mut valid_items: Vec<(FactoryGrade, SynthCandidate)> = Vec::new();
    let mut invalid_samples: Vec<(String, Vec<String>)> = Vec::new();

    for cand in returned {
        let g = verify_and_evaluate_factory(
            &cand.label,
            &cand.layout,
            catalog,
            protos,
            recipes,
            DEFAULT_MIN_SPM,
        );
        if g.valid {
            valid_items.push((g, cand));
        } else if invalid_samples.len() < 8 {
            invalid_samples.push((cand.label, g.violations));
        }
    }

    let pts: Vec<[f64; 3]> = valid_items.iter().map(|(g, _)| obj_vec(g)).collect();
    let p_idx = pareto_indices_3d(&pts);
    let pareto_items: Vec<(FactoryGrade, SynthCandidate)> = p_idx
        .into_iter()
        .map(|i| valid_items[i].clone())
        .collect();

    let pareto_pts: Vec<[f64; 3]> = pareto_items.iter().map(|(g, _)| obj_vec(g)).collect();
    let ref_hv = normalized_hypervolume_3d(&pareto_pts, REF_SCALE);

    let best_d = pareto_pts.iter().map(|p| p[0]).fold(0.0f64, f64::max);
    let best_p = pareto_pts.iter().map(|p| p[1]).fold(0.0f64, f64::max);
    let best_u = pareto_pts.iter().map(|p| p[2]).fold(0.0f64, f64::max);

    if let Some(dir) = export_dir {
        let cdir = dir.join(synth.name());
        fs::create_dir_all(&cdir).expect("create export dir");
        for (i, (g, cand)) in pareto_items.iter().enumerate() {
            let safe: String = cand
                .label
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
                .collect();
            let bp = layout_to_blueprint(
                &cand.layout,
                protos,
                recipes,
                format!("{}-{:02}-{}", synth.name(), i, safe),
            );
            let encoded = encode_blueprint(&bp);
            fs::write(cdir.join(format!("{i:02}_{safe}.bp")), encoded).expect("write bp");
            let meta = serde_json::to_string_pretty(g).expect("meta json");
            fs::write(cdir.join(format!("{i:02}_{safe}.json")), meta).expect("write meta");
        }
    }

    let returned_count = valid_items.len() + invalid_samples.len(); // note: exact if <=8 invalids
    let summary = SynthSummary {
        name: synth.name().to_string(),
        approach: synth.approach().to_string(),
        budget_secs,
        elapsed_secs,
        returned_count,
        valid_count: valid_items.len(),
        pareto_count: pareto_items.len(),
        best_spm_per_1k_tiles: best_d,
        best_spm_per_gw: best_p,
        best_spm_per_inc_ms: best_u,
        ref_hv,
        global_norm_hv: 0.0,
        union_pareto_contributions: 0,
        pareto_grades: pareto_items.iter().map(|(g, _)| g.clone()).collect(),
        invalid_samples,
    };
    (summary, pareto_items)
}

fn print_detail(s: &SynthSummary) {
    println!("=== Synthesizer: {} ({}) ===", s.name, s.approach);
    println!(
        "Budget: {:.1}s | Elapsed: {:.2}s | Valid: {} | Pareto: {} | RefHV: {:.4}",
        s.budget_secs, s.elapsed_secs, s.valid_count, s.pareto_count, s.ref_hv
    );
    println!(
        "{:<24} {:>7} {:>6} {:>7} {:>8} {:>9} {:>9} {:>9} {:>6} {:>6} {:>8}",
        "Label", "Dims", "SPM", "MW", "ms/tick", "SPM/1kT", "SPM/GW", "SPM/ms", "Mach", "Bcn", "DI/B/R"
    );
    println!("{}", "-".repeat(110));
    for g in &s.pareto_grades {
        let dims = format!("{}x{}", g.width, g.height);
        let mix = format!("{:.0}/{:.0}/{:.0}", g.di_ips, g.belt_ips, g.bot_ips);
        println!(
            "{:<24} {:>7} {:>6.1} {:>7.1} {:>8.4} {:>9.2} {:>9.1} {:>9.1} {:>6} {:>6} {:>8}",
            &g.label[..g.label.len().min(24)],
            dims,
            g.effective_spm,
            g.total_power_mw,
            g.incremental_ms_per_tick,
            g.spm_per_1000_tiles,
            g.spm_per_gw,
            g.spm_per_inc_ms,
            g.machine_count,
            g.beacon_count,
            mix
        );
    }
    if !s.invalid_samples.is_empty() {
        println!("\nSample invalid candidates:");
        for (lbl, v) in &s.invalid_samples {
            println!("  - {lbl}: {}", v.join(", "));
        }
    }
    println!("{}", "-".repeat(110));
    println!(
        "SUMMARY: valid={} | pareto={} | best_1kT={:.2} | best_GW={:.1} | best_ms={:.1} | ref_hv={:.4} | elapsed={:.2}s",
        s.valid_count,
        s.pareto_count,
        s.best_spm_per_1k_tiles,
        s.best_spm_per_gw,
        s.best_spm_per_inc_ms,
        s.ref_hv,
        s.elapsed_secs
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let catalog = load_catalog();
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);

    let budget_secs = args
        .iter()
        .position(|a| a == "--budget")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(60.0);
    let seed = args
        .iter()
        .position(|a| a == "--seed")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(42);
    let json_path = args
        .iter()
        .position(|a| a == "--json")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let export_dir = args
        .iter()
        .position(|a| a == "--export-dir")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    if args.is_empty() || args[0] == "--all" {
        let mut summaries = Vec::new();
        let mut all_pareto: Vec<(usize, [f64; 3])> = Vec::new();

        for (ci, cand) in all_candidates().into_iter().enumerate() {
            let (s, _) = run_one(
                cand.as_ref(),
                &catalog,
                &protos,
                &recipes,
                budget_secs,
                seed,
                export_dir.as_deref(),
            );
            for g in &s.pareto_grades {
                all_pareto.push((ci, obj_vec(g)));
            }
            summaries.push(s);
        }

        // Compute global ideal across all valid Pareto points.
        let ideal = [
            all_pareto.iter().map(|(_, p)| p[0]).fold(1e-9f64, f64::max),
            all_pareto.iter().map(|(_, p)| p[1]).fold(1e-9f64, f64::max),
            all_pareto.iter().map(|(_, p)| p[2]).fold(1e-9f64, f64::max),
        ];

        // Global union non-dominated contributions per candidate.
        let all_pts: Vec<[f64; 3]> = all_pareto.iter().map(|(_, p)| *p).collect();
        for (ci, s) in summaries.iter_mut().enumerate() {
            let cpts: Vec<[f64; 3]> = s.pareto_grades.iter().map(obj_vec).collect();
            s.global_norm_hv = normalized_hypervolume_3d(&cpts, ideal);
            let mut contrib = 0usize;
            for &p in &cpts {
                let dom_by_other = all_pareto
                    .iter()
                    .any(|&(cj, q)| cj != ci && dominates_3d(q, p));
                if !dom_by_other {
                    contrib += 1;
                }
            }
            s.union_pareto_contributions = contrib;
        }
        let _ = all_pts;

        summaries.sort_by(|a, b| {
            b.global_norm_hv
                .partial_cmp(&a.global_norm_hv)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        println!(
            "Global ideal: SPM/1kT={:.2} | SPM/GW={:.1} | SPM/ms={:.1} (budget={:.0}s)\n",
            ideal[0], ideal[1], ideal[2], budget_secs
        );
        println!(
            "{:<13} {:>6} {:>6} {:>8} {:>8} {:>9} {:>9} {:>9} {:>6} {:>6}  Approach",
            "Candidate", "Valid", "PSize", "NormHV", "RefHV", "Best/1kT", "Best/GW", "Best/ms", "Union", "Secs"
        );
        println!("{}", "-".repeat(120));
        for s in &summaries {
            println!(
                "{:<13} {:>6} {:>6} {:>8.4} {:>8.4} {:>9.2} {:>9.1} {:>9.1} {:>6} {:>6.1}  {}",
                s.name,
                s.valid_count,
                s.pareto_count,
                s.global_norm_hv,
                s.ref_hv,
                s.best_spm_per_1k_tiles,
                s.best_spm_per_gw,
                s.best_spm_per_inc_ms,
                s.union_pareto_contributions,
                s.elapsed_secs,
                s.approach
            );
        }

        if let Some(path) = json_path {
            let text = serde_json::to_string_pretty(&summaries).expect("serialize");
            fs::write(&path, text).expect("write json");
            println!("\nWrote Bake-off B scoreboard JSON to {path}");
        }
    } else {
        let slug = &args[0];
        let cand = find_candidate(slug).unwrap_or_else(|| panic!("unknown synth candidate {slug}"));
        let (summary, _) = run_one(
            cand.as_ref(),
            &catalog,
            &protos,
            &recipes,
            budget_secs,
            seed,
            export_dir.as_deref(),
        );
        print_detail(&summary);
    }
}
