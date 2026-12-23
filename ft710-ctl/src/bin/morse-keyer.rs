//! `morse-keyer`: real-time TUI CW keyer (keyboard + Pico paddle + PC sidetone) for `ft710-ctl`.
//!
//! - Keyboard input transmits live via `server` and drains from the input buffer as each char finishes.
//! - Pico paddle interface (`cw-keyer/interface/pico`, auto-detected by USB VID/PID `c0de:cafe`)
//!   runs `keyer-lib`'s two-stage debouncer and keyer state machine to key the FT-710 in real time.
//! - Built-in low-latency PC sidetone plays a click-free sine wave for both paddle and keyboard keying.
//! - Up/Down arrows adjust WPM live across both `server` and the local paddle keyer.

use std::io::{self, Stdout};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use ft710_ctl::audio::{Sidetone, SidetoneControl, DEFAULT_TONE_HZ, DEFAULT_VOLUME};
use ft710_ctl::client::{ClientNotice, ServerClient};
use ft710_ctl::keyer::KeyerEngine;
use ft710_ctl::morse::normalize_char;
use ft710_ctl::paddle::{PaddleMode, PaddleNotice, PaddleWorker, PicoOutputControl};
use ft710_ctl::protocol::{
    format_wpm, ServerEvent, BK_DELAY_STEP_MS, DEFAULT_ADDR, DEFAULT_BK_DELAY_MS, DEFAULT_PORT,
    MAX_BK_DELAY_MS, MAX_WPM, MIN_BK_DELAY_MS, MIN_WPM,
};

const MAX_SENT_HISTORY: usize = 4096;

#[derive(Parser)]
#[command(
    name = "morse-keyer",
    about = "Real-time TUI CW keyer (keyboard + Pico paddle + PC sidetone) for ft710-ctl"
)]
struct Cli {
    /// Server host/IP address
    #[arg(long, default_value = DEFAULT_ADDR)]
    addr: String,

    /// Server TCP port
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Optionally set WPM on startup (otherwise inherits server's current WPM)
    #[arg(long)]
    wpm: Option<f64>,

    /// Optionally set paddle break-in delay in ms on startup (0..=5000, default 500)
    #[arg(long)]
    bk_delay: Option<u64>,

    /// Pico paddle serial device path (omit to auto-detect USB c0de:cafe)
    #[arg(long)]
    paddle: Option<String>,

    /// Disable Pico paddle input
    #[arg(long)]
    no_paddle: bool,

    /// Paddle keyer mode: ultimatic, iambic-b, iambic-a, or straight
    #[arg(short = 'm', long, default_value = "ultimatic")]
    mode: String,

    /// Swap dit and dah paddles
    #[arg(long)]
    swap: bool,

    /// PC sidetone frequency in Hz
    #[arg(long, default_value_t = DEFAULT_TONE_HZ)]
    tone: u32,

    /// PC sidetone volume (0.0 ..= 1.0)
    #[arg(long, default_value_t = DEFAULT_VOLUME)]
    volume: f32,

    /// Disable PC sidetone audio output
    #[arg(long)]
    no_audio: bool,

    /// Decode paddle dits/dahs and display them in the Sent panel
    #[arg(long)]
    decode_paddle: bool,

    /// Start with radio TX disabled (beep-only practice mode; toggle anytime with Ctrl+B)
    #[arg(long)]
    no_tx: bool,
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

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

enum PaddleConnState {
    Disabled,
    Connected(String),
    Disconnected(String),
}

struct App {
    endpoint: String,
    connected: bool,
    conn_error: Option<String>,
    radio_tx_enabled: bool,
    wpm: f64,
    bk_delay_ms: u64,
    mode: PaddleMode,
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
    audio_available: bool,
    audio_error: Option<String>,
    rig_freq: String,
    rig_mode: String,
    notice: Option<(String, Instant)>,
    should_quit: bool,
}

impl App {
    fn new(
        cli: &Cli,
        endpoint: String,
        mode: PaddleMode,
        audio_result: Result<(), String>,
    ) -> Self {
        let (audio_available, audio_error) = match audio_result {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        Self {
            endpoint,
            connected: false,
            conn_error: None,
            radio_tx_enabled: !cli.no_tx,
            wpm: cli.wpm.unwrap_or(20.0),
            bk_delay_ms: cli.bk_delay.unwrap_or(DEFAULT_BK_DELAY_MS),
            mode,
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
            audio_available,
            audio_error,
            rig_freq: String::new(),
            rig_mode: String::new(),
            notice: None,
            should_quit: false,
        }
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
    ) {
        match notice {
            ClientNotice::Connected => {
                self.connected = true;
                self.conn_error = None;
            }
            ClientNotice::Disconnected(err) => {
                self.connected = false;
                self.conn_error = Some(err);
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
                ServerEvent::Tx(on) => self.tx = on,
                ServerEvent::Key(on) => {
                    self.server_key = on;
                }
                ServerEvent::Wpm(wpm) => {
                    self.wpm = wpm;
                    local_keyer.set_wpm(wpm);
                    if let Some(p) = paddle {
                        p.update_config(wpm, self.mode);
                    }
                }
                ServerEvent::BkDelay(ms) => {
                    self.bk_delay_ms = ms;
                }
            },
            ClientNotice::RigFreq(freq) => self.rig_freq = freq,
            ClientNotice::RigMode(mode) => self.rig_mode = mode,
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
                if on && !self.radio_tx_enabled && (self.local_tx || !self.local_buffer.is_empty()) {
                    local_keyer.abort();
                }
            }
        }
    }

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
                p.update_config(next, self.mode);
            }
        }
    }

    fn adjust_bk_delay(&mut self, delta_ms: i64, client: &ServerClient) {
        let next = (self.bk_delay_ms as i64 + delta_ms)
            .clamp(MIN_BK_DELAY_MS as i64, MAX_BK_DELAY_MS as i64) as u64;
        if next != self.bk_delay_ms {
            self.bk_delay_ms = next;
            client.set_bk_delay(next);
        }
    }

    fn adjust_volume(&mut self, delta_pct: i32, sidetone: &SidetoneControl) {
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

    fn handle_key(
        &mut self,
        key: KeyEvent,
        client: &ServerClient,
        paddle: Option<&PaddleWorker>,
        local_keyer: &LocalPracticeKeyer,
        sidetone: &SidetoneControl,
    ) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    self.abort_tx(client, paddle, local_keyer, sidetone);
                }
                KeyCode::Char('d') => {
                    if self.active_buffer().is_empty() {
                        self.should_quit = true;
                    } else {
                        self.set_notice("Input buffer not empty (Ctrl+C/Esc to abort first)");
                    }
                }
                KeyCode::Char('b') => {
                    self.toggle_radio_tx(client, paddle, local_keyer, sidetone);
                }
                KeyCode::Char('l') => {
                    self.sent.clear();
                    self.paddle_code.clear();
                    self.set_notice("Cleared sent history");
                }
                KeyCode::Char('m') => {
                    let muted = sidetone.toggle_mute();
                    self.set_notice(if muted {
                        "Sidetone muted"
                    } else {
                        "Sidetone unmuted"
                    });
                }
                KeyCode::Char('r') => {
                    self.swap = !self.swap;
                    if let Some(p) = paddle {
                        p.set_swap(self.swap);
                    }
                    self.set_notice(if self.swap {
                        "Paddles swapped (dit <-> dah)"
                    } else {
                        "Paddles normal"
                    });
                }
                _ => {}
            }
            return;
        }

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
                    self.adjust_volume(-10, sidetone);
                    return;
                }
                KeyCode::Right => {
                    self.adjust_volume(10, sidetone);
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Up => self.adjust_wpm(1.0, client, paddle, local_keyer),
            KeyCode::Down => self.adjust_wpm(-1.0, client, paddle, local_keyer),
            KeyCode::PageUp => self.adjust_wpm(5.0, client, paddle, local_keyer),
            KeyCode::PageDown => self.adjust_wpm(-5.0, client, paddle, local_keyer),
            KeyCode::Left => self.adjust_volume(-5, sidetone),
            KeyCode::Right => self.adjust_volume(5, sidetone),
            KeyCode::Tab => {
                self.mode = self.mode.next();
                if let Some(p) = paddle {
                    p.update_config(self.wpm, self.mode);
                }
                self.set_notice(format!("Keyer mode: {}", self.mode.label()));
            }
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
                    self.set_notice("Not connected to server (Ctrl+B for beep-only mode)");
                    return;
                }
                match normalize_char(c) {
                    Some(' ') if self.active_buffer().is_empty() && !self.is_sending() => {
                        // Ignore leading space when idle.
                    }
                    Some(norm) => {
                        if self.radio_tx_enabled {
                            sidetone.release_paddle_ownership();
                            client.push(norm.to_string());
                        } else {
                            local_keyer.push(norm.to_string());
                        }
                    }
                    None => {
                        self.set_notice(format!("Unsupported Morse char: '{c}'"));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Format `"14025000"` Hz -> `"14.025.00 MHz"` (falls back to `"--"` if non-numeric).
fn format_freq_hz(freq: &str) -> String {
    let Ok(hz) = freq.parse::<u64>() else {
        return "--".to_string();
    };
    let mhz = hz / 1_000_000;
    let khz = (hz % 1_000_000) / 1_000;
    let tens_hz = (hz % 1_000) / 10;
    format!("{mhz}.{khz:03}.{tens_hz:02} MHz")
}

/// Compute wrapped line count so a wrapped paragraph auto-scrolls to its bottom.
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

fn draw(f: &mut Frame, app: &App, sidetone: &SidetoneControl) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(5),
            Constraint::Length(5),
            Constraint::Length(1),
        ])
        .split(f.area());

    let sep = Span::styled(" │ ", Style::default().fg(Color::DarkGray));

    // 1. Header / status bar (2 lines)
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

    let wpm_span = Span::styled(
        format!(" WPM: {} ", format_wpm(app.wpm)),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let vol_span = if !app.audio_available {
        let label = match &app.audio_error {
            Some(e) if e == "disabled" => " Vol: OFF ".to_string(),
            Some(_) => " Vol: ERR ".to_string(),
            None => " Vol: OFF ".to_string(),
        };
        Span::styled(label, Style::default().fg(Color::DarkGray))
    } else if sidetone.is_muted() {
        Span::styled(
            format!(" Vol: {}% [MUTE] ", sidetone.volume_pct()),
            Style::default().fg(Color::Yellow),
        )
    } else {
        Span::styled(
            format!(" Vol: {}% ", sidetone.volume_pct()),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    };

    let bk_span = Span::styled(
        format!(" BK: {}ms ", app.bk_delay_ms),
        Style::default().fg(Color::Blue),
    );

    let mode_span = Span::styled(
        format!(" Mode: {} ", app.mode.label()),
        Style::default().fg(Color::Magenta),
    );

    let audio_span = Span::styled(
        format!(" {}Hz ", sidetone.freq_hz()),
        Style::default().fg(if app.audio_available && !sidetone.is_muted() {
            Color::Gray
        } else {
            Color::DarkGray
        }),
    );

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
            .unwrap_or_else(|| format!(" Server: connecting to {}... ", app.endpoint));
        Span::styled(suffix, Style::default().fg(Color::Red))
    };

    let swap_tag = if app.swap { " [SWAP]" } else { "" };
    let paddle_span = match &app.paddle_conn {
        PaddleConnState::Disabled => {
            Span::styled(" Paddle: off ", Style::default().fg(Color::DarkGray))
        }
        PaddleConnState::Connected(port) => Span::styled(
            format!(" Paddle: {port}{swap_tag} "),
            Style::default().fg(Color::Green),
        ),
        PaddleConnState::Disconnected(msg) => Span::styled(
            format!(" Paddle: {msg}{swap_tag} "),
            Style::default().fg(Color::Yellow),
        ),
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

    let header = Paragraph::new(vec![
        Line::from(vec![
            tx_span,
            sep.clone(),
            key_span,
            sep.clone(),
            wpm_span,
            sep.clone(),
            vol_span,
            sep.clone(),
            bk_span,
            sep.clone(),
            mode_span,
            sep.clone(),
            audio_span,
        ]),
        Line::from(vec![
            server_span,
            sep.clone(),
            paddle_span,
            sep,
            rig_span,
        ]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" ft710-ctl :: morse-keyer ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, chunks[0]);

    // 2. Sent / decoded history box
    let sent_inner_w = chunks[1].width.saturating_sub(2);
    let sent_inner_h = chunks[1].height.saturating_sub(2);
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
    f.render_widget(sent_widget, chunks[1]);

    // 3. Transmit Buffer (active keyboard input box)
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
            " Keyboard Input Buffer [BEEP ONLY — Radio TX OFF (Ctrl+B)] ".to_string()
        } else {
            format!(
                " Keyboard Input Buffer [BEEP ONLY — {} queued] ",
                active_buf.chars().count()
            )
        }
    } else if active_buf.is_empty() {
        " Keyboard Input Buffer (type to key live) ".to_string()
    } else {
        format!(
            " Keyboard Input Buffer ({} queued) ",
            active_buf.chars().count()
        )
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

    let buf_inner_w = chunks[2].width.saturating_sub(2);
    let buf_inner_h = chunks[2].height.saturating_sub(2);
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
    f.render_widget(input_widget, chunks[2]);

    // 4. Footer
    let footer_line = if let Some(msg) = app.active_notice() {
        Line::from(vec![
            Span::styled(
                format!(" {msg} "),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " │ ↑/↓: WPM │ ←/→: Vol │ Ctrl+B: TX On/Off │ Ctrl+M: Mute │ Ctrl+C/Esc: Abort │ Ctrl+D: Quit",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else {
        Line::from(Span::styled(
            " ↑/↓: WPM │ ←/→: Vol │ S-↑/↓: BK │ Ctrl+B: TX On/Off │ Tab: Mode │ Ctrl+M: Mute │ Ctrl+C/Esc: Abort │ Ctrl+D: Quit",
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(Paragraph::new(footer_line), chunks[3]);
}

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

    let mode = match PaddleMode::parse(&cli.mode) {
        Some(m) => m,
        None => {
            eprintln!(
                "unknown --mode {} (expected ultimatic, iambic-b, iambic-a, or straight)",
                cli.mode
            );
            std::process::exit(1);
        }
    };

    // Start PC sidetone BEFORE entering alternate screen so any ALSA startup stderr
    // messages cannot corrupt the TUI.
    let sidetone_ctrl = SidetoneControl::new(cli.tone, cli.no_audio);
    sidetone_ctrl.set_volume(cli.volume);
    sidetone_ctrl.set_tx_enabled(!cli.no_tx);
    let (_sidetone_stream, audio_res) = if cli.no_audio {
        (None, Err("disabled".to_string()))
    } else {
        match Sidetone::start(sidetone_ctrl.clone(), cli.volume) {
            Ok(s) => (Some(s), Ok(())),
            Err(e) => (None, Err(e)),
        }
    };

    // Restore terminal even on panic so the user's shell is never left in raw mode.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        default_hook(info);
    }));

    let (pico_out, pico_out_rx) = PicoOutputControl::channel();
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
            mode,
            cli.swap,
            !cli.no_tx,
            sidetone_ctrl.clone(),
            client.sender(),
            pico_out_rx,
        ))
    };

    let mut app = App::new(&cli, endpoint, mode, audio_res);
    let mut guard = TerminalGuard::new()?;

    while !app.should_quit {
        while let Some(notice) = client.try_recv() {
            app.handle_server_notice(notice, &sidetone_ctrl, paddle.as_ref(), &local_keyer);
        }
        while let Some(notice) = local_keyer.try_recv() {
            app.handle_local_notice(notice);
        }
        if let Some(ref p) = paddle {
            while let Some(notice) = p.try_recv() {
                app.handle_paddle_notice(notice, &local_keyer);
            }
        }

        guard.terminal.draw(|f| draw(f, &app, &sidetone_ctrl))?;

        if event::poll(Duration::from_millis(16))? {
            if let Event::Key(key) = event::read()? {
                app.handle_key(key, &client, paddle.as_ref(), &local_keyer, &sidetone_ctrl);
            }
        }
    }

    pico_out.shutdown();
    if let Some(p) = paddle {
        p.shutdown();
    }
    local_keyer.shutdown();
    client.shutdown();
    Ok(())
}
