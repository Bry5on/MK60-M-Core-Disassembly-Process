# E46 M3 MK60 818.3 — ABS Low-µ Detection Chain

This note documents the ABS low-friction (low-µ) detection, axle latching, exit/recovery, and vehicle reference speed (`vref`) throttling chain identified in the E46 M3 MK60 `818.3` image.

## Memory Layout & Scaling

- **Per-wheel ABS state records (`abs_wheel_rec_fl`):** 4 × `0x40`-byte structs at `0x401700` (FL), `0x401740` (FR), `0x401780` (RL), `0x4017C0` (RR), indexed through `current_channel` (`0x400644`).
  - `wheel+0x15`: per-wheel low-µ flags (bits 0, 1, 2, 4).
  - `wheel+0x18`: wheel speed (`0.01 km/h` per LSB).
  - `wheel+0x2F`: sustained low-µ slip counter.
  - `wheel+0x37`, `wheel+0x38`: peak wheel re-acceleration metrics.
- **Vehicle reference speed (`abs_vref_speed`, `0x401038`):** `0.01 km/h` per LSB.
- **Estimated vehicle deceleration (`abs_ax_est`, `0x40103D`):** signed 8-bit value clamped to `[-128, 0]`. With the verified 7 ms main-task period, `1 LSB ≈ 0.0101 g` (so raw `-75 ≈ -0.75 g`, `-50 ≈ -0.50 g`).
- **Low-µ flags and counters:**
  - `0x401043` (`abs_lowmu_axle_flags`): bit 4 = both-front low-µ latch; bits 5/6 = lateral-g gate modifiers.
  - `0x401044` (`abs_lowmu_vref_timer`): timer governing the `-8` `vref` fall-rate phase (reset on ABS exit at `0x002532`).
  - `0x40105C` (`abs_lowmu_global_base`): base of global low-µ flag block; `+4` (`0x401060`, `abs_lowmu_global_flags`) holds bits 1, 4, 5, and `+5` (`0x401061`, `abs_lowmu_front_copy_flags`) mirrors `FL/FR+0x15` bit 2 (copied at `0x00141E`).
  - `0x4010C6` (`abs_lowmu_hang_cnt`, `[4]`): per-wheel slow-recovery hang tick counter (low nibble).
  - `0x4010D0` (`abs_lowmu_sustained_cnt`, `[4]`): per-wheel sustained low-µ counter/flags (bits 3:1).
  - `0x400920` (`abs_lat_accel_ay`): lateral acceleration signal used by the straight-line braking gate (updated at `0x0295D8` from `0x400968`).

## 1. Vehicle Deceleration Estimator (`0x00304E`)

Called from `wheel_post_frame` (`0x023A32`), `abs_decel_estimator` (`0x00304E`) computes `abs_ax_est` (`0x40103D`):
- `abs_wheel_accel_avg` (`0x002ECC`) averages filtered wheel acceleration (`wheel+0x20` / `wheel+0x1E`) across valid wheels into `0x40109E`, and normal operation sets `0x40103D = 0x40109E / 30`.
- When `abs_decel_est_state` (`0x40103C`) bits 3:2 reach front-ABS decel tracking state 2 and bits 1:0 == 3, `abs_front_decel_est` (`0x002D94`) computes `abs_front_ax_est` (`0x401042`) via `abs_decel_delta_v_calc` (`0x002D6C`: `((v_front_max - v_entry) * 4) / delta_ticks`, clamped `[-128, 0]`) and copies it to `0x40103D`.
- Separately, `abs_vref_slope_decel_est` (`0x00288C`) computes a secondary `vref`-slope deceleration into `0x401048` every 4 ticks.

## 2. Per-Wheel Detector (`0x0036B8`)

`abs_lowmu_wheel_detect` (`0x0036B8`, sole caller `0x0038F0` in `abs_lowmu_axle_latch`) evaluates two entry paths per wheel:
1. **Slow-recovery candidate (`wheel+0x15` bit 4):** requires the wheel in ABS (`wheel[0]` bit 4 == 0, bit 3 == 1), straight-line braking (`|0x400920| < 35`, or `< 50` when `0x401043` bit 5 or 6 is set), wheel speed `wheel+0x18 > 1000` (`10.00 km/h`), and either:
   - `(0x4010C6[w] & 0x0F) >= 10` with `wheel+0x37 < 24` and `wheel+0x38 < 16`, or
   - `(0x4010C6[w] & 0x0F) >= 14` with `wheel+0x38 < 26` and `wheel+0x37 < 21`.
2. **Sustained low-µ latch (`wheel+0x15` bits 0 and 1):** when `wheel[0]` bit 2 == 1, `wheel+0x2F >= 42`, and `0x4010D0[w]` bits 3:1 `>= 6` (or `>= 5` with `wheel+0x15` bit 4 already set). Bit 1 propagates to bit 2, and front bit 0 can propagate to the same-side rear wheel.

## 3. Axle Aggregator & Both-Front Latch (`0x0038CA`)

`abs_lowmu_axle_latch` (`0x0038CA`, sole caller `0x0015EC` in `abs_ctrl_loop_main`) runs `abs_lowmu_wheel_detect` and `abs_lowmu_wheel_exit` for each wheel, then evaluates two blocks that can promote a single flagged front wheel to the both-front latch (`0x401043` bit 4 and `0x401060` bits 1, 4, 5):
- **Block A (`0x00396E`):** latches both fronts when `abs_ax_est` (`0x40103D`) is weaker than `-75` (`-0x4B`).
- **Block B (`0x0039E0`):** latches both fronts when `abs_ax_est` (`0x40103D`) is weaker than `-50` (`-0x32`).

An AWD longitudinal-G override path (`abs_awd_ax_band_classify` `0x003378` and `abs_lowmu_awd_ax_override` `0x002198`, gated by `0x401074` bit 4) is present in the code but inactive on E46 M3 because `0x401074` bit 4 is unconditionally cleared.

## 4. Exit / Recovery (`0x00385C`, `0x0024BC`)

- `abs_lowmu_wheel_exit` (`0x00385C`, sole caller `0x0038F2`) clears `wheel+0x15` bits 0, 1, and 4 only when peak wheel re-acceleration `wheel+0x37` exceeds `62` (`0x3E`) on the front axle or `50` (`0x32`) on the rear axle (and clears `0x4010D0[w]` bits 0 and 4 above `44`).
- `abs_ctrl_exit_cleanup` (`0x0024BC`) clears the latch flags and resets `abs_lowmu_vref_timer` (`0x401044`) when ABS exits upon full brake release.

## 5. Braking Effects (`vref` Fall Rate & Reapply Timing)

While the low-µ flags are latched:
1. **`abs_vref_update` (`0x000660`):** caps the `vref` fall step to `-8` at `0x000ACC` while `abs_lowmu_vref_timer` (`0x401044`) is active, and to `-16` at `0x000B5C` (versus normal `-31`) for as long as the latch remains set.
2. **Front reapply/hold timing:** `abs_front_reapply_hold_a` (`0x0077D4`, at `0x0077F4`) forces front return value `12`, and `abs_front_reapply_hold_b` (`0x007F38`, at `0x007FAA`) adds `+5` ticks of hold.
3. **Step parameter & slip target curve:** `0x005114` switches to a reduced step parameter, and `abs_lowmu_slip_target_curve` (`0x00A110`, at `0x00A15C`/`0x00A1D2`/`0x00A24C`/`0x00A42A`) alters the curve interpolated from `0x3CEC0`.
4. **External readers:** no DSC/AYC, CAN TX, fault-monitor, or Safety ASIC readers reference `0x401043` bit 4 or `0x401060` bits 1/4/5. The only outside-ABS reader of `0x401043` bit 4 is at `0x02457E` inside `0x024198`.

## 818.3 vs 817.3 Structural Correspondence

All ABS functions in `0x000660`–`0x00A110` are opcode-identical at identical addresses between `818.3` and `817.3`, with the ABS SRAM control block shifted by `-0x30` (`0x401030..0x401100` in `818.3` vs `0x401060..0x401130` in `817.3`) and the lateral-acceleration block shifted by `-0x28` (`0x400920` vs `0x400948`).
