My custom ham radio logging software for contesting.

Changes:

- flrig sucks. Use bundled `radio-server` (radio-server/), a pure Rust CW keyer + rig CAT daemon,
  replacing flrig/rigctl/rigctld for CW keying and frequency; CW keyed via serial PTT (RTS)
  + key (DTR) — manual CW mode, no break-in hang, no per-character relay clicking.
- F-keys send through radio-server; a busy marker is shown, and F-keys are
  ignored while sending.
- Up/Down arrows in the callsign and exchange fields adjust the CW speed (WPM).
- Fix ADIF import corrupting UTF-8 byte-length fields.
- Fix to various bugs that lead to crashes.

Modifications are done using Claude:deepseek-v4-pro.
