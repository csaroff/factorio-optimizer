#!/usr/bin/env python3
"""Headless Factorio 2.1.25 benchmark harness for factorio-opt-bench.

Library API:
    measure_idle_baseline(...)
    benchmark_blueprint(blueprint_string_or_dict, config=None, ...)
    run_smoke_test(...)

CLI:
    python3 harness/runner.py idle
    python3 harness/runner.py benchmark <blueprint_file> [--config config.json]
    python3 harness/runner.py smoke
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
SPEC_PATH = ROOT / "spec" / "benchmark_contract.json"
MOD_SRC = ROOT / "harness" / "factorio_mod" / "factorio-opt-bench"
RUNTIME = ROOT / "harness" / "runtime" / "bench"
CONFIG_DIR = RUNTIME / "config"
WRITE_DIR = RUNTIME / "write"
MODS_DIR = RUNTIME / "mods"
SAVES_DIR = WRITE_DIR / "saves"
SCRIPT_OUTPUT = WRITE_DIR / "script-output"
CACHE_DIR = RUNTIME / "cache"
CATALOG_PATH = ROOT / "data" / "catalog.json"
SCENARIO_NAME = "factorio-opt-bench/bench"
MOD_NAME = "factorio-opt-bench"
SERVER_SETTINGS = RUNTIME / "server-settings.json"

# Defaults from the contract / benchmark shape.
DEFAULT_GRID = (2, 2)
DEFAULT_WARMUP_TICKS = 3600
DEFAULT_MEASURE_TICKS = 3600
DEFAULT_IDLE_TICKS = 1000
DEFAULT_IDLE_RUNS = 3
DEFAULT_BENCHMARK_TICKS = 1000
DEFAULT_BENCHMARK_RUNS = 2

RAIL_ENTITIES = frozenset({
    "straight-rail",
    "curved-rail-a",
    "curved-rail-b",
    "half-diagonal-rail",
    "train-stop",
    "rail-signal",
    "rail-chain-signal",
    "locomotive",
    "cargo-wagon",
})

SCIENCE_PACKS_CONSUMED = [
    "automation-science-pack",
    "logistic-science-pack",
    "military-science-pack",
    "chemical-science-pack",
    "production-science-pack",
    "utility-science-pack",
    "space-science-pack",
]
SCIENCE_PACKS_PRODUCED = SCIENCE_PACKS_CONSUMED[:6]
TRAIN_INPUTS = [
    "iron-plate",
    "copper-plate",
    "steel-plate",
    "coal",
    "stone",
    "space-science-pack",
]


def _load_contract() -> dict[str, Any]:
    with open(SPEC_PATH, "r", encoding="utf-8") as f:
        return json.load(f)


CONTRACT = _load_contract()
FACTORIO_BINARY = Path(CONTRACT["factorio_binary"])
FACTORIO_VERSION = str(CONTRACT.get("factorio_version", "2.1.25"))


# ---------------------------------------------------------------------------
# Runtime isolation
# ---------------------------------------------------------------------------


def _write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def ensure_runtime() -> None:
    """Create isolated config/write/mod directories for the benchmark."""
    for d in (CONFIG_DIR, WRITE_DIR, MODS_DIR, SAVES_DIR, SCRIPT_OUTPUT, CACHE_DIR):
        d.mkdir(parents=True, exist_ok=True)

    config_ini = CONFIG_DIR / "config.ini"
    _write_text(
        config_ini,
        "; isolated config for factorio benchmark harness\n"
        "[path]\n"
        "read-data=__PATH__system-read-data__\n"
        f"write-data={WRITE_DIR}\n\n"
        "[general]\n"
        "locale=en\n",
    )
    # Keep a copy in the standard config location for our launched processes.
    _write_text(RUNTIME / "config.ini", config_ini.read_text(encoding="utf-8"))

    mod_list = {
        "mods": [
            {"name": "base", "enabled": True},
            {"name": "elevated-rails", "enabled": False},
            {"name": "quality", "enabled": False},
            {"name": "recycler", "enabled": False},
            {"name": "space-age", "enabled": False},
            {"name": MOD_NAME, "enabled": True},
        ]
    }
    _write_text(MODS_DIR / "mod-list.json", json.dumps(mod_list, indent=2) + "\n")

    mod_target = MODS_DIR / MOD_NAME
    if not mod_target.exists():
        shutil.copytree(MOD_SRC, mod_target)

    _write_text(
        SERVER_SETTINGS,
        json.dumps(
            {
                "name": "fopt-bench",
                "description": "headless benchmark",
                "tags": [],
                "max_players": 0,
                "auto_pause": False,
                "auto_pause_when_players_connect": False,
                "visibility": {"public": False, "lan": False},
                "username": "",
                "password": "",
                "token": "",
                "game_password": "",
                "require_user_verification": False,
                "max_upload_in_kilobytes_per_second": 0,
                "max_upload_slots": 0,
                "minimum_latency_in_ticks": 0,
                "ignore_player_limit_for_returning_players": False,
                "allow_commands": "admins-only",
                "autosave_interval": 0,
                "autosave_slots": 0,
                "afk_autokick_interval": 0,
                "only_admins_can_pause_the_game": False,
                "autosave_only_on_server": True,
                "non_blocking_saving": False,
                "minimum_segment_size": 25,
                "minimum_segment_size_peer_count": 20,
                "maximum_segment_size": 100,
                "maximum_segment_size_peer_count": 10,
            },
            indent=2,
        )
        + "\n",
    )


def _free_udp_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    finally:
        s.close()
    return int(port)


def _mod_hash() -> str:
    h = hashlib.sha256()
    for path in sorted(MOD_SRC.rglob("*")):
        if path.is_file():
            rel = path.relative_to(MOD_SRC).as_posix().encode()
            h.update(rel)
            h.update(b"\0")
            h.update(path.read_bytes())
    h.update(FACTORIO_VERSION.encode())
    return h.hexdigest()


def _version_signature() -> dict[str, Any]:
    binary_stat = None
    try:
        st = FACTORIO_BINARY.stat()
        binary_stat = {"size": st.st_size, "mtime_ns": st.st_mtime_ns}
    except OSError:
        pass
    runner_hash = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()[:16]
    contract_hash = hashlib.sha256(SPEC_PATH.read_bytes()).hexdigest()[:16]
    return {
        "factorio_version": FACTORIO_VERSION,
        "factorio_binary": str(FACTORIO_BINARY),
        "binary_stat": binary_stat,
        "mod_hash": _mod_hash(),
        "runner_hash": runner_hash,
        "contract_hash": contract_hash,
    }


# ---------------------------------------------------------------------------
# Blueprint helpers
# ---------------------------------------------------------------------------


def decode_blueprint_string(blueprint: str | dict[str, Any]) -> dict[str, Any]:
    """Decode Factorio's '0' + base64(zlib(json)) blueprint wire format."""
    if isinstance(blueprint, dict):
        return blueprint
    if not isinstance(blueprint, str):
        raise TypeError("blueprint must be a string or dict")
    s = "".join(blueprint.split())
    if not s:
        raise ValueError("empty blueprint string")
    if s[0] == "0":
        payload = s[1:]
    else:
        payload = s
    raw = base64.b64decode(payload)
    try:
        text = zlib.decompress(raw).decode("utf-8")
    except zlib.error:
        # Be tolerant of raw deflate streams.
        text = zlib.decompress(raw, -zlib.MAX_WBITS).decode("utf-8")
    return json.loads(text)


def encode_blueprint_string(blueprint: dict[str, Any]) -> str:
    raw = json.dumps(blueprint, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return "0" + base64.b64encode(zlib.compress(raw, 9)).decode("ascii")


def extract_blueprint(decoded: dict[str, Any]) -> dict[str, Any]:
    if "blueprint" in decoded:
        return decoded["blueprint"]
    if "blueprint_book" in decoded:
        book = decoded["blueprint_book"]
        items = book.get("blueprints", [])
        idx = int(book.get("active_index", 0) or 0)
        for item in items:
            if isinstance(item, dict) and item.get("index") == idx and "blueprint" in item:
                return item["blueprint"]
        if 0 <= idx < len(items):
            item = items[idx]
            if "blueprint" in item:
                return item["blueprint"]
        for item in items:
            if "blueprint" in item:
                return item["blueprint"]
        raise ValueError("blueprint book has no blueprint")
    if "entities" in decoded:
        return decoded
    raise ValueError("decoded object is not a blueprint or blueprint book")


def _load_catalog_entities() -> dict[str, dict[str, Any]]:
    try:
        with open(CATALOG_PATH, "r", encoding="utf-8") as f:
            catalog = json.load(f)
        return catalog.get("entities", {})
    except Exception:
        return {}


def _blueprint_extents(blueprint: dict[str, Any]) -> tuple[float, float, float, float]:
    cats = _load_catalog_entities()
    entities = blueprint.get("entities", [])
    min_x = min_y = float("inf")
    max_x = max_y = float("-inf")
    for e in entities:
        pos = e.get("position") or {}
        x = float(pos.get("x", 0.0))
        y = float(pos.get("y", 0.0))
        name = e.get("name")
        info = cats.get(name) or {}
        tw = info.get("tile_width") or 1
        th = info.get("tile_height") or 1
        direction = int(e.get("direction", 0) or 0)
        # 16-way directions; 4 and 12 are 90-degree rotations of the base
        # footprint for rectangular entities (e.g. splitters).
        if tw != th and direction in (4, 6, 12, 14):
            tw, th = th, tw
        min_x = min(min_x, x - tw / 2.0)
        max_x = max(max_x, x + tw / 2.0)
        min_y = min(min_y, y - th / 2.0)
        max_y = max(max_y, y + th / 2.0)
    if min_x == float("inf"):
        return 0.0, 0.0, 0.0, 0.0
    return min_x, min_y, max_x, max_y


def normalize_config(
    blueprint: dict[str, Any] | None,
    config: dict[str, Any] | None = None,
) -> dict[str, Any]:
    cfg = dict(config or {})

    grid = cfg.get("grid")
    if isinstance(grid, (list, tuple)) and len(grid) >= 2:
        gx, gy = int(grid[0]), int(grid[1])
    elif isinstance(grid, dict):
        gx = int(grid.get("x", grid.get("width", DEFAULT_GRID[0])))
        gy = int(grid.get("y", grid.get("height", DEFAULT_GRID[1])))
    else:
        gx = int(cfg.get("grid_x", cfg.get("tiles_x", cfg.get("tile_x", DEFAULT_GRID[0]))))
        gy = int(cfg.get("grid_y", cfg.get("tiles_y", cfg.get("tile_y", DEFAULT_GRID[1]))))
    gx = max(1, gx)
    gy = max(1, gy)

    stamp = cfg.get("stamp")
    if isinstance(stamp, (list, tuple)) and len(stamp) >= 2:
        sw, sh = int(stamp[0]), int(stamp[1])
    elif isinstance(stamp, dict):
        sw, sh = int(stamp.get("width", 0)), int(stamp.get("height", 0))
    else:
        sw = int(cfg.get("stamp_width", cfg.get("width", 0)) or 0)
        sh = int(cfg.get("stamp_height", cfg.get("height", 0)) or 0)

    shift_x = float(cfg.get("shift_x", 0.0) or 0.0)
    shift_y = float(cfg.get("shift_y", 0.0) or 0.0)

    if blueprint is not None:
        snap = blueprint.get("snap-to-grid") or blueprint.get("snap_to_grid")
        snap_w = snap_h = None
        if isinstance(snap, dict) and "x" in snap and "y" in snap:
            snap_w = int(snap["x"])
            snap_h = int(snap["y"])
            if snap_w <= 0 or snap_h <= 0:
                raise ValueError(f"invalid snap-to-grid dimensions: {snap_w}x{snap_h}")

        if snap_w is not None and snap_h is not None:
            if sw > 0 and sw != snap_w:
                raise ValueError(
                    f"stamp_width override ({sw}) conflicts with blueprint snap-to-grid width ({snap_w})"
                )
            if sh > 0 and sh != snap_h:
                raise ValueError(
                    f"stamp_height override ({sh}) conflicts with blueprint snap-to-grid height ({snap_h})"
                )
            sw, sh = snap_w, snap_h

        entities = blueprint.get("entities") or []
        min_x, min_y, max_x, max_y = _blueprint_extents(blueprint)
        if entities:
            if min_x < -1e-6 and "shift_x" not in cfg:
                shift_x = -min_x
            if min_y < -1e-6 and "shift_y" not in cfg:
                shift_y = -min_y
            if sw <= 0:
                sw = max(1, int(math.ceil(max_x + shift_x)))
            if sh <= 0:
                sh = max(1, int(math.ceil(max_y + shift_y)))
            # Fail closed if any entity footprint extends outside [0, sw] x [0, sh].
            if (
                min_x + shift_x < -1e-6
                or min_y + shift_y < -1e-6
                or max_x + shift_x > sw + 1e-6
                or max_y + shift_y > sh + 1e-6
            ):
                raise ValueError(
                    f"blueprint entity extents [{min_x + shift_x:.2f}..{max_x + shift_x:.2f}, "
                    f"{min_y + shift_y:.2f}..{max_y + shift_y:.2f}] exceed stamp bounds {sw}x{sh}"
                )
        else:
            sw = sw or 16
            sh = sh or 16

        has_rail = any(e.get("name") in RAIL_ENTITIES for e in entities)
        if has_rail:
            if gx > 1 and sw % 2 != 0:
                raise ValueError(f"rail blueprint requires even stamp_width for grid_x={gx}, got {sw}")
            if gy > 1 and sh % 2 != 0:
                raise ValueError(f"rail blueprint requires even stamp_height for grid_y={gy}, got {sh}")
    else:
        sw = sw or 16
        sh = sh or 16
    sw = max(1, sw)
    sh = max(1, sh)

    raw_warmup = cfg.get("warmup_ticks")
    if raw_warmup is None:
        raw_warmup = cfg.get("warmup")
    if raw_warmup is None:
        raw_warmup = DEFAULT_WARMUP_TICKS
    warmup = max(0, int(raw_warmup))

    raw_measure = cfg.get("measure_ticks")
    if raw_measure is None:
        raw_measure = cfg.get("measure")
    if raw_measure is None:
        raw_measure = DEFAULT_MEASURE_TICKS
    measure = max(1, int(raw_measure))

    out = dict(cfg)
    out.update(
        {
            "grid_x": gx,
            "grid_y": gy,
            "grid": [gx, gy],
            "stamp_width": sw,
            "stamp_height": sh,
            "shift_x": shift_x,
            "shift_y": shift_y,
            "warmup_ticks": warmup,
            "measure_ticks": measure,
        }
    )
    return out


# ---------------------------------------------------------------------------
# Factorio process control
# ---------------------------------------------------------------------------



def _install_runtime_mod(request: dict[str, Any]) -> None:
    """Copy the mod into the isolated mod dir and inline the request JSON.

    Factorio's --test-arg is only exposed to --test-scenario, not to
    --start-server-load-scenario, so the request is injected as a Lua global
    into the runtime copy of control.lua (source files stay clean).
    """
    target = MODS_DIR / MOD_NAME
    if target.exists() or target.is_symlink():
        if target.is_symlink():
            target.unlink()
        elif target.is_dir():
            shutil.rmtree(target)
        else:
            target.unlink()
    shutil.copytree(MOD_SRC, target)
    control = target / "scenarios" / "bench" / "control.lua"
    source = control.read_text(encoding="utf-8")
    payload = json.dumps(request, separators=(",", ":"), ensure_ascii=False)
    eq = "=" * 8
    while f"]{eq}]" in payload:
        eq += "="
    injected = f"BENCH_REQUEST_JSON = [{eq}[{payload}]{eq}]\n" + source
    control.write_text(injected, encoding="utf-8")


def _scenario_request(
    request: dict[str, Any],
) -> tuple[dict[str, Any], str]:
    result_filename = f"result_{secrets.token_hex(8)}.json"
    req = dict(request)
    req["result_filename"] = result_filename
    return req, result_filename


def _run_scenario(
    request: dict[str, Any],
    *,
    timeout: float = 240.0,
    wait_for_save: bool = False,
) -> dict[str, Any]:
    """Run the bench scenario in a dedicated headless server and return its JSON."""
    ensure_runtime()
    req, result_filename = _scenario_request(request)
    _install_runtime_mod(req)
    result_path = SCRIPT_OUTPUT / result_filename
    if result_path.exists():
        result_path.unlink()

    save_name = req.get("save_name")
    save_path = SAVES_DIR / f"{save_name}.zip" if save_name else None
    if save_path and save_path.exists():
        save_path.unlink()

    port = _free_udp_port()
    cmd = [
        str(FACTORIO_BINARY),
        "--config",
        str(CONFIG_DIR / "config.ini"),
        "--mod-directory",
        str(MODS_DIR),
        "--server-settings",
        str(SERVER_SETTINGS),
        "--start-server-load-scenario",
        SCENARIO_NAME,
        "--port",
        str(port),
    ]
    out_file = tempfile.TemporaryFile(mode="w+", encoding="utf-8", errors="replace")
    proc = subprocess.Popen(
        cmd,
        stdout=out_file,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        cwd=str(ROOT),
    )
    deadline = time.monotonic() + timeout
    result_data: dict[str, Any] | None = None
    try:
        while time.monotonic() < deadline:
            if result_path.exists():
                try:
                    text = result_path.read_text(encoding="utf-8")
                    if text.strip():
                        result_data = json.loads(text)
                        break
                except (OSError, json.JSONDecodeError):
                    pass
            if proc.poll() is not None:
                # Allow one final read in case the process exited just after writing.
                if result_path.exists():
                    try:
                        result_data = json.loads(result_path.read_text(encoding="utf-8"))
                    except Exception:
                        pass
                break
            time.sleep(0.025)

        if result_data is None:
            out_file.flush()
            out_file.seek(0)
            log_tail = out_file.read()[-6000:]
            raise RuntimeError(
                f"Factorio scenario did not produce a result (exit={proc.poll()}); "
                f"output tail:\n{log_tail}"
            )

        if wait_for_save and save_path is not None:
            # Wait for server_save to finish writing before signalling the process.
            last_size = -1
            stable_for = 0.0
            stable_since = time.monotonic()
            while time.monotonic() < deadline:
                if save_path.exists():
                    size = save_path.stat().st_size
                    if size != last_size or size == 0:
                        last_size = size
                        stable_since = time.monotonic()
                    elif time.monotonic() - stable_since >= 0.15 and size > 0:
                        break
                elif proc.poll() is not None:
                    raise RuntimeError("Factorio exited before writing requested save")
                time.sleep(0.02)
            if not save_path.exists():
                raise RuntimeError("Timed out waiting for stamped/idle save")

        if not result_data.get("ok", False) and "error" in result_data and "measurement" not in result_data:
            raise RuntimeError(f"Factorio scenario reported error: {result_data.get('error')}")
        return result_data
    finally:
        # Gracefully stop the server; it may do a small shutdown save, so give it
        # a moment before escalating.
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                try:
                    proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
        out_file.close()
        if result_path.exists():
            try:
                result_path.unlink()
            except OSError:
                pass


def _run_benchmark(
    save_path: Path,
    *,
    ticks: int = DEFAULT_BENCHMARK_TICKS,
    runs: int = DEFAULT_BENCHMARK_RUNS,
) -> dict[str, Any]:
    ensure_runtime()
    ticks = max(1, int(ticks))
    runs = max(1, int(runs))
    cmd = [
        str(FACTORIO_BINARY),
        "--config",
        str(CONFIG_DIR / "config.ini"),
        "--mod-directory",
        str(MODS_DIR),
        "--benchmark",
        str(save_path),
        "--benchmark-ticks",
        str(ticks),
        "--benchmark-runs",
        str(runs),
        "--benchmark-sanitize",
    ]
    proc = subprocess.run(
        cmd,
        cwd=str(ROOT),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        timeout=max(120.0, 60.0 + runs * ticks * 0.1),
    )
    output = proc.stdout or ""
    if proc.returncode != 0:
        raise RuntimeError(
            f"Factorio benchmark failed (exit={proc.returncode}):\n{output[-4000:]}"
        )
    # Example: "  Performed 100 updates in 12.129 ms"
    pattern = re.compile(r"Performed\s+(\d+)\s+updates\s+in\s+([0-9]+(?:\.[0-9]+)?)\s*ms")
    per_run_ms = []
    updates = ticks
    for match in pattern.finditer(output):
        updates = int(match.group(1))
        elapsed_ms = float(match.group(2))
        per_run_ms.append(elapsed_ms / max(1, updates))
    if not per_run_ms:
        raise RuntimeError(f"Could not parse Factorio benchmark output:\n{output[-4000:]}")
    if len(per_run_ms) != runs or updates != ticks:
        raise RuntimeError(
            f"Factorio benchmark mismatch: expected {runs} runs x {ticks} ticks, "
            f"observed {len(per_run_ms)} runs x {updates} ticks"
        )
    avg = sum(per_run_ms) / len(per_run_ms)
    return {
        "ms_per_tick": avg,
        "ms_per_tick_runs": per_run_ms,
        "updates_per_run": updates,
        "requested_ticks": ticks,
        "requested_runs": runs,
        "runs_observed": len(per_run_ms),
    }


def _cache_path(prefix: str, key: str) -> Path:
    return CACHE_DIR / f"{prefix}_{key[:24]}.json"


def _read_cache(path: Path) -> dict[str, Any] | None:
    try:
        if path.exists():
            with open(path, "r", encoding="utf-8") as f:
                return json.load(f)
    except Exception:
        return None
    return None


def _write_cache(path: Path, data: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True), encoding="utf-8")
    tmp.replace(path)


# ---------------------------------------------------------------------------
# Public library API
# ---------------------------------------------------------------------------


def measure_idle_baseline(
    *,
    ticks: int = DEFAULT_IDLE_TICKS,
    runs: int = DEFAULT_IDLE_RUNS,
    use_cache: bool = True,
    force: bool = False,
    timeout: float = 180.0,
) -> dict[str, Any]:
    """Generate an empty-map benchmark save and measure idle ms/tick."""
    ensure_runtime()
    sig = _version_signature()
    key_material = json.dumps(
        {"sig": sig, "ticks": int(ticks), "runs": int(runs)}, sort_keys=True
    )
    key = hashlib.sha256(key_material.encode()).hexdigest()
    cache_path = _cache_path("idle", key)
    if use_cache and not force:
        cached = _read_cache(cache_path)
        if cached is not None:
            cached["cached"] = True
            return cached

    save_name = "bench_idle"
    request = {
        "mode": "save_idle",
        "save_name": save_name,
        "config": {"stamp_width": 16, "stamp_height": 16, "grid": [1, 1]},
    }
    scenario_result = _run_scenario(request, timeout=timeout, wait_for_save=True)
    save_path = SAVES_DIR / f"{save_name}.zip"
    if not save_path.exists():
        raise RuntimeError(f"idle save missing: {save_path}")
    bench = _run_benchmark(save_path, ticks=ticks, runs=runs)
    result = {
        "ok": True,
        "factorio_version": FACTORIO_VERSION,
        "idle_baseline": {
            **bench,
            "save_path": str(save_path),
        },
        "ms_per_tick": bench["ms_per_tick"],
        "scenario": scenario_result,
        "version_signature": sig,
    }
    if use_cache:
        _write_cache(cache_path, result)
    result["cached"] = False
    return result


def benchmark_blueprint(
    blueprint: str | dict[str, Any],
    config: dict[str, Any] | None = None,
    *,
    warmup_ticks: int | None = None,
    measure_ticks: int | None = None,
    grid: list[int] | tuple[int, int] | None = None,
    save_stamp: bool = True,
    benchmark_ups: bool = True,
    idle_ticks: int = DEFAULT_IDLE_TICKS,
    idle_runs: int = DEFAULT_IDLE_RUNS,
    benchmark_ticks: int = DEFAULT_BENCHMARK_TICKS,
    benchmark_runs: int = DEFAULT_BENCHMARK_RUNS,
    use_cache: bool = True,
    force: bool = False,
    timeout: float = 240.0,
) -> dict[str, Any]:
    """Stamp/decode a blueprint, run telemetry measurement, and optionally UPS timing.

    Results are cached by blueprint/config/version hash under harness/runtime/bench/cache.
    """
    ensure_runtime()
    decoded = decode_blueprint_string(blueprint)
    bp = extract_blueprint(decoded)
    cfg_in = dict(config or {})
    if warmup_ticks is not None:
        cfg_in["warmup_ticks"] = warmup_ticks
    if measure_ticks is not None:
        cfg_in["measure_ticks"] = measure_ticks
    if grid is not None:
        cfg_in["grid"] = list(grid)
    cfg = normalize_config(bp, cfg_in)

    # Respect timing overrides from config when caller left defaults.
    if "benchmark_ticks" in cfg and benchmark_ticks == DEFAULT_BENCHMARK_TICKS:
        benchmark_ticks = int(cfg["benchmark_ticks"])
    if "benchmark_runs" in cfg and benchmark_runs == DEFAULT_BENCHMARK_RUNS:
        benchmark_runs = int(cfg["benchmark_runs"])
    if "idle_ticks" in cfg and idle_ticks == DEFAULT_IDLE_TICKS:
        idle_ticks = int(cfg["idle_ticks"])
    if "idle_runs" in cfg and idle_runs == DEFAULT_IDLE_RUNS:
        idle_runs = int(cfg["idle_runs"])

    sig = _version_signature()
    bp_canon = json.dumps(bp, sort_keys=True, separators=(",", ":"))
    key_material = {
        "sig": sig,
        "blueprint_sha256": hashlib.sha256(bp_canon.encode()).hexdigest(),
        "config": cfg,
        "save_stamp": bool(save_stamp),
        "benchmark_ups": bool(benchmark_ups),
        "benchmark_ticks": int(benchmark_ticks) if benchmark_ups else None,
        "benchmark_runs": int(benchmark_runs) if benchmark_ups else None,
        "idle_ticks": int(idle_ticks) if benchmark_ups else None,
        "idle_runs": int(idle_runs) if benchmark_ups else None,
    }
    key_material["config"] = json.loads(json.dumps(cfg, sort_keys=True))
    key = hashlib.sha256(
        json.dumps(key_material, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()
    cache_path = _cache_path("blueprint", key)
    if use_cache and not force:
        cached = _read_cache(cache_path)
        if cached is not None:
            cached["cached"] = True
            return cached

    hash_short = key[:12]
    save_name = f"stamp_{hash_short}" if save_stamp else None
    request = {
        "mode": "measure",
        "blueprint": decoded,
        "config": cfg,
        "save_name": save_name,
    }
    scenario_result = _run_scenario(
        request,
        timeout=timeout,
        wait_for_save=bool(save_name),
    )

    setup_info = scenario_result.get("setup", {})
    setup_ok = bool(scenario_result.get("ok", False)) and bool(setup_info.get("ok", True))

    result: dict[str, Any] = {
        "ok": setup_ok,
        "factorio_version": FACTORIO_VERSION,
        "cache_key": key,
        "blueprint_sha256": key_material["blueprint_sha256"],
        "config": cfg,
        "grid": scenario_result.get("grid"),
        "measurement": scenario_result.get("measurement", {}),
        "setup": setup_info,
        "setup_errors": setup_info.get("errors", []),
        "scenario": scenario_result,
        "stamp_save": None,
        "ups": None,
        "version_signature": sig,
    }
    # Surface top-level convenience mirrors.
    meas = result["measurement"]
    result["sustained_spm"] = float(meas.get("sustained_spm", 0.0)) if setup_ok else 0.0
    result["min_consumed_science_spm"] = meas.get("min_consumed_science_spm", meas.get("min_science_pack_spm", 0.0))
    result["min_produced_science_spm"] = meas.get("min_produced_science_spm", 0.0)
    result["science_pack_spm"] = meas.get("science_pack_spm", {})
    result["science_consumed"] = meas.get("science_consumed", {})
    result["science_produced"] = meas.get("science_produced", {})
    result["power_mw"] = meas.get("power_mw", 0.0)
    result["entity_counts"] = meas.get("entity_counts", {})
    result["robots"] = meas.get("robots", {})
    result["produced"] = meas.get("produced", {})
    result["consumed"] = meas.get("consumed", {})

    if save_name:
        save_path = SAVES_DIR / f"{save_name}.zip"
        if save_path.exists():
            result["stamp_save"] = str(save_path)

    if setup_ok and benchmark_ups and save_name and result["stamp_save"]:
        idle = measure_idle_baseline(
            ticks=idle_ticks,
            runs=idle_runs,
            use_cache=use_cache,
            force=force,
            timeout=timeout,
        )
        stamped = _run_benchmark(save_path, ticks=benchmark_ticks, runs=benchmark_runs)
        idle_ms = float(idle["ms_per_tick"])
        stamped_ms = float(stamped["ms_per_tick"])
        incremental = max(0.0, stamped_ms - idle_ms)
        result["ups"] = {
            "idle_ms_per_tick": idle_ms,
            "stamped_ms_per_tick": stamped_ms,
            "incremental_ms_per_tick": incremental,
            "stamped": stamped,
            "idle_cache_key": idle.get("version_signature"),
        }
        result["incremental_ms_per_tick"] = incremental

    # Contract objective ratios (only when setup passed).
    area_tiles = (
        float(cfg["grid_x"])
        * float(cfg["grid_y"])
        * float(cfg["stamp_width"])
        * float(cfg["stamp_height"])
    )
    spm = float(result["sustained_spm"] or 0.0)
    objectives: dict[str, Any] = {}
    if setup_ok:
        if area_tiles > 0:
            objectives["spm_per_1000_tiles"] = spm * 1000.0 / area_tiles
        power_mw = float(result["power_mw"] or 0.0)
        if power_mw > 0:
            objectives["spm_per_gw"] = spm * 1000.0 / power_mw
        inc = result.get("incremental_ms_per_tick")
        if inc is not None and inc > 0:
            objectives["spm_per_incremental_ms"] = spm / inc
    result["objectives"] = objectives

    if use_cache and setup_ok:
        _write_cache(cache_path, result)
    result["cached"] = False
    return result


# ---------------------------------------------------------------------------
# Smoke test
# ---------------------------------------------------------------------------


def _lab_items(include_substation: bool, *, unpowered: bool = False) -> dict[str, Any]:
    """Minimal powered lab blueprint (or intentionally unpowered variant)."""
    entities: list[dict[str, Any]] = []
    lab_pos = {"x": 3.5, "y": 3.5}
    if include_substation:
        if unpowered:
            # Substation far enough away that its 18x18 supply box does not
            # cover the lab; external power reaches the substation only.
            entities.append({"entity_number": 2, "name": "substation", "position": {"x": 18, "y": 18}})
        else:
            entities.append({"entity_number": 2, "name": "substation", "position": {"x": 1, "y": 1}})
    items: list[dict[str, Any]] = [
        {
            "id": {"name": "productivity-module-2", "quality": "normal"},
            "items": {"in_inventory": [{"inventory": 3, "stack": 0, "count": 2}]},
        }
    ]
    for i, pack in enumerate(SCIENCE_PACKS_CONSUMED):
        items.append(
            {
                "id": {"name": pack, "quality": "normal"},
                "items": {"in_inventory": [{"inventory": 2, "stack": i, "count": 20}]},
            }
        )
    entities.insert(
        0,
        {
            "entity_number": 1,
            "name": "lab",
            "position": lab_pos,
            "items": items,
        },
    )
    return {
        "blueprint": {
            "item": "blueprint",
            "label": "fopt smoke lab",
            "version": 562949953421312,
            "entities": entities,
        }
    }


def run_smoke_test(*, use_cache: bool = False) -> dict[str, Any]:
    """Run the end-to-end smoke test against the real Factorio binary."""
    errors: list[str] = []
    report: dict[str, Any] = {"ok": False, "errors": errors}

    idle = measure_idle_baseline(use_cache=use_cache, force=not use_cache)
    report["idle"] = {
        "ms_per_tick": idle["ms_per_tick"],
        "ms_per_tick_runs": idle["idle_baseline"]["ms_per_tick_runs"],
        "save_path": idle["idle_baseline"]["save_path"],
    }
    if not (idle["ms_per_tick"] > 0):
        errors.append("idle baseline ms/tick was not positive")

    powered_bp = encode_blueprint_string(_lab_items(True, unpowered=False))
    powered_cfg = {
        "grid": [1, 1],
        "stamp_width": 16,
        "stamp_height": 16,
        "warmup_ticks": 300,
        "measure_ticks": 3600,
    }
    powered = benchmark_blueprint(
        powered_bp,
        powered_cfg,
        save_stamp=True,
        benchmark_ups=True,
        benchmark_ticks=200,
        benchmark_runs=1,
        use_cache=use_cache,
        force=not use_cache,
        timeout=240.0,
    )
    report["powered_lab"] = {
        "sustained_spm": powered["sustained_spm"],
        "science_pack_spm": powered["science_pack_spm"],
        "science_consumed": powered["science_consumed"],
        "power_mw": powered["power_mw"],
        "entity_counts": powered["entity_counts"],
        "setup": powered.get("setup", {}),
        "ups": powered.get("ups"),
        "stamp_save": powered.get("stamp_save"),
    }
    if powered["min_consumed_science_spm"] <= 0:
        errors.append("powered minimal lab did not consume science packs (consumed SPM <= 0)")
    if powered["sustained_spm"] != 0:
        errors.append("preloaded lab without producers should have sustained_spm == 0")
    for pack in SCIENCE_PACKS_CONSUMED:
        if (powered["science_consumed"].get(pack) or 0) <= 0:
            errors.append(f"powered lab did not consume {pack}")
    if not powered.get("stamp_save"):
        errors.append("stamped benchmark save was not generated")

    unpowered_bp = encode_blueprint_string(_lab_items(True, unpowered=True))
    unpowered_cfg = {
        "grid": [1, 1],
        "stamp_width": 24,
        "stamp_height": 24,
        "warmup_ticks": 300,
        "measure_ticks": 3600,
    }
    unpowered = benchmark_blueprint(
        unpowered_bp,
        unpowered_cfg,
        save_stamp=False,
        benchmark_ups=False,
        use_cache=use_cache,
        force=not use_cache,
        timeout=240.0,
    )
    report["unpowered_lab"] = {
        "sustained_spm": unpowered["sustained_spm"],
        "science_pack_spm": unpowered["science_pack_spm"],
        "science_consumed": unpowered["science_consumed"],
        "power_mw": unpowered["power_mw"],
        "entity_counts": unpowered["entity_counts"],
        "setup": unpowered.get("setup", {}),
    }
    if unpowered["ok"] is not False:
        errors.append("unpowered blueprint should fail closed (ok=False)")
    if unpowered["sustained_spm"] != 0:
        errors.append(f"unpowered machine blueprint got non-zero SPM: {unpowered['sustained_spm']}")
    if any((v or 0) != 0 for v in unpowered["science_consumed"].values()):
        errors.append("unpowered blueprint consumed science packs")

    report["ok"] = len(errors) == 0
    return report


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def _load_blueprint_arg(value: str) -> str | dict[str, Any]:
    try:
        p = Path(value)
        if p.exists() and p.is_file():
            text = p.read_text(encoding="utf-8").strip()
            if text.startswith("{"):
                return json.loads(text)
            return text
    except OSError:
        pass
    return value


def _load_config_arg(value: str | None) -> dict[str, Any]:
    if not value:
        return {}
    try:
        p = Path(value)
        if p.exists():
            return json.loads(p.read_text(encoding="utf-8"))
    except OSError:
        pass
    return json.loads(value)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_idle = sub.add_parser("idle", help="measure idle empty-map baseline")
    p_idle.add_argument("--ticks", type=int, default=DEFAULT_IDLE_TICKS)
    p_idle.add_argument("--runs", type=int, default=DEFAULT_IDLE_RUNS)
    p_idle.add_argument("--no-cache", action="store_true")

    p_bp = sub.add_parser("benchmark", help="benchmark a blueprint string/file")
    p_bp.add_argument("blueprint", help="blueprint string or path to file")
    p_bp.add_argument("--config", "-c", default=None, help="config JSON file or string")
    p_bp.add_argument("--no-cache", action="store_true")
    p_bp.add_argument("--no-ups", action="store_true")
    p_bp.add_argument("--no-save", action="store_true")
    p_bp.add_argument("--warmup-ticks", type=int, default=None)
    p_bp.add_argument("--measure-ticks", type=int, default=None)
    p_bp.add_argument("--grid", type=int, nargs=2, metavar=("X", "Y"), default=None)
    p_bp.add_argument("--benchmark-ticks", type=int, default=DEFAULT_BENCHMARK_TICKS)
    p_bp.add_argument("--benchmark-runs", type=int, default=DEFAULT_BENCHMARK_RUNS)

    p_smoke = sub.add_parser("smoke", help="run end-to-end smoke test")
    p_smoke.add_argument("--use-cache", action="store_true")

    args = parser.parse_args(argv)

    if args.command == "idle":
        res = measure_idle_baseline(
            ticks=args.ticks,
            runs=args.runs,
            use_cache=not args.no_cache,
            force=args.no_cache,
        )
        print(json.dumps(res, indent=2, sort_keys=True))
        return 0 if res.get("ok") else 1

    if args.command == "benchmark":
        bp = _load_blueprint_arg(args.blueprint)
        cfg = _load_config_arg(args.config)
        res = benchmark_blueprint(
            bp,
            cfg,
            warmup_ticks=args.warmup_ticks,
            measure_ticks=args.measure_ticks,
            grid=tuple(args.grid) if args.grid else None,
            save_stamp=not args.no_save,
            benchmark_ups=not args.no_ups,
            benchmark_ticks=args.benchmark_ticks,
            benchmark_runs=args.benchmark_runs,
            use_cache=not args.no_cache,
            force=args.no_cache,
        )
        print(json.dumps(res, indent=2, sort_keys=True))
        return 0 if res.get("ok") else 1

    if args.command == "smoke":
        res = run_smoke_test(use_cache=args.use_cache)
        print(json.dumps(res, indent=2, sort_keys=True))
        return 0 if res.get("ok") else 1

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
