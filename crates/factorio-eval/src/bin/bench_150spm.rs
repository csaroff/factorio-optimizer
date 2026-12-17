//! Benchmark of the unified CPU evaluator on a realistic ~100x100, ~150 SPM
//! Nauvis 7-pack science stamp (matching our M1 Pro performance targets).

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use factorio_data::{decode_blueprint, encode_blueprint, Catalog};
use factorio_eval::bridge::{
    build_sample_150spm_layout, evaluate_layout, layout_to_blueprint, proto_table_from_catalog,
    LayoutEvalConfig, RecipeIndex,
};
use factorio_eval::compiled::{CompiledContext, CompiledGraph};
use factorio_layout::Role;

fn median_ns(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

fn main() {
    let mut cat_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    cat_path.pop();
    cat_path.pop();
    cat_path.push("data/catalog.json");

    let catalog = Catalog::load(&cat_path).expect("load data/catalog.json");
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    let layout = build_sample_150spm_layout(&catalog, &protos, &recipes);

    let mut n_machines = 0usize;
    let mut n_labs = 0usize;
    let mut n_beacons = 0usize;
    let mut n_subs = 0usize;
    let mut n_roboports = 0usize;
    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        match p.role {
            Role::Machine => {
                if p.name == "lab" {
                    n_labs += 1;
                } else {
                    n_machines += 1;
                }
            }
            Role::Beacon { .. } => n_beacons += 1,
            Role::Substation { .. } => n_subs += 1,
            Role::Roboport { .. } => n_roboports += 1,
            Role::Plain => {}
        }
    }

    let cfg = LayoutEvalConfig {
        robot_count: 2000.0,
        default_robot_fraction: 0.0,
        ..LayoutEvalConfig::default()
    };
    let full = evaluate_layout(&layout, &protos, &catalog, &recipes, &cfg).expect("full eval");
    let ctx = CompiledContext::build(&catalog, &protos, &recipes);
    let mut cg = CompiledGraph::rebuild_with_context(&layout, &protos, &ctx);
    cg.build_beacon_tile_index();
    let fast = cg.eval_cached();

    // Verify Blueprint round-trip.
    let bp = layout_to_blueprint(&layout, &protos, &recipes, "bench-150spm");
    let bp_str = encode_blueprint(&bp);
    let bp_dec = decode_blueprint(&bp_str).expect("decode bp");
    assert_eq!(bp_dec.entities.len(), layout.len());

    println!("=== 100x100 ~150 SPM Sample Stamp ===");
    println!(
        "Footprint: {}x{} ({} tiles) | Valid: {} | Violations: {:?}",
        layout.width,
        layout.height,
        layout.width * layout.height,
        full.is_geometrically_valid(),
        full.geometry.violations()
    );
    println!(
        "Entities: {} total (prod machines={}, labs={}, beacons={}, substations={}, roboports={}, other={})",
        layout.len(),
        n_machines,
        n_labs,
        n_beacons,
        n_subs,
        n_roboports,
        layout.len() - n_machines - n_labs - n_beacons - n_subs - n_roboports
    );
    println!(
        "Simplex LP SPM: {:.2} | CompiledGraph SPM: {:.2} | Power: {:.2} MW | Blueprint: {} bytes ({} entities)",
        full.analytical.spm,
        fast.spm,
        fast.power_mw,
        bp_str.len(),
        bp_dec.entities.len()
    );

    // 1. CPU geometry rebuild on compiled production graph.
    let mut rebuild_samples = Vec::with_capacity(9);
    for _ in 0..9 {
        let iters = 1_000usize;
        let t0 = Instant::now();
        let mut sink = 0.0f64;
        for _ in 0..iters {
            let g = CompiledGraph::rebuild_with_context(
                black_box(&layout),
                black_box(&protos),
                black_box(&ctx),
            );
            sink += g.base_dag_min1_spm;
        }
        black_box(sink);
        rebuild_samples.push(t0.elapsed().as_nanos() as f64 / iters as f64);
    }
    let rebuild_us = median_ns(rebuild_samples) / 1000.0;

    // 2. CPU cached production evaluation.
    let mut cached_samples = Vec::with_capacity(9);
    for _ in 0..9 {
        let iters = 200_000usize;
        let t0 = Instant::now();
        let mut sink = 0.0f64;
        for _ in 0..iters {
            let s = black_box(&cg).eval_cached();
            sink += s.spm + s.power_mw + s.ups_ms;
        }
        black_box(sink);
        cached_samples.push(t0.elapsed().as_nanos() as f64 / iters as f64);
    }
    let cached_ns = median_ns(cached_samples);

    // 3. CPU incremental assembler job swap.
    let mut swap_pairs = Vec::new();
    let non_lab: Vec<usize> = cg
        .machines
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.is_lab)
        .map(|(i, _)| i)
        .collect();
    for i in 0..non_lab.len() {
        for j in (i + 1)..non_lab.len() {
            let a = non_lab[i];
            let b = non_lab[j];
            if cg.machines[a].recipe_slot != cg.machines[b].recipe_slot {
                swap_pairs.push((a, b));
                if swap_pairs.len() >= 4096 {
                    break;
                }
            }
        }
        if swap_pairs.len() >= 4096 {
            break;
        }
    }
    let mut swap_samples = Vec::with_capacity(9);
    for _ in 0..9 {
        let reps = 50usize;
        let t0 = Instant::now();
        let mut sink = 0.0f64;
        for _ in 0..reps {
            for &(a, b) in &swap_pairs {
                let s = black_box(&cg).eval_swap_machine_recipes(black_box(a), black_box(b));
                sink += s.spm + s.power_mw + s.robot_tiles_per_set;
            }
        }
        black_box(sink);
        swap_samples.push(t0.elapsed().as_nanos() as f64 / (reps * swap_pairs.len()) as f64);
    }
    let swap_ns = median_ns(swap_samples);

    // 4. CPU incremental beacon mutation (non-empty nearby tiles).
    let mut beacon_edits = Vec::new();
    for by in 1..96 {
        for bx in 1..96 {
            let ti = (by * cg.width + bx) as usize;
            if cg.tile_offsets[ti + 1] > cg.tile_offsets[ti] {
                beacon_edits.push((bx, by, 1, 0.6, 1.2));
            }
        }
    }
    let mut beacon_samples = Vec::with_capacity(9);
    for _ in 0..9 {
        let reps = 50usize;
        let t0 = Instant::now();
        let mut sink = 0.0f64;
        for _ in 0..reps {
            for &(bx, by, dc, ds, dp) in &beacon_edits {
                let s = black_box(&cg).eval_beacon_mutation(
                    black_box(bx),
                    black_box(by),
                    dc,
                    ds,
                    dp,
                );
                sink += s.spm + s.power_mw + s.ups_ms;
            }
        }
        black_box(sink);
        beacon_samples.push(t0.elapsed().as_nanos() as f64 / (reps * beacon_edits.len()) as f64);
    }
    let beacon_ns = median_ns(beacon_samples);

    println!("\n=== Measured CPU Performance (M1 Pro, --release) ===");
    println!("CPU geometry rebuild on compiled production graph : {:8.2} us  (target <= 30 us)", rebuild_us);
    println!("CPU cached production evaluation                  : {:8.1} ns  (target <= 815 ns)", cached_ns);
    println!("CPU incremental assembler job swap                : {:8.1} ns  (target <= 359 ns)", swap_ns);
    println!("CPU incremental beacon mutation                   : {:8.1} ns  (target <= 67 ns)", beacon_ns);
}
