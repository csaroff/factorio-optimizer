use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::fluid::analyze_fluids;
use crate::geometry::{Rect, EAST, NORTH, SOUTH, WEST};
use crate::layout::{EntityId, EntitySpec, Modules};
use crate::proto::{world_port, ProtoTable};
use crate::report::received_beacon_effect;
use crate::{recompute_from_scratch, IncrementalLayout};

fn engine(w: i32, h: i32) -> IncrementalLayout {
    IncrementalLayout::new(ProtoTable::base_2_0(), w, h)
}

fn id(inc: &IncrementalLayout, name: &str) -> u16 {
    inc.protos().id(name).unwrap_or_else(|| panic!("no proto {name}"))
}

fn add(inc: &mut IncrementalLayout, name: &str, x: i32, y: i32) -> EntityId {
    let p = id(inc, name);
    inc.add(EntitySpec::new(p, x, y, NORTH)).unwrap()
}

/// Incremental state must equal the scratch recomputation exactly.
fn assert_consistent(inc: &mut IncrementalLayout) {
    let want = recompute_from_scratch(inc.protos(), inc.layout());
    assert_eq!(inc.report(), want);
}

// ---------------------------------------------------------------- power

#[test]
fn power_reaches_exactly_eight_tiles_past_the_substation() {
    let mut inc = engine(40, 40);
    // Substation at (10,10)-(12,12): supply box is [2, 20) on both axes.
    add(&mut inc, "substation", 10, 10);

    // An inserter on the last supplied column is powered...
    let edge = add(&mut inc, "inserter", 19, 10);
    assert_eq!(inc.power_cover(edge), 1);
    // ...one tile further is not.
    let outside = add(&mut inc, "inserter", 20, 10);
    assert_eq!(inc.power_cover(outside), 0);

    // A 3x3 machine only needs one tile inside the supply box.
    let grazing = add(&mut inc, "assembling-machine-3", 19, 15);
    assert_eq!(inc.power_cover(grazing), 1);
    inc.move_to(grazing, 20, 15).unwrap();
    assert_eq!(inc.power_cover(grazing), 0);

    assert_eq!(inc.unpowered(), 2);
    assert_consistent(&mut inc);
}

#[test]
fn substations_outside_the_stamp_never_count() {
    let mut inc = engine(20, 20);
    let m = add(&mut inc, "assembling-machine-3", 0, 0);
    // A substation hanging one tile past the edge would cover the machine in-game,
    // but external power cannot supply a stamp.
    let s = add(&mut inc, "substation", -1, 4);
    assert_eq!(inc.power_cover(m), 0);
    assert!(!inc.report().is_valid());

    // Pulling it fully inside makes it count.
    inc.move_to(s, 0, 4).unwrap();
    assert_eq!(inc.power_cover(m), 1);

    // Shrinking the stamp past the substation disconnects it again.
    inc.resize(20, 5).unwrap();
    assert_eq!(inc.power_cover(m), 0);
    inc.resize(20, 6).unwrap();
    assert_eq!(inc.power_cover(m), 1);
    assert_consistent(&mut inc);
}

#[test]
fn substation_wire_reach_splits_islands_past_18_tiles() {
    let mut inc = engine(60, 10);
    add(&mut inc, "substation", 0, 0);
    let b = add(&mut inc, "substation", 18, 0);
    assert_eq!(inc.power_islands(), 1);
    inc.move_to(b, 19, 0).unwrap();
    assert_eq!(inc.power_islands(), 2);
    // A third substation bridges them.
    add(&mut inc, "substation", 10, 4);
    assert_eq!(inc.power_islands(), 1);
    assert_consistent(&mut inc);
}

// ------------------------------------------------------------ roboports

#[test]
fn roboport_zones_need_one_tile_gap_across_every_tiling_edge() {
    // A centered roboport has a 50x50 orange zone. In a 2x2 tiling copies sit
    // W tiles apart, so zones are separated by W - 50 tiles.
    let mut inc = engine(50, 50);
    let r = add(&mut inc, "roboport", 23, 23);
    assert_eq!(inc.layout().rect(inc.protos(), r), Rect::new(23, 23, 4, 4));
    // Gap 0 on both axes (and diagonals touch at the corner): 4 violating shifts.
    assert_eq!(inc.roboport_zone_violations(), 4);

    // Gap 1 horizontally also clears both diagonals, leaving the vertical neighbour.
    inc.resize(51, 50).unwrap();
    assert_eq!(inc.roboport_zone_violations(), 1);

    inc.resize(51, 51).unwrap();
    assert_eq!(inc.roboport_zone_violations(), 0);
    assert_consistent(&mut inc);
}

#[test]
fn diagonal_neighbours_count_when_only_corners_meet() {
    // Two roboports placed so their zones clear each other's horizontal and
    // vertical copies but the diagonal copy's zone touches.
    let mut inc = engine(120, 120);
    let a = add(&mut inc, "roboport", 23, 23); // zone [0, 50)
    let b = add(&mut inc, "roboport", 83, 83); // zone [60, 110)
    // Copy of b shifted by (-W, +H) is at x [-60,-10), y [180,230): far away.
    // Copy of a shifted by (+W, +H) is [120,170): clear of b by 10.
    assert_eq!(inc.roboport_zone_violations(), 0);
    // Move b so its zone ends at x=119/y=119 then a's diagonal copy starts at 120:
    // gap 0 on the diagonal only.
    inc.move_to(b, 93, 93).unwrap(); // zone [70, 120)
    assert_eq!(inc.roboport_zone_violations(), 1, "diagonal (W,H) copy touches");
    inc.move_to(b, 92, 92).unwrap();
    assert_eq!(inc.roboport_zone_violations(), 0);
    let _ = a;
    assert_consistent(&mut inc);
}

// --------------------------------------------------------------- beacons

#[test]
fn beacon_reaches_three_tiles_past_its_edge() {
    let mut inc = engine(40, 40);
    let speed = inc.protos().module_id("speed-module-2").unwrap();
    let prod = inc.protos().module_id("productivity-module-2").unwrap();
    let b = inc.add(EntitySpec::new(id(&inc, "beacon"), 10, 10, NORTH).with_modules(&[speed, speed])).unwrap();
    // Beacon covers [10,13); supply box is [7, 16).
    let touching = add(&mut inc, "assembling-machine-3", 15, 10); // tiles 15..18: tile 15 inside
    let missing = add(&mut inc, "assembling-machine-3", 16, 14); // tiles 16..19: outside
    let diagonal = add(&mut inc, "chemical-plant", 4, 4); // tiles 4..7: corner (6,6) outside
    assert_eq!(inc.beacon_count(touching), 1);
    assert_eq!(inc.beacon_count(missing), 0);
    assert_eq!(inc.beacon_count(diagonal), 0);
    inc.move_to(diagonal, 5, 5).unwrap(); // corner tile (7,7) now inside
    assert_eq!(inc.beacon_count(diagonal), 1);

    // Two speed-2 at 1.5 effectivity: 2 * 0.3 * 1.5 = +90% speed, +180% consumption.
    let e = inc.beacon_effect(touching);
    assert_eq!((e.speed, e.consumption), (900_000, 1_800_000));
    let fx = received_beacon_effect(&e, 1);
    assert!((fx[0] - 0.9).abs() < 1e-12);

    // Productivity modules are not transmitted by beacons.
    inc.set_modules(b, Modules::from_slice(&[prod, speed])).unwrap();
    assert_eq!(inc.beacon_effect(touching).productivity, 0);
    assert_eq!(inc.beacon_effect(touching).speed, 450_000);
    assert_consistent(&mut inc);
}

#[test]
fn beacon_counts_follow_moves_and_rotations() {
    let mut inc = engine(40, 40);
    let r = add(&mut inc, "oil-refinery", 10, 10);
    let b = add(&mut inc, "beacon", 18, 10); // supply [15, 24): refinery spans [10,15): misses
    assert_eq!(inc.beacon_count(r), 0);
    inc.translate(b, -1, 0).unwrap();
    assert_eq!(inc.beacon_count(r), 1);
    inc.remove(b).unwrap();
    assert_eq!(inc.beacon_count(r), 0);
    assert_consistent(&mut inc);
}

// --------------------------------------------------------------- collision & rails

#[test]
fn collision_counts_and_rail_layering() {
    let mut inc = engine(20, 20);
    let a = add(&mut inc, "assembling-machine-3", 0, 0);
    add(&mut inc, "assembling-machine-3", 2, 2);
    assert_eq!(inc.occupied_tiles(), 17);
    assert_eq!(inc.conflict_tiles(), 1);
    inc.move_to(a, 5, 5).unwrap();
    assert_eq!(inc.conflict_tiles(), 0);

    // Rails may overlap rails, but not objects.
    add(&mut inc, "straight-rail", 10, 10);
    add(&mut inc, "curved-rail-a", 10, 10);
    assert_eq!(inc.conflict_tiles(), 0);
    add(&mut inc, "inserter", 11, 11);
    assert_eq!(inc.conflict_tiles(), 1);
    assert!(inc.placement_conflicts(id(&inc, "pipe"), 10, 12, NORTH));
    assert!(!inc.placement_conflicts(id(&inc, "pipe"), 0, 0, NORTH));
    assert_consistent(&mut inc);
}

#[test]
fn rails_require_even_stamp_and_even_grid() {
    let mut inc = engine(21, 20);
    let r = add(&mut inc, "straight-rail", 2, 2);
    let rep = inc.report();
    assert!(rep.rail_odd_dims());
    inc.resize(22, 20).unwrap();
    assert!(inc.report().is_valid(), "{:?}", inc.report().violations());
    inc.move_to(r, 3, 2).unwrap();
    assert_eq!(inc.report().rail_misaligned, 1);
    // Diagonal rail directions are legal, machines must be cardinal.
    inc.rotate(r, 2).unwrap();
    let m = add(&mut inc, "assembling-machine-3", 10, 10);
    assert!(inc.rotate(m, 2).is_err());
    assert_consistent(&mut inc);
}

#[test]
fn splitter_footprint_rotates() {
    let mut inc = engine(20, 20);
    let s = add(&mut inc, "splitter", 4, 4);
    assert_eq!(inc.layout().rect(inc.protos(), s), Rect::new(4, 4, 2, 1));
    inc.rotate(s, EAST).unwrap();
    assert_eq!(inc.layout().rect(inc.protos(), s), Rect::new(4, 4, 1, 2));
    assert_eq!(inc.layout().center(inc.protos(), s), (4.5, 5.0));
}

// --------------------------------------------------------------- fluids

#[test]
fn chemical_plant_ports_rotate_with_the_entity() {
    let protos = ProtoTable::base_2_0();
    let chem = protos.get(protos.id("chemical-plant").unwrap());
    // North-facing input 0 sits at the top-left tile, facing north.
    let p = world_port(chem, &chem.fluid_ports[0], 10, 10, NORTH);
    assert_eq!((p.tile, p.dir, p.target()), ((10, 10), NORTH, (10, 9)));
    // Rotated east, the top-left input swings to the top-right, facing east.
    let p = world_port(chem, &chem.fluid_ports[0], 10, 10, EAST);
    assert_eq!((p.tile, p.dir, p.target()), ((12, 10), EAST, (13, 10)));
    let p = world_port(chem, &chem.fluid_ports[0], 10, 10, SOUTH);
    assert_eq!((p.tile, p.dir), ((12, 12), SOUTH));
    let p = world_port(chem, &chem.fluid_ports[0], 10, 10, WEST);
    assert_eq!((p.tile, p.dir), ((10, 12), WEST));

    // Oil refinery is 5x5: south-edge input (1,4) facing east lands at (10, 11).
    let refinery = protos.get(protos.id("oil-refinery").unwrap());
    let p = world_port(refinery, &refinery.fluid_ports[0], 10, 10, EAST);
    assert_eq!((p.tile, p.dir), ((10, 11), WEST));
}

#[test]
fn pipes_joining_two_fluids_mix() {
    let mut inc = engine(20, 20);
    let pipe = id(&inc, "pipe");
    let chem = id(&inc, "chemical-plant");
    let (water, oil) = (1, 2);
    // Two chem plants side by side; their north inputs share one pipe run.
    inc.add(EntitySpec::new(chem, 0, 2, NORTH).with_fluid(0, water)).unwrap();
    inc.add(EntitySpec::new(chem, 4, 2, NORTH).with_fluid(0, oil)).unwrap();
    for x in 0..=4 {
        inc.add(EntitySpec::new(pipe, x, 1, NORTH)).unwrap();
    }
    let rep = analyze_fluids(inc.protos(), inc.layout());
    assert_eq!(rep.mixed_systems, vec![vec![water, oil]]);

    // Cutting the pipe between them separates the systems.
    let cut = inc.layout().ids().find(|&e| inc.layout().pos(e) == (2, 1)).unwrap();
    inc.remove(cut).unwrap();
    assert!(!analyze_fluids(inc.protos(), inc.layout()).mixes());

    // Pipes connect to every adjacent pipe, so re-adding one in the gap (even
    // when it is tagged with one of the fluids) merges the systems again.
    inc.add(EntitySpec::new(pipe, 2, 1, NORTH).with_fluid(0, oil)).unwrap();
    assert!(analyze_fluids(inc.protos(), inc.layout()).mixes());
}

#[test]
fn pipe_to_ground_pairs_within_range() {
    let mut inc = engine(30, 5);
    let ptg = id(&inc, "pipe-to-ground");
    // Underground port faces south on a north-facing pipe-to-ground; its partner
    // faces north (rotated 180) somewhere below.
    let a = inc.add(EntitySpec::new(ptg, 0, 0, NORTH).with_fluid(0, 1)).unwrap();
    let b = inc.add(EntitySpec::new(ptg, 0, 4, SOUTH).with_fluid(0, 2)).unwrap();
    let rep = analyze_fluids(inc.protos(), inc.layout());
    assert_eq!(rep.connections, vec![((a, 0), (b, 0))]);
    assert!(rep.mixes());
}

// ------------------------------------------------------------ IR export

#[test]
fn slots_are_reused_and_flat_export_is_dense() {
    let mut inc = engine(20, 20);
    let a = add(&mut inc, "beacon", 0, 0);
    let b = add(&mut inc, "lab", 5, 5);
    inc.remove(a).unwrap();
    let c = add(&mut inc, "substation", 10, 10);
    assert_eq!(c, a);
    let flat = inc.layout().to_flat(inc.protos());
    assert_eq!(flat.len(), 2);
    assert_eq!(std::mem::size_of_val(&flat[0]), 24);
    let rebuilt = IncrementalLayout::from_layout(ProtoTable::base_2_0(), inc.layout().clone()).unwrap();
    assert_eq!(rebuilt.layout().pos(b), (5, 5));
}

// --------------------------------------------------------------- fuzz

/// Random mutation sequence over a dense region that straddles the stamp edges,
/// so out-of-bounds substations, wraparound zones and overlaps all happen.
fn fuzz(seed: u64, steps: usize, check_every: usize) -> IncrementalLayout {
    let protos = ProtoTable::base_2_0();
    let names = [
        "assembling-machine-3",
        "oil-refinery",
        "chemical-plant",
        "electric-furnace",
        "lab",
        "beacon",
        "beacon",
        "substation",
        "substation",
        "roboport",
        "splitter",
        "inserter",
        "straight-rail",
        "curved-rail-b",
        "train-stop",
        "pipe",
        "locomotive",
    ];
    let kinds: Vec<u16> = names.iter().map(|n| protos.id(n).unwrap()).collect();
    let mods = [0u8, 1, 2];
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut inc = IncrementalLayout::new(protos, 40, 40);
    let mut live: Vec<EntityId> = Vec::new();
    let span = |rng: &mut ChaCha8Rng| rng.gen_range(-8..56);
    for step in 0..steps {
        let op = rng.gen_range(0..100);
        if live.is_empty() || op < 30 {
            let p = kinds[rng.gen_range(0..kinds.len())];
            let diag = inc.protos().get(p).allows_diagonal;
            let dir = if diag { rng.gen_range(0..16) } else { 4 * rng.gen_range(0..4) };
            let slots = inc.protos().get(p).module_slots as usize;
            let m: Vec<u8> = (0..rng.gen_range(0..=slots)).map(|_| mods[rng.gen_range(0..3)]).collect();
            let spec = EntitySpec::new(p, span(&mut rng), span(&mut rng), dir).with_modules(&m);
            live.push(inc.add(spec).unwrap());
        } else {
            let k = rng.gen_range(0..live.len());
            let e = live[k];
            match op {
                30..=44 => {
                    inc.remove(e).unwrap();
                    live.swap_remove(k);
                }
                45..=69 => {
                    let (dx, dy) = (rng.gen_range(-6..=6), rng.gen_range(-6..=6));
                    inc.translate(e, dx, dy).unwrap();
                }
                70..=79 => {
                    let x = span(&mut rng);
                    let y = span(&mut rng);
                    inc.move_to(e, x, y).unwrap();
                }
                80..=89 => {
                    let diag = inc.protos().get(inc.layout().proto(e)).allows_diagonal;
                    let dir = if diag { rng.gen_range(0..16) } else { 4 * rng.gen_range(0..4) };
                    inc.rotate(e, dir).unwrap();
                }
                90..=94 => {
                    let slots = inc.protos().get(inc.layout().proto(e)).module_slots as usize;
                    let m: Vec<u8> = (0..rng.gen_range(0..=slots)).map(|_| mods[rng.gen_range(0..3)]).collect();
                    inc.set_modules(e, Modules::from_slice(&m)).unwrap();
                }
                _ => {
                    let (w, h) = (rng.gen_range(20..70), rng.gen_range(20..70));
                    inc.resize(w, h).unwrap();
                }
            }
        }
        // Keep the population bounded so the brute-force reference stays quick.
        while live.len() > 60 {
            let e = live.swap_remove(rng.gen_range(0..live.len()));
            inc.remove(e).unwrap();
        }
        if step % check_every == 0 {
            let want = recompute_from_scratch(inc.protos(), inc.layout());
            let got = inc.report();
            assert_eq!(got, want, "seed {seed} diverged at step {step}");
        }
    }
    inc
}

#[test]
fn differential_fuzz_checks_every_step() {
    // 8 seeds x 2_000 steps = 16_000 mutations, each compared to a full recompute.
    for seed in 0..8 {
        fuzz(seed, 2_000, 1);
    }
}

#[test]
fn incremental_mutations_are_microsecond_scale() {
    // Not a hard benchmark; guards against accidental O(N) paths in move/rotate.
    let protos = ProtoTable::base_2_0();
    let mut inc = IncrementalLayout::new(protos, 400, 400);
    let am3 = id(&inc, "assembling-machine-3");
    let beacon = id(&inc, "beacon");
    let sub = id(&inc, "substation");
    let mut ids = Vec::new();
    for gy in 0..40 {
        for gx in 0..40 {
            let p = [am3, beacon, sub][(gx + gy) % 3];
            ids.push(inc.add(EntitySpec::new(p, gx as i32 * 10, gy as i32 * 10, NORTH)).unwrap());
        }
    }
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    let n = 200_000;
    let t = std::time::Instant::now();
    for _ in 0..n {
        let e = ids[rng.gen_range(0..ids.len())];
        inc.translate(e, rng.gen_range(-1..=1), rng.gen_range(-1..=1)).unwrap();
    }
    let per = t.elapsed().as_secs_f64() / n as f64 * 1e6;
    eprintln!("incremental move: {per:.3} us/op over {} entities", ids.len());
    assert_consistent(&mut inc);
    assert!(per < 50.0, "move too slow: {per} us");
}

