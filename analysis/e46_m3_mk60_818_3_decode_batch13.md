# E46 MK60 818.3 (M3) — decode batch 13 (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Proposed names are inferred from RAM, callee, and constant fingerprints in the listing ([I]).

Companion catalog: `e46_m3_mk60_818_3_names.csv`. This pass adds 98 function names from the last 100 still-unnamed bodies of 0x40 bytes or larger. Two proposed rows collided with names already in the catalog and were skipped (below). After this pass every framed body of 0x40 bytes or larger in `0x0–0x3FFFF` has a catalog name; the remaining unnamed residue is the set of tiny stubs under 0x40 B.

## Skipped (existing name left unchanged)

- `0x03C50C` proposed as `asic_qspi_helper_c50c` is already `ef8100_cfg_bits_rmw` [C].
- `0x03C674` proposed as `digio_io_c674` is already `efff_super_mmio_driver_blob` [I].

## CAUTION rows applied (basis keeps CAUTION)

These three have a reliable early-body signature, but recovered function bounds appear to over-extend. They were applied; the basis text keeps the CAUTION and the line-decoded real size:

- `diag_calc_1e620` `0x01E620` (real 0x4E)
- `timer_channel_config_c898` `0x03C898` (real 0x80; timer-channel config sibling of `0x03CB88` / `0x03C920`)
- `init_dispatch_14dfe` `0x014DFE` (real 0x62; also an orphan — zero static inbound)

## Structural finds

- `diag_master_1e378` `0x01E378` (0x68C) — top diagnostic master above `diag_main_calc_1e56c` (15 callees plus `cluster_fault_any`).
- `fault_diag_dispatch_328ee` `0x0328EE` — fault/diag top dispatcher (13 callees into the fault-mem-commit family).
- `coding_output_master_35010` `0x035010` — coding-output master (10 callees across 0x368F4–0x3AF08).
- `nvm_dispatch_314c8` `0x0314C8` — jump-table NVM command dispatcher (7 NVM subs).
- `yaw_dispatch_25a08` `0x025A08` / `tcs_dispatch_29a50` `0x029A50` — yaw/actuator and TCS dispatchers.
- `asic_sensor_dispatch_18ff8` `0x018FF8` / `asic_sensor_dispatch_1906c` `0x01906C` — ASIC-sensor jump-table siblings of `0x190C6`.
- `channel_master_handler_2f9f8` `0x02F9F8` — the handler that `channel_master_compute`'s jump table at `0x2F2D4` points to (closes that loop; no invented leaves).

## New orphans (zero static inbound)

Twelve bodies in this batch have no static inbound and are reached only by RAM function pointers, computed jumps, or dispatcher tables:

- NVM/EEPROM commit: `nvm_commit_block_32448` `0x032448`, `nvm_coding_calc_319be` `0x0319BE`, `nvm_seq_calc_31950` `0x031950`, `nvm_param_calc_30b90` `0x030B90`.
- KWP/MFG: `mfg_rx_handler_1b87a` `0x01B87A`.
- ASIC init/calc: `asic_can_init_19e9c` `0x019E9C`, `asic_calc_1a324` `0x01A324`, `asic_calc_199e4` `0x0199E4`, `asic_fault_calc_18f76` `0x018F76`.
- DIGIO: `digio_io_c374` `0x03C374`.
- Coding output: `coding_output_calc_37fda` `0x037FDA`.
- Init: `init_dispatch_14dfe` `0x014DFE` (CAUTION over-extend, above).

## Catalog

973 → 1071 rows (798 → 896 named functions; 175 labels unchanged). Added rows: 98 [I]. Full catalog functions: 237 [C], 656 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).

Fifteen previously undefined entries were created as functions when the names were applied: `diag_record_calc_14644` `0x014644`, `nvm_commit_block_32448` `0x032448`, `nvm_seq_calc_30f7c` `0x030F7C`, `nvm_calc_31a34` `0x031A34`, `nvm_param_calc_30be8` `0x030BE8`, `asic_field_calc_1920e` `0x01920E`, `asic_field_calc_193e0` `0x0193E0`, `asic_field_calc_1937c` `0x01937C`, `digio_io_c6e4` `0x03C6E4`, `nvm_coding_calc_319be` `0x0319BE`, `asic_fault_calc_18f76` `0x018F76`, `nvm_seq_calc_31950` `0x031950`, `asic_can_init_19e9c` `0x019E9C`, `asic_calc_199e4` `0x0199E4`, `init_dispatch_14dfe` `0x014DFE`.
