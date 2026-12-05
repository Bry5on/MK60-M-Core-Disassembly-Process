# E46 M3 non-ZCP MK60 (818.3): the coded feature-3 block and its button, with names

2026-12-04. Read-only analysis of the 818.3 image. This is a name-catalog update with the evidence behind it, not a procedure for writing a BIN or a car. **FACT** = read from code, listing or table bytes at the cited address. **INFERENCE** = an interpretation.

Nine names changed (old name kept as `formerly X` in the basis column of `e46_m3_mk60_818_3_names.csv`) and one basis was corrected. The catalog stays at 1298 rows.

| Addr | Formerly | Now | Conf |
|---|---|---|---|
| `0x01711C` | `driver_mode_ch1_gpio_get` | `rpa_reset_button_gpio_get` | [I] |
| `0x021F18` | `driver_mode_ch1_optional` | `rpa_button_handler` | [I] |
| `0x40086C` (label) | `driver_mode_ch1` | `rpa_button_mode` | [I] |
| `0x01D4F0` | `can_153_get_b7_mode_bits` | `can_153_get_b7_rpa_lamp` | [I] |
| `0x02CDA0` | `channel_mode_update_cda0` | `rpa_enable_conditions` | [I] |
| `0x02D162` | `channel_b_block_compute_d162` | `rpa_state_init` | [I] |
| `0x02D2CC` | `channel_struct_calc_d2cc` | `rpa_reset_full` | [I] |
| `0x02D428` | `leaf_calc_2d428` | `rpa_kwp_reset_0x25` | [I] (the KWP routine 0x25 role is [C]) |
| `0x02D6C4` | `channel_set_2d6c4` | `rpa_status_set_persist` | [I] (the KWP routine 0x26 role is [C]) |
| `0x021B8C` | `mode_transition_valid` | name kept, basis rewritten | [C] |

## Why "RPA"

The identity is **INFERENCE**. It rests on two things, and nothing in the image names it (no string, no DTC):

1. FACT: the block is gated by coded feature 3, `coding_feature_get(3)` (`0x3B158`) = bit 9 of the halfword at `0x40102A`, built from EEPROM `0x12A` mask `0x20`. The EEPROM layout note (`e46_mk60_eeprom_layout.md`) lists the community NCS keyword for that bit as `REIFENDRUCKWARNSYSTEM` (an external label, not from the code).
2. FACT: the block has the shape of the E9x RPA flat-tyre monitor reset described in `kwp_dispatch.md`. KWP SID 0x31 routine `0x25` (handler `0x3233C`, requires feature 3) calls `rpa_kwp_reset_0x25` → `rpa_reset_full`, which wipes the block including six-slot arrays, re-initialises it and persists it through NVM; routine `0x26` calls `rpa_status_set_persist`, which sets a status bit (bit 3 of `0x400CA8+3` here; bit 4 on the E9x) and persists it.

What the 818.3 does **not** have is the E9x spectral RPA engine: the E9x `rpa_*` functions and window tables have no counterpart (0–19 % masked n-gram containment, 0 of 396 non-trivial table runs), and the wheel-edge ISRs `0x17D08`–`0x17D92` keep only the last two capture stamps per wheel. So the block is a coded, wheel-based warning feature with a different engine (INFERENCE). Without the NCS keyword the same facts read as "an optional coded feature whose only output is `0x153` byte 7 bits 4..5".

## The block, as the code runs it (FACT unless marked)

- **Detection task** `0x2BC34` / `0x2BC7A`: runs only while `0x400D17+1` bit 5 is set (set at init by `0x2D138` when feature 3 is coded), in 8 phases (counter `0x400D20`), with threshold tables `0x3EC14` / `0x3EBDA`. `rpa_enable_conditions` (`0x2CDA0`) builds the enable: speed window table `0x3EC24` on `0x401038`, a steering bound on `0x40096A` (±22 / ±10), a wheel-acceleration bound (±400) on all four wheel blocks, and ABS / ASC / fault inhibits.
- **Reset**: the task calls `rpa_reset_full` (`0x2D2CC`) when pending-reset bit 2 of `0x400CA8+3` is set. KWP routine `0x25` calls it directly. The button path sets the pending bit (request 1, `0x2D574`).
- **Output**: status getter `0x2D6F4` (9 when the block is disabled, else 1..0xB) → `rpa_button_handler` (`0x21F18`) → indication request `0x21D0C(slot 0, code)` → indication engine `0x21D96` (pattern table `0x3E844`) → active byte `0x4008A8[0]` → `can_153_get_b7_rpa_lamp` (`0x1D4F0`) → **CAN `0x153` byte 7 bits 4..5**: 3 if the low 7 bits are 3 (steady), else the blink bit. The only writers of slot 0 are `rpa_button_handler` with its helpers (`0x21FF8`..`0x22046`) and the lamp test `0x31594` (with feature 3). No port write, ASIC SPI word or lamp-arbiter id is derived from it. KWP read `0x31F48` reports `status == 4 or 5`.
- **Button**: `rpa_reset_button_gpio_get` (`0x1711C`) reads `0x40063B` bit 6, pressed when clear, after the shared validity bits (`0x40063A` bit 3, `0x40063B` bit 4). It is channel 1 of the driver-mode state machine, with its own modes 8–14 (`rpa_button_mode`, `0x40086C`, powers up at 9) and its own stuck-button fault `0x92000`. `rpa_button_handler` turns mode changes into requests for `0x2D768`: mode 8 or 11 → request 2 (set the request flag, `0x400D17+2` bit 1), mode 9 → 3 (clear it), mode 10 → 1 (`0x2D574`, or `0x2D57E` when bit 1 of `0x400CA8+3` is set); each is subject to the status conditions. It never issues request 4. A hold of at least 571 ticks (≈ 5.7 s if the tick is 10 ms, INFERENCE) followed by release is what produces mode 10, so the long-hold-and-release path ends in the same reset as KWP routine `0x25` (request 1 sets the pending bit that the task acts on).
- **No effect on DSC**: no traction, yaw or estimator code reads channel 1's mode (checked on the ZCP twin `0x22440`; the 818.3 handler is the same routine). The 820.3 twin is `0x21DAC`; it has only 8 of the 14 channel-1 table rows.

## `mode_transition_valid` (`0x21B8C`): basis corrected

It always returns 1, but it is not a pass-through. For channel 0 it can replace the proposed mode and sub with the last published pair (`0x400886 + 2·ch`), which vetoes the change. Taking the current mode from `r3` (INFERENCE for that reading of the register):

| Proposed mode | Current mode | Result |
|---|---|---|
| 0 | 1 or 4 | vetoed while `0x400932` bit 0 (`dsc_active_flags`) is set |
| 1 | 0 or 4 | accepted only if `0x400EB4` bit 0 **and** `0x400932` bit 4 are both set |
| 4 | 0 | same rule as proposed mode 1 |
| 4 | 1 | vetoed while `0x400932` bit 0 is set |
| any other | any | accepted |

For any other channel (`r2 ≠ 0`) it returns 1 without touching anything, so **channel 1 is never vetoed**. The ZCP twin `0x21DF0` applies the same rules to channels 0 and 2 against `0x40095A` bits 0 and 4 and `0x400EE4` bit 0.

## Corrections made to earlier notes

- `zcp_m_track_mode.md`: the validity check does not always apply the row (above); channel 1 has 14 identical rows in both the ZCP (rows 12–25) and the 818.3 (rows 14–27), 8 on the 820.3 (rows 14–21), not "twelve plus two"; a channel-2 change to mode 2 sets channel 0 to (0, 1) if it was 0 and otherwise to (1, 0), which is not a flip; `0x21DAC` is the 820.3 channel-1 handler (ZCP `0x22440`, 818.3 `0x21F18`).
- `zcp_can_frames.md`: the ZCP `0x153` 7.4 byte `0x4008D0` is indication slot 0, driven by the channel-1 handler, not by channel 0.
- Request 4 (`0x2D6C4` here) is reached through KWP routine `0x26`; the button handler issues only requests 1, 2 and 3.

## Open

- What the block's status codes 1..0xB mean physically, and what the cluster does with `0x153` byte 7 bits 4..5 codes 1/3/4/5 (outside this firmware).
- A bench confirmation: coding feature 3 on and watching the lamp, or grounding the channel-1 pin for about 6 s and watching the block state (`0x400CA8`..) reset.
- The 10 ms tick period behind the "571 ticks" figure is taken from earlier notes, not measured.
