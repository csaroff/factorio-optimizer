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

  local eii_pos = { x = left_x - 30.0, y = top_y }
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
    local p = surface.create_entity{ name = "big-electric-pole", position = { x = x, y = y }, force = force }
    if p then
      poles_created = poles_created + 1
    else
      add_error(setup_errors, string.format("failed to create external big-electric-pole at (%.1f,%.1f)", x, y))
    end
    return p
  end

  -- Feeder from EII at (left_x - 30, top_y) to corner (left_x, top_y)
  local feeder_pole = make_big_pole(left_x - 28.0, top_y)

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

  -- Wire feeder to ring[1] and wire ring sequentially with legal reach check
  if feeder_pole and ring[1] then
    if not connect_legal(feeder_pole, ring[1]) then
      add_error(setup_errors, "failed to legally wire external EII feeder pole to perimeter bus")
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

local function setup_train_supply(surface, force, grid_w, grid_h, stamped, setup_errors)
  local stops = {}
  local wagon_recs = {}
  local existing_locos = {}
  local rails = {}

  for _, rec in ipairs(stamped) do
    if rec.entity.valid then
      local n = rec.entity.name
      if n == "train-stop" then
        stops[#stops + 1] = rec
      elseif n == "cargo-wagon" then
        wagon_recs[#wagon_recs + 1] = rec
      elseif n == "locomotive" then
        existing_locos[#existing_locos + 1] = rec.entity
      elseif n == "straight-rail" then
        rails[#rails + 1] = rec.entity
      end
    end
  end

  if #stops == 0 and #wagon_recs == 0 then
    return { stops = 0, blueprint_cargo_wagons = 0, locomotives_spawned = 0, supply_wagons = {} }
  end

  local function has_entity_near(list, x, y, tol)
    tol = tol or 1.0
    for _, e in ipairs(list) do
      if e.valid and math.abs(e.position.x - x) <= tol and math.abs(e.position.y - y) <= tol then
        return true
      end
    end
    return false
  end

  -- Standard 1-2 eastbound rail plan: stop center (X,Y) odd integers,
  -- rails at (even, Y-3), locomotive head space at (X-3, Y-3),
  -- two cargo wagons at (X-10, Y-3) and (X-17, Y-3).
  local locomotives_spawned = 0
  for _, rec in ipairs(stops) do
    local stop = rec.entity
    if stop.backer_name == nil or stop.backer_name == "" then
      pcall(function() stop.backer_name = "fopt-bench-input" end)
    end
    local sdir = stop.direction or defines.direction.east
    if sdir == defines.direction.east then
      local hx = stop.position.x - 3.0
      local hy = stop.position.y - 3.0
      if not has_entity_near(existing_locos, hx, hy, 1.5) and has_entity_near(rails, hx, hy, 2.0) then
        local ok_l, loco = pcall(function()
          return surface.create_entity{
            name = "locomotive",
            position = { x = hx, y = hy },
            direction = defines.direction.east,
            force = force,
          }
        end)
        if ok_l and loco and loco.valid then
          locomotives_spawned = locomotives_spawned + 1
          existing_locos[#existing_locos + 1] = loco
        else
          add_error(setup_errors, string.format(
            "failed to spawn 1-2 locomotive at (%.1f,%.1f) for stop at (%.1f,%.1f)",
            hx, hy, stop.position.x, stop.position.y
          ))
        end
      end
    end
  end

  local supply_wagons = {}
  local stocked = 0
  for _, rec in ipairs(wagon_recs) do
    local w = rec.entity
    local items = {}
    local preloaded = rec.preloaded_items or {}
    for _, item_name in ipairs(TRAIN_INPUTS) do
      local cnt = preloaded[item_name]
      if cnt and cnt > 0 then
        items[#items + 1] = { name = item_name, target = cnt }
      end
    end
    -- Fallback only if the wagon had no preloaded contract inputs specified.
    if #items == 0 then
      for _, item_name in ipairs(TRAIN_INPUTS) do
        local proto = prototypes.item[item_name]
        local stack = (proto and proto.stack_size) or 50
        items[#items + 1] = { name = item_name, target = stack }
      end
    end
    local entry = { entity = w, items = items }
    stocked = stocked + replenish_wagon_entry(entry)
    supply_wagons[#supply_wagons + 1] = entry
  end

  return {
    stops = #stops,
    blueprint_cargo_wagons = #wagon_recs,
    locomotives_spawned = locomotives_spawned,
    stocked_items = stocked,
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

  generate_area(surface, -280, -120, grid_px + 64, grid_py + 64)
  clear_surface_entities(surface, -8, -8, grid_px + 8, grid_py + 8)
  set_lab_tiles(surface, 0, 0, grid_px, grid_py)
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
