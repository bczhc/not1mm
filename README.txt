My custom ham radio logging software for contesting (fork of mbridak/not1mm).

Changes over upstream:

- Replaces flrig/rigctl/rigctld with `ft710-ctl` `server` (TCP 127.0.0.1:6789) for
  FT-710 CAT and CW keying.
  Note: `ft710-ctl`, `pico-interface`, and `pico-xt60-controller` have been moved out
  into their own repository: `git@github.com:bczhc/radio-and-ham-tools.git`
  (local: `/home/bczhc/code/radio-and-ham-tools`).
- F-keys send through `ft710-ctl` `server`; a busy marker is shown, and F-keys are
  ignored while sending.
- Up/Down arrows in the callsign and exchange fields adjust the CW speed (WPM).
- Add General Contest and 9A DX Contest plugins.
- Remove the startup version-check popup.
- Fix ADIF import corrupting UTF-8 byte-length fields.
- Export station `GridSquare` as `MY_GRIDSQUARE` in ADIF exports.
- Fix various crash bugs.

Modifications are done using Claude:deepseek-v4-pro, Antigravity:gemini-neon.
