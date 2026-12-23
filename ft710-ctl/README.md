# ft710-ctl

Pure-Rust CW keyer & Yaesu FT-710 CAT control toolkit.

## Binaries

- **`server`**: TCP CW keyer (serial DTR key + RTS PTT) and FT-710 CAT daemon (`FA;` / `MD0;`). Replaces `flrig` / `rigctld` for `not1mm` and serves both live keyboard streaming and direct real-time paddle keying (`\key 0|1`).
- **`morse-keyer`**: Real-time TUI CW keyer combining:
  - **Live keyboard keying** (characters transmit immediately and drain from the input buffer as each finishes),
  - **Pico paddle interface** (`cw-keyer/interface/pico`, auto-detected via USB `c0de:cafe`, using `keyer-lib`'s two-stage debouncer and Ultimatic / Iambic-B / Iambic-A / Straight keyer),
  - **Low-latency PC sidetone** (`cpal` click-free sine wave for both paddle and keyboard keying).
- **`rig-audio`**: Standalone ultra-low-latency PipeWire/PulseAudio pass-through & 700 Hz CW Squelch TUI for FT-710 receiver audio (no dependency on `server`). Features an AGC-invariant 5-bin spectral purity detector (`Purity ±60Hz` / `Narrow 1-bin` / `Level dBFS`) with group-delay lookahead (~12.7 ms, zero clipped first dit), interactive threshold & hang sliders (keyboard + mouse), smooth click-free audio gate, live bypass, and a native Wayland `zwlr_layer_shell_v1` top-right red dot overlay indicator (no-hang, click-through, auto-hidden in bypass).

## Quick Start

```bash
cargo build --release

# 1. Start the daemon (auto-detects FT-710 CP2105 CAT/keyer ports & auto-reconnects on replug)
./target/release/server

# Or run without touching serial hardware (practice / testing):
./target/release/server --dry-run --no-rig -v

# 2. Launch the TUI keyer (auto-detects Pico paddle + plays 700 Hz PC sidetone)
./target/release/morse-keyer

# Optional: also show live paddle dit/dah & decoded characters in the Sent panel
./target/release/morse-keyer --decode-paddle
# 3. Launch the standalone CW Squelch audio pass-through TUI (independent of server)
./target/release/rig-audio
```

## `rig-audio` Controls (CW Squelch TUI)

| Input | Action |
|---|---|
| `←` / `→` or `↑` / `↓` | Adjust squelch threshold (`±1%` in Purity/Narrow, `±0.5` dB in Level) |
| `PgUp` / `PgDn` | Coarse threshold (`±5%` / `±2.0` dB) |
| `Shift+↑` / `Shift+↓` | Adjust squelch hang time (`±100` ms, `0..=5000` ms, default `400` ms) |
| `[` / `]` | Fine-adjust squelch hang time (`±50` ms) |
| Mouse click / drag / scroll on bars | Set threshold / volume / hang sliders, or click `Floor` (`-∞dB` / `-20dB`), `SOUND/MUTED`, `DOT` |
| `Shift+←` / `Shift+→` | Adjust CW pitch (`±10` Hz, default `700` Hz) |
| `Tab` | Switch mode (`Purity ±60Hz` / `Narrow 1-bin` / `Level dBFS`) |
| `Space` | Toggle bypass (raw pass-through A/B compare; hides red dot overlay) |
| `m` | Toggle master audio mute (silences output while keeping detection & red dot active) |
| `o` | Toggle Wayland top-right red dot overlay (`--no-overlay`, `--dot-size`, `--dot-margin`) |
| `+` / `-` | Adjust output volume (`±5%`, `0%..=200%` slider / `--volume`) |
| `q` / `Esc` / `Ctrl+C` | Quit |

## `morse-keyer` Controls

| Key | Action |
|---|---|
| `A-Z`, `0-9`, punctuation, `Space` | Type into keyboard buffer & key live |
| Physical Pico paddle | Real-time keying (interrupts keyboard buffer); pass `--decode-paddle` to also show live decode |
| `Up` / `Down` | Adjust speed (`±1` WPM) for both paddle & keyboard |
| `PageUp` / `PageDown` | Adjust speed (`±5` WPM) |
| `Left` / `Right` | Adjust PC sidetone volume (`±5%`; `Shift+Left/Right` for `±10%`) |
| `Shift+Up` / `Shift+Down` | Adjust paddle break-in delay (`±100` ms, default `500` ms) |
| `Ctrl+B` | Toggle Radio TX on/off (when off: beep-only local practice for both paddle & keyboard; `--no-tx` to start off) |
| `Tab` | Cycle paddle keyer mode (`Ultimatic` → `Iambic-B` → `Iambic-A` → `Straight`) |
| `Ctrl+M` | Mute / unmute PC sidetone |
| `Ctrl+R` | Swap dit / dah paddles |
| `Backspace` | Delete last unsent queued keyboard character |
| `Esc` / `Ctrl+C` | Abort current transmission immediately |
| `Ctrl+L` | Clear sent / decoded history |
| `Ctrl+D` | Quit (when input buffer is empty) |

## API Documentation

See [API.md](./API.md) for the complete `server` TCP protocol specification.
