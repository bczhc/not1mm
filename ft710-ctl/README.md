# ft710-ctl

Pure-Rust CW keyer & Yaesu FT-710 CAT control toolkit.

## Binaries

- **`server`**: TCP CW keyer (serial DTR key + RTS PTT) and FT-710 CAT daemon (`FA;` / `MD0;`). Replaces `flrig` / `rigctld` for `not1mm` and also serves live streaming keyer clients.
- **`morse-keyer`**: Real-time TUI keyboard CW keyer that connects to `server`. Characters transmit immediately as you type and are removed from the input buffer as each character finishes keying.

## Quick Start

```bash
cargo build --release

# 1. Start the daemon (defaults match FT-710 CP2105: /dev/ttyUSB0 CAT, /dev/ttyUSB1 DTR/RTS)
./target/release/server

# Or run without touching serial hardware (practice / testing):
./target/release/server --dry-run --no-rig

# 2. Launch the TUI live keyboard keyer
./target/release/morse-keyer
```

## `morse-keyer` Controls

| Key | Action |
|---|---|
| `A-Z`, `0-9`, punctuation, `Space` | Type into buffer & key live |
| `Up` / `Down` | Adjust speed (`±1` WPM) |
| `PageUp` / `PageDown` | Adjust speed (`±5` WPM) |
| `Backspace` | Delete last unsent queued character |
| `Esc` | Abort current transmission immediately |
| `Ctrl+L` | Clear sent history |
| `Ctrl+C` / `Ctrl+Q` | Quit |

## API Documentation

See [API.md](./API.md) for the complete `server` TCP protocol specification.
