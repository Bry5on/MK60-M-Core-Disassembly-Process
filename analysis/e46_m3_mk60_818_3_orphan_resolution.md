# E46 MK60 818.3 (M3) — orphan resolution (2026-11-29)

Read-only analysis of the 818.3 (non-ZCP E46 M3) Continental Teves MK60 image. This pass gives every previously zero-static-inbound function a documented inbound reference (kind + ref address + mechanism), or marks it DEAD with an exhaustive search record.

Companion catalog: `e46_m3_mk60_818_3_names.csv`. Starting set: 57 orphans (batch-flagged ORPHAN rows, the earlier orphan map, the ten batch-14 `*_altentry_*` collisions, and the two fault latchers at `0x01DD18`/`0x01DD3A`).

**54 resolved** to a concrete inbound (jsri through a literal-pool slot, direct bsr, dispatch table, fall-through from a 2-byte alt-entry, branch/tail, jmpi-table then fall-through, or VBR vector). **3 documented DEAD** (vestigial superseded copies; the address never appears as a word in the image). **0 unexplained pointer/computed-jump residue.**

Inbound evidence is stored in each row's `basis` as a leading `[inbound <kind> ref=…]` or `[DEAD none_dead]` tag.

## 0x014DFE merged into 0x014DFC

`init_dispatch_14dfe` at `0x014DFE` was a +2 detector split of the Vector 3 handler. VBR vec[3] @ image `0xC` points at `0x014DFC`, already named `exc_vec3_recoverable` [I] in the vector/ISR pass (pushes r1–r15, mfcr EPC, logs, advances EPC, returns). The split function was removed and the body of `exc_vec3_recoverable` now covers `0x14DFC–0x14E1F`. The established exception-vector scheme is kept (`exc_vec1_fatal_halt` / `exc_vec2_fatal_halt` / `exc_vec3_recoverable` / `exc_vec4_fatal_halt` / `exc_default_fatal_halt` / `vec_misaligned_access` / `reset_handler`). The `init_dispatch_14dfe` catalog row was deleted.

## Ten altentry 2-byte stubs

Each of these catalog functions is a real call target (bsr/jsri) and falls through, with no ret/jmp, into the body two bytes later. The +2 address is not a separate catalog function. Existing functions were not deleted; inbound-edge basis was added:

- `setpoint_corr_calc` `0x001BD8` → body `0x001BDA`
- `channel_bank_fsm` `0x00304E` → `0x003050`
- `channel_status_305` `0x0056D0` → `0x0056D2`
- `channel_bank_scan_clear` `0x00A038` → `0x00A03A`
- `channel_yaw_state_update` `0x011528` → `0x01152A`
- `rate_limit_97e` `0x024874` → `0x024876`
- `yaw_ref_iir_blend5` `0x029824` → `0x029826`
- `chan_struct_avg_tail` `0x02E204` → `0x02E206`
- `status_pack_f6e` `0x03A964` → `0x03A966`
- `status_pack_ecc` `0x03AAA4` → `0x03AAA6`

Related fall-through / lead-in pairs that already had catalog entries also received inbound tags, including `yaw_calc_2b510` `0x02B510` → `fault_af4_speed_gate` `0x02B512` (jmpi `[0x23B98]=0x2B510` in `drvmode_table_calc_23ae8`; the catalog entry had already been corrected from `0x02B514`).

## New functions from pointer tables (8)

KWP service table @ `0x03ED28`, stride 0xC, walker `nvm_seq_dispatch_31758` (`jsr r7` @ `0x031870`):

- `kwp_svc_handler_319fa` `0x0319FA` — rec[0] @ `0x03ED28`
- `kwp_svc_handler_31fe0` `0x031FE0` — rec[3] @ `0x03ED4C`
- `kwp_svc_handler_31bb2` `0x031BB2` — rec[8] @ `0x03ED88`
- `kwp_svc_handler_3233c` `0x03233C` — rec[9] @ `0x03ED94`
- `kwp_svc_handler_3211a` `0x03211A` — rec[10] @ `0x03EDA0`

mfg/KWP command table @ `0x03DBE8`, indexer `mfg_cmd_dispatch` (`lrw=0x3DC08` @ `0x1BEAA`):

- `mfg_cmd_helper_1bb2e` `0x01BB2E` — slot[28] @ `0x3DC58`

CAN fault/timeout table @ `0x03DE98`, walker `can_veh_timeout_and_txcount` (`lrw` @ `0x1C1E0`):

- `fault_handler_1dd54` `0x01DD54` — handler word @ `0x03DEAC`
- `fault_report_thunk_1dd14` `0x01DD14` — handler word @ `0x03DEC4`

Seven of those eight had no recovered function at the entry; one (`mfg_cmd_helper_1bb2e`) already had a function body and was named in place.

## DEAD / vestigial (3)

These have a real prologue and body but no static inbound of any kind after exhaustive search, and the address never appears as a word in the image (so no RAM function-pointer or computed jump could load them). There is no KWP route (no 0x34/0x36 or exec service) and no EOL strings. They are vestigial superseded copies, not unexplained residue:

- `channel_cmd_adjust` `0x0042CA` [I] — mirrors the channel-cmd path via `0x421E`/`0x3A98` (`channel_calc_dispatch_421e` / curve_interp).
- `asic_status_byte_read_indexed` `0x019E9C` [I] — renamed from `asic_can_init_19e9c`. Indexed read of `0x4005E9[idx<0x2A]`, bracketed by `0x3C038(0)`/`(1)`; superseded by `asic_cmd_calc_19f92` (`0x19F92`).
- `driver_mode_is_7` `0x020A18` [C] — 4th of the predicate family `0x209CA`/`0x209E4`/`0x209FE` (`_is_off` / `driver_mode_is_longpress` / `_is_mdm`).

## Held back

`0x000230` was proposed as an `rfi` stub. The image at `0x230` is data, not code: pointers `0x3DB08`/`0x3DC80`/`0x3DA02` immediately after the `"LOCK"` marker at `0x200` and a pad of `0xFF`. It is not a VBR target. No catalog row was created.

`0x02B514` was not added: `fault_af4_speed_gate` already lives at `0x02B512`.

## Catalog

1285 → 1292 rows (1110 → 1117 named functions; 175 labels unchanged). Net: −1 (`init_dispatch_14dfe`) +8 new table handlers; one existing function renamed (`0x019E9C`). Added rows: 8 [I]. Full catalog functions: 237 [C], 877 [I], 3 [?]; labels unchanged (124 [C] / 44 [I] / 7 [?]).
