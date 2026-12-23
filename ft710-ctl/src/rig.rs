//! Yaesu FT-710 USB CP2105 auto-detection and CAT serial queries (frequency & mode).
//!
//! FT-710 uses a Silicon Labs CP2105 Dual USB-to-UART Bridge (`VID=10c4`, `PID=ea70`):
//! - USB interface `00` (`Enhanced COM`): CAT control (`38400` baud, 8N1)
//! - USB interface `01` (`Standard COM`): CW hardware keying (DTR = key, RTS = PTT)

use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serialport::{SerialPort, SerialPortType};

pub const FT710_USB_VID: u16 = 0x10c4;
pub const FT710_USB_PID: u16 = 0xea70;
pub const FT710_CAT_INTERFACE: u8 = 0;
pub const FT710_KEYER_INTERFACE: u8 = 1;

/// Auto-detected FT-710 CP2105 serial device paths.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Ft710Ports {
    /// Enhanced COM (`if00`) — CAT control.
    pub cat: Option<String>,
    /// Standard COM (`if01`) — CW keying (DTR/RTS).
    pub keyer: Option<String>,
}

/// Scan connected USB serial ports for the FT-710's Silicon Labs CP2105 bridge.
pub fn find_ft710_ports() -> Ft710Ports {
    let Ok(ports) = serialport::available_ports() else {
        return Ft710Ports::default();
    };

    let mut result = Ft710Ports::default();
    let mut fallback = Vec::new();

    for p in ports {
        let SerialPortType::UsbPort(info) = p.port_type else {
            continue;
        };
        if info.vid != FT710_USB_VID || info.pid != FT710_USB_PID {
            continue;
        }
        match info.interface {
            Some(FT710_CAT_INTERFACE) if result.cat.is_none() => {
                result.cat = Some(p.port_name);
            }
            Some(FT710_KEYER_INTERFACE) if result.keyer.is_none() => {
                result.keyer = Some(p.port_name);
            }
            None => fallback.push(p.port_name),
            _ => {}
        }
    }

    if (result.cat.is_none() || result.keyer.is_none()) && !fallback.is_empty() {
        fallback.sort();
        if result.cat.is_none() {
            result.cat = fallback.first().cloned();
        }
        if result.keyer.is_none() && fallback.len() >= 2 {
            result.keyer = fallback.get(1).cloned();
        }
    }

    result
}

/// Passive health check for an open USB serial port.
/// Uses `Path::exists` + `TIOCMGET` (`read_clear_to_send`) which never touches DTR/RTS
/// and immediately fails with `ENODEV`/`EIO` if the underlying USB device was unplugged.
pub fn serial_port_alive(path: &str, port: &mut dyn SerialPort) -> bool {
    Path::new(path).exists() && port.read_clear_to_send().is_ok()
}

/// Result status of a single CAT serial exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatStatus {
    Ok,
    Disabled,
    Error(String),
}

/// Full trace of a CAT serial command/response exchange (for verbose logging).
#[derive(Debug, Clone)]
pub struct CatExchange {
    pub cmd: &'static str,
    pub raw: String,
    pub parsed: String,
    pub elapsed: Duration,
    pub status: CatStatus,
}

struct OpenCatPort {
    path: String,
    port: Box<dyn SerialPort>,
}

/// Thread-safe, hot-pluggable handle to the rig's CAT serial port.
pub struct RigCat {
    inner: Mutex<Option<OpenCatPort>>,
}

impl RigCat {
    pub fn new(port: Option<(String, Box<dyn SerialPort>)>) -> Self {
        Self {
            inner: Mutex::new(port.map(|(path, port)| OpenCatPort { path, port })),
        }
    }

    pub fn attach(&self, path: String, port: Box<dyn SerialPort>) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = Some(OpenCatPort { path, port });
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn current_path(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.path.clone()))
    }

    /// Check if the currently open CAT port is still alive; if unplugged, drops it and
    /// returns the lost path so the caller can log & trigger reconnect.
    pub fn check_health(&self) -> Option<String> {
        let mut guard = self.inner.lock().ok()?;
        let alive = match guard.as_mut() {
            Some(open) => serial_port_alive(&open.path, open.port.as_mut()),
            None => return None,
        };
        if !alive {
            guard.take().map(|open| open.path)
        } else {
            None
        }
    }

    /// Query VFO-A frequency (`FA;`) in Hz, or empty string on error / disconnected.
    pub fn query_freq(&self) -> String {
        self.query_freq_traced().parsed
    }

    /// Query main-band operating mode (`MD0;`), or empty string on error / disconnected.
    pub fn query_mode(&self) -> String {
        self.query_mode_traced().parsed
    }

    /// Query VFO-A frequency (`FA;`) and return full CAT exchange trace.
    pub fn query_freq_traced(&self) -> CatExchange {
        self.query_traced("FA;", parse_freq)
    }

    /// Query main-band operating mode (`MD0;`) and return full CAT exchange trace.
    pub fn query_mode_traced(&self) -> CatExchange {
        self.query_traced("MD0;", parse_mode)
    }

    fn query_traced(&self, cmd: &'static str, parse: fn(&str) -> String) -> CatExchange {
        let start = Instant::now();
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => {
                return CatExchange {
                    cmd,
                    raw: String::new(),
                    parsed: String::new(),
                    elapsed: start.elapsed(),
                    status: CatStatus::Error(format!("mutex poisoned: {e}")),
                };
            }
        };
        let Some(open) = guard.as_mut() else {
            return CatExchange {
                cmd,
                raw: String::new(),
                parsed: String::new(),
                elapsed: start.elapsed(),
                status: CatStatus::Disabled,
            };
        };

        let _ = open.port.clear(serialport::ClearBuffer::Input);
        if let Err(e) = open.port.write_all(cmd.as_bytes()) {
            let err_str = format!("write failed: {e}");
            if e.kind() != ErrorKind::TimedOut {
                // Fatal I/O error (e.g. USB unplugged): drop stale handle for auto-reconnect.
                *guard = None;
            }
            return CatExchange {
                cmd,
                raw: String::new(),
                parsed: String::new(),
                elapsed: start.elapsed(),
                status: CatStatus::Error(err_str),
            };
        }

        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        let mut status = CatStatus::Ok;
        let mut drop_port = false;
        loop {
            match open.port.read(&mut byte) {
                Ok(0) => {
                    status = CatStatus::Error("EOF before ';' (device disconnected)".to_string());
                    drop_port = true;
                    break;
                }
                Ok(_) => {
                    out.push(byte[0]);
                    if byte[0] == b';' {
                        break;
                    }
                }
                Err(e) => {
                    if e.kind() != ErrorKind::TimedOut {
                        drop_port = true;
                    }
                    status = CatStatus::Error(e.to_string());
                    break;
                }
            }
        }
        if drop_port {
            *guard = None;
        }

        let raw = String::from_utf8_lossy(&out).into_owned();
        let parsed = parse(&raw);
        CatExchange {
            cmd,
            raw,
            parsed,
            elapsed: start.elapsed(),
            status,
        }
    }
}

/// Parse `FA020999060;` -> `"20999060"`.
pub fn parse_freq(resp: &str) -> String {
    let digits: String = resp.chars().filter(|c| c.is_ascii_digit()).collect();
    match digits.parse::<u64>() {
        Ok(f) => f.to_string(),
        Err(_) => String::new(),
    }
}

/// Parse `MD03;` -> `"CW-U"`.
pub fn parse_mode(resp: &str) -> String {
    match resp.chars().nth(3) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ft710_freq_and_mode() {
        assert_eq!(parse_freq("FA020999060;"), "20999060");
        assert_eq!(parse_freq("FA007020380;"), "7020380");
        assert_eq!(parse_freq(""), "");

        assert_eq!(parse_mode("MD03;"), "CW-U");
        assert_eq!(parse_mode("MD07;"), "CW-L");
        assert_eq!(parse_mode("MD0C;"), "DATA-U");
        assert_eq!(parse_mode(""), "");
    }
}
