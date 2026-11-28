//! radio-server: TCP CW keyer + rig frequency daemon (pure Rust, no rigctl/flrig).
//!
//! One process handles both:
//!   - CW keying over a serial port. Two lines:
//!       --line     key line (carrier), default DTR
//!       --ptt-line PTT line (TX hold, no carrier), default RTS; "off" disables
//!     This is the classic "manual CW" setup: PTT switches TX/RX, the key gates
//!     the carrier. Requires the rig to have break-in OFF and RPTT SELECT = RTS
//!     (or whatever --ptt-line names) with PC KEYING = DTR on a Yaesu FT-710.
//!   - rig frequency/mode via direct CAT over the rig's serial port (--rig-device)
//!
//! TCP protocol (newline-terminated):
//!   - `<text>`     send Morse; replies OK/BUSY (dropped while busy)
//!   - `\status`    IDLE / BUSY
//!   - `\wpm <n>`   set speed; `\wpm` alone returns current speed
//!   - `\abort`     stop current transmission
//!   - `\freq`      rig frequency in Hz ("" on error)
//!   - `\mode`      rig mode ("" on error)

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use keyer_lib::player::{KeyEvent, Player, State};
use serialport::SerialPort;

#[derive(Parser)]
#[command(name = "radio-server", about = "TCP CW keyer + rig frequency daemon")]
struct Cli {
    /// Serial device for CW keying
    #[arg(long, default_value = "/dev/ttyUSB1")]
    serial: String,

    /// Keying line (carrier): dtr or rts
    #[arg(long, default_value = "dtr")]
    line: String,

    /// PTT line (TX hold): rts, dtr, or off
    #[arg(long, default_value = "rts")]
    ptt_line: String,

    /// Invert line polarity (key/PTT on = low)
    #[arg(long)]
    invert: bool,

    /// TCP listen address
    #[arg(long, default_value = "127.0.0.1")]
    addr: String,

    /// TCP listen port
    #[arg(long, default_value_t = 6789)]
    port: u16,

    /// Keying speed in WPM
    #[arg(long, default_value_t = 20.0)]
    wpm: f64,

    /// Rig CAT serial device
    #[arg(long, default_value = "/dev/ttyUSB0")]
    rig_device: String,

    /// Rig CAT serial baud rate
    #[arg(long, default_value_t = 38400)]
    rig_baud: u32,

    /// Disable rig control entirely
    #[arg(long)]
    no_rig: bool,
}

#[derive(Clone, Copy)]
enum Line {
    Dtr,
    Rts,
}

fn parse_line(name: &str) -> Option<Line> {
    match name {
        "dtr" => Some(Line::Dtr),
        "rts" => Some(Line::Rts),
        _ => None,
    }
}

struct Shared {
    player: Player,
    port: Box<dyn SerialPort>,
    key_line: Line,
    ptt_line: Option<Line>,
    invert: bool,
    wpm: f64,
    busy: bool,
}

impl Shared {
    fn set_line(&mut self, line: Line, on: bool) {
        let level = if self.invert { !on } else { on };
        let _ = match line {
            Line::Dtr => self.port.write_data_terminal_ready(level),
            Line::Rts => self.port.write_request_to_send(level),
        };
    }

    fn key(&mut self, on: bool) {
        self.set_line(self.key_line, on);
    }

    fn ptt(&mut self, on: bool) {
        if let Some(line) = self.ptt_line {
            self.set_line(line, on);
        }
    }

    fn reset(&mut self) {
        self.player = Player::new(self.wpm);
        self.busy = false;
        self.key(false);
        self.ptt(false);
    }
}

fn morse(ch: char) -> Option<&'static str> {
    let c = ch.to_ascii_uppercase();
    Some(match c {
        'A' => ".-", 'B' => "-...", 'C' => "-.-.", 'D' => "-..", 'E' => ".",
        'F' => "..-.", 'G' => "--.", 'H' => "....", 'I' => "..", 'J' => ".---",
        'K' => "-.-", 'L' => ".-..", 'M' => "--", 'N' => "-.", 'O' => "---",
        'P' => ".--.", 'Q' => "--.-", 'R' => ".-.", 'S' => "...", 'T' => "-",
        'U' => "..-", 'V' => "...-", 'W' => ".--", 'X' => "-..-", 'Y' => "-.--",
        'Z' => "--..",
        '0' => "-----", '1' => ".----", '2' => "..---", '3' => "...--", '4' => "....-",
        '5' => ".....", '6' => "-....", '7' => "--...", '8' => "---..", '9' => "----.",
        '.' => ".-.-.-", ',' => "--..--", '?' => "..--..", '/' => "-..-.",
        '@' => ".--.-.", '=' => "-...-", '(' => "-.--.", ')' => "-.--.-",
        '-' => "-....-", '+' => ".-.-.", ':' => "---...", ';' => "-.-.-.",
        '"' => ".-..-.", '\'' => ".----.", '!' => "-.-.--", '&' => ".-...",
        _ => return None,
    })
}

fn text_to_code(text: &str) -> String {
    let mut out = String::new();
    let mut first_word = true;
    for word in text.split_whitespace() {
        if !first_word {
            out.push('/');
        }
        first_word = false;
        let mut emitted = false;
        for ch in word.chars() {
            let Some(code) = morse(ch) else { continue };
            if emitted {
                out.push(' ');
            }
            emitted = true;
            out.push_str(code);
        }
    }
    out
}

type RigPort = Arc<Mutex<Option<Box<dyn SerialPort>>>>;

/// Send a CAT command and read back the response up to and including `;`.
fn query_cat(rig: &RigPort, cmd: &[u8]) -> String {
    let mut guard = match rig.lock() {
        Ok(g) => g,
        Err(_) => return String::new(),
    };
    let Some(port) = guard.as_mut() else {
        return String::new();
    };
    let _ = port.clear(serialport::ClearBuffer::Input);
    if port.write_all(cmd).is_err() {
        return String::new();
    }
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match port.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                out.push(byte[0]);
                if byte[0] == b';' {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `FA020999060;` -> "20999060"
fn parse_freq(resp: &str) -> String {
    let digits: String = resp.chars().filter(|c| c.is_ascii_digit()).collect();
    match digits.parse::<u64>() {
        Ok(f) => f.to_string(),
        Err(_) => String::new(),
    }
}

/// `MD03;` -> "CW-U"
fn parse_mode(resp: &str) -> String {
    let code = resp.chars().nth(3);
    match code {
        Some('1') => "LSB".to_string(),
        Some('2') => "USB".to_string(),
        Some('3') => "CW-U".to_string(),
        Some('4') => "FM".to_string(),
        Some('5') => "AM".to_string(),
        Some('6') => "RTTY-L".to_string(),
        Some('7') => "CW-L".to_string(),
        Some('8') => "DATA-L".to_string(),
        Some('9') => "RTTY-U".to_string(),
        Some('A') => "DATA-FM".to_string(),
        Some('B') => "FM-N".to_string(),
        Some('C') => "DATA-U".to_string(),
        Some('D') => "AM-N".to_string(),
        Some('E') => "PSK".to_string(),
        Some('F') => "DATA-FM-N".to_string(),
        _ => String::new(),
    }
}

fn handle_line(line: &str, shared: &Arc<Mutex<Shared>>, rig: &RigPort) -> String {
    let line = line.trim();
    let lower = line.to_ascii_lowercase();

    if lower == "\\status" {
        return if shared.lock().unwrap().busy {
            "BUSY".into()
        } else {
            "IDLE".into()
        };
    }
    if lower == "\\abort" {
        shared.lock().unwrap().reset();
        return "OK".into();
    }
    if lower == "\\freq" {
        return parse_freq(&query_cat(rig, b"FA;"));
    }
    if lower == "\\mode" {
        return parse_mode(&query_cat(rig, b"MD0;"));
    }
    if let Some(rest) = lower.strip_prefix("\\wpm") {
        let rest = rest.trim();
        if rest.is_empty() {
            return format!("{}", shared.lock().unwrap().wpm);
        }
        if let Ok(wpm) = rest.parse::<f64>() {
            if wpm > 0.0 {
                let mut s = shared.lock().unwrap();
                s.wpm = wpm;
                s.reset();
                return "OK".into();
            }
        }
        return "ERR".into();
    }

    let code = text_to_code(line);
    if code.is_empty() {
        return "OK".into();
    }

    let mut s = shared.lock().unwrap();
    if s.busy {
        return "BUSY".into();
    }
    s.player.set_code(&code);
    s.busy = true;
    s.ptt(true);
    "OK".into()
}

fn handle_client(stream: TcpStream, shared: Arc<Mutex<Shared>>, rig: RigPort) {
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let reply = handle_line(&line, &shared, &rig);
        let _ = writeln!(writer, "{}", reply);
        let _ = writer.flush();
    }
}

fn tick_loop(shared: Arc<Mutex<Shared>>) {
    let start = Instant::now();
    loop {
        let now = start.elapsed().as_micros() as u64;
        {
            let mut s = shared.lock().unwrap();
            if let Some(event) = s.player.tick(now) {
                match event {
                    KeyEvent::On => s.key(true),
                    KeyEvent::Off => s.key(false),
                }
            }
            if s.busy && s.player.state() == &State::Idle {
                s.busy = false;
                s.key(false);
                s.ptt(false);
            }
        }
        thread::sleep(Duration::from_micros(200));
    }
}

fn main() {
    let cli = Cli::parse();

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
                eprintln!("unknown --ptt-line {} (expected rts, dtr, or off)", cli.ptt_line);
                std::process::exit(1);
            }
        }
    };

    let mut port = match serialport::new(&cli.serial, 9600).open() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("failed to open {}: {e}", cli.serial);
            std::process::exit(1);
        }
    };
    let _ = port.write_data_terminal_ready(false);
    let _ = port.write_request_to_send(false);

    // Open the rig CAT port (read/write) for frequency/mode.
    let rig: RigPort = Arc::new(Mutex::new(if cli.no_rig {
        None
    } else {
        match serialport::new(&cli.rig_device, cli.rig_baud)
            .timeout(Duration::from_millis(500))
            .open()
        {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("failed to open rig {}: {e}", cli.rig_device);
                None
            }
        }
    }));

    let shared = Arc::new(Mutex::new(Shared {
        player: Player::new(cli.wpm),
        port,
        key_line,
        ptt_line,
        invert: cli.invert,
        wpm: cli.wpm,
        busy: false,
    }));

    {
        let tick_shared = Arc::clone(&shared);
        thread::spawn(move || tick_loop(tick_shared));
    }

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            running.store(false, Ordering::SeqCst);
        });
    }

    let addr = format!("{}:{}", cli.addr, cli.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    let _ = listener.set_nonblocking(true);
    println!(
        "radio-server listening on {addr}, key {} / ptt {}, rig CAT on {}",
        cli.line,
        cli.ptt_line,
        cli.rig_device
    );

    loop {
        if !running.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let client_shared = Arc::clone(&shared);
                let client_rig = Arc::clone(&rig);
                thread::spawn(move || handle_client(stream, client_shared, client_rig));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                eprintln!("accept error: {e}");
                break;
            }
        }
    }
}
