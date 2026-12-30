# E46 / R50 MK60 Flasher & Recovery Bootloader Design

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
5. **100% reversible uninstall:** A single command removes the Block 0 boot hook (restoring bit-exact unhooked Block 0 if hooked) and wipes the bootloader block cleanly back to `0xFF` (main + parity), while leaving the currently flashed application firmware (stock or custom) untouched.

### Non-Goals
- Flashing mask-ROM `1L93E` (`EPEE == 0`) modules.
- Altering Motorola shadow rows (every CMFR bank's 256 B shadow row is preserved bit-for-bit via MCU- and host-enforced backup/restore whenever that bank's Block 0 is erased).
- Touching the **last** 32 KB flash block (preserving factory trailers such as `"PROT"` on `862.3` or `"PMNL"` on other modules).

---

## 2. Hardware Ground Truth

| Fact | Detail |
|---|---|
| **No intra-bank Read-While-Write** | Active erase/program loops must run from SRAM with `IE=0, FE=0` and `VBR` relocated to SRAM. |
| **32 KB erase block geometry** | 8 blocks × 32 KB per 256 KB CMFR module (`CMFRMCR.PROTECT[7:0]` / `CMFRCTL.BLOCKS[7:0]`). |
| **Dual independent flash arrays** | Main array (`0x00EFFA00` Bank 0 / `0x00EFFA20` Bank 1) and parity array (`0x00EFFB00` Bank 0 / `0x00EFFB20` Bank 1, `0x00100000+`) are independent 256 KB CMFR arrays (all four verified `EPEE == 1` with 1-to-1 `DIS=0x02` ownership on 512 KB `817.3`). Programming main flash does **not** automatically program parity. |
| **Even parity polarity & parity-first order** | `*(u16*)(0x00100000 + addr) == popcount16(*(u16*)addr) & 1`. Parity bus must be read/written 16-bit (`ld.h` / `st.h`). Erased flash (`0xFFFF`, popcount 16) has physically erased parity `0x0001`. **Program parity FIRST, main SECOND** so post-verify main reads simultaneously live-test hardware parity without tripping the Safety ASIC. |
| **CMFR 64-byte page buffer & 32 KB erase** | Both `0x00EFFB00` parity and `0x00EFFA00` main have full **64-byte Program Page Buffers** (`32 × u16` / `16 × u32`). One continuous stepped pulse train (Steps 0–3 `~270 µs`, Steps 4–8 `~55 µs`, zero `SES=0` drops in Step 8) reaches full hardware Program Margin Read (`last_margin_or == 0x00000000`) in `~28–33 ms` per 64 B page; block erase uses `8 × 98.3 ms` per array. |
| **GPT tick rate & Safety ASIC QSPI watchdog** | GPT prescaler `0x00FF802F = 0x6F` (÷112 at 28 MHz) → `250.0 kHz` = **`4.0 µs/tick`**. Factory `7.000 ms` cadence = `0x06D6` / `0x06D7` ticks. Dual-LFSR polynomial and QSPI init (`PORTB 0xEFFF21=0x07`, `DDRB 0xEFFF25=0x87`, `PORTQS 0xFFFA15=0x02`, `PQSPAR 0xFFFA16=0x03`, `DDRQS 0xFFFA17=0x06`, `SPCR0 0xFFFA18=0x8004` = `3.5 MHz`) are **100% instruction-identical across all 8 M-CORE dumps**. Arming seeds `0x05` (`state.bit4=0`) → `0x81` → LFSR every `7.000 ms`. CS0+CS2 CAN enable: `0x4E14`/`0x4ED4` (dual-CAN `817.3`/`813.3`) vs `0x4E00`/`0x4EC0` (single-CAN `862.3`). Because `28–33 ms` full-retention page programming exceeds `7.0 ms`, `PROG_BUF` feeds the Safety ASIC in-SRAM inside the pulse loop. |
| **Cold-boot init (`SYPCR`, FMPLL, `SCI1`, TouCAN)** | **100% instruction-identical across all 8 M-CORE dumps**: `SYPCR @ 0x00EFFF02 = 0x10` (write-once, `SWE=0`, transparent to `orig_vec[0]`); FMPLL `28.000 MHz` via `SYNCR @ 0x00EFFF18` / `SYNSR @ 0x00EFFF1A` (`0x2100` POR `14.000 MHz` → `0x2040` `28.000 MHz`, read/write); `SCI1 @ 0x00FFFA00` requires **zero pin mux** (`QSMCR=0` to clear `STOP`, `SCC1R1=0`, `SCC1R0=46` at 14 MHz or `0x005B` at 28 MHz for `~9600 Bd`, dummy `SC1SR`/`SC1DR` read, `SCC1R1=0x000C`; restore to `SCC1R1=0, SCC1R0=0x0004, QSMCR=0x0080` after `SC1SR.TC==1`); TouCAN 500 kbps uses `CANCTRL1=0x12, PRESDIV=0x03, CANCTRL2=0x24` (`14 Tq @ 7 MHz`, TouCAN A `0x00FFFC80` on E46 `817.3`/`813.3`, TouCAN B `0x007FFC80` on R50 `862.3`). |
| **SRAM hardware parity** | Reading uninitialized power-on SRAM trips the hardware parity monitor and latches the Safety ASIC (cutting off CAN). Stock `862.3` only zeros `0x400000..0x400C00` (3 KB), so Stage 1 and Layer 2 cold-boot entry explicitly zero the full 4 KB `0x400000..0x401000`. |
| **Dual-range MISR checksum** | 32-bit left-shift MISR (`poly = 0x00400007`, `seed = 0`): Range 1 covers `[0x000, 0x2F8)` with check word at **`0x002F8`** (inside Block 0); Range 2 covers `[0x300, image_end)` with check word at end of image (`0x40318` on `817.3`, `0x1DD1C` on `862.3`). |
| **`"LOCK"` / `0x00204..0x0022F`** | `"LOCK"` at `0x00200` is an unreferenced ATE header convention; `0x00204..0x0022F` (44 bytes of `0xFF`) is unused and sits inside Range 1 (`[0x000, 0x2F8)`). |
| **Shadow row (`SIE = 0x08`) & Last-block trailers** | Per `MMC2107.pdf` (p. 184–186, §9.8.4.3, §9.8.5.3) & `MPC555UM.pdf` (§19.2.2.4, §19.6.3): each 256 KB CMFR bank's 256 B shadow row physically resides in that bank's **Block 0** (`Block 0 = 0x000000` on `0x00EFFA00`; `Block 8 = 0x040000` on `0x00EFFA20` for 512 KB parts) and **is erased together with Block 0 even when `SIE = 0`**. Atomic `ERASE_BLOCK(0)` snapshots, erases, restores verbatim via `SIE=1` page buffer 0, and verifies 512/512 B bit-for-bit. Last-block trailers: `862.3` & `813.3` (`0x07FFFE="OT"`) have `"PROT"`; `817.3` has `"PMNL"`. |
| **Full-block even parity on `0xFFFF` pages** | On MK60 hardware flash parity, `0xFFFF` (`popcount16=16`, even) requires `0x0000` parity, whereas erased parity is `0x0001`. Every **programmed** 32 KB block programs all `512 × 64 B` pages (main takes `0` pulses on all-`0xFF` pages while parity programs `0x0000`), yielding `parity_err == 0` on Blocks `>= 1` and `parity_err == 2` on Block 0. Untouched factory-empty target blocks (e.g., Blocks 4–5 on `862.3`, Blocks 9–13 on `817.3`) remain untouched with factory-erased parity (`parity_err == 16384`). |
| **14 MHz POR knock, `0x000002FC` parity-test cell & KL30 self-hold** | (1) `SYNCR` (`0x00EFFF18`) resets to **`0x2100`** (`MFD=2` locked at `28 MHz` VCO, `RFD=1` ÷2 → **`14.000 MHz`**), while warm `REBOOT(mode=1)` enters at `0x2040` (`RFD=0` → `28.000 MHz`). `rbl_entry` branches on `SYNCR.RFD0` (`btsti r1, 8`) and runs the 180 ms cold-boot knock window at `14.000 MHz` (`SCI1` `SCC1R0=46` → `9,510.9 Bd`, `GPT` `0x37` ÷56 → `4.000 µs/tick`) with **zero writes to `FMPLL`, `VBR`, `PORTB`, `QSPI`, or the Safety ASIC**, deferring `28 MHz` + HV kernel + `0x05 → 0x81 → LFSR` (+16.4 ms warmup) → parity-latch clear (`0xEF8200`/`0xEF8500`) → `rbl_asic_can_en` (`0x1E00..0x4EC0`) until *after* a valid 2-way knock succeeds. (2) **Universal `0x000002FC..0x000002FF` intentional odd-parity self-test cell** (consistent across all 8 M-CORE MK60 dumps: `811.3`, `813.3`, `817.3`, `818.3`, `820.3`, `862.3`, `870.3`, `872.3`): the 2 `0xFFFF` halfwords immediately after the `0x000002F8` MISR word MUST retain erased **`0x0001` (odd) parity** (`CRC_BLOCK(0): parity_err == 2`), because stock firmware reads `0x000002FC` to verify `0x00EF8203` triggers; programming `0x0000` there trips `fault 11 → 5DF2 E0` and holds PT-CAN disabled. `RBL_HV_KERN_ASM` (`hppl_p`) automatically preserves `0x0001` parity at `0x001002FC` & `0x001002FE` on every Block 0 write, and `sbl-install-auto` enforces a **pre-install guard before any flash write** (`main@0x2FC == FFFFFFFF`, `par@0x1002FC == (1, 1)`, and `CRC_BLOCK(0)` `parity_err == 2` — refusing unknown layouts safely). (3) `rbl_asic_can_en` latches Safety ASIC KL30 self-hold, so `SblSession::close()` + `Drop` always send `REBOOT(mode=0)` (restoring `GPT=0`, `VBR=0`, `SYNCR RFD0=1`) before dropping KL15, and `rbl_cmd_loop` enforces a 60 s idle auto-release. A `~0.44–0.7 ms` half-duplex K-line turnaround delay prevents byte-0 stop-bit collision. |
| **On-car K-line & PT-CAN IDs** | K-line supports up to `109,375 baud` (`SC1BR=8` / `sel='6'`) on Gauge.S and up to `57,600 baud` on K+DCAN cables. On live E46 PT-CAN, bootloader CAN traffic uses **`0x680..0x69F` + `0x6C0`/`0x6C1`** to stay clear of OEM PT-CAN (`≤ 0x61F`), `0x6F1`, MSS54HP CSL `0x700..0x77F` telemetry (`K_CANMESS`/`K_CANSEGM`), and OBD-II (`0x7DF..0x7EF`). |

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
│  - Executes command loop & CAN/K-line stacks directly from flash,    │
│    copying only a ~1.4 KB SRAM HV/SIE kernel into 0x00400240         │
│  - Auto CAN_PROBE -> 500 kbps CAN or stepped-up K-line for fast,     │
│    recoverable reflashes + 0x0E CHAIN_SRAM in-place self-updates     │
└──────────────────────────────────────────────────────────────────────┘
```

### Lifecycle Mode (Default + Reversible)
- **Default (Installed Mode):** Installing the Recovery Bootloader leaves it permanently in the second-to-last 32 KB block. Future reflashes need no OEM ignition-timing knock (works reliably on-car even with a K+DCAN cable) and are recoverable from power loss during application block writes.
- **Remove Bootloader (`Delete Bootloader` / `sbl-uninstall`):** Removes the Block 0 boot hook (restoring `orig_vec[0]`, `0x00204..0x0022F = 0xFF`, and original `0x002F8` MISR if hooked) and erases the second-to-last block (main + parity) back to `0xFF / 0x0001`, while leaving the installed application firmware (stock or custom) untouched. Flash a stock backup first if you also want to revert application blocks to factory stock.

---

## 4. Flash Placement, `0xFF` Invariant, & Block 0 Hook

### 4.1 Home Block: The Second-to-Last 32 KB Block (`flash_size - 0x10000`)

The bootloader **never** hardcodes a block number; it always targets the **second-to-last 32 KB block** (`sbl_base = flash_size - 0x10000`):

| Module Variant | Flash Size | Populated App (observed) | **Second-to-Last Block (Bootloader Home)** | Last Block (Untouched) |
|---|---|---|---|---|
| 256 KB (`862.3`) | `0x040000` (8 blocks) | `0x00000..0x1DD23` (Blocks 0–3) | **`0x030000..0x037FFF`** (Block 6, `EFFA00` bit 6 + `EFFB00` bit 6) | `0x038000..0x03FFFF` (`"PROT"` tail) |
| 512 KB (`817.3` / `813.3`) | `0x080000` (16 blocks) | `0x00000..0x4031F` (Blocks 0–8) | **`0x070000..0x077FFF`** (Block 14, `EFFA20` bit 6 + `EFFB20` bit 6) | `0x078000..0x07FFFF` (factory tail) |

> **Mandatory `0xFF` Invariant (Host + MCU-Enforced):** Before installing the Recovery Bootloader, **both** the host pre-flight check **and** the MCU SRAM routine (`CHECK_FF`) must independently verify that all `32,768` bytes of the second-to-last block are `0xFF` and all `16,384` paired parity halfwords are `0x0001`. On the MCU, passing `CHECK_FF(second_to_last) == 0xFFFFFFFF` sets an internal `stl_ff_verified` latch bit in the State Struct (`flags` bit 0: `0x00400F03` in Layer 1 / `0x00400E03` in Layer 2); `PROG_BUF` refuses any write to the second-to-last block unless **both** `UNLOCK_SELF_TOKEN` **and** `stl_ff_verified == 1` are set (guaranteeing the RAM routine itself refuses installation on any firmware whose second-to-last block is non-empty, even if a host skips pre-flight checks). In addition, `sbl-install-auto` verifies the universal `0x000002FC..0x000002FF` intentional odd-parity self-test cell (`main == FFFFFFFF`, `par@0x1002FC == (1,1)`, `CRC_BLOCK(0)` `perr == 2`) before writing a single flash byte.

Similarly, whenever flashing an application `.bin` onto a module with the Recovery Bootloader installed, the host pre-flight check must verify that the target binary's second-to-last 32 KB block is 100% `0xFF` so an application image can never collide with or overwrite the bootloader.

### 4.2 Block 0 Hook & Metadata (`0x00000000`, `0x00000204`, `0x000002F8`)

Because the MK60 splits its boot-time MISR check into two independent ranges (`[0x000, 0x2F8)` checked at `0x002F8`, and `[0x300, end)` checked at image end), hooking `vec[0]` is **100% contained inside Block 0** — no other application block needs to be modified.

| Block 0 Offset | Size | Stock Contents | Hooked Contents |
|---|---:|---|---|
| `0x00000000` | 4 B | `orig_vec[0]` (e.g., `0x00014F90` / `0x00008990`) | `sbl_base` (`flash_size - 0x10000`, e.g., `0x00070000` / `0x00030000`) |
| `0x00000200` | 4 B | `"LOCK"` (`0x4C4F434B`) | Unchanged (`"LOCK"`) |
| `0x00000204` | 32 B | `0xFF × 32` (unused gap before `0x00230` TOC) | **SBL Metadata Struct** (see below) |
| `0x000002F8` | 4 B | `MISR([0x000, 0x2F8))` | Recomputed `MISR([0x000, 0x2F8))` |
| `0x000002FC` | 4 B | `0xFFFFFFFF` with intentional odd parity `0x0001, 0x0001` | Preserved verbatim (`0x0001, 0x0001` parity; `CRC_BLOCK(0)` `perr == 2`) |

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
    RST["CPU Reset (vec0 -> sbl_base)"] --> CLK{"SYNCR.RFD0 == 1?\n(Cold 14 MHz POR 0x2100\nvs Warm 28 MHz REBOOT 0x2040)"}
    CLK -- "Cold 14 MHz POR" --> COLD_SCI["Pristine 14 MHz setup:\nSCI1 SCC1R0=46 (9511 Bd), GPT 0x37 (4 us)\nZERO FMPLL/VBR/PORTB/QSPI/ASIC writes"]
    CLK -- "Warm 28 MHz REBOOT(1)" --> WARM_INIT["28 MHz GPT/SCI1 + copy 1.4 KB HV kernel\nInstall SRAM VBR + QSPI + ASIC seed"]
    COLD_SCI --> CHECK["Validate Block 0 metadata @ 0x00204\n& *(u32*)orig_vec0 != 0 / 0xFFFFFFFF"]
    WARM_INIT --> CHECK
    CHECK --> APP_OK{"App valid?"}
    APP_OK -- "Yes (normal boot)" --> WIN["180 ms K-line\ntwo-way knock window"]
    APP_OK -- "No (erased / mid-flash\npower loss)" --> WAIT["Indefinite K-line\ntwo-way knock wait\n(exact same protocol)"]
    WIN -- "Timeout / bad confirm" --> RESTORE["Restore SCI1 & GPT reset defaults\n(FMPLL/VBR/PORTB/QSPI/ASIC untouched)"]
    RESTORE --> JUMP_APP["Jump to orig_vec0\n(normal MK60 app)"]
    WIN -- "Valid 2-way handshake" --> BRINGUP["Send RDY -> switch SYNCR 0x2040 (28 MHz)\nCopy 1.4 KB SRAM HV/SIE kernel + VBR\nArm ASIC 0x05->0x81->LFSR (+16.4 ms)\nClear EF8200/EF8500 -> ASIC CAN enable"]
    WAIT -- "Valid 2-way handshake" --> BRINGUP
    BRINGUP --> LOOP["Flash Command Loop (60 s idle auto-release)\nK-line baud step-up -> optional CAN_PROBE\n(500 kbps CAN or high-speed K-line)"]
```

### 5.2 Key Behavioral Nuances
1. **Self-contained cold-boot init (zero app dependency):** The Recovery Bootloader carries its own `14 MHz` POR knock setup, `28 MHz` FMPLL switch (`0x2140 -> LOCK -> 0x2040`), `SCI1`, QSPI Safety ASIC arm/keep-alive/CAN enable, and TouCAN (500 kbps) initialization. It never calls into application blocks `0x00000..0x2FFFF` / `0x6FFFF`.
2. **Pristine 14 MHz normal boot:** Out of hardware reset, `SYNCR = 0x2100` (`MFD=2` locked at 28 MHz VCO, `RFD=1` ÷2 → `14.000 MHz`). When `SYNCR.RFD0 == 1`, `rbl_entry` runs the `180 ms` knock window at `14.000 MHz` (`SCC1R0 = 46` → `9,510.9 Bd`, `GPT = 0x37` ÷56 → `4.000 µs/tick`) with **zero writes to `FMPLL`, `VBR`, `PORTB`, `QSPI`, `TouCAN`, or the Safety ASIC**. On timeout, it restores `SCI1` and `GPT` to power-on reset defaults and jumps straight to `orig_vec[0]` — verified on both bench 256 KB `862.3` and live on-car 512 KB `817.3` (cold-boot knock, 500 kbps CAN and K-line self-tests on Gauge.S and K+DCAN cable with 0 retries, custom firmware flashing, and zero DTCs `18 02 FF FF -> 58 00`).
3. **Unified power-loss recovery & parity-latch cleanup:** If KL15/KL30 drops mid-flash (leaving `*(u32*)orig_vec[0] == 0xFFFFFFFF`, e.g., Block 1 erased), the module boots straight back into Layer 2 and waits indefinitely in the **exact same K-line knock listener**. Because reading an erased `*(u32*)orig_vec[0]` sets the hardware flash parity monitor (`0x00EF8203`), `rbl_asic_can_en` explicitly clears `0x00EF8200 = 7` and `0x00EF8500 = 7` right before `0x9299` + `0x4EC0` so 500 kbps CAN still upgrades cleanly on reconnect.
4. **KL30 self-hold safety & 60 s idle auto-release:** Because `rbl_asic_can_en` latches Safety ASIC KL30 self-hold, `SblSession::close()` and `Drop` always issue `REBOOT(mode=0)` (restoring `GPT=0`, `VBR=0`, `SYNCR RFD0=1` and jumping straight to `orig_vec[0]` to run stock KL15 power-down) before dropping KL15. If a host crashes mid-session, `rbl_cmd_loop` enforces a **60-second idle auto-release** (chain-boots valid app, or halts ASIC kicks if app is erased so the factory Safety ASIC watchdog releases KL30 self-hold).

### 5.3 Sophisticated Two-Way K-Line Knock (9600 8N1)

Because E46 OBD pin 7 is shared across multiple ECUs (DME, EWS, IKE, LCM, IHKA, MK60), a simple magic byte sequence could risk accidental entry during a 180 ms boot window. To eliminate false triggers:

1. **Exclusive to K-line at 9600 8N1:** 9600 baud (`9,510.9 Bd` at 14 MHz cold POR, `9,615.4 Bd` at 28 MHz warm reboot) is proven universal on every E46/R50 K-line and fits ~18 knock frames inside the 180 ms window. A `~0.44–0.7 ms` half-duplex K-line turnaround delay precedes every MCU K-line TX to avoid byte-0 stop-bit collisions.
2. **Three-step challenge-response handshake:**
   - **Step 1 (`KNOCK_REQ`, Host -> MK60, 9 bytes):**  
     `[0xAA, 0x55, 'M', 'K', '6', '0', 'B', 'L', crc8]`  
     *(Framing bytes `0xAA 0x55` + ASCII tag + CRC-8 ATM poly `0x07` are structurally incompatible with ISO-9141 / DS2 / BMW-FAST headers.)*
   - **Step 2 (`KNOCK_CHALLENGE`, MK60 -> Host, 6 bytes):**  
     `['B', 'L', 'O', 'K', nonce, crc8]`  
     *(Where `nonce` is a nonzero byte derived from the free-running GPT counter so replay of stale bus traffic cannot pass.)*
   - **Step 3 (`KNOCK_CONFIRM`, Host -> MK60, 4 bytes, 80 ms deadline):**  
     `['G', 'O', nonce ^ 0xA5, crc8]`
   - **On failure or 80 ms timeout:** MK60 resets knock matcher (exiting to `orig_vec[0]` once the 180 ms window expires if app valid, or continuing recovery wait if app invalid).
   - **On success:** MK60 replies `['R', 'D', 'Y', ver_hi, ver_lo, crc8]`, waits for `SC1SR.TC == 1`, switches to `28.000 MHz` (`SYNCR = 0x2040`), copies the `~1.4 KB` SRAM HV/SIE kernel, installs SRAM `VBR`, arms Safety ASIC (`0x05 -> 0x81 -> LFSR` + `16.4 ms` warmup), clears parity latches & enables CAN transceiver (`rbl_asic_can_en`), and enters `rbl_cmd_loop` (where host steps K-line baud up to `109,375`/`57,600` before optional `CAN_PROBE`).
3. **On-car cold-boot power-down (E46 DME main relay / MK60 KL30 self-hold):** On a live E46, turning the key OFF drops `KL15` immediately while the DME main relay stays energized for ~10 s, keeping PT-CAN alive and the MK60's internal Safety ASIC KL30 self-hold latched; cycling the key back ON before that power-down completes wakes the app without a hardware POR into `vec[0] = 0x00070000`. In on-car mode (Gauge.S `A5` or K+DCAN cable modem lines), the host detects when ignition is already ON and guides the operator through a 10 s cold-off countdown (rendered inline in the GUI progress-bar slot) before prompting `TURN IGNITION ON NOW`. If ignition was already OFF when the command started and the first knock misses (because the key had only been OFF briefly), the host automatically runs one guided 10 s cold-off retry before falling back to OEM mfg entry.

---

## 6. Uniform 4 KB SRAM Memory Map

Every MK60 variant (both 4 KB SRAM `862.3` and 6 KB SRAM `817.3`/`813.3`) uses the exact same `0x00400000..0x00400FFF` map once the SBL owns the CPU:

```text
0x00400000..0x0040003F  (  64 B)  Minimal SRAM VBR (1 KB aligned; vec[0..15] synchronous exceptions; FE=0/IE=0 so vec[32..63] never fire)
0x00400040..0x0040023F  ( 512 B)  Bulk Data Staging Buffer (8 x 64 B CMFR pages; also Stage 1 reloc & atomic 512 B shadow snapshot slot)
0x00400240..0x00400EFF  (3264 B)  Layer 1 Resident SBL Engine (3,228 B assembled: CAN + K-line + CRC32 + ASIC + CMFR + stl_ff_verified + READ_SHADOW; refuses Block 0/8)
0x00400F00..0x00400F7F  ( 128 B)  SBL State Struct + payload scratch (r6 = 0x00400F00; Layer 2 places State Struct at 0x00400E00)
0x00400F80..0x00400FFF  ( 128 B)  Supervisor Stack (SP initialized to 0x00401000)
```

*(Note: **Layer 1** (Transient SRAM SBL, `3,228 / 3,264 B`) runs 100% in 4 KB SRAM and permanently refuses Block 0 / Block 8 so it can never erase a shadow row; its job is solely `READ_SHADOW` backup + `CHECK_FF` + flashing/verifying Layer 2 into the empty second-to-last block and handing off via `REBOOT(mode=1)` (and wiping the second-to-last block via `0x0E CHAIN_SRAM` on self-update/uninstall). **Layer 2** (Persistent Recovery Bootloader, `5,696 B` total flash image) executes its command loop, K-line/CAN stacks, `PROG_MULTI`, `CHAIN_SRAM`, and Block 0/8 guards directly from its **32 KB flash block**, copying only a **`~1.4 KB` SRAM HV/SIE kernel** (`0x00400240..0x004007DF`: `hv_fault_handler`, `hv_kick_asic_due`, `hv_erase_array`, `hv_prog_page64`, shadow save/cmp/prog/read, QSPI helpers) into SRAM — leaving >1.5 KB of free SRAM even on 4 KB `862.3` (and >3.5 KB on 6 KB `817.3`/`813.3`)!)*

### Stage 1 Takeover Loader (Transient OEM Mfg Entry Only)
When entering from OEM mfg mode (before the Recovery Bootloader is installed, or for standalone bench ops), pre-takeover upper-SRAM code room on 4 KB `862.3` is 672 bytes (`0x00400C00..0x00400E9F`). Therefore transient entry uses two stages plus a 128-byte read-only LFSR scanner:
1. **`LFSR_SCAN_STUB_ASM` (`128 B`):** Scans flash in fast 16 KB slices (`< 1 ms` per call) for the unique 8-byte Safety ASIC dual-LFSR opcode signature (`1271 1661 1276 1275`, verified unique across all 8 M-CORE dumps) and decodes `lrw r2` to auto-discover `(tok_addr, state_addr)` with zero hardcoded firmware tables.
2. **Stage 1 (`578 B`, relocated body `512 B` exact):** Staged via `stage_routine_auto` (CAN loader in ~275 ms on Gauge.S, or K-line on K+DCAN) — and the exact same `512 B` `s1_body` is also loaded via `0x0E CHAIN_SRAM` during in-place Layer 2 updates and single-session uninstalls. Captures live Safety ASIC `(tok, state)`, self-relocates via 256-halfword copy down to `0x00400040`, zeros all 4 KB SRAM (preventing SRAM parity trips), sets `VBR = 0x00400000` and `SP = 0x00401000`, starts Safety ASIC QSPI keep-alive (`0x06D0` = `6.976 ms`), streams Layer 1 Stage 2 directly into `0x00400240` in 256 B `sum16`-verified K-line chunks (`~350–378 ms` at 109,375 baud), verifies full-image `sum16`, and jumps straight to `0x00400240`.
3. **Stage 2 (`3,228 B <= 3,264 B`):** Layer 1 transient SRAM SBL engine (used to verify the `0x000002FC` parity-test cell, back up shadow rows, install/self-test Layer 2, and wipe Layer 2 cleanly back to `0xFF` on update/uninstall).

*(Fault Catcher in SRAM `VBR`: `vec[0..15]` records `fault_pc = EPC`, `fault_psr = EPSR`, resets `SP`, and `rte`s cleanly back to the command loop while keeping Safety ASIC keep-alive running).*

---

## 7. Wire Protocol & Command Set

Both CAN and K-line carry the **exact same command set and status codes**; only the link framing differs.

### 7.1 Command Set

| Opcode | Command | Request Payload | Response Payload | Notes |
|---:|---|---|---|---|
| `0x01` | `PING` | *(none)* | `ver(2), cir(2), flash_kb(2), sram_kb(2), epee(1), transport(1), asic_kicks(4), fault_pc(4)` | Confirms liveness & advancing Safety ASIC watchdog counter. |
| `0x02` | `SET_BAUD` | `sc1br(2)` | `status(1)` | K-line only. Switches `SCI1` `SCC1R0` to `8` (`109,375 Bd` on Gauge.S), `15` (`58,333`/`57,600`), `23` (`38,043`/`38,400`), or `46` (`19,022`/`19,200`); host verifies with `PING` and MCU reverts to previous `SCC1R0` on confirm timeout. |
| `0x03` | `CAN_PROBE` | `timeout_ms(2)` | `status(1)` (over CAN if switched, else K-line) | Enables TouCAN 500 kbps, sends `0x6C1` probe, switches active transport on `0x6C0` ACK; disables TouCAN on timeout. |
| `0x04` | `CRC_BLOCK` | `block_idx(1)` | `crc32(4), parity_err_cnt(4)` | On-MCU IEEE CRC32 + even-parity scan of 32 KB block. Enables **block-diff flashing** and instant verification. |
| `0x05` | `CHECK_FF` | `block_idx(1)` | `first_non_ff_off(4)` (`0xFFFFFFFF` = 100% clean) | Checks all 32,768 main bytes == `0xFF` **and** all 16,384 parity halfwords == `0x0001`. When `block_idx == second_to_last` and result == `0xFFFFFFFF`, latches `stl_ff_verified = 1` in State Struct (mandatory MCU-side gate for bootloader install). |
| `0x06` | `ERASE_BLOCK` | `block_idx(1), flags(1), unlock(4)` | `pulses_main(2), pulses_par(2), shadow_status(1)` | Erases 32 KB main + paired 32 KB parity block (ASIC fed every 7 ms). Guards Block 0 (`flags & 1`), last block (always refused), and second-to-last block (`unlock == UNLOCK_SELF_TOKEN`). **Enforced Shadow Preservation on bank-local Block 0 (`(block_idx & 7) == 0`, i.e., Block 0 or Block 8):** refuses with `ERR_SHADOW_NOT_BACKED_UP` unless `READ_SHADOW(bank_idx)` ran in this session; atomically snapshots 256 B main + 256 B parity shadow into the 512 B SRAM staging buffer (`SIE=1`), erases + verifies both normal block (`SIE=0`) and shadow row (`SIE=1`), immediately reprograms every non-`0xFF`/non-`0x0001` shadow page back verbatim via `SIE=1` page buffer 0 (or reports `PRESERVED_BY_HW` if hardware left it intact), and verifies bit-for-bit before clearing `SIE=0` and returning! |
| `0x07` | `LOAD_BUF` | `offset(2), len(2), data...` | `buf_crc32(4)` | Streams up to `512 B` (`8 × 64 B` CMFR pages) into `0x00400040..0x0040023F`. |
| `0x08` | `PROG_BUF` | `flash_addr(4), len(2), exp_crc32(4), unlock(4)` | `pulses(4)` | Checks SRAM buffer CRC32 == `exp_crc32`, programs **parity array FIRST** (`popcount16(w) & 1`, preserving intentional odd parity `0x0001` at `0x001002FC` & `0x001002FE` on Block 0 when main is `0xFFFF`) then **main array SECOND** (64 B page buffer) via continuous stepped pulse train to `last_margin_or == 0x00000000` (with in-loop `0x06D0`–`0x06D6` Safety ASIC kicks), then read-verifies every word (simultaneously live-testing hardware parity). |
| `0x09` | `READ_MEM` | `addr(4), len(2)` (`len <= 256`) | `data...` | Small bounded reads (metadata, Block 0 header, `0x000002FC`/`0x001002FC` parity-test cell check, full flash dumps, diagnostics). |
| `0x0A` | `REBOOT` | `mode(1)` | `status(1)` (ACK before reset) | `mode=0`: restores `SCI1`, `GPT=0`, `VBR=0`, `SYNCR RFD0=1` and jumps straight to `orig_vec[0]` (when hooked) or `vec[0]` (0 ms delay; cleanly releases KL30 self-hold and allows deterministic `+30 ms` OEM mfg entry if needed); `mode=1`: jumps directly to `sbl_base` (used by Layer 1 to launch Layer 2 self-test / post-update reconnect). |
| `0x0B` | `PROG_MULTI` *(fast path)* | `bank_idx(1), block_mask(1), page_off(2), exp_crc32(4), unlock(4)` | `pulses(4)` | Parallel multi-block `BLOCKS[7:0]` 64 B page programming across `popcount(block_mask)` blocks in the same 256 KB CMFR bank (reading consecutive 64 B slices from `0x00400040`, up to 7 blocks in one train). **Permanently refuses bit 0 (`block_mask & 0x01`, protecting Block 0 and Block 8)**, last block, and second-to-last block (unless `unlock` + `stl_ff_verified`). Host **tries `PROG_MULTI` first** when flashing ≥2 blocks in a bank, and **automatically falls back to single-block `PROG_BUF`** if any parallel train fails margin read or exceeds its pulse cap (safe without re-erase since CMFR only clears `1 → 0`). |
| `0x0C` | `READ_SHADOW` | `bank_idx(1), which(1), off(2), len(2)` (`len <= 128`) | `data...` | Reads main (`which=0`, 256 B) or parity (`which=1`, 128 × u16 = 256 B) shadow row of CMFR bank `bank_idx` under `SIE=1` (`FE/IE` masked, `EHV=0`), clears `SIE=0`, and latches `shadow_read_mask |= (1 << bank_idx)` once full main+parity read completes (required gate before `ERASE_BLOCK` on Block 0 or Block 8). |
| `0x0D` | `PROG_SHADOW` *(recovery)* | `bank_idx(1), exp_crc32(4), unlock(4)` | `pulses(4)` | Power-loss recovery command: requires `unlock == UNLOCK_SHADOW_TOKEN`, verifies 512 B SRAM staging buffer (`256 B main + 256 B parity`) CRC32 == `exp_crc32`, programs non-`0xFF`/non-`0x0001` shadow pages via `SIE=1` page buffer 0 (parity first, then main), verifies bit-for-bit, clears `SIE=0`. |
| `0x0E` | `CHAIN_SRAM` *(self-update / uninstall)* | `exp_crc32(4), unlock(4)` | `status(1)` (ACK before jump) | Requires `unlock == UNLOCK_SELF_TOKEN`. Verifies 512 B SRAM staging buffer (`0x00400040`, holding `s1_body`) CRC32 == `exp_crc32`, passes live State Struct registers (`toucan_base`, `flash_size`, `sram_size`, `lfsr_tok`, `lfsr_state`) straight to `0x00400040`, which streams Layer 1 (`STAGE2_ASM`) into `0x00400240`. Enables zero-ignition-cycle, zero-OEM-mfg in-place Layer 2 updates (even if app Blocks 1–3 are erased) and single-session `Delete Bootloader` uninstalls! |

### 7.2 Transport Framing
- **500 kbps CAN (Gauge.S, dead-quiet `0x680..0x6CF` block — above E46/R50 PT-CAN `≤ 0x61F` and completely clear of `0x6F1`, MSS54/CSL `0x700..0x77F` telemetry, and OBD-II `0x7DF..0x7EF`):**
  - `0x6C0` (Host -> MK60 command frames, 1–8 B)
  - `0x6C1` (MK60 -> Host response/ACK frames, 1–8 B)
  - `0x680..0x69F` (Bulk `LOAD_BUF` data bursts: `0x6C0` `CMD_LOAD_BUF` → `0x6C1` ready ACK → 64 × 8 B frames paced in 4-frame groups to stay inside Gauge.S's 5-frame ESP32 TWAI TX queue → `0x6C1` IEEE CRC32 reply; fills the `512 B` staging buffer in `~85 ms` with per-burst retry. On Gauge.S FW ≥ `0x0019`, host installs `CMD_CAN_FILTER(0x06C1/0x07FF)` — paired with the FW `0x001A` TinyUSB TX-ring fix — so ~1,200 fps live-car PT-CAN background traffic never contends with USB-CDC.)
- **K-Line (K+DCAN cable or CAN fallback, half-duplex echo-aware):**
  - Frame: `[0x5A, cmd, len_lo, len_hi, payload..., crc16_hi, crc16_lo]`
  - Bulk `LOAD_BUF` chunked into 256-byte frames with per-chunk ACK/retry.
  - Host automatically runs `SET_BAUD` descending from `57600 -> 38400 -> 19200 -> 9600` (and `109375` on Gauge.S) using echo-verify before streaming bulk data.

---

## 8. End-to-End Workflows

### 8.1 Installing the Recovery Bootloader (Install-First + Mandatory Pre-Hook Self-Test)

Block 0 is **never touched** until the Recovery Bootloader is already sitting in flash, has been executed live from flash, and has passed all end-to-end functional self-tests:

1. **Mandatory Full Backup & Pre-Write Snapshot:** Host backs up every CMFR bank's `SIE=1` shadow row (`shadow_bank0.bin`, plus `shadow_bank1.bin` on 512 KB) and full stock flash to disk (verifying SHA-256 on disk), and captures a complete pre-write `FlashSnapshot` of `(crc32, parity_err)` across **all `N` blocks (`0..N-1`)** plus **all bank shadow rows (`0..num_banks-1`)** before any write/erase.
2. **Enter Transient SRAM SBL:** Enter OEM mfg mode -> load Stage 1 -> load Stage 2 SRAM SBL.
3. **Pre-Install `0x000002FC` Parity-Test Cell & `0xFF` Verification (BEFORE Any Flash Write):**
   - Verify live Block 0 CRC matches the stock backup, `READ_MEM(0x000002FC, 4) == FFFFFFFF`, `READ_MEM(0x001002FC, 4)` parity bits == `(1, 1)`, and `CRC_BLOCK(0)` reports `parity_err == 2` (refuses to install on unknown firmware layouts where the parity-test cell lives elsewhere).
   - Host confirms its backup's second-to-last 32 KB block is 100% `0xFF`, **and** MCU `CHECK_FF(second_to_last)` confirms both main and parity arrays are 100% erased (or if an older `RBL3` is already installed in that block, upgrades it cleanly). Abort immediately if non-empty with unknown data.
4. **Flash Recovery Bootloader:** `LOAD_BUF` + `PROG_BUF` writes the Recovery Bootloader binary + full 32 KB even parity into the second-to-last block (`flash_size - 0x10000`).
5. **Verify Flash Image:** `CRC_BLOCK(second_to_last)` confirms exact IEEE CRC32 match and `parity_err_cnt == 0`.
6. **Pre-Hook Live Self-Test (Block 0 is STILL 100% untouched stock!):**
   - Host sends `REBOOT(mode=1)` — Stage 2 cleanly hands off to `sbl_base` (`flash_size - 0x10000`) so the newly flashed bootloader executes directly from flash, copies its `~1.4 KB` SRAM HV/SIE kernel, installs SRAM `VBR`, starts its own Safety ASIC QSPI keep-alive, and runs the real 9600-baud two-way K-line handshake + optional `CAN_PROBE`.
   - Host executes the mandatory 4-part comprehensive self-test suite (`run_rbl_live_self_test`):
     1. **`PING` × 2 (spaced 210 ms apart):** Verify version, `EPEE == 1`, `fault_pc == 0`, and **`asic_kicks` strictly advancing** (`>= 20`, ~30–31 ticks in 210 ms).
     2. **`RBL3` Header + ALL `N` Blocks (`0..N-1`):** Verify `RBL3` magic and embedded `(sbl_base, flash_size)` at `sbl_base`, exact `CRC_BLOCK(second_to_last)` with `parity_err == 0`, and that **every single untouched block** (`Block 0`, `1..N-3`, and last block `N-1`) matches its pre-write `(crc32, parity_err)` identically.
     3. **ALL CMFR Shadow Rows (`0..num_banks-1`):** Verify `READ_SHADOW(bank)` is 512/512 B bit-for-bit identical against the pre-write backups (`Bank 0` on 256 KB; `Bank 0` + `Bank 1` on 512 KB — also arming `shadow_read_mask` for every bank).
     4. **`LOAD_BUF` (`512 B` test pattern):** Verify bulk RX + SRAM buffer CRC32 roundtrip over the active transport.
   - **If ANY check fails:** Abort! Block 0 was never modified; optionally erase the second-to-last block back to `0xFF`. Module remains 100% untouched stock.
7. **Optional Hook Block 0 (driven by the verified running bootloader, with enforced shadow & `0x000002FC` preservation):**
   - Host prompts (`GUI popup` / `CLI Y/n`) whether to also install the Block 0 boot hook or leave Block 0 100% stock.
   - If chosen, host constructs patched Block 0 in memory (`vec[0] = sbl_base`, 32 B metadata at `0x00204` holding `orig_vec[0]` & `orig_misr_02f8`, recomputed `0x002F8` MISR).
   - `ERASE_BLOCK(0)` atomically snapshots Bank 0's 512 B shadow row in SRAM, erases Block 0 + shadow, restores Bank 0's shadow row verbatim (`SIE=1`), and verifies it bit-for-bit before returning. Host cross-checks `READ_SHADOW(bank=0)` matches `shadow_bank0.bin`.
   - `LOAD_BUF` + `PROG_BUF` writes patched Block 0 (main + parity, automatically preserving intentional odd parity `0x0001` at `0x001002FC` & `0x001002FE`) and then runs the **full 4-part post-hook self-test** (`PING × 2`, `RBL3` header + **all `N` blocks** proving patched Block 0, intact `stl_blk`, and every untouched block `1..N-3` & `N-1`, **all bank shadow rows**, and `LOAD_BUF`).
   - *(Atomic risk window: only while Block 0 is erased and rewritten — never repeated on subsequent app updates unless Block 0 itself changes.)*
8. **Post-Install Verification:** `REBOOT(mode=0)` -> verify normal app boots with zero DTCs/MISR faults, then cycle ignition with K-line knock to confirm cold-boot entry into the installed Recovery Bootloader.

### 8.2 Normal Reflash (Once Installed)
1. **Host Pre-Flight Checks:**
   - Exact file size matches target (`256 KB` or `512 KB`).
   - Target image has valid reset vector, valid mfg signature, valid Range-1 & Range-2 MISR checksums.
   - **Target image's second-to-last 32 KB block is 100% `0xFF`** (refuses to clobber the bootloader).
2. **Auto-Preserve Hook:** Host patches the target image's Block 0 in memory with `vec[0] = sbl_base`, updated metadata at `0x00204` (recording the new app's `orig_vec[0]` & `orig_misr_02f8`), and recomputed `0x002F8` MISR.
3. **Connect & Bootloader Version Check:** Cold-boot K-line knock (9600 8N1) -> auto `CAN_PROBE` upgrade (or K-line baud step-up) -> verify `RBL3` header and `CRC_BLOCK(second_to_last)` against the tool's latest embedded bootloader image. If outdated, prompt/offer an in-place update via `0x0E CHAIN_SRAM` -> Layer 1 in SRAM (zero OEM mfg knock, Block 0 untouched) before flashing.
4. **Block-Diff Flash (with Even-Parity Policy):**
   - Query `CRC_BLOCK(i)` across `0..N-3` (skipping second-to-last bootloader block and last factory-trailer block).
   - Skip any unchanged block:
     - **Block 0:** requires exact CRC **and** `parity_err == 2` (`expected_blk0_perr`, preserving `0x000002FC..0x000002FF` odd parity).
     - **Empty all-`0xFF` target blocks** (e.g., unused Blocks 4–5 on `862.3`, Blocks 9–13 on `817.3`): accept either factory-erased parity (`parity_err == 16384`) or programmed parity (`parity_err == 0`) so unused blocks remain untouched (also preserving Bank 1's `0x060004` parity cell in unused Block 12 on 512 KB modules).
     - **Populated blocks `>= 1`:** skip when `CRC_BLOCK` matches (preserving factory-erased `0xFFFF` image tails such as `862.3` Block 3 `perr=4462`). Whenever a populated block **is** written, program all `512 × 64 B` pages (main takes `0` pulses on all-`0xFF` pages while parity programs `0x0000`) and verify strict `parity_err == 0` (`parity_err == 2` on Block 0).
   - **Block 0 Modification Gate (Hooked Modules Only):** If the Block 0 boot hook is already installed and Block 0 differs from the target image, host pauses **before erasing anything** and requires explicit confirmation (GUI warning modal / CLI `[y/N]` prompt or `--allow-block0`, keeping Layer 2 alive with 5 s `PING`s), highlighting whether `orig_vec[0]` changed (different SW base) or only Block 0 bytes changed. Silent for routine calibration/custom patches on the same SW base where Block 0 matches.
   - **Before erasing Block 0 or Block 8 (`(b & 7) == 0`):** Host runs `READ_SHADOW(bank_idx)` and saves `shadow_bank{0,1}.bin` + SHA-256 to disk (arming `shadow_read_mask`); `ERASE_BLOCK` atomically saves, erases, restores, and verifies that bank's shadow row in-MCU; host cross-checks `READ_SHADOW(bank_idx)` after erase.
   - Erase + program changed blocks **`1..N-3` first** (using `PROG_MULTI` with automatic fallback to `PROG_BUF` for non-zero-index blocks, and single-block shadow-preserving `ERASE_BLOCK` for Block 8 if changed on 512 KB), then **Block 0 last** (only if Block 0 actually changed!).
   - **Full Post-Flash Self-Test & Integrity Verification:** After writing all changed blocks, runs the complete 4-part `run_rbl_live_self_test`: `PING × 2` (210 ms ASIC kick liveness, `EPEE == 1`, `fault_pc == 0`), `RBL3` header address verification + **all `N` blocks** (every written block verified exact CRC/parity or `CHECK_FF == 0xFFFFFFFF`, AND every untouched app block, Block 0 when unchanged, the Recovery Bootloader `stl_blk`, and last block `N-1` verified bit-for-bit identical to pre-flash), **all CMFR bank shadow rows (`0..num_banks-1`)** verified 512/512 B identical, and 512 B `LOAD_BUF` roundtrip -> `REBOOT(mode=0)` (when standalone).
5. **Power-Loss Recovery:** If power drops at any point during Blocks `1..N-3`, Block 0 still points to the untouched Recovery Bootloader; powering back on enters the indefinite K-line knock wait automatically. On reconnect, if power dropped mid-Block-8 erase before the MCU restored Bank 1's shadow row, the host detects the blank Bank 1 shadow via `READ_SHADOW(1)` and restores `shadow_bank1.bin` via `PROG_SHADOW(1, UNLOCK_SHADOW_TOKEN)` before finishing the flash.

### 8.3 Remove Recovery Bootloader (`Delete Bootloader` / `sbl-uninstall`)
*(Removes only the Recovery Bootloader and its Block 0 boot hook; leaves installed application firmware — stock or custom — and EEPROM completely untouched. To return to factory stock firmware, flash your stock backup first.)*
1. Enter Recovery Bootloader via K-line knock (or OEM mfg + `RBL_JUMP_STUB_ASM` if unhooked) and capture a pre-delete `FlashSnapshot` of all `N` blocks and all CMFR bank shadow rows.
2. If Block 0 is hooked: read `0x00000204` metadata via `READ_MEM` to recover exact `orig_vec[0]` and `orig_misr_02f8`, reconstruct unhooked Block 0 (`vec[0] = orig_vec[0]`, `0x00204..0x0022F = 0xFF`, `0x002F8 = orig_misr_02f8`), back up all bank shadow rows, erase & program Block 0 (with enforced atomic shadow preservation and `0x000002FC..0x000002FF` odd-parity preservation), and verify `CRC_BLOCK(0)` + `parity_err == 2`. (If unhooked, Block 0 is untouched.)
3. Chain directly into Layer 1 in SRAM via `0x0E CHAIN_SRAM` (single session, zero OEM mfg re-knock!), erase the second-to-last block (main + parity) using `UNLOCK_SELF_TOKEN`.
4. **Full Post-Delete Integrity Verification:** Verify `CHECK_FF(second_to_last) == 0xFFFFFFFF`, verify every other block (`0` restored/untouched, `1..N-3` untouched, `N-1` untouched), and verify **all CMFR bank shadow rows (`0..num_banks-1`)** match pre-delete 512/512 B.
5. `REBOOT(mode=0)` / power down -> module boots directly into its application firmware with zero trace of the bootloader.

### 8.4 GUI Integration & Tool Compatibility (`bench/gui`)
- **`DUMP` section:**
  - `Fast dump over CAN` checkbox (default **off**; shown only when Gauge.S is selected). K-line dump always auto-negotiates the highest stable K-line baud descending.
  - **Layer 2-first `Dump Binary`:** Attempts a quick 9600-baud Layer 2 knock first (dumping directly via Layer 2 `READ_MEM` over 500 kbps CAN or stepped-up K-line, immune to the 180 ms boot shift) and falls back to OEM mfg entry on stock modules.
  - **Deterministic OEM mfg entry on hooked modules:** When OEM mfg mode is explicitly needed while Layer 2 is installed, host knocks into Layer 2 → sends `REBOOT(mode=0)` (jumping straight to `orig_vec[0]` with 0 ms delay) → waits `+30 ms` → streams OEM mfg knock.
- **`FLASH` section (below `DUMP`, above `Advanced`):**
  - `Install/Update Bootloader` button (doubles as recovery): tries Layer 2 knock (then OEM mfg + `RBL_JUMP_STUB_ASM` if unhooked) to update in-place via `CHAIN_SRAM`; on a stock unit, reuses the open OEM mfg session to launch Layer 1, enforces the `0x000002FC` guard, backs up full flash + shadow rows, installs & self-tests Layer 2, and prompts the user (`GUI popup` / `CLI Y/n`) whether to also install the **optional Block 0 boot hook** (recommended for mid-flash power-loss recovery and fast 9600-baud entry, or leave Block 0 100% stock).
  - `Boot to Bootloader` / `Boot to Mfg Diag` *(Gauge.S only)* / `Exit Mfg Diag` *(Gauge.S only)* / `Exit Bootloader` buttons: enters Layer 2 (tries 9600-baud boot-hook knock first, falling back to OEM mfg + tiny `RBL_JUMP_STUB_ASM` RAM stub on unhooked units) and holds a live Bootloader Session with quiet 5 s `PING` keepalives so `Dump Binary`, `Flash Binary`, `Install/Update Bootloader`, `Delete Bootloader`, and (on Gauge.S) `Boot to Mfg Diag` run back-to-back with zero extra ignition cycles. On Gauge.S, `Boot to Mfg Diag` jumps cleanly into a live OEM mfg session (5 s `0xA4` keepalive) where `MFG EXEC` runs directly with zero ignition cycles, and `Exit Mfg Diag` jumps right back to the Recovery Bootloader via `RBL_JUMP_STUB_ASM` (hidden on K+DCAN cables due to USB/OS timing jitter on the OEM mfg selection slot). `Exit Bootloader` sends `REBOOT(mode=0)` and keeps ignition/relay ON. On-car ignition-cycle instructions — both the 10 s bootloader power-down countdown and the no-wait OEM mfg cycle prompt — render inline in the right-pane progress-bar slot (no separate popup).
  - `Flash Binary` button: uses the live Bootloader Session if open (else tries 9600-baud knock → OEM mfg + `RBL_JUMP_STUB_ASM`), checks Layer 2 `CRC_BLOCK` against latest (offering in-place `CHAIN_SRAM` update if outdated), preserves the module's current Block 0 hook state (hooked stays hooked; unhooked stays unhooked), prompts for explicit confirmation before erasing anything if Block 0 differs on an already-hooked module, and runs block-diff flash with shadow preservation.
  - `Fast flash over CAN` checkbox (default **off**; shown only when Gauge.S is selected).
- **`Advanced` section (auto-widens when open, snaps back on close):**
  1. `BOOTLOADER`:
     - `Run Self Test` button (+ `Self-test over CAN` checkbox on Gauge.S; CLI equivalent: `e46-mk60-tool sbl-self-test [--can]`): connects to flash-resident Layer 2 (read-only, zero flash writes) and runs a 4-part stress check — Safety ASIC `PING × 2`, `RBL3` header + `CRC_BLOCK` across all `N` blocks, `READ_SHADOW × 2` across all CMFR banks, and `64 × 512 B` (32 KB) `LOAD_BUF` interleaved with `READ_MEM`/`CRC_BLOCK` with verbose retry logging.
     - `Install Boot Hook` button (always uses K-line; connects **only** to an already-installed flash-resident Layer 2 — never launches Layer 1 in SRAM — verifies `RBL3` + `CRC_BLOCK(second_to_last)` exact match & `perr == 0`, confirms Block 0 is unhooked and passes the `0x000002FC` guard, backs up all CMFR bank shadow rows + `stock_block0.bin`, runs the full 4-part pre-hook self-test, atomically hooks Block 0, and runs the full 4-part post-hook self-test).
     - `Delete Bootloader` button (always uses K-line; confirms `RBL3` is present in the second-to-last block, removes the Block 0 boot hook if installed with shadow & `0x000002FC` preserved, wipes the second-to-last block via `CHAIN_SRAM` -> Layer 1, and verifies all `N` blocks + all bank shadow rows while leaving installed application firmware untouched).
  2. `CHECKSUM` (always enabled offline — no hardware required):
     - `Fix Checksum` button (CLI equivalent: `e46-mk60-tool fix-checksum --file <IN>`): opens an MK60 `.bin`, locates its MISR table (supporting both exclusive-end tables on `813.3`/`817.3`/`818.3`/`820.3` and inclusive-end / multi-subrange tables on `811.3`/`862.3`/`870.3`/`872.3`), verifies every active MISR-32 range, and if any mismatch, recomputes and prompts to save `<name>_checksummed.bin`.
  3. `RELAY / IGNITION`: Global ignition-mode toggle (`Manual` | `Relay` on Gauge.S, defaulting to `Manual` on every launch with a bottom status-bar `[Relay]` indicator when active; `Auto-Respond to Ignition` | `Manual` on K+DCAN cable, defaulting to `Auto-Respond to Ignition`), plus Gauge.S relay and A5 ADC controls.
  4. `KWP` (incl. `Read DTCs` using `18 02 FF FF` + `Clear DTCs` + `Ident` + raw KWP), `CAN` (Gauge.S only, with auto-opening `CAN MONITOR` drawer in the right pane), `NVM`, `GAUGE.S FIRMWARE` (Gauge.S only), and `MFG EXEC` (with a built-in `Load Example...` routine dropdown embedded from `bench/examples/asm/`).

---

## 9. Non-Negotiable Safety Invariants

| # | Invariant | Enforced By |
|---:|---|---|
| 1 | **Enforced Shadow-Row Preservation on Block 0 of Every CMFR Bank (`Block 0` & `Block 8`):** Normal `PROG_BUF`/`PROG_MULTI` hardcodes `SIE=0` and `PROG_MULTI` refuses `block_mask & 0x01`. `ERASE_BLOCK` on `(b & 7) == 0` refuses unless `READ_SHADOW(bank)` ran first (`shadow_read_mask`), and atomically snapshots → erases (+ `SIE=1` verify) → reprograms verbatim → verifies bit-for-bit before returning; host also saves `shadow_bank{0,1}.bin` to disk for power-loss `PROG_SHADOW` recovery. | Host + MCU SBL (`READ_SHADOW`, `ERASE_BLOCK`, `PROG_SHADOW`) |
| 2 | `CMFRCTL.EPEE == 1` verified before any HV operation (blocks mask-ROM `1L93E` units). | Host + MCU SBL |
| 3 | Second-to-last block must be 100% `0xFF` (main + parity `0x0001`) before bootloader install, and 100% `0xFF` in any flashed app `.bin`. MCU `PROG_BUF` enforces an internal `stl_ff_verified` latch bit (set only by a clean `CHECK_FF(second_to_last) == 0xFFFFFFFF`) before allowing any write to the second-to-last block. | Host + MCU `CHECK_FF` + `PROG_BUF` |
| 4 | Last 32 KB block (`flash_size - 0x8000`) is permanently write/erase-protected (preserves `"PROT"` / `"PMNL"`). | Host + MCU SBL |
| 5 | `ERASE_BLOCK` & `PROG_BUF` refuse writes to the second-to-last block unless explicit `UNLOCK_SELF_TOKEN` is passed (install/uninstall only). | MCU SBL |
| 6 | Comprehensive 4-part live self-test (`PING × 2` + `EPEE == 1`, `RBL3` header + **all `N` blocks `0..N-1`** verified written/untouched, **all CMFR bank shadow rows `0..num_banks-1`** 512/512 B bit-for-bit verified, and 512 B `LOAD_BUF` roundtrip) runs before & after Block 0 hooking, after in-place RBL updates, and after every `Flash Binary` (and full all-block + all-shadow verification runs after `Delete Bootloader`). | Host CLI / GUI (`run_rbl_live_self_test`, `verify_flash_integrity`) |
| 7 | Mandatory full-flash + shadow-row backup verified on disk (SHA-256) before the first erase on a unit. | Host CLI / GUI |
| 8 | Safety ASIC QSPI keep-alive fired every `~7.0 ms` (`0x06D0`–`0x06D6` TCNT ticks at `4.0 µs/tick`) throughout every `~98.3 ms` erase pulse, every `~28–33 ms` 64 B `PROG_BUF` pulse train, and idle SBL waits (with 60 s idle auto-release). | MCU SBL |
| 9 | All 4 KB SRAM zeroed/initialized before reading (prevents SRAM parity latch-up). | Stage 1 + Layer 2 Cold-Boot Entry |
| 10 | Every `PROG_BUF` verifies SRAM buffer CRC32 before enabling `EHV`; post-operation verification checks **all `N` blocks** (`CRC_BLOCK` `parity_err == 0` for written Blocks `>= 1`, `parity_err == 2` for Block 0, `CHECK_FF == 0xFFFFFFFF` for erased empty blocks, and unchanged `(crc32, parity_err)` for every untouched block including `stl_blk` and `N-1`) plus all CMFR bank shadow rows. | Host + MCU SBL |
| 11 | **Universal `0x000002FC..0x000002FF` Parity-Test Cell Preservation:** Pre-install verifies `main@0x2FC == FFFFFFFF`, `par@0x1002FC == (1,1)`, and `CRC_BLOCK(0)` `perr == 2` before touching flash; `RBL_HV_KERN_ASM` preserves `0x0001` odd parity at `0x001002FC` & `0x001002FE` on every Block 0 write (`sbl-install-auto`, `sbl-flash`, `sbl-uninstall`). | Host + MCU `RBL_HV_KERN_ASM` |
| 12 | **Hooked Block 0 Change Gate & Flash-Only Hook Install:** `sbl-flash` / `Flash Binary` pauses before erasing anything and requires explicit confirmation whenever Block 0 differs on an already-hooked module (highlighting `orig_vec[0]` changes); `Install Boot Hook` communicates strictly with a verified flash-resident Layer 2 (never Layer 1 in SRAM) so Block 0 can never be hooked to a missing bootloader. | Host CLI / GUI |

---

## Appendix A: Tight-SRAM Stage 0 Design (Unimplemented Reference)

> **Status: Reference only — not implemented.** There is currently no practical use case for flashing smaller 4 KB SRAM modules that lack headroom for the normal Stage 1 loader. This appendix records the verified constraints and design so it could be implemented cleanly if a need ever arises.

### A.1 Why Some 4 KB Modules Cannot Stage `STAGE1_ASM` Directly
The standard OEM mfg staging layout on 4 KB SRAM (`SramLayout::sram_4k()`, modeled on R50 Mini `862.3`) places the primary code window at `0x00400C00..0x00400E9F` (`672 B`), above `862.3`'s `desc = 0x004009D2` and below `MBOX = 0x00400EA8`. That `672 B` window fits the full `~578 B` `STAGE1_ASM` takeover loader directly.

Early 4 KB SRAM E46 builds with larger BSS (e.g., `805.3`: `CIR = 0xB7A6`, `EPEE = 1`, 256 KB CMFR flash, 4 KB SRAM `0x00400000..0x00401000`) place Level-3 `mfg_rx_descriptor` higher in SRAM (`desc = 0x00400DC6`, `mfg_rx_buf_end = 0x00400F00`), with active BSS up to `0x00400E78`:
- Because `0xA6 'O'` jumps to `desc + *(u16*)desc + 6` using an **unsigned** 16-bit offset, `0x00400C00 < desc + 6` is unreachable.
- Only the already-claimed `MBOX`/`DATA` ceiling (`0x00400E7C..0x00400FFF`, idle at Level 3) sits above active BSS — specifically `0x00400EC0..0x00400FF3` (`308 B`) above `MBOX`.
- Compact read-only routines (`flash_discriminators.asm`, `flash_size_probe.asm`, `LFSR_SCAN_STUB_ASM`) fit cleanly inside this static `DATA`-tail fallback (`bench/core/src/ops.rs`), whereas the full `~578 B` `STAGE1_ASM` does not.

### A.2 Stage 0 Takeover Design (`~120–160 B` → Existing Stage 1)
Because SBL entry is a **one-way takeover** (it only reads the 16-byte arg header at `MBOX+0x00..0x0F`, never writes `DATA`, and never returns to OEM firmware), the full `308 B` static `DATA` region above `MBOX` is available to stage a minimal **Stage 0** loader that chains straight into the existing `512 B` `s1_body` (`stage1_body_bytes()` in `bench/core/src/sbl.rs`):

1. **Stage & Verify Static (`ops.rs`):** Confirm `[stage_addr..stage_addr + len)` is static across 25 ms (`> 3 × 7 ms` ticks) via read-twice `0xA4 'U'`, stage the `~120–160 B` Stage 0 stub into `0x00400EC0..0x00400FF3` (no `DATA` headroom needed), write the 4 args at `MBOX+0x00..0x0F`, and trigger `0xA6 'O'`.
2. **CPU Takeover (inside Stage 0):**
   - Elevate to Supervisor mode (`mfcr r1, ss4`) and permanently mask `FE`/`IE` (`PSR` bits 4 and 6) — OEM firmware is frozen and all 4 KB of SRAM (`0x00400000..0x00401000`) is now owned exclusively by SBL.
   - Read `(toucan_base, flash_size, sram_size, lfsr_tok_addr)` from `(r5, 0..12)` and snapshot live `(lfsr_tok, lfsr_state)` into `r8..r13` (identical to `STAGE1_ASM` entry).
3. **Stream `s1_body` to `0x00400040`:**
   - Send a 1-byte ready marker on SCI1 at the already-negotiated OEM mfg baud (e.g., 57,600–109,375 baud).
   - Receive the exact `512 B` `s1_body` image straight into `0x00400040..0x0040023F` (`~47–89 ms` on the wire) followed by a 2-byte `sum16`, issuing Safety ASIC keep-alive kicks as needed if the transfer spans a `~7 ms` kick interval.
   - On `sum16` mismatch, reply with an error byte and loop to accept a retry; on match, reply OK and jump to `0x00400040`.
4. **Reuse Existing Pipeline Unchanged:** From `0x00400040` onward, the existing `s1_body` zeros all 4 KB SRAM, initializes `VBR`/`SP`/Safety ASIC keep-alive, receives Layer 1 Stage 2 at `0x00400240`, and runs the normal SBL protocol unchanged.

### A.3 Flash-Layout Caveat for Full-Image 256 KB Modules
Even with Stage 0 providing transient SRAM SBL access (for `dump-shadow --no-rbl` or raw bench flashing), 256 KB E46 images like `805.3` occupy Blocks `0..7` (`0x00000..0x399CF` plus a 9-byte `PROD` tag at `0x3FFF7..0x3FFFF`) and therefore have **no empty 32 KB block** for a resident flash Layer 2 Recovery Bootloader (`RBL3`). Flashing such a module directly via transient SRAM SBL would require a dedicated `--no-rbl` bench-only flash flow (with no power-loss recovery during Block 0 unless converting the unit to a smaller 4 KB image like `862.3` that leaves Block 6 erased `0xFF` so `RBL3` can be installed first).
