//! `server`: TCP CW keyer + Yaesu FT-710 CAT daemon (`ft710-ctl`).
//!
//! One process handles both:
//! - CW keying over a serial port (default DTR = key carrier, RTS = PTT TX hold).
//! - Rig frequency/mode via direct FT-710 CAT over serial (`FA;` / `MD0;`).
//!
//! Automatically detects the FT-710's CP2105 dual USB-UART bridge (`VID=10c4, PID=ea70`,
//! `if00` = CAT, `if01` = CW keyer) and transparently reconnects across USB unplug/replug
//! or `/dev/ttyUSB*` renumbering without restarting `server`.
//!
//! Supports one-shot contest macros (`not1mm`), real-time streaming keyboard keying, and
//! direct real-time paddle keying (`morse-keyer`). See `API.md` for the full protocol.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use serialport::SerialPort;

use ft710_ctl::keyer::{EngineDelta, KeyerEngine};
use ft710_ctl::protocol::{
    format_buf_reply, format_wpm, Command, ServerEvent, DEFAULT_ADDR, DEFAULT_BK_DELAY_MS,
    DEFAULT_PORT,
};
use ft710_ctl::rig::{find_ft710_ports, serial_port_alive, CatExchange, CatStatus, RigCat};

#[derive(Parser)]
#[command(
    name = "server",
    about = "Yaesu FT-710 TCP CW keyer + CAT daemon (ft710-ctl)"
)]
struct Cli {
    /// Serial device for CW keying (omit to auto-detect FT-710 CP2105 if01)
    #[arg(long)]
    serial: Option<String>,

    /// Keying line (carrier): dtr or rts
    #[arg(long, default_value = "dtr")]
    line: String,

    /// PTT line (TX hold): rts, dtr, or off
    #[arg(long, default_value = "rts")]
    ptt_line: String,

    /// Invert line polarity (key/PTT on = low)
    #[arg(long)]
    invert: bool,

    /// Do not open the CW keying serial port (useful for testing or practice)
    #[arg(long)]
    dry_run: bool,

    /// TCP listen address
    #[arg(long, default_value = DEFAULT_ADDR)]
    addr: String,

    /// TCP listen port
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,

    /// Initial keying speed in WPM
    #[arg(long, default_value_t = 20.0)]
    wpm: f64,

    /// Rig CAT serial device (omit to auto-detect FT-710 CP2105 if00)
    #[arg(long)]
    rig_device: Option<String>,

    /// Rig CAT serial baud rate
    #[arg(long, default_value_t = 38400)]
    rig_baud: u32,

    /// Disable rig CAT control entirely
    #[arg(long)]
    no_rig: bool,

    /// PTT break-in delay in ms after manual `\key 0` before returning to RX
    #[arg(long, alias = "bk-delay", default_value_t = DEFAULT_BK_DELAY_MS)]
    ptt_hang_ms: u64,

    /// Log all API traffic, push events, and radio serial (CAT + DTR/RTS) activity
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Clone, Copy)]
struct Logger {
    enabled: bool,
    start: Instant,
}

impl Logger {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            start: Instant::now(),
        }
    }

    fn log(&self, tag: &str, msg: std::fmt::Arguments<'_>) {
        if !self.enabled {
            return;
        }
        let secs = self.start.elapsed().as_secs_f64();
        eprintln!("[+{secs:8.3}s] [{tag}] {msg}");
    }

    fn log_cat(&self, ex: &CatExchange) {
        if !self.enabled {
            return;
        }
        let ms = ex.elapsed.as_secs_f64() * 1000.0;
        match &ex.status {
            CatStatus::Ok => self.log(
                "rig/cat",
                format_args!(
                    "-> {:?} <- {:?} (parsed={:?}, {ms:.2}ms)",
                    ex.cmd, ex.raw, ex.parsed
                ),
            ),
            CatStatus::Disabled => {
                self.log("rig/cat", format_args!("-> {:?} (not connected)", ex.cmd));
            }
            CatStatus::Error(err) => self.log(
                "rig/cat",
                format_args!(
                    "-> {:?} <- {:?} (err={:?}, {ms:.2}ms)",
                    ex.cmd, ex.raw, err
                ),
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum Line {
    Dtr,
    Rts,
}

impl Line {
    fn label(self) -> &'static str {
        match self {
            Line::Dtr => "DTR",
            Line::Rts => "RTS",
        }
    }
}

fn parse_line(name: &str) -> Option<Line> {
    match name {
        "dtr" => Some(Line::Dtr),
        "rts" => Some(Line::Rts),
        _ => None,
    }
}

struct OpenKeyerPort {
    path: String,
    port: Box<dyn SerialPort>,
}

struct KeyerHardware {
    dry_run: bool,
    open: Option<OpenKeyerPort>,
    key_line: Line,
    ptt_line: Option<Line>,
    invert: bool,
    logger: Logger,
}

impl KeyerHardware {
    fn is_connected(&self) -> bool {
        self.open.is_some()
    }

    fn current_path(&self) -> Option<&str> {
        self.open.as_ref().map(|o| o.path.as_str())
    }

    fn attach(&mut self, path: String, port: Box<dyn SerialPort>) {
        self.open = Some(OpenKeyerPort { path, port });
    }

    /// Passive health check; if the USB keyer port vanished, drops the stale handle and
    /// returns the lost path.
    fn check_health(&mut self) -> Option<String> {
        let alive = match self.open.as_mut() {
            Some(o) => serial_port_alive(&o.path, o.port.as_mut()),
            None => return None,
        };
        if !alive {
            self.open.take().map(|o| o.path)
        } else {
            None
        }
    }

    fn set_line(&mut self, role: &str, line: Line, on: bool) {
        let state_str = if on { "ON" } else { "OFF" };
        let level = if self.invert { !on } else { on };
        let level_str = if level { "high" } else { "low" };

        if self.dry_run {
            self.logger
                .log(role, format_args!("{} {state_str} (dry-run)", line.label()));
            return;
        }

        let Some(open) = self.open.as_mut() else {
            self.logger.log(
                role,
                format_args!("{} {state_str} (disconnected)", line.label()),
            );
            return;
        };

        let res = match line {
            Line::Dtr => open.port.write_data_terminal_ready(level),
            Line::Rts => open.port.write_request_to_send(level),
        };
        match res {
            Ok(()) => self.logger.log(
                role,
                format_args!("{} {state_str} (level={level_str})", line.label()),
            ),
            Err(e) => {
                let path = open.path.clone();
                self.logger.log(
                    role,
                    format_args!(
                        "{} {state_str} (level={level_str}) ERR: {e} — dropping {path}",
                        line.label()
                    ),
                );
                eprintln!("ft710-ctl: keyer disconnected ({path}: {e})");
                self.open = None;
            }
        }
    }

    fn key(&mut self, on: bool) {
        self.set_line("rig/key", self.key_line, on);
    }

    fn ptt(&mut self, on: bool) {
        if let Some(line) = self.ptt_line {
            self.set_line("rig/ptt", line, on);
        }
    }

    fn release_all(&mut self) {
        self.key(false);
        self.ptt(false);
    }
}

fn open_keyer_port(path: &str, invert: bool) -> Result<Box<dyn SerialPort>, serialport::Error> {
    let mut port = serialport::new(path, 9600).open()?;
    // Immediately force key & PTT inactive so opening never causes a spurious TX spike.
    let _ = port.write_data_terminal_ready(invert);
    let _ = port.write_request_to_send(invert);
    Ok(port)
}

fn open_cat_port(path: &str, baud: u32) -> Result<Box<dyn SerialPort>, serialport::Error> {
    serialport::new(path, baud)
        .timeout(Duration::from_millis(500))
        .open()
}

struct ServerState {
    engine: KeyerEngine,
    hw: KeyerHardware,
    manual_key_owner: Option<u64>,
}

/// Broadcasts async `!` events to `\subscribe`d clients without blocking `tick_loop`.
///
/// Lock hierarchy: always acquire `ServerState` BEFORE `EventHub` (never the reverse).
#[derive(Default)]
struct EventHub {
    subscribers: HashMap<u64, SyncSender<String>>,
}

impl EventHub {
    fn subscribe(&mut self, id: u64, tx: SyncSender<String>) {
        self.subscribers.insert(id, tx);
    }

    fn unsubscribe(&mut self, id: u64) {
        self.subscribers.remove(&id);
    }

    fn broadcast_events(&mut self, events: &[ServerEvent]) {
        if events.is_empty() || self.subscribers.is_empty() {
            return;
        }
        let lines: Vec<String> = events.iter().map(ServerEvent::to_line).collect();
        self.subscribers.retain(|_, tx| {
            for line in &lines {
                match tx.try_send(line.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        // Drop excess event for a lagging client rather than stalling CW timing.
                    }
                    Err(TrySendError::Disconnected(_)) => return false,
                }
            }
            true
        });
    }
}

fn apply_delta_locked(state: &mut ServerState, hub: &Mutex<EventHub>, delta: EngineDelta) {
    if let Some(tx_on) = delta.tx_changed {
        if tx_on {
            state.hw.ptt(true);
        }
    }
    if let Some(key_on) = delta.key_changed {
        state.hw.key(key_on);
    }
    if let Some(tx_on) = delta.tx_changed {
        if !tx_on {
            state.hw.ptt(false);
        }
    }

    let mut events = Vec::new();
    if let Some(key_on) = delta.key_changed {
        events.push(ServerEvent::Key(key_on));
    }
    for ch in delta.completed {
        events.push(ServerEvent::Done(ch));
    }
    if delta.buffer_changed {
        events.push(ServerEvent::Buf(state.engine.buffer()));
    }
    if let Some(tx_on) = delta.tx_changed {
        events.push(ServerEvent::Tx(tx_on));
    }

    if !events.is_empty() {
        hub.lock().unwrap().broadcast_events(&events);
    }
}

fn handle_command(
    raw_line: &str,
    client_id: u64,
    client_tx: &SyncSender<String>,
    state: &Arc<Mutex<ServerState>>,
    hub: &Arc<Mutex<EventHub>>,
    rig: &Arc<RigCat>,
    logger: Logger,
) {
    let trimmed = raw_line.trim_end_matches(['\r', '\n']);
    logger.log(&format!("api #{client_id} ->"), format_args!("{trimmed:?}"));

    match Command::parse(raw_line) {
        Command::Status => {
            let reply = if state.lock().unwrap().engine.is_busy() {
                "BUSY"
            } else {
                "IDLE"
            };
            let _ = client_tx.send(reply.to_string());
        }
        Command::Abort => {
            let mut s = state.lock().unwrap();
            s.manual_key_owner = None;
            let delta = s.engine.abort();
            let key_handled = delta.key_changed.is_some();
            let tx_handled = delta.tx_changed.is_some();
            apply_delta_locked(&mut s, hub, delta);
            // Force-release lines even if engine was already idle.
            if !key_handled {
                s.hw.key(false);
            }
            if !tx_handled {
                s.hw.ptt(false);
            }
            drop(s);
            let _ = client_tx.send("OK".to_string());
        }
        Command::Freq => {
            let ex = rig.query_freq_traced();
            logger.log_cat(&ex);
            let _ = client_tx.send(ex.parsed);
        }
        Command::Mode => {
            let ex = rig.query_mode_traced();
            logger.log_cat(&ex);
            let _ = client_tx.send(ex.parsed);
        }
        Command::GetWpm => {
            let wpm = state.lock().unwrap().engine.wpm();
            let _ = client_tx.send(format_wpm(wpm));
        }
        Command::SetWpm(wpm) => {
            let mut s = state.lock().unwrap();
            let ok = s.engine.set_wpm(wpm);
            if ok {
                hub.lock()
                    .unwrap()
                    .broadcast_events(&[ServerEvent::Wpm(wpm)]);
            }
            drop(s);
            let _ = client_tx.send(if ok { "OK" } else { "ERR" }.to_string());
        }
        Command::SendBatch(text) => {
            let mut s = state.lock().unwrap();
            let reply = match s.engine.send_batch(&text) {
                Ok(delta) => {
                    apply_delta_locked(&mut s, hub, delta);
                    "OK"
                }
                Err(_) => "BUSY",
            };
            drop(s);
            let _ = client_tx.send(reply.to_string());
        }
        Command::Push(text) => {
            let mut s = state.lock().unwrap();
            let delta = s.engine.push_stream(&text);
            apply_delta_locked(&mut s, hub, delta);
            drop(s);
            let _ = client_tx.send("OK".to_string());
        }
        Command::Pop => {
            let mut s = state.lock().unwrap();
            let reply = match s.engine.pop_queued() {
                Some(delta) => {
                    apply_delta_locked(&mut s, hub, delta);
                    "OK"
                }
                None => "EMPTY",
            };
            drop(s);
            let _ = client_tx.send(reply.to_string());
        }
        Command::GetBuf => {
            let buf = state.lock().unwrap().engine.buffer();
            let _ = client_tx.send(format_buf_reply(&buf));
        }
        Command::ManualKey(on) => {
            let mut s = state.lock().unwrap();
            s.manual_key_owner = if on { Some(client_id) } else { None };
            let delta = s.engine.manual_key(on);
            apply_delta_locked(&mut s, hub, delta);
            drop(s);
            let _ = client_tx.send("OK".to_string());
        }
        Command::GetBkDelay => {
            let ms = state.lock().unwrap().engine.manual_ptt_hang_ms();
            let _ = client_tx.send(ms.to_string());
        }
        Command::SetBkDelay(ms) => {
            let mut s = state.lock().unwrap();
            s.engine.set_manual_ptt_hang_ms(ms);
            hub.lock()
                .unwrap()
                .broadcast_events(&[ServerEvent::BkDelay(ms)]);
            drop(s);
            let _ = client_tx.send("OK".to_string());
        }
        Command::Subscribe => {
            let s = state.lock().unwrap();
            let snapshot = [
                ServerEvent::Wpm(s.engine.wpm()),
                ServerEvent::BkDelay(s.engine.manual_ptt_hang_ms()),
                ServerEvent::Tx(s.engine.is_busy()),
                ServerEvent::Key(s.engine.is_key_down()),
                ServerEvent::Buf(s.engine.buffer()),
            ];
            let mut h = hub.lock().unwrap();
            let _ = client_tx.send("OK".to_string());
            for ev in &snapshot {
                let _ = client_tx.try_send(ev.to_line());
            }
            h.subscribe(client_id, client_tx.clone());
        }
        Command::Unsubscribe => {
            hub.lock().unwrap().unsubscribe(client_id);
            let _ = client_tx.send("OK".to_string());
        }
        Command::Invalid => {
            let _ = client_tx.send("ERR".to_string());
        }
    }
}

fn handle_client(
    stream: TcpStream,
    client_id: u64,
    state: Arc<Mutex<ServerState>>,
    hub: Arc<Mutex<EventHub>>,
    rig: Arc<RigCat>,
    logger: Logger,
) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    logger.log(
        &format!("tcp #{client_id}"),
        format_args!("connected peer={peer}"),
    );

    let _ = stream.set_nodelay(true);
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };

    let (client_tx, client_rx) = mpsc::sync_channel::<String>(256);

    // Dedicated per-client writer thread so slow readers never block tick_loop or other clients.
    let writer_handle = thread::spawn(move || {
        let out_tag = format!("api #{client_id} <-");
        while let Ok(line) = client_rx.recv() {
            logger.log(&out_tag, format_args!("{line:?}"));
            if writeln!(writer, "{line}").is_err() || writer.flush().is_err() {
                break;
            }
        }
    });

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        handle_command(&line, client_id, &client_tx, &state, &hub, &rig, logger);
    }

    // Safety watchdog: if this client disconnected while holding `\key 1`, release key + PTT immediately.
    {
        let mut s = state.lock().unwrap();
        if s.manual_key_owner == Some(client_id) {
            s.manual_key_owner = None;
            logger.log(
                &format!("tcp #{client_id}"),
                format_args!("disconnected while holding manual key; aborting TX"),
            );
            let delta = s.engine.abort();
            let key_handled = delta.key_changed.is_some();
            let tx_handled = delta.tx_changed.is_some();
            apply_delta_locked(&mut s, &hub, delta);
            if !key_handled {
                s.hw.key(false);
            }
            if !tx_handled {
                s.hw.ptt(false);
            }
        }
    }

    hub.lock().unwrap().unsubscribe(client_id);
    drop(client_tx);
    let _ = writer_handle.join();
    logger.log(&format!("tcp #{client_id}"), format_args!("disconnected"));
}

fn tick_loop(state: Arc<Mutex<ServerState>>, hub: Arc<Mutex<EventHub>>, running: Arc<AtomicBool>) {
    let start = Instant::now();
    while running.load(Ordering::Relaxed) {
        let now = start.elapsed().as_micros() as u64;
        {
            let mut s = state.lock().unwrap();
            let delta = s.engine.tick(now);
            apply_delta_locked(&mut s, &hub, delta);
        }
        thread::sleep(Duration::from_micros(200));
    }
}

struct MonitorConfig {
    dry_run: bool,
    no_rig: bool,
    serial_override: Option<String>,
    rig_override: Option<String>,
    rig_baud: u32,
    invert: bool,
    key_label: String,
    ptt_label: String,
}

/// Background USB hot-plug monitor: detects FT-710 disconnect even while idle, aborts TX cleanly,
/// and automatically reconnects both CAT (`if00`) and CW keyer (`if01`) when replugged.
fn rig_monitor_loop(
    cfg: MonitorConfig,
    state: Arc<Mutex<ServerState>>,
    hub: Arc<Mutex<EventHub>>,
    rig: Arc<RigCat>,
    running: Arc<AtomicBool>,
) {
    let mut last_keyer_err = String::new();
    let mut last_cat_err = String::new();

    while running.load(Ordering::Relaxed) {
        // Sleep 1s in 50ms slices so Ctrl+C exits promptly.
        for _ in 0..20 {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }

        // 1. Passive health checks on currently open handles.
        if !cfg.dry_run {
            let mut s = state.lock().unwrap();
            if let Some(lost) = s.hw.check_health() {
                eprintln!("ft710-ctl: keyer disconnected ({lost})");
                if s.engine.is_busy() || s.manual_key_owner.is_some() {
                    s.manual_key_owner = None;
                    let delta = s.engine.abort();
                    apply_delta_locked(&mut s, &hub, delta);
                }
            }
        }
        if !cfg.no_rig {
            if let Some(lost) = rig.check_health() {
                eprintln!("ft710-ctl: rig CAT disconnected ({lost})");
            }
        }

        // 2. Reconnect any missing enabled port (serial open happens outside locks!).
        let need_keyer = !cfg.dry_run && !state.lock().unwrap().hw.is_connected();
        let need_cat = !cfg.no_rig && !rig.is_connected();
        if !need_keyer && !need_cat {
            continue;
        }

        let detected = if (need_keyer && cfg.serial_override.is_none())
            || (need_cat && cfg.rig_override.is_none())
        {
            find_ft710_ports()
        } else {
            Default::default()
        };

        if need_keyer {
            let target = cfg.serial_override.as_ref().or(detected.keyer.as_ref());
            if let Some(path) = target {
                match open_keyer_port(path, cfg.invert) {
                    Ok(port) => {
                        state.lock().unwrap().hw.attach(path.clone(), port);
                        last_keyer_err.clear();
                        println!(
                            "ft710-ctl: keyer connected on {path} (key {}, ptt {})",
                            cfg.key_label, cfg.ptt_label
                        );
                    }
                    Err(e) => {
                        let msg = format!("{path}: {e}");
                        if last_keyer_err != msg {
                            eprintln!("ft710-ctl: waiting to open keyer {msg}");
                            last_keyer_err = msg;
                        }
                    }
                }
            }
        }

        if need_cat {
            let target = cfg.rig_override.as_ref().or(detected.cat.as_ref());
            if let Some(path) = target {
                match open_cat_port(path, cfg.rig_baud) {
                    Ok(port) => {
                        rig.attach(path.clone(), port);
                        last_cat_err.clear();
                        println!(
                            "ft710-ctl: rig CAT connected on {path} ({} baud)",
                            cfg.rig_baud
                        );
                    }
                    Err(e) => {
                        let msg = format!("{path}: {e}");
                        if last_cat_err != msg {
                            eprintln!("ft710-ctl: waiting to open rig CAT {msg}");
                            last_cat_err = msg;
                        }
                    }
                }
            }
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let logger = Logger::new(cli.verbose);

    if !cli.wpm.is_finite() || cli.wpm <= 0.0 {
        eprintln!("invalid --wpm {} (must be > 0)", cli.wpm);
        std::process::exit(1);
    }

    let key_line = match parse_line(&cli.line) {
        Some(l) => l,
        None => {
            eprintln!("unknown --line {} (expected dtr or rts)", cli.line);
            std::process::exit(1);
        }
    };

    let ptt_line = if cli.ptt_line == "off" || cli.ptt_line == "none" {
        None
    } else {
        match parse_line(&cli.ptt_line) {
            Some(l) => Some(l),
            None => {
                eprintln!(
                    "unknown --ptt-line {} (expected rts, dtr, or off)",
                    cli.ptt_line
                );
                std::process::exit(1);
            }
        }
    };

    // Initial auto-detection (never fatal if FT-710 is unplugged; monitor thread will reconnect).
    let detected = if (!cli.dry_run && cli.serial.is_none()) || (!cli.no_rig && cli.rig_device.is_none())
    {
        find_ft710_ports()
    } else {
        Default::default()
    };

    let initial_keyer = if cli.dry_run {
        None
    } else {
        let target = cli.serial.as_ref().or(detected.keyer.as_ref());
        target.and_then(|path| match open_keyer_port(path, cli.invert) {
            Ok(port) => Some(OpenKeyerPort {
                path: path.clone(),
                port,
            }),
            Err(e) => {
                eprintln!("ft710-ctl: failed to open keyer {path}: {e} (will keep retrying)");
                None
            }
        })
    };

    let initial_cat = if cli.no_rig {
        None
    } else {
        let target = cli.rig_device.as_ref().or(detected.cat.as_ref());
        target.and_then(|path| match open_cat_port(path, cli.rig_baud) {
            Ok(port) => Some((path.clone(), port)),
            Err(e) => {
                eprintln!("ft710-ctl: failed to open rig CAT {path}: {e} (will keep retrying)");
                None
            }
        })
    };

    let rig = Arc::new(RigCat::new(initial_cat));
    let state = Arc::new(Mutex::new(ServerState {
        engine: KeyerEngine::with_manual_ptt_hang(cli.wpm, cli.ptt_hang_ms.saturating_mul(1_000)),
        hw: KeyerHardware {
            dry_run: cli.dry_run,
            open: initial_keyer,
            key_line,
            ptt_line,
            invert: cli.invert,
            logger,
        },
        manual_key_owner: None,
    }));
    let hub = Arc::new(Mutex::new(EventHub::default()));
    let running = Arc::new(AtomicBool::new(true));

    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            running.store(false, Ordering::SeqCst);
        });
    }

    let tick_handle = {
        let state = Arc::clone(&state);
        let hub = Arc::clone(&hub);
        let running = Arc::clone(&running);
        thread::spawn(move || tick_loop(state, hub, running))
    };

    let monitor_handle = if !cli.dry_run || !cli.no_rig {
        let cfg = MonitorConfig {
            dry_run: cli.dry_run,
            no_rig: cli.no_rig,
            serial_override: cli.serial.clone(),
            rig_override: cli.rig_device.clone(),
            rig_baud: cli.rig_baud,
            invert: cli.invert,
            key_label: cli.line.clone(),
            ptt_label: cli.ptt_line.clone(),
        };
        let state = Arc::clone(&state);
        let hub = Arc::clone(&hub);
        let rig = Arc::clone(&rig);
        let running = Arc::clone(&running);
        Some(thread::spawn(move || {
            rig_monitor_loop(cfg, state, hub, rig, running);
        }))
    } else {
        None
    };

    let addr = format!("{}:{}", cli.addr, cli.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    let _ = listener.set_nonblocking(true);

    let keyer_desc = if cli.dry_run {
        "dry-run (no serial)".to_string()
    } else {
        match state.lock().unwrap().hw.current_path() {
            Some(p) => format!("{p} (key {}, ptt {})", cli.line, cli.ptt_line),
            None => format!(
                "waiting for FT-710 ({})",
                cli.serial.as_deref().unwrap_or("CP2105 if01")
            ),
        }
    };
    let rig_desc = if cli.no_rig {
        "disabled".to_string()
    } else {
        match rig.current_path() {
            Some(p) => format!("{p} ({} baud)", cli.rig_baud),
            None => format!(
                "waiting for FT-710 ({})",
                cli.rig_device.as_deref().unwrap_or("CP2105 if00")
            ),
        }
    };
    println!(
        "ft710-ctl server listening on {addr}, keyer: {keyer_desc}, rig CAT: {rig_desc}, {} WPM{}",
        format_wpm(cli.wpm),
        if cli.verbose { " (verbose)" } else { "" }
    );

    let next_client_id = AtomicU64::new(1);
    while running.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let id = next_client_id.fetch_add(1, Ordering::Relaxed);
                let client_state = Arc::clone(&state);
                let client_hub = Arc::clone(&hub);
                let client_rig = Arc::clone(&rig);
                thread::spawn(move || {
                    handle_client(stream, id, client_state, client_hub, client_rig, logger);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("accept error: {e}");
                break;
            }
        }
    }

    // Ensure key and PTT are safely released on exit.
    running.store(false, Ordering::SeqCst);
    let _ = tick_handle.join();
    if let Some(h) = monitor_handle {
        let _ = h.join();
    }
    {
        let mut s = state.lock().unwrap();
        let _ = s.engine.abort();
        s.hw.release_all();
    }
}
