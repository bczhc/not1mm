//! Yaesu FT-710 CAT serial queries (frequency & mode).

use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serialport::SerialPort;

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

/// Thread-safe handle to the rig's CAT serial port.
pub struct RigCat {
    port: Mutex<Option<Box<dyn SerialPort>>>,
}

impl RigCat {
    pub fn new(port: Option<Box<dyn SerialPort>>) -> Self {
        Self {
            port: Mutex::new(port),
        }
    }

    /// Query VFO-A frequency (`FA;`) in Hz, or empty string on error / disabled.
    pub fn query_freq(&self) -> String {
        self.query_freq_traced().parsed
    }

    /// Query main-band operating mode (`MD0;`), or empty string on error / disabled.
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
        let mut guard = match self.port.lock() {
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
        let Some(port) = guard.as_mut() else {
            return CatExchange {
                cmd,
                raw: String::new(),
                parsed: String::new(),
                elapsed: start.elapsed(),
                status: CatStatus::Disabled,
            };
        };

        let _ = port.clear(serialport::ClearBuffer::Input);
        if let Err(e) = port.write_all(cmd.as_bytes()) {
            return CatExchange {
                cmd,
                raw: String::new(),
                parsed: String::new(),
                elapsed: start.elapsed(),
                status: CatStatus::Error(format!("write failed: {e}")),
            };
        }

        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        let mut status = CatStatus::Ok;
        loop {
            match port.read(&mut byte) {
                Ok(0) => {
                    status = CatStatus::Error("EOF before ';'".to_string());
                    break;
                }
                Ok(_) => {
                    out.push(byte[0]);
                    if byte[0] == b';' {
                        break;
                    }
                }
                Err(e) => {
                    status = CatStatus::Error(e.to_string());
                    break;
                }
            }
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
