//! E46 MK60 Tool - desktop UI (egui/eframe).
//!
//! A thin front end over `e46-mk60-tool-core`: every button runs the SAME `ops`/`rbl`/`bridge`
//! code the CLI uses. Actions run on a worker thread and stream `ops::Event`s (log / progress /
//! CAN / ignition prompts) back here over a channel; the UI drains them each frame.

// Windows: hide the console window for release builds (a GUI app shouldn't spawn a terminal), but
// keep it in debug builds so panics/logs are visible while developing. No-op on macOS/Linux.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(not(feature = "dev-tools"), allow(dead_code, unused_imports))]

use e46_mk60_tool_flash as flash;

use eframe::egui;
use e46_mk60_tool_core::bridge::{Bridge, Info, LinkKind};
use e46_mk60_tool_core::masm;
use e46_mk60_tool_core::ops::{self, Event};
use e46_mk60_tool_core::rbl;
use serialport::SerialPortType;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

fn main() -> eframe::Result<()> {
    #[allow(unused_mut)]
    let mut opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([780.0, 500.0])
            .with_title("E46 MK60 Tool"),
        ..Default::default()
    };
    // ARM64 Windows has no hardware OpenGL (only software GL 1.1), so the default glow renderer fails with
    // "egui_glow requires opengl 2.0+" and the window never opens. Use the wgpu backend (Direct3D 12) there.
    // Every other target keeps the known-good glow default. The wgpu feature is compiled only for this
    // target (see gui/Cargo.toml), so Renderer::Wgpu exists only under this exact cfg.
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        opts.renderer = eframe::Renderer::Wgpu;
    }
    eframe::run_native("E46 MK60 Tool", opts, Box::new(|_cc| Ok(Box::<App>::default())))
}

/// Built-in example M-CORE RAM routines embedded from `bench/examples/asm/`.
struct AsmExample {
    label: &'static str,
    loop_mode: bool,
    sink: LoopSink,
    args: &'static str,
    is_custom: bool,
    source: &'static str,
}

const DEFAULT_EXEC_SCAFFOLD: &str = "\
# ---- Mailbox address computed by host, stored in r5. ----
# Contract: see bench/examples/asm/CONTRACT.md

# ---- Save callee-saved r8..r15 (M-CORE ABI; preserves r0, r2, r8..r15) ----
subi   r0, 32
.hword 0x0078            # stm r8-r15, (r0)

# ---- Elevate via the mfcr-ss4 gate and check for supervisor mode, retrying if necessary. ----
movi   r14, 3            # Retry count
elevate:
mfcr   r1, ss4           # user fault -> vec-5 gate (0x10A1) -> EPSR.S set, stepped over; r1 := 1
mfcr   r1, psr           # read PSR (supervisor now, if the gate fired)
st.w   r1, (r5, 0x14)    # PSR -> MBOX+0x14 (top byte 0x80 => S=1 => elevated)
btsti  r1, 0x1f          # C = PSR bit 31 (S)
bt     elevated
subi   r14, 1
cmpnei r14, 0            # C = (tries remaining != 0)
bt     elevate
br     ret               # not elevated -> PSR reported, STATUS left 0, skip run

# ---- Load range args (arg0=LO, arg1=HI) and derive the data buffer. arg2/arg3 unused. ----
elevated:
ld.w   r3, (r5, 0)       # arg0 (loop mode: cursor = LO)
ld.w   r4, (r5, 4)       # arg1 (loop mode: HI, inclusive)
mov    r6, r5            # dst = START = MBOX + 0x18 (data buffer base)
addi   r6, 0x18
mov    r11, r6           # end = END = START + 0x400 (1 KB data buffer ceiling)
movi   r1, 1
lsli   r1, 10
addu   r11, r1

# ---- Set up counters and status outputs. ----
mov    r10, r5
addi   r10, 16           # r10 = MBOX+0x10 (STATUS/COUNT; st.b disp max 15)
movi   r8, 0             # n = 0
bmaski r9, 8             # CAP = 255  (N=8 -> legal)
movi   r12, 0x55
st.b   r12, (r10, 0)     # STATUS = 0x55

# ---- Main logic here. ----
<Fill me in>

# ---- Drop back to user mode, then return. ----
drop:
mfcr   r1, psr
bclri  r1, 0x1f          # clear S (bit 31) -> USER
mtcr   r1, psr
ret:
.hword 0x0068            # ldm r8-r15, (r0)
addi   r0, 32
jmp    r15";

const ASM_EXAMPLES: &[AsmExample] = &[
    AsmExample {
        label: "Flash Discriminators (EPEE + CIR)",
        loop_mode: false,
        sink: LoopSink::SaveBin,
        args: "",
        is_custom: false,
        source: include_str!("../../examples/asm/flash_discriminators.asm"),
    },
    AsmExample {
        label: "Flash Size Probe (256 / 384 / 512 KB)",
        loop_mode: false,
        sink: LoopSink::SaveBin,
        args: "",
        is_custom: false,
        source: include_str!("../../examples/asm/flash_size_probe.asm"),
    },
    AsmExample {
        label: "Dump Range (Loop, Save .bin)",
        loop_mode: true,
        sink: LoopSink::SaveBin,
        args: "0x00000000, 0x000000FF",
        is_custom: false,
        source: include_str!("../../examples/asm/dump_range.asm"),
    },
    AsmExample {
        label: "Memory Sweep (Loop, Addr = Val)",
        loop_mode: true,
        sink: LoopSink::Sweep,
        args: "0x00EFFA00, 0x00EFFA1E, 0x2, 0x0",
        is_custom: false,
        source: include_str!("../../examples/asm/sweep.asm"),
    },
    AsmExample {
        label: "Blank Scaffold (Custom)",
        loop_mode: false,
        sink: LoopSink::SaveBin,
        args: "",
        is_custom: true,
        source: DEFAULT_EXEC_SCAFFOLD,
    },
];

/// Which action a worker is running, so the UI can update state when it finishes Ok.
#[derive(Clone, Copy, PartialEq)]
enum Action {
    Ping,
    Sniff,
    CanMonitor,
    KwpCmd,
    RestoreNvm,
    RelayOn,
    RelayOff,
    AdcRead,
    MfgExecRoutine,
    MfgLoopExec,
    MfgDump,
    SblInstall,
    SblInstallHook,
    SblSelfTest,
    SblBoot,
    SblBootMfg,
    SblFlash,
    SblDelete,
    DumpNvm,
    Flash,
    Backup,
    Restore,
}

/// A snapshot of live link status from the background poller.
#[derive(Clone, Default)]
struct StatusReading {
    connected: bool,
    fw: String,
    fw_num: Option<u16>,
    board: String,
    ign: Option<bool>,
    batt: Option<bool>,
    batt_v: Option<f32>,
    relay_trip_mv: Option<u16>, // firmware auto-dropped the relay (12V lost), if seen this poll
}

/// Active live session mode held by the background session worker thread.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveSession {
    None,
    Bootloader,
    MfgDiag,
}

/// Commands routed into an active `Boot to Bootloader` or `Boot to Mfg Diag` live session.
enum RblCmd {
    Dump {
        cancel: Arc<AtomicBool>,
    },
    Update {
        backup_dir: PathBuf,
        kline_only: bool,
    },
    Flash {
        path: PathBuf,
        backup_dir: PathBuf,
        kline_only: bool,
    },
    Delete {
        backup_dir: PathBuf,
        kline_only: bool,
    },
    InstallHook {
        backup_dir: PathBuf,
    },
    SelfTest,
    BootMfg,
    MfgExec {
        code: Vec<u8>,
        no_mailbox: bool,
        args: Vec<u32>,
        verbose: bool,
    },
    MfgLoop {
        code: Vec<u8>,
        args: Vec<u32>,
        data_mode: LoopSink,
    },
    Exit,
}

/// Messages from a worker thread to the UI thread.
enum Msg {
    Event(Event),
    Info(Option<Info>),
    Status(StatusReading),
    DumpData(Vec<u8>),
    BackupSaved(PathBuf),
    Done(Result<(), String>),
    /// Worker discovered an outdated Recovery Bootloader during `Flash Binary` and needs a UI-thread
    /// modal confirmation while keeping the Layer 2 session alive.
    PromptOutdatedRbl {
        live_crc: u32,
        latest_crc: u32,
        reply: Sender<rbl::RblUpdateDecision>,
    },
    /// Worker installed or found an unhooked Recovery Bootloader and asks the UI thread whether to
    /// also install the Block 0 boot hook while keeping Layer 2 alive.
    PromptBootHook {
        reply: Sender<bool>,
    },
    /// Worker detected that `Flash Binary` will modify Block 0 on an already-hooked module and
    /// asks the UI thread for explicit confirmation while keeping Layer 2 alive.
    PromptBlock0Change {
        info: rbl::Block0ChangeInfo,
        reply: Sender<bool>,
    },
    /// Live Bootloader Session connected and ready for routed Dump / Flash / Update / Delete commands.
    RblSessionReady {
        label: String,
    },
    /// Bootloader transitioned cleanly into a live OEM manufacturing diag session (5 s keepalive).
    MfgSessionReady {
        label: String,
    },
    /// One routed command inside the live Bootloader/Mfg session completed (session stays open).
    RblOpDone(Result<(), String>),
    /// The live Bootloader Session exited cleanly or on error (port released).
    RblSessionEnded(Result<(), String>),
}

/// The Loop Data selector. Reuses the core `LoopData` so the GUI and CLI share one enum and one
/// consumer+fault-policy implementation (`ops::mfg_loop_run`) - no duplicated logic.
use e46_mk60_tool_core::ops::LoopData as LoopSink;

#[derive(Default)]
struct CanRow {
    dlc: u8,
    data: Vec<u8>,
    count: u32,
}

/// A `Sender<Msg>` that also wakes the egui UI on every send, so the UI repaints the instant a worker
/// reports progress instead of polling on a fast timer (that 30 fps poll was burning a whole CPU core during
/// a dump). The egui `Context` isn't available until the first frame, so it's filled in then via `set_ctx`;
/// sends before that simply don't repaint (the UI is already painting as it starts up).
#[derive(Clone)]
struct MsgTx {
    tx: Sender<Msg>,
    ctx: Arc<OnceLock<egui::Context>>,
}

impl MsgTx {
    fn send(&self, m: Msg) -> Result<(), std::sync::mpsc::SendError<Msg>> {
        let r = self.tx.send(m);
        if let Some(c) = self.ctx.get() {
            c.request_repaint(); // wake the UI thread so drain() runs and the screen updates
        }
        r
    }
    fn set_ctx(&self, ctx: &egui::Context) {
        let _ = self.ctx.set(ctx.clone()); // once; later frames are no-ops
    }
}

/// The one persistent serial connection, shared by every worker (actions, status poll, keepalive) behind a
/// Mutex. Opening the port fresh for each operation was the big Windows-side latency on initiation (a USB-CDC
/// open + DTR handshake per button press); holding one open Bridge and reusing it makes an action pay only
/// for the bytes it sends. The Mutex also serializes access (Windows COM ports are exclusive), which replaces
/// the old port_lock. The bridge is dropped (and reopened on the next use) when the settings change or an
/// operation fails, so a replug / reboot / port switch still recovers.
#[derive(Default)]
struct Conn {
    bridge: Option<Bridge>,
    key: Option<(Option<String>, u32, LinkKind)>, // (port, baud, link) the current bridge was opened with
}

impl Conn {
    /// Return the open bridge for these settings, opening (or reopening, if the settings changed) as needed.
    fn get(&mut self, port: Option<&str>, baud: u32, link: LinkKind) -> anyhow::Result<&mut Bridge> {
        let key = (port.map(str::to_string), baud, link);
        if self.key.as_ref() != Some(&key) {
            self.bridge = None; // different port/baud/link than what's open - start over
        }
        if self.bridge.is_none() {
            self.bridge = Some(Bridge::open_kind(port, baud, link)?);
            self.key = Some(key);
        }
        Ok(self.bridge.as_mut().expect("just opened"))
    }

    /// Close the connection so the next `get` opens a fresh one (after an error, a flash, or a port change).
    fn close(&mut self) {
        self.bridge = None;
        self.key = None;
    }
}

struct App {
    tx: MsgTx,
    rx: Receiver<Msg>,
    busy: bool,
    current: Option<Action>,

    port: String,
    baud: u32,
    link: LinkKind, // Gauge.S dongle (full features) or a K+DCAN cable (K-line only)
    auto_ign: bool, // K+DCAN mfg entry: time the knock to a sensed ignition edge (OBD pin 1)
    on_car: bool,   // Gauge.S mfg entry: on-car mode - don't drive the relay, knock on the sensed A5 edge
    ports: Vec<(String, Option<String>)>, // (port name, USB product)
    ports_at: Instant,

    connected: bool,
    fw: String,
    board: String,
    // Live monitors (refreshed by a background poller when idle). Some(true/false) = on/off, None = not
    // readable. Battery = the main-connector 12 V input (ANALOG_0, FW >= 0x0013); batt_v is its voltage.
    ign: Option<bool>,
    batt: Option<bool>,
    batt_v: Option<f32>,
    status_inflight: bool, // a status-poll worker is currently holding the port
    status_at: Instant,    // last status poll
    kwp_bytes: String,
    exec_example_idx: usize,  // selected preset in ASM_EXAMPLES (multiline editor only shown when is_custom)
    exec_routine: String,     // mfg exec-routine: routine source - M-CORE assembly or raw hex (auto-detected)
    exec_no_mailbox: bool,    // mfg exec: skip mailbox setup (no r5=MBOX, no data buffer, no read-back) - raw exec
    exec_verbose: bool,       // mfg exec (single): log the full per-frame K/L/K/O staging transcript
    exec_loop: bool,          // mfg exec: Loop mode - re-exec a self-advancing routine until DONE
    exec_loop_sink: LoopSink, // loop consumer: what to do with each pass's data buffer
    exec_args: String,        // mfg exec Loop: hex arg words - LO, HI (START/END auto-derived; optional 3rd/4th override)
    scan_ms: String, // duration (ms) for Sniff + Wake-decode
    nvm_restore_base: String, // base address for "Restore NVM from file"
    fast_dump_can: bool,      // DUMP: use fast 500 kbps CAN (Gauge.S only); defaults off (stepped-up K-line)
    fast_flash_can: bool,     // FLASH: use fast 500 kbps CAN (Gauge.S only); defaults off (stepped-up K-line)
    fast_selftest_can: bool,  // BOOTLOADER self-test: use fast 500 kbps CAN (Gauge.S only); defaults off (K-line)
    pending_rbl_prompt: Option<(u32, u32, Sender<rbl::RblUpdateDecision>)>,
    pending_hook_prompt: Option<Sender<bool>>,
    pending_block0_prompt: Option<(rbl::Block0ChangeInfo, Sender<bool>)>,
    ign_prompt: Option<ops::IgnPrompt>,
    // Live Bootloader or OEM Mfg Diag session (started by "Boot to Bootloader", optionally
    // transitioned to Mfg Diag via "Boot to Mfg Diag", closed by "Exit Bootloader" / "Exit Mfg Diag"):
    // holds the session alive with quiet 5 s keepalives so ops run with zero extra ignition cycles.
    rbl_cmd: Option<Sender<RblCmd>>,
    rbl_label: Option<String>,
    session_kind: LiveSession,

    progress: Option<(u32, u32)>,
    dump_t0: Option<Instant>, // when the current Dump Binary (MfgDump) started, for the B/s + ETA readout
    last_dump_total: Option<u32>, // the real total of the most recent dump (auto-sized), for the idle diagram label
    saved_cable_lead: Option<u64>, // the cable lead persisted to disk, to avoid redundant re-writes
    saved_oncar_lead: Option<u64>, // the Gauge.S on-car settle persisted to disk, same idea

    can: BTreeMap<u16, CanRow>,
    show_can_monitor: bool, // hidden by default; auto-shown when Sniff / Wake + sniff + decode is used
    adv_open: bool,         // tracks Advanced collapsible state so the left panel snaps back on close
    log: Vec<String>,

    backups: Vec<flash::BackupEntry>,
    restore_sel: usize,
    fw_alert_board: Option<u16>, // outdated Gauge.S FW version awaiting native alert
    fw_alert_shown: bool,        // already alerted once this session (unless board upgrades/changes)
    started_at: Instant,         // defer startup modal until the main window is visibly rendered
    frames_drawn: u32,
    repaint_until: Instant, // force repaints briefly after dialogs/ops (clears paint artifacts)
    cancel: Arc<AtomicBool>, // cooperative stop for the dump loop
    // The single persistent serial connection, shared and serialized across all workers (see Conn).
    conn: Arc<Mutex<Conn>>,
}

impl Default for App {
    fn default() -> Self {
        let (raw_tx, rx) = channel();
        let tx = MsgTx { tx: raw_tx, ctx: Arc::new(OnceLock::new()) };
        // Seed the sticky cable lead from disk so a known-good value survives relaunches (it's only a start
        // guess; the sweep re-learns on a different car).
        let saved_cable_lead = load_cable_lead();
        if let Some(ms) = saved_cable_lead {
            ops::set_cable_lead(ms);
        }
        let saved_oncar_lead = load_oncar_lead();
        if let Some(ms) = saved_oncar_lead {
            ops::set_oncar_lead(ms);
        }
        Self {
            tx,
            rx,
            busy: false,
            current: None,
            port: "auto".into(),
            baud: 921_600,
            link: load_interface(),
            auto_ign: true,
            on_car: true, // "Cycle Ignition Manually" - default on (safe: no relay needed)
            ports: scan_ports(),
            ports_at: Instant::now(),
            connected: false,
            fw: "-".into(),
            board: "-".into(),
            ign: None,
            batt: None,
            batt_v: None,
            status_inflight: false,
            status_at: Instant::now() - Duration::from_secs(10),
            kwp_bytes: "1A 94".into(),
            // Default to the first built-in read-only routine so MFG EXEC stays compact and immediately runnable;
            // choosing "Blank Scaffold (Custom)" reveals the multiline M-CORE ASM / hex editor.
            exec_example_idx: 0,
            exec_routine: ASM_EXAMPLES[0].source.into(),
            exec_no_mailbox: false,
            exec_verbose: false,
            exec_loop: ASM_EXAMPLES[0].loop_mode,
            exec_loop_sink: ASM_EXAMPLES[0].sink,
            exec_args: ASM_EXAMPLES[0].args.into(),
            scan_ms: "3000".into(),
            nvm_restore_base: "0x000".into(),
            fast_dump_can: false,
            fast_flash_can: false,
            fast_selftest_can: false,
            pending_rbl_prompt: None,
            pending_hook_prompt: None,
            pending_block0_prompt: None,
            ign_prompt: None,
            rbl_cmd: None,
            rbl_label: None,
            session_kind: LiveSession::None,
            progress: None,
            dump_t0: None,
            last_dump_total: None,
            saved_cable_lead,
            saved_oncar_lead,
            can: BTreeMap::new(),
            show_can_monitor: false,
            adv_open: false,
            log: vec!["Ready. Connect a K+DCAN Cable or a Gauge.S.".into()],
            backups: flash::list_backups(),
            restore_sel: 0,
            fw_alert_board: None,
            fw_alert_shown: false,
            started_at: Instant::now(),
            frames_drawn: 0,
            repaint_until: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            conn: Arc::new(Mutex::new(Conn::default())),
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(tx) = self.rbl_cmd.take() {
            let _ = tx.send(RblCmd::Exit);
        }
    }
}

/// Worker-side helper: ask the UI thread whether to update an outdated Recovery Bootloader, pinging
/// Layer 2 every 5 s so its 60 s idle auto-release never fires while the user reads the dialog.
fn prompt_outdated_rbl_blocking(
    tx: &MsgTx,
    sess: &mut e46_mk60_tool_core::sbl::SblSession<'_>,
    st: rbl::RblStatus,
) -> rbl::RblUpdateDecision {
    let (rtx, rrx) = channel();
    if tx
        .send(Msg::PromptOutdatedRbl {
            live_crc: st.live_crc,
            latest_crc: st.latest_crc,
            reply: rtx,
        })
        .is_err()
    {
        return rbl::RblUpdateDecision::Cancel;
    }
    loop {
        match rrx.recv_timeout(Duration::from_secs(5)) {
            Ok(dec) => return dec,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = sess.ping();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return rbl::RblUpdateDecision::Cancel;
            }
        }
    }
}

/// Worker-side helper: ask the UI thread whether to install the Block 0 boot hook, pinging Layer 2
/// every 5 s so its 60 s idle auto-release never fires while the user reads the dialog.
fn prompt_boot_hook_blocking(
    tx: &MsgTx,
    sess: &mut e46_mk60_tool_core::sbl::SblSession<'_>,
) -> bool {
    let (rtx, rrx) = channel();
    if tx.send(Msg::PromptBootHook { reply: rtx }).is_err() {
        return false;
    }
    loop {
        match rrx.recv_timeout(Duration::from_secs(5)) {
            Ok(yes) => return yes,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = sess.ping();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Worker-side helper: warn the user before `Flash Binary` modifies Block 0 on an already-hooked
/// module, pinging Layer 2 every 5 s so its 60 s idle auto-release never fires while reading.
fn prompt_block0_change_blocking(
    tx: &MsgTx,
    sess: &mut e46_mk60_tool_core::sbl::SblSession<'_>,
    info: rbl::Block0ChangeInfo,
) -> bool {
    let (rtx, rrx) = channel();
    if tx.send(Msg::PromptBlock0Change { info, reply: rtx }).is_err() {
        return false;
    }
    loop {
        match rrx.recv_timeout(Duration::from_secs(5)) {
            Ok(yes) => return yes,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = sess.ping();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

impl App {
    fn log(&mut self, s: impl Into<String>) {
        self.log.push(s.into());
    }

    /// `None` = auto-detect; otherwise the typed port name.
    fn port_opt(&self) -> Option<String> {
        let p = self.port.trim();
        if p.is_empty() || p.eq_ignore_ascii_case("auto") {
            None
        } else {
            Some(p.to_string())
        }
    }

    /// Spawn a short-lived worker that reads live link status (connection + ignition/battery) and reports it
    /// via Msg::Status. Only called when idle (see `update`), so it doesn't contend with a running op.
    fn poll_status(&mut self) {
        self.status_inflight = true;
        let tx = self.tx.clone();
        let port = self.port_opt();
        let baud = self.baud;
        let link = self.link;
        let conn = self.conn.clone();
        thread::spawn(move || {
            let s = {
                let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
                let s = match c.get(port.as_deref(), baud, link) {
                    Ok(br) => read_status(br, link),
                    Err(_) => StatusReading::default(), // nothing on the port -> not connected
                };
                if !s.connected {
                    c.close(); // drop a dead/empty connection so the next poll reopens
                }
                s
            };
            let _ = tx.send(Msg::Status(s));
        });
    }

    fn start<F>(&mut self, action: Action, body: F)
    where
        F: FnOnce(&mut Bridge, &MsgTx) -> anyhow::Result<()> + Send + 'static,
    {
        if self.busy {
            return;
        }
        if self.rbl_cmd.is_some() {
            self.log("Bootloader session is active - click \"Exit Bootloader\" first.");
            return;
        }
        self.busy = true;
        self.current = Some(action);
        self.progress = None;
        self.cancel.store(false, Ordering::Relaxed);
        ops::reset_cancel();
        let tx = self.tx.clone();
        let port = self.port_opt();
        let baud = self.baud;
        let link = self.link;
        let conn = self.conn.clone();
        thread::spawn(move || {
            let r = (|| -> anyhow::Result<()> {
                // Reuse the persistent connection (opening it if this is the first use); the lock also makes
                // us wait for any in-flight status poll, which is now a quick read, not a fresh port open.
                let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
                let br = c.get(port.as_deref(), baud, link)?;
                let res = body(br, &tx);
                if res.is_err() {
                    c.close(); // the link may be dead after a failure - reopen fresh next time
                }
                res
            })();
            let _ = tx.send(Msg::Done(r.map_err(|e| e.to_string())));
        });
    }

    /// Spawn a firmware worker (flash/backup/restore). Opens NO Bridge - espflash owns the port.
    /// The port is the typed one, else auto-detected (which finds a board in download mode).
    fn start_flash<F>(&mut self, action: Action, body: F)
    where
        F: FnOnce(&str, &MsgTx) -> anyhow::Result<()> + Send + 'static,
    {
        if self.busy {
            return;
        }
        if self.rbl_cmd.is_some() {
            self.log("Bootloader session is active - click \"Exit Bootloader\" first.");
            return;
        }
        self.busy = true;
        self.current = Some(action);
        self.progress = None;
        self.cancel.store(false, Ordering::Relaxed);
        ops::reset_cancel();
        let tx = self.tx.clone();
        let port = self.port_opt();
        let conn = self.conn.clone();
        thread::spawn(move || {
            let r = (|| -> anyhow::Result<()> {
                // espflash opens the port itself, so close our persistent handle first (Windows won't let two
                // handles share a COM port) and hold the lock so nothing reopens it mid-flash. The flash
                // reboots the board, so we leave the connection closed - the next op reopens it fresh.
                let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
                c.close();
                let port = match port {
                    Some(p) => p,
                    None => flash::detect_port()?,
                };
                body(&port, &tx)
            })();
            let _ = tx.send(Msg::Done(r.map_err(|e| e.to_string())));
        });
    }

    /// Start a live Layer 2 Bootloader Session ("Boot to Bootloader"):
    /// tries the 9600-baud boot-hook knock first and falls back to OEM mfg + tiny RAM jump stub if
    /// unhooked, then holds Layer 2 alive with quiet 5 s PINGs so Dump / Flash / Update / Delete run
    /// back-to-back with zero extra ignition cycles until the user clicks "Exit Bootloader".
    fn start_rbl_session(&mut self, auto_ign: bool, kline_only: bool) {
        if self.busy || self.rbl_cmd.is_some() {
            return;
        }
        let (cmd_tx, cmd_rx) = channel::<RblCmd>();
        self.rbl_cmd = Some(cmd_tx);
        self.rbl_label = Some("Connecting to Bootloader...".into());
        self.busy = true;
        self.current = Some(Action::SblBoot);
        self.progress = None;
        self.cancel.store(false, Ordering::Relaxed);
        ops::reset_cancel();

        let tx = self.tx.clone();
        let port = self.port_opt();
        let baud = self.baud;
        let link = self.link;
        let conn = self.conn.clone();
        self.log("Boot to Bootloader: trying 9600-baud knock (falling back to OEM mfg + RAM stub if unhooked)...".to_string());
        thread::spawn(move || {
            let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
            let res = (|| -> anyhow::Result<()> {
                let br = c.get(port.as_deref(), baud, link)?;
                let mut sink = |e: Event| {
                    let _ = tx.send(Msg::Event(e));
                };
                let Some(mut sess) = rbl::connect_rbl_or_ram_jump(
                    br, auto_ign, 500, 10000, 40, 4, kline_only, &mut sink,
                )? else {
                    return Ok(());
                };

                'session_loop: loop {
                    let st = rbl::check_rbl_status(&mut sess)?;
                    let meta_raw = sess.read_mem(rbl::RBL_META_ADDR, rbl::RBL_META_SIZE as u16)?;
                    let hooked = rbl::SblMeta::parse(&meta_raw).is_ok();
                    let flash_size = sess.flash_size;
                    let tr_lbl = match sess.transport {
                        e46_mk60_tool_core::sbl::SblTransport::Can => "500k CAN",
                        e46_mk60_tool_core::sbl::SblTransport::Kline => "K-line",
                    };
                    let label = format!(
                        "Bootloader Active ({} KB, {tr_lbl}{})",
                        flash_size / 1024,
                        if hooked { "" } else { ", no hook" }
                    );
                    let ops_list = if link.is_cable() {
                        "Dump / Flash / Update / Delete"
                    } else {
                        "Dump / Flash / Update / Delete / Boot to Mfg Diag"
                    };
                    sess.log(format!(
                        "Bootloader session LIVE: {} KB, {tr_lbl}, CRC=0x{:08X} ({}), boot_hook={}. {ops_list} now run with zero extra ignition cycles.",
                        flash_size / 1024,
                        st.live_crc,
                        if st.up_to_date { "up to date" } else { "update available" },
                        hooked
                    ));
                    let _ = tx.send(Msg::RblSessionReady { label });

                    loop {
                        match cmd_rx.recv_timeout(Duration::from_secs(5)) {
                            Ok(RblCmd::Dump { cancel }) => {
                                let op_res = rbl::dump_flash_on_session(&mut sess, &cancel);
                                match op_res {
                                    Ok(data) => {
                                        let _ = tx.send(Msg::DumpData(data));
                                        let _ = tx.send(Msg::RblOpDone(Ok(())));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(Msg::RblOpDone(Err(e.to_string())));
                                    }
                                }
                            }
                            Ok(RblCmd::Update { backup_dir, kline_only: ko }) => {
                                let tx_p = tx.clone();
                                let op_res = rbl::sbl_update_on_session(
                                    &mut sess,
                                    &backup_dir,
                                    ko,
                                    false,
                                    move |s| prompt_boot_hook_blocking(&tx_p, s),
                                );
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                            }
                            Ok(RblCmd::Flash { path, backup_dir, kline_only: ko }) => {
                                let tx_p = tx.clone();
                                let tx_b0 = tx.clone();
                                let op_res = rbl::sbl_flash_on_session(
                                    &mut sess,
                                    &path,
                                    &backup_dir,
                                    true,
                                    ko,
                                    None,
                                    move |s, st| prompt_outdated_rbl_blocking(&tx_p, s, st),
                                    move |s, info| prompt_block0_change_blocking(&tx_b0, s, info),
                                );
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                            }
                            Ok(RblCmd::InstallHook { backup_dir }) => {
                                let op_res = rbl::hook_block0_on_session(&mut sess, &backup_dir);
                                if op_res.is_ok() {
                                    let new_lbl = format!(
                                        "Bootloader Active ({} KB, {tr_lbl})",
                                        flash_size / 1024
                                    );
                                    let _ = tx.send(Msg::RblSessionReady { label: new_lbl });
                                }
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                            }
                            Ok(RblCmd::SelfTest) => {
                                let op_res = rbl::sbl_self_test_on_session(&mut sess);
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                            }
                            Ok(RblCmd::Delete { backup_dir, kline_only: ko }) => {
                                let op_res = rbl::sbl_uninstall_on_session(&mut sess, &backup_dir, ko);
                                let ok = op_res.is_ok();
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                                if ok {
                                    sess.close();
                                    break 'session_loop;
                                }
                            }
                            Ok(RblCmd::BootMfg) => {
                                break;
                            }
                            Ok(RblCmd::Exit) => {
                                sess.log("Exiting Bootloader (REBOOT mode=0 -> normal app, keeping ignition ON)...".into());
                                sess.close_keep_ign();
                                break 'session_loop;
                            }
                            Ok(_) => {
                                let msg = if link.is_cable() {
                                    "Command not available in Bootloader session — click \"Exit Bootloader\" first."
                                } else {
                                    "Command not available in Bootloader session — click \"Boot to Mfg Diag\" or \"Exit Bootloader\" first."
                                };
                                let _ = tx.send(Msg::RblOpDone(Err(msg.into())));
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                sess.log("Bootloader channel closed — exiting Bootloader cleanly...".into());
                                sess.close();
                                break 'session_loop;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if let Err(e) = sess.ping() {
                                    sess.log(format!("Bootloader keepalive PING failed ({e}) — closing session."));
                                    sess.close();
                                    return Err(e);
                                }
                            }
                        }
                    }

                    // Transition Bootloader -> live OEM Mfg Diag session (consumes `sess`, releasing `br` & `sink`).
                    let mfg_baud = match rbl::boot_to_mfg_on_session(sess) {
                        Ok(baud) => baud,
                        Err(e) => {
                            let _ = tx.send(Msg::RblOpDone(Err(e.to_string())));
                            break 'session_loop;
                        }
                    };
                    let label = format!("Mfg Diag Active ({mfg_baud} baud)");
                    let _ = tx.send(Msg::MfgSessionReady { label });
                    let _ = tx.send(Msg::RblOpDone(Ok(())));

                    // Hold the OEM mfg diag session alive with a lightweight 4-byte 0xA4 'U'
                    // keepalive every 5 s (preventing the MK60's ~14 s OEM idle timeout) so
                    // MFG EXEC runs directly on this session with zero ignition cycles.
                    loop {
                        match cmd_rx.recv_timeout(Duration::from_secs(5)) {
                            Ok(RblCmd::MfgExec { code, no_mailbox, args, verbose }) => {
                                let op_res = ops::mfg_exec_routine_on_live_session(
                                    br, &code, no_mailbox, &args, false, verbose, &mut sink,
                                );
                                let _ = tx.send(Msg::RblOpDone(op_res.map_err(|e| e.to_string())));
                            }
                            Ok(RblCmd::MfgLoop { code, args, data_mode }) => {
                                let op_res = ops::mfg_loop_run_on_live_session(
                                    br, &code, &args, data_mode, false, &mut sink,
                                );
                                match op_res {
                                    Ok(out) => {
                                        if data_mode == LoopSink::SaveBin {
                                            let _ = tx.send(Msg::DumpData(out));
                                        }
                                        let _ = tx.send(Msg::RblOpDone(Ok(())));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(Msg::RblOpDone(Err(e.to_string())));
                                    }
                                }
                            }
                            Ok(RblCmd::Exit) => {
                                break;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                br.kline_close().ok();
                                if !auto_ign && !br.kind().is_cable() {
                                    br.relay_set(false).ok();
                                    sink(Event::Ign(false));
                                }
                                break 'session_loop;
                            }
                            Ok(_) => {
                                let _ = tx.send(Msg::RblOpDone(Err(
                                    "Command not available in Mfg Diag session — click \"Exit Mfg Diag\" first."
                                        .into(),
                                )));
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if !ops::mfg_session_ping(br) {
                                    sink(Event::Log(
                                        "Mfg Diag keepalive failed (module disconnected or timed out) — closing session."
                                            .into(),
                                    ));
                                    br.kline_close().ok();
                                    return Err(anyhow::anyhow!("Mfg Diag keepalive failed"));
                                }
                            }
                        }
                    }

                    // Transition Mfg Diag -> Bootloader via RAM jump stub (zero ignition cycle!).
                    sink(Event::Log(
                        "Exit Mfg Diag: jumping back into Recovery Bootloader via RAM stub (zero ignition cycle)..."
                            .into(),
                    ));
                    let jump_err = match rbl::jump_to_rbl_on_live_mfg(br, flash_size, kline_only, &mut sink) {
                        Ok(new_sess) => {
                            sess = new_sess;
                            continue 'session_loop;
                        }
                        Err(e) => e,
                    };
                    sink(Event::Log(format!(
                        "Exit Mfg Diag: could not jump back to Bootloader ({jump_err}) — closing session."
                    )));
                    br.kline_close().ok();
                    if !auto_ign && !br.kind().is_cable() {
                        br.relay_set(false).ok();
                        sink(Event::Ign(false));
                    } else {
                        sink(Event::Log(
                            "Cycle ignition OFF/ON to resume normal operation.".into(),
                        ));
                    }
                    let _ = tx.send(Msg::RblOpDone(Err(jump_err.to_string())));
                    break 'session_loop;
                }
                Ok(())
            })();
            if res.is_err() {
                c.close();
            }
            let _ = tx.send(Msg::RblSessionEnded(res.map_err(|e| e.to_string())));
        });
    }

    fn stop_rbl_session(&mut self) {
        if let Some(tx) = self.rbl_cmd.take() {
            self.busy = true;
            self.rbl_label = Some(match self.session_kind {
                LiveSession::MfgDiag => "Exiting Mfg Diag...".into(),
                _ => "Exiting Bootloader...".into(),
            });
            let _ = tx.send(RblCmd::Exit);
        } else {
            self.rbl_label = None;
            self.session_kind = LiveSession::None;
        }
    }

    /// Dispatch a command into an already-active live Bootloader Session.
    fn send_rbl_cmd(&mut self, action: Action, cmd: RblCmd) {
        let Some(ref tx) = self.rbl_cmd else {
            return;
        };
        self.busy = true;
        self.current = Some(action);
        self.progress = None;
        self.cancel.store(false, Ordering::Relaxed);
        ops::reset_cancel();
        if tx.send(cmd).is_err() {
            self.rbl_cmd = None;
            self.rbl_label = None;
            self.busy = false;
            self.current = None;
            self.log("Bootloader session is gone; command not delivered.");
        }
    }

    /// Send raw KWP service bytes over K-line (one-shot `KwpCmd` job).
    fn send_kwp(&mut self, raw: Vec<u8>) {
        self.start(Action::KwpCmd, move |br, tx| {
            let mut sink = |e: Event| {
                let _ = tx.send(Msg::Event(e));
            };
            ops::kwp_cmd(br, &raw, &mut sink)?;
            Ok(())
        });
    }

    fn refresh_backups(&mut self) {
        self.backups = flash::list_backups();
        if self.restore_sel >= self.backups.len() {
            self.restore_sel = 0;
        }
    }

    /// Flash button: back-up prompt -> (optional) explicit overwrite warning -> download-mode
    /// prompt -> worker (back up then flash, or flash alone).
    fn flash_clicked(&mut self) {
        use rfd::{MessageButtons as B, MessageDialog as D, MessageDialogResult as R, MessageLevel as L};
        self.kick_repaint();
        let backup_first = match D::new()
            .set_level(L::Warning)
            .set_title("Flash MK60 bench firmware")
            .set_description(
                "This replaces the firmware currently on the Gauge.S with the MK60 bench firmware.\n\n\
                 Back up the existing firmware first? (recommended - it may be the original Gauge.S firmware)",
            )
            .set_buttons(B::YesNoCancel)
            .show()
        {
            R::Yes => true,
            R::No => {
                if D::new()
                    .set_level(L::Warning)
                    .set_title("Overwrite WITHOUT a backup?")
                    .set_description(
                        "The firmware currently on the board will be permanently overwritten and NOT saved. \
                         This cannot be undone.",
                    )
                    .set_buttons(B::OkCancel)
                    .show()
                    != R::Ok
                {
                    return;
                }
                false
            }
            _ => return,
        };
        if !confirm_download_mode() {
            return;
        }
        self.log(if backup_first {
            "Backing up the current firmware, then flashing."
        } else {
            "Flashing without a backup."
        });
        self.start_flash(Action::Flash, move |port, tx| {
            let mut sink = flash_sink(tx);
            if backup_first {
                let (path, board) = flash::backup_then_flash(port, &mut sink)?;
                let _ = tx.send(Msg::Event(Event::Log(format!(
                    "Backed up to {} before flashing {}.",
                    path.display(),
                    board.label()
                ))));
            } else {
                flash::flash(port, &mut sink)?;
            }
            Ok(())
        });
    }

    fn backup_clicked(&mut self) {
        self.kick_repaint();
        if !confirm_download_mode() {
            return;
        }
        self.log("Reading the full flash for backup.");
        self.start_flash(Action::Backup, |port, tx| {
            let mut sink = flash_sink(tx);
            let path = flash::backup(port, &mut sink)?;
            let _ = tx.send(Msg::BackupSaved(path));
            Ok(())
        });
    }

    /// Force a short burst of repaints - clears paint artifacts left when a native modal dialog
    /// covered the (idle) egui window and it didn't redraw the uncovered region.
    fn kick_repaint(&mut self) {
        self.repaint_until = Instant::now() + Duration::from_millis(600);
    }

    fn delete_selected_backup(&mut self) {
        let Some(entry) = self.backups.get(self.restore_sel) else {
            return;
        };
        let path = entry.path.clone();
        let name = entry.display();
        self.kick_repaint();
        let ok = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Delete backup")
            .set_description(format!("Delete this backup permanently?\n\n{name}\n{}", path.display()))
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show()
            == rfd::MessageDialogResult::Ok;
        if !ok {
            return;
        }
        match flash::delete_backup(&path) {
            Ok(()) => self.log(format!("Deleted backup {}.", path.display())),
            Err(e) => self.log(format!("Could not delete the backup. {e}")),
        }
        self.refresh_backups();
    }

    fn restore_clicked(&mut self) {
        use rfd::{MessageButtons as B, MessageDialog as D, MessageDialogResult as R, MessageLevel as L};
        self.kick_repaint();
        let Some(entry) = self.backups.get(self.restore_sel) else {
            return;
        };
        let path = entry.path.clone();
        let desc = format!(
            "This OVERWRITES the board with this backup:\n\n{}\n[{}]\n\n\
             The firmware currently on the board will be replaced. Continue?",
            path.display(),
            entry.label
        );
        if D::new()
            .set_level(L::Warning)
            .set_title("Restore firmware")
            .set_description(desc)
            .set_buttons(B::OkCancel)
            .show()
            != R::Ok
        {
            return;
        }
        if !confirm_download_mode() {
            return;
        }
        self.log(format!("Restoring firmware from {}.", path.display()));
        self.start_flash(Action::Restore, move |port, tx| {
            let mut sink = flash_sink(tx);
            flash::restore(port, &path, &mut sink)?;
            Ok(())
        });
    }

    /// Dump finished: pop the OS-native Save dialog (rfd - same call on every platform) and
    /// write the real bytes. Runs on the UI thread (native dialogs must).
    fn save_dump(&mut self, data: Vec<u8>) {
        if data.is_empty() {
            // Nothing came back (failed to enter, cancelled before any read, etc.) - don't prompt to save.
            self.log("Dump produced no data - nothing to save.");
            return;
        }
        self.log(format!("Dump complete. {} bytes read.", data.len()));
        // Title + default name follow the action that produced the bytes (still set until Msg::Done).
        let (title, name) = match self.current {
            Some(Action::MfgLoopExec) => ("Save loop data", "loopdata.bin"),
            _ => ("Save MK60 binary dump", "dump.bin"),
        };
        match rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(name)
            .add_filter("binary", &["bin"])
            .save_file()
        {
            Some(path) => match std::fs::write(&path, &data) {
                Ok(()) => self.log(format!("Wrote {} bytes to {}.", data.len(), path.display())),
                Err(e) => self.log(format!("Could not save the file. {e}")),
            },
            None => self.log("Save cancelled."),
        }
    }

    /// Drain everything the workers have sent since the last frame.
    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Event(Event::Log(s)) => self.log(s),
                Msg::Event(Event::Progress { done, total }) => {
                    self.progress = Some((done, total));
                    self.last_dump_total = Some(total);
                }
                Msg::Event(Event::Can { id, data }) => {
                    let r = self.can.entry(id).or_default();
                    r.dlc = data.len() as u8;
                    r.data = data;
                    r.count += 1;
                }
                Msg::Event(Event::Ign(b)) => self.ign = Some(b),
                Msg::Event(Event::IgnPrompt(p)) => {
                    self.ign_prompt = match p {
                        ops::IgnPrompt::Clear => None,
                        other => Some(other),
                    };
                }
                Msg::Status(s) => {
                    // Background poll result - update the live monitors. Don't log (it would spam).
                    self.status_inflight = false;
                    self.connected = s.connected;
                    if s.connected && (!s.fw.is_empty() || !s.board.is_empty()) {
                        self.fw = s.fw;
                        self.board = s.board;
                    }
                    if let Some(fw_ver) = s.fw_num {
                        if fw_ver >= e46_mk60_tool_core::proto::EXPECTED_FW_VER {
                            self.fw_alert_board = None;
                            self.fw_alert_shown = false;
                        } else if !self.link.is_cable()
                            && !self.busy
                            && !self.fw_alert_shown
                            && ops::should_alert_fw_update(fw_ver)
                        {
                            self.fw_alert_board = Some(fw_ver);
                            self.fw_alert_shown = true;
                        }
                    }
                    self.ign = s.ign;
                    self.batt = s.batt;
                    self.batt_v = s.batt_v;
                    if let Some(mv) = s.relay_trip_mv {
                        self.log(format!(
                            "Firmware auto-dropped the relay: 12 V supply fell to {:.1} V. Restore power before energising again.",
                            mv as f32 / 1000.0
                        ));
                    }
                }
                Msg::Info(info) => match info {
                    Some(i) if self.link.is_cable() => {
                        // board 0xCA = nothing answered the dongle handshake (a real cable / empty port).
                        // Any other board = a Gauge.S actually replied on this port -> wrong link selected.
                        if i.board == 0xCA {
                            self.connected = true;
                            self.fw = "-".into();
                            self.board = "cable".into();
                            self.log("K+DCAN cable port open (K-line only; no ignition control or CAN).");
                        } else {
                            self.connected = false;
                            self.fw = "-".into();
                            self.board = "cable?".into();
                            self.log(format!(
                                "A Gauge.S answered on this port (fw 0x{:04X}, board V{}). Switch the link to Gauge.S, or select the actual cable port.",
                                i.fw, i.board
                            ));
                        }
                    }
                    Some(i) => {
                        self.connected = true;
                        self.fw = format!("0x{:04X}", i.fw);
                        self.board = format!("V{}", i.board);
                        self.log(format!(
                            "Dongle is up. Firmware 0x{:04X}, board V{}, last reset: {}.",
                            i.fw,
                            i.board,
                            e46_mk60_tool_core::bridge::reset_reason_str(i.reset_reason)
                        ));
                        if i.fw >= e46_mk60_tool_core::proto::EXPECTED_FW_VER {
                            self.fw_alert_board = None;
                            self.fw_alert_shown = false;
                        } else if !self.fw_alert_shown && ops::should_alert_fw_update(i.fw) {
                            self.fw_alert_board = Some(i.fw);
                            self.fw_alert_shown = true;
                        }
                    }
                    None => {
                        self.connected = false;
                        self.log("No reply from the dongle.");
                    }
                },
                Msg::DumpData(data) => self.save_dump(data),
                Msg::BackupSaved(path) => {
                    self.refresh_backups();
                    self.kick_repaint();
                    let mut dlg = rfd::FileDialog::new()
                        .set_title("Save / Name Gauge.S Backup")
                        .add_filter("Flash backup", &["bin"]);
                    if let Some(dir) = path.parent() {
                        dlg = dlg.set_directory(dir);
                    }
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        dlg = dlg.set_file_name(name);
                    }
                    if let Some(dest) = dlg.save_file() {
                        match flash::rename_or_export_backup(&path, &dest) {
                            Ok(saved) => {
                                self.log(format!("Saved backup as {}.", saved.display()));
                                self.refresh_backups();
                            }
                            Err(e) => self.log(format!("Could not save backup name: {e}")),
                        }
                    } else {
                        self.log(format!("Kept backup at {}.", path.display()));
                    }
                }
                Msg::Done(res) => {
                    match &res {
                        Ok(()) => match self.current {
                            Some(Action::Flash | Action::Backup | Action::Restore) => {
                                self.refresh_backups()
                            }
                            _ => {}
                        },
                        Err(e) => self.log(format!("Error. {e}")),
                    }
                    self.busy = false;
                    self.current = None;
                    self.ign_prompt = None;
                    self.kick_repaint();
                }
                Msg::PromptOutdatedRbl { live_crc, latest_crc, reply } => {
                    self.pending_rbl_prompt = Some((live_crc, latest_crc, reply));
                }
                Msg::PromptBootHook { reply } => {
                    self.pending_hook_prompt = Some(reply);
                }
                Msg::PromptBlock0Change { info, reply } => {
                    self.pending_block0_prompt = Some((info, reply));
                }
                Msg::RblSessionReady { label } => {
                    self.rbl_label = Some(label);
                    self.session_kind = LiveSession::Bootloader;
                    self.busy = false;
                    self.current = None;
                    self.ign_prompt = None;
                    self.kick_repaint();
                }
                Msg::MfgSessionReady { label } => {
                    self.rbl_label = Some(label);
                    self.session_kind = LiveSession::MfgDiag;
                    self.busy = false;
                    self.current = None;
                    self.ign_prompt = None;
                    self.kick_repaint();
                }
                Msg::RblOpDone(res) => {
                    if let Err(e) = res {
                        self.log(format!("Error. {e}"));
                    }
                    self.busy = false;
                    self.current = None;
                    self.ign_prompt = None;
                    self.kick_repaint();
                }
                Msg::RblSessionEnded(res) => {
                    if let Err(e) = res {
                        self.log(format!("Session error. {e}"));
                    }
                    self.rbl_cmd = None;
                    self.rbl_label = None;
                    self.session_kind = LiveSession::None;
                    self.busy = false;
                    self.current = None;
                    self.ign_prompt = None;
                    self.kick_repaint();
                }
            }
        }
    }

    /// Bottom-anchored flash-dump / transfer progress bar (or inline on-car ignition-cycle guidance).
    fn dump_diagram(&self, ui: &mut egui::Ui) {
        // When an on-car ignition cycle is in progress, take over the progress bar in-place
        // (same height & visual language, zero layout jump, no separate popup style).
        if let Some(prompt) = self.ign_prompt.as_ref() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            let amber = egui::Color32::from_rgb(245, 190, 65);
            let amber_fill = egui::Color32::from_rgb(195, 130, 25);
            let green = egui::Color32::from_rgb(70, 220, 130);
            let green_fill = egui::Color32::from_rgb(42, 160, 92);

            let (hdr_title, status_txt, status_col) = match prompt {
                ops::IgnPrompt::TurnOff => ("IGNITION CYCLE  —  BOOTLOADER", "Action Needed", amber),
                ops::IgnPrompt::Countdown { .. } => ("IGNITION CYCLE  —  BOOTLOADER", "Waiting...", amber),
                ops::IgnPrompt::TurnOn => ("IGNITION CYCLE  —  BOOTLOADER", "Ready!", green),
                ops::IgnPrompt::MfgTurnOff => ("IGNITION CYCLE  —  OEM MFG", "Action Needed", amber),
                ops::IgnPrompt::MfgTurnOn => ("IGNITION CYCLE  —  OEM MFG", "Ready!", green),
                ops::IgnPrompt::MfgCycle => ("IGNITION CYCLE  —  OEM MFG", "Action Needed", amber),
                ops::IgnPrompt::Clear => ("IGNITION CYCLE", "Idle", egui::Color32::from_rgb(130, 130, 130)),
            };
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(hdr_title).weak().small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(status_txt).small().color(status_col));
                });
            });
            ui.add_space(4.0);

            let h = 32.0;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::hover());
            let vis = ui.visuals();
            let rounding = egui::Rounding::same(6.0);
            let p = ui.painter_at(rect);
            p.rect_filled(rect, rounding, vis.extreme_bg_color);

            let (bar_text, text_col, left_lbl, right_lbl, detail) = match *prompt {
                ops::IgnPrompt::TurnOff => {
                    // Two-layer rounded fill gives a crisp, uniform 1.5 px border with zero stroke corner bleed.
                    p.rect_filled(rect, rounding, amber);
                    p.rect_filled(
                        rect.shrink(1.5),
                        egui::Rounding::same(4.5),
                        egui::Color32::from_rgb(44, 34, 16),
                    );
                    (
                        "TURN IGNITION OFF".to_string(),
                        amber,
                        "Ignition ON".to_string(),
                        "Turn OFF".to_string(),
                        "Turn the key OFF and keep it OFF until the countdown finishes so the MK60 can fully power down. Cancel with the top-bar X.".to_string(),
                    )
                }
                ops::IgnPrompt::Countdown { remaining_secs, total_secs } => {
                    let frac = if total_secs > 0 {
                        (total_secs.saturating_sub(remaining_secs) as f32 / total_secs as f32).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    if frac > 0.0 {
                        let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, h));
                        p.rect_filled(fill, rounding, amber_fill);
                    }
                    (
                        format!("KEEP IGNITION OFF  —  {remaining_secs} s"),
                        vis.strong_text_color(),
                        "0 s".to_string(),
                        format!("{total_secs} s"),
                        format!("Waiting for DME relay / MK60 power-down ({remaining_secs} s remaining) — keep ignition OFF."),
                    )
                }
                ops::IgnPrompt::TurnOn => {
                    p.rect_filled(rect, rounding, green_fill);
                    (
                        "TURN IGNITION ON NOW".to_string(),
                        vis.strong_text_color(),
                        "MK60 Powered Down".to_string(),
                        "Turn ON".to_string(),
                        "Ready — turn ignition ON now to enter the Recovery Bootloader.".to_string(),
                    )
                }
                ops::IgnPrompt::MfgTurnOff => {
                    p.rect_filled(rect, rounding, amber);
                    p.rect_filled(
                        rect.shrink(1.5),
                        egui::Rounding::same(4.5),
                        egui::Color32::from_rgb(44, 34, 16),
                    );
                    (
                        "TURN IGNITION OFF".to_string(),
                        amber,
                        "Ignition ON".to_string(),
                        "Turn OFF (No Wait)".to_string(),
                        "Entering OEM manufacturing mode — turn ignition OFF, then back ON as soon as this turns green (no 10 s wait needed). Cancel with the top-bar X.".to_string(),
                    )
                }
                ops::IgnPrompt::MfgTurnOn => {
                    p.rect_filled(rect, rounding, green_fill);
                    (
                        "TURN IGNITION ON NOW".to_string(),
                        vis.strong_text_color(),
                        "OEM Mfg Armed".to_string(),
                        "Turn ON".to_string(),
                        "Ready — turn ignition ON now to enter OEM manufacturing mode.".to_string(),
                    )
                }
                ops::IgnPrompt::MfgCycle => {
                    p.rect_filled(rect, rounding, amber);
                    p.rect_filled(
                        rect.shrink(1.5),
                        egui::Rounding::same(4.5),
                        egui::Color32::from_rgb(44, 34, 16),
                    );
                    (
                        "CYCLE IGNITION OFF -> ON".to_string(),
                        amber,
                        "Streaming Knock".to_string(),
                        "Repeat Until Entry".to_string(),
                        "Manual cable mode — cycle ignition OFF then ON (no wait needed) until OEM manufacturing mode connects. Cancel with the top-bar X.".to_string(),
                    )
                }
                ops::IgnPrompt::Clear => (
                    String::new(),
                    vis.strong_text_color(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };

            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                bar_text,
                egui::FontId::proportional(14.0),
                text_col,
            );

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(left_lbl).monospace().weak().small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(right_lbl).monospace().weak().small());
                });
            });
            ui.label(egui::RichText::new(detail).small().color(status_col));
            return;
        }

        // Fallback end address before the first dump has reported a real total (auto-size discovers the
        // true top at dump time; this is just the initial bar scale).
        const FLASH: u32 = 0x40000;
        let running_title = match self.current {
            Some(Action::MfgDump) => Some("FLASH DUMP"),
            Some(Action::SblInstall) => Some("INSTALL / UPDATE BOOTLOADER"),
            Some(Action::SblInstallHook) => Some("INSTALL BOOT HOOK"),
            Some(Action::SblSelfTest) => Some("BOOTLOADER SELF-TEST"),
            Some(Action::SblFlash) => Some("FLASH BINARY"),
            Some(Action::SblDelete) => Some("DELETE BOOTLOADER"),
            _ => None,
        };
        let running = running_title.is_some();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(running_title.unwrap_or("FLASH DUMP / TRANSFER")).weak().small());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (txt, col) = if running {
                    ("Running", egui::Color32::from_rgb(60, 200, 120))
                } else {
                    ("Idle", egui::Color32::from_rgb(130, 130, 130))
                };
                ui.label(egui::RichText::new(txt).small().color(col));
            });
        });
        ui.add_space(4.0);

        // End address shown on the bar: live total while running, else the last dump's total, else default.
        let end = if running {
            self.progress.map(|(_, t)| t).or(self.last_dump_total).unwrap_or(FLASH)
        } else {
            self.last_dump_total.unwrap_or(FLASH)
        };
        let (done, total) = if running { self.progress.unwrap_or((0, end)) } else { (0, end) };
        let total = total.max(1);
        let frac = (done as f32 / total as f32).clamp(0.0, 1.0);

        // Custom-painted address bar.
        let h = 32.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::hover());
        let vis = ui.visuals();
        let rounding = egui::Rounding::same(6.0);
        let accent = if running {
            egui::Color32::from_rgb(60, 200, 120)
        } else {
            egui::Color32::from_rgb(90, 100, 110)
        };
        let p = ui.painter_at(rect);
        p.rect_filled(rect, rounding, vis.extreme_bg_color);
        if frac > 0.0 {
            let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, h));
            p.rect_filled(fill, rounding, accent);
        }
        if running && frac > 0.0 && frac < 1.0 {
            let x = rect.min.x + rect.width() * frac;
            p.line_segment(
                [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
                egui::Stroke::new(1.5_f32, vis.strong_text_color()),
            );
        }
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("{:.0}%", frac * 100.0),
            egui::FontId::proportional(14.0),
            vis.strong_text_color(),
        );

        // End labels.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("0x00000").monospace().weak().small());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("0x{end:05X}")).monospace().weak().small());
            });
        });

        // Detail line.
        if running {
            let rate = self
                .dump_t0
                .map(|t0| {
                    let s = t0.elapsed().as_secs_f32();
                    if s > 0.5 { done as f32 / s } else { 0.0 }
                })
                .unwrap_or(0.0);
            let eta = if rate > 1.0 { ((total - done) as f32 / rate) as u64 } else { 0 };
            let rate_str = if rate >= 1024.0 {
                format!("{:.1} KB/s", rate / 1024.0)
            } else {
                format!("{rate:.0} B/s")
            };
            ui.label(
                egui::RichText::new(format!(
                    "0x{done:05X} / 0x{total:05X}   {done} / {total} bytes   {rate_str}   ETA {}m{:02}s",
                    eta / 60,
                    eta % 60
                ))
                .monospace()
                .small(),
            );
        } else {
            let hint = match self.last_dump_total {
                Some(t) => format!(
                    "Click \"Dump Binary\" (left) to re-read from 0x0 up to the detected data top (last: 0x{t:05X})."
                ),
                None => "Click \"Dump Binary\" (left) to read from 0x0 up to the auto-detected data top.".to_string(),
            };
            ui.label(egui::RichText::new(hint).weak().small());
        }
    }
}

fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

/// USB serial ports only (skips Bluetooth / debug consoles), as (name, product).
fn scan_ports() -> Vec<(String, Option<String>)> {
    serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        // macOS lists each USB device twice (/dev/cu.* and /dev/tty.*); keep the callout node.
        .filter(|p| !p.port_name.starts_with("/dev/tty."))
        .filter_map(|p| match p.port_type {
            SerialPortType::UsbPort(u) => Some((p.port_name, u.product)),
            _ => None,
        })
        .collect()
}

/// Truncate with an ellipsis so long text can't grow a fixed-width widget past its container.
fn elide(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
        t.push_str("...");
        t
    }
}

/// Combo's selected-text: "auto (detect)" or the chosen port's basename.
fn port_label(port: &str) -> String {
    let p = port.trim();
    if p.is_empty() || p.eq_ignore_ascii_case("auto") {
        "Auto (Detect)".into()
    } else {
        p.rsplit('/').next().unwrap_or(p).to_string()
    }
}

/// Where the last-selected interface is remembered across launches.
fn interface_state_path() -> Option<PathBuf> {
    e46_mk60_tool_core::ops::data_dir().map(|d| d.join("interface"))
}

/// Load the remembered interface, defaulting to the Gauge.S dongle.
fn load_interface() -> LinkKind {
    match interface_state_path().and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(s) if s.trim() == "kdcan" => LinkKind::KDcan,
        _ => LinkKind::GaugeS,
    }
}

/// Remember the chosen interface for next launch (best-effort; a write failure is ignored).
fn save_interface(k: LinkKind) {
    if let Some(p) = interface_state_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, if k.is_cable() { "kdcan" } else { "gauges" });
    }
}

/// Where the last known-good cable auto-ignition lead (ms) is remembered across launches.
fn cable_lead_path() -> Option<PathBuf> {
    e46_mk60_tool_core::ops::data_dir().map(|d| d.join("cable_lead"))
}

/// Load the persisted cable lead, if any. It's only a starting guess - the sweep re-learns on a new car.
fn load_cable_lead() -> Option<u64> {
    cable_lead_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms <= 200) // sanity-bound a corrupt file
}

/// Persist the known-good cable lead for next launch (best-effort; a write failure is ignored).
fn save_cable_lead(ms: u64) {
    if let Some(p) = cable_lead_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, ms.to_string());
    }
}

/// Where the last known-good Gauge.S on-car settle (ms) is remembered across launches.
fn oncar_lead_path() -> Option<PathBuf> {
    e46_mk60_tool_core::ops::data_dir().map(|d| d.join("oncar_lead"))
}

/// Load the persisted on-car settle, if any. Only a starting guess - the sweep re-learns per host/car.
fn load_oncar_lead() -> Option<u64> {
    oncar_lead_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms <= 200) // sanity-bound a corrupt file
}

/// Persist the known-good on-car settle for next launch (best-effort; a write failure is ignored).
fn save_oncar_lead(ms: u64) {
    if let Some(p) = oncar_lead_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, ms.to_string());
    }
}

/// Map a firmware-op event onto the UI channel (reusing the Log/Progress plumbing).
fn flash_sink(tx: &MsgTx) -> impl FnMut(flash::FlashEvent) + '_ {
    move |e| {
        let _ = tx.send(match e {
            flash::FlashEvent::Log(s) => Msg::Event(Event::Log(s)),
            flash::FlashEvent::Progress { done, total } => {
                Msg::Event(Event::Progress { done: done as u32, total: total as u32 })
            }
        });
    }
}

/// Modal prompt: the board must be in ROM download mode before any flash/backup/restore.
fn confirm_download_mode() -> bool {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title("Put the board in download mode")
        .set_description(
            "Hold the BOOT button, tap RST (or re-plug power) while holding, then release BOOT.\n\n\
             Both USB-C (V5) and FTDI (V4) need this. Click OK once the board is in download mode.",
        )
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show()
        == rfd::MessageDialogResult::Ok
}

/// Confirm before cancelling the running job. Cooperative cancel: the op stops at its next loop
/// boundary, so a read already in flight finishes first.
fn confirm_cancel_job() -> bool {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Cancel the running job?")
        .set_description(
            "The job will stop at its next safe step, not instantly - a read already in flight \
             finishes first. Any progress so far is kept.",
        )
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        == rfd::MessageDialogResult::Yes
}


fn parse_hex(s: &str) -> Option<u32> {
    let t = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    u32::from_str_radix(t, 16).ok()
}

/// Parse the mailbox args box into `u32`s (arg0..arg3), shared by single-exec and loop mode. STRICT -
/// every token MUST start with `0x`/`0X` (a bare `FF` is rejected) and be valid hex, and there are at
/// most 4 (the header holds arg0..arg3). Empty is allowed (single-exec may take no args). Loop mode
/// needs arg0 (cursor) + arg1 (inclusive end); that minimum is enforced in `ops::mfg_loop_exec`.
/// Delegates to the core parser so the GUI and CLI agree. Errors are logged instead of running, so a
/// mistyped args box can't silently dump the wrong range.
fn parse_hex_args(s: &str) -> Result<Vec<u32>, String> {
    ops::parse_arg_words(s)
}

/// True when `s` looks like raw hex bytes rather than assembly: after dropping whitespace and any `0x`
/// prefixes, every character is a hex digit and the count is non-zero and even. Assembly contains
/// non-hex letters (mnemonics, `r`, `,`, `;`), so it routes to the assembler instead.
fn looks_like_hex(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut n = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'0' && i + 1 < bytes.len() && (bytes[i + 1] | 0x20) == b'x' {
            i += 2; // skip a 0x / 0X prefix
        } else if c.is_ascii_hexdigit() {
            n += 1;
            i += 1;
        } else {
            return false;
        }
    }
    n != 0 && n % 2 == 0
}

/// Parse a dumps filename for a restore base + expected length.
/// `flagsweep_<LO>_<HI>_*.bin` -> (Some(0xLO), Some(HI-LO+1)); `nvm_*.bin` (512B dump) -> (Some(0x000), None).
fn parse_restore_base(fname: &str) -> (Option<u16>, Option<usize>) {
    let stem = fname.strip_suffix(".bin").unwrap_or(fname);
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.first() == Some(&"flagsweep") && parts.len() >= 3 {
        if let (Ok(lo), Ok(hi)) =
            (u16::from_str_radix(parts[1], 16), u16::from_str_radix(parts[2], 16))
        {
            if hi >= lo {
                return (Some(lo), Some((hi - lo) as usize + 1));
            }
        }
    }
    if parts.first() == Some(&"nvm") {
        return (Some(0x000), None); // dump_nvm output is the full 512B NVM at base 0
    }
    (None, None)
}

/// True if the operator picked the primary (first) button of a two-button rfd dialog. On macOS/Linux rfd
/// shows the custom labels and returns `Custom(primary_label)`; on Windows it uses the native MessageBox,
/// which can't show custom text and returns `Ok`/`Yes` for the primary button instead - accept those too.
fn primary_chosen(result: rfd::MessageDialogResult, primary_label: &str) -> bool {
    use rfd::MessageDialogResult as R;
    match result {
        R::Custom(s) => s == primary_label,
        R::Ok | R::Yes => true,
        _ => false,
    }
}

/// Warn before turning OFF auto-respond-to-ignition on a cable. Returns true if the operator confirms.
fn confirm_disable_auto_ign() -> bool {
    let result = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Turn off auto-respond to ignition?")
        .set_description(
            "Without a cable that accurately reports ignition on the OBD port, it is MUCH harder to hit the \
             knock window. Entry might take many, many key cycles and might never work.\n\nLeave Auto-Respond \
             selected if your cable accurately reports ignition. Only switch to Manual if you've confirmed your \
             cable does not support this.",
        )
        .set_buttons(rfd::MessageButtons::OkCancelCustom("Manual".to_owned(), "Keep Auto-Respond".to_owned()))
        .show();
    primary_chosen(result, "Manual")
}

/// Warn before turning OFF "cycle ignition manually" on the Gauge.S. Unchecked = the dongle drives KL15
/// itself via a relay, which must be physically wired. Returns true if the operator confirms.
fn confirm_disable_cycle_ignition() -> bool {
    let result = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Drive the ignition with a relay?")
        .set_description(
            "Switching to Relay mode means the dongle switches the module's ignition itself, which needs a relay \
             wired to Gauge.S.\n\nThe relay's low-trigger input has to go to pin EE on Gauge.S and the \
             ignition feedback (switched 12 V) to pin A5. Without that relay the dongle can't cycle the \
             ignition.\n\nKeep Manual selected to cycle the key by hand on a live car.",
        )
        .set_buttons(rfd::MessageButtons::OkCancelCustom("Relay".to_owned(), "Manual".to_owned()))
        .show();
    primary_chosen(result, "Relay")
}

/// Read live link status for the top-bar monitors, over the shared persistent connection (the caller opens
/// it). Gauge.S: ping for identity + A5 ADC for ignition + ANALOG_0 for 12 V battery input. K+DCAN cable:
/// port open = present; ignition from the pin-1 modem line (battery/pin-16 isn't exposed).
fn read_status(br: &mut Bridge, link: LinkKind) -> StatusReading {
    let mut s = StatusReading::default();
    match link {
        LinkKind::GaugeS => {
            match br.ping() {
                Ok(Some(info)) => {
                    s.connected = true;
                    s.fw = format!("0x{:04X}", info.fw);
                    s.fw_num = Some(info.fw);
                    s.board = format!("V{}", info.board);
                }
                _ => return s,
            }
            if let Ok(mv) = br.adc_read() {
                s.ign = Some(mv >= 4500); // >=4.5 V line voltage (firmware applies 10k/2.2k divider since FW 0x0014)
            }
            // Battery = the permanent 12 V input rail (ANALOG_0). Needs FW >= 0x0013; older FW errors -> None.
            if let Ok(mv) = br.read_12v_in() {
                let v = ops::volts_12v_in(mv);
                s.batt_v = Some(v);
                s.batt = Some(v >= ops::PRESENT_12V_IN);
            }
            // A firmware relay auto-trip (EVT_RELAY_TRIP) gets recorded by poll() during the reads above.
            s.relay_trip_mv = br.take_relay_trip();
        }
        LinkKind::KDcan => {
            s.connected = true; // the port opened -> a cable is present
            if let Ok(lines) = br.modem_lines() {
                s.ign = Some(lines.ignition()); // KL15 = DSR||CD (RI stuck high, CTS dead-low on these cables)
            }
            // KL30 isn't a distinct line on these cables (DSR+CD = ignition, RI stuck, CTS dead), so there's no
            // real voltage to read. Show Battery as "on" to mean the cable is present/powered (it opened), not
            // an actual KL30 measurement - rendered without a voltage. Ignition is the signal that matters.
            s.batt = Some(true);
        }
    }
    s
}

fn pill(ui: &mut egui::Ui, on: bool, label: &str) {
    let col = if on {
        egui::Color32::from_rgb(60, 200, 120)
    } else {
        egui::Color32::from_rgb(150, 150, 150)
    };
    ui.colored_label(col, label);
}

/// Button-styled segmented toggle option: matches standard buttons' shape/height, with toned-down
/// light-grey fill + dark text when selected and standard grey when unselected.
fn toggle_button(ui: &mut egui::Ui, selected: bool, label: &str, size: egui::Vec2) -> egui::Response {
    let btn = if selected {
        egui::Button::new(egui::RichText::new(label).color(egui::Color32::from_rgb(20, 20, 20)))
            .fill(egui::Color32::from_rgb(184, 184, 184))
            .wrap()
            .min_size(size)
    } else {
        egui::Button::new(label).wrap().min_size(size)
    };
    ui.add(btn)
}

/// INPA-style status indicator for a RIGHT-TO-LEFT parent layout: adds value, dot, then label so it still
/// reads `Label: ● 13.2V` left-to-right (a nested left-to-right `horizontal` gets reversed by the parent).
/// `on` drives the dot colour (green/grey/dim); `text` is the value shown. `None` = not readable.
fn monitor_rtl(ui: &mut egui::Ui, label: &str, on: Option<bool>, text: &str) {
    let (sym, col) = match on {
        Some(true) => ("\u{25CF}", egui::Color32::from_rgb(60, 200, 120)),
        Some(false) => ("\u{25CB}", egui::Color32::from_rgb(150, 150, 150)),
        None => ("\u{25CB}", egui::Color32::from_rgb(120, 120, 120)),
    };
    // right_to_left parent: first-added lands rightmost, so add value, then dot, then label.
    ui.colored_label(col, egui::RichText::new(text).small());
    ui.colored_label(col, egui::RichText::new(sym).small());
    ui.label(egui::RichText::new(format!("{label}:")).small());
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _f: &mut eframe::Frame) {
        self.tx.set_ctx(ctx); // once: lets worker messages wake the UI (see MsgTx)
        self.drain();
        // Persist a newly-learned cable lead (best-effort, only when it actually changed).
        let hint = ops::cable_lead_hint();
        if hint.is_some() && hint != self.saved_cable_lead {
            if let Some(ms) = hint {
                save_cable_lead(ms);
            }
            self.saved_cable_lead = hint;
        }
        // Same for a newly-learned Gauge.S on-car settle.
        let oncar_hint = ops::oncar_lead_hint();
        if oncar_hint.is_some() && oncar_hint != self.saved_oncar_lead {
            if let Some(ms) = oncar_hint {
                save_oncar_lead(ms);
            }
            self.saved_oncar_lead = oncar_hint;
        }
        // Track start time for flash dump / flash / install / self-test / delete ops so the right-pane diagram shows B/s + ETA.
        if matches!(
            self.current,
            Some(Action::MfgDump | Action::SblInstall | Action::SblInstallHook | Action::SblSelfTest | Action::SblFlash | Action::SblDelete)
        ) {
            self.dump_t0.get_or_insert_with(Instant::now);
        } else {
            self.dump_t0 = None;
        }
        if self.busy {
            // Event-driven: worker messages wake the UI via MsgTx, so we only need a slow fallback here to
            // keep the spinner/elapsed alive and catch a worker that goes quiet (~4 fps instead of 30).
            ctx.request_repaint_after(Duration::from_millis(250));
        } else {
            if self.ports_at.elapsed() >= Duration::from_millis(800) {
                // Keep the port list fresh (the board re-enumerates when it enters download mode).
                self.ports = scan_ports();
                self.ports_at = Instant::now();
            }
            // Live status poll (connection + ignition/battery) when idle. A short-lived worker opens the
            // port, reads, and reports, so the top-bar monitors refresh on their own - not just on Ping.
            // Gated on idle so it never contends with a running op or live bootloader session.
            if self.rbl_cmd.is_none() && !self.status_inflight
                && self.status_at.elapsed() >= Duration::from_millis(1500)
            {
                self.status_at = Instant::now();
                self.poll_status();
            }
            // Keep the UI ticking when idle so polling/port-scan continue without user input.
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        egui::TopBottomPanel::top("bar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("E46 MK60 Tool");
                if self.busy {
                    ui.add(egui::Spinner::new());
                    if let Some((done, total)) = self.progress {
                        if total > 0 {
                            ui.label(
                                egui::RichText::new(format!("{}%", done as u64 * 100 / total as u64))
                                    .small()
                                    .weak(),
                            );
                        }
                    }
                    // Cancel button (cooperative - the flash ops own the port and can't be stopped, so
                    // only offer it for Bridge-based jobs). Confirms before signalling.
                    let cancellable =
                        !matches!(self.current, Some(Action::Flash | Action::Backup | Action::Restore));
                    if cancellable
                        && ui
                            .button("X")
                            .on_hover_text("Cancel the running job")
                            .clicked()
                        && confirm_cancel_job()
                    {
                        self.cancel.store(true, Ordering::Relaxed);
                        ops::request_cancel();
                        self.ign_prompt = None;
                        self.log("Cancelling - the job will stop at its next step.");
                    }
                }
            });
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if self.connected && self.link == LinkKind::GaugeS {
                    ui.label(
                        egui::RichText::new(format!("FW {}  Board {}", self.fw, self.board))
                            .monospace()
                            .small()
                            .weak(),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // right_to_left: first-added is rightmost. Reads, left->right:
                    // [Bootloader Active]   Battery: ..   Ignition: ..   [Relay]  |  Connected
                    let label = if self.connected {
                        match self.link {
                            LinkKind::GaugeS => "Dongle Up",
                            LinkKind::KDcan => "Cable Connected",
                        }
                    } else {
                        "Not Connected"
                    };
                    pill(ui, self.connected, label);
                    ui.separator();
                    if !self.link.is_cable() && !self.on_car {
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 175, 60),
                            egui::RichText::new("[Relay]").small().strong(),
                        )
                        .on_hover_text("Relay ignition mode is active (Advanced -> RELAY / IGNITION).");
                        ui.add_space(4.0);
                    }
                    let ign_txt = match self.ign {
                        Some(true) => "On",
                        Some(false) => "Off",
                        None => "N/A",
                    };
                    monitor_rtl(ui, "Ignition", self.ign, ign_txt);
                    ui.add_space(8.0);
                    let batt_txt = match (self.batt, self.batt_v) {
                        (Some(_), Some(v)) => format!("{v:.1}V"), // Gauge.S: real 12V-in reading
                        (Some(true), None) => "On".to_string(),   // cable: present (no KL30 voltage to read)
                        (Some(false), None) => "Off".to_string(),
                        (None, _) => "N/A".to_string(),
                    };
                    monitor_rtl(ui, "Battery", self.batt, &batt_txt);
                    if let Some(ref lbl) = self.rbl_label {
                        ui.add_space(8.0);
                        pill(ui, true, lbl);
                    }
                });
            });
            ui.add_space(4.0);
        });

        let adv_id = egui::Id::new("advanced_section");
        let adv_open = self.adv_open;
        let (panel_id, default_w) = if adv_open { ("actions_adv", 340.0) } else { ("actions", 200.0) };
        egui::SidePanel::left(panel_id)
            .resizable(true)
            .default_width(default_w)
            .width_range(170.0..=560.0)
            .show(ctx, |ui| {
            // Free = not busy and no live Bootloader or Mfg Diag session holding the port.
            let session_active = self.rbl_cmd.is_some();
            let rbl_on = session_active && self.session_kind == LiveSession::Bootloader;
            let mfg_on = session_active && self.session_kind == LiveSession::MfgDiag;
            let busy_free = !self.busy && !session_active;
            let cable = self.link.is_cable();
            // On a K+DCAN cable only the K-line path works: relay, A5 ADC, CAN, and firmware flash
            // are unavailable, so those buttons use `idle` (disabled on a cable) while cable-capable
            // K-line / own-device actions use `idle_k`. Bootloader-capable actions (`rbl_action_ok`)
            // stay enabled during a live Bootloader session; MFG EXEC (`mfg_action_ok`) stays enabled
            // during a live Mfg Diag session and routes straight into it with zero ignition cycles!
            let idle = busy_free && !cable;
            let idle_k = busy_free;
            let rbl_action_ok = !self.busy && !mfg_on;
            #[cfg(feature = "dev-tools")]
            let mfg_action_ok = !self.busy && !rbl_on;
            // The "external ignition edge" flag the mfg ops take: on a cable it's auto-respond-to-ignition
            // (default on); on the Gauge.S it's on-car mode (default on = manual key cycle).
            let auto_ign = if cable { self.auto_ign } else { self.on_car };
            // Scroll only when the controls overflow a short window; the bar auto-hides otherwise.
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let big = egui::vec2(ui.available_width(), 30.0);

            ui.add_space(8.0);
            ui.label(egui::RichText::new("CONNECTION").weak().small());
            // Interface selector: Gauge.S dongle (full features) or a generic K+DCAN FTDI cable (K-line only).
            // The choice is remembered across launches (saved to ~/.e46-mk60-tool/interface).
            ui.horizontal(|ui| {
                ui.label("Interface");
                ui.add_enabled_ui(idle_k, |ui| {
                    egui::ComboBox::from_id_salt("iface_sel")
                        .selected_text(egui::RichText::new(self.link.label()).small())
                        .width(112.0)
                        .show_ui(ui, |ui| {
                            let mut picked = false;
                            picked |= ui.selectable_value(&mut self.link, LinkKind::GaugeS, "Gauge.S").clicked();
                            picked |= ui.selectable_value(&mut self.link, LinkKind::KDcan, "K+DCAN Cable").clicked();
                            if picked {
                                save_interface(self.link); // remember it for next launch
                            }
                        });
                });
            });
            if cable {
                ui.label(
                    egui::RichText::new("Cable: K-line only (no ignition control or CAN)")
                        .weak()
                        .small(),
                );
            }
            ui.horizontal(|ui| {
                ui.label("Port");
                // Always selectable when not busy (even on a cable) - picking the right port is how you
                // disambiguate a Gauge.S and a cable that are both plugged in.
                ui.add_enabled_ui(idle_k, |ui| {
                    egui::ComboBox::from_id_salt("port_sel")
                        .selected_text(egui::RichText::new(port_label(&self.port)).small())
                        .width(112.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.port, "auto".to_string(), "Auto (Detect)");
                            for (name, product) in &self.ports {
                                let base = name.rsplit('/').next().unwrap_or(name);
                                let label = match product {
                                    Some(p) => format!("{base} - {p}"),
                                    None => base.to_string(),
                                };
                                ui.selectable_value(&mut self.port, name.clone(), label);
                            }
                            if self.ports.is_empty() {
                                ui.weak("(No USB Ports)");
                            }
                        });
                });
            });
            ui.label(
                egui::RichText::new(if cable { "Baud: K-Line (Per Op)" } else { "Baud: 921600" })
                    .monospace()
                    .small(),
            );
            ui.add_space(6.0);
            if ui.add_enabled(idle_k, egui::Button::new("Ping").min_size(big)).clicked() {
                self.start(Action::Ping, |br, tx| {
                    let info = br.ping()?;
                    let _ = tx.send(Msg::Info(info));
                    Ok(())
                });
            }

            // ---- DUMP ----
            ui.add_space(12.0);
            ui.label(egui::RichText::new("DUMP").weak().small());
            // One click dumps the whole MK60 flash window (256 / 384 / 512 KB, auto-sized).
            // Tries Layer 2 Recovery Bootloader first (immune to the 180 ms cold-boot knock shift),
            // falling back to OEM mfg mode on stock modules. Defaults to stepped-up K-line
            // (auto-negotiating the fastest stable K-line baud); Gauge.S users can check
            // "Fast dump over CAN" for 500 kbps CAN.
            let use_can_dump = !cable && self.fast_dump_can;
            let dump_hover = if use_can_dump {
                "Dump the MK60 flash window into a .bin over 500 kbps CAN (tries Recovery Bootloader first, falling back to OEM mfg mode on stock modules). Progress shows in the right pane; cancel with the top-bar X."
            } else {
                "Dump the MK60 flash window into a .bin over K-line, automatically negotiating the fastest stable K-line baud (tries Recovery Bootloader first, falling back to OEM mfg mode on stock modules). Progress shows in the right pane; cancel with the top-bar X."
            };
            if ui.add_enabled(rbl_action_ok, egui::Button::new("Dump Binary").min_size(big))
                .on_hover_text(dump_hover)
                .clicked()
            {
                let cancel = self.cancel.clone();
                if rbl_on {
                    self.log("Dump Binary: dumping directly from active Bootloader Session...".to_string());
                    self.send_rbl_cmd(Action::MfgDump, RblCmd::Dump { cancel });
                } else {
                    self.log(if use_can_dump {
                        "Dump Binary (CAN fast): probing Recovery Bootloader / OEM mfg, full flash window over 500 kbps CAN. Cancel with the top-bar X."
                    } else {
                        "Dump Binary (K-line): probing Recovery Bootloader / OEM mfg (auto-negotiating fastest K-line baud), full flash window. Cancel with the top-bar X."
                    });
                    self.start(Action::MfgDump, move |br, tx| {
                        let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                        let data = rbl::dump_binary_op(
                            br, use_can_dump, 500, 10000, 40, 4, auto_ign, &cancel, &mut sink,
                        )?;
                        let _ = tx.send(Msg::DumpData(data));
                        Ok(())
                    });
                }
            }
            // Fast dump over CAN (Gauge.S only; defaults off): use 500 kbps CAN instead of stepped-up K-line.
            if !cable {
                ui.add_enabled(idle_k, egui::Checkbox::new(&mut self.fast_dump_can, "Fast Dump Over CAN"))
                    .on_hover_text("Stream flash over 500 kbps CAN (Gauge.S only). Leave unchecked to use K-line (automatically negotiates the fastest stable K-line baud).");
            }

            // ---- FLASH ----
            ui.add_space(12.0);
            ui.label(egui::RichText::new("FLASH").weak().small());
            let use_can_flash = !cable && self.fast_flash_can;
            if ui
                .add_enabled(rbl_action_ok, egui::Button::new("Install/Update Bootloader").min_size(big))
                .on_hover_text(
                    "Install the persistent MK60 Recovery Bootloader (automatically backing up full stock flash + shadow rows first, with an optional Block 0 boot hook prompt), update an older bootloader in-place, or recover a module via the transient SRAM SBL.",
                )
                .clicked()
            {
                self.kick_repaint();
                let transport_lbl = if use_can_flash { "Fast CAN (500 kbps)" } else { "K-line (auto-baud)" };
                let backup_dir = rbl::mk60_backup_dir();
                if rbl_on {
                    self.log("Install/Update Bootloader: checking version & hook state on active Bootloader Session...".to_string());
                    self.send_rbl_cmd(
                        Action::SblInstall,
                        RblCmd::Update { backup_dir, kline_only: !use_can_flash },
                    );
                } else {
                    let ok = rfd::MessageDialog::new()
                        .set_level(rfd::MessageLevel::Info)
                        .set_title("Install / Update Recovery Bootloader")
                        .set_description(format!(
                            "Transport: {transport_lbl}\n\n\
                             - If the Recovery Bootloader is already installed and outdated, it will be updated in-place (Block 0 untouched).\n\
                             - If not yet installed, this backs up full stock flash + shadow rows to:\n  {}\n  verifies hardware guards, flashes & self-tests the Recovery Bootloader, then asks whether to also add the Block 0 boot hook.\n\n\
                             Continue?",
                            backup_dir.display()
                        ))
                        .set_buttons(rfd::MessageButtons::OkCancelCustom(
                            "Continue".to_owned(),
                            "Cancel".to_owned(),
                        ))
                        .show();
                    if primary_chosen(ok, "Continue") {
                        self.log(format!(
                            "Install/Update Bootloader ({transport_lbl}): starting (backups -> {})...",
                            backup_dir.display()
                        ));
                        let cancel = self.cancel.clone();
                        self.start(Action::SblInstall, move |br, tx| {
                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                            let tx_p = tx.clone();
                            rbl::sbl_install_or_update_op(
                                br,
                                &backup_dir,
                                None,
                                500,
                                10000,
                                40,
                                4,
                                auto_ign,
                                !use_can_flash,
                                false,
                                &cancel,
                                move |s| prompt_boot_hook_blocking(&tx_p, s),
                                &mut sink,
                            )
                        });
                    }
                }
            }
            if rbl_on {
                #[cfg(feature = "dev-tools")]
                if !self.link.is_cable()
                    && ui
                        .add_enabled(!self.busy, egui::Button::new("Boot to Mfg Diag").min_size(big))
                        .on_hover_text(
                            "Jump directly from the Recovery Bootloader into the OEM manufacturing diagnostic protocol (REBOOT mode=0 + immediate knock, zero ignition cycle) and hold the session alive for MFG EXEC.",
                        )
                        .clicked()
                {
                    self.log("Boot to Mfg Diag: jumping from Bootloader straight into OEM manufacturing diag protocol...".to_string());
                    self.send_rbl_cmd(Action::SblBootMfg, RblCmd::BootMfg);
                }
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Exit Bootloader").min_size(big))
                    .on_hover_text("Send REBOOT(mode=0) to resume the normal application while keeping ignition/relay ON.")
                    .clicked()
                {
                    self.stop_rbl_session();
                }
            } else if mfg_on {
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Exit Mfg Diag").min_size(big))
                    .on_hover_text("Jump back from OEM manufacturing diagnostic mode into the Recovery Bootloader via RAM stub (zero ignition cycle).")
                    .clicked()
                {
                    self.rbl_label = Some("Returning to Bootloader...".into());
                    self.send_rbl_cmd(Action::SblBoot, RblCmd::Exit);
                }
            } else if ui
                .add_enabled(idle_k, egui::Button::new("Boot to Bootloader").min_size(big))
                .on_hover_text(
                    "Connect to the MK60 Recovery Bootloader and hold the session live (tries the 9600-baud boot-hook knock first; if no hook is installed, enters OEM mfg and jumps via a tiny RAM stub). Dump Binary, Flash Binary, Install/Update, and Delete Bootloader then run with zero extra ignition cycles.",
                )
                .clicked()
            {
                self.start_rbl_session(auto_ign, !use_can_flash);
            }
            if ui
                .add_enabled(rbl_action_ok, egui::Button::new("Flash Binary").min_size(big))
                .on_hover_text(
                    "Flash a 256 KB or 512 KB MK60 .bin via the installed Recovery Bootloader (uses active Bootloader Session if open; otherwise tries 9600-baud knock then OEM mfg + RAM jump stub). Auto-checks bootloader version and preserves current Block 0 hook state & shadow rows.",
                )
                .clicked()
            {
                self.kick_repaint();
                let transport_lbl = if rbl_on {
                    self.rbl_label.as_deref().unwrap_or("Active Bootloader Session").to_string()
                } else if use_can_flash {
                    "Fast CAN (500 kbps)".to_string()
                } else {
                    "K-line (auto-baud)".to_string()
                };
                match rfd::FileDialog::new()
                    .set_title("Select MK60 binary (.bin) to flash")
                    .add_filter("MK60 binary", &["bin"])
                    .pick_file()
                {
                    Some(path) => {
                        match std::fs::read(&path)
                            .map_err(|e| anyhow::anyhow!("Could not read {}: {e}", path.display()))
                            .and_then(|raw| rbl::validate_flash_image(&raw))
                        {
                            Ok((flash_size, _)) => {
                                let ok = rfd::MessageDialog::new()
                                    .set_level(rfd::MessageLevel::Warning)
                                    .set_title("Flash MK60 Binary")
                                    .set_description(format!(
                                        "File: {}\nSize: {} KB\nTransport: {transport_lbl}\n\n\
                                         Only modified blocks will be erased and reprogrammed (preserving your current Block 0 hook state and Bank 0/1 shadow rows).\n\n\
                                         Start flashing?",
                                        path.display(),
                                        flash_size / 1024
                                    ))
                                    .set_buttons(rfd::MessageButtons::OkCancelCustom(
                                        "Flash".to_owned(),
                                        "Cancel".to_owned(),
                                    ))
                                    .show();
                                if primary_chosen(ok, "Flash") {
                                    let backup_dir = rbl::mk60_backup_dir();
                                    self.log(format!(
                                        "Flash Binary ({transport_lbl}): flashing {} ({} KB)...",
                                        path.display(),
                                        flash_size / 1024
                                    ));
                                    if rbl_on {
                                        self.send_rbl_cmd(
                                            Action::SblFlash,
                                            RblCmd::Flash {
                                                path,
                                                backup_dir,
                                                kline_only: !use_can_flash,
                                            },
                                        );
                                    } else {
                                        self.start(Action::SblFlash, move |br, tx| {
                                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                                            let tx_prompt = tx.clone();
                                            let tx_b0 = tx.clone();
                                            rbl::sbl_flash_interactive_op(
                                                br,
                                                &path,
                                                &backup_dir,
                                                true,
                                                auto_ign,
                                                500,
                                                10000,
                                                true,
                                                !use_can_flash,
                                                None,
                                                move |sess, st| prompt_outdated_rbl_blocking(&tx_prompt, sess, st),
                                                move |sess, info| prompt_block0_change_blocking(&tx_b0, sess, info),
                                                &mut sink,
                                            )
                                        });
                                    }
                                }
                            }
                            Err(e) => {
                                self.log(format!("Flash Binary refused ({}): {e}", path.display()));
                                rfd::MessageDialog::new()
                                    .set_level(rfd::MessageLevel::Error)
                                    .set_title("Invalid MK60 binary")
                                    .set_description(format!(
                                        "Cannot flash {}:\n\n{e}",
                                        path.display()
                                    ))
                                    .set_buttons(rfd::MessageButtons::Ok)
                                    .show();
                            }
                        }
                    }
                    None => self.log("Flash Binary cancelled (no file selected)."),
                }
            }
            if !cable {
                ui.add_enabled(idle_k, egui::Checkbox::new(&mut self.fast_flash_can, "Fast Flash Over CAN"))
                    .on_hover_text("Transfer flash data over 500 kbps CAN (Gauge.S only). Leave unchecked to use K-line (auto-negotiates the fastest stable K-line baud).");
            }

            // ---- ADVANCED (everything else; collapsed by default) ----
            // Use an UNINDENTED collapsing body so full-width buttons don't grow the side panel.
            // Only render the body once `panel_id` has switched to `"actions_adv"` so `"actions"`
            // keeps its compact collapsed width and snaps right back when Advanced closes.
            ui.add_space(12.0);
            let mut adv_state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), adv_id, false);
            adv_state.set_open(self.adv_open);
            let adv_header = adv_state.show_header(ui, |ui| {
                ui.label(egui::RichText::new("Advanced").strong());
            });
            let adv_now_open = adv_header.is_open();
            if adv_now_open != self.adv_open {
                self.adv_open = adv_now_open;
                ctx.request_repaint();
            }
            if adv_open && adv_now_open {
            adv_header.body_unindented(|ui| {

            // 1. BOOTLOADER
            ui.add_space(12.0);
            ui.label(egui::RichText::new("BOOTLOADER").weak().small());
            let use_can_selftest = !cable && self.fast_selftest_can;
            if ui
                .add_enabled(rbl_action_ok, egui::Button::new("Run Self Test").min_size(big))
                .on_hover_text(
                    "Read-only 4-part Bootloader Self-Test (zero flash writes, verbose retry logging): PING x 2 Safety ASIC liveness, RBL3 header & all-block CRC_BLOCK, shadow-row 2x consistency, and 64 x 512 B (32 KB) interleaved LOAD_BUF + READ_MEM/CRC_BLOCK stress test. Uses active Bootloader Session if open; otherwise connects to the installed flash bootloader.",
                )
                .clicked()
            {
                if rbl_on {
                    self.log("Run Self Test: running 4-part read-only self-test on active Bootloader Session...".to_string());
                    self.send_rbl_cmd(Action::SblSelfTest, RblCmd::SelfTest);
                } else {
                    let tr_lbl = if use_can_selftest { "Fast CAN (500 kbps)" } else { "K-line (auto-baud)" };
                    self.log(format!(
                        "Run Self Test ({tr_lbl}): connecting to flash Recovery Bootloader (read-only, zero flash writes)..."
                    ));
                    self.start(Action::SblSelfTest, move |br, tx| {
                        let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                        rbl::sbl_self_test_auto_op(
                            br,
                            500,
                            10000,
                            auto_ign,
                            !use_can_selftest,
                            &mut sink,
                        )
                    });
                }
            }
            if !cable {
                ui.add_enabled(idle_k, egui::Checkbox::new(&mut self.fast_selftest_can, "Self-Test Over CAN"))
                    .on_hover_text("Run standalone Self Test over 500 kbps CAN (Gauge.S only). When a Bootloader Session is already open, Run Self Test uses that session's active transport.");
            }
            if ui
                .add_enabled(rbl_action_ok, egui::Button::new("Install Boot Hook").min_size(big))
                .on_hover_text(
                    "Installs ONLY the Block 0 boot hook by talking directly to an already-installed flash Recovery Bootloader (never uses a RAM SBL). Verifies RBL3 CRC/parity, runs the 4-part live self-test, backs up stock Block 0 & Bank 0 shadow, and refuses if no valid bootloader is installed.",
                )
                .clicked()
            {
                self.kick_repaint();
                let ok = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Info)
                    .set_title("Install Block 0 Boot Hook?")
                    .set_description(
                        "This connects directly to the Recovery Bootloader already installed in flash (never uses a RAM SBL), verifies its CRC/parity and runs the 4-part live self-test, backs up stock Block 0 + Bank 0 shadow, and installs the Block 0 boot hook.\n\n\
                         If no valid Recovery Bootloader is installed in flash, nothing will be modified. Continue?",
                    )
                    .set_buttons(rfd::MessageButtons::OkCancelCustom(
                        "Install Boot Hook".to_owned(),
                        "Cancel".to_owned(),
                    ))
                    .show();
                if primary_chosen(ok, "Install Boot Hook") {
                    let backup_dir = rbl::mk60_backup_dir();
                    self.log("Install Boot Hook: connecting to flash Recovery Bootloader and running pre-hook verification...".to_string());
                    if rbl_on {
                        self.send_rbl_cmd(
                            Action::SblInstallHook,
                            RblCmd::InstallHook { backup_dir },
                        );
                    } else {
                        self.start(Action::SblInstallHook, move |br, tx| {
                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                            rbl::sbl_install_hook_auto_op(
                                br,
                                &backup_dir,
                                500,
                                10000,
                                auto_ign,
                                true,
                                &mut sink,
                            )
                        });
                    }
                }
            }
            if ui
                .add_enabled(rbl_action_ok, egui::Button::new("Delete Bootloader").min_size(big))
                .on_hover_text(
                    "Checks that the Recovery Bootloader is present in the second-to-last block, removes the Block 0 boot hook if installed (preserving Bank 0 shadow), and erases the bootloader block back to 0xFF via the transient SRAM SBL. Leaves installed application firmware untouched.",
                )
                .clicked()
            {
                self.kick_repaint();
                let ok = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Warning)
                    .set_title("Delete Recovery Bootloader?")
                    .set_description(
                        "This checks if the Recovery Bootloader is installed in the second-to-last block, removes the Block 0 boot hook if installed (preserving the Bank 0 shadow row), and erases the bootloader block cleanly back to 0xFF.\n\n\
                         Your currently flashed firmware (stock or custom) will remain untouched; if you want to return to stock firmware, flash your stock backup first. Continue?",
                    )
                    .set_buttons(rfd::MessageButtons::OkCancelCustom(
                        "Delete Bootloader".to_owned(),
                        "Cancel".to_owned(),
                    ))
                    .show();
                if primary_chosen(ok, "Delete Bootloader") {
                    let backup_dir = rbl::mk60_backup_dir();
                    self.log("Delete Bootloader: verifying RBL3 presence, removing Block 0 boot hook (if present), and erasing bootloader block...".to_string());
                    if rbl_on {
                        self.send_rbl_cmd(
                            Action::SblDelete,
                            RblCmd::Delete { backup_dir, kline_only: true },
                        );
                    } else {
                        self.start(Action::SblDelete, move |br, tx| {
                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                            rbl::sbl_uninstall_auto_op(
                                br,
                                &backup_dir,
                                500,
                                10000,
                                auto_ign,
                                true,
                                &mut sink,
                            )
                        });
                    }
                }
            }

            // 2. CHECKSUM (offline MK60 MISR verifier & fixer — works even with no hardware connected)
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("CHECKSUM").weak().small());
            if ui
                .add(egui::Button::new("Fix Checksum").min_size(big))
                .on_hover_text("Offline: pick an MK60 .bin image, verify all MISR-32 check words (Range 1 + Range 2), and if any mismatch, fix them and save as <name>_checksummed.bin.")
                .clicked()
            {
                if let Some(in_path) = rfd::FileDialog::new()
                    .set_title("Select MK60 .bin to verify / fix MISR checksum")
                    .add_filter("MK60 binary", &["bin"])
                    .pick_file()
                {
                    match std::fs::read(&in_path) {
                        Ok(mut buf) => match rbl::verify_and_fix_misr(&mut buf) {
                            Ok(report) => {
                                self.log(format!(
                                    "Fix Checksum: {} ({} B, MISR table @ 0x{:06X}, {})",
                                    in_path.display(),
                                    buf.len(),
                                    report.table_addr,
                                    if report.inclusive_end { "inclusive-end" } else { "exclusive-end" }
                                ));
                                for r in &report.ranges {
                                    let st = if r.ok { "OK" } else { "FIXED" };
                                    self.log(format!(
                                        "  [{}] [0x{:06X}, 0x{:06X}) stored=0x{:08X} computed=0x{:08X} {st}",
                                        r.index, r.start, r.end_excl, r.stored, r.computed
                                    ));
                                }
                                if report.all_ok() {
                                    self.log("Fix Checksum: all MISR checksums are already valid — no changes needed.");
                                    rfd::MessageDialog::new()
                                        .set_level(rfd::MessageLevel::Info)
                                        .set_title("Checksums OK")
                                        .set_description(format!(
                                            "All {} MISR checksum(s) in {} are already valid — no changes needed.",
                                            report.ranges.len(),
                                            in_path.file_name().and_then(|s| s.to_str()).unwrap_or("file")
                                        ))
                                        .show();
                                } else {
                                    let stem = in_path.file_stem().and_then(|s| s.to_str()).unwrap_or("mk60");
                                    let default_name = format!("{stem}_checksummed.bin");
                                    let mut dlg = rfd::FileDialog::new()
                                        .set_title("Save checksummed MK60 .bin")
                                        .set_file_name(&default_name)
                                        .add_filter("MK60 binary", &["bin"]);
                                    if let Some(parent) = in_path.parent() {
                                        dlg = dlg.set_directory(parent);
                                    }
                                    if let Some(out_path) = dlg.save_file() {
                                        match std::fs::write(&out_path, &buf) {
                                            Ok(()) => {
                                                self.log(format!(
                                                    "Fix Checksum: fixed {} MISR check word(s) and saved {}.",
                                                    report.mismatched_count(),
                                                    out_path.display()
                                                ));
                                            }
                                            Err(e) => {
                                                self.log(format!("Fix Checksum: failed to write {}: {e}", out_path.display()));
                                            }
                                        }
                                    } else {
                                        self.log("Fix Checksum: save cancelled.");
                                    }
                                }
                            }
                            Err(e) => {
                                self.log(format!("Fix Checksum failed ({}): {e}", in_path.display()));
                                rfd::MessageDialog::new()
                                    .set_level(rfd::MessageLevel::Error)
                                    .set_title("Checksum check failed")
                                    .set_description(format!("Could not verify {}:\n\n{e}", in_path.display()))
                                    .show();
                            }
                        },
                        Err(e) => {
                            self.log(format!("Fix Checksum: could not read {}: {e}", in_path.display()));
                        }
                    }
                }
            }

            // 3. RELAY / IGNITION
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("RELAY / IGNITION").weak().small());
            // Segmented ignition-control toggle (global across DUMP, FLASH, and MFG EXEC).
            // Always defaults on launch to Manual (Gauge.S) / Auto-Respond to Ignition (K+DCAN cable).
            ui.add_enabled_ui(idle_k, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    let w = ((ui.available_width() - ui.spacing().item_spacing.x) / 2.0).max(40.0);
                    let bsize = egui::vec2(w, 30.0);
                    if !cable {
                        if toggle_button(ui, self.on_car, "Manual", bsize)
                            .on_hover_text("Cycle ignition by hand (default on a live car): the dongle senses the ignition-on edge on A5 and knocks — no relay needed.")
                            .clicked()
                        {
                            self.on_car = true;
                        }
                        if toggle_button(ui, !self.on_car, "Relay", bsize)
                            .on_hover_text("Bench relay mode: the dongle switches ignition itself via a wired relay (low-trigger on EE, ignition feedback on A5).")
                            .clicked()
                            && self.on_car
                            && confirm_disable_cycle_ignition()
                        {
                            self.on_car = false;
                        }
                    } else {
                        if toggle_button(ui, self.auto_ign, "Auto-Respond to Ignition", bsize)
                            .on_hover_text("Auto-Respond to Ignition (default): time the knock to the sensed OBD pin 1 ignition edge.")
                            .clicked()
                        {
                            self.auto_ign = true;
                        }
                        if toggle_button(ui, !self.auto_ign, "Manual", bsize)
                            .on_hover_text("Blast the knock while you cycle the key (only use if your cable does not report OBD pin 1 ignition).")
                            .clicked()
                            && self.auto_ign
                            && confirm_disable_auto_ign()
                        {
                            self.auto_ign = false;
                        }
                    }
                });
            });
            if !cable {
                let relay_ok = idle && self.batt != Some(false);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    let w = ((ui.available_width() - ui.spacing().item_spacing.x) / 2.0).max(40.0);
                    let bsize = egui::vec2(w, 30.0);
                    if ui.add_enabled(relay_ok, egui::Button::new("Relay ON").min_size(bsize))
                        .on_hover_text("Energise the relay (ignition on). Needs 12 V on the board's main input.")
                        .clicked()
                    {
                        self.start(Action::RelayOn, move |br, tx| {
                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                            ops::relay_on_checked(br, &mut sink).map(|_| ())
                        });
                    }
                    if ui.add_enabled(idle, egui::Button::new("Relay OFF").min_size(bsize)).clicked() {
                        self.start(Action::RelayOff, move |br, tx| {
                            let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                            ops::relay_set(br, false, &mut sink)
                        });
                    }
                });
                if self.batt == Some(false) {
                    ui.label(egui::RichText::new("Relay Disabled: No 12 V on Main Input").weak().small());
                }
                if ui.add_enabled(idle, egui::Button::new("Read Ignition Status").min_size(big))
                    .on_hover_text("Read the A5 ignition-feedback pin (Gauge.S only).")
                    .clicked()
                {
                    self.start(Action::AdcRead, move |br, tx| {
                        let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                        ops::adc_read(br, &mut sink)
                    });
                }
            }

            // 4. KWP (K-line only, dev-tools)
            #[cfg(feature = "dev-tools")]
            {
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("KWP").weak().small());
            ui.horizontal(|ui| {
                ui.label("KWP");
                let w = (ui.available_width() - 8.0).max(60.0);
                ui.add_enabled(
                    idle_k,
                    egui::TextEdit::singleline(&mut self.kwp_bytes)
                        .desired_width(w)
                        .hint_text("1A 94")
                        .font(egui::TextStyle::Monospace),
                );
            });
            if ui.add_enabled(idle_k, egui::Button::new("Send KWP").min_size(big)).clicked() {
                match ops::parse_hex_bytes(&self.kwp_bytes) {
                    Ok(raw) => self.send_kwp(raw),
                    Err(e) => self.log(format!("bad KWP bytes: {e}")),
                }
            }
            }

            // 5. CAN (Gauge.S only)
            if !cable {
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.label(egui::RichText::new("CAN").weak().small());
                ui.horizontal(|ui| {
                    ui.label("Time (ms)");
                    ui.add_enabled(
                        idle,
                        egui::TextEdit::singleline(&mut self.scan_ms)
                            .desired_width(60.0)
                            .font(egui::TextStyle::Monospace),
                    );
                });
                let scan_ms = self.scan_ms.parse::<u64>().unwrap_or(3000);
                #[cfg(feature = "dev-tools")]
                if ui.add_enabled(idle, egui::Button::new("Sniff").min_size(big)).clicked() {
                    self.can.clear();
                    self.show_can_monitor = true;
                    self.log(format!("Sniffing for {scan_ms} ms."));
                    let dur = Duration::from_millis(scan_ms);
                    self.start(Action::Sniff, move |br, tx| {
                        let mut sink = |e: Event| {
                            let _ = tx.send(Msg::Event(e));
                        };
                        let ids = ops::sniff(br, dur, &mut sink)?;
                        let _ = tx.send(Msg::Event(Event::Log(format!("Saw {} IDs.", ids.len()))));
                        Ok(())
                    });
                }
                if ui.add_enabled(idle, egui::Button::new("Wake + Sniff + Decode").min_size(big)).clicked() {
                    self.can.clear();
                    self.show_can_monitor = true;
                    self.log(format!("Waking the MK60, then decoding its telemetry for {scan_ms} ms."));
                    let dur = Duration::from_millis(scan_ms);
                    self.start(Action::CanMonitor, move |br, tx| {
                        let mut sink = |e: Event| {
                            let _ = tx.send(Msg::Event(e));
                        };
                        ops::can_monitor(br, dur, true, &mut sink)?;
                        Ok(())
                    });
                }
            }

            // 6. NVM (K-line: works on both Gauge.S and K+DCAN cable)
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("NVM").weak().small());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Base").small().weak());
                ui.add_enabled(
                    idle_k,
                    egui::TextEdit::singleline(&mut self.nvm_restore_base)
                        .desired_width(52.0)
                        .font(egui::TextStyle::Monospace),
                );
            });
            if ui.add_enabled(idle_k, egui::Button::new("Dump NVM (0x23)").min_size(big)).clicked() {
                let dir = e46_mk60_tool_core::ops::dumps_dir();
                self.log(format!("Dumping raw NVM 0x000..0x1FF to {dir} and logging the hex."));
                self.start(Action::DumpNvm, move |br, tx| {
                    let mut sink = |e: Event| {
                        let _ = tx.send(Msg::Event(e));
                    };
                    ops::dump_nvm(br, &mut sink)
                });
            }
            if ui.add_enabled(idle_k, egui::Button::new("Restore NVM From File").min_size(big)).clicked() {
                let dir = e46_mk60_tool_core::ops::dumps_dir();
                match rfd::FileDialog::new()
                    .set_title("Restore ECU NVM from .bin")
                    .set_directory(&dir)
                    .add_filter("binary", &["bin"])
                    .pick_file()
                {
                    Some(path) => {
                        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
                        let (mut fname_base, expected_len) = parse_restore_base(&fname);
                        if fname_base.is_none()
                            && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0x200
                        {
                            fname_base = Some(0x000);
                        }
                        let field_default = {
                            let t = self.nvm_restore_base.trim();
                            t.is_empty() || parse_hex(t) == Some(0)
                        };
                        let base: u16 = if !field_default {
                            let b = parse_hex(&self.nvm_restore_base).unwrap_or(0) as u16;
                            if let Some(fb) = fname_base {
                                if fb != b {
                                    self.log(format!("Note: filename suggests base 0x{fb:03X} but the base field says 0x{b:03X}; using the field."));
                                }
                            }
                            b
                        } else if let Some(fb) = fname_base {
                            self.nvm_restore_base = format!("0x{fb:03X}");
                            fb
                        } else {
                            0
                        };
                        if let (Some(exp), Ok(meta)) = (expected_len, std::fs::metadata(&path)) {
                            let actual = meta.len() as usize;
                            if actual != exp {
                                self.log(format!("Warning: filename implies {exp} byte(s) but the file is {actual} byte(s)."));
                            }
                        }
                        let p = path.display().to_string();
                        self.log(format!("Restoring NVM from {p} at base 0x{base:03X}."));
                        self.start(Action::RestoreNvm, move |br, tx| {
                            let mut sink = |e: Event| {
                                let _ = tx.send(Msg::Event(e));
                            };
                            ops::restore_nvm(br, &p, base, &mut sink)
                        });
                    }
                    None => self.log("Restore cancelled (no file picked)."),
                }
            }

            // 7. GAUGE.S FIRMWARE (Gauge.S only)
            if !cable {
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.label(egui::RichText::new("GAUGE.S FIRMWARE").weak().small());
                if ui.add_enabled(idle, egui::Button::new("Flash Firmware").min_size(big)).clicked() {
                    self.flash_clicked();
                }
                if ui.add_enabled(idle, egui::Button::new("Back Up FW").min_size(big)).clicked() {
                    self.backup_clicked();
                }
                ui.indent("backups_group", |ui| {
                    if self.backups.is_empty() {
                        ui.label(egui::RichText::new("No Backups Yet").weak().small());
                    } else {
                        let n = self.backups.len();
                        let sel_text = self
                            .backups
                            .get(self.restore_sel)
                            .map(|b| b.display())
                            .unwrap_or_default();
                        egui::ComboBox::from_id_salt("restore_sel")
                            .width(ui.available_width())
                            .selected_text(egui::RichText::new(elide(&sel_text, 22)).small())
                            .show_ui(ui, |ui| {
                                ui.set_max_width(220.0);
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                                for i in 0..n {
                                    let text = egui::RichText::new(self.backups[i].display()).small();
                                    if ui.selectable_label(self.restore_sel == i, text).clicked() {
                                        self.restore_sel = i;
                                    }
                                }
                            });
                        ui.horizontal(|ui| {
                            if ui.add_enabled(idle, egui::Button::new("Restore")).clicked() {
                                self.restore_clicked();
                            }
                            if ui.add_enabled(idle, egui::Button::new("Delete")).clicked() {
                                self.delete_selected_backup();
                            }
                        });
                    }
                });
            }

            // 8. MFG EXEC (dev-tools)
            #[cfg(feature = "dev-tools")]
            {
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("MFG EXEC").weak().small());
            let selected_example = &ASM_EXAMPLES[self.exec_example_idx];
            ui.horizontal(|ui| {
                ui.label("Routine:");
                ui.add_enabled_ui(mfg_action_ok, |ui| {
                    egui::ComboBox::from_id_salt("exec_example")
                        .width(ui.available_width())
                        .selected_text(selected_example.label)
                        .show_ui(ui, |ui| {
                            for (i, ex) in ASM_EXAMPLES.iter().enumerate() {
                                if ui.selectable_label(self.exec_example_idx == i, ex.label).clicked()
                                    && i != self.exec_example_idx
                                {
                                    self.exec_example_idx = i;
                                    self.exec_routine = ex.source.to_string();
                                    self.exec_loop = ex.loop_mode;
                                    self.exec_loop_sink = ex.sink;
                                    self.exec_args = ex.args.to_string();
                                    self.exec_no_mailbox = false;
                                }
                            }
                        })
                        .response
                        .on_hover_text("Choose a built-in read-only M-CORE routine from bench/examples/asm/ (auto-sets Loop/Data/Args), or select Blank Scaffold (Custom) to enter custom assembly or hex.");
                });
            });
            ui.horizontal(|ui| {
                ui.add_enabled(mfg_action_ok, egui::Checkbox::new(&mut self.exec_loop, "Loop"))
                    .on_hover_text("Re-exec a self-advancing routine until it flags DONE: the host writes the args once (arg0 = initial cursor, arg1 = end), then loops { exec, drain this pass's data } - the routine owns and advances its own cursor; the host never rewrites it. Loop is a LOOPER, not a dumper: what happens to each pass's data is the Data selector's job. Unchecked = a single exec (one window) that reads the whole mailbox back.");
                ui.add_enabled(mfg_action_ok, egui::TextEdit::singleline(&mut self.exec_args).desired_width(230.0).font(egui::TextStyle::Monospace).hint_text("Mailbox Args"))
                    .on_hover_text("Mailbox args, comma-separated 0x-hex words -> arg0..arg3 at MBOX+0x00..0x0F, read by the routine from (r5,0)/(r5,4)/(r5,8)/(r5,12). Used in BOTH modes. Single-exec: all four are plain inputs (0-4 words; empty = none). Loop mode: arg0 = initial cursor (the routine advances it in place), arg1 = end address, arg2/arg3 = optional extras (e.g. a step). The data buffer (START/END) is derived in-routine (START = MBOX+0x18), so you never type it. At most 4 words; every arg must be 0xXXXX or the run is refused.");
                if self.exec_loop {
                    ui.add_enabled_ui(mfg_action_ok, |ui| {
                        egui::ComboBox::from_id_salt("exec_loop_sink")
                            .selected_text(match self.exec_loop_sink {
                                LoopSink::None => "Data: None",
                                LoopSink::SaveBin => "Data: Save .bin",
                                LoopSink::Sweep => "Data: Sweep",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.exec_loop_sink, LoopSink::SaveBin, "Save .bin (Dump)");
                                ui.selectable_value(&mut self.exec_loop_sink, LoopSink::Sweep, "Sweep (Addr = Value)");
                                ui.selectable_value(&mut self.exec_loop_sink, LoopSink::None, "None (Side Effects)");
                            })
                            .response.on_hover_text("What the loop does with each pass's data buffer. save .bin = collect every pass and save a dump. sweep = read 16-bit big-endian samples and log addr = value using arg0 (start) + arg2 (stride). none = run for side effects, persist nothing (logs a per-pass status line).");
                    });
                }
            });
            if ASM_EXAMPLES[self.exec_example_idx].is_custom {
                ui.label(egui::RichText::new("Routine (M-CORE ASM or Hex Bytes)").small().weak());
                ui.add_enabled(mfg_action_ok, egui::TextEdit::multiline(&mut self.exec_routine)
                    .desired_rows(8)
                    .desired_width(f32::INFINITY)
                    .code_editor())
                    .on_hover_text("M-CORE assembly (newline/';'-separated, '#' = comment) OR raw hex - auto-detected. With mailbox setup (default): the host prepends `r5 = MBOX`, so on entry r5 points at your mailbox - read args (arg0..arg3) from (r5,0..12), derive the data buffer (START = MBOX+0x18), write payload to START, set STATUS=0x55 and COUNT in the header; the host reads it back. With No Mailbox Setup: the code runs verbatim and r5 is not set. Either way keep r0/r2/r15 intact (the 'O' handler checks r2 != 0), use r1/r3-r14 as scratch, end in `jmp r15` (00 CF). Runs ARBITRARY code at the 'O' handler's privilege; the example routine elevates via the SS4 gate. A routine that doesn't return can HANG it (KL30 to recover).");
            }
            ui.horizontal(|ui| {
                ui.add_enabled(mfg_action_ok && !self.exec_loop, egui::Checkbox::new(&mut self.exec_no_mailbox, "No Mailbox Setup"))
                    .on_hover_text("Mailbox setup (default, unchecked): the host discovers this routine's mailbox, passes its address in r5 on entry, fills the derived data-buffer bounds (START/END), runs the routine, then reads the mailbox back - a STATUS/COUNT/PSR header plus COUNT bytes of payload from the data buffer. Check to run the routine RAW: no r5=MBOX, no data buffer, no read-back. Loop mode always sets up the mailbox, so this is ignored there.");
                ui.add_enabled(mfg_action_ok && !self.exec_loop, egui::Checkbox::new(&mut self.exec_verbose, "Verbose"))
                    .on_hover_text("Log the full per-frame K/L/K/O staging transcript (each frame + parsed reply) instead of the one-line summary. For debugging a stage failure. Single-exec only; loop mode always stages quietly.");
            });
            let loop_mode = self.exec_loop;
            let btn_label = if loop_mode { "Mfg Loop Exec Routine" } else { "Mfg Exec Routine (Upload + Run)" };
            let btn_hover = if loop_mode {
                "Loop mode: assemble the routine, write the args once, then repeatedly re-exec the self-advancing routine via the 0xA6 path and append each pass's data until it reports COUNT = 0 (saved to a .bin under the dumps dir). Every address it touches must be CPU-readable - a faulting access traps the stub mid-run and wedges the module (KL30 to recover)."
            } else {
                "Assemble (or parse hex) the routine, set up its mailbox (unless No Mailbox Setup), upload it via the 0xA6 K/L/K/O exec path, run it, and read the mailbox back (STATUS/COUNT/PSR + COUNT data bytes). Arbitrary code at the 'O' handler's privilege - a routine that doesn't return (00 CF) can wedge the module (KL30 to recover)."
            };
            if ui.add_enabled(mfg_action_ok, egui::Button::new(btn_label).min_size(big))
                .on_hover_text(btn_hover)
                .clicked()
            {
                let src = masm::strip_comments(&self.exec_routine);
                let as_hex = looks_like_hex(&src);
                let built = if as_hex {
                    ops::parse_hex_bytes(&src).map_err(|e| e.to_string())
                } else {
                    masm::assemble(&src).map_err(|e| e.to_string())
                };
                match built {
                    Ok(code) if loop_mode => {
                        match parse_hex_args(&self.exec_args) {
                            Ok(args) => {
                                self.log(format!(
                                    "mfg loop-exec-routine: {} ({} bytes) via 0xA6 exec loop, args [{}].",
                                    if as_hex { "hex" } else { "assembled" },
                                    code.len(),
                                    args.iter().map(|a| format!("0x{a:08X}")).collect::<Vec<_>>().join(", ")
                                ));
                                let loop_data = self.exec_loop_sink;
                                if mfg_on {
                                    self.send_rbl_cmd(
                                        Action::MfgLoopExec,
                                        RblCmd::MfgLoop { code, args, data_mode: loop_data },
                                    );
                                } else {
                                    self.start(Action::MfgLoopExec, move |br, tx| {
                                        let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                                        let out = ops::mfg_loop_run(br, 500, 10000, 40, 4, b'0', 4800, 1, auto_ign, &code, &args, loop_data, false, &mut sink)?;
                                        if loop_data == LoopSink::SaveBin {
                                            let _ = tx.send(Msg::DumpData(out));
                                        }
                                        Ok(())
                                    });
                                }
                            }
                            Err(e) => self.log(format!("mfg loop-exec-routine: {e} (write args as 0xXXXX, 0xXXXX, ... - not run).")),
                        }
                    }
                    Ok(code) => {
                        let no_mailbox = self.exec_no_mailbox;
                        let verbose = self.exec_verbose;
                        match parse_hex_args(&self.exec_args) {
                            Ok(args) => {
                                self.log(format!(
                                    "mfg exec-routine: {} ({} bytes) via 0xA6 exec, {}{}. Arbitrary code at the 'O' handler's privilege.",
                                    if as_hex { "hex" } else { "assembled" },
                                    code.len(),
                                    if no_mailbox { "no mailbox setup (raw, no read-back)" } else { "mailbox setup (r5=MBOX, read-back)" },
                                    if no_mailbox || args.is_empty() { String::new() } else {
                                        format!(", args [{}]", args.iter().map(|a| format!("0x{a:08X}")).collect::<Vec<_>>().join(", "))
                                    }
                                ));
                                if mfg_on {
                                    self.send_rbl_cmd(
                                        Action::MfgExecRoutine,
                                        RblCmd::MfgExec { code, no_mailbox, args, verbose },
                                    );
                                } else {
                                    self.start(Action::MfgExecRoutine, move |br, tx| {
                                        let mut sink = |e: Event| { let _ = tx.send(Msg::Event(e)); };
                                        ops::mfg_exec_routine(br, 500, 10000, 40, 4, b'0', 4800, 1, auto_ign, &code, no_mailbox, &args, false, verbose, &mut sink)
                                    });
                                }
                            }
                            Err(e) => self.log(format!("mfg exec-routine: {e} (args: 0xXXXX, 0xXXXX, ... up to 4 - not run).")),
                        }
                    }
                    Err(e) => self.log(format!("mfg exec: {} - {e}", if as_hex { "bad hex" } else { "assembly error" })),
                }
            }
            }

            }); // close Advanced (collapsible)
            } else {
                // Persist toggled state (triangle rotation) when skipping the body on the transition frame.
                let mut s = egui::collapsing_header::CollapsingState::load_with_default_open(ctx, adv_id, false);
                s.set_open(self.adv_open);
                s.store(ctx);
            }
            }); // close left-pane ScrollArea
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            // Bottom-anchored progress / ignition-cycle bar (allocated first via TopBottomPanel::bottom
            // so it always gets its exact height with zero clipping, while the LOG fills all space above it).
            egui::TopBottomPanel::bottom("right_progress_panel")
                .frame(
                    egui::Frame::none().inner_margin(egui::Margin {
                        left: 0.0,
                        right: 0.0,
                        top: 12.0,
                        bottom: 12.0,
                    }),
                )
                .show_separator_line(true)
                .show_inside(ui, |ui| {
                    self.dump_diagram(ui);
                });

            // Optional CAN Monitor drawer: hidden by default (and hidden on K+DCAN cable); auto-opens when Sniff / Wake + sniff + decode is used.
            if !self.link.is_cable() && self.show_can_monitor {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("CAN MONITOR").weak().small());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Hide").clicked() {
                            self.show_can_monitor = false;
                        }
                        if ui.small_button("Clear").clicked() {
                            self.can.clear();
                        }
                        ui.label(egui::RichText::new(format!("{} IDs", self.can.len())).weak().small());
                    });
                });
                egui::ScrollArea::vertical()
                    .id_salt("can_monitor_scroll")
                    .max_height(220.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("can").striped(true).num_columns(4).spacing([18.0, 4.0]).show(ui, |ui| {
                            ui.strong("ID");
                            ui.strong("DLC");
                            ui.strong("Data");
                            ui.strong("Count");
                            ui.end_row();
                            if self.can.is_empty() {
                                ui.weak("-");
                                ui.weak("");
                                ui.weak("Waiting for CAN frames...");
                                ui.weak("");
                                ui.end_row();
                            }
                            for (id, r) in &self.can {
                                ui.monospace(format!("0x{id:03X}"));
                                ui.monospace(format!("{}", r.dlc));
                                ui.monospace(hexs(&r.data));
                                ui.monospace(format!("{}", r.count));
                                ui.end_row();
                            }
                        });
                    });
                ui.add_space(6.0);
                ui.separator();
            } else {
                ui.add_space(4.0);
            }

            // LOG above the bottom progress card, filling all remaining space cleanly.
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("LOG").weak().small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Clear").clicked() {
                        self.log.clear();
                    }
                });
            });
            egui::ScrollArea::vertical()
                .id_salt("main_log_scroll")
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    // Bottom-align like a terminal: short logs anchor right above the bottom bar
                    // and push upward as new lines print; once full, normal vertical scroll takes over.
                    let text = self.log.join("\n");
                    let font = egui::TextStyle::Monospace.resolve(ui.style());
                    let col = ui.visuals().weak_text_color();
                    let galley = ui.fonts(|f| f.layout(text, font, col, ui.available_width()));
                    let pad = (ui.available_height() - galley.size().y - ui.spacing().item_spacing.y).max(0.0);
                    if pad > 0.0 {
                        ui.add_space(pad);
                    }
                    ui.add(egui::Label::new(galley).selectable(true));
                });
        });

        // Optional Block 0 boot-hook prompt (sent by Install/Update Bootloader while keeping Layer 2 alive).
        if let Some(reply) = self.pending_hook_prompt.take() {
            use rfd::{MessageButtons as B, MessageDialog as D, MessageLevel as L};
            self.kick_repaint();
            let res = D::new()
                .set_level(L::Info)
                .set_title("Install Block 0 boot hook?")
                .set_description(
                    "The Recovery Bootloader is installed and verified in the second-to-last flash block.\n\n\
                     Do you also want to install the Block 0 boot hook?\n\n\
                     - Install Boot Hook (Recommended): enters the bootloader on every boot via a fast 9600-baud knock (~180 ms window) and enables automatic mid-flash power-loss recovery even if application blocks are erased.\n\
                     - Bootloader Only (No Hook): leaves Block 0 100% untouched stock (0 ms boot overhead), but future entry uses OEM mfg + RAM jump stub and cannot auto-recover if power drops mid-flash.",
                )
                .set_buttons(B::OkCancelCustom(
                    "Install Boot Hook".into(),
                    "Bootloader Only".into(),
                ))
                .show();
            let _ = reply.send(primary_chosen(res, "Install Boot Hook"));
        }

        // Block 0 modification safety gate (only when Flash Binary finds Block 0 differs on an
        // already-hooked module; never fires during Install Boot Hook or normal calibration flashes).
        if let Some((info, reply)) = self.pending_block0_prompt.take() {
            use rfd::{MessageButtons as B, MessageDialog as D, MessageLevel as L};
            self.kick_repaint();
            let detail = if info.live_orig_vec0 != info.target_orig_vec0 {
                format!(
                    "This image modifies Block 0 AND changes the app reset vector (orig_vec0 0x{:08X} -> 0x{:08X}).\n\n\
                     This usually indicates a different MK60 software version.\n\
                     Block 0 CRC: 0x{:08X} -> 0x{:08X}\n\n\
                     The Recovery Bootloader hook will be preserved, but erasing Block 0 carries a brief power-loss risk. Continue?",
                    info.live_orig_vec0, info.target_orig_vec0, info.live_crc, info.target_crc
                )
            } else {
                format!(
                    "This image modifies Block 0 on a module with the boot hook installed.\n\n\
                     Block 0 CRC: 0x{:08X} -> 0x{:08X} (perr {} -> {}, orig_vec0 0x{:08X} unchanged)\n\n\
                     Routine calibration/custom patches on the same SW base normally leave Block 0 untouched. \
                     The boot hook will be preserved, but erasing Block 0 carries a brief power-loss risk. Continue?",
                    info.live_crc, info.target_crc, info.live_perr, info.expected_perr, info.target_orig_vec0
                )
            };
            let res = D::new()
                .set_level(L::Warning)
                .set_title("Block 0 will be modified")
                .set_description(detail)
                .set_buttons(B::OkCancelCustom("Flash Block 0".into(), "Cancel".into()))
                .show();
            let _ = reply.send(primary_chosen(res, "Flash Block 0"));
        }

        // Outdated Recovery Bootloader prompt (sent by Flash Binary worker while keeping Layer 2 alive).
        if let Some((live_crc, latest_crc, reply)) = self.pending_rbl_prompt.take() {
            use rfd::{MessageButtons as B, MessageDialog as D, MessageDialogResult as R, MessageLevel as L};
            self.kick_repaint();
            let res = D::new()
                .set_level(L::Info)
                .set_title("Bootloader update available")
                .set_description(format!(
                    "The Recovery Bootloader on this module (CRC 0x{live_crc:08X}) differs from this tool's bundled version (CRC 0x{latest_crc:08X}).\n\n\
                     Update the Recovery Bootloader in-place (zero ignition cycle, Block 0 untouched) before flashing?"
                ))
                .set_buttons(B::YesNoCancelCustom(
                    "Update & Flash".into(),
                    "Flash Anyway".into(),
                    "Cancel".into(),
                ))
                .show();
            let decision = match res {
                R::Yes => rbl::RblUpdateDecision::UpdateNow,
                R::Custom(ref s) if s == "Update & Flash" => rbl::RblUpdateDecision::UpdateNow,
                R::No => rbl::RblUpdateDecision::ContinueWithoutUpdate,
                R::Custom(ref s) if s == "Flash Anyway" => rbl::RblUpdateDecision::ContinueWithoutUpdate,
                _ => rbl::RblUpdateDecision::Cancel,
            };
            let _ = reply.send(decision);
        }

        // Gauge.S firmware update alert - wait until the main window has visibly rendered before blocking
        // the UI thread with a native modal dialog.
        self.frames_drawn = self.frames_drawn.saturating_add(1);
        if self.fw_alert_board.is_some() {
            if self.frames_drawn < 5 || self.started_at.elapsed() < Duration::from_millis(500) {
                ctx.request_repaint_after(Duration::from_millis(100));
            } else if let Some(board_fw) = self.fw_alert_board.take() {
                use rfd::{MessageButtons as B, MessageDialog as D, MessageDialogResult as R, MessageLevel as L};
                let exp = e46_mk60_tool_core::proto::EXPECTED_FW_VER;
                self.kick_repaint();
                let res = D::new()
                    .set_level(L::Info)
                    .set_title("Gauge.S firmware update available")
                    .set_description(format!(
                        "Your Gauge.S is running firmware 0x{board_fw:04X}, while this tool expects >= 0x{exp:04X}.\n\n\
                         Update to the bundled firmware now?"
                    ))
                    .set_buttons(B::YesNoCancelCustom(
                        "Update Now".into(),
                        "Continue".into(),
                        "Don't Show Again".into(),
                    ))
                    .show();
                match res {
                    R::Yes => self.flash_clicked(),
                    R::Custom(ref s) if s == "Update Now" => self.flash_clicked(),
                    R::Cancel => ops::dismiss_fw_alert(exp),
                    R::Custom(ref s) if s == "Don't Show Again" => ops::dismiss_fw_alert(exp),
                    _ => {}
                }
            }
        }

        // Repaint briefly after dialogs/ops to clear any uncleared region a native modal left.
        if !self.busy && Instant::now() < self.repaint_until {
            ctx.request_repaint();
        }
    }
}
