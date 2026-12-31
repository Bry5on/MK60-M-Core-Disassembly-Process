//! MK60 Layer 2 Persistent Flash Recovery Bootloader (Phase 3).
//!
//! Lives in the **second-to-last 32 KB flash block** (`sbl_base = flash_size - 0x10000`,
//! i.e. `0x00030000` on 256 KB `862.3` and `0x00070000` on 512 KB `817.3`/`813.3`).
//!
//! Architecture:
//! - **`RBL_FLASH_ASM`** executes directly from `sbl_base` (32 KB flash budget, 100% PIC):
//!   - Self-contained cold-boot init (`SYPCR=0x10`, FMPLL `28.000 MHz`, full 4 KB SRAM zero,
//!     GPT `4.0 us/tick`, QSPI + Safety ASIC `0x05 -> 0x81 -> LFSR`, `SCI1` 9600 8N1).
//!   - Validates Block 0 metadata (`0x00000204`, `"MK60"`, IEEE CRC32) and `*(u32*)orig_vec0`.
//!   - Runs 180 ms 2-way K-line knock (indefinite wait if app invalid or pre-hook self-test!).
//!   - On timeout (app valid): restores `SCI1`, `GPT`, `VBR=0`, `SYNCR` RFD=1 and jumps to `orig_vec0`.
//!   - On valid knock: sends cold-boot Safety ASIC CAN transceiver enable table, enters full
//!     Layer 2 SBL command loop (`PING`, `SET_BAUD`, `CAN_PROBE`, `CRC_BLOCK`, `CHECK_FF`,
//!     `ERASE_BLOCK` with enforced `READ_SHADOW` + atomic Block 0/8 shadow save/erase/restore,
//!     `LOAD_BUF`, `PROG_BUF`, `PROG_MULTI`, `READ_MEM`, `READ_SHADOW`, `PROG_SHADOW`, `REBOOT`).
//! - **`RBL_HV_KERN_ASM`** (~1.4 KB) is copied to SRAM `0x00400240` at boot and executes 100%
//!   from SRAM whenever `SES == 1` or `SIE == 1` (zero flash fetches during CMFR HV/SIE ops!):
//!   ```text
//!   0x00400000..0x0040003F  (  64 B)  SRAM VBR (vec[0..15] -> 0x00400240 fault catcher)
//!   0x00400040..0x0040023F  ( 512 B)  Bulk Staging Buffer / Atomic 512 B Shadow Snapshot
//!   0x00400240..0x00400DFF  (3008 B)  SRAM HV/SIE Kernel (jump table at fixed +4 B slots)
//!   0x00400E00..0x00400E7F  ( 128 B)  SBL State Struct + payload scratch (r6 = 0x00400E00)
//!   0x00400E80..0x00400FFF  ( 384 B)  Supervisor Stack (SP = 0x00401000)
//!   ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, ensure, Context, Result};

use crate::bridge::{Bridge, LinkKind};
use crate::masm;
use crate::ops::{self, Event, Sink};
use crate::proto;
use crate::sbl::{
    self, ieee_crc32, SblSession, SblTransport, SHADOW_ST_HW_PRESERVED, SHADOW_ST_RESTORED,
    SBL_BUF_SIZE, UNLOCK_BLK0_TOKEN, UNLOCK_SELF_TOKEN,
};

pub const RBL_HEADER_MAGIC: u32 = 0x5242_4C33; // "RBL3"
pub const RBL_META_MAGIC: u32 = 0x4D4B_3630; // "MK60"
pub const RBL_META_ADDR: u32 = 0x0000_0204;
pub const RBL_META_SIZE: usize = 32;
pub const RBL_HV_KERN_MAX: usize = 3008;
pub const RBL_IMAGE_MAX: usize = 32768;

/// Hardware profile patched into the 32-byte header of Layer 2 at install time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RblConfig {
    pub sbl_base: u32,
    pub flash_size: u32,
    pub sram_size: u32,
    pub toucan_base: u32,
    pub asic_can_cmd: u16,
    pub asic_can_rec: u16,
}

impl RblConfig {
    /// Derive default Safety ASIC CAN enable words from detected TouCAN channel & flash size.
    /// - TouCAN A (`0x00FFFC80`, E46 512 KB `817.3`/`813.3`): dual-CAN `0x4E14` / `0x4ED4`.
    /// - TouCAN B (`0x007FFC80`, R50 256 KB `862.3`): single-CAN `0x4E00` / `0x4EC0`.
    pub fn from_detected(flash_size: u32, sram_size: u32, toucan_base: u32) -> Self {
        let dual_can = toucan_base == 0x00FF_FC80;
        Self {
            sbl_base: flash_size - 0x0001_0000,
            flash_size,
            sram_size,
            toucan_base,
            asic_can_cmd: if dual_can { 0x4E14 } else { 0x4E00 },
            asic_can_rec: if dual_can { 0x4ED4 } else { 0x4EC0 },
        }
    }
}

/// 32-byte big-endian metadata struct stored at `0x00000204..0x00000223` inside Block 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SblMeta {
    pub magic: u32,
    pub version: u16,
    pub flags: u16,
    pub orig_vec0: u32,
    pub orig_misr_02f8: u32,
    pub sbl_base: u32,
    pub flash_size: u32,
    pub reserved: u32,
    pub meta_crc32: u32,
}

impl SblMeta {
    pub fn new(orig_vec0: u32, orig_misr_02f8: u32, sbl_base: u32, flash_size: u32) -> Self {
        let mut m = Self {
            magic: RBL_META_MAGIC,
            version: sbl::SBL_VERSION,
            flags: 0,
            orig_vec0,
            orig_misr_02f8,
            sbl_base,
            flash_size,
            reserved: 0xFFFF_FFFF,
            meta_crc32: 0,
        };
        let bytes = m.encode_body();
        m.meta_crc32 = ieee_crc32(&bytes);
        m
    }

    fn encode_body(&self) -> [u8; 28] {
        let mut b = [0u8; 28];
        b[0..4].copy_from_slice(&self.magic.to_be_bytes());
        b[4..6].copy_from_slice(&self.version.to_be_bytes());
        b[6..8].copy_from_slice(&self.flags.to_be_bytes());
        b[8..12].copy_from_slice(&self.orig_vec0.to_be_bytes());
        b[12..16].copy_from_slice(&self.orig_misr_02f8.to_be_bytes());
        b[16..20].copy_from_slice(&self.sbl_base.to_be_bytes());
        b[20..24].copy_from_slice(&self.flash_size.to_be_bytes());
        b[24..28].copy_from_slice(&self.reserved.to_be_bytes());
        b
    }

    pub fn to_bytes(&self) -> [u8; RBL_META_SIZE] {
        let mut out = [0u8; RBL_META_SIZE];
        out[0..28].copy_from_slice(&self.encode_body());
        out[28..32].copy_from_slice(&self.meta_crc32.to_be_bytes());
        out
    }

    pub fn parse(raw: &[u8]) -> Result<Self> {
        ensure!(raw.len() >= RBL_META_SIZE, "SblMeta too short ({} B)", raw.len());
        let magic = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        ensure!(magic == RBL_META_MAGIC, "SblMeta bad magic 0x{magic:08X} (expected 0x{RBL_META_MAGIC:08X})");
        let meta_crc32 = u32::from_be_bytes([raw[28], raw[29], raw[30], raw[31]]);
        let calc = ieee_crc32(&raw[0..28]);
        ensure!(
            meta_crc32 == calc,
            "SblMeta CRC32 mismatch (stored 0x{meta_crc32:08X}, calc 0x{calc:08X})"
        );
        Ok(Self {
            magic,
            version: u16::from_be_bytes([raw[4], raw[5]]),
            flags: u16::from_be_bytes([raw[6], raw[7]]),
            orig_vec0: u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]),
            orig_misr_02f8: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
            sbl_base: u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]),
            flash_size: u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]),
            reserved: u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]),
            meta_crc32,
        })
    }
}

/// MK60 32-bit left-shift MISR (`poly = 0x00400007`, `seed = 0`, big-endian 32-bit words).
/// Verified exact on `862.3` (`0x1EC02D22`) and `817.3` (`0x854B0007`) for `[0x000, 0x2F8)`.
pub fn misr_range(buf: &[u8], start: usize, end: usize) -> u32 {
    let mut reg: u32 = 0;
    let mut off = start;
    while off + 4 <= end {
        let w = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let msb = (reg >> 31) & 1;
        reg = (reg << 1) ^ (if msb != 0 { 0x0040_0007 } else { 0 }) ^ w;
        off += 4;
    }
    reg
}

/// Result for one active MISR range inside an MK60 firmware image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MisrRangeCheck {
    pub index: usize,
    pub start: u32,
    pub end_excl: u32,
    pub stored: u32,
    pub computed: u32,
    pub ok: bool,
}

/// Summary of verifying (and optionally fixing) all MISR check words in an MK60 binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisrCheckReport {
    pub table_addr: u32,
    pub inclusive_end: bool,
    pub ranges: Vec<MisrRangeCheck>,
}

impl MisrCheckReport {
    pub fn all_ok(&self) -> bool {
        self.ranges.iter().all(|r| r.ok)
    }

    pub fn mismatched_count(&self) -> usize {
        self.ranges.iter().filter(|r| !r.ok).count()
    }
}

fn read_u32_be(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Locate the MK60 ROM MISR range table in `buf`.
/// Supports BOTH newer exclusive-end tables (`(0, 0x2F8)`, unused `(0, 8)` — `813.3/817.3/818.3/820.3`)
/// AND older inclusive-end tables (`(0, 0x2F4)`, unused `(0, 4)` — `811.3/862.3/870.3/872.3`, including
/// 9-record and multi-subrange tables).
fn find_misr_table(buf: &[u8]) -> Result<(usize, bool, Vec<(usize, u32, u32)>)> {
    let len = buf.len();
    ensure!(len >= 0x1000 && (len & 3) == 0, "Image size ({len} B) is too small or not 4-byte aligned");

    let try_at = |tbl: usize, inclusive: bool| -> Option<Vec<(usize, u32, u32)>> {
        let vec_end_raw: u32 = if inclusive { 0x2F4 } else { 0x2F8 };
        let unused_end: u32 = if inclusive { 4 } else { 8 };
        if tbl + 16 > len || (tbl & 3) != 0 {
            return None;
        }
        let s0 = read_u32_be(buf, tbl);
        let e0 = read_u32_be(buf, tbl + 4);
        if s0 != 0 || e0 != vec_end_raw {
            return None;
        }
        let mut active = vec![(0usize, 0u32, 0x2F8u32)];
        let mut saw_main = false;
        for i in 1..10usize {
            let off = tbl + i * 8;
            if off + 8 > len {
                break;
            }
            let s = read_u32_be(buf, off);
            let e = read_u32_be(buf, off + 4);
            if s == 0 && e == unused_end {
                continue;
            }
            if inclusive && (s as usize >= len || e as usize >= len) {
                // 9-record inclusive tables (Mini 862.3/870.3/872.3) end after record 8.
                if i == 9 && saw_main {
                    break;
                }
                return None;
            }
            if s < 0x300 || (s & 3) != 0 || (e & 3) != 0 {
                return None;
            }
            let end_excl = if inclusive {
                if e < s {
                    return None;
                }
                e.checked_add(4)?
            } else {
                if e <= s {
                    return None;
                }
                e
            };
            if (end_excl as usize) + 4 > len {
                return None;
            }
            saw_main = true;
            active.push((i, s, end_excl));
        }
        if saw_main {
            Some(active)
        } else {
            None
        }
    };

    // Fast path: known E46 table bases, then full 4-byte-aligned scan for both exclusive and inclusive formats.
    for &inclusive in &[false, true] {
        let vec_end_raw: u32 = if inclusive { 0x2F4 } else { 0x2F8 };
        let mut needle = [0u8; 8];
        needle[4..8].copy_from_slice(&vec_end_raw.to_be_bytes());
        let mut pos = 0usize;
        while pos + 8 <= len {
            if let Some(rel) = buf[pos..].windows(8).position(|w| w == needle) {
                let cand = pos + rel;
                if let Some(active) = try_at(cand, inclusive) {
                    return Ok((cand, inclusive, active));
                }
                pos = cand + 4;
            } else {
                break;
            }
        }
    }
    anyhow::bail!("Could not locate an MK60 MISR range table in this binary ({len} B)")
}

/// Verify all MISR-32 check words in an MK60 binary and fix any mismatched ones in place.
/// Returns a [`MisrCheckReport`] detailing every active range (with `stored` holding the original
/// check word before fixing, and `ok` indicating whether it already matched).
pub fn verify_and_fix_misr(buf: &mut [u8]) -> Result<MisrCheckReport> {
    let (table_addr, inclusive_end, active) = find_misr_table(buf)?;
    let mut ranges = Vec::with_capacity(active.len());
    for (index, start, end_excl) in active {
        let computed = misr_range(buf, start as usize, end_excl as usize);
        let stored = read_u32_be(buf, end_excl as usize);
        let ok = stored == computed;
        if !ok {
            buf[end_excl as usize..end_excl as usize + 4].copy_from_slice(&computed.to_be_bytes());
        }
        ranges.push(MisrRangeCheck {
            index,
            start,
            end_excl,
            stored,
            computed,
            ok,
        });
    }
    Ok(MisrCheckReport {
        table_addr: table_addr as u32,
        inclusive_end,
        ranges,
    })
}

/// Patch a stock (or already-hooked) 32 KB Block 0 to hook `vec[0] = sbl_base`, write
/// 32-byte `SblMeta` at `0x00204`, and recompute Range-1 MISR at `0x002F8`.
pub fn patch_block0(blk0: &[u8], sbl_base: u32, flash_size: u32) -> Result<Vec<u8>> {
    ensure!(blk0.len() == 32768, "Block 0 must be 32768 B (got {})", blk0.len());
    ensure!(&blk0[0x200..0x204] == b"LOCK", "Block 0 missing 'LOCK' header at 0x200");

    let stored_misr = u32::from_be_bytes([blk0[0x2F8], blk0[0x2F9], blk0[0x2FA], blk0[0x2FB]]);
    let calc_misr = misr_range(blk0, 0, 0x2F8);
    ensure!(
        stored_misr == calc_misr,
        "Input Block 0 Range-1 MISR invalid (stored 0x{stored_misr:08X}, calc 0x{calc_misr:08X})"
    );

    // If already hooked, unpatch first so we preserve true orig_vec0 & orig_misr_02f8.
    let base_stock = if &blk0[0x204..0x208] == &RBL_META_MAGIC.to_be_bytes() {
        unpatch_block0(blk0)?
    } else {
        ensure!(
            blk0[0x204..0x224].iter().all(|&b| b == 0xFF),
            "Block 0 0x204..0x223 is not blank 0xFF and not valid MK60 SblMeta"
        );
        blk0.to_vec()
    };

    let orig_vec0 = u32::from_be_bytes([base_stock[0], base_stock[1], base_stock[2], base_stock[3]]);
    ensure!(
        orig_vec0 >= 0x0000_0300 && orig_vec0 < sbl_base && (orig_vec0 & 1) == 0,
        "Original vec[0] = 0x{orig_vec0:08X} out of valid app range [0x300, 0x{sbl_base:08X})"
    );
    let orig_misr = u32::from_be_bytes([
        base_stock[0x2F8],
        base_stock[0x2F9],
        base_stock[0x2FA],
        base_stock[0x2FB],
    ]);

    let meta = SblMeta::new(orig_vec0, orig_misr, sbl_base, flash_size);
    let mut out = base_stock;
    out[0..4].copy_from_slice(&sbl_base.to_be_bytes());
    out[0x204..0x224].copy_from_slice(&meta.to_bytes());
    let new_misr = misr_range(&out, 0, 0x2F8);
    out[0x2F8..0x2FC].copy_from_slice(&new_misr.to_be_bytes());
    Ok(out)
}

/// Expected `CRC_BLOCK(0)` parity error count for a Teves MK60 Block 0.
/// All 8 M-CORE MK60 variants (811.3, 813.3, 817.3, 818.3, 820.3, 862.3, 870.3, 872.3) keep an
/// intentional odd-parity (`0x0001`) flash parity-monitor self-test cell at `0x000002FC..0x000002FF`
/// (`main = 0xFFFFFFFF`). Each `0xFFFF` halfword there intentionally retains erased `0x0001` parity
/// (`expected = 2` on all stock MK60 images) so firmware's `0x00EF8203` parity self-test passes.
pub fn expected_blk0_perr(blk0: &[u8]) -> u32 {
    let mut n = 0u32;
    if blk0.len() >= 0x300 {
        if blk0[0x2FC] == 0xFF && blk0[0x2FD] == 0xFF {
            n += 1;
        }
        if blk0[0x2FE] == 0xFF && blk0[0x2FF] == 0xFF {
            n += 1;
        }
    }
    n
}

/// Reconstruct 100% bit-exact stock Block 0 from a hooked Block 0 using its `0x00204` metadata.
pub fn unpatch_block0(hooked_blk0: &[u8]) -> Result<Vec<u8>> {
    ensure!(hooked_blk0.len() == 32768, "Block 0 must be 32768 B");
    let meta = SblMeta::parse(&hooked_blk0[0x204..0x224])?;
    let mut out = hooked_blk0.to_vec();
    out[0..4].copy_from_slice(&meta.orig_vec0.to_be_bytes());
    out[0x204..0x224].fill(0xFF);
    out[0x2F8..0x2FC].copy_from_slice(&meta.orig_misr_02f8.to_be_bytes());
    let calc = misr_range(&out, 0, 0x2F8);
    ensure!(
        calc == meta.orig_misr_02f8,
        "Unpatched Block 0 MISR mismatch (calc 0x{calc:08X}, meta 0x{:08X})",
        meta.orig_misr_02f8
    );
    Ok(out)
}

/// CRC-8 ATM (poly `0x07`, init `0x00`) used for the 3-step K-line knock handshake.
pub fn crc8_atm(data: &[u8]) -> u8 {
    let mut c: u8 = 0;
    for &b in data {
        c ^= b;
        for _ in 0..8 {
            if c & 0x80 != 0 {
                c = (c << 1) ^ 0x07;
            } else {
                c <<= 1;
            }
        }
    }
    c
}

pub fn build_knock_req() -> [u8; 9] {
    let body = [0xAAu8, 0x55, b'M', b'K', b'6', b'0', b'B', b'L'];
    let c = crc8_atm(&body);
    [body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7], c]
}

pub fn build_knock_confirm(nonce: u8) -> [u8; 4] {
    let body = [b'G', b'O', nonce ^ 0xA5];
    [body[0], body[1], body[2], crc8_atm(&body)]
}

pub fn parse_knock_challenge(buf: &[u8]) -> Option<u8> {
    for i in 0..buf.len().saturating_sub(5) {
        if &buf[i..i + 4] == b"BLOK" {
            let nonce = buf[i + 4];
            if nonce != 0 && crc8_atm(&buf[i..i + 5]) == buf[i + 5] {
                return Some(nonce);
            }
        }
    }
    None
}

pub fn parse_knock_ready(buf: &[u8]) -> Option<u16> {
    for i in 0..buf.len().saturating_sub(5) {
        if &buf[i..i + 3] == b"RDY" && crc8_atm(&buf[i..i + 5]) == buf[i + 5] {
            return Some(u16::from_be_bytes([buf[i + 3], buf[i + 4]]));
        }
    }
    None
}

// ============================================================================
// Layer 2 SRAM HV / SIE Kernel (executes 100% in SRAM @ 0x00400240..0x00400DFF)
// ============================================================================
// Fixed 4-byte-stride jump table at 0x00400240:
//   +0x00: hv_fault_handler      (VBR vec[0..15] target)
//   +0x04: hv_kick_asic_due      (7.000 ms = 0x06D6 ticks; b7=arm_pending -> 0x81, else LFSR)
//   +0x08: hv_erase_array        (8-step ramp + SIE=1 shadow verify when r5==1)
//   +0x0C: hv_prog_page64        (unified single/multi-block r5 + SIE=1 + raw_par_mode)
//   +0x10: hv_shadow_copy_256    (SIE=1 copy 256 B -> SRAM -> SIE=0)
//   +0x14: hv_shadow_cmp_256     (SIE=1 compare 256 B -> r1=0 match else !=0)
//   +0x18: hv_shadow_prog_buf    (4x64 B SIE=1 parity+main restore + bit-for-bit verify)
//   +0x1C: hv_shadow_read_chunk  (READ_SHADOW chunk <=128 B under SIE=1 -> 0x00400040 -> SIE=0)
//   +0x20: hv_asic_send16        (16-bit CS0+CS2 QSPI command in r1)
//   +0x24: hv_asic_send_cs0      (2-byte CS0 QSPI [0x00, r1] raw kick)
//
// State Struct @ r6 = 0x00400E00 (128 B):
//   +0x00 lfsr_tok(1), +0x01 lfsr_state(1), +0x02 transport(1),
//   +0x03 flags(1: b0=stl_ff, b1..4=shadow_read, b5=raw_par, b6=sie_mode, b7=asic_arm_pending)
//   +0x04 toucan_base(4), +0x08 flash_size(4), +0x0C sram_size(4),
//   +0x10 asic_kicks(4), +0x14 last_kick_tcnt(4), +0x18 fault_pc(4), +0x1C fault_psr(4),
//   +0x20 cmd_loop_pc(4), +0x24..0x2F scratch(12), +0x30..0x7F payload(80)
pub const RBL_HV_KERN_ASM: &str = r#"
# ---- Fixed 4-byte-stride jump table @ 0x00400240 ----
br     hv_fault_handler     # +0x00
mov    r1, r1
br     hv_kick_asic_due     # +0x04
mov    r1, r1
br     hv_erase_array       # +0x08
mov    r1, r1
br     hv_prog_page64       # +0x0C
mov    r1, r1
br     hv_shadow_copy_256   # +0x10
mov    r1, r1
br     hv_shadow_cmp_256    # +0x14
mov    r1, r1
br     hv_shadow_prog_buf   # +0x18
mov    r1, r1
br     hv_shadow_read_chunk # +0x1C
mov    r1, r1
br     hv_asic_send16       # +0x20
mov    r1, r1
br     hv_asic_send_cs0     # +0x24
mov    r1, r1

# ---- +0x00: SRAM VBR Fault Catcher ----
hv_fault_handler:
bgeni  r6, 22
movi   r1, 0x0E
lsli   r1, 8
or     r6, r1               # r6 = 0x00400E00
bmaski r7, 16
lsli   r7, 8
movi   r1, 5
lsli   r1, 8
subu   r7, r1               # r7 = 0x00FFFA00 (SCI1)
mfcr   r1, epc
st.w   r1, (r6, 0x18)
mfcr   r1, epsr
st.w   r1, (r6, 0x1C)
ld.w   r1, (r6, 0x20)       # cmd_loop_pc in flash
mtcr   r1, epc
bgeni  r1, 31               # S=1, IE=0, FE=0
mtcr   r1, epsr
bgeni  r0, 22
bseti  r0, 12               # SP = 0x00401000
.hword 0x0002               # rte -> rbl_cmd_loop

# ---- +0x24: Raw 2-byte CS0 kick [0x00, r1]. Preserves r0, r2..r15. ----
hv_asic_send_cs0:
subi   r0, 24
.hword 0x007A               # stm r10-r15, (r0)
mov    r13, r1
br     hv_ka_send_now

# ---- +0x04: GPT 0x06D6 (7.000 ms) Safety ASIC QSPI Keep-Alive. Clobbers r1 only. ----
hv_kick_asic_due:
subi   r0, 24
.hword 0x007A               # stm r10-r15, (r0)
bmaski r10, 9
lsli   r10, 15              # 0x00FF8000 (GPT)
ld.w   r11, (r10, 0x10)
mov    r1, r11
ld.w   r12, (r6, 20)
subu   r1, r12
zexth  r1
movi   r12, 0x6D
lsli   r12, 4
addi   r12, 6               # 0x06D6 = 1750 ticks = 7.000 ms exact!
cmphs  r1, r12
bf     hv_ka_ret
st.w   r11, (r6, 20)
ld.w   r1, (r6, 16)
addi   r1, 1
st.w   r1, (r6, 16)
# Check cold-boot arm_pending (r6+3 bit 7): if set, send 0x81 seed & clear bit 7!
ld.b   r1, (r6, 3)
btsti  r1, 7
bf     hv_ka_lfsr
bclri  r1, 7
st.b   r1, (r6, 3)
movi   r13, 0x40
lsli   r13, 1
addi   r13, 1               # 0x81
movi   r12, 0               # state = 0
br     hv_ka_st
hv_ka_lfsr:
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
bf     hv_ka_st
bseti  r12, 4
hv_ka_st:
st.b   r13, (r6, 0)
st.b   r12, (r6, 1)
hv_ka_send_now:
bmaski r11, 16
lsli   r11, 8               # 0x00FFFF00
mov    r12, r11
bclri  r12, 20
addi   r12, 0x20
addi   r12, 1               # 0x00EFFF21 (PORTB)
movi   r1, 4
lsli   r1, 8
subu   r11, r1              # 0x00FFFB00 (RECRAM)
mov    r10, r11
movi   r1, 0x74
lsli   r1, 1
subu   r10, r1              # 0x00FFFA18 (SPCR0)
movi   r1, 0
st.h   r1, (r10, 4)         # SPCR2 = 0
mov    r14, r11
addi   r14, 32              # 0x00FFFB20 (TRANRAM)
mov    r15, r14
addi   r15, 32              # 0x00FFFB40 (COMDRAM)
st.b   r1, (r15, 0)         # COMDRAM[0] = 0x00 (8-bit)
ld.b   r1, (r12, 0)
bclri  r1, 0                # CS0 LOW
st.b   r1, (r12, 0)
movi   r15, 0
hv_ka_tx:
movi   r1, 0
st.b   r1, (r10, 7)         # SPSR = 0
cmpnei r15, 0
bf     hv_ka_b0
mov    r1, r13
hv_ka_b0:
st.h   r1, (r14, 0)
ld.h   r1, (r10, 2)
bseti  r1, 15               # SPCR1.SPE = 1
st.h   r1, (r10, 2)
hv_ka_w:
ld.b   r1, (r10, 7)
btsti  r1, 7                # SPSR.SPIF
bf     hv_ka_w
ld.h   r1, (r10, 2)
bclri  r1, 15
st.h   r1, (r10, 2)
ld.h   r1, (r11, 0)         # drain RECRAM
addi   r15, 1
cmplti r15, 2
bt     hv_ka_tx
ld.b   r1, (r12, 0)
bseti  r1, 0                # CS0 HIGH
st.b   r1, (r12, 0)
hv_ka_ret:
.hword 0x006A               # ldm r10-r15, (r0)
addi   r0, 24
jmp    r15

# ---- +0x20: 16-bit CS0+CS2 Safety ASIC QSPI command (r1 = cmd16). Preserves r2..r15. ----
hv_asic_send16:
subi   r0, 24
.hword 0x007A
mov    r13, r1
bmaski r11, 16
lsli   r11, 8
mov    r12, r11
bclri  r12, 20
addi   r12, 0x20
addi   r12, 1               # 0x00EFFF21 (PORTB)
movi   r1, 4
lsli   r1, 8
subu   r11, r1              # 0x00FFFB00
mov    r10, r11
movi   r1, 0x74
lsli   r1, 1
subu   r10, r1              # 0x00FFFA18
movi   r1, 0
st.h   r1, (r10, 4)         # SPCR2 = 0
st.b   r1, (r10, 7)         # SPSR = 0
mov    r14, r11
addi   r14, 32              # TRANRAM
mov    r15, r14
addi   r15, 32              # COMDRAM
movi   r1, 0x40             # BITSE = 1 (16-bit transfer)
st.b   r1, (r15, 0)
st.h   r13, (r14, 0)
ld.b   r1, (r12, 0)
bclri  r1, 0                # CS0 LOW
bclri  r1, 2                # CS2 LOW
st.b   r1, (r12, 0)
ld.h   r1, (r10, 2)
bseti  r1, 15
st.h   r1, (r10, 2)
hv_a16_w:
ld.b   r1, (r10, 7)
btsti  r1, 7
bf     hv_a16_w
ld.h   r1, (r10, 2)
bclri  r1, 15
st.h   r1, (r10, 2)
ld.b   r1, (r12, 0)
bseti  r1, 0                # CS0 HIGH
bseti  r1, 2                # CS2 HIGH
st.b   r1, (r12, 0)
ld.h   r1, (r11, 0)         # return RECRAM[0]
.hword 0x006A
addi   r0, 24
jmp    r15

# ---- Local helpers inside SRAM kernel ----
hv_ses_off:
movi   r1, 0
st.w   r1, (r3, 8)
movi   r14, 64
hso_w:
subi   r14, 1
cmpnei r14, 0
bt     hso_w
st.w   r1, (r3, 8)
jmp    r15

hv_par16:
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

# ---- +0x1C: READ_SHADOW chunk (r3=cmfr, r2=array_base+off, r11=len<=128 -> 0x00400040) ----
hv_shadow_read_chunk:
bgeni  r4, 22
bseti  r4, 6                # 0x00400040
mov    r13, r4
mov    r14, r11
movi   r1, 8
st.b   r1, (r3, 0)          # SIE = 1
hsrc_l:
cmpnei r14, 0
bf     hsrc_d
ld.h   r1, (r2, 0)
st.h   r1, (r13, 0)
addi   r2, 2
addi   r13, 2
subi   r14, 2
br     hsrc_l
hsrc_d:
movi   r1, 0
st.b   r1, (r3, 0)          # SIE = 0
jmp    r15

# ---- +0x10: shadow_copy_256 (r3=cmfr, r2=array_base, r10=dst_sram) ----
hv_shadow_copy_256:
movi   r1, 8
st.b   r1, (r3, 0)
bgeni  r14, 7               # 128 halfwords = 256 B
hsc_l:
ld.h   r1, (r2, 0)
st.h   r1, (r10, 0)
addi   r2, 2
addi   r10, 2
subi   r14, 1
cmpnei r14, 0
bt     hsc_l
movi   r1, 0
st.b   r1, (r3, 0)
jmp    r15

# ---- +0x14: shadow_cmp_256 (r3=cmfr, r2=array_base, r10=ref_sram) -> r1=0 match else !=0 ----
hv_shadow_cmp_256:
subi   r0, 4
st.w   r11, (r0, 0)
movi   r1, 8
st.b   r1, (r3, 0)
bgeni  r14, 7
movi   r11, 0
hsk_l:
ld.h   r1, (r2, 0)
ld.h   r13, (r10, 0)
xor    r1, r13
btsti  r2, 20
bf     hsk_m
movi   r13, 1
and    r1, r13
hsk_m:
or     r11, r1
addi   r2, 2
addi   r10, 2
subi   r14, 1
cmpnei r14, 0
bt     hsk_l
movi   r1, 0
st.b   r1, (r3, 0)
mov    r1, r11
ld.w   r11, (r0, 0)
addi   r0, 4
jmp    r15

# ---- +0x18: shadow_prog_from_buf (r3=main_cmfr, r4=bank_base) ----
# Programs all 4 x 64 B shadow pages (parity @ 0x00400140 FIRST, main @ 0x00400040 SECOND)
# via hv_prog_page64 (blank pages exit in 0 pulses automatically!), then verifies BOTH bit-for-bit!
hv_shadow_prog_buf:
subi   r0, 24
st.w   r15, (r0, 0)
st.w   r3, (r0, 4)
st.w   r4, (r0, 8)
st.w   r8, (r0, 12)
st.w   r9, (r0, 16)
st.w   r10, (r0, 20)
movi   r8, 0                # off = 0, 64, 128, 192
movi   r9, 0                # total pulses
movi   r5, 1                # page buffer 0
hsp_l:
bgeni  r1, 8                # 256
cmphs  r8, r1
bt     hsp_ver
# Parity page @ 0x00400140 + r8 (raw_par_mode=1, sie_mode=1)
ld.b   r1, (r6, 3)
bseti  r1, 5
bseti  r1, 6
st.b   r1, (r6, 3)
ld.w   r3, (r0, 4)
movi   r1, 1
lsli   r1, 8
addu   r3, r1               # par_cmfr
ld.w   r4, (r0, 8)
bseti  r4, 20
addu   r4, r8
bgeni  r10, 22
bseti  r10, 8
bseti  r10, 6               # 0x00400140
addu   r10, r8
bsr    hv_prog_page64
cmpnei r2, 0
bt     hsp_err
addu   r9, r1
# Main page @ 0x00400040 + r8 (raw_par_mode=0, sie_mode=1)
ld.b   r1, (r6, 3)
bclri  r1, 5
bseti  r1, 6
st.b   r1, (r6, 3)
ld.w   r3, (r0, 4)
ld.w   r4, (r0, 8)
addu   r4, r8
bgeni  r10, 22
bseti  r10, 6               # 0x00400040
addu   r10, r8
bsr    hv_prog_page64
cmpnei r2, 0
bt     hsp_err
addu   r9, r1
addi   r8, 32
addi   r8, 32
br     hsp_l
hsp_ver:
ld.b   r1, (r6, 3)
bclri  r1, 5
bclri  r1, 6
st.b   r1, (r6, 3)
ld.w   r3, (r0, 4)
ld.w   r2, (r0, 8)
bgeni  r10, 22
bseti  r10, 6
bsr    hv_shadow_cmp_256
cmpnei r1, 0
bt     hsp_vfail
ld.w   r3, (r0, 4)
movi   r1, 1
lsli   r1, 8
addu   r3, r1
ld.w   r2, (r0, 8)
bseti  r2, 20
bgeni  r10, 22
bseti  r10, 8
bseti  r10, 6
bsr    hv_shadow_cmp_256
cmpnei r1, 0
bt     hsp_vfail
mov    r1, r9
movi   r2, 0
br     hsp_ret
hsp_vfail:
movi   r2, 22               # ST_ERR_SHADOW_RESTORE
hsp_err:
ld.b   r1, (r6, 3)
bclri  r1, 5
bclri  r1, 6
st.b   r1, (r6, 3)
hsp_ret:
ld.w   r10, (r0, 20)
ld.w   r9, (r0, 16)
ld.w   r8, (r0, 12)
ld.w   r4, (r0, 8)
ld.w   r3, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 24
jmp    r15

# ---- +0x08: erase_array (r3=cmfr, r4=block_base[|0x100000], r5=block_mask) ----
# When r5==1 (Block 0 / Block 8), also verifies shadow row under SIE=1 per MMC2107 §9.8.5.3!
hv_erase_array:
subi   r0, 20
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
st.w   r9, (r0, 8)
st.w   r10, (r0, 12)
st.w   r11, (r0, 16)
ld.b   r1, (r3, 3)
st.w   r1, (r6, 0x2C)
movi   r1, 0
st.w   r1, (r3, 4)
st.w   r1, (r3, 8)
mov    r1, r5
not    r1
st.b   r1, (r3, 3)
movi   r8, 0
movi   r9, 0
movi   r10, 0
hea_step:
mov    r1, r8
cmplti r8, 4
bf     hea_mtr
addi   r1, 12
hea_mtr:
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
bt     hea_il_p
st.w   r1, (r4, 0)
br     hea_il_d
hea_il_p:
st.h   r1, (r4, 0)
hea_il_d:
mov    r1, r11
bseti  r1, 0
st.w   r1, (r3, 8)
mov    r1, r1
mov    r1, r1
mov    r1, r1
mov    r1, r1
hea_hvs:
bsr    hv_kick_asic_due
ld.w   r1, (r3, 8)
btsti  r1, 31
bt     hea_hvs
st.w   r11, (r3, 8)
addi   r9, 1
bsr    hv_kick_asic_due
cmpnei r8, 7
bt     hea_next
mov    r12, r4
bgeni  r13, 13
btsti  r4, 20
bt     hea_vp_init
movi   r14, 0
not    r14
hea_vm:
ld.w   r1, (r12, 0)
cmpne  r1, r14
bt     hea_vfail
addi   r12, 4
subi   r13, 1
cmpnei r13, 0
bt     hea_vm
br     hea_vpass
hea_vp_init:
lsli   r13, 1
hea_vp:
ld.h   r1, (r12, 0)
btsti  r1, 0
bf     hea_vfail
addi   r12, 2
subi   r13, 1
cmpnei r13, 0
bt     hea_vp
hea_vpass:
cmpnei r5, 1
bt     hea_done_ok
# Bank Block 0/8: verify shadow row under SIE=1 (accepts all-erased OR hw-preserved snapshot!)
subi   r0, 4
st.w   r11, (r0, 0)
movi   r1, 8
st.b   r1, (r3, 0)
mov    r12, r4
bgeni  r13, 22
bseti  r13, 6
btsti  r4, 20
bf     hea_sh_rdy
bseti  r13, 8
hea_sh_rdy:
bgeni  r14, 7
movi   r2, 3
hea_sh_l:
ld.h   r1, (r12, 0)
ld.h   r11, (r13, 0)
btsti  r4, 20
bt     hea_sh_p
mov    r11, r1
addi   r11, 1
zexth  r11
cmpnei r11, 0
bf     hea_sh_eok
bclri  r2, 0
hea_sh_eok:
ld.h   r11, (r13, 0)
cmpne  r1, r11
bf     hea_sh_nxt
bclri  r2, 1
br     hea_sh_nxt
hea_sh_p:
btsti  r1, 0
bt     hea_sh_peok
bclri  r2, 0
hea_sh_peok:
xor    r1, r11
btsti  r1, 0
bf     hea_sh_nxt
bclri  r2, 1
hea_sh_nxt:
addi   r12, 2
addi   r13, 2
subi   r14, 1
cmpnei r14, 0
bt     hea_sh_l
movi   r1, 0
st.b   r1, (r3, 0)
ld.w   r11, (r0, 0)
addi   r0, 4
cmpnei r2, 0
bf     hea_vfail
hea_done_ok:
bsr    hv_ses_off
movi   r2, 0
br     hea_clean
hea_vfail:
bsr    hv_ses_off
addi   r10, 1
cmplti r10, 16
bt     hea_step
movi   r2, 20
br     hea_clean
hea_next:
bsr    hv_ses_off
addi   r8, 1
br     hea_step
hea_clean:
movi   r1, 0
st.w   r1, (r3, 4)
ld.w   r1, (r6, 0x2C)
st.b   r1, (r3, 3)
mov    r1, r9
ld.w   r11, (r0, 16)
ld.w   r10, (r0, 12)
ld.w   r9, (r0, 8)
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 20
jmp    r15

# ---- +0x0C: Unified Single/Multi-Block/Shadow 64-Byte Page Programmer ----
# In: r3=cmfr, r4=bank_base+page_off (bit20=parity), r5=block_mask, r10=src_sram
#     (r6,3): bit5=raw_par_mode, bit6=sie_mode
hv_prog_page64:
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
ld.b   r1, (r6, 3)
btsti  r1, 6
bf     hpp_no_sie
movi   r1, 8
st.b   r1, (r3, 0)
hpp_no_sie:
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
bsr    hpp_latch
bsr    hpp_margin
movi   r9, 0
movi   r11, 0
cmpnei r12, 0
bf     hpp_ok
hpp_step:
cmplti r11, 4
bt     hpp_low
cmpnei r11, 4
bt     hpp_hi_rdy
bsr    hv_ses_off
movi   r1, 0x41
lsli   r1, 16
xor    r13, r1
st.w   r13, (r3, 8)
bsr    hpp_latch
bsr    hpp_margin
cmpnei r12, 0
bf     hpp_ok
hpp_hi_rdy:
cmplti r11, 8
bt     hpp_hi_ramp
movi   r1, 0x07
bgeni  r8, 11
br     hpp_set_mtr
hpp_hi_ramp:
mov    r1, r11
movi   r8, 20
br     hpp_set_mtr
hpp_low:
mov    r1, r11
addi   r1, 12
movi   r8, 4
hpp_set_mtr:
lsli   r1, 8
addi   r1, 0x20
st.w   r1, (r3, 4)
hpp_pulse:
bsr    hv_kick_asic_due
mov    r1, r13
bseti  r1, 0
st.w   r1, (r3, 8)
mov    r1, r1
mov    r1, r1
mov    r1, r1
mov    r1, r1
hpp_hvs:
ld.w   r1, (r3, 8)
btsti  r1, 31
bt     hpp_hvs
st.w   r13, (r3, 8)
addi   r9, 1
bsr    hpp_margin
cmpnei r12, 0
bf     hpp_ok
subi   r8, 1
cmpnei r8, 0
bt     hpp_pulse
addi   r11, 1
cmplti r11, 9
bt     hpp_step
movi   r2, 18
br     hpp_exit
hpp_ok:
movi   r2, 0
hpp_exit:
bsr    hv_ses_off
st.b   r1, (r3, 0)          # ALWAYS clear SIE = 0 after SES = 0!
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

hpp_latch:
subi   r0, 20
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
st.w   r9, (r0, 8)
st.w   r11, (r0, 12)
st.w   r12, (r0, 16)
mov    r8, r10
mov    r9, r4
mov    r11, r5
hppl_blk:
cmpnei r11, 0
bf     hppl_done
btsti  r11, 0
bf     hppl_skip
mov    r12, r9
btsti  r4, 20
bt     hppl_par
movi   r14, 16
hppl_m:
ld.w   r1, (r8, 0)
st.w   r1, (r12, 0)
addi   r8, 4
addi   r12, 4
subi   r14, 1
cmpnei r14, 0
bt     hppl_m
br     hppl_skip
hppl_par:
movi   r14, 32
hppl_p:
ld.h   r1, (r8, 0)
ld.b   r2, (r6, 3)
btsti  r2, 5                # raw_par_mode? (shadow restore)
bt     hppl_raw
btsti  r2, 6                # sie_mode? (shadow)
bt     hppl_calc
# Preserve universal Teves MK60 Block 0 intentional odd-parity self-test cell @ 0x001002FC..0x001002FE:
# When main halfword == 0xFFFF and target parity addr is 0x001002FC or 0x001002FE, leave parity = 0x0001!
bmaski r2, 16               # 0x0000FFFF
cmpne  r1, r2
bt     hppl_calc
bgeni  r2, 20               # 0x00100000
bseti  r2, 9                # 0x00100200
bseti  r2, 8                # 0x00100300
subi   r2, 4                # 0x001002FC
cmpne  r12, r2
bf     hppl_odd_test
addi   r2, 2                # 0x001002FE
cmpne  r12, r2
bt     hppl_calc
hppl_odd_test:
movi   r1, 1                # keep intentional odd parity 0x0001 (erased) -> firmware 0x00EF8203 test passes!
br     hppl_raw
hppl_calc:
bsr    hv_par16
hppl_raw:
st.h   r1, (r12, 0)
addi   r8, 2
addi   r12, 2
subi   r14, 1
cmpnei r14, 0
bt     hppl_p
hppl_skip:
bgeni  r1, 15
addu   r9, r1
lsri   r11, 1
br     hppl_blk
hppl_done:
ld.w   r12, (r0, 16)
ld.w   r11, (r0, 12)
ld.w   r9, (r0, 8)
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 20
jmp    r15

hpp_margin:
subi   r0, 8
st.w   r9, (r0, 0)
st.w   r11, (r0, 4)
movi   r12, 0
mov    r9, r4
mov    r11, r5
hppm_blk:
cmpnei r11, 0
bf     hppm_done
btsti  r11, 0
bf     hppm_skip
mov    r14, r9
btsti  r4, 20
bt     hppm_par
movi   r2, 16
hppm_m:
ld.w   r1, (r14, 0)
or     r12, r1
addi   r14, 4
subi   r2, 1
cmpnei r2, 0
bt     hppm_m
br     hppm_skip
hppm_par:
movi   r2, 32
hppm_p:
ld.h   r1, (r14, 0)
or     r12, r1
addi   r14, 2
subi   r2, 1
cmpnei r2, 0
bt     hppm_p
hppm_skip:
bgeni  r1, 15
addu   r9, r1
lsri   r11, 1
br     hppm_blk
hppm_done:
ld.w   r11, (r0, 4)
ld.w   r9, (r0, 0)
addi   r0, 8
jmp    r15
"#;

// ============================================================================
// Layer 2 Flash-Resident Recovery Bootloader (executes @ sbl_base, 100% PIC)
// ============================================================================
// Calls SRAM HV/SIE kernel via fixed jump table at 0x00400240 + slot.
pub const RBL_FLASH_ASM: &str = r#"
# ---- 32-byte Header @ sbl_base + 0x0000 ----
br     rbl_entry            # +0x00
mov    r1, r1               # +0x02
.hword 0x5242               # +0x04 magic hi ("RB")
.hword 0x4C33               # +0x06 magic lo ("L3")
.hword 0x0000               # +0x08 sbl_base hi (patched)
.hword 0x0000               # +0x0A sbl_base lo
.hword 0x0000               # +0x0C flash_size hi (patched)
.hword 0x0000               # +0x0E flash_size lo
.hword 0x0000               # +0x10 sram_size hi (patched)
.hword 0x0000               # +0x12 sram_size lo
.hword 0x0000               # +0x14 toucan_base hi (patched)
.hword 0x0000               # +0x16 toucan_base lo
.hword 0x0000               # +0x18 asic_can_cmd (patched)
.hword 0x0000               # +0x1A asic_can_rec (patched)
.hword 0x0000               # +0x1C hv_kern_off (patched)
.hword 0x0000               # +0x1E hv_kern_len (patched)

# ---- +0x20: Cold-Boot / Pre-Hook Self-Test Entry ----
rbl_entry:
bsr    rbl_pc               # +0x20 -> r15 = sbl_base + 0x22
rbl_pc:
mov    r8, r15
subi   r8, 32
subi   r8, 2                # r8 = runtime sbl_base (PIC!)

# Mask FE/IE (stay in Supervisor mode)
mfcr   r1, psr
bclri  r1, 4
bclri  r1, 6
mtcr   r1, psr

# SIMCR bit 14 = 0, SYPCR = 0x10 (disable SWT), clear flash & SRAM parity monitors
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # r2 = 0x00EFFF00
ld.h   r1, (r2, 0)
bclri  r1, 14
st.h   r1, (r2, 0)
movi   r1, 0x10
st.b   r1, (r2, 2)          # SYPCR = 0x10 (write-once, identical to stock)
# Parity monitors @ 0x00EF8200 and 0x00EF8500
mov    r3, r2
movi   r1, 0x7D
lsli   r1, 8
subu   r3, r1               # 0x00EF8200
movi   r1, 7
st.w   r1, (r3, 0)
movi   r4, 3
lsli   r4, 8
addu   r3, r4               # 0x00EF8500
st.w   r1, (r3, 0)

# Zero all 4 KB SRAM (0x00400000..0x00400FFF) BEFORE any SRAM read or stack use!
bgeni  r0, 22
bseti  r0, 12               # SP = 0x00401000
bgeni  r3, 22               # 0x00400000
movi   r1, 0
rbl_zsram:
st.w   r1, (r3, 0)
addi   r3, 4
cmpne  r3, r0
bt     rbl_zsram

# Initialize r6 = 0x00400E00 (State Struct) and r7 = 0x00FFFA00 (SCI1)
bgeni  r6, 22
movi   r1, 0x0E
lsli   r1, 8
or     r6, r1               # r6 = 0x00400E00
bmaski r7, 16
lsli   r7, 8
movi   r1, 5
lsli   r1, 8
subu   r7, r1               # r7 = 0x00FFFA00

# Populate State Struct from 32-byte header @ r8
ld.w   r1, (r8, 0x14)       # toucan_base
st.w   r1, (r6, 4)
ld.w   r1, (r8, 0x0C)       # flash_size
st.w   r1, (r6, 8)
ld.w   r1, (r8, 0x10)       # sram_size
st.w   r1, (r6, 12)
st.w   r8, (r6, 0x2C)       # stash sbl_base

# Detect cold 14.000 MHz boot (SYNCR.RFD0 == 1, POR 0x2100: MFD=2, RFD=1 -> 14.000 MHz)
# vs warm 28.000 MHz REBOOT(mode=1) (SYNCR.RFD0 == 0, 0x2040: MFD=2, RFD=0 -> 28.000 MHz).
# On cold boot: leave FMPLL, VBR, PORTB, QSPI, and Safety ASIC 100% UNTOUCHED during knock window!
ld.h   r1, (r2, 0x18)       # SYNCR
btsti  r1, 8                # RFD0 == 1 -> cold 14.000 MHz reset
bf     rbl_warm_28

# ---- Cold 14.000 MHz Knock Setup (POR SYNCR=0x2100: GPT /56 = 4.0 us/tick, SCI1 /46 = 9510.9 Bd) ----
bmaski r3, 9
lsli   r3, 15               # 0x00FF8000 (GPT)
movi   r1, 0
st.h   r1, (r3, 0)          # GPTMCR = 0 (clear GPT STOP bit 15)
st.h   r1, (r7, 0)          # QSMCR = 0 (clear QSMCM STOP bit 15 so SCI1 clocks run on all masks, incl. 0xA7A2!)
mov    r4, r3
addi   r4, 32
movi   r1, 0x37             # /56 -> 250.000 kHz exact (4.000 us/tick at 14.000 MHz)
st.b   r1, (r4, 15)
bgeni  r1, 8                # TEN = 1
st.h   r1, (r4, 18)
movi   r1, 0
st.h   r1, (r7, 10)         # SCC1R1 = 0
movi   r1, 46               # 14_000_000 / (32 * 46) = 9510.9 Bd (-0.93% vs 9600)
st.h   r1, (r7, 8)          # SCC1R0 = 46 (0x2E)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
movi   r1, 0x0C
st.h   r1, (r7, 10)         # TE=1, RE=1
br     rbl_val_app

# ---- Warm 28.000 MHz Setup (REBOOT(mode=1) from Layer 1: Safety ASIC already armed) ----
rbl_warm_28:
bsr    rbl_init_28_gpt_sci
bsr    rbl_init_hv_qspi
bsr    rbl_arm_asic_seed

rbl_val_app:
# ---- Validate Block 0 Metadata @ 0x00000204 & App Entry ----
# Sets r9 = orig_vec0 if app_valid, else r9 = 0 (indefinite knock wait!)
movi   r9, 0
bgeni  r3, 9
addi   r3, 4                # 0x00000204
ld.w   r1, (r3, 0)          # magic
movi   r2, 0x4D             # "MK60" = 0x4D4B3630
lsli   r2, 8
movi   r4, 0x4B
or     r2, r4
lsli   r2, 8
movi   r4, 0x36
or     r2, r4
lsli   r2, 8
movi   r4, 0x30
or     r2, r4
cmpne  r1, r2
bt     rbl_knock_wait
movi   r5, 28
bsr    crc32_buf            # r10 = crc32(0x204..0x21F)
ld.w   r1, (r3, 28)         # stored meta_crc32
cmpne  r1, r10
bt     rbl_knock_wait
ld.w   r1, (r3, 8)          # orig_vec0
btsti  r1, 0                # must be even
bt     rbl_knock_wait
bgeni  r2, 9
addi   r2, 32               # >= 0x220
cmphs  r1, r2
bf     rbl_knock_wait
cmphs  r1, r8               # < sbl_base
bt     rbl_knock_wait
ld.w   r2, (r1, 0)          # *(u32*)orig_vec0
cmpnei r2, 0
bf     rbl_knock_wait
not    r2
cmpnei r2, 0
bf     rbl_knock_wait       # 0xFFFFFFFF (erased app) -> stay in recovery!
mov    r9, r1               # APP VALID: r9 = orig_vec0!

# ---- Two-Way K-Line Knock Listener (9600 8N1) ----
# If r9 != 0: 180 ms timeout (45000 ticks @ 4.0 us) -> chain-boot orig_vec0.
# If r9 == 0: indefinite recovery wait (pre-hook self-test or mid-flash power loss).
rbl_knock_wait:
bmaski r11, 9
lsli   r11, 15              # r11 = 0x00FF8000 (GPT)
ld.w   r12, (r11, 0x10)     # window start TCNT
movi   r13, 0x58
lsli   r13, 9               # 0xB000 = 45056 ticks = 180.224 ms (fits u16!)
movi   r14, 0               # match state 0..8
rbl_kw_loop:
bsr    call_hv_kick_asic
cmpnei r9, 0
bf     rbl_kw_poll
ld.w   r1, (r11, 0x10)
subu   r1, r12
zexth  r1
cmphs  r1, r13
bt     rbl_chain_boot       # 180 ms expired with no valid knock -> boot stock app!
rbl_kw_poll:
ld.h   r1, (r7, 12)
btsti  r1, 6                # RDRF?
bf     rbl_kw_loop
ld.h   r1, (r7, 14)
zextb  r1
# Check byte against KNOCK_REQ = [0xAA, 0x55, 'M', 'K', '6', '0', 'B', 'L', crc8]
bsr    rbl_knock_byte
cmpnei r2, 1                # r2 == 1 -> full 9 B KNOCK_REQ matched!
bt     rbl_kw_loop

# Step 2: Build nonzero nonce from GPT TCNT -> send ['B','L','O','K', nonce, crc8]
ld.w   r10, (r11, 0x10)
zextb  r10
cmpnei r10, 0
bt     rbl_n_ok
movi   r10, 0x5A
rbl_n_ok:
bsr    set_r4_pay
movi   r1, 0x42             # 'B'
st.b   r1, (r4, 0)
movi   r1, 0x4C             # 'L'
st.b   r1, (r4, 1)
movi   r1, 0x4F             # 'O'
st.b   r1, (r4, 2)
movi   r1, 0x4B             # 'K'
st.b   r1, (r4, 3)
st.b   r10, (r4, 4)
movi   r5, 5
bsr    crc8_r4
st.b   r1, (r4, 5)
movi   r5, 6
bsr    sci_tx_r4

# Step 3: Wait up to 80 ms (20000 ticks) for KNOCK_CONFIRM = ['G', 'O', nonce^0xA5, crc8]
ld.w   r2, (r11, 0x10)      # confirm start TCNT
movi   r3, 0x4E
lsli   r3, 8                # 0x4E00 = 19968 ticks = 79.9 ms
movi   r5, 0                # rx count 0..4
rbl_cf_w:
bsr    call_hv_kick_asic
ld.w   r1, (r11, 0x10)
subu   r1, r2
zexth  r1
cmphs  r1, r3
bt     rbl_cf_fail
ld.h   r1, (r7, 12)
btsti  r1, 6
bf     rbl_cf_w
ld.h   r1, (r7, 14)
zextb  r1
mov    r14, r4
addu   r14, r5
st.b   r1, (r14, 0)
addi   r5, 1
cmplti r5, 4
bt     rbl_cf_w
# Verify 'G', 'O', nonce^0xA5, crc8
ld.b   r1, (r4, 0)
movi   r2, 0x47
cmpne  r1, r2
bt     rbl_cf_fail
ld.b   r1, (r4, 1)
movi   r2, 0x4F
cmpne  r1, r2
bt     rbl_cf_fail
movi   r2, 0x52
lsli   r2, 1
addi   r2, 1                # 0xA5
xor    r2, r10
ld.b   r1, (r4, 2)
cmpne  r1, r2
bt     rbl_cf_fail
movi   r5, 3
bsr    crc8_r4
ld.b   r2, (r4, 3)
cmpne  r1, r2
bt     rbl_cf_fail

# Knock ACCEPTED! Reply ['R','D','Y', 0x03, 0x00, crc8] at current clock (9615 Bd)
movi   r1, 0x52             # 'R'
st.b   r1, (r4, 0)
movi   r1, 0x44             # 'D'
st.b   r1, (r4, 1)
movi   r1, 0x59             # 'Y'
st.b   r1, (r4, 2)
movi   r1, 3
st.b   r1, (r4, 3)
movi   r1, 0
st.b   r1, (r4, 4)
movi   r5, 5
bsr    crc8_r4
st.b   r1, (r4, 5)
movi   r5, 6
bsr    sci_tx_r4
rbl_rdy_tc:
ld.h   r1, (r7, 12)
btsti  r1, 7                # wait for RDY stop bit before switching FMPLL to 28 MHz
bf     rbl_rdy_tc

# Now bring up 28 MHz FMPLL + SRAM HV kernel + VBR + QSPI + Safety ASIC (if cold 14 MHz boot)!
mfcr   r1, vbr
cmpnei r1, 0
bt     rbl_post_warm
# Switch FMPLL to 28.000 MHz (0x2140 -> wait LOCK -> clear RFD0 -> 0x2040; preserves MFD=2 without relock glitch)
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # 0x00EFFF00
movi   r9, 0x21
lsli   r9, 8
bseti  r9, 6                # 0x2140: MFD=2, RFD=1 (/2), DISCLK=1
st.h   r9, (r2, 0x18)
rbl_pll_w:
ld.h   r1, (r2, 0x1A)
lsri   r1, 8
btsti  r1, 3                # LOCK == 1?
bf     rbl_pll_w
bclri  r9, 8                # 0x2040: RFD=0 (/1) -> 28.000 MHz!
st.h   r9, (r2, 0x18)
bsr    rbl_init_28_gpt_sci
bsr    rbl_init_hv_qspi
bsr    rbl_arm_asic_seed    # Cold-boot order: arm 0x05 -> 0x81 -> LFSR FIRST...
# Spin ~16.4 ms (4096 ticks @ 4.0 us) kicking ASIC so 0x81 + first LFSR unlock normal state before CAN enable!
bmaski r11, 9
lsli   r11, 15              # 0x00FF8000 (GPT)
ld.w   r12, (r11, 0x10)
bgeni  r13, 12              # 4096 ticks = 16.384 ms
rbl_can_w:
bsr    call_hv_kick_asic
ld.w   r1, (r11, 0x10)
subu   r1, r12
zexth  r1
cmphs  r1, r13
bf     rbl_can_w
bsr    rbl_asic_can_en      # ...then CS0+CS2 CAN transceiver enable (0x1E00..0x4EC0) SECOND!
br     rbl_cmd_loop
rbl_post_warm:
bsr    rbl_asic_can_en
br     rbl_cmd_loop

rbl_cf_fail:
movi   r14, 0
br     rbl_kw_loop

# ---- Pristine Chain-Boot Handoff to orig_vec0 (r9) ----
rbl_chain_boot:
rbl_cb_tc:
ld.h   r1, (r7, 12)
btsti  r1, 7                # SC1SR.TC == 1
bf     rbl_cb_tc
movi   r1, 0
st.h   r1, (r7, 10)         # SCC1R1 = 0
movi   r1, 4
st.h   r1, (r7, 8)          # SCC1R0 = 4 (reset default)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
bgeni  r1, 7
st.h   r1, (r7, 0)          # QSMCR = 0x0080 (SUPV=1, STOP=0 reset default)
# Restore GPT reset defaults
bmaski r3, 9
lsli   r3, 15
addi   r3, 32
movi   r1, 0
st.h   r1, (r3, 18)         # 0x00FF8032 = 0 (TEN = 0)
st.b   r1, (r3, 15)         # 0x00FF802F = 0
# Only touch VBR / SYNCR if we had actually entered 28 MHz mode (VBR != 0)!
# On cold 14 MHz boot, VBR and SYNCR were NEVER modified (100% power-on-reset pristine!).
mfcr   r2, vbr
cmpnei r2, 0
bf     rbl_cb_go
mtcr   r1, vbr
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20
ld.h   r1, (r2, 0x18)
bseti  r1, 8
st.h   r1, (r2, 0x18)
rbl_cb_go:
jmp    r9                   # JUMP TO STOCK/TUNED APP!

# ---- Deferred 28 MHz Init Helpers (never run on normal cold boot!) ----
rbl_init_28_gpt_sci:
bmaski r3, 9
lsli   r3, 15
movi   r1, 0
st.h   r1, (r3, 0)
st.h   r1, (r7, 0)          # QSMCR = 0 (clear STOP/SUPV)
mov    r4, r3
addi   r4, 32
movi   r1, 0x6F
st.b   r1, (r4, 15)
bgeni  r1, 8
st.h   r1, (r4, 18)
ld.w   r1, (r3, 0x10)
st.w   r1, (r6, 20)
movi   r1, 0
st.h   r1, (r7, 10)
movi   r1, 0x5B
st.h   r1, (r7, 8)
ld.h   r1, (r7, 12)
ld.h   r1, (r7, 14)
movi   r1, 0x0C
st.h   r1, (r7, 10)
jmp    r15

rbl_init_hv_qspi:
subi   r0, 4
st.w   r15, (r0, 0)
bsr    rbl_set_clpc
ld.w   r8, (r6, 0x2C)
ld.h   r3, (r8, 0x1C)
addu   r3, r8
ld.h   r4, (r8, 0x1E)
bgeni  r5, 22
bseti  r5, 9
bseti  r5, 6
rbl_cp_hv:
cmpnei r4, 0
bf     rbl_cp_done
ld.h   r1, (r3, 0)
st.h   r1, (r5, 0)
addi   r3, 2
addi   r5, 2
subi   r4, 2
br     rbl_cp_hv
rbl_cp_done:
bgeni  r3, 22
bgeni  r4, 22
bseti  r4, 9
bseti  r4, 6
movi   r5, 16
rbl_vbr_l:
st.w   r4, (r3, 0)
addi   r3, 4
subi   r5, 1
cmpnei r5, 0
bt     rbl_vbr_l
bgeni  r1, 22
mtcr   r1, vbr
bmaski r4, 16
lsli   r4, 8
bclri  r4, 20
addi   r4, 32
movi   r1, 7
st.b   r1, (r4, 1)
movi   r1, 0x43
lsli   r1, 1
addi   r1, 1
st.b   r1, (r4, 5)
mov    r3, r7
addi   r3, 16
movi   r1, 0
st.h   r1, (r3, 10)
st.b   r1, (r3, 15)
movi   r1, 2
st.b   r1, (r3, 5)
movi   r1, 3
st.b   r1, (r3, 6)
movi   r1, 6
st.b   r1, (r3, 7)
bgeni  r1, 15
addi   r1, 4
st.h   r1, (r3, 8)
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

rbl_arm_asic_seed:
subi   r0, 4
st.w   r15, (r0, 0)
movi   r1, 5
st.b   r1, (r6, 0)
movi   r1, 0
st.b   r1, (r6, 1)
bgeni  r1, 7
st.b   r1, (r6, 3)
movi   r1, 5
bsr    call_hv_asic_cs0
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

# rbl_knock_byte: r1=rx byte, r14=state (0..8). Out: r2=1 iff complete 9-byte KNOCK_REQ matched.
rbl_knock_byte:
subi   r0, 4
st.w   r15, (r0, 0)
movi   r2, 0
cmpnei r14, 0
bt     rkb_1
movi   r3, 0x55
lsli   r3, 1                # 0xAA
cmpne  r1, r3
bt     rkb_rst
br     rkb_adv
rkb_1:
cmpnei r14, 1
bt     rkb_2
movi   r3, 0x55
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_2:
cmpnei r14, 2
bt     rkb_3
movi   r3, 0x4D             # 'M'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_3:
cmpnei r14, 3
bt     rkb_4
movi   r3, 0x4B             # 'K'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_4:
cmpnei r14, 4
bt     rkb_5
movi   r3, 0x36             # '6'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_5:
cmpnei r14, 5
bt     rkb_6
movi   r3, 0x30             # '0'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_6:
cmpnei r14, 6
bt     rkb_7
movi   r3, 0x42             # 'B'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_7:
cmpnei r14, 7
bt     rkb_8
movi   r3, 0x4C             # 'L'
cmpne  r1, r3
bt     rkb_chk0
br     rkb_adv
rkb_8:
# Byte 8 = crc8_atm([0xAA,0x55,'M','K','6','0','B','L']) = 0x3E
movi   r3, 0x3E
movi   r14, 0
cmpne  r1, r3
bt     rkb_chk0
movi   r2, 1                # MATCH!
br     rkb_ret
rkb_adv:
addi   r14, 1
br     rkb_ret
rkb_chk0:
movi   r14, 0
movi   r3, 0x55
lsli   r3, 1                # 0xAA
cmpne  r1, r3
bt     rkb_ret
movi   r14, 1
br     rkb_ret
rkb_rst:
movi   r14, 0
rkb_ret:
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

# rbl_asic_can_en: clears flash/SRAM parity latches (in case rbl_val_app read an erased orig_vec0!)
# then sends cold-boot Safety ASIC config + CAN transceiver enable (CS0+CS2)
rbl_asic_can_en:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r8, (r0, 4)
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20               # 0x00EFFF00
movi   r1, 0x7D
lsli   r1, 8
subu   r3, r1               # 0x00EF8200
movi   r1, 7
st.w   r1, (r3, 0)
movi   r2, 3
lsli   r2, 8
addu   r3, r2               # 0x00EF8500
st.w   r1, (r3, 0)
ld.w   r8, (r6, 0x2C)       # sbl_base
movi   r1, 0x1E
lsli   r1, 8                # 0x1E00
bsr    call_hv_asic16
movi   r1, 0x4F
lsli   r1, 9
movi   r2, 0x66
or     r1, r2               # 0x9E66
bsr    call_hv_asic16
movi   r1, 0x7A
lsli   r1, 8                # 0x7A00
bsr    call_hv_asic16
movi   r1, 0x4F
lsli   r1, 9
addi   r1, 0x10             # 0x9E10
bsr    call_hv_asic16
movi   r1, 0x49
lsli   r1, 9
movi   r2, 0x4C
lsli   r2, 1
addi   r2, 1                # 0x99
or     r1, r2               # 0x9299
bsr    call_hv_asic16
movi   r1, 0x4B
lsli   r1, 9
addi   r1, 4                # 0x9604
bsr    call_hv_asic16
ld.h   r1, (r8, 0x18)       # asic_can_cmd (0x4E00 / 0x4E14)
bsr    call_hv_asic16
ld.h   r1, (r8, 0x1A)       # asic_can_rec (0x4EC0 / 0x4ED4)
bsr    call_hv_asic16
ld.w   r8, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

# crc8_r4: computes CRC-8 ATM (poly 0x07) of r5 bytes at r4 -> r1. Clobbers r1, r2, r3.
crc8_r4:
subi   r0, 8
st.w   r4, (r0, 0)
st.w   r5, (r0, 4)
movi   r1, 0
c8_b:
cmpnei r5, 0
bf     c8_d
ld.b   r2, (r4, 0)
xor    r1, r2
movi   r3, 8
c8_bit:
btsti  r1, 7
lsli   r1, 1
bf     c8_nx
movi   r2, 7
xor    r1, r2
c8_nx:
subi   r3, 1
cmpnei r3, 0
bt     c8_bit
zextb  r1
addi   r4, 1
subi   r5, 1
br     c8_b
c8_d:
ld.w   r5, (r0, 4)
ld.w   r4, (r0, 0)
addi   r0, 8
jmp    r15

sci_tx_r4:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r4, (r0, 4)
st.w   r5, (r0, 8)
bgeni  r14, 11              # K-line half-duplex turnaround (~0.44 ms at 14 MHz, ~0.22 ms at 28 MHz)
str4_ta:
subi   r14, 1
cmpnei r14, 0
bt     str4_ta
str4_l:
cmpnei r5, 0
bf     str4_d
ld.b   r1, (r4, 0)
bsr    sci_tx_byte
addi   r4, 1
subi   r5, 1
br     str4_l
str4_d:
ld.w   r5, (r0, 8)
ld.w   r4, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 12
jmp    r15

# ==================== 0x01 PING ====================
cmd_ping:
bsr    set_r4_pay
movi   r1, 3
lsli   r1, 8                # 0x0300
st.h   r1, (r4, 0)
bmaski r2, 16
lsli   r2, 8
bclri  r2, 20               # 0x00EFFF00
ld.h   r1, (r2, 6)          # CIR
st.h   r1, (r4, 2)
ld.w   r1, (r6, 8)
lsri   r1, 10
st.h   r1, (r4, 4)          # flash_kb
ld.w   r1, (r6, 12)
lsri   r1, 10
st.h   r1, (r4, 6)          # sram_kb
movi   r1, 0
bsr    load_cmfr_r3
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
br     rbl_reply_ok

# ==================== 0x02 SET_BAUD ====================
cmd_set_baud:
cmpnei r9, 2
bt     rbl_bad_arg
ld.b   r10, (r4, 0)
lsli   r10, 8
ld.b   r1, (r4, 1)
or     r10, r1
cmpnei r10, 0
bf     rbl_bad_arg
ld.h   r11, (r7, 8)
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
sb_tc:
bsr    call_hv_kick_asic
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
lsli   r13, 9
sb_wait:
bsr    call_hv_kick_asic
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
br     rbl_cmd_loop
sb_got:
ld.h   r1, (r7, 14)
zextb  r1
movi   r3, 0x55
cmpne  r1, r3
bt     sb_rev
movi   r1, 0x55
lsli   r1, 1
bsr    sci_tx_byte
br     rbl_cmd_loop

# ==================== 0x03 CAN_PROBE ====================
cmd_can_probe:
cmpnei r9, 2
bt     rbl_bad_arg
ld.b   r10, (r4, 0)
lsli   r10, 8
ld.b   r1, (r4, 1)
or     r10, r1
movi   r1, 125
lsli   r1, 1
cmphs  r1, r10
bt     cp_tok
mov    r10, r1
cp_tok:
lsli   r10, 8
bsr    can_init_500k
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
bsr    call_hv_kick_asic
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
br     rbl_reply_ok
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
br     rbl_reply_ok

# ==================== 0x04 CRC_BLOCK ====================
cmd_crc_block:
cmpnei r9, 1
bt     rbl_bad_arg
ld.b   r3, (r4, 0)
ld.w   r1, (r6, 8)
lsri   r1, 15
cmphs  r3, r1
bt     rbl_bad_arg
lsli   r3, 15
mov    r5, r3
bseti  r5, 20
bgeni  r9, 14
movi   r10, 0
not    r10
movi   r11, 0
bsr    load_crc32_poly
cb_loop:
bsr    call_hv_kick_asic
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
br     rbl_reply_ok

# ==================== 0x05 CHECK_FF ====================
cmd_check_ff:
cmpnei r9, 1
bt     rbl_bad_arg
ld.b   r8, (r4, 0)
mov    r3, r8
ld.w   r1, (r6, 8)
lsri   r1, 15
cmphs  r3, r1
bt     rbl_bad_arg
lsli   r3, 15
mov    r5, r3
bseti  r5, 20
bgeni  r9, 14
movi   r10, 0
bmaski r11, 16
cf_loop:
bsr    call_hv_kick_asic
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
br     rbl_reply_ok

# ==================== 0x07 LOAD_BUF ====================
cmd_load_buf:
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     lb_can
ld.w   r10, (r6, 0x2C)
ld.w   r11, (r6, 0x28)
br     lb_crc
lb_can:
cmpnei r9, 4
bt     rbl_bad_arg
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
bgeni  r2, 9
cmphs  r2, r1
bf     rbl_bad_arg
cmpnei r11, 0
bf     lb_crc
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
bgeni  r3, 22
bseti  r3, 6
addu   r3, r10
mov    r5, r3
addu   r5, r11
movi   r12, 0x68
lsli   r12, 9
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
bsr    call_hv_kick_asic
bsr    can_poll_mb15
cmpnei r1, 0
bt     lb_can_got
ld.w   r1, (r2, 0x10)
subu   r1, r13
zexth  r1
cmphs  r1, r14
bf     lb_can_w
movi   r2, 4
br     rbl_reply_err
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
bseti  r3, 6
addu   r3, r10
mov    r5, r11
bsr    crc32_buf
bsr    set_r4_pay
st.w   r10, (r4, 0)
movi   r3, 4
br     rbl_reply_ok

# ==================== 0x09 READ_MEM ====================
cmd_read_mem:
cmpnei r9, 6
bt     rbl_bad_arg
bsr    read_be32_r4
mov    r3, r1
ld.b   r5, (r4, 4)
lsli   r5, 8
ld.b   r1, (r4, 5)
or     r5, r1
bgeni  r1, 8
cmphs  r1, r5
bf     rbl_bad_arg
bgeni  r4, 22
bseti  r4, 6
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
br     rbl_reply_ok

# ==================== 0x0A REBOOT ====================
cmd_reboot:
cmpnei r9, 1
bt     rbl_bad_arg
ld.b   r10, (r4, 0)
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
rb_tc:
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     rb_tc
cmpnei r10, 0
bt     rb_sbl
# mode=0: pristine chain-boot straight to orig_vec0 (if hooked) else vec[0]!
# Jumping straight to the app ensures stock firmware handles KL15 shutdown & releases KL30 self-hold.
movi   r1, 0
ld.w   r9, (r1, 0)
bgeni  r3, 9
addi   r3, 4                # 0x00000204
ld.w   r1, (r3, 0)
movi   r2, 0x4D             # "MK60" = 0x4D4B3630
lsli   r2, 8
movi   r4, 0x4B
or     r2, r4
lsli   r2, 8
movi   r4, 0x36
or     r2, r4
lsli   r2, 8
movi   r4, 0x30
or     r2, r4
cmpne  r1, r2
bt     rb_go_app
ld.w   r9, (r3, 8)          # orig_vec0 @ 0x0000020C
rb_go_app:
br     rbl_chain_boot
rb_sbl:
ld.w   r2, (r6, 8)
bgeni  r1, 16
subu   r2, r1
jmp    r2

# ---- TouCAN 500 kbps (16-bit accesses!) ----
can_init_500k:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r3, (r0, 4)
ld.w   r3, (r6, 4)
movi   r1, 0x50
lsli   r1, 8
st.h   r1, (r3, 0)
ci_frz:
bsr    call_hv_kick_asic
ld.h   r1, (r3, 0)
btsti  r1, 11
bf     ci_frz
movi   r1, 0x12
st.b   r1, (r3, 7)
movi   r1, 0x03
st.b   r1, (r3, 8)
movi   r1, 0x24
st.b   r1, (r3, 9)
bmaski r1, 11
lsli   r1, 5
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
st.h   r1, (r2, 4)
movi   r1, 0x40
lsli   r1, 8
st.h   r1, (r3, 0)
ci_rdy:
bsr    call_hv_kick_asic
ld.h   r1, (r3, 0)
btsti  r1, 11
bt     ci_rdy
ld.w   r3, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

# ==================== MAIN COMMAND LOOP (CENTER OF FLASH IMAGE) ====================
rbl_set_clpc:
subi   r0, 4
st.w   r15, (r0, 0)         # save rbl_entry return address
bsr    rbl_cl_cap           # sets r15 = rbl_cmd_loop
rbl_cmd_loop:
bgeni  r0, 22
bseti  r0, 12
ld.w   r1, (r6, 16)         # snapshot asic_kicks for 60 s idle auto-release
st.w   r1, (r6, 0x24)
bsr    s2_recv_cmd
cmpnei r8, 0
bf     rbl_cmd_loop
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
cmpnei r8, 11
bf     cmd_prog_multi
cmpnei r8, 12
bf     cmd_read_shadow
cmpnei r8, 13
bf     cmd_prog_shadow
cmpnei r8, 14
bf     cmd_chain_sram
movi   r2, 1
br     rbl_reply_err

rbl_cl_cap:
st.w   r15, (r6, 0x20)      # save rbl_cmd_loop PC for SRAM fault catcher
ld.w   r15, (r0, 0)         # restore rbl_entry return address
addi   r0, 4
jmp    r15

rbl_bad_arg:
movi   r2, 3
rbl_reply_err:
movi   r3, 0
bsr    s2_send_reply
br     rbl_cmd_loop
rbl_reply_ok:
movi   r2, 0
bsr    s2_send_reply
br     rbl_cmd_loop

# ---- SRAM HV/SIE Kernel Trampolines (0x00400240 + slot) ----
# Uses `bsr rbl_jmp_rX` + `jmp rX` so only 100% proven M-CORE opcodes are emitted.
call_hv_kick_asic:
mfcr   r1, vbr              # VBR == 0 during cold 4 MHz knock window -> ZERO SRAM/QSPI/ASIC calls!
cmpnei r1, 0
bf     chk_skip
subi   r0, 4
st.w   r15, (r0, 0)
bgeni  r1, 22
bseti  r1, 9
bseti  r1, 6
addi   r1, 4                # +0x04
bsr    rbl_jmp_r1
ld.w   r15, (r0, 0)
addi   r0, 4
chk_skip:
jmp    r15

# 60-second idle auto-release (0x2180 = 8576 kicks @ 7 ms = 60.032 s):
# If host disappears (PC crash / USB unplug on-car), chain-boot valid app (so stock handles KL15
# power-down) or stop kicking Safety ASIC (so factory watchdog drops KL30 self-hold / resets!).
rbl_check_idle:
ld.w   r1, (r6, 16)
ld.w   r2, (r6, 0x24)
subu   r1, r2
movi   r2, 0x43
lsli   r2, 7                # 0x2180 = 8576 kicks (~60.0 s)
cmphs  r1, r2
bt     rbl_idle_timeout
jmp    r15

rbl_idle_timeout:
bgeni  r3, 9
addi   r3, 4                # 0x00000204
ld.w   r1, (r3, 0)
movi   r2, 0x4D             # "MK60"
lsli   r2, 8
movi   r4, 0x4B
or     r2, r4
lsli   r2, 8
movi   r4, 0x36
or     r2, r4
lsli   r2, 8
movi   r4, 0x30
or     r2, r4
cmpne  r1, r2
bt     rbl_wdog_drop
ld.w   r9, (r3, 8)          # orig_vec0
ld.w   r2, (r9, 0)
not    r2
cmpnei r2, 0
bf     rbl_wdog_drop        # app erased -> stop kicking Safety ASIC so factory watchdog resets/powers off!
br     rbl_chain_boot       # app valid -> chain-boot stock so KL15 power-down releases KL30!
rbl_wdog_drop:
br     rbl_wdog_drop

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
bsr    call_hv_kick_asic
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

call_hv_asic16:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
bgeni  r2, 22
bseti  r2, 9
bseti  r2, 6
addi   r2, 32               # +0x20
bsr    rbl_jmp_r2
ld.w   r2, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

call_hv_asic_cs0:
subi   r0, 8
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
bgeni  r2, 22
bseti  r2, 9
bseti  r2, 6
addi   r2, 32
addi   r2, 4                # +0x24
bsr    rbl_jmp_r2
ld.w   r2, (r0, 4)
ld.w   r15, (r0, 0)
addi   r0, 8
jmp    r15

call_hv_slot:
# Calls 0x00400240 + r1 (clobbers r14 only; preserves r1..r13 except return vals!)
subi   r0, 4
st.w   r15, (r0, 0)
bgeni  r14, 22
bseti  r14, 9
bseti  r14, 6
addu   r14, r1
bsr    rbl_jmp_r14
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

rbl_jmp_r1:
jmp    r1
rbl_jmp_r2:
jmp    r2
rbl_jmp_r14:
jmp    r14

# ---- Shared Helpers ----
load_cmfr_r3:
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20
movi   r2, 5
lsli   r2, 8
subu   r3, r2
cmpnei r1, 0
bf     lcm_ret
addi   r3, 32
lcm_ret:
jmp    r15

set_r4_pay:
mov    r4, r6
addi   r4, 32
addi   r4, 16               # r6 + 0x30 (0x00400E30)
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

sci_rx_byte:
subi   r0, 4
st.w   r15, (r0, 0)
srx_w:
bsr    call_hv_kick_asic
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
bsr    call_hv_kick_asic
ld.h   r1, (r7, 12)
btsti  r1, 8
bf     stx_w1
st.h   r2, (r7, 14)
stx_w2:
bsr    call_hv_kick_asic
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

# ---- Unified Transport RX / TX ----
s2_recv_cmd:
subi   r0, 4
st.w   r15, (r0, 0)
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     rc_can
rc_kl_sync:
bsr    call_hv_kick_asic
bsr    rbl_check_idle
ld.h   r1, (r7, 12)
btsti  r1, 6                # SC1SR.RDRF?
bf     rc_kl_sync
ld.h   r1, (r7, 14)
zextb  r1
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
bgeni  r2, 9
cmphs  r2, r1
bf     rc_kl_bad
st.w   r11, (r6, 0x2C)
st.w   r12, (r6, 0x28)
bgeni  r5, 22
bseti  r5, 6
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

rc_can:
movi   r1, 0x6C
lsli   r1, 9
bsr    can_arm_mb15
rc_can_w0:
bsr    call_hv_kick_asic
bsr    rbl_check_idle
bsr    can_poll_mb15
cmpnei r1, 0
bf     rc_can_w0
bsr    set_r4_pay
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
ld.w   r1, (r4, 4)
st.w   r1, (r4, 8)
movi   r10, 4
movi   r11, 1
rc_can_wN:
cmphs  r10, r9
bt     rc_can_done
movi   r1, 0x6C
lsli   r1, 9
bsr    can_arm_mb15
rc_can_pN:
bsr    call_hv_kick_asic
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
addi   r4, 8
rc_ret:
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15

s2_send_reply:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r10, (r0, 4)
st.w   r11, (r0, 8)
ld.b   r1, (r6, 2)
cmpnei r1, 0
bt     sr_can
bgeni  r14, 12              # ~0.7 ms K-line half-duplex bus turnaround before 0xA5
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

can_tx_6c1:
subi   r0, 12
st.w   r15, (r0, 0)
st.w   r2, (r0, 4)
st.w   r5, (r0, 8)
ld.w   r5, (r6, 4)
mov    r2, r5
movi   r1, 0x16
lsli   r1, 4
addu   r2, r1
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
bsr    call_hv_kick_asic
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
addi   r1, 16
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

# ==================== Flash/Shadow Guards & CMFR Commands ====================
check_self_tok:
movi   r14, 0x53
lsli   r14, 8
movi   r1, 0x42
or     r14, r1
lsli   r14, 8
movi   r1, 0x4C
or     r14, r1
lsli   r14, 8
movi   r1, 0x21
or     r14, r1
mov    r1, r11
xor    r1, r14
jmp    r15

# check_block_guard (Layer 2): r10=block_idx, r11=unlock, r12=flags (b0=allow_blk0, b1=is_prog)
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
subi   r1, 1
cmpne  r10, r1
bf     cbg_prot             # last block (PROT/PMNL) ALWAYS refused!
subi   r1, 1
cmpne  r10, r1
bt     cbg_chk_b0
bsr    check_self_tok       # second-to-last block requires UNLOCK_SELF_TOKEN
cmpnei r1, 0
bt     cbg_prot
ld.b   r1, (r6, 3)
btsti  r12, 1
bf     cbg_clr_stl
btsti  r1, 0                # PROG requires stl_ff_verified == 1
bf     cbg_prot
br     cbg_epee
cbg_clr_stl:
bclri  r1, 0
st.b   r1, (r6, 3)
br     cbg_epee
cbg_chk_b0:
cmpnei r10, 0
bt     cbg_epee
btsti  r12, 0
bf     cbg_prot
movi   r14, 0x42            # UNLOCK_BLK0_TOKEN ("BLK0" = 0x424C4B30)
lsli   r14, 8
movi   r2, 0x4C
or     r14, r2
lsli   r14, 8
movi   r2, 0x4B
or     r14, r2
lsli   r14, 8
movi   r2, 0x30
or     r14, r2
cmpne  r11, r14
bt     cbg_prot
cbg_epee:
mov    r1, r10
lsri   r1, 3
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

# ==================== 0x0C READ_SHADOW ====================
cmd_read_shadow:
cmpnei r9, 6
bt     rbl_bad_arg
ld.b   r8, (r4, 0)
ld.w   r1, (r6, 8)
lsri   r1, 18
cmphs  r8, r1
bt     rbl_bad_arg
ld.b   r9, (r4, 1)
cmplti r9, 2
bf     rbl_bad_arg
ld.b   r10, (r4, 2)
lsli   r10, 8
ld.b   r1, (r4, 3)
or     r10, r1
ld.b   r11, (r4, 4)
lsli   r11, 8
ld.b   r1, (r4, 5)
or     r11, r1
mov    r1, r10
or     r1, r11
btsti  r1, 0
bt     rbl_bad_arg
bgeni  r1, 7
cmphs  r1, r11
bf     rbl_bad_arg
mov    r12, r10
addu   r12, r11
bgeni  r1, 8
cmphs  r1, r12
bf     rbl_bad_arg
mov    r1, r8
bsr    load_cmfr_r3
cmpnei r9, 0
bf     rsh_m
movi   r1, 1
lsli   r1, 8
addu   r3, r1
rsh_m:
mov    r2, r8
lsli   r2, 18
cmpnei r9, 0
bf     rsh_ma
bseti  r2, 20
rsh_ma:
addu   r2, r10
movi   r1, 0x1C             # hv_shadow_read_chunk (runs in SRAM!)
bsr    call_hv_slot
bgeni  r1, 8
cmpne  r12, r1
bt     rsh_rep
mov    r2, r8
lsli   r2, 1
addu   r2, r9
addi   r2, 1
bgenr  r1, r2
ld.b   r2, (r6, 3)
or     r2, r1
st.b   r2, (r6, 3)
rsh_rep:
mov    r3, r11
br     rbl_reply_ok

# ==================== 0x0D PROG_SHADOW ====================
cmd_prog_shadow:
cmpnei r9, 9
bt     rbl_bad_arg
ld.b   r8, (r4, 0)
addi   r4, 1
bsr    read_be32_r4
mov    r13, r1
addi   r4, 4
bsr    read_be32_r4
mov    r11, r1
ld.w   r1, (r6, 8)
lsri   r1, 18
cmphs  r8, r1
bt     rbl_bad_arg
movi   r14, 0x53            # "SHDW" = 0x53484457
lsli   r14, 8
movi   r1, 0x48
or     r14, r1
lsli   r14, 8
movi   r1, 0x44
or     r14, r1
lsli   r14, 8
movi   r1, 0x57
or     r14, r1
cmpne  r11, r14
bt     pm_prot
mov    r1, r8
bsr    load_cmfr_r3
ld.w   r1, (r3, 8)
btsti  r1, 5
bt     psh_crc
movi   r2, 16
br     rbl_reply_err
psh_crc:
mov    r12, r3
bgeni  r3, 22
bseti  r3, 6
bgeni  r5, 9
bsr    crc32_buf
cmpne  r10, r13
bf     psh_go
movi   r2, 2
br     rbl_reply_err
psh_go:
mov    r3, r12
mov    r4, r8
lsli   r4, 18
movi   r1, 0x18             # hv_shadow_prog_buf (runs in SRAM!)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
bsr    set_r4_pay
st.w   r1, (r4, 0)
movi   r3, 4
br     rbl_reply_ok

# ==================== 0x0E CHAIN_SRAM (IN-PLACE SELF-UPDATE / UNINSTALL HANDOFF) ====================
# Payload (8 B): exp_crc32_be(4), unlock_be(4) == UNLOCK_SELF_TOKEN ("SBL!").
# Verifies 512 B SRAM staging buffer @ 0x00400040 (holding s1_body), sends ST_OK, passes live State
# Struct regs (r8=toucan, r9=flash_size, r10=sram_size, r12=lfsr_tok, r13=lfsr_state) to 0x00400040!
cmd_chain_sram:
cmpnei r9, 8
bt     rbl_bad_arg
bsr    read_be32_r4
mov    r13, r1
addi   r4, 4
bsr    read_be32_r4
mov    r11, r1
bsr    check_self_tok
cmpnei r1, 0
bt     pm_prot
bgeni  r3, 22
bseti  r3, 6
bgeni  r5, 9
bsr    crc32_buf
cmpne  r10, r13
bf     cs_go
movi   r2, 2
br     rbl_reply_err
cs_go:
movi   r2, 0
movi   r3, 0
bsr    s2_send_reply
cs_tc:
ld.h   r1, (r7, 12)
btsti  r1, 7
bf     cs_tc
ld.w   r8, (r6, 4)
ld.w   r9, (r6, 8)
ld.w   r10, (r6, 12)
ld.b   r12, (r6, 0)
ld.b   r13, (r6, 1)
bgeni  r1, 22
bseti  r1, 6
jmp    r1

# ==================== 0x06 ERASE_BLOCK (ENFORCED ATOMIC SHADOW PRESERVATION!) ====================
cmd_erase_block:
cmpnei r9, 6
bt     rbl_bad_arg
ld.b   r10, (r4, 0)         # block_idx
ld.b   r12, (r4, 1)
bclri  r12, 1
addi   r4, 2
bsr    read_be32_r4
mov    r11, r1
bsr    check_block_guard
cmpnei r2, 0
bt     rbl_reply_err
mov    r4, r10
lsli   r4, 15
# Bank-local Block 0 (Block 0 or Block 8): ENFORCE READ_SHADOW gate + atomic SRAM snapshot!
cmpnei r5, 1
bt     eb_do_erase
ld.b   r1, (r6, 3)
movi   r2, 0x06
cmpnei r10, 0
bf     eb_sh_chk
movi   r2, 0x18
eb_sh_chk:
and    r1, r2
cmpne  r1, r2
bf     eb_sh_snap
movi   r2, 21               # ST_ERR_SHADOW_NOT_BACKED_UP
br     rbl_reply_err
eb_sh_snap:
mov    r8, r3               # save main_cmfr
mov    r2, r4
bgeni  r10, 22
bseti  r10, 6               # 0x00400040 (main shadow 256 B)
movi   r1, 0x10             # hv_shadow_copy_256
bsr    call_hv_slot
mov    r3, r8
movi   r1, 1
lsli   r1, 8
addu   r3, r1               # par_cmfr
mov    r2, r4
bseti  r2, 20
bgeni  r10, 22
bseti  r10, 8
bseti  r10, 6               # 0x00400140 (par shadow 256 B)
movi   r1, 0x10             # hv_shadow_copy_256
bsr    call_hv_slot
mov    r3, r8
eb_do_erase:
mov    r8, r3
movi   r1, 0x08             # hv_erase_array (runs in SRAM!)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
st.w   r1, (r6, 0x24)
mov    r3, r8
movi   r1, 1
lsli   r1, 8
addu   r3, r1
bseti  r4, 20
movi   r1, 0x08             # hv_erase_array (parity)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
st.w   r1, (r6, 0x28)
movi   r9, 0                # SHADOW_ST_NONE
cmpnei r5, 1
bt     eb_reply
# Bank-local Block 0/8: check if HW preserved both shadows unchanged, else restore verbatim!
bclri  r4, 20
mov    r3, r8
mov    r2, r4
bgeni  r10, 22
bseti  r10, 6
movi   r1, 0x14             # hv_shadow_cmp_256
bsr    call_hv_slot
cmpnei r1, 0
bt     eb_sh_rest
mov    r3, r8
movi   r1, 1
lsli   r1, 8
addu   r3, r1
mov    r2, r4
bseti  r2, 20
bgeni  r10, 22
bseti  r10, 8
bseti  r10, 6
movi   r1, 0x14             # hv_shadow_cmp_256
bsr    call_hv_slot
cmpnei r1, 0
bt     eb_sh_rest
movi   r9, 2                # SHADOW_ST_HW_PRESERVED
br     eb_reply
eb_sh_rest:
mov    r3, r8
movi   r1, 0x18             # hv_shadow_prog_buf (restores & bit-for-bit verifies!)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
movi   r9, 1                # SHADOW_ST_RESTORED
eb_reply:
bsr    set_r4_pay
ld.w   r1, (r6, 0x24)
st.h   r1, (r4, 0)
ld.w   r1, (r6, 0x28)
st.h   r1, (r4, 2)
st.b   r9, (r4, 4)
movi   r3, 5
br     rbl_reply_ok

# ==================== 0x08 PROG_BUF ====================
cmd_prog_buf:
cmpnei r9, 14
bt     rbl_bad_arg
bsr    read_be32_r4
mov    r8, r1
ld.b   r9, (r4, 4)
lsli   r9, 8
ld.b   r1, (r4, 5)
or     r9, r1
addi   r4, 6
bsr    read_be32_r4
mov    r13, r1
addi   r4, 4
bsr    read_be32_r4
mov    r11, r1
movi   r1, 63
mov    r2, r8
or     r2, r9
and    r2, r1
cmpnei r2, 0
bt     rbl_bad_arg
cmpnei r9, 0
bf     rbl_bad_arg
bgeni  r1, 9
cmphs  r1, r9
bf     rbl_bad_arg
bmaski r1, 15
and    r1, r8
addu   r1, r9
bgeni  r2, 15
cmphs  r2, r1
bf     rbl_bad_arg
mov    r10, r8
lsri   r10, 15
movi   r12, 3               # b0=allow_blk0(w/token), b1=is_prog
bsr    check_block_guard
cmpnei r2, 0
bt     rbl_reply_err
mov    r12, r3
bgeni  r3, 22
bseti  r3, 6
mov    r11, r5
mov    r5, r9
bsr    crc32_buf
cmpne  r10, r13
bf     pb_crc_ok
movi   r2, 2
br     rbl_reply_err
pb_crc_ok:
movi   r1, 0
st.w   r1, (r6, 0x24)
st.w   r1, (r6, 0x28)
ld.b   r1, (r6, 3)
bclri  r1, 5
bclri  r1, 6
st.b   r1, (r6, 3)
bgeni  r10, 22
bseti  r10, 6
mov    r5, r11
pb_page_loop:
cmpnei r9, 0
bf     pb_done
mov    r3, r12
movi   r1, 1
lsli   r1, 8
addu   r3, r1
mov    r4, r8
bclri  r4, 15
bclri  r4, 16
bclri  r4, 17
bseti  r4, 20
movi   r1, 0x0C             # hv_prog_page64 (parity FIRST)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
ld.w   r14, (r6, 0x24)
addu   r14, r1
st.w   r14, (r6, 0x24)
mov    r3, r12
mov    r4, r8
bclri  r4, 15
bclri  r4, 16
bclri  r4, 17
movi   r1, 0x0C             # hv_prog_page64 (main SECOND)
bsr    call_hv_slot
cmpnei r2, 0
bt     rbl_reply_err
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
pb_err:
br     rbl_reply_err
pb_done:
bsr    set_r4_pay
ld.w   r1, (r6, 0x24)
st.h   r1, (r4, 0)
ld.w   r1, (r6, 0x28)
st.h   r1, (r4, 2)
movi   r3, 4
br     rbl_reply_ok

# ==================== 0x0B PROG_MULTI (PARALLEL BLOCKS[7:0]) ====================
cmd_prog_multi:
cmpnei r9, 12
bt     rbl_bad_arg
ld.b   r8, (r4, 0)
ld.b   r5, (r4, 1)
ld.b   r9, (r4, 2)
lsli   r9, 8
ld.b   r1, (r4, 3)
or     r9, r1
addi   r4, 4
bsr    read_be32_r4
mov    r13, r1
addi   r4, 4
bsr    read_be32_r4
mov    r11, r1
ld.w   r1, (r6, 8)
lsri   r1, 18
cmphs  r8, r1
bt     rbl_bad_arg
cmpnei r5, 0
bf     rbl_bad_arg
movi   r2, 63
and    r2, r9
cmpnei r2, 0
bt     rbl_bad_arg
bgeni  r2, 15
cmphs  r9, r2
bt     rbl_bad_arg
btsti  r5, 0                # bit 0 (Block 0 / Block 8) PERMANENTLY refused!
bt     pm_prot
subi   r1, 1
cmpne  r8, r1
bt     pm_epee
btsti  r5, 7                # last block PERMANENTLY refused!
bt     pm_prot
btsti  r5, 6                # second-to-last block?
bf     pm_epee
bsr    check_self_tok
cmpnei r1, 0
bt     pm_prot
ld.b   r1, (r6, 3)
btsti  r1, 0
bf     pm_prot
pm_epee:
mov    r1, r8
bsr    load_cmfr_r3
ld.w   r1, (r3, 8)
btsti  r1, 5
bt     pm_pop
movi   r2, 16
br     pb_err
pm_prot:
movi   r2, 17
pm_err:
br     pb_err
pm_pop:
mov    r12, r3
mov    r1, r5
movi   r2, 0
pm_pc_l:
cmpnei r1, 0
bf     pm_pc_d
btsti  r1, 0
bf     pm_pc_s
addi   r2, 1
pm_pc_s:
lsri   r1, 1
br     pm_pc_l
pm_pc_d:
lsli   r2, 6
bgeni  r3, 22
bseti  r3, 6
mov    r11, r5
mov    r5, r2
bsr    crc32_buf
cmpne  r10, r13
bf     pm_crc_ok
movi   r2, 2
br     pm_err
pm_crc_ok:
mov    r5, r11
ld.b   r1, (r6, 3)
bclri  r1, 5
bclri  r1, 6
st.b   r1, (r6, 3)
lsli   r8, 18
or     r8, r9
bgeni  r10, 22
bseti  r10, 6
# Parity FIRST
mov    r3, r12
movi   r1, 1
lsli   r1, 8
addu   r3, r1
mov    r4, r8
bseti  r4, 20
movi   r1, 0x0C             # hv_prog_page64
bsr    call_hv_slot
cmpnei r2, 0
bt     pm_err
st.w   r1, (r6, 0x24)
# Main SECOND
mov    r3, r12
mov    r4, r8
movi   r1, 0x0C             # hv_prog_page64
bsr    call_hv_slot
cmpnei r2, 0
bt     pm_err
st.w   r1, (r6, 0x28)
# Read-verify all programmed words across every set bit in r5
mov    r11, r5
mov    r9, r8
mov    r14, r10
pm_vb:
cmpnei r11, 0
bf     pb_done
btsti  r11, 0
bf     pm_vb_nxt
mov    r13, r9
movi   r3, 16
pm_vw:
ld.w   r1, (r13, 0)
ld.w   r2, (r14, 0)
cmpne  r1, r2
bt     pb_vfail
addi   r13, 4
addi   r14, 4
subi   r3, 1
cmpnei r3, 0
bt     pm_vw
pm_vb_nxt:
bgeni  r1, 15
addu   r9, r1
lsri   r11, 1
br     pm_vb
"#;

/// Assemble and link the complete Layer 2 Recovery Bootloader image (padded to 64 B CMFR page
/// boundary, `<= 32768 B`) with the 32-byte config header patched for `cfg`.
pub fn build_rbl_image(cfg: RblConfig) -> Result<Vec<u8>> {
    let mut flash_bin = masm::assemble(RBL_FLASH_ASM)
        .map_err(|e| anyhow!("RBL_FLASH_ASM error: {e}"))?;
    let mut hv_bin = masm::assemble(RBL_HV_KERN_ASM)
        .map_err(|e| anyhow!("RBL_HV_KERN_ASM error: {e}"))?;
    ensure!(
        hv_bin.len() <= RBL_HV_KERN_MAX,
        "RBL_HV_KERN_ASM is {} B, exceeds {RBL_HV_KERN_MAX} B SRAM budget",
        hv_bin.len()
    );
    // Pad both sections to 4-byte alignment
    while flash_bin.len() & 3 != 0 {
        flash_bin.push(0xFF);
    }
    while hv_bin.len() & 3 != 0 {
        hv_bin.push(0xFF);
    }

    let hv_kern_off = flash_bin.len();
    let hv_kern_len = hv_bin.len();
    ensure!(hv_kern_off <= u16::MAX as usize && hv_kern_len <= u16::MAX as usize);

    // Patch 32-byte header at +0x04..+0x1F
    flash_bin[0x04..0x08].copy_from_slice(&RBL_HEADER_MAGIC.to_be_bytes());
    flash_bin[0x08..0x0C].copy_from_slice(&cfg.sbl_base.to_be_bytes());
    flash_bin[0x0C..0x10].copy_from_slice(&cfg.flash_size.to_be_bytes());
    flash_bin[0x10..0x14].copy_from_slice(&cfg.sram_size.to_be_bytes());
    flash_bin[0x14..0x18].copy_from_slice(&cfg.toucan_base.to_be_bytes());
    flash_bin[0x18..0x1A].copy_from_slice(&cfg.asic_can_cmd.to_be_bytes());
    flash_bin[0x1A..0x1C].copy_from_slice(&cfg.asic_can_rec.to_be_bytes());
    flash_bin[0x1C..0x1E].copy_from_slice(&(hv_kern_off as u16).to_be_bytes());
    flash_bin[0x1E..0x20].copy_from_slice(&(hv_kern_len as u16).to_be_bytes());

    let mut image = flash_bin;
    image.extend_from_slice(&hv_bin);

    // Pad to 64-byte CMFR page boundary with 0xFF
    while image.len() & 63 != 0 {
        image.push(0xFF);
    }
    ensure!(
        image.len() <= RBL_IMAGE_MAX,
        "Layer 2 RBL image is {} B, exceeds 32 KB block",
        image.len()
    );
    Ok(image)
}

// ============================================================================
// Host Cold-Boot Knock + High-Level Workflows (Install, Flash, Uninstall)
// ============================================================================

/// Standard FIPS 180-4 SHA-256 (zero external crate dependencies).
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Default per-user directory for automatic MK60 flash & shadow-row backups (`~/.e46-mk60-tool/mk60_backups`).
pub fn mk60_backup_dir() -> PathBuf {
    ops::data_dir()
        .unwrap_or_else(|| PathBuf::from("work"))
        .join("mk60_backups")
}

/// User decision when `Flash Binary` discovers an outdated Layer 2 Recovery Bootloader on the ECU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RblUpdateDecision {
    UpdateNow,
    ContinueWithoutUpdate,
    Cancel,
}

/// Summary passed to the confirmation gate when `Flash Binary` detects that Block 0 will be
/// modified on a module that already has the Block 0 boot hook installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block0ChangeInfo {
    pub live_orig_vec0: u32,
    pub target_orig_vec0: u32,
    pub live_crc: u32,
    pub target_crc: u32,
    pub live_perr: u32,
    pub expected_perr: u32,
}

/// Offline pre-flight validation of a candidate MK60 `.bin` image before touching hardware.
/// Verifies size (`256 KB` or `512 KB`), checks that the second-to-last 32 KB block is 100% `0xFF`
/// (so it can never collide with the Recovery Bootloader), constructs the hooked Block 0
/// (verifying Teves `"LOCK"` marker, reset vector `orig_vec[0]` range/alignment, and Range-1 MISR
/// at `0x002F8`), verifies that `*(u32*)orig_vec0` is valid non-erased/non-zero code, and checks
/// all active MISR-32 ranges (Range 1 + Range 2+).
/// Returns `(flash_size, target_bytes_with_hooked_block0)`.
pub fn validate_flash_image(raw: &[u8]) -> Result<(u32, Vec<u8>)> {
    ensure!(
        raw.len() == 262_144 || raw.len() == 524_288,
        "Image must be exactly 256 KB (262,144 B) or 512 KB (524,288 B), got {} B",
        raw.len()
    );
    let flash_size = raw.len() as u32;
    let stl_blk = ((flash_size >> 15) - 2) as u8;
    let sbl_base = flash_size - 0x0001_0000;
    ensure!(
        raw[sbl_base as usize..sbl_base as usize + 32768]
            .iter()
            .all(|&b| b == 0xFF),
        "Image's second-to-last block {stl_blk} (0x{sbl_base:08X}..0x{:08X}) is NOT 100% 0xFF (would collide with Recovery Bootloader)!",
        sbl_base + 0x8000
    );
    let patched_blk0 = patch_block0(&raw[0..32768], sbl_base, flash_size)?;
    let meta = SblMeta::parse(&patched_blk0[RBL_META_ADDR as usize..RBL_META_ADDR as usize + RBL_META_SIZE])?;
    let v0_off = meta.orig_vec0 as usize;
    let entry_word = read_u32_be(raw, v0_off);
    ensure!(
        entry_word != 0x0000_0000 && entry_word != 0xFFFF_FFFF,
        "Reset target *(u32*)0x{:08X} is invalid (0x{entry_word:08X}) — refusing to flash blank/zeroed entry code!",
        meta.orig_vec0
    );
    // Verify ALL active MISR-32 ranges (Range 1 + Range 2+) so an un-checksummed binary is caught offline.
    if let Ok((_, _, active)) = find_misr_table(raw) {
        for (idx, start, end_excl) in active {
            let computed = misr_range(raw, start as usize, end_excl as usize);
            let stored = read_u32_be(raw, end_excl as usize);
            ensure!(
                stored == computed,
                "MISR-32 checksum mismatch in range [{idx}] [0x{start:06X}, 0x{end_excl:06X}) \
                 (stored 0x{stored:08X}, computed 0x{computed:08X}) — run Advanced -> Fix Checksum \
                 (or 'e46-mk60-tool fix-checksum') first!"
            );
        }
    }
    let mut target = raw.to_vec();
    target[0..32768].copy_from_slice(&patched_blk0);
    Ok((flash_size, target))
}

/// Complete Steps 3..6 of the Layer 2 two-way K-line knock after a valid `BLOK` challenge `nonce`
/// was received: send `GO`, verify `RDY`, `PING`, step up K-line baud descending, and optionally
/// upgrade to 500 kbps CAN via `CAN_PROBE`.
fn complete_knock_handshake<'a>(
    br: &'a mut Bridge,
    nonce: u8,
    knock_baud: u32,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    sink(Event::Log(format!("  RBL knock: got BLOK challenge (nonce=0x{nonce:02X}), sending GO confirm...")));

    let confirm = build_knock_confirm(nonce);
    br.drain_ready();
    br.kline_tx(&confirm)?;
    let rdy_deadline = Instant::now() + Duration::from_millis(350);
    let mut rx: Vec<u8> = Vec::new();
    let mut rdy_ver: Option<u16> = None;
    while Instant::now() < rdy_deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                rx.extend_from_slice(&f.payload);
                if rx.len() >= confirm.len() {
                    if let Some(v) = parse_knock_ready(&rx[confirm.len()..]) {
                        rdy_ver = Some(v);
                        break;
                    }
                }
            }
        }
    }
    let rdy_ver = rdy_ver.ok_or_else(|| {
        anyhow!(
            "RBL knock confirm did not receive RDY (rx: [{}])",
            ops::hexs(&rx[..rx.len().min(24)])
        )
    })?;
    sink(Event::Log(format!("  RBL knock: ACCEPTED (RDY ver=0x{rdy_ver:04X})!")));
    std::thread::sleep(Duration::from_millis(25));

    let mut sess = SblSession {
        br,
        transport: SblTransport::Kline,
        flash_size: 0,
        sram_size: 0,
        sink,
        disarmed: false,
        stats: crate::sbl::SblStats::default(),
        verbose_retries: false,
    };

    let p = match sess.ping() {
        Ok(p) => p,
        Err(_) => {
            std::thread::sleep(Duration::from_millis(20));
            sess.ping()?
        }
    };
    sess.flash_size = (p.flash_kb as u32) * 1024;
    sess.sram_size = (p.sram_kb as u32) * 1024;
    sess.log(format!(
        "RBL PING ({knock_baud} K-line): ver=0x{:04X}, CIR=0x{:04X}, flash={} KB, SRAM={} KB, EPEE={}, kicks={}, fault_pc=0x{:08X}",
        p.version, p.cir, p.flash_kb, p.sram_kb, p.epee as u8, p.asic_kicks, p.fault_pc
    ));

    // Only apply 28 MHz baud divisors & 500 kbps CAN probe when running at standard 9600/28 MHz.
    if knock_baud == 9600 {
        // Step up K-line baud first (descending 109375/57600/38400/19200 -> 9600) so BOTH K-line mode
        // AND any subsequent 0x0E CHAIN_SRAM handoff stream at max verified K-line speed (~345 ms)!
        let candidates: &[(u16, u32)] = if sess.br.kind() == LinkKind::GaugeS {
            &[(8, 109_375), (15, 58_333), (23, 38_043), (46, 19_022)]
        } else {
            &[(15, 57_600), (23, 38_400), (46, 19_200)]
        };
        for &(div, baud) in candidates {
            if sess.set_baud(div, baud).unwrap_or(false) {
                sess.log(format!("RBL: stepped K-line baud up to {baud} (SC1BR={div})."));
                break;
            }
        }

        if !kline_only && sess.br.kind() == LinkKind::GaugeS {
            if sess.can_probe(200)? {
                sess.log("RBL: upgraded active transport to 500 kbps CAN (0x6C0/0x6C1 + 0x680..0x69F).".into());
                return Ok(sess);
            }
            sess.log("RBL: CAN_PROBE saw no ACK - staying on K-line transport.".into());
        }
    }
    Ok(sess)
}

/// Stream `KNOCK_REQ` for up to `timeout_ms` on an already-open 8N1 K-line (respecting
/// `cancel_requested()`), returning `Some(nonce)` as soon as a valid `BLOK` challenge arrives.
fn poll_knock_challenge(
    br: &mut Bridge,
    timeout_ms: u64,
    knock_baud: u32,
    last_rx: &mut Vec<u8>,
) -> Result<Option<u8>> {
    let req = build_knock_req();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let poll_ms = if knock_baud < 9600 { 80 } else { 40 };
    let mut best_rx: Vec<u8> = Vec::new();

    while Instant::now() < deadline {
        if ops::cancel_requested() {
            if !best_rx.is_empty() {
                *last_rx = best_rx;
            }
            return Ok(None);
        }
        br.drain_ready();
        br.kline_tx(&req)?;
        let tx_end = Instant::now() + Duration::from_millis(poll_ms);
        last_rx.clear();
        while Instant::now() < tx_end {
            if ops::cancel_requested() {
                if last_rx.is_empty() && !best_rx.is_empty() {
                    *last_rx = best_rx;
                }
                return Ok(None);
            }
            if let Some(f) = br.poll()? {
                if f.cmd == proto::EVT_KLINE_RX {
                    last_rx.extend_from_slice(&f.payload);
                    // Scan the full RX buffer for "BLOK"+nonce+crc8 (KNOCK_REQ never contains
                    // "BLOK"), so a stray/dropped echo byte can never shift past the challenge.
                    if let Some(n) = parse_knock_challenge(last_rx) {
                        return Ok(Some(n));
                    }
                }
            }
        }
        if last_rx.len() > best_rx.len() {
            best_rx.clone_from(last_rx);
        }
    }
    if last_rx.is_empty() && !best_rx.is_empty() {
        *last_rx = best_rx;
    }
    Ok(None)
}

/// Perform the 3-step K-line two-way knock into an active Layer 2 Recovery Bootloader at `knock_baud`
/// (standard is `9600 8N1`; `4800` recovers a legacy 14 MHz RFD=1 image).
#[allow(clippy::too_many_arguments)]
pub fn connect_knock_at_baud<'a>(
    br: &'a mut Bridge,
    cycle_relay: bool,
    off_ms: u64,
    timeout_ms: u64,
    kline_only: bool,
    knock_baud: u32,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    br.can_close().ok();
    br.kline_open_fmt(knock_baud, 1)?; // 8N1 (matches Layer 2 RBL SCI1 SCC1R1=0x000C)
    std::thread::sleep(Duration::from_millis(20));

    if cycle_relay {
        sink(Event::Log(format!("RBL knock ({knock_baud} baud): cycling KL15 relay OFF ({off_ms} ms) then ON...")));
        br.relay_set(false)?;
        sink(Event::Ign(false));
        std::thread::sleep(Duration::from_millis(off_ms));
        br.drain_ready();
        br.relay_set(true)?;
        sink(Event::Ign(true));
        std::thread::sleep(Duration::from_millis(15));
    } else {
        sink(Event::Log(format!("RBL knock: streaming {knock_baud}-baud two-way K-line knock...")));
    }

    let mut rx: Vec<u8> = Vec::new();
    let nonce = poll_knock_challenge(br, timeout_ms, knock_baud, &mut rx)?.ok_or_else(|| {
        if cycle_relay {
            br.kline_close().ok();
            br.relay_set(false).ok();
            sink(Event::Ign(false));
        }
        anyhow!(
            "RBL knock timed out after {timeout_ms} ms with no BLOK challenge (last rx: [{}])",
            ops::hexs(&rx[..rx.len().min(24)])
        )
    })?;
    complete_knock_handshake(br, nonce, knock_baud, kline_only, sink)
}

/// Probe for a Layer 2 `BLOK` challenge nonce without consuming `'a` borrows on `br`/`sink`.
/// Returns `Ok(Some(nonce))` if Layer 2 answered, or `Ok(None)` cleanly (closing K-line & relay
/// in bench mode) so callers can fall back to OEM mfg with zero borrow-checker friction.
#[allow(clippy::too_many_arguments)]
fn probe_knock_nonce_auto(
    br: &mut Bridge,
    auto_ign: bool,
    off_ms: u64,
    threshold_mv: u16,
    probe_only: bool,
    sink: Sink<'_>,
) -> Result<Option<u8>> {
    if ops::cancel_requested() {
        return Ok(None);
    }
    br.can_close().ok();
    br.kline_open_fmt(9600, 1)?; // 8N1 (matches Layer 2 RBL SCI1 SCC1R1=0x000C)
    std::thread::sleep(Duration::from_millis(20));

    let mut rx: Vec<u8> = Vec::new();
    let is_cable = br.kind().is_cable();

    if !is_cable && !auto_ign {
        let win_ms = if probe_only { 550 } else { 3000 };
        sink(Event::Log(format!(
            "RBL knock (9600 8N1): cycling KL15 relay OFF ({off_ms} ms) then ON{}...",
            if probe_only { " (probing for Recovery Bootloader)" } else { "" }
        )));
        br.relay_set(false)?;
        sink(Event::Ign(false));
        std::thread::sleep(Duration::from_millis(off_ms));
        if ops::cancel_requested() {
            br.kline_close().ok();
            return Ok(None);
        }
        br.drain_ready();
        br.relay_set(true)?;
        sink(Event::Ign(true));
        std::thread::sleep(Duration::from_millis(15));
        if let Some(nonce) = poll_knock_challenge(br, win_ms, 9600, &mut rx)? {
            return Ok(Some(nonce));
        }
        br.kline_close().ok();
        br.relay_set(false).ok();
        sink(Event::Ign(false));
        return Ok(None);
    }

    if let Some(nonce) = poll_knock_challenge(br, 220, 9600, &mut rx)? {
        return Ok(Some(nonce));
    }
    if ops::cancel_requested() {
        br.kline_close().ok();
        return Ok(None);
    }

    const MIN_OFF_DEBOUNCE: Duration = Duration::from_millis(100);
    const ONCAR_SILENT_DELAY_SECS: u64 = 2; // silent buffer before visible 10 s countdown starts
    const ONCAR_COUNTDOWN_SECS: u64 = 10;
    const ONCAR_TOTAL_COLD_OFF_SECS: u64 = ONCAR_SILENT_DELAY_SECS + ONCAR_COUNTDOWN_SECS;
    const MAX_ADC_ERRS: u32 = 4;

    if !is_cable {
        // Keep K-line closed while polling A5 so ignition-switch K-line noise cannot emit
        // EVT_KLINE_RX frames concurrently with host CMD_ADC_READ traffic on ESP32-S3 TinyUSB.
        br.kline_close().ok();
        br.relay_set(false).ok();
        let init_mv = br
            .adc_read()
            .context("Gauge.S A5 ADC read failed before watching ignition")?;
        let mut last_high = init_mv >= threshold_mv;
        let mut need_cold_wait = last_high;
        let mut low_since: Option<Instant> = if last_high {
            None
        } else {
            Some(Instant::now() - Duration::from_secs(60))
        };
        let mut ready_logged = !need_cold_wait;
        let mut last_shown_rem: Option<u8> = None;
        let mut adc_errs: u32 = 0;
        sink(Event::Ign(last_high));
        sink(Event::IgnPrompt(if last_high {
            ops::IgnPrompt::TurnOff
        } else {
            ops::IgnPrompt::TurnOn
        }));
        sink(Event::Log(if last_high {
            "RBL knock (on-car): ignition is ALREADY ON — turn OFF, wait ~10 s (until DME relay clicks off / MK60 powers down), then turn ON. Watching A5...".into()
        } else {
            "RBL knock (on-car): turn ignition ON to enter Recovery Bootloader. Watching A5...".into()
        }));
        let mut last_log = Instant::now() - Duration::from_secs(10);
        loop {
            if ops::cancel_requested() {
                sink(Event::IgnPrompt(ops::IgnPrompt::Clear));
                br.kline_close().ok();
                return Ok(None);
            }
            let mv = match br.adc_read() {
                Ok(v) => {
                    adc_errs = 0;
                    v
                }
                Err(e) => {
                    adc_errs += 1;
                    if adc_errs >= MAX_ADC_ERRS {
                        sink(Event::IgnPrompt(ops::IgnPrompt::Clear));
                        anyhow::bail!(
                            "Gauge.S A5 ADC read failed {adc_errs} times in a row ({e}) — dongle stalled or disconnected."
                        );
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            let high = mv >= threshold_mv;
            if high != last_high {
                sink(Event::Ign(high));
            }
            if !high {
                let just_dropped = last_high;
                let t0 = *low_since.get_or_insert_with(Instant::now);
                last_high = false;
                if need_cold_wait {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let adj_ms = elapsed_ms.saturating_sub(ONCAR_SILENT_DELAY_SECS * 1000);
                    let shown_elapsed_s = adj_ms / 1000;
                    let rem = ONCAR_COUNTDOWN_SECS.saturating_sub(shown_elapsed_s) as u8;
                    if just_dropped {
                        ready_logged = false;
                        last_shown_rem = Some(ONCAR_COUNTDOWN_SECS as u8);
                        sink(Event::IgnPrompt(ops::IgnPrompt::Countdown {
                            remaining_secs: ONCAR_COUNTDOWN_SECS as u8,
                            total_secs: ONCAR_COUNTDOWN_SECS as u8,
                        }));
                        sink(Event::Log(format!(
                            "  A5 = {:.1} V (ignition OFF — wait ~{ONCAR_COUNTDOWN_SECS} s for DME relay / MK60 power-down...)",
                            (mv as f32) / 1000.0
                        )));
                        last_log = Instant::now();
                    } else if rem > 0 {
                        if last_shown_rem != Some(rem) {
                            last_shown_rem = Some(rem);
                            sink(Event::IgnPrompt(ops::IgnPrompt::Countdown {
                                remaining_secs: rem,
                                total_secs: ONCAR_COUNTDOWN_SECS as u8,
                            }));
                            if shown_elapsed_s > 0 && shown_elapsed_s % 2 == 0 {
                                sink(Event::Log(format!(
                                    "  A5 = {:.1} V (ignition OFF {shown_elapsed_s} s / {ONCAR_COUNTDOWN_SECS} s — wait for DME relay click...)",
                                    (mv as f32) / 1000.0
                                )));
                                last_log = Instant::now();
                            }
                        }
                    } else if !ready_logged {
                        ready_logged = true;
                        last_shown_rem = Some(0);
                        sink(Event::IgnPrompt(ops::IgnPrompt::TurnOn));
                        sink(Event::Log(format!(
                            "  A5 = {:.1} V (ignition OFF {ONCAR_COUNTDOWN_SECS} s — READY, turn ignition ON now!)",
                            (mv as f32) / 1000.0
                        )));
                        last_log = Instant::now();
                    } else if last_log.elapsed() >= Duration::from_secs(4) {
                        sink(Event::Log(format!(
                            "  A5 = {:.1} V (ignition OFF — READY, turn ignition ON now!)",
                            (mv as f32) / 1000.0
                        )));
                        last_log = Instant::now();
                    }
                } else if last_log.elapsed() >= Duration::from_secs(2) {
                    sink(Event::Log(format!("  A5 = {:.1} V (waiting for ignition ON)", (mv as f32) / 1000.0)));
                    last_log = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if last_log.elapsed() >= Duration::from_secs(2) && last_high {
                sink(Event::Log(format!(
                    "  A5 = {:.1} V (ignition ON — turn OFF for ~{ONCAR_COUNTDOWN_SECS} s, then ON)",
                    (mv as f32) / 1000.0
                )));
                last_log = Instant::now();
            }
            let off_dur = low_since.map(|t| t.elapsed());
            let rising = !last_high
                && off_dur.map(|d| d >= MIN_OFF_DEBOUNCE).unwrap_or(false);
            last_high = true;
            low_since = None;
            last_shown_rem = None;
            if !rising {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            sink(Event::IgnPrompt(ops::IgnPrompt::Clear));
            sink(Event::Log("  ignition edge sensed (A5) — streaming 9600 8N1 RBL knock...".into()));
            let t_open = Instant::now();
            br.kline_open_fmt(9600, 1)?;
            let settle_left = 10u64.saturating_sub(t_open.elapsed().as_millis() as u64);
            if settle_left > 0 {
                std::thread::sleep(Duration::from_millis(settle_left));
            }
            rx.clear();
            if let Some(nonce) = poll_knock_challenge(br, 500, 9600, &mut rx)? {
                return Ok(Some(nonce));
            }
            let rx_hex = ops::hexs(&rx[..rx.len().min(24)]);
            if need_cold_wait && off_dur.map(|d| d < Duration::from_secs(ONCAR_TOTAL_COLD_OFF_SECS)).unwrap_or(false) {
                sink(Event::Log(format!(
                    "  no BLOK reply on that cycle (ignition was only OFF {:.1} s — MK60 self-hold / DME relay likely stayed up; leave OFF until READY next time; last rx: [{rx_hex}]).",
                    off_dur.unwrap_or_default().as_secs_f32()
                )));
            } else {
                sink(Event::Log(format!(
                    "  no BLOK reply on that cycle (last rx: [{rx_hex}])."
                )));
            }
            br.kline_close().ok();
            // If ignition was already OFF when we started (!need_cold_wait), it may have only been
            // OFF briefly (MK60 still powered by DME relay / KL30 self-hold). Do one guided ~10 s
            // cold-off cycle before giving up and falling back to OEM mfg.
            if probe_only && need_cold_wait {
                return Ok(None);
            }
            let was_quick = !need_cold_wait;
            need_cold_wait = true;
            ready_logged = false;
            sink(Event::IgnPrompt(ops::IgnPrompt::TurnOff));
            sink(Event::Log(if was_quick && probe_only {
                format!(
                    "  ignition may have only been OFF briefly (MK60 still powered) — turn ignition OFF, wait ~{ONCAR_COUNTDOWN_SECS} s until READY, then turn ON to retry before falling back to OEM mfg."
                )
            } else {
                format!(
                    "  turn ignition OFF for ~{ONCAR_COUNTDOWN_SECS} s, then ON to retry Recovery Bootloader knock."
                )
            }));
        }
    } else if auto_ign {
        let mut last_high = br.modem_lines().map(|l| l.ignition()).unwrap_or(false);
        let mut need_cold_wait = last_high;
        let mut low_since: Option<Instant> = if last_high {
            None
        } else {
            Some(Instant::now() - Duration::from_secs(60))
        };
        let mut ready_logged = !need_cold_wait;
        let mut last_shown_rem: Option<u8> = None;
        sink(Event::Ign(last_high));
        sink(Event::IgnPrompt(if last_high {
            ops::IgnPrompt::TurnOff
        } else {
            ops::IgnPrompt::TurnOn
        }));
        sink(Event::Log(if last_high {
            "RBL knock (cable): ignition is ALREADY ON — turn OFF, wait ~10 s (until DME relay clicks off / MK60 powers down), then turn ON...".into()
        } else {
            "RBL knock (cable): turn ignition ON to enter Recovery Bootloader...".into()
        }));
        let mut last_log = Instant::now() - Duration::from_secs(10);
        loop {
            if ops::cancel_requested() {
                sink(Event::IgnPrompt(ops::IgnPrompt::Clear));
                br.kline_close().ok();
                return Ok(None);
            }
            let lines = br.modem_lines().unwrap_or_default();
            let high = lines.ignition();
            if high != last_high {
                sink(Event::Ign(high));
            }
            if !high {
                let just_dropped = last_high;
                let t0 = *low_since.get_or_insert_with(Instant::now);
                last_high = false;
                if need_cold_wait {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let adj_ms = elapsed_ms.saturating_sub(ONCAR_SILENT_DELAY_SECS * 1000);
                    let shown_elapsed_s = adj_ms / 1000;
                    let rem = ONCAR_COUNTDOWN_SECS.saturating_sub(shown_elapsed_s) as u8;
                    if just_dropped {
                        ready_logged = false;
                        last_shown_rem = Some(ONCAR_COUNTDOWN_SECS as u8);
                        sink(Event::IgnPrompt(ops::IgnPrompt::Countdown {
                            remaining_secs: ONCAR_COUNTDOWN_SECS as u8,
                            total_secs: ONCAR_COUNTDOWN_SECS as u8,
                        }));
                        sink(Event::Log(format!(
                            "  ign lines: CTS={} DSR={} CD={} RI={} (ignition OFF — wait ~{ONCAR_COUNTDOWN_SECS} s for DME relay / MK60 power-down...)",
                            lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                        )));
                        last_log = Instant::now();
                    } else if rem > 0 {
                        if last_shown_rem != Some(rem) {
                            last_shown_rem = Some(rem);
                            sink(Event::IgnPrompt(ops::IgnPrompt::Countdown {
                                remaining_secs: rem,
                                total_secs: ONCAR_COUNTDOWN_SECS as u8,
                            }));
                            if shown_elapsed_s > 0 && shown_elapsed_s % 2 == 0 {
                                sink(Event::Log(format!(
                                    "  ign lines: CTS={} DSR={} CD={} RI={} (ignition OFF {shown_elapsed_s} s / {ONCAR_COUNTDOWN_SECS} s — wait for DME relay click...)",
                                    lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                                )));
                                last_log = Instant::now();
                            }
                        }
                    } else if !ready_logged {
                        ready_logged = true;
                        last_shown_rem = Some(0);
                        sink(Event::IgnPrompt(ops::IgnPrompt::TurnOn));
                        sink(Event::Log(format!(
                            "  ign lines: CTS={} DSR={} CD={} RI={} (ignition OFF {ONCAR_COUNTDOWN_SECS} s — READY, turn ignition ON now!)",
                            lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                        )));
                        last_log = Instant::now();
                    } else if last_log.elapsed() >= Duration::from_secs(4) {
                        sink(Event::Log(format!(
                            "  ign lines: CTS={} DSR={} CD={} RI={} (ignition OFF — READY, turn ignition ON now!)",
                            lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                        )));
                        last_log = Instant::now();
                    }
                } else if last_log.elapsed() >= Duration::from_secs(2) {
                    sink(Event::Log(format!(
                        "  ign lines: CTS={} DSR={} CD={} RI={} (waiting for ignition ON)",
                        lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                    )));
                    last_log = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if last_log.elapsed() >= Duration::from_secs(2) && last_high {
                sink(Event::Log(format!(
                    "  ign lines: CTS={} DSR={} CD={} RI={} (ignition ON — turn OFF for ~{ONCAR_COUNTDOWN_SECS} s, then ON)",
                    lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                )));
                last_log = Instant::now();
            }
            let off_dur = low_since.map(|t| t.elapsed());
            let rising = !last_high
                && off_dur.map(|d| d >= MIN_OFF_DEBOUNCE).unwrap_or(false);
            last_high = true;
            low_since = None;
            last_shown_rem = None;
            if !rising {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            sink(Event::IgnPrompt(ops::IgnPrompt::Clear));
            sink(Event::Log("  ignition edge sensed — streaming 9600 8N1 RBL knock...".into()));
            std::thread::sleep(Duration::from_millis(10));
            br.drain_ready();
            rx.clear();
            if let Some(nonce) = poll_knock_challenge(br, 500, 9600, &mut rx)? {
                return Ok(Some(nonce));
            }
            let rx_hex = ops::hexs(&rx[..rx.len().min(24)]);
            if need_cold_wait && off_dur.map(|d| d < Duration::from_secs(ONCAR_TOTAL_COLD_OFF_SECS)).unwrap_or(false) {
                sink(Event::Log(format!(
                    "  no BLOK reply on that cycle (ignition was only OFF {:.1} s — MK60 self-hold / DME relay likely stayed up; leave OFF until READY next time; last rx: [{rx_hex}]).",
                    off_dur.unwrap_or_default().as_secs_f32()
                )));
            } else {
                sink(Event::Log(format!(
                    "  no BLOK reply on that cycle (last rx: [{rx_hex}])."
                )));
            }
            if probe_only && need_cold_wait {
                br.kline_close().ok();
                return Ok(None);
            }
            let was_quick = !need_cold_wait;
            need_cold_wait = true;
            ready_logged = false;
            sink(Event::IgnPrompt(ops::IgnPrompt::TurnOff));
            sink(Event::Log(if was_quick && probe_only {
                format!(
                    "  ignition may have only been OFF briefly (MK60 still powered) — turn ignition OFF, wait ~{ONCAR_COUNTDOWN_SECS} s until READY, then turn ON to retry before falling back to OEM mfg."
                )
            } else {
                format!(
                    "  turn ignition OFF for ~{ONCAR_COUNTDOWN_SECS} s, then ON to retry Recovery Bootloader knock."
                )
            }));
        }
    } else {
        sink(Event::Log(if probe_only {
            "RBL knock (cable): probing 9600 8N1 Recovery Bootloader (cycle ignition ON if installed)...".into()
        } else {
            "RBL knock (cable): streaming 9600 8N1 knock — cycle ignition OFF then ON...".into()
        }));
        let win_ms = if probe_only { 1500 } else { 60_000 };
        if let Some(nonce) = poll_knock_challenge(br, win_ms, 9600, &mut rx)? {
            return Ok(Some(nonce));
        }
        br.kline_close().ok();
        Ok(None)
    }
}

/// Ignition-aware 9600-baud Layer 2 Recovery Bootloader knock supporting all 3 physical setups.
#[allow(clippy::too_many_arguments)]
pub fn connect_knock_auto<'a>(
    br: &'a mut Bridge,
    auto_ign: bool,
    off_ms: u64,
    threshold_mv: u16,
    probe_only: bool,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<Option<SblSession<'a>>> {
    if let Some(nonce) = probe_knock_nonce_auto(br, auto_ign, off_ms, threshold_mv, probe_only, sink)? {
        Ok(Some(complete_knock_handshake(br, nonce, 9600, kline_only, sink)?))
    } else {
        Ok(None)
    }
}

/// Tiny supervisor RAM jump stub staged via OEM mfg (`r5 = MBOX`, `arg0 = sbl_base`).
/// Verifies `*(u32*)(sbl_base + 4) == 0x52424C33 ("RBL3")` before jumping directly to `sbl_base`
/// (where `SYNCR.RFD0 == 0` -> `rbl_warm_28` initializes 28 MHz GPT/SCI1/QSPI/ASIC and waits for
/// our 9600-baud two-way knock). If `"RBL3"` is absent, preserves `r0/r2/r8..r15` and returns cleanly.
pub const RBL_JUMP_STUB_ASM: &str = r#"
subi   r0, 4
st.w   r15, (r0, 0)
movi   r7, 3
rj_elev:
mfcr   r1, ss4
mfcr   r1, psr
btsti  r1, 0x1f
bt     rj_sup
subi   r7, 1
cmpnei r7, 0
bt     rj_elev
br     rj_fail

rj_sup:
ld.w   r3, (r5, 0)
ld.w   r4, (r3, 4)
movi   r6, 0x52
lsli   r6, 8
movi   r7, 0x42
or     r6, r7
lsli   r6, 8
movi   r7, 0x4C
or     r6, r7
lsli   r6, 8
movi   r7, 0x33
or     r6, r7
cmpne  r4, r6
bt     rj_drop
bclri  r1, 4
bclri  r1, 6
mtcr   r1, psr
jmp    r3

rj_drop:
bclri  r1, 0x1f
mtcr   r1, psr
rj_fail:
ld.w   r15, (r0, 0)
addi   r0, 4
jmp    r15
"#;

/// Check whether an ALREADY-OPEN OEM mfg session has `"RBL3"` at `sbl_base + 4`.
fn has_rbl3_on_live_mfg(br: &mut Bridge, flash_size: u32) -> bool {
    if flash_size != 262_144 && flash_size != 524_288 {
        return false;
    }
    let sbl_base = flash_size - 0x0001_0000;
    let hdr = ops::mfg_read_reply_probe(br, sbl_base + 4, 4);
    matches!(
        hdr,
        Some((0x72, ref b)) if b.len() >= 4 && b[..4] == RBL_HEADER_MAGIC.to_be_bytes()
    )
}

/// Launch an already-confirmed `"RBL3"` Recovery Bootloader on an ALREADY-OPEN OEM mfg session
/// via the tiny `RBL_JUMP_STUB_ASM` RAM stub and connect over the 9600-baud two-way knock.
pub fn jump_to_rbl_on_live_mfg<'a>(
    br: &'a mut Bridge,
    flash_size: u32,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    let sbl_base = flash_size - 0x0001_0000;
    sink(Event::Log(format!(
        "RBL RAM-jump: detected RBL3 at 0x{sbl_base:08X} — staging tiny RAM jump stub via OEM mfg..."
    )));
    let jump_stub = masm::assemble(RBL_JUMP_STUB_ASM)
        .map_err(|e| anyhow!("RBL_JUMP_STUB_ASM error: {e}"))?;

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
    let desc = ops::mailbox_discover(br, layout, sink)
        .ok_or_else(|| anyhow!("RBL RAM-jump: mailbox discovery failed"))?;
    let staged = ops::stage_routine_auto(br, layout, desc, &jump_stub, true, false, sink)?
        .ok_or_else(|| anyhow!("RBL RAM-jump: failed to stage jump stub ({} B)", jump_stub.len()))?;

    let got = ops::write_word_verified(br, layout.mbox_addr, sbl_base);
    ensure!(
        got == sbl_base,
        "RBL RAM-jump arg0 verify failed (wrote 0x{sbl_base:08X}, read 0x{got:08X})"
    );

    sink(Event::Log(format!(
        "RBL RAM-jump: jumping to Layer 2 @ 0x{sbl_base:08X} ({} B stub)...",
        jump_stub.len()
    )));
    br.drain_ready();
    br.kline_tx(&staged.o_exec)?;
    std::thread::sleep(Duration::from_millis(45));

    connect_knock(br, false, 0, 2500, kline_only, sink)
}

/// Clear transition log when no Block 0 boot hook answered and we need to enter OEM mfg mode.
fn log_no_hook_entering_mfg(br: &Bridge, auto_ign: bool, purpose: &str, sink: Sink) {
    if auto_ign || br.kind().is_cable() {
        sink(Event::Log(format!(
            "No boot hook response — cycle ignition OFF then ON to enter OEM manufacturing mode ({purpose})..."
        )));
    } else {
        sink(Event::Log(format!(
            "No boot hook response — entering OEM manufacturing mode ({purpose})..."
        )));
    }
}

/// Unified Layer 2 entry path shared by `Boot to Bootloader`, `Flash Binary`, and `Delete Bootloader`:
/// 1. Assumes the Block 0 boot hook is installed (or Layer 2 is already waiting) and tries the
///    9600-baud two-way K-line knock first.
/// 2. If no reply arrives, prompts/cycles into OEM manufacturing mode and launches Layer 2 via the
///    tiny `RBL_JUMP_STUB_ASM` RAM stub (working seamlessly on unhooked modules too!).
#[allow(clippy::too_many_arguments)]
pub fn connect_rbl_or_ram_jump<'a>(
    br: &'a mut Bridge,
    auto_ign: bool,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<Option<SblSession<'a>>> {
    if let Some(nonce) = probe_knock_nonce_auto(br, auto_ign, off_ms, threshold_mv, true, sink)? {
        return Ok(Some(complete_knock_handshake(br, nonce, 9600, kline_only, sink)?));
    }
    if ops::cancel_requested() {
        return Ok(None);
    }

    log_no_hook_entering_mfg(br, auto_ign, "jump to Recovery Bootloader via RAM stub", sink);
    br.can_close().ok();
    if ops::mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign, sink)?
        .is_none()
    {
        if !auto_ign && !br.kind().is_cable() {
            br.relay_set(false).ok();
            sink(Event::Ign(false));
        }
        if ops::cancel_requested() {
            return Ok(None);
        }
        anyhow::bail!("Could not enter OEM manufacturing mode to launch Recovery Bootloader.");
    }
    std::thread::sleep(Duration::from_millis(200));
    let flash_size = ops::detect_flash_top(br, "rbl-boot auto-size", sink);
    if has_rbl3_on_live_mfg(br, flash_size) {
        return Ok(Some(jump_to_rbl_on_live_mfg(br, flash_size, kline_only, sink)?));
    }

    br.kline_close().ok();
    if !auto_ign && !br.kind().is_cable() {
        br.relay_set(false).ok();
        sink(Event::Ign(false));
    }
    anyhow::bail!(
        "No Recovery Bootloader (RBL3) found in the second-to-last block (0x{:08X}). Run \"Install/Update Bootloader\" first.",
        flash_size.saturating_sub(0x0001_0000)
    );
}

/// Shared OEM mfg knock loop immediately after `REBOOT(mode=0)` (0 ms jump straight to `orig_vec0`):
/// configures `baud`/`fmt` (`4800 8N1`), drops macOS FTDI latency to `1 ms` on K+DCAN cables, waits
/// the remaining ~20 ms boot settle, then streams `mfg_knock_window` across a `220 ms` window with
/// full `cable_resolve_ack` quiet-settle handling (so a `0x64` ACK gets the full 300 ms listen for
/// `'j'`/`'i'`). Returns `(Some(accepted_rx), last_rx)` on entry or `(None, last_rx)` on miss.
fn knock_mfg_after_reboot(
    br: &mut Bridge,
    baud: u32,
    fmt: u8,
    sel: u8,
    sink: Sink,
) -> Result<(Option<Vec<u8>>, Vec<u8>)> {
    let t0 = Instant::now();
    br.can_close().ok();
    br.kline_open_fmt(baud, fmt)?;
    ops::mfg_tune_cable_latency(br, sink);
    let settle_rem = 20u64.saturating_sub(t0.elapsed().as_millis() as u64);
    if settle_rem > 0 {
        std::thread::sleep(Duration::from_millis(settle_rem));
    }
    br.drain_ready();

    const GAP: Duration = Duration::from_millis(18);
    let deadline = Instant::now() + Duration::from_millis(220);
    let mut best_rx: Vec<u8> = Vec::new();
    while Instant::now() < deadline {
        if ops::cancel_requested() {
            return Ok((None, best_rx));
        }
        let seq = ops::mfg_knock_window(br, sel, GAP);
        if seq.len() > best_rx.len() {
            best_rx = seq.clone();
        }
        if seq.iter().any(|&b| b == 0x6A || b == 0x69) {
            return Ok((Some(seq), best_rx));
        }
        if seq.contains(&0x64) {
            if let Some(win) = ops::cable_resolve_ack(br, &seq, sink) {
                return Ok((Some(win), best_rx));
            }
            let _ = br.kline_reset();
        }
    }
    Ok((None, best_rx))
}

/// Jump directly from an already-open Layer 2 `SblSession` into the OEM manufacturing diagnostic
/// protocol with zero ignition cycle: sends `REBOOT(mode=0)` (jumping straight to stock `orig_vec0`
/// with pristine 14 MHz `SYNCR`), opens K-line at 4800 8N1, streams the OEM `@ 01 02 <sel>` knock,
/// negotiates & verifies the negotiated K-line baud, and leaves K-line OPEN + KL15 ON so subsequent
/// `MFG EXEC` operations (with Keep Session Alive) immediately reuse the live mfg session.
pub fn boot_to_mfg_on_session(mut sess: SblSession<'_>) -> Result<u32> {
    let candidates = ops::mfg_baud_candidates(b'0', 4800, sess.br.kind().is_cable());
    let (try_sel, post_baud) = candidates.first().copied().unwrap_or((b'0', 4800));
    sess.log(format!(
        "Boot to Mfg Diag: sending REBOOT(mode=0) -> immediate OEM mfg knock (targeting {post_baud} baud, sel='{}')...",
        try_sel as char
    ));
    sess.reboot(0)?;
    sess.disarm();
    let br: &mut Bridge = &mut *sess.br;
    let sink: Sink = &mut *sess.sink;

    let (accepted, last_rx) = knock_mfg_after_reboot(br, 4800, 1, try_sel, sink)?;
    if accepted.is_none() {
        br.kline_close().ok();
        anyhow::bail!(
            "OEM mfg knock after REBOOT(mode=0) was not accepted (last rx: [{}]; module resumed normal app with ignition still ON).",
            ops::hexs(&last_rx[..last_rx.len().min(24)])
        );
    }
    if !ops::mfg_switch_and_verify_baud(br, try_sel, 4800, post_baud, 1, sink) {
        br.kline_close().ok();
        anyhow::bail!("OEM mfg accepted, but K-line verification at {post_baud} baud failed.");
    }
    sink(Event::Log(format!(
        "Boot to Mfg Diag: OEM manufacturing diag session LIVE at {post_baud} baud (keepalive active). MFG EXEC now runs directly on this session with zero ignition cycles."
    )));
    Ok(post_baud)
}

/// Deterministic OEM mfg entry on modules that have Layer 2 Recovery Bootloader installed:
/// knocks into Layer 2 -> sends `REBOOT(mode=0)` (0 ms jump straight to `orig_vec0` with pristine
/// 14 MHz `SYNCR`, bypassing the 180 ms cold-boot knock window!) -> switches to `4800 8N1` -> waits
/// `~20 ms` -> streams the OEM `@ 01 02 <sel>` knock. Returns `Ok(Some(rx))` if OEM mfg accepted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_enter_mfg_via_rbl(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    sink: Sink,
) -> Result<Option<Vec<u8>>> {
    sink(Event::Log(
        "mfg entry: checking for installed Recovery Bootloader (REBOOT(0) -> OEM mfg handoff)...".into(),
    ));
    let Some(mut sess) = connect_knock_auto(br, auto_ign, off_ms, threshold_mv, true, true, sink)? else {
        return Ok(None);
    };
    sess.log("  RBL detected — sending REBOOT(mode=0) to jump directly to orig_vec0 for OEM mfg entry...".into());
    sess.reboot(0)?;
    sess.disarm();
    drop(sess);

    let (accepted, last_rx) = knock_mfg_after_reboot(br, baud, fmt, sel, sink)?;
    if let Some(rx) = accepted {
        sink(Event::Log("  mfg entry via RBL REBOOT(mode=0): ACCEPTED!".into()));
        Ok(Some(rx))
    } else {
        sink(Event::Log(format!(
            "  mfg entry via RBL REBOOT(mode=0): no OEM accept (last rx: [{}]).",
            ops::hexs(&last_rx[..last_rx.len().min(24)])
        )));
        br.kline_close().ok();
        if !auto_ign && !br.kind().is_cable() {
            br.relay_set(false).ok();
            sink(Event::Ign(false));
        }
        Ok(None)
    }
}

/// Dump flash directly from an already-open Layer 1 or Layer 2 `SblSession` via `READ_MEM(256 B)`
/// (over 500 kbps CAN or stepped-up K-line). Uses `CHECK_FF(blk)` to fast-skip factory-erased 32 KB
/// blocks losslessly, emits live `Event::Progress { done, total }`, and hardware-verifies every
/// read 32 KB block against `CRC_BLOCK(blk)`!
pub fn dump_flash_on_session(
    sess: &mut SblSession,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let top = sess.flash_size;
    let is_cancelled = || cancel.load(Ordering::Relaxed) || ops::cancel_requested();

    let t0 = Instant::now();
    let stats_before = sess.stats;
    let mut out: Vec<u8> = Vec::with_capacity(top as usize);
    (sess.sink)(Event::Progress { done: 0, total: top });
    sess.log(format!(
        "RBL dump ({:?}): reading 0x00000000..0x{top:08X} ({top} bytes, 256 B chunks + per-block CRC32 verify)...",
        sess.transport
    ));

    let num_blks = ((top + 32767) / 32768) as u8;
    for blk in 0..num_blks {
        if is_cancelled() {
            sess.log(format!("RBL dump: cancelled at {} / {top} bytes.", out.len()));
            return Ok(out);
        }
        let blk_start = (blk as u32) << 15;
        let blk_len = (top - blk_start).min(32768);

        // Lossless fast-skip for 100% factory-erased 32 KB blocks (all main == 0xFF and all parity == 0x0001)
        if blk_len == 32768 && sess.check_ff(blk)? == 0xFFFF_FFFF {
            out.resize(out.len() + 32768, 0xFF);
            let done = out.len() as u32;
            (sess.sink)(Event::Progress { done, total: top });
            sess.log(format!(
                "  Block {blk}: 100% erased (CHECK_FF=0xFFFFFFFF) — skipped 32 KB ({done}/{top} B)."
            ));
            continue;
        }

        let start_idx = out.len();
        let mut off = 0u32;
        while off < blk_len {
            if is_cancelled() {
                sess.log(format!("RBL dump: cancelled at {} / {top} bytes.", out.len()));
                return Ok(out);
            }
            let take = (blk_len - off).min(256) as u16;
            let chunk = sess.read_mem(blk_start + off, take)?;
            out.extend_from_slice(&chunk);
            off += take as u32;
            (sess.sink)(Event::Progress { done: out.len() as u32, total: top });
        }

        if blk_len == 32768 {
            let host_crc = ieee_crc32(&out[start_idx..start_idx + 32768]);
            let (mcu_crc, perr) = sess.crc_block(blk)?;
            ensure!(
                host_crc == mcu_crc,
                "RBL dump integrity error on Block {blk}: host CRC=0x{host_crc:08X} != MCU CRC=0x{mcu_crc:08X}"
            );
            let secs = t0.elapsed().as_secs_f32().max(0.001);
            let kb_s = (out.len() as f32 / 1024.0) / secs;
            sess.log(format!(
                "  Block {blk}: verified CRC=0x{mcu_crc:08X} (perr={perr}) | {}/{top} B ({kb_s:.1} KB/s)",
                out.len()
            ));
        }
    }

    let secs = t0.elapsed().as_secs_f32().max(0.001);
    let delta = sess.stats.delta_since(stats_before);
    sess.log(format!(
        "RBL dump COMPLETE: {} bytes in {:.2}s ({:.1} KB/s, {}, sha256={}).",
        out.len(),
        secs,
        (out.len() as f32 / 1024.0) / secs,
        delta.summary(),
        sha256_hex(&out)
    ));
    Ok(out)
}

/// Unified Layer 2-first `Dump Binary` workflow shared by GUI and CLI:
/// 1. Probes for a hooked Layer 2 Recovery Bootloader first (fast 9600-baud knock, 1 ignition cycle).
/// 2. If no boot hook answers, enters OEM manufacturing mode ONCE:
///    - If an unhooked Layer 2 Recovery Bootloader (`RBL3`) is installed in the second-to-last block,
///      jumps directly into it via the tiny RAM stub (zero extra ignition cycle!) and dumps over
///      Layer 2 (500 kbps CAN or stepped-up K-line, with erased-block skip & per-block CRC32 verify).
///    - Otherwise (stock module), dumps directly on that already-live OEM manufacturing session
///      (`ops::mfg_can_dump_on_live_session` if `use_can && Gauge.S`, else `ops::mfg_dump`).
#[allow(clippy::too_many_arguments)]
pub fn dump_binary_op(
    br: &mut Bridge,
    use_can: bool,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    auto_ign: bool,
    cancel: &AtomicBool,
    sink: Sink,
) -> Result<Vec<u8>> {
    let kline_only = !use_can || br.kind().is_cable();
    if let Some(mut sess) = connect_knock_auto(br, auto_ign, off_ms, threshold_mv, true, kline_only, sink)? {
        let data = dump_flash_on_session(&mut sess, cancel)?;
        sess.close();
        return Ok(data);
    }
    if cancel.load(Ordering::Relaxed) || ops::cancel_requested() {
        return Ok(Vec::new());
    }

    log_no_hook_entering_mfg(
        br,
        auto_ign,
        "check for unhooked Recovery Bootloader or dump directly",
        sink,
    );
    br.can_close().ok();
    if ops::mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign, sink)?
        .is_none()
    {
        if !auto_ign && !br.kind().is_cable() {
            br.relay_set(false).ok();
            sink(Event::Ign(false));
        }
        if cancel.load(Ordering::Relaxed) || ops::cancel_requested() {
            return Ok(Vec::new());
        }
        sink(Event::Log("Dump Binary: could not enter OEM manufacturing mode; nothing dumped.".into()));
        return Ok(Vec::new());
    }
    std::thread::sleep(Duration::from_millis(200));
    sink(Event::Ign(true));
    let flash_size = ops::detect_flash_top(br, "dump auto-size", sink);

    if has_rbl3_on_live_mfg(br, flash_size) {
        let mut sess = jump_to_rbl_on_live_mfg(br, flash_size, kline_only, sink)?;
        let data = dump_flash_on_session(&mut sess, cancel)?;
        sess.close();
        return Ok(data);
    }

    sink(Event::Log(format!(
        "No Recovery Bootloader found — dumping 0x00000000..0x{flash_size:08X} ({} KB) directly on the live OEM manufacturing session...",
        flash_size / 1024
    )));
    if use_can && !br.kind().is_cable() {
        ops::mfg_can_dump_on_live_session(
            br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign,
            0, flash_size, 0, 24, true, cancel, sink,
        )
    } else {
        ops::mfg_dump(
            br, off_ms, threshold_mv, first_delay, attempts, 0, flash_size, auto_ign, true, cancel,
            sink,
        )
    }
}

/// Perform the 3-step 9600-baud K-line two-way knock into an active Layer 2 Recovery Bootloader.
/// When `cycle_relay` is true, cycles KL15 off (`off_ms`) then on before streaming `KNOCK_REQ`.
#[allow(clippy::too_many_arguments)]
pub fn connect_knock<'a>(
    br: &'a mut Bridge,
    cycle_relay: bool,
    off_ms: u64,
    timeout_ms: u64,
    kline_only: bool,
    sink: Sink<'a>,
) -> Result<SblSession<'a>> {
    connect_knock_at_baud(br, cycle_relay, off_ms, timeout_ms, kline_only, 9600, sink)
}

/// Write a shadow row backup (`shadow_bank{bank}.bin`) + log SHA-256 to `backup_dir`.
fn save_shadow_backup(backup_dir: &Path, bank: u8, shadow: &[u8; 512], sink: Sink) -> Result<String> {
    fs::create_dir_all(backup_dir)
        .with_context(|| format!("create backup dir {}", backup_dir.display()))?;
    let path = backup_dir.join(format!("shadow_bank{bank}.bin"));
    fs::write(&path, shadow).with_context(|| format!("write {}", path.display()))?;
    let sha = sha256_hex(shadow);
    sink(Event::Log(format!(
        "  shadow backup saved: {} (512 B, sha256={sha})",
        path.display()
    )));
    Ok(sha)
}

/// Pre-write snapshot of EVERY flash block's `(crc32, parity_err)` AND every CMFR bank's
/// 512-byte shadow row (256 B main + 256 B hardware parity).
#[derive(Debug, Clone)]
struct FlashSnapshot {
    blocks: Vec<(u32, u32)>,
    shadows: Vec<[u8; 512]>,
}

/// Expected post-write state of a single 32 KB flash block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockExpect {
    /// Block must NOT have been touched: `(crc32, parity_err)` must match the pre-write snapshot identically.
    Unchanged,
    /// Block was programmed (or must hold exact verified content): `(crc32, parity_err)` must match exactly.
    Exact { crc: u32, perr: u32 },
    /// Block was erased and must be 100% clean `0xFF / 0x0001` (`CHECK_FF == 0xFFFFFFFF`).
    ErasedFf,
}

/// Read all CMFR bank shadow rows (`0..(flash_size >> 18)` — 1 bank on 256 KB, 2 banks on 512 KB).
fn read_all_shadows(sess: &mut SblSession) -> Result<Vec<[u8; 512]>> {
    let num_banks = (sess.flash_size >> 18) as u8;
    let mut shadows = Vec::with_capacity(num_banks as usize);
    for bank in 0..num_banks {
        shadows.push(sess.read_shadow(bank)?);
    }
    Ok(shadows)
}

/// Snapshot `(crc32, parity_err)` across every 32 KB block `0..num_blocks` in flash.
fn snapshot_all_blocks(sess: &mut SblSession) -> Result<Vec<(u32, u32)>> {
    let num_blocks = (sess.flash_size >> 15) as u8;
    let mut blocks = Vec::with_capacity(num_blocks as usize);
    for blk in 0..num_blocks {
        blocks.push(sess.crc_block(blk)?);
    }
    Ok(blocks)
}

/// Capture a complete pre-write snapshot of every flash block and every CMFR shadow row.
fn snapshot_flash(sess: &mut SblSession) -> Result<FlashSnapshot> {
    let blocks = snapshot_all_blocks(sess)?;
    let shadows = read_all_shadows(sess)?;
    Ok(FlashSnapshot { blocks, shadows })
}

/// Verify the `RBL3` header magic and embedded `(sbl_base, flash_size)` address metadata at `sbl_base`.
fn verify_rbl_header_at_base(sess: &mut SblSession, sbl_base: u32, flash_size: u32) -> Result<()> {
    let hdr = sess.read_mem(sbl_base, 32)?;
    let magic = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let hdr_base = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let hdr_size = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    ensure!(
        magic == RBL_HEADER_MAGIC && hdr_base == sbl_base && hdr_size == flash_size,
        "RBL3 header verification FAILED @0x{sbl_base:08X}: magic=0x{magic:08X} (exp 0x{RBL_HEADER_MAGIC:08X}), base=0x{hdr_base:08X} (exp 0x{sbl_base:08X}), flash_size=0x{hdr_size:08X} (exp 0x{flash_size:08X})"
    );
    Ok(())
}

/// Verify EVERY flash block `0..N-1` (written blocks against exact target CRC/parity or `CHECK_FF`,
/// and every untouched block identically against `snap.blocks`) AND EVERY CMFR bank shadow row
/// (`0..num_banks-1`) bit-for-bit against `snap.shadows`.
fn verify_flash_integrity(
    sess: &mut SblSession,
    label: &str,
    snap: &FlashSnapshot,
    expected: &[BlockExpect],
    check_rbl_header: bool,
) -> Result<()> {
    let num_blocks = (sess.flash_size >> 15) as usize;
    let num_banks = (sess.flash_size >> 18) as usize;
    ensure!(
        snap.blocks.len() == num_blocks && expected.len() == num_blocks,
        "{label}: internal block-count mismatch (flash={num_blocks}, snap={}, exp={})",
        snap.blocks.len(),
        expected.len()
    );
    ensure!(
        snap.shadows.len() == num_banks,
        "{label}: internal shadow-bank count mismatch (flash={num_banks}, snap={})",
        snap.shadows.len()
    );

    if check_rbl_header {
        let sbl_base = sess.flash_size - 0x0001_0000;
        verify_rbl_header_at_base(sess, sbl_base, sess.flash_size)?;
    }

    let mut exact_cnt = 0usize;
    let mut erased_cnt = 0usize;
    let mut unchanged_cnt = 0usize;
    for blk in 0..num_blocks {
        match expected[blk] {
            BlockExpect::Unchanged => {
                let (exp_crc, exp_perr) = snap.blocks[blk];
                let (got_crc, got_perr) = sess.crc_block(blk as u8)?;
                ensure!(
                    got_crc == exp_crc && got_perr == exp_perr,
                    "{label} FAIL: untouched block {blk} CHANGED! got=(0x{got_crc:08X}, perr={got_perr}), pre=(0x{exp_crc:08X}, perr={exp_perr})"
                );
                unchanged_cnt += 1;
            }
            BlockExpect::Exact { crc: exp_crc, perr: exp_perr } => {
                let (got_crc, got_perr) = sess.crc_block(blk as u8)?;
                ensure!(
                    got_crc == exp_crc && got_perr == exp_perr,
                    "{label} FAIL: block {blk} CRC/parity mismatch! got=(0x{got_crc:08X}, perr={got_perr}), exp=(0x{exp_crc:08X}, perr={exp_perr})"
                );
                exact_cnt += 1;
            }
            BlockExpect::ErasedFf => {
                let ff = sess.check_ff(blk as u8)?;
                ensure!(
                    ff == 0xFFFF_FFFF,
                    "{label} FAIL: erased block {blk} CHECK_FF failed @+0x{ff:08X}"
                );
                erased_cnt += 1;
            }
        }
    }

    for bank in 0..num_banks {
        let got_sh = sess.read_shadow(bank as u8)?;
        ensure!(
            &got_sh[..] == &snap.shadows[bank][..],
            "{label} FAIL: shadow Bank {bank} mismatch (512 B cross-check)!"
        );
    }

    sess.log(format!(
        "  {label}: ALL {num_blocks} blocks verified ({exact_cnt} exact, {erased_cnt} erased-FF, {unchanged_cnt} untouched) + {num_banks} shadow row(s) 512/512 B identical{}.",
        if check_rbl_header { " + RBL3 header OK" } else { "" }
    ));
    Ok(())
}

/// Comprehensive 4-part Live Recovery Bootloader Self-Test executed directly against Layer 2:
/// 1. `PING x 2` (210 ms Safety ASIC kick delta >= 20, `fault_pc == 0`, `EPEE == 1`).
/// 2. Full-flash `CRC_BLOCK` / `CHECK_FF` verification across ALL `N` blocks (`0..N-1`) + `RBL3` header
///    address check (when `check_rbl_header == true`), proving written blocks match and untouched blocks
///    did not change by a single bit or parity bit.
/// 3. `READ_SHADOW(bank)` byte-for-byte verification across ALL CMFR banks (`0..num_banks-1`),
///    simultaneously arming `shadow_read_mask` for every bank.
/// 4. 512 B `LOAD_BUF` roundtrip IEEE CRC-32 check.
fn run_rbl_live_self_test(
    sess: &mut SblSession,
    label: &str,
    snap: &FlashSnapshot,
    expected: &[BlockExpect],
    check_rbl_header: bool,
) -> Result<()> {
    sess.log(format!("{label} [1/4]: PING x 2 (210 ms Safety ASIC liveness)..."));
    let p1 = sess.ping()?;
    std::thread::sleep(Duration::from_millis(210));
    let p2 = sess.ping()?;
    let dk = p2.asic_kicks.wrapping_sub(p1.asic_kicks);
    sess.log(format!(
        "  kicks {} -> {} (+{}, expect ~29-31), EPEE={}, transport={:?}, fault_pc=0x{:08X}",
        p1.asic_kicks, p2.asic_kicks, dk, p2.epee as u8, p2.transport, p2.fault_pc
    ));
    ensure!(dk >= 20, "{label} FAIL: Safety ASIC kicks did not advance (+{dk})");
    ensure!(p2.fault_pc == 0, "{label} FAIL: unexpected fault_pc=0x{:08X}", p2.fault_pc);
    ensure!(p2.epee, "{label} FAIL: EPEE write-enable pin reported 0!");

    let num_blocks = (sess.flash_size >> 15) as usize;
    let num_banks = (sess.flash_size >> 18) as usize;
    sess.log(format!(
        "{label} [2/4] & [3/4]: verifying ALL {num_blocks} flash blocks{} + ALL {num_banks} shadow row(s)...",
        if check_rbl_header { " & RBL3 header" } else { "" }
    ));
    verify_flash_integrity(sess, label, snap, expected, check_rbl_header)?;

    sess.log(format!("{label} [4/4]: 512 B LOAD_BUF roundtrip..."));
    let pat: Vec<u8> = (0..SBL_BUF_SIZE).map(|i| ((i * 37 + 0x5A) & 0xFF) as u8).collect();
    let got_crc = sess.load_buf(0, &pat)?;
    let exp_crc = ieee_crc32(&pat);
    ensure!(got_crc == exp_crc, "{label} FAIL: LOAD_BUF CRC mismatch!");
    sess.log(format!("  LOAD_BUF(512 B): crc32=0x{got_crc:08X} exact match."));
    sess.log(format!("{label}: ALL 4 CHECKS PASSED!"));
    Ok(())
}

/// Non-destructive (zero flash writes) 4-part live Recovery Bootloader Self-Test on an ALREADY-OPEN
/// Layer 2 `SblSession` (leaves `sess` open so a live GUI Bootloader Session stays alive).
/// Enables verbose retry logging (`retry 1+`) for the duration of the test and runs a full-block
/// (64 x 512 B = 32 KB) interleaved `LOAD_BUF` + multi-frame `READ_MEM` / `CRC_BLOCK` stress pass
/// to surface any CAN / K-line arbitration or recovery issues without ever writing flash.
pub fn sbl_self_test_on_session(sess: &mut SblSession) -> Result<()> {
    let prev_verbose = sess.verbose_retries;
    sess.verbose_retries = true;
    let res = sbl_self_test_on_session_inner(sess);
    sess.verbose_retries = prev_verbose;
    res
}

fn sbl_self_test_on_session_inner(sess: &mut SblSession) -> Result<()> {
    let flash_size = sess.flash_size;
    let num_blocks = (flash_size >> 15) as usize;
    let num_banks = (flash_size >> 18) as usize;
    let sbl_base = flash_size - 0x0001_0000;
    let stl_blk = (num_blocks - 2) as u8;
    const STRESS_PASSES: usize = 64; // 64 x 512 B = 32 KB (4,096 bulk CAN frames)

    let total_steps = (1 + num_blocks + num_banks * 2 + STRESS_PASSES) as u32;
    let mut done_steps = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: total_steps });

    let t0 = Instant::now();
    let stats_before = sess.stats;
    sess.log(format!(
        "Self-test ({:?}, {} KB flash): starting 4-part read-only stress diagnostics (verbose retries ON, zero flash writes)...",
        sess.transport,
        flash_size / 1024
    ));

    // [1/4] PING x 2 (210 ms Safety ASIC liveness)
    sess.log("Self-test [1/4]: PING x 2 (210 ms Safety ASIC liveness)...".into());
    let p1 = sess.ping()?;
    std::thread::sleep(Duration::from_millis(210));
    let p2 = sess.ping()?;
    let dk = p2.asic_kicks.wrapping_sub(p1.asic_kicks);
    sess.log(format!(
        "  kicks {} -> {} (+{}, expect ~29-31), EPEE={}, transport={:?}, CIR=0x{:04X}, fault_pc=0x{:08X}",
        p1.asic_kicks, p2.asic_kicks, dk, p2.epee as u8, p2.transport, p2.cir, p2.fault_pc
    ));
    ensure!(dk >= 20, "Self-test FAIL: Safety ASIC kicks did not advance (+{dk})");
    ensure!(p2.fault_pc == 0, "Self-test FAIL: unexpected fault_pc=0x{:08X}", p2.fault_pc);
    ensure!(p2.epee, "Self-test FAIL: EPEE write-enable pin reported 0!");
    done_steps += 1;
    (sess.sink)(Event::Progress { done: done_steps, total: total_steps });

    // [2/4] RBL3 header + ALL N flash blocks CRC_BLOCK
    sess.log(format!(
        "Self-test [2/4]: verifying RBL3 header + CRC_BLOCK across ALL {num_blocks} blocks..."
    ));
    verify_rbl_header_at_base(sess, sbl_base, flash_size)?;
    let rbl_st = check_rbl_status(sess)?;
    let meta_raw = sess.read_mem(RBL_META_ADDR, RBL_META_SIZE as u16)?;
    let hooked = SblMeta::parse(&meta_raw).is_ok();
    sess.log(format!(
        "  RBL3 @0x{sbl_base:08X} (block {stl_blk}): CRC=0x{:08X}, perr={}, {}, boot_hook={hooked}",
        rbl_st.live_crc,
        rbl_st.live_perr,
        if rbl_st.up_to_date { "up to date" } else { "outdated" }
    ));
    ensure!(
        rbl_st.present && rbl_st.live_perr == 0,
        "Self-test FAIL: RBL3 block {stl_blk} invalid (present={}, perr={})",
        rbl_st.present,
        rbl_st.live_perr
    );
    let mut erased_blks = 0usize;
    for blk in 0..num_blocks {
        let (crc, perr) = sess.crc_block(blk as u8)?;
        if perr == 16384 && sess.check_ff(blk as u8)? == 0xFFFF_FFFF {
            erased_blks += 1;
        }
        done_steps += 1;
        (sess.sink)(Event::Progress { done: done_steps, total: total_steps });
        if blk == 0 || blk == stl_blk as usize {
            sess.log(format!("  Block {blk:2}: CRC=0x{crc:08X}, perr={perr}"));
        }
    }
    sess.log(format!(
        "  ALL {num_blocks} blocks read cleanly ({erased_blks} erased 0xFF, {} programmed).",
        num_blocks - erased_blks
    ));

    // [3/4] ALL CMFR shadow rows READ_SHADOW (2x consistency cross-check)
    sess.log(format!(
        "Self-test [3/4]: reading ALL {num_banks} CMFR shadow row(s) x 2 (512 B consistency check)..."
    ));
    for bank in 0..num_banks {
        let sh_a = sess.read_shadow(bank as u8)?;
        done_steps += 1;
        (sess.sink)(Event::Progress { done: done_steps, total: total_steps });
        let sh_b = sess.read_shadow(bank as u8)?;
        done_steps += 1;
        (sess.sink)(Event::Progress { done: done_steps, total: total_steps });
        ensure!(
            sh_a == sh_b,
            "Self-test FAIL: shadow Bank {bank} inconsistent across back-to-back READ_SHADOW!"
        );
        sess.log(format!(
            "  Shadow Bank {bank}: 512/512 B identical (sha256={}).",
            sha256_hex(&sh_a)
        ));
    }

    // [4/4] Full-block-scale 32 KB (64 x 512 B) LOAD_BUF + interleaved multi-frame READ_MEM / CRC_BLOCK stress
    sess.log(format!(
        "Self-test [4/4]: running {STRESS_PASSES} x 512 B ({} KB) LOAD_BUF + interleaved READ_MEM/CRC_BLOCK stress ({:?})...",
        (STRESS_PASSES * SBL_BUF_SIZE) / 1024,
        sess.transport
    ));
    let t_lb = Instant::now();
    let lb_stats_start = sess.stats;
    let mut min_ms = u128::MAX;
    let mut max_ms = 0u128;
    let mut sum_ms = 0u128;
    let mut interleaved_cmds = 0u32;

    for pass in 0..STRESS_PASSES {
        let seed = ((pass as u32).wrapping_mul(17) & 0xFF) as u8;
        let (name, pat): (&str, Vec<u8>) = match pass & 7 {
            0 => ("prng-1", (0..SBL_BUF_SIZE).map(|i| (((i * 37 + 0x5A) ^ seed as usize) & 0xFF) as u8).collect()),
            1 => ("all-0x00", vec![0x00u8; SBL_BUF_SIZE]),
            2 => ("all-0xFF", vec![0xFFu8; SBL_BUF_SIZE]),
            3 => ("0x55", vec![0x55u8; SBL_BUF_SIZE]),
            4 => ("0xAA", vec![0xAAu8; SBL_BUF_SIZE]),
            5 => ("ramp", (0..SBL_BUF_SIZE).map(|i| ((i + pass) & 0xFF) as u8).collect()),
            6 => ("inv-ramp", (0..SBL_BUF_SIZE).map(|i| (0xFF - ((i + pass) & 0xFF)) as u8).collect()),
            _ => ("prng-2", (0..SBL_BUF_SIZE).map(|i| (((i * 73 + 0xA5) ^ seed as usize) & 0xFF) as u8).collect()),
        };

        let tp = Instant::now();
        let exp_crc = ieee_crc32(&pat);
        let pass_res: Result<()> = (|| {
            let got_crc = sess.load_buf(0, &pat)?;
            ensure!(
                got_crc == exp_crc,
                "LOAD_BUF pass {}/{STRESS_PASSES} ({name}) CRC mismatch (got 0x{got_crc:08X}, exp 0x{exp_crc:08X})",
                pass + 1
            );
            let dt = tp.elapsed().as_millis();
            min_ms = min_ms.min(dt);
            max_ms = max_ms.max(dt);
            sum_ms += dt;

            // Interleave multi-frame 0x6C0 commands (2-frame READ_MEM & CRC_BLOCK) to mirror real flash traffic
            if (pass & 3) == 3 {
                let off = ((pass as u32) * 256) & 0x7FFF;
                let _ = sess.read_mem(off, 256)?;
                interleaved_cmds += 1;
            }
            if (pass & 7) == 7 {
                let blk = ((pass / 8) % num_blocks) as u8;
                let _ = sess.crc_block(blk)?;
                interleaved_cmds += 1;
                let d = sess.stats.delta_since(lb_stats_start);
                sess.log(format!(
                    "  Stress [{:2}/{STRESS_PASSES}] ({} KB): LOAD_BUF avg={} ms (min={}, max={}), {} cmds, {}",
                    pass + 1,
                    ((pass + 1) * SBL_BUF_SIZE) / 1024,
                    sum_ms / ((pass + 1) as u128),
                    min_ms,
                    max_ms,
                    interleaved_cmds,
                    d.summary()
                ));
            }
            Ok(())
        })();

        if let Err(e) = pass_res {
            let d = sess.stats.delta_since(stats_before);
            sess.log(format!(
                "  Stress [{}/{STRESS_PASSES}] ({name}): FAILED after {} ms ({e}) | {}",
                pass + 1,
                tp.elapsed().as_millis(),
                d.summary()
            ));
            // Wait 300 ms (past MCU lb_can_w ~227 ms timeout) then run targeted wedge diagnostics:
            //   1) 250 ms passive CAN listen (separates Gauge.S TWAI/USB stall vs MK60 app reboot vs MK60 wedge)
            //   2) Gauge.S CMD_PING (checks ESP32 liveness & reset reason)
            //   3) MK60 single PING -> Gauge.S CMD_CAN_RESET -> retry MK60 single PING
            if sess.transport == crate::sbl::SblTransport::Can {
                // Temporarily open CAN filter to accept-all so the passive listen sees all bus IDs.
                let _ = sess.br.can_filter(0, 0);
                let mut id_counts: std::collections::BTreeMap<u16, u32> = std::collections::BTreeMap::new();
                let mut total_rx: u32 = 0;
                let mut state_evts: Vec<u8> = Vec::new();
                if let Some(st) = sess.br.take_can_state_event() {
                    state_evts.push(st);
                }
                let listen_end = Instant::now() + Duration::from_millis(250);
                while Instant::now() < listen_end {
                    if let Ok(Some(f)) = sess.br.poll() {
                        if f.cmd == crate::proto::EVT_CAN_RX && f.payload.len() >= 3 {
                            let id = u16::from_le_bytes([f.payload[0], f.payload[1]]);
                            *id_counts.entry(id).or_insert(0) += 1;
                            total_rx += 1;
                        }
                    }
                    if let Some(st) = sess.br.take_can_state_event() {
                        state_evts.push(st);
                    }
                }
                let _ = sess.br.can_filter(crate::sbl::CAN_ID_RESP, 0x07FF);
                let ids_str = if id_counts.is_empty() {
                    "none".to_string()
                } else {
                    id_counts
                        .iter()
                        .map(|(id, n)| format!("0x{id:03X}({n})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mk60_app_back = id_counts.contains_key(&0x153)
                    || id_counts.contains_key(&0x1F0)
                    || id_counts.contains_key(&0x1F3);
                sess.log(format!(
                    "  Post-failure CAN listen (250 ms): {total_rx} frames, IDs=[{ids_str}], can_state_evts={state_evts:?}, mk60_app_frames={mk60_app_back}"
                ));
                let dongle_alive = match sess.br.ping() {
                    Ok(Some(info)) => {
                        sess.log(format!(
                            "  Post-failure Gauge.S PING: ALIVE (fw=0x{:04X}, board={}, reset={})",
                            info.fw, info.board, crate::bridge::reset_reason_str(info.reset_reason)
                        ));
                        true
                    }
                    Ok(None) => {
                        sess.log("  Post-failure Gauge.S PING: NO REPLY (USB-CDC / ESP32 stalled!)".into());
                        false
                    }
                    Err(pe) => {
                        sess.log(format!("  Post-failure Gauge.S PING: ERROR ({pe})"));
                        false
                    }
                };
                if dongle_alive {
                    match sess.ping_once(Duration::from_millis(600)) {
                        Ok(p) => sess.log(format!(
                            "  Post-failure MK60 PING (pre-reset): ALIVE/RECOVERED (kicks={}, fault_pc=0x{:08X}, transport={:?})",
                            p.asic_kicks, p.fault_pc, p.transport
                        )),
                        Err(pe) => {
                            sess.log(format!("  Post-failure MK60 PING (pre-reset): NO REPLY ({pe}) — issuing Gauge.S CMD_CAN_RESET..."));
                            let _ = sess.br.can_reset();
                            std::thread::sleep(Duration::from_millis(50));
                            match sess.ping_once(Duration::from_millis(600)) {
                                Ok(p) => sess.log(format!(
                                    "  Post-failure MK60 PING (POST-CAN_RESET): RECOVERED! (kicks={}, fault_pc=0x{:08X}) -> ESP32 TWAI was wedged!",
                                    p.asic_kicks, p.fault_pc
                                )),
                                Err(pe2) => sess.log(format!(
                                    "  Post-failure MK60 PING (POST-CAN_RESET): STILL NO REPLY ({pe2}) -> MK60 side is wedged/gone!"
                                )),
                            }
                        }
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(300));
                match sess.ping_once(Duration::from_millis(600)) {
                    Ok(p) => sess.log(format!(
                        "  Post-failure wedge check PING (+300 ms): ALIVE/RECOVERED (kicks={}, fault_pc=0x{:08X}, transport={:?})",
                        p.asic_kicks, p.fault_pc, p.transport
                    )),
                    Err(pe) => sess.log(format!(
                        "  Post-failure wedge check PING (+300 ms): WEDGED/NO REPLY ({pe})"
                    )),
                }
            }
            return Err(e);
        }
        done_steps += 1;
        (sess.sink)(Event::Progress { done: done_steps, total: total_steps });
    }

    let lb_ms = t_lb.elapsed().as_millis().max(1);
    let lb_kbs = ((STRESS_PASSES * SBL_BUF_SIZE) as f64 / 1024.0) / (lb_ms as f64 / 1000.0);
    let total_delta = sess.stats.delta_since(stats_before);
    sess.log(format!(
        "Self-test PASS ({:?}): ALL 4 CHECKS PASSED in {:.2}s (32 KB LOAD_BUF avg={} ms [min={}, max={}] @ {:.1} KB/s + {interleaved_cmds} interleaved cmds, {}, zero flash writes)!",
        sess.transport,
        t0.elapsed().as_secs_f32(),
        sum_ms / (STRESS_PASSES as u128),
        min_ms,
        max_ms,
        lb_kbs,
        total_delta.summary()
    ));
    Ok(())
}

/// Standalone read-only Bootloader Self-Test: connects to the installed flash Recovery Bootloader
/// via 9600-baud knock (falling back to OEM mfg + tiny RAM jump stub if unhooked), runs all 4
/// non-destructive self-test checks (PING, full-flash CRC_BLOCK, shadow consistency, and 8x512 B
/// multi-pattern LOAD_BUF), then exits cleanly. Never erases or writes flash.
#[allow(clippy::too_many_arguments)]
pub fn sbl_self_test_auto_op(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    auto_ign: bool,
    kline_only: bool,
    sink: Sink,
) -> Result<()> {
    let Some(mut sess) = connect_rbl_or_ram_jump(
        br, auto_ign, off_ms, threshold_mv, 40, 4, kline_only, sink,
    )? else {
        return Ok(());
    };
    let res = sbl_self_test_on_session(&mut sess);
    sess.close();
    res
}

/// Program a 32 KB block sequentially via `LOAD_BUF` + `PROG_BUF` (512 B chunks), optionally
/// emitting `Event::Progress { done, total }` via `progress = Some((done_bytes_mut, total_bytes))`.
/// Never skips all-0xFF chunks: MK60 hardware flash parity requires `0x0000` parity for `0xFFFF`
/// halfwords (`popcount16(0xFFFF) & 1 == 0`, vs erased parity `0x0001`). Main array takes 0 pulses
/// on all-0xFF pages while parity is programmed cleanly to `0x0000`.
fn prog_block_seq_progress(
    sess: &mut SblSession,
    block_idx: u8,
    data: &[u8],
    unlock: u32,
    mut progress: Option<(&mut u32, u32)>,
) -> Result<(u32, u32)> {
    ensure!(data.len() == 32768 || (data.len() <= 32768 && (data.len() & 63) == 0));
    let blk_base = (block_idx as u32) << 15;
    let mut tot_pp = 0u32;
    let mut tot_pm = 0u32;
    let mut off = 0usize;
    let mut last_loaded: Option<(&[u8], u32)> = None;
    while off < data.len() {
        let take = (data.len() - off).min(SBL_BUF_SIZE);
        let slice = &data[off..off + take];
        // PROG_BUF never mutates the 512 B SRAM staging buffer (0x00400040) and always re-verifies
        // its IEEE CRC-32 on the MCU before enabling EHV, so consecutive identical chunks (e.g. the
        // 52 all-0xFF parity-fill chunks of a Layer 2 install) can skip redundant LOAD_BUF bursts.
        let crc = if let Some((prev_slice, prev_crc)) = last_loaded {
            if prev_slice == slice {
                prev_crc
            } else {
                let c = sess.load_buf(0, slice)?;
                last_loaded = Some((slice, c));
                c
            }
        } else {
            let c = sess.load_buf(0, slice)?;
            last_loaded = Some((slice, c));
            c
        };
        let (pp, pm) = sess.prog_buf(blk_base + off as u32, take as u16, crc, unlock)?;
        tot_pp += pp as u32;
        tot_pm += pm as u32;
        off += take;
        if let Some((done, total)) = progress.as_mut() {
            **done = done.saturating_add(take as u32).min(*total);
            (sess.sink)(Event::Progress { done: **done, total: *total });
        }
    }
    Ok((tot_pp, tot_pm))
}

/// Program `blocks` (all within the same 256 KB CMFR `bank_idx`, NONE of them bank-local Block 0!)
/// trying `PROG_MULTI` first across all changed blocks at each 64 B page offset, and automatically
/// falling back to single-block `PROG_BUF` if any parallel train fails. Never skips all-0xFF pages
/// so every halfword in every programmed block gets hardware-valid `0x0000` even parity.
fn prog_bank_parallel_with_fallback_progress(
    sess: &mut SblSession,
    bank_idx: u8,
    blocks: &[(u8, &[u8])],
    unlock: u32,
    use_parallel: bool,
    mut progress: Option<(&mut u32, u32)>,
) -> Result<(u32, u32, u32)> {
    if !use_parallel || blocks.len() < 2 {
        let mut pp = 0u32;
        let mut pm = 0u32;
        for &(blk, data) in blocks {
            let p_arg = progress.as_mut().map(|(d, t)| (&mut **d, *t));
            let (a, b) = prog_block_seq_progress(sess, blk, data, unlock, p_arg)?;
            pp += a;
            pm += b;
        }
        return Ok((pp, pm, 0));
    }

    let mut tot_pp = 0u32;
    let mut tot_pm = 0u32;
    let mut fallbacks = 0u32;
    let mut scratch = Vec::with_capacity(512);

    for page_off in (0..32768usize).step_by(64) {
        let mut mask: u8 = 0;
        scratch.clear();
        for &(blk, data) in blocks {
            let page = &data[page_off..page_off + 64];
            let bit = blk & 7;
            ensure!(bit != 0, "PROG_MULTI must never include bank-local Block 0 (blk {blk})");
            mask |= 1u8 << bit;
            scratch.extend_from_slice(page);
        }
        if mask == 0 {
            continue;
        }
        let step_bytes = scratch.len() as u32;
        if mask.count_ones() == 1 {
            let bit = mask.trailing_zeros() as u8;
            let blk = (bank_idx << 3) | bit;
            let crc = sess.load_buf(0, &scratch)?;
            let (pp, pm) = sess.prog_buf(((blk as u32) << 15) + page_off as u32, 64, crc, unlock)?;
            tot_pp += pp as u32;
            tot_pm += pm as u32;
        } else {
            let crc = sess.load_buf(0, &scratch)?;
            match sess.prog_multi(bank_idx, mask, page_off as u16, crc, unlock) {
                Ok((pp, pm)) => {
                    tot_pp += pp as u32;
                    tot_pm += pm as u32;
                }
                Err(e) => {
                    fallbacks += 1;
                    sess.log(format!(
                        "  PROG_MULTI(bank={bank_idx}, mask=0x{mask:02X}, off=0x{page_off:04X}) fallback ({e}); finishing per-block..."
                    ));
                    let mut pos = 0usize;
                    for bit in 0..8u8 {
                        if (mask & (1 << bit)) != 0 {
                            let blk = (bank_idx << 3) | bit;
                            let page = &scratch[pos..pos + 64];
                            let pcrc = sess.load_buf(0, page)?;
                            let (pp, pm) =
                                sess.prog_buf(((blk as u32) << 15) + page_off as u32, 64, pcrc, unlock)?;
                            tot_pp += pp as u32;
                            tot_pm += pm as u32;
                            pos += 64;
                        }
                    }
                }
            }
        }
        if let Some((done, total)) = progress.as_mut() {
            **done = done.saturating_add(step_bytes).min(*total);
            (sess.sink)(Event::Progress { done: **done, total: *total });
        }
    }
    Ok((tot_pp, tot_pm, fallbacks))
}

/// Installed Layer 2 Recovery Bootloader version / CRC status returned by `check_rbl_status`.
#[derive(Debug, Clone, Copy)]
pub struct RblStatus {
    pub present: bool,
    pub up_to_date: bool,
    pub live_crc: u32,
    pub live_perr: u32,
    pub latest_crc: u32,
    pub cfg: RblConfig,
}

/// Inspect the installed Layer 2 Recovery Bootloader in the second-to-last block (`sbl_base`),
/// checking both its `RBL3` header magic and full 32 KB `CRC_BLOCK` against the latest
/// `build_rbl_image(cfg)` embedded in this binary.
pub fn check_rbl_status(sess: &mut SblSession) -> Result<RblStatus> {
    let flash_size = sess.flash_size;
    let sbl_base = flash_size - 0x0001_0000;
    let stl_blk = ((flash_size >> 15) - 2) as u8;
    let hdr = sess.read_mem(sbl_base, 32)?;
    let magic = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let present = magic == RBL_HEADER_MAGIC;
    let cfg = if present {
        RblConfig {
            sbl_base: u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]),
            flash_size: u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]),
            sram_size: u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]),
            toucan_base: u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]),
            asic_can_cmd: u16::from_be_bytes([hdr[24], hdr[25]]),
            asic_can_rec: u16::from_be_bytes([hdr[26], hdr[27]]),
        }
    } else {
        // Fallback default if header missing
        let toucan_base = if flash_size > 262_144 { 0x00FF_FC80 } else { 0x007F_FC80 };
        RblConfig::from_detected(flash_size, sess.sram_size, toucan_base)
    };
    let latest_img = build_rbl_image(cfg)?;
    let mut full_latest = vec![0xFFu8; 32768];
    full_latest[..latest_img.len()].copy_from_slice(&latest_img);
    let latest_crc = ieee_crc32(&full_latest);
    let (live_crc, live_perr) = sess.crc_block(stl_blk)?;
    Ok(RblStatus {
        present,
        up_to_date: present && live_crc == latest_crc && live_perr == 0,
        live_crc,
        live_perr,
        latest_crc,
        cfg,
    })
}

/// Update an already-running Layer 2 Recovery Bootloader in-place via `0x0E CHAIN_SRAM` -> Layer 1
/// in SRAM -> erase & reprogram second-to-last block -> `REBOOT(mode=1)` -> reconnect to updated
/// Layer 2. Zero ignition cycle, zero OEM mfg knock, never touches Block 0, works even if app
/// Blocks 1..3 are erased!
pub fn sbl_update_in_place_baud(
    sess: &mut SblSession<'_>,
    cfg: RblConfig,
    kline_only: bool,
    post_exec_baud: Option<u32>,
) -> Result<()> {
    let stl_blk = ((cfg.flash_size >> 15) - 2) as u8;
    let latest_img = build_rbl_image(cfg)?;
    let mut full_latest = vec![0xFFu8; 32768];
    full_latest[..latest_img.len()].copy_from_slice(&latest_img);
    let exp_crc = ieee_crc32(&full_latest);

    sess.log(
        "RBL self-update: snapshotting all flash blocks & shadow rows before chaining Layer 2 -> Layer 1 in SRAM..."
            .into(),
    );
    let pre_snap = snapshot_flash(sess)?;
    sess.chain_to_layer1_with_baud(kline_only, post_exec_baud)?;
    let (em, ep, _) = sess.erase_block(stl_blk, 0, UNLOCK_SELF_TOKEN)?;
    let ff = sess.check_ff(stl_blk)?;
    sess.log(format!("  ERASE_BLOCK({stl_blk}): main={em}, par={ep}; CHECK_FF=0x{ff:08X}"));
    ensure!(ff == 0xFFFF_FFFF, "In-place update CHECK_FF({stl_blk}) failed @+0x{ff:08X}");

    let t0 = Instant::now();
    let mut done_b = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: 32768 });
    let (pp, pm) = prog_block_seq_progress(sess, stl_blk, &full_latest, UNLOCK_SELF_TOKEN, Some((&mut done_b, 32768)))?;
    let (got_crc, perr) = sess.crc_block(stl_blk)?;
    sess.log(format!(
        "  Programmed updated Layer 2 ({} B + full parity) in {:.2}s (par={pp}, main={pm}); CRC_BLOCK({stl_blk})=0x{got_crc:08X} (exp=0x{exp_crc:08X}, perr={perr}).",
        latest_img.len(),
        t0.elapsed().as_secs_f32()
    ));
    ensure!(got_crc == exp_crc && perr == 0, "Updated Layer 2 CRC/parity verification FAILED!");

    sess.log("  Issuing REBOOT(mode=1) -> reconnecting to updated Layer 2 for full self-test...".into());
    sess.reboot(1)?;
    std::thread::sleep(Duration::from_millis(40));
    let mut new_sess = connect_knock(sess.br, false, 0, 2500, kline_only, sess.sink)?;
    let num_blocks = (cfg.flash_size >> 15) as usize;
    let mut post_exp = vec![BlockExpect::Unchanged; num_blocks];
    post_exp[stl_blk as usize] = BlockExpect::Exact { crc: exp_crc, perr: 0 };
    run_rbl_live_self_test(&mut new_sess, "Post-update self-test", &pre_snap, &post_exp, true)?;
    new_sess.log(format!(
        "RBL self-update COMPLETE: updated Layer 2 live & verified (CRC=0x{exp_crc:08X}, all untouched blocks & shadow rows intact)."
    ));
    let new_transport = new_sess.transport;
    new_sess.disarm();
    drop(new_sess);
    sess.transport = new_transport;
    Ok(())
}

pub fn sbl_update_in_place(
    sess: &mut SblSession<'_>,
    cfg: RblConfig,
    kline_only: bool,
) -> Result<()> {
    sbl_update_in_place_baud(sess, cfg, kline_only, None)
}

/// Hook Block 0 on an ALREADY-OPEN flash-resident Layer 2 session (never uses Layer 1 SRAM SBL!).
/// Extensively validates the installed flash Recovery Bootloader (`RBL3` header, `CRC_BLOCK(stl_blk)`
/// exact match with `perr == 0`, `EPEE == 1`, `fault_pc == 0`, advancing ASIC kicks, `0x000002FC`
/// parity-test cell, Bank 0 shadow backup, and 512 B `LOAD_BUF` roundtrip) before touching Block 0.
pub fn hook_block0_on_session(sess: &mut SblSession, backup_dir: &Path) -> Result<()> {
    let flash_size = sess.flash_size;
    let sbl_base = flash_size - 0x0001_0000;
    let stl_blk = ((flash_size >> 15) - 2) as u8;

    // Step 1: Verify the flash-resident Recovery Bootloader itself is intact & exact before ever touching Block 0!
    let rbl_st = check_rbl_status(sess)?;
    ensure!(
        rbl_st.present,
        "Install Boot Hook REFUSED: no valid RBL3 Recovery Bootloader found in block {stl_blk} (0x{sbl_base:08X})!"
    );
    ensure!(
        rbl_st.live_perr == 0,
        "Install Boot Hook REFUSED: Recovery Bootloader block {stl_blk} has {} parity error(s) — run \"Install/Update Bootloader\" first!",
        rbl_st.live_perr
    );
    ensure!(
        rbl_st.up_to_date,
        "Install Boot Hook REFUSED: installed Recovery Bootloader (CRC=0x{:08X}) does not match expected verified image (0x{:08X}) — run \"Install/Update Bootloader\" first!",
        rbl_st.live_crc,
        rbl_st.latest_crc
    );
    sess.log(format!(
        "Install Boot Hook: verified flash-resident RBL3 in block {stl_blk} (CRC=0x{:08X}, perr=0).",
        rbl_st.live_crc
    ));

    // Step 2: Check whether Block 0 is already hooked
    let meta_raw = sess.read_mem(RBL_META_ADDR, RBL_META_SIZE as u16)?;
    if SblMeta::parse(&meta_raw).is_ok() {
        sess.log("Block 0 boot hook is already installed (no flash writes needed).".into());
        return Ok(());
    }
    let vec0_raw = sess.read_mem(0x0000_0000, 4)?;
    let cur_vec0 = u32::from_be_bytes([vec0_raw[0], vec0_raw[1], vec0_raw[2], vec0_raw[3]]);
    ensure!(
        cur_vec0 != sbl_base,
        "Install Boot Hook REFUSED: vec[0] already points to 0x{sbl_base:08X} without valid SblMeta!"
    );

    // Step 3: Verify universal 0x000002FC parity-test cell BEFORE erasing Block 0
    let (live_b0_crc, live_b0_perr) = sess.crc_block(0)?;
    let cell_main = sess.read_mem(0x0000_02FC, 4)?;
    let cell_par = sess.read_mem(0x0010_02FC, 4)?;
    let par_2fc = u16::from_be_bytes([cell_par[0], cell_par[1]]) & 1;
    let par_2fe = u16::from_be_bytes([cell_par[2], cell_par[3]]) & 1;
    ensure!(
        cell_main == [0xFF, 0xFF, 0xFF, 0xFF] && par_2fc == 1 && par_2fe == 1 && live_b0_perr == 2,
        "Block 0 hook REFUSED: parity-test cell mismatch (main=[{}], par=({par_2fc},{par_2fe}), perr={live_b0_perr}).",
        ops::hexs(&cell_main)
    );

    // Step 4: Back up ALL CMFR shadow rows + snapshot all blocks + run full 4-part Pre-Hook Self-Test
    let unit_dir = backup_dir.join(format!("unit_{live_b0_crc:08X}"));
    let pre_snap = snapshot_flash(sess)?;
    for (bank, sh) in pre_snap.shadows.iter().enumerate() {
        save_shadow_backup(&unit_dir, bank as u8, sh, sess.sink)?;
    }
    let num_blocks = (flash_size >> 15) as usize;
    let mut pre_exp = vec![BlockExpect::Unchanged; num_blocks];
    pre_exp[stl_blk as usize] = BlockExpect::Exact { crc: rbl_st.live_crc, perr: 0 };
    run_rbl_live_self_test(sess, "Pre-hook self-test", &pre_snap, &pre_exp, true)?;

    // Step 5: Read stock Block 0, verify CRC32, save a copy to disk, and build patched Block 0
    sess.log("Reading stock Block 0 via READ_MEM to construct boot hook...".into());
    let mut stock_blk0 = Vec::with_capacity(32768);
    for off in (0..32768u32).step_by(256) {
        stock_blk0.extend_from_slice(&sess.read_mem(off, 256)?);
    }
    ensure!(
        ieee_crc32(&stock_blk0) == live_b0_crc,
        "Block 0 readback CRC mismatch while building boot hook!"
    );
    fs::create_dir_all(&unit_dir)?;
    let b0_bak = unit_dir.join("stock_block0.bin");
    if !b0_bak.exists() {
        fs::write(&b0_bak, &stock_blk0)?;
        sess.log(format!("  Saved stock Block 0 backup -> {}", b0_bak.display()));
    }
    let patched_blk0 = patch_block0(&stock_blk0, sbl_base, flash_size)?;
    let exp_patched_crc = ieee_crc32(&patched_blk0);

    // Step 6: Atomic shadow-preserving Block 0 erase + program + full post-hook self-test
    let mut prog_done = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: 32768 });
    let _ = sess.read_shadow(0)?;
    let (em, ep, sh_st) = sess.erase_block(0, 1, UNLOCK_BLK0_TOKEN)?;
    sess.log(format!("  ERASE_BLOCK(0): main={em}, par={ep}, shadow_st={sh_st}"));
    ensure!(
        sh_st == SHADOW_ST_RESTORED || sh_st == SHADOW_ST_HW_PRESERVED,
        "Unexpected Block 0 shadow status {sh_st}"
    );
    let post_sh0 = sess.read_shadow(0)?;
    ensure!(&post_sh0[..] == &pre_snap.shadows[0][..], "POST-ERASE SHADOW MISMATCH on Bank 0!");

    let (b0_pp, b0_pm) = prog_block_seq_progress(
        sess,
        0,
        &patched_blk0,
        UNLOCK_BLK0_TOKEN,
        Some((&mut prog_done, 32768)),
    )?;
    let exp_b0_perr = expected_blk0_perr(&patched_blk0);
    sess.log(format!(
        "  Block 0 hooked (par={b0_pp}, main={b0_pm}); running full post-hook self-test..."
    ));
    let mut post_exp = pre_exp;
    post_exp[0] = BlockExpect::Exact { crc: exp_patched_crc, perr: exp_b0_perr };
    run_rbl_live_self_test(sess, "Post-hook self-test", &pre_snap, &post_exp, true)?;
    sess.log("Block 0 boot hook installed and verified (all blocks, RBL3 & shadow rows intact)!".into());
    Ok(())
}

/// Standalone `Install Boot Hook` workflow: connects ONLY to an already-installed flash-resident
/// Layer 2 Recovery Bootloader (never launches Layer 1 SRAM SBL — refuses if RBL3 is absent),
/// runs extensive pre-hook validation via [`hook_block0_on_session`], hooks Block 0, and closes cleanly.
#[allow(clippy::too_many_arguments)]
pub fn sbl_install_hook_auto_op(
    br: &mut Bridge,
    backup_dir: &Path,
    off_ms: u64,
    threshold_mv: u16,
    auto_ign: bool,
    kline_only: bool,
    sink: Sink,
) -> Result<()> {
    let mut sess = match connect_rbl_or_ram_jump(
        br, auto_ign, off_ms, threshold_mv, 40, 4, kline_only, sink,
    )? {
        Some(s) => s,
        None => return Ok(()),
    };
    hook_block0_on_session(&mut sess, backup_dir)?;
    sess.close();
    Ok(())
}

/// Update an already-connected Layer 2 session (checking version, updating in-place via
/// `0x0E CHAIN_SRAM` if outdated or `force == true`, and optionally adding the Block 0 boot hook if currently unhooked).
/// Leaves `sess` OPEN so callers can either keep a live Bootloader Session running or call `sess.close()`.
pub fn sbl_update_on_session<F>(
    sess: &mut SblSession,
    backup_dir: &Path,
    kline_only: bool,
    force: bool,
    mut on_add_hook: F,
) -> Result<()>
where
    F: FnMut(&mut SblSession<'_>) -> bool,
{
    let st = check_rbl_status(sess)?;
    ensure!(
        st.present,
        "Layer 2 answered, but second-to-last block header magic is invalid!"
    );
    let meta_raw = sess.read_mem(RBL_META_ADDR, RBL_META_SIZE as u16)?;
    let blk0_hooked = SblMeta::parse(&meta_raw).is_ok();

    if !st.up_to_date || force {
        sess.log(format!(
            "Installed Recovery Bootloader {} (live=0x{:08X} perr={}, latest=0x{:08X}) — updating in-place via 0x0E CHAIN_SRAM...",
            if st.up_to_date { "matches latest (--force)" } else { "is outdated" },
            st.live_crc, st.live_perr, st.latest_crc
        ));
        sbl_update_in_place(sess, st.cfg, kline_only)?;
    } else {
        sess.log(format!(
            "Recovery Bootloader is up to date (CRC=0x{:08X}, perr=0, Block 0 hook={}).",
            st.live_crc,
            if blk0_hooked { "installed" } else { "not installed" }
        ));
    }

    if !blk0_hooked && on_add_hook(sess) {
        hook_block0_on_session(sess, backup_dir)?;
    }
    Ok(())
}

/// Unified `Install/Update Bootloader` workflow (doubles as recovery) shared by GUI and CLI:
/// 1. Checks for an installed Layer 2 Recovery Bootloader via 9600-baud knock (hooked) OR OEM mfg
///    + tiny RAM jump stub (unhooked):
///    - If installed & outdated (or `force == true`): updates Layer 2 in-place via `0x0E CHAIN_SRAM` -> Layer 1 in SRAM.
///    - If installed without a Block 0 boot hook: resolves `hook_override.unwrap_or_else(|| on_hook_prompt(&mut sess))`.
/// 2. If no Layer 2 Recovery Bootloader is present (stock module, reusing the ALREADY-OPEN OEM mfg
///    session with zero extra ignition cycles!):
///    - Enters Layer 1 transient SRAM SBL.
///    - Enforces the pre-install `0x000002FC` parity-test cell guard and `CHECK_FF(stl_blk)` BEFORE any write.
///    - Automatically backs up `shadow_bank{0,1}.bin` AND full stock flash (`stock_<ts>_<b0crc>.bin`,
///      SHA-256 verified on disk!) under `backup_dir/unit_<b0crc>/`.
///    - Flashes Layer 2 into `stl_blk`, runs `REBOOT(mode=1)` + mandatory 4-part Pre-Hook Self-Test.
///    - Prompts `on_hook_prompt` (unless `hook_override` is `Some(...)`) whether to also install the
///      Block 0 boot hook; hooks Block 0 if chosen, otherwise leaves Block 0 100% untouched stock!
#[allow(clippy::too_many_arguments)]
pub fn sbl_install_or_update_op<F>(
    br: &mut Bridge,
    backup_dir: &Path,
    hook_override: Option<bool>,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    auto_ign: bool,
    kline_only: bool,
    force: bool,
    cancel: &AtomicBool,
    mut on_hook_prompt: F,
    sink: Sink,
) -> Result<()>
where
    F: FnMut(&mut SblSession<'_>) -> bool,
{
    // Phase 1: Check whether a hooked (or already-waiting) Layer 2 Recovery Bootloader answers knock
    if let Some(mut sess) = connect_knock_auto(br, auto_ign, off_ms, threshold_mv, true, kline_only, sink)? {
        sbl_update_on_session(&mut sess, backup_dir, kline_only, force, |s| {
            hook_override.unwrap_or_else(|| on_hook_prompt(s))
        })?;
        sess.close();
        return Ok(());
    }
    if cancel.load(Ordering::Relaxed) || ops::cancel_requested() {
        sink(Event::Log("Install/Update Bootloader cancelled.".into()));
        return Ok(());
    }

    // Phase 2: Enter OEM mfg ONCE -> inspect/install/upgrade Layer 2 safely via transient Layer 1!
    log_no_hook_entering_mfg(br, auto_ign, "inspect bootloader state", sink);
    br.can_close().ok();
    if ops::mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign, sink)?
        .is_none()
    {
        if !auto_ign && !br.kind().is_cable() {
            br.relay_set(false).ok();
            sink(Event::Ign(false));
        }
        if cancel.load(Ordering::Relaxed) || ops::cancel_requested() {
            return Ok(());
        }
        anyhow::bail!("Install/Update Bootloader: could not enter OEM manufacturing mode.");
    }
    std::thread::sleep(Duration::from_millis(200));
    let flash_size = ops::detect_flash_top(br, "sbl auto-size", sink);
    ensure!(
        flash_size == 262_144 || flash_size == 524_288,
        "Unsupported flash size {} KB (only 256 KB and 512 KB flashable MK60 modules are supported)",
        flash_size / 1024
    );

    // Never blindly jump into an unverified second-to-last block from OEM mfg (a prior interrupted
    // install could have written the 4-byte RBL3 magic without completing the rest of the block!).
    // Bootstrapping transient Layer 1 in SRAM verifies CRC_BLOCK(stl_blk) + perr == 0 first:
    //   - if already complete & latest -> skips flashing and jumps cleanly to self-test + hook prompt
    //   - if partial or outdated RBL3  -> erases stl_blk cleanly and installs verified latest Layer 2
    //   - if empty                     -> backs up stock flash + shadows and performs fresh install
    sink(Event::Log(
        "Bootstrapping transient SRAM SBL (Layer 1) to inspect/install Layer 2 safely..."
            .into(),
    ));
    let mut sess = SblSession::connect_transient_on_live_mfg(br, flash_size, kline_only, false, sink)?;
    let sbl_base = flash_size - 0x0001_0000;
    let stl_blk = ((flash_size >> 15) - 2) as u8;

    let st_raw = sess.read_mem(0x0040_0F04, 4)?;
    let toucan_base = u32::from_be_bytes([st_raw[0], st_raw[1], st_raw[2], st_raw[3]]);
    let cfg = RblConfig::from_detected(sess.flash_size, sess.sram_size, toucan_base);
    let rbl_img = build_rbl_image(cfg)?;
    let mut full_stl_img = vec![0xFFu8; 32768];
    full_stl_img[..rbl_img.len()].copy_from_slice(&rbl_img);
    let exp_stl_crc = ieee_crc32(&full_stl_img);

    // Pre-install Block 0 parity-test cell guard BEFORE any backup or flash write!
    let (live_b0_crc, live_b0_perr) = sess.crc_block(0)?;
    let cell_main = sess.read_mem(0x0000_02FC, 4)?;
    let cell_par = sess.read_mem(0x0010_02FC, 4)?;
    let par_2fc = u16::from_be_bytes([cell_par[0], cell_par[1]]) & 1;
    let par_2fe = u16::from_be_bytes([cell_par[2], cell_par[3]]) & 1;
    sess.log(format!(
        "Install pre-flight: Block 0 CRC=0x{live_b0_crc:08X}, perr={live_b0_perr}, main@0x2FC=[{}], par@0x1002FC=({par_2fc}, {par_2fe}).",
        ops::hexs(&cell_main)
    ));
    ensure!(
        cell_main == [0xFF, 0xFF, 0xFF, 0xFF] && par_2fc == 1 && par_2fe == 1 && live_b0_perr == 2,
        "Pre-install REFUSED: Block 0 parity-test cell mismatch (expected main=FFFFFFFF, par@0x1002FC=(1,1), total perr=2; got main=[{}], par=({par_2fc},{par_2fe}), perr={live_b0_perr}). This firmware may place its parity-test cell at a different address!",
        ops::hexs(&cell_main)
    );

    // Pre-flight check second-to-last block is empty 0xFF/0x0001 (never foreign OEM data!)
    let mut ff = sess.check_ff(stl_blk)?;
    let mut already_installed = false;
    if ff != 0xFFFF_FFFF {
        let (got_stl_crc, stl_perr) = sess.crc_block(stl_blk)?;
        if got_stl_crc == exp_stl_crc && stl_perr == 0 && !force {
            already_installed = true;
        } else {
            let hdr = sess.read_mem(sbl_base + 4, 4)?;
            let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            ensure!(
                magic == RBL_HEADER_MAGIC,
                "Pre-install REFUSED: second-to-last block {stl_blk} is NOT empty (diff @+0x{ff:08X}) and does not hold an RBL3 bootloader (magic=0x{magic:08X})!"
            );
        }
    }

    // Mandatory pre-install backup on disk: ALL shadow rows + full stock flash image (SHA-256 verified!).
    // If block `stl_blk` already holds a partial/older RBL3 from an earlier attempt and a clean stock
    // backup for this exact Block 0 CRC already exists on disk, reuse that clean stock backup rather
    // than overwriting/saving a dump with a partial RBL3 in `stl_blk`.
    let unit_dir = backup_dir.join(format!("unit_{live_b0_crc:08X}"));
    let pre_shadows = read_all_shadows(&mut sess)?;
    for (bank, sh) in pre_shadows.iter().enumerate() {
        save_shadow_backup(&unit_dir, bank as u8, sh, sess.sink)?;
    }

    let existing_clean_stock: Option<(PathBuf, Vec<u8>)> = if ff != 0xFFFF_FFFF {
        fs::read_dir(&unit_dir).ok().and_then(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with("stock_") && n.ends_with(&format!("_{live_b0_crc:08X}.bin")))
                        .unwrap_or(false)
                })
                .find_map(|p| {
                    let bytes = fs::read(&p).ok()?;
                    if bytes.len() == flash_size as usize
                        && ieee_crc32(&bytes[0..32768]) == live_b0_crc
                        && bytes[sbl_base as usize..sbl_base as usize + 32768]
                            .iter()
                            .all(|&b| b == 0xFF)
                    {
                        Some((p, bytes))
                    } else {
                        None
                    }
                })
        })
    } else {
        None
    };

    let stock_full = if let Some((bak_path, bytes)) = existing_clean_stock {
        sess.log(format!(
            "Install step [1/3]: reusing verified clean stock backup on disk: {} ({} KB, sha256={}).",
            bak_path.display(),
            flash_size / 1024,
            sha256_hex(&bytes),
        ));
        bytes
    } else {
        sess.log(format!(
            "Install step [1/3]: dumping mandatory full stock flash backup to {}...",
            unit_dir.display()
        ));
        let dumped = dump_flash_on_session(&mut sess, cancel)?;
        ensure!(
            dumped.len() == flash_size as usize,
            "Install aborted: stock flash backup incomplete ({} / {} B).",
            dumped.len(),
            flash_size
        );
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bak_path = unit_dir.join(format!("stock_{ts}_{live_b0_crc:08X}.bin"));
        fs::write(&bak_path, &dumped)
            .with_context(|| format!("write stock backup {}", bak_path.display()))?;
        let verify_disk = fs::read(&bak_path)
            .with_context(|| format!("re-read stock backup {}", bak_path.display()))?;
        let sha_mem = sha256_hex(&dumped);
        let sha_disk = sha256_hex(&verify_disk);
        ensure!(sha_mem == sha_disk, "Stock backup on-disk SHA-256 verification failed!");
        sess.log(format!(
            "  Stock backup verified on disk: {} ({} KB, sha256={sha_disk}).",
            bak_path.display(),
            flash_size / 1024
        ));
        dumped
    };
    let exp_blk0_crc = ieee_crc32(&stock_full[0..32768]);
    ensure!(
        exp_blk0_crc == live_b0_crc,
        "Stock backup Block 0 CRC mismatch (0x{exp_blk0_crc:08X} != 0x{live_b0_crc:08X})!"
    );
    let patched_blk0 = patch_block0(&stock_full[0..32768], sbl_base, flash_size)?;
    let exp_patched_b0_crc = ieee_crc32(&patched_blk0);

    // Snapshot every flash block's pre-install `(crc32, parity_err)` before any erase/program
    let pre_blocks = snapshot_all_blocks(&mut sess)?;
    ensure!(
        pre_blocks[0].0 == exp_blk0_crc,
        "Pre-install snapshot Block 0 CRC mismatch (0x{:08X} != 0x{exp_blk0_crc:08X})!",
        pre_blocks[0].0
    );
    let pre_snap = FlashSnapshot { blocks: pre_blocks, shadows: pre_shadows };

    // Step [2/3]: Flash Layer 2 into second-to-last block
    let mut prog_done = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: 32768 });

    if !already_installed {
        if ff != 0xFFFF_FFFF {
            sess.log(format!("Install step [2/3]: erasing older RBL3 in block {stl_blk}..."));
            let (em, ep, _) = sess.erase_block(stl_blk, 0, UNLOCK_SELF_TOKEN)?;
            sess.log(format!("  ERASE_BLOCK({stl_blk}): main={em}, par={ep}"));
            ff = sess.check_ff(stl_blk)?;
            ensure!(ff == 0xFFFF_FFFF, "Post-erase CHECK_FF({stl_blk}) failed @+0x{ff:08X}");
        }
        sess.log(format!(
            "Install step [2/3]: programming Layer 2 ({} B + full 32 KB even parity) into block {stl_blk}...",
            rbl_img.len()
        ));
        let t_prog = Instant::now();
        let (pp, pm) = prog_block_seq_progress(
            &mut sess,
            stl_blk,
            &full_stl_img,
            UNLOCK_SELF_TOKEN,
            Some((&mut prog_done, 32768)),
        )?;
        let (got_stl_crc, stl_perr) = sess.crc_block(stl_blk)?;
        sess.log(format!(
            "  Programmed Layer 2 in {:.2}s (par={pp}, main={pm}); CRC_BLOCK({stl_blk})=0x{got_stl_crc:08X} (perr={stl_perr}).",
            t_prog.elapsed().as_secs_f32()
        ));
        ensure!(got_stl_crc == exp_stl_crc && stl_perr == 0, "Layer 2 flash verification FAILED!");
    } else {
        (sess.sink)(Event::Progress { done: 32768, total: 32768 });
        sess.log(format!(
            "Install step [2/3]: block {stl_blk} already holds verified latest Layer 2 (CRC=0x{exp_stl_crc:08X})."
        ));
    }

    // Step [3/3]: REBOOT(mode=1) -> knock into live Layer 2 -> 4-part Self-Test!
    sess.log("Install step [3/3]: jumping live into Layer 2 via REBOOT(mode=1) for 4-part Self-Test...".into());
    sess.reboot(1)?;
    sess.disarm();
    drop(sess);
    std::thread::sleep(Duration::from_millis(40));

    let mut rbl_sess = connect_knock(br, false, 0, 2500, kline_only, sink)?;
    let num_blocks = (flash_size >> 15) as usize;
    let mut pre_hook_exp = vec![BlockExpect::Unchanged; num_blocks];
    pre_hook_exp[stl_blk as usize] = BlockExpect::Exact { crc: exp_stl_crc, perr: 0 };
    run_rbl_live_self_test(&mut rbl_sess, "Pre-hook self-test", &pre_snap, &pre_hook_exp, true)?;

    // First-time install hook choice (prompted ONLY now that Layer 2 is verified live in flash!)
    let do_hook = hook_override.unwrap_or_else(|| on_hook_prompt(&mut rbl_sess));
    if !do_hook {
        rbl_sess.log(
            "Install/Update Bootloader COMPLETE (no Block 0 boot hook): Layer 2 installed & self-tested; all untouched blocks & shadow rows verified!"
                .into(),
        );
        rbl_sess.close();
        return Ok(());
    }

    // Optional Step [4]: Hook Block 0 with atomic shadow preservation & 0x000002FC odd-parity preservation
    rbl_sess.log("Hooking Block 0 (atomic shadow backup/erase/restore + 0x2FC parity preserved)...".into());
    prog_done = 0;
    (rbl_sess.sink)(Event::Progress { done: 0, total: 32768 });
    let _ = rbl_sess.read_shadow(0)?;
    let (em, ep, sh_st) = rbl_sess.erase_block(0, 1, UNLOCK_BLK0_TOKEN)?;
    rbl_sess.log(format!("  ERASE_BLOCK(0): main={em}, par={ep}, shadow_st={sh_st}"));
    ensure!(
        sh_st == SHADOW_ST_RESTORED || sh_st == SHADOW_ST_HW_PRESERVED,
        "Unexpected Block 0 shadow status {sh_st}"
    );
    let post_sh0 = rbl_sess.read_shadow(0)?;
    ensure!(
        &post_sh0[..] == &pre_snap.shadows[0][..],
        "POST-ERASE SHADOW MISMATCH on Bank 0! Refusing to continue (backup saved on disk)."
    );

    let (b0_pp, b0_pm) = prog_block_seq_progress(
        &mut rbl_sess,
        0,
        &patched_blk0,
        UNLOCK_BLK0_TOKEN,
        Some((&mut prog_done, 32768)),
    )?;
    let exp_b0_perr = expected_blk0_perr(&patched_blk0);
    rbl_sess.log(format!(
        "  Block 0 hooked (par={b0_pp}, main={b0_pm}); running full post-hook self-test..."
    ));
    let mut post_hook_exp = pre_hook_exp;
    post_hook_exp[0] = BlockExpect::Exact { crc: exp_patched_b0_crc, perr: exp_b0_perr };
    run_rbl_live_self_test(&mut rbl_sess, "Post-hook self-test", &pre_snap, &post_hook_exp, true)?;
    rbl_sess.log("Install/Update Bootloader COMPLETE: Recovery Bootloader installed, Block 0 hooked, all blocks & shadow rows 100% verified!".into());
    rbl_sess.close();
    Ok(())
}

/// Core block-diff flash executed on an ALREADY-OPEN Layer 2 `SblSession` (leaves `sess` open so
/// a live GUI Bootloader Session can keep running, while standalone wrappers call `sess.close()`).
/// Automatically preserves the module's current Block 0 hook state (patches Block 0 if live Block 0
/// is hooked; flashes Block 0 unpatched if the user installed the bootloader without a hook!).
#[allow(clippy::too_many_arguments)]
pub fn sbl_flash_on_session<F, G>(
    sess: &mut SblSession,
    image_path: &Path,
    backup_dir: &Path,
    use_parallel: bool,
    kline_only: bool,
    abort_after_erase_block: Option<u8>,
    mut on_outdated: F,
    mut on_block0_change: G,
) -> Result<()>
where
    F: FnMut(&mut SblSession<'_>, RblStatus) -> RblUpdateDecision,
    G: FnMut(&mut SblSession<'_>, Block0ChangeInfo) -> bool,
{
    let raw = fs::read(image_path).with_context(|| format!("read image {}", image_path.display()))?;
    let (flash_size, hooked_target) = validate_flash_image(&raw)?;
    let num_blocks = (flash_size >> 15) as u8;
    let stl_blk = num_blocks - 2;
    ensure!(
        sess.flash_size == flash_size,
        "Image size ({} KB) != target MCU flash size ({} KB)",
        flash_size / 1024,
        sess.flash_size / 1024
    );

    // Check installed Recovery Bootloader CRC/version against latest embedded image
    let rbl_st = check_rbl_status(sess)?;
    let (exp_rbl_crc, exp_rbl_perr) = if rbl_st.up_to_date {
        sess.log(format!(
            "Flash Binary: Recovery Bootloader is up to date (CRC=0x{:08X}).",
            rbl_st.live_crc
        ));
        (rbl_st.live_crc, rbl_st.live_perr)
    } else if rbl_st.present {
        match on_outdated(sess, rbl_st) {
            RblUpdateDecision::UpdateNow => {
                sess.log(format!(
                    "Flash Binary: updating Recovery Bootloader in-place (live=0x{:08X} -> latest=0x{:08X})...",
                    rbl_st.live_crc, rbl_st.latest_crc
                ));
                sbl_update_in_place(sess, rbl_st.cfg, kline_only)?;
                (rbl_st.latest_crc, 0)
            }
            RblUpdateDecision::ContinueWithoutUpdate => {
                sess.log(format!(
                    "WARNING: continuing flash with older Recovery Bootloader (live=0x{:08X} perr={}, latest=0x{:08X}).",
                    rbl_st.live_crc, rbl_st.live_perr, rbl_st.latest_crc
                ));
                (rbl_st.live_crc, rbl_st.live_perr)
            }
            RblUpdateDecision::Cancel => {
                sess.log("Flash Binary cancelled by user before erasing flash.".into());
                return Ok(());
            }
        }
    } else {
        (rbl_st.live_crc, rbl_st.live_perr)
    };

    // Match the module's current Block 0 hook state so unhooked modules stay unhooked and hooked modules keep their hook!
    let live_meta_bytes = sess.read_mem(RBL_META_ADDR, RBL_META_SIZE as u16)?;
    let live_meta_parsed = SblMeta::parse(&live_meta_bytes).ok();
    let live_hooked = live_meta_parsed.is_some();
    let target = if live_hooked {
        hooked_target
    } else {
        sess.log("Flash Binary: Block 0 boot hook is NOT installed — flashing Block 0 unhooked (stock reset vector).".into());
        let mut unhooked = raw;
        if SblMeta::parse(&unhooked[RBL_META_ADDR as usize..RBL_META_ADDR as usize + RBL_META_SIZE]).is_ok() {
            let clean_b0 = unpatch_block0(&unhooked[0..32768])?;
            unhooked[0..32768].copy_from_slice(&clean_b0);
        }
        unhooked
    };

    // Power-loss shadow recovery check: if backup_dir has shadow_bank{0,1}.bin and live shadow is blank, restore!
    for bank in 0..(flash_size >> 18) as u8 {
        let bak_path = backup_dir.join(format!("shadow_bank{bank}.bin"));
        if let Ok(bak) = fs::read(&bak_path) {
            if bak.len() == 512 && bak[..256].iter().any(|&b| b != 0xFF) {
                let live = sess.read_shadow(bank)?;
                if live[..256].iter().all(|&b| b == 0xFF) {
                    sess.log(format!(
                        "Flash Binary: detected blank Bank {bank} shadow (prior power loss!) - restoring from {}...",
                        bak_path.display()
                    ));
                    let arr: [u8; 512] = bak.try_into().unwrap();
                    sess.prog_shadow(bank, &arr)?;
                    let check = sess.read_shadow(bank)?;
                    ensure!(&check[..] == &arr[..], "Bank {bank} power-loss shadow restore failed!");
                }
            }
        }
    }

    // Block-diff scan across 0..N-3 while capturing pre-flash snapshot of ALL N blocks & ALL shadow rows.
    let mut changed: Vec<u8> = Vec::new();
    let mut pre_blocks: Vec<(u32, u32)> = Vec::with_capacity(num_blocks as usize);
    let mut blk0_live_crc = 0u32;
    let mut blk0_live_perr = 0u32;
    let mut blk0_target_crc = 0u32;
    let mut blk0_expected_perr = 0u32;
    for blk in 0..stl_blk {
        let slice = &target[(blk as usize) * 32768..(blk as usize + 1) * 32768];
        let is_empty_target = slice.iter().all(|&b| b == 0xFF);
        let want_crc = ieee_crc32(slice);
        let (got_crc, perr) = sess.crc_block(blk)?;
        pre_blocks.push((got_crc, perr));
        let ok = if blk == 0 {
            let exp_perr = expected_blk0_perr(slice);
            blk0_live_crc = got_crc;
            blk0_live_perr = perr;
            blk0_target_crc = want_crc;
            blk0_expected_perr = exp_perr;
            got_crc == want_crc && perr == exp_perr
        } else if is_empty_target {
            got_crc == want_crc && (perr == 0 || perr == 16384)
        } else {
            got_crc == want_crc
        };
        if !ok {
            changed.push(blk);
        }
    }
    if changed.is_empty() {
        sess.log("Flash Binary: all application blocks already match target image (0 blocks to write)!".into());
        return Ok(());
    }
    // Complete pre-flash snapshot with stl_blk (already checked above), last block (N-1), and all shadow rows.
    pre_blocks.push((exp_rbl_crc, exp_rbl_perr));
    pre_blocks.push(sess.crc_block(num_blocks - 1)?);
    let pre_shadows = read_all_shadows(sess)?;
    let pre_snap = FlashSnapshot { blocks: pre_blocks, shadows: pre_shadows };
    sess.log(format!("Flash Binary: {} block(s) differ: {:?}", changed.len(), changed));

    // Safety gate: when the Block 0 boot hook is already installed, normal calibration / custom-FW
    // flashes on the same SW base should not modify Block 0 at all. Alert and require explicit
    // confirmation before erasing anything if Block 0 is in the diff.
    if let Some(live_m) = live_meta_parsed {
        if changed.contains(&0) {
            let target_m = SblMeta::parse(&target[RBL_META_ADDR as usize..RBL_META_ADDR as usize + RBL_META_SIZE])?;
            let info = Block0ChangeInfo {
                live_orig_vec0: live_m.orig_vec0,
                target_orig_vec0: target_m.orig_vec0,
                live_crc: blk0_live_crc,
                target_crc: blk0_target_crc,
                live_perr: blk0_live_perr,
                expected_perr: blk0_expected_perr,
            };
            sess.log(format!(
                "Flash Binary: Block 0 differs on a hooked module (orig_vec0 0x{:08X} -> 0x{:08X}, CRC 0x{:08X} -> 0x{:08X}) — awaiting user confirmation...",
                info.live_orig_vec0, info.target_orig_vec0, info.live_crc, info.target_crc
            ));
            if !on_block0_change(sess, info) {
                sess.log("Flash Binary cancelled by user before erasing flash (Block 0 modification declined).".into());
                return Ok(());
            }
            sess.log("Flash Binary: Block 0 modification confirmed by user (boot hook will be preserved).".into());
        }
    }

    let total_prog_bytes: u32 = changed
        .iter()
        .filter(|&&blk| {
            let slice = &target[(blk as usize) * 32768..(blk as usize + 1) * 32768];
            blk == 0 || !slice.iter().all(|&b| b == 0xFF)
        })
        .count() as u32
        * 32768;
    let total_prog = total_prog_bytes.max(1);
    let mut prog_done = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: total_prog });

    let t_all = Instant::now();
    let stats_before = sess.stats;
    // Program Blocks 1..N-3 FIRST (per bank), Block 0 LAST!
    let mut blk0_changed = false;
    for bank in 0..(flash_size >> 18) as u8 {
        let mut par_blocks: Vec<(u8, &[u8])> = Vec::new();
        for &blk in &changed {
            if blk == 0 {
                blk0_changed = true;
                continue;
            }
            if (blk >> 3) != bank {
                continue;
            }
            let slice = &target[(blk as usize) * 32768..(blk as usize + 1) * 32768];
            let is_empty_target = slice.iter().all(|&b| b == 0xFF);
            if (blk & 7) == 0 {
                let sh = sess.read_shadow(bank)?;
                save_shadow_backup(backup_dir, bank, &sh, sess.sink)?;
                let (em, ep, sh_st) = sess.erase_block(blk, 0, 0)?;
                sess.log(format!("  ERASE_BLOCK({blk}): main={em}, par={ep}, shadow_st={sh_st}"));
                let sh_after = sess.read_shadow(bank)?;
                ensure!(&sh_after[..] == &sh[..], "Block {blk} post-erase shadow mismatch!");
                if !is_empty_target {
                    let (pp, pm) = prog_block_seq_progress(
                        sess,
                        blk,
                        slice,
                        0,
                        Some((&mut prog_done, total_prog)),
                    )?;
                    sess.log(format!("  PROG_BUF({blk}): par={pp}, main={pm}"));
                }
            } else {
                let (em, ep, _) = sess.erase_block(blk, 0, 0)?;
                sess.log(format!("  ERASE_BLOCK({blk}): main={em}, par={ep}"));
                if abort_after_erase_block == Some(blk) {
                    sess.log(format!(
                        "sbl-flash: SIMULATED POWER-LOSS DRILL — resetting to recovery & dropping KL15 right after erasing Block {blk}!"
                    ));
                    let _ = sess.reboot(1);
                    return Ok(());
                }
                if !is_empty_target {
                    par_blocks.push((blk, slice));
                }
            }
        }
        if !par_blocks.is_empty() {
            let t_p = Instant::now();
            let (pp, pm, fb) = prog_bank_parallel_with_fallback_progress(
                sess,
                bank,
                &par_blocks,
                0,
                use_parallel,
                Some((&mut prog_done, total_prog)),
            )?;
            sess.log(format!(
                "  Bank {bank} programmed {} block(s) in {:.2}s (parallel={}, par={pp}, main={pm}, fallbacks={fb}).",
                par_blocks.len(),
                t_p.elapsed().as_secs_f32(),
                use_parallel && par_blocks.len() >= 2
            ));
        }
    }

    if blk0_changed {
        let sh0 = sess.read_shadow(0)?;
        save_shadow_backup(backup_dir, 0, &sh0, sess.sink)?;
        let (em, ep, sh_st) = sess.erase_block(0, 1, UNLOCK_BLK0_TOKEN)?;
        sess.log(format!("  ERASE_BLOCK(0): main={em}, par={ep}, shadow_st={sh_st}"));
        let sh0_after = sess.read_shadow(0)?;
        ensure!(&sh0_after[..] == &sh0[..], "Block 0 post-erase shadow mismatch!");
        let (pp, pm) = prog_block_seq_progress(
            sess,
            0,
            &target[0..32768],
            UNLOCK_BLK0_TOKEN,
            Some((&mut prog_done, total_prog)),
        )?;
        sess.log(format!("  PROG_BUF(0): par={pp}, main={pm}"));
    }

    // Comprehensive post-flash self-test: PING x 2 (210 ms ASIC liveness), RBL3 header + ALL N blocks
    // (written blocks exact CRC/parity or CHECK_FF, untouched blocks + RBL + last block bit-for-bit
    // unchanged), ALL shadow rows (512/512 B), and 512 B LOAD_BUF roundtrip!
    let mut post_exp = vec![BlockExpect::Unchanged; num_blocks as usize];
    for &blk in &changed {
        let slice = &target[(blk as usize) * 32768..(blk as usize + 1) * 32768];
        post_exp[blk as usize] = if slice.iter().all(|&b| b == 0xFF) {
            BlockExpect::ErasedFf
        } else {
            BlockExpect::Exact {
                crc: ieee_crc32(slice),
                perr: if blk == 0 { expected_blk0_perr(slice) } else { 0 },
            }
        };
    }
    post_exp[stl_blk as usize] = BlockExpect::Exact { crc: exp_rbl_crc, perr: exp_rbl_perr };
    run_rbl_live_self_test(sess, "Post-flash self-test", &pre_snap, &post_exp, rbl_st.present)?;
    (sess.sink)(Event::Progress { done: total_prog, total: total_prog });
    let delta = sess.stats.delta_since(stats_before);
    sess.log(format!(
        "sbl-flash PASS: {} block(s) written + full flash, RBL3 & shadow self-test verified in {:.2}s ({})!",
        changed.len(),
        t_all.elapsed().as_secs_f32(),
        delta.summary()
    ));
    Ok(())
}

/// Interactive block-diff flash through the installed Layer 2 Recovery Bootloader (shared by GUI
/// `Flash Binary` and CLI `sbl-flash`). Uses `connect_rbl_or_ram_jump` (tries boot-hook knock first,
/// falling back to OEM mfg + tiny RAM jump stub if unhooked!).
#[allow(clippy::too_many_arguments)]
pub fn sbl_flash_interactive_op<F, G>(
    br: &mut Bridge,
    image_path: &Path,
    backup_dir: &Path,
    cycle_relay: bool,
    auto_ign: bool,
    off_ms: u64,
    threshold_mv: u16,
    use_parallel: bool,
    kline_only: bool,
    abort_after_erase_block: Option<u8>,
    on_outdated: F,
    on_block0_change: G,
    sink: Sink,
) -> Result<()>
where
    F: FnMut(&mut SblSession<'_>, RblStatus) -> RblUpdateDecision,
    G: FnMut(&mut SblSession<'_>, Block0ChangeInfo) -> bool,
{
    let raw = fs::read(image_path).with_context(|| format!("read image {}", image_path.display()))?;
    let _ = validate_flash_image(&raw)?;

    let mut sess = if !cycle_relay && !auto_ign && !br.kind().is_cable() {
        connect_knock(br, false, 0, 4000, kline_only, sink)?
    } else if let Some(s) = connect_rbl_or_ram_jump(
        br, auto_ign, off_ms, threshold_mv, 40, 4, kline_only, sink,
    )? {
        s
    } else {
        return Ok(());
    };

    sbl_flash_on_session(
        &mut sess,
        image_path,
        backup_dir,
        use_parallel,
        kline_only,
        abort_after_erase_block,
        on_outdated,
        on_block0_change,
    )?;
    if abort_after_erase_block.is_some() {
        sess.close_hard();
    } else {
        sess.close();
    }
    Ok(())
}

/// Phase 3 `sbl-flash`: CLI wrapper over [`sbl_flash_interactive_op`].
#[allow(clippy::too_many_arguments)]
pub fn sbl_flash_op<G>(
    br: &mut Bridge,
    image_path: &Path,
    backup_dir: &Path,
    cycle_relay: bool,
    off_ms: u64,
    use_parallel: bool,
    kline_only: bool,
    auto_update_rbl: bool,
    abort_after_erase_block: Option<u8>,
    on_block0_change: G,
    sink: Sink,
) -> Result<()>
where
    G: FnMut(&mut SblSession<'_>, Block0ChangeInfo) -> bool,
{
    sbl_flash_interactive_op(
        br,
        image_path,
        backup_dir,
        cycle_relay,
        false,
        off_ms,
        10_000,
        use_parallel,
        kline_only,
        abort_after_erase_block,
        |_sess, _st| {
            if auto_update_rbl {
                RblUpdateDecision::UpdateNow
            } else {
                RblUpdateDecision::ContinueWithoutUpdate
            }
        },
        on_block0_change,
        sink,
    )
}

/// Core `Delete Bootloader` executed on an ALREADY-OPEN Layer 2 `SblSession` (leaves caller to
/// `sess.close()`, which reboots straight to stock!). Handles both hooked AND unhooked modules:
/// restores stock Block 0 only when the boot hook is installed, then wipes `stl_blk` via `0x0E CHAIN_SRAM`.
pub fn sbl_uninstall_on_session(
    sess: &mut SblSession,
    backup_dir: &Path,
    kline_only: bool,
) -> Result<()> {
    let flash_size = sess.flash_size;
    let stl_blk = ((flash_size >> 15) - 2) as u8;
    let st = check_rbl_status(sess)?;
    ensure!(
        st.present,
        "Delete Bootloader REFUSED: second-to-last block {stl_blk} does not hold an RBL3 Recovery Bootloader!"
    );

    let meta_raw = sess.read_mem(RBL_META_ADDR, RBL_META_SIZE as u16)?;
    let blk0_hooked = SblMeta::parse(&meta_raw).is_ok();
    let pre_snap = snapshot_flash(sess)?;
    let num_blocks = (flash_size >> 15) as usize;
    let mut post_exp = vec![BlockExpect::Unchanged; num_blocks];
    post_exp[stl_blk as usize] = BlockExpect::ErasedFf;

    let total_prog = if blk0_hooked { 65536u32 } else { 32768u32 };
    let mut prog_done = 0u32;
    (sess.sink)(Event::Progress { done: 0, total: total_prog });

    if blk0_hooked {
        sess.log("Delete Bootloader: confirmed RBL3 + Block 0 hook; reading hooked Block 0 via READ_MEM...".into());
        let mut hooked_blk0 = Vec::with_capacity(32768);
        for off in (0..32768u32).step_by(256) {
            let chunk = sess.read_mem(off, 256)?;
            hooked_blk0.extend_from_slice(&chunk);
            prog_done = prog_done.saturating_add(256).min(total_prog);
            (sess.sink)(Event::Progress { done: prog_done, total: total_prog });
        }
        let stock_blk0 = unpatch_block0(&hooked_blk0)?;
        let exp_stock_b0_crc = ieee_crc32(&stock_blk0);
        sess.log(format!(
            "Delete Bootloader: reconstructed stock Block 0 (CRC32=0x{exp_stock_b0_crc:08X}). Backing up shadow row(s)..."
        ));

        for (bank, sh) in pre_snap.shadows.iter().enumerate() {
            save_shadow_backup(backup_dir, bank as u8, sh, sess.sink)?;
        }
        let _ = sess.read_shadow(0)?;
        let (em, ep, sh_st) = sess.erase_block(0, 1, UNLOCK_BLK0_TOKEN)?;
        sess.log(format!("  ERASE_BLOCK(0): main={em}, par={ep}, shadow_st={sh_st}"));
        let post_sh0 = sess.read_shadow(0)?;
        ensure!(&post_sh0[..] == &pre_snap.shadows[0][..], "Block 0 post-erase shadow mismatch!");

        let (pp, pm) = prog_block_seq_progress(
            sess,
            0,
            &stock_blk0,
            UNLOCK_BLK0_TOKEN,
            Some((&mut prog_done, total_prog)),
        )?;
        let exp_b0_perr = expected_blk0_perr(&stock_blk0);
        let (got_crc, perr) = sess.crc_block(0)?;
        sess.log(format!(
            "  Restored stock Block 0 (par={pp}, main={pm}); CRC_BLOCK(0)=0x{got_crc:08X} (exp=0x{exp_stock_b0_crc:08X}, perr={perr}, exp={exp_b0_perr})."
        ));
        ensure!(got_crc == exp_stock_b0_crc && perr == exp_b0_perr, "Stock Block 0 verify FAILED!");
        post_exp[0] = BlockExpect::Exact { crc: exp_stock_b0_crc, perr: exp_b0_perr };
    } else {
        sess.log("Delete Bootloader: confirmed RBL3 present (Block 0 is already unhooked, no boot hook to remove).".into());
    }

    sess.log(format!(
        "Delete Bootloader: chaining to Layer 1 in SRAM via 0x0E CHAIN_SRAM to wipe block {stl_blk} back to 100% 0xFF..."
    ));
    sess.chain_to_layer1(kline_only)?;
    let (em, ep, _) = sess.erase_block(stl_blk, 0, UNLOCK_SELF_TOKEN)?;
    sess.log(format!("  ERASE_BLOCK({stl_blk}): main={em}, par={ep}; verifying all blocks & shadow rows..."));
    verify_flash_integrity(sess, "Post-delete full verification", &pre_snap, &post_exp, false)?;
    (sess.sink)(Event::Progress { done: total_prog, total: total_prog });
    sess.log("Delete Bootloader COMPLETE: Bootloader removed (hook removed if present, application firmware untouched), all blocks & shadow rows verified!".into());
    Ok(())
}

/// Ignition-aware `Delete Bootloader` workflow (supports hooked AND unhooked modules across
/// Gauge.S bench relay, Gauge.S on-car, and K+DCAN cable).
#[allow(clippy::too_many_arguments)]
pub fn sbl_uninstall_auto_op(
    br: &mut Bridge,
    backup_dir: &Path,
    off_ms: u64,
    threshold_mv: u16,
    auto_ign: bool,
    kline_only: bool,
    sink: Sink,
) -> Result<()> {
    let mut sess = match connect_rbl_or_ram_jump(
        br, auto_ign, off_ms, threshold_mv, 40, 4, kline_only, sink,
    )? {
        Some(s) => s,
        None => return Ok(()),
    };
    sbl_uninstall_on_session(&mut sess, backup_dir, kline_only)?;
    sess.close();
    Ok(())
}

/// Read-only CMFR shadow-row dumper (`dump-shadow`, zero flash writes).
///
/// Entry behavior:
/// - Default (`skip_rbl_knock = false`): tries the 9600-baud Layer 2 boot-hook knock first; if no
///   hook answers, enters OEM mfg mode and either jumps to an unhooked Layer 2 RBL or bootstraps
///   the transient SRAM SBL (works on 100% stock modules with no bootloader installed too).
/// - With `--no-rbl` (`skip_rbl_knock = true`): skips the RBL knock and enters OEM mfg mode directly
///   (saves one ignition cycle on stock or unhooked modules).
///
/// Automatically checks `flash_size` (`256 KB` -> 1 CMFR bank: Bank 0; `512 KB` -> 2 CMFR banks:
/// Bank 0 + Bank 1), reads each bank's shadow row twice back-to-back to verify 512/512 B
/// consistency, and writes `shadow_bank<N>.bin` into `out_dir`.
///
/// Output file format (`shadow_bank0.bin`, and `shadow_bank1.bin` on 512 KB parts — 512 bytes each):
/// - `0x000..0x0FF` (256 B): CMFR main shadow row (`SIE=1` read at `0x000000` for Bank 0,
///   `0x040000` for Bank 1; erased bytes read `0xFF`).
/// - `0x100..0x1FF` (256 B): CMFR parity shadow row (`128 ×` big-endian `u16` from `SIE=1` read at
///   `0x100000` for Bank 0, `0x140000` for Bank 1; bit 0 is the stored parity bit where `1` = erased
///   and `0` = programmed).
/// This matches the exact 512 B format written by automatic backups and consumed by `prog_shadow`.
#[allow(clippy::too_many_arguments)]
pub fn sbl_dump_shadow_op(
    br: &mut Bridge,
    out_dir: &Path,
    off_ms: u64,
    threshold_mv: u16,
    auto_ign: bool,
    kline_only: bool,
    skip_rbl_knock: bool,
    allow_stage0: bool,
    sink: Sink,
) -> Result<()> {
    let knock_nonce = if skip_rbl_knock {
        sink(Event::Log(
            "dump-shadow (--no-rbl): skipping RBL knock and entering OEM manufacturing mode directly..."
                .into(),
        ));
        None
    } else {
        let n = probe_knock_nonce_auto(br, auto_ign, off_ms, threshold_mv, true, sink)?;
        if n.is_none() {
            if ops::cancel_requested() {
                return Ok(());
            }
            log_no_hook_entering_mfg(br, auto_ign, "dump CMFR shadow rows via SRAM SBL", sink);
        }
        n
    };

    let mut sess = if let Some(nonce) = knock_nonce {
        complete_knock_handshake(br, nonce, 9600, kline_only, sink)?
    } else {
        br.can_close().ok();
        if ops::mfg_enter(br, off_ms, threshold_mv, 40, 4, b'0', 4800, 1, auto_ign, sink)?.is_none() {
            if !auto_ign && !br.kind().is_cable() {
                br.relay_set(false).ok();
                sink(Event::Ign(false));
            }
            if ops::cancel_requested() {
                return Ok(());
            }
            anyhow::bail!("dump-shadow: could not enter OEM manufacturing mode.");
        }
        std::thread::sleep(Duration::from_millis(200));
        let flash_size = ops::detect_flash_top(br, "dump-shadow auto-size", sink);
        ensure!(
            flash_size == 262_144 || flash_size == 524_288,
            "dump-shadow: unsupported flash size {} KB (expected 256 KB or 512 KB CMFR module)",
            flash_size / 1024
        );
        if has_rbl3_on_live_mfg(br, flash_size) {
            jump_to_rbl_on_live_mfg(br, flash_size, kline_only, sink)?
        } else {
            sink(Event::Log(
                "dump-shadow: no Recovery Bootloader installed — launching transient SRAM SBL (read-only, zero flash writes)...".into(),
            ));
            SblSession::connect_transient_on_live_mfg(br, flash_size, kline_only, allow_stage0, sink)?
        }
    };

    let num_banks = (sess.flash_size >> 18).max(1) as u8;
    sess.log(format!(
        "dump-shadow: detected {} KB flash -> {num_banks} CMFR bank(s) ({}). Reading each 512 B shadow row x 2...",
        sess.flash_size / 1024,
        if num_banks > 1 { "Bank 0 + Bank 1" } else { "Bank 0" }
    ));

    fs::create_dir_all(out_dir)
        .with_context(|| format!("create output directory {}", out_dir.display()))?;

    for bank in 0..num_banks {
        let sh_a = sess.read_shadow(bank)?;
        let sh_b = sess.read_shadow(bank)?;
        ensure!(
            sh_a == sh_b,
            "dump-shadow FAIL: Bank {bank} shadow row inconsistent across back-to-back READ_SHADOW!"
        );
        let out_path = out_dir.join(format!("shadow_bank{bank}.bin"));
        fs::write(&out_path, &sh_a)
            .with_context(|| format!("write {}", out_path.display()))?;

        let non_ff_main = sh_a[..256].iter().filter(|&&b| b != 0xFF).count();
        let non_erased_par = sh_a[256..512]
            .chunks_exact(2)
            .filter(|c| (u16::from_be_bytes([c[0], c[1]]) & 1) == 0)
            .count();
        sess.log(format!(
            "  Shadow Bank {bank}: 512/512 B verified -> {} (sha256={}, main_programmed={non_ff_main}/256 B, parity_0={non_erased_par}/128 hw)",
            out_path.display(),
            sha256_hex(&sh_a)
        ));
        for row in 0..16usize {
            let off = row * 16;
            let chunk = &sh_a[off..off + 16];
            if chunk.iter().any(|&b| b != 0xFF) {
                sess.log(format!("    main +0x{off:02X}: {}", ops::hexs(chunk)));
            }
        }
    }

    sess.log(format!(
        "dump-shadow COMPLETE: saved {num_banks} shadow row file(s) to {} (zero flash writes).",
        out_dir.display()
    ));
    sess.close();
    Ok(())
}

/// CSV header written by `sbl_endurance_test_op`. Every completed (or failed) P/E cycle appends
/// one flushed row, and re-running against an existing CSV auto-resumes from `last_cycle + 1`.
pub const ENDURANCE_CSV_HEADER: &str = "cycle,timestamp_unix_s,elapsed_s,block,pattern,vbat_mv,erase_main_pulses,erase_par_pulses,erase_ms,check_ff_ok,prog_par_pulses,prog_main_pulses,max_chunk_par_pulses,max_chunk_main_pulses,max_chunk_offset,prog_ms,crc_expected,crc_actual,crc_ok,perr,cycle_total_ms,kicks,fault_pc,status,fail_offset";

/// Inspect an existing endurance CSV (if any) and return `(next_cycle, needs_header)`.
/// If the file does not exist or is empty, returns `(1, true)`.
fn endurance_csv_next_cycle(path: &Path) -> Result<(u32, bool)> {
    if !path.exists() {
        return Ok((1, true));
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("read existing endurance CSV {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok((1, true));
    }
    let mut last_cycle = 0u32;
    for line in text.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(first) = trimmed.split(',').next() {
            if let Ok(c) = first.trim().parse::<u32>() {
                last_cycle = last_cycle.max(c);
            }
        }
    }
    Ok((last_cycle + 1, false))
}

/// Build the 512 B repeating chunk and 32 KB block IEEE CRC32 for a 16-bit big-endian pattern word.
/// Alternating `0x0001` (odd cycles) and `0x0002` (even cycles) programs 15/16 main bits per word
/// (93.75% per cycle, 100% every 2 cycles) and 100% of odd-parity bits (every word has popcount 1,
/// so CMFR odd parity = 0 -> programmed every single cycle!).
fn endurance_pattern_chunk(pattern_word: u16) -> ([u8; SBL_BUF_SIZE], u32, u32) {
    let be = pattern_word.to_be_bytes();
    let mut chunk = [0u8; SBL_BUF_SIZE];
    for pair in chunk.chunks_exact_mut(2) {
        pair[0] = be[0];
        pair[1] = be[1];
    }
    let chunk_crc = ieee_crc32(&chunk);
    let mut full_blk = Vec::with_capacity(32768);
    for _ in 0..(32768 / SBL_BUF_SIZE) {
        full_blk.extend_from_slice(&chunk);
    }
    let block_crc = ieee_crc32(&full_blk);
    (chunk, chunk_crc, block_crc)
}

fn sanitize_csv_status(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ',' | '\r' | '\n' => ';',
            _ => c,
        })
        .collect()
}

/// Bench-only CMFR flash endurance stress test on a single non-critical 32 KB block.
///
/// Repeatedly erases `block` (`ERASE_BLOCK` + `CHECK_FF`), programs all 32 KB (`64 × 512 B`)
/// with alternating `0x0001` / `0x0002` words (15/16 main bits + 100% parity bits programmed per
/// cycle; 100% of all main + parity cells exercised every 2 cycles), verifies full-block IEEE CRC32
/// and hardware parity errors (`CRC_BLOCK`), and appends a flushed telemetry row to `csv_path`.
///
/// Hard-refuses Block `0` and Block `8` (shadow rows), the RBL home block (`num_blocks - 2`),
/// and the last block (`num_blocks - 1`, `PROT`/`PMNL`).
#[allow(clippy::too_many_arguments)]
pub fn sbl_endurance_test_op(
    br: &mut Bridge,
    block: u8,
    cycles: u32,
    csv_path: &Path,
    off_ms: u64,
    threshold_mv: u16,
    auto_ign: bool,
    kline_only: bool,
    skip_rbl_knock: bool,
    allow_stage0: bool,
    continue_on_error: bool,
    sink: Sink,
) -> Result<()> {
    use std::io::Write;

    ensure!(cycles > 0, "sbl-endurance-test: --cycles must be >= 1");
    ensure!(
        (block & 7) != 0,
        "sbl-endurance-test: refusing Block {block} (Bank {} shadow-row block 0/8 is protected)",
        block >> 3
    );

    let (start_cycle, needs_header) = endurance_csv_next_cycle(csv_path)?;
    if let Some(parent) = csv_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create CSV directory {}", parent.display()))?;
        }
    }

    let knock_nonce = if skip_rbl_knock {
        sink(Event::Log(
            "sbl-endurance-test (--no-rbl): skipping RBL knock and entering OEM manufacturing mode directly..."
                .into(),
        ));
        None
    } else {
        let n = probe_knock_nonce_auto(br, auto_ign, off_ms, threshold_mv, true, sink)?;
        if n.is_none() {
            if ops::cancel_requested() {
                return Ok(());
            }
            log_no_hook_entering_mfg(br, auto_ign, "run CMFR endurance stress test via SRAM SBL", sink);
        }
        n
    };

    let mut sess = if let Some(nonce) = knock_nonce {
        complete_knock_handshake(br, nonce, 9600, kline_only, sink)?
    } else {
        br.can_close().ok();
        if ops::mfg_enter(br, off_ms, threshold_mv, 40, 4, b'0', 4800, 1, auto_ign, sink)?.is_none() {
            if !auto_ign && !br.kind().is_cable() {
                br.relay_set(false).ok();
                sink(Event::Ign(false));
            }
            if ops::cancel_requested() {
                return Ok(());
            }
            anyhow::bail!("sbl-endurance-test: could not enter OEM manufacturing mode.");
        }
        std::thread::sleep(Duration::from_millis(200));
        let flash_size = ops::detect_flash_top(br, "sbl-endurance-test auto-size", sink);
        ensure!(
            flash_size == 262_144 || flash_size == 524_288,
            "sbl-endurance-test: unsupported flash size {} KB (expected 256 KB or 512 KB CMFR module)",
            flash_size / 1024
        );
        if has_rbl3_on_live_mfg(br, flash_size) {
            jump_to_rbl_on_live_mfg(br, flash_size, kline_only, sink)?
        } else {
            sink(Event::Log(
                "sbl-endurance-test: launching transient SRAM SBL...".into(),
            ));
            SblSession::connect_transient_on_live_mfg(br, flash_size, kline_only, allow_stage0, sink)?
        }
    };

    let flash_kb = sess.flash_size / 1024;
    let num_blocks = (sess.flash_size >> 15) as u8;
    let stl_blk = num_blocks - 2;
    let last_blk = num_blocks - 1;
    if block >= num_blocks || block == stl_blk || block == last_blk {
        sess.close();
        anyhow::bail!(
            "sbl-endurance-test: refusing Block {block} on {flash_kb} KB module (valid stress-test blocks: 1..{} excluding 0, 8, {stl_blk} [RBL], {last_blk} [PROT])",
            num_blocks - 1
        );
    }

    let mut csv_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(csv_path)
        .with_context(|| format!("open endurance CSV {}", csv_path.display()))?;
    if needs_header {
        writeln!(csv_file, "{ENDURANCE_CSV_HEADER}")?;
        csv_file.flush()?;
    }

    let pat_odd = endurance_pattern_chunk(0x0001);
    let pat_even = endurance_pattern_chunk(0x0002);
    let block_base = (block as u32) << 15;
    let end_cycle = start_cycle + cycles - 1;

    sess.log(format!(
        "sbl-endurance-test: Block {block} (0x{block_base:06X}..0x{:06X}), {} KB flash, {} KB SRAM, {:?}, cycles {start_cycle}..={end_cycle} -> {}",
        block_base + 0x7FFF,
        sess.flash_size / 1024,
        sess.sram_size / 1024,
        sess.transport,
        csv_path.display()
    ));

    let run_t0 = Instant::now();
    let mut ok_count = 0u32;
    let mut fail_count = 0u32;
    let mut first_err: Option<anyhow::Error> = None;

    for cycle in start_cycle..=end_cycle {
        if ops::cancel_requested() {
            sess.log(format!("sbl-endurance-test: cancelled before cycle {cycle}."));
            break;
        }

        let cyc_t0 = Instant::now();
        let unix_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let elapsed_s = run_t0.elapsed().as_secs_f64();

        let (pat_word, (chunk, chunk_crc, exp_block_crc)) = if (cycle & 1) == 1 {
            (0x0001u16, &pat_odd)
        } else {
            (0x0002u16, &pat_even)
        };

        let vbat_mv: u16 = if !sess.br.kind().is_cable() {
            sess.br
                .read_12v_in()
                .or_else(|_| sess.br.adc_read())
                .unwrap_or(0)
        } else {
            0
        };

        let mut erase_main_pulses: u16 = 0;
        let mut erase_par_pulses: u16 = 0;
        let erase_ms: u128;
        let mut check_ff_ok: u8 = 0;
        let mut prog_par_pulses: u32 = 0;
        let mut prog_main_pulses: u32 = 0;
        let mut max_chunk_par: u16 = 0;
        let mut max_chunk_main: u16 = 0;
        let mut max_chunk_off: u32 = 0;
        let mut prog_ms: u128 = 0;
        let mut crc_actual: u32 = 0;
        let mut crc_ok: u8 = 0;
        let mut perr: u32 = 0;
        let mut status = "OK".to_string();
        let mut fail_offset = String::new();
        let mut cyc_err: Option<anyhow::Error> = None;

        // 1) Erase full 32 KB block (main + parity arrays)
        let t_er = Instant::now();
        match sess.erase_block(block, 0, 0) {
            Ok((pm, pp, _sh)) => {
                erase_main_pulses = pm;
                erase_par_pulses = pp;
                erase_ms = t_er.elapsed().as_millis();
            }
            Err(e) => {
                erase_ms = t_er.elapsed().as_millis();
                status = sanitize_csv_status(&format!("ERASE_ERR: {e}"));
                cyc_err = Some(e);
            }
        }

        // 2) Verify all 32 KB main + parity bits are erased (CHECK_FF returns 0xFFFFFFFF if clean)
        if cyc_err.is_none() {
            match sess.check_ff(block) {
                Ok(0xFFFF_FFFF) => {
                    check_ff_ok = 1;
                }
                Ok(off) => {
                    fail_offset = format!("0x{off:04X}");
                    let msg = format!("CHECK_FF non-FF at +0x{off:04X}");
                    status = sanitize_csv_status(&msg);
                    cyc_err = Some(anyhow!("{msg}"));
                }
                Err(e) => {
                    status = sanitize_csv_status(&format!("CHECK_FF_ERR: {e}"));
                    cyc_err = Some(e);
                }
            }
        }

        // 3) Program 64 × 512 B chunks (load staging buffer once; prog_buf re-verifies CRC32 every call)
        if cyc_err.is_none() {
            let t_pr = Instant::now();
            match sess.load_buf(0, chunk) {
                Ok(got_crc) if got_crc == *chunk_crc => {
                    let mut best_score = 0u32;
                    for chunk_idx in 0u32..(32768 / SBL_BUF_SIZE as u32) {
                        let off = chunk_idx * (SBL_BUF_SIZE as u32);
                        let addr = block_base + off;
                        match sess.prog_buf(addr, SBL_BUF_SIZE as u16, *chunk_crc, 0) {
                            Ok((pp, pm)) => {
                                prog_par_pulses += pp as u32;
                                prog_main_pulses += pm as u32;
                                if pp > max_chunk_par {
                                    max_chunk_par = pp;
                                }
                                if pm > max_chunk_main {
                                    max_chunk_main = pm;
                                }
                                let score = (pm as u32) + (pp as u32);
                                if score > best_score {
                                    best_score = score;
                                    max_chunk_off = off;
                                }
                            }
                            Err(e) => {
                                fail_offset = format!("0x{off:04X}");
                                status = sanitize_csv_status(&format!("PROG_ERR: {e}"));
                                cyc_err = Some(e);
                                break;
                            }
                        }
                    }
                }
                Ok(got_crc) => {
                    let msg = format!("LOAD_BUF CRC mismatch (got 0x{got_crc:08X}, exp 0x{chunk_crc:08X})");
                    status = sanitize_csv_status(&msg);
                    cyc_err = Some(anyhow!("{msg}"));
                }
                Err(e) => {
                    status = sanitize_csv_status(&format!("LOAD_BUF_ERR: {e}"));
                    cyc_err = Some(e);
                }
            }
            prog_ms = t_pr.elapsed().as_millis();
        }

        // 4) Full-block IEEE CRC32 + hardware parity error check
        if cyc_err.is_none() {
            match sess.crc_block(block) {
                Ok((crc, p)) => {
                    crc_actual = crc;
                    perr = p;
                    if crc == *exp_block_crc && p == 0 {
                        crc_ok = 1;
                    } else {
                        let msg = format!(
                            "VERIFY_FAIL: crc=0x{crc:08X} (exp 0x{exp_block_crc:08X}), perr={p}"
                        );
                        status = sanitize_csv_status(&msg);
                        cyc_err = Some(anyhow!("{msg}"));
                    }
                }
                Err(e) => {
                    status = sanitize_csv_status(&format!("CRC_ERR: {e}"));
                    cyc_err = Some(e);
                }
            }
        }

        // 5) Best-effort PING to capture Safety ASIC kicks + fault_pc (also confirms link is alive)
        let ping_res = sess.ping_once(Duration::from_millis(500));
        let (kicks, fault_pc, link_alive) = match ping_res {
            Ok(p) => (p.asic_kicks, p.fault_pc, true),
            Err(_) => (0, 0, false),
        };
        let cycle_total_ms = cyc_t0.elapsed().as_millis();

        writeln!(
            csv_file,
            "{cycle},{unix_s:.3},{elapsed_s:.3},{block},0x{pat_word:04X},{vbat_mv},{erase_main_pulses},{erase_par_pulses},{erase_ms},{check_ff_ok},{prog_par_pulses},{prog_main_pulses},{max_chunk_par},{max_chunk_main},0x{max_chunk_off:04X},{prog_ms},0x{exp_block_crc:08X},0x{crc_actual:08X},{crc_ok},{perr},{cycle_total_ms},{kicks},0x{fault_pc:08X},{status},{fail_offset}"
        )?;
        csv_file.flush()?;

        if let Some(e) = cyc_err {
            fail_count += 1;
            sess.log(format!(
                "  [cycle {cycle}/{end_cycle}] FAIL pat=0x{pat_word:04X} vbat={vbat_mv}mV er={erase_main_pulses}m/{erase_par_pulses}p({erase_ms}ms) pr={prog_main_pulses}m/{prog_par_pulses}p({prog_ms}ms) perr={perr} status={status} off={fail_offset}"
            ));
            if first_err.is_none() {
                first_err = Some(anyhow!("cycle {cycle} failed: {e}"));
            }
            if !continue_on_error || !link_alive {
                if !link_alive {
                    sess.log("  SBL link lost (PING failed) — stopping endurance test.".into());
                }
                break;
            }
        } else {
            ok_count += 1;
            sess.log(format!(
                "  [cycle {cycle}/{end_cycle}] OK pat=0x{pat_word:04X} vbat={vbat_mv}mV er={erase_main_pulses}m/{erase_par_pulses}p({erase_ms}ms) pr={prog_main_pulses}m/{prog_par_pulses}p [max {max_chunk_main}m/{max_chunk_par}p @+0x{max_chunk_off:04X}] ({prog_ms}ms) perr={perr} total={cycle_total_ms}ms"
            ));
        }
    }

    sess.log(format!(
        "sbl-endurance-test DONE: ok={ok_count}, fail={fail_count}, elapsed={:.1}s, retries=[{}], csv={}",
        run_t0.elapsed().as_secs_f64(),
        sess.stats.summary(),
        csv_path.display()
    ));
    sess.close();

    if let Some(err) = first_err {
        if !continue_on_error {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbl_assemblies_compile_and_fit() {
        let hv = masm::assemble(RBL_HV_KERN_ASM).expect("RBL_HV_KERN_ASM must assemble");
        let fl = masm::assemble(RBL_FLASH_ASM).expect("RBL_FLASH_ASM must assemble");
        eprintln!("RBL_HV_KERN_ASM: {} B (<= {RBL_HV_KERN_MAX} B)", hv.len());
        eprintln!("RBL_FLASH_ASM:   {} B", fl.len());
        assert!(hv.len() <= RBL_HV_KERN_MAX);
        // Verify rbl_pc offset == 0x22 (bsr @ 0x20 -> r15 = sbl_base + 0x22 -> subi 32; subi 2)
        // Entry at 0x20 is `bsr rbl_pc` (0xFF00 -> disp 0, i.e. 0xF800)
        assert_eq!(&fl[0x20..0x22], &[0xF8, 0x00], "bsr rbl_pc must sit at +0x20");

        let cfg = RblConfig::from_detected(0x0004_0000, 0x1000, 0x007F_FC80);
        let img = build_rbl_image(cfg).expect("build_rbl_image must succeed");
        eprintln!("Full Layer 2 RBL image: {} B (<= 32768 B, {} pages)", img.len(), img.len() / 64);
        assert!(img.len() <= RBL_IMAGE_MAX);
        assert_eq!(img.len() & 63, 0);
        assert_eq!(u32::from_be_bytes([img[4], img[5], img[6], img[7]]), RBL_HEADER_MAGIC);
        assert_eq!(u32::from_be_bytes([img[8], img[9], img[10], img[11]]), 0x0003_0000);
        let body = sbl::stage1_body_bytes().expect("stage1_body_bytes must succeed");
        assert_eq!(body.len(), SBL_BUF_SIZE);
        assert_eq!(&body[0..2], &[0x33, 0x60]);
        let jstub = masm::assemble(RBL_JUMP_STUB_ASM).expect("RBL_JUMP_STUB_ASM must assemble");
        assert!(jstub.len() <= 128, "RBL_JUMP_STUB_ASM unexpectedly large ({} B)", jstub.len());
    }

    #[test]
    fn knock_crc8_and_handshake_vectors() {
        let req = build_knock_req();
        // Must match hardcoded `movi r3, 0x3E` in RBL_FLASH_ASM rkb_8!
        assert_eq!(req[8], 0x3E, "KNOCK_REQ CRC-8 must match RBL_FLASH_ASM rkb_8 constant!");
        let ch = [b'B', b'L', b'O', b'K', 0x3C, crc8_atm(&[b'B', b'L', b'O', b'K', 0x3C])];
        assert_eq!(parse_knock_challenge(&ch), Some(0x3C));
        let cf = build_knock_confirm(0x3C);
        assert_eq!(cf[2], 0x3C ^ 0xA5);
        assert_eq!(cf[3], crc8_atm(&cf[0..3]));
        let rdy = [b'R', b'D', b'Y', 0x03, 0x00, crc8_atm(&[b'R', b'D', b'Y', 0x03, 0x00])];
        assert_eq!(parse_knock_ready(&rdy), Some(0x0300));
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn block0_patch_and_unpatch_roundtrip_on_real_dumps() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
        for (rel, flash_size, exp_misr) in [
            ("projects/862.3_r50_mini_mk60_full_dump.bin", 0x0004_0000u32, 0x1EC0_2D22u32),
            ("projects/817.3_e46_m3_zcp_mk60_full_dump.bin", 0x0008_0000u32, 0x854B_0007u32),
        ] {
            let p = root.join(rel);
            if !p.exists() {
                continue;
            }
            let rom = fs::read(&p).unwrap();
            let blk0 = &rom[0..32768];
            assert_eq!(misr_range(blk0, 0, 0x2F8), exp_misr);
            let sbl_base = flash_size - 0x0001_0000;
            let hooked = patch_block0(blk0, sbl_base, flash_size).unwrap();
            assert_eq!(u32::from_be_bytes([hooked[0], hooked[1], hooked[2], hooked[3]]), sbl_base);
            assert_eq!(
                misr_range(&hooked, 0, 0x2F8),
                u32::from_be_bytes([hooked[0x2F8], hooked[0x2F9], hooked[0x2FA], hooked[0x2FB]])
            );
            // Re-patching an already-hooked Block 0 must be idempotent!
            let hooked2 = patch_block0(&hooked, sbl_base, flash_size).unwrap();
            assert_eq!(hooked, hooked2);
            // Unpatching must restore bit-for-bit identical stock Block 0!
            let restored = unpatch_block0(&hooked).unwrap();
            assert_eq!(restored, blk0);

            // Offline validate_flash_image must accept valid stock & hooked images, and refuse bad size / non-FF stl block!
            let (sz, target) = validate_flash_image(&rom).unwrap();
            assert_eq!(sz, flash_size);
            assert_eq!(&target[0..32768], &hooked[..]);
            assert!(validate_flash_image(&rom[..1024]).is_err());
            let mut bad_stl = rom.clone();
            bad_stl[sbl_base as usize] = 0x42;
            assert!(validate_flash_image(&bad_stl).is_err());
        }
    }

    #[test]
    fn misr_verify_and_fix_works_across_all_mk60_variants() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
        let dumps = [
            "projects/811.3_e46_non_m_mk60_full_dump.bin",
            "projects/813.3.bin",
            "projects/817.3_e46_m3_zcp_mk60_full_dump.bin",
            "projects/818.3_e46_m3_mk60_full_dump.bin",
            "projects/820.3_e46_non_m_mk60_full_dump.bin",
            "projects/862.3_r50_mini_mk60_full_dump.bin",
            "projects/870.3_r50_mini_mk60_full_dump.bin",
            "projects/872.3_r50_mini_mk60.bin",
        ];
        for rel in dumps {
            let p = root.join(rel);
            if !p.exists() {
                continue;
            }
            let orig = fs::read(&p).unwrap();
            // 1) Stock dump must verify 100% OK with zero changes.
            let mut copy = orig.clone();
            let rep = verify_and_fix_misr(&mut copy).unwrap();
            assert!(rep.all_ok(), "{rel}: expected all MISR ranges OK, got {rep:?}");
            assert_eq!(copy, orig, "{rel}: clean verify should not modify bytes");

            // 2) Corrupt one byte inside Range-1 (0x000..0x2F7) and one byte inside last Range-2,
            //    verify verify_and_fix_misr detects both mismatches and fixes them cleanly!
            let mut bad = orig.clone();
            bad[0x010] ^= 0x01;
            let last_start = rep.ranges.last().unwrap().start as usize;
            bad[last_start + 8] ^= 0x80;
            let rep_fix = verify_and_fix_misr(&mut bad).unwrap();
            assert_eq!(rep_fix.mismatched_count(), 2, "{rel}: expected 2 mismatches");
            // Second pass must now report 100% OK!
            let rep_recheck = verify_and_fix_misr(&mut bad).unwrap();
            assert!(rep_recheck.all_ok(), "{rel}: expected all OK after fix, got {rep_recheck:?}");
        }
    }

    #[test]
    fn validate_flash_image_rejects_bad_vec0_and_corrupt_images() {
        // Synthesize a minimal valid 256 KB MK60 image (so this test runs even without dumps on disk).
        let make_valid_256k = || -> Vec<u8> {
            let mut img = vec![0xFFu8; 262_144];
            let entry: u32 = 0x0000_8990;
            img[0..4].copy_from_slice(&entry.to_be_bytes());
            img[0x200..0x204].copy_from_slice(b"LOCK");
            // Non-blank entry instruction word at orig_vec0
            img[entry as usize..entry as usize + 4].copy_from_slice(&0x6001_00CFu32.to_be_bytes());
            // Minimal exclusive-end MISR table at 0x001000: range 0 [0, 0x2F8), range 1 [0x300, 0x10000)
            img[0x1000..0x1004].copy_from_slice(&0u32.to_be_bytes());
            img[0x1004..0x1008].copy_from_slice(&0x02F8u32.to_be_bytes());
            img[0x1008..0x100C].copy_from_slice(&0x0300u32.to_be_bytes());
            img[0x100C..0x1010].copy_from_slice(&0x10000u32.to_be_bytes());
            for i in 2..10usize {
                let off = 0x1000 + i * 8;
                img[off..off + 4].copy_from_slice(&0u32.to_be_bytes());
                img[off + 4..off + 8].copy_from_slice(&8u32.to_be_bytes());
            }
            verify_and_fix_misr(&mut img).unwrap();
            img
        };

        let base = make_valid_256k();
        let (sz, hooked) = validate_flash_image(&base).expect("valid synthetic image must pass");
        assert_eq!(sz, 262_144);
        // Hooked output ALWAYS pins vec[0] = sbl_base (0x00030000) and stores orig_vec0 in SblMeta.
        assert_eq!(read_u32_be(&hooked, 0), 0x0003_0000);
        // Re-validating an already-hooked image must also succeed idempotently.
        let (_, hooked2) = validate_flash_image(&hooked).expect("already-hooked image must pass");
        assert_eq!(hooked2, hooked);

        // 1) Bad file sizes
        assert!(validate_flash_image(&base[..131_072]).is_err());
        assert!(validate_flash_image(&base[..262_143]).is_err());

        // 2) Bootloader home block collision (Block 6 @ 0x030000)
        let mut bad_stl = base.clone();
        bad_stl[0x030000] = 0x54;
        assert!(validate_flash_image(&bad_stl).is_err());

        // 3) Missing "LOCK" marker (even if Range-1 MISR is recomputed)
        let mut no_lock = base.clone();
        no_lock[0x200..0x204].copy_from_slice(b"NOPE");
        verify_and_fix_misr(&mut no_lock).unwrap();
        assert!(validate_flash_image(&no_lock).is_err());

        // 4) Invalid Range-1 MISR (0x002F8)
        let mut bad_r1 = base.clone();
        bad_r1[0x2F8] ^= 0x01;
        assert!(validate_flash_image(&bad_r1).is_err());

        // 5) Invalid Range-2 MISR (byte flipped in Block 1 without fixing checksum)
        let mut bad_r2 = base.clone();
        bad_r2[0x8000] ^= 0x01;
        assert!(validate_flash_image(&bad_r2).is_err());

        // 6) Invalid vec[0] values (even with valid recomputed Range-1 MISR!)
        for bad_vec0 in [
            0x0000_0000u32, // zero
            0xFFFF_FFFF,    // erased
            0x0000_0100,    // inside vector table (< 0x300)
            0x0003_0000,    // inside bootloader block (>= sbl_base)
            0x0004_0000,    // outside 256 KB flash
            0x0000_8991,    // unaligned (odd PC)
        ] {
            let mut img = base.clone();
            img[0..4].copy_from_slice(&bad_vec0.to_be_bytes());
            let m1 = misr_range(&img, 0, 0x2F8);
            img[0x2F8..0x2FC].copy_from_slice(&m1.to_be_bytes());
            assert!(
                validate_flash_image(&img).is_err(),
                "vec[0]=0x{bad_vec0:08X} should have been rejected"
            );
        }

        // 7) Blank (0xFFFFFFFF) or zeroed (0x00000000) code at orig_vec0 (even with valid MISR!)
        for bad_code in [0xFFFF_FFFFu32, 0x0000_0000u32] {
            let mut img = base.clone();
            img[0x8990..0x8994].copy_from_slice(&bad_code.to_be_bytes());
            verify_and_fix_misr(&mut img).unwrap();
            assert!(
                validate_flash_image(&img).is_err(),
                "*(u32*)orig_vec0=0x{bad_code:08X} should have been rejected"
            );
        }
    }

    #[test]
    fn endurance_pattern_and_csv_resume_helpers() {
        let (c1, crc1, blk1) = endurance_pattern_chunk(0x0001);
        let (c2, crc2, blk2) = endurance_pattern_chunk(0x0002);
        assert_eq!(c1.len(), SBL_BUF_SIZE);
        assert_eq!(&c1[0..4], &[0x00, 0x01, 0x00, 0x01]);
        assert_eq!(&c2[0..4], &[0x00, 0x02, 0x00, 0x02]);
        assert_ne!(crc1, crc2);
        assert_ne!(blk1, blk2);
        // Every 16-bit word in both patterns has odd popcount (1), so odd parity = 0 (programmed!)
        for w in [0x0001u16, 0x0002u16] {
            assert_eq!(w.count_ones(), 1);
        }
        // Combining two cycles covers 100% of all 16 bit positions (0x0001 & 0x0002 == 0).
        assert_eq!(0x0001u16 & 0x0002u16, 0);

        assert_eq!(sanitize_csv_status("a,b\nc\rd"), "a;b;c;d");

        let tmp = std::env::temp_dir().join(format!(
            "mk60_endurance_test_{}.csv",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        assert_eq!(endurance_csv_next_cycle(&tmp).unwrap(), (1, true));
        fs::write(&tmp, format!("{ENDURANCE_CSV_HEADER}\n1,0.0,0.0,5,0x0001\n42,1.0,1.0,5,0x0002\n"))
            .unwrap();
        assert_eq!(endurance_csv_next_cycle(&tmp).unwrap(), (43, false));
        let _ = fs::remove_file(&tmp);
    }
}
