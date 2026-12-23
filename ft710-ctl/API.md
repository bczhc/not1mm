# `ft710-ctl` `server` TCP API Documentation

`ft710-ctl` `server` exposes a plain-text, line-oriented TCP protocol (default `127.0.0.1:6789`) for CW keying and Yaesu FT-710 CAT frequency/mode queries.

It supports two complementary client styles over the same port:

1. **Request/Reply (one-shot batch keying + CAT)** — used by `not1mm` or simple scripts (`nc`, Python `socket`).
2. **Streaming + Push Events** — used by `morse-keyer` TUI and live keyboard keyers, where characters are appended continuously and the server pushes real-time buffer/completion/key/PTT/WPM updates.

---

## 1. Transport & Framing

- **Transport**: TCP (`TCP_NODELAY` enabled).
- **Encoding**: UTF-8 / ASCII text.
- **Line delimiter**: Each command and reply is terminated by `\n` (`\r\n` is accepted on input).
- **Multiple clients**: Supported concurrently. All clients share a single transmit queue, WPM setting, and rig CAT port.
- **Reply vs. Event distinction**:
  - **Command replies** NEVER start with `!`.
  - **Asynchronous push events** (only sent after `\subscribe`) ALWAYS start with `!`.
  - Commands sent on a single connection are processed sequentially and replied to in FIFO order.

---

## 2. Commands

Commands starting with `\` are case-insensitive (except payload text). Any unrecognized `\...` command returns `ERR`.

### 2.1 One-Shot Batch Keying

#### `<text>` / `\send <text>`
Send a complete Morse message in **batch mode**.

- **Behavior**:
  - If the keyer is currently busy (`BUSY`), the message is **dropped** (not queued) and the server replies `BUSY`.
  - Otherwise, leading/trailing whitespace is trimmed, internal whitespace runs collapse to a single word space (`7` dits), unsupported characters are skipped, PTT turns ON, and keying starts immediately.
  - When the final dit/dah completes, PTT releases **immediately** (0 ms hang).
- **Replies**:
  - `OK` — accepted (or empty after filtering).
  - `BUSY` — keyer is already transmitting; message dropped.

```text
> CQ TEST BG1XXX
< OK

> \send 599
< BUSY
```

---

### 2.2 Real-Time Streaming Keying

#### `\push <text>`
Append characters to the live transmit buffer in **stream mode**.

- **Behavior**:
  - The single space immediately after `\push` is the command delimiter; **all spaces in `<text>` are preserved** (e.g., `\push  ` pushes a single word-space `' '`).
  - Never rejects with `BUSY`: if already transmitting, characters are seamlessly appended to the queue without dropping PTT.
  - Unsupported characters are silently ignored; ASCII letters are uppercased.
  - Leading spaces received while completely idle are ignored (they do not key PTT).
  - When the last character finishes in stream mode, PTT stays held for one inter-character gap (`3` dits) so continuous typing never chatters the PTT relay. If a space `' '` arrives during this tail, the gap extends smoothly to the exact `7`-dit ITU word space; if another character arrives, it begins at the exact `3`-dit boundary.
- **Replies**:
  - `OK`

```text
> \push C
< OK
> \push Q
< OK
> \push  
< OK
> \push DE
< OK
```

#### `\pop`
Remove the **last unsent queued character** from the transmit buffer (backspace / undo).

- **Behavior**:
  - Removes the tail character of the pending queue.
  - Cannot remove the character that is currently on the air (use `\abort` to stop active keying).
- **Replies**:
  - `OK` — one queued character was removed.
  - `EMPTY` — no unsent queued characters remain.

```text
> \pop
< OK
```

#### `\buf`
Query the current transmit buffer (the actively keying character, if any, followed by all queued characters).

- **Replies**:
  - `BUF <text>` — always prefixed with `BUF ` (so even a buffer starting with `!` cannot collide with push events). Empty buffer returns `BUF `.

```text
> \buf
< BUF Q DE
```

---

### 2.3 Keyer Control & Status

#### `\status`
Query whether the keyer is currently transmitting.

- **Replies**:
  - `IDLE` — not transmitting; PTT is off.
  - `BUSY` — transmitting (keying, spacing, or holding stream tail); PTT is on.

```text
> \status
< BUSY
```

#### `\wpm`
Query the current keying speed in words per minute (WPM).

- **Replies**:
  - `<n>` — current speed (e.g. `20` or `22.5`).

```text
> \wpm
< 20
```

#### `\wpm <n>`
Set the keying speed in WPM (`n` must be a finite positive number).

- **Behavior**:
  - Does **not** abort an active transmission; the new speed takes effect on the next character.
  - Broadcasts `!wpm <n>` to all subscribed clients.
- **Replies**:
  - `OK` — speed updated.
  - `ERR` — invalid value (non-numeric, `<= 0`, NaN, or infinity).

```text
> \wpm 24
< OK
```

#### `\abort`
Immediately stop keying, clear the entire transmit buffer, and release both key (DTR) and PTT (RTS).

- **Replies**:
  - `OK`

```text
> \abort
< OK
```

#### `\key <0|1>`
Directly control the CW carrier line in real time (used by physical paddles / external keyers such as `morse-keyer` + Pico paddle interface).

- **Accepted arguments**: `1` / `on` / `down` (key down); `0` / `off` / `up` (key up).
- **Behavior**:
  - `\key 1`: Immediately interrupts any automated batch/stream buffer (break-in priority), asserts PTT (RTS) and carrier (DTR), and broadcasts `!tx 1` / `!key 1`.
  - `\key 0`: Immediately releases carrier (DTR) and holds PTT (RTS) for `--ptt-hang-ms` (default `500` ms) so manual keying never chatters the relay between dits/dahs/words.
  - **Disconnect watchdog**: If the client holding `\key 1` disconnects unexpectedly, `server` immediately aborts and releases both DTR and RTS.
- **Replies**:
  - `OK` — applied.
  - `ERR` — invalid argument.

```text
> \key 1
< OK
> \key 0
< OK
```

#### `\bkdelay` / `\bkdelay <ms>`
Query or dynamically set the manual-keying PTT break-in delay (equivalent to rig `BK-DELAY`), i.e. how long PTT (RTS) stays held after `\key 0` before returning to RX.

- **Valid range**: `0`–`5000` ms (default `500` ms).
- **Behavior**:
  - Broadcasts `!bkdelay <ms>` to all subscribed clients when updated.
- **Replies**:
  - `\bkdelay` → `<ms>` (e.g. `500`)
  - `\bkdelay <ms>` → `OK` or `ERR`

```text
> \bkdelay
< 500
> \bkdelay 300
< OK
```

---

### 2.4 Rig CAT Queries (FT-710)

#### `\freq`
Query VFO-A frequency via FT-710 CAT command `FA;`.

- **Replies**:
  - `<hz>` — frequency in Hz as an integer string (e.g. `14025000`).
  - `` (empty line) — if `--no-rig` is set or CAT I/O fails.

```text
> \freq
< 14025000
```

#### `\mode`
Query main-band operating mode via FT-710 CAT command `MD0;`.

- **Replies**:
  - Mode string: `LSB`, `USB`, `CW-U`, `FM`, `AM`, `RTTY-L`, `CW-L`, `DATA-L`, `RTTY-U`, `DATA-FM`, `FM-N`, `DATA-U`, `AM-N`, `PSK`, `DATA-FM-N`.
  - `` (empty line) — if `--no-rig` is set, mode code is unknown, or CAT I/O fails.

```text
> \mode
< CW-U
```

---

### 2.5 Event Subscription

#### `\subscribe`
Enable asynchronous push events on the current TCP connection.

- **Behavior**:
  - Replies `OK`, immediately followed by a full state snapshot:
    - `!wpm <n>`
    - `!bkdelay <ms>`
    - `!tx <0|1>`
    - `!key <0|1>`
    - `!buf <text>`
  - Subsequent state changes are pushed automatically as `!` lines.
- **Replies**:
  - `OK` (followed by snapshot events)

#### `\unsubscribe`
Disable asynchronous push events on the current TCP connection.

- **Replies**:
  - `OK`

---

## 3. Asynchronous Push Events

Only sent to connections that have called `\subscribe`. Every event line starts with `!`.

| Event Line | Meaning |
|---|---|
| `!buf <text>` | Current transmit buffer changed (character pushed, popped, finished, or aborted). Payload starts after the single space; empty buffer is `!buf `. |
| `!done <ch>` | Single character `<ch>` finished transmitting (including `' '` after a word space completes: `!done  `). |
| `!tx <0\|1>` | PTT / TX state changed (`1` = TX active / BUSY, `0` = RX / IDLE). |
| `!key <0\|1>` | CW carrier key line state changed (`1` = key down, `0` = key up). |
| `!wpm <n>` | Keying speed changed (e.g. `!wpm 22`). |
| `!bkdelay <ms>` | Manual-keying PTT break-in delay changed (e.g. `!bkdelay 500`). |

### Example Streaming Session

```text
> \subscribe
< OK
< !wpm 20
< !tx 0
< !key 0
< !buf 

> \push CQ
< !buf CQ
< !tx 1
< OK
< !key 1
< !key 0
... (remaining dits/dahs of 'C') ...
< !done C
< !buf Q
... (3-dit inter-character gap, then 'Q') ...
< !done Q
< !buf 
... (3-dit stream tail, if nothing else typed) ...
< !tx 0
```

> Note: Because broadcast events and command replies can interleave asynchronously on a subscribed connection, clients should dispatch any line starting with `!` to their event handler and match all other lines FIFO against sent commands.

---

## 4. Supported Morse Characters

Case-insensitive ASCII letters, digits, space (`' '`), and ITU punctuation:

- **Letters**: `A`–`Z`
- **Digits**: `0`–`9`
- **Punctuation**: `.` `,` `?` `/` `@` `=` `(` `)` `-` `+` `:` `;` `"` `'` `!` `&`

Timing follows standard PARIS / ITU ratios (`1 unit = 1.2 / WPM` seconds):
- Dit = `1` unit, Dah = `3` units
- Intra-character gap = `1` unit
- Inter-character gap = `3` units
- Inter-word gap (`' '`) = `7` units (additional consecutive spaces add `4` units each)

---

## 5. Server CLI Options

```text
server [OPTIONS]

  --serial <PATH>        Serial device for CW keying [default: auto-detect FT-710 CP2105 if01]
  --line <dtr|rts>       Keying line (carrier) [default: dtr]
  --ptt-line <rts|dtr|off>  PTT line (TX hold) [default: rts]
  --invert               Invert line polarity (active low)
  --dry-run              Do not open keying serial port (testing / practice)
  --addr <ADDR>          TCP listen address [default: 127.0.0.1]
  --port <PORT>          TCP listen port [default: 6789]
  --wpm <WPM>            Initial keying speed [default: 20]
  --rig-device <PATH>    Rig CAT serial device [default: auto-detect FT-710 CP2105 if00]
  --rig-baud <BAUD>      Rig CAT serial baud rate [default: 38400]
  --no-rig               Disable rig CAT control
  --ptt-hang-ms <MS>     PTT break-in delay in ms after manual `\key 0` (alias: `--bk-delay`) [default: 500]
  -v, --verbose          Log all API traffic, push events, and radio serial (CAT + DTR/RTS) activity
```

> **Auto-detection & Hot-plug**: By default `server` automatically discovers the Yaesu FT-710's Silicon Labs CP2105 USB bridge (`VID=10c4, PID=ea70`, `if00` = Enhanced COM CAT, `if01` = Standard COM CW keyer), starts cleanly even if the rig is unplugged, and automatically reconnects across USB unplug/replug or `/dev/ttyUSB*` renumbering.
