//! Full-factory routing. Unlike a standalone routing puzzle, imports start in rolling stock.
use super::*;
use crate::synth::EXTERNAL_SOLID_INPUTS;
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
        // Rail centres are odd. An eastbound stop is two tiles south of its connected rail.
        // Reserve the head for the external engine and two seven-tile wagon pitches behind it.
        let mut sites = Vec::new();
        for y in (4..self.h - 2).step_by(2) {
            for x in (0..=self.w - 24).step_by(2) {
                sites.push(Pos(x, y));
            }
        }
        sites.sort_by_key(|s| s.sq(Pos(self.w / 2 - 12, self.h / 2)));
        let Some(Pos(x,y)) = sites.into_iter().find(|s| Rect::new(s.0,s.1-2,24,6).tiles().all(|(x,y)|self.free(Pos(x,y)))) else {return};
        for dx in (0..24).step_by(2) {
            self.add("straight-rail", Pos(x+dx,y), 4, 0);
        }
        let stop = self.add("train-stop",Pos(x+22,y+2),4,0);
        self.layout.logistics_mut(stop).station = Some("Nauvis imports".into());
        for (dx, items) in [10,3].into_iter().zip(EXTERNAL_SOLID_INPUTS.chunks(3)) {
            let spec = EntitySpec::new(self.protos.id("cargo-wagon").unwrap(), x+dx,y,4);
            let wagon = self.layout.insert(self.protos,spec).unwrap();
            for (i, &item) in items.iter().enumerate() {
                self.layout.logistics_mut(wagon).cargo.push((item.to_owned(),100));
                let px = x + dx + 1 + i as i32;
                let arm = self.add(BULK,Pos(px,y-1),8,0);
                self.layout.logistics_mut(arm).filters.push(item.to_owned());
                self.add(PROV_CHEST,Pos(px,y-2),0,0);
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
