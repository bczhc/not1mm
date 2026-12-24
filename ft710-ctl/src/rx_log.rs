//! Non-blocking NDJSON (`.jsonl`) event logger for instantaneous CW RX threshold crossings.
//!
//! Records every sample-accurate rising (`on`) and falling (`off`) threshold transition
//! (ignoring squelch hang time) along with audio-clock sample indices, wall-clock timestamps,
//! spectral purity, strongest frequency bin, level, squelch parameter changes, rig frequency/mode,
//! and local TX intervals.
//!
//! See `ft710-ctl/RX_LOG_FORMAT.md` for the full schema specification and offline decoding guide.

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::squelch::{SquelchMode, SquelchParams, ThresholdEdge};

pub const LOG_SCHEMA_VERSION: u32 = 1;

enum LogMsg {
    Edge {
        ts_ms: u64,
        edge: ThresholdEdge,
    },
    Param {
        ts_ms: u64,
        sample: u64,
        params: SquelchParams,
    },
    Rig {
        ts_ms: u64,
        freq_hz: Option<u64>,
        rig_mode: String,
    },
    Tx {
        ts_ms: u64,
        tx_on: bool,
    },
    Shutdown {
        ts_ms: u64,
    },
}

/// Cloneable, lock-free-send handle for appending CW RX threshold events to a `.jsonl` log file.
///
/// Sending events is a single non-blocking channel push; all disk I/O runs on a dedicated
/// background writer thread so PipeWire audio callbacks are never stalled.
#[derive(Clone)]
pub struct RxEventLogger {
    tx: Sender<LogMsg>,
    path: Arc<PathBuf>,
    join: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl RxEventLogger {
    /// Open (or create/append) a JSONL event log file and emit the initial `session` header record.
    pub fn open(
        path: PathBuf,
        sample_rate: u32,
        initial_params: SquelchParams,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("failed to create log dir {}: {e}", parent.display())
                })?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open rx log {}: {e}", path.display()))?;

        let (tx, rx) = mpsc::channel::<LogMsg>();
        let path_arc = Arc::new(path);

        let handle = thread::Builder::new()
            .name("cw-tui-rx-log".into())
            .spawn(move || {
                writer_loop(file, sample_rate, initial_params, rx);
            })
            .map_err(|e| format!("failed to spawn rx log thread: {e}"))?;

        Ok(Self {
            tx,
            path: path_arc,
            join: Arc::new(Mutex::new(Some(handle))),
        })
    }

    /// Default per-day XDG log path:
    /// `$XDG_DATA_HOME/ft710-ctl/logs/rx-YYYY-MM-DD.jsonl`
    /// (falling back to `$HOME/.local/share/ft710-ctl/logs/rx-YYYY-MM-DD.jsonl`).
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));

        let (y, m, d) = utc_ymd(now_epoch_ms());
        base.join("ft710-ctl")
            .join("logs")
            .join(format!("rx-{y:04}-{m:02}-{d:02}.jsonl"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Record a sample-accurate instantaneous threshold edge (safe from real-time audio callbacks).
    #[inline]
    pub fn log_edge(&self, edge: ThresholdEdge) {
        let _ = self.tx.send(LogMsg::Edge {
            ts_ms: now_epoch_ms(),
            edge,
        });
    }

    /// Record a squelch parameter change (`mode`, `pitch_hz`, `threshold`, `bypass`).
    pub fn log_params(&self, sample: u64, params: SquelchParams) {
        let _ = self.tx.send(LogMsg::Param {
            ts_ms: now_epoch_ms(),
            sample,
            params,
        });
    }

    /// Record a rig frequency / mode change from `server`.
    pub fn log_rig(&self, freq_hz: Option<u64>, rig_mode: &str) {
        let _ = self.tx.send(LogMsg::Rig {
            ts_ms: now_epoch_ms(),
            freq_hz,
            rig_mode: rig_mode.to_string(),
        });
    }

    /// Record local radio TX start / stop (`!tx 1` / `!tx 0`).
    pub fn log_tx(&self, tx_on: bool) {
        let _ = self.tx.send(LogMsg::Tx {
            ts_ms: now_epoch_ms(),
            tx_on,
        });
    }

    /// Emit `session_end`, flush buffered records to disk, and wait for the writer thread to finish.
    pub fn close(&self) {
        let _ = self.tx.send(LogMsg::Shutdown {
            ts_ms: now_epoch_ms(),
        });
        if let Ok(mut guard) = self.join.lock() {
            if let Some(h) = guard.take() {
                let _ = h.join();
            }
        }
    }
}

fn mode_slug(mode: SquelchMode) -> &'static str {
    match mode {
        SquelchMode::Purity => "purity",
        SquelchMode::Narrow => "narrow",
        SquelchMode::Level => "level",
    }
}

fn active_threshold(params: &SquelchParams) -> f32 {
    match params.mode {
        SquelchMode::Purity | SquelchMode::Narrow => params.purity_threshold_pct,
        SquelchMode::Level => params.level_threshold_db,
    }
}

fn writer_loop(
    file: fs::File,
    sample_rate: u32,
    initial_params: SquelchParams,
    rx: mpsc::Receiver<LogMsg>,
) {
    let mut w = BufWriter::new(file);
    let sr = sample_rate.max(1) as f64;
    let start_ts = now_epoch_ms();
    let iso = format_iso_utc(start_ts);

    let _ = writeln!(
        w,
        "{{\"v\":{LOG_SCHEMA_VERSION},\"ev\":\"session\",\"ts_ms\":{start_ts},\"iso\":\"{iso}\",\"sample_rate\":{sample_rate},\"mode\":\"{}\",\"pitch_hz\":{:.0},\"threshold\":{:.1},\"bypass\":{}}}",
        mode_slug(initial_params.mode),
        initial_params.pitch_hz,
        active_threshold(&initial_params),
        initial_params.bypass,
    );
    let _ = w.flush();

    let mut last_off_sample: Option<u64> = None;
    let mut last_flush = Instant::now();
    let mut dirty = false;

    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(LogMsg::Edge { ts_ms, edge }) => match edge {
                ThresholdEdge::On {
                    sample,
                    purity_pct,
                    peak_freq_hz,
                    level_db,
                } => {
                    let gap_field = match last_off_sample {
                        Some(prev_off) => {
                            let gap_ms = sample.saturating_sub(prev_off) as f64 * 1000.0 / sr;
                            format!(",\"gap_ms\":{gap_ms:.2}")
                        }
                        None => String::new(),
                    };
                    let _ = writeln!(
                        w,
                        "{{\"ev\":\"on\",\"ts_ms\":{ts_ms},\"sample\":{sample}{gap_field},\"purity\":{purity_pct:.1},\"peak_hz\":{peak_freq_hz:.0},\"level_db\":{level_db:.1}}}"
                    );
                    dirty = true;
                }
                ThresholdEdge::Off {
                    sample,
                    on_sample,
                    peak_purity_pct,
                    avg_purity_pct,
                    peak_freq_hz,
                    peak_level_db,
                } => {
                    last_off_sample = Some(sample);
                    let dur_ms = sample.saturating_sub(on_sample) as f64 * 1000.0 / sr;
                    let _ = writeln!(
                        w,
                        "{{\"ev\":\"off\",\"ts_ms\":{ts_ms},\"sample\":{sample},\"dur_ms\":{dur_ms:.2},\"peak_purity\":{peak_purity_pct:.1},\"avg_purity\":{avg_purity_pct:.1},\"peak_hz\":{peak_freq_hz:.0},\"level_db\":{peak_level_db:.1}}}"
                    );
                    let _ = w.flush();
                    dirty = false;
                    last_flush = Instant::now();
                }
            },
            Ok(LogMsg::Param {
                ts_ms,
                sample,
                params,
            }) => {
                let _ = writeln!(
                    w,
                    "{{\"ev\":\"param\",\"ts_ms\":{ts_ms},\"sample\":{sample},\"mode\":\"{}\",\"pitch_hz\":{:.0},\"threshold\":{:.1},\"bypass\":{}}}",
                    mode_slug(params.mode),
                    params.pitch_hz,
                    active_threshold(&params),
                    params.bypass,
                );
                let _ = w.flush();
                dirty = false;
                last_flush = Instant::now();
            }
            Ok(LogMsg::Rig {
                ts_ms,
                freq_hz,
                rig_mode,
            }) => {
                let freq_val = match freq_hz {
                    Some(hz) => hz.to_string(),
                    None => "null".to_string(),
                };
                let escaped_mode = escape_json_str(&rig_mode);
                let _ = writeln!(
                    w,
                    "{{\"ev\":\"rig\",\"ts_ms\":{ts_ms},\"freq_hz\":{freq_val},\"rig_mode\":\"{escaped_mode}\"}}"
                );
                let _ = w.flush();
                dirty = false;
                last_flush = Instant::now();
            }
            Ok(LogMsg::Tx { ts_ms, tx_on }) => {
                let _ = writeln!(w, "{{\"ev\":\"tx\",\"ts_ms\":{ts_ms},\"active\":{tx_on}}}");
                let _ = w.flush();
                dirty = false;
                last_flush = Instant::now();
            }
            Ok(LogMsg::Shutdown { ts_ms }) => {
                let iso_end = format_iso_utc(ts_ms);
                let _ = writeln!(
                    w,
                    "{{\"ev\":\"session_end\",\"ts_ms\":{ts_ms},\"iso\":\"{iso_end}\"}}"
                );
                let _ = w.flush();
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if dirty && last_flush.elapsed() >= Duration::from_secs(1) {
                    let _ = w.flush();
                    dirty = false;
                    last_flush = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = w.flush();
                break;
            }
        }
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Convert Unix epoch milliseconds to UTC `(year, month, day)` using Howard Hinnant's civil algorithm.
fn utc_ymd(epoch_ms: u64) -> (i64, u32, u32) {
    let days = (epoch_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
}

fn format_iso_utc(epoch_ms: u64) -> String {
    let (y, mo, d) = utc_ymd(epoch_ms);
    let day_ms = epoch_ms % 86_400_000;
    let h = day_ms / 3_600_000;
    let mi = (day_ms % 3_600_000) / 60_000;
    let s = (day_ms % 60_000) / 1_000;
    let ms = day_ms % 1_000;
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_iso_formatting_matches_known_epochs() {
        assert_eq!(format_iso_utc(0), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z (leap day)
        let ms = (19_782u64 * 86_400 + 12 * 3600 + 34 * 60 + 56) * 1000 + 789;
        assert_eq!(format_iso_utc(ms), "2024-02-29T12:34:56.789Z");
    }

    #[test]
    fn logger_writes_valid_jsonl_with_exact_sample_durations_and_gaps() {
        let tmp = std::env::temp_dir().join(format!(
            "ft710_rx_log_test_{}.jsonl",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let logger = RxEventLogger::open(tmp.clone(), 48_000, SquelchParams::default()).unwrap();
        logger.log_rig(Some(7_023_000), "CW-U");
        // Dit: 60 ms (2880 samples), gap: 60 ms (2880 samples), Dah: 180 ms (8640 samples)
        logger.log_edge(ThresholdEdge::On {
            sample: 48_000,
            purity_pct: 52.3,
            peak_freq_hz: 700.0,
            level_db: -11.2,
        });
        logger.log_edge(ThresholdEdge::Off {
            sample: 50_880,
            on_sample: 48_000,
            peak_purity_pct: 91.5,
            avg_purity_pct: 78.4,
            peak_freq_hz: 700.0,
            peak_level_db: -9.8,
        });
        logger.log_edge(ThresholdEdge::On {
            sample: 53_760,
            purity_pct: 49.0,
            peak_freq_hz: 730.0,
            level_db: -10.5,
        });
        logger.log_edge(ThresholdEdge::Off {
            sample: 62_400,
            on_sample: 53_760,
            peak_purity_pct: 95.0,
            avg_purity_pct: 85.0,
            peak_freq_hz: 730.0,
            peak_level_db: -9.5,
        });
        logger.log_tx(true);
        logger.log_tx(false);
        logger.close();

        let text = fs::read_to_string(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 9, "unexpected lines:\n{text}");
        assert!(lines[0].contains("\"v\":1") && lines[0].contains("\"ev\":\"session\""));
        assert!(lines[1].contains("\"ev\":\"rig\"") && lines[1].contains("\"freq_hz\":7023000"));
        assert!(lines[2].contains("\"ev\":\"on\"") && !lines[2].contains("\"gap_ms\""));
        assert!(lines[3].contains("\"ev\":\"off\"") && lines[3].contains("\"dur_ms\":60.00"));
        assert!(lines[4].contains("\"ev\":\"on\"") && lines[4].contains("\"gap_ms\":60.00"));
        assert!(lines[5].contains("\"ev\":\"off\"") && lines[5].contains("\"dur_ms\":180.00"));
        assert!(lines[6].contains("\"ev\":\"tx\"") && lines[6].contains("\"active\":true"));
        assert!(lines[7].contains("\"ev\":\"tx\"") && lines[7].contains("\"active\":false"));
        assert!(lines[8].contains("\"ev\":\"session_end\""));
    }
}
