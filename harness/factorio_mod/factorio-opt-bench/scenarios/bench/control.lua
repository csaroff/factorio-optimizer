-- Headless benchmark scenario for factorio-opt-bench.
-- Builds an isolated lab-tile surface, stamps a blueprint in a 1x1 or NxM grid,
-- connects an external infinity power source through an outside-the-stamp legal
-- pole perimeter (no external pole supply area touches the stamp bbox), supplies
-- external whole-grid water/crude-oil unlinked input sockets via engine filters,
-- replenishes 1-2 train cargo wagons continuously across warmup, measurement,
-- and benchmark replay, and records fail-closed setup + sustained SPM telemetry.

local S = nil
local raw_log = log

local DEFAULT_WARMUP_TICKS = 3600
local DEFAULT_MEASURE_TICKS = 3600
local DEFAULT_REFILL_INTERVAL = 15

local CONTRACT_PIPE_FLUIDS = { ["crude-oil"] = true, ["water"] = true }
local TRAIN_INPUTS = {
  "iron-plate", "copper-plate", "steel-plate", "coal", "stone",
  "space-science-pack",
}
local TRAIN_INPUT_SET = {}
for _, name in ipairs(TRAIN_INPUTS) do TRAIN_INPUT_SET[name] = true end

local PASSIVE_CONDUITS = {
  ["pipe"] = true,
  ["pipe-to-ground"] = true,
  ["storage-tank"] = true,
  ["pump"] = true,
}

local function log(msg)
  raw_log("fopt-bench: " .. tostring(msg))
end

local function json_safe(t, depth)
  depth = depth or 0
  if depth > 8 then return nil end
  local ty = type(t)
  if ty ~= "table" then
    if ty == "number" or ty == "string" or ty == "boolean" then return t end
    return nil
  end
  local out = {}
  for k, v in pairs(t) do
    local sv = json_safe(v, depth + 1)
    if sv ~= nil then
      if type(k) == "number" then out[k] = sv else out[tostring(k)] = sv end
    end
  end
  return out
end

local function request_json_string()
  if type(BENCH_REQUEST_JSON) == "string" and BENCH_REQUEST_JSON ~= "" then
    return BENCH_REQUEST_JSON
  end
  if type(script.test_arg) == "string" and script.test_arg ~= "" then
    return script.test_arg
  end
  return nil
end

local function parse_request()
  local arg = request_json_string()
  if not arg then error("missing inline JSON request") end
  local req = helpers.json_to_table(arg)
  if type(req) ~= "table" then error("invalid inline JSON request") end
  return req
end

local function cfg_num(req, keys, default)
  local sources = { req, req.config or {} }
  for _, src in ipairs(sources) do
    for _, k in ipairs(keys) do
      local v = src[k]
      if type(v) == "number" then return v end
    end
  end
  return default
end

local function add_error(errors, msg)
  errors[#errors + 1] = tostring(msg)
  log("SETUP ERROR: " .. tostring(msg))
end

local function setup_surface(req)
  local name = "factorio-opt-bench-surface"
  local existing = game.surfaces[name]
  if existing then existing.clear(true) end
  local surface = game.surfaces[name] or game.create_surface(name, {
    seed = 1,
    default_enable_all_autoplace_controls = false,
    no_enemies_mode = true,
    peaceful_mode = true,
    cliff_settings = { cliff_elevation_0 = 1000, cliff_elevation_interval = 1000 },
    property_expression_names = {
      elevation = "0",
      temperature = "0",
      moisture = "0",
      aux = "0",
    },
  })
  surface.generate_with_lab_tiles = true
  surface.no_enemies_mode = true
  surface.peaceful_mode = true
  surface.always_day = true
  surface.freeze_daytime = true
  pcall(function() surface.override_pollution_type = {} end)
  surface.clear_pollution()
  for _, other in pairs(game.surfaces) do
    if other.name ~= name and other.valid then
      pcall(function() other.clear(true) end)
    end
  end
  return surface
end

local function generate_area(surface, min_x, min_y, max_x, max_y)
  local cx = (min_x + max_x) / 2
  local cy = (min_y + max_y) / 2
  local dx = max_x - min_x
  local dy = max_y - min_y
  local radius = math.ceil((math.max(dx, dy) / 2 + 96) / 32) + 2
  surface.request_to_generate_chunks({ x = cx, y = cy }, radius)
  surface.force_generate_chunk_requests()
end

local function clear_surface_entities(surface, min_x, min_y, max_x, max_y)
  local area = { { min_x - 160, min_y - 160 }, { max_x + 160, max_y + 160 } }
  for _, e in ipairs(surface.find_entities_filtered{ area = area }) do
    if e.valid then e.destroy() end
  end
  pcall(function() surface.destroy_decoratives{} end)
  surface.clear_pollution()
end

local function set_lab_tiles(surface, min_x, min_y, max_x, max_y)
  local tiles = {}
  for tx = min_x - 2, max_x + 1 do
    for ty = min_y - 2, max_y + 1 do
      tiles[#tiles + 1] = { name = "lab-dark-1", position = { x = tx, y = ty } }
    end
  end
  if #tiles > 0 then
    local ok, err = pcall(function()
      surface.set_tiles(tiles, false, true, true)
    end)
    if not ok then log("set_tiles failed: " .. tostring(err)) end
  end
end

local function apply_research(force, setup_errors)
  local tech_names = {}
  for i = 1, 6 do tech_names[#tech_names + 1] = "research-speed-" .. i end
  for i = 1, 7 do tech_names[#tech_names + 1] = "inserter-capacity-bonus-" .. i end
  for i = 1, 3 do tech_names[#tech_names + 1] = "worker-robots-storage-" .. i end
  for i = 1, 5 do tech_names[#tech_names + 1] = "worker-robots-speed-" .. i end
  for i = 1, 7 do tech_names[#tech_names + 1] = "braking-force-" .. i end
  for _, n in ipairs(tech_names) do
    local t = force.technologies[n]
    if t then
      t.researched = true
    elseif setup_errors then
      add_error(setup_errors, "missing contract research technology: " .. n)
    end
  end
  force.reset_technology_effects()
  pcall(function() force.enable_all_recipes() end)
  local custom = force.technologies["factorio-opt-benchmark-tech"]
  if custom then
    custom.enabled = true
    local ok_add = pcall(function() force.add_research("factorio-opt-benchmark-tech") end)
    pcall(function() force.research_progress = 0 end)
    if not ok_add or not force.current_research or force.current_research.name ~= "factorio-opt-benchmark-tech" then
      if setup_errors then
        add_error(setup_errors, "failed to activate factorio-opt-benchmark-tech research")
      end
    end
  else
    if setup_errors then
      add_error(setup_errors, "missing factorio-opt-benchmark-tech technology")
    end
  end
  return tech_names
end

local function extract_blueprint(req)
  local bp = req.blueprint
  if type(bp) == "string" then
    error("blueprint must be decoded by runner before passing to scenario")
  end
  if type(bp) ~= "table" then return nil end
  if bp.blueprint then return bp.blueprint end
  if bp.blueprint_book then
    local book = bp.blueprint_book
    local list = book.blueprints or {}
    local active_idx = book.active_index or 0
    for _, item in ipairs(list) do
      if type(item) == "table" and item.index == active_idx and item.blueprint then
        return item.blueprint
      end
    end
    local chosen = list[active_idx + 1] or list[1]
    if chosen and chosen.blueprint then return chosen.blueprint end
    for _, item in ipairs(list) do
      if type(item) == "table" and item.blueprint then return item.blueprint end
    end
  end
  if bp.entities then return bp end
  return nil
end

local function insert_into_inventory(inv, item, count, quality)
  if not inv or count <= 0 then return 0 end
  local ok, inserted = pcall(function()
    local filter = { name = item, count = count }
    if quality and quality ~= "normal" then filter.quality = quality end
    return inv.insert(filter)
  end)
  if ok and inserted and inserted > 0 then return inserted end
  ok, inserted = pcall(function() return inv.insert({ name = item, count = count }) end)
  if ok and inserted then return inserted end
  return 0
end

local function fulfill_insert_plans(ent, be, setup_errors, robot_tracker)
  local inserted_by_item = {}
  local plans = be.items
  if type(plans) ~= "table" then return inserted_by_item end
  for _, plan in ipairs(plans) do
    local id = plan.id or plan.item
    local item = nil
    local quality = "normal"
    if type(id) == "table" then
      item = id.name or id[1]
      quality = id.quality or "normal"
    elseif type(id) == "string" then
      item = id
    else
      item = plan.name
    end
    if item then
      local entries = (plan.items and plan.items.in_inventory) or {}
      local total = 0
      for _, pos in ipairs(entries) do
        local c = pos.count or 1
        if type(c) == "number" and c > 0 then total = total + c end
      end
      if #entries == 0 then total = plan.count or 1 end

      local is_module = item:find("module") ~= nil
      local is_robot = item == "logistic-robot" or item == "construction-robot"
      local is_science = item:find("science%-pack") ~= nil
      local inserted_total = 0

      if is_robot and ent.name == "roboport" then
        if robot_tracker then
          robot_tracker.expected = robot_tracker.expected + total
        end
        local inv = ent.get_inventory(defines.inventory.roboport_robot)
        local before_cnt = (inv and inv.get_item_count(item)) or 0
        inserted_total = inserted_total + insert_into_inventory(inv, item, total, quality)
        local after_cnt = (inv and inv.get_item_count(item)) or 0
        local verified = math.max(0, after_cnt - before_cnt)
        if robot_tracker then
          robot_tracker.inserted = robot_tracker.inserted + verified
        end
        if verified < total and setup_errors then
          add_error(setup_errors, string.format(
            "roboport robot readback mismatch for %s at (%.1f,%.1f): expected %d, verified %d",
            item, ent.position.x, ent.position.y, total, verified
          ))
        end
      elseif is_module then
        local inv = nil
        pcall(function() inv = ent.get_module_inventory() end)
        inserted_total = inserted_total + insert_into_inventory(inv, item, total, quality)
      elseif is_science and ent.name == "lab" then
        local inv = ent.get_inventory(defines.inventory.lab_input)
        inserted_total = inserted_total + insert_into_inventory(inv, item, total, quality)
      else
        for _, pos in ipairs(entries) do
          local inv_index = pos.inventory
          local inv = nil
          if inv_index then pcall(function() inv = ent.get_inventory(inv_index) end) end
          if inv then
            inserted_total = inserted_total + insert_into_inventory(inv, item, pos.count or 1, quality)
          end
        end
      end

      if inserted_total < total and not (is_robot and ent.name == "roboport") then
        local remaining = total - inserted_total
        local candidates = {}
        if ent.name == "lab" then
          candidates[#candidates + 1] = ent.get_inventory(defines.inventory.lab_input)
        end
        if is_module then
          local mi = nil
          pcall(function() mi = ent.get_module_inventory() end)
          candidates[#candidates + 1] = mi
        end
        candidates[#candidates + 1] = ent.get_inventory(defines.inventory.chest)
        candidates[#candidates + 1] = ent.get_inventory(defines.inventory.cargo_wagon)
        for _, inv in ipairs(candidates) do
          if inv and remaining > 0 then
            local got = insert_into_inventory(inv, item, remaining, quality)
            remaining = remaining - got
            inserted_total = inserted_total + got
            if remaining <= 0 then break end
          end
        end
      end

      inserted_by_item[item] = (inserted_by_item[item] or 0) + inserted_total
      if inserted_total < total and setup_errors and not (is_robot and ent.name == "roboport") then
        add_error(setup_errors, string.format(
          "insert plan shortfall on %s at (%.1f,%.1f) for %s: expected %d, inserted %d",
          ent.name, ent.position.x, ent.position.y, item, total, inserted_total
        ))
      end
    end
  end
  return inserted_by_item
end

local function apply_request_filters(ent, be, setup_errors)
  if be.request_from_buffers ~= nil then
    pcall(function() ent.request_from_buffers = be.request_from_buffers end)
  end
  local rf = be.request_filters
  if not rf then return end
  local sections = rf.sections or rf
  if type(sections) ~= "table" then return end
  local secs = nil
  pcall(function() secs = ent.get_logistic_sections() end)
  if not secs then
    if setup_errors then
      add_error(setup_errors, string.format(
        "entity %s at (%.1f,%.1f) has no logistic sections for request_filters",
        ent.name, ent.position.x, ent.position.y
      ))
    end
    return
  end
  for si, sec_data in ipairs(sections) do
    if type(sec_data) == "table" then
      -- Factorio 2.1 LuaLogisticSections.get_section is 1-based!
      local sec_idx = sec_data.index or si
      local section = nil
      local ok_get, got = pcall(function() return secs.get_section(sec_idx) end)
      if ok_get and got then
        section = got
      else
        local ok_add, added = pcall(function() return secs.add_section(sec_data.group) end)
        if ok_add and added then section = added end
      end
      if not section then
        if setup_errors then
          add_error(setup_errors, string.format(
            "failed to get/add logistic section %d on %s at (%.1f,%.1f)",
            sec_idx, ent.name, ent.position.x, ent.position.y
          ))
        end
      else
        if sec_data.active ~= nil and section.active ~= nil then
          pcall(function() section.active = sec_data.active end)
        end
        local filters = sec_data.filters or {}
        for fi, f in ipairs(filters) do
          if type(f) == "table" and f.name then
            local slot_idx = f.index or fi
            local min_val = f.count or f.min or 1
            local slot_spec = {
              value = { name = f.name, quality = f.quality or "normal" },
              min = min_val,
            }
            if f.max_count ~= nil or f.max ~= nil then
              slot_spec.max = f.max_count or f.max
            end
            local ok_set = pcall(function() section.set_slot(slot_idx, slot_spec) end)
            local ok_rb, rb = pcall(function() return section.get_slot(slot_idx) end)
            local rb_name = rb and rb.value and (rb.value.name or rb.value)
            if not (ok_set and ok_rb and rb_name == f.name and rb.min == min_val) then
              if setup_errors then
                add_error(setup_errors, string.format(
                  "request_filter readback mismatch on %s at (%.1f,%.1f) section %d slot %d (%s)",
                  ent.name, ent.position.x, ent.position.y, sec_idx, slot_idx, tostring(f.name)
                ))
              end
            end
          end
        end
      end
    end
  end
end

local function apply_entity_settings(ent, be, setup_errors, robot_tracker)
  if not ent or not ent.valid then return {} end
  if be.recipe and ent.type ~= "furnace" then
    local ok_rec = pcall(function() ent.set_recipe(be.recipe) end)
    local ok_rb, rb = pcall(function() return ent.get_recipe() end)
    if not (ok_rec and ok_rb and rb and rb.name == be.recipe) then
      if setup_errors then
        add_error(setup_errors, string.format(
          "set_recipe readback mismatch on %s at (%.1f,%.1f): expected %s",
          ent.name, ent.position.x, ent.position.y, tostring(be.recipe)
        ))
      end
    end
    -- Factorio ignores direction on assembling machines until a fluid-bearing
    -- recipe is assigned; re-apply the blueprint direction after set_recipe so
    -- rotated electric-engine-unit / processing-unit fluid ports align.
    if be.direction ~= nil then
      pcall(function() ent.direction = be.direction end)
    end
  end
  if be.station and ent.backer_name ~= nil then
    pcall(function() ent.backer_name = be.station end)
  end
  if be.bar then
    local chest = ent.get_inventory(defines.inventory.chest)
    if chest then
      -- Blueprint JSON `bar` is 0-based (# open slots); Lua set_bar is 1-based
      -- (set_bar(1) locks all slots, so bar=1 open slots requires set_bar(2)).
      local target_bar = be.bar + 1
      local ok_bar = pcall(function() chest.set_bar(target_bar) end)
      local ok_rb, rb = pcall(function() return chest.get_bar() end)
      if not (ok_bar and ok_rb and rb == target_bar) then
        if setup_errors then
          add_error(setup_errors, string.format(
            "set_bar readback mismatch on %s at (%.1f,%.1f): expected %s, got %s",
            ent.name, ent.position.x, ent.position.y,
            tostring(target_bar), tostring(rb)
          ))
        end
      end
    end
  end
  if be.input_priority then
    pcall(function() ent.splitter_input_priority = be.input_priority end)
  end
  if be.output_priority then
    pcall(function() ent.splitter_output_priority = be.output_priority end)
  end
  if be.filter then
    pcall(function()
      local fname = type(be.filter) == "table" and be.filter.name or be.filter
      ent.splitter_filter = fname
    end)
  end
  if be.filters and #be.filters > 0 and ent.set_filter then
    if ent.type == "inserter" or ent.use_filters ~= nil then
      pcall(function() ent.use_filters = (be.use_filters ~= false) end)
    end
    for i, f in ipairs(be.filters) do
      if type(f) == "table" and f.name then
        local idx = f.index or i
        local val = { name = f.name, quality = f.quality or "normal" }
        local ok_f = pcall(function() ent.set_filter(idx, val) end)
        local ok_rb, rb = pcall(function() return ent.get_filter(idx) end)
        local rb_name = type(rb) == "table" and rb.name or rb
        if not (ok_f and ok_rb and rb_name == f.name) then
          if setup_errors then
            add_error(setup_errors, string.format(
              "set_filter readback mismatch on %s at (%.1f,%.1f) slot %d (%s)",
              ent.name, ent.position.x, ent.position.y, idx, tostring(f.name)
            ))
          end
        end
      end
    end
  end
  apply_request_filters(ent, be, setup_errors)
  return fulfill_insert_plans(ent, be, setup_errors, robot_tracker)
end

local function stamp_blueprint(surface, force, bp, shift_x, shift_y, grid_x, grid_y, stamp_w, stamp_h, setup_errors)
  local stamped = {}
  local failed = {}
  local bp_entities = bp.entities or {}
  local bp_wires = bp.wires or {}
  local robot_tracker = { expected = 0, inserted = 0 }

  for gy = 0, grid_y - 1 do
    for gx = 0, grid_x - 1 do
      local ox = gx * stamp_w + shift_x
      local oy = gy * stamp_h + shift_y
      local by_number = {}

      for _, be in ipairs(bp_entities) do
        local pos = { x = (be.position and be.position.x or 0) + ox,
                      y = (be.position and be.position.y or 0) + oy }
        local dir = be.direction or defines.direction.north
        local ghost = nil
        local ghost_spec = {
          name = "entity-ghost",
          inner_name = be.name,
          position = pos,
          direction = dir,
          force = force,
          mirror = be.mirror or false,
          quality = "normal",
        }
        if be.recipe ~= nil then ghost_spec.recipe = be.recipe end
        if be.type ~= nil then ghost_spec.type = be.type end
        local ok_ghost, g = pcall(function() return surface.create_entity(ghost_spec) end)
        if ok_ghost then ghost = g end

        local ent = nil
        if ghost then
          local ok_rev, result = pcall(function()
            local overflow, revived, proxy = ghost.revive()
            return { overflow, revived, proxy }
          end)
          if ok_rev and result then ent = result[2] end
          if not ent and ghost.valid then pcall(function() ghost.destroy() end) end
        end

        if not ent then
          local create_spec = {
            name = be.name,
            position = pos,
            direction = dir,
            force = force,
            mirror = be.mirror or false,
          }
          if be.recipe ~= nil then create_spec.recipe = be.recipe end
          if be.type ~= nil then create_spec.type = be.type end
          local ok_create, created = pcall(function() return surface.create_entity(create_spec) end)
          if ok_create then ent = created end
        end

        if ent and ent.valid then
          if be.type ~= nil and (ent.type == "underground-belt" or ent.type == "loader") then
            local ok_bt, bt = pcall(function() return ent.belt_to_ground_type end)
            if not (ok_bt and bt == be.type) then
              add_error(setup_errors, string.format(
                "underground belt type mismatch on %s at (%.1f,%.1f): expected %s, got %s",
                be.name, pos.x, pos.y, tostring(be.type), tostring(bt)
              ))
            end
          end
          local preloaded = apply_entity_settings(ent, be, setup_errors, robot_tracker)
          if be.entity_number then by_number[be.entity_number] = ent end
          stamped[#stamped + 1] = {
            entity = ent,
            bp = be,
            gx = gx,
            gy = gy,
            preloaded_items = preloaded,
          }
        else
          failed[#failed + 1] = { name = be.name, x = pos.x, y = pos.y }
          add_error(setup_errors, string.format(
            "failed to place entity %s at (%.1f,%.1f)",
            tostring(be.name), pos.x, pos.y
          ))
        end
      end

      for _, w in ipairs(bp_wires) do
        if type(w) == "table" and #w >= 4 then
          local a = by_number[w[1]]
          local b = by_number[w[3]]
          if a and b then
            local ok_w, res_w = pcall(function()
              local ca = a.get_wire_connector(w[2], true)
              local cb = b.get_wire_connector(w[4], true)
              if ca and cb then return ca.connect_to(cb, true) end
              return false
            end)
            if not (ok_w and res_w == true) then
              add_error(setup_errors, string.format(
                "blueprint wire connection failed between entity %s and %s",
                tostring(w[1]), tostring(w[3])
              ))
            end
          else
            add_error(setup_errors, string.format(
              "blueprint wire references missing entity (%s -> %s)",
              tostring(w[1]), tostring(w[3])
            ))
          end
        end
      end
    end
  end

  return stamped, failed, robot_tracker
end

local function is_electric_consumer(ent)
  if not ent or not ent.valid then return false end
  if ent.type == "electric-pole" or ent.name == "electric-energy-interface" then
    return false
  end
  local ok, has_es = pcall(function()
    return ent.prototype ~= nil and ent.prototype.electric_energy_source_prototype ~= nil
  end)
  return ok and has_es == true
end

local function engine_fluid_filter(ent, fb_index)
  local ok_s, seg = pcall(function() return ent.get_fluid_segment_filter(fb_index) end)
  if ok_s and seg then
    local name = type(seg) == "string" and seg or (type(seg) == "table" and seg.name) or (type(seg) == "userdata" and seg.name)
    if type(name) == "string" and name ~= "" then
      return name
    end
  end
  local ok_f, filt = pcall(function() return ent.get_fluid_filter(fb_index) end)
  if ok_f and filt then
    local name = type(filt) == "string" and filt or (type(filt) == "table" and filt.name) or (type(filt) == "userdata" and filt.name)
    if type(name) == "string" and name ~= "" then
      return name
    end
  end
  -- Compatibility fallback for unit-test mocks exposing LuaFluidBox helpers.
  local ok_l, locked = pcall(function() return ent.fluidbox.get_locked_fluid(fb_index) end)
  if ok_l and type(locked) == "string" and locked ~= "" then
    return locked
  end
  local ok_m, mfilt = pcall(function() return ent.fluidbox.get_filter(fb_index) end)
  if ok_m and type(mfilt) == "table" and type(mfilt.name) == "string" and mfilt.name ~= "" then
    return mfilt.name
  end
  return nil
end

local function resolve_contract_fluid(ent, fb_index, setup_errors)
  -- Direct engine filter on this fluidbox takes precedence.
  local direct = engine_fluid_filter(ent, fb_index)
  if not PASSIVE_CONDUITS[ent.name] then
    -- Production machines: strictly trust engine filter on this exact box;
    -- never guess from other recipe ingredients or default chemical plants to water.
    if direct and CONTRACT_PIPE_FLUIDS[direct] then return direct end
    return nil
  end
  if direct then
    if CONTRACT_PIPE_FLUIDS[direct] then return direct end
    return nil
  end

  -- Passive conduit without a locked fluid yet: iterative BFS through passive
  -- conduits only (never traversing through production machines).
  local queue = { { ent = ent, idx = fb_index } }
  local head = 1
  local visited = {}
  local found = {}
  local found_list = {}

  local function mark_visited(e, idx)
    local k = tostring(e.unit_number or 0) .. ":" .. tostring(idx or 1)
    if visited[k] then return false end
    visited[k] = true
    return true
  end
  mark_visited(ent, fb_index)

  while head <= #queue do
    local cur = queue[head]
    head = head + 1
    local ok_n, neighbours = pcall(function() return cur.ent.get_fluid_box_neighbours(cur.idx) end)
    if ok_n and neighbours then
      for _, rec in ipairs(neighbours) do
        local nent = rec.entity
        local nidx = rec.index or 1
        if nent and nent.valid and mark_visited(nent, nidx) then
          local nf = engine_fluid_filter(nent, nidx)
          if nf then
            if not found[nf] then
              found[nf] = true
              found_list[#found_list + 1] = nf
            end
          end
          if PASSIVE_CONDUITS[nent.name] then
            queue[#queue + 1] = { ent = nent, idx = nidx }
          end
        end
      end
    end
  end

  if #found_list > 1 then
    add_error(setup_errors, string.format(
      "ambiguous mixed fluid network at %s (%.1f,%.1f): %s",
      ent.name, ent.position.x, ent.position.y, table.concat(found_list, ", ")
    ))
    return nil
  end
  if #found_list == 1 and CONTRACT_PIPE_FLUIDS[found_list[1]] then
    return found_list[1]
  end
  return nil
end

local function establish_external_power(surface, force, grid_w, grid_h, stamped, setup_errors)
  -- Snapshot electric consumers already covered by internal substations BEFORE
  -- creating any external poles (electric_network_id is non-nil as soon as an
  -- internal substation covers an entity, even before a power producer exists).
  local pre_covered = {}
  for _, rec in ipairs(stamped) do
    local e = rec.entity
    if is_electric_consumer(e) then
      local ok_c, net_id = pcall(function() return e.electric_network_id end)
      if ok_c and net_id ~= nil then pre_covered[e.unit_number] = true end
    end
  end

  local subs = {}
  for _, rec in ipairs(stamped) do
    if rec.entity.valid and rec.entity.name == "substation" then
      subs[#subs + 1] = rec.entity
    end
  end

  local function pole_connector(p)
    local c = nil
    pcall(function() c = p.get_wire_connector(defines.wire_connector_id.pole_copper, true) end)
    return c
  end

  local function connect_legal(a, b)
    if not (a and b and a.valid and b.valid) then return false end
    local ca, cb = pole_connector(a), pole_connector(b)
    if not (ca and cb) then return false end
    local ok_c, already = pcall(function() return ca.is_connected_to(cb) end)
    if ok_c and already then return true end
    local ok, res = pcall(function() return ca.connect_to(cb, false) end)
    if ok and res == true then return true end
    ok_c, already = pcall(function() return ca.is_connected_to(cb) end)
    return ok_c and already == true
  end

  -- Perimeter bus sits 4 tiles outside [0, grid_w] x [0, grid_h].
  -- Big electric pole supply radius is 2 tiles, so 4 tiles guarantees >= 2 tiles
  -- of clearance from the stamp bbox (zero external power leak).
  local margin = 4.0
  local left_x = -margin
  local right_x = grid_w + margin
  local top_y = -margin
  local bottom_y = grid_h + margin

  -- Collect horizontal through-rail rows so perimeter poles step over tracks.
  local rail_ys = {}
  local rail_y_seen = {}
  for _, rec in ipairs(stamped) do
    local e = rec.entity
    if e.valid and e.name == "straight-rail" and (e.direction == 4 or e.direction == 12) then
      local ry = math.floor(e.position.y + 0.5)
      if not rail_y_seen[ry] then
        rail_y_seen[ry] = true
        rail_ys[#rail_ys + 1] = ry
      end
    end
  end

  local eii_pos = { x = left_x - 30.0, y = top_y - 24.0 }
  local eii = surface.create_entity{
    name = "electric-energy-interface",
    position = eii_pos,
    force = force,
  }
  if eii then
    pcall(function()
      eii.electric_interface_mode = defines.electric_interface_mode.primary_output
      eii.power_production = 1e12
    end)
  else
    add_error(setup_errors, "failed to create external electric-energy-interface")
  end

  local poles_created = 0
  local function make_big_pole(x, y)
    local py = y
    if math.abs(x - left_x) < 1.0 or math.abs(x - right_x) < 1.0 then
      for _, ry in ipairs(rail_ys) do
        if math.abs(py - ry) < 2.6 then
          py = ry + 4.0
          break
        end
      end
    end
    local p = surface.create_entity{ name = "big-electric-pole", position = { x = x, y = py }, force = force }
    if p then
      poles_created = poles_created + 1
    else
      add_error(setup_errors, string.format("failed to create external big-electric-pole at (%.1f,%.1f)", x, py))
    end
    return p
  end

  -- Feeder from EII at (left_x - 30, top_y - 24) to corner (left_x, top_y).
  -- Big electric pole supply radius is 2 tiles, so feeder_pole must sit within 2 tiles of EII.
  local feeder_pole = make_big_pole(left_x - 28.0, top_y - 24.0)
  local feeder_mid = make_big_pole(left_x - 14.0, top_y - 12.0)

  -- Build perimeter ring of big electric poles spaced <= 24 tiles (reach = 32)
  local step = 24.0
  local ring = {}
  local function add_segment(x1, y1, x2, y2, include_start, include_end)
    local dx, dy = x2 - x1, y2 - y1
    local dist = math.sqrt(dx * dx + dy * dy)
    local n = math.max(1, math.ceil(dist / step))
    local start_k = include_start and 0 or 1
    local end_k = include_end and n or (n - 1)
    for k = start_k, end_k do
      local t = k / n
      ring[#ring + 1] = make_big_pole(x1 + dx * t, y1 + dy * t)
    end
  end

  add_segment(left_x, top_y, right_x, top_y, true, true)
  add_segment(right_x, top_y, right_x, bottom_y, false, true)
  add_segment(right_x, bottom_y, left_x, bottom_y, false, true)
  add_segment(left_x, bottom_y, left_x, top_y, false, false)

  -- Wire feeder -> feeder_mid -> ring[1] and wire ring sequentially with legal reach check
  if feeder_pole and feeder_mid then
    if not connect_legal(feeder_pole, feeder_mid) then
      add_error(setup_errors, "failed to legally wire external EII feeder pole to mid pole")
    end
  end
  if feeder_mid and ring[1] then
    if not connect_legal(feeder_mid, ring[1]) then
      add_error(setup_errors, "failed to legally wire external EII mid pole to perimeter bus")
    end
  end
  for i = 2, #ring do
    if ring[i - 1] and ring[i] then
      if not connect_legal(ring[i - 1], ring[i]) then
        add_error(setup_errors, "failed to legally wire external perimeter bus poles")
      end
    end
  end
  if #ring >= 3 and ring[#ring] and ring[1] then
    if not connect_legal(ring[#ring], ring[1]) then
      add_error(setup_errors, "failed to legally close external perimeter bus ring")
    end
  end

  -- Legally connect perimeter poles to stamped substations within 18-tile reach
  local wired = 0
  for _, sub in ipairs(subs) do
    local best = nil
    local best_d2 = 1e18
    for _, p in ipairs(ring) do
      if p and p.valid then
        local dx = p.position.x - sub.position.x
        local dy = p.position.y - sub.position.y
        local d2 = dx * dx + dy * dy
        if d2 < best_d2 then
          best_d2 = d2
          best = p
        end
      end
    end
    if best and best_d2 <= (18.0 * 18.0 + 1e-4) then
      if connect_legal(best, sub) then
        wired = wired + 1
      end
    end
  end

  -- Detect external power leaks (consumers not covered before external poles
  -- that became covered after external poles were placed).
  local power_leaks = 0
  for _, rec in ipairs(stamped) do
    local e = rec.entity
    if is_electric_consumer(e) and not pre_covered[e.unit_number] then
      local ok_c, net_id = pcall(function() return e.electric_network_id end)
      if ok_c and net_id ~= nil then
        power_leaks = power_leaks + 1
        add_error(setup_errors, string.format(
          "external power leak into stamped %s at (%.1f,%.1f)",
          e.name, e.position.x, e.position.y
        ))
      end
    end
  end

  local eii_net_id = nil
  if eii and eii.valid then
    pcall(function() eii_net_id = eii.electric_network_id end)
  end

  return {
    substations = #subs,
    wired_substations = wired,
    external_poles = poles_created,
    eii_connected = eii ~= nil and eii.electric_network ~= nil,
    eii_network_id = eii_net_id,
    eii_position = eii_pos,
    power_leak_count = power_leaks,
  }
end

local function setup_fluid_supply(surface, force, grid_w, grid_h, stamped, setup_errors)
  local placed = {}
  local count = 0
  local fluids = {}
  local function outside(tp)
    return tp.x < -0.01 or tp.x > grid_w + 0.01 or tp.y < -0.01 or tp.y > grid_h + 0.01
  end
  for _, rec in ipairs(stamped) do
    local ent = rec.entity
    if ent.valid then
      local num_boxes = 0
      pcall(function() num_boxes = ent.fluids_count or 0 end)
      for i = 1, num_boxes do
        local conns = nil
        pcall(function() conns = ent.get_fluid_box_pipe_connections(i) end)
        if conns then
          for _, c in ipairs(conns) do
            local is_input = c.flow_direction == "input" or c.flow_direction == "input-output"
            if is_input and not c.target and c.target_position then
              local tp = c.target_position
              if outside(tp) then
                local key = string.format("%.3f:%.3f", tp.x, tp.y)
                if not placed[key] then
                  local fluid = resolve_contract_fluid(ent, i, setup_errors)
                  if fluid then
                    local pipe = surface.create_entity{
                      name = "infinity-pipe",
                      position = { x = tp.x, y = tp.y },
                      direction = defines.direction.north,
                      force = force,
                    }
                    if not pipe then
                      add_error(setup_errors, string.format(
                        "failed to place infinity-pipe for %s at (%.1f,%.1f)",
                        fluid, tp.x, tp.y
                      ))
                    else
                      local ok_set = pcall(function()
                        pipe.set_infinity_pipe_filter{ name = fluid, percentage = 1.0, mode = "at-least" }
                      end)
                      local ok_rb, rb = pcall(function() return pipe.get_infinity_pipe_filter() end)
                      if not (ok_set and ok_rb and rb and rb.name == fluid) then
                        add_error(setup_errors, string.format(
                          "infinity-pipe filter readback failed for %s at (%.1f,%.1f)",
                          fluid, tp.x, tp.y
                        ))
                      else
                        placed[key] = fluid
                        fluids[fluid] = (fluids[fluid] or 0) + 1
                        count = count + 1
                      end
                    end
                  end
                end
              end
            end
          end
        end
      end
    end
  end
  return { pipes = count, fluids = fluids }
end

local function replenish_wagon_entry(entry)
  local w = entry.entity
  if not (w and w.valid) then return 0 end
  local inv = w.get_inventory(defines.inventory.cargo_wagon)
  if not inv then return 0 end
  local added = 0
  for _, spec in ipairs(entry.items or {}) do
    local cur = inv.get_item_count(spec.name)
    local deficit = (spec.target or 0) - cur
    if deficit > 0 then
      local got = insert_into_inventory(inv, spec.name, deficit)
      added = added + got
      if got < deficit then
        -- Clamp the target to what physically fit so we do not retry a doomed
        -- over-capacity insert every refill interval.
        spec.target = cur + got
      end
    end
  end
  return added
end

local function replenish_all_wagons(supply_wagons)
  if not supply_wagons then return 0 end
  local total = 0
  for _, entry in ipairs(supply_wagons) do
    total = total + replenish_wagon_entry(entry)
  end
  return total
end

-- Factorio 2.1.25 exact 14-tile-radius clockwise 90-degree rail curves.
local function place_turn_E_to_S(s, f, x, y)
  s.create_entity{ name = "curved-rail-a", position = { x = x + 3, y = y }, direction = 6, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x + 8, y = y + 2 }, direction = 6, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x + 12, y = y + 6 }, direction = 0, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = x + 14, y = y + 11 }, direction = 0, force = f }
  return x + 14, y + 14
end

local function place_turn_S_to_W(s, f, x, y)
  s.create_entity{ name = "curved-rail-a", position = { x = x, y = y + 3 }, direction = 10, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x - 2, y = y + 8 }, direction = 10, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x - 6, y = y + 12 }, direction = 4, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = x - 11, y = y + 14 }, direction = 4, force = f }
  return x - 14, y + 14
end

local function place_turn_W_to_N(s, f, x, y)
  s.create_entity{ name = "curved-rail-a", position = { x = x - 3, y = y }, direction = 14, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x - 8, y = y - 2 }, direction = 14, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x - 12, y = y - 6 }, direction = 8, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = x - 14, y = y - 11 }, direction = 8, force = f }
  return x - 14, y - 14
end

local function place_turn_N_to_E(s, f, x, y)
  s.create_entity{ name = "curved-rail-a", position = { x = x, y = y - 3 }, direction = 2, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x + 2, y = y - 8 }, direction = 2, force = f }
  s.create_entity{ name = "curved-rail-b", position = { x = x + 6, y = y - 12 }, direction = 12, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = x + 11, y = y - 14 }, direction = 12, force = f }
  return x + 14, y - 14
end

local function allocate_wagon_slots(manifest, total_slots)
  total_slots = total_slots or 40
  if not manifest or #manifest == 0 then return {} end
  local sum_w = 0
  for _, m in ipairs(manifest) do sum_w = sum_w + math.max(1, m.weight or 1) end
  local out = {}
  local used = 0
  for i, m in ipairs(manifest) do
    local w = math.max(1, m.weight or 1)
    local slots = math.max(1, math.floor(total_slots * w / sum_w))
    out[i] = { name = m.name, slots = slots, weight = w }
    used = used + slots
  end
  -- Trim or top up to exact total_slots
  while used > total_slots do
    local best = 1
    for i = 2, #out do if out[i].slots > out[best].slots then best = i end end
    if out[best].slots <= 1 then break end
    out[best].slots = out[best].slots - 1
    used = used - 1
  end
  local idx = 1
  while used < total_slots do
    out[idx].slots = out[idx].slots + 1
    used = used + 1
    idx = (idx % #out) + 1
  end
  return out
end

local function configure_wagon_slots(wagon, alloc)
  local inv = wagon and wagon.get_inventory and wagon.get_inventory(defines.inventory.cargo_wagon)
  if not inv then return 0 end
  local slot = 1
  local inserted = 0
  for _, a in ipairs(alloc) do
    local proto = prototypes and prototypes.item and prototypes.item[a.name]
    local stack = (proto and proto.stack_size) or 100
    for _ = 1, a.slots do
      if slot > 40 then break end
      pcall(function() inv.set_filter(slot, a.name) end)
      slot = slot + 1
    end
    inserted = inserted + insert_into_inventory(inv, a.name, a.slots * stack)
  end
  return inserted
end

local function place_depot_loaders(surface, force, wagon_cx, ry, alloc)
  if not alloc or #alloc == 0 then return end
  -- Assign up to 12 bulk inserters (6 north + 6 south) across this wagon's items.
  local loader_positions = {}
  for dx = -2, 2 do
    loader_positions[#loader_positions + 1] = { x = wagon_cx + dx + 0.5, iy = ry - 1.5, cy = ry - 2.5, dir = 0 }
    loader_positions[#loader_positions + 1] = { x = wagon_cx + dx + 0.5, iy = ry + 1.5, cy = ry + 2.5, dir = 8 }
  end
  for i, pos in ipairs(loader_positions) do
    local item_name = alloc[((i - 1) % #alloc) + 1].name
    local ch = surface.create_entity{ name = "infinity-chest", position = { x = pos.x, y = pos.cy }, force = force }
    if ch then
      pcall(function()
        ch.set_infinity_container_filter(1, { name = item_name, count = 500, mode = "at-least" })
      end)
    end
    surface.create_entity{ name = "bulk-inserter", position = { x = pos.x, y = pos.iy }, direction = pos.dir, force = force }
  end
end

-- Depot bays are Factorio 2.1.25 ry + 6 pull-off sidings, the same geometry the
-- stamped station sidings use. `split` is the (even) x of the split curve's
-- centre on the mainline; bay 1 exits at split + 61.5 = -36.5, clear of the
-- stamp entry, and each further bay sits DEPOT_PITCH tiles west.
local DEPOT_PITCH = 72
local function depot_split_x(g_idx)
  return -98 - (g_idx - 1) * DEPOT_PITCH
end

local function clear_exact_area(surface, min_x, min_y, max_x, max_y)
  for _, e in ipairs(surface.find_entities_filtered{ area = { { min_x, min_y }, { max_x, max_y } } }) do
    local p = e.valid and e.position
    if p and p.x >= min_x and p.x <= max_x and p.y >= min_y and p.y <= max_y then
      e.destroy()
    end
  end
end

-- Lays one depot siding off the eastbound mainline at row `ry` and returns the
-- depot stop x. Footprint: x in [split - 5, split + 62], y in [ry - 1, ry + 9).
local function place_depot_siding(s, f, split, ry)
  local y_side = ry + 6
  s.create_entity{ name = "curved-rail-a", position = { x = split, y = ry }, direction = 6, force = f }
  s.create_entity{ name = "half-diagonal-rail", position = { x = split + 5, y = ry + 2 }, direction = 6, force = f }
  s.create_entity{ name = "half-diagonal-rail", position = { x = split + 9, y = ry + 4 }, direction = 6, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = split + 14, y = y_side }, direction = 14, force = f }
  for x = split + 17, split + 41, 2 do
    s.create_entity{ name = "straight-rail", position = { x = x, y = y_side }, direction = 4, force = f }
  end
  s.create_entity{ name = "curved-rail-a", position = { x = split + 44, y = y_side }, direction = 4, force = f }
  s.create_entity{ name = "half-diagonal-rail", position = { x = split + 49, y = ry + 4 }, direction = 4, force = f }
  s.create_entity{ name = "half-diagonal-rail", position = { x = split + 53, y = ry + 2 }, direction = 4, force = f }
  s.create_entity{ name = "curved-rail-a", position = { x = split + 58, y = ry }, direction = 12, force = f }
  -- Mainline (right-hand side, y = ry + 1.5): entry chain, bypass, merge chain, exit.
  s.create_entity{ name = "rail-chain-signal", position = { x = split - 4.5, y = ry + 1.5 }, direction = 12, force = f }
  s.create_entity{ name = "rail-signal", position = { x = split + 16.5, y = ry + 1.5 }, direction = 12, force = f }
  s.create_entity{ name = "rail-chain-signal", position = { x = split + 40.5, y = ry + 1.5 }, direction = 12, force = f }
  s.create_entity{ name = "rail-signal", position = { x = split + 61.5, y = ry + 1.5 }, direction = 12, force = f }
  -- Siding: entry signal behind the parked consist, exit chain ahead of the stop.
  s.create_entity{ name = "rail-signal", position = { x = split + 17.5, y = y_side + 1.5 }, direction = 12, force = f }
  s.create_entity{ name = "rail-chain-signal", position = { x = split + 40.5, y = y_side + 1.5 }, direction = 12, force = f }
  return split + 39
end

local function setup_train_supply(surface, force, grid_w, grid_h, stamped, setup_errors)
  local east_stops = {}
  local wagon_recs = {}
  local existing_locos = {}
  local east_rail_set = {}
  local curve_a = {}

  for _, rec in ipairs(stamped) do
    if rec.entity.valid then
      local n = rec.entity.name
      if n == "train-stop" and (rec.entity.direction or 0) == 4 then
        east_stops[#east_stops + 1] = rec
      elseif n == "cargo-wagon" then
        wagon_recs[#wagon_recs + 1] = rec
      elseif n == "locomotive" then
        existing_locos[#existing_locos + 1] = rec.entity
      elseif n == "straight-rail" and (rec.entity.direction == 4 or rec.entity.direction == 12) then
        local rx = math.floor(rec.entity.position.x + 0.5)
        local ry = math.floor(rec.entity.position.y + 0.5)
        east_rail_set[rx .. ":" .. ry] = true
      elseif n == "curved-rail-a" then
        curve_a[#curve_a + 1] = rec.entity.position
      end
    end
  end

  if #east_stops == 0 and #wagon_recs == 0 then
    return {
      stops = 0,
      through_rail_rows = 0,
      automatic_trains_spawned = 0,
      blueprint_cargo_wagons = 0,
      locomotives_spawned = 0,
      supply_wagons = {},
    }
  end

  -- Group eastbound stops by their mainline through-rail row (either the stop's
  -- own rail row ry_stop = stop.y - 2, or an adjacent mainline at ry_stop - 6 / + 6
  -- feeding a pull-off station siding).
  local function is_full_row(row_y)
    for rx = 1, grid_w - 1, 2 do
      if not east_rail_set[rx .. ":" .. row_y] then
        return false
      end
    end
    return true
  end

  local rows_map = {}
  local row_ys = {}
  local handled_wagons = {}
  for _, rec in ipairs(east_stops) do
    local stop = rec.entity
    local ry_stop = math.floor(stop.position.y - 2.0 + 0.5)
    -- Walk the rail graph row by row: a siding reaches the row 6 tiles away only
    -- through a split curve west of the consist and a merge curve east of the
    -- stop, so inline stops, +-6 pull-offs and stacked ladders (ry +- 6k) all
    -- resolve to their unbroken feeding mainline; dead-end stubs never do.
    local sx = stop.position.x
    local function bracketed(row_y)
      local west, east = false, false
      for _, p in ipairs(curve_a) do
        if math.abs(p.y - row_y) < 0.6 then
          if p.x < sx - 20 then west = true end
          if p.x > sx then east = true end
        end
      end
      return west and east
    end
    local ry_main = nil
    if is_full_row(ry_stop) then ry_main = ry_stop end
    local seen = { [ry_stop] = true }
    local frontier = { ry_stop }
    local visited = 1
    while not ry_main and #frontier > 0 and visited <= 16 do
      local row = table.remove(frontier)
      for _, nxt in ipairs({ row - 6, row + 6 }) do
        if not seen[nxt] and bracketed(nxt) then
          seen[nxt] = true
          visited = visited + 1
          if is_full_row(nxt) then ry_main = nxt break end
          frontier[#frontier + 1] = nxt
        end
      end
    end
    if not ry_main then
      add_error(setup_errors, string.format(
        "eastbound_train_stop_missing_through_rail at (%.1f,%.1f) row=%d",
        stop.position.x, stop.position.y, ry_stop
      ))
      -- Mark nearby eastbound wagons as handled so we never silently refill dead-end stubs.
      for _, wrec in ipairs(wagon_recs) do
        if wrec.entity.valid and math.abs(wrec.entity.position.y - ry_stop) <= 1.5 then
          handled_wagons[wrec] = true
        end
      end
    else
      if not rows_map[ry_main] then
        rows_map[ry_main] = {}
        row_ys[#row_ys + 1] = ry_main
      end
      rows_map[ry_main][#rows_map[ry_main] + 1] = { rec = rec, ry_stop = ry_stop }
    end
  end
  table.sort(row_ys)

  local trains_spawned = 0
  local stocked_total = 0
  local row_station_names = {}

  -- Pre-group stops per row so we know the widest depot layout across all rows
  -- before laying out concentric off-stamp return loops.
  local row_group_map = {}
  local row_group_keys = {}
  local max_n_groups = 1
  for _, ry in ipairs(row_ys) do
    local stops_on_row = rows_map[ry]
    table.sort(stops_on_row, function(a, b) return a.rec.entity.position.x < b.rec.entity.position.x end)
    local group_map = {}
    local group_keys = {}
    for _, entry in ipairs(stops_on_row) do
      local bp_pos = entry.rec.bp and entry.rec.bp.position
      local gkey = bp_pos and string.format("%.1f:%.1f", bp_pos.x or 0, bp_pos.y or 0) or "single"
      if not group_map[gkey] then
        group_map[gkey] = {}
        group_keys[#group_keys + 1] = gkey
      end
      group_map[gkey][#group_map[gkey] + 1] = entry
    end
    table.sort(group_keys)
    row_group_map[ry] = group_map
    row_group_keys[ry] = group_keys
    if #group_keys > max_n_groups then
      max_n_groups = #group_keys
    end
  end

  -- Generate and tile the off-stamp yard before laying it out: six staggered
  -- bays on one mainline push the outermost loop to x ~ -500, beyond the area
  -- build_and_run prepares. Only far-west ground is cleared, so the external
  -- power feeder and fluid supply placed earlier are never touched.
  if #row_ys > 0 then
    local outer = #row_ys - 1
    local min_x = depot_split_x(max_n_groups) - 21 - outer * 10 - 40
    local max_x = (math.floor(grid_w / 2) * 2 + 1) + 16 + outer * 10 + 40
    local max_y = (math.floor(grid_h / 2) * 2 + 1) + 32 + outer * 10 + 30
    local min_y = row_ys[1] - 40
    generate_area(surface, min_x, min_y, max_x, max_y)
    clear_exact_area(surface, min_x, min_y, -60, max_y)
    set_lab_tiles(surface, min_x, min_y, -10, max_y)
    set_lab_tiles(surface, grid_w + 10, min_y, max_x, max_y)
    set_lab_tiles(surface, -10, grid_h + 10, grid_w + 10, max_y)
  end

  for idx, ry in ipairs(row_ys) do
    local row_idx = idx - 1
    -- Nest clockwise bottom-return loops concentrically: higher rows (smaller y)
    -- wrap outside lower rows so horizontal approaches/exits never intersect
    -- another row's vertical return legs.
    local nest = #row_ys - idx
    local group_map = row_group_map[ry]
    local group_keys = row_group_keys[ry]

    local n_groups = #group_keys
    local stage_x = -11
    local x_left = depot_split_x(max_n_groups) - 21 - nest * 10
    local x_right = (math.floor(grid_w / 2) * 2 + 1) + 16 + nest * 10
    local y_bot = (math.floor(grid_h / 2) * 2 + 1) + 32 + nest * 10

    -- West & east off-stamp straight approaches connected to stamped [1..grid_w-1].
    for x = x_left, -1, 2 do
      surface.create_entity{ name = "straight-rail", position = { x = x, y = ry }, direction = 4, force = force }
    end
    for x = grid_w + 1, x_right, 2 do
      surface.create_entity{ name = "straight-rail", position = { x = x, y = ry }, direction = 4, force = force }
    end

    -- 4-corner clockwise perimeter return loop.
    local sx, sy = place_turn_E_to_S(surface, force, x_right, ry)
    for y = sy, y_bot - 14, 2 do
      surface.create_entity{ name = "straight-rail", position = { x = sx, y = y }, direction = 0, force = force }
    end
    local wx, wy = place_turn_S_to_W(surface, force, sx, y_bot - 14)
    for x = wx, x_left, -2 do
      surface.create_entity{ name = "straight-rail", position = { x = x, y = wy }, direction = 4, force = force }
    end
    local nx, ny = place_turn_W_to_N(surface, force, x_left, wy)
    for y = ny, ry + 14, -2 do
      surface.create_entity{ name = "straight-rail", position = { x = nx, y = y }, direction = 0, force = force }
    end
    place_turn_N_to_E(surface, force, nx, ry + 14)

    -- Signals along all 4 sides of the off-stamp loop (right-hand side of travel).
    for y = sy, y_bot - 14, 24 do
      surface.create_entity{ name = "rail-signal", position = { x = sx - 1.5, y = y + 0.5 }, direction = 0, force = force }
    end
    for x = wx - 2, x_left + 2, -24 do
      surface.create_entity{ name = "rail-signal", position = { x = x + 0.5, y = wy - 1.5 }, direction = 4, force = force }
    end
    for y = ny, ry + 14, -24 do
      surface.create_entity{ name = "rail-signal", position = { x = nx + 1.5, y = y - 0.5 }, direction = 8, force = force }
    end
    surface.create_entity{ name = "rail-signal", position = { x = x_left + 2.5, y = ry + 1.5 }, direction = 12, force = force }
    surface.create_entity{ name = "rail-signal", position = { x = stage_x + 2.5, y = ry + 1.5 }, direction = 12, force = force }
    surface.create_entity{ name = "rail-signal", position = { x = grid_w + 4.5, y = ry + 1.5 }, direction = 12, force = force }

    local function map_to_manifest(m)
      local list = {}
      for _, item_name in ipairs(TRAIN_INPUTS) do
        if m[item_name] and m[item_name] > 0 then
          list[#list + 1] = { name = item_name, weight = m[item_name] }
        end
      end
      return list
    end

    for g_idx, gkey in ipairs(group_keys) do
      local g_stops = group_map[gkey]
      table.sort(g_stops, function(a, b) return a.rec.entity.position.x < b.rec.entity.position.x end)
      local suffix = (n_groups == 1) and ("r" .. tostring(row_idx)) or ("r" .. tostring(row_idx) .. "-g" .. tostring(g_idx - 1))
      local in_name = "fopt-in-" .. suffix
      local depot_name = "fopt-depot-" .. suffix
      row_station_names[in_name] = true
      row_station_names[depot_name] = true

      local w1_manifest_map = {}
      local w2_manifest_map = {}
      for _, entry in ipairs(g_stops) do
        local stop = entry.rec.entity
        local ry_stop = entry.ry_stop
        pcall(function() stop.backer_name = in_name end)
        pcall(function() stop.trains_limit = 1 end)
        for _, wrec in ipairs(wagon_recs) do
          if wrec.entity.valid and math.abs(wrec.entity.position.y - ry_stop) <= 1.5 then
            local dx = stop.position.x - wrec.entity.position.x
            if math.abs(dx - 10.0) <= 2.0 then
              handled_wagons[wrec] = true
              for _, item_name in ipairs(TRAIN_INPUTS) do
                local cnt = wrec.preloaded_items and wrec.preloaded_items[item_name]
                if cnt and cnt > 0 then
                  w1_manifest_map[item_name] = math.max(w1_manifest_map[item_name] or 0, cnt)
                end
              end
            elseif math.abs(dx - 17.0) <= 2.0 then
              handled_wagons[wrec] = true
              for _, item_name in ipairs(TRAIN_INPUTS) do
                local cnt = wrec.preloaded_items and wrec.preloaded_items[item_name]
                if cnt and cnt > 0 then
                  w2_manifest_map[item_name] = math.max(w2_manifest_map[item_name] or 0, cnt)
                end
              end
            end
          end
        end
      end
      for wrec, _ in pairs(handled_wagons) do
        if wrec.entity and wrec.entity.valid then
          for _, entry in ipairs(g_stops) do
            if math.abs(wrec.entity.position.y - entry.ry_stop) <= 1.5
               and math.abs(entry.rec.entity.position.x - wrec.entity.position.x) <= 20.0 then
              pcall(function() wrec.entity.destroy() end)
              break
            end
          end
        end
      end
      for _, loco in ipairs(existing_locos) do
        if loco and loco.valid then
          for _, entry in ipairs(g_stops) do
            if math.abs(loco.position.y - entry.ry_stop) <= 1.5
               and math.abs(entry.rec.entity.position.x - loco.position.x) <= 8.0 then
              pcall(function() loco.destroy() end)
              break
            end
          end
        end
      end

      -- v2 contract: every wagon and every station carries exactly one item.
      local w1_list = map_to_manifest(w1_manifest_map)
      local w2_list = map_to_manifest(w2_manifest_map)
      if #w1_list > 1 or #w2_list > 1 then
        add_error(setup_errors, string.format("mixed_cargo_wagon at station %s row=%d", in_name, ry))
        goto continue_group
      end
      if #w1_list == 1 and #w2_list == 1 and w1_list[1].name ~= w2_list[1].name then
        add_error(setup_errors, string.format(
          "mixed_cargo_station at station %s row=%d (%s/%s)", in_name, ry, w1_list[1].name, w2_list[1].name
        ))
        goto continue_group
      end
      local w1_alloc = allocate_wagon_slots(map_to_manifest(w1_manifest_map), 40)
      local w2_alloc = allocate_wagon_slots(map_to_manifest(w2_manifest_map), 40)
      -- Off-stamp Loading Depot bay on its own ry + 6 pull-off siding, so a full
      -- train waiting for a free stamp stop never blocks the mainline. Every
      -- entity stays inside [ry - 1, ry + 9): baseline mainlines are 10 apart.
      local split = depot_split_x(g_idx)
      local y_side = ry + 6
      local depot_x = place_depot_siding(surface, force, split, ry)
      local depot = surface.create_entity{ name = "train-stop", position = { x = depot_x, y = y_side + 2 }, direction = 4, force = force }
      if depot then
        pcall(function() depot.backer_name = depot_name end)
      else
        add_error(setup_errors, string.format("failed to create depot stop %s at (%.1f,%.1f)", depot_name, depot_x, y_side + 2))
      end

      -- Depot cargo loaders (rows ry+3..ry+5 north, ry+7..ry+9 south) + fuel loader.
      place_depot_loaders(surface, force, depot_x - 10, y_side, w1_alloc)
      place_depot_loaders(surface, force, depot_x - 17, y_side, w2_alloc)
      local fuel_ch = surface.create_entity{ name = "infinity-chest", position = { x = depot_x - 2.5, y = y_side - 2.5 }, force = force }
      if fuel_ch then
        pcall(function()
          fuel_ch.set_infinity_container_filter(1, { name = "nuclear-fuel", count = 10, mode = "at-least" })
        end)
      end
      surface.create_entity{ name = "bulk-inserter", position = { x = depot_x - 2.5, y = y_side - 1.5 }, direction = 0, force = force }

      -- Dedicated isolated power in the 2-tile gap between the mainline and the
      -- north loader chests (y in [ry + 1, ry + 3)). The substation's 18x18 area
      -- spans x [split + 19, split + 37], covering every loader
      -- (split + 20.5 .. split + 30.5), the fuel arm (split + 36.5) and the EII.
      local dep_eii = surface.create_entity{
        name = "electric-energy-interface",
        position = { x = split + 33, y = ry + 2 },
        force = force,
      }
      if dep_eii then
        pcall(function()
          dep_eii.electric_interface_mode = defines.electric_interface_mode.primary_output
          dep_eii.power_production = 1e10
        end)
      end
      local dep_sub = surface.create_entity{ name = "substation", position = { x = split + 28, y = ry + 2 }, force = force }
      if dep_sub then
        pcall(function() dep_sub.disconnect_neighbour() end)
      end

      -- Automatic train schedule: single-item stations unload until empty,
      -- the depot bay refills until full.
      local sched = {
        current = 2,
        records = {
          { station = depot_name, wait_conditions = { { type = "full", compare_type = "and" } } },
          { station = in_name, wait_conditions = { { type = "empty", compare_type = "and" } } },
        },
      }

      -- Spawn one full automatic 1-2 train at each stop in this group plus one
      -- reserve parked on the depot siding. No reserve waits on the mainline: a
      -- train idling there for a stop slot would block the depot exit merge.
      local spawn_pts = {}
      for i = #g_stops, 1, -1 do
        spawn_pts[#spawn_pts + 1] = { x = g_stops[i].rec.entity.position.x, y = g_stops[i].ry_stop }
      end
      spawn_pts[#spawn_pts + 1] = { x = depot_x, y = y_side }

      for _, pt in ipairs(spawn_pts) do
        local loco = surface.create_entity{ name = "locomotive", position = { x = pt.x - 3.0, y = pt.y }, direction = 4, force = force }
        local w1 = surface.create_entity{ name = "cargo-wagon", position = { x = pt.x - 10.0, y = pt.y }, direction = 4, force = force }
        local w2 = surface.create_entity{ name = "cargo-wagon", position = { x = pt.x - 17.0, y = pt.y }, direction = 4, force = force }
        if loco and w1 and w2 then
          pcall(function()
            local finv = loco.get_inventory(defines.inventory.fuel)
            if finv then finv.insert{ name = "nuclear-fuel", count = 3 } end
          end)
          stocked_total = stocked_total + configure_wagon_slots(w1, w1_alloc)
          stocked_total = stocked_total + configure_wagon_slots(w2, w2_alloc)
          pcall(function()
            local tr = loco.train
            if tr then
              tr.schedule = sched
              tr.manual_mode = false
            end
          end)
          trains_spawned = trains_spawned + 1
        else
          add_error(setup_errors, string.format(
            "failed to spawn automatic 1-2 train at x=%.1f row=%d",
            pt.x, pt.y
          ))
        end
      end
      ::continue_group::
    end
  end

  -- Legacy vertical-spur fallback ONLY for isolated vertical (dir=0) test fixtures
  -- that have no eastbound train-stop on their track (e.g. unit calibration cases).
  local supply_wagons = {}
  for _, wrec in ipairs(wagon_recs) do
    if not handled_wagons[wrec] and wrec.entity.valid then
      local w = wrec.entity
      local items = {}
      local preloaded = wrec.preloaded_items or {}
      for _, item_name in ipairs(TRAIN_INPUTS) do
        local cnt = preloaded[item_name]
        if cnt and cnt > 0 then
          items[#items + 1] = { name = item_name, target = cnt }
        end
      end
      if #items == 0 then
        for _, item_name in ipairs(TRAIN_INPUTS) do
          local proto = prototypes.item[item_name]
          local stack = (proto and proto.stack_size) or 50
          items[#items + 1] = { name = item_name, target = stack }
        end
      end
      local entry = { entity = w, items = items }
      stocked_total = stocked_total + replenish_wagon_entry(entry)
      supply_wagons[#supply_wagons + 1] = entry
    end
  end

  return {
    stops = #east_stops,
    through_rail_rows = #row_ys,
    automatic_trains_spawned = trains_spawned,
    blueprint_cargo_wagons = #wagon_recs,
    locomotives_spawned = trains_spawned,
    stocked_items = stocked_total,
    supply_wagons = supply_wagons,
  }
end

local function snapshot_counts(tbl)
  local out = {}
  for k, v in pairs(tbl or {}) do out[k] = v end
  return out
end

local function diff_counts(before, after)
  local out = {}
  local keys = {}
  for k in pairs(before or {}) do keys[k] = true end
  for k in pairs(after or {}) do keys[k] = true end
  for k in pairs(keys) do
    local d = (after[k] or 0) - (before[k] or 0)
    if math.abs(d) > 1e-9 then out[k] = d end
  end
  return out
end

local function collect_entity_counts(stamped)
  local counts = {}
  for _, rec in ipairs(stamped) do
    if rec.entity.valid then
      local n = rec.entity.name
      counts[n] = (counts[n] or 0) + 1
    end
  end
  return counts
end

local function collect_networks(stamped)
  local nets = {}
  local function add_network(net)
    if not net or not net.valid then return end
    local parent = net.parent_network or net
    if not parent or not parent.valid then return end
    for _, existing in ipairs(nets) do
      if existing == parent then return end
    end
    nets[#nets + 1] = parent
  end
  for _, rec in ipairs(stamped) do
    local e = rec.entity
    if e.valid then
      local ok, net = pcall(function() return e.electric_network end)
      if ok and net then add_network(net) end
    end
  end
  return nets
end

local function collect_roboports(stamped)
  local ports = {}
  for _, rec in ipairs(stamped) do
    if rec.entity.valid and rec.entity.name == "roboport" then
      ports[#ports + 1] = rec.entity
    end
  end
  return ports
end

local function collect_logistic_networks(ports)
  local nets = {}
  for _, p in ipairs(ports) do
    local net = nil
    pcall(function()
      if p.logistic_cell then net = p.logistic_cell.logistic_network end
    end)
    if net and net.valid then
      local found = false
      for _, existing in ipairs(nets) do
        if existing == net then found = true break end
      end
      if not found then nets[#nets + 1] = net end
    end
  end
  return nets
end

local function sample_power(nets)
  local total = 0
  for _, net in ipairs(nets) do
    if net.valid then
      local ok, fl = pcall(function() return net.flow_last_tick end)
      if ok and fl and fl.total_transfer then total = total + fl.total_transfer end
    end
  end
  return total
end

local function sample_robots(ports, networks)
  local active = 0
  local charging = 0
  local waiting = 0
  for _, p in ipairs(ports) do
    if p.valid then
      local cell = nil
      pcall(function() cell = p.logistic_cell end)
      if cell and cell.valid then
        charging = charging + (cell.charging_robot_count or 0)
        waiting = waiting + (cell.to_charge_robot_count or 0)
      end
    end
  end
  for _, net in ipairs(networks) do
    if net.valid then
      pcall(function()
        active = active + #(net.logistic_robots or {}) + #(net.construction_robots or {})
      end)
    end
  end
  return active, charging, waiting
end

local function write_result(filename, data)
  local json = helpers.table_to_json(json_safe(data))
  helpers.write_file(filename, json)
end

local function benchmark_on_tick(event)
  -- Lightweight tick handler kept active during --benchmark replay:
  -- continuously replenishes supply wagons and keeps benchmark research active
  -- without any telemetry overhead.
  if not storage then return end
  local wagons = storage.fopt_supply_wagons
  if wagons and #wagons > 0 then
    local interval = storage.fopt_refill_interval or DEFAULT_REFILL_INTERVAL
    local c = (storage.fopt_bench_refill_counter or 0) + 1
    if c >= interval then
      c = 0
      replenish_all_wagons(wagons)
    end
    storage.fopt_bench_refill_counter = c
  end
  local force = game.forces and game.forces.player
  if force and not force.current_research then
    pcall(function() force.add_research("factorio-opt-benchmark-tech") end)
  end
end

local function finish_and_maybe_save(filename, data, save_name)
  if save_name and save_name ~= "" then
    storage.fopt_bench_ready = true
    storage.fopt_bench_refill_counter = 0
    pcall(function() script.on_event(defines.events.on_tick, benchmark_on_tick) end)
    pcall(function() game.speed = 1 end)
    pcall(function() game.server_save(save_name) end)
  end
  write_result(filename, data)
end

local function begin_measurement()
  local m = S.measure
  local item_stats = S.force.get_item_production_statistics(S.surface)
  local fluid_stats = S.force.get_fluid_production_statistics(S.surface)
  m.start_tick = game.tick
  m.production_start = {
    input = snapshot_counts(item_stats.input_counts),
    output = snapshot_counts(item_stats.output_counts),
  }
  m.fluid_start = {
    input = snapshot_counts(fluid_stats.input_counts),
    output = snapshot_counts(fluid_stats.output_counts),
  }
  S.networks = collect_networks(S.stamped)
  S.ports = collect_roboports(S.stamped)
  S.logistic_networks = collect_logistic_networks(S.ports)
end

local function build_and_run(req)
  local force = game.forces.player
  local surface = setup_surface(req)
  local grid_x = math.max(1, math.floor(cfg_num(req, { "grid_x", "tiles_x", "tile_x" }, 1)))
  local grid_y = math.max(1, math.floor(cfg_num(req, { "grid_y", "tiles_y", "tile_y" }, 1)))
  local cfg = req.config or {}
  if type(cfg.grid) == "table" and #cfg.grid >= 2 then
    grid_x = math.max(1, math.floor(cfg.grid[1]))
    grid_y = math.max(1, math.floor(cfg.grid[2]))
  elseif type(cfg.grid) == "table" and cfg.grid.x and cfg.grid.y then
    grid_x = math.max(1, math.floor(cfg.grid.x))
    grid_y = math.max(1, math.floor(cfg.grid.y))
  end
  local stamp_w = math.max(1, math.floor(cfg_num(req, { "stamp_width", "width" }, 0)))
  local stamp_h = math.max(1, math.floor(cfg_num(req, { "stamp_height", "height" }, 0)))
  if stamp_w == 0 or stamp_h == 0 then
    error("scenario requires stamp_width and stamp_height in request/config")
  end
  local shift_x = cfg_num(req, { "shift_x" }, 0)
  local shift_y = cfg_num(req, { "shift_y" }, 0)
  local warmup_ticks = math.max(0, math.floor(cfg_num(req, { "warmup_ticks", "warmup" }, DEFAULT_WARMUP_TICKS)))
  local measure_ticks = math.max(1, math.floor(cfg_num(req, { "measure_ticks", "measure" }, DEFAULT_MEASURE_TICKS)))
  local result_filename = req.result_filename or "result.json"
  local save_name = req.save_name

  local grid_px = grid_x * stamp_w
  local grid_py = grid_y * stamp_h
  local setup_errors = {}

  generate_area(surface, -280, -120, grid_px + 140, grid_py + 140)
  clear_surface_entities(surface, -200, -80, grid_px + 120, grid_py + 120)
  set_lab_tiles(surface, -160, -64, grid_px + 112, grid_py + 112)
  apply_research(force, setup_errors)
  pcall(function() game.speed = 1000 end)

  local mode = req.mode or "measure"
  if mode == "save_idle" then
    storage.fopt_supply_wagons = {}
    storage.fopt_refill_interval = DEFAULT_REFILL_INTERVAL
    S = {
      done = false,
      idle_only = true,
      mode = mode,
      ticks = 0,
      result_filename = result_filename,
      save_name = save_name,
      factorio_version = helpers.game_version,
      stamp_w = stamp_w,
      stamp_h = stamp_h,
    }
    return
  end

  local bp = extract_blueprint(req)
  if not bp then error("missing decoded blueprint") end

  local stamped, failed, robot_tracker = stamp_blueprint(
    surface, force, bp, shift_x, shift_y, grid_x, grid_y, stamp_w, stamp_h, setup_errors
  )
  local ext_power = establish_external_power(surface, force, grid_px, grid_py, stamped, setup_errors)
  local ext_fluid = setup_fluid_supply(surface, force, grid_px, grid_py, stamped, setup_errors)
  local ext_train = setup_train_supply(surface, force, grid_px, grid_py, stamped, setup_errors)
  local supply_wagons = ext_train.supply_wagons or {}
  ext_train.supply_wagons = nil

  -- Persist supply wagons in storage so --benchmark save replay keeps refilling them!
  storage.fopt_supply_wagons = supply_wagons
  storage.fopt_refill_interval = DEFAULT_REFILL_INTERVAL

  S = {
    req = req,
    surface = surface,
    force = force,
    stamped = stamped,
    failed = failed,
    setup_errors = setup_errors,
    robot_tracker = robot_tracker,
    grid_x = grid_x, grid_y = grid_y,
    stamp_w = stamp_w, stamp_h = stamp_h,
    grid_px = grid_px, grid_py = grid_py,
    warmup_ticks = warmup_ticks,
    measure_ticks = measure_ticks,
    result_filename = result_filename,
    save_name = save_name,
    mode = mode,
    ticks = 0,
    phase = warmup_ticks > 0 and "warmup" or "measure",
    ext_power = ext_power,
    ext_fluid = ext_fluid,
    ext_train = ext_train,
    external_train_wagons = supply_wagons,
    refill_counter = 0,
    measure = {
      start_tick = nil,
      end_tick = nil,
      production_start = nil,
      production_end = nil,
      fluid_start = nil,
      fluid_end = nil,
      power_ticks = 0,
      power_sum = 0,
      power_max = 0,
      robot_ticks = 0,
      active_sum = 0, active_max = 0,
      charging_sum = 0, charging_max = 0,
      waiting_sum = 0, waiting_max = 0,
      train_arrivals_warmup = 0,
      train_departures_warmup = 0,
      train_depot_arrivals_warmup = 0,
      train_arrivals_measure = 0,
      train_departures_measure = 0,
      train_depot_arrivals_measure = 0,
    },
  }
  S.networks = collect_networks(stamped)
  S.ports = collect_roboports(stamped)
  S.logistic_networks = collect_logistic_networks(S.ports)

  if warmup_ticks == 0 then
    begin_measurement()
  end
end

local function finish_measurement()
  local m = S.measure
  if not m.start_tick then begin_measurement() end
  local item_stats = S.force.get_item_production_statistics(S.surface)
  local fluid_stats = S.force.get_fluid_production_statistics(S.surface)
  m.end_tick = game.tick
  m.production_end = {
    input = snapshot_counts(item_stats.input_counts),
    output = snapshot_counts(item_stats.output_counts),
  }
  m.fluid_end = {
    input = snapshot_counts(fluid_stats.input_counts),
    output = snapshot_counts(fluid_stats.output_counts),
  }

  local measured_ticks = math.max(1, m.end_tick - m.start_tick)
  local produced = diff_counts(m.production_start.input, m.production_end.input)
  local consumed = diff_counts(m.production_start.output, m.production_end.output)
  local produced_fluid = diff_counts(m.fluid_start.input, m.fluid_end.input)
  local consumed_fluid = diff_counts(m.fluid_start.output, m.fluid_end.output)

  local consumed_packs = {
    "automation-science-pack", "logistic-science-pack", "military-science-pack",
    "chemical-science-pack", "production-science-pack", "utility-science-pack",
    "space-science-pack",
  }
  local produced_packs = {
    "automation-science-pack", "logistic-science-pack", "military-science-pack",
    "chemical-science-pack", "production-science-pack", "utility-science-pack",
  }
  local per_pack_spm = {}
  local min_consumed_spm = nil
  for _, name in ipairs(consumed_packs) do
    local count = consumed[name] or 0
    local spm = count * 3600.0 / measured_ticks
    per_pack_spm[name] = spm
    if min_consumed_spm == nil or spm < min_consumed_spm then min_consumed_spm = spm end
  end
  local produced_spm = {}
  local min_produced_spm = nil
  for _, name in ipairs(produced_packs) do
    local spm = (produced[name] or 0) * 3600.0 / measured_ticks
    produced_spm[name] = spm
    if min_produced_spm == nil or spm < min_produced_spm then min_produced_spm = spm end
  end
  local sustained_spm = math.min(min_produced_spm or 0, min_consumed_spm or 0)

  local power_mw = 0
  if m.power_ticks > 0 then
    power_mw = (m.power_sum / m.power_ticks) * 60.0 / 1000000.0
  end
  local power_max_mw = m.power_max * 60.0 / 1000000.0

  local robot_stats = {
    active_avg = m.robot_ticks > 0 and (m.active_sum / m.robot_ticks) or 0,
    active_max = m.active_max,
    charging_avg = m.robot_ticks > 0 and (m.charging_sum / m.robot_ticks) or 0,
    charging_max = m.charging_max,
    waiting_avg = m.robot_ticks > 0 and (m.waiting_sum / m.robot_ticks) or 0,
    waiting_max = m.waiting_max,
  }
  for _, net in ipairs(S.logistic_networks or {}) do
    if net.valid then
      robot_stats.total_logistic_robots = (robot_stats.total_logistic_robots or 0) + (net.all_logistic_robots or 0)
      robot_stats.total_construction_robots = (robot_stats.total_construction_robots or 0) + (net.all_construction_robots or 0)
    end
  end

  local entity_counts = collect_entity_counts(S.stamped)
  local total_entities = 0
  for _, n in pairs(entity_counts) do total_entities = total_entities + n end

  -- Count ONLY electric consumers and verify they are on the EII's network.
  local powered_consumers = 0
  local unpowered_consumers = 0
  local eii_net_id = S.ext_power and S.ext_power.eii_network_id
  for _, rec in ipairs(S.stamped) do
    local e = rec.entity
    if is_electric_consumer(e) then
      local ok_c, connected = pcall(function() return e.is_connected_to_electric_network() end)
      local ok_id, net_id = pcall(function() return e.electric_network_id end)
      local on_eii = ok_c and connected and (eii_net_id == nil or (ok_id and net_id == eii_net_id))
      if on_eii then
        powered_consumers = powered_consumers + 1
      else
        unpowered_consumers = unpowered_consumers + 1
      end
    end
  end
  if unpowered_consumers > 0 then
    add_error(S.setup_errors, string.format(
      "%d stamped electric consumer(s) are unpowered or disconnected from external power",
      unpowered_consumers
    ))
  end

  local setup_ok = (#S.setup_errors == 0)

  local data = {
    ok = setup_ok,
    mode = S.mode,
    factorio_version = helpers.game_version,
    tick = game.tick,
    grid = { x = S.grid_x, y = S.grid_y, stamp_width = S.stamp_w, stamp_height = S.stamp_h },
    warmup_ticks = S.warmup_ticks,
    measure_ticks = S.measure_ticks,
    measured_ticks = measured_ticks,
    research_progress = S.force.research_progress,
    research = S.force.current_research and S.force.current_research.name or nil,
    measurement = {
      sustained_spm = sustained_spm,
      min_science_pack_spm = min_consumed_spm or 0,
      min_consumed_science_spm = min_consumed_spm or 0,
      min_produced_science_spm = min_produced_spm or 0,
      science_pack_spm = per_pack_spm,
      science_consumed = {},
      science_produced = {},
      produced = produced,
      consumed = consumed,
      produced_fluids = produced_fluid,
      consumed_fluids = consumed_fluid,
      power_mw = power_mw,
      power_max_mw = power_max_mw,
      entity_counts = entity_counts,
      entity_total = total_entities,
      robots = robot_stats,
      trains = {
        automatic_trains = S.ext_train and S.ext_train.automatic_trains_spawned or 0,
        through_rail_rows = S.ext_train and S.ext_train.through_rail_rows or 0,
        arrivals_warmup = m.train_arrivals_warmup or 0,
        departures_warmup = m.train_departures_warmup or 0,
        depot_arrivals_warmup = m.train_depot_arrivals_warmup or 0,
        arrivals_measure = m.train_arrivals_measure or 0,
        departures_measure = m.train_departures_measure or 0,
        depot_arrivals_measure = m.train_depot_arrivals_measure or 0,
      },
      produced_science_pack_spm = produced_spm,
      machine_status = (function()
        local status_names = {}
        for k, v in pairs((defines and defines.entity_status) or {}) do status_names[v] = k end
        local by_rec = {}
        for _, rec in ipairs(S.stamped or {}) do
          local e = rec.entity
          if e and e.valid and (e.type == "assembling-machine" or e.type == "furnace" or e.type == "lab") then
            local r = nil
            pcall(function() r = e.get_recipe() end)
            local rname = e.name == "lab" and "lab" or (r and r.name) or e.name
            local st = status_names[e.status] or tostring(e.status or "unknown")
            by_rec[rname] = by_rec[rname] or {}
            by_rec[rname][st] = (by_rec[rname][st] or 0) + 1
          end
        end
        return by_rec
      end)(),
    },
    setup = {
      ok = setup_ok,
      errors = S.setup_errors,
      stamped_entities = #S.stamped,
      failed_entities = S.failed,
      positioned_entities_failed = #S.failed,
      robots_expected = S.robot_tracker and S.robot_tracker.expected or 0,
      robots_inserted = S.robot_tracker and S.robot_tracker.inserted or 0,
      external_power = {
        substations = S.ext_power.substations,
        wired_substations = S.ext_power.wired_substations,
        external_poles = S.ext_power.external_poles,
        eii_connected = S.ext_power.eii_connected,
        power_leak_count = S.ext_power.power_leak_count or 0,
      },
      external_fluid = S.ext_fluid,
      external_train = S.ext_train,
      research_bonuses = {
        laboratory_speed_modifier = S.force.laboratory_speed_modifier,
        inserter_stack_size_bonus = S.force.inserter_stack_size_bonus,
        bulk_inserter_capacity_bonus = S.force.bulk_inserter_capacity_bonus,
        worker_robots_storage_bonus = S.force.worker_robots_storage_bonus,
        worker_robots_speed_modifier = S.force.worker_robots_speed_modifier,
        train_braking_force_bonus = S.force.train_braking_force_bonus,
        laboratory_productivity_bonus = S.force.laboratory_productivity_bonus,
      },
      powered_entity_count = powered_consumers,
      unpowered_entity_count = unpowered_consumers,
    },
  }
  for _, name in ipairs(consumed_packs) do
    data.measurement.science_consumed[name] = consumed[name] or 0
  end
  for _, name in ipairs(produced_packs) do
    data.measurement.science_produced[name] = produced[name] or 0
  end

  return data
end

local function on_tick(event)
  if not S or S.done then return end
  if S.idle_only then
    if S.ticks == 0 then
      S.ticks = 1
      S.done = true
      local data = {
        ok = true,
        mode = S.mode,
        factorio_version = S.factorio_version,
        tick = event.tick,
        saved = S.save_name ~= nil,
        save_name = S.save_name,
        grid = { x = 0, y = 0, stamp_width = S.stamp_w, stamp_height = S.stamp_h },
      }
      finish_and_maybe_save(S.result_filename, data, S.save_name)
    end
    return
  end

  S.ticks = S.ticks + 1
  local m = S.measure

  -- Continuous wagon replenishment during BOTH warmup and measurement phases.
  if S.external_train_wagons and #S.external_train_wagons > 0 then
    S.refill_counter = (S.refill_counter or 0) + 1
    if S.refill_counter >= DEFAULT_REFILL_INTERVAL then
      S.refill_counter = 0
      replenish_all_wagons(S.external_train_wagons)
    end
  end

  if S.phase == "warmup" then
    if S.ticks >= S.warmup_ticks then
      S.phase = "measure"
      begin_measurement()
    end
    return
  end

  if not m.start_tick then
    begin_measurement()
  end

  local nets = S.networks or {}
  local transfer = sample_power(nets)
  m.power_ticks = m.power_ticks + 1
  m.power_sum = m.power_sum + transfer
  if transfer > m.power_max then m.power_max = transfer end

  local active, charging, waiting = sample_robots(S.ports or {}, S.logistic_networks or {})
  m.robot_ticks = m.robot_ticks + 1
  m.active_sum = m.active_sum + active
  if active > m.active_max then m.active_max = active end
  m.charging_sum = m.charging_sum + charging
  if charging > m.charging_max then m.charging_max = charging end
  m.waiting_sum = m.waiting_sum + waiting
  if waiting > m.waiting_max then m.waiting_max = waiting end

  local elapsed = S.ticks - S.warmup_ticks
  if elapsed >= S.measure_ticks then
    local data = finish_measurement()
    S.done = true
    finish_and_maybe_save(S.result_filename, data, S.save_name)
  end
end

script.on_init(function()
  local ok, err = pcall(function()
    local req = parse_request()
    build_and_run(req)
  end)
  if not ok then
    log("ERROR init: " .. tostring(err))
    pcall(function()
      local arg = request_json_string()
      local req = arg and helpers.json_to_table(arg) or nil
      local filename = (req and req.result_filename) or "result_error.json"
      helpers.write_file(filename, helpers.table_to_json({ ok = false, error = tostring(err) }))
    end)
  end
end)

script.on_load(function()
  if storage and storage.fopt_bench_ready then
    pcall(function() script.on_event(defines.events.on_tick, benchmark_on_tick) end)
  end
end)

script.on_event(defines.events.on_tick, on_tick)

if defines and defines.events and defines.events.on_train_changed_state then
  script.on_event(defines.events.on_train_changed_state, function(ev)
    if not S or S.done or not S.measure then return end
    local tr = ev.train
    if not (tr and tr.valid) then return end
    local m = S.measure
    local in_measure = (S.phase == "measure")
    local wait_st = defines.train_state and defines.train_state.wait_station
    if wait_st and tr.state == wait_st and tr.station and tr.station.valid then
      local sname = tr.station.backer_name or ""
      if sname:find("^fopt%-in%-r") then
        if in_measure then m.train_arrivals_measure = (m.train_arrivals_measure or 0) + 1
        else m.train_arrivals_warmup = (m.train_arrivals_warmup or 0) + 1 end
      elseif sname:find("^fopt%-depot%-r") then
        if in_measure then m.train_depot_arrivals_measure = (m.train_depot_arrivals_measure or 0) + 1
        else m.train_depot_arrivals_warmup = (m.train_depot_arrivals_warmup or 0) + 1 end
      end
    elseif wait_st and ev.old_state == wait_st then
      if in_measure then m.train_departures_measure = (m.train_departures_measure or 0) + 1
      else m.train_departures_warmup = (m.train_departures_warmup or 0) + 1 end
    end
  end)
end
