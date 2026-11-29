# E46 MK60 818.3 (M3) — high-yield name batch (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Names were assigned from the listing itself and applied on a working copy of the existing Ghidra recovery (`analyzeHeadless -noanalysis`). Nothing was written to a BIN or a car.

Companion: `e46_m3_mk60_818_3_function_names.md`, `e46_m3_mk60_818_3_names.csv`, `e46_m3_mk60_818_3_orphan_map.md`.

## Catalog

The name table went from 473 rows (298 functions, 175 labels) to **523 rows (348 functions, 175 labels)**. Fifty new function names were added (8 [C], 42 [I]). One existing function row was corrected rather than added. Two trivial `ret` stubs (`0x034550`, `0x034568`) were skipped. After apply, every row in the 523-row table was present as the primary name at its address (523/523).

## NAMING CORRECTION — `asic_qspi_cmd_xfer_elevated`

Earlier maps labeled `0x03C1B4` as `asic_qspi_xfer_b`. That address is mid-function: it is the first instruction *after* `trap#3`. The true prologue is `0x03C1AC`:

```
0x03C1A8  word 0x0003C780     ; previous function's literal pool
0x03C1AC  subi r0,0x10
0x03C1AE  stm r13-r15,(r0)
0x03C1B0  mov r13,r2
0x03C1B2  trap #0x3           ; same encoding as priv_raise_trap3 at 0x03C918
0x03C1B4  lrw r14,0x3c204     ; former mid-function label
... QSPI frame (reset 0xFFFA1F/1C, command 0xFFFB20, CS 0xEFFF21,
    start 0xFFFA1A bit15, poll SPIF, read 0xFFFB00) ...
0x03C1F6  trap #0x2           ; same encoding as priv_drop_trap2 at 0x03C91C
0x03C1FC  ldm r13-r15,(r0)
0x03C1FE  addi r0,0x10
0x03C200  JMP r15
```

The short prologue stub and the mid-function body were merged into one function at `0x03C1AC` with body `[0x03C1AC, 0x03C201]`, named `asic_qspi_cmd_xfer_elevated` [C]. The mid-function name is dropped. Commentary on `testmode_7B_wrapper` (`0x015520`) and `asic_qspi_prep` (`0x018F38`) now points at this entry.

## Highlights

Hard [C]:

- `fault_report_latch` `0x032AD8` — central fault setter (60 inbound). Gates on ECU mode ≥ 3, bounds the code ≤ `0x14`, latches into `0x400E08` / `0x400E34`, sets `0x400E61` bit 5, and tail-calls `fcan_fault_report` `0x0329A4`.
- `priv_raise_trap3` `0x03C918` (`trap #3; ret`) and `priv_drop_trap2` `0x03C91C` (`trap #2; ret`).
- `asic_qspi_cmd_xfer_elevated` `0x03C1AC` — see above.
- Saturating math: `s32_is_nonnegative` `0x0181A2`, `abs_sat32` `0x01818E`, `rate_limit_step16` `0x029518`, `running_avg_saturate` `0x02FFDC`, `delta_div_clamp_sym` `0x02CCD4`.

Inferred [I], by cluster:

- Status / config selectors: `status_field_select_get`, `condition_select_query`, `status_select_get_1200`, `config_flag_select_get`, the `status_d14_select_*` / `status_d14_set_bit` family on `0x400D14`.
- CAN id-directory managers on tables `0x3DCB2` / `0x3DE98`: `can_mailbox_setup_walk`, `can_tx_by_id_lookup`, `can_rx_status_by_id`, `can_rx_status_init_copy`, `can_rx_timeout_handler_74d`.
- Fault-state latches on `0x40073E` / `0x400788` / `0x400790`, including two new orphan-class functions with no static inbound: `fault_a0010_set_748` `0x01DD18` and `fault_a0010_latch_748` `0x01DD3A`. Both call `fault_report_latch(0xA0010)` and then set `0x400748` bits 0–2. Reachability is the same class as `e46_m3_mk60_818_3_orphan_map.md` (computed jump / RAM function-pointer; no `bsr`/`jsri` and no static pointer word found in this pass).
- Other helpers: `cal_const_select`, `circuit_state_check`, `copy_triple_858`, `asic_cmd_issue_69c`, `ayc_state_clear_c60`, `ayc_scale_calc_5b2`, `valve_setpoint_calc_828`, `gear_state_validate_70c`, `fault_bits_spread_6b4`, `qspi_ctrl_bit5_set`, `qspi_mode_clear_drain`, `watchdog_reg_read_discard`, and the remaining rows in the CSV whose source is `818.3 listing (high-yield decode)`.

Six previously undefined entries were created as functions when the names were applied: `status_select_get_1200` `0x030E3E`, `config_flag_select_get` `0x030EA8`, `can_tx_by_id_lookup` `0x01C7A2`, `can_rx_status_by_id` `0x01C80E`, `fault_a0010_set_748` `0x01DD18`, `fault_a0010_latch_748` `0x01DD3A`.
