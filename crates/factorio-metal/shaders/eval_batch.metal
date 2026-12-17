// Evaluate a batch of candidate factory layouts.
//
// One threadgroup per candidate; every thread in the group cooperates on the
// candidate's work lists (entity pairs, power checks, beacon links, ...) and the
// partial results are reduced once at the end.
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
    uint pad0;
    uint pad1;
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
    uint pad1[3];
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

kernel void eval_batch(
    device const CandidateHeader *candidates [[buffer(0)]],
    device const PackedEntity *entities [[buffer(1)]],
    device const PackedBeacon *beacons [[buffer(2)]],
    device const PackedSubstation *substations [[buffer(3)]],
    device const PackedRoboport *roboports [[buffer(4)]],
    device GpuScore *scores [[buffer(5)]],
    uint cid [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]])
{
    const CandidateHeader header = candidates[cid];
    const uint mbase = cid * FOPT_MAX_MACHINES;
    const uint bbase = cid * FOPT_MAX_BEACONS;
    const uint sbase = cid * FOPT_MAX_SUBSTATIONS;
    const uint rbase = cid * FOPT_MAX_ROBOPORTS;

    const uint mcount = header.machine_count;
    const uint bcount = header.beacon_count;
    const uint scount = header.substation_count;
    const uint rcount = header.roboport_count;
    const uint n_total = mcount + bcount + scount + rcount;
    const int width = int(header.width);
    const int height = int(header.height);

    threadgroup Rect tg_rects[FOPT_MAX_ENTITIES];
    threadgroup uchar tg_needs_power[FOPT_MAX_ENTITIES];
    threadgroup Rect tg_beacon_supply[FOPT_MAX_BEACONS];
    threadgroup Rect tg_substation_supply[FOPT_MAX_SUBSTATIONS];
    threadgroup uchar tg_substation_internal[FOPT_MAX_SUBSTATIONS];
    threadgroup atomic_uint tg_bits[FOPT_BITSET_WORDS];
    threadgroup uint tg_red_u[5][FOPT_TG_SIZE];
    threadgroup float tg_red_f[2][FOPT_TG_SIZE];

    // Flatten machines, beacons, substations and roboports into one indexed
    // list so every later phase can treat them uniformly.
    for (uint i = tid; i < n_total; i += FOPT_TG_SIZE) {
        Rect r = { 0, 0, 0, 0 };
        bool needs_power = true;
        if (i < mcount) {
            PackedEntity e = entities[mbase + i];
            r = rect_from(e.x, e.y, machine_footprint(e.kind));
        } else if (i < mcount + bcount) {
            PackedBeacon b = beacons[bbase + (i - mcount)];
            r = rect_from(b.x, b.y, int2(FOPT_BEACON_SIZE));
        } else if (i < mcount + bcount + scount) {
            PackedSubstation s = substations[sbase + (i - mcount - bcount)];
            r = rect_from(s.x, s.y, int2(FOPT_SUBSTATION_SIZE));
            needs_power = false;
        } else {
            PackedRoboport p = roboports[rbase + (i - mcount - bcount - scount)];
            r = rect_from(p.x, p.y, int2(FOPT_ROBOPORT_SIZE));
        }
        tg_rects[i] = r;
        tg_needs_power[i] = needs_power ? uchar(1) : uchar(0);
    }
    // Supply boxes are recomputed by every thread in the inner loops otherwise.
    for (uint b = tid; b < bcount; b += FOPT_TG_SIZE) {
        PackedBeacon beacon = beacons[bbase + b];
        tg_beacon_supply[b] = rect_grown(rect_from(beacon.x, beacon.y, int2(FOPT_BEACON_SIZE)),
                                        FOPT_BEACON_SUPPLY_MARGIN);
    }
    for (uint s = tid; s < scount; s += FOPT_TG_SIZE) {
        PackedSubstation sub = substations[sbase + s];
        Rect sr = rect_from(sub.x, sub.y, int2(FOPT_SUBSTATION_SIZE));
        tg_substation_supply[s] = rect_grown(sr, FOPT_SUBSTATION_SUPPLY_MARGIN);
        // Only substations fully inside the stamp may supply power.
        tg_substation_internal[s] = (sr.x1 < width && sr.y1 < height) ? uchar(1) : uchar(0);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    uint collisions = 0;
    uint unpowered = 0;
    uint roboport_violations = 0;
    uint beacon_links = 0;
    float power_kw = 0.0f;
    float weighted_speed = 0.0f;

    // Exact entity-pair collisions: every unordered pair whose footprints share
    // at least one tile. Row i holds n_total - 1 - i pairs, so rows are paired
    // up from both ends (i with n_total - 1 - i) to keep the work per thread
    // even instead of piling it onto the lowest lanes.
    for (uint k = tid; k < (n_total + 1) / 2; k += FOPT_TG_SIZE) {
        const uint rows[2] = { k, n_total - 1 - k };
        for (uint which = 0; which < 2; ++which) {
            uint i = rows[which];
            if (which == 1 && i == k) {
                continue; // odd entity count: the middle row was already done
            }
            Rect a = tg_rects[i];
            for (uint j = i + 1; j < n_total; ++j) {
                if (rects_overlap(a, tg_rects[j])) {
                    collisions += 1;
                }
            }
        }
    }

    // Internal-only substation coverage. A substation only supplies power when
    // its whole footprint sits inside the candidate; external power never
    // counts.
    for (uint e = tid; e < n_total; e += FOPT_TG_SIZE) {
        if (tg_needs_power[e] == uchar(0)) {
            continue;
        }
        Rect r = tg_rects[e];
        bool powered = false;
        for (uint s = 0; s < scount && !powered; ++s) {
            if (tg_substation_internal[s] == uchar(0)) {
                continue;
            }
            if (rects_overlap(tg_substation_supply[s], r)) {
                powered = true;
            }
        }
        if (!powered) {
            unpowered += 1;
        }
    }

    // Beacon influence and the resulting machine speed / productivity / power.
    for (uint m = tid; m < mcount; m += FOPT_TG_SIZE) {
        PackedEntity e = entities[mbase + m];
        Rect mr = tg_rects[m];
        uint n = 0;
        float speed_sum = 0.0f;
        float prod_sum = 0.0f;
        float consumption_sum = 0.0f;
        for (uint b = 0; b < bcount; ++b) {
            if (rects_overlap(tg_beacon_supply[b], mr)) {
                PackedBeacon beacon = beacons[bbase + b];
                n += 1;
                speed_sum += beacon.speed_bonus;
                prod_sum += beacon.prod_bonus;
                consumption_sum += beacon.consumption_bonus;
            }
        }
        float factor = 0.0f;
        if (n > 0) {
            factor = FOPT_BEACON_EFFECTIVITY * (1.0f / precise::sqrt(float(n)));
        }
        float speed_mult = 1.0f + factor * speed_sum;
        float prod_bonus = factor * prod_sum;
        // Exact Factorio power model: 20% floor on the consumption multiplier
        // plus the always-on idle drain.
        float consumption_mult = max(FOPT_MIN_POWER_FACTOR,
                                     1.0f + e.consumption_bonus + factor * consumption_sum);
        power_kw += e.base_power_kw * consumption_mult + e.idle_drain_kw;
        weighted_speed += e.base_speed * speed_mult * (1.0f + e.base_prod + prod_bonus);
        beacon_links += n;
    }

    // Occupied tiles: exact union of every footprint clipped to the candidate
    // rectangle, via a shared tile bitset.
    const uint bits_words = (header.height * FOPT_MAX_WIDTH + 31) / 32;
    for (uint w = tid; w < bits_words; w += FOPT_TG_SIZE) {
        atomic_store_explicit(&tg_bits[w], 0u, memory_order_relaxed);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint e = tid; e < n_total; e += FOPT_TG_SIZE) {
        Rect r = tg_rects[e];
        int x0 = max(r.x0, 0);
        int y0 = max(r.y0, 0);
        int x1 = min(r.x1, width - 1);
        int y1 = min(r.y1, height - 1);
        for (int y = y0; y <= y1; ++y) {
            for (int x = x0; x <= x1; ++x) {
                uint bit = uint(y) * FOPT_MAX_WIDTH + uint(x);
                atomic_fetch_or_explicit(&tg_bits[bit >> 5], 1u << (bit & 31u),
                                         memory_order_relaxed);
            }
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint occupied = 0;
    for (uint w = tid; w < bits_words; w += FOPT_TG_SIZE) {
        occupied += popcount(atomic_load_explicit(&tg_bits[w], memory_order_relaxed));
    }

    // Roboport logistic-zone separation across the 2x2 tiling of the candidate.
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
        Rect zone_i = rect_grown(tg_rects[mcount + bcount + scount + i],
                                 FOPT_ROBOPORT_LOGISTIC_MARGIN);
        Rect zone_j = rect_grown(tg_rects[mcount + bcount + scount + j],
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

    // Fold every lane's partials: a log2 tree over shared memory keeps the
    // critical path short (one barrier per halving step).
    tg_red_u[0][tid] = collisions;
    tg_red_u[1][tid] = unpowered;
    tg_red_u[2][tid] = roboport_violations;
    tg_red_u[3][tid] = beacon_links;
    tg_red_u[4][tid] = occupied;
    tg_red_f[0][tid] = power_kw;
    tg_red_f[1][tid] = weighted_speed;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint stride = FOPT_TG_SIZE / 2; stride > 0; stride >>= 1) {
        if (tid < stride) {
            tg_red_u[0][tid] += tg_red_u[0][tid + stride];
            tg_red_u[1][tid] += tg_red_u[1][tid + stride];
            tg_red_u[2][tid] += tg_red_u[2][tid + stride];
            tg_red_u[3][tid] += tg_red_u[3][tid + stride];
            tg_red_u[4][tid] += tg_red_u[4][tid + stride];
            tg_red_f[0][tid] += tg_red_f[0][tid + stride];
            tg_red_f[1][tid] += tg_red_f[1][tid + stride];
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    if (tid == 0) {
        GpuScore score;
        score.collision_pairs = tg_red_u[0][0];
        score.unpowered_count = tg_red_u[1][0];
        score.roboport_violations = tg_red_u[2][0];
        score.total_beacon_links = tg_red_u[3][0];
        score.occupied_tiles = tg_red_u[4][0];
        score.area_tiles = header.width * header.height;
        score.total_power_kw = tg_red_f[0][0];
        score.total_weighted_speed = tg_red_f[1][0];
        scores[cid] = score;
    }
}
