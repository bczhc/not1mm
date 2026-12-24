//! Non-blocking, auto-reconnecting TCP client for `ft710-ctl` `server`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::SidetoneControl;
use crate::paddle::PicoOutputControl;
use crate::protocol::{format_wpm, ServerEvent};

/// Commands sent from UI/caller to the background client thread.
#[derive(Debug, Clone)]
pub enum ClientRequest {
    Push(String),
    Pop,
    SetWpm(f64),
    SetBkDelay(u64),
    ManualKey(bool),
    Abort,
    Shutdown,
}

/// Notifications pushed from the background client thread to the UI/caller.
#[derive(Debug, Clone)]
pub enum ClientNotice {
    Connected,
    Disconnected(String),
    Event(ServerEvent),
    RigFreq(String),
    RigMode(String),
}

#[derive(Debug, Clone, Copy)]
enum PendingReply {
    Ignore,
    Freq,
    Mode,
}

/// Cloneable handle for sending commands to the background `server` TCP connection.
#[derive(Clone)]
pub struct ClientSender {
    req_tx: Sender<ClientRequest>,
}

impl ClientSender {
    pub fn push(&self, text: impl Into<String>) {
        let _ = self.req_tx.send(ClientRequest::Push(text.into()));
    }

    pub fn pop(&self) {
        let _ = self.req_tx.send(ClientRequest::Pop);
    }

    pub fn set_wpm(&self, wpm: f64) {
        let _ = self.req_tx.send(ClientRequest::SetWpm(wpm));
    }

    pub fn set_bk_delay(&self, ms: u64) {
        let _ = self.req_tx.send(ClientRequest::SetBkDelay(ms));
    }

    pub fn manual_key(&self, on: bool) {
        let _ = self.req_tx.send(ClientRequest::ManualKey(on));
    }

    pub fn abort(&self) {
        let _ = self.req_tx.send(ClientRequest::Abort);
    }

    pub fn shutdown(&self) {
        let _ = self.req_tx.send(ClientRequest::Shutdown);
    }
}

/// Handle to the background `server` TCP connection.
pub struct ServerClient {
    sender: ClientSender,
    notice_rx: Receiver<ClientNotice>,
}

impl ServerClient {
    /// Spawn a background client that connects to `addr:port`, subscribes to live events,
    /// polls rig frequency/mode periodically, and automatically reconnects on disconnect.
    ///
    /// When `sidetone` is provided, `!key` events drive the PC sidetone directly from the
    /// blocking TCP reader thread (sub-millisecond precision, bypassing TUI frame polling).
    /// When `pico_output` is provided, `!tx` events drive the Pico TX/charger pin (`GP4`, active-LOW) directly.
    pub fn spawn(
        addr: String,
        port: u16,
        initial_wpm: Option<f64>,
        initial_bk_delay_ms: Option<u64>,
        sidetone: Option<SidetoneControl>,
        pico_output: Option<PicoOutputControl>,
    ) -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (notice_tx, notice_rx) = mpsc::channel();

        thread::spawn(move || {
            connection_loop(
                &addr,
                port,
                initial_wpm,
                initial_bk_delay_ms,
                sidetone,
                pico_output,
                req_rx,
                notice_tx,
            );
        });

        Self {
            sender: ClientSender { req_tx },
            notice_rx,
        }
    }

    pub fn sender(&self) -> ClientSender {
        self.sender.clone()
    }

    pub fn push(&self, text: impl Into<String>) {
        self.sender.push(text);
    }

    pub fn pop(&self) {
        self.sender.pop();
    }

    pub fn set_wpm(&self, wpm: f64) {
        self.sender.set_wpm(wpm);
    }

    pub fn set_bk_delay(&self, ms: u64) {
        self.sender.set_bk_delay(ms);
    }

    pub fn manual_key(&self, on: bool) {
        self.sender.manual_key(on);
    }

    pub fn abort(&self) {
        self.sender.abort();
    }

    pub fn shutdown(&self) {
        self.sender.shutdown();
    }

    pub fn try_recv(&self) -> Option<ClientNotice> {
        self.notice_rx.try_recv().ok()
    }
}

fn resolve_addr(addr: &str, port: u16) -> Result<SocketAddr, String> {
    (addr, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| format!("could not resolve {addr}:{port}"))
}

#[allow(clippy::too_many_arguments)]
fn connection_loop(
    addr: &str,
    port: u16,
    mut initial_wpm: Option<f64>,
    mut initial_bk_delay_ms: Option<u64>,
    sidetone: Option<SidetoneControl>,
    pico_output: Option<PicoOutputControl>,
    req_rx: Receiver<ClientRequest>,
    notice_tx: Sender<ClientNotice>,
) {
    loop {
        // Drain any pending shutdown before attempting to connect.
        while let Ok(req) = req_rx.try_recv() {
            if matches!(req, ClientRequest::Shutdown) {
                return;
            }
        }

        let sock_addr = match resolve_addr(addr, port) {
            Ok(a) => a,
            Err(e) => {
                let _ = notice_tx.send(ClientNotice::Disconnected(e));
                if wait_or_shutdown(&req_rx, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }
        };

        let stream = match TcpStream::connect_timeout(&sock_addr, Duration::from_secs(2)) {
            Ok(s) => s,
            Err(e) => {
                let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                if wait_or_shutdown(&req_rx, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }
        };
        let _ = stream.set_nodelay(true);

        let reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                if wait_or_shutdown(&req_rx, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }
        };

        let mut writer = stream;
        let pending = Arc::new(Mutex::new(VecDeque::<PendingReply>::new()));
        let (closed_tx, closed_rx) = mpsc::channel::<String>();

        {
            let pending = Arc::clone(&pending);
            let notice_tx = notice_tx.clone();
            let sidetone = sidetone.clone();
            let pico_output = pico_output.clone();
            thread::spawn(move || {
                reader_loop(
                    reader_stream,
                    pending,
                    sidetone,
                    pico_output,
                    notice_tx,
                    closed_tx,
                );
            });
        }

        // Subscribe immediately to receive snapshot (!wpm, !tx, !key, !buf) and live updates.
        let send_line = |w: &mut TcpStream, line: &str, kind: PendingReply| -> std::io::Result<()> {
            pending.lock().unwrap().push_back(kind);
            writeln!(w, "{line}")?;
            w.flush()
        };

        if let Err(e) = send_line(&mut writer, "\\subscribe", PendingReply::Ignore) {
            let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
            if wait_or_shutdown(&req_rx, Duration::from_secs(1)) {
                return;
            }
            continue;
        }

        if let Some(wpm) = initial_wpm.take() {
            let _ = send_line(
                &mut writer,
                &format!("\\wpm {}", format_wpm(wpm)),
                PendingReply::Ignore,
            );
        }
        if let Some(ms) = initial_bk_delay_ms.take() {
            let _ = send_line(&mut writer, &format!("\\bkdelay {ms}"), PendingReply::Ignore);
        }

        let _ = send_line(&mut writer, "\\freq", PendingReply::Freq);
        let _ = send_line(&mut writer, "\\mode", PendingReply::Mode);
        let _ = notice_tx.send(ClientNotice::Connected);

        let mut last_rig_poll = Instant::now();

        loop {
            if let Ok(reason) = closed_rx.try_recv() {
                let _ = notice_tx.send(ClientNotice::Disconnected(reason));
                break;
            }

            match req_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(ClientRequest::Push(text)) => {
                    if let Err(e) = send_line(&mut writer, &format!("\\push {text}"), PendingReply::Ignore) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::Pop) => {
                    if let Err(e) = send_line(&mut writer, "\\pop", PendingReply::Ignore) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::SetWpm(wpm)) => {
                    if let Err(e) = send_line(
                        &mut writer,
                        &format!("\\wpm {}", format_wpm(wpm)),
                        PendingReply::Ignore,
                    ) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::SetBkDelay(ms)) => {
                    if let Err(e) = send_line(
                        &mut writer,
                        &format!("\\bkdelay {ms}"),
                        PendingReply::Ignore,
                    ) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::ManualKey(on)) => {
                    let cmd = if on { "\\key 1" } else { "\\key 0" };
                    if let Err(e) = send_line(&mut writer, cmd, PendingReply::Ignore) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::Abort) => {
                    if let Err(e) = send_line(&mut writer, "\\abort", PendingReply::Ignore) {
                        let _ = notice_tx.send(ClientNotice::Disconnected(e.to_string()));
                        break;
                    }
                }
                Ok(ClientRequest::Shutdown) => {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }

            if last_rig_poll.elapsed() >= Duration::from_secs(1) {
                last_rig_poll = Instant::now();
                if send_line(&mut writer, "\\freq", PendingReply::Freq).is_err()
                    || send_line(&mut writer, "\\mode", PendingReply::Mode).is_err()
                {
                    let _ = notice_tx.send(ClientNotice::Disconnected("write failed".into()));
                    break;
                }
            }
        }

        if wait_or_shutdown(&req_rx, Duration::from_secs(1)) {
            return;
        }
    }
}

fn reader_loop(
    stream: TcpStream,
    pending: Arc<Mutex<VecDeque<PendingReply>>>,
    sidetone: Option<SidetoneControl>,
    pico_output: Option<PicoOutputControl>,
    notice_tx: Sender<ClientNotice>,
    closed_tx: Sender<String>,
) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                if let Some(ref st) = sidetone {
                    st.set_server_key(false);
                }
                if let Some(ref po) = pico_output {
                    po.set_charger(false);
                }
                let _ = closed_tx.send("server closed connection".into());
                break;
            }
            Err(e) => {
                if let Some(ref st) = sidetone {
                    st.set_server_key(false);
                }
                if let Some(ref po) = pico_output {
                    po.set_charger(false);
                }
                let _ = closed_tx.send(e.to_string());
                break;
            }
            Ok(_) => {}
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.starts_with('!') {
            if let Some(ev) = ServerEvent::parse(trimmed) {
                if let Some(ref st) = sidetone {
                    match &ev {
                        ServerEvent::Key(on) => st.set_server_key(*on),
                        ServerEvent::Tx(false) => {
                            st.set_server_key(false);
                            st.release_paddle_ownership();
                        }
                        ServerEvent::Buf(buf) if !buf.is_empty() => {
                            st.release_paddle_ownership();
                        }
                        _ => {}
                    }
                }
                if let Some(ref po) = pico_output {
                    if let ServerEvent::Tx(on) = ev {
                        po.set_charger(on);
                    }
                }
                let _ = notice_tx.send(ClientNotice::Event(ev));
            }
            continue;
        }

        let kind = pending.lock().unwrap().pop_front().unwrap_or(PendingReply::Ignore);
        match kind {
            PendingReply::Ignore => {}
            PendingReply::Freq => {
                let _ = notice_tx.send(ClientNotice::RigFreq(trimmed.to_string()));
            }
            PendingReply::Mode => {
                let _ = notice_tx.send(ClientNotice::RigMode(trimmed.to_string()));
            }
        }
    }
}

fn wait_or_shutdown(req_rx: &Receiver<ClientRequest>, dur: Duration) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match req_rx.recv_timeout(rem.min(Duration::from_millis(50))) {
            Ok(ClientRequest::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    false
}
