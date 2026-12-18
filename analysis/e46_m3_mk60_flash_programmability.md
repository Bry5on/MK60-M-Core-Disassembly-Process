# E46 MK60 flash programmability and the SGFM flash module

Hand-written note (2026-11-21; updated 2026-12-17). Companion to `e46_m3_mk60_kline_access_and_flash.md`,
`e46_m3_mk60_image_check_word.md`, `e46_m3_non_zcp_mk60_image.md`, `nonm_mk60_image.md` and
`zcp_mk60_image.md`. Addresses are from the 818.3 non-ZCP image unless a twin is named. This is a
description of what the three E46 application images contain and do not contain; it is not a
procedure for programming a module, and nothing here was written to a car.

Confidence: **[C]** read from the image/listing or a cited public datasheet, **[I]** inferred,
**[open]** not established.

## Summary
The E46 MK60 MCU is a Motorola M·CORE part whose on-chip flash is **SGFM-class** (Second Generation
Flash for M·CORE, the MMC2114 family), not the older CMFR (MMC2107). The three application dumps
contain **no flash program/erase driver, no bootloader, and no copy-to-RAM programming stub** — the
same "flat program, no loader" finding recorded in the image notes, now tied to the specific flash
technology. A resident routine therefore cannot program the program-flash region; that must go
through the SGFM controller. The application images still do not drive those registers, but the
family base is the M·CORE constant **`0x00D00000`** ([*MMC2114 Advance Information Manual*, MMC2114/D
Rev. 1, April 2002, Table 10-2](../docs/references/MMC2114D_Rev1_Apr2002.pdf)). Every SGFM register is supervisor-only; user-mode accesses have no
effect and result in a cycle-termination transfer error, which matches bench probes of `0xD00000`
from a user-mode stub. No live program or erase has been demonstrated. The resident KWP/K-line stack offers no download service and
no programming session, and the SecurityAccess (0x27) scheme — though symmetric — reaches only plain
memory stores, never flash program/erase. The "813.3/817.3 flashable, 818.3 not" split reported by
the community is therefore **not encoded in the application image**; it is external (a bootloader
reached by an authenticated programming mode, and/or a hardware/ID gate).

## 1. SGFM-class flash, and the security/config field at 0x200
Right after the M·CORE vector table (0x0–0x1FF), offset **0x200** holds the bytes `4C 4F 43 4B`
("LOCK"), then `FF`. That is exactly the SGFM flash configuration/security field location
(0x200–0x022B per Freescale AN2286): a 4-byte security word, an 8-byte backdoor key, and per-sector
program/erase and access-mode protection fields, all copied into SGFM registers at reset. The
security word reads as **secured** (low bits set), with the backdoor key **unset** (`FF`). All three
E46 images carry the same "LOCK" word. [C]

The 256 KB image size and this config-field layout place the part in the **MMC2114/SGFM family**
(256 KB, SGFM), not the 128 KB MMC2107/CMFR. [C]/[I]

## 2. SGFM program/erase model (from public silicon docs)
From Freescale AN2286, AN1756 and the SGFM/ColdFire-CFM register model:
- Registers: a configuration register (CBEIE/CCIE), a **clock-divider (CLKD)** register that must be
 written once before any command (or no command executes), a **status** register with **CBEIF**
 (command-buffer-empty, bit 7) and **CCIF** (command-complete, bit 6) plus ACCERR/PVIOL/BLANK, a
 **command** register, and protection/security registers.
- Commands ([*MMC2114*](../docs/references/MMC2114D_Rev1_Apr2002.pdf) Table 10-5): **`$05` erase-verify** (RDARY1 / all 1s), **`$20` word program**
 (PGM), **`$40` page erase** (PGERS), **`$41` mass erase** (MASERS).
- Sequence: write CLKD once; clear ACCERR/PVIOL; write the target word to the flash address; write
 the command; write 1 to CBEIF to launch; poll CCIF until set.
- Granularity: **program = one 32-bit word; page erase = 1 KB** (two interleaved 512-byte pages;
 low address bits ignored). [C]

This **corrects** the earlier inference (in `e46_m3_mk60_kline_access_and_flash.md`) that the erase
block might be 4 KB from the ZCP padding: SGFM page erase is **1 KB**. Under a 1 KB page, the
dataset-10 A/B cells (`0x3E8A4`–`0x3E8C1`) and the 818.3 check word (`0x3FCE4`) fall in **different**
1 KB pages (`0x3E800` and `0x3FC00`), each of which is mostly live data and would have to be buffered
and reprogrammed word-by-word. [I]

## 3. No flash-controller driver in any image; family base is `0x00D00000`
A scan of every `lrw` pool constant in the on-chip peripheral window `0x00C00000`–`0x00FFFFFF`,
across 817.3, 818.3 and 820.3, finds the live modules (clock `0xC10000`, PIT `0xC80000`, SCI
`0xCC/0xCD0000`, a CAN controller at `0xCF0000`, a second CAN at `0xFA0000`, a watchdog/clock/CRC
block at `0xEF82xx`, the SIM at `0xFF0000`) but **no block driven as a flash command/status/clock
controller**. The stock M·CORE flash-control slot `0x00D00000` appears only as data, never as a
code-driven MMIO base. [C]

That does not mean the address is unknown. The [*MMC2114 Advance Information Manual* (MMC2114/D
Rev. 1, April 2002)](../docs/references/MMC2114D_Rev1_Apr2002.pdf) maps FLASH registers (SGFM) at **`0x00D00000`** (CMFR occupied the same slot on
the MMC2107). Table 10-2 marks every SGFM register **supervisor access only**: user-mode accesses
have no effect and result in a cycle-termination transfer error. Bench probes of `0xD00000` from a
user-mode RAM stub faulted in exactly that way. The
earlier “base not pinned; also try `0x00F60000`” wording is superseded by the manual map in this
section. Elevated bench, 2026-11-26: after `0x10A1` set supervisor, halfword reads of `0xD0001C`
and the other `0xD00000` offsets tried, and a single probe of `0x00F60000`, still faulted (no
survival `0x66`). Those MMC2114-family candidate bases are not a live flash-controller map from
elevated mfg A6 exec on this 818.3. The manual cite above stays. See
`e46_m3_mk60_elevated_mmio_findings.md`.

Register offsets in that manual, for a program/erase stub that could drive this map: **SGFMUSTAT**
`0xD0001C` (idle ≈ `0xC0`), **SGFMCMD** `0xD00020`. See
`e46_m3_mk60_kline_access_and_flash.md` (“Flash write path (SGFM)”) and `zcp_mfg_exec_path.md` §4.
[C] for the manual map and privilege rule; [C] that user-mode probes fault; **[open]** that a
supervisor stub can complete a live program or erase.

## 4. KWP service table: no download, no programming session
Both the 817.3 and 818.3 images carry the **same 17-service KWP table** (817.3 at `0x3F358`, 818.3
at `0x3ED24`), identical in SIDs, lengths and gating levels — only handler addresses shift:
`0x14, 0x10, 0x20, 0x18, 0x17, 0x1A, 0x21, 0x27, 0x30, 0x31, 0x3B, 0x22, 0x2E, 0x3E, 0x09, 0x23,
0x3D`. There is **no RequestDownload (0x34), TransferData (0x36) or RequestTransferExit (0x37)**, and
StartDiagnosticSession rejects the programming sub-function `0x85` (observed as `7F 10 12`,
sub-function-not-supported). [C] No `0x7xx` diagnostic identifiers exist on either CAN bus, so
workshop access stays on K-line (see companion doc). [C]

## 5. SecurityAccess (0x27): symmetric, and still not a flash door
The 0x27 handler (818.3 `0x31A82`, 817.3 `0x31F4A`, byte-identical) implements **three
request/send levels**. On a correct key it records a granted level that gates other services:
- a base level (basic diagnostics),
- a mid level that enables ReadMemoryByAddress (`0x23`),
- a top level that enables WriteMemoryByAddress (`0x3D`).

The seed is drawn from a live counter and the key is a **symmetric, in-firmware transform of the
seed** (no asymmetric/public-key material appears in the 0x27 path). The scheme is therefore
reversible in principle from the image. The exact per-image constants and transform steps are left
out of this public note on purpose.

Crucially, **unlocking 0x27 does not advance flash programming.** Even at the top level,
WriteMemoryByAddress (`0x3D`) is a plain CPU store — it writes RAM and single EEPROM bytes but does
not run the SGFM program/erase sequence — and RoutineControl (`0x31`) exposes only sensor/valve
calibration routines (IDs `0x20`–`0x26`), none of which erase or program flash. [C]

## 6. The flashable/locked split is external
The community record (NA M3 Forums MK60 thread; ATE/Teves "Motorsport Flash" vendor) is that
**813.3 and 817.3/ZCP units are reprogrammable while 818.3 is not**, and that the flash is done over
CAN/K-line without opening the unit under an **asymmetric** authentication. None of that gate is in
the application image: 817.3 (flashable) and 818.3 (locked) have byte-identical diagnostic stacks,
identical peripheral maps, and neither contains flash code. The difference therefore lives **outside
the application dump** — a bootloader reached only by that authenticated programming mode, and/or a
hardware/ID gate. [C] for the image identity; [I] for where the gate lives.

## 7. What routes remain (research only)
With no resident programming path, the only routes that could in principle write this flash are:
1. Upload a transient routine into SRAM via the factory K-line RAM-exec path (A5 then A6 **K / L / K / O**,
 proven for RAM by Heinz, NAM3 #147) and have **it** elevate with `mfcr r1, SS4` (`0x10A1`). Elevate
 is proven on the 818.3 spare. Elevated reads of the MMC2114-family candidate base `0x00D00000`
 faulted (2026-11-26, `e46_m3_mk60_elevated_mmio_findings.md`). A live program or erase is **not**
 demonstrated. [open]
2. A bench **BDM/OnCE** route: the M·CORE OnCE port's lockout-recovery mass-erases the whole array
 (clearing the security word), after which the part is unsecured — destructive, requires a full
 known-good image to restore, and the OnCE lines are not on the vehicle connector (open-unit
 only). [C] that the mechanism exists; [I] that it yields a usable reflash.

SS4 elevate is proven on the 818.3 spare; the elevated SGFMUSTAT read faulted (2026-11-26, see
`e46_m3_mk60_elevated_mmio_findings.md`). A program/erase stub is not shown. A flashable-unit bootloader image or a captured
authenticated flash session would still be independent evidence, since the application images do
not contain a resident programming path.

## 8. JTAG/OnCE connector pinout (MMC2114D reference)
On this M·CORE part the BDM-equivalent debug interface is the **JTAG/OnCE port**. The MMC2114D
Rev.1 (April 2002) manual, Section 22.14.18 / Figure 22-17 "Recommended Connector Interface to
JTAG/OnCE Port" (p. 609), specifies a 14-pin 0.1-inch (center-to-center) header:

| Pin | Signal |
|-----|--------|
| 1 | TDI |
| 2 | GND |
| 3 | TDO |
| 4 | GND |
| 5 | TCLK |
| 6 | GND |
| 7 | KEY (no connect) |
| 8 | GPIO/SI |
| 9 | TARGET_RESET (wired-OR with system reset; must be able to assert/monitor system RESET) |
| 10 | TMS |
| 11 | TARGET VDD |
| 12 | DE (debug enable) |
| 13 | GPIO/SO |
| 14 | TRST |

Each signal has a 10 kΩ pull referenced to TARGET VDD. GPIO/SI and GPIO/SO are **not** required
for OnCE operation; they exist only for the optional high-speed download interface. [C]

This is the generic MMC2114 recommended connector from the datasheet — what the silicon exposes —
not a verified mapping of pads or a harness on any MK60 board.

Live E46 MK60 818.3 (M3) bench work since this section was first drafted strengthens why this
pinout matters: elevated/diag-session probes of the MMC2114-family SGFM/clock windows fault or
no-reply, and the on-chip EFFFxx NVM controller is structurally a data-NVM path (not the
18-bit code-flash programmer). With no resident code-flash path reachable from mfg/diag context,
OnCE/BDM on a spare remains the named hardware lever. Board-level pad identification against this
14-pin reference is still **[open]** — nothing in the K-line work touched TCK/TMS/TDI/TDO/TRST.

### Board-level pad hunt on E46 Temic/ATE MK60 — still **[open]**

Photo review of a spare ATE MK60 818.3 (M3) board (Motorola `SC5500xx` QFP = MCU;
ATE-logo QFP beside it = companion, ignore for debug) points at likely OnCE landing
zones. Closest public relative is the MMC2114, whose OnCE pins sit on the **left**
package edge near Pin 1. Nobody on NAM3 has published a verified pad map, so the
candidates below are **unverified** — continuity to the MCU OnCE pins is still
required before claiming any pad.

**Hunt order (continuity, power off):**

1. **Primary:** orient the board so the Motorola marking is readable and the pin-1
   dimple is top-left. On the **left** pin row, upper third toward Pin 1, look for a
   tight column of 5–8 small vias a few mm out. A vertical row of `472` (4.7 kΩ)
   resistors between those MCU pins and the via column is a strong tell for
   series/pull resistors on debug nets. Buzz consecutive left-edge pins into those
   vias. Nets with ~4.7–10 kΩ pull-ups to 3.3 V are TDI / TMS / TCLK / TRST
   candidates; an open-drain-with-pull-up only is likely DE; a net that also hits
   the reset supervisor is TARGET_RESET.
2. **Secondary:** small vias just **above** the MCU top edge, left side near Pin 1.
3. **Last:** via field to the **right** of the MCU (toward the ST M95040 EEPROM).

**Ignore:** oval "racetrack" pads with silkscreen `1 2 3 4` (solenoid/test, not
OnCE), heavy top-edge valve lands, and crystal pads.

**Pod:** M·CORE OnCE is a JTAG TAP. Suitable pods are NXP/Motorola **MMC14EBDI02**
or Lauterbach TRACE32 M·CORE — not P&E Micro. Once pads are buzzed, the first
read-only goals are IDCODE and the SGFM security/status words (no erase/program).
The catalog sequence for that IDCODE check is the subsection below; it stays on
the top-level TAP and does not enable OnCE.

No K-line / mfg-exec work has driven TCK/TMS/TDI/TDO/TRST, so there is still no
hardware confirmation of which pad is which.

**MCU marking caveat (board photos 2026-11-29):** The 81x.3 family is not one MCU
die. Confirmed markings: non-M 811.3 = `SC550038MFU33`; 813.3 = `SC550037MFU33`.
The 818.3 (M3) MCU part number is **not yet confirmed from a clear photo** — do not
cite an earlier bad OCR. Companion ASIC (`990-9377.1D` family) and power FET
(`F1404S`) match between 813.3 and 818.3. At photo resolution the board layout (two
large QFPs, crystal by the MCU, connector filter strip) looks the same, so this hunt
order applies to both; small DNP pads are not yet resolved.

**DNP / photo targets still needed — still [open]:** To find an unstuffed OnCE or
spare serial footprint, shoot both boards in the same orientation (connector along
the top), then crop:
1. the **connector filter strip**
2. the area around the **MCU crystal / left pin row**

Empty 0603/0805 spots are easy to invent from rotated or debris-lit shots, so those
two crops are the gate before claiming a DNP debug header.

**MMC2114 package pin numbers (reference only) [C]:** From MMC2114/D Rev.1
Table 3-1 (same manual already cited for the 14-pin connector). These are the
public MMC2114 LQFP pin numbers — **not** a verified map of the Temic/ATE
`SC5500xx` package on the MK60 board. Use them only as an orientation hint for
which MCU edge to buzz first; continuity from the MCU ball/pin to the via is still
required.

| Signal | 144-pin LQFP | 100-pin LQFP |
|--------|--------------|--------------|
| TCLK | 130 | 92 |
| TDI | 133 | 93 |
| TDO | 135 | 94 |
| TMS | 138 | 95 |
| TRST | 142 | 98 |
| DE | 143 | 99 |
| RESET (system) | 118 | 83 |

On the 144-pin part the OnCE pins are **interleaved with address lines** (not a
contiguous block). On the 100-pin part they cluster at 92–99 with DE/TRST at the
end. Either way the datasheet places this group on the package edge toward Pin 1 /
the crystal side on typical layouts — matching the left-edge hunt order above.

**Package pin count (board photos 2026-12-07):** On the 813.3 M3 board
(`SC550037MFU33`) and the 820.3 non-M board, the MCU is a 100-pin QFP, with 25
pins on a side. This is a photo count, not a continuity check. It selects the
**100-pin** column of Table 3-1 as the catalog orientation hint (TCLK 92, TDI 93,
TDO 94, TMS 95, TRST 98, DE 99, RESET 83). The 818.3 (M3) MCU was not counted in
those photos, so this count is not claimed for the 818.3.

Which corner is pin 1 is **not confirmed**. A corner dimple was used only as a
working assumption when those catalog numbers were marked on the 820.3 photo.
No separate pin-1 mark was seen on the pads or the silkscreen, so treating the
dimple as pin 1 is an inference. Do not attach a probe from the Table 3-1
numbers, and do not treat the dimple as pin 1, until a power-off continuity
check establishes the numbering. The `SC5500xx` parts are custom masks, not
catalog MMC2114s, so those numbers stay an edge hint only.

**Related ATE mask measurements (R50 Mini MK60, `SC550080`, 2026-12-09/10):**
These readings are from the R50 Mini MK60, not from the E46 MK60 818.3 (M3).
They are recorded because they test whether the MMC2114 100-pin table can be
used as a pin map for an ATE `SC5500xx` mask. The Mini MCU is `SC550080`.
The 813.3 M3 MCU is `SC550037MFU33`. The 818.3 MCU marking is still
unconfirmed from a clear photo. Do not copy Mini dimple-counts onto the
818.3 as if they were measured there. Pin numbers in this subsection are
counted from the corner dimple on the Mini.

- Dimple-count pin 9 was traced to the Vpp diode and read 4.99 V
  (2026-12-09).
- Dimple-count pins 96 and 97 both measured as ground (2026-12-10). On the
  MMC2107 and MMC2114 100-pin catalog, pin 96 is ground and pin 97 is a
  supply.

The only public M·CORE parts in a 100-pin QFP are MMC2107 and
MMC2114/MMC2113/MMC2112. Those four share one 100-pin layout except pins
59, 85 and 88 (MMC2107 Table 4-1; MMC2114/D Rev.1 Table 4-1). Comparing
the two Mini readings against that layout, across every starting pin and
both directions, found no alignment that places both the pin-9 Vpp
reading and the two adjacent grounds. The +50 count that puts catalog
Vpp (pin 59) on dimple-count pin 9 puts catalog pins 46 and 47
(RXD2/TXD1) on dimple-count 96 and 97, not ground. Lining the catalog
adjacent grounds 88 and 89 up with dimple-count 96 and 97 does not keep
Vpp on dimple-count pin 9.

The catalog 100-pin debug numbers (TCLK 92, TDI 93, TDO 94, TMS 95,
TRST 98, DE 99, RESET 83) therefore stay an orientation hint only. They
are not a verified map of the ATE mask, and they are not a verified map
of the 818.3. The public M·CORE QFPs checked here keep the six
JTAG/OnCE signals in one cluster. That is a catalog pattern, not a
measurement on this board.

A continuity check of whether dimple-count pins 36 and 37 on the Mini
reach the crystal has not been reported. Until a power-off continuity
check or a read-only IDCODE/BYPASS scan identifies the debug pins, do
not attach a probe from either the catalog numbers or the +50
hypothesis. No erase, no program, and no write probe.

**First read-only TAP checks (catalog MMC2114 reference) [C]:** This subsection
is MMC2114/D Rev.1 (April 2002) only — Section 22 and Appendix A.4.2, same
manual as the connector and Table 3-1. The board MCU is the Temic/ATE
`SC5500xx` family already noted above (the 818.3 marking is still unconfirmed
from a clear photo). That is a custom mask, separate from a catalog MMC2114.
A live IDCODE value and any enable quirk on this board can differ from the
catalog text. Continuity from the MCU pin to the via is still required before
any TAP attach.

After a top-level TAP reset, IDCODE is the default instruction in the
instruction register (§22.5.2, pp. 568–569). Table 22-1 encodes it as IR `0001`.
The instruction selects the 32-bit IDCODE register as the shift path between
TDI and TDO. The register follows IEEE 1149.1: on the rising edge of TCLK
after capture-DR, the least significant bit is captured as 1, so the first
bit shifted out is 1. (Bypass, IR `1111`, captures 0 in that same position.)

Figure 22-3 (p. 571) names the fields. The manual text does not give one fixed
32-bit hex IDCODE word, so this note does not record one:

| Bits | Field (Fig 22-3 / §22.6) |
|------|--------------------------|
| 31–28 | Version number (part revision number): the lower four bits of the PRN in the chip configuration module |
| 27–22 | Design center: Motorola Microcontroller Division |
| 21–12 | Device number (part identification number). Bits 19–12 match the PIN in the chip configuration module |
| 11–1 | Reduced JEDEC ID for Motorola (JEDEC publication 106-A; IEEE 1149.1 chapter 11) |
| 0 | Distinguishes this register as the JTAG IDCODE register rather than Bypass |

§22.2 (p. 561) describes two TAPs. At power-up only the top-level TAP is
visible: boundary-scan register, IDCODE register, and bypass. The low-level
OnCE TAP (CPU and debugger registers) is enabled in either of two ways:

1. Assert DE (logic 0) for two TCLK cycles while TRST is negated, with the
   top-level TAP in test-logic-reset (§22.2). §22.3.6 (p. 565) says the same
   input held low for at least two TCLK rising edges, with POR/TRST not
   asserted, and notes that using DE to enable OnCE outside reset can also
   be seen as a debug request.
2. Shift `ENABLE_MCU_ONCE` (IR `0011` / `0x3`, Table 22-1) into the top-level
   instruction register and pass through update-IR (§22.2). A.4.2 also says
   to return to run-test/idle after update-IR.

While OnCE is enabled, the top-level TAP connects OnCE TDO to the TDO pin and
stays in run-test/idle until TRST is asserted (§22.5.4, pp. 569–570). §22.2
also says the top-level TAP stays disabled until TRST (logic 0) or a power
cycle. The catalog read-only check is a TAP reset, then the default IDCODE
shift. That check does not assert DE and does not shift `ENABLE_MCU_ONCE`.

Appendix A.4.2 (pp. 651–652): when FLASH security is enabled, OnCE access is
blocked in such a way that JTAG boundary scan stays usable. The same appendix
says the top-level TAP active at boot provides boundary scan and access to
the ID register. A.4.2 names boundary scan as the feature that stays usable
with security enabled; it does not give a separate secured-part IDCODE
result. None of this is a measurement from this board. If security is already
enabled, the documented lockout recovery is a complete on-chip FLASH erase,
including the configuration field, before security clears on the next reset
or power-up.
That erase destroys the array. It stays off the next-step list. (Section 7
already records the same mechanism as destructive.)

**Next hardware steps, in this order:**

1. DNP crops if available: connector filter strip, and the MCU crystal / left
   pin row.
2. Power-off continuity in the hunt order above. The Table 3-1 pins are only
   an edge hint for where to buzz first.
3. Read-only IDCODE only after those pads are buzzed. No erase, no program,
   and no write probe. SGFM security/status words stay a later read, and only
   after OnCE is actually reached.

## Open questions
- [x] SS4 elevate (`0x10A1`) on the 818.3 spare, 2026-11-26. The following elevated halfword
 reads of the MMC2114-family candidate bases faulted. See
 `e46_m3_mk60_elevated_mmio_findings.md`.
- [ ] A live program or erase. Not shown. Next lever named there: OnCE/BDM on a spare (board pads still unverified; see §8).
- [ ] Whether the SGFM protection registers (seeded from the 0x200 field) would allow a RAM routine
 to program the cal pages at all.
- [ ] Whether a program must also write the ECC window at `0x00100000+`, or ECC is automatic.
- [ ] The external programming path (bootloader / authenticated mode); not present in any image here.

## Method
The `lrw` peripheral scan, the KWP service-table parse, and the 0x27 / 0x31 handler reads were done
on the raw 817.3, 818.3 and 820.3 dumps and a headless Ghidra recovery of these public images,
cross-referenced with the [*MMC2114 Advance Information Manual* (MMC2114/D Rev. 1, April 2002)](../docs/references/MMC2114D_Rev1_Apr2002.pdf),
Freescale AN2286, and the SGFM register model. The `0x00D00000` base, supervisor-only rule, and
command-buffer sequence are from that manual (Table 10-2, §10.8.3.2), in this repo at `docs/references/MMC2114D_Rev1_Apr2002.pdf`; user-mode probe faults are
the matching bench pattern. The "no bootloader
/ no flash code" result is the one already recorded in the image notes, re-confirmed here and tied
to the SGFM technology. No BIN was written and nothing was written to a car.
