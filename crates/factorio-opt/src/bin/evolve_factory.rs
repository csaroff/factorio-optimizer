//! Anytime blank-canvas MOME factory optimizer.
//!   cargo run --release -p factorio-opt --bin evolve_factory -- --budget 300 --out dir [--resume dir]
//!     [--seed 42] [--threads N] [--checkpoint-secs 30] [--no-metal]
use std::path::PathBuf;

use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
use factorio_opt::anytime::{self, archive::Archive, Config};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let val = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let mut budget: f64 = val("--budget").and_then(|v| v.parse().ok()).unwrap_or(60.0);
    if let Some(m) = val("--minutes").and_then(|v| v.parse::<f64>().ok()) { budget = m * 60.0; }
    if let Some(h) = val("--hours").and_then(|v| v.parse::<f64>().ok()) { budget = h * 3600.0; }
    let resume = val("--resume").map(PathBuf::from);
    let out = val("--out").map(PathBuf::from).or_else(|| resume.clone()).unwrap_or_else(|| PathBuf::from("harness/runtime/evolve"));
    let threads = val("--threads").and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12));
    let cfg = Config {
        budget_secs: budget,
        seed: val("--seed").and_then(|v| v.parse().ok()).unwrap_or(42),
        threads,
        out: Some(out.clone()),
        checkpoint_secs: val("--checkpoint-secs").and_then(|v| v.parse().ok()).unwrap_or(30.0),
        use_metal: !args.iter().any(|a| a == "--no-metal"),
        quiet: false,
    };
    let catalog = factorio_opt::hybrid_smoke::load_catalog();
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    let ctx = anytime::ctx(&catalog, &protos, &recipes);
    let start = match &resume {
        Some(d) => {
            let a = Archive::load(d).expect("load archive.json");
            eprintln!("resumed {} elites, RefHV={:.4}, elapsed={:.0}s", a.all().count(), a.ref_hv(), a.elapsed_secs);
            a
        }
        None => Archive::default(),
    };
    eprintln!("evolve_factory: budget={budget}s threads={threads} metal={} out={}", cfg.use_metal, out.display());
    let a = anytime::run(&ctx, &cfg, start);
    a.save(&out).expect("save archive");
    let n = anytime::export_elites(&ctx, &a, &out).unwrap_or(0);
    let b = a.best();
    println!("FINAL: evals={} valid={} gpu={} cells={} pareto={} RefHV={:.4} best_1kT={:.2} best_GW={:.1} best_ms={:.0} exported={n}",
        a.evals, a.valid, a.gpu_evals, a.cells.len(), a.global().len(), a.ref_hv(), b[0], b[1], b[2]);
}
