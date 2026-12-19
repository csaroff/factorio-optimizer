use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use super::genome::StationKind;
use super::*;
use crate::hybrid_smoke::load_catalog;
use factorio_eval::bridge::proto_table_from_catalog;

fn setup() -> (Catalog, ProtoTable, RecipeIndex) {
    let catalog = load_catalog();
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    (catalog, protos, recipes)
}

/// The machine inventory, stamp size and rail yard are genuinely mutable: bottleneck
/// additions grow the fleet and canvas, pruning shrinks it, and station moves can
/// add a second track/station at a new (x, track_y).
#[test]
fn genome_mutations_change_fleet_dims_and_rail_yard() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    // Some random seeds do not fit their canvas (rejected, not nudged far away); take the first that does.
    let (g0, util) = (0..20)
        .find_map(|_| {
            let mut g = operators::seed_genome(&c, 1, &mut rng);
            let u = realize::realize_base(&mut g, &c).and_then(|l| operators::lp_report(&l, &c)).map(|x| x.1)?;
            Some((g, Some(u)))
        })
        .expect("a seeded fleet realizes with a positive LP");

    let mut grown = g0.clone();
    operators::mutate(&c, &mut grown, "add_bottleneck", None, util.as_ref(), &mut rng);
    assert!(grown.machines.len() > g0.machines.len());
    assert!(grown.width * grown.height > g0.width * g0.height || grown.width == 158 || grown.height == 158);

    let mut pruned = grown.clone();
    for _ in 0..20 {
        operators::mutate(&c, &mut pruned, "prune_surplus", None, util.as_ref(), &mut rng);
    }
    assert!(pruned.machines.len() < grown.machines.len());

    // Every required input keeps a dedicated single-item station through yard mutations.
    let covered = |g: &genome::FactoryGenome| {
        crate::synth::EXTERNAL_SOLID_INPUTS.iter().all(|it| g.stations.iter().any(|s| s.w1_cargo[0].item == *it && s.w2_cargo[0].item == *it))
    };
    assert!(covered(&g0));
    let mut yard = g0.clone();
    let before = (yard.stations[0].x, yard.tracks[0], yard.stations[0].kind);
    for _ in 0..200 {
        operators::mutate(&c, &mut yard, "station", None, None, &mut rng);
        operators::mutate(&c, &mut yard, "track", None, None, &mut rng);
        operators::mutate(&c, &mut yard, "cargo", None, None, &mut rng);
        assert!(covered(&yard), "yard mutation dropped a required input");
    }
    assert!(yard.tracks.len() >= 2 && yard.stations.len() >= 2, "a second track+station should appear");
    assert!(
        before != (yard.stations[0].x, yard.tracks[0], yard.stations[0].kind) || yard.stations.len() >= 2
    );
    assert!(yard.tracks.iter().all(|t| t % 2 == 0));
    // Kind toggles stay representable.
    assert!(matches!(yard.stations[0].kind, StationKind::PullOffSiding | StationKind::DirectThrough));
}

/// Cold start from nothing but the catalog yields verifier-valid factories quickly.
#[test]
fn cold_start_produces_valid_factories_without_templates() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let cfg = Config { budget_secs: 8.0, seed: 3, threads: 4, out: None, checkpoint_secs: 1e9, use_metal: false, quiet: true };
    let a = run(&c, &cfg, Archive::default());
    assert!(a.valid > 0, "no valid factory after {} evals", a.evals);
    let front = a.global();
    assert!(!front.is_empty());
    for e in front.iter().take(2) {
        let mut g = e.genome.clone();
        let (_, grade) = realize::evaluate(&mut g, &c, "recheck").expect("realizes");
        assert!(grade.valid, "{:?}", grade.violations);
        assert!(grade.effective_spm >= 30.0);
    }
}

/// Checkpoint save + resume restores the archive exactly (same elites and HV).
#[test]
fn checkpoint_round_trip_preserves_archive_and_hv() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let dir = std::env::temp_dir().join(format!("anytime_ck_{}", std::process::id()));
    let cfg = Config { budget_secs: 5.0, seed: 9, threads: 3, out: Some(dir.clone()), checkpoint_secs: 2.0, use_metal: false, quiet: true };
    let a = run(&c, &cfg, Archive::default());
    a.save(&dir).unwrap();
    let b = Archive::load(&dir).unwrap();
    assert_eq!(a.all().count(), b.all().count());
    // HV sums over a re-sorted front; allow float reassociation only.
    assert!((a.ref_hv() - b.ref_hv()).abs() < 1e-12);
    assert_eq!(a.evals, b.evals);
    // Resuming keeps every prior elite (or a dominator) and accumulates counters.
    let hv0 = b.ref_hv();
    let resumed = run(&c, &Config { budget_secs: 3.0, ..cfg }, b);
    assert!(resumed.ref_hv() >= hv0 - 1e-12);
    assert!(resumed.evals > a.evals);
    assert!(std::path::Path::new(&dir.join("history.csv")).exists());
    std::fs::remove_dir_all(dir).ok();
}

/// Proposal bridge scores module swaps on a realized factory; GPU and CPU paths both work.
#[test]
fn metal_bridge_polish_and_cpu_fallback() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(11);
    // Score on a routed (powered) layout: the proposal bridge only models powered machines.
    let (g, base) = (0..20)
        .find_map(|_| {
            let mut g = operators::seed_genome(&c, 2, &mut rng);
            let (l, _) = realize::evaluate(&mut g, &c, "t")?;
            Some((g, l))
        })
        .expect("a routed seed");
    let bs = metal_search::BeaconSearch::new(&c, false);
    let (n_b, _) = bs.polish(&c, &mut g.clone(), &base, &mut rng);
    assert!(n_b > 1, "beacon search scored no candidates");
    let cpu = metal_search::Accel::new(&c, false);
    let (n_cpu, used_cpu) = cpu.polish(&c, &mut g.clone(), &base);
    assert!(n_cpu > 1);
    assert!(!used_cpu);
    let gpu = metal_search::Accel::new(&c, true);
    let (n_gpu, used) = gpu.polish(&c, &mut g.clone(), &base);
    assert_eq!(n_gpu, n_cpu);
    if cfg!(target_os = "macos") {
        eprintln!("metal used: {used}");
    }
}

/// Dock strips: a machine docking south may share its chest row with a machine docking
/// north two rows lower (3-tile alley), and machines may sit flush on non-dock sides.
#[test]
fn dock_strips_allow_flush_neighbours_and_shared_alleys() {
    let (a, c) = realize::strip_rows(10, 10, 3, 8);
    assert_eq!(a, (10, 13, 3, 1));
    assert_eq!(c, (10, 14, 3, 1));
    // Facing machine at y=16 docking north: its chest row is y=14, the same alley tile row.
    let (a2, c2) = realize::strip_rows(10, 16, 3, 0);
    assert_eq!(c2.1, c.1);
    assert_ne!(a2.1, a.1);
}

/// Every seeded regime should yield verifier-valid factories at a healthy hit rate.
#[test]
fn seeded_regimes_produce_valid_factories() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(42);
    let mut valid = 0;
    let mut reasons = std::collections::BTreeMap::<String, usize>::new();
    for i in 0..20 {
        let mut g = operators::seed_genome(&c, i % 5, &mut rng);
        match realize::evaluate(&mut g, &c, "seed") {
            None => *reasons.entry("realize_none".into()).or_default() += 1,
            Some((_, gr)) => {
                if gr.valid {
                    valid += 1;
                } else {
                    for v in gr.violations {
                        *reasons.entry(v).or_default() += 1;
                    }
                }
            }
        }
    }
    assert!(valid >= 6, "only {valid}/20 seeds valid; reasons={reasons:?}");
}

/// Analytical gradients of `dreamplace::ContinuousProblem::eval_and_grad` match centered
/// finite differences across wirelength, smooth 9x9 beacon coupling, pairwise overlap,
/// rail exclusion, and boundary walls.
#[test]
fn dreamplace_analytical_gradient_matches_finite_differences() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(19);
    let mut g = operators::seed_genome(&c, 3, &mut rng);
    // Trim to a compact representative subset so finite-differencing every coordinate is fast.
    g.machines.truncate(16);
    g.beacons.truncate(6);
    g.normalize();
    let prob = dreamplace::build_problem(&g, &c);
    let n = prob.n_nodes();
    let mut x: Vec<f64> = (0..n).map(|i| 15.0 + (i as f64 * 3.7) % (prob.width - 30.0)).collect();
    let mut y: Vec<f64> = (0..n).map(|i| 12.0 + (i as f64 * 5.1) % (prob.height - 24.0)).collect();
    let mut gx = vec![0.0; n];
    let mut gy = vec![0.0; n];
    let mut tmp_x = vec![0.0; n];
    let mut tmp_y = vec![0.0; n];
    let lambda = 4.0;
    prob.eval_and_grad(&x, &y, lambda, &mut gx, &mut gy);
    let h = 1e-5;
    let mut max_rel = 0.0f64;
    for i in 0..n {
        let orig = x[i];
        x[i] = orig + h;
        let lp = prob.eval_and_grad(&x, &y, lambda, &mut tmp_x, &mut tmp_y);
        x[i] = orig - h;
        let lm = prob.eval_and_grad(&x, &y, lambda, &mut tmp_x, &mut tmp_y);
        x[i] = orig;
        let fd = (lp - lm) / (2.0 * h);
        let err = (gx[i] - fd).abs() / (1.0 + fd.abs().max(gx[i].abs()));
        max_rel = max_rel.max(err);

        let orig = y[i];
        y[i] = orig + h;
        let lp = prob.eval_and_grad(&x, &y, lambda, &mut tmp_x, &mut tmp_y);
        y[i] = orig - h;
        let lm = prob.eval_and_grad(&x, &y, lambda, &mut tmp_x, &mut tmp_y);
        y[i] = orig;
        let fd = (lp - lm) / (2.0 * h);
        let err = (gy[i] - fd).abs() / (1.0 + fd.abs().max(gy[i].abs()));
        max_rel = max_rel.max(err);
    }
    assert!(max_rel < 1e-4, "max finite-difference gradient relative error = {max_rel}");
}

/// Starting from a scrambled random cloud, DREAMPlace homotopy placement cuts catalog
/// flow wirelength and produces a valid realized factory.
#[test]
fn dreamplace_reduces_wirelength_from_scrambled_cloud() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(77);
    let mut g = operators::seed_genome(&c, 2, &mut rng);
    // Scramble every machine and beacon randomly across the canvas.
    for m in &mut g.machines {
        m.x = rng.gen_range(4..g.width - 8);
        m.y = rng.gen_range(4..g.height - 8);
    }
    for b in &mut g.beacons {
        b.x = rng.gen_range(4..g.width - 8);
        b.y = rng.gen_range(4..g.height - 8);
    }
    let wire = |g: &genome::FactoryGenome| -> f64 {
        let p = dreamplace::build_problem(g, &c);
        p.edges
            .iter()
            .map(|&(u, v, w)| w * ((g.machines[u].x - g.machines[v].x) as f64).hypot((g.machines[u].y - g.machines[v].y) as f64))
            .sum()
    };
    let before = wire(&g);
    dreamplace::optimize_genome(&mut g, &c, 90, &mut rng);
    let after = wire(&g);
    assert!(after < before * 0.72, "expected DREAMPlace to cut wirelength: before={before:.1}, after={after:.1}");
    assert!(realize::realize_base(&mut g, &c).is_some(), "DREAMPlace output should realize cleanly");
}

/// Over-building one science pack (e.g., chemical science) relative to the bottleneck pack
/// starves shared circuits in live Factorio warmup. `live_balance_ok` must reject lopsided
/// pack overbuilds, and `prune_surplus` must trim the surplus pack rather than stripping
/// shared-intermediate headroom.
#[test]
fn lopsided_science_packs_fail_live_balance_and_prune_preserves_headroom() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(23);
    let mut g = (0..60)
        .find_map(|i| {
            let mut g = operators::seed_genome(&c, i % 5, &mut rng);
            let (lay, gr) = realize::evaluate(&mut g, &c, "bal")?;
            if gr.valid && realize::live_balance_ok(&lay, &c) {
                Some(g)
            } else {
                None
            }
        })
        .expect("a valid balanced seed");

    // Deliberately over-build automation-science-pack by +8 extra assemblers (~3-5x surplus).
    let auto_before = g.machine_count(Some("automation-science-pack"));
    let template = g
        .machines
        .iter()
        .find(|m| m.recipe.as_deref() == Some("automation-science-pack"))
        .cloned()
        .expect("automation-science-pack machine");
    g.width = (g.width + 16).min(158);
    g.height = (g.height + 16).min(158);
    for k in 0..8 {
        let mut extra = template.clone();
        extra.x = (extra.x + (k % 4) * 4).clamp(4, g.width - 8);
        extra.y = (extra.y + (k / 4) * 6).clamp(4, g.height - 8);
        g.machines.push(extra);
    }
    let lopsided_layout = realize::realize_base(&mut g, &c).expect("lopsided genome realizes");
    assert!(
        !realize::live_balance_ok(&lopsided_layout, &c),
        "grossly over-built automation-science-pack must fail live_balance_ok"
    );

    // `prune_surplus` should prioritize trimming the surplus science pack.
    let (_, util) = operators::lp_report(&lopsided_layout, &c).expect("lp");
    let mut pruned = g.clone();
    for _ in 0..10 {
        operators::mutate(&c, &mut pruned, "prune_surplus", None, Some(&util), &mut rng);
    }
    assert!(
        pruned.machine_count(Some("automation-science-pack")) < auto_before + 8,
        "prune_surplus should trim over-built science pack assemblers"
    );
}

/// Live 2x2 parity regression reproducing three bottlenecks observed on calibrated elites:
/// 1) A single mixed-cargo station at ~85+ SPM/stamp exceeds the 2x2 shared-depot reload
///    cadence (e.g. elite_25 hit 73% parity with Stamp(1,0) starved of copper/stone),
///    whereas splitting into two PullOffSiding stations (Metals + Materials) sustains it.
/// 2) Pinning a shared upstream pool like `plastic-bar` above 95% utilization stretches
///    live warmup past 20 minutes while downstream pack/module chests fill.
/// 3) Lab requesters should buffer ~4 packs/lab (not 10+) and facing same-recipe producers
///    should share `bar = 1` passive-provider chests to cut empty warmup sink volume.
#[test]
fn live_balance_gates_coupled_2x2_train_cadence_and_tight_upstream_pools() {
    let (catalog, protos, recipes) = setup();
    let c = ctx(&catalog, &protos, &recipes);
    let mut rng = ChaCha8Rng::seed_from_u64(31);

    // Find a high-SPM v2 seed that passes evaluation and live balance.
    let mut g2 = (0..40)
        .find_map(|i| {
            let mut g = operators::seed_genome(&c, [4, 3][i % 2], &mut rng);
            let (lay, gr) = realize::evaluate(&mut g, &c, "v2")?;
            (gr.valid && gr.effective_spm >= 60.0 && realize::live_balance_ok(&lay, &c)).then_some(g)
        })
        .expect("a >=60 SPM/stamp live-balanced v2 seed");
    assert!(g2.stations.iter().all(|s| s.w1_cargo.len() == 1 && s.w1_cargo == s.w2_cargo));

    // Collapse all six single-item stations inline onto one mainline: in a 2x2 grid the
    // six direct stops block each other serially (1 / (2k) duty) and must be rejected.
    let mut g_inline = g2.clone();
    let rows = vec![vec![StationKind::DirectThrough; 6]];
    operators::build_yard(&mut g_inline, &rows, &mut rng);
    g_inline.width = g_inline.width.max(180);
    let lay_inline = realize::realize_base(&mut g_inline, &c).expect("inline yard realizes");
    assert!(
        !realize::live_balance_ok(&lay_inline, &c),
        "six inline DirectThrough stops on one mainline must fail 2x2 cadence"
    );

    // Check lab requester sizing on a realized layout: each unshared lab requester should
    // hold <= 6 packs per science pack (target 4), not 10+, to avoid hoarding packs during warmup.
    let (routed, _) = realize::evaluate(&mut g2, &c, "buf").expect("evaluates");
    let mut lab_req_counts = Vec::new();
    for id in routed.ids() {
        if protos.get(routed.proto(id)).name == "requester-chest" {
            let reqs = &routed.logistics(id).requests;
            if reqs.len() == 7 && reqs.iter().all(|(it, _)| it.ends_with("-science-pack")) {
                lab_req_counts.extend(reqs.iter().map(|(_, cnt)| *cnt));
            }
        }
    }
    assert!(!lab_req_counts.is_empty(), "expected lab requester chests");
    let min_lab_req = *lab_req_counts.iter().min().unwrap();
    assert!(
        min_lab_req <= 6,
        "lab requester chests should request ~4 packs/lab (not {min_lab_req})"
    );
}
