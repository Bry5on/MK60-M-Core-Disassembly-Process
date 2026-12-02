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
- [e46_mk60_zcp_edit_list_vs_nonm.csv](e46_mk60_zcp_edit_list_vs_nonm.csv): the same cells, with the 820.3 (non-M) same-index column and the effect notes.
- [e46_mk60_dataset_slot_by_image.md](e46_mk60_dataset_slot_by_image.md): dataset slot versus coding name, by image.
- The emulator and raw run data are not included.

## Comparison with E46 MK60 820.3 (non-M), and the sign of each cell

v4 — 2026-12-01. Companion CSV: [e46_mk60_zcp_edit_list_vs_nonm.csv](e46_mk60_zcp_edit_list_vs_nonm.csv). Slot map: [e46_mk60_dataset_slot_by_image.md](e46_mk60_dataset_slot_by_image.md). Earlier CSV/addition versions and the 2026-11-29 edit list are unchanged.

All speeds below are MK60 DSC-view speed. **FACT** means read from a dump or from the 818.3 code / its emulated arithmetic. **INFERENCE** is labelled where it appears.

### Dumps used (FACT)

| Image | Ident string in the calibration tail | Role in this table |
|---|---|---|
| E46 MK60 818.3 (M3) | `AUPY2681.ZC5` | Stock M3 dataset-10 (BAUART_MK60 = csl (value 10)) values (the original “stock” column) |
| E46 MK60 817.3 (M3 ZCP) | `AWPY3381.ZC4` | ZCP dataset-10 (BAUART_MK60 = csl (value 10)) values |
| E46 MK60 820.3 (non-M) | `APPY2782.KC8` | Non-M values, from homologous tables |

A fourth 818.3 M3 image, ident `AUPY3482.9C3`, has the **same 30 dataset-10 (BAUART_MK60 = csl (value 10)) values** as `AUPY2681.ZC5`, with those cells shifted **−0x60** (B is at `0x3E860` rather than `0x3E8C0`). It is a later 818.3 M3 software level, not a non-M image.

**Not on hand for this comparison:** the E46 MK60 811.3 (non-M) image identified in earlier notes as `ASPY1681.XC3`, and any MK60 dump labelled as ZHP. No ZHP-specific values are reported.

### Does dataset 10 (BAUART_MK60 = csl (value 10)) mean M3 and ZCP / CSL?

**Yes, for M3 and CSL coding. ZCP uses that same index; it is not a different slot.**

- **FACT.** On 818.3, `k_ds` is packed coding record `0xA3` byte 1, bits 4:0 (`0x40100F`). The keyword is `BAUART` / `BAUART_MK60`.
- **FACT.** The E46 `MK60.C06` daten (the M3 coding index) lists only three `BAUART` werts: **10** (`coupe_s`), 11 (`coupe`), 12 (`cabrio`).
- **FACT.** The example M3 C06 traces, and a saved “stock M3 rack” C06 file, all read BAUART_MK60 = csl (value 10). That is the C06 data-10 slot (BAUART_MK60 = csl (value 10)). **[I]** only that the pack name `coupe_s` and the trace name `csl` are the same slot; either way the packed value is 10.
- **FACT.** ZCP is a firmware column, not a different `k_ds`. The same wert (BAUART_MK60 = csl (value 10)) selects dataset 10 (BAUART_MK60 = csl (value 10)) on both images: stock 818.3 has `B = 1565` there, 817.3 ZCP has `B = 2400`. Coding BAUART_MK60 = csl (value 10) on an 818.3 flash does not install the ZCP numbers.

**Non-M:** the 820.3 image has a slot that is the same index 10 (same slot, BAUART_MK60 not read) (and 15 slots in these tables). A live non-M module’s coded `k_ds` was not read. A 2022 wagon C04 trace (a different coding index, not this 820.3 unit) shows `BAUART_MK60 = touring_s`, not `csl`. In the same daten pack, C03/C04/C05 list `coupe_m` as data **8**, not 10. That is not evidence that index 10 is absent from the 820.3 flash, or that it cannot be selected; it is only evidence that typical non-M daten werts, and one wagon trace, are not the C06 data-10 / `csl` slot.

Body-style coding (`BAUART`) and steering-ratio coding (`LENKWINKELKENNLINIE_2`) are different settings. The steering-ratio werts (`wert_02` = non-M set 2, `wert_04` = CSL/ZCP set 4, `wert_05` = M3 standard set 5) select a steering-ratio *set*, not the A / B slot. The 820.3 non-M image has only steering sets 1–3 (set 2 is the non-M map). That does not tell us which A / B slot a real non-M car uses. See [e46_mk60_dataset_slot_by_image.md](e46_mk60_dataset_slot_by_image.md).

### How the 820.3 cells were matched (FACT)

The 818.3 / 817.3 tables are **14** signed 16-bit slots (indices 0–13), with dataset 10 (BAUART_MK60 = csl (value 10)) at `base+0x14`. That is the M3 slot (`k_ds` = 10 (BAUART_MK60 = csl (value 10)), `BAUART_MK60` = `csl` / `coupe_s` on the example C06 car).

The 820.3 homologous tables are **15** signed 16-bit slots (indices 0–14), packed on a 0x1E stride in the same clusters. Each table was found by a unique match of the first four slot values against the 818.3 column, then confirmed by packing with its neighbours. Two arithmetic checks on dataset 10 (BAUART_MK60 = csl (value 10)) agree with the same physical roles as on 818.3:

- T416[10] = 1297 and `round(2826000 / B[10])` = `round(2826000 / 2179)` = 1297
- T36E[10] = 11146, versus `5.12 × 2179` = 11156.48 (10 counts, the same ~5.12·B relation seen on 818.3)

The non-M column is the **same slot, BAUART_MK60 not read** (`base+0x14`), for a same-index comparison — not a claim that index 10 cannot be selected.

Slots 0–3 and 5–9 of most of these tables, including B, are identical between 818.3 (M3) and 820.3 (non-M). Slots 4 and 10–13 differ, and 820.3 has an extra slot 14.

The three C74A y-points (`0x3D79A` / `0x3D79C` / `0x3D79E`, x = 2000 / 4000 / 8000) have **no homologous 4-knot curve** with those x-values in the 820.3 calibration tail (byte search). They are marked not comparable.

The effect column is from the **E46 MK60 818.3 (M3)** disassembly and isolated-function emulation, with the road-wheel angle at `0x400950` held fixed (the steering-ratio path `steer_ratio_convert` @0x25062 is not varied). Whether 820.3 uses each homologous table in identical formulas was not re-traced; the value match and the T416 / T36E relations above are the evidence of the same calibration roles.

### Headline numbers (FACT, dataset 10 (BAUART_MK60 = csl (value 10)) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3)

`v_ch = √(32·A·B)/100` km/h is the closed-form unit used in the earlier 818.3 write-up of `r_ref_eval` @0x29606.

| Cell | 818.3 addr | M3 stock | ZCP | 820.3 addr | non-M (same slot, BAUART_MK60 not read) | non-M − M3 | Notes |
|---|---|---|---|---|---|---|---|
| T0 | 0x3E888 | 38 | 37 | 0x3E7B8 | 38 | 0 | 820.3 table base 0x3E7A4 |
| A | 0x3E8A4 | 1846 | 1845 | 0x3E7D6 | 1842 | -4 | 820.3 table base 0x3E7C2 |
| B | 0x3E8C0 | 1565 | 2400 | 0x3E7F4 | 2179 | 614 | 820.3 table base 0x3E7E0 |
| T3 | 0x3E8DC | 1846 | 1845 | 0x3E812 | 1842 | -4 | 820.3 table base 0x3E7FE |
| T4 | 0x3E8F8 | 131 | 201 | 0x3E830 | 182 | 51 | 820.3 table base 0x3E81C |
| T36E | 0x3D382 | 8024 | 12297 | 0x3D44C | 11146 | 3122 | 820.3 table base 0x3D438 |
| T38A | 0x3D39E | 20706 | 25306 | 0x3D47A | 18712 | -1994 | 820.3 table base 0x3D466 |
| T3A6 | 0x3D3BA | 11519 | 14086 | 0x3D498 | 10434 | -1085 | 820.3 table base 0x3D484 |
| T3C2 | 0x3D3D6 | 277 | 325 | 0x3D4B6 | 359 | 82 | 820.3 table base 0x3D4A2 |
| T416 | 0x3D42A | 1806 | 1178 | 0x3D510 | 1297 | -509 | 820.3 table base 0x3D4FC |
| T486 | 0x3D49A | 314 | 316 | 0x3D588 | 302 | -12 | 820.3 table base 0x3D574 |
| T4A2 | 0x3D4B6 | 321 | 322 | 0x3D5A6 | 304 | -17 | 820.3 table base 0x3D592 |
| T54A | 0x3D55E | -14816 | -14492 | 0x3D65A | -14870 | -54 | 820.3 table base 0x3D646 |
| T566 | 0x3D57A | 6316 | 5076 | 0x3D678 | 6982 | 666 | 820.3 table base 0x3D664 |
| T582 | 0x3D596 | 14719 | 15032 | 0x3D696 | 14600 | -119 | 820.3 table base 0x3D682 |
| T59E | 0x3D5B2 | 8828 | 8860 | 0x3D6B4 | 8785 | -43 | 820.3 table base 0x3D6A0 |
| T5BA | 0x3D5CE | 3078 | 2897 | 0x3D6D2 | 4409 | 1331 | 820.3 table base 0x3D6BE |
| T5D6 | 0x3D5EA | 10623 | 13222 | 0x3D6F0 | 9612 | -1011 | 820.3 table base 0x3D6DC |
| T5F2 | 0x3D606 | 1062 | 1322 | 0x3D70E | 961 | -101 | 820.3 table base 0x3D6FA |
| T60E | 0x3D622 | 10206 | 10390 | 0x3D72C | 10196 | -10 | 820.3 table base 0x3D718 |
| T62A | 0x3D63E | 14814 | 15074 | 0x3D74A | 10465 | -4349 | 820.3 table base 0x3D736 |
| T646 | 0x3D65A | 2749 | 2739 | 0x3D768 | 2332 | -417 | 820.3 table base 0x3D754 |
| T67E | 0x3D692 | 17850 | 17854 | 0x3D7A4 | 17854 | 4 | 820.3 table base 0x3D790 |
| T69A | 0x3D6AE | 11771 | 11814 | 0x3D7C2 | 11713 | -58 | 820.3 table base 0x3D7AE |
| T6B6 | 0x3D6CA | 967 | 1132 | 0x3D7E0 | 1253 | 286 | 820.3 table base 0x3D7CC |
| T6D2 | 0x3D6E6 | -3641 | -3789 | 0x3D7FE | -3053 | 588 | 820.3 table base 0x3D7EA |
| T6EE | 0x3D702 | 14719 | 15032 | 0x3D81C | 14600 | -119 | 820.3 table base 0x3D808 |
| C74A p0 | 0x3D79A | 0 | 6380 | — | not comparable | — | no homologous 4-knot y-curve with x=2000/4000/8000/20000 was found in the 820.3 dump (FACT, byte search of the calibration tail) |
| C74A p1 | 0x3D79C | 0 | 6380 | — | not comparable | — | no homologous 4-knot y-curve with x=2000/4000/8000/20000 was found in the 820.3 dump (FACT, byte search of the calibration tail) |
| C74A p2 | 0x3D79E | 0 | 4969 | — | not comparable | — | no homologous 4-knot y-curve with x=2000/4000/8000/20000 was found in the 820.3 dump (FACT, byte search of the calibration tail) |
| check word | 0x3FCE4 | 1160237158 | 3437550423 | — | not comparable | — | different image, different storage; integrity only |

Characteristic speed from A and B at index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3): M3 stock `v_ch` = 96.15 km/h; ZCP = 119.04 km/h; 820.3 non-M = 113.33 km/h (FACT arithmetic; km/h scaling as in the 818.3 r_ref write-up).

**What stands out**

- **B** (the `v_ch` term): M3 1565, ZCP 2400, non-M (same slot, BAUART_MK60 not read) **2179**. Same-index non-M sits between stock M3 and ZCP, closer to ZCP than to stock M3 (+614 vs the ZCP’s +835). T4, T36E and T416 move with B on all three images (T4 131 / 201 / 182; T416 1806 / 1178 / 1297).
- **T5D6**, the dominant dynamic-reference gain on 818.3, does **not** follow that pattern: M3 10623, ZCP 13222, non-M (same slot, BAUART_MK60 not read) **9612** (below stock M3, not between M3 and ZCP).
- **T62A** is also far from both M3 and ZCP at index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3) (14814 / 15074 / **10465**).
- **A** and **T3** barely move (1846 / 1845 / 1842).
- On B, and on most other tables, the shared slots 0–3 and 5–9 are the same numbers as stock M3; the 820.3 difference is concentrated in slots 4 and 10–14. A non-M car whose coded `k_ds` landed in a shared slot would therefore not show the index-10 B=2179 figure.

### B, T5D6, T416 and T36E — full columns (FACT)

Index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3) is marked with `*`. 818.3 / 817.3 stop at index 13; 820.3 has index 14.

**B**

| idx | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10* | 11 | 12 | 13 | 14 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| M3 818.3 `0x3E8AC` | 1591 | 1726 | 1591 | 1993 | 2053 | 1343 | 1548 | 1973 | 1548 | 1655 | **1565** | 1557 | 1673 | 1833 | — |
| ZCP 817.3 `0x3EF00` | 1591 | 1726 | 1591 | 1993 | 2053 | 1343 | 1548 | 1973 | 1548 | 1655 | **2400** | 1557 | 1673 | 1833 | — |
| non-M 820.3 `0x3E7E0` | 1591 | 1726 | 1591 | 1993 | 1712 | 1343 | 1548 | 1973 | 1548 | 1655 | **2179** | 2302 | 2608 | 2427 | 1411 |

**T5D6** (820.3 base `0x3D6DC`)

| idx | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10* | 11 | 12 | 13 | 14 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| M3 | 8641 | 8602 | 8641 | 8864 | 10509 | 9434 | 9037 | 9572 | 9037 | 8962 | **10623** | 12999 | 13091 | 12233 | — |
| ZCP | 8641 | 8602 | 8641 | 8864 | 10509 | 9434 | 9037 | 9572 | 9037 | 8962 | **13222** | 12999 | 13091 | 12233 | — |
| non-M | 8641 | 8602 | 8641 | 8864 | 13140 | 9434 | 9037 | 9572 | 9037 | 8962 | **9612** | 10592 | 11253 | 9598 | 8632 |

**T416** and **T36E** at index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3): M3 1806 / 8024, ZCP 1178 / 12297, non-M 1297 / 11146 (full columns for T416 and T36E follow the same pattern: shared slots 0–3 and 5–9 match stock M3; index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3) differs).

### Sign of an increase, steering ratio held fixed

Road-wheel angle is held fixed. The **effect** column is one plain sentence a driver or tuner can read. Addresses, function names, and the 17-tick / dynamic-vs-static caveat are in the CSV `effect_detail` column, not here. Runs were at 0.3 / 0.6 / 0.9 g.

| Cell | If the cell increases (steering held fixed) |
|---|---|
| T0 | Higher = a slightly larger yaw estimate from the wheel-speed sensors; no evidenced effect on when DSC intervenes. |
| A | Higher = the yaw model expects less rotation (lower reference yaw), so oversteer looks later and understeer earlier in that model. The ZCP change is only one count (1846→1845), so the practical effect is tiny. |
| B | Higher = the yaw model expects more rotation (higher reference yaw), so oversteer intervention comes later and understeer earlier in that model; the gap vs stock is large by about 0.6 g and grows with speed. |
| T3 | Higher = a lower second yaw estimate (the length term); no evidenced effect on when DSC intervenes. |
| T4 | Higher = that second yaw estimate takes less account of lateral g; no evidenced effect on when DSC intervenes. |
| T36E | Higher = DSC steps in earlier when the car is already sliding sideways at a rising rate. |
| T38A | No evidenced direct effect on when DSC intervenes (feeds a learned left/right factor that may or may not get stored). |
| T3A6 | No evidenced direct effect on when DSC intervenes (feeds that same learned left/right factor; direction depends on steering sign). |
| T3C2 | No evidenced direct effect on when DSC intervenes (feeds that same learned left/right factor; higher would raise the estimate if it were stored). |
| T416 | Higher = the separate steer-residual trigger fires later / harder (14.41–100 km/h, seen at 0.3–0.9 g). |
| T486 | Higher = a slightly different front wheel-speed yaw estimate; no evidenced effect on when DSC intervenes. |
| T4A2 | Higher = a slightly different rear wheel-speed yaw estimate; no evidenced effect on when DSC intervenes. |
| T54A | Higher = later oversteer / earlier understeer intervention (0.3–0.9 g steady), by raising the live yaw reference. |
| T566 | Higher = earlier oversteer intervention at about 0.9 g; no evidenced steady effect at 0.3–0.6 g. |
| T582 | Higher = earlier oversteer / later understeer intervention (0.3–0.9 g steady), by lowering the live yaw reference. |
| T59E | Direction of any intervention effect is not evidenced (small, and the sign is not consistent). |
| T5BA | Direction of any intervention effect is not evidenced (no change in any test run). |
| T5D6 | Higher = later oversteer / earlier understeer intervention (0.3–0.9 g steady), by raising the live yaw reference. This is the main lever. One sign flip at 180 km/h, 0.9 g. |
| T5F2 | No evidenced effect on steady intervention; in transients, higher values raised the live yaw reference (later oversteer in those transients). |
| T60E | No evidenced effect on steady intervention; in transients, higher values raised the live yaw reference (later oversteer in those transients). |
| T62A | Higher = earlier oversteer / later understeer intervention in almost every 0.3–0.9 g steady point (one exception at 140 km/h, 0.6 g). |
| T646 | Higher = later oversteer / earlier understeer intervention in almost every 0.3–0.9 g steady point (one exception at 140 km/h, 0.6 g). |
| T67E | Direction of any intervention effect is not evidenced (no change in any test run). |
| T69A | Direction of any intervention effect is not evidenced (small, and the sign is not consistent). |
| T6B6 | Direction of any intervention effect is not evidenced (no change in any test run). |
| T6D2 | Higher = later oversteer / earlier understeer intervention in almost every 0.3–0.9 g steady point (one exception at 180 km/h, 0.6 g). Generally works against T5D6 at high speed. |
| T6EE | Direction of any intervention effect is not evidenced (no change in any test run). |
| C74A p0 | No evidenced effect on steady intervention; large transient-only effect at 20 km/h. |
| C74A p1 | No evidenced effect on steady intervention; in 40–60 km/h transients, higher values lowered the live yaw reference (earlier oversteer during turn-in [I]). |
| C74A p2 | No evidenced effect on steady intervention; in 80–100 km/h transients, higher values lowered the live yaw reference (earlier oversteer during turn-in [I]). |
| Check word | No effect on intervention (checksum only). |

A note on A and B, because v2 was misleading: both **do** change the yaw model (higher B raises the reference yaw; higher A lowers it). That is the shift used in the earlier intervention-gap vs stock work, which was large by about 0.6 g. Isolated emulation also found that A and B only *seed* the live dynamic reference for 17 ticks, so they do not by themselves hold the steady live threshold. Those two facts are not in conflict. v2 led with only the second and looked like a contradiction. Detail is in `effect_detail`.

The plain effect line, the technical detail, and the 820.3 addresses are in [e46_mk60_zcp_edit_list_vs_nonm.csv](e46_mk60_zcp_edit_list_vs_nonm.csv). No onset-versus-speed chart is included for the non-M image: 820.3 was not emulated, and 818.3 addresses do not apply to that build.
