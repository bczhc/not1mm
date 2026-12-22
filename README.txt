My custom ham radio logging software for contesting.

Changes:

- flrig sucks. Use bundled `ft710-ctl` (ft710-ctl/), a pure Rust toolkit for Yaesu FT-710:
  - `server`: TCP CW keyer + FT-710 CAT daemon replacing flrig/rigctl/rigctld; CW keyed via
    serial PTT (RTS) + key (DTR) in manual CW mode (no break-in hang for macros, no per-character
    relay clicking), with streaming queue, real-time `\key` + adjustable BK-DELAY, push events,
    `-v` verbose logging, and API docs (ft710-ctl/API.md).
  - `morse-keyer`: TUI CW keyer combining live keyboard keying (buffer drains character-by-character),
    Pico paddle interface (auto-detected, `keyer-lib` two-stage debouncer + Ultimatic/Iambic/Straight),
    low-latency click-free PC sidetone (`cpal`), and live WPM / BK-DELAY controls.
  - `rig-audio`: standalone ultra-low-latency PipeWire/PulseAudio audio pass-through & AGC-invariant
    700 Hz CW Squelch TUI (5-bin spectral purity / narrow 1-bin / level modes, group-delay lookahead
    preserving the first dit, interactive threshold and hang time sliders).
- F-keys send through `ft710-ctl` `server`; a busy marker is shown, and F-keys are
  ignored while sending.
- Up/Down arrows in the callsign and exchange fields adjust the CW speed (WPM).
- Add General Contest and 9A DX Contest plugins.
- Fix ADIF import corrupting UTF-8 byte-length fields.
- Fix to various bugs that lead to crashes.

Modifications are done using Claude:deepseek-v4-pro, Antigravity:gemini-neon.
