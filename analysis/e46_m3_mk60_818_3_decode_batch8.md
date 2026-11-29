# E46 MK60 818.3 (M3) — decode batch 8 (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Proposed names are inferred from RAM, callee, and constant fingerprints in the listing unless marked otherwise.

Companion catalog: `e46_m3_mk60_818_3_names.csv`. This pass adds 39 function names. One proposed row was skipped (below).

## Collision skipped

`0x0167A2` was proposed as `hw_init_main`. That address is already `efff_driver_blob_invoke` [I]: it computed-calls the EFFFxx supervisor MMIO driver blob at `0x3C674` (call site `0x167AC`). The existing name was left unchanged.

## Promoted timer names (line-decoded)

Two addresses from this batch had been held as tentative because recovered function bounds appeared to over-extend into a cal-table region. Line-decoding showed they are real code, not cal tables, and they are named as:

- `timer_channel_config_cb88` `0x03CB88` — index (`r2`) + flags (`r3`) selector configuring TPU/timer channels; switches the live bank `0x00FF8032` / `0x00FF8034` / `0x00FF802E` vs the shadow bank `0x007F8032` / `0x007F8034` / `0x007F802E`, with bit set/clear per flag.
- `timer_channel_config_shadow_c920` `0x03C920` — sibling of `0x03CB88`; same index+flags selector over the shadow timer bank `0x007F8032` / `0x007F802E`.

## Basis correction

`channel_master_compute` `0x02EA98`: the `0x2F2D4` range is a jump/pointer table whose entries go to `0x2F9F8`, not ~130 leaf functions. The function remains a large jump-table channel/pressure master (wheel helpers, `0x400D14` selectors, `channel_struct_calc`, channel struct `0x400B`/`C`/`D`, channel bank `0x401733`–`0x4017F3`, const `0x3EC24`).

## Structural finds

- `channel_master_compute` `0x02EA98` — largest remaining body in this pass (see correction above).
- `dsc_main_compute` `0x0107AC`, `dsc_state_compute_10020` `0x010020`, and related DSC curve/IIR calcs.
- `drvmode_main_compute` `0x022F76` and the `drvmode_calc_*` cluster.
- `diag_main_build` `0x013EBA` with `diag_record_dispatch_13974` / `diag_record_calc_13ca0`.
- ASIC sensor poll/dispatch, yaw/actuator fault helpers, NVM/EEPROM sequence helpers, and small CAN/math leaves, as listed in the catalog rows whose source is `818.3 listing (large-body decode)` or `818.3 listing (timer channel config, line-decoded)`.

## Catalog

760 → 799 rows (585 → 624 named functions; 175 labels unchanged). Added rows: 39 [I]. Full catalog functions: 237 [C], 384 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).
