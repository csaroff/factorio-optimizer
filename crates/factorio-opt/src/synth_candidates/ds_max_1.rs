//! Free-form multi-objective 7-science synthesizer: catalog-sized balanced
//! production plans packed into mutable shelf rows with periodic speed/efficiency
//! beacon aisles, then routed end-to-end through the shared production router.

use std::collections::{HashMap, HashSet};

use factorio_data::Catalog;
use factorio_eval::bridge::{is_fluid_name, RecipeIndex};
use factorio_layout::geometry::{Rect, EAST, NORTH};
use factorio_layout::{EntitySpec, Layout, ProtoTable};

use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, FreeFormSynthesizer, SynthCandidate, SynthContext,
    EXTERNAL_SOLID_INPUTS,
};
use crate::ProductionRouter;

pub struct Candidate;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Speed,
    Hybrid,
    Eff,
}

#[derive(Clone)]
struct Config {
    label: String,
    spm: f64,
    mode: Mode,
    beacon_k: f64,
    beacon_step: i32,
    width: i32,
    hgap: i32,
}

impl Config {
    fn beacons_per_machine(&self) -> f64 {
        // Empirical spacing factor for periodic beacon rows every machine row.
        let rows = 11.0 / self.beacon_step.max(1) as f64;
        (rows * 2.0).clamp(0.0, 12.0)
    }
    fn k_from_step(&self) -> f64 {
        self.beacons_per_machine()
    }
}

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str {
        "ds_max_1"
    }
    fn approach(&self) -> &'static str {
        "Catalog-derived 7-science recipe sizing, shelf-packed mutable-row layouts with periodic speed/hybrid/efficiency beacon aisles and corner power anchors, routed on shared fluid/DI/bot production router"
    }

    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let mut configs = vec![
            Config { label: "speed30".into(), spm: 30.0, mode: Mode::Speed, beacon_k: 4.0, beacon_step: 6, width: 64, hgap: 1 },
            Config { label: "speed45".into(), spm: 45.057, mode: Mode::Speed, beacon_k: 4.0, beacon_step: 6, width: 76, hgap: 1 },
            Config { label: "speed60".into(), spm: 60.0, mode: Mode::Speed, beacon_k: 4.0, beacon_step: 6, width: 84, hgap: 1 },
            Config { label: "speed30_dense".into(), spm: 30.594, mode: Mode::Speed, beacon_k: 5.8, beacon_step: 5, width: 60, hgap: 0 },
            Config { label: "speed60_dense".into(), spm: 60.0, mode: Mode::Speed, beacon_k: 5.8, beacon_step: 5, width: 80, hgap: 0 },
        ];
        if ctx.budget_secs >= 25.0 {
            configs.push(Config { label: "hybrid30".into(), spm: 30.0, mode: Mode::Hybrid, beacon_k: 4.0, beacon_step: 6, width: 80, hgap: 1 });
            configs.push(Config { label: "hybrid45".into(), spm: 45.0, mode: Mode::Hybrid, beacon_k: 4.0, beacon_step: 6, width: 92, hgap: 1 });
            configs.push(Config { label: "eff30".into(), spm: 30.0, mode: Mode::Eff, beacon_k: 4.0, beacon_step: 5, width: 104, hgap: 1 });
            configs.push(Config { label: "eff36".into(), spm: 36.0, mode: Mode::Eff, beacon_k: 5.0, beacon_step: 4, width: 112, hgap: 1 });
            configs.push(Config { label: "speed90".into(), spm: 90.0, mode: Mode::Speed, beacon_k: 4.0, beacon_step: 6, width: 100, hgap: 1 });
            configs.push(Config { label: "speed36_tight".into(), spm: 36.0, mode: Mode::Speed, beacon_k: 5.0, beacon_step: 5, width: 66, hgap: 0 });
        }
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs_f64((ctx.budget_secs * 2.5).clamp(1.0, 50.99));
        let mut out = Vec::new();
        for cfg in configs {
            if std::time::Instant::now() > deadline {
                break;
            }
            if let Some(layout) = synth_one(ctx, &cfg) {
                out.push(SynthCandidate { label: cfg.label.clone(), layout });
            }
        }
        out
    }
}

fn recipe_machine(catalog: &Catalog, rname: &str) -> (String, usize, f64, bool) {
    let r = match catalog.recipes.get(rname) {
        Some(r) => r,
        None => return ("assembling-machine-3".into(), 4, 1.0, false),
    };
    let cat = r.category.as_deref().unwrap_or("crafting");
    let mname = match cat {
        "oil-processing" => "oil-refinery",
        "chemistry" => "chemical-plant",
        "smelting" => "electric-furnace",
        _ => "assembling-machine-3",
    };
    let slots = catalog
        .entity(mname)
        .and_then(|e| e.module_slots)
        .unwrap_or(4) as usize;
    (mname.into(), slots, r.energy_required.unwrap_or(1.0), r.allow_productivity)
}

fn prod_bonus(catalog: &Catalog, rname: &str) -> f64 {
    let (_, slots, _, allow) = recipe_machine(catalog, rname);
    if allow { 0.06 * slots as f64 } else { 0.0 }
}

fn speed_mult(catalog: &Catalog, rname: &str, mode: Mode, k: f64) -> f64 {
    let (_, slots, _, allow) = recipe_machine(catalog, rname);
    let sroot = k.max(0.0).sqrt();
    if allow {
        let own = -0.10 * slots as f64;
        let beacon = match mode {
            Mode::Speed => 0.9 * sroot,
            Mode::Hybrid => 0.45 * sroot,
            Mode::Eff => 0.0,
        };
        (1.0 + own + beacon).max(0.2)
    } else {
        match mode {
            Mode::Speed => 1.0 + 0.30 * slots as f64 + 0.9 * sroot,
            Mode::Hybrid => 1.0 + 0.30 * slots as f64 + 0.45 * sroot,
            Mode::Eff => 1.0,
        }
    }
}

fn base_speed(mname: &str) -> f64 {
    match mname {
        "assembling-machine-3" => 1.25,
        "electric-furnace" => 2.0,
        "chemical-plant" => 1.0,
        "oil-refinery" => 1.0,
        "lab" => 1.0,
        _ => 1.0,
    }
}

fn balance_plan(catalog: &Catalog, spm: f64, _mode: Mode, _k: f64) -> HashMap<String, f64> {
    let exclude: HashSet<&str> = [
        "efficiency-module",
        "efficiency-module-2",
        "speed-module",
        "speed-module-2",
        "productivity-module-2",
        "solid-fuel-from-heavy-oil",
        "solid-fuel-from-light-oil",
        "solid-fuel-from-petroleum-gas",
        "basic-oil-processing",
    ]
    .into_iter()
    .collect();
    let packs = [
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
    ];
    let mut prod_by_item = HashMap::new();
    for (name, r) in &catalog.recipes {
        if exclude.contains(name.as_str()) || name.ends_with("science-pack") {
            continue;
        }
        let solid: Vec<&str> = r
            .results
            .iter()
            .filter(|p| !is_fluid_name(&p.name))
            .map(|p| p.name.as_str())
            .collect();
        if solid.len() == 1 {
            prod_by_item.insert(solid[0].to_string(), name.clone());
        }
    }
    for p in packs {
        prod_by_item.insert(p.to_string(), p.to_string());
    }

    let mut crafts: HashMap<String, f64> = HashMap::new();
    let mut fluid_demand: HashMap<String, f64> = HashMap::new();
    let raw = [
        "iron-plate",
        "copper-plate",
        "steel-plate",
        "coal",
        "stone",
        "water",
        "crude-oil",
    ];
    fn process(
        catalog: &Catalog,
        prod_by_item: &HashMap<String, String>,
        raw: &[&str],
        crafts: &mut HashMap<String, f64>,
        fluid_demand: &mut HashMap<String, f64>,
        item: &str,
        amt: f64,
        depth: usize,
    ) {
        if depth > 40 || amt <= 1e-12 {
            return;
        }
        if raw.contains(&item) {
            return;
        }
        if is_fluid_name(item) {
            *fluid_demand.entry(item.to_string()).or_default() += amt;
            return;
        }
        let Some(rname) = prod_by_item.get(item) else { return };
        let Some(r) = catalog.recipes.get(rname) else { return };
        let out = r
            .results
            .iter()
            .find(|p| p.name == item)
            .and_then(|p| p.amount)
            .unwrap_or(1.0)
            .max(1e-9);
        let p = prod_bonus(catalog, rname);
        let cr = amt / (out * (1.0 + p));
        *crafts.entry(rname.clone()).or_default() += cr;
        for ing in &r.ingredients {
            process(
                catalog,
                prod_by_item,
                raw,
                crafts,
                fluid_demand,
                &ing.name,
                cr * ing.amount,
                depth + 1,
            );
        }
    }

    let s = spm / 60.0;
    for p in packs {
        let r = catalog.recipes.get(p).unwrap();
        let out = r.results[0].amount.unwrap_or(1.0);
        let pb = prod_bonus(catalog, p);
        let cr = s / (out * (1.0 + pb));
        *crafts.entry(p.to_string()).or_default() += cr;
        for ing in &r.ingredients {
            process(
                catalog,
                &prod_by_item,
                &raw,
                &mut crafts,
                &mut fluid_demand,
                &ing.name,
                cr * ing.amount,
                0,
            );
        }
    }
    // Sulfuric acid is a fluid made by a real recipe.
    let sa = fluid_demand.get("sulfuric-acid").copied().unwrap_or(0.0);
    if sa > 0.0 {
        let rname = "sulfuric-acid";
        if let Some(r) = catalog.recipes.get(rname) {
            let out = r.results[0].amount.unwrap_or(50.0);
            let cr = sa / (out * (1.0 + prod_bonus(catalog, rname)));
            *crafts.entry(rname.to_string()).or_default() += cr;
            for ing in &r.ingredients {
                process(
                    catalog,
                    &prod_by_item,
                    &raw,
                    &mut crafts,
                    &mut fluid_demand,
                    &ing.name,
                    cr * ing.amount,
                    0,
                );
            }
        }
    }
    // Lubricant consumes heavy oil.
    let lube = fluid_demand.get("lubricant").copied().unwrap_or(0.0);
    let mut lb_heavy = 0.0;
    if lube > 0.0 {
        let rname = "lubricant";
        if let Some(r) = catalog.recipes.get(rname) {
            let out = r.results[0].amount.unwrap_or(10.0);
            let cr = lube / (out * (1.0 + prod_bonus(catalog, rname)));
            *crafts.entry(rname.to_string()).or_default() += cr;
            for ing in &r.ingredients {
                if ing.name == "heavy-oil" {
                    lb_heavy += cr * ing.amount;
                }
            }
        }
    }
    let petro = fluid_demand.get("petroleum-gas").copied().unwrap_or(0.0);
    let po = prod_bonus(catalog, "advanced-oil-processing");
    let ph = prod_bonus(catalog, "heavy-oil-cracking");
    let pl = prod_bonus(catalog, "light-oil-cracking");
    let ho = 25.0 * (1.0 + po);
    let lo = 45.0 * (1.0 + po);
    let pgo = 55.0 * (1.0 + po);
    let hc = 30.0 * (1.0 + ph);
    let lc = 20.0 * (1.0 + pl);
    let a_h = ho / 40.0;
    let b_h = -1.0 / 40.0;
    let c_l = (lo + hc * a_h) / 30.0;
    let d_l = hc * b_h / 30.0;
    let a = ((petro - lc * d_l * lb_heavy) / (pgo + lc * c_l)).max(0.0);
    let h = (a_h * a + b_h * lb_heavy).max(0.0);
    let l = (c_l * a + d_l * lb_heavy).max(0.0);
    *crafts.entry("advanced-oil-processing".to_string()).or_default() += a;
    *crafts.entry("heavy-oil-cracking".to_string()).or_default() += h;
    *crafts.entry("light-oil-cracking".to_string()).or_default() += l;
    crafts
}

fn synth_one(ctx: &SynthContext<'_>, cfg: &Config) -> Option<Layout> {
    // Use the spacing-implied beacon count for physics sizing.
    let k = cfg.k_from_step().min(cfg.beacon_k.max(1.0) * 1.6).max(0.0);
    let k = if cfg.beacon_step <= 0 { 0.0 } else { k };
    let crafts = balance_plan(ctx.catalog, cfg.spm, cfg.mode, k);

    let mut items: Vec<(u16, u32, usize, usize, Vec<u8>)> = Vec::new(); // proto, recipe, w, h, mods
    let prod2 = ctx.protos.module_id("productivity-module-2")?;
    let spd2 = ctx.protos.module_id("speed-module-2")?;
    let eff2 = ctx.protos.module_id("efficiency-module-2")?;

    let mut recipes: Vec<(&String, &f64)> = crafts.iter().filter(|(_, v)| **v > 1e-9).collect();
    recipes.sort_by(|a, b| a.0.cmp(b.0));
    for (rname, &cr) in &recipes {
        let (mname, slots, energy, allow) = recipe_machine(ctx.catalog, rname);
        let Some(proto_id) = ctx.protos.id(&mname) else { continue };
        let Some(rid) = ctx.recipes.id(rname) else { continue };
        let sp = base_speed(&mname) * speed_mult(ctx.catalog, rname, cfg.mode, k);
        let cap = sp / energy.max(1e-9);
        let count = (cr / cap - 1e-9).ceil().max(1.0) as usize;
        let mods: Vec<u8> = if allow {
            vec![prod2; slots]
        } else {
            match cfg.mode {
                Mode::Eff => vec![eff2; slots],
                _ => vec![spd2; slots],
            }
        };
        let (w, h) = ctx.protos.get(proto_id).size(NORTH);
        for _ in 0..count {
            items.push((proto_id, rid, w as usize, h as usize, mods.clone()));
        }
    }
    // Labs: mandatory 2x prod2. Lab speed includes research bonus 3.5.
    let lab_own = 0.8; // 1 - 0.2 from 2 prod2
    let lab_beacon = match cfg.mode {
        Mode::Speed => 0.9 * k.sqrt(),
        Mode::Hybrid => 0.45 * k.sqrt(),
        Mode::Eff => 0.0,
    };
    let lab_speed = (lab_own + lab_beacon).max(0.2);
    let lab_packs_min = 3.5 * lab_speed;
    let lab_count = (cfg.spm / lab_packs_min - 1e-9).ceil().max(1.0) as usize;
    let lab_proto = ctx.protos.id("lab")?;
    let lab_mods = vec![prod2, prod2];
    for _ in 0..lab_count {
        items.push((lab_proto, u32::MAX, 3, 3, lab_mods.clone()));
    }
    if items.is_empty() {
        return None;
    }
    // Sort: fluid machines (5-tall refineries) last in their own rows handled by shelf height.
    items.sort_by_key(|it| {
        let h = it.3;
        (h, it.0)
    });

    let w = cfg.width.max(60) | 1; // even in 2x2 tiling required; make even (+1 fixes)
    let w = if w % 2 == 0 { w } else { w + 1 };
    let hgap = cfg.hgap.max(0);

    // Iteratively pack rows while reserving roboport service bands. Two 4-tile
    // bands at legal roboport rows y=23 and y=H-28 carry charging ports.
    let mut h_est = 64;
    let mut placed: Vec<(u16, u32, i32, i32, Vec<u8>)> = Vec::new();
    let mut beacons: Vec<(i32, i32)> = Vec::new();
    for _iter in 0..8 {
        let reserved = service_rects(w, h_est);
        placed.clear();
        beacons.clear();
        let mut occ: HashSet<(i32, i32)> = HashSet::new();
        let mark = |r: Rect, occ: &mut HashSet<(i32, i32)>| {
            for (x, y) in r.tiles() {
                occ.insert((x, y));
            }
        };
        // Reserve station + corner substations + roboport rects in occupancy.
        let station_y = 6;
        let station = Rect::new(4, station_y - 2, 24, 6);
        mark(station, &mut occ);
        for r in &reserved {
            mark(*r, &mut occ);
        }
        // Shelf rows of machines, starting below station.
        let mut cursor = 14;
        let mut idx = 0usize;
        let mut row_spans: Vec<(i32, i32, i32)> = Vec::new(); // (y_top,height,xmax)
        while idx < items.len() {
            // Skip cursor over reserved service bands.
            let mut shifted = true;
            while shifted {
                shifted = false;
                for r in &reserved {
                    if cursor < r.y1 && cursor + 4 > r.y0 && r.width() >= w - 4 {
                        cursor = r.y1;
                        shifted = true;
                    }
                }
            }
            let row_y = cursor;
            let mut x = 4;
            let mut row_h = 0usize;
            let mut row_max_x = 2;
            let mut progress = false;
            while idx < items.len() {
                let (pid, rid, ew, eh, ref mods) = items[idx];
                let mut cx = x;
                // avoid reserved rects intersecting this item's row
                let mut bump = true;
                while bump {
                    bump = false;
                    for r in &reserved {
                        if cx < r.x1 && cx + ew as i32 > r.x0 && row_y < r.y1 && row_y + row_h.max(eh) as i32 > r.y0 {
                            cx = r.x1 + 1;
                            bump = true;
                        }
                    }
                }
                if row_max_x > 4 && cx + ew as i32 > w - 4 {
                    break;
                }
                if cx + ew as i32 > w - 4 {
                    cx = 4;
                }
                for yy in row_y..row_y + eh as i32 {
                    for xx in cx..cx + ew as i32 {
                        occ.insert((xx, yy));
                    }
                }
                placed.push((pid, rid, cx, row_y, mods.clone()));
                row_max_x = row_max_x.max(cx + ew as i32);
                row_h = row_h.max(eh);
                x = cx + ew as i32 + hgap;
                idx += 1;
                progress = true;
            }
            if !progress {
                idx += 1;
            }
            row_spans.push((row_y, row_h as i32, row_max_x));
            cursor = row_y + row_h as i32 + 2 + 3; // docks(2) + beacon row(3)
        }
        // Beacon rows: one above the first machine row and one after every row.
        let content_w = row_spans.iter().map(|s| s.2).max().unwrap_or(w - 6).min(w - 4);
        let mut beacon_rows: Vec<i32> = row_spans.iter().map(|(y, h, _)| y + h + 2).collect();
        beacon_rows.push(11);
        beacon_rows.sort_unstable();
        beacon_rows.dedup();
        let step = cfg.beacon_step.max(3);
        for (bi, &by) in beacon_rows.iter().enumerate() {
            if by < 10 {
                continue;
            }
            let phase = if bi % 2 == 0 { 0 } else { step / 2 };
            let mut bx = 4 + phase;
            while bx + 3 <= content_w.min(w - 5) {
                let r = Rect::new(bx, by, 3, 3);
                let blocked = r
                    .tiles()
                    .any(|(x, y)| occ.contains(&(x, y)) || x < 1 || y < 1 || x >= w - 1 || y >= h_est - 1);
                if !blocked {
                    beacons.push((bx, by));
                    for (x, y) in r.tiles() {
                        occ.insert((x, y));
                    }
                }
                bx += step;
            }
        }
        let max_y = placed
            .iter()
            .map(|p| p.3 + 5)
            .chain(beacons.iter().map(|b| b.1 + 3))
            .chain(row_spans.iter().map(|(y, h, _)| y + h + 5))
            .max()
            .unwrap_or(60);
        let mut h_new = (max_y + 4).max(60);
        if h_new % 2 != 0 {
            h_new += 1;
        }
        if h_new == h_est {
            // h_est is final; reservations align.
            break;
        }
        h_est = h_new;
    }
    let h = h_est;
    let reserved = service_rects(w, h);

    let mut layout = Layout::new(w, h);
    // Corner substations (external power tie-in for all four 2x2 copies).
    for (sx, sy) in [(0, 0), (w - 2, 0), (0, h - 2), (w - 2, h - 2)] {
        let spec = EntitySpec::new(ctx.protos.id("substation")?, sx, sy, NORTH);
        let _ = layout.insert(ctx.protos, spec);
    }
    // Cargo station.
    place_station(&mut layout, ctx.protos, ctx.recipes, 4, 6)?;
    for (pid, rid, x, y, mods) in &placed {
        let mut spec = EntitySpec::new(*pid, *x, *y, NORTH).with_modules(mods);
        if *rid != u32::MAX {
            spec = spec.with_recipe(*rid);
        }
        if layout.insert(ctx.protos, spec).is_err() {
            return None;
        }
    }
    let beacon_proto = ctx.protos.id("beacon")?;
    let beacon_mods: Vec<u8> = match cfg.mode {
        Mode::Speed => vec![spd2, spd2],
        Mode::Hybrid => vec![spd2, eff2],
        Mode::Eff => vec![eff2, eff2],
    };
    for &(bx, by) in &beacons {
        let spec = EntitySpec::new(beacon_proto, bx, by, NORTH).with_modules(&beacon_mods);
        if layout.insert(ctx.protos, spec).is_err() {
            return None;
        }
    }
    // Roboports in reserved service bands.
    let mut rp_count = 0usize;
    for r in &reserved {
        if r.width() == 4 && r.height() == 4 {
            let spec = EntitySpec::new(ctx.protos.id("roboport")?, r.x0, r.y0, NORTH);
            if layout.insert(ctx.protos, spec).is_ok() {
                rp_count += 1;
            }
        }
    }
    if rp_count == 0 {
        return None;
    }
    let prob_opt = build_routing_problem_for_layout(
        &layout,
        ctx.catalog,
        ctx.protos,
        ctx.recipes,
        AllowedModes::default(),
    );
    let (prob, _spm) = prob_opt?;
    let routed = ProductionRouter.route(&prob).layout;
    let mut out = routed;
    let ids: Vec<_> = out.ids().collect();
    for id in ids {
        if ctx.protos.get(out.proto(id)).name == "roboport" {
            out.logistics_mut(id).robots = 350;
        }
    }
    Some(out)
}

fn service_rects(w: i32, h: i32) -> Vec<Rect> {
    let mut rects = Vec::new();
    let ys = [23i32, (h - 28).max(23)];
    let mut seen = HashSet::new();
    for y in ys {
        if y < 0 || y + 4 > h {
            continue;
        }
        let mut x = 23;
        // Only legal central x positions keep the 50x50 logistic box inside the stamp.
        let xmax = w - 24 - 4;
        while x <= xmax {
            if seen.insert((x, y)) {
                rects.push(Rect::new(x, y, 4, 4));
            }
            x += 4;
            if rects.len() >= 16 {
                break;
            }
        }
    }
    // Corner power anchors are also reserved so machines don't block them.
    rects.push(Rect::new(0, 0, 2, 2));
    rects.push(Rect::new(w - 2, 0, 2, 2));
    rects.push(Rect::new(0, h - 2, 2, 2));
    rects.push(Rect::new(w - 2, h - 2, 2, 2));
    rects.push(Rect::new(4, 4, 24, 6));
    rects
}

fn place_station(
    layout: &mut Layout,
    protos: &ProtoTable,
    _recipes: &RecipeIndex,
    x: i32,
    y: i32,
) -> Option<()> {
    for dx in (0..24).step_by(2) {
        let pid = protos.id("straight-rail")?;
        let _ = layout.insert(protos, EntitySpec::new(pid, x + dx, y, EAST));
    }
    let stop = layout
        .insert(
            protos,
            EntitySpec::new(protos.id("train-stop")?, x + 22, y + 2, EAST),
        )
        .ok()?;
    layout.logistics_mut(stop).station = Some("Nauvis imports".into());
    for (dx, items) in [10, 3].into_iter().zip(EXTERNAL_SOLID_INPUTS.chunks(3)) {
        let wagon = layout
            .insert(
                protos,
                EntitySpec::new(protos.id("cargo-wagon")?, x + dx, y, EAST),
            )
            .ok()?;
        for (i, &item) in items.iter().enumerate() {
            layout.logistics_mut(wagon).cargo.push((item.into(), 100));
            let px = x + dx + 1 + i as i32;
            let arm = layout
                .insert(
                    protos,
                    EntitySpec::new(protos.id("bulk-inserter")?, px, y - 1, 8),
                )
                .ok()?;
            layout.logistics_mut(arm).filters.push(item.into());
            let _ = layout.insert(
                protos,
                EntitySpec::new(protos.id("passive-provider-chest")?, px, y - 2, NORTH),
            );
        }
    }
    Some(())
}
