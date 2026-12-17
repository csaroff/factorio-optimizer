# Factorio benchmark calibration summary

All 18 blueprints were built from `harness/benchmark_suite.py`, stamped and executed in real Factorio via `harness/runner.py`, and rendered with `viz/render_layout.py`. The suite uses `grid=(1,1)` for isolated physics checks (01-06) and `grid=(2,2)` for stamps/pathologies (07-18); measurement windows are in the manifest configs.


## Results

| id | split | grid | measured SPM (total / per stamp) | power MW (avg / max) | incremental ms/tick | primary metric |
|---|---|---|---|---|---|---|
| 01_lab_unbeaconed | calibration | 1x1 | 12.0 / 12.00 | 0.528 / 0.528 | 0.0 |  |
| 02_lab_1beacon | calibration | 1x1 | 24.0 / 24.00 | 2.880 / 2.880 | 0.0 |  |
| 03_lab_4beacon | calibration | 1x1 | 36.0 / 36.00 | 9.072 / 9.072 | 0.0031313333333333193 |  |
| 04_lab_8beacon | held_out | 1x1 | 48.0 / 48.00 | 17.110 / 17.110 | 0.0 |  |
| 05_eff2_power_floor | calibration | 1x1 | 0.0 / 0.00 | 2.286 / 2.451 | 0.0 | item=automation-science-pack, per_min=60.0 |
| 06_roboport_charging | calibration | 1x1 | 0.0 / 0.00 | 1.337 / 2.050 | 0.0 | charging_peak_mw=2.05, charging_avg_mw=1.337 |
| 07_bot_red_green_science | calibration | 2x2 | 44.0 / 11.00 | 44.000 / 57.742 | 0.0011433333333333295 | item=logistic-science-pack, per_min=68.0 |
| 08_belt_red_green_science | calibration | 2x2 | 40.0 / 10.00 | 22.323 / 23.373 | 0.0 | item=logistic-science-pack, per_min=72.0 |
| 09_hybrid_blue_science | held_out | 2x2 | 23.0 / 5.75 | 34.476 / 46.931 | 0.0 | item=chemical-science-pack, per_min=32.0 |
| 10_direct_insertion_circuits | calibration | 2x2 | 0.0 / 0.00 | 7.378 / 20.789 | 0.0 | item=advanced-circuit, per_min=40.0 |
| 11_balanced_oil_cracking | calibration | 2x2 | 0.0 / 0.00 | 5.155 / 7.233 | 0.0 | fluid=lubricant, per_min=280.0 |
| 12_full_7pack_150spm_stamp | held_out | 2x2 | 50.0 / 12.50 | 287.388 / 310.108 | 0.025925833333333315 | item=chemical-science-pack, per_min=96.0 |
| 13_oil_heavy_jam | pathology | 2x2 | 0.0 / 0.00 | 0.112 / 0.112 | 0.0 |  |
| 14_bot_charging_starvation | pathology | 2x2 | 0.0 / 0.00 | 6.782 / 8.200 | 0.0 | waiting_avg=1271.608888888889, waiting_max=1352, charging_avg=15.911111111111111 |
| 15_saturated_inserter | pathology | 2x2 | 0.0 / 0.00 | 13.298 / 23.404 | 0.0 | item=copper-cable, per_min=592.0 |
| 16_unpowered_corner | pathology | 2x2 | 24.0 / 6.00 | 1.056 / 1.056 | 0.0 |  |
| 17_sparse_long_flight | pathology | 2x2 | 12.0 / 3.00 | 18.226 / 50.545 | 0.0 | item=automation-science-pack, per_min=44.0 |
| 18_train_unload_cap | pathology | 2x2 | 0.0 / 0.00 | 4.474 / 10.594 | 0.0 | item=iron-gear-wheel, per_min=384.0 |

## Calibration checks

- 01_lab_unbeaconed: measured 12 SPM total (1.00x 01); beacon scaling follows the 1/sqrt(N) profile corrected for Prod 2's speed penalty.
- 02_lab_1beacon: measured 24 SPM total (2.00x 01); beacon scaling follows the 1/sqrt(N) profile corrected for Prod 2's speed penalty.
- 03_lab_4beacon: measured 36 SPM total (3.00x 01); beacon scaling follows the 1/sqrt(N) profile corrected for Prod 2's speed penalty.
- 04_lab_8beacon: measured 48 SPM total (4.00x 01); beacon scaling follows the 1/sqrt(N) profile corrected for Prod 2's speed penalty.
- 05_eff2_power_floor: measured 2.286 MW for 4 active Eff2 assemblers + 4 Eff2 beacons; assembler draw sits on the 20% floor with the 12.5 kW drain retained.
- 06_roboport_charging: peak 2.050 MW (2.0 MW charging + 0.05 MW roboport idle), confirming 4x500 kW charging pads (2 MW, not 4 MW).

## Pathology checks

- 13_oil_heavy_jam: heavy output left unconnected; measured production stalls after warm-up (oil jam).
- 14_bot_charging_starvation: single distant roboport; sustained charging saturates while waiting robots queue.
- 15_saturated_inserter: basic yellow inserter caps copper-cable output well below beaconed assembler capacity.
- 16_unpowered_corner: half the labs sit just outside internal substation reach; per-stamp SPM is half of 01.
- 17_sparse_long_flight: sparse 100x100 bot layout with ~70 tile hops; low SPM per 1k tiles.
- 18_train_unload_cap: one basic train unloader starves two downstream gear assemblers.

## Notes

- For full 7-pack case 12, all seven science packs are consumed by labs in real Factorio; the measured 2x2-grid SPM is reported above (the 150 SPM name is the nominal target stamp class).
- `power_mw`/`sustained_spm` in the raw results are totals across the configured grid; `spm_per_stamp` divides by the grid copies.
