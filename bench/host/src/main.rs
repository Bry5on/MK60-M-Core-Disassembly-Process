//! E46 MK60 Tool (CLI front end). Drives a Gauge.S USB bridge or K+DCAN cable for dumping,
//! flashing, diagnosing, and managing the MK60 Recovery Bootloader. All transport/protocol logic
//! lives in `e46-mk60-tool-core`; this crate is argument parsing and command orchestration.

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use e46_mk60_tool_core::bridge::{Bridge, LinkKind};
use e46_mk60_tool_core::ops::{self, Event};
use e46_mk60_tool_core::rbl;
use e46_mk60_tool_flash as flash;
use std::io::{IsTerminal, Write};
use std::time::Duration;

/// Which physical link drives the K-line.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Link {
    /// Gauge.S ESP32 dongle (full feature set: relay, ADC, CAN, K-line)
    Gauges,
    /// Generic K+DCAN FTDI cable (K-line only; no relay/ADC/CAN)
    Kdcan,
}

impl From<Link> for LinkKind {
    fn from(l: Link) -> Self {
        match l {
            Link::Gauges => LinkKind::GaugeS,
            Link::Kdcan => LinkKind::KDcan,
        }
    }
}

#[derive(Parser)]
#[command(about = "E46 MK60 Tool (via Gauge.S bridge or K+DCAN cable)")]
struct Cli {
    /// Serial port (auto-detected by USB VID if omitted; required for a K+DCAN cable)
    #[arg(long)]
    port: Option<String>,
    #[arg(long, default_value_t = 921600)]
    baud: u32,
    /// Physical link: the Gauge.S dongle (default) or a generic K+DCAN cable (K-line only).
    #[arg(long, value_enum, default_value_t = Link::Gauges, global = true)]
    link: Link,
    /// Hex-dump every frame in/out to stderr (debug the wire)
    #[arg(long)]
    raw: bool,
    /// Gauge.S ON-CAR mfg entry: don't drive the relay; watch A5 for the operator's ignition edge and knock.
    /// For dumping a module in the car where the key switches KL15. Ignored on a K+DCAN cable.
    #[arg(long, global = true)]
    on_car: bool,
    /// Skip the Gauge.S firmware-version update check on startup.
    #[arg(long, global = true)]
    no_fw_check: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

/// `mfg-loop --data` selector; maps 1:1 to `ops::LoopData` so the CLI shares the GUI's consumer + fault
/// policy (save stops on a fault to keep the dump contiguous; sweep/none skip faults).
#[cfg(feature = "dev-tools")]
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DataMode {
    Save,
    Sweep,
    None,
}
#[cfg(feature = "dev-tools")]
impl DataMode {
    fn to_loop_data(self) -> ops::LoopData {
        match self {
            DataMode::Save => ops::LoopData::SaveBin,
            DataMode::Sweep => ops::LoopData::Sweep,
            DataMode::None => ops::LoopData::None,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Ping the dongle, print firmware/board info
    Ping,
    /// Flash the bundled MK60 bench firmware onto a Gauge.S board via espflash (backs up first by default).
    #[command(name = "flash-fw")]
    FlashFw {
        /// Skip backing up the existing firmware before flashing (overwrites without saving).
        #[arg(long)]
        no_backup: bool,
    },
    /// Listen-only: print the unique CAN ids seen
    #[cfg(feature = "dev-tools")]
    Sniff {
        #[arg(long, default_value_t = 3000)]
        ms: u64,
    },
    /// Monitor + decode the MK60's CAN telemetry (wheel speeds, steering, DSC/speed).
    CanMonitor {
        #[arg(long, default_value_t = 3000)]
        ms: u64,
        /// Send the keepalive handshake first (active TX) to wake a cold module
        #[arg(long)]
        wake: bool,
    },
    /// Send a raw KWP2000/UDS request over K-line; the tool frames + checksums it for you (e.g. `kwp "1A 94"`,
    /// `kwp "27 FC 12 34"`).
    #[cfg(feature = "dev-tools")]
    Kwp {
        /// Service bytes in hex: `10 87`, `21 06`, `1A 94`, `27 FC <key>` (spaces/0x optional).
        bytes: String,
    },
    /// Restore ECU NVM from a backup .bin: write differing bytes then verify. Guards the 512B window.
    #[command(name = "restore-nvm")]
    RestoreNvm {
        #[arg(long)]
        file: String,
        #[arg(long, value_parser = parse_hex16, default_value = "0x000")]
        base: u16,
    },
    /// Dump raw NVM 0x000..0x1FF (0x23) to ~/.e46-mk60-tool/dumps (or bench/dumps in dev builds) and print the hex.
    DumpNvm,
    /// Read or set the 817.3 Custom Mode EEPROM record at 0x174..0x177 (Block 13) over KWP 0x23/0x3D.
    /// Modes: 0=Off (Stock), 1=M-Track Memory, 2=DSC+M-Track Memory, 3=Sport-Triggered M-Track.
    #[command(name = "custom-mode")]
    CustomMode {
        /// Write a new mode (0..3). Omit to read the current setting.
        #[arg(long)]
        set: Option<u8>,
    },
    /// Relay (EE MOSFET) ON - energise the module's switched ignition (FW >= 0x0012).
    #[cfg(feature = "dev-tools")]
    #[command(name = "relay-on")]
    RelayOn,
    /// Relay (EE MOSFET) OFF (FW >= 0x0012).
    #[cfg(feature = "dev-tools")]
    #[command(name = "relay-off")]
    RelayOff,
    /// Read the A5 ignition-feedback once: prints line mV / voltage (FW >= 0x0012; line mV since 0x0014).
    #[cfg(feature = "dev-tools")]
    #[command(name = "adc-read")]
    AdcRead,
    /// mfg end-session: close the K-line and drop KL15/the relay to power the module down after a keep-alive
    /// run.
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-end-session")]
    MfgEndSession,
    /// mfg raw: enter the session, optionally raise to level 3 (--raise), then send ONE arbitrary framed
    /// mfg command and print the tagged reply. BYTES = class + sub + params as hex (the tool appends len +
    /// checksum), e.g. `mfg-raw "A0 31"` = class 0xA0 sub '1' (session info). For empirically probing the
    /// protocol. Read-only unless the payload writes; a command that hangs the module needs a KL30 cycle.
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-raw")]
    MfgRaw {
        /// Payload as hex bytes: class, sub, params. e.g. "A0 31" (0xA0 '1'); sub/params are usually ASCII ('1' = 0x31).
        bytes: String,
        /// Raise to level 3 (A3 '3' "16") before sending - needed for level-gated classes (0xA4/0xA5/0xA6).
        #[arg(long)]
        raise: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// Keep the mfg session live for reuse (skip the next knock); power down with `mfg-end-session`.
        #[arg(long)]
        keep_alive: bool,
    },
    /// mfg dump: stream 0xA4 'U' reads from --addr for --len bytes into --out (.bin), in one persistent mfg
    /// session (re-entering on any drop). The firmware dump over the OBD K-line.
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-dump")]
    MfgDump {
        #[arg(long, default_value = "0x00000000", value_parser = parse_hex32)]
        addr: u32,
        /// Bytes to dump (0/omitted = auto-size full flash window 256 / 384 / 512 KB).
        #[arg(long, default_value_t = 0, value_parser = parse_hex32)]
        len: u32,
        #[arg(long)]
        out: String,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// K+DCAN cable only: time the knock to a sensed ignition edge (OBD pin 1 -> FTDI modem line)
        /// instead of blasting while you cycle the key.
        #[arg(long)]
        auto_ign: bool,
    },
    /// mfg exec-routine: upload and run an ARBITRARY M-CORE routine via the 0xA6 K/L/K/O exec path. By default
    /// (mailbox setup on) the host discovers the routine's mailbox, passes its address in r5, fills the derived
    /// data-buffer bounds, runs it, and reads the mailbox back (STATUS/COUNT/PSR + COUNT data bytes). The
    /// routine is M-CORE assembly (--asm) or raw hex (--routine) and MUST end in `jmp r15` (00 CF). Pass
    /// --no-mailbox-setup to run it raw (no setup, no read-back - inspect memory yourself). Arbitrary code at
    /// the 'O' handler's privilege - a bad routine can HANG the module (KL30 power cycle to recover).
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-exec-routine")]
    MfgExecRoutine {
        /// Routine as M-CORE assembly: statements separated by newline or `;`, `#` starts a comment.
        /// Assembled locally; single line is fine, e.g. --asm "mfcr r1, ss4; bgeni r5, 0x16; jmp r15".
        #[arg(long)]
        asm: Option<String>,
        /// Routine as M-CORE assembly read from a file. Exactly one of --asm / --asm-file / --routine required.
        #[arg(long)]
        asm_file: Option<String>,
        /// Routine as raw machine code: space-separated hex bytes, big-endian M-CORE (e.g. "10 A1 ... 00 CF").
        #[arg(long)]
        routine: Option<String>,
        /// Run the routine RAW: skip mailbox setup (no r5=MBOX, no derived data buffer, no read-back) - you
        /// inspect memory yourself. Default off (mailbox setup on).
        #[arg(long)]
        no_mailbox_setup: bool,
        /// Mailbox args: comma-separated 0x-hex words -> arg0..arg3 (MBOX+0x00..0x0F), read by the routine
        /// from (r5,0)/(r5,4)/(r5,8)/(r5,12). 0-4 words; ignored with --no-mailbox-setup.
        #[arg(long)]
        args: Option<String>,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// Keep the mfg session live and reuse it (skip the ignition knock when a session is already up).
        #[arg(long)]
        keep_alive: bool,
        /// Force legacy K-line 0xA6 staging instead of the default 500 kbps CAN code loader (useful if
        /// the routine itself touches upper SRAM 0x00401400..0x004016FF or CAN is unwired).
        #[arg(long)]
        kline_stage: bool,
        /// Log the full per-frame K/L/K/O staging transcript (each frame + reply) instead of the one-line
        /// summary. For debugging a stage failure; off by default.
        #[arg(long)]
        verbose: bool,
    },
    /// mfg-loop: re-exec a SELF-ADVANCING routine (arg0 = cursor, arg1 = end) over a range via the 0xA6 exec
    /// loop, draining each pass with the shared consumer for --data. save = collect and write --out (STOPS
    /// on a fault to keep the dump contiguous); sweep = log addr=value per 16-bit sample (SKIPS faults);
    /// none = per-pass status only (skips faults). A hang stops + reports where to resume. Same mailbox
    /// contract and shared logic as the GUI Loop mode.
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-loop")]
    MfgLoop {
        /// Routine as M-CORE assembly (newline/';'-separated, '#' = comment).
        #[arg(long)]
        asm: Option<String>,
        /// Routine as M-CORE assembly read from a file. Exactly one of --asm / --asm-file / --routine.
        #[arg(long)]
        asm_file: Option<String>,
        /// Routine as raw hex bytes, big-endian M-CORE.
        #[arg(long)]
        routine: Option<String>,
        /// Mailbox args: comma-separated 0x-hex words -> arg0..arg3. arg0 = initial cursor, arg1 = end
        /// (inclusive), arg2 = stride (sweep), arg3 = extra (e.g. SS0 gate). Needs at least arg0 and arg1.
        #[arg(long)]
        args: Option<String>,
        /// What to do with each pass's data buffer.
        #[arg(long, value_enum, default_value_t = DataMode::Save)]
        data: DataMode,
        /// Output file for `--data save`.
        #[arg(long, default_value = "loopdata.bin")]
        out: String,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// Keep the mfg session live and reuse it (skip the ignition knock when a session is already up).
        #[arg(long)]
        keep_alive: bool,
        /// Force legacy K-line 0xA6 staging instead of the default 500 kbps CAN code loader (useful if
        /// the routine itself touches upper SRAM 0x00401400..0x004016FF or CAN is unwired).
        #[arg(long)]
        kline_stage: bool,
    },
    /// mfg-can-dump: high-speed 500 kbps TouCAN memory dump via Gauge.S (K-line stages + triggers 1 KB
    /// bursts on MB15 / IDs 0x680..0x69F while Gauge.S ACKs and captures CAN frames). ~100x+ faster than K-line.
    #[cfg(feature = "dev-tools")]
    #[command(name = "mfg-can-dump")]
    MfgCanDump {
        /// Start address (hex, halfword-aligned; default 0x00000000).
        #[arg(long, default_value = "0x00000000", value_parser = parse_hex32)]
        addr: u32,
        /// Byte length to dump (hex; 0/omitted = auto-size full flash 256 / 384 / 512 KB).
        #[arg(long, default_value_t = 0, value_parser = parse_hex32)]
        len: u32,
        /// Output .bin file path.
        #[arg(long, default_value = "can_dump.bin")]
        out: String,
        /// Inter-frame spin-wait count on the MK60 (default 0; auto-bumps on link drops).
        #[arg(long, default_value_t = 0)]
        pace: u32,
        /// Frames per 7ms slice / burst (1..128; default 24 = 192 B/tick -> ~24-27 KB/s in stream mode).
        #[arg(long, default_value_t = 24)]
        burst: u32,
        /// Disable continuous 7ms-tick VBR streaming and use per-burst K-line triggering instead.
        #[arg(long)]
        no_stream: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// Keep the mfg session live and reuse it after the dump finishes.
        #[arg(long)]
        keep_alive: bool,
    },
    /// Layer 2-first Dump Binary (exact same code path as the GUI "Dump Binary" button):
    /// probes for an installed Recovery Bootloader first, falling back to OEM mfg mode on stock modules.
    /// Defaults to K-line (auto-negotiating fastest stable K-line baud); pass --can for 500 kbps CAN on Gauge.S.
    #[command(name = "dump-binary")]
    DumpBinary {
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        /// Output .bin file path.
        #[arg(long, default_value = "dump.bin")]
        out: String,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
    },
    /// Unified Install/Update Bootloader (exact same code path as the GUI "Install/Update Bootloader" button):
    /// updates an existing outdated Recovery Bootloader in-place via CHAIN_SRAM, or automatically backs up
    /// full stock flash + shadow rows to disk and installs Layer 2 (with optional Block 0 boot hook prompt).
    #[command(name = "sbl-install-auto")]
    SblInstallAuto {
        /// Directory where automatic unit backups (stock flash + shadow_bank{0,1}.bin) are written.
        #[arg(long)]
        backup_dir: Option<String>,
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        /// Install the Block 0 boot hook without prompting (recommended for full power-loss recovery).
        #[arg(long, conflicts_with = "no_hook")]
        hook: bool,
        /// Install Layer 2 only without modifying Block 0 (leaves Block 0 100% stock; skips prompt).
        #[arg(long, conflicts_with = "hook")]
        no_hook: bool,
        /// Re-flash Layer 2 even if the installed Recovery Bootloader already matches the latest CRC.
        #[arg(long)]
        force: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
    },
    /// Boot into an installed Layer 2 Recovery Bootloader (tries 9600-baud boot-hook knock first,
    /// falling back to OEM mfg + tiny RAM jump stub on unhooked modules), verify status, and exit cleanly.
    #[command(name = "sbl-boot")]
    SblBoot {
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
    },
    /// Read-only 4-part Bootloader Self-Test (zero flash writes): PING x 2 Safety ASIC liveness,
    /// RBL3 header + all-block CRC_BLOCK, shadow-row 2x consistency, and 64 x 512 B (32 KB) interleaved LOAD_BUF stress.
    #[command(name = "sbl-self-test")]
    SblSelfTest {
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
    },
    /// Bench/car read-only full-duplex CAN + USB-CDC stress test: uses the MK60's own ~430 fps normal-app
    /// telemetry as background RX traffic while blasting LOAD_BUF-shaped 64-frame TX bursts (zero flash writes).
    #[cfg(feature = "dev-tools")]
    #[command(name = "can-stress")]
    CanStress {
        /// Number of 64-frame TX bursts to send (default 100 = 6,500 TX frames).
        #[arg(long, default_value_t = 100)]
        bursts: u32,
        /// Enable bootloader CAN RX filter (0x06C1 / 0x07FF, active on FW >= 0x0019).
        #[arg(long)]
        filter: bool,
        /// Skip sending the MK60 wake keepalive burst (use when already awake on car).
        #[arg(long)]
        no_wake: bool,
    },
    /// Phase 3: Block-diff flash an application .bin via the installed Layer 2 Recovery Bootloader
    /// (preserves Block 0 hook, uses PROG_MULTI with automatic PROG_BUF fallback, enforces shadow save/restore).
    #[command(name = "sbl-flash")]
    SblFlash {
        /// Path to target application binary (.bin, 256 KB or 512 KB).
        #[arg(long)]
        file: String,
        /// Directory for shadow_bank{0,1}.bin backups and power-loss shadow recovery
        /// (defaults to ~/.e46-mk60-tool/mk60_backups).
        #[arg(long)]
        backup_dir: Option<String>,
        /// Do not cycle the KL15 relay before knocking.
        #[arg(long)]
        no_cycle: bool,
        /// Disable parallel PROG_MULTI and program every changed block sequentially via PROG_BUF.
        #[arg(long)]
        no_parallel: bool,
        /// Force K-line-only transport (skip CAN_PROBE upgrade).
        #[arg(long)]
        kline_only: bool,
        /// Automatically update an outdated Recovery Bootloader in-place via CHAIN_SRAM before flashing.
        #[arg(long)]
        auto_update: bool,
        /// Allow rewriting Block 0 on a hooked module without prompting (useful for non-interactive scripts).
        #[arg(long)]
        allow_block0: bool,
        /// Power-loss recovery drill: intentionally drop KL15 relay immediately after erasing this block index.
        #[cfg(feature = "dev-tools")]
        #[arg(long)]
        abort_after_erase_block: Option<u8>,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
    },
    /// Remove the Layer 2 Recovery Bootloader (unhooks Block 0 if hooked with enforced shadow
    /// preservation, then wipes the second-to-last block back to 0xFF; leaves application FW untouched).
    #[command(name = "sbl-uninstall")]
    SblUninstall {
        /// Directory for shadow_bank{0,1}.bin backups (defaults to ~/.e46-mk60-tool/mk60_backups).
        #[arg(long)]
        backup_dir: Option<String>,
        /// Force K-line-only transport (skip CAN_PROBE upgrade).
        #[arg(long)]
        kline_only: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
    },
    /// Read-only dump of all CMFR shadow rows (Bank 0 on 256 KB; Bank 0 + Bank 1 on 512 KB).
    ///
    /// Works on hooked RBL, unhooked RBL, and 100% stock modules via transient SRAM SBL
    /// (zero flash writes). Reads each bank twice to verify 512/512 B consistency and writes
    /// `shadow_bank0.bin` (plus `shadow_bank1.bin` on 512 KB parts).
    ///
    /// File format (512 bytes per bank):
    ///   0x000..0x0FF (256 B): CMFR main shadow row (SIE=1 @ bank base 0x000000 / 0x040000)
    ///   0x100..0x1FF (256 B): CMFR parity shadow row (128 x BE u16 @ bank base | 0x100000; bit 0 = parity, 1=erased, 0=programmed)
    #[command(name = "dump-shadow")]
    DumpShadow {
        /// Output directory for shadow_bank{0,1}.bin (defaults to current working directory).
        #[arg(long, default_value = ".")]
        out_dir: String,
        /// Skip the 9600-baud RBL knock and enter OEM manufacturing mode directly (saves one ignition cycle on stock or unhooked modules).
        #[arg(long)]
        no_rbl: bool,
        /// Opt in to the tight-SRAM Stage 0 loader when the module's descriptor overlaps Stage 1 (e.g. 4 KB 805.3).
        #[cfg(feature = "dev-tools")]
        #[arg(long)]
        stage0: bool,
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
    },
    /// Bench-only CMFR flash endurance stress test on a single sacrificial 32 KB block (e.g. Block 5 on 805.3 / 862.3).
    ///
    /// Permanently refuses Block 0 / Block 8 (shadow rows), the RBL home block, and the last block.
    /// Alternates 0x0001 / 0x0002 patterns (100% parity + 93.75%/cycle main bit flips) and logs per-cycle
    /// erase pulses, total & worst-chunk program pulses, timings, vbat_mv, CRC_BLOCK/perr, and status to CSV
    /// (flushed every cycle; auto-resumes cycle numbers if the CSV already exists).
    #[cfg(feature = "dev-tools")]
    #[command(name = "sbl-endurance-test")]
    SblEnduranceTest {
        /// Sacrificial 32 KB block index to cycle (required; refuses Block 0/8, RBL home block, and last block).
        #[arg(long)]
        block: u8,
        /// Number of erase + 32 KB program + verify cycles to run in this session (required).
        #[arg(long)]
        cycles: u32,
        /// CSV log file path (required; auto-appends and resumes cycle numbering if it already exists).
        #[arg(long)]
        csv: String,
        /// Skip the 9600-baud RBL knock and enter OEM manufacturing mode directly (recommended on stock 805.3).
        #[arg(long)]
        no_rbl: bool,
        /// Opt in to the tight-SRAM Stage 0 loader when the module's descriptor overlaps Stage 1 (e.g. 4 KB 805.3).
        #[arg(long)]
        stage0: bool,
        /// Use fast 500 kbps CAN (Gauge.S only); defaults to off (stepped-up K-line).
        #[arg(long)]
        can: bool,
        /// Keep running remaining cycles even after a cycle reports ERR_ERASE / ERR_PROG / ERR_VERIFY / perr != 0.
        #[arg(long)]
        continue_on_error: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
    },
    /// Offline: verify and fix MK60 MISR-32 check words in a .bin image (no hardware needed).
    #[command(name = "fix-checksum")]
    FixChecksum {
        /// Path to the MK60 .bin file to inspect/fix.
        #[arg(long)]
        file: String,
        /// Optional output path (defaults to <stem>_checksummed.bin alongside --file if any checksum changed).
        #[arg(long)]
        out: Option<String>,
    },
    /// Assemble M-CORE assembly to hex bytes (offline; no device). The local assembler behind
    /// `mfg-exec-routine --asm`; also the primitive the masm-bless Ghidra harness uses.
    #[cfg(feature = "dev-tools")]
    #[command(name = "masm")]
    Masm {
        /// Assembly source (statements separated by newline or ';', '#' = comment).
        #[arg(long)]
        asm: Option<String>,
        /// Assembly source read from a file.
        #[arg(long)]
        asm_file: Option<String>,
        /// Also write the raw bytes to this file.
        #[arg(long)]
        out: Option<String>,
    },
}

#[cfg(feature = "dev-tools")]
fn parse_hex32(s: &str) -> Result<u32, std::num::ParseIntError> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16)
}
fn parse_hex16(s: &str) -> Result<u16, std::num::ParseIntError> {
    u16::from_str_radix(s.trim_start_matches("0x"), 16)
}
fn cli_flash_fw(port_override: Option<&str>, no_backup: bool) -> Result<()> {
    let exp = e46_mk60_tool_core::proto::EXPECTED_FW_VER;
    println!("Gauge.S firmware flasher (bundled version: 0x{exp:04X})");
    let interactive = std::io::stdin().is_terminal();

    let backup_first = if no_backup {
        false
    } else if interactive {
        eprint!("Back up the existing Gauge.S firmware first? (recommended) [Y/n]: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => true,
            "n" | "no" => {
                eprint!("Overwrite WITHOUT a backup? This cannot be undone. [y/N]: ");
                let _ = std::io::stderr().flush();
                let mut confirm = String::new();
                std::io::stdin().read_line(&mut confirm)?;
                if !matches!(confirm.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("Cancelled.");
                    return Ok(());
                }
                false
            }
            _ => {
                println!("Cancelled.");
                return Ok(());
            }
        }
    } else {
        true
    };

    if interactive {
        println!("\nPut the Gauge.S in ROM download mode:");
        println!("  Hold BOOT, tap RST (or re-plug power while holding BOOT), then release BOOT.");
        eprint!("Press Enter once in download mode (Ctrl-C to cancel)... ");
        let _ = std::io::stderr().flush();
        let mut ready = String::new();
        std::io::stdin().read_line(&mut ready)?;
    }

    let port = match port_override {
        Some(p) => p.to_string(),
        None => flash::detect_port()?,
    };
    let mut last_pct: usize = usize::MAX;
    let mut sink = |ev: flash::FlashEvent| match ev {
        flash::FlashEvent::Log(s) => {
            if last_pct != usize::MAX {
                eprintln!();
                last_pct = usize::MAX;
            }
            println!("{s}");
        }
        flash::FlashEvent::Progress { done, total } if total > 0 => {
            let pct = done * 100 / total;
            if pct != last_pct && (pct % 5 == 0 || pct == 100) {
                eprint!("\r  progress: {pct:3}% ({done}/{total} B)");
                let _ = std::io::stderr().flush();
                last_pct = pct;
            }
        }
        _ => {}
    };

    if backup_first {
        let (path, board) = flash::backup_then_flash(&port, &mut sink)?;
        if last_pct != usize::MAX {
            eprintln!();
        }
        println!("Backed up to {} and flashed {} (FW 0x{exp:04X}).", path.display(), board.label());
    } else {
        let board = flash::flash(&port, &mut sink)?;
        if last_pct != usize::MAX {
            eprintln!();
        }
        println!("Flashed {} (FW 0x{exp:04X}).", board.label());
    }
    println!("Tap RST (or replug USB) to boot the new firmware.");
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Offline / ROM-bootloader commands that don't open the serial bridge protocol.
    if let Cmd::FlashFw { no_backup } = cli.cmd {
        return cli_flash_fw(cli.port.as_deref(), no_backup);
    }
    if let Cmd::FixChecksum { file, out } = &cli.cmd {
        let in_path = std::path::Path::new(file);
        let mut buf = std::fs::read(in_path)?;
        let report = rbl::verify_and_fix_misr(&mut buf)?;
        println!(
            "{}: {} B, MISR table @ 0x{:06X} ({})",
            in_path.display(),
            buf.len(),
            report.table_addr,
            if report.inclusive_end { "inclusive-end" } else { "exclusive-end" }
        );
        for r in &report.ranges {
            let status = if r.ok { "OK" } else { "FIXED" };
            println!(
                "  [{}] [0x{:06X}, 0x{:06X})  stored 0x{:08X}  computed 0x{:08X}  {status}",
                r.index, r.start, r.end_excl, r.stored, r.computed
            );
        }
        if report.all_ok() && out.is_none() {
            println!("All MISR checksums are already valid — no output file written.");
        } else {
            let dst = if let Some(o) = out {
                std::path::PathBuf::from(o)
            } else {
                let stem = in_path.file_stem().and_then(|s| s.to_str()).unwrap_or("mk60");
                let parent = in_path.parent().unwrap_or_else(|| std::path::Path::new("."));
                parent.join(format!("{stem}_checksummed.bin"))
            };
            std::fs::write(&dst, &buf)?;
            println!(
                "Fixed {} MISR check word(s) and wrote {}.",
                report.mismatched_count(),
                dst.display()
            );
        }
        return Ok(());
    }
    #[cfg(feature = "dev-tools")]
    if let Cmd::Masm { asm, asm_file, out } = &cli.cmd {
        let src = match (asm, asm_file) {
            (Some(a), None) => a.clone(),
            (None, Some(p)) => std::fs::read_to_string(p)?,
            (Some(_), Some(_)) => anyhow::bail!("pass --asm OR --asm-file, not both"),
            (None, None) => anyhow::bail!("pass --asm \"<assembly>\" or --asm-file <path>"),
        };
        let code = e46_mk60_tool_core::masm::assemble(&src).map_err(|e| anyhow::anyhow!("assembly error: {e}"))?;
        println!("{}", code.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "));
        if let Some(p) = out {
            std::fs::write(p, &code)?;
        }
        return Ok(());
    }
    #[cfg(feature = "dev-tools")]
    if matches!(cli.cmd, Cmd::MfgCanDump { .. }) && cli.link != Link::Gauges {
        anyhow::bail!(
            "mfg-can-dump requires --link gauges (Gauge.S); K+DCAN cables do not support simultaneous K-line + CAN. Use `mfg-dump` instead."
        );
    }
    let mut br = Bridge::open_kind(cli.port.as_deref(), cli.baud, cli.link.into())?;
    let cable = cli.link == Link::Kdcan; // cable mfg ops auto-respond to the ignition edge by default
    // External-ignition-edge entry: the cable always edge-triggers; the Gauge.S does so only with --on-car
    // (otherwise it drives the relay). Fed to the mfg ops as their `auto_ign` argument.
    let ext_edge = cable || cli.on_car;
    br.set_trace(cli.raw);

    // Check Gauge.S firmware version before running commands (skipped on K+DCAN, `ping`, or `--no-fw-check`).
    if !cable && !cli.no_fw_check && !matches!(cli.cmd, Cmd::Ping) {
        if let Ok(Some(info)) = br.ping() {
            if ops::should_alert_fw_update(info.fw) {
                let exp = e46_mk60_tool_core::proto::EXPECTED_FW_VER;
                if std::io::stdin().is_terminal() {
                    const TIMEOUT_SECS: u64 = 30;
                    eprintln!("Gauge.S firmware is 0x{:04X} (expected >= 0x{exp:04X}).", info.fw);
                    eprintln!("  [u] Update firmware now");
                    eprintln!("  [c] Continue without updating (default)");
                    eprintln!("  [d] Continue and don't show again for 0x{exp:04X}");
                    eprintln!("  [q] Quit");
                    eprint!("Choice [u/C/d/q] (auto-continues after {TIMEOUT_SECS}s): ");
                    let _ = std::io::stderr().flush();

                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_ok() {
                            let _ = tx.send(line);
                        }
                    });
                    match rx.recv_timeout(Duration::from_secs(TIMEOUT_SECS)) {
                        Ok(line) => match line.trim().to_ascii_lowercase().as_str() {
                            "u" | "update" => {
                                drop(br); // release serial port before espflash opens it
                                return cli_flash_fw(cli.port.as_deref(), false);
                            }
                            "" | "c" | "continue" => {}
                            "d" | "dismiss" => {
                                ops::dismiss_fw_alert(exp);
                                eprintln!("Dismissed update alert until a version newer than 0x{exp:04X} ships.");
                            }
                            "q" | "quit" => return Ok(()),
                            _ => return Ok(()),
                        },
                        Err(_) => {
                            eprintln!("\nTimed out after {TIMEOUT_SECS}s - continuing without updating.");
                        }
                    }
                } else {
                    eprintln!(
                        "WARNING: Gauge.S firmware is 0x{:04X} (expected >= 0x{exp:04X}); run `e46-mk60-tool flash-fw` to update or pass --no-fw-check to silence.",
                        info.fw
                    );
                }
            }
        }
    }

    // CLI event sink: print log lines; progress/CAN are summarized per-command instead.
    let mut log = |e: Event| {
        if let Event::Log(s) = e {
            println!("{s}");
        }
    };

    match cli.cmd {
        Cmd::Ping => match br.ping()? {
            Some(info) => {
                println!(
                    "dongle up: fw 0x{:04X}, board V{}, last reset: {}",
                    info.fw,
                    info.board,
                    e46_mk60_tool_core::bridge::reset_reason_str(info.reset_reason)
                );
                let exp = e46_mk60_tool_core::proto::EXPECTED_FW_VER;
                if !cli.no_fw_check && info.fw < exp {
                    println!(
                        "NOTE: newer Gauge.S firmware 0x{exp:04X} is available (on-board: 0x{:04X}). Run `e46-mk60-tool flash-fw` or use the GUI to update.",
                        info.fw
                    );
                }
            }
            None => println!("no reply from dongle"),
        },
        Cmd::FlashFw { .. } => unreachable!("flash-fw is handled before the bridge opens"),
        #[cfg(feature = "dev-tools")]
        Cmd::Sniff { ms } => {
            let ids = ops::sniff(&mut br, Duration::from_millis(ms), &mut log)?;
            println!(
                "{} ids: {}",
                ids.len(),
                ids.iter().map(|i| format!("0x{i:03X}")).collect::<Vec<_>>().join(" ")
            );
        }
        Cmd::CanMonitor { ms, wake } => {
            ops::can_monitor(&mut br, Duration::from_millis(ms), wake, &mut log)?;
        }
        #[cfg(feature = "dev-tools")]
        Cmd::Kwp { bytes } => {
            let raw = ops::parse_hex_bytes(&bytes).map_err(anyhow::Error::msg)?;
            ops::kwp_cmd(&mut br, &raw, &mut log)?;
        }
        Cmd::RestoreNvm { file, base } => ops::restore_nvm(&mut br, &file, base, &mut log)?,
        #[cfg(feature = "dev-tools")]
        Cmd::RelayOn => ops::relay_set(&mut br, true, &mut log)?,
        #[cfg(feature = "dev-tools")]
        Cmd::RelayOff => ops::relay_set(&mut br, false, &mut log)?,
        #[cfg(feature = "dev-tools")]
        Cmd::AdcRead => ops::adc_read(&mut br, &mut log)?,
        #[cfg(feature = "dev-tools")]
        Cmd::MfgEndSession => {
            ops::mfg_end_session(&mut br, &mut log)?
        }
        #[cfg(feature = "dev-tools")]
        Cmd::MfgRaw { bytes, raise, off_ms, threshold_mv, first_delay, attempts, keep_alive } => {
            ops::set_keep_session_alive(keep_alive);
            let payload = ops::parse_hex_bytes(&bytes).map_err(anyhow::Error::msg)?;
            ops::mfg_raw(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &payload, raise, &mut log)?
        }
        #[cfg(feature = "dev-tools")]
        Cmd::MfgDump { addr, len, out, off_ms, threshold_mv, first_delay, attempts, auto_ign } => {
            let never = std::sync::atomic::AtomicBool::new(false);
            let ext = auto_ign || cli.on_car;
            let data = if len == 0 && addr == 0 {
                ops::mfg_dump_fw(&mut br, off_ms, threshold_mv, first_delay, attempts, ext, &never, &mut log)?
            } else {
                ops::mfg_dump(&mut br, off_ms, threshold_mv, first_delay, attempts, addr, len, ext, false, &never, &mut log)?
            };
            std::fs::write(&out, &data)?;
            log(Event::Log(format!("wrote {} bytes to {out}", data.len())));
        }
        #[cfg(feature = "dev-tools")]
        Cmd::MfgExecRoutine { asm, asm_file, routine, no_mailbox_setup, args, off_ms, threshold_mv, first_delay, attempts, keep_alive, kline_stage, verbose } => {
            let asm_src = match asm_file {
                Some(ref p) => Some(std::fs::read_to_string(p)?),
                None => asm,
            };
            let code = match (asm_src, routine) {
                (Some(a), None) => e46_mk60_tool_core::masm::assemble(&a)
                    .map_err(|e| anyhow::anyhow!("assembly error: {e}"))?,
                (None, Some(r)) => ops::parse_hex_bytes(&e46_mk60_tool_core::masm::strip_comments(&r)).map_err(anyhow::Error::msg)?,
                (Some(_), Some(_)) => anyhow::bail!("pass --asm/--asm-file OR --routine, not both"),
                (None, None) => anyhow::bail!("pass --asm \"<assembly>\", --asm-file <path>, or --routine \"<hex>\""),
            };
            let arg_words = match args {
                Some(ref s) => ops::parse_arg_words(s).map_err(|e| anyhow::anyhow!("--args: {e}"))?,
                None => Vec::new(),
            };
            ops::set_keep_session_alive(keep_alive);
            ops::mfg_exec_routine(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &code, no_mailbox_setup, &arg_words, kline_stage, verbose, &mut log)?
        }
        #[cfg(feature = "dev-tools")]
        Cmd::MfgLoop { asm, asm_file, routine, args, data, out, off_ms, threshold_mv, first_delay, attempts, keep_alive, kline_stage } => {
            let asm_src = match asm_file {
                Some(ref p) => Some(std::fs::read_to_string(p)?),
                None => asm,
            };
            let code = match (asm_src, routine) {
                (Some(a), None) => e46_mk60_tool_core::masm::assemble(&a).map_err(|e| anyhow::anyhow!("assembly error: {e}"))?,
                (None, Some(r)) => ops::parse_hex_bytes(&e46_mk60_tool_core::masm::strip_comments(&r)).map_err(anyhow::Error::msg)?,
                (Some(_), Some(_)) => anyhow::bail!("pass --asm/--asm-file OR --routine, not both"),
                (None, None) => anyhow::bail!("pass --asm \"<assembly>\", --asm-file <path>, or --routine \"<hex>\""),
            };
            let arg_words = match args {
                Some(ref s) => ops::parse_arg_words(s).map_err(|e| anyhow::anyhow!("--args: {e}"))?,
                None => Vec::new(),
            };
            ops::set_keep_session_alive(keep_alive);
            // Shared with the GUI: one entry point owns the save/sweep/none consumer + its fault policy.
            let bytes = ops::mfg_loop_run(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &code, &arg_words, data.to_loop_data(), kline_stage, &mut log)?;
            if matches!(data, DataMode::Save) {
                if bytes.is_empty() {
                    log(Event::Log("dump produced no data - nothing to save.".into()));
                } else {
                    std::fs::write(&out, &bytes)?;
                    log(Event::Log(format!("wrote {} bytes to {out}", bytes.len())));
                }
            }
        }
        #[cfg(feature = "dev-tools")]
        Cmd::MfgCanDump { addr, len, out, pace, burst, no_stream, off_ms, threshold_mv, first_delay, attempts, keep_alive } => {
            ops::set_keep_session_alive(keep_alive);
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let bytes = ops::mfg_can_dump(
                &mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge,
                addr, len, pace, burst, !no_stream, &cancel, &mut log,
            )?;
            if bytes.is_empty() {
                log(Event::Log("mfg-can-dump produced no data - nothing to save.".into()));
            } else {
                std::fs::write(&out, &bytes)?;
                log(Event::Log(format!("wrote {} bytes to {out}", bytes.len())));
            }
        }
        Cmd::DumpBinary { can, out, off_ms, threshold_mv, first_delay, attempts } => {
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let bytes = rbl::dump_binary_op(
                &mut br, can, off_ms, threshold_mv, first_delay, attempts, ext_edge, &cancel, &mut log,
            )?;
            if bytes.is_empty() {
                log(Event::Log("dump-binary produced no data - nothing to save.".into()));
            } else {
                std::fs::write(&out, &bytes)?;
                log(Event::Log(format!("wrote {} bytes to {out}", bytes.len())));
            }
        }
        Cmd::SblInstallAuto { backup_dir, can, hook, no_hook, force, off_ms, threshold_mv, first_delay, attempts } => {
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let dir = backup_dir
                .map(std::path::PathBuf::from)
                .unwrap_or_else(rbl::mk60_backup_dir);
            let hook_override = if hook {
                Some(true)
            } else if no_hook {
                Some(false)
            } else {
                None
            };
            rbl::sbl_install_or_update_op(
                &mut br,
                &dir,
                hook_override,
                off_ms,
                threshold_mv,
                first_delay,
                attempts,
                ext_edge,
                !can,
                force,
                &cancel,
                |sess| {
                    if !std::io::stdin().is_terminal() {
                        return true;
                    }
                    eprintln!();
                    eprintln!("Recovery Bootloader is installed and verified in the second-to-last flash block.");
                    eprintln!("Adding the Block 0 boot hook makes the module check for the bootloader on every");
                    eprintln!("ignition-on (~180 ms) and provides automatic mid-flash power-loss recovery.");
                    eprintln!("Leaving Block 0 unhooked keeps Block 0 100% stock, but requires OEM mfg + RAM stub");
                    eprintln!("to enter the bootloader and cannot auto-recover if power drops mid-flash.");
                    eprint!("Install Block 0 boot hook as well? [Y/n]: ");
                    let _ = std::io::stderr().flush();
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line).is_err() {
                        return true;
                    }
                    let _ = sess.ping(); // keep 60 s idle timer fresh
                    let a = line.trim().to_ascii_lowercase();
                    !(a == "n" || a == "no")
                },
                &mut log,
            )?;
        }
        Cmd::SblBoot { can, off_ms, threshold_mv, first_delay, attempts } => {
            if let Some(mut sess) = rbl::connect_rbl_or_ram_jump(
                &mut br, ext_edge, off_ms, threshold_mv, first_delay, attempts, !can, &mut log,
            )? {
                let st = rbl::check_rbl_status(&mut sess)?;
                let meta_raw = sess.read_mem(rbl::RBL_META_ADDR, rbl::RBL_META_SIZE as u16)?;
                let hooked = rbl::SblMeta::parse(&meta_raw).is_ok();
                sess.log(format!(
                    "sbl-boot PASS: Layer 2 active (flash={} KB, transport={:?}, CRC=0x{:08X}, up_to_date={}, boot_hook={}).",
                    sess.flash_size / 1024, sess.transport, st.live_crc, st.up_to_date, hooked
                ));
                sess.close();
            }
        }
        Cmd::SblSelfTest { can, off_ms, threshold_mv } => {
            rbl::sbl_self_test_auto_op(&mut br, off_ms, threshold_mv, ext_edge, !can, &mut log)?;
        }
        #[cfg(feature = "dev-tools")]
        Cmd::CanStress { bursts, filter, no_wake } => {
            ops::can_stress(&mut br, bursts, filter, !no_wake, &mut log)?;
        }
        Cmd::SblFlash {
            file,
            backup_dir,
            no_cycle,
            no_parallel,
            kline_only,
            auto_update,
            allow_block0,
            #[cfg(feature = "dev-tools")]
            abort_after_erase_block,
            off_ms,
        } => {
            #[cfg(not(feature = "dev-tools"))]
            let abort_after_erase_block: Option<u8> = None;
            let dir = backup_dir
                .map(std::path::PathBuf::from)
                .unwrap_or_else(rbl::mk60_backup_dir);
            rbl::sbl_flash_op(
                &mut br,
                std::path::Path::new(&file),
                &dir,
                !no_cycle && !ext_edge,
                off_ms,
                !no_parallel,
                kline_only,
                auto_update,
                abort_after_erase_block,
                |sess, info| {
                    if allow_block0 {
                        return true;
                    }
                    if !std::io::stdin().is_terminal() {
                        eprintln!(
                            "ERROR: Block 0 differs on a hooked module (orig_vec0 0x{:08X} -> 0x{:08X}, CRC 0x{:08X} -> 0x{:08X}). Re-run interactively or pass --allow-block0 to confirm.",
                            info.live_orig_vec0, info.target_orig_vec0, info.live_crc, info.target_crc
                        );
                        return false;
                    }
                    if info.live_orig_vec0 != info.target_orig_vec0 {
                        eprintln!(
                            "\nWARNING: Block 0 differs AND app reset vector orig_vec0 changed (0x{:08X} -> 0x{:08X})!",
                            info.live_orig_vec0, info.target_orig_vec0
                        );
                        eprintln!("This usually means the file is from a different SW version.");
                    } else {
                        eprintln!(
                            "\nWARNING: Block 0 differs from the module (CRC 0x{:08X} -> 0x{:08X}, perr {} -> {}, orig_vec0 0x{:08X} unchanged).",
                            info.live_crc, info.target_crc, info.live_perr, info.expected_perr, info.target_orig_vec0
                        );
                    }
                    eprint!("Erase & rewrite Block 0 (preserving the boot hook)? [y/N]: ");
                    let _ = std::io::stderr().flush();
                    let (rtx, rrx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let mut line = String::new();
                        let ok = std::io::stdin().read_line(&mut line).is_ok()
                            && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                        let _ = rtx.send(ok);
                    });
                    loop {
                        match rrx.recv_timeout(std::time::Duration::from_secs(5)) {
                            Ok(yes) => return yes,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                let _ = sess.ping();
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
                        }
                    }
                },
                &mut log,
            )?;
        }
        Cmd::SblUninstall { backup_dir, kline_only, off_ms, threshold_mv } => {
            let dir = backup_dir
                .map(std::path::PathBuf::from)
                .unwrap_or_else(rbl::mk60_backup_dir);
            rbl::sbl_uninstall_auto_op(
                &mut br,
                &dir,
                off_ms,
                threshold_mv,
                ext_edge,
                kline_only,
                &mut log,
            )?;
        }
        Cmd::DumpShadow {
            out_dir,
            no_rbl,
            #[cfg(feature = "dev-tools")]
            stage0,
            can,
            off_ms,
            threshold_mv,
        } => {
            #[cfg(not(feature = "dev-tools"))]
            let stage0 = false;
            rbl::sbl_dump_shadow_op(
                &mut br,
                std::path::Path::new(&out_dir),
                off_ms,
                threshold_mv,
                ext_edge,
                !can,
                no_rbl,
                stage0,
                &mut log,
            )?;
        }
        #[cfg(feature = "dev-tools")]
        Cmd::SblEnduranceTest {
            block,
            cycles,
            csv,
            no_rbl,
            stage0,
            can,
            continue_on_error,
            off_ms,
            threshold_mv,
        } => {
            rbl::sbl_endurance_test_op(
                &mut br,
                block,
                cycles,
                std::path::Path::new(&csv),
                off_ms,
                threshold_mv,
                ext_edge,
                !can,
                no_rbl,
                stage0,
                continue_on_error,
                &mut log,
            )?;
        }
        Cmd::DumpNvm => ops::dump_nvm(&mut br, &mut log)?,
        Cmd::CustomMode { set } => {
            if let Some(v) = set {
                let mode = ops::CustomMode::from_u8(v)
                    .ok_or_else(|| anyhow::anyhow!("invalid mode {v}: expected 0 (Stock), 1 (M-Track Mem), 2 (DSC+M-Track Mem), or 3 (Sport M-Track)"))?;
                ops::write_custom_mode(&mut br, mode, &mut log)?;
            } else {
                ops::read_custom_mode(&mut br, &mut log)?;
            }
        }
        Cmd::FixChecksum { .. } => unreachable!("fix-checksum is handled offline before the bridge opens"),
        #[cfg(feature = "dev-tools")]
        Cmd::Masm { .. } => unreachable!("masm is handled offline before the bridge opens"),
    }
    Ok(())
}
