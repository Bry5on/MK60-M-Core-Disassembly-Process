# E46 MK60 818.3 (M3) — decode batches 9–12 (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Proposed names are inferred from RAM, callee, and constant fingerprints in the listing ([I]).

Companion catalog: `e46_m3_mk60_818_3_names.csv`. This pass adds 174 function names. Seven proposed rows were held out, and one cross-batch duplicate was accepted only once (below).

## Held / skipped

Already named in the previous pass (timer channel configurators; left unchanged):

- `timer_channel_config_cb88` `0x03CB88`
- `timer_channel_config_shadow_c920` `0x03C920`

Held until line-decoded (recovered function bounds appear to over-extend):

- `channel_calc_a720` `0x00A720`
- `channel_calc_a62c` `0x00A62C`
- `channel_calc_a822` `0x00A822`
- `channel_calc_a5c0` `0x00A5C0`
- `channel_calc_a568` `0x00A568`

`diag_record_calc_13898` `0x013898` was proposed in both batch 10 and batch 11 under the same name and was accepted once. Batch 12 had no address or name collisions with the existing catalog.

## Structural finds

- Driver-mode tyre/field cluster (`drvmode_tyre_calc_*`, `drvmode_select_dispatch_239ac` `0x0239AC`, `drvmode_eeprom_calc_23b9c` `0x023B9C`).
- Channel block/filter/dispatch family (`channel_b_block_compute_d162` `0x02D162`, `channel_dispatch_14c0` / `_7c2c` / `_d21a`, `channel_calc_dispatch_421e` / `_3ca8`).
- Diagnostic record/select path (`diag_select_dispatch_1477e` `0x01477E`, `diag_main_dispatch_13630` `0x013630`, `diag_record_calc_*`).
- NVM: `nvm_param_calc_1305c` `0x01305C`, `nvm_param_dispatch_3109a` `0x03109A`, `nvm_commit_block_32022` `0x032022` / `nvm_commit_block_321cc` `0x0321CC`, `nvm_seq_calc_31a82` `0x031A82`.
- `task_main_dispatch_1804a` `0x01804A` — top-level task scheduler with 12 callees including `asic_io_dispatch` `0x0189C4`, `asic_selftest` `0x01A9B6`, `mfg_command_dispatch_main` `0x01AD30`, and `can_veh_task_dispatch` `0x01BFE0`.
- Also: `valve_dispatch_1f44c` `0x01F44C`, `tcs_slip_dispatch_36492` `0x036492`, `can_rx_dispatch_17dec` `0x017DEC`, `uart_rx_dispatch_1b7d8` `0x01B7D8`, a coding-output dispatch/calc cluster, NVM/EEPROM helpers (`eeprom_qspi_xfer_162a0` `0x0162A0`, `nvm_fault_commit_32bc0` `0x032BC0`), `system_init_dispatch_16c4e` `0x016C4E`, `can_tx_table_dispatch_1b6aa` `0x01B6AA`, and `timer_config_c79c` `0x03C79C`.

## Catalog

799 → 973 rows (624 → 798 named functions; 175 labels unchanged). Added rows: 174 [I]. Full catalog functions: 237 [C], 558 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).

Ten previously undefined entries were created as functions when the names were applied: `diag_record_calc_137f6` `0x0137F6`, `diag_record_calc_13898` `0x013898`, `can_tx_table_dispatch_1b6aa` `0x01B6AA`, `asic_sensor_calc_1928c` `0x01928C`, `diag_record_calc_1391a` `0x01391A`, `nvm_commit_block_32022` `0x032022`, `nvm_commit_block_321cc` `0x0321CC`, `nvm_seq_calc_31a82` `0x031A82`, `uart_rx_dispatch_1b7d8` `0x01B7D8`, `channel_c_filter_d628` `0x02D628`.
