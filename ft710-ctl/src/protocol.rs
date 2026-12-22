//! Shared line-based TCP protocol definitions for `ft710-ctl`.

pub const DEFAULT_ADDR: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 6789;
pub const MIN_WPM: f64 = 5.0;
pub const MAX_WPM: f64 = 60.0;
pub const DEFAULT_BK_DELAY_MS: u64 = 500;
pub const MIN_BK_DELAY_MS: u64 = 0;
pub const MAX_BK_DELAY_MS: u64 = 5000;
pub const BK_DELAY_STEP_MS: u64 = 100;

/// Parsed client-to-server command.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `\status` -> `IDLE` | `BUSY`
    Status,
    /// `\abort` -> `OK`
    Abort,
    /// `\freq` -> `<hz>` | ``
    Freq,
    /// `\mode` -> `<mode>` | ``
    Mode,
    /// `\wpm` -> `<wpm>`
    GetWpm,
    /// `\wpm <n>` -> `OK` | `ERR`
    SetWpm(f64),
    /// `<text>` or `\send <text>` -> `OK` | `BUSY` (one-shot batch send)
    SendBatch(String),
    /// `\push <text>` -> `OK` (append to live stream queue; preserves spaces)
    Push(String),
    /// `\pop` -> `OK` | `EMPTY` (remove last unsent queued character)
    Pop,
    /// `\buf` -> `BUF <text>` (current transmit buffer: active + queued)
    GetBuf,
    /// `\key <0|1>` -> `OK` | `ERR` (direct real-time CW key down/up for paddle/external keyer)
    ManualKey(bool),
    /// `\bkdelay` -> `<ms>` (query manual keying PTT break-in delay in ms)
    GetBkDelay,
    /// `\bkdelay <ms>` -> `OK` | `ERR` (set manual keying PTT break-in delay in ms, 0..=5000)
    SetBkDelay(u64),
    /// `\subscribe` -> `OK` followed by async `!` events
    Subscribe,
    /// `\unsubscribe` -> `OK`
    Unsubscribe,
    /// Unknown `\` command or invalid arguments -> `ERR`
    Invalid,
}

impl Command {
    /// Parse a raw line received from a TCP client.
    pub fn parse(raw_line: &str) -> Self {
        let raw = raw_line.trim_end_matches(['\r', '\n']);

        if let Some(rest) = strip_ascii_prefix(raw, "\\push") {
            return if rest.is_empty() {
                Self::Push(String::new())
            } else if let Some(payload) = rest.strip_prefix(' ') {
                Self::Push(payload.to_string())
            } else {
                Self::Invalid
            };
        }

        if let Some(rest) = strip_ascii_prefix(raw, "\\send") {
            return if rest.is_empty() {
                Self::SendBatch(String::new())
            } else if let Some(payload) = rest.strip_prefix(' ') {
                Self::SendBatch(payload.to_string())
            } else {
                Self::Invalid
            };
        }

        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();

        if lower == "\\status" {
            return Self::Status;
        }
        if lower == "\\abort" {
            return Self::Abort;
        }
        if lower == "\\freq" {
            return Self::Freq;
        }
        if lower == "\\mode" {
            return Self::Mode;
        }
        if lower == "\\pop" {
            return Self::Pop;
        }
        if lower == "\\buf" {
            return Self::GetBuf;
        }
        if lower == "\\subscribe" {
            return Self::Subscribe;
        }
        if lower == "\\unsubscribe" {
            return Self::Unsubscribe;
        }
        if let Some(rest) = lower.strip_prefix("\\key") {
            if !rest.starts_with(char::is_whitespace) {
                return Self::Invalid;
            }
            return match rest.trim() {
                "1" | "on" | "down" => Self::ManualKey(true),
                "0" | "off" | "up" => Self::ManualKey(false),
                _ => Self::Invalid,
            };
        }
        if let Some(rest) = lower.strip_prefix("\\bkdelay") {
            if rest.is_empty() {
                return Self::GetBkDelay;
            }
            if !rest.starts_with(char::is_whitespace) {
                return Self::Invalid;
            }
            let arg = rest.trim();
            if let Ok(ms) = arg.parse::<u64>() {
                if (MIN_BK_DELAY_MS..=MAX_BK_DELAY_MS).contains(&ms) {
                    return Self::SetBkDelay(ms);
                }
            }
            return Self::Invalid;
        }
        if let Some(rest) = lower.strip_prefix("\\wpm") {
            if rest.is_empty() {
                return Self::GetWpm;
            }
            if !rest.starts_with(char::is_whitespace) {
                return Self::Invalid;
            }
            let arg = rest.trim();
            if let Ok(wpm) = arg.parse::<f64>() {
                if wpm.is_finite() && wpm > 0.0 {
                    return Self::SetWpm(wpm);
                }
            }
            return Self::Invalid;
        }

        if trimmed.starts_with('\\') {
            return Self::Invalid;
        }

        Self::SendBatch(trimmed.to_string())
    }
}

fn strip_ascii_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    if input[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

/// Asynchronous server-to-client push event (only sent to `\subscribe`d connections).
/// Every event line begins with `!` so it is unambiguously distinct from command replies.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    /// `!buf <text>` — full current TX buffer (active char + queued chars).
    Buf(String),
    /// `!done <ch>` — a single character finished transmitting.
    Done(char),
    /// `!tx <0|1>` — PTT / TX active state.
    Tx(bool),
    /// `!key <0|1>` — CW carrier key-down state.
    Key(bool),
    /// `!wpm <n>` — keying speed in WPM.
    Wpm(f64),
    /// `!bkdelay <ms>` — manual keying PTT break-in delay in milliseconds.
    BkDelay(u64),
}

impl ServerEvent {
    /// Format as a wire line without trailing newline.
    pub fn to_line(&self) -> String {
        match self {
            Self::Buf(text) => format!("!buf {text}"),
            Self::Done(ch) => format!("!done {ch}"),
            Self::Tx(on) => format!("!tx {}", if *on { 1 } else { 0 }),
            Self::Key(on) => format!("!key {}", if *on { 1 } else { 0 }),
            Self::Wpm(wpm) => format!("!wpm {}", format_wpm(*wpm)),
            Self::BkDelay(ms) => format!("!bkdelay {ms}"),
        }
    }

    /// Parse a wire line (with or without trailing newline).
    pub fn parse(raw_line: &str) -> Option<Self> {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = line.strip_prefix("!buf ") {
            return Some(Self::Buf(rest.to_string()));
        }
        if let Some(rest) = line.strip_prefix("!done ") {
            let mut chars = rest.chars();
            let ch = chars.next()?;
            if chars.next().is_none() {
                return Some(Self::Done(ch));
            }
            return None;
        }
        if let Some(rest) = line.strip_prefix("!tx ") {
            return match rest {
                "1" => Some(Self::Tx(true)),
                "0" => Some(Self::Tx(false)),
                _ => None,
            };
        }
        if let Some(rest) = line.strip_prefix("!key ") {
            return match rest {
                "1" => Some(Self::Key(true)),
                "0" => Some(Self::Key(false)),
                _ => None,
            };
        }
        if let Some(rest) = line.strip_prefix("!wpm ") {
            let wpm = rest.parse::<f64>().ok()?;
            if wpm.is_finite() && wpm > 0.0 {
                return Some(Self::Wpm(wpm));
            }
        }
        if let Some(rest) = line.strip_prefix("!bkdelay ") {
            let ms = rest.parse::<u64>().ok()?;
            return Some(Self::BkDelay(ms));
        }
        None
    }
}

/// Format WPM cleanly (e.g. `20` for 20.0, `20.5` for 20.5).
pub fn format_wpm(wpm: f64) -> String {
    if (wpm - wpm.round()).abs() < 1e-6 {
        format!("{}", wpm.round() as i64)
    } else {
        let s = format!("{wpm:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Format reply for `\buf`: always prefixed with `BUF ` so even a buffer starting with `!`
/// can never collide with async `!` event lines.
pub fn format_buf_reply(buf: &str) -> String {
    format!("BUF {buf}")
}

/// Parse reply from `\buf`.
pub fn parse_buf_reply(line: &str) -> Option<&str> {
    line.trim_end_matches(['\r', '\n']).strip_prefix("BUF ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_commands() {
        assert_eq!(Command::parse("\\status\n"), Command::Status);
        assert_eq!(Command::parse("\\ABORT\r\n"), Command::Abort);
        assert_eq!(Command::parse("\\freq\n"), Command::Freq);
        assert_eq!(Command::parse("\\mode\n"), Command::Mode);
        assert_eq!(Command::parse("\\wpm\n"), Command::GetWpm);
        assert_eq!(Command::parse("\\wpm 24\n"), Command::SetWpm(24.0));
        assert_eq!(Command::parse("\\wpm 0\n"), Command::Invalid);
        assert_eq!(Command::parse("\\wpm -5\n"), Command::Invalid);
        assert_eq!(Command::parse("\\wpmx\n"), Command::Invalid);
        assert_eq!(Command::parse("\\pop\n"), Command::Pop);
        assert_eq!(Command::parse("\\buf\n"), Command::GetBuf);
        assert_eq!(Command::parse("\\subscribe\n"), Command::Subscribe);
        assert_eq!(Command::parse("\\unsubscribe\n"), Command::Unsubscribe);
        assert_eq!(Command::parse("\\key 1\n"), Command::ManualKey(true));
        assert_eq!(Command::parse("\\key 0\n"), Command::ManualKey(false));
        assert_eq!(Command::parse("\\key 2\n"), Command::Invalid);
        assert_eq!(Command::parse("\\key\n"), Command::Invalid);
        assert_eq!(Command::parse("\\bkdelay\n"), Command::GetBkDelay);
        assert_eq!(Command::parse("\\bkdelay 0\n"), Command::SetBkDelay(0));
        assert_eq!(Command::parse("\\bkdelay 600\n"), Command::SetBkDelay(600));
        assert_eq!(Command::parse("\\bkdelay 9999\n"), Command::Invalid);
        assert_eq!(Command::parse("\\bkdelay -1\n"), Command::Invalid);
        assert_eq!(Command::parse("\\unknown\n"), Command::Invalid);

        // \push must preserve spaces!
        assert_eq!(Command::parse("\\push  \n"), Command::Push(" ".into()));
        assert_eq!(
            Command::parse("\\push CQ DE \r\n"),
            Command::Push("CQ DE ".into())
        );
        assert_eq!(Command::parse("\\push\n"), Command::Push(String::new()));
        assert_eq!(Command::parse("\\pushx a\n"), Command::Invalid);

        // Batch send
        assert_eq!(
            Command::parse("CQ DE BG1XXX \n"),
            Command::SendBatch("CQ DE BG1XXX".into())
        );
        assert_eq!(
            Command::parse("\\send CQ DE\n"),
            Command::SendBatch("CQ DE".into())
        );
    }

    #[test]
    fn roundtrip_events() {
        let events = [
            ServerEvent::Buf(String::new()),
            ServerEvent::Buf("CQ DE ".into()),
            ServerEvent::Buf("!TEST".into()),
            ServerEvent::Done('C'),
            ServerEvent::Done(' '),
            ServerEvent::Tx(true),
            ServerEvent::Tx(false),
            ServerEvent::Key(true),
            ServerEvent::Key(false),
            ServerEvent::Wpm(20.0),
            ServerEvent::Wpm(22.5),
            ServerEvent::BkDelay(500),
            ServerEvent::BkDelay(0),
        ];
        for ev in events {
            let line = ev.to_line();
            assert!(line.starts_with('!'));
            assert_eq!(ServerEvent::parse(&line), Some(ev));
        }
    }

    #[test]
    fn buf_reply_never_collides_with_events() {
        let reply = format_buf_reply("!CQ");
        assert!(!reply.starts_with('!'));
        assert_eq!(parse_buf_reply(&reply), Some("!CQ"));
    }
}
