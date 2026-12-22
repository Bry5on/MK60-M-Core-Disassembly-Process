//! KWP2000 over K-line (BMW-FAST) + the SecurityAccess seed->key transforms.
//! Verified against the 7846816A disassembly (FUN_000b1468) and the INPA trace.
//!
//! **Wire format (confirmed on the E46 MK60 bench, 2026-11-11):** 9600 **8E1** (even parity), and the
//! frame checksum is **XOR** of all preceding bytes - e.g. the read request `B8 29 F1 02 21 06 45`
//! (0x45 = B8^29^F1^02^21^06) got a valid `61 06 ...` reply. The old ADDITIVE checksum (from an INPA
//! trace) does NOT work and has been removed; parity is fixed at 8E1 in the firmware. This matches the
//! handmade0octopus/ds2 library (MIT) `forceKwp` path (src/DS2.cpp: `checksum ^= data[i]`).

pub const DSC_ADDR: u8 = 0x29; // target (DSC module)
pub const TESTER: u8 = 0xF1; // source (tester)

/// K-line frame checksum: XOR of every byte before the checksum. Confirmed on the E46 MK60 bench.
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |a, &b| a ^ b)
}

/// BMW-FAST frame: B8 <target> <source> <len> <data...> <checksum>.
pub fn bmw_fast(target: u8, source: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![0xB8, target, source, data.len() as u8];
    f.extend_from_slice(data);
    f.push(checksum(&f));
    f
}
/// A request to the DSC (target 0x29, source 0xF1).
pub fn req(data: &[u8]) -> Vec<u8> {
    bmw_fast(DSC_ADDR, TESTER, data)
}

/// Human-readable name for a KWP2000/UDS negative-response code (the byte after `7F <sid>`).
pub fn nrc_name(nrc: u8) -> &'static str {
    match nrc {
        0x10 => "generalReject",
        0x11 => "serviceNotSupported",
        0x12 => "subFunctionNotSupported",
        0x13 => "wrongLength/invalidFormat",
        0x21 => "busyRepeatRequest",
        0x22 => "conditionsNotCorrect",
        0x23 => "routineNotComplete",
        0x31 => "requestOutOfRange",
        0x33 => "securityAccessDenied",
        0x35 => "invalidKey",
        0x36 => "exceededNumberOfAttempts",
        0x37 => "requiredTimeDelayNotExpired",
        0x78 => "responsePending",
        _ => "?",
    }
}

// ---- SecurityAccess key (FUN_000b1468): key = bitrev16(seed) ^ ror16(seed, subfn+1) ----
pub fn bitrev16(x: u16) -> u16 { x.reverse_bits() }
pub fn ror16(x: u16, n: u32) -> u16 { x.rotate_right(n % 16) }
/// Level 4 (sendKey subfn 0x08 -> rotate by 9).
pub fn key_level4(seed: u16) -> u16 { bitrev16(seed) ^ ror16(seed, 9) }

fn bit(v: u16, n: u32) -> u16 { (v >> n) & 1 }

/// Level 0x7F key (`diag_key_calc_7f`, the "afb10" fold) XOR the per-image constant `c` (from the
/// `1A 94` ident appendix). From security-access.md. `iters` is the fold's loop count - the doc's
/// `for i in 0..7` is ambiguous (7 vs 8); 8 covers all 16 bits and is hardware-validated (`unlock_level_7f`).
pub fn key_calc_7f(seed: u16, c: u16, iters: u32) -> u16 {
    let x = ror16(seed, 3);
    let nx = !x;
    let mut res: u16 = 0;
    for i in 0..iters {
        let a = 15 - i;
        let b = 7 - i;
        if bit(x, i) != bit(x, i + 8) {
            res |= bit(x, a) << b;
            res |= bit(x, b) << a;
        } else {
            res |= bit(nx, a) << a;
            res |= bit(nx, b) << b;
        }
    }
    res ^ c
}

/// Decode a `$1A 0x94` (SW-number / `SW_NR`) response into its software-number string and the two
/// public SecurityAccess constants it carries. The block is `<len> <sw-number string> 90 00 0E
/// <appendix>`; `diag_key_calc_7e`/`diag_key_calc_7f` read their constants out of that appendix. We
/// anchor on the `90 00 0E` marker (not a fixed block offset) so it survives a different SW-string
/// length: relative to the marker start `M`, the `0x7E` constant is bytes `M+4,M+6` and the `0x7F`
/// constant is `M+7,M+8` (matches the documented block offsets 0x11/0x13 and 0x14/0x15). Accepts the
/// raw KWP reply with or without the leading `5A 94` header. Returns `(sw_number, const_7e, const_7f)`,
/// or `None` if the marker/appendix isn't present. The constants are compiled into the flash image
/// (per-firmware, same across units on the same software), not per-unit secrets.
pub fn decode_1a94(resp: &[u8]) -> Option<(String, u16, u16)> {
    // Strip a leading 5A 94 positive-response header if the whole reply was pasted in.
    let block: &[u8] = match resp {
        [0x5A, 0x94, rest @ ..] => rest,
        _ => resp,
    };
    // Find the 90 00 0E appendix marker.
    let m = block.windows(3).position(|w| w == [0x90, 0x00, 0x0E])?;
    let hi7e = *block.get(m + 4)?;
    let lo7e = *block.get(m + 6)?;
    let hi7f = *block.get(m + 7)?;
    let lo7f = *block.get(m + 8)?;
    // SW-number string: length byte at block[0], then that many ASCII bytes (best-effort).
    let sw = match block.first() {
        Some(&len) if (len as usize) < m && block.len() > len as usize => {
            String::from_utf8_lossy(&block[1..=len as usize]).trim_end().to_string()
        }
        _ => String::new(),
    };
    Some((sw, u16::from_be_bytes([hi7e, lo7e]), u16::from_be_bytes([hi7f, lo7f])))
}

// ---- request builders ----
/// Extended diagnostic session (`0x87`) accepted by the MK60 for SecurityAccess (`0x27`) and NVM reads/writes.
pub const SESSION_CCP: u8 = 0x87;

/// StartDiagnosticSession (service 0x10): enter diagnostic `session`. Positive reply = 0x50.
pub fn start_session(session: u8) -> Vec<u8> { req(&[0x10, session]) }
pub fn request_seed_l4() -> Vec<u8> { req(&[0x27, 0x07]) }
pub fn send_key_l4(key: u16) -> Vec<u8> {
    req(&[0x27, 0x08, (key >> 8) as u8, (key & 0xFF) as u8])
}
/// ReadDiagnosticTroubleCodesByStatus (service 0x18): `18 02 FF FF` = all DTCs, status mask `0x02`
/// (both 862.3 `0x01948C` and 817.3 `0x0324A2` strictly require `18 02 FF FF`; `18 00 FF 00` returns
/// `7F 18 12 subFunctionNotSupported`). Positive reply = `0x58 <count> <DTC records...>`.
pub fn read_dtc() -> Vec<u8> { req(&[0x18, 0x02, 0xFF, 0xFF]) }
/// ReadDataByLocalIdentifier (service 0x21): read the data record stored under `lid`.
/// Read-only - no SecurityAccess needed. On the MK60, LID 0x06 = brake pressure, LID 0x46 = custom FW ID.
pub fn read_by_lid(lid: u8) -> Vec<u8> { req(&[0x21, lid]) }

/// ReadMemoryByAddress (service 0x23), BMW logical-NVM form: `23 00 <addrHi> <addrLo> 03 <len>`
/// (format 3 = logical EEPROM, len <= 4). Positive reply = `0x63 <data...>`.
pub fn read_memory(addr: u16, len: u8) -> Vec<u8> {
    req(&[0x23, 0x00, (addr >> 8) as u8, (addr & 0xFF) as u8, 0x03, len])
}

/// TesterPresent (service 0x3E), to keep a diagnostic session alive.
pub fn tester_present() -> Vec<u8> { req(&[0x3E, 0x01]) }

/// WriteMemoryByAddress (service 0x3D), one logical-NVM byte: `3D 00 <addrHi> <addrLo> 03 01 <data>`
/// - mirrors the format-3 `read_memory`. Needs SecurityAccess level 0x7F. Positive reply = 0x7D.
pub fn write_memory(addr: u16, data: u8) -> Vec<u8> {
    req(&[0x3D, 0x00, (addr >> 8) as u8, (addr & 0xFF) as u8, 0x03, 0x01, data])
}

/// Find a BMW-FAST *response* frame (B8 F1 29 <len> <data...> <cksum>) in a K-line byte stream
/// (which also contains the echo of our own request). Returns the response data bytes.
pub fn parse_response(buf: &[u8]) -> Option<Vec<u8>> {
    let mut i = 0;
    while i + 5 <= buf.len() {
        if buf[i] == 0xB8 && buf[i + 1] == TESTER && buf[i + 2] == DSC_ADDR {
            let len = buf[i + 3] as usize;
            let total = 4 + len + 1;
            if i + total <= buf.len() {
                let frame = &buf[i..i + total];
                if checksum(&frame[..frame.len() - 1]) == *frame.last().unwrap() {
                    return Some(frame[4..4 + len].to_vec());
                }
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_resp() {
        // echo of our request, then response: B8 F1 29 03 67 07 12 34 <sum>  (seed 0x1234)
        let resp = bmw_fast(TESTER, DSC_ADDR, &[0x67, 0x07, 0x12, 0x34]);
        let mut stream = tester_present(); // some echo noise
        stream.extend_from_slice(&resp);
        let data = parse_response(&stream).unwrap();
        assert_eq!(data, vec![0x67, 0x07, 0x12, 0x34]);
    }
    #[test]
    fn key_7f_vector() {
        // Hardware-validated on the non-M E46 MK60 (MK60E1-class): 1A 94 constant C=0x0F30,
        // seed 0x3B61 -> key 0x4733 accepted (0x67). Pins the afb10 fold at 8 iterations, C direct.
        assert_eq!(key_calc_7f(0x3B61, 0x0F30, 8), 0x4733);
    }
    #[test]
    fn decode_1a94_vector() {
        // Documented ident block (security-access.md "Ident block at 0x8354"):
        // 0C "AV_REL00270 " 90 00 0E 83 46 B8 14 90 DC ... -> 0x7F constant 0x90DC.
        let mut raw = vec![0x5A, 0x94, 0x0C];
        raw.extend_from_slice(b"AV_REL00270 ");
        raw.extend_from_slice(&[0x90, 0x00, 0x0E, 0x83, 0x46, 0xB8, 0x14, 0x90, 0xDC]);
        raw.extend_from_slice(&[0x00, 0x03, 0x00, 0x00, 0x00, 0x82, 0x01, 0x01]);
        let (sw, c7e, c7f) = decode_1a94(&raw).unwrap();
        assert_eq!(sw, "AV_REL00270");
        assert_eq!(c7e, 0x4614);
        assert_eq!(c7f, 0x90DC);
        // Header-less (block pasted without 5A 94) decodes the same.
        assert_eq!(decode_1a94(&raw[2..]).unwrap().2, 0x90DC);
    }
    #[test]
    fn key_vectors() {
        // from the disassembly + reference impl
        assert_eq!(key_level4(0x1234), 0x3641);
        assert_eq!(key_level4(0xABCD), 0x5500);
        assert_eq!(key_level4(0x0001), 0x8080);
        assert_eq!(key_level4(0x8000), 0x0041);
    }
    #[test]
    fn checksum_xor() {
        // XOR, from the Gauge.S MK60 config / bench reply: B8 29 F1 02 21 06 -> 0x45
        assert_eq!(*bmw_fast(0x29, 0xF1, &[0x21, 0x06]).last().unwrap(), 0x45);
    }
    #[test]
    fn read_dtc_payload() {
        // MK60 0x18 handler (862.3 & 817.3) strictly requires `18 02 FF FF`.
        assert_eq!(read_dtc(), req(&[0x18, 0x02, 0xFF, 0xFF]));
    }
}
