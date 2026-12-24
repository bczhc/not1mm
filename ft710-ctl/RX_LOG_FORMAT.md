# `cw-tui` RX Instantaneous Threshold Event Log Format (`v1`)

`cw-tui` records every instantaneous (no-hang) CW squelch threshold crossing into an append-only **NDJSON (JSON Lines, `.jsonl`)** file for offline CW analysis, WPM estimation, and Morse decoding.

- **Default path**: `$XDG_DATA_HOME/ft710-ctl/logs/rx-YYYY-MM-DD.jsonl` (falls back to `~/.local/share/ft710-ctl/logs/rx-YYYY-MM-DD.jsonl`, UTC date).
- **Custom path**: `--rx-log /path/to/file.jsonl`
- **Disable logging**: `--no-rx-log`
- **Zero audio-thread I/O**: `CwSquelch` detects edges at the audio sample clock (48 kHz = **20.8 μs resolution**) and sends small copyable structs over a channel to a dedicated background writer thread.

---

## Design Goals for Offline CW Decoding

1. **Sample-clock precision (`sample`)**: Every `on` / `off` event carries the monotonic audio-stream sample index (`u64`) driven by the soundcard clock, eliminating OS thread scheduling jitter. `dur_ms` (mark length) and `gap_ms` (space length) are derived directly from exact sample deltas.
2. **No-hang instantaneous edges**: Unlike the audio squelch gate (which holds open for `hang_ms`), logged `on` / `off` transitions reflect the real-time CW keying envelope immediately (with only a small `2.0%` Purity / `0.5 dB` Level anti-chatter hysteresis to suppress sub-millisecond noise flicker on the threshold line).
3. **Rich per-pulse metadata**: Each `off` record includes `peak_purity`, `avg_purity`, `peak_hz` (strongest bin in `pitch ± 60 Hz`), and `level_db` so downstream decoders can filter weak noise spikes and even separate overlapping stations on slightly different audio pitches.
4. **Full session context**: Parameter adjustments (`param`), FT-710 frequency/mode changes (`rig`), and local radio TX periods (`tx`) are interleaved on the same timeline.

---

## Record Types

Each line is one standalone UTF-8 JSON object identified by `"ev"`.

### 1. `session` — Emitted when `cw-tui` opens the log

```json
{"v":1,"ev":"session","ts_ms":1766570400123,"iso":"2026-12-24T10:00:00.123Z","sample_rate":48000,"mode":"purity","pitch_hz":700,"threshold":45.0,"bypass":false}
```

| Field | Type | Description |
|---|---|---|
| `v` | `u32` | Schema version (`1`) |
| `ts_ms` | `u64` | Wall-clock Unix epoch milliseconds |
| `iso` | `string` | UTC ISO-8601 timestamp |
| `sample_rate` | `u32` | RX audio sample rate in Hz (default `48000`) |
| `mode` | `string` | `"purity"`, `"narrow"`, or `"level"` |
| `pitch_hz` | `number` | CW squelch center pitch in Hz |
| `threshold` | `number` | Active threshold (`%` for `purity`/`narrow`, `dBFS` for `level`) |
| `bypass` | `bool` | Whether squelch bypass is active (no `on`/`off` emitted while `true`) |

### 2. `on` — Instantaneous rising edge (signal crossed above threshold)

```json
{"ev":"on","ts_ms":1766570405412,"sample":253872,"gap_ms":61.25,"purity":47.8,"peak_hz":700,"level_db":-11.4}
```

| Field | Type | Description |
|---|---|---|
| `ts_ms` | `u64` | Wall-clock Unix epoch milliseconds |
| `sample` | `u64` | Audio-clock sample index within this `session` |
| `gap_ms` | `number` *(optional)* | Exact silence duration since previous `off` in ms (`(sample - prev_off_sample) * 1000 / sample_rate`). Omitted on the first `on` of a session. |
| `purity` | `number` | Instantaneous spectral purity (`0.0..=100.0` %) at trigger |
| `peak_hz` | `number` | Strongest quadrature bin frequency in Hz (`pitch ± 60 Hz`, 30 Hz step) |
| `level_db` | `number` | Input total RMS level in dBFS at trigger |

### 3. `off` — Instantaneous falling edge (signal dropped below threshold)

```json
{"ev":"off","ts_ms":1766570405473,"sample":256800,"dur_ms":61.00,"peak_purity":91.4,"avg_purity":77.8,"peak_hz":700,"level_db":-9.9}
```

| Field | Type | Description |
|---|---|---|
| `ts_ms` | `u64` | Wall-clock Unix epoch milliseconds |
| `sample` | `u64` | Audio-clock sample index at falling edge |
| `dur_ms` | `number` | Exact mark (key-down) duration in ms (`(sample - on_sample) * 1000 / sample_rate`) |
| `peak_purity` | `number` | Peak purity (`%`) across all samples of this pulse |
| `avg_purity` | `number` | Mean purity (`%`) across this pulse |
| `peak_hz` | `number` | Frequency bin (Hz) at the peak-purity sample of this pulse |
| `level_db` | `number` | Peak input RMS level (dBFS) during this pulse |

### 4. `param` — Squelch threshold / pitch / mode / bypass changed mid-session

```json
{"ev":"param","ts_ms":1766570412000,"sample":570112,"mode":"purity","pitch_hz":700,"threshold":40.0,"bypass":false}
```

### 5. `rig` — FT-710 frequency or mode changed (via `server`)

```json
{"ev":"rig","ts_ms":1766570420500,"freq_hz":7023000,"rig_mode":"CW-U"}
```

`freq_hz` is `null` if the server has not yet reported a valid numeric frequency.

### 6. `tx` — Local radio TX started or ended (`!tx 1` / `!tx 0`)

```json
{"ev":"tx","ts_ms":1766570430000,"active":true}
{"ev":"tx","ts_ms":1766570435200,"active":false}
```

Useful for separating received bursts from silence caused by your own transmissions.

### 7. `session_end` — Emitted on clean shutdown

```json
{"ev":"session_end","ts_ms":1766574000000,"iso":"2026-12-24T11:00:00.000Z"}
```

---

## Offline Decoding Example (Python)

A minimal example reading the `.jsonl` log, filtering out brief glitches, estimating the dit unit from mark durations, and decoding characters:

```python
#!/usr/bin/env python3
import json, sys, statistics

MORSE = {
    ".-":"A","-...":"B","-.-.":"C","-..":"D",".":"E","..-.":"F","--.":"G",
    "....":"H","..":"I",".---":"J","-.-":"K",".-..":"L","--":"M","-.":"N",
    "---":"O",".--.":"P","--.-":"Q",".-.":"R","...":"S","-":"T","..-":"U",
    "...-":"V",".--":"W","-..-":"X","-.--":"Y","--..":"Z",
    "-----":"0",".----":"1","..---":"2","...--":"3","....-":"4",
    ".....":"5","-....":"6","--...":"7","---..":"8","----.":"9",
    "-..-.":"/","..--..":"?",".-.-.-":".","--..--":",",
}

pulses = []  # list of (gap_ms, dur_ms, peak_hz)
pending_gap = None

for line in open(sys.argv[1]):
    rec = json.loads(line)
    ev = rec.get("ev")
    if ev == "session":
        pending_gap = None
    elif ev == "on":
        pending_gap = rec.get("gap_ms")
    elif ev == "off":
        dur = rec["dur_ms"]
        if dur >= 15.0 and rec["peak_purity"] >= 50.0:
            pulses.append((pending_gap, dur, rec["peak_hz"]))
        pending_gap = None

# Rough dit estimate from lower quartile of pulse durations
durs = sorted(d for _, d, _ in pulses)
dit = durs[len(durs) // 4] if durs else 60.0
print(f"Estimated dit ≈ {dit:.1f} ms ({1200.0 / dit:.1f} WPM)")

code, out = [], []
for gap, dur, _hz in pulses:
    if gap is not None:
        if gap > dit * 5.0:
            if code:
                out.append(MORSE.get("".join(code), "?"))
                code.clear()
            out.append(" ")
        elif gap > dit * 2.0:
            if code:
                out.append(MORSE.get("".join(code), "?"))
                code.clear()
    code.append("-" if dur >= dit * 2.0 else ".")
if code:
    out.append(MORSE.get("".join(code), "?"))
print("".join(out))
```
