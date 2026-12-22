//! High-level bench operations - the single orchestration path shared by the CLI and GUI.
//!
//! Each long-running op takes an event [`Sink`] so the caller can render progress live:
//! the CLI prints the events, the GUI forwards them to its UI thread over a channel. All the
//! actual protocol work lives in [`crate::ccp`] / [`crate::kwp`] / [`crate::probe`]; this layer
//! only sequences it and reports what happened.

use crate::bridge::Bridge;
use crate::{kwp, mk60can, proto};
use anyhow::{anyhow, ensure, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Live on-car ignition-cycle guidance emitted while waiting for a cold-boot knock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnPrompt {
    /// Ignition is currently ON — prompt the user to turn it OFF so the MK60 can power down.
    TurnOff,
    /// Ignition is OFF and counting down (`remaining_secs` = `total_secs..=1`).
    Countdown { remaining_secs: u8, total_secs: u8 },
    /// Countdown finished (or ignition was already OFF on entry) — prompt the user to turn ON now.
    TurnOn,
    /// Dismiss the popup (rising edge sensed, cancelled, or operation finished).
    Clear,
}

/// A progress/log event emitted during an operation.
#[derive(Debug, Clone)]
pub enum Event {
    /// A human-readable line (seed/key, version, result, ...).
    Log(String),
    /// Dump progress, in bytes.
    Progress { done: u32, total: u32 },
    /// A CAN frame seen while sniffing.
    Can { id: u16, data: Vec<u8> },
    /// Ignition/KL15 state changed (relay energised or dropped), so the UI can reflect it live
    /// even while a long op holds the port and the idle status poll is suspended.
    Ign(bool),
    /// Live on-car ignition-cycle countdown popup state for GUI front-ends.
    IgnPrompt(IgnPrompt),
}

/// Where [`Event`]s go. The CLI prints them; the GUI sends them to its render thread.
pub type Sink<'a> = &'a mut dyn FnMut(Event);

/// Process-wide cooperative cancel flag for the running op. Only one op runs at a time (the GUI gates
/// on `busy`, the CLI runs one command and exits), so a single global flag is enough: the UI sets it
/// from another thread and the long loops below poll [`cancel_requested`]. Reset it with
/// [`reset_cancel`] before each job.
static CANCEL: AtomicBool = AtomicBool::new(false);

/// The cable auto-ignition lead (ms) that last entered the mfg session. Sticky across `mfg_enter_cable`
/// calls within the process, so a re-entry (e.g. a dropped session mid-dump) tries the known-good lead first
/// instead of re-rolling the whole sweep. `u64::MAX` = none learned yet. A front end can persist/restore it
/// across runs via [`cable_lead_hint`]/[`set_cable_lead`] (where to store it is the front end's choice).
static LAST_GOOD_CABLE_LEAD_MS: AtomicU64 = AtomicU64::new(u64::MAX);

/// The last cable auto-ignition lead (ms) that entered, if one has this process; `None` if none learned yet.
/// A front end reads this to persist the value across runs.
pub fn cable_lead_hint() -> Option<u64> {
    match LAST_GOOD_CABLE_LEAD_MS.load(Ordering::Relaxed) {
        u64::MAX => None,
        v => Some(v),
    }
}

/// Seed the sticky cable lead (e.g. from a value a front end persisted). The sweep will still overwrite it if
/// it turns out not to enter on this car.
pub fn set_cable_lead(ms: u64) {
    LAST_GOOD_CABLE_LEAD_MS.store(ms, Ordering::Relaxed);
}

/// The Gauge.S ON-CAR settle (ms, after the sensed A5 edge before the knock) that last entered the mfg
/// session. Same idea as the cable lead: the dongle streams the knock from the PC, so on a high-latency USB
/// host (Windows) the fixed ~40 ms settle can put the selection byte outside the ~130 ms window; sweeping the
/// settle finds a value that lands it. Sticky across re-entries; `u64::MAX` = none learned. Persist/restore
/// via [`oncar_lead_hint`]/[`set_oncar_lead`].
static LAST_GOOD_ONCAR_LEAD_MS: AtomicU64 = AtomicU64::new(u64::MAX);

/// The last Gauge.S on-car settle (ms) that entered this process, if any. A front end reads this to persist it.
pub fn oncar_lead_hint() -> Option<u64> {
    match LAST_GOOD_ONCAR_LEAD_MS.load(Ordering::Relaxed) {
        u64::MAX => None,
        v => Some(v),
    }
}

/// Seed the sticky on-car settle (e.g. from a persisted value). The sweep overwrites it if it doesn't enter.
pub fn set_oncar_lead(ms: u64) {
    LAST_GOOD_ONCAR_LEAD_MS.store(ms, Ordering::Relaxed);
}

/// MK60 `mfg_test_cycle` `sel` byte -> post-knock `SCI1` baud ladder (verified from `0x1B028` +
/// `0x1B8D4` on 817.3 and `0x0FA7C` on 862.3, divisor table at `0x3E004` / `0x1CFF6`, `f_sys = 28 MHz`):
///   '6' -> div  8 = 109,375 (exact on Gauge.S ESP32; skipped on K+DCAN cables)
///   '5' -> div 15 =  58,333 (+1.3% vs 57600)
///   '4' -> div 23 =  38,043 (-0.9% vs 38400)
///   '3' -> div 46 =  19,022 (-0.9% vs 19200)
///   '1' -> div 91 =   9,615 (+0.2% vs  9600)
///   '0' -> div 182 =  4,808 (+0.2% vs  4800, no baud switch)
const MFG_BAUD_LADDER: &[(u8, u32)] = &[
    (b'6', 109_375),
    (b'5', 57_600),
    (b'4', 38_400),
    (b'3', 19_200),
    (b'1', 9_600),
    (b'0', 4_800),
];

/// Highest post-knock K-line mfg baud verified stable on this link (0 = not yet learned).
/// Sticky within the process so mid-dump re-entries or repeated GUI ops jump straight to the
/// highest working baud without re-probing unstable speeds.
static LAST_GOOD_MFG_BAUD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn mfg_sel_post_baud(sel: u8, knock_baud: u32) -> u32 {
    match sel {
        b'6' => 109_375,
        b'5' => 57_600,
        b'4' => 38_400,
        b'3' => 19_200,
        b'1' => 9_600,
        _ => knock_baud,
    }
}

/// Ordered `(sel, post_baud)` candidates to try when entering an mfg session.
/// When `sel == b'0'` (the default across all CLI & GUI ops), starts at the highest baud on
/// `MFG_BAUD_LADDER` (or `LAST_GOOD_MFG_BAUD` if already learned) and descends to 4800 baud.
/// Non-standard `109,375` is skipped on K+DCAN cables (starts at standard `57,600`).
/// An explicit non-'0' `sel` pins that single choice.
pub(crate) fn mfg_baud_candidates(sel: u8, knock_baud: u32, is_cable: bool) -> Vec<(u8, u32)> {
    if sel != b'0' {
        return vec![(sel, mfg_sel_post_baud(sel, knock_baud))];
    }
    let ladder: Vec<(u8, u32)> = MFG_BAUD_LADDER
        .iter()
        .copied()
        .filter(|&(_, b)| !(is_cable && b == 109_375))
        .collect();
    let sticky = LAST_GOOD_MFG_BAUD.load(Ordering::Relaxed);
    let start_idx = if sticky != 0 {
        ladder.iter().position(|&(_, b)| b == sticky).unwrap_or(0)
    } else {
        0
    };
    ladder[start_idx..].to_vec()
}

/// Switch our K-line UART to `post_baud` after MK60 accepts `try_sel` ('j' at 4800 baud) and
/// verify stability with 3 consecutive identical checksummed 16-byte `0xA4 'U'` reads of
/// `0x00000000`. Returns `true` if stable (recording `LAST_GOOD_MFG_BAUD`), or `false` if the
/// link cannot sustain `post_baud` cleanly so `mfg_enter` can descend to the next baud.
pub(crate) fn mfg_switch_and_verify_baud(
    br: &mut Bridge,
    try_sel: u8,
    knock_baud: u32,
    post_baud: u32,
    fmt: u8,
    sink: Sink,
) -> bool {
    if post_baud == knock_baud {
        LAST_GOOD_MFG_BAUD.store(post_baud, Ordering::Relaxed);
        return true;
    }
    // Wait for MK60 to finish shifting 'j' at 4800 baud and execute its SCI1 baud switch (0x1B8AA).
    std::thread::sleep(Duration::from_millis(25));
    if br.kline_open_fmt(post_baud, fmt).is_err() {
        sink(Event::Log(format!(
            "  K-line baud: failed to open adapter at {post_baud} baud (sel='{}') - stepping down...",
            try_sel as char
        )));
        return false;
    }
    let _ = kline_drain_stale(br, Duration::from_millis(8), Duration::from_millis(30));
    let mut first_sample: Option<Vec<u8>> = None;
    for _ in 0..3 {
        match mfg_read_reply_probe(br, 0x0000_0000, 16) {
            Some((0x72, b)) if b.len() == 16 => {
                if let Some(ref prev) = first_sample {
                    if *prev != b {
                        sink(Event::Log(format!(
                            "  K-line baud: {post_baud} baud (sel='{}') data mismatch - stepping down...",
                            try_sel as char
                        )));
                        return false;
                    }
                } else {
                    first_sample = Some(b);
                }
            }
            _ => {
                sink(Event::Log(format!(
                    "  K-line baud: {post_baud} baud (sel='{}') unstable/no reply - stepping down...",
                    try_sel as char
                )));
                return false;
            }
        }
    }
    LAST_GOOD_MFG_BAUD.store(post_baud, Ordering::Relaxed);
    sink(Event::Log(format!(
        "  K-line baud: {post_baud} baud verified (sel='{}', 3/3 reads OK).",
        try_sel as char
    )));
    true
}

/// Ask the running op to stop at its next loop boundary (called from the UI thread).
pub fn request_cancel() {
    CANCEL.store(true, Ordering::Relaxed);
}

/// Clear the cancel flag. Call before starting any new op.
pub fn reset_cancel() {
    CANCEL.store(false, Ordering::Relaxed);
}

/// True once [`request_cancel`] has been called since the last [`reset_cancel`].
pub fn cancel_requested() -> bool {
    CANCEL.load(Ordering::Relaxed)
}

/// When set, session-based mfg ops leave the diagnostic session LIVE on success (K-line open, KL15/relay
/// still energised) instead of dropping the ignition at the end, and `mfg_enter` first PROBES for that live
/// session and skips the ignition cycle / knock when it answers. This lets a run of probes (e.g. an MMIO
/// sweep) reuse one entry instead of re-knocking per address. Default OFF = the original per-op behaviour
/// (knock fresh, drop KL15 at the end). The module still drops the session on its own ~14 s inactivity
/// timeout, so a reuse probe that goes unanswered simply falls through to a full knock - correctness never
/// depends on the session actually still being up. Toggle from a front end via [`set_keep_session_alive`];
/// power the module down with [`mfg_end_session`].
static KEEP_SESSION_ALIVE: AtomicBool = AtomicBool::new(false);

/// Turn session keep-alive/reuse on or off (see [`KEEP_SESSION_ALIVE`]).
pub fn set_keep_session_alive(on: bool) {
    KEEP_SESSION_ALIVE.store(on, Ordering::Relaxed);
}

/// True when session keep-alive/reuse is enabled.
pub fn keep_session_alive() -> bool {
    KEEP_SESSION_ALIVE.load(Ordering::Relaxed)
}

/// When reusing a kept-alive session, whether `mfg_try_reuse` must run the full K/L/K/O exec-capability
/// probe (the expensive descriptor-exec re-arm check). Default ON: every exec-based op NEEDS a session whose
/// descriptor-exec genuinely re-armed, so it must pay for that probe each reuse. A plain 0xA4 read (fast
/// mmio-sweep) only needs a LIVE LEVEL-3 session, never descriptor-exec, so it turns this OFF - reuse then
/// costs just the one-frame level-3 'f' ack instead of a whole exec sequence per address. That is the real
/// speedup of fast mode. Correctness is preserved: if the level-3 ack lies (half-dead session), the 0xA4 read
/// simply returns no-reply, fast mode advances, and the next address's reuse probe fails its ack and re-knocks.
static REUSE_EXEC_PROBE: AtomicBool = AtomicBool::new(true);

/// Turn the reuse-time exec-capability probe on or off (see [`REUSE_EXEC_PROBE`]).
pub fn set_reuse_exec_probe(on: bool) {
    REUSE_EXEC_PROBE.store(on, Ordering::Relaxed);
}

/// True when session reuse must prove descriptor-exec re-armed (the default; off = level-3 ack is enough).
pub fn reuse_exec_probe() -> bool {
    REUSE_EXEC_PROBE.load(Ordering::Relaxed)
}

/// Send an arbitrary KWP2000/UDS service request over K-line (BMW-FAST framing + XOR checksum) and
/// log the decoded reply. You supply the raw service bytes (e.g. `10 87`, `21 06`, `1A 94`, `27 FC <key>`).
/// Returns the response bytes (positive = request-SID + 0x40; `7F <sid> <nrc>` = negative; empty = no reply).
pub fn kwp_cmd(br: &mut Bridge, raw: &[u8], sink: Sink) -> Result<Vec<u8>> {
    ensure!(!raw.is_empty(), "no request bytes - give at least a service id, e.g. `1A 94`");
    br.kline_open(9600)?;
    let resp = kwp_tx(br, raw);
    br.kline_close().ok();
    log_kwp_resp(raw, &resp, sink);
    Ok(resp)
}

/// Log a KWP request/response pair: positive (SID+0x40), negative (with the NRC name), no-reply, or raw.
fn log_kwp_resp(raw: &[u8], resp: &[u8], sink: Sink) {
    let req_hex = hexs(raw);
    match resp.first() {
        None => sink(Event::Log(format!("{req_hex} -> no reply."))),
        Some(0x7F) => {
            let nrc = resp.get(2).copied().unwrap_or(0);
            sink(Event::Log(format!(
                "{req_hex} -> {} (negative: {}).",
                hexs(resp),
                kwp::nrc_name(nrc)
            )));
        }
        Some(&sid) if !raw.is_empty() && sid == raw[0].wrapping_add(0x40) => {
            sink(Event::Log(format!("{req_hex} -> {} (positive).", hexs(resp))));
        }
        _ => sink(Event::Log(format!("{req_hex} -> {}.", hexs(resp)))),
    }
}

pub(crate) fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

/// Send raw KWP service bytes over an already-open K-line (BMW-FAST `B8` framing) and return the
/// response bytes (service-id/NRC first), or empty on no reply.
fn kwp_tx(br: &mut Bridge, raw: &[u8]) -> Vec<u8> {
    if br.kline_tx(&kwp::req(raw)).is_err() {
        return Vec::new();
    }
    kline_response(br).unwrap_or_default()
}







/// Enter session 0x87 and run the 0x27 level-4 SecurityAccess unlock (non-fatal). K-line must be open.
fn open_session_unlock(br: &mut Bridge, sink: Sink) -> Result<()> {
    br.kline_tx(&kwp::start_session(kwp::SESSION_CCP))?;
    let s = kline_response(br)?;
    if s.first() == Some(&0x50) {
        sink(Event::Log("Entered diagnostic session 0x87.".into()));
    } else {
        sink(Event::Log(format!("Session 0x87 was refused ({s:02X?}). Continuing.")));
    }
    br.kline_tx(&kwp::request_seed_l4())?;
    let sr = kline_response(br)?;
    if sr.len() >= 4 && sr[0] == 0x67 && sr[1] == 0x07 {
        let seed = ((sr[2] as u16) << 8) | sr[3] as u16;
        if seed != 0 {
            br.kline_tx(&kwp::send_key_l4(kwp::key_level4(seed)))?;
            let kr = kline_response(br)?;
            if kr.first() == Some(&0x67) {
                sink(Event::Log(format!("Unlocked SecurityAccess (seed 0x{seed:04X}).")));
            } else {
                sink(Event::Log(format!("The key was rejected ({kr:02X?}).")));
            }
        } else {
            sink(Event::Log("Seed was 0x0000 (no level-4 grant here).".into()));
        }
    } else {
        sink(Event::Log(format!("No seed returned ({sr:02X?}).")));
    }
    Ok(())
}

/// One `0x23` read with retry on `7F 23 21` (busyRepeatRequest - the NVM job queue is busy, e.g.
/// draining writes from a recent ClearDTC). Returns the raw reply once it is no longer busy.
fn read_memory_retry(br: &mut Bridge, addr: u16, n: u8) -> Result<Vec<u8>> {
    // Two independent recovery budgets:
    //  - busy (7F 23 21): the NVM job queue is draining - just wait and re-send.
    //  - wedge: an EMPTY ("saw []") or CORRUPT/mis-framed reply = the dongle's K-line UART momentarily
    //    wedged/desynced. kline_response() returns Err in that case; recover with a HARD UART reset
    //    (CMD_KLINE_RESET, FW >= 0x0007) and re-send, so one transient hiccup can't kill a 512 B read.
    let mut busy = 0u32;
    let mut wedge = 0u32;
    loop {
        br.kline_tx(&kwp::read_memory(addr, n))?;
        match kline_response(br) {
            Ok(r) => {
                if r.first() == Some(&0x7F) && r.get(2) == Some(&0x21) {
                    busy += 1;
                    if busy > 25 {
                        anyhow::bail!("0x23 at 0x{addr:03X} stayed busy (7F 23 21) after {busy} retries - power-cycle the module to let the NVM queue drain.");
                    }
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                return Ok(r); // a real reply (0x63 positive or a genuine NRC) - let the caller classify
            }
            Err(_) => {
                wedge += 1;
                if wedge > 8 {
                    anyhow::bail!("0x23 at 0x{addr:03X}: K-line stayed wedged/desynced (empty reads) after {wedge} UART resets - replug the Gauge.S USB-C or power-cycle the module.");
                }
                let _ = br.kline_reset(); // hard UART reset on the dongle; no-op on FW < 0x0007
                std::thread::sleep(Duration::from_millis(40));
                continue;
            }
        }
    }
}




/// Read EEPROM bytes `[lo, hi]` via service 0x23 (4 bytes/request). Assumes K-line open + unlocked.
/// Expects `63 <data...>`; errors on the first read that doesn't return 0x63.
fn eeprom_read_range(br: &mut Bridge, lo: u16, hi: u16, sink: Sink) -> Result<Vec<u8>> {
    let (start, end) = (lo as u32, hi as u32);
    let total = end - start + 1;
    let mut addr = start;
    let mut out = Vec::new();
    while addr <= end {
        if cancel_requested() {
            sink(Event::Log(format!("EEPROM read cancelled at 0x{addr:03X} ({} bytes read).", out.len())));
            break;
        }
        let n = 4u32.min(end - addr + 1) as u8;
        let r = read_memory_retry(br, addr as u16, n)?;
        match r.first() {
            Some(0x63) => out.extend_from_slice(&r[1..(1 + n as usize).min(r.len())]),
            // requestOutOfRange (0x31) - past the end of the readable EEPROM; stop cleanly.
            Some(0x7F) if r.get(2) == Some(&0x31) => break,
            _ => anyhow::bail!("0x23 read at 0x{addr:03X} failed: {r:02X?} (no access or wrong format)."),
        }
        addr += n as u32;
        // Drive the GUI progress bar, and drop a text line every 0x40 bytes (and at the end).
        let done = addr - start;
        sink(Event::Progress { done, total });
        if done % 0x40 == 0 || addr > end {
            sink(Event::Log(format!("Read 0x{done:03X}/0x{total:03X} bytes.")));
        }
    }
    Ok(out)
}










/// Capture raw K-line bytes (`EVT_KLINE_RX` payload) WITHOUT BMW-FAST parsing: accumulate until `idle`
/// of silence after the last byte, or `cap` total. Used for the non-framed streaming replies the
/// `$09` NVM-walk data subs produce (a long record walk, not a standard `B8`-framed response).
fn kline_capture_raw(br: &mut Bridge, idle: Duration, cap: Duration) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let start = Instant::now();
    let mut last = Instant::now();
    loop {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX && !f.payload.is_empty() {
                buf.extend_from_slice(&f.payload);
                last = Instant::now();
            }
        }
        let now = Instant::now();
        if now.duration_since(start) >= cap {
            break;
        }
        if !buf.is_empty() && now.duration_since(last) >= idle {
            break;
        }
    }
    Ok(buf)
}

/// Drain and discard any stale K-line RX still queued from a PRIOR exchange, so the next capture starts
/// frame-aligned. A faulting/odd read can emit trailing bytes AFTER its capture window closed; those sit in
/// the host/driver buffer and, if not cleared, make the next read return the previous reply - one frame
/// behind. The fresh-knock entry flushes this implicitly (it re-opens/resets the line); the session-REUSE
/// path does not, so it must drain here. Polls until the stream goes idle for `idle`, or `cap` elapses.
fn kline_drain_stale(br: &mut Bridge, idle: Duration, cap: Duration) -> usize {
    let start = Instant::now();
    let mut last_rx = Instant::now();
    let mut dropped = 0usize;
    loop {
        if let Ok(Some(f)) = br.poll() {
            if f.cmd == proto::EVT_KLINE_RX && !f.payload.is_empty() {
                dropped += f.payload.len();
                last_rx = Instant::now();
            }
        }
        let now = Instant::now();
        if now.duration_since(start) >= cap {
            break;
        }
        if now.duration_since(last_rx) >= idle {
            break;
        }
    }
    dropped
}

/// Settle + clear any RX still pending RIGHT BEFORE a TX, so the following `kline_capture_raw` is frame-
/// aligned. `kline_capture_raw` returns as soon as the buffer is non-empty and then idle for its window; a
/// single leftover byte at capture-start therefore makes it return BEFORE our echo+reply arrive, leaving the
/// real reply buffered for the NEXT capture - a self-sustaining one-frame lag where every read echoes the
/// previous reply (the keep-alive reuse bug). Draining to idle before each TX removes that leftover so the
/// capture waits for THIS frame. Gated on keep-alive: the fresh-knock path (which re-opens/resets the line
/// and is already aligned) is left completely unchanged.
fn kline_settle_before_tx(br: &mut Bridge) {
    if keep_session_alive() {
        let _ = kline_drain_stale(br, Duration::from_millis(15), Duration::from_millis(120));
    }
}








/// Enumerate the full RoutineControl surface: send `31 <id> <param>` across `lo..=hi` WITHOUT
/// stopping, after a level-4 unlock. `7F 31 12` = absent (quiet); `71 ...` = the routine RAN; any
/// other `7F ...` = exists but a precondition rejected it. This maps the ids the earlier sweep never
/// reached (it stopped at the first that ran, 0x23). CAUTION: a routine that RUNS may be an
/// actuator/self-test - low-risk on a bench module with no hydraulics, but not strictly read-only.
/// Read the level-0x7F key constant from the 1A 94 ident appendix (block 0x14/0x15, after 90 00 0E).
fn read_7f_constant(br: &mut Bridge) -> Result<u16> {
    let idr = kwp_tx(br, &[0x1A, 0x94]);
    ensure!(idr.first() == Some(&0x5A), "1A 94 read failed: {idr:02X?}.");
    let block = &idr[2..];
    let app = block
        .windows(3)
        .position(|w| w == [0x90, 0x00, 0x0E])
        .map(|p| p + 3)
        .ok_or_else(|| anyhow!("no 90 00 0E appendix in 1A 94."))?;
    ensure!(app + 5 < block.len(), "1A 94 appendix too short for the 0x7F constant.");
    Ok(((block[app + 4] as u16) << 8) | block[app + 5] as u16)
}

/// Unlock level 0x7F: 27 FD seed -> afb10 key (8-iter, constant direct - validated on hardware) ->
/// 27 FE. Returns whether the key was accepted. Assumes session 0x87 is open.
fn unlock_level_7f(br: &mut Bridge, sink: Sink) -> Result<bool> {
    let c = read_7f_constant(br)?;
    let sr = kwp_tx(br, &[0x27, 0xFD]);
    ensure!(sr.first() == Some(&0x67) && sr.len() >= 4, "no 0x7F seed (27 FD): {sr:02X?}.");
    let seed = ((sr[2] as u16) << 8) | sr[3] as u16;
    // A zero seed means the level is already open (standard KWP). Sending a key against a zero/absent
    // challenge is rejected, so treat it as success - this makes repeated unlocks within one session
    // (e.g. the flag-region sweep's per-chunk re-unlock) idempotent.
    if seed == 0 {
        sink(Event::Log("Level 0x7F already unlocked.".into()));
        return Ok(true);
    }
    let key = kwp::key_calc_7f(seed, c, 8);
    let ok = kwp_tx(br, &[0x27, 0xFE, (key >> 8) as u8, (key & 0xFF) as u8]).first() == Some(&0x67);
    sink(Event::Log(if ok {
        format!("Unlocked level 0x7F (seed 0x{seed:04X}, key 0x{key:04X}, C=0x{c:04X}).")
    } else {
        "Level 0x7F unlock was rejected.".into()
    }));
    Ok(ok)
}




/// Dump the raw NVM window `$23 0x000..0x1FF` (the `$3D`-writable region, where the CCP-enable flag
/// must live if it is byte-settable) to a `.bin` under `bench/dumps/`, and log the hex so two
/// units can be diffed to locate the flag. Read-only. Reads via the level-4 unlock.
pub fn dump_nvm(br: &mut Bridge, sink: Sink) -> Result<()> {
    br.kline_open(9600)?;
    open_session_unlock(br, &mut *sink)?;
    sink(Event::Log("Reading raw NVM 0x000..0x1FF via 0x23 (format 3)...".into()));
    let data = eeprom_read_range(br, 0x000, 0x1FF, &mut *sink)?;
    br.kline_close()?;

    let dir = dumps_dir();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = format!("{dir}/nvm_{ts}.bin");
    std::fs::write(&path, &data)?;
    sink(Event::Log(format!("Saved {} bytes to {path}.", data.len())));
    for (i, chunk) in data.chunks(16).enumerate() {
        let hex = chunk.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
        sink(Event::Log(format!("{:03X}: {hex}", i * 16)));
    }
    Ok(())
}

/// A5 line voltage. The firmware now reports ACTUAL line millivolts (it applies the 10k/2.2k divider since FW
/// 0x0014), so this is just mV -> V. Thresholds passed to the relay/mfg ops are likewise in line millivolts.
fn a5_volts(mv: u16) -> f32 {
    (mv as f32) / 1000.0
}

/// Main-connector 12 V input: line voltage from the firmware's line millivolts (divider applied on-device).
pub fn volts_12v_in(mv: u16) -> f32 {
    (mv as f32) / 1000.0
}
/// Supply is considered "present / relay-capable" at or above this (volts). Below it the relay coil can't
/// reliably pull in (it would buzz), so the relay controls are gated off. Matches the firmware's own
/// RELAY_MIN_12V_MV auto-cut threshold.
pub const PRESENT_12V_IN: f32 = 7.0;

/// Set the EE relay on/off (FW >= 0x0012). `on` = relay energised (the module's ignition is switched on).
pub fn relay_set(br: &mut Bridge, on: bool, sink: Sink) -> Result<()> {
    br.relay_set(on)?;
    sink(Event::Log(format!("Relay {}.", if on { "ON (ignition energised)" } else { "OFF" })));
    Ok(())
}

/// Energise the relay only when the 12 V supply is present, so a missing supply can't leave the relay
/// buzzing (the coil can't pull in on USB power alone and the gate chatters).
///
/// Preferred path (FW >= 0x0013): read the permanent input rail (ANALOG_0) BEFORE energising and refuse if
/// it's below `PRESENT_12V_IN` - no buzz at all. Fallback (older FW with no input-voltage read): energise,
/// then check the switched A5 feedback and drop the relay back off if nothing came up. Returns Ok(true) if
/// the relay was left on.
pub fn relay_on_checked(br: &mut Bridge, sink: Sink) -> Result<bool> {
    // Preemptive check on the permanent rail, if the firmware supports it.
    if let Ok(mv) = br.read_12v_in() {
        let v = volts_12v_in(mv);
        if v < PRESENT_12V_IN {
            sink(Event::Log(format!(
                "Relay NOT energised: no 12 V supply (input = {v:.1} V). Plug in / power the OBD (KL30) harness - the board on USB alone can't drive the relay (it would buzz)."
            )));
            return Ok(false);
        }
        br.relay_set(true)?;
        sink(Event::Log(format!("Relay ON (ignition energised). Supply {v:.1} V.")));
        return Ok(true);
    }
    // Fallback: energise and verify via the switched A5 feedback.
    br.relay_set(true)?;
    std::thread::sleep(Duration::from_millis(150)); // let the coil pull in and A5 settle
    let mv = br.adc_read().unwrap_or(0);
    const MIN_MV: u16 = 5000; // line mV; below ~5 V on the switched line the 12 V supply isn't present
    if mv < MIN_MV {
        br.relay_set(false)?;
        sink(Event::Log(format!(
            "Relay DISABLED: no 12 V on the switched line (A5 = {mv} mV ~= {:.1} V). Is the OBD/KL30 harness plugged in and powered? The board on USB alone can't energise the relay - it would just buzz.",
            a5_volts(mv)
        )));
        return Ok(false);
    }
    sink(Event::Log(format!("Relay ON (ignition energised). 12 V confirmed: A5 = {mv} mV ~= {:.1} V.", a5_volts(mv))));
    Ok(true)
}

/// Read the A5 ignition-feedback pin once (FW >= 0x0012).
pub fn adc_read(br: &mut Bridge, sink: Sink) -> Result<()> {
    let mv = br.adc_read()?;
    sink(Event::Log(format!("A5 = {mv} mV (line ~= {:.1} V via the 10k/2.2k divider).", a5_volts(mv))));
    Ok(())
}


/// Read `len` (<=4) NVM bytes at `addr` via the format-3 `$23` block read (with the busy-retry), and
/// return just the data bytes.
fn read_block(br: &mut Bridge, addr: u16, len: u8) -> Result<Vec<u8>> {
    let r = read_memory_retry(br, addr, len)?;
    if r.first() == Some(&0x63) && r.len() >= 1 + len as usize {
        Ok(r[1..1 + len as usize].to_vec())
    } else {
        Err(anyhow!("0x23 read at 0x{addr:03X} (len {len}) failed: {r:02X?}."))
    }
}

/// Single `$3D` byte write; Ok only on the 0x7D positive reply.
fn write_one_3d(br: &mut Bridge, addr: u16, value: u8) -> Result<()> {
    br.kline_tx(&kwp::write_memory(addr, value))?;
    let wr = kline_response(br)?;
    if wr.first() == Some(&0x7D) {
        Ok(())
    } else {
        Err(anyhow!("$3D write at 0x{addr:03X} returned {wr:02X?}"))
    }
}

/// Run a K-line transaction `f`; on failure (e.g. the Gauge.S CDC wedge, "saw []"), try to recover the
/// bridge in-process - [`Bridge::reconnect`] (drop + reopen the serial port) then re-establish the 0x7F
/// session - and retry, up to `tries` attempts total. Returns the op's value or the last error.
fn with_recovery<T>(
    br: &mut Bridge, sink: Sink, tries: u32, mut f: impl FnMut(&mut Bridge) -> Result<T>,
) -> Result<T> {
    let mut last = anyhow!("operation not attempted");
    for attempt in 0..tries {
        if attempt > 0 {
            // A failed transaction here is either a broken pipe (dongle rebooted) or a corrupted/desynced
            // reply - both recoverable. reestablish_7f does the full recovery (reconnect + CMD_KLINE_RESET
            // + re-unlock) within its ~30 s window.
            sink(Event::Log(format!(
                "Comms hiccup - recovering the link and retrying (attempt {}/{})...",
                attempt + 1,
                tries
            )));
            if let Err(e) = reestablish_7f(br, &mut *sink) {
                last = anyhow!("recovery failed: {e}");
                continue;
            }
        }
        match f(br) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Build the graceful "replug + resume" abort error for a wedged restore at `fail_addr`.
fn resume_err(e: anyhow::Error, fail_addr: u16, base: u16, path: &str) -> anyhow::Error {
    let done = if fail_addr > base {
        format!("Bytes 0x{base:03X}..0x{:03X} are already restored.", fail_addr.saturating_sub(1))
    } else {
        "No bytes were restored yet.".to_string()
    };
    anyhow!(
        "Restore stalled at 0x{fail_addr:03X} ({e}). {done} The Gauge.S link is wedged and an in-process \
         reconnect did not clear it. REPLUG the Gauge.S USB-C and re-run 'Restore NVM' with the SAME file \
         ({path}) - restore is idempotent: it skips the bytes already correct and resumes from 0x{fail_addr:03X}."
    )
}

/// Restore the ECU NVM from a backup `.bin`: for each 4-byte block, read the current NVM (format-3
/// `$23`) and `$3D`-write only the bytes that differ (skip-if-equal minimises EEPROM wear), then read
/// the whole range back and verify. GUARDS against a file that runs past the 512-byte writable window
/// (0x000..0x200) - nothing is written in that case. Logs progress every 64 bytes. Each K-line
/// transaction is wrapped in an in-process recovery (reconnect + re-unlock, up to 3 tries) to ride out
/// a Gauge.S CDC wedge; if recovery still fails it aborts cleanly with the last-good offset and a resume
/// hint - restore is idempotent, so replugging and re-running the SAME file finishes the job.
pub fn restore_nvm(br: &mut Bridge, path: &str, base: u16, sink: Sink) -> Result<()> {
    let file = std::fs::read(path).map_err(|e| anyhow!("could not read backup file {path}: {e}"))?;
    ensure!(!file.is_empty(), "backup file {path} is empty - nothing to restore.");
    let len = file.len();
    let end = base as usize + len;
    ensure!(
        end <= 0x200,
        "refusing to write: 0x{base:03X} + {len} = 0x{end:03X} runs past the 512B NVM window (0x000..0x200). Nothing was written."
    );
    sink(Event::Log(format!("Restoring {len} byte(s) from {path} to NVM 0x{base:03X}..0x{end:03X}.")));

    reestablish_7f(br, &mut *sink)?;

    // Write pass: read each 4-byte block, write only the differing bytes.
    let mut written = 0u32;
    let mut already = 0u32;
    let mut off = 0usize;
    while off < len {
        let blk = (len - off).min(4);
        let addr = base + off as u16;
        let cur = match with_recovery(br, &mut *sink, 3, |br| read_block(br, addr, blk as u8)) {
            Ok(c) => c,
            Err(e) => return Err(resume_err(e, addr, base, path)),
        };
        for j in 0..blk {
            let a = addr + j as u16;
            let want = file[off + j];
            if cur[j] == want {
                already += 1;
                continue; // skip-if-equal to minimise wear
            }
            if let Err(e) = with_recovery(br, &mut *sink, 3, |br| write_one_3d(br, a, want)) {
                return Err(resume_err(e, a, base, path));
            }
            written += 1;
        }
        off += blk;
        if off % 64 == 0 || off == len {
            sink(Event::Log(format!(
                "Restore 0x{:03X}/0x{end:03X} - {written} written, {already} already-correct.",
                base as usize + off
            )));
        }
    }

    // Verify pass: read the whole range back in blocks and compare to the file.
    let mut mismatches = 0u32;
    let mut off = 0usize;
    while off < len {
        let blk = (len - off).min(4);
        let addr = base + off as u16;
        let got = match with_recovery(br, &mut *sink, 3, |br| read_block(br, addr, blk as u8)) {
            Ok(g) => g,
            Err(e) => return Err(resume_err(e, addr, base, path)),
        };
        for j in 0..blk {
            if got[j] != file[off + j] {
                mismatches += 1;
                sink(Event::Log(format!(
                    "Verify MISMATCH at 0x{:03X}: file 0x{:02X}, NVM 0x{:02X}.",
                    addr + j as u16,
                    file[off + j],
                    got[j]
                )));
            }
        }
        off += blk;
    }
    br.kline_close().ok();

    if mismatches == 0 {
        sink(Event::Log(format!(
            "Restored {written} byte(s) ({already} already correct); verified 0x{base:03X}..0x{end:03X}."
        )));
        Ok(())
    } else {
        Err(anyhow!(
            "Restore wrote {written} byte(s) but verification found {mismatches} mismatch(es) in 0x{base:03X}..0x{end:03X} - re-run or check with 'eeprom-read'."
        ))
    }
}


/// EEPROM Block 13 address (`0x174..0x177`) used by our custom `817.3` firmware.
/// Verified unused across all E46 MK60 images (`813.3`, `817.3`, `818.3`, `820.3`).
pub const CUSTOM_NVM_ADDR: u16 = 0x0174;
/// Magic byte (`0x46` = E46) marking an initialized 817.3 custom-mode EEPROM record.
pub const CUSTOM_NVM_MAGIC: u8 = 0x46;

/// Custom `817.3` driver-mode feature setting persisted at EEPROM `0x0174..0x0177`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CustomMode {
    Stock = 0,
    MTrackMemory = 1,
    DscAndMTrackMemory = 2,
    SportMTrack = 3,
}

impl CustomMode {
    pub const ALL: [CustomMode; 4] = [
        CustomMode::Stock,
        CustomMode::MTrackMemory,
        CustomMode::DscAndMTrackMemory,
        CustomMode::SportMTrack,
    ];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Stock),
            1 => Some(Self::MTrackMemory),
            2 => Some(Self::DscAndMTrackMemory),
            3 => Some(Self::SportMTrack),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stock => "0: Off (Stock)",
            Self::MTrackMemory => "1: M-Track Memory",
            Self::DscAndMTrackMemory => "2: DSC + M-Track Memory",
            Self::SportMTrack => "3: Sport-Triggered M-Track",
        }
    }
}

/// Decoded 4-byte record from EEPROM `0x0174..0x0177` (`[0x46, feature_mode, saved_mode, csum]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomNvmRecord {
    pub raw: [u8; 4],
    pub valid: bool,
    pub mode: CustomMode,
    pub saved_mode: u8,
}

pub fn encode_custom_nvm(mode: CustomMode, saved_mode: u8) -> [u8; 4] {
    let b0 = CUSTOM_NVM_MAGIC;
    let b1 = mode as u8;
    let b2 = saved_mode;
    let b3 = !(b0 ^ b1 ^ b2);
    [b0, b1, b2, b3]
}

pub fn decode_custom_nvm(raw: [u8; 4]) -> CustomNvmRecord {
    let expected_csum = !(raw[0] ^ raw[1] ^ raw[2]);
    let parsed_mode = CustomMode::from_u8(raw[1]);
    let valid = raw[0] == CUSTOM_NVM_MAGIC && parsed_mode.is_some() && raw[3] == expected_csum;
    CustomNvmRecord {
        raw,
        valid,
        mode: if valid { parsed_mode.unwrap() } else { CustomMode::Stock },
        saved_mode: if valid { raw[2] } else { 1 },
    }
}

fn saved_mode_label(v: u8) -> &'static str {
    match v {
        0 => "DSC Off (0)",
        1 => "DSC On (1)",
        4 => "M-Track (4)",
        _ => "other",
    }
}

/// Live custom-firmware capability reply from KWP `21 46` (`61 46 'E' '4' '6' <ver> <fmode> <smode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomFwProbe {
    pub version: u8,
    pub live_mode: Option<CustomMode>,
    pub live_saved_mode: u8,
}

/// Probe KWP `21 46` on an already-open K-line session to verify our custom `817.3` firmware is
/// actually running on this module. Stock MK60s reject `21 46` with `7F 21 12`.
fn probe_custom_fw(br: &mut Bridge) -> Result<Option<CustomFwProbe>> {
    br.kline_tx(&kwp::read_by_lid(0x46))?;
    let r = kline_response(br)?;
    if r.len() >= 8 && r[0] == 0x61 && r[1] == 0x46 && &r[2..5] == b"E46" {
        Ok(Some(CustomFwProbe {
            version: r[5],
            live_mode: CustomMode::from_u8(r[6]),
            live_saved_mode: r[7],
        }))
    } else {
        Ok(None)
    }
}

/// Read the 4-byte `817.3` Custom Mode record from EEPROM `0x0174..0x0177` via KWP `0x23`,
/// and probe KWP `21 46` to confirm whether custom firmware is installed.
pub fn read_custom_mode(br: &mut Bridge, sink: Sink) -> Result<CustomNvmRecord> {
    br.kline_open(9600)?;
    open_session_unlock(br, &mut *sink)?;
    let probe = probe_custom_fw(br)?;
    let bytes = read_block(br, CUSTOM_NVM_ADDR, 4)?;
    br.kline_close().ok();
    let raw: [u8; 4] = bytes.try_into().map_err(|_| anyhow!("short 0x23 reply at 0x174"))?;
    let rec = decode_custom_nvm(raw);
    let format_saved = |mode: Option<CustomMode>, sm: u8| -> String {
        if matches!(mode, Some(CustomMode::MTrackMemory | CustomMode::DscAndMTrackMemory)) {
            format!(", remembered DSC state: {}", saved_mode_label(sm))
        } else {
            String::new()
        }
    };
    match probe {
        Some(p) => sink(Event::Log(format!(
            "Custom 817.3 FW detected via KWP 21 46 (\"E46\" v{}, live RAM: {}{}).",
            p.version,
            p.live_mode.map(|m| m.label()).unwrap_or("unknown"),
            format_saved(p.live_mode, p.live_saved_mode),
        ))),
        None => sink(Event::Log(
            "Custom 817.3 FW NOT detected (KWP 21 46 unsupported — stock firmware). Write Mode is blocked until custom FW is flashed.".into(),
        )),
    }
    if rec.valid {
        sink(Event::Log(format!(
            "EEPROM 0x{:03X}..0x{:03X}: [{:02X} {:02X} {:02X} {:02X}] -> {}{}.",
            CUSTOM_NVM_ADDR,
            CUSTOM_NVM_ADDR + 3,
            raw[0],
            raw[1],
            raw[2],
            raw[3],
            rec.mode.label(),
            format_saved(Some(rec.mode), rec.saved_mode),
        )));
    } else {
        sink(Event::Log(format!(
            "EEPROM 0x{:03X}..0x{:03X}: [{:02X} {:02X} {:02X} {:02X}] (uninitialized / stock default -> {}).",
            CUSTOM_NVM_ADDR,
            CUSTOM_NVM_ADDR + 3,
            raw[0],
            raw[1],
            raw[2],
            raw[3],
            rec.mode.label(),
        )));
    }
    Ok(rec)
}

/// Write the 4-byte `817.3` Custom Mode record (`[0x46, mode, saved_mode, csum]`) to EEPROM
/// `0x0174..0x0177` via KWP `0x3D` (level `0x7F` unlock), skipping equal bytes and verifying
/// readback. Refuses to write unless KWP `21 46` confirms our custom `817.3` firmware is running.
pub fn write_custom_mode(br: &mut Bridge, mode: CustomMode, sink: Sink) -> Result<CustomNvmRecord> {
    sink(Event::Log(format!(
        "Setting 817.3 Custom Mode @ 0x{:03X}..0x{:03X} to {}...",
        CUSTOM_NVM_ADDR,
        CUSTOM_NVM_ADDR + 3,
        mode.label()
    )));
    reestablish_7f(br, &mut *sink)?;

    // Capability gate: refuse to blindly touch EEPROM unless custom 817.3 FW answers KWP 21 46.
    let probe = with_recovery(br, &mut *sink, 3, probe_custom_fw)?;
    let Some(p) = probe else {
        br.kline_close().ok();
        anyhow::bail!(
            "Custom 817.3 firmware not detected on this module (KWP 21 46 unsupported) — refusing to write NVM 0x{:03X}. Flash the custom 817.3 image first.",
            CUSTOM_NVM_ADDR
        );
    };
    sink(Event::Log(format!(
        "Custom 817.3 FW verified via KWP 21 46 (\"E46\" v{}, live RAM: {}).",
        p.version,
        p.live_mode.map(|m| m.label()).unwrap_or("unknown"),
    )));

    let cur_vec = with_recovery(br, &mut *sink, 3, |br| read_block(br, CUSTOM_NVM_ADDR, 4))?;
    let cur_raw: [u8; 4] = cur_vec.try_into().map_err(|_| anyhow!("short 0x23 reply at 0x174"))?;
    let cur = decode_custom_nvm(cur_raw);
    let saved_mode = match mode {
        CustomMode::Stock | CustomMode::SportMTrack => 1,
        CustomMode::MTrackMemory => {
            if cur.valid && cur.saved_mode == 4 { 4 } else { 1 }
        }
        CustomMode::DscAndMTrackMemory => {
            if cur.valid && matches!(cur.saved_mode, 0 | 1 | 4) { cur.saved_mode } else { 1 }
        }
    };
    let want = encode_custom_nvm(mode, saved_mode);

    let mut written = 0u32;
    for i in 0..4 {
        if cur_raw[i] == want[i] {
            continue;
        }
        let addr = CUSTOM_NVM_ADDR + i as u16;
        let b = want[i];
        with_recovery(br, &mut *sink, 3, |br| write_one_3d(br, addr, b))?;
        written += 1;
    }

    let got_vec = with_recovery(br, &mut *sink, 3, |br| read_block(br, CUSTOM_NVM_ADDR, 4))?;
    let got_raw: [u8; 4] = got_vec.try_into().map_err(|_| anyhow!("short verify 0x23 reply at 0x174"))?;
    br.kline_close().ok();

    ensure!(
        got_raw == want,
        "817.3 Custom Mode verify mismatch at 0x174: wrote {:02X?}, read back {:02X?}",
        want,
        got_raw
    );
    let rec = decode_custom_nvm(got_raw);
    let saved_suffix = if matches!(rec.mode, CustomMode::MTrackMemory | CustomMode::DscAndMTrackMemory) {
        format!(", remembered DSC state: {}", saved_mode_label(rec.saved_mode))
    } else {
        String::new()
    };
    sink(Event::Log(format!(
        "817.3 Custom Mode saved ({written} byte(s) written, verified [{:02X} {:02X} {:02X} {:02X}] -> {}{saved_suffix}). Cycle ignition (KL15) for the new mode to take effect.",
        got_raw[0],
        got_raw[1],
        got_raw[2],
        got_raw[3],
        rec.mode.label(),
    )));
    Ok(rec)
}

/// Parse a hex-byte string (`AAF18C`, `AA F1 8C`, or `0xAAF18C`) into bytes. Whitespace and a leading
/// `0x` are ignored; the remaining hex digits must be an even count.
pub fn parse_hex_bytes(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    let cleaned: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if cleaned.is_empty() || cleaned.len() % 2 != 0 {
        return Err(format!("expected an even number of hex digits (e.g. AAF18C), got '{s}'"));
    }
    (0..cleaned.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&cleaned[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}








/// The NVM-dump directory. In a dev build it's the project-local `bench/dumps/` (resolved from core's
/// manifest dir so the printed path is clean and the same from the CLI, `cargo run`, or the bundled `.app`).
/// A release/distributed binary must NOT bake the build machine's manifest path (that leaks the username and
/// wouldn't exist on another machine), so it uses `~/.e46-mk60-tool/dumps` instead - alongside the backups dir.
/// Created if missing. Every dump writer (`dump_nvm`, the sweep's full snapshot, `nvm_walk_raw`,
/// `verify_record_write`) goes through it.
pub fn dumps_dir() -> String {
    #[cfg(debug_assertions)]
    let dir = {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest.parent().unwrap_or(manifest).join("dumps")
    };
    #[cfg(not(debug_assertions))]
    let dir = data_dir()
        .map(|d| d.join("dumps"))
        .unwrap_or_else(|| std::path::PathBuf::from("dumps"));
    std::fs::create_dir_all(&dir).ok();
    dir.to_string_lossy().into_owned()
}

/// The per-user data directory, `~/.e46-mk60-tool` - backups, the saved cable/on-car leads, the remembered
/// interface, and (release builds) NVM dumps. Resolves via `HOME`, then `USERPROFILE` (Windows, where HOME is
/// usually unset), so persistence works on every platform. `None` only if neither variable is set.
pub fn data_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| std::path::PathBuf::from(h).join(".e46-mk60-tool"))
}

/// Path storing the Gauge.S FW version the user dismissed update alerts for (shared by CLI and GUI).
fn fw_alert_dismissed_path() -> Option<std::path::PathBuf> {
    data_dir().map(|d| d.join("fw_alert_dismissed"))
}

/// Highest expected FW version for which the user chose "Don't show again", if any.
pub fn fw_alert_dismissed() -> Option<u16> {
    let raw = std::fs::read_to_string(fw_alert_dismissed_path()?).ok()?;
    let tok = raw.trim();
    if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok()
    } else {
        tok.parse::<u16>().ok()
    }
}

/// Remember that the user dismissed the update alert for `expected_ver` (a future bump will re-alert).
pub fn dismiss_fw_alert(expected_ver: u16) {
    if let Some(p) = fw_alert_dismissed_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, format!("0x{expected_ver:04X}\n"));
    }
}

/// Pure predicate: should we alert the user about an outdated Gauge.S firmware?
pub fn fw_update_alert_needed(board_fw: u16, expected_fw: u16, dismissed: Option<u16>) -> bool {
    board_fw < expected_fw && dismissed.map_or(true, |d| d < expected_fw)
}

/// Check whether `board_fw` is older than `proto::EXPECTED_FW_VER` and not dismissed by the user.
pub fn should_alert_fw_update(board_fw: u16) -> bool {
    fw_update_alert_needed(board_fw, proto::EXPECTED_FW_VER, fw_alert_dismissed())
}





/// (Re)establish an unlocked (0x7F) K-line session, tolerating a module that is temporarily down
/// (mid power-cycle): open K-line, enter session 0x87, unlock 0x7F - retrying the whole sequence up to
/// 20 times, ~750 ms apart (~15 s total), so the user can finish cycling 2-3x. Logs the "not
/// responding" hint ONCE (not per attempt); the per-attempt unlock chatter is suppressed. Leaves the
/// K-line OPEN on success; returns Err only after the window is exhausted. The common (module-up) case
/// succeeds on the first attempt with no sleep and no extra logging.
fn reestablish_7f(br: &mut Bridge, sink: Sink) -> Result<()> {
    // Generous window (~30 s): a Task-Watchdog reboot + USB re-enumeration + the ECU coming back can
    // take ~20 s together. Each failed pass runs the FULL recovery - reconnect (rides a dongle reboot /
    // re-enumeration) then CMD_KLINE_RESET (hard UART reset, clears the leading-byte desync a plain
    // re-open can't) - before retrying open+session+unlock. The healthy case returns on the first pass
    // with no recovery overhead.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut warned = false;
    loop {
        if br.kline_open(9600).is_ok() {
            br.kline_tx(&kwp::start_session(kwp::SESSION_CCP)).ok();
            let _ = kline_response(br); // the 50 87 reply is optional; the unlock is the real gate
            let mut quiet = |_: Event| {}; // suppress unlock_level_7f's per-attempt log lines
            if unlock_level_7f(br, &mut quiet).unwrap_or(false) {
                return Ok(());
            }
            br.kline_close().ok();
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("dongle/module did not recover within ~30 s - replug the Gauge.S USB-C and re-run."));
        }
        if !warned {
            sink(Event::Log(
                "Not responding (dongle reboot or K-line desync) - recovering. STOP power-cycling so recovery can finish...".into(),
            ));
            warned = true;
        }
        let _ = br.reconnect();   // polls up to ~10 s for the port to re-enumerate after a reboot
        let _ = br.kline_reset(); // CMD_KLINE_RESET - hard UART re-init on the dongle (clears a desync)
        std::thread::sleep(Duration::from_millis(250));
    }
}












/// Build a framed mfg request `[len][payload][sum]` the way `mfg_frame_check` (0x7723e) validates it:
/// `len` = payload length (class + sub + params), and `sum = (len + sum(payload)) & 0xFF` (the firmware's
/// sum loop covers buffer[0..=len], i.e. it includes the length byte). Confirmed against `mfg_frame_tx`
/// (0x773bc), which builds replies as `[len][tag][payload][sum]` with the same sum.
pub(crate) fn mfg_build_frame(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u8;
    let sum = payload.iter().fold(len, |a, &b| a.wrapping_add(b));
    let mut f = Vec::with_capacity(payload.len() + 2);
    f.push(len);
    f.extend_from_slice(payload);
    f.push(sum);
    f
}

/// One mfg entry attempt: cycle the ignition, knock `@ 01 02` at `first_delay` ms (paced ~18 ms/byte so each
/// byte clears the one-byte mailbox), send the selection `sel`, and listen. On acceptance into framed mode
/// ('j' = 0x6A, or the 'i' = 0x69 banner) it returns the captured reply and leaves the K-line OPEN and the
/// relay ON - the session is live for framed commands. Otherwise it closes the line, drops the relay, and
/// returns None. The proven entry is `first_delay` ~40 ms at 4800 8N1 with `sel` '0' (no baud switch).
fn mfg_enter_once(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
) -> Result<Option<Vec<u8>>> {
    br.relay_set(false)?;
    if br.kline_open_fmt(baud, fmt).is_err() {
        std::thread::sleep(Duration::from_millis(off_ms));
        return Ok(None);
    }
    std::thread::sleep(Duration::from_millis(off_ms));
    let t0 = Instant::now();
    br.relay_set(true)?;
    let ign_deadline = t0 + Duration::from_millis(2000);
    let mut up = false;
    loop {
        if cancel_requested() {
            break;
        }
        if let Ok(mv) = br.adc_read() {
            if mv >= threshold_mv {
                up = true;
                break;
            }
        }
        if Instant::now() >= ign_deadline {
            break;
        }
    }
    if !up || cancel_requested() {
        br.kline_close().ok();
        br.relay_set(false).ok();
        return Ok(None);
    }
    let dt = t0.elapsed().as_millis() as u64;
    if first_delay > dt {
        std::thread::sleep(Duration::from_millis(first_delay - dt));
    }
    const GAP: Duration = Duration::from_millis(18);
    // Knock: on FW >= 0x0015 this runs on the dongle (jitter-free, host-independent); otherwise it streams
    // the bytes from the host (the pre-0x0015 behaviour). Either way we get the captured window back.
    let rx = mfg_knock_window(br, sel, GAP);
    // Accepted into framed mode? 'j' (0x6A, selection accepted) or the 'i' (0x69) banner.
    if rx.iter().any(|&b| b == 0x6A || b == 0x69) {
        Ok(Some(rx)) // leave the K-line OPEN + relay ON - the session is live
    } else {
        br.kline_close().ok();
        br.relay_set(false)?;
        Ok(None)
    }
}



/// Send one already-built mfg frame on an OPEN session (does not enter or close), log the reply with our
/// half-duplex echo stripped, and return the RAW capture (pass it to [`mfg_parse_reply`] with the frame as
/// the echo). Used to send several frames in one session, e.g. the bootloader check.
pub(crate) fn mfg_tx_one(br: &mut Bridge, frame: &[u8], sink: Sink) -> Vec<u8> {
    let mut rx: Vec<u8> = Vec::new();
    kline_settle_before_tx(br); // reuse path: clear a leftover reply so this capture stays frame-aligned
    if br.kline_tx(frame).is_ok() {
        rx = kline_capture_raw(br, Duration::from_millis(50), Duration::from_millis(500)).unwrap_or_default();
    }
    let reply: Vec<u8> = if rx.starts_with(frame) { rx[frame.len()..].to_vec() } else { rx.clone() };
    let pascii: String =
        reply.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
    sink(Event::Log(format!(
        "  {} -> {} ({pascii})",
        hexs(frame),
        if reply.is_empty() { "(nothing)".into() } else { hexs(&reply) }
    )));
    rx
}

/// Capture a framed mfg reply on K-line, returning early (after a 6 ms turnaround settle) as soon
/// as our exact half-duplex echo + a complete, checksum-verified reply anchored right after the
/// echo (`[len][0xE4/0xE5][...][sum]`, including 1-byte marker-only `0xA5` ACKs) has arrived.
/// Strictly anchored after `frame` so payload bytes matching `[01 E4 E5]` can never trigger early
/// exit mid-frame; falls back to `idle` / `cap` if leading noise or silence occurs.
fn mfg_echo_reply_complete(buf: &[u8], frame: &[u8]) -> bool {
    if !buf.starts_with(frame) {
        return false;
    }
    let tail = &buf[frame.len()..];
    if tail.len() < 3 || (tail[1] & 0xFE) != 0xE4 {
        return false;
    }
    let len = tail[0] as usize;
    if len < 1 || tail.len() < len + 2 {
        return false;
    }
    let calc = tail[..=len].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    tail[len + 1] == calc
}

fn kline_capture_mfg_reply(br: &mut Bridge, frame: &[u8], idle: Duration, cap: Duration) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let start = Instant::now();
    let mut last = Instant::now();
    loop {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX && !f.payload.is_empty() {
                buf.extend_from_slice(&f.payload);
                last = Instant::now();
                if mfg_echo_reply_complete(&buf, frame) {
                    // MK60's K-line post-TX turnaround guard (0x3E054[11] = 0x00) re-enables RX
                    // immediately; 6 ms gives >25x margin over the last stop bit (~0.2 ms)
                    // without burning 40-50 ms of dead air on every K-line transaction.
                    std::thread::sleep(Duration::from_millis(6));
                    break;
                }
            }
        }
        let now = Instant::now();
        if now.duration_since(start) >= cap {
            break;
        }
        if !buf.is_empty() && now.duration_since(last) >= idle {
            break;
        }
    }
    Ok(buf)
}

/// Like [`mfg_tx_one`] but SILENT: send a frame on an open session and return the raw capture without
/// logging each exchange. Used by the MMIO sweep, which does one compact line per address instead of the
/// full per-frame K/L/K/O trace.
pub(crate) fn mfg_tx_one_quiet(br: &mut Bridge, frame: &[u8]) -> Vec<u8> {
    kline_settle_before_tx(br); // reuse path: clear a leftover reply so this capture stays frame-aligned
    if br.kline_tx(frame).is_ok() {
        kline_capture_mfg_reply(br, frame, Duration::from_millis(50), Duration::from_millis(500)).unwrap_or_default()
    } else {
        Vec::new()
    }
}




/// Parse a mfg reply `[len][marker][tag][payload][sum]` out of a raw capture (which starts with our frame
/// echo). Returns `(tag, payload)`. The reply framing was reverse-engineered on the bench: `len` counts the
/// marker + tag + payload, and `sum = (len + marker + tag + sum(payload)) & 0xFF`.
///
/// The marker is the `0xE4` family: the module sends `0xE4` on most replies but `0xE5` on others (bit 0 is a
/// toggle/flag it sets on some frames - bench-confirmed: an `0xE5` read reply checksums identically with the
/// marker byte included in the sum). We therefore accept any `marker & 0xFE == 0xE4`. Before this, every
/// `0xE5` reply failed to parse and cost a pointless relay re-entry even though the data arrived intact.
///
/// We match the marker at its expected position (tail[1], right after the length byte) first, then fall back
/// to scanning; the checksum verification rejects a false hit on an `0xE4`/`0xE5` data byte inside a payload.
pub(crate) fn mfg_parse_reply(rx: &[u8], echo: &[u8]) -> Option<(u8, Vec<u8>)> {
    // Skip our own echo at the front if present.
    let tail = if rx.starts_with(echo) { &rx[echo.len()..] } else { rx };
    let is_marker = |b: u8| b & 0xFE == 0xE4; // 0xE4 or 0xE5

    // Try each candidate marker position (expected tail[1] first, then any later 0xE4/0xE5), and return the
    // first whose length and checksum are self-consistent.
    let candidates = std::iter::once(1usize)
        .chain((0..tail.len()).filter(|&i| i != 1 && tail.get(i).copied().map(is_marker).unwrap_or(false)));
    for m in candidates {
        if m < 1 || !tail.get(m).copied().map(is_marker).unwrap_or(false) {
            continue;
        }
        let len = tail[m - 1] as usize; // counts marker + tag + payload
        if len < 2 {
            continue;
        }
        let tag = match tail.get(m + 1) {
            Some(&t) => t,
            None => continue,
        };
        let payload_len = len - 2;
        let start = m + 2;
        let payload = match tail.get(start..start + payload_len) {
            Some(p) => p.to_vec(),
            None => continue,
        };
        // Verify the checksum: sum over [len][marker][tag][payload] == the trailing sum byte.
        let frame_start = m - 1;
        let sum_idx = frame_start + 1 + len; // after the len byte + `len` body bytes
        let got = match tail.get(sum_idx) {
            Some(&b) => b,
            None => continue,
        };
        let calc = tail[frame_start..=frame_start + len].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        if got == calc {
            return Some((tag, payload));
        }
    }
    None
}





// ---- Milestone 3: prove arbitrary code execution via the factory long-frame protocol (0xA6 K/L/K/O) ----
// Hardware run #1 proved that STATIC 0xA5 pokes of the level-3 descriptor buffer (0x4011A4+) do NOT
// persist: that buffer is live firmware-managed RAM (telemetry pointers/counters overwrite it between
// staging and the trigger). The factory path instead BUILDS the descriptor with the 0xA6 long-frame
// commands, which claim the buffer: K(init) -> L(append) -> K(finalize) -> O(exec). Pinned from the
// 820.3 non-M disassembly; full derivation in work/m3-klq-longframe-protocol.md.
//
//   K-init     A6 4B "00000000" "10020000"  -> [desc-3]='@'(0x40), length 0 (claims the buffer)
//   L-append   A6 4C 00 00 <stub>           -> raw bytes: desc[0]=0x0000, stub lands at desc+6
//   K-finalize A6 4B <P1> "00000000"        -> byte-sum checksum gate, then [desc-3]=0x80 (exec-ready)
//                  P1 = (sum16(stub) << 16) | (stub.len()+2)
//   O-exec     A6 4F                         -> mfg_rx_service: jsr desc + desc[0] + 6 = desc+6 = stub
//
// The stub runs at desc+6 (0x4011B0) with r2 = desc+2; it must write its marker to ABSOLUTE scratch
// OUTSIDE the descriptor buffer (writing (r2+8) would land in its own bytes and corrupt the return).
const EXEC_CTRL: u32 = 0x0040_11A7; // control byte = descriptor-3; '@'(0x40) filling -> 0x80 exec-ready
const EXEC_MARK: u32 = 0x0040_1400; // M1-proven writable scratch; the stub writes the marker byte here.
// NOTE: 0x401400 is the only address we've round-tripped on hardware (M1), but it falls within the
// level-3 descriptor buffer window (0x4011A4..0x401700). It's far above the staged stub (desc+6..),
// so the stub can't self-corrupt, but if the firmware's buffer machinery reaches it the marker could
// be disturbed. The pre-clear to 0x00 + before/after read distinguishes exec (0x5A) from no-exec
// (0x00) from clobber (other). If it proves unstable, move the marker above the buffer (0x401700+).
const EXEC_MARK_VAL: u8 = 0x5A; // distinctive marker the stub writes

/// The M-CORE stub, uploaded via the 'L' long-frame and executed at desc+6. It builds the absolute
/// address 0x00401400 and stores EXEC_MARK_VAL there, then returns via jmp r15. It uses only r3/r4/r5
/// (the handler saves/restores r13-r15, and the 0xA6 'O' handler only checks r2 != 0 afterward, which
/// the stub leaves untouched at desc+2). 14 bytes, big-endian 16-bit instructions:
///   bgeni r4,0x16    (0x3364)  r4 = 1<<22 = 0x400000
///   movi  r5,0x14    (0x6145)  r5 = 0x14
///   lsli  r5,0x8     (0x3C85)  r5 = 0x1400
///   or    r4,r5      (0x1E54)  r4 = 0x401400
///   movi  r3,0x5A    (0x65A3)  r3 = marker
///   st.b  r3,(r4,0)  (0xB304)  [0x401400] = 0x5A
///   jmp   r15        (0x00CF)
/// Build an exec-probe stub writing `EXEC_MARK_VAL` (0x5A) to `mark_addr`.
/// Uses only r3/r4/r5 (preserves r0/r2/r8..r15). Ends `jmp r15`.
fn exec_stub_at(mark_addr: u32) -> Vec<u8> {
    if mark_addr == EXEC_MARK {
        // Exact historical 14-byte encoding locked down by `mfg_exec_layout` unit test.
        return vec![0x33, 0x64, 0x61, 0x45, 0x3C, 0x85, 0x1E, 0x54, 0x65, 0xA3, 0xB3, 0x04, 0x00, 0xCF];
    }
    let mut s = mcore_build_u32(4, 5, mark_addr);
    s.extend_from_slice(&[0x65, 0xA3, 0xB3, 0x04, 0x00, 0xCF]); // movi r3,0x5A ; st.b r3,(r4,0) ; jmp r15
    s
}

/// The default 6 KB SRAM exec-probe stub (writes `EXEC_MARK_VAL` to `EXEC_MARK = 0x00401400`).
#[cfg(test)]
fn exec_stub() -> Vec<u8> {
    exec_stub_at(EXEC_MARK)
}

/// P1 for the K-finalize frame: high halfword = 16-bit byte-sum of the stub (the checksum the finalize
/// validates over desc+6..), low halfword = declared length = stub.len()+2. (The append writes the
/// 2-byte offset header + stub with a 4-byte skipped reserved slot; the finalize's length check is
/// against declared+4 = accumulated, and the checksum range is exactly the stub bytes.)
fn exec_finalize_p1(stub: &[u8]) -> u32 {
    let sum16: u32 = stub.iter().map(|&b| b as u32).sum::<u32>() & 0xFFFF;
    let declared = stub.len() as u32 + 2;
    (sum16 << 16) | declared
}

/// Max stub bytes per `L` frame. The module rejects an oversized framed command (an L frame with a
/// 44-byte stub -> 50-byte wire frame got no reply; a 34-byte stub -> 40-byte frame worked). 24 keeps
/// each L frame small (wire <= ~30 bytes), well under the limit, and matches the 0xA5 'U' 24-byte chunk.
const EXEC_L_CHUNK: usize = 24;

/// The `L`-append frames for `stub`, chunked so no frame is oversized. The FIRST frame carries the 2-byte
/// offset halfword (00 00) then the first chunk; later frames carry raw stub bytes that append
/// contiguously (the descriptor length accumulates; the 4-byte reserved-slot skip only fires on the first).
fn exec_l_frames(stub: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut i = 0;
    let mut first = true;
    while first || i < stub.len() {
        let take = EXEC_L_CHUNK.min(stub.len() - i);
        let mut p = vec![0xA6u8, b'L'];
        if first {
            p.push(0x00);
            p.push(0x00); // offset halfword 0 -> jsr lands on desc+6
            first = false;
        }
        p.extend_from_slice(&stub[i..i + take]);
        frames.push(mfg_build_frame(&p));
        i += take;
    }
    frames
}

/// Build the frames of the K/L/K/O exec sequence for `stub`: K-init, the (chunked) L-append frames,
/// K-finalize, O-exec. Pure (no I/O) so it is unit-testable.
fn exec_frames(stub: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>, Vec<u8>, Vec<u8>) {
    let k_init = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(b"00000000"); // P1 (not checked on the '0' init slot)
        p.extend_from_slice(b"10020000"); // P2: char0='1' (nonzero), slot char1='0', table id "02"
        mfg_build_frame(&p)
    };
    let l_frames = exec_l_frames(stub);
    let k_final = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(format!("{:08X}", exec_finalize_p1(stub)).as_bytes()); // P1 = len+checksum
        p.extend_from_slice(b"00000000"); // P2 char0='0' -> finalize branch (stack[0]==0)
        mfg_build_frame(&p)
    };
    let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
    (k_init, l_frames, k_final, o_exec)
}

/// Build a `0xA5 'T'` frame. NOTE: per the mfg_test_cycle analysis, `0xA5 'T'` writes into the data-item
/// DIRECTORY entry, NOT to an arbitrary RAM address - so this does not poke `addr`. Kept only for the few
/// places that genuinely want the directory path; for a RAM write use [`exec_write_word`] (`0xA5 'R'`).
fn exec_write_frame(addr: u32, bytes: &[u8]) -> Vec<u8> {
    let mut p = vec![0xA5u8, b'T'];
    p.extend_from_slice(format!("{addr:08X}").as_bytes());
    p.extend_from_slice(bytes);
    mfg_build_frame(&p)
}

/// Build a `0xA5 'R'` write-to-RAM frame: address as 8 hex chars, then the 32-bit value as 8 hex chars -
/// the write counterpart of the `0xA4 'U'` read (which is `[0xA4,'U', addr8hex, len8hex]`). `0xA5 'R'`
/// writes the value to ANY address (needs level 2). This is the command the dump uses to put LO/HI/START/
/// END into the mailbox - the old `0xA5 'T'` path wrote the directory, so the mailbox never got the args.
pub(crate) fn exec_write_word(addr: u32, value: u32) -> Vec<u8> {
    let mut p = vec![0xA5u8, b'R'];
    p.extend_from_slice(format!("{addr:08X}").as_bytes());
    p.extend_from_slice(format!("{value:08X}").as_bytes());
    // Width nibble: the 'R' handler reads reqbuf[0x13] (the byte right after the 8-hex value) & 0xF as the
    // store width - 0/1 -> st.b, 2 -> st.h, 3..15 -> st.w (full 32-bit word). It MUST be an explicit frame
    // byte: without it the checksum lands at that offset and its low nibble (often 2) selects st.h, which
    // wrote only the low 16 bits (the V<<16 bug). 0x04 forces st.w. mfg_build_frame re-sums past it.
    p.push(0x04);
    mfg_build_frame(&p)
}

/// Build a `0xA5 'U'` raw binary block-write frame (up to 24 raw binary bytes per frame to ANY
/// arbitrary SRAM address; verified in 817.3 `0x1B558`, 820.3 `0x1B340`, 870.3 `0x17A20`, 862.3
/// `0x0F6DC`). Wire layout: `[len, 0xA5, 'U', <8 hex addr>, <count 1..=24>, <raw bytes>, cksum]`.
fn exec_write_block(addr: u32, data: &[u8]) -> Vec<u8> {
    debug_assert!(!data.is_empty() && data.len() <= 24);
    let mut p = Vec::with_capacity(11 + data.len());
    p.push(0xA5);
    p.push(b'U');
    p.extend_from_slice(format!("{addr:08X}").as_bytes());
    p.push(data.len() as u8);
    p.extend_from_slice(data);
    mfg_build_frame(&p)
}

/// Build the 0xA6 K/L/K/O frames that arm `0xA6 'O'` to jump straight to `target_addr` via the
/// descriptor's 16-bit offset halfword `desc[0] = target_addr - (desc + 6)`. Writes ONLY the 2
/// bytes `desc+0..desc+1` (plus MK60's own 4-byte reserved slot `desc+2..desc+5`) — ZERO bytes
/// are written at or past `desc+6`, avoiding all live firmware BSS (such as `817.3`'s
/// `kwp_valve_pump_test_drive` solenoid state struct at `desc+118..desc+192`).
fn exec_jump_frames(desc: u32, target_addr: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let diff = target_addr
        .checked_sub(desc + 6)
        .expect("exec_jump_frames: target_addr must be >= desc + 6");
    let offset = u16::try_from(diff).expect("exec_jump_frames: offset must fit in u16");
    let hi = (offset >> 8) as u8;
    let lo = (offset & 0xFF) as u8;
    let k_init = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(b"00000000");
        p.extend_from_slice(b"10020000");
        mfg_build_frame(&p)
    };
    let l_offset = mfg_build_frame(&[0xA6u8, b'L', hi, lo]);
    let sum = (hi as u32 + lo as u32) & 0xFFFF;
    let p1 = (sum << 16) | 2;
    let k_final = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(format!("{p1:08X}").as_bytes());
        p.extend_from_slice(b"00000000");
        mfg_build_frame(&p)
    };
    let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
    (k_init, l_offset, k_final, o_exec)
}

/// Arm `0xA6 'O'` to jump to `target_addr` (code must already reside at `target_addr`) using
/// ONLY the 2-byte `desc[0]` offset halfword (zero bytes written past `desc+5`).
fn arm_desc_jump(br: &mut Bridge, desc: u32, target_addr: u32, verbose_sink: Option<Sink>) -> bool {
    let (k_init, l_offset, k_final, _) = exec_jump_frames(desc, target_addr);
    let mut vsink = verbose_sink;
    for attempt in 0..2 {
        let _ = kline_drain_stale(br, Duration::from_millis(12), Duration::from_millis(45));
        let r = if let Some(s) = vsink.as_deref_mut() {
            s(Event::Log(format!("  arm 0xA6 desc[0] -> 0x{target_addr:08X}:")));
            log_frame_reply(br, &k_init, s);
            log_frame_reply(br, &l_offset, s);
            mfg_tx_one(br, &k_final, s)
        } else {
            let _ = mfg_tx_one_quiet(br, &k_init);
            let _ = mfg_tx_one_quiet(br, &l_offset);
            mfg_tx_one_quiet(br, &k_final)
        };
        if matches!(mfg_parse_reply(&r, &k_final), Some((0x01, _))) {
            return true;
        }
        if attempt == 0 {
            br.kline_reset().ok();
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    false
}

/// Check whether a raw mfg capture contains a valid checksummed reply, INCLUDING MK60's 1-byte
/// body ACK (`[0x01][0xE4/0xE5][sum]`) that `0xA5 'R'` and `0xA5 'U'` return (no tag byte, so
/// [`mfg_parse_reply`] ignores `len < 2`).
fn mfg_reply_is_ack(rx: &[u8], echo: &[u8]) -> bool {
    if mfg_parse_reply(rx, echo).is_some() {
        return true;
    }
    let tail = if rx.starts_with(echo) { &rx[echo.len()..] } else { rx };
    for m in 1..tail.len() {
        if tail[m] & 0xFE == 0xE4 && tail[m - 1] == 0x01 {
            if let Some(&got) = tail.get(m + 1) {
                let calc = 0x01u8.wrapping_add(tail[m]);
                if got == calc {
                    return true;
                }
            }
        }
    }
    false
}

/// Bulk-verify `expected` (4-byte padded) at `target_addr` via `0xA4 'U'` (32 B chunks, safely
/// under MK60's 36 B / 38 B `0xA4 'U'` firmware cap on 862.3 / 817.3) and patch any mismatched
/// 32-bit word via `write_word_verified`. Returns `Some(patched_words)` when 100% verified, or
/// `None` if a word could not be patched.
fn verify_and_patch_sram(br: &mut Bridge, target_addr: u32, expected: &[u8]) -> Option<usize> {
    debug_assert_eq!(expected.len() % 4, 0);
    let mut off = 0usize;
    let mut patched = 0usize;
    while off < expected.len() {
        // MK60 clamps `0xA4 'U'` reads to 36 B (862.3 @ 0x0F346) / 38 B (817.3 @ 0x1B16A);
        // 32 B is word-aligned and universally accepted without truncation.
        let take = (expected.len() - off).min(32);
        let chunk_addr = target_addr + off as u32;
        let read = mfg_read_reply(br, chunk_addr, take as u8).or_else(|| {
            br.kline_reset().ok();
            std::thread::sleep(Duration::from_millis(10));
            mfg_read_reply(br, chunk_addr, take as u8)
        });
        let got = match read {
            Some((0x72, b)) if b.len() >= take => Some(b),
            _ => None,
        };
        let mut w = 0usize;
        while w < take {
            let exp_word = u32::from_be_bytes([
                expected[off + w],
                expected[off + w + 1],
                expected[off + w + 2],
                expected[off + w + 3],
            ]);
            let matches = got.as_ref().is_some_and(|b| {
                b[w..w + 4] == expected[off + w..off + w + 4]
            });
            if !matches {
                if write_word_verified(br, chunk_addr + w as u32, exp_word) != exp_word {
                    return None;
                }
                patched += 1;
            }
            w += 4;
        }
        off += take;
    }
    Some(patched)
}

/// Stage `bytes` into guaranteed-free upper SRAM at `target_addr` and arm `0xA6 'O'` to jump
/// there via `desc[0]`, writing ZERO bytes past `desc+5` (never corrupting live BSS).
///
/// Uses MK60's native `0xA5 'U'` raw binary block write (up to 24 B/frame, universal across
/// 817.3/820.3/870.3/862.3) with per-frame ACK check + retry, bulk-verifies via `0xA4 'U'`
/// (patching any glitch via `write_word_verified`), and arms `desc[0]` with a single 2-byte `L`
/// frame + `K-finalize`.
fn stage_to_upper_sram(
    br: &mut Bridge,
    desc: u32,
    target_addr: u32,
    bytes: &[u8],
    verbose_sink: Option<Sink>,
) -> bool {
    stage_to_upper_sram_stats(br, desc, target_addr, bytes, verbose_sink).is_some()
}

/// Like [`stage_to_upper_sram`], returning `Some((ack_blocks, total_blocks, patched_words))` on
/// success so callers can log staging telemetry if a fallback occurs.
fn stage_to_upper_sram_stats(
    br: &mut Bridge,
    desc: u32,
    target_addr: u32,
    bytes: &[u8],
    verbose_sink: Option<Sink>,
) -> Option<(usize, usize, usize)> {
    if target_addr < desc + 6 || target_addr % 4 != 0 || (target_addr - (desc + 6)) > 0xFFFF {
        return None;
    }
    let mut padded = bytes.to_vec();
    while padded.len() % 4 != 0 {
        padded.push(0x00);
    }
    let mut off = 0usize;
    let mut ack_blocks = 0usize;
    let mut total_blocks = 0usize;
    while off < padded.len() {
        let take = (padded.len() - off).min(24);
        let frame = exec_write_block(target_addr + off as u32, &padded[off..off + take]);
        total_blocks += 1;
        let mut acked = false;
        for attempt in 0..3 {
            let _ = kline_drain_stale(br, Duration::from_millis(8), Duration::from_millis(35));
            let rx = mfg_tx_one_quiet(br, &frame);
            if mfg_reply_is_ack(&rx, &frame) {
                acked = true;
                ack_blocks += 1;
                break;
            }
            if attempt < 2 {
                br.kline_reset().ok();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // If block 0 got zero ACKs after 3 attempts, 0xA5 'U' is likely unsupported/blocked on
        // this unit — skip remaining 0xA5 'U' timeouts and let verify_and_patch_sram write it.
        if !acked && off == 0 {
            break;
        }
        off += take;
    }
    let patched = verify_and_patch_sram(br, target_addr, &padded)?;
    if !arm_desc_jump(br, desc, target_addr, verbose_sink) {
        return None;
    }
    Some((ack_blocks, total_blocks, patched))
}

/// Write a 32-bit `value` to RAM `addr` via `0xA5 'R'` and READ IT BACK (`0xA4 'U'`) to confirm it landed,
/// retrying up to 4 times. Back-to-back writes can desync the dongle's K-line framing (the 2nd+ frame's
/// address/value fields land shifted), so each mailbox word is written and verified in isolation. Returns
/// the value actually read back (== `value` on success; the last mismatching read otherwise). A short
/// drain before each attempt clears a leftover ack so the write frame stays aligned.
pub(crate) fn write_word_verified(br: &mut Bridge, addr: u32, value: u32) -> u32 {
    let mut seen = 0u32;
    for _ in 0..4 {
        let _ = kline_drain_stale(br, Duration::from_millis(12), Duration::from_millis(60));
        let _ = mfg_tx_one_quiet(br, &exec_write_word(addr, value));
        if let Some((0x72, b)) = mfg_read_reply(br, addr, 4) {
            if b.len() >= 4 {
                seen = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                if seen == value {
                    return seen;
                }
            }
        }
    }
    seen
}


// ---- Flash-write sanity probe: does a PLAIN CPU store program flash? (expected: NO) ----
// Reuses the proven K/L/K/O exec path, but the uploaded stub, after writing the exec marker, attempts a
// plain `st.b` to an ERASED flash byte (0x3E8B4 = 0xFF). NOR flash needs the controller's unlock+program
// command sequence; a lone store should leave it 0xFF. If it changes, a plain store programs flash (a big
// surprise that would shortcut the whole flash-controller reverse). 0x3E8B4 is inside the boot-checksum
// range, but writing an erased byte there can at most clear bits; a failed checksum degrades ABS without
// bricking the diag door (see work/poc-append-byte-assessment.md), and we expect no change anyway.



// ---- Flash-controller register probe (M5a hw base-confirm): 0xA4 can't read MMIO (width-restricted
// block read -> no reply), so an uploaded stub does proper-width CPU loads of the flash registers into
// scratch RAM, which 0xA4 reads cleanly. Reads CHIPID (0xFF0006, halfword), MCR (0xF60000, word) and
// LMLR (0xF60004, word). Read-only; confirms the SC550080 H7Fa flash controller base on the non-M.
const REG_SCRATCH: u32 = 0x0040_1400; // s55 @+0, value @+4 (word), s66 @+8

/// Push `movi into,(byte&0x7F)` and, for a high byte, `bseti into,7` - so any 0..0xFF lands in `into`.
fn mcore_push_byte(out: &mut Vec<u16>, into: u8, byte: u8) {
    out.push(0x6000 | ((byte as u16 & 0x7F) << 4) | into as u16); // movi into, byte&0x7F
    if byte & 0x80 != 0 {
        out.push(0x3400 | (7u16 << 4) | into as u16); // bseti into, 7
    }
}

/// Emit M-CORE (big-endian halfword) code that loads the 32-bit `addr` into `reg`, using `tmp` as scratch.
/// General: builds the address byte by byte (MSB first), skipping leading zero bytes.
fn mcore_build_u32(reg: u8, tmp: u8, addr: u32) -> Vec<u8> {
    let mut w: Vec<u16> = Vec::new();
    let mut started = false;
    for &byte in &addr.to_be_bytes() {
        if !started {
            if byte == 0 {
                continue;
            }
            mcore_push_byte(&mut w, reg, byte);
            started = true;
        } else {
            w.push(0x3C00 | (8u16 << 4) | reg as u16); // lsli reg, 8
            if byte != 0 {
                mcore_push_byte(&mut w, tmp, byte);
                w.push(0x1E00 | ((tmp as u16) << 4) | reg as u16); // or reg, tmp
            }
        }
    }
    if !started {
        w.push(0x6000 | reg as u16); // movi reg, 0
    }
    w.iter().flat_map(|x| [(x >> 8) as u8, *x as u8]).collect()
}

/// Single-address MMIO read probe. Builds `addr` into r4, reads it at `width` (1=byte, 2=halfword,
/// 4=word), stores the value to scratch +4, with a sentinel before (ran) and after (read survived). One
/// address per run so a faulting/hanging probe is isolated. The non-M peripheral registers are 16-bit,
/// so a WORD read is the wrong width and FAULTS - halfword (2) is the right default. r2 untouched.
///   r5 = 0x401400 ; sentinel 0x55 -> +0 ; ZERO +1..+8 ; build addr in r4 ; ld.X r3,(r4,0) ; st.X r3 -> +4 ;
///   sentinel 0x66 -> +8 ; jmp r15
/// The stub zeroes +1..+8 itself so the whole 9-byte result block is STUB-determined, not reliant on the
/// caller's scratch pre-clear - which does not reliably land on a REUSED (keep-alive) session, leaving
/// frame-fragment garbage in the don't-care bytes. With this, a fault reads a clean `55 00..00` and a mapped
/// read `55 00 00 00 <value> .. 66`, identical fresh or reused.
#[cfg(test)]
fn mmio_probe_stub(addr: u32, width: u8) -> Vec<u8> {
    mmio_probe_stub_at(addr, width, REG_SCRATCH)
}

fn mmio_probe_stub_at(addr: u32, width: u8, scratch: u32) -> Vec<u8> {
    let mut s: Vec<u8> = if scratch == REG_SCRATCH {
        vec![0x33, 0x65, 0x61, 0x46, 0x3C, 0x86, 0x1E, 0x65] // exact 8-byte r5 = 0x401400
    } else {
        mcore_build_u32(5, 6, scratch)
    };
    s.extend_from_slice(&[
        0x65, 0x53, 0xB3, 0x05, // sentinel 0x55 -> +0
        // zero +1..+8 (r3=0): st.b +1/+2/+3, st.w +4..+7, st.b +8. The value/0x66 below overwrite what they
        // use; on a fault the ld traps and these zeros remain, giving a clean 55 00..00.
        0x60, 0x03, // movi r3, 0
        0xB3, 0x15, // st.b r3,(r5,1)
        0xB3, 0x25, // st.b r3,(r5,2)
        0xB3, 0x35, // st.b r3,(r5,3)
        0x93, 0x15, // st.w r3,(r5,1) -> zeros +4..+7
        0xB3, 0x85, // st.b r3,(r5,8)
    ]);
    s.extend_from_slice(&mcore_build_u32(4, 6, addr)); // r4 = addr (scratch r6)
    match width {
        4 => s.extend_from_slice(&[0x83, 0x04, 0x93, 0x15]), // ld.w r3,(r4,0) ; st.w r3,(r5,1)   -> +4 (word)
        1 => s.extend_from_slice(&[0xA3, 0x04, 0xB3, 0x45]), // ld.b r3,(r4,0) ; st.b r3,(r5,4)   -> +4 (byte)
        _ => s.extend_from_slice(&[0xC3, 0x04, 0xD3, 0x25]), // ld.h r3,(r4,0) ; st.h r3,(r5,2hw) -> +4 (halfword)
    }
    s.extend_from_slice(&[0x66, 0x63, 0xB3, 0x85]); // movi r3,0x66 ; st.b r3,(r5,8) -> +8 read-survived sentinel
    s.extend_from_slice(&[0x00, 0xCF]); // jmp r15
    s
}

/// Single-address MMIO read probe. Enters, raises to level 3, pre-clears scratch, runs the K/L/K/O exec
/// with a stub that reads `addr` (word unless `byte`), then reads back the value + sentinels. One address
/// per run so a faulting/hanging probe is isolated - hold the full dump; a hang needs a KL30 power cycle.
/// Use to hunt the non-M flash-controller registers (not in the app image) and to sanity-check known
/// peripherals (0xFF8032 reads 0x00D8). Read-only.
#[allow(clippy::too_many_arguments)]
pub fn mfg_mmio_read(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    addr: u32,
    width: u8,
    sink: Sink,
) -> Result<()> {
    let width = if matches!(width, 1 | 2 | 4) { width } else { 2 };
    let wname = match width {
        1 => "byte",
        4 => "word",
        _ => "halfword",
    };
    sink(Event::Log(format!(
        "mfg mmio-read 0x{addr:08X} ({wname}): read-only, one address isolated. A hang needs a KL30 power cycle."
    )));
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
        br.relay_set(false).ok();
        sink(Event::Log("mfg mmio-read: could not enter the session.".into()));
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(200));

    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let rr = mfg_tx_one(br, &raise3, sink);
    match mfg_parse_reply(&rr, &raise3) {
        Some((0x66, p)) => sink(Event::Log(format!("  level raise: level {}", p.iter().map(|&b| b as char).collect::<String>()))),
        Some((t, _)) => sink(Event::Log(format!("  level raise: tag 0x{t:02X} (expected 'f'); level-3 may have been refused."))),
        None => sink(Event::Log("  level raise: no parseable reply; level-3 may have been refused.".into())),
    }

    let layout = detect_sram_layout(br, Some(sink));
    let scratch = layout.reg_scratch;
    let stub = mmio_probe_stub_at(addr, width, scratch);
    let (k_init, l_frames, k_final, o_exec) = exec_frames(&stub);
    sink(Event::Log(format!(
        "mfg mmio-read 0x{addr:08X} ({wname}): stub {} (P1=0x{:08X}, scratch 0x{scratch:08X}).",
        hexs(&stub),
        exec_finalize_p1(&stub)
    )));

    // pre-clear scratch so stale data can't masquerade as a register value / sentinel
    let _ = mfg_tx_one(br, &exec_write_frame(scratch, &[0u8; 12]), sink);

    sink(Event::Log("  K-init / L-append / K-finalize:".into()));
    log_frame_reply(br, &k_init, sink);
    for lf in &l_frames {
        log_frame_reply(br, lf, sink);
    }
    log_frame_reply(br, &k_final, sink);
    if layout.is_6k {
        if let Some((0x72, got)) = mfg_read_reply(br, EXEC_CTRL, 1) {
            sink(Event::Log(format!("  control byte @0x{EXEC_CTRL:08X}: {} ({})", hexs(&got), if got.first() == Some(&0x80) { "0x80 exec-ready" } else { "NOT 0x80" })));
        }
    }

    sink(Event::Log("  O-exec (trigger jsr):".into()));
    let _ = mfg_tx_one(br, &o_exec, sink);
    std::thread::sleep(Duration::from_millis(100));
    let regs = mfg_read_reply(br, scratch, 9);

    mfg_session_teardown(br, sink);

    match &regs {
        Some((0x72, b)) if b.len() >= 9 => {
            sink(Event::Log(format!("  scratch 0x{scratch:08X} x9: {}", hexs(b))));
            let (ran, read_ok) = (b[0] == 0x55, b[8] == 0x66);
            if !ran {
                sink(Event::Log("  STUB DID NOT RUN: sentinel 0x55 absent at +0.".into()));
                return Ok(());
            }
            sink(Event::Log("  stub ran (0x55 @+0).".into()));
            if read_ok {
                let shown = match width {
                    1 => format!("0x{:02X} (byte)", b[4]),
                    4 => format!("0x{:08X} (word)", ((b[4] as u32) << 24) | ((b[5] as u32) << 16) | ((b[6] as u32) << 8) | b[7] as u32),
                    _ => format!("0x{:04X} (halfword)", ((b[4] as u16) << 8) | b[5] as u16),
                };
                sink(Event::Log(format!("  0x{addr:08X} = {shown}  [read OK - 0x66 @+8]. Address is MAPPED and readable.")));
            } else {
                sink(Event::Log(format!("  0x{addr:08X}: READ FAULTED ({wname}; 0x55 ran, no 0x66 @+8) - unmapped, OR the wrong width (non-M peripherals are 16-bit; a WORD read faults - retry as halfword/byte). Session survived (trapped, not hung).")));
            }
        }
        Some((0x72, b)) => sink(Event::Log(format!("  scratch read-back short ({} bytes): {}", b.len(), hexs(b)))),
        Some((t, b)) => sink(Event::Log(format!("  scratch read-back tag 0x{t:02X}: {}", hexs(b)))),
        None => sink(Event::Log(format!("  0x{addr:08X}: no scratch reply - the session dropped (a bad MMIO read can fault/HANG; if the module is wedged, power-cycle KL30 to recover).", ))),
    }
    Ok(())
}

/// Upload and run an ARBITRARY M-CORE routine via the proven 0xA6 K/L/K/O exec path, then read back a
/// block of scratch RAM. Generalises [`mfg_mmio_read`]: identical session / level-3 / K-L-K-O machinery,
/// but the caller supplies the code (`routine`, raw big-endian M-CORE machine code) and the read-back
/// window (`read_addr` + `read_len`). NO preamble is injected - the bytes run VERBATIM. Entry contract:
/// the routine runs at desc+6 (0x4011B0) with r2 = desc+2, r15 = return link, and r0 = stack pointer; the
/// 'O' handler saves/restores r13-r15 and post-checks r2 != 0. So the routine MUST keep r0, r2 and r15
/// intact (r1 and r3-r14 are free scratch), MUST end in `jmp r15` (00 CF), and must write any results to
/// absolute scratch ABOVE the staged code
/// (0x401400 is the proven M1 scratch - inside the level-3 buffer window 0x4011A4..0x401700 but ~0x250 above
/// desc+6, so it can't self-corrupt). The read-back is dumped raw - the stubs here write 0x55 @+0 as a "ran"
/// marker (the mmio stub also puts 0x66 @+8), but layout beyond that is routine-specific.
/// CAUTION: this runs arbitrary code on the live module at the 'O' handler's privilege level - NOT confirmed
/// supervisor (a privileged insn like `mfcr` traps if the exec is user-mode; MMIO/RAM access works either way
/// since it isn't privilege-gated - which is why the no-`mfcr` mmio stubs "work" without proving supervisor).
/// A routine that faults, loops, or never returns can HANG it (KL30 power cycle to recover). Keep routines
/// read/compute-only unless you know exactly what a write will do.
/// Run a single routine via the 0xA6 K/L/K/O exec path. With mailbox setup (default), the host first
/// discovers the per-session descriptor, writes the derived data-buffer bounds (START/END) into the mailbox,
/// prepends `r5 = MBOX` to the routine, execs, and reads the mailbox out (STATUS/COUNT/PSR header + COUNT
/// bytes of payload from START). With `no_mailbox_setup`, the routine runs verbatim with no setup and no
/// read-back - the caller inspects memory itself. The mailbox args (arg0..arg3 at MBOX+0x00..0x0F) are the
/// general input array from `args`; the routine derives its own data buffer. CAUTION: arbitrary code at the
/// 'O' handler's privilege; a routine that faults/loops wedges the
/// module (KL30 to recover).
/// Run a single routine on an ALREADY-OPEN OEM manufacturing session (no ignition cycle, no
/// teardown — leaves K-line open and session live for subsequent runs).
#[allow(clippy::too_many_arguments)]
pub fn mfg_exec_routine_on_live_session(
    br: &mut Bridge,
    routine: &[u8],
    no_mailbox_setup: bool,
    args: &[u32],
    kline_stage: bool,
    verbose: bool,
    sink: Sink,
) -> Result<()> {
    if routine.is_empty() {
        sink(Event::Log("mfg exec-routine: empty routine; nothing to run.".into()));
        return Ok(());
    }
    let ends_ret = routine.len() >= 2 && routine[routine.len() - 2] == 0x00 && routine[routine.len() - 1] == 0xCF;
    sink(Event::Log(format!(
        "mfg exec-routine (live session): {} bytes [{}], {}.",
        routine.len(),
        hexs(routine),
        if no_mailbox_setup { "NO mailbox setup (raw exec, no read-back)" } else { "mailbox setup (r5 = MBOX)" }
    )));
    if !ends_ret {
        sink(Event::Log("  WARNING: routine does not end in 00 CF (jmp r15); it may not return and can wedge the session.".into()));
    }

    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let rr = mfg_tx_one(br, &raise3, sink);
    match mfg_parse_reply(&rr, &raise3) {
        Some((0x66, p)) => sink(Event::Log(format!("  level raise: level {}", p.iter().map(|&b| b as char).collect::<String>()))),
        Some((t, _)) => sink(Event::Log(format!("  level raise: tag 0x{t:02X} (expected 'f'); level-3 may have been refused."))),
        None => sink(Event::Log("  level raise: no parseable reply; level-3 may have been refused.".into())),
    }

    // ---- NO mailbox setup: stage + exec the routine verbatim, no read-back (caller inspects via 0xA4) ----
    if no_mailbox_setup {
        let frames = exec_frames(routine);
        stage_and_exec(br, &frames, verbose, sink);
        std::thread::sleep(Duration::from_millis(100));
        sink(Event::Log("  ran with no mailbox setup - no automatic read-back; inspect memory yourself (0xA4 'U' reads).".into()));
        return Ok(());
    }

    // ---- mailbox setup: detect 4 KB vs 6 KB SRAM, discover desc, hand MBOX to routine in r5 ----
    let layout = detect_sram_layout(br, Some(sink));
    let desc = match mailbox_discover(br, layout, sink) {
        Some(d) => d,
        None => {
            sink(Event::Log("mfg exec-routine: mailbox discovery failed; aborting (use No Mailbox Setup to exec raw).".into()));
            return Ok(());
        }
    };
    let mbox = layout.mbox_addr; // mailbox header, pinned against detected SRAM ceiling
    let start_addr = layout.mbox_start; // DATA buffer base (= mbox + MBOX_HDR)
    let end_addr = layout.buf_end;
    let code_room = mbox.saturating_sub(desc + 6);

    if args.len() > 4 {
        sink(Event::Log(format!(
            "mfg exec-routine: too many args ({}) - the mailbox header holds 4 words (arg0..arg3).",
            args.len()
        )));
        return Ok(());
    }

    // Stage the routine BEFORE writing user MBOX args (CAN loader temporarily uses MBOX+0x00..0x0F
    // during upload and closes CAN cleanly before returning).
    let mut staged = match stage_routine_auto(br, layout, desc, routine, kline_stage, verbose, sink)? {
        Some(s) => s,
        None => return Ok(()),
    };

    // Write the general arg array (arg0..argN) into the mailbox header (MBOX+4*i). Zero all four slots
    // first so omitted args read 0 rather than stale RAM (or CAN loader's temporary args).
    let write_user_args = |br: &mut Bridge| -> Vec<u32> {
        for i in 0..4u32 {
            let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + i * 4, 0));
        }
        let seen: Vec<u32> = args.iter().enumerate().map(|(i, &a)| write_word_verified(br, mbox + (i as u32) * 4, a)).collect();
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, 0)); // clear STATUS/COUNT word
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x14, 0)); // clear PSR diag word
        seen
    };
    let seen = write_user_args(br);
    sink(Event::Log(format!(
        "  mailbox: r5=MBOX 0x{mbox:08X}, args [{}], data buffer START=0x{start_addr:08X} (derived in-routine), code room {code_room} B.",
        seen.iter().enumerate().map(|(i, s)| format!("arg{i}=0x{s:08X}")).collect::<Vec<_>>().join(", ")
    )));
    if seen.iter().zip(args).any(|(s, a)| s != a) {
        sink(Event::Log("mfg exec-routine: mailbox args would not stick (0xA5 'R' write/verify failed). Aborting.".into()));
        return Ok(());
    }

    // Trigger O-exec (CAN is already closed). If CAN_VERIFY_JUMP_ASM reports 0xCC checksum mismatch,
    // automatically re-upload over CAN once, restore user args, and retry.
    if verbose {
        sink(Event::Log("  O-exec (trigger jsr):".into()));
        let _ = mfg_tx_one(br, &staged.o_exec, sink);
    } else {
        let _ = mfg_tx_one_quiet(br, &staged.o_exec);
    }
    std::thread::sleep(Duration::from_millis(100));

    let read_hdr = |br: &mut Bridge| -> Option<(u8, u8, u32)> {
        match mfg_read_reply(br, mbox + 0x10, 8) {
            Some((0x72, h)) if h.len() >= 8 => Some((h[0], h[1], u32::from_be_bytes([h[4], h[5], h[6], h[7]]))),
            _ => None,
        }
    };
    // Long-running routines (e.g. 100 ms CMFR erase pulses or multi-pulse sequences) may still be
    // running at t=150 ms when the first 0xA4 'U' goes out. Poll up to 4 extra times (~2.5 s total)
    // before declaring a hang; fast routines return on attempt 0 with zero extra latency.
    let read_hdr_polled = |br: &mut Bridge| -> Option<(u8, u8, u32)> {
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            if let Some(v) = read_hdr(br) {
                return Some(v);
            }
        }
        None
    };
    let mut hdr = read_hdr_polled(br);
    if let (Some((0xCC, _, got_sum)), Some((toucan, hdr_addr, load_addr, _, _))) = (hdr, staged.can_loaded) {
        sink(Event::Log(format!(
            "  CAN payload checksum mismatch at 0x{load_addr:08X} (got 0x{:04X}) - re-uploading over CAN and retrying...",
            got_sum & 0xFFFF
        )));
        if let Some((plen, sum16)) = can_upload_payload(br, layout, desc, toucan, load_addr, routine, sink)? {
            staged.can_loaded = Some((toucan, hdr_addr, load_addr, plen, sum16));
            if staged.stage_desc(br, verbose, sink) {
                let _ = write_user_args(br);
                let _ = mfg_tx_one_quiet(br, &staged.o_exec);
                std::thread::sleep(Duration::from_millis(100));
                hdr = read_hdr_polled(br);
            }
        }
    }

    // Read the mailbox out: header (STATUS +0x10, COUNT +0x11, PSR +0x14) then COUNT bytes of payload @ START.
    let (status, count, psr) = match hdr {
        Some(v) => v,
        None => {
            sink(Event::Log(
                "  no mailbox reply - the routine trapped/hung (KL30 power-cycle to recover).".into()
            ));
            return Ok(());
        }
    };
    let elevated = psr & 0x8000_0000 != 0;
    sink(Event::Log(format!(
        "  mailbox: STATUS 0x{status:02X}{}, COUNT {count}, PSR 0x{psr:08X} (S={}, {}).",
        if MboxStatus::from_byte(status) == MboxStatus::Ran { " (ran)" } else { " (routine did NOT set STATUS=RAN)" },
        if elevated { 1 } else { 0 },
        if elevated { "supervisor" } else { "not elevated" }
    )));
    if count > 0 {
        // Bounds-check the routine's reported COUNT against the data buffer: START + COUNT must be <= END.
        let cap = if start_addr.wrapping_add(count as u32) > end_addr {
            let fit = end_addr.saturating_sub(start_addr).min(255) as u8;
            sink(Event::Log(format!(
                "  WARNING: COUNT {count} overruns the data buffer; clamping to {fit} (START+COUNT must be <= END)."
            )));
            fit
        } else {
            count
        };
        let (data, ok) = drain_data(br, start_addr, cap);
        sink(Event::Log(format!(
            "  data @0x{start_addr:08X} x{}{}: {}",
            data.len(),
            if ok { "" } else { " (short - read failed mid-chunk)" },
            hexs(&data)
        )));
    } else {
        sink(Event::Log("  (COUNT = 0 - no data-buffer payload; any results are in the header above).".into()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn mfg_exec_routine(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    routine: &[u8],
    no_mailbox_setup: bool,
    args: &[u32],
    kline_stage: bool,
    verbose: bool,
    sink: Sink,
) -> Result<()> {
    if routine.is_empty() {
        sink(Event::Log("mfg exec-routine: empty routine; nothing to run.".into()));
        return Ok(());
    }
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
        br.relay_set(false).ok();
        sink(Event::Log("mfg exec-routine: could not enter the session.".into()));
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(200));
    let res = mfg_exec_routine_on_live_session(br, routine, no_mailbox_setup, args, kline_stage, verbose, sink);
    mfg_session_teardown(br, sink);
    res
}

// ---- Mailbox setup: discover the per-image descriptor, then hand the routine its mailbox in r5 ----
// A FIXED discovery stub (host-built, NOT the user's routine) stores r2 (= desc+2) to DISC_SCRATCH; the host
// reads it, computes MBOX = (desc+0x80+3)&~3, and PREPENDS `r5 = MBOX` (mcore_build_u32) to the user routine
// so it runs with r5 pointing at its mailbox - no per-image address baked into the routine, single source of
// truth. The only fixed address is DISC_SCRATCH, anchored to the INVARIANT buf_end (0x401700) and verified
// common + unreferenced across all four E46 images (811.3/817.3/818.3/820.3). Mailbox layout (MBOX-relative):
//   +0x00 arg0 (in)  +0x08 arg2 (in)   +0x10 STATUS (out byte)   +0x14 PSR (out word, elevation diag)
//   +0x04 arg1 (in)  +0x0C arg3 (in)   +0x11 COUNT  (out byte)   DATA buffer derived in-routine: START=MBOX+0x18
const DISC_SCRATCH: u32 = 0x0040_1600; // buf_end - 0x100; discovery stub reports desc+2 @+4, 0x55 sentinel @+0
const MBOX_BUF_END: u32 = 0x0040_1700; // invariant level-3 exec buffer ceiling (END)
const MBOX_DATA: u32 = 0x400; // data buffer pinned at 1 KB just below buf_end
const MBOX_HDR: u32 = 0x18; // mailbox header: args 0x00-0x0F, STATUS/COUNT 0x10/0x11, PSR word 0x14
const MBOX_CAP: u8 = 255; // bytes per pass (single-byte COUNT); drained in multiple 0xA4 reads
const MBOX_PASS_OK: u8 = 0x55; // PASS byte (MBOX+0x13) value the routine writes iff its window completed
                               // normally; any other value (incl. 0) = the routine aborted mid-window (fault)
/// STATUS byte at MBOX+0x10 - the closed enum documented in work/asm/CONTRACT.md. `Ran` (0x55) is the only
/// success; `from_byte` is fail-safe, mapping EVERY other wire value (including the pre-exec 0) to `NotRun`
/// so a garbage STATUS is never read as success. (Distinct from the coincidentally-0x55 "stub ran" sentinel
/// the mmio-probe / discovery stubs write to their own scratch.)
#[derive(Clone, Copy, PartialEq, Eq)]
enum MboxStatus {
    NotRun,
    Ran,
}
impl MboxStatus {
    fn from_byte(b: u8) -> Self {
        match b {
            0x55 => MboxStatus::Ran,
            _ => MboxStatus::NotRun,
        }
    }
}

/// DONE byte at MBOX+0x12 - the loop stop signal, closed enum in CONTRACT.md. `from_byte` keeps the raw
/// byte of an out-of-enum value in `Invalid`, so the host aborts with a diagnostic rather than guessing
/// continue-or-stop on a bad byte.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MboxDone {
    Continue,
    Finished,
    Invalid(u8),
}
impl MboxDone {
    fn from_byte(b: u8) -> Self {
        match b {
            0x00 => MboxDone::Continue,
            0x01 => MboxDone::Finished,
            other => MboxDone::Invalid(other),
        }
    }
}
// The mailbox + data buffer are pinned against the INVARIANT buf_end (not the per-image desc), which frees
// the whole region below MBOX for the routine. The staged blob runs from desc+6 and must stay below MBOX,
// or the host's arg-writes clobber its tail - enforced by the size guard in each exec path.
const MBOX_START: u32 = MBOX_BUF_END - MBOX_DATA; // 0x401300  DATA buffer base (START)
const MBOX_ADDR: u32 = MBOX_START - MBOX_HDR; // 0x4012E8  mailbox header base (passed to the routine in r5)

/// Runtime SRAM layout for 6 KB (`0x00400000..0x004017FF`: 811.3/817.3/818.3/820.3/870.3)
/// vs 4 KB (`0x00400000..0x00400FFF`: 862.3 and other early 256 KB / 4 KB MK60 variants).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SramLayout {
    pub(crate) sram_end: u32,
    pub(crate) buf_end: u32,
    pub(crate) disc_scratch: u32,
    pub(crate) exec_mark: u32,
    pub(crate) reg_scratch: u32,
    pub(crate) mbox_start: u32,
    pub(crate) mbox_addr: u32,
    /// Guaranteed-free upper SRAM slot for small internal helpers (`TOUCAN_DETECT_ASM`,
    /// `PARITY_CLEAR_ASM`, `PARITY_READ_ASM`, `FF_SCAN_ASM`, `CAN_DUMP_ASM`, max 234 B), clear of
    /// `MBOX+0x00..0x23`, VBR table, and `CAN_STREAM_ASM`.
    helper_stage_addr: u32,
    /// Guaranteed-free upper SRAM slot for `CAN_LOADER_ASM` (294 B; only uses `MBOX+0x00..0x11`),
    /// disjoint from both `can_stream_load_addr` and `can_user_load_addr`.
    can_loader_addr: u32,
    can_vbr_addr: u32,
    can_stream_load_addr: u32,
    can_stream_load_max: usize,
    can_user_load_addr: u32,
    can_user_load_max: usize,
    can_verify_hdr_addr: u32,
    is_6k: bool,
    /// True if probing `0x00401000` returned non-zero (uninitialized power-on SRAM on e.g. 870.3,
    /// where startup clears only 0x400000..0x400FFF). Reading unwritten SRAM can latch the Safety
    /// ASIC and shut off CAN, so callers run `PARITY_CLEAR_ASM` once before opening CAN.
    may_need_parity_clear: bool,
}

impl SramLayout {
    const fn sram_6k(may_need_parity_clear: bool) -> Self {
        Self {
            sram_end: 0x0040_1800,
            buf_end: MBOX_BUF_END,               // 0x0040_1700
            disc_scratch: DISC_SCRATCH,          // 0x0040_1600
            exec_mark: EXEC_MARK,                // 0x0040_1400
            reg_scratch: REG_SCRATCH,            // 0x0040_1400
            mbox_start: MBOX_START,              // 0x0040_1300 (DATA buffer)
            mbox_addr: MBOX_ADDR,                // 0x0040_12E8
            helper_stage_addr: 0x0040_1310,      // 0x401310..0x4013FF (240 B, clear of MBOX+0x23 & VBR)
            can_loader_addr: 0x0040_1300,        // 0x401300..0x401427 (296 B, clear of 0x401428 & 0x401500)
            can_vbr_addr: 0x0040_1400,           // 1 KB aligned VBR table (0x401400..0x4014FF)
            can_stream_load_addr: CAN_STREAM_LOAD_ADDR, // 0x0040_1500
            can_stream_load_max: CAN_STREAM_LOAD_MAX,   // 424 B (0x401500..0x4016A7, clear of verify_jump 0x4016A8)
            can_user_load_addr: CAN_USER_LOAD_ADDR,     // 0x0040_1428
            can_user_load_max: CAN_USER_LOAD_MAX,       // 712 B (0x401428..0x4016EF)
            can_verify_hdr_addr: CAN_VERIFY_HDR_ADDR,   // 0x0040_16F4..0x0040_16FF
            is_6k: true,
            may_need_parity_clear,
        }
    }

    const fn sram_4k() -> Self {
        // 862.3 (MCPA2181.QC4) proven map: active BSS ends at 0x00400BFF; 0x00400C00..0x00400FFF
        // (1 KB, 1 KB aligned) is free. Layout:
        //   0x00400C00..0x00400CFF  256 B VBR table (or start of CAN-loaded user stub up to 672 B)
        //   0x00400D00..0x00400E9F  416 B CAN-loaded VBR stream stub (CAN_STREAM_ASM = 334 B)
        //   0x00400EA8..0x00400EBF   24 B MBOX header
        //   0x00400EC0..0x00400FF3  308 B DATA buffer / CAN_LOADER_ASM (294 B) / helpers (0x400ED0+)
        //   0x00400FF4..0x00400FFF   12 B CAN_VERIFY_JUMP_ASM header
        Self {
            sram_end: 0x0040_1000,
            buf_end: 0x0040_0FF0,
            disc_scratch: 0x0040_0F80,
            exec_mark: 0x0040_0F00,
            reg_scratch: 0x0040_0F00,
            mbox_start: 0x0040_0EC0,
            mbox_addr: 0x0040_0EC0 - MBOX_HDR, // 0x0040_0EA8
            helper_stage_addr: 0x0040_0ED0,    // 0x400ED0..0x400FF3 (292 B, clear of MBOX+0x23 & HDR)
            can_loader_addr: 0x0040_0EC0,      // 0x400EC0..0x400FF3 (308 B, clear of 0x400C00/0x400D00 & HDR)
            can_vbr_addr: 0x0040_0C00,
            can_stream_load_addr: 0x0040_0D00,
            can_stream_load_max: 416, // 0x00400D00..0x00400E9F (8 B guard before MBOX 0x00400EA8)
            can_user_load_addr: 0x0040_0C00,
            can_user_load_max: 672,   // 0x00400C00..0x00400E9F (fits 642 B cmfr_erase_test.asm!)
            can_verify_hdr_addr: 0x0040_0FF4,
            is_6k: false,
            may_need_parity_clear: false,
        }
    }

    /// Choose a non-overlapping upper-SRAM address for the 74-byte `CAN_VERIFY_JUMP_ASM` trampoline
    /// (with `r5 = MBOX` prologue) given a CAN-loaded payload at `load_addr..load_addr+padded_len`.
    const fn can_verify_jump_addr_for(self, load_addr: u32, padded_len: u32) -> u32 {
        if self.is_6k {
            if load_addr + padded_len <= 0x0040_16A8 {
                0x0040_16A8 // 76 B right before CAN_VERIFY_HDR (0x4016F4), clear of DATA & code
            } else {
                0x0040_13B4 // top 76 B of 256 B DATA buffer (leaves 180 B DATA clear; tail-jumps)
            }
        } else if load_addr == self.can_stream_load_addr {
            self.helper_stage_addr // 0x0040_0ED0 (clear of VBR 0x400C00 & stream 0x400D00)
        } else {
            0x0040_0FA4 // top 76 B of 4 KB DATA buffer (leaves 228 B DATA clear; tail-jumps)
        }
    }

    /// Retarget `CAN_VERIFY_JUMP_ASM` to read its 3-word header at `self.can_verify_hdr_addr`.
    fn retarget_verify_jump_asm(self) -> String {
        if self.is_6k {
            CAN_VERIFY_JUMP_ASM.to_string()
        } else {
            // 0x004016F4 -> 0x00400FF4 (high byte 0x16 -> 0x0F; low byte 0x7A<<1 = 0xF4 unchanged)
            CAN_VERIFY_JUMP_ASM.replace("movi   r1, 0x16", "movi   r1, 0x0F")
        }
    }

    /// Retarget `CAN_STREAM_ASM` for this SRAM layout (MBOX + 1 KB-aligned VBR), TouCAN channel,
    /// and live-tick cutoff (`max_slot`: 4 on-car = 1.75 ms margin before slot 6; 5 on bench).
    fn retarget_stream_asm(self, toucan: ToucanChannel, max_slot: u8) -> String {
        let mut s = toucan.retarget_asm(CAN_STREAM_ASM);
        if max_slot != 5 {
            s = s.replace("cmplti r1, 5", &format!("cmplti r1, {max_slot}"));
        }
        if !self.is_6k {
            // MBOX 0x004012E8 -> 0x00400EA8 (0x12/0x74<<1 -> 0x0E/0x54<<1), VBR 0x00401400 -> 0x00400C00
            s = s
                .replace("movi   r1, 0x12", "movi   r1, 0x0E")
                .replace("movi   r1, 0x74", "movi   r1, 0x54")
                .replace("movi   r1, 0x14", "movi   r1, 0x0C");
        }
        s
    }
}

/// Safely auto-detect 4 KB vs 6 KB SRAM using ONLY a read-only `0xA4 'U'` probe at `0x00401000`.
/// Directly proven on 862.3 (4 KB SRAM): `0xA4 'U'` on unmapped `0x00401000` returns no reply and
/// keeps the MCU alive, whereas `0xA5 'R'` writes to unmapped SRAM hang the MCU.
pub(crate) fn detect_sram_layout(br: &mut Bridge, sink: Option<Sink>) -> SramLayout {
    let layout = match mfg_read_reply_probe(br, 0x0040_1000, 4) {
        Some((0x72, b)) if b.len() >= 4 => {
            let non_zero = b[..4].iter().any(|&x| x != 0);
            SramLayout::sram_6k(non_zero)
        }
        _ => {
            br.kline_reset().ok();
            SramLayout::sram_4k()
        }
    };
    if let Some(s) = sink {
        s(Event::Log(format!(
            "  SRAM auto-size: {} KB (0x00400000..0x{:08X}, MBOX 0x{:08X}, DATA 0x{:08X}..0x{:08X}).",
            if layout.is_6k { 6 } else { 4 },
            layout.sram_end,
            layout.mbox_addr,
            layout.mbox_start,
            layout.buf_end
        )));
    }
    layout
}

/// The fixed discovery stub: build r5 = `disc_scratch`, write a 0x55 sentinel @+0, then
/// `st.w r2,(r5,4)` (r2 = desc+2). Host-generated so `disc_scratch` is the single source of truth.
fn discovery_stub_at(disc_scratch: u32) -> Vec<u8> {
    let mut s = mcore_build_u32(5, 6, disc_scratch); // r5 = disc_scratch (movi/lsli/or; all bytes <= 0x7F)
    s.extend_from_slice(&[0x65, 0x53]); // movi r3, 0x55
    s.extend_from_slice(&[0xB3, 0x05]); // st.b r3, (r5, 0)   -> sentinel @ disc_scratch+0
    s.extend_from_slice(&[0x92, 0x15]); // st.w r2, (r5, 4)   -> desc+2  @ disc_scratch+4
    s.extend_from_slice(&[0x00, 0xCF]); // jmp  r15
    s
}

/// Zero-overflow `desc` discovery: sends `K-init` + 2-byte `L [0xCA, 0xFE]` + `K-finalize`
/// (writes ONLY `desc+0..desc+5` and `*(u16*)(desc-2) = 6`, ZERO bytes past `desc+5`, no code run),
/// then probes known MK60 `desc` addresses via `0xA4 'U'` for `[0x0006, 0xCAFE, <flash_ptr>]`.
fn discover_desc_zero_overflow(br: &mut Bridge, layout: SramLayout) -> Option<u32> {
    let k_init = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(b"00000000");
        p.extend_from_slice(b"10020000");
        mfg_build_frame(&p)
    };
    let l_sig = mfg_build_frame(&[0xA6u8, b'L', 0xCA, 0xFE]);
    let k_final = {
        let mut p = vec![0xA6u8, b'K'];
        p.extend_from_slice(b"01C80002"); // sum(0xCA + 0xFE) = 0x01C8, declared_len = 2
        p.extend_from_slice(b"00000000");
        mfg_build_frame(&p)
    };
    let _ = kline_drain_stale(br, Duration::from_millis(12), Duration::from_millis(45));
    let _ = mfg_tx_one_quiet(br, &k_init);
    let _ = mfg_tx_one_quiet(br, &l_sig);
    let r = mfg_tx_one_quiet(br, &k_final);
    if !matches!(mfg_parse_reply(&r, &k_final), Some((0x01, _))) {
        return None;
    }
    let candidates: &[u32] = if layout.is_6k {
        &[0x0040_1172, 0x0040_11AA, 0x0040_0D92] // 817.3/818.3/813.3, 820.3, 870.3
    } else {
        &[0x0040_09D2] // 862.3
    };
    for &cand in candidates {
        if let Some((0x72, b)) = mfg_read_reply(br, cand - 2, 8) {
            if b.len() >= 8 {
                let cur_len = u16::from_be_bytes([b[0], b[1]]);
                let marker = u16::from_be_bytes([b[2], b[3]]);
                let dispatch = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                if cur_len == 6 && marker == 0xCAFE && (0x0000_1000..0x0004_0000).contains(&dispatch) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Discover `desc` on an already-open level-3 session. Tries zero-overflow signature probing first
/// (zero bytes written past `desc+5`, ~150 ms) and falls back to the 24-byte `discovery_stub_at`
/// only for unseen MK60 firmware layouts.
pub(crate) fn mailbox_discover(br: &mut Bridge, layout: SramLayout, sink: Sink) -> Option<u32> {
    let mbox_addr = layout.mbox_addr;
    if let Some(desc) = discover_desc_zero_overflow(br, layout) {
        sink(Event::Log(format!(
            "  mailbox discovery: desc 0x{desc:08X} (zero-overflow probe, MBOX pinned at 0x{mbox_addr:08X})."
        )));
        return Some(desc);
    }
    let scratch = layout.disc_scratch;
    let stub = discovery_stub_at(scratch);
    let (k_init, l_frames, k_final, o_exec) = exec_frames(&stub);
    let _ = mfg_tx_one_quiet(br, &exec_write_word(scratch, 0)); // clear sentinel slot
    let _ = mfg_tx_one_quiet(br, &exec_write_word(scratch + 4, 0)); // clear desc+2 slot
    let _ = mfg_tx_one_quiet(br, &k_init);
    for lf in &l_frames {
        let _ = mfg_tx_one_quiet(br, lf);
    }
    let _ = mfg_tx_one_quiet(br, &k_final);
    let _ = mfg_tx_one_quiet(br, &o_exec);
    std::thread::sleep(Duration::from_millis(50));
    let b = match mfg_read_reply(br, scratch, 8) {
        Some((0x72, b)) if b.len() >= 8 => b,
        other => {
            sink(Event::Log(format!("  mailbox discovery: no reply ({other:02X?}) - the discovery stub hung or did not run.")));
            return None;
        }
    };
    if b[0] != 0x55 {
        sink(Event::Log(format!(
            "  mailbox discovery: sentinel absent (0x{:02X} @+0) - the discovery stub did not run (staging failed?).",
            b[0]
        )));
        return None;
    }
    let desc2 = u32::from_be_bytes([b[4], b[5], b[6], b[7]]); // r2 on exec entry = desc+2
    let desc = desc2.wrapping_sub(2);
    // desc must sit below the pinned mailbox, so the staged code has room between desc+6 and MBOX.
    if !(0x0040_0000..mbox_addr).contains(&desc) {
        sink(Event::Log(format!(
            "  mailbox discovery: implausible desc+2=0x{desc2:08X} -> desc 0x{desc:08X} (MBOX 0x{mbox_addr:08X}); aborting."
        )));
        return None;
    }
    sink(Event::Log(format!(
        "  mailbox discovery: desc+2=0x{desc2:08X} -> desc 0x{desc:08X} (MBOX pinned at 0x{mbox_addr:08X})."
    )));
    Some(desc)
}

/// Read `count` bytes from `addr` via 0xA4 'U' (chunked, <=48/read, one dongle-flush retry per chunk). Returns
/// the bytes captured and whether the whole `count` came back. A short 'r' is normal, not a gap - we keep
/// reading the remainder until `count` is in or a read fails.
fn drain_data(br: &mut Bridge, addr: u32, count: u8) -> (Vec<u8>, bool) {
    let mut out: Vec<u8> = Vec::with_capacity(count as usize);
    let mut got: u8 = 0;
    while got < count {
        let want = (count - got).min(48);
        let r = mfg_read_reply(br, addr + got as u32, want).or_else(|| {
            br.kline_reset().ok();
            std::thread::sleep(Duration::from_millis(10));
            mfg_read_reply(br, addr + got as u32, want)
        });
        match r {
            Some((0x72, b)) if !b.is_empty() => {
                let take = (b.len() as u8).min(want);
                out.extend_from_slice(&b[..take as usize]);
                got += take;
            }
            _ => return (out, false),
        }
    }
    (out, true)
}

/// Parse the mailbox args box: a comma-separated list of `0x`-prefixed hex words (arg0..arg3) into `u32`s.
/// STRICT - every token must be `0x`/`0X` hex (a bare `FF` is rejected so a typo can't dump the wrong range),
/// and at most 4 (the header holds arg0..arg3). Empty is allowed (no args). Shared by the GUI and CLI;
/// callers that require a minimum (loop needs LO+HI) check the length themselves.
pub fn parse_arg_words(s: &str) -> Result<Vec<u32>, String> {
    let toks: Vec<&str> = s.split(',').map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    if toks.len() > 4 {
        return Err(format!("too many args ({}) - the mailbox header holds 4 words (arg0..arg3)", toks.len()));
    }
    let mut out = Vec::with_capacity(toks.len());
    for t in toks {
        let hex = t
            .strip_prefix("0x")
            .or_else(|| t.strip_prefix("0X"))
            .ok_or_else(|| format!("arg `{t}` must be 0x-prefixed hex"))?;
        if hex.is_empty() || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("arg `{t}` is not valid hex"));
        }
        out.push(u32::from_str_radix(hex, 16).map_err(|_| format!("arg `{t}` does not fit in 32 bits"))?);
    }
    Ok(out)
}

/// Metadata the loop hands the per-pass consumer alongside that pass's data buffer.
pub struct PassMeta {
    pub pass: u64,   // 1-based pass index
    pub cursor: u32, // the routine's advanced cursor (arg0) after this pass
    pub count: u8,   // bytes in this pass's data buffer (after the buffer bounds-clamp)
    pub done: bool,  // this was the final pass (routine set DONE)
}

/// Generic LOOPER (not a dumper): re-exec a SELF-ADVANCING routine until it sets its DONE flag (MBOX+0x12),
/// handing EACH pass's data buffer to `on_pass`. The routine OWNS its cursor - it reads arg0 as the current
/// cursor, does one window of work (bounded by the 255-byte COUNT / 1 KB buffer), writes the ADVANCED
/// cursor back to arg0, and sets DONE once it has passed the end. This loop owns only the mechanism (enter,
/// stage, exec, read STATUS/COUNT/DONE, bounds-check, drain, stall-guard, progress, teardown); it does NOT
/// accumulate, save, or interpret the data - `on_pass(data, meta)` is where the caller's policy lives
/// (collect+save a dump, format a sweep as addr=value, react live, or ignore for a side-effect routine).
/// COUNT = 0 is a legitimately empty window, NOT a stop - only DONE ends the loop. `args` are written ONCE
/// (arg0 = initial cursor, arg1 = end, arg2/arg3 = extras); arg0 <= arg1 is used only for the progress
/// read-out. Cancellable. CAUTION: every address the routine touches must be CPU-readable - a faulting
/// access traps the routine mid-run (KL30 to recover).
/// Run the `0xA6` exec loop on an ALREADY-OPEN OEM manufacturing session (no ignition cycle, no
/// teardown — leaves K-line open and session live for subsequent runs).
#[allow(clippy::too_many_arguments)]
pub fn mfg_loop_exec_on_live_session(
    br: &mut Bridge,
    routine: &[u8],
    args: &[u32],
    skip_faults: bool,
    kline_stage: bool,
    on_pass: &mut dyn FnMut(&[u8], PassMeta, &mut dyn FnMut(Event)),
    sink: Sink,
) -> Result<()> {
    ensure!(!routine.is_empty(), "loop-exec-routine: empty routine.");
    ensure!(
        (2..=4).contains(&args.len()),
        "loop-exec-routine: need arg0 = initial cursor and arg1 = end (the routine owns + advances the cursor); arg2/arg3 are optional extras (e.g. a step). The mailbox holds 4 arg words."
    );
    let (lo, hi) = (args[0], args[1]);
    ensure!(lo <= hi, "loop-exec-routine: arg0 (0x{lo:08X}) must be <= arg1 (0x{hi:08X}).");
    let ends_ret = routine.len() >= 2 && routine[routine.len() - 2] == 0x00 && routine[routine.len() - 1] == 0xCF;
    if !ends_ret {
        sink(Event::Log("  WARNING: routine does not end in 00 CF (jmp r15); it may not return and can wedge the session.".into()));
    }
    let span = (hi as u64) - (lo as u64) + 1;
    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let rr = mfg_tx_one(br, &raise3, sink);
    match mfg_parse_reply(&rr, &raise3) {
        Some((0x66, p)) => sink(Event::Log(format!("  level raise: level {}", p.iter().map(|&b| b as char).collect::<String>()))),
        _ => sink(Event::Log("  level raise: level-3 may have been refused; continuing.".into())),
    }

    // Auto-detect 4 KB vs 6 KB SRAM, discover desc, then hand MBOX to the routine in r5.
    let layout = detect_sram_layout(br, Some(sink));
    let desc = match mailbox_discover(br, layout, sink) {
        Some(d) => d,
        None => {
            sink(Event::Log("mfg loop-exec-routine: mailbox discovery failed; aborting.".into()));
            return Ok(());
        }
    };
    let mbox = layout.mbox_addr; // mailbox header, pinned against detected SRAM ceiling
    let start_arg = layout.mbox_start; // DATA buffer base (= mbox + MBOX_HDR; derived in-routine)
    let end_arg = layout.buf_end;
    sink(Event::Log(format!(
        "  DATA buffer 0x{start_arg:08X}..0x{end_arg:08X} ({} bytes, auto).",
        end_arg - start_arg
    )));

    // Stage the routine once BEFORE writing user args (CAN loader by default on Gauge.S,
    // upper-SRAM K-line staging on cable / --kline-stage; CAN is closed before returning).
    let mut staged = match stage_routine_auto(br, layout, desc, routine, kline_stage, false, sink)? {
        Some(s) => s,
        None => return Ok(()),
    };

    // Per-pass exec: write the 0x10 header word = clear STATUS/COUNT/DONE and set the PASS byte (0x13) to
    // the SKIP request (1 = the routine must step past the dead address in arg0 before resuming; 0 =
    // normal). One big-endian word write does both (0x00000001 -> byte 0x13 = 1). Trigger, then read the 4
    // header bytes (STATUS @+0x10, COUNT @+0x11, DONE @+0x12, PASS @+0x13 = 0x55 iff the window completed).
    let exec_read = |br: &mut Bridge, o_exec: &[u8], skip: bool| -> Option<(u8, u8, u8, u8)> {
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, u32::from(skip)));
        let _ = mfg_tx_one_quiet(br, o_exec);
        std::thread::sleep(Duration::from_millis(30));
        let hdr = mfg_read_reply(br, mbox + 0x10, 4).or_else(|| {
            br.kline_reset().ok();
            std::thread::sleep(Duration::from_millis(10));
            mfg_read_reply(br, mbox + 0x10, 4)
        });
        match hdr {
            Some((0x72, b)) if b.len() >= 4 => Some((b[0], b[1], b[2], b[3])),
            _ => None,
        }
    };

    let mut total_bytes: u64 = 0;
    let mut pass: u64 = 0;
    let mut last_cursor: u32 = lo;
    let mut skip_next = false; // set after a fault (when skip_faults): the next exec tells the routine to step past
    let mut prev_fault: Option<u32> = None; // last faulted cursor - detects a skip that fails to advance
    let mut reason = "routine flagged DONE";
    let start = Instant::now();

    // Write the arg array ONCE (arg0..argN at MBOX+4*i). The routine owns arg0 (the cursor) from here on,
    // advancing it in place each exec; the host never rewrites it. The routine derives its data buffer
    // (START=MBOX+0x18), so arg2/arg3 are free extras. Zero all four slots first so an omitted arg reads 0.
    for i in 0..4u32 {
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + i * 4, 0));
    }
    let seen: Vec<u32> = args.iter().enumerate().map(|(i, &a)| write_word_verified(br, mbox + (i as u32) * 4, a)).collect();
    sink(Event::Log(format!(
        "  mailbox set: r5=MBOX 0x{mbox:08X} args [{}].",
        seen.iter().enumerate().map(|(i, s)| format!("arg{i}=0x{s:08X}")).collect::<Vec<_>>().join(", ")
    )));
    if seen.iter().zip(args).any(|(s, a)| s != a) {
        sink(Event::Log("mfg loop-exec-routine: mailbox args would not stick (0xA5 'R' write/verify failed). Aborting.".into()));
        return Ok(());
    }

    loop {
        if cancel_requested() {
            reason = "cancelled";
            break;
        }
        // The routine owns the cursor (arg0). exec with the pending SKIP request (set after a fault); it is
        // delivered to the routine via the PASS byte this exec, so clear it afterwards.
        let mut res = exec_read(br, &staged.o_exec, skip_next);
        if let (Some((0xCC, _, _, _)), Some((toucan, hdr_addr, load_addr, _, _))) = (res, staged.can_loaded) {
            // Checksum mismatch on CAN-loaded payload: save live MBOX args, re-upload over CAN,
            // re-stage trampoline + verify header, restore MBOX args, and retry this pass.
            let saved_args: [u32; 4] = [
                mfg_read_reply(br, mbox, 4).and_then(|(t, b)| (t == 0x72 && b.len() >= 4).then(|| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))).unwrap_or(last_cursor),
                args.get(1).copied().unwrap_or(0),
                args.get(2).copied().unwrap_or(0),
                args.get(3).copied().unwrap_or(0),
            ];
            sink(Event::Log(format!(
                "  CAN payload checksum mismatch at 0x{load_addr:08X} - re-uploading over CAN..."
            )));
            if let Some((plen, sum16)) = can_upload_payload(br, layout, desc, toucan, load_addr, routine, sink)? {
                staged.can_loaded = Some((toucan, hdr_addr, load_addr, plen, sum16));
                let _ = staged.stage_desc(br, false, sink);
                for (i, &val) in saved_args.iter().enumerate() {
                    let _ = write_word_verified(br, mbox + (i as u32) * 4, val);
                }
                res = exec_read(br, &staged.o_exec, skip_next);
            }
        } else if !matches!(res, Some((s, _, _, _)) if MboxStatus::from_byte(s) == MboxStatus::Ran) {
            let _ = staged.stage_desc(br, false, sink);
            res = exec_read(br, &staged.o_exec, skip_next);
        }
        skip_next = false;
        let (status, count, done, passb) = match res {
            Some(v) => v,
            None => {
                // No reply = the module HUNG (a wedge-class address, not just a trap-and-survive fault). The
                // recovery KL15 cycle clears RAM, so we cannot resume in-loop - stop and report where.
                sink(Event::Log(format!(
                    "  no reply - the routine HUNG on a wedge-class address in the window from 0x{last_cursor:08X}. KL15/KL30 to recover; rerun with arg0 past it to continue."
                )));
                reason = "hang (no reply)";
                break;
            }
        };
        if MboxStatus::from_byte(status) != MboxStatus::Ran {
            // Read the PSR diagnostic (MBOX+0x14) to distinguish "did not elevate" from other failures.
            let psr = match mfg_read_reply(br, mbox + 0x14, 4) {
                Some((0x72, b)) if b.len() >= 4 => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                _ => 0,
            };
            let elevated = psr & 0x8000_0000 != 0;
            sink(Event::Log(format!(
                "  routine did not run this pass (STATUS 0x{status:02X}, PSR 0x{psr:08X}, S={}) - {}.",
                u8::from(elevated),
                if elevated { "ran but left no STATUS=RAN; check the mailbox contract (r5=MBOX, STATUS=0x55, data at START)" } else { "NOT elevated - the mfcr-ss4 gate did not fire on this image" }
            )));
            reason = "routine did not run";
            break;
        }
        // Bounds-check the reported COUNT against the data buffer: START + COUNT must be <= END.
        let count = if start_arg.wrapping_add(count as u32) > end_arg {
            let fit = end_arg.saturating_sub(start_arg).min(MBOX_CAP as u32) as u8;
            sink(Event::Log(format!(
                "  WARNING: COUNT {count} overruns the data buffer; clamping to {fit} (START+COUNT must be <= END)."
            )));
            fit
        } else {
            count.min(MBOX_CAP)
        };
        // Drain whatever this pass produced: the good prefix on a fault, the full window otherwise.
        let (data, ok) = drain_data(br, start_arg, count);
        pass += 1;
        // The routine's cursor (arg0): a completed window leaves the NEXT address; a FAULT leaves the dead
        // address (the routine persists arg0 before each read).
        let cursor = mfg_read_reply(br, mbox, 4)
            .and_then(|(t, b)| (t == 0x72 && b.len() >= 4).then(|| u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
            .unwrap_or(last_cursor);

        // PASS byte (MBOX+0x13): 0x55 iff the window completed; anything else = the routine aborted = FAULT.
        if passb != MBOX_PASS_OK {
            on_pass(&data, PassMeta { pass, cursor, count, done: false }, &mut *sink);
            total_bytes += data.len() as u64;
            if skip_faults {
                // Skip the dead address and keep going. Guard: each skipped fault must advance past the last,
                // or the routine is not honoring SKIP (or STEP == 0) - stop rather than spin.
                if let Some(pf) = prev_fault {
                    if cursor <= pf {
                        sink(Event::Log(format!("  fault at 0x{cursor:08X} did not advance past the last skip (0x{pf:08X}) - routine not honoring SKIP; stopping.")));
                        reason = "skip not advancing";
                        break;
                    }
                }
                sink(Event::Log(format!("  fault at 0x{cursor:08X} - skipping (session alive){}.", if data.is_empty() { String::new() } else { format!(", {} B before it", data.len()) })));
                prev_fault = Some(cursor);
                last_cursor = cursor;
                skip_next = true;
                continue;
            }
            // Data mode keeps the dump contiguous: stop on the fault, log the short read + where.
            sink(Event::Log(format!(
                "  fault at 0x{cursor:08X} - short read: {} B this window; stopping (contiguous dump). Dump covers 0x{lo:08X}..0x{:08X}.",
                data.len(), (lo as u64 + total_bytes).saturating_sub(1)
            )));
            last_cursor = cursor;
            reason = "fault (stopped)";
            break;
        }
        prev_fault = None; // a completed window resets the fault-advance tracking

        // Completed window. DONE (MBOX+0x12) marks the end of the whole range: 0x00 continue, 0x01 done.
        let finished = match MboxDone::from_byte(done) {
            MboxDone::Continue => false,
            MboxDone::Finished => true,
            MboxDone::Invalid(other) => {
                sink(Event::Log(format!(
                    "  invalid DONE 0x{other:02X} (must be 0x00 continue or 0x01 done) - mailbox protocol error; stopping."
                )));
                reason = "invalid DONE";
                break;
            }
        };
        on_pass(&data, PassMeta { pass, cursor, count, done: finished }, &mut *sink);
        total_bytes += data.len() as u64;
        last_cursor = cursor;
        let advanced = (cursor as u64).saturating_sub(lo as u64).min(span);
        sink(Event::Progress { done: advanced as u32, total: span as u32 });
        if pass % 16 == 0 {
            let secs = start.elapsed().as_secs_f64();
            let rate = total_bytes as f64 / secs.max(0.001);
            let frac = advanced as f64 / span as f64;
            let eta = if frac > 0.001 { (secs * (1.0 - frac) / frac) as u64 } else { 0 };
            sink(Event::Log(format!(
                "  cursor 0x{cursor:08X}/0x{hi:08X} - {total_bytes} B | {:.0} B/s | ETA {}m{:02}s.",
                rate, eta / 60, eta % 60,
            )));
        }
        if !ok {
            sink(Event::Log(format!(
                "  DATA read-back failed at 0x{start_arg:08X} (session may have dropped; KL30 power-cycle if wedged)."
            )));
            reason = "data read failed";
            break;
        }
        if finished {
            break; // routine flagged DONE - final window already handed to on_pass above
        }
    }
    sink(Event::Log(format!(
        "mfg loop-exec-routine: {total_bytes} bytes over {pass} pass(es), cursor 0x{lo:08X}..0x{last_cursor:08X} ({reason})."
    )));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn mfg_loop_exec(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    routine: &[u8],
    args: &[u32],
    skip_faults: bool,
    kline_stage: bool,
    on_pass: &mut dyn FnMut(&[u8], PassMeta, &mut dyn FnMut(Event)),
    sink: Sink,
) -> Result<()> {
    ensure!(!routine.is_empty(), "loop-exec-routine: empty routine.");
    ensure!(
        (2..=4).contains(&args.len()),
        "loop-exec-routine: need arg0 = initial cursor and arg1 = end (the routine owns + advances the cursor); arg2/arg3 are optional extras (e.g. a step). The mailbox holds 4 arg words."
    );
    let (lo, hi) = (args[0], args[1]);
    ensure!(lo <= hi, "loop-exec-routine: arg0 (0x{lo:08X}) must be <= arg1 (0x{hi:08X}).");
    sink(Event::Log(format!(
        "mfg loop-exec-routine 0x{lo:08X}..0x{hi:08X} via the A6 exec loop: {}-byte self-advancing routine, drain until DONE, auto-derived buffer.",
        routine.len()
    )));
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
        br.relay_set(false).ok();
        sink(Event::Log("mfg loop-exec-routine: could not enter the session.".into()));
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(200));
    sink(Event::Ign(true));
    let res = mfg_loop_exec_on_live_session(br, routine, args, skip_faults, kline_stage, on_pass, sink);
    mfg_session_teardown(br, sink);
    res
}

/// What a loop consumer does with each pass's data buffer. Picked by the GUI Data selector / CLI --data;
/// the fault policy is DERIVED from it (never a separate control): `save` keeps a contiguous dump so it
/// STOPS on a fault; `sweep`/`none` SKIP faults (unmapped gaps are expected / there is no image to keep).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoopData {
    SaveBin,
    Sweep,
    None,
}
impl LoopData {
    /// Skip session-alive faults (sweep/none) vs stop to keep the dump contiguous (save).
    pub fn skip_faults(self) -> bool {
        !matches!(self, LoopData::SaveBin)
    }
}

/// Run `mfg_loop_exec` with the standard consumer for `data` - the single place the save/sweep/none
/// behavior AND its fault policy live, shared by the GUI and the CLI so neither duplicates it. Returns the
/// accumulated bytes for `SaveBin` (the caller saves them); empty for `Sweep`/`None` (which log via `sink`).
/// `Sweep` logs `addr = value` per 16-bit sample, anchoring each pass's samples to the cursor + arg2 stride
/// (so faults/skips stay correctly addressed); `None` logs a per-pass status line.
/// Like [`mfg_loop_run`], but executes directly on an ALREADY-OPEN live OEM manufacturing session
/// (no ignition cycle, no teardown).
pub fn mfg_loop_run_on_live_session(
    br: &mut Bridge,
    routine: &[u8],
    args: &[u32],
    data: LoopData,
    kline_stage: bool,
    sink: Sink,
) -> Result<Vec<u8>> {
    let step = args.get(2).copied().unwrap_or(1).max(1);
    let mut out: Vec<u8> = Vec::new();
    let mut consumer = |d: &[u8], meta: PassMeta, s: &mut dyn FnMut(Event)| match data {
        LoopData::SaveBin => out.extend_from_slice(d),
        LoopData::Sweep => {
            let n = (d.len() / 2) as u32;
            let base = meta.cursor.wrapping_sub(n.wrapping_mul(step));
            for i in 0..n as usize {
                let val = u16::from_be_bytes([d[2 * i], d[2 * i + 1]]);
                let addr = base.wrapping_add((i as u32).wrapping_mul(step));
                s(Event::Log(format!("    0x{addr:08X} = 0x{val:04X}")));
            }
        }
        LoopData::None => {
            s(Event::Log(format!(
                "    pass {} - cursor 0x{:08X}, COUNT {}{}", meta.pass, meta.cursor, meta.count, if meta.done { ", DONE" } else { "" }
            )));
        }
    };
    mfg_loop_exec_on_live_session(br, routine, args, data.skip_faults(), kline_stage, &mut consumer, sink)?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn mfg_loop_run(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    routine: &[u8],
    args: &[u32],
    data: LoopData,
    kline_stage: bool,
    sink: Sink,
) -> Result<Vec<u8>> {
    let step = args.get(2).copied().unwrap_or(1).max(1); // arg2 = stride (sweep); >=1
    let mut out: Vec<u8> = Vec::new();
    let mut consumer = |d: &[u8], meta: PassMeta, s: &mut dyn FnMut(Event)| match data {
        LoopData::SaveBin => out.extend_from_slice(d),
        LoopData::Sweep => {
            // Anchor this pass's samples to the cursor: a completed window leaves cursor = next address, a
            // fault leaves cursor = the dead address; either way the drained samples sit just below it.
            let n = (d.len() / 2) as u32;
            let base = meta.cursor.wrapping_sub(n.wrapping_mul(step));
            for i in 0..n as usize {
                let val = u16::from_be_bytes([d[2 * i], d[2 * i + 1]]);
                let addr = base.wrapping_add((i as u32).wrapping_mul(step));
                s(Event::Log(format!("    0x{addr:08X} = 0x{val:04X}")));
            }
        }
        LoopData::None => {
            s(Event::Log(format!(
                "    pass {} - cursor 0x{:08X}, COUNT {}{}", meta.pass, meta.cursor, meta.count, if meta.done { ", DONE" } else { "" }
            )));
        }
    };
    mfg_loop_exec(
        br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, routine, args,
        data.skip_faults(), kline_stage, &mut consumer, sink,
    )?;
    Ok(out)
}

/// Built-in 146-byte M-CORE TouCAN (0x00FFFC80, MB15 @ 0x00FFFDF0) burst dumper stub.
/// Runs in pure User mode (TCNMCR.SUPV=0) with interrupts unmasked so the MK60's timer/watchdog ISRs
/// stay happy. Streams up to `arg3` (default 128 = 1024 B) 8-byte CAN 2.0A frames per `0xA6 'O'` exec
/// on IDs `0x680..(0x680 + N - 1)` (`0x680..0x69F`), using the low 5 ID bits as a zero-overhead sequence number.
/// Bounded TX timeout (~11 ms) cancels MB15 and writes `STATUS = 0xEE` if no CAN node ACKs.
pub const CAN_DUMP_ASM: &str = r#"
# Pure User mode (TCNMCR.SUPV=0, interrupts stay enabled). Preserve callee-saved r8..r15.
subi   r0, 32
.hword 0x0078
mov    r10, r5
addi   r10, 16
movi   r1, 0x55
st.b   r1, (r10, 0)
movi   r8, 0
st.b   r8, (r10, 1)
st.b   r8, (r10, 2)

# arg0=cursor, arg1=end (exclusive), arg2=pace, arg3=max_frames (default 128)
ld.w   r3, (r5, 0)
ld.w   r4, (r5, 4)
ld.w   r6, (r5, 12)
cmpnei r6, 0
bt     have_max
bgeni  r6, 7
have_max:

# r7 = 0x00FFFDF0 (TouCAN MB15), r12 = 0x0088 (inactive), r13 = 0x00C8 (TX once), r11 = 0xD000 (0x680<<5)
bmaski r7, 24
bclri  r7, 9
movi   r1, 15
subu   r7, r1
bgeni  r12, 7
addi   r12, 8
mov    r13, r12
bseti  r13, 6
movi   r11, 0x68
lsli   r11, 9
st.h   r8, (r7, 4)

tx_loop:
cmphs  r3, r4
bt     range_done
cmpnei r6, 0
bf     burst_done

st.h   r12, (r7, 0)
st.h   r11, (r7, 2)
movi   r1, 1
st.b   r1, (r10, 3)
ld.h   r1, (r3, 0)
st.h   r1, (r7, 6)
ld.h   r1, (r3, 2)
st.h   r1, (r7, 8)
ld.h   r1, (r3, 4)
st.h   r1, (r7, 10)
ld.h   r1, (r3, 6)
st.h   r1, (r7, 12)
movi   r1, 2
st.b   r1, (r10, 3)
st.h   r13, (r7, 0)

# Poll MB15.CTRL bit 6 (CODE 0xC -> 0x8 on ACK), bounded (~0.75 ms < 5.5 ms slice)
bgeni  r14, 12
wait_tx:
ld.h   r1, (r7, 0)
btsti  r1, 6
bf     tx_ok
subi   r14, 1
cmpnei r14, 0
bt     wait_tx

# TX timeout (no ACK): cancel MB15, STATUS=0xEE, return cleanly
st.h   r12, (r7, 0)
movi   r1, 0x77
lsli   r1, 1
st.b   r1, (r10, 0)
br     burst_done

tx_ok:
movi   r1, 3
st.b   r1, (r10, 3)
addi   r3, 8
addi   r11, 32
addi   r8, 1
subi   r6, 1

# Optional inter-frame spin pace (arg2 @ MBOX+8)
ld.w   r14, (r5, 8)
cmpnei r14, 0
bf     tx_loop
pace_loop:
subi   r14, 1
cmpnei r14, 0
bt     pace_loop
br     tx_loop

range_done:
movi   r1, 1
st.b   r1, (r10, 2)

burst_done:
# Clear TouCAN IFLAG (0x00FFFCA4 = 0x00FFFDF0 - 0x14C) bit 15 (W0C after read-1)
movi   r1, 0x53
lsli   r1, 2
subu   r7, r1
ld.h   r1, (r7, 0)
bclri  r1, 15
st.h   r1, (r7, 0)

st.w   r3, (r5, 0)
st.b   r8, (r10, 1)
ret:
.hword 0x0068
addi   r0, 32
jmp    r15
"#;

/// Tiny elevated 4-halfword parity-array reader (`0x00100000 + arg0..+6`, using `ld.h`).
/// Used by `mfg_can_dump` when `STATUS = 0xEE` hits to verify whether the failing 8-byte window
/// contains an intentional wrong-parity self-test cell (e.g. `0x000002FC..0x000002FF`).
pub const PARITY_READ_ASM: &str = r#"
subi   r0, 32
.hword 0x0078
movi   r14, 3
elevate:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)
btsti  r1, 0x1f
bt     elevated
subi   r14, 1
cmpnei r14, 0
bt     elevate
br     ret

elevated:
mov    r9, r1
mov    r10, r5
addi   r10, 16
movi   r1, 0x55
st.b   r1, (r10, 0)
ld.w   r3, (r5, 0)
mov    r6, r5
addi   r6, 0x18
ld.h   r1, (r3, 0)
st.h   r1, (r6, 0)
ld.h   r1, (r3, 2)
st.h   r1, (r6, 2)
ld.h   r1, (r3, 4)
st.h   r1, (r6, 4)
ld.h   r1, (r3, 6)
st.h   r1, (r6, 6)
movi   r1, 8
st.b   r1, (r10, 1)
bclri  r9, 0x1f
mtcr   r9, psr
ret:
.hword 0x0068
addi   r0, 32
jmp    r15
"#;

/// Elevated zero-KL15 CAN recovery stub after a confirmed intentional parity-test cell read.
/// Clears the MCU parity latches (`st.w 7 -> 0x00EF8200 / 0x00EF8500`), sends the Safety ASIC
/// QSPI fault-clear (`0x9299`) and CAN-transceiver enable (`0x4EC0`) commands via pure MMIO
/// (`0x00FFFA1A..1F`, `0x00FFFB00..40`, `0x00EFFF21` - zero ROM address dependency), and ensures
/// TouCAN is unhalted (`st.h 0x4000 -> 0x00FFFC80`). Proven on 870.3 to restore CAN traffic in
/// <20 ms with zero ignition cycle (works on --on-car / non-relay K+DCAN interfaces too).
pub const PARITY_CLEAR_ASM: &str = r#"
subi   r0, 32
.hword 0x0078
movi   r14, 3
elevate:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)
btsti  r1, 0x1f
bt     elevated
subi   r14, 1
cmpnei r14, 0
bt     elevate
br     ret

elevated:
# Mask IE/FE briefly (~30 us) so periodic timer ISRs don't collide with QSPI
bclri  r1, 6
bclri  r1, 4
mtcr   r1, psr

# Clear MCU parity latches: st.w 7 -> 0x00EF8200 & 0x00EF8500
bmaski r3, 16
lsli   r3, 8
bclri  r3, 20
movi   r1, 0x7D
lsli   r1, 8
subu   r3, r1
movi   r1, 3
lsli   r1, 8
mov    r4, r3
addu   r4, r1
movi   r1, 7
st.w   r1, (r3, 0)
st.w   r1, (r4, 0)

# Stage the two Safety ASIC QSPI commands in MBOX+0x00 / MBOX+0x04:
#   [0] 0x9299 = ASIC fault/watchdog clear
#   [1] 0x4EC0 = ASIC CAN transceiver normal-mode enable
movi   r13, 0x12
bseti  r13, 7
lsli   r13, 8
movi   r1, 0x19
bseti  r1, 7
or     r13, r1
st.w   r13, (r5, 0)
movi   r13, 0x4E
lsli   r13, 8
movi   r1, 0x40
bseti  r1, 7
or     r13, r1
st.w   r13, (r5, 4)

# QSPI register bases: r10 = 0x00FFFA00, r11 = 0x00FFFB00, r12 = 0x00EFFF21 (CS)
bmaski r10, 16
lsli   r10, 8
movi   r1, 5
lsli   r1, 8
subu   r10, r1
mov    r11, r10
movi   r1, 1
lsli   r1, 8
addu   r11, r1
bmaski r12, 16
lsli   r12, 8
bclri  r12, 20
addi   r12, 32
addi   r12, 1

# Send both QSPI commands atomically
movi   r9, 0
qloop:
mov    r7, r9
lsli   r7, 2
addu   r7, r5
ld.w   r13, (r7, 0)
mov    r7, r10
addi   r7, 31
movi   r6, 0
st.b   r6, (r7, 0)
st.h   r6, (r10, 28)
mov    r14, r11
addi   r14, 32
st.h   r13, (r14, 0)
addi   r14, 32
movi   r6, 0x40
st.b   r6, (r14, 0)
ld.b   r6, (r12, 0)
movi   r1, 0x7A
bseti  r1, 7
and    r6, r1
st.b   r6, (r12, 0)
ld.h   r6, (r10, 26)
bseti  r6, 15
st.h   r6, (r10, 26)
bgeni  r14, 14
qwait:
ld.b   r6, (r7, 0)
btsti  r6, 7
bt     qdone
subi   r14, 1
cmpnei r14, 0
bt     qwait
qdone:
ld.h   r6, (r10, 26)
bclri  r6, 15
st.h   r6, (r10, 26)
ld.b   r6, (r12, 0)
movi   r1, 5
or     r6, r1
st.b   r6, (r12, 0)
ld.h   r6, (r11, 0)
addi   r9, 1
cmplti r9, 2
bt     qloop

# Ensure TouCAN is unhalted (TCNMCR = 0x4000)
bmaski r7, 24
bclri  r7, 9
bclri  r7, 8
movi   r1, 0x7F
subu   r7, r1
bgeni  r1, 14
st.h   r1, (r7, 0)

# Restore original PSR (IE/FE) and drop back to User mode
ld.w   r1, (r5, 0x14)
bclri  r1, 31
mtcr   r1, psr
ret:
.hword 0x0068
addi   r0, 32
jmp    r15
"#;

/// Continuous 7ms-tick VBR-assisted TouCAN streamer. Installed ONCE via `0xA6 'O'`: copies the
/// 64-entry vector table to 1 KB-aligned free SRAM (`0x00401400`), wraps `vec[60]` to detect the
/// MK60's universal 3-instruction 7ms idle spin (`A7 01; 22 57; E7 FD`), and streams up to
/// `max_per_tick` 8-byte CAN frames per 7ms tick on IDs `0x680 | ((cursor >> 3) & 0x1F)` (`0x680..0x69F`,
/// outside all E46/R50 PT-CAN, MSS54 `0x7xx` telemetry, and OBD-II `0x7DF..0x7EF` IDs) with
/// zero per-burst K-line triggers (~24-28 KB/s, ~15s for 384 KB). Automatically restores
/// `VBR = 0x00000000` on range completion (`STATUS=0xAA`) or TouCAN TX timeout (`STATUS=0xEE`).
pub const CAN_STREAM_ASM: &str = r#"
st.w   r15, (r5, 32)
bsr    get_stream

vec60_wrapper:
subi   r0, 12
st.w   r1, (r0, 0)
st.w   r3, (r0, 4)
st.w   r5, (r0, 8)
bgeni  r5, 22
movi   r1, 0x12
lsli   r1, 8
or     r5, r1
movi   r1, 0x74
lsli   r1, 1
or     r5, r1
ld.h   r1, (r5, 16)
btsti  r1, 0
bf     v60_exit
ld.w   r1, (r5, 0)
ld.w   r3, (r5, 4)
cmphs  r1, r3
bt     v60_exit
movi   r3, 0x22
lsli   r3, 8
movi   r2, 0x57
or     r3, r2
mfcr   r1, fpc
ld.h   r2, (r1, 2)
cmpne  r2, r3
bf     v60_chk
ld.h   r2, (r1, 0)
cmpne  r2, r3
bf     v60_m2
subi   r1, 2
ld.h   r2, (r1, 0)
cmpne  r2, r3
bt     v60_exit
v60_m2:
subi   r1, 2
v60_chk:
movi   r3, 0x67
bseti  r3, 7
lsli   r3, 8
movi   r2, 0x7D
bseti  r2, 7
or     r3, r2
ld.h   r2, (r1, 4)
cmpne  r2, r3
bt     v60_exit
st.w   r1, (r5, 20)
ld.w   r1, (r5, 28)
mtcr   r1, fpc
v60_exit:
ld.w   r2, (r5, 24)
ld.w   r1, (r0, 0)
ld.w   r3, (r0, 4)
ld.w   r5, (r0, 8)
addi   r0, 12
jmp    r2

get_stream:
st.w   r15, (r5, 20)
bsr    setup_body

stream_entry:
subi   r0, 32
subi   r0, 8
st.w   r1, (r0, 0)
st.w   r3, (r0, 4)
st.w   r4, (r0, 8)
st.w   r5, (r0, 12)
st.w   r6, (r0, 16)
st.w   r11, (r0, 20)
st.w   r12, (r0, 24)
st.w   r13, (r0, 28)
st.w   r14, (r0, 32)
bgeni  r5, 22
movi   r1, 0x12
lsli   r1, 8
or     r5, r1
movi   r1, 0x74
lsli   r1, 1
or     r5, r1
ld.w   r3, (r5, 0)
ld.w   r4, (r5, 4)
ld.w   r6, (r5, 12)
bmaski r7, 24
bclri  r7, 9
movi   r1, 15
subu   r7, r1
bgeni  r12, 7
addi   r12, 8
mov    r13, r12
bseti  r13, 6
movi   r1, 0
st.h   r1, (r7, 4)
mov    r11, r3
lsri   r11, 3
movi   r1, 0x1F
and    r11, r1
movi   r1, 0x68
lsli   r1, 4
or     r11, r1
lsli   r11, 5
s_tx_loop:
cmphs  r3, r4
bt     s_range_done
cmpnei r6, 0
bf     s_tick_done
ld.w   r1, (r0, 0)
ld.b   r1, (r1, 0)
cmplti r1, 5
bf     s_tick_done
st.h   r12, (r7, 0)
st.h   r11, (r7, 2)
ld.h   r1, (r3, 0)
st.h   r1, (r7, 6)
ld.h   r1, (r3, 2)
st.h   r1, (r7, 8)
ld.h   r1, (r3, 4)
st.h   r1, (r7, 10)
ld.h   r1, (r3, 6)
st.h   r1, (r7, 12)
st.h   r13, (r7, 0)
bgeni  r14, 12
s_wait_tx:
ld.h   r1, (r7, 0)
btsti  r1, 6
bf     s_tx_ok
ld.w   r1, (r0, 0)
ld.b   r1, (r1, 0)
cmplti r1, 5
bf     s_tx_yield
subi   r14, 1
cmpnei r14, 0
bt     s_wait_tx
st.h   r12, (r7, 0)
movi   r1, 0x77
lsli   r1, 9
br     s_shutdown
s_tx_yield:
st.h   r12, (r7, 0)
br     s_tick_done
s_tx_ok:
addi   r3, 8
st.w   r3, (r5, 0)
addi   r11, 32
bclri  r11, 10
subi   r6, 1
br     s_tx_loop
s_range_done:
movi   r1, 0x55
lsli   r1, 9
s_shutdown:
st.h   r1, (r5, 16)
mfcr   r1, ss4
movi   r1, 0
mtcr   r1, vbr
mfcr   r1, psr
bclri  r1, 31
mtcr   r1, psr
s_tick_done:
ld.w   r7, (r5, 20)
ld.w   r1, (r0, 0)
ld.w   r3, (r0, 4)
ld.w   r4, (r0, 8)
ld.w   r5, (r0, 12)
ld.w   r6, (r0, 16)
ld.w   r11, (r0, 20)
ld.w   r12, (r0, 24)
ld.w   r13, (r0, 28)
ld.w   r14, (r0, 32)
addi   r0, 32
addi   r0, 8
jmp    r7

setup_body:
st.w   r15, (r5, 28)
bgeni  r4, 22
movi   r1, 0x14
lsli   r1, 8
addu   r4, r1
movi   r3, 0
mov    r6, r4
bgeni  r7, 8
vcopy:
ld.w   r1, (r3, 0)
st.w   r1, (r6, 0)
addi   r3, 4
addi   r6, 4
subi   r7, 4
cmpnei r7, 0
bt     vcopy
mov    r6, r4
movi   r1, 0x78
lsli   r1, 1
addu   r6, r1
ld.w   r1, (r6, 0)
bclri  r1, 0
st.w   r1, (r5, 24)
ld.w   r1, (r5, 20)
bseti  r1, 0
st.w   r1, (r6, 0)
movi   r1, 0x55
lsli   r1, 8
addi   r1, 1
st.h   r1, (r5, 16)
mfcr   r1, ss4
mtcr   r4, vbr
mfcr   r1, psr
bclri  r1, 31
mtcr   r1, psr
ld.w   r15, (r5, 32)
jmp    r15
"#;

/// Pure User-mode TouCAN MB15 chunked code loader (~274 B).
/// Receives sequence-tagged 8-byte CAN frames on IDs `0x680 | ((dst >> 3) & 0x1F)` (`0x680..0x69F`,
/// outside all E46/R50 PT-CAN, MSS54 `0x7xx` telemetry, and OBD-II IDs), stores them to `arg0` (`dst`),
/// accumulates a 16-bit halfword sum in `arg2`, and handshakes each chunk with `0x6C1` `"RY"` (READY) and `"OK"` (`[dst, sum16]`).
pub const CAN_LOADER_ASM: &str = r#"
subi   r0, 32
.hword 0x0078
ld.w   r3, (r5, 0)
ld.w   r4, (r5, 4)
ld.w   r8, (r5, 8)
ld.w   r6, (r5, 12)
bmaski r7, 24
bclri  r7, 9
movi   r1, 15
subu   r7, r1
mov    r11, r7
movi   r1, 0x59
lsli   r1, 2
addi   r1, 2
subu   r11, r1
movi   r12, 0x6C
lsli   r12, 9
addi   r12, 32
movi   r13, 0x40
bgeni  r9, 7
addi   r9, 8
movi   r1, 0x52
lsli   r1, 8
movi   r14, 0x59
or     r1, r14
bsr    tx_6c1
cmpnei r14, 0
bt     rdy_ok
movi   r1, 0x77
lsli   r1, 9
st.h   r1, (r5, 16)
br     ldr_exit
rdy_ok:
mov    r10, r3
lsri   r10, 3
movi   r1, 0x1F
and    r10, r1
movi   r1, 0x68
lsli   r1, 4
or     r10, r1
lsli   r10, 5
movi   r1, 0
st.h   r1, (r7, 0)
st.h   r10, (r7, 2)
st.h   r1, (r7, 4)
st.h   r13, (r7, 0)
ld.h   r1, (r11, 0)
rx_loop:
cmphs  r3, r4
bt     rx_done
cmpnei r6, 0
bf     rx_done
bgeni  r14, 13
wait_rx:
ld.h   r1, (r11, 26)
btsti  r1, 15
bt     got_rx
subi   r14, 1
cmpnei r14, 0
bt     wait_rx
br     rx_done
got_rx:
ld.h   r1, (r7, 0)
btsti  r1, 4
bt     got_rx
ld.h   r1, (r11, 26)
bclri  r1, 15
st.h   r1, (r11, 26)
ld.h   r1, (r7, 2)
lsri   r1, 5
lsli   r1, 5
cmpne  r1, r10
bt     rx_skip
ld.h   r1, (r7, 6)
st.h   r1, (r3, 0)
addu   r8, r1
ld.h   r1, (r7, 8)
st.h   r1, (r3, 2)
addu   r8, r1
ld.h   r1, (r7, 10)
st.h   r1, (r3, 4)
addu   r8, r1
ld.h   r1, (r7, 12)
st.h   r1, (r3, 6)
addu   r8, r1
addi   r3, 8
subi   r6, 1
addi   r10, 32
bclri  r10, 10
ld.h   r1, (r11, 0)
movi   r1, 0
st.h   r1, (r7, 0)
st.h   r10, (r7, 2)
st.h   r13, (r7, 0)
br     rx_loop
rx_skip:
ld.h   r1, (r11, 0)
movi   r1, 0
st.h   r1, (r7, 0)
st.h   r10, (r7, 2)
st.h   r13, (r7, 0)
br     wait_rx
rx_done:
zexth  r8
st.w   r3, (r5, 0)
st.w   r8, (r5, 8)
movi   r1, 0x55
lsli   r1, 8
st.h   r1, (r5, 16)
movi   r1, 0x4F
lsli   r1, 8
movi   r14, 0x4B
or     r1, r14
bsr    tx_6c1
movi   r1, 0
st.h   r1, (r7, 0)
ldr_exit:
.hword 0x0068
addi   r0, 32
jmp    r15
tx_6c1:
st.h   r9, (r7, 0)
st.h   r12, (r7, 2)
st.h   r1, (r7, 12)
movi   r1, 0
st.h   r1, (r7, 4)
mov    r1, r3
lsri   r1, 16
st.h   r1, (r7, 6)
st.h   r3, (r7, 8)
st.h   r8, (r7, 10)
mov    r1, r9
bseti  r1, 6
st.h   r1, (r7, 0)
bgeni  r14, 13
tx_wait:
ld.h   r1, (r7, 0)
btsti  r1, 6
bf     tx_ok
subi   r14, 1
cmpnei r14, 0
bt     tx_wait
st.h   r9, (r7, 0)
jmp    r15
tx_ok:
ld.h   r1, (r11, 26)
bclri  r1, 15
st.h   r1, (r11, 26)
jmp    r15
"#;

/// Checksum-verified tail-jump trampoline (62 B = 4 K-line L frames).
/// Reads verification parameters from `0x004016F4..0x004016FF` (`entry_addr`, `byte_len`,
/// `expected_sum16`) so the entire `MBOX+0x00..0x117` header + user `DATA` buffer AND the
/// `0x00401400..0x004016EF` code/VBR region stay 100% untouched. Touches only caller-saved
/// `r1, r3, r4, r6, r7` (preserving `r0, r2, r5=MBOX, r8..r15`). Computes the 16-bit halfword
/// sum over the entire loaded routine and ONLY tail-jumps to `entry_addr` on an exact match
/// (otherwise sets `STATUS=0xCC`, writes `actual_sum16` to `MBOX+0x14`, and returns cleanly).
pub const CAN_VERIFY_JUMP_ASM: &str = r#"
bgeni  r7, 22
movi   r1, 0x16
lsli   r1, 8
or     r7, r1
movi   r1, 0x7A
lsli   r1, 1
or     r7, r1
ld.w   r3, (r7, 0)
ld.w   r4, (r7, 4)
addu   r4, r3
movi   r6, 0
vloop:
cmphs  r3, r4
bt     vdone
ld.h   r1, (r3, 0)
addu   r6, r1
addi   r3, 2
br     vloop
vdone:
zexth  r6
ld.w   r1, (r7, 8)
zexth  r1
cmpne  r6, r1
bt     vmismatch
ld.w   r1, (r7, 0)
jmp    r1
vmismatch:
movi   r1, 0x66
lsli   r1, 9
st.h   r1, (r5, 16)
st.w   r6, (r5, 20)
jmp    r15
"#;

/// Pure User-mode 40-byte erased-flash (`0xFFFF`) scanner for flashable NOR MK60 units (862.3/817.3).
/// On flashable units, unprogrammed erased `0xFFFF` cells carry erased parity bit `1` (mismatching
/// even parity `0`), which trips the Safety ASIC and disables CAN while leaving CPU reads and K-line
/// fully operational. Scans up to 16 KB (8,192 halfwords, ~1.5 ms < 7 ms tick) per `0xA6 'O'` pass
/// from `arg0` (`cursor`) toward `arg1` (`end`), stopping at the first halfword != `0xFFFF` so every
/// byte of an erased tail is hardware-verified rather than assumed. Preserves `r0, r2, r8..r15`.
pub const FF_SCAN_ASM: &str = r#"
ld.w   r3, (r5, 0)
ld.w   r4, (r5, 4)
bmaski r6, 16
bgeni  r7, 13
ff_loop:
cmphs  r3, r4
bt     ff_done
cmpnei r7, 0
bf     ff_done
ld.h   r1, (r3, 0)
cmpne  r1, r6
bt     ff_done
addi   r3, 2
subi   r7, 1
br     ff_loop
ff_done:
st.w   r3, (r5, 0)
movi   r1, 0x55
lsli   r1, 8
st.h   r1, (r5, 16)
jmp    r15
"#;

const CAN_LOAD_RX_BASE: u16 = 0x680; // sequence-tagged: 0x680 | ((addr >> 3) & 0x1F)
const CAN_LOAD_ACK_ID: u16 = 0x6C1;
/// Top 12 bytes of the 6 KB SRAM window: `[entry_addr, padded_len, expected_sum16]` for `CAN_VERIFY_JUMP_ASM`.
const CAN_VERIFY_HDR_ADDR: u32 = 0x0040_16F4;
/// Load address for `CAN_STREAM_ASM` (`0x00401400..0x004014FF` holds the copied VBR vector table).
const CAN_STREAM_LOAD_ADDR: u32 = 0x0040_1500;
const CAN_STREAM_LOAD_MAX: usize = 424; // 0x00401500..0x004016A7 (clear of CAN_VERIFY_JUMP_ASM at 0x004016A8)
/// Load address for non-VBR user routines (`mfg-exec-routine` / `mfg-loop`), disjoint from CAN_LOADER_ASM (0x401300..0x401427).
const CAN_USER_LOAD_ADDR: u32 = 0x0040_1428;
const CAN_USER_LOAD_MAX: usize = 712; // 0x00401428..0x004016EF (89 CAN frames; 0x004016F4..16FF = verify hdr)

/// Write the 3-word verification header `(entry_addr, padded_len, expected_sum16)` at `hdr_addr`.
fn write_can_verify_hdr(br: &mut Bridge, hdr_addr: u32, entry_addr: u32, padded_len: u32, sum16: u16) -> bool {
    write_word_verified(br, hdr_addr, entry_addr) == entry_addr
        && write_word_verified(br, hdr_addr + 4, padded_len) == padded_len
        && write_word_verified(br, hdr_addr + 8, sum16 as u32) == sum16 as u32
}

/// Prepared upper-SRAM staging state for a routine (either CAN-loaded into free upper SRAM with
/// `CAN_VERIFY_JUMP_ASM` staged in upper SRAM via `desc[0]`, or K-line upper-SRAM staged directly
/// via `desc[0]` — writing ZERO bytes past `desc+5` in both paths).
pub(crate) struct StagedRoutine {
    pub(crate) desc: u32,
    pub(crate) stage_addr: u32,
    pub(crate) stage_bytes: Vec<u8>,
    pub(crate) o_exec: Vec<u8>,
    /// `Some((toucan, hdr_addr, load_addr, padded_len, sum16))` when uploaded via `CAN_LOADER_ASM`.
    pub(crate) can_loaded: Option<(ToucanChannel, u32, u32, u32, u16)>,
}

impl StagedRoutine {
    fn stage_desc(&self, br: &mut Bridge, verbose: bool, sink: Sink) -> bool {
        if !stage_to_upper_sram(br, self.desc, self.stage_addr, &self.stage_bytes, verbose.then_some(sink)) {
            return false;
        }
        if let Some((_, hdr_addr, addr, plen, sum16)) = self.can_loaded {
            return write_can_verify_hdr(br, hdr_addr, addr, plen, sum16);
        }
        true
    }
}

/// Active Motorola TouCAN controller channel on dual-TouCAN MK60 silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToucanChannel {
    /// TouCAN A at `0x00FFFC80` (`MB15 = 0x00FFFDF0`, `IFLAG = 0x00FFFCA4`): 870.3, 820.3, 817.3.
    A,
    /// TouCAN B at `0x007FFC80` (`MB15 = 0x007FFDF0`, `IFLAG = 0x007FFCA4`): 862.3.
    B,
}

impl ToucanChannel {
    /// Retarget a TouCAN stub (`bmaski r7, 24` -> `bmaski r7, 23` for TouCAN B).
    fn retarget_asm(self, src: &str) -> String {
        match self {
            ToucanChannel::A => src.to_string(),
            ToucanChannel::B => src.replace("bmaski r7, 24", "bmaski r7, 23"),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            ToucanChannel::A => "TouCAN A (0x00FFFC80)",
            ToucanChannel::B => "TouCAN B (0x007FFC80)",
        }
    }

    pub(crate) fn base_addr(self) -> u32 {
        match self {
            ToucanChannel::A => 0x00FF_FC80,
            ToucanChannel::B => 0x007F_FC80,
        }
    }
}

/// Elevated 74-byte TouCAN A/B auto-detector. Reads `TCNMCR` at `0x00FFFC80` first; ONLY touches
/// `0x007FFC80` if TouCAN A is halted/unready (`HALT|NOTRDY`), storing `(tcn_a, tcn_b)` at
/// `MBOX+0x18..0x1F` (`[tcn_a, tcn_b, cfg_a, cfg_b]`, where `cfg = (+0x06) | (+0x08)` bit-timing;
/// `tcn_b = 0xFFFF, cfg_b = 0x0000` if TouCAN A was already active).
pub const TOUCAN_DETECT_ASM: &str = r#"
subi   r0, 32
.hword 0x0078
movi   r14, 3
elev:
mfcr   r1, ss4
mfcr   r1, psr
st.w   r1, (r5, 0x14)
btsti  r1, 31
bt     ok
subi   r14, 1
cmpnei r14, 0
bt     elev
br     done
ok:
mov    r9, r1
mov    r10, r5
addi   r10, 16
movi   r1, 0x55
st.b   r1, (r10, 0)
mov    r6, r5
addi   r6, 0x18
# Read TouCAN A TCNMCR (+0x00) and bit-timing (+0x06 | +0x08) @ 0x00FFFC80
bmaski r3, 24
bclri  r3, 9
bclri  r3, 8
movi   r1, 0x7F
subu   r3, r1
ld.h   r4, (r3, 0)
st.h   r4, (r6, 0)
ld.h   r1, (r3, 6)
ld.h   r7, (r3, 8)
or     r1, r7
st.h   r1, (r6, 4)
bmaski r1, 16
st.h   r1, (r6, 2)
movi   r1, 0
st.h   r1, (r6, 6)
# If TouCAN A has NOTRDY(11) or HALT(12) set, also probe TouCAN B @ 0x007FFC80
btsti  r4, 11
bt     check_b
btsti  r4, 12
bf     skip_b
check_b:
bclri  r3, 23
ld.h   r4, (r3, 0)
st.h   r4, (r6, 2)
ld.h   r1, (r3, 6)
ld.h   r7, (r3, 8)
or     r1, r7
st.h   r1, (r6, 6)
skip_b:
movi   r1, 8
st.b   r1, (r10, 1)
bclri  r9, 31
mtcr   r9, psr
done:
.hword 0x0068
addi   r0, 32
jmp    r15
"#;

/// Decide which TouCAN channel owns vehicle PT-CAN on this MK60 and whether it was halted.
/// Dual-CAN E46 MK60s (817.3/818.3/813.3/820.3) run PT-CAN on TouCAN A (`0x00FFFC80`) and the
/// dedicated Yaw/Lat-G Sensor-CAN on TouCAN B (`0x007FFC80`). On a car, if an auto-size parity
/// trip (erased `0x00060000` or unwritten 6 KB SRAM) halts PT-CAN (`TCNMCR_A=0x5900`), Sensor-CAN
/// TouCAN B can stay running (`TCNMCR_B=0x4000`). TouCAN A's bit-timing regs (`(+0x06)|(+0x08)`)
/// remain non-zero whenever TouCAN A is configured, whereas single-channel TouCAN B units (862.3)
/// leave TouCAN A timing at `0x0000`. Always prefer configured TouCAN A over TouCAN B.
fn select_toucan_channel(tcn_a: u16, tcn_b: u16, cfg_a: u16, cfg_b: u16) -> (ToucanChannel, bool) {
    let a_cfg = cfg_a != 0 && cfg_a != 0xFFFF;
    let b_cfg = cfg_b != 0 && cfg_b != 0xFFFF;
    if (tcn_a & 0x1800) == 0 {
        (ToucanChannel::A, false)
    } else if a_cfg {
        (ToucanChannel::A, true)
    } else if (tcn_b & 0x1800) == 0 {
        (ToucanChannel::B, false)
    } else if b_cfg {
        (ToucanChannel::B, true)
    } else {
        (ToucanChannel::A, true)
    }
}

/// Detect which TouCAN controller (`0x00FFFC80` vs `0x007FFC80`) is active on this MK60, and
/// whether it was halted (`was_halted = true`, meaning `run_parity_clear_once` should unhalt it).
/// Staged in guaranteed-free upper SRAM (`layout.helper_stage_addr`) with zero bytes past `desc+5`.
pub(crate) fn detect_toucan_channel(br: &mut Bridge, layout: SramLayout, desc: u32, sink: Sink) -> Result<(ToucanChannel, bool)> {
    let mbox = layout.mbox_addr;
    let stub = crate::masm::assemble(TOUCAN_DETECT_ASM)
        .map_err(|e| anyhow!("internal TOUCAN_DETECT_ASM assembly error: {e}"))?;
    let mut combined = mcore_build_u32(5, 6, mbox);
    combined.extend_from_slice(&stub);
    if !stage_to_upper_sram(br, desc, layout.helper_stage_addr, &combined, None) {
        return Ok((ToucanChannel::A, false));
    }
    let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
    let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, 0));
    let _ = mfg_tx_one_quiet(br, &o_exec);
    std::thread::sleep(Duration::from_millis(20));
    let Some((0x72, b)) = mfg_read_reply(br, mbox + 0x10, 16) else {
        return Ok((ToucanChannel::A, false));
    };
    if b.len() < 16 || b[0] != 0x55 {
        return Ok((ToucanChannel::A, false));
    }
    let tcn_a = u16::from_be_bytes([b[8], b[9]]);
    let tcn_b = u16::from_be_bytes([b[10], b[11]]);
    let cfg_a = u16::from_be_bytes([b[12], b[13]]);
    let cfg_b = u16::from_be_bytes([b[14], b[15]]);
    let (ch, was_halted) = select_toucan_channel(tcn_a, tcn_b, cfg_a, cfg_b);
    match (ch, was_halted) {
        (ToucanChannel::A, false) => sink(Event::Log(format!(
            "  TouCAN auto-detect: {} active (TCNMCR=0x{tcn_a:04X}, timing=0x{cfg_a:04X}).",
            ToucanChannel::A.label()
        ))),
        (ToucanChannel::A, true) if cfg_a != 0 && cfg_a != 0xFFFF => sink(Event::Log(format!(
            "  TouCAN auto-detect: {} configured but halted (TCNMCR_A=0x{tcn_a:04X}, TCNMCR_B=0x{tcn_b:04X}, timing A=0x{cfg_a:04X} B=0x{cfg_b:04X}) - will unhalt.",
            ToucanChannel::A.label()
        ))),
        (ToucanChannel::B, false) => sink(Event::Log(format!(
            "  TouCAN auto-detect: {} active (TCNMCR_A=0x{tcn_a:04X} unconfigured, TCNMCR_B=0x{tcn_b:04X}, timing A=0x{cfg_a:04X} B=0x{cfg_b:04X}).",
            ToucanChannel::B.label()
        ))),
        (ToucanChannel::B, true) => sink(Event::Log(format!(
            "  TouCAN auto-detect: {} configured but halted (TCNMCR_A=0x{tcn_a:04X}, TCNMCR_B=0x{tcn_b:04X}, timing A=0x{cfg_a:04X} B=0x{cfg_b:04X}) - will unhalt.",
            ToucanChannel::B.label()
        ))),
        (ToucanChannel::A, true) => sink(Event::Log(format!(
            "  TouCAN auto-detect: neither channel running/configured (TCNMCR_A=0x{tcn_a:04X}, TCNMCR_B=0x{tcn_b:04X}, timing A=0x{cfg_a:04X} B=0x{cfg_b:04X}); defaulting to TouCAN A."
        ))),
    }
    Ok((ch, was_halted))
}

/// Stage and execute `PARITY_CLEAR_ASM` once in free upper SRAM (`layout.helper_stage_addr`) to
/// clear MCU parity latches and re-enable the Safety ASIC CAN transceiver without cycling KL15.
fn run_parity_clear_once(br: &mut Bridge, layout: SramLayout, desc: u32, toucan: ToucanChannel, sink: Sink) -> Result<()> {
    let mbox = layout.mbox_addr;
    let clear_src = toucan.retarget_asm(PARITY_CLEAR_ASM);
    let clear_routine = crate::masm::assemble(&clear_src)
        .map_err(|e| anyhow!("internal PARITY_CLEAR_ASM assembly error: {e}"))?;
    let mut clear_combined = mcore_build_u32(5, 6, mbox);
    clear_combined.extend_from_slice(&clear_routine);
    let t0 = Instant::now();
    if let Some((ack_blks, tot_blks, patched)) =
        stage_to_upper_sram_stats(br, desc, layout.helper_stage_addr, &clear_combined, None)
    {
        if patched > 0 || ack_blks < tot_blks {
            sink(Event::Log(format!(
                "  parity-clear stage: {} B in {:.0} ms (0xA5 'U' {ack_blks}/{tot_blks} ACK, {patched} word patches).",
                clear_combined.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            )));
        }
        let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
        let _ = mfg_tx_one_quiet(br, &o_exec);
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Stage `routine` for mailbox-mode execution (`r5 = layout.mbox_addr`) in guaranteed-free upper
/// SRAM (ZERO bytes written past `desc+5`), using the 500 kbps CAN code loader by default on
/// Gauge.S (`!kline_stage`) and falling back cleanly to K-line upper-SRAM staging on K+DCAN
/// cables, `--kline-stage`, or unattached CAN.
/// NOTE: must be called BEFORE writing user `MBOX+0x00..0x0F` args, since `can_upload_payload`
/// temporarily uses `MBOX+0x00..0x0F` during the CAN upload and closes CAN before returning.
pub(crate) fn stage_routine_auto(
    br: &mut Bridge,
    layout: SramLayout,
    desc: u32,
    routine: &[u8],
    kline_stage: bool,
    verbose: bool,
    sink: Sink,
) -> Result<Option<StagedRoutine>> {
    let mbox = layout.mbox_addr;
    let verify_jump = crate::masm::assemble(&layout.retarget_verify_jump_asm())
        .map_err(|e| anyhow!("internal CAN_VERIFY_JUMP_ASM assembly error: {e}"))?;
    let o_exec = mfg_build_frame(&[0xA6u8, b'O']);

    let mut can_loaded: Option<(ToucanChannel, u32, u32, u32, u16)> = None;
    if br.kind().is_cable() {
        sink(Event::Log("  K+DCAN cable: using K-line upper-SRAM staging.".into()));
    } else if kline_stage {
        sink(Event::Log("  --kline-stage: using K-line upper-SRAM staging.".into()));
    } else if routine.len() <= layout.can_user_load_max {
        if probe_can_load_window(br, layout) {
            let (toucan, _was_halted) = detect_toucan_channel(br, layout, desc, sink)?;
            // Always run parity-clear + Safety ASIC CAN-transceiver enable before opening CAN:
            // probing unmapped 0x00401000 (on 4 KB units) or unwritten upper SRAM can latch the
            // external Safety ASIC CAN transceiver OFF even while TCNMCR still reads 0x4000.
            let _ = run_parity_clear_once(br, layout, desc, toucan, sink);
            if let Some((plen, sum16)) = can_upload_payload(br, layout, desc, toucan, layout.can_user_load_addr, routine, sink)? {
                can_loaded = Some((toucan, layout.can_verify_hdr_addr, layout.can_user_load_addr, plen, sum16));
            } else {
                sink(Event::Log("  CAN loader unavailable; falling back to K-line upper-SRAM staging.".into()));
            }
        } else {
            sink(Event::Log(format!(
                "  CAN load window 0x{:08X}..0x{:08X} not writable; falling back to K-line upper-SRAM staging.",
                layout.can_user_load_addr, layout.can_verify_hdr_addr
            )));
        }
    }

    if let Some((toucan, hdr_addr, load_addr, plen, sum16)) = can_loaded {
        let mut tramp = mcore_build_u32(5, 6, mbox);
        tramp.extend_from_slice(&verify_jump);
        let stage_addr = layout.can_verify_jump_addr_for(load_addr, plen);
        let staged = StagedRoutine {
            desc,
            stage_addr,
            stage_bytes: tramp,
            o_exec,
            can_loaded: Some((toucan, hdr_addr, load_addr, plen, sum16)),
        };
        if !staged.stage_desc(br, verbose, sink) {
            sink(Event::Log(format!("  failed to stage CAN_VERIFY_JUMP_ASM at 0x{stage_addr:08X} / header at 0x{hdr_addr:08X}.")));
            return Ok(None);
        }
        sink(Event::Log(format!(
            "  staged via CAN loader at 0x{load_addr:08X} ({plen} B, sum16=0x{sum16:04X}, verify-jump @0x{stage_addr:08X}, CAN closed before exec; pass --kline-stage if routine uses 0x{load_addr:08X}+)."
        )));
        return Ok(Some(staged));
    }

    // K-line upper-SRAM staging (zero bytes written past desc+5; fits up to layout.can_user_load_max).
    let mut combined = mcore_build_u32(5, 6, mbox);
    combined.extend_from_slice(routine);
    if combined.len() > layout.can_user_load_max {
        sink(Event::Log(format!(
            "  routine too large for upper-SRAM staging - {} B (incl. r5=MBOX prologue) exceeds {}-byte upper-SRAM window at 0x{:08X}.",
            combined.len(), layout.can_user_load_max, layout.can_user_load_addr
        )));
        return Ok(None);
    }
    let staged = StagedRoutine {
        desc,
        stage_addr: layout.can_user_load_addr,
        stage_bytes: combined,
        o_exec,
        can_loaded: None,
    };
    if !staged.stage_desc(br, verbose, sink) {
        sink(Event::Log(format!(
            "  failed to stage routine in upper SRAM at 0x{:08X}.",
            layout.can_user_load_addr
        )));
        return Ok(None);
    }
    Ok(Some(staged))
}

/// Probe whether the CAN-load SRAM window (`layout.can_user_load_addr..layout.can_verify_hdr_addr+12`)
/// is writable on this module. Writes known 32-bit patterns FIRST before reading back so unwritten
/// power-on SRAM never trips MK60's hardware SRAM parity checker.
fn probe_can_load_window(br: &mut Bridge, layout: SramLayout) -> bool {
    const P1: u32 = 0x5A5A_A5A5;
    const P2: u32 = 0xA5A5_5A5A;
    let ok = write_word_verified(br, layout.can_user_load_addr + 0xFC, P1) == P1
        && write_word_verified(br, layout.can_verify_hdr_addr + 8, P2) == P2;
    br.kline_reset().ok();
    ok
}

/// Upload an arbitrary M-CORE routine into SRAM at `dst_addr` over 500 kbps CAN via `CAN_LOADER_ASM`
/// staged in guaranteed-free upper SRAM (`layout.can_loader_addr`, ZERO bytes past `desc+5`).
/// Leaves CAN closed and serial timeout at 20 ms on return. Returns `Ok(Some((padded_len, sum16)))`
/// when 100% checksum-verified, or `Ok(None)` if CAN loading failed (caller can fall back to K-line).
fn can_upload_payload(
    br: &mut Bridge,
    layout: SramLayout,
    desc: u32,
    toucan: ToucanChannel,
    dst_addr: u32,
    payload: &[u8],
    sink: Sink,
) -> Result<Option<(u32, u16)>> {
    let mbox = layout.mbox_addr;
    let loader_src = toucan.retarget_asm(CAN_LOADER_ASM);
    let loader = crate::masm::assemble(&loader_src)
        .map_err(|e| anyhow!("internal CAN_LOADER_ASM assembly error: {e}"))?;
    let mut loader_combined = mcore_build_u32(5, 6, mbox);
    loader_combined.extend_from_slice(&loader);
    let lo_exec = mfg_build_frame(&[0xA6u8, b'O']);

    let mut padded = payload.to_vec();
    while padded.len() % 8 != 0 {
        padded.push(0x00);
    }
    let padded_len = padded.len() as u32;
    let end_addr = dst_addr + padded_len;
    let mut expected_sum: u16 = 0;
    for chunk in padded.chunks_exact(2) {
        expected_sum = expected_sum.wrapping_add(u16::from_be_bytes([chunk[0], chunk[1]]));
    }

    // Stage CAN_LOADER_ASM into guaranteed-free upper SRAM (zero bytes past desc+5).
    br.can_close().ok();
    br.set_timeout(Duration::from_millis(20));
    let stage_t0 = Instant::now();
    let Some((ack_blks, tot_blks, patched)) =
        stage_to_upper_sram_stats(br, desc, layout.can_loader_addr, &loader_combined, None)
    else {
        return Ok(None);
    };
    if patched > 0 || ack_blks < tot_blks {
        sink(Event::Log(format!(
            "  CAN loader stage: {} B in {:.0} ms (0xA5 'U' {ack_blks}/{tot_blks} ACK, {patched} word patches).",
            loader_combined.len(),
            stage_t0.elapsed().as_secs_f64() * 1000.0
        )));
    }

    // Initialize MBOX args: dst, end, running_sum=0, max_frames=4 (32 B / pass).
    // 4 frames fits inside Gauge.S TWAI's 5-frame TX queue with ZERO inter-frame sleep (macOS
    // thread::sleep coalesces 350 us to ~1-1.5 ms, which pushed 8-frame bursts past MK60's 7 ms tick).
    const CHUNK_FRAMES: u32 = 4;
    let init = [dst_addr, end_addr, 0u32, CHUNK_FRAMES];
    for (i, &v) in init.iter().enumerate() {
        if write_word_verified(br, mbox + (i as u32) * 4, v) != v {
            return Ok(None);
        }
    }

    if br.can_open(false).is_err() {
        return Ok(None);
    }
    br.set_timeout(Duration::from_millis(2));
    std::thread::sleep(Duration::from_millis(15));
    br.drain_ready();

    let t0 = Instant::now();
    let mut cur = dst_addr;
    let mut cur_sum: u16 = 0;
    let mut pass_retries = 0u32;
    let mut total_retries = 0u32;
    let mut total_passes = 0u32;

    while cur < end_addr {
        total_passes += 1;
        br.drain_ready();
        if br.kline_tx(&lo_exec).is_err() {
            break;
        }
        // Wait up to 80 ms for MK60 READY frame (0x6C1: [dst_u32, sum16_u16, 0x5259 ("RY")])
        let rdy_t0 = Instant::now();
        let mut ready = false;
        while rdy_t0.elapsed() < Duration::from_millis(80) {
            if let Ok(Some(f)) = br.poll() {
                if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 11 {
                    let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                    if id == CAN_LOAD_ACK_ID && f.payload[2] == 8 && f.payload[9] == 0x52 && f.payload[10] == 0x59 {
                        ready = true;
                        break;
                    }
                }
            }
        }
        if !ready {
            pass_retries += 1;
            total_retries += 1;
            if pass_retries >= 4 {
                break;
            }
            continue;
        }

        // Transmit up to CHUNK_FRAMES (4) sequence-tagged frames (0x680 | ((addr >> 3) & 0x1F))
        // back-to-back: fits in TWAI's 5-frame TX queue with zero sleep (~1.0 ms on 500 kbps).
        let start_off = (cur - dst_addr) as usize;
        let frames_left = ((end_addr - cur) / 8).min(CHUNK_FRAMES) as usize;
        for i in 0..frames_left {
            let off = start_off + i * 8;
            let frame_addr = cur + (i as u32) * 8;
            let seq_id = CAN_LOAD_RX_BASE | (((frame_addr >> 3) & 0x1F) as u16);
            let _ = br.can_tx(seq_id, &padded[off..off + 8]);
        }

        // Wait up to 50 ms for MK60 ACK frame (0x6C1: [new_dst_u32, sum16_u16, 0x4F4B ("OK")])
        let ack_t0 = Instant::now();
        let mut acked = false;
        while ack_t0.elapsed() < Duration::from_millis(50) {
            if let Ok(Some(f)) = br.poll() {
                if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 11 {
                    let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                    if id == CAN_LOAD_ACK_ID && f.payload[2] == 8 && f.payload[9] == 0x4F && f.payload[10] == 0x4B {
                        let ack_dst = u32::from_be_bytes([f.payload[3], f.payload[4], f.payload[5], f.payload[6]]);
                        let ack_sum = u16::from_be_bytes([f.payload[7], f.payload[8]]);
                        if ack_dst > cur && ack_dst <= end_addr {
                            cur = ack_dst;
                            cur_sum = ack_sum;
                            pass_retries = 0;
                            acked = true;
                            break;
                        }
                    }
                }
            }
        }
        if acked {
            // Let MK60 finish shifting its ~5-byte 0xA6 'O' K-line reply (~11 ms at 4800 baud)
            // so the next half-duplex K-line TX (next lo_exec or post-upload K-init) never collides.
            let kl_t0 = Instant::now();
            let mut kl_last = Instant::now();
            let mut kl_seen = false;
            while kl_t0.elapsed() < Duration::from_millis(35) {
                if let Ok(Some(f)) = br.poll() {
                    if f.cmd == proto::EVT_KLINE_RX && !f.payload.is_empty() {
                        kl_seen = true;
                        kl_last = Instant::now();
                    }
                }
                if kl_seen && kl_last.elapsed() >= Duration::from_millis(6) {
                    break;
                }
            }
        } else {
            pass_retries += 1;
            total_retries += 1;
            if pass_retries >= 4 {
                break;
            }
            // Re-sync MBOX dst/sum from our last known good cur/cur_sum before retrying
            br.can_close().ok();
            br.set_timeout(Duration::from_millis(20));
            let _ = kline_drain_stale(br, Duration::from_millis(15), Duration::from_millis(50));
            let _ = write_word_verified(br, mbox, cur);
            let _ = write_word_verified(br, mbox + 8, cur_sum as u32);
            if br.can_open(false).is_err() {
                break;
            }
            br.set_timeout(Duration::from_millis(2));
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    br.can_close().ok();
    br.set_timeout(Duration::from_millis(20));
    let _ = kline_drain_stale(br, Duration::from_millis(15), Duration::from_millis(50));

    if cur == end_addr && cur_sum == expected_sum {
        sink(Event::Log(format!(
            "  CAN loader: uploaded {padded_len} B to 0x{dst_addr:08X} in {:.0} ms ({total_passes} passes, {total_retries} retries, sum16=0x{expected_sum:04X} verified).",
            t0.elapsed().as_secs_f64() * 1000.0
        )));
        Ok(Some((padded_len, expected_sum)))
    } else {
        sink(Event::Log(format!(
            "  CAN loader: incomplete/checksum mismatch (dst=0x{cur:08X}/0x{end_addr:08X}, sum=0x{cur_sum:04X}/0x{expected_sum:04X})."
        )));
        Ok(None)
    }
}

/// High-speed 500 kbps TouCAN memory dumper via Gauge.S (K-line stages + triggers bursts;
/// CAN MB15 @ 0x00FFFDF0 streams 8-byte frames on IDs 0x680..0x69F with automatic burst retry
/// and generic STATUS=0xEE parity-self-test verification + K-line fallback).
///
/// Auto-sizing (when `len == 0`): enters the mfg session ONCE and probes `0x040000` / `0x060000` /
/// `0x080000` to auto-size the full flash window (256 / 384 / 512 KB) with zero extra ignition cycles.
#[allow(clippy::too_many_arguments)]
pub fn mfg_can_dump(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    addr: u32,
    len: u32,
    pace: u32,
    burst_frames: u32,
    stream: bool,
    cancel: &std::sync::atomic::AtomicBool,
    sink: Sink,
) -> Result<Vec<u8>> {
    ensure!(
        !br.kind().is_cable(),
        "mfg-can-dump requires the Gauge.S interface (not available over a K+DCAN cable); use mfg-dump instead."
    );
    ensure!(addr % 2 == 0, "mfg-can-dump: --addr (0x{addr:08X}) must be halfword-aligned.");

    // Keep CAN closed during timing-sensitive K-line mfg entry + optional auto-size probe + staging.
    br.can_close().ok();
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
        if !auto_ign && !br.kind().is_cable() {
            br.relay_set(false).ok();
        }
        sink(Event::Log("mfg can-dump: could not enter the mfg session.".into()));
        return Ok(Vec::new());
    }
    std::thread::sleep(Duration::from_millis(200));
    sink(Event::Ign(true));
    mfg_can_dump_on_live_session(
        br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign,
        addr, len, pace, burst_frames, stream, cancel, sink,
    )
}

/// Fast 500 kbps CAN flash dump executed on an ALREADY-LIVE OEM manufacturing session (zero extra
/// ignition cycles). Auto-sizes when `len == 0`, sends a non-blocking K-line keepalive every 5 s
/// during continuous VBR streaming so the MK60's ~14-16 s OEM mfg idle watchdog never fires on a
/// busy live car PT-CAN bus, and tears down the session cleanly on completion.
#[allow(clippy::too_many_arguments)]
pub fn mfg_can_dump_on_live_session(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    addr: u32,
    len: u32,
    mut pace: u32,
    burst_frames: u32,
    mut stream: bool,
    cancel: &std::sync::atomic::AtomicBool,
    sink: Sink,
) -> Result<Vec<u8>> {
    ensure!(
        !br.kind().is_cable(),
        "mfg-can-dump requires the Gauge.S interface (not available over a K+DCAN cable); use mfg-dump instead."
    );
    ensure!(addr % 2 == 0, "mfg-can-dump: --addr (0x{addr:08X}) must be halfword-aligned.");
    let mut burst_frames = burst_frames.clamp(1, 24);
    let is_cancelled = || cancel.load(std::sync::atomic::Ordering::Relaxed) || cancel_requested();

    let parity_routine = crate::masm::assemble(PARITY_READ_ASM)
        .map_err(|e| anyhow!("internal PARITY_READ_ASM assembly error: {e}"))?;
    let ff_scan_routine = crate::masm::assemble(FF_SCAN_ASM)
        .map_err(|e| anyhow!("internal FF_SCAN_ASM assembly error: {e}"))?;

    // Resolve dump length on the already-live session (single ignition cycle).
    let len = if len == 0 {
        let fw_top = detect_flash_top(br, "mfg can-dump auto-size", sink);
        ensure!(fw_top > addr, "mfg-can-dump: --addr (0x{addr:08X}) >= detected flash top (0x{fw_top:08X}).");
        fw_top - addr
    } else {
        len
    };

    let aligned_len = (len + 7) & !7;
    let end = addr.checked_add(aligned_len).ok_or_else(|| anyhow!("mfg-can-dump: addr+len overflows u32"))?;
    sink(Event::Progress { done: 0, total: len });

    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let rr = mfg_tx_one(br, &raise3, sink);
    match mfg_parse_reply(&rr, &raise3) {
        Some((0x66, p)) => sink(Event::Log(format!("  level raise: level {}", p.iter().map(|&b| b as char).collect::<String>()))),
        _ => sink(Event::Log("  level raise: level-3 may have been refused; continuing.".into())),
    }

    let layout = detect_sram_layout(br, Some(sink));
    let mbox = layout.mbox_addr;
    let desc = match mailbox_discover(br, layout, sink) {
        Some(d) => d,
        None => {
            mfg_session_teardown(br, sink);
            sink(Event::Log("mfg can-dump: mailbox discovery failed; aborting.".into()));
            return Ok(Vec::new());
        }
    };
    let (toucan, _was_halted) = detect_toucan_channel(br, layout, desc, sink)?;
    let burst_routine = crate::masm::assemble(&toucan.retarget_asm(CAN_DUMP_ASM))
        .map_err(|e| anyhow!("internal CAN_DUMP_ASM assembly error: {e}"))?;
    let max_slot: u8 = 5;
    let stream_routine = crate::masm::assemble(&layout.retarget_stream_asm(toucan, max_slot))
        .map_err(|e| anyhow!("internal CAN_STREAM_ASM assembly error: {e}"))?;
    let clear_routine = crate::masm::assemble(&toucan.retarget_asm(PARITY_CLEAR_ASM))
        .map_err(|e| anyhow!("internal PARITY_CLEAR_ASM assembly error: {e}"))?;

    // Always run zero-KL15 parity clear + Safety ASIC CAN-transceiver enable once before starting
    // CAN: auto-sizing probes (0x0003F000/0x00060000 on flashable units with erased 0xFFFF/parity=1
    // tails, or 0x00401000 on 6 KB units with unwritten upper SRAM) latch the Safety ASIC's
    // external CAN transceiver OFF even while the MCU's TCNMCR still reads 0x4000!
    let _ = run_parity_clear_once(br, layout, desc, toucan, sink);
    let verify_jump_routine = crate::masm::assemble(&layout.retarget_verify_jump_asm())
        .map_err(|e| anyhow!("internal CAN_VERIFY_JUMP_ASM assembly error: {e}"))?;
    let stream_load_addr = layout.can_stream_load_addr;
    let verify_hdr_addr = layout.can_verify_hdr_addr;

    // Stage CAN_STREAM_ASM (342 B + 12 B prologue = 354 B) directly into free upper SRAM via
    // MK60's native 0xA5 'U' 24 B/frame block write (~1.5 s) instead of bouncing through the
    // 282 B CAN loader + 76 B verify-jump (which transfers more K-line bytes plus CAN handshakes).
    // CAN_LOADER_ASM remains the fast path for larger user routines / flasher SBLs (>~500 B).
    let mut can_loaded: Option<(u32, u16)> = None;
    if stream && (stream_routine.len() + 16) > layout.can_stream_load_max {
        sink(Event::Log(format!(
            "  stream stub ({} B) exceeds {}-byte upper-SRAM room on this module; falling back to per-burst CAN mode.",
            stream_routine.len() + 16, layout.can_stream_load_max
        )));
        stream = false;
    }

    let routine = if can_loaded.is_some() {
        &verify_jump_routine
    } else if stream {
        &stream_routine
    } else {
        &burst_routine
    };
    let mode_label = if can_loaded.is_some() {
        "CAN-loaded VBR continuous stream (checksum-verified jump)"
    } else if stream {
        "VBR continuous stream"
    } else {
        "TouCAN MB15 burst"
    };
    sink(Event::Log(format!(
        "mfg can-dump 0x{addr:08X}..0x{end:08X} ({len} B, burst={burst_frames} frames / {} B, pace={pace}): {}-byte {mode_label} stub.",
        burst_frames * 8,
        if can_loaded.is_some() { stream_routine.len() } else { routine.len() }
    )));

    let mut combined = mcore_build_u32(5, 6, mbox);
    combined.extend_from_slice(routine);
    let main_stage_addr = if let Some((plen, _)) = can_loaded {
        layout.can_verify_jump_addr_for(stream_load_addr, plen)
    } else if stream {
        stream_load_addr
    } else {
        layout.helper_stage_addr
    };
    let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
    let stage = |br: &mut Bridge| {
        let _ = stage_to_upper_sram(br, desc, main_stage_addr, &combined, None);
    };
    let write_verify_params = |br: &mut Bridge, loaded: (u32, u16)| -> bool {
        let (plen, sum16) = loaded;
        write_can_verify_hdr(br, verify_hdr_addr, stream_load_addr, plen, sum16)
    };

    let mut ff_combined = mcore_build_u32(5, 6, mbox);
    ff_combined.extend_from_slice(&ff_scan_routine);

    let mut parity_combined = mcore_build_u32(5, 6, mbox);
    parity_combined.extend_from_slice(&parity_routine);

    let mut clear_combined = mcore_build_u32(5, 6, mbox);
    clear_combined.extend_from_slice(&clear_routine);
    let run_parity_clear = |br: &mut Bridge| {
        if stage_to_upper_sram(br, desc, layout.helper_stage_addr, &clear_combined, None) {
            let _ = mfg_tx_one_quiet(br, &o_exec);
        }
    };

    let read_parity_4hw = |br: &mut Bridge, flash_addr: u32| -> Option<[u16; 4]> {
        if !stage_to_upper_sram(br, desc, layout.helper_stage_addr, &parity_combined, None) {
            return None;
        }
        let par_addr = 0x0010_0000u32.checked_add(flash_addr)?;
        if write_word_verified(br, mbox, par_addr) != par_addr {
            return None;
        }
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, 0));
        let _ = mfg_tx_one_quiet(br, &o_exec);
        let (_, m) = mfg_read_reply(br, mbox + 0x10, 16)?;
        if m.len() < 16 || m[0] != 0x55 || m[1] < 8 {
            return None;
        }
        Some([
            u16::from_be_bytes([m[8], m[9]]),
            u16::from_be_bytes([m[10], m[11]]),
            u16::from_be_bytes([m[12], m[13]]),
            u16::from_be_bytes([m[14], m[15]]),
        ])
    };
    stage(br);
    if let Some(loaded) = can_loaded {
        if !write_verify_params(br, loaded) {
            mfg_session_teardown(br, sink);
            anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM params to MBOX+0x24..0x2F.");
        }
    }

    // Write mailbox args: arg0=cursor, arg1=end, arg2=pace, arg3=burst_frames, and pre-zero
    // MBOX+0x10..0x23 so every word in the 24-byte MBOX readback window has valid hardware SRAM
    // parity (reading unwritten power-on SRAM trips MK60's SRAM parity checker and latches the
    // Safety ASIC, shutting off the CAN transceiver) and clears CAN_LOADER_ASM's stale 0x5500.
    let init_args = [addr, end, pace, burst_frames];
    for (i, &val) in init_args.iter().enumerate() {
        let seen = write_word_verified(br, mbox + (i as u32) * 4, val);
        if seen != val {
            mfg_session_teardown(br, sink);
            anyhow::bail!("mfg can-dump: arg{i} write failed (wrote 0x{val:08X}, read 0x{seen:08X}).");
        }
    }
    for off in [0x10u32, 0x14, 0x18, 0x1C, 0x20] {
        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + off, 0));
    }

    // Open Gauge.S CAN in NORMAL mode (listen=false) so TWAI ACKs every TouCAN frame.
    if let Err(e) = br.can_open(false) {
        mfg_session_teardown(br, sink);
        return Err(e);
    }
    let _ = br.can_filter(0x0680, 0x07E0);
    // Use a 2 ms serial read timeout during the burst loop to eliminate 20 ms idle stalls per burst.
    br.set_timeout(Duration::from_millis(2));
    std::thread::sleep(Duration::from_millis(20));
    br.drain_ready(); // drain stale startup frames without hanging on periodic CAN traffic

    let mut out: Vec<u8> = Vec::with_capacity(aligned_len as usize);
    let mut cursor = addr;
    let mut bursts: u64 = 0;
    let mut retries: u64 = 0;
    let mut next_log: u32 = if stream { 32 * 1024 } else { 16 * 1024 };
    let mut next_prog: u32 = 1024;
    let t0 = Instant::now();
    let mut aborted: Option<String> = None;

    const CAN_BASE_ID: u16 = 0x680;
    const CAN_ID_SLOTS: u16 = 32;
    const MAX_RETRIES: u32 = 6;

    if stream {
        let mut seg_retries: u32 = 0;
        let mut bus_ee_retries: u32 = 0;
        let mut last_bus_ee_addr: u32 = u32::MAX;
        // 1-byte `0xA4 'U'` read keepalive sent non-blockingly over K-line every 5 s during long
        // live-car CAN streams so the MK60's ~14-16 s OEM mfg K-line idle timeout never expires.
        let kline_keepalive = mfg_build_frame(&[
            0xA4, b'U', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0', b'0',
            b'0', b'0', b'0', b'1',
        ]);
        let stop_mk60_stream = |br: &mut Bridge| {
            br.can_close().ok();
            br.set_timeout(Duration::from_millis(20));
            let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 4, 0));
            std::thread::sleep(Duration::from_millis(20));
        };

        while cursor < end {
            if is_cancelled() {
                aborted = Some("cancelled".into());
                break;
            }
            br.drain_ready();
            if let Err(e) = br.kline_tx(&o_exec) {
                aborted = Some(format!("K-line TX error: {e}"));
                break;
            }
            let mut last_can = Instant::now();
            let mut last_kline_ka = Instant::now();
            let mut dropped_at: Option<(u32, u32)> = None;
            let mut seg_frames: u64 = 0;

            while cursor < end {
                if is_cancelled() {
                    stop_mk60_stream(br);
                    aborted = Some("cancelled".into());
                    break;
                }
                if last_kline_ka.elapsed() >= Duration::from_secs(5) {
                    let _ = br.kline_tx(&kline_keepalive);
                    last_kline_ka = Instant::now();
                }
                if let Some(f) = br.poll()? {
                    if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 11 {
                        let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                        let dlc = f.payload[2] as usize;
                        if dlc == 8 && id >= CAN_BASE_ID && id < CAN_BASE_ID + CAN_ID_SLOTS {
                            let seq = (id - CAN_BASE_ID) as u32;
                            let exp = (cursor >> 3) & ((CAN_ID_SLOTS - 1) as u32);
                            let prev = (cursor.wrapping_sub(8) >> 3) & ((CAN_ID_SLOTS - 1) as u32);
                            if seq == exp {
                                out.extend_from_slice(&f.payload[3..11]);
                                cursor += 8;
                                seg_frames += 1;
                                last_can = Instant::now();
                                let done_bytes = (cursor - addr).min(len);
                                if done_bytes >= next_prog || cursor >= end {
                                    sink(Event::Progress { done: done_bytes, total: len });
                                    next_prog = done_bytes + 1024;
                                }
                                if done_bytes >= next_log || cursor >= end {
                                    let secs = t0.elapsed().as_secs_f64().max(0.001);
                                    let kbps = (done_bytes as f64) / 1024.0 / secs;
                                    let rem_s = if done_bytes > 0 { ((len - done_bytes) as f64) / ((done_bytes as f64) / secs) } else { 0.0 };
                                    sink(Event::Log(format!(
                                        "  0x{cursor:08X}/0x{end:08X} - {done_bytes}/{len} B | {kbps:.1} KB/s | ETA {:.1}s ({retries} retries)",
                                        rem_s
                                    )));
                                    next_log = done_bytes + 32 * 1024;
                                }
                            } else if cursor > addr && seq == prev {
                                last_can = Instant::now();
                            } else {
                                dropped_at = Some((seq, exp));
                                break;
                            }
                        }
                    }
                }
                if last_can.elapsed() >= Duration::from_millis(120) {
                    break;
                }
            }
            if seg_frames > 0 {
                bursts += 1;
                seg_retries = 0;
            }
            if aborted.is_some() || cursor >= end {
                std::thread::sleep(Duration::from_millis(20));
                break;
            }

            retries += 1;
            seg_retries += 1;
            if seg_retries > MAX_RETRIES {
                stop_mk60_stream(br);
                aborted = Some(format!("stream @0x{cursor:08X} failed after {MAX_RETRIES} retries"));
                break;
            }

            if let Some((got_seq, exp_seq)) = dropped_at {
                stop_mk60_stream(br);
                burst_frames = burst_frames.saturating_sub(2).max(12);
                sink(Event::Log(format!(
                    "  stream @0x{cursor:08X}: frame drop (got seq 0x{got_seq:02X}, expected 0x{exp_seq:02X}), restarting from 0x{cursor:08X} (burst={burst_frames})..."
                )));
                let resume_args = [cursor, end, pace, burst_frames];
                for (i, &val) in resume_args.iter().enumerate() {
                    let _ = write_word_verified(br, mbox + (i as u32) * 4, val);
                }
                br.can_open(false)?;
                let _ = br.can_filter(0x0680, 0x07E0);
                br.set_timeout(Duration::from_millis(2));
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            br.can_close().ok();
            br.set_timeout(Duration::from_millis(20));
            let mb = mfg_read_reply(br, mbox, 24);
            if let Some((0x72, ref m)) = mb {
                if m.len() >= 20 {
                    let cur = u32::from_be_bytes([m[0], m[1], m[2], m[3]]);
                    let status = m[16];
                    let active = m[17];
                    if active != 0 {
                        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 4, 0));
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if status == 0xEE {
                        let bad_addr = cursor;
                        sink(Event::Log(format!(
                            "  CAN cut off (STATUS=0xEE) at 0x{bad_addr:08X} - reading 8 B over K-line and verifying parity..."
                        )));
                        let kline_bytes = match mfg_read_reply(br, bad_addr, 8) {
                            Some((0x72, kb)) if kb.len() == 8 => kb,
                            other => {
                                aborted = Some(format!("STATUS=0xEE at 0x{bad_addr:08X} and K-line 8 B fallback failed ({other:?})"));
                                break;
                            }
                        };
                        let mut mismatches = Vec::new();
                        let mut erased_ff_mismatches = 0u32;
                        if bad_addr < 0x0008_0000 {
                            if let Some(par_hws) = read_parity_4hw(br, bad_addr) {
                                for i in 0..4 {
                                    let hw = u16::from_be_bytes([kline_bytes[i * 2], kline_bytes[i * 2 + 1]]);
                                    let exp = (hw.count_ones() & 1) as u16;
                                    if par_hws[i] != exp {
                                        if hw == 0xFFFF && par_hws[i] == 0x0001 {
                                            erased_ff_mismatches += 1;
                                        }
                                        mismatches.push(format!(
                                            "0x{:08X} (data=0x{hw:04X}, parity=0x{:04X}, exp={exp})",
                                            bad_addr + (i as u32) * 2,
                                            par_hws[i]
                                        ));
                                    }
                                }
                            }
                        }
                        if mismatches.is_empty() {
                            if bad_addr != last_bus_ee_addr {
                                last_bus_ee_addr = bad_addr;
                                bus_ee_retries = 0;
                            }
                            bus_ee_retries += 1;
                            if bus_ee_retries <= 3 {
                                sink(Event::Log(format!(
                                    "  transient CAN arbitration timeout at 0x{bad_addr:08X} (parity valid) - retrying stream ({bus_ee_retries}/3)..."
                                )));
                                std::thread::sleep(Duration::from_millis(50));
                                // Fall through to lines below to re-stage descriptor, re-arm args, open CAN, and retry.
                            } else {
                                aborted = Some(format!(
                                    "TouCAN TX timeout (STATUS=0xEE) at 0x{bad_addr:08X} with valid parity after 3 retries - genuine CAN bus/ACK failure."
                                ));
                                break;
                            }
                        } else {
                        sink(Event::Log(format!(
                            "  confirmed parity-mismatch cell(s): {} - saved 8 B via K-line.",
                            mismatches.join(", ")
                        )));
                        out.extend_from_slice(&kline_bytes);
                        cursor += 8;
                        sink(Event::Progress { done: (cursor - addr).min(len), total: len });
                        if cursor >= end {
                            run_parity_clear(br);
                            break;
                        }
                        // If all 4 halfwords were erased NOR flash (0xFFFF with erased parity=1), fast-scan
                        // forward on the MK60 CPU via FF_SCAN_ASM (16 KB/pass, ~1.5 ms/pass) while CAN is
                        // already off, verifying every erased 0xFFFF byte without per-8B ASIC recoveries.
                        if erased_ff_mismatches == 4 && cursor < end {
                            let scan_start = cursor;
                            let scan_t0 = Instant::now();
                            let ff_ok = stage_to_upper_sram(br, desc, layout.helper_stage_addr, &ff_combined, None);
                            let mut scan_cur = cursor;
                            if ff_ok
                                && write_word_verified(br, mbox, scan_cur) == scan_cur
                                && write_word_verified(br, mbox + 4, end) == end
                            {
                                while scan_cur < end && !is_cancelled() {
                                    let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, 0));
                                    let _ = mfg_tx_one_quiet(br, &o_exec);
                                    let Some((0x72, sm)) = mfg_read_reply(br, mbox, 20) else { break };
                                    if sm.len() < 18 || sm[16] != 0x55 {
                                        break;
                                    }
                                    let next_cur = u32::from_be_bytes([sm[0], sm[1], sm[2], sm[3]]);
                                    if next_cur <= scan_cur || next_cur > end {
                                        break;
                                    }
                                    scan_cur = next_cur;
                                    sink(Event::Progress { done: (scan_cur - addr).min(len), total: len });
                                }
                            }
                            let aligned_cur = if scan_cur >= end { end } else { scan_cur & !7 };
                            if aligned_cur > scan_start {
                                let verified_n = (aligned_cur - scan_start) as usize;
                                out.resize(out.len() + verified_n, 0xFF);
                                cursor = aligned_cur;
                                sink(Event::Progress { done: (cursor - addr).min(len), total: len });
                                sink(Event::Log(format!(
                                    "  erased NOR flash scan verified {verified_n} B of 0xFF (0x{scan_start:08X}..0x{aligned_cur:08X}) in {:.0} ms.",
                                    scan_t0.elapsed().as_secs_f64() * 1000.0
                                )));
                                if cursor >= end {
                                    run_parity_clear(br);
                                    break;
                                }
                            }
                        }
                        sink(Event::Log("  trying zero-KL15 software CAN recovery (clear parity latches + ASIC QSPI 0x9299/0x4EC0)...".into()));
                        run_parity_clear(br);
                        stage(br);
                        if let Some(loaded) = can_loaded {
                            if !write_verify_params(br, loaded) {
                                mfg_session_teardown(br, sink);
                                anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM header at 0x004016F4.");
                            }
                        }
                        let resume_args = [cursor, end, pace, burst_frames];
                        for (i, &val) in resume_args.iter().enumerate() {
                            let _ = write_word_verified(br, mbox + (i as u32) * 4, val);
                        }
                        let mut sw_recovered = false;
                        if br.can_open(false).is_ok() {
                            br.set_timeout(Duration::from_millis(2));
                            let check_t0 = Instant::now();
                            while check_t0.elapsed() < Duration::from_millis(40) {
                                if let Ok(Some(f)) = br.poll() {
                                    if f.cmd == proto::EVT_CAN_RX {
                                        sw_recovered = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if sw_recovered {
                            sink(Event::Log("  zero-KL15 software CAN recovery SUCCEEDED - resuming stream without ignition cycle!".into()));
                            seg_retries = 0;
                            continue;
                        }
                        aborted = Some("zero-KL15 software CAN recovery did not restore bus traffic in stream mode".into());
                        break;
                        }
                    } else if status == 0xCC {
                        let actual_sum = u32::from_be_bytes([m[20], m[21], m[22], m[23]]) & 0xFFFF;
                        sink(Event::Log(format!(
                            "  stream @0x{cursor:08X}: payload checksum mismatch at 0x{stream_load_addr:08X} (got 0x{actual_sum:04X}) - re-uploading over CAN..."
                        )));
                        if let Some(reloaded) = can_upload_payload(br, layout, desc, toucan, stream_load_addr, &stream_routine, sink)? {
                            can_loaded = Some(reloaded);
                            let _ = write_verify_params(br, reloaded);
                        } else {
                            aborted = Some("CAN payload checksum mismatch and CAN re-upload failed".into());
                            break;
                        }
                    } else {
                        sink(Event::Log(format!(
                            "  stream @0x{cursor:08X} stalled (MBOX[cur=0x{cur:08X} st=0x{status:02X} act={active}]), retrying..."
                        )));
                    }
                } else {
                    sink(Event::Log(format!("  stream @0x{cursor:08X} stalled (short MBOX reply {} B), retrying...", m.len())));
                }
            } else {
                sink(Event::Log(format!("  stream @0x{cursor:08X} stalled (MBOX read={mb:?}), retrying...")));
            }
            stage(br);
    if let Some(loaded) = can_loaded {
        if !write_verify_params(br, loaded) {
            mfg_session_teardown(br, sink);
            anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM params to MBOX+0x24..0x2F.");
        }
    }
            let resume_args = [cursor, end, pace, burst_frames];
            for (i, &val) in resume_args.iter().enumerate() {
                let _ = write_word_verified(br, mbox + (i as u32) * 4, val);
            }
            br.can_open(false)?;
            let _ = br.can_filter(0x0680, 0x07E0);
            br.set_timeout(Duration::from_millis(2));
            std::thread::sleep(Duration::from_millis(20));
        }
    } else {
    while cursor < end {
        if is_cancelled() {
            aborted = Some("cancelled".into());
            break;
        }
        let expected = (((end - cursor) / 8) as usize).min((burst_frames as usize).min(CAN_ID_SLOTS as usize));
        let mut burst_ok = false;

        for attempt in 0..=MAX_RETRIES {
            let mut buf = [0u8; 1024];
            let mut seen = [false; 128];
            let mut got: usize = 0;
            let mut kline_rx: usize = 0;

            // Drain any queued CAN/K-line noise before triggering the burst.
            br.drain_ready();

            if let Err(e) = br.kline_tx(&o_exec) {
                aborted = Some(format!("K-line TX error: {e}"));
                break;
            }

            let trig = Instant::now();
            let mut last_can = trig;
            let mut all_can_at: Option<Instant> = None;

            loop {
                if let Some(f) = br.poll()? {
                    if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 11 {
                        let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                        let dlc = f.payload[2] as usize;
                        if dlc == 8 && id >= CAN_BASE_ID && (id - CAN_BASE_ID) < expected as u16 {
                            let slot = (id - CAN_BASE_ID) as usize;
                            if !seen[slot] {
                                buf[slot * 8..slot * 8 + 8].copy_from_slice(&f.payload[3..11]);
                                seen[slot] = true;
                                got += 1;
                                if got == expected {
                                    all_can_at = Some(Instant::now());
                                }
                            }
                            last_can = Instant::now();
                        }
                    } else if f.cmd == proto::EVT_KLINE_RX && !f.payload.is_empty() {
                        kline_rx += f.payload.len();
                    }
                }
                let now = Instant::now();
                if let Some(done_t) = all_can_at {
                    // Wait for the MK60's 4-5 byte K-line reply to our `0xA6 'O'` trigger
                    // (~11 ms at 4800 baud + 7 ms tick jitter, echo 4 B + reply 4-5 B = 8-9 B) so
                    // the next burst's `0xA6 'O'` never collides on half-duplex K-line (cap 45 ms).
                    if kline_rx >= 9 || now.duration_since(done_t) >= Duration::from_millis(45) {
                        burst_ok = true;
                        break;
                    }
                } else if got > 0 && now.duration_since(last_can) >= Duration::from_millis(80) {
                    break; // partial burst (dropped CAN frame or slice/parity cutoff)
                } else if got == 0 && now.duration_since(trig) >= Duration::from_millis(250) {
                    break; // no CAN frames arrived
                }
            }

            if burst_ok {
                std::thread::sleep(Duration::from_millis(2));
                br.drain_ready();
                out.extend_from_slice(&buf[..expected * 8]);
                cursor += (expected as u32) * 8;
                bursts += 1;
                break;
            }

            // Burst incomplete: wait for K-line settle, inspect MBOX, and handle parity cutoff vs. retry.
            retries += 1;
            std::thread::sleep(Duration::from_millis(30));
            br.drain_ready();

            let first_miss = (0..expected).find(|&i| !seen[i]).unwrap_or(expected);
            let last_seen = (0..expected).rev().find(|&i| seen[i]).map(|i| i as i32).unwrap_or(-1);
            let mb = mfg_read_reply(br, mbox, 20);

            if let Some((0x72, ref m)) = mb {
                if m.len() >= 20 {
                    let cur = u32::from_be_bytes([m[0], m[1], m[2], m[3]]);
                    let status = m[16];
                    let cnt = m[17];
                    let done = m[18];
                    let step = m[19];

                    if status == 0xEE {
                        // TouCAN TX timeout: check if the failing 8-byte frame hit an intentional
                        // wrong-parity self-test cell (like 0x000002FC..0x000002FF on MK60).
                        // First preserve any contiguous valid CAN prefix received before the cutoff.
                        if first_miss > 0 {
                            out.extend_from_slice(&buf[..first_miss * 8]);
                            cursor += (first_miss as u32) * 8;
                            bursts += 1;
                        }
                        let bad_addr = cursor;
                        sink(Event::Log(format!(
                            "  CAN cut off (STATUS=0xEE) at 0x{bad_addr:08X} (prefix {first_miss}/{expected} saved) - reading 8 B over K-line and verifying parity..."
                        )));

                        // Close CAN while we verify over K-line so periodic traffic doesn't interfere.
                        br.can_close().ok();
                        let kline_bytes = match mfg_read_reply(br, bad_addr, 8) {
                            Some((0x72, kb)) if kb.len() == 8 => kb,
                            other => {
                                aborted = Some(format!("STATUS=0xEE at 0x{bad_addr:08X} and K-line 8 B fallback failed ({other:?})"));
                                break;
                            }
                        };

                        let mut mismatches = Vec::new();
                        let mut erased_ff_hws = 0usize;
                        if bad_addr < 0x0008_0000 {
                            if let Some(par_hws) = read_parity_4hw(br, bad_addr) {
                                for i in 0..4 {
                                    let hw = u16::from_be_bytes([kline_bytes[i * 2], kline_bytes[i * 2 + 1]]);
                                    let exp = (hw.count_ones() & 1) as u16;
                                    if par_hws[i] != exp {
                                        if hw == 0xFFFF && par_hws[i] == 1 {
                                            erased_ff_hws += 1;
                                        }
                                        mismatches.push(format!(
                                            "0x{:08X} (data=0x{hw:04X}, parity=0x{:04X}, exp={exp})",
                                            bad_addr + (i as u32) * 2,
                                            par_hws[i]
                                        ));
                                    }
                                }
                            }
                        }

                        if mismatches.is_empty() {
                            aborted = Some(format!(
                                "TouCAN TX timeout (STATUS=0xEE) at 0x{bad_addr:08X} with valid parity - genuine CAN bus/ACK failure (check CAN-H/CAN-L & 120 ohm)."
                            ));
                            break;
                        }

                        out.extend_from_slice(&kline_bytes);
                        cursor += 8;

                        if erased_ff_hws == 4 {
                            // Physically erased NOR flash (0xFFFF with erased parity=1 != exp 0).
                            // Fast-scan forward in 16 KB passes via FF_SCAN_ASM while CAN is off so
                            // we verify every erased byte without repeated CAN cutoffs.
                            sink(Event::Log(format!(
                                "  erased flash (0xFFFF, parity=1) at 0x{bad_addr:08X} - fast-scanning erased run via FF_SCAN_ASM..."
                            )));
                            br.set_timeout(Duration::from_millis(20));
                            let ff_ok = stage_to_upper_sram(br, desc, layout.helper_stage_addr, &ff_combined, None);
                            let scan_start = cursor;
                            while ff_ok && cursor < end && !cancel.load(Ordering::Relaxed) {
                                let chunk_end = (cursor + 0x4000).min(end);
                                if write_word_verified(br, mbox, cursor) != cursor
                                    || write_word_verified(br, mbox + 4, chunk_end) != chunk_end
                                {
                                    break;
                                }
                                let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 0x10, 0));
                                let _ = mfg_tx_one_quiet(br, &o_exec);
                                std::thread::sleep(Duration::from_millis(15));
                                let Some((0x72, sm)) = mfg_read_reply(br, mbox, 20) else { break };
                                if sm.len() < 20 || sm[16] != 0x55 {
                                    break;
                                }
                                let next_cur = u32::from_be_bytes([sm[0], sm[1], sm[2], sm[3]]);
                                let stopped_non_ff = sm[18] == 1;
                                if next_cur > cursor && next_cur <= chunk_end {
                                    let ff_bytes = (next_cur - cursor) as usize;
                                    out.resize(out.len() + ff_bytes, 0xFF);
                                    cursor = next_cur;
                                    let done_b = (cursor - addr).min(len);
                                    sink(Event::Progress { done: done_b, total: len });
                                }
                                if stopped_non_ff || next_cur < chunk_end {
                                    break;
                                }
                            }
                            let scanned = cursor - scan_start;
                            if cursor >= end {
                                sink(Event::Log(format!(
                                    "  verified {} B of erased 0xFF tail through 0x{end:08X} - done.",
                                    scanned + 8
                                )));
                                run_parity_clear(br);
                                burst_ok = true;
                                break;
                            }
                            // Align cursor down to 8 B if non-0xFF data started mid-frame, trimming any extra 0xFF.
                            let rem = (cursor - addr) & 7;
                            if rem != 0 {
                                cursor -= rem;
                                out.truncate(out.len().saturating_sub(rem as usize));
                            }
                            sink(Event::Log(format!(
                                "  verified {} B of erased 0xFF; non-0xFF data resumes at 0x{cursor:08X} - recovering CAN...",
                                scanned + 8
                            )));
                        } else {
                            sink(Event::Log(format!(
                                "  confirmed intentional parity-test cell(s): {} - saved 8 B via K-line.",
                                mismatches.join(", ")
                            )));
                            if cursor >= end {
                                burst_ok = true;
                                break;
                            }
                        }

                        // Try zero-KL15 software recovery FIRST (clear EF8200/EF8500 + ASIC QSPI 0x9299/0x4EC0 + unhalt TouCAN).
                        sink(Event::Log("  trying zero-KL15 software CAN recovery (clear parity latches + ASIC QSPI 0x9299/0x4EC0)...".into()));
                        br.set_timeout(Duration::from_millis(20));
                        run_parity_clear(br);
                        stage(br);
                        if let Some(loaded) = can_loaded {
                            if !write_verify_params(br, loaded) {
                                mfg_session_teardown(br, sink);
                                anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM params to MBOX+0x24..0x2F.");
                            }
                        }
                        let resume_args = [cursor, end, pace, burst_frames];
                        let mut args_ok = true;
                        for (i, &val) in resume_args.iter().enumerate() {
                            if write_word_verified(br, mbox + (i as u32) * 4, val) != val {
                                args_ok = false;
                                break;
                            }
                        }
                        let mut sw_recovered = false;
                        if args_ok && br.can_open(false).is_ok() {
                            br.set_timeout(Duration::from_millis(2));
                            let check_t0 = Instant::now();
                            while check_t0.elapsed() < Duration::from_millis(80) {
                                if let Ok(Some(f)) = br.poll() {
                                    if f.cmd == proto::EVT_CAN_RX {
                                        sw_recovered = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if sw_recovered {
                            sink(Event::Log("  zero-KL15 software CAN recovery SUCCEEDED - resuming without ignition cycle!".into()));
                            br.drain_ready();
                            burst_ok = true;
                            break;
                        }

                        // Software clear didn't restore CAN traffic; fall back to KL15 relay re-entry if available.
                        br.can_close().ok();
                        br.set_timeout(Duration::from_millis(20));
                        if auto_ign {
                            aborted = Some(format!(
                                "parity-test cell at 0x{bad_addr:08X} saved via K-line, but software CAN recovery did not restore bus traffic (KL15 cycle needed)"
                            ));
                            break;
                        }
                        sink(Event::Log("  software clear did not restore CAN traffic; falling back to KL15 re-entry...".into()));
                        let prev_keep = keep_session_alive();
                        set_keep_session_alive(false);
                        let reentered = mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, false, sink)?;
                        set_keep_session_alive(prev_keep);
                        if reentered.is_none() {
                            aborted = Some("KL15 re-entry after parity-test cell failed".into());
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                        let _ = mfg_tx_one_quiet(br, &raise3);
                        stage(br);
    if let Some(loaded) = can_loaded {
        if !write_verify_params(br, loaded) {
            mfg_session_teardown(br, sink);
            anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM params to MBOX+0x24..0x2F.");
        }
    }
                        for (i, &val) in resume_args.iter().enumerate() {
                            let seen_w = write_word_verified(br, mbox + (i as u32) * 4, val);
                            if seen_w != val {
                                aborted = Some(format!("post-parity arg{i} rewrite failed (0x{seen_w:08X})"));
                                break;
                            }
                        }
                        if aborted.is_some() {
                            break;
                        }
                        br.can_open(false)?;
                        br.set_timeout(Duration::from_millis(2));
                        std::thread::sleep(Duration::from_millis(20));
                        br.drain_ready();
                        burst_ok = true;
                        break;
                    }

                    if got == 0 {
                        sink(Event::Log(format!(
                            "  burst @0x{cursor:08X}: got 0/{expected} (kline_rx={kline_rx} MBOX[cur=0x{cur:08X} st=0x{status:02X} cnt={cnt} done={done} step={step}], attempt {})",
                            attempt + 1
                        )));
                        if status != 0x55 {
                            sink(Event::Log(format!("  burst @0x{cursor:08X}: STATUS=0x{status:02X}, re-staging stub...")));
                            stage(br);
    if let Some(loaded) = can_loaded {
        if !write_verify_params(br, loaded) {
            mfg_session_teardown(br, sink);
            anyhow::bail!("mfg can-dump: failed to write CAN_VERIFY_JUMP_ASM params to MBOX+0x24..0x2F.");
        }
    }
                        }
                    } else if cnt == 0 {
                        // MK60 ~5.5 ms slice aborted the stub before burst_done (or a late-burst parity
                        // trip ran out of slice before writing 0xEE): keep the contiguous valid prefix
                        // and advance cursor straight to the exact failing frame!
                        if first_miss > 0 {
                            out.extend_from_slice(&buf[..first_miss * 8]);
                            cursor += (first_miss as u32) * 8;
                            bursts += 1;
                            if cursor >= end {
                                burst_ok = true;
                                break;
                            }
                        }
                        if step != 2 {
                            let new_burst = (got.saturating_sub(2)).max(4) as u32;
                            if new_burst < burst_frames {
                                burst_frames = new_burst;
                                let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 12, burst_frames));
                            }
                        }
                        sink(Event::Log(format!(
                            "  burst @0x{cursor:08X}: slice cutoff after {first_miss}/{expected} frames (MBOX[cnt=0 step={step}], attempt {}), advancing to 0x{cursor:08X}...",
                            attempt + 1
                        )));
                        // Rewind/set arg0 to the new cursor and immediately break to re-run from cursor
                        // with a fresh expected count.
                        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox, cursor));
                        burst_ok = true;
                        break;
                    } else {
                        // Stub finished (cnt > 0) but frames dropped on the ESP32/USB link: gently bump pace.
                        pace = (pace + 100).min(2000);
                        let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox + 8, pace));
                        sink(Event::Log(format!(
                            "  burst @0x{cursor:08X}: link drop {got}/{expected} (first_miss={first_miss} last_seen={last_seen} MBOX[cnt={cnt} step={step}], attempt {}), bumping pace={pace}...",
                            attempt + 1
                        )));
                    }
                }
            } else {
                sink(Event::Log(format!(
                    "  burst @0x{cursor:08X}: got {got}/{expected} (kline_rx={kline_rx} MBOX[read={mb:?}], attempt {})",
                    attempt + 1
                )));
            }
            // Rewind arg0 back to this burst's cursor before retrying.
            let _ = mfg_tx_one_quiet(br, &exec_write_word(mbox, cursor));
        }

        if aborted.is_some() {
            break;
        }
        if !burst_ok {
            aborted = Some(format!("burst @0x{cursor:08X} failed after {MAX_RETRIES} retries"));
            break;
        }

        let done_bytes = (cursor - addr).min(len);
        sink(Event::Progress { done: done_bytes, total: len });
        if done_bytes >= next_log || cursor >= end {
            let secs = t0.elapsed().as_secs_f64().max(0.001);
            let kbps = (done_bytes as f64) / 1024.0 / secs;
            let rem_s = if done_bytes > 0 { ((len - done_bytes) as f64) / ((done_bytes as f64) / secs) } else { 0.0 };
            sink(Event::Log(format!(
                "  0x{cursor:08X}/0x{end:08X} - {done_bytes}/{len} B | {kbps:.1} KB/s | ETA {:.1}s ({retries} retries)",
                rem_s
            )));
            next_log = done_bytes + 16 * 1024;
        }
    }
    }

    br.set_timeout(Duration::from_millis(20));
    br.can_close().ok();
    mfg_session_teardown(br, sink);

    if out.len() > len as usize {
        out.truncate(len as usize);
    }
    let secs = t0.elapsed().as_secs_f64().max(0.001);
    let kbps = (out.len() as f64) / 1024.0 / secs;
    if let Some(reason) = aborted {
        sink(Event::Log(format!(
            "mfg can-dump stopped early: {} / {len} B in {secs:.2}s ({kbps:.1} KB/s, {bursts} bursts, {retries} retries) - {reason}",
            out.len()
        )));
    } else {
        sink(Event::Log(format!(
            "mfg can-dump DONE: {} B from 0x{addr:08X} in {secs:.2}s ({kbps:.1} KB/s, {bursts} bursts, {retries} retries, final pace={pace}).",
            out.len()
        )));
    }
    Ok(out)
}

/// mfg raw: enter the session, optionally raise to level 3, then send ONE arbitrary framed command
/// (`payload` = [class, sub, params..]; the host appends the len + sum) and print the tagged reply. For
/// empirically probing the mfg protocol (e.g. 0xA0 '1' = session info). Read-only unless the payload itself
/// writes; a command that hangs the module needs a KL30 power cycle. Reuses the standard session entry, so
/// it works on both links; level-gated classes (0xA4/0xA5/0xA6) need `raise`.
#[allow(clippy::too_many_arguments)]
pub fn mfg_raw(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    payload: &[u8],
    raise: bool,
    sink: Sink,
) -> Result<()> {
    ensure!(!payload.is_empty(), "mfg raw: empty payload - give at least a class byte (e.g. A0 31).");
    let frame = mfg_build_frame(payload);
    sink(Event::Log(format!(
        "mfg raw: payload {} -> frame {} (len {} + sum). The module runs it verbatim; a hang needs a KL30 power cycle.",
        hexs(payload),
        hexs(&frame),
        payload.len()
    )));
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
        br.relay_set(false).ok();
        sink(Event::Log("mfg raw: could not enter the session.".into()));
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(200));

    if raise {
        let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
        let rr = mfg_tx_one(br, &raise3, sink);
        match mfg_parse_reply(&rr, &raise3) {
            Some((0x66, p)) => sink(Event::Log(format!("  level raise: level {}", p.iter().map(|&b| b as char).collect::<String>()))),
            Some((t, _)) => sink(Event::Log(format!("  level raise: tag 0x{t:02X} (expected 'f'); level-3 may have been refused."))),
            None => sink(Event::Log("  level raise: no parseable reply; level-3 may have been refused.".into())),
        }
    }

    let rx = mfg_tx_one(br, &frame, sink);
    match mfg_parse_reply(&rx, &frame) {
        Some((tag, p)) => {
            let tagc = if (0x20..0x7f).contains(&tag) { tag as char } else { '.' };
            let ascii: String = p.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
            sink(Event::Log(format!(
                "  reply: tag 0x{tag:02X} ('{tagc}'), {} byte(s): {} | \"{ascii}\"",
                p.len(),
                hexs(&p)
            )));
        }
        None => sink(Event::Log(format!("  reply: no parseable mfg frame. raw rx: {}", hexs(&rx)))),
    }

    mfg_session_teardown(br, sink);
    Ok(())
}

/// Result of one quiet MMIO exec-read on an already-entered, live session.
enum MmioOutcome {
    Mapped(u32), // value, masked to width
    Faulted,     // stub ran (0x55) but no 0x66 - unmapped or supervisor-only or wrong width; session survived
    NoRun,       // 0x55 absent / odd reply - stub did not run (bad stage or session glitch)
    NoReply,     // no scratch reply at all - session dropped / possible HANG (needs KL30)
}

/// Stage + exec + read ONE MMIO probe on an open, level-3 session, SILENTLY (no per-frame logging). Pre-
/// clears scratch, runs the K/L/K/O exec with the width-specific read stub, reads back the 9-byte scratch,
/// and classifies it. Does not enter or tear down the session - the caller owns that. Used by the sweep.
fn mmio_probe_once(br: &mut Bridge, addr: u32, width: u8, scratch: u32) -> MmioOutcome {
    let stub = mmio_probe_stub_at(addr, width, scratch);
    let (k_init, l_frames, k_final, o_exec) = exec_frames(&stub);
    let _ = mfg_tx_one_quiet(br, &exec_write_frame(scratch, &[0u8; 12])); // pre-clear scratch
    let _ = mfg_tx_one_quiet(br, &k_init);
    for lf in &l_frames {
        let _ = mfg_tx_one_quiet(br, lf);
    }
    let _ = mfg_tx_one_quiet(br, &k_final);
    let _ = mfg_tx_one_quiet(br, &o_exec);
    std::thread::sleep(Duration::from_millis(100));
    match mfg_read_reply(br, scratch, 9) {
        Some((0x72, b)) if b.len() >= 9 => {
            if b[0] != 0x55 {
                MmioOutcome::NoRun
            } else if b[8] != 0x66 {
                MmioOutcome::Faulted
            } else {
                let v = match width {
                    1 => b[4] as u32,
                    4 => ((b[4] as u32) << 24) | ((b[5] as u32) << 16) | ((b[6] as u32) << 8) | b[7] as u32,
                    _ => ((b[4] as u32) << 8) | b[5] as u32,
                };
                MmioOutcome::Mapped(v)
            }
        }
        Some((0x72, _)) => MmioOutcome::NoRun,
        Some(_) => MmioOutcome::NoRun,
        None => MmioOutcome::NoReply,
    }
}

/// FAST byte probe: a single `0xA4 'U'` len-1 read on an open, live session - no exec stub, so it skips the
/// whole K/L/K/O descriptor dance and runs far faster than `mmio_probe_once` (the exec path's cost is that
/// dance, not the read). BYTE WIDTH ONLY: `0xA4` reads raw bytes, so halfword/word-restricted registers that
/// only answer a native-width access still need the exec path. Recovery mirrors `mfg_find_data_top`: on a
/// miss, dongle-side flush + one retry. Classification: tag 'r' with data = Mapped; any other tag = the
/// session is alive but the address is not readable (Faulted); no reply at all after the retry = NoReply (a
/// width-restricted hole, or a dropped/hung session - the sweep treats a run of these as a soft hang warning
/// rather than a hard stop, since for `0xA4` an unreadable address is normal, not a session death).
fn mmio_probe_once_a4(br: &mut Bridge, addr: u32) -> MmioOutcome {
    let reply = mfg_read_reply(br, addr, 1).or_else(|| {
        br.kline_reset().ok();
        std::thread::sleep(Duration::from_millis(10));
        mfg_read_reply(br, addr, 1)
    });
    match reply {
        Some((0x72, b)) if !b.is_empty() => MmioOutcome::Mapped(b[0] as u32),
        Some(_) => MmioOutcome::Faulted,
        None => MmioOutcome::NoReply,
    }
}

/// A mapped register is "notable" when it is neither all-zero nor all-ones for its width - i.e. it carries
/// some set bits that aren't just a fully-erased/empty reg. A flash MCR idle value (DONE set, PGM/ERS clear)
/// is notable; so are lock/status regs. This is only a hint to flag candidates in a sweep, not a claim.
fn mmio_notable(v: u32, width: u8) -> bool {
    let full: u32 = match width {
        1 => 0xFF,
        4 => 0xFFFF_FFFF,
        _ => 0xFFFF,
    };
    v != 0 && v != full
}

/// Sweep a RANGE of MMIO addresses as width-`width` reads, ONE exec per address, reusing a single live
/// session (keep-alive) so the whole range costs one ignition knock instead of one per address. Logs a
/// compact line per address and a summary of the MAPPED ones (flagging notable, non-0/non-FF values) at the
/// end. Stops on a HANG (no scratch reply) - that needs a KL30 power cycle - so a sweep is resumed from the
/// next address. Read-only: it only reads registers. Hunts the non-M flash-controller block the app never
/// touches. `step` is the address stride (defaults to the width); `end` is inclusive.
#[allow(clippy::too_many_arguments)]
pub fn mfg_mmio_sweep(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    start: u32,
    end: u32,
    step: u32,
    width: u8,
    fast: bool,
    sink: Sink,
) -> Result<()> {
    // Fast mode is a single 0xA4 'U' byte read per address (no exec stub): far quicker, but byte-width only.
    let width = if fast { 1 } else if matches!(width, 1 | 2 | 4) { width } else { 2 };
    let step = if step == 0 { width as u32 } else { step };
    let wname = match width {
        1 => "byte",
        4 => "word",
        _ => "halfword",
    };
    let fmt_val = |v: u32| match width {
        1 => format!("0x{v:02X}"),
        4 => format!("0x{v:08X}"),
        _ => format!("0x{v:04X}"),
    };
    // Soft hang warning after this many consecutive no-replies in fast mode (a real hang vs a big unmapped gap).
    const FAST_HANG_WARN: u32 = 32;
    let mut consec_noreply: u32 = 0;
    // Force keep-alive for the sweep so address N>1 reuses the session; restore the prior setting after.
    let prev_keep = keep_session_alive();
    set_keep_session_alive(true);
    // Skip the per-address reuse exec-probe for BOTH modes - it is the real cost and it is redundant here.
    // Fast reads with 0xA4 (no exec at all). Non-fast runs its own exec stub whose result block is fully
    // stub-written (0x55 sentinel + self-zeroed bytes), so a stale reused session surfaces as NoRun from the
    // op itself; we re-knock on that below instead of paying a whole second exec sequence to pre-check. The
    // probe stays ON for every other (single-shot) exec op via the global default. Restore after the sweep.
    let prev_exec_probe = reuse_exec_probe();
    set_reuse_exec_probe(false);
    sink(Event::Log(format!(
        "mfg mmio-sweep: 0x{start:08X}..=0x{end:08X} step 0x{step:X} ({wname}{}). One knock, session reused per address. {}",
        if fast { ", fast 0xA4 read" } else { "" },
        if fast {
            "An unreadable address just advances; cancel + KL30 if the module hangs (e.g. 0xEF8xxx)."
        } else {
            "A HANG stops the sweep (KL30 to recover, resume from the next address)."
        }
    )));
    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let mut mapped: Vec<(u32, u32)> = Vec::new();
    let mut hung_at: Option<u32> = None;
    let mut addr = start;
    // Per-address: true once we've already dropped+re-knocked this address after a NoRun, so a second NoRun
    // is a real glitch (skip) rather than another re-knock loop. Reset when we advance to a new address.
    let mut norun_reknocked = false;
    let mut cached_scratch: Option<u32> = None;
    loop {
        if cancel_requested() {
            sink(Event::Log("mfg mmio-sweep: cancelled.".into()));
            break;
        }
        if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, sel, baud, fmt, auto_ign, sink)?.is_none() {
            sink(Event::Log(format!("  0x{addr:08X}: could not enter/reuse the session - stopping.")));
            break;
        }
        let _ = mfg_tx_one_quiet(br, &raise3); // ensure level 3 (idempotent; reuse already raised it)
        let outcome = if fast {
            mmio_probe_once_a4(br, addr)
        } else {
            let scratch = *cached_scratch.get_or_insert_with(|| detect_sram_layout(br, Some(sink)).reg_scratch);
            mmio_probe_once(br, addr, width, scratch)
        };
        match outcome {
            MmioOutcome::Mapped(v) => {
                consec_noreply = 0;
                let notable = mmio_notable(v, width);
                sink(Event::Log(format!(
                    "  0x{addr:08X} = {}  MAPPED{}",
                    fmt_val(v),
                    if notable { "  <- notable (non-0/non-FF)" } else { "" }
                )));
                mapped.push((addr, v));
            }
            MmioOutcome::Faulted => {
                consec_noreply = 0;
                sink(Event::Log(format!("  0x{addr:08X}  fault (unmapped or supervisor-only)")));
            }
            MmioOutcome::NoRun if !norun_reknocked => {
                // Stub did not run: on a REUSED session this means descriptor-exec went stale (the case the
                // old per-address exec-probe used to pre-catch). Drop the session so the next mfg_enter does a
                // full knock - the KL15 reboot re-arms exec cleanly - and retry THIS address once before
                // giving up on it. Without this a stale reuse would NoRun every address until the 14 s timeout.
                consec_noreply = 0;
                sink(Event::Log(format!("  0x{addr:08X}  stub did not run - dropping session to re-knock, retrying this address")));
                mfg_end_session(br, sink).ok();
                norun_reknocked = true;
                continue; // retry the same address (do not advance)
            }
            MmioOutcome::NoRun => {
                consec_noreply = 0;
                sink(Event::Log(format!("  0x{addr:08X}  stub did not run after a fresh knock (genuine glitch) - skipping")));
            }
            MmioOutcome::NoReply if fast => {
                // In fast (0xA4) mode an unreadable address is normal, not a session death, so keep going;
                // only warn once if a long run suggests the module actually hung.
                consec_noreply += 1;
                sink(Event::Log(format!("  0x{addr:08X}  no-reply (unreadable / width-restricted hole)")));
                if consec_noreply == FAST_HANG_WARN {
                    sink(Event::Log(format!(
                        "  (note: {FAST_HANG_WARN}+ consecutive no-replies - if the module has HUNG (e.g. 0xEF8xxx) cancel and KL30; otherwise this is just an unmapped stretch)"
                    )));
                }
            }
            MmioOutcome::NoReply => {
                sink(Event::Log(format!("  0x{addr:08X}  NO REPLY - possible HANG. Stopping. KL30 power-cycle, then resume from 0x{:08X}.", addr.wrapping_add(step))));
                hung_at = Some(addr);
                break;
            }
        }
        if addr >= end || end - addr < step {
            break; // reached the (inclusive) end, or the next step would pass it
        }
        norun_reknocked = false; // new address: allow one re-knock retry again
        addr += step;
    }
    // Power the module down on a clean finish; on a hang leave it as-is for the operator's KL30 cycle.
    if hung_at.is_none() {
        mfg_end_session(br, sink).ok();
    }
    set_keep_session_alive(prev_keep);
    set_reuse_exec_probe(prev_exec_probe);
    sink(Event::Log(format!("mfg mmio-sweep: done. {} mapped address(es) in range:", mapped.len())));
    for (a, v) in &mapped {
        sink(Event::Log(format!("    0x{a:08X} = {}{}", fmt_val(*v), if mmio_notable(*v, width) { "  (notable)" } else { "" })));
    }
    if let Some(a) = hung_at {
        sink(Event::Log(format!("  NOTE: stopped on a hang at 0x{a:08X}. KL30 power-cycle; resume with --start 0x{:08X}.", a.wrapping_add(step))));
    }
    Ok(())
}

/// Stage the K/L/K/O frames and trigger the exec. With `verbose`, logs the full per-frame transcript
/// (each frame + parsed reply) for debugging a stage failure; otherwise stages quietly and logs one
/// summary line (L-frame count + whether the control byte latched exec-ready). Either way the caller's
/// read-back (mailbox header, or 0xA4 reads in no-mailbox mode) is the real verification.
fn stage_and_exec(br: &mut Bridge, frames: &(Vec<u8>, Vec<Vec<u8>>, Vec<u8>, Vec<u8>), verbose: bool, sink: Sink) {
    let (k_init, l_frames, k_final, o_exec) = frames;
    if verbose {
        sink(Event::Log("  K-init / L-append / K-finalize:".into()));
        log_frame_reply(br, k_init, sink);
        for lf in l_frames {
            log_frame_reply(br, lf, sink);
        }
        log_frame_reply(br, k_final, sink);
    } else {
        let _ = mfg_tx_one_quiet(br, k_init);
        for lf in l_frames {
            let _ = mfg_tx_one_quiet(br, lf);
        }
        let _ = mfg_tx_one_quiet(br, k_final);
    }
    let ctrl = mfg_read_reply(br, EXEC_CTRL, 1);
    let ready = matches!(&ctrl, Some((0x72, g)) if g.first() == Some(&0x80));
    sink(Event::Log(format!(
        "  staged: K-init + {} L-append + K-finalize; control byte @0x{EXEC_CTRL:08X} {}.",
        l_frames.len(),
        if ready { "0x80 exec-ready" } else { "not confirmed exec-ready" }
    )));
    if verbose {
        sink(Event::Log("  O-exec (trigger jsr):".into()));
        let _ = mfg_tx_one(br, o_exec, sink);
    } else {
        let _ = mfg_tx_one_quiet(br, o_exec);
    }
}

/// Send one framed command on an open session and log its parsed reply (tag + ascii), for the K/L/K/O
/// steps. Returns nothing - the per-step read-backs carry the real verification.
fn log_frame_reply(br: &mut Bridge, frame: &[u8], sink: Sink) {
    let raw = mfg_tx_one(br, frame, sink);
    match mfg_parse_reply(&raw, frame) {
        Some((tag, p)) => {
            let a: String = p.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
            sink(Event::Log(format!("    reply tag 0x{tag:02X} ('{}') {} ({a})", if (0x20..0x7f).contains(&tag) { tag as char } else { '.' }, hexs(&p))));
        }
        None => sink(Event::Log("    no parseable reply".into())),
    }
}

/// Send a 0xA4 'U' read on an ALREADY-OPEN, live mfg session and return the parsed `(tag, data)` reply, or
/// None if there was no parseable reply (the session likely dropped). Tag 0x72 ('r') = a good read; ANY
/// other tag (e.g. 'c' negative) means the address wasn't readable but THE SESSION IS STILL ALIVE - the
/// caller must advance, not re-enter. Distinguishing these is what keeps a scan from looping forever on an
/// unreadable address.
pub(crate) fn mfg_read_reply(br: &mut Bridge, addr: u32, len: u8) -> Option<(u8, Vec<u8>)> {
    mfg_read_reply_raw(br, addr, len).0
}

/// Fast boundary probe variant of [`mfg_read_reply`] with tighter silence timeout (`200 ms` cap)
/// for probing potentially unmapped flash/SRAM edges (`detect_flash_top`, `detect_sram_layout`).
pub(crate) fn mfg_read_reply_probe(br: &mut Bridge, addr: u32, len: u8) -> Option<(u8, Vec<u8>)> {
    mfg_read_reply_raw_with_timeout(br, addr, len, Duration::from_millis(35), Duration::from_millis(200)).0
}

/// Like `mfg_read_reply` but also returns the raw captured bytes, so the caller can log exactly what the
/// module sent (nothing / partial frame / error tag) when a read fails. Used by the diagnostic dump path.
fn mfg_read_reply_raw(br: &mut Bridge, addr: u32, len: u8) -> (Option<(u8, Vec<u8>)>, Vec<u8>) {
    mfg_read_reply_raw_with_timeout(br, addr, len, Duration::from_millis(40), Duration::from_millis(400))
}

fn mfg_read_reply_raw_with_timeout(
    br: &mut Bridge,
    addr: u32,
    len: u8,
    idle: Duration,
    cap: Duration,
) -> (Option<(u8, Vec<u8>)>, Vec<u8>) {
    let mut payload = vec![0xA4u8, b'U'];
    payload.extend_from_slice(format!("{addr:08X}").as_bytes());
    payload.extend_from_slice(format!("{:08X}", len as u32).as_bytes());
    let frame = mfg_build_frame(&payload);
    kline_settle_before_tx(br); // reuse path: clear a leftover reply so this read stays frame-aligned
    if br.kline_tx(&frame).is_err() {
        return (None, Vec::new());
    }
    let rx = kline_capture_mfg_reply(br, &frame, idle, cap).unwrap_or_default();
    let parsed = mfg_parse_reply(&rx, &frame);
    (parsed, rx)
}


/// Enter the mfg session over a K+DCAN cable, which can neither switch nor (usually) sense the ignition.
///
/// Opens the K-line at 4800 8N1 and streams the knock `@ 01 02 <sel>` paced ~18 ms/byte (one byte per
/// mailbox tick), CONTINUOUSLY. Per the E46 recipe (nonm_mk60_image.md): the driver has no first-byte
/// deadline, only the ~130 ms window, and a wrong-position byte merely zeroes the match count - so a
/// continuous stream catches whichever window the operator opens by cycling the key. We never pause to
/// "listen": the reply ('j' 0x6A accepted / 'i' 0x69 banner) is caught in the next sequence's inter-byte
/// captures via a bounded rolling RX buffer. `0x64` is the knock-ack (close, not acceptance).
///
/// With `auto_ign` and a cable that wires OBD pin 1 to a modem line, we wait for the KL15 rising edge (the
/// window re-arms via a software re-boot ~1 tick after it) then burst-stream for ~0.8 s to cover the
/// window-open jitter, rather than firing once. The ignition state is primed from the current line so an
/// already-on key isn't read as a fresh edge. Returns the entry reply with the K-line left OPEN on success,
/// None on cancel. Cancellation is the global `cancel_requested()`.
/// Best-effort FTDI latency-timer check/tuning for K+DCAN cable OEM mfg knocks (must be called
/// AFTER `kline_open_fmt`, since macOS VCP resets/holds latency on port config).
#[allow(unused_variables)]
pub(crate) fn mfg_tune_cable_latency(br: &Bridge, sink: Sink) {
    if !br.kind().is_cable() {
        return;
    }
    // macOS: the VCP driver pins the FTDI latency timer at 16 ms, which makes the knock's selection byte miss
    // the module's ~130 ms window (echo round-trip ~13 ms). Drop it to 1 ms via an EP0 control transfer AFTER
    // the port is configured (the Apple driver blocks claiming an interface, but accepts this device-level
    // request) - confirmed to take the round-trip to ~3 ms. Best-effort: a failure just leaves the default.
    // Linux handles latency via sysfs and Windows via the FTDI driver, so this is macOS-only.
    #[cfg(target_os = "macos")]
    {
        let mut quiet = |_s: String| {};
        if crate::ftdi::set_latency_no_claim(1, &mut quiet).is_ok() {
            sink(Event::Log("  FTDI latency timer -> 1 ms (macOS EP0 trick; echo round-trip ~3 ms).".into()));
        }
    }
    // Windows: we can't change the latency timer under the VCP driver, but we CAN read it from the registry
    // and warn when it isn't 1 ms - that's the #1 cause of a cable knock that never seats on Windows.
    #[cfg(windows)]
    {
        let port = br.path().to_string();
        match crate::ftdi::latency_timer_for_port(&port) {
            Some(ms) if ms <= 2 => {
                sink(Event::Log(format!("  FTDI latency timer = {ms} ms on {port} (good for the cable knock).")));
            }
            Some(ms) => {
                sink(Event::Log(format!(
                    "  WARNING: FTDI latency timer = {ms} ms on {port}. The cable knock needs ~1 ms to seat in \
                     the module's ~130 ms window, so entry will likely fail. Fix it in Device Manager: Ports \
                     (COM & LPT) -> {port} -> Properties -> Port Settings -> Advanced -> Latency Timer -> 1, \
                     then unplug/replug the cable."
                )));
            }
            None => {
                sink(Event::Log(format!(
                    "  (couldn't read the FTDI latency timer for {port} from the registry; if cable entry is \
                     flaky, set it to 1 ms in Device Manager -> {port} -> Advanced -> Latency Timer.)"
                )));
            }
        }
    }
}

fn mfg_enter_cable(br: &mut Bridge, _first_delay: u64, sel: u8, auto_ign: bool, sink: Sink) -> Result<Option<Vec<u8>>> {
    br.kline_open_fmt(4800, 1)?; // 4800 8N1
    mfg_tune_cable_latency(br, sink);
    const GAP: Duration = Duration::from_millis(18); // one-byte mailbox: >= 1 tick (15-20 ms), per the recipe

    if auto_ign {
        // Prime from the current line so an already-on key isn't read as a fresh edge.
        let mut last_high = br.modem_lines().map(|l| l.ignition()).unwrap_or(false);
        sink(Event::Log(if last_high {
            "mfg cable entry: auto-ignition on, but the ignition is ALREADY ON. Cycle it now (OFF, then ON) to arm the knock. Watching modem lines (CTS/DSR/CD/RI)...".into()
        } else {
            "mfg cable entry: auto-ignition on. Turn the ignition ON; the knock bursts on the sensed edge. Watching modem lines (CTS/DSR/CD/RI)...".to_string()
        }));
        let mut last_line_log = Instant::now() - Duration::from_secs(10);
        // SWEEP the lead across key cycles. The cable senses the edge off the FTDI modem line (DSR), which
        // lags the true KL15 edge by a variable amount - worse on a car where the key makes KL15 rise slowly -
        // so a fixed lead puts the @ 01 02 match at a variable spot in the ~130 ms window. Now that the
        // latency fix dropped the round-trip to ~3 ms the selection CAN seat, but only when the match lands
        // early enough. We can't measure the arm point, so try a different lead each cycle until one enters;
        // the log names the winner. (Pre-latency-fix this didn't help - the selection missed at every lead.)
        // STICKY: if a prior entry (this session) found a good lead, try it FIRST, then fall into the sweep -
        // so a re-entry mid-dump doesn't re-roll the whole sweep. The order wraps, so it keeps trying.
        const LEAD_SWEEP_MS: [u64; 8] = [30, 24, 18, 12, 6, 0, 27, 15];
        let mut order: Vec<u64> = Vec::with_capacity(LEAD_SWEEP_MS.len() + 1);
        let sticky = LAST_GOOD_CABLE_LEAD_MS.load(Ordering::Relaxed);
        if sticky != u64::MAX {
            order.push(sticky);
        }
        order.extend_from_slice(&LEAD_SWEEP_MS);
        let mut lead_i = 0usize;
        loop {
            if cancel_requested() {
                return Ok(None);
            }
            let lines = br.modem_lines().unwrap_or_default();
            let high = lines.ignition();
            if last_line_log.elapsed() >= Duration::from_secs(2) {
                let hint = if high { "ignition ON - cycle it OFF then ON to knock" } else { "waiting for ignition ON" };
                sink(Event::Log(format!(
                    "  ign lines: CTS={} DSR={} CD={} RI={} ({hint})",
                    lines.cts as u8, lines.dsr as u8, lines.cd as u8, lines.ri as u8
                )));
                last_line_log = Instant::now();
            }
            let rising = high && !last_high;
            last_high = high;
            if !rising {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            }
            let from_sticky = lead_i == 0 && sticky != u64::MAX;
            let lead = order[lead_i % order.len()];
            lead_i += 1;
            let tag = if from_sticky { "last good" } else { "sweep" };
            sink(Event::Log(format!("  ignition edge sensed; +{lead} ms lead ({tag}), knock burst.")));
            if lead > 0 {
                std::thread::sleep(Duration::from_millis(lead));
            }
            let deadline = Instant::now() + Duration::from_millis(300);
            while Instant::now() < deadline {
                if cancel_requested() {
                    return Ok(None);
                }
                let seq = cable_stream_knock(br, sel, GAP);
                if seq.iter().any(|&b| b == 0x6A || b == 0x69) {
                    LAST_GOOD_CABLE_LEAD_MS.store(lead, Ordering::Relaxed); // remember it for next entry
                    sink(Event::Log(format!("mfg cable entry: ACCEPTED at +{lead} ms lead. Session live.")));
                    return Ok(Some(seq));
                }
                if seq.contains(&0x64) {
                    if let Some(win) = cable_resolve_ack(br, &seq, sink) {
                        LAST_GOOD_CABLE_LEAD_MS.store(lead, Ordering::Relaxed); // remember it for next entry
                        sink(Event::Log(format!("mfg cable entry: ACCEPTED (settle) at +{lead} ms lead. Session live.")));
                        return Ok(Some(win));
                    }
                    let _ = br.kline_reset(); // drain backlog so a stale ack doesn't accumulate
                }
            }
            sink(Event::Log(format!("  no acceptance at +{lead} ms; cycle the ignition again (sweep continues).")));
        }
    } else {
        sink(Event::Log(
            "mfg cable entry: streaming the knock at 4800 8N1 - cycle the ignition OFF then ON (repeatedly) and leave this running; on the knock-ack it STOPS and listens quietly for the accept.".into(),
        ));
        let mut seqs: u64 = 0;
        let mut acks: u64 = 0;
        loop {
            if cancel_requested() {
                return Ok(None);
            }
            let seq = cable_stream_knock(br, sel, GAP);
            seqs += 1;
            if seq.iter().any(|&b| b == 0x6A || b == 0x69) {
                // Caught inside the knock itself (rare) - the accept arrived before we could settle.
                sink(Event::Log(format!("mfg cable entry: ACCEPTED after {seqs} sequence(s). Session live.")));
                return Ok(Some(seq));
            }
            if seq.contains(&0x64) {
                // Knock matched -> state 2, window open NOW. The selection already trailed the knock, so STOP
                // blasting and go quiet - more knock bytes here clobber the module's reply (the old bug).
                acks += 1;
                if acks == 1 {
                    sink(Event::Log("  knock-ack 0x64 seen - selection already sent; going quiet to catch the accept (no more knock bytes).".into()));
                }
                if let Some(win) = cable_resolve_ack(br, &seq, sink) {
                    sink(Event::Log(format!("mfg cable entry: ACCEPTED after {seqs} sequence(s), {acks} ack(s). Session live.")));
                    return Ok(Some(win));
                }
                // A late-landing ack: the knock matched too near the end of the ~130 ms window for the
                // selection to beat the reset. It is roughly a coin-flip per ack where in the window the
                // knock lands - KEEP CYCLING, a later cycle lands early enough. (Pin-1 auto-ignition removes
                // the lottery: it times the knock to the edge like the Gauge.S path that enters 100%.)
                sink(Event::Log(format!(
                    "  ack #{acks} did not complete (late in the window). Cycle the ignition again - this is ~1-in-2 per ack; it is NOT stuck."
                )));
                let _ = br.kline_reset(); // drain any backlog so the next ack we react to is fresh, not seconds-stale
            }
            if seqs % 30 == 0 {
                sink(Event::Log(format!(
                    "  still streaming ({seqs} sequences, {acks} ack(s) so far); cycle the ignition OFF then ON."
                )));
            }
        }
    }
}

/// Stream one knock: `@ 01 02` paced `gap` per byte (the spacing that reliably earns the ack), then the
/// selection byte sent EARLY and repeated at ~tick cadence. On the FTDI cable an 18 ms `02`->sel gap put the
/// selection a hair past the module's state-2 read slot EVERY time (ack seen, never accepted), where the
/// Gauge.S path - whose ESP32 transmits each byte immediately - lands the identical sel in time. Giving the
/// `02` only a ~1-tick tail and repeating the sel a few times at ~tick cadence covers the FTDI TX latency and
/// the tick-phase jitter, so one sel lands in the read slot. Extra sels after acceptance are harmless (framed
/// garbage). Returns every captured byte (echo + any reply).
/// Perform the mfg knock and return every captured byte (echo + ack 0x64 + any accept 'j'/'i'), so callers
/// resolve it the same way regardless of how it was sent. On a Gauge.S whose firmware supports it
/// (FW >= 0x0015), the knock runs ON THE DONGLE (CMD_KLINE_KNOCK) with precise local timing - no USB
/// round-trip in the paced loop, so the selection lands in the module's read slot on any host (this is what
/// makes Windows entry reliable). Otherwise - old firmware, or a K+DCAN cable (no microcontroller to run it) -
/// it streams the bytes from the host (`cable_stream_knock`), the best we can do without a dongle.
pub(crate) fn mfg_knock_window(br: &mut Bridge, sel: u8, gap: Duration) -> Vec<u8> {
    let dongle_knock = !br.kind().is_cable() && br.fw().map_or(false, |v| v >= 0x0015);
    if dongle_knock {
        let gap_ms = gap.as_millis().clamp(1, 255) as u8;
        br.drain_ready(); // drop any pre-knock glitch byte so kline_capture_raw waits for kline_knock's real flush
        if br.kline_knock(sel, gap_ms, 3).is_err() {
            return Vec::new();
        }
        // The dongle runs the paced knock (~(3+3) * gap_ms), buffering the K-line RX while its loop is busy,
        // then flushes it back; capture the whole window including the module's reply.
        kline_capture_raw(br, Duration::from_millis(60), Duration::from_millis(400)).unwrap_or_default()
    } else {
        cable_stream_knock(br, sel, gap)
    }
}

fn cable_stream_knock(br: &mut Bridge, sel: u8, gap: Duration) -> Vec<u8> {
    const SEL_GAP: Duration = Duration::from_millis(10); // ~1 tick: drains the 02, then lands the sel in time
    const SEL_REPEAT: usize = 3; // cover tick-phase jitter so a sel sits in the state-2 read slot
    let mut c = Vec::new();
    // Knock: 40, 01 at the ack-earning gap; the 02 gets only a ~1-tick tail so the sel follows promptly.
    for (i, &b) in [0x40u8, 0x01, 0x02].iter().enumerate() {
        if br.kline_tx(&[b]).is_err() {
            return c;
        }
        let cap = if i < 2 { gap } else { SEL_GAP };
        if let Ok(x) = kline_capture_raw(br, cap, cap) {
            c.extend_from_slice(&x);
        }
    }
    for _ in 0..SEL_REPEAT {
        if br.kline_tx(&[sel]).is_err() {
            break;
        }
        if let Ok(x) = kline_capture_raw(br, SEL_GAP, SEL_GAP) {
            c.extend_from_slice(&x);
        }
    }
    c
}

/// Resolve a knock-ack (0x64 = module in STATE 2, window open NOW). The selection byte already trailed the
/// knock, so STOP transmitting and listen quietly for up to ~300 ms - exactly the settle the proven Gauge.S
/// recipe (`mfg_enter_once`) uses to catch the 'j' accept + 'i' banner. Streaming more knock bytes here is
/// what made the blind blast get the ack but never the accept: the fresh `@ 01 02` lands on top of the
/// module's reply and knocks it back out of state 2/3. Logs the full raw window (knock + settle) so a refusal
/// is SEEN, not guessed: 0x6E 'n' = wrong selection digit, 0x63 'c' = refused, silence = the sel missed the
/// ~130 ms window. Returns Some(window) only on a real accept.
pub(crate) fn cable_resolve_ack(br: &mut Bridge, knock_seq: &[u8], sink: Sink) -> Option<Vec<u8>> {
    let mut window = knock_seq.to_vec();
    if let Ok(x) = kline_capture_raw(br, Duration::from_millis(30), Duration::from_millis(300)) {
        window.extend_from_slice(&x);
    }
    let ascii: String =
        window.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
    sink(Event::Log(format!("  ack window raw {} ({ascii})", hexs(&window))));
    if window.iter().any(|&b| b == 0x6A || b == 0x69) {
        return Some(window);
    }
    if window.contains(&0x6E) {
        sink(Event::Log("  -> 'n' (0x6E): selection digit refused. The knock is good; the SELECTION byte is wrong for diag entry - try a different digit.".into()));
    } else if window.contains(&0x63) {
        sink(Event::Log("  -> 'c' (0x63): selection refused (wrong phase/precondition).".into()));
    } else {
        sink(Event::Log("  -> no accept byte after the ack: the selection byte landed outside the module's read slot. The knock is heard (0x64) but the PC-streamed selection timing is jittering past the slot - on Windows this is USB-stack + OS scheduling jitter, not the FTDI latency timer (which can already be 1 ms). The lead sweep won't fix this; the robust fix is a dongle-side knock (Gauge.S). Flushing and re-arming.".into()));
    }
    None
}

/// Gauge.S ON-CAR entry: the car (not our relay) owns KL15, so we DON'T drive the relay - watch the A5 ADC
/// for the operator's ignition-on edge and knock `first_delay` ms after it, using the dongle's immediate,
/// jitter-free byte TX (the exact knock recipe that enters ~100% on the bench relay path). This sidesteps the
/// FTDI-cable problem entirely: the dongle sits ON the K-line with no USB UART between it and the wire, so the
/// selection byte lands in the state-2 window just like the relay path. Relay stays OFF throughout; the K-line
/// is left OPEN on success. Loops across ignition cycles until entry or cancel. None = cancelled.
fn mfg_enter_oncar(
    br: &mut Bridge,
    threshold_mv: u16,
    first_delay: u64, // quiet settle after the sensed A5 edge, before streaming the knock
    sel: u8,
    baud: u32,
    fmt: u8,
    sink: Sink,
) -> Result<Option<Vec<u8>>> {
    br.relay_set(false).ok(); // the car drives KL15, not us
    // Keep K-line CLOSED while watching A5 so ignition-switch glitches on the K-line cannot
    // emit EVT_KLINE_RX frames concurrently with host CMD_ADC_READ traffic on ESP32-S3 TinyUSB.
    br.kline_close().ok();
    // Prime: if the key is already on, ask the operator to cycle it so we catch a real rising edge.
    let init_mv = match br.adc_read() {
        Ok(v) => v,
        Err(e) => {
            sink(Event::Log(format!("mfg on-car entry: A5 ADC read failed ({e}). Is the Gauge.S still responding? Try Ping.")));
            return Ok(None);
        }
    };
    let mut last_high = init_mv >= threshold_mv;
    let mut low_since: Option<Instant> = if last_high {
        None
    } else {
        Some(Instant::now() - Duration::from_secs(1))
    };
    let mut adc_errs: u32 = 0;
    const MIN_OFF_DEBOUNCE: Duration = Duration::from_millis(100);
    const MAX_ADC_ERRS: u32 = 4;
    sink(Event::Log(if last_high {
        "mfg on-car entry: ignition is ALREADY ON - cycle it (OFF, then ON) to arm the knock. Watching A5...".into()
    } else {
        "mfg on-car entry: turn the ignition ON; the dongle knocks on the sensed A5 edge. Watching A5...".to_string()
    }));
    const GAP: Duration = Duration::from_millis(18);
    // SWEEP the settle across ignition cycles. The dongle streams the knock from the PC, so on a high-latency
    // USB host (Windows) a single fixed settle can put the selection byte just outside the ~130 ms window - the
    // module acks the knock (0x64) but never accepts. We try the known-good settle first (the sticky disk value
    // if one was learned, else the caller's `first_delay`), then a spread around it, a different one each cycle,
    // until one enters. STICKY: the winner is remembered so a re-entry mid-dump tries it first, and the front
    // end can persist it. Shorter settles come first - USB latency delays the knock, so starting earlier tends
    // to recentre the selection.
    let order = oncar_lead_order(first_delay);
    let mut lead_i = 0usize;
    let mut last_log = Instant::now() - Duration::from_secs(10);
    loop {
        if cancel_requested() {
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
                    anyhow::bail!(
                        "Gauge.S A5 ADC read failed {adc_errs} times in a row ({e}) — dongle stalled or disconnected."
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        let high = mv >= threshold_mv;
        if last_log.elapsed() >= Duration::from_secs(2) {
            let hint = if high { "ignition ON - cycle OFF then ON" } else { "waiting for ignition ON" };
            sink(Event::Log(format!("  A5 = {:.1} V ({hint})", a5_volts(mv))));
            last_log = Instant::now();
        }
        if !high {
            low_since.get_or_insert_with(Instant::now);
            last_high = false;
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let rising = !last_high
            && low_since
                .map(|t| t.elapsed() >= MIN_OFF_DEBOUNCE)
                .unwrap_or(false);
        last_high = true;
        low_since = None;
        if !rising {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let lead = order[lead_i % order.len()];
        lead_i += 1;
        // Quiet settle FIRST, then stream. The module software-reboots on the KL15 edge and needs ~1 tick +
        // init to bring its diagnostic state up before it will match the knock; knocking during that brings
        // nothing (and the early bytes can wedge its UART), which is why knocking immediately got zero acks.
        // So open K-line cleanly here, wait the remainder of `lead` ms with the line quiet, THEN stream the
        // knock across the rest of the window so we don't have to hit one exact instant.
        sink(Event::Log(format!("  ignition edge sensed (A5); +{lead} ms settle, then streaming the knock.")));
        let t_edge = Instant::now();
        if br.kline_open_fmt(baud, fmt).is_err() {
            sink(Event::Log("mfg on-car entry: could not open the K-line on the dongle (CMD_KLINE_OPEN failed). Is the Gauge.S still responding? Try Ping.".into()));
            return Ok(None);
        }
        let rem = lead.saturating_sub(t_edge.elapsed().as_millis() as u64);
        if rem > 0 {
            std::thread::sleep(Duration::from_millis(rem));
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if cancel_requested() {
                br.kline_close().ok();
                return Ok(None);
            }
            let seq = mfg_knock_window(br, sel, GAP);
            if seq.iter().any(|&b| b == 0x6A || b == 0x69) {
                LAST_GOOD_ONCAR_LEAD_MS.store(lead, Ordering::Relaxed);
                sink(Event::Log(format!("mfg on-car entry: ACCEPTED at +{lead} ms settle. Session live.")));
                return Ok(Some(seq)); // K-line stays OPEN - session live
            }
            if seq.contains(&0x64) {
                if let Some(win) = cable_resolve_ack(br, &seq, sink) {
                    LAST_GOOD_ONCAR_LEAD_MS.store(lead, Ordering::Relaxed);
                    sink(Event::Log(format!("mfg on-car entry: ACCEPTED at +{lead} ms settle (settle). Session live.")));
                    return Ok(Some(win));
                }
                let _ = br.kline_reset(); // clear any desync before the next window
            }
        }
        br.kline_close().ok(); // keep K-line closed again while waiting for the next ignition cycle
        sink(Event::Log(format!("  no acceptance at +{lead} ms; cycle the ignition again (next: +{} ms).", order[lead_i % order.len()])));
    }
}

/// Build the on-car settle sweep order: the sticky/known-good value first, then a spread around the caller's
/// default (shorter settles first). Deduplicated, preserving order.
fn oncar_lead_order(first_delay: u64) -> Vec<u64> {
    let base = first_delay;
    let mut order: Vec<u64> = Vec::new();
    let sticky = LAST_GOOD_ONCAR_LEAD_MS.load(Ordering::Relaxed);
    if sticky != u64::MAX {
        order.push(sticky);
    }
    for d in [
        base,
        base.saturating_sub(10),
        base + 10,
        base.saturating_sub(20),
        base + 20,
        base.saturating_sub(30),
        base + 30,
        base.saturating_sub(40),
        base + 40,
    ] {
        if !order.contains(&d) {
            order.push(d);
        }
    }
    order
}

/// Probe whether a diagnostic session is ALREADY live on the link, so `mfg_enter` can skip the ignition
/// cycle and knock. Opens the K-line at the session baud/fmt (re-opening an already-open port is harmless),
/// then sends the level-3 raise `A3 '3' .. '1' '6'` and checks for the 'f' (0x66) ack - which only a module
/// still in framed mode (i.e. still in session AND still powered) returns. On a hit the session is reused as
/// is, with no relay/ignition change; on a miss (no powered module, session timed out, or not in framed
/// mode) returns None and the caller does a full knock. Cheap: one frame, ~400 ms worst case. This is what
/// lets a run of keep-alive ops share a single entry.
fn mfg_try_reuse(br: &mut Bridge, baud: u32, fmt: u8, sink: Sink) -> Option<Vec<u8>> {
    // Try sticky baud first, then the descending ladder so `--keep-alive` across separate CLI
    // invocations seamlessly finds a live session at whichever baud was negotiated (57600..4800).
    let mut probe_bauds: Vec<u32> = Vec::with_capacity(6);
    let sticky = LAST_GOOD_MFG_BAUD.load(Ordering::Relaxed);
    if sticky != 0 {
        probe_bauds.push(sticky);
    }
    for &(_, b) in MFG_BAUD_LADDER {
        if !probe_bauds.contains(&b) {
            probe_bauds.push(b);
        }
    }
    if !probe_bauds.contains(&baud) {
        probe_bauds.push(baud);
    }

    let raise3 = mfg_build_frame(&[0xA3u8, b'3', 0x00, 0x00, b'1', b'6']);
    let mut matched_raw: Option<Vec<u8>> = None;
    for &try_baud in &probe_bauds {
        if br.kline_open_fmt(try_baud, fmt).is_err() {
            continue;
        }
        let _ = kline_drain_stale(br, Duration::from_millis(12), Duration::from_millis(60));
        if br.kline_tx(&raise3).is_err() {
            continue;
        }
        let raw = kline_capture_mfg_reply(br, &raise3, Duration::from_millis(30), Duration::from_millis(110))
            .unwrap_or_default();
        if matches!(mfg_parse_reply(&raw, &raise3), Some((0x66, _))) {
            LAST_GOOD_MFG_BAUD.store(try_baud, Ordering::Relaxed);
            let reply: Vec<u8> = if raw.starts_with(&raise3) { raw[raise3.len()..].to_vec() } else { raw.clone() };
            let pascii: String =
                reply.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
            sink(Event::Log(format!("  {} -> {} ({pascii}) [@{try_baud} baud]", hexs(&raise3), hexs(&reply))));
            matched_raw = Some(raw);
            break;
        }
    }
    let raw = matched_raw?;
    // (1b) READ-ONLY FAST PATH. A plain 0xA4 read needs only a live level-3 session, not descriptor-exec, so
    //      skip the whole exec-capability probe below. This is what makes fast mmio-sweep fast: reuse costs
    //      the one level-3 ack above, not a full K/L/K/O exec sequence per address. A half-dead session that
    //      lied with its 'f' ack just yields a no-reply on the read (caller advances, next reuse re-knocks).
    if !reuse_exec_probe() {
        sink(Event::Log("mfg entry: reuse OK - live level-3 session (exec probe skipped; read-only fast path), no ignition cycle.".into()));
        return Some(raw);
    }
    // (2) EXEC CAPABILITY PROBE - the one that actually gates reuse. The exec ops need the K/L/K/O DESCRIPTOR
    //     code-exec. A plain 0xA5 write DOES execute on a warm (reused) session, but the descriptor-exec may
    //     NOT re-arm without the module reboot that the knock's KL15 cycle triggers - so a plain-write probe
    //     passes while exec is still dead, and the op then silently returns stale/garbage scratch (the bug).
    //     So test EXEC itself: clear the marker to 0x00 (plain write - works on reuse), run the standard exec
    //     stub, and require the marker to flip to 0x5A. Only a session where descriptor-exec genuinely
    //     re-armed passes; otherwise we re-knock (reboot -> clean descriptor). Auto-detect 4 KB vs
    //     6 KB SRAM before choosing the exec-marker scratch address so 4 KB units (e.g. 862.3) never
    //     fault on unmapped 0x00401400.
    let layout = detect_sram_layout(br, None);
    let mark = layout.exec_mark;
    let _ = mfg_tx_one_quiet(br, &exec_write_word(mark, 0));
    let probe = exec_stub_at(mark);
    if let Some(desc) = discover_desc_zero_overflow(br, layout) {
        if stage_to_upper_sram(br, desc, layout.helper_stage_addr, &probe, None) {
            let o_exec = mfg_build_frame(&[0xA6u8, b'O']);
            let _ = mfg_tx_one_quiet(br, &o_exec);
        }
    } else {
        let (p_init, p_l, p_final, p_exec) = exec_frames(&probe);
        let _ = mfg_tx_one_quiet(br, &p_init);
        for f in &p_l {
            let _ = mfg_tx_one_quiet(br, f);
        }
        let _ = mfg_tx_one_quiet(br, &p_final);
        let _ = mfg_tx_one_quiet(br, &p_exec);
    }
    std::thread::sleep(Duration::from_millis(100));
    match mfg_read_reply(br, mark, 1) {
        Some((0x72, b)) if b.first() == Some(&EXEC_MARK_VAL) => {
            sink(Event::Log("mfg entry: reuse OK - descriptor exec re-armed on the live session (marker 0x5A), no ignition cycle.".into()));
            Some(raw)
        }
        Some((0x72, b)) => {
            sink(Event::Log(format!(
                "mfg entry: session NOT reusable - descriptor exec did not re-arm (marker {} != 0x5A; needs a reboot) - knocking fresh.",
                hexs(&b)
            )));
            None
        }
        _ => {
            sink(Event::Log("mfg entry: session not reusable (no exec-marker read-back) - knocking fresh.".into()));
            None
        }
    }
}

/// Close out a session op. When keep-alive is OFF (default) this drops the ignition (KL15/relay off) and
/// closes the K-line, killing the session - the original per-op behaviour. When keep-alive is ON it leaves
/// the session LIVE (relay energised, K-line open) so the next op reuses it via [`mfg_try_reuse`] and skips
/// the knock. A kept-alive session is ended explicitly with [`mfg_end_session`] (or by the module's ~14 s
/// inactivity timeout). Every single-shot mfg op ends through this instead of dropping the relay directly.
pub(crate) fn mfg_session_teardown(br: &mut Bridge, sink: Sink) {
    if keep_session_alive() {
        sink(Event::Log("  session left LIVE for reuse (KL15 still on) - the next op skips the knock. Run 'mfg end-session' to power down.".into()));
    } else {
        br.kline_close().ok();
        br.relay_set(false).ok();
        sink(Event::Ign(false));
    }
}

/// Lightweight read-only keepalive for an open OEM manufacturing session (4-byte `0xA4 'U'` read
/// of `0x00000000`). Resets the MK60's ~14 s OEM mfg inactivity timer without changing privilege level.
pub fn mfg_session_ping(br: &mut Bridge) -> bool {
    matches!(mfg_read_reply_probe(br, 0x0000_0000, 4), Some((0x72, b)) if b.len() == 4)
}

/// End a kept-alive session: close the K-line and de-energise KL15/the relay. Use after a run of keep-alive
/// ops to power the module down. Safe to call with nothing open.
pub fn mfg_end_session(br: &mut Bridge, sink: Sink) -> Result<()> {
    br.kline_close().ok();
    br.relay_set(false).ok();
    sink(Event::Log("mfg: session ended - K-line closed, KL15/relay off.".into()));
    Ok(())
}

/// Enter the mfg session for EITHER link and leave the K-line OPEN (session live) on success, returning the
/// entry reply. Gauge.S: the relay-timed knock retried `attempts` times, OR (when `auto_ign`) the ON-CAR
/// A5-edge knock with no relay. K+DCAN cable: the ignition-cycle knock (blast, or edge-triggered when
/// `auto_ign`). None = no entry / cancelled. This is the single entry point every session-based mfg op
/// (read/frame/handshake/scan/dump) uses, so all of them work on both links. When keep-alive is enabled it
/// first tries [`mfg_try_reuse`] to reuse a still-live session and skip the knock entirely.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mfg_enter(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    sel: u8,
    baud: u32,
    fmt: u8,
    auto_ign: bool,
    sink: Sink,
) -> Result<Option<Vec<u8>>> {
    // Keep-alive: if a prior op left the session live (KL15 still on), reuse it and skip the knock entirely.
    // A miss here is free - we fall through to the normal entry below. Works on either link.
    if keep_session_alive() {
        if let Some(rx) = mfg_try_reuse(br, baud, fmt, sink) {
            return Ok(Some(rx));
        }
    }
    let candidates = mfg_baud_candidates(sel, baud, br.kind().is_cable());
    if br.kind().is_cable() {
        for (i, &(try_sel, post_baud)) in candidates.iter().enumerate() {
            if cancel_requested() {
                return Ok(None);
            }
            if candidates.len() > 1 {
                sink(Event::Log(format!(
                    "mfg cable entry: targeting {post_baud} baud (sel='{}', step {}/{}).",
                    try_sel as char, i + 1, candidates.len()
                )));
            }
            let Some(rx) = mfg_enter_cable(br, first_delay, try_sel, auto_ign, sink)? else {
                return Ok(None);
            };
            if mfg_switch_and_verify_baud(br, try_sel, baud, post_baud, fmt, sink) {
                return Ok(Some(rx));
            }
            let _ = br.kline_open_fmt(baud, fmt);
        }
        return Ok(None);
    }
    // Gauge.S: learn the firmware version once (it gates the on-device knock) if we haven't pinged yet - the
    // CLI may jump straight to a dump without a status poll having cached it.
    if br.fw().is_none() {
        let _ = br.ping();
    }
    if auto_ign {
        // On-car: the car owns KL15; wait for the operator's ignition edge (A5) and knock. No relay.
        for (i, &(try_sel, post_baud)) in candidates.iter().enumerate() {
            if cancel_requested() {
                return Ok(None);
            }
            if candidates.len() > 1 {
                sink(Event::Log(format!(
                    "mfg on-car entry: targeting {post_baud} baud (sel='{}', step {}/{}).",
                    try_sel as char, i + 1, candidates.len()
                )));
            }
            let Some(rx) = mfg_enter_oncar(br, threshold_mv, first_delay, try_sel, baud, fmt, sink)? else {
                return Ok(None);
            };
            if mfg_switch_and_verify_baud(br, try_sel, baud, post_baud, fmt, sink) {
                return Ok(Some(rx));
            }
            sink(Event::Log("  cycle ignition OFF then ON to try the next lower baud rate.".into()));
        }
        return Ok(None);
    }
    // Bench/relay path: the dongle drives KL15 via the wired relay. Auto-descend from the highest
    // K-line baud down to 4800 until 3 consecutive reads verify cleanly.
    sink(Event::Log(format!("mfg entry: relay (bench) path - cycling KL15 via the wired relay, up to {attempts} attempt(s). (Check \"Cycle Ignition Manually\" for the on-car A5-edge knock instead.)")));
    for &(try_sel, post_baud) in &candidates {
        let mut entered: Option<Vec<u8>> = None;
        let mut tried_rbl = false;
        for attempt in 1..=attempts {
            if cancel_requested() {
                br.relay_set(false).ok();
                return Ok(None);
            }
            if let Some(rx) = mfg_enter_once(br, off_ms, threshold_mv, first_delay, try_sel, baud, fmt)? {
                entered = Some(rx);
                break;
            }
            // After the 1st missed OEM knock, check once for an installed Layer 2 Recovery Bootloader
            // (whose 180 ms cold-boot window shifts OEM's 130 ms window) so hooked modules bridge in
            // 2 clicks instead of waiting through all failed OEM retries.
            if attempt == 1 && !tried_rbl {
                tried_rbl = true;
                if let Some(rx_rbl) = crate::rbl::try_enter_mfg_via_rbl(
                    br, off_ms, threshold_mv, try_sel, baud, fmt, false, sink,
                )? {
                    entered = Some(rx_rbl);
                    break;
                }
            }
        }
        let Some(rx) = entered else {
            break;
        };
        if mfg_switch_and_verify_baud(br, try_sel, baud, post_baud, fmt, sink) {
            return Ok(Some(rx));
        }
        // Unstable at post_baud - drop KL15 cleanly before trying the next lower baud.
        br.kline_close().ok();
        br.relay_set(false).ok();
    }
    br.relay_set(false).ok();
    Ok(None)
}

/// Dump `total` bytes from `addr` by streaming 0xA4 'U' reads within ONE mfg session: enter once, then read
/// 59-byte chunks back-to-back (each read reloads the inactivity budget, so the session persists). On any
/// read failure (checksum, session drop) it closes and RE-ENTERS, continuing from where it left off, so a
/// lost session only costs one re-knock. Reads are byte-exact (checksum-verified). Returns the assembled
/// bytes; cancellable. The ignition is dropped OFF at the end. This is the firmware dump over the OBD K-line.
pub fn mfg_dump(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    addr: u32,
    total: u32,
    auto_ign: bool,
    // The session is already entered (state 6) and should be read straight away - skips the initial knock, so
    // the auto-size flow doesn't cost a second ignition cycle. Mid-dump re-entries still happen as needed.
    assume_live: bool,
    cancel: &std::sync::atomic::AtomicBool,
    sink: Sink,
) -> Result<Vec<u8>> {
    let cable = br.kind().is_cable();
    sink(Event::Log(format!(
        "mfg dump: 0x{addr:08X} .. 0x{:08X} ({total} bytes) via 0xA4 'U', 59-byte chunks in a persistent session.{}",
        addr.wrapping_add(total),
        if cable { " [K+DCAN cable]" } else { "" }
    )));
    let mut data: Vec<u8> = Vec::with_capacity(total as usize);
    let mut live = assume_live;
    let mut reentries = 0u32;
    let mut flush_recov = 0u32;
    let mut diag_logged = 0u32;
    const STATUS_EVERY: u32 = 0x1000; // emit a status line each time we cross a 4KB boundary
    let mut next_mark = STATUS_EVERY;
    let start = Instant::now();
    while (data.len() as u32) < total {
        if cancel.load(Ordering::Relaxed) || cancel_requested() {
            sink(Event::Log(format!("mfg dump: cancelled at {} bytes.", data.len())));
            break;
        }
        if !live {
            // Unified entry: Gauge.S relay knock, or the cable ignition-cycle knock (blast / auto-ignition).
            let ok = mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign, sink)?.is_some();
            if !ok {
                sink(Event::Log(format!("mfg dump: could not (re)enter at 0x{:08X}; stopping with {} bytes.", addr + data.len() as u32, data.len())));
                break;
            }
            std::thread::sleep(Duration::from_millis(200)); // reach state 6
            live = true;
        }
        let pos = data.len() as u32;
        let want = (total - pos).min(59) as u8;
        // First read on the open session.
        let (mut parsed, raw1) = mfg_read_reply_raw(br, addr + pos, want);
        // On no 'r', try the cheap dongle-side flush + one retry before paying for a relay re-knock.
        let mut flushed = false;
        if !matches!(parsed, Some((0x72, _))) {
            flushed = true;
            br.kline_reset().ok();
            std::thread::sleep(Duration::from_millis(10));
            parsed = mfg_read_reply_raw(br, addr + pos, want).0;
        }
        match parsed {
            Some((0x72, d)) if !d.is_empty() => {
                let take = d.len().min(want as usize);
                data.extend_from_slice(&d[..take]);
                if flushed {
                    flush_recov += 1;
                }
                let done = data.len() as u32;
                sink(Event::Progress { done, total });
                // Periodic status line every STATUS_EVERY bytes (handles a chunk crossing several marks).
                if done >= next_mark {
                    let secs = start.elapsed().as_secs_f64();
                    let rate = done as f64 / secs.max(0.001);
                    let eta = ((total - done) as f64 / rate.max(0.001)) as u64;
                    sink(Event::Log(format!(
                        "mfg dump: 0x{:08X} | {done}/{total} bytes ({:.0}%) | {:.0} B/s | ETA {}m{:02}s | {reentries} re-entries, {flush_recov} flush-recov",
                        addr + done,
                        100.0 * done as f64 / total as f64,
                        rate,
                        eta / 60,
                        eta % 60,
                    )));
                    while next_mark <= done {
                        next_mark += STATUS_EVERY;
                    }
                }
            }
            other => {
                // Log the first few failures with the exact bytes + tag so we can see WHY (silent /
                // partial frame / error tag), then fall back to the relay re-knock.
                if diag_logged < 8 {
                    diag_logged += 1;
                    let tag = match &other {
                        Some((t, _)) => format!("tag 0x{t:02X} ('{}')", if (0x20..0x7f).contains(t) { *t as char } else { '.' }),
                        None => "no parseable reply".into(),
                    };
                    sink(Event::Log(format!(
                        "mfg dump: read 0x{:08X} FAILED ({tag}); retry-after-flush {}; raw1={}",
                        addr + pos,
                        if flushed { "also failed" } else { "n/a" },
                        hexs(&raw1)
                    )));
                }
                // Session dropped or a bad chunk - close, re-enter, retry this position.
                br.kline_close().ok();
                live = false;
                reentries += 1;
                if reentries % 4 == 1 {
                    sink(Event::Log(format!("mfg dump: re-entering at 0x{:08X} ({} bytes so far; {flush_recov} flush-recov).", addr + pos, pos)));
                }
                if reentries > total / 20 + 20 {
                    sink(Event::Log("mfg dump: too many re-entries; stopping. The session may be unstable at this address.".into()));
                    break;
                }
            }
        }
    }
    br.kline_close().ok();
    br.relay_set(false).ok(); // dump done - drop the ignition
    let secs = start.elapsed().as_secs_f64();
    sink(Event::Log(format!(
        "mfg dump done: {} / {total} bytes from 0x{addr:08X} in {secs:.0}s ({:.0} B/s), {reentries} relay re-entries, {flush_recov} flush-recoveries.",
        data.len(),
        data.len() as f64 / secs.max(0.001)
    )));
    Ok(data)
}

/// Map the readable memory: within one persistent mfg session, read a small sample at each `stride` step
/// from `start` to `end` and classify it (all-FF = erased/unmapped, all-00 = zero/unmapped, else DATA),
/// logging each region transition. This finds every readable window - application flash, the bootloader /
/// boot ROM (if not read-protected), RAM - so we know what to dump and don't crawl empty space. A flash
/// bootloader in a read-protected sector shows as FF. K-line only. Needs FW >= 0x0012.
#[allow(clippy::too_many_arguments)]
/// Find the top of real (non-FF) data by scanning BACKWARD from `ceiling` toward `floor` in `stride` steps,
/// sampling 16 bytes via `0xA4 'U'`. The first sample that is readable and not all-`0xFF` is the top of the
/// populated flash; we stop there (so we can begin dumping as soon as we see data) and return the exclusive
/// end = that address + `stride`, so the whole block incl. any erased tail is covered. Returns `None` if no
/// data is found down to `floor` (or on cancel / failure to enter).
///
/// Recovery matches the dump: on a read miss it does the cheap dongle-side flush (`kline_reset`) + one retry
/// and otherwise just keeps descending. It NEVER re-knocks - a re-knock on the car is an ignition cycle, and
/// Auto-detect the flash window top on an already-open mfg session using read-only `0xA4 'U'`
/// boundary probes (`128 / 256 / 384 / 512 KB`). Shared by both `mfg_dump_fw` (slow K-line)
/// and `mfg_can_dump` (fast CAN) so neither wastes time reading unmapped memory or clips 512 KB.
pub(crate) fn detect_flash_top(br: &mut Bridge, prefix: &str, sink: Sink) -> u32 {
    let at_40k = matches!(mfg_read_reply_probe(br, 0x0004_0000, 4), Some((0x72, _)));
    br.kline_reset().ok();
    if !at_40k {
        let below_40k = matches!(mfg_read_reply_probe(br, 0x0003_F000, 4), Some((0x72, _)));
        br.kline_reset().ok();
        if below_40k {
            sink(Event::Log(format!("{prefix}: detected 256 KB flash (0x0003F000 readable, 0x00040000 unmapped).")));
            0x0004_0000
        } else {
            let at_20k = matches!(mfg_read_reply_probe(br, 0x0002_0000, 4), Some((0x72, _)));
            br.kline_reset().ok();
            if !at_20k {
                sink(Event::Log(format!("{prefix}: detected 128 KB flash (0x00020000 unmapped).")));
                0x0002_0000
            } else {
                sink(Event::Log(format!("{prefix}: 0x00020000 readable, 0x0003F000/0x00040000 unmapped; using 256 KB (0x00040000) ceiling.")));
                0x0004_0000
            }
        }
    } else {
        let at_60k = matches!(mfg_read_reply_probe(br, 0x0006_0000, 4), Some((0x72, _)));
        br.kline_reset().ok();
        if at_60k {
            let at_80k = matches!(mfg_read_reply_probe(br, 0x0008_0000, 4), Some((0x72, _)));
            br.kline_reset().ok();
            if at_80k {
                sink(Event::Log(format!("{prefix}: 0x00080000 readable (unusually large flash); clamping to 512 KB (0x00080000).")));
            } else {
                sink(Event::Log(format!("{prefix}: detected 512 KB flash (0x00060000 readable, 0x00080000 unmapped).")));
            }
            0x0008_0000
        } else {
            sink(Event::Log(format!("{prefix}: detected 384 KB flash (0x00040000 readable, 0x00060000 unmapped).")));
            0x0006_0000
        }
    }
}

/// Dump the full MK60 flash window over K-line (`0xA4 'U'`). Enters the mfg session ONCE,
/// auto-detects the flash window top (`128 / 256 / 384 / 512 KB`) via [`detect_flash_top`],
/// then dumps `0x0..fw_top` on the same session (one ignition cycle).
#[allow(clippy::too_many_arguments)]
pub fn mfg_dump_fw(
    br: &mut Bridge,
    off_ms: u64,
    threshold_mv: u16,
    first_delay: u64,
    attempts: u64,
    auto_ign: bool,
    cancel: &std::sync::atomic::AtomicBool,
    sink: Sink,
) -> Result<Vec<u8>> {
    // Enter once; keep the session open for auto-sizing AND the dump (one ignition cycle total).
    if mfg_enter(br, off_ms, threshold_mv, first_delay, attempts, b'0', 4800, 1, auto_ign, sink)?.is_none() {
        sink(Event::Log("dump: could not enter the mfg session; nothing dumped.".into()));
        return Ok(Vec::new());
    }
    std::thread::sleep(Duration::from_millis(200));
    let fw_top = detect_flash_top(br, "dump auto-size", sink);
    sink(Event::Log(format!(
        "dump: reading 0x00000000..0x{fw_top:08X} ({fw_top} bytes) - full flash window on the open session.",
    )));
    // assume_live = true: dump on the session we already entered (no second ignition cycle).
    mfg_dump(br, off_ms, threshold_mv, first_delay, attempts, 0, fw_top, auto_ign, true, cancel, sink)
}







// ---- CAN ISO-TP NVM primitives (for the E5 prog-request test; the E46 path stays on K-line above) ----







/// Listen-only CAN sniff for `dur`: emits a [`Event::Can`] per frame and returns the sorted,
/// de-duplicated set of ids seen.
pub fn sniff(br: &mut Bridge, dur: Duration, sink: Sink) -> Result<Vec<u16>> {
    br.can_open(true)?;
    let mut ids: Vec<u16> = Vec::new();
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 3 {
                let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                let dlc = f.payload[2] as usize;
                let data = f.payload[3..(3 + dlc).min(f.payload.len())].to_vec();
                if !ids.contains(&id) {
                    ids.push(id);
                }
                sink(Event::Can { id, data });
            }
        }
    }
    br.can_close().ok();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Send the cluster/DME keepalive burst (0x610/613/615/316/329) once, so a
/// freshly-booted MK60 leaves boot and starts broadcasting its telemetry. This is
/// **active TX on the bus**, not listen-only. Assumes CAN is already open in normal
/// mode; see [`mk60can`] for why this is needed and what it does/doesn't gate.
pub fn send_keepalive_burst(br: &mut Bridge, sink: Sink) -> Result<()> {
    for (id, data) in mk60can::keepalive_burst() {
        br.can_tx(id, &data)?;
        std::thread::sleep(Duration::from_millis(mk60can::KEEPALIVE_GAP_MS));
    }
    sink(Event::Log("Sent the MK60 keepalive burst.".into()));
    Ok(())
}

/// Bench/car read-only full-duplex CAN + USB-CDC stress test (`can-stress`):
/// uses a live MK60 running its normal app (~430 fps on `0x153`/`0x1F0`/`0x1F3`) as the background
/// CAN traffic generator + ACK responder while blasting `bursts` x 64-frame `LOAD_BUF`-shaped TX
/// bursts on `0x6C0`/`0x680..0x69F`. Reproduces the ESP32-S3 TinyUSB full-duplex IN-endpoint wedge
/// on a single bench MK60 with zero extra hardware and zero flash writes, for A/B verification of
/// `FW 0x0018` vs `FW 0x0019` (`--filter` vs unfiltered).
pub fn can_stress(
    br: &mut Bridge,
    bursts: u32,
    use_filter: bool,
    wake: bool,
    sink: Sink,
) -> Result<()> {
    let info = br.ping()?.ok_or_else(|| anyhow!("can-stress: Gauge.S did not answer initial PING"))?;
    sink(Event::Log(format!(
        "can-stress: Gauge.S fw=0x{:04X}, board={}, reset={}, bursts={bursts}, filter={}",
        info.fw,
        info.board,
        crate::bridge::reset_reason_str(info.reset_reason),
        if use_filter { "0x06C1/0x07FF (bootloader)" } else { "OFF (accept-all)" }
    )));

    // Energize bench relay if ignition is currently off (on a car or already-on bench, skip).
    if let Ok(mv) = br.adc_read() {
        if mv < 8000 {
            sink(Event::Log(format!("can-stress: A5={:.1} V (<8 V) — turning bench relay ON...", mv as f32 / 1000.0)));
            let _ = relay_on_checked(br, sink)?;
            std::thread::sleep(Duration::from_millis(600));
        }
    }

    br.can_open(false)?;
    std::thread::sleep(Duration::from_millis(20));
    if wake {
        for _ in 0..3 {
            send_keepalive_burst(br, sink)?;
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    // Measure baseline live CAN RX rate for 400 ms before starting TX bursts
    br.drain_ready();
    let mut base_rx = 0u32;
    let mut base_ids = std::collections::BTreeSet::<u16>::new();
    let t_base = Instant::now();
    while t_base.elapsed() < Duration::from_millis(400) {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 3 {
                let id = u16::from_le_bytes([f.payload[0], f.payload[1]]);
                base_ids.insert(id);
                base_rx += 1;
            }
        }
    }
    let base_fps = (base_rx as f64) / t_base.elapsed().as_secs_f64().max(0.001);
    let ids_str = base_ids.iter().map(|id| format!("0x{id:03X}")).collect::<Vec<_>>().join(", ");
    sink(Event::Log(format!(
        "can-stress: baseline RX = {base_rx} frames in 400 ms ({base_fps:.0} fps), IDs=[{ids_str}]"
    )));
    ensure!(
        base_rx >= 20,
        "can-stress: expected live MK60 telemetry (>=20 frames / 400 ms), saw {base_rx}. Make sure MK60 is powered in normal app mode!"
    );

    if use_filter {
        br.can_filter(0x06C1, 0x07FF)?;
        std::thread::sleep(Duration::from_millis(10));
        br.drain_ready();
        sink(Event::Log("can-stress: enabled CMD_CAN_FILTER(0x06C1 / 0x07FF).".into()));
    }

    let t0 = Instant::now();
    let mut total_tx = 0u32;
    let mut total_rx = 0u32;
    let mut state_evts = Vec::<u8>::new();

    for b in 0..bursts {
        // Replicate exact SBL CAN LOAD_BUF TX burst shape:
        // 1 control frame on 0x6C0 + 64 bulk frames on 0x680..0x69F (2 ms pause after every 2nd frame,
        // with NO br.poll() during the 64-frame TX loop — exact same USB-CDC pressure as load_buf()).
        let req = [0x00u8, 0x07, 0x04, 0x00, 0x00, 0x00, 0x00, 0x02];
        br.can_tx(0x06C0, &req)?;
        total_tx += 1;
        std::thread::sleep(Duration::from_millis(2));

        let fill = match b & 3 {
            0 => 0x00u8,
            1 => 0xFFu8,
            2 => 0x55u8,
            _ => (b & 0xFF) as u8,
        };
        let frame = [fill; 8];
        for i in 0u16..64 {
            let slot = i & 0x1F;
            br.can_tx(0x0680 + slot, &frame)?;
            total_tx += 1;
            if (slot & 1) == 1 && i < 63 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        // Poll RX for 25 ms after each burst (mirrors waiting for LOAD_BUF CRC reply)
        let mut rx_burst = 0u32;
        let poll_end = Instant::now() + Duration::from_millis(25);
        while Instant::now() < poll_end {
            if let Some(f) = br.poll()? {
                if f.cmd == proto::EVT_CAN_RX {
                    rx_burst += 1;
                    total_rx += 1;
                }
            }
            if let Some(st) = br.take_can_state_event() {
                state_evts.push(st);
            }
        }

        // Check Gauge.S USB-CDC liveness every 10 bursts, or immediately if unfiltered RX dropped to 0!
        let suspect = !use_filter && rx_burst == 0;
        if suspect || (b + 1) % 10 == 0 || b + 1 == bursts {
            match br.ping() {
                Ok(Some(p)) => {
                    if suspect {
                        sink(Event::Log(format!(
                            "  Burst [{:3}/{bursts}]: rx_burst=0 (unfiltered!), but Gauge.S PING ALIVE (fw=0x{:04X}, reset={})",
                            b + 1, p.fw, crate::bridge::reset_reason_str(p.reset_reason)
                        )));
                    } else {
                        sink(Event::Log(format!(
                            "  Burst [{:3}/{bursts}]: tx={total_tx}, rx={total_rx} (last={rx_burst}), Gauge.S ALIVE, can_state_evts={state_evts:?}",
                            b + 1
                        )));
                    }
                }
                Ok(None) => {
                    br.can_close().ok();
                    anyhow::bail!(
                        "can-stress FAIL on burst {}/{bursts} (tx={total_tx}, rx_last={rx_burst}): Gauge.S PING timed out — USB-CDC IN endpoint WEDGED!",
                        b + 1
                    );
                }
                Err(e) => {
                    br.can_close().ok();
                    anyhow::bail!(
                        "can-stress FAIL on burst {}/{bursts} (tx={total_tx}, rx_last={rx_burst}): Gauge.S PING error ({e})",
                        b + 1
                    );
                }
            }
        }
    }

    // Clear filter and verify live MK60 RX still streams cleanly over USB-CDC
    if use_filter {
        br.can_filter(0, 0)?;
    }
    let mut post_rx = 0u32;
    let t_post = Instant::now();
    while t_post.elapsed() < Duration::from_millis(150) {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_CAN_RX {
                post_rx += 1;
            }
        }
    }
    let end_info = br.ping()?;
    br.can_close().ok();
    ensure!(
        post_rx >= 5 && end_info.is_some(),
        "can-stress post-check FAIL (post_rx={post_rx}, ping_ok={})",
        end_info.is_some()
    );
    sink(Event::Log(format!(
        "can-stress PASS: {bursts}/{bursts} bursts ({total_tx} TX frames) in {:.2}s | baseline={base_fps:.0} fps, rx_during={total_rx}, post_rx={post_rx}/150ms, can_state_evts={state_evts:?}, Gauge.S ALIVE!",
        t0.elapsed().as_secs_f32()
    )));
    Ok(())
}


/// Monitor CAN for `dur`, decoding the MK60's broadcast telemetry (wheel speeds,
/// steering, ASC1/DSC/speed). When `wake` is set, first send the keepalive burst so
/// a cold module starts talking (requires normal mode / active TX); otherwise listen
/// only. Emits a throttled decoded line per known id plus every frame as [`Event::Can`],
/// and finishes with a validation summary of which expected ids were seen. Returns the
/// sorted, de-duplicated set of ids observed.
pub fn can_monitor(
    br: &mut Bridge,
    dur: Duration,
    wake: bool,
    sink: Sink,
) -> Result<Vec<u16>> {
    br.can_open(!wake)?; // wake => normal (TX capable); else listen-only
    if wake {
        send_keepalive_burst(br, sink)?;
    }

    let mut ids: Vec<u16> = Vec::new();
    let mut last_log: std::collections::HashMap<u16, Instant> = std::collections::HashMap::new();
    let throttle = Duration::from_millis(250);
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_CAN_RX && f.payload.len() >= 3 {
                let id = (f.payload[0] as u16) | ((f.payload[1] as u16) << 8);
                let dlc = f.payload[2] as usize;
                let data = f.payload[3..(3 + dlc).min(f.payload.len())].to_vec();
                if !ids.contains(&id) {
                    ids.push(id);
                }
                sink(Event::Can { id, data: data.clone() });
                // Decoded, human-readable line - throttled per id so fast frames don't flood.
                if let Some(line) = mk60can::decode_line(id, &data) {
                    let now = Instant::now();
                    let due = last_log.get(&id).map_or(true, |t| now.duration_since(*t) >= throttle);
                    if due {
                        last_log.insert(id, now);
                        sink(Event::Log(format!("0x{id:03X}: {line}")));
                    }
                }
            }
        }
    }
    br.can_close().ok();
    ids.sort_unstable();
    ids.dedup();

    // Validation summary: did the MK60 broadcast what a healthy module should?
    let name = |id: u16| -> &'static str {
        match id {
            mk60can::ID_ASC1 => "speed and DSC",
            mk60can::ID_ASC2 => "wheel speeds",
            mk60can::ID_LWS1 => "steering",
            _ => "telemetry",
        }
    };
    let present: Vec<&str> = mk60can::EXPECTED.iter().filter(|id| ids.contains(id)).map(|id| name(*id)).collect();
    let missing: Vec<&str> = mk60can::EXPECTED.iter().filter(|id| !ids.contains(id)).map(|id| name(*id)).collect();
    let total = ids.len();
    let msg = if present.is_empty() {
        let hint = if wake {
            "Nothing received from the MK60. Check wiring and power to the unit."
        } else {
            "Nothing received from the MK60. Try the Wake button first."
        };
        format!("CAN: {total} IDs total. {hint}")
    } else if missing.is_empty() {
        format!("CAN: {total} IDs total. The MK60 is broadcasting all expected telemetry.")
    } else {
        format!(
            "CAN: {total} IDs total. The MK60 is broadcasting {}, but {} {} not.",
            present.join(", "),
            missing.join(" and "),
            if missing.len() == 1 { "is" } else { "are" }
        )
    };
    sink(Event::Log(msg));
    Ok(ids)
}



/// Collect K-line bytes (including our own echo) until a valid BMW-FAST response frame appears.
fn kline_response(br: &mut Bridge) -> Result<Vec<u8>> {
    kline_response_timeout(br, 300)
}

/// Like [`kline_response`] but with a caller-chosen timeout. The matrix sub-function sweeps use a short
/// one (the E46 answers `7F xx 12` within a few ms for an absent sub, so a long wait only hurts the rare
/// genuinely-silent sub) to keep a 256-entry sweep fast.
fn kline_response_timeout(br: &mut Bridge, ms: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if let Some(f) = br.poll()? {
            if f.cmd == proto::EVT_KLINE_RX {
                buf.extend_from_slice(&f.payload);
            }
        }
        if let Some(resp) = kwp::parse_response(&buf) {
            return Ok(resp);
        }
    }
    kwp::parse_response(&buf).ok_or_else(|| anyhow!("no K-line response (saw {:02X?})", buf))
}

#[cfg(test)]
mod tests {
    use super::{
        exec_finalize_p1, exec_frames, exec_stub, exec_write_frame, mcore_build_u32,
        mfg_build_frame, mfg_parse_reply, mmio_probe_stub, parse_hex_bytes, EXEC_CTRL, EXEC_MARK,
        REG_SCRATCH,
    };

    // Real bench capture (dump of 0x1BC36): echo of our 0xA4 'U' frame, then an 0xE5-marked 'r' reply that
    // must parse. Before the fix, the 0xE5 marker was unrecognized and this cost a relay re-entry.
    #[test]
    fn parse_reply_accepts_e5_marker() {
        let raw: Vec<u8> = vec![
            0x12, 0xA4, 0x55, 0x30, 0x30, 0x30, 0x31, 0x42, 0x43, 0x33, 0x36, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x33, 0x42, 0x4F, // echo
            0x28, 0xE5, 0x72, 0x36, 0xEE, 0xE8, 0x04, 0x64, 0xB7, 0xB7, 0x0D, 0x62, 0x7E, 0xF0, 0x03,
            0xA7, 0x1D, 0xAE, 0x2D, 0xB7, 0x0D, 0xBE, 0x1D, 0x12, 0xDE, 0x1C, 0xCE, 0x12, 0xE2, 0xFF,
            0xCE, 0xB2, 0x0E, 0xF0, 0x08, 0x12, 0xD2, 0x1C, 0xC2, 0xA7, 0x02, 0x3D, // 0xE5 reply
        ];
        // Reconstruct the exact echo frame we sent for 0x1BC36 x59.
        let mut payload = vec![0xA4u8, b'U'];
        payload.extend_from_slice(b"0001BC36");
        payload.extend_from_slice(b"0000003B");
        let echo = mfg_build_frame(&payload);
        let (tag, data) = mfg_parse_reply(&raw, &echo).expect("E5 reply must parse");
        assert_eq!(tag, 0x72); // 'r' read
        assert_eq!(data.len(), 38); // len 0x28 - marker - tag
        assert_eq!(data[0], 0x36);
        assert_eq!(*data.last().unwrap(), 0x02);
    }

    // The classic 0xE4 marker must still parse.
    #[test]
    fn parse_reply_accepts_e4_marker() {
        // [len=04][E4][tag='r'][AA BB][sum]; sum = (04+E4+72+AA+BB)&FF
        let body = [0x04u8, 0xE4, 0x72, 0xAA, 0xBB];
        let sum = body.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        let mut raw = body.to_vec();
        raw.push(sum);
        let (tag, data) = mfg_parse_reply(&raw, &[]).expect("E4 reply must parse");
        assert_eq!(tag, 0x72);
        assert_eq!(data, vec![0xAA, 0xBB]);
    }

    #[test]
    fn hex_bytes_forms() {
        assert_eq!(parse_hex_bytes("AAF18C").unwrap(), vec![0xAA, 0xF1, 0x8C]);
        assert_eq!(parse_hex_bytes("AA F1 8C").unwrap(), vec![0xAA, 0xF1, 0x8C]);
        assert_eq!(parse_hex_bytes("0xAAF18C").unwrap(), vec![0xAA, 0xF1, 0x8C]);
        assert!(parse_hex_bytes("AAF").is_err()); // odd
        assert!(parse_hex_bytes("").is_err()); // empty
    }

    #[test]
    fn mmio_probe_build_and_stub() {
        // General 32-bit address builder: 0xFF8032 (the known-good UART reg).
        // bytes FF 80 32: load FF (movi 0x7F, bseti 7); lsli 8; load 80 (movi 0, bseti 7), or; lsli 8; or 0x32.
        let a = mcore_build_u32(4, 6, 0x00FF_8032);
        // movi r4,0x7F=0x67F4 ; bseti r4,7=0x3474 ; lsli r4,8=0x3C84 ; movi r6,0=0x6006 ; bseti r6,7=0x3476 ;
        // or r4,r6=0x1E64 ; lsli r4,8=0x3C84 ; movi r6,0x32=0x6326 ; or r4,r6=0x1E64
        assert_eq!(a, vec![0x67, 0xF4, 0x34, 0x74, 0x3C, 0x84, 0x60, 0x06, 0x34, 0x76, 0x1E, 0x64, 0x3C, 0x84, 0x63, 0x26, 0x1E, 0x64]);
        // a simple address exercising the no-high-bit path: 0x00401400.
        let b = mcore_build_u32(4, 6, 0x0040_1400);
        // bytes 40 14 00: movi r4,0x40 (0x6404) ; lsli r4,8 ; movi r6,0x14 ; or r4,r6 ; lsli r4,8
        assert_eq!(b, vec![0x64, 0x04, 0x3C, 0x84, 0x61, 0x46, 0x1E, 0x64, 0x3C, 0x84]);

        // The probe stub: scratch build, sentinel 0x55, zero +1..+8, address build, ld/st, sentinel 0x66, jmp.
        // halfword (default, 2) -> ld.h r3,(r4,0) ; st.h r3,(r5,2hw=+4).
        let stub = mmio_probe_stub(0x00FF_8032, 2);
        assert_eq!(REG_SCRATCH, 0x0040_1400);
        assert_eq!(&stub[..12], &[0x33, 0x65, 0x61, 0x46, 0x3C, 0x86, 0x1E, 0x65, 0x65, 0x53, 0xB3, 0x05]);
        // the 12-byte zeroing block: movi r3,0 ; st.b +1/+2/+3 ; st.w +4..+7 ; st.b +8.
        assert_eq!(&stub[12..24], &[0x60, 0x03, 0xB3, 0x15, 0xB3, 0x25, 0xB3, 0x35, 0x93, 0x15, 0xB3, 0x85]);
        // after the 18-byte address build (24 + 18 = 42): ld.h ; st.h.
        assert_eq!(&stub[42..46], &[0xC3, 0x04, 0xD3, 0x25]);
        assert_eq!(&stub[46..52], &[0x66, 0x63, 0xB3, 0x85, 0x00, 0xCF]);
        // word (4) -> ld.w/st.w ; byte (1) -> ld.b/st.b.
        assert_eq!(&mmio_probe_stub(0x00FF_8032, 4)[42..46], &[0x83, 0x04, 0x93, 0x15]);
        assert_eq!(&mmio_probe_stub(0x00FF_8032, 1)[42..46], &[0xA3, 0x04, 0xB3, 0x45]);
    }

    // The RAM code-exec path (exec_stub + exec_frames) that the kept mmio-read/sweep stubs reuse: lock down
    // the stub bytes, the K/L/K/O descriptor framing, and the pre-clear write so a drift in either is caught.
    #[test]
    fn mfg_exec_layout() {
        // descriptor base: control byte sits at descriptor-3 (EXEC_CTRL). Scoped to the test since only the
        // framing layout, not the running code, references the descriptor address directly.
        const EXEC_DESC: u32 = 0x0040_11AA;

        let stub = exec_stub();
        // Stub: bgeni r4,0x16 / movi r5,0x14 / lsli r5,0x8 / or r4,r5 / movi r3,0x5A / st.b r3,(r4,0) / jmp r15
        assert_eq!(stub, vec![0x33, 0x64, 0x61, 0x45, 0x3C, 0x85, 0x1E, 0x54, 0x65, 0xA3, 0xB3, 0x04, 0x00, 0xCF]);
        assert_eq!(stub.len(), 14);
        // marker goes to absolute scratch (M1-proven writable), well clear of the stub bytes at desc+6.
        assert_eq!(EXEC_MARK, 0x0040_1400);
        assert!((0x0040_0000..=0x0040_17FF).contains(&EXEC_MARK)); // valid on-chip SRAM
        assert!(EXEC_MARK > EXEC_DESC + 0x20); // far above the staged stub (desc+6..+0x13)
        // control byte sits at descriptor-3.
        assert_eq!(EXEC_CTRL, EXEC_DESC - 3);
        assert_eq!((EXEC_CTRL, EXEC_DESC), (0x0040_11A7, 0x0040_11AA));
        // finalize P1 = (sum16(stub) << 16) | (len+2): sum = 0x04FE, len 14 -> declared 0x10.
        assert_eq!(exec_finalize_p1(&stub), 0x04FE_0010);

        // the frames: K-init / L-append(s) / K-finalize / O-exec.
        let (k_init, l_frames, k_final, o_exec) = exec_frames(&stub);
        // K-init: A6 'K' "00000000" "10020000"
        assert_eq!(k_init, mfg_build_frame(b"\xA6K0000000010020000"));
        // 14-byte stub fits in one L frame: A6 'L' 00 00 + stub (raw)
        assert_eq!(l_frames.len(), 1);
        let mut want_l = vec![0xA6u8, b'L', 0x00, 0x00];
        want_l.extend_from_slice(&stub);
        assert_eq!(l_frames[0], mfg_build_frame(&want_l));
        // K-finalize: A6 'K' "04FE0010" "00000000"
        assert_eq!(k_final, mfg_build_frame(b"\xA6K04FE001000000000"));
        // O-exec: A6 'O'
        assert_eq!(o_exec, mfg_build_frame(&[0xA6u8, b'O']));

        // frame integrity: [len][payload][sum], sum = (len + payload) & 0xFF. No frame oversized.
        for f in std::iter::once(&k_init).chain(l_frames.iter()).chain([&k_final, &o_exec]) {
            let len = f[0] as usize;
            assert_eq!(f.len(), len + 2);
            assert!(f.len() <= 44, "frame must stay small enough for the module");
            let sum = f[1..=len].iter().fold(len as u8, |a, &b| a.wrapping_add(b));
            assert_eq!(*f.last().unwrap(), sum);
        }
        // the pre-clear write is a 0xA5 'T' to absolute scratch, inside SRAM.
        let w = exec_write_frame(EXEC_MARK, &[0x00]);
        assert_eq!(w, mfg_build_frame(b"\xA5T00401400\x00"));
    }

    #[test]
    fn can_dump_asm_assembles_and_fits() {
        let code = crate::masm::assemble(super::CAN_DUMP_ASM).expect("CAN_DUMP_ASM must assemble");
        assert!(code.len() <= 200, "CAN_DUMP_ASM grew unexpectedly: {} B", code.len());
        assert_eq!(&code[code.len() - 2..], &[0x00, 0xCF]); // ends in jmp r15
        let mut combined = mcore_build_u32(5, 6, super::MBOX_ADDR);
        combined.extend_from_slice(&code);
        // Fits comfortably inside 820.3's 312-byte code room (desc=0x4011AA -> 0x4012E8)
        assert!(combined.len() <= 312, "combined stub {} B exceeds 820.3 limit", combined.len());

        let par = crate::masm::assemble(super::PARITY_READ_ASM).expect("PARITY_READ_ASM must assemble");
        assert_eq!(&par[par.len() - 2..], &[0x00, 0xCF]);
        assert!(par.len() + 14 <= 312, "PARITY_READ_ASM {} B exceeds 820.3 limit", par.len());

        let clr = crate::masm::assemble(super::PARITY_CLEAR_ASM).expect("PARITY_CLEAR_ASM must assemble");
        assert_eq!(&clr[clr.len() - 2..], &[0x00, 0xCF]);
        assert!(clr.len() + 14 <= 312, "PARITY_CLEAR_ASM {} B exceeds 820.3 limit", clr.len());

        let stm = crate::masm::assemble(super::CAN_STREAM_ASM).expect("CAN_STREAM_ASM must assemble");
        assert_eq!(&stm[stm.len() - 2..], &[0x00, 0xCF]);
        assert!(stm.len() <= super::CAN_STREAM_LOAD_MAX, "CAN_STREAM_ASM {} B exceeds {} B CAN load window", stm.len(), super::CAN_STREAM_LOAD_MAX);

        let ldr = crate::masm::assemble(super::CAN_LOADER_ASM).expect("CAN_LOADER_ASM must assemble");
        assert_eq!(&ldr[ldr.len() - 2..], &[0x00, 0xCF]);
        assert!(ldr.len() + 14 <= 312, "CAN_LOADER_ASM {} B (+14 B) exceeds 820.3 312 B limit", ldr.len());

        let jmp = crate::masm::assemble(super::CAN_VERIFY_JUMP_ASM).expect("CAN_VERIFY_JUMP_ASM must assemble");
        assert_eq!(&jmp[jmp.len() - 2..], &[0x00, 0xCF]);
        assert!(jmp.len() + 14 <= 80, "CAN_VERIFY_JUMP_ASM {} B unexpectedly large", jmp.len());

        let ffs = crate::masm::assemble(super::FF_SCAN_ASM).expect("FF_SCAN_ASM must assemble");
        assert_eq!(&ffs[ffs.len() - 2..], &[0x00, 0xCF]);
        assert!(ffs.len() + 14 <= 64, "FF_SCAN_ASM {} B unexpectedly large", ffs.len());

        let det = crate::masm::assemble(super::TOUCAN_DETECT_ASM).expect("TOUCAN_DETECT_ASM must assemble");
        assert_eq!(&det[det.len() - 2..], &[0x00, 0xCF]);
        assert!(det.len() + 14 <= 144, "TOUCAN_DETECT_ASM {} B unexpectedly large", det.len());

        // Verify TouCAN channel selection including dual-CAN on-car (817.3: PT-CAN A halted while
        // Sensor-CAN B stays running) and single-CAN TouCAN B (862.3: timing A == 0).
        assert_eq!(super::select_toucan_channel(0x4000, 0xFFFF, 0x0336, 0x0000), (super::ToucanChannel::A, false));
        assert_eq!(super::select_toucan_channel(0x5900, 0x4000, 0x0336, 0x0336), (super::ToucanChannel::A, true));
        assert_eq!(super::select_toucan_channel(0x5900, 0x5900, 0x0336, 0x0336), (super::ToucanChannel::A, true));
        assert_eq!(super::select_toucan_channel(0x5900, 0x4000, 0x0000, 0x0336), (super::ToucanChannel::B, false));
        assert_eq!(super::select_toucan_channel(0x5900, 0x5900, 0x0000, 0x0336), (super::ToucanChannel::B, true));
        assert_eq!(super::select_toucan_channel(0x5900, 0x5900, 0x0336, 0x0000), (super::ToucanChannel::A, true));
        assert_eq!(super::select_toucan_channel(0x5900, 0x5900, 0x0000, 0x0000), (super::ToucanChannel::A, true));
        assert_eq!(super::select_toucan_channel(0x5900, 0xFFFF, 0x0000, 0xFFFF), (super::ToucanChannel::A, true));

        // Verify TouCAN B retargeting assembles cleanly with identical lengths for all 4 CAN stubs.
        for (name, src, expected_len) in [
            ("CAN_DUMP_ASM", super::CAN_DUMP_ASM, code.len()),
            ("PARITY_CLEAR_ASM", super::PARITY_CLEAR_ASM, clr.len()),
            ("CAN_STREAM_ASM", super::CAN_STREAM_ASM, stm.len()),
            ("CAN_LOADER_ASM", super::CAN_LOADER_ASM, ldr.len()),
        ] {
            let b_src = super::ToucanChannel::B.retarget_asm(src);
            assert_ne!(b_src, src, "{name} missing bmaski r7, 24 TouCAN anchor");
            let b_code = crate::masm::assemble(&b_src).unwrap_or_else(|e| panic!("{name} TouCAN B: {e}"));
            assert_eq!(b_code.len(), expected_len, "{name} TouCAN B length mismatch");
            assert_eq!(&b_code[b_code.len() - 2..], &[0x00, 0xCF]);
        }
    }

    #[test]
    fn fw_update_alert_version_logic() {
        assert!(crate::proto::EXPECTED_FW_VER >= 0x0016);
        assert!(super::fw_update_alert_needed(0x0015, 0x0016, None));
        assert!(!super::fw_update_alert_needed(0x0016, 0x0016, None));
        assert!(!super::fw_update_alert_needed(0x0017, 0x0016, None));
        // Dismissed for 0x0016 silences 0x0016, but a future 0x0017 re-alerts automatically.
        assert!(!super::fw_update_alert_needed(0x0015, 0x0016, Some(0x0016)));
        assert!(super::fw_update_alert_needed(0x0015, 0x0017, Some(0x0016)));
    }

    #[test]
    fn sram_4k_and_6k_layouts() {
        let l4 = super::SramLayout::sram_4k();
        assert!(!l4.is_6k);
        assert_eq!(l4.sram_end, 0x0040_1000);
        assert!(l4.disc_scratch < l4.sram_end && l4.exec_mark < l4.sram_end);
        assert!(l4.buf_end - l4.mbox_start >= 256, "4 KB DATA buffer must hold max u8 COUNT");
        assert_eq!(l4.mbox_addr + super::MBOX_HDR, l4.mbox_start);
        assert_eq!(l4.can_vbr_addr & 0x3FF, 0, "4 KB VBR must be 1 KB aligned");
        assert!(l4.can_stream_load_addr + l4.can_stream_load_max as u32 <= l4.mbox_addr);
        assert!(l4.can_user_load_addr + l4.can_user_load_max as u32 <= l4.mbox_addr);
        let vj4 = crate::masm::assemble(&l4.retarget_verify_jump_asm()).expect("4 KB CAN_VERIFY_JUMP_ASM");
        assert_eq!(&vj4[vj4.len() - 2..], &[0x00, 0xCF]);
        let st4 = crate::masm::assemble(&l4.retarget_stream_asm(super::ToucanChannel::B, 5)).expect("4 KB TouCAN B CAN_STREAM_ASM");
        let st4_car = crate::masm::assemble(&l4.retarget_stream_asm(super::ToucanChannel::B, 4)).expect("4 KB on-car CAN_STREAM_ASM");
        assert_eq!(st4.len(), st4_car.len());
        assert_ne!(st4, st4_car, "max_slot=4 must patch cmplti r1, 5 -> cmplti r1, 4");
        assert!(st4.len() <= l4.can_stream_load_max);
        assert_eq!(&st4[st4.len() - 2..], &[0x00, 0xCF]);
        assert_eq!(&super::exec_stub_at(l4.exec_mark)[super::exec_stub_at(l4.exec_mark).len() - 2..], &[0x00, 0xCF]);
        assert_eq!(&super::discovery_stub_at(l4.disc_scratch)[super::discovery_stub_at(l4.disc_scratch).len() - 2..], &[0x00, 0xCF]);

        let l6 = super::SramLayout::sram_6k(false);
        assert!(l6.is_6k);
        assert_eq!(l6.mbox_addr, super::MBOX_ADDR);
        assert_eq!(l6.disc_scratch, super::DISC_SCRATCH);
        assert_eq!(l6.exec_mark, super::EXEC_MARK);

        // Verify zero-overflow upper-SRAM slot alignment and non-overlap for every internal stub.
        let ldr_len = crate::masm::assemble(super::CAN_LOADER_ASM).unwrap().len() as u32;
        let clr_len = crate::masm::assemble(super::PARITY_CLEAR_ASM).unwrap().len() as u32;
        let det_len = crate::masm::assemble(super::TOUCAN_DETECT_ASM).unwrap().len() as u32;
        let dmp_len = crate::masm::assemble(super::CAN_DUMP_ASM).unwrap().len() as u32;
        let stm_len = crate::masm::assemble(super::CAN_STREAM_ASM).unwrap().len() as u32;
        let vj_len = crate::masm::assemble(super::CAN_VERIFY_JUMP_ASM).unwrap().len() as u32;

        for (name, l) in [("6KB", l6), ("4KB", l4)] {
            let prol = mcore_build_u32(5, 6, l.mbox_addr).len() as u32;
            assert_eq!(l.helper_stage_addr % 4, 0, "{name} helper_stage_addr unaligned");
            assert_eq!(l.can_loader_addr % 4, 0, "{name} can_loader_addr unaligned");
            assert_eq!(l.can_stream_load_addr % 4, 0, "{name} can_stream_load_addr unaligned");
            assert_eq!(l.can_user_load_addr % 4, 0, "{name} can_user_load_addr unaligned");
            // Helper stubs must stay clear of MBOX+0x00..0x23 and stay below VBR (6K) or HDR (4K).
            assert!(l.helper_stage_addr >= l.mbox_addr + 0x24, "{name} helper overlaps MBOX+0x23");
            let max_helper = clr_len.max(det_len).max(dmp_len) + prol;
            if l.is_6k {
                assert!(l.helper_stage_addr + max_helper <= l.can_vbr_addr, "{name} helper overflows into VBR");
                assert!(l.can_loader_addr + ldr_len + prol <= l.can_user_load_addr, "{name} loader overlaps user_load");
                assert!(l.can_loader_addr + ldr_len + prol <= l.can_stream_load_addr, "{name} loader overlaps stream_load");
                assert!(l.can_stream_load_addr + stm_len + prol <= l.can_verify_jump_addr_for(l.can_stream_load_addr, stm_len));
                assert!(l.can_verify_jump_addr_for(l.can_stream_load_addr, stm_len) + vj_len + prol <= l.can_verify_hdr_addr);
                assert!(l.can_user_load_addr + l.can_user_load_max as u32 <= l.can_verify_hdr_addr);
                assert!(l.can_verify_jump_addr_for(l.can_user_load_addr, 704) + vj_len + prol <= l.can_user_load_addr);
            } else {
                assert!(l.helper_stage_addr + max_helper <= l.can_verify_hdr_addr, "{name} helper overflows HDR");
                assert!(l.can_loader_addr + ldr_len + prol <= l.can_verify_hdr_addr, "{name} loader overflows HDR");
                assert!(l.can_stream_load_addr + stm_len + prol <= l.mbox_addr, "{name} stream overflows MBOX");
                assert!(l.can_verify_jump_addr_for(l.can_stream_load_addr, stm_len) + vj_len + prol <= l.can_verify_hdr_addr);
                assert!(l.can_verify_jump_addr_for(l.can_user_load_addr, 648) + vj_len + prol <= l.can_verify_hdr_addr);
            }
        }

        // Verify exec_jump_frames produces exact 2-byte L offset + K-finalize P1 (zero bytes past desc+5).
        let (_ki, l_off, kf, _oe) = super::exec_jump_frames(0x0040_1172, 0x0040_1310);
        // offset = 0x401310 - 0x401178 = 0x0198; sum = 0x01 + 0x98 = 0x99; P1 = 0x00990002
        assert_eq!(&l_off[1..5], &[0xA6, b'L', 0x01, 0x98]);
        assert_eq!(&kf[3..11], b"00990002");

        // Verify mfg_reply_is_ack accepts MK60's 1-byte marker-only 0xA5 ACK ([01 E4 E5] / [01 E5 E6]).
        let req = super::exec_write_block(0x0040_0C00, &[0x11, 0x22, 0x33, 0x44]);
        let mut rx_e4 = req.clone();
        rx_e4.extend_from_slice(&[0x01, 0xE4, 0xE5]);
        assert!(super::mfg_reply_is_ack(&rx_e4, &req));
        let mut rx_e5 = req.clone();
        rx_e5.extend_from_slice(&[0x01, 0xE5, 0xE6]);
        assert!(super::mfg_reply_is_ack(&rx_e5, &req));
        let mut rx_bad = req.clone();
        rx_bad.extend_from_slice(&[0x01, 0xE4, 0x00]);
        assert!(!super::mfg_reply_is_ack(&rx_bad, &req));

        // Verify mfg_echo_reply_complete handles 1-byte ACKs and does NOT false-trigger on
        // `[01 E4 E5]` appearing inside an incomplete multi-byte 0xA4 'U' read reply.
        assert!(super::mfg_echo_reply_complete(&rx_e4, &req));
        assert!(!super::mfg_echo_reply_complete(&rx_bad, &req));
        let mut partial_read = req.clone();
        partial_read.extend_from_slice(&[0x22, 0xE4, 0x72, 0x01, 0xE4, 0xE5]); // len=34, only 6 B arrived
        assert!(!super::mfg_echo_reply_complete(&partial_read, &req));

        // Verify mfg baud ladder & sel mapping.
        assert_eq!(super::mfg_sel_post_baud(b'6', 4800), 109_375);
        assert_eq!(super::mfg_sel_post_baud(b'5', 4800), 57_600);
        assert_eq!(super::mfg_sel_post_baud(b'4', 4800), 38_400);
        assert_eq!(super::mfg_sel_post_baud(b'3', 4800), 19_200);
        assert_eq!(super::mfg_sel_post_baud(b'1', 4800), 9_600);
        assert_eq!(super::mfg_sel_post_baud(b'0', 4800), 4_800);
        assert_eq!(super::mfg_baud_candidates(b'4', 4800, false), vec![(b'4', 38_400)]);
        super::LAST_GOOD_MFG_BAUD.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            super::mfg_baud_candidates(b'0', 4800, false),
            vec![(b'6', 109_375), (b'5', 57_600), (b'4', 38_400), (b'3', 19_200), (b'1', 9_600), (b'0', 4_800)]
        );
        assert_eq!(
            super::mfg_baud_candidates(b'0', 4800, true),
            vec![(b'5', 57_600), (b'4', 38_400), (b'3', 19_200), (b'1', 9_600), (b'0', 4_800)]
        );

        // Verify 817.3 Custom Mode EEPROM Block 13 (0x174..0x177) encode/decode & checksum checks.
        let virgin = super::decode_custom_nvm([0x00, 0x00, 0x00, 0x00]);
        assert!(!virgin.valid);
        assert_eq!(virgin.mode, super::CustomMode::Stock);
        assert_eq!(virgin.saved_mode, 1);
        for m in super::CustomMode::ALL {
            for saved in [0u8, 1, 4] {
                let enc = super::encode_custom_nvm(m, saved);
                assert_eq!(enc[0], 0x46);
                let dec = super::decode_custom_nvm(enc);
                assert!(dec.valid);
                assert_eq!(dec.mode, m);
                assert_eq!(dec.saved_mode, saved);
                // Flipping checksum bit must invalidate record -> safe fallback to Stock.
                let mut bad = enc;
                bad[3] ^= 1;
                let dec_bad = super::decode_custom_nvm(bad);
                assert!(!dec_bad.valid);
                assert_eq!(dec_bad.mode, super::CustomMode::Stock);
            }
        }
    }
}
