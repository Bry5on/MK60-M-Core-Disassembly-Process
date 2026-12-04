//! E46 MK60 Tool (CLI front end). Drives a Gauge.S USB bridge: arm the CCP slave over
//! K-line, then probe/dump over CAN. All transport/protocol logic lives in `e46-mk60-tool-core`;
//! this crate is just argument parsing and command orchestration.

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use e46_mk60_tool_core::bridge::{Bridge, LinkKind};
use e46_mk60_tool_core::ops::{self, Event};
use std::time::Duration;

/// Which physical link drives the K-line.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Link {
    /// Gauge.S ESP32 dongle (full feature set: relay, ADC, CAN, SPI)
    Gauges,
    /// Generic K+DCAN FTDI cable (K-line only; no relay/ADC/CAN/SPI)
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
    /// Route KWP services over CAN ISO-TP (0x6F1/0x629, the E5/E9x DSC) instead of K-line (the E46).
    /// Honored by the transport-aware services: kwp, common-read/scan/sweep, ident-scan, read-faults.
    #[arg(long, global = true)]
    can: bool,
    /// Gauge.S ON-CAR mfg entry: don't drive the relay; watch A5 for the operator's ignition edge and knock.
    /// For dumping a module in the car where the key switches KL15. Ignored on a K+DCAN cable.
    #[arg(long, global = true)]
    on_car: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

/// `mfg-loop --data` selector; maps 1:1 to `ops::LoopData` so the CLI shares the GUI's consumer + fault
/// policy (save stops on a fault to keep the dump contiguous; sweep/none skip faults).
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum DataMode {
    Save,
    Sweep,
    None,
}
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
    /// Listen-only: print the unique CAN ids seen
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
    /// Send a raw KWP2000/UDS request; the tool frames + checksums it for you (e.g. `kwp "1A 94"`,
    /// `kwp "27 FC 12 34"`). --can routes over CAN ISO-TP (E5/E9x) instead of K-line (E46).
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
    /// Dump raw NVM 0x000..0x1FF (0x23) to bench/dumps and print the hex, for cross-unit diffs.
    DumpNvm,
    /// Relay (EE MOSFET) ON - energise the module's switched ignition (FW >= 0x0012).
    #[command(name = "relay-on")]
    RelayOn,
    /// Relay (EE MOSFET) OFF (FW >= 0x0012).
    #[command(name = "relay-off")]
    RelayOff,
    /// Read the A5 ignition-feedback once: prints pin mV + the line voltage (FW >= 0x0012).
    #[command(name = "adc-read")]
    AdcRead,
    /// mfg mmio-read: read ONE MMIO/register address via an uploaded exec stub (word by default; --byte for a
    /// byte). One address per run so a faulting/hanging probe is isolated. Use to hunt the non-M flash
    /// controller (not in the app image) and to check peripherals (0xFF8032 = 0x00D8). Read-only; a hang
    /// needs a KL30 power cycle.
    #[command(name = "mfg-mmio-read")]
    MfgMmioRead {
        /// MMIO address to read (hex).
        #[arg(long, value_parser = parse_hex32)]
        addr: u32,
        /// Access width in bytes: 1, 2 (halfword, default - non-M peripherals are 16-bit), or 4 (word).
        #[arg(long, default_value_t = 2)]
        width: u8,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
        /// Keep the mfg session live and reuse it (skip the ignition knock when a session is already up).
        /// Pays off across ops in one process / the GUI; end it with `mfg-end-session`.
        #[arg(long)]
        keep_alive: bool,
    },
    /// mfg end-session: close the K-line and drop KL15/the relay to power the module down after a keep-alive
    /// run.
    #[command(name = "mfg-end-session")]
    MfgEndSession,
    /// mfg raw: enter the session, optionally raise to level 3 (--raise), then send ONE arbitrary framed
    /// mfg command and print the tagged reply. BYTES = class + sub + params as hex (the tool appends len +
    /// checksum), e.g. `mfg-raw "A0 31"` = class 0xA0 sub '1' (session info). For empirically probing the
    /// protocol. Read-only unless the payload writes; a command that hangs the module needs a KL30 cycle.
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
    /// mfg mmio-sweep: read a RANGE of MMIO addresses (--start..=--end, stride --step) as --width reads in
    /// ONE reused session - one ignition knock for the whole range. One compact line per address + a mapped
    /// summary. Stops on a hang (KL30 to recover, resume from the next address). Hunts the flash controller.
    #[command(name = "mfg-mmio-sweep")]
    MfgMmioSweep {
        /// First address (hex, inclusive).
        #[arg(long, value_parser = parse_hex32)]
        start: u32,
        /// Last address (hex, inclusive).
        #[arg(long, value_parser = parse_hex32)]
        end: u32,
        /// Address stride (hex). 0 (default) uses the access width.
        #[arg(long, default_value_t = 0, value_parser = parse_hex32)]
        step: u32,
        /// Access width in bytes: 1, 2 (halfword, default - non-M peripherals are 16-bit), or 4 (word).
        #[arg(long, default_value_t = 2)]
        width: u8,
        /// Fast mode: one 0xA4 'U' byte read per address (no exec stub) - far quicker, but byte-width only
        /// (forces --width 1) and an unreadable address just advances instead of hard-stopping.
        #[arg(long, default_value_t = false)]
        fast: bool,
        #[arg(long, default_value_t = 500)]
        off_ms: u64,
        #[arg(long, default_value_t = 10000)]
        threshold_mv: u16,
        #[arg(long, default_value_t = 40)]
        first_delay: u64,
        #[arg(long, default_value_t = 4)]
        attempts: u64,
    },
    /// mfg dump: stream 0xA4 'U' reads from --addr for --len bytes into --out (.bin), in one persistent mfg
    /// session (re-entering on any drop). The firmware dump over the OBD K-line.
    #[command(name = "mfg-dump")]
    MfgDump {
        #[arg(long, value_parser = parse_hex32)]
        addr: u32,
        /// Bytes to dump. Ignored with --auto (the length is found by the backward scan).
        #[arg(long, default_value_t = 0, value_parser = parse_hex32)]
        len: u32,
        /// Auto-size: backward-scan from --ceiling for the top of real data, then dump --addr..top (so a
        /// flash larger than expected isn't truncated).
        #[arg(long)]
        auto: bool,
        /// Where the auto-size backward scan starts (hex). Default 0x100000 (clears the E5 main body ~0xF6A24
        /// and the E46 ZCP tail ~0x402F7).
        #[arg(long, default_value = "0x100000", value_parser = parse_hex32)]
        ceiling: u32,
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
    },
    /// Assemble M-CORE assembly to hex bytes (offline; no device). The local assembler behind
    /// `mfg-exec-routine --asm`; also the primitive the masm-bless Ghidra harness uses.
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

fn parse_hex32(s: &str) -> Result<u32, std::num::ParseIntError> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16)
}
fn parse_hex16(s: &str) -> Result<u16, std::num::ParseIntError> {
    u16::from_str_radix(s.trim_start_matches("0x"), 16)
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    // Offline commands that need no device.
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
    let mut br = Bridge::open_kind(cli.port.as_deref(), cli.baud, cli.link.into())?;
    let cable = cli.link == Link::Kdcan; // cable mfg ops auto-respond to the ignition edge by default
    // External-ignition-edge entry: the cable always edge-triggers; the Gauge.S does so only with --on-car
    // (otherwise it drives the relay). Fed to the mfg ops as their `auto_ign` argument.
    let ext_edge = cable || cli.on_car;
    br.set_trace(cli.raw);

    // CLI event sink: print log lines; progress/CAN are summarized per-command instead.
    let mut log = |e: Event| {
        if let Event::Log(s) = e {
            println!("{s}");
        }
    };

    let can = cli.can; // global KWP transport: false = K-line (E46), true = CAN ISO-TP (E5/E9x)
    match cli.cmd {
        Cmd::Ping => match br.ping()? {
            Some(info) => println!(
                "dongle up: fw 0x{:04X}, board V{}, last reset: {}",
                info.fw,
                info.board,
                e46_mk60_tool_core::bridge::reset_reason_str(info.reset_reason)
            ),
            None => println!("no reply from dongle"),
        },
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
        Cmd::Kwp { bytes } => {
            let raw = ops::parse_hex_bytes(&bytes).map_err(anyhow::Error::msg)?;
            ops::kwp_cmd(&mut br, &raw, can, &mut log)?;
        }
        Cmd::RestoreNvm { file, base } => ops::restore_nvm(&mut br, &file, base, &mut log)?,
        Cmd::RelayOn => ops::relay_set(&mut br, true, &mut log)?,
        Cmd::RelayOff => ops::relay_set(&mut br, false, &mut log)?,
        Cmd::AdcRead => ops::adc_read(&mut br, &mut log)?,
        Cmd::MfgMmioRead { addr, width, off_ms, threshold_mv, first_delay, attempts, keep_alive } => {
            ops::set_keep_session_alive(keep_alive);
            ops::mfg_mmio_read(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, addr, width, &mut log)?
        }
        Cmd::MfgEndSession => {
            ops::mfg_end_session(&mut br, &mut log)?
        }
        Cmd::MfgRaw { bytes, raise, off_ms, threshold_mv, first_delay, attempts, keep_alive } => {
            ops::set_keep_session_alive(keep_alive);
            let payload = ops::parse_hex_bytes(&bytes).map_err(anyhow::Error::msg)?;
            ops::mfg_raw(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &payload, raise, &mut log)?
        }
        Cmd::MfgMmioSweep { start, end, step, width, fast, off_ms, threshold_mv, first_delay, attempts } => {
            ops::mfg_mmio_sweep(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, start, end, step, width, fast, &mut log)?
        }
        Cmd::MfgDump { addr, len, auto, ceiling, out, off_ms, threshold_mv, first_delay, attempts, auto_ign } => {
            let never = std::sync::atomic::AtomicBool::new(false);
            let ext = auto_ign || cli.on_car;
            let data = if auto {
                ops::mfg_dump_auto(&mut br, off_ms, threshold_mv, first_delay, attempts, addr, ceiling, 0x1000, ext, &never, &mut log)?
            } else {
                ops::mfg_dump(&mut br, off_ms, threshold_mv, first_delay, attempts, addr, len, ext, false, &never, &mut log)?
            };
            std::fs::write(&out, &data)?;
            log(Event::Log(format!("wrote {} bytes to {out}", data.len())));
        }
        Cmd::MfgExecRoutine { asm, asm_file, routine, no_mailbox_setup, args, off_ms, threshold_mv, first_delay, attempts, keep_alive, verbose } => {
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
            ops::mfg_exec_routine(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &code, no_mailbox_setup, &arg_words, verbose, &mut log)?
        }
        Cmd::MfgLoop { asm, asm_file, routine, args, data, out, off_ms, threshold_mv, first_delay, attempts, keep_alive } => {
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
            let bytes = ops::mfg_loop_run(&mut br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, ext_edge, &code, &arg_words, data.to_loop_data(), &mut log)?;
            if matches!(data, DataMode::Save) {
                if bytes.is_empty() {
                    log(Event::Log("dump produced no data - nothing to save.".into()));
                } else {
                    std::fs::write(&out, &bytes)?;
                    log(Event::Log(format!("wrote {} bytes to {out}", bytes.len())));
                }
            }
        }
        Cmd::DumpNvm => ops::dump_nvm(&mut br, &mut log)?,
        Cmd::Masm { .. } => unreachable!("masm is handled offline before the bridge opens"),
    }
    Ok(())
}
