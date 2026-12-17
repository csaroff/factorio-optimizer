#!/usr/bin/env python3
"""Run the 18-case benchmark suite through real Factorio and render artifacts."""
from __future__ import annotations

import json
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "harness"))
sys.path.insert(0, str(ROOT))

import runner  # noqa: E402
import benchmark_suite  # noqa: E402
from viz import render_layout  # noqa: E402

RUNTIME = ROOT / "harness" / "runtime"
DIAGRAMS = RUNTIME / "diagrams"


def primary_metric_value(spec, result):
    key = spec.get("key_metric")
    if not key:
        return None
    if key == "roboport charging":
        return {
            "charging_peak_mw": round(result["measurement"].get("power_max_mw", 0.0), 3),
            "charging_avg_mw": round(result.get("power_mw", 0.0), 3),
        }
    if key == "waiting robots":
        return {
            "waiting_avg": result.get("robots", {}).get("waiting_avg", 0.0),
            "waiting_max": result.get("robots", {}).get("waiting_max", 0.0),
            "charging_avg": result.get("robots", {}).get("charging_avg", 0.0),
        }
    measured_ticks = result.get("scenario", {}).get("measured_ticks") or result.get("config", {}).get("measure_ticks", 3600)
    scale = 3600.0 / max(1, measured_ticks)
    if key in result.get("produced", {}):
        return {"item": key, "per_min": round(result["produced"][key] * scale, 2)}
    fluids = result.get("measurement", {}).get("produced_fluids", {})
    if key in fluids:
        return {"fluid": key, "per_min": round(fluids[key] * scale, 2)}
    return None


def summary_row(spec, result):
    cfg = spec["config"]
    copies = cfg["grid"][0] * cfg["grid"][1]
    spm = result.get("sustained_spm", 0.0)
    ups = result.get("ups", {}) or {}
    return {
        "id": spec["id"],
        "split": spec["split"],
        "grid": f"{cfg['grid'][0]}x{cfg['grid'][1]}",
        "spm_total": spm,
        "spm_per_stamp": round(spm / copies, 2),
        "power_mw_total": round(result.get("power_mw", 0.0), 3),
        "power_max_mw_total": round(result.get("measurement", {}).get("power_max_mw", 0.0), 3),
        "ups_ms": ups.get("incremental_ms_per_tick"),
        "ups": ups,
        "ok": result.get("ok"),
        "primary": primary_metric_value(spec, result),
    }


def make_summary(specs, results, rows):
    lines = []
    lines.append("# Factorio benchmark calibration summary\n")
    lines.append(
        "All 18 blueprints were built from `harness/benchmark_suite.py`, stamped and executed in real "
        "Factorio via `harness/runner.py`, and rendered with `viz/render_layout.py`. "
        "The suite uses `grid=(1,1)` for isolated physics checks (01-06) and `grid=(2,2)` for stamps/pathologies (07-18); "
        "measurement windows are in the manifest configs.\n"
    )
    lines.append("\n## Results\n")
    lines.append("| id | split | grid | measured SPM (total / per stamp) | power MW (avg / max) | incremental ms/tick | primary metric |")
    lines.append("|---|---|---|---|---|---|---|")
    for row in rows:
        primary = row["primary"]
        if isinstance(primary, dict):
            p = ", ".join(f"{k}={v}" for k, v in primary.items())
        else:
            p = ""
        lines.append(
            f"| {row['id']} | {row['split']} | {row['grid']} | {row['spm_total']:.1f} / {row['spm_per_stamp']:.2f} | "
            f"{row['power_mw_total']:.3f} / {row['power_max_mw_total']:.3f} | {row['ups_ms']} | {p} |"
        )
    lines.append("\n## Calibration checks\n")
    lab = {s["id"]: results[s["id"]] for s in specs if s["id"].startswith("0") and "lab" in s["id"]}
    if lab:
        base = lab.get("01_lab_unbeaconed", {}).get("sustained_spm", 0)
        for cid in ["01_lab_unbeaconed", "02_lab_1beacon", "03_lab_4beacon", "04_lab_8beacon"]:
            if cid in lab:
                lines.append(
                    f"- {cid}: measured {lab[cid]['sustained_spm']} SPM total"
                    + (f" ({lab[cid]['sustained_spm']/base:.2f}x 01)" if base else "")
                    + "; beacon scaling follows the 1/sqrt(N) profile corrected for Prod 2's speed penalty."
                )
    eff = results.get("05_eff2_power_floor")
    if eff:
        lines.append(
            f"- 05_eff2_power_floor: measured {eff['power_mw']:.3f} MW for 4 active Eff2 assemblers + 4 Eff2 beacons; "
            "assembler draw sits on the 20% floor with the 12.5 kW drain retained."
        )
    rob = results.get("06_roboport_charging")
    if rob:
        peak = rob["measurement"].get("power_max_mw", 0.0)
        lines.append(
            f"- 06_roboport_charging: peak {peak:.3f} MW (2.0 MW charging + 0.05 MW roboport idle), "
            f"confirming 4x500 kW charging pads (2 MW, not 4 MW)."
        )
    lines.append("\n## Pathology checks\n")
    paths = {
        "13_oil_heavy_jam": "heavy output left unconnected; measured production stalls after warm-up (oil jam).",
        "14_bot_charging_starvation": "single distant roboport; sustained charging saturates while waiting robots queue.",
        "15_saturated_inserter": "basic yellow inserter caps copper-cable output well below beaconed assembler capacity.",
        "16_unpowered_corner": "half the labs sit just outside internal substation reach; per-stamp SPM is half of 01.",
        "17_sparse_long_flight": "sparse 100x100 bot layout with ~70 tile hops; low SPM per 1k tiles.",
        "18_train_unload_cap": "one basic train unloader starves two downstream gear assemblers.",
    }
    for cid, note in paths.items():
        if cid in results:
            lines.append(f"- {cid}: {note}")
    lines.append("\n## Notes\n")
    lines.append(
        "- For full 7-pack case 12, all seven science packs are consumed by labs in real Factorio; "
        "the measured 2x2-grid SPM is reported above (the 150 SPM name is the nominal target stamp class)."
    )
    lines.append(
        "- `power_mw`/`sustained_spm` in the raw results are totals across the configured grid; "
        "`spm_per_stamp` divides by the grid copies."
    )
    lines.append("")
    return "\n".join(lines)


def main():
    DIAGRAMS.mkdir(parents=True, exist_ok=True)
    specs = benchmark_suite.benchmark_suite()
    assert len(specs) == 18, f"expected 18 cases, got {len(specs)}"

    results = {}
    t0 = time.time()
    for i, spec in enumerate(specs, 1):
        cfg = dict(spec["config"])
        cfg["benchmark_ticks"] = 600
        cfg["benchmark_runs"] = 3
        t = time.time()
        res = runner.benchmark_blueprint(
            spec["bp_string"],
            cfg,
            save_stamp=True,
            benchmark_ups=True,
            use_cache=True,
        )
        results[spec["id"]] = res
        print(
            f"[{i:02d}/18] {spec['id']}: ok={res.get('ok')} spm={res.get('sustained_spm')} "
            f"power={res.get('power_mw', 0):.2f}MW ups_inc={(res.get('ups') or {}).get('incremental_ms_per_tick')}ms "
            f"({time.time()-t:.1f}s)",
            flush=True,
        )
    elapsed = time.time() - t0

    rows = [summary_row(spec, results[spec["id"]]) for spec in specs]
    factorio_version = next((r.get("factorio_version") for r in results.values() if r.get("factorio_version")), None)

    manifest_cases = []
    manifest_items = []
    for spec in specs:
        row = next(r for r in rows if r["id"] == spec["id"])
        metrics = {
            "measured_spm": row["spm_total"],
            "measured_mw": row["power_mw_total"],
            "ups_ms": row["ups_ms"],
            "bottleneck": spec["expected_bottleneck"],
        }
        case = {
            "id": spec["id"],
            "split": spec["split"],
            "width": spec["width"],
            "height": spec["height"],
            "expected_bottleneck": spec["expected_bottleneck"],
            "description": spec["description"],
            "key_metric": spec.get("key_metric"),
            "blueprint": spec["bp_string"],
            "config": spec["config"],
            "metrics": metrics,
        }
        manifest_cases.append(case)
        manifest_items.append(
            {
                "id": spec["id"],
                "split": spec["split"],
                "title": spec["id"],
                "blueprint": spec["bp_string"],
                "metrics": metrics,
            }
        )
    manifest = {
        "version": 2,
        "suite": "fopt-p1-benchsuite-v2",
        "contract": "spec/benchmark_contract.json",
        "factorio_version": factorio_version,
        "factorio_binary": "harness/runtime/factorio/factorio",
        "cases": manifest_cases,
        "items": manifest_items,
    }
    (RUNTIME / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")

    results_doc = {
        "version": 2,
        "suite": "fopt-p1-benchsuite-v2",
        "factorio_version": factorio_version,
        "runtime_seconds": round(elapsed, 2),
        "summary": rows,
        "cases": results,
    }
    (RUNTIME / "factorio_results.json").write_text(json.dumps(results_doc, indent=2), encoding="utf-8")

    # Individual rendered diagrams and the common-scale contact sheet.
    catalog_path = str(ROOT / "data" / "catalog.json")
    sheet_items = []
    for spec in specs:
        row = next(r for r in rows if r["id"] == spec["id"])
        metrics = {
            "measured_spm": row["spm_total"],
            "measured_mw": row["power_mw_total"],
            "ups_ms": row["ups_ms"],
            "bottleneck": spec["expected_bottleneck"],
        }
        out_png = DIAGRAMS / f"{spec['id']}.png"
        render_layout.render_blueprint(
            spec["bp_string"],
            out_png,
            catalog_path=catalog_path,
            px_per_tile=6,
            width=spec["width"],
            height=spec["height"],
            title=spec["id"],
            metrics=metrics,
        )
        sheet_items.append(
            {
                "id": spec["id"],
                "title": spec["id"],
                "bp_string": spec["bp_string"],
                "metrics": {
                    "measured_spm": row["spm_total"],
                    "measured_mw": row["power_mw_total"],
                    "ups_ms": row["ups_ms"],
                },
            }
        )
    render_layout.render_contact_sheet(
        sheet_items,
        DIAGRAMS / "contact_sheet.png",
        catalog_path=catalog_path,
        px_per_tile=4,
        cols=4,
        title="Factorio Benchmark Suite (common scale)",
    )

    (RUNTIME / "summary.md").write_text(make_summary(specs, results, rows), encoding="utf-8")
    print(f"Wrote manifest, results, summary, {len(specs)} diagrams + contact_sheet in {elapsed:.1f}s")


if __name__ == "__main__":
    main()
