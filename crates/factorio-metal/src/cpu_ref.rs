//! Exact scalar reference implementation.
//!
//! This is the executable specification of every rule the Metal kernel
//! implements, operating on the *identical* packed buffers (see
//! [`crate::types::CandidateBatch`]). The parity suite
//! (`src/tests.rs`) runs both over the same batches and demands bit-exact
//! equality on all integer outputs and `<= 1e-5` relative error on floats, so a
//! GPU bug can never hide behind a second, differently-written model.
//!
//! The rules, in words:
//!
//! 1. **Collisions** - every unordered pair of entities whose footprints share
//!    at least one tile.
//! 2. **Internal power** - a machine, beacon or roboport is powered only by a
//!    substation whose whole footprint lies inside the stamp; its 18x18 supply
//!    box must touch the entity. External power never counts.
//! 3. **Beacon influence** - every beacon whose 9x9 supply box touches a
//!    machine is a link. Only *powered* beacons transmit: for a machine
//!    reached by `n` powered beacons the effect is `effectivity * (1 /
//!    sqrt(n)) * sum(beacon bonuses)`, with `effectivity = 1.5`.
//! 4. **Machine speed** - powered machines only: `base_speed * max(0.20, 1 +
//!    own speed + beacon speed) * (1 + own productivity + beacon
//!    productivity)`.
//! 5. **Power** - a full-duty upper bound over powered entities only: each
//!    machine draws `base * max(0.20, 1 + own consumption + beacon
//!    consumption) + idle drain`, each beacon 480 kW, each roboport its 50 kW
//!    base draw (robot charging is not modelled).
//! 6. **Roboport separation** - `factorio_layout`'s rule: logistic zones of
//!    neighbouring stamp copies must be at least one empty tile apart; zones
//!    within one stamp may overlap. Every violating tiling shift counts once.
//! 7. **Occupancy** - tiles of the stamp covered by at least one footprint.
//!
//! This reference deliberately stays brute force (O(N^2) pair scans) so it
//! shares nothing with the kernel's spatial index beyond the rules themselves.

use crate::types::{
    CandidateBatch, GpuScore, Rect, BEACON_EFFECTIVITY, BEACON_POWER_KW, BITSET_ROW_WORDS,
    MAX_HEIGHT, MIN_LOGISTIC_GAP_TILES, MIN_POWER_FACTOR, MIN_SPEED_FACTOR,
    ROBOPORT_LOGISTIC_MARGIN, ROBOPORT_POWER_KW, SUBSTATION_SUPPLY_MARGIN,
};

/// Evaluates every candidate of `batch` on the CPU.
pub fn evaluate_cpu(batch: &CandidateBatch) -> Vec<GpuScore> {
    (0..batch.len()).map(|candidate| evaluate_candidate(batch, candidate)).collect()
}

/// Evaluates a single candidate on the CPU.
pub fn evaluate_candidate(batch: &CandidateBatch, candidate: usize) -> GpuScore {
    let header = *batch.header(candidate);
    let width = header.width as i32;
    let height = header.height as i32;
    let machines = header.machine_count as usize;
    let beacons = header.beacon_count as usize;
    let substations = header.substation_count as usize;
    let roboports = header.roboport_count as usize;
    let total = machines + beacons + substations + roboports;

    // Flatten the four arrays into one indexed entity list, in the same order
    // the kernel numbers its entities.
    let mut rects = Vec::with_capacity(total);
    let mut needs_power = Vec::with_capacity(total);
    for slot in 0..machines {
        rects.push(batch.machine(candidate, slot).rect());
        needs_power.push(true);
    }
    for slot in 0..beacons {
        rects.push(batch.beacon(candidate, slot).rect());
        needs_power.push(true);
    }
    for slot in 0..substations {
        rects.push(batch.substation(candidate, slot).rect());
        needs_power.push(false);
    }
    for slot in 0..roboports {
        rects.push(batch.roboport(candidate, slot).rect());
        needs_power.push(true);
    }

    // 1. Exact entity-pair collisions.
    let mut collision_pairs = 0u32;
    for i in 0..total {
        for j in (i + 1)..total {
            if rects[i].overlaps(rects[j]) {
                collision_pairs += 1;
            }
        }
    }

    // 2. Internal-only substation coverage.
    let substation_start = machines + beacons;
    let roboport_start = substation_start + substations;
    let mut unpowered_count = 0u32;
    let mut self_powered = vec![true; total];
    let mut total_power_kw = 0.0f32;
    for entity in 0..total {
        if !needs_power[entity] {
            continue;
        }
        let target = rects[entity];
        let mut powered = false;
        for slot in substation_start..substation_start + substations {
            let supply = rects[slot];
            // Only substations fully inside the stamp may supply power.
            if supply.x1 >= width || supply.y1 >= height {
                continue;
            }
            if supply.grown(SUBSTATION_SUPPLY_MARGIN).overlaps(target) {
                powered = true;
                break;
            }
        }
        if !powered {
            unpowered_count += 1;
        } else if entity >= roboport_start {
            total_power_kw += ROBOPORT_POWER_KW;
        } else if entity >= machines {
            total_power_kw += BEACON_POWER_KW;
        }
        self_powered[entity] = powered;
    }
    let powered = self_powered;

    // 3 + 4. Beacon influence, machine speed / productivity / power.
    let mut total_beacon_links = 0u32;
    let mut total_weighted_speed = 0.0f32;
    for slot in 0..machines {
        let machine = *batch.machine(candidate, slot);
        let machine_rect = rects[slot];
        let mut affecting = 0u32;
        let mut speed_sum = 0.0f32;
        let mut prod_sum = 0.0f32;
        let mut consumption_sum = 0.0f32;
        for beacon_slot in 0..beacons {
            let beacon = *batch.beacon(candidate, beacon_slot);
            if beacon.supply_rect().overlaps(machine_rect) {
                total_beacon_links += 1;
                if !powered[machines + beacon_slot] {
                    continue;
                }
                affecting += 1;
                speed_sum += beacon.speed_bonus;
                prod_sum += beacon.prod_bonus;
                consumption_sum += beacon.consumption_bonus;
            }
        }
        if !powered[slot] {
            continue;
        }
        let factor = if affecting > 0 {
            BEACON_EFFECTIVITY * (1.0f32 / (affecting as f32).sqrt())
        } else {
            0.0
        };
        let speed_multiplier = (1.0 + machine.own_speed_bonus + factor * speed_sum).max(MIN_SPEED_FACTOR);
        let prod_bonus = factor * prod_sum;
        let consumption_multiplier = (1.0 + machine.consumption_bonus + factor * consumption_sum)
            .max(MIN_POWER_FACTOR);
        total_power_kw += machine.base_power_kw * consumption_multiplier + machine.idle_drain_kw;
        total_weighted_speed +=
            machine.base_speed * speed_multiplier * (1.0 + machine.base_prod + prod_bonus);
    }

    // 5. Roboport logistic-zone separation across the 2x2 tiling, counted like
    //    `factorio_layout::report::zone_pair_violations` over every ordered
    //    pair: the neighbouring copies of the stamp sit at the 8 shifts
    //    (+-W, 0), (0, +-H), (+-W, +-H); a roboport meets its own copies at 4
    //    of them (the other 4 are the same pairs seen from the other side).
    //    The base copy (0, 0) is never checked: one stamp is one bot network.
    let mut roboport_violations = 0u32;
    let neighbour_shifts = [
        (width, 0),
        (0, height),
        (width, height),
        (-width, height),
        (-width, 0),
        (0, -height),
        (-width, -height),
        (width, -height),
    ];
    for i in 0..roboports {
        for j in i..roboports {
            let zone_i = rects[roboport_start + i].grown(ROBOPORT_LOGISTIC_MARGIN);
            let zone_j = rects[roboport_start + j].grown(ROBOPORT_LOGISTIC_MARGIN);
            let shifts = if i == j { &neighbour_shifts[..4] } else { &neighbour_shifts[..] };
            for &(dx, dy) in shifts {
                let shifted = Rect {
                    x0: zone_i.x0 + dx,
                    y0: zone_i.y0 + dy,
                    x1: zone_i.x1 + dx,
                    y1: zone_i.y1 + dy,
                };
                if shifted.grown(MIN_LOGISTIC_GAP_TILES).overlaps(zone_j) {
                    roboport_violations += 1;
                }
            }
        }
    }

    // 6. Occupied tiles: union of the footprints clipped to the stamp.
    let mut bitset = vec![0u32; BITSET_ROW_WORDS * MAX_HEIGHT as usize];
    for entity in &rects {
        if let Some(clipped) = entity.clipped(width, height) {
            for y in clipped.y0..=clipped.y1 {
                for x in clipped.x0..=clipped.x1 {
                    let word = y as usize * BITSET_ROW_WORDS + x as usize / 32;
                    bitset[word] |= 1 << (x % 32);
                }
            }
        }
    }
    let occupied_tiles: u32 = bitset.iter().map(|word| word.count_ones()).sum();

    GpuScore {
        collision_pairs,
        unpowered_count,
        roboport_violations,
        total_beacon_links,
        occupied_tiles,
        area_tiles: header.area_tiles(),
        total_power_kw,
        total_weighted_speed,
    }
}
