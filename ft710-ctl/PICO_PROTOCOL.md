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
| `GP2` | Input (`Pull::Up`) | Dit paddle | Active-low (paddle contact to GND) |
| `GP3` | Input (`Pull::Up`) | Dah paddle | Active-low (paddle contact to GND) |
| `GP4` | Output (`Pull::Up`) | TX / charger control | **Active-LOW on TX**: `LOW` during radio TX, `HIGH` on RX / idle / USB disconnect. Configured as push-pull output with internal pull-up enabled. |
| `GP14` | Output (`PWM_SLICE7` Ch A) | CW signal LED (PWM) | **Active-LOW**: `LOW` when lit, strictly `HIGH` when off / idle (`invert_a = true`, `compare_a = 0`). 30.5 kHz 12-bit PWM with ~10 ms fast attack + ~180 ms gamma-corrected exponential afterglow. |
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
| `0x10` | CW signal LED OFF (`GP14` fades back to `HIGH` with exponential afterglow) |
| `0x11` | CW signal LED ON (`GP14` ramps quickly toward `LOW` / full brightness) |
| `0x20` | Charger / TX OFF (`GP4 = HIGH`, RX / idle) |
| `0x21` | Charger / TX ON (`GP4 = LOW`, TX active) |

### Triggering & Fail-Safe Rules
- **CW signal LED (`GP14`, active-LOW)**: driven by `cw-tui`'s squelch `threshold_hit && !bypass` (no hang time; independent of the `o` on-screen Wayland dot toggle; active while RX audio is muted with `m`).
- **TX / Charger (`GP4`, active-LOW)**: driven directly from `server`'s `!tx 1` / `!tx 0` push events in `cw-tui`'s TCP reader thread (sub-millisecond latency).
- **Fail-safe**: on Pico power-up, reset, USB disconnect, TCP disconnect, or `cw-tui` exit, both `GP4` and `GP14` are forced to their inactive `HIGH` state.
