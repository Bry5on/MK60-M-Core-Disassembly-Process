# E46 MK60 818.3 (M3) — non-volatile store: EEPROM/NVM write family, test-mode 0x7B stub, DIGIO strap

Hand-written note (2026-11-28). Companion to `e46_m3_mk60_818_3_function_names.md` (the names are in
`e46_m3_mk60_818_3_names.csv`), `e46_mk60_eeprom_layout.md`, `e46_mk60_clock_touscan_nvm.md`,
`e46_m3_mk60_818_3_vector_isr_map.md`, `kwp_dispatch.md` and `mmio_map.md`. Everything here is from the
**E46 MK60 818.3 (M3)** image (`818.3.bin`, 262144 bytes, md5 `7febd4b26eab79154411efc96c035b11`,
`MCORE:BE:32`, base `0x0`) except the one bench paragraph in §5, which says so. This describes what the
image contains; it is not a procedure for writing a module or a car, and no firmware image is included.

Confidence: **[C]** read in the image/listing, **[I]** inferred, **[open]** not established.

## 1. The only persistent store: external 25LC040 EEPROM over QSPI

There is **no internal code-flash program or erase primitive anywhere in this image** — no on-chip flash
controller command sequence, no WREN/erase/program state machine against on-chip flash. [C] Re-flashing
the ECU firmware is therefore not something the running stock application does to itself (in-car / bench
flashing is done externally via the SRAM SBL / Recovery Bootloader in `docs/mk60-bootloader-design.md`).
The only persistent store the running firmware writes is an **external
SPI serial EEPROM of the 25LC040 family, on QSPI channel 2** (the valve/pump ASIC is on channel 5). [C]

The EEPROM access family:

| Addr | Name | What it does |
|---|---|---|
| `0x16334` | `eeprom_write` | 25LC040 byte/page write over QSPI ch2. |
| `0x163A6` | `eeprom_read`  | 25LC040 read over QSPI ch2. |
| `0x1640E` | `eeprom_wrsr`  | write-status-register (WRSR `0x01`). |
| `0x16450` | `eeprom_rdsr`  | read-status-register (RDSR `0x05`). |
| `0x3C3F4` | `qspi_xfer`    | QSPI byte transfer primitive (ch2 = EEPROM, ch5 = ASIC). |
| `0x3C468` | `qspi_cs`      | chip-select assert/deassert via `0xFFFA1A` and the `0xFF00` mask. |

`eeprom_write` (`0x16334`) emits, in order: `trap #3` (privilege elevate) → CS assert via `qspi_cs` →
**WREN `0x06`** (the opcode byte is the literal at `0x3DA5C`) → **WRITE** opcode `0x02` (or `0x0A` when the
A8 address bit is set) + address-low + payload, byte-wise through `qspi_xfer` on channel 2 → CS deassert →
`trap #2` (de-elevate). The payload is stored **bit-inverted** (`~data`); `eeprom_read` inverts again on the
way back. [C] This inversion is a property of the store, not of the caller.

## 2. Decoupled write architecture (service → dirty flag → background flush)

Persistent writes are **decoupled** from the diagnostic call stack. A service does not call `eeprom_write`
directly; instead it edits a RAM working copy and marks a record dirty, and a periodic background task
flushes dirty records to the EEPROM later. [C]

- **Directory + dirty flag.** A 4-entry data-item directory lives at RAM `0x40115C` (8-byte records). A
  global NVM control/dirty byte lives at `0x40118A`.
- **Commit (`nvm_commit_write`, `0x15F5E`).** Writes the new data item into its directory record
  (`0x40115C + idx*8`) and then marks the subsystem dirty with **`0x40118A |= 1`** — the `st.b` at
  **`0x16036`** (with the per-record status byte written at `0x15FFE`). [C]
- **Worker (`nvm_worker`, `0x15D70`).** Scans the directory and reads `0x40118A`; the dirty test is
  **`btsti bit0` at `0x15E1A`** (it also flushes on bit2 at `0x15E16`). On dirty it dispatches the per-record
  engine. [C]
- **Engine (`nvm_request`, `0x16090`).** mode 1 = read, mode 2/3 = write, mode 4 = read-modify-OR; it is the
  sole caller of `eeprom_write`/`eeprom_read`. [C]
- **Scheduling.** The worker is reached from the vector-`0x44` ISR (`isr_wheel_ref_capture_vec44`, `0x17904`)
  via `nvm_flush_dispatch` (`0x15476`) → `nvm_flush_step` (`0x17FC2`) → `nvm_worker`. The ISR-chain labels are
  [I]; the call edges are [C].

End to end: **service → RAM edit + `0x40118A |= 1` → vec-0x44 background worker → `nvm_request` →
`eeprom_write` → 25LC040.**

## 3. Which services trigger a write

- **KWP SID `0x2E` writeDataByCommonId** (`kwp_2E_write_handler`, `0x322B6`): common-ids `0x1000`/`0x3000`
  call `coding_write_2E` (`0x3B138`, which tail-calls the coding sub-op dispatcher `coding_subop_dispatch`
  `0x3B71A`) to edit the coding image in RAM, then call `nvm_commit_write` (`jsri` at `0x3230C`), which sets
  the dirty flag; the background worker then flushes to EEPROM. This is the path that persists coding. [C]
- **KWP SID `0x3D`** (`kwp_3D_handler`, `0x3256E`) and **SID `0x23`** (`kwp_23_handler`, `0x324D2`) reach
  `nvm_commit_write` / `eeprom_read` on the read/validate side. [C]

Because of the decoupling, no KWP handler statically calls `eeprom_write` — the edge is "mark dirty, flush
later." [C]

## 4. Coding records 0x7B / 0x73 / 0x77

The coding records `0x7B`, `0x73` and `0x77` are **EEPROM-backed**. `coding_record_validate` (`0x3B31E`) and
the commit function `nvm_commit_write` (`0x15F5E`) read them back through `eeprom_read` and validate them
(read side). [C] They are persisted through the same generic data-item path above — there is no bespoke
coding-write primitive. [I] (The `0x7B` here is a coding **record id** and is unrelated to the `0x7B`
test-mode command byte in §5 — the byte value simply collides.)

## 5. Test-mode 0x7B entry and the 0xF8006C external target

`testmode_7B_wrapper` (`0x15520`) accepts only command **`0x7B`** (any other command returns `0x43`). On
`0x7B` it runs two ASIC/QSPI commands (`0x9E66`, then `0x7A01`) through `asic_qspi_prep` (`0x18F38`) and the
`asic_qspi_xfer` family, then calls `testmode_entry_stub` (`0x3C5C0`). [C]

`testmode_entry_stub` (`0x3C5C0`) and its twin `testmode_entry_stub_twin` (`0x3C630`, `r2 = 4`, minimal setup)
elevate, set up, and perform a **double-indirect jump**: `r4 = *(0x3C610) = 0xF8006C`, then
`r4 = *(0xF8006C)`, then `jmp r4`. The destination word is fetched from the fixed external pointer
`0xF8006C`. [C]

**Bench observation (not from the image).** On a bench unit, `0xF8006C` read back as unmapped at both
privilege levels, while the full `0xF80000`–`0xF800FF` band read as 0 (mapped). So on a plain bench the
double-indirect fetch has no backing and the stub would fault. Whether an external jig or a boot/test mode
makes `0xF8006C` present is **[open]** — this is a static pointer to an off-chip/externally-supplied target,
not a resolved internal address.

## 6. DIGIO strap (0xEFFF06 bit2)

`strap_probe_bit2` (`0x15504`) reads the DIGIO strap at **`0xEFFF06` bit2** (it is a sibling of the
reset-time sampler at `0x14EF0`); the strap gates clearing bit 7 (`STOP`) of the `0xEFFA00`/`0xEFFB00`
CMFR flash module control registers (`CMFRMCR` main/parity) — a boot-time peripheral-configuration choice,
not a data path. [C] `digio_strap_read_elevated`
(`0x3C730`) is a trap-gated elevated read used by the strap-probe path. [C]
