# M-CORE RAM Routine Contract (`bench/examples/asm/`)

Shared scaffold and mailbox contract used by the example routines in this directory and enforced by
`e46-mk60-tool mfg-exec-routine`, `e46-mk60-tool mfg-loop`, and the GUI's `Advanced → MFG EXEC` panel.

## Delivery and re-exec

Each routine is a position-independent M-CORE (big-endian) stub assembled by `bench/core/src/masm.rs`,
staged once over the OEM manufacturing `0xA6` K/L/K/O path, and executed at `desc+6`. The `'O'`
handler re-runs the staged descriptor in place, so the loop host drives multiple passes by re-issuing
`'O'` with no re-stage and no per-pass arg rewrite.

## Entry contract (`'O'` handler)

- `r0` = SP, `r2` = `desc+2` (the handler checks `r2 != 0` on return — leave `r2` intact), `r15` = return link.
- `r5` = `MBOX`: when mailbox setup is enabled (default), the host prepends an `r5 = MBOX` prologue
  ahead of the routine, so on entry `r5` already points at the mailbox header.
- Preserve `r0`, `r2`, and callee-saved `r8..r15` (`subi r0, 32` / `.hword 0x0078` on entry;
  `.hword 0x0068` / `addi r0, 32` before `jmp r15`), because `mfg_rx_service` on some MK60 images
  relies on `r8` across the `jsr`.
- The combined blob (`r5 = MBOX` prologue + routine) must fit in `[desc+6, MBOX)` — 312 B on 820.3
  (the tightest known MK60 layout). The host enforces the exact per-image budget before staging.

## Privilege elevation (`analysis/supervisor-escape-ss4.md`)

`mfcr r1, ss4` (opcode `0x10A1`) traps in user mode; the stock firmware's vector-5 handler matches
that exact opcode, sets `EPSR.S`, and resumes one instruction later in supervisor mode. Any other
privileged instruction executed first traps without elevation, so `mfcr r1, ss4` must be the first
privileged op.

The scaffold reads `PSR`, stores it to `MBOX+0x14` for host diagnostics, checks bit 31 (`S`), and
retries up to 3 times. Before returning, it drops back to user mode (`mfcr r1, psr` / `bclri r1, 0x1f` /
`mtcr r1, psr`) to match the firmware's own exit path.

## Fixed mailbox layout (`r5` = `MBOX`)

| Offset | Field | Dir | Notes |
|---|---|---|---|
| `+0x00` | `arg0` | in/out | General input word; for loop routines, the cursor advanced in place by the routine |
| `+0x04` | `arg1` | in | General input word (loop convention: inclusive end address) |
| `+0x08` | `arg2` | in | General input word (e.g., byte stride) |
| `+0x0C` | `arg3` | in | General input word (e.g., packed flags) |
| `+0x10` | `STATUS` | out | Byte — closed enum (`0x00` = `NOT_RUN`, `0x55` = `RAN`) |
| `+0x11` | `COUNT` | out | Byte — payload bytes written to `DATA` this pass (`0..255`; `0` = empty window, not done) |
| `+0x12` | `DONE` | out | Byte — loop stop signal (`0x00` = `CONTINUE`, `0x01` = `DONE`) |
| `+0x13` | `PASS` | in/out | Byte — fault-tolerance handshake (`1` in = SKIP request; `0x55` out = window completed) |
| `+0x14` | `PSR` | out | Word — `PSR` after elevation attempt (top byte `0x80` ⇒ `S=1`) |

The `DATA` buffer is derived in-routine: `START = MBOX + 0x18`, `END = START + 0x400` (1 KB ceiling).
Payload bytes land at `START..START+COUNT` and are read back by the host.

## `STATUS` (`MBOX+0x10`), `DONE` (`MBOX+0x12`), and `PASS` (`MBOX+0x13`)

- **`STATUS` (`+0x10`):** Host pre-clears `MBOX+0x10..0x13` before every exec. Immediately after
  confirming elevation (`PSR.S == 1`), the routine writes `0x55` (`RAN`). Any other value is treated
  as `NOT_RUN` (fail-safe abort in loop mode).
- **`DONE` (`+0x12`):** `0x00` = more passes remain; `0x01` = cursor passed `arg1`, drain `COUNT`
  and stop. Any other byte aborts as a mailbox protocol error.
- **`PASS` (`+0x13`):** An access-error trap on an unmapped address aborts the routine mid-window
  while leaving the OEM manufacturing session alive. To let a loop routine skip unmapped gaps safely:
  1. On entry, read `PASS` (`+0x13`) and immediately clear it to `0`. If the host set `PASS == 1`
     (previous pass faulted), advance `arg0` by one stride past the faulting address.
  2. Persist the cursor to `arg0` **before** each memory read (so a trap leaves `arg0` at the
     faulting address) and update `COUNT` after each read (so the host still drains the valid prefix).
  3. Write `PASS = 0x55` **only** when the window completes normally. After exec, `PASS != 0x55`
     tells the host the pass faulted (`save` policy stops cleanly; `sweep`/`none` sets `PASS = 1`
     and re-execs to step past).
