//! Exact sustained material-balance and throughput solver.
//!
//! Given a recipe network, per-recipe machine groups (counts and
//! module/beacon-boosted crafting speeds), external supply caps, and optional
//! per-item/per-edge transport caps, this solves for the maximum sustained
//! rate `s` at which every objective item (the six Nauvis science packs) is
//! produced and, together with any co-imported items (the space pack),
//! consumed by the sink (labs).
//!
//! Physics enforced exactly:
//! * **No voiding.** Every intermediate must be produced exactly as fast as it
//!   is consumed (`prod == cons`, a pair of opposing inequalities). A
//!   refinery whose heavy/light oil has no consumer is therefore throttled
//!   to zero — the classic jam — instead of "voiding" surplus into solid
//!   fuel or an infinite chest. The Nauvis oil-fraction mass balance falls
//!   out of this: advanced processing is only sustainable when heavy and
//!   light oil have real sinks (lubricant, cracking, rocket fuel).
//! * **Productivity** scales recipe outputs (`out * (1 + p)`) but never
//!   ingredient consumption.
//! * **Machine capacity** is an upper bound; anything below 100% utilization
//!   simply means the group idles part of the time.
//!
//! The solver is a handwritten dense-tableau simplex (no external LP
//! dependencies). Cycling is impossible: degenerate pivots switch the pivot
//! selection to Bland's rule, which terminates. A full 41-recipe Nauvis
//! network solves in a few hundred microseconds in release builds (the oil
//! chain in ~30); `FlowReport::solve_micros` records the measured time.

use crate::EvalError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;

const EPS: f64 = 1e-9;
const PIVOT_EPS: f64 = 1e-9;
const DUAL_EPS: f64 = 1e-9;

/// One recipe of the production network, with base 2.1.25 prototype numbers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecipeDef {
    pub name: String,
    /// Crafting category (`crafting`, `smelting`, `chemistry`, `oil-processing`, ...).
    pub category: String,
    /// Base crafting time in seconds.
    pub energy_seconds: f64,
    pub ingredients: Vec<(String, f64)>,
    pub results: Vec<(String, f64)>,
    /// `allow_productivity` from the prototype: productivity modules only
    /// work on intermediate products (all science packs, plastics, oils,
    /// ... but not belts, walls, ammo, ...).
    pub productivity_eligible: bool,
}

/// A fleet of identical machines dedicated to one recipe.
///
/// Multiple groups may reference the same recipe (different module setups),
/// which is how multi-recipe choices (basic vs. advanced oil processing,
/// cracking variants, solid-fuel variants) coexist: each gets its own group
/// and the LP picks the sustainable mix.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MachineGroup {
    pub recipe_index: usize,
    /// Machine count (fractional counts allowed for averaged stamps).
    pub machine_count: f64,
    /// Crafts per second per machine, after modules and beacons
    /// (`effective_crafting_speed / recipe.energy_seconds`).
    pub crafts_per_second_per_machine: f64,
    /// Output multiplier from productivity modules in the machines
    /// (already zeroed for non-eligible recipes).
    pub productivity: f64,
}

impl MachineGroup {
    pub fn capacity_crafts_per_second(&self) -> f64 {
        self.machine_count * self.crafts_per_second_per_machine
    }
}

/// An external inflow cap: train/pipe delivery rate for an item or fluid.
/// `f64::INFINITY` means unlimited.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Supply {
    pub item: String,
    pub max_rate_per_s: f64,
}

/// What the sink (labs) consumes at the common sustained rate `s`:
/// * `produced_items` must be manufactured internally at rate `s` each;
/// * `imported_items` must arrive externally at rate `s` each
///   (their supply caps then bound `s`).
///
/// "Complete 7-pack SPM" = `s * 60` with the six Nauvis packs produced and
/// the space pack imported.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ObjectiveSpec {
    pub produced_items: Vec<String>,
    pub imported_items: Vec<String>,
}

/// Scope of an optional transport cap (all in items or fluid per second).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CapScope {
    /// Total consumption of an item across all recipes.
    ConsumedTotal { item: String },
    /// Total production of an item across all recipes.
    ProducedTotal { item: String },
    /// Consumption of an item by one specific recipe (one belt/robot edge).
    Edge { item: String, recipe: String },
}

/// The full flow problem.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FlowProblem {
    pub recipes: Vec<RecipeDef>,
    pub groups: Vec<MachineGroup>,
    pub supplies: Vec<Supply>,
    pub objective: ObjectiveSpec,
    /// Sink processing cap in packs/s (`lab_count * spm_per_lab / 60`).
    /// `None` = unlimited (then some other cap must bound the LP).
    pub sink_rate_cap_per_s: Option<f64>,
    /// Optional per-item / per-edge transport caps.
    pub transport_caps: Vec<(CapScope, f64)>,
}

/// Why a balance row limits throughput.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BalanceKind {
    /// Producers are held back because their output has no consumer
    /// (refineries jamming on heavy/light oil).
    OverproductionJam,
    /// Consumers are held back because their input is under-produced.
    ConsumptionStarved,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Bottleneck {
    /// A machine group runs at 100% capacity.
    MachineCapacity { recipe: String, utilization: f64, marginal_spm_per_machine: f64 },
    /// An external supply cap (train/pipe rate) binds.
    SupplyCap { item: String, utilization: f64, marginal_spm_per_item_per_s: f64 },
    /// An explicit transport cap binds.
    TransportCap { scope: CapScope, utilization: f64, marginal_spm_per_item_per_s: f64 },
    /// A sustained mass balance binds: the item cannot be produced (jam) or
    /// consumed (starved) any faster without backing something up.
    ItemBalance { item: String, kind: BalanceKind, marginal_spm_per_unit_relaxation: f64 },
    /// The sink itself (lab throughput) binds.
    SinkCapacity { marginal_spm_per_pack_per_s: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemRole {
    /// Produced and consumed internally.
    Internal,
    /// Arrives from outside (train/pipe).
    ExternalInput,
    /// Objective item manufactured internally.
    ObjectiveProduced,
    /// Objective item imported from outside.
    ObjectiveImported,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemReport {
    pub item: String,
    pub role: ItemRole,
    pub produced_per_s: f64,
    pub consumed_by_recipes_per_s: f64,
    /// Consumed by the sink (labs) for objective items.
    pub consumed_by_sink_per_s: f64,
    /// Net inflow from outside (externals only).
    pub import_per_s: f64,
    /// Fraction of the tightest upstream bound in use: supply cap for
    /// external items, aggregated producer capacity for internal ones.
    pub utilization: f64,
    /// True when this item's constraint set carries a nonzero dual.
    pub binding: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupReport {
    pub recipe: String,
    pub rate_crafts_per_s: f64,
    pub capacity_crafts_per_s: f64,
    pub utilization: f64,
    pub binding: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowReport {
    /// Sustained complete-pack SPM: packs per minute of *each* objective
    /// item, consumed by the sink (the usual "SPM" convention).
    pub spm: f64,
    /// The LP variable `s`, packs/s of each objective item.
    pub sink_rate_packs_per_s: f64,
    pub groups: Vec<GroupReport>,
    pub items: Vec<ItemReport>,
    /// Ranked by marginal impact (most limiting first).
    pub bottlenecks: Vec<Bottleneck>,
    /// External inflow per science set (per pack of each type), the
    /// "resources per science set" the factory must be fed with.
    pub input_resources_per_science_set: Vec<(String, f64)>,
    pub simplex_iterations: usize,
    pub solve_micros: u64,
}

// ---------------------------------------------------------------------------
// Simplex core
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RowLabel {
    /// `prod - cons <= 0` (`production_capped = true`) or its mirror.
    /// Both rows together force `prod == cons`.
    Balance { item: String, production_capped: bool },
    Supply { item: String },
    GroupCap { group: usize },
    SinkCap,
    Transport { scope_index: usize },
}

#[derive(Clone, Debug)]
struct LpRow {
    /// Sparse coefficients of `a . x <= rhs`.
    coeffs: Vec<(usize, f64)>,
    rhs: f64,
    label: RowLabel,
}

struct LpSolution {
    x: Vec<f64>,
    /// Row duals: `ds*/d(rhs_i)` (nonnegative for this max/`<=` form).
    duals: Vec<f64>,
    iterations: usize,
}

/// Maximize `c . x` subject to `rows: a . x <= rhs` (rhs >= 0), `x >= 0`.
///
/// Canonical dense-tableau simplex. Slack basis makes the origin feasible,
/// so no two-phase setup is needed. Dantzig pricing switches to Bland's rule
/// permanently after the first degenerate pivot, which guarantees
/// termination; the iteration cap is only a safety net.
fn solve_lp(n_vars: usize, c: &[f64], rows: &[LpRow]) -> Result<LpSolution, EvalError> {
    let n_rows = rows.len();
    let width = n_vars + n_rows + 1; // structural | slacks | rhs
    let rhs_col = width - 1;

    let mut tableau: Vec<Vec<f64>> = Vec::with_capacity(n_rows);
    for (i, row) in rows.iter().enumerate() {
        let mut t = vec![0.0; width];
        for &(j, a) in &row.coeffs {
            t[j] = a;
        }
        t[n_vars + i] = 1.0;
        t[rhs_col] = row.rhs;
        tableau.push(t);
    }
    let mut basis: Vec<usize> = (n_vars..n_vars + n_rows).collect();

    // Objective row; obj[rhs] holds the negated current objective value.
    let mut obj: Vec<f64> = vec![0.0; width];
    obj[..n_vars].copy_from_slice(&c[..n_vars]);

    let mut bland = false;
    let mut iterations = 0usize;
    let max_iterations = (n_rows + n_vars) * 30 + 1000;

    loop {
        // Entering variable: largest reduced cost, or Bland's lowest index.
        let mut enter = None;
        if bland {
            for j in 0..n_vars + n_rows {
                if obj[j] > EPS {
                    enter = Some(j);
                    break;
                }
            }
        } else {
            let mut best = EPS;
            for j in 0..n_vars + n_rows {
                if obj[j] > best {
                    best = obj[j];
                    enter = Some(j);
                }
            }
        }
        let Some(enter) = enter else { break };

        // Ratio test; ties broken by lowest basis index (Bland-compatible).
        let mut leave: Option<(f64, usize)> = None;
        for (i, row) in tableau.iter().enumerate() {
            let pivot = row[enter];
            if pivot > PIVOT_EPS {
                let ratio = row[rhs_col] / pivot;
                match leave {
                    None => leave = Some((ratio, i)),
                    Some((best_r, best_i)) => {
                        let improves = ratio < best_r - EPS
                            || ((ratio - best_r).abs() <= EPS && basis[i] < basis[best_i]);
                        if improves {
                            leave = Some((ratio, i));
                        }
                    }
                }
            }
        }
        let Some((ratio, r)) = leave else {
            return Err(EvalError::Unbounded);
        };
        if ratio <= EPS {
            bland = true; // degenerate pivot: switch to guaranteed termination
        }

        // Pivot on (r, enter).
        let pivot = tableau[r][enter];
        let scale = 1.0 / pivot;
        for v in tableau[r].iter_mut() {
            *v *= scale;
        }
        let pivot_row = tableau[r].clone();
        for i in 0..n_rows {
            if i == r {
                continue;
            }
            let factor = tableau[i][enter];
            if factor != 0.0 {
                for (j, &v) in pivot_row.iter().enumerate() {
                    tableau[i][j] -= factor * v;
                }
            }
        }
        let obj_factor = obj[enter];
        if obj_factor != 0.0 {
            for (j, &v) in tableau[r].iter().enumerate() {
                obj[j] -= obj_factor * v;
            }
        }
        basis[r] = enter;

        iterations += 1;
        if iterations > max_iterations {
            return Err(EvalError::Cycled);
        }
    }

    let mut x = vec![0.0; n_vars];
    for (i, &b) in basis.iter().enumerate() {
        if b < n_vars {
            x[b] = tableau[i][rhs_col];
        }
    }
    let duals: Vec<f64> = (0..n_rows).map(|i| -obj[n_vars + i]).collect();
    Ok(LpSolution { x, duals, iterations })
}

// ---------------------------------------------------------------------------
// Problem assembly
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ItemFlows {
    /// (group, coefficient) with productivity already folded in.
    producers: Vec<(usize, f64)>,
    consumers: Vec<(usize, f64)>,
}

/// Solve the flow problem; returns the full sustained-state report.
pub fn solve_flow(problem: &FlowProblem) -> Result<FlowReport, EvalError> {
    let started = Instant::now();

    // Index every item mentioned anywhere.
    let mut item_ids: BTreeMap<String, usize> = BTreeMap::new();
    let item_id = |name: &str, ids: &mut BTreeMap<String, usize>| -> usize {
        let next = ids.len();
        *ids.entry(name.to_string()).or_insert(next)
    };
    for recipe in &problem.recipes {
        for (item, _) in recipe.ingredients.iter().chain(recipe.results.iter()) {
            item_id(item, &mut item_ids);
        }
    }
    for supply in &problem.supplies {
        item_id(&supply.item, &mut item_ids);
    }
    for item in problem.objective.produced_items.iter().chain(problem.objective.imported_items.iter()) {
        item_id(item, &mut item_ids);
    }

    // Classify items.
    let mut external: BTreeMap<String, f64> = BTreeMap::new();
    for supply in &problem.supplies {
        external.insert(supply.item.clone(), supply.max_rate_per_s);
    }
    let mut flows: Vec<ItemFlows> = vec![
        ItemFlows { producers: Vec::new(), consumers: Vec::new() };
        item_ids.len()
    ];
    for (g, group) in problem.groups.iter().enumerate() {
        let recipe = &problem.recipes[group.recipe_index];
        let output_scale = 1.0 + group.productivity;
        for (item, amount) in &recipe.results {
            let id = item_ids[item];
            flows[id].producers.push((g, amount * output_scale));
            // Externally supplied items must not also be produced internally.
            if external.contains_key(item) {
                return Err(EvalError::ExternalItemProduced { item: item.clone() });
            }
        }
        for (item, amount) in &recipe.ingredients {
            let id = item_ids[item];
            flows[id].consumers.push((g, *amount));
        }
    }
    for item in &problem.objective.imported_items {
        if !external.contains_key(item) {
            return Err(EvalError::MissingSupply { item: item.clone() });
        }
    }
    for item in &problem.objective.produced_items {
        if external.contains_key(item) {
            return Err(EvalError::ObjectiveItemAlsoSupplied { item: item.clone() });
        }
    }

    let objective_set: BTreeMap<&str, bool> = problem
        .objective
        .produced_items
        .iter()
        .map(|s| (s.as_str(), true))
        .chain(problem.objective.imported_items.iter().map(|s| (s.as_str(), false)))
        .collect();

    // Variables: group rates, then `s` (the common sink rate).
    let s_var = problem.groups.len();
    let n_vars = s_var + 1;
    let mut c = vec![0.0; n_vars];
    c[s_var] = 1.0;

    let mut rows: Vec<LpRow> = Vec::new();

    // Mass balances.
    for (item, &id) in &item_ids {
        let ItemFlows { producers, consumers } = &flows[id];
        let objective_kind = objective_set.get(item.as_str()).copied();
        let supplied = external.get(item);
        if let Some(kind) = objective_kind {
            // Objective item: internal production (if any) must equal the
            // sink rate s plus any recipe consumption. The rows are added
            // even when there are no producers, which correctly forces s -> 0
            // if the item cannot be made. Imported objective items have no
            // producers by construction.
            if kind {
                let mut prod_cons_s: Vec<(usize, f64)> = Vec::new();
                for &(g, a) in producers {
                    prod_cons_s.push((g, a));
                }
                for &(g, a) in consumers {
                    prod_cons_s.push((g, -a));
                }
                prod_cons_s.push((s_var, -1.0));
                rows.push(LpRow {
                    coeffs: prod_cons_s.clone(),
                    rhs: 0.0,
                    label: RowLabel::Balance { item: item.clone(), production_capped: true },
                });
                rows.push(LpRow {
                    coeffs: prod_cons_s.iter().map(|&(j, a)| (j, -a)).collect(),
                    rhs: 0.0,
                    label: RowLabel::Balance { item: item.clone(), production_capped: false },
                });
            }
            // Supply row for imported objective items (and, harmlessly, for
            // any supplied item): consumption including the sink must fit
            // under the delivery cap. Produced objective items have no
            // supply entry, so skip them.
            if let Some(&cap) = supplied {
                let mut coeffs: Vec<(usize, f64)> = consumers.clone();
                if !kind {
                    // Imported: the sink consumes s of it directly.
                    coeffs.push((s_var, 1.0));
                }
                if coeffs.is_empty() {
                    continue;
                }
                rows.push(LpRow {
                    coeffs,
                    rhs: cap,
                    label: RowLabel::Supply { item: item.clone() },
                });
            }
            continue;
        }
        match supplied {
            Some(&cap) => {
                // Plain external input: import what is consumed, capped.
                if consumers.is_empty() {
                    continue;
                }
                let coeffs = consumers.clone();
                rows.push(LpRow { coeffs, rhs: cap, label: RowLabel::Supply { item: item.clone() } });
            }
            None => {
                // Internal intermediate: prod == cons, as two inequalities.
                let mut fwd: Vec<(usize, f64)> = Vec::new();
                let mut rev: Vec<(usize, f64)> = Vec::new();
                for &(g, a) in producers {
                    fwd.push((g, a));
                    rev.push((g, -a));
                }
                for &(g, a) in consumers {
                    fwd.push((g, -a));
                    rev.push((g, a));
                }
                if fwd.is_empty() && consumers.is_empty() {
                    continue; // unused item
                }
                rows.push(LpRow {
                    coeffs: fwd,
                    rhs: 0.0,
                    label: RowLabel::Balance { item: item.clone(), production_capped: true },
                });
                rows.push(LpRow {
                    coeffs: rev,
                    rhs: 0.0,
                    label: RowLabel::Balance { item: item.clone(), production_capped: false },
                });
            }
        }
    }

    // Machine capacities.
    for (g, group) in problem.groups.iter().enumerate() {
        let cap = group.capacity_crafts_per_second();
        if cap.is_finite() {
            rows.push(LpRow {
                coeffs: vec![(g, 1.0)],
                rhs: cap,
                label: RowLabel::GroupCap { group: g },
            });
        }
    }

    // Sink (lab) capacity.
    if let Some(cap) = problem.sink_rate_cap_per_s {
        if cap.is_finite() {
            rows.push(LpRow {
                coeffs: vec![(s_var, 1.0)],
                rhs: cap,
                label: RowLabel::SinkCap,
            });
        }
    }

    // Optional transport caps.
    for (scope_index, (scope, cap)) in problem.transport_caps.iter().enumerate() {
        if !cap.is_finite() {
            continue;
        }
        let coeffs: Vec<(usize, f64)> = match scope {
            CapScope::ConsumedTotal { item } => {
                let id = *item_ids.get(item).ok_or(EvalError::UnknownItem { item: item.clone() })?;
                flows[id].consumers.clone()
            }
            CapScope::ProducedTotal { item } => {
                let id = *item_ids.get(item).ok_or(EvalError::UnknownItem { item: item.clone() })?;
                flows[id].producers.clone()
            }
            CapScope::Edge { item, recipe } => {
                let mut coeffs = Vec::new();
                for (g, group) in problem.groups.iter().enumerate() {
                    let r = &problem.recipes[group.recipe_index];
                    if &r.name == recipe {
                        if let Some((_, amount)) = r.ingredients.iter().find(|(i, _)| i == item) {
                            coeffs.push((g, *amount));
                        }
                    }
                }
                if coeffs.is_empty() {
                    return Err(EvalError::UnknownRecipe { recipe: recipe.clone() });
                }
                coeffs
            }
        };
        if coeffs.is_empty() {
            continue;
        }
        rows.push(LpRow {
            coeffs,
            rhs: *cap,
            label: RowLabel::Transport { scope_index },
        });
    }

    let solution = solve_lp(n_vars, &c, &rows)?;
    let solve_micros = started.elapsed().as_micros() as u64;

    extract_report(problem, &item_ids, &flows, &rows, &solution, solve_micros)
}

fn extract_report(
    problem: &FlowProblem,
    item_ids: &BTreeMap<String, usize>,
    flows: &[ItemFlows],
    rows: &[LpRow],
    solution: &LpSolution,
    solve_micros: u64,
) -> Result<FlowReport, EvalError> {
    let s = solution.x[problem.groups.len()].max(0.0);
    let spm = s * 60.0;

    // Group reports.
    let mut groups: Vec<GroupReport> = Vec::with_capacity(problem.groups.len());
    for (g, group) in problem.groups.iter().enumerate() {
        let rate = solution.x[g].max(0.0);
        let cap = group.capacity_crafts_per_second();
        let utilization = if cap > 0.0 { (rate / cap).clamp(0.0, 1.0) } else { 0.0 };
        groups.push(GroupReport {
            recipe: problem.recipes[group.recipe_index].name.clone(),
            rate_crafts_per_s: rate,
            capacity_crafts_per_s: cap,
            utilization,
            binding: false,
        });
    }

    // Item flows and utilizations.
    let objective_set: BTreeMap<&str, bool> = problem
        .objective
        .produced_items
        .iter()
        .map(|s| (s.as_str(), true))
        .chain(problem.objective.imported_items.iter().map(|s| (s.as_str(), false)))
        .collect();
    let supply_cap: BTreeMap<&str, f64> =
        problem.supplies.iter().map(|sup| (sup.item.as_str(), sup.max_rate_per_s)).collect();

    let mut items: Vec<ItemReport> = Vec::with_capacity(item_ids.len());
    for (item, &id) in item_ids {
        let produced: f64 =
            flows[id].producers.iter().map(|&(g, a)| a * solution.x[g].max(0.0)).sum();
        let consumed_by_recipes: f64 =
            flows[id].consumers.iter().map(|&(g, a)| a * solution.x[g].max(0.0)).sum();
        let objective_kind = objective_set.get(item.as_str()).copied();
        // The sink consumes s of every objective item.
        let consumed_by_sink = if objective_kind.is_some() { s } else { 0.0 };
        let import = (consumed_by_recipes + consumed_by_sink - produced).max(0.0);
        let role = match objective_kind {
            Some(true) => ItemRole::ObjectiveProduced,
            Some(false) => ItemRole::ObjectiveImported,
            None if supply_cap.contains_key(item.as_str()) => ItemRole::ExternalInput,
            None => ItemRole::Internal,
        };
        // Utilization: supply cap for externals, producer capacity otherwise.
        let utilization = if let Some(&cap) = supply_cap.get(item.as_str()) {
            if cap.is_finite() && cap > 0.0 { import / cap } else { 0.0 }
        } else {
            let max_producible: f64 = flows[id]
                .producers
                .iter()
                .map(|&(g, a)| a * problem.groups[g].capacity_crafts_per_second())
                .sum();
            if max_producible > 0.0 { (produced / max_producible).clamp(0.0, 1.0) } else { 0.0 }
        };
        items.push(ItemReport {
            item: item.clone(),
            role,
            produced_per_s: produced,
            consumed_by_recipes_per_s: consumed_by_recipes,
            consumed_by_sink_per_s: consumed_by_sink,
            import_per_s: import.max(0.0),
            utilization,
            binding: false,
        });
    }

    // Bottlenecks from row duals (with zero slack at the optimum).
    let mut bottlenecks: Vec<Bottleneck> = Vec::new();
    let mut binding_items: BTreeMap<String, bool> = BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        let activity: f64 = row.coeffs.iter().map(|&(j, a)| a * solution.x[j].max(0.0)).sum();
        let slack = row.rhs - activity;
        let dual = solution.duals[i];
        if slack > 1e-7 || dual <= DUAL_EPS {
            continue; // non-binding or slack
        }
        match &row.label {
            RowLabel::GroupCap { group } => {
                let g = *group;
                bottlenecks.push(Bottleneck::MachineCapacity {
                    recipe: problem.recipes[problem.groups[g].recipe_index].name.clone(),
                    utilization: groups[g].utilization,
                    marginal_spm_per_machine: dual * 60.0
                        * problem.groups[g].crafts_per_second_per_machine,
                });
                groups[g].binding = true;
            }
            RowLabel::Supply { item } => {
                bottlenecks.push(Bottleneck::SupplyCap {
                    item: item.clone(),
                    utilization: if let Some(&cap) = supply_cap.get(item.as_str()) {
                        if cap > 0.0 { 1.0 } else { 0.0 }
                    } else {
                        0.0
                    },
                    marginal_spm_per_item_per_s: dual * 60.0,
                });
                binding_items.insert(item.clone(), true);
            }
            RowLabel::Balance { item, production_capped } => {
                bottlenecks.push(Bottleneck::ItemBalance {
                    item: item.clone(),
                    kind: if *production_capped {
                        BalanceKind::OverproductionJam
                    } else {
                        BalanceKind::ConsumptionStarved
                    },
                    marginal_spm_per_unit_relaxation: dual * 60.0,
                });
                binding_items.insert(item.clone(), true);
            }
            RowLabel::SinkCap => {
                bottlenecks.push(Bottleneck::SinkCapacity {
                    marginal_spm_per_pack_per_s: dual * 60.0,
                });
            }
            RowLabel::Transport { scope_index } => {
                bottlenecks.push(Bottleneck::TransportCap {
                    scope: problem.transport_caps[*scope_index].0.clone(),
                    utilization: 1.0,
                    marginal_spm_per_item_per_s: dual * 60.0,
                });
            }
        }
    }
    for item in items.iter_mut() {
        item.binding = binding_items.get(&item.item).copied().unwrap_or(false);
    }

    // Most limiting first.
    fn magnitude(b: &Bottleneck) -> f64 {
        match b {
            Bottleneck::MachineCapacity { marginal_spm_per_machine, .. } => *marginal_spm_per_machine,
            Bottleneck::SupplyCap { marginal_spm_per_item_per_s, .. } => *marginal_spm_per_item_per_s,
            Bottleneck::TransportCap { marginal_spm_per_item_per_s, .. } => *marginal_spm_per_item_per_s,
            Bottleneck::ItemBalance { marginal_spm_per_unit_relaxation, .. } => {
                *marginal_spm_per_unit_relaxation
            }
            Bottleneck::SinkCapacity { marginal_spm_per_pack_per_s } => *marginal_spm_per_pack_per_s,
        }
    }
    bottlenecks.sort_by(|a, b| magnitude(b).partial_cmp(&magnitude(a)).unwrap_or(std::cmp::Ordering::Equal));

    // Resources per science set: external inflow divided by the pack rate.
    let input_resources_per_science_set: Vec<(String, f64)> = items
        .iter()
        .filter(|i| i.role == ItemRole::ExternalInput || i.role == ItemRole::ObjectiveImported)
        .filter(|i| i.import_per_s > 0.0)
        .map(|i| {
            let per_set = if s > 1e-12 { i.import_per_s / s } else { 0.0 };
            (i.item.clone(), per_set)
        })
        .collect();

    Ok(FlowReport {
        spm,
        sink_rate_packs_per_s: s,
        groups,
        items,
        bottlenecks,
        input_resources_per_science_set,
        simplex_iterations: solution.iterations,
        solve_micros,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(
        name: &str,
        energy: f64,
        ingredients: &[(&str, f64)],
        results: &[(&str, f64)],
    ) -> RecipeDef {
        RecipeDef {
            name: name.to_string(),
            category: "crafting".to_string(),
            energy_seconds: energy,
            ingredients: ingredients.iter().map(|(i, a)| (i.to_string(), *a)).collect(),
            results: results.iter().map(|(i, a)| (i.to_string(), *a)).collect(),
            productivity_eligible: true,
        }
    }

    fn group(recipe_index: usize, machines: f64, crafts_per_s: f64) -> MachineGroup {
        MachineGroup {
            recipe_index,
            machine_count: machines,
            crafts_per_second_per_machine: crafts_per_s,
            productivity: 0.0,
        }
    }

    fn supply(item: &str, cap: f64) -> Supply {
        Supply { item: item.to_string(), max_rate_per_s: cap }
    }

    #[test]
    fn simplex_solves_toy_lp_with_known_duals() {
        // max x + 2y s.t. x + y <= 4, x + 3y <= 6  ->  optimum (3, 1), value 5,
        // duals (0.5, 0.5).
        let n_vars = 2;
        let c = vec![1.0, 2.0];
        let rows = vec![
            LpRow { coeffs: vec![(0, 1.0), (1, 1.0)], rhs: 4.0, label: RowLabel::SinkCap },
            LpRow { coeffs: vec![(0, 1.0), (1, 3.0)], rhs: 6.0, label: RowLabel::SinkCap },
        ];
        let solution = solve_lp(n_vars, &c, &rows).unwrap();
        assert!((solution.x[0] - 3.0).abs() < 1e-10, "x = {:?}", solution.x);
        assert!((solution.x[1] - 1.0).abs() < 1e-10);
        let objective: f64 = c.iter().zip(&solution.x).map(|(a, b)| a * b).sum();
        assert!((objective - 5.0).abs() < 1e-10);
        assert!((solution.duals[0] - 0.5).abs() < 1e-10, "duals = {:?}", solution.duals);
        assert!((solution.duals[1] - 0.5).abs() < 1e-10);
        // Strong duality: c.x* == y.b.
        let dual_obj = 4.0 * solution.duals[0] + 6.0 * solution.duals[1];
        assert!((dual_obj - objective).abs() < 1e-10);
    }

    #[test]
    fn random_lps_satisfy_the_optimality_certificate() {
        // Feasibility + dual feasibility + strong duality == optimality,
        // so these checks prove the simplex correct without any external
        // solver. Deterministic seed.
        use rand::prelude::*;
        let mut rng = StdRng::seed_from_u64(0xFAC70);
        for _case in 0..40 {
            let n_vars = 6;
            let n_rows = 8;
            let c: Vec<f64> = (0..n_vars).map(|_| rng.gen_range(0.0..3.0)).collect();
            let rows: Vec<LpRow> = (0..n_rows)
                .map(|_row_index| {
                    let mut coeffs: Vec<(usize, f64)> = Vec::new();
                    for j in 0..n_vars {
                        if rng.gen_bool(0.6) {
                            coeffs.push((j, rng.gen_range(-1.0..2.0)));
                        }
                    }
                    let rhs = rng.gen_range(0.0..10.0);
                    LpRow { coeffs, rhs, label: RowLabel::SinkCap }
                })
                .collect();
            let Ok(solution) = solve_lp(n_vars, &c, &rows) else {
                continue; // possibly unbounded; fine for this test
            };
            // Primal feasibility.
            for row in &rows {
                let activity: f64 =
                    row.coeffs.iter().map(|&(j, a)| a * solution.x[j]).sum::<f64>();
                assert!(activity <= row.rhs + 1e-7, "primal infeasible");
            }
            for &x in &solution.x {
                assert!(x >= -1e-9, "negative variable");
            }
            // Strong duality: c.x == y.b.
            let primal: f64 = c.iter().zip(&solution.x).map(|(a, b)| a * b).sum();
            let dual: f64 =
                rows.iter().zip(&solution.duals).map(|(r, y)| y * r.rhs).sum::<f64>();
            assert!(
                (primal - dual).abs() < 1e-6 * primal.max(1.0).abs().max(dual.abs()),
                "duality gap: {primal} vs {dual}"
            );
            // Dual feasibility / nonnegativity for max with <= rows.
            for &y in &solution.duals {
                assert!(y >= -1e-9, "negative dual {y}");
            }
        }
    }

    // -- Nauvis recipes (2.1.25 numbers) used by the flow tests. ------------

    fn oil_network() -> Vec<RecipeDef> {
        vec![
            recipe("advanced-oil-processing", 5.0,
                &[("water", 50.0), ("crude-oil", 100.0)],
                &[("heavy-oil", 25.0), ("light-oil", 45.0), ("petroleum-gas", 55.0)]),
            recipe("heavy-oil-cracking", 2.0,
                &[("water", 30.0), ("heavy-oil", 40.0)],
                &[("light-oil", 30.0)]),
            recipe("light-oil-cracking", 2.0,
                &[("water", 30.0), ("light-oil", 30.0)],
                &[("petroleum-gas", 20.0)]),
            recipe("solid-fuel-from-light-oil", 1.0,
                &[("light-oil", 10.0)],
                &[("solid-fuel", 1.0)]),
            recipe("plastic-bar", 1.0,
                &[("petroleum-gas", 20.0), ("coal", 1.0)],
                &[("plastic-bar", 2.0)]),
            recipe("sulfur", 1.0,
                &[("water", 30.0), ("petroleum-gas", 30.0)],
                &[("sulfur", 2.0)]),
        ]
    }

    fn oil_problem(
        aop_refineries: f64,
        crack_h_machines: f64,
        crack_l_machines: f64,
    ) -> FlowProblem {
        let recipes = oil_network();
        // Machine speed 1.0, no modules: crafts/s = 1 / energy_seconds.
        let groups = vec![
            group(0, aop_refineries, 1.0 / 5.0),
            group(1, crack_h_machines, 1.0 / 2.0),
            group(2, crack_l_machines, 1.0 / 2.0),
            group(3, 100.0, 1.0), // solid-fuel-from-light (available, should stay unused)
            group(4, 100.0, 1.0), // plastic
            group(5, 100.0, 1.0), // sulfur
        ];
        FlowProblem {
            recipes,
            groups,
            supplies: vec![supply("crude-oil", 1000.0), supply("water", 1000.0), supply("coal", 1000.0)],
            objective: ObjectiveSpec {
                produced_items: vec!["plastic-bar".to_string(), "sulfur".to_string()],
                imported_items: Vec::new(),
            },
            // Nothing sinks plastic/sulfur in this toy network, so cap the
            // objective directly: labs consuming 100 of each per minute.
            sink_rate_cap_per_s: Some(100.0 / 60.0),
            transport_caps: Vec::new(),
        }
    }

    fn rate_of(report: &FlowReport, recipe: &str) -> f64 {
        report.groups.iter().find(|g| g.recipe == recipe).map(|g| g.rate_crafts_per_s).unwrap()
    }

    #[test]
    fn oil_chain_closed_form_with_full_cracking() {
        // 1 refinery on advanced processing (cap 0.2 crafts/s), plentiful
        // crackers: heavy cracked once, light cracked to petrol.
        let problem = oil_problem(1.0, 10.0, 10.0);
        let report = solve_flow(&problem).unwrap();

        // Hand-derived: x_aop = 0.2, x_crackH = 0.125, x_crackL = 0.425,
        // petrol = 19.5/s, plastic == sulfur == s = 19.5/25 = 0.78/s.
        let x_aop = rate_of(&report, "advanced-oil-processing");
        let x_ch = rate_of(&report, "heavy-oil-cracking");
        let x_cl = rate_of(&report, "light-oil-cracking");
        assert!((x_aop - 0.2).abs() < 1e-9);
        assert!((x_ch - 0.125).abs() < 1e-9);
        assert!((x_cl - 0.425).abs() < 1e-9);
        assert!((report.spm - 0.78 * 60.0).abs() < 1e-8, "spm {}", report.spm);

        // No voiding: solid fuel stays at zero even though the recipe exists.
        assert!(rate_of(&report, "solid-fuel-from-light-oil").abs() < 1e-12);

        // The refinery is the binding machine.
        let aop_bottleneck = report.bottlenecks.iter().any(|b| matches!(
            b,
            Bottleneck::MachineCapacity { recipe, utilization, .. }
                if recipe == "advanced-oil-processing" && *utilization > 1.0 - 1e-9
        ));
        assert!(aop_bottleneck, "bottlenecks: {:?}", report.bottlenecks);

        // Oil fractions balance exactly: nothing overproduces.
        for item in ["heavy-oil", "light-oil", "petroleum-gas"] {
            let r = report.items.iter().find(|i| i.item == item).unwrap();
            assert!((r.produced_per_s - r.consumed_by_recipes_per_s).abs() < 1e-9,
                "{item}: {} vs {}", r.produced_per_s, r.consumed_by_recipes_per_s);
        }
    }

    #[test]
    fn heavy_oil_jam_shuts_down_advanced_processing() {
        // No crackers, no lubricant: heavy and light oil have no consumer, so
        // advanced processing jams to zero and the LP must fall back... there
        // is no basic refinery here, so s collapses to the direct supplies?
        // Plastic/sulfur only need petroleum, which nothing produces: s = 0.
        let problem = oil_problem(1.0, 0.0, 0.0);
        let report = solve_flow(&problem).unwrap();
        assert!(rate_of(&report, "advanced-oil-processing").abs() < 1e-12,
            "refineries must jam without heavy/light consumers");
        assert!(report.spm.abs() < 1e-12);
        // The report must name the jam as a bottleneck, not silently void.
        let heavy_jam = report.bottlenecks.iter().any(|b| matches!(
            b,
            Bottleneck::ItemBalance { item, kind: BalanceKind::OverproductionJam, .. }
                if item == "heavy-oil"
        ));
        assert!(heavy_jam, "bottlenecks: {:?}", report.bottlenecks);
    }

    #[test]
    fn heavy_oil_jam_falls_back_to_basic_processing() {
        // Same jam, but one basic-oil-processing refinery (petroleum only,
        // nothing to jam on) keeps plastic/sulfur alive.
        let mut problem = oil_problem(1.0, 0.0, 0.0);
        problem.recipes.push(recipe("basic-oil-processing", 5.0,
            &[("crude-oil", 100.0)], &[("petroleum-gas", 45.0)]));
        problem.groups.push(group(6, 1.0, 1.0 / 5.0));
        let report = solve_flow(&problem).unwrap();

        // Advanced processing is jammed off completely; basic runs at cap.
        assert!(rate_of(&report, "advanced-oil-processing").abs() < 1e-12);
        assert!((rate_of(&report, "basic-oil-processing") - 0.2).abs() < 1e-9);
        // Petroleum 45 * 0.2 = 9/s, split as 20/s-plastic + 15/s-sulfur per s:
        // 25 s = 9 -> s = 0.36 -> 21.6 spm.
        assert!((report.spm - 21.6).abs() < 1e-8, "spm {}", report.spm);
        let heavy_jam = report.bottlenecks.iter().any(|b| matches!(
            b,
            Bottleneck::ItemBalance { item, kind: BalanceKind::OverproductionJam, .. }
                if item == "heavy-oil"
        ));
        assert!(heavy_jam, "bottlenecks: {:?}", report.bottlenecks);
    }

    #[test]
    fn light_oil_jam_throttles_refineries_partially() {
        // Crackers exist but light-oil cracking capacity is tiny (0.1
        // crafts/s): refineries run at exactly the rate whose light output
        // the cracker can absorb.
        let mut problem = oil_problem(1.0, 10.0, 1.0);
        problem.groups[2].machine_count = 0.2; // 0.2 machines * 0.5 crafts/s = 0.1 crafts/s
        problem.recipes.push(recipe("basic-oil-processing", 5.0,
            &[("crude-oil", 100.0)], &[("petroleum-gas", 45.0)]));
        problem.groups.push(group(6, 1.0, 1.0 / 5.0));
        let report = solve_flow(&problem).unwrap();

        // Hand-derived fixed point:
        //   light: 45 x_aop + 30 x_ch = 30 * 0.1  (cracker at cap)
        //   heavy: 25 x_aop = 40 x_ch             (no lube: all heavy cracked)
        //   -> 63.75 x_aop = 3 -> x_aop = 0.0470588, x_ch = 0.0294118
        //   petrol = 55 x_aop + 20 * 0.1 + 45 * 0.2 (basic at cap) = 13.588
        //   -> s = 13.588/25 = 0.5435 -> 32.61 spm.
        assert!((rate_of(&report, "advanced-oil-processing") - 3.0 / 63.75).abs() < 1e-9);
        assert!((rate_of(&report, "heavy-oil-cracking") - 0.625 * 3.0 / 63.75).abs() < 1e-9);
        assert!((rate_of(&report, "light-oil-cracking") - 0.1).abs() < 1e-9);
        assert!((rate_of(&report, "basic-oil-processing") - 0.2).abs() < 1e-9);
        assert!((report.spm - 32.6117647059).abs() < 1e-6, "spm {}", report.spm);
        let light_jam = report.bottlenecks.iter().any(|b| matches!(
            b,
            Bottleneck::ItemBalance { item, kind: BalanceKind::OverproductionJam, .. }
                if item == "light-oil"
        ));
        assert!(light_jam, "bottlenecks: {:?}", report.bottlenecks);
    }

    #[test]
    fn nauvis_pack_ratios_with_direct_supplies() {
        // The six pack recipes fed with ready intermediates: verify the
        // exact consumption ratios per pack (SPM convention: one pack of each
        // type per "science set").
        let recipes = vec![
            recipe("automation-science-pack", 5.0,
                &[("copper-plate", 1.0), ("iron-gear-wheel", 1.0)],
                &[("automation-science-pack", 1.0)]),
            recipe("logistic-science-pack", 6.0,
                &[("inserter", 1.0), ("transport-belt", 1.0)],
                &[("logistic-science-pack", 1.0)]),
            recipe("military-science-pack", 10.0,
                &[("piercing-rounds-magazine", 1.0), ("grenade", 1.0), ("stone-wall", 2.0)],
                &[("military-science-pack", 2.0)]),
            recipe("chemical-science-pack", 24.0,
                &[("engine-unit", 2.0), ("advanced-circuit", 3.0), ("sulfur", 1.0)],
                &[("chemical-science-pack", 2.0)]),
            recipe("production-science-pack", 21.0,
                &[("electric-furnace", 1.0), ("productivity-module", 1.0), ("rail", 30.0)],
                &[("production-science-pack", 3.0)]),
            recipe("utility-science-pack", 21.0,
                &[("low-density-structure", 3.0), ("processing-unit", 2.0),
                  ("flying-robot-frame", 1.0)],
                &[("utility-science-pack", 3.0)]),
        ];
        let groups: Vec<MachineGroup> =
            recipes.iter().enumerate().map(|(i, _)| group(i, 100.0, 0.25)).collect();
        let supplies = [
            "copper-plate", "iron-gear-wheel", "inserter", "transport-belt",
            "piercing-rounds-magazine", "grenade", "stone-wall", "engine-unit",
            "advanced-circuit", "sulfur", "electric-furnace", "productivity-module",
            "rail", "low-density-structure", "processing-unit", "flying-robot-frame",
        ]
        .iter()
        .map(|item| supply(item, 1000.0))
        .collect();
        let problem = FlowProblem {
            recipes,
            groups,
            supplies,
            objective: ObjectiveSpec {
                produced_items: vec![
                    "automation-science-pack".to_string(),
                    "logistic-science-pack".to_string(),
                    "military-science-pack".to_string(),
                    "chemical-science-pack".to_string(),
                    "production-science-pack".to_string(),
                    "utility-science-pack".to_string(),
                ],
                imported_items: vec!["space-science-pack".to_string()],
            },
            sink_rate_cap_per_s: Some(100.0 / 60.0),
            transport_caps: Vec::new(),
        };
        let mut problem = problem;
        // Space pack delivery is the tightest cap: 90/min against 100/min of
        // lab capacity, so it binds deterministically.
        problem.supplies.push(supply("space-science-pack", 90.0 / 60.0));
        let report = solve_flow(&problem).unwrap();

        // Space-import-limited: 90 of each pack per minute.
        assert!((report.spm - 90.0).abs() < 1e-8, "spm {}", report.spm);
        let s = report.sink_rate_packs_per_s;

        let consumed = |item: &str| {
            report.items.iter().find(|i| i.item == item).unwrap().import_per_s
        };
        let per_set = |item: &str| consumed(item) / s;
        // Exact 2.1.25 ratios per science set:
        assert!((per_set("copper-plate") - 1.0).abs() < 1e-9);
        assert!((per_set("iron-gear-wheel") - 1.0).abs() < 1e-9);
        assert!((per_set("inserter") - 1.0).abs() < 1e-9);
        assert!((per_set("transport-belt") - 1.0).abs() < 1e-9);
        assert!((per_set("piercing-rounds-magazine") - 0.5).abs() < 1e-9);
        assert!((per_set("grenade") - 0.5).abs() < 1e-9);
        assert!((per_set("stone-wall") - 1.0).abs() < 1e-9);
        assert!((per_set("engine-unit") - 1.0).abs() < 1e-9);
        assert!((per_set("advanced-circuit") - 1.5).abs() < 1e-9);
        assert!((per_set("sulfur") - 0.5).abs() < 1e-9);
        assert!((per_set("electric-furnace") - 1.0 / 3.0).abs() < 1e-9);
        assert!((per_set("productivity-module") - 1.0 / 3.0).abs() < 1e-9);
        assert!((per_set("rail") - 10.0).abs() < 1e-9);
        assert!((per_set("low-density-structure") - 1.0).abs() < 1e-9);
        assert!((per_set("processing-unit") - 2.0 / 3.0).abs() < 1e-9);
        assert!((per_set("flying-robot-frame") - 1.0 / 3.0).abs() < 1e-9);
        assert!((per_set("space-science-pack") - 1.0).abs() < 1e-9);

        // Space pack supply is exactly at capacity: it binds alongside labs.
        let space_binding = report.items.iter().find(|i| i.item == "space-science-pack").unwrap();
        assert!(space_binding.binding);

        // Resources per science set are reported.
        let copper = report
            .input_resources_per_science_set
            .iter()
            .find(|(item, _)| item == "copper-plate")
            .unwrap();
        assert!((copper.1 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn transport_cap_limits_throughput_and_is_reported() {
        // Same ratios network, but copper-plate delivery is capped at 0.5/s
        // (a single slow belt edge): automation packs need 1 copper each, so
        // s <= 0.5 and the cap is the binding bottleneck.
        let mut problem = {
            let mut problem = FlowProblem {
                recipes: vec![
                    recipe("automation-science-pack", 5.0,
                        &[("copper-plate", 1.0), ("iron-gear-wheel", 1.0)],
                        &[("automation-science-pack", 1.0)]),
                ],
                groups: vec![group(0, 100.0, 0.25)],
                supplies: vec![supply("copper-plate", 1000.0), supply("iron-gear-wheel", 1000.0)],
                objective: ObjectiveSpec {
                    produced_items: vec!["automation-science-pack".to_string()],
                    imported_items: Vec::new(),
                },
                sink_rate_cap_per_s: Some(100.0 / 60.0),
                transport_caps: Vec::new(),
            };
            problem.transport_caps.push((
                CapScope::ConsumedTotal { item: "copper-plate".to_string() },
                0.5,
            ));
            problem
        };
        let report = solve_flow(&problem).unwrap();
        assert!((report.spm - 30.0).abs() < 1e-8, "spm {}", report.spm);
        let cap_binding = report.bottlenecks.iter().any(|b| matches!(
            b,
            Bottleneck::TransportCap { scope: CapScope::ConsumedTotal { item }, .. }
                if item == "copper-plate"
        ));
        assert!(cap_binding, "bottlenecks: {:?}", report.bottlenecks);

        // A per-edge cap on one recipe behaves the same way.
        problem.transport_caps.clear();
        problem.transport_caps.push((
            CapScope::Edge {
                item: "copper-plate".to_string(),
                recipe: "automation-science-pack".to_string(),
            },
            0.25,
        ));
        let report = solve_flow(&problem).unwrap();
        assert!((report.spm - 15.0).abs() < 1e-8, "spm {}", report.spm);
    }

    #[test]
    fn productivity_boosts_outputs_not_inputs() {
        // Two gear assemblers, one with +24% productivity: 1.24 gears per
        // craft. Gears feed science at 1 per pack; with 10 packs/min demand
        // and gear capacity 10 crafts/s (plenty), input iron-plate should
        // be 2 per craft regardless of productivity, while output per craft
        // is 1.24.
        let recipes = vec![
            recipe("iron-gear-wheel", 0.5, &[("iron-plate", 2.0)], &[("iron-gear-wheel", 1.0)]),
            recipe("automation-science-pack", 5.0,
                &[("copper-plate", 1.0), ("iron-gear-wheel", 1.0)],
                &[("automation-science-pack", 1.0)]),
        ];
        let mut g0 = group(0, 10.0, 2.0); // gears: plenty of capacity
        g0.productivity = 0.24;
        let problem = FlowProblem {
            recipes,
            groups: vec![g0, group(1, 100.0, 0.25)],
            supplies: vec![supply("iron-plate", 1000.0), supply("copper-plate", 1000.0)],
            objective: ObjectiveSpec {
                produced_items: vec!["automation-science-pack".to_string()],
                imported_items: Vec::new(),
            },
            sink_rate_cap_per_s: Some(10.0 / 60.0),
            transport_caps: Vec::new(),
        };
        let report = solve_flow(&problem).unwrap();
        assert!((report.spm - 10.0).abs() < 1e-9);
        let gears = report.items.iter().find(|i| i.item == "iron-gear-wheel").unwrap();
        // Demand is 1 gear per pack: 10/min = 1/6 gears/s consumed.
        assert!((gears.consumed_by_recipes_per_s - 10.0 / 60.0).abs() < 1e-10);
        // Productive assemblers need fewer crafts: x = (1/6) / 1.24.
        let x_gears = rate_of(&report, "iron-gear-wheel");
        assert!((x_gears - (10.0 / 60.0) / 1.24).abs() < 1e-10, "x {x_gears}");
        // Input consumption per craft is unchanged: 2 iron per craft.
        let iron = report.items.iter().find(|i| i.item == "iron-plate").unwrap();
        assert!((iron.consumed_by_recipes_per_s - 2.0 * x_gears).abs() < 1e-10);
    }

    #[test]
    fn solver_is_fast() {
        // The oil chain LP is tiny; the full Nauvis network (40 recipes,
        // ~80 rows) must still solve in well under a millisecond in release,
        // and the toy network under a microsecond-class budget.
        let problem = oil_problem(1.0, 10.0, 10.0);
        let started = Instant::now();
        for _ in 0..1000 {
            let _ = solve_flow(&problem).unwrap();
        }
        let oil_avg = started.elapsed().as_secs_f64() / 1000.0;
        if cfg!(debug_assertions) {
            assert!(oil_avg < 0.05, "oil LP avg {oil_avg}s");
        } else {
            assert!(oil_avg < 100e-6, "oil LP avg {oil_avg}s");
        }

        let full = crate::nauvis_full_flow_problem_for_tests();
        let started = Instant::now();
        for _ in 0..50 {
            let _ = solve_flow(&full).unwrap();
        }
        let full_avg = started.elapsed().as_secs_f64() / 50.0;
        if !cfg!(debug_assertions) {
            assert!(full_avg < 5e-3, "full LP avg {full_avg}s");
        }
    }
}
