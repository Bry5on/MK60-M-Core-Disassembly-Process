# E46 MK60 818.3 (M3) — vector table, ISR to peripheral map, wheel-speed capture, ASIC over QSPI, EF8000/EF8100 config bits

Hand-written note (2026-11-28). Companion to `e46_m3_mk60_818_3_function_names.md` (the names are in
`e46_m3_mk60_818_3_names.csv`), `mmio_map.md`, `e46_m3_mk60_elevated_mmio_findings.md`,
`e46_mk60_clock_touscan_nvm.md` and `e46_m3_mk60_efffxx_elevated_idle_probe.md`. Everything here is from
the **E46 MK60 818.3 (M3)** image (`818.3.bin`, 262144 bytes, md5 `7febd4b26eab79154411efc96c035b11`,
`MCORE:BE:32`, base `0x0`) except the one bench paragraph in §6, which says so. This describes what the
image contains; it is not a procedure for writing a module or a car, and no firmware image is included.

Confidence: **[C]** read in the image/listing, **[I]** inferred, **[open]** not established.

## 1. Vector table (VBR = 0)

The 128-entry table sits at `0x0`–`0x1FF` as big-endian handler addresses. Vector 0 (`0x14E60`) is the
reset entry and vector 5 (`0x14D70`) is the privilege-violation handler that accepts `mfcr r1,ss4`
(`e46_m3_mk60_elevated_mmio_findings.md`); no write to VBR was found in the listing, and the table is consistent with
VBR = 0. [I]

Distinct targets, counted from the raw image:

| Vectors | Target | Name in the catalog | Notes |
|---|---|---|---|
| 0 | `0x14E60` | `reset_handler` | see §2 |
| 1 / 2 / 4 | `0x14D4C` / `0x14D58` / `0x14D64` | `exc_vec1_fatal_halt` / `exc_vec2_fatal_halt` / `exc_vec4_fatal_halt` | `mfcr EPC`, call `fault_log_stub`, set PSR bit 4, spin. Identical bodies. [C] |
| 3 | `0x14DFC` | `exc_vec3_recoverable` | saves r1–r15, logs, advances EPC by one halfword, returns. [I] |
| 5 | `0x14D70` | `vec_misaligned_access` (name unchanged) | the `0x10A1` gate |
| 6–12, 16–19 | `0x14D9C`, `0x14DA8`, `0x14DB4`, `0x14DC0`, `0x14DCC`, `0x14DD8`, `0x14DE4`; `0x14E14`, `0x14E20`, `0x14E2C`, `0x14E40` | not named | one short stub per vector; roles open |
| 13–15, 20–31, and 64–127 | `0x14DF0` | `exc_default_fatal_halt` | 79 of 128 entries point here |
| 32–39, 41–43, 45–48, 50–51, 53–55, 61–63 | `0x174BC` | `irq_spurious_default` | 23 entries; acknowledges and returns |
| 40 | `0x15B10` | `isr_can_vec40` | §5 |
| 44 | `0x17904` | `isr_wheel_ref_capture_vec44` | §3 |
| 49 | `0x174FC` | `isr_timer_b_chan_vec49` | §3 |
| 52 | `0x1728C` | `isr_timer_a_tick_vec52` | §3 |
| 56 / 57 / 58 / 59 | `0x17D92` / `0x17D36` / `0x17D64` / `0x17D08` | `isr_wheel_cap_ch3_vec56` / `ch1_vec57` / `ch2_vec58` / `ch0_vec59` | wheel-speed capture, §3 |
| 60 | `0x17BDC` | `isr_sched_8phase_vec60` | §3 |

The interrupt-vector targets in `32`–`63` all have bit 0 set (handler address OR 1); the exception
vectors do not. The reason for the odd target is **[open]**; the catalog names use the even address.
`fault_log_stub` (`0x154A0`) starts with `jmp r15`, so the logging call in the fatal handlers returns
immediately in this build. [C] Which interrupt-controller source feeds which vector, and where that
controller is enabled, was not pinned from the image. [open]

## 2. Reset handler

`reset_handler` (`0x14E60`) is the body the reset vector points at. Its pointer words at `0x14EE0`,
`0x14EE8`, `0x14EEC`, `0x15000`, `0x15004`, `0x15008`, `0x1500C` resolve to `0x00EFFF00`, `0x00EFFF02`,
`0x00EFFB00`, `0x00EFFF06`, `0x00EFFF18`, `0x00EFFF1A` and `0x00EFFF40`, and `0x15070` / `0x15074` to the
RAM clear bounds `0x00400000` / `0x00401800`. [C]

It zeroes the GPRs, sets the stack, clears `SS0`..`SS4`, runs the EFFFxx configuration and handshake
sequence already described in `e46_m3_mk60_efffxx_elevated_idle_probe.md` (fixed in-image config words, no
caller input, no target address) and then zeroes RAM `0x400000`..`0x401800`. That sequence runs in place
from flash once per boot: a boot-time controller configuration step. No code-flash programming path was
found in this image, and nothing here changes that finding. The sibling names `efff_driver_blob_invoke`
(`0x167A2`, computed call into the supervisor MMIO blob `0x3C674`) and the pointer-word labels are in the
CSV. [C] for the addresses and values, **[open]** for what the EFFFxx registers do beyond that.

The catalog keeps `0x0` as `reset` (that is the vector word), and `0x14E60` as `reset_handler`.

## 3. Timers, wheel-speed capture, scheduler

Two timer / input-capture modules with the **same register layout** are addressed by the image at
`0x00FF8000` (A) and `0x007F8000` (B). The image references each base by its own address (pool words
`0xFF8000` at `0x16DC0` / `0x3C910`, `0x7F8000` at `0x16DB8` / `0x3C914`) and the capture ISRs below use
both, so they are two modules rather than one window seen twice. Layout used by the code: input-capture
`+0x10` / `+0x14` / `+0x18`, compare `+0x20` / `+0x24` / `+0x28` / `+0x2A` / `+0x2E`, status `+0x32`,
flag-clear / acknowledge `+0x34`. [C]

| Vector | ISR | Module / bits | What it does |
|---|---|---|---|
| 59 | `0x17D08` | B, status `0x7F8032` bit 7, capture `0x7F8014`, ack `0x7F8034` | wheel channel 0; debounce counter `0x400663` (threshold `0x28`), period to `0x400654`/+2 |
| 57 | `0x17D36` | B, status bit 6, capture `0x7F8018` | wheel channel 1; counter `0x400666`, period to `0x400660`/+2 |
| 58 | `0x17D64` | A, status `0xFF8032` bit 7, capture `0xFF8014`, ack `0xFF8034` | wheel channel 2; counter `0x400664`, period to `0x400658`/+2 |
| 56 | `0x17D92` | A, status bit 6, capture `0xFF8018` | wheel channel 3; counter `0x400665`, period to `0x40065C`/+2 |

Each of the four: below the debounce threshold it only clears its status bit and acknowledges; above it
reads the 32-bit capture register and stores the period in the per-wheel RAM slot. Two modules times two
capture channels gives the four wheel-speed inputs. The channel numbers in the ISR names are an order
label, not a wheel position; mapping to FL/FR/RL/RR is **[open]**. [C] for the flow.

- Vector 52, `isr_timer_a_tick_vec52` (`0x1728C`): acknowledges by writing `0xFFF0` to `0xFF8034`, reads
  the phase byte `0x4006D2`, bounds-checks it (`<= 0xB`) and dispatches through the 12-entry table at
  `0x172B8` (targets `0x172E8` ... `0x17332`; four slots share `0x1747C`). [C]
- Vector 60, `isr_sched_8phase_vec60` (`0x17BDC`): increments the phase byte `0x400652`, wraps at 7 and
  dispatches through the 8-entry table at `0x17C0C` (targets `0x17C2C` ... `0x17CAC`). No MMIO flag is
  cleared at entry. [C]
- Vector 49, `isr_timer_b_chan_vec49` (`0x174FC`): writes `0xFFFE` to `0x7F8034`, reads `0x7F8032`,
  clears bit 1, processes channel data at `0x40070C` and calls `asic_qspi_xfer_c`. [C]
- Vector 44, `isr_wheel_ref_capture_vec44` (`0x17904`): samples the QSPI pin-status register through
  `qspi_pin_status_read` and reads capture `0xFF8010`, updating `0x4006C6` / `0x4006D1`. A reference /
  edge sampler; its role beyond that is **[open]**. [I]

## 4. ASIC over QSPI

The valve / pump driver ASIC is reached over the on-chip QSPI, not by direct GPIO (consistent with the
no-on-chip-ADC reading in `mmio_map.md`). Register addresses from the pool words in the image:

| Register | Address | Use |
|---|---|---|
| status | `0xFFFA0A` | bit 3 ready (`qspi_tx_byte` polls it together with `0xFFFA0C` bit 8) |
| pin / port | `0xFFFA0C` | packed by `qspi_pin_status_read` (bits 0, 1, 3, 2 to result bits 0–3) |
| data | `0xFFFA0E` | byte tx / rx, merged with a mode shadow in RAM `0x40102C` |
| start / control | `0xFFFA1A` (bit 15 start), `0xFFFA1C` | |
| queue pointer / SPIF | `0xFFFA1F` | bit 7 done |
| RX RAM / TX RAM / CMD RAM | `0xFFFB00` / `0xFFFB20` / `0xFFFB40` | response words / command-data words / command byte |
| chip select | `0xEFFF21` bit 0 | asserted around the transfer |

`asic_qspi_xfer` (`0x3C11C`) resets `0xFFFA1F` / `0xFFFA1C`, writes the command byte to `0xFFFB40` and the
16-bit data to `0xFFFB20`, asserts the chip select, sets `0xFFFA1A` bit 15, polls `0xFFFA1F` bit 7, clears
start and reads the response from `0xFFFB00`. [C] Four siblings (`0x3C1B4`, `0x3C21C`, `0x3C284`,
`0x3C31C`) start with the same `st.b 0 -> 0xFFFA1F`, `st.h 0 -> 0xFFFA1C` pair and run their own frames;
their individual commands are **[open]** (names are `asic_qspi_xfer_b` ... `_e`, [I]). The generic
`qspi_xfer` (`0x3C3F4`) in `e46_mk60_clock_touscan_nvm.md` uses the same registers. Primitives:
`qspi_tx_byte` `0x3BF90`, `qspi_rx_byte` `0x3BFC8`, `qspi_pin_status_read` `0x3BFE0`. [C]

**QSPI / CAN boundary.** `0xFFFB40` is QSPI command RAM; its only pool-word references are in the
`asic_qspi_xfer` family (`0x3C194`, `0x3C304`). The QSPI window therefore ends at `0xFFFB40`. The TouCAN
register block starts at `0xFFFC80` and its message buffers are at `0xFFFD00`..`0xFFFDFF`. No pool
constant in the image points into `0xFFFB44`..`0xFFFC7F`, and no CAN code references `0xFFFB40`. [C] This
supersedes any reading of `0xFFFB40`..`0xFFFEFC` as one CAN message-buffer array.

## 5. TouCAN interrupt

`isr_can_vec40` (`0x15B10`) is the interrupt service for the vehicle-bus TouCAN at `0xFFFC80`
(`e46_mk60_clock_touscan_nvm.md`, §1). Its pool words are `0xFFFCA2` (IMASK, `+0x22`), `0xFFFCA4`
(IFLAG, `+0x24`), `0xFFFC8E` (the `+0x0E` word) and `0xEFFF06`; it clears serviced flag bits by
read-AND-writeback and updates RAM `0x401138`. [C] for the registers it touches; the IFLAG role comes
from the standard TouCAN offset next to the IMASK / ESTAT offsets already documented, so that one label
is [I]. Names are `TOUCAN_VEH_BASE`, `TOUCAN_IMASK`, `TOUCAN_IFLAG`.

## 6. EF8000 / EF8004 / EF8100 configuration bits

Whole-image scan for `0x00EF81xx` pool constants finds exactly one: `0x00EF8100` at `0x3C5B4`. The
adjacent twins are `0x00EF8000` at `0x3BF80` and `0x00EF8004` at `0x3BF24`. [C]

- `ef8100_cfg_bits_rmw` (`0x3C50C`): privileged word read-modify-write at `0xEF8100` only (argument bit 0
  to bit 15, bit 1 to bit 12), then `0xFFFF38` bit 3 from argument bit 2. Its only caller is
  `efff_driver_blob_invoke` at `0x167BC` with `r2 = 1`, which clears those bits during board init.
- `ef8000_cfg_bits_rmw` (`0x3BF28`): the same bit-15 / bit-12 word RMW at `0xEF8000`.
- `ef8004_cfg_bit0_rmw` (`0x3BF10`): a word RMW of bit 0 at `0xEF8004`.

No code references `0xEF8104`..`0xEF8122`, so the cells below are live but never named by the firmware.
Labels: `EF8100_CFG`, `ptr_EF8100_cfg`, `ptr_FFFF38`, `ptr_EF8000_cfg`, `ptr_EF8004_cfg`,
`call_ef8100_cfg_bits_rmw`.

Bench reading on an 818.3 spare, same elevated A6 method as `e46_m3_mk60_elevated_mmio_findings.md`
(`0x10A1`, then a read-only load): a halfword sweep found a live block `0xEF8104`..`0xEF8122`
(fault below `0xEF8104` and from `0xEF8124` up). Every cell read `0x0000` except `0xEF8120 = 0xFFFF`.
`0xEF811C` read `0x0000`, i.e. not the `0xC0` idle value the family manual gives for SGFMUSTAT, so this
block is not identified as a flash status register. Reads at `0xEF8000`, `0xEF8004` and `0xEF8100`
faulted at halfword width and at word width (the `0xEF8000`..`0xEF80FE` word sweep mapped nothing). The
firmware therefore targets those bases, but the elevated read stub could not see them. [C] for the reads;
what the bits control is **[open]**. This block is not the `0xEF8200`..`0xEF8503` watchdog / clock-enable /
CRC area; do not probe `0xEF8304`..`0xEF830A` (hang, KL30 cycle to recover).

## Open

- Roles of vectors 6–12 and 16–19, and why interrupt targets carry bit 0.
- Which source feeds each of vectors 40, 44, 49, 52, 56–60 in the interrupt controller, and where it is enabled.
- Wheel position of each capture channel; commands of the four sibling `asic_qspi_xfer_*` frames.
- What `0xEF8000` / `0xEF8004` / `0xEF8100` bits control, and the EFFFxx registers beyond the boot-time sequence.

## Method

Vector table, jump tables (`0x172B8`, `0x17C0C`), the `0x154A0` stub and every pool-word address above
were read directly from the raw 818.3 image. Handler bodies were read in a Ghidra recovery of the same
image (`MCORE:BE:32:default`) built with the process in this repo. No BIN was written and nothing was
written to a car.
