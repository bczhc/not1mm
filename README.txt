My custom ham radio logging software for contesting.

Changes:

- flrig sucks. Use bundled `ft710-ctl` (ft710-ctl/), a pure Rust toolkit for Yaesu FT-710:
  - `server`: TCP CW keyer + FT-710 CAT daemon replacing flrig/rigctl/rigctld; CW keyed via
    serial PTT (RTS) + key (DTR) in manual CW mode (no break-in hang for macros, no per-character
    relay clicking), with FT-710 CP2105 USB auto-detection/hot-plug reconnect, streaming queue,
    real-time `\key` + adjustable BK-DELAY, push events, `-v` verbose logging, and API docs
    (ft710-ctl/API.md).
  - `cw-tui`: unified CW station console combining ultra-low-latency PipeWire/PulseAudio
    AGC-invariant 700 Hz CW Squelch (5-bin spectral purity / narrow 1-bin / level modes,
    group-delay lookahead, interactive threshold/volume/hang sliders, clickable Floor, master Mute,
    Wayland layer-shell top-right red dot overlay), Pico USB interface (paddle input with
    `keyer-lib` debouncer + Ultimatic, `GP14` active-LOW PWM afterglow CW signal LED, `GP4`
    active-LOW TX charger control), low-latency PC sidetone (`cpal`), `Ctrl+B` beep-only practice mode, and
    a collapsible live keyboard keyer (`Ctrl+K`).
- Bundled `pico-interface/` (RP2040 Embassy firmware): USB CDC (`c0de:cafe`) paddle interface +
  `GP4` active-LOW TX/charger control + `GP14` active-LOW PWM afterglow CW signal LED.
- F-keys send through `ft710-ctl` `server`; a busy marker is shown, and F-keys are
  ignored while sending.
- Up/Down arrows in the callsign and exchange fields adjust the CW speed (WPM).
- Add General Contest and 9A DX Contest plugins.
- Fix ADIF import corrupting UTF-8 byte-length fields.
- Fix to various bugs that lead to crashes.

Modifications are done using Claude:deepseek-v4-pro, Antigravity:gemini-neon.
