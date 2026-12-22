# Vendor Hardware Reference Manuals

> **Important:** The E46 / R50 MK60 ABS/DSC MCU uses Motorola's **CMFR** (CDR MoneT Flash EEPROM)
> flash controller at `0x00EFFA00`/`0x00EFFA20` (main) and `0x00EFFB00`/`0x00EFFB20` (parity),
> **not** the SGFM flash controller documented in `MMC2114D_Rev1_Apr2002.pdf`. See
> [`docs/mk60-bootloader-design.md`](../mk60-bootloader-design.md) for the verified hardware ground
> truth.

| Document | Scope & Relevance to E46/R50 MK60 | Location |
|---|---|---|
| **Motorola MMC2107 Reference Manual** (`MMC2107/D`, §9.8.4.3 / §9.8.5.3) | **Authoritative CMFR flash manual** for the M·CORE CMFR controller (`CMFRMCR`, `CMFRCTL`, `CMFRBAH`/`CMFRBAL`, `SIE` shadow rows, `EPEE` hardware gate, 32 KB blocks, 64 B page buffers). | External (not committed due to size) |
| **Motorola MPC555 / MPC556 User's Manual** (`MPC555UM`, §19.2.2.4 / §19.6.3) | Same CDR MoneT **CMFR** silicon block — authoritative HV erase/program pulse timing, margin-read (`MRE`/`MRV`), and shadow-row rules. | External (17 MB; not committed) |
| **Motorola MMC2114 Data Sheet** (`MMC2114D_Rev1_Apr2002.pdf`) | M·CORE core, OnCE/JTAG debug background, and **SGFM** flash (which is **NOT** the flash controller in the E46/R50 MK60). Retained here for M·CORE/OnCE reference only. | Committed in this directory |
| **Freescale AN2220** | M·CORE / CMFR flash programming notes. | External (not committed) |
