use rand::SeedableRng;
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

    let mut yard = g0.clone();
    yard.stations.truncate(1);
    yard.tracks.truncate(1);
    let before = (yard.stations[0].x, yard.tracks[0], yard.stations[0].kind);
    for _ in 0..200 {
        operators::mutate(&c, &mut yard, "station", None, None, &mut rng);
        operators::mutate(&c, &mut yard, "track", None, None, &mut rng);
        if yard.tracks.len() >= 2 && yard.stations.len() >= 2 {
            break;
        }
    }
    assert!(yard.tracks.len() >= 2 && yard.stations.len() >= 2, "a second track+station should appear");
    assert_ne!(before, (yard.stations[0].x, yard.tracks[0], yard.stations[0].kind));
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
