//! Factorio 2.0/2.1 module, beacon, machine power, and lab physics.
//!
//! Every constant below matches the base-game prototypes of Factorio 2.1.25
//! (verified against the `data.raw` dump at `data/raw/data-raw-dump.json`):
//!
//! * beacon: `distribution_effectivity = 1.5`, `profile = [1, 0.7071, 0.5773,
//!   0.5, ...]` (a 4-decimal quantization of `1/sqrt(n)`), 2 module slots,
//!   480 kW, and `allowed_effects = [consumption, speed, pollution]` — beacons
//!   do **not** transmit productivity.
//! * modules (tier 2, the only ones allowed by the benchmark contract):
//!   speed-2 = +30% speed / +60% consumption, productivity-2 = +6% productivity
//!   / -10% speed / +60% consumption, efficiency-2 = -40% consumption.
//! * laboratory-speed research 1..6 modifiers are +20%, +30%, +40%, +50%,
//!   +50%, +60% for a total of +250% lab speed.

use serde::{Deserialize, Serialize};

/// The 20% minimum power floor: a machine never consumes less than 20% of
/// its base energy usage, no matter how many efficiency modules are stacked.
pub const MINIMUM_POWER_MULTIPLIER: f64 = 0.20;
/// Machines never run slower than 20% of their base crafting speed.
pub const MINIMUM_SPEED_MULTIPLIER: f64 = 0.20;

/// Additive effect bonuses of one module, as fractions (e.g. speed = +0.30).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModuleEffect {
    pub speed: f64,
    pub productivity: f64,
    pub consumption: f64,
}

impl ModuleEffect {
    pub const NONE: ModuleEffect = ModuleEffect { speed: 0.0, productivity: 0.0, consumption: 0.0 };

    pub fn sum(modules: &[ModuleEffect]) -> ModuleEffect {
        let mut total = ModuleEffect::NONE;
        for m in modules {
            total.speed += m.speed;
            total.productivity += m.productivity;
            total.consumption += m.consumption;
        }
        total
    }
}

/// speed-module-2 (Factorio 2.1.25): +30% speed, +60% energy consumption.
pub const MODULE_SPEED_2: ModuleEffect =
    ModuleEffect { speed: 0.30, productivity: 0.0, consumption: 0.60 };
/// productivity-module-2: +6% productivity, -10% speed, +60% consumption.
pub const MODULE_PRODUCTIVITY_2: ModuleEffect =
    ModuleEffect { speed: -0.10, productivity: 0.06, consumption: 0.60 };
/// efficiency-module-2: -40% energy consumption.
pub const MODULE_EFFICIENCY_2: ModuleEffect =
    ModuleEffect { speed: 0.0, productivity: 0.0, consumption: -0.40 };

/// Look up a benchmark-allowed module by its in-game item name.
pub fn module_effect(name: &str) -> Option<ModuleEffect> {
    match name {
        "speed-module-2" => Some(MODULE_SPEED_2),
        "productivity-module-2" => Some(MODULE_PRODUCTIVITY_2),
        "efficiency-module-2" => Some(MODULE_EFFICIENCY_2),
        _ => None,
    }
}

/// Which module effects a beacon is allowed to transmit.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectFilter {
    pub speed: bool,
    pub consumption: bool,
    pub productivity: bool,
}

impl EffectFilter {
    /// Base 2.1 beacon `allowed_effects = ["consumption", "speed", "pollution"]`.
    /// Productivity is deliberately absent: beacons never transmit it.
    pub const NAUVIS: EffectFilter = EffectFilter { speed: true, consumption: true, productivity: false };
}

/// Beacon distribution physics.
///
/// When a beacon affects `n` machines, each machine receives
/// `distribution_effectivity * profile(n)` of the beacon's summed module
/// effects. The stock 2.1 profile is `1/sqrt(n)` (the shipped table is that
/// curve rounded to 4 decimals); a custom table can be supplied for
/// calibration or modded beacons.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BeaconPhysics {
    pub distribution_effectivity: f64,
    /// `None` = analytic `1/sqrt(n)`; `Some(table)` = `table[n-1]`, falling
    /// back to `1/sqrt(n)` past the end of the table.
    pub profile: Option<Vec<f64>>,
    pub allowed_effects: EffectFilter,
}

impl Default for BeaconPhysics {
    fn default() -> Self {
        BeaconPhysics {
            distribution_effectivity: 1.5,
            profile: None,
            allowed_effects: EffectFilter::NAUVIS,
        }
    }
}

impl BeaconPhysics {
    /// Per-beacon share multiplier when `n_beacons >= 1` beacons affect a machine.
    pub fn profile_multiplier(&self, n_beacons: usize) -> f64 {
        let n = n_beacons.max(1) as f64;
        match &self.profile {
            Some(table) if n_beacons >= 1 && n_beacons <= table.len() => table[n_beacons - 1],
            _ => 1.0 / n.sqrt(),
        }
    }

    /// Total per-beacon multiplier on a beacon's summed module effects when
    /// `n_beacons` beacons affect the machine (Factorio 2.0 `1/sqrt(n)` rule).
    pub fn distribution_share(&self, n_beacons: usize) -> f64 {
        self.distribution_effectivity * self.profile_multiplier(n_beacons)
    }
}

/// Modules installed in a machine plus the (identical) beacons around it.
///
/// `beacons_per_machine` counts beacons whose area covers the machine, which
/// drives Factorio 2.0 diminishing returns (`profile(beacons_per_machine)`).
/// `machines_per_beacon` is used solely to amortize beacon entity count / power.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModuleLoadout {
    /// Modules inside the machine's own slots (all effects apply).
    pub machine_modules: Vec<ModuleEffect>,
    /// Modules inside each beacon (subject to the beacon's allowed effects).
    pub beacon_modules: Vec<ModuleEffect>,
    pub beacons_per_machine: usize,
    pub machines_per_beacon: usize,
}

impl ModuleLoadout {
    /// A loadout with nothing installed.
    pub const fn empty() -> ModuleLoadout {
        ModuleLoadout {
            machine_modules: Vec::new(),
            beacon_modules: Vec::new(),
            beacons_per_machine: 0,
            machines_per_beacon: 0,
        }
    }

    /// Machine slots filled with `count` copies of `module`, no beacons.
    pub fn plain(count: usize, module: ModuleEffect) -> ModuleLoadout {
        ModuleLoadout {
            machine_modules: vec![module; count],
            beacon_modules: Vec::new(),
            beacons_per_machine: 0,
            machines_per_beacon: 0,
        }
    }

    /// Total effect on one machine: own modules plus filtered beacon share.
    pub fn aggregate(&self, beacon: &BeaconPhysics) -> ModuleEffect {
        let mut total = ModuleEffect::sum(&self.machine_modules);
        if self.beacons_per_machine > 0 && !self.beacon_modules.is_empty() {
            let mut per_beacon = ModuleEffect::sum(&self.beacon_modules);
            // The beacon only transmits its allowed effects.
            if !beacon.allowed_effects.speed {
                per_beacon.speed = 0.0;
            }
            if !beacon.allowed_effects.consumption {
                per_beacon.consumption = 0.0;
            }
            if !beacon.allowed_effects.productivity {
                per_beacon.productivity = 0.0;
            }
            let share = beacon.distribution_share(self.beacons_per_machine);
            total.speed += per_beacon.speed * share * self.beacons_per_machine as f64;
            total.consumption += per_beacon.consumption * share * self.beacons_per_machine as f64;
            total.productivity += per_beacon.productivity * share * self.beacons_per_machine as f64;
        }
        total
    }
}

/// Base prototype numbers for a production machine or lab.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachineSpec {
    /// Crafting speed (or `researching_speed` for labs) with no modules.
    pub base_crafting_speed: f64,
    /// Active energy usage in watts with no modules.
    pub base_energy_watts: f64,
    /// Constant idle drain in watts (0 for most Nauvis machines).
    pub idle_drain_watts: f64,
    /// Module slots in the machine itself.
    pub module_slots: usize,
}

impl MachineSpec {
    /// assembling-machine-3: speed 1.25, 375 kW, 4 module slots.
    pub const ASSEMBLING_MACHINE_3: MachineSpec = MachineSpec {
        base_crafting_speed: 1.25,
        base_energy_watts: 375_000.0,
        idle_drain_watts: 0.0,
        module_slots: 4,
    };
    /// electric-furnace (2.1): speed 2.0, 180 kW, 2 module slots.
    pub const ELECTRIC_FURNACE: MachineSpec = MachineSpec {
        base_crafting_speed: 2.0,
        base_energy_watts: 180_000.0,
        idle_drain_watts: 0.0,
        module_slots: 2,
    };
    /// chemical-plant (2.1): speed 1.0, 210 kW, 3 module slots.
    pub const CHEMICAL_PLANT: MachineSpec = MachineSpec {
        base_crafting_speed: 1.0,
        base_energy_watts: 210_000.0,
        idle_drain_watts: 0.0,
        module_slots: 3,
    };
    /// oil-refinery: speed 1.0, 420 kW, 3 module slots.
    pub const OIL_REFINERY: MachineSpec = MachineSpec {
        base_crafting_speed: 1.0,
        base_energy_watts: 420_000.0,
        idle_drain_watts: 0.0,
        module_slots: 3,
    };
    /// lab: researching speed 1.0, 60 kW, 2 module slots.
    pub const LAB: MachineSpec = MachineSpec {
        base_crafting_speed: 1.0,
        base_energy_watts: 60_000.0,
        idle_drain_watts: 0.0,
        module_slots: 2,
    };
}

/// Steady-state per-machine operating point derived from modules and beacons.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachinePhysics {
    /// Multiplier on base speed after the -80% speed floor.
    pub speed_multiplier: f64,
    pub effective_crafting_speed: f64,
    /// Extra output fraction (0 when the recipe is not productivity-eligible).
    pub productivity: f64,
    /// Multiplier on base power after the exact 20% floor
    /// `max(0.20, 1.0 + sum_consumption_bonus)`.
    pub consumption_multiplier: f64,
    pub active_power_watts: f64,
    pub idle_drain_watts: f64,
}

/// Compute the operating point of one machine with the given loadout.
///
/// `productivity_eligible` must reflect the machine's current recipe
/// (`allow_productivity` in 2.x): productivity modules do nothing in a
/// machine running a non-intermediate recipe, and beacons never transmit
/// productivity at all.
pub fn machine_physics(
    spec: MachineSpec,
    loadout: &ModuleLoadout,
    beacon: &BeaconPhysics,
    productivity_eligible: bool,
) -> MachinePhysics {
    let effects = loadout.aggregate(beacon);
    let speed_multiplier = (1.0 + effects.speed).max(MINIMUM_SPEED_MULTIPLIER);
    let consumption_multiplier = (1.0 + effects.consumption).max(MINIMUM_POWER_MULTIPLIER);
    MachinePhysics {
        speed_multiplier,
        effective_crafting_speed: spec.base_crafting_speed * speed_multiplier,
        productivity: if productivity_eligible { effects.productivity.max(0.0) } else { 0.0 },
        consumption_multiplier,
        active_power_watts: spec.base_energy_watts * consumption_multiplier,
        idle_drain_watts: spec.idle_drain_watts,
    }
}

/// Power draw of a machine at a given utilization (0..1), idle drain included.
pub fn power_at_utilization(physics: &MachinePhysics, utilization: f64) -> f64 {
    physics.active_power_watts * utilization.clamp(0.0, 1.0) + physics.idle_drain_watts
}

/// Beacon constant draw while active (prototype `energy_usage`).
pub const BEACON_ENERGY_WATTS: f64 = 480_000.0;

/// laboratory-speed research 1..6 (2.1.25): +20 +30 +40 +50 +50 +60 percent.
pub const LAB_SPEED_RESEARCH_BONUS_L6: f64 = 2.5;

/// Sustained lab throughput.
///
/// Distinguishes the two rates the benchmark cares about:
/// * `packs_per_minute_per_type` — how fast the lab *consumes* each science
///   pack type (the factory must supply this; this is "SPM per lab");
/// * `research_units_per_minute` — how fast research *completes*, which is
///   higher by the productivity factor because a lab with productivity
///   modules turns each consumed pack-set into `1 + p` units of progress.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LabRates {
    /// Base times research bonus times module speed multiplier.
    pub effective_speed: f64,
    /// `unit_time / effective_speed` in seconds.
    pub unit_time_effective_seconds: f64,
    /// Science pack consumption rate, per input type, packs/min.
    pub packs_per_minute_per_type: f64,
    /// Research unit completion rate, units/min.
    pub research_units_per_minute: f64,
    /// Productivity bonus applied to research progress.
    pub productivity: f64,
}

/// Exact lab rates under a given lab loadout (modules + beacons).
///
/// Lab speed is the product of the force-level research bonus
/// (1 + 2.5 = 3.5 at Lab Speed 6) and the entity-level module/beacon speed
/// multiplier. One research unit consumes `packs_per_unit` of each input
/// type and yields `1 + productivity` units of progress.
pub fn lab_rates(
    unit_time_seconds: f64,
    packs_per_unit: f64,
    loadout: &ModuleLoadout,
    beacon: &BeaconPhysics,
    base_research_speed: f64,
    research_speed_bonus: f64,
) -> LabRates {
    let effects = loadout.aggregate(beacon);
    let module_speed_multiplier = (1.0 + effects.speed).max(MINIMUM_SPEED_MULTIPLIER);
    let effective_speed = base_research_speed * (1.0 + research_speed_bonus) * module_speed_multiplier;
    let productivity = effects.productivity.max(0.0);
    let unit_time_effective_seconds = unit_time_seconds / effective_speed;
    // One pack of each type per unit, consumed over the effective unit time.
    let packs_per_second_per_type = packs_per_unit / unit_time_effective_seconds;
    LabRates {
        effective_speed,
        unit_time_effective_seconds,
        packs_per_minute_per_type: packs_per_second_per_type * 60.0,
        // Each completed unit banks 1 + productivity units of research progress.
        research_units_per_minute: packs_per_second_per_type * 60.0 * (1.0 + productivity),
        productivity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} vs {b}");
    }

    #[test]
    fn default_profile_is_inverse_sqrt() {
        let beacon = BeaconPhysics::default();
        close(beacon.profile_multiplier(1), 1.0);
        close(beacon.profile_multiplier(4), 0.5);
        close(beacon.profile_multiplier(100), 0.1);
        // distribution_effectivity = 1.5 exactly.
        close(beacon.distribution_share(1), 1.5);
        close(beacon.distribution_share(4), 0.75);
    }

    #[test]
    fn custom_profile_table_matches_2_1_prototype_values() {
        // First entries of the shipped 2.1.25 beacon `profile` array.
        let table: Vec<f64> = vec![
            1.0, 0.7071, 0.5773, 0.5, 0.4472, 0.4082, 0.3779, 0.3535, 0.3333, 0.3162,
        ];
        let beacon = BeaconPhysics { profile: Some(table), ..Default::default() };
        close(beacon.profile_multiplier(2), 0.7071);
        close(beacon.profile_multiplier(10), 0.3162);
        // Past the table: fall back to the analytic 1/sqrt(n) curve.
        close(beacon.profile_multiplier(400), 0.05);
    }

    #[test]
    fn eight_beacons_diminish_by_sqrt_of_beacon_count() {
        // 8 beacons, each with 2 speed-module-2, affecting one machine.
        // Factorio 2.0 diminishing returns: share(8) = 1.5 / sqrt(8), total = 8 * share(8) = 1.5 * sqrt(8).
        let loadout = ModuleLoadout {
            machine_modules: Vec::new(),
            beacon_modules: vec![MODULE_SPEED_2; 2],
            beacons_per_machine: 8,
            machines_per_beacon: 1,
        };
        let effects = loadout.aggregate(&BeaconPhysics::default());
        let expected_factor = 1.5 * 8.0_f64.sqrt();
        close(effects.speed, 0.60 * expected_factor);
        close(effects.consumption, 1.20 * expected_factor);
        let physics = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &BeaconPhysics::default(), true);
        close(physics.speed_multiplier, 1.0 + 0.60 * expected_factor);
        close(physics.effective_crafting_speed, 1.25 * (1.0 + 0.60 * expected_factor));
        close(physics.consumption_multiplier, 1.0 + 1.20 * expected_factor);
    }

    #[test]
    fn four_beacons_diminish_as_inverse_sqrt() {
        // 4 beacons affecting a machine: per-beacon share 1.5 * 1/sqrt(4) = 0.75,
        // total across 4 beacons = 4 * 0.75 = 3.0 -> +180% speed for 2x speed-2.
        let loadout = ModuleLoadout {
            machine_modules: Vec::new(),
            beacon_modules: vec![MODULE_SPEED_2; 2],
            beacons_per_machine: 4,
            machines_per_beacon: 4,
        };
        let effects = loadout.aggregate(&BeaconPhysics::default());
        close(effects.speed, 4.0 * 0.6 * 1.5 * 0.5);
    }

    #[test]
    fn beacons_do_not_transmit_productivity() {
        // Even if someone stuffs productivity modules into a beacon that
        // allows it, the stock Nauvis beacon filters productivity out.
        let loadout = ModuleLoadout {
            machine_modules: Vec::new(),
            beacon_modules: vec![MODULE_PRODUCTIVITY_2; 2],
            beacons_per_machine: 4,
            machines_per_beacon: 1,
        };
        let beacon = BeaconPhysics::default();
        let effects = loadout.aggregate(&beacon);
        close(effects.productivity, 0.0);
        // Speed and consumption penalties of prod-2 still transmit with 4-beacon share (1.5 * 0.5 = 0.75).
        close(effects.speed, 4.0 * (-0.10 * 2.0) * 1.5 * 0.5);
        close(effects.consumption, 4.0 * (0.60 * 2.0) * 1.5 * 0.5);
    }

    #[test]
    fn twenty_percent_power_floor_is_exact() {
        // 4x efficiency-2 in an AM3 (no beacons): 1 - 1.6 = -0.6 -> floor 0.2.
        let loadout = ModuleLoadout::plain(4, MODULE_EFFICIENCY_2);
        let physics = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &BeaconPhysics::default(), true);
        close(physics.consumption_multiplier, 0.20);
        close(physics.active_power_watts, 0.20 * 375_000.0);
        // ...but beacons pushing consumption back up past the floor win.
        let loadout = ModuleLoadout {
            machine_modules: vec![MODULE_EFFICIENCY_2; 4],
            beacon_modules: vec![MODULE_SPEED_2; 2],
            beacons_per_machine: 1,
            machines_per_beacon: 1,
        };
        let physics = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &BeaconPhysics::default(), true);
        close(physics.consumption_multiplier, 1.0 - 1.6 + 0.6 * 2.0 * 1.5);
    }

    #[test]
    fn assembling_machine_3_with_four_prod2() {
        // The benchmark's mandated module setup in every eligible machine.
        let loadout = ModuleLoadout::plain(4, MODULE_PRODUCTIVITY_2);
        let beacon = BeaconPhysics::default();
        let eligible = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &beacon, true);
        close(eligible.productivity, 0.24);
        close(eligible.speed_multiplier, 0.6);
        close(eligible.effective_crafting_speed, 0.75);
        close(eligible.consumption_multiplier, 3.4);
        close(eligible.active_power_watts, 375_000.0 * 3.4);
        // The same modules in a machine running a non-eligible recipe (belts,
        // walls, ammo, ...): productivity does not apply.
        let ineligible = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &beacon, false);
        close(ineligible.productivity, 0.0);
        close(ineligible.speed_multiplier, 0.6); // speed penalty still applies
    }

    #[test]
    fn lab_speed_6_with_two_prod2() {
        // The benchmark lab: Lab Speed 6 (+250%) and 2x productivity-2.
        let loadout = ModuleLoadout::plain(2, MODULE_PRODUCTIVITY_2);
        let rates = lab_rates(
            60.0,
            1.0,
            &loadout,
            &BeaconPhysics::default(),
            1.0,
            LAB_SPEED_RESEARCH_BONUS_L6,
        );
        // 1.0 * 3.5 * 0.8 = 2.8 exactly.
        close(rates.effective_speed, 2.8);
        close(rates.unit_time_effective_seconds, 60.0 / 2.8);
        // Each lab consumes 2.8 packs/min of every type...
        close(rates.packs_per_minute_per_type, 2.8);
        // ...and completes 2.8 * 1.12 = 3.136 research units/min.
        close(rates.research_units_per_minute, 2.8 * 1.12);
        close(rates.productivity, 0.12);
    }

    #[test]
    fn power_at_utilization_scales_active_and_keeps_drain() {
        let loadout = ModuleLoadout::plain(4, MODULE_PRODUCTIVITY_2);
        let physics = machine_physics(MachineSpec::ASSEMBLING_MACHINE_3, &loadout, &BeaconPhysics::default(), true);
        close(power_at_utilization(&physics, 1.0), 375_000.0 * 3.4);
        close(power_at_utilization(&physics, 0.25), 375_000.0 * 3.4 * 0.25);
        close(power_at_utilization(&physics, 0.0), 0.0); // AM3 has no idle drain
    }

    #[test]
    fn module_lookup() {
        assert_eq!(module_effect("speed-module-2"), Some(MODULE_SPEED_2));
        assert_eq!(module_effect("productivity-module-2"), Some(MODULE_PRODUCTIVITY_2));
        assert_eq!(module_effect("efficiency-module-2"), Some(MODULE_EFFICIENCY_2));
        assert_eq!(module_effect("speed-module-3"), None);
    }
}
