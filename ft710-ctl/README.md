# ft710-ctl

Pure-Rust CW keyer, RX CW Squelch, hardware LED/charger controller, and Yaesu FT-710 CAT toolkit.

## Binaries

- **`server`**: TCP CW keyer (serial DTR key + RTS PTT) and FT-710 CAT daemon (`FA;` / `MD0;`) with automatic FT-710 CP2105 USB port detection & hot-plug reconnect. Replaces `flrig` / `rigctld` for `not1mm` and serves both live keyboard streaming and direct real-time paddle keying (`\key 0|1`).
- **`cw-tui`**: Unified real-time CW station console combining:
  - **Ultra-low-latency PipeWire/PulseAudio RX CW Squelch**: AGC-invariant 5-bin spectral purity (`Purity ±60Hz` / `Narrow 1-bin` / `Level dBFS`), 12.7 ms group-delay lookahead (zero clipped first dit), smooth Volume (`0..=200%`), Hang (`0..=5000 ms`), Threshold sliders (keyboard + mouse), clickable closed `Floor` (`-∞dB` / `-20dB`), master audio `Mute` (`m`), and `Bypass` (`Space`).
  - **Wayland `zwlr_layer_shell_v1` top-right red dot overlay**: no-hang threshold indicator, click-through, hidden in bypass, toggleable via `o`.
  - **Pico USB interface** (`cw-keyer/interface/pico`, auto-detected USB `c0de:cafe`):
    - Real-time paddle input (`keyer-lib` two-stage debouncer + Ultimatic / Iambic-B / Iambic-A / Straight).
    - Downstream `GP4` PWM afterglow CW signal LED (follows no-hang threshold hit, independent of `o`).
    - Downstream `GP5` TX charger optocoupler control (`HIGH` during radio TX, `LOW` on RX / disconnect).
  - **Low-latency PC sidetone (`cpal`)**: driven directly from the TCP reader and paddle threads with live volume control and `Ctrl+B` Radio TX on/off (beep-only practice mode).
  - **Collapsible Keyboard Keyer**: hidden by default so RX squelch keys work immediately; press **`Ctrl+K`** anytime to show/hide live keyboard keying.

## Quick Start

```bash
cargo build --release

# 1. Start the daemon (auto-detects FT-710 CP2105 CAT/keyer ports & auto-reconnects on replug)
./target/release/server

# Or run without touching serial hardware (practice / testing):
./target/release/server --dry-run --no-rig -v

# 2. Launch the unified CW station TUI (RX Squelch + Pico paddle/LED/charger + collapsible keyboard keyer)
./target/release/cw-tui

# Optional: start with keyboard keyer shown, or in beep-only practice mode, or decode paddle Morse
./target/release/cw-tui --show-keyboard
./target/release/cw-tui --no-tx
./target/release/cw-tui --decode-paddle
```

## `cw-tui` Controls

### Global (active in both modes)

| Input | Action |
|---|---|
| `Ctrl+K` | Toggle Keyboard Keyer panel visibility (default: hidden) |
| `Ctrl+B` | Toggle Radio TX on/off (when off: beep-only local practice for both paddle & keyboard) |
| `Ctrl+M` | Mute / unmute PC sidetone |
| `Ctrl+R` | Swap dit / dah paddles |
| `Ctrl+L` | Clear sent / decoded history |
| Mouse drag / click / scroll | Drag Threshold / RX Vol / Hang sliders; click `Floor`, `SOUND/MUTED`, `DOT`, `BYPASS`, `Mode`, `TX/BEEP` |

### When Keyboard Keyer is Hidden (Default — RX Squelch focus)

| Key | Action |
|---|---|
| `←` / `→` or `↑` / `↓` | Adjust squelch threshold (`±1%` in Purity/Narrow, `±0.5` dB in Level) |
| `PgUp` / `PgDn` | Coarse threshold (`±5%` / `±2.0` dB) |
| `Shift+↑` / `Shift+↓` | Adjust squelch hang time (`±100` ms, `0..=5000` ms, default `400` ms) |
| `[` / `]` | Fine-adjust squelch hang time (`±50` ms) |
| `+` / `-` | Adjust RX output volume (`±5%`, `0%..=200%` slider / `--volume`) |
| `Shift+←` / `Shift+→` | Adjust CW squelch pitch (`±10` Hz, default `700` Hz) |
| `Tab` | Switch squelch mode (`Purity ±60Hz` / `Narrow 1-bin` / `Level dBFS`) |
| `Space` | Toggle bypass (raw pass-through; hides red dot & turns off Pico LED) |
| `m` | Toggle RX master audio mute (detection, red dot, and Pico LED stay active) |
| `o` | Toggle Wayland top-right red dot overlay (does not affect Pico hardware LED) |
| `Ctrl+↑/↓` (or `w` / `s`) | Adjust paddle WPM (`±1` WPM) |
| `Ctrl+←/→` | Adjust PC sidetone volume (`±5%`) |
| `Alt+↑/↓` | Adjust paddle BK-DELAY (`±100` ms) |
| `Alt+Tab` | Cycle paddle keyer mode (`Ultimatic` → `Iambic-B` → `Iambic-A` → `Straight`) |
| `q` / `Esc` / `Ctrl+C` | Quit (`Ctrl+D` is ignored while keyboard keyer is hidden) |

### When Keyboard Keyer is Visible (`Ctrl+K`)

| Key | Action |
|---|---|
| `A-Z`, `0-9`, punctuation, `Space` | Type into keyboard buffer & key live (or local beep-only when TX OFF) |
| `Backspace` | Delete last unsent queued character |
| `↑` / `↓` (`PgUp` / `PgDn`) | Adjust speed (`±1` / `±5` WPM) for both paddle & keyboard |
| `←` / `→` (`Shift+←/→`) | Adjust PC sidetone volume (`±5%` / `±10%`) |
| `Shift+↑` / `Shift+↓` | Adjust paddle break-in delay (`±100` ms, default `500` ms) |
| `Tab` | Cycle paddle keyer mode (`Ultimatic` → `Iambic-B` → `Iambic-A` → `Straight`) |
| `Esc` / `Ctrl+C` | Abort current transmission immediately (does not quit or hide) |
| `Ctrl+D` | Quit (only when input buffer is empty) |

## Documentation

- [API.md](./API.md) — `server` TCP protocol specification.
- [PICO_PROTOCOL.md](./PICO_PROTOCOL.md) — Pico USB CDC single-byte protocol & RP2040 pinout (`GP2`/`GP3` paddles, `GP4` PWM afterglow LED, `GP5` TX charger).
