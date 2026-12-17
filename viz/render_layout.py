#!/usr/bin/env python3
"""Publication-grade, common-scale Factorio blueprint diagrams and contact sheets.

The renderer uses only the standard library, numpy, and Pillow.  All diagrams
are drawn at an explicit exact ``px_per_tile`` scale so factory footprints can
be compared directly at true physical size.

Public API
----------
render_blueprint(bp_string, out_path, catalog_path='data/catalog.json',
                 px_per_tile=10, width=None, height=None, title='', metrics=None)
    Render one blueprint (encoded blueprint string, decoded blueprint JSON, or
    a blueprint book).  ``width`` and ``height`` optionally override the canvas
    viewport size in tiles.

render_contact_sheet(items, out_path, catalog_path='data/catalog.json',
                     px_per_tile=4, cols=4, title='Benchmark Suite')
    Render many blueprint items at the exact same ``px_per_tile`` scale into
    uniform, captioned cells.  Each item is a dict accepted with keys such as
    ``bp_string`` / ``blueprint_string`` / ``blueprint``, ``title`` / ``name`` /
    ``id``, and an optional ``metrics`` dict.

CLI
---
python3 viz/render_layout.py single INPUT -o out.png [--px-per-tile 10]
python3 viz/render_layout.py sheet MANIFEST.json -o sheet.png [--px-per-tile 4] [--cols 4]
python3 viz/render_layout.py self-test
"""

from __future__ import annotations

import argparse
import base64
import json
import math
import os
import sys
import zlib
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable, Optional

import numpy as np
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CATALOG = "data/catalog.json"

# ---------------------------------------------------------------------------
# Fonts
# ---------------------------------------------------------------------------

_FONT_CANDIDATES_BOLD = [
    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/Library/Fonts/Arial Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
]
_FONT_CANDIDATES_REGULAR = [
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    "/Library/Fonts/Arial.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
]
_FONT_CANDIDATES_MONO = [
    "/System/Library/Fonts/Menlo.ttc",
    "/System/Library/Fonts/Supplemental/Courier New.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
]

_FONT_CACHE: dict[tuple[bool, bool, int], ImageFont.FreeTypeFont | ImageFont.ImageFont] = {}


def _pick_font_path(bold: bool, mono: bool) -> Optional[str]:
    candidates = (
        _FONT_CANDIDATES_MONO
        if mono
        else (_FONT_CANDIDATES_BOLD if bold else _FONT_CANDIDATES_REGULAR)
    )
    for candidate in candidates:
        if os.path.isfile(candidate):
            return candidate
    # A light-weight fallback scan of common system font folders.
    for folder in ("/usr/share/fonts/truetype/dejavu", "/usr/share/fonts/truetype/liberation"):
        if os.path.isdir(folder):
            for entry in sorted(os.listdir(folder)):
                if entry.lower().endswith(bold and "bold.ttf" or ("bold" if bold else ".ttf")):
                    return os.path.join(folder, entry)
    return None


def _font(size: int, bold: bool = False, mono: bool = False):
    size = max(4, int(size))
    key = (bold, mono, size)
    cached = _FONT_CACHE.get(key)
    if cached is not None:
        return cached
    path = _pick_font_path(bold, mono)
    font = None
    if path:
        try:
            # Menlo is a TTC; index 0 is the regular face.
            font = ImageFont.truetype(path, size=size, index=0)
        except Exception:
            font = None
    if font is None:
        try:
            font = ImageFont.load_default(size=size)
        except Exception:
            font = ImageFont.load_default()
    _FONT_CACHE[key] = font
    return font


def _text_len(draw: ImageDraw.ImageDraw, text: str, font) -> float:
    try:
        return float(draw.textlength(text, font=font))
    except Exception:
        bbox = draw.textbbox((0, 0), text, font=font)
        return float(bbox[2] - bbox[0])


def _fit_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    max_width: float,
    start_size: int,
    bold: bool = False,
    min_size: int = 5,
    mono: bool = False,
) -> tuple[str, Any]:
    """Shrink, then ellipsize, text so it fits inside max_width pixels."""
    if not text:
        return "", _font(min_size, bold=bold, mono=mono)
    size = max(min_size, int(start_size))
    while True:
        font = _font(size, bold=bold, mono=mono)
        if _text_len(draw, text, font) <= max_width or size <= min_size:
            break
        size -= 1
    if _text_len(draw, text, font) <= max_width:
        return text, font
    # Ellipsize at the minimum font size.
    trimmed = text
    while len(trimmed) > 1 and _text_len(draw, trimmed + "…", font) > max_width:
        trimmed = trimmed[:-1]
    return trimmed + "…", font


def _draw_text_center(
    draw: ImageDraw.ImageDraw,
    cx: float,
    cy: float,
    text: str,
    font,
    fill,
    stroke_width: int = 0,
    stroke_fill=(0, 0, 0),
):
    draw.text(
        (cx, cy),
        text,
        font=font,
        fill=fill,
        anchor="mm",
        stroke_width=stroke_width,
        stroke_fill=stroke_fill if stroke_width else None,
    )


# ---------------------------------------------------------------------------
# Blueprint decoding / catalog helpers
# ---------------------------------------------------------------------------


def decode_blueprint_string(blueprint: Any) -> dict[str, Any]:
    """Decode Factorio's '0' + base64(zlib(json)) wire format (or pass dict)."""
    if isinstance(blueprint, dict):
        return blueprint
    if not isinstance(blueprint, str):
        raise TypeError("blueprint must be a blueprint string or decoded JSON dict")
    text = blueprint.strip()
    if not text:
        raise ValueError("empty blueprint string")
    # Convenience: accept a path to a JSON or blueprint-string file.
    if len(text) < 2048 and "\n" not in text and os.path.isfile(text):
        text = Path(text).read_text(encoding="utf-8").strip()
    if text.startswith("{"):
        return json.loads(text)
    payload = "".join(text.split())
    if payload[0] == "0":
        payload = payload[1:]
    raw = base64.b64decode(payload)
    try:
        decompressed = zlib.decompress(raw).decode("utf-8")
    except zlib.error:
        decompressed = zlib.decompress(raw, -zlib.MAX_WBITS).decode("utf-8")
    return json.loads(decompressed)


def encode_blueprint_string(blueprint: dict[str, Any]) -> str:
    raw = json.dumps(blueprint, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return "0" + base64.b64encode(zlib.compress(raw, 9)).decode("ascii")


def extract_blueprint(decoded: dict[str, Any]) -> dict[str, Any]:
    """Return the active blueprint from a blueprint, book, or bare JSON dict."""
    if "blueprint" in decoded and isinstance(decoded["blueprint"], dict):
        return decoded["blueprint"]
    if "blueprint_book" in decoded and isinstance(decoded["blueprint_book"], dict):
        book = decoded["blueprint_book"]
        entries = book.get("blueprints", []) or []
        active = int(book.get("active_index", 0) or 0)
        ordered = list(entries)
        if 0 <= active < len(ordered):
            ordered = [ordered[active]] + ordered[:active] + ordered[active + 1 :]
        for entry in ordered:
            if isinstance(entry, dict) and isinstance(entry.get("blueprint"), dict):
                return entry["blueprint"]
        raise ValueError("blueprint book contains no blueprint")
    if "entities" in decoded:
        return decoded
    raise ValueError("decoded object is not a blueprint or blueprint book")


def _load_catalog(catalog_path: str | Path) -> dict[str, dict[str, Any]]:
    candidates = [Path(catalog_path)]
    if not Path(catalog_path).is_absolute():
        candidates.append(REPO_ROOT / catalog_path)
    candidates.append(REPO_ROOT / DEFAULT_CATALOG)
    for candidate in candidates:
        try:
            if candidate.is_file():
                with candidate.open("r", encoding="utf-8") as fh:
                    data = json.load(fh)
                if isinstance(data, dict) and isinstance(data.get("entities"), dict):
                    return data["entities"]
                if isinstance(data, dict):
                    return data
        except Exception:
            continue
    return {}


# ---------------------------------------------------------------------------
# Entity classification / abbreviations / palette
# ---------------------------------------------------------------------------

ABBREV: dict[str, str] = {
    "assembling-machine-3": "AM3",
    "assembling-machine-2": "AM2",
    "assembling-machine-1": "AM1",
    "electric-furnace": "EF",
    "stone-furnace": "SF",
    "steel-furnace": "STF",
    "chemical-plant": "CP",
    "oil-refinery": "REF",
    "lab": "LAB",
    "beacon": "BCN",
    "substation": "SUB",
    "roboport": "RP",
    "transport-belt": "B",
    "fast-transport-belt": "FB",
    "express-transport-belt": "EB",
    "underground-belt": "U",
    "fast-underground-belt": "FU",
    "express-underground-belt": "EU",
    "splitter": "SPL",
    "fast-splitter": "FSPL",
    "express-splitter": "ESPL",
    "pipe": "P",
    "pipe-to-ground": "PUG",
    "pump": "PMP",
    "storage-tank": "TANK",
    "straight-rail": "RAIL",
    "curved-rail-a": "RLA",
    "curved-rail-b": "RLB",
    "half-diagonal-rail": "RHD",
    "train-stop": "STOP",
    "locomotive": "LOCO",
    "cargo-wagon": "CARGO",
    "rail-signal": "SIG",
    "rail-chain-signal": "CSIG",
    "passive-provider-chest": "PP",
    "active-provider-chest": "AP",
    "requester-chest": "RQ",
    "buffer-chest": "BUF",
    "storage-chest": "STO",
    "steel-chest": "ST",
    "iron-chest": "IC",
    "wooden-chest": "WC",
    "arithmetic-combinator": "AC",
    "decider-combinator": "DC",
    "constant-combinator": "CC",
    "selector-combinator": "SC",
    "inserter": "INS",
    "fast-inserter": "FINS",
    "long-handed-inserter": "LINS",
    "bulk-inserter": "BINS",
    "logistic-robot": "BOT",
}

RECIPE_BADGE: dict[str, tuple[int, int, int]] = {
    "automation-science-pack": (255, 77, 77),
    "logistic-science-pack": (61, 220, 132),
    "military-science-pack": (170, 178, 189),
    "chemical-science-pack": (61, 155, 255),
    "production-science-pack": (176, 107, 232),
    "utility-science-pack": (255, 217, 74),
    "space-science-pack": (255, 255, 255),
    "electronic-circuit": (84, 214, 139),
    "advanced-circuit": (255, 122, 122),
    "processing-unit": (122, 167, 255),
    "copper-cable": (224, 138, 74),
    "iron-gear-wheel": (185, 196, 206),
    "plastic-bar": (242, 230, 208),
    "sulfur": (255, 227, 110),
    "solid-fuel": (201, 139, 74),
    "low-density-structure": (200, 176, 138),
    "rocket-control-unit": (230, 122, 209),
    "rocket-fuel": (255, 157, 77),
    "engine-unit": (169, 184, 196),
    "electric-engine-unit": (126, 200, 255),
    "flying-robot-frame": (143, 227, 208),
    "battery": (123, 214, 123),
}

BELT_TIERS: dict[str, tuple[tuple[int, int, int], tuple[int, int, int]]] = {
    # name prefix -> (bright tier color, dark cell fill)
    "express": ((74, 163, 255), (18, 43, 76)),
    "fast": ((239, 83, 80), (60, 25, 25)),
    "": ((242, 201, 76), (52, 44, 17)),
}

INSERTER_COLORS: dict[str, tuple[int, int, int]] = {
    "inserter": (240, 210, 100),
    "fast-inserter": (111, 183, 255),
    "long-handed-inserter": (255, 158, 107),
    "bulk-inserter": (99, 221, 149),
}

CHEST_COLORS: dict[str, tuple[tuple[int, int, int], tuple[int, int, int], tuple[int, int, int]]] = {
    # fill, border, text
    "passive-provider-chest": ((207, 78, 75), (255, 174, 170), (35, 7, 7)),
    "active-provider-chest": ((160, 84, 208), (230, 181, 255), (27, 8, 39)),
    "requester-chest": ((72, 139, 226), (170, 211, 255), (7, 18, 39)),
    "buffer-chest": ((64, 183, 116), (163, 244, 197), (7, 32, 18)),
    "storage-chest": ((215, 185, 76), (255, 232, 150), (37, 29, 4)),
    "steel-chest": ((147, 162, 175), (216, 229, 240), (18, 24, 30)),
    "iron-chest": ((177, 154, 127), (230, 211, 187), (32, 23, 15)),
    "wooden-chest": ((169, 121, 75), (226, 183, 137), (35, 21, 9)),
}

DIRECTION_NAMES = {
    "north": 0,
    "northnortheast": 1,
    "northeast": 2,
    "eastnortheast": 3,
    "east": 4,
    "eastsoutheast": 5,
    "southeast": 6,
    "southsoutheast": 7,
    "south": 8,
    "southsouthwest": 9,
    "southwest": 10,
    "westsouthwest": 11,
    "west": 12,
    "westnorthwest": 13,
    "northwest": 14,
    "northnorthwest": 15,
}


def _dir_vec(direction: int) -> tuple[float, float]:
    angle = (int(direction) % 16) / 16.0 * math.tau
    return math.sin(angle), -math.cos(angle)


def _parse_direction(value: Any) -> int:
    if isinstance(value, str):
        return DIRECTION_NAMES.get(value.lower().replace("_", "").replace("-", ""), 0)
    try:
        return int(value or 0) % 16
    except Exception:
        return 0


def _parse_position(entity: dict[str, Any]) -> tuple[float, float]:
    pos = entity.get("position", {})
    if isinstance(pos, dict):
        return float(pos.get("x", 0.0)), float(pos.get("y", 0.0))
    if isinstance(pos, (list, tuple)) and len(pos) >= 2:
        return float(pos[0]), float(pos[1])
    return 0.0, 0.0


def _parse_recipe(entity: dict[str, Any]) -> Optional[str]:
    for key in ("recipe", "recipe_name"):
        value = entity.get(key)
        if isinstance(value, dict):
            value = value.get("name")
        if isinstance(value, str) and value:
            return value
    return None


def _rotate_xy(x: float, y: float, direction: int) -> tuple[float, float]:
    quadrant = (int(direction) // 4) % 4
    if quadrant == 0:
        return x, y
    if quadrant == 1:  # 90 degrees clockwise (direction 4)
        return -y, x
    if quadrant == 2:
        return -x, -y
    return y, -x


def _entity_kind(name: str, info: dict[str, Any]) -> str:
    etype = str(info.get("entity_type") or "")
    if name == "chemical-plant":
        return "chem"
    if name == "oil-refinery":
        return "refinery"
    if name == "substation" or etype == "electric-pole":
        return "substation"
    if name.startswith("assembling-machine") or etype == "assembling-machine":
        return "assembler"
    if "furnace" in name or etype == "furnace":
        return "furnace"
    if etype == "lab" or name == "lab":
        return "lab"
    if etype == "beacon" or name == "beacon":
        return "beacon"
    if etype == "roboport" or name == "roboport":
        return "roboport"
    if etype == "transport-belt":
        return "belt"
    if etype == "underground-belt":
        return "underground"
    if etype == "splitter":
        return "splitter"
    if etype == "pipe":
        return "pipe"
    if etype == "pipe-to-ground":
        return "pipe-to-ground"
    if etype == "pump":
        return "pump"
    if etype == "inserter":
        return "inserter"
    if etype in ("container", "logistic-container") or name.endswith("-chest"):
        return "chest"
    if etype in ("straight-rail", "curved-rail-a", "curved-rail-b", "half-diagonal-rail") or "rail" in etype:
        if etype in ("rail-signal", "rail-chain-signal"):
            return "rail-signal"
        return "rail"
    if etype == "train-stop":
        return "train-stop"
    if etype in ("locomotive", "cargo-wagon"):
        return "train-car"
    if etype == "rail-signal" or etype == "rail-chain-signal":
        return "rail-signal"
    if etype == "storage-tank":
        return "tank"
    if etype == "logistic-robot":
        return "robot"
    if "combinator" in etype or name.endswith("combinator"):
        return "combinator"
    return "generic"


def _abbrev(name: str, kind: str) -> str:
    if name in ABBREV:
        return ABBREV[name]
    if kind == "assembler":
        return "AM"
    if kind == "chest":
        return name[:2].upper()
    if kind == "generic":
        parts = [p for p in name.replace("_", "-").split("-") if p]
        return "".join(p[:1] for p in parts[:3]).upper() or "?"
    return name[:3].upper()


def _tier_key(name: str) -> str:
    if name.startswith("express-"):
        return "express"
    if name.startswith("fast-"):
        return "fast"
    return ""


def _recipe_color(recipe: Optional[str]) -> Optional[tuple[int, int, int]]:
    if not recipe:
        return None
    key = recipe.lower()
    if key in RECIPE_BADGE:
        return RECIPE_BADGE[key]
    for candidate in ("automation-science-pack", "logistic-science-pack", "military-science-pack",
                      "chemical-science-pack", "production-science-pack", "utility-science-pack"):
        if candidate in key:
            return RECIPE_BADGE[candidate]
    return (255, 179, 71)  # generic intermediate amber


def _lighten(color: tuple[int, int, int], amount: int = 28) -> tuple[int, int, int]:
    return tuple(min(255, c + amount) for c in color)


def _darken(color: tuple[int, int, int], amount: int = 28) -> tuple[int, int, int]:
    return tuple(max(0, c - amount) for c in color)


# ---------------------------------------------------------------------------
# Scene preparation
# ---------------------------------------------------------------------------


@dataclass
class Entity:
    raw: dict[str, Any]
    name: str
    info: dict[str, Any]
    x: float
    y: float
    direction: int
    tw: int
    th: int
    recipe: Optional[str]
    kind: str
    left: float
    top: float
    right: float
    bottom: float
    powered: bool = True


def _entity_bbox(x: float, y: float, tw: int, th: int, direction: int) -> tuple[float, float, float, float]:
    w, h = tw, th
    # Match the benchmark coordinate convention: swap rectangular footprints on
    # 90/270-degree (and diagonal) rotations.
    if w != h and direction in (4, 6, 12, 14):
        w, h = h, w
    return x - w / 2.0, y - h / 2.0, x + w / 2.0, y + h / 2.0


def _prepare_scene(blueprint: dict[str, Any], catalog: dict[str, dict[str, Any]]) -> dict[str, Any]:
    bp = extract_blueprint(blueprint)
    raw_entities = bp.get("entities") or []
    entities: list[Entity] = []
    counts: Counter[str] = Counter()
    stamp_boxes: list[tuple[float, float, float, float]] = []
    content_boxes: list[tuple[float, float, float, float]] = []

    for raw in raw_entities:
        if not isinstance(raw, dict):
            continue
        name = str(raw.get("name") or "unknown")
        info = catalog.get(name) or {}
        x, y = _parse_position(raw)
        direction = _parse_direction(raw.get("direction", 0))
        tw = int(info.get("tile_width", 1) or 1)
        th = int(info.get("tile_height", 1) or 1)
        recipe = _parse_recipe(raw)
        kind = _entity_kind(name, info)
        left, top, right, bottom = _entity_bbox(x, y, tw, th, direction)
        ent = Entity(
            raw=raw,
            name=name,
            info=info,
            x=x,
            y=y,
            direction=direction,
            tw=tw,
            th=th,
            recipe=recipe,
            kind=kind,
            left=left,
            top=top,
            right=right,
            bottom=bottom,
        )
        entities.append(ent)
        counts[name] += 1
        if tw > 0 and th > 0:
            stamp_boxes.append((left, top, right, bottom))
            content_boxes.append((left, top, right, bottom))

    # Zones / overlay extents.
    substation_squares: list[tuple[float, float, float]] = []
    beacon_zones: list[tuple[float, float, float]] = []
    roboport_zones: list[tuple[float, float, float]] = []
    substation_zones: list[tuple[float, float, float]] = []

    for ent in entities:
        if ent.kind == "substation":
            half = float(ent.info.get("supply_area_distance") or 9.0)
            if ent.name == "substation":
                half = 9.0  # explicit 18x18 internal supply zone
            substation_squares.append((ent.x, ent.y, half))
            substation_zones.append((ent.x, ent.y, half))
            content_boxes.append((ent.x - half, ent.y - half, ent.x + half, ent.y + half))
        elif ent.kind == "beacon":
            distance = float(ent.info.get("supply_area_distance") or 3.0)
            half = max(ent.tw, ent.th) / 2.0 + distance
            beacon_zones.append((ent.x, ent.y, half))
            content_boxes.append((ent.x - half, ent.y - half, ent.x + half, ent.y + half))
        elif ent.kind == "roboport":
            half = float(ent.info.get("logistics_radius") or 25.0)
            roboport_zones.append((ent.x, ent.y, half))
            content_boxes.append((ent.x - half, ent.y - half, ent.x + half, ent.y + half))

    # Power coverage: entities requiring electricity are highlighted when their
    # center is outside every substation supply square.
    unpowered: list[Entity] = []
    for ent in entities:
        if ent.kind == "substation" or ent.kind == "robot":
            ent.powered = True
            continue
        is_electric = str(ent.info.get("energy_source_type") or "").lower() == "electric"
        if not is_electric:
            ent.powered = True
            continue
        powered = False
        for sx, sy, half in substation_squares:
            if abs(ent.x - sx) <= half + 1e-9 and abs(ent.y - sy) <= half + 1e-9:
                powered = True
                break
        ent.powered = powered
        if not powered:
            unpowered.append(ent)

    if stamp_boxes:
        stamp_bbox = (
            min(b[0] for b in stamp_boxes),
            min(b[1] for b in stamp_boxes),
            max(b[2] for b in stamp_boxes),
            max(b[3] for b in stamp_boxes),
        )
    else:
        stamp_bbox = (0.0, 0.0, 0.0, 0.0)
    if content_boxes:
        content_bbox = (
            min(b[0] for b in content_boxes),
            min(b[1] for b in content_boxes),
            max(b[2] for b in content_boxes),
            max(b[3] for b in content_boxes),
        )
    else:
        content_bbox = (0.0, 0.0, 8.0, 8.0)

    return {
        "blueprint": bp,
        "label": bp.get("label") or "",
        "entities": entities,
        "counts": counts,
        "total_entities": len(entities),
        "stamp_bbox": stamp_bbox,
        "content_bbox": content_bbox,
        "beacon_zones": beacon_zones,
        "substation_zones": substation_zones,
        "roboport_zones": roboport_zones,
        "substation_squares": substation_squares,
        "unpowered": unpowered,
    }


def _quantize_bounds(
    bbox: tuple[float, float, float, float], pad: float = 2.0
) -> tuple[int, int, int, int]:
    minx, miny, maxx, maxy = bbox
    if maxx <= minx:
        minx, maxx = 0.0, max(1.0, float(maxx))
    if maxy <= miny:
        miny, maxy = 0.0, max(1.0, float(maxy))
    return (
        int(math.floor(minx - pad)),
        int(math.floor(miny - pad)),
        int(math.ceil(maxx + pad)),
        int(math.ceil(maxy + pad)),
    )


def _counts_summary(scene: dict[str, Any], limit: int = 7) -> list[tuple[str, int]]:
    counts: Counter[str] = scene["counts"]
    ordered = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
    return ordered[:limit]


# ---------------------------------------------------------------------------
# Drawing primitives
# ---------------------------------------------------------------------------


def _dashed_line(
    draw: ImageDraw.ImageDraw,
    p1: tuple[float, float],
    p2: tuple[float, float],
    fill,
    width: int,
    dash: float,
    gap: float,
):
    x1, y1 = p1
    x2, y2 = p2
    dx, dy = x2 - x1, y2 - y1
    length = math.hypot(dx, dy)
    if length <= 0:
        return
    ux, uy = dx / length, dy / length
    pos = 0.0
    while pos < length:
        end = min(length, pos + dash)
        draw.line(
            [(x1 + ux * pos, y1 + uy * pos), (x1 + ux * end, y1 + uy * end)],
            fill=fill,
            width=width,
        )
        pos += dash + gap


def _dashed_rect(
    draw: ImageDraw.ImageDraw,
    box: tuple[float, float, float, float],
    fill,
    width: int,
    dash: float,
    gap: float,
):
    l, t, r, b = box
    _dashed_line(draw, (l, t), (r, t), fill, width, dash, gap)
    _dashed_line(draw, (r, t), (r, b), fill, width, dash, gap)
    _dashed_line(draw, (r, b), (l, b), fill, width, dash, gap)
    _dashed_line(draw, (l, b), (l, t), fill, width, dash, gap)


def _draw_label_in_box(
    draw: ImageDraw.ImageDraw,
    box: tuple[int, int, int, int],
    text: str,
    fill,
    ppt: float,
    vertical_fraction: float = 0.5,
    horizontal_fraction: float = 0.5,
    max_size: Optional[int] = None,
):
    l, t, r, b = box
    w, h = max(1, r - l), max(1, b - t)
    if w < 8 or h < 7 or not text:
        return
    size = min(h * 0.48, w * 1.18 / max(1, len(text)))
    if max_size is not None:
        size = min(size, max_size)
    size = max(5, int(round(size)))
    font = _font(size, bold=True)
    # Keep long labels from spilling out.
    while size > 5 and _text_len(draw, text, font) > w * 0.86:
        size -= 1
        font = _font(size, bold=True)
    if _text_len(draw, text, font) > w * 0.96:
        return
    stroke = 1 if size >= 8 and w >= 16 else 0
    cx = l + w * horizontal_fraction
    cy = t + h * vertical_fraction
    _draw_text_center(
        draw,
        cx,
        cy,
        text,
        font,
        fill,
        stroke_width=stroke,
        stroke_fill=(8, 12, 16),
    )


def _draw_arrow(
    draw: ImageDraw.ImageDraw,
    cx: float,
    cy: float,
    along: float,
    perp_half: float,
    vec: tuple[float, float],
    color,
    width: int,
    outline=(8, 13, 18),
):
    vx, vy = vec
    px_, py_ = -vy, vx
    back = 0.56 * along
    front = 0.70 * along
    head_len = min(0.42 * along, max(2.0, perp_half * 0.78))
    head_half = max(1.5, perp_half * 0.34)

    tail = (cx - vx * back, cy - vy * back)
    neck = (cx + vx * (front - head_len), cy + vy * (front - head_len))
    tip = (cx + vx * front, cy + vy * front)
    head = [
        tip,
        (neck[0] + px_ * head_half, neck[1] + py_ * head_half),
        (neck[0] - px_ * head_half, neck[1] - py_ * head_half),
    ]
    # Subtle dark keyline keeps arrows readable on bright fills.
    if width >= 2:
        draw.line([tail, neck], fill=outline, width=width + 1)
    draw.line([tail, neck], fill=color, width=width)
    draw.polygon(head, fill=color, outline=outline)


def _machine_box(
    draw: ImageDraw.ImageDraw,
    box: tuple[int, int, int, int],
    fill,
    border,
    text_fill,
    label: str,
    ppt: float,
    border_boost: int = 0,
):
    l, t, r, b = box
    w, h = max(1, r - l), max(1, b - t)
    inset = max(0, int(round(min(w, h) * 0.055)))
    ibox = (l + inset, t + inset, r - inset, b - inset)
    iw, ih = ibox[2] - ibox[0], ibox[3] - ibox[1]
    radius = max(1, min(iw, ih) // 7)
    bw = max(1, min(4, int(round(min(iw, ih) / 18.0)))) + border_boost
    draw.rounded_rectangle(ibox, radius=radius, fill=fill, outline=border, width=bw)
    # Top-edge highlight gives the tile a crisp, slightly bevelled feel.
    if iw >= 10 and ih >= 10:
        hl_color = _lighten(fill, 45)
        draw.line(
            [(ibox[0] + radius + 1, ibox[1] + 1), (ibox[2] - radius - 1, ibox[1] + 1)],
            fill=hl_color,
            width=1,
        )
    if label:
        _draw_label_in_box(draw, ibox, label, text_fill, ppt, vertical_fraction=0.45)


def _draw_fluid_ports(
    draw: ImageDraw.ImageDraw,
    ent: Entity,
    win_minx: float,
    win_miny: float,
    ppt: float,
):
    boxes = ent.info.get("fluid_boxes") or []
    if not boxes:
        return
    for fbox in boxes:
        if not isinstance(fbox, dict):
            continue
        box_type = fbox.get("production_type")
        for conn in fbox.get("pipe_connections") or []:
            if not isinstance(conn, dict):
                continue
            pos = conn.get("position") or [0, 0]
            if isinstance(pos, dict):
                lx, ly = float(pos.get("x", 0.0)), float(pos.get("y", 0.0))
            else:
                lx, ly = float(pos[0]), float(pos[1])
            ox, oy = _rotate_xy(lx, ly, ent.direction)
            conn_dir = _parse_direction(conn.get("direction", 0))
            conn_dir = (conn_dir + ent.direction) % 16
            flow = conn.get("flow_direction") or box_type or "input"
            color = (255, 159, 74) if str(flow).lower() == "output" else (86, 217, 255)
            wx, wy = ent.x + ox, ent.y + oy
            cx = (wx - win_minx) * ppt
            cy = (wy - win_miny) * ppt
            vec = _dir_vec(conn_dir)
            perp = (-vec[1], vec[0])
            length = max(3.5, ppt * 0.52)
            halfw = max(1.6, ppt * 0.16)
            base = (cx - vec[0] * length * 0.22, cy - vec[1] * length * 0.22)
            tip = (cx + vec[0] * length * 0.62, cy + vec[1] * length * 0.62)
            poly = [
                tip,
                (base[0] + perp[0] * halfw, base[1] + perp[1] * halfw),
                (base[0] - perp[0] * halfw, base[1] - perp[1] * halfw),
            ]
            draw.polygon(poly, fill=color, outline=(6, 12, 18))


# ---------------------------------------------------------------------------
# Entity rendering
# ---------------------------------------------------------------------------

ENTITY_DRAW_PRIORITY = {
    "rail": 0,
    "pipe": 1,
    "pipe-to-ground": 1,
    "pump": 2,
    "belt": 3,
    "underground": 3,
    "splitter": 3,
    "inserter": 4,
    "chest": 5,
    "roboport": 6,
    "substation": 6,
    "beacon": 6,
    "assembler": 6,
    "furnace": 6,
    "chem": 6,
    "refinery": 6,
    "lab": 6,
    "tank": 6,
    "train-stop": 7,
    "train-car": 7,
    "rail-signal": 7,
    "combinator": 5,
    "generic": 6,
    "robot": 8,
}


def _draw_entity(
    draw: ImageDraw.ImageDraw,
    ent: Entity,
    win_minx: float,
    win_miny: float,
    ppt: float,
):
    l = int(round((ent.left - win_minx) * ppt))
    t = int(round((ent.top - win_miny) * ppt))
    r = int(round((ent.right - win_minx) * ppt))
    b = int(round((ent.bottom - win_miny) * ppt))
    box = (l, t, r, b)
    w, h = max(1, r - l), max(1, b - t)
    cx, cy = (l + r) / 2.0, (t + b) / 2.0
    kind = ent.kind
    label = _abbrev(ent.name, kind)
    ew, eh = abs(ent.right - ent.left), abs(ent.bottom - ent.top)
    along = 0.5 * (abs(_dir_vec(ent.direction)[0]) * w + abs(_dir_vec(ent.direction)[1]) * h)
    perp_half = 0.5 * (abs(_dir_vec(ent.direction)[1]) * w + abs(_dir_vec(ent.direction)[0]) * h)

    if kind == "robot" or (w < 1 or h < 1):
        return

    if kind == "assembler":
        _machine_box(draw, box, (46, 111, 159), (143, 208, 255), (240, 249, 255), label, ppt)
        color = _recipe_color(ent.recipe)
        if color is not None:
            radius = max(1.5, min(w, h) * 0.115)
            bx = cx
            by = b - max(radius + 1.5, h * 0.16)
            draw.ellipse(
                [bx - radius - 1, by - radius - 1, bx + radius + 1, by + radius + 1],
                fill=(12, 20, 28, 230),
            )
            draw.ellipse(
                [bx - radius, by - radius, bx + radius, by + radius],
                fill=color,
                outline=(255, 255, 255),
                width=max(1, int(round(radius * 0.25))),
            )
        _draw_fluid_ports(draw, ent, win_minx, win_miny, ppt)
    elif kind == "furnace":
        _machine_box(draw, box, (210, 112, 42), (255, 190, 120), (255, 248, 235), label, ppt)
        color = _recipe_color(ent.recipe)
        if color is not None:
            radius = max(1.5, min(w, h) * 64.0 / 900.0)
            bx, by = cx, b - max(radius + 1.5, h * 0.16)
            draw.ellipse([bx - radius, by - radius, bx + radius, by + radius], fill=color, outline=(255, 255, 255))
    elif kind == "chem":
        _machine_box(draw, box, (22, 143, 136), (111, 240, 229), (235, 255, 252), label, ppt)
        _draw_fluid_ports(draw, ent, win_minx, win_miny, ppt)
    elif kind == "refinery":
        _machine_box(draw, box, (143, 58, 153), (229, 140, 255), (255, 238, 255), label, ppt)
        _draw_fluid_ports(draw, ent, win_minx, win_miny, ppt)
    elif kind == "lab":
        _machine_box(draw, box, (32, 207, 232), (168, 247, 255), (4, 32, 40), label, ppt)
    elif kind == "beacon":
        _machine_box(
            draw, box, (66, 51, 18), (255, 212, 92), (255, 230, 158), label, ppt, border_boost=1
        )
    elif kind == "substation":
        _machine_box(draw, box, (255, 225, 74), (255, 247, 176), (38, 32, 0), label, ppt)
    elif kind == "roboport":
        _machine_box(draw, box, (255, 140, 26), (255, 208, 154), (43, 20, 0), label, ppt)
    elif kind in ("belt", "underground", "splitter"):
        tier = _tier_key(ent.name)
        bright, dark = BELT_TIERS[tier]
        bw = max(1, int(round(min(w, h) / 14.0)))
        radius = max(1, min(w, h) // 5)
        draw.rounded_rectangle(box, radius=radius, fill=dark, outline=bright, width=bw)
        vec = _dir_vec(ent.direction)
        arrow_w = max(1, int(round(min(w, h) * 0.18)))
        if kind == "splitter":
            # Two separate lanes make a splitter read differently from a belt.
            perp = (-vec[1], vec[0])
            offset = perp_half * 0.34
            for sign in (-1.0, 1.0):
                _draw_arrow(
                    draw,
                    cx + perp[0] * offset * sign,
                    cy + perp[1] * offset * sign,
                    along * 1.25,
                    perp_half * 0.55,
                    vec,
                    bright,
                    max(1, arrow_w - 1),
                )
        elif kind == "underground":
            _draw_arrow(draw, cx, cy, along * 1.15, perp_half, vec, bright, arrow_w)
            # Perpendicular mouth bar at the back edge.
            perp = (-vec[1], vec[0])
            tail = (cx - vec[0] * along * 0.58, cy - vec[1] * along * 0.58)
            bar_half = perp_half * 0.48
            draw.line(
                [
                    (tail[0] - perp[0] * bar_half, tail[1] - perp[1] * bar_half),
                    (tail[0] + perp[0] * bar_half, tail[1] + perp[1] * bar_half),
                ],
                fill=(8, 12, 16),
                width=max(2, arrow_w + 1),
            )
            draw.line(
                [
                    (tail[0] - perp[0] * bar_half, tail[1] - perp[1] * bar_half),
                    (tail[0] + perp[0] * bar_half, tail[1] + perp[1] * bar_half),
                ],
                fill=bright,
                width=max(1, arrow_w),
            )
        else:
            _draw_arrow(draw, cx, cy, along * 1.15, perp_half, vec, bright, arrow_w)
    elif kind == "pipe":
        radius = max(1, min(w, h) // 5)
        draw.rounded_rectangle(box, radius=radius, fill=(38, 60, 76), outline=(78, 112, 134), width=1)
        line_w = max(1, int(round(min(w, h) * 0.15)))
        color = (95, 211, 232)
        draw.line([(cx, t + 1), (cx, b - 1)], fill=color, width=line_w)
        draw.line([(l + 1, cy), (r - 1, cy)], fill=color, width=line_w)
        r0 = max(1.5, min(w, h) * 0.17)
        draw.ellipse(
            [cx - r0, cy - r0, cx + r0, cy + r0],
            fill=(30, 47, 60),
            outline=(133, 229, 244),
            width=1,
        )
    elif kind == "pipe-to-ground":
        draw.rounded_rectangle(box, radius=max(1, min(w, h) // 5), fill=(32, 53, 68), outline=(93, 159, 184), width=1)
        vec = _dir_vec(ent.direction)
        _draw_arrow(draw, cx, cy, along * 1.0, perp_half, vec, (112, 224, 242), max(1, round(min(w, h) * 0.14)))
    elif kind == "pump":
        draw.rounded_rectangle(box, radius=max(1, min(w, h) // 5), fill=(53, 86, 106), outline=(127, 227, 255), width=max(1, round(ppt / 14.0)))
        vec = _dir_vec(ent.direction)
        _draw_arrow(draw, cx, cy, along * 1.1, perp_half, vec, (127, 227, 255), max(1, round(min(w, h) * 0.13)))
        _draw_label_in_box(draw, box, label, (238, 251, 255), ppt, vertical_fraction=0.18)
        _draw_fluid_ports(draw, ent, win_minx, win_miny, ppt)
    elif kind == "inserter":
        color = INSERTER_COLORS.get(ent.name, (232, 201, 102))
        vec = _dir_vec(ent.direction)
        long_hand = 1.22 if "long-handed" in ent.name else 1.0
        ar = max(1, int(round(min(w, h) * 0.15)))
        _draw_arrow(draw, cx, cy, along * long_hand, perp_half, vec, color, ar)
        # Small base dot at the pickup end.
        tail = (cx - vec[0] * along * 0.50, cy - vec[1] * along * 0.50)
        rr = max(1.2, min(w, h) * 0.10)
        draw.ellipse([tail[0] - rr, tail[1] - rr, tail[0] + rr, tail[1] + rr], fill=_lighten(color, 35), outline=(8, 12, 16))
    elif kind == "chest":
        fill, border, text_fill = CHEST_COLORS.get(
            ent.name, ((134, 147, 160), (214, 226, 236), (17, 22, 27))
        )
        inset = max(0, int(round(min(w, h) * 0.08)))
        ibox = (l + inset, t + inset, r - inset, b - inset)
        radius = max(1, min(ibox[2] - ibox[0], ibox[3] - ibox[1]) // 6)
        draw.rounded_rectangle(
            ibox,
            radius=radius,
            fill=fill,
            outline=border,
            width=max(1, int(round(min(w, h) / 22.0))),
        )
        # Lid seam.
        if ibox[3] - ibox[1] >= 10:
            seam_y = ibox[1] + (ibox[3] - ibox[1]) * 0.34
            draw.line([(ibox[0] + 1, seam_y), (ibox[2] - 1, seam_y)], fill=_darken(fill, 40), width=1)
        _draw_label_in_box(draw, ibox, label, text_fill, ppt, vertical_fraction=0.62)
    elif kind == "rail":
        etype = str(ent.info.get("entity_type") or "")
        draw.rounded_rectangle(box, radius=max(1, min(w, h) // 10), fill=(18, 28, 37), outline=(42, 61, 76), width=1)
        rail_color = (143, 163, 178)
        tie_color = (69, 88, 103)
        line_w = max(1, int(round(ppt * 0.16)))
        if etype in ("curved-rail-a", "curved-rail-b"):
            start = 180 if etype == "curved-rail-a" else 270
            end = start + 90
            inset1 = max(1, int(min(w, h) * 0.18))
            inset2 = max(2, int(min(w, h) * 0.30))
            draw.arc([l + inset1, t + inset1, r - inset1, b - inset1], start=start, end=end, fill=rail_color, width=line_w)
            draw.arc([l + inset2, t + inset2, r - inset2, b - inset2], start=start, end=end, fill=rail_color, width=line_w)
        else:
            vec = _dir_vec(ent.direction if etype == "straight-rail" else (ent.direction or 0))
            if etype == "half-diagonal-rail":
                vec = _dir_vec((ent.direction + 2) % 16)
            vx, vy = vec
            perp = (-vy, vx)
            along_len = 0.46 * (abs(vx) * w + abs(vy) * h)
            across = 0.20 * (abs(vy) * w + abs(vx) * h)
            p_center = (cx, cy)
            offset = across
            for sign in (-1.0, 1.0):
                a = (p_center[0] - vx * along_len + perp[0] * offset * sign,
                     p_center[1] - vy * along_len + perp[1] * offset * sign)
                c = (p_center[0] + vx * along_len + perp[0] * offset * sign,
                     p_center[1] + vy * along_len + perp[1] * offset * sign)
                draw.line([a, c], fill=rail_color, width=line_w)
            # Ties (sleepers) across the two rails.
            tie_w = max(1, int(round(ppt * 0.10)))
            spacing = max(4.0, ppt * 0.55)
            n_ties = max(2, int((2 * along_len) / spacing))
            for i in range(n_ties + 1):
                frac = -1.0 + 2.0 * (i / max(1, n_ties))
                p = (cx + vx * along_len * frac, cy + vy * along_len * frac)
                hw = across * 1.42
                draw.line(
                    [(p[0] - perp[0] * hw, p[1] - perp[1] * hw), (p[0] + perp[0] * hw, p[1] + perp[1] * hw)],
                    fill=tie_color,
                    width=tie_w,
                )
    elif kind == "train-stop":
        _machine_box(draw, box, (74, 23, 23), (255, 82, 82), (255, 226, 226), label, ppt, border_boost=1)
        rr = max(1.8, min(w, h) * 0.11)
        draw.ellipse(
            [l + rr + 1, t + rr + 1, l + rr * 3 + 1, t + rr * 3 + 1],
            fill=(255, 77, 77),
            outline=(255, 220, 220),
        )
    elif kind == "train-car":
        fill = (65, 92, 128) if "locomotive" in ent.name else (124, 104, 78)
        _machine_box(draw, box, fill, _lighten(fill, 70), (240, 245, 250), label, ppt)
        # Window strip.
        if w >= 14 and h >= 10:
            strip_y = t + h * 0.24
            draw.rectangle(
                [l + w * 0.16, strip_y, r - w * 0.16, strip_y + max(2, h * 0.13)],
                fill=(180, 224, 255) if "locomotive" in ent.name else (213, 196, 168),
            )
    elif kind == "rail-signal":
        draw.rounded_rectangle(box, radius=max(1, min(w, h) // 4), fill=(25, 36, 46), outline=(82, 104, 122), width=1)
        color = (76, 217, 100) if ent.name == "rail-signal" else (74, 163, 255)
        rr = max(1.5, min(w, h) * 0.26)
        draw.ellipse([cx - rr, cy - rr, cx + rr, cy + rr], fill=color, outline=(235, 248, 255))
    elif kind == "tank":
        inset = max(1, int(round(min(w, h) * 0.07)))
        draw.ellipse([l + inset, t + inset, r - inset, b - inset], fill=(61, 86, 104), outline=(155, 183, 201), width=max(1, round(ppt / 10.0)))
        draw.ellipse(
            [l + w * 0.30, t + h * 0.30, r - w * 0.30, b - h * 0.30],
            outline=(111, 143, 166),
            width=1,
        )
        _draw_label_in_box(draw, box, label, (230, 243, 252), ppt)
        _draw_fluid_ports(draw, ent, win_minx, win_miny, ppt)
    elif kind == "combinator":
        fill = (97, 76, 145) if "decider" in ent.name else (61, 111, 129)
        _machine_box(draw, box, fill, _lighten(fill, 80), (240, 246, 255), label, ppt)
    else:
        _machine_box(draw, box, (64, 88, 105), (144, 170, 192), (236, 245, 252), label, ppt)

    if not ent.powered:
        warn_w = max(1, int(round(ppt / 8.0)))
        draw.rounded_rectangle(box, radius=max(1, min(w, h) // 8), fill=(255, 42, 42, 46), outline=(255, 66, 66, 245), width=warn_w)
        rr = max(2.5, min(6.0, ppt * 0.32))
        wx, wy = r - rr * 0.15, t + rr * 0.15
        draw.ellipse(
            [wx - rr, wy - rr, wx + rr, wy + rr],
            fill=(255, 60, 60),
            outline=(255, 235, 235),
            width=max(1, int(round(rr * 0.25))),
        )
        font = _font(max(5, int(round(rr * 1.75))), bold=True)
        _draw_text_center(draw, wx, wy, "!", font, (255, 255, 255))


# ---------------------------------------------------------------------------
# Diagram canvas
# ---------------------------------------------------------------------------


def _render_diagram(
    scene: dict[str, Any],
    px_per_tile: float,
    win_minx: int,
    win_miny: int,
    win_w_tiles: int,
    win_h_tiles: int,
    show_stamp_label: bool = True,
    show_scale_bar: bool = True,
) -> Image.Image:
    ppt = float(px_per_tile)
    width_px = max(1, int(round(win_w_tiles * ppt)))
    height_px = max(1, int(round(win_h_tiles * ppt)))

    # Subtle vertical gradient canvas.
    top = np.array([8, 14, 20], dtype=np.float32)
    bottom = np.array([11, 19, 26], dtype=np.float32)
    t = np.linspace(0.0, 1.0, height_px, dtype=np.float32)[:, None, None]
    arr = (top[None, None, :] * (1.0 - t) + bottom[None, None, :] * t)
    arr = np.repeat(arr, width_px, axis=1)
    img = Image.fromarray(np.clip(arr, 0, 255).astype(np.uint8), "RGB")
    draw = ImageDraw.Draw(img, "RGBA")

    minor_grid = (18, 31, 42, 255)
    major_grid = (30, 53, 70, 255)
    # 1-tile grid and stronger 10-tile grid.
    for tx in range(win_minx, win_minx + win_w_tiles + 1):
        x = (tx - win_minx) * ppt
        color = major_grid if tx % 10 == 0 else minor_grid
        w = 1 if tx % 10 else max(1, int(round(ppt / 10.0)))
        draw.line([(x, 0), (x, height_px)], fill=color, width=w)
    for ty in range(win_miny, win_miny + win_h_tiles + 1):
        y = (ty - win_miny) * ppt
        color = major_grid if ty % 10 == 0 else minor_grid
        w = 1 if ty % 10 else max(1, int(round(ppt / 10.0)))
        draw.line([(0, y), (width_px, y)], fill=color, width=w)

    def world_rect(cx: float, cy: float, half: float) -> tuple[float, float, float, float]:
        return (
            (cx - half - win_minx) * ppt,
            (cy - half - win_miny) * ppt,
            (cx + half - win_minx) * ppt,
            (cy + half - win_miny) * ppt,
        )

    # ------------------------------------------------------------------
    # Overlay zones: roboport logistics, beacon influence, substation supply
    # ------------------------------------------------------------------
    for cx, cy, half in scene["roboport_zones"]:
        box = world_rect(cx, cy, half)
        draw.rectangle(box, fill=(255, 140, 26, 15))
    for cx, cy, half in scene["beacon_zones"]:
        box = world_rect(cx, cy, half)
        draw.rectangle(box, fill=(255, 200, 66, 17))
    for cx, cy, half in scene["substation_zones"]:
        box = world_rect(cx, cy, half)
        draw.rectangle(box, fill=(255, 229, 80, 8))

    # Substation dashed 18x18 supply outlines.
    zone_dash = max(3.0, ppt * 0.65)
    zone_gap = max(2.0, ppt * 0.42)
    sub_width = 2 if ppt >= 8 else 1
    for cx, cy, half in scene["substation_zones"]:
        box = world_rect(cx, cy, half)
        _dashed_rect(draw, box, (255, 225, 74, 230), sub_width, zone_dash, zone_gap)
    # Roboport dashed 50x50 logistics outlines.
    for cx, cy, half in scene["roboport_zones"]:
        box = world_rect(cx, cy, half)
        _dashed_rect(draw, box, (255, 140, 26, 205), sub_width, zone_dash, zone_gap)
    # Beacon influence dotted edges (very subtle).
    for cx, cy, half in scene["beacon_zones"]:
        box = world_rect(cx, cy, half)
        _dashed_rect(draw, box, (255, 210, 90, 78), 1, max(2.0, ppt * 0.25), max(3.0, ppt * 0.45))

    # ------------------------------------------------------------------
    # Entities, sorted roughly from ground infrastructure to machines.
    # ------------------------------------------------------------------
    ordered = sorted(
        scene["entities"],
        key=lambda e: (ENTITY_DRAW_PRIORITY.get(e.kind, 5), -e.tw * e.th, e.name),
    )
    for ent in ordered:
        _draw_entity(draw, ent, win_minx, win_miny, ppt)

    # ------------------------------------------------------------------
    # Stamp bounding box frame.
    # ------------------------------------------------------------------
    sx1, sy1, sx2, sy2 = scene["stamp_bbox"]
    if sx2 > sx1 and sy2 > sy1:
        sbox = (
            (sx1 - win_minx) * ppt,
            (sy1 - win_miny) * ppt,
            (sx2 - win_minx) * ppt,
            (sy2 - win_miny) * ppt,
        )
        frame_w = 2 if ppt >= 8 else 1
        draw.rectangle(sbox, outline=(104, 210, 242, 235), width=frame_w)
        bracket = max(6.0, ppt * 1.05)
        bw = frame_w + 1
        bright = (166, 235, 255, 255)
        l, t, r, b = sbox
        for x, y, dx, dy in (
            (l, t, 1, 1),
            (r, t, -1, 1),
            (l, b, 1, -1),
            (r, b, -1, -1),
        ):
            draw.line([(x, y), (x + dx * bracket, y)], fill=bright, width=bw)
            draw.line([(x, y), (x, y + dy * bracket)], fill=bright, width=bw)
        if show_stamp_label and ppt >= 5:
            size = max(5, int(round(ppt * 0.72)))
            label = f"STAMP {int(round(sx2 - sx1))}×{int(round(sy2 - sy1))}"
            font, font_obj = label, _font(size, bold=True)
            tw = _text_len(draw, font, font_obj)
            if tw + 10 <= width_px:
                tx = max(2, int(round(l)))
                ty = int(round(t)) - size - 4
                if ty < 2:
                    ty = 2
                    tx = max(2, min(width_px - int(tw) - 6, int(round(l)) + 3))
                draw.rectangle([tx - 2, ty - 1, tx + tw + 4, ty + size + 2], fill=(7, 13, 19, 190))
                draw.text((tx, ty), label, font=font_obj, fill=(151, 228, 250))

    # ------------------------------------------------------------------
    # Scale bar (inside canvas, bottom-left).
    # ------------------------------------------------------------------
    if show_scale_bar and ppt >= 4:
        max_tiles = max(1, int((width_px - 90) // max(ppt, 1e-6)))
        bar_tiles = 10 if max_tiles >= 10 else (5 if max_tiles >= 5 else max_tiles)
        bar_px = bar_tiles * ppt
        label = f"{bar_tiles} tiles = {int(round(bar_px))} px"
        size = max(5, int(round(ppt * 0.68)))
        font = _font(size, bold=False)
        tw = _text_len(draw, label, font)
        pad = 4
        bx = 6
        by = height_px - size - 12
        draw.rounded_rectangle(
            [bx, by, bx + max(bar_px, tw) + pad * 2 + 4, by + size + 10],
            radius=3,
            fill=(7, 13, 19, 195),
            outline=(39, 65, 84, 235),
        )
        line_y = by + size + 4
        mid_x = bx + pad + bar_px / 2
        draw.line([(bx + pad, line_y), (bx + pad + bar_px, line_y)], fill=(163, 224, 246, 255), width=max(1, int(round(ppt / 10.0))))
        tick = 3
        for x in (bx + pad, bx + pad + bar_px):
            draw.line([(x, line_y - tick), (x, line_y + tick)], fill=(210, 243, 255), width=1)
        draw.line([(mid_x, line_y - 2), (mid_x, line_y + 2)], fill=(120, 190, 215), width=1)
        draw.text((bx + pad, by + 1), label, font=font, fill=(182, 220, 236))

    draw.rectangle([0, 0, width_px - 1, height_px - 1], outline=(47, 75, 96, 255), width=1)
    return img


# ---------------------------------------------------------------------------
# Legend helpers
# ---------------------------------------------------------------------------


def _legend_swatch_icon(
    draw: ImageDraw.ImageDraw,
    x: float,
    y: float,
    w: float,
    h: float,
    kind: str,
    fill,
    border=None,
):
    if kind == "rounded":
        draw.rounded_rectangle([x, y, x + w, y + h], radius=max(1, h * 0.25), fill=fill, outline=border or _lighten(fill, 50))
    elif kind == "dashed":
        draw.rectangle([x, y, x + w, y + h], fill=(fill[0], fill[1], fill[2], 18) if len(fill) == 3 else fill)
        _dashed_rect(draw, (x, y, x + w, y + h), border or fill, 1, 3, 2)
    elif kind == "tint":
        draw.rectangle([x, y, x + w, y + h], fill=(fill[0], fill[1], fill[2], 28))
        _dashed_rect(draw, (x, y, x + w, y + h), (fill[0], fill[1], fill[2], 150), 1, 2, 2)
    elif kind == "belt":
        draw.rounded_rectangle([x, y, x + w, y + h], radius=2, fill=fill, outline=border or _lighten(fill, 45))
        _draw_arrow(draw, x + w / 2, y + h / 2, h * 0.85, h / 2, (1.0, 0.0), (255, 255, 255, 230), 1, outline=border or fill)
    elif kind == "dot":
        r = min(w, h) / 2
        draw.ellipse([x + w / 2 - r, y + h / 2 - r, x + w / 2 + r, y + h / 2 + r], fill=fill, outline=border or _lighten(fill, 60))
    elif kind == "line":
        draw.line([(x, y + h / 2), (x + w, y + h / 2)], fill=fill, width=max(1, int(h * 0.25)))
    else:
        draw.rectangle([x, y, x + w, y + h], fill=fill, outline=border or _lighten(fill, 50))


LEGEND_SECTIONS: list[tuple[str, list[tuple[str, str, tuple[int, int, int], Any, str]]]] = [
    (
        "MACHINES",
        [
            ("AM3", "Assembler (+ recipe/pack dot)", (46, 111, 159), "rounded", "assembler"),
            ("EF", "Electric furnace", (210, 112, 42), "rounded", ""),
            ("CP", "Chemical plant (+ fluid ticks)", (22, 143, 136), "rounded", ""),
            ("REF", "Oil refinery (+ fluid ticks)", (143, 58, 153), "rounded", ""),
            ("LAB", "Lab (research)", (32, 207, 232), "rounded", ""),
            ("BCN", "Beacon + 9×9 gold influence", (66, 51, 18), "tint", ""),
        ],
    ),
    (
        "POWER & LOGISTICS",
        [
            ("SUB", "Substation + 18×18 dashed zone", (255, 225, 74), "dashed", ""),
            ("RP", "Roboport + 50×50 logistic zone", (255, 140, 26), "dashed", ""),
            ("!", "Unpowered warning highlight", (255, 60, 60), "rounded", ""),
        ],
    ),
    (
        "TRANSPORT & FLUIDS",
        [
            ("BELT", "Belts: yellow / red / blue tiers", (242, 201, 76), "belt", ""),
            ("UG/SPL", "Underground belt / splitter", (239, 83, 80), "belt", ""),
            ("PIPE", "Pipe, underground pipe, pump", (95, 211, 232), "line", ""),
            ("INS", "Inserter directional tick", (240, 210, 100), "line", ""),
            ("CHEST", "Chests: logistic / storage / steel", (207, 78, 75), "rounded", ""),
            ("RAIL", "Rails & red train-stop marker", (143, 163, 178), "line", ""),
        ],
    ),
    (
        "RECIPE BADGES",
        [
            ("SCI", "Science: R / G / M / B / P / U", (255, 77, 77), "dot", ""),
            ("INT", "Intermediates / other recipes", (255, 179, 71), "dot", ""),
        ],
    ),
]


def _draw_legend_sidebar(
    draw: ImageDraw.ImageDraw,
    x: int,
    y: int,
    w: int,
    h: int,
    scene: dict[str, Any],
    ppt: float,
):
    draw.rounded_rectangle([x, y, x + w, y + h], radius=8, fill=(12, 23, 33, 255), outline=(35, 59, 77, 255), width=1)
    inner_x = x + 14
    cursor = y + 12
    small = _font(8, bold=True)
    draw.text((inner_x, cursor), "LEGEND", font=small, fill=(103, 155, 184))
    cursor += 16

    # Swatch/text rows for the main sections.
    for section, entries in LEGEND_SECTIONS:
        if cursor + 16 > y + h - 26:
            break
        draw.line([(inner_x, cursor), (x + w - 14, cursor)], fill=(28, 49, 65), width=1)
        cursor += 5
        draw.text((inner_x, cursor), section, font=_font(8, bold=True), fill=(92, 138, 164))
        cursor += 14
        for _tag, description, color, swatch_kind, role in entries:
            if cursor + 17 > y + h - 10:
                break
            sw_x, sw_y, sw_w, sw_h = inner_x, cursor + 1, 22, 12
            if swatch_kind == "tint":
                _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "machine", (66, 51, 18), (255, 212, 92))
                _legend_swatch_icon(draw, sw_x - 2, sw_y - 2, sw_w + 4, sw_h + 4, "dashed", (255, 200, 66, 80), (255, 210, 90))
            elif swatch_kind == "dashed":
                _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "dashed", color)
                if color == (255, 225, 74):
                    draw.rectangle([sw_x + 7, sw_y + 3, sw_x + 15, sw_y + 9], fill=color, outline=(255, 247, 176))
                else:
                    draw.rectangle([sw_x + 6, sw_y + 2, sw_x + 16, sw_y + 10], fill=color, outline=(255, 208, 154))
            elif swatch_kind == "belt":
                _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "belt", (52, 44, 17), color)
            elif swatch_kind == "line":
                if color == (95, 211, 232):
                    _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "rounded", (32, 53, 68), (93, 159, 184))
                    draw.line([(sw_x + 2, sw_y + sw_h / 2), (sw_x + sw_w - 2, sw_y + sw_h / 2)], fill=color, width=2)
                elif color == (143, 163, 178):
                    draw.rectangle([sw_x, sw_y, sw_x + sw_w, sw_y + sw_h], fill=(18, 28, 37), outline=(42, 61, 76))
                    draw.line([(sw_x + 2, sw_y + 5), (sw_x + sw_w - 2, sw_y + 5)], fill=color, width=2)
                    draw.line([(sw_x + 2, sw_y + 8), (sw_x + sw_w - 2, sw_y + 8)], fill=color, width=1)
                else:
                    _draw_arrow(draw, sw_x + sw_w / 2, sw_y + sw_h / 2, sw_h * 0.95, sw_h * 0.55, (1, 0), color, 2)
            elif swatch_kind == "rounded":
                _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "rounded", color)
                if role == "assembler":
                    draw.ellipse([sw_x + 15, sw_y + 5, sw_x + 20, sw_y + 10], fill=(255, 77, 77), outline=(255, 255, 255))
                if color == (255, 60, 60):
                    _draw_text_center(draw, sw_x + sw_w / 2, sw_y + sw_h / 2, "!", _font(8, bold=True), (255, 255, 255))
            elif swatch_kind == "dot":
                if role:
                    _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "dot", color)
                else:
                    colors = [
                        (255, 77, 77), (61, 220, 132), (170, 178, 189),
                        (61, 155, 255), (176, 107, 232), (255, 217, 74),
                    ]
                    for idx, c in enumerate(colors):
                        px = sw_x + 1 + idx * 3.3
                        draw.ellipse([px, sw_y + 3, px + 4, sw_y + 7], fill=c, outline=(15, 24, 34))
                if color == (255, 179, 71):
                    _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "dot", color)
            else:
                _legend_swatch_icon(draw, sw_x, sw_y, sw_w, sw_h, "rounded", color)
            text_x = inner_x + 29
            text, font = _fit_text(draw, description, w - (text_x - x) - 10, 9, bold=False, min_size=6)
            draw.text((text_x, cursor + 1), text, font=font, fill=(198, 222, 236))
            cursor += 17

    # Stats block, anchored near the bottom if there is room.
    stats_h = 114
    stats_top = max(cursor + 8, y + h - stats_h - 12)
    if stats_top + stats_h <= y + h + 2:
        draw.line([(inner_x, stats_top), (x + w - 14, stats_top)], fill=(28, 49, 65), width=1)
        cursor = stats_top + 7
        draw.text((inner_x, cursor), "STAIR / STAMP", font=_font(8, bold=True), fill=(92, 138, 164))
        cursor += 13
        sx1, sy1, sx2, sy2 = scene["stamp_bbox"]
        lines = [
            f"Stamp: {int(round(sx2 - sx1))}×{int(round(sy2 - sy1))} tiles",
            f"Entities: {scene['total_entities']}  ({len(scene['counts'])} types)",
            f"Scale: {ppt:g} px/tile  •  10-tile grid",
        ]
        unpowered_count = len(scene["unpowered"])
        power_ok = unpowered_count == 0
        for idx, line in enumerate(lines):
            font = _font(9, bold=(idx == 0))
            draw.text((inner_x, cursor), line, font=font, fill=(214, 232, 243))
            cursor += 14
        p_color = (111, 231, 148) if power_ok else (255, 105, 105)
        draw.text((inner_x, cursor), "Power: OK" if power_ok else f"Power: {unpowered_count} unpowered!", font=_font(9, bold=True), fill=p_color)
        cursor += 14
        counts = _counts_summary(scene, 4)
        if counts:
            count_text = "  ".join(f"{_abbrev(n, _entity_kind(n, scene.get('_catalog', {}).get(n, {})))}×{c}" for n, c in counts)
            # Build compact counts using the catalog attached transiently.
            # (If absent, fall back to abbreviated names.)
            _, font = _fit_text(draw, count_text, w - 28, 8, bold=False, min_size=6)
            draw.text((inner_x, cursor), count_text, font=font, fill=(150, 184, 203))


def _compact_legend_entries() -> list[tuple[str, str, Any]]:
    return [
        ("AM3 Assembler", "rounded", (46, 111, 159)),
        ("EF Furnace", "rounded", (210, 112, 42)),
        ("CP Chem plant", "rounded", (22, 143, 136)),
        ("REF Refinery", "rounded", (143, 58, 153)),
        ("LAB Lab", "rounded", (32, 207, 232)),
        ("BCN Beacon 9×9", "tint", (66, 51, 18)),
        ("SUB Substation 18×18", "dashed", (255, 225, 74)),
        ("RP Roboport 50×50", "dashed", (255, 140, 26)),
        ("Belts + UG/SPL", "belt", (242, 201, 76)),
        ("Pipe / pump", "line", (95, 211, 232)),
        ("Inserter tick", "line", (240, 210, 100)),
        ("Chests", "rounded", (207, 78, 75)),
        ("Rail / stop", "line", (143, 163, 178)),
        ("Unpowered warning", "rounded", (255, 60, 60)),
    ]


def _layout_compact_legend(
    draw: ImageDraw.ImageDraw,
    entries: list[tuple[str, str, Any]],
    max_width: float,
    font_size: int = 9,
) -> tuple[list[list[tuple[str, str, Any, float, float]]], float]:
    font = _font(font_size, bold=False)
    swatch_w, swatch_h, gap = 16.0, 10.0, 14.0
    rows: list[list[tuple[str, str, Any, float, float]]] = []
    row: list[tuple[str, str, Any, float, float]] = []
    cursor = 0.0
    for entry in entries:
        text_w = _text_len(draw, entry[0], font)
        item_w = swatch_w + 4 + text_w
        if row and cursor + item_w > max_width:
            rows.append(row)
            row = []
            cursor = 0.0
        row.append((entry[0], entry[1], entry[2], cursor, item_w))
        cursor += item_w + gap
    if row:
        rows.append(row)
    return rows, len(rows) * (swatch_h + 5.0)


def _draw_compact_legend_rows(
    draw: ImageDraw.ImageDraw,
    x: float,
    y: float,
    rows: list[list[tuple[str, str, Any, float, float]]],
    font_size: int = 9,
    text_color=(198, 222, 236),
):
    font = _font(font_size, bold=False)
    row_step = 15
    for row_idx, row in enumerate(rows):
        ry = y + row_idx * row_step
        for text, kind, color, offset, _item_w in row:
            sx = x + offset
            sy = ry - 1
            if kind == "rounded":
                _legend_swatch_icon(draw, sx, sy, 14, 9, "rounded", color)
            elif kind == "tint":
                _legend_swatch_icon(draw, sx, sy, 14, 9, "rounded", color, (255, 212, 92))
                _dashed_rect(draw, (sx - 1, sy - 1, sx + 15, sy + 10), (255, 210, 90, 130), 1, 2, 2)
            elif kind == "dashed":
                draw.rectangle([sx, sy, sx + 14, sy + 9], fill=(color[0], color[1], color[2], 20) if len(color) == 3 else color)
                _dashed_rect(draw, (sx, sy, sx + 14, sy + 9), color, 1, 3, 2)
            elif kind == "belt":
                _legend_swatch_icon(draw, sx, sy, 14, 9, "belt", (52, 44, 17), color)
            elif kind == "line":
                if color == (95, 211, 232):
                    draw.rectangle([sx, sy, sx + 14, sy + 9], fill=(32, 53, 68), outline=(93, 159, 184))
                    draw.line([(sx + 2, sy + 5), (sx + 12, sy + 5)], fill=color, width=2)
                elif color == (143, 163, 178):
                    draw.rectangle([sx, sy, sx + 14, sy + 9], fill=(18, 28, 37), outline=(42, 61, 76))
                    draw.line([(sx + 2, sy + 4), (sx + 12, sy + 4)], fill=color, width=1)
                    draw.line([(sx + 2, sy + 7), (sx + 12, sy + 7)], fill=color, width=1)
                else:
                    _draw_arrow(draw, sx + 7, sy + 4.5, 8, 4.5, (1, 0), color, 1)
            elif kind == "dot":
                draw.ellipse([sx + 3, sy + 1, sx + 11, sy + 9], fill=color, outline=(255, 255, 255))
            if color == (255, 60, 60):
                _draw_text_center(draw, sx + 7, sy + 4.5, "!", _font(7, bold=True), (255, 255, 255))
            draw.text((sx + 18, ry), text, font=font, fill=text_color)


# ---------------------------------------------------------------------------
# Metrics helpers
# ---------------------------------------------------------------------------


def _format_metric(value: Any) -> str:
    if value is None:
        return "—"
    if isinstance(value, bool):
        return str(value)
    if isinstance(value, (int, float)):
        number = float(value)
        if number == 0:
            return "0"
        if abs(number) >= 1000:
            return f"{number:,.0f}"
        if abs(number) >= 100:
            return f"{number:,.1f}".rstrip("0").rstrip(".")
        if abs(number) >= 10:
            return f"{number:.1f}".rstrip("0").rstrip(".")
        return f"{number:.2f}".rstrip("0").rstrip(".")
    return str(value)


def _metric_items_from(scene: dict[str, Any], metrics: Optional[dict[str, Any]], ppt: float) -> tuple[list[tuple[str, str, tuple[int, int, int]]], Optional[str]]:
    sx1, sy1, sx2, sy2 = scene["stamp_bbox"]
    m = metrics or {}
    items: list[tuple[str, str, tuple[int, int, int]]] = [
        ("FOOTPRINT", f"{int(round(sx2 - sx1))}×{int(round(sy2 - sy1))} tiles", (104, 210, 242)),
        ("ENTITIES", f"{scene['total_entities']}", (104, 210, 242)),
        ("SCALE", f"{ppt:g} px/tile", (104, 210, 242)),
    ]
    if m.get("predicted_spm") is not None:
        items.append(("PRED SPM", _format_metric(m.get("predicted_spm")), (137, 207, 255)))
    if m.get("measured_spm") is not None:
        items.append(("MEAS SPM", _format_metric(m.get("measured_spm")), (111, 231, 148)))
    if m.get("predicted_mw") is not None:
        items.append(("PRED MW", _format_metric(m.get("predicted_mw")), (137, 207, 255)))
    if m.get("measured_mw") is not None:
        items.append(("MEAS MW", _format_metric(m.get("measured_mw")), (255, 196, 104)))
    if m.get("ups_ms") is not None:
        items.append(("UPS ms/tick", _format_metric(m.get("ups_ms")), (196, 164, 255)))
    if m.get("bottleneck") not in (None, ""):
        items.append(("BOTTLENECK", str(m.get("bottleneck")), (255, 120, 120)))
    if len(scene["unpowered"]) > 0:
        items.append(("UNPOWERED", str(len(scene["unpowered"])), (255, 105, 105)))
    notes = m.get("notes")
    return items, str(notes) if notes not in (None, "") else None


def _plan_metric_rows(
    draw: ImageDraw.ImageDraw,
    items: list[tuple[str, str, tuple[int, int, int]]],
    max_width: float,
    min_card_w: float = 116.0,
    gap: float = 8.0,
):
    if not items:
        return [], 0.0
    cols = max(1, int((max_width + gap) // (min_card_w + gap)))
    cols = min(cols, len(items))
    rows: list[list[tuple[str, str, tuple[int, int, int]]]] = []
    for i in range(0, len(items), cols):
        rows.append(items[i : i + cols])
    card_h = 46.0
    return rows, len(rows) * card_h + max(0, len(rows) - 1) * gap


def _draw_metric_rows(
    draw: ImageDraw.ImageDraw,
    x: float,
    y: float,
    width: float,
    rows,
    card_h: float = 46.0,
    gap_x: float = 8.0,
    gap_y: float = 8.0,
):
    for row_idx, row in enumerate(rows):
        ry = y + row_idx * (card_h + gap_y)
        if not row:
            continue
        n = len(row)
        card_w = (width - gap_x * (n - 1)) / n
        for col_idx, (label, value, accent) in enumerate(row):
            cx = x + col_idx * (card_w + gap_x)
            draw.rounded_rectangle(
                [cx, ry, cx + card_w, ry + card_h],
                radius=6,
                fill=(12, 23, 33, 255),
                outline=(31, 53, 70, 255),
                width=1,
            )
            draw.rectangle([cx, ry + 7, cx + 2, ry + card_h - 7], fill=accent + (255,))
            label_font = _font(7, bold=True)
            draw.text((cx + 9, ry + 6), label.upper(), font=label_font, fill=(106, 148, 173))
            is_number = value.replace(".", "", 1).replace(",", "").replace("-", "", 1).isdigit()
            base_size = 14 if is_number else 10
            value_text, font = _fit_text(draw, value, card_w - 16, base_size, bold=True, min_size=7)
            draw.text((cx + 9, ry + 19), value_text, font=font, fill=(229, 243, 252))


# ---------------------------------------------------------------------------
# Public renderers
# ---------------------------------------------------------------------------


def gather_metrics(metrics: Optional[dict[str, Any]]) -> dict[str, Any]:
    """Normalize a metrics dict (kept public for callers/CLI convenience)."""
    if not metrics:
        return {}
    return dict(metrics)


def render_blueprint(
    bp_string: Any,
    out_path: str | os.PathLike[str],
    catalog_path: str = DEFAULT_CATALOG,
    px_per_tile: float = 10,
    width: Optional[int] = None,
    height: Optional[int] = None,
    title: str = "",
    metrics: Optional[dict[str, Any]] = None,
) -> Image.Image:
    """Render a single blueprint diagram at exact ``px_per_tile`` scale."""
    decoded = decode_blueprint_string(bp_string)
    catalog = _load_catalog(catalog_path)
    scene = _prepare_scene(decoded, catalog)
    scene["_catalog"] = catalog
    metrics = gather_metrics(metrics)

    bounds = _quantize_bounds(scene["content_bbox"], pad=2.0)
    minx, miny, maxx, maxy = bounds
    if width is not None or height is not None:
        target_w = int(width) if width is not None else (maxx - minx)
        target_h = int(height) if height is not None else (maxy - miny)
        target_w = max(1, target_w)
        target_h = max(1, target_h)
        cx = (minx + maxx) / 2.0
        cy = (miny + maxy) / 2.0
        new_minx = int(round(cx - target_w / 2.0))
        new_miny = int(round(cy - target_h / 2.0))
        minx, miny, maxx, maxy = new_minx, new_miny, new_minx + target_w, new_miny + target_h

    win_w = maxx - minx
    win_h = maxy - miny
    diagram = _render_diagram(scene, px_per_tile, minx, miny, win_w, win_h, show_stamp_label=True, show_scale_bar=True)
    diagram_w, diagram_h = diagram.size

    # Overall page geometry.
    margin = 18
    gap = 16
    sidebar_w = 296
    header_h = 78
    body_h = max(diagram_h, 512)
    card_items, notes = _metric_items_from(scene, metrics, float(px_per_tile))
    temp_img = Image.new("RGB", (1, 1))
    temp_draw = ImageDraw.Draw(temp_img)
    page_w = margin * 2 + diagram_w + gap + sidebar_w
    metric_rows, metrics_cards_h = _plan_metric_rows(temp_draw, card_items, page_w - margin * 2 - 24)
    metrics_h = metrics_cards_h + 26 + (20 if notes else 0)
    page_h = int(round(margin + header_h + body_h + gap + metrics_h + margin))

    page = Image.new("RGB", (page_w, page_h), (7, 13, 19))
    draw = ImageDraw.Draw(page, "RGBA")

    # Header.
    draw.rectangle([0, 0, page_w, header_h - 1], fill=(9, 17, 25, 255))
    draw.line([(0, header_h - 1), (page_w, header_h - 1)], fill=(30, 52, 69, 255), width=1)
    draw.rectangle([margin, 22, margin + 4, 54], fill=(104, 210, 242, 255))
    title_text = title or (metrics.get("label") if metrics else "") or scene.get("label") or "Factorio Blueprint"
    title_text, title_font = _fit_text(draw, title_text, page_w - margin * 2 - 220, 22, bold=True, min_size=11)
    draw.text((margin + 14, 19), title_text, font=title_font, fill=(232, 245, 253))
    subtitle = (
        f"Factorio 2.0/2.1 blueprint  •  common scale {float(px_per_tile):g} px/tile  •  1-tile + 10-tile grid  •  "
        f"stamp {int(round(scene['stamp_bbox'][2] - scene['stamp_bbox'][0]))}×{int(round(scene['stamp_bbox'][3] - scene['stamp_bbox'][1]))} tiles"
    )
    subtitle, sub_font = _fit_text(draw, subtitle, page_w - margin * 2, 10, bold=False, min_size=7)
    draw.text((margin + 14, 48), subtitle, font=sub_font, fill=(145, 181, 202))
    badge = f"{float(px_per_tile):g} px/tile"
    badge_font = _font(10, bold=True)
    badge_w = _text_len(draw, badge, badge_font) + 18
    bx = page_w - margin - badge_w
    draw.rounded_rectangle([bx, 22, bx + badge_w, 46], radius=5, fill=(17, 43, 59), outline=(61, 118, 148))
    _draw_text_center(draw, bx + badge_w / 2, 34, badge, badge_font, (164, 226, 248))

    # Diagram, vertically centered in the body area if the sidebar is taller.
    diag_x = margin
    diag_y = margin + header_h + max(0, (body_h - diagram_h) // 2)
    page.paste(diagram, (diag_x, diag_y))
    draw.rectangle([diag_x - 1, diag_y - 1, diag_x + diagram_w, diag_y + diagram_h], outline=(35, 59, 77, 255), width=1)

    # Sidebar.
    sidebar_x = margin + diagram_w + gap
    _draw_legend_sidebar(draw, sidebar_x, margin + header_h, sidebar_w, body_h, scene, float(px_per_tile))

    # Metrics bar below diagram + sidebar.
    metrics_y = margin + header_h + body_h + gap
    draw.rounded_rectangle(
        [margin, metrics_y, page_w - margin, metrics_y + metrics_h],
        radius=8,
        fill=(10, 20, 29, 255),
        outline=(31, 53, 70, 255),
        width=1,
    )
    _draw_metric_rows(draw, margin + 12, metrics_y + 12, page_w - margin * 2 - 24, metric_rows)
    if notes:
        note_y = metrics_y + 12 + metrics_cards_h + 8
        note_text, note_font = _fit_text(draw, f"Notes: {notes}", page_w - margin * 2 - 24, 9, bold=False, min_size=7)
        draw.text((margin + 12, note_y), note_text, font=note_font, fill=(170, 197, 214))

    out_path = Path(out_path)
    if out_path.parent and str(out_path.parent) not in ("", "."):
        out_path.parent.mkdir(parents=True, exist_ok=True)
    page.save(out_path)
    return page


def _normalize_item(item: Any, index: int) -> tuple[Any, str, dict[str, Any]]:
    if isinstance(item, dict):
        bp = None
        for key in ("bp_string", "blueprint_string", "bp", "blueprint", "blueprint_json", "string"):
            if key in item and item[key] is not None:
                bp = item[key]
                break
        if bp is None:
            for key in ("blueprint_file", "bp_file", "path"):
                if key in item and item[key]:
                    bp = Path(str(item[key])).read_text(encoding="utf-8").strip()
                    break
        if bp is None:
            raise ValueError(f"item {index} has no blueprint/bp_string field")
        metrics = item.get("metrics") if isinstance(item.get("metrics"), dict) else {}
        if not metrics:
            metric_keys = (
                "predicted_spm", "measured_spm", "predicted_mw", "measured_mw",
                "ups_ms", "bottleneck", "notes", "label",
            )
            metrics = {k: item[k] for k in metric_keys if item.get(k) is not None}
        label = (
            item.get("title")
            or item.get("name")
            or item.get("id")
            or metrics.get("label")
            or item.get("description")
            or f"Blueprint {index + 1}"
        )
        return bp, str(label), dict(metrics)
    return item, f"Blueprint {index + 1}", {}


def render_contact_sheet(
    items: Iterable[Any],
    out_path: str | os.PathLike[str],
    catalog_path: str = DEFAULT_CATALOG,
    px_per_tile: float = 4,
    cols: int = 4,
    title: str = "Benchmark Suite",
) -> Image.Image:
    """Render all items at the exact same scale into a padded, uniform grid."""
    item_list = list(items)
    if not item_list:
        raise ValueError("contact sheet requires at least one item")
    catalog = _load_catalog(catalog_path)
    prepared: list[dict[str, Any]] = []
    max_w_tiles = 1
    max_h_tiles = 1
    for idx, raw_item in enumerate(item_list):
        bp_input, label, metrics = _normalize_item(raw_item, idx)
        decoded = decode_blueprint_string(bp_input)
        scene = _prepare_scene(decoded, catalog)
        scene["_catalog"] = catalog
        bounds = _quantize_bounds(scene["content_bbox"], pad=2.0)
        bw = bounds[2] - bounds[0]
        bh = bounds[3] - bounds[1]
        max_w_tiles = max(max_w_tiles, bw)
        max_h_tiles = max(max_h_tiles, bh)
        prepared.append(
            {
                "scene": scene,
                "bounds": bounds,
                "label": label,
                "metrics": metrics,
                "width_tiles": bw,
                "height_tiles": bh,
            }
        )

    cols = max(1, min(int(cols), len(prepared)))
    rows = int(math.ceil(len(prepared) / cols))
    ppt = float(px_per_tile)
    cell_diagram_w = int(round(max_w_tiles * ppt))
    cell_diagram_h = int(round(max_h_tiles * ppt))

    margin = 18
    gap = 16
    cell_pad = 10
    cell_caption_top = 27
    cell_caption_bottom = 42
    cell_w = cell_diagram_w + cell_pad * 2
    cell_h = cell_caption_top + cell_diagram_h + cell_caption_bottom
    sheet_w = margin * 2 + cols * cell_w + (cols - 1) * gap

    # Header + footer compact legend layout.
    header_h = 78
    temp_img = Image.new("RGB", (1, 1))
    temp_draw = ImageDraw.Draw(temp_img)
    compact_entries = _compact_legend_entries()
    legend_rows, legend_rows_h = _layout_compact_legend(temp_draw, compact_entries, sheet_w - margin * 2 - 24, font_size=9)
    footer_h = int(round(legend_rows_h + 58))

    sheet_h = margin + header_h + rows * cell_h + max(0, rows - 1) * gap + gap + footer_h + margin
    sheet = Image.new("RGB", (sheet_w, sheet_h), (7, 13, 19))
    draw = ImageDraw.Draw(sheet, "RGBA")

    # Header.
    draw.rectangle([0, 0, sheet_w, header_h - 1], fill=(9, 17, 25, 255))
    draw.line([(0, header_h - 1), (sheet_w, header_h - 1)], fill=(30, 52, 69, 255), width=1)
    draw.rectangle([margin, 22, margin + 4, 54], fill=(104, 210, 242, 255))
    title_text, title_font = _fit_text(draw, title, sheet_w - margin * 2 - 240, 22, bold=True, min_size=11)
    draw.text((margin + 14, 19), title_text, font=title_font, fill=(232, 245, 253))
    subtitle = (
        f"Common scale {ppt:g} px/tile  •  {len(prepared)} blueprints  •  {cols}×{rows} grid  •  "
        f"uniform cells {max_w_tiles}×{max_h_tiles} tiles"
    )
    subtitle, sub_font = _fit_text(draw, subtitle, sheet_w - margin * 2, 10, bold=False, min_size=7)
    draw.text((margin + 14, 48), subtitle, font=sub_font, fill=(145, 181, 202))
    badge = f"{ppt:g} px/tile"
    badge_font = _font(10, bold=True)
    badge_w = _text_len(draw, badge, badge_font) + 18
    bx = sheet_w - margin - badge_w
    draw.rounded_rectangle([bx, 22, bx + badge_w, 46], radius=5, fill=(17, 43, 59), outline=(61, 118, 148))
    _draw_text_center(draw, bx + badge_w / 2, 34, badge, badge_font, (164, 226, 248))

    # Cells.
    for idx, info in enumerate(prepared):
        row_idx, col_idx = divmod(idx, cols)
        cell_x = margin + col_idx * (cell_w + gap)
        cell_y = margin + header_h + row_idx * (cell_h + gap)
        draw.rounded_rectangle(
            [cell_x, cell_y, cell_x + cell_w, cell_y + cell_h],
            radius=8,
            fill=(12, 23, 33, 255),
            outline=(35, 59, 77, 255),
            width=1,
        )

        # Title line: label left, footprint right.
        label = info["label"]
        label_text, label_font = _fit_text(draw, label, cell_w - 110, 12, bold=True, min_size=8)
        draw.text((cell_x + cell_pad + 2, cell_y + 7), label_text, font=label_font, fill=(224, 241, 252))
        sx1, sy1, sx2, sy2 = info["scene"]["stamp_bbox"]
        footprint = f"{int(round(sx2 - sx1))}×{int(round(sy2 - sy1))}t"
        fp_font = _font(8, bold=False)
        fp_w = _text_len(draw, footprint, fp_font)
        draw.text((cell_x + cell_w - cell_pad - 2 - fp_w, cell_y + 9), footprint, font=fp_font, fill=(109, 150, 174))

        # Center this item's integer-tile bounds inside the shared cell window.
        minx, miny, maxx, maxy = info["bounds"]
        off_x = (max_w_tiles - (maxx - minx)) // 2
        off_y = (max_h_tiles - (maxy - miny)) // 2
        win_minx = minx - off_x
        win_miny = miny - off_y
        diagram = _render_diagram(
            info["scene"], ppt, win_minx, win_miny, max_w_tiles, max_h_tiles,
            show_stamp_label=False, show_scale_bar=False,
        )
        diag_x = cell_x + cell_pad
        diag_y = cell_y + cell_caption_top
        sheet.paste(diagram, (diag_x, diag_y))
        draw.rectangle(
            [diag_x - 1, diag_y - 1, diag_x + diagram.width, diag_y + diagram.height],
            outline=(36, 62, 81, 255),
            width=1,
        )

        # Compact metric captions.
        metrics = info["metrics"]
        caption_y = cell_y + cell_caption_top + cell_diagram_h + 6
        text_x = cell_x + cell_pad + 2
        avail_w = cell_w - cell_pad * 2 - 4
        if metrics:
            parts1 = []
            if metrics.get("predicted_spm") is not None or metrics.get("measured_spm") is not None:
                parts1.append(f"SPM {_format_metric(metrics.get('predicted_spm'))}/{_format_metric(metrics.get('measured_spm'))}")
            if metrics.get("predicted_mw") is not None or metrics.get("measured_mw") is not None:
                parts1.append(f"MW {_format_metric(metrics.get('predicted_mw'))}/{_format_metric(metrics.get('measured_mw'))}")
            if not parts1 and metrics.get("label"):
                parts1.append(str(metrics.get("label")))
            line1 = "  •  ".join(parts1) if parts1 else f"Entities: {info['scene']['total_entities']}"
            parts2 = []
            if metrics.get("ups_ms") is not None:
                parts2.append(f"{_format_metric(metrics.get('ups_ms'))} ms/tick")
            if metrics.get("bottleneck") not in (None, ""):
                parts2.append(f"bottleneck: {metrics.get('bottleneck')}")
            if not parts2:
                parts2.append(f"Entities: {info['scene']['total_entities']}")
            line2 = "  •  ".join(parts2)
            line1, f1 = _fit_text(draw, line1, avail_w, 9, bold=True, min_size=6)
            line2, f2 = _fit_text(draw, line2, avail_w, 8, bold=False, min_size=6)
            draw.text((text_x, caption_y), line1, font=f1, fill=(178, 217, 235))
            draw.text((text_x, caption_y + 14), line2, font=f2, fill=(126, 163, 184))
        else:
            line1 = f"Entities: {info['scene']['total_entities']}  •  {info['width_tiles']}×{info['height_tiles']} tiles"
            line1, f1 = _fit_text(draw, line1, avail_w, 9, bold=False, min_size=6)
            draw.text((text_x, caption_y), line1, font=f1, fill=(150, 184, 203))
            if info["scene"]["unpowered"]:
                warn = f"{len(info['scene']['unpowered'])} unpowered"
                draw.text((text_x, caption_y + 14), warn, font=_font(8, bold=True), fill=(255, 105, 105))

    # Global compact legend + shared scale bar footer.
    footer_y = margin + header_h + rows * cell_h + max(0, rows - 1) * gap + gap
    draw.rounded_rectangle(
        [margin, footer_y, sheet_w - margin, footer_y + footer_h],
        radius=8,
        fill=(10, 20, 29, 255),
        outline=(31, 53, 70, 255),
        width=1,
    )
    _draw_compact_legend_rows(draw, margin + 12, footer_y + 12, legend_rows, font_size=9)

    # Shared scale bar in the footer below the compact legend.
    bar_tiles = 10
    bar_px = bar_tiles * ppt
    scale_area_y = footer_y + 12 + legend_rows_h + 8
    scale_label = f"{bar_tiles} tiles = {int(round(bar_px))} px"
    scale_font = _font(9, bold=True)
    label_w = _text_len(draw, scale_label, scale_font)
    right_edge = sheet_w - margin - 14
    label_x = right_edge - label_w
    bar_x = label_x - 14 - bar_px
    bar_y = scale_area_y + 8
    draw.text((label_x, scale_area_y - 1), scale_label, font=scale_font, fill=(153, 194, 216))
    draw.line([(bar_x, bar_y), (bar_x + bar_px, bar_y)], fill=(163, 224, 246), width=max(1, int(round(ppt / 8.0))))
    draw.line([(bar_x, bar_y - 4), (bar_x, bar_y + 4)], fill=(210, 243, 255), width=1)
    draw.line([(bar_x + bar_px, bar_y - 4), (bar_x + bar_px, bar_y + 4)], fill=(210, 243, 255), width=1)
    draw.text((margin + 12, scale_area_y - 1), "factorio layout renderer  •  exact px/tile common scale", font=_font(9, bold=False), fill=(89, 127, 149))

    out_path = Path(out_path)
    if out_path.parent and str(out_path.parent) not in ("", "."):
        out_path.parent.mkdir(parents=True, exist_ok=True)
    sheet.save(out_path)
    return sheet


# ---------------------------------------------------------------------------
# Input helpers / self-test / CLI
# ---------------------------------------------------------------------------


def _load_blueprint_arg(value: str) -> Any:
    if os.path.isfile(value):
        text = Path(value).read_text(encoding="utf-8").strip()
        if text.startswith("{"):
            try:
                return json.loads(text)
            except Exception:
                pass
        return text
    if value.strip().startswith("{"):
        return json.loads(value)
    return value


def _load_metrics_arg(value: Optional[str]) -> Optional[dict[str, Any]]:
    if not value:
        return None
    if os.path.isfile(value):
        return json.loads(Path(value).read_text(encoding="utf-8"))
    return json.loads(value)


def _load_manifest_arg(value: str) -> list[Any]:
    if os.path.isfile(value):
        data = json.loads(Path(value).read_text(encoding="utf-8"))
    else:
        data = json.loads(value)
    if isinstance(data, dict):
        if isinstance(data.get("items"), list):
            return data["items"]
        if isinstance(data.get("blueprints"), list):
            return data["blueprints"]
    if isinstance(data, list):
        return data
    raise ValueError("manifest must be a JSON list or an object with an 'items' list")


def _build_self_test_blueprint() -> dict[str, Any]:
    entities: list[dict[str, Any]] = []

    def add(name: str, x: float, y: float, direction: int = 0, recipe: Optional[str] = None):
        ent: dict[str, Any] = {
            "entity_number": len(entities) + 1,
            "name": name,
            "position": {"x": x, "y": y},
        }
        if direction:
            ent["direction"] = direction
        if recipe:
            ent["recipe"] = recipe
        entities.append(ent)

    # Oil refinery + chemical plant with adjacent pipes / underground / pump.
    add("oil-refinery", 6, 6)
    add("chemical-plant", 12, 6, recipe="sulfur")
    add("pipe", 5, 10)
    add("pipe", 6, 10)
    add("pipe", 7, 10)
    add("pipe-to-ground", 8, 10, direction=4)
    add("pump", 11, 10, direction=4)
    add("pipe", 13, 9)
    add("storage-tank", 14, 7)

    # Assemblers with science / intermediate recipe badges, furnace, beacon.
    add("assembling-machine-3", 18, 5, recipe="automation-science-pack")
    add("assembling-machine-3", 22, 5, recipe="logistic-science-pack")
    add("assembling-machine-3", 18, 9, recipe="electronic-circuit")
    add("electric-furnace", 22, 9, recipe="iron-plate")
    add("beacon", 20, 15)
    add("lab", 24, 15)

    # Belts: yellow, fast, express, underground, splitter.
    for i, name in enumerate(
        ["transport-belt", "fast-transport-belt", "express-transport-belt"]
    ):
        add(name, 4 + i * 2, 15, direction=4)
    add("transport-belt", 5, 17, direction=4)
    add("fast-underground-belt", 7, 17, direction=4)
    add("express-splitter", 10, 17, direction=0 or 0)

    # Power + roboport.  The lab at (31, 24) is intentionally outside the 18x18
    # substation square so the unpowered warning path is exercised.
    add("substation", 14, 14)
    add("lab", 31, 24)
    add("roboport", 30, 30)

    # Rail pair + train stop + locomotive/cargo wagon.
    add("straight-rail", 32, 40, direction=4)
    add("straight-rail", 34, 40, direction=4)
    add("train-stop", 30, 40, direction=4)
    add("locomotive", 36, 40, direction=4)
    add("cargo-wagon", 39, 40, direction=4)
    add("rail-signal", 32, 38, direction=0)

    # Chests and inserters around the assemblers.
    add("passive-provider-chest", 20, 7)
    add("requester-chest", 24, 7)
    add("buffer-chest", 20, 11)
    add("storage-chest", 24, 11)
    add("steel-chest", 22, 11)
    add("fast-inserter", 19, 7, direction=4)
    add("bulk-inserter", 23, 7, direction=12)
    add("long-handed-inserter", 21, 9, direction=8)
    add("inserter", 17, 9, direction=4)

    return {
        "blueprint": {
            "item": "blueprint",
            "label": "Fopt Multi-Entity Sample",
            "version": 562949954469889,
            "entities": entities,
        }
    }


def self_test(output_dir: Optional[str | os.PathLike[str]] = None) -> dict[str, Any]:
    """Generate the sample blueprint and verify single + contact-sheet renders."""
    if output_dir is None:
        output_dir = REPO_ROOT / "harness" / "runtime" / "viz_test"
    out = Path(output_dir)
    out.mkdir(parents=True, exist_ok=True)

    sample = _build_self_test_blueprint()
    sample_string = encode_blueprint_string(sample)
    metrics = {
        "label": "Multi-Entity Sample",
        "predicted_spm": 120.0,
        "measured_spm": 114.3,
        "predicted_mw": 4.25,
        "measured_mw": 4.41,
        "ups_ms": 2.12,
        "bottleneck": "oil heavy jam",
        "notes": "Self-test sample with all major entity classes.",
    }
    single_path = out / "test_sample.png"
    single_img = render_blueprint(
        sample_string,
        single_path,
        catalog_path=DEFAULT_CATALOG,
        px_per_tile=10,
        title="Multi-Entity Sample",
        metrics=metrics,
    )
    assert single_img.width > 500 and single_img.height > 400, "single diagram too small"
    assert single_path.stat().st_size > 10_000, "single PNG is unexpectedly empty"
    single_arr = np.asarray(single_img)
    assert single_arr.std() > 8.0 and len(np.unique(single_arr.reshape(-1, 3), axis=0)) > 100, "single diagram appears blank"

    # Verify unpowered detection caught the out-of-range lab.
    catalog = _load_catalog(DEFAULT_CATALOG)
    scene = _prepare_scene(sample, catalog)
    assert len(scene["unpowered"]) >= 1, "expected unpowered lab warning path"

    second_metrics = {
        "label": "Compact Test Cell",
        "predicted_spm": 30.0,
        "measured_spm": 28.7,
        "predicted_mw": 1.1,
        "measured_mw": 1.2,
        "ups_ms": 0.8,
        "bottleneck": "inserter",
    }
    sheet_path = out / "test_sheet.png"
    sheet_img = render_contact_sheet(
        [
            {"id": "sample", "bp_string": sample_string, "title": "Multi-Entity Sample", "metrics": metrics},
            {
                "id": "compact",
                "blueprint": {
                    "blueprint": {
                        "item": "blueprint",
                        "label": "Compact Cell",
                        "entities": [
                            {"name": "assembling-machine-3", "position": {"x": 3, "y": 3}, "recipe": "automation-science-pack"},
                            {"name": "lab", "position": {"x": 7, "y": 3}},
                            {"name": "substation", "position": {"x": 5, "y": 3}},
                            {"name": "roboport", "position": {"x": 5, "y": 3.5}},
                            {"name": "beacon", "position": {"x": 7, "y": 6}},
                            {"name": "pipe", "position": {"x": 3, "y": 6}},
                            {"name": "straight-rail", "position": {"x": 5, "y": 8}},
                        ],
                    }
                },
                "title": "Compact Cell",
                "metrics": second_metrics,
            },
        ],
        sheet_path,
        catalog_path=DEFAULT_CATALOG,
        px_per_tile=4,
        cols=2,
        title="Self-Test Contact Sheet",
    )
    assert sheet_img.width > 450 and sheet_img.height > 400, "contact sheet too small"
    assert sheet_path.stat().st_size > 10_000, "contact-sheet PNG is unexpectedly empty"
    sheet_arr = np.asarray(sheet_img)
    assert sheet_arr.std() > 8.0 and len(np.unique(sheet_arr.reshape(-1, 3), axis=0)) > 100, "contact sheet appears blank"

    return {
        "single": str(single_path),
        "single_size": single_img.size,
        "single_bytes": single_path.stat().st_size,
        "sheet": str(sheet_path),
        "sheet_size": sheet_img.size,
        "sheet_bytes": sheet_path.stat().st_size,
        "unpowered_detected": len(scene["unpowered"]),
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Common-scale Factorio layout diagram renderer")
    sub = parser.add_subparsers(dest="command", required=True)

    p_single = sub.add_parser("single", help="render one blueprint diagram")
    p_single.add_argument("blueprint", help="blueprint string, decoded JSON file, or path to either")
    p_single.add_argument("-o", "--out", required=True, help="output PNG path")
    p_single.add_argument("--catalog", default=DEFAULT_CATALOG, help="path to catalog.json")
    p_single.add_argument("--px-per-tile", type=float, default=10.0)
    p_single.add_argument("--width", type=int, default=None, help="canvas viewport width in tiles")
    p_single.add_argument("--height", type=int, default=None, help="canvas viewport height in tiles")
    p_single.add_argument("--title", default="")
    p_single.add_argument("--metrics", default=None, help="metrics JSON file or inline JSON object")

    p_sheet = sub.add_parser("sheet", help="render a common-scale contact sheet")
    p_sheet.add_argument("manifest", help="JSON manifest file with items list, or inline JSON")
    p_sheet.add_argument("-o", "--out", required=True, help="output PNG path")
    p_sheet.add_argument("--catalog", default=DEFAULT_CATALOG)
    p_sheet.add_argument("--px-per-tile", type=float, default=4.0)
    p_sheet.add_argument("--cols", type=int, default=4)
    p_sheet.add_argument("--title", default="Benchmark Suite")

    sub.add_parser("self-test", help="generate sample single + contact-sheet renders and verify them")
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)
    if args.command == "self-test":
        result = self_test()
        print(json.dumps(result, indent=2))
        return 0
    if args.command == "single":
        bp = _load_blueprint_arg(args.blueprint)
        metrics = _load_metrics_arg(args.metrics)
        img = render_blueprint(
            bp,
            args.out,
            catalog_path=args.catalog,
            px_per_tile=args.px_per_tile,
            width=args.width,
            height=args.height,
            title=args.title,
            metrics=metrics,
        )
        print(f"Wrote {args.out} ({img.width}x{img.height}) @ {args.px_per_tile:g} px/tile")
        return 0
    if args.command == "sheet":
        items = _load_manifest_arg(args.manifest)
        img = render_contact_sheet(
            items,
            args.out,
            catalog_path=args.catalog,
            px_per_tile=args.px_per_tile,
            cols=args.cols,
            title=args.title,
        )
        print(f"Wrote {args.out} ({img.width}x{img.height}) • {len(items)} items @ {args.px_per_tile:g} px/tile")
        return 0
    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
