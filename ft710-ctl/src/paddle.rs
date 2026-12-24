//! Pico CW paddle interface reader + `keyer-lib` debouncer & iambic/ultimatic keyer.
//!
//! Reads raw single-byte paddle edge codes from `cw-keyer/interface/pico`:
//! - `0x01`: dit down
//! - `0x02`: dit up
//! - `0x03`: dah down
//! - `0x04`: dah up
//!
//! Passes raw pin state through the two-stage debouncer (`CancellationDebouncer` -> `Debouncer`)
//! and into `keyer_lib::keyer::Keyer`, driving the PC sidetone and `server` `\key 1/0` in real time.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use keyer_lib::debouncer::{Action, CancellationDebouncer, Debouncer};
use keyer_lib::keyer::{KeyEvent, Keyer, KeyerMode};
use serialport::{SerialPort, SerialPortType};

use crate::audio::SidetoneControl;
use crate::client::ClientSender;
use crate::morse::decode_morse;

pub const PICO_USB_VID: u16 = 0xc0de;
pub const PICO_USB_PID: u16 = 0xcafe;

// Upstream: Pico -> PC (raw paddle edges)
const CODE_DIT_ON: u8 = 0x01;
const CODE_DIT_OFF: u8 = 0x02;
const CODE_DAH_ON: u8 = 0x03;
const CODE_DAH_OFF: u8 = 0x04;

// Downstream: PC -> Pico (hardware outputs; see interface/pico/PROTOCOL.md)
pub const CMD_LED_OFF: u8 = 0x10;
pub const CMD_LED_ON: u8 = 0x11;
pub const CMD_CHARGER_OFF: u8 = 0x20;
pub const CMD_CHARGER_ON: u8 = 0x21;

/// Receiver half paired with [`PicoOutputControl`], consumed by [`PaddleWorker::spawn`].
pub struct PicoOutputReceiver {
    led_on: Arc<AtomicBool>,
    charger_on: Arc<AtomicBool>,
    out_rx: Receiver<Option<u8>>,
}

impl PicoOutputReceiver {
    fn snapshot_bytes(&self) -> [u8; 2] {
        [
            if self.led_on.load(Ordering::Acquire) {
                CMD_LED_ON
            } else {
                CMD_LED_OFF
            },
            if self.charger_on.load(Ordering::Acquire) {
                CMD_CHARGER_ON
            } else {
                CMD_CHARGER_OFF
            },
        ]
    }
}

struct ChargerState {
    tx_on: bool,
    force_on: bool,
    effective: bool,
}

/// Lock-free (for reads & LED), cloneable handle for driving downstream Pico outputs:
/// - `GP14` (`PWM_SLICE7` Ch A, active-LOW): CW signal LED (`0x10` off/HIGH / `0x11` on/LOW)
/// - `GP4` (output + pull-up, active-LOW): TX / charger control (`0x20` off/HIGH / `0x21` on/LOW)
///
/// Charger output supports two modes:
/// - **AUTO** (`force_on = false`, default): follows radio TX state (`!tx`).
/// - **ON** (`force_on = true`): forced continuously ON regardless of TX/RX or server disconnect.
///
/// Safe to call directly from real-time audio callbacks and TCP reader threads.
#[derive(Clone)]
pub struct PicoOutputControl {
    led_on: Arc<AtomicBool>,
    charger_on: Arc<AtomicBool>,
    charger_force_on: Arc<AtomicBool>,
    charger_state: Arc<Mutex<ChargerState>>,
    out_tx: Sender<Option<u8>>,
}

impl PicoOutputControl {
    /// Create a paired control handle and serial-writer receiver.
    pub fn channel() -> (Self, PicoOutputReceiver) {
        let (out_tx, out_rx) = mpsc::channel();
        let led_on = Arc::new(AtomicBool::new(false));
        let charger_on = Arc::new(AtomicBool::new(false));
        let charger_force_on = Arc::new(AtomicBool::new(false));
        let charger_state = Arc::new(Mutex::new(ChargerState {
            tx_on: false,
            force_on: false,
            effective: false,
        }));
        let ctrl = Self {
            led_on: Arc::clone(&led_on),
            charger_on: Arc::clone(&charger_on),
            charger_force_on,
            charger_state,
            out_tx,
        };
        let rx = PicoOutputReceiver {
            led_on,
            charger_on,
            out_rx,
        };
        (ctrl, rx)
    }

    fn sync_charger_locked(&self, st: &mut ChargerState) {
        let effective = st.tx_on || st.force_on;
        if st.effective != effective {
            st.effective = effective;
            self.charger_on.store(effective, Ordering::Release);
            let _ = self.out_tx.send(Some(if effective {
                CMD_CHARGER_ON
            } else {
                CMD_CHARGER_OFF
            }));
        }
    }

    /// Update the Pico CW signal LED target (`GP14` active-LOW PWM).
    #[inline]
    pub fn set_signal_led(&self, on: bool) {
        if self.led_on.swap(on, Ordering::AcqRel) != on {
            let _ = self
                .out_tx
                .send(Some(if on { CMD_LED_ON } else { CMD_LED_OFF }));
        }
    }

    /// Update the radio TX state for AUTO charger control (`GP4`: LOW on TX, HIGH on RX).
    /// When forced ON mode is active, `GP4` remains ON regardless of `tx_on`.
    #[inline]
    pub fn set_charger(&self, tx_on: bool) {
        let mut st = self.charger_state.lock().unwrap();
        st.tx_on = tx_on;
        self.sync_charger_locked(&mut st);
    }

    /// Toggle charger mode between AUTO (follow TX) and forced ON (always charging).
    /// Returns `true` if forced ON mode is now active.
    pub fn toggle_charger_force_on(&self) -> bool {
        let mut st = self.charger_state.lock().unwrap();
        st.force_on = !st.force_on;
        let next = st.force_on;
        self.charger_force_on.store(next, Ordering::Release);
        self.sync_charger_locked(&mut st);
        next
    }

    /// Explicitly enable or disable forced ON charger mode.
    pub fn set_charger_force_on(&self, force_on: bool) {
        let mut st = self.charger_state.lock().unwrap();
        st.force_on = force_on;
        self.charger_force_on.store(force_on, Ordering::Release);
        self.sync_charger_locked(&mut st);
    }

    /// Current cached LED state.
    pub fn is_signal_led_on(&self) -> bool {
        self.led_on.load(Ordering::Relaxed)
    }

    /// Current effective charger output state (ON either due to TX or forced ON).
    pub fn is_charger_on(&self) -> bool {
        self.charger_on.load(Ordering::Relaxed)
    }

    /// Whether manual forced ON charger mode is active (vs AUTO follow-TX).
    pub fn is_charger_force_on(&self) -> bool {
        self.charger_force_on.load(Ordering::Relaxed)
    }

    /// Force both outputs OFF and ask the writer thread to flush and exit.
    pub fn shutdown(&self) {
        self.led_on.store(false, Ordering::Release);
        let _ = self.out_tx.send(Some(CMD_LED_OFF));
        {
            let mut st = self.charger_state.lock().unwrap();
            st.tx_on = false;
            st.force_on = false;
            st.effective = false;
            self.charger_force_on.store(false, Ordering::Release);
            self.charger_on.store(false, Ordering::Release);
            let _ = self.out_tx.send(Some(CMD_CHARGER_OFF));
        }
        let _ = self.out_tx.send(None);
    }
}

const KEYER_TICK: Duration = Duration::from_micros(100);

/// Keyer mode wrapper with CLI parsing, display labels, and cycling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaddleMode {
    Ultimatic,
    IambicB,
    IambicA,
    Straight,
}

impl PaddleMode {
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ultimatic" => Some(Self::Ultimatic),
            "iambic-b" | "iambicb" => Some(Self::IambicB),
            "iambic-a" | "iambica" => Some(Self::IambicA),
            "straight" => Some(Self::Straight),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ultimatic => "Ultimatic",
            Self::IambicB => "Iambic-B",
            Self::IambicA => "Iambic-A",
            Self::Straight => "Straight",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Ultimatic => Self::IambicB,
            Self::IambicB => Self::IambicA,
            Self::IambicA => Self::Straight,
            Self::Straight => Self::Ultimatic,
        }
    }

    pub fn to_keyer_mode(self) -> KeyerMode {
        match self {
            Self::Ultimatic => KeyerMode::Ultimatic,
            Self::IambicB => KeyerMode::IambicB,
            Self::IambicA => KeyerMode::IambicA,
            Self::Straight => KeyerMode::Straight,
        }
    }
}

/// Two-stage paddle debouncer matching `cw-keyer/pico`:
/// `raw -> CancellationDebouncer (1 ms) -> Debouncer (6 ms post-up + 20 ms min hold)`.
pub struct PaddleDebouncer {
    cancellation: CancellationDebouncer,
    cancellation_state: bool,
    quirk: Debouncer,
}

impl Default for PaddleDebouncer {
    fn default() -> Self {
        Self::new()
    }
}

impl PaddleDebouncer {
    pub fn new() -> Self {
        Self {
            cancellation: CancellationDebouncer::new(),
            cancellation_state: false,
            quirk: Debouncer::new(),
        }
    }

    #[inline(always)]
    pub fn poll(&mut self, now_us: u64, input_active: bool) -> Option<Action> {
        if let Some(ev) = self.cancellation.poll(now_us, input_active) {
            self.cancellation_state = matches!(ev, Action::Down);
        }
        self.quirk.poll(now_us, self.cancellation_state)
    }
}

/// Notifications pushed from the paddle worker to the TUI.
#[derive(Debug, Clone)]
pub enum PaddleNotice {
    Connected(String),
    Disconnected(String),
    /// Current in-progress Morse dots/dashes for the character being keyed.
    Code(String),
    /// Decoded character (or `' '` on word space) emitted by the paddle keyer.
    Decoded(char),
    /// Paddle key-down state changed.
    Key(bool),
}

enum PaddleCmd {
    UpdateConfig { wpm: f64, mode: PaddleMode },
    SetSwap(bool),
    SetTxEnabled(bool),
    Abort,
    Shutdown,
}

/// Handle to the background Pico paddle reader + `keyer-lib` engine + downstream output writer.
pub struct PaddleWorker {
    cmd_tx: Sender<PaddleCmd>,
    notice_rx: Receiver<PaddleNotice>,
}

impl PaddleWorker {
    /// Spawn the paddle reader, downstream serial writer, and keyer threads.
    /// `port_spec`: `None` for USB auto-detect (VID `0xc0de` / PID `0xcafe`), or `Some("/dev/ttyACM0")`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        port_spec: Option<String>,
        wpm: f64,
        mode: PaddleMode,
        swap: bool,
        tx_enabled: bool,
        sidetone: SidetoneControl,
        server_client: ClientSender,
        output_rx: PicoOutputReceiver,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (notice_tx, notice_rx) = mpsc::channel();

        let writer_port: Arc<Mutex<Option<Box<dyn SerialPort>>>> = Arc::new(Mutex::new(None));

        let raw_dit = Arc::new(AtomicBool::new(false));
        let raw_dah = Arc::new(AtomicBool::new(false));
        let swapped = Arc::new(AtomicBool::new(swap));
        let stop = Arc::new(AtomicBool::new(false));

        let PicoOutputReceiver {
            led_on,
            charger_on,
            out_rx,
        } = output_rx;

        // 1. Downstream serial writer thread (LED + Charger commands)
        {
            let writer_port = Arc::clone(&writer_port);
            thread::spawn(move || {
                serial_writer_loop(writer_port, out_rx);
            });
        }

        // 2. Serial reader thread (handles hot-plug & reconnect cleanly)
        {
            let raw_dit = Arc::clone(&raw_dit);
            let raw_dah = Arc::clone(&raw_dah);
            let stop = Arc::clone(&stop);
            let notice_tx = notice_tx.clone();
            let snapshot_rx = PicoOutputReceiver {
                led_on,
                charger_on,
                out_rx: mpsc::channel().1,
            };
            thread::spawn(move || {
                serial_reader_loop(
                    port_spec,
                    raw_dit,
                    raw_dah,
                    stop,
                    notice_tx,
                    writer_port,
                    snapshot_rx,
                );
            });
        }

        // 3. 100us real-time debounce + keyer-lib state machine thread
        thread::spawn(move || {
            keyer_loop(
                wpm,
                mode,
                tx_enabled,
                raw_dit,
                raw_dah,
                swapped,
                stop,
                cmd_rx,
                notice_tx,
                sidetone,
                server_client,
            );
        });

        Self { cmd_tx, notice_rx }
    }

    pub fn update_config(&self, wpm: f64, mode: PaddleMode) {
        let _ = self.cmd_tx.send(PaddleCmd::UpdateConfig { wpm, mode });
    }

    pub fn set_swap(&self, swap: bool) {
        let _ = self.cmd_tx.send(PaddleCmd::SetSwap(swap));
    }

    pub fn set_tx_enabled(&self, enabled: bool) {
        let _ = self.cmd_tx.send(PaddleCmd::SetTxEnabled(enabled));
    }

    pub fn abort(&self) {
        let _ = self.cmd_tx.send(PaddleCmd::Abort);
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(PaddleCmd::Shutdown);
    }

    pub fn try_recv(&self) -> Option<PaddleNotice> {
        self.notice_rx.try_recv().ok()
    }
}

/// Auto-detect the Pico Keyer Interface by USB VID/PID (`c0de:cafe`).
pub fn find_pico_port() -> Option<String> {
    let ports = serialport::available_ports().ok()?;
    for p in ports {
        if let SerialPortType::UsbPort(info) = p.port_type {
            if info.vid == PICO_USB_VID && info.pid == PICO_USB_PID {
                return Some(p.port_name);
            }
        }
    }
    None
}

fn serial_writer_loop(
    writer_port: Arc<Mutex<Option<Box<dyn SerialPort>>>>,
    out_rx: Receiver<Option<u8>>,
) {
    while let Ok(Some(byte)) = out_rx.recv() {
        let mut batch = [0u8; 16];
        batch[0] = byte;
        let mut len = 1;
        let mut exit_after = false;
        while len < batch.len() {
            match out_rx.try_recv() {
                Ok(Some(b)) => {
                    batch[len] = b;
                    len += 1;
                }
                Ok(None) => {
                    exit_after = true;
                    break;
                }
                Err(_) => break,
            }
        }

        if let Ok(mut guard) = writer_port.lock() {
            if let Some(ref mut port) = *guard {
                if port.write_all(&batch[..len]).is_ok() {
                    let _ = port.flush();
                }
            }
        }

        if exit_after {
            break;
        }
    }
}

fn serial_reader_loop(
    port_spec: Option<String>,
    raw_dit: Arc<AtomicBool>,
    raw_dah: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    notice_tx: Sender<PaddleNotice>,
    writer_port: Arc<Mutex<Option<Box<dyn SerialPort>>>>,
    output: PicoOutputReceiver,
) {
    let mut last_status_err = String::new();

    while !stop.load(Ordering::Relaxed) {
        let path = match &port_spec {
            Some(p) => p.clone(),
            None => match find_pico_port() {
                Some(p) => p,
                None => {
                    let msg = "waiting for Pico".to_string();
                    if last_status_err != msg {
                        let _ = notice_tx.send(PaddleNotice::Disconnected(msg.clone()));
                        last_status_err = msg;
                    }
                    sleep_interruptible(&stop, Duration::from_secs(1));
                    continue;
                }
            },
        };

        let mut port = match serialport::new(&path, 115_200)
            .timeout(Duration::from_millis(200))
            .open()
        {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("{path}: {e}");
                if last_status_err != msg {
                    let _ = notice_tx.send(PaddleNotice::Disconnected(msg.clone()));
                    last_status_err = msg;
                }
                sleep_interruptible(&stop, Duration::from_secs(1));
                continue;
            }
        };

        // Assert DTR so Embassy USB CDC-ACM `wait_connection()` sees the host as connected.
        let _ = port.write_data_terminal_ready(true);

        // Attach cloned write handle & immediately sync current LED + charger state.
        if let Ok(mut wp) = port.try_clone() {
            let init = output.snapshot_bytes();
            let _ = wp.write_all(&init);
            let _ = wp.flush();
            if let Ok(mut guard) = writer_port.lock() {
                *guard = Some(wp);
            }
        }

        last_status_err.clear();
        let _ = notice_tx.send(PaddleNotice::Connected(path.clone()));

        let mut buf = [0u8; 64];
        while !stop.load(Ordering::Relaxed) {
            match port.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for &byte in &buf[..n] {
                        match byte {
                            CODE_DIT_ON => raw_dit.store(true, Ordering::Relaxed),
                            CODE_DIT_OFF => raw_dit.store(false, Ordering::Relaxed),
                            CODE_DAH_ON => raw_dah.store(true, Ordering::Relaxed),
                            CODE_DAH_OFF => raw_dah.store(false, Ordering::Relaxed),
                            _ => {}
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => {
                    let msg = format!("disconnected ({e})");
                    let _ = notice_tx.send(PaddleNotice::Disconnected(msg.clone()));
                    last_status_err = msg;
                    break;
                }
            }
        }

        // Detach writer handle & release both paddles on disconnect so nothing gets stuck.
        if let Ok(mut guard) = writer_port.lock() {
            *guard = None;
        }
        raw_dit.store(false, Ordering::Relaxed);
        raw_dah.store(false, Ordering::Relaxed);
        if !stop.load(Ordering::Relaxed) {
            sleep_interruptible(&stop, Duration::from_millis(500));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn keyer_loop(
    mut wpm: f64,
    mut mode: PaddleMode,
    mut tx_enabled: bool,
    raw_dit: Arc<AtomicBool>,
    raw_dah: Arc<AtomicBool>,
    swapped: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    cmd_rx: Receiver<PaddleCmd>,
    notice_tx: Sender<PaddleNotice>,
    sidetone: SidetoneControl,
    server_client: ClientSender,
) {
    let start = Instant::now();
    let mut dit_deb = PaddleDebouncer::new();
    let mut dah_deb = PaddleDebouncer::new();
    let mut dit_debounced = false;
    let mut dah_debounced = false;
    let mut keyer = Keyer::new(wpm, mode.to_keyer_mode());
    let mut pending_config: Option<(f64, PaddleMode)> = None;
    let mut current_code = String::new();
    let mut key_is_down = false;
    let mut server_key_sent = false;
    let mut last_key_off_us: Option<u64> = None;

    loop {
        let now = start.elapsed().as_micros() as u64;

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PaddleCmd::UpdateConfig {
                    wpm: new_wpm,
                    mode: new_mode,
                } => {
                    pending_config = Some((new_wpm, new_mode));
                }
                PaddleCmd::SetSwap(s) => {
                    swapped.store(s, Ordering::Relaxed);
                }
                PaddleCmd::SetTxEnabled(enabled) => {
                    tx_enabled = enabled;
                    if !tx_enabled && server_key_sent {
                        server_key_sent = false;
                        server_client.manual_key(false);
                    }
                }
                PaddleCmd::Abort => {
                    keyer = Keyer::new(wpm, mode.to_keyer_mode());
                    dit_debounced = false;
                    dah_debounced = false;
                    last_key_off_us = None;
                    current_code.clear();
                    let _ = notice_tx.send(PaddleNotice::Code(String::new()));
                    if key_is_down {
                        key_is_down = false;
                        sidetone.set_paddle_key(false);
                        let _ = notice_tx.send(PaddleNotice::Key(false));
                    }
                    if server_key_sent {
                        server_key_sent = false;
                    }
                }
                PaddleCmd::Shutdown => {
                    stop.store(true, Ordering::Relaxed);
                    if key_is_down {
                        sidetone.set_paddle_key(false);
                    }
                    if server_key_sent {
                        server_client.manual_key(false);
                    }
                    return;
                }
            }
        }

        let is_swapped = swapped.load(Ordering::Relaxed);
        let dit_in = if is_swapped {
            raw_dah.load(Ordering::Relaxed)
        } else {
            raw_dit.load(Ordering::Relaxed)
        };
        let dah_in = if is_swapped {
            raw_dit.load(Ordering::Relaxed)
        } else {
            raw_dah.load(Ordering::Relaxed)
        };

        if let Some(action) = dit_deb.poll(now, dit_in) {
            let pressed = matches!(action, Action::Down);
            dit_debounced = pressed;
            keyer.set_dit(pressed, now);
        }
        if let Some(action) = dah_deb.poll(now, dah_in) {
            let pressed = matches!(action, Action::Down);
            dah_debounced = pressed;
            keyer.set_dah(pressed, now);
        }

        // Apply pending WPM / mode changes cleanly between elements.
        // Note: `keyer_lib::Keyer::is_idle()` remains false once it enters `PlayState::InGap`,
        // so we detect element boundaries via `!keyer.is_key_on()` and `last_key_off_us`.
        if let Some((new_wpm, new_mode)) = pending_config {
            let old_unit_us = (1_200_000.0 / wpm) as u64;
            let ready = if keyer.is_key_on() {
                false
            } else {
                match last_key_off_us {
                    None => true,
                    Some(t_off) if dit_debounced || dah_debounced => {
                        now.saturating_sub(t_off) >= old_unit_us.saturating_sub(200)
                    }
                    Some(t_off) => now.saturating_sub(t_off) >= old_unit_us + 1_000,
                }
            };
            if ready {
                wpm = new_wpm;
                mode = new_mode;
                keyer = Keyer::new(wpm, mode.to_keyer_mode());
                if dit_debounced {
                    keyer.set_dit(true, now);
                }
                if dah_debounced {
                    keyer.set_dah(true, now);
                }
                pending_config = None;
            }
        }

        for ev in keyer.tick(now) {
            match ev {
                KeyEvent::KeyOn => {
                    key_is_down = true;
                    sidetone.set_paddle_key(true);
                    if tx_enabled {
                        server_key_sent = true;
                        server_client.manual_key(true);
                    }
                    let _ = notice_tx.send(PaddleNotice::Key(true));
                }
                KeyEvent::KeyOff => {
                    key_is_down = false;
                    last_key_off_us = Some(now);
                    sidetone.set_paddle_key(false);
                    if server_key_sent {
                        server_key_sent = false;
                        server_client.manual_key(false);
                    }
                    let _ = notice_tx.send(PaddleNotice::Key(false));
                }
                KeyEvent::Dit => {
                    current_code.push('.');
                    let _ = notice_tx.send(PaddleNotice::Code(current_code.clone()));
                }
                KeyEvent::Dah => {
                    current_code.push('-');
                    let _ = notice_tx.send(PaddleNotice::Code(current_code.clone()));
                }
                KeyEvent::CharSpace => {
                    if !current_code.is_empty() {
                        let ch = decode_morse(&current_code).unwrap_or('?');
                        current_code.clear();
                        let _ = notice_tx.send(PaddleNotice::Decoded(ch));
                        let _ = notice_tx.send(PaddleNotice::Code(String::new()));
                    }
                }
                KeyEvent::WordSpace => {
                    let _ = notice_tx.send(PaddleNotice::Decoded(' '));
                }
            }
        }

        thread::sleep(KEYER_TICK);
    }
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pico_output_deduplicates_and_snapshots_cleanly() {
        let (ctrl, rx) = PicoOutputControl::channel();
        assert_eq!(rx.snapshot_bytes(), [CMD_LED_OFF, CMD_CHARGER_OFF]);

        // Redundant false writes emit nothing.
        ctrl.set_signal_led(false);
        ctrl.set_charger(false);
        assert!(rx.out_rx.try_recv().is_err());

        // Transitions emit exact protocol bytes once.
        ctrl.set_signal_led(true);
        ctrl.set_signal_led(true);
        ctrl.set_charger(true);
        ctrl.set_charger(true);
        assert_eq!(rx.snapshot_bytes(), [CMD_LED_ON, CMD_CHARGER_ON]);
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_LED_ON)));
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_ON)));
        assert!(rx.out_rx.try_recv().is_err());

        // Shutdown forces both off and queues sentinel None.
        ctrl.shutdown();
        assert_eq!(rx.snapshot_bytes(), [CMD_LED_OFF, CMD_CHARGER_OFF]);
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_LED_OFF)));
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_OFF)));
        assert_eq!(rx.out_rx.try_recv().ok(), Some(None));
    }

    #[test]
    fn charger_force_on_overrides_tx_and_restores_auto() {
        let (ctrl, rx) = PicoOutputControl::channel();
        assert!(!ctrl.is_charger_force_on());
        assert!(!ctrl.is_charger_on());

        // Toggle into forced ON while RX: immediately turns charger ON.
        assert!(ctrl.toggle_charger_force_on());
        assert!(ctrl.is_charger_force_on());
        assert!(ctrl.is_charger_on());
        assert_eq!(rx.snapshot_bytes(), [CMD_LED_OFF, CMD_CHARGER_ON]);
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_ON)));

        // TX on/off transitions during forced ON do not emit redundant bytes or drop charger.
        ctrl.set_charger(true);
        ctrl.set_charger(false);
        assert!(ctrl.is_charger_on());
        assert!(rx.out_rx.try_recv().is_err());

        // Returning to AUTO while RX immediately turns charger OFF.
        assert!(!ctrl.toggle_charger_force_on());
        assert!(!ctrl.is_charger_force_on());
        assert!(!ctrl.is_charger_on());
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_OFF)));

        // Returning to AUTO while TX is active keeps charger ON until TX ends.
        assert!(ctrl.toggle_charger_force_on());
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_ON)));
        ctrl.set_charger(true);
        assert!(!ctrl.toggle_charger_force_on());
        assert!(ctrl.is_charger_on());
        assert!(rx.out_rx.try_recv().is_err());

        ctrl.set_charger(false);
        assert!(!ctrl.is_charger_on());
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_OFF)));

        // Shutdown clears forced ON state and turns charger OFF.
        ctrl.set_charger_force_on(true);
        assert_eq!(rx.out_rx.try_recv().ok(), Some(Some(CMD_CHARGER_ON)));
        ctrl.shutdown();
        assert!(!ctrl.is_charger_force_on());
        assert!(!ctrl.is_charger_on());
    }
}
