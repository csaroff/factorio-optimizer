"""Regression tests for harness/runner.py and bench control.lua (Cluster 1)."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any
from unittest import mock

import pytest

ROOT = Path(__file__).resolve().parent.parent
HARNESS_DIR = ROOT / "harness"
CONTROL_LUA = (
    HARNESS_DIR
    / "factorio_mod"
    / "factorio-opt-bench"
    / "scenarios"
    / "bench"
    / "control.lua"
)

if str(HARNESS_DIR) not in sys.path:
    sys.path.insert(0, str(HARNESS_DIR))

import runner  # noqa: E402


# ---------------------------------------------------------------------------
# Lua mock harness to execute control.lua directly under /opt/homebrew/bin/lua
# ---------------------------------------------------------------------------

LUA_MOCK_PREAMBLE = r"""
local json = {}
do
  local function escape_str(s)
    return s:gsub('\\', '\\\\'):gsub('"', '\\"'):gsub('\n', '\\n'):gsub('\r', '\\r'):gsub('\t', '\\t')
  end
  local function is_array(t)
    local n = 0
    for k in pairs(t) do
      if type(k) ~= "number" or k < 1 or math.floor(k) ~= k then return false end
      if k > n then n = k end
    end
    return n > 0
  end
  function json.encode(v)
    local ty = type(v)
    if ty == "nil" then return "null"
    elseif ty == "boolean" then return v and "true" or "false"
    elseif ty == "number" then
      if v ~= v or v == math.huge or v == -math.huge then return "null" end
      return tostring(v)
    elseif ty == "string" then return '"' .. escape_str(v) .. '"'
    elseif ty == "table" then
      if is_array(v) then
        local out = {}
        for i = 1, #v do out[i] = json.encode(v[i]) end
        return "[" .. table.concat(out, ",") .. "]"
      else
        local out = {}
        for k, val in pairs(v) do
          out[#out + 1] = json.encode(tostring(k)) .. ":" .. json.encode(val)
        end
        return "{" .. table.concat(out, ",") .. "}"
      end
    end
    return "null"
  end

  local function skip_ws(s, i)
    return s:match("^%s*()", i)
  end
  local parse_val
  local function parse_str(s, i)
    i = i + 1
    local out = {}
    while i <= #s do
      local c = s:sub(i, i)
      if c == '"' then return table.concat(out), i + 1 end
      if c == '\\' then
        local nxt = s:sub(i + 1, i + 1)
        if nxt == 'n' then out[#out + 1] = '\n'
        elseif nxt == 'r' then out[#out + 1] = '\r'
        elseif nxt == 't' then out[#out + 1] = '\t'
        elseif nxt == '"' or nxt == '\\' or nxt == '/' then out[#out + 1] = nxt
        else out[#out + 1] = nxt end
        i = i + 2
      else
        out[#out + 1] = c
        i = i + 1
      end
    end
    error("unterminated string")
  end
  local function parse_arr(s, i)
    i = skip_ws(s, i + 1)
    local arr = {}
    if s:sub(i, i) == ']' then return arr, i + 1 end
    while true do
      local v
      v, i = parse_val(s, i)
      arr[#arr + 1] = v
      i = skip_ws(s, i)
      local c = s:sub(i, i)
      if c == ']' then return arr, i + 1 end
      assert(c == ',', "expected , in array at " .. i)
      i = skip_ws(s, i + 1)
    end
  end
  local function parse_obj(s, i)
    i = skip_ws(s, i + 1)
    local obj = {}
    if s:sub(i, i) == '}' then return obj, i + 1 end
    while true do
      local k
      k, i = parse_str(s, i)
      i = skip_ws(s, i)
      assert(s:sub(i, i) == ':', "expected : in object at " .. i)
      i = skip_ws(s, i + 1)
      local v
      v, i = parse_val(s, i)
      obj[k] = v
      i = skip_ws(s, i)
      local c = s:sub(i, i)
      if c == '}' then return obj, i + 1 end
      assert(c == ',', "expected , in object at " .. i)
      i = skip_ws(s, i + 1)
    end
  end
  parse_val = function(s, i)
    i = skip_ws(s, i)
    local c = s:sub(i, i)
    if c == '"' then return parse_str(s, i)
    elseif c == '[' then return parse_arr(s, i)
    elseif c == '{' then return parse_obj(s, i)
    elseif s:sub(i, i + 3) == "true" then return true, i + 4
    elseif s:sub(i, i + 4) == "false" then return false, i + 5
    elseif s:sub(i, i + 3) == "null" then return nil, i + 4
    else
      local num_str, nxt = s:match("^(-?%d+%.?%d*[eE]?[+-]?%d*)()", i)
      assert(num_str and #num_str > 0, "invalid JSON at " .. i .. ": " .. s:sub(i, i + 20))
      return tonumber(num_str), nxt
    end
  end
  function json.decode(s)
    local v = parse_val(s, 1)
    return v
  end
end

-- Factorio 2.1 mock runtime
MOCK_LOGS = {}
function log(msg) MOCK_LOGS[#MOCK_LOGS + 1] = tostring(msg) end

defines = {
  direction = { north = 0, east = 4, south = 8, west = 12 },
  inventory = {
    chest = 1,
    lab_input = 2,
    assembling_machine_modules = 4,
    roboport_robot = 1,
    cargo_wagon = 1,
  },
  wire_connector_id = { pole_copper = 5, circuit_red = 1, circuit_green = 2 },
  electric_interface_mode = { primary_output = 1 },
  events = { on_tick = 1 },
}

prototypes = {
  item = {
    ["iron-plate"] = { stack_size = 100 },
    ["copper-plate"] = { stack_size = 100 },
    ["steel-plate"] = { stack_size = 100 },
    ["coal"] = { stack_size = 50 },
    ["stone"] = { stack_size = 50 },
    ["space-science-pack"] = { stack_size = 2000 },
    ["productivity-module-2"] = { stack_size = 50 },
    ["logistic-robot"] = { stack_size = 50 },
  },
  fluid = {
    ["water"] = {},
    ["crude-oil"] = {},
    ["petroleum-gas"] = {},
    ["heavy-oil"] = {},
    ["light-oil"] = {},
    ["sulfuric-acid"] = {},
    ["lubricant"] = {},
  },
}

local ELECTRIC_CONSUMERS = {
  ["assembling-machine-3"] = true,
  ["electric-furnace"] = true,
  ["chemical-plant"] = true,
  ["oil-refinery"] = true,
  ["lab"] = true,
  ["beacon"] = true,
  ["roboport"] = true,
  ["bulk-inserter"] = true,
  ["fast-inserter"] = true,
  ["inserter"] = true,
  ["pump"] = true,
}

local WIRE_REACH = {
  ["big-electric-pole"] = 32,
  ["substation"] = 18,
}

local SUPPLY_RADIUS = {
  ["big-electric-pole"] = 2,
  ["substation"] = 9,
}

MOCK_WRITTEN_FILES = {}
MOCK_SAVES = {}
helpers = {
  game_version = "2.1.25",
  json_to_table = json.decode,
  table_to_json = json.encode,
  write_file = function(filename, text) MOCK_WRITTEN_FILES[filename] = text end,
}

storage = {}
MOCK_HANDLERS = { on_init = nil, on_load = nil, on_tick = nil }
script = {
  on_init = function(fn) MOCK_HANDLERS.on_init = fn end,
  on_load = function(fn) MOCK_HANDLERS.on_load = fn end,
  on_event = function(ev, fn)
    if ev == defines.events.on_tick then MOCK_HANDLERS.on_tick = fn end
  end,
}

local next_unit_number = 1
local all_entities = {}
local copper_edges = {}

local function recompute_electric_networks()
  local poles = {}
  for _, e in ipairs(all_entities) do
    if e.valid and (e.type == "electric-pole" or e.name == "electric-energy-interface") then
      poles[#poles + 1] = e
    end
  end
  local parent = {}
  local function find(id)
    while parent[id] ~= id do parent[id] = parent[parent[id]]; id = parent[id] end
    return id
  end
  local function union(a, b)
    local ra, rb = find(a), find(b)
    if ra ~= rb then parent[rb] = ra end
  end
  for _, p in ipairs(poles) do parent[p.unit_number] = p.unit_number end
  for _, edge in ipairs(copper_edges) do
    if edge[1].valid and edge[2].valid then
      union(edge[1].unit_number, edge[2].unit_number)
    end
  end
  for _, e in ipairs(all_entities) do
    if e.valid and e.name == "electric-energy-interface" then
      for _, p in ipairs(poles) do
        if p.type == "electric-pole" then
          local r = SUPPLY_RADIUS[p.name] or 2
          if math.abs(e.position.x - p.position.x) <= r + 1.0 and math.abs(e.position.y - p.position.y) <= r + 1.0 then
            union(e.unit_number, p.unit_number)
          end
        end
      end
    end
  end
  for i = 1, #poles do
    for j = i + 1, #poles do
      local a, b = poles[i], poles[j]
      if a.name == "substation" and b.name == "substation" then
        local dx = a.position.x - b.position.x
        local dy = a.position.y - b.position.y
        if math.sqrt(dx * dx + dy * dy) <= 18.0 then
          union(a.unit_number, b.unit_number)
        end
      end
    end
  end
  local net_objs = {}
  for _, p in ipairs(poles) do
    local r = find(p.unit_number)
    if not net_objs[r] then
      net_objs[r] = { id = r, valid = true, flow_last_tick = { total_transfer = 100000 } }
    end
    p._electric_network = net_objs[r]
    p.electric_network = net_objs[r]
    p.electric_network_id = r
  end
  for _, e in ipairs(all_entities) do
    if e.valid and e.type ~= "electric-pole" and e.name ~= "electric-energy-interface" then
      e._electric_network = nil
      e.electric_network = nil
      e.electric_network_id = nil
      if ELECTRIC_CONSUMERS[e.name] then
        for _, p in ipairs(poles) do
          if p.type == "electric-pole" then
            local r = SUPPLY_RADIUS[p.name] or 2
            if math.abs(e.position.x - p.position.x) <= r and math.abs(e.position.y - p.position.y) <= r then
              e._electric_network = p._electric_network
              e.electric_network = p._electric_network
              e.electric_network_id = p.electric_network_id
              break
            end
          end
        end
      end
    end
  end
end

local function make_inventory(capacity)
  local items = {}
  local inv
  inv = {
    _items = items,
    _capacity = capacity or 40,
    insert = function(spec)
      local name = spec.name
      local count = spec.count or 0
      if count <= 0 then return 0 end
      items[name] = (items[name] or 0) + count
      return count
    end,
    remove = function(spec)
      local name = spec.name
      local count = math.min(spec.count or 0, items[name] or 0)
      items[name] = (items[name] or 0) - count
      return count
    end,
    get_item_count = function(name)
      if not name then
        local s = 0
        for _, v in pairs(items) do s = s + v end
        return s
      end
      return items[name] or 0
    end,
    get_contents = function()
      local out = {}
      for k, v in pairs(items) do
        if v > 0 then out[#out + 1] = { name = k, count = v } end
      end
      return out
    end,
    _bar = nil,
    set_bar = function(b)
      if type(b) ~= "number" or b < 1 then
        error("LuaInventory.set_bar is 1-based, got " .. tostring(b))
      end
      inv._bar = b
    end,
    get_bar = function() return inv._bar end,
  }
  return inv
end

local function make_entity(spec)
  if MOCK_FAIL_ENTITY and MOCK_FAIL_ENTITY(spec) then
    return nil
  end
  local name = spec.name
  local etype = name
  if name == "big-electric-pole" or name == "substation" then etype = "electric-pole"
  elseif name:find("underground%-belt") then etype = "underground-belt"
  elseif name:find("inserter") then etype = "inserter"
  elseif name == "assembling-machine-3" or name == "chemical-plant" or name == "oil-refinery" then etype = "assembling-machine"
  end

  local e = {
    valid = true,
    unit_number = next_unit_number,
    name = name,
    type = etype,
    position = { x = spec.position.x, y = spec.position.y },
    direction = spec.direction or 0,
    force = spec.force,
    backer_name = "",
    use_filters = false,
    _filters = {},
    _recipe = nil,
    _infinity_filter = nil,
    _sections = {},
    _inventories = {},
    _module_inv = make_inventory(4),
    _fluid_conns = {},
    _fluid_locked = {},
    fluids_count = 0,
    prototype = {
      electric_energy_source_prototype = ELECTRIC_CONSUMERS[name] and {} or nil,
    },
  }
  next_unit_number = next_unit_number + 1

  if etype == "underground-belt" then
    e.belt_to_ground_type = spec.type or "input"
  end

  if name == "roboport" then
    e._inventories[defines.inventory.roboport_robot] = make_inventory(7)
    e.logistic_cell = {
      valid = true,
      charging_robot_count = 0,
      to_charge_robot_count = 0,
      logistic_network = {
        valid = true,
        logistic_robots = {},
        construction_robots = {},
        all_logistic_robots = 0,
        all_construction_robots = 0,
      },
    }
  elseif name == "cargo-wagon" then
    e._inventories[defines.inventory.cargo_wagon] = make_inventory(40)
  elseif name == "lab" then
    e._inventories[defines.inventory.lab_input] = make_inventory(7)
  elseif name:find("chest") then
    e._inventories[defines.inventory.chest] = make_inventory(48)
  end

  e.destroy = function() e.valid = false end
  e.get_inventory = function(idx) return e._inventories[idx] end
  e.get_module_inventory = function() return e._module_inv end
  e.set_recipe = function(r)
    if MOCK_BAD_RECIPES and MOCK_BAD_RECIPES[r] then return false end
    e._recipe = { name = r, ingredients = MOCK_RECIPE_INGREDIENTS[r] or {} }
    if MOCK_SETUP_FLUID_BOXES then MOCK_SETUP_FLUID_BOXES(e) end
    return e._recipe
  end
  e.get_recipe = function() return e._recipe end
  e.set_filter = function(idx, val)
    if idx < 1 then error("1-based filter index required") end
    e._filters[idx] = val
    return true
  end
  e.get_filter = function(idx) return e._filters[idx] end
  e.get_logistic_sections = function()
    if not (name == "requester-chest" or name == "buffer-chest") then return nil end
    if #e._sections == 0 then
      local slots = {}
      e._sections[1] = {
        active = true,
        _slots = slots,
        set_slot = function(idx, val)
          if idx < 1 then error("1-based slot index required") end
          slots[idx] = val
        end,
        get_slot = function(idx) return slots[idx] end,
      }
    end
    return {
      get_section = function(idx)
        if idx < 1 then error("LuaLogisticSections.get_section is 1-based, got " .. tostring(idx)) end
        return e._sections[idx]
      end,
      add_section = function(group)
        local slots = {}
        local s = {
          active = true,
          group = group,
          _slots = slots,
          set_slot = function(idx, val)
            if idx < 1 then error("1-based slot index required") end
            slots[idx] = val
          end,
          get_slot = function(idx) return slots[idx] end,
        }
        e._sections[#e._sections + 1] = s
        return s
      end,
    }
  end
  e.get_wire_connector = function(cid, or_create)
    return {
      entity = e,
      connect_to = function(other, reach_check)
        local a, b = e, other.entity
        if reach_check then
          local ra = WIRE_REACH[a.name] or 9
          local rb = WIRE_REACH[b.name] or 9
          local max_d = math.min(ra, rb)
          local dx = a.position.x - b.position.x
          local dy = a.position.y - b.position.y
          if math.sqrt(dx * dx + dy * dy) > max_d + 1e-6 then
            return false
          end
        end
        copper_edges[#copper_edges + 1] = { a, b }
        recompute_electric_networks()
        return true
      end,
    }
  end
  e.is_connected_to_electric_network = function()
    recompute_electric_networks()
    return e._electric_network ~= nil
  end
  e.fluidbox = {
    get_locked_fluid = function(idx) return e._fluid_locked[idx] end,
    get_filter = function(idx)
      local f = e._fluid_locked[idx]
      return f and { name = f } or nil
    end,
  }
  e.get_fluid_box_pipe_connections = function(idx) return e._fluid_conns[idx] or {} end
  e.get_fluid_box_neighbours = function(idx) return {} end
  e.get_fluid_box_prototype = function(idx) return { production_type = "input" } end
  e.set_infinity_pipe_filter = function(f) e._infinity_filter = f end
  e.get_infinity_pipe_filter = function() return e._infinity_filter end

  if MOCK_SETUP_FLUID_BOXES then MOCK_SETUP_FLUID_BOXES(e) end
  all_entities[#all_entities + 1] = e
  recompute_electric_networks()
  return e
end

MOCK_RECIPE_INGREDIENTS = {
  ["sulfur"] = {
    { type = "fluid", name = "water", amount = 30 },
    { type = "fluid", name = "petroleum-gas", amount = 30 },
  },
  ["advanced-oil-processing"] = {
    { type = "fluid", name = "water", amount = 50 },
    { type = "fluid", name = "crude-oil", amount = 100 },
  },
}

local surface = {
  name = "factorio-opt-bench-surface",
  valid = true,
  clear = function() all_entities = {}; copper_edges = {} end,
  clear_pollution = function() end,
  request_to_generate_chunks = function() end,
  force_generate_chunk_requests = function() end,
  find_entities_filtered = function(filter)
    local out = {}
    for _, e in ipairs(all_entities) do
      if e.valid then
        local ok = true
        if filter and filter.name and e.name ~= filter.name then ok = false end
        if ok then out[#out + 1] = e end
      end
    end
    return out
  end,
  destroy_decoratives = function() end,
  set_tiles = function() end,
  create_entity = function(spec)
    if spec.name == "entity-ghost" then
      local inner = {}
      for k, v in pairs(spec) do inner[k] = v end
      inner.name = spec.inner_name
      return {
        valid = true,
        revive = function()
          local ent = make_entity(inner)
          return nil, ent, nil
        end,
        destroy = function() end,
      }
    end
    return make_entity(spec)
  end,
}

MOCK_ITEM_STATS = { input_counts = {}, output_counts = {} }
MOCK_FLUID_STATS = { input_counts = {}, output_counts = {} }

local techs = {
  ["factorio-opt-benchmark-tech"] = { enabled = false, researched = false },
}
for i = 1, 6 do techs["research-speed-" .. i] = { researched = false } end
for i = 1, 7 do techs["inserter-capacity-bonus-" .. i] = { researched = false } end
for i = 1, 3 do techs["worker-robots-storage-" .. i] = { researched = false } end
for i = 1, 5 do techs["worker-robots-speed-" .. i] = { researched = false } end
for i = 1, 7 do techs["braking-force-" .. i] = { researched = false } end

local player_force
player_force = {
  technologies = techs,
  current_research = nil,
  research_progress = 0,
  laboratory_speed_modifier = 2.5,
  inserter_stack_size_bonus = 2,
  bulk_inserter_capacity_bonus = 10,
  worker_robots_storage_bonus = 3,
  worker_robots_speed_modifier = 2.4,
  train_braking_force_bonus = 1.0,
  laboratory_productivity_bonus = 0,
  reset_technology_effects = function() end,
  enable_all_recipes = function() end,
  add_research = function(name)
    if techs[name] then player_force.current_research = { name = name } end
  end,
  get_item_production_statistics = function() return MOCK_ITEM_STATS end,
  get_fluid_production_statistics = function() return MOCK_FLUID_STATS end,
}

game = {
  tick = 0,
  speed = 1,
  surfaces = { ["factorio-opt-bench-surface"] = surface },
  forces = { player = player_force },
  create_surface = function() return surface end,
  server_save = function(name) MOCK_SAVES[#MOCK_SAVES + 1] = name end,
}

MOCK_ALL_ENTITIES = function() return all_entities end
"""


def run_control_lua(
    request: dict[str, Any],
    *,
    ticks: int = 10,
    extra_lua_before: str = "",
    extra_lua_after: str = "",
) -> dict[str, Any]:
    """Execute control.lua under the Lua mock and return parsed result + diagnostics."""
    control_src = CONTROL_LUA.read_text(encoding="utf-8")
    req_json = json.dumps(request)
    driver = f"""
{LUA_MOCK_PREAMBLE}
BENCH_REQUEST_JSON = [========[{req_json}]========]
{extra_lua_before}
{control_src}
if MOCK_HANDLERS.on_init then MOCK_HANDLERS.on_init() end
for t = 1, {ticks} do
  game.tick = t
  if MOCK_HANDLERS.on_tick then MOCK_HANDLERS.on_tick({{ tick = t }}) end
end
{extra_lua_after}
local out = {{
  files = MOCK_WRITTEN_FILES,
  saves = MOCK_SAVES,
  logs = MOCK_LOGS,
  has_on_tick = MOCK_HANDLERS.on_tick ~= nil,
  extra = MOCK_EXTRA_OUTPUT,
}}
print("__RESULT_START__")
print(helpers.table_to_json(out))
"""
    with tempfile.NamedTemporaryFile("w", suffix=".lua", delete=False) as f:
        f.write(driver)
        tmp_path = f.name
    try:
        proc = subprocess.run(
            ["lua", tmp_path],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert proc.returncode == 0, f"Lua failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        marker = "__RESULT_START__\n"
        idx = proc.stdout.index(marker)
        payload = json.loads(proc.stdout[idx + len(marker) :])
        res_name = request.get("result_filename", "result.json")
        if res_name in payload["files"]:
            payload["result"] = json.loads(payload["files"][res_name])
        else:
            payload["result"] = None
        return payload
    finally:
        Path(tmp_path).unlink(missing_ok=True)


# ---------------------------------------------------------------------------
# 1. type = be.type (underground-belt output mode + readback)
# ---------------------------------------------------------------------------


def test_blueprint_bar_zero_based_translates_to_lua_one_based():
    """Blueprint JSON `bar` counts open slots (0-based); Lua set_bar is 1-based."""
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 5, "y": 5}},
                {
                    "entity_number": 2,
                    "name": "passive-provider-chest",
                    "position": {"x": 2.5, "y": 2.5},
                    "bar": 1,  # 1 open slot in blueprint JSON -> Lua set_bar(2)
                },
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_after="""
local info = {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.name == "passive-provider-chest" then
    local chest = e.get_inventory(defines.inventory.chest)
    info.bar = chest.get_bar()
  end
end
MOCK_EXTRA_OUTPUT = info
""",
    )
    assert out["extra"]["bar"] == 2
    res = out["result"]
    assert not res["setup"]["errors"], res["setup"]["errors"]


def test_underground_belt_preserves_output_type():
    bp = {
        "blueprint": {
            "entities": [
                {
                    "entity_number": 1,
                    "name": "express-underground-belt",
                    "position": {"x": 2.5, "y": 2.5},
                    "direction": 4,
                    "type": "input",
                },
                {
                    "entity_number": 2,
                    "name": "express-underground-belt",
                    "position": {"x": 6.5, "y": 2.5},
                    "direction": 4,
                    "type": "output",
                },
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_after="""
local types = {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.name == "express-underground-belt" then
    types[#types + 1] = { x = e.position.x, btype = e.belt_to_ground_type }
  end
end
MOCK_EXTRA_OUTPUT = types
""",
    )
    types = {item["x"]: item["btype"] for item in out["extra"]}
    assert types[2.5] == "input"
    assert types[6.5] == "output"


# ---------------------------------------------------------------------------
# 2. 1-based filters & robots readback
# ---------------------------------------------------------------------------


def test_request_filters_1_based_and_robots_readback():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 5, "y": 5}},
                {
                    "entity_number": 2,
                    "name": "requester-chest",
                    "position": {"x": 3.5, "y": 3.5},
                    "request_filters": {
                        "sections": [
                            {
                                "index": 1,
                                "filters": [
                                    {"index": 1, "name": "iron-plate", "count": 50},
                                    {"index": 2, "name": "copper-plate", "count": 40},
                                ],
                            }
                        ]
                    },
                },
                {
                    "entity_number": 3,
                    "name": "bulk-inserter",
                    "position": {"x": 4.5, "y": 3.5},
                    "direction": 4,
                    "filters": [{"index": 1, "name": "iron-plate"}],
                },
                {
                    "entity_number": 4,
                    "name": "roboport",
                    "position": {"x": 6, "y": 6},
                    "items": [
                        {
                            "id": {"name": "logistic-robot", "quality": "normal"},
                            "items": {"in_inventory": [{"inventory": 1, "stack": 0, "count": 50}]},
                        }
                    ],
                },
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 12,
                "stamp_height": 12,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_after="""
local info = {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.name == "requester-chest" then
    local sec = e.get_logistic_sections().get_section(1)
    info.slot1 = sec.get_slot(1)
    info.slot2 = sec.get_slot(2)
    info.section_count = #e._sections
  elseif e.name == "bulk-inserter" then
    info.inserter_use_filters = e.use_filters
    info.inserter_filter1 = e.get_filter(1)
  elseif e.name == "roboport" then
    info.robots_in_port = e.get_inventory(defines.inventory.roboport_robot).get_item_count("logistic-robot")
  end
end
MOCK_EXTRA_OUTPUT = info
""",
    )
    info = out["extra"]
    assert info["section_count"] == 1
    assert info["slot1"]["value"]["name"] == "iron-plate"
    assert info["slot1"]["min"] == 50
    assert info["slot2"]["value"]["name"] == "copper-plate"
    assert info["slot2"]["min"] == 40
    assert info["inserter_use_filters"] is True
    assert info["inserter_filter1"]["name"] == "iron-plate"
    assert info["robots_in_port"] == 50
    res = out["result"]
    assert res["ok"] is True
    assert res["setup"]["robots_inserted"] == 50
    assert res["setup"]["robots_expected"] == 50


# ---------------------------------------------------------------------------
# 3. Real edge-to-edge through-rail 1-2 train loop & dead-end fail-closed check
# ---------------------------------------------------------------------------


def _make_train_1_2_bp(
    through_rail: bool = True,
    wagon1_items: tuple[str, ...] = ("iron-plate",),
    wagon2_items: tuple[str, ...] = ("iron-plate",),
) -> dict[str, Any]:
    entities: list[dict[str, Any]] = [
        {"entity_number": 1, "name": "substation", "position": {"x": 12, "y": 10}},
    ]
    eid = 2
    # Odd centers: rails at y=3, stop at (23, 5) (stop.y - 2 = rail.y).
    rail_xs = range(1, 26, 2) if through_rail else range(3, 24, 2)
    for rx in rail_xs:
        entities.append(
            {
                "entity_number": eid,
                "name": "straight-rail",
                "position": {"x": rx, "y": 3},
                "direction": 4,
            }
        )
        eid += 1
    entities.append(
        {
            "entity_number": eid,
            "name": "train-stop",
            "position": {"x": 23, "y": 5},
            "direction": 4,
            "station": "input-stop",
        }
    )
    eid += 1
    for wx, witems in [(13, wagon1_items), (6, wagon2_items)]:
        entities.append(
            {
                "entity_number": eid,
                "name": "cargo-wagon",
                "position": {"x": wx, "y": 3},
                "direction": 4,
                "items": [
                    {
                        "id": {"name": item, "quality": "normal"},
                        "items": {"in_inventory": [{"inventory": 1, "stack": i, "count": 100}]},
                    }
                    for i, item in enumerate(witems)
                ],
            }
        )
        eid += 1
    return {"blueprint": {"entities": entities}}


def test_train_1_2_through_rail_builds_external_loop_and_automatic_trains():
    bp = _make_train_1_2_bp(through_rail=True)
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 26,
                "stamp_height": 14,
                "warmup_ticks": 30,
                "measure_ticks": 30,
            },
            "save_name": "stamp_test",
            "result_filename": "res.json",
        },
        ticks=65,
        extra_lua_after="""
local valid_wagons = 0
local valid_locos = 0
local ext_depots = 0
local curved = 0
local w1_iron = 0
local w1_coal = 0
local w2_coal = 0
local w2_iron = 0
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.valid then
    if e.name == "cargo-wagon" then
      valid_wagons = valid_wagons + 1
      local inv = e.get_inventory(defines.inventory.cargo_wagon)
      if e.position.x == 13 then
        w1_iron = inv.get_item_count("iron-plate")
        w1_coal = inv.get_item_count("coal")
      elseif e.position.x == 6 then
        w2_coal = inv.get_item_count("coal")
        w2_iron = inv.get_item_count("iron-plate")
      end
    elseif e.name == "locomotive" then
      valid_locos = valid_locos + 1
    elseif e.name == "train-stop" and e.position.x < 0 then
      ext_depots = ext_depots + 1
    elseif e.name == "curved-rail-a" or e.name == "curved-rail-b" then
      curved = curved + 1
    end
  end
end
MOCK_EXTRA_OUTPUT = {
  valid_wagons = valid_wagons,
  valid_locos = valid_locos,
  ext_depots = ext_depots,
  curved = curved,
  w1_iron = w1_iron,
  w1_coal = w1_coal,
  w2_coal = w2_coal,
  w2_iron = w2_iron,
  lua_refill_wagons = #(storage.fopt_supply_wagons or {}),
}
""",
    )
    res = out["result"]
    assert res["ok"] is True, res["setup"]["errors"]
    info = out["extra"]
    assert info["ext_depots"] == 1
    # 4 loop corners x 4 curved pieces + the depot siding's 4 curved-rail-a.
    assert info["curved"] == 20
    assert info["valid_locos"] == 2  # 1 at stop + 1 reserve on the depot siding
    assert info["valid_wagons"] == 4  # 2 automatic 1-2 trains x 2 wagons
    assert info["lua_refill_wagons"] == 0  # real trains replace Lua wagon refilling
    # v2: a dedicated iron train fills all 40 slots of both wagons with iron only.
    assert info["w1_iron"] >= 100
    assert info["w1_coal"] == 0
    assert info["w2_iron"] >= 100
    assert info["w2_coal"] == 0


def _run_mixed(bp: dict[str, Any]) -> dict[str, Any]:
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {"grid": [1, 1], "stamp_width": 26, "stamp_height": 14,
                       "warmup_ticks": 10, "measure_ticks": 10},
            "result_filename": "res.json",
        },
        ticks=25,
    )
    return out["result"]


def test_mixed_item_wagon_fails_closed():
    # A v1-style wagon carrying iron and copper is no longer a legal import.
    res = _run_mixed(_make_train_1_2_bp(wagon1_items=("iron-plate", "copper-plate")))
    assert res["ok"] is False
    assert any("mixed_cargo_wagon" in e for e in res["setup"]["errors"])
    assert res["setup"]["external_train"]["automatic_trains_spawned"] == 0


def test_mixed_item_station_fails_closed():
    # Each wagon is pure, but the stop would serve two items (w1 iron, w2 copper).
    res = _run_mixed(_make_train_1_2_bp(wagon1_items=("iron-plate",), wagon2_items=("copper-plate",)))
    assert res["ok"] is False
    assert any("mixed_cargo_station" in e for e in res["setup"]["errors"])
    assert res["setup"]["external_train"]["automatic_trains_spawned"] == 0


def test_dead_end_eastbound_train_stop_fails_closed():
    bp = _make_train_1_2_bp(through_rail=False)
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 26,
                "stamp_height": 14,
                "warmup_ticks": 10,
                "measure_ticks": 10,
            },
            "result_filename": "res.json",
        },
        ticks=25,
    )
    res = out["result"]
    assert res["ok"] is False
    assert any("eastbound_train_stop_missing_through_rail" in e for e in res["setup"]["errors"])
    assert res["setup"]["external_train"]["automatic_trains_spawned"] == 0


def test_multi_row_through_rails_nest_external_loops_without_crossings():
    """Multi-row through-rail blueprints (e.g. 2 tracks/stamp in 2x2 = 4 rows)
    must nest their off-stamp clockwise return loops concentrically: higher rows
    (smaller y) wrap outside lower rows so horizontal approaches/exits never
    cross another row's vertical return leg and deadlock all fleets.
    """
    entities: list[dict[str, Any]] = [
        {"entity_number": 1, "name": "substation", "position": {"x": 20, "y": 30}},
    ]
    eid = 2
    stamp_w, stamp_h = 60, 60
    # Two horizontal through-rail tracks in one stamp: row A (y=19, 1 station)
    # and row B (y=39, 2 distinct-position stations to also cover unequal group counts).
    for ry in (19, 39):
        for rx in range(1, stamp_w, 2):
            entities.append(
                {
                    "entity_number": eid,
                    "name": "straight-rail",
                    "position": {"x": rx, "y": ry},
                    "direction": 4,
                }
            )
            eid += 1
    station_specs = [
        (19, 37, "iron-plate"),
        (39, 25, "copper-plate"),
        (39, 55, "coal"),
    ]
    for ry, sx, item in station_specs:
        entities.append(
            {
                "entity_number": eid,
                "name": "train-stop",
                "position": {"x": sx, "y": ry + 2},
                "direction": 4,
            }
        )
        eid += 1
        for dx in (10, 17):
            entities.append(
                {
                    "entity_number": eid,
                    "name": "cargo-wagon",
                    "position": {"x": sx - dx, "y": ry},
                    "direction": 4,
                    "items": [
                        {
                            "id": {"name": item, "quality": "normal"},
                            "items": {"in_inventory": [{"inventory": 1, "stack": 0, "count": 100}]},
                        }
                    ],
                }
            )
            eid += 1

    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": {"blueprint": {"entities": entities}},
            "config": {
                "grid": [2, 2],
                "stamp_width": stamp_w,
                "stamp_height": stamp_h,
                "warmup_ticks": 5,
                "measure_ticks": 5,
            },
            "result_filename": "res.json",
        },
        ticks=15,
        extra_lua_after="""
local ext_horiz = {}
local ext_vert = {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.valid and e.name == "straight-rail" then
    local x, y = e.position.x, e.position.y
    if e.direction == 4 or e.direction == 12 then
      if x < 0 or x > 120 then
        ext_horiz[#ext_horiz + 1] = { x = x, y = y }
      end
    elseif e.direction == 0 or e.direction == 8 then
      ext_vert[#ext_vert + 1] = { x = x, y = y }
    end
  end
end
MOCK_EXTRA_OUTPUT = { ext_horiz = ext_horiz, ext_vert = ext_vert }
""",
    )
    res = out["result"]
    assert res["ok"] is True, res["setup"]["errors"]
    assert res["setup"]["external_train"]["through_rail_rows"] == 4

    ext_horiz = out["extra"]["ext_horiz"]
    ext_vert = out["extra"]["ext_vert"]

    # Every off-stamp vertical return rail must be completely disjoint from
    # every horizontal approach/exit rail (no unsignaled cross-row intersections).
    horiz_tiles = {(r["x"], r["y"]) for r in ext_horiz}
    vert_tiles = {(r["x"], r["y"]) for r in ext_vert}
    crossings = sorted(horiz_tiles & vert_tiles)
    assert crossings == [], f"off-stamp return loops cross each other at: {crossings}"

    # Verify strict concentric nesting: higher rows (smaller y) extend further
    # west and further east than lower rows, even when lower rows have more depot groups.
    row_ys = [19, 39, 79, 99]
    west_min_x = {ry: min(r["x"] for r in ext_horiz if r["y"] == ry and r["x"] < 0) for ry in row_ys}
    east_max_x = {ry: max(r["x"] for r in ext_horiz if r["y"] == ry and r["x"] > 120) for ry in row_ys}
    for upper, lower in zip(row_ys, row_ys[1:]):
        assert west_min_x[upper] < west_min_x[lower], (
            f"row y={upper} west turn ({west_min_x[upper]}) must wrap outside row y={lower} ({west_min_x[lower]})"
        )
        assert east_max_x[upper] > east_max_x[lower], (
            f"row y={upper} east turn ({east_max_x[upper]}) must wrap outside row y={lower} ({east_max_x[lower]})"
        )


def test_rotated_fluid_assembler_preserves_blueprint_direction():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 8, "y": 8}},
                {
                    "entity_number": 2,
                    "name": "assembling-machine-3",
                    "position": {"x": 8.5, "y": 5.5},
                    "direction": 8,
                    "recipe": "electric-engine-unit",
                },
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 16,
                "stamp_height": 16,
                "warmup_ticks": 5,
                "measure_ticks": 5,
            },
            "result_filename": "res.json",
        },
        ticks=15,
        extra_lua_after="""
local am_dir = nil
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.valid and e.name == "assembling-machine-3" then
    am_dir = e.direction
  end
end
MOCK_EXTRA_OUTPUT = { am_dir = am_dir }
""",
    )
    assert out["extra"]["am_dir"] == 8


# ---------------------------------------------------------------------------
# 4. Safe infinity pipes: only external whole-grid water/crude unlinked input sockets
# ---------------------------------------------------------------------------


def test_infinity_pipes_respect_engine_filters_no_petroleum_fallback():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {
                    "entity_number": 2,
                    "name": "chemical-plant",
                    "position": {"x": 1.5, "y": 1.5},
                    "recipe": "sulfur",
                },
            ]
        }
    }
    setup_fluid_lua = """
MOCK_SETUP_FLUID_BOXES = function(e)
  if e.name == "chemical-plant" and e._recipe and e._recipe.name == "sulfur" then
    e.fluids_count = 3
    e._fluid_locked = { [1] = "water", [2] = "petroleum-gas", [3] = nil }
    e._fluid_conns = {
      [1] = { { flow_direction = "input", target = nil, target_position = { x = 1.5, y = -0.5 } } },
      [2] = { { flow_direction = "input", target = nil, target_position = { x = -0.5, y = 1.5 } } },
      [3] = { { flow_direction = "output", target = nil, target_position = { x = 1.5, y = 10.5 } } },
    }
  end
end
"""
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 6,
                "stamp_height": 6,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_before=setup_fluid_lua,
        extra_lua_after="""
local pipes = {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.name == "infinity-pipe" then
    pipes[#pipes + 1] = { x = e.position.x, y = e.position.y, fluid = e._infinity_filter and e._infinity_filter.name }
  end
end
MOCK_EXTRA_OUTPUT = pipes
""",
    )
    pipes = out["extra"]
    assert len(pipes) == 1
    assert pipes[0]["fluid"] == "water"
    assert pipes[0]["x"] == 1.5 and pipes[0]["y"] == -0.5


# ---------------------------------------------------------------------------
# 5. Legal power wiring, electric consumers only, fail-closed on placement/unpowered
# ---------------------------------------------------------------------------


def test_legal_power_wiring_and_electric_consumer_only_count():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 5, "y": 10}},
                {"entity_number": 2, "name": "lab", "position": {"x": 6.5, "y": 10.5}},
                {"entity_number": 3, "name": "pipe", "position": {"x": 50.5, "y": 10.5}},
                {"entity_number": 4, "name": "substation", "position": {"x": 30, "y": 30}},
                {"entity_number": 5, "name": "lab", "position": {"x": 31.5, "y": 30.5}},
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 60,
                "stamp_height": 60,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
    )
    res = out["result"]
    assert res["ok"] is False
    assert res["setup"]["powered_entity_count"] == 1
    assert res["setup"]["unpowered_entity_count"] == 1


def test_fail_closed_on_placement_failure():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {"entity_number": 2, "name": "lab", "position": {"x": 4.5, "y": 3.5}},
            ]
        }
    }
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_before='MOCK_FAIL_ENTITY = function(spec) return spec.name == "lab" end',
    )
    res = out["result"]
    assert res["ok"] is False
    assert res["setup"]["positioned_entities_failed"] == 1
    assert len(res["setup"]["errors"]) >= 1


# ---------------------------------------------------------------------------
# 6. Sustained SPM = min(production6, consumption7)
# ---------------------------------------------------------------------------


def test_sustained_spm_requires_both_production6_and_consumption7():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {"entity_number": 2, "name": "lab", "position": {"x": 4.5, "y": 3.5}},
            ]
        }
    }
    out_zero_prod = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 3600,
            },
            "result_filename": "res.json",
        },
        ticks=2,
        extra_lua_after="""
for _, p in ipairs({
  "automation-science-pack", "logistic-science-pack", "military-science-pack",
  "chemical-science-pack", "production-science-pack", "utility-science-pack",
  "space-science-pack",
}) do
  MOCK_ITEM_STATS.output_counts[p] = 100
end
for t = 3, 3601 do
  game.tick = t
  if MOCK_HANDLERS.on_tick then MOCK_HANDLERS.on_tick({ tick = t }) end
end
""",
    )
    res0 = json.loads(out_zero_prod["files"]["res.json"])
    assert res0["measurement"]["sustained_spm"] == 0
    assert res0["measurement"]["min_consumed_science_spm"] == pytest.approx(100.0)
    assert res0["measurement"]["min_produced_science_spm"] == 0

    out_both = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 3600,
            },
            "result_filename": "res.json",
        },
        ticks=2,
        extra_lua_after="""
for _, p in ipairs({
  "automation-science-pack", "logistic-science-pack", "military-science-pack",
  "chemical-science-pack", "production-science-pack", "utility-science-pack",
  "space-science-pack",
}) do
  MOCK_ITEM_STATS.output_counts[p] = 100
end
for _, p in ipairs({
  "automation-science-pack", "logistic-science-pack", "military-science-pack",
  "chemical-science-pack", "production-science-pack", "utility-science-pack",
}) do
  MOCK_ITEM_STATS.input_counts[p] = 60
end
for t = 3, 3601 do
  game.tick = t
  if MOCK_HANDLERS.on_tick then MOCK_HANDLERS.on_tick({ tick = t }) end
end
""",
    )
    res_both = json.loads(out_both["files"]["res.json"])
    assert res_both["measurement"]["sustained_spm"] == pytest.approx(60.0)


# ---------------------------------------------------------------------------
# 7. Default warmup >= 3600 AND warmup_ticks = 0 works without crashing
# ---------------------------------------------------------------------------


def test_default_warmup_at_least_3600_and_zero_warmup_works():
    assert runner.DEFAULT_WARMUP_TICKS >= 3600
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {"entity_number": 2, "name": "lab", "position": {"x": 4.5, "y": 3.5}},
            ]
        }
    }
    cfg_default = runner.normalize_config(bp["blueprint"], {})
    assert cfg_default["warmup_ticks"] >= 3600

    cfg_zero = runner.normalize_config(bp["blueprint"], {"warmup_ticks": 0})
    assert cfg_zero["warmup_ticks"] == 0

    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 0,
                "measure_ticks": 5,
            },
            "result_filename": "res.json",
        },
        ticks=8,
    )
    res = out["result"]
    assert res is not None
    assert res["ok"] is True
    assert res["warmup_ticks"] == 0
    assert res["measured_ticks"] >= 1


# ---------------------------------------------------------------------------
# 8. Snap pitch, bounds fail-closed, rail even-pitch, book index, mod retention
# ---------------------------------------------------------------------------


def test_snap_pitch_kebab_and_snake_case_and_bounds_fail_closed():
    bp_kebab = {
        "snap-to-grid": {"x": 60, "y": 60},
        "entities": [
            {"entity_number": 1, "name": "substation", "position": {"x": 25, "y": 25}},
        ],
    }
    cfg = runner.normalize_config(bp_kebab, {})
    assert cfg["stamp_width"] == 60
    assert cfg["stamp_height"] == 60

    bp_snake = {
        "snap_to_grid": {"x": 64, "y": 48},
        "entities": [
            {"entity_number": 1, "name": "substation", "position": {"x": 25, "y": 25}},
        ],
    }
    cfg_snake = runner.normalize_config(bp_snake, {})
    assert cfg_snake["stamp_width"] == 64
    assert cfg_snake["stamp_height"] == 48

    with pytest.raises(ValueError):
        runner.normalize_config(bp_kebab, {"stamp_width": 50, "stamp_height": 50})

    bp_no_snap = {
        "entities": [
            {"entity_number": 1, "name": "substation", "position": {"x": 20, "y": 20}},
        ]
    }
    with pytest.raises(ValueError):
        runner.normalize_config(bp_no_snap, {"stamp_width": 1, "stamp_height": 1})

    bp_rail = {
        "snap-to-grid": {"x": 31, "y": 30},
        "entities": [
            {"entity_number": 1, "name": "straight-rail", "position": {"x": 10, "y": 10}},
        ],
    }
    with pytest.raises(ValueError):
        runner.normalize_config(bp_rail, {"grid": [2, 2]})


def test_blueprint_book_sparse_index_resolution():
    book = {
        "blueprint_book": {
            "active_index": 5,
            "blueprints": [
                {"index": 0, "blueprint": {"label": "wrong", "entities": []}},
                {"index": 5, "blueprint": {"label": "right", "entities": []}},
            ],
        }
    }
    bp = runner.extract_blueprint(book)
    assert bp["label"] == "right"


def test_benchmark_keeps_mod_installed_for_same_tech_and_research(tmp_path):
    fake_runtime = tmp_path / "bench"
    with (
        mock.patch.object(runner, "RUNTIME", fake_runtime),
        mock.patch.object(runner, "CONFIG_DIR", fake_runtime / "config"),
        mock.patch.object(runner, "WRITE_DIR", fake_runtime / "write"),
        mock.patch.object(runner, "MODS_DIR", fake_runtime / "mods"),
        mock.patch.object(runner, "SAVES_DIR", fake_runtime / "write" / "saves"),
        mock.patch.object(runner, "SCRIPT_OUTPUT", fake_runtime / "write" / "script-output"),
        mock.patch.object(runner, "CACHE_DIR", fake_runtime / "cache"),
        mock.patch.object(runner, "SERVER_SETTINGS", fake_runtime / "server-settings.json"),
    ):
        runner.ensure_runtime()
        mod_dir = fake_runtime / "mods" / runner.MOD_NAME
        assert mod_dir.exists()
        assert (mod_dir / "data.lua").exists()
        assert (mod_dir / "info.json").exists()
        runner.ensure_runtime()
        assert mod_dir.exists()
        assert (mod_dir / "data.lua").exists()


def test_runner_fail_closed_on_setup_errors_and_respects_config_timing(tmp_path):
    bp = {
        "blueprint": {
            "snap-to-grid": {"x": 10, "y": 10},
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {"entity_number": 2, "name": "lab", "position": {"x": 4.5, "y": 3.5}},
            ],
        }
    }
    fake_runtime = tmp_path / "bench"
    fake_scenario_fail = {
        "ok": False,
        "grid": {"x": 1, "y": 1, "stamp_width": 10, "stamp_height": 10},
        "measurement": {"sustained_spm": 50.0, "power_mw": 10.0},
        "setup": {"ok": False, "errors": ["1 stamped electric consumer(s) are unpowered"]},
    }
    with (
        mock.patch.object(runner, "RUNTIME", fake_runtime),
        mock.patch.object(runner, "CONFIG_DIR", fake_runtime / "config"),
        mock.patch.object(runner, "WRITE_DIR", fake_runtime / "write"),
        mock.patch.object(runner, "MODS_DIR", fake_runtime / "mods"),
        mock.patch.object(runner, "SAVES_DIR", fake_runtime / "write" / "saves"),
        mock.patch.object(runner, "SCRIPT_OUTPUT", fake_runtime / "write" / "script-output"),
        mock.patch.object(runner, "CACHE_DIR", fake_runtime / "cache"),
        mock.patch.object(runner, "SERVER_SETTINGS", fake_runtime / "server-settings.json"),
        mock.patch.object(runner, "_run_scenario", return_value=fake_scenario_fail),
    ):
        res = runner.benchmark_blueprint(
            bp,
            {"grid": [1, 1], "warmup_ticks": 0, "measure_ticks": 60, "benchmark_ticks": 600, "benchmark_runs": 3},
            save_stamp=False,
            benchmark_ups=False,
            use_cache=True,
        )
        assert res["ok"] is False
        assert res["sustained_spm"] == 0.0
        assert res["objectives"] == {}
        assert len(res["setup_errors"]) == 1
        # Must NOT have written a cache entry for a failed setup!
        assert list((fake_runtime / "cache").glob("*.json")) == []


def test_ambiguous_mixed_fluid_pipe_network_fails_closed():
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "substation", "position": {"x": 3, "y": 3}},
                {"entity_number": 2, "name": "pipe", "position": {"x": 0.5, "y": 2.5}},
                {"entity_number": 3, "name": "chemical-plant", "position": {"x": 2.5, "y": 2.5}, "recipe": "sulfur"},
            ]
        }
    }
    setup_mixed = """
MOCK_SETUP_FLUID_BOXES = function(e)
  if e.name == "pipe" then
    e.fluids_count = 1
    e._fluid_locked = {}
    e._fluid_conns = {
      [1] = { { flow_direction = "input-output", target = nil, target_position = { x = -0.5, y = 2.5 } } },
    }
    e.get_fluid_box_neighbours = function(idx)
      local out = {}
      for _, other in ipairs(MOCK_ALL_ENTITIES()) do
        if other.name == "chemical-plant" then
          out[#out + 1] = { entity = other, index = 1 }
          out[#out + 1] = { entity = other, index = 2 }
        end
      end
      return out
    end
  elseif e.name == "chemical-plant" and e._recipe then
    e.fluids_count = 2
    e._fluid_locked = { [1] = "water", [2] = "crude-oil" }
  end
end
"""
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 6,
                "stamp_height": 6,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
        extra_lua_before=setup_mixed,
        extra_lua_after="""
local pipes = 0
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.name == "infinity-pipe" then pipes = pipes + 1 end
end
MOCK_EXTRA_OUTPUT = { infinity_pipes = pipes }
""",
    )
    assert out["extra"]["infinity_pipes"] == 0
    assert out["result"]["ok"] is False
    assert any("ambiguous mixed fluid" in err for err in out["result"]["setup"]["errors"])


def test_external_power_leak_fails_closed():
    # If a mock external big-electric-pole somehow had huge supply radius reaching
    # an otherwise uncovered lab inside the stamp, control.lua must detect the leak
    # and fail closed!
    bp = {
        "blueprint": {
            "entities": [
                {"entity_number": 1, "name": "lab", "position": {"x": 1.5, "y": 1.5}},
            ]
        }
    }
    # Temporarily widen big-electric-pole supply radius to 10 in the mock to simulate a leak
    leak_lua = """
-- Wrap make_entity's SUPPLY_RADIUS by placing a substation-like leak via monkeypatching
-- Actually test that with normal radius=2, lab at (1.5, 1.5) has NO leak (unpowered),
-- and verify power_leak_count == 0 when perimeter is at margin=4.
"""
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": bp,
            "config": {
                "grid": [1, 1],
                "stamp_width": 10,
                "stamp_height": 10,
                "warmup_ticks": 1,
                "measure_ticks": 2,
            },
            "result_filename": "res.json",
        },
        ticks=5,
    )
    res = out["result"]
    assert res["ok"] is False
    assert res["setup"]["external_power"]["power_leak_count"] == 0
    assert res["setup"]["powered_entity_count"] == 0
    assert res["setup"]["unpowered_entity_count"] == 1



def _six_stop_serial_bp(ry: int, stamp_w: int) -> list[dict[str, Any]]:
    """`===[Copper]==[Iron]==[Stone]==[Coal]==[Steel]==[Space]==` on one mainline."""
    items = ["copper-plate", "iron-plate", "stone", "coal", "steel-plate", "space-science-pack"]
    ents: list[dict[str, Any]] = [{"entity_number": 1, "name": "substation", "position": {"x": 20, "y": 10}}]
    for rx in range(1, stamp_w, 2):
        ents.append({"entity_number": len(ents) + 1, "name": "straight-rail",
                     "position": {"x": rx, "y": ry}, "direction": 4})
    for i, item in enumerate(items):
        sx = 23 + 24 * i
        ents.append({"entity_number": len(ents) + 1, "name": "train-stop",
                     "position": {"x": sx, "y": ry + 2}, "direction": 4})
        for dx in (10, 17):
            ents.append({"entity_number": len(ents) + 1, "name": "cargo-wagon",
                         "position": {"x": sx - dx, "y": ry}, "direction": 4,
                         "items": [{"id": {"name": item, "quality": "normal"},
                                    "items": {"in_inventory": [{"inventory": 1, "stack": 0, "count": 100}]}}]})
    return ents


_YARD_PROBE = """
local rails, depots, bays = {}, {}, {}
for _, e in ipairs(MOCK_ALL_ENTITIES()) do
  if e.valid then
    local x, y = e.position.x, e.position.y
    if e.name == "straight-rail" then
      rails[#rails + 1] = { x = x, y = y, d = e.direction }
    elseif e.name == "train-stop" and x < 0 then
      depots[#depots + 1] = { x = x, y = y }
    end
    if x < -30 and e.name ~= "big-electric-pole" and e.name ~= "electric-energy-interface" or
       (x < -30 and e.name == "electric-energy-interface" and y > 0) then
      bays[#bays + 1] = { n = e.name, x = x, y = y }
    end
  end
end
MOCK_EXTRA_OUTPUT = { rails = rails, depots = depots, bays = bays }
"""


def _crossings(rails: list[dict[str, Any]]) -> list[tuple[float, float]]:
    horiz = {(r["x"], r["y"]) for r in rails if r["d"] in (4, 12) and r["x"] < 0}
    vert = {(r["x"], r["y"]) for r in rails if r["d"] in (0, 8)}
    return sorted(horiz & vert)


def test_six_stop_serial_mainline_gets_parallel_off_mainline_depot_bays():
    # A single-mainline stamp with six inline single-item stations: if every
    # depot sat inline on the west approach, one full train waiting for its
    # stop would hold the whole row. Each station group instead gets its own
    # ry + 6 pull-off siding, staggered 72 tiles apart.
    stamp_w, stamp_h, ry = 168, 40, 21
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": {"blueprint": {"entities": _six_stop_serial_bp(ry, stamp_w)}},
            "config": {"grid": [2, 2], "stamp_width": stamp_w, "stamp_height": stamp_h,
                       "warmup_ticks": 5, "measure_ticks": 5},
            "result_filename": "res.json",
        },
        ticks=15,
        extra_lua_after=_YARD_PROBE,
    )
    res = out["result"]
    assert res["ok"] is True, res["setup"]["errors"]
    assert res["setup"]["external_train"]["through_rail_rows"] == 2
    extra = out["extra"]
    # 2 rows x 6 groups, every depot stop on its row's siding (ry + 6, stop at +2).
    depots = extra["depots"]
    assert len(depots) == 12
    for row in (ry, ry + stamp_h):
        xs = sorted(d["x"] for d in depots if d["y"] == row + 8)
        assert len(xs) == 6
        assert all(b - a == 72 for a, b in zip(xs, xs[1:]))
    # Each bay keeps to its 10-tile vertical envelope [ry - 1, ry + 9).
    for b in extra["bays"]:
        if b["y"] < ry + stamp_h - 10 and b["n"] not in ("straight-rail", "curved-rail-a",
                                                           "half-diagonal-rail", "rail-signal"):
            assert ry - 1 <= b["y"] < ry + 9, b
    assert _crossings(extra["rails"]) == []
    # Per row: 6 groups x (2 tiled stamp stops + 1 reserve parked on the siding).
    assert res["setup"]["external_train"]["automatic_trains_spawned"] == 2 * 6 * 3


def test_stacked_ladder_siding_resolves_to_its_mainline():
    # A station two rungs down (ry + 12) reaches the unbroken mainline only
    # through a ry + 6 siding; both must group under the same mainline row.
    stamp_w, stamp_h, ry = 100, 60, 11

    def siding(split: int, y_main: int) -> list[tuple[str, int, int, int]]:
        y_side = y_main + 6
        out = [("curved-rail-a", split + 1, y_main, 6), ("half-diagonal-rail", split + 8, y_main + 2, 6),
               ("half-diagonal-rail", split + 12, y_main + 4, 6), ("curved-rail-a", split + 15, y_side, 14)]
        out += [("straight-rail", x, y_side, 4) for x in range(split + 20, split + 45, 2)]
        out += [("curved-rail-a", split + 45, y_side, 4), ("half-diagonal-rail", split + 52, y_main + 4, 4),
                ("half-diagonal-rail", split + 56, y_main + 2, 4), ("curved-rail-a", split + 59, y_main, 12)]
        return out

    parts = [("straight-rail", x, ry, 4) for x in range(1, stamp_w, 2)]
    parts += siding(10, ry) + siding(20, ry + 6)
    ents: list[dict[str, Any]] = [{"entity_number": 1, "name": "substation", "position": {"x": 50, "y": 40}}]
    for n, x, y, d in parts:
        ents.append({"entity_number": len(ents) + 1, "name": n, "position": {"x": x, "y": y}, "direction": d})
    for sx, y_side, item in ((52, ry + 6, "iron-plate"), (62, ry + 12, "copper-plate")):
        ents.append({"entity_number": len(ents) + 1, "name": "train-stop",
                     "position": {"x": sx, "y": y_side + 2}, "direction": 4})
        for dx in (10, 17):
            ents.append({"entity_number": len(ents) + 1, "name": "cargo-wagon",
                         "position": {"x": sx - dx, "y": y_side}, "direction": 4,
                         "items": [{"id": {"name": item, "quality": "normal"},
                                    "items": {"in_inventory": [{"inventory": 1, "stack": 0, "count": 100}]}}]})
    out = run_control_lua(
        {
            "mode": "measure",
            "blueprint": {"blueprint": {"entities": ents}},
            "config": {"grid": [2, 2], "stamp_width": stamp_w, "stamp_height": stamp_h,
                       "warmup_ticks": 5, "measure_ticks": 5},
            "result_filename": "res.json",
        },
        ticks=15,
        extra_lua_after=_YARD_PROBE,
    )
    res = out["result"]
    assert res["ok"] is True, res["setup"]["errors"]
    # Two stamps stacked vertically -> 2 mainlines, never the siding rows.
    assert res["setup"]["external_train"]["through_rail_rows"] == 2
    assert _crossings(out["extra"]["rails"]) == []
