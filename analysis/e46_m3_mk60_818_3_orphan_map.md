# E46 M3 non-ZCP MK60 — 818.3 orphan-function map

2026-11-29. Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. This note names functions that a first static reachability pass treated as orphans (no `bsr` / `jsri` callers, and not present as a 32-bit code pointer in a first word scan), then records the edges a second pass found.

Companion: `e46_m3_mk60_818_3_function_names.md`, `e46_m3_mk60_818_3_names.csv`, `e46_m3_mk60_818_3_nvm_write_family.md`.

## What was named

21 functions (plus two already-named ones that matched the same first-pass shape and were skipped):

| Addr | Name | Conf | Role |
|---|---|---|---|
| 0x02B3B0 | `nvm_commit_pair_9EA` | [C] | gate 0x4009EA; commit record pair 0x3EAA8/0x3EAB0 |
| 0x031326 | `nvm_commit_seq_1EE` | [C] | state machine 0x4011EE; commit five records |
| 0x031476 | `eeprom_block_load_1BE` | [C] | four `eeprom_block_read` loads into 0x4011BE |
| 0x0161E4 | `nvm_dir_status_match` | [C] | NVM directory status helper |
| 0x01620C | `eeprom_block_read` | [C] | gated EEPROM block read via table 0x3DAA0 |
| 0x017074 | `flag_40063A_probe` | [C] | probe 0x40063A bits |
| 0x02E204 | `chan_struct_avg_tail` | [I] | per-channel average / saturate tail |
| 0x02B512 | `fault_af4_speed_gate` | [I] | speed-gated fault latch on 0x400AF4 |
| 0x0342D6 | `pulse_period_fsm_e54` | [I] | pulse-period FSM on 0x400E54 |
| 0x02B996 | `cal_curve_8e1_apply` | [I] | calibration curve via `interp_linear_xy` |
| 0x029824 | `yaw_ref_iir_blend5` | [I] | five-tap IIR yaw/ref blend |
| 0x03A964 | `status_pack_f6e` | [I] | status packer into 0x400F6E |
| 0x03AAA4 | `status_pack_ecc` | [I] | status packer into 0x400ECC |
| 0x0056D0 | `channel_status_305` | [I] | per-channel status refresh |
| 0x0042CA | `channel_cmd_adjust` | [I] | actuator command adjuster |
| 0x00304E | `channel_bank_fsm` | [I] | channel-bank arbitration FSM |
| 0x00A038 | `channel_bank_scan_clear` | [I] | channel-bank status clear / re-arm |
| 0x001BD8 | `setpoint_corr_calc` | [I] | setpoint / correction calculator |
| 0x011528 | `channel_yaw_state_update` | [I] | channel↔yaw state synchronizer |
| 0x024874 | `rate_limit_97e` | [I] | asymmetric rate limiter on 0x40097E |
| 0x028E7E | `ayc_obs_pack_large` | [I] | large AYC observation packer |

Eleven inferred entries were corrected −2 bytes: the first-pass heuristic keyed on the `subi` frame setup and missed a leading `lrw` prologue. `channel_cmd_adjust` at 0x42CA was already the true entry.

Skipped already-named: `driver_mode_is_7` 0x20A18, `r_ref_sibling` 0x29898.

## Edges the second pass found

The first pass missed short `bsr`/`br` forms and ROM pointer-table slots. A follow-up scan (absolute-word scan + Ghidra xrefs) turned several "orphans" into ordinary callees:

### Direct short `bsr` / tail-call `br` wrappers

| Caller | Edge | Target |
|---|---|---|
| `FUN_0002af88` | `br` @ 0x2AF94 (after restore LR) | `nvm_commit_pair_9EA` |
| `FUN_0002ba18` | `br` @ 0x2BA22 (after restore LR) | `cal_curve_8e1_apply` |
| `FUN_0003108c` | `br` @ 0x31098 (after restore LR) | `nvm_commit_seq_1EE` |
| `FUN_00033f14` | `br` @ 0x33F20 (after restore LR) | `pulse_period_fsm_e54` |
| `FUN_000295d8` | `br` @ 0x29604 (after restore LR) | `r_ref_sibling` |
| `FUN_000295d8` | `bsr` @ 0x295FE | `yaw_ref_iir_blend5` |
| `FUN_00005764` | `bsr` @ 0x57CA | `channel_status_305` |
| `FUN_00001d24` | `bsr` @ 0x1D28 | `setpoint_corr_calc` |
| `FUN_000247ec` | `bsr` @ 0x247F2 | `rate_limit_97e` |

The first six are thin wrappers: `subi`/`st.w r15`, one or two sibling `bsr`s, then `ld.w r15` / `addi` / `br` into the named function (tail call). The last three are ordinary `bsr` call sites inside larger functions.

### ROM pointer-table slots → `jsri` (computed call through a pool word)

Mechanism: `jsri <pool_addr>` loads the 32-bit code pointer at that ROM address and calls it. Ghidra reports these as COMPUTED_CALL; the pool word is a DATA xref.

| Pool word | `jsri` site | Containing function | Target |
|---|---|---|---|
| 0x1036C | 0x10010 | `FUN_0000fffc` | `channel_yaw_state_update` |
| 0x23ACC | 0x23A5E | `wheel_post_frame` | `channel_bank_fsm` |
| 0x21040 | 0x20F1C | `FUN_00020ed4` | `channel_bank_scan_clear` |
| 0x2DC64 | 0x2DA1E | (in-line near channel avg path) | `chan_struct_avg_tail` |
| 0x3A6D0 | 0x3A632 | `FUN_0003a628` | `status_pack_f6e` |
| 0x3A6D4 | 0x3A634 | `FUN_0003a628` | `status_pack_ecc` |

Helpers (`nvm_dir_status_match`, `eeprom_block_read`, `flag_40063A_probe`) also appear as literal-pool / table words with ordinary dataflow uses; they were never true orphans.

### Still without a static edge in this pass

`channel_cmd_adjust`, `ayc_obs_pack_large`, `fault_af4_speed_gate`, `eeprom_block_load_1BE`, `driver_mode_is_7` — no short `bsr`/`br` wrapper and no ROM pointer-table slot found yet (entry−2 thunks alone do not count). Reachability for those may still be via a RAM function-pointer filled at runtime, or a call form not covered here.

## Method notes

- Image: 818.3, M·CORE BE, base 0.
- First pass: function discovery by prologue, then reject any address present as a BE 32-bit word or targeted by a long `jsri`/`bsr` form.
- Second pass: short `br`/`bsr` (0xF000–0xFFFF) landing scan; absolute-word scan; Ghidra xrefs on the named entries (COMPUTED_JUMP for the tail wrappers, COMPUTED_CALL + DATA for the table slots).


## Follow-up (2026-11-29)

A later high-yield pass (`e46_m3_mk60_818_3_high_yield_batch2.md`) found two more bodies with no static inbound, of the same class as the table above:

| Addr | Name | Conf | Role |
|---|---|---|---|
| 0x01DD18 | `fault_a0010_set_748` | [I] | `fault_report_latch(0xA0010)`, then `0x400748` bits 0–2 and `0x40073E[1]` bit 5 |
| 0x01DD3A | `fault_a0010_latch_748` | [I] | `fault_report_latch(0xA0010)`, then `0x400748` bits 0–2 |

No `bsr`/`jsri` and no static pointer word to either address was found in this pass. They are in the name catalog; they remain unreached by static edges.


## Follow-up (2026-11-29, batches 3–7)

A later decode pass (`e46_m3_mk60_818_3_decode_batches_3_7.md`) found one more body with no static inbound:

| Addr | Name | Conf | Role |
|---|---|---|---|
| 0x03929A | `noop_ret_stub_3929a` | [C] | bare `jmp r15` (no-op stub) |

No `bsr`/`jsri` and no static pointer word to this address was found in this pass. It is in the name catalog; it remains unreached by static edges.
