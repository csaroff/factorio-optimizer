use std::collections::BTreeMap;

use super::*;
use crate::router::{inserter_pickup_drop, inserter_throughput_ips};

/// The harness runs real automatic eastbound 1-2 trains along edge-to-edge
/// through-rails connecting adjacent 2x2 tiled stamps. Rails overlap wagon
/// footprints by design; validate them independently of object collisions.
pub(super) fn check_imports(layout: &Layout, protos: &ProtoTable, recipes: &RecipeIndex) -> Result<(), String> {
    let mut rails = HashSet::new();
    let mut curved_rails = Vec::new();
    let mut signals = Vec::new();
    let mut stops = Vec::new();
    let mut wagons = HashMap::new();
    let mut manifest = HashSet::new();
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        let settings = layout.logistics(id);
        if (!settings.cargo.is_empty() && name != "cargo-wagon")
            || (settings.robots > 0 && name != "roboport") || settings.robots > 350
            || (!settings.requests.is_empty() && !matches!(name, "requester-chest" | "buffer-chest"))
            || settings.requests.iter().any(|(_, n)| *n < 2)
            || (settings.bar == Some(0)
                && matches!(
                    name,
                    "passive-provider-chest"
                        | "active-provider-chest"
                        | "requester-chest"
                        | "buffer-chest"
                        | "storage-chest"
                ))
            || settings.filters.len() > 5 {
            return Err(format!("invalid_logistics:{id}"));
        }
        let pos = layout.pos(id);
        match name {
            "straight-rail" if layout.dir(id) == 4 => {
                if !rails.insert(pos) {return Err("duplicate_rail".into());}
            }
            "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" => {
                curved_rails.push((name, pos.0, pos.1, layout.dir(id)));
            }
            "rail-signal" | "rail-chain-signal" => {
                signals.push((pos.0, pos.1, layout.dir(id)));
            }
            "train-stop" => {
                if layout.dir(id) != 4 || settings.station.as_deref().unwrap_or_default().is_empty() {
                    return Err("invalid_train_stop".into());
                }
                stops.push(pos);
            }
            "cargo-wagon" => {
                if layout.dir(id) != 4 || wagons.insert(pos,id).is_some() || settings.cargo.is_empty() {
                    return Err("invalid_wagon".into());
                }
                // v2 contract: every wagon is dedicated to exactly one item.
                if settings.cargo.len() != 1 {
                    return Err(format!("mixed_cargo_wagon:{id}"));
                }
                let mut items = HashSet::new();
                for (item, count) in &settings.cargo {
                    if !EXTERNAL_SOLID_INPUTS.contains(&item.as_str())
                        || !(1..=100).contains(count)
                        || *count < 16
                        || !items.insert(item)
                    {
                        return Err(format!("invalid_wagon_manifest:{item}"));
                    }
                    manifest.insert(item.as_str());
                }
            }
            _ => {}
        }
    }
    if stops.is_empty() || manifest.len() != EXTERNAL_SOLID_INPUTS.len() {
        return Err("missing_train_imports".into());
    }
    if layout.width % 2 != 0 {
        return Err("odd_width_for_through_rail".into());
    }
    let has_full_through_row = |row_y: i32| -> bool {
        (0..layout.width).step_by(2).all(|rx| rails.contains(&(rx, row_y)))
    };
    for (x, y) in stops {
        let ry = y - 2;
        if x < 22 || x > layout.width - 4 {
            return Err("train_stop_too_close_to_stamp_edge".into());
        }
        // Every station must have straight-rail underneath the parked 1-2 consist.
        if (0..=22).step_by(2).any(|offset| !rails.contains(&(x - offset, ry))) {
            return Err("incomplete_train_track".into());
        }
        // Real trains must be able to enter from the west edge and depart out
        // the east edge across every 2x2 tiled copy: either directly on `ry`, or
        // via a curved pull-off siding branching off an unbroken edge-to-edge
        // mainline at `ry - 6` (or `ry + 6`).
        // Walk the rail graph level by level: a siding row reaches the next row
        // 6 tiles away only through a split curve west of the consist and a
        // merge curve east of the stop, so stacked ladders (`ry ± 6k`) resolve to
        // their feeding mainline while dead-end stubs never do.
        let bracketed = |row_y: i32| {
            curved_rails.iter().any(|&(n, cx, cy, _)| n == "curved-rail-a" && cy == row_y && cx < x - 20)
                && curved_rails.iter().any(|&(n, cx, cy, _)| n == "curved-rail-a" && cy == row_y && cx > x)
        };
        let mut reached = has_full_through_row(ry);
        let mut seen = HashSet::from([ry]);
        let mut frontier = vec![ry];
        while !reached {
            let Some(row) = frontier.pop() else { break };
            for next in [row - 6, row + 6] {
                if seen.len() > 16 || !seen.insert(next) || !bracketed(next) {
                    continue;
                }
                if has_full_through_row(next) {
                    reached = true;
                    break;
                }
                frontier.push(next);
            }
        }
        if !reached {
            return Err("incomplete_through_rail".into());
        }
        // Right-hand side of an eastbound track is south (y = ry + 2 = stop y)
        // with signal facing WEST (dir = 12) toward approaching eastbound trains.
        let has_rear_sig = signals
            .iter()
            .any(|&(sx, sy, sdir)| sy == y && sdir == 12 && sx <= x - 21);
        let has_exit_sig = signals
            .iter()
            .any(|&(sx, sy, sdir)| sy == y && sdir == 12 && sx >= x + 2);
        if !has_rear_sig || !has_exit_sig {
            return Err("missing_through_rail_signals".into());
        }
        // Reject reverse-facing signals on the north side of the eastbound track
        // that would turn a one-way through-line into a deadlocked two-way block.
        if signals
            .iter()
            .any(|&(_, sy, sdir)| sy == ry - 1 && sdir == 4)
        {
            return Err("reverse_rail_signal_on_eastbound_track".into());
        }
        let mut station_item: Option<&str> = None;
        for dx in [12, 19] {
            let Some(wid) = wagons.remove(&(x - dx, ry)) else {
                return Err("missing_station_wagon".into());
            };
            let item = layout.logistics(wid).cargo[0].0.as_str();
            match station_item {
                Some(prev) if prev != item => return Err("mixed_cargo_station".into()),
                _ => station_item = Some(item),
            }
        }
    }
    if !wagons.is_empty() {return Err("unserviced_wagon".into());}
    // A requester/buffer chest must request enough of each connected consumer
    // recipe's ingredient to actually craft a cycle (and at least 2 items).
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        if !matches!(name, "requester-chest" | "buffer-chest") {
            continue;
        }
        let settings = layout.logistics(id);
        if settings.requests.is_empty() {
            continue;
        }
        for (item, count) in &settings.requests {
            let mut required = if item.ends_with("science-pack") { 2u32 } else { 2u32 };
            for arm in layout.ids() {
                let aname = protos.get(layout.proto(arm)).name.as_str();
                if !matches!(aname, "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter") {
                    continue;
                }
                let (ax, ay) = layout.pos(arm);
                let (pick, drop) = inserter_pickup_drop(aname, ax, ay, layout.dir(arm));
                if !layout.rect(protos, id).contains_tile(pick.0, pick.1) {
                    continue;
                }
                let Some(machine) = layout.ids().find(|&mid| {
                    layout.rect(protos, mid).contains_tile(drop.0, drop.1)
                        && protos.get(layout.proto(mid)).role == Role::Machine
                }) else {
                    continue;
                };
                if let Some(rdef) = layout.recipe(machine).and_then(|rid| recipes.get(rid)) {
                    for (ing, amount) in &rdef.ingredients {
                        if ing == item {
                            required = required.max(amount.ceil() as u32);
                        }
                    }
                }
            }
            if *count < required {
                return Err(format!("requester_count_too_small:{item}:{count}<{required}"));
            }
        }
    }
    Ok(())
}

/// Mirror `control.lua::allocate_wagon_slots` (40 slots allocated proportionally
/// to blueprint cargo weights, minimum 1 slot per manifested item).
fn allocate_wagon_slots(cargo: &[(String, u32)]) -> Vec<(&str, u32)> {
    if cargo.is_empty() {
        return Vec::new();
    }
    let total_slots = 40u32;
    let sum_w: u64 = cargo.iter().map(|(_, w)| (*w).max(1) as u64).sum();
    let mut out: Vec<(&str, u32)> = cargo
        .iter()
        .map(|(name, w)| {
            let slots = ((total_slots as u64 * (*w).max(1) as u64) / sum_w).max(1) as u32;
            (name.as_str(), slots)
        })
        .collect();
    let mut used: u32 = out.iter().map(|(_, s)| *s).sum();
    while used > total_slots {
        let Some((idx, _)) = out.iter().enumerate().max_by_key(|(_, (_, s))| *s) else {
            break;
        };
        if out[idx].1 <= 1 {
            break;
        }
        out[idx].1 -= 1;
        used -= 1;
    }
    let mut idx = 0usize;
    while used < total_slots && !out.is_empty() {
        out[idx].1 += 1;
        used += 1;
        idx = (idx + 1) % out.len();
    }
    out
}

/// Enforce the physical 1-2 train turnaround and shared 2x2 West Loading Depot
/// throughput ceiling per external solid input item (matching `control.lua`'s
/// 40-slot wagon allocation, 10 depot bulk loaders per wagon, and train swap times).
pub(super) fn check_train_throughput(
    layout: &Layout,
    protos: &ProtoTable,
    catalog: &Catalog,
    demands: &[crate::router::ItemFlowDemand],
) -> Result<(), String> {
    const BULK_IPS: f64 = 27.692307692307693;
    const STATION_SWAP_SECS: f64 = 7.0;
    const DEPOT_SWAP_SECS: f64 = 4.0;

    // Sum total external demand per solid input item.
    let mut demand_ips: BTreeMap<&str, f64> = BTreeMap::new();
    for d in demands {
        if d.producers.is_empty() && d.required_ips > 1e-9 {
            *demand_ips.entry(d.item.as_str()).or_default() += d.required_ips;
        }
    }
    if demand_ips.is_empty() {
        return Ok(());
    }

    // Index wagons and their powered unloading inserter throughput per item.
    let mut wagons: Vec<(EntityId, factorio_layout::geometry::Rect)> = Vec::new();
    for id in layout.ids() {
        if protos.get(layout.proto(id)).name == "cargo-wagon" {
            wagons.push((id, layout.rect(protos, id)));
        }
    }
    let mut unload_ips_by_wagon: HashMap<(EntityId, String), f64> = HashMap::new();
    for id in layout.ids() {
        let aname = protos.get(layout.proto(id)).name.as_str();
        let rate = inserter_throughput_ips(aname);
        if rate <= 0.0 {
            continue;
        }
        let (ax, ay) = layout.pos(id);
        let (pick, _) = inserter_pickup_drop(aname, ax, ay, layout.dir(id));
        let Some(&(wid, _)) = wagons.iter().find(|(_, r)| r.contains_tile(pick.0, pick.1)) else {
            continue;
        };
        let filters = &layout.logistics(id).filters;
        for (item, _) in &layout.logistics(wid).cargo {
            if filters.is_empty() || filters.iter().any(|f| f == item) {
                *unload_ips_by_wagon.entry((wid, item.clone())).or_default() += rate;
            }
        }
    }

    // Detect direct-through stops sitting directly on an unbroken mainline row:
    // in a 2x2 tiled grid, k direct stops on one mainline block each other serially
    // (~1 / (2*k) duty cycle), whereas pull-off sidings bypass at full speed (1.0).
    let mut rails: HashSet<(i32, i32)> = HashSet::new();
    let mut direct_stops_by_row: HashMap<i32, usize> = HashMap::new();
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        if name == "straight-rail" && layout.dir(id) == 4 {
            rails.insert(layout.pos(id));
        }
    }
    let has_full_row = |row_y: i32| -> bool {
        (0..layout.width).step_by(2).all(|rx| rails.contains(&(rx, row_y)))
    };
    for id in layout.ids() {
        if protos.get(layout.proto(id)).name == "train-stop" && layout.dir(id) == 4 {
            let (_, sy) = layout.pos(id);
            let ry = sy - 2;
            if has_full_row(ry) {
                *direct_stops_by_row.entry(ry).or_default() += 1;
            }
        }
    }

    // Sum per-stamp sustainable supply across all stamped wagons.
    let mut supply_cap_ips: BTreeMap<String, f64> = BTreeMap::new();
    for (wid, _) in wagons {
        let (_, wy) = layout.pos(wid);
        let direct_k = direct_stops_by_row.get(&wy).copied().unwrap_or(0);
        let mainline_duty = if direct_k > 0 {
            1.0 / (2.0 * direct_k as f64)
        } else {
            1.0
        };
        // v2 wagons carry one item, so all 40 slots and all 10 depot loaders serve it.
        let alloc = allocate_wagon_slots(&layout.logistics(wid).cargo);
        let n_items = alloc.len().max(1);
        for (idx, (item, slots)) in alloc.iter().enumerate() {
            let stack = catalog
                .item(item)
                .map(|it| it.stack_size as f64)
                .unwrap_or(100.0);
            let cargo_items = (*slots as f64) * stack;
            // `control.lua` assigns 10 depot bulk loaders round-robin across `alloc`.
            let depot_loaders = (10 / n_items) + usize::from(idx < (10 % n_items));
            let depot_ips = (depot_loaders.max(1) as f64) * BULK_IPS;
            // Each station gets its own off-stamp depot bay, shared by the two
            // horizontal 2x2 copies on that rail row.
            let cap_depot = 0.5 * cargo_items / (cargo_items / depot_ips + DEPOT_SWAP_SECS);
            let unload_ips = unload_ips_by_wagon
                .get(&(wid, (*item).to_string()))
                .copied()
                .unwrap_or(0.0);
            let cap_swap = if unload_ips > 1e-9 {
                mainline_duty * cargo_items / (cargo_items / unload_ips + STATION_SWAP_SECS)
            } else {
                0.0
            };
            *supply_cap_ips.entry((*item).to_string()).or_default() += cap_depot.min(cap_swap);
        }
    }

    for (item, req) in demand_ips {
        let cap = supply_cap_ips.get(item).copied().unwrap_or(0.0);
        if req > cap + 1e-6 {
            return Err(format!(
                "train_depot_throughput_exceeded:{item}:{req:.1}>{cap:.1}ips"
            ));
        }
    }
    Ok(())
}

/// Drop idle shells from the LP, not from the physical stamp. This local check
/// is necessary but not sufficient: the conserved routing pass must still prove
/// a complete path for every item of every participating machine.
pub(super) fn wired_machines(layout: &Layout, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let mut occupied = HashMap::new();
    for id in layout.ids() {
        for xy in layout.rect(protos,id).tiles() {
            occupied.insert(xy,id);
        }
    }
    let mut input = HashMap::<EntityId,Vec<(EntityId,EntityId)>>::new();
    let mut output = HashMap::<EntityId,Vec<(EntityId,EntityId)>>::new();
    for id in layout.ids() {
        let name = &protos.get(layout.proto(id)).name;
        if inserter_throughput_ips(name) == 0. {continue;}
        let (x,y) = layout.pos(id);
        let (a,b) = inserter_pickup_drop(name,x,y,layout.dir(id));
        if let (Some(&from), Some(&to)) = (occupied.get(&a), occupied.get(&b)) {
            input.entry(to).or_default().push((id,from));
            output.entry(from).or_default().push((id,to));
        }
    }
    let mut active = layout.clone();
    for id in layout.ids() {
        let p = protos.get(layout.proto(id));
        if p.role != Role::Machine { continue; }
        let serves = |arm, item: &str| {
            let filters = &layout.logistics(arm).filters;
            filters.is_empty() || filters.iter().any(|s|s==item)
        };
        let receives = |item: &str| is_fluid_name(item) || input.get(&id).into_iter().flatten().any(|&(arm,src)| {
            if !serves(arm,item) {return false;}
            match protos.get(layout.proto(src)).name.as_str() {
                "requester-chest" | "buffer-chest" => layout.logistics(src).requests.iter().any(|(n,q)| n==item && *q>0),
                _ => true,
            }
        });
        let wired = if p.name == "lab" {
            receives("space-science-pack") && PRODUCED_SCIENCE_PACKS.iter().all(|name|receives(name))
        } else if let Some(def) = layout.recipe(id).and_then(|r|recipes.get(r)) {
            def.ingredients.iter().all(|(item,_)| receives(item)) && def.results.iter().all(|(item,_)| {
                is_fluid_name(item) || output.get(&id).into_iter().flatten().any(|&(arm,_)| serves(arm,item))
            })
        } else {false};
        if !wired {active.remove(id).unwrap();}
    }
    active
}
