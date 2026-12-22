//! Platform-specific FTDI latency-timer helpers for K+DCAN cables.
//!
//! The default FTDI VCP latency timer is 16 ms, which makes the K+DCAN cable knock miss the
//! MK60's ~130 ms OEM manufacturing entry window. On macOS we drop it to 1 ms via a no-claim
//! libusb EP0 control transfer after the serial port is configured; on Windows we read the
//! registry `LatencyTimer` value so we can warn when it is not set to 1 ms.

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{anyhow, bail, Result};
    use rusb::{DeviceHandle, GlobalContext};
    use std::time::Duration;

    const FTDI_VID: u16 = 0x0403;
    const REQTYPE_OUT: u8 = 0x40;
    const SIO_SET_LATENCY: u8 = 0x09; // value = latency in ms (default 16)
    const FTDI_INDEX: u16 = 1; // INTERFACE_A (single-channel control requests, per libftdi)

    type Handle = DeviceHandle<GlobalContext>;

    fn ctrl(h: &Handle, req: u8, value: u16, index: u16) -> Result<()> {
        h.write_control(REQTYPE_OUT, req, value, index, &[], Duration::from_millis(500))
            .map(|_| ())
            .map_err(|e| anyhow!("FTDI control 0x{req:02X} (val 0x{value:04X}) failed: {e}"))
    }

    fn open_ftdi(log: &mut dyn FnMut(String)) -> Result<(Handle, u16)> {
        let list = rusb::devices().map_err(|e| anyhow!("USB enumerate failed: {e}"))?;
        for d in list.iter() {
            if let Ok(desc) = d.device_descriptor() {
                if desc.vendor_id() == FTDI_VID {
                    let pid = desc.product_id();
                    let h = d
                        .open()
                        .map_err(|e| anyhow!("found FTDI 0403:{pid:04X} but open failed: {e}"))?;
                    log(format!("Opened FTDI 0403:{pid:04X}."));
                    return Ok((h, pid));
                }
            }
        }
        bail!("no FTDI device (VID 0403) on USB - plug in the K+DCAN cable.")
    }

    /// Set the FTDI latency timer with a control transfer to EP0 WITHOUT claiming an interface.
    /// Claiming fails on macOS (the Apple driver owns the interface), but a device-level control
    /// request still goes through while the normal serial driver keeps the port, letting us drop
    /// the latency timer under the VCP driver's feet. Call AFTER the serial port is open+configured.
    pub fn set_latency_no_claim(latency_ms: u8, log: &mut dyn FnMut(String)) -> Result<()> {
        let (h, pid) = open_ftdi(log)?;
        ctrl(&h, SIO_SET_LATENCY, latency_ms as u16, FTDI_INDEX).map_err(|e| {
            anyhow!(
                "{e}\n  EP0 control transfer refused too (0403:{pid:04X}) - macOS won't let us touch the device \
                 while the Apple driver owns it. The latency timer can't be changed on macOS this way."
            )
        })?;
        log(format!("Set FTDI 0403:{pid:04X} latency timer = {latency_ms} ms via EP0 (no claim) - accepted."));
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub use macos::set_latency_no_claim;

/// On Windows, read the FTDI VCP driver's latency timer (in ms) for COM port `port` straight from the
/// registry - no need to open or claim the device, so it works while the port is in use. The value lives at
/// `HKLM\SYSTEM\CurrentControlSet\Enum\FTDIBUS\<instance>\<n>\Device Parameters` as `LatencyTimer` (a DWORD),
/// in the same key whose `PortName` names the COM port; we walk the FTDIBUS subtree to find the one matching
/// `port`. Returns `None` if `port` isn't an FTDI VCP port or the key can't be read. The default the driver
/// ships is 16 ms, which is too slow for the cable knock (we want 1 ms). Non-Windows always returns `None` -
/// the latency is handled elsewhere there (the EP0 trick on macOS, sysfs on Linux).
#[cfg(windows)]
pub fn latency_timer_for_port(port: &str) -> Option<u8> {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;
    // Normalize to how Windows stores it ("COM3"); strip any \\.\ prefix used to open COM10+.
    let want = port.trim().trim_start_matches(r"\\.\").to_ascii_uppercase();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let ftdibus = hklm
        .open_subkey_with_flags(r"SYSTEM\CurrentControlSet\Enum\FTDIBUS", KEY_READ)
        .ok()?;
    for inst in ftdibus.enum_keys().flatten() {
        let Ok(inst_key) = ftdibus.open_subkey_with_flags(&inst, KEY_READ) else {
            continue;
        };
        for sub in inst_key.enum_keys().flatten() {
            let Ok(dp) = inst_key.open_subkey_with_flags(format!(r"{sub}\Device Parameters"), KEY_READ) else {
                continue;
            };
            let Ok(pn) = dp.get_value::<String, _>("PortName") else {
                continue;
            };
            if pn.trim().to_ascii_uppercase() == want {
                let lt: u32 = dp.get_value("LatencyTimer").unwrap_or(16);
                return Some(lt.min(255) as u8);
            }
        }
    }
    None
}

/// Non-Windows stub: latency is handled by the EP0 trick (macOS) or sysfs (Linux), not the registry.
#[cfg(not(windows))]
pub fn latency_timer_for_port(_port: &str) -> Option<u8> {
    None
}
