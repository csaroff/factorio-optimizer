//! Fluid connection analysis: port matching between neighbouring entities and
//! the non-mixing check over connected fluid systems.
//!
//! Two ports connect when each one's target tile is the other's tile and they
//! face opposite directions. Pipe-to-ground underground ports pair with the
//! nearest opposing underground port in line, within their max distance.
//! Fluid systems are the connected components of (entity, fluidbox) nodes; a
//! system mixes when its members carry two different assigned fluids.

use std::collections::HashMap;

use crate::geometry::{cardinal_vector, rotate_dir};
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

pub fn analyze_fluids(protos: &ProtoTable, layout: &Layout) -> FluidReport {
    // Index all non-underground ports by tile.
    let mut by_tile: HashMap<(i32, i32), Vec<(EntityId, WorldPort)>> = HashMap::new();
    let mut underground: Vec<(EntityId, WorldPort)> = Vec::new();
    for id in layout.ids() {
        for port in layout.fluid_ports(protos, id) {
            if port.underground.is_some() {
                underground.push((id, port));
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
    // Underground pairing: nearest facing partner in line within range.
    for &(id, a) in &underground {
        let (dx, dy) = cardinal_vector(a.dir);
        let max = a.underground.unwrap_or(0) as i32;
        let partner = underground
            .iter()
            .filter(|(other, b)| {
                *other != id && b.dir == rotate_dir(a.dir, 2) && {
                    let (ox, oy) = (b.tile.0 - a.tile.0, b.tile.1 - a.tile.1);
                    let k = ox * dx + oy * dy;
                    k >= 1 && k <= max && ox == k * dx && oy == k * dy
                }
            })
            .min_by_key(|(_, b)| (b.tile.0 - a.tile.0).abs() + (b.tile.1 - a.tile.1).abs());
        if let Some(&(other, b)) = partner {
            if id < other {
                connections.push(((id, a.fluidbox), (other, b.fluidbox)));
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
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for &(a, b) in &connections {
        let (ia, ib) = (node(a, &mut parent), node(b, &mut parent));
        let (ra, rb) = (find(&mut parent, ia), find(&mut parent, ib));
        parent[ra] = rb;
    }
    let mut fluids: HashMap<usize, Vec<FluidId>> = HashMap::new();
    for (&(id, fb), &i) in &index {
        let f = node_fluid(layout, id, fb);
        if f != NO_FLUID {
            let root = find(&mut parent, i);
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
