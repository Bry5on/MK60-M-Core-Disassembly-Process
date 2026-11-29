# E46 MK60 818.3 (M3): DSC vehicle-model catalog corrections

2026-11-29. Corrections from a listing walkthrough of the vehicle model and OS/AYC activation chain. This is a name-catalog update, not a procedure for writing a BIN or a car.

Catalog: 1292 → 1298 rows (1117 functions unchanged, 175 → 181 labels).

## Function renames

Old name kept in basis as `formerly X`.

| Addr | Formerly | New | Conf |
|---|---|---|---|
| 0x025062 | `yaw_actuator_calc_25062` | `steer_ratio_convert` | [C] |
| 0x02559C | `yaw_actuator_calc_2559c` | `yaw_offset_comp` | [C] |
| 0x024F24 | `yaw_set_24f24` | `steer_angle_intake` | [C] |
| 0x00D69A | `dsc_iir_calc_d69a` | `inverse_single_track_model` | [I] |
| 0x00D98C | `yaw_os_bar_trip_filter` | `yaw_ref_dynamic_model` | [I] |
| 0x0181AE | `s32_sign_to_bool_raw` | `s32_sign` | [C] |

- `steer_ratio_convert` writes road-wheel angle 0x400950 from offset-corrected steer angle 0x40094E and coding set k at 0x401014 (record byte 13 & 7).
- `yaw_offset_comp` is 0x1F3 yaw compensation: 0x400978 = clamp(0x400976 − 0x40097A/10, ±31415).
- `steer_angle_intake` copies `steer_angle` 0x4007AA to 0x40094C and a q8 IIR (k=245) into 0x4009E0.
- `inverse_single_track_model` forms the steer angle implied by measured yaw and a_y (0x400470) and the residual 0x4004A6.
- `yaw_ref_dynamic_model` writes the OS reference 0x400474 (not a bar-trip filter). Confidence is [I] because the exact state equations are not fully decoded; the previous [C] name was wrong.
- `s32_sign` returns ±1, not 1/0. The previous “raw bool” reading was wrong.

## RAM labels

Existing labels were updated only when the walkthrough identity is clearly better. New labels were added when the address was absent. `formerly X` is recorded in the basis for updates.

### Updated

| Addr | Formerly | New | Conf | Why clearly better |
|---|---|---|---|---|
| 0x400474 | `yaw_os_corr_filtered` | `yaw_ref_dynamic` | [C] | It is the dynamic-model OS reference, not a filtered correction. |
| 0x400922 | `yaw_vs_bar` | `yaw_meas_filt` | [C] | IIR(0x400978, k=204); filtered measured yaw, not only a bar-compare term. |
| 0x400936 | `yaw_os_err_ctrl` | `yaw_os_error_abs` | [C] | Identity is \|0x400934\| (absolute OS error). |
| 0x400938 | `yaw_ctrl_steer_term` | `yaw_err_rate` | [C] | IIR error-rate term; the [?] steer-term reading was wrong. |
| 0x400932 | `yaw_ctrl_active_flags` | `dsc_active_flags` | [C] | bit0 feeds 0x153 DSC Active and the valve/actuator path, not only yaw-ctrl. |
| 0x400480 | `ayc_vref_gate` | `dsc_ref_speed` | [C] | DSC reference speed (0x401038 idle; mean of 0x400478/0x40047A when active). |

### Added

| Addr | Name | Conf |
|---|---|---|
| 0x40097A | `yaw_offset_learned` | [C] |
| 0x40097E | `steer_offset_learned` | [C] |
| 0x400950 | `road_wheel_angle` | [C] |
| 0x400470 | `steer_implied_inverse` | [C] |
| 0x4004A6 | `steer_residual_inverse` | [C] |
| 0x401014 | `coding_steer_set` | [C] |

### Skipped

- 0x40100F stays `k_ds` [C]. Proposed `coding_dataset_idx` is not clearly better: `k_ds` is already the established dataset index (coding byte 1 & 0x1F). Basis was enriched to note that it also selects 35+ 14-slot tables, not only T0/A/B/T3/T4.

Basis text in a few other catalog rows that still named the old symbols was updated to the new names. Twin symbols `yaw_os_bar_trip_filter_twin`@0xE070 and `yaw_os_corr_filtered_twin`@0x4004C2 were left as-is (unused copies).
The companion dataset-10 ZC5-to-ZCP comparison is `e46_m3_mk60_818_3_zcp_dataset10_edit_list.md` (and `.csv`). The check word CCE4DB57 is valid only for all 30 cells on ZC5.
