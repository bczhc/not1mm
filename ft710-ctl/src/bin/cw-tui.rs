//! `cw-tui`: unified real-time CW station console for Yaesu FT-710 (`ft710-ctl`).
//!
//! Combines:
//! - Ultra-low-latency PipeWire/PulseAudio FT-710 RX audio pass-through & AGC-invariant CW Squelch
//! - Wayland `zwlr_layer_shell_v1` top-right red dot overlay (no-hang, click-through)
//! - Pico USB paddle interface (`keyer-lib` debouncer + Ultimatic/Iambic-B/Iambic-A/Straight)
//!   with downstream hardware outputs: `GP14` active-LOW PWM afterglow CW LED & `GP4` active-LOW TX charger control
//! - Lock-free low-latency PC sidetone (`cpal`) with sub-millisecond TCP reader sync
//! - Collapsible live keyboard Morse keyer (hidden by default, toggled anytime via `Ctrl+K`)

use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use ft710_ctl::audio::{Sidetone, SidetoneControl, SidetoneStyle, DEFAULT_TONE_HZ, DEFAULT_VOLUME};
use ft710_ctl::client::{ClientNotice, ServerClient};
use ft710_ctl::keyer::KeyerEngine;
use ft710_ctl::morse::normalize_char;
use ft710_ctl::overlay::{
    OverlayDot, DEFAULT_DOT_MARGIN_PX, DEFAULT_DOT_SIZE_PX, MAX_DOT_MARGIN_PX, MAX_DOT_SIZE_PX,
    MIN_DOT_MARGIN_PX, MIN_DOT_SIZE_PX,
};
use ft710_ctl::paddle::{PaddleMode, PaddleNotice, PaddleWorker, PicoOutputControl};
use ft710_ctl::protocol::{
    format_wpm, ServerEvent, BK_DELAY_STEP_MS, DEFAULT_ADDR, DEFAULT_BK_DELAY_MS, DEFAULT_PORT,
    MAX_BK_DELAY_MS, MAX_WPM, MIN_BK_DELAY_MS, MIN_WPM,
};
use ft710_ctl::rx_audio::{
    RxAudioConfig, RxAudioHandle, SharedRxAudio, DEFAULT_RX_SOURCE, MAX_VOL_SLIDER_PCT,
};
use ft710_ctl::rx_log::RxEventLogger;
use ft710_ctl::squelch::{
    SquelchMode, SquelchParams, DEFAULT_CW_PITCH_HZ, DEFAULT_HANG_MS, DEFAULT_LEVEL_THRESHOLD_DB,
    DEFAULT_PURITY_THRESHOLD_PCT, MAX_CW_PITCH_HZ, MAX_HANG_MS, MAX_LEVEL_THRESHOLD_DB,
    MAX_PURITY_THRESHOLD_PCT, MIN_CW_PITCH_HZ, MIN_HANG_MS, MIN_LEVEL_THRESHOLD_DB,
    MIN_PURITY_THRESHOLD_PCT,
};

const MAX_SENT_HISTORY: usize = 4096;

#[derive(Parser)]
#[command(
    name = "cw-tui",
    about = "Unified FT-710 CW Squelch, Wayland/Pico LED indicator, TX charger, and Morse keyer TUI"
)]
struct Cli {
    // ── Server & Keyer ────────────────────────────────────────────────────────
    /// ft710-ctl server host/IP address
    #[arg(long, default_value = DEFAULT_ADDR)]
    addr: String,

    /// ft710-ctl server TCP port
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Optionally set WPM on startup (otherwise inherits server's current WPM)
    #[arg(long)]
    wpm: Option<f64>,

    /// Optionally set paddle break-in delay in ms on startup (0..=5000, default 500)
    #[arg(long)]
    bk_delay: Option<u64>,

    /// Pico paddle/LED/charger serial device path (omit to auto-detect USB c0de:cafe)
    #[arg(long)]
    paddle: Option<String>,

    /// Disable Pico USB interface
    #[arg(long)]
    no_paddle: bool,

    /// Swap dit and dah paddles
    #[arg(long)]
    swap: bool,

    /// PC sidetone frequency in Hz
    #[arg(long, default_value_t = DEFAULT_TONE_HZ)]
    tone: u32,

    /// Initial PC sidetone synthesis style (pure, crisp, warm, buzzer, 8bit, chiptune, organ, bell, pluck, clicky, spark, submarine, flute, laser)
    #[arg(long, default_value = "pure")]
    tone_style: String,

    /// PC sidetone volume (0.0 ..= 1.0)
    #[arg(long, default_value_t = DEFAULT_VOLUME)]
    sidetone_vol: f32,

    /// Disable PC sidetone audio output
    #[arg(long)]
    no_sidetone: bool,

    /// Decode paddle dits/dahs and display them in the Sent panel
    #[arg(long)]
    decode_paddle: bool,

    /// Start with radio TX disabled (beep-only practice mode; toggle anytime with Ctrl+B)
    #[arg(long)]
    no_tx: bool,

    /// Start with the keyboard keyer panel visible (default: hidden; toggle with Ctrl+K)
    #[arg(long)]
    show_keyboard: bool,

    // ── RX Audio & CW Squelch ────────────────────────────────────────────────
    /// PulseAudio / PipeWire input source name
    #[arg(short, long, default_value = DEFAULT_RX_SOURCE)]
    source: String,

    /// PulseAudio / PipeWire output sink name (default: system default sink)
    #[arg(short = 'o', long)]
    sink: Option<String>,

    /// Disable PipeWire RX audio pass-through & squelch
    #[arg(long)]
    no_rx_audio: bool,

    /// RX audio sample rate in Hz
    #[arg(long, default_value_t = 48_000)]
    rate: u32,

    /// Target quantum / chunk size in frames (128 @ 48 kHz ≈ 2.67 ms)
    #[arg(long, default_value_t = 128)]
    frames: u32,

    /// CW squelch pitch frequency in Hz
    #[arg(short, long, default_value_t = DEFAULT_CW_PITCH_HZ)]
    pitch: f32,

    /// Initial squelch mode: purity (5-bin ±60 Hz), narrow (1-bin), or level (dBFS)
    #[arg(long, default_value = "purity")]
    squelch_mode: String,

    /// Initial squelch threshold (Purity/Narrow: 5..95 %, Level: -60..0 dBFS)
    #[arg(short, long, allow_hyphen_values = true)]
    threshold: Option<f32>,

    /// Squelch hang / hold time in ms
    #[arg(long, default_value_t = DEFAULT_HANG_MS)]
    hang: u32,

    /// Start with squelch bypassed (raw pass-through)
    #[arg(long)]
    bypass: bool,

    /// Start with RX output audio muted (detection, overlay, and Pico LED stay active)
    #[arg(long)]
    mute: bool,

    /// RX output linear gain multiplier (0.0..=4.0; overridden by --volume if set)
    #[arg(short, long, default_value_t = 1.0)]
    gain: f32,

    /// Initial RX output volume in percent (0..=200; overrides --gain)
    #[arg(long)]
    volume: Option<u32>,

    /// Start with the Wayland top-right red dot overlay disabled (toggle anytime with 'o')
    #[arg(long)]
    no_overlay: bool,

    /// Wayland overlay red dot diameter in logical pixels
    #[arg(long, default_value_t = DEFAULT_DOT_SIZE_PX)]
    dot_size: u32,

    /// Wayland overlay red dot margin from top-right screen edge in logical pixels
    #[arg(long, default_value_t = DEFAULT_DOT_MARGIN_PX)]
    dot_margin: i32,

    /// Path to JSONL log file for instantaneous RX threshold events (default: ~/.local/share/ft710-ctl/logs/rx-YYYY-MM-DD.jsonl)
    #[arg(long)]
    rx_log: Option<PathBuf>,

    /// Disable instantaneous RX threshold event logging
    #[arg(long)]
    no_rx_log: bool,

    /// Run without TUI (plain console mode for RX squelch, overlay, Pico paddle/LED/charger)
    #[arg(long)]
    headless: bool,

    /// Print periodic stats in headless mode
    #[arg(short, long)]
    verbose: bool,
}

// ── Local beep-only keyboard practice keyer (when Radio TX is OFF) ────────────

enum LocalCmd {
    Push(String),
    Pop,
    SetWpm(f64),
    Abort,
    Shutdown,
}

enum LocalNotice {
    Buf(String),
    Done(char),
    Key(bool),
    Active(bool),
}

struct LocalPracticeKeyer {
    cmd_tx: Sender<LocalCmd>,
    notice_rx: Receiver<LocalNotice>,
}

impl LocalPracticeKeyer {
    fn spawn(initial_wpm: f64, sidetone: SidetoneControl) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (notice_tx, notice_rx) = mpsc::channel();

        thread::spawn(move || {
            let mut engine = KeyerEngine::new(initial_wpm);
            let start = Instant::now();

            let emit = |eng: &KeyerEngine,
                        delta: ft710_ctl::keyer::EngineDelta,
                        st: &SidetoneControl,
                        tx: &Sender<LocalNotice>| {
                if let Some(on) = delta.key_changed {
                    st.set_local_key(on);
                    let _ = tx.send(LocalNotice::Key(on));
                }
                for ch in delta.completed {
                    let _ = tx.send(LocalNotice::Done(ch));
                }
                if delta.buffer_changed {
                    let _ = tx.send(LocalNotice::Buf(eng.buffer()));
                }
                if let Some(active) = delta.tx_changed {
                    let _ = tx.send(LocalNotice::Active(active));
                }
            };

            loop {
                let first_cmd = if engine.is_busy() {
                    match cmd_rx.try_recv() {
                        Ok(c) => Some(c),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    }
                } else {
                    match cmd_rx.recv() {
                        Ok(c) => Some(c),
                        Err(_) => return,
                    }
                };

                let mut pending_cmd = first_cmd;
                while let Some(cmd) = pending_cmd {
                    match cmd {
                        LocalCmd::Push(text) => {
                            let d = engine.push_stream(&text);
                            emit(&engine, d, &sidetone, &notice_tx);
                        }
                        LocalCmd::Pop => {
                            if let Some(d) = engine.pop_queued() {
                                emit(&engine, d, &sidetone, &notice_tx);
                            }
                        }
                        LocalCmd::SetWpm(wpm) => {
                            engine.set_wpm(wpm);
                        }
                        LocalCmd::Abort => {
                            let d = engine.abort();
                            emit(&engine, d, &sidetone, &notice_tx);
                        }
                        LocalCmd::Shutdown => {
                            sidetone.set_local_key(false);
                            return;
                        }
                    }
                    pending_cmd = cmd_rx.try_recv().ok();
                }

                if engine.is_busy() {
                    let now_us = start.elapsed().as_micros() as u64;
                    let d = engine.tick(now_us);
                    emit(&engine, d, &sidetone, &notice_tx);
                    thread::sleep(Duration::from_micros(200));
                }
            }
        });

        Self { cmd_tx, notice_rx }
    }

    fn push(&self, text: impl Into<String>) {
        let _ = self.cmd_tx.send(LocalCmd::Push(text.into()));
    }

    fn pop(&self) {
        let _ = self.cmd_tx.send(LocalCmd::Pop);
    }

    fn set_wpm(&self, wpm: f64) {
        let _ = self.cmd_tx.send(LocalCmd::SetWpm(wpm));
    }

    fn abort(&self) {
        let _ = self.cmd_tx.send(LocalCmd::Abort);
    }

    fn shutdown(&self) {
        let _ = self.cmd_tx.send(LocalCmd::Shutdown);
    }

    fn try_recv(&self) -> Option<LocalNotice> {
        self.notice_rx.try_recv().ok()
    }
}

// ── Terminal lifecycle guard ───────────────────────────────────────────────────

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

// ── TUI application state ──────────────────────────────────────────────────────

enum PaddleConnState {
    Disabled,
    Connected(String),
    Disconnected(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    None,
    Threshold,
    Volume,
    Hang,
}

struct App {
    // Keyer & Server state
    endpoint: String,
    connected: bool,
    conn_error: Option<String>,
    radio_tx_enabled: bool,
    keyboard_visible: bool,
    wpm: f64,
    bk_delay_ms: u64,
    swap: bool,
    tx: bool,
    local_tx: bool,
    server_key: bool,
    local_key: bool,
    paddle_key: bool,
    buffer: String,
    local_buffer: String,
    sent: String,
    decode_paddle: bool,
    paddle_code: String,
    paddle_conn: PaddleConnState,
    sidetone_available: bool,
    sidetone_error: Option<String>,
    rig_freq: String,
    rig_mode: String,

    // RX audio display metadata
    rx_source: String,
    rx_sink: String,
    rx_error: Option<String>,

    // Clickable / draggable regions (recomputed every draw)
    tx_badge_area: Rect,
    chg_badge_area: Rect,
    tone_badge_area: Rect,
    rx_state_area: Rect,
    rx_mute_area: Rect,
    dot_area: Rect,
    rx_mode_area: Rect,
    slider_area: Rect,
    vol_area: Rect,
    hang_area: Rect,
    floor_label_area: Rect,
    floor_off_area: Rect,
    floor_dim_area: Rect,
    dragging: DragTarget,

    notice: Option<(String, Instant)>,
    should_quit: bool,
}

impl App {
    fn new(
        cli: &Cli,
        endpoint: String,
        sidetone_result: Result<(), String>,
        rx_error: Option<String>,
    ) -> Self {
        let (sidetone_available, sidetone_error) = match sidetone_result {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        let rx_sink = cli.sink.clone().unwrap_or_else(|| "<default>".to_string());
        Self {
            endpoint,
            connected: false,
            conn_error: None,
            radio_tx_enabled: !cli.no_tx,
            keyboard_visible: cli.show_keyboard,
            wpm: cli.wpm.unwrap_or(20.0),
            bk_delay_ms: cli.bk_delay.unwrap_or(DEFAULT_BK_DELAY_MS),
            swap: cli.swap,
            tx: false,
            local_tx: false,
            server_key: false,
            local_key: false,
            paddle_key: false,
            buffer: String::new(),
            local_buffer: String::new(),
            sent: String::new(),
            decode_paddle: cli.decode_paddle,
            paddle_code: String::new(),
            paddle_conn: if !cli.no_paddle {
                PaddleConnState::Disconnected("searching...".to_string())
            } else {
                PaddleConnState::Disabled
            },
            sidetone_available,
            sidetone_error,
            rig_freq: String::new(),
            rig_mode: String::new(),

            rx_source: cli.source.clone(),
            rx_sink,
            rx_error,

            tx_badge_area: Rect::default(),
            chg_badge_area: Rect::default(),
            tone_badge_area: Rect::default(),
            rx_state_area: Rect::default(),
            rx_mute_area: Rect::default(),
            dot_area: Rect::default(),
            rx_mode_area: Rect::default(),
            slider_area: Rect::default(),
            vol_area: Rect::default(),
            hang_area: Rect::default(),
            floor_label_area: Rect::default(),
            floor_off_area: Rect::default(),
            floor_dim_area: Rect::default(),
            dragging: DragTarget::None,

            notice: None,
            should_quit: false,
        }
    }

    fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
        r.width > 0
            && r.height > 0
            && col >= r.x
            && col < r.x.saturating_add(r.width)
            && row >= r.y
            && row < r.y.saturating_add(r.height)
    }

    fn key_down(&self) -> bool {
        if self.radio_tx_enabled {
            self.paddle_key || self.server_key
        } else {
            self.paddle_key || self.local_key
        }
    }

    fn active_buffer(&self) -> &str {
        if self.radio_tx_enabled {
            &self.buffer
        } else {
            &self.local_buffer
        }
    }

    fn is_sending(&self) -> bool {
        if self.radio_tx_enabled {
            self.tx
        } else {
            self.local_tx || self.paddle_key
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>) {
        self.notice = Some((msg.into(), Instant::now()));
    }

    fn active_notice(&self) -> Option<&str> {
        self.notice.as_ref().and_then(|(msg, ts)| {
            if ts.elapsed() < Duration::from_secs(2) {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    fn push_sent(&mut self, ch: char) {
        self.sent.push(ch);
        if self.sent.len() > MAX_SENT_HISTORY {
            let excess = self.sent.len() - MAX_SENT_HISTORY;
            let cut = self
                .sent
                .char_indices()
                .find(|(idx, _)| *idx >= excess)
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            self.sent.drain(..cut);
        }
    }

    fn handle_server_notice(
        &mut self,
        notice: ClientNotice,
        sidetone: &SidetoneControl,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        rx_logger: Option<&RxEventLogger>,
    ) {
        match notice {
            ClientNotice::Connected => {
                self.connected = true;
                self.conn_error = None;
            }
            ClientNotice::Disconnected(err) => {
                self.connected = false;
                self.conn_error = Some(err);
                if self.tx {
                    if let Some(log) = rx_logger {
                        log.log_tx(false);
                    }
                }
                self.tx = false;
                self.server_key = false;
                sidetone.set_server_key(false);
                self.buffer.clear();
            }
            ClientNotice::Event(ev) => match ev {
                ServerEvent::Buf(buf) => self.buffer = buf,
                ServerEvent::Done(ch) => {
                    if self.radio_tx_enabled {
                        self.push_sent(ch);
                    }
                }
                ServerEvent::Tx(on) => {
                    if self.tx != on {
                        if let Some(log) = rx_logger {
                            log.log_tx(on);
                        }
                    }
                    self.tx = on;
                }
                ServerEvent::Key(on) => self.server_key = on,
                ServerEvent::Wpm(wpm) => {
                    self.wpm = wpm;
                    local_keyer.set_wpm(wpm);
                    if let Some(p) = paddle {
                        p.update_config(wpm, PaddleMode::Ultimatic);
                    }
                }
                ServerEvent::BkDelay(ms) => {
                    self.bk_delay_ms = ms;
                }
            },
            ClientNotice::RigFreq(freq) => {
                if self.rig_freq != freq {
                    self.rig_freq = freq;
                    if let Some(log) = rx_logger {
                        log.log_rig(self.rig_freq.parse::<u64>().ok(), &self.rig_mode);
                    }
                }
            }
            ClientNotice::RigMode(mode) => {
                if self.rig_mode != mode {
                    self.rig_mode = mode;
                    if let Some(log) = rx_logger {
                        log.log_rig(self.rig_freq.parse::<u64>().ok(), &self.rig_mode);
                    }
                }
            }
        }
    }

    fn handle_local_notice(&mut self, notice: LocalNotice) {
        match notice {
            LocalNotice::Buf(buf) => self.local_buffer = buf,
            LocalNotice::Done(ch) => {
                if !self.radio_tx_enabled {
                    self.push_sent(ch);
                }
            }
            LocalNotice::Key(on) => self.local_key = on,
            LocalNotice::Active(active) => self.local_tx = active,
        }
    }

    fn handle_paddle_notice(&mut self, notice: PaddleNotice, local_keyer: &LocalPracticeKeyer) {
        match notice {
            PaddleNotice::Connected(port) => {
                self.paddle_conn = PaddleConnState::Connected(port);
            }
            PaddleNotice::Disconnected(msg) => {
                self.paddle_conn = PaddleConnState::Disconnected(msg);
                self.paddle_key = false;
                self.paddle_code.clear();
            }
            PaddleNotice::Code(code) => {
                if self.decode_paddle {
                    self.paddle_code = code;
                }
            }
            PaddleNotice::Decoded(ch) => {
                if self.decode_paddle {
                    self.push_sent(ch);
                }
            }
            PaddleNotice::Key(on) => {
                self.paddle_key = on;
                if on && !self.radio_tx_enabled && (self.local_tx || !self.local_buffer.is_empty())
                {
                    local_keyer.abort();
                }
            }
        }
    }

    // ── Keyer adjustments ─────────────────────────────────────────────────────

    fn adjust_wpm(
        &mut self,
        delta: f64,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
    ) {
        let next = (self.wpm + delta).round().clamp(MIN_WPM, MAX_WPM);
        if (next - self.wpm).abs() > 1e-6 {
            self.wpm = next;
            client.set_wpm(next);
            local_keyer.set_wpm(next);
            if let Some(p) = paddle {
                p.update_config(next, PaddleMode::Ultimatic);
            }
            self.set_notice(format!("WPM: {}", format_wpm(next)));
        }
    }

    fn adjust_bk_delay(&mut self, delta_ms: i64, client: &ServerClient) {
        let next = (self.bk_delay_ms as i64 + delta_ms)
            .clamp(MIN_BK_DELAY_MS as i64, MAX_BK_DELAY_MS as i64) as u64;
        if next != self.bk_delay_ms {
            self.bk_delay_ms = next;
            client.set_bk_delay(next);
            self.set_notice(format!("BK-DELAY: {next} ms"));
        }
    }

    fn adjust_sidetone_volume(&mut self, delta_pct: i32, sidetone: &SidetoneControl) {
        let pct = sidetone.adjust_volume_pct(delta_pct);
        self.set_notice(format!("Sidetone volume: {pct}%"));
    }

    fn toggle_radio_tx(
        &mut self,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
    ) {
        self.radio_tx_enabled = !self.radio_tx_enabled;
        sidetone.set_tx_enabled(self.radio_tx_enabled);
        if let Some(p) = paddle {
            p.set_tx_enabled(self.radio_tx_enabled);
        }
        if self.radio_tx_enabled {
            local_keyer.abort();
            sidetone.set_local_key(false);
            self.local_key = false;
            self.local_tx = false;
            self.local_buffer.clear();
            self.set_notice("Radio TX ON (live)");
        } else {
            client.abort();
            local_keyer.set_wpm(self.wpm);
            self.set_notice("Radio TX OFF (beep only)");
        }
    }

    fn abort_tx(
        &mut self,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
    ) {
        if self.radio_tx_enabled {
            client.abort();
        }
        local_keyer.abort();
        if let Some(p) = paddle {
            p.abort();
        }
        sidetone.set_paddle_key(false);
        sidetone.set_local_key(false);
        sidetone.set_server_key(false);
        sidetone.release_paddle_ownership();
        self.paddle_key = false;
        self.local_key = false;
        self.local_tx = false;
        self.server_key = false;
        self.set_notice(if self.radio_tx_enabled {
            "Aborted TX"
        } else {
            "Aborted"
        });
    }

    fn cycle_sidetone_style(&mut self, sidetone: &SidetoneControl, forward: bool) {
        let style = if forward {
            sidetone.next_style()
        } else {
            sidetone.prev_style()
        };
        let idx = style as usize + 1;
        let total = SidetoneStyle::ALL.len();
        self.set_notice(format!(
            "Tone [{idx}/{total}]: {} — {}",
            style.label(),
            style.description()
        ));
    }

    fn toggle_charger_mode(&mut self, pico_out: &PicoOutputControl) {
        let forced = pico_out.toggle_charger_force_on();
        self.set_notice(if forced {
            "Charger: ON (forced)"
        } else {
            "Charger: AUTO (TX)"
        });
    }

    // ── RX Audio adjustments ──────────────────────────────────────────────────

    fn adjust_rx_threshold(shared: &SharedRxAudio, coarse: bool, positive: bool) {
        let sign = if positive { 1 } else { -1 };
        let mode = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
        match mode {
            SquelchMode::Purity | SquelchMode::Narrow => {
                let step = if coarse { 50 } else { 10 } * sign;
                let cur = shared.purity_thresh_x10.load(Ordering::Relaxed);
                let next = (cur + step).clamp(
                    (MIN_PURITY_THRESHOLD_PCT * 10.0) as i32,
                    (MAX_PURITY_THRESHOLD_PCT * 10.0) as i32,
                );
                shared.purity_thresh_x10.store(next, Ordering::Relaxed);
            }
            SquelchMode::Level => {
                let step = if coarse { 20 } else { 5 } * sign;
                let cur = shared.level_thresh_x10.load(Ordering::Relaxed);
                let next = (cur + step).clamp(
                    (MIN_LEVEL_THRESHOLD_DB * 10.0) as i32,
                    (MAX_LEVEL_THRESHOLD_DB * 10.0) as i32,
                );
                shared.level_thresh_x10.store(next, Ordering::Relaxed);
            }
        }
    }

    fn set_rx_threshold_from_column(&self, col: u16, shared: &SharedRxAudio) {
        if self.slider_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.slider_area.x)
            .min(self.slider_area.width - 1);
        let frac = rel as f32 / (self.slider_area.width - 1) as f32;
        let mode = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
        match mode {
            SquelchMode::Purity | SquelchMode::Narrow => {
                let pct = (frac * 100.0)
                    .clamp(MIN_PURITY_THRESHOLD_PCT, MAX_PURITY_THRESHOLD_PCT)
                    .round();
                shared
                    .purity_thresh_x10
                    .store((pct * 10.0) as i32, Ordering::Relaxed);
            }
            SquelchMode::Level => {
                let db = MIN_LEVEL_THRESHOLD_DB
                    + frac * (MAX_LEVEL_THRESHOLD_DB - MIN_LEVEL_THRESHOLD_DB);
                let snapped = (db * 2.0).round() * 5.0;
                shared
                    .level_thresh_x10
                    .store(snapped as i32, Ordering::Relaxed);
            }
        }
    }

    fn adjust_rx_pitch(shared: &SharedRxAudio, delta_hz: i32) {
        let cur = shared.pitch_hz.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_hz).clamp(MIN_CW_PITCH_HZ as i32, MAX_CW_PITCH_HZ as i32) as u32;
        shared.pitch_hz.store(next, Ordering::Relaxed);
    }

    fn adjust_rx_hang(shared: &SharedRxAudio, delta_ms: i32) {
        let cur = shared.hang_ms.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_ms).clamp(MIN_HANG_MS as i32, MAX_HANG_MS as i32) as u32;
        shared.hang_ms.store(next, Ordering::Relaxed);
    }

    fn set_rx_hang_from_column(&self, col: u16, shared: &SharedRxAudio) {
        if self.hang_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.hang_area.x)
            .min(self.hang_area.width - 1);
        let frac = rel as f32 / (self.hang_area.width - 1) as f32;
        let ms = MIN_HANG_MS as f32 + frac * (MAX_HANG_MS - MIN_HANG_MS) as f32;
        let snapped = ((ms / 50.0).round() as u32 * 50).clamp(MIN_HANG_MS, MAX_HANG_MS);
        shared.hang_ms.store(snapped, Ordering::Relaxed);
    }

    fn adjust_rx_gain(shared: &SharedRxAudio, delta_x100: i32) {
        let cur = shared.gain_x100.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_x100).clamp(0, 400) as u32;
        shared.gain_x100.store(next, Ordering::Relaxed);
    }

    fn set_rx_volume_from_column(&self, col: u16, shared: &SharedRxAudio) {
        if self.vol_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.vol_area.x)
            .min(self.vol_area.width - 1);
        let frac = rel as f32 / (self.vol_area.width - 1) as f32;
        let pct = frac * MAX_VOL_SLIDER_PCT as f32;
        let snapped = ((pct / 5.0).round() as u32 * 5).min(MAX_VOL_SLIDER_PCT);
        shared.gain_x100.store(snapped, Ordering::Relaxed);
    }

    // ── Input event handling ──────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn handle_key(
        &mut self,
        key: KeyEvent,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
        pico_out: &PicoOutputControl,
        rx_shared: Option<&Arc<SharedRxAudio>>,
    ) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        // ── Unified global shortcuts (identical whether keyboard keyer is shown or hidden) ──
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return;
                }
                KeyCode::Char('k') => {
                    self.keyboard_visible = !self.keyboard_visible;
                    return;
                }
                KeyCode::Char('b') => {
                    self.toggle_radio_tx(client, paddle, local_keyer, sidetone);
                    return;
                }
                KeyCode::Char('m') => {
                    let muted = sidetone.toggle_mute();
                    self.set_notice(if muted {
                        "Sidetone muted"
                    } else {
                        "Sidetone unmuted"
                    });
                    return;
                }
                KeyCode::Char('r') => {
                    self.swap = !self.swap;
                    if let Some(p) = paddle {
                        p.set_swap(self.swap);
                    }
                    self.set_notice(if self.swap {
                        "Paddles swapped"
                    } else {
                        "Paddles normal"
                    });
                    return;
                }
                KeyCode::Char('l') => {
                    self.sent.clear();
                    self.paddle_code.clear();
                    self.set_notice("Cleared sent history");
                    return;
                }
                _ => {}
            }
        }

        // Unified Tab / Shift+Tab: ALWAYS cycle PC sidetone synthesis style regardless of KB visibility.
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Tab => {
                    self.cycle_sidetone_style(sidetone, !key.modifiers.contains(KeyModifiers::SHIFT));
                    return;
                }
                KeyCode::BackTab => {
                    self.cycle_sidetone_style(sidetone, false);
                    return;
                }
                _ => {}
            }
        }

        // Unified arrows: ALWAYS control WPM, Sidetone Vol, and BK-DELAY
        // regardless of keyboard keyer visibility!
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            match key.code {
                KeyCode::Up => {
                    self.adjust_bk_delay(BK_DELAY_STEP_MS as i64, client);
                    return;
                }
                KeyCode::Down => {
                    self.adjust_bk_delay(-(BK_DELAY_STEP_MS as i64), client);
                    return;
                }
                KeyCode::Left => {
                    self.adjust_sidetone_volume(-10, sidetone);
                    return;
                }
                KeyCode::Right => {
                    self.adjust_sidetone_volume(10, sidetone);
                    return;
                }
                _ => {}
            }
        }

        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.adjust_wpm(1.0, client, paddle, local_keyer);
                    return;
                }
                KeyCode::Down => {
                    self.adjust_wpm(-1.0, client, paddle, local_keyer);
                    return;
                }
                KeyCode::PageUp => {
                    self.adjust_wpm(5.0, client, paddle, local_keyer);
                    return;
                }
                KeyCode::PageDown => {
                    self.adjust_wpm(-5.0, client, paddle, local_keyer);
                    return;
                }
                KeyCode::Left => {
                    self.adjust_sidetone_volume(-5, sidetone);
                    return;
                }
                KeyCode::Right => {
                    self.adjust_sidetone_volume(5, sidetone);
                    return;
                }
                _ => {}
            }
        }

        if self.keyboard_visible {
            self.handle_key_keyboard_mode(key, client, paddle, local_keyer, sidetone);
        } else {
            self.handle_key_rx_mode(key, pico_out, rx_shared);
        }
    }

    fn handle_key_keyboard_mode(
        &mut self,
        key: KeyEvent,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
    ) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    self.abort_tx(client, paddle, local_keyer, sidetone);
                }
                KeyCode::Char('d') => {
                    if self.active_buffer().is_empty() {
                        self.should_quit = true;
                    } else {
                        self.set_notice("Buffer not empty");
                    }
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                self.abort_tx(client, paddle, local_keyer, sidetone);
            }
            KeyCode::Backspace => {
                if self.radio_tx_enabled {
                    if self.connected {
                        client.pop();
                    }
                } else {
                    local_keyer.pop();
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                if self.radio_tx_enabled && !self.connected {
                    self.set_notice("Server disconnected (Ctrl+B for beep-only)");
                    return;
                }
                match normalize_char(c) {
                    Some(' ') if self.active_buffer().is_empty() && !self.is_sending() => {}
                    Some(norm) => {
                        if self.radio_tx_enabled {
                            sidetone.release_paddle_ownership();
                            client.push(norm.to_string());
                        } else {
                            local_keyer.push(norm.to_string());
                        }
                    }
                    None => {
                        self.set_notice(format!("Unsupported char: '{c}'"));
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_key_rx_mode(
        &mut self,
        key: KeyEvent,
        pico_out: &PicoOutputControl,
        rx_shared: Option<&Arc<SharedRxAudio>>,
    ) {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                // Hidden keyboard mode: Ctrl+C quits; Ctrl+D is ignored.
                KeyCode::Char('c') => self.should_quit = true,
                KeyCode::Char('d') => {}
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Char('c') if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.toggle_charger_mode(pico_out);
            }
            _ => {
                let Some(shared) = rx_shared else {
                    return;
                };
                match key.code {
                    KeyCode::Char('[') => Self::adjust_rx_threshold(shared, false, false),
                    KeyCode::Char(']') => Self::adjust_rx_threshold(shared, false, true),
                    KeyCode::Char('{') => Self::adjust_rx_threshold(shared, true, false),
                    KeyCode::Char('}') => Self::adjust_rx_threshold(shared, true, true),
                    KeyCode::Char(',') => Self::adjust_rx_hang(shared, -50),
                    KeyCode::Char('.') => Self::adjust_rx_hang(shared, 50),
                    KeyCode::Char('<') => Self::adjust_rx_pitch(shared, -10),
                    KeyCode::Char('>') => Self::adjust_rx_pitch(shared, 10),
                    KeyCode::Char('+') | KeyCode::Char('=') => Self::adjust_rx_gain(shared, 5),
                    KeyCode::Char('-') | KeyCode::Char('_') => Self::adjust_rx_gain(shared, -5),
                    KeyCode::Char(' ') => {
                        shared.bypass.fetch_xor(true, Ordering::Relaxed);
                        shared.sync_indicators();
                    }
                    KeyCode::Char('m') => {
                        shared.muted.fetch_xor(true, Ordering::Relaxed);
                    }
                    KeyCode::Char('o') => {
                        shared.overlay_enabled.fetch_xor(true, Ordering::Relaxed);
                        shared.sync_indicators();
                    }
                    _ => {}
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
        pico_out: &PicoOutputControl,
        rx_shared: Option<&Arc<SharedRxAudio>>,
    ) {
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            if Self::rect_contains(self.tx_badge_area, mouse.column, mouse.row) {
                self.toggle_radio_tx(client, paddle, local_keyer, sidetone);
                return;
            }
            if Self::rect_contains(self.chg_badge_area, mouse.column, mouse.row) {
                self.toggle_charger_mode(pico_out);
                return;
            }
            if Self::rect_contains(self.tone_badge_area, mouse.column, mouse.row) {
                self.cycle_sidetone_style(sidetone, true);
                return;
            }
        } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right))
            && Self::rect_contains(self.tone_badge_area, mouse.column, mouse.row)
        {
            self.cycle_sidetone_style(sidetone, false);
            return;
        }

        let Some(shared) = rx_shared else {
            return;
        };

        let in_thresh_y = mouse.row >= self.slider_area.y.saturating_sub(1)
            && mouse.row <= self.slider_area.y.saturating_add(1);
        let in_thresh_x = mouse.column >= self.slider_area.x
            && mouse.column < self.slider_area.x.saturating_add(self.slider_area.width);

        let in_vol_y = mouse.row == self.vol_area.y;
        let in_vol_x = mouse.column >= self.vol_area.x
            && mouse.column < self.vol_area.x.saturating_add(self.vol_area.width);

        let in_hang_y = mouse.row == self.hang_area.y;
        let in_hang_x = mouse.column >= self.hang_area.x
            && mouse.column < self.hang_area.x.saturating_add(self.hang_area.width);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if Self::rect_contains(self.floor_off_area, mouse.column, mouse.row) {
                    shared.soft_dim.store(false, Ordering::Relaxed);
                } else if Self::rect_contains(self.floor_dim_area, mouse.column, mouse.row) {
                    shared.soft_dim.store(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.floor_label_area, mouse.column, mouse.row) {
                    shared.soft_dim.fetch_xor(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.rx_state_area, mouse.column, mouse.row) {
                    shared.bypass.fetch_xor(true, Ordering::Relaxed);
                    shared.sync_indicators();
                } else if Self::rect_contains(self.rx_mute_area, mouse.column, mouse.row) {
                    shared.muted.fetch_xor(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.dot_area, mouse.column, mouse.row) {
                    shared.overlay_enabled.fetch_xor(true, Ordering::Relaxed);
                    shared.sync_indicators();
                } else if Self::rect_contains(self.rx_mode_area, mouse.column, mouse.row) {
                    let cur = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
                    shared.mode.store(cur.next().to_u8(), Ordering::Relaxed);
                } else if in_vol_x && in_vol_y {
                    self.dragging = DragTarget::Volume;
                    self.set_rx_volume_from_column(mouse.column, shared);
                } else if in_hang_x && in_hang_y {
                    self.dragging = DragTarget::Hang;
                    self.set_rx_hang_from_column(mouse.column, shared);
                } else if in_thresh_x && in_thresh_y {
                    self.dragging = DragTarget::Threshold;
                    self.set_rx_threshold_from_column(mouse.column, shared);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.dragging {
                DragTarget::Threshold => self.set_rx_threshold_from_column(mouse.column, shared),
                DragTarget::Volume => self.set_rx_volume_from_column(mouse.column, shared),
                DragTarget::Hang => self.set_rx_hang_from_column(mouse.column, shared),
                DragTarget::None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging = DragTarget::None;
            }
            MouseEventKind::ScrollUp => {
                if in_vol_y {
                    Self::adjust_rx_gain(shared, 5);
                } else if in_hang_y {
                    Self::adjust_rx_hang(shared, 50);
                } else {
                    Self::adjust_rx_threshold(shared, false, true);
                }
            }
            MouseEventKind::ScrollDown => {
                if in_vol_y {
                    Self::adjust_rx_gain(shared, -5);
                } else if in_hang_y {
                    Self::adjust_rx_hang(shared, -50);
                } else {
                    Self::adjust_rx_threshold(shared, false, false);
                }
            }
            _ => {}
        }
    }
}

// ── Rendering ──────────────────────────────────────────────────────────────────

fn format_freq_hz(freq: &str) -> String {
    let Ok(hz) = freq.parse::<u64>() else {
        return "--".to_string();
    };
    let mhz = hz / 1_000_000;
    let khz = (hz % 1_000_000) / 1_000;
    let tens_hz = (hz % 1_000) / 10;
    format!("{mhz}.{khz:03}.{tens_hz:02} MHz")
}

fn wrapped_scroll_offset(text: &str, inner_width: u16, inner_height: u16) -> u16 {
    if inner_width == 0 || inner_height == 0 {
        return 0;
    }
    let width = inner_width as usize;
    let total_lines = text
        .split('\n')
        .map(|line| {
            let len = line.chars().count();
            if len == 0 {
                1
            } else {
                len.div_ceil(width)
            }
        })
        .sum::<usize>();
    total_lines.saturating_sub(inner_height as usize) as u16
}

fn draw(
    f: &mut Frame,
    app: &mut App,
    sidetone: &SidetoneControl,
    pico_out: &PicoOutputControl,
    rx_shared: Option<&Arc<SharedRxAudio>>,
) {
    let chunks = if app.keyboard_visible {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),  // Unified Header
                Constraint::Length(10), // RX Squelch Panel
                Constraint::Min(4),     // Sent / Decoded
                Constraint::Length(4),  // Keyboard Input Buffer
                Constraint::Length(1),  // Footer
            ])
            .split(f.area())
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5), // Unified Header
                Constraint::Min(10),   // RX Squelch Panel
                Constraint::Length(1), // Footer
            ])
            .split(f.area())
    };

    let sep = Span::styled(" │ ", Style::default().fg(Color::DarkGray));

    // ── 1. Unified Header (3 lines) ───────────────────────────────────────────
    let tx_span = if !app.radio_tx_enabled {
        Span::styled(
            " ○ BEEP ONLY ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else if app.tx {
        Span::styled(
            " ● TX ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " ● RX ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    };

    let key_span = if app.key_down() {
        Span::styled(
            " KEY ● ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" KEY ○ ", Style::default().fg(Color::DarkGray))
    };

    let chg_forced = pico_out.is_charger_force_on();
    let chg_on = pico_out.is_charger_on();
    let chg_span = if chg_forced {
        Span::styled(
            " CHG:ON ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if chg_on {
        Span::styled(
            " CHG ● ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" CHG ○ ", Style::default().fg(Color::DarkGray))
    };

    let wpm_span = Span::styled(
        format!(" WPM: {} ", format_wpm(app.wpm)),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let bk_span = Span::styled(
        format!(" BK: {}ms ", app.bk_delay_ms),
        Style::default().fg(Color::Blue),
    );

    let tone_style_label = sidetone.style().label();
    let tone_span = if !app.sidetone_available {
        let label = match &app.sidetone_error {
            Some(e) if e == "disabled" => " Tone: OFF ".to_string(),
            Some(_) => " Tone: ERR ".to_string(),
            None => " Tone: OFF ".to_string(),
        };
        Span::styled(label, Style::default().fg(Color::DarkGray))
    } else if sidetone.is_muted() {
        Span::styled(
            format!(" Tone: {}% [{tone_style_label}] MUTE ", sidetone.volume_pct()),
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::styled(
            format!(" Tone: {}% [{tone_style_label}] ", sidetone.volume_pct()),
            Style::default().fg(Color::Green),
        )
    };

    let rig_text = if app.rig_freq.is_empty() && app.rig_mode.is_empty() {
        " Rig: -- ".to_string()
    } else {
        let fstr = format_freq_hz(&app.rig_freq);
        if app.rig_mode.is_empty() {
            format!(" Rig: {fstr} ")
        } else {
            format!(" Rig: {fstr} {} ", app.rig_mode)
        }
    };
    let rig_span = Span::styled(rig_text, Style::default().fg(Color::White));

    let hdr_x = chunks[0].x.saturating_add(1);
    let hdr_y1 = chunks[0].y.saturating_add(1);
    app.tx_badge_area = Rect {
        x: hdr_x,
        y: hdr_y1,
        width: tx_span.width() as u16,
        height: 1,
    };
    let chg_x = hdr_x
        .saturating_add(tx_span.width() as u16)
        .saturating_add(sep.width() as u16)
        .saturating_add(key_span.width() as u16)
        .saturating_add(sep.width() as u16);
    app.chg_badge_area = Rect {
        x: chg_x,
        y: hdr_y1,
        width: chg_span.width() as u16,
        height: 1,
    };
    let tone_x = chg_x
        .saturating_add(chg_span.width() as u16)
        .saturating_add(sep.width() as u16)
        .saturating_add(wpm_span.width() as u16)
        .saturating_add(sep.width() as u16)
        .saturating_add(bk_span.width() as u16)
        .saturating_add(sep.width() as u16);
    app.tone_badge_area = Rect {
        x: tone_x,
        y: hdr_y1,
        width: tone_span.width() as u16,
        height: 1,
    };

    // Header Row 2: RX Audio badges & settings
    let hdr_y2 = chunks[0].y.saturating_add(2);
    let row2 = if let Some(shared) = rx_shared {
        let params = shared.snapshot_params();
        let gate_open = shared.gate_open.load(Ordering::Relaxed);
        let threshold_hit = shared.threshold_hit.load(Ordering::Relaxed);
        let overlay_available = shared.has_overlay();
        let overlay_enabled = shared.overlay_enabled.load(Ordering::Relaxed);
        let led_on = pico_out.is_signal_led_on();
        let vol_pct = (params.output_gain * 100.0).round() as u32;

        let state_span = if params.bypass {
            Span::styled(
                " ● BYPASS ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else if gate_open {
            Span::styled(
                " ● OPEN   ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " ○ CLOSED ",
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let mute_span = if params.mute {
            Span::styled(
                " ✕ MUTED ",
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " ♪ SOUND ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let dot_span = if !overlay_available {
            Span::styled(" ○ DOT:N/A ", Style::default().fg(Color::DarkGray))
        } else if !overlay_enabled {
            Span::styled(" ○ DOT:OFF ", Style::default().fg(Color::DarkGray))
        } else if params.bypass {
            Span::styled(" ○ DOT:BYP ", Style::default().fg(Color::DarkGray))
        } else if threshold_hit {
            Span::styled(
                " ● DOT:ON  ",
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " ○ DOT:ON  ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let led_span = if led_on {
            Span::styled(
                " ● LED ",
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(" ○ LED ", Style::default().fg(Color::DarkGray))
        };

        let mode_span = Span::styled(
            format!(" Mode: {} ", params.mode.label()),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
        let pitch_span = Span::styled(
            format!(" Pitch: {:.0}Hz ", params.pitch_hz),
            Style::default().fg(Color::Magenta),
        );
        let vol_span = Span::styled(
            format!(" Vol: {vol_pct}% "),
            Style::default().fg(if params.mute {
                Color::DarkGray
            } else {
                Color::White
            }),
        );

        let mut cx = hdr_x;
        app.rx_state_area = Rect {
            x: cx,
            y: hdr_y2,
            width: state_span.width() as u16,
            height: 1,
        };
        cx = cx
            .saturating_add(state_span.width() as u16)
            .saturating_add(sep.width() as u16);
        app.rx_mute_area = Rect {
            x: cx,
            y: hdr_y2,
            width: mute_span.width() as u16,
            height: 1,
        };
        cx = cx
            .saturating_add(mute_span.width() as u16)
            .saturating_add(sep.width() as u16);
        app.dot_area = Rect {
            x: cx,
            y: hdr_y2,
            width: dot_span.width() as u16,
            height: 1,
        };
        cx = cx
            .saturating_add(dot_span.width() as u16)
            .saturating_add(sep.width() as u16)
            .saturating_add(led_span.width() as u16)
            .saturating_add(sep.width() as u16);
        app.rx_mode_area = Rect {
            x: cx,
            y: hdr_y2,
            width: mode_span.width() as u16,
            height: 1,
        };

        Line::from(vec![
            state_span,
            sep.clone(),
            mute_span,
            sep.clone(),
            dot_span,
            sep.clone(),
            led_span,
            sep.clone(),
            mode_span,
            sep.clone(),
            pitch_span,
            sep.clone(),
            vol_span,
        ])
    } else {
        app.rx_state_area = Rect::default();
        app.rx_mute_area = Rect::default();
        app.dot_area = Rect::default();
        app.rx_mode_area = Rect::default();
        let msg = app
            .rx_error
            .as_deref()
            .map(|e| format!(" RX Audio: unavailable ({e}) "))
            .unwrap_or_else(|| " RX Audio: disabled ".to_string());
        Line::from(Span::styled(msg, Style::default().fg(Color::DarkGray)))
    };

    // Header Row 3: Connections & latency
    let server_span = if app.connected {
        Span::styled(
            format!(" Server: {} ", app.endpoint),
            Style::default().fg(Color::Green),
        )
    } else {
        let suffix = app
            .conn_error
            .as_deref()
            .map(|e| format!(" Server: reconnecting ({e}) "))
            .unwrap_or_else(|| format!(" Server: connecting {}... ", app.endpoint));
        Span::styled(suffix, Style::default().fg(Color::Red))
    };

    let swap_tag = if app.swap { " [SWAP]" } else { "" };
    let paddle_span = match &app.paddle_conn {
        PaddleConnState::Disabled => {
            Span::styled(" Pico: off ", Style::default().fg(Color::DarkGray))
        }
        PaddleConnState::Connected(port) => Span::styled(
            format!(" Pico: {port}{swap_tag} "),
            Style::default().fg(Color::Green),
        ),
        PaddleConnState::Disconnected(msg) => Span::styled(
            format!(" Pico: {msg}{swap_tag} "),
            Style::default().fg(Color::Yellow),
        ),
    };

    let lat_span = if let Some(shared) = rx_shared {
        let lookahead_ms = shared.lookahead_x10_ms.load(Ordering::Relaxed) as f32 / 10.0;
        let in_lat_ms = shared.in_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let out_lat_ms = shared.out_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let dropped = shared.dropped_frames.load(Ordering::Relaxed);
        Span::styled(
            format!(" Lat: {in_lat_ms:.1}+{lookahead_ms:.1}+{out_lat_ms:.1}ms drop:{dropped} "),
            Style::default().fg(Color::Gray),
        )
    } else {
        Span::styled("", Style::default())
    };

    let kb_badge = if app.keyboard_visible {
        " [KB] "
    } else {
        ""
    };

    let header = Paragraph::new(vec![
        Line::from(vec![
            tx_span,
            sep.clone(),
            key_span,
            sep.clone(),
            chg_span,
            sep.clone(),
            wpm_span,
            sep.clone(),
            bk_span,
            sep.clone(),
            tone_span,
            sep.clone(),
            rig_span,
        ]),
        row2,
        Line::from(vec![server_span, sep.clone(), paddle_span, sep, lat_span]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" cw-tui{kb_badge}"))
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, chunks[0]);

    // ── 2. RX Audio Squelch Panel ─────────────────────────────────────────────
    draw_rx_panel(f, chunks[1], app, rx_shared);

    // ── 3. Collapsible Keyboard Keyer Panels (only when Ctrl+K toggled ON) ────
    if app.keyboard_visible {
        draw_keyboard_panels(f, chunks[2], chunks[3], app);
    }

    // ── 4. Footer ─────────────────────────────────────────────────────────────
    let footer_rect = if app.keyboard_visible {
        chunks[4]
    } else {
        chunks[2]
    };
    draw_footer(f, footer_rect, app);
}

fn draw_rx_panel(
    f: &mut Frame,
    panel: Rect,
    app: &mut App,
    rx_shared: Option<&Arc<SharedRxAudio>>,
) {
    let Some(shared) = rx_shared else {
        app.slider_area = Rect::default();
        app.vol_area = Rect::default();
        app.hang_area = Rect::default();
        app.floor_label_area = Rect::default();
        app.floor_off_area = Rect::default();
        app.floor_dim_area = Rect::default();

        let msg = app
            .rx_error
            .as_deref()
            .unwrap_or("RX audio disabled (--no-rx-audio)");
        let body = Paragraph::new(vec![
            Line::raw(""),
            Line::from(Span::styled(
                format!(" {msg}"),
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                format!(" Source: {} -> {}", app.rx_source, app.rx_sink),
                Style::default().fg(Color::DarkGray),
            )),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" RX CW Squelch (inactive) ")
                .border_style(Style::default().fg(Color::DarkGray)),
        );
        f.render_widget(body, panel);
        return;
    };

    let params = shared.snapshot_params();
    let purity_pct = shared.purity_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let level_db = shared.level_db_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let peak_hz = shared.peak_freq_hz.load(Ordering::Relaxed);
    let gate_gain = shared.gate_gain_x1000.load(Ordering::Relaxed) as f32 / 1000.0;
    let gate_open = shared.gate_open.load(Ordering::Relaxed);
    let vol_pct = (params.output_gain * 100.0).round() as u32;

    let inner_x = panel.x.saturating_add(1);
    let inner_w = panel.width.saturating_sub(2);

    let (min_val, max_val, cur_val, thresh_val, scale_l, scale_r, val_label, thresh_label) =
        match params.mode {
            SquelchMode::Purity | SquelchMode::Narrow => (
                0.0f32,
                100.0f32,
                purity_pct,
                params.purity_threshold_pct,
                "0% (noise)",
                "100% (pure CW)",
                format!("{purity_pct:5.1}%"),
                format!("Threshold: {:.0}%", params.purity_threshold_pct),
            ),
            SquelchMode::Level => (
                MIN_LEVEL_THRESHOLD_DB,
                MAX_LEVEL_THRESHOLD_DB,
                level_db,
                params.level_threshold_db,
                "-60 dBFS",
                "0 dBFS",
                format!("{level_db:6.1} dBFS"),
                format!("Threshold: {:.1} dBFS", params.level_threshold_db),
            ),
        };

    let bar_width = inner_w.saturating_sub(18).max(10) as usize;
    let val_frac = ((cur_val - min_val) / (max_val - min_val)).clamp(0.0, 1.0);
    let thr_frac = ((thresh_val - min_val) / (max_val - min_val)).clamp(0.0, 1.0);
    let fill_cols = (val_frac * bar_width as f32).round() as usize;
    let thr_col = ((thr_frac * (bar_width.saturating_sub(1)) as f32).round() as usize)
        .min(bar_width.saturating_sub(1));

    app.slider_area = Rect {
        x: inner_x.saturating_add(1),
        y: panel.y.saturating_add(3),
        width: bar_width as u16,
        height: 1,
    };

    let mut meter_spans = Vec::with_capacity(bar_width + 4);
    meter_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..bar_width {
        if i == thr_col {
            meter_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < fill_cols {
            let color = if params.bypass {
                Color::Yellow
            } else if gate_open {
                Color::Green
            } else {
                Color::Cyan
            };
            meter_spans.push(Span::styled("█", Style::default().fg(color)));
        } else {
            meter_spans.push(Span::styled("░", Style::default().fg(Color::DarkGray)));
        }
    }
    meter_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    meter_spans.push(Span::styled(
        val_label,
        Style::default()
            .fg(if gate_open { Color::Green } else { Color::White })
            .add_modifier(Modifier::BOLD),
    ));

    let arrow_pad = " ".repeat(thr_col + 1);
    let pointer_line = Line::from(vec![
        Span::raw(arrow_pad),
        Span::styled(
            format!("▲ {thresh_label}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);

    let scale_gap = bar_width
        .saturating_add(2)
        .saturating_sub(scale_l.len() + scale_r.len());
    let scale_line = Line::from(Span::styled(
        format!("{scale_l}{}{scale_r}", " ".repeat(scale_gap)),
        Style::default().fg(Color::DarkGray),
    ));

    let sub_bar_w = bar_width.saturating_sub(6).max(10);

    // Volume slider (line index 5 -> panel.y + 6)
    let vol_frac = (vol_pct as f32 / MAX_VOL_SLIDER_PCT as f32).clamp(0.0, 1.0);
    let vol_col = ((vol_frac * (sub_bar_w.saturating_sub(1)) as f32).round() as usize)
        .min(sub_bar_w.saturating_sub(1));
    let unity_col = (((100.0 / MAX_VOL_SLIDER_PCT as f32) * (sub_bar_w.saturating_sub(1)) as f32)
        .round() as usize)
        .min(sub_bar_w.saturating_sub(1));

    app.vol_area = Rect {
        x: inner_x.saturating_add(7),
        y: panel.y.saturating_add(6),
        width: sub_bar_w as u16,
        height: 1,
    };

    let mut vol_spans = Vec::with_capacity(sub_bar_w + 6);
    vol_spans.push(Span::styled("Vol:  ", Style::default().fg(Color::Gray)));
    vol_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..sub_bar_w {
        if i == vol_col {
            vol_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(if params.mute {
                        Color::Red
                    } else {
                        Color::Yellow
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < vol_col {
            let fill_color = if params.mute {
                Color::DarkGray
            } else if i > unity_col {
                Color::Yellow
            } else {
                Color::Green
            };
            vol_spans.push(Span::styled("━", Style::default().fg(fill_color)));
        } else if i == unity_col {
            vol_spans.push(Span::styled("│", Style::default().fg(Color::DarkGray)));
        } else {
            vol_spans.push(Span::styled("─", Style::default().fg(Color::DarkGray)));
        }
    }
    vol_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    vol_spans.push(Span::styled(
        format!("{vol_pct:3}%"),
        Style::default()
            .fg(if params.mute {
                Color::DarkGray
            } else if vol_pct > 100 {
                Color::Yellow
            } else {
                Color::Green
            })
            .add_modifier(Modifier::BOLD),
    ));
    if params.mute {
        vol_spans.push(Span::styled(
            " (MUTED)",
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let vol_line = Line::from(vol_spans);

    // Hang slider (line index 6 -> panel.y + 7)
    let hang_frac =
        ((params.hang_ms - MIN_HANG_MS) as f32 / (MAX_HANG_MS - MIN_HANG_MS) as f32).clamp(0.0, 1.0);
    let hang_col = ((hang_frac * (sub_bar_w.saturating_sub(1)) as f32).round() as usize)
        .min(sub_bar_w.saturating_sub(1));

    app.hang_area = Rect {
        x: inner_x.saturating_add(7),
        y: panel.y.saturating_add(7),
        width: sub_bar_w as u16,
        height: 1,
    };

    let mut hang_spans = Vec::with_capacity(sub_bar_w + 5);
    hang_spans.push(Span::styled("Hang: ", Style::default().fg(Color::Gray)));
    hang_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..sub_bar_w {
        if i == hang_col {
            hang_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < hang_col {
            hang_spans.push(Span::styled("━", Style::default().fg(Color::Blue)));
        } else {
            hang_spans.push(Span::styled("─", Style::default().fg(Color::DarkGray)));
        }
    }
    hang_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    hang_spans.push(Span::styled(
        format!("{:4} ms", params.hang_ms),
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    ));
    let hang_line = Line::from(hang_spans);

    // Compact inline Gate meter (placed on the right of stats_line)
    const MINI_GATE_W: usize = 8;
    let gate_fill = (gate_gain.clamp(0.0, 1.0) * MINI_GATE_W as f32).round() as usize;
    let gate_mini = if params.mute {
        format!("[{}] MUTE", "░".repeat(MINI_GATE_W))
    } else {
        format!(
            "[{}{}] {:3.0}%",
            "█".repeat(gate_fill),
            "░".repeat(MINI_GATE_W.saturating_sub(gate_fill)),
            gate_gain * 100.0
        )
    };
    let gate_color = if params.mute {
        Color::Red
    } else if gate_gain > 0.5 {
        Color::Green
    } else if gate_gain > 0.01 {
        Color::Yellow
    } else {
        Color::DarkGray
    };

    // Clickable Floor toggle (line index 7 -> panel.y + 8)
    let floor_label = Span::styled("Floor:", Style::default().fg(Color::Gray));
    let floor_off_span = if !params.soft_dim {
        Span::styled(
            "[ -∞dB ]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  -∞dB  ", Style::default().fg(Color::DarkGray))
    };
    let floor_gap = Span::raw(" ");
    let floor_dim_span = if params.soft_dim {
        Span::styled(
            "[ -20dB ]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  -20dB  ", Style::default().fg(Color::DarkGray))
    };

    let floor_y = panel.y.saturating_add(8);
    let floor_off_x = inner_x
        .saturating_add(floor_label.width() as u16)
        .saturating_add(1);
    let floor_dim_x = floor_off_x
        .saturating_add(floor_off_span.width() as u16)
        .saturating_add(floor_gap.width() as u16);
    app.floor_label_area = Rect {
        x: inner_x,
        y: floor_y,
        width: floor_label.width() as u16,
        height: 1,
    };
    app.floor_off_area = Rect {
        x: floor_off_x,
        y: floor_y,
        width: floor_off_span.width() as u16,
        height: 1,
    };
    app.floor_dim_area = Rect {
        x: floor_dim_x,
        y: floor_y,
        width: floor_dim_span.width() as u16,
        height: 1,
    };

    let floor_line = Line::from(vec![
        floor_label,
        Span::raw(" "),
        floor_off_span,
        floor_gap,
        floor_dim_span,
    ]);

    let stats_line = Line::from(vec![
        Span::styled("Purity: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{purity_pct:5.1}%"),
            Style::default()
                .fg(if gate_open { Color::Green } else { Color::Cyan })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled("Peak: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{peak_hz:4} Hz"),
            Style::default().fg(Color::Magenta),
        ),
        Span::raw("   "),
        Span::styled("Level: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{level_db:6.1} dBFS"),
            Style::default().fg(Color::White),
        ),
        Span::raw("   "),
        Span::styled("Gate: ", Style::default().fg(Color::Gray)),
        Span::styled(gate_mini, Style::default().fg(gate_color)),
    ]);

    let border_color = if app.keyboard_visible {
        Color::DarkGray
    } else if params.bypass {
        Color::Yellow
    } else if gate_open {
        Color::Green
    } else {
        Color::Cyan
    };

    let body = Paragraph::new(vec![
        stats_line,
        scale_line,
        Line::from(meter_spans),
        pointer_line,
        Line::raw(""),
        vol_line,
        hang_line,
        floor_line,
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" RX CW Squelch ")
            .border_style(Style::default().fg(border_color)),
    );
    f.render_widget(body, panel);
}

fn draw_keyboard_panels(f: &mut Frame, sent_rect: Rect, buf_rect: Rect, app: &App) {
    // Sent / Decoded history
    let sent_inner_w = sent_rect.width.saturating_sub(2);
    let sent_inner_h = sent_rect.height.saturating_sub(2);
    let combined_for_scroll = if app.paddle_code.is_empty() {
        app.sent.clone()
    } else {
        format!("{} [{}]", app.sent, app.paddle_code)
    };
    let sent_scroll = wrapped_scroll_offset(&combined_for_scroll, sent_inner_w, sent_inner_h);

    let sent_title = if app.decode_paddle {
        " Sent / Decoded "
    } else {
        " Sent "
    };
    let sent_placeholder = if app.decode_paddle {
        "Transmitted keyboard text and decoded paddle Morse appear here."
    } else {
        "Transmitted keyboard text appears here after leaving the input buffer."
    };

    let sent_line = if app.sent.is_empty() && app.paddle_code.is_empty() {
        Line::from(Span::styled(
            sent_placeholder,
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        let mut spans = Vec::new();
        if !app.sent.is_empty() {
            spans.push(Span::styled(
                app.sent.as_str(),
                Style::default().fg(Color::Gray),
            ));
        }
        if !app.paddle_code.is_empty() {
            if !app.sent.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("[{}]", app.paddle_code),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        Line::from(spans)
    };

    let sent_widget = Paragraph::new(sent_line)
        .wrap(Wrap { trim: false })
        .scroll((sent_scroll, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(sent_title)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    f.render_widget(sent_widget, sent_rect);

    // Keyboard Input Buffer
    let active_buf = app.active_buffer();
    let sending = app.is_sending();

    let buf_border_color = if !app.radio_tx_enabled {
        Color::Magenta
    } else if !app.connected {
        Color::Red
    } else if app.tx {
        Color::Yellow
    } else {
        Color::Cyan
    };

    let buf_title = if !app.radio_tx_enabled {
        if active_buf.is_empty() {
            " Keyboard Input [BEEP ONLY] ".to_string()
        } else {
            format!(" Keyboard Input [BEEP ONLY · {}] ", active_buf.chars().count())
        }
    } else if active_buf.is_empty() {
        " Keyboard Input ".to_string()
    } else {
        format!(" Keyboard Input ({}) ", active_buf.chars().count())
    };

    let mut buf_spans: Vec<Span> = Vec::new();
    let mut chars = active_buf.chars();
    if let Some(first) = chars.next() {
        let rest: String = chars.collect();
        if sending {
            let first_display = if first == ' ' {
                "␣".to_string()
            } else {
                first.to_string()
            };
            buf_spans.push(Span::styled(
                first_display,
                Style::default()
                    .fg(Color::Black)
                    .bg(if app.radio_tx_enabled {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            buf_spans.push(Span::styled(
                first.to_string(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if !rest.is_empty() {
            buf_spans.push(Span::styled(
                rest,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    buf_spans.push(Span::styled(
        "█",
        Style::default().fg(if !app.radio_tx_enabled {
            Color::Magenta
        } else if app.connected {
            Color::Cyan
        } else {
            Color::DarkGray
        }),
    ));

    let buf_inner_w = buf_rect.width.saturating_sub(2);
    let buf_inner_h = buf_rect.height.saturating_sub(2);
    let buf_scroll = wrapped_scroll_offset(&format!("{active_buf} "), buf_inner_w, buf_inner_h);
    let input_widget = Paragraph::new(Line::from(buf_spans))
        .wrap(Wrap { trim: false })
        .scroll((buf_scroll, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(buf_title)
                .border_style(Style::default().fg(buf_border_color)),
        );
    f.render_widget(input_widget, buf_rect);
}

fn draw_footer(f: &mut Frame, rect: Rect, app: &App) {
    let line = if let Some(msg) = app.active_notice() {
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    } else if app.keyboard_visible {
        Line::from(Span::styled(
            " ↑/↓ WPM │ ←/→ Tone │ S-↑/↓ BK │ Tab Style │ Ctrl+B TX │ Ctrl+K Hide KB │ Ctrl+Q Quit",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Line::from(Span::styled(
            " ↑/↓ WPM │ ←/→ Tone │ S-↑/↓ BK │ Tab Style │ Space Byp │ m Mute │ o Dot │ c Chg │ [/] Thr │ ,/. Hang │ Ctrl+K KB │ Ctrl+Q Quit",
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(Paragraph::new(line), rect);
}

// ── Headless mode ──────────────────────────────────────────────────────────────

fn run_headless(
    cli: &Cli,
    rx_shared: Option<&Arc<SharedRxAudio>>,
    rx_logger: Option<&RxEventLogger>,
) {
    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            running.store(false, Ordering::SeqCst);
        });
    }

    println!(
        "cw-tui (headless): server={}:{} rx_audio={} paddle={} rx_log={}",
        cli.addr,
        cli.port,
        if rx_shared.is_some() { "on" } else { "off" },
        if cli.no_paddle { "off" } else { "auto" },
        rx_logger
            .map(|l| l.path().display().to_string())
            .unwrap_or_else(|| "off".to_string()),
    );

    let mut last_stats = Instant::now();
    while running.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
        if cli.verbose && last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            if let Some(shared) = rx_shared {
                let in_ms = shared.in_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
                let out_ms = shared.out_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
                let purity = shared.purity_x10.load(Ordering::Relaxed) as f32 / 10.0;
                let level = shared.level_db_x10.load(Ordering::Relaxed) as f32 / 10.0;
                let peak = shared.peak_freq_hz.load(Ordering::Relaxed);
                let open = if shared.gate_open.load(Ordering::Relaxed) {
                    "OPEN"
                } else {
                    "CLOSED"
                };
                let dropped = shared.dropped_frames.load(Ordering::Relaxed);
                eprintln!(
                    "[cw-tui] {open:6} in={in_ms:.2}ms out={out_ms:.2}ms purity={purity:5.1}% peak={peak}Hz level={level:6.1}dB dropped={dropped}"
                );
            }
        }
    }
}

// ── Entry point ────────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    let cli = Cli::parse();

    if let Some(wpm) = cli.wpm {
        if !wpm.is_finite() || wpm <= 0.0 {
            eprintln!("invalid --wpm {wpm} (must be > 0)");
            std::process::exit(1);
        }
    }
    if let Some(ms) = cli.bk_delay {
        if !(MIN_BK_DELAY_MS..=MAX_BK_DELAY_MS).contains(&ms) {
            eprintln!(
                "invalid --bk-delay {ms} (expected {MIN_BK_DELAY_MS}..={MAX_BK_DELAY_MS} ms)"
            );
            std::process::exit(1);
        }
    }
    if cli.frames < 16 || cli.frames > 4096 {
        eprintln!("--frames {} out of range (16..=4096)", cli.frames);
        std::process::exit(1);
    }
    if cli.dot_size < MIN_DOT_SIZE_PX || cli.dot_size > MAX_DOT_SIZE_PX {
        eprintln!(
            "--dot-size {} out of range ({MIN_DOT_SIZE_PX}..={MAX_DOT_SIZE_PX})",
            cli.dot_size
        );
        std::process::exit(1);
    }
    if cli.dot_margin < MIN_DOT_MARGIN_PX || cli.dot_margin > MAX_DOT_MARGIN_PX {
        eprintln!(
            "--dot-margin {} out of range ({MIN_DOT_MARGIN_PX}..={MAX_DOT_MARGIN_PX})",
            cli.dot_margin
        );
        std::process::exit(1);
    }

    let squelch_mode = match cli.squelch_mode.to_ascii_lowercase().as_str() {
        "purity" => SquelchMode::Purity,
        "narrow" => SquelchMode::Narrow,
        "level" => SquelchMode::Level,
        other => {
            eprintln!("unknown --squelch-mode {other} (expected purity, narrow, or level)");
            std::process::exit(1);
        }
    };

    let tone_style = match SidetoneStyle::parse(&cli.tone_style) {
        Some(s) => s,
        None => {
            eprintln!(
                "unknown --tone-style '{}' (expected one of: pure, crisp, warm, buzzer, 8bit, chiptune, organ, bell, pluck, clicky, spark, submarine, flute, laser)",
                cli.tone_style
            );
            std::process::exit(1);
        }
    };

    // Start PC sidetone BEFORE entering alternate screen so ALSA/PipeWire stderr cannot corrupt TUI.
    let sidetone_ctrl = SidetoneControl::new(cli.tone, cli.no_sidetone);
    sidetone_ctrl.set_volume(cli.sidetone_vol);
    sidetone_ctrl.set_style(tone_style);
    sidetone_ctrl.set_tx_enabled(!cli.no_tx);
    let (_sidetone_stream, sidetone_res) = if cli.no_sidetone {
        (None, Err("disabled".to_string()))
    } else {
        match Sidetone::start(sidetone_ctrl.clone(), cli.sidetone_vol) {
            Ok(s) => (Some(s), Ok(())),
            Err(e) => (None, Err(e)),
        }
    };

    // Paired Pico downstream control handle (GP14 active-LOW PWM CW LED + GP4 active-LOW TX charger).
    let (pico_out, pico_out_rx) = PicoOutputControl::channel();

    // Start TCP client to ft710-ctl server (drives sidetone on `!key` and Pico charger on `!tx`).
    let endpoint = format!("{}:{}", cli.addr, cli.port);
    let client = ServerClient::spawn(
        cli.addr.clone(),
        cli.port,
        cli.wpm,
        cli.bk_delay,
        Some(sidetone_ctrl.clone()),
        Some(pico_out.clone()),
    );
    let initial_wpm = cli.wpm.unwrap_or(20.0);
    let local_keyer = LocalPracticeKeyer::spawn(initial_wpm, sidetone_ctrl.clone());

    let paddle = if cli.no_paddle {
        None
    } else {
        Some(PaddleWorker::spawn(
            cli.paddle.clone(),
            initial_wpm,
            PaddleMode::Ultimatic,
            cli.swap,
            !cli.no_tx,
            sidetone_ctrl.clone(),
            client.sender(),
            pico_out_rx,
        ))
    };

    // Start PipeWire RX audio + CW Squelch + Wayland overlay + Pico CW signal LED + RX event log.
    let (mut rx_handle, rx_logger, rx_error) = if cli.no_rx_audio {
        (None, None, None)
    } else {
        let overlay = match OverlayDot::spawn(cli.dot_size, cli.dot_margin) {
            Ok(ov) => Some(ov),
            Err(e) => {
                if cli.headless || cli.verbose {
                    eprintln!("cw-tui: Wayland overlay disabled ({e})");
                }
                None
            }
        };
        let rx_cfg = RxAudioConfig {
            source: cli.source.clone(),
            sink: cli.sink.clone(),
            rate: cli.rate,
            frames: cli.frames,
            mode: squelch_mode,
            pitch_hz: cli.pitch,
            threshold: cli.threshold,
            hang_ms: cli.hang,
            bypass: cli.bypass,
            mute: cli.mute,
            overlay_enabled: !cli.no_overlay,
            volume_pct: match cli.volume {
                Some(v) => v.min(400),
                None => (cli.gain.clamp(0.0, 4.0) * 100.0).round() as u32,
            },
        };
        let init_sq_params = SquelchParams {
            mode: rx_cfg.mode,
            pitch_hz: rx_cfg.pitch_hz.clamp(MIN_CW_PITCH_HZ, MAX_CW_PITCH_HZ),
            purity_threshold_pct: match (rx_cfg.mode, rx_cfg.threshold) {
                (SquelchMode::Purity | SquelchMode::Narrow, Some(t)) => {
                    t.clamp(MIN_PURITY_THRESHOLD_PCT, MAX_PURITY_THRESHOLD_PCT)
                }
                _ => DEFAULT_PURITY_THRESHOLD_PCT,
            },
            level_threshold_db: match (rx_cfg.mode, rx_cfg.threshold) {
                (SquelchMode::Level, Some(t)) => {
                    t.clamp(MIN_LEVEL_THRESHOLD_DB, MAX_LEVEL_THRESHOLD_DB)
                }
                _ => DEFAULT_LEVEL_THRESHOLD_DB,
            },
            hang_ms: rx_cfg.hang_ms.clamp(MIN_HANG_MS, MAX_HANG_MS),
            bypass: rx_cfg.bypass,
            mute: rx_cfg.mute,
            soft_dim: false,
            output_gain: rx_cfg.volume_pct as f32 / 100.0,
        };
        let logger = if cli.no_rx_log {
            None
        } else {
            let log_path = cli
                .rx_log
                .clone()
                .unwrap_or_else(RxEventLogger::default_path);
            match RxEventLogger::open(log_path, rx_cfg.rate, init_sq_params) {
                Ok(l) => Some(l),
                Err(e) => {
                    if cli.headless || cli.verbose {
                        eprintln!("cw-tui: RX event log disabled ({e})");
                    }
                    None
                }
            }
        };
        match RxAudioHandle::spawn(rx_cfg, overlay, Some(pico_out.clone()), logger.clone()) {
            Ok(h) => (Some(h), logger, None),
            Err(e) => {
                if let Some(l) = logger {
                    l.close();
                }
                if cli.headless || cli.verbose {
                    eprintln!("cw-tui: RX audio unavailable ({e})");
                }
                (None, None, Some(e))
            }
        }
    };

    if cli.headless {
        let rx_shared = rx_handle.as_ref().map(|h| h.shared());
        run_headless(&cli, rx_shared, rx_logger.as_ref());
    } else {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
            default_hook(info);
        }));

        let mut app = App::new(&cli, endpoint, sidetone_res, rx_error);
        let mut guard = TerminalGuard::new()?;

        while !app.should_quit {
            while let Some(notice) = client.try_recv() {
                app.handle_server_notice(
                    notice,
                    &sidetone_ctrl,
                    paddle.as_ref(),
                    &local_keyer,
                    rx_logger.as_ref(),
                );
            }
            while let Some(notice) = local_keyer.try_recv() {
                app.handle_local_notice(notice);
            }
            if let Some(ref p) = paddle {
                while let Some(notice) = p.try_recv() {
                    app.handle_paddle_notice(notice, &local_keyer);
                }
            }

            let rx_shared = rx_handle.as_ref().map(|h| h.shared());
            guard
                .terminal
                .draw(|f| draw(f, &mut app, &sidetone_ctrl, &pico_out, rx_shared))?;

            if event::poll(Duration::from_millis(20))? {
                match event::read()? {
                    Event::Key(key) => app.handle_key(
                        key,
                        &client,
                        paddle.as_ref(),
                        &local_keyer,
                        &sidetone_ctrl,
                        &pico_out,
                        rx_shared,
                    ),
                    Event::Mouse(mouse) => app.handle_mouse(
                        mouse,
                        &client,
                        paddle.as_ref(),
                        &local_keyer,
                        &sidetone_ctrl,
                        &pico_out,
                        rx_shared,
                    ),
                    _ => {}
                }
            }
        }
    }

    // Clean teardown: stop audio & flush RX event log & force LED + charger OFF before closing serial/TCP.
    if let Some(ref mut h) = rx_handle {
        h.stop();
    }
    if let Some(ref log) = rx_logger {
        log.close();
    }
    pico_out.shutdown();
    if let Some(p) = paddle {
        p.shutdown();
    }
    local_keyer.shutdown();
    client.shutdown();
    Ok(())
}
