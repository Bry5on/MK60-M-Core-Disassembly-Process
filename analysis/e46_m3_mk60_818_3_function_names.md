# E46 M3 non-ZCP MK60 — 818.3 function and data names

2026-11-20. Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. This is a map of names assigned on a Ghidra recovery of that image, not a procedure for writing a BIN or a car.

Companion documents: `e46_m3_mk60_mtrack_mode4.md` (what live M-track mode changes), `e46_m3_mk60_can_map.md` (both CAN buses and every RX/TX), `e46_m3_mk60_traction_control.md` (TCS slip chain and the `0x153` torque request), `e46_m3_mk60_gauge_s_validation.md` (Gauge.S predictor and channel check), `e46_m3_dataset10_vs_zcp.md` (dataset-10 `r_ref` and the numeric mode-1 / mode-4 oversteer bars), `e46_m3_mk60_image_check_word.md` (the main-range check word), `e46_m3_mk60_tooling_status.md` (M·CORE tooling and coverage), `e46_m3_mk60_818_3_vector_isr_map.md` (vector table, ISR to peripheral map, QSPI / ASIC, EF8000 / EF8100 config bits), `e46_m3_mk60_818_3_orphan_map.md` (functions with no static bsr/jsri in the first pass, later linked via short BR/BSR wrappers and ROM pointer tables), `e46_m3_mk60_818_3_high_yield_batch2.md` (leaf getters, CAN id-directory managers, privilege primitives, fault latches, and the `asic_qspi_cmd_xfer_elevated` entry correction), `e46_m3_mk60_818_3_decode_batches_3_7.md` (AYC/control bodies, task/valve dispatchers, TCS/DSC/driver-mode helpers, and mfg/CAN/ASIC dispatch including `mfg_command_dispatch_main`), `e46_m3_mk60_818_3_decode_batch8.md` (remaining large bodies including `channel_master_compute`, DSC/driver-mode/diag mains, and line-decoded timer channel config at `0x03CB88` / `0x03C920`), `e46_m3_mk60_818_3_decode_batches_9_12.md` (further driver-mode/channel/diag/NVM bodies, `task_main_dispatch_1804a`, `system_init_dispatch_16c4e`, and `can_tx_table_dispatch_1b6aa`), `e46_m3_mk60_818_3_decode_batch13.md` (remaining ≥0x40 B bodies including `diag_master_1e378`, `fault_diag_dispatch_328ee`, `nvm_dispatch_314c8`, and `channel_master_handler_2f9f8`), `e46_m3_mk60_818_3_decode_batch14.md` (tiny-stub sweep and the line-decoded A5xx–A8xx `channel_field_calc_*` corrections), `e46_m3_mk60_818_3_orphan_resolution.md` (inbound edges for previously zero-static-inbound functions: 54 resolved, 3 DEAD, 0 unexplained), `e46_m3_mk60_818_3_dsc_walkthrough.md` (DSC vehicle-model catalog corrections: six function renames and RAM-label updates), `e46_m3_mk60_818_3_zcp_dataset10_edit_list.md` (dataset-10 ZC5-to-ZCP comparison; check word CCE4DB57 is valid only for all 30 cells on ZC5). The full name table is `e46_m3_mk60_818_3_names.csv`.

## Counts

A first pass of unambiguous signature and call-site ports from the already-named 817.3 ZCP recovery produced **51** user-named functions on this image (50 ports plus `reset`), out of **1585** recovered functions (verify HEALTHY). A later pass, using the same recovery and the method below, brought that to **113** named functions and added **61** user labels (RAM variables, MDM / TCS / A-B calibration tables, and the `0xF028` taper site). A further pass over the CAN layer (both buses), the traction-control path, and the driver-mode inputs brought the catalog to **219** named functions and **109** user labels (328 rows). A pass on the 0x153 "DSC Active" bit and the AYC on/off state machine (`e46_m3_mk60_dsc_active_dwell.md`) added 4 functions, renamed 3, and added 35 labels (RAM, timers, and the entry / hold / release calibration constants). The catalog is now **223** named functions and **144** user labels (367 rows). A further pass over the reset path, the vector table and interrupt handlers, the QSPI / timer / TouCAN register windows and the EF8000 / EF8100 configuration helpers added 31 functions and 31 labels (62 rows). A further pass over the non-volatile store — the external 25LC040 EEPROM write/read/status primitives over QSPI, the per-record NVM engine and its background flush worker, the KWP write handlers that persist coding, and the test-mode `0x7B` entry stub and DIGIO strap probe (`e46_m3_mk60_818_3_nvm_write_family.md`) — added 23 functions. The catalog is now **277** named functions and **175** user labels (452 rows); confidence on the full catalog is **221 [C]**, **53 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over functions that had no static `bsr`/`jsri` callers in the first reachability scan (`e46_m3_mk60_818_3_orphan_map.md`) — NVM commit helpers, channel-bank / AYC observation packers, and status words — added 21 functions (6 [C], 15 [I]). Eleven of those entries were corrected −2 bytes for a leading `lrw` the subi-frame heuristic had missed. The catalog is now **298** named functions and **175** user labels (473 rows); confidence on the full catalog is **227 [C]**, **68 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further high-yield pass over still-unnamed leaf getters, CAN id-directory managers, saturating math helpers, privilege primitives and fault latches (`e46_m3_mk60_818_3_high_yield_batch2.md`) added 50 functions (8 [C], 42 [I]) and corrected one existing entry: `asic_qspi_xfer_b` at `0x03C1B4` was mid-function (immediately after `trap#3`); the true prologue is `asic_qspi_cmd_xfer_elevated` at `0x03C1AC` (now [C]). Two trivial `ret` stubs were skipped. The catalog is now **348** named functions and **175** user labels (523 rows); confidence on the full catalog is **236 [C]**, **109 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over remaining large AYC/control bodies, fault and TCS managers, the top-level task and valve dispatchers, TCS/DSC/driver-mode/coding helpers, and the mfg/CAN/ASIC dispatchers (`e46_m3_mk60_818_3_decode_batches_3_7.md`) added 237 functions (1 [C], 236 [I]). One proposed name was skipped: `0x03BF28` is already `ef8000_cfg_bits_rmw` [C], not `qspi_init`. One new orphan-class body, `noop_ret_stub_3929a` `0x03929A` (a bare `jmp r15` with no static inbound), was named. The catalog is now **585** named functions and **175** user labels (760 rows); confidence on the full catalog is **237 [C]**, **345 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over remaining large bodies (`e46_m3_mk60_818_3_decode_batch8.md`) added 39 functions (all [I]), including `channel_master_compute` `0x02EA98` (its `0x2F2D4` range is a jump/pointer table whose entries go to `0x2F9F8`, not ~130 leaf functions) and two line-decoded timer-channel configurators promoted from an earlier tentative (`timer_channel_config_cb88` `0x03CB88`, `timer_channel_config_shadow_c920` `0x03C920`). One proposed name was skipped: `0x0167A2` is already `efff_driver_blob_invoke` [I], not `hw_init_main`. The catalog is now **624** named functions and **175** user labels (799 rows); confidence on the full catalog is **237 [C]**, **384 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over remaining driver-mode, channel, diagnostic, NVM, ASIC, and CAN bodies (`e46_m3_mk60_818_3_decode_batches_9_12.md`) added 174 functions (all [I]), including the top-level scheduler `task_main_dispatch_1804a` `0x01804A`. Five channel-calc addresses were held until line-decoded because recovered bounds appear to over-extend (`0x00A720`, `0x00A62C`, `0x00A822`, `0x00A5C0`, `0x00A568`). Two timer-config names from this list were already applied in the previous pass. The catalog is now **798** named functions and **175** user labels (973 rows); confidence on the full catalog is **237 [C]**, **558 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over the remaining bodies of 0x40 bytes or larger (`e46_m3_mk60_818_3_decode_batch13.md`) added 98 functions (all [I]), including `diag_master_1e378` `0x01E378`, `fault_diag_dispatch_328ee` `0x0328EE`, `coding_output_master_35010` `0x035010`, `nvm_dispatch_314c8` `0x0314C8`, and `channel_master_handler_2f9f8` `0x02F9F8` (the handler targeted by the `0x2F2D4` jump table). Two proposed names were skipped: `0x03C50C` is already `ef8100_cfg_bits_rmw` [C], and `0x03C674` is already `efff_super_mmio_driver_blob` [I]. Three CAUTION fp-over-extend rows were applied with CAUTION kept in the basis (`0x01E620`, `0x03C898`, `0x014DFE`). The catalog is now **896** named functions and **175** user labels (1071 rows); confidence on the full catalog is **237 [C]**, **656 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. A further pass over the remaining tiny stubs under 0x40 B, plus five previously held A5xx–A8xx addresses now line-decoded as per-channel output-struct field calculators (`e46_m3_mk60_818_3_decode_batch14.md`), added 214 functions (all [I]). Eleven proposed names were skipped because those addresses were already named (ten orphan-map entries and `ef8004_cfg_bit0_rmw` at `0x03BF10`). The five A5xx–A8xx bodies were not in the catalog (held out of batches 10/11) and are added as new rows with the corrected mechanism. The catalog is now **1110** named functions and **175** user labels (1285 rows); confidence on the full catalog is **237 [C]**, **870 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. An orphan-resolution pass (`e46_m3_mk60_818_3_orphan_resolution.md`) documented a static inbound on 54 previously zero-inbound functions and marked 3 as DEAD vestigial copies (0 unexplained). It merged the `0x014DFE` split into `exc_vec3_recoverable` `0x014DFC`, renamed `asic_can_init_19e9c` `0x019E9C` to `asic_status_byte_read_indexed`, and added 8 table-driven handlers. The catalog is now **1117** named functions and **175** user labels (1292 rows); confidence on the full catalog is **237 [C]**, **877 [I]**, **3 [?]** for functions and **124 [C]** / **44 [I]** / **7 [?]** for labels. The recovery already had imported vector names and a large set of auto `tbl_*` flash-table labels; those were left in place and are not in the 144.

The 223 does not include seven generic `thunk_FUN_*` stubs. Confidence on the full catalog is **177 [C]**, **43 [I]**, and **3 [?]** for functions, and **97 [C]** / **40 [I]** / **7 [?]** for labels.

## How the names were assigned

The listing is a Ghidra 12.2 recovery of the 818.3 image with language **`MCORE:BE:32:default`**, from the public [CUB3D/ghidra-mcore](https://github.com/CUB3D/ghidra-mcore) module as installed by Heinz’s public `tools/install_mcore.sh` and `tools/patches/mcore.patch` (Heinz pipeline at commit `6ea098d`). Work was done headless (`analyzeHeadless -noanalysis`) on a working copy of that recovery so the original project was not modified.

Names were applied in this order:

1. **Exact signature port**, with Heinz’s public `tools/port_symbols.py` (relocation-invariant masked-body signatures, then call-site / table-slot propagation). Sources were the already-named 817.3 ZCP and 820.3 non-M recoveries, and a named E9x M3 image. Function names that originate on that E9x image ultimately come from [cmg5461’s documented MK60e5 analysis](https://github.com/cmg5461/mk60e5-firmware). The ZCP and non-M ports added no *new* names in this pass — the unambiguous matches were already present. The E9x image added seven short helpers only when the minimum unique-signature body was lowered to four instructions. The useful E9x overlap is real but thin; this is a different generation than the e5 image.
2. **Fuzzy n-gram containment**, with Heinz’s public `tools/fuzzy_port.py`. The published floor (6-gram, score ≥ 0.60, mutual best) produced no ports. A looser candidate list (6-gram ≥ 0.40 and 4-gram ≥ 0.50) was vetted against the 818.3 listing before any name was kept. A vehicle-specific CAN-id candidate (`can_rx_2E4_trailer`) was rejected: this module’s vehicle-bus transmit list is `0x153` / `0x1F0` / `0x1F3`.
3. **Vehicle-model and M-track identification** of still-unnamed functions, RAM, and calibration tables from the 818.3 listing itself: OS / US bars, the `0x400474` correction chain, the TCS slip term, the CAN `0x153` torque packer, coding / `k_ds`, `r_ref` / `r_est`, and the image check word. Existing user names were not overwritten, except in the DSC Active pass, where three were renamed on dataflow evidence (noted in the CSV).
4. **CAN layer, TCS, and driver-mode inputs**, still from the 818.3 listing: the vehicle- and sensor-bus tables and every getter / setter, the controller driver and timeout posters, the TCS slip chain through the `0x153` packer, and a trace of CAN `0x615` byte 1 bit 1 showing that it does not write the mode word (mode 4 is the hardwired DSC / M button). Details are in `e46_m3_mk60_can_map.md` and `e46_m3_mk60_traction_control.md`. Existing user names were not overwritten, except in the DSC Active pass, where three were renamed on dataflow evidence (noted in the CSV).

Every new name has a one-line basis in the CSV, and a plate or EOL comment with the same confidence tag in the recovery.

## Confidence

| Tag | Meaning |
|---|---|
| [C] | Confirmed from this listing (or an unambiguous signature / high-score fuzzy match that agrees with the listing). |
| [I] | Inferred: the dataflow or a moderate-score fuzzy match supports the name, but the official role is not labeled in the image. |
| [?] | Unsettled: a useful handle, not a claimed official name. |

## Names that matter for a mid-speed oversteer trip

These are the names that describe what M-track changes when the car is mid-corner, and what those changes reach. Details of the consumers are in `e46_m3_mk60_mtrack_mode4.md`; the example sweeper’s first-trip mode-4 oversteer bar (13.17 °/s at 113.8 km/h) is in `e46_m3_dataset10_vs_zcp.md`.

- `yaw_os_us_bars_update` (`0xE844`) writes `yaw_os_bar` / `yaw_os_hold_bar` (`0x40042A` / `0x40042E`; the second was labelled `yaw_us_bar` before the DSC Active pass showed it is the OS hold bar). The MDM `/128` scale uses `mdm_os_bar_v_pts` / `mdm_os_bar_scale_q7` (`0x3D1CE` / `0x3D1D6`). Site `yaw_os_bar_mode1_taper` (`0xF028`) reapplies the mode-1 speed taper (and a 3.00 °/s floor). [C]
- `yaw_os_bar_trip_filter` (`0xD98C`) compares `yaw_vs_bar` (`0x400922`) to `yaw_os_bar` and writes `yaw_os_corr_filtered` (`0x400474`). Its wrapper is `ayc_obs_wrapper` (`0xD2E4`) — also a vetted 4-gram match to the E9x name. [C]
- That correction is read by `actuator_cmd_from_yaw_corr` (`0x4E30`) and `hyd_plant_main` (`0xA8E4`): a wider bar makes the trip harder, so hydraulic commands move only indirectly. [C] for the dataflow. The name `hyd_plant_main` itself is [?] (ABS vs DSC yaw-brake vs a shared valve mux is not labeled).
- TCS: `tcs_driveslip_total` (`0x351C4`) and `tcs_mdm_slip_term` (`0x36750`) write `tcs_slip_target` (`0x400F02`) and `tcs_slip_term_max` (`0x400EC2`). `tcs_torque_request_build` (`0x38E06`) feeds `can_153_torque_request_pack` (`0x1C8EC`), which packs `can_153_torque_b0`–`b2` (`0x400785`–`0x400787`) onto CAN `0x153`. There is no `_is_mdm` test in the packer; the requests move because the TCS RAM moves. Byte 7 bit 1 of the same frame is the status announcement `can_153_mdm_status_bit` (`0x1DC54`), not torque. [C]
- `is_mdm_flag` (`0x401015`), `driver_mode` (`0x400868`), `k_ds` (`0x40100F`), `r_ref_eval` (`0x29606`), `r_est_eval` (`0x26258`), and `cal_A_columns` / `cal_B_columns` are named. A, B, T3 and T4 are **not** mode-4-selected. [C]
- `lat_est_limit` (`0x400AA5`) and the `0x10BD` / `0x85F` threshold in `mdm_threshold_10BD` (`0x28BE8`) are named; they have no further consumers outside their writers. [C]

## What is still open

- **MSR** (overrun / engine-drag): no direct `_is_mdm` or flag read, and the torque packer’s second-sign path (`0x400EB7` bit 5, inputs `0x400F60` / `0x400F8E`) has not been identified as MSR. The best candidate writer of `0x400F8E` is `msr_or_drag_term_update` (`0x3A1BE`) [I]. See `e46_m3_mk60_traction_control.md`. [?]
- **EBV, ASC brake, CBC / ADB:** EBV was not identified; a dedicated TCS wheel-brake path was not separated from the shared hydraulic plant; no CBC / ADB path was identified under those names. [?]
- **`hyd_plant_main` (`0xA8E4`):** the dataflow from `yaw_os_corr_filtered` is confirmed; the official function name is not. [?]
- Official names of `actuator_cmd_from_yaw_corr` and `yaw_corr_gate_flag`, physical units of `lat_est_limit` and the `0x10BD` / `0x85F` pair, the 818.3 lamp-dispatcher addresses, and a live confirmation of CAN `0x153` byte 7 bit 1 on a car.
- Identity of driver-mode channel 1’s hardwired pin (not CAN `0x615` / LV_TOW; that bit is write-only and does not set the mode — `e46_m3_mk60_can_map.md`). [?]

An ambiguous fuzzy tie at `0x25A48` (`steer_task` vs `control_dispatcher`) was left unnamed.

## Names behind the 0x153 "DSC Active" bit

- `can_153_get_dsc_active` (`0x1DA10`) reads `dsc_active_153_flags` (`0x400EB5`) bit 2, whose only writer is `dsc_active_153_flag_update` (`0x383A8`; previously the fuzzy `tcs_torque_intervention_flag`). [C]
- `ayc_yaw_ctrl_activation` (`0xF4B0`; previously `yaw_bars_secondary`) is the OS/US controller on/off state machine. It writes `ayc_ctrl_state` (`0x40045D`) and `yaw_ctrl_active_flags` (`0x400932`) bit 0, using counters `ayc_os_onoff_counter` / `ayc_us_onoff_counter` (`0x400458` / `0x40045A`). Its constants are `cal_ayc_os_entry_ticks_long` / `_steer` / `_short` (35 / 17 / 5 at `0x3D16A` / `0x3D16C` / `0x3D160`) and `cal_ayc_os_release_ticks` (25 at `0x3D15C`). [C]
- `ayc_torque_path_state` (`0xFD08`, 0x400932 bit 1) [I], `yaw_ctrl_inhibit_update` (`0x11498`, bit 7) [I], `yaw_ctrl_alt_brake_hold` (`0x12438`) [?], `yaw_ctrl_flag_clear_aux` (`0x1222C`) [?].

## Reset, vector-table and ISR names

The latest pass names what the vector table points at and what those handlers touch. Details, tables and
the QSPI / CAN boundary are in `e46_m3_mk60_818_3_vector_isr_map.md`.

- **Reset and exceptions:** `reset_handler` (`0x14E60`, the body vector 0 points at; `0x0` stays `reset`),
  `exc_vec1_fatal_halt` / `exc_vec2_fatal_halt` / `exc_vec4_fatal_halt`, `exc_vec3_recoverable`,
  `exc_default_fatal_halt` (79 of the 128 vectors), `fault_log_stub`, `irq_spurious_default` (23 vectors).
  `vec_misaligned_access` (`0x14D70`) keeps its name.
- **Interrupt handlers and peripherals:** `isr_can_vec40`, `isr_timer_a_tick_vec52`, `isr_timer_b_chan_vec49`,
  `isr_sched_8phase_vec60`, `isr_wheel_ref_capture_vec44`, four wheel-speed capture ISRs (vectors 56–59),
  three QSPI primitives, the `asic_qspi_xfer` family (variant B's named entry was later corrected from mid-function `0x03C1B4` to `asic_qspi_cmd_xfer_elevated` at `0x03C1AC`; see `e46_m3_mk60_818_3_high_yield_batch2.md`), and labels for the two timer modules, the QSPI
  block and its RX / TX / CMD RAM, the TouCAN base / IMASK / IFLAG, the `0xEFFF21` chip-select byte and
  `0xEF8304`.
- **Reset-path and mfg support names:** the EFFFxx pointer-word labels read by `reset_handler`,
  `efff_driver_blob_invoke`, `efff_super_mmio_driver_blob`, the mfg command table `mfg_cmd_handler_table`
  and the K / L staging helpers `mfg_kblock_finalize` / `mfg_lblock_append`, and the
  `ef8000_cfg_bits_rmw` / `ef8004_cfg_bit0_rmw` / `ef8100_cfg_bits_rmw` helpers.

The 62 added rows are 25 [C] and 6 [I] functions, 27 [C] and 4 [I] labels. Register names follow the
image's own pool words and the TouCAN register table in `e46_mk60_clock_touscan_nvm.md`; the basis for each
row is in the CSV. No existing row was changed. These are evidence names for what the image does; the
EFFFxx sequence in `reset_handler` is a boot-time configuration step and this pass does not claim a
code-flash programming path.

## High-yield getters, CAN directory, privilege and fault latches

A later pass named 50 still-unnamed functions from the 818.3 listing and corrected one existing QSPI entry. Details are in `e46_m3_mk60_818_3_high_yield_batch2.md`. Highlights:

- `fault_report_latch` (`0x32AD8`) [C] is the most-called still-unnamed body in the first catalog (60 inbound). It gates on ECU mode, bounds the code, latches into the fault tables, and tail-calls `fcan_fault_report` (`0x329A4`).
- Privilege primitives `priv_raise_trap3` (`0x3C918`) and `priv_drop_trap2` (`0x3C91C`) [C] are the one-instruction `trap #3` / `trap #2` helpers.
- `asic_qspi_cmd_xfer_elevated` (`0x3C1AC`) [C] is the true prologue of the function previously labeled `asic_qspi_xfer_b` at `0x3C1B4` (mid-function, immediately after `trap#3`). The mid-function name is dropped.
- Saturating math: `abs_sat32`, `rate_limit_step16`, `running_avg_saturate`, `delta_div_clamp_sym` [C].
- CAN id-directory managers around table `0x3DCB2` / `0x3DE98`, and the `0x400D14` nibble-pair selector family [I].
- Two new orphan-class bodies with no static inbound, `fault_a0010_set_748` (`0x1DD18`) and `fault_a0010_latch_748` (`0x1DD3A`) [I], both call `fault_report_latch(0xA0010)` and then set `0x400748` bits. Same reachability class as the earlier orphan map.

Two trivial `ret` stubs at `0x34550` / `0x34568` were skipped as low-value.

## The table

`e46_m3_mk60_818_3_names.csv` has one row per named function and per new label (1298 rows: 1117 functions, 181 labels), with columns `address`, `kind`, `old_name`, `new_name`, `confidence`, `source`, and `basis`. `old_name` is the generic `FUN_…` (or empty, for a new label) unless the name was already present. `source` is one of: already present (ZCP signature port); unique signature or fuzzy n-gram versus a named E9x M3 image; or the 818.3 listing (M-track / vehicle model, dataset 10, the image check word, the CAN layer, TCS, or DSC Active / AYC activation).

## Method and provenance

Function bounds are from the Ghidra recovery of this image (1585 functions, verify HEALTHY) with the public CUB3D/ghidra-mcore module and the scripts in Heinz’s public repo. E9x-origin names that were kept after a signature or vetted fuzzy match are from cmg5461’s documented analysis, carried with Heinz’s public `port_symbols.py` and `fuzzy_port.py`. M-track, dataset-10, check-word, CAN-layer, TCS, and driver-mode names were assigned from the 818.3 listing and the notes cited above. No BIN was written, and nothing was written to a car.


## Decode batches 3–7 (2026-11-29)

A further listing pass (`e46_m3_mk60_818_3_decode_batches_3_7.md`) named 237 still-unnamed function bodies. Highlights:

- Top-level schedulers: `task_dispatch_main` `0x020B60`, `task_dispatch_alt` `0x020ED4`.
- Valve tree: `valve_control_main` `0x01E400` → `valve_subdispatch` `0x01F25C`.
- Mfg/KWP dispatcher: `mfg_command_dispatch_main` `0x01AD30` (command table `0x3DB24`), plus `can_veh_task_dispatch` `0x01BFE0` and `asic_io_dispatch` `0x0189C4`.
- Fault pair: `fault_manager_main` `0x033140` / `fault_manager_alt` `0x033640`.
- TCS slip-control, DSC lamp/state, driver-mode, and coding bit-getter clusters (see the companion note and CSV rows whose source starts with `818.3 listing (` and names this pass).
- Hard [C]: `noop_ret_stub_3929a` `0x03929A` (bare `jmp r15`; no static inbound).
- Skipped: `0x03BF28` remains `ef8000_cfg_bits_rmw`.

Eight previously undefined entries were created as functions when the names were applied: `drvmode_fault_21c34` `0x021C34`, `coding_validate_b216` `0x03B216`, `coding_apply_b5aa` `0x03B5AA`, `coding_bit_get_b684` `0x03B684`, `coding_bit_get_b6be` `0x03B6BE`, `coding_bit_get_b65a` `0x03B65A`, `coding_bit_get_b502` `0x03B502`, `noop_ret_stub_3929a` `0x03929A`.


## Decode batch 8 (2026-11-29)

A further listing pass (`e46_m3_mk60_818_3_decode_batch8.md`) named 39 still-unnamed function bodies. Highlights:

- Large masters: `channel_master_compute` `0x02EA98` (the `0x2F2D4` range is a jump/pointer table to `0x2F9F8`, not ~130 leaf functions), `dsc_main_compute` `0x0107AC`, `drvmode_main_compute` `0x022F76`, `diag_main_build` `0x013EBA`.
- Line-decoded timer configurators, replacing earlier tentatives: `timer_channel_config_cb88` `0x03CB88` (live vs shadow TPU/timer bank selector) and `timer_channel_config_shadow_c920` `0x03C920` (shadow-bank sibling).
- ASIC sensor poll/dispatch, yaw/actuator fault helpers, NVM/EEPROM sequence helpers, and small CAN/math leaves (see the companion note and CSV rows for this pass).
- Skipped: `0x0167A2` remains `efff_driver_blob_invoke`.



## Decode batches 9–12 (2026-11-29)

A further listing pass (`e46_m3_mk60_818_3_decode_batches_9_12.md`) named 174 still-unnamed function bodies. Highlights:

- Driver-mode tyre/field cluster, including `drvmode_select_dispatch_239ac` `0x0239AC` and `drvmode_eeprom_calc_23b9c` `0x023B9C`.
- Channel block/filter/dispatch family (`channel_dispatch_*`, `channel_calc_dispatch_*`; `0x02D162` was `channel_b_block_compute_d162` and is now `rpa_state_init`, see the feature-3 section at the end).
- Diagnostic path: `diag_select_dispatch_1477e` `0x01477E`, `diag_main_dispatch_13630` `0x013630`, and `diag_record_calc_*`.
- NVM: `nvm_param_dispatch_3109a` `0x03109A`, `nvm_commit_block_32022` `0x032022` / `nvm_commit_block_321cc` `0x0321CC`, `nvm_seq_calc_31a82` `0x031A82`.
- Top-level scheduler `task_main_dispatch_1804a` `0x01804A` (callees include `asic_io_dispatch`, `asic_selftest`, `mfg_command_dispatch_main`, `can_veh_task_dispatch`), plus `valve_dispatch_1f44c` `0x01F44C`, `tcs_slip_dispatch_36492` `0x036492`, `can_rx_dispatch_17dec` `0x017DEC`, `uart_rx_dispatch_1b7d8` `0x01B7D8`, `system_init_dispatch_16c4e` `0x016C4E`, `can_tx_table_dispatch_1b6aa` `0x01B6AA`, and `timer_config_c79c` `0x03C79C`.
- Held: five channel-calc addresses with over-extended recovered bounds (`0x00A720`, `0x00A62C`, `0x00A822`, `0x00A5C0`, `0x00A568`). Timer configurators `0x03CB88` / `0x03C920` were already named in the previous pass.

Ten previously undefined entries were created as functions when the names were applied: `diag_record_calc_137f6` `0x0137F6`, `diag_record_calc_13898` `0x013898`, `can_tx_table_dispatch_1b6aa` `0x01B6AA`, `asic_sensor_calc_1928c` `0x01928C`, `diag_record_calc_1391a` `0x01391A`, `nvm_commit_block_32022` `0x032022`, `nvm_commit_block_321cc` `0x0321CC`, `nvm_seq_calc_31a82` `0x031A82`, `uart_rx_dispatch_1b7d8` `0x01B7D8`, `channel_c_filter_d628` `0x02D628`.


## Decode batch 13 (2026-11-29)

A further listing pass (`e46_m3_mk60_818_3_decode_batch13.md`) named 98 still-unnamed function bodies of 0x40 bytes or larger — the last of that size class. Highlights:

- Masters and dispatchers: `diag_master_1e378` `0x01E378`, `fault_diag_dispatch_328ee` `0x0328EE`, `coding_output_master_35010` `0x035010`, `nvm_dispatch_314c8` `0x0314C8`, `yaw_dispatch_25a08` `0x025A08`, `tcs_dispatch_29a50` `0x029A50`, `asic_sensor_dispatch_18ff8` `0x018FF8` / `asic_sensor_dispatch_1906c` `0x01906C`, and `channel_master_handler_2f9f8` `0x02F9F8` (target of `channel_master_compute`'s jump table at `0x2F2D4`).
- Twelve new orphan-class bodies with no static inbound (NVM/EEPROM commit, KWP/MFG, ASIC, DIGIO, coding-output, and init), including `init_dispatch_14dfe` `0x014DFE`.
- Three CAUTION fp-over-extend rows were applied with CAUTION kept in the basis: `diag_calc_1e620` `0x01E620`, `timer_channel_config_c898` `0x03C898`, `init_dispatch_14dfe` `0x014DFE`.
- Skipped: `0x03C50C` remains `ef8100_cfg_bits_rmw`; `0x03C674` remains `efff_super_mmio_driver_blob`.

Fifteen previously undefined entries were created as functions when the names were applied: `diag_record_calc_14644` `0x014644`, `nvm_commit_block_32448` `0x032448`, `nvm_seq_calc_30f7c` `0x030F7C`, `nvm_calc_31a34` `0x031A34`, `nvm_param_calc_30be8` `0x030BE8`, `asic_field_calc_1920e` `0x01920E`, `asic_field_calc_193e0` `0x0193E0`, `asic_field_calc_1937c` `0x01937C`, `digio_io_c6e4` `0x03C6E4`, `nvm_coding_calc_319be` `0x0319BE`, `asic_fault_calc_18f76` `0x018F76`, `nvm_seq_calc_31950` `0x031950`, `asic_can_init_19e9c` `0x019E9C`, `asic_calc_199e4` `0x0199E4`, `init_dispatch_14dfe` `0x014DFE`.


## Decode batch 14 (2026-11-29)

A further listing pass (`e46_m3_mk60_818_3_decode_batch14.md`) named 214 still-unnamed function bodies: the remaining tiny stubs under 0x40 B, plus five line-decoded A5xx–A8xx per-channel output-struct field calculators. Highlights:

- After this pass every prologue-detected / call-target function body in `0x0–0x3FFFF` has a catalog name.
- A5xx–A8xx corrections (held out of batches 10/11, added as new rows): `channel_field_calc_a568` `0x00A568`, `channel_field_calc_a5c0` `0x00A5C0`, `channel_field_calc_a62c` `0x00A62C`, `channel_field_calc_a720` `0x00A720`, `channel_field_calc_a822` `0x00A822`.
- Seven new orphan-class tiny bodies with no static inbound: `leaf_calc_15d5c` `0x015D5C`, `asic_set_1a30c` `0x01A30C`, `leaf_calc_1b7c2` `0x01B7C2`, `leaf_calc_2d428` `0x02D428` (now `rpa_kwp_reset_0x25`), `channel_set_2d604` `0x02D604`, `nvm_set_30cb0` `0x030CB0`, `leaf_calc_3c118` `0x03C118`.
- Skipped 11 collisions (existing names left unchanged): ten `*_altentry_*` proposals that landed on orphan-map entries, and `0x03BF10` which remains `ef8004_cfg_bit0_rmw`.

Twenty previously undefined entries were created as functions when the names were applied: `ret_stub_1bd4` `0x001BD4`, `diag_set_1545c` `0x01545C`, `leaf_calc_15d5c` `0x015D5C`, `leaf_calc_16744` `0x016744`, `asic_get_17004` `0x017004`, `asic_get_17026` `0x017026`, `asic_set_1936a` `0x01936A`, `channel_set_21af8` `0x021AF8`, `channel_get_21cb8` `0x021CB8`, `channel_set_21d48` `0x021D48`, `yaw_calc_2b510` `0x02B510`, `leaf_calc_2cbce` `0x02CBCE`, `leaf_calc_2d428` `0x02D428` (now `rpa_kwp_reset_0x25`), `channel_set_2d604` `0x02D604`, `nvm_set_30d86` `0x030D86`, `diag_get_30f5c` `0x030F5C`, `leaf_calc_34f68` `0x034F68`, `ram_flag_3b4f0` `0x03B4F0`, `leaf_calc_3b6f4` `0x03B6F4`, `leaf_calc_3bb98` `0x03BB98`.


## Orphan resolution (2026-11-29)

A reachability pass (`e46_m3_mk60_818_3_orphan_resolution.md`) documented a static inbound on every previously zero-inbound function, or marked it DEAD after exhaustive search. 54 resolved, 3 dead, 0 unexplained. Highlights:

- `init_dispatch_14dfe` `0x014DFE` was a +2 detector split of VBR vec[3] and is merged into the existing `exc_vec3_recoverable` `0x014DFC`. The established `exc_vecN_*` / `vec_misaligned_access` / `reset_handler` scheme is kept.
- Ten 2-byte alt-entry stubs are documented as fall-through entries into the following body; existing functions were not deleted.
- Eight new table-driven handlers: five KWP service-table entries at `0x03ED28`, `mfg_cmd_helper_1bb2e` `0x01BB2E`, and CAN fault handlers `fault_handler_1dd54` `0x01DD54` / `fault_report_thunk_1dd14` `0x01DD14`.
- `asic_can_init_19e9c` `0x019E9C` is renamed `asic_status_byte_read_indexed` [I] (indexed read of `0x4005E9[idx<0x2A]`, bracketed by `0x3C038(0)`/`(1)`; superseded by `asic_cmd_calc_19f92` `0x19F92`).
- Three DEAD vestigial copies: `channel_cmd_adjust` `0x0042CA` (mirrors the channel-cmd path via `0x421E`/`0x3A98`), `asic_status_byte_read_indexed` `0x019E9C`, and `driver_mode_is_7` `0x020A18` (4th of the `0x209CA`/`0x209E4`/`0x209FE` predicate family). No KWP route (no 0x34/0x36 or exec service) and no EOL strings.

## DSC vehicle-model walkthrough corrections (2026-11-29)

A listing walkthrough of the steering, dataset, static/dynamic reference-yaw, inverse-model and AYC-activation chain (`e46_m3_mk60_818_3_dsc_walkthrough.md`) corrected six function names and a set of RAM labels.

Function renames (old name kept in the basis as `formerly X`): `steer_ratio_convert` `0x025062` [C] (formerly `yaw_actuator_calc_25062`), `yaw_offset_comp` `0x02559C` [C] (formerly `yaw_actuator_calc_2559c`), `steer_angle_intake` `0x024F24` [C] (formerly `yaw_set_24f24`), `inverse_single_track_model` `0x00D69A` [I] (formerly `dsc_iir_calc_d69a`), `yaw_ref_dynamic_model` `0x00D98C` [I] (formerly `yaw_os_bar_trip_filter`; this writes the OS reference 0x400474), and `s32_sign` `0x0181AE` [C] (formerly `s32_sign_to_bool_raw`; returns ±1, not 1/0).

RAM labels: six existing names were updated where the identity is clearly better (`yaw_ref_dynamic`, `yaw_meas_filt`, `yaw_os_error_abs`, `yaw_err_rate`, `dsc_active_flags`, `dsc_ref_speed`), and six labels were added (`yaw_offset_learned`, `steer_offset_learned`, `road_wheel_angle`, `steer_implied_inverse`, `steer_residual_inverse`, `coding_steer_set`). `k_ds` `0x40100F` was kept; `coding_dataset_idx` is not clearly better.

The companion dataset-10 comparison of the 818.3 ZC5 image against the 817.3 ZCP image is `e46_m3_mk60_818_3_zcp_dataset10_edit_list.md` (30 cells plus the main-range check word; **CCE4DB57 is valid only for all 30 cells on ZC5**).

The catalog is now **1117** named functions and **181** user labels (1298 rows); confidence on the full catalog is **240 [C]**, **874 [I]**, **3 [?]** for functions and **134 [C]** / **41 [I]** / **6 [?]** for labels.

## Feature-3 / RPA button path names (2026-12-04)

Nine names on the coded feature-3 block and its button were replaced and one basis was corrected; the evidence is in `e46_m3_mk60_818_3_rpa_button.md`. Old names are kept as `formerly X` in the basis. The identity is [I]: coded feature 3 carries the NCS tyre-pressure keyword and the block has the shape of the E9x RPA reset (KWP routine `0x25` / `0x26`), but nothing in the image names it. The KWP routine `0x25` and `0x26` roles themselves are [C].

| Addr | Formerly | Now | Conf |
|---|---|---|---|
| `0x01711C` | `driver_mode_ch1_gpio_get` | `rpa_reset_button_gpio_get` | [I] |
| `0x021F18` | `driver_mode_ch1_optional` | `rpa_button_handler` | [I] |
| `0x40086C` (label) | `driver_mode_ch1` | `rpa_button_mode` | [I] |
| `0x01D4F0` | `can_153_get_b7_mode_bits` | `can_153_get_b7_rpa_lamp` | [I] |
| `0x02CDA0` | `channel_mode_update_cda0` | `rpa_enable_conditions` | [I] |
| `0x02D162` | `channel_b_block_compute_d162` | `rpa_state_init` | [I] |
| `0x02D2CC` | `channel_struct_calc_d2cc` | `rpa_reset_full` | [I] |
| `0x02D428` | `leaf_calc_2d428` | `rpa_kwp_reset_0x25` | [I] |
| `0x02D6C4` | `channel_set_2d6c4` | `rpa_status_set_persist` | [I] |

`mode_transition_valid` (`0x021B8C`) keeps its name and goes from [I] to [C]: the check returns 1 but, for channel 0, can replace the proposed mode with the last published one (veto) depending on `0x400932` bits 0 and 4 and `0x400EB4` bit 0; channel 1 is never vetoed.

The catalog stays at 1298 rows. A recount of the CSV now gives **238 [C]**, **876 [I]**, **3 [?]** for functions (the paragraph above, written on 2026-11-29, quotes 240 / 874 / 3; this recount includes the one [I] → [C] change here) and **134 [C]** / **41 [I]** / **6 [?]** for labels.
