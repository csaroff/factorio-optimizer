use super::*;
use crate::router::{inserter_pickup_drop, inserter_throughput_ips};

/// The harness services stationary eastbound 1-2 consists. Rails overlap wagon
/// footprints by design; validate them independently of object collisions.
pub(super) fn check_imports(layout: &Layout, protos: &ProtoTable, recipes: &RecipeIndex) -> Result<(), String> {
    let mut rails = HashSet::new();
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
    for (x,y) in stops {
        if (0..=22).step_by(2).any(|offset| !rails.contains(&(x-offset, y-2))) {
            return Err("incomplete_train_track".into());
        }
        for dx in [12,19] {
            if wagons.remove(&(x-dx, y-2)).is_none() {
                return Err("missing_station_wagon".into());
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
