//! Blank-canvas anytime MOME + LNS optimizer. Threads pull parents from a shared
//! archive, apply bandit-chosen operators, realize/route/verify, and insert elites.
pub mod archive;
pub mod genome;
pub mod metal_search;
pub mod operators;
pub mod realize;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use factorio_data::{encode_blueprint, Catalog};
use factorio_eval::bridge::{layout_to_blueprint, RecipeIndex};
use factorio_layout::ProtoTable;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use archive::{Archive, Elite};
use operators::OPS;
use realize::Ctx;

pub struct Config {
    pub budget_secs: f64,
    pub seed: u64,
    pub threads: usize,
    pub out: Option<PathBuf>,
    pub checkpoint_secs: f64,
    pub use_metal: bool,
    pub quiet: bool,
}

/// Operator bandit: weight = 1 + 20 * (improvements / tries), floor 0.2.
struct Bandit {
    tries: Vec<f64>,
    wins: Vec<f64>,
}
impl Bandit {
    fn pick(&self, rng: &mut ChaCha8Rng) -> usize {
        let w: Vec<f64> = (0..OPS.len()).map(|i| (1.0 + 20.0 * self.wins[i] / (self.tries[i] + 5.0)).max(0.2)).collect();
        let mut r = rng.gen::<f64>() * w.iter().sum::<f64>();
        for (i, x) in w.iter().enumerate() {
            r -= x;
            if r <= 0.0 {
                return i;
            }
        }
        0
    }
}

pub fn run(ctx: &Ctx<'_>, cfg: &Config, mut archive: Archive) -> Archive {
    let t0 = Instant::now();
    let prior = archive.elapsed_secs;
    let shared = Mutex::new(std::mem::take(&mut archive));
    let bandit = Mutex::new(Bandit { tries: vec![0.0; OPS.len()], wins: vec![0.0; OPS.len()] });
    let stop = AtomicBool::new(false);
    let seq = AtomicU64::new(0);
    let accel = metal_search::Accel::new(ctx, cfg.use_metal);
    let beacons = metal_search::BeaconSearch::new(ctx, cfg.use_metal);
    let mut history = cfg.out.as_ref().map(|d| {
        std::fs::create_dir_all(d).ok();
        let path = d.join("history.csv");
        let fresh = !path.exists();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        if fresh {
            writeln!(f, "elapsed_s,evals,valid,gpu_evals,cells,pareto,ref_hv,best_1kt,best_gw,best_ms").unwrap();
        }
        f
    });
    std::thread::scope(|s| {
        for t in 0..cfg.threads.max(1) {
            let (shared, bandit, stop, seq, accel, beacons) = (&shared, &bandit, &stop, &seq, &accel, &beacons);
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(cfg.seed ^ (t as u64 * 0x9E37_79B9) ^ (prior as u64));
                while !stop.load(Ordering::Relaxed) {
                    let n = seq.fetch_add(1, Ordering::Relaxed);
                    let (parent, other, empty) = {
                        let a = shared.lock().unwrap();
                        let all: Vec<&Elite> = a.all().collect();
                        let pick = |rng: &mut ChaCha8Rng| (!all.is_empty()).then(|| all[rng.gen_range(0..all.len())].genome.clone());
                        (pick(&mut rng), pick(&mut rng), all.len() < 4)
                    };
                    // Keep cold-start seeding alive (5%) so new regimes keep arriving.
                    let (mut g, op) = if empty || parent.is_none() || rng.gen_bool(0.05) {
                        (operators::seed_genome(ctx, (n % 4) as usize, &mut rng), None)
                    } else {
                        let mut g = parent.unwrap();
                        let op = bandit.lock().unwrap().pick(&mut rng);
                        let util = realize::realize_base(&mut g.clone(), ctx).and_then(|l| operators::lp_report(&l, ctx)).map(|x| x.1);
                        for _ in 0..rng.gen_range(1..=2) {
                            operators::mutate(ctx, &mut g, OPS[op], other.as_ref(), util.as_ref(), &mut rng);
                        }
                        (g, Some(op))
                    };
                    let Some((routed, grade)) = realize::evaluate(&mut g, ctx, "anytime") else {
                        let mut a = shared.lock().unwrap();
                        a.evals += 1;
                        continue;
                    };
                    let mut gpu = 0;
                    let mut improved = (false, false);
                    if grade.valid {
                        improved = shared.lock().unwrap().insert(Elite::from_grade(g.clone(), &grade));
                        // Metal polish: module swap on the routed layout, then re-verify.
                        if rng.gen_bool(0.4) {
                            let mut g2 = g.clone();
                            // Alternate the layout-level beacon search and the module swap kernel.
                            let (k, used) = if rng.gen_bool(0.6) {
                                beacons.polish(ctx, &mut g2, &routed, &mut rng)
                            } else {
                                accel.polish(ctx, &mut g2, &routed)
                            };
                            if used { gpu = k; }
                            if g2 != g {
                                if let Some((_, gr2)) = realize::evaluate(&mut g2, ctx, "polish") {
                                    if gr2.valid {
                                        let r = shared.lock().unwrap().insert(Elite::from_grade(g2, &gr2));
                                        improved = (improved.0 || r.0, improved.1 || r.1);
                                    }
                                }
                            }
                        }
                    }
                    {
                        let mut a = shared.lock().unwrap();
                        a.evals += 1;
                        a.valid += grade.valid as u64;
                        a.gpu_evals += gpu;
                    }
                    if let Some(op) = op {
                        let mut b = bandit.lock().unwrap();
                        b.tries[op] += 1.0;
                        b.wins[op] += improved.0 as u8 as f64 + 2.0 * improved.1 as u8 as f64;
                    }
                }
            });
        }
        // Telemetry + checkpoint loop on the coordinating thread.
        let mut last_ck = Instant::now();
        let mut last_print = Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let el = t0.elapsed().as_secs_f64();
            let done = el >= cfg.budget_secs;
            if last_print.elapsed().as_secs_f64() >= 10.0 || done {
                last_print = Instant::now();
                let mut a = shared.lock().unwrap();
                a.elapsed_secs = prior + el;
                let b = a.best();
                let line = format!(
                    "{:.0},{},{},{},{},{},{:.5},{:.3},{:.2},{:.1}",
                    a.elapsed_secs, a.evals, a.valid, a.gpu_evals, a.cells.len(), a.global().len(), a.ref_hv(), b[0], b[1], b[2]
                );
                if let Some(f) = history.as_mut() {
                    writeln!(f, "{line}").ok();
                }
                if !cfg.quiet {
                    eprintln!(
                        "[{:>6.0}s] evals={} gpu={} valid={:.0}% cells={} pareto={} RefHV={:.4} best 1kT={:.2} GW={:.1} ms={:.0}",
                        a.elapsed_secs, a.evals, a.gpu_evals, 100.0 * a.valid as f64 / a.evals.max(1) as f64,
                        a.cells.len(), a.global().len(), a.ref_hv(), b[0], b[1], b[2]
                    );
                }
            }
            if let Some(d) = &cfg.out {
                if last_ck.elapsed().as_secs_f64() >= cfg.checkpoint_secs || done {
                    last_ck = Instant::now();
                    let mut a = shared.lock().unwrap();
                    a.elapsed_secs = prior + el;
                    a.save(d).ok();
                }
            }
            if done {
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    let mut a = shared.into_inner().unwrap();
    a.elapsed_secs = prior + t0.elapsed().as_secs_f64();
    a
}

/// Re-realize the global front and write `elites/*.bp` + `elites/manifest.json`.
pub fn export_elites(ctx: &Ctx<'_>, archive: &Archive, dir: &Path) -> std::io::Result<usize> {
    let ed = dir.join("elites");
    std::fs::create_dir_all(&ed)?;
    let mut manifest = Vec::new();
    for (i, e) in archive.global().into_iter().enumerate() {
        let mut g = e.genome.clone();
        let Some((layout, grade)) = realize::evaluate(&mut g, ctx, "export") else { continue };
        if !grade.valid {
            continue;
        }
        let name = format!("elite_{i:02}.bp");
        let bp = layout_to_blueprint(&layout, ctx.protos, ctx.recipes, format!("anytime-{i:02}"));
        std::fs::write(ed.join(&name), encode_blueprint(&bp))?;
        manifest.push(serde_json::json!({
            "file": name, "width": grade.width, "height": grade.height, "spm": grade.effective_spm,
            "power_mw": grade.total_power_mw, "spm_per_1kt": grade.spm_per_1000_tiles,
            "spm_per_gw": grade.spm_per_gw, "spm_per_ms": grade.spm_per_inc_ms,
            "machines": grade.machine_count, "beacons": grade.beacon_count,
            "di_ips": grade.di_ips, "belt_ips": grade.belt_ips, "bot_ips": grade.bot_ips,
        }));
    }
    std::fs::write(ed.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(manifest.len())
}

pub fn ctx<'a>(catalog: &'a Catalog, protos: &'a ProtoTable, recipes: &'a RecipeIndex) -> Ctx<'a> {
    Ctx { catalog, protos, recipes }
}

#[cfg(test)]
mod tests;
