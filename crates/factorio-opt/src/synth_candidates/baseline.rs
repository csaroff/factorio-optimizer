//! Reproducible, cold-startable reference factory for the live headless benchmark.
use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{build_routing_problem_for_layout, default_machine_for_category, FreeFormSynthesizer, SynthCandidate, SynthContext};
use factorio_eval::bridge::RecipeIndex;
use factorio_layout::{EntitySpec, Layout, ProtoTable, geometry::NORTH};

pub struct Candidate;
impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str { "baseline" }
    fn approach(&self) -> &'static str { "Spaced production cells, train-fed logistics and paired perimeter fluid trunks" }
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let layout = seed(ctx.catalog, ctx.protos, ctx.recipes);
        let (problem, _) = build_routing_problem_for_layout(&layout, ctx.catalog, ctx.protos, ctx.recipes, AllowedModes::default()).expect("complete production chain");
        vec![SynthCandidate { label: "nauvis".into(), layout: crate::ProductionRouter.route(&problem).layout }]
    }
}

pub fn seed(catalog: &factorio_data::Catalog, protos: &ProtoTable, recipes: &RecipeIndex) -> Layout {
    let prod2 = protos.module_id("productivity-module-2").unwrap();
    let spd2 = protos.module_id("speed-module-2").unwrap();

    // Build a minimal spaced 7-science machine set (~31 SPM, unbeaconed + Prod 2)
    // with plenty of routing room. In live Factorio the pack assemblers run flat out
    // whenever their inputs arrive, and robots serve whichever requester asks first.
    // So every intermediate is sized for the pack assemblers' full rate plus ~15%
    // headroom, not just for the lab sink; otherwise surplus pack lines starve
    // their siblings (see the test below).
    let plan: &[(&str, usize)] = &[
        ("advanced-oil-processing", 6),
        ("heavy-oil-cracking", 2),
        ("light-oil-cracking", 5),
        ("lubricant", 1),
        ("sulfur", 1),
        ("sulfuric-acid", 1),
        ("plastic-bar", 5),
        ("battery", 2),
        ("stone-brick", 8),
        ("copper-cable", 11),
        ("electronic-circuit", 7),
        ("advanced-circuit", 19),
        ("processing-unit", 4),
        ("iron-gear-wheel", 2),
        ("iron-stick", 1),
        ("pipe", 1),
        ("engine-unit", 7),
        ("electric-engine-unit", 2),
        ("flying-robot-frame", 4),
        ("low-density-structure", 8),
        ("transport-belt", 1),
        ("inserter", 1),
        ("firearm-magazine", 1),
        ("piercing-rounds-magazine", 1),
        ("grenade", 1),
        ("stone-wall", 1),
        ("rail", 1),
        ("electric-furnace", 1),
        ("productivity-module", 1),
        ("automation-science-pack", 3),
        ("logistic-science-pack", 4),
        ("military-science-pack", 3),
        ("chemical-science-pack", 7),
        ("production-science-pack", 4),
        ("utility-science-pack", 4),
    ];

    // Extra rows at the bottom hold the six single-item pull-off stations.
    let mut layout = Layout::new(144, 182);
    // One reachable grid connection per corner, including the far copy in a 2x2.
    for x in [7, layout.width-9] {
        for y in [3, layout.height-5] {
            layout.insert(protos,EntitySpec::new(protos.id("substation").unwrap(),x,y,NORTH)).unwrap();
        }
    }
    let mut x = 8i32;
    let mut y = 10i32;
    for &(rname, count) in plan {
        let rcat = &catalog.recipes[rname];
        let mname = default_machine_for_category(rcat.category.as_deref().unwrap_or("crafting"));
        let pid = protos.id(mname).unwrap();
        let rid = recipes.id(rname).unwrap();
        let slots = catalog.entity(mname).unwrap().module_slots.unwrap_or(0) as usize;
        let m = if rcat.allow_productivity { prod2 } else { spd2 };
        let mods = vec![m; slots];
        let (fw, _fh) = protos.get(pid).size(NORTH);
        for _ in 0..count {
        if x + fw + 6 > layout.width {
            x = 8;
            y += 9;
        }
        layout
            .insert(
            protos,
            EntitySpec::new(pid, x, y, NORTH)
                .with_recipe(rid)
                .with_modules(&mods),
            )
            .expect("place machine");
        x += fw + 6;
        }
    }
    // Add 11 labs with mandatory Prod 2.
    let pid_lab = protos.id("lab").unwrap();
    for _ in 0..11 {
        if x + 9 > layout.width {
        x = 8;
        y += 9;
        }
        layout
        .insert(
            protos,
            EntitySpec::new(pid_lab, x, y, NORTH).with_modules(&[prod2, prod2]),
        )
        .expect("place lab");
        x += 9;
    }

    layout
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use factorio_eval::bridge::{proto_table_from_catalog, RecipeIndex};
    use factorio_layout::Role;

    const OIL: [&str; 3] = ["advanced-oil-processing", "heavy-oil-cracking", "light-oil-cracking"];

    /// Live Factorio 2.1.25, 2x2 baseline: the 30.8 SPM plan once sized its intermediates for the
    /// lab sink only. Extra pack assemblers then ran flat out, robots fed them first, and the
    /// electric-furnace / productivity-module branch starved: production packs fell to 24 of
    /// ~123 per minute. The plan must keep every pack assembler busy at its full rate.
    #[test]
    fn intermediates_keep_every_pack_assembler_running_flat_out() {
        let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop();
        path.pop();
        path.push("data/catalog.json");
        let catalog = factorio_data::Catalog::load(&path).unwrap();
        let protos = proto_table_from_catalog(&catalog);
        let recipes = RecipeIndex::from_catalog(&catalog);
        let layout = super::seed(&catalog, &protos, &recipes);

        // Per-recipe machine count and full-speed ingredient/product rates, read from the
        // seeded machines themselves so module choices are priced exactly as placed.
        let mut count = BTreeMap::<String, f64>::new();
        let mut rate_in = BTreeMap::<String, BTreeMap<String, f64>>::new();
        let mut rate_out = BTreeMap::<String, BTreeMap<String, f64>>::new();
        for id in layout.ids() {
            let p = protos.get(layout.proto(id));
            let Some(name) = layout.recipe(id).and_then(|r| recipes.name(r)) else { continue };
            if p.role != Role::Machine { continue; }
            let (mut speed, mut prod) = (1.0, 1.0);
            for m in layout.modules(id).iter() {
                speed += f64::from(protos.modules[m as usize].effect.speed) / 1000.0;
                prod += f64::from(protos.modules[m as usize].effect.productivity) / 1000.0;
            }
            let spec = &catalog.recipes[name];
            let crafts = catalog.entity(&p.name).unwrap().crafting_speed.unwrap() * speed
                / spec.energy_required.unwrap();
            *count.entry(name.to_owned()).or_default() += 1.0;
            rate_in.insert(name.to_owned(), spec.ingredients.iter().map(|i| (i.name.clone(), i.amount * crafts)).collect());
            rate_out.insert(name.to_owned(), spec.results.iter().map(|o| (o.name.clone(), o.amount.unwrap() * crafts * prod)).collect());
        }

        // Pack assemblers run at 100%; propagate the demand they create back through the
        // single-producer solid chain until it settles.
        let packs: Vec<String> = count.keys().filter(|r| r.ends_with("science-pack")).cloned().collect();
        let mut runs: BTreeMap<String, f64> = packs.iter().map(|p| (p.clone(), count[p])).collect();
        let demand = |runs: &BTreeMap<String, f64>| {
            let mut d = BTreeMap::<String, f64>::new();
            for (r, n) in runs {
                for (item, rate) in &rate_in[r] {
                    *d.entry(item.clone()).or_default() += n * rate;
                }
            }
            d
        };
        for _ in 0..100 {
            let d = demand(&runs);
            for (r, outs) in &rate_out {
                if packs.contains(r) || OIL.contains(&r.as_str()) { continue; }
                let (item, rate) = outs.iter().next().unwrap();
                runs.insert(r.clone(), d.get(item).copied().unwrap_or(0.0) / rate);
            }
        }
        for (r, needed) in &runs {
            assert!(*needed <= count[r] + 1e-9, "{r}: needs {needed:.2} machines flat out, plan has {}", count[r]);
        }

        // Oil: the refineries cover heavy oil, surplus heavy cracks to light, surplus light
        // cracks to petroleum. Every stage must fit within its placed machines.
        let d = demand(&runs);
        let (aop, hoc, loc) = (&rate_out[OIL[0]], rate_out[OIL[1]]["light-oil"], rate_out[OIL[2]]["petroleum-gas"]);
        let n = |r: &str| count[r];
        let heavy_spare = n(OIL[0]) * aop["heavy-oil"] - d["heavy-oil"];
        let heavy_cracked = heavy_spare.min(n(OIL[1]) * rate_in[OIL[1]]["heavy-oil"]);
        let light_spare = n(OIL[0]) * aop["light-oil"] + heavy_cracked / rate_in[OIL[1]]["heavy-oil"] * hoc
            - d.get("light-oil").copied().unwrap_or(0.0);
        let light_cracked = light_spare.min(n(OIL[2]) * rate_in[OIL[2]]["light-oil"]);
        let petroleum = n(OIL[0]) * aop["petroleum-gas"] + light_cracked / rate_in[OIL[2]]["light-oil"] * loc;
        assert!(heavy_spare >= 0.0, "heavy oil short by {:.2}/s", -heavy_spare);
        assert!(light_spare >= 0.0, "light oil short by {:.2}/s", -light_spare);
        assert!(petroleum >= d["petroleum-gas"], "petroleum {petroleum:.2}/s < {:.2}/s", d["petroleum-gas"]);
    }
}
