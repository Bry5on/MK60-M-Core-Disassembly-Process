# E46 MK60 818.3 (M3) — decode batches 3–7 (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Proposed names are inferred from RAM, callee, and constant fingerprints in the listing unless marked [C].

Companion catalog: `e46_m3_mk60_818_3_names.csv`. This pass adds 237 function names. One proposed row was skipped (below).

## Collision skipped

`0x03BF28` was proposed as `qspi_init`. That address is already `ef8000_cfg_bits_rmw` [C], the structural twin of `ef8100_cfg_bits_rmw` (same bit15/bit12 word RMW at `0xEF8000`). The existing name was left unchanged.

## Entry check

Nine candidates had a `0x70xx` halfword at entry−2. Disassembly showed seven were the previous function's trailing `jmpi`, and two had literal-pool or data at −2, not a prologue `lrw`. No entries were moved −2.

## Structural finds

- `task_dispatch_main` `0x020B60` and `task_dispatch_alt` `0x020ED4` — jump-table top-level task schedulers. The main dispatcher fans to ~37 subs including `ayc_and_bars_task`, `driver_mode_button_sm`, `tcs_traction_entry`, `dme_torque_inputs_scale`, and `coding_feature_get`.
- `valve_control_main` `0x01E400` → `valve_subdispatch` `0x01F25C` — valve tree over the previously named valve calc helpers.
- `mfg_command_dispatch_main` `0x01AD30` — jump-table mfg/KWP command dispatcher. Fans to `testmode_7B_wrapper`, UART/mfg helpers, `vehicle_status_dispatch` `0x01DF88`, and NVM. Command table at `0x3DB24`.
- `can_veh_task_dispatch` `0x01BFE0` — CAN vehicle-net task scheduler (`can_controller_init`, tx/rx, `can_153_torque_request_pack`).
- `asic_io_dispatch` `0x0189C4` — ASIC/DIGIO dispatcher over QSPI and the privilege raise/drop primitives.
- Fault pair: `fault_manager_main` `0x033140` / `fault_manager_alt` `0x033640`.
- TCS slip-control tree, DSC lamp/state path, driver-mode helpers, and a family of coding bit-getters on image `0x40100E` / bits `0x401016`.

## New orphan-class body

`noop_ret_stub_3929a` `0x03929A` [C] is a bare `jmp r15` with no static `bsr`/`jsri` and no pointer-word reference found in this pass. It is in the name catalog; it remains unreached by static edges. See `e46_m3_mk60_818_3_orphan_map.md`.

## Catalog

523 → 760 rows (348 → 585 named functions; 175 labels unchanged). Added rows: 1 [C], 236 [I]. Full catalog functions: 237 [C], 345 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).
