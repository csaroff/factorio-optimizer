//! Brute-force reference: recomputes every invariant from the raw IR with no
//! spatial index, no cached state and O(N^2) pair scans. It shares only the
//! geometric definitions (footprints, supply/zone rectangles) with the
//! incremental engine, so the differential tests check the bookkeeping.

use std::collections::HashMap;

use crate::layout::{EntityId, Layout};
use crate::proto::{Effect, Layer, ProtoTable, Role};
use crate::report::{
    beacon_rect, beacon_transmission, logistic_rect, supply_rect, wire_connected, zone_pair_violations, Report,
    ROBOPORT_ZONE_GAP,
};

pub fn recompute_from_scratch(protos: &ProtoTable, layout: &Layout) -> Report {
    let n = layout.slot_count();
    let ids: Vec<EntityId> = layout.ids().collect();
    let proto = |id: EntityId| protos.get(layout.proto(id));
    let rect = |id: EntityId| layout.rect(protos, id);
    let bounds = layout.bounds();
    let mut rep = Report {
        width: layout.width,
        height: layout.height,
        entities: ids.len() as u32,
        power_cover: vec![0; n],
        beacon_count: vec![0; n],
        beacon_effect: vec![Effect::default(); n],
        ..Default::default()
    };

    // Collision: count layers per tile.
    let mut tiles: HashMap<(i32, i32), (u32, u32)> = HashMap::new();
    for &id in &ids {
        let layer = proto(id).layer;
        if layer == Layer::None {
            continue;
        }
        for t in rect(id).tiles() {
            let c = tiles.entry(t).or_default();
            if layer == Layer::Object {
                c.0 += 1
            } else {
                c.1 += 1
            }
        }
    }
    for &(objects, rails) in tiles.values() {
        rep.occupied_tiles += 1;
        if objects >= 2 || (objects >= 1 && rails >= 1) {
            rep.conflict_tiles += 1;
        }
        if objects >= 1 {
            rep.overlap_excess += (objects - 1) as u64 + (rails > 0) as u64;
        }
    }

    // Bounds and rail grid.
    for &id in &ids {
        if !bounds.contains_rect(&rect(id)) {
            rep.out_of_bounds += 1;
        }
        if proto(id).grid == 2 {
            rep.rail_entities += 1;
            let (x, y) = layout.pos(id);
            if x % 2 != 0 || y % 2 != 0 {
                rep.rail_misaligned += 1;
            }
        }
    }

    // Internal power: only substations fully inside the stamp count.
    let subs: Vec<EntityId> = ids
        .iter()
        .copied()
        .filter(|&id| matches!(proto(id).role, Role::Substation { .. }) && bounds.contains_rect(&rect(id)))
        .collect();
    rep.internal_substations = subs.len() as u32;
    for &id in &ids {
        if !proto(id).powered {
            continue;
        }
        rep.powered_entities += 1;
        let r = rect(id);
        let cover = subs.iter().filter(|&&s| supply_rect(proto(s), rect(s)).unwrap().intersects(&r)).count() as u32;
        rep.power_cover[id as usize] = cover;
        if cover == 0 {
            rep.unpowered += 1;
        }
    }
    // Islands via union-find over all substation pairs.
    let mut parent: Vec<usize> = (0..subs.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for a in 0..subs.len() {
        for b in a + 1..subs.len() {
            if wire_connected(proto(subs[a]), rect(subs[a]), rect(subs[b])) {
                let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
                parent[ra] = rb;
            }
        }
    }
    rep.power_islands = (0..subs.len()).filter(|&i| find(&mut parent, i) == i).count() as u32;

    // Beacons.
    let beacons: Vec<EntityId> =
        ids.iter().copied().filter(|&id| matches!(proto(id).role, Role::Beacon { .. })).collect();
    for &id in &ids {
        if proto(id).role != Role::Machine {
            continue;
        }
        let r = rect(id);
        let mut eff = Effect::default();
        let mut count = 0;
        for &b in &beacons {
            if beacon_rect(proto(b), rect(b)).unwrap().intersects(&r) {
                count += 1;
                eff.add(&beacon_transmission(proto(b), layout.modules(b).iter(), &protos.modules));
            }
        }
        rep.beacon_count[id as usize] = count;
        rep.beacon_effect[id as usize] = eff;
        rep.beacon_links += count as u64;
        if count > 0 {
            rep.beaconed_machines += 1;
        }
    }

    // Roboport zones across every adjacent copy pair in the 2x2 tiling.
    let ports: Vec<EntityId> =
        ids.iter().copied().filter(|&id| matches!(proto(id).role, Role::Roboport { .. })).collect();
    for &a in &ports {
        for &b in &ports {
            let za = logistic_rect(proto(a), rect(a)).unwrap();
            let zb = logistic_rect(proto(b), rect(b)).unwrap();
            rep.roboport_zone_violations += zone_pair_violations(&za, &zb, layout.width, layout.height, ROBOPORT_ZONE_GAP);
        }
    }
    rep
}
