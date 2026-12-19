//! Full-factory routing. Unlike a standalone routing puzzle, imports start in rolling stock.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

impl Board<'_> {
    pub(super) fn factory_items(&mut self, p: &RoutingProblem<'_>) {
        let mut orders: BTreeMap<EntityId, BTreeMap<&str, f64>> = BTreeMap::new();
        let mut outputs = BTreeSet::new();
        for d in &p.item_demands {
            outputs.extend(d.producers.iter().copied());
            for &id in &d.consumers {
                *orders.entry(id).or_default().entry(&d.item).or_default() +=
                    d.required_ips / d.consumers.len() as f64;
            }
        }
        // Each arm picks from exactly one inventory. Consolidate all inputs of a machine
        // in one requester, so the engine's recipe-aware pickup selects the next item.
        for (id, order) in orders {
            if let Some(chest) = self.dock_chest(id, false) {
                let recipe_ing: BTreeMap<&str, f64> = self
                    .layout
                    .recipe(id)
                    .and_then(|rid| p.recipes.get(rid))
                    .map(|rdef| {
                        rdef.ingredients
                            .iter()
                            .map(|(n, amt)| (n.as_str(), *amt))
                            .collect()
                    })
                    .unwrap_or_default();
                self.layout.logistics_mut(chest).requests = order
                    .into_iter()
                    .map(|(name, ips)| {
                        let count = if name.ends_with("science-pack") {
                            10
                        } else {
                            let craft_amt = recipe_ing.get(name).copied().unwrap_or(0.0);
                            let min_craft = (craft_amt * 2.5).ceil();
                            (ips * 25.0).ceil().max(min_craft).clamp(12.0, 400.0) as u32
                        };
                        (name.to_owned(), count)
                    })
                    .collect();
            }
        }
        for id in outputs {
            if let Some(chest) = self.dock_chest(id, true) {
                // Limit output provider chests to 2 stacks so overproducing branches
                // back-pressure quickly instead of starving shared intermediates.
                self.layout.logistics_mut(chest).bar = Some(2);
            }
        }
        if !self.layout.ids().any(|id| self.protos.get(self.layout.proto(id)).name == "train-stop") {
            self.station();
        }
        self.fleet();
    }

    fn dock_chest(&mut self, id: EntityId, output: bool) -> Option<EntityId> {
        let dock = self.docks(&[id], 1, output).into_iter()
            .filter(|d| self.free(d.tile))
            .max_by_key(|d| self.edge(d.tile))?;
        self.add(BULK, dock.arm, dock.dir, 0);
        Some(self.add(if output { PROV_CHEST } else { REQ_CHEST }, dock.tile, 0, 0))
    }

    fn station(&mut self) {
        // v2 contract: one item per train. Build six dedicated pull-off sidings
        // (6 tiles south of their mainline) so trains for downstream tiled copies
        // bypass every occupied station at full speed. Two 68x10 sidings share each
        // edge-to-edge mainline, packed onto as few mainlines as fit.
        const STATIONS: [(&str, u32, usize); 6] = [
            ("copper-plate", 100, 2),
            ("iron-plate", 100, 2),
            ("stone", 100, 1),
            ("coal", 100, 1),
            ("steel-plate", 100, 1),
            ("space-science-pack", 100, 1),
        ];
        let fits = |b: &Self, sx: i32, y: i32| {
            Rect::new(sx - 1, y, 68, 10)
                .tiles()
                .all(|(tx, ty)| tx >= 0 && tx < b.w && ty >= 0 && ty < b.h && b.free(Pos(tx, ty)))
        };
        let mut sites: Vec<(i32, i32)> = Vec::new();
        let mut y = 4;
        while y <= self.h - 10 && sites.len() < STATIONS.len() {
            let row_free = Rect::new(0, y, self.w, 2).tiles().all(|(tx, ty)| self.free(Pos(tx, ty)));
            let row_sites: Vec<i32> = if row_free {
                let mut xs = Vec::new();
                let mut sx = 2;
                while sx <= self.w - 66 {
                    if fits(self, sx, y) {
                        xs.push(sx);
                        sx += 70;
                    } else {
                        sx += 2;
                    }
                }
                xs
            } else {
                Vec::new()
            };
            if row_sites.is_empty() {
                y += 2;
                continue;
            }
            for rx in (0..self.w).step_by(2) {
                self.add("straight-rail", Pos(rx, y), 4, 0);
            }
            for sx in row_sites {
                if sites.len() < STATIONS.len() {
                    sites.push((sx, y));
                }
            }
            y += 10;
        }
        for (&(sx_split, y_main), &(item, weight, arms)) in sites.iter().zip(STATIONS.iter()) {
            let y_side = y_main + 6;
            self.add("curved-rail-a", Pos(sx_split + 1, y_main), 6, 0);
            self.add("half-diagonal-rail", Pos(sx_split + 8, y_main + 2), 6, 0);
            self.add("half-diagonal-rail", Pos(sx_split + 12, y_main + 4), 6, 0);
            self.add("curved-rail-a", Pos(sx_split + 15, y_side), 14, 0);
            for rx in (sx_split + 20..=sx_split + 44).step_by(2) {
                self.add("straight-rail", Pos(rx, y_side), 4, 0);
            }
            self.add("curved-rail-a", Pos(sx_split + 45, y_side), 4, 0);
            self.add("half-diagonal-rail", Pos(sx_split + 52, y_main + 4), 4, 0);
            self.add("half-diagonal-rail", Pos(sx_split + 56, y_main + 2), 4, 0);
            self.add("curved-rail-a", Pos(sx_split + 59, y_main), 12, 0);

            let x = sx_split + 20;
            let stop = self.add("train-stop", Pos(x + 22, y_side + 2), 4, 0);
            self.layout.logistics_mut(stop).station = Some(format!("Nauvis {item}"));

            self.add("rail-chain-signal", Pos(sx_split - 1, y_main + 2), 12, 0);
            self.add("rail-signal", Pos(sx_split + 20, y_main + 2), 12, 0);
            self.add("rail-chain-signal", Pos(sx_split + 44, y_main + 2), 12, 0);
            self.add("rail-signal", Pos(sx_split + 65, y_main + 2), 12, 0);
            self.add("rail-signal", Pos(x + 1, y_side + 2), 12, 0);
            self.add("rail-chain-signal", Pos(x + 24, y_side + 2), 12, 0);

            for dx in [10, 3] {
                let spec = EntitySpec::new(self.protos.id("cargo-wagon").unwrap(), x + dx, y_side, 4);
                let wagon = self.layout.insert(self.protos, spec).unwrap();
                self.layout.logistics_mut(wagon).cargo.push((item.to_owned(), weight));
                for i in 0..arms {
                    let px = x + dx + i as i32;
                    let arm = self.add(BULK, Pos(px, y_side - 1), 8, 0);
                    self.layout.logistics_mut(arm).filters.push(item.to_owned());
                    self.add(PROV_CHEST, Pos(px, y_side - 2), 0, 0);
                }
            }
        }
    }

    fn fleet(&mut self) {
        // Leave the full 50x50 coverage box inside the stamp, with at least one tile
        // of separation from the next copy. Relocate blocked sites to the nearest gap.
        let mut zones: Vec<_> = self.layout.ids().filter(|&id| self.protos.get(self.layout.proto(id)).name == ROBOPORT)
            .map(|id| self.layout.rect(self.protos,id).expand(23)).collect();
        let axis = |n: i32| {
            let span = n-52;
            let count = ((span+19)/20).max(1);
            (0..=count).map(move |i|24 + i*span/count)
        };
        for y in axis(self.h) {
            for x in axis(self.w) {
                let target = Pos(x,y);
                let mut sites = Vec::new();
                for py in (y-12).max(23)..=(y+12).min(self.h-28) {
                    for px in (x-12).max(23)..=(x+12).min(self.w-28) {
                        sites.push(Pos(px,py));
                    }
                }
                sites.sort_by_key(|s|s.sq(target));
                for s in sites {
                    let r = Rect::new(s.0,s.1,4,4);
                    if !r.tiles().all(|(x,y)| self.free(Pos(x,y))) {continue;}
                    let z = r.expand(23);
                    if zones.iter().any(|o| zone_pair_violations(o,&z,self.w,self.h,ROBOPORT_ZONE_GAP)>0) {continue;}
                    let id = self.add(ROBOPORT,s,0,0);
                    self.layout.logistics_mut(id).robots = 50;
                    zones.push(z);
                    break;
                }
            }
        }
    }
}
