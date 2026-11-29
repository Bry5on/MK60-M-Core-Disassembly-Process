# E46 MK60 818.3 (M3): full dataset-10 edit list, ZC5 to ZCP

2026-11-29. This is an analysis list only. No modified BIN was written. Companion CSV: `e46_m3_mk60_818_3_zcp_dataset10_edit_list.csv`.

- E46 MK60 818.3 (M3) ZC5 image (ident `AUPY2681.ZC5`) at 0x3DB09, MD5 `7febd4b26eab79154411efc96c035b11`.
- E46 M3 ZCP MK60 817.3 image, MD5 `eb96ce52a2acbc9cd9e6e83c07e06f70`.

## How the cells were checked
- **Index (FACT):** every table is indexed by dataset index k (0x40100F, the BAUART coding field). Each consumer reads it as `ld.b (0x40100E,1)` and then steps through the table:
  - 14-slot tables: by `ixh` or `lsli 1` + `addu`, so dataset 10 = base + 0x14.
  - The y-curve: by `lsli 3`, so set 10 = 0x3D74A + 0x50.
  - The two index registers that get reused (0x3D59E, 0x3D3A6) were followed. There are no calls or other branches into those windows.
- **Alignment (FACT):** the ZCP copy of each table is at +0x654 (the 0x3E8xx group) or +0x4C0 (the 0x3D3xx–0x3D7xx group). For every table, all 13 slots other than dataset 10 match exactly between the two images. For the curve, all 13 other y-sets and all x-points match. So no cell is ambiguous, and none was left out.
- **Scope:** 30 cells, all 16-bit big-endian halfwords:
  - A, B and T4, as originally requested.
  - T0 and T3, which were not previously singled out but which also differ.
  - The 22 tables.
  - 3 of the 4 points of the 0x3D79A curve. The 4th point is 0 in both images.
  - Cells that are already identical are left out.

## Cells (addr: stock -> ZCP)
```
0x3E888: 0026 -> 0025   (38 -> 37)  T0
0x3E8A4: 0736 -> 0735   (1846 -> 1845)  A
0x3E8C0: 061D -> 0960   (1565 -> 2400)  B
0x3E8DC: 0736 -> 0735   (1846 -> 1845)  T3
0x3E8F8: 0083 -> 00C9   (131 -> 201)  T4
0x3D382: 1F58 -> 3009   (8024 -> 12297)  T36E bar-branch v_ch term
0x3D39E: 50E2 -> 62DA   (20706 -> 25306)  T38A
0x3D3BA: 2CFF -> 3706   (11519 -> 14086)  T3A6
0x3D3D6: 0115 -> 0145   (277 -> 325)  T3C2
0x3D42A: 070E -> 049A   (1806 -> 1178)  T416 inverse-model understeer term
0x3D49A: 013A -> 013C   (314 -> 316)  T486
0x3D4B6: 0141 -> 0142   (321 -> 322)  T4A2
0x3D55E: C620 -> C764   (-14816 -> -14492)  T54A dynamic ref-yaw model coeff
0x3D57A: 18AC -> 13D4   (6316 -> 5076)  T566 dynamic ref-yaw model coeff
0x3D596: 397F -> 3AB8   (14719 -> 15032)  T582 dynamic ref-yaw model coeff
0x3D5B2: 227C -> 229C   (8828 -> 8860)  T59E dynamic ref-yaw model coeff
0x3D5CE: 0C06 -> 0B51   (3078 -> 2897)  T5BA dynamic ref-yaw model coeff
0x3D5EA: 297F -> 33A6   (10623 -> 13222)  T5D6 dynamic ref-yaw model coeff
0x3D606: 0426 -> 052A   (1062 -> 1322)  T5F2 dynamic ref-yaw model coeff
0x3D622: 27DE -> 2896   (10206 -> 10390)  T60E dynamic ref-yaw model coeff
0x3D63E: 39DE -> 3AE2   (14814 -> 15074)  T62A dynamic ref-yaw model coeff
0x3D65A: 0ABD -> 0AB3   (2749 -> 2739)  T646 dynamic ref-yaw model coeff
0x3D692: 45BA -> 45BE   (17850 -> 17854)  T67E dynamic ref-yaw model coeff
0x3D6AE: 2DFB -> 2E26   (11771 -> 11814)  T69A dynamic ref-yaw model coeff
0x3D6CA: 03C7 -> 046C   (967 -> 1132)  T6B6 dynamic ref-yaw model coeff
0x3D6E6: F1C7 -> F133   (-3641 -> -3789)  T6D2 dynamic ref-yaw model coeff
0x3D702: 397F -> 3AB8   (14719 -> 15032)  T6EE dynamic ref-yaw model coeff
0x3D79A: 0000 -> 18EC   (0 -> 6380)  C74A ds10 low-pass y-curve point 0
0x3D79C: 0000 -> 18EC   (0 -> 6380)  C74A ds10 low-pass y-curve point 1
0x3D79E: 0000 -> 1369   (0 -> 4969)  C74A ds10 low-pass y-curve point 2
```

Consumers (names match the 818.3 catalog after the DSC vehicle-model corrections):
- T0, A, B: `r_ref_eval`@0x29606. A and B are also read by `r_ref_sibling`@0x29898.
- T3, T4: `r_est_eval`@0x26258.
- T36E: `yaw_os_us_bars_update`@0xE844.
- T38A, T3A6, T3C2: `wheel_side_state_step`@0x13106.
- T416: `inverse_single_track_model`@0xD69A (formerly `dsc_iir_calc_d69a`).
- T486, T4A2: `dsc_iir_calc_d4cc`@0xD4CC.
- T54A–T6EE and the C74A curve: `yaw_ref_dynamic_model`@0xD98C (formerly `yaw_os_bar_trip_filter`) and its twin @0xE070.

ZCP-side addresses for each cell are in the CSV column `zcp_ref_addr`.

## Check word
- **Range table (FACT):** the ZC5 image holds it at 0x3DA0C. Record 0 is [0x0, 0x2F8), with the vector word at 0x2F8. Record 9 is [0x300, 0x3FCE4), with the **main word at 0x3FCE4**.
- **Which range (FACT):** all 30 cells are in the main range. None is in the vector range.
- **Algorithm check (FACT):** left-shift MISR, poly 0x00400007, seed 0, big-endian 32-bit words, no final XOR. On the stock images it reproduces:
  - ZC5 vector word ADECA4C0
  - ZC5 main word 4527D066
  - ZCP main word E5A6292C over [0x300, 0x40318)
  - the earlier B-only figure A3981C2C
- **Result:** with all 30 cells applied, the main word at **0x3FCE4 changes from 4527D066 to CCE4DB57** (4 bytes, big-endian). The vector word at 0x2F8 stays ADECA4C0.
- **The check word CCE4DB57 is valid only for all 30 cells on ZC5.** Any subset needs its own recompute.
- It does **not** apply to the 9C3 image. That image has its own range table, and its tables sit 0x60 lower.

This is a comparison of the two images. It is not a procedure for programming a module.
