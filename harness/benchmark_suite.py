"""Blueprint benchmark suite for the Factorio optimizations harness.

Every case is a real, stampable Factorio blueprint.  Machine/chest/inserter
cells are deliberately simple so their physics can be checked independently of
the harness.  Fluid and train layouts are generated from explicit connection
tiles rather than hand-drawn screenshots.
"""
from __future__ import annotations

import json
from collections import deque
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG = json.loads((ROOT / "data" / "catalog.json").read_text())

PACKS = [
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
    "space-science-pack",
]
OTHER_PACKS = PACKS[2:]

DIR_VEC = {0: (0, -1), 4: (1, 0), 8: (0, 1), 12: (-1, 0)}


def footprint(name, direction=0):
    info = CATALOG["entities"].get(name, {})
    tw = info.get("tile_width", 1) or 1
    th = info.get("tile_height", 1) or 1
    if tw != th and direction in (4, 6, 12, 14):
        tw, th = th, tw
    return tw, th


def bbox(name, x, y, direction=0):
    tw, th = footprint(name, direction)
    return (x - tw / 2.0, y - th / 2.0, x + tw / 2.0, y + th / 2.0)


def rects_overlap(a, b, eps=1e-6):
    return not (
        a[2] <= b[0] + eps
        or b[2] <= a[0] + eps
        or a[3] <= b[1] + eps
        or b[3] <= a[1] + eps
    )


def mod_plan(name, count):
    return {
        "id": {"name": name, "quality": "normal"},
        "items": {"in_inventory": [{"inventory": 3, "stack": 0, "count": count}]},
    }


def item_plan(name, count, inventory=1, stack=0):
    return {
        "id": {"name": name, "quality": "normal"},
        "items": {"in_inventory": [{"inventory": inventory, "stack": stack, "count": count}]},
    }


def science_items(packs=None, count=40):
    packs = packs or PACKS
    return [item_plan(p, count, inventory=2, stack=i) for i, p in enumerate(packs)]


def lab_items(count=80, packs=None, modules=2):
    out = []
    if modules:
        out.append(mod_plan("productivity-module-2", modules))
    out.extend(science_items(packs or PACKS, count))
    return out


def prod_modules(recipe, machine="assembling-machine-3"):
    r = CATALOG["recipes"].get(recipe) or {}
    info = CATALOG["entities"].get(machine) or {}
    slots = info.get("module_slots", 0) or 0
    if slots and r.get("allow_productivity"):
        return [mod_plan("productivity-module-2", slots)]
    return []


def request_filters(items):
    filters = []
    for i, (name, count) in enumerate(items.items(), 1):
        filters.append({"name": name, "count": count, "index": i})
    return {"sections": [{"filters": filters}]}


class Layout:
    def __init__(self, width, height):
        self.w = width
        self.h = height
        self.ents = []
        self.rects = []
        self._n = 0

    def add(self, name, x, y, direction=0, recipe=None, items=None, request_filters_obj=None, filters=None, **extra):
        self._n += 1
        ent = {"entity_number": self._n, "name": name, "position": {"x": x, "y": y}}
        if direction:
            ent["direction"] = direction
        if recipe:
            ent["recipe"] = recipe
        if items:
            ent["items"] = items
        if request_filters_obj is not None:
            ent["request_filters"] = request_filters_obj
        if filters is not None:
            ent["filters"] = filters
        ent.update(extra)
        self.ents.append(ent)
        self.rects.append((bbox(name, x, y, direction), ent))
        return ent

    def is_free(self, rect):
        if rect[0] < -1e-6 or rect[1] < -1e-6 or rect[2] > self.w + 1e-6 or rect[3] > self.h + 1e-6:
            return False
        for r, _ in self.rects:
            if rects_overlap(rect, r):
                return False
        return True

    def add_if_free(self, name, x, y, direction=0, **kwargs):
        if not self.is_free(bbox(name, x, y, direction)):
            return None
        return self.add(name, x, y, direction, **kwargs)

    def blueprint_string(self, label):
        import runner

        return runner.encode_blueprint_string(
            {
                "blueprint": {
                    "item": "blueprint",
                    "label": label,
                    "version": 562949953421312,
                    "entities": self.ents,
                }
            }
        )


# ---------------------------------------------------------------------------
# Cell building blocks
# ---------------------------------------------------------------------------


def add_bot_machine(layout, x0, y0, recipe, inputs, inserter="fast-inserter", modules=None):
    """7x4 cell: requester chest + inserter -> 3x3 machine -> inserter -> provider chest."""
    cx, cy = x0 + 3.5, y0 + 2.5
    if modules is None:
        modules = prod_modules(recipe)
    layout.add(
        "assembling-machine-3",
        cx,
        cy,
        recipe=recipe,
        items=modules or None,
    )
    layout.add(
        "requester-chest",
        x0 + 0.5,
        cy,
        request_filters_obj=request_filters(inputs),
    )
    layout.add(inserter, x0 + 1.5, cy, direction=12)
    layout.add(inserter, x0 + 5.5, cy, direction=12)
    layout.add("passive-provider-chest", x0 + 6.5, cy)


def add_bot_lab(layout, x0, y0, request_counts=None, inserter="fast-inserter"):
    cx, cy = x0 + 3.5, y0 + 2.5
    layout.add(
        "lab",
        cx,
        cy,
        items=[mod_plan("productivity-module-2", 2)],
    )
    if request_counts is None:
        request_counts = {p: 30 for p in PACKS}
    layout.add(
        "requester-chest",
        x0 + 0.5,
        cy,
        request_filters_obj=request_filters(request_counts),
    )
    layout.add(inserter, x0 + 1.5, cy, direction=12)


def find_free_cell(layout, width=7, height=4, x_range=None, y_range=None):
    x_range = x_range or range(4, layout.w - width - 4)
    y_range = y_range or range(4, layout.h - height - 4)
    for y0 in y_range:
        for x0 in x_range:
            rect = (x0, y0 + 1, x0 + width, y0 + 1 + height - 1)
            if layout.is_free(rect):
                return x0, y0
    raise RuntimeError("no free cell in layout")


def place_bot_machines(layout, specs, x_range=None, y_range=None):
    for spec in specs:
        x0, y0 = find_free_cell(layout, x_range=x_range, y_range=y_range)
        add_bot_machine(layout, x0, y0, **spec)


def place_bot_labs(layout, n, x_range=None, y_range=None, request_counts=None):
    for _ in range(n):
        x0, y0 = find_free_cell(layout, x_range=x_range, y_range=y_range)
        add_bot_lab(layout, x0, y0, request_counts=request_counts)


def place_raw_providers(layout, counts, x_range=None, y_range=None):
    """Place passive provider chests stocked with the given item counts."""
    for name, count in counts.items():
        spot = None
        x_range = x_range or range(2, layout.w - 2)
        y_range = y_range or range(2, layout.h - 2)
        for y in y_range:
            for x in x_range:
                cx, cy = x + 0.5, y + 0.5
                if layout.is_free(bbox("passive-provider-chest", cx, cy)):
                    spot = (cx, cy)
                    break
            if spot:
                break
        if not spot:
            raise RuntimeError(f"no free tile for provider {name}")
        layout.add(
            "passive-provider-chest",
            spot[0],
            spot[1],
            items=[item_plan(name, count)],
        )


def is_electric(name):
    info = CATALOG["entities"].get(name) or {}
    return info.get("energy_source_type") == "electric" and name != "substation"


def auto_power(layout, margin=2.0):
    """Greedy internal-substation coverage with chained <=18-tile wire reach."""
    electric = [
        (ent, pos)
        for (rect, ent) in layout.rects
        for pos in [ent["position"]]
        if is_electric(ent["name"])
    ]
    targets = [(ent["name"], ent["position"]["x"], ent["position"]["y"]) for ent, _ in electric]
    remaining = list(range(len(targets)))
    subs = []

    def covered_by(cx, cy, idx):
        _, tx, ty = targets[idx]
        return abs(tx - cx) <= 8.9 and abs(ty - cy) <= 8.9

    def connected(cx, cy):
        return not subs or any((cx - sx) ** 2 + (cy - sy) ** 2 <= 18.0 * 18.0 - 1e-6 for sx, sy in subs)

    while remaining:
        first = remaining[0]
        _, ex, ey = targets[first]
        best = None
        for cy in range(max(1, int(ey - 9)), min(layout.h - 1, int(ey + 9) + 2)):
            for cx in range(max(1, int(ex - 9)), min(layout.w - 1, int(ex + 9) + 2)):
                rect = (cx - 1, cy - 1, cx + 1, cy + 1)
                if not layout.is_free(rect) or not connected(cx, cy):
                    continue
                covered = sum(1 for idx in remaining if covered_by(cx, cy, idx))
                if covered == 0:
                    continue
                score = (covered, -abs(cx - ex) - abs(cy - ey))
                if best is None or score > best[0]:
                    best = (score, cx, cy)
        if best is None and subs:
            # No connected substation can directly cover the target; place a
            # relay within wire reach of the existing island, closest to target.
            relay = None
            for cy in range(1, layout.h - 2):
                for cx in range(1, layout.w - 2):
                    rect = (cx - 1, cy - 1, cx + 1, cy + 1)
                    if not layout.is_free(rect) or not connected(cx, cy):
                        continue
                    d2 = (cx - ex) ** 2 + (cy - ey) ** 2
                    if relay is None or d2 < relay[0]:
                        relay = (d2, cx, cy)
            if relay is not None:
                _, cx, cy = relay
                lay_covered = sum(1 for idx in remaining if covered_by(cx, cy, idx))
                best = ((lay_covered, -(abs(cx - ex) + abs(cy - ey))), cx, cy)
        if best is None:
            raise RuntimeError(f"cannot place connected substation for {targets[first]} in {layout.w}x{layout.h}")
        _, cx, cy = best
        layout.add("substation", cx, cy)
        subs.append((cx, cy))
        remaining = [idx for idx in remaining if not covered_by(cx, cy, idx)]


# ---------------------------------------------------------------------------
# Fluid routing
# ---------------------------------------------------------------------------


def tile_of(x, y):
    return (int(round(x - 0.5)), int(round(y - 0.5)))


def center_of(tile):
    return (tile[0] + 0.5, tile[1] + 0.5)


def blocker_tiles(layout):
    blocked = set()
    for rect, _ in layout.rects:
        x0 = int(round(rect[2] - rect[0]))
        y0 = int(round(rect[3] - rect[1]))
        # Tile footprints are aligned to integers in this suite.
        ix0 = int(round(rect[0]))
        iy0 = int(round(rect[1]))
        for ix in range(ix0, ix0 + x0):
            for iy in range(iy0, iy0 + y0):
                blocked.add((ix, iy))
    return blocked


def route_fluid_networks(layout, networks):
    """Connect all endpoint tiles per network without mixing fluids.

    Routes normally stay planar, but may use a vertical/horizontal
    pipe-to-ground pair to tunnel under another network's pipe cell when a
    planar route is blocked.  networks values may be lists of endpoint tiles or
    dicts {"endpoints": [...], "path": [(x,y), ...]} with guiding waypoints.
    """
    norm = {}
    for name, val in networks.items():
        if isinstance(val, dict):
            norm[name] = {
                "endpoints": list(val.get("endpoints", [])),
                "path": list(val.get("path", [])),
            }
        else:
            norm[name] = {"endpoints": list(val), "path": []}

    blocked = blocker_tiles(layout)
    net_cells = {name: set() for name in norm}
    used_entities = set()  # pipe-to-ground entity cells
    jump_specs = []        # (tile, direction)

    all_endpoint_tiles = {
        n: {tile_of(x, y) for x, y in data["endpoints"]} for n, data in norm.items()
    }
    vdirs = [((0, -1), 0), ((1, 0), 4), ((0, 1), 8), ((-1, 0), 12)]
    vec_to_dir = {v: d for v, d in vdirs}

    def other_pipe_cells(name):
        out = set()
        for other, cells in net_cells.items():
            if other != name:
                out |= cells
        return out

    def forbidden_adjacent_other(name):
        bad = set()
        for other, cells in net_cells.items():
            if other == name:
                continue
            for ix, iy in cells:
                bad.add((ix, iy))
                for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)):
                    bad.add((ix + dx, iy + dy))
        for other, cells in all_endpoint_tiles.items():
            if other == name:
                continue
            for ix, iy in cells:
                for dx in range(-2, 3):
                    for dy in range(-2, 3):
                        if abs(dx) + abs(dy) <= 2:
                            bad.add((ix + dx, iy + dy))
        return bad

    def connect_tile(name, start, bad_other):
        """Route from start to existing net_cells[name]; return (cells, jumps)."""
        goal_cells = net_cells[name]
        if start in goal_cells:
            return set(), []
        other_cells = other_pipe_cells(name)
        q = deque([start])
        prev = {start: None}   # value: (prev_cell, jump_dir_vec_or_None)
        found = None
        while q:
            cur = q.popleft()
            if cur in goal_cells:
                found = cur
                break
            cx, cy = cur
            # Normal step.
            for (dx, dy), _ in vdirs:
                nxt = (cx + dx, cy + dy)
                if nxt in prev:
                    continue
                if not (0 <= nxt[0] < layout.w and 0 <= nxt[1] < layout.h):
                    continue
                if nxt in blocked or nxt in used_entities:
                    continue
                if nxt not in goal_cells and nxt in bad_other:
                    continue
                prev[nxt] = (cur, None)
                q.append(nxt)
            # Underground jump over an existing other-network pipe.
            for (dx, dy), _ in vdirs:
                mid = (cx + 2 * dx, cy + 2 * dy)
                if mid not in other_cells:
                    continue
                end = (cx + 4 * dx, cy + 4 * dy)
                e1 = (cx + dx, cy + dy)
                e2 = (cx + 3 * dx, cy + 3 * dy)
                if not (0 <= end[0] < layout.w and 0 <= end[1] < layout.h):
                    continue
                if end in prev or end in blocked or end in used_entities:
                    continue
                if end not in goal_cells and end in bad_other:
                    continue
                ok = True
                for e in (e1, e2):
                    if not (0 <= e[0] < layout.w and 0 <= e[1] < layout.h):
                        ok = False; break
                    if e in blocked or e in used_entities or e in other_cells or e in goal_cells:
                        ok = False; break
                    if e in all_endpoint_tiles[name]:
                        ok = False; break
                if not ok:
                    continue
                prev[end] = (cur, (dx, dy))
                q.append(end)
        if found is None:
            return None, None
        cells = []
        jumps = []
        cur = found
        while cur is not None:
            if cur not in goal_cells:
                cells.append(cur)
            item = prev[cur]
            if item is None:
                break
            parent, jdir = item
            if jdir is not None:
                cx, cy = parent
                dx, dy = jdir
                # parent surface pipe at parent, end surface pipe at cur
                e1 = (cx + dx, cy + dy)
                e2 = (cx + 3 * dx, cy + 3 * dy)
                dir1 = vec_to_dir[(-dx, -dy)]
                dir2 = vec_to_dir[(dx, dy)]
                jumps.append((e1, dir1))
                jumps.append((e2, dir2))
            cur = parent
        return set(cells), jumps

    for name, data in norm.items():
        endpoints = [tile_of(x, y) for x, y in data["endpoints"]]
        path_tiles = [tile_of(x, y) for x, y in data["path"]]
        if not endpoints and not path_tiles:
            continue
        for t in endpoints + path_tiles:
            if t in blocked:
                raise RuntimeError(f"fluid endpoint {t} for {name} is inside a solid entity")
            for other, cells in net_cells.items():
                if other != name and (t in cells or any((t[0] + dx, t[1] + dy) in cells for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)))):
                    raise RuntimeError(f"fluid endpoint {t} for {name} touches {other}")

        seeds = path_tiles if path_tiles else endpoints[:1]
        net_cells[name].add(seeds[0])
        for target in seeds[1:] + (endpoints if path_tiles else endpoints[1:]):
            bad_other = forbidden_adjacent_other(name)
            if target in blocked:
                raise RuntimeError(f"blocked fluid endpoint {target}")
            cells, jumps = connect_tile(name, target, bad_other)
            if cells is None:
                raise RuntimeError(f"no pipe route for {name} to {target}")
            net_cells[name] |= cells
            for cell, d in jumps:
                used_entities.add(cell)
                jump_specs.append((cell, d))
        # Mark entity cells early for subsequent networks.
        for cell in sorted(net_cells[name]):
            x, y = center_of(cell)
            layout.add("pipe", x, y, _pipe_net=None)

    # Add pipe-to-ground entities last (their surface connections meet the pipes).
    for cell, d in jump_specs:
        x, y = center_of(cell)
        layout.add("pipe-to-ground", x, y, direction=d)

    for ent in layout.ents:
        ent.pop("_pipe_net", None)
    return {name: {center_of(c) for c in cells} for name, cells in net_cells.items()}


# ---------------------------------------------------------------------------
# Individual benchmark blueprints
# ---------------------------------------------------------------------------


def lab_physics(nbeacons):
    lay = Layout(36, 36)
    offsets = [(5, 0), (-5, 0), (0, 5), (0, -5), (5, 5), (-5, 5), (5, -5), (-5, -5)]
    for ox, oy in [(0, 0), (18, 0), (0, 18), (18, 18)]:
        lay.add("lab", ox + 8.5, oy + 8.5, items=lab_items(200))
        lay.add("substation", ox + 6, oy + 6)
        for dx, dy in offsets[:nbeacons]:
            lay.add(
                "beacon",
                ox + 8.5 + dx,
                oy + 8.5 + dy,
                items=[mod_plan("speed-module-2", 2)],
            )
    return lay


def eff2_power_floor():
    lay = Layout(32, 28)
    for ox, oy in [(0, 0), (16, 0), (0, 14), (16, 14)]:
        lay.add(
            "assembling-machine-3",
            ox + 8.5,
            oy + 8.5,
            recipe="automation-science-pack",
            items=[mod_plan("efficiency-module-2", 2)],
        )
        lay.add("substation", ox + 4, oy + 4)
        lay.add("inserter", ox + 6.5, oy + 8.5, direction=12)
        lay.add("inserter", ox + 10.5, oy + 8.5, direction=4)
        lay.add("inserter", ox + 8.5, oy + 10.5, direction=0)
        lay.add(
            "steel-chest",
            ox + 5.5,
            oy + 8.5,
            items=[item_plan("copper-plate", 1000)],
        )
        lay.add(
            "steel-chest",
            ox + 11.5,
            oy + 8.5,
            items=[item_plan("iron-gear-wheel", 1000)],
        )
        lay.add("steel-chest", ox + 8.5, oy + 11.5)
        lay.add(
            "beacon",
            ox + 8.5,
            oy + 3.5,
            items=[mod_plan("efficiency-module-2", 2)],
        )
    return lay


def roboport_charging():
    lay = Layout(20, 16)
    lay.add(
        "roboport",
        10,
        10,
        items=[item_plan("logistic-robot", 500, inventory=1)],
    )
    lay.add("substation", 8, 4)
    lay.add(
        "passive-provider-chest",
        4.5,
        10.5,
        items=[item_plan("iron-plate", 4000)],
    )
    lay.add(
        "requester-chest",
        15.5,
        10.5,
        request_filters_obj=request_filters({"iron-plate": 4000}),
    )
    return lay


def bot_red_green_science():
    lay = Layout(60, 60)
    lay.add("roboport", 30, 30, items=[item_plan("logistic-robot", 400, inventory=1)])
    place_bot_machines(
        lay,
        [
            dict(recipe="copper-cable", inputs={"copper-plate": 40}),
            dict(recipe="iron-gear-wheel", inputs={"iron-plate": 40}),
            dict(recipe="electronic-circuit", inputs={"iron-plate": 30, "copper-cable": 40}),
            dict(
                recipe="inserter",
                inputs={"iron-plate": 30, "iron-gear-wheel": 30, "electronic-circuit": 30},
            ),
            dict(recipe="transport-belt", inputs={"iron-plate": 30, "iron-gear-wheel": 30}),
            dict(
                recipe="automation-science-pack",
                inputs={"copper-plate": 40, "iron-gear-wheel": 40},
            ),
            dict(
                recipe="automation-science-pack",
                inputs={"copper-plate": 40, "iron-gear-wheel": 40},
            ),
            dict(
                recipe="logistic-science-pack",
                inputs={"inserter": 30, "transport-belt": 30},
            ),
            dict(
                recipe="logistic-science-pack",
                inputs={"inserter": 30, "transport-belt": 30},
            ),
        ],
        x_range=range(8, 45),
        y_range=range(8, 36),
    )
    place_bot_labs(lay, 8, x_range=range(8, 45), y_range=range(8, 36), request_counts={p: 8 for p in PACKS})
    place_raw_providers(
        lay,
        {
            "iron-plate": 4000,
            "copper-plate": 4000,
            "military-science-pack": 1000,
            "chemical-science-pack": 1000,
            "production-science-pack": 1000,
            "utility-science-pack": 1000,
            "space-science-pack": 1000,
        },
        x_range=range(8, 50),
        y_range=range(8, 50),
    )
    auto_power(lay)
    return lay


def belt_red_green_science():
    lay = Layout(60, 16)
    # All science assemblers feed the belt upstream of all labs.
    machines = [
        ("automation-science-pack", 9.5),
        ("automation-science-pack", 16.5),
        ("logistic-science-pack", 23.5),
        ("logistic-science-pack", 30.5),
    ]
    for recipe, cx in machines:
        lay.add(
            "assembling-machine-3",
            cx,
            7.5,
            recipe=recipe,
            items=prod_modules(recipe),
        )
        inputs = (
            ["copper-plate", "iron-gear-wheel"]
            if recipe == "automation-science-pack"
            else ["inserter", "transport-belt"]
        )
        lay.add(
            "steel-chest",
            cx - 3,
            7.5,
            items=[item_plan(inputs[0], 1000)],
        )
        lay.add("inserter", cx - 2, 7.5, direction=12)
        lay.add(
            "steel-chest",
            cx + 3,
            7.5,
            items=[item_plan(inputs[1], 1000)],
        )
        lay.add("inserter", cx + 2, 7.5, direction=4)
        # Unload onto the belt row below.
        lay.add("inserter", cx, 9.5, direction=0)

    # Main express belt line eastbound.
    for x in [7.5 + i for i in range(52)]:
        lay.add("express-transport-belt", x, 10.5, direction=4)

    # Express splitter and underground belt hardware on a short side run.
    lay.add("express-transport-belt", 2.5, 2.5, direction=4)
    lay.add("express-splitter", 4.0, 2.5, direction=4)
    lay.add("express-transport-belt", 6.5, 2.5, direction=4)
    lay.add("express-underground-belt", 8.5, 2.5, direction=4)
    lay.add("express-underground-belt", 11.5, 2.5, direction=4)
    lay.add("express-transport-belt", 12.5, 2.5, direction=4)

    # Labs downstream of every assembler, preloaded with the five other packs.
    for cx in [38.5, 44.5, 50.5, 56.5]:
        lay.add(
            "lab",
            cx,
            13.5,
            items=[mod_plan("productivity-module-2", 2)] + science_items(OTHER_PACKS, 150),
        )
        lay.add("fast-inserter", cx, 11.5, direction=0)

    for cx in [4, 14, 24, 34, 44, 54]:
        lay.add("substation", cx, 5)
    return lay


def hybrid_blue_science():
    lay = Layout(60, 60)
    lay.add("roboport", 30, 30, items=[item_plan("logistic-robot", 400, inventory=1)])

    # Basic oil processing makes petroleum gas; heavy/light cracking is covered by #11.
    lay.add("oil-refinery", 10.5, 57.5, recipe="basic-oil-processing", items=prod_modules("basic-oil-processing", "oil-refinery"))
    lay.add("pump", 24.5, 59)
    lay.add("chemical-plant", 34.5, 42.5, recipe="sulfur", items=prod_modules("sulfur", "chemical-plant"))
    lay.add("chemical-plant", 44.5, 42.5, recipe="plastic-bar", items=prod_modules("plastic-bar", "chemical-plant"))
    # Plastic plant solid inputs/outputs.
    lay.add("inserter", 42.5, 43.5, direction=12)
    lay.add("steel-chest", 41.5, 43.5, items=[item_plan("coal", 1000)])
    lay.add("inserter", 46.5, 42.5, direction=12)
    lay.add("passive-provider-chest", 47.5, 42.5)
    # Sulfur output to provider chest.
    lay.add("inserter", 32.5, 42.5, direction=4)
    lay.add("passive-provider-chest", 31.5, 42.5)

    networks = {
        "petroleum": [
            (8.5, 54.5),
            (10.5, 54.5),
            (12.5, 54.5),
            (35.5, 40.5),   # sulfur plant petroleum input
            (43.5, 40.5),   # plastic plant fluid inputs (same fluid)
            (45.5, 40.5),
        ],
        "water": [
            (24.5, 57.5),   # pump output target
            (33.5, 40.5),   # sulfur plant water input
        ],
    }
    # Refinery basic-oil-processing has one output product; only its used box emits.
    route_fluid_networks(lay, networks)

    specs = [
        dict(recipe="engine-unit", inputs={"steel-plate": 30, "iron-gear-wheel": 30, "pipe": 30}),
        dict(recipe="engine-unit", inputs={"steel-plate": 30, "iron-gear-wheel": 30, "pipe": 30}),
        dict(
            recipe="advanced-circuit",
            inputs={"electronic-circuit": 40, "plastic-bar": 40, "copper-cable": 40},
        ),
        dict(
            recipe="advanced-circuit",
            inputs={"electronic-circuit": 40, "plastic-bar": 40, "copper-cable": 40},
        ),
        dict(
            recipe="chemical-science-pack",
            inputs={"engine-unit": 20, "advanced-circuit": 20, "sulfur": 20},
        ),
        dict(
            recipe="chemical-science-pack",
            inputs={"engine-unit": 20, "advanced-circuit": 20, "sulfur": 20},
        ),
    ]
    place_bot_machines(lay, specs, x_range=range(8, 42), y_range=range(6, 34))
    place_bot_labs(lay, 4, x_range=range(8, 42), y_range=range(6, 34), request_counts={p: 5 for p in PACKS})
    place_raw_providers(
        lay,
        {
            "steel-plate": 3000,
            "iron-gear-wheel": 3000,
            "pipe": 3000,
            "electronic-circuit": 3000,
            "copper-cable": 3000,
            "engine-unit": 300,
            "advanced-circuit": 300,
            "sulfur": 300,
            "automation-science-pack": 1000,
            "logistic-science-pack": 1000,
            "military-science-pack": 1000,
            "production-science-pack": 1000,
            "utility-science-pack": 1000,
            "space-science-pack": 1000,
        },
        x_range=range(8, 50),
        y_range=range(6, 50),
    )
    auto_power(lay)
    return lay


def direct_insertion_circuits():
    lay = Layout(18, 12)
    # Cable 1 -> green circuits -> red circuits.
    lay.add("assembling-machine-3", 4.5, 4.5, recipe="copper-cable", items=prod_modules("copper-cable"))
    lay.add("assembling-machine-3", 8.5, 4.5, recipe="electronic-circuit", items=prod_modules("electronic-circuit"))
    lay.add("assembling-machine-3", 12.5, 4.5, recipe="advanced-circuit", items=prod_modules("advanced-circuit"))
    # Cable 2 -> red circuits.
    lay.add("assembling-machine-3", 12.5, 8.5, recipe="copper-cable", items=prod_modules("copper-cable"))
    # Feeders.
    lay.add("steel-chest", 1.5, 4.5, items=[item_plan("copper-plate", 2000)])
    lay.add("inserter", 2.5, 4.5, direction=12)
    lay.add("steel-chest", 8.5, 1.5, items=[item_plan("iron-plate", 1000)])
    lay.add("inserter", 8.5, 2.5, direction=0)
    lay.add("inserter", 6.5, 4.5, direction=12)
    lay.add("inserter", 10.5, 4.5, direction=12)
    lay.add("steel-chest", 12.5, 1.5, items=[item_plan("plastic-bar", 1000)])
    lay.add("inserter", 12.5, 2.5, direction=0)
    lay.add("inserter", 12.5, 6.5, direction=8)
    lay.add("steel-chest", 9.5, 8.5, items=[item_plan("copper-plate", 2000)])
    lay.add("inserter", 10.5, 8.5, direction=12)
    lay.add("inserter", 14.5, 4.5, direction=12)
    lay.add("steel-chest", 15.5, 4.5)
    lay.add("substation", 8, 8)
    return lay


def balanced_oil_cracking():
    lay = Layout(60, 32)
    lay.add("oil-refinery", 8.5, 29.5, recipe="advanced-oil-processing", items=prod_modules("advanced-oil-processing", "oil-refinery"))
    lay.add("pump", 50.5, 31)
    # Heavy cracking, light cracking, lubricant, and a petroleum solid-fuel sink.
    lay.add("chemical-plant", 10.5, 5.5, recipe="heavy-oil-cracking", items=prod_modules("heavy-oil-cracking", "chemical-plant"))
    lay.add("chemical-plant", 26.5, 5.5, recipe="light-oil-cracking", items=prod_modules("light-oil-cracking", "chemical-plant"))
    lay.add("chemical-plant", 42.5, 5.5, recipe="lubricant", items=prod_modules("lubricant", "chemical-plant"))
    lay.add(
        "chemical-plant",
        26.5,
        16.5,
        recipe="solid-fuel-from-petroleum-gas",
        items=prod_modules("solid-fuel-from-petroleum-gas", "chemical-plant"),
    )
    networks = {
        "water": [
            (50.5, 29.5),    # pump output
            (9.5, 3.5),      # heavy cracker water input
            (25.5, 3.5),     # light cracker water input
        ],
        "heavy": [
            (6.5, 26.5),     # refinery heavy output
            (11.5, 3.5),     # heavy cracker heavy input
            (41.5, 3.5),     # lubricant inputs (single fluid)
            (43.5, 3.5),
        ],
        "light": [
            (8.5, 26.5),     # refinery light output
            (9.5, 7.5),      # heavy cracker light outputs
            (11.5, 7.5),
            (27.5, 3.5),     # light cracker light input
        ],
        "petroleum": [
            (10.5, 26.5),    # refinery petroleum output
            (25.5, 7.5),     # light cracker petroleum outputs
            (27.5, 7.5),
            (25.5, 14.5),    # solid fuel fluid inputs
            (27.5, 14.5),
        ],
    }
    route_fluid_networks(lay, networks)
    auto_power(lay)
    return lay


def full_7pack_150spm():
    return build_full_7pack()


def heavy_oil_jam():
    lay = Layout(36, 24)
    lay.add("oil-refinery", 8.5, 21.5, recipe="advanced-oil-processing", items=prod_modules("advanced-oil-processing", "oil-refinery"))
    # Consume light and petroleum; heavy output has no pipe and jams the refinery.
    lay.add("chemical-plant", 24.5, 16.5, recipe="solid-fuel-from-light-oil", items=prod_modules("solid-fuel-from-light-oil", "chemical-plant"))
    lay.add("chemical-plant", 24.5, 22.5, recipe="solid-fuel-from-petroleum-gas", items=prod_modules("solid-fuel-from-petroleum-gas", "chemical-plant"))
    networks = {
        "light": [
            (8.5, 18.5),    # light output
            (23.5, 14.5),   # light sink inputs
            (25.5, 14.5),
        ],
        "petroleum": [
            (10.5, 18.5),
            (23.5, 20.5),
            (25.5, 20.5),
        ],
    }
    route_fluid_networks(lay, networks)
    auto_power(lay)
    return lay


def bot_charging_starvation():
    lay = Layout(60, 60)
    lay.add("roboport", 30, 30, items=[item_plan("logistic-robot", 500, inventory=1)])
    lay.add("passive-provider-chest", 10.5, 10.5, items=[item_plan("iron-plate", 4000)])
    lay.add("requester-chest", 49.5, 49.5, request_filters_obj=request_filters({"iron-plate": 4000}))
    lay.add("substation", 26, 26)
    return lay


def saturated_inserter():
    lay = Layout(20, 20)
    lay.add(
        "assembling-machine-3",
        10.5,
        10.5,
        recipe="copper-cable",
        items=prod_modules("copper-cable"),
    )
    lay.add("steel-chest", 7.5, 10.5, items=[item_plan("copper-plate", 1000)])
    lay.add("inserter", 8.5, 10.5, direction=12)
    lay.add("inserter", 12.5, 10.5, direction=12)
    lay.add("steel-chest", 13.5, 10.5)
    for dx, dy in [(5, 0), (-5, 0), (0, 5), (0, -5), (5, 5), (-5, 5), (5, -5), (-5, -5)][::1]:
        pass
    # Six speed beacons (top, bottom, four corners) shared around the assembler.
    for dx, dy in [(0, -5), (0, 5), (5, 5), (-5, 5), (5, -5), (-5, -5)]:
        lay.add(
            "beacon",
            10.5 + dx,
            10.5 + dy,
            items=[mod_plan("speed-module-2", 2)],
        )
    lay.add("substation", 8, 8)
    return lay


def unpowered_corner():
    lay = Layout(28, 22)
    lay.add("substation", 10, 10)
    # Two labs inside the substation square, two just outside it.
    for x, y in [(5.5, 5.5), (14.5, 5.5), (20.5, 5.5), (20.5, 14.5)]:
        lay.add("lab", x, y, items=lab_items(200))
    return lay


def sparse_long_flight():
    lay = Layout(100, 100)
    lay.add("roboport", 25, 50, items=[item_plan("logistic-robot", 300, inventory=1)])
    lay.add("roboport", 74, 50, items=[item_plan("logistic-robot", 300, inventory=1)])
    # West provider stock, ~70 tiles from the east-side consumer.
    for i, (name, count) in enumerate([
        ("iron-plate", 3000),
        ("copper-plate", 3000),
        ("logistic-science-pack", 1000),
        ("military-science-pack", 1000),
        ("chemical-science-pack", 1000),
        ("production-science-pack", 1000),
        ("utility-science-pack", 1000),
        ("space-science-pack", 1000),
    ]):
        lay.add("passive-provider-chest", 12.5 + (i % 4), 43.5 + (i // 4) * 3, items=[item_plan(name, count)])
    # East-side production and labs.
    add_bot_machine(
        lay,
        78,
        34,
        recipe="iron-gear-wheel",
        inputs={"iron-plate": 100},
    )
    add_bot_machine(
        lay,
        78,
        39,
        recipe="automation-science-pack",
        inputs={"copper-plate": 100, "iron-gear-wheel": 100},
    )
    # Lab requests all packs; red science is produced locally, the other five fly ~70 tiles.
    add_bot_lab(
        lay,
        78,
        44,
        request_counts={p: 30 for p in PACKS},
    )
    lay.add("substation", 25, 44)
    lay.add("substation", 74, 44)
    lay.add("substation", 86, 44)
    return lay


def train_unload_cap():
    lay = Layout(36, 20)
    # Short vertical rail spur and a wagon prefilled with one item so refill cannot mix it.
    for y in [7, 9, 11, 13, 15]:
        lay.add("straight-rail", 17, y, direction=0)
    lay.add("cargo-wagon", 17, 11, direction=0, items=[item_plan("iron-plate", 4800, inventory=1)])
    lay.add("train-stop", 32, 11, direction=4)
    lay.add("substation", 26, 13)
    # One basic yellow inserter is the only train unload path.
    lay.add("inserter", 18.5, 11.5, direction=12)
    lay.add("steel-chest", 19.5, 11.5)
    lay.add("inserter", 20.5, 11.5, direction=12)
    lay.add(
        "assembling-machine-3",
        22.5,
        11.5,
        recipe="iron-gear-wheel",
        items=prod_modules("iron-gear-wheel"),
    )
    lay.add("inserter", 24.5, 11.5, direction=12)
    lay.add("steel-chest", 25.5, 11.5)
    # Second downstream gear consumer fed from the same chest.
    lay.add("fast-inserter", 19.5, 12.5, direction=0)
    lay.add(
        "assembling-machine-3",
        19.5,
        14.5,
        recipe="iron-gear-wheel",
        items=prod_modules("iron-gear-wheel"),
    )
    lay.add("inserter", 21.5, 14.5, direction=12)
    lay.add("steel-chest", 22.5, 14.5)
    return lay


# ---------------------------------------------------------------------------
# Full 7-pack factory
# ---------------------------------------------------------------------------


def _recipe_item_inputs(recipe, count=8):
    r = CATALOG["recipes"].get(recipe) or {}
    return {
        ing["name"]: count
        for ing in r.get("ingredients", [])
        if ing.get("type", "item") == "item"
    }


def _add_fluid_item_machine(lay, cx, cy, recipe, inputs, inserter="fast-inserter"):
    """3x3 machine with item requester/provider chests and a fluid input port."""
    lay.add("assembling-machine-3", cx, cy, recipe=recipe, items=prod_modules(recipe))
    lay.add("requester-chest", cx - 3, cy, request_filters_obj=request_filters(inputs))
    lay.add(inserter, cx - 2, cy, direction=12)
    lay.add(inserter, cx + 2, cy, direction=12)
    lay.add("passive-provider-chest", cx + 3, cy)


def _add_bot_furnace(lay, x0, y0, recipe, inputs, inserter="fast-inserter"):
    cx, cy = x0 + 3.5, y0 + 2.5
    lay.add("electric-furnace", cx, cy, recipe=recipe, items=prod_modules(recipe, "electric-furnace"))
    lay.add("requester-chest", x0 + 0.5, cy, request_filters_obj=request_filters(inputs))
    lay.add(inserter, x0 + 1.5, cy, direction=12)
    lay.add(inserter, x0 + 5.5, cy, direction=12)
    lay.add("passive-provider-chest", x0 + 6.5, cy)


def _place_beacons_near(lay, targets, limit=8):
    placed = 0
    for tx, ty in targets:
        if placed >= limit:
            break
        for dx, dy in [(4, 0), (-4, 0), (0, 4), (0, -4), (4, 4), (-4, 4), (4, -4), (-4, -4), (3, 0), (-3, 0), (0, 3), (0, -3)]:
            bx, by = tx + dx, ty + dy
            rect = bbox("beacon", bx, by)
            if lay.is_free(rect):
                lay.add("beacon", bx, by, items=[mod_plan("speed-module-2", 2)])
                placed += 1
                break
    return placed


def build_full_7pack():
    """A 100x100 bot-driven full 7-pack science stamp.

    Raw items and space science arrive by train; oil/water enter at the
    bottom boundary and are cracked/piped to sulfur, plastic, acid, lube and
    fluid-consuming assemblers.  Six science packs are produced internally,
    prod2 is installed wherever eligible, speed beacons boost the science
    lines, and the four roboports keep a valid 2x2 tiling gap.
    """
    lay = Layout(100, 100)
    for x, y in [(25, 25), (73, 25), (25, 73), (73, 73), (50, 34), (50, 66)]:
        lay.add("roboport", x, y, items=[item_plan("logistic-robot", 300, inventory=1)])

    # Two train input stops and six single-item raw wagons on vertical spurs.
    raw_wagons = [
        ("iron-plate", 4000),
        ("copper-plate", 4000),
        ("steel-plate", 4000),
        ("coal", 2000),
        ("stone", 2000),
        ("space-science-pack", 80000),
    ]
    for i, (item, count) in enumerate(raw_wagons):
        wx = 15 + i * 10
        for ry in [7, 9, 11, 13, 15]:
            lay.add("straight-rail", wx, ry, direction=0)
        lay.add(
            "cargo-wagon",
            wx,
            11,
            direction=0,
            items=[item_plan(item, count, inventory=1)],
        )
        lay.add("bulk-inserter", wx + 1.5, 11.5, direction=12)
        lay.add(
            "passive-provider-chest",
            wx + 2.5,
            11.5,
            items=[item_plan(item, count)],
        )
    lay.add("train-stop", 17, 5, direction=4)
    lay.add("train-stop", 57, 5, direction=4)

    # Bottom boundary oil + water cluster.
    lay.add(
        "oil-refinery",
        60.5,
        97.5,
        recipe="advanced-oil-processing",
        items=prod_modules("advanced-oil-processing", "oil-refinery"),
    )
    lay.add("pump", 66.5, 99)
    # Two extra basic-oil refineries for bulk petroleum gas.
    for rx in [10.5, 20.5, 30.5, 40.5]:
        lay.add(
            "oil-refinery",
            rx,
            97.5,
            recipe="basic-oil-processing",
            items=prod_modules("basic-oil-processing", "oil-refinery"),
        )
    lay.add(
        "chemical-plant",
        68.5,
        81.5,
        recipe="heavy-oil-cracking",
        items=prod_modules("heavy-oil-cracking", "chemical-plant"),
    )
    lay.add(
        "chemical-plant",
        76.5,
        81.5,
        recipe="light-oil-cracking",
        items=prod_modules("light-oil-cracking", "chemical-plant"),
    )
    lay.add(
        "chemical-plant",
        84.5,
        81.5,
        recipe="lubricant",
        items=prod_modules("lubricant", "chemical-plant"),
    )
    lay.add(
        "chemical-plant",
        62.5,
        88.5,
        recipe="sulfur",
        items=prod_modules("sulfur", "chemical-plant"),
    )
    lay.add(
        "chemical-plant",
        70.5,
        88.5,
        recipe="plastic-bar",
        items=prod_modules("plastic-bar", "chemical-plant"),
    )
    lay.add(
        "chemical-plant",
        78.5,
        88.5,
        recipe="sulfuric-acid",
        items=prod_modules("sulfuric-acid", "chemical-plant"),
    )
    # Sulfur item output.
    lay.add("inserter", 64.5, 88.5, direction=12)
    lay.add("passive-provider-chest", 65.5, 88.5)
    # Plastic coal input and output.
    lay.add("requester-chest", 67.5, 88.5, request_filters_obj=request_filters({"coal": 10}))
    lay.add("inserter", 68.5, 88.5, direction=12)
    lay.add("inserter", 72.5, 88.5, direction=12)
    lay.add("passive-provider-chest", 73.5, 88.5)
    # Acid sulfur/iron inputs.
    lay.add(
        "requester-chest",
        75.5,
        88.5,
        request_filters_obj=request_filters({"sulfur": 10, "iron-plate": 10}),
    )
    lay.add("inserter", 76.5, 88.5, direction=12)
    # Fluid-consuming assemblers.
    _add_fluid_item_machine(
        lay,
        74.5,
        95.5,
        "processing-unit",
        {"electronic-circuit": 15, "advanced-circuit": 10},
    )
    _add_fluid_item_machine(
        lay,
        81.5,
        95.5,
        "processing-unit",
        {"electronic-circuit": 15, "advanced-circuit": 10},
    )
    lay.add(
        "chemical-plant",
        94.5,
        95.5,
        recipe="battery",
        items=prod_modules("battery", "chemical-plant"),
    )
    lay.add(
        "requester-chest",
        91.5,
        95.5,
        request_filters_obj=request_filters({"iron-plate": 10, "copper-plate": 10}),
    )
    lay.add("inserter", 92.5, 95.5, direction=12)
    lay.add("inserter", 96.5, 95.5, direction=12)
    lay.add("passive-provider-chest", 97.5, 95.5)
    _add_fluid_item_machine(
        lay,
        91.5,
        88.5,
        "electric-engine-unit",
        {"engine-unit": 10, "electronic-circuit": 10},
    )

    networks = {
        "water": [
            (66.5, 97.5),     # pump
            (67.5, 79.5),     # heavy cracker water
            (75.5, 79.5),     # light cracker water
            (61.5, 86.5),     # sulfur water
            (77.5, 86.5),     # acid water inputs
            (79.5, 86.5),
        ],
        "heavy": [
            (58.5, 94.5),     # refinery heavy
            (69.5, 79.5),     # heavy cracker heavy
            (83.5, 79.5),     # lubricant heavy inputs
            (85.5, 79.5),
        ],
        "light": [
            (60.5, 94.5),     # refinery light
            (67.5, 83.5),     # heavy cracker light outputs
            (69.5, 83.5),
            (77.5, 79.5),     # light cracker light
        ],
        "petroleum": [
            (62.5, 94.5),     # advanced refinery petroleum
            (8.5, 94.5),      # basic refinery 1 outputs
            (10.5, 94.5),
            (12.5, 94.5),
            (18.5, 94.5),     # basic refinery 2 outputs
            (20.5, 94.5),
            (22.5, 94.5),
            (28.5, 94.5),     # basic refinery 3 outputs
            (30.5, 94.5),
            (32.5, 94.5),
            (38.5, 94.5),     # basic refinery 4 outputs
            (40.5, 94.5),
            (42.5, 94.5),
            (75.5, 83.5),     # light cracker petroleum outputs
            (77.5, 83.5),
            (63.5, 86.5),     # sulfur petroleum
            (69.5, 86.5),     # plastic petroleum inputs
            (71.5, 86.5),
        ],
        "acid": [
            (77.5, 90.5),     # acid plant outputs
            (79.5, 90.5),
            (74.5, 93.5),     # processing unit inputs
            (81.5, 93.5),
            (93.5, 93.5),     # battery plant acid inputs
            (95.5, 93.5),
        ],
        "lube": [
            (83.5, 83.5),     # lube plant outputs
            (85.5, 83.5),
            (91.5, 86.5),     # electric engine input
        ],
    }
    route_fluid_networks(lay, networks)
    # Top-edge crude-oil and water collector rows. Refineries and water pump at
    # the south edge face south (basic crude at x=9..42; advanced water at
    # x=59.5, crude at x=61.5; water pump at x=66.5).
    # - Crude runs along y=0.5 from x=0..57, jumps under the x=59.5 water tap
    #   via pipe-to-ground (58.5 east -> 60.5 west) to x=61.5, reaching the
    #   left exterior edge.
    # - Water taps at (59.5, 0.5..1.5) and (66.5, 0.5..1.5) join a y=2.5 trunk
    #   from x=59..99 to the right exterior edge.
    for px in range(0, 58):
        if lay.is_free(bbox("pipe", px + 0.5, 0.5)):
            lay.add("pipe", px + 0.5, 0.5, _pipe_net=None)
    lay.add("pipe-to-ground", 58.5, 0.5, direction=12, _pipe_net=None)
    lay.add("pipe-to-ground", 60.5, 0.5, direction=4, _pipe_net=None)
    lay.add("pipe", 61.5, 0.5, _pipe_net=None)
    for wx in (59.5, 66.5):
        for py in (0.5, 1.5):
            if lay.is_free(bbox("pipe", wx, py)):
                lay.add("pipe", wx, py, _pipe_net=None)
    for px in range(59, 100):
        if lay.is_free(bbox("pipe", px + 0.5, 2.5)):
            lay.add("pipe", px + 0.5, 2.5, _pipe_net=None)

    specs = []
    def add_specs(recipe, n):
        inputs = _recipe_item_inputs(recipe, 8)
        for _ in range(n):
            specs.append(dict(recipe=recipe, inputs=inputs))

    add_specs("copper-cable", 3)
    add_specs("iron-gear-wheel", 3)
    add_specs("pipe", 2)
    add_specs("electronic-circuit", 4)
    add_specs("advanced-circuit", 6)
    add_specs("engine-unit", 2)
    add_specs("inserter", 1)
    add_specs("transport-belt", 1)
    add_specs("firearm-magazine", 1)
    add_specs("piercing-rounds-magazine", 1)
    add_specs("grenade", 2)
    add_specs("stone-wall", 1)
    add_specs("electric-furnace", 1)
    add_specs("productivity-module", 1)
    add_specs("rail", 1)
    add_specs("iron-stick", 1)
    add_specs("low-density-structure", 1)
    add_specs("flying-robot-frame", 1)
    add_specs("automation-science-pack", 3)
    add_specs("logistic-science-pack", 4)
    add_specs("military-science-pack", 4)
    add_specs("chemical-science-pack", 6)
    add_specs("production-science-pack", 5)
    add_specs("utility-science-pack", 5)

    lab_positions = []
    for _ in range(14):
        x0, y0 = find_free_cell(lay, x_range=range(6, 94), y_range=range(18, 77))
        add_bot_lab(lay, x0, y0, request_counts={p: 3 for p in PACKS})
        lab_positions.append((x0 + 3.5, y0 + 2.5))
    for spec in specs:
        x0, y0 = find_free_cell(lay, x_range=range(6, 94), y_range=range(18, 77))
        add_bot_machine(lay, x0, y0, **spec)
    brick_inputs = _recipe_item_inputs("stone-brick", 8)
    for _ in range(3):
        x0, y0 = find_free_cell(lay, x_range=range(6, 94), y_range=range(18, 77))
        _add_bot_furnace(lay, x0, y0, "stone-brick", brick_inputs)

    # Convenience raw-item buffers nearer the bot consumers (train stock is at
    # the top of the stamp, several bot flights away from the oil cluster).
    buffer_counts = {
        "iron-plate": 4000,
        "copper-plate": 4000,
        "steel-plate": 4000,
        "coal": 2400,
        "stone": 2400,
        "space-science-pack": 80000,
    }

    def neat_free_tile(tx, ty):
        for radius in range(0, 30):
            for dx in range(-radius, radius + 1):
                for dy in range(-radius, radius + 1):
                    if max(abs(dx), abs(dy)) != radius:
                        continue
                    x, y = tx + dx + 0.5, ty + dy + 0.5
                    if 1 <= x < lay.w - 1 and 1 <= y < lay.h - 1 and lay.is_free(bbox("passive-provider-chest", x, y)):
                        return x, y
        raise RuntimeError("no free tile for raw buffer")

    for center in [(74, 90), (50, 50), (28, 58)]:
        for item, count in buffer_counts.items():
            bx, by = neat_free_tile(*center)
            lay.add(
                "passive-provider-chest",
                bx,
                by,
                items=[item_plan(item, count)],
            )

    starter_buffers = {
        "advanced-circuit": 250,
        "electric-furnace": 20,
        "productivity-module": 20,
        "low-density-structure": 80,
        "processing-unit": 80,
        "flying-robot-frame": 30,
        "engine-unit": 80,
        "sulfur": 100,
        "plastic-bar": 100,
        "grenade": 120,
        "stone-wall": 200,
        "piercing-rounds-magazine": 120,
        "inserter": 300,
    }
    for center in [(50, 45), (75, 60), (28, 45)]:
        for item, count in starter_buffers.items():
            bx, by = neat_free_tile(*center)
            lay.add(
                "passive-provider-chest",
                bx,
                by,
                items=[item_plan(item, count)],
            )

    # Speed beacons near the science labs / assemblers.
    beacon_targets = lab_positions[:8]
    _place_beacons_near(lay, beacon_targets, limit=8)

    auto_power(lay)
    return lay


def benchmark_suite():
    """Return the ordered list of 18 benchmark case dictionaries."""
    specs = []

    def add(split, cid, lay, expected_bottleneck, description, warmup=1200, measure=1800, grid=(2, 2), key_metric=None):
        specs.append(
            {
                "id": cid,
                "split": split,
                "width": lay.w,
                "height": lay.h,
                "expected_bottleneck": expected_bottleneck,
                "description": description,
                "bp_string": lay.blueprint_string(cid),
                "config": {
                    "grid": [grid[0], grid[1]],
                    "stamp_width": lay.w,
                    "stamp_height": lay.h,
                    "warmup_ticks": warmup,
                    "measure_ticks": measure,
                },
                "key_metric": key_metric,
            }
        )

    add("calibration", "01_lab_unbeaconed", lab_physics(0), "prod2 lab speed / calibration", "4 labs with 2x Prod 2, science fed directly.", warmup=1200, measure=3600, grid=(1, 1), key_metric="automation-science-pack")
    add("calibration", "02_lab_1beacon", lab_physics(1), "one speed-2 beacon per lab", "Same 4 labs plus 1 2x Speed 2 beacon per lab.", warmup=1200, measure=3600, grid=(1, 1), key_metric="automation-science-pack")
    add("calibration", "03_lab_4beacon", lab_physics(4), "1/sqrt(4) beacon diminishing returns", "Same 4 labs plus 4 beacons per lab.", warmup=1200, measure=3600, grid=(1, 1), key_metric="automation-science-pack")
    add("held_out", "04_lab_8beacon", lab_physics(8), "1/sqrt(8) beacon diminishing returns", "Same 4 labs plus 8 beacons per lab.", warmup=1200, measure=3600, grid=(1, 1), key_metric="automation-science-pack")
    add("calibration", "05_eff2_power_floor", eff2_power_floor(), "20% power floor + 12.5 kW drain", "Eff2 assemblers with Eff2 beacons; active red science production.", warmup=1200, measure=3600, grid=(1, 1), key_metric="automation-science-pack")
    add("calibration", "06_roboport_charging", roboport_charging(), "roboport charging power (2 MW vs 4 MW)", "High-throughput bot cluster over one roboport.", warmup=1800, measure=1800, grid=(1, 1), key_metric="roboport charging")
    add("calibration", "07_bot_red_green_science", bot_red_green_science(), "bot logistics throughput", "Bot-driven red+green science factory with labs; valid 2x2 roboport gap.", warmup=1200, measure=3600, grid=(2, 2), key_metric="logistic-science-pack")
    add("calibration", "08_belt_red_green_science", belt_red_green_science(), "belt throughput / labs", "Express belt + underground red+green science mini-factory with labs.", warmup=1200, measure=3600, grid=(2, 2), key_metric="logistic-science-pack")
    add("held_out", "09_hybrid_blue_science", hybrid_blue_science(), "hybrid belt/bot + oil chemical science", "Hybrid blue science: oil->sulfur/plastic + bots + labs.", warmup=1200, measure=3600, grid=(2, 2), key_metric="chemical-science-pack")
    add("calibration", "10_direct_insertion_circuits", direct_insertion_circuits(), "direct insertion chain", "Direct insertion copper cable -> green circuit -> red circuit.", warmup=1200, measure=3600, grid=(2, 2), key_metric="advanced-circuit")
    add("calibration", "11_balanced_oil_cracking", balanced_oil_cracking(), "balanced heavy/light cracking + lube", "Advanced oil processing with balanced cracking and lubricant.", warmup=1200, measure=1800, grid=(2, 2), key_metric="lubricant")
    full = build_full_7pack()
    add("held_out", "12_full_7pack_150spm_stamp", full, "full 7-pack complex supply chain", "~100x100 full 7-pack science stamp with bots, beacons, oil and train input.", warmup=3600, measure=3600, grid=(2, 2), key_metric="chemical-science-pack")
    add("pathology", "13_oil_heavy_jam", heavy_oil_jam(), "heavy oil output jam stalls refinery", "Advanced oil refinery with heavy output unconnected.", warmup=3600, measure=3600, grid=(2, 2), key_metric="lubricant")
    add("pathology", "14_bot_charging_starvation", bot_charging_starvation(), "single distant roboport charging queue collapse", "Heavy bot demand across a long hop with one roboport.", warmup=1800, measure=1800, grid=(2, 2), key_metric="waiting robots")
    add("pathology", "15_saturated_inserter", saturated_inserter(), "basic inserter throughput cap", "Fast beaconed copper-cable assembler fed/unloaded by basic inserters.", warmup=1200, measure=1800, grid=(2, 2), key_metric="copper-cable")
    add("pathology", "16_unpowered_corner", unpowered_corner(), "half labs outside internal substation reach", "Two labs powered, two 1 tile outside internal substation reach.", warmup=1200, measure=3600, grid=(2, 2), key_metric="automation-science-pack")
    add("pathology", "17_sparse_long_flight", sparse_long_flight(), "long bot flight energy / sparse area", "Sparse 100x100 bot factory with ~70 tile hops.", warmup=1200, measure=3600, grid=(2, 2), key_metric="automation-science-pack")
    add("pathology", "18_train_unload_cap", train_unload_cap(), "one train inserter starves downstream", "Train stop wagon unloaded through a single basic inserter.", warmup=1200, measure=1800, grid=(2, 2), key_metric="iron-gear-wheel")
    return specs


if __name__ == "__main__":
    for spec in benchmark_suite():
        print(spec["id"], spec["width"], "x", spec["height"], spec["expected_bottleneck"])
