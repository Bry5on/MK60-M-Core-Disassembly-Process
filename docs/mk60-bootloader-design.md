# E46 / R50 MK60 Flasher & Recovery Bootloader Design

> **Status:** Phase 1 & Phase 2 Complete (Proven on Bench `862.3`) — Ready for Phase 3 (Persistent Recovery Bootloader)  
> **Scope:** Flashable Motorola M-CORE M210 MK60 modules (`CMFRCTL.EPEE == 1`, e.g., 256 KB / 4 KB SRAM `862.3` and 512 KB / 6 KB SRAM `817.3` / `813.3`). Mask-ROM units (`1L93E` / `EPEE == 0`, e.g., `820.3` / `870.3`) are read-only and explicitly rejected by hardware gate checks.

---

## 1. Design Goals & Non-Goals

### Goals
1. **Safe, brick-resistant full and partial flashing** of MK60 NOR flash (both 256 KB and 512 KB flashable variants) from a single uniform 4 KB SRAM codebase.
2. **Mid-flash power-loss recoverability:** Losing KL15/KL30 while erasing or programming application blocks (including Blocks 1–3 where OEM startup and the OEM K-line mfg handler live) must never brick the module.
3. **Dual-interface support (Gauge.S + `$20` K+DCAN cable):**
   - **Boot entry knock is exclusively over K-line** (unambiguous, works on any cable, immune to car PT-CAN chatter).
   - **Bulk transfer automatically upgrades to 500 kbps CAN** when Gauge.S (or any CAN adapter) answers a post-entry probe, and cleanly stays on K-line (with baud step-up) when using a plain K+DCAN cable.
4. **Zero impact on normal driving:** When no knock occurs on ignition-on, the module boots into the stock/tuned application with pristine peripheral state and zero MISR / DTC faults.
5. **100% reversible uninstall:** A single command restores stock Block 0, wipes the bootloader block cleanly back to `0xFF` (main + parity), and leaves the module bit-for-bit factory stock.

### Non-Goals
- Flashing mask-ROM `1L93E` (`EPEE == 0`) modules.
- Altering Motorola shadow rows (every CMFR bank's 256 B shadow row is preserved bit-for-bit via MCU- and host-enforced backup/restore whenever that bank's Block 0 is erased).
- Touching the **last** 32 KB flash block (preserving factory trailers such as `"PROT"` on `862.3` or `"PMNL"` on other modules).

---

## 2. Proven Hardware Ground Truth & Remaining Probes

### Directly Proven on Silicon (`862.3`, `817.3`, `813.3`, `870.3`) & Disassembly (All 8 M-CORE Dumps)
| Fact | Verified Detail |
|---|---|
| **No intra-bank Read-While-Write** | Active erase/program loops must run from SRAM with `IE=0, FE=0` and `VBR` relocated to SRAM. |
| **32 KB erase block geometry** | 8 blocks × 32 KB per 256 KB CMFR module (`CMFRMCR.PROTECT[7:0]` / `CMFRCTL.BLOCKS[7:0]`). |
| **Dual independent flash arrays** | Main array (`0x00EFFA00` / `0x00EFFA20`) and parity array (`0x00EFFB00` / `0x00100000+`) are independent CMFR arrays. Programming main flash does **not** automatically program parity. |
| **Even parity polarity & parity-first order** | `*(u16*)(0x00100000 + addr) == popcount16(*(u16*)addr) & 1`. Parity bus must be read/written 16-bit (`ld.h` / `st.h`). Erased flash (`0xFFFF`, popcount 16) has physically erased parity `0x0001`. **Program parity FIRST, main SECOND** so post-verify main reads simultaneously live-test hardware parity without tripping the Safety ASIC. |
| **CMFR 64-byte page buffer & 32 KB erase (Phase 1B)** | Proven live on `862.3` Block 6 (`0x030000` / `0x130000`): BOTH `0x00EFFB00` parity and `0x00EFFA00` main have full **64-byte Program Page Buffers** (`32 × u16` / `16 × u32`). One continuous stepped pulse train (Steps 0–3 `~270 µs`, Steps 4–8 `~55 µs`, zero `SES=0` drops in Step 8) reaches full hardware Program Margin Read (`last_margin_or == 0x00000000`) in **`28.46 ms` (`346` pulses, `4` ASIC kicks)** for parity and **`33.10 ms` (`439` pulses, `4` ASIC kicks)** for main. Verified 32/32 parity + 16/16 main bit-exact, cleanly erased (`status=0`, `~1.6 s` main+parity), and full 256 KB CAN dump matched stock SHA-256 (`99eb28bc...`). |
| **GPT tick rate & Safety ASIC QSPI watchdog (Phase 1A/1B)** | GPT prescaler `0x00FF802F = 0x6F` (÷112) → `250.0 kHz` = **`4.0 µs/tick`**. Exact factory `7.000 ms` cadence = `0x06D6` (`1750` ticks on `817.3`) / `0x06D7` (`862.3`); empirically verified at `0x06D0` (`6.976 ms`) during 64 B page writes and `0x07D0` (`8.000 ms`) during `98.3 ms` erase pulses. Dual-LFSR polynomial and QSPI init (`PORTB 0xEFFF21=0x07`, `DDRB 0xEFFF25=0x87`, `PORTQS 0xFFFA15=0x02`, `PQSPAR 0xFFFA16=0x03`, `DDRQS 0xFFFA17=0x06`, `SPCR0 0xFFFA18=0x8004` = `3.5 MHz`) are **100% instruction-identical across all 8 M-CORE dumps**. Arming seeds `0x05` (`state.bit4=0`) → `0x81` → LFSR every `7.000 ms`. CS0+CS2 CAN enable: `0x4E14`/`0x4ED4` (dual-CAN `817.3`/`813.3`) vs `0x4E00`/`0x4EC0` (single-CAN `862.3`). Because `28–33 ms` full-retention page programming exceeds `7.0 ms`, `PROG_BUF` **must** feed the Safety ASIC in-SRAM inside the pulse loop. |
| **Cold-boot init (`SYPCR`, FMPLL, `SCI1`, TouCAN) (Phase 1A)** | **100% instruction-identical across all 8 M-CORE dumps**: `SYPCR @ 0x00EFFF02 = 0x10` (write-once, `SWE=0`, transparent to `orig_vec[0]`); FMPLL `28.000 MHz` via `SYNCR @ 0x00EFFF18` / `SYNSR @ 0x00EFFF1A` (non-FM shortcut `0x2040`, read/write); `SCI1 @ 0x00FFFA00` requires **zero pin mux** (`SCC1R1=0`, `SCC1R0=0x005B` for `9615.4 Bd`, dummy `SC1SR`/`SC1DR` read, `SCC1R1=0x000C`; restore to `SCC1R1=0, SCC1R0=0x0004` after `SC1SR.TC==1`); TouCAN 500 kbps uses `CANCTRL1=0x12, PRESDIV=0x03, CANCTRL2=0x24` (`14 Tq @ 7 MHz`, TouCAN A `0x00FFFC80` on E46 `817.3`/`813.3`, TouCAN B `0x007FFC80` on R50 `862.3`). |
| **SRAM hardware parity** | Reading uninitialized power-on SRAM trips the hardware parity monitor and latches the Safety ASIC (cutting off CAN). Stock `862.3` only zeros `0x400000..0x400C00` (3 KB), so SBL Stage 1 and cold-boot relocator must explicitly zero the full 4 KB `0x400000..0x401000`. |
| **Dual-range MISR checksum** | 32-bit left-shift MISR (`poly = 0x00400007`, `seed = 0`): Range 1 covers `[0x000, 0x2F8)` with check word at **`0x002F8`** (inside Block 0); Range 2 covers `[0x300, image_end)` with check word at end of image (`0x40318` on `817.3`, `0x1DD1C` on `862.3`). |
| **`"LOCK"` / `0x00204..0x0022F`** | `"LOCK"` at `0x00200` is an unreferenced ATE header convention; `0x00204..0x0022F` (44 bytes of `0xFF`) is unused and sits inside Range 1 (`[0x000, 0x2F8)`). |
| **Shadow row (`SIE = 0x08`) & Last-block trailers** | Per `MMC2107.pdf` (p. 184, §9.8.4.3, §9.8.5.3) & `MPC555UM.pdf` (§19.2.2.4, §19.6.3), each 256 KB CMFR bank's 256 B shadow row physically resides in that bank's **Block 0** (`Block 0 = 0x000000` on `0x00EFFA00`; `Block 8 = 0x040000` on `0x00EFFA20` for 512 KB parts) and **is erased together with Block 0 even when `SIE = 0`**. On `862.3` (`work/862_shadow_rows.log`), `0x00..0xBF` is `0xFF` and `0xC0..0xFF` holds Motorola factory bytes (`0x01`/`0x02`, parity `0x0001`). Reprogramming uses `SIE = 1` + page buffer 0. Last-block trailers confirmed: `862.3` & `813.3` (`0x07FFFE="OT"`) have `"PROT"`; `817.3` has `"PMNL"`. |
| **On-car K-line & PT-CAN transport (`817.3`)** | On live E46 M3 OBD pin 7, `109,375 baud` (`sel='6'`) verified rock-solid across full 512 KB dump (`1,849 B/s`, `~4m 35s`, `0` retries). On live PT-CAN, moving CAN IDs out of `0x700..0x7EF` (MSS54HP CSL 0401 `K_CANMESS`/`K_CANSEGM` telemetry + OBD-II) to **`0x680..0x69F` + `0x6C1`** completed full 512 KB dump in `49.89 s` (`10.3 KB/s`, `0` retries, zero solenoid clicking, zero Sport LED flashing). |

### Remaining Open Probes (Deferred Until Phase 3 / Pre-512 KB Rollout)
1. **Cold-boot Safety ASIC knock-window tolerance (`862.3`, Phase 3):** Stock firmware sends its first QSPI table at `~2–3 ms` and first LFSR kick at `~10 ms`. Verify on bench `862.3` whether the Safety ASIC resets during a silent 150–200 ms cold-boot knock window; if so, seeding `0x05 → 0x81 → LFSR` during the wait is 100% safe because `orig_vec[0]` unconditionally re-seeds `0x05 → 0x81` on handoff.
2. **Atomic Block 0 shadow-row save/erase/restore (`862.3`, Phase 3):** Confirm live on bench `862.3` that `ERASE_BLOCK(0)` snapshots `0x00..0xFF` (main + parity), completes `SIE=1` erase verify (or detects hardware preservation), restores `0xC0..0xFF` verbatim via `SIE=1` page buffer 0, and verifies bit-for-bit identical against `work/862_shadow_rows.log`.
3. **512 KB upper-half parity controller & shadow row (read-only on `817.3` / `813.3`, pre-512 KB rollout):** Confirm whether `0x00EFFB20` exists for `0x00140000..0x0017FFFF` (or whether `0x00EFFB00` drives the full 512 KB parity array) and archive `817.3`'s `SIE=1` shadow row.

---

## 3. Two-Layer Architecture

The system splits cleanly into two cooperating pieces sharing one command protocol and one 4 KB SRAM engine:

```
┌──────────────────────────────────────────────────────────────────────┐
│ LAYER 1: Transient SRAM SBL (Stage 1 + Stage 2)                      │
│  - Entry: OEM K-line mfg mode (auto-descending baud + CAN/K-line)    │
│  - Used on any stock flashable MK60 (no prior flash mod needed)      │
│  - Installs Layer 2 (Recovery Bootloader), or performs standalone    │
│    reads/erases/uninstalls                                           │
└───────────────────────────────┬──────────────────────────────────────┘
                                │ flashes & self-tests
                                ▼
┌──────────────────────────────────────────────────────────────────────┐
│ LAYER 2: Persistent Flash Recovery Bootloader                        │
│  - Lives in the SECOND-TO-LAST 32 KB block (flash_size - 0x10000)    │
│  - Hooked via Block 0 vec[0] + updated 0x002F8 MISR                  │
│  - Self-contained cold-boot init (zero dependency on app blocks)     │
│  - Entry: 150-200 ms K-line two-way knock at 9600 baud (indefinite   │
│    wait if app is erased/invalid after mid-flash power loss)         │
│  - Relocates itself to SRAM, runs CAN_PROBE -> 500 kbps CAN or       │
│    K-line (with baud step-up) for fast, recoverable reflashes        │
└──────────────────────────────────────────────────────────────────────┘
```

### Lifecycle Mode (Default + Reversible)
- **Default (Installed Mode):** Installing the Recovery Bootloader leaves it permanently in the second-to-last 32 KB block. Future reflashes need no OEM ignition-timing knock (works reliably on-car even with a K+DCAN cable) and are recoverable from power loss during application block writes.
- **Uninstall to 100% Stock:** A dedicated uninstall workflow restores stock Block 0 (`orig_vec[0]`, `0x00204..0x0022F = 0xFF`, original `0x002F8` MISR) and erases the second-to-last block (main + parity), leaving the module bit-for-bit identical to factory stock.

---

## 4. Flash Placement, `0xFF` Invariant, & Block 0 Hook

### 4.1 Home Block: The Second-to-Last 32 KB Block (`flash_size - 0x10000`)

The bootloader **never** hardcodes a block number; it always targets the **second-to-last 32 KB block** (`sbl_base = flash_size - 0x10000`):

| Module Variant | Flash Size | Populated App (observed) | **Second-to-Last Block (Bootloader Home)** | Last Block (Untouched) |
|---|---|---|---|---|
| 256 KB (`862.3`) | `0x040000` (8 blocks) | `0x00000..0x1DD23` (Blocks 0–3) | **`0x030000..0x037FFF`** (Block 6, `EFFA00` bit 6 + `EFFB00` bit 6) | `0x038000..0x03FFFF` (`"PROT"` tail) |
| 512 KB (`817.3` / `813.3`) | `0x080000` (16 blocks) | `0x00000..0x4031F` (Blocks 0–8) | **`0x070000..0x077FFF`** (Block 14, `EFFA20` bit 6 + parity bit 6) | `0x078000..0x07FFFF` (factory tail) |

> **Mandatory `0xFF` Invariant (Host + MCU-Enforced):** Before installing the Recovery Bootloader, **both** the host pre-flight check **and** the MCU SRAM routine (`CHECK_FF`) must independently verify that all `32,768` bytes of the second-to-last block are `0xFF` and all `16,384` paired parity halfwords are `0x0001`. On the MCU, passing `CHECK_FF(second_to_last) == 0xFFFFFFFF` sets an internal `stl_ff_verified` latch bit in the State Struct (`0x00400F03` bit 1); `PROG_BUF` refuses any write to the second-to-last block unless **both** `UNLOCK_SELF_TOKEN` **and** `stl_ff_verified == 1` are set (guaranteeing the RAM routine itself refuses installation on any firmware whose second-to-last block is non-empty, even if a host skips pre-flight checks).

Similarly, whenever flashing an application `.bin` onto a module with the Recovery Bootloader installed, the host pre-flight check must verify that the target binary's second-to-last 32 KB block is 100% `0xFF` so an application image can never collide with or overwrite the bootloader.

### 4.2 Block 0 Hook & Metadata (`0x00000000`, `0x00000204`, `0x000002F8`)

Because the MK60 splits its boot-time MISR check into two independent ranges (`[0x000, 0x2F8)` checked at `0x002F8`, and `[0x300, end)` checked at image end), hooking `vec[0]` is **100% contained inside Block 0** — no other application block needs to be modified.

| Block 0 Offset | Size | Stock Contents | Hooked Contents |
|---|---:|---|---|
| `0x00000000` | 4 B | `orig_vec[0]` (e.g., `0x00014F90` / `0x00008990`) | `sbl_base` (`flash_size - 0x10000`, e.g., `0x00070000` / `0x00030000`) |
| `0x00000200` | 4 B | `"LOCK"` (`0x4C4F434B`) | Unchanged (`"LOCK"`) |
| `0x00000204` | 32 B | `0xFF × 32` (unused gap before `0x00230` TOC) | **SBL Metadata Struct** (see below) |
| `0x000002F8` | 4 B | `MISR([0x000, 0x2F8))` | Recomputed `MISR([0x000, 0x2F8))` |

**SBL Metadata Struct at `0x00000204` (32 bytes, big-endian):**
```c
struct sbl_meta_t {
    uint32_t magic;          // 0x4D4B3630 ("MK60")
    uint16_t version;        // e.g. 0x0100
    uint16_t flags;          // reserved (0x0000)
    uint32_t orig_vec0;      // original stock reset vector (chain-boot & uninstall)
    uint32_t orig_misr_02f8; // original stock 0x002F8 MISR (for exact uninstall)
    uint32_t sbl_base;       // flash_size - 0x10000
    uint32_t flash_size;     // 0x00040000 or 0x00080000
    uint32_t reserved;       // 0xFFFFFFFF
    uint32_t meta_crc32;     // IEEE CRC32 over preceding 28 bytes
};
```
Storing both `orig_vec0` and `orig_misr_02f8` inside Block 0 metadata means:
- The bootloader knows where to chain-boot on normal ignition-on without hardcoding per-firmware addresses.
- The uninstaller can restore 100% bit-exact stock Block 0 even if the user runs uninstall on a different machine without their original backup file.

---

## 5. Cold-Boot Flow, K-Line Knock, & Power-Loss Recovery

### 5.1 Boot State Machine

```mermaid
flowchart TD
    RST["CPU Reset (vec[0] -> sbl_base)"] --> CHECK["Read Block 0 metadata + validate app\n(orig_vec0 in range & *(u32*)orig_vec0 != 0xFFFFFFFF)"]
    CHECK --> INIT_SCI["Minimal SCI1 init: 9600 8N1\n(TouCAN untouched)"]
    INIT_SCI --> APP_OK{"App valid?"}
    APP_OK -- "Yes (normal boot)" --> WIN["150-200 ms K-line\ntwo-way knock window"]
    APP_OK -- "No (erased / mid-flash\npower loss)" --> WAIT["Indefinite K-line\ntwo-way knock wait\n(exact same protocol!)"]
    WIN -- "Timeout / bad confirm" --> RESTORE["Restore SCI1 to reset defaults\n(hardware state pristine)"]
    RESTORE --> JUMP_APP["Jump to orig_vec0\n(normal MK60 app)"]
    WIN -- "Valid 2-way handshake" --> RELOC["Copy SBL engine to SRAM\nVBR=0x400000, SP=0x401000\nInit PLL 28 MHz + Safety ASIC QSPI"]
    WAIT -- "Valid 2-way handshake" --> RELOC
    RELOC --> PROBE["Auto CAN_PROBE:\nSend 0x6C1 test frame(s),\nwait ~50 ms for 0x6C0 ACK"]
    PROBE -- "CAN ACK received\n(Gauge.S)" --> CAN_LOOP["SRAM SBL Command Loop\n(500 kbps CAN transport)"]
    PROBE -- "No CAN ACK\n(K+DCAN / K-line only)" --> KLINE_LOOP["Disable TouCAN\nSRAM SBL Command Loop\n(K-line + optional baud step-up)"]
```

### 5.2 Key Behavioral Nuances
1. **Self-contained cold-boot init:** The Recovery Bootloader carries its own copy of PLL (`28 MHz`), `SCI1`, QSPI Safety ASIC keep-alive, and TouCAN (500 kbps) initialization. It never calls into application blocks `0x00000..0x2FFFF` / `0x6FFFF`.
2. **Pristine normal boot:** When the app is valid and no valid knock completes within `150–200 ms`, the bootloader resets `SCI1` back to power-on defaults without ever touching TouCAN or other peripherals, then jumps to `orig_vec[0]`. From the application's perspective, boot looks identical to power-on reset (merely shifted by ~180 ms).
3. **Unified power-loss recovery:** If KL15/KL30 drops mid-flash (leaving application blocks partially erased, so `*(u32*)orig_vec[0] == 0xFFFFFFFF` or app-valid sentinel fails), the module boots straight back into the Recovery Bootloader and waits indefinitely in the **exact same K-line knock listener**. The host does not need any special recovery protocol — running the normal flash command reconnects immediately.
   - *(Note: If power drops on the host PC while the MK60 stays powered and in SBL mode, the MK60 stays in its SRAM SBL command loop with Safety ASIC fed until the host reconnects or KL15 is cycled; if the MK60 itself loses power, the normal cold-boot flow above applies.)*

### 5.3 Sophisticated Two-Way K-Line Knock (9600 8N1)

Because E46 OBD pin 7 is shared across multiple ECUs (DME, EWS, IKE, LCM, IHKA, MK60), a simple magic byte sequence could risk accidental entry during a 150–200 ms boot window. To eliminate false triggers:

1. **Exclusive to K-line at 9600 8N1:** 9600 baud is already proven universal on every E46 K-line (standard BMW-FAST / KWP2000 rate) and is 2× faster than 4800 baud (~9.4 ms per 9-byte frame, fitting ~16–20 knock frames inside a 150–200 ms window).
2. **Three-step challenge-response handshake:**
   - **Step 1 (`KNOCK_REQ`, Host -> MK60, 9 bytes):**  
     `[0xAA, 0x55, 'M', 'K', '6', '0', 'B', 'L', crc8]`  
     *(Framing bytes `0xAA 0x55` + ASCII tag + CRC-8 are structurally incompatible with ISO-9141 / DS2 / BMW-FAST headers.)*
   - **Step 2 (`KNOCK_CHALLENGE`, MK60 -> Host, 6 bytes):**  
     `['B', 'L', 'O', 'K', nonce, crc8]`  
     *(Where `nonce` is a nonzero byte derived from the free-running timer / counter so replay of stale bus traffic cannot pass.)*
   - **Step 3 (`KNOCK_CONFIRM`, Host -> MK60, 4 bytes, 50 ms deadline):**  
     `['G', 'O', nonce ^ 0xA5, crc8]`
   - **On failure or 50 ms timeout:** MK60 immediately aborts the knock, restores `SCI1`, and boots `orig_vec[0]` (if app valid) or returns to idle wait (if app invalid).
   - **On success:** MK60 replies `['R', 'D', 'Y', ver_hi, ver_lo, crc8]`, relocates into SRAM, and proceeds to `CAN_PROBE`.

---

## 6. Uniform 4 KB SRAM Memory Map

Every MK60 variant (both 4 KB SRAM `862.3` and 6 KB SRAM `817.3`/`813.3`) uses the exact same `0x00400000..0x00400FFF` map once the SBL owns the CPU:

```text
0x00400000..0x0040003F  (  64 B)  Minimal SRAM VBR (1 KB aligned; vec[0..15] synchronous exceptions; FE=0/IE=0 so vec[32..63] never fire)
0x00400040..0x0040023F  ( 512 B)  Bulk Data Staging Buffer (8 x 64 B CMFR pages; also Stage 1 reloc & atomic 512 B shadow snapshot slot)
0x00400240..0x00400EFF  (3264 B)  Layer 1 Resident SBL Engine (3,176 B assembled: CAN + K-line + CRC32 + ASIC + CMFR + stl_ff_verified + READ_SHADOW; refuses Block 0/8)
0x00400F00..0x00400F7F  ( 128 B)  SBL State Struct + payload scratch (r6 = 0x00400F00)
0x00400F80..0x00400FFF  ( 128 B)  Supervisor Stack (SP initialized to 0x00401000)
```

*(Note: **Layer 1** (Transient SRAM SBL, `3,176 / 3,264 B`) runs 100% in 4 KB SRAM and permanently refuses Block 0 / Block 8 so it can never erase a shadow row; its job is solely `READ_SHADOW` backup + `CHECK_FF` + flashing/verifying Layer 2 into the empty second-to-last block and handing off via `REBOOT(mode=1)`. **Layer 2** (Persistent Recovery Bootloader) executes its command loop, K-line/CAN stacks, `PROG_MULTI`, and Block 0/8 guards directly from its **32 KB flash block**, copying only a tiny **~1.2 KB SRAM HV/SIE kernel** (`kick_asic_due`, `erase_array`, `prog_page64`, shadow save/restore, `s2_fault_handler`) into SRAM while `SES=1` or `SIE=1` — leaving >2 KB of free SRAM even on 4 KB `862.3`! The revised Layer 1 4 KB SRAM layout (`0x00400040` / `0x00400240`) is bench-verified live on `862.3` via `sbl-ping`, `READ_SHADOW(0)`, and `sbl-block-test` before touching Block 0.)*

### Stage 1 Takeover Loader (Transient OEM Mfg Entry Only)
When entering from OEM mfg mode (before the Recovery Bootloader is installed, or for standalone bench ops), pre-takeover upper-SRAM code room on 4 KB `862.3` is 672 bytes (`0x00400C00..0x00400E9F`). Therefore transient entry uses two stages plus a 128-byte read-only LFSR scanner:
1. **`LFSR_SCAN_STUB_ASM` (`128 B`):** Scans flash in fast 16 KB slices (`< 1 ms` per call) for the unique 8-byte Safety ASIC dual-LFSR opcode signature (`1271 1661 1276 1275`, verified unique across all 8 M-CORE dumps) and decodes `lrw r2` to auto-discover `(tok_addr, state_addr)` with zero hardcoded firmware tables.
2. **Stage 1 (`570 B`, relocated body `502 B <= 508 B`):** Staged via `stage_routine_auto` (CAN loader in ~275 ms on Gauge.S, or K-line on K+DCAN). Captures live Safety ASIC `(tok, state)`, self-relocates via 16-bit halfword copy down to `0x00400040`, zeros all 4 KB SRAM (preventing SRAM parity trips), sets `VBR = 0x00400000` and `SP = 0x00401000`, starts Safety ASIC QSPI keep-alive (`0x06D0` = `6.976 ms`), streams Layer 1 Stage 2 directly into `0x00400240` in 256 B `sum16`-verified K-line chunks (~325 ms at 109,375 baud), verifies full-image `sum16`, and jumps straight to `0x00400240`.
3. **Stage 2 (`3,176 B <= 3,264 B`):** Layer 1 transient SRAM SBL engine (used to back up shadow rows, install/self-test Layer 2, and wipe Layer 2 cleanly back to `0xFF` on uninstall).

*(Fault Catcher in SRAM `VBR`: `vec[0..15]` records `fault_pc = EPC`, `fault_psr = EPSR`, resets `SP`, and `rte`s cleanly back to the command loop while keeping Safety ASIC keep-alive running — already proven live during Phase 2 bring-up!)*

---

## 7. Wire Protocol & Command Set

Both CAN and K-line carry the **exact same command set and status codes**; only the link framing differs.

### 7.1 Command Set

| Opcode | Command | Request Payload | Response Payload | Notes |
|---:|---|---|---|---|
| `0x01` | `PING` | *(none)* | `ver(2), cir(2), flash_kb(2), sram_kb(2), epee(1), transport(1), asic_kicks(4), fault_pc(4)` | Confirms liveness & advancing Safety ASIC watchdog counter. |
| `0x02` | `SET_BAUD` | `div_idx(1)` | `status(1)` | K-line only. Switches `SCI1` to `19200/38400/57600/109375`; reverts to `9600` if host echo-confirm fails within 100 ms. |
| `0x03` | `CAN_PROBE` | `timeout_ms(2)` | `status(1)` (over CAN if switched, else K-line) | Enables TouCAN 500 kbps, sends `0x6C1` probe, switches active transport on `0x6C0` ACK; disables TouCAN on timeout. |
| `0x04` | `CRC_BLOCK` | `block_idx(1)` | `crc32(4), parity_err_cnt(4)` | On-MCU IEEE CRC32 + even-parity scan of 32 KB block. Enables **block-diff flashing** and instant verification. |
| `0x05` | `CHECK_FF` | `block_idx(1)` | `first_non_ff_off(4)` (`0xFFFFFFFF` = 100% clean) | Checks all 32,768 main bytes == `0xFF` **and** all 16,384 parity halfwords == `0x0001`. When `block_idx == second_to_last` and result == `0xFFFFFFFF`, latches `stl_ff_verified = 1` in State Struct (mandatory MCU-side gate for bootloader install). |
| `0x06` | `ERASE_BLOCK` | `block_idx(1), flags(1), unlock(4)` | `pulses_main(2), pulses_par(2), shadow_status(1)` | Erases 32 KB main + paired 32 KB parity block (ASIC fed every 7 ms). Guards Block 0 (`flags & 1`), last block (always refused), and second-to-last block (`unlock == UNLOCK_SELF_TOKEN`). **Enforced Shadow Preservation on bank-local Block 0 (`(block_idx & 7) == 0`, i.e., Block 0 or Block 8):** refuses with `ERR_SHADOW_NOT_BACKED_UP` unless `READ_SHADOW(bank_idx)` ran in this session; atomically snapshots 256 B main + 256 B parity shadow into the 512 B SRAM staging buffer (`SIE=1`), erases + verifies both normal block (`SIE=0`) and shadow row (`SIE=1`), immediately reprograms every non-`0xFF`/non-`0x0001` shadow page back verbatim via `SIE=1` page buffer 0 (or reports `PRESERVED_BY_HW` if hardware left it intact), and verifies bit-for-bit before clearing `SIE=0` and returning! |
| `0x07` | `LOAD_BUF` | `offset(2), len(2), data...` | `buf_crc32(4)` | Streams up to `512 B` (`8 × 64 B` CMFR pages) into `0x00400080..0x0040027F` (`41 ms` over CAN, `55 ms` over 109.4k K-line). |
| `0x08` | `PROG_BUF` | `flash_addr(4), len(2), exp_crc32(4), unlock(4)` | `pulses(4)` | Checks SRAM buffer CRC32 == `exp_crc32`, programs **parity array FIRST** (`popcount16(w) & 1`, 64 B page buffer) then **main array SECOND** (64 B page buffer) via continuous stepped pulse train to `last_margin_or == 0x00000000` (with in-loop `0x06D0` Safety ASIC kicks), then read-verifies every word (simultaneously live-testing hardware parity). |
| `0x09` | `READ_MEM` | `addr(4), len(2)` (`len <= 256`) | `data...` | Small bounded reads (metadata, Block 0 header, diagnostics). |
| `0x0A` | `REBOOT` | `mode(1)` | `status(1)` (ACK before reset) | `mode=0`: clean reset / jump to `vec[0]`; `mode=1`: jump directly to `sbl_base` (used by Stage 2 to launch pre-hook self-test!). |
| `0x0B` | `PROG_MULTI` *(fast path)* | `bank_idx(1), block_mask(1), page_off(2), exp_crc32(4), unlock(4)` | `pulses(4)` | Parallel multi-block `BLOCKS[7:0]` 64 B page programming across `popcount(block_mask)` blocks in the same 256 KB CMFR bank (reading consecutive 64 B slices from `0x00400080`, up to 7 blocks in one train). **Permanently refuses bit 0 (`block_mask & 0x01`, protecting Block 0 and Block 8)**, last block, and second-to-last block (unless `unlock` + `stl_ff_verified`). Host **tries `PROG_MULTI` first** when flashing ≥2 blocks in a bank, and **automatically falls back to single-block `PROG_BUF`** if any parallel train fails margin read or exceeds its pulse cap (safe without re-erase since CMFR only clears `1 → 0`). |
| `0x0C` | `READ_SHADOW` | `bank_idx(1), which(1), off(2), len(2)` (`len <= 128`) | `data...` | Reads main (`which=0`, 256 B) or parity (`which=1`, 128 × u16 = 256 B) shadow row of CMFR bank `bank_idx` under `SIE=1` (`FE/IE` masked, `EHV=0`), clears `SIE=0`, and latches `shadow_read_mask |= (1 << bank_idx)` once full main+parity read completes (required gate before `ERASE_BLOCK` on Block 0 or Block 8). |
| `0x0D` | `PROG_SHADOW` *(recovery)* | `bank_idx(1), exp_crc32(4), unlock(4)` | `pulses(4)` | Power-loss recovery command: requires `unlock == UNLOCK_SHADOW_TOKEN`, verifies 512 B SRAM staging buffer (`256 B main + 256 B parity`) CRC32 == `exp_crc32`, programs non-`0xFF`/non-`0x0001` shadow pages via `SIE=1` page buffer 0 (parity first, then main), verifies bit-for-bit, clears `SIE=0`. |

### 7.2 Transport Framing
- **500 kbps CAN (Gauge.S, dead-quiet `0x680..0x6CF` block — above E46/R50 PT-CAN `≤ 0x61F` and completely clear of `0x6F1`, MSS54/CSL `0x700..0x77F` telemetry, and OBD-II `0x7DF..0x7EF`):**
  - `0x6C0` (Host -> MK60 command frames, 1–8 B)
  - `0x6C1` (MK60 -> Host response/ACK frames, 1–8 B)
  - `0x680..0x69F` (Bulk `LOAD_BUF` data bursts: 8 B frames paced in 4-frame groups to stay inside Gauge.S's 5-frame ESP32 TWAI TX queue; fills the `512 B` staging buffer in `~41 ms`, IEEE CRC32 verified at end of burst with per-burst retry)
- **K-Line (K+DCAN cable or CAN fallback, half-duplex echo-aware):**
  - Frame: `[0x5A, cmd, len_lo, len_hi, payload..., crc16_hi, crc16_lo]`
  - Bulk `LOAD_BUF` chunked into 256-byte frames with per-chunk ACK/retry.
  - Host automatically runs `SET_BAUD` descending from `57600 -> 38400 -> 19200 -> 9600` (and `109375` on Gauge.S) using echo-verify before streaming bulk data.

---

## 8. End-to-End Workflows

### 8.1 Installing the Recovery Bootloader (Install-First + Mandatory Pre-Hook Self-Test)

Block 0 is **never touched** until the Recovery Bootloader is already sitting in flash, has been executed live from flash, and has passed all end-to-end functional self-tests:

1. **Mandatory Full Backup:** Host dumps full flash (including Block 0 and `SIE=1` shadow row) to disk and verifies SHA-256 before any write/erase.
2. **Enter Transient SRAM SBL:** Enter OEM mfg mode -> load Stage 1 -> load Stage 2 SRAM SBL.
3. **Dual `0xFF` Verification:** Host confirms its backup's second-to-last 32 KB block is 100% `0xFF`, **and** MCU `CHECK_FF(second_to_last)` confirms both main and parity arrays are 100% erased. Abort immediately if non-empty.
4. **Flash Recovery Bootloader:** `LOAD_BUF` + `PROG_BUF` writes the Recovery Bootloader binary + even parity into the second-to-last block (`flash_size - 0x10000`).
5. **Verify Flash Image:** `CRC_BLOCK(second_to_last)` confirms exact IEEE CRC32 match and `parity_err_cnt == 0`.
6. **Pre-Hook Live Self-Test (Block 0 is STILL 100% untouched stock!):**
   - Host sends `REBOOT(mode=1)` — Stage 2 cleanly hands off to `sbl_base` (`flash_size - 0x10000`) so the newly flashed bootloader executes directly from flash, relocates itself into SRAM, installs its own SRAM `VBR`, starts its own Safety ASIC QSPI keep-alive, and runs the real K-line handshake.
   - Host executes the mandatory 4-part self-test suite:
     1. **`PING` × 2 (spaced 200 ms apart):** Verify version, `fault_pc == 0`, and **`asic_kicks` strictly advancing** (~28 ticks in 200 ms).
     2. **`CAN_PROBE`:** Verify CAN upgrade succeeds on Gauge.S (or clean K-line retention on K+DCAN).
     3. **`CRC_BLOCK(0)`:** Verify on-MCU flash read + CRC32 matches host's saved stock Block 0 byte-for-byte.
     4. **`LOAD_BUF` (2 KB test pattern):** Verify bulk RX + SRAM buffer CRC32 roundtrip over the active transport.
   - **If ANY check fails:** Abort! Block 0 was never modified; optionally erase the second-to-last block back to `0xFF`. Module remains 100% untouched stock.
7. **Hook Block 0 (driven by the verified running bootloader, with enforced shadow preservation):**
   - Host runs `READ_SHADOW(bank=0)` (256 B main + 256 B parity), flushes `shadow_bank0.bin` + SHA-256 to disk (this also arms the MCU `shadow_read_mask` gate for Bank 0).
   - Host constructs patched Block 0 in memory (`vec[0] = sbl_base`, 32 B metadata at `0x00204` holding `orig_vec[0]` & `orig_misr_02f8`, recomputed `0x002F8` MISR).
   - `ERASE_BLOCK(0)` atomically snapshots Bank 0's 512 B shadow row in SRAM, erases Block 0 + shadow, restores Bank 0's shadow row verbatim (`SIE=1`), and verifies it bit-for-bit before returning. Host cross-checks `READ_SHADOW(bank=0)` matches `shadow_bank0.bin` SHA-256.
   - `LOAD_BUF` + `PROG_BUF` writes patched Block 0 (main + parity) -> `CRC_BLOCK(0)` verifies exact patched CRC32 and `parity_err_cnt == 0`.
   - *(Atomic risk window: only the ~2–3 seconds while Block 0 is erased and rewritten — the theoretical minimum on CMFR hardware, and never repeated on subsequent app updates unless Block 0 itself changes.)*
8. **Post-Install Verification:** `REBOOT(mode=0)` -> verify normal app boots with zero DTCs/MISR faults, then cycle ignition with K-line knock to confirm cold-boot entry into the installed Recovery Bootloader.

### 8.2 Normal Reflash (Once Installed)
1. **Host Pre-Flight Checks:**
   - Exact file size matches target (`256 KB` or `512 KB`).
   - Target image has valid reset vector, valid mfg signature, valid Range-1 & Range-2 MISR checksums.
   - **Target image's second-to-last 32 KB block is 100% `0xFF`** (refuses to clobber the bootloader).
2. **Auto-Preserve Hook:** Host patches the target image's Block 0 in memory with `vec[0] = sbl_base`, updated metadata at `0x00204` (recording the new app's `orig_vec[0]` & `orig_misr_02f8`), and recomputed `0x002F8` MISR.
3. **Connect:** Cold-boot K-line knock (9600 8N1) -> auto `CAN_PROBE` upgrade (or K-line baud step-up).
4. **Block-Diff Flash:**
   - Query `CRC_BLOCK(i)` across `0..N-3` (skipping second-to-last bootloader block and last factory-trailer block).
   - Skip any block whose CRC32 matches and `parity_err_cnt == 0`.
   - **Before erasing Block 0 or Block 8 (`(b & 7) == 0`):** Host runs `READ_SHADOW(bank_idx)` and saves `shadow_bank{0,1}.bin` + SHA-256 to disk (arming `shadow_read_mask`); `ERASE_BLOCK` atomically saves, erases, restores, and verifies that bank's shadow row in-MCU; host cross-checks `READ_SHADOW(bank_idx)` after erase.
   - Erase + program changed blocks **`1..N-3` first** (using `PROG_MULTI` with automatic fallback to `PROG_BUF` for non-zero-index blocks, and single-block shadow-preserving `ERASE_BLOCK` for Block 8 if changed on 512 KB), then **Block 0 last** (only if Block 0 actually changed!).
   - Verify `CRC_BLOCK(i)` for every written block -> `REBOOT(mode=0)`.
5. **Power-Loss Recovery:** If power drops at any point during Blocks `1..N-3`, Block 0 still points to the untouched Recovery Bootloader; powering back on enters the indefinite K-line knock wait automatically. On reconnect, if power dropped mid-Block-8 erase before the MCU restored Bank 1's shadow row, the host detects the blank Bank 1 shadow via `READ_SHADOW(1)` and restores `shadow_bank1.bin` via `PROG_SHADOW(1, UNLOCK_SHADOW_TOKEN)` before finishing the flash.

### 8.3 Uninstall Back to 100% Stock
1. Enter Recovery Bootloader via K-line knock (or transient SRAM SBL).
2. Read `0x00000204` metadata via `READ_MEM` (cross-checked against local backup if provided) to recover exact `orig_vec[0]` and `orig_misr_02f8`.
3. Reconstruct stock Block 0 (`vec[0] = orig_vec[0]`, `0x00204..0x0022F = 0xFF`, `0x002F8 = orig_misr_02f8`), erase & program Block 0 (main + parity), verify `CRC_BLOCK(0)` matches stock CRC32.
4. Erase the second-to-last block (main + parity) using `UNLOCK_SELF_TOKEN`, verify `CHECK_FF` returns `0xFFFFFFFF` (100% erased).
5. `REBOOT(mode=0)` -> module boots directly into stock `orig_vec[0]` with zero trace of the bootloader.

---

## 9. Empirically Measured Performance Budget

*(Based on Phase 1B single-shot 64-byte full-retention measurements on bench `862.3`: `28.46 ms` parity + `33.10 ms` main = `61.56 ms` per 64-byte page to `last_margin_or == 0x00000000`, and `8 × 98.3 ms` per array erase.)*

| Operation | Per 32 KB Block | Full 8-Block App (`817.3`, 256 KB populated) | Single-Block Patch (e.g. Cal / Code Edit) |
|---|---:|---:|---:|
| `CRC_BLOCK` diff scan | ~15 ms | ~0.12 s | ~0.12 s |
| `ERASE_BLOCK` (main + parity) | ~1.6 s | ~12.8 s | ~1.6 s |
| Transfer over 500 kbps CAN | ~0.3 s | ~2.4 s | ~0.3 s |
| Transfer over K-line (`109.4k` / `57.6k`) | ~3.5–6.5 s | ~28–52 s | ~3.5–6.5 s |
| `PROG_BUF` (512 × 64 B pages, parity + main, full `V_margin`) | ~31.5 s | ~4.2 min | ~31.5 s |
| **Total (Gauge.S / CAN, sequential 1-block)** | **~33.5 s** | **~4.5 min** | **~33.5 s** |
| **Total (K+DCAN / K-line `109.4k`–`57.6k`)** | **~37–40 s** | **~4.9–5.3 min** | **~37–40 s** |

*(Note: Normal tuning updates modify 1–2 blocks, so block-diff flashing finishes in ~34–70 s with full automotive retention margin on every bit. **Phase 2B Parallel Multi-Block Proof on `862.3`:** Simultaneous `BLOCKS=0x70` (Blocks 4, 5, 6 = 3 × 64 B = 192 B) programmed in **`36.26 ms` parity** (`347` pulses) + **`46.16 ms` main** (`530` pulses) = **`82.42 ms` total (`27.47 ms/page`, ~2.24× speedup)** with 48/48 bit-exact distinct words, zero page-buffer aliasing, and zero parity faults; simultaneous `BLOCKS=0x70` **erase** also cleared all 3 blocks (96 KB main + 96 KB parity) in a single 8-step ramp (**~1.57 s total**, **3.0× speedup**), verified by full 256 KB stock SHA-256 readback. Host will attempt `PROG_MULTI` first across up to 6–7 blocks per 256 KB bank—skipping all-`0xFF` pages—and automatically fall back to per-block `PROG_BUF` if a wide parallel pass hits its pulse cap.)*

---

## 10. Non-Negotiable Safety Invariants

| # | Invariant | Enforced By |
|---:|---|---|
| 1 | **Enforced Shadow-Row Preservation on Block 0 of Every CMFR Bank (`Block 0` & `Block 8`):** Normal `PROG_BUF`/`PROG_MULTI` hardcodes `SIE=0` and `PROG_MULTI` refuses `block_mask & 0x01`. `ERASE_BLOCK` on `(b & 7) == 0` refuses unless `READ_SHADOW(bank)` ran first (`shadow_read_mask`), and atomically snapshots → erases (+ `SIE=1` verify) → reprograms verbatim → verifies bit-for-bit before returning; host also saves `shadow_bank{0,1}.bin` to disk for power-loss `PROG_SHADOW` recovery. | Host + MCU SBL (`READ_SHADOW`, `ERASE_BLOCK`, `PROG_SHADOW`) |
| 2 | `CMFRCTL.EPEE == 1` verified before any HV operation (blocks mask-ROM `1L93E` units). | Host + MCU SBL |
| 3 | Second-to-last block must be 100% `0xFF` (main + parity `0x0001`) before bootloader install, and 100% `0xFF` in any flashed app `.bin`. MCU `PROG_BUF` enforces an internal `stl_ff_verified` latch bit (set only by a clean `CHECK_FF(second_to_last) == 0xFFFFFFFF`) before allowing any write to the second-to-last block. | Host + MCU `CHECK_FF` + `PROG_BUF` |
| 4 | Last 32 KB block (`flash_size - 0x8000`) is permanently write/erase-protected (preserves `"PROT"` / `"PMNL"`). | Host + MCU SBL |
| 5 | `ERASE_BLOCK` & `PROG_BUF` refuse writes to the second-to-last block unless explicit `UNLOCK_SELF_TOKEN` is passed (install/uninstall only). | MCU SBL |
| 6 | Mandatory pre-hook live self-test (`PING × 2`, `CAN_PROBE`, `CRC_BLOCK(0)`, `LOAD_BUF`) must pass **before** Block 0 is ever erased/hooked. | Host installer |
| 7 | Mandatory full-flash + shadow-row backup verified on disk (SHA-256) before the first erase on a unit. | Host CLI / GUI |
| 8 | Safety ASIC QSPI keep-alive fired every `~7.0 ms` (`0x06D0`–`0x06D6` TCNT ticks at `4.0 µs/tick`) throughout every `~98.3 ms` erase pulse, every `~28–33 ms` 64 B `PROG_BUF` pulse train, and idle SBL waits. | MCU SBL |
| 9 | All 4 KB SRAM zeroed/initialized before reading (prevents SRAM parity latch-up). | Stage 1 + Cold-Boot Relocator |
| 10 | Every `PROG_BUF` verifies SRAM buffer CRC32 before enabling `EHV`, and every written block is verified via `CRC_BLOCK` + parity error count == 0. | Host + MCU SBL |

---

## 11. Phased Implementation Plan

### Phase 1 — Hardware Verification & Offline Disassembly (**COMPLETE on Bench `862.3` & On-Car `817.3`**)
1. ✅ **Phase 1A (Offline Disassembly):** Full cold-boot init (`SYPCR`, FMPLL `28 MHz`, `SCI1`, TouCAN 500 kbps, and QSPI Dual-LFSR Safety ASIC at `4.0 µs/tick` = `0x06D6` / `7.000 ms`) confirmed 100% instruction-identical across all 8 M-CORE dumps.
2. ✅ **Phase 1B (CMFR 64-byte Page Buffer on Bench `862.3`):** Single-shot continuous stepped programming to `last_margin_or == 0x00000000` proven on both `0x00EFFB00` parity (`28.46 ms`, `346` pulses) and `0x00EFFA00` main (`33.10 ms`, `439` pulses) with in-loop Safety ASIC QSPI kicks, 32/32 parity + 16/16 main bit-exact verification, clean Block 6 erase, and bit-exact 256 KB stock SHA-256 restoration.
3. ✅ **On-Car `817.3` Hardening:** Verified `109,375 baud` K-line dump (`1,849 B/s`, `0` retries) and `0x680..0x69F` + `0x6C1` CAN dump (`49.89 s`, `0` retries, zero solenoid clicking, zero Sport LED flashing). *(Read-only `0x00EFFB20` & `817.3` shadow-row probes remain queued before 512 KB rollout.)*

### Phase 2 — Transient SRAM SBL (Stage 1 + Stage 2) (**COMPLETE & PROVEN on Bench `862.3`**)
1. ✅ Built `LFSR_SCAN_STUB_ASM` (`136 B`) + `STAGE1_ASM` (`574 B`) + `STAGE2_ASM` (`3,010 B`) + host SBL client in `bench/core/src/sbl.rs` and CLI commands (`sbl-ping`, `sbl-block-test`) in `bench/host/src/main.rs` (`47/47` unit tests pass).
2. ✅ Verified read-only diagnostics (`sbl-ping`) over both K-line and 500 kbps CAN (`CAN_PROBE`, `PING × 2` advancing `+31` ASIC kicks in `210 ms`, `CRC_BLOCK(0) = 0x410E2249`, `CHECK_FF(6) = 0xFFFFFFFF`, `READ_MEM(0x200, 16) = "LOCK"`, `512 B` `LOAD_BUF` CRC32 match in `41 ms` CAN / `55 ms` K-line, `fault_pc == 0`).
3. ✅ Stress-tested full 32 KB write + CRC/parity verify + erase (`sbl-block-test`) on bench `862.3` empty Block 6 over **both** transports:
   - **500 kbps CAN:** programmed 32 KB in **`30.18 s`** (avg `270` par / `384` main pulses/page), `CRC_BLOCK(6) = 0x5D4BD69C` with **`parity_err = 0`**, `ERASE_BLOCK(6)` in **`1.58 s`** (`8` main / `8` par pulses), `CHECK_FF(6) = 0xFFFFFFFF`, `4,601` uninterrupted ASIC kicks, `fault_pc = 0`.
   - **Pure K-line (`109,375 baud`):** programmed 32 KB in **`31.46 s`**, `CRC_BLOCK(6) = 0x5D4BD69C` with **`parity_err = 0`**, `ERASE_BLOCK(6)` in **`1.59 s`**, `CHECK_FF(6) = 0xFFFFFFFF`, `4,784` uninterrupted ASIC kicks, `fault_pc = 0`.
4. ✅ Post-Phase-2 full 256 KB CAN dump (`19.60 s`, `0` retries) matched stock `862.3` SHA-256 (`99eb28bc...`) bit-for-bit.
5. ✅ **Phase 2B (3-Block Parallel `BLOCKS=0x70` Program & Erase Proof on Bench `862.3`):**
   - Programmed 3 distinct 64 B pages simultaneously across empty Blocks 4, 5, and 6 (`0x020000`, `0x028000`, `0x030000`): **`36.26 ms` parity** (`347` pulses, `last_margin_or=0`) + **`46.16 ms` main** (`530` pulses, `last_margin_or=0`) = **`27.47 ms/page` (~2.24× faster)**. Readback verified **48/48 distinct words exact**, zero page-buffer aliasing, zero parity faults.
   - Simultaneous 3-block **parallel erase** (`BLOCKS=0x70`, single erase interlock write) erased all 96 KB main + 96 KB parity in a single 8-step ramp (`status=0` on both arrays, ~1.57 s total HV time = **3.0× faster**). Full 256 KB CAN dump (`18.96 s`, `0` retries) matched stock `862.3` SHA-256 (`99eb28bc615fddb740e452bd8d19193a345605e85db1af719b81e90d5186dc4e`) bit-for-bit.

### Phase 3 — Persistent Flash Recovery Bootloader, Self-Test, & Power-Loss Drill
1. **Bench-Verify Revised 4 KB SRAM Layout & New SBL Primitives First (Non-Destructive / Empty Block 6 Only):**
   - Update `STAGE1_ASM` + `STAGE2_ASM` to the `0x00400080` `LOAD_BUF` / `0x00400280` Stage 2 (`3,200 B`) map; add `stl_ff_verified`, `shadow_read_mask`, `READ_SHADOW`, `PROG_SHADOW`, atomic shadow-preserving `ERASE_BLOCK` for `(b & 7) == 0`, and `PROG_MULTI` (with automatic sequential fallback).
   - Explicitly test on bench `862.3` (`sbl-ping`, `READ_SHADOW(0)` verified byte-for-byte against `work/862_shadow_rows.log`, `sbl-block-test` over CAN & K-line, and `PROG_MULTI` across empty Blocks 4–6) **before ever touching Block 0**.
2. **Build Cold-Boot Recovery Bootloader Image:** Add cold-boot init (`SYPCR`, FMPLL `28 MHz`, `SCI1` 9600 8N1, Safety ASIC cold-start), 150–200 ms two-way K-line knock, pristine normal-boot handoff, indefinite invalid-app recovery wait, and Block 0 patcher + MISR `0x002F8` recomputer (verified by offline unit tests against stock `862.3` & `817.3`).
3. **Run 3.1 (Non-Destructive Pre-Hook Self-Test):** Flash Recovery Bootloader into empty Block 6 (`0x030000`, Block 0 still 100% untouched stock) and execute `REBOOT(mode=1)` live self-test (`PING × 2`, `CAN_PROBE`, `CRC_BLOCK(0)`, `LOAD_BUF`) directly from flash.
4. **Run 3.2 (Block 0 Hook + Live Atomic Shadow-Row Proof):** Save full backup + `shadow_bank0.bin` via `READ_SHADOW(0)`, run `ERASE_BLOCK(0)` (testing atomic in-MCU shadow save/erase/restore live on `862.3`!), confirm `READ_SHADOW(0)` matches `work/862_shadow_rows.log` bit-for-bit, program patched Block 0, verify `CRC_BLOCK(0)` + `parity_err == 0`.
5. **Run 3.3 (Cold-Boot Normal & Knock Tests):** Verify ignition-on boots stock `862.3` cleanly with zero faults, and cold-boot K-line knock enters the installed Recovery Bootloader cleanly (testing both CAN and K-line paths).
6. **Run 3.4 (Live Power-Loss Recovery Drill on `862.3`):** Pull power (relay off) mid-flash during Block 2 (`0x010000`), restore power, verify Recovery Bootloader catches invalid app automatically, reflash to completion (exercising `PROG_MULTI`), and verify clean boot.
7. **Run 3.5 (Uninstall-to-Stock Verification on `862.3`):** Run `sbl-uninstall` (including atomic Block 0 shadow preservation!), take full 256 KB CAN dump + `READ_SHADOW(0)`, confirm bit-exact SHA-256 match (`99eb28bc615fddb740e452bd8d19193a345605e85db1af719b81e90d5186dc4e`) AND intact `0xC0..0xFF` shadow row.
8. **Pre-512 KB Rollout (`817.3` / `813.3`):** Run read-only `0x00EFFB20` + Bank 0 & Bank 1 `READ_SHADOW` probes on a 512 KB module before rolling out to `817.3`.
