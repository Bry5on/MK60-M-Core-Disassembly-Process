//! Stage the Gauge.S firmware images embedded by both CLI and GUI, preferring the live PlatformIO
//! build output (`../firmware/.pio/build`) and falling back to the committed snapshot in
//! `../gui/firmware/`. Copies into OUT_DIR so `include_bytes!` always embeds the freshest images.

use std::path::{Path, PathBuf};

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let home = std::env::var("HOME").unwrap_or_default();
    let pio = Path::new("../firmware/.pio/build");
    let snap = Path::new("../gui/firmware");
    let boot_app0 = format!(
        "{home}/.platformio/packages/framework-arduinoespressif32/tools/partitions/boot_app0.bin"
    );

    let items: [(&str, PathBuf, PathBuf); 7] = [
        ("boot_app0.bin", PathBuf::from(&boot_app0), snap.join("boot_app0.bin")),
        ("v4_bootloader.bin", pio.join("gaugesV4/bootloader.bin"), snap.join("v4/bootloader.bin")),
        ("v4_partitions.bin", pio.join("gaugesV4/partitions.bin"), snap.join("v4/partitions.bin")),
        ("v4_firmware.bin", pio.join("gaugesV4/firmware.bin"), snap.join("v4/firmware.bin")),
        ("v5_bootloader.bin", pio.join("gaugesV5/bootloader.bin"), snap.join("v5/bootloader.bin")),
        ("v5_partitions.bin", pio.join("gaugesV5/partitions.bin"), snap.join("v5/partitions.bin")),
        ("v5_firmware.bin", pio.join("gaugesV5/firmware.bin"), snap.join("v5/firmware.bin")),
    ];

    for (name, preferred, fallback) in &items {
        println!("cargo:rerun-if-changed={}", preferred.display());
        println!("cargo:rerun-if-changed={}", fallback.display());
        let src = if preferred.exists() { preferred } else { fallback };
        let data = std::fs::read(src)
            .unwrap_or_else(|e| panic!("firmware image {}: {e}", src.display()));
        std::fs::write(out.join(name), data)
            .unwrap_or_else(|e| panic!("staging {name}: {e}"));
    }
}
