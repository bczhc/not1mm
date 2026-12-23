# Pico Keyer Interface — Pinout & USB CDC Protocol

Firmware source: `~/code/cw-keyer/interface/pico`

USB device identity:
- **VID**: `0xc0de`
- **PID**: `0xcafe`
- **Product**: `Pico Keyer Interface`
- **Class**: USB CDC-ACM (host asserts DTR for Embassy `wait_connection()`)

## Pinout (RP2040 / Raspberry Pi Pico)

| GPIO | Direction | Function | Notes |
|---|---|---|---|
| `GP2` | Input (`Pull::Up`) | Dit paddle | Active-low (3.5 mm TRS paddle contact to GND) |
| `GP3` | Input (`Pull::Up`) | Dah paddle | Active-low (3.5 mm TRS paddle contact to GND) |
| `GP4` | Output (`PWM_SLICE2` Ch A) | CW signal LED (PWM) | 30.5 kHz 12-bit PWM with ~10 ms fast attack + ~180 ms gamma-corrected exponential afterglow. Drive an N-MOSFET (e.g. AO3400) + series resistor + SMD LED; add a 10 kΩ gate pull-down and optional hardware slide switch. |
| `GP5` | Output (Push-Pull) | XT60 charger control | **Active-HIGH on TX** (`HIGH` = enable charging during radio TX, `LOW` = disable charging on RX / idle / USB disconnect). Drive an N-MOSFET + series resistor to the remote back-to-back MOSFET optocoupler board via a 2-wire 3.5 mm cable; add a 10 kΩ gate pull-down for fail-safe power-up. |
| `GP25` | Output (Push-Pull) | Onboard green LED | Mirrors raw paddle press state |

## Single-Byte Serial Protocol

All messages are raw single bytes (no framing, no newlines) for minimal latency.

### Upstream: Pico → PC (raw undebounced paddle edges)

| Byte | Meaning |
|---|---|
| `0x01` | Dit paddle pressed |
| `0x02` | Dit paddle released |
| `0x03` | Dah paddle pressed |
| `0x04` | Dah paddle released |

### Downstream: PC → Pico (hardware outputs)

| Byte | Meaning |
|---|---|
| `0x10` | CW signal LED OFF (`GP4` fades out with exponential afterglow) |
| `0x11` | CW signal LED ON (`GP4` ramps quickly to full brightness) |
| `0x20` | Charger OFF (`GP5 = LOW`, RX / idle) |
| `0x21` | Charger ON (`GP5 = HIGH`, TX active) |

### Triggering & Fail-Safe Rules
- **CW signal LED (`GP4`)**: driven by `cw-tui`'s squelch `threshold_hit && !bypass` (no hang time; independent of the `o` on-screen Wayland dot toggle; active while RX audio is muted with `m`).
- **Charger (`GP5`)**: driven directly from `server`'s `!tx 1` / `!tx 0` push events in `cw-tui`'s TCP reader thread (sub-millisecond latency).
- **Fail-safe**: on Pico power-up, reset, USB disconnect, TCP disconnect, or `cw-tui` exit, both `GP4` and `GP5` are forced OFF (`LOW`).
