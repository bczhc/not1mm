//! `morse-keyer`: real-time TUI keyboard CW keyer for `ft710-ctl` `server`.
//!
//! Characters typed into the input buffer are transmitted immediately via `server`.
//! As each character finishes keying, it is removed from the front of the input buffer
//! and appended to the sent history. Use Up/Down arrows to adjust WPM on the fly.

use std::io::{self, Stdout};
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

use ft710_ctl::client::{ClientNotice, ServerClient};
use ft710_ctl::morse::normalize_char;
use ft710_ctl::protocol::{
    format_wpm, ServerEvent, DEFAULT_ADDR, DEFAULT_PORT, MAX_WPM, MIN_WPM,
};

const MAX_SENT_HISTORY: usize = 4096;

#[derive(Parser)]
#[command(
    name = "morse-keyer",
    about = "Real-time TUI CW keyboard keyer for ft710-ctl server"
)]
struct Cli {
    /// Server host/IP address
    #[arg(long, default_value = DEFAULT_ADDR)]
    addr: String,

    /// Server TCP port
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Optionally set server WPM on connect (otherwise inherits server's current WPM)
    #[arg(long)]
    wpm: Option<f64>,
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

struct App {
    endpoint: String,
    connected: bool,
    conn_error: Option<String>,
    wpm: f64,
    tx: bool,
    key: bool,
    buffer: String,
    sent: String,
    rig_freq: String,
    rig_mode: String,
    notice: Option<(String, Instant)>,
    should_quit: bool,
}

impl App {
    fn new(endpoint: String, initial_wpm: Option<f64>) -> Self {
        Self {
            endpoint,
            connected: false,
            conn_error: None,
            wpm: initial_wpm.unwrap_or(20.0),
            tx: false,
            key: false,
            buffer: String::new(),
            sent: String::new(),
            rig_freq: String::new(),
            rig_mode: String::new(),
            notice: None,
            should_quit: false,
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

    fn handle_notice(&mut self, notice: ClientNotice) {
        match notice {
            ClientNotice::Connected => {
                self.connected = true;
                self.conn_error = None;
            }
            ClientNotice::Disconnected(err) => {
                self.connected = false;
                self.conn_error = Some(err);
                self.tx = false;
                self.key = false;
                self.buffer.clear();
            }
            ClientNotice::Event(ev) => match ev {
                ServerEvent::Buf(buf) => self.buffer = buf,
                ServerEvent::Done(ch) => {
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
                ServerEvent::Tx(on) => self.tx = on,
                ServerEvent::Key(on) => self.key = on,
                ServerEvent::Wpm(wpm) => self.wpm = wpm,
            },
            ClientNotice::RigFreq(freq) => self.rig_freq = freq,
            ClientNotice::RigMode(mode) => self.rig_mode = mode,
        }
    }

    fn adjust_wpm(&mut self, delta: f64, client: &ServerClient) {
        let next = (self.wpm + delta).round().clamp(MIN_WPM, MAX_WPM);
        if (next - self.wpm).abs() > 1e-6 {
            self.wpm = next;
            client.set_wpm(next);
        }
    }

    fn handle_key(&mut self, key: KeyEvent, client: &ServerClient) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('q') => {
                    self.should_quit = true;
                }
                KeyCode::Char('l') => {
                    self.sent.clear();
                    self.set_notice("Cleared sent history");
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Up => self.adjust_wpm(1.0, client),
            KeyCode::Down => self.adjust_wpm(-1.0, client),
            KeyCode::PageUp => self.adjust_wpm(5.0, client),
            KeyCode::PageDown => self.adjust_wpm(-5.0, client),
            KeyCode::Esc => {
                client.abort();
                self.set_notice("Aborted TX");
            }
            KeyCode::Backspace if self.connected => {
                client.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                if !self.connected {
                    self.set_notice("Not connected to server");
                    return;
                }
                match normalize_char(c) {
                    Some(' ') if self.buffer.is_empty() && !self.tx => {
                        // Ignore leading space when idle.
                    }
                    Some(norm) => {
                        client.push(norm.to_string());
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

/// Format `"14025000"` Hz -> `"14.025.00 MHz"` (falls back to raw string if non-numeric).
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

fn draw(f: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(5),
            Constraint::Length(1),
        ])
        .split(f.area());

    // 1. Header / status bar
    let tx_span = if app.tx {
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

    let key_span = if app.key {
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
        format!(" WPM: {} (↑/↓) ", format_wpm(app.wpm)),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let rig_text = if app.rig_freq.is_empty() && app.rig_mode.is_empty() {
        " Rig: -- ".to_string()
    } else {
        let fstr = format_freq_hz(&app.rig_freq);
        if app.rig_mode.is_empty() {
            format!(" {fstr} ")
        } else {
            format!(" {fstr}  {} ", app.rig_mode)
        }
    };
    let rig_span = Span::styled(rig_text, Style::default().fg(Color::White));

    let conn_span = if app.connected {
        Span::styled(
            format!(" Connected ({}) ", app.endpoint),
            Style::default().fg(Color::Green),
        )
    } else {
        let suffix = app
            .conn_error
            .as_deref()
            .map(|e| format!(" Reconnecting ({e}) "))
            .unwrap_or_else(|| format!(" Connecting to {}... ", app.endpoint));
        Span::styled(suffix, Style::default().fg(Color::Red))
    };

    let sep = Span::styled(" │ ", Style::default().fg(Color::DarkGray));
    let header = Paragraph::new(Line::from(vec![
        tx_span,
        sep.clone(),
        key_span,
        sep.clone(),
        wpm_span,
        sep.clone(),
        rig_span,
        sep,
        conn_span,
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" ft710-ctl :: morse-keyer ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, chunks[0]);

    // 2. Sent history box
    let sent_inner_w = chunks[1].width.saturating_sub(2);
    let sent_inner_h = chunks[1].height.saturating_sub(2);
    let sent_scroll = wrapped_scroll_offset(&app.sent, sent_inner_w, sent_inner_h);
    let sent_text = if app.sent.is_empty() {
        Line::from(Span::styled(
            "Transmitted characters appear here after leaving the input buffer.",
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Line::from(Span::styled(
            app.sent.as_str(),
            Style::default().fg(Color::Gray),
        ))
    };
    let sent_widget = Paragraph::new(sent_text)
        .wrap(Wrap { trim: false })
        .scroll((sent_scroll, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Sent ")
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    f.render_widget(sent_widget, chunks[1]);

    // 3. Transmit Buffer (active input box)
    let buf_border_color = if !app.connected {
        Color::Red
    } else if app.tx {
        Color::Yellow
    } else {
        Color::Cyan
    };

    let buf_title = if app.buffer.is_empty() {
        " Input Buffer (type to key live) ".to_string()
    } else {
        format!(" Input Buffer ({} queued) ", app.buffer.chars().count())
    };

    let mut buf_spans: Vec<Span> = Vec::new();
    let mut chars = app.buffer.chars();
    if let Some(first) = chars.next() {
        let rest: String = chars.collect();
        if app.tx {
            let first_display = if first == ' ' {
                "␣".to_string()
            } else {
                first.to_string()
            };
            buf_spans.push(Span::styled(
                first_display,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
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
        Style::default().fg(if app.connected {
            Color::Cyan
        } else {
            Color::DarkGray
        }),
    ));

    let buf_inner_w = chunks[2].width.saturating_sub(2);
    let buf_inner_h = chunks[2].height.saturating_sub(2);
    let buf_scroll = wrapped_scroll_offset(&format!("{} ", app.buffer), buf_inner_w, buf_inner_h);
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
                "  │  ↑/↓: WPM  │  Bksp: Undo  │  Esc: Abort  │  Ctrl+L: Clear  │  Ctrl+C: Quit",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else {
        Line::from(Span::styled(
            " ↑/↓: WPM (±1)  │  PgUp/PgDn: WPM (±5)  │  Bksp: Undo queued  │  Esc: Abort TX  │  Ctrl+L: Clear sent  │  Ctrl+C: Quit",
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

    // Restore terminal even on panic so the user's shell is never left in raw mode.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        default_hook(info);
    }));

    let endpoint = format!("{}:{}", cli.addr, cli.port);
    let client = ServerClient::spawn(cli.addr, cli.port, cli.wpm);
    let mut app = App::new(endpoint, cli.wpm);
    let mut guard = TerminalGuard::new()?;

    while !app.should_quit {
        while let Some(notice) = client.try_recv() {
            app.handle_notice(notice);
        }

        guard.terminal.draw(|f| draw(f, &app))?;

        if event::poll(Duration::from_millis(16))? {
            if let Event::Key(key) = event::read()? {
                app.handle_key(key, &client);
            }
        }
    }

    client.shutdown();
    Ok(())
}
