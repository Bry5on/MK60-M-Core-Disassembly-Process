//! Extract `#define FW_VER 0x....` from `../firmware/src/protocol.h` at compile time so core, CLI,
//! and GUI share one exact source of truth for `proto::EXPECTED_FW_VER` and can never drift.

use std::path::PathBuf;

fn main() {
    let hdr = PathBuf::from("../firmware/src/protocol.h");
    println!("cargo:rerun-if-changed={}", hdr.display());
    let text = std::fs::read_to_string(&hdr)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", hdr.display()));
    let ver = parse_fw_ver(&text)
        .unwrap_or_else(|| panic!("could not find `#define FW_VER 0x...` in {}", hdr.display()));
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(
        out.join("fw_ver.rs"),
        format!("/// Gauge.S firmware version expected by this build (parsed from firmware/src/protocol.h).\npub const EXPECTED_FW_VER: u16 = 0x{ver:04X};\n"),
    )
    .expect("failed to write fw_ver.rs");
}

fn parse_fw_ver(src: &str) -> Option<u16> {
    for line in src.lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let mut parts = code.split_whitespace();
        if parts.next() == Some("#define") && parts.next() == Some("FW_VER") {
            let tok = parts.next()?;
            return if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                u16::from_str_radix(hex, 16).ok()
            } else {
                tok.parse::<u16>().ok()
            };
        }
    }
    None
}
