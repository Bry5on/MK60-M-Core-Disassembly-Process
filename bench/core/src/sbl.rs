//! MK60 Transient SRAM SBL (Phase 2) & Shared Resident Engine (Phase 3).
//!
//! Implements the two-stage uniform 4 KB SRAM Secondary Bootloader (`0x00400000..0x00400FFF`)
//! specified in `docs/mk60-bootloader-design.md`:
//!
//! ```text
//! 0x00400000..0x0040003F  (  64 B)  Minimal SRAM VBR (vec[0..15] -> fault catcher; FE=0/IE=0)
//! 0x00400040..0x0040023F  ( 512 B)  Bulk Data Staging Buffer (8 x 64-byte CMFR pages)
//!                                   (Also Stage 1 reloc target & atomic 512 B shadow snapshot slot)
//! 0x00400240..0x00400EFF  (3264 B)  Resident SBL Engine (Stage 2)
//! 0x00400F00..0x00400F7F  ( 128 B)  SBL State Struct + payload scratch (r6 = 0x00400F00)
//! 0x00400F80..0x00400FFF  ( 128 B)  Supervisor Stack (SP = 0x00401000)
//! ```

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Result};

use crate::bridge::{Bridge, LinkKind};
use crate::masm;
use crate::ops::{self, Event, Sink};
use crate::proto;

pub const SBL_VERSION: u16 = 0x0300;

/// Uniform 4 KB SRAM constants.
pub const SBL_BUF_SIZE: usize = 512;
pub const SBL_STAGE2_MAX: usize = 3264;

/// Explicit safety unlock tokens (must match Stage 2 assembly!).
pub const UNLOCK_SELF_TOKEN: u32 = 0x5342_4C21; // "SBL!" (second-to-last block)
pub const UNLOCK_BLK0_TOKEN: u32 = 0x424C_4B30; // "BLK0" (Block 0)
pub const UNLOCK_SHADOW_TOKEN: u32 = 0x5348_4457; // "SHDW" (recovery shadow restore)

/// Dead-quiet CAN IDs (verified collision-free on live E46 M3 PT-CAN).
pub const CAN_ID_CMD: u16 = 0x6C0;
pub const CAN_ID_RESP: u16 = 0x6C1;
pub const CAN_ID_BULK_BASE: u16 = 0x680;

/// Stage 2 opcodes (identical over K-line and CAN).
pub const CMD_PING: u8 = 0x01;
pub const CMD_SET_BAUD: u8 = 0x02;
pub const CMD_CAN_PROBE: u8 = 0x03;
pub const CMD_CRC_BLOCK: u8 = 0x04;
pub const CMD_CHECK_FF: u8 = 0x05;
pub const CMD_ERASE_BLOCK: u8 = 0x06;
pub const CMD_LOAD_BUF: u8 = 0x07;
pub const CMD_PROG_BUF: u8 = 0x08;
pub const CMD_READ_MEM: u8 = 0x09;
pub const CMD_REBOOT: u8 = 0x0A;
pub const CMD_PROG_MULTI: u8 = 0x0B;
pub const CMD_READ_SHADOW: u8 = 0x0C;
pub const CMD_PROG_SHADOW: u8 = 0x0D;
pub const CMD_CHAIN_SRAM: u8 = 0x0E;

/// Status codes returned by Stage 1 / Stage 2.
pub const ST_OK: u8 = 0x00;
pub const ST_ERR_UNKNOWN: u8 = 0x01;
pub const ST_ERR_CRC: u8 = 0x02;
pub const ST_ERR_BAD_ARG: u8 = 0x03;
pub const ST_ERR_TIMEOUT: u8 = 0x04;
pub const ST_ERR_NO_EPEE: u8 = 0x10;
pub const ST_ERR_PROTECTED: u8 = 0x11;
pub const ST_ERR_PROG: u8 = 0x12;
pub const ST_ERR_VERIFY: u8 = 0x13;
pub const ST_ERR_ERASE: u8 = 0x14;
pub const ST_ERR_SHADOW_NOT_BACKED_UP: u8 = 0x15;
pub const ST_ERR_SHADOW_RESTORE: u8 = 0x16;

/// Shadow preservation status returned as byte 4 of `ERASE_BLOCK`.
pub const SHADOW_ST_NONE: u8 = 0;
pub const SHADOW_ST_RESTORED: u8 = 1;
pub const SHADOW_ST_HW_PRESERVED: u8 = 2;

pub fn status_str(st: u8) -> &'static str {
    match st {
        ST_OK => "OK",
        ST_ERR_UNKNOWN => "ERR_UNKNOWN",
        ST_ERR_CRC => "ERR_CRC",
        ST_ERR_BAD_ARG => "ERR_BAD_ARG",
        ST_ERR_TIMEOUT => "ERR_TIMEOUT",
        ST_ERR_NO_EPEE => "ERR_NO_EPEE (mask-ROM / non-flashable)",
        ST_ERR_PROTECTED => "ERR_PROTECTED (block guard / unlock token / stl_ff_verified)",
        ST_ERR_PROG => "ERR_PROG (CMFR program margin did not converge)",
        ST_ERR_VERIFY => "ERR_VERIFY (post-program readback mismatch)",
        ST_ERR_ERASE => "ERR_ERASE (CMFR erase margin did not converge)",
        ST_ERR_SHADOW_NOT_BACKED_UP => "ERR_SHADOW_NOT_BACKED_UP (READ_SHADOW required before Block 0/8 erase)",
        ST_ERR_SHADOW_RESTORE => "ERR_SHADOW_RESTORE (shadow row restore/verify failed)",
        _ => "ERR_OTHER",
    }
}

/// Standard IEEE 802.3 CRC32 (matches Stage 2 bitwise implementation).
pub fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Lightweight 16-bit additive checksum used by Stage 1 chunk & full-image verification.
pub fn s1_sum16(data: &[u8]) -> u16 {
    let mut s: u16 = 0;
    for &b in data {
        s = s.wrapping_add(b as u16);
    }
    s
}

// ============================================================================
// Read-Only LFSR Address Discovery Stub (~156 B, runs once before Stage 1)
// ============================================================================
// Scans [arg0 .. arg1) (16 KB slice, < 1 ms << 7 ms Safety ASIC window!) for the
// unique 8-byte Safety ASIC dual-LFSR signature `1271 1661 1276 1275` (4-byte aligned
// across all 8 M-CORE MK60 dumps), decodes `lrw r2` at p-8, and writes
// `(tok_addr, fn_addr)` to MBOX+0x18..0x1F with STATUS=0x55, COUNT=8.
pub const LFSR_SCAN_STUB_ASM: &str = r#"
subi   r0, 32
subi   r0, 4
st.w   r2, (r0, 32)
.hword 0x0078               # stm r8-r15, (r0)
mov    r10, r5
addi   r10, 16              # MBOX+0x10 (STATUS/COUNT)
mov    r6, r5
addi   r6, 0x18             # DATA @ MBOX+0x18
movi   r1, 0x55
st.b   r1, (r10, 0)
ld.w   r2, (r5, 0)          # start_addr
ld.w   r3, (r5, 4)          # end_addr
movi   r8, 0                # tok_addr = 0
movi   r9, 0                # fn_addr = 0
# Build r4 = 0x12711661, r7 = 0x12761275
movi   r4, 0x12
lsli   r4, 8
movi   r1, 0x71
or     r4, r1
lsli   r4, 8
movi   r1, 0x16
or     r4, r1
lsli   r4, 8
movi   r1, 0x61
or     r4, r1               # r4 = 0x12711661
movi   r7, 0x12
lsli   r7, 8
movi   r1, 0x76
or     r7, r1
lsli   r7, 8
movi   r1, 0x12
or     r7, r1
lsli   r7, 8
movi   r1, 0x75
or     r7, r1               # r7 = 0x12761275
ls_loop:
cmphs  r2, r3
bt     ls_done
ld.w   r1, (r2, 0)
cmpne  r1, r4
bt     ls_next
ld.w   r1, (r2, 4)
cmpne  r1, r7
bt     ls_next
subi   r2, 8                # pc of lrw r2
mov    r9, r2
ld.h   r1, (r2, 0)
zextb  r1
lsli   r1, 2
addi   r2, 2
bclri  r2, 0
bclri  r2, 1
addu   r2, r1
ld.w   r8, (r2, 0)          # tok_addr
br     ls_done
ls_next:
addi   r2, 4
br     ls_loop
ls_done:
st.w   r8, (r6, 0)
st.w   r9, (r6, 4)
movi   r1, 8
st.b   r1, (r10, 1)         # COUNT = 8
.hword 0x0068               # ldm r8-r15, (r0)
ld.w   r2, (r0, 32)
addi   r0, 32
addi   r0, 4
jmp    r15
"#;

// ============================================================================
// Stage 0 Tight-SRAM Takeover Loader (<= 312 B, fits in 4 KB MBOX+0x10..0x401000)
// ============================================================================
//
// Used ONLY on tight 4 KB SRAM modules whose Level-3 `desc + 6` exceeds the
// primary 0x00400C00 window (e.g. 805.3 with `desc = 0x00400DC6`, where ~578 B
// STAGE1_ASM cannot fit in the 328 B static takeover window 0x00400EB8..0x00401000).
//
// Entry from OEM mfg mode O-exec (r5 = MBOX = 0x00400EA8):
//   MBOX+0x00..0x0F: [toucan_base, flash_size, sram_size, lfsr_tok_addr]
//
// Wire protocol over SCI1 (at current OEM mfg baud, e.g. 57,600 / 109,375):
//   1) Stage 0 sends 1-byte ready banner: '0' (0x30)
//   2) Host sends: [0x5A, s1_body[0..512], sum16_hi, sum16_lo] (515 B)
//      (Stage 0 keeps Safety ASIC alive via GPT 0x06D0 dual-LFSR + QSPI CS0 kicks)
//   3) On sum16 match: Stage 0 replies 'K' (0x4B), restores r8..r10 from MBOX
//      with live (r12=lfsr_tok, r13=lfsr_state), and jumps straight to s1_body @ 0x00400040!
//      On mismatch: replies 'E' (0x45) and loops for retry.
pub const STAGE0_ASM: &str = r#"
# Elevate to Supervisor mode & mask FE/IE permanently
mfcr   r1, ss4
mfcr   r1, psr
btsti  r1, 31
bt     s0_sup
jmp    r15
s0_sup:
bclri  r1, 4
bclri  r1, 6
mtcr   r1, psr

# Zero stack usage in Stage 0: keep MBOX pointer in r0; snapshot LFSR (tok, state) -> r12, r13
mov    r0, r5
ld.w   r1, (r0, 12)
movi   r12, 0
movi   r13, 0
cmpnei r1, 0
bf     s0_init
ld.b   r12, (r1, 0)
ld.b   r13, (r1, 2)

s0_init:
# r6 = GPT TCNT @ 0x00FF8010
bmaski r1, 9
lsli   r1, 15
ld.w   r6, (r1, 0x10)
# r7 = 0x00FFFA00 (SCI1); r3 = 0x00FFFA18 (QSPIS); r5 = 0x00FFFB00 (QSPI RX RAM); r11 = 0x00EFFF21 (CS0)
bmaski r7, 16
lsli   r7, 8
bclri  r7, 10
bclri  r7, 8
mov    r3, r7
addi   r3, 0x18
mov    r5, r7
bseti  r5, 8
mov    r10, r5
bseti  r10, 6               # 0x00FFFB40 (QSPI CMD RAM)
movi   r1, 0
st.h   r1, (r3, 4)          # SPCR2 = 0
st.b   r1, (r10, 0)         # CMD RAM[0] = 0
bmaski r11, 16
lsli   r11, 8
bclri  r11, 20
addi   r11, 0x20
addi   r11, 1               # 0x00EFFF21 (CS0 GPIO)
# SCI1 SCC1R1 = 0x000C (TX+RX polling), drain RX
movi   r1, 0x0C
st.h   r1, (r7, 10)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)

# Send ready byte '0' (0x30); mismatch retries jump to s0_send with r1='E' (0x45)
movi   r1, 0x30
s0_send:
bsr    s0_tx

# Receive [0x5A, s1_body[0..512], sum16_hi, sum16_lo]
s0_loop:
bsr    s0_rx
movi   r2, 0x5A
cmpne  r1, r2
bt     s0_loop
bgeni  r4, 22
bseti  r4, 6                # dst = 0x00400040
bgeni  r9, 9                # 512 bytes
movi   r8, 0                # sum16
s0_rx_d:
bsr    s0_rx
st.b   r1, (r4, 0)
addu   r8, r1
addi   r4, 1
subi   r9, 1
cmpnei r9, 0
bt     s0_rx_d
bsr    s0_rx
mov    r2, r1
lsli   r2, 8
bsr    s0_rx
or     r2, r1
zexth  r8
cmpne  r8, r2
bf     s0_ok
movi   r1, 0x45             # 'E'
br     s0_send
s0_ok:
movi   r1, 0x4B             # 'K'
bsr    s0_tx
ld.w   r8, (r0, 0)          # toucan_base
ld.w   r9, (r0, 4)          # flash_size
ld.w   r10, (r0, 8)         # sram_size
bclri  r4, 9                # 0x00400240 -> 0x00400040 (s1_body!)
jmp    r4                   # -> s1_body @ 0x00400040 (r12/r13 live!)

# s0_tx (leaf, zero stack): ~0.7 ms turnaround + sends 1 byte in r1, drains half-duplex echo.
s0_tx:
mov    r10, r1
bgeni  r14, 12
s0_ta:
subi   r14, 1
cmpnei r14, 0
bt     s0_ta
s0_tx_w1:
ld.h   r1, (r7, 12)
btsti  r1, 8
bf     s0_tx_w1
st.h   r10, (r7, 14)
s0_tx_w2:
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     s0_tx_w2
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
jmp    r15

# s0_rx (leaf, zero stack, preserves r2): kicks Safety ASIC every 6.976 ms while polling RDRF -> r1.
s0_rx:
bmaski r10, 9
lsli   r10, 15
ld.w   r10, (r10, 0x10)
mov    r1, r10
subu   r1, r6
zexth  r1
movi   r14, 0x6D
lsli   r14, 4
cmphs  r1, r14
bf     s0_rx_poll
mov    r6, r10
# Advance dual-LFSR (r12=tok, r13=state) without touching r2
movi   r1, 0x77
mov    r10, r12
and    r10, r1
lsli   r10, 1
mov    r14, r12
lsri   r14, 1
xor    r14, r12
btsti  r14, 6
bf     s0_lf1
bseti  r10, 4
s0_lf1:
mov    r1, r13
lsri   r1, 4
xor    r1, r14
btsti  r1, 0
bf     s0_lf2
bseti  r10, 0
s0_lf2:
bclri  r13, 4
btsti  r12, 3
bf     s0_lf3
bseti  r13, 4
s0_lf3:
mov    r12, r10
# 2-byte QSPI CS0 kick (r3=0xFFFA18, r5=0xFFFB00, r11=0xEFFF21)
mov    r10, r5
addi   r10, 32
ld.b   r1, (r11, 0)
bclri  r1, 0
st.b   r1, (r11, 0)
movi   r14, 0
s0_ka_tx:
movi   r1, 0
st.b   r1, (r3, 7)
cmpnei r14, 0
bf     s0_ka_b0
mov    r1, r12
s0_ka_b0:
st.h   r1, (r10, 0)
ld.h   r1, (r3, 2)
bseti  r1, 15
st.h   r1, (r3, 2)
s0_ka_w:
ld.b   r1, (r3, 7)
btsti  r1, 7
bf     s0_ka_w
ld.h   r1, (r3, 2)
bclri  r1, 15
st.h   r1, (r3, 2)
ld.h   r1, (r5, 0)
addi   r14, 1
cmplti r14, 2
bt     s0_ka_tx
ld.b   r1, (r11, 0)
bseti  r1, 0
st.b   r1, (r11, 0)
s0_rx_poll:
ld.h   r1, (r7, 12)
btsti  r1, 6
bf     s0_rx
ld.h   r1, (r7, 14)
zextb  r1
jmp    r15
"#;

// ============================================================================
// Stage 1 Takeover Loader (<= 672 B, self-relocates to 0x00400100, body <= 512 B)
// ============================================================================
//
// Entry from OEM mfg mode O-exec (r5 = MBOX):
//   MBOX+0x00 (arg0): toucan_base   (0x00FFFC80 or 0x007FFC80)
//   MBOX+0x04 (arg1): flash_size    (0x00040000 or 0x00080000)
//   MBOX+0x08 (arg2): sram_size     (0x00001000 or 0x00001800)
//   MBOX+0x0C (arg3): lfsr_tok_addr (discovered by LFSR_SCAN_STUB_ASM)
//
// Wire protocol over SCI1 (at current negotiated baud, e.g. 109,375):
//   1) Stage 1 sends ready banner: [0xA5, 'S', '1']
//   2) Host sends chunks until full Stage 2 uploaded (dst starts at 0x00400300):
//        Chunk: [0x5A, chunk_len_lo, chunk_len_hi, data[0..chunk_len], sum16_hi, sum16_lo]
//        (sum16 = wrapping sum of data bytes; chunk_len <= 256)
//        - If chunk_len > 0: Stage 1 writes data to dst; if sum16 matches, advances dst += chunk_len
//          and replies [0xA5, 0x00]; on mismatch replies [0xA5, 0x02] without advancing dst (retry!).
//        - If chunk_len == 0: finalizer! Host follows with [exp_img_sum16_hi, exp_img_sum16_lo] (2 B);
//          Stage 1 sums all written bytes [0x00400300..dst); if match replies [0xA5, 0x00] and
//          jumps to 0x00400300 (Stage 2)! On mismatch resets dst=0x00400300 and replies [0xA5, 0x02].
pub const STAGE1_ASM: &str = r#"
# Elevate to Supervisor mode & mask FE/IE permanently
mfcr   r1, ss4
mfcr   r1, psr
btsti  r1, 31
bt     s1_sup
jmp    r15
s1_sup:
bclri  r1, 4
bclri  r1, 6
mtcr   r1, psr

# Load args & capture live Safety ASIC (tok, state) BEFORE touching SRAM!
ld.w   r8, (r5, 0)          # toucan_base
ld.w   r9, (r5, 4)          # flash_size
ld.w   r10, (r5, 8)         # sram_size
ld.w   r11, (r5, 12)        # lfsr_tok_addr
movi   r12, 0
movi   r13, 0
cmpnei r11, 0
bf     s1_reloc
ld.b   r12, (r11, 0)        # lfsr_tok
ld.b   r13, (r11, 2)        # lfsr_state

# ---- Self-relocate s1_body..end (<= 512 B) straight to 0x00400040 (halfword copy: 2-byte aligned ALWAYS!) ----
s1_reloc:
bsr    s1_pc
s1_pc:
mov    r2, r15              # +0  runtime s1_pc
addi   r2, 28               # +2  src = s1_body (+28)
bgeni  r3, 22               # +4  0x00400000
bseti  r3, 6                # +6  dst = 0x00400040
mov    r4, r3               # +8  save 0x00400040
bgeni  r7, 8                # +10 256 halfwords = 512 B (fits 0x00400040..0x0040023F!)
s1_cp:
ld.h   r1, (r2, 0)          # +12
st.h   r1, (r3, 0)          # +14
addi   r2, 2                # +16
addi   r3, 2                # +18
subi   r7, 1                # +20
cmpnei r7, 0                # +22
bt     s1_cp                # +24
jmp    r4                   # +26 -> 0x00400040 (s1_body!)

s1_body:                    # +28 (now executing at 0x00400040!)
bgeni  r0, 22
bseti  r0, 12               # SP = 0x00401000

# Zero 0x00400000..0x0040003F and 0x00400240..0x00400FFF (full 4 KB SRAM parity!)
bgeni  r2, 22
movi   r1, 0
movi   r3, 16
s1_z0:
st.w   r1, (r2, 0)
addi   r2, 4
subi   r3, 1
cmpnei r3, 0
bt     s1_z0
bgeni  r2, 22
bseti  r2, 9
bseti  r2, 6                # 0x00400240
s1_z1:
st.w   r1, (r2, 0)
addi   r2, 4
cmpne  r2, r0               # r0 == 0x00401000!
bt     s1_z1

# VBR = 0x00400000, State Struct @ r6 = 0x00400F00
bgeni  r1, 22
mtcr   r1, vbr
bgeni  r6, 22
movi   r1, 0x0F
lsli   r1, 8
or     r6, r1
st.b   r12, (r6, 0)
st.b   r13, (r6, 1)
st.w   r8, (r6, 4)
st.w   r9, (r6, 8)
st.w   r10, (r6, 12)
bmaski r1, 9
lsli   r1, 15
ld.w   r1, (r1, 0x10)
st.w   r1, (r6, 20)         # last_kick_tcnt

# r7 = 0x00FFFA00 (SCI1); set SCC1R1 = 0x000C, drain RX
bmaski r7, 16
lsli   r7, 8
movi   r1, 5
lsli   r1, 8
subu   r7, r1
movi   r1, 0x0C
st.h   r1, (r7, 10)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)

# Send 3-byte ready banner: [0xA5, 'S', '1']
movi   r1, 0x53             # 'S'
bsr    s1_rep               # sends [0xA5, 'S']
movi   r1, 0x31             # '1'
bsr    s1_tx

# r8 = base (0x00400240), r9 = cur dst (starts at 0x00400240)
bgeni  r8, 22
bseti  r8, 9
bseti  r8, 6                # r8 = 0x00400240
s1_reset_dst:
mov    r9, r8

# ---- Stage 1 Sequential Chunk Loader ----
s1_loop:
bsr    s1_rx
movi   r2, 0x5A
cmpne  r1, r2
bt     s1_loop
# Read chunk_len (u16 LE) -> r11
bsr    s1_rx
mov    r11, r1
bsr    s1_rx
lsli   r1, 8
or     r11, r1
cmpnei r11, 0
bf     s1_exec

# Bound dst + chunk_len <= 0x00400F00 (r6)
mov    r4, r9               # write ptr
mov    r2, r9
addu   r2, r11
cmphs  r6, r2
bf     s1_bad
movi   r10, 0               # sum16 of chunk data
s1_rx_d:
bsr    s1_rx
st.b   r1, (r4, 0)
addu   r10, r1
addi   r4, 1
subi   r11, 1
cmpnei r11, 0
bt     s1_rx_d
bsr    s1_rx_u16be          # r2 = exp_sum16
zexth  r10
cmpne  r10, r2
bt     s1_bad
mov    r9, r4               # commit dst += chunk_len!
movi   r1, 0
bsr    s1_rep
br     s1_loop

# Finalizer (chunk_len == 0): read 2-byte BE exp_img_sum16, sum [0x00400300..r9), verify & jump!
s1_exec:
bsr    s1_rx_u16be          # r2 = exp_img_sum16
mov    r4, r8
movi   r10, 0
s1_fsum:
cmphs  r4, r9
bt     s1_fdone
ld.b   r1, (r4, 0)
addu   r10, r1
addi   r4, 1
br     s1_fsum
s1_fdone:
zexth  r10
cmpne  r10, r2
bt     s1_fbad
movi   r1, 0
bsr    s1_rep
jmp    r8                   # JUMP TO STAGE 2 @ 0x00400300!

s1_fbad:
mov    r9, r8
s1_bad:
movi   r1, 2
bsr    s1_rep
br     s1_loop

s1_rx_u16be:
subi   r0, 4
st.w   r15, (r0, 0)
bsr    s1_rx
mov    r2, r1
lsli   r2, 8
bsr    s1_rx
or     r2, r1
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

# s1_rep: sends [0xA5, r1] after ~0.7 ms K-line half-duplex turnaround delay.
s1_rep:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r1, (r0, 4)
bgeni  r14, 12              # ~0.7 ms turnaround (prevents stop-bit collision at 9600 baud!)
s1_ta:
subi   r14, 1
cmpnei r14, 0
bt     s1_ta
movi   r1, 0x52
lsli   r1, 1
addi   r1, 1                # 0xA5
bsr    s1_tx
ld.w   r1, (r0, 4)
bsr    s1_tx
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

s1_rx:
subi   r0, 4
st.w   r15, (r0, 0)
s1_rx_w:
bsr    s1_kick_due
ld.h   r1, (r7, 12)
btsti  r1, 6
bf     s1_rx_w
ld.h   r1, (r7, 14)
zextb  r1
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

s1_tx:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
mov    r2, r1
s1_tx_w1:
bsr    s1_kick_due
ld.h   r1, (r7, 12)
btsti  r1, 8
bf     s1_tx_w1
st.h   r2, (r7, 14)
s1_tx_w2:
bsr    s1_kick_due
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     s1_tx_w2
movi   r2, 32
s1_tx_ec:
ld.h   r1, (r7, 12)
btsti  r1, 6
bt     s1_tx_dr
subi   r2, 1
cmpnei r2, 0
bt     s1_tx_ec
br     s1_tx_dn
s1_tx_dr:
ld.h   r1, (r7, 14)
s1_tx_dn:
ld.w   r2, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

# s1_kick_due: GPT 0x06D0 (6.976 ms) Safety ASIC LFSR + QSPI CS0 kick. Clobbers r1 only.
s1_kick_due:
subi   r0, 24
.hword 0x007A
bmaski r10, 9
lsli   r10, 15
ld.w   r11, (r10, 0x10)
mov    r1, r11
ld.w   r12, (r6, 20)
subu   r1, r12
zexth  r1
movi   r12, 0x6D
lsli   r12, 4
cmphs  r1, r12
bf     s1_kd_ret
st.w   r11, (r6, 20)
ld.w   r1, (r6, 16)
addi   r1, 1
st.w   r1, (r6, 16)
ld.b   r11, (r6, 0)
ld.b   r12, (r6, 1)
movi   r1, 0x77
mov    r13, r11
and    r13, r1
lsli   r13, 1
mov    r15, r11
lsri   r15, 1
xor    r15, r11
mov    r14, r15
lsri   r14, 2
movi   r1, 0x10
and    r14, r1
or     r13, r14
mov    r14, r12
lsri   r14, 4
xor    r14, r15
movi   r1, 1
and    r14, r1
or     r13, r14
bclri  r12, 4
btsti  r11, 3
bf     s1_ka_st
bseti  r12, 4
s1_ka_st:
st.b   r13, (r6, 0)
st.b   r12, (r6, 1)
bmaski r11, 16
lsli   r11, 8
mov    r12, r11
bclri  r12, 20
addi   r12, 0x20
addi   r12, 1
movi   r1, 4
lsli   r1, 8
subu   r11, r1
mov    r10, r11
movi   r1, 0x74
lsli   r1, 1
subu   r10, r1
movi   r1, 0
st.h   r1, (r10, 4)
mov    r14, r11
addi   r14, 32
mov    r15, r14
addi   r15, 32
st.b   r1, (r15, 0)
ld.b   r1, (r12, 0)
bclri  r1, 0
st.b   r1, (r12, 0)
movi   r15, 0
s1_ka_tx:
movi   r1, 0
st.b   r1, (r10, 7)
cmpnei r15, 0
bf     s1_ka_b0
mov    r1, r13
s1_ka_b0:
st.h   r1, (r14, 0)
ld.h   r1, (r10, 2)
bseti  r1, 15
st.h   r1, (r10, 2)
s1_ka_w:
ld.b   r1, (r10, 7)
btsti  r1, 7
bf     s1_ka_w
ld.h   r1, (r10, 2)
bclri  r1, 15
st.h   r1, (r10, 2)
ld.h   r1, (r11, 0)
addi   r15, 1
cmplti r15, 2
bt     s1_ka_tx
ld.b   r1, (r12, 0)
bseti  r1, 0
st.b   r1, (r12, 0)
s1_kd_ret:
.hword 0x006A
addi   r0, 24
jmp    r15
mov    r1, r1               # pad to 512 B exact so 256-halfword self-reloc never reads past uploaded image
"#;

// ============================================================================
// Stage 2 Resident SBL Engine (<= 3264 B, executes at 0x00400240..0x00400EFF)
// ============================================================================
// Minimal SRAM VBR:    0x00400000..0x0040003F (  64 B = vec[0..15], FE=0/IE=0)
// Bulk staging buffer: 0x00400040..0x0040023F ( 512 B = 8 x 64 B CMFR pages / 512 B shadow snapshot)
// State Struct @ r6:   0x00400F00..0x00400F7F ( 128 B; +0x03 flags: b0=stl_ff, b1..4=shadow_read)
// Supervisor Stack:    0x00400F80..0x00400FFF ( 128 B; SP = 0x00401000)
pub const STAGE2_ASM: &str = r#"
# ---- Entry @ 0x00400240 ----
bgeni  r0, 22
bseti  r0, 12               # SP = 0x00401000
bgeni  r6, 22
movi   r1, 0x0F
lsli   r1, 8
or     r6, r1               # r6 = 0x00400F00
bmaski r7, 16
lsli   r7, 8
movi   r1, 5
lsli   r1, 8
subu   r7, r1               # r7 = 0x00FFFA00 (SCI1)
movi   r1, 0
st.b   r1, (r6, 3)          # clear flags (b0=stl_ff, b1..4=shadow_read, b5=raw_par, b6=sie_mode)

# Ensure 28.000 MHz before any CMFR HV ops (if chained from a 14 MHz SYNCR.RFD0=1 session, switch RFD0=0)
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # 0x00EFFF00
ld.h   r3, (r2, 0x18)       # SYNCR
btsti  r3, 8                # RFD0 == 1?
bf     s2_clk_ok
bclri  r3, 8                # RFD0 = 0 -> 28.000 MHz (PLL already locked at MFD=2!)
bseti  r3, 6                # DISCLK = 1
st.h   r3, (r2, 0x18)
s2_clk_ok:

# Zero 0x00400040..0x0040023F (512 B staging buffer — wipes Stage 1 cleanly!)
bgeni  r2, 22
bseti  r2, 6                # 0x00400040
bgeni  r3, 7                # 128 words = 512 B
s2_zbuf:
st.w   r1, (r2, 0)
addi   r2, 4
subi   r3, 1
cmpnei r3, 0
bt     s2_zbuf

# Install SRAM VBR fault catcher: vec[0..15] @ 0x00400000 -> s2_fault_handler
bsr    s2_get_fh
s2_fault_handler:
bgeni  r6, 22
movi   r1, 0x0F
lsli   r1, 8
or     r6, r1
bmaski r7, 16
lsli   r7, 8
movi   r1, 5
lsli   r1, 8
subu   r7, r1
mfcr   r1, epc
st.w   r1, (r6, 0x18)
mfcr   r1, epsr
st.w   r1, (r6, 0x1C)
ld.w   r1, (r6, 0x20)
mtcr   r1, epc
bgeni  r1, 31
mtcr   r1, epsr
bgeni  r0, 22
bseti  r0, 12
.hword 0x0002               # rte -> s2_cmd_loop!

s2_get_fh:
mov    r2, r15
bgeni  r3, 22
movi   r4, 16
s2_fill_vbr:
st.w   r2, (r3, 0)
addi   r3, 4
subi   r4, 1
cmpnei r4, 0
bt     s2_fill_vbr
bgeni  r1, 22
mtcr   r1, vbr
br     s2_init_cl

# ==================== 0x01 PING ====================
cmd_ping:
bsr    set_r4_pay
movi   r1, 3
lsli   r1, 8                # 0x0300
st.h   r1, (r4, 0)
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # 0x00EFFF00
ld.h   r1, (r2, 6)          # CIR @ 0x00EFFF06
st.h   r1, (r4, 2)
ld.w   r1, (r6, 8)
lsri   r1, 10
st.h   r1, (r4, 4)          # flash_kb
ld.w   r1, (r6, 12)
lsri   r1, 10
st.h   r1, (r4, 6)          # sram_kb
movi   r1, 0
bsr    load_cmfr_r3         # 0x00EFFA00
ld.w   r1, (r3, 8)
lsri   r1, 5
movi   r3, 1
and    r1, r3
st.b   r1, (r4, 8)          # epee
ld.b   r1, (r6, 2)
st.b   r1, (r4, 9)          # transport
ld.w   r1, (r6, 16)         # asic_kicks
st.h   r1, (r4, 12)
lsri   r1, 16
st.h   r1, (r4, 10)
ld.w   r1, (r6, 24)         # fault_pc
st.h   r1, (r4, 16)
lsri   r1, 16
st.h   r1, (r4, 14)
movi   r3, 18
br     s2_reply_ok

# ==================== 0x02 SET_BAUD ====================
cmd_set_baud:
cmpnei r9, 2
bt     s2_bad_arg
ld.b   r10, (r4, 0)
lsli   r10, 8
ld.b   r1, (r4, 1)
or     r10, r1
cmpnei r10, 0
bf     s2_bad_arg
ld.h   r11, (r7, 8)
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
sb_tc:
bsr    kick_asic_due
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     sb_tc
st.h   r10, (r7, 8)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
bmaski r2, 9
lsli   r2, 15
ld.w   r12, (r2, 0x10)
movi   r13, 0x61
lsli   r13, 9               # ~198 ms
sb_wait:
bsr    kick_asic_due
ld.h   r1, (r7, 12)
btsti  r1, 6
bt     sb_got
ld.w   r1, (r2, 0x10)
subu   r1, r12
zexth  r1
cmphs  r1, r13
bf     sb_wait
sb_rev:
st.h   r11, (r7, 8)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
br     s2_cmd_loop
sb_got:
ld.h   r1, (r7, 14)
zextb  r1
movi   r3, 0x55
cmpne  r1, r3
bt     sb_rev
movi   r1, 0x55
lsli   r1, 1                # 0xAA
bsr    sci_tx_byte
br     s2_cmd_loop

# ==================== 0x03 CAN_PROBE ====================
cmd_can_probe:
cmpnei r9, 2
bt     s2_bad_arg
ld.b   r10, (r4, 0)
lsli   r10, 8
ld.b   r1, (r4, 1)
or     r10, r1
movi   r1, 125
lsli   r1, 1                # 250 ms cap
cmphs  r1, r10
bt     cp_tok
mov    r10, r1
cp_tok:
lsli   r10, 8               # ~ms * 256 ticks
bsr    can_init_500k
# Send 0x6C1 probe ['P','R','O','B'] (4 B)
bsr    set_r4_pay
movi   r1, 0x50
st.b   r1, (r4, 0)
movi   r1, 0x52
st.b   r1, (r4, 1)
movi   r1, 0x4F
st.b   r1, (r4, 2)
movi   r1, 0x42
st.b   r1, (r4, 3)
movi   r3, 4
bsr    can_tx_6c1
cmpnei r1, 0
bt     cp_fail
movi   r1, 0x6C
lsli   r1, 9
bsr    can_arm_mb15
bmaski r2, 9
lsli   r2, 15
ld.w   r12, (r2, 0x10)
cp_wait:
bsr    kick_asic_due
bsr    can_poll_mb15
cmpnei r1, 0
bt     cp_got
ld.w   r1, (r2, 0x10)
subu   r1, r12
zexth  r1
cmphs  r1, r10
bf     cp_wait
cp_fail:
movi   r1, 0
st.b   r1, (r6, 2)
st.b   r1, (r4, 0)
movi   r3, 1
br     s2_reply_ok
cp_got:
ld.b   r1, (r4, 0)
movi   r3, 0x41
cmpne  r1, r3
bt     cp_wait
ld.b   r1, (r4, 1)
movi   r3, 0x43
cmpne  r1, r3
bt     cp_wait
ld.b   r1, (r4, 2)
movi   r3, 0x4B
cmpne  r1, r3
bt     cp_wait
movi   r1, 1
st.b   r1, (r6, 2)
st.b   r1, (r4, 0)
movi   r3, 1
br     s2_reply_ok

# ==================== 0x04 CRC_BLOCK ====================
cmd_crc_block:
cmpnei r9, 1
bt     s2_bad_arg
ld.b   r3, (r4, 0)
ld.w   r1, (r6, 8)
lsri   r1, 15
cmphs  r3, r1
bt     s2_bad_arg
lsli   r3, 15
mov    r5, r3
bseti  r5, 20
bgeni  r9, 14               # 16,384 halfwords
movi   r10, 0
not    r10
movi   r11, 0
bsr    load_crc32_poly
cb_loop:
bsr    kick_asic_due
ld.h   r13, (r3, 0)
mov    r1, r13
lsri   r1, 8
bsr    crc32_step
mov    r1, r13
zextb  r1
bsr    crc32_step
mov    r1, r13
bsr    par16
ld.h   r2, (r5, 0)
movi   r14, 1
and    r2, r14
cmpne  r1, r2
bf     cb_pok
addi   r11, 1
cb_pok:
addi   r3, 2
addi   r5, 2
subi   r9, 1
cmpnei r9, 0
bt     cb_loop
not    r10
bsr    set_r4_pay
st.w   r10, (r4, 0)
st.w   r11, (r4, 4)
movi   r3, 8
br     s2_reply_ok

# ==================== 0x05 CHECK_FF ====================
cmd_check_ff:
cmpnei r9, 1
bt     s2_bad_arg
ld.b   r8, (r4, 0)          # save block_idx for stl_ff_verified latch
mov    r3, r8
ld.w   r1, (r6, 8)
lsri   r1, 15
cmphs  r3, r1
bt     s2_bad_arg
lsli   r3, 15
mov    r5, r3
bseti  r5, 20
bgeni  r9, 14
movi   r10, 0
bmaski r11, 16
cf_loop:
bsr    kick_asic_due
ld.h   r1, (r3, 0)
cmpne  r1, r11
bt     cf_found
ld.h   r1, (r5, 0)
movi   r2, 1
and    r1, r2
cmpnei r1, 1
bt     cf_found
addi   r3, 2
addi   r5, 2
addi   r10, 2
subi   r9, 1
cmpnei r9, 0
bt     cf_loop
movi   r10, 0
not    r10
cf_found:
# Latch stl_ff_verified (r6+3 bit 0) if block_idx == second_to_last
ld.w   r1, (r6, 8)
lsri   r1, 15
subi   r1, 2
cmpne  r8, r1
bt     cf_rep
ld.b   r1, (r6, 3)
bclri  r1, 0
mov    r2, r10
not    r2
cmpnei r2, 0
bt     cf_stf
bseti  r1, 0
cf_stf:
st.b   r1, (r6, 3)
cf_rep:
bsr    set_r4_pay
st.w   r10, (r4, 0)
movi   r3, 4
br     s2_reply_ok

# ==================== 0x07 LOAD_BUF ====================
cmd_load_buf:
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     lb_can
ld.w   r10, (r6, 0x2C)      # off
ld.w   r11, (r6, 0x28)      # data_len
br     lb_crc
lb_can:
cmpnei r9, 4
bt     s2_bad_arg
ld.b   r10, (r4, 0)
ld.b   r1, (r4, 1)
lsli   r1, 8
or     r10, r1
ld.b   r11, (r4, 2)
ld.b   r1, (r4, 3)
lsli   r1, 8
or     r11, r1
mov    r1, r10
addu   r1, r11
bgeni  r2, 9                # 512 = SBL_BUF_SIZE
cmphs  r2, r1
bf     s2_bad_arg
cmpnei r11, 0
bf     lb_crc
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
bgeni  r3, 22
bseti  r3, 6                # 0x00400040
addu   r3, r10
mov    r5, r3
addu   r5, r11
movi   r12, 0x68
lsli   r12, 9               # 0x680 << 5
lb_can_next:
cmphs  r3, r5
bt     lb_crc
mov    r1, r12
bsr    can_arm_mb15
bmaski r2, 9
lsli   r2, 15
ld.w   r13, (r2, 0x10)
movi   r14, 0x61
lsli   r14, 9
lb_can_w:
bsr    kick_asic_due
bsr    can_poll_mb15
cmpnei r1, 0
bt     lb_can_got
ld.w   r1, (r2, 0x10)
subu   r1, r13
zexth  r1
cmphs  r1, r14
bf     lb_can_w
movi   r2, 4
br     s2_reply_err
lb_can_got:
bsr    set_r4_pay
movi   r14, 8
lb_can_cp:
cmphs  r3, r5
bt     lb_can_adv
ld.b   r1, (r4, 0)
st.b   r1, (r3, 0)
addi   r4, 1
addi   r3, 1
subi   r14, 1
cmpnei r14, 0
bt     lb_can_cp
lb_can_adv:
addi   r12, 32
bclri  r12, 10
br     lb_can_next
lb_crc:
bgeni  r3, 22
bseti  r3, 6                # 0x00400040
addu   r3, r10
mov    r5, r11
bsr    crc32_buf
bsr    set_r4_pay
st.w   r10, (r4, 0)
movi   r3, 4
br     s2_reply_ok

# ==================== 0x09 READ_MEM ====================
cmd_read_mem:
cmpnei r9, 6
bt     s2_bad_arg
bsr    read_be32_r4
mov    r3, r1
ld.b   r5, (r4, 4)
lsli   r5, 8
ld.b   r1, (r4, 5)
or     r5, r1
bgeni  r1, 8                # 256
cmphs  r1, r5
bf     s2_bad_arg
bgeni  r4, 22
bseti  r4, 6                # 0x00400040
mov    r10, r4
mov    r11, r5
mov    r1, r3
or     r1, r5
btsti  r1, 0
bt     rm_byte
rm_hw:
cmpnei r11, 0
bf     rm_done
ld.h   r1, (r3, 0)
st.h   r1, (r10, 0)
addi   r3, 2
addi   r10, 2
subi   r11, 2
br     rm_hw
rm_byte:
cmpnei r11, 0
bf     rm_done
ld.b   r1, (r3, 0)
st.b   r1, (r10, 0)
addi   r3, 1
addi   r10, 1
subi   r11, 1
br     rm_byte
rm_done:
mov    r3, r5
br     s2_reply_ok

# ==================== 0x0C READ_SHADOW ====================
# Payload (6 B): bank_idx(1), which(1: 0=main,1=par), off_be(2), len_be(2) (even, len<=128, off+len<=256)
cmd_read_shadow:
cmpnei r9, 6
bt     s2_bad_arg
ld.b   r8, (r4, 0)          # bank_idx (0 or 1)
ld.w   r1, (r6, 8)
lsri   r1, 18               # num_banks (1 or 2)
cmphs  r8, r1
bt     s2_bad_arg
ld.b   r9, (r4, 1)          # which (0=main, 1=par)
cmplti r9, 2
bf     s2_bad_arg
ld.b   r10, (r4, 2)
lsli   r10, 8
ld.b   r1, (r4, 3)
or     r10, r1              # off
ld.b   r11, (r4, 4)
lsli   r11, 8
ld.b   r1, (r4, 5)
or     r11, r1              # len
mov    r1, r10
or     r1, r11
btsti  r1, 0
bt     s2_bad_arg
bgeni  r1, 7                # 128
cmphs  r1, r11
bf     s2_bad_arg
mov    r12, r10
addu   r12, r11             # end = off + len
bgeni  r1, 8                # 256
cmphs  r1, r12
bf     s2_bad_arg
mov    r1, r8
bsr    load_cmfr_r3
cmpnei r9, 0
bf     rsh_m
movi   r1, 1
lsli   r1, 8
addu   r3, r1               # 0x00EFFB00 / 0x00EFFB20
rsh_m:
mov    r2, r8
lsli   r2, 18               # bank_base
cmpnei r9, 0
bf     rsh_ma
bseti  r2, 20
rsh_ma:
addu   r2, r10              # src = array_base + off
bgeni  r4, 22
bseti  r4, 6                # 0x00400040
mov    r13, r4
mov    r14, r11
movi   r1, 8
st.b   r1, (r3, 0)          # SIE = 1
rsh_cp:
cmpnei r14, 0
bf     rsh_done
ld.h   r1, (r2, 0)
st.h   r1, (r13, 0)
addi   r2, 2
addi   r13, 2
subi   r14, 2
br     rsh_cp
rsh_done:
movi   r1, 0
st.b   r1, (r3, 0)          # SIE = 0 immediately
bgeni  r1, 8
cmpne  r12, r1              # if off + len == 256, latch shadow_read bit!
bt     rsh_rep
mov    r2, r8
lsli   r2, 1
addu   r2, r9
addi   r2, 1                # bit = 1 + bank*2 + which
bgenr  r1, r2
ld.b   r2, (r6, 3)
or     r2, r1
st.b   r2, (r6, 3)
rsh_rep:
mov    r3, r11
br     s2_reply_ok

# ==================== 0x0A REBOOT ====================
cmd_reboot:
cmpnei r9, 1
bt     s2_bad_arg
ld.b   r10, (r4, 0)
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
rb_tc:
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     rb_tc
movi   r1, 0
st.h   r1, (r7, 10)
movi   r1, 4
st.h   r1, (r7, 8)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
cmpnei r10, 0
bt     rb_sbl
# Pristine handoff to vec[0]: restore GPT, VBR=0, and SYNCR RFD=1 (matches Layer 2 rbl_chain_boot!)
bmaski r3, 9
lsli   r3, 15
addi   r3, 32
movi   r1, 0
st.h   r1, (r3, 18)         # 0x00FF8032 = 0 (GPT TEN = 0)
st.b   r1, (r3, 15)         # 0x00FF802F = 0
mtcr   r1, vbr              # VBR = 0
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # 0x00EFFF00
ld.h   r1, (r2, 0x18)
bseti  r1, 8                # SYNCR RFD = 1
st.h   r1, (r2, 0x18)
movi   r1, 0
ld.w   r2, (r1, 0)
jmp    r2
rb_sbl:
ld.w   r2, (r6, 8)
bgeni  r1, 16
subu   r2, r1
jmp    r2

# ==================== SHARED HELPERS ====================

sci_rx_byte:
subi   r0, 4
st.w   r15, (r0, 0)
srx_w:
bsr    kick_asic_due
ld.h   r1, (r7, 12)
btsti  r1, 6
bf     srx_w
ld.h   r1, (r7, 14)
zextb  r1
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

sci_tx_byte:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
mov    r2, r1
stx_w1:
bsr    kick_asic_due
ld.h   r1, (r7, 12)
btsti  r1, 8
bf     stx_w1
st.h   r2, (r7, 14)
stx_w2:
bsr    kick_asic_due
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     stx_w2
movi   r2, 64
stx_ec:
ld.h   r1, (r7, 12)
btsti  r1, 6
bt     stx_dr
subi   r2, 1
cmpnei r2, 0
bt     stx_ec
br     stx_dn
stx_dr:
ld.h   r1, (r7, 14)
stx_dn:
ld.w   r2, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

crc16_upd:
subi   r0, 12
st.w   r1, (r0, 0)
st.w   r2, (r0, 4)
st.w   r3, (r0, 8)
lsli   r1, 8
xor    r10, r1
movi   r2, 8
movi   r3, 0x10
lsli   r3, 8
addi   r3, 32
addi   r3, 1
c16_l:
btsti  r10, 15
lsli   r10, 1
bf     c16_n
xor    r10, r3
c16_n:
subi   r2, 1
cmpnei r2, 0
bt     c16_l
zexth  r10
ld.w   r3, (r0, 8)
ld.w   r2, (r0, 4)
ld.w   r1, (r0, 0)
addi   r0, 12
jmp    r15

# ---- TouCAN Low-Level ----
can_init_500k:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r3, (r0, 4)
ld.w   r3, (r6, 4)
movi   r1, 0x50
lsli   r1, 8
st.h   r1, (r3, 0)
ci_frz:
bsr    kick_asic_due
ld.h   r1, (r3, 0)
btsti  r1, 11
bf     ci_frz
movi   r1, 0x12
st.b   r1, (r3, 7)
movi   r1, 0x03
st.b   r1, (r3, 8)
movi   r1, 0x24
st.b   r1, (r3, 9)
# Exact-match 11-bit standard ID on RX15MASK (+0x18 = 0xFFE0, +0x1A = 0x0000) — MUST be 16-bit st.h!
bmaski r1, 11
lsli   r1, 5                # 0xFFE0 (11-bit standard ID bits 15..5 only)
st.h   r1, (r3, 0x18)
movi   r1, 0
st.h   r1, (r3, 0x1A)
mov    r2, r3
bgeni  r1, 7
addu   r2, r1
movi   r1, 0
movi   r14, 16
ci_mb:
st.h   r1, (r2, 0)
addi   r2, 16
subi   r14, 1
cmpnei r14, 0
bt     ci_mb
mov    r2, r3
addi   r2, 32
st.h   r1, (r2, 4)          # IFLAG = 0
movi   r1, 0x40
lsli   r1, 8
st.h   r1, (r3, 0)
ci_rdy:
bsr    kick_asic_due
ld.h   r1, (r3, 0)
btsti  r1, 11
bt     ci_rdy
ld.w   r3, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

# can_tx_6c1: sends r3 bytes (1..8) from r4 (2-byte aligned!) on MB14 (0x6C1). r1=0 OK, 1 timeout.
can_tx_6c1:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
st.w   r5, (r0, 8)
ld.w   r5, (r6, 4)
mov    r2, r5
movi   r1, 0x16
lsli   r1, 4
addu   r2, r1               # MB14
bgeni  r1, 7
or     r1, r3
st.h   r1, (r2, 0)
movi   r1, 0x6C
lsli   r1, 9
addi   r1, 32
st.h   r1, (r2, 2)
movi   r1, 0
st.h   r1, (r2, 4)
ld.h   r1, (r4, 0)
st.h   r1, (r2, 6)
ld.h   r1, (r4, 2)
st.h   r1, (r2, 8)
ld.h   r1, (r4, 4)
st.h   r1, (r2, 10)
ld.h   r1, (r4, 6)
st.h   r1, (r2, 12)
movi   r1, 0x60
lsli   r1, 1
or     r1, r3
st.h   r1, (r2, 0)
bgeni  r14, 14
ctx_w:
bsr    kick_asic_due
ld.h   r1, (r2, 0)
btsti  r1, 6
bf     ctx_ok
subi   r14, 1
cmpnei r14, 0
bt     ctx_w
bgeni  r1, 7
st.h   r1, (r2, 0)
movi   r1, 1
br     ctx_ret
ctx_ok:
mov    r2, r5
addi   r2, 32
ld.h   r1, (r2, 4)
bclri  r1, 14
st.h   r1, (r2, 4)
movi   r1, 0
ctx_ret:
ld.w   r5, (r0, 8)
ld.w   r2, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 12
jmp    r15

can_arm_mb15:
ld.w   r2, (r6, 4)
mov    r14, r2
movi   r2, 0x17
lsli   r2, 4
addu   r2, r14
movi   r14, 0
st.h   r14, (r2, 0)
st.h   r1, (r2, 2)
st.h   r14, (r2, 4)
movi   r1, 0x40
st.h   r1, (r2, 0)
ld.w   r14, (r6, 4)
ld.h   r1, (r14, 0x0A)
jmp    r15

# can_poll_mb15: copies 8 B to r6+0x30 (2-byte aligned!) on RX. Returns r1=1 else 0.
# Preserves r0, r2..r15 (clobbers r1 only).
can_poll_mb15:
subi   r0, 8
st.w   r2, (r0, 0)
st.w   r14, (r0, 4)
ld.w   r14, (r6, 4)
mov    r2, r14
addi   r2, 32
ld.h   r1, (r2, 4)
btsti  r1, 15
bt     cpm_got
movi   r1, 0
br     cpm_ret
cpm_got:
mov    r2, r14
movi   r1, 0x17
lsli   r1, 4
addu   r2, r1
cpm_busy:
ld.h   r1, (r2, 0)
btsti  r1, 4
bt     cpm_busy
addi   r14, 32
ld.h   r1, (r14, 4)
bclri  r1, 15
st.h   r1, (r14, 4)
mov    r1, r6
addi   r1, 32
addi   r1, 16               # 0x00400F30
ld.h   r14, (r2, 6)
st.h   r14, (r1, 0)
ld.h   r14, (r2, 8)
st.h   r14, (r1, 2)
ld.h   r14, (r2, 10)
st.h   r14, (r1, 4)
ld.h   r14, (r2, 12)
st.h   r14, (r1, 6)
ld.w   r14, (r6, 4)
ld.h   r1, (r14, 0x0A)
movi   r1, 1
cpm_ret:
ld.w   r14, (r0, 4)
ld.w   r2, (r0, 0)
addi   r0, 8
jmp    r15

# ---- Unified Transport Frame RX (s2_recv_cmd) & TX (s2_send_reply) ----
s2_recv_cmd:
subi   r0, 4
st.w   r15, (r0, 0)
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     rc_can
rc_kl_sync:
bsr    sci_rx_byte
movi   r2, 0x5A
cmpne  r1, r2
bt     rc_kl_sync
bmaski r10, 16
bsr    sci_rx_byte
mov    r8, r1
bsr    crc16_upd
bsr    sci_rx_byte
mov    r9, r1
bsr    crc16_upd
bsr    sci_rx_byte
mov    r2, r1
lsli   r2, 8
or     r9, r2
bsr    crc16_upd
cmpnei r8, 7
bt     rc_kl_small
cmplti r9, 2
bt     rc_kl_bad
bsr    sci_rx_byte
mov    r11, r1
bsr    crc16_upd
bsr    sci_rx_byte
mov    r2, r1
lsli   r2, 8
or     r11, r2
bsr    crc16_upd
mov    r12, r9
subi   r12, 2
mov    r1, r11
addu   r1, r12
bgeni  r2, 9                # 512 = SBL_BUF_SIZE
cmphs  r2, r1
bf     rc_kl_bad
st.w   r11, (r6, 0x2C)
st.w   r12, (r6, 0x28)
bgeni  r5, 22
bseti  r5, 6                # 0x00400040
addu   r5, r11
mov    r11, r12
br     rc_kl_pay
rc_kl_small:
movi   r1, 40
cmphs  r1, r9
bf     rc_kl_bad
bsr    set_r4_pay
mov    r5, r4
mov    r11, r9
rc_kl_pay:
cmpnei r11, 0
bf     rc_kl_crc
bsr    sci_rx_byte
st.b   r1, (r5, 0)
bsr    crc16_upd
addi   r5, 1
subi   r11, 1
br     rc_kl_pay
rc_kl_crc:
bsr    sci_rx_byte
mov    r11, r1
lsli   r11, 8
bsr    sci_rx_byte
or     r11, r1
cmpne  r10, r11
bf     rc_ret
movi   r2, 2
movi   r3, 0
bsr    s2_send_reply
rc_kl_bad:
movi   r8, 0
br     rc_ret

# CAN RX on 0x6C0: always assembles payload at r6+0x38 (0x00400F38..0x00400F5F, 40 B)!
rc_can:
movi   r1, 0x6C
lsli   r1, 9
bsr    can_arm_mb15
rc_can_w0:
bsr    kick_asic_due
bsr    can_poll_mb15
cmpnei r1, 0
bf     rc_can_w0
bsr    set_r4_pay           # r4 = 0x00400F30 (raw 8 B CAN frame)
ld.b   r1, (r4, 0)
cmpnei r1, 0
bt     rc_can
ld.b   r8, (r4, 1)
ld.b   r9, (r4, 2)
ld.b   r1, (r4, 3)
lsli   r1, 8
or     r9, r1
movi   r1, 40
cmphs  r1, r9
bf     rc_kl_bad
ld.w   r1, (r4, 4)          # p0..p3
st.w   r1, (r4, 8)          # -> r6+0x38
movi   r10, 4
movi   r11, 1
rc_can_wN:
cmphs  r10, r9
bt     rc_can_done
movi   r1, 0x6C
lsli   r1, 9
bsr    can_arm_mb15
rc_can_pN:
bsr    kick_asic_due
bsr    can_poll_mb15
cmpnei r1, 0
bf     rc_can_pN
ld.b   r1, (r4, 0)
cmpne  r1, r11
bt     rc_kl_bad
mov    r5, r4
addi   r5, 8
addu   r5, r10
movi   r12, 1
rc_can_cN:
cmphs  r10, r9
bt     rc_can_done
mov    r2, r4
addu   r2, r12
ld.b   r1, (r2, 0)
st.b   r1, (r5, 0)
addi   r5, 1
addi   r10, 1
addi   r12, 1
cmplti r12, 8
bt     rc_can_cN
addi   r11, 1
br     rc_can_wN
rc_can_done:
addi   r4, 8                # payload sits at r6+0x38
rc_ret:
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

# ==================== MAIN COMMAND LOOP (MIDDLE OF IMAGE) ====================
s2_init_cl:
bsr    s2_get_cl
s2_cmd_loop:
bgeni  r0, 22
bseti  r0, 12
bsr    s2_recv_cmd
cmpnei r8, 0
bf     s2_cmd_loop
cmpnei r8, 1
bf     cmd_ping
cmpnei r8, 2
bf     cmd_set_baud
cmpnei r8, 3
bf     cmd_can_probe
cmpnei r8, 4
bf     cmd_crc_block
cmpnei r8, 5
bf     cmd_check_ff
cmpnei r8, 6
bf     cmd_erase_block
cmpnei r8, 7
bf     cmd_load_buf
cmpnei r8, 8
bf     cmd_prog_buf
cmpnei r8, 9
bf     cmd_read_mem
cmpnei r8, 10
bf     cmd_reboot
cmpnei r8, 12
bf     cmd_read_shadow
movi   r2, 1
br     s2_reply_err

s2_get_cl:
st.w   r15, (r6, 0x20)
br     s2_cmd_loop

s2_send_reply:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r10, (r0, 4)
st.w   r11, (r0, 8)
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     sr_can
bgeni  r14, 12              # ~0.7 ms K-line half-duplex turnaround before 0xA5
sr_ta:
subi   r14, 1
cmpnei r14, 0
bt     sr_ta
bmaski r10, 16
movi   r1, 0x52
lsli   r1, 1
addi   r1, 1
bsr    sci_tx_byte
mov    r1, r2
bsr    crc16_upd
bsr    sci_tx_byte
mov    r1, r3
zextb  r1
bsr    crc16_upd
bsr    sci_tx_byte
mov    r1, r3
lsri   r1, 8
bsr    crc16_upd
bsr    sci_tx_byte
sr_kl_p:
cmpnei r3, 0
bf     sr_kl_c
ld.b   r1, (r4, 0)
bsr    crc16_upd
bsr    sci_tx_byte
addi   r4, 1
subi   r3, 1
br     sr_kl_p
sr_kl_c:
mov    r1, r10
lsri   r1, 8
bsr    sci_tx_byte
mov    r1, r10
zextb  r1
bsr    sci_tx_byte
br     sr_done

sr_can:
subi   r0, 8
movi   r1, 0
st.b   r1, (r0, 0)
st.b   r2, (r0, 1)
mov    r1, r3
zextb  r1
st.b   r1, (r0, 2)
mov    r1, r3
lsri   r1, 8
st.b   r1, (r0, 3)
mov    r5, r4
mov    r12, r3
movi   r10, 0
movi   r11, 4
movi   r13, 0
sr_c_send:
sr_c_cp:
cmphs  r10, r12
bt     sr_c_tx
mov    r1, r5
addu   r1, r10
ld.b   r1, (r1, 0)
mov    r2, r0
addu   r2, r11
st.b   r1, (r2, 0)
addi   r10, 1
addi   r11, 1
cmplti r11, 8
bt     sr_c_cp
sr_c_tx:
mov    r4, r0
mov    r3, r11
bsr    can_tx_6c1
cmphs  r10, r12
bt     sr_c_done
addi   r13, 1
st.b   r13, (r0, 0)
movi   r11, 1
br     sr_c_send
sr_c_done:
addi   r0, 8
sr_done:
ld.w   r11, (r0, 8)
ld.w   r10, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 12
jmp    r15

s2_bad_arg:
movi   r2, 3
s2_reply_err:
movi   r3, 0
bsr    s2_send_reply
br     s2_cmd_loop
s2_reply_ok:
movi   r2, 0
bsr    s2_send_reply
br     s2_cmd_loop

load_cmfr_r3:
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20               # 0x00EFFF00
movi   r2, 5
lsli   r2, 8
subu   r3, r2               # 0x00EFFA00
cmpnei r1, 0
bf     lcm_ret
addi   r3, 32               # 0x00EFFA20
lcm_ret:
jmp    r15

set_r4_pay:
mov    r4, r6
addi   r4, 32
addi   r4, 16               # 0x00400F30
jmp    r15

read_be32_r4:
ld.b   r1, (r4, 0)
lsli   r1, 8
ld.b   r2, (r4, 1)
or     r1, r2
lsli   r1, 8
ld.b   r2, (r4, 2)
or     r1, r2
lsli   r1, 8
ld.b   r2, (r4, 3)
or     r1, r2
jmp    r15

load_crc32_poly:
movi   r12, 0x76
lsli   r12, 1
addi   r12, 1
lsli   r12, 8
movi   r1, 0x5C
lsli   r1, 1
or     r12, r1
lsli   r12, 8
movi   r1, 0x41
lsli   r1, 1
addi   r1, 1
or     r12, r1
lsli   r12, 8
addi   r12, 0x20
jmp    r15

crc32_step:
xor    r10, r1
movi   r2, 8
c32s_l:
btsti  r10, 0
lsri   r10, 1
bf     c32s_n
xor    r10, r12
c32s_n:
subi   r2, 1
cmpnei r2, 0
bt     c32s_l
jmp    r15

crc32_buf:
subi   r0, 16
st.w   r15, (r0, 0)
st.w   r3, (r0, 4)
st.w   r5, (r0, 8)
st.w   r12, (r0, 12)
bsr    load_crc32_poly
movi   r10, 0
not    r10
c32b_l:
cmpnei r5, 0
bf     c32b_done
bsr    kick_asic_due
ld.b   r1, (r3, 0)
bsr    crc32_step
addi   r3, 1
subi   r5, 1
br     c32b_l
c32b_done:
not    r10
ld.w   r12, (r0, 12)
ld.w   r5, (r0, 8)
ld.w   r3, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 16
jmp    r15

par16:
mov    r2, r1
lsri   r2, 8
xor    r1, r2
mov    r2, r1
lsri   r2, 4
xor    r1, r2
mov    r2, r1
lsri   r2, 2
xor    r1, r2
mov    r2, r1
lsri   r2, 1
xor    r1, r2
movi   r2, 1
and    r1, r2
jmp    r15

kick_asic_due:
subi   r0, 24
.hword 0x007A
bmaski r10, 9
lsli   r10, 15
ld.w   r11, (r10, 0x10)
mov    r1, r11
ld.w   r12, (r6, 20)
subu   r1, r12
zexth  r1
movi   r12, 0x6D
lsli   r12, 4
cmphs  r1, r12
bf     ka_ret
st.w   r11, (r6, 20)
ld.w   r1, (r6, 16)
addi   r1, 1
st.w   r1, (r6, 16)
ld.b   r11, (r6, 0)
ld.b   r12, (r6, 1)
movi   r1, 0x77
mov    r13, r11
and    r13, r1
lsli   r13, 1
mov    r15, r11
lsri   r15, 1
xor    r15, r11
mov    r14, r15
lsri   r14, 2
movi   r1, 0x10
and    r14, r1
or     r13, r14
mov    r14, r12
lsri   r14, 4
xor    r14, r15
movi   r1, 1
and    r14, r1
or     r13, r14
bclri  r12, 4
btsti  r11, 3
bf     ka_st
bseti  r12, 4
ka_st:
st.b   r13, (r6, 0)
st.b   r12, (r6, 1)
bmaski r11, 16
lsli   r11, 8
mov    r12, r11
bclri  r12, 20
addi   r12, 0x20
addi   r12, 1
movi   r1, 4
lsli   r1, 8
subu   r11, r1
mov    r10, r11
movi   r1, 0x74
lsli   r1, 1
subu   r10, r1
movi   r1, 0
st.h   r1, (r10, 4)
mov    r14, r11
addi   r14, 32
mov    r15, r14
addi   r15, 32
st.b   r1, (r15, 0)
ld.b   r1, (r12, 0)
bclri  r1, 0
st.b   r1, (r12, 0)
movi   r15, 0
ka_tx:
movi   r1, 0
st.b   r1, (r10, 7)
cmpnei r15, 0
bf     ka_b0
mov    r1, r13
ka_b0:
st.h   r1, (r14, 0)
ld.h   r1, (r10, 2)
bseti  r1, 15
st.h   r1, (r10, 2)
ka_w:
ld.b   r1, (r10, 7)
btsti  r1, 7
bf     ka_w
ld.h   r1, (r10, 2)
bclri  r1, 15
st.h   r1, (r10, 2)
ld.h   r1, (r11, 0)
addi   r15, 1
cmplti r15, 2
bt     ka_tx
ld.b   r1, (r12, 0)
bseti  r1, 0
st.b   r1, (r12, 0)
ka_ret:
.hword 0x006A
addi   r0, 24
jmp    r15

# ---- CMFR Helpers (Layer 1 Transient SRAM SBL: refuses Block 0/8 so shadow rows can NEVER be erased here!) ----
cmfr_ses_off:
movi   r1, 0
st.w   r1, (r3, 8)
movi   r14, 64
cso_w:
subi   r14, 1
cmpnei r14, 0
bt     cso_w
st.w   r1, (r3, 8)
jmp    r15

# check_block_guard (Layer 1): r10=block_idx, r11=unlock, r12=flags (b1=is_prog).
# Permanently refuses last block (PROT/PMNL) AND bank-local Block 0 (Block 0 / Block 8) so
# Layer 1 transient SBL can NEVER erase a shadow row (Block 0/8 erase lives in Layer 2 Flash SBL
# with full atomic shadow save/erase/restore!).
# Second-to-last block requires UNLOCK_SELF_TOKEN AND (for PROG) stl_ff_verified == 1.
check_block_guard:
subi   r0, 4
st.w   r15, (r0, 0)
ld.w   r1, (r6, 8)
lsri   r1, 15
cmphs  r10, r1
bf     cbg_in_rng
movi   r2, 3
br     cbg_ret
cbg_in_rng:
# Refuse bank-local Block 0 (Block 0 / Block 8) in Layer 1!
mov    r2, r10
movi   r14, 7
and    r2, r14
cmpnei r2, 0
bf     cbg_prot
subi   r1, 1
cmpne  r10, r1
bf     cbg_prot             # last block ALWAYS refused!
subi   r1, 1
cmpne  r10, r1
bt     cbg_epee
movi   r14, 0x53            # UNLOCK_SELF_TOKEN ("SBL!" = 0x53424C21)
lsli   r14, 8
movi   r2, 0x42
or     r14, r2
lsli   r14, 8
movi   r2, 0x4C
or     r14, r2
lsli   r14, 8
movi   r2, 0x21
or     r14, r2
cmpne  r11, r14
bt     cbg_prot
ld.b   r1, (r6, 3)
btsti  r12, 1               # is_prog?
bf     cbg_clr_stl
btsti  r1, 0                # PROG requires stl_ff_verified == 1!
bf     cbg_prot
br     cbg_epee
cbg_clr_stl:
bclri  r1, 0                # ERASE clears stl_ff_verified until explicit CHECK_FF
st.b   r1, (r6, 3)
cbg_epee:
mov    r1, r10
lsri   r1, 3                # bank_idx (0 or 1)
bsr    load_cmfr_r3
ld.w   r1, (r3, 8)
btsti  r1, 5
bt     cbg_ok
movi   r2, 16
br     cbg_ret
cbg_ok:
mov    r1, r10
movi   r2, 7
and    r1, r2
bgenr  r5, r1
movi   r2, 0
br     cbg_ret
cbg_prot:
movi   r2, 17
cbg_ret:
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

# ==================== 0x06 ERASE_BLOCK ====================
cmd_erase_block:
cmpnei r9, 6
bt     s2_bad_arg
ld.b   r10, (r4, 0)
ld.b   r12, (r4, 1)
bclri  r12, 1
addi   r4, 2
bsr    read_be32_r4
mov    r11, r1
bsr    check_block_guard
cmpnei r2, 0
bt     s2_reply_err
mov    r4, r10
lsli   r4, 15
bsr    erase_array
cmpnei r2, 0
bt     s2_reply_err
st.w   r1, (r6, 0x24)
movi   r1, 1
lsli   r1, 8
addu   r3, r1
bseti  r4, 20
bsr    erase_array
cmpnei r2, 0
bt     s2_reply_err
mov    r10, r1
ld.w   r11, (r6, 0x24)
bsr    set_r4_pay
st.h   r11, (r4, 0)
st.h   r10, (r4, 2)
movi   r1, 0
st.b   r1, (r4, 4)          # shadow_status = 0 (NONE; Block 0/8 refused in Layer 1)
movi   r3, 5
br     s2_reply_ok

erase_array:
subi   r0, 20
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
st.w   r9, (r0, 8)
st.w   r10, (r0, 12)
st.w   r11, (r0, 16)
ld.b   r1, (r3, 3)
st.w   r1, (r6, 0x28)
movi   r1, 0
st.w   r1, (r3, 4)
st.w   r1, (r3, 8)
mov    r1, r5
not    r1
st.b   r1, (r3, 3)
movi   r8, 0
movi   r9, 0
movi   r10, 0
ea_step:
mov    r1, r8
cmplti r8, 4
bf     ea_mtr
addi   r1, 12
ea_mtr:
lsli   r1, 8
addi   r1, 0x20
st.w   r1, (r3, 4)
movi   r11, 0x20
lsli   r11, 8
addi   r11, 0x1B
lsli   r11, 8
or     r11, r5
lsli   r11, 8
addi   r11, 6
st.w   r11, (r3, 8)
movi   r1, 0
btsti  r4, 20
bt     ea_il_p
st.w   r1, (r4, 0)
br     ea_il_d
ea_il_p:
st.h   r1, (r4, 0)
ea_il_d:
mov    r1, r11
bseti  r1, 0
st.w   r1, (r3, 8)
mov    r1, r1
mov    r1, r1
mov    r1, r1
mov    r1, r1
ea_hvs:
bsr    kick_asic_due
ld.w   r1, (r3, 8)
btsti  r1, 31
bt     ea_hvs
st.w   r11, (r3, 8)
addi   r9, 1
bsr    kick_asic_due
cmpnei r8, 7
bt     ea_next_step
mov    r12, r4
bgeni  r13, 13
btsti  r4, 20
bt     ea_vp_init
movi   r14, 0
not    r14
ea_vm:
ld.w   r1, (r12, 0)
cmpne  r1, r14
bt     ea_vfail
addi   r12, 4
subi   r13, 1
cmpnei r13, 0
bt     ea_vm
br     ea_vpass
ea_vp_init:
lsli   r13, 1
ea_vp:
ld.h   r1, (r12, 0)
btsti  r1, 0
bf     ea_vfail
addi   r12, 2
subi   r13, 1
cmpnei r13, 0
bt     ea_vp
ea_vpass:
bsr    cmfr_ses_off
movi   r2, 0
br     ea_cleanup
ea_vfail:
bsr    cmfr_ses_off
addi   r10, 1
cmplti r10, 16
bt     ea_step
movi   r2, 20
br     ea_cleanup
ea_next_step:
bsr    cmfr_ses_off
addi   r8, 1
br     ea_step
ea_cleanup:
movi   r1, 0
st.w   r1, (r3, 4)
ld.w   r1, (r6, 0x28)
st.b   r1, (r3, 3)
mov    r1, r9
ld.w   r11, (r0, 16)
ld.w   r10, (r0, 12)
ld.w   r9, (r0, 8)
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 20
jmp    r15

# ==================== 0x08 PROG_BUF ====================
cmd_prog_buf:
cmpnei r9, 14
bt     s2_bad_arg
bsr    read_be32_r4
mov    r8, r1               # flash_addr
ld.b   r9, (r4, 4)
lsli   r9, 8
ld.b   r1, (r4, 5)
or     r9, r1               # len
addi   r4, 6
bsr    read_be32_r4
mov    r13, r1              # exp_crc32
addi   r4, 4
bsr    read_be32_r4
mov    r11, r1              # unlock
movi   r1, 63
mov    r2, r8
or     r2, r9
and    r2, r1
cmpnei r2, 0
bt     s2_bad_arg
cmpnei r9, 0
bf     s2_bad_arg
bgeni  r1, 9                # 512 = SBL_BUF_SIZE
cmphs  r1, r9
bf     s2_bad_arg
bmaski r1, 15
and    r1, r8
addu   r1, r9
bgeni  r2, 15
cmphs  r2, r1
bf     s2_bad_arg
mov    r10, r8
lsri   r10, 15
movi   r12, 2               # b1=is_prog (enforces stl_ff_verified; Block 0/8 refused in Layer 1)
bsr    check_block_guard
cmpnei r2, 0
bt     s2_reply_err
mov    r12, r3              # main_cmfr
bgeni  r3, 22
bseti  r3, 6                # 0x00400040
mov    r11, r5
mov    r5, r9
bsr    crc32_buf
cmpne  r10, r13
bf     pb_crc_ok
movi   r2, 2
br     s2_reply_err
pb_crc_ok:
movi   r1, 0
st.w   r1, (r6, 0x24)
st.w   r1, (r6, 0x28)
bgeni  r10, 22
bseti  r10, 6               # 0x00400040
mov    r5, r11              # block_mask
pb_page_loop:
cmpnei r9, 0
bf     pb_done
mov    r3, r12
movi   r1, 1
lsli   r1, 8
addu   r3, r1               # parity CMFR FIRST
mov    r4, r8
bseti  r4, 20
bsr    prog_page64
cmpnei r2, 0
bt     s2_reply_err
ld.w   r14, (r6, 0x24)
addu   r14, r1
st.w   r14, (r6, 0x24)
mov    r3, r12              # main CMFR SECOND
mov    r4, r8
bsr    prog_page64
cmpnei r2, 0
bt     s2_reply_err
ld.w   r14, (r6, 0x28)
addu   r14, r1
st.w   r14, (r6, 0x28)
mov    r13, r8
mov    r14, r10
movi   r11, 16
pb_ver:
ld.w   r1, (r13, 0)
ld.w   r2, (r14, 0)
cmpne  r1, r2
bt     pb_vfail
addi   r13, 4
addi   r14, 4
subi   r11, 1
cmpnei r11, 0
bt     pb_ver
addi   r8, 32
addi   r8, 32
addi   r10, 32
addi   r10, 32
subi   r9, 32
subi   r9, 32
br     pb_page_loop
pb_vfail:
movi   r2, 19
br     s2_reply_err
pb_done:
bsr    set_r4_pay
ld.w   r1, (r6, 0x24)
st.h   r1, (r4, 0)
ld.w   r1, (r6, 0x28)
st.h   r1, (r4, 2)
movi   r3, 4
br     s2_reply_ok

prog_page64:
subi   r0, 24
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
st.w   r9, (r0, 8)
st.w   r11, (r0, 12)
st.w   r12, (r0, 16)
st.w   r13, (r0, 20)
ld.b   r1, (r3, 3)
st.w   r1, (r6, 0x2C)
movi   r1, 0
st.w   r1, (r3, 4)
st.w   r1, (r3, 8)
mov    r1, r5
not    r1
st.b   r1, (r3, 3)
movi   r1, 0x0C
lsli   r1, 8
addi   r1, 0x20
st.w   r1, (r3, 4)
movi   r13, 0x20
lsli   r13, 8
movi   r1, 0x4E
or     r13, r1
lsli   r13, 8
or     r13, r5
lsli   r13, 8
bseti  r13, 1
st.w   r13, (r3, 8)
bsr    pp_latch
bsr    pp_margin
movi   r9, 0
movi   r11, 0
cmpnei r12, 0
bf     pp_ok
pp_step:
cmplti r11, 4
bt     pp_low
cmpnei r11, 4
bt     pp_hi_rdy
bsr    cmfr_ses_off
movi   r1, 0x41
lsli   r1, 16
xor    r13, r1
st.w   r13, (r3, 8)
bsr    pp_latch
bsr    pp_margin
cmpnei r12, 0
bf     pp_ok
pp_hi_rdy:
cmplti r11, 8
bt     pp_hi_ramp
movi   r1, 0x07
bgeni  r8, 11
br     pp_set_mtr
pp_hi_ramp:
mov    r1, r11
movi   r8, 20
br     pp_set_mtr
pp_low:
mov    r1, r11
addi   r1, 12
movi   r8, 4
pp_set_mtr:
lsli   r1, 8
addi   r1, 0x20
st.w   r1, (r3, 4)
pp_pulse:
bsr    kick_asic_due
mov    r1, r13
bseti  r1, 0
st.w   r1, (r3, 8)
mov    r1, r1
mov    r1, r1
mov    r1, r1
mov    r1, r1
pp_hvs:
ld.w   r1, (r3, 8)
btsti  r1, 31
bt     pp_hvs
st.w   r13, (r3, 8)
addi   r9, 1
bsr    pp_margin
cmpnei r12, 0
bf     pp_ok
subi   r8, 1
cmpnei r8, 0
bt     pp_pulse
addi   r11, 1
cmplti r11, 9
bt     pp_step
movi   r2, 18
br     pp_exit
pp_ok:
movi   r2, 0
pp_exit:
bsr    cmfr_ses_off
st.w   r1, (r3, 4)
ld.w   r1, (r6, 0x2C)
st.b   r1, (r3, 3)
mov    r1, r9
ld.w   r13, (r0, 20)
ld.w   r12, (r0, 16)
ld.w   r11, (r0, 12)
ld.w   r9, (r0, 8)
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 24
jmp    r15

pp_latch:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
st.w   r9, (r0, 8)
mov    r8, r10
mov    r9, r4
btsti  r4, 20
bt     ppl_par
movi   r14, 16
ppl_m:
ld.w   r1, (r8, 0)
st.w   r1, (r9, 0)
addi   r8, 4
addi   r9, 4
subi   r14, 1
cmpnei r14, 0
bt     ppl_m
br     ppl_done
ppl_par:
movi   r14, 32
ppl_p:
ld.h   r1, (r8, 0)
bsr    par16
st.h   r1, (r9, 0)
addi   r8, 2
addi   r9, 2
subi   r14, 1
cmpnei r14, 0
bt     ppl_p
ppl_done:
ld.w   r9, (r0, 8)
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 12
jmp    r15

pp_margin:
movi   r12, 0
mov    r14, r4
btsti  r4, 20
bt     ppm_par
movi   r2, 16
ppm_m:
ld.w   r1, (r14, 0)
or     r12, r1
addi   r14, 4
subi   r2, 1
cmpnei r2, 0
bt     ppm_m
jmp    r15
ppm_par:
movi   r2, 32
ppm_p:
ld.h   r1, (r14, 0)
or     r12, r1
addi   r14, 2
subi   r2, 1
cmpnei r2, 0
bt     ppm_p
jmp    r15
"#;

// ============================================================================
// Host SBL Client
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SblTransport {
    Kline,
    Can,
}

#[derive(Debug, Clone)]
pub struct PingInfo {
    pub version: u16,
    pub cir: u16,
    pub flash_kb: u16,
    pub sram_kb: u16,
    pub epee: bool,
    pub transport: SblTransport,
    pub asic_kicks: u32,
    pub fault_pc: u32,
}

/// Per-session transport retry telemetry (tracked across `transact()` and `load_buf()` so even
/// quiet retries `1..4` are always visible in end-of-operation summaries and self-test reports).
#[derive(Debug, Clone, Copy, Default)]
pub struct SblStats {
    pub cmd_retries: u32,
    pub cmd_crc_retries: u32,
    pub load_buf_retries: u32,
    pub load_buf_ack_retries: u32,
    pub load_buf_crc_retries: u32,
}

impl SblStats {
    pub fn delta_since(&self, earlier: SblStats) -> SblStats {
        SblStats {
            cmd_retries: self.cmd_retries.saturating_sub(earlier.cmd_retries),
            cmd_crc_retries: self.cmd_crc_retries.saturating_sub(earlier.cmd_crc_retries),
            load_buf_retries: self.load_buf_retries.saturating_sub(earlier.load_buf_retries),
            load_buf_ack_retries: self.load_buf_ack_retries.saturating_sub(earlier.load_buf_ack_retries),
            load_buf_crc_retries: self.load_buf_crc_retries.saturating_sub(earlier.load_buf_crc_retries),
        }
    }

    pub fn total_retries(&self) -> u32 {
        self.cmd_retries + self.load_buf_retries
    }

    pub fn summary(&self) -> String {
        let tot = self.total_retries();
        if tot == 0 {
            "0 retries".into()
        } else {
            format!(
                "{tot} retries (cmd={} [crc={}], load_buf={} [ack={}, crc={}])",
                self.cmd_retries,
                self.cmd_crc_retries,
                self.load_buf_retries,
                self.load_buf_ack_retries,
                self.load_buf_crc_retries
            )
        }
    }
}

pub struct SblSession<'a> {
    pub br: &'a mut Bridge,
    pub transport: SblTransport,
    pub flash_size: u32,
    pub sram_size: u32,
    pub sink: Sink<'a>,
    /// When false, `Drop` sends `REBOOT(mode=0)` + waits 120 ms + drops KL15 so abnormal `?`
    /// returns never leave the MK60 Safety ASIC latched on KL30 self-hold.
    pub disarmed: bool,
    /// Cumulative retry counters for this session.
    pub stats: SblStats,
    /// When true (e.g. during diagnostic Self-Test), log every retry starting from retry 1.
    /// When false, routine retries 1..4 stay quiet (only 5+ log inline; totals still show in summary).
    pub verbose_retries: bool,
}

impl Drop for SblSession<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.disarmed = true;
            let _ = self.reboot(0);
            std::thread::sleep(Duration::from_millis(120));
            self.br.can_close().ok();
            ops::mfg_session_teardown(self.br, self.sink);
        }
    }
}

/// Build a Stage 2 K-line frame: `[0x5A, cmd, len_lo, len_hi, payload..., crc16_hi, crc16_lo]`.
pub fn encode_kline_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u16;
    let hdr = [cmd, (len & 0xFF) as u8, (len >> 8) as u8];
    let crc = proto::crc16(payload, proto::crc16(&hdr, 0xFFFF));
    let mut out = Vec::with_capacity(6 + payload.len());
    out.push(0x5A);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(payload);
    out.push((crc >> 8) as u8);
    out.push((crc & 0xFF) as u8);
    out
}

#[derive(Debug, PartialEq, Eq)]
enum KlineReplyParse {
    Incomplete,
    Complete(u8, Vec<u8>),
    BadCrc,
}

fn parse_kline_reply_state(buf: &[u8]) -> KlineReplyParse {
    let mut saw_bad_crc = false;
    for start in 0..buf.len() {
        if buf[start] != 0xA5 || start + 6 > buf.len() {
            continue;
        }
        let status = buf[start + 1];
        let len = (buf[start + 2] as usize) | ((buf[start + 3] as usize) << 8);
        if len > 520 {
            continue;
        }
        let total = 4 + len + 2;
        if start + total > buf.len() {
            return KlineReplyParse::Incomplete;
        }
        let body = &buf[start + 1..start + 4 + len];
        let want = proto::crc16(body, 0xFFFF);
        let got = ((buf[start + 4 + len] as u16) << 8) | (buf[start + 5 + len] as u16);
        if want == got {
            return KlineReplyParse::Complete(status, buf[start + 4..start + 4 + len].to_vec());
        }
        saw_bad_crc = true;
    }
    if saw_bad_crc {
        KlineReplyParse::BadCrc
    } else {
        KlineReplyParse::Incomplete
    }
}

/// Parse an MCU Stage 2 K-line reply `[0xA5, status, len_lo, len_hi, payload..., crc16_hi, crc16_lo]`.
pub fn parse_kline_reply(buf: &[u8]) -> Option<(u8, Vec<u8>)> {
    match parse_kline_reply_state(buf) {
        KlineReplyParse::Complete(st, pay) => Some((st, pay)),
        _ => None,
    }
}

fn kline_wait_reply(br: &mut Bridge, skip_echo: usize, timeout: Duration) -> Result<(u8, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    let mut rx: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                rx.extend_from_slice(&f.payload);
                if rx.len() >= skip_echo {
                    match parse_kline_reply_state(&rx[skip_echo..]) {
                        KlineReplyParse::Complete(st, pay) => return Ok((st, pay)),
                        KlineReplyParse::BadCrc => {
                            std::thread::sleep(Duration::from_millis(15));
                            br.drain_ready();
                            bail!(
                                "SBL K-line reply CRC-16 mismatch (rx {} B: [{}])",
                                rx.len(),
                                ops::hexs(&rx[..rx.len().min(32)])
                            );
                        }
                        KlineReplyParse::Incomplete => {}
                    }
                }
            }
        }
    }
    bail!(
        "SBL K-line reply timeout after {} ms (rx {} B: [{}])",
        timeout.as_millis(),
        rx.len(),
        ops::hexs(&rx[..rx.len().min(32)])
    )
}

fn kline_transact(br: &mut Bridge, cmd: u8, payload: &[u8], timeout: Duration) -> Result<(u8, Vec<u8>)> {
    let frame = encode_kline_frame(cmd, payload);
    br.drain_ready();
    br.kline_tx(&frame)?;
    kline_wait_reply(br, frame.len(), timeout)
}

fn s1_wait_bytes(br: &mut Bridge, skip_echo: usize, want_len: usize, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut rx: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                rx.extend_from_slice(&f.payload);
                if rx.len() >= skip_echo {
                    let tail = &rx[skip_echo..];
                    if let Some(pos) = tail.iter().position(|&b| b == 0xA5) {
                        if tail.len() >= pos + want_len {
                            return Ok(tail[pos..pos + want_len].to_vec());
                        }
                    }
                }
            }
        }
    }
    bail!(
        "Stage 1 K-line timeout after {} ms (rx {} B: [{}])",
        timeout.as_millis(),
        rx.len(),
        ops::hexs(&rx[..rx.len().min(32)])
    )
}

fn can_send_packet(br: &mut Bridge, cmd: u8, payload: &[u8]) -> Result<()> {
    let len = payload.len() as u16;
    let mut f0 = vec![0x00u8, cmd, (len & 0xFF) as u8, (len >> 8) as u8];
    let first = payload.len().min(4);
    f0.extend_from_slice(&payload[..first]);
    br.can_tx(CAN_ID_CMD, &f0)?;
    let mut off = first;
    let mut seq: u8 = 1;
    while off < payload.len() {
        // 4 ms spacing prevents Frame 0 & Frame 1 from bunching in ESP32 TWAI TX on a busy car PT-CAN bus
        std::thread::sleep(Duration::from_millis(4));
        let take = (payload.len() - off).min(7);
        let mut fn_buf = Vec::with_capacity(1 + take);
        fn_buf.push(seq);
        fn_buf.extend_from_slice(&payload[off..off + take]);
        br.can_tx(CAN_ID_CMD, &fn_buf)?;
        off += take;
        seq = seq.wrapping_add(1);
    }
    Ok(())
}

fn can_recv_packet(br: &mut Bridge, timeout: Duration) -> Result<(u8, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    let mut status: Option<u8> = None;
    let mut exp_len: usize = 0;
    let mut exp_seq: u8 = 1;
    let mut out: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd != proto::EVT_CAN_RX || f.payload.len() < 3 {
                continue;
            }
            let id = u16::from_le_bytes([f.payload[0], f.payload[1]]);
            let dlc = f.payload[2] as usize;
            if id != CAN_ID_RESP || f.payload.len() < 3 + dlc || dlc == 0 {
                continue;
            }
            let data = &f.payload[3..3 + dlc];
            if status.is_none() {
                if data[0] != 0x00 || dlc < 4 {
                    continue;
                }
                status = Some(data[1]);
                exp_len = (data[2] as usize) | ((data[3] as usize) << 8);
                let take = (dlc - 4).min(exp_len);
                out.extend_from_slice(&data[4..4 + take]);
                if out.len() >= exp_len {
                    return Ok((status.unwrap(), out));
                }
            } else if data[0] == exp_seq {
                let need = exp_len - out.len();
                let take = (dlc - 1).min(need);
                out.extend_from_slice(&data[1..1 + take]);
                exp_seq = exp_seq.wrapping_add(1);
                if out.len() >= exp_len {
                    return Ok((status.unwrap(), out));
                }
            } else {
                std::thread::sleep(Duration::from_millis(15));
                br.drain_ready();
                bail!(
                    "SBL CAN reply sequence mismatch (got seq {}, exp {}, {}/{} B)",
                    data[0],
                    exp_seq,
                    out.len(),
                    exp_len
                );
            }
        }
    }
    bail!(
        "SBL CAN reply timeout after {} ms (got {}/{} B)",
        timeout.as_millis(),
        out.len(),
        exp_len
    )
}

/// Run the read-only `LFSR_SCAN_STUB_ASM` in fast 16 KB slices (< 1 ms per call, well inside
/// the 7 ms Safety ASIC main-loop window) to auto-discover the firmware's Safety ASIC LFSR
/// `(tok, state)` SRAM address.
fn discover_lfsr_tok_addr(
    br: &mut Bridge,
    layout: ops::SramLayout,
    desc: u32,
    sink: Sink,
) -> Result<u32> {
    let stub = masm::assemble(LFSR_SCAN_STUB_ASM)
        .map_err(|e| anyhow!("LFSR_SCAN_STUB_ASM error: {e}"))?;
    let staged = ops::stage_routine_auto(br, layout, desc, &stub, true, false, sink)?
        .ok_or_else(|| anyhow!("failed to stage LFSR_SCAN_STUB_ASM"))?;
    let mbox = layout.mbox_addr;

    // Prioritize hot 16 KB slices first (862.3 @ 0x0EBFC, 811/813/817/818/820/872 @ 0x19D94..0x1AA18, 870 @ 0x16F40)
    let slices: [(u32, u32); 11] = [
        (0x0000_C000, 0x0001_0000),
        (0x0001_8000, 0x0001_C000),
        (0x0001_4000, 0x0001_8000),
        (0x0000_8000, 0x0000_C000),
        (0x0001_0000, 0x0001_4000),
        (0x0001_C000, 0x0002_0000),
        (0x0000_4000, 0x0000_8000),
        (0x0002_0000, 0x0002_4000),
        (0x0002_4000, 0x0002_8000),
        (0x0002_8000, 0x0002_C000),
        (0x0002_C000, 0x0003_0000),
    ];

    for (start, end) in slices {
        let got0 = ops::write_word_verified(br, mbox, start);
        let got1 = ops::write_word_verified(br, mbox + 4, end);
        let got_st = ops::write_word_verified(br, mbox + 0x10, 0);
        ensure!(
            got0 == start && got1 == end && got_st == 0,
            "LFSR scan arg write failed (0x{got0:08X}, 0x{got1:08X}, 0x{got_st:08X})"
        );
        let _ = ops::mfg_tx_one_quiet(br, &staged.o_exec);
        std::thread::sleep(Duration::from_millis(40));
        let hdr = ops::mfg_read_reply(br, mbox + 0x10, 16)
            .ok_or_else(|| anyhow!("LFSR_SCAN_STUB_ASM returned no mailbox reply"))?;
        ensure!(
            hdr.0 == 0x72 && hdr.1.len() >= 16 && hdr.1[0] == 0x55 && hdr.1[1] == 8,
            "LFSR_SCAN_STUB_ASM bad reply (tag=0x{:02X} st=0x{:02X} cnt={})",
            hdr.0,
            hdr.1.first().copied().unwrap_or(0),
            hdr.1.get(1).copied().unwrap_or(0),
        );
        let tok_addr = u32::from_be_bytes([hdr.1[8], hdr.1[9], hdr.1[10], hdr.1[11]]);
        let fn_addr = u32::from_be_bytes([hdr.1[12], hdr.1[13], hdr.1[14], hdr.1[15]]);
        if tok_addr != 0 {
            ensure!(
                (0x0040_0000..0x0040_1800).contains(&tok_addr),
                "LFSR token address 0x{tok_addr:08X} out of SRAM range (fn@0x{fn_addr:08X})"
            );
            sink(Event::Log(format!(
                "  Safety ASIC LFSR auto-detect: fn@0x{fn_addr:06X} -> tok=0x{tok_addr:08X}, state=0x{:08X}",
                tok_addr + 2
            )));
            return Ok(tok_addr);
        }
    }
    bail!("Safety ASIC LFSR signature 1271 1661 1276 1275 not found in 0x00004000..0x00030000")
}

/// Extract the 512-byte padded `s1_body` (PIC Stage 1 K-line Stage 2 loader running at `0x00400040`)
/// directly from `STAGE1_ASM`. Used by Layer 2 `0x0E CHAIN_SRAM` to hand off directly into Layer 1
/// in SRAM without cycling ignition or re-entering OEM mfg mode.
pub fn stage1_body_bytes() -> Result<[u8; SBL_BUF_SIZE]> {
    let idx = STAGE1_ASM
        .find("s1_body:")
        .ok_or_else(|| anyhow!("STAGE1_ASM missing s1_body label"))?;
    let body = masm::assemble(&STAGE1_ASM[idx..])
        .map_err(|e| anyhow!("STAGE1_ASM s1_body assemble error: {e}"))?;
    ensure!(
        body.len() <= SBL_BUF_SIZE,
        "STAGE1_ASM s1_body ({} B) exceeds {} B staging buffer",
        body.len(),
        SBL_BUF_SIZE
    );
    ensure!(
        body.len() >= 2 && body[0] == 0x33 && body[1] == 0x60,
        "STAGE1_ASM s1_body must start with `bgeni r0, 22` (0x3360)"
    );
    let mut padded = [0u8; SBL_BUF_SIZE];
    padded[..body.len()].copy_from_slice(&body);
    Ok(padded)
}

/// Wait for Stage 1's `[0xA5, 'S', '1']` ready banner over K-line, stream `STAGE2_ASM` in 256 B
/// `sum16`-verified chunks into `0x00400240`, verify `PING`, and optionally upgrade to 500 kbps CAN.
pub(crate) fn upload_stage2_into_bridge_baud(
    br: &mut Bridge,
    skip_echo: usize,
    kline_only: bool,
    post_exec_baud: Option<u32>,
    sink: Sink<'_>,
) -> Result<(SblTransport, PingInfo)> {
    upload_stage2_into_bridge_inner(br, skip_echo, false, kline_only, post_exec_baud, sink)
}

fn upload_stage2_into_bridge_inner(
    br: &mut Bridge,
    skip_echo: usize,
    banner_already_seen: bool,
    kline_only: bool,
    post_exec_baud: Option<u32>,
    sink: Sink<'_>,
) -> Result<(SblTransport, PingInfo)> {
    let stage2 = masm::assemble(STAGE2_ASM).map_err(|e| anyhow!("STAGE2_ASM error: {e}"))?;
    ensure!(
        stage2.len() <= SBL_STAGE2_MAX,
        "STAGE2_ASM {} B exceeds {} B limit",
        stage2.len(),
        SBL_STAGE2_MAX
    );

    if !banner_already_seen {
        let banner = s1_wait_bytes(br, skip_echo, 3, Duration::from_millis(1500))?;
        ensure!(
            banner == [0xA5, b'S', b'1'],
            "SBL Stage 1 unexpected banner: [{}]",
            ops::hexs(&banner)
        );
    }
    sink(Event::Log(format!(
        "SBL: Stage 1 active ('S1' ready) - uploading Stage 2 ({} B)...",
        stage2.len()
    )));

    let t0 = Instant::now();
    let mut off = 0usize;
    while off < stage2.len() {
        let take = (stage2.len() - off).min(256);
        let slice = &stage2[off..off + take];
        let sum = s1_sum16(slice);
        let mut wire = Vec::with_capacity(5 + take);
        wire.push(0x5A);
        wire.push((take & 0xFF) as u8);
        wire.push((take >> 8) as u8);
        wire.extend_from_slice(slice);
        wire.push((sum >> 8) as u8);
        wire.push((sum & 0xFF) as u8);

        let mut ok = false;
        let mut last_err = String::new();
        for _ in 0..3 {
            br.drain_ready();
            br.kline_tx(&wire)?;
            match s1_wait_bytes(br, wire.len(), 2, Duration::from_millis(1200)) {
                Ok(rep) if rep == [0xA5, ST_OK] => {
                    ok = true;
                    break;
                }
                Ok(rep) => last_err = format!("bad reply [{}]", ops::hexs(&rep)),
                Err(e) => last_err = e.to_string(),
            }
        }
        ensure!(ok, "SBL Stage 1 write chunk @0x{off:04X} failed after 3 tries ({last_err})");
        off += take;
    }

    let s2_sum = s1_sum16(&stage2);
    let exec_wire = [0x5Au8, 0x00, 0x00, (s2_sum >> 8) as u8, (s2_sum & 0xFF) as u8];
    br.drain_ready();
    br.kline_tx(&exec_wire)?;
    let rep = s1_wait_bytes(br, exec_wire.len(), 2, Duration::from_millis(1500))?;
    ensure!(
        rep == [0xA5, ST_OK],
        "SBL Stage 1 EXEC failed: [{}] (exp_sum16=0x{s2_sum:04X})",
        ops::hexs(&rep)
    );
    sink(Event::Log(format!(
        "SBL: Stage 2 verified (sum16=0x{s2_sum:04X}) and running in {} ms.",
        t0.elapsed().as_millis()
    )));

    std::thread::sleep(Duration::from_millis(20));
    if let Some(new_baud) = post_exec_baud {
        br.kline_open_fmt(new_baud, 1)?; // 8N1 (matches Layer 1 SBL SCI1 SCC1R1=0x000C)
        std::thread::sleep(Duration::from_millis(15));
    }

    let mut tmp = SblSession {
        br,
        transport: SblTransport::Kline,
        flash_size: 0,
        sram_size: 0,
        sink,
        disarmed: true,
        stats: SblStats::default(),
        verbose_retries: false,
    };
    let p = tmp.ping()?;
    tmp.log(format!(
        "SBL PING (K-line): ver=0x{:04X}, CIR=0x{:04X}, flash={} KB, SRAM={} KB, EPEE={}, kicks={}, fault_pc=0x{:08X}",
        p.version, p.cir, p.flash_kb, p.sram_kb, p.epee as u8, p.asic_kicks, p.fault_pc
    ));

    if post_exec_baud.is_some() {
        let candidates: &[(u16, u32)] = if tmp.br.kind() == LinkKind::GaugeS {
            &[(8, 109_375), (15, 58_333), (23, 38_043), (46, 19_022)]
        } else {
            &[(15, 57_600), (23, 38_400), (46, 19_200)]
        };
        for &(div, baud) in candidates {
            if tmp.set_baud(div, baud).unwrap_or(false) {
                tmp.log(format!("SBL: stepped K-line baud up to {baud} (SC1BR={div})."));
                break;
            }
        }
    }

    if !kline_only && tmp.br.kind() == LinkKind::GaugeS {
        if tmp.can_probe(200)? {
            tmp.log("SBL: upgraded active transport to 500 kbps CAN (0x6C0/0x6C1 + 0x680..0x69F).".into());
        } else {
            tmp.log("SBL: CAN_PROBE saw no ACK - staying on K-line transport.".into());
        }
    }
    let transport = tmp.transport;
    Ok((transport, p))
}

/// Drain `skip_echo` K-line echo bytes and (when `accept` is non-empty) return the first
/// subsequent byte matching `accept`.
fn s0_wait_byte(
    br: &mut Bridge,
    skip_echo: usize,
    accept: &[u8],
    timeout: Duration,
) -> Result<Option<u8>> {
    let deadline = Instant::now() + timeout;
    let mut rx: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                rx.extend_from_slice(&f.payload);
                if rx.len() >= skip_echo {
                    if accept.is_empty() {
                        return Ok(None);
                    }
                    if let Some(&b) = rx[skip_echo..].iter().find(|b| accept.contains(b)) {
                        return Ok(Some(b));
                    }
                }
            }
        }
    }
    bail!(
        "Stage 0 K-line timeout after {} ms (rx {} B, skip_echo={skip_echo}: [{}])",
        timeout.as_millis(),
        rx.len(),
        ops::hexs(&rx[..rx.len().min(32)])
    )
}

/// After sending the final Stage 0 chunk, drain `skip_echo` echo bytes and wait in ONE unified RX
/// buffer for either Stage 1's `[0xA5, 'S', '1']` banner (after Stage 0's `'K'` handoff — avoiding
/// any race when `'K'` and `[0xA5, 'S', '1']` coalesce into the same USB-CDC frame) or Stage 0's
/// `'E'` sum16-mismatch NACK. Returns `Ok(true)` once `[0xA5, 'S', '1']` is seen, `Ok(false)` on `'E'`.
fn s0_wait_s1_handoff(br: &mut Bridge, skip_echo: usize, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    let mut rx: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                rx.extend_from_slice(&f.payload);
                if rx.len() > skip_echo {
                    let tail = &rx[skip_echo..];
                    if tail.windows(3).any(|w| w == [0xA5, b'S', b'1']) {
                        return Ok(true);
                    }
                    if !tail.contains(&b'K') && tail.contains(&b'E') {
                        return Ok(false);
                    }
                }
            }
        }
    }
    bail!(
        "Stage 0 -> Stage 1 handoff timeout after {} ms (rx {} B, skip_echo={skip_echo}: [{}])",
        timeout.as_millis(),
        rx.len(),
        ops::hexs(&rx[..rx.len().min(32)])
    )
}

/// Wait for Stage 0's 1-byte `'0'` (0x30) ready banner over K-line, stream the 512-byte `s1_body`
/// into `0x00400040` with `sum16` verification (chunked to <=256 B per `kline_tx` with per-chunk
/// echo drain so Gauge.S/FTDI buffers never overflow), and wait for Stage 1's `[0xA5, 'S', '1']`
/// ready banner after Stage 0's `'K'` handoff.
fn upload_s1_from_s0(br: &mut Bridge, skip_echo: usize, sink: Sink<'_>) -> Result<()> {
    let body = stage1_body_bytes()?;
    let banner = s0_wait_byte(br, skip_echo, &[b'0'], Duration::from_millis(1500))?;
    ensure!(banner == Some(b'0'), "SBL Stage 0 unexpected banner");
    let sum = s1_sum16(&body);
    sink(Event::Log(format!(
        "SBL: Stage 0 active ('0' ready) - streaming Stage 1 body ({} B, sum16=0x{sum:04X})...",
        body.len()
    )));

    let mut wire = Vec::with_capacity(1 + body.len() + 2);
    wire.push(0x5A);
    wire.extend_from_slice(&body);
    wire.push((sum >> 8) as u8);
    wire.push((sum & 0xFF) as u8);

    let mut last_err = String::new();
    for attempt in 0..3 {
        br.drain_ready();
        let chunks: Vec<&[u8]> = wire.chunks(256).collect();
        let mut chunk_err = None;
        for (idx, chunk) in chunks.iter().enumerate() {
            br.kline_tx(chunk)?;
            let is_last = idx + 1 == chunks.len();
            if !is_last {
                if let Err(e) = s0_wait_byte(br, chunk.len(), &[], Duration::from_millis(1500)) {
                    chunk_err = Some(e.to_string());
                    break;
                }
            } else {
                match s0_wait_s1_handoff(br, chunk.len(), Duration::from_millis(2000)) {
                    Ok(true) => return Ok(()),
                    Ok(false) => chunk_err = Some("Stage 0 sum16 NACK ('E')".into()),
                    Err(e) => chunk_err = Some(e.to_string()),
                }
            }
        }
        if let Some(e) = chunk_err {
            last_err = e;
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    bail!("SBL Stage 0 upload of Stage 1 body failed after 3 tries ({last_err})")
}

pub(crate) fn upload_stage2_from_s1<'a>(
    br: &'a mut Bridge,
    flash_size: u32,
    sram_size: u32,
    skip_echo: usize,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    let (transport, _p) =
        upload_stage2_into_bridge_inner(br, skip_echo, false, kline_only, None, sink)?;
    Ok(SblSession {
        br,
        transport,
        flash_size,
        sram_size,
        sink,
        disarmed: false,
        stats: SblStats::default(),
        verbose_retries: false,
    })
}

fn upload_stage2_after_s0<'a>(
    br: &'a mut Bridge,
    flash_size: u32,
    sram_size: u32,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    let (transport, _p) =
        upload_stage2_into_bridge_inner(br, 0, true, kline_only, None, sink)?;
    Ok(SblSession {
        br,
        transport,
        flash_size,
        sram_size,
        sink,
        disarmed: false,
        stats: SblStats::default(),
        verbose_retries: false,
    })
}

impl<'a> SblSession<'a> {
    /// Enter transient SRAM SBL on an ALREADY-OPEN OEM mfg session (after `mfg_enter` + `detect_flash_top`).
    ///
    /// When the module's tight SRAM layout overlaps the primary Stage 1 staging window (e.g. 4 KB `805.3`
    /// with `desc = 0x00400DC6 > 0x00400C00`), Stage 0 is **never** chosen automatically: callers must
    /// explicitly pass `allow_stage0 = true` (CLI `--stage0`), otherwise this returns an error.
    pub(crate) fn connect_transient_on_live_mfg(
        br: &'a mut Bridge,
        flash_size: u32,
        kline_only: bool,
        allow_stage0: bool,
        sink: Sink<'a>,
    ) -> Result<Self> {
        let stage1 = masm::assemble(STAGE1_ASM).map_err(|e| anyhow!("STAGE1_ASM error: {e}"))?;
        ensure!(stage1.len() <= 672, "STAGE1_ASM {} B exceeds 672 B limit", stage1.len());

        let raise3 = ops::mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
        let rr = ops::mfg_tx_one(br, &raise3, sink);
        match ops::mfg_parse_reply(&rr, &raise3) {
            Some((0x66, p)) => sink(Event::Log(format!(
                "  level raise: level {}",
                p.iter().map(|&b| b as char).collect::<String>()
            ))),
            _ => sink(Event::Log("  level raise: no 'f' reply; continuing.".into())),
        }

        let layout = ops::detect_sram_layout(br, Some(sink));
        let sram_size = layout.sram_end - 0x0040_0000;
        let desc = ops::mailbox_discover(br, layout, sink)
            .ok_or_else(|| anyhow!("SBL connect: mailbox discovery failed"))?;
        let (toucan, _was_halted) = ops::detect_toucan_channel(br, layout, desc, sink)?;
        let lfsr_tok_addr = discover_lfsr_tok_addr(br, layout, desc, sink)?;

        let mbox = layout.mbox_addr;
        let args = [toucan.base_addr(), flash_size, sram_size, lfsr_tok_addr];

        if layout.primary_window_fits_desc(desc) {
            let staged = ops::stage_routine_auto(br, layout, desc, &stage1, kline_only, false, sink)?
                .ok_or_else(|| anyhow!("SBL connect: failed to stage Stage 1 ({} B)", stage1.len()))?;

            // Write Stage 1 MBOX args: [toucan_base, flash_size, sram_size, lfsr_tok_addr]
            for (i, &a) in args.iter().enumerate() {
                let got = ops::write_word_verified(br, mbox + (i as u32) * 4, a);
                ensure!(got == a, "SBL Stage 1 arg{i} verify failed (wrote 0x{a:08X}, read 0x{got:08X})");
            }

            sink(Event::Log(format!(
                "SBL: launching Stage 1 ({} B, {}, flash={} KB, SRAM={} KB)...",
                stage1.len(),
                toucan.label(),
                flash_size / 1024,
                sram_size / 1024
            )));

            // Trigger O-exec -> Stage 1 sends [0xA5, 'S', '1']
            br.drain_ready();
            br.kline_tx(&staged.o_exec)?;
            upload_stage2_from_s1(br, flash_size, sram_size, staged.o_exec.len(), kline_only, sink)
        } else if allow_stage0 {
            // Explicit tight-SRAM Stage 0 path (e.g. 4 KB 805.3 with desc=0x00400DC6 > primary 0x00400C00):
            // stage compact Stage 0 in the static DATA window, stream 512 B s1_body -> 0x00400040.
            let stage0 = masm::assemble(STAGE0_ASM).map_err(|e| anyhow!("STAGE0_ASM error: {e}"))?;
            let staged = ops::stage_takeover_kline(br, layout, desc, &stage0, sink)?
                .ok_or_else(|| anyhow!("SBL connect: failed to stage Stage 0 ({} B)", stage0.len()))?;

            for (i, &a) in args.iter().enumerate() {
                let got = ops::write_word_verified(br, mbox + (i as u32) * 4, a);
                ensure!(got == a, "SBL Stage 0 arg{i} verify failed (wrote 0x{a:08X}, read 0x{got:08X})");
            }

            sink(Event::Log(format!(
                "SBL: launching explicit --stage0 loader ({} B, {}, flash={} KB, SRAM={} KB)...",
                stage0.len(),
                toucan.label(),
                flash_size / 1024,
                sram_size / 1024
            )));

            br.drain_ready();
            br.kline_tx(&staged.o_exec)?;
            upload_s1_from_s0(br, staged.o_exec.len(), sink)?;
            upload_stage2_after_s0(br, flash_size, sram_size, kline_only, sink)
        } else {
            bail!(
                "SBL connect: tight SRAM layout (desc=0x{desc:08X} on {} KB SRAM overlaps primary Stage 1 window); automatic Stage 0 fallback is disabled — pass --stage0 to explicitly opt in",
                sram_size / 1024
            )
        }
    }

    pub fn log(&mut self, msg: String) {
        (self.sink)(Event::Log(msg));
    }

    pub fn transact(&mut self, cmd: u8, payload: &[u8], timeout: Duration) -> Result<(u8, Vec<u8>)> {
        let idempotent = matches!(
            cmd,
            CMD_PING | CMD_CRC_BLOCK | CMD_CHECK_FF | CMD_READ_MEM | CMD_READ_SHADOW
        );
        const MAX_RETRIES: usize = 10;
        let log_retry_from: usize = if self.verbose_retries { 1 } else { 5 };
        let max_attempts = MAX_RETRIES + 1;
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..max_attempts {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(25));
                self.br.drain_ready();
            }
            let res = match self.transport {
                SblTransport::Kline => kline_transact(self.br, cmd, payload, timeout),
                SblTransport::Can => {
                    self.br.drain_ready();
                    can_send_packet(self.br, cmd, payload)?;
                    can_recv_packet(self.br, timeout)
                }
            };
            match res {
                // ST_ERR_CRC is returned by the MCU BEFORE executing the command (bad K-line frame CRC
                // or staging-buffer CRC check), so retrying it is safe for all commands.
                Ok((ST_ERR_CRC, _)) if attempt + 1 < max_attempts => {
                    self.stats.cmd_retries += 1;
                    self.stats.cmd_crc_retries += 1;
                    if attempt + 1 >= log_retry_from {
                        self.log(format!(
                            "  SBL {:?} cmd 0x{cmd:02X} MCU bad-CRC reply, retry {}/{}...",
                            self.transport,
                            attempt + 1,
                            MAX_RETRIES
                        ));
                    }
                    last_err = Some(anyhow!("MCU reported ST_ERR_CRC on cmd 0x{cmd:02X}"));
                }
                Ok(v) => return Ok(v),
                Err(e) if idempotent && attempt + 1 < max_attempts => {
                    self.stats.cmd_retries += 1;
                    if attempt + 1 >= log_retry_from {
                        self.log(format!(
                            "  SBL {:?} cmd 0x{cmd:02X} transient error ({e}), retry {}/{}...",
                            self.transport,
                            attempt + 1,
                            MAX_RETRIES
                        ));
                    }
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("SBL cmd 0x{cmd:02X} failed")))
    }

    pub fn ping(&mut self) -> Result<PingInfo> {
        let (st, rep) = self.transact(CMD_PING, &[], Duration::from_millis(1000))?;
        Self::decode_ping(st, &rep)
    }

    /// Single-attempt `PING` with no retries (used for fast post-failure wedge diagnostics).
    pub fn ping_once(&mut self, timeout: Duration) -> Result<PingInfo> {
        let (st, rep) = match self.transport {
            SblTransport::Kline => kline_transact(self.br, CMD_PING, &[], timeout)?,
            SblTransport::Can => {
                self.br.drain_ready();
                can_send_packet(self.br, CMD_PING, &[])?;
                can_recv_packet(self.br, timeout)?
            }
        };
        Self::decode_ping(st, &rep)
    }

    fn decode_ping(st: u8, rep: &[u8]) -> Result<PingInfo> {
        ensure!(st == ST_OK && rep.len() >= 18, "PING failed: {} ({} B)", status_str(st), rep.len());
        Ok(PingInfo {
            version: u16::from_be_bytes([rep[0], rep[1]]),
            cir: u16::from_be_bytes([rep[2], rep[3]]),
            flash_kb: u16::from_be_bytes([rep[4], rep[5]]),
            sram_kb: u16::from_be_bytes([rep[6], rep[7]]),
            epee: rep[8] != 0,
            transport: if rep[9] == 0 { SblTransport::Kline } else { SblTransport::Can },
            asic_kicks: u32::from_be_bytes([rep[10], rep[11], rep[12], rep[13]]),
            fault_pc: u32::from_be_bytes([rep[14], rep[15], rep[16], rep[17]]),
        })
    }

    pub fn can_probe(&mut self, timeout_ms: u16) -> Result<bool> {
        ensure!(self.transport == SblTransport::Kline, "can_probe must be called while on K-line");
        self.br.can_open(false)?;
        // Filter Gauge.S CAN RX to 0x6C1 only (FW >= 0x0019) so ~700 fps live-car PT-CAN traffic
        // is dropped on-device before USB-CDC, preventing full-duplex TinyUSB IN/OUT collisions.
        let _ = self.br.can_filter(CAN_ID_RESP, 0x07FF);
        std::thread::sleep(Duration::from_millis(15));
        self.br.drain_ready();

        let pay = [(timeout_ms >> 8) as u8, (timeout_ms & 0xFF) as u8];
        let frame = encode_kline_frame(CMD_CAN_PROBE, &pay);
        self.br.kline_tx(&frame)?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64 + 400);
        let mut kl_rx: Vec<u8> = Vec::new();
        let mut ack_sent = false;
        while Instant::now() < deadline {
            if let Some(f) = self.br.poll()? {
                if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 3 {
                    let id = u16::from_le_bytes([f.payload[0], f.payload[1]]);
                    let dlc = f.payload[2] as usize;
                    if id == CAN_ID_RESP && f.payload.len() >= 3 + dlc {
                        let d = &f.payload[3..3 + dlc];
                        if !ack_sent && d.len() >= 4 && &d[..4] == b"PROB" {
                            self.br.can_tx(CAN_ID_CMD, b"ACK\0\0\0\0\0")?;
                            ack_sent = true;
                        } else if ack_sent && d.len() >= 5 && d[0] == 0x00 && d[1] == ST_OK && d[4] == 1 {
                            self.transport = SblTransport::Can;
                            return Ok(true);
                        }
                    }
                } else if f.cmd == proto::EVT_KLINE_RX {
                    kl_rx.extend_from_slice(&f.payload);
                    if kl_rx.len() >= frame.len() {
                        if let Some((ST_OK, rep)) = parse_kline_reply(&kl_rx[frame.len()..]) {
                            if rep.first() == Some(&0) {
                                self.br.can_close().ok();
                                return Ok(false);
                            }
                        }
                    }
                }
            }
        }
        self.br.can_close().ok();
        if let Ok(p) = self.ping() {
            self.log(format!(
                "  CAN_PROBE diag PING: kicks={}, fault_pc=0x{:08X}, transport={:?}",
                p.asic_kicks, p.fault_pc, p.transport
            ));
        }
        bail!("CAN_PROBE timed out without CAN ACK or K-line fallback")
    }

    pub fn crc_block(&mut self, block_idx: u8) -> Result<(u32, u32)> {
        let (st, rep) = self.transact(CMD_CRC_BLOCK, &[block_idx], Duration::from_millis(3000))?;
        ensure!(st == ST_OK && rep.len() >= 8, "CRC_BLOCK({block_idx}) failed: {}", status_str(st));
        let crc = u32::from_be_bytes([rep[0], rep[1], rep[2], rep[3]]);
        let perr = u32::from_be_bytes([rep[4], rep[5], rep[6], rep[7]]);
        Ok((crc, perr))
    }

    pub fn check_ff(&mut self, block_idx: u8) -> Result<u32> {
        let (st, rep) = self.transact(CMD_CHECK_FF, &[block_idx], Duration::from_millis(3000))?;
        ensure!(st == ST_OK && rep.len() >= 4, "CHECK_FF({block_idx}) failed: {}", status_str(st));
        Ok(u32::from_be_bytes([rep[0], rep[1], rep[2], rep[3]]))
    }

    pub fn erase_block(&mut self, block_idx: u8, flags: u8, unlock: u32) -> Result<(u16, u16, u8)> {
        let mut pay = [0u8; 6];
        pay[0] = block_idx;
        pay[1] = flags;
        pay[2..6].copy_from_slice(&unlock.to_be_bytes());
        let (st, rep) = self.transact(CMD_ERASE_BLOCK, &pay, Duration::from_millis(10000))?;
        ensure!(st == ST_OK && rep.len() >= 5, "ERASE_BLOCK({block_idx}) failed: {}", status_str(st));
        let pm = u16::from_be_bytes([rep[0], rep[1]]);
        let pp = u16::from_be_bytes([rep[2], rep[3]]);
        let sh = rep[4];
        Ok((pm, pp, sh))
    }

    /// Read full 512 B shadow row for CMFR bank `bank_idx` (0 or 1):
    /// returns `[0..256]` = main shadow (`0x00..0xFF`), `[256..512]` = parity shadow (`128 × u16`).
    /// Also arms the MCU `shadow_read_mask` gate required before `ERASE_BLOCK(0)` / `ERASE_BLOCK(8)`.
    pub fn read_shadow(&mut self, bank_idx: u8) -> Result<[u8; 512]> {
        let mut out = [0u8; 512];
        for which in 0u8..2 {
            for chunk in 0u16..2 {
                let off = chunk * 128;
                let len = 128u16;
                let pay = [
                    bank_idx,
                    which,
                    (off >> 8) as u8,
                    (off & 0xFF) as u8,
                    (len >> 8) as u8,
                    (len & 0xFF) as u8,
                ];
                let (st, rep) = self.transact(CMD_READ_SHADOW, &pay, Duration::from_millis(1500))?;
                ensure!(
                    st == ST_OK && rep.len() == len as usize,
                    "READ_SHADOW(bank={bank_idx}, which={which}, off=0x{off:02X}) failed: {}",
                    status_str(st)
                );
                let dst = (which as usize) * 256 + (off as usize);
                out[dst..dst + 128].copy_from_slice(&rep);
            }
        }
        Ok(out)
    }

    /// Recovery-only explicit shadow row restore from a 512 B backup (`256 B main + 256 B parity`).
    pub fn prog_shadow(&mut self, bank_idx: u8, shadow_512: &[u8; 512]) -> Result<u32> {
        let crc = self.load_buf(0, shadow_512)?;
        let mut pay = [0u8; 9];
        pay[0] = bank_idx;
        pay[1..5].copy_from_slice(&crc.to_be_bytes());
        pay[5..9].copy_from_slice(&UNLOCK_SHADOW_TOKEN.to_be_bytes());
        let (st, rep) = self.transact(CMD_PROG_SHADOW, &pay, Duration::from_millis(6000))?;
        ensure!(
            st == ST_OK && rep.len() >= 4,
            "PROG_SHADOW(bank={bank_idx}) failed: {}",
            status_str(st)
        );
        Ok(u32::from_be_bytes([rep[0], rep[1], rep[2], rep[3]]))
    }

    /// Parallel multi-block 64 B page programming across `block_mask` within CMFR bank `bank_idx`.
    /// Caller must have loaded `popcount(block_mask) * 64` bytes into `LOAD_BUF` offset 0.
    pub fn prog_multi(
        &mut self,
        bank_idx: u8,
        block_mask: u8,
        page_off: u16,
        exp_crc32: u32,
        unlock: u32,
    ) -> Result<(u16, u16)> {
        let mut pay = [0u8; 12];
        pay[0] = bank_idx;
        pay[1] = block_mask;
        pay[2..4].copy_from_slice(&page_off.to_be_bytes());
        pay[4..8].copy_from_slice(&exp_crc32.to_be_bytes());
        pay[8..12].copy_from_slice(&unlock.to_be_bytes());
        let (st, rep) = self.transact(CMD_PROG_MULTI, &pay, Duration::from_millis(6000))?;
        ensure!(
            st == ST_OK && rep.len() >= 4,
            "PROG_MULTI(bank={bank_idx}, mask=0x{block_mask:02X}, off=0x{page_off:04X}) failed: {}",
            status_str(st)
        );
        let pp = u16::from_be_bytes([rep[0], rep[1]]);
        let pm = u16::from_be_bytes([rep[2], rep[3]]);
        Ok((pp, pm))
    }

    /// Stream `data` (up to `SBL_BUF_SIZE = 512 B`) into `0x00400100 + off` and verify CRC32.
    pub fn load_buf(&mut self, off: u16, data: &[u8]) -> Result<u32> {
        ensure!(off as usize + data.len() <= SBL_BUF_SIZE, "load_buf exceeds 512 B buffer");
        let exp_crc = ieee_crc32(data);
        match self.transport {
            SblTransport::Kline => {
                let mut pos = 0usize;
                while pos < data.len() {
                    let take = (data.len() - pos).min(256);
                    let chunk_off = off + pos as u16;
                    let mut pay = Vec::with_capacity(2 + take);
                    pay.push((chunk_off & 0xFF) as u8);
                    pay.push((chunk_off >> 8) as u8);
                    pay.extend_from_slice(&data[pos..pos + take]);
                    let chunk_crc = ieee_crc32(&data[pos..pos + take]);
                    let mut ok = false;
                    const LOAD_MAX_RETRIES: usize = 10;
                    let log_retry_from: usize = if self.verbose_retries { 1 } else { 5 };
                    for attempt in 0..=LOAD_MAX_RETRIES {
                        if attempt > 0 {
                            std::thread::sleep(Duration::from_millis(25));
                            self.br.drain_ready();
                        }
                        match kline_transact(self.br, CMD_LOAD_BUF, &pay, Duration::from_millis(1500)) {
                            Ok((ST_OK, rep))
                                if rep.len() >= 4
                                    && u32::from_be_bytes([rep[0], rep[1], rep[2], rep[3]]) == chunk_crc =>
                            {
                                ok = true;
                                break;
                            }
                            Ok((st, _)) if attempt < LOAD_MAX_RETRIES => {
                                self.stats.load_buf_retries += 1;
                                if st == ST_ERR_CRC {
                                    self.stats.load_buf_crc_retries += 1;
                                }
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  K-line LOAD_BUF @+0x{chunk_off:04X} status {}, retry {}/{LOAD_MAX_RETRIES}...",
                                        status_str(st),
                                        attempt + 1
                                    ));
                                }
                            }
                            Err(e) if attempt < LOAD_MAX_RETRIES => {
                                self.stats.load_buf_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  K-line LOAD_BUF @+0x{chunk_off:04X} error ({e}), retry {}/{LOAD_MAX_RETRIES}...",
                                        attempt + 1
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                    ensure!(ok, "K-line LOAD_BUF @+0x{chunk_off:04X} failed after {} attempts", LOAD_MAX_RETRIES + 1);
                    pos += take;
                }
                Ok(exp_crc)
            }
            SblTransport::Can => {
                const LOAD_MAX_RETRIES: usize = 10;
                let log_retry_from: usize = if self.verbose_retries { 1 } else { 5 };
                for attempt in 0..=LOAD_MAX_RETRIES {
                    let len = data.len() as u16;
                    let req = [
                        (off & 0xFF) as u8,
                        (off >> 8) as u8,
                        (len & 0xFF) as u8,
                        (len >> 8) as u8,
                    ];
                    self.br.drain_ready();
                    can_send_packet(self.br, CMD_LOAD_BUF, &req)?;
                    match can_recv_packet(self.br, Duration::from_millis(500)) {
                        Ok((ST_OK, _)) => {}
                        Ok((st, _)) => {
                            if attempt < LOAD_MAX_RETRIES {
                                self.stats.load_buf_retries += 1;
                                self.stats.load_buf_ack_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  CAN LOAD_BUF ready ACK {}, retry {}/{LOAD_MAX_RETRIES}...",
                                        status_str(st),
                                        attempt + 1
                                    ));
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            continue;
                        }
                        Err(e) => {
                            if attempt < LOAD_MAX_RETRIES {
                                self.stats.load_buf_retries += 1;
                                self.stats.load_buf_ack_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  CAN LOAD_BUF ready ACK error ({e}), retry {}/{LOAD_MAX_RETRIES}...",
                                        attempt + 1
                                    ));
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            continue;
                        }
                    }

                    let mut pos = 0usize;
                    let mut slot = 0u16;
                    while pos < data.len() {
                        let mut frame = [0u8; 8];
                        let take = (data.len() - pos).min(8);
                        frame[..take].copy_from_slice(&data[pos..pos + take]);
                        self.br.can_tx(CAN_ID_BULK_BASE + slot, &frame)?;
                        slot = (slot + 1) & 0x1F;
                        pos += 8;
                        // Pace every 2 frames with a 2 ms pause so TouCAN MB15 ID re-arming stays
                        // well clear of arbitration bunching on a busy live car PT-CAN bus.
                        if (slot & 1) == 0 && pos < data.len() {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }

                    match can_recv_packet(self.br, Duration::from_millis(1000)) {
                        Ok((ST_OK, rep)) if rep.len() >= 4 => {
                            let got = u32::from_be_bytes([rep[0], rep[1], rep[2], rep[3]]);
                            if got == exp_crc {
                                return Ok(got);
                            }
                            if attempt < LOAD_MAX_RETRIES {
                                self.stats.load_buf_retries += 1;
                                self.stats.load_buf_crc_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  CAN LOAD_BUF CRC mismatch (got 0x{got:08X}, exp 0x{exp_crc:08X}), retry {}/{LOAD_MAX_RETRIES}...",
                                        attempt + 1
                                    ));
                                }
                            }
                        }
                        Ok((st, _)) => {
                            if attempt < LOAD_MAX_RETRIES {
                                self.stats.load_buf_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  CAN LOAD_BUF status {}, retry {}/{LOAD_MAX_RETRIES}...",
                                        status_str(st),
                                        attempt + 1
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            if attempt < LOAD_MAX_RETRIES {
                                self.stats.load_buf_retries += 1;
                                if attempt + 1 >= log_retry_from {
                                    self.log(format!(
                                        "  CAN LOAD_BUF error ({e}), retry {}/{LOAD_MAX_RETRIES}...",
                                        attempt + 1
                                    ));
                                }
                            }
                        }
                    }
                }
                bail!("CAN LOAD_BUF failed after {} attempts", LOAD_MAX_RETRIES + 1)
            }
        }
    }

    pub fn prog_buf(&mut self, flash_addr: u32, len: u16, exp_crc32: u32, unlock: u32) -> Result<(u16, u16)> {
        let mut pay = [0u8; 14];
        pay[0..4].copy_from_slice(&flash_addr.to_be_bytes());
        pay[4..6].copy_from_slice(&len.to_be_bytes());
        pay[6..10].copy_from_slice(&exp_crc32.to_be_bytes());
        pay[10..14].copy_from_slice(&unlock.to_be_bytes());
        let (st, rep) = match self.transact(CMD_PROG_BUF, &pay, Duration::from_millis(6000)) {
            Ok(v) => v,
            Err(e) => {
                if let Ok(p) = self.ping() {
                    self.log(format!(
                        "  PROG_BUF diag PING: kicks={}, fault_pc=0x{:08X}",
                        p.asic_kicks, p.fault_pc
                    ));
                }
                return Err(e);
            }
        };
        ensure!(
            st == ST_OK && rep.len() >= 4,
            "PROG_BUF(0x{flash_addr:08X}, {len} B) failed: {}",
            status_str(st)
        );
        let pp = u16::from_be_bytes([rep[0], rep[1]]);
        let pm = u16::from_be_bytes([rep[2], rep[3]]);
        Ok((pp, pm))
    }

    pub fn read_mem(&mut self, addr: u32, len: u16) -> Result<Vec<u8>> {
        ensure!(len <= 256, "read_mem len must be <= 256");
        let mut pay = [0u8; 6];
        pay[0..4].copy_from_slice(&addr.to_be_bytes());
        pay[4..6].copy_from_slice(&len.to_be_bytes());
        let (st, rep) = self.transact(CMD_READ_MEM, &pay, Duration::from_millis(1500))?;
        ensure!(st == ST_OK && rep.len() == len as usize, "READ_MEM failed: {}", status_str(st));
        Ok(rep)
    }

    pub fn reboot(&mut self, mode: u8) -> Result<()> {
        let (st, _) = self.transact(CMD_REBOOT, &[mode], Duration::from_millis(1000))?;
        ensure!(st == ST_OK, "REBOOT({mode}) failed: {}", status_str(st));
        Ok(())
    }

    /// K-line only: request `SET_BAUD(div)`, switch host UART to `baud`, send `0x55` probe,
    /// wait for `0xAA` confirm (MCU reverts to previous baud automatically after 200 ms if missed).
    pub fn set_baud(&mut self, div: u16, baud: u32) -> Result<bool> {
        ensure!(self.transport == SblTransport::Kline, "set_baud requires K-line transport");
        let pay = [(div >> 8) as u8, (div & 0xFF) as u8];
        let (st, _) = self.transact(CMD_SET_BAUD, &pay, Duration::from_millis(1000))?;
        if st != ST_OK {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(15));
        self.br.kline_open_fmt(baud, 1)?; // 8N1 (matches SBL/RBL SCI1 SCC1R1=0x000C)
        std::thread::sleep(Duration::from_millis(15));
        self.br.drain_ready();
        self.br.kline_tx(&[0x55])?;
        let deadline = Instant::now() + Duration::from_millis(150);
        let mut rx: Vec<u8> = Vec::new();
        while Instant::now() < deadline {
            if let Some(f) = self.br.poll()? {
                if f.cmd == proto::EVT_KLINE_RX {
                    rx.extend_from_slice(&f.payload);
                    if rx.len() > 1 && rx[1..].contains(&0xAA) {
                        return Ok(true);
                    }
                }
            }
        }
        // Wait for MCU 200 ms revert timeout and restore 9600 8N1
        std::thread::sleep(Duration::from_millis(120));
        self.br.kline_open_fmt(9600, 1)?;
        Ok(false)
    }

    /// Layer 2 -> Layer 1 in-session SRAM handoff (`0x0E CHAIN_SRAM`).
    /// Loads `s1_body` into `0x00400040`, verifies CRC32 + `UNLOCK_SELF_TOKEN`, jumps into SRAM
    /// with live Safety ASIC keep-alive, streams `STAGE2_ASM` into `0x00400240`, and transitions
    /// `self` in-place to the live Layer 1 SRAM session (zero ignition cycle, zero OEM mfg knock!).
    pub fn chain_to_layer1(&mut self, kline_only: bool) -> Result<()> {
        self.chain_to_layer1_with_baud(kline_only, None)
    }

    pub fn chain_to_layer1_with_baud(
        &mut self,
        kline_only: bool,
        post_exec_baud: Option<u32>,
    ) -> Result<()> {
        let body = stage1_body_bytes()?;
        let crc = self.load_buf(0, &body)?;
        let mut pay = [0u8; 8];
        pay[0..4].copy_from_slice(&crc.to_be_bytes());
        pay[4..8].copy_from_slice(&UNLOCK_SELF_TOKEN.to_be_bytes());
        let (st, _) = self.transact(CMD_CHAIN_SRAM, &pay, Duration::from_millis(1000))?;
        ensure!(st == ST_OK, "CHAIN_SRAM failed: {}", status_str(st));

        // s1_body speaks K-line at whatever SCI1 baud is already active (9600 after CAN upgrade,
        // or stepped-up K-line baud). Close CAN so K-line carries the 'S1' banner & Stage 2 upload.
        self.br.can_close().ok();
        self.transport = SblTransport::Kline;
        self.log("RBL: CHAIN_SRAM accepted - receiving Stage 1 'S1' banner in SRAM...".into());
        let (transport, _) =
            upload_stage2_into_bridge_baud(self.br, 0, kline_only, post_exec_baud, self.sink)?;
        self.transport = transport;
        Ok(())
    }

    /// Disarm automatic `Drop` teardown before releasing `br` for a `REBOOT(mode=1)` handoff.
    pub fn disarm(&mut self) {
        self.disarmed = true;
    }

    /// Clean session close: sends `REBOOT(mode=0)` so stock/app firmware resumes and cleanly
    /// executes KL15 power-down (releasing the Safety ASIC KL30 self-hold), then drops KL15 relay.
    pub fn close(mut self) {
        self.disarmed = true;
        let _ = self.reboot(0);
        std::thread::sleep(Duration::from_millis(120));
        self.br.can_close().ok();
        ops::mfg_session_teardown(self.br, self.sink);
    }

    /// Clean session exit into the normal application WITHOUT dropping KL15/relay: sends
    /// `REBOOT(mode=0)`, waits 120 ms for startup, closes CAN + K-line, and leaves ignition ON
    /// so the user can immediately interact with the running module (KWP, CAN, NVM, etc.).
    pub fn close_keep_ign(mut self) {
        self.disarmed = true;
        let _ = self.reboot(0);
        std::thread::sleep(Duration::from_millis(120));
        self.br.can_close().ok();
        self.br.kline_close().ok();
    }

    /// Hard close without `REBOOT(mode=0)` (used only for simulated power-loss drills).
    pub fn close_hard(mut self) {
        self.disarmed = true;
        self.br.can_close().ok();
        ops::mfg_session_teardown(self.br, self.sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lfsr_scan_stub_assembles() {
        let bin = masm::assemble(LFSR_SCAN_STUB_ASM).expect("LFSR_SCAN_STUB_ASM must assemble");
        assert!(bin.len() <= 200, "LFSR_SCAN_STUB_ASM unexpectedly large: {} B", bin.len());
        assert_eq!(&bin[bin.len() - 2..], &[0x00, 0xCF]);
        eprintln!("LFSR_SCAN_STUB_ASM: {} B", bin.len());
    }

    #[test]
    fn stage0_assembles_and_fits_tight_4kb_data_window() {
        let bin = masm::assemble(STAGE0_ASM).expect("STAGE0_ASM must assemble cleanly");
        eprintln!("STAGE0_ASM total: {} B", bin.len());
        let l4 = ops::SramLayout::sram_4k();
        let prol4 = 16usize; // exact r5=0x00400EA8 prologue length
        let padded = ((bin.len() + prol4 + 3) & !3) as u32;
        let ceiling = l4.sram_end & !3;
        let floor = (l4.mbox_addr + 16).max((0x0040_0DC6u32 + 6 + 3) & !3);
        let max_fit = ceiling - floor;
        assert!(
            padded <= max_fit,
            "STAGE0_ASM ({} B + {prol4} B prologue -> {padded} B) exceeds {max_fit} B 805.3 takeover window 0x{floor:08X}..0x{ceiling:08X}",
            bin.len()
        );
        let stage_addr = (ceiling - padded) & !3;
        assert_eq!(stage_addr % 4, 0);
        assert!(stage_addr >= 0x0040_0DC6 + 6);
        assert!(stage_addr >= l4.mbox_addr + 16);
    }

    #[test]
    fn stage1_assembles_and_fits_4kb_ceiling() {
        let bin = masm::assemble(STAGE1_ASM).expect("STAGE1_ASM must assemble cleanly");
        eprintln!("STAGE1_ASM total: {} B", bin.len());
        assert!(
            bin.len() <= 672,
            "STAGE1_ASM is {} B, exceeds 672 B 4 KB CAN-loader ceiling",
            bin.len()
        );
        let reloc_marker = b"\x12\xF2\x21\xB2"; // mov r2, r15; addi r2, 28
        let pc_off = bin
            .windows(4)
            .position(|w| w == reloc_marker)
            .expect("s1_pc self-relocation header not found");
        let body_len = bin.len() - (pc_off + 28);
        eprintln!("STAGE1_ASM relocated body: {} B (<= 512 B)", body_len);
        assert!(
            body_len <= 512,
            "STAGE1_ASM relocated body is {body_len} B, exceeds 512 B copy count"
        );
        let uploaded_len = (bin.len() + 7) & !7;
        assert!(
            pc_off + 28 + 256 * 2 <= uploaded_len,
            "STAGE1_ASM self-reloc copy would read past uploaded image ({} > {})",
            pc_off + 28 + 256 * 2,
            uploaded_len
        );
        assert_eq!(bin[pc_off + 26], 0x00, "expected jmp r4 hi byte");
        assert_eq!(bin[pc_off + 27], 0xC4, "expected jmp r4 lo byte");
    }

    #[test]
    fn stage2_assembles_and_fits_4kb_budget() {
        let bin = masm::assemble(STAGE2_ASM).expect("STAGE2_ASM must assemble cleanly");
        eprintln!("STAGE2_ASM total: {} B (<= {} B)", bin.len(), SBL_STAGE2_MAX);
        assert!(
            bin.len() <= SBL_STAGE2_MAX,
            "STAGE2_ASM is {} B, exceeds {SBL_STAGE2_MAX} B uniform 4 KB SRAM budget",
            bin.len()
        );
    }

    #[test]
    fn kline_frame_roundtrip_and_crc32_vector() {
        assert_eq!(ieee_crc32(b"123456789"), 0xCBF4_3926);

        let payload = [0x53u8, 0x31];
        let hdr = [ST_OK, 2, 0];
        let crc = proto::crc16(&payload, proto::crc16(&hdr, 0xFFFF));
        let mut wire = vec![0x5A, 0x10, 0x00, 0x00, 0x00, 0x00];
        wire.push(0xA5);
        wire.extend_from_slice(&hdr);
        wire.extend_from_slice(&payload);
        wire.push((crc >> 8) as u8);
        wire.push((crc & 0xFF) as u8);
        let (st, got) = parse_kline_reply(&wire).expect("must parse reply past echo");
        assert_eq!(st, ST_OK);
        assert_eq!(got, b"S1");
    }
}
