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
    // with plenty of routing room.
    let plan: &[(&str, usize)] = &[
        ("advanced-oil-processing", 4),
        ("heavy-oil-cracking", 2),
        ("light-oil-cracking", 4),
        ("lubricant", 1),
        ("sulfur", 2),
        ("sulfuric-acid", 1),
        ("plastic-bar", 5),
        ("battery", 2),
        ("stone-brick", 8),
        ("copper-cable", 11),
        ("electronic-circuit", 8),
        ("advanced-circuit", 18),
        ("processing-unit", 4),
        ("iron-gear-wheel", 2),
        ("iron-stick", 2),
        ("pipe", 1),
        ("engine-unit", 7),
        ("electric-engine-unit", 2),
        ("flying-robot-frame", 4),
        ("low-density-structure", 8),
        ("transport-belt", 1),
        ("inserter", 1),
        ("firearm-magazine", 1),
        ("piercing-rounds-magazine", 1),
        ("grenade", 2),
        ("stone-wall", 1),
        ("rail", 2),
        ("electric-furnace", 1),
        ("productivity-module", 2),
        ("automation-science-pack", 4),
        ("logistic-science-pack", 5),
        ("military-science-pack", 4),
        ("chemical-science-pack", 8),
        ("production-science-pack", 5),
        ("utility-science-pack", 5),
    ];

    let mut layout = Layout::new(144, 144);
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
