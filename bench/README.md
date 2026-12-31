# E46 MK60 Tool

Cross-platform CLI and desktop GUI for dumping, flashing, diagnosing, and installing/managing the
**MK60 Recovery Bootloader** on BMW E46 / R50 Motorola M-CORE MK60 ABS/DSC modules — over either a
**Gauge.S** ESP32 bridge (K-line + 500 kbps CAN + bench KL15 relay + A5 ignition sense)
or a generic **`$20` FTDI K+DCAN cable** (K-line only, works on-car and on the bench).

For the full hardware ground truth, two-layer bootloader architecture, wire protocol, and safety
invariants, see [`docs/mk60-bootloader-design.md`](../docs/mk60-bootloader-design.md).

```text
bench/
  protocol.md     serial bridge contract (PC <-> Gauge.S)
  firmware/       PlatformIO — dumb ESP32 bridge (CAN, K-line, relay/ADC)
  core/           Rust lib (e46-mk60-tool-core) — bridge, KWP2000, CAN telemetry, OEM mfg,
                  M-CORE assembler (masm), Layer 1 SBL, Layer 2 Recovery Bootloader, MISR fixer
  flash/          espflash helper for backing up / flashing Gauge.S firmware
  host/           Rust CLI (e46-mk60-tool) — arg parsing + command orchestration on top of core
  gui/            egui desktop UI (thin front end over core, worker-threaded; standalone lock)
```

All bus-specific drivers stay on the ESP32 (or standard FTDI serial for K+DCAN), so the PC side is
pure serial and **OS-agnostic** (macOS / Windows / Linux).

---

## Building

A fresh clone builds the **CLI and GUI with just a Rust toolchain** — no PlatformIO toolchain
required. Gauge.S firmware builds and Windows cross-builds are optional extras.

- **CLI** (`core` + `flash` + `host`, Cargo workspace rooted at `bench/`):
  ```bash
  cd bench
  cargo build --release                      # end-user CLI (default; omits dev/bench commands)
  cargo build --release --features dev-tools # full bench/dev CLI (adds mfg-*, kwp, sniff, masm, stress/endurance tests, --stage0)
  cargo test --workspace                     # unit tests (KWP, masm, CAN, SBL/RBL assembly, MISR across all 8 variants)
  ```
- **GUI** (standalone crate with its own `Cargo.lock`):
  ```bash
  cd bench/gui
  cargo build --release                      # end-user GUI (default; hides MFG EXEC, Boot to Mfg Diag, raw KWP, raw CAN Sniff)
  cargo build --release --features dev-tools # full bench/dev GUI
  ./make-app.sh                              # end-user macOS "E46 MK60 Tool.app" + .zip (+ Windows .exes if cargo-xwin is set up)
  ./make-app.sh --dev                        # dev-tools build (replaces the existing .app/.zip/.exes in place)
  ```
  The GUI can back up and flash the Gauge.S board directly; `build.rs` embeds the dongle firmware
  (preferring a live `firmware/.pio/build`, falling back to the committed snapshot in
  `gui/firmware/`), so **the GUI builds without PlatformIO installed**.
- **Windows binaries**: cross-compiled from macOS with `cargo-xwin`; one-time setup in
  [`BUILD_WINDOWS.md`](BUILD_WINDOWS.md). `make-app.sh` drives it and skips loudly if absent.

## Releases

Prebuilt apps ship via **GitHub Releases** (not committed to git). `make-app.sh` produces the full
set from one source:
- `E46 MK60 Tool x64.exe`, `E46 MK60 Tool arm64.exe` — static CRT, standalone (no VC++ redist)
- `E46 MK60 Tool.zip` — macOS `.app` (`ditto`-archived; unsigned ad-hoc, so first launch needs
  `xattr -dr com.apple.quarantine "E46 MK60 Tool.app"`)

---

## GUI Overview

**Main pane:**
1. **`CONNECTION`** — Interface selector (`Gauge.S` or `K+DCAN`), serial port selector, `Ping`.
2. **`DUMP`** — `Dump Binary` (Layer 2-first, automatic fallback to OEM mfg mode on stock modules;
   optional `Fast dump over CAN` on Gauge.S).
3. **`FLASH`** — `Install/Update Bootloader` (backs up full stock flash + all CMFR shadow rows to
   `~/.e46-mk60-tool/mk60_backups` before any write, installs & self-tests Layer 2, prompts for
   optional Block 0 boot hook), `Boot to Bootloader` / `Boot to Mfg Diag` *(Gauge.S, `--features dev-tools`)* /
   `Exit Mfg Diag` *(Gauge.S, `--features dev-tools`)* / `Exit Bootloader`, `Flash Binary` (block-diff flash
   with Block 0 change gate, optional `Fast flash over CAN`, and full post-flash self-test across all
   blocks + all shadow rows).

**`Advanced` pane** (auto-widens when open, snaps back on close):
1. **`BOOTLOADER`** — `Run Self Test` (+ `Self-test over CAN` on Gauge.S: read-only 4-part Safety
   ASIC / all-block CRC / shadow consistency / 32 KB interleaved `LOAD_BUF` stress check with
   verbose retry telemetry and zero flash writes), `Install Boot Hook` (flash-resident Layer 2 only;
   full pre/post self-tests), and `Delete Bootloader` (removes bootloader & Block 0 hook if present;
   leaves installed firmware untouched).
2. **`CHECKSUM`** — `Fix Checksum` (offline universal MK60 MISR-32 verifier & fixer; writes
   `<name>_checksummed.bin` if any check word changed).
3. **`RELAY / IGNITION`** — Global ignition-mode toggle (`Manual` | `Relay` on Gauge.S, defaulting
   to `Manual` with a top-bar `[Relay]` badge when active; `Auto-Respond to Ignition` | `Manual` on
   K+DCAN), plus Gauge.S relay and A5 ADC controls.
4. **`KWP`** *(`--features dev-tools`)* — Raw KWP2000 hex input + `Send KWP` (e.g. `1A 94` ident, `18 02 FF FF` Read DTCs, `14 FF 00` Clear DTCs).
5. **`CAN`** *(Gauge.S only)* — `Wake + Sniff + Decode` (auto-opens the right-hand `CAN MONITOR` drawer), plus raw `Sniff` *(`--features dev-tools`)*.
6. **`NVM`** — `Dump NVM (0x23)` (`0x000..0x1FF`) and `Restore NVM from file` (`0x3D`, configurable base address).
7. **`GAUGE.S FIRMWARE`** *(Gauge.S only)* — Backup / Flash / Restore ESP32 dongle firmware.
8. **`MFG EXEC`** *(`--features dev-tools`)* — Run custom M-CORE assembly or raw hex routines (single-shot or Loop mode with Save/Sweep/None sink).

---

## Host (Rust) CLI

Run via `bench/target/release/e46-mk60-tool` (or `cargo run --manifest-path bench/Cargo.toml -p e46-mk60-tool -- ...`).
Global flags: `--link gauges|kdcan`, `--port <PORT>` (auto-detects Gauge.S by USB VID; required for
K+DCAN), `--on-car` (Gauge.S watches A5 for manual key-on instead of toggling relay), `--raw`
(hex-dump wire frames).

```bash
# Always compiled (end-user CLI, default build)
e46-mk60-tool dump-binary --out mk60.bin                  # Layer 2-first dump (K-line; add --can on Gauge.S)
e46-mk60-tool dump-shadow [--out-dir dir] [--no-rbl]      # Read-only dump of all CMFR shadow rows (Bank 0 / Bank 1)
e46-mk60-tool sbl-install-auto [--force]                  # Install / update Recovery Bootloader (with backup + hook prompt)
e46-mk60-tool sbl-boot                                    # Boot into Recovery Bootloader & print status
e46-mk60-tool sbl-self-test [--can]                       # Read-only 4-part + 32 KB LOAD_BUF stress test (0 flash writes)
e46-mk60-tool sbl-flash --file custom.bin                 # Block-diff flash + full post-flash self-test
e46-mk60-tool sbl-uninstall                               # Remove Recovery Bootloader & boot hook (leaves app FW intact)
e46-mk60-tool dump-nvm                                    # Dump 512 B config EEPROM (0x000..0x1FF)
e46-mk60-tool restore-nvm --file nvm.bin                  # Restore config EEPROM (guarded 512 B window)
e46-mk60-tool custom-mode [--set 0|1|2|3]                 # Read/set 817.3 custom mode (gated on KWP 21 46)
e46-mk60-tool can-monitor --wake --ms 5000                # Wake & decode MK60 CAN telemetry (Gauge.S)
e46-mk60-tool fix-checksum --file patched.bin             # Offline: verify/fix MK60 MISR-32 check words

# Bench & reverse-engineering commands (requires `--features dev-tools`)
e46-mk60-tool kwp "1A 94"                                 # Raw KWP2000 request (e.g. ident, "18 02 FF FF" Read DTCs)
e46-mk60-tool sniff --ms 3000                             # List active CAN IDs (Gauge.S)
e46-mk60-tool can-stress --bursts 200 [--filter]          # Full-duplex live CAN + USB-CDC stress test (Gauge.S)
e46-mk60-tool mfg-can-dump --out dump.bin                 # Fast 500 kbps TouCAN dump via OEM mfg (Gauge.S)
e46-mk60-tool mfg-exec-routine \
  --asm-file bench/examples/asm/flash_discriminators.asm  # Upload & execute read-only EPEE/CIR probe
e46-mk60-tool mfg-exec-routine \
  --asm-file bench/examples/asm/flash_size_probe.asm      # Detect 256 / 384 / 512 KB flash + CMFR islands
e46-mk60-tool sbl-endurance-test --block 5 --cycles 100 \
  --csv endurance.csv --no-rbl --stage0 --can             # Bench CMFR endurance stress test on a sacrificial block
e46-mk60-tool masm --asm "movi r2, 0x55; jmp r15"         # Offline: assemble M-CORE instructions to hex
```

---

## Firmware (Gauge.S)

Two ESP32 board families, selected at build time:
- **V4** — classic ESP32 (external FTDI on UART0; manual BOOT/RST for upload).
- **V5 / V5.1** — ESP32-S3 (native USB-CDC on USB-C; hold BOOT + tap RST to enter download mode;
  supports relay EE/GPIO3, A5/GPIO1 ignition sense, and 12 V input monitor).

```bash
cd bench/firmware
pio run -e gaugesV5                                             # build (S3)
pio run -e gaugesV5 -t upload --upload-port /dev/cu.usbmodem*   # flash over USB-C
# pio run -e gaugesV4 -t upload                                 # classic-ESP32 board, via FTDI
```

Pins come from `src/config.h` (V4: CAN 4/5, K-line 16/17; V5: CAN 17/18, K-line 15/16). PC link =
`Serial` @ 921600; K-line = `Serial2` (default 9600 8E1 for KWP, 8N1 for OEM mfg & Recovery
Bootloader); CAN = TWAI @ 500 kbps.
