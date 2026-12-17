-- Headless benchmark scenario for factorio-opt-bench.
-- Builds an isolated lab-tile surface, stamps a blueprint in a 1x1 or NxM grid,
-- connects an external infinity power source through an outside-the-stamp pole
-- bridge (no external pole supply area touches the stamp bbox), supplies
-- boundary fluid inputs, and records telemetry.

local S = nil
local raw_log = log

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

local function apply_research(force)
  local tech_names = {}
  for i = 1, 6 do tech_names[#tech_names + 1] = "research-speed-" .. i end
  for i = 1, 7 do tech_names[#tech_names + 1] = "inserter-capacity-bonus-" .. i end
  for i = 1, 3 do tech_names[#tech_names + 1] = "worker-robots-storage-" .. i end
  for i = 1, 5 do tech_names[#tech_names + 1] = "worker-robots-speed-" .. i end
  for i = 1, 7 do tech_names[#tech_names + 1] = "braking-force-" .. i end
  for _, n in ipairs(tech_names) do
    local t = force.technologies[n]
    if t then t.researched = true end
  end
  force.reset_technology_effects()
  pcall(function() force.enable_all_recipes() end)
  local custom = force.technologies["factorio-opt-benchmark-tech"]
  if custom then
    custom.enabled = true
    pcall(function() force.add_research("factorio-opt-benchmark-tech") end)
    pcall(function() force.research_progress = 0 end)
  else
    log("missing factorio-opt-benchmark-tech technology")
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
    local active = (book.active_index or 0) + 1
    local chosen = list[active] or list[1]
    if chosen and chosen.blueprint then return chosen.blueprint end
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

local function fulfill_insert_plans(ent, be)
  local plans = be.items
  if type(plans) ~= "table" then return end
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

      if is_module then
        local inv = nil
        pcall(function() inv = ent.get_module_inventory() end)
        inserted_total = inserted_total + insert_into_inventory(inv, item, total, quality)
      elseif is_robot and ent.name == "roboport" then
        local inv = ent.get_inventory(defines.inventory.roboport_robot)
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

      if inserted_total < total then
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
    end
  end
end

local function apply_request_filters(ent, be)
  local rf = be.request_filters
  if not rf then return end
  local sections = rf.sections or rf
  if type(sections) ~= "table" then return end
  local secs = nil
  pcall(function() secs = ent.get_logistic_sections() end)
  if not secs then return end
  for si, sec_data in ipairs(sections) do
    local section = nil
    pcall(function() section = secs.get_section(si - 1) end)
    if not section then
      pcall(function() section = secs.add_section(sec_data.group) end)
    end
    if section then
      if sec_data.active ~= nil and section.active ~= nil then
        pcall(function() section.active = sec_data.active end)
      end
      local filters = sec_data.filters or {}
      for fi, f in ipairs(filters) do
        if type(f) == "table" and f.name then
          pcall(function()
            section.set_slot(f.index or fi, {
              value = { name = f.name, quality = f.quality or "normal" },
              min = f.count or 1,
              max = f.count or 1,
            })
          end)
        end
      end
    end
  end
end

local function apply_entity_settings(ent, be)
  if not ent or not ent.valid then return end
  if be.recipe then
    pcall(function() ent.set_recipe(be.recipe) end)
  end
  if be.station and ent.backer_name ~= nil then
    pcall(function() ent.backer_name = be.station end)
  end
  if be.bar then
    local chest = ent.get_inventory(defines.inventory.chest)
    if chest then pcall(function() chest.set_bar(be.bar) end) end
  end
  if be.filters and ent.set_filter then
    for i, f in ipairs(be.filters) do
      if type(f) == "table" and f.name then
        local idx = f.index or i
        local val = { name = f.name, quality = f.quality or "normal" }
        pcall(function() ent.set_filter(idx, val) end)
      end
    end
  end
  apply_request_filters(ent, be)
  fulfill_insert_plans(ent, be)
end

local function stamp_blueprint(surface, force, bp, shift_x, shift_y, grid_x, grid_y, stamp_w, stamp_h)
  local stamped = {}
  local failed = {}
  local bp_entities = bp.entities or {}
  local bp_wires = bp.wires or {}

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
        local ok_ghost, g = pcall(function()
          return surface.create_entity{
            name = "entity-ghost",
            inner_name = be.name,
            position = pos,
            direction = dir,
            force = force,
            mirror = be.mirror or false,
            quality = "normal",
          }
        end)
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
          local ok_create, created = pcall(function()
            return surface.create_entity{
              name = be.name,
              position = pos,
              direction = dir,
              force = force,
              mirror = be.mirror or false,
            }
          end)
          if ok_create then ent = created end
        end

        if ent and ent.valid then
          apply_entity_settings(ent, be)
          if be.entity_number then by_number[be.entity_number] = ent end
          stamped[#stamped + 1] = { entity = ent, bp = be, gx = gx, gy = gy }
        else
          failed[#failed + 1] = { name = be.name, x = pos.x, y = pos.y }
        end
      end

      for _, w in ipairs(bp_wires) do
        if type(w) == "table" and #w >= 4 then
          local a = by_number[w[1]]
          local b = by_number[w[3]]
          if a and b then
            pcall(function()
              local ca = a.get_wire_connector(w[2], true)
              local cb = b.get_wire_connector(w[4], true)
              if ca and cb then ca.connect_to(cb, false) end
            end)
          end
        end
      end
    end
  end

  return stamped, failed
end

local function get_recipe_fluid_ingredients(ent)
  local fluid_names = {}
  local recipe = nil
  if ent.get_recipe then
    local ok, r = pcall(function() return ent.get_recipe() end)
    if ok then recipe = r end
  end
  if not recipe then return fluid_names end
  local ingredients = recipe.ingredients or {}
  for _, ing in ipairs(ingredients) do
    local name = nil
    local typ = nil
    if type(ing) == "table" then
      typ = ing.type or ing[1]
      name = ing.name or (type(ing[1]) == "string" and ing[1]) or nil
      if ing.type == nil and ing[1] and ing[2] and prototypes.fluid[ing[1]] then
        name = ing[1]
        typ = "fluid"
      end
    end
    if name and (typ == "fluid" or prototypes.fluid[name]) then
      fluid_names[#fluid_names + 1] = name
    end
  end
  return fluid_names
end

local function fluidbox_input_indices(ent)
  local inputs = {}
  local count = 0
  pcall(function() count = ent.fluids_count or 0 end)
  for i = 1, count do
    local proto = nil
    pcall(function() proto = ent.get_fluid_box_prototype(i) end)
    local fb = proto
    if type(proto) == "table" and proto[1] ~= nil then fb = proto[1] end
    local ptype = fb and fb.production_type
    if ptype == nil and proto and proto.production_type ~= nil then ptype = proto.production_type end
    if ptype == "input" or ptype == "input-output" or ptype == nil then
      inputs[#inputs + 1] = i
    end
  end
  return inputs
end

local CONTRACT_PIPE_FLUIDS = { ["crude-oil"] = true, ["water"] = true }

local function choose_fluid_for_entity_box(ent, fb_index, visited)
  local fluids = get_recipe_fluid_ingredients(ent)
  if #fluids > 0 then
    local inputs = fluidbox_input_indices(ent)
    local slot = 1
    for k, idx in ipairs(inputs) do
      if idx == fb_index then slot = k break end
    end
    local candidate = fluids[slot]
    if candidate and CONTRACT_PIPE_FLUIDS[candidate] then return candidate end
    for _, f in ipairs(fluids) do
      if CONTRACT_PIPE_FLUIDS[f] then return f end
    end
  end
  if ent.name == "oil-refinery" then return "crude-oil" end
  if ent.name == "chemical-plant" then
    for _, f in ipairs(fluids) do
      if CONTRACT_PIPE_FLUIDS[f] then return f end
    end
    return "water"
  end

  local visiting = visited or {}
  local key = (ent.unit_number or 0) * 100 + (fb_index or 0)
  if visiting[key] then return nil end
  visiting[key] = true
  local neighbours = nil
  pcall(function() neighbours = ent.get_fluid_box_neighbours(fb_index) end)
  if neighbours then
    for _, rec in ipairs(neighbours) do
      if rec.entity and rec.entity.valid then
        local nent = rec.entity
        local nidx = rec.index or 1
        local rfluids = get_recipe_fluid_ingredients(nent)
        if #rfluids > 0 then
          local inputs = fluidbox_input_indices(nent)
          local slot = 1
          for k, idx in ipairs(inputs) do
            if idx == nidx then slot = k break end
          end
          local candidate = rfluids[slot]
          if candidate and CONTRACT_PIPE_FLUIDS[candidate] then return candidate end
          for _, f in ipairs(rfluids) do
            if CONTRACT_PIPE_FLUIDS[f] then return f end
          end
        else
          local f = choose_fluid_for_entity_box(nent, nidx, visiting)
          if f then return f end
        end
      end
    end
  end
  return nil
end

local function establish_external_power(surface, force, grid_w, grid_h, stamped)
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

  local base_y = grid_h / 2
  local left_x = -4.0
  local far_pole_x = left_x - 44.0

  local eii_pos = { x = far_pole_x - 2.0, y = base_y }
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
  end

  local poles_created = 0
  local function make_big_pole(x, y)
    local p = surface.create_entity{ name = "big-electric-pole", position = { x = x, y = y }, force = force }
    if p then poles_created = poles_created + 1 end
    return p
  end

  local x = far_pole_x
  local last = nil
  while x <= left_x + 0.01 do
    local p = make_big_pole(x, base_y)
    if last and p then
      local ca, cb = pole_connector(last), pole_connector(p)
      if ca and cb then pcall(function() ca.connect_to(cb, true) end) end
    end
    last = p
    x = x + 28.0
  end
  if x - 28.0 < left_x then
    local p = make_big_pole(left_x, base_y)
    if last and p then
      local ca, cb = pole_connector(last), pole_connector(p)
      if ca and cb then pcall(function() ca.connect_to(cb, true) end) end
    end
    last = p
  end

  local ys = { base_y }
  for _, sub in ipairs(subs) do ys[#ys + 1] = sub.position.y end
  table.sort(ys)
  local unique_ys = {}
  for _, y in ipairs(ys) do
    if #unique_ys == 0 or math.abs(unique_ys[#unique_ys] - y) > 0.01 then
      unique_ys[#unique_ys + 1] = y
    end
  end
  local filled_ys = {}
  for i, y in ipairs(unique_ys) do
    if i > 1 then
      local prev = unique_ys[i - 1]
      local gap = y - prev
      local n = math.floor(gap / 28.0)
      for k = 1, n do
        filled_ys[#filled_ys + 1] = prev + gap * k / (n + 1)
      end
    end
    filled_ys[#filled_ys + 1] = y
  end
  local bus = {}
  for _, y in ipairs(filled_ys) do
    local p = nil
    if last and math.abs(y - base_y) < 0.01 then
      p = last
    else
      p = make_big_pole(left_x, y)
    end
    bus[#bus + 1] = p
  end
  for i = 2, #bus do
    local a, b = bus[i - 1], bus[i]
    if a and b then
      local ca, cb = pole_connector(a), pole_connector(b)
      if ca and cb then pcall(function() ca.connect_to(cb, true) end) end
    end
  end

  local wired = 0
  for _, sub in ipairs(subs) do
    local best = nil
    local best_d = 1e18
    for _, p in ipairs(bus) do
      if p and p.valid then
        local d = math.abs(p.position.y - sub.position.y)
        if d < best_d then best_d = d; best = p end
      end
    end
    if best then
      local ca = pole_connector(best)
      local cb = pole_connector(sub)
      if ca and cb then
        local ok, res = pcall(function() return ca.connect_to(cb, false) end)
        if ok then wired = wired + 1 end
      end
    end
  end

  return {
    substations = #subs,
    wired_substations = wired,
    external_poles = poles_created,
    eii_connected = eii ~= nil and eii.electric_network ~= nil,
    eii_position = eii_pos,
  }
end

local function setup_fluid_supply(surface, force, grid_w, grid_h, stamped)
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
                  local fluid = choose_fluid_for_entity_box(ent, i)
                  if fluid then
                    local pipe = surface.create_entity{
                      name = "infinity-pipe",
                      position = { x = tp.x, y = tp.y },
                      direction = defines.direction.north,
                      force = force,
                    }
                    if pipe then
                      pcall(function()
                        pipe.set_infinity_pipe_filter{ name = fluid, percentage = 1.0, mode = "at-least" }
                      end)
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
  return { pipes = count, fluids = fluids }
end

local TRAIN_INPUTS = {
  "iron-plate", "copper-plate", "steel-plate", "coal", "stone",
  "space-science-pack",
}

local function stock_cargo_wagon(wagon, item_names)
  local inv = wagon.get_inventory(defines.inventory.cargo_wagon)
  if not inv then return 0 end
  local inserted = 0
  for _, item in ipairs(item_names) do
    local proto = prototypes.item[item]
    local stack = (proto and proto.stack_size) or 50
    local got = insert_into_inventory(inv, item, stack)
    inserted = inserted + got
  end
  return inserted
end

local function setup_train_supply(surface, force, grid_w, grid_h, stamped)
  local stops = {}
  for _, rec in ipairs(stamped) do
    if rec.entity.valid and rec.entity.name == "train-stop" then
      stops[#stops + 1] = rec
    end
  end
  if #stops == 0 then
    return { stops = 0, supply_wagons = {} }
  end

  local supply_wagons = {}
  local wagons = 0
  local stocked = 0
  for _, rec in ipairs(stamped) do
    if rec.entity.valid and rec.entity.name == "cargo-wagon" then
      wagons = wagons + 1
      stocked = stocked + stock_cargo_wagon(rec.entity, TRAIN_INPUTS)
      supply_wagons[#supply_wagons + 1] = rec.entity
    end
  end

  local rail_y = -39.0
  local base_x = -105.0
  local dir = defines.direction.east
  local external_stop = nil
  local external_loco = nil
  local external_wagons = 0
  pcall(function()
    for x = -145, -85, 2 do
      surface.create_entity{
        name = "straight-rail",
        position = { x = x, y = rail_y },
        direction = dir,
        force = force,
      }
    end
  end)
  pcall(function()
    external_stop = surface.create_entity{
      name = "train-stop",
      position = { x = base_x, y = rail_y },
      direction = dir,
      force = force,
    }
    if external_stop then external_stop.backer_name = "fopt-bench-external-supply" end
  end)
  pcall(function()
    external_loco = surface.create_entity{
      name = "locomotive",
      position = { x = base_x, y = rail_y },
      direction = dir,
      force = force,
    }
  end)
  for i = 1, 2 do
    local x = base_x - 7.0 * i
    pcall(function()
      local w = surface.create_entity{
        name = "cargo-wagon",
        position = { x = x, y = rail_y },
        direction = dir,
        force = force,
      }
      if w then
        external_wagons = external_wagons + 1
        stocked = stocked + stock_cargo_wagon(w, TRAIN_INPUTS)
        supply_wagons[#supply_wagons + 1] = w
      end
    end)
  end

  if wagons == 0 then
    for _, rec in ipairs(stops) do
      local stop = rec.entity
      local spos = stop.position
      local sdir = stop.direction or 0
      local dx, dy = 0, 0
      if sdir == 4 then dx = -1 elseif sdir == 12 then dx = 1 elseif sdir == 0 then dy = 1 elseif sdir == 8 then dy = -1 end
      if dx ~= 0 or dy ~= 0 then
        pcall(function()
          surface.create_entity{
            name = "locomotive",
            position = { x = spos.x, y = spos.y },
            direction = sdir,
            force = force,
          }
          for i = 1, 2 do
            local w = surface.create_entity{
              name = "cargo-wagon",
              position = { x = spos.x + dx * 7.0 * i, y = spos.y + dy * 7.0 * i },
              direction = sdir,
              force = force,
            }
            if w then
              stocked = stocked + stock_cargo_wagon(w, TRAIN_INPUTS)
              supply_wagons[#supply_wagons + 1] = w
            end
          end
        end)
      end
    end
  end

  for _, rec in ipairs(stops) do
    local stop = rec.entity
    if stop.backer_name == nil or stop.backer_name == "" then
      pcall(function() stop.backer_name = "fopt-bench-input" end)
    end
  end

  return {
    stops = #stops,
    blueprint_cargo_wagons = wagons,
    stocked_items = stocked,
    external_stop = external_stop ~= nil,
    external_locomotive = external_loco ~= nil,
    external_cargo_wagons = external_wagons,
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

local function finish_and_maybe_save(filename, data, save_name)
  if save_name and save_name ~= "" then
    storage.fopt_bench_ready = true
    pcall(function() script.on_event(defines.events.on_tick, nil) end)
    pcall(function() game.speed = 1 end)
    pcall(function() game.server_save(save_name) end)
  end
  write_result(filename, data)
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
  local warmup_ticks = math.max(0, math.floor(cfg_num(req, { "warmup_ticks", "warmup" }, 300)))
  local measure_ticks = math.max(1, math.floor(cfg_num(req, { "measure_ticks", "measure" }, 3600)))
  local result_filename = req.result_filename or "result.json"
  local save_name = req.save_name

  local grid_px = grid_x * stamp_w
  local grid_py = grid_y * stamp_h

  generate_area(surface, -280, -120, grid_px + 32, grid_py + 32)
  clear_surface_entities(surface, -8, -8, grid_px + 8, grid_py + 8)
  set_lab_tiles(surface, 0, 0, grid_px, grid_py)
  apply_research(force)
  pcall(function() game.speed = 1000 end)

  local mode = req.mode or "measure"
  if mode == "save_idle" then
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

  local stamped, failed = stamp_blueprint(surface, force, bp, shift_x, shift_y, grid_x, grid_y, stamp_w, stamp_h)
  local ext_power = establish_external_power(surface, force, grid_px, grid_py, stamped)
  local ext_fluid = setup_fluid_supply(surface, force, grid_px, grid_py, stamped)
  local ext_train = setup_train_supply(surface, force, grid_px, grid_py, stamped)
  local supply_wagons = ext_train.supply_wagons or {}
  ext_train.supply_wagons = nil

  S = {
    req = req,
    surface = surface,
    force = force,
    stamped = stamped,
    failed = failed,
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

local function finish_measurement()
  local m = S.measure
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
  local min_spm = nil
  for _, name in ipairs(consumed_packs) do
    local count = consumed[name] or 0
    local spm = count * 3600.0 / measured_ticks
    per_pack_spm[name] = spm
    if min_spm == nil or spm < min_spm then min_spm = spm end
  end
  local produced_spm = {}
  for _, name in ipairs(produced_packs) do
    produced_spm[name] = (produced[name] or 0) * 3600.0 / measured_ticks
  end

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

  local data = {
    ok = true,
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
      sustained_spm = min_spm or 0,
      min_science_pack_spm = min_spm or 0,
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
    },
    setup = {
      stamped_entities = #S.stamped,
      failed_entities = S.failed,
      positioned_entities_failed = #S.failed,
      external_power = {
        substations = S.ext_power.substations,
        wired_substations = S.ext_power.wired_substations,
        external_poles = S.ext_power.external_poles,
        eii_connected = S.ext_power.eii_connected,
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
      powered_entity_count = 0,
      unpowered_entity_count = 0,
    },
  }
  for _, name in ipairs(consumed_packs) do
    data.measurement.science_consumed[name] = consumed[name] or 0
  end
  for _, name in ipairs(produced_packs) do
    data.measurement.science_produced[name] = produced[name] or 0
  end
  for _, rec in ipairs(S.stamped) do
    local e = rec.entity
    if e.valid and e.type ~= "electric-pole" then
      local ok, connected = pcall(function() return e.is_connected_to_electric_network() end)
      if ok and connected ~= nil then
        if connected then
          data.setup.powered_entity_count = data.setup.powered_entity_count + 1
        else
          data.setup.unpowered_entity_count = data.setup.unpowered_entity_count + 1
        end
      end
    end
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

  if S.ext_train and S.ext_train.stops and S.ext_train.stops > 0 and S.external_train_wagons then
    S.refill_counter = (S.refill_counter or 0) + 1
    if S.refill_counter >= 120 then
      S.refill_counter = 0
      for _, w in ipairs(S.external_train_wagons) do
        if w.valid then stock_cargo_wagon(w, TRAIN_INPUTS) end
      end
    end
  end

  if S.phase == "warmup" then
    if S.ticks >= S.warmup_ticks then
      S.phase = "measure"
      begin_measurement()
    end
    return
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
    pcall(function() script.on_event(defines.events.on_tick, nil) end)
  end
end)

script.on_event(defines.events.on_tick, on_tick)
