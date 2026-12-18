// Evaluate a batch of candidate factory layouts.
//
// One threadgroup per candidate; every thread in the group cooperates on the
// candidate's work lists (entity pairs, power checks, beacon links, ...) and the
// partial results are reduced once at the end.
//
// Memory layout (sized for 2240 entities on a 256x256 stamp):
//
// * Entities stay in device memory (unified memory on Apple silicon); nothing
//   proportional to the entity count lives in threadgroup memory.
// * A per-candidate spatial index is built in device scratch: entities are
//   bucketed by top-left tile into 16x16-tile bins (row-major) with a stable
//   counting sort, so each bin lists its entities in global index order
//   (machines, beacons, substations, roboports). Every footprint/supply
//   interaction spans at most one bin, so a 3x3 bin neighbourhood is exact and
//   the pair work drops from O(N^2) to O(N * local density).
// * Occupancy is counted one 64-row band at a time with a 2 KB threadgroup
//   bitset; the row-major bins make each band's entities a contiguous range of
//   the sorted index.
//
// Threadgroup memory: bin table + band bitset + sort/reduction scratch, about
// 3.6 KB regardless of the capacities, leaving room for several resident
// threadgroups per GPU core.
//
// The FOPT_* macros below are supplied by the prelude that src/shader.rs
// generates from the Rust constants in src/types.rs, so the two sides can never
// drift apart. The packed struct layouts mirror src/types.rs field for field;
// the CPU reference in src/cpu_ref.rs is the executable specification for every
// rule implemented here, and the parity suite checks them against each other.
//
// Coordinate system: integer tile grid, a rectangle [x0..x1] x [y0..y1] is
// inclusive on both ends and an entity at (x, y) with footprint (w, h) occupies
// x .. x + w - 1.

#include <metal_stdlib>

using namespace metal;

struct CandidateHeader {
    uint width;
    uint height;
    uint machine_count;
    uint beacon_count;
    uint substation_count;
    uint roboport_count;
    uint machine_offset;
    uint beacon_offset;
    uint substation_offset;
    uint roboport_offset;
    uint entity_offset;
    uint pad0;
};

struct PackedEntity {
    ushort x;
    ushort y;
    ushort kind;
    ushort pad0;
    float base_speed;
    float base_prod;
    float base_power_kw;
    float idle_drain_kw;
    float consumption_bonus;
    float own_speed_bonus;
    uint pad1[2];
};

struct PackedBeacon {
    ushort x;
    ushort y;
    uint pad0;
    float speed_bonus;
    float prod_bonus;
    float consumption_bonus;
    uint pad1;
};

struct PackedSubstation {
    ushort x;
    ushort y;
    uint pad0;
};

struct PackedRoboport {
    ushort x;
    ushort y;
    uint pad0;
};

struct GpuScore {
    uint collision_pairs;
    uint unpowered_count;
    uint roboport_violations;
    uint total_beacon_links;
    uint occupied_tiles;
    uint area_tiles;
    float total_power_kw;
    float total_weighted_speed;
};

// Inclusive tile rectangle.
struct Rect {
    int x0;
    int y0;
    int x1;
    int y1;
};

inline bool rects_overlap(Rect a, Rect b) {
    return a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1;
}

inline Rect rect_grown(Rect r, int by) {
    Rect out = { r.x0 - by, r.y0 - by, r.x1 + by, r.y1 + by };
    return out;
}

inline Rect rect_from(uint x, uint y, int2 size) {
    Rect r = { int(x), int(y), int(x) + size.x - 1, int(y) + size.y - 1 };
    return r;
}

// Footprint per machine kind; keep in sync with EntityKind::footprint in
// src/types.rs.
inline int2 machine_footprint(uint kind) {
    if (kind == FOPT_KIND_OIL_REFINERY) {
        return int2(5, 5);
    }
    return int2(3, 3);
}

// One spatial-index entry: .x packs the anchor (x | y << 16), .y packs the
// entity index (low 16 bits) and the footprint (w << 16 | h << 24).
inline uint2 pack_entry(uint x, uint y, uint index, int2 size) {
    return uint2(x | (y << 16), index | (uint(size.x) << 16) | (uint(size.y) << 24));
}

inline Rect entry_rect(uint2 e) {
    int x = int(e.x & 0xFFFFu);
    int y = int(e.x >> 16);
    int w = int((e.y >> 16) & 0xFFu);
    int h = int(e.y >> 24);
    Rect r = { x, y, x + w - 1, y + h - 1 };
    return r;
}

inline uint entry_index(uint2 e) {
    return e.y & 0xFFFFu;
}

inline uint bin_coord(uint tile) {
    return min(tile >> FOPT_BIN_SHIFT, uint(FOPT_BINS_PER_AXIS - 1));
}

// Start of bin b in the sorted index (bin_end holds exclusive ends).
inline uint bin_begin(threadgroup atomic_uint *bin_end, uint b) {
    return b == 0 ? 0u : atomic_load_explicit(&bin_end[b - 1], memory_order_relaxed);
}

inline uint bin_finish(threadgroup atomic_uint *bin_end, uint b) {
    return atomic_load_explicit(&bin_end[b], memory_order_relaxed);
}

// Loads entity i of the candidate (flattened machine/beacon/substation/roboport
// order) as an index entry.
inline uint2 load_entry(uint i,
                        CandidateHeader h,
                        device const PackedEntity *entities,
                        device const PackedBeacon *beacons,
                        device const PackedSubstation *substations,
                        device const PackedRoboport *roboports) {
    const uint m_end = h.machine_count;
    const uint b_end = m_end + h.beacon_count;
    const uint s_end = b_end + h.substation_count;
    if (i < m_end) {
        PackedEntity e = entities[h.machine_offset + i];
        return pack_entry(e.x, e.y, i, machine_footprint(e.kind));
    } else if (i < b_end) {
        PackedBeacon b = beacons[h.beacon_offset + (i - m_end)];
        return pack_entry(b.x, b.y, i, int2(FOPT_BEACON_SIZE));
    } else if (i < s_end) {
        PackedSubstation s = substations[h.substation_offset + (i - b_end)];
        return pack_entry(s.x, s.y, i, int2(FOPT_SUBSTATION_SIZE));
    }
    PackedRoboport p = roboports[h.roboport_offset + (i - s_end)];
    return pack_entry(p.x, p.y, i, int2(FOPT_ROBOPORT_SIZE));
}

inline uint entry_bin(uint2 e) {
    return bin_coord(e.x >> 16) * FOPT_BINS_PER_AXIS + bin_coord(e.x & 0xFFFFu);
}

// First position in [lo, hi) of the sorted index whose entity index is >= key.
// Bins are sorted by index, so typed sub-ranges (e.g. only beacons) are a
// binary search away.
inline uint lower_bound_index(device const uint2 *index, uint lo, uint hi, uint key) {
    while (lo < hi) {
        uint mid = (lo + hi) >> 1;
        if (entry_index(index[mid]) < key) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    return lo;
}

kernel void eval_batch(
    device const CandidateHeader *candidates [[buffer(0)]],
    device const PackedEntity *entities [[buffer(1)]],
    device const PackedBeacon *beacons [[buffer(2)]],
    device const PackedSubstation *substations [[buffer(3)]],
    device const PackedRoboport *roboports [[buffer(4)]],
    device GpuScore *scores [[buffer(5)]],
    device uint2 *scratch [[buffer(6)]],
    uint cid [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint simd_lane [[thread_index_in_simdgroup]],
    uint simd_id [[simdgroup_index_in_threadgroup]])
{
    const CandidateHeader header = candidates[cid];
    const uint mcount = header.machine_count;
    const uint bcount = header.beacon_count;
    const uint scount = header.substation_count;
    const uint rcount = header.roboport_count;
    const uint n_total = mcount + bcount + scount + rcount;
    const uint b_start = mcount;
    const uint s_start = mcount + bcount;
    const uint r_start = s_start + scount;
    const int width = int(header.width);
    const int height = int(header.height);
    device uint2 *sorted = scratch + header.entity_offset;

    threadgroup atomic_uint tg_bin_end[FOPT_BIN_COUNT];
    threadgroup ushort tg_lane_bin[FOPT_TG_SIZE];
    threadgroup atomic_uint tg_bits[FOPT_BAND_WORDS];
    threadgroup uint tg_red_u[FOPT_SIMD_GROUPS][5];
    threadgroup float tg_red_f[FOPT_SIMD_GROUPS][2];

    // ---- Spatial index: stable counting sort of entities into bins --------
    for (uint b = tid; b < FOPT_BIN_COUNT; b += FOPT_TG_SIZE) {
        atomic_store_explicit(&tg_bin_end[b], 0u, memory_order_relaxed);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < n_total; i += FOPT_TG_SIZE) {
        uint2 e = load_entry(i, header, entities, beacons, substations, roboports);
        atomic_fetch_add_explicit(&tg_bin_end[entry_bin(e)], 1u, memory_order_relaxed);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    // Exclusive scan of the bin counts (one lane; 289 adds is noise next to
    // the rest of the kernel).
    if (tid == 0) {
        uint running = 0;
        for (uint b = 0; b < FOPT_BIN_COUNT; ++b) {
            uint count = atomic_load_explicit(&tg_bin_end[b], memory_order_relaxed);
            atomic_store_explicit(&tg_bin_end[b], running, memory_order_relaxed);
            running += count;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    // Scatter in rounds of one entity per lane. Within a round a lane's rank is
    // the number of lower lanes in the same bin, so each bin receives its
    // entities in global index order: the index is deterministic and every
    // bin is index-sorted.
    for (uint round = 0; round < n_total; round += FOPT_TG_SIZE) {
        const uint i = round + tid;
        uint2 e = uint2(0);
        uint bin = 0xFFFFu;
        if (i < n_total) {
            e = load_entry(i, header, entities, beacons, substations, roboports);
            bin = entry_bin(e);
        }
        tg_lane_bin[tid] = ushort(bin);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        uint rank = 0;
        bool last = true;
        if (i < n_total) {
            for (uint l = 0; l < FOPT_TG_SIZE; ++l) {
                if (uint(tg_lane_bin[l]) == bin) {
                    if (l < tid) {
                        rank += 1;
                    } else if (l > tid) {
                        last = false;
                    }
                }
            }
            uint pos = atomic_load_explicit(&tg_bin_end[bin], memory_order_relaxed) + rank;
            sorted[pos] = e;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (i < n_total && last) {
            atomic_fetch_add_explicit(&tg_bin_end[bin], rank + 1, memory_order_relaxed);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup | mem_flags::mem_device);
    }

    uint collisions = 0;
    uint unpowered = 0;
    uint roboport_violations = 0;
    uint beacon_links = 0;
    float power_kw = 0.0f;
    float weighted_speed = 0.0f;

    // ---- Collisions and power coverage, walking the sorted index ----------
    // Lanes take consecutive sorted entries, so neighbouring lanes probe the
    // same bins. A pair is counted by its lower-index member only.
    for (uint p = tid; p < n_total; p += FOPT_TG_SIZE) {
        const uint2 me = sorted[p];
        const uint my_index = entry_index(me);
        const Rect r = entry_rect(me);
        const uint bx = bin_coord(me.x & 0xFFFFu);
        const uint by = bin_coord(me.x >> 16);
        const uint x_lo = bx > 0 ? bx - 1 : 0u;
        const uint x_hi = min(bx + 1, uint(FOPT_BINS_PER_AXIS - 1));
        const uint y_lo = by > 0 ? by - 1 : 0u;
        const uint y_hi = min(by + 1, uint(FOPT_BINS_PER_AXIS - 1));
        // Substations themselves need no power.
        bool powered = my_index >= s_start && my_index < r_start;
        for (uint ny = y_lo; ny <= y_hi; ++ny) {
            // Bins of one bin row are adjacent in the index: scan the whole
            // 3-bin strip as one range.
            const uint lo = bin_begin(tg_bin_end, ny * FOPT_BINS_PER_AXIS + x_lo);
            const uint hi = bin_finish(tg_bin_end, ny * FOPT_BINS_PER_AXIS + x_hi);
            for (uint q = lo; q < hi; ++q) {
                const uint2 other = sorted[q];
                const uint other_index = entry_index(other);
                const Rect o = entry_rect(other);
                if (other_index > my_index && rects_overlap(r, o)) {
                    collisions += 1;
                }
                // Internal-only substation coverage: only substations whose
                // whole footprint sits inside the candidate supply power.
                if (!powered && other_index >= s_start && other_index < r_start &&
                    o.x1 < width && o.y1 < height &&
                    rects_overlap(rect_grown(o, FOPT_SUBSTATION_SUPPLY_MARGIN), r)) {
                    powered = true;
                }
            }
        }
        if (!powered) {
            unpowered += 1;
        }
    }

    // ---- Beacon influence and machine speed / productivity / power --------
    // Machines are walked in index order; each probes the beacon sub-range of
    // its 3x3 bin neighbourhood.
    for (uint m = tid; m < mcount; m += FOPT_TG_SIZE) {
        const PackedEntity e = entities[header.machine_offset + m];
        const Rect mr = rect_from(e.x, e.y, machine_footprint(e.kind));
        const uint bx = bin_coord(e.x);
        const uint by = bin_coord(e.y);
        const uint x_lo = bx > 0 ? bx - 1 : 0u;
        const uint x_hi = min(bx + 1, uint(FOPT_BINS_PER_AXIS - 1));
        const uint y_lo = by > 0 ? by - 1 : 0u;
        const uint y_hi = min(by + 1, uint(FOPT_BINS_PER_AXIS - 1));
        uint n = 0;
        float speed_sum = 0.0f;
        float prod_sum = 0.0f;
        float consumption_sum = 0.0f;
        for (uint ny = y_lo; ny <= y_hi; ++ny) {
            for (uint nx = x_lo; nx <= x_hi; ++nx) {
                const uint bin = ny * FOPT_BINS_PER_AXIS + nx;
                const uint lo_all = bin_begin(tg_bin_end, bin);
                const uint hi_all = bin_finish(tg_bin_end, bin);
                if (lo_all == hi_all) {
                    continue;
                }
                const uint lo = lower_bound_index(sorted, lo_all, hi_all, b_start);
                for (uint q = lo; q < hi_all; ++q) {
                    const uint2 other = sorted[q];
                    const uint other_index = entry_index(other);
                    if (other_index >= s_start) {
                        break;
                    }
                    if (rects_overlap(rect_grown(entry_rect(other), FOPT_BEACON_SUPPLY_MARGIN), mr)) {
                        const PackedBeacon beacon = beacons[header.beacon_offset + (other_index - b_start)];
                        n += 1;
                        speed_sum += beacon.speed_bonus;
                        prod_sum += beacon.prod_bonus;
                        consumption_sum += beacon.consumption_bonus;
                    }
                }
            }
        }
        float factor = 0.0f;
        if (n > 0) {
            factor = FOPT_BEACON_EFFECTIVITY * (1.0f / precise::sqrt(float(n)));
        }
        float speed_mult = 1.0f + e.own_speed_bonus + factor * speed_sum;
        float prod_bonus = factor * prod_sum;
        // Exact Factorio power model: 20% floor on the consumption multiplier
        // plus the always-on idle drain.
        float consumption_mult = max(FOPT_MIN_POWER_FACTOR,
                                     1.0f + e.consumption_bonus + factor * consumption_sum);
        power_kw += e.base_power_kw * consumption_mult + e.idle_drain_kw;
        weighted_speed += e.base_speed * speed_mult * (1.0f + e.base_prod + prod_bonus);
        beacon_links += n;
    }

    // ---- Occupied tiles: exact union of clipped footprints, one band at a
    // time ------------------------------------------------------------------
    uint occupied = 0;
    for (int band_y0 = 0; band_y0 < height; band_y0 += FOPT_BAND_ROWS) {
        const int band_y1 = min(band_y0 + FOPT_BAND_ROWS, height) - 1;
        for (uint w = tid; w < FOPT_BAND_WORDS; w += FOPT_TG_SIZE) {
            atomic_store_explicit(&tg_bits[w], 0u, memory_order_relaxed);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        // Entities touching the band have anchors in its bin rows or the bin
        // row just above; row-major bins make that one contiguous range.
        const uint row_lo = bin_coord(uint(band_y0)) > 0 ? bin_coord(uint(band_y0)) - 1 : 0u;
        const uint row_hi = bin_coord(uint(band_y1));
        const uint lo = bin_begin(tg_bin_end, row_lo * FOPT_BINS_PER_AXIS);
        const uint hi = bin_finish(tg_bin_end, row_hi * FOPT_BINS_PER_AXIS + FOPT_BINS_PER_AXIS - 1);
        for (uint q = lo + tid; q < hi; q += FOPT_TG_SIZE) {
            const Rect r = entry_rect(sorted[q]);
            const int x0 = max(r.x0, 0);
            const int x1 = min(r.x1, width - 1);
            const int y0 = max(r.y0, band_y0);
            const int y1 = min(r.y1, band_y1);
            if (x0 > x1 || y0 > y1) {
                continue;
            }
            // A footprint row is at most 5 tiles: one or two 32-bit words.
            const uint w0 = uint(x0) >> 5;
            const uint w1 = uint(x1) >> 5;
            const uint lo_bit = uint(x0) & 31u;
            const uint hi_bit = uint(x1) & 31u;
            uint mask0;
            uint mask1 = 0;
            if (w0 == w1) {
                mask0 = (0xFFFFFFFFu >> (31u - hi_bit)) & (0xFFFFFFFFu << lo_bit);
            } else {
                mask0 = 0xFFFFFFFFu << lo_bit;
                mask1 = 0xFFFFFFFFu >> (31u - hi_bit);
            }
            for (int y = y0; y <= y1; ++y) {
                const uint row = uint(y - band_y0) * FOPT_BITSET_ROW_WORDS;
                atomic_fetch_or_explicit(&tg_bits[row + w0], mask0, memory_order_relaxed);
                if (mask1 != 0) {
                    atomic_fetch_or_explicit(&tg_bits[row + w1], mask1, memory_order_relaxed);
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint w = tid; w < FOPT_BAND_WORDS; w += FOPT_TG_SIZE) {
            occupied += popcount(atomic_load_explicit(&tg_bits[w], memory_order_relaxed));
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    // ---- Roboport logistic-zone separation across the 2x2 tiling ----------
    // Pair (i, j) is checked once: for i < j the zone of i is shifted by each of
    // the four tiling offsets and compared with j; a lone roboport only has to
    // clear its own three neighbouring copies. A pair is violating when the
    // zones are closer than FOPT_MIN_LOGISTIC_GAP_TILES empty tiles apart.
    const uint roboport_pairs = rcount * (rcount + 1) / 2;
    for (uint p = tid; p < roboport_pairs; p += FOPT_TG_SIZE) {
        uint i = 0;
        uint rem = p;
        while (rem >= rcount - i) {
            rem -= rcount - i;
            i += 1;
        }
        uint j = i + rem;
        PackedRoboport ri = roboports[header.roboport_offset + i];
        PackedRoboport rj = roboports[header.roboport_offset + j];
        Rect zone_i = rect_grown(rect_from(ri.x, ri.y, int2(FOPT_ROBOPORT_SIZE)),
                                 FOPT_ROBOPORT_LOGISTIC_MARGIN);
        Rect zone_j = rect_grown(rect_from(rj.x, rj.y, int2(FOPT_ROBOPORT_SIZE)),
                                 FOPT_ROBOPORT_LOGISTIC_MARGIN);
        bool violated = false;
        uint offset_count = (i == j) ? 3u : 4u;
        for (uint o = 0; o < offset_count && !violated; ++o) {
            // Offsets in order: (0,0), (W,0), (0,H), (W,H); a roboport compared
            // with itself starts at (W,0).
            uint oi = (i == j) ? o + 1 : o;
            int dx = (oi == 1 || oi == 3) ? width : 0;
            int dy = (oi >= 2) ? height : 0;
            Rect shifted = { zone_i.x0 + dx, zone_i.y0 + dy, zone_i.x1 + dx, zone_i.y1 + dy };
            if (rects_overlap(rect_grown(shifted, FOPT_MIN_LOGISTIC_GAP_TILES), zone_j)) {
                violated = true;
            }
        }
        if (violated) {
            roboport_violations += 1;
        }
    }

    // ---- Reduction: SIMD-group sums, then one lane folds the groups -------
    collisions = simd_sum(collisions);
    unpowered = simd_sum(unpowered);
    roboport_violations = simd_sum(roboport_violations);
    beacon_links = simd_sum(beacon_links);
    occupied = simd_sum(occupied);
    power_kw = simd_sum(power_kw);
    weighted_speed = simd_sum(weighted_speed);
    if (simd_lane == 0) {
        tg_red_u[simd_id][0] = collisions;
        tg_red_u[simd_id][1] = unpowered;
        tg_red_u[simd_id][2] = roboport_violations;
        tg_red_u[simd_id][3] = beacon_links;
        tg_red_u[simd_id][4] = occupied;
        tg_red_f[simd_id][0] = power_kw;
        tg_red_f[simd_id][1] = weighted_speed;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (tid == 0) {
        GpuScore score = { 0, 0, 0, 0, 0, 0, 0.0f, 0.0f };
        for (uint g = 0; g < FOPT_SIMD_GROUPS; ++g) {
            score.collision_pairs += tg_red_u[g][0];
            score.unpowered_count += tg_red_u[g][1];
            score.roboport_violations += tg_red_u[g][2];
            score.total_beacon_links += tg_red_u[g][3];
            score.occupied_tiles += tg_red_u[g][4];
            score.total_power_kw += tg_red_f[g][0];
            score.total_weighted_speed += tg_red_f[g][1];
        }
        score.area_tiles = header.width * header.height;
        scores[cid] = score;
    }
}
