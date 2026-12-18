//! Phase 2 Bake-off B Track 1 synthesizer slot for `ds_max_ctrl`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use factorio_eval::bridge::is_fluid_name;
use factorio_layout::geometry::{cardinal_vector, NORTH};
use factorio_layout::layout::{EntityId, Layout};
use factorio_layout::proto::Role;
use factorio_layout::EntitySpec;
use rayon::prelude::*;

use crate::production_router::ProductionRouter;
use crate::router::{AllowedModes, FreeFormRouter};
use crate::synth::{
    build_routing_problem_for_layout, verify_and_evaluate_factory,
    FreeFormSynthesizer, SynthCandidate, SynthContext,
};
type Ctx<'a> = SynthContext<'a>;
#[derive(Clone, Copy)]
struct Geom { top_pad:i32, ref_gap:i32, fx_pitch:i32, fy_pitch:i32, ref_pitch_x:i32, ref_pitch_y:i32, main_gap:i32 }
const RECIPES: &[&str] = &[
    "advanced-oil-processing","heavy-oil-cracking","light-oil-cracking","lubricant","plastic-bar",
    "sulfur","sulfuric-acid","battery","stone-brick","stone-wall","copper-cable","electronic-circuit",
    "advanced-circuit","processing-unit","iron-gear-wheel","iron-stick","pipe","transport-belt","inserter",
    "firearm-magazine","piercing-rounds-magazine","grenade","engine-unit","electric-engine-unit",
    "electric-furnace","productivity-module","rail","low-density-structure","flying-robot-frame",
    "automation-science-pack","logistic-science-pack","military-science-pack","chemical-science-pack",
    "production-science-pack","utility-science-pack",
];
const PACKS: &[&str] = &[
    "automation-science-pack","logistic-science-pack","military-science-pack",
    "chemical-science-pack","production-science-pack","utility-science-pack",
];
const BULK: f64 = 27.69;

fn machine_for_category(cat: &str) -> &'static str {
    match cat { "oil-processing"=>"oil-refinery", "chemistry"=>"chemical-plant", "smelting"=>"electric-furnace", _=>"assembling-machine-3" }
}
fn solve_3x3(mut m: [[f64;4];3]) -> [f64;3] {
    for c in 0..3 {
        let mut piv=c;
        for r in c+1..3 { if m[r][c].abs()>m[piv][c].abs(){piv=r;} }
        m.swap(c,piv);
        let d=m[c][c]; if d.abs()<1e-12 {continue;}
        for j in c..4 {m[c][j]/=d;}
        for r in 0..3 { if r==c{continue;} let k=m[r][c]; for j in c..4 {m[r][j]-=k*m[c][j];} }
    }
    [m[0][3],m[1][3],m[2][3]]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Policy { Speed, Eff }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pattern { None, N1, N2, N3, N6 }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BeaconMode { Speed, Eff, Mixed }
#[derive(Clone)]
struct PlanRow { name: &'static str, machine: &'static str, count: usize, prod_ok: bool, slots: usize }

fn build_plan(ctx: &Ctx<'_>, target: f64, policy: Policy, beacon_speed: f64, fluid_beacon_speed: f64) -> (Vec<PlanRow>, usize, HashMap<String,f64>) {
    let fluid_names_for_plan=["heavy-oil-cracking","light-oil-cracking","lubricant","plastic-bar","sulfur","sulfuric-acid","battery","electric-engine-unit","processing-unit"];
    let cat=&ctx.catalog; let mut info: HashMap<&'static str,(&'static str,usize,bool,f64,f64)>=HashMap::new();
    for &name in RECIPES {
        let r=&cat.recipes[name]; let catn=r.category.as_deref().unwrap_or("crafting"); let m=machine_for_category(catn);
        let slots=cat.entity(m).and_then(|e|e.module_slots).unwrap_or(0) as usize;
        let base=cat.entity(m).and_then(|e|e.crafting_speed).unwrap_or(1.0);
        let energy=r.energy_required.unwrap_or(0.5).max(1e-9);
        let prod_ok=r.allow_productivity;
        let own=if prod_ok {1.0-0.10*slots as f64} else {match policy {Policy::Speed=>1.0+0.30*slots as f64,Policy::Eff=>1.0}};
        let extra=if name=="advanced-oil-processing" {0.0} else if fluid_names_for_plan.contains(&name) {fluid_beacon_speed} else {beacon_speed};
        let sp=(own+extra).max(0.2);
        let pb=if prod_ok {0.06*slots as f64} else {0.0};
        let cap=base*sp/energy;
        info.insert(name,(m,slots,prod_ok,cap,pb));
    }
    let pb_for=|n:&str|info.get(n).map(|x|x.4).unwrap_or(0.0);
    let oil_set=["advanced-oil-processing","heavy-oil-cracking","light-oil-cracking"];
    let mut producer:HashMap<String,&'static str>=HashMap::new();
    for &name in RECIPES { if oil_set.contains(&name){continue;} if let Some(res)=cat.recipes[name].results.first(){producer.insert(res.name.clone(),name);} }
    let mut indeg:HashMap<&'static str,usize>=HashMap::new(); let mut edges:HashMap<&'static str,Vec<&'static str>>=HashMap::new();
    let mut names:Vec<&'static str>=RECIPES.iter().copied().filter(|n|!oil_set.contains(n)).collect(); names.sort_unstable();
    for &n in &names { indeg.insert(n,0); }
    for &n in &names {
        let mut outs=vec![];
        for ing in &cat.recipes[n].ingredients {
            if matches!(ing.name.as_str(),"heavy-oil"|"light-oil"|"petroleum-gas"|"water"|"crude-oil"){continue;}
            if let Some(&p)=producer.get(&ing.name) { if p!=n && !outs.contains(&p){outs.push(p); *indeg.get_mut(p).unwrap()+=1;} }
        }
        edges.insert(n,outs);
    }
    let mut ready:Vec<&'static str>=names.iter().copied().filter(|n|indeg[n]==0).collect(); ready.sort_unstable();
    let mut order=vec![]; while let Some(n)=ready.pop(){ order.push(n); for &p in &edges[n]{let d=indeg.get_mut(p).unwrap();*d-=1;if *d==0{ready.push(p);}} }
    let sps=target/60.0; let mut item_dem:HashMap<String,f64>=HashMap::new(); for &p in PACKS{*item_dem.entry(p.to_string()).or_insert(0.0)+=sps;}
    let mut crafts:HashMap<&'static str,f64>=HashMap::new(); let mut oil_dem:HashMap<String,f64>=HashMap::new();
    for &n in &order {
        let r=&cat.recipes[n]; let Some(res)=r.results.first() else{continue}; let req=item_dem.get(&res.name).copied().unwrap_or(0.0);
        let prod=1.0+pb_for(n); let outamt=res.amount.unwrap_or(1.0)*prod; let cc=if outamt>1e-12{req/outamt}else{0.0}; crafts.insert(n,cc);
        for ing in &r.ingredients { let amt=ing.amount*cc; if matches!(ing.name.as_str(),"heavy-oil"|"light-oil"|"petroleum-gas"){*oil_dem.entry(ing.name.clone()).or_insert(0.0)+=amt;} else if !matches!(ing.name.as_str(),"water"|"crude-oil"){*item_dem.entry(ing.name.clone()).or_insert(0.0)+=amt;} }
    }
    let adv=1.0+pb_for("advanced-oil-processing"); let hc=1.0+pb_for("heavy-oil-cracking"); let lc=1.0+pb_for("light-oil-cracking");
    let sol=solve_3x3([
        [25.0*adv,-40.0,0.0,oil_dem.get("heavy-oil").copied().unwrap_or(0.0)],
        [45.0*adv,30.0*hc,-30.0,oil_dem.get("light-oil").copied().unwrap_or(0.0)],
        [55.0*adv,0.0,20.0*lc,oil_dem.get("petroleum-gas").copied().unwrap_or(0.0)],
    ]);
    crafts.insert("advanced-oil-processing",sol[0].max(0.0)); crafts.insert("heavy-oil-cracking",sol[1].max(0.0)); crafts.insert("light-oil-cracking",sol[2].max(0.0));
    let mut rows=vec![];
    for &n in RECIPES { let &(m,slots,prod_ok,cap,_)=info.get(n).unwrap(); let c=crafts.get(n).copied().unwrap_or(0.0); let count=if c<=1e-9{1}else{((c/cap)-1e-9).ceil().max(1.0) as usize}; rows.push(PlanRow{name:n,machine:m,count,prod_ok,slots}); }
    let lab_packs=3.5*(0.8+beacon_speed).max(0.2);
    let labs=((target/lab_packs).ceil().max(1.0)) as usize;
    let mut crafts_str:HashMap<String,f64>=HashMap::new();
    for &n in RECIPES { if let Some(&c)=crafts.get(n){crafts_str.insert(n.to_string(),c);} }
    (rows,labs,crafts_str)
}

fn is_beacon(pattern:Pattern,i:i32,j:i32)->bool {
    match pattern {
        Pattern::None=>false,
        Pattern::N1=> i.rem_euclid(3)==0 && j.rem_euclid(3)==0,
        Pattern::N2=> (i.rem_euclid(3)==0 && j.rem_euclid(3)==0) || (i.rem_euclid(3)==2 && j.rem_euclid(3)==2),
        Pattern::N3=> j.rem_euclid(3)==0,
        Pattern::N6=> j.rem_euclid(2)==0,
    }
}
fn pattern_n(pattern:Pattern)->f64 {
    match pattern { Pattern::None=>0.0, Pattern::N1=>1.0, Pattern::N2=>2.0, Pattern::N3=>3.0, Pattern::N6=>6.0 }
}
fn pattern_fm(pattern:Pattern)->f64 {
    match pattern { Pattern::None=>1.0, Pattern::N1=>8.0/9.0, Pattern::N2=>7.0/9.0, Pattern::N3=>2.0/3.0, Pattern::N6=>0.5 }
}

struct CellPlace { x:i32, y:i32, is_beacon:bool }

fn make_cell_grid(_ctx:&Ctx<'_>, pattern:Pattern, needed_slots:usize, margin:i32, band_every:i32) -> (Vec<CellPlace>, HashMap<(i32,i32),usize>, i32, i32, i32) {
    // find cols/rows minimizing approximate area
    let mut best:Option<(i64,i32,i32,Vec<(i32,i32)>)>=None;
    let fm=pattern_fm(pattern);
    let est_cells=((needed_slots as f64)/fm).ceil() as i32;
    let min_cols=2i32; let max_cols=(est_cells*2+8).min(80);
    for cols in min_cols..=max_cols {
        // find smallest rows with nonbeacon count>=needed
        let mut rows=1i32;
        loop {
            let mut nb=0usize;
            for j in 0..rows { for i in 0..cols { if !is_beacon(pattern,i,j){nb+=1;} } }
            if nb>=needed_slots || rows>est_cells*3+10 { break; }
            rows+=1;
        }
        // exact bounding with used nonbeacon cells first needed + beacons offsets pattern
        let mut used=vec![]; let mut rem=needed_slots;
        for j in 0..rows { for i in 0..cols { if !is_beacon(pattern,i,j) && rem>0 { used.push((i,j)); rem-=1; } } }
        if rem>0 {continue;}
        let mut beacon_set=HashSet::new();
        for &(i,j) in &used { for di in -1..=1 { for dj in -1..=1 { if is_beacon(pattern,i+di,j+dj){beacon_set.insert((i+di,j+dj));} } } }
        let mut min_i=i32::MAX; let mut max_i=i32::MIN; let mut min_j=i32::MAX; let mut max_j=i32::MIN;
        for &(i,j) in used.iter().chain(beacon_set.iter()) { min_i=min_i.min(i); max_i=max_i.max(i); min_j=min_j.min(j); max_j=max_j.max(j); }
        let cols_tot=max_i-min_i+1; let rows_tot=max_j-min_j+1;
        let width=margin*2 + 4*(cols_tot-1)+3;
        let height=margin*2 + 4*(rows_tot-1)+3 + (rows_tot-1)/band_every.max(1);
        // rough area plus refinery? ignore for shape choice
        let area=width as i64 * height as i64;
        if best.as_ref().map_or(true,|b|area<b.0){best=Some((area,width,height,used.clone()));}
    }
    let (_,_,_,used)=best.expect("grid");
    make_cell_grid_for(pattern,&used,margin,band_every)
}
fn make_cell_grid_for(pattern:Pattern, used:&[(i32,i32)], margin:i32, band_every:i32) -> (Vec<CellPlace>, HashMap<(i32,i32),usize>, i32, i32, i32) {
    let mut beacon_set=HashSet::new();
    for &(i,j) in used { for di in -1..=1 { for dj in -1..=1 { if is_beacon(pattern,i+di,j+dj){beacon_set.insert((i+di,j+dj));} } } }
    let mut min_i=i32::MAX; let mut max_i=i32::MIN; let mut min_j=i32::MAX; let mut max_j=i32::MIN;
    for &(i,j) in used.iter().chain(beacon_set.iter()) { min_i=min_i.min(i); max_i=max_i.max(i); min_j=min_j.min(j); max_j=max_j.max(j); }
    let mut cells=vec![];
    let tool=|i:i32,j:i32,margin:i32,bi:i32,bj:i32,be:i32| -> (i32,i32) {
        let di=i-bi; let dj=j-bj;
        (margin + 4*di, margin + 4*dj + dj/be)
    };
    for &(i,j) in used { let (x,y)=tool(i,j,margin,min_i,min_j,band_every); cells.push(CellPlace{x,y,is_beacon:false}); }
    for &(i,j) in &beacon_set { let (x,y)=tool(i,j,margin,min_i,min_j,band_every); cells.push(CellPlace{x,y,is_beacon:true}); }
    let cols_tot=max_i-min_i+1; let rows_tot=max_j-min_j+1;
    let width=margin*2 + 4*(cols_tot-1)+3;
    let height=margin*2 + 4*(rows_tot-1)+3 + (rows_tot-1)/band_every.max(1);
    let _=pattern;
    (cells, HashMap::new(), width, height, min_i)
}

fn build_grid_layout(ctx:&Ctx<'_>, rows:&[PlanRow], labs:usize, policy:Policy, pattern:Pattern, beacon_mode:Option<BeaconMode>, target_spm:f64, crafts:&HashMap<String,f64>, geom:Geom) -> Option<Layout> {
    let band_every=4i32;
    let target_w_hint=0i32;
    let _=target_w_hint;
    let ref_row=rows.iter().find(|r|r.name=="advanced-oil-processing")?.clone();
    let fluid_names=["heavy-oil-cracking","light-oil-cracking","lubricant","plastic-bar","sulfur","sulfuric-acid","battery","electric-engine-unit","processing-unit"];
    let mut grid_rows:Vec<&PlanRow>=rows.iter().filter(|r|r.name!="advanced-oil-processing" && !fluid_names.contains(&r.name)).collect();
    let mut fluid_rows:Vec<&PlanRow>=rows.iter().filter(|r|fluid_names.contains(&r.name)).collect();
    grid_rows.sort_by(|a,b| b.count.cmp(&a.count).then(a.name.cmp(b.name)));
    fluid_rows.sort_by(|a,b| b.count.cmp(&a.count).then(a.name.cmp(b.name)));
    let needed:usize=grid_rows.iter().map(|r|r.count).sum::<usize>()+labs;
    let margin=2i32;
    let Geom{top_pad,ref_gap,fx_pitch,fy_pitch,ref_pitch_x,ref_pitch_y,main_gap}=geom;
    let (cells,_,w_cells,_,_) = make_cell_grid(ctx,pattern,needed,margin,band_every);
    let mut machine_cells:Vec<(i32,i32)>=cells.iter().filter(|c|!c.is_beacon).map(|c|(c.x,c.y)).collect();
    let beacon_cells:Vec<(i32,i32)>=cells.iter().filter(|c|c.is_beacon).map(|c|(c.x,c.y)).collect();
    if machine_cells.len()<needed{return None;}
    machine_cells.truncate(needed);
    // refineries: top row block
    let ref_count=ref_row.count;
    let width0=w_cells;
    let max_ref_cols=((width0-2*margin+2)/ref_pitch_x).max(1);
    let ref_cols=ref_count.min(max_ref_cols as usize).max(1) as i32;
    let ref_rows_count=if ref_count==0 {0} else {((ref_count as i32)+ref_cols-1)/ref_cols};
    let ref_block_w=if ref_count==0 {0} else {(ref_cols-1)*ref_pitch_x+5};
    let ref_block_h=if ref_count==0 {0} else {(ref_rows_count-1)*ref_pitch_y+5};
    // fluid block below refineries
    let fluid_count:usize=fluid_rows.iter().map(|r|r.count).sum();
    let max_fcols=(((width0-2*margin)+2)/fx_pitch).max(1);
    let fcols=fluid_count.min(max_fcols as usize).max(1) as i32;
    let frows=if fluid_count==0 {0} else {((fluid_count as i32)+fcols-1)/fcols};
    let fluid_block_w=if fluid_count==0 {0} else {(fcols-1)*fx_pitch+3};
    let fluid_block_h=if fluid_count==0 {0} else {(frows-1)*fy_pitch+3};
    let width=w_cells.max(margin*2+ref_block_w).max(margin*2+fluid_block_w);
    let ref_top=margin+top_pad;
    let fluid_top=if ref_count==0 {margin} else {ref_top+ref_block_h+ref_gap};
    let district_bottom=if fluid_count==0 {if ref_count==0 {margin} else {margin+ref_block_h}} else {fluid_top+fluid_block_h};
    let fluid_beacons=beacon_mode.is_some() && pattern!=Pattern::None && fluid_count>0;
    let eff_main_gap=if fluid_beacons {main_gap.max(4)} else {main_gap};
    let main_origin_y=district_bottom+eff_main_gap;
    let main_dy=main_origin_y - margin;
    let shifted_machine:Vec<(i32,i32)>=machine_cells.iter().map(|&(x,y)|(x,y+main_dy)).collect();
    let shifted_beacons:Vec<(i32,i32)>=beacon_cells.iter().map(|&(x,y)|(x,y+main_dy)).collect();
    let main_bottom=(shifted_machine.iter().chain(shifted_beacons.iter()).map(|&(_,y)|y).max().unwrap_or(main_origin_y))+3;
    let height=main_bottom+margin;
    let mut layout=Layout::new(width,height);
    let prod=ctx.protos.module_id("productivity-module-2")?;
    let spd=ctx.protos.module_id("speed-module-2")?;
    let eff=ctx.protos.module_id("efficiency-module-2")?;
    // main dense grid assignment via SA on adjacency graph
    let slots=shifted_machine.len();
    if slots<needed{return None;}
    let lab_label=RECIPES.len();
    let none_label=RECIPES.len()+1;
    // label counts
    let mut counts:Vec<(usize,usize)>=vec![];
    for r in &grid_rows {
        let li=RECIPES.iter().position(|&n|n==r.name).unwrap();
        counts.push((li,r.count));
    }
    counts.push((lab_label,labs));
    // Precompute slot adjacency neighbors
    let pos_to_slot:HashMap<(i32,i32),usize>=shifted_machine.iter().enumerate().map(|(i,&p)|(p,i)).collect();
    let mut edges:Vec<(usize,usize)>=vec![];
    let mut slot_neighbors:Vec<Vec<usize>>=vec![vec![];slots];
    for (i,&(x,y)) in shifted_machine.iter().enumerate() {
        if let Some(&j)=pos_to_slot.get(&(x+4,y)) { edges.push((i,j)); slot_neighbors[i].push(j); slot_neighbors[j].push(i); }
        if let Some(&j)=pos_to_slot.get(&(x,y+4)) { edges.push((i,j)); slot_neighbors[i].push(j); slot_neighbors[j].push(i); }
    }
    // demands among dense grid labels
    let mut demand_map:HashMap<(usize,usize),f64>=HashMap::new();
    let grid_label_of = |name:&str|->Option<usize> { grid_rows.iter().find(|r|r.name==name).map(|r|RECIPES.iter().position(|&n|n==r.name).unwrap()) };
    for r in &grid_rows {
        let Some(cl)=grid_label_of(r.name) else{continue;};
        let Some(crafts_c)=crafts.get(r.name) else{continue;};
        for ing in &ctx.catalog.recipes[r.name].ingredients {
            if is_fluid_name(&ing.name) {continue;}
            let Some(pr)=grid_rows.iter().find(|pr| ctx.catalog.recipes[pr.name].results.first().map(|res|res.name==ing.name).unwrap_or(false)) else{continue;};
            let Some(pl)=grid_label_of(pr.name) else{continue;};
            let flow=ing.amount * crafts_c * 1.25;
            if flow>1e-9 { *demand_map.entry((pl.min(cl),pl.max(cl))).or_insert(0.0)+=flow; }
        }
    }
    for &pack in PACKS {
        let Some(pl)=grid_label_of(pack) else{continue;};
        let flow=(target_spm/60.0)*1.25;
        *demand_map.entry((pl.min(lab_label),pl.max(lab_label))).or_insert(0.0)+=flow;
    }
    let mut demands:Vec<(usize,usize,f64)>=demand_map.into_iter().map(|((a,b),req)|(a,b,req)).collect();
    demands.sort_by_key(|(a,b,_)| (*a,*b));
    let label_count=none_label+1;
    let mut pair_idx=vec![usize::MAX;label_count*label_count];
    for (i,(a,b,_)) in demands.iter().enumerate(){pair_idx[a*label_count+b]=i;pair_idx[b*label_count+a]=i;}
    let cap_edge=3.0*BULK;
    let eval_score=|lab:&[usize], cap:&mut Vec<f64>|->f64{
        cap.clear(); cap.resize(demands.len(),0.0);
        for &(a,b) in &edges {
            let la=lab[a]; let lb=lab[b];
            if la==none_label||lb==none_label||la==lb{continue;}
            let di=pair_idx[la*label_count+lb];
            if di!=usize::MAX {cap[di]+=cap_edge;}
        }
        let mut sc=0.0;
        for (i,(_,_,req)) in demands.iter().enumerate(){
            let av=cap[i];
            let r=av.min(*req)/req;
            sc += r;
            if av+1e-9>=*req {sc+=1.0;}
        }
        sc
    };
    // Reserve boundary-feeding machines for every external raw input item.
    let mut fixed:Vec<Option<usize>>=vec![None;slots];
    
    {
        let boundary_slots:Vec<usize>=shifted_machine.iter().enumerate().filter(|(_,&(x,y))|{
            (x==margin) || (x+4==width-1) || (y+4==height-1)
        }).map(|(i,_)|i).collect();
        let ext_raws=["iron-plate","copper-plate","steel-plate","coal","stone","space-science-pack"];
        let mut raw_flow:HashMap<&str,f64>=HashMap::new();
        for &raw in &ext_raws { raw_flow.insert(raw,0.0); }
        let mut quality:HashMap<&str,f64>=HashMap::new();
        for r in &grid_rows {
            let Some(&cc)=crafts.get(r.name) else{continue;};
            for ing in &ctx.catalog.recipes[r.name].ingredients {
                if let Some(v)=raw_flow.get_mut(ing.name.as_str()) { *v += ing.amount * cc; }
            }
        }
        *raw_flow.get_mut("space-science-pack").unwrap() += target_spm/60.0;
        let mut need_by_label:HashMap<usize,usize>=HashMap::new();
        for &raw in &ext_raws {
            let flow=raw_flow.get(raw).copied().unwrap_or(0.0)*1.25;
            let need_slots=((flow/(3.0*BULK)).ceil()).max(0.0) as usize;
            if need_slots==0 {continue;}
            let chosen:Option<usize>= if raw=="space-science-pack" {Some(lab_label)} else {
                grid_rows.iter().filter(|r| ctx.catalog.recipes[r.name].ingredients.iter().any(|i|i.name==raw))
                    .max_by_key(|r|r.count).map(|r|RECIPES.iter().position(|&n|n==r.name).unwrap())
            };
            if let Some(lbl)=chosen {
                let cnt=counts.iter().find(|(l,_)|*l==lbl).map(|x|x.1).unwrap_or(0);
                let already=need_by_label.get(&lbl).copied().unwrap_or(0);
                let add=need_slots.min(cnt.saturating_sub(already));
                if add>0 { *need_by_label.entry(lbl).or_insert(0)+=add; let _=&mut quality; }
            }
        }
        // assign fixed boundary slots
        let need_sorted:Vec<(usize,usize)>=need_by_label.into_iter().collect();
        let mut b_iter=boundary_slots.into_iter();
        for (lbl,need) in need_sorted {
            for _ in 0..need {
                if let Some(slot)=b_iter.next() {
                    if fixed[slot].is_none() { fixed[slot]=Some(lbl); }
                }
            }
        }
    }
    let mut labels=vec![none_label;slots];
    let mut remaining_counts:Vec<(usize,usize)>=counts.clone();
    for slot in 0..slots {
        if let Some(lbl)=fixed[slot] {
            labels[slot]=lbl;
            if let Some(e)=remaining_counts.iter_mut().find(|(l,_)|*l==lbl) { if e.1>0 { e.1-=1; } }
        }
    }
    let mut free_slots:Vec<usize>=(0..slots).filter(|&i|fixed[i].is_none()).collect();
    for (li,c) in &remaining_counts {
        for _ in 0..*c {
            if let Some(si)=free_slots.pop() { labels[si]=*li; }
        }
    }
    let mut seed:u64=0x9e3779b97f4a7c15 ^ (target_spm as u64).wrapping_mul(0x100000001b3) ^ (slots as u64);
    let mut next_rand=||->u64{ seed^=seed<<13; seed^=seed>>7; seed^=seed<<17; seed };
    // shuffle non-fixed slots assignment
    let nonfixed:Vec<usize>=(0..slots).filter(|&i|fixed[i].is_none()).collect();
    for k in (1..nonfixed.len()).rev() {
        let j=(next_rand() as usize)%(k+1);
        let a=nonfixed[k]; let b=nonfixed[j]; labels.swap(a,b);
    }
    let sa_iters=if slots<120 {9000} else {14000};
    let mut cap=Vec::with_capacity(demands.len());
    let mut cur=eval_score(&labels,&mut cap);
    let mut best_labels=labels.clone(); let mut best_score=cur;
    for it in 0..sa_iters {
        let mut i=(next_rand() as usize)%slots;
        let mut j=(next_rand() as usize)%slots;
        for _ in 0..8 { if fixed[i].is_some() { i=(next_rand() as usize)%slots; } else {break;} }
        for _ in 0..8 { if fixed[j].is_some() || j==i { j=(next_rand() as usize)%slots; } else {break;} }
        if i==j || fixed[i].is_some() || fixed[j].is_some() || labels[i]==labels[j]{continue;}
        labels.swap(i,j);
        let nc=eval_score(&labels,&mut cap);
        let temp=2.0*(1.0 - (it as f64)/(sa_iters as f64)).max(1e-4)+0.01;
        let accept = nc>=cur || ((nc-cur)/temp).exp() > ((next_rand()%1_000_000) as f64)/1_000_000.0;
        if accept { cur=nc; if cur>best_score{best_score=cur;best_labels=labels.clone();} } else { labels.swap(i,j); }
    }
    labels=best_labels;
    cur=eval_score(&labels,&mut cap);
    // targeted adjacency repair for any uncovered demand
    let max_score=2.0*demands.len() as f64;
    let mut repair_tries=0usize;
    while cur < max_score-1e-7 && repair_tries < 40000 {
        repair_tries+=1;
        // choose an uncovered demand
        let mut uncov:Vec<usize>=vec![];
        for (i,(_,_,req)) in demands.iter().enumerate() { if cap[i]+1e-9<*req {uncov.push(i);} }
        if uncov.is_empty(){break;}
        let di=uncov[(next_rand() as usize)%uncov.len()];
        let (p_lbl,c_lbl,_)=demands[di];
        let move_side=(next_rand()&1)==0;
        let (anchor_lbl, target_lbl, swap_target_is_anchor)=if move_side {(c_lbl,p_lbl,false)} else {(p_lbl,c_lbl,true)};
        let _=swap_target_is_anchor;
        // pick a slot holding anchor_lbl
        let anchor_candidates:Vec<usize>=(0..slots).filter(|&i|labels[i]==anchor_lbl).collect();
        if anchor_candidates.is_empty(){continue;}
        let mut did=false;
        for _try in 0..8 {
            let anchor=anchor_candidates[(next_rand() as usize)%anchor_candidates.len()];
            if slot_neighbors[anchor].is_empty(){continue;}
            let nbr=slot_neighbors[anchor][(next_rand() as usize)%slot_neighbors[anchor].len()];
            if fixed[nbr].is_some(){continue;}
            if labels[nbr]==target_lbl {did=true;break;}
            // swap nbr with a nonfixed slot holding target_lbl
            let target_cands:Vec<usize>=(0..slots).filter(|&i|fixed[i].is_none() && labels[i]==target_lbl && i!=nbr).collect();
            if target_cands.is_empty(){continue;}
            let ts=target_cands[(next_rand() as usize)%target_cands.len()];
            labels.swap(nbr,ts);
            let nc=eval_score(&labels,&mut cap);
            if nc>cur+1e-9 { cur=nc; did=true; break; } else { labels.swap(nbr,ts); }
        }
        if !did { /* continue random attempts */ }
    }
    let label_to_row:HashMap<usize,&PlanRow>=grid_rows.iter().map(|r|(RECIPES.iter().position(|&n|n==r.name).unwrap(),*r)).collect();
    for (si,&(x,y)) in shifted_machine.iter().enumerate() {
        let li=labels[si];
        if li==lab_label {
            let pid=ctx.protos.id("lab")?;
            layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_modules(&[prod,prod])).ok()?;
        } else if li!=none_label {
            let r=label_to_row.get(&li)?;
            let pid=ctx.protos.id(r.machine)?; let rid=ctx.recipes.id(r.name)?;
            let mut mods=vec![];
            for _ in 0..r.slots { mods.push(if r.prod_ok{prod}else{match policy{Policy::Speed=>spd,Policy::Eff=>eff}}); }
            layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_recipe(rid).with_modules(&mods)).ok()?;
        }
    }
    if let Some(bm)=beacon_mode { if pattern!=Pattern::None {
        let (m1,m2)=match bm {BeaconMode::Speed=>(spd,spd),BeaconMode::Eff=>(eff,eff),BeaconMode::Mixed=>(spd,eff)};
        let pid=ctx.protos.id("beacon")?;
        for &(x,y) in &shifted_beacons { layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_modules(&[m1,m2])).ok()?; }
    }}
    if ref_count>0 {
        let pid=ctx.protos.id(ref_row.machine)?; let rid=ctx.recipes.id("advanced-oil-processing")?;
        for k in 0..ref_count {
            let c=(k as i32)%ref_cols; let rr=(k as i32)/ref_cols;
            let x=margin+c*ref_pitch_x; let y=ref_top+rr*ref_pitch_y;
            layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_recipe(rid).with_modules(&[prod,prod,prod])).ok()?;
        }
    }
    let mut fk=0usize;
    for r in &fluid_rows {
        let pid=ctx.protos.id(r.machine)?; let rid=ctx.recipes.id(r.name)?;
        let mut mods=vec![];
        for _ in 0..r.slots { mods.push(if r.prod_ok{prod}else{match policy{Policy::Speed=>spd,Policy::Eff=>eff}}); }
        for _ in 0..r.count {
            let c=(fk as i32)%fcols; let rr=(fk as i32)/fcols; fk+=1;
            let x=margin+c*fx_pitch; let y=fluid_top+rr*fy_pitch;
            layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_recipe(rid).with_modules(&mods)).ok()?;
        }
    }
    if fluid_beacons {
        if let Some(bm)=beacon_mode {
            let (m1,m2)=match bm {BeaconMode::Speed=>(spd,spd),BeaconMode::Eff=>(eff,eff),BeaconMode::Mixed=>(spd,eff)};
            let pid=ctx.protos.id("beacon")?;
            // uniform n=2 lattice: selected columns cover every machine column in +/-1; beacon rows above, between, below machine rows.
            let mut best_s:Option<i32>=None;
            for s in 0..3 {
                let mut ok=true;
                for c in 0..fcols {
                    let mut has=false;
                    for cb in (c-1)..=(c+1) { if cb>=0 && cb<fcols && cb.rem_euclid(3)==s {has=true;}} 
                    if !has {ok=false;break;}
                }
                if ok {best_s=Some(s);break;}
            }
            if let Some(s)=best_s {
                let mut beac_ys=vec![fluid_top-4];
                for r in 0..frows { beac_ys.push(fluid_top+r*fy_pitch+4); }
                for cb in 0..fcols { if cb.rem_euclid(3)==s {
                    let x=margin+cb*fx_pitch;
                    for &y in &beac_ys {
                        if y<0||y+2>=height {continue;}
                        layout.insert(&ctx.protos,EntitySpec::new(pid,x,y,NORTH).with_modules(&[m1,m2])).ok()?;
                    }
                }}
            }
        }
    }
    Some(layout)
}


fn route_and_eval(ctx:&Ctx<'_>, initial:&Layout, label:&str, sort_mode:u8) -> Option<(crate::synth::FactoryGrade, Layout)> {
    let Some((mut prob1, _raw_spm))=build_routing_problem_for_layout(initial,ctx.catalog,ctx.protos,ctx.recipes,AllowedModes::default()) else { return None; };
    for fd in &mut prob1.fluid_demands {
        match sort_mode {
            1 => { fd.endpoints.sort_by(|a,b| b.cmp(a)); }
            2 => { let lay=&prob1.base_layout; fd.endpoints.sort_by(|a,b| { let pa=lay.pos(a.0); let pb=lay.pos(b.0); (pa.0,pa.1,a.1).cmp(&(pb.0,pb.1,b.1)) }); }
            3 => { let lay=&prob1.base_layout; fd.endpoints.sort_by(|a,b| { let pa=lay.pos(a.0); let pb=lay.pos(b.0); (pb.0,pb.1,b.1).cmp(&(pa.0,pa.1,a.1)) }); }
            _ => { fd.endpoints.sort(); }
        }
    }
    prob1.item_demands.clear();
    let out1=ProductionRouter.route(&prob1);
    let Some((mut prob, _raw2))=build_routing_problem_for_layout(&out1.layout,ctx.catalog,ctx.protos,ctx.recipes,AllowedModes::default()) else { return None; };
    prob.fluid_demands.clear();
    let w=prob.base_layout.width; let h=prob.base_layout.height;
    let mut occ=vec![false;(w*h) as usize]; let mut mat=vec![EntityId::MAX;(w*h) as usize];
    for id in prob.base_layout.ids() {
        let p=ctx.protos.get(prob.base_layout.proto(id)); let rect=prob.base_layout.rect(ctx.protos,id);
        for (tx,ty) in rect.tiles() { if tx>=0&&ty>=0&&tx<w&&ty<h { occ[(ty*w+tx) as usize]=true; if p.role==Role::Machine { mat[(ty*w+tx) as usize]=id; } } }
    }
    let Some(bulk)=ctx.protos.id("bulk-inserter") else { return None; };
    let demands_info:Vec<(Vec<EntityId>, HashSet<EntityId>, f64)> = prob.item_demands.iter().map(|d|(d.producers.clone(), d.consumers.iter().copied().collect(), d.required_ips)).collect();
    for (di,(prods,conss,req)) in demands_info.into_iter().enumerate() {
        if prods.is_empty() || conss.is_empty() || req<=1e-7 { continue; }
        let mut cand:Vec<((i32,i32),u8)>=vec![];
        'outer_c: for pe in prods {
            let r=prob.base_layout.rect(ctx.protos,pe);
            for (qx,qy) in r.tiles() {
                for d in [NORTH,4u8,8,12] {
                    let (dx,dy)=cardinal_vector(d);
                    let ax=qx+dx; let ay=qy+dy; if ax<0||ay<0||ax>=w||ay>=h {continue;} let ai=(ay*w+ax) as usize;
                    if occ[ai] {continue;}
                    let tx=ax+dx; let ty=ay+dy; if tx<0||ty<0||tx>=w||ty>=h {continue;} let ci=(ty*w+tx) as usize;
                    let ce=mat[ci]; if ce==EntityId::MAX || !conss.contains(&ce) {continue;}
                    cand.push(((ax,ay), d^8));
                    if cand.len()>120 {break 'outer_c;}
                }
            }
        }
        let need=((req/BULK)-1e-9).ceil().max(1.0) as usize;
        let take=cand.len().min(need);
        let mut used_tiles:HashSet<(i32,i32)>=HashSet::new(); let mut placed=0usize;
        for ((ax,ay),dir) in cand.into_iter() {
            if placed>=take {break;}
            if used_tiles.contains(&(ax,ay)) || occ[(ay*w+ax) as usize] {continue;}
            let _=prob.base_layout.insert(ctx.protos,EntitySpec::new(bulk,ax,ay,dir));
            occ[(ay*w+ax) as usize]=true; used_tiles.insert((ax,ay)); placed+=1;
        }
        let residual=(req - placed as f64*BULK).max(0.0);
        prob.item_demands[di].required_ips = if residual<=1e-6 {0.0} else {residual};
    }
    if let (Some(belt_pid),Some(bulk_pid))=(ctx.protos.id("express-transport-belt"),ctx.protos.id("bulk-inserter")) {
        let demands_ext:Vec<(usize,Vec<EntityId>,f64)>=prob.item_demands.iter().enumerate().filter(|(_,d)|d.producers.is_empty()&&!d.consumers.is_empty()&&d.required_ips>1e-7).map(|(i,d)|(i,d.consumers.clone(),d.required_ips)).collect();
        for (di,conss,req) in demands_ext {
            let need=((req/BULK)-1e-9).ceil().max(1.0) as usize;
            let mut cands:Vec<((i32,i32),(i32,i32),u8)>=vec![];
            for ce in conss {
                let r=prob.base_layout.rect(ctx.protos,ce);
                for (qx,qy) in r.tiles() {
                    for d in [NORTH,4u8,8,12] {
                        let (dx,dy)=cardinal_vector(d);
                        let ax=qx+dx; let ay=qy+dy; let bx=ax+dx; let by=ay+dy;
                        if bx<0||by<0||bx>=w||by>=h {continue;}
                        if !(bx==0||by==0||bx==w-1||by==h-1) {continue;}
                        if ax<0||ay<0||ax>=w||ay>=h {continue;}
                        let ai=(ay*w+ax) as usize; let bi=(by*w+bx) as usize;
                        if occ[ai]||occ[bi] {continue;}
                        cands.push(((ax,ay),(bx,by),d));
                        if cands.len()>80 {break;}
                    }
                    if cands.len()>80 {break;}
                }
                if cands.len()>80 {break;}
            }
            let take=cands.len().min(need);
            let mut placed=0usize; let mut used:HashSet<(i32,i32)>=HashSet::new();
            for ((ax,ay),(bx,by),d) in cands.into_iter() {
                if placed>=take {break;}
                if used.contains(&(ax,ay))||used.contains(&(bx,by)) {continue;}
                let ai=(ay*w+ax) as usize; let bi=(by*w+bx) as usize;
                if occ[ai]||occ[bi] {continue;}
                if prob.base_layout.insert(ctx.protos,EntitySpec::new(belt_pid,bx,by,d)).is_err() {continue;}
                if prob.base_layout.insert(ctx.protos,EntitySpec::new(bulk_pid,ax,ay,d)).is_err() {continue;}
                occ[ai]=true; occ[bi]=true; used.insert((ax,ay)); used.insert((bx,by)); placed+=1;
            }
            let residual=(req - placed as f64*BULK).max(0.0);
            prob.item_demands[di].required_ips = if residual<=1e-6 {0.0} else {residual};
        }
    }
    let out=ProductionRouter.route(&prob);
    let g=verify_and_evaluate_factory(label,&out.layout,ctx.catalog,ctx.protos,ctx.recipes,ctx.min_spm);
    if g.valid { Some((g,out.layout)) } else { None }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Cfg { target:i32, policy_eff:bool, pat:u8, bmode:u8 } // pat 0 none,1 n1,2 n2,3 n3,4 n6; bmode 0 none,1 spd,2 eff,3 mix
fn make_pattern(p:u8)->Pattern { match p {1=>Pattern::N1,2=>Pattern::N2,3=>Pattern::N3,4=>Pattern::N6,_=>Pattern::None} }
fn make_policy(e:bool)->Policy { if e {Policy::Eff} else {Policy::Speed} }
fn make_bmode(b:u8)->Option<BeaconMode> { match b {1=>Some(BeaconMode::Speed),2=>Some(BeaconMode::Eff),3=>Some(BeaconMode::Mixed),_=>None} }

pub struct Candidate;

impl FreeFormSynthesizer for Candidate {
    fn name(&self) -> &'static str { "ds_max_ctrl" }
    fn approach(&self) -> &'static str {
        "Analytical 7-science sizing with per-fluid/ref/grid beacon budgets, SA recipe-adjacency placement, custom direct-insertion and boundary feeds, ProductionRouter fluid/power routing, and parallel Pareto archive search over mutable geometries, module policies, beacon patterns and SPM targets"
    }
    fn synthesize(&self, ctx: &SynthContext<'_>) -> Vec<SynthCandidate> {
        let start=Instant::now();
        let deadline=ctx.budget_secs-5.0;
        let mut cfgs:Vec<Cfg>=vec![];
        let mut seen:HashSet<Cfg>=HashSet::new();
        let push_cfg=|cfgs:&mut Vec<Cfg>,seen:&mut HashSet<Cfg>,target:i32,eff:bool,pat:u8,bmode:u8| {
            let c=Cfg{target,policy_eff:eff,pat,bmode}; if seen.insert(c){cfgs.push(c);}
        };
        // highest-value speed-beacon sweeps first
        for &pat in &[2u8,3,4,1] {
            for &t in &[120i32,60,240,90,180,30] {
                for &eff in &[false,true] { push_cfg(&mut cfgs,&mut seen,t,eff,pat,1); }
            }
        }
        // mixed and no-beacon and efficiency-beacon trade-offs
        for &bm in &[3u8,0,2] {
            for &pat in &[2u8,3,4,1] {
                if bm==0 && pat!=0 {continue;}
                for &t in &[60i32,120,240,30,90,180] {
                    for &eff in &[false,true] { push_cfg(&mut cfgs,&mut seen,t,eff,pat,bm); }
                }
            }
        }
        for &pat in &[0u8,2,3,4,1] {
            for &eff in &[false,true] { push_cfg(&mut cfgs,&mut seen,60,eff,pat,0); }
        }
        for &t in &[45i32] { for &eff in &[false,true] { for &pat in &[2u8,3,4,1] { push_cfg(&mut cfgs,&mut seen,t,eff,pat,1); } } }
        let geoms=[Geom{top_pad:2,ref_gap:5,fx_pitch:5,fy_pitch:8,ref_pitch_x:7,ref_pitch_y:10,main_gap:4},
                   Geom{top_pad:3,ref_gap:7,fx_pitch:5,fy_pitch:8,ref_pitch_x:7,ref_pitch_y:10,main_gap:4},
                   Geom{top_pad:3,ref_gap:7,fx_pitch:5,fy_pitch:9,ref_pitch_x:8,ref_pitch_y:10,main_gap:4},
                   Geom{top_pad:4,ref_gap:8,fx_pitch:5,fy_pitch:8,ref_pitch_x:7,ref_pitch_y:10,main_gap:4}];
        let results:Vec<(crate::synth::FactoryGrade,Layout,String)>=cfgs.par_iter().filter_map(|&cfg| {
            if Instant::now().duration_since(start).as_secs_f64()>deadline {return None;}
            let target=cfg.target as f64;
            let policy=make_policy(cfg.policy_eff);
            let pattern=make_pattern(cfg.pat);
            let bmode=make_bmode(cfg.bmode);
            let (bs_grid,bs_fluid)=if let Some(bm)=bmode {
                let ng=pattern_n(pattern).sqrt(); let nf=2.0f64.sqrt();
                match bm {BeaconMode::Speed=>(0.9*ng,0.9*nf),BeaconMode::Mixed=>(0.45*ng,0.45*nf),BeaconMode::Eff=>(0.0,0.0)}
            } else {(0.0,0.0)};
            let (rows,labs,crafts)=build_plan(ctx,target,policy,bs_grid,bs_fluid);
            let base=format!("t{}_{}_{}_{}",cfg.target,if cfg.policy_eff{"eff"}else{"spd"},
                match cfg.pat{1=>"n1",2=>"n2",3=>"n3",4=>"n6",_=>"none"},
                match cfg.bmode{1=>"spd",2=>"eff",3=>"mix",_=>"none"});
            for (gi,geom) in geoms.iter().enumerate() {
                if Instant::now().duration_since(start).as_secs_f64()>deadline {return None;}
                let Some(layout)=build_grid_layout(ctx,&rows,labs,policy,pattern,bmode,target,&crafts,*geom) else {continue;};
                for sort in 0..4u8 {
                    if Instant::now().duration_since(start).as_secs_f64()>deadline {return None;}
                    let label=format!("{base}_g{gi}_s{sort}");
                    if let Some((g,lay))=route_and_eval(ctx,&layout,&label,sort) {
                        return Some((g,lay,label));
                    }
                }
            }
            None
        }).collect();
        if results.is_empty(){return vec![];}
        let pts:Vec<[f64;3]>=results.iter().map(|(g,_,_)|[g.spm_per_1000_tiles,g.spm_per_gw,g.spm_per_inc_ms]).collect();
        let keep:HashSet<usize>=crate::synth::pareto_indices_3d(&pts).into_iter().collect();
        let mut out=Vec::new();
        for (i,(_,lay,label)) in results.into_iter().enumerate() {
            if keep.contains(&i){out.push(SynthCandidate{label,layout:lay});}
        }
        out.sort_by(|a,b| a.label.cmp(&b.label));
        out
    }
}
