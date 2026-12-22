//! Pure, deterministic character-level Morse keying engine built on `keyer_lib::player::Player`.
//!
//! Feeding one character at a time into `Player` gives us:
//! - Exact character completion events (so clients can delete each char from their input buffer).
//! - Unbounded transmit queue length (avoids `Player`'s 128-element internal limit).
//! - Mid-transmission WPM updates taking effect cleanly on the next character without aborting.
//! - Backspace (`pop_queued`) on unsent characters without disturbing the active character.
//! - Zero-hang PTT release for batch messages (`not1mm`), and seamless 3-dit tail / 7-dit word
//!   spacing with continuous PTT for live keyboard streaming (`morse-keyer`).

use std::collections::VecDeque;

use keyer_lib::player::{KeyEvent, Player, State};

use crate::morse::{morse_code, normalize_batch, normalize_char};

/// How PTT release behaves when the transmit queue drains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxMode {
    /// One-shot message (`<text>` / `\send`): drop PTT immediately after the final element.
    Batch,
    /// Live keyboard stream (`\push`): hold PTT for one inter-character gap (3 dits) so
    /// continuous typing never chatters the PTT relay.
    Stream,
}

/// Default PTT hold time (microseconds) after manual `\key 0` before releasing PTT back to RX.
pub const DEFAULT_MANUAL_PTT_HANG_US: u64 = 500_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Keying,
    InterCharGap { start: u64, until: u64 },
    WordSpace { until: u64 },
    StreamTail { start: u64, until: u64 },
    /// Direct manual keying active (`\key 1`): PTT and carrier are both ON.
    ManualKeyDown,
    /// PTT hold tail after `\key 0`: carrier OFF, PTT stays ON until `until` expires.
    ManualTail { until: Option<u64> },
}

/// Returned by `KeyerEngine::send_batch` when a transmission is already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusyError;

/// Hardware and state deltas produced by a command or tick.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EngineDelta {
    /// New carrier key state (`Some(true)` = key down, `Some(false)` = key up).
    pub key_changed: Option<bool>,
    /// New PTT / TX state (`Some(true)` = TX on, `Some(false)` = RX).
    pub tx_changed: Option<bool>,
    /// Characters that finished transmitting during this step.
    pub completed: Vec<char>,
    /// True if `KeyerEngine::buffer()` changed.
    pub buffer_changed: bool,
}

pub struct KeyerEngine {
    player: Player,
    wpm: f64,
    manual_ptt_hang_us: u64,
    mode: TxMode,
    phase: Phase,
    current: Option<char>,
    queue: VecDeque<char>,
    key_down: bool,
    tx_active: bool,
}

impl KeyerEngine {
    pub fn new(wpm: f64) -> Self {
        Self::with_manual_ptt_hang(wpm, DEFAULT_MANUAL_PTT_HANG_US)
    }

    pub fn with_manual_ptt_hang(wpm: f64, manual_ptt_hang_us: u64) -> Self {
        Self {
            player: Player::new(wpm),
            wpm,
            manual_ptt_hang_us,
            mode: TxMode::Batch,
            phase: Phase::Idle,
            current: None,
            queue: VecDeque::new(),
            key_down: false,
            tx_active: false,
        }
    }

    pub fn wpm(&self) -> f64 {
        self.wpm
    }

    pub fn manual_ptt_hang_ms(&self) -> u64 {
        self.manual_ptt_hang_us / 1_000
    }

    pub fn set_manual_ptt_hang_ms(&mut self, ms: u64) {
        self.manual_ptt_hang_us = ms.saturating_mul(1_000);
    }

    pub fn is_busy(&self) -> bool {
        self.tx_active
    }

    pub fn is_key_down(&self) -> bool {
        self.key_down
    }

    /// Current transmit buffer: the currently transmitting character (if any) followed by queued chars.
    pub fn buffer(&self) -> String {
        let mut s = String::with_capacity(self.queue.len() + usize::from(self.current.is_some()));
        if let Some(ch) = self.current {
            s.push(ch);
        }
        s.extend(self.queue.iter());
        s
    }

    /// Update speed without aborting an active transmission; takes effect on the next character.
    pub fn set_wpm(&mut self, wpm: f64) -> bool {
        if !wpm.is_finite() || wpm <= 0.0 {
            return false;
        }
        self.wpm = wpm;
        true
    }

    /// One-shot batch send (`not1mm` style). Rejects with `Err(BusyError)` if already busy.
    pub fn send_batch(&mut self, text: &str) -> Result<EngineDelta, BusyError> {
        if self.tx_active {
            return Err(BusyError);
        }
        let chars = normalize_batch(text);
        if chars.is_empty() {
            return Ok(EngineDelta::default());
        }
        self.queue.extend(chars);
        self.mode = TxMode::Batch;
        self.tx_active = true;
        Ok(EngineDelta {
            key_changed: None,
            tx_changed: Some(true),
            completed: Vec::new(),
            buffer_changed: true,
        })
    }

    /// Append text to the live transmit queue (`morse-keyer` style). Never rejects on busy.
    pub fn push_stream(&mut self, text: &str) -> EngineDelta {
        let mut delta = EngineDelta::default();
        let mut pushed_any = false;

        for raw_ch in text.chars() {
            let Some(ch) = normalize_char(raw_ch) else {
                continue;
            };
            // Ignore leading spaces when completely idle so tapping Space doesn't key PTT.
            if ch == ' ' && self.phase == Phase::Idle && self.queue.is_empty() {
                continue;
            }
            self.queue.push_back(ch);
            pushed_any = true;
        }

        if pushed_any {
            self.mode = TxMode::Stream;
            delta.buffer_changed = true;
            if !self.tx_active {
                self.tx_active = true;
                delta.tx_changed = Some(true);
            }
        }

        delta
    }

    /// Remove the last *unsent* queued character (backspace). Cannot undo the active character.
    pub fn pop_queued(&mut self) -> Option<EngineDelta> {
        self.queue.pop_back()?;
        let mut delta = EngineDelta {
            buffer_changed: true,
            ..Default::default()
        };
        if self.phase == Phase::Idle && self.queue.is_empty() && self.tx_active {
            self.tx_active = false;
            delta.tx_changed = Some(false);
        }
        Some(delta)
    }

    /// Direct manual CW keying (`\key 1` / `\key 0`) for physical paddles / external keyers.
    ///
    /// - `on = true`: interrupts any automated batch/stream message (break-in priority),
    ///   turns PTT + carrier ON immediately.
    /// - `on = false`: turns carrier OFF immediately and holds PTT for `manual_ptt_hang_us`
    ///   so continuous manual keying never chatters the PTT relay.
    pub fn manual_key(&mut self, on: bool) -> EngineDelta {
        let mut delta = EngineDelta::default();

        if on {
            let had_buf = self.current.is_some() || !self.queue.is_empty();
            if had_buf {
                self.player = Player::new(self.wpm);
                self.current = None;
                self.queue.clear();
                delta.buffer_changed = true;
            }
            self.phase = Phase::ManualKeyDown;
            if !self.tx_active {
                self.tx_active = true;
                delta.tx_changed = Some(true);
            }
            if !self.key_down {
                self.key_down = true;
                delta.key_changed = Some(true);
            }
        } else if self.phase == Phase::ManualKeyDown {
            self.phase = Phase::ManualTail { until: None };
            if self.key_down {
                self.key_down = false;
                delta.key_changed = Some(false);
            }
        }

        delta
    }

    /// Immediately stop keying, clear the buffer, and release key + PTT.
    pub fn abort(&mut self) -> EngineDelta {
        let had_buf = self.current.is_some() || !self.queue.is_empty();
        let was_key = self.key_down;
        let was_tx = self.tx_active;

        self.player = Player::new(self.wpm);
        self.phase = Phase::Idle;
        self.current = None;
        self.queue.clear();
        self.key_down = false;
        self.tx_active = false;

        EngineDelta {
            key_changed: was_key.then_some(false),
            tx_changed: was_tx.then_some(false),
            completed: Vec::new(),
            buffer_changed: had_buf,
        }
    }

    /// Advance the keying state machine to `now_us` (monotonic microseconds).
    pub fn tick(&mut self, now_us: u64) -> EngineDelta {
        let mut delta = EngineDelta::default();

        match self.phase {
            Phase::Idle => {
                // Drop any stray leading spaces while idle.
                while self.queue.front() == Some(&' ') {
                    self.queue.pop_front();
                    delta.buffer_changed = true;
                }
                if let Some(ch) = self.queue.pop_front() {
                    self.start_char(ch, now_us, &mut delta);
                } else if self.tx_active {
                    self.finish_tx(&mut delta);
                }
            }
            Phase::Keying => {
                if let Some(ev) = self.player.tick(now_us) {
                    let on = ev == KeyEvent::On;
                    if self.key_down != on {
                        self.key_down = on;
                        delta.key_changed = Some(on);
                    }
                }
                if self.player.state() == &State::Idle {
                    if self.key_down {
                        self.key_down = false;
                        delta.key_changed = Some(false);
                    }
                    if let Some(done_ch) = self.current.take() {
                        delta.completed.push(done_ch);
                        delta.buffer_changed = true;
                    }
                    let unit = self.unit_us();
                    match self.queue.front() {
                        Some(&' ') => {
                            self.current = self.queue.pop_front();
                            self.phase = Phase::WordSpace {
                                until: now_us + 7 * unit,
                            };
                        }
                        Some(_) => {
                            self.phase = Phase::InterCharGap {
                                start: now_us,
                                until: now_us + 3 * unit,
                            };
                        }
                        None => match self.mode {
                            TxMode::Batch => self.finish_tx(&mut delta),
                            TxMode::Stream => {
                                self.phase = Phase::StreamTail {
                                    start: now_us,
                                    until: now_us + 3 * unit,
                                };
                            }
                        },
                    }
                }
            }
            Phase::InterCharGap { start, until } => {
                if self.queue.front() == Some(&' ') {
                    let unit = self.unit_us();
                    self.current = self.queue.pop_front();
                    self.phase = Phase::WordSpace {
                        until: start + 7 * unit,
                    };
                } else if now_us >= until {
                    if let Some(ch) = self.queue.pop_front() {
                        self.start_char(ch, now_us, &mut delta);
                    } else {
                        self.finish_tx(&mut delta);
                    }
                }
            }
            Phase::StreamTail { start, until } => {
                if self.queue.front() == Some(&' ') {
                    let unit = self.unit_us();
                    self.current = self.queue.pop_front();
                    self.phase = Phase::WordSpace {
                        until: start + 7 * unit,
                    };
                } else if now_us >= until {
                    if let Some(ch) = self.queue.pop_front() {
                        self.start_char(ch, now_us, &mut delta);
                    } else {
                        self.finish_tx(&mut delta);
                    }
                }
            }
            Phase::WordSpace { until } => {
                if now_us >= until {
                    if let Some(done_ch) = self.current.take() {
                        delta.completed.push(done_ch);
                        delta.buffer_changed = true;
                    }
                    match self.queue.front() {
                        Some(&' ') => {
                            let unit = self.unit_us();
                            self.current = self.queue.pop_front();
                            self.phase = Phase::WordSpace {
                                until: now_us + 4 * unit,
                            };
                        }
                        Some(_) => {
                            let ch = self.queue.pop_front().unwrap();
                            self.start_char(ch, now_us, &mut delta);
                        }
                        None => self.finish_tx(&mut delta),
                    }
                }
            }
            Phase::ManualKeyDown => {
                // Held until `\key 0` or `\abort`.
            }
            Phase::ManualTail { until } => {
                if !self.queue.is_empty() {
                    // User started typing during paddle PTT hang: transition cleanly to keying.
                    while self.queue.front() == Some(&' ') {
                        self.queue.pop_front();
                        delta.buffer_changed = true;
                    }
                    if let Some(ch) = self.queue.pop_front() {
                        self.start_char(ch, now_us, &mut delta);
                    }
                } else {
                    match until {
                        None => {
                            self.phase = Phase::ManualTail {
                                until: Some(now_us + self.manual_ptt_hang_us),
                            };
                        }
                        Some(end) if now_us >= end => {
                            self.finish_tx(&mut delta);
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        delta
    }

    fn unit_us(&self) -> u64 {
        (1.2 / self.wpm * 1_000_000.0) as u64
    }

    fn start_char(&mut self, ch: char, now_us: u64, delta: &mut EngineDelta) {
        let Some(code) = morse_code(ch) else {
            return;
        };
        self.current = Some(ch);
        self.player = Player::new(self.wpm);
        self.player.set_code(code);
        self.phase = Phase::Keying;
        if !self.tx_active {
            self.tx_active = true;
            delta.tx_changed = Some(true);
        }
        // First tick transitions Player Idle -> PlayingElement; second tick sets key_state = true
        // at the exact same timestamp so KeyEvent::On fires immediately at `now_us`.
        let _ = self.player.tick(now_us);
        if let Some(KeyEvent::On) = self.player.tick(now_us) {
            if !self.key_down {
                self.key_down = true;
                delta.key_changed = Some(true);
            }
        }
    }

    fn finish_tx(&mut self, delta: &mut EngineDelta) {
        self.phase = Phase::Idle;
        if self.key_down {
            self.key_down = false;
            delta.key_changed = Some(false);
        }
        if self.tx_active {
            self.tx_active = false;
            delta.tx_changed = Some(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SimTrace {
        end_us: u64,
        keys: Vec<(u64, bool)>,
        done: Vec<(u64, char)>,
        txs: Vec<(u64, bool)>,
    }

    /// Step engine forward in 200us increments until idle.
    fn run_until_idle(engine: &mut KeyerEngine, start_us: u64, max_us: u64) -> SimTrace {
        let mut now = start_us;
        let mut keys = Vec::new();
        let mut done = Vec::new();
        let mut txs = Vec::new();
        while now <= max_us {
            let d = engine.tick(now);
            if let Some(k) = d.key_changed {
                keys.push((now, k));
            }
            for ch in d.completed {
                done.push((now, ch));
            }
            if let Some(tx) = d.tx_changed {
                txs.push((now, tx));
            }
            if !engine.is_busy() {
                break;
            }
            now += 200;
        }
        SimTrace {
            end_us: now,
            keys,
            done,
            txs,
        }
    }

    #[test]
    fn batch_mode_exact_timing_and_zero_hang() {
        // 20 WPM -> 1 dit = 60_000 us.
        // "E T" -> E (1 dit = 60ms), word space (7 dits = 420ms), T (3 dits = 180ms).
        let mut eng = KeyerEngine::new(20.0);
        let d0 = eng.send_batch("e t ").unwrap();
        assert_eq!(d0.tx_changed, Some(true));
        assert_eq!(eng.buffer(), "E T");
        // Busy rejects another batch send
        assert!(eng.send_batch("A").is_err());

        let SimTrace {
            end_us,
            keys,
            done,
            txs,
        } = run_until_idle(&mut eng, 0, 2_000_000);
        assert!(!eng.is_busy());
        assert_eq!(eng.buffer(), "");

        // Key events: E on@0, E off@60200, T on@480200 (60200 + 420000), T off@660400
        assert_eq!(keys.len(), 4);
        assert_eq!(keys[0], (0, true));
        assert!(!keys[1].1);
        assert!((keys[1].0 as i64 - 60_000).abs() <= 400);
        assert!(keys[2].1);
        let word_gap = keys[2].0 - keys[1].0;
        assert!(
            (word_gap as i64 - 420_000).abs() <= 400,
            "word_gap was {word_gap}"
        );
        assert!(!keys[3].1);
        let t_dur = keys[3].0 - keys[2].0;
        assert!((t_dur as i64 - 180_000).abs() <= 400, "t_dur was {t_dur}");

        // Zero-hang PTT release: PTT turns off at the exact same tick as the last KeyEvent::Off!
        assert_eq!(txs, vec![(keys[3].0, false)]);
        assert_eq!(end_us, keys[3].0);

        let completed_str: String = done.iter().map(|(_, c)| *c).collect();
        assert_eq!(completed_str, "E T");
    }

    #[test]
    fn stream_mode_seamless_ptt_and_live_buffer_drain() {
        // 20 WPM -> 1 dit = 60_000 us, 3 dits = 180_000 us.
        let mut eng = KeyerEngine::new(20.0);

        // Leading space while idle is ignored
        let d = eng.push_stream(" ");
        assert!(!eng.is_busy());
        assert_eq!(eng.buffer(), "");
        assert!(!d.buffer_changed);

        // Push 'E' (1 dit)
        let d = eng.push_stream("e");
        assert_eq!(d.tx_changed, Some(true));
        assert_eq!(eng.buffer(), "E");

        // Tick past 'E' finishing (60.2ms) into StreamTail (at 100ms, still within 3-dit 180ms tail)
        let mut ptt_drops = 0;
        let mut done = Vec::new();
        for t in (0..=100_000).step_by(200) {
            let delta = eng.tick(t);
            if delta.tx_changed == Some(false) {
                ptt_drops += 1;
            }
            done.extend(delta.completed);
        }
        assert_eq!(done, vec!['E']);
        assert_eq!(eng.buffer(), ""); // 'E' already removed from input buffer!
        assert!(eng.is_busy()); // PTT still held in StreamTail
        assert_eq!(ptt_drops, 0);

        // User types 'T' at 100ms -> should start at 60.2ms + 180ms = 240.2ms with ZERO PTT drop!
        eng.push_stream("t");
        assert_eq!(eng.buffer(), "T");

        let SimTrace {
            keys,
            done: done2,
            txs,
            ..
        } = run_until_idle(&mut eng, 100_200, 1_500_000);
        assert_eq!(done2.len(), 1);
        assert_eq!(done2[0].1, 'T');
        assert_eq!(txs.len(), 1);
        assert!(!txs[0].1); // PTT dropped only ONCE, after final StreamTail
        // T started around 240_200 us
        assert!((keys[0].0 as i64 - 240_200).abs() <= 400);
    }

    #[test]
    fn pop_queued_removes_unsent_but_not_active_char() {
        let mut eng = KeyerEngine::new(20.0);
        eng.push_stream("CQD");
        assert_eq!(eng.buffer(), "CQD");

        // Start transmitting 'C'
        eng.tick(0);
        assert_eq!(eng.buffer(), "CQD");

        // Pop 'D', then 'Q'
        assert!(eng.pop_queued().is_some());
        assert_eq!(eng.buffer(), "CQ");
        assert!(eng.pop_queued().is_some());
        assert_eq!(eng.buffer(), "C");

        // Cannot pop active 'C'
        assert!(eng.pop_queued().is_none());
        assert_eq!(eng.buffer(), "C");
    }

    #[test]
    fn set_wpm_mid_tx_does_not_abort() {
        let mut eng = KeyerEngine::new(20.0);
        eng.push_stream("EE");
        eng.tick(0);
        assert!(eng.is_busy());
        assert!(eng.set_wpm(40.0));
        assert!(eng.is_busy());
        assert_eq!(eng.buffer(), "EE");

        let SimTrace { keys, done, .. } = run_until_idle(&mut eng, 200, 1_000_000);
        let s: String = done.iter().map(|(_, c)| *c).collect();
        assert_eq!(s, "EE");
        // Second E at 40 WPM should have dit duration ~30ms (not 60ms)
        let second_e_dur = keys[2].0 - keys[1].0;
        assert!(
            (second_e_dur as i64 - 30_000).abs() <= 600,
            "second E dur was {second_e_dur}"
        );
    }

    #[test]
    fn abort_clears_buffer_and_releases_ptt_and_key() {
        let mut eng = KeyerEngine::new(20.0);
        eng.push_stream("CQ DE");
        eng.tick(0);
        assert!(eng.is_key_down());
        assert!(eng.is_busy());

        let d = eng.abort();
        assert_eq!(d.key_changed, Some(false));
        assert_eq!(d.tx_changed, Some(false));
        assert!(d.buffer_changed);
        assert!(!eng.is_busy());
        assert!(!eng.is_key_down());
        assert_eq!(eng.buffer(), "");
    }

    #[test]
    fn manual_key_break_in_and_ptt_hang() {
        let mut eng = KeyerEngine::with_manual_ptt_hang(20.0, 200_000);
        eng.push_stream("CQ DE");
        eng.tick(0);
        assert_eq!(eng.buffer(), "CQ DE");

        // Paddle press interrupts automated buffer immediately
        let d = eng.manual_key(true);
        assert!(d.buffer_changed);
        assert_eq!(eng.buffer(), "");
        assert!(eng.is_key_down());
        assert!(eng.is_busy());

        // Paddle release turns key off immediately, holds PTT for 200ms
        let d = eng.manual_key(false);
        assert_eq!(d.key_changed, Some(false));
        assert_eq!(d.tx_changed, None);
        assert!(!eng.is_key_down());
        assert!(eng.is_busy());

        // Tick at 100ms: starts hang deadline at 100_000 + 200_000 = 300_000
        let d = eng.tick(100_000);
        assert_eq!(d.tx_changed, None);
        assert!(eng.is_busy());

        // Still held at 250ms
        let d = eng.tick(250_000);
        assert_eq!(d.tx_changed, None);
        assert!(eng.is_busy());

        // Released at 300ms
        let d = eng.tick(300_000);
        assert_eq!(d.tx_changed, Some(false));
        assert!(!eng.is_busy());
    }
}
