//! e46-mk60-tool-core - reusable E46 MK60 Tool logic, shared by the CLI (`host`) and the GUI.
//!
//! All transport and protocol logic lives here: Gauge.S & K+DCAN serial bridge, KWP2000 over
//! K-line, CAN telemetry, OEM mfg, M-CORE assembler (`masm`), Layer 1 SRAM SBL (`sbl`), and
//! Layer 2 Recovery Bootloader + MISR fixer (`rbl`). No CLI parsing or UI — callers supply their
//! own front end. OS-agnostic; the only platform surface is serial + FTDI latency helpers.

pub mod bridge;
pub mod ftdi;
pub mod kwp;
pub mod masm;
pub mod mk60can;
pub mod ops;
pub mod proto;
pub mod rbl;
pub mod sbl;
