#ifndef CONFIG_H
#define CONFIG_H

// Board revision set in platformio.ini (40 = V4 classic ESP32, 50 = V5 ESP32-S3).
#ifndef PCB_VER
#define PCB_VER 40
#endif

// Pin definitions (only pins actively used by the MK60 bridge firmware).
#if PCB_VER <= 40
  #define CAN_TX           5
  #define CAN_RX           4

  #define SERIAL_KLINE_TX 17
  #define SERIAL_KLINE_RX 16
#else
  #define CAN_TX          18
  #define CAN_RX          17

  #define SERIAL_KLINE_TX 16
  #define SERIAL_KLINE_RX 15

  // ---- Relay driver + ignition/supply sense (V5 / V5.1) ----
  // EE (ANALOG2 pin 4 = GPIO 3) = N-ch MOSFET gate: drive HIGH = MOSFET on = sinks relay IN low =
  //   relay ON (relay module jumper in "L"). Driven LOW in setup() to minimize the strapping blip.
  // A5 (ANALOG2 pin 1 = GPIO 1) = 12 V-tolerant switched-ignition feedback (10k/2.2k divider, ADC1_CH0).
  // ANALOG_0 (GPIO 9) = permanent main-connector 12 V input sense (KL30).
  #define ANALOG_0         9
  #define RELAY_EE         3
  #define FEEDBACK_A5      1

  // Board dividers: firmware converts raw ADC pin mV to actual line mV before sending EVT_ADC /
  // EVT_12_V_IN, so the host never needs board-specific calibration.
  #define FEEDBACK_A5_DIV  5.545f
  #define V12_IN_DIV       5.68f

  // Relay safety: if the relay is ON and main 12 V falls below this (line mV), auto-drop the relay
  // so the coil doesn't chatter/buzz.
  #define RELAY_MIN_12V_MV 7000
#endif

// Default K-line wire format when CMD_KLINE_OPEN omits the optional fmt byte:
// 8E1 for E46 KWP2000 (host passes fmt=1 for 8N1 OEM mfg and Recovery Bootloader).
#define KLINE_SERIAL_FORMAT SERIAL_8E1

#endif // CONFIG_H
