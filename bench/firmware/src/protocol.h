#pragma once
#include <stdint.h>
// Serial bridge protocol v0.1 - see bench/protocol.md. Must stay in sync with core/src/proto.rs.
// Frame: SYNC(0x55) | CMD | LEN(u16 LE) | PAYLOAD | CRC16(LE, CCITT-FALSE over CMD+LEN+PAYLOAD)

#define PROTO_SYNC 0x55
#define FW_VER     0x001B // 0x001B: 2 ms USB-OUT quiet guard in kline_poll() (eliminates TinyUSB Core-0/1 race on K-line too)

// host -> dongle
#define CMD_PING         0x01
#define CMD_CAN_OPEN     0x10   // [bitrate u8 (0=500k)][mode u8 (0=normal,1=listen)]
#define CMD_CAN_CLOSE    0x11
#define CMD_CAN_FILTER   0x12   // [id u16][mask u16]  ((rx.id & mask) == (id & mask); mask=0 accepts all, reset on can_open)
#define CMD_CAN_TX       0x13   // [id u16][dlc u8][data...]
#define CMD_CAN_RESET    0x14   // (no payload) re-init TWAI in place (same mode). On-demand; added FW 0x000B.
#define CMD_KLINE_OPEN   0x20   // [baud u32][fmt u8 optional: 0=8E1(default) 1=8N1 2=8O1]
#define CMD_KLINE_CLOSE  0x21
#define CMD_KLINE_TX     0x22   // [bytes...]
#define CMD_KLINE_RESET  0x24   // (no payload) re-init the K-line UART in place - recovers RX desync. Added FW 0x0005.
#define CMD_KLINE_KNOCK  0x26   // [sel u8][gap_ms u8 optional=18][sel_reps u8 optional=1] run the OEM mfg
                                // knock `@ 01 02 <sel>` with precise on-device timing. FW>=0x0015.
#define CMD_RELAY_SET    0x40   // [state u8] drive the EE MOSFET (relay): 1 = ON (sink IN), 0 = OFF. FW>=0x0012.
#define CMD_ADC_READ     0x41   // (no payload) read A5 ignition-feedback -> EVT_ADC [mv u16]. FW>=0x0012.
#define CMD_12_V_IN_READ 0x42   // (no payload) read main-connector 12V input (ANALOG_0) -> EVT_12_V_IN [mv u16]. FW>=0x0013.

// dongle -> host
#define EVT_INFO         0x81   // [fw_ver u16][board u8][caps u8][reset_reason u8 (FW>=0x0007)]
#define EVT_CAN_RX       0x90   // [id u16][dlc u8][data...][ts_us u32]
#define EVT_CAN_STATE    0x91   // [state u8] TWAI bus health: 0x00=running/recovered, 0x01=bus-off/recovering. FW>=0x000D.
#define EVT_KLINE_RX     0xA0   // [bytes...]
#define EVT_ADC          0xC0   // [mv u16] actual LINE millivolts at A5 (divider applied on-device since 0x0014). FW>=0x0012.
#define EVT_12_V_IN      0xC1   // [mv u16] actual LINE millivolts at main 12V input (divider on-device since 0x0014). FW>=0x0013.
#define EVT_RELAY_TRIP   0xC2   // [mv u16] firmware auto-dropped relay: main 12V fell to this (line mV) while ON. FW>=0x0014.
#define EVT_ERROR        0xE0   // [code u8][detail...]
