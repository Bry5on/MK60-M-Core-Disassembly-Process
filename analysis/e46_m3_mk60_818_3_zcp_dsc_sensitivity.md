# E46 MK60 818.3 (M3): sensitivity of DSC intervention onset to every ZCP edit (ZC5 image)

Date: 2026-11-29. Image: 818.3 ZC5 (MD5 7febd4b2…). It was **not modified**: every edit was patched into an in-memory copy only.
Edit set: [e46_m3_mk60_818_3_zcp_dataset10_edit_list.csv](e46_m3_mk60_818_3_zcp_dataset10_edit_list.csv). That is 30 cells, plus the check word at 0x3FCE4 (4527D066 → CCE4DB57).
All speeds are MK60 DSC-view speed (0x400480 / 0x401038, 0.01 km/h counts). Labels: **FACT** means read from the code or produced by running the firmware's own code. **INFERENCE** means an interpretation.

## 1. Bottom line
- **FACT.** The dominant lever is **T5D6 @0x3D5EA** (10623 → 13222). On its own it raises the dynamic reference yaw 0x400474 by +1383 counts at 140 km/h, 0.6 g. That is 132% of the over-rotation entry bar there. At 0.9 g it reaches +1941 (185%).
- **FACT.** With all 30 cells changed together, the steady-state reference at a given steering angle rises by +160 to +1118 counts. That is 5–99% of the entry bar, growing with speed (table §4). For a fixed measured yaw, this means:
  - Over-rotation entry needs more yaw.
  - The symmetric under-rotation side |e| grows by the same amount.
- **FACT.** ZCP does **not** move the friction-limited ceiling of the reference. At saturation, stock and ZCP give identical values, e.g. 9696 at 80 km/h with μ = 100, and 5824 with μ = 60. The ZCP effect is confined to the linear and transition region.
- **FACT.** **T416 @0x3D42A** (1806 → 1178) uses up a separate trigger margin. The steer-residual 0x4004A6 rises by exactly (1806 − 1178)·a_y/128 at every speed: +294 counts at 0.6 g (45% of the 655 entry margin) and +441 at 0.9 g (67%). This trigger is only live from 14.41 to 100 km/h.
- **FACT.** These cells are read by the code but showed **zero effect in every scenario**: T5BA 0x3D5CE, T67E 0x3D692, T6B6 0x3D6CA, T6EE 0x3D702.
- **FACT.** These cells have **no path to an onset decision**: T0, A, T3, T4, T486, T4A2, and B (B only seeds or gates). For the evidence, see §6.
- **FACT, magnitude unknown.** T38A, T3A6 and T3C2 act only through the learned NVM side factor 0x4004E6.

## 2. How an intervention is decided (the chain being perturbed), FACT
1. **Dynamic reference.** yaw_ref_dynamic_model / yaw_os_bar_trip_filter @0xD98C writes the reference 0x400474. The error is e = 0x400922 (measured yaw) − 0x400474, and 0x400936 = |e|.
2. **Entry and hold.** yaw_os_us_bars_update @0xE844 → F028 tail produces the entry bar 0x40042A and the hold bar 0x40042E (= 0.5 × bar). The comparison is on |e|, so it is symmetric: both the over-rotation and under-rotation edges move.
3. **Emulated mode-1 entry bar** (x482 = 0), by speed: 20 km/h 3194, 40 km/h 1643, 60 km/h 1396, 80 km/h 1343, 100 km/h 1214, 140/180 km/h 1047.
4. **Bar addend.** When |0x400482| ≥ 214, the bar is raised by (539·|x| − 115346)/(360·T36E/v + v/32). A larger T36E gives a smaller addend.
5. **Separate trigger.** dsc_iir_calc_d69a @0xD69A computes the inverse model:
   - 0x400470 = clamp(2·yaw·T432/v + T416·a_y/128)
   - 0x4004A6 = |δ| − |0x400470|
   - In ayc_os_release_check @0xF79C+0x3EA (0xFB86–0xFC0A), the trigger enters when 0x4004A6 > 0x400310 + 655 and holds while > 0x400310. It needs 1440 < v < 10000, 0x400330 > T[0x3D104], and the inhibit bits clear. It sets 0x400932 bit0, which is OR'ed with the yaw-error path.
   - The same residual also enters the torque term in ayc_torque_path_state @0xFD08+0x98: (0x4004A6 − 0x400310)·T/(−6553).
6. **Static reference.** r_ref_eval @0x29606 (via yaw_set_295d8 @0x295D8, tail r_ref_sibling @0x29898) writes the static reference 0x400972/974.
   - It seeds 0x400474 for only 17 ticks after 0x40091E becomes non-zero.
   - Otherwise it feeds the counter-steer gate (dsc_state_compute_10020), yaw-offset adaptation (0x2559C) and plausibility (code_altentry_28e7c).

## 3. Method
- **Emulator.** A custom M-CORE interpreter (not included in this PR) executes the firmware functions above straight from the BIN bytes, with controlled RAM inputs: speed, δ 0x400950, μ 0x40033B = 100, and dataset k = 10. Closed-loop full-chain emulation was tried and dropped, because the μ estimator and AYC activation made the inputs uncontrolled.
- **Steady state.** Straight for 50 ticks, a 100-tick ramp, then a 300-tick hold.
  - δ was bisected so the **stock** dynamic model gives 0.3, 0.6 or 0.9 g (in the 0.01 g a_y units of the model).
  - The **same δ** was then used for ZCP and for each single-cell change (OAT), and each cell was also tested by reverting it alone from full ZCP (LOO).
- **Transients**, all at 0.6 g:
  - a 0.2 s ramp
  - a 1 Hz steering sine
  - an active-flag run
  - a saturation sweep at δ = 8000 and δ = 26568 with μ = 100 and 60
- **Steering limit.** The largest road-wheel δ reachable over all 6 steering sets is 26644 counts (29360·clamp/ratio_end, from 0x3E908 and 0x3E944). The 20 km/h 0.9 g point (δ = 30613) is beyond that, so it is excluded from rankings.
- **Units.** Yaw is 349 counts per °/s. This is an **INFERENCE**, corroborated by the 0x400A14 relation a_y = yaw·v/706320.
- **Twin model.** The twin @0xE070 has outputs (0x4004BE–0x4004CE, 0x40034C) that only the twin itself reads (FACT). It is therefore not counted.
- **Learned factor.** 0x400468 bit0 is set in the ECU (0x3D228 = 10). With 0x4004E6 = 1024, the results are identical to bit0 = 0 (FACT), so the runs are valid for the default NVM factor.

## 4. All-30-together steady state (FACT, emulated)
Δ474 > 0 means: at the same steering angle, the reference yaw is higher. Over-rotation entry then needs Δ more measured yaw, and the under-rotation |e| is larger by Δ.

The **sum of OATs** column adds up the 30 single-cell effects, for comparison with the real all-together Δ (see §7).

| DSC-view km/h | a_y | δ | bar 0x40042A | stock 474 | ZCP 474 | Δ474 | Δ as % of bar | sum of OATs | °/s stock→ZCP (INFERENCE) |
|---|---|---|---|---|---|---|---|---|---|
| 20 | 0.3 g | 10210 | 3194 | 10596 | 10756 | +160 | 5% | +152 | 30.4→30.8 |
| 20 | 0.6 g | 20412 | 3194 | 21190 | 21510 | +320 | 10% | +336 | 60.7→61.6 |
| 20 | 0.9 g | 30613 (beyond clamp) | 3194 | 31786 | 32265 | +479 | 15% | +784 | 91.1→92.4 |
| 40 | 0.3 g | 2875 | 1643 | 5299 | 5592 | +293 | 18% | +250 | 15.2→16.0 |
| 40 | 0.6 g | 5746 | 1643 | 10595 | 11182 | +587 | 36% | +604 | 30.4→32.0 |
| 40 | 0.9 g | 8613 | 1643 | 15893 | 16757 | +864 | 53% | +1693 | 45.5→48.0 |
| 60 | 0.3 g | 1515 | 1396 | 3532 | 3922 | +390 | 28% | +379 | 10.1→11.2 |
| 60 | 0.6 g | 3029 | 1396 | 7066 | 7853 | +787 | 56% | +845 | 20.2→22.5 |
| 60 | 0.9 g | 4522 | 1396 | 10598 | 11716 | +1118 | 80% | +2150 | 30.4→33.6 |
| 80 | 0.3 g | 1024 | 1343 | 2657 | 3065 | +408 | 30% | +305 | 7.6→8.8 |
| 80 | 0.6 g | 2078 | 1343 | 5300 | 6178 | +878 | 65% | +943 | 15.2→17.7 |
| 80 | 0.9 g | 3108 | 1343 | 7947 | 8775 | +828 | 62% | +2063 | 22.8→25.1 |
| 100 | 0.3 g | 803 | 1214 | 2119 | 2527 | +408 | 34% | +383 | 6.1→7.2 |
| 100 | 0.6 g | 1644 | 1214 | 4238 | 5195 | +957 | 79% | +956 | 12.1→14.9 |
| 100 | 0.9 g | 2464 | 1214 | 6359 | 7164 | +805 | 66% | +2217 | 18.2→20.5 |
| 140 | 0.3 g | 634 | 1047 | 1514 | 1952 | +438 | 42% | +376 | 4.3→5.6 |
| 140 | 0.6 g | 1315 | 1047 | 3031 | 4068 | +1037 | 99% | +1366 | 8.7→11.7 |
| 140 | 0.9 g | 1889 | 1047 | 4551 | 5074 | +523 | 50% | +1906 | 13.0→14.5 |
| 180 | 0.3 g | 581 | 1047 | 1183 | 1620 | +437 | 42% | +250 | 3.4→4.6 |
| 180 | 0.6 g | 1159 | 1047 | 2362 | 3283 | +921 | 88% | +1178 | 6.8→9.4 |
| 180 | 0.9 g | 1651 | 1047 | 3542 | 3819 | +277 | 26% | -1777 | 10.1→10.9 |

The **OS entry yaw** (474 + bar) is charted below. All three panels share identical linear X and Y limits and ticks, and each plot area is square.

![OS entry yaw vs DSC-view speed](e46_m3_mk60_818_3_zcp_dsc_sensitivity_onset_vs_speed.svg)

## 5. Ranked table (one-at-a-time, by the largest share of the governing threshold moved)
The metric is |Δ| as a percentage of:
- the entry bar 0x40042A at that speed, for dynamic-model cells
- the 655 entry margin, for T416
- the stock bar, for T36E (the bar cut at x482 = 2000)

The [CSV](e46_m3_mk60_818_3_zcp_dsc_sensitivity.csv) has every column.

![Ranking](e46_m3_mk60_818_3_zcp_dsc_sensitivity_ranking.svg)

| # | cell @addr | stock→ZCP raw | class | steady 0.3/0.6 g | 0.9 g | transient / saturation |
|---|---|---|---|---|---|---|
| 1 | T5D6 0x3D5EA | 10623→13222 | steady-state onset shift | 132.1% (d474=+1383 @ 140 km/h 0.6 g (LOO +1154)) | 185.4% (d474=+1941 @ 140 km/h 0.9 g) | 162.1% (d474=+1697 @ 180 km/h ramp 0.6 g); sat 60.7% (d474=+997 @ 40 km/h mu=100 delta=8000) |
| 2 | C74A_p0(20km/h) 0x3D79A | 0→6380 | transient / transition only | 0.1% (d474=+4 @ 20 km/h 0.6 g (LOO -2)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 127.7% (d474=+4078 @ 20 km/h sine 0.6 g); sat 0.0% (d474=-1 @ 20 km/h mu=100 delta=26568) |
| 3 | T566 0x3D57A | 6316→5076 | saturation / high-g only | 0.1% (d474=+2 @ 20 km/h 0.6 g (LOO +0)) | 80.2% (d474=+1120 @ 60 km/h 0.9 g) | 40.5% (d474=+666 @ 40 km/h sine 0.6 g); sat 20.9% (d474=+344 @ 40 km/h mu=100 delta=8000) |
| 4 | C74A_p1(40km/h) 0x3D79C | 0→6380 | transient / transition only | 0.4% (d474=-5 @ 60 km/h 0.6 g (LOO +1)) | 0.4% (d474=-6 @ 60 km/h 0.9 g) | 70.6% (d474=-1160 @ 40 km/h sine 0.6 g); sat 0.4% (d474=+7 @ 40 km/h mu=100 delta=8000) |
| 5 | T416 0x3D42A | 1806→1178 | separate trigger margin consumed (steady-state) | 44.9% (0x4004A6 +294..+294 at 0.6 g (of 655 entry margin), 14.41-100 km/h only) | 67.3% (+441..+441 at 0.9 g) |  |
| 6 | T6D2 0x3D6E6 | -3641→-3789 | steady-state onset shift | 19.6% (d474=-205 @ 180 km/h 0.3 g (LOO -143)) | 23.3% (d474=-244 @ 140 km/h 0.9 g) | 35.1% (d474=+367 @ 180 km/h sine 0.6 g); sat 16.6% (d474=-232 @ 60 km/h mu=100 delta=8000) |
| 7 | C74A_p2(80km/h) 0x3D79E | 0→4969 | steady-state onset shift | 1.6% (d474=-22 @ 80 km/h 0.3 g (LOO +4)) | 0.9% (d474=-12 @ 80 km/h 0.9 g) | 25.7% (d474=-345 @ 80 km/h sine 0.6 g); sat 0.1% (d474=-1 @ 60 km/h mu=100 delta=8000) |
| 8 | T62A 0x3D63E | 14814→15074 | steady-state onset shift | 11.7% (d474=-122 @ 180 km/h 0.6 g (LOO -185)) | 20.8% (d474=-218 @ 180 km/h 0.9 g) | 14.4% (d474=+151 @ 180 km/h sine 0.6 g); sat 3.2% (d474=-52 @ 40 km/h mu=100 delta=8000) |
| 9 | T5F2 0x3D606 | 1062→1322 | transient / transition only | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 20.7% (d474=+661 @ 20 km/h sine 0.6 g); sat 11.0% (d474=+154 @ 60 km/h mu=100 delta=8000) |
| 10 | T36E 0x3D382 | 8024→12297 | bar lowered under sideslip-rate signal only | 14.1% (bar lowered 20:3833->3617; 40:2779->2425; 60:2837->2437; 80:2918->2541; 100:2818->2490; 140:2544->2325; 180:2380->2239 (x482=2000)) |   |  |
| 11 | T54A 0x3D55E | -14816→-14492 | steady-state onset shift | 7.1% (d474=+228 @ 20 km/h 0.6 g (LOO +224)) | 9.1% (d474=+149 @ 40 km/h 0.9 g) | 13.7% (d474=-436 @ 20 km/h sine 0.6 g); sat 9.7% (d474=+136 @ 60 km/h mu=100 delta=8000) |
| 12 | T60E 0x3D622 | 10206→10390 | transient / transition only | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.1% (d474=-1 @ 40 km/h 0.9 g) | 11.9% (d474=+379 @ 20 km/h sine 0.6 g); sat 11.0% (d474=+154 @ 60 km/h mu=100 delta=8000) |
| 13 | T59E 0x3D5B2 | 8828→8860 | steady-state onset shift | 1.9% (d474=+20 @ 140 km/h 0.3 g (LOO +0)) | 1.4% (d474=+15 @ 140 km/h 0.9 g) | 9.6% (d474=+307 @ 20 km/h sine 0.6 g); sat 11.0% (d474=+153 @ 60 km/h mu=100 delta=8000) |
| 14 | T582 0x3D596 | 14719→15032 | steady-state onset shift | 6.6% (d474=-211 @ 20 km/h 0.6 g (LOO -227)) | 8.8% (d474=-145 @ 40 km/h 0.9 g) | 8.8% (d474=-280 @ 20 km/h sine 0.6 g); sat 8.7% (d474=-279 @ 20 km/h mu=100 delta=26568) |
| 15 | T646 0x3D65A | 2749→2739 | steady-state onset shift | 3.8% (d474=-40 @ 180 km/h 0.6 g (LOO -16)) | 8.0% (d474=-84 @ 180 km/h 0.9 g) | 5.1% (d474=-163 @ 20 km/h sine 0.6 g); sat 1.7% (d474=-24 @ 60 km/h mu=100 delta=8000) |
| 16 | T69A 0x3D6AE | 11771→11814 | steady-state onset shift | 1.9% (d474=+26 @ 80 km/h 0.6 g (LOO +1)) | 0.9% (d474=-11 @ 100 km/h 0.9 g) | 1.4% (d474=+19 @ 60 km/h ramp 0.6 g); sat 2.9% (d474=+48 @ 40 km/h mu=60 delta=8000) |
|  | T5BA 0x3D5CE | 3078→2897 | read by code, no effect observed in any scenario | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 0.0% (d474=+0 @ 180 km/h sine 0.6 g); sat 0.0% (d474=+0 @ 180 km/h mu=100 delta=26568) |
|  | T67E 0x3D692 | 17850→17854 | read by code, no effect observed in any scenario | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 0.0% (d474=+0 @ 180 km/h sine 0.6 g); sat 0.0% (d474=+0 @ 180 km/h mu=100 delta=26568) |
|  | T6B6 0x3D6CA | 967→1132 | read by code, no effect observed in any scenario | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 0.0% (d474=+0 @ 180 km/h sine 0.6 g); sat 0.0% (d474=+0 @ 180 km/h mu=100 delta=26568) |
|  | T6EE 0x3D702 | 14719→15032 | read by code, no effect observed in any scenario | 0.0% (d474=+0 @ 180 km/h 0.6 g (LOO +0)) | 0.0% (d474=+0 @ 180 km/h 0.9 g) | 0.0% (d474=+0 @ 180 km/h sine 0.6 g); sat 0.0% (d474=+0 @ 180 km/h mu=100 delta=26568) |

**Slope per raw count**, at 100 km/h, 0.6 g, OAT, Δ474 per count of cell change (FACT, emulated; secant slope across the edit):
- T5D6: +0.467
- T6D2: +0.851 per count (the edit is −148 counts, so the effect is −126)
- T62A: −0.277
- T582: −0.125
- T54A: +0.052

## 6. Per-cell traces
### 6a. Dynamic reference model cells (ds10, base + 0x14), consumer yaw_ref_dynamic_model @0xD98C → 0x400474 → |e| vs 0x40042A in yaw_os_us_bars_update @0xE844/F028 (FACT)
- **T5D6 @0x3D5EA**, 10623 → 13222 (+24.5%): the linear-region gain.
  - Steady: +411 to +1383 at 0.6 g, rising with speed. In the 1 Hz sine it is about −880 to −925 at the peak, meaning it also reshapes the phase.
  - It accounts for most of the all-together shift. Reverting only T5D6 from full ZCP (LOO) lowers the reference by 1154 at 140 km/h 0.6 g. That is more than the whole all-together +1037, so the other cells net slightly negative there.
- **T566 @0x3D57A**, 6316 → 5076: enters the μ-dependent limit T566·T60E·μ that picks the linear vs saturated branch (0x40046C = 1/2/3).
  - Effect is ~0 at ≤ 0.6 g in steady state.
  - At 0.9 g it is +1120 at 60 km/h (80% of the bar).
  - Transient: +666 at 40 km/h in the sine, and +966 at 20 km/h.
  - Saturation sweep: +344 at 40 km/h, δ = 8000.
- **T60E @0x3D622** and **T5F2 @0x3D606**: the same limit / transition path. They are 0 in steady state and appear only in transition (+154 at 60 km/h, δ = 8000) and at 20 km/h in the sine/ramp (T5F2 +661/+444, T60E +379).
- **T6D2 @0x3D6E6**, −3641 → −3789: steady −205 at 180 km/h 0.3 g, −244 at 140 km/h 0.9 g, and +367 in the 180 km/h sine. It lowers the reference at high speed, opposing T5D6.
- **T62A @0x3D63E**: −122 at 180 km/h 0.6 g and −218 at 0.9 g.
- **T54A @0x3D55E** and **T582 @0x3D596**: a near-cancelling pair, +228 / −211 at 20 km/h 0.6 g. They matter low-speed only.
- **T646 @0x3D65A**: −40 / −84 at 180 km/h.
- **T59E @0x3D5B2**: ≤ +20 in steady state; +307 in the 20 km/h sine and +153 in transition.
- **T69A @0x3D6AE**: ≤ ±48.
- **T5BA @0x3D5CE, T67E @0x3D692, T6B6 @0x3D6CA, T6EE @0x3D702**: Δ = 0 in every scenario. That covers steady 0.3/0.6/0.9 g, ramp, sine, active flag, saturation, and μ = 30/60/100. They are read by code, but the branch that uses them was not reached under these inputs, or they have no effect there. INFERENCE: they may sit on the 0x40034E bit1 / rate-dependent k branch or another mode that was not exercised.
- **C74A curve, ds10 y-points 0x3D79A / 0x3D79C / 0x3D79E** (0 → 6380 / 6380 / 4969). This is the q13 low-pass on 0x4004F0, with x = 2000 / 4000 / 8000 (20 / 40 / 80 km/h).
  - Stock is 0, and ZCP fills it in.
  - Steady state: ~0. The trace shows Δ474 that is negative while building and back to ~0 at hold, so it adds lag. The sign depends on the input direction.
  - p0: +4078 in the 20 km/h sine (that point needs δ ≈ 20400 at 1 Hz, near full lock, so it is an extreme input) and +606 in the ramp.
  - p1: −979 in the 40 km/h ramp, −1160 in the sine, −138 at 60 km/h.
  - p2: −289 to −345 at 80 km/h, −180 to −220 at 100 km/h, tapering to about 20–35 at 180 km/h.
  - **INFERENCE:** a lower reference while yaw builds means a larger over-rotation |e| during turn-in transients up to about 100 km/h.

### 6b. T416 @0x3D42A (1806 → 1178): inverse model (FACT)
- Consumer: dsc_iir_calc_d69a @0xD69A → 0x400470 / 0x4004A6.
- That feeds two places:
  - ayc_os_release_check @0xF79C+0x3EA (the steer-residual trigger)
  - ayc_torque_path_state @0xFD08+0x98 (torque term; T from 0x3D0AE / 0x3D0B8 by coding byte 0x40100E)
- It is also read by dsc_main_compute @0x107AC+0x2A0 (not decoded here).
- Stock 0x4004A6 stays within about ±12 in steady cornering.
- ZCP shifts it by exactly 4.906·a_y (a_y byte 0x400970): **+147 at 0.3 g, +294 at 0.6 g, +441 at 0.9 g**, which is 22% / 45% / 67% of the 655 margin, independent of speed.
- Only live from 14.41 to 100 km/h DSC-view. See the right panel of the ranking chart in §5.
- Absolute trigger distance also depends on 0x400310, whose identity is unknown; the chart assumes 0.

### 6c. T36E @0x3D382 (8024 → 12297): bar addend (FACT)
- Consumer: yaw_os_us_bars_update @0xE844 → F028 tail.
- No change while |0x400482| < 214.
- At x482 = 1000, the bar goes 2143 → 1987 at 40 km/h and 1920 → 1775 at 100 km/h.
- At x482 = 2000, the bar is 4–14% lower:
  - 20 km/h: 3833 → 3617
  - 40 km/h: 2779 → 2425
  - 60 km/h: 2837 → 2437
  - 80 km/h: 2918 → 2541
  - 100 km/h: 2818 → 2490
  - 140 km/h: 2544 → 2325
  - 180 km/h: 2380 → 2239
- 0x400482 comes from dsc_rate_calc_d3c8 @0xD3C8: a filtered yaw-derived minus measured lateral acceleration. INFERENCE: 214 ≈ 0.053 g.
- This means **earlier** entry under that sideslip-rate signal. It is the one ZCP edit that lowers a bar.

### 6d. Static reference: B @0x3E8C0 (1565 → 2400), A @0x3E8A4, T0 @0x3E888 (FACT)
- **B** moves the static reference 0x400972 by +1.5% / +5.5% / +11% / +17% / +22% / +31% / +37% at 20 / 40 / 60 / 80 / 100 / 140 / 180 km/h, 0.6 g. For example, at 100 km/h it goes 4280 → 5228. That is ≈ the ZCP dynamic steady state.
  - It reaches onset only as the 17-tick seed of 0x400474, so it has no steady onset effect.
  - Counter-steer gate dsc_state_compute_10020: the δ at which |r_ref| > 1047 falls, 403 → 330 at 100 km/h and 484 → 353 at 180 km/h, so the gate arms at smaller steering angles.
  - Yaw-offset adaptation 0x2559C: ±0.1 count per 10 ticks.
  - Plausibility: 0x28E7C.
- **A**: only 10 of 420 dense points changed, by rounding.
- **T0**: wheel-speed yaw 0x400A0E/A10 is −2.6% (11400 → 11100). It feeds ayc_actuator_compute @0x2A68C, lat_est and tcs, with no onset compare found.

### 6e. T3 @0x3E8DC, T4 @0x3E8F8: r_est_eval @0x26258 (FACT)
- The output 0x400A70 has **no readers**.
- The |r_est| − |0x400A12| > 698 comparison only feeds plausibility counters into 0x400AC3 bit7.
- T4 cuts the a_y term by 35% (−4576 → −2976 at 100 km/h 0.6 g).
- T3 changed 26 of 170 dense points, by rounding.

### 6f. T486 @0x3D49A, T4A2 @0x3D4B6: wheel-speed yaw estimates (FACT)
- dsc_iir_calc_112b0 @0x112B0 → D57E/D4CC: 0x400314/0x4004B4 vs measured yaw, threshold 698 (0x3D080), counter 0x4004BA.
- Δ is +3 to +22 counts, ≤ 3% of the threshold.

### 6g. T38A @0x3D39E, T3A6 @0x3D3BA, T3C2 @0x3D3D6: learned side factor (FACT path, magnitude unknown)
- **Path:**
  - wheel_side_state_step @0x13106 computes est = v·T3C2/(v/2 + T38A·1024/v − δ·T3A6/(yaw + 6·x482/100)).
  - The estimate is accepted only if (40·n14 − 72) < est − 1024 < (72 + 40·n13), with nibbles from coding 0x401022/0x401024.
  - Accepted values accumulate (0x4004D8/DC) into NVM.
  - nvm_param_calc_1305c @0x1305C, using eeprom_block_read(12, 0x4004F6, 4), loads 0x4004DE/E2 = 1024 + 4·byte.
  - mdm_wheel_side_state @0x12E44 selects 0x4004E6 (left, right, or the average).
  - D98C scales its terms by 0x4004E6/1024.
- **Learner estimate (est − 1024):**
  - Car following the stock reference: stock cells +14 to +78; all 3 ZCP cells +490 to +651. With nibbles = 0 these would be rejected (outside ±72), which is INFERENCE because the nibbles are unknown.
  - Car following the ZCP reference: ZCP cells +10 to +77; stock cells −198 to −229.
- **Sensitivity of 0x400474 to 0x4004E6** (FACT, bit0 = 1, 0.6 g), stock / ZCP reference:

| DSC-view km/h | e6 = 922 | e6 = 1024 | e6 = 1126 |
|---|---|---|---|
| 20 | 21311/21630 | 21190/21510 | 21097/21418 |
| 80 | 5609/6613 | 5300/6178 | 5074/5883 |
| 100 | 4550/5640 | 4238/5195 | 4011/4857 |
| 180 | 2722/3835 | 2362/3283 | 2333/3018 |

A ±10% learned factor moves the reference by about as much as the whole ZCP set at 80–180 km/h. This lever's actual size depends on the NVM bytes. It is a general sensitivity lever on the reference. Nothing here ties it to interventions in one turn direction: the logged interventions were two-sided.

## 7. One-at-a-time vs all-together, and interactions
- **FACT.** At 0.6 g up to 100 km/h, the effects are close to additive: the sum of OATs is within 8% of the all-together Δ (for example +956 vs +957 at 100 km/h).
- **FACT.** At 0.3 g the sum of OATs undershoots by 3–43%: +250 vs +293 at 40 km/h, +305 vs +408 at 80 km/h, +250 vs +437 at 180 km/h.
- **FACT.** At 140–180 km/h, 0.6 g, the sum of OATs overshoots: +1366 vs +1037, and +1178 vs +921.
- **FACT.** At 0.9 g it is strongly non-additive, because the branch selection (linear / saturated, T566·T60E·μ) flips. The sum is 2–4× the all-together value, and at 180 km/h it is −1777 vs +277.
- LOO (revert one cell from full ZCP) is in the CSV "steady_where" field. T5D6 LOO is +1154 at 140 km/h 0.6 g, larger than the all-together +1037.
- **FACT.** The two trigger paths are independent and OR'ed into 0x400932 bit0:
  - dynamic reference / bar (T5D6, T566, …, T36E)
  - steer residual (T416)
- **FACT.** 0x4004E6 multiplies inside D98C, so the learned factor scales the whole dynamic-model effect.
- **FACT.** Only the full 30-cell set matches check word CCE4DB57. Any partial edit (every OAT/LOO row) gives an image whose check word does not validate. Those rows are theoretical sensitivity only, not a flashable configuration.

## 8. Zero-effect / non-evidenced list
- **Read by code, Δ = 0 observed everywhere (FACT for the scenarios run):** T5BA 0x3D5CE, T67E 0x3D692, T6B6 0x3D6CA, T6EE 0x3D702.
- **No path to an onset decision found (FACT):** T0 0x3E888, A 0x3E8A4, T3 0x3E8DC, T4 0x3E8F8, T486 0x3D49A, T4A2 0x3D4B6.
- **B 0x3E8C0:** indirect only (seed, counter-steer gate, offset adaptation, plausibility).
- **Indirect, magnitude not evidenced:** T38A 0x3D39E, T3A6 0x3D3BA, T3C2 0x3D3D6, via NVM 0x4004E6.
- **Check word 0x3FCE4:** no DSC effect. It is integrity only.

## 9. Open unknowns
1. The car's NVM bytes behind 0x4004DE / 0x4004E2, the learned side factors that 0x4004E6 selects. They set the size of the 0x4004E6 lever in §6g, a general sensitivity lever on the dynamic reference; the stored values are unknown.
2. Coding nibbles 0x401022 / 0x401024, which set the learner's acceptance window.
3. The identity and typical values of 0x400310 (residual offset) and 0x400330 (T416 trigger gate).
4. In-car μ 0x40033B. All runs used 100, and the saturation sweep also used 60.
5. The 0x40034E bit1 rate-dependent IIR mode, possibly where T5BA/T67E/T6B6/T6EE act.
6. The units of δ 0x400950 and the a_y byte 0x400970. The 349 counts per °/s and 0.01 g are INFERENCE.
7. The meaning of the dsc_state_compute_10020 counter-steer state, and the dsc_main_compute @0x107AC+0x2A0 use of 0x4004A6.
8. Debounce/tick counts on top of the |e| > bar comparison were not modelled. The onset figures are comparator thresholds.

## 10. Files
- [e46_m3_mk60_818_3_zcp_dsc_sensitivity.csv](e46_m3_mk60_818_3_zcp_dsc_sensitivity.csv): one row per cell.
- [e46_m3_mk60_818_3_zcp_dsc_sensitivity_onset_vs_speed.svg](e46_m3_mk60_818_3_zcp_dsc_sensitivity_onset_vs_speed.svg): OS entry yaw vs DSC-view speed, stock vs ZCP.
- [e46_m3_mk60_818_3_zcp_dsc_sensitivity_ranking.svg](e46_m3_mk60_818_3_zcp_dsc_sensitivity_ranking.svg): per-cell ranking, plus the T416 steer residual vs its 655 margin.
- The emulator and raw run data are not included.
