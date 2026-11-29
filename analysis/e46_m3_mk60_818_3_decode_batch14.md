# E46 MK60 818.3 (M3) — decode batch 14 (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. Proposed names are inferred from RAM, callee, hardware, and instruction-shape fingerprints in the listing ([I]). Tiny-stub names are deliberately thin scaffolding labels (setter / getter / leaf calc / flag / thunk / ret_stub / altentry / MMIO) and can be upgraded when a parent decode pins the exact meaning.

Companion catalog: `e46_m3_mk60_818_3_names.csv`. This pass adds 214 function names from 225 proposed rows: the remaining tiny stubs under 0x40 B, plus five line-decoded A5xx–A8xx per-channel output-struct field calculators. Eleven proposed rows collided with names already in the catalog and were skipped (below). After this pass every prologue-detected / call-target function body in `0x0–0x3FFFF` has a catalog name.

## Skipped (existing name left unchanged)

Ten proposed 2-byte `*_altentry_*` labels landed on addresses already named in the orphan-map pass (the −2-byte leading-`lrw` entry corrections). One leaf landed on an already-named EF8004 helper:

- `0x001BD8` proposed `control_altentry_1bd8` is already `setpoint_corr_calc` [I]
- `0x00304E` proposed `control_altentry_304e` is already `channel_bank_fsm` [I]
- `0x0056D0` proposed `control_altentry_56d0` is already `channel_status_305` [I]
- `0x00A038` proposed `control_altentry_a038` is already `channel_bank_scan_clear` [I]
- `0x011528` proposed `chanbank_altentry_11528` is already `channel_yaw_state_update` [I]
- `0x024874` proposed `yaw_altentry_24874` is already `rate_limit_97e` [I]
- `0x029824` proposed `tcs_altentry_29824` is already `yaw_ref_iir_blend5` [I]
- `0x02E204` proposed `channel_altentry_2e204` is already `chan_struct_avg_tail` [I]
- `0x03A964` proposed `channel_altentry_3a964` is already `status_pack_f6e` [I]
- `0x03AAA4` proposed `channel_altentry_3aaa4` is already `status_pack_ecc` [I]
- `0x03BF10` proposed `leaf_calc_3bf10` is already `ef8004_cfg_bit0_rmw` [C]

## A5xx–A8xx corrections (previously held, now added)

`0x00A568`, `0x00A5C0`, `0x00A62C`, `0x00A720`, and `0x00A822` were held out of batches 10/11 because recovered bounds appeared to over-extend, so they were not in the catalog. They are added here as new rows (not updates) with the line-decoded mechanism: per-channel output-struct field calculators. r2 is a per-channel output struct pointer; each writes a computed, clamped setpoint halfword into a fixed struct offset, gated on control-block flags and the `0x400644` global state word (bit 7 = channel-active):

- `channel_field_calc_a568` `0x00A568` — struct+0xA (setpoint −100/−400/−1000 minus 0x4010E4 delta); real size 0x58
- `channel_field_calc_a5c0` `0x00A5C0` — struct+0xC (clamp 22 on 0x400644 bit7; zero on 0x401035 bit3 gates; add struct+0x0); real size 0x62
- `channel_field_calc_a62c` `0x00A62C` — struct+0x16 (−126/−80 via rsub of 0x40103D); real size 0xF4
- `channel_field_calc_a720` `0x00A720` — struct+0x10 (multi-flag gate, limit 3000 at 0x401038); real size 0x102
- `channel_field_calc_a822` `0x00A822` — struct+0x0 and +0x2 (diff of 0x4010E4 fields, doubling); real size 0xBE

The CSV `source` for these five is `818.3 listing (A5xx–A8xx field-calc correction)`. The basis keeps the `CORRECTION of batch10/11 CAUTION (line-decoded…)` text.

## New orphans (zero static inbound)

Seven tiny bodies in this batch have no static inbound (pointer / computed-jump residue): `leaf_calc_15d5c` `0x015D5C`, `asic_set_1a30c` `0x01A30C`, `leaf_calc_1b7c2` `0x01B7C2`, `leaf_calc_2d428` `0x02D428`, `channel_set_2d604` `0x02D604`, `nvm_set_30cb0` `0x030CB0`, `leaf_calc_3c118` `0x03C118`.

## Catalog

1071 → 1285 rows (896 → 1110 named functions; 175 labels unchanged). Added rows: 214 [I] (209 tiny stubs + 5 field-calc corrections). Full catalog functions: 237 [C], 870 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).

Twenty previously undefined entries were created as functions when the names were applied: `ret_stub_1bd4` `0x001BD4`, `diag_set_1545c` `0x01545C`, `leaf_calc_15d5c` `0x015D5C`, `leaf_calc_16744` `0x016744`, `asic_get_17004` `0x017004`, `asic_get_17026` `0x017026`, `asic_set_1936a` `0x01936A`, `channel_set_21af8` `0x021AF8`, `channel_get_21cb8` `0x021CB8`, `channel_set_21d48` `0x021D48`, `yaw_calc_2b510` `0x02B510`, `leaf_calc_2cbce` `0x02CBCE`, `leaf_calc_2d428` `0x02D428`, `channel_set_2d604` `0x02D604`, `nvm_set_30d86` `0x030D86`, `diag_get_30f5c` `0x030F5C`, `leaf_calc_34f68` `0x034F68`, `ram_flag_3b4f0` `0x03B4F0`, `leaf_calc_3b6f4` `0x03B6F4`, `leaf_calc_3bb98` `0x03BB98`.
