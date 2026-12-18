#!/usr/bin/env python3
"""Live 2x2 headless Factorio 2.1.25 strangle-test scorecard for bughunt v2."""
from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "harness" / "runtime" / "strangle_before"
CASES = OUT / "cases"

SPEC = {
    "hybrid_smoke": {"warmup": 36000, "measure": 7200, "expect_rust": True, "expect_live": True},
    "interior_power": {"warmup": 3600, "measure": 3600, "expect_rust": False, "expect_live": False},
    "bar_one": {"warmup": 18000, "measure": 7200, "expect_rust": True, "expect_live": True},
    "requests_one": {"warmup": 3600, "measure": 3600, "expect_rust": False, "expect_live": False},
    "wagon_one": {"warmup": 3600, "measure": 3600, "expect_rust": False, "expect_live": False},
    "backwards_pump": {"warmup": 3600, "measure": 3600, "expect_rust": False, "expect_live": False},
}


def export_cases() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, STRANGLE_OUT_DIR=str(CASES))
    subprocess.run(
        ["cargo", "test", "-p", "factorio-opt", "--test", "strangle_bughunt_v2", "--release",
         "export_strangle_live_cases", "--", "--ignored", "--exact", "--nocapture"],
        cwd=ROOT, env=env, check=True,
    )


def load_runner():
    spec = importlib.util.spec_from_file_location("runner", ROOT / "harness" / "runner.py")
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def run_live(name: str, warmup: int, measure: int) -> dict:
    m = load_runner()
    rt = OUT / f"live-{name}"
    m.RUNTIME = rt
    m.CONFIG_DIR = rt / "config"
    m.WRITE_DIR = rt / "write"
    m.MODS_DIR = rt / "mods"
    m.SAVES_DIR = m.WRITE_DIR / "saves"
    m.SCRIPT_OUTPUT = m.WRITE_DIR / "script-output"
    m.CACHE_DIR = rt / "cache"
    m.SERVER_SETTINGS = rt / "server-settings.json"
    bp = (CASES / f"{name}.bp").read_text().strip()
    res = m.benchmark_blueprint(
        bp, grid=(2, 2), warmup_ticks=warmup, measure_ticks=measure,
        save_stamp=False, benchmark_ups=False, use_cache=False, timeout=180,
    )
    (rt / "result.json").write_text(json.dumps(res, indent=2) + "\n")
    raw_errs = res.get("setup_errors", [])
    if isinstance(raw_errs, dict):
        errs_list = list(raw_errs.values())[:5]
    elif isinstance(raw_errs, list):
        errs_list = raw_errs[:5]
    else:
        errs_list = [raw_errs] if raw_errs else []
    return {
        "ok": bool(res.get("ok")),
        "sustained_spm": float(res.get("sustained_spm") or 0.0),
        "power_mw": float(res.get("power_mw") or 0.0),
        "science_pack_spm": res.get("science_pack_spm", {}),
        "setup_errors": errs_list,
        "config": res.get("config", {}),
    }


def main() -> int:
    export_cases()
    rows = {}
    all_agree = True
    print(f"\n{'case':<16} {'Rust':<12} {'Live 2x2':<28} {'expect':<16} verdict")
    print("-" * 92)
    for name, spec in SPEC.items():
        grade = json.loads((CASES / f"{name}.grade.json").read_text())
        live = run_live(name, spec["warmup"], spec["measure"])
        rust_valid = bool(grade.get("valid"))
        live_valid = bool(live["ok"] and live["sustained_spm"] > 0.0)
        # Desired contract: rust_valid == expect_rust and live_valid == expect_live.
        want_ok = (rust_valid == spec["expect_rust"]) and (live_valid == spec["expect_live"])
        agree = (rust_valid == live_valid)
        if not want_ok or not agree:
            all_agree = False
        verdict = "PASS" if (want_ok and agree) else ("BUG" if not agree else "REPRO")
        row = {
            "name": name,
            "rust_valid": rust_valid,
            "rust_effective_spm": grade.get("effective_spm", 0.0),
            "rust_item_throughput_pct": grade.get("item_throughput_pct", 0.0),
            "rust_di_ips": grade.get("di_ips", 0.0),
            "rust_belt_ips": grade.get("belt_ips", 0.0),
            "rust_bot_ips": grade.get("bot_ips", 0.0),
            "rust_violations": grade.get("violations", []),
            "live": live,
            "live_valid": live_valid,
            "expect_rust": spec["expect_rust"],
            "expect_live": spec["expect_live"],
            "agree": agree,
            "verdict": verdict,
        }
        rows[name] = row
        print(
            f"{name:<16} {'valid' if rust_valid else 'INVALID':<12} "
            f"{'ok=' + str(live['ok']) + ' spm=' + f'{live['sustained_spm']:.2f}':<28} "
            f"{('R=' + str(spec['expect_rust']) + ' L=' + str(spec['expect_live'])):<16} {verdict}"
        )
        if grade.get("violations"):
            print(f"   rust violations: {grade['violations'][:3]}")
        if live.get("setup_errors"):
            print(f"   live errors: {live['setup_errors'][:2]}")
    scorecard = {
        "commit": "d9183d9",
        "factorio_version": "2.1.25",
        "grid": [2, 2],
        "all_agree": all_agree,
        "cases": rows,
    }
    (OUT / "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n")
    print(f"\nscorecard -> {OUT / 'scorecard.json'}")
    return 0 if all_agree else 1


if __name__ == "__main__":
    raise SystemExit(main())
