# Dataset slots vs coding names, by image (v3)

There are **two different coding settings**, and they pick two different things. Body-style coding (`BAUART` / `BAUART_MK60`) picks the A / B / T-table **slot** (the numbered column in the flash). Steering-ratio coding (`LENKWINKELKENNLINIE_2`) picks a **steering-ratio set** (how handwheel angle is turned into road-wheel angle). The steering-ratio werts do not select the A / B slot.

The flash images themselves do not contain names like “csl” or “coupe”; they only have numbered slots and numbered steering sets. For the M3 images, C06 maps **slot 10** (BAUART_MK60 = csl (value 10)) to `coupe_s` (the car’s traces say `csl` for that same slot); stock vs ZCP is different *numbers* in that same slot 10 (BAUART_MK60 = csl (value 10)). What is known for the non-M 820.3 image is its steering-ratio sets (only sets 1–3; set 2 is the non-M map). Which A / B slot a real non-M car uses is still not known.

## 1. Body-style coding → A / B / T-table slot

| Image | Slots in the flash tables | Coding file that assigns names | Named slots (number → description) | Source | Label |
|---|---|---|---|---|---|
| E46 MK60 818.3 (M3), `AUPY2681.ZC5` | 14 slots, numbered 0–13 | `MK60.C06` (the M3 coding index) | **10 → `coupe_s`** (BAUART_MK60 = csl (value 10); the car’s traces say **`csl`** for this same slot); 11 → `coupe`; 12 → `cabrio`. Slots 0–9 and 13 exist in the flash but have no name in C06. | `MK60.C06`; example C06 NCS traces (BAUART_MK60 = csl (value 10)); `coding_dataset_pass17.md` | **FACT** for the three C06 numbers and for the traces. **[I]** only that the pack name `coupe_s` and the trace name `csl` are the same slot; either way the number is 10. |
| E46 MK60 817.3 (M3 ZCP), `AWPY3381.ZC4` | 14 slots, numbered 0–13 (same layout as 818.3) | The same `MK60.C06`. ZCP does not change this map. | Same as 818.3: 10 (BAUART_MK60 = csl (value 10)) is still the `csl` / `coupe_s` slot. The ZCP change is the *values* in slot 10 (BAUART_MK60 = csl (value 10)) (for example B is 2400 here, 1565 on stock 818.3). Other slots match stock 818.3. | Same C06 sources, plus the two flashes | **FACT** |
| E46 MK60 818.3 (M3), `AUPY3482.9C3` | 14 slots, numbered 0–13. Same 30 slot-10 (BAUART_MK60 = csl (value 10)) values as ZC5, stored 0x60 lower in the file. | The same `MK60.C06` (still an 818.3 M3 image, not non-M). | Same names as ZC5. | The 9C3 dump compared with ZC5; C06 as above | **FACT** |
| E46 MK60 820.3 (non-M), `APPY2782.KC8` | 15 slots, numbered 0–14 | No coding file was read for this unit. Non-M indexes `MK60.C03` / `C04` / `C05` are the relevant family, not C06. | **No evidenced name for this slot on this image (same slot, BAUART_MK60 not read).** C03/C04/C05 name `coupe_m` as **8** (not 10). A 2022 wagon C04 trace (a different unit) is coded `touring_s`; the number for `touring_s` was not recorded. | 820.3 dump (slot count; slot 10 exists); `coding_dataset_pass17.md` (`coupe_m` = 8); wagon C04 NCS trace (`touring_s`) | **FACT** for those points. **Still not known:** which A / B slot a real non-M car (including this 820.3 unit, or a ZHP) actually uses. |

## 2. Steering-ratio coding → steering-ratio set (not the A / B slot)

NCS `LENKWINKELKENNLINIE_2` data value `d` selects steering-ratio set `d+1`. Source: E46 NCS daten, written up in `e46_steering_ratio_tables.md`. **FACT** from the daten file; the firmware instruction that reads this field was not traced in the 818.3 listing (open item in that note).

| Wert | Data | Set | Use |
|---|---|---|---|
| wert_10 | 00 | 1 | default |
| wert_02 | 01 | 2 | non-M (DSC3 / LENK_I_50 map, centre ratio 16.00) |
| wert_03 | 02 | 3 | not identified |
| wert_04 | 03 | 4 | CSL / ZCP rack map (centre ratio 16.80) |
| wert_05 | 04 | 5 | M3 standard (centre ratio 16.82) |
| (none listed) | — | 6 | present on the M3 flashes only; no wert in the list |

| Image | Steering-ratio sets in the flash | What that means |
|---|---|---|
| 818.3 M3 `AUPY2681.ZC5` and 817.3 ZCP `AWPY3381.ZC4` | Sets 1–6, **byte-identical** on both M3 images (818.3 block at 0x3E908; ZCP at 0x3EF5C) | Choosing set 2 vs set 4 is a coding choice, not a flash difference between stock M3 and ZCP. The example M3 has been run at `wert_04` (set 4). |
| 818.3 M3 `AUPY3482.9C3` | Same six sets as ZC5 (this is still an M3 image) | Same map as ZC5. |
| 820.3 non-M `APPY2782.KC8` | **Sets 1–3 only**, byte-identical to M3 sets 1–3. Sets 4–6 are not in this image. | The non-M steering map is set 2 (`wert_02`), and it is present. `wert_04` / `wert_05` have no table on this flash. |

## What the comparison CSV uses at index 10 (BAUART_MK60 = csl (value 10) on M3/ZCP; same slot, BAUART_MK60 not read on 820.3), and why

For every image, “index 10” means A / B / T-table slot number 10, selected by body-style coding (`BAUART`), **not** by the steering-ratio wert. On 818.3, 817.3 ZCP, and 9C3, that is BAUART_MK60 = csl (value 10). The CSV puts those values next to the 820.3 column (same slot, BAUART_MK60 not read) so the same *index* can be compared. That 820.3 cell is not evidenced to be a “csl” or “M3” slot; it is only the same number.

**Still not known:** which A / B slot a real non-M car selects. The steering-ratio mapping above does not fill that gap.
