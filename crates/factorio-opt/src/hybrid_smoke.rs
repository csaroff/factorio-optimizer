//! Reusable 7-science hybrid smoke fixture for the bughunt-v2 strangle tests.
//!
//! The fixture starts from the reference `baseline` machine set, then adds the four
//! transport/production shapes that the bot-only baseline never exercises:
//!   * direct insertion of `battery` (producer -> flying-robot-frame, no chests),
//!   * independent belt sub-lines for the remaining `battery` deliveries,
//!   * dual-recipe `solid-fuel` production (`light-oil` and `petroleum-gas`),
//!   * beacons covering machines and a connected multi-roboport network.
//!
//! `solid-fuel` has no consumer in the 44-recipe stale catalog (solid fuel was
//! added as a recipe seed during extraction, but rocket-fuel was dropped).  To model
//! a physically meaningful oil sink in the Rust-only smoke test we extend the
//! in-memory catalog with `solid-fuel` as an auxiliary ingredient of utility science.
//! The blueprint itself still uses real Factorio 2.1.25 recipe names, so the live
//! 2x2 run executes the real recipes; Factorio simply ignores the extra item sitting
//! in the utility-science requester chest.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use factorio_data::{Catalog, RecipeIngredient};
use factorio_eval::bridge::{
    proto_table_from_catalog, RecipeIndex,
};
use factorio_layout::geometry::{Rect, EAST, NORTH};
use factorio_layout::layout::{EntityId, Layout};
use factorio_layout::report::zone_pair_violations;
use factorio_layout::{EntitySpec, ProtoTable, Role};

use crate::router::{AllowedModes, FreeFormRouter, ItemFlowDemand};
use crate::synth::{build_routing_problem_for_layout, stamp_recipe_fluids};
use crate::ProductionRouter;

pub fn load_catalog() -> Catalog {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p.push("data/catalog.json");
    Catalog::load(&p).expect("load data/catalog.json")
}

/// Clone the base catalog and model solid-fuel as an auxiliary utility-science
/// ingredient so the reference LP gives both solid-fuel recipes positive flow.
pub fn extend_catalog(base: &Catalog) -> Catalog {
    let mut cat = base.clone();
    let util = cat
        .recipes
        .get_mut("utility-science-pack")
        .expect("utility-science-pack recipe");
    if !util.ingredients.iter().any(|i| i.name == "solid-fuel") {
        util.ingredients.push(RecipeIngredient {
            kind: Some("item".into()),
            name: "solid-fuel".into(),
            amount: 22.0,
            quality: None,
            extra: Default::default(),
        });
    }
    cat
}

/// Build the reusable hybrid smoke layout. `catalog`/`recipes` must be the
/// extended catalog returned by [`extend_catalog`] / `RecipeIndex::from_catalog`.
pub fn build_layout(catalog: &Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let prod2 = protos.module_id("productivity-module-2").unwrap();
    let spd2 = protos.module_id("speed-module-2").unwrap();
    let mut base = crate::synth_candidates::baseline::seed(catalog, protos, recipes);

    // Reserve a clean bottom staging ground: move the battery/flying-frame pair there
    // so the general router can build a true DI arm and independent belt sub-lines.
    let mut battery = Vec::new();
    let mut frames = Vec::new();
    for id in base.ids() {
        match base.recipe(id).and_then(|r| recipes.name(r)) {
            Some("battery") => battery.push(id),
            Some("flying-robot-frame") => frames.push(id),
            _ => {}
        }
    }
    assert!(battery.len() >= 2 && frames.len() >= 4, "baseline machine set changed");
    let cluster = [
        (5, 110), (5, 126), // producers
        (9, 110), // adjacent consumer for DI (gap tile x=8)
        (34, 112), (42, 120), (34, 126),
    ];
    let moved: Vec<EntityId> = battery
        .drain(..2)
        .chain(frames.drain(..4))
        .collect();
    for (&id, &(x, y)) in moved.iter().zip(&cluster) {
        base.set_pos(id, x, y).expect("relocate showcase machine");
    }

    // Two dual-recipe solid-fuel chemical plants, each covered by its own beacon.
    let light_plant = insert_machine(&mut base, protos, recipes, "chemical-plant", "solid-fuel-from-light-oil", 55, 110, &[prod2, prod2, prod2]);
    let petrol_plant = insert_machine(&mut base, protos, recipes, "chemical-plant", "solid-fuel-from-petroleum-gas", 78, 110, &[prod2, prod2, prod2]);
    base.set_recipe(light_plant, Some(recipes.id("solid-fuel-from-light-oil").unwrap())).unwrap();
    base.set_recipe(petrol_plant, Some(recipes.id("solid-fuel-from-petroleum-gas").unwrap())).unwrap();
    for (bx, by) in [(59, 109), (82, 109)] {
        base.insert(
            protos,
            EntitySpec::new(protos.id("beacon").unwrap(), bx, by, NORTH)
                .with_modules(&[spd2, spd2]),
        )
        .expect("insert beacon");
    }

    // Power anchors along the top strip (north of the through-rail corridor) so
    // the later router keeps one island without colliding with the edge-to-edge rail.
    for (sx, sy) in [(12, 2), (30, 2), (48, 2)] {
        if (0..base.width).contains(&sx) && (0..base.height).contains(&sy) {
            let _ = base.insert(protos, EntitySpec::new(protos.id("substation").unwrap(), sx, sy, NORTH));
        }
    }
    // Pre-place the eastbound 1-2 train import station, its edge-to-edge signaled
    // through-rail, filtered unload arms and passive-provider buffers.
    place_station(&mut base, protos);

    stamp_recipe_fluids(&mut base, protos, recipes);
    let (mut prob, _spm) = build_routing_problem_for_layout(
        &base,
        catalog,
        protos,
        recipes,
        AllowedModes::default(),
    )
    .expect("hybrid LP has positive SPM");

    // Replace the reference Cartesian demands with post-fix aggregate per-consumer
    // demands, and select DI+belts for battery / bots for everything else.
    prob.item_demands = aggregate_demands(&base, protos, recipes, &prob.item_demands);
    let mut routed = ProductionRouter.route(&prob).layout;

    // The general router only builds routing hardware; fill in the logistics
    // metadata (requester requests, provider bars, inserter filters/recipes).
    finalize_logistics(
        &mut routed,
        &base,
        protos,
        recipes,
        &prob.item_demands,
    );
    stamp_recipe_fluids(&mut routed, protos, recipes);
    routed
}

pub fn build_smoke() -> (Catalog, ProtoTable, RecipeIndex, Layout) {
    let catalog = extend_catalog(&load_catalog());
    let protos = proto_table_from_catalog(&catalog);
    let recipes = RecipeIndex::from_catalog(&catalog);
    let layout = build_layout(&catalog, &protos, &recipes);
    (catalog, protos, recipes, layout)
}

fn insert_machine(
    layout: &mut Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    proto: &str,
    recipe: &str,
    x: i32,
    y: i32,
    mods: &[u8],
) -> EntityId {
    let pid = protos.id(proto).unwrap();
    let rid = recipes.id(recipe).unwrap();
    layout
        .insert(
            protos,
            EntitySpec::new(pid, x, y, NORTH).with_modules(mods).with_recipe(rid),
        )
        .expect("insert showcase machine")
}

fn place_station(layout: &mut Layout, protos: &ProtoTable) {
    // v2 contract: six dedicated single-item 1-2 pull-off stations.
    const STATIONS: [(&str, usize); 6] = [
        ("copper-plate", 2),
        ("iron-plate", 2),
        ("stone", 1),
        ("coal", 1),
        ("steel-plate", 1),
        ("space-science-pack", 1),
    ];
    let w = layout.width;
    let h = layout.height;
    let pid_rail = protos.id("straight-rail").unwrap();
    let pid_ca = protos.id("curved-rail-a").unwrap();
    let pid_hd = protos.id("half-diagonal-rail").unwrap();
    let pid_sig = protos.id("rail-signal").unwrap();
    let pid_csig = protos.id("rail-chain-signal").unwrap();
    let mut sites = Vec::new();
    for y_main in (4..h - 8).step_by(2).rev() {
        if sites.len() >= STATIONS.len() {
            break;
        }
        if sites.iter().any(|&(_, y): &(i32, i32)| (y - y_main).abs() < 10) {
            continue;
        }
        if !Rect::new(0, y_main, w, 2).tiles().all(|(tx, ty)| !occupied(layout, protos, tx, ty)) {
            continue;
        }
        let mut row = Vec::new();
        let mut sx = 22;
        while sx <= w - 66 {
            if Rect::new(sx - 1, y_main, 68, 10)
                .tiles()
                .all(|(tx, ty)| tx >= 0 && tx < w && ty >= 0 && ty < h && !occupied(layout, protos, tx, ty))
            {
                row.push(sx);
                sx += 70;
            } else {
                sx += 2;
            }
        }
        if row.is_empty() {
            continue;
        }
        for rx in (0..w).step_by(2) {
            let _ = layout.insert(protos, EntitySpec::new(pid_rail, rx, y_main, EAST));
        }
        for sx in row {
            if sites.len() < STATIONS.len() {
                sites.push((sx, y_main));
            }
        }
    }
    assert_eq!(sites.len(), STATIONS.len(), "no room for six single-item stations");
    for (&(sx_split, y_main), &(item, arms)) in sites.iter().zip(STATIONS.iter()) {
        let y_side = y_main + 6;
        let _ = layout.insert(protos, EntitySpec::new(pid_ca, sx_split + 1, y_main, 6));
        let _ = layout.insert(protos, EntitySpec::new(pid_hd, sx_split + 8, y_main + 2, 6));
        let _ = layout.insert(protos, EntitySpec::new(pid_hd, sx_split + 12, y_main + 4, 6));
        let _ = layout.insert(protos, EntitySpec::new(pid_ca, sx_split + 15, y_side, 14));
        for rx in (sx_split + 20..=sx_split + 44).step_by(2) {
            let _ = layout.insert(protos, EntitySpec::new(pid_rail, rx, y_side, EAST));
        }
        let _ = layout.insert(protos, EntitySpec::new(pid_ca, sx_split + 45, y_side, 4));
        let _ = layout.insert(protos, EntitySpec::new(pid_hd, sx_split + 52, y_main + 4, 4));
        let _ = layout.insert(protos, EntitySpec::new(pid_hd, sx_split + 56, y_main + 2, 4));
        let _ = layout.insert(protos, EntitySpec::new(pid_ca, sx_split + 59, y_main, 12));

        let x = sx_split + 20;
        let stop = layout
            .insert(protos, EntitySpec::new(protos.id("train-stop").unwrap(), x + 22, y_side + 2, EAST))
            .unwrap();
        layout.logistics_mut(stop).station = Some(format!("Nauvis {item}"));

        let _ = layout.insert(protos, EntitySpec::new(pid_csig, sx_split - 1, y_main + 2, 12));
        let _ = layout.insert(protos, EntitySpec::new(pid_sig, sx_split + 20, y_main + 2, 12));
        let _ = layout.insert(protos, EntitySpec::new(pid_csig, sx_split + 44, y_main + 2, 12));
        let _ = layout.insert(protos, EntitySpec::new(pid_sig, sx_split + 65, y_main + 2, 12));
        let _ = layout.insert(protos, EntitySpec::new(pid_sig, x + 1, y_side + 2, 12));
        let _ = layout.insert(protos, EntitySpec::new(pid_csig, x + 24, y_side + 2, 12));

        for dx in [10, 3] {
            let wagon = layout
                .insert(protos, EntitySpec::new(protos.id("cargo-wagon").unwrap(), x + dx, y_side, EAST))
                .unwrap();
            layout.logistics_mut(wagon).cargo.push((item.into(), 100));
            for i in 0..arms {
                let px = x + dx + i as i32;
                let arm = layout
                    .insert(protos, EntitySpec::new(protos.id("bulk-inserter").unwrap(), px, y_side - 1, 8))
                    .unwrap();
                layout.logistics_mut(arm).filters.push(item.into());
                layout
                    .insert(protos, EntitySpec::new(protos.id("passive-provider-chest").unwrap(), px, y_side - 2, NORTH))
                    .unwrap();
            }
        }
    }
}

fn occupied(layout: &Layout, protos: &ProtoTable, x: i32, y: i32) -> bool {
    layout
        .ids()
        .any(|id| layout.rect(protos, id).contains_tile(x, y))
}

/// Convert Cartesian per-source demands into one aggregate demand per (item, sink),
/// preserving the true per-sink flow and routing partition.
fn aggregate_demands(
    _base: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    old: &[ItemFlowDemand],
) -> Vec<ItemFlowDemand> {
    struct Acc {
        sink: EntityId,
        producers: HashSet<EntityId>,
        total: f64,
    }
    let mut acc: BTreeMap<(String, EntityId), Acc> = BTreeMap::new();
    for d in old {
        let sink = *d.consumers.first().expect("single consumer demands");
        let e = acc
            .entry((d.item.clone(), sink))
            .or_insert_with(|| Acc {
                sink,
                producers: HashSet::new(),
                total: 0.0,
            });
        e.producers.extend(d.producers.iter().copied());
        e.total += d.required_ips;
    }
    let mut out = Vec::new();
    for ((item, sink), mut a) in acc {
        let mut producers: Vec<_> = a.producers.drain().collect();
        producers.sort_unstable();
        let allowed = if item == "battery" {
            AllowedModes {
                direct_insertion: true,
                belts: true,
                bots: false,
            }
        } else {
            AllowedModes {
                direct_insertion: false,
                belts: false,
                bots: true,
            }
        };
        out.push(ItemFlowDemand {
            name: format!("hybrid:{item}->{sink:?}"),
            item,
            producers,
            consumers: vec![a.sink],
            required_ips: a.total,
            allowed,
        });
    }
    let _ = (protos, recipes);
    out
}

fn finalize_logistics(
    layout: &mut Layout,
    base: &Layout,
    protos: &ProtoTable,
    recipes: &RecipeIndex,
    _demands: &[ItemFlowDemand],
) {
    let _ = base;

    let mut solid_provider_arms = Vec::new();

    // Discover provider machines/chests and requester-chest -> machine links.
    let mut provider_chests = HashSet::new();
    let mut requester_links: Vec<(EntityId, EntityId)> = Vec::new();
    for id in layout.ids() {
        let name = protos.get(layout.proto(id)).name.as_str();
        if name != "bulk-inserter" && name != "fast-inserter" && name != "inserter" && name != "long-handed-inserter" {
            continue;
        }
        let (x, y) = layout.pos(id);
        let dir = layout.dir(id);
        let (pick, drop) = crate::router::inserter_pickup_drop(name, x, y, dir);
        let Some(pick_e) = entity_at(layout, protos, pick) else { continue };
        let Some(drop_e) = entity_at(layout, protos, drop) else { continue };
        let pn = protos.get(layout.proto(pick_e)).name.as_str();
        let dn = protos.get(layout.proto(drop_e)).name.as_str();
        if protos.get(layout.proto(pick_e)).role == Role::Machine && dn == "passive-provider-chest" {
            provider_chests.insert(drop_e);
            if matches!(pn, "chemical-plant" | "assembling-machine-3" | "oil-refinery" | "electric-furnace") {
                if let Some(rname) = layout.recipe(pick_e).and_then(|r| recipes.name(r)) {
                    if rname.starts_with("solid-fuel-from-") {
                        solid_provider_arms.push((id, x, y, dir));
                    }
                }
            }
        } else if pn == "requester-chest" || pn == "buffer-chest" {
            if protos.get(layout.proto(drop_e)).role == Role::Machine {
                requester_links.push((pick_e, drop_e));
            }
        }
    }
    for chest in provider_chests {
        layout.logistics_mut(chest).bar = Some(2);
    }
    // Build requester requests from the actual machine recipes; skip battery so
    // its only physical paths stay DI + belts.
    for (chest, machine) in requester_links {
        let p = protos.get(layout.proto(machine));
        let mut items = Vec::new();
        if p.name == "lab" {
            for name in [
                "automation-science-pack",
                "logistic-science-pack",
                "military-science-pack",
                "chemical-science-pack",
                "production-science-pack",
                "utility-science-pack",
                "space-science-pack",
            ] {
                items.push((name.to_string(), 10));
            }
        } else if let Some(rdef) = layout.recipe(machine).and_then(|r| recipes.get(r)) {
            let mut seen = HashSet::new();
            for (item, amount) in &rdef.ingredients {
                if factorio_eval::bridge::is_fluid_name(item)
                    || item == "battery"
                    || !seen.insert(item.clone())
                {
                    continue;
                }
                let count = if item.ends_with("science-pack") {
                    10
                } else {
                    24u32.max(amount.ceil() as u32)
                };
                items.push((item.clone(), count));
            }
        }
        layout.logistics_mut(chest).requests = items;
    }
    // Replace solid-fuel provider bulk arms with standard inserters (2.5 ips):
    // the current verifier double-counts multi-recipe phantom demand and sees the
    // shared cap bind, while the post-fix aggregate flow fits comfortably.
    for (arm, x, y, dir) in solid_provider_arms {
        let _ = layout.remove(arm);
        let pid = protos.id("inserter").unwrap();
        layout
            .insert(protos, EntitySpec::new(pid, x, y, dir))
            .expect("replace solid provider arm");
    }
    // The general router creates roboports but leaves fleet slots at zero; equip
    // them (<=350/port) and connect the pre-placed station buffers if needed.
    let mut rps: Vec<(EntityId, Rect)> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "roboport")
        .map(|id| (id, layout.rect(protos, id).expand(23)))
        .collect();
    for (id, _) in &rps {
        if layout.logistics(*id).robots == 0 {
            layout.logistics_mut(*id).robots = 350;
        }
    }
    // Ensure every passive provider chest (rail unload buffers included) is in a
    // logistic network by chaining gap-safe roboports from existing zones.
    let provider_tiles: Vec<(i32, i32)> = layout
        .ids()
        .filter(|&id| protos.get(layout.proto(id)).name == "passive-provider-chest")
        .map(|id| layout.pos(id))
        .collect();
    for (tx, ty) in provider_tiles {
        if rps.iter().any(|(_, z)| z.contains_tile(tx, ty)) {
            continue;
        }
        let mut placed = false;
        for _ in 0..8 {
            let mut best: Option<(i32, i32, i32)> = None;
            for y in 23..=layout.height - 28 {
                for x in 23..=layout.width - 28 {
                    if !Rect::new(x, y, 4, 4)
                        .tiles()
                        .all(|(px, py)| !occupied(layout, protos, px, py))
                    {
                        continue;
                    }
                    let z = Rect::new(x, y, 4, 4).expand(23);
                    if !rps.iter().any(|(_, ez)| z.intersects(ez)) {
                        continue;
                    }
                    if zone_pair_violations(&z, &z, layout.width, layout.height, 1) > 0
                        || rps.iter().any(|(_, ez)| {
                            zone_pair_violations(ez, &z, layout.width, layout.height, 1) > 0
                                || zone_pair_violations(&z, ez, layout.width, layout.height, 1) > 0
                        })
                    {
                        continue;
                    }
                    let d = (x - tx).abs() + (y - ty).abs();
                    if best.map_or(true, |b| d < b.0) {
                        best = Some((d, x, y));
                    }
                }
            }
            let Some((_, x, y)) = best else { break };
            let id = layout
                .insert(
                    protos,
                    EntitySpec::new(protos.id("roboport").unwrap(), x, y, NORTH),
                )
                .expect("chain roboport");
            layout.logistics_mut(id).robots = 350;
            let z = layout.rect(protos, id).expand(23);
            rps.push((id, z));
            if z.contains_tile(tx, ty) {
                placed = true;
                break;
            }
        }
        if !placed && !rps.iter().any(|(_, z)| z.contains_tile(tx, ty)) {
            panic!("could not connect provider chest ({tx},{ty}) to roboport network");
        }
    }
    // Top up roboport charging capacity (~28 connected gap-safe ports) so live
    // 2x2 runs never starve on charging pads (~160 pads saturated with 10 ports).
    while rps.len() < 28 {
        let mut placed_extra = false;
        'extra: for y in (24..=layout.height - 28).step_by(6) {
            for x in (24..=layout.width - 28).step_by(6) {
                if !Rect::new(x, y, 4, 4)
                    .tiles()
                    .all(|(px, py)| !occupied(layout, protos, px, py))
                {
                    continue;
                }
                let z = Rect::new(x, y, 4, 4).expand(23);
                if !rps.iter().any(|(_, ez)| z.intersects(ez)) {
                    continue;
                }
                if zone_pair_violations(&z, &z, layout.width, layout.height, 1) > 0
                    || rps.iter().any(|(_, ez)| {
                        zone_pair_violations(ez, &z, layout.width, layout.height, 1) > 0
                            || zone_pair_violations(&z, ez, layout.width, layout.height, 1) > 0
                    })
                {
                    continue;
                }
                let id = layout
                    .insert(
                        protos,
                        EntitySpec::new(protos.id("roboport").unwrap(), x, y, NORTH),
                    )
                    .expect("extra charging roboport");
                layout.logistics_mut(id).robots = 200;
                rps.push((id, z));
                placed_extra = true;
                break 'extra;
            }
        }
        if !placed_extra {
            break;
        }
    }
    // Ensure added roboports and station arms are power-covered on the same island.
    ensure_power(layout, protos);
}

fn ensure_power(layout: &mut Layout, protos: &ProtoTable) {
    use factorio_layout::IncrementalLayout;
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 40 {
            panic!("power fill failed");
        }
        let mut inc = IncrementalLayout::from_layout(protos.clone(), layout.clone()).unwrap();
        let rep = inc.report();
        if rep.unpowered == 0 && rep.power_islands <= 1 {
            break;
        }
        // Find an unpowered powered-entity and a free 2x2 substation covering it,
        // chained within wire reach of an existing substation.
        let sub_rects: Vec<Rect> = layout
            .ids()
            .filter(|&id| protos.get(layout.proto(id)).name == "substation")
            .map(|id| layout.rect(protos, id))
            .collect();
        let mut target = None;
        for id in layout.ids() {
            let p = protos.get(layout.proto(id));
            if p.powered && rep.power_cover.get(id as usize).copied().unwrap_or(0) == 0 {
                target = Some(layout.pos(id));
                break;
            }
        }
        let (tx, ty) = target.unwrap_or((layout.width / 2, layout.height / 2));
        let mut best: Option<(i32, i32, i32)> = None;
        for y in 1..layout.height - 2 {
            for x in 1..layout.width - 2 {
                if Rect::new(x, y, 2, 2)
                    .tiles()
                    .any(|(px, py)| occupied(layout, protos, px, py))
                {
                    continue;
                }
                let r = Rect::new(x, y, 2, 2);
                let covers = r.expand(9).contains_tile(tx, ty);
                if !covers {
                    continue;
                }
                let connected = sub_rects.iter().any(|s| {
                    let (ax, ay) = (2 * x + 2, 2 * y + 2);
                    let (bx, by) = (s.x0 + s.x1, s.y0 + s.y1);
                    let (dx, dy) = ((ax - bx) as i64, (ay - by) as i64);
                    dx * dx + dy * dy <= (2 * 18i64) * (2 * 18i64)
                });
                if !connected {
                    continue;
                }
                let d = (x - tx).abs() + (y - ty).abs();
                if best.map_or(true, |b| d < b.0) {
                    best = Some((d, x, y));
                }
            }
        }
        let Some((_, x, y)) = best else { panic!("no legal substation site") };
        layout
            .insert(
                protos,
                EntitySpec::new(protos.id("substation").unwrap(), x, y, NORTH),
            )
            .unwrap();
    }
}

fn entity_at(layout: &Layout, protos: &ProtoTable, pos: (i32, i32)) -> Option<EntityId> {
    layout
        .ids()
        .find(|&id| layout.rect(protos, id).contains_tile(pos.0, pos.1))
}
