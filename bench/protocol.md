# Bench dongle serial protocol

The contract between the PC app (`bench/core/src/proto.rs`) and the Gauge.S firmware
(`bench/firmware/src/protocol.h`). The dongle stays **dumb** (except for timing-critical on-device
helpers like `KLINE_KNOCK` and 12V relay brownout protection): it moves raw CAN frames, raw K-line
bytes, raw SPI transactions, and relay/ADC readings. All protocol intelligence (KWP2000, OEM mfg,
Recovery Bootloader, dump/flash loops) lives on the PC so the host stays pure-serial and OS-agnostic.

Transport: USB-serial (V5 native USB-CDC, or V4 via FTDI on UART0). 8N1, 921600 baud (configurable).

## Packet framing
Both directions use the same frame:

```
 off  size  field
  0    1    SYNC   = 0x55
  1    1    CMD
  2    2    LEN    payload length, little-endian
  4   LEN   PAYLOAD
 4+L   2    CRC16  CRC-16/CCITT-FALSE over CMD..PAYLOAD (poly 0x1021, init 0xFFFF), little-endian
```

Resync rule: on CRC mismatch or desync, scan forward for the next `0x55` and re-attempt. USB-CDC is
reliable; the sync+CRC is cheap insurance against a dropped byte on the V4 UART path.

All multi-byte integers little-endian unless noted. CAN ids are 11-bit, sent as u16.

## Host → dongle commands
| CMD  | Name          | Payload                              | Notes |
|------|---------------|--------------------------------------|-------|
| 0x01 | PING          | —                                    | → INFO |
| 0x10 | CAN_OPEN      | bitrate u8 (0=500k), mode u8 (0=normal,1=listen-only) | start TWAI (resets CAN_FILTER to accept-all) |
| 0x11 | CAN_CLOSE     | —                                    | |
| 0x12 | CAN_FILTER    | id u16, mask u16                     | match `(rx.id & mask) == (id & mask)` on-device before USB-CDC (FW >= 0x0019; mask 0 = accept-all, preserved across `CAN_RESET`) |
| 0x13 | CAN_TX        | id u16, dlc u8, data[dlc]            | one raw frame, normal CAN TX with auto arbitration retry + 50 ms no-ACK TEC>=96 stall guard (FW >= 0x0018) |
| 0x14 | CAN_RESET     | —                                    | on-demand TWAI driver stop/re-init (preserves active `CAN_FILTER`) |
| 0x20 | KLINE_OPEN    | baud u32, fmt u8 (optional)          | opens the K-line UART; fmt 0=8E1 (default, omitted byte), 1=8N1, 2=8O1 |
| 0x21 | KLINE_CLOSE   | —                                    | |
| 0x22 | KLINE_TX      | bytes[]                              | raw bytes on K-line; PC builds KWP / mfg / RBL frames |
| 0x23 | KLINE_CFG     | p1 u16, p4 u16, echo_suppress u8     | inter-byte timing (ms); echo handling (fw stub) |
| 0x24 | KLINE_RESET   | —                                    | hard re-init of K-line UART (clears RX desync) |
| 0x25 | KLINE_FASTINIT| —                                    | ISO-14230 25 ms low / 25 ms high fast-init pulse on K-line |
| 0x26 | KLINE_KNOCK   | sel u8, gap_ms u8 (opt=18), sel_reps u8 (opt=1) | performs the OEM mfg `@ 01 02 <sel>` knock with precise on-device timing. FW >= 0x0015 |
| 0x30 | SPI_OPEN      | half_us u8 (optional, 0=default)     | init bit-bang SPI master (V5 pins); mode 0, MSB-first, CS idle-high. FW >= 0x000C |
| 0x31 | SPI_XFER      | bytes[]                              | one CS-framed transaction: clock bytes out on MOSI, sample MISO. → SPI_RX. FW >= 0x000C |
| 0x40 | RELAY_SET     | state u8 (1=on, 0=off)               | drive the EE (GPIO3) MOSFET gate: 1 = sink relay IN -> ignition energised. FW >= 0x0012 |
| 0x41 | ADC_READ      | —                                    | sample the A5 (GPIO1) ignition-feedback divider → ADC. FW >= 0x0012 |
| 0x42 | 12_V_IN_READ  | —                                    | sample the main-connector 12V input (ANALOG_0) → 12_V_IN. FW >= 0x0013 |

## Dongle → host events
| CMD  | Name       | Payload                                   | Notes |
|------|------------|-------------------------------------------|-------|
| 0x81 | INFO       | fw_ver u16, board u8 (4/5), caps u8, reset_reason u8 | reply to PING / sent on boot (`reset_reason` since FW 0x0007) |
| 0x90 | CAN_RX     | id u16, dlc u8, data[dlc], ts_us u32      | one received frame |
| 0x91 | CAN_STATE  | state u8 (0=running/recovered, 1=bus-off/recovering) | TWAI bus-off auto-recovery transition. FW >= 0x000D |
| 0xA0 | KLINE_RX   | bytes[]                                   | raw bytes seen (incl. self-echo unless suppressed) |
| 0xB0 | SPI_RX     | bytes[]                                   | MISO bytes from one SPI_XFER (same count as sent). FW >= 0x000C |
| 0xC0 | ADC        | mv u16                                    | actual **line** millivolts at A5 (divider applied on-device since FW 0x0014; raw pin mV on older FW). FW >= 0x0012 |
| 0xC1 | 12_V_IN    | mv u16                                    | actual **line** millivolts at the main 12V input (ANALOG_0, divider applied on-device since FW 0x0014). FW >= 0x0013 |
| 0xC2 | RELAY_TRIP | mv u16                                    | firmware auto-dropped the relay because main 12V input fell to this (line mV) while ON. FW >= 0x0014 |
| 0xE0 | ERROR      | code u8, detail[]                         | e.g. TWAI bus-off, UART overrun, SPI-not-open (0x30) / no-SPI-on-board (0x31) / no-relay-on-board (0x40) |

## Raw SPI mode (25LC040 config EEPROM)
A third transport, added for reading/writing the MK60's Microchip **25LC040** SPI EEPROM (512 bytes, 3.3V)
on the bench. The dongle stays dumb: `SPI_OPEN` sets up a **bit-bang SPI master** (mode 0, MSB-first) on the
V5 board pins, and each `SPI_XFER` is **one full CS-framed transaction** — CS is driven LOW, every payload
byte is clocked out on MOSI while MISO is sampled per bit, then CS goes HIGH — and the dongle returns the
same number of received bytes in `SPI_RX`. The host builds every 25LC040 command (WREN/READ/WRITE/RDSR...),
handles the **A8-in-opcode** addressing (bit 3 of the opcode = address bit 8 on the plain 040; the
`25LC040A` variant uses a 2-byte address instead), the 16-byte write-page boundary, and WIP polling. See
`core/src/spi.rs`.

V5 pin map (config.h, `PCB_VER > 40`): **CS = GPIO 8**, **MISO = GPIO 11**, **MOSI = GPIO 41**,
**SCK = GPIO 42**; chip 3V3 + GND from the I2C/GPS header. V4 (`PCB_VER <= 40`) has no SPI header and answers
`SPI_OPEN`/`SPI_XFER` with `ERROR 0x31`.

## Relay / ignition-feedback rig (EE + A5)
A fourth bench accessory, for timing the mfg/diag handshake against the module's power-up. The Gauge.S drives
one **relay** that switches the MK60's KL15 (ignition) and reads one **12V feedback** line so the host knows
exactly when the module is powered.

- **RELAY_SET** toggles the **EE** pin (ANALOG2 pin4 = GPIO 3, the ENC_E N-MOSFET gate). HIGH turns the MOSFET
  on, sinking the relay board's `IN` to ground → relay closes → ignition energised. The pin is driven LOW at
  boot; because GPIO3 is an ESP32-S3 strapping pin, expect a brief power-on blip before `relay_setup()` pulls it
  down (harmless — the relay board self-clamps `IN` high through its back-to-back opto LEDs, so a floating gate
  reads as OFF).
- **ADC_READ** samples the **A5** pin (ANALOG2 pin1 = GPIO 1, ADC1_CH0) through the board's 10k/2.2k divider
  (11dB attenuation), returning calibrated **line** millivolts in `ADC` (since FW `0x0014`, the divider scale is
  applied on-device, so ~12.5 V ignition reads ~12500 mV directly).
- **12_V_IN_READ** samples the main-connector 12V input (ANALOG_0) and returns line millivolts in `12_V_IN`; if
  main 12V sags below the brownout floor while the relay is ON, firmware drops the relay automatically and emits
  `RELAY_TRIP`.

V5 only (`#ifdef RELAY_EE`); V4 answers `RELAY_SET`/`ADC_READ`/`12_V_IN_READ` with `ERROR 0x40`. Host ops:
`relay-on`, `relay-off`, `adc-read`. See `core/src/ops.rs`.

## Half-duplex note (K-line)
K-line is single-wire: the dongle receives its own transmitted bytes (echo). Default = pass the echo
through in `KLINE_RX`; the PC discards its own echoed bytes (and uses them for collision detection).
`KLINE_CFG echo_suppress=1` is reserved for dongle-side suppression.

## Typical PC-side sequence (Recovery Bootloader)
1. Open serial (auto-detect Gauge.S by VID:PID) -> `PING` -> `INFO`
2. `KLINE_OPEN 9600,8N1` -> cycle KL15 via `RELAY_SET` (or poll `ADC_READ` on-car) -> stream 3-step K-line knock (`KNOCK_REQ` / `KNOCK_CHALLENGE` / `KNOCK_CONFIRM`) -> `RDY`
3. Step up K-line baud (`SET_BAUD` + `KLINE_OPEN 8N1`) and optionally open 500 kbps CAN (`CAN_OPEN 0,0` + `CAN_FILTER 0x06C1,0x07FF` + `CAN_PROBE` on `0x6C0`/`0x6C1`). On ESP32-S3 (V5, TinyUSB), `CAN_FILTER` drops unrelated live-car PT-CAN traffic before USB-CDC, and FW `>= 0x001A`/`0x001B` also holds off USB-CDC IN writes briefly after any host USB OUT byte (`4 ms` in `can_poll()`, `2 ms` in `kline_poll()`) so full-duplex bursts never race on the TinyUSB endpoint.
4. Run `CRC_BLOCK`, `READ_SHADOW`, `ERASE_BLOCK`, `LOAD_BUF` (`0x680..0x69F`), `PROG_BUF`/`PROG_MULTI`, `REBOOT` (see `docs/mk60-bootloader-design.md`)
