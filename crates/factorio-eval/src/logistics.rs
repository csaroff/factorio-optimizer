//! Analytical logistics model: logistic robots (flight, energy, roboport
//! charging and congestion), inserter/belt/train capacity bounds, the power
//! breakdown, and the UPS proxy feature vector.
//!
//! Constants verified against Factorio 2.1.25 prototypes:
//! * logistic robot: base speed 0.05 tiles/tick (3 tiles/s), battery 1.5 MJ,
//!   5 kJ per tile of flight; worker-robots-speed 5 research sums to +240%
//!   (10.2 tiles/s); worker-robots-storage 3 gives cargo size 4.
//! * roboport: 50 kW idle draw, 4 charging pads. The benchmark contract
//!   models 4 MW of charging capacity per roboport (the raw prototype reads
//!   500 kW per pad with a 5 MW input flow limit); both are configurable.
//! * inserters: rotation speeds 0.014 / 0.02 / 0.04 / 0.04 per tick, drains
//!   0.4 / 0.4 / 0.5 / 1.0 kW; inserter capacity bonus 7 gives stack 3 for
//!   regular inserters (bonus at levels 2 and 7) and stack 12 for the bulk
//!   inserter (base 2, +10 total).
//! * belts: 1.875 / 3.75 / 5.625 tiles/s at 8 items per tile
//!   (15 / 30 / 45 items/s).
//! * trains: locomotive top speed 1.2 tiles/tick (72 tiles/s with braking
//!   force 7), cargo wagon 40 slots.

use serde::{Deserialize, Serialize};

/// Logistic robot base speed, tiles/s (0.05 tiles/tick).
pub const ROBOT_BASE_SPEED_TILES_PER_S: f64 = 3.0;
/// worker-robots-speed 1..5 (2.1.25): +35 +40 +45 +55 +65 percent.
pub const WORKER_ROBOT_SPEED_BONUS_L5: f64 = 2.4;
/// worker-robots-storage 1..3: +1 cargo each, on top of the base 1.
pub const WORKER_ROBOT_CARGO_L3: f64 = 4.0;
/// Flight energy per tile (`energy_per_move`, charged per distance).
pub const ROBOT_ENERGY_PER_TILE_J: f64 = 5_000.0;
/// Vanilla logistic robot airborne drain: `energy_per_tick = 0.05 kJ` (50 J/tick
/// at 60 ticks/s = 3 kW per airborne robot).
pub const ROBOT_ENERGY_PER_TICK_J: f64 = 50.0;
pub const ROBOT_AIRBORNE_DRAIN_W: f64 = ROBOT_ENERGY_PER_TICK_J * 60.0;
pub const ROBOT_BATTERY_J: f64 = 1_500_000.0;
/// Roboport constant draw.
pub const ROBOPORT_BASE_POWER_W: f64 = 50_000.0;
/// Empirical charging capacity per roboport in Factorio 2.1.25:
/// 4 pads x 500 kW = 2.0 MW (verified by 06_roboport_charging peak 2.050 MW = 2.0 MW + 50 kW idle).
pub const ROBOPORT_CHARGING_CAPACITY_W: f64 = 2_000_000.0;
pub const ROBOPORT_CHARGING_PADS: f64 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RobotParams {
    /// Flight speed including research; default 3.0 * 3.4 = 10.2 tiles/s.
    pub speed_tiles_per_s: f64,
    /// Items per trip; default 4 (cargo size 3 research levels).
    pub cargo_items: f64,
    pub energy_per_tile_j: f64,
    pub battery_j: f64,
    /// Fixed per-trip handling time (chest pickup/drop pauses).
    pub handling_s: f64,
}

impl Default for RobotParams {
    fn default() -> Self {
        RobotParams {
            speed_tiles_per_s: ROBOT_BASE_SPEED_TILES_PER_S * (1.0 + WORKER_ROBOT_SPEED_BONUS_L5),
            cargo_items: WORKER_ROBOT_CARGO_L3,
            energy_per_tile_j: ROBOT_ENERGY_PER_TILE_J,
            battery_j: ROBOT_BATTERY_J,
            handling_s: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoboportParams {
    pub base_power_w: f64,
    pub charging_capacity_w: f64,
    pub charging_pads: f64,
}

impl Default for RoboportParams {
    fn default() -> Self {
        RoboportParams {
            base_power_w: ROBOPORT_BASE_POWER_W,
            charging_capacity_w: ROBOPORT_CHARGING_CAPACITY_W,
            charging_pads: ROBOPORT_CHARGING_PADS,
        }
    }
}

/// Robot fleet demand: total items/s flowing through the logistic network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RobotDemand {
    pub items_per_s: f64,
    /// Average loaded leg of a delivery trip, tiles.
    pub loaded_flight_tiles: f64,
    /// Average empty return leg, tiles.
    pub empty_flight_tiles: f64,
}

/// Steady-state robot network report.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RobotNetworkReport {
    pub flight_speed_tiles_per_s: f64,
    pub round_trip_flight_s: f64,
    pub flight_energy_j_per_trip: f64,
    /// Uncongested recharge time per trip.
    pub charge_time_s: f64,
    /// Charge time after congestion scaling (fluid approximation: once
    /// demand exceeds capacity each robot charges `rho`-times slower).
    pub effective_charge_time_s: f64,
    /// Full robot cycle: fly + handle + charge (congestion included).
    pub robot_cycle_s: f64,
    pub items_per_s_per_robot: f64,
    /// What the whole fleet can carry at this cycle time.
    pub fleet_capacity_items_per_s: f64,
    pub demand_items_per_s: f64,
    /// Robots needed to satisfy the demand at this cycle time.
    pub required_robots: f64,
    /// Robots airborne on average.
    pub active_robots: f64,
    /// Robots docked at charging pads on average.
    pub charging_robots: f64,
    /// Total charging power the fleet draws.
    pub charging_demand_w: f64,
    /// Charging demand per roboport.
    pub charging_demand_per_roboport_w: f64,
    /// max(power utilization, pad occupancy) of the charging system.
    pub charging_utilization: f64,
    /// True when charging demand exceeds roboport capacity.
    pub charging_congested: bool,
    /// Unmet demand when the fleet itself is the limiter.
    pub shortfall_items_per_s: f64,
}

/// Analyze one robot network. The congestion model is a deterministic fluid
/// approximation: below saturation (`utilization <= 1`) charging adds its
/// ideal service time; above it, each robot's service slows by the
/// utilization ratio and the shortfall shows up as robots waiting at pads
/// (and, if the fleet is too small, in `shortfall_items_per_s`). The numbers
/// are deliberately simple so they can be replaced by an empirically
/// calibrated curve later.
pub fn analyze_robot_network(
    robot_count: f64,
    roboport_count: f64,
    params: &RobotParams,
    roboports: &RoboportParams,
    demand: &RobotDemand,
) -> RobotNetworkReport {
    let mut report = RobotNetworkReport {
        flight_speed_tiles_per_s: params.speed_tiles_per_s,
        demand_items_per_s: demand.items_per_s,
        ..Default::default()
    };
    if robot_count <= 0.0 || params.cargo_items <= 0.0 || params.speed_tiles_per_s <= 0.0 {
        return report; // no fleet, no logistics
    }
    let distance = (demand.loaded_flight_tiles + demand.empty_flight_tiles).max(0.0);
    let flight_time_s = distance / params.speed_tiles_per_s;
    report.round_trip_flight_s = flight_time_s + params.handling_s;
    report.flight_energy_j_per_trip =
        distance * params.energy_per_tile_j + flight_time_s * ROBOT_AIRBORNE_DRAIN_W;
    let pad_power_w = roboports.charging_capacity_w / roboports.charging_pads.max(1.0);
    report.charge_time_s = if pad_power_w > 0.0 {
        report.flight_energy_j_per_trip / pad_power_w
    } else {
        0.0
    };

    // Charging pressure: total power drawn and pads occupied on average.
    let trips_per_s = demand.items_per_s / params.cargo_items;
    report.charging_demand_w = trips_per_s * report.flight_energy_j_per_trip;
    report.charging_demand_per_roboport_w = if roboport_count > 0.0 {
        report.charging_demand_w / roboport_count
    } else {
        f64::INFINITY
    };
    let power_utilization =
        report.charging_demand_w / (roboport_count * roboports.charging_capacity_w).max(1e-9);
    let pad_utilization = (trips_per_s * report.charge_time_s)
        / (roboport_count * roboports.charging_pads).max(1e-9);
    report.charging_utilization = power_utilization.max(pad_utilization).max(0.0);
    report.charging_congested = report.charging_utilization > 1.0;
    // Fluid congestion: above saturation the service rate is the capacity,
    // so each robot's charge time stretches by the utilization ratio.
    let congestion_scale = report.charging_utilization.max(1.0);
    report.effective_charge_time_s = report.charge_time_s * congestion_scale;

    report.robot_cycle_s = report.round_trip_flight_s + report.effective_charge_time_s;
    report.items_per_s_per_robot = params.cargo_items / report.robot_cycle_s.max(1e-9);
    report.fleet_capacity_items_per_s = robot_count * report.items_per_s_per_robot;
    report.required_robots = demand.items_per_s * report.robot_cycle_s / params.cargo_items;
    report.active_robots = trips_per_s * report.round_trip_flight_s;
    report.charging_robots = trips_per_s * report.effective_charge_time_s;
    report.shortfall_items_per_s =
        (demand.items_per_s - report.fleet_capacity_items_per_s).max(0.0);
    report
}

// ---------------------------------------------------------------------------
// Inserters, belts, trains
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InserterKind {
    Standard,
    LongHanded,
    Fast,
    Bulk,
}

impl InserterKind {
    /// Rotation speed per tick (180-degree swing takes `1 / speed` ticks).
    pub fn rotation_speed(self) -> f64 {
        match self {
            InserterKind::Standard => 0.014,
            InserterKind::LongHanded => 0.02,
            InserterKind::Fast => 0.04,
            InserterKind::Bulk => 0.04,
        }
    }

    /// Constant idle drain.
    pub fn drain_watts(self) -> f64 {
        match self {
            InserterKind::Standard => 400.0,
            InserterKind::LongHanded => 400.0,
            InserterKind::Fast => 500.0,
            InserterKind::Bulk => 1_000.0,
        }
    }
}

/// inserter-capacity-bonus 7: regular inserters get +1 stack at levels 2 and 7.
pub fn standard_inserter_stack() -> f64 {
    1.0 + 2.0
}
/// Bulk inserter: base 2, +10 across the bonus research line.
pub fn bulk_inserter_stack() -> f64 {
    2.0 + 10.0
}

/// Inserter throughput bound: `stack` items per 180-degree swing.
/// `overhead_ticks` adds per-swing pickup/drop overhead (0 gives the pure
/// rotation bound; the in-game chest-to-chest rates are a few percent lower).
pub fn inserter_items_per_s(kind: InserterKind, stack: f64, overhead_ticks: f64) -> f64 {
    let cycle_ticks = 1.0 / kind.rotation_speed() + overhead_ticks.max(0.0);
    stack * 60.0 / cycle_ticks
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BeltKind {
    Yellow,
    Red,
    Blue,
}

/// Items per tile of belt (4 per lane, 2 lanes).
pub const BELT_ITEMS_PER_TILE: f64 = 8.0;

impl BeltKind {
    /// Belt speed in tiles/s (0.03125 / 0.0625 / 0.09375 tiles per tick).
    pub fn speed_tiles_per_s(self) -> f64 {
        match self {
            BeltKind::Yellow => 0.03125 * 60.0,
            BeltKind::Red => 0.0625 * 60.0,
            BeltKind::Blue => 0.09375 * 60.0,
        }
    }

    /// Both-lane throughput bound: 15 / 30 / 45 items/s.
    pub fn items_per_s(self) -> f64 {
        self.speed_tiles_per_s() * BELT_ITEMS_PER_TILE
    }
}

/// Locomotive top speed with braking-force 7 research: 1.2 tiles/tick.
pub const TRAIN_MAX_SPEED_TILES_PER_S: f64 = 1.2 * 60.0;
/// Cargo wagon inventory size.
pub const CARGO_WAGON_SLOTS: f64 = 40.0;

/// One "1-2" train line moving a single item type between two stations.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrainLine {
    pub locomotives: f64,
    pub wagons: f64,
    /// Items per cargo slot of the transported item.
    pub stack_size: f64,
    /// One-way distance between stations, tiles.
    pub distance_tiles: f64,
    /// Cruise speed (default the top speed; acceleration is not modeled,
    /// which makes this an upper bound).
    pub speed_tiles_per_s: f64,
    pub load_time_s: f64,
    pub unload_time_s: f64,
}

/// Sustained single-item throughput of one train line (an upper bound:
/// acceleration/deceleration is not modeled).
pub fn train_items_per_s(line: &TrainLine) -> f64 {
    let cargo = line.wagons * CARGO_WAGON_SLOTS * line.stack_size;
    let speed = if line.speed_tiles_per_s > 0.0 { line.speed_tiles_per_s } else { TRAIN_MAX_SPEED_TILES_PER_S };
    let travel_s = 2.0 * line.distance_tiles / speed.max(1e-9);
    let round_trip_s = travel_s + line.load_time_s + line.unload_time_s;
    cargo / round_trip_s.max(1e-9)
}

// ---------------------------------------------------------------------------
// Power breakdown
// ---------------------------------------------------------------------------

/// One production entity's power envelope in the breakdown.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachinePowerEntry {
    /// Active draw at 100% utilization (modules and beacons included).
    pub active_watts: f64,
    /// Constant idle drain.
    pub idle_drain_watts: f64,
    pub utilization: f64,
    pub count: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PowerInputs {
    pub machines: Vec<MachinePowerEntry>,
    /// Beacon count (shared beacons divided out by the caller).
    pub beacon_count: f64,
    pub beacon_watts_each: f64,
    pub roboport_count: f64,
    pub roboport_params: RoboportParams,
    /// Robot charging demand from `analyze_robot_network`.
    pub robot_charging_w: f64,
    /// Sum of all inserter idle drains.
    pub inserter_drain_w: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PowerBreakdown {
    /// Machine + lab active draw, scaled by utilization.
    pub machine_active_w: f64,
    pub machine_idle_drain_w: f64,
    pub beacon_w: f64,
    pub roboport_base_w: f64,
    pub robot_charging_w: f64,
    pub inserter_drain_w: f64,
    pub total_w: f64,
    pub total_gw: f64,
}

/// Assemble the power breakdown: active power scaled by utilization, idle
/// drains, beacons, roboports, and robot charging.
pub fn power_breakdown(inputs: &PowerInputs) -> PowerBreakdown {
    let mut breakdown = PowerBreakdown::default();
    for machine in &inputs.machines {
        let utilization = machine.utilization.clamp(0.0, 1.0);
        breakdown.machine_active_w += machine.count * machine.active_watts * utilization;
        breakdown.machine_idle_drain_w += machine.count * machine.idle_drain_watts;
    }
    breakdown.beacon_w = inputs.beacon_count * inputs.beacon_watts_each;
    breakdown.roboport_base_w = inputs.roboport_count * inputs.roboport_params.base_power_w;
    breakdown.robot_charging_w = inputs.robot_charging_w;
    breakdown.inserter_drain_w = inputs.inserter_drain_w;
    breakdown.total_w = breakdown.machine_active_w
        + breakdown.machine_idle_drain_w
        + breakdown.beacon_w
        + breakdown.roboport_base_w
        + breakdown.robot_charging_w
        + breakdown.inserter_drain_w;
    breakdown.total_gw = breakdown.total_w / 1e9;
    breakdown
}

// ---------------------------------------------------------------------------
// UPS proxy
// ---------------------------------------------------------------------------

/// Empirical UPS weights (milliseconds per tick per feature unit), fitted on real
/// headless Factorio 2.1.25 (build 88022, macOS arm64, M-series, 10 cores).
///
/// Method (`harness/runtime/ups_calib/`, summary in `harness/runtime/ups_calibration.json`):
/// * One isolated workload per save on the same 256x256 lab-tile map with an
///   identical substation grid and EII; `ref` is that map with no workload.
/// * Each save is warmed up for 1800 ticks, every script handler is removed,
///   and it is timed with `factorio --benchmark` (3000 ticks, zero Lua).
/// * Every case is paired with a fresh `ref` run, 3 interleaved rounds;
///   incremental ms/tick = mean(case - ref). `ref` itself is 0.122 +- 0.002 ms.
/// * 26 cases, 500-12000 units each, so every signal is 3-50x the noise floor:
///   active/idle assemblers, swinging/idle/blocked bulk arms, beacons (alone and
///   around machines), express belt loops, flowing/static/underground pipe runs,
///   infinity pipes, passive chests, idle roboports, long- and short-hop robot traffic.
/// * Nonnegative least squares, weighted by 1/sd: R^2 = 0.991, RMSE 0.003 ms.
///
/// Live check (2x2, 4 stamps, includes the harness train/infinity pipes):
/// baseline measured 0.0865 ms/tick, case 12 measured 0.042 ms/tick.
///
/// Features:
/// * `active_machines` / `idle_machines`: utilization-weighted machine and lab counts.
/// * `inserters`: every placed arm (idle and blocked arms still sleep cheaply).
/// * `active_inserters`: busy arm-equivalents needed to move the solved item flow;
///   see [`active_inserter_equivalents`]. It depends only on flow and placed arms.
/// * `beacons`: distinct placed beacons.
/// * `belt_tiles`: belt, underground and splitter tiles.
/// * `fluid_entities`: pipes, pipes-to-ground, pumps and tanks.
/// * `fluid_endpoints`: connected fluidboxes of machines and pumps. A fluid segment
///   costs ~9.6e-6 ms regardless of length and joins ~2 endpoints, so each endpoint
///   carries half a segment. Counting endpoints instead of segments keeps the
///   proxy monotone: merging two segments with an extra pipe never lowers it.
/// * `active_robots`: robots airborne on average.
/// * `requester_chests`: requester and buffer chests (request scanning).
/// * `roboports`, `logistic_chests` (provider/storage; measured ~0), `trains`.
///
/// `trains` is the only uncalibrated weight (no stamp-internal locomotive
/// fixture yet); it is set to one active machine.
pub const DEFAULT_UPS_WEIGHTS_MS: &[(&str, f64)] = &[
    ("active_machines", 4.38e-5),
    ("idle_machines", 1.44e-6),
    ("inserters", 8.6e-7),
    ("active_inserters", 3.30e-5),
    ("beacons", 1.08e-6),
    ("belt_tiles", 8.2e-6),
    ("fluid_entities", 1.6e-7),
    ("fluid_endpoints", 4.8e-6),
    ("active_robots", 1.01e-5),
    ("requester_chests", 7.9e-5),
    ("roboports", 3.6e-6),
    ("logistic_chests", 0.0),
    ("trains", 4.38e-5),
];

/// Busy arm-equivalents for `items_per_s` of arm-handled item flow.
///
/// `arm_capacities` holds each placed arm's items/s at full rotation. Without a
/// routed assignment of flows to arms, the flow is loaded onto the slowest arms
/// first. That is an upper bound on busy arms, and it makes the result
/// nondecreasing under adding any arm: a slower arm takes over flow at a lower
/// rate (more busy equivalents), a faster one is only used after every slower
/// arm is saturated. Flow beyond total capacity saturates at the arm count.
pub fn active_inserter_equivalents(items_per_s: f64, arm_capacities: &[f64]) -> f64 {
    let mut caps: Vec<f64> = arm_capacities.iter().copied().filter(|c| *c > 0.0).collect();
    caps.sort_by(|a, b| a.total_cmp(b));
    let mut left = items_per_s.max(0.0);
    let mut busy = 0.0;
    for cap in caps {
        if left <= 0.0 {
            break;
        }
        let take = left.min(cap);
        busy += take / cap;
        left -= take;
    }
    busy
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpsReport {
    /// Named feature values (counts, rates).
    pub features: Vec<(String, f64)>,
    /// The weights actually applied.
    pub weights: Vec<(String, f64)>,
    /// Weighted sum: modeled milliseconds of UPS per tick.
    pub incremental_ms: f64,
}

/// Combine a feature vector with weights into the UPS proxy.
/// `weights = None` uses `DEFAULT_UPS_WEIGHTS_MS`.
pub fn ups_proxy(
    features: Vec<(String, f64)>,
    weights: Option<&[(String, f64)]>,
) -> UpsReport {
    let weights: Vec<(String, f64)> = weights
        .map(|w| w.to_vec())
        .unwrap_or_else(|| DEFAULT_UPS_WEIGHTS_MS.iter().map(|(k, v)| (k.to_string(), *v)).collect());
    let incremental_ms = weights
        .iter()
        .map(|(name, w)| {
            let value = features.iter().find(|(n, _)| n == name).map(|(_, v)| *v).unwrap_or(0.0);
            w * value
        })
        .sum();
    UpsReport { features, weights, incremental_ms }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} vs {b}");
    }

    #[test]
    fn robot_speed_and_cargo_research() {
        let params = RobotParams::default();
        close(params.speed_tiles_per_s, 3.0 * 3.4);
        close(params.cargo_items, 4.0);
    }

    #[test]
    fn robot_trip_math_is_exact() {
        // 40 tiles loaded + 40 tiles back at 10.2 tiles/s: 7.8431 s of
        // flight, 400 kJ per trip, 0.4 s recharge at 1 MW per pad.
        let params = RobotParams::default();
        let roboports = RoboportParams::default();
        let demand = RobotDemand {
            items_per_s: 100.0,
            loaded_flight_tiles: 40.0,
            empty_flight_tiles: 40.0,
        };
        let report = analyze_robot_network(300.0, 10.0, &params, &roboports, &demand);
        close(report.round_trip_flight_s, 80.0 / 10.2);
        let expected_energy = 80.0 * 5_000.0 + (80.0 / 10.2) * ROBOT_AIRBORNE_DRAIN_W;
        close(report.flight_energy_j_per_trip, expected_energy);
        close(report.charge_time_s, expected_energy / 500_000.0);
        // 25 trips/s * flight energy, 1/10th per roboport against 2 MW cap.
        close(report.charging_demand_w, 25.0 * expected_energy);
        close(report.charging_demand_per_roboport_w, 2.5 * expected_energy);
        close(
            report.charging_utilization,
            (25.0 * expected_energy) / (10.0 * 2_000_000.0),
        );
        assert!(!report.charging_congested);
        close(report.effective_charge_time_s, expected_energy / 500_000.0);
        // Cycle: flight + charge.
        let cycle = 80.0 / 10.2 + expected_energy / 500_000.0;
        close(report.items_per_s_per_robot, 4.0 / cycle);
        close(report.required_robots, 100.0 * cycle / 4.0);
        close(report.active_robots, 25.0 * 80.0 / 10.2);
        close(report.shortfall_items_per_s, 0.0);
    }

    #[test]
    fn charging_congestion_flags_and_scales_service() {
        // 4 roboports for a 10 MW demand: 2.5 MW each against 2 MW capacity (1.25x utilization).
        let params = RobotParams::default();
        let roboports = RoboportParams::default();
        let demand = RobotDemand {
            items_per_s: 100.0,
            loaded_flight_tiles: 40.0,
            empty_flight_tiles: 40.0,
        };
        let report = analyze_robot_network(300.0, 4.0, &params, &roboports, &demand);
        let expected_energy = 80.0 * 5_000.0 + (80.0 / 10.2) * ROBOT_AIRBORNE_DRAIN_W;
        let expected_util = (25.0 * expected_energy) / (4.0 * 2_000_000.0);
        close(report.charging_demand_per_roboport_w, (25.0 * expected_energy) / 4.0);
        assert!(report.charging_congested);
        close(report.charging_utilization, expected_util);
        close(
            report.effective_charge_time_s,
            (expected_energy / 500_000.0) * expected_util,
        );
        assert!(report.items_per_s_per_robot < 4.0 / (80.0 / 10.2 + expected_energy / 500_000.0));
    }

    #[test]
    fn undersized_fleet_reports_shortfall() {
        let params = RobotParams::default();
        let roboports = RoboportParams::default();
        let demand = RobotDemand { items_per_s: 100.0, loaded_flight_tiles: 40.0, empty_flight_tiles: 40.0 };
        let report = analyze_robot_network(10.0, 10.0, &params, &roboports, &demand);
        let expected_energy = 80.0 * 5_000.0 + (80.0 / 10.2) * ROBOT_AIRBORNE_DRAIN_W;
        let capacity = 10.0 * 4.0 / (80.0 / 10.2 + expected_energy / 500_000.0);
        close(report.fleet_capacity_items_per_s, capacity);
        close(report.shortfall_items_per_s, 100.0 - capacity);
    }

    #[test]
    fn belt_capacity_bounds() {
        close(BeltKind::Yellow.items_per_s(), 15.0);
        close(BeltKind::Red.items_per_s(), 30.0);
        close(BeltKind::Blue.items_per_s(), 45.0);
    }

    #[test]
    fn inserter_rotation_bounds() {
        // Regular inserter, stack 3 (capacity bonus 7):
        close(inserter_items_per_s(InserterKind::Standard, 3.0, 0.0), 3.0 * 60.0 / (1.0 / 0.014));
        close(standard_inserter_stack(), 3.0);
        close(bulk_inserter_stack(), 12.0);
        // Bulk inserter, stack 12: 2.4 swings/s.
        close(inserter_items_per_s(InserterKind::Bulk, 12.0, 0.0), 12.0 * 60.0 / 25.0);
        // Fast inserter stack 1: 2.4 items/s rotation bound (the classic
        // chest-to-chest number 2.31/s is this bound minus handling ticks).
        close(inserter_items_per_s(InserterKind::Fast, 1.0, 0.0), 2.4);
    }

    #[test]
    fn one_to_two_train_throughput() {
        // 1 locomotive, 2 wagons, stack-100 plates, 1000 tiles, 72 tiles/s,
        // 10 s load + 10 s unload: 8000 items per 47.78 s round trip.
        let line = TrainLine {
            locomotives: 1.0,
            wagons: 2.0,
            stack_size: 100.0,
            distance_tiles: 1000.0,
            speed_tiles_per_s: TRAIN_MAX_SPEED_TILES_PER_S,
            load_time_s: 10.0,
            unload_time_s: 10.0,
        };
        let round_trip = 2.0 * 1000.0 / 72.0 + 20.0;
        close(train_items_per_s(&line), 2.0 * 40.0 * 100.0 / round_trip);
    }

    #[test]
    fn power_breakdown_adds_every_category() {
        let inputs = PowerInputs {
            machines: vec![
                MachinePowerEntry { active_watts: 1000.0, idle_drain_watts: 10.0, utilization: 0.5, count: 10.0 },
                MachinePowerEntry { active_watts: 100.0, idle_drain_watts: 0.0, utilization: 1.0, count: 5.0 },
            ],
            beacon_count: 4.0,
            beacon_watts_each: 480_000.0,
            roboport_count: 2.0,
            roboport_params: RoboportParams::default(),
            robot_charging_w: 1_000_000.0,
            inserter_drain_w: 50.0,
        };
        let breakdown = power_breakdown(&inputs);
        close(breakdown.machine_active_w, 10.0 * 1000.0 * 0.5 + 5.0 * 100.0);
        close(breakdown.machine_idle_drain_w, 100.0);
        close(breakdown.beacon_w, 4.0 * 480_000.0);
        close(breakdown.roboport_base_w, 100_000.0);
        close(breakdown.robot_charging_w, 1_000_000.0);
        close(breakdown.inserter_drain_w, 50.0);
        close(breakdown.total_w, 5000.0 + 500.0 + 100.0 + 1_920_000.0 + 100_000.0 + 1_000_000.0 + 50.0);
        close(breakdown.total_gw, breakdown.total_w / 1e9);
    }

    #[test]
    fn ups_proxy_is_a_weighted_dot_product() {
        let features = vec![
            ("active_machines".to_string(), 1000.0),
            ("active_robots".to_string(), 100.0),
        ];
        let report = ups_proxy(features, None);
        let expected = 4.38e-5 * 1000.0 + 1.01e-5 * 100.0;
        close(report.incremental_ms, expected);
        // Custom calibrated weights override the defaults.
        let weights = vec![("active_machines".to_string(), 0.002)];
        let report = ups_proxy(vec![("active_machines".to_string(), 100.0)], Some(&weights));
        close(report.incremental_ms, 0.2);
    }

    #[test]
    fn default_ups_weights_are_nonnegative() {
        assert!(DEFAULT_UPS_WEIGHTS_MS.iter().all(|(_, w)| *w >= 0.0 && w.is_finite()));
    }

    #[test]
    fn active_inserters_fill_slowest_arms_and_never_drop_when_arms_are_added() {
        let bulk = inserter_items_per_s(InserterKind::Bulk, bulk_inserter_stack(), 0.0);
        let regular = inserter_items_per_s(InserterKind::Standard, standard_inserter_stack(), 0.0);
        // Homogeneous arms: flow / capacity.
        close(active_inserter_equivalents(57.6, &[bulk; 10]), 2.0);
        // Saturation: never more busy arms than placed arms.
        close(active_inserter_equivalents(1e6, &[bulk; 3]), 3.0);
        // Mixed arms: the slow arm carries flow first.
        close(active_inserter_equivalents(regular + bulk, &[bulk, regular, bulk]), 2.0);
        // Adding any arm, fast or slow, never lowers the estimate.
        let mut arms = vec![bulk; 4];
        let mut last = active_inserter_equivalents(40.0, &arms);
        for extra in [bulk, regular, bulk, regular, regular] {
            arms.push(extra);
            let now = active_inserter_equivalents(40.0, &arms);
            assert!(now >= last - 1e-12, "{now} < {last}");
            last = now;
        }
    }
}
