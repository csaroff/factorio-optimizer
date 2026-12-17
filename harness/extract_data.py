#!/usr/bin/env python3
"""Extract the Factorio 2.1.25 benchmark catalog from Factorio's data dump.

Runs the installed Factorio binary headless with an isolated config/mod directory
under harness/runtime/extract/ and an isolated write-data directory, enabling only
the base mod. The raw dump is kept under data/raw/ (gitignored) and the compact
compiled catalog is written to data/catalog.json.
"""

from __future__ import annotations

import argparse
import collections
import json
import math
import re
import shutil
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONTRACT_PATH = ROOT / "spec" / "benchmark_contract.json"
RUNTIME_DIR = ROOT / "harness" / "runtime" / "extract"
RAW_DIR = ROOT / "data" / "raw"
RAW_DUMP_PATH = RAW_DIR / "data-raw-dump.json"
CATALOG_PATH = ROOT / "data" / "catalog.json"

# Explicit category lookup for the entity names in the benchmark contract.
ENTITY_CATEGORIES = {
    "assembling-machine-3": "assembling-machine",
    "electric-furnace": "furnace",
    "chemical-plant": "assembling-machine",
    "oil-refinery": "assembling-machine",
    "lab": "lab",
    "beacon": "beacon",
    "substation": "electric-pole",
    "roboport": "roboport",
    "logistic-robot": "logistic-robot",
    "passive-provider-chest": "logistic-container",
    "active-provider-chest": "logistic-container",
    "requester-chest": "logistic-container",
    "buffer-chest": "logistic-container",
    "storage-chest": "logistic-container",
    "steel-chest": "container",
    "iron-chest": "container",
    "wooden-chest": "container",
    "inserter": "inserter",
    "fast-inserter": "inserter",
    "long-handed-inserter": "inserter",
    "bulk-inserter": "inserter",
    "transport-belt": "transport-belt",
    "fast-transport-belt": "transport-belt",
    "express-transport-belt": "transport-belt",
    "underground-belt": "underground-belt",
    "fast-underground-belt": "underground-belt",
    "express-underground-belt": "underground-belt",
    "splitter": "splitter",
    "fast-splitter": "splitter",
    "express-splitter": "splitter",
    "pipe": "pipe",
    "pipe-to-ground": "pipe-to-ground",
    "pump": "pump",
    "storage-tank": "storage-tank",
    "straight-rail": "straight-rail",
    "curved-rail-a": "curved-rail-a",
    "curved-rail-b": "curved-rail-b",
    "half-diagonal-rail": "half-diagonal-rail",
    "train-stop": "train-stop",
    "rail-signal": "rail-signal",
    "rail-chain-signal": "rail-chain-signal",
    "locomotive": "locomotive",
    "cargo-wagon": "cargo-wagon",
    "arithmetic-combinator": "arithmetic-combinator",
    "decider-combinator": "decider-combinator",
    "constant-combinator": "constant-combinator",
    "selector-combinator": "selector-combinator",
}

REQUIRED_MODULES = [
    "productivity-module-2",
    "speed-module-2",
    "efficiency-module-2",
]

ENERGY_TO_KW = {"W": 1e-3, "kW": 1.0, "MW": 1e3, "GW": 1e6}
ENERGY_TO_KJ = {"J": 1e-3, "kJ": 1.0, "MJ": 1e3, "GJ": 1e6}
ENERGY_RE = re.compile(r"^\s*(-?\d+(?:\.\d+)?(?:e[+-]?\d+)?)\s*([A-Za-z]+)\s*$", re.I)


def maybe_int(value: float):
    """Keep integral energy values compact without changing fractional values."""
    if abs(value - round(value)) < 1e-9:
        return int(round(value))
    return value


def parse_energy_kw(value):
    if value is None:
        return 0.0
    if isinstance(value, (int, float)):
        return maybe_int(float(value) / 1000.0)  # bare energy values in dump are Joules
    match = ENERGY_RE.match(str(value))
    if not match:
        raise ValueError(f"Unparseable energy value: {value!r}")
    number, unit = match.groups()
    key = "kW" if unit.lower() == "kw" else unit[0].upper() + unit[1:].lower()
    if key not in ENERGY_TO_KW:
        # Normalize 'w'/'W' etc.
        key = {"W": "W", "KW": "kW", "MW": "MW", "GW": "GW"}.get(unit.upper())
    if key not in ENERGY_TO_KW:
        raise ValueError(f"Unknown energy unit in {value!r}")
    return maybe_int(float(number) * ENERGY_TO_KW[key])


def parse_energy_kj(value):
    if value is None:
        return 0.0
    if isinstance(value, (int, float)):
        return maybe_int(float(value) / 1000.0)
    match = ENERGY_RE.match(str(value))
    if not match:
        raise ValueError(f"Unparseable energy value: {value!r}")
    number, unit = match.groups()
    key = {"J": "J", "KJ": "kJ", "MJ": "MJ", "GJ": "GJ"}.get(unit.upper())
    if key not in ENERGY_TO_KJ:
        raise ValueError(f"Unknown energy unit in {value!r}")
    return maybe_int(float(number) * ENERGY_TO_KJ[key])


def tile_dimension(proto: dict, field: str, axis: int) -> int:
    """Match Factorio's default tile_width/height: collision box rounded up."""
    if proto.get(field) is not None:
        return int(proto[field])
    box = proto.get("collision_box")
    if not box:
        return 0
    extent = abs(float(box[1][axis]) - float(box[0][axis]))
    if extent <= 0:
        return 0
    return int(math.ceil(extent - 1e-9))


def normalize_fluid_boxes(proto: dict) -> list:
    raw_boxes = proto.get("fluid_boxes")
    if raw_boxes is None and "fluid_box" in proto:
        raw_boxes = [proto["fluid_box"]]
    if not raw_boxes:
        return []
    boxes = []
    for box in raw_boxes:
        connections = []
        for conn in box.get("pipe_connections", []):
            item = {
                "position": conn.get("position"),
                "direction": conn.get("direction"),
            }
            for key in ("flow_direction", "connection_type", "max_underground_distance"):
                if key in conn:
                    item[key] = conn[key]
            connections.append(item)
        entry = {
            "production_type": box.get("production_type"),
            "volume": box.get("volume"),
            "pipe_connections": connections,
        }
        if "filter" in box:
            entry["filter"] = box["filter"]
        boxes.append(entry)
    return boxes


def extract_entity(name: str, proto: dict) -> dict:
    energy_source = proto.get("energy_source") or {}
    energy_usage = proto.get("energy_usage")
    if energy_usage is None:
        energy_usage = proto.get("active_energy_usage")

    allowed_effects = proto.get("allowed_effects")
    if allowed_effects is None:
        # LabPrototype's default is "all effects except quality".
        if proto.get("type") == "lab":
            allowed_effects = ["consumption", "speed", "productivity", "pollution"]
        else:
            allowed_effects = []

    entity = {
        "name": name,
        "entity_type": proto.get("type"),
        "collision_box": proto.get("collision_box"),
        "tile_width": tile_dimension(proto, "tile_width", 0),
        "tile_height": tile_dimension(proto, "tile_height", 1),
        "crafting_speed": proto.get("crafting_speed"),
        "energy_usage_kw": parse_energy_kw(energy_usage),
        "drain_kw": (
            parse_energy_kw(energy_source.get("drain"))
            if isinstance(energy_source, dict) and energy_source.get("drain") is not None
            else (
                round(parse_energy_kw(energy_usage) / 30.0, 6)
                if isinstance(energy_source, dict)
                and energy_source.get("type") == "electric"
                and proto.get("type") in ("assembling-machine", "furnace")
                else 0.0
            )
        ),
        "energy_source_type": energy_source.get("type") if isinstance(energy_source, dict) else None,
        "module_slots": proto.get("module_slots", 0),
        "allowed_effects": allowed_effects,
        "fluid_boxes": normalize_fluid_boxes(proto),
    }

    # Machine / lab specifics.
    if "researching_speed" in proto:
        entity["researching_speed"] = proto["researching_speed"]
    if "crafting_categories" in proto:
        entity["crafting_categories"] = proto["crafting_categories"]

    # Beacon.
    for key in ("supply_area_distance", "distribution_effectivity", "profile"):
        if key in proto:
            entity[key] = proto[key]
    if "distribution_effectivity_bonus_per_quality_level" in proto:
        entity["distribution_effectivity_bonus_per_quality_level"] = proto[
            "distribution_effectivity_bonus_per_quality_level"
        ]

    # Electric pole / substation.
    for key in ("maximum_wire_distance",):
        if key in proto:
            entity[key] = proto[key]

    # Roboport.
    if "logistics_radius" in proto or "construction_radius" in proto:
        entity["logistics_radius"] = proto.get("logistics_radius")
        entity["construction_radius"] = proto.get("construction_radius")
        entity["charging_offsets"] = proto.get("charging_offsets")
        entity["charging_energy_kw"] = parse_energy_kw(proto.get("charging_energy"))
        entity["recharge_minimum_kj"] = parse_energy_kj(proto.get("recharge_minimum"))
        entity["robot_slots_count"] = proto.get("robot_slots_count")

    # Belts / underground belts.
    if "speed" in proto and proto.get("type") in {
        "transport-belt",
        "underground-belt",
        "splitter",
    }:
        speed = proto["speed"]
        entity["speed"] = speed
        # Factorio belt speed is tiles/tick; * 60 ticks/s * 8 items/tile = * 480.
        entity["items_per_second"] = maybe_int(speed * 480) if isinstance(speed * 480, int) else speed * 480
        entity["items_per_second_per_lane"] = speed * 240
    if "max_distance" in proto:
        entity["max_distance"] = proto["max_distance"]

    # Inserters.
    if proto.get("type") == "inserter":
        stack_bonus = proto.get("stack_size_bonus", 0)
        entity["extension_speed"] = proto.get("extension_speed")
        entity["rotation_speed"] = proto.get("rotation_speed")
        entity["base_stack_size"] = 1 + stack_bonus
        entity["stack_size_bonus"] = stack_bonus
        entity["bulk"] = bool(proto.get("bulk", False))
        if "hand_size" in proto:
            entity["hand_size"] = proto["hand_size"]

    # Cargo wagon / locomotive.
    if "inventory_size" in proto:
        entity["inventory_size"] = proto["inventory_size"]
    if "max_power" in proto:
        entity["max_power_kw"] = parse_energy_kw(proto["max_power"])
    if "braking_force" in proto:
        entity["braking_force"] = proto["braking_force"]

    # Pumps / tanks.
    if "pumping_speed" in proto:
        entity["pumping_speed"] = proto["pumping_speed"]

    # Logistic robots.
    if proto.get("type") in {"logistic-robot", "construction-robot"}:
        entity["speed"] = proto.get("speed")
        entity["max_payload_size"] = proto.get("max_payload_size")
        entity["max_energy_kj"] = parse_energy_kj(proto.get("max_energy"))
        entity["energy_per_move_kj"] = parse_energy_kj(proto.get("energy_per_move"))

    return entity


def extract_modules(dump: dict) -> dict:
    modules = {}
    for name in REQUIRED_MODULES:
        proto = dump["module"][name]
        effect = proto.get("effect", {})
        entry = {
            "name": name,
            "category": proto.get("category"),
            "tier": proto.get("tier"),
            "stack_size": proto.get("stack_size"),
            "speed": effect.get("speed", 0.0),
            "productivity": effect.get("productivity", 0.0),
            "consumption": effect.get("consumption", 0.0),
            "pollution": effect.get("pollution", 0.0),
            "effect": effect,
        }
        modules[name] = entry
    return modules


def is_packaging_recipe(name: str, proto: dict) -> bool:
    """Barrel recipes create circular fluid-item packaging paths; not used here."""
    if name == "barrel" or name.endswith("-barrel"):
        return True
    for result in proto.get("results", []):
        result_name = result["name"]
        if result_name == "barrel" or result_name.endswith("-barrel"):
            return True
    return False


def extract_recipes(dump: dict, contract: dict) -> tuple[dict, list[str]]:
    recipes = dump["recipe"]
    inputs = set(contract["inputs"]["train_1_2"]) | set(contract["inputs"]["pipe"])
    science_packs = list(contract["outputs"]["produced_science_packs"])

    # First compute recipes whose ingredients are reachable from contract inputs.
    # This excludes coal-liquefaction (it requires steam, which has no base recipe).
    def usable(name: str, proto: dict) -> bool:
        if name.startswith("parameter-") or name == "recipe-unknown":
            return False
        if is_packaging_recipe(name, proto):
            return False
        return True

    available = set(inputs)
    viable = {}
    changed = True
    while changed:
        changed = False
        for name, proto in recipes.items():
            if name in viable or not usable(name, proto):
                continue
            if all(
                (ing.get("name") if isinstance(ing, dict) else ing[0]) in available
                for ing in proto.get("ingredients", [])
            ):
                viable[name] = proto
                changed = True
                for result in proto.get("results", []):
                    available.add(result["name"])

    by_output = collections.defaultdict(list)
    for name, proto in viable.items():
        for result in proto.get("results", []):
            by_output[result["name"]].append(name)

    # Backward closure from science packs, plus solid-fuel (all oil variants) and
    # the allowed benchmark modules so their recipes are available as well.
    seeds = set(science_packs)
    seeds.add("solid-fuel")
    seeds.update(contract["technology_constraints"]["allowed_modules"])

    needed = set(seeds)
    included = set()
    changed = True
    while changed:
        changed = False
        for item in list(needed):
            if item in inputs:
                continue
            for recipe_name in by_output.get(item, []):
                if recipe_name in included:
                    continue
                included.add(recipe_name)
                changed = True
                for ing in viable[recipe_name].get("ingredients", []):
                    ing_name = ing.get("name") if isinstance(ing, dict) else ing[0]
                    if ing_name not in inputs:
                        needed.add(ing_name)

    missing_producers = sorted(item for item in needed if item not in inputs and not by_output.get(item))
    if missing_producers:
        raise RuntimeError(f"Contract recipe closure has unproducible ingredients: {missing_producers}")

    catalog_recipes = {}
    for name in sorted(included):
        proto = recipes[name]
        categories = proto.get("categories") or ["crafting"]
        if len(categories) != 1:
            raise RuntimeError(f"Unexpected multi-category recipe {name}: {categories}")

        ingredients = []
        for ing in proto.get("ingredients", []):
            if isinstance(ing, dict):
                entry = {
                    "name": ing["name"],
                    "amount": ing["amount"],
                    "type": ing.get("type", "item"),
                }
                if "ignored_by_stats" in ing:
                    entry["ignored_by_stats"] = ing["ignored_by_stats"]
            else:
                entry = {"name": ing[0], "amount": ing[1], "type": "item"}
            ingredients.append(entry)

        results = []
        for res in proto.get("results", []):
            entry = {
                "name": res["name"],
                "amount": res["amount"],
                "probability": res.get("probability", 1.0),
                "type": res.get("type", "item"),
            }
            if "ignored_by_productivity" in res:
                entry["ignored_by_productivity"] = res["ignored_by_productivity"]
            if "shared_probability" in res:
                entry["shared_probability"] = res["shared_probability"]
            results.append(entry)

        catalog_recipes[name] = {
            "name": name,
            "category": categories[0],
            "energy_required": proto.get("energy_required", 0.5),
            "ingredients": ingredients,
            "results": results,
            "allow_productivity": bool(proto.get("allow_productivity", False)),
        }

    return catalog_recipes, science_packs


def extract_research_bonuses(dump: dict) -> dict:
    techs = dump["technology"]

    def effects_for(tech_name: str, effect_types: set[str]) -> dict:
        proto = techs[tech_name]
        found = {}
        for effect in proto.get("effects", []):
            if effect.get("type") in effect_types:
                found[effect["type"]] = effect["modifier"]
        return found

    def scalar_entry(prefix: str, level: int, effect_type: str) -> dict:
        per_level = []
        total = 0.0
        for lvl in range(1, level + 1):
            tech_name = f"{prefix}-{lvl}"
            if tech_name not in techs:
                raise RuntimeError(f"Missing technology {tech_name}")
            effect = effects_for(tech_name, {effect_type})
            if effect_type not in effect:
                raise RuntimeError(f"Technology {tech_name} has no {effect_type} effect")
            modifier = effect[effect_type]
            total += modifier
            per_level.append({
                "level": lvl,
                "technology": tech_name,
                "modifier": modifier,
            })
        total = maybe_int(total) if abs(total - round(total)) < 1e-9 else total
        return {
            "level": level,
            "technology_prefix": prefix,
            "effect_type": effect_type,
            "per_level": per_level,
            "total_modifier": total,
            "total": total,
            "base_multiplier": 1.0,
            "effective_multiplier": maybe_int(1.0 + total),
        }

    lab_speed = scalar_entry("research-speed", 6, "laboratory-speed")
    lab_base = dump["lab"]["lab"].get("researching_speed", 1.0)
    lab_speed["base_researching_speed"] = lab_base
    lab_speed["base_value"] = lab_base
    lab_speed["effective_researching_speed"] = maybe_int(lab_base * lab_speed["effective_multiplier"])
    lab_speed["effective_value"] = lab_speed["effective_researching_speed"]

    inserter = {
        "level": 7,
        "technology_prefix": "inserter-capacity-bonus",
        "effect_types": ["bulk-inserter-capacity-bonus", "inserter-stack-size-bonus"],
    }
    inserter_per_level = []
    totals = {"bulk-inserter-capacity-bonus": 0, "inserter-stack-size-bonus": 0}
    effect_types = {"bulk-inserter-capacity-bonus", "inserter-stack-size-bonus"}
    for lvl in range(1, 8):
        tech_name = f"inserter-capacity-bonus-{lvl}"
        if tech_name not in techs:
            raise RuntimeError(f"Missing technology {tech_name}")
        modifiers = effects_for(tech_name, effect_types)
        for k, v in modifiers.items():
            totals[k] += v
        inserter_per_level.append({
            "level": lvl,
            "technology": tech_name,
            "modifiers": modifiers,
        })
    # Bulk inserter is unlocked by its own tech which also grants +1 bulk capacity.
    bulk_tech_modifiers = effects_for("bulk-inserter", effect_types)
    for k, v in bulk_tech_modifiers.items():
        totals[k] += v
    inserter.update({
        "per_level": inserter_per_level,
        "additional_technologies": [
            {"technology": "bulk-inserter", "modifiers": bulk_tech_modifiers}
        ],
        "total_modifiers": totals,
        "total_bulk_inserter_capacity_bonus": totals["bulk-inserter-capacity-bonus"],
        "total_inserter_stack_size_bonus": totals["inserter-stack-size-bonus"],
    })
    # Each inserter prototype starts at base stack size 1 (+ prototype stack_size_bonus).
    base_stack = 1
    non_bulk_stack = base_stack + totals["inserter-stack-size-bonus"]
    bulk_stack = base_stack + totals["bulk-inserter-capacity-bonus"]
    inserter["derived"] = {
        "base_stack_size": base_stack,
        "non_bulk_stack_size": non_bulk_stack,
        "bulk_stack_size": bulk_stack,
    }
    inserter["base_value"] = base_stack
    inserter["effective_value"] = {"non_bulk": non_bulk_stack, "bulk": bulk_stack}

    storage = scalar_entry("worker-robots-storage", 3, "worker-robot-storage")
    robot_base_cargo = dump["logistic-robot"]["logistic-robot"].get("max_payload_size", 1)
    storage["base_value"] = robot_base_cargo
    storage["effective_value"] = maybe_int(robot_base_cargo * storage["effective_multiplier"])
    storage["base_cargo"] = robot_base_cargo
    storage["effective_cargo"] = storage["effective_value"]

    speed = scalar_entry("worker-robots-speed", 5, "worker-robot-speed")
    robot_base_speed = dump["logistic-robot"]["logistic-robot"].get("speed", 0.05)
    speed["base_value"] = robot_base_speed
    speed["base_speed"] = robot_base_speed
    speed["effective_speed"] = maybe_int(
        round(robot_base_speed * speed["effective_multiplier"], 12)
    )
    speed["effective_value"] = speed["effective_speed"]
    speed["effective_speed_tiles_per_second"] = maybe_int(
        round(speed["effective_speed"] * 60, 12)
    )

    braking = scalar_entry("braking-force", 7, "train-braking-force-bonus")
    loco_braking = dump["locomotive"]["locomotive"].get("braking_force")
    braking["locomotive_base_braking_force"] = loco_braking
    braking["base_value"] = loco_braking
    braking["effective_locomotive_braking_force"] = maybe_int(
        loco_braking * braking["effective_multiplier"]
    )
    braking["effective_value"] = braking["effective_locomotive_braking_force"]

    lab_productivity = {
        "level": 0,
        "technology_prefix": None,
        "effect_type": "laboratory-productivity",
        "per_level": [],
        "total_modifier": 0.0,
        "total": 0.0,
        "base_multiplier": 1.0,
        "effective_multiplier": 1.0,
        "base_value": 1.0,
        "effective_value": 1.0,
    }

    return {
        "laboratory-speed": lab_speed,
        "inserter-capacity-bonus": inserter,
        "worker-robots-storage": storage,
        "worker-robots-speed": speed,
        "braking-force": braking,
        "laboratory-productivity": lab_productivity,
    }


def extract_items(dump: dict, contract: dict, recipes: dict) -> dict:
    stack_sizes = {}
    for category, prototypes in dump.items():
        if not isinstance(prototypes, dict):
            continue
        for key, proto in prototypes.items():
            if not isinstance(proto, dict) or "stack_size" not in proto:
                continue
            name = proto.get("name", key)
            size = proto["stack_size"]
            if name in stack_sizes and stack_sizes[name] != size:
                raise RuntimeError(f"Conflicting stack_size for {name}: {stack_sizes[name]} vs {size}")
            stack_sizes[name] = size

    names = set()
    names.update(contract["inputs"]["train_1_2"])
    names.update(contract["inputs"]["pipe"])
    names.update(contract["outputs"]["produced_science_packs"])
    names.update(contract["outputs"]["consumed_science_packs"])
    for recipe in recipes.values():
        for entry in recipe["ingredients"] + recipe["results"]:
            if entry["type"] == "item":
                names.add(entry["name"])

    items = {}
    for name in sorted(names):
        if name in stack_sizes:
            items[name] = stack_sizes[name]
    return items


def run_factorio_dump(contract: dict, reuse_dump: bool = False) -> None:
    RAW_DIR.mkdir(parents=True, exist_ok=True)
    if reuse_dump:
        if not RAW_DUMP_PATH.exists():
            raise FileNotFoundError(f"--reuse-dump requested but {RAW_DUMP_PATH} does not exist")
        return

    config_dir = RUNTIME_DIR / "config"
    mods_dir = RUNTIME_DIR / "mods"
    write_dir = RUNTIME_DIR / "write"
    for directory in (config_dir, mods_dir, write_dir):
        directory.mkdir(parents=True, exist_ok=True)

    # Isolated config: write-data lives under harness/runtime/extract/write so the
    # default Factorio user-data lockfile and harness/runtime/bench are untouched.
    config_path = config_dir / "config.ini"
    config_path.write_text(
        "; Isolated config for benchmark data extraction\n"
        "[path]\n"
        "read-data=__PATH__system-read-data__\n"
        f"write-data={write_dir}\n\n"
        "[general]\n"
        "locale=en\n",
        encoding="utf-8",
    )

    disabled = contract["mods_policy"]["disabled_official_mods"]
    mod_list = {
        "mods": [
            {"name": "base", "enabled": True},
            *[{"name": name, "enabled": False} for name in disabled],
        ]
    }
    mods_dir.joinpath("mod-list.json").write_text(
        json.dumps(mod_list, indent=2) + "\n", encoding="utf-8"
    )

    binary = Path(contract["factorio_binary"])
    if not binary.exists():
        raise FileNotFoundError(f"Factorio binary not found: {binary}")
    script_output = write_dir / "script-output" / "data-raw-dump.json"
    if script_output.exists():
        script_output.unlink()

    log_path = RUNTIME_DIR / "dump.log"
    command = [
        str(binary),
        "--config",
        str(config_path),
        "--mod-directory",
        str(mods_dir),
        "--dump-data",
    ]
    with log_path.open("w", encoding="utf-8") as log:
        completed = subprocess.run(
            command,
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=180,
            check=False,
        )
    if completed.returncode != 0:
        raise RuntimeError(f"Factorio --dump-data failed ({completed.returncode}); see {log_path}")
    if not script_output.exists():
        raise RuntimeError(f"Factorio did not produce {script_output}; see {log_path}")

    log_text = log_path.read_text(encoding="utf-8", errors="replace")
    expected_version = contract["factorio_version"]
    if f"Factorio {expected_version}" not in log_text:
        raise RuntimeError(f"Factorio log does not report expected version {expected_version}")
    loaded_mods = sorted(set(re.findall(r"Loading mod (\S+)", log_text)))
    if loaded_mods != ["base", "core"]:
        raise RuntimeError(f"Expected only base/core mods loaded, got {loaded_mods}")

    shutil.copy2(script_output, RAW_DUMP_PATH)


def build_catalog(contract: dict, dump: dict) -> dict:
    targets = []
    targets.extend(contract["technology_constraints"]["allowed_production_entities"])
    targets.extend(contract["technology_constraints"]["allowed_power_entities"])
    targets.extend(contract["technology_constraints"]["allowed_transport_entities"])
    # Keep contract order but avoid accidental duplicates.
    seen = set()
    ordered_targets = []
    for name in targets:
        if name not in seen:
            seen.add(name)
            ordered_targets.append(name)

    entities = {}
    for name in ordered_targets:
        category = ENTITY_CATEGORIES.get(name)
        if category is None or name not in dump.get(category, {}):
            # Fallback lookup by scanning dump sections for an entity prototype.
            category = None
            for cat, prototypes in dump.items():
                if isinstance(prototypes, dict) and name in prototypes:
                    proto = prototypes[name]
                    if isinstance(proto, dict) and "collision_box" in proto and proto.get("type"):
                        category = cat
                        break
            if category is None:
                raise RuntimeError(f"Entity prototype not found or wrong mod set: {name}")
        proto = dump[category][name]
        entities[name] = extract_entity(name, proto)

    recipes, _ = extract_recipes(dump, contract)
    catalog = {
        "metadata": {
            "factorio_version": contract["factorio_version"],
            "extracted_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "base_only": True,
            "mods_enabled": ["base"],
            "disabled_official_mods": list(contract["mods_policy"]["disabled_official_mods"]),
            "source_dump": "data/raw/data-raw-dump.json",
        },
        "entities": entities,
        "modules": extract_modules(dump),
        "recipes": recipes,
        "research_bonuses": extract_research_bonuses(dump),
        "items": extract_items(dump, contract, recipes),
    }
    return catalog


def verify_catalog(catalog: dict, contract: dict) -> None:
    assert catalog["metadata"]["factorio_version"] == "2.1.25"
    assert catalog["metadata"]["base_only"] is True

    entities = catalog["entities"]
    expected_entities = set(
        contract["technology_constraints"]["allowed_production_entities"]
        + contract["technology_constraints"]["allowed_power_entities"]
        + contract["technology_constraints"]["allowed_transport_entities"]
    )
    assert expected_entities <= set(entities), sorted(expected_entities - set(entities))
    assert len(entities) == len(expected_entities)

    for name, entity in entities.items():
        assert entity["entity_type"], name
        assert entity["collision_box"] is not None, name
        assert isinstance(entity["tile_width"], int) and entity["tile_width"] >= 0, name
        assert isinstance(entity["tile_height"], int) and entity["tile_height"] >= 0, name
        assert isinstance(entity["energy_usage_kw"], (int, float)), name
        assert isinstance(entity["drain_kw"], (int, float)), name
        assert isinstance(entity["module_slots"], int), name
        assert isinstance(entity["allowed_effects"], list), name
        assert isinstance(entity["fluid_boxes"], list), name

    # Production / power constants.
    assert entities["assembling-machine-3"]["crafting_speed"] == 1.25
    assert entities["assembling-machine-3"]["energy_usage_kw"] == 375
    assert entities["assembling-machine-3"]["tile_width"] == 3
    assert entities["assembling-machine-3"]["tile_height"] == 3
    assert entities["assembling-machine-3"]["module_slots"] == 4
    assert entities["chemical-plant"]["energy_usage_kw"] == 210
    assert entities["chemical-plant"]["crafting_speed"] == 1
    assert entities["oil-refinery"]["energy_usage_kw"] == 420
    assert entities["oil-refinery"]["tile_width"] == 5
    assert entities["oil-refinery"]["tile_height"] == 5
    assert len(entities["oil-refinery"]["fluid_boxes"]) == 5
    assert entities["electric-furnace"]["crafting_speed"] == 2
    assert entities["electric-furnace"]["energy_usage_kw"] == 180
    assert entities["lab"]["energy_usage_kw"] == 60
    assert entities["lab"]["module_slots"] == 2

    beacon = entities["beacon"]
    assert beacon["energy_usage_kw"] == 480
    assert beacon["supply_area_distance"] == 3
    assert beacon["distribution_effectivity"] == 1.5
    assert len(beacon["profile"]) == 100
    assert beacon["profile"][0] == 1.0
    assert abs(beacon["profile"][-1] - 0.1) < 1e-12
    assert beacon["module_slots"] == 2

    substation = entities["substation"]
    assert substation["supply_area_distance"] == 9
    assert substation["maximum_wire_distance"] == 18

    roboport = entities["roboport"]
    assert roboport["logistics_radius"] == 25
    assert roboport["construction_radius"] == 55
    assert len(roboport["charging_offsets"]) == 4
    assert roboport["charging_energy_kw"] == 500
    assert roboport["recharge_minimum_kj"] == 40000
    assert roboport["energy_usage_kw"] == 50
    assert roboport["robot_slots_count"] == 7

    # Belts, inserters, wagons, chests.
    for name, expected_speed, expected_items in [
        ("transport-belt", 0.03125, 15),
        ("fast-transport-belt", 0.0625, 30),
        ("express-transport-belt", 0.09375, 45),
    ]:
        assert entities[name]["speed"] == expected_speed
        assert entities[name]["items_per_second"] == expected_items
        assert entities[name]["items_per_second_per_lane"] == expected_items / 2

    for name, expected_distance in [
        ("underground-belt", 5),
        ("fast-underground-belt", 7),
        ("express-underground-belt", 9),
    ]:
        assert entities[name]["max_distance"] == expected_distance

    for name in ("inserter", "fast-inserter", "long-handed-inserter", "bulk-inserter"):
        inserter = entities[name]
        assert inserter["extension_speed"] > 0
        assert inserter["rotation_speed"] > 0
        assert inserter["base_stack_size"] == 1
    assert entities["bulk-inserter"]["bulk"] is True
    assert entities["bulk-inserter"]["extension_speed"] == 0.1
    assert entities["bulk-inserter"]["rotation_speed"] == 0.04
    assert entities["long-handed-inserter"]["hand_size"] == 1.5

    assert entities["cargo-wagon"]["inventory_size"] == 40
    assert entities["locomotive"]["max_power_kw"] == 600
    for name, expected_size in [
        ("wooden-chest", 16),
        ("iron-chest", 32),
        ("steel-chest", 48),
        ("passive-provider-chest", 48),
        ("active-provider-chest", 48),
        ("requester-chest", 48),
        ("buffer-chest", 48),
        ("storage-chest", 48),
    ]:
        assert entities[name]["inventory_size"] == expected_size
    assert entities["logistic-robot"]["max_payload_size"] == 1
    assert entities["logistic-robot"]["speed"] == 0.05

    # Modules.
    modules = catalog["modules"]
    for name in REQUIRED_MODULES:
        assert name in modules
        mod = modules[name]
        assert mod["stack_size"] == 50
        assert isinstance(mod["effect"], dict) and mod["effect"]
    assert modules["productivity-module-2"]["productivity"] == 0.06
    assert modules["productivity-module-2"]["consumption"] == 0.6
    assert modules["productivity-module-2"]["pollution"] == 0.07
    assert modules["productivity-module-2"]["speed"] == -0.1
    assert modules["speed-module-2"]["speed"] == 0.3
    assert modules["speed-module-2"]["consumption"] == 0.6
    assert modules["efficiency-module-2"]["consumption"] == -0.4

    # Recipes.
    recipes = catalog["recipes"]
    required_recipes = {
        "automation-science-pack",
        "logistic-science-pack",
        "military-science-pack",
        "chemical-science-pack",
        "production-science-pack",
        "utility-science-pack",
        "basic-oil-processing",
        "advanced-oil-processing",
        "heavy-oil-cracking",
        "light-oil-cracking",
        "solid-fuel-from-heavy-oil",
        "solid-fuel-from-light-oil",
        "solid-fuel-from-petroleum-gas",
        "plastic-bar",
        "sulfur",
        "sulfuric-acid",
        "lubricant",
        "battery",
        "engine-unit",
        "electric-engine-unit",
        "flying-robot-frame",
        "rail",
        "stone-brick",
        "grenade",
        "stone-wall",
        "piercing-rounds-magazine",
        "electric-furnace",
        "productivity-module",
        "low-density-structure",
        "processing-unit",
        "electronic-circuit",
        "advanced-circuit",
        "iron-gear-wheel",
        "copper-cable",
        "iron-stick",
        "firearm-magazine",
        "pipe",
        "inserter",
        "transport-belt",
        "productivity-module-2",
        "speed-module-2",
        "efficiency-module-2",
    }
    assert required_recipes <= set(recipes), sorted(required_recipes - set(recipes))
    for name, recipe in recipes.items():
        assert recipe["category"], name
        assert recipe["energy_required"] > 0, name
        assert recipe["ingredients"], name
        assert recipe["results"], name
        assert isinstance(recipe["allow_productivity"], bool), name
        for ing in recipe["ingredients"]:
            assert set(ing) >= {"name", "amount", "type"}, (name, ing)
            assert ing["amount"] > 0, (name, ing)
        for res in recipe["results"]:
            assert set(res) >= {"name", "amount", "probability", "type"}, (name, res)
            assert res["amount"] > 0 and 0 < res["probability"] <= 1, (name, res)
    assert recipes["automation-science-pack"]["allow_productivity"] is True
    assert recipes["productivity-module"]["allow_productivity"] is False
    assert recipes["engine-unit"]["category"] == "advanced-crafting"
    assert recipes["basic-oil-processing"]["category"] == "oil-processing"
    assert recipes["basic-oil-processing"]["energy_required"] == 5
    assert recipes["electronic-circuit"]["energy_required"] == 0.5

    # Oil numbers.
    adv = {r["name"]: r["amount"] for r in recipes["advanced-oil-processing"]["results"]}
    assert adv == {"heavy-oil": 25, "light-oil": 45, "petroleum-gas": 55}
    basic = {r["name"]: r["amount"] for r in recipes["basic-oil-processing"]["results"]}
    assert basic == {"petroleum-gas": 45}
    assert recipes["heavy-oil-cracking"]["ingredients"][1]["amount"] == 40
    assert recipes["heavy-oil-cracking"]["results"][0]["amount"] == 30
    assert recipes["light-oil-cracking"]["ingredients"][1]["amount"] == 30
    assert recipes["light-oil-cracking"]["results"][0]["amount"] == 20
    assert recipes["solid-fuel-from-heavy-oil"]["ingredients"][0]["amount"] == 20
    assert recipes["solid-fuel-from-light-oil"]["ingredients"][0]["amount"] == 10
    assert recipes["solid-fuel-from-petroleum-gas"]["ingredients"][0]["amount"] == 20
    assert recipes["lubricant"]["ingredients"][0]["amount"] == 10
    assert recipes["lubricant"]["results"][0]["amount"] == 10

    # Research bonuses.
    research = catalog["research_bonuses"]
    assert len(research["laboratory-speed"]["per_level"]) == 6
    assert research["laboratory-speed"]["total_modifier"] == 2.5
    assert research["laboratory-speed"]["effective_multiplier"] == 3.5
    assert research["laboratory-speed"]["effective_researching_speed"] == 3.5

    ins = research["inserter-capacity-bonus"]
    assert len(ins["per_level"]) == 7
    assert ins["total_bulk_inserter_capacity_bonus"] == 11
    assert ins["total_inserter_stack_size_bonus"] == 2
    assert ins["derived"]["non_bulk_stack_size"] == 3
    assert ins["derived"]["bulk_stack_size"] == 12

    assert len(research["worker-robots-storage"]["per_level"]) == 3
    assert research["worker-robots-storage"]["total_modifier"] == 3
    assert research["worker-robots-storage"]["effective_cargo"] == 4

    assert len(research["worker-robots-speed"]["per_level"]) == 5
    assert research["worker-robots-speed"]["total_modifier"] == 2.4
    assert abs(research["worker-robots-speed"]["effective_speed"] - 0.17) < 1e-9
    assert abs(research["worker-robots-speed"]["effective_speed_tiles_per_second"] - 10.2) < 1e-9

    assert len(research["braking-force"]["per_level"]) == 7
    assert research["braking-force"]["total_modifier"] == 1
    assert research["braking-force"]["effective_multiplier"] == 2
    assert research["braking-force"]["effective_locomotive_braking_force"] == 20
    assert research["laboratory-productivity"]["total_modifier"] == 0

    # Items.
    items = catalog["items"]
    for name, expected in [
        ("iron-plate", 100),
        ("copper-plate", 100),
        ("steel-plate", 100),
        ("coal", 50),
        ("stone", 50),
        ("automation-science-pack", 200),
        ("logistic-science-pack", 200),
        ("military-science-pack", 200),
        ("chemical-science-pack", 200),
        ("production-science-pack", 200),
        ("utility-science-pack", 200),
        ("space-science-pack", 2000),
        ("electronic-circuit", 200),
        ("advanced-circuit", 200),
        ("processing-unit", 100),
        ("low-density-structure", 50),
        ("plastic-bar", 100),
        ("sulfur", 50),
        ("battery", 200),
        ("engine-unit", 50),
        ("electric-engine-unit", 50),
        ("flying-robot-frame", 50),
        ("stone-brick", 100),
        ("stone-wall", 100),
        ("grenade", 100),
        ("piercing-rounds-magazine", 100),
        ("electric-furnace", 50),
        ("productivity-module", 50),
        ("rail", 100),
        ("transport-belt", 100),
        ("inserter", 50),
        ("pipe", 100),
        ("productivity-module-2", 50),
        ("speed-module-2", 50),
        ("efficiency-module-2", 50),
    ]:
        assert items.get(name) == expected, (name, items.get(name), expected)
    assert all(isinstance(size, int) and size > 0 for size in items.values())


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reuse-dump",
        action="store_true",
        help="Parse the existing data/raw/data-raw-dump.json without rerunning Factorio",
    )
    args = parser.parse_args()

    contract = json.loads(CONTRACT_PATH.read_text(encoding="utf-8"))
    run_factorio_dump(contract, reuse_dump=args.reuse_dump)
    dump = json.loads(RAW_DUMP_PATH.read_text(encoding="utf-8"))
    catalog = build_catalog(contract, dump)
    verify_catalog(catalog, contract)

    CATALOG_PATH.parent.mkdir(parents=True, exist_ok=True)
    with CATALOG_PATH.open("w", encoding="utf-8") as handle:
        json.dump(catalog, handle, indent=2, ensure_ascii=False)
        handle.write("\n")

    print(f"Wrote {CATALOG_PATH.relative_to(ROOT)}")
    print(f"  entities: {len(catalog['entities'])}")
    print(f"  modules: {len(catalog['modules'])}")
    print(f"  recipes: {len(catalog['recipes'])}")
    print(f"  research bonuses: {len(catalog['research_bonuses'])}")
    print(f"  items: {len(catalog['items'])}")
    beacon = catalog["entities"]["beacon"]
    print(
        "  beacon profile: "
        f"{len(beacon['profile'])} entries, "
        f"{beacon['profile'][0]} -> {beacon['profile'][-1]}, "
        f"distribution_effectivity={beacon['distribution_effectivity']}"
    )
    print(
        "  lab speed: "
        f"x{catalog['research_bonuses']['laboratory-speed']['effective_multiplier']} "
        f"(+{catalog['research_bonuses']['laboratory-speed']['total_modifier']} bonus)"
    )
    ins = catalog["research_bonuses"]["inserter-capacity-bonus"]
    print(
        "  inserter stacks: "
        f"non-bulk={ins['derived']['non_bulk_stack_size']}, "
        f"bulk={ins['derived']['bulk_stack_size']}"
    )
    storage = catalog["research_bonuses"]["worker-robots-storage"]
    speed = catalog["research_bonuses"]["worker-robots-speed"]
    print(
        "  logistic bot: "
        f"speed={speed['effective_speed']} tiles/tick "
        f"({speed['effective_speed_tiles_per_second']} tiles/s), "
        f"cargo={storage['effective_cargo']}"
    )
    print("Assertions passed.")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:  # noqa: BLE001 - CLI error surface
        print(f"ERROR: {exc}", file=sys.stderr)
        raise
