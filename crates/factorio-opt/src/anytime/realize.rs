//! Deterministic `FactoryGenome -> Layout` realization, then routing + verification.
//! No coordinates are fixed: every rail, machine and beacon position comes from
//! the genome, with spiral nudging when two genes collide.
use factorio_data::Catalog;
use factorio_eval::bridge::RecipeIndex;
use factorio_layout::{EntitySpec, Layout, ProtoTable};

use super::genome::{FactoryGenome, ModuleChoice, StationKind};
use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{build_routing_problem_for_layout, default_machine_for_category, verify_and_evaluate_factory, FactoryGrade};

pub struct Ctx<'a> {
    pub catalog: &'a Catalog,
    pub protos: &'a ProtoTable,
    pub recipes: &'a RecipeIndex,
}

/// Per-tile occupancy. `hard` = footprints, rails, stations, poles. `keep` = machine
/// service strips: they block footprints and beacons, but two facing machines may
/// share one strip (a shared requester alley).
struct Grid {
    w: i32,
    h: i32,
    hard: Vec<bool>,
    keep: Vec<bool>,
    arm: Vec<bool>,
}

impl Grid {
    fn new(w: i32, h: i32) -> Self {
        Self { w, h, hard: vec![false; (w * h) as usize], keep: vec![false; (w * h) as usize], arm: vec![false; (w * h) as usize] }
    }
    fn inside(&self, x: i32, y: i32, rw: i32, rh: i32) -> bool {
        x >= 0 && y >= 0 && x + rw <= self.w && y + rh <= self.h
    }
    fn free_rect(&self, x: i32, y: i32, rw: i32, rh: i32) -> bool {
        self.inside(x, y, rw, rh) && (y..y + rh).all(|ty| (x..x + rw).all(|tx| {
            let i = (ty * self.w + tx) as usize;
            !self.hard[i] && !self.keep[i] && !self.arm[i]
        }))
    }
    /// Free of hard and arm tiles: chest rows of two facing strips may coincide.
    fn chest_free(&self, x: i32, y: i32, rw: i32, rh: i32) -> bool {
        self.inside(x, y, rw, rh) && (y..y + rh).all(|ty| (x..x + rw).all(|tx| {
            let i = (ty * self.w + tx) as usize;
            !self.hard[i] && !self.arm[i]
        }))
    }
    fn mark_arm(&mut self, (x, y, rw, rh): (i32, i32, i32, i32)) {
        for ty in y.max(0)..(y + rh).min(self.h) {
            for tx in x.max(0)..(x + rw).min(self.w) {
                self.arm[(ty * self.w + tx) as usize] = true;
            }
        }
    }
    /// Free of hard tiles (keep strips allowed); out-of-stamp tiles count as blocked.
    fn soft_free(&self, x: i32, y: i32, rw: i32, rh: i32) -> bool {
        self.inside(x, y, rw, rh) && (y..y + rh).all(|ty| (x..x + rw).all(|tx| !self.hard[(ty * self.w + tx) as usize]))
    }
    fn mark(&mut self, x: i32, y: i32, rw: i32, rh: i32) {
        for ty in y.max(0)..(y + rh).min(self.h) {
            for tx in x.max(0)..(x + rw).min(self.w) {
                self.hard[(ty * self.w + tx) as usize] = true;
            }
        }
    }
    fn mark_keep(&mut self, x: i32, y: i32, rw: i32, rh: i32) {
        for ty in y.max(0)..(y + rh).min(self.h) {
            for tx in x.max(0)..(x + rw).min(self.w) {
                self.keep[(ty * self.w + tx) as usize] = true;
            }
        }
    }
}

/// Split a dock strip into (arm row next to the machine, chest row beyond it).
pub fn strip_rows(x: i32, y: i32, size: i32, dock: u8) -> ((i32, i32, i32, i32), (i32, i32, i32, i32)) {
    match dock {
        0 => ((x, y - 1, size, 1), (x, y - 2, size, 1)),
        4 => ((x + size, y, 1, size), (x + size + 1, y, 1, size)),
        8 => ((x, y + size, size, 1), (x, y + size + 1, size, 1)),
        _ => ((x - 1, y, 1, size), (x - 2, y, 1, size)),
    }
}

/// The 2-deep service strip (inserter row + chest row) on side `dock` of a square machine.
pub fn dock_strip(x: i32, y: i32, size: i32, dock: u8) -> (i32, i32, i32, i32) {
    match dock {
        0 => (x, y - 2, size, 2),
        4 => (x + size, y, 2, size),
        8 => (x, y + size, size, 2),
        _ => (x - 2, y, 2, size),
    }
}

/// Machines whose recipe moves fluids need free tiles around every port for pipes.
pub fn is_wet(ctx: &Ctx<'_>, recipe: Option<&str>) -> bool {
    let Some(r) = recipe else { return false };
    let d = &ctx.catalog.recipes[r];
    let fluid = |k: &Option<String>| k.as_deref() == Some("fluid");
    d.ingredients.iter().any(|i| fluid(&i.kind)) || d.results.iter().any(|o| fluid(&o.kind))
}

pub fn machine_proto<'a>(ctx: &Ctx<'a>, recipe: Option<&str>) -> &'static str {
    match recipe {
        None => "lab",
        Some(r) => default_machine_for_category(ctx.catalog.recipes[r].category.as_deref().unwrap_or("crafting")),
    }
}

pub fn footprint(ctx: &Ctx<'_>, recipe: Option<&str>) -> i32 {
    let pid = ctx.protos.id(machine_proto(ctx, recipe)).unwrap();
    ctx.protos.get(pid).size(0).0
}

/// Spiral search for the nearest square of side `size` near `(x, y)` whose footprint is
/// free, whose `pad` halo holds no hard tiles, and whose dock strip (if any) is clear of
/// hard tiles. Beacons pass `dock = None, pad = 0`.
fn spiral(grid: &Grid, x: i32, y: i32, size: i32, pad: i32, dock: Option<u8>, max_r: i32) -> Option<(i32, i32)> {
    for r in 0..=max_r {
        for dy in -r..=r {
            for dx in -r..=r {
                if dx.abs() != r && dy.abs() != r {
                    continue;
                }
                let (cx, cy) = (x + dx, y + dy);
                if !grid.free_rect(cx, cy, size, size) {
                    continue;
                }
                if pad > 0 && !grid.soft_free(cx - pad, cy - pad, size + 2 * pad, size + 2 * pad) {
                    continue;
                }
                if let Some(d) = dock {
                    // Arm row must be untouched; the chest row may coincide with a facing
                    // machine's chest row (3-row shared alley), never with its arm row.
                    let (a, c) = strip_rows(cx, cy, size, d);
                    if !grid.free_rect(a.0, a.1, a.2, a.3) || !grid.chest_free(c.0, c.1, c.2, c.3) {
                        continue;
                    }
                }
                return Some((cx, cy));
            }
        }
    }
    None
}

pub fn module_ids(p: &ProtoTable, m: ModuleChoice, slots: usize) -> Vec<u8> {
    if slots == 0 {
        return Vec::new();
    }
    let sp = p.module_id("speed-module-2").unwrap();
    let ef = p.module_id("efficiency-module-2").unwrap();
    match m {
        ModuleChoice::Speed => vec![sp; slots],
        ModuleChoice::Efficiency => vec![ef; slots],
        ModuleChoice::SpeedEff => {
            let n_sp = slots / 2;
            let mut out = vec![sp; n_sp];
            out.resize(slots, ef);
            out
        }
        ModuleChoice::Empty => Vec::new(),
    }
}

fn wagon_chest_bar(item: &str) -> Option<u32> {
    match item {
        "iron-plate" | "copper-plate" | "steel-plate" => Some(8),
        "coal" | "stone" => Some(6),
        "space-science-pack" => Some(2),
        _ => Some(4),
    }
}

/// Rect reserved for a station (x0, y0, w, h) plus its parked-stop x.
fn station_rect(kind: StationKind, x: i32, y_main: i32) -> (i32, i32, i32, i32) {
    match kind {
        StationKind::PullOffSiding => (x - 1, y_main, 68, 10),
        StationKind::DirectThrough => (x, y_main - 2, 26, 6),
    }
}

/// Place rails, stations, wagons, unload arms and buffer chests. Returns false if a
/// station does not fit (genome rejected rather than silently moved far away).
fn place_rails(g: &FactoryGenome, ctx: &Ctx<'_>, layout: &mut Layout, grid: &mut Grid) -> bool {
    let p = ctx.protos;
    let id = |n: &str| p.id(n).unwrap();
    let w = g.width;
    // Validate station boxes first: inside stamp and mutually disjoint.
    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
    for s in &g.stations {
        let y_main = g.tracks[s.track_idx];
        let r = station_rect(s.kind, s.x, y_main);
        let stop_x = match s.kind {
            StationKind::PullOffSiding => s.x + 42,
            StationKind::DirectThrough => s.x + 22,
        };
        if r.0 < 0 || r.1 < 0 || r.0 + r.2 > w || r.1 + r.3 > g.height || stop_x < 22 || stop_x > w - 4 {
            return false;
        }
        if rects.iter().any(|o| r.0 < o.0 + o.2 && o.0 < r.0 + r.2 && r.1 < o.1 + o.3 && o.1 < r.1 + r.3) {
            return false;
        }
        rects.push(r);
    }
    // Tracks must not overlap each other's station boxes / rails.
    for (i, &ty) in g.tracks.iter().enumerate() {
        for (j, s) in g.stations.iter().enumerate() {
            if s.track_idx != i {
                let r = rects[j];
                if ty + 3 > r.1 && ty - 1 < r.1 + r.3 {
                    return false;
                }
            }
        }
        for &ty2 in &g.tracks[..i] {
            if (ty - ty2).abs() < 4 {
                return false;
            }
        }
    }
    for &ty in &g.tracks {
        for rx in (0..w).step_by(2) {
            layout.insert(p, EntitySpec::new(id("straight-rail"), rx, ty, 4)).unwrap();
        }
        grid.mark(0, ty - 1, w, 4);
    }
    for (s, r) in g.stations.iter().zip(&rects) {
        let y_main = g.tracks[s.track_idx];
        grid.mark(r.0, r.1, r.2, r.3);
        let (x, y_rail) = match s.kind {
            StationKind::PullOffSiding => {
                let sx = s.x;
                let y_side = y_main + 6;
                let mut add = |n: &str, x: i32, y: i32, d: u8| {
                    layout.insert(p, EntitySpec::new(id(n), x, y, d)).unwrap();
                };
                add("curved-rail-a", sx + 1, y_main, 6);
                add("half-diagonal-rail", sx + 8, y_main + 2, 6);
                add("half-diagonal-rail", sx + 12, y_main + 4, 6);
                add("curved-rail-a", sx + 15, y_side, 14);
                for rx in (sx + 20..=sx + 44).step_by(2) {
                    add("straight-rail", rx, y_side, 4);
                }
                add("curved-rail-a", sx + 45, y_side, 4);
                add("half-diagonal-rail", sx + 52, y_main + 4, 4);
                add("half-diagonal-rail", sx + 56, y_main + 2, 4);
                add("curved-rail-a", sx + 59, y_main, 12);
                add("rail-chain-signal", sx - 1, y_main + 2, 12);
                add("rail-signal", sx + 20, y_main + 2, 12);
                add("rail-chain-signal", sx + 44, y_main + 2, 12);
                add("rail-signal", sx + 65, y_main + 2, 12);
                let x = sx + 20;
                add("rail-signal", x + 1, y_side + 2, 12);
                add("rail-chain-signal", x + 24, y_side + 2, 12);
                (x, y_side)
            }
            StationKind::DirectThrough => {
                let x = s.x;
                layout.insert(p, EntitySpec::new(id("rail-signal"), x + 1, y_main + 2, 12)).unwrap();
                layout.insert(p, EntitySpec::new(id("rail-signal"), x + 24, y_main + 2, 12)).unwrap();
                (x, y_main)
            }
        };
        let stop = layout.insert(p, EntitySpec::new(id("train-stop"), x + 22, y_rail + 2, 4)).unwrap();
        layout.logistics_mut(stop).station = Some(format!("Nauvis {}", s.w1_cargo.first().map_or("imports", |c| c.item.as_str())));
        for (dx, cargo, arms) in [(10, &s.w1_cargo, s.arms.0), (3, &s.w2_cargo, s.arms.1)] {
            if cargo.is_empty() {
                return false;
            }
            let wagon = layout.insert(p, EntitySpec::new(id("cargo-wagon"), x + dx, y_rail, 4)).unwrap();
            for c in cargo {
                layout.logistics_mut(wagon).cargo.push((c.item.clone(), c.weight));
            }
            // Arms split across cargo items in proportion to weight (at least one each).
            // PullOffSiding supports up to 5 north + 5 south arms per wagon; DirectThrough uses north only.
            let max_arms = if s.kind == StationKind::PullOffSiding { 10 } else { 5 };
            let n = (arms as usize).max(cargo.len()).min(max_arms);
            let total: u32 = cargo.iter().map(|c| c.weight).sum();
            let mut filters: Vec<&str> = cargo.iter().map(|c| c.item.as_str()).collect();
            let mut order: Vec<_> = cargo.iter().collect();
            order.sort_by_key(|c| std::cmp::Reverse(c.weight));
            let mut k = 0;
            while filters.len() < n {
                let c = order[k % order.len()];
                if c.weight * max_arms as u32 >= total || k >= order.len() {
                    filters.push(c.item.as_str());
                }
                k += 1;
            }
            filters.sort_by_key(|f| cargo.iter().position(|c| c.item == *f));
            for (i, item) in filters.iter().enumerate() {
                if i < 5 {
                    let px = x + dx + i as i32;
                    let arm = layout.insert(p, EntitySpec::new(id("bulk-inserter"), px, y_rail - 1, 8)).unwrap();
                    layout.logistics_mut(arm).filters.push((*item).to_owned());
                    let ch = layout.insert(p, EntitySpec::new(id("passive-provider-chest"), px, y_rail - 2, 0)).unwrap();
                    layout.logistics_mut(ch).bar = wagon_chest_bar(item);
                } else {
                    let px = x + dx + (i - 5) as i32;
                    let arm = layout.insert(p, EntitySpec::new(id("bulk-inserter"), px, y_rail + 2, 0)).unwrap();
                    layout.logistics_mut(arm).filters.push((*item).to_owned());
                    let ch = layout.insert(p, EntitySpec::new(id("passive-provider-chest"), px, y_rail + 3, 0)).unwrap();
                    layout.logistics_mut(ch).bar = wagon_chest_bar(item);
                }
            }
        }
    }
    true
}

/// Realize the unrouted base layout (rails + stations + machines + beacons + power anchors).
/// Also writes resolved coordinates back into the genome so later mutations start from
/// the actual geometry (Lamarckian repair).
pub fn realize_base(g: &mut FactoryGenome, ctx: &Ctx<'_>) -> Option<Layout> {
    g.normalize();
    let p = ctx.protos;
    let mut layout = Layout::new(g.width, g.height);
    let mut grid = Grid::new(g.width, g.height);
    if !place_rails(g, ctx, &mut layout, &mut grid) {
        return None;
    }
    // Power anchors near each corner: the live harness feeds each 2x2 copy from an
    // external pole ring, so one substation must sit within 18 tiles of the edge.
    let sub = p.id("substation").unwrap();
    for (cx, cy) in [(3, 3), (g.width - 5, 3), (3, g.height - 5), (g.width - 5, g.height - 5)] {
        if let Some((x, y)) = spiral(&grid, cx, cy, 2, 0, None, 8) {
            layout.insert(p, EntitySpec::new(sub, x, y, 0)).unwrap();
            grid.mark(x, y, 2, 2);
        }
    }
    // Keep the 1-tile right/bottom border clear of chests/machines because a 2x2-gap-safe
    // roboport orange zone only covers [0..W-1) x [0..H-1).
    grid.mark_keep(g.width - 1, 0, 1, g.height);
    grid.mark_keep(0, g.height - 1, g.width, 1);
    // Reserve connected, 2x2 gap-safe roboports covering all quadrants before machines
    // pack tightly, guaranteeing 100% orange coverage and healthy charging headroom.
    place_pre_roboports(g, ctx, &mut layout, &mut grid);
    // Flush packing would leave no 2x2 gaps for substations. Reserve power sites on a
    // pitch just under the substation's 18-tile coverage; the router picks among them.
    let mut py = 9;
    while py < g.height - 2 {
        let mut px = 9;
        while px < g.width - 2 {
            if grid.free_rect(px, py, 2, 2) {
                grid.mark_keep(px, py, 2, 2);
            }
            px += 16;
        }
        py += 16;
    }
    let prod2 = p.module_id("productivity-module-2").unwrap();
    // Machines: only the dock side carries a 2-tile service strip, so dry machines can
    // sit flush (spacing 0) on their other three sides, and facing strips may overlap
    // into a shared alley. Wet machines keep a ring for pipe ports.
    let mut wet_rings = Vec::new();
    for m in g.machines.iter_mut() {
        let rname = m.recipe.as_deref();
        let pname = machine_proto(ctx, rname);
        let pid = p.id(pname).unwrap();
        let size = p.get(pid).size(0).0;
        let wet = is_wet(ctx, rname);
        let pad = if wet { g.spacing.max(2) + 1 } else { g.spacing };
        let (x, y) = spiral(&grid, m.x, m.y, size, pad, Some(m.dock), 60)?;
        m.x = x;
        m.y = y;
        let slots = ctx.catalog.entity(pname).and_then(|e| e.module_slots).unwrap_or(0) as usize;
        let mods: Vec<u8> = match rname {
            None => vec![prod2; slots],
            Some(r) if ctx.catalog.recipes[r].allow_productivity => vec![prod2; slots],
            Some(_) => module_ids(p, m.modules, slots),
        };
        let mut spec = EntitySpec::new(pid, x, y, if size == 3 { m.dir } else { 0 }).with_modules(&mods);
        if let Some(r) = rname {
            spec = spec.with_recipe(ctx.recipes.id(r)?);
        }
        layout.insert(p, spec).ok()?;
        grid.mark(x, y, size, size);
        let (a, c) = strip_rows(x, y, size, m.dock);
        grid.mark_arm(a);
        grid.mark_keep(c.0, c.1, c.2, c.3);
        if wet {
            // Pipe ring blocks later machine footprints immediately and beacons later.
            grid.mark_keep(x - 2, y - 2, size + 4, size + 4);
            wet_rings.push((x, y, size));
        }
    }
    if g.allow_di {
        wire_direct_insertion(ctx, &mut layout, &mut grid);
    }
    // Pipe rings around wet machines keep at least 2 tiles clear of beacons so pipes stay clean.
    for &(x, y, s) in &wet_rings {
        let c = g.beacon_clear.max(2);
        grid.mark_keep(x - c, y - c, s + 2 * c, s + 2 * c);
    }
    let beacon = p.id("beacon").unwrap();
    for b in g.beacons.iter_mut() {
        let Some((x, y)) = spiral(&grid, b.x, b.y, 3, 0, None, 6) else { continue };
        b.x = x;
        b.y = y;
        let mods = module_ids(p, b.modules, 2);
        layout.insert(p, EntitySpec::new(beacon, x, y, 0).with_modules(&mods)).ok()?;
        grid.mark(x, y, 3, 3);
    }
    Some(layout)
}

/// Place a minimal connected set of 2x2-gap-safe roboports covering all 4 quadrants of
/// `[0..W-1) x [0..H-1)` plus a station-adjacent charging port before machines pack tightly.
/// Any 4x4 origin inside `[23..W-28] x [23..H-28]` keeps its 50x50 orange zone inside
/// `[0..W-1) x [0..H-1)`, guaranteeing zero 2x2 roboport gap violations.
fn place_pre_roboports(g: &FactoryGenome, ctx: &Ctx<'_>, layout: &mut Layout, grid: &mut Grid) {
    let xlo = 23;
    let xhi = g.width - 28;
    let ylo = 23;
    let yhi = g.height - 28;
    if xlo > xhi || ylo > yhi {
        return;
    }
    let rp_id = ctx.protos.id("roboport").unwrap();
    let cx = (xlo + xhi) / 2;
    let cy = (ylo + yhi) / 2;

    // Build a grid of anchor columns/rows spaced by <= 46 tiles (<= 50 orange reach) so
    // the entire [0..W-1) x [0..H-1) interior is 100% covered and one connected network.
    let mut xs = vec![xlo];
    if xhi - xlo > 46 {
        xs.push(cx);
    }
    if xhi > xlo + 4 {
        xs.push(xhi);
    }
    let mut ys = vec![ylo];
    if yhi - ylo > 46 {
        ys.push(cy);
    }
    if yhi > ylo + 4 {
        ys.push(yhi);
    }
    // Order from center outward so every newly added roboport connects to the placed set.
    let mut targets: Vec<(i32, i32)> = Vec::new();
    for &y in &ys {
        for &x in &xs {
            targets.push((x, y));
        }
    }
    targets.sort_by_key(|&(x, y)| (x - cx).abs() + (y - cy).abs());
    // Reserve at most 1 station-adjacent charging port per station (kept well spaced from
    // existing anchors so pipes have clear lanes); post-route `top_up_charging_roboports`
    // places any remaining traffic-weighted charging ports after fluid pipes are laid.
    for s in &g.stations {
        let sy = g.tracks[s.track_idx] + if s.kind == StationKind::PullOffSiding { 6 } else { 0 };
        let sx = match s.kind {
            StationKind::PullOffSiding => s.x + 29,
            StationKind::DirectThrough => s.x + 9,
        };
        targets.push((sx.clamp(xlo, xhi), sy.clamp(ylo, yhi)));
    }

    let mut placed: Vec<(i32, i32)> = Vec::new();
    for (tx, ty) in targets {
        let mut best: Option<(i32, i32, i32)> = None;
        for dy in -8..=8 {
            for dx in -8..=8 {
                let (x, y) = (tx + dx, ty + dy);
                if x < xlo || x > xhi || y < ylo || y > yhi || !grid.free_rect(x, y, 4, 4) {
                    continue;
                }
                if placed.iter().any(|&(px, py)| (px - x).abs() < 6 && (py - y).abs() < 6) {
                    continue;
                }
                if !placed.is_empty() && !placed.iter().any(|&(px, py)| (px - x).abs() <= 50 && (py - y).abs() <= 50) {
                    continue;
                }
                let d = dx * dx + dy * dy;
                if best.map_or(true, |b| d < b.0) {
                    best = Some((d, x, y));
                }
            }
        }
        if let Some((_, x, y)) = best {
            if let Ok(id) = layout.insert(ctx.protos, EntitySpec::new(rp_id, x, y, 0)) {
                layout.logistics_mut(id).robots = 54;
                grid.mark(x, y, 4, 4);
                placed.push((x, y));
            }
        }
    }
}

/// Emergent direct insertion: wherever a dry producer and a dry consumer of one of its
/// products face each other across exactly one free tile, put a bulk inserter on that
/// tile (up to two per pair). The router then only bot-feeds what DI cannot cover.
fn wire_direct_insertion(ctx: &Ctx<'_>, layout: &mut Layout, grid: &mut Grid) {
    use factorio_layout::Role;
    let p = ctx.protos;
    let bulk = p.id("bulk-inserter").unwrap();
    let ms: Vec<_> = layout
        .ids()
        .filter(|&id| p.get(layout.proto(id)).role == Role::Machine)
        .map(|id| {
            let r = layout.recipe(id).and_then(|r| ctx.recipes.name(r)).map(str::to_owned);
            (id, layout.rect(p, id), r)
        })
        .collect();
    let outs = |r: &Option<String>| -> Vec<String> {
        r.as_ref().map(|r| ctx.catalog.recipes[r].results.iter().map(|o| o.name.clone()).collect()).unwrap_or_default()
    };
    let ins = |r: &Option<String>| -> Vec<String> {
        match r {
            Some(r) => ctx.catalog.recipes[r].ingredients.iter().map(|i| i.name.clone()).collect(),
            None => crate::synth::PRODUCED_SCIENCE_PACKS.iter().map(|s| s.to_string()).collect(),
        }
    };
    for (pi, &(_, pr, ref prec)) in ms.iter().enumerate() {
        if prec.is_none() || is_wet(ctx, prec.as_deref()) {
            continue;
        }
        let po = outs(prec);
        for (ci, &(_, cr, ref crec)) in ms.iter().enumerate() {
            if pi == ci || is_wet(ctx, crec.as_deref()) || !ins(crec).iter().any(|i| po.contains(i)) {
                continue;
            }
            // Gap tiles: exactly one tile between the two footprints along one axis.
            let mut tiles = Vec::new();
            if cr.x0 == pr.x1 + 1 || pr.x0 == cr.x1 + 1 {
                let (x, dir) = if cr.x0 == pr.x1 + 1 { (pr.x1, 12) } else { (cr.x1, 4) };
                for y in pr.y0.max(cr.y0)..pr.y1.min(cr.y1) {
                    tiles.push((x, y, dir));
                }
            } else if cr.y0 == pr.y1 + 1 || pr.y0 == cr.y1 + 1 {
                let (y, dir) = if cr.y0 == pr.y1 + 1 { (pr.y1, 0) } else { (cr.y1, 8) };
                for x in pr.x0.max(cr.x0)..pr.x1.min(cr.x1) {
                    tiles.push((x, y, dir));
                }
            }
            let mut n = 0;
            for (x, y, dir) in tiles {
                if n >= 2 || !grid.free_rect(x, y, 1, 1) {
                    continue;
                }
                // Inserter `dir` points at its pickup; verify pickup = producer, drop = consumer.
                let (pick, drop) = crate::router::inserter_pickup_drop("bulk-inserter", x, y, dir);
                if !pr.contains_tile(pick.0, pick.1) || !cr.contains_tile(drop.0, drop.1) {
                    continue;
                }
                if layout.insert(p, EntitySpec::new(bulk, x, y, dir)).is_ok() {
                    grid.mark(x, y, 1, 1);
                    n += 1;
                }
            }
        }
    }
}

/// Full pipeline: realize, route with the shared production router, verify with the
/// frozen independent verifier. If bot charging utilization exceeds 0.50, add connected
/// gap-safe powered roboports near high-traffic zones and re-verify so live Factorio
/// does not build a 200-bot charging queue.
pub fn evaluate(g: &mut FactoryGenome, ctx: &Ctx<'_>, label: &str) -> Option<(Layout, FactoryGrade)> {
    let base = realize_base(g, ctx)?;
    let allowed = AllowedModes { direct_insertion: g.allow_di, belts: g.allow_belts, bots: true };
    let (problem, _) = build_routing_problem_for_layout(&base, ctx.catalog, ctx.protos, ctx.recipes, allowed)?;
    let mut routed = crate::ProductionRouter.route(&problem).layout;
    let total_ips = scale_live_logistics(&mut routed, ctx, &problem);
    let mut grade = verify_and_evaluate_factory(label, &routed, ctx.catalog, ctx.protos, ctx.recipes, crate::synth::DEFAULT_MIN_SPM);
    // Under the live-calibrated 3.20x robot flight model, keep charging_utilization <= 0.48
    // (also rescuing layouts that failed solely due to >1.00 charging saturation) so live
    // 2x2 Factorio charging pads stay comfortably below saturation with minimal queues.
    if grade.bot_charging_utilization > 0.48 {
        let extra = ((grade.roboport_count as f64 * (grade.bot_charging_utilization / 0.40 - 1.0)).ceil() as usize).clamp(1, 40);
        if top_up_charging_roboports(&mut routed, ctx, &problem, extra, total_ips) > 0 {
            let g2 = verify_and_evaluate_factory(label, &routed, ctx.catalog, ctx.protos, ctx.recipes, crate::synth::DEFAULT_MIN_SPM);
            if g2.valid || (!grade.valid && g2.bot_charging_utilization < grade.bot_charging_utilization) {
                grade = g2;
            }
        }
    }
    Some((routed, grade))
}

fn allocate_wagon_slots_local(cargo: &[(String, u32)]) -> Vec<(&str, u32)> {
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
        let Some((idx, _)) = out.iter().enumerate().max_by_key(|(_, (_, s))| *s) else { break };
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

/// Coupled 2x2 live train cadence check: models `control.lua`'s OR-departure condition
/// (`T_empty = min_i cargo_i / demand_i`), shared 2x2 depot reload cycle
/// (`2 * (max_i(T_empty * demand_i / depot_ips_i) + 5s) <= 0.92 * T_empty`), and
/// mainline blocking when `k` `DirectThrough` stops share a mainline row (v2 single-item
/// trains: 40 slots of one item per wagon, 10 depot bulk loaders per wagon).
fn live_train_cadence_ok(
    layout: &Layout,
    ctx: &Ctx<'_>,
    flow: &factorio_eval::flow::FlowReport,
    spm: f64,
) -> bool {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use crate::router::{inserter_pickup_drop, inserter_throughput_ips};
    use crate::synth::EXTERNAL_SOLID_INPUTS;

    const BULK_IPS: f64 = 27.692307692307693;
    // Live 2x2 measurements show ~7.5s braking/pull-in/pull-out overhead per depot cycle
    // (17-20s total per train on a 6-item mixed depot bay), capping single-station 6-item
    // stamps around ~55-60 SPM/stamp and requiring twin split stations above that.
    const DEPOT_SWAP_SECS: f64 = 7.5;
    const STATION_SWAP_SECS: f64 = 10.0;

    let mut demand_ips: BTreeMap<&str, f64> = BTreeMap::new();
    for g in &flow.groups {
        if g.rate_crafts_per_s <= 1e-9 {
            continue;
        }
        if let Some(rec) = ctx.catalog.recipes.get(&g.recipe) {
            for ing in &rec.ingredients {
                if EXTERNAL_SOLID_INPUTS.contains(&ing.name.as_str()) {
                    *demand_ips.entry(ing.name.as_str()).or_default() += g.rate_crafts_per_s * ing.amount;
                }
            }
        }
    }
    if spm > 1e-6 {
        // Space science pack consumption equals pack SPM / 60 (packs consumed by labs).
        // With lab prod2 (+12%), pack rate = spm / 60 / lab_prod; conservatively use spm / 60.
        *demand_ips.entry("space-science-pack").or_default() += spm / 60.0;
    }
    if demand_ips.is_empty() {
        return true;
    }

    let p = ctx.protos;
    let mut east_rails: HashSet<(i32, i32)> = HashSet::new();
    let mut stops: Vec<(i32, i32)> = Vec::new();
    let mut wagons: Vec<(factorio_layout::EntityId, i32, i32, factorio_layout::geometry::Rect)> = Vec::new();
    for id in layout.ids() {
        let name = p.get(layout.proto(id)).name.as_str();
        let (x, y) = layout.pos(id);
        match name {
            "straight-rail" if layout.dir(id) == 4 => {
                east_rails.insert((x, y));
            }
            "train-stop" if layout.dir(id) == 4 => stops.push((x, y)),
            "cargo-wagon" => wagons.push((id, x, y, layout.rect(p, id))),
            _ => {}
        }
    }
    if stops.is_empty() || wagons.is_empty() {
        return true;
    }
    let has_full_row = |ry: i32| (0..layout.width).step_by(2).all(|rx| east_rails.contains(&(rx, ry)));

    // Unloading inserter ips per (wagon, item).
    let mut unload_by_wagon: HashMap<(factorio_layout::EntityId, String), f64> = HashMap::new();
    for id in layout.ids() {
        let aname = p.get(layout.proto(id)).name.as_str();
        let rate = inserter_throughput_ips(aname);
        if rate <= 0.0 {
            continue;
        }
        let (ax, ay) = layout.pos(id);
        let (pick, _) = inserter_pickup_drop(aname, ax, ay, layout.dir(id));
        let Some(&(wid, _, _, _)) = wagons.iter().find(|(_, _, _, r)| r.contains_tile(pick.0, pick.1)) else {
            continue;
        };
        let filters = &layout.logistics(id).filters;
        for (item, _) in &layout.logistics(wid).cargo {
            if filters.is_empty() || filters.iter().any(|f| f == item) {
                *unload_by_wagon.entry((wid, item.clone())).or_default() += rate;
            }
        }
    }

    // Per-station manifest: item -> (cargo_items, depot_ips, unload_ips).
    struct StationInfo {
        direct: bool,
        row: i32,
        items: BTreeMap<String, (f64, f64, f64)>,
    }
    let mut stations: Vec<StationInfo> = Vec::new();
    for &(sx, sy) in &stops {
        let ry = sy - 2;
        let direct = has_full_row(ry);
        let mut items: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
        for &(wid, wx, wy, _) in &wagons {
            if (wy - ry).abs() > 1 {
                continue;
            }
            let dx = sx - wx;
            // Blueprint cargo-wagon top-left is stop.x - 12 (w1) or stop.x - 19 (w2); allow +/-3.
            if !((8..=15).contains(&dx) || (15..=22).contains(&dx)) {
                continue;
            }
            let alloc = allocate_wagon_slots_local(&layout.logistics(wid).cargo);
            let n_items = alloc.len().max(1);
            for (idx, (item, slots)) in alloc.iter().enumerate() {
                let stack = ctx.catalog.item(item).map(|it| it.stack_size as f64).unwrap_or(100.0);
                let cargo_items = (*slots as f64) * stack;
                let depot_loaders = (10 / n_items) + usize::from(idx < (10 % n_items));
                let depot_ips = (depot_loaders.max(1) as f64) * BULK_IPS;
                let unload_ips = unload_by_wagon.get(&(wid, (*item).to_string())).copied().unwrap_or(0.0);
                let e = items.entry((*item).to_string()).or_insert((0.0, 0.0, 0.0));
                e.0 += cargo_items;
                e.1 += depot_ips;
                e.2 += unload_ips;
            }
        }
        if !items.is_empty() {
            stations.push(StationInfo { direct, row: ry, items });
        }
    }
    if stations.is_empty() {
        return true;
    }

    // Total cargo capacity per item across stations, used to split shared items proportionally.
    let mut total_cargo: HashMap<&str, f64> = HashMap::new();
    for st in &stations {
        for (it, &(c, _, _)) in &st.items {
            *total_cargo.entry(it.as_str()).or_default() += c;
        }
    }

    // k direct stops sharing one mainline row block each other serially across the 2x2 grid.
    let mut direct_k: HashMap<i32, usize> = HashMap::new();
    for st in stations.iter().filter(|s| s.direct) {
        *direct_k.entry(st.row).or_default() += 1;
    }
    for st in &stations {
        let mut t_empty = f64::INFINITY;
        let mut assigned: Vec<(&str, f64, f64, f64, f64)> = Vec::new();
        for (it, &(cargo, dep_ips, unl_ips)) in &st.items {
            let Some(&tot_d) = demand_ips.get(it.as_str()) else { continue };
            let tot_c = total_cargo.get(it.as_str()).copied().unwrap_or(0.0);
            if tot_d <= 1e-9 || tot_c <= 1e-9 {
                continue;
            }
            let d = tot_d * (cargo / tot_c);
            t_empty = t_empty.min(cargo / d);
            assigned.push((it.as_str(), d, cargo, dep_ips, unl_ips));
        }
        if !t_empty.is_finite() || assigned.is_empty() {
            continue;
        }
        let mut max_reload = 0.0f64;
        let mut max_unload = 0.0f64;
        for &(_, d, _, dep_ips, unl_ips) in &assigned {
            if dep_ips <= 1e-9 || unl_ips <= 1e-9 {
                return false;
            }
            let used = t_empty * d;
            max_reload = max_reload.max(used / dep_ips);
            max_unload = max_unload.max(used / unl_ips);
            // Station unload rate must exceed demand across the active window after swap time.
            let min_unl = d * ((t_empty + STATION_SWAP_SECS) / t_empty) * 1.05;
            if unl_ips < min_unl {
                return false;
            }
        }
        // Two horizontal 2x2 copies share one depot bay per rail row.
        let t_reload = max_reload + DEPOT_SWAP_SECS;
        if 2.0 * t_reload > 0.92 * t_empty {
            return false;
        }
        // On a DirectThrough stop, stamp (0, gy) physically blocks stamp (1, gy) while parked.
        let k = direct_k.get(&st.row).copied().unwrap_or(0) as f64;
        if st.direct && 2.0 * k * (max_unload + STATION_SWAP_SECS) > 0.85 * t_empty {
            return false;
        }
    }
    true
}

/// Live-warmup stability check:
/// 1) Coupled 2x2 train cadence (OR-departure + shared depot reload + DirectThrough blocking).
/// 2) Shared upstream intermediate/oil pools keep >= 6% headroom (util <= 0.94) so empty
///    downstream buffers fill well within the 10-minute live warmup.
/// 3) No strictly redundant over-built science-pack or red-circuit-sink assemblers.
pub fn live_balance_ok(layout: &Layout, ctx: &Ctx<'_>) -> bool {
    use std::collections::{BTreeMap, HashMap};
    use factorio_eval::bridge::{evaluate_layout, LayoutEvalConfig};

    let mut powered = ctx.protos.clone();
    for p in &mut powered.entities {
        p.powered = false;
    }
    let mut clean = layout.clone();
    crate::synth::stamp_recipe_fluids(&mut clean, ctx.protos, ctx.recipes);
    let Ok(rep) = evaluate_layout(&clean, &powered, ctx.catalog, ctx.recipes, &LayoutEvalConfig::default()) else {
        return false;
    };
    let a = rep.analytical;
    if !live_train_cadence_ok(layout, ctx, &a.flow, a.spm) {
        return false;
    }

    let mut acc: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for g in &a.flow.groups {
        let e = acc.entry(g.recipe.clone()).or_insert((0.0, 0.0));
        e.0 += g.rate_crafts_per_s;
        e.1 += g.capacity_crafts_per_s;
    }
    let util: HashMap<&str, f64> = acc
        .iter()
        .map(|(r, &(rate, cap))| (r.as_str(), if cap > 1e-12 { (rate / cap).clamp(0.0, 1.0) } else { 0.0 }))
        .collect();

    let mut rec_counts: HashMap<&str, usize> = HashMap::new();
    for id in layout.ids() {
        if let Some(rid) = layout.recipe(id) {
            if let Some(name) = ctx.recipes.name(rid) {
                *rec_counts.entry(name).or_default() += 1;
            }
        }
    }
    let max_pack_u = crate::synth::PRODUCED_SCIENCE_PACKS
        .iter()
        .filter_map(|&pk| util.get(pk).copied())
        .fold(0.0f64, f64::max);
    if max_pack_u <= 1e-6 {
        return false;
    }

    // Key dry shared upstream pools need warmup fill reserve so downstream pack/module chests
    // fill within the 10-minute live warmup instead of starving sibling branches (e.g.
    // stone-wall vs electric-furnace on stone-brick, automation vs logistic on gears).
    for &(r, max_u) in &[
        ("plastic-bar", 0.94),
        ("advanced-circuit", 0.94),
        ("electronic-circuit", 0.94),
        ("stone-brick", 0.92),
        ("iron-gear-wheel", 0.92),
    ] {
        if util.get(r).copied().unwrap_or(0.0) > max_u {
            return false;
        }
    }

    for &pk in crate::synth::PRODUCED_SCIENCE_PACKS {
        let cnt = rec_counts.get(pk).copied().unwrap_or(0);
        let u = util.get(pk).copied().unwrap_or(0.0);
        // Normalize against the tightest science pack (`max_pack_u`) so lab-bound balanced
        // factories pass while genuinely lopsided pack overbuilds are rejected.
        let rel_u = (u / max_pack_u).clamp(0.0, 1.0);
        if cnt >= 2 {
            let redundant_thresh = 0.78 * (cnt - 1) as f64 / cnt as f64;
            if rel_u < redundant_thresh {
                return false;
            }
        }
    }
    // Prevent grossly over-built expensive red-circuit/plastic sinks from hoarding during warmup.
    for &sink in &["productivity-module", "low-density-structure", "processing-unit", "electric-furnace"] {
        let cnt = rec_counts.get(sink).copied().unwrap_or(0);
        let u = util.get(sink).copied().unwrap_or(0.0);
        if cnt >= 2 && u < 0.62 * (cnt - 1) as f64 / cnt as f64 {
            return false;
        }
    }
    true
}

/// Merge facing machines' requester chests across shared 3-tile alleys: if requester `r2`
/// feeds machine `m2` and another requester `r1` is reachable from `m2` via a 1-tile
/// cardinal bulk inserter on a free tile (or `a2`'s tile), merge `r2`'s requests into
/// `r1`, re-seat `m2`'s inserter to pick from `r1`, and delete `r2`.
fn merge_shared_requesters(routed: &mut Layout, ctx: &Ctx<'_>) {
    use std::collections::{BTreeMap, HashMap};
    use factorio_layout::Role;
    use crate::router::inserter_pickup_drop;

    let p = ctx.protos;
    let bulk = p.id("bulk-inserter").unwrap();
    let mut tile_ent: HashMap<(i32, i32), factorio_layout::EntityId> = HashMap::new();
    let mut blocked_tiles: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
    let mut subs: Vec<(i32, i32)> = Vec::new();
    for id in routed.ids() {
        let name = p.get(routed.proto(id)).name.as_str();
        if name == "substation" {
            subs.push(routed.pos(id));
        }
        let is_rail = matches!(name, "straight-rail" | "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" | "cargo-wagon" | "locomotive");
        for xy in routed.rect(p, id).tiles() {
            blocked_tiles.insert(xy);
            if !is_rail {
                tile_ent.insert(xy, id);
            }
        }
    }
    let is_powered = |x: i32, y: i32| -> bool {
        subs.iter().any(|&(sx, sy)| x >= sx - 8 && x < sx + 10 && y >= sy - 8 && y < sy + 10)
    };

    // Map each requester chest to the list of (arm_id, machine_id) pairs picking from it.
    let mut req_feeds: HashMap<factorio_layout::EntityId, Vec<(factorio_layout::EntityId, factorio_layout::EntityId)>> = HashMap::new();
    for id in routed.ids() {
        let aname = p.get(routed.proto(id)).name.as_str();
        if !matches!(aname, "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter") {
            continue;
        }
        let (ax, ay) = routed.pos(id);
        let (pick, drop) = inserter_pickup_drop(aname, ax, ay, routed.dir(id));
        let (Some(&src), Some(&dst)) = (tile_ent.get(&pick), tile_ent.get(&drop)) else { continue };
        if p.get(routed.proto(src)).name == "requester-chest" && p.get(routed.proto(dst)).role == Role::Machine {
            req_feeds.entry(src).or_default().push((id, dst));
        }
    }

    // Candidate single-consumer requester chests to fold into a nearby neighbor requester.
    let mut req_ids: Vec<factorio_layout::EntityId> = req_feeds.keys().copied().collect();
    req_ids.sort();
    let mut removed = std::collections::HashSet::new();
    let mut kept = std::collections::HashSet::new();
    for r2 in req_ids {
        if removed.contains(&r2) || kept.contains(&r2) {
            continue;
        }
        let Some(feeds) = req_feeds.get(&r2) else { continue };
        if feeds.len() != 1 {
            continue;
        }
        let (a2, m2) = feeds[0];
        let m2_rect = routed.rect(p, m2);
        let (a2x, a2y) = routed.pos(a2);
        let (r2x, r2y) = routed.pos(r2);

        // Search all cardinal tiles 2 away from `m2`'s perimeter for an existing requester `r1`.
        let mut target: Option<(factorio_layout::EntityId, i32, i32, u8)> = None;
        'search: for (dir, dx, dy) in [(0u8, 0, -1), (4, 1, 0), (8, 0, 1), (12, -1, 0)] {
            // Arm at `(ax, ay)` with `dir` picks from `(ax+dx, ay+dy)` and drops at `(ax-dx, ay-dy)`.
            for (mx, my) in m2_rect.tiles() {
                let (ax, ay) = (mx + dx, my + dy);
                if m2_rect.contains_tile(ax, ay) || ax < 0 || ay < 0 || ax >= routed.width || ay >= routed.height {
                    continue;
                }
                let (rx, ry) = (ax + dx, ay + dy);
                let Some(&r1) = tile_ent.get(&(rx, ry)) else { continue };
                if r1 == r2 || removed.contains(&r1) || p.get(routed.proto(r1)).name != "requester-chest" {
                    continue;
                }
                // Arm tile must be powered and either completely empty or occupied solely by `a2` / `r2`.
                if !is_powered(ax, ay) {
                    continue;
                }
                if blocked_tiles.contains(&(ax, ay)) {
                    match tile_ent.get(&(ax, ay)) {
                        Some(&occ) if occ == a2 || occ == r2 => {}
                        _ => continue,
                    }
                }
                let (pick, drop) = inserter_pickup_drop("bulk-inserter", ax, ay, dir);
                if pick != (rx, ry) || !m2_rect.contains_tile(drop.0, drop.1) {
                    continue;
                }
                // Keep merged chest requests compact (<= 8 distinct items).
                let mut merged: BTreeMap<String, u32> = BTreeMap::new();
                for (it, cnt) in &routed.logistics(r1).requests {
                    *merged.entry(it.clone()).or_default() += *cnt;
                }
                for (it, cnt) in &routed.logistics(r2).requests {
                    *merged.entry(it.clone()).or_default() += *cnt;
                }
                if merged.len() > 8 {
                    continue;
                }
                target = Some((r1, ax, ay, dir));
                break 'search;
            }
        }

        if let Some((r1, ax, ay, dir)) = target {
            let mut merged: BTreeMap<String, u32> = BTreeMap::new();
            for (it, cnt) in &routed.logistics(r1).requests {
                *merged.entry(it.clone()).or_default() += *cnt;
            }
            for (it, cnt) in &routed.logistics(r2).requests {
                *merged.entry(it.clone()).or_default() += *cnt;
            }
            let r1_reqs: Vec<(String, u32)> = merged.into_iter().map(|(k, v)| (k, v.min(600))).collect();
            let old_a2_log = routed.logistics(a2).clone();
            let old_r2_log = routed.logistics(r2).clone();
            if let (Ok(old_a2), Ok(old_r2)) = (routed.remove(a2), routed.remove(r2)) {
                if let Ok(new_arm) = routed.insert(p, EntitySpec::new(bulk, ax, ay, dir)) {
                    routed.logistics_mut(r1).requests = r1_reqs;
                    tile_ent.remove(&(a2x, a2y));
                    tile_ent.remove(&(r2x, r2y));
                    blocked_tiles.remove(&(a2x, a2y));
                    blocked_tiles.remove(&(r2x, r2y));
                    tile_ent.insert((ax, ay), new_arm);
                    blocked_tiles.insert((ax, ay));
                    removed.insert(r2);
                    kept.insert(r1);
                } else {
                    // Roll back cleanly if insertion failed for any reason.
                    if let Ok(id) = routed.insert(p, old_a2) {
                        *routed.logistics_mut(id) = old_a2_log;
                    }
                    if let Ok(id) = routed.insert(p, old_r2) {
                        *routed.logistics_mut(id) = old_r2_log;
                    }
                }
            }
        }
    }
}

/// Merge facing/nearby same-recipe `passive-provider-chest`s across shared alleys:
/// if provider `p2` receives solely from machine `m2` (recipe `R`) and another provider
/// `p1` (also receiving solely from recipe `R`, with <= 2 current feeders) is reachable
/// from `m2` via a 1-tile powered bulk inserter, redirect `m2` into `p1` and delete `p2`.
/// Cuts empty `bar = 1` warmup buffer volume in half without cross-item deadlock risk.
fn merge_shared_providers(routed: &mut Layout, ctx: &Ctx<'_>) {
    use std::collections::{HashMap, HashSet};
    use factorio_layout::Role;
    use crate::router::inserter_pickup_drop;

    let p = ctx.protos;
    let bulk = p.id("bulk-inserter").unwrap();
    let mut tile_ent: HashMap<(i32, i32), factorio_layout::EntityId> = HashMap::new();
    let mut blocked_tiles: HashSet<(i32, i32)> = HashSet::new();
    let mut subs: Vec<(i32, i32)> = Vec::new();
    let mut wagon_tiles: HashSet<(i32, i32)> = HashSet::new();
    for id in routed.ids() {
        let name = p.get(routed.proto(id)).name.as_str();
        if name == "substation" {
            subs.push(routed.pos(id));
        }
        if name == "cargo-wagon" {
            for xy in routed.rect(p, id).tiles() {
                wagon_tiles.insert(xy);
                blocked_tiles.insert(xy);
            }
            continue;
        }
        let is_rail = matches!(name, "straight-rail" | "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" | "locomotive");
        for xy in routed.rect(p, id).tiles() {
            blocked_tiles.insert(xy);
            if !is_rail {
                tile_ent.insert(xy, id);
            }
        }
    }
    let is_powered = |x: i32, y: i32| -> bool {
        subs.iter().any(|&(sx, sy)| x >= sx - 8 && x < sx + 10 && y >= sy - 8 && y < sy + 10)
    };

    // Map each passive-provider-chest to its (arm_id, producer_machine_id, recipe_id) feeders.
    let mut prov_feeders: HashMap<factorio_layout::EntityId, Vec<(factorio_layout::EntityId, factorio_layout::EntityId, u32)>> = HashMap::new();
    let mut wagon_chests: HashSet<factorio_layout::EntityId> = HashSet::new();
    for id in routed.ids() {
        let aname = p.get(routed.proto(id)).name.as_str();
        if !matches!(aname, "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter") {
            continue;
        }
        let (ax, ay) = routed.pos(id);
        let (pick, drop) = inserter_pickup_drop(aname, ax, ay, routed.dir(id));
        if wagon_tiles.contains(&pick) {
            if let Some(&dst) = tile_ent.get(&drop) {
                wagon_chests.insert(dst);
            }
            continue;
        }
        let (Some(&src), Some(&dst)) = (tile_ent.get(&pick), tile_ent.get(&drop)) else { continue };
        if p.get(routed.proto(src)).role == Role::Machine && p.get(routed.proto(dst)).name == "passive-provider-chest" {
            if let Some(rid) = routed.recipe(src) {
                prov_feeders.entry(dst).or_default().push((id, src, rid));
            }
        }
    }

    let mut prov_ids: Vec<factorio_layout::EntityId> = prov_feeders.keys().copied().collect();
    prov_ids.sort();
    let mut removed: HashSet<factorio_layout::EntityId> = HashSet::new();
    let mut kept: HashSet<factorio_layout::EntityId> = HashSet::new();
    let mut feeder_count: HashMap<factorio_layout::EntityId, usize> =
        prov_feeders.iter().map(|(&k, v)| (k, v.len())).collect();
    let mut prov_recipe: HashMap<factorio_layout::EntityId, u32> = HashMap::new();
    for (&pid, feeders) in &prov_feeders {
        if !wagon_chests.contains(&pid) && !feeders.is_empty() && feeders.iter().all(|f| f.2 == feeders[0].2) {
            prov_recipe.insert(pid, feeders[0].2);
        }
    }

    for p2 in prov_ids {
        if removed.contains(&p2) || kept.contains(&p2) || wagon_chests.contains(&p2) {
            continue;
        }
        let Some(feeders) = prov_feeders.get(&p2) else { continue };
        if feeders.len() != 1 {
            continue;
        }
        let (a2, m2, rid2) = feeders[0];
        let m2_rect = routed.rect(p, m2);
        let (a2x, a2y) = routed.pos(a2);
        let (p2x, p2y) = routed.pos(p2);

        let mut target: Option<(factorio_layout::EntityId, i32, i32, u8)> = None;
        'search: for (dir, dx, dy) in [(0u8, 0, -1), (4, 1, 0), (8, 0, 1), (12, -1, 0)] {
            // Arm at (ax, ay) picking from m2 at (ax+dx, ay+dy) drops into p1 at (ax-dx, ay-dy).
            for (mx, my) in m2_rect.tiles() {
                let (ax, ay) = (mx - dx, my - dy);
                if m2_rect.contains_tile(ax, ay) || ax < 0 || ay < 0 || ax >= routed.width || ay >= routed.height {
                    continue;
                }
                let (px, py) = (ax - dx, ay - dy);
                let Some(&p1) = tile_ent.get(&(px, py)) else { continue };
                if p1 == p2 || removed.contains(&p1) || wagon_chests.contains(&p1) {
                    continue;
                }
                if prov_recipe.get(&p1) != Some(&rid2) {
                    continue;
                }
                if feeder_count.get(&p1).copied().unwrap_or(0) >= 3 {
                    continue;
                }
                if !is_powered(ax, ay) {
                    continue;
                }
                if blocked_tiles.contains(&(ax, ay)) {
                    match tile_ent.get(&(ax, ay)) {
                        Some(&occ) if occ == a2 || occ == p2 => {}
                        _ => continue,
                    }
                }
                let (pick, drop) = inserter_pickup_drop("bulk-inserter", ax, ay, dir);
                if !m2_rect.contains_tile(pick.0, pick.1) || drop != (px, py) {
                    continue;
                }
                target = Some((p1, ax, ay, dir));
                break 'search;
            }
        }

        if let Some((p1, ax, ay, dir)) = target {
            let old_a2_log = routed.logistics(a2).clone();
            let old_p2_log = routed.logistics(p2).clone();
            if let (Ok(old_a2), Ok(old_p2)) = (routed.remove(a2), routed.remove(p2)) {
                if let Ok(new_arm) = routed.insert(p, EntitySpec::new(bulk, ax, ay, dir)) {
                    tile_ent.remove(&(a2x, a2y));
                    tile_ent.remove(&(p2x, p2y));
                    blocked_tiles.remove(&(a2x, a2y));
                    blocked_tiles.remove(&(p2x, p2y));
                    tile_ent.insert((ax, ay), new_arm);
                    blocked_tiles.insert((ax, ay));
                    removed.insert(p2);
                    kept.insert(p1);
                    *feeder_count.entry(p1).or_default() += 1;
                } else {
                    if let Ok(id) = routed.insert(p, old_a2) {
                        *routed.logistics_mut(id) = old_a2_log;
                    }
                    if let Ok(id) = routed.insert(p, old_p2) {
                        *routed.logistics_mut(id) = old_p2_log;
                    }
                }
            }
        }
    }
}

/// Add extra connected, 2x2-gap-safe, powered roboports distributed across high-IPS
/// traffic hotspots (stations + high-flow machine hubs) when charging utilization exceeds
/// threshold, then rebalance robots per port.
fn top_up_charging_roboports(
    routed: &mut Layout,
    ctx: &Ctx<'_>,
    problem: &crate::router::RoutingProblem<'_>,
    extra: usize,
    total_ips: f64,
) -> usize {
    use std::collections::HashMap;
    let p = ctx.protos;
    let rp_id = p.id("roboport").unwrap();
    let (w, h) = (routed.width, routed.height);
    let (xlo, xhi, ylo, yhi) = (23, w - 28, 23, h - 28);
    if xlo > xhi || ylo > yhi {
        return 0;
    }
    let mut occ = vec![false; (w * h) as usize];
    let mut rps: Vec<(i32, i32)> = Vec::new();
    let mut subs: Vec<(i32, i32)> = Vec::new();
    let mut entity_ips: HashMap<factorio_layout::EntityId, f64> = HashMap::new();
    for d in &problem.item_demands {
        if d.required_ips <= 1e-6 {
            continue;
        }
        if !d.consumers.is_empty() {
            let s = d.required_ips / d.consumers.len() as f64;
            for &cid in &d.consumers {
                *entity_ips.entry(cid).or_default() += s;
            }
        }
        if !d.producers.is_empty() {
            let s = d.required_ips / d.producers.len() as f64;
            for &pid in &d.producers {
                *entity_ips.entry(pid).or_default() += s;
            }
        }
    }
    let mut hotspots: Vec<(f64, f64, f64)> = Vec::new();
    for id in routed.ids() {
        let name = p.get(routed.proto(id)).name.as_str();
        let (ex, ey) = routed.pos(id);
        if name == "roboport" {
            rps.push((ex, ey));
        } else if name == "substation" {
            subs.push((ex, ey));
        } else if name == "cargo-wagon" {
            // Wagon unloading zones generate the heaviest concentrated bot departure/return traffic.
            hotspots.push((ex as f64 + 3.0, ey as f64 + 1.0, 45.0));
        } else if let Some(&w_ips) = entity_ips.get(&id) {
            if w_ips >= 2.0 {
                hotspots.push((ex as f64 + 1.5, ey as f64 + 1.5, w_ips));
            }
        }
        for (tx, ty) in routed.rect(p, id).tiles() {
            if tx >= 0 && ty >= 0 && tx < w && ty < h {
                occ[(ty * w + tx) as usize] = true;
            }
        }
    }
    if rps.is_empty() || subs.is_empty() {
        return 0;
    }
    if hotspots.is_empty() {
        hotspots.push((w as f64 * 0.5, h as f64 * 0.5, 10.0));
    }
    let powered = |x: i32, y: i32| -> bool {
        // Substation 2x2 at (sx, sy) supplies [sx-8..sx+10) x [sy-8..sy+10); roboport 4x4 intersects it.
        subs.iter().any(|&(sx, sy)| x < sx + 10 && x + 4 > sx - 8 && y < sy + 10 && y + 4 > sy - 8)
    };
    let mut added = 0;
    for _ in 0..extra {
        // Compute current local roboport coverage near each hotspot so new ports spread out
        // across EVERY busy station & circuit hub instead of piling up in one spot.
        let hs_pressure: Vec<(f64, f64, f64)> = hotspots
            .iter()
            .map(|&(hx, hy, wt)| {
                let cov: f64 = rps
                    .iter()
                    .map(|&(rx, ry)| 1.0 / (1.0 + ((rx as f64 + 2.0 - hx).hypot(ry as f64 + 2.0 - hy) / 14.0).powi(2)))
                    .sum();
                (hx, hy, wt / (0.5 + cov))
            })
            .collect();
        let mut best: Option<(f64, i32, i32)> = None;
        for y in ylo..=yhi {
            for x in xlo..=xhi {
                if !(y..y + 4).all(|ty| (x..x + 4).all(|tx| !occ[(ty * w + tx) as usize])) {
                    continue;
                }
                if !powered(x, y) {
                    continue;
                }
                if !rps.iter().any(|&(rx, ry)| (rx - x).abs() <= 50 && (ry - y).abs() <= 50) {
                    continue;
                }
                let (cx, cy) = (x as f64 + 2.0, y as f64 + 2.0);
                let score: f64 = hs_pressure
                    .iter()
                    .map(|&(hx, hy, pr)| pr / ((cx - hx).hypot(cy - hy) + 8.0))
                    .sum();
                if best.map_or(true, |b| score > b.0) {
                    best = Some((score, x, y));
                }
            }
        }
        let Some((_, x, y)) = best else { break };
        if routed.insert(p, EntitySpec::new(rp_id, x, y, 0)).is_ok() {
            for ty in y..y + 4 {
                for tx in x..x + 4 {
                    occ[(ty * w + tx) as usize] = true;
                }
            }
            rps.push((x, y));
            added += 1;
        }
    }
    if added > 0 {
        let rp_ids: Vec<_> = routed.ids().filter(|&id| p.get(routed.proto(id)).name == "roboport").collect();
        let fleet_factor = (0.018 * (routed.width + routed.height) as f64).max(3.2);
        let desired_total = (total_ips * fleet_factor).ceil().max(80.0) as u32;
        let per_port = ((desired_total + rp_ids.len() as u32 - 1) / rp_ids.len() as u32).clamp(40, 90);
        for rp in rp_ids {
            routed.logistics_mut(rp).robots = per_port;
        }
    }
    added
}

/// Merge shared facing requester & same-recipe provider chests, clamp internal provider
/// chests to `bar = 1`, size lab requesters to 4 packs/lab and intermediate requesters
/// to ~12s of flow + 2.5x recipe inputs, and balance bots per roboport (35..=75).
fn scale_live_logistics(
    routed: &mut Layout,
    ctx: &Ctx<'_>,
    problem: &crate::router::RoutingProblem<'_>,
) -> f64 {
    use std::collections::{HashMap, HashSet};
    use factorio_layout::Role;
    use crate::router::inserter_pickup_drop;

    merge_shared_requesters(routed, ctx);
    merge_shared_providers(routed, ctx);

    // Sum per-(consumer, item) required ips from the LP routing demands.
    let mut consumer_ips: HashMap<(factorio_layout::EntityId, &str), f64> = HashMap::new();
    let mut total_ips = 0.0f64;
    for d in &problem.item_demands {
        if d.consumers.is_empty() {
            continue;
        }
        total_ips += d.required_ips;
        let share = d.required_ips / d.consumers.len() as f64;
        for &cid in &d.consumers {
            *consumer_ips.entry((cid, d.item.as_str())).or_default() += share;
        }
    }

    // Map each tile to its entity so we can link requester chests -> inserters -> consumers
    // and identify wagon unloading chests (which keep larger bars).
    let mut tile_ent: HashMap<(i32, i32), factorio_layout::EntityId> = HashMap::new();
    let mut wagon_tiles: HashSet<(i32, i32)> = HashSet::new();
    let mut roboports = Vec::new();
    for id in routed.ids() {
        let name = ctx.protos.get(routed.proto(id)).name.as_str();
        if name == "roboport" {
            roboports.push(id);
        }
        if name == "cargo-wagon" {
            for xy in routed.rect(ctx.protos, id).tiles() {
                wagon_tiles.insert(xy);
            }
            continue;
        }
        if matches!(name, "straight-rail" | "curved-rail-a" | "curved-rail-b" | "half-diagonal-rail" | "locomotive") {
            continue;
        }
        for xy in routed.rect(ctx.protos, id).tiles() {
            tile_ent.insert(xy, id);
        }
    }

    // Collect consumer rate, min craft buffer, and lab feeder count per requester chest.
    let mut req_rate: HashMap<(factorio_layout::EntityId, String), f64> = HashMap::new();
    let mut req_min_craft: HashMap<(factorio_layout::EntityId, String), u32> = HashMap::new();
    let mut req_labs: HashMap<factorio_layout::EntityId, HashSet<factorio_layout::EntityId>> = HashMap::new();
    let mut wagon_chests: HashSet<factorio_layout::EntityId> = HashSet::new();
    for id in routed.ids() {
        let aname = ctx.protos.get(routed.proto(id)).name.as_str();
        if !matches!(aname, "inserter" | "fast-inserter" | "long-handed-inserter" | "bulk-inserter") {
            continue;
        }
        let (ax, ay) = routed.pos(id);
        let (pick, drop) = inserter_pickup_drop(aname, ax, ay, routed.dir(id));
        if wagon_tiles.contains(&pick) {
            if let Some(&dst) = tile_ent.get(&drop) {
                wagon_chests.insert(dst);
            }
            continue;
        }
        let (Some(&src), Some(&dst)) = (tile_ent.get(&pick), tile_ent.get(&drop)) else {
            continue;
        };
        if !matches!(ctx.protos.get(routed.proto(src)).name.as_str(), "requester-chest" | "buffer-chest") {
            continue;
        }
        if ctx.protos.get(routed.proto(dst)).role != Role::Machine {
            continue;
        }
        if ctx.protos.get(routed.proto(dst)).name == "lab" {
            req_labs.entry(src).or_default().insert(dst);
        }
        let r_ings: HashMap<&str, f64> = routed
            .recipe(dst)
            .and_then(|rid| ctx.recipes.get(rid))
            .map(|rd| rd.ingredients.iter().map(|(n, a)| (n.as_str(), *a)).collect())
            .unwrap_or_default();
        for (item, _) in &routed.logistics(src).requests {
            if let Some(&rate) = consumer_ips.get(&(dst, item.as_str())) {
                *req_rate.entry((src, item.clone())).or_default() += rate;
            }
            if let Some(&amt) = r_ings.get(item.as_str()) {
                let e = req_min_craft.entry((src, item.clone())).or_default();
                *e = (*e).max((amt * 2.5).ceil() as u32);
            }
        }
    }

    for id in routed.ids().collect::<Vec<_>>() {
        let name = ctx.protos.get(routed.proto(id)).name.as_str();
        if name == "passive-provider-chest" && !wagon_chests.contains(&id) {
            routed.logistics_mut(id).bar = Some(1);
            continue;
        }
        if !matches!(name, "requester-chest" | "buffer-chest") {
            continue;
        }
        let n_labs = req_labs.get(&id).map_or(0, |s| s.len() as u32);
        let mut reqs = routed.logistics(id).requests.clone();
        let mut changed = false;
        for (item, count) in &mut reqs {
            let rate = req_rate.get(&(id, item.clone())).copied().unwrap_or(0.0);
            let min_c = req_min_craft.get(&(id, item.clone())).copied().unwrap_or(0);
            let want = if item.ends_with("-science-pack") {
                (4 * n_labs.max(1)).clamp(4, 16)
            } else {
                let secs = if matches!(
                    item.as_str(),
                    "stone" | "stone-brick" | "steel-plate" | "stone-wall" | "electric-furnace" | "piercing-rounds-magazine"
                ) {
                    16.0
                } else {
                    12.0
                };
                let buffered = (rate * secs).ceil() as u32;
                buffered.max(min_c).clamp(6, 400)
            };
            if want != *count {
                *count = want;
                changed = true;
            }
        }
        if changed {
            routed.logistics_mut(id).requests = reqs;
        }
    }

    // Balance robots per roboport cleanly (40..=90), scaling fleet with stamp span so
    // larger twin-station layouts never hit fleet cycle-time starvation.
    if !roboports.is_empty() {
        let fleet_factor = (0.018 * (routed.width + routed.height) as f64).max(3.2);
        let desired_total = (total_ips * fleet_factor).ceil().max(80.0) as u32;
        let per_port = ((desired_total + roboports.len() as u32 - 1) / roboports.len() as u32).clamp(40, 90);
        for rp in roboports {
            routed.logistics_mut(rp).robots = per_port;
        }
    }
    total_ips
}
