//! Shared-base proposal evaluator.
//!
//! The phase-0 [`crate::MetalEvaluator`] scores free-form layouts, which makes
//! every dispatch pay for the whole geometry (collisions, power coverage,
//! occupancy, ...). Optimization proposes hundreds of thousands of *tiny*
//! mutations of one fixed factory instead: swap two machines' recipes, add a
//! beacon module, retune one machine's modules. Everything except the mutation
//! is constant, so this module uploads the factory once ([`CompiledGpuBase`])
//! and each proposal is a 16-byte record ([`Proposal`]) scored by a 32-byte
//! result ([`ProposalScore`]).
//!
//! ## Base state (uploaded once)
//!
//! * [`BaseHeader`] - stamp dimensions, counts, fixed power and the nine oil
//!   chain recipe slots.
//! * [`BaseRecipe`] - per-recipe capacity, per-SPM demand, productivity
//!   multiplier, active power.
//! * [`BaseMachine`] - per-machine recipe, speed / power / productivity
//!   (fixed point), beacon aggregates and the *cached* speed and power at the
//!   base's beacon configuration.
//! * CSR beacon -> machine adjacency (`beacon_offsets`, `beacon_machines`),
//!   each slice sorted by machine recipe so a proposal can walk one beacon's
//!   machines in recipe runs.
//! * [`BeaconLookup`] - the exact `1/sqrt(n)` diminishing-returns table.
//!
//! ## Scoring model
//!
//! Machine `m` in a beacon field of `n` beacons:
//!
//! ```text
//! factor      = 1.5 * lookup[n]                       (0 when n == 0)
//! speed       = base_speed * (1 + own_speed + factor * beacon_speed_sum)
//! output      = speed * (1 + own_prod)                (crafts/s of output)
//! power       = base_power * max(0.2, 1 + own_power + factor * beacon_power_sum)
//!               + drain
//! ```
//!
//! Recipe capacity is the sum of `output` over its machines, and a recipe
//! limits SPM at `capacity * prod_multiplier / demand_per_spm`. The oil chain
//! adds the byproduct balances described in [`CompiledGpuBase::oil_limits`]:
//! heavy and light oil must be fully absorbed (no voiding) and petroleum must
//! cover the rest of the factory, all in closed form.
//!
//! A proposal only perturbs one or two recipes (recipe swaps / module swaps)
//! or one beacon's machine slice, so the evaluator applies exact deltas to the
//! base instead of rescanning the factory.

use bytemuck::{Pod, Zeroable};

use crate::{Error, Result};

/// Recipe slots the base layout can address.
pub const MAX_RECIPES: usize = 64;
/// Machine slots the base layout can address.
pub const MAX_MACHINES: usize = 1024;
/// Beacon slots the base layout can address.
pub const MAX_BEACONS: usize = 1024;
/// Beacon -> machine links the base layout can address.
pub const MAX_LINKS: usize = 32_768;

// The proposal evaluator must hold any stamp the batch evaluator can score.
const _: () = assert!(MAX_MACHINES >= crate::types::MAX_MACHINES && MAX_BEACONS >= crate::types::MAX_BEACONS);
const _: () = assert!(MAX_LINKS >= 32_768 && MAX_RECIPES >= 64);
/// Entries in the exact `1/sqrt(n)` beacon table (Factorio 2.1.25 behavior).
pub const BEACON_LOOKUP_ENTRIES: usize = 100;
/// Fixed-point denominator for every speed / power bonus that is summed.
pub const FIXED_SCALE: i32 = 10_000;
/// `1 / FIXED_SCALE` as the f32 both sides multiply by.
pub const INV_FIXED_SCALE: f32 = 1.0 / FIXED_SCALE as f32;
/// Beacon `distribution_effectivity` in Factorio 2.x.
pub const BEACON_EFFECTIVITY: f32 = 1.5;
/// Floor of the power consumption multiplier.
pub const MIN_POWER_FACTOR: f32 = 0.2;
/// Sentinel for "no recipe" (also used for absent oil chain slots).
pub const NO_RECIPE: u32 = u32::MAX;

/// Proposal kind: recompute the base unchanged.
pub const KIND_CACHED_EVAL: u32 = 0;
/// Proposal kind: swap the recipes of machines `a` and `b`.
pub const KIND_SWAP_RECIPES: u32 = 1;
/// Proposal kind: add/remove `delta` beacon modules on beacon `a`.
pub const KIND_BEACON_DELTA: u32 = 2;
/// Proposal kind: replace machine `a`'s own module bonuses.
pub const KIND_MACHINE_MODULE_SWAP: u32 = 3;

/// Oil chain slot: advanced oil processing.
pub const OIL_ADVANCED: usize = 0;
/// Oil chain slot: basic oil processing.
pub const OIL_BASIC: usize = 1;
/// Oil chain slot: heavy oil cracking.
pub const OIL_HEAVY_CRACKING: usize = 2;
/// Oil chain slot: light oil cracking.
pub const OIL_LIGHT_CRACKING: usize = 3;
/// Oil chain slot: solid fuel from heavy oil.
pub const OIL_SOLID_HEAVY: usize = 4;
/// Oil chain slot: solid fuel from light oil.
pub const OIL_SOLID_LIGHT: usize = 5;
/// Oil chain slot: solid fuel from petroleum gas.
pub const OIL_SOLID_PETROLEUM: usize = 6;
/// Oil chain slot: lubricant.
pub const OIL_LUBRICANT: usize = 7;
/// Oil chain slot: science labs (the sink).
pub const OIL_LAB: usize = 8;
/// Number of oil chain slots.
pub const OIL_SLOTS: usize = 9;

/// Advanced oil processing: heavy oil per craft.
pub const ADV_HEAVY: f32 = 25.0;
/// Advanced oil processing: light oil per craft.
pub const ADV_LIGHT: f32 = 45.0;
/// Advanced oil processing: petroleum gas per craft.
pub const ADV_PETROLEUM: f32 = 55.0;
/// Basic oil processing: heavy oil per craft (2.1 produces petroleum only).
pub const BASIC_HEAVY: f32 = 0.0;
/// Basic oil processing: light oil per craft.
pub const BASIC_LIGHT: f32 = 0.0;
/// Basic oil processing: petroleum gas per craft.
pub const BASIC_PETROLEUM: f32 = 45.0;
/// Heavy oil cracking: heavy oil consumed per craft.
pub const HEAVY_CRACK_IN: f32 = 40.0;
/// Heavy oil cracking: light oil produced per craft.
pub const HEAVY_CRACK_OUT: f32 = 30.0;
/// Light oil cracking: light oil consumed per craft.
pub const LIGHT_CRACK_IN: f32 = 30.0;
/// Light oil cracking: petroleum gas produced per craft.
pub const LIGHT_CRACK_OUT: f32 = 20.0;
/// Solid fuel from heavy oil: heavy oil consumed per craft.
pub const SOLID_HEAVY_IN: f32 = 20.0;
/// Solid fuel from light oil: light oil consumed per craft.
pub const SOLID_LIGHT_IN: f32 = 10.0;
/// Solid fuel from petroleum: petroleum gas consumed per craft.
pub const SOLID_PETROLEUM_IN: f32 = 20.0;
/// Lubricant: heavy oil consumed per craft.
pub const LUBRICANT_IN: f32 = 10.0;

/// Score flag: an oil byproduct balance is the bottleneck.
pub const FLAG_OIL_LIMITED: u32 = 1 << 0;
/// Score flag: a touched machine's consumption multiplier hit the 20% floor.
pub const FLAG_POWER_FLOOR: u32 = 1 << 1;
/// Score flag: no recipe demands anything, so SPM is zero by definition.
pub const FLAG_NO_DEMAND: u32 = 1 << 2;
/// Score flag: the oil chain jams (a balance limit is exactly zero).
pub const FLAG_OIL_JAM: u32 = 1 << 3;

// ---------------------------------------------------------------------------
// Packed structs (shared verbatim with shaders/eval_proposals.metal)
// ---------------------------------------------------------------------------

/// Constant factory description, uploaded once.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct BaseHeader {
    pub width: u32,
    pub height: u32,
    pub area_tiles: u32,
    pub num_recipes: u32,
    pub num_machines: u32,
    pub num_beacons: u32,
    pub num_links: u32,
    pub pad0: u32,
    /// Power of everything that is not a machine (belts, inserters, ...).
    pub base_fixed_power_kw: f32,
    /// Power of the robot fleet.
    pub base_robot_power_kw: f32,
    /// Fixed + robot + every machine's cached active power.
    pub base_total_power_kw: f32,
    /// Base update cost in milliseconds (the `spm_per_ms` denominator).
    pub base_ups_cost: f32,
    /// Petroleum gas the non-oil factory needs per SPM.
    pub petrol_demand_per_spm: f32,
    pub pad1: f32,
    /// Recipe indices of the oil chain, `NO_RECIPE` when the base has none.
    pub oil_recipe_indices: [u32; OIL_SLOTS],
    pub pad2: u32,
}

impl Default for BaseHeader {
    fn default() -> Self {
        Self {
            width: 100,
            height: 100,
            area_tiles: 10_000,
            num_recipes: 0,
            num_machines: 0,
            num_beacons: 0,
            num_links: 0,
            pad0: 0,
            base_fixed_power_kw: 0.0,
            base_robot_power_kw: 0.0,
            base_total_power_kw: 0.0,
            base_ups_cost: 1.0,
            petrol_demand_per_spm: 0.0,
            pad1: 0.0,
            oil_recipe_indices: [NO_RECIPE; OIL_SLOTS],
            pad2: 0,
        }
    }
}

/// One recipe's constant coefficients.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct BaseRecipe {
    /// Total output crafts/s of every machine assigned to this recipe.
    /// Filled in by [`BaseBuilder::build`] from the machine list.
    pub base_cap: f32,
    /// Output crafts/s needed per SPM; `0` means the recipe never limits SPM.
    pub demand_per_spm: f32,
    /// Recipe-level productivity multiplier applied to capacity.
    pub prod_multiplier: f32,
    /// Active power per craft/s of capacity.
    pub base_active_power_kw: f32,
}

impl BaseRecipe {
    /// A recipe that demands `demand_per_spm` output crafts/s per SPM.
    pub const fn new(demand_per_spm: f32, prod_multiplier: f32, base_active_power_kw: f32) -> Self {
        Self { base_cap: 0.0, demand_per_spm, prod_multiplier, base_active_power_kw }
    }
}

/// One machine's constant state plus its cached beacon-adjusted values.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct BaseMachine {
    pub recipe_id: u32,
    /// Crafting speed before modules / beacons, fixed point.
    pub base_speed_fixed: i32,
    /// Active power at 100% consumption, kW.
    pub base_power_kw: f32,
    /// Always-on drain, kW.
    pub drain_kw: f32,
    /// Own productivity bonus, fixed point.
    pub own_prod_fixed: i32,
    /// Own speed bonus, fixed point.
    pub own_speed_fixed: i32,
    /// Own consumption bonus, fixed point.
    pub own_power_fixed: i32,
    /// Beacons affecting this machine.
    pub beacon_count: u32,
    /// Summed speed bonus of those beacons, fixed point.
    pub beacon_speed_sum_fixed: i32,
    /// Summed consumption bonus of those beacons, fixed point.
    pub beacon_power_sum_fixed: i32,
    /// Cached output crafts/s (speed including productivity).
    pub cur_eff_speed: f32,
    /// Cached active power draw, kW.
    pub cur_active_power_kw: f32,
    pub x: u16,
    pub y: u16,
    pub pad0: u32,
}

/// Exact `1/sqrt(n)` diminishing-returns table for beacon stacking.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BeaconLookup {
    /// `inv_sqrt[n - 1] = 1/sqrt(n)`, clamped at [`BEACON_LOOKUP_ENTRIES`].
    pub inv_sqrt: [f32; BEACON_LOOKUP_ENTRIES],
}

// A single `[f32; 100]`: no padding, every bit pattern valid, so the manual
// impls are sound even though bytemuck does not implement arrays of 100.
unsafe impl Zeroable for BeaconLookup {}
unsafe impl Pod for BeaconLookup {}

impl Default for BeaconLookup {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for BeaconLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BeaconLookup").field("inv_sqrt[0]", &self.inv_sqrt[0]).finish()
    }
}

impl BeaconLookup {
    /// Builds the table.
    pub fn new() -> Self {
        let mut inv_sqrt = [0.0f32; BEACON_LOOKUP_ENTRIES];
        for n in 1..=BEACON_LOOKUP_ENTRIES {
            inv_sqrt[n - 1] = 1.0 / (n as f32).sqrt();
        }
        Self { inv_sqrt }
    }

    /// `1/sqrt(n)` for `n >= 1`, clamped to the table length.
    pub fn inv_sqrt_of(&self, n: u32) -> f32 {
        if n == 0 {
            return 0.0;
        }
        self.inv_sqrt[((n - 1) as usize).min(BEACON_LOOKUP_ENTRIES - 1)]
    }

    /// `effectivity * 1/sqrt(n)`, or `0` without beacons.
    pub fn factor(&self, n: u32) -> f32 {
        if n == 0 {
            0.0
        } else {
            BEACON_EFFECTIVITY * self.inv_sqrt_of(n)
        }
    }
}

/// A single 16-byte mutation of the base.
///
/// The four words are interpreted per [`kind`](Self::kind):
///
/// | kind | a | b | param |
/// |------|---|---|-------|
/// | [`KIND_CACHED_EVAL`] | - | - | - |
/// | [`KIND_SWAP_RECIPES`] | machine | machine | - |
/// | [`KIND_BEACON_DELTA`] | beacon | `delta_count: i32` | `(delta_speed: i16, delta_power: i16)` |
/// | [`KIND_MACHINE_MODULE_SWAP`] | machine | `(new_speed: i16, new_prod: i16)` | `new_power: i32` |
///
/// Fixed-point fields use [`FIXED_SCALE`], so packed `i16` bonuses cover
/// `[-3.2768, 3.2767]` - ample for module effects.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct Proposal {
    pub kind: u32,
    pub a: u32,
    pub b: u32,
    pub param: u32,
}

/// Packs two fixed-point bonuses into one word (low half first).
pub const fn pack_i16_pair(lo: i16, hi: i16) -> u32 {
    (lo as u16 as u32) | ((hi as u16 as u32) << 16)
}

/// Low packed half, sign extended.
pub const fn unpack_i16_lo(word: u32) -> i32 {
    (word as u16 as i16) as i32
}

/// High packed half, sign extended.
pub const fn unpack_i16_hi(word: u32) -> i32 {
    ((word >> 16) as u16 as i16) as i32
}

impl Proposal {
    /// Recompute the base unchanged.
    pub const fn cached_eval() -> Self {
        Self { kind: KIND_CACHED_EVAL, a: 0, b: 0, param: 0 }
    }

    /// Swap the recipes assigned to machines `a` and `b`.
    pub const fn swap_machine_recipes(a: u32, b: u32) -> Self {
        Self { kind: KIND_SWAP_RECIPES, a, b, param: 0 }
    }

    /// Add (or remove, with a negative count) beacon modules on one beacon.
    pub const fn beacon_delta(beacon: u32, delta_count: i32, delta_speed: i32, delta_power: i32) -> Self {
        debug_assert!(delta_speed >= i16::MIN as i32 && delta_speed <= i16::MAX as i32);
        debug_assert!(delta_power >= i16::MIN as i32 && delta_power <= i16::MAX as i32);
        Self {
            kind: KIND_BEACON_DELTA,
            a: beacon,
            b: delta_count as u32,
            param: pack_i16_pair(delta_speed as i16, delta_power as i16),
        }
    }

    /// Replace machine `a`'s own module bonuses (fixed point).
    pub const fn machine_module_swap(
        machine: u32,
        new_speed: i32,
        new_power: i32,
        new_prod: i32,
    ) -> Self {
        debug_assert!(new_speed >= i16::MIN as i32 && new_speed <= i16::MAX as i32);
        debug_assert!(new_prod >= i16::MIN as i32 && new_prod <= i16::MAX as i32);
        Self {
            kind: KIND_MACHINE_MODULE_SWAP,
            a: machine,
            b: pack_i16_pair(new_speed as i16, new_prod as i16),
            param: new_power as u32,
        }
    }
}

/// A 32-byte evaluation result.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct ProposalScore {
    /// Sustainable science packs per minute.
    pub spm: f32,
    /// Total factory power in gigawatts.
    pub power_gw: f32,
    /// SPM per 1000 stamp tiles.
    pub spm_per_1000_tiles: f32,
    /// SPM per gigawatt.
    pub spm_per_gw: f32,
    /// SPM per millisecond of update cost.
    pub spm_per_ms: f32,
    /// Recipe that limits SPM, `NO_RECIPE` when nothing does.
    pub bottleneck_recipe_id: u32,
    /// [`FLAG_OIL_LIMITED`] and friends.
    pub flags: u32,
    pub pad0: u32,
}

// Compile-time layout guarantees: `Pod` requires no padding, and the Metal
// side mirrors these declarations field for field.
const _: () = assert!(std::mem::size_of::<BaseHeader>() == 96);
const _: () = assert!(std::mem::size_of::<BaseRecipe>() == 16);
const _: () = assert!(std::mem::size_of::<BaseMachine>() == 56);
const _: () = assert!(std::mem::size_of::<Proposal>() == 16);
const _: () = assert!(std::mem::size_of::<ProposalScore>() == 32);
const _: () = assert!(std::mem::size_of::<BeaconLookup>() == 4 * BEACON_LOOKUP_ENTRIES);
// The oil balances factor a shared multiplier out of the two capacities they
// subtract, which is only the same equation while these pairs are equal.
const _: () = assert!(LIGHT_CRACK_IN == HEAVY_CRACK_OUT);
const _: () = assert!(LIGHT_CRACK_OUT == SOLID_PETROLEUM_IN);

// ---------------------------------------------------------------------------
// Base construction
// ---------------------------------------------------------------------------

/// One machine as the caller describes it; beacon aggregates are derived.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BaseMachineSpec {
    pub recipe_id: u32,
    /// Crafting speed before modules / beacons, fixed point.
    pub base_speed: i32,
    pub base_power_kw: f32,
    pub drain_kw: f32,
    pub own_prod: i32,
    pub own_speed: i32,
    pub own_power: i32,
    pub x: u16,
    pub y: u16,
}

impl BaseMachineSpec {
    /// A machine with no own modules.
    pub const fn new(recipe_id: u32, base_speed: i32, base_power_kw: f32, x: u16, y: u16) -> Self {
        Self {
            recipe_id,
            base_speed,
            base_power_kw,
            drain_kw: 0.0,
            own_prod: 0,
            own_speed: 0,
            own_power: 0,
            x,
            y,
        }
    }

    /// Sets the always-on drain.
    pub const fn with_drain(mut self, drain_kw: f32) -> Self {
        self.drain_kw = drain_kw;
        self
    }

    /// Sets the machine's own module bonuses (fixed point).
    pub const fn with_modules(mut self, speed: i32, power: i32, prod: i32) -> Self {
        self.own_speed = speed;
        self.own_power = power;
        self.own_prod = prod;
        self
    }
}

/// One beacon: the module bonuses it projects and the machines it covers.
#[derive(Clone, Debug, PartialEq)]
pub struct BaseBeaconSpec {
    /// Speed bonus projected onto every covered machine, fixed point.
    pub speed: i32,
    /// Consumption bonus projected onto every covered machine, fixed point.
    pub power: i32,
    /// Machines whose beacon supply box touches this beacon.
    pub machines: Vec<u32>,
}

impl BaseBeaconSpec {
    /// A beacon covering `machines` with the given fixed-point bonuses.
    pub fn new(speed: i32, power: i32, machines: Vec<u32>) -> Self {
        Self { speed, power, machines }
    }
}

/// Incremental builder for [`CompiledGpuBase`].
#[derive(Clone, Debug)]
pub struct BaseBuilder {
    width: u32,
    height: u32,
    recipes: Vec<BaseRecipe>,
    machines: Vec<BaseMachineSpec>,
    beacons: Vec<BaseBeaconSpec>,
    base_fixed_power_kw: f32,
    base_robot_power_kw: f32,
    base_ups_cost: f32,
    petrol_demand_per_spm: f32,
    oil_recipe_indices: [u32; OIL_SLOTS],
}

impl BaseBuilder {
    /// Empty base over a `width x height` stamp.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            recipes: Vec::new(),
            machines: Vec::new(),
            beacons: Vec::new(),
            base_fixed_power_kw: 0.0,
            base_robot_power_kw: 0.0,
            base_ups_cost: 1.0,
            petrol_demand_per_spm: 0.0,
            oil_recipe_indices: [NO_RECIPE; OIL_SLOTS],
        }
    }

    /// Appends a recipe and returns its index.
    pub fn push_recipe(&mut self, recipe: BaseRecipe) -> u32 {
        let id = self.recipes.len() as u32;
        self.recipes.push(recipe);
        id
    }

    /// Appends a machine.
    pub fn push_machine(&mut self, machine: BaseMachineSpec) -> &mut Self {
        self.machines.push(machine);
        self
    }

    /// Appends a beacon.
    pub fn push_beacon(&mut self, beacon: BaseBeaconSpec) -> &mut Self {
        self.beacons.push(beacon);
        self
    }

    /// Power drawn by non-machine entities.
    pub fn fixed_power_kw(mut self, kw: f32) -> Self {
        self.base_fixed_power_kw = kw;
        self
    }

    /// Power drawn by the robot fleet.
    pub fn robot_power_kw(mut self, kw: f32) -> Self {
        self.base_robot_power_kw = kw;
        self
    }

    /// Update cost of the base in milliseconds.
    pub fn ups_cost_ms(mut self, ms: f32) -> Self {
        self.base_ups_cost = ms;
        self
    }

    /// Petroleum gas the non-oil factory consumes per SPM.
    pub fn petrol_demand_per_spm(mut self, amount: f32) -> Self {
        self.petrol_demand_per_spm = amount;
        self
    }

    /// Registers `recipe` in oil chain slot `slot`.
    pub fn oil_recipe(mut self, slot: usize, recipe: u32) -> Self {
        self.oil_recipe_indices[slot] = recipe;
        self
    }

    /// Computes capacities, beacon aggregates and the cached score.
    pub fn build(self) -> Result<CompiledGpuBase> {
        // Validate the caller's counts before any of the work below.
        for (what, got, max) in [
            ("recipes", self.recipes.len(), MAX_RECIPES),
            ("machines", self.machines.len(), MAX_MACHINES),
            ("beacons", self.beacons.len(), MAX_BEACONS),
        ] {
            if got > max {
                return Err(Error::Capacity { what, got, max });
            }
        }

        let mut base = CompiledGpuBase {
            header: BaseHeader {
                width: self.width,
                height: self.height,
                area_tiles: self.width * self.height,
                num_recipes: self.recipes.len() as u32,
                num_machines: self.machines.len() as u32,
                num_beacons: self.beacons.len() as u32,
                num_links: 0,
                base_fixed_power_kw: self.base_fixed_power_kw,
                base_robot_power_kw: self.base_robot_power_kw,
                base_total_power_kw: 0.0,
                base_ups_cost: self.base_ups_cost,
                petrol_demand_per_spm: self.petrol_demand_per_spm,
                oil_recipe_indices: self.oil_recipe_indices,
                ..BaseHeader::default()
            },
            recipes: self.recipes,
            machines: Vec::with_capacity(self.machines.len()),
            beacon_offsets: Vec::with_capacity(self.beacons.len() + 1),
            beacon_machines: Vec::new(),
            beacon_lookup: BeaconLookup::new(),
            scale: Vec::new(),
            base_ratio: Vec::new(),
            order: Vec::new(),
            base_total_power_kw: 0.0,
            cached_score: ProposalScore::default(),
        };

        // Beacon CSR: offsets, then each slice sorted by the machine's recipe so
        // a proposal can walk one beacon's machines in recipe runs.
        base.beacon_offsets.push(0);
        for beacon in &self.beacons {
            for &machine in &beacon.machines {
                if machine as usize >= self.machines.len() {
                    return Err(Error::Capacity {
                        what: "beacon link machine",
                        got: machine as usize,
                        max: self.machines.len(),
                    });
                }
                base.beacon_machines.push(machine);
            }
            base.beacon_offsets.push(base.beacon_machines.len() as u32);
        }
        for beacon in 0..self.beacons.len() {
            let start = base.beacon_offsets[beacon] as usize;
            let end = base.beacon_offsets[beacon + 1] as usize;
            base.beacon_machines[start..end]
                .sort_by_key(|&machine| (self.machines[machine as usize].recipe_id, machine));
        }
        base.header.num_links = base.beacon_machines.len() as u32;
        base.validate_counts()?;

        // Per-machine beacon aggregates, then the cached speed / power.
        let mut beacon_count = vec![0u32; self.machines.len()];
        let mut speed_sum = vec![0i64; self.machines.len()];
        let mut power_sum = vec![0i64; self.machines.len()];
        for beacon in &self.beacons {
            for &machine in &beacon.machines {
                beacon_count[machine as usize] += 1;
                speed_sum[machine as usize] += beacon.speed as i64;
                power_sum[machine as usize] += beacon.power as i64;
            }
        }

        let mut machine_power_total = 0.0f32;
        for (index, spec) in self.machines.iter().enumerate() {
            let count = beacon_count[index];
            let factor = base.beacon_lookup.factor(count);
            let speed_sum_f = fixed_to_f32(clamp_i32(speed_sum[index]));
            let power_sum_f = fixed_to_f32(clamp_i32(power_sum[index]));
            let (speed, power) = machine_state(
                spec.base_speed,
                spec.base_power_kw,
                spec.drain_kw,
                spec.own_speed,
                spec.own_power,
                spec.own_prod,
                factor,
                speed_sum_f,
                power_sum_f,
            );
            machine_power_total += power;
            base.machines.push(BaseMachine {
                recipe_id: spec.recipe_id,
                base_speed_fixed: spec.base_speed,
                base_power_kw: spec.base_power_kw,
                drain_kw: spec.drain_kw,
                own_prod_fixed: spec.own_prod,
                own_speed_fixed: spec.own_speed,
                own_power_fixed: spec.own_power,
                beacon_count: count,
                beacon_speed_sum_fixed: clamp_i32(speed_sum[index]),
                beacon_power_sum_fixed: clamp_i32(power_sum[index]),
                cur_eff_speed: speed,
                cur_active_power_kw: power,
                x: spec.x,
                y: spec.y,
                pad0: 0,
            });
        }

        // Recipe capacities from machine output.
        for machine in &base.machines {
            if machine.recipe_id as usize >= base.recipes.len() {
                return Err(Error::Capacity {
                    what: "machine recipe",
                    got: machine.recipe_id as usize,
                    max: base.recipes.len(),
                });
            }
            base.recipes[machine.recipe_id as usize].base_cap += machine.cur_eff_speed;
        }

        // Cached totals.
        base.base_total_power_kw = base.header.base_fixed_power_kw
            + base.header.base_robot_power_kw
            + machine_power_total;
        base.header.base_total_power_kw = base.base_total_power_kw;

        // Derived per-recipe coefficients: `ratio = cap * scale`.
        base.scale =
            base.recipes.iter().map(|r| recipe_scale(r.prod_multiplier, r.demand_per_spm)).collect();
        base.base_ratio = base
            .recipes
            .iter()
            .zip(base.scale.iter())
            .map(|(r, &scale)| if scale > 0.0 { r.base_cap * scale } else { f32::INFINITY })
            .collect();
        base.order = (0..base.recipes.len() as u32).collect();
        base.order.sort_by(|&a, &b| {
            base.base_ratio[a as usize]
                .partial_cmp(&base.base_ratio[b as usize])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cmp(&b))
        });

        base.cached_score = base.eval_untouched();
        Ok(base)
    }
}

/// `prod / demand`, or 0 when the recipe never limits SPM.
fn recipe_scale(prod_multiplier: f32, demand_per_spm: f32) -> f32 {
    if demand_per_spm > 0.0 {
        prod_multiplier / demand_per_spm
    } else {
        0.0
    }
}

/// Fixed point to f32, exactly as the kernel converts it.
pub fn fixed_to_f32(value: i32) -> f32 {
    value as f32 * INV_FIXED_SCALE
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Cached speed (output crafts/s) and active power of one machine.
#[allow(clippy::too_many_arguments)]
fn machine_state(
    base_speed_fixed: i32,
    base_power_kw: f32,
    drain_kw: f32,
    own_speed_fixed: i32,
    own_power_fixed: i32,
    own_prod_fixed: i32,
    factor: f32,
    beacon_speed_sum: f32,
    beacon_power_sum: f32,
) -> (f32, f32) {
    let speed = fixed_to_f32(base_speed_fixed)
        * (1.0 + fixed_to_f32(own_speed_fixed) + factor * beacon_speed_sum)
        * (1.0 + fixed_to_f32(own_prod_fixed));
    let power = base_power_kw
        * (1.0 + fixed_to_f32(own_power_fixed) + factor * beacon_power_sum)
            .max(MIN_POWER_FACTOR)
        + drain_kw;
    (speed, power)
}

/// The uploaded base plus host-side derived coefficients.
#[derive(Clone, Debug)]
pub struct CompiledGpuBase {
    pub header: BaseHeader,
    pub recipes: Vec<BaseRecipe>,
    pub machines: Vec<BaseMachine>,
    pub beacon_offsets: Vec<u32>,
    pub beacon_machines: Vec<u32>,
    pub beacon_lookup: BeaconLookup,
    /// `prod_multiplier / demand_per_spm` per recipe.
    pub scale: Vec<f32>,
    /// `base_cap * scale` per recipe, infinite when demand is zero.
    pub base_ratio: Vec<f32>,
    /// Recipe ids sorted by ascending [`Self::base_ratio`], ties by id.
    pub order: Vec<u32>,
    /// Fixed + robot + machine power at the base configuration.
    pub base_total_power_kw: f32,
    /// Score of the unmutated base.
    pub cached_score: ProposalScore,
}

impl CompiledGpuBase {
    /// Starts a builder over a `width x height` stamp.
    pub fn builder(width: u32, height: u32) -> BaseBuilder {
        BaseBuilder::new(width, height)
    }

    /// Checks the fixed capacities.
    pub fn validate_counts(&self) -> Result<()> {
        for (what, got, max) in [
            ("recipes", self.recipes.len(), MAX_RECIPES),
            ("machines", self.machines.len(), MAX_MACHINES),
            ("beacons", self.beacon_offsets.len().saturating_sub(1), MAX_BEACONS),
            ("beacon links", self.beacon_machines.len(), MAX_LINKS),
        ] {
            if got > max {
                return Err(Error::Capacity { what, got, max });
            }
        }
        Ok(())
    }

    /// Base capacities of the oil chain, indexed by [`OIL_SLOTS`].
    pub fn oil_caps(&self) -> [f32; OIL_SLOTS] {
        let mut caps = [0.0f32; OIL_SLOTS];
        for slot in 0..OIL_SLOTS {
            let index = self.header.oil_recipe_indices[slot];
            if index != NO_RECIPE && (index as usize) < self.recipes.len() {
                caps[slot] = self.recipes[index as usize].base_cap;
            }
        }
        caps
    }

    /// Per-SPM demand of an oil slot (0 when the slot is absent).
    pub fn oil_demand(&self, slot: usize) -> f32 {
        let index = self.header.oil_recipe_indices[slot];
        if index != NO_RECIPE && (index as usize) < self.recipes.len() {
            self.recipes[index as usize].demand_per_spm
        } else {
            0.0
        }
    }

    /// Closed-form oil byproduct balance.
    ///
    /// Refineries turn crude into heavy / light / petroleum; crackers and the
    /// solid-fuel / lubricant plants consume those fluids again. Nothing may be
    /// voided, so every unit of heavy and light oil produced has to be absorbed
    /// by a consumer with spare capacity, and petroleum has to cover both the
    /// oil consumers and the rest of the factory. Each balance is linear in the
    /// SPM `s`, so each yields one exact cap:
    ///
    /// * **Heavy**: `s * (25*d_adv + 0*d_basic) <= 40*hc + 20*sfh + 10*lube`
    /// * **Light**: `s * (45*d_adv) + 30*min(hc, (s*heavy - outside)/40)
    ///   <= 30*lc + 10*sfl`, whose exact root is the piecewise `s_a / s_b`
    ///   described in the body
    /// * **Petroleum**: `s * (55*d_adv + 45*d_basic) + 20*lc >= s * petrol_demand + 20*sfp`
    ///
    /// When a balance is exactly saturated the chain jams ([`FLAG_OIL_JAM`]).
    fn oil_limits(
        &self,
        oil: &[f32; OIL_SLOTS],
        min_ratio: &mut f32,
        bottleneck: &mut u32,
        flags: &mut u32,
    ) {
        let d_adv = self.oil_demand(OIL_ADVANCED);
        let d_basic = self.oil_demand(OIL_BASIC);
        let adv = oil[OIL_ADVANCED];
        let basic = oil[OIL_BASIC];
        let hc = oil[OIL_HEAVY_CRACKING];
        let lc = oil[OIL_LIGHT_CRACKING];

        // Heavy oil has to be absorbed by cracking, solid fuel or lubricant.
        let heavy_per_spm = ADV_HEAVY * d_adv + BASIC_HEAVY * d_basic;
        // Heavy consumed outside cracking (solid fuel + lubricant).
        let outside_cracking =
            SOLID_HEAVY_IN * oil[OIL_SOLID_HEAVY] + LUBRICANT_IN * oil[OIL_LUBRICANT];
        if heavy_per_spm > 0.0 {
            let sinks = HEAVY_CRACK_IN * hc + outside_cracking;
            apply_oil_limit(sinks / heavy_per_spm, self.header.oil_recipe_indices[OIL_ADVANCED], min_ratio, bottleneck, flags);
        }

        // Light oil from refineries plus from heavy cracking must be absorbed.
        // Heavy cracking runs at `min(hc, (s*heavy - outside)/40)`, so the
        // balance is piecewise linear with one breakpoint and its exact root is
        //   s_a    (cracking not saturated) = (30*lc + 10*sfl + 0.75*outside)
        //                                     / (light + 0.75*heavy)
        //   s_b    (cracking saturated)     = (30*(lc - hc) + 10*sfl) / light
        //   s_star (the breakpoint)         = (40*hc + outside) / heavy
        // i.e. `s_a` when `s_a <= s_star`, else `s_b`.
        let light_per_spm = ADV_LIGHT * d_adv + BASIC_LIGHT * d_basic;
        if light_per_spm > 0.0 {
            let solid_light = SOLID_LIGHT_IN * oil[OIL_SOLID_LIGHT];
            let s_a = (LIGHT_CRACK_IN * lc + solid_light + 0.75 * outside_cracking)
                / (light_per_spm + 0.75 * heavy_per_spm);
            // `30*(lc - hc)` subtracts the two capacities before scaling
            // (exact by Sterbenz near a jam) instead of cancelling two rounded
            // products.
            let s_b = (LIGHT_CRACK_IN * (lc - hc) + solid_light) / light_per_spm;
            let s_star = if heavy_per_spm > 0.0 {
                (HEAVY_CRACK_IN * hc + outside_cracking) / heavy_per_spm
            } else {
                f32::INFINITY
            };
            let limit = if s_a <= s_star { s_a } else { s_b };
            apply_oil_limit(limit, self.header.oil_recipe_indices[OIL_HEAVY_CRACKING], min_ratio, bottleneck, flags);
        }

        // Petroleum must cover the factory and the petroleum solid fuel plants.
        let petrol_per_spm = ADV_PETROLEUM * d_adv + BASIC_PETROLEUM * d_basic;
        let deficit = self.header.petrol_demand_per_spm - petrol_per_spm;
        let has_source = adv > 0.0 || basic > 0.0 || lc > 0.0;
        if deficit > 0.0 && has_source {
            let surplus = LIGHT_CRACK_OUT * (lc - oil[OIL_SOLID_PETROLEUM]);
            apply_oil_limit((surplus / deficit).max(0.0), self.header.oil_recipe_indices[OIL_LIGHT_CRACKING], min_ratio, bottleneck, flags);
        }
    }

    /// Score of the unmutated base: the first recipe in the sorted order.
    fn eval_untouched(&self) -> ProposalScore {
        let mut min = f32::INFINITY;
        let mut bottleneck = NO_RECIPE;
        if let Some(&first) = self.order.first() {
            min = self.base_ratio[first as usize];
            bottleneck = first;
        }
        let mut flags = 0;
        let mut oil = self.oil_caps();
        self.oil_limits(&mut oil, &mut min, &mut bottleneck, &mut flags);
        self.assemble(min, bottleneck, flags, self.base_total_power_kw)
    }

    /// Packs the limit into the score.
    fn assemble(
        &self,
        mut spm: f32,
        mut bottleneck: u32,
        mut flags: u32,
        power_kw: f32,
    ) -> ProposalScore {
        if !spm.is_finite() {
            spm = 0.0;
            bottleneck = NO_RECIPE;
            flags |= FLAG_NO_DEMAND;
        }
        let power_gw = power_kw * 1e-6;
        ProposalScore {
            spm,
            power_gw,
            spm_per_1000_tiles: spm * 1000.0 / self.header.area_tiles.max(1) as f32,
            spm_per_gw: spm / power_gw.max(1e-9),
            spm_per_ms: spm / self.header.base_ups_cost.max(1e-9),
            bottleneck_recipe_id: bottleneck,
            flags,
            pad0: 0,
        }
    }

    /// Byte sizes of the buffers handed to Metal, in kernel binding order
    /// (`header, recipes, machines, beacon offsets, beacon machines, lookup,
    /// base ratio, scale, order`).
    pub fn buffer_bytes(&self) -> [usize; 9] {
        [
            std::mem::size_of_val(std::slice::from_ref(&self.header)),
            std::mem::size_of_val(self.recipes.as_slice()),
            std::mem::size_of_val(self.machines.as_slice()),
            std::mem::size_of_val(self.beacon_offsets.as_slice()),
            std::mem::size_of_val(self.beacon_machines.as_slice()),
            std::mem::size_of_val(std::slice::from_ref(&self.beacon_lookup)),
            std::mem::size_of_val(self.base_ratio.as_slice()),
            std::mem::size_of_val(self.scale.as_slice()),
            std::mem::size_of_val(self.order.as_slice()),
        ]
    }
}

/// Records an oil balance as a candidate bottleneck.
fn apply_oil_limit(limit: f32, recipe: u32, min_ratio: &mut f32, bottleneck: &mut u32, flags: &mut u32) {
    if limit < *min_ratio {
        *min_ratio = limit;
        *bottleneck = recipe;
        *flags |= FLAG_OIL_LIMITED;
        if limit <= 0.0 {
            *flags |= FLAG_OIL_JAM;
        }
    }
}

// ---------------------------------------------------------------------------
// Exact CPU reference
// ---------------------------------------------------------------------------

/// Mutable per-proposal accumulation, mirrored by the kernel's local state.
#[derive(Clone, Debug)]
struct Accum {
    min_touched: f32,
    bottleneck_touched: u32,
    oil: [f32; OIL_SLOTS],
}

impl Accum {
    fn new(base: &CompiledGpuBase) -> Self {
        Self { min_touched: f32::INFINITY, bottleneck_touched: NO_RECIPE, oil: base.oil_caps() }
    }

    /// Applies a capacity delta to one recipe (ratio and oil chain).
    fn touch(&mut self, base: &CompiledGpuBase, recipe: u32, delta: f32) {
        let scale = base.scale[recipe as usize];
        if scale > 0.0 {
            let ratio = (base.recipes[recipe as usize].base_cap + delta) * scale;
            if ratio < self.min_touched {
                self.min_touched = ratio;
                self.bottleneck_touched = recipe;
            }
        }
        for slot in 0..OIL_SLOTS {
            if base.header.oil_recipe_indices[slot] == recipe {
                self.oil[slot] = base.recipes[recipe as usize].base_cap + delta;
            }
        }
    }

    /// Lowest ratio among the recipes the proposal did not touch.
    fn min_untouched(&self, base: &CompiledGpuBase, is_touched: impl Fn(u32) -> bool) -> (f32, u32) {
        for &recipe in &base.order {
            if !is_touched(recipe) {
                return (base.base_ratio[recipe as usize], recipe);
            }
        }
        (f32::INFINITY, NO_RECIPE)
    }
}

/// Power of one machine under a hypothetical beacon configuration.
fn proposed_power(
    machine: &BaseMachine,
    factor: f32,
    beacon_power_sum: f32,
    own_power_fixed: i32,
    flags: &mut u32,
) -> f32 {
    let raw = 1.0 + fixed_to_f32(own_power_fixed) + factor * beacon_power_sum;
    if raw < MIN_POWER_FACTOR {
        *flags |= FLAG_POWER_FLOOR;
    }
    machine.base_power_kw * raw.max(MIN_POWER_FACTOR) + machine.drain_kw
}

/// Output crafts/s of one machine under a hypothetical beacon configuration.
fn proposed_speed(
    machine: &BaseMachine,
    factor: f32,
    beacon_speed_sum: f32,
    own_speed_fixed: i32,
    own_prod_fixed: i32,
) -> f32 {
    fixed_to_f32(machine.base_speed_fixed)
        * (1.0 + fixed_to_f32(own_speed_fixed) + factor * beacon_speed_sum)
        * (1.0 + fixed_to_f32(own_prod_fixed))
}

/// Evaluates every proposal on the CPU.
pub fn cpu_eval_proposals(base: &CompiledGpuBase, proposals: &[Proposal]) -> Vec<ProposalScore> {
    proposals.iter().map(|&proposal| cpu_eval_proposal(base, proposal)).collect()
}

/// Evaluates one proposal on the CPU: the executable specification of
/// `shaders/eval_proposals.metal`.
pub fn cpu_eval_proposal(base: &CompiledGpuBase, proposal: Proposal) -> ProposalScore {
    let header = &base.header;
    let valid = match proposal.kind {
        KIND_SWAP_RECIPES => {
            proposal.a < header.num_machines && proposal.b < header.num_machines
        }
        KIND_BEACON_DELTA => proposal.a < header.num_beacons,
        KIND_MACHINE_MODULE_SWAP => proposal.a < header.num_machines,
        _ => true,
    };
    let kind = if valid { proposal.kind } else { KIND_CACHED_EVAL };

    let mut acc = Accum::new(base);
    let mut power_kw = base.base_total_power_kw;
    let mut flags = 0u32;
    let untouched: (f32, u32);

    match kind {
        KIND_SWAP_RECIPES => {
            let machine_a = base.machines[proposal.a as usize];
            let machine_b = base.machines[proposal.b as usize];
            let (ra, rb) = (machine_a.recipe_id, machine_b.recipe_id);
            if ra == rb {
                untouched = acc.min_untouched(base, |r| r == ra);
            } else {
                let (sa, sb) = (machine_a.cur_eff_speed, machine_b.cur_eff_speed);
                // Sorted by recipe id so the order is independent of the proposal.
                let (r0, d0, r1, d1) = if ra < rb {
                    (ra, sb - sa, rb, sa - sb)
                } else {
                    (rb, sa - sb, ra, sb - sa)
                };
                acc.touch(base, r0, d0);
                acc.touch(base, r1, d1);
                untouched = acc.min_untouched(base, |r| r == r0 || r == r1);
            }
        }
        KIND_BEACON_DELTA => {
            let beacon = proposal.a as usize;
            let delta_count = proposal.b as i32;
            let delta_speed = unpack_i16_lo(proposal.param);
            let delta_power = unpack_i16_hi(proposal.param);
            let start = base.beacon_offsets[beacon] as usize;
            let end = base.beacon_offsets[beacon + 1] as usize;

            // Walk the slice in recipe runs (the slice is sorted by recipe).
            let mut index = start;
            while index < end {
                let recipe = base.machines[base.beacon_machines[index] as usize].recipe_id;
                let mut speed_run = 0.0f32;
                while index < end
                    && base.machines[base.beacon_machines[index] as usize].recipe_id == recipe
                {
                    let machine = &base.machines[base.beacon_machines[index] as usize];
                    let new_count = (machine.beacon_count as i32 + delta_count).max(0) as u32;
                    let new_speed_sum =
                        fixed_to_f32(machine.beacon_speed_sum_fixed + delta_speed);
                    let new_power_sum =
                        fixed_to_f32(machine.beacon_power_sum_fixed + delta_power);
                    let factor = base.beacon_lookup.factor(new_count);
                    let speed = proposed_speed(
                        machine,
                        factor,
                        new_speed_sum,
                        machine.own_speed_fixed,
                        machine.own_prod_fixed,
                    );
                    let power = proposed_power(
                        machine,
                        factor,
                        new_power_sum,
                        machine.own_power_fixed,
                        &mut flags,
                    );
                    speed_run += speed - machine.cur_eff_speed;
                    power_kw += power - machine.cur_active_power_kw;
                    index += 1;
                }
                acc.touch(base, recipe, speed_run);
            }
            // Membership: binary search the recipe-sorted slice.
            untouched = {
                acc.min_untouched(base, |recipe| {
                    let mut lo = start;
                    let mut hi = end;
                    while lo < hi {
                        let mid = (lo + hi) / 2;
                        let mid_recipe =
                            base.machines[base.beacon_machines[mid] as usize].recipe_id;
                        if mid_recipe < recipe {
                            lo = mid + 1;
                        } else {
                            hi = mid;
                        }
                    }
                    lo < end && base.machines[base.beacon_machines[lo] as usize].recipe_id == recipe
                })
            };
        }
        KIND_MACHINE_MODULE_SWAP => {
            let machine = &base.machines[proposal.a as usize];
            let new_speed = unpack_i16_lo(proposal.b);
            let new_prod = unpack_i16_hi(proposal.b);
            let new_power = proposal.param as i32;
            let factor = base.beacon_lookup.factor(machine.beacon_count);
            let speed_sum = fixed_to_f32(machine.beacon_speed_sum_fixed);
            let power_sum = fixed_to_f32(machine.beacon_power_sum_fixed);
            let speed = proposed_speed(machine, factor, speed_sum, new_speed, new_prod);
            let power = proposed_power(machine, factor, power_sum, new_power, &mut flags);
            power_kw += power - machine.cur_active_power_kw;
            let recipe = machine.recipe_id;
            acc.touch(base, recipe, speed - machine.cur_eff_speed);
            untouched = acc.min_untouched(base, |r| r == recipe);
        }
        _ => {
            untouched = acc.min_untouched(base, |_| false);
        }
    }

    // Combine the touched and untouched minima (touched wins exact ties).
    let mut min = acc.min_touched;
    let mut bottleneck = acc.bottleneck_touched;
    if untouched.0 < min {
        min = untouched.0;
        bottleneck = untouched.1;
    }
    // Then the oil byproduct balances.
    base.oil_limits(&mut acc.oil, &mut min, &mut bottleneck, &mut flags);
    base.assemble(min, bottleneck, flags, power_kw)
}

#[cfg(test)]
mod proposal_tests;
