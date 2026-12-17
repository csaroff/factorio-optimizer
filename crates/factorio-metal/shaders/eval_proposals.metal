// Score 16-byte mutations of one shared factory base.
//
// One GPU thread per proposal: no threadgroup cooperation, no barriers, and
// every buffer is bound once from persistent unified memory, so a dispatch is
// a single command buffer with zero allocations.
//
// The FOPT_* macros come from the prelude that src/shader.rs generates from the
// constants in src/proposals.rs. The packed structs mirror src/proposals.rs
// field for field, and cpu_eval_proposal is the executable specification this
// kernel must agree with bit for bit on integers and to 1e-5 relative on
// floats.

#include <metal_stdlib>

using namespace metal;

struct BaseHeader {
    uint width;
    uint height;
    uint area_tiles;
    uint num_recipes;
    uint num_machines;
    uint num_beacons;
    uint num_links;
    uint pad0;
    float base_fixed_power_kw;
    float base_robot_power_kw;
    float base_total_power_kw;
    float base_ups_cost;
    float petrol_demand_per_spm;
    float pad1;
    uint oil_recipe_indices[FOPT_OIL_SLOTS];
    uint pad2;
};

struct BaseRecipe {
    float base_cap;
    float demand_per_spm;
    float prod_multiplier;
    float base_active_power_kw;
};

struct BaseMachine {
    uint recipe_id;
    int base_speed_fixed;
    float base_power_kw;
    float drain_kw;
    int own_prod_fixed;
    int own_speed_fixed;
    int own_power_fixed;
    uint beacon_count;
    int beacon_speed_sum_fixed;
    int beacon_power_sum_fixed;
    float cur_eff_speed;
    float cur_active_power_kw;
    ushort x;
    ushort y;
    uint pad0;
};

struct Proposal {
    uint kind;
    uint a;
    uint b;
    uint param;
};

struct ProposalScore {
    float spm;
    float power_gw;
    float spm_per_1000_tiles;
    float spm_per_gw;
    float spm_per_ms;
    uint bottleneck_recipe_id;
    uint flags;
    uint pad0;
};

// The nine oil chain capacities, kept as named registers so nothing spills.
struct OilCaps {
    float adv;
    float basic;
    float hc;
    float lc;
    float sfh;
    float sfl;
    float sfp;
    float lube;
    float lab;
};

inline float fopt_fixed_to_f32(int value) {
    return float(value) * FOPT_INV_FIXED_SCALE;
}

inline float fopt_beacon_factor(uint count, device const float *lookup) {
    if (count == 0) {
        return 0.0f;
    }
    uint index = min(count - 1, uint(FOPT_BEACON_LOOKUP_ENTRIES - 1));
    return FOPT_PROP_BEACON_EFFECTIVITY * lookup[index];
}

inline float fopt_speed(BaseMachine m, float factor, float beacon_speed_sum,
                        int own_speed_fixed, int own_prod_fixed) {
    return fopt_fixed_to_f32(m.base_speed_fixed) *
           (1.0f + fopt_fixed_to_f32(own_speed_fixed) + factor * beacon_speed_sum) *
           (1.0f + fopt_fixed_to_f32(own_prod_fixed));
}

inline float fopt_power(BaseMachine m, float factor, float beacon_power_sum,
                        int own_power_fixed, thread uint &flags) {
    float raw = 1.0f + fopt_fixed_to_f32(own_power_fixed) + factor * beacon_power_sum;
    if (raw < FOPT_PROP_MIN_POWER_FACTOR) {
        flags |= FOPT_FLAG_POWER_FLOOR;
    }
    return m.base_power_kw * max(raw, FOPT_PROP_MIN_POWER_FACTOR) + m.drain_kw;
}

// Applies a capacity delta to one recipe: the SPM ratio and the oil chain.
inline void fopt_touch(device const BaseRecipe *recipes,
                       device const float *scale,
                       thread const BaseHeader &h,
                       thread OilCaps &oil,
                       uint recipe,
                       float delta,
                       thread float &min_touched,
                       thread uint &bottleneck_touched) {
    float s = scale[recipe];
    if (s > 0.0f) {
        float ratio = (recipes[recipe].base_cap + delta) * s;
        if (ratio < min_touched) {
            min_touched = ratio;
            bottleneck_touched = recipe;
        }
    }
    float cap = recipes[recipe].base_cap + delta;
    if (h.oil_recipe_indices[FOPT_OIL_ADVANCED] == recipe) {
        oil.adv = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_BASIC] == recipe) {
        oil.basic = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_HEAVY_CRACKING] == recipe) {
        oil.hc = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_LIGHT_CRACKING] == recipe) {
        oil.lc = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_SOLID_HEAVY] == recipe) {
        oil.sfh = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_SOLID_LIGHT] == recipe) {
        oil.sfl = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_SOLID_PETROLEUM] == recipe) {
        oil.sfp = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_LUBRICANT] == recipe) {
        oil.lube = cap;
    }
    if (h.oil_recipe_indices[FOPT_OIL_LAB] == recipe) {
        oil.lab = cap;
    }
}

inline float fopt_oil_demand(device const BaseRecipe *recipes, thread const BaseHeader &h, uint slot) {
    uint index = h.oil_recipe_indices[slot];
    return index == FOPT_NO_RECIPE ? 0.0f : recipes[index].demand_per_spm;
}

// Records an oil balance as a candidate bottleneck.
inline void fopt_apply_oil_limit(float limit, uint recipe, thread float &min_ratio,
                                 thread uint &bottleneck, thread uint &flags) {
    if (limit < min_ratio) {
        min_ratio = limit;
        bottleneck = recipe;
        flags |= FOPT_FLAG_OIL_LIMITED;
        if (limit <= 0.0f) {
            flags |= FOPT_FLAG_OIL_JAM;
        }
    }
}

// Closed-form heavy -> light -> petroleum balance with no voiding. Mirrors
// CompiledGpuBase::oil_limits.
inline void fopt_oil_limits(device const BaseRecipe *recipes, thread const BaseHeader &h,
                            thread OilCaps &oil, thread float &min_ratio,
                            thread uint &bottleneck, thread uint &flags) {
    float d_adv = fopt_oil_demand(recipes, h, FOPT_OIL_ADVANCED);
    float d_basic = fopt_oil_demand(recipes, h, FOPT_OIL_BASIC);

    // Heavy oil has to be absorbed by cracking, solid fuel or lubricant.
    float heavy_per_spm = FOPT_ADV_HEAVY * d_adv + FOPT_BASIC_HEAVY * d_basic;
    // Heavy consumed outside cracking (solid fuel + lubricant).
    float outside_cracking = FOPT_SOLID_HEAVY_IN * oil.sfh + FOPT_LUBRICANT_IN * oil.lube;
    if (heavy_per_spm > 0.0f) {
        float sinks = FOPT_HEAVY_CRACK_IN * oil.hc + outside_cracking;
        fopt_apply_oil_limit(sinks / heavy_per_spm, h.oil_recipe_indices[FOPT_OIL_ADVANCED],
                             min_ratio, bottleneck, flags);
    }

    // Light oil from refineries plus from heavy cracking must be absorbed.
    // Exact piecewise root, see CompiledGpuBase::oil_limits.
    float light_per_spm = FOPT_ADV_LIGHT * d_adv + FOPT_BASIC_LIGHT * d_basic;
    if (light_per_spm > 0.0f) {
        float solid_light = FOPT_SOLID_LIGHT_IN * oil.sfl;
        float s_a = (FOPT_LIGHT_CRACK_IN * oil.lc + solid_light + 0.75f * outside_cracking) /
                    (light_per_spm + 0.75f * heavy_per_spm);
        float s_b = (FOPT_LIGHT_CRACK_IN * (oil.lc - oil.hc) + solid_light) / light_per_spm;
        float s_star = heavy_per_spm > 0.0f
                           ? (FOPT_HEAVY_CRACK_IN * oil.hc + outside_cracking) / heavy_per_spm
                           : INFINITY;
        float limit = s_a <= s_star ? s_a : s_b;
        fopt_apply_oil_limit(limit, h.oil_recipe_indices[FOPT_OIL_HEAVY_CRACKING], min_ratio,
                             bottleneck, flags);
    }

    // Petroleum must cover the factory and the petroleum solid fuel plants.
    float petrol_per_spm = FOPT_ADV_PETROLEUM * d_adv + FOPT_BASIC_PETROLEUM * d_basic;
    float deficit = h.petrol_demand_per_spm - petrol_per_spm;
    bool has_source = oil.adv > 0.0f || oil.basic > 0.0f || oil.lc > 0.0f;
    if (deficit > 0.0f && has_source) {
        float surplus = FOPT_LIGHT_CRACK_OUT * (oil.lc - oil.sfp);
        fopt_apply_oil_limit(max(surplus / deficit, 0.0f),
                             h.oil_recipe_indices[FOPT_OIL_LIGHT_CRACKING], min_ratio,
                             bottleneck, flags);
    }
}

// Binary search of a recipe in a beacon's recipe-sorted machine slice.
inline bool fopt_slice_has_recipe(device const BaseMachine *machines, device const uint *links,
                                 uint start, uint end, uint recipe) {
    uint lo = start;
    uint hi = end;
    while (lo < hi) {
        uint mid = (lo + hi) >> 1;
        if (machines[links[mid]].recipe_id < recipe) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    return lo < end && machines[links[lo]].recipe_id == recipe;
}

kernel void eval_proposals(
    device const BaseHeader *headers [[buffer(0)]],
    device const BaseRecipe *recipes [[buffer(1)]],
    device const BaseMachine *machines [[buffer(2)]],
    device const uint *beacon_offsets [[buffer(3)]],
    device const uint *beacon_machines [[buffer(4)]],
    device const float *beacon_lookup [[buffer(5)]],
    device const Proposal *proposals [[buffer(6)]],
    device ProposalScore *scores [[buffer(7)]],
    device const float *base_ratio [[buffer(8)]],
    device const float *scale [[buffer(9)]],
    device const uint *order [[buffer(10)]],
    constant uint &proposal_count [[buffer(11)]],
    uint gid [[thread_position_in_grid]])
{
    if (gid >= proposal_count) {
        return;
    }

    BaseHeader h = headers[0];
    Proposal p = proposals[gid];

    // Malformed indices fall back to a plain re-evaluation of the base.
    bool valid = true;
    if (p.kind == FOPT_KIND_SWAP_RECIPES) {
        valid = p.a < h.num_machines && p.b < h.num_machines;
    } else if (p.kind == FOPT_KIND_BEACON_DELTA) {
        valid = p.a < h.num_beacons;
    } else if (p.kind == FOPT_KIND_MACHINE_MODULE_SWAP) {
        valid = p.a < h.num_machines;
    }
    uint kind = valid ? p.kind : uint(FOPT_KIND_CACHED_EVAL);

    // Oil chain capacities, seeded from the base.
    OilCaps oil;
    oil.adv = h.oil_recipe_indices[FOPT_OIL_ADVANCED] == FOPT_NO_RECIPE
                  ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_ADVANCED]].base_cap;
    oil.basic = h.oil_recipe_indices[FOPT_OIL_BASIC] == FOPT_NO_RECIPE
                    ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_BASIC]].base_cap;
    oil.hc = h.oil_recipe_indices[FOPT_OIL_HEAVY_CRACKING] == FOPT_NO_RECIPE
                 ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_HEAVY_CRACKING]].base_cap;
    oil.lc = h.oil_recipe_indices[FOPT_OIL_LIGHT_CRACKING] == FOPT_NO_RECIPE
                 ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_LIGHT_CRACKING]].base_cap;
    oil.sfh = h.oil_recipe_indices[FOPT_OIL_SOLID_HEAVY] == FOPT_NO_RECIPE
                  ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_SOLID_HEAVY]].base_cap;
    oil.sfl = h.oil_recipe_indices[FOPT_OIL_SOLID_LIGHT] == FOPT_NO_RECIPE
                  ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_SOLID_LIGHT]].base_cap;
    oil.sfp = h.oil_recipe_indices[FOPT_OIL_SOLID_PETROLEUM] == FOPT_NO_RECIPE
                  ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_SOLID_PETROLEUM]].base_cap;
    oil.lube = h.oil_recipe_indices[FOPT_OIL_LUBRICANT] == FOPT_NO_RECIPE
                   ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_LUBRICANT]].base_cap;
    oil.lab = h.oil_recipe_indices[FOPT_OIL_LAB] == FOPT_NO_RECIPE
                  ? 0.0f : recipes[h.oil_recipe_indices[FOPT_OIL_LAB]].base_cap;

    float min_touched = INFINITY;
    uint bottleneck_touched = FOPT_NO_RECIPE;
    float min_untouched = INFINITY;
    uint bottleneck_untouched = FOPT_NO_RECIPE;
    float power_kw = h.base_total_power_kw;
    uint flags = 0u;

    if (kind == FOPT_KIND_SWAP_RECIPES) {
        BaseMachine ma = machines[p.a];
        BaseMachine mb = machines[p.b];
        uint ra = ma.recipe_id;
        uint rb = mb.recipe_id;
        if (ra != rb) {
            float sa = ma.cur_eff_speed;
            float sb = mb.cur_eff_speed;
            // Sorted by recipe id so the order is independent of the proposal.
            uint r0;
            uint r1;
            float d0;
            float d1;
            if (ra < rb) {
                r0 = ra; d0 = sb - sa;
                r1 = rb; d1 = sa - sb;
            } else {
                r0 = rb; d0 = sa - sb;
                r1 = ra; d1 = sb - sa;
            }
            fopt_touch(recipes, scale, h, oil, r0, d0, min_touched, bottleneck_touched);
            fopt_touch(recipes, scale, h, oil, r1, d1, min_touched, bottleneck_touched);
            for (uint i = 0; i < h.num_recipes; ++i) {
                uint r = order[i];
                if (r == r0 || r == r1) {
                    continue;
                }
                min_untouched = base_ratio[r];
                bottleneck_untouched = r;
                break;
            }
        } else {
            // Same recipe on both machines: nothing moved, but the recipe is
            // still "touched" for the untouched scan.
            for (uint i = 0; i < h.num_recipes; ++i) {
                uint r = order[i];
                if (r == ra) {
                    continue;
                }
                min_untouched = base_ratio[r];
                bottleneck_untouched = r;
                break;
            }
        }
    } else if (kind == FOPT_KIND_BEACON_DELTA) {
        uint beacon = p.a;
        int delta_count = int(p.b);
        int delta_speed = int(short(p.param & 0xffffu));
        int delta_power = int(short((p.param >> 16) & 0xffffu));
        uint start = beacon_offsets[beacon];
        uint end = beacon_offsets[beacon + 1];

        // Walk the slice in recipe runs (it is sorted by recipe).
        uint index = start;
        while (index < end) {
            uint recipe = machines[beacon_machines[index]].recipe_id;
            float speed_run = 0.0f;
            while (index < end && machines[beacon_machines[index]].recipe_id == recipe) {
                BaseMachine m = machines[beacon_machines[index]];
                uint new_count = uint(max(int(m.beacon_count) + delta_count, 0));
                float new_speed_sum = fopt_fixed_to_f32(m.beacon_speed_sum_fixed + delta_speed);
                float new_power_sum = fopt_fixed_to_f32(m.beacon_power_sum_fixed + delta_power);
                float factor = fopt_beacon_factor(new_count, beacon_lookup);
                float speed = fopt_speed(m, factor, new_speed_sum, m.own_speed_fixed,
                                         m.own_prod_fixed);
                float power = fopt_power(m, factor, new_power_sum, m.own_power_fixed, flags);
                speed_run += speed - m.cur_eff_speed;
                power_kw += power - m.cur_active_power_kw;
                index += 1;
            }
            fopt_touch(recipes, scale, h, oil, recipe, speed_run, min_touched,
                       bottleneck_touched);
        }
        for (uint i = 0; i < h.num_recipes; ++i) {
            uint r = order[i];
            if (fopt_slice_has_recipe(machines, beacon_machines, start, end, r)) {
                continue;
            }
            min_untouched = base_ratio[r];
            bottleneck_untouched = r;
            break;
        }
    } else if (kind == FOPT_KIND_MACHINE_MODULE_SWAP) {
        BaseMachine m = machines[p.a];
        int new_speed = int(short(p.b & 0xffffu));
        int new_prod = int(short((p.b >> 16) & 0xffffu));
        int new_power = int(p.param);
        float factor = fopt_beacon_factor(m.beacon_count, beacon_lookup);
        float speed_sum = fopt_fixed_to_f32(m.beacon_speed_sum_fixed);
        float power_sum = fopt_fixed_to_f32(m.beacon_power_sum_fixed);
        float speed = fopt_speed(m, factor, speed_sum, new_speed, new_prod);
        float power = fopt_power(m, factor, power_sum, new_power, flags);
        power_kw += power - m.cur_active_power_kw;
        uint recipe = m.recipe_id;
        fopt_touch(recipes, scale, h, oil, recipe, speed - m.cur_eff_speed, min_touched,
                   bottleneck_touched);
        for (uint i = 0; i < h.num_recipes; ++i) {
            uint r = order[i];
            if (r == recipe) {
                continue;
            }
            min_untouched = base_ratio[r];
            bottleneck_untouched = r;
            break;
        }
    } else {
        for (uint i = 0; i < h.num_recipes; ++i) {
            uint r = order[i];
            min_untouched = base_ratio[r];
            bottleneck_untouched = r;
            break;
        }
    }

    // Combine the touched and untouched minima (touched wins exact ties).
    float spm = min_touched;
    uint bottleneck = bottleneck_touched;
    if (min_untouched < spm) {
        spm = min_untouched;
        bottleneck = bottleneck_untouched;
    }
    fopt_oil_limits(recipes, h, oil, spm, bottleneck, flags);

    if (!isfinite(spm)) {
        spm = 0.0f;
        bottleneck = FOPT_NO_RECIPE;
        flags |= FOPT_FLAG_NO_DEMAND;
    }

    ProposalScore score;
    score.spm = spm;
    score.power_gw = power_kw * 1e-6f;
    score.spm_per_1000_tiles = spm * 1000.0f / float(max(h.area_tiles, 1u));
    score.spm_per_gw = spm / max(score.power_gw, 1e-9f);
    score.spm_per_ms = spm / max(h.base_ups_cost, 1e-9f);
    score.bottleneck_recipe_id = bottleneck;
    score.flags = flags;
    score.pad0 = 0u;
    scores[gid] = score;
}
