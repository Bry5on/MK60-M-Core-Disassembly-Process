# Example M-CORE RAM Routines

Read-only M-CORE assembly routines you can upload and run via the OEM manufacturing `0xA6` exec path
using either the CLI (`e46-mk60-tool mfg-exec-routine` / `mfg-loop`) or the GUI (`Advanced → MFG EXEC`
→ **Examples** dropdown).

All four routines follow the shared mailbox & SS4 elevation contract in [`CONTRACT.md`](CONTRACT.md)
and perform **zero flash or MMIO writes**.

## Included routines

| File | Mode | Purpose |
|---|---|---|
| [`flash_discriminators.asm`](flash_discriminators.asm) | Single-exec | Reads `CMFRCTL` `EPEE` bit 5 (`0x00EFFA0A` / `0x00EFFB0A`) and Chip ID `CIR` (`0x00EFFF06`) to tell flashable M100/M200 parts from ROM/OTP units. |
| [`flash_size_probe.asm`](flash_size_probe.asm) | Single-exec | Classifies readable flash size (**256 KB**, **384 KB**, or **512 KB**) alongside `CIR`, Bank 0/1 `EPEE`, and parity-shadow words (`0x0013FFFE` / `0x0015FFFE`). |
| [`dump_range.asm`](dump_range.asm) | Loop (`save`) | Self-advancing contiguous byte dumper over `[arg0..arg1]` inclusive (up to 255 B/pass) with `PASS`-byte fault detection. |
| [`sweep.asm`](sweep.asm) | Loop (`sweep`) | Self-advancing strided memory scanner (`arg0`=start, `arg1`=end, `arg2`=stride, `arg3`=`width<<8 \| ss0_gate`) that skips unmapped traps via the `PASS` byte. |

## CLI examples

Single-exec probes (zero args required):

```bash
# Check flashability (EPEE) and chip ID (CIR)
./bench/target/release/e46-mk60-tool mfg-exec-routine \
  --asm-file bench/examples/asm/flash_discriminators.asm

# Detect flash size (256 / 384 / 512 KB) + all CMFR islands
./bench/target/release/e46-mk60-tool mfg-exec-routine \
  --asm-file bench/examples/asm/flash_size_probe.asm
```

Add `--on-car` when running on a car with Gauge.S, or `--link kdcan --port <PORT>` with a K+DCAN cable.

Loop-mode examples:

```bash
# Dump 256 bytes of the vector table (0x00000000..0x000000FF) to a .bin file
./bench/target/release/e46-mk60-tool mfg-loop \
  --asm-file bench/examples/asm/dump_range.asm \
  --args 0x00000000,0x000000FF \
  --data save --out vectors.bin

# Sweep CMFR Bank 0 main registers (0x00EFFA00..0x00EFFA1E, 2-byte halfword stride)
./bench/target/release/e46-mk60-tool mfg-loop \
  --asm-file bench/examples/asm/sweep.asm \
  --args 0x00EFFA00,0x00EFFA1E,0x2,0x0 \
  --data sweep
```

## Interpreting `flash_discriminators.asm` output (24 bytes = 6 × BE `u32`)

| Offset | Field | Typical values |
|---|---|---|
| `+0x00` | `0x00EFFA0A` raw (`CMFRCTL` main Bank 0) | `0x0020` (`EPEE=1`, flashable) or `0x0000` (ROM/locked) |
| `+0x04` | `0x00EFFB0A` raw (`CMFRCTL` parity Bank 0) | `0x0020` (`EPEE=1`, flashable) or `0x0000` (ROM/locked) |
| `+0x08` | `EFFA0A` bit 5 (`EPEE`) flag | `1` = flashable, `0` = not flashable |
| `+0x0C` | `EFFB0A` bit 5 (`EPEE`) flag | `1` = flashable, `0` = not flashable |
| `+0x10` | `0x00EFFF06` raw (`CIR`) | `0xA7A2` (512 KB flash, 817.3/813.3), `0xB7A6` (256 KB flash, 862.3), `0xA8A6` (384 KB ROM/OTP, 818.3/820.3) |
| `+0x14` | `EFFF06` high-byte bit 2 flag | `1` on flashable M100/M200 (`0xA7`/`0xB7`), `0` on `0xA8` ROM/OTP |

## Interpreting `flash_size_probe.asm` output (up to 48 bytes = 12 × BE `u32`)

The routine writes `COUNT` incrementally and updates the size verdict at `+0x14` before probing the
next bank boundary. Unmapped reads take a recoverable Access Error trap that leaves the OEM mfg
session alive, so the partial readback cleanly identifies the unit:

- **256 KB unit (e.g. 862.3):** stops at `COUNT=24`, `+0x14 = 0x00000100` (256 KB).
- **384 KB unit (e.g. 818.3 / 820.3):** stops at `COUNT=32`, `+0x14 = 0x00000180` (384 KB).
- **512 KB unit (e.g. 817.3 / 813.3):** completes cleanly at `COUNT=48`, `+0x14 = 0x00000200` (512 KB),
  with Bank 1 `EFFA2A` (`+0x28`) and `EFFB2A` (`+0x2C`) populated.
