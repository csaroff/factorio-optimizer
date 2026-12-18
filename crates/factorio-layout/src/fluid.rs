//! Fluid connection analysis: port matching between neighbouring entities and
//! the non-mixing check over connected fluid systems.
//!
//! Two ports connect when each one's target tile is the other's tile and they
//! face opposite directions. Pipe-to-ground underground ports pair with the
//! nearest opposing underground port in line, within their max distance.
//! Fluid systems are the connected components of (entity, fluidbox) nodes; a
//! system mixes when its members carry two different assigned fluids.

use std::collections::{HashMap, HashSet};

use crate::geometry::{rotate_dir, Rect, EAST, NORTH, SOUTH, WEST};
use crate::layout::{EntityId, FluidId, Layout, NO_FLUID};
use crate::proto::{ProtoTable, WorldPort};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FluidReport {
    /// Matched port pairs `((entity, fluidbox), (entity, fluidbox))`.
    pub connections: Vec<((EntityId, u8), (EntityId, u8))>,
    /// Systems carrying more than one assigned fluid: the fluids found.
    pub mixed_systems: Vec<Vec<FluidId>>,
}

impl FluidReport {
    pub fn mixes(&self) -> bool {
        !self.mixed_systems.is_empty()
    }
}

/// True if `a` and `b` (world ports) face each other across a tile edge.
pub fn ports_connect(a: &WorldPort, b: &WorldPort) -> bool {
    a.underground.is_none()
        && b.underground.is_none()
        && a.target() == b.tile
        && b.target() == a.tile
        && rotate_dir(a.dir, 2) == b.dir
}

/// Fluid assignment for a node; pipes inherit from neighbours, so unassigned is fine.
fn node_fluid(layout: &Layout, id: EntityId, fluidbox: u8) -> FluidId {
    layout.fluids(id).get(fluidbox as usize).copied().unwrap_or(NO_FLUID)
}

/// Mutual-nearest one-to-one pairing for underground fluid ports.
///
/// Two underground ports pair iff they are collinear, face opposite directions,
/// lie within both ports' `max_distance`, and each is the other's nearest
/// reachable opposing port. Orthogonal underground ports do not obstruct.
fn pair_underground<K: Copy + Ord>(underground: &[(K, WorldPort)]) -> Vec<(K, K)> {
    // Bucket by line: horizontal lines (EAST/WEST) keyed by y, vertical lines (NORTH/SOUTH) by x.
    let mut horiz: HashMap<i32, Vec<(i32, usize)>> = HashMap::new();
    let mut vert: HashMap<i32, Vec<(i32, usize)>> = HashMap::new();
    for (idx, &(_, port)) in underground.iter().enumerate() {
        match port.dir {
            EAST | WEST => horiz.entry(port.tile.1).or_default().push((port.tile.0, idx)),
            NORTH | SOUTH => vert.entry(port.tile.0).or_default().push((port.tile.1, idx)),
            _ => {}
        }
    }

    let mut nearest: Vec<Option<usize>> = vec![None; underground.len()];
    let mut solve_line = |entries: &mut Vec<(i32, usize)>, pos_dir: u8, neg_dir: u8| {
        entries.sort_unstable_by_key(|&(pos, idx)| (pos, underground[idx].0));
        for i in 0..entries.len() {
            let (pos_a, idx_a) = entries[i];
            let port_a = underground[idx_a].1;
            let max_a = port_a.underground.unwrap_or(0) as i32;
            if port_a.dir == pos_dir {
                for &(pos_b, idx_b) in &entries[i + 1..] {
                    let dist = pos_b - pos_a;
                    if dist > max_a {
                        break;
                    }
                    if dist == 0 {
                        continue;
                    }
                    let port_b = underground[idx_b].1;
                    if port_b.dir == neg_dir && dist <= port_b.underground.unwrap_or(0) as i32 {
                        nearest[idx_a] = Some(idx_b);
                        break;
                    }
                }
            } else if port_a.dir == neg_dir {
                for &(pos_b, idx_b) in entries[..i].iter().rev() {
                    let dist = pos_a - pos_b;
                    if dist > max_a {
                        break;
                    }
                    if dist == 0 {
                        continue;
                    }
                    let port_b = underground[idx_b].1;
                    if port_b.dir == pos_dir && dist <= port_b.underground.unwrap_or(0) as i32 {
                        nearest[idx_a] = Some(idx_b);
                        break;
                    }
                }
            }
        }
    };

    for entries in horiz.values_mut() {
        solve_line(entries, EAST, WEST);
    }
    for entries in vert.values_mut() {
        solve_line(entries, SOUTH, NORTH);
    }

    let mut pairs = Vec::new();
    for (i, &partner) in nearest.iter().enumerate() {
        if let Some(j) = partner {
            if i < j && nearest[j] == Some(i) {
                let (a, b) = (underground[i].0, underground[j].0);
                pairs.push(if a < b { (a, b) } else { (b, a) });
            }
        }
    }
    pairs.sort_unstable();
    pairs
}

fn uf_find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

pub fn analyze_fluids(protos: &ProtoTable, layout: &Layout) -> FluidReport {
    // Index all non-underground ports by tile.
    let mut by_tile: HashMap<(i32, i32), Vec<(EntityId, WorldPort)>> = HashMap::new();
    let mut underground: Vec<((EntityId, u8), WorldPort)> = Vec::new();
    for id in layout.ids() {
        for port in layout.fluid_ports(protos, id) {
            if port.underground.is_some() {
                underground.push(((id, port.fluidbox), port));
            } else {
                by_tile.entry(port.tile).or_default().push((id, port));
            }
        }
    }

    let mut connections = Vec::new();
    let mut ids: Vec<EntityId> = layout.ids().collect();
    ids.sort_unstable();
    for &id in &ids {
        for a in layout.fluid_ports(protos, id).filter(|p| p.underground.is_none()) {
            if let Some(cands) = by_tile.get(&a.target()) {
                for &(other, b) in cands {
                    if id < other && ports_connect(&a, &b) {
                        connections.push(((id, a.fluidbox), (other, b.fluidbox)));
                    }
                }
            }
        }
    }
    // Underground pairing: mutual nearest opposing partner in line within range.
    connections.extend(pair_underground(&underground));

    // Factorio 2.0/2.1 merges same-direction fluidboxes on 1-input/1-output chemical
    // plants into one shared internal fluidbox: connect any fluidboxes on the same
    // entity carrying the exact same non-zero FluidId.
    for &id in &ids {
        let fl = layout.fluids(id);
        for fa in 0..fl.len() {
            if fl[fa] == NO_FLUID {
                continue;
            }
            for fb in (fa + 1)..fl.len() {
                if fl[fb] == fl[fa] {
                    connections.push(((id, fa as u8), (id, fb as u8)));
                }
            }
        }
    }

    // Union-find over (entity, fluidbox) nodes.
    let mut index: HashMap<(EntityId, u8), usize> = HashMap::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut node = |k: (EntityId, u8), parent: &mut Vec<usize>| {
        *index.entry(k).or_insert_with(|| {
            parent.push(parent.len());
            parent.len() - 1
        })
    };
    for &(a, b) in &connections {
        let (ia, ib) = (node(a, &mut parent), node(b, &mut parent));
        let (ra, rb) = (uf_find(&mut parent, ia), uf_find(&mut parent, ib));
        parent[ra] = rb;
    }
    let mut fluids: HashMap<usize, Vec<FluidId>> = HashMap::new();
    for (&(id, fb), &i) in &index {
        let f = node_fluid(layout, id, fb);
        if f != NO_FLUID {
            let root = uf_find(&mut parent, i);
            let v = fluids.entry(root).or_default();
            if !v.contains(&f) {
                v.push(f);
            }
        }
    }
    let mut mixed_systems: Vec<Vec<FluidId>> = fluids
        .into_values()
        .filter(|v| v.len() > 1)
        .map(|mut v| {
            v.sort_unstable();
            v
        })
        .collect();
    mixed_systems.sort();
    FluidReport { connections, mixed_systems }
}

/// Verify fluid topology across the full 2x2 tiled grid `[0, 2*W) x [0, 2*H)`.
///
/// Checks:
/// 1. Mutual nearest underground pipe pairing (strictly one-to-one, order-independent).
/// 2. No fluid mixing within a copy or across any 2x2 seam (surface or underground).
/// 3. Every connected component carrying an import fluid (`water` or `crude`) has
///    at least one unconnected surface socket whose target tile lies outside the
///    full 2x2 grid `[0, 2*W) x [0, 2*H)`.
pub fn verify_tiled_fluids(
    layout: &Layout,
    protos: &ProtoTable,
    water: FluidId,
    crude: FluidId,
) -> Result<(), String> {
    let (w, h) = (layout.width, layout.height);
    if w <= 0 || h <= 0 {
        return Err(format!("invalid stamp dimensions {w}x{h}"));
    }
    let full_w = w.checked_mul(2).ok_or_else(|| format!("stamp width {w} overflows 2x2 grid"))?;
    let full_h = h.checked_mul(2).ok_or_else(|| format!("stamp height {h} overflows 2x2 grid"))?;
    let full_grid = Rect::new(0, 0, full_w, full_h);

    type TiledNode = (u8, EntityId, u8);
    let copy_offsets: [(i32, i32); 4] = [(0, 0), (w, 0), (0, h), (w, h)];

    let mut ids: Vec<EntityId> = layout.ids().collect();
    ids.sort_unstable();

    let mut index: HashMap<TiledNode, usize> = HashMap::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut ensure_node = |k: TiledNode, parent: &mut Vec<usize>| {
        *index.entry(k).or_insert_with(|| {
            parent.push(parent.len());
            parent.len() - 1
        })
    };

    let mut surface: Vec<(TiledNode, WorldPort)> = Vec::new();
    let mut by_tile: HashMap<(i32, i32), Vec<(TiledNode, WorldPort)>> = HashMap::new();
    let mut underground: Vec<(TiledNode, WorldPort)> = Vec::new();
    let mut node_tile: HashMap<TiledNode, (i32, i32)> = HashMap::new();

    for (copy, &(ox, oy)) in copy_offsets.iter().enumerate() {
        let copy = copy as u8;
        for &id in &ids {
            // Register any labelled fluidbox even if it has no connected ports.
            for (fb, &f) in layout.fluids(id).iter().enumerate() {
                if f != NO_FLUID {
                    ensure_node((copy, id, fb as u8), &mut parent);
                }
            }
            for port in layout.fluid_ports(protos, id) {
                let shifted = WorldPort {
                    tile: (port.tile.0 + ox, port.tile.1 + oy),
                    dir: port.dir,
                    fluidbox: port.fluidbox,
                    underground: port.underground,
                };
                let key = (copy, id, port.fluidbox);
                ensure_node(key, &mut parent);
                node_tile.insert(key, shifted.tile);
                if shifted.underground.is_some() {
                    underground.push((key, shifted));
                } else {
                    surface.push((key, shifted));
                    by_tile.entry(shifted.tile).or_default().push((key, shifted));
                }
            }
        }
    }

    let mut outward_nodes: Vec<TiledNode> = Vec::new();
    for &(key_a, a) in &surface {
        let target = a.target();
        let mut connected = false;
        if let Some(cands) = by_tile.get(&target) {
            for &(key_b, b) in cands {
                if key_a != key_b && ports_connect(&a, &b) {
                    connected = true;
                    if key_a < key_b {
                        let ia = index[&key_a];
                        let ib = index[&key_b];
                        let (ra, rb) = (uf_find(&mut parent, ia), uf_find(&mut parent, ib));
                        parent[ra] = rb;
                    }
                }
            }
        }
        if !connected && !full_grid.contains_tile(target.0, target.1) {
            outward_nodes.push(key_a);
        }
    }

    for (key_a, key_b) in pair_underground(&underground) {
        let ia = index[&key_a];
        let ib = index[&key_b];
        let (ra, rb) = (uf_find(&mut parent, ia), uf_find(&mut parent, ib));
        parent[ra] = rb;
    }

    // Factorio 2.0/2.1 merges same-direction fluidboxes on 1-input/1-output chemical
    // plants into one shared internal fluidbox: union same-entity fluidboxes with the
    // same non-zero FluidId within each tiled copy.
    for copy in 0..4u8 {
        for &id in &ids {
            let fl = layout.fluids(id);
            for fa in 0..fl.len() {
                if fl[fa] == NO_FLUID {
                    continue;
                }
                for fb in (fa + 1)..fl.len() {
                    if fl[fb] == fl[fa] {
                        if let (Some(&ia), Some(&ib)) = (
                            index.get(&(copy, id, fa as u8)),
                            index.get(&(copy, id, fb as u8)),
                        ) {
                            let (ra, rb) = (uf_find(&mut parent, ia), uf_find(&mut parent, ib));
                            parent[ra] = rb;
                        }
                    }
                }
            }
        }
    }

    let mut comp_fluids: HashMap<usize, Vec<FluidId>> = HashMap::new();
    let mut comp_copies: HashMap<usize, u8> = HashMap::new();
    for (&(copy, id, fb), &i) in &index {
        let root = uf_find(&mut parent, i);
        *comp_copies.entry(root).or_insert(0) |= 1 << copy;
        let f = node_fluid(layout, id, fb);
        if f != NO_FLUID {
            let v = comp_fluids.entry(root).or_default();
            if !v.contains(&f) {
                v.push(f);
            }
        }
    }

    let mut comp_has_outward: HashSet<usize> = HashSet::new();
    for key in outward_nodes {
        let root = uf_find(&mut parent, index[&key]);
        comp_has_outward.insert(root);
    }

    // Bounding-box extent of every fluid component in the tiled grid. Factorio
    // 2.1's max_pipeline_extent is 320 tiles per axis.
    let mut comp_bounds: HashMap<usize, (i32, i32, i32, i32)> = HashMap::new();
    for (&key, &i) in &index {
        let Some(&(x, y)) = node_tile.get(&key) else { continue };
        let root = uf_find(&mut parent, i);
        let e = comp_bounds
            .entry(root)
            .or_insert((x, y, x, y));
        e.0 = e.0.min(x);
        e.1 = e.1.min(y);
        e.2 = e.2.max(x);
        e.3 = e.3.max(y);
    }

    let mut roots: Vec<usize> = comp_fluids.keys().copied().collect();
    roots.sort_unstable();
    // Pass 1: check fluid mixing across all components (intra-copy and cross-seam)
    // and enforce the 320-tile maximum pipeline extent.
    for &root in &roots {
        let fluids = comp_fluids.get_mut(&root).unwrap();
        fluids.sort_unstable();
        if fluids.len() > 1 {
            let copies = comp_copies.get(&root).copied().unwrap_or(0);
            return Err(format!(
                "fluid mixing in 2x2 tiled grid: component carries fluids {:?} (copies mask {copies:#06b})",
                fluids
            ));
        }
        if let Some(&(minx, miny, maxx, maxy)) = comp_bounds.get(&root) {
            let ex = maxx - minx;
            let ey = maxy - miny;
            if ex > 320 || ey > 320 {
                let copies = comp_copies.get(&root).copied().unwrap_or(0);
                return Err(format!(
                    "fluid pipeline extent {ex}x{ey} exceeds 320-tile limit (copies mask {copies:#06b})"
                ));
            }
        }
    }
    // Pass 2: every labelled import component must have an outward free surface socket
    // outside the full 2x2 grid.
    for &root in &roots {
        let f = comp_fluids[&root][0];
        if (f == water || f == crude) && !comp_has_outward.contains(&root) {
            let copies = comp_copies.get(&root).copied().unwrap_or(0);
            return Err(format!(
                "import fluid {f} component (copies mask {copies:#06b}) has no outward free surface socket outside {full_w}x{full_h} grid"
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::{EAST, NORTH, SOUTH, WEST};
    use crate::layout::EntitySpec;

    const WATER: FluidId = 1;
    const CRUDE: FluidId = 2;
    const PETRO: FluidId = 3;

    #[test]
    fn underground_mutual_nearest_rejects_double_claim_any_order() {
        // Bug #08: underground directions east, east, west at x=0, 3, 6.
        // Only (x=3, x=6) should pair; x=0 must never also claim x=6,
        // regardless of entity insertion order.
        let protos = ProtoTable::base_2_0();
        let ptg = protos.id("pipe-to-ground").unwrap();
        // pipe-to-ground with dir=WEST has underground port facing EAST;
        // dir=EAST has underground port facing WEST.
        let specs = [
            EntitySpec::new(ptg, 0, 0, WEST).with_fluid(0, WATER),
            EntitySpec::new(ptg, 3, 0, WEST).with_fluid(0, CRUDE),
            EntitySpec::new(ptg, 6, 0, EAST).with_fluid(0, CRUDE),
        ];

        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2], [0, 2, 1]] {
            let mut layout = Layout::new(10, 4);
            let mut ids = [0u32; 3];
            for &idx in &order {
                ids[idx] = layout.insert(&protos, specs[idx]).unwrap();
            }
            let rep = analyze_fluids(&protos, &layout);
            assert!(
                !rep.mixes(),
                "order {:?}: x=0 (water) must not pair with x=6 (crude), got connections {:?}",
                order,
                rep.connections
            );
            assert_eq!(rep.connections.len(), 1, "order {:?}: expected single pair (x=3, x=6)", order);
            let (a, b) = rep.connections[0];
            let pair = if a < b { (a, b) } else { (b, a) };
            let expected = if ids[1] < ids[2] {
                ((ids[1], 0), (ids[2], 0))
            } else {
                ((ids[2], 0), (ids[1], 0))
            };
            assert_eq!(pair, expected, "order {:?}: wrong underground pair", order);
        }
    }

    #[test]
    fn underground_mutual_nearest_blocks_jump_over_inner_pair() {
        let protos = ProtoTable::base_2_0();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(12, 4);
        let _outer_l = layout.insert(&protos, EntitySpec::new(ptg, 0, 0, WEST).with_fluid(0, WATER)).unwrap();
        let inner_l = layout.insert(&protos, EntitySpec::new(ptg, 3, 0, WEST).with_fluid(0, CRUDE)).unwrap();
        let inner_r = layout.insert(&protos, EntitySpec::new(ptg, 6, 0, EAST).with_fluid(0, CRUDE)).unwrap();
        let _outer_r = layout.insert(&protos, EntitySpec::new(ptg, 9, 0, EAST).with_fluid(0, WATER)).unwrap();

        let rep = analyze_fluids(&protos, &layout);
        assert!(!rep.mixes());
        assert_eq!(rep.connections, vec![((inner_l, 0), (inner_r, 0))]);
    }

    #[test]
    fn underground_orthogonal_crossing_does_not_obstruct() {
        let protos = ProtoTable::base_2_0();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(10, 10);
        let a = layout.insert(&protos, EntitySpec::new(ptg, 0, 3, WEST).with_fluid(0, WATER)).unwrap();
        let _cross = layout.insert(&protos, EntitySpec::new(ptg, 3, 3, NORTH).with_fluid(0, CRUDE)).unwrap();
        let b = layout.insert(&protos, EntitySpec::new(ptg, 6, 3, EAST).with_fluid(0, WATER)).unwrap();

        let rep = analyze_fluids(&protos, &layout);
        assert!(!rep.mixes());
        assert_eq!(rep.connections, vec![((a, 0), (b, 0))]);
    }

    #[test]
    fn tiled_seam_mixing_surface_pipes_rejected() {
        // Water on east edge meets crude on west edge across the horizontal seam.
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let mut layout = Layout::new(6, 6);
        layout.insert(&protos, EntitySpec::new(pipe, 5, 2, NORTH).with_fluid(0, WATER)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 0, 2, NORTH).with_fluid(0, CRUDE)).unwrap();

        assert!(!analyze_fluids(&protos, &layout).mixes());
        let err = verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("incompatible surface pipes across east/west seam must fail");
        assert!(err.contains("mix"), "unexpected error: {err}");
    }

    #[test]
    fn tiled_seam_mixing_underground_pipes_rejected() {
        // Underground port facing EAST near east edge pairs across the seam with
        // underground port facing WEST near west edge of the adjacent copy.
        let protos = ProtoTable::base_2_0();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(10, 6);
        // x=8 dir=WEST -> underground faces EAST; x=1 in next copy is x=11 dir=EAST -> underground faces WEST (dist 3).
        layout.insert(&protos, EntitySpec::new(ptg, 8, 2, WEST).with_fluid(0, WATER)).unwrap();
        layout.insert(&protos, EntitySpec::new(ptg, 1, 2, EAST).with_fluid(0, CRUDE)).unwrap();

        assert!(!analyze_fluids(&protos, &layout).mixes());
        let err = verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("incompatible underground pipes across seam must fail");
        assert!(err.contains("mix"), "unexpected error: {err}");
    }

    #[test]
    fn tiled_north_stub_only_leaves_bottom_copies_unsupplied() {
        // Bug #06: a north water stub at y=0 with no south connection at y=h-1
        // supplies only the top row of the 2x2 grid; bottom copies have no outward socket.
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let chem = protos.id("chemical-plant").unwrap();
        let mut layout = Layout::new(6, 6);
        layout.insert(&protos, EntitySpec::new(pipe, 2, 0, NORTH).with_fluid(0, WATER)).unwrap();
        layout.insert(&protos, EntitySpec::new(chem, 2, 1, NORTH).with_fluid(0, WATER)).unwrap();

        let err = verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("bottom copies lack outward water socket");
        assert!(err.contains("outward") || err.contains("socket") || err.contains("supply"), "unexpected error: {err}");

        // Extending the vertical water bus to the south edge connects top and bottom copies.
        for y in 1..6 {
            layout.insert(&protos, EntitySpec::new(pipe, 1, y, NORTH)).unwrap();
        }
        layout.insert(&protos, EntitySpec::new(pipe, 1, 0, NORTH)).unwrap();
        // Now (1,0) connects to (2,0) and runs all the way to (1,5), bridging copy (0,0) -> (0,1).
        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect("full north-south water bus should supply all 4 copies");
    }

    #[test]
    fn tiled_inward_facing_edge_pipe_to_ground_not_an_outward_socket() {
        // Bug #06: a pipe-to-ground on y=0 facing SOUTH has its surface port facing inward
        // and its underground port facing north. Underground ports cannot receive external supply.
        let protos = ProtoTable::base_2_0();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(6, 6);
        layout.insert(&protos, EntitySpec::new(ptg, 2, 0, SOUTH).with_fluid(0, WATER)).unwrap();

        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("edge pipe-to-ground with inward surface socket must not count as outward supply");
    }

    #[test]
    fn tiled_isolated_labelled_machine_import_rejected() {
        let protos = ProtoTable::base_2_0();
        let refinery = protos.id("oil-refinery").unwrap();
        let mut layout = Layout::new(10, 10);
        // Refinery in interior with crude labelled on fluidbox 1, no pipes connected.
        layout.insert(&protos, EntitySpec::new(refinery, 2, 2, NORTH).with_fluid(1, CRUDE)).unwrap();

        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("isolated refinery with crude import label must fail without outward socket");
    }

    #[test]
    fn tiled_internal_fluid_does_not_need_outward_socket() {
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let mut layout = Layout::new(10, 10);
        layout.insert(&protos, EntitySpec::new(pipe, 4, 4, NORTH).with_fluid(0, PETRO)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 5, 4, NORTH).with_fluid(0, PETRO)).unwrap();

        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect("internal produced fluid does not require an outward socket");
    }

    #[test]
    fn tiled_crude_and_water_both_supplied_without_mixing() {
        // Realistic crossing: vertical water bus at x=1 (y=0..8), horizontal crude bus
        // at y=4 (x=0..8) jumping over x=1 with underground pipes.
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(8, 8);

        for y in 0..8 {
            layout.insert(&protos, EntitySpec::new(pipe, 1, y, NORTH).with_fluid(0, WATER)).unwrap();
        }
        // Crude on y=4: (0,4) ptg WEST (surface WEST outward, ug EAST) -> (2,4) ptg EAST (ug WEST, surface EAST)
        layout.insert(&protos, EntitySpec::new(ptg, 0, 4, WEST).with_fluid(0, CRUDE)).unwrap();
        layout.insert(&protos, EntitySpec::new(ptg, 2, 4, EAST).with_fluid(0, CRUDE)).unwrap();
        for x in 3..8 {
            layout.insert(&protos, EntitySpec::new(pipe, x, 4, NORTH).with_fluid(0, CRUDE)).unwrap();
        }

        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect("crossing vertical water bus and horizontal crude bus should pass");
    }

    #[test]
    fn tiled_invalid_dimensions_rejected() {
        let protos = ProtoTable::base_2_0();
        let layout = Layout::new(0, 5);
        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("zero width layout must fail");
    }

    #[test]
    fn tiled_unlabelled_edge_pipes_mixing_across_north_south_seam_rejected() {
        // Unlabelled pipes on north/south edges bridge water (south) and petroleum (north)
        // across the vertical seam between copies (0,0) and (0,1).
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let mut layout = Layout::new(6, 6);
        // North edge y=0 unlabelled pipe connected to petroleum at (2, 1).
        layout.insert(&protos, EntitySpec::new(pipe, 2, 0, NORTH)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 2, 1, NORTH).with_fluid(0, PETRO)).unwrap();
        // South edge y=5 unlabelled pipe connected to water at (2, 4).
        layout.insert(&protos, EntitySpec::new(pipe, 2, 4, NORTH).with_fluid(0, WATER)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 2, 5, NORTH)).unwrap();

        assert!(!analyze_fluids(&protos, &layout).mixes());
        let err = verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect_err("unlabelled edge pipes bridging different fluids across north/south seam must fail");
        assert!(err.contains("mix"), "unexpected error: {err}");
    }

    #[test]
    fn tiled_cross_seam_underground_supplies_both_copies() {
        // Horizontal crude bus using an underground jump across the east/west seam.
        // Copy (0,0) gets an outward WEST socket at (0,3); Copy (1,0) has no outward
        // socket of its own (its (0,3) faces (9,3) inside the grid), so Copy (1,0)
        // must be supplied via the cross-seam underground pair (8,2) <-> (11,2).
        let protos = ProtoTable::base_2_0();
        let pipe = protos.id("pipe").unwrap();
        let ptg = protos.id("pipe-to-ground").unwrap();
        let mut layout = Layout::new(10, 6);

        layout.insert(&protos, EntitySpec::new(pipe, 0, 3, NORTH).with_fluid(0, CRUDE)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 1, 3, NORTH)).unwrap();
        layout.insert(&protos, EntitySpec::new(pipe, 2, 3, NORTH)).unwrap();
        // Horizontal run on y=2: (1,2) ptg EAST (ug WEST, surf EAST) -> (2..=7,2) pipes -> (8,2) ptg WEST (surf WEST, ug EAST).
        layout.insert(&protos, EntitySpec::new(ptg, 1, 2, EAST)).unwrap();
        for x in 2..=7 {
            layout.insert(&protos, EntitySpec::new(pipe, x, 2, NORTH)).unwrap();
        }
        layout.insert(&protos, EntitySpec::new(ptg, 8, 2, WEST)).unwrap();

        verify_tiled_fluids(&layout, &protos, WATER, CRUDE)
            .expect("cross-seam underground pair should supply right-column copies from left-column outward socket");
    }
}
