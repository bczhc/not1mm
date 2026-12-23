//! `rig-audio`: ultra-low-latency PipeWire/PulseAudio FT-710 audio pass-through + CW Squelch TUI.
//!
//! Standalone binary (independent of `server`). Uses an AGC-invariant 5-bin spectral purity
//! detector around the CW pitch (default 700 Hz) with group-delay lookahead so the gate stays
//! rock-steady on heavy band noise and opens cleanly before the first dit reaches the speakers.

use std::cell::RefCell;
use std::io::{self, Stdout};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use libpulse_binding as pulse;
use pulse::context::{Context, FlagSet as ContextFlagSet, State as ContextState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::Mainloop;
use pulse::proplist::Proplist;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlagSet, PeekResult, SeekMode, State as StreamState, Stream};
use pulse::time::MicroSeconds;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::{Frame, Terminal};

use ft710_ctl::overlay::{
    OverlayDot, DEFAULT_DOT_MARGIN_PX, DEFAULT_DOT_SIZE_PX, MAX_DOT_MARGIN_PX, MAX_DOT_SIZE_PX,
    MIN_DOT_MARGIN_PX, MIN_DOT_SIZE_PX,
};
use ft710_ctl::squelch::{
    CwSquelch, SquelchMode, SquelchParams, DEFAULT_CW_PITCH_HZ, DEFAULT_HANG_MS,
    DEFAULT_LEVEL_THRESHOLD_DB, DEFAULT_PURITY_THRESHOLD_PCT, MAX_CW_PITCH_HZ, MAX_HANG_MS,
    MAX_LEVEL_THRESHOLD_DB, MAX_PURITY_THRESHOLD_PCT, MIN_CW_PITCH_HZ, MIN_HANG_MS,
    MIN_LEVEL_THRESHOLD_DB, MIN_PURITY_THRESHOLD_PCT,
};

const DEFAULT_SOURCE: &str =
    "alsa_input.usb-C-Media_Electronics_Inc._USB_Audio_Device-00.mono-fallback";

#[derive(Parser)]
#[command(
    name = "rig-audio",
    about = "Ultra-low-latency FT-710 audio pass-through with AGC-invariant 700 Hz CW Squelch TUI"
)]
struct Cli {
    /// PulseAudio / PipeWire input source name
    #[arg(short, long, default_value = DEFAULT_SOURCE)]
    source: String,

    /// PulseAudio / PipeWire output sink name (default: system default sink)
    #[arg(short = 'o', long)]
    sink: Option<String>,

    /// Sample rate in Hz
    #[arg(long, default_value_t = 48_000)]
    rate: u32,

    /// Target quantum / chunk size in frames (128 @ 48 kHz ≈ 2.67 ms)
    #[arg(long, default_value_t = 128)]
    frames: u32,

    /// CW pitch frequency in Hz
    #[arg(short, long, default_value_t = DEFAULT_CW_PITCH_HZ)]
    pitch: f32,

    /// Initial squelch mode: purity (5-bin ±60 Hz), narrow (1-bin), or level (dBFS)
    #[arg(short, long, default_value = "purity")]
    mode: String,

    /// Initial threshold (Purity/Narrow: 5..95 %, Level: -60..0 dBFS)
    #[arg(short, long, allow_hyphen_values = true)]
    threshold: Option<f32>,

    /// Squelch hang / hold time in ms
    #[arg(long, default_value_t = DEFAULT_HANG_MS)]
    hang: u32,

    /// Start with squelch bypassed (pure pass-through)
    #[arg(long)]
    bypass: bool,

    /// Start with output audio muted (detection and overlay stay active)
    #[arg(long)]
    mute: bool,

    /// Start with the Wayland top-right red dot overlay disabled (toggle anytime with 'o')
    #[arg(long)]
    no_overlay: bool,

    /// Wayland overlay red dot diameter in logical pixels
    #[arg(long, default_value_t = DEFAULT_DOT_SIZE_PX)]
    dot_size: u32,

    /// Wayland overlay red dot margin from top-right screen edge in logical pixels
    #[arg(long, default_value_t = DEFAULT_DOT_MARGIN_PX)]
    dot_margin: i32,

    /// Output linear gain multiplier (0.0..=4.0; overridden by --volume if set)
    #[arg(short, long, default_value_t = 1.0)]
    gain: f32,

    /// Initial output volume in percent (0..=200; overrides --gain)
    #[arg(long)]
    volume: Option<u32>,

    /// Run without TUI (plain console mode)
    #[arg(long)]
    headless: bool,

    /// Print periodic latency/signal stats in headless mode
    #[arg(short, long)]
    verbose: bool,
}

/// Lock-free shared control & telemetry between the audio thread and the TUI.
struct SharedAudio {
    // Controls (TUI -> Audio)
    mode: AtomicU8,
    pitch_hz: AtomicU32,
    purity_thresh_x10: AtomicI32,
    level_thresh_x10: AtomicI32,
    hang_ms: AtomicU32,
    bypass: AtomicBool,
    muted: AtomicBool,
    soft_dim: AtomicBool,
    overlay_enabled: AtomicBool,
    gain_x100: AtomicU32,
    running: AtomicBool,

    // Telemetry (Audio -> TUI)
    purity_x10: AtomicU32,
    level_db_x10: AtomicI32,
    peak_freq_hz: AtomicU32,
    gate_gain_x1000: AtomicU32,
    gate_open: AtomicBool,
    threshold_hit: AtomicBool,
    lookahead_x10_ms: AtomicU32,
    in_lat_us: AtomicU32,
    out_lat_us: AtomicU32,
    dropped_frames: AtomicU64,

    // Wayland top-right overlay indicator (None if Wayland / layer-shell unavailable)
    overlay: Option<OverlayDot>,
}

impl SharedAudio {
    fn from_cli(cli: &Cli, mode: SquelchMode, overlay: Option<OverlayDot>) -> Self {
        let purity_th = match (mode, cli.threshold) {
            (SquelchMode::Purity | SquelchMode::Narrow, Some(t)) => {
                t.clamp(MIN_PURITY_THRESHOLD_PCT, MAX_PURITY_THRESHOLD_PCT)
            }
            _ => DEFAULT_PURITY_THRESHOLD_PCT,
        };
        let level_th = match (mode, cli.threshold) {
            (SquelchMode::Level, Some(t)) => {
                t.clamp(MIN_LEVEL_THRESHOLD_DB, MAX_LEVEL_THRESHOLD_DB)
            }
            _ => DEFAULT_LEVEL_THRESHOLD_DB,
        };

        Self {
            mode: AtomicU8::new(mode.to_u8()),
            pitch_hz: AtomicU32::new(
                cli.pitch.clamp(MIN_CW_PITCH_HZ, MAX_CW_PITCH_HZ).round() as u32,
            ),
            purity_thresh_x10: AtomicI32::new((purity_th * 10.0).round() as i32),
            level_thresh_x10: AtomicI32::new((level_th * 10.0).round() as i32),
            hang_ms: AtomicU32::new(cli.hang.clamp(MIN_HANG_MS, MAX_HANG_MS)),
            bypass: AtomicBool::new(cli.bypass),
            muted: AtomicBool::new(cli.mute),
            soft_dim: AtomicBool::new(false),
            overlay_enabled: AtomicBool::new(!cli.no_overlay),
            gain_x100: AtomicU32::new(match cli.volume {
                Some(v) => v.min(400),
                None => (cli.gain.clamp(0.0, 4.0) * 100.0).round() as u32,
            }),
            running: AtomicBool::new(true),

            purity_x10: AtomicU32::new(0),
            level_db_x10: AtomicI32::new(-900),
            peak_freq_hz: AtomicU32::new(cli.pitch.round() as u32),
            gate_gain_x1000: AtomicU32::new(0),
            gate_open: AtomicBool::new(false),
            threshold_hit: AtomicBool::new(false),
            lookahead_x10_ms: AtomicU32::new(0),
            in_lat_us: AtomicU32::new(0),
            out_lat_us: AtomicU32::new(0),
            dropped_frames: AtomicU64::new(0),

            overlay,
        }
    }

    #[inline]
    fn sync_overlay(&self) {
        if let Some(ref ov) = self.overlay {
            let show = self.overlay_enabled.load(Ordering::Relaxed)
                && !self.bypass.load(Ordering::Relaxed)
                && self.threshold_hit.load(Ordering::Relaxed);
            ov.set_visible(show);
        }
    }

    fn snapshot_params(&self) -> SquelchParams {
        SquelchParams {
            mode: SquelchMode::from_u8(self.mode.load(Ordering::Relaxed)),
            pitch_hz: self.pitch_hz.load(Ordering::Relaxed) as f32,
            purity_threshold_pct: self.purity_thresh_x10.load(Ordering::Relaxed) as f32 / 10.0,
            level_threshold_db: self.level_thresh_x10.load(Ordering::Relaxed) as f32 / 10.0,
            hang_ms: self.hang_ms.load(Ordering::Relaxed),
            bypass: self.bypass.load(Ordering::Relaxed),
            mute: self.muted.load(Ordering::Relaxed),
            soft_dim: self.soft_dim.load(Ordering::Relaxed),
            output_gain: self.gain_x100.load(Ordering::Relaxed) as f32 / 100.0,
        }
    }
}

// ── PipeWire / PulseAudio low-latency bridge ───────────────────────────────────

struct BridgeState {
    play: Rc<RefCell<Stream>>,
    squelch: CwSquelch,
    shared: Arc<SharedAudio>,
    samples: Vec<f32>,
    out_bytes: Vec<u8>,
}

fn wait_context_ready(mainloop: &mut Mainloop, ctx: &Context) -> Result<(), String> {
    loop {
        match ctx.get_state() {
            ContextState::Ready => return Ok(()),
            ContextState::Failed | ContextState::Terminated => {
                return Err(format!(
                    "PulseAudio/PipeWire context failed: {:?}",
                    ctx.errno()
                ));
            }
            _ => {
                mainloop.iterate(true);
            }
        }
    }
}

fn wait_stream_ready(
    mainloop: &mut Mainloop,
    stream: &Rc<RefCell<Stream>>,
    label: &str,
) -> Result<(), String> {
    loop {
        match stream.borrow().get_state() {
            StreamState::Ready => return Ok(()),
            StreamState::Failed | StreamState::Terminated => {
                return Err(format!("{label} stream failed to connect"));
            }
            _ => {
                mainloop.iterate(true);
            }
        }
    }
}

fn latency_us(res: Result<pulse::stream::Latency, pulse::error::PAErr>) -> u32 {
    match res {
        Ok(pulse::stream::Latency::Positive(us)) => us.0.min(u32::MAX as u64) as u32,
        _ => 0,
    }
}

fn run_audio_loop(
    source: String,
    sink: Option<String>,
    rate: u32,
    frames: u32,
    shared: Arc<SharedAudio>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    let res = run_audio_inner(&source, sink.as_deref(), rate, frames, &shared, ready_tx);
    if let Err(e) = res {
        shared.running.store(false, Ordering::SeqCst);
        eprintln!("rig-audio audio error: {e}");
    }
}

fn run_audio_inner(
    source: &str,
    sink: Option<&str>,
    rate: u32,
    frames: u32,
    shared: &Arc<SharedAudio>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let spec = Spec {
        format: Format::FLOAT32NE,
        channels: 1,
        rate,
    };
    if !spec.is_valid() {
        let err = "invalid audio sample spec".to_string();
        let _ = ready_tx.send(Err(err.clone()));
        return Err(err);
    }

    let mut proplist = Proplist::new().ok_or("failed to allocate proplist")?;
    proplist
        .set_str(
            pulse::proplist::properties::APPLICATION_NAME,
            "ft710-ctl rig-audio",
        )
        .map_err(|()| "failed to set application name")?;

    let mut mainloop = Mainloop::new().ok_or("failed to create PulseAudio mainloop")?;
    let mut context = Context::new_with_proplist(&mainloop, "rig-audio", &proplist)
        .ok_or("failed to create context")?;

    if let Err(e) = context
        .connect(None, ContextFlagSet::NOFLAGS, None)
        .map_err(|e| format!("context connect failed: {e}"))
        .and_then(|()| wait_context_ready(&mut mainloop, &context))
    {
        let _ = ready_tx.send(Err(e.clone()));
        return Err(e);
    }

    let frame_bytes = spec.frame_size() as u32;
    let chunk_bytes = frames * frame_bytes;
    let stream_flags = StreamFlagSet::ADJUST_LATENCY
        | StreamFlagSet::AUTO_TIMING_UPDATE
        | StreamFlagSet::INTERPOLATE_TIMING;

    // 1. Playback stream
    let play_stream = Rc::new(RefCell::new(
        Stream::new(&mut context, "rig-audio-out", &spec, None)
            .ok_or("failed to create playback stream")?,
    ));
    let play_attr = BufferAttr {
        maxlength: chunk_bytes * 4,
        tlength: chunk_bytes * 2,
        prebuf: chunk_bytes,
        minreq: chunk_bytes,
        fragsize: u32::MAX,
    };
    let play_res = play_stream
        .borrow_mut()
        .connect_playback(sink, Some(&play_attr), stream_flags, None, None)
        .map_err(|e| format!("playback connect failed: {e}"));
    if let Err(e) = play_res.and_then(|()| wait_stream_ready(&mut mainloop, &play_stream, "playback"))
    {
        let _ = ready_tx.send(Err(e.clone()));
        return Err(e);
    }

    // 2. Capture stream
    let rec_stream = Rc::new(RefCell::new(
        Stream::new(&mut context, "rig-audio-in", &spec, None)
            .ok_or("failed to create capture stream")?,
    ));
    let rec_attr = BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: chunk_bytes,
    };

    let squelch = CwSquelch::new(rate);
    shared.lookahead_x10_ms.store(
        (squelch.lookahead_ms() * 10.0).round() as u32,
        Ordering::Relaxed,
    );

    let bridge = Rc::new(RefCell::new(BridgeState {
        play: Rc::clone(&play_stream),
        squelch,
        shared: Arc::clone(shared),
        samples: Vec::with_capacity(frames as usize * 2),
        out_bytes: Vec::with_capacity(chunk_bytes as usize * 2),
    }));

    {
        let rec_cb_stream = Rc::clone(&rec_stream);
        let bridge = Rc::clone(&bridge);
        rec_stream
            .borrow_mut()
            .set_read_callback(Some(Box::new(move |_nbytes| {
                let mut rec = rec_cb_stream.borrow_mut();
                let mut st = bridge.borrow_mut();

                loop {
                    match rec.peek() {
                        Ok(PeekResult::Empty) | Err(_) => break,
                        Ok(PeekResult::Hole(_)) => {
                            let _ = rec.discard();
                        }
                        Ok(PeekResult::Data(data)) => {
                            st.samples.clear();
                            for chunk in data.chunks_exact(4) {
                                st.samples.push(f32::from_ne_bytes([
                                    chunk[0], chunk[1], chunk[2], chunk[3],
                                ]));
                            }
                            let _ = rec.discard();

                            if st.samples.is_empty() {
                                continue;
                            }

                            let BridgeState {
                                ref play,
                                ref mut squelch,
                                ref shared,
                                ref mut samples,
                                ref mut out_bytes,
                            } = *st;

                            let params = shared.snapshot_params();
                            let meters = squelch.process(samples, &params);

                            shared.purity_x10.store(
                                (meters.purity_pct * 10.0).round() as u32,
                                Ordering::Relaxed,
                            );
                            shared.level_db_x10.store(
                                (meters.level_db * 10.0).round() as i32,
                                Ordering::Relaxed,
                            );
                            shared
                                .peak_freq_hz
                                .store(meters.peak_freq_hz.round() as u32, Ordering::Relaxed);
                            shared.gate_gain_x1000.store(
                                (meters.gate_gain * 1000.0).round() as u32,
                                Ordering::Relaxed,
                            );
                            shared.gate_open.store(meters.gate_open, Ordering::Relaxed);
                            shared
                                .threshold_hit
                                .store(meters.threshold_hit, Ordering::Relaxed);
                            if let Some(ref ov) = shared.overlay {
                                let show = shared.overlay_enabled.load(Ordering::Relaxed)
                                    && !params.bypass
                                    && meters.threshold_hit;
                                ov.set_visible(show);
                            }

                            out_bytes.clear();
                            for &s in samples.iter() {
                                out_bytes.extend_from_slice(&s.to_ne_bytes());
                            }

                            let mut play_ref = play.borrow_mut();
                            if play_ref.get_state() != StreamState::Ready {
                                continue;
                            }

                            let writable = play_ref.writable_size().unwrap_or(0);
                            let aligned_writable = writable & !3;
                            if aligned_writable >= out_bytes.len() {
                                let _ = play_ref.write(out_bytes, None, 0, SeekMode::Relative);
                            } else if aligned_writable > 0 {
                                let skip = out_bytes.len() - aligned_writable;
                                shared
                                    .dropped_frames
                                    .fetch_add((skip / 4) as u64, Ordering::Relaxed);
                                let _ = play_ref.write(
                                    &out_bytes[skip..],
                                    None,
                                    0,
                                    SeekMode::Relative,
                                );
                            } else {
                                shared
                                    .dropped_frames
                                    .fetch_add(samples.len() as u64, Ordering::Relaxed);
                            }
                        }
                    }
                }
            })));
    }

    let rec_res = rec_stream
        .borrow_mut()
        .connect_record(Some(source), Some(&rec_attr), stream_flags)
        .map_err(|e| format!("capture connect failed ({source}): {e}"));
    if let Err(e) = rec_res.and_then(|()| wait_stream_ready(&mut mainloop, &rec_stream, "capture")) {
        let _ = ready_tx.send(Err(e.clone()));
        return Err(e);
    }

    let _ = ready_tx.send(Ok(()));

    let mut last_lat_poll = Instant::now();
    while shared.running.load(Ordering::Relaxed) {
        if mainloop.prepare(Some(MicroSeconds(50_000))).is_err() {
            break;
        }
        if mainloop.poll().is_err() {
            break;
        }
        let _ = mainloop.dispatch();

        if last_lat_poll.elapsed() >= Duration::from_millis(250) {
            last_lat_poll = Instant::now();
            shared
                .in_lat_us
                .store(latency_us(rec_stream.borrow().get_latency()), Ordering::Relaxed);
            shared.out_lat_us.store(
                latency_us(play_stream.borrow().get_latency()),
                Ordering::Relaxed,
            );
        }
    }

    rec_stream.borrow_mut().set_read_callback(None);
    let _ = rec_stream.borrow_mut().disconnect();
    let _ = play_stream.borrow_mut().disconnect();
    context.disconnect();
    Ok(())
}

// ── TUI ────────────────────────────────────────────────────────────────────────

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    None,
    Threshold,
    Volume,
    Hang,
}

const MAX_VOL_SLIDER_PCT: u32 = 200;

struct TuiApp {
    source: String,
    sink: String,
    slider_area: Rect,
    vol_area: Rect,
    hang_area: Rect,
    floor_label_area: Rect,
    floor_off_area: Rect,
    floor_dim_area: Rect,
    mute_area: Rect,
    dot_area: Rect,
    dragging: DragTarget,
    should_quit: bool,
}

impl TuiApp {
    fn new(source: String, sink: String) -> Self {
        Self {
            source,
            sink,
            slider_area: Rect::default(),
            vol_area: Rect::default(),
            hang_area: Rect::default(),
            floor_label_area: Rect::default(),
            floor_off_area: Rect::default(),
            floor_dim_area: Rect::default(),
            mute_area: Rect::default(),
            dot_area: Rect::default(),
            dragging: DragTarget::None,
            should_quit: false,
        }
    }

    fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
        r.width > 0
            && r.height > 0
            && col >= r.x
            && col < r.x.saturating_add(r.width)
            && row >= r.y
            && row < r.y.saturating_add(r.height)
    }

    fn adjust_threshold(shared: &SharedAudio, coarse: bool, positive: bool) {
        let sign = if positive { 1 } else { -1 };
        let mode = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
        match mode {
            SquelchMode::Purity | SquelchMode::Narrow => {
                // Fine: ±1.0%, Coarse: ±5.0% (stored as x10)
                let step = if coarse { 50 } else { 10 } * sign;
                let cur = shared.purity_thresh_x10.load(Ordering::Relaxed);
                let next = (cur + step).clamp(
                    (MIN_PURITY_THRESHOLD_PCT * 10.0) as i32,
                    (MAX_PURITY_THRESHOLD_PCT * 10.0) as i32,
                );
                shared.purity_thresh_x10.store(next, Ordering::Relaxed);
            }
            SquelchMode::Level => {
                // Fine: ±0.5 dB, Coarse: ±2.0 dB (stored as x10)
                let step = if coarse { 20 } else { 5 } * sign;
                let cur = shared.level_thresh_x10.load(Ordering::Relaxed);
                let next = (cur + step).clamp(
                    (MIN_LEVEL_THRESHOLD_DB * 10.0) as i32,
                    (MAX_LEVEL_THRESHOLD_DB * 10.0) as i32,
                );
                shared.level_thresh_x10.store(next, Ordering::Relaxed);
            }
        }
    }

    fn set_threshold_from_column(&self, col: u16, shared: &SharedAudio) {
        if self.slider_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.slider_area.x)
            .min(self.slider_area.width - 1);
        let frac = rel as f32 / (self.slider_area.width - 1) as f32;
        let mode = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
        match mode {
            SquelchMode::Purity | SquelchMode::Narrow => {
                let pct = (frac * 100.0)
                    .clamp(MIN_PURITY_THRESHOLD_PCT, MAX_PURITY_THRESHOLD_PCT)
                    .round();
                shared
                    .purity_thresh_x10
                    .store((pct * 10.0) as i32, Ordering::Relaxed);
            }
            SquelchMode::Level => {
                let db = MIN_LEVEL_THRESHOLD_DB
                    + frac * (MAX_LEVEL_THRESHOLD_DB - MIN_LEVEL_THRESHOLD_DB);
                let snapped = (db * 2.0).round() * 5.0;
                shared
                    .level_thresh_x10
                    .store(snapped as i32, Ordering::Relaxed);
            }
        }
    }

    fn adjust_pitch(shared: &SharedAudio, delta_hz: i32) {
        let cur = shared.pitch_hz.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_hz).clamp(MIN_CW_PITCH_HZ as i32, MAX_CW_PITCH_HZ as i32) as u32;
        shared.pitch_hz.store(next, Ordering::Relaxed);
    }

    fn adjust_hang(shared: &SharedAudio, delta_ms: i32) {
        let cur = shared.hang_ms.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_ms).clamp(MIN_HANG_MS as i32, MAX_HANG_MS as i32) as u32;
        shared.hang_ms.store(next, Ordering::Relaxed);
    }

    fn set_hang_from_column(&self, col: u16, shared: &SharedAudio) {
        if self.hang_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.hang_area.x)
            .min(self.hang_area.width - 1);
        let frac = rel as f32 / (self.hang_area.width - 1) as f32;
        let ms = MIN_HANG_MS as f32 + frac * (MAX_HANG_MS - MIN_HANG_MS) as f32;
        // Snap to 50 ms steps for clean mouse dragging
        let snapped = ((ms / 50.0).round() as u32 * 50).clamp(MIN_HANG_MS, MAX_HANG_MS);
        shared.hang_ms.store(snapped, Ordering::Relaxed);
    }

    fn adjust_gain(shared: &SharedAudio, delta_x100: i32) {
        let cur = shared.gain_x100.load(Ordering::Relaxed) as i32;
        let next = (cur + delta_x100).clamp(0, 400) as u32;
        shared.gain_x100.store(next, Ordering::Relaxed);
    }

    fn set_volume_from_column(&self, col: u16, shared: &SharedAudio) {
        if self.vol_area.width < 2 {
            return;
        }
        let rel = col
            .saturating_sub(self.vol_area.x)
            .min(self.vol_area.width - 1);
        let frac = rel as f32 / (self.vol_area.width - 1) as f32;
        let pct = frac * MAX_VOL_SLIDER_PCT as f32;
        // Snap to 5% steps for clean mouse dragging
        let snapped = ((pct / 5.0).round() as u32 * 5).min(MAX_VOL_SLIDER_PCT);
        shared.gain_x100.store(snapped, Ordering::Relaxed);
    }

    fn handle_key(&mut self, key: KeyEvent, shared: &SharedAudio) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(
                key.code,
                KeyCode::Char('c') | KeyCode::Char('d') | KeyCode::Char('q')
            )
        {
            self.should_quit = true;
            return;
        }

        if key.modifiers.contains(KeyModifiers::SHIFT) {
            match key.code {
                KeyCode::Left => Self::adjust_pitch(shared, -10),
                KeyCode::Right => Self::adjust_pitch(shared, 10),
                KeyCode::Up => Self::adjust_hang(shared, 100),
                KeyCode::Down => Self::adjust_hang(shared, -100),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Right | KeyCode::Up => Self::adjust_threshold(shared, false, true),
            KeyCode::Left | KeyCode::Down => Self::adjust_threshold(shared, false, false),
            KeyCode::PageUp => Self::adjust_threshold(shared, true, true),
            KeyCode::PageDown => Self::adjust_threshold(shared, true, false),
            KeyCode::Char('[') => Self::adjust_hang(shared, -50),
            KeyCode::Char(']') => Self::adjust_hang(shared, 50),
            KeyCode::Char('+') | KeyCode::Char('=') => Self::adjust_gain(shared, 5),
            KeyCode::Char('-') | KeyCode::Char('_') => Self::adjust_gain(shared, -5),
            KeyCode::Tab => {
                let cur = SquelchMode::from_u8(shared.mode.load(Ordering::Relaxed));
                shared.mode.store(cur.next().to_u8(), Ordering::Relaxed);
            }
            KeyCode::Char(' ') => {
                shared.bypass.fetch_xor(true, Ordering::Relaxed);
                shared.sync_overlay();
            }
            KeyCode::Char('m') => {
                shared.muted.fetch_xor(true, Ordering::Relaxed);
            }
            KeyCode::Char('o') => {
                shared.overlay_enabled.fetch_xor(true, Ordering::Relaxed);
                shared.sync_overlay();
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, shared: &SharedAudio) {
        let in_thresh_y = mouse.row >= self.slider_area.y.saturating_sub(1)
            && mouse.row <= self.slider_area.y.saturating_add(1);
        let in_thresh_x = mouse.column >= self.slider_area.x
            && mouse.column < self.slider_area.x.saturating_add(self.slider_area.width);

        let in_vol_y = mouse.row == self.vol_area.y;
        let in_vol_x = mouse.column >= self.vol_area.x
            && mouse.column < self.vol_area.x.saturating_add(self.vol_area.width);

        let in_hang_y = mouse.row == self.hang_area.y;
        let in_hang_x = mouse.column >= self.hang_area.x
            && mouse.column < self.hang_area.x.saturating_add(self.hang_area.width);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if Self::rect_contains(self.floor_off_area, mouse.column, mouse.row) {
                    shared.soft_dim.store(false, Ordering::Relaxed);
                } else if Self::rect_contains(self.floor_dim_area, mouse.column, mouse.row) {
                    shared.soft_dim.store(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.floor_label_area, mouse.column, mouse.row) {
                    shared.soft_dim.fetch_xor(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.mute_area, mouse.column, mouse.row) {
                    shared.muted.fetch_xor(true, Ordering::Relaxed);
                } else if Self::rect_contains(self.dot_area, mouse.column, mouse.row) {
                    shared.overlay_enabled.fetch_xor(true, Ordering::Relaxed);
                    shared.sync_overlay();
                } else if in_vol_x && in_vol_y {
                    self.dragging = DragTarget::Volume;
                    self.set_volume_from_column(mouse.column, shared);
                } else if in_hang_x && in_hang_y {
                    self.dragging = DragTarget::Hang;
                    self.set_hang_from_column(mouse.column, shared);
                } else if in_thresh_x && in_thresh_y {
                    self.dragging = DragTarget::Threshold;
                    self.set_threshold_from_column(mouse.column, shared);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.dragging {
                DragTarget::Threshold => self.set_threshold_from_column(mouse.column, shared),
                DragTarget::Volume => self.set_volume_from_column(mouse.column, shared),
                DragTarget::Hang => self.set_hang_from_column(mouse.column, shared),
                DragTarget::None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging = DragTarget::None;
            }
            MouseEventKind::ScrollUp => {
                if in_vol_y {
                    Self::adjust_gain(shared, 5);
                } else if in_hang_y {
                    Self::adjust_hang(shared, 50);
                } else {
                    Self::adjust_threshold(shared, false, true);
                }
            }
            MouseEventKind::ScrollDown => {
                if in_vol_y {
                    Self::adjust_gain(shared, -5);
                } else if in_hang_y {
                    Self::adjust_hang(shared, -50);
                } else {
                    Self::adjust_threshold(shared, false, false);
                }
            }
            _ => {}
        }
    }
}

fn draw(f: &mut Frame, app: &mut TuiApp, shared: &SharedAudio) {
    let params = shared.snapshot_params();
    let purity_pct = shared.purity_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let level_db = shared.level_db_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let peak_hz = shared.peak_freq_hz.load(Ordering::Relaxed);
    let gate_gain = shared.gate_gain_x1000.load(Ordering::Relaxed) as f32 / 1000.0;
    let gate_open = shared.gate_open.load(Ordering::Relaxed);
    let threshold_hit = shared.threshold_hit.load(Ordering::Relaxed);
    let overlay_available = shared.overlay.is_some();
    let overlay_enabled = shared.overlay_enabled.load(Ordering::Relaxed);
    let lookahead_ms = shared.lookahead_x10_ms.load(Ordering::Relaxed) as f32 / 10.0;
    let in_lat_ms = shared.in_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
    let out_lat_ms = shared.out_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
    let dropped = shared.dropped_frames.load(Ordering::Relaxed);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(11),
            Constraint::Length(4),
        ])
        .split(f.area());

    let sep = Span::styled(" │ ", Style::default().fg(Color::DarkGray));

    // 1. Header
    let state_span = if params.bypass {
        Span::styled(
            " ● BYPASS ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if gate_open {
        Span::styled(
            " ● OPEN   ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " ○ CLOSED ",
            Style::default()
                .fg(Color::White)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
    };

    let mute_span = if params.mute {
        Span::styled(
            " ✕ MUTED ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " ♪ SOUND ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    };

    let mode_span = Span::styled(
        format!(" Mode: {} ", params.mode.label()),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let pitch_span = Span::styled(
        format!(" Pitch: {:.0}Hz ", params.pitch_hz),
        Style::default().fg(Color::Magenta),
    );
    let hang_span = Span::styled(
        format!(" Hang: {}ms ", params.hang_ms),
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    );
    let vol_pct = (params.output_gain * 100.0).round() as u32;
    let gain_span = Span::styled(
        format!(" Vol: {vol_pct}% "),
        Style::default().fg(if params.mute {
            Color::DarkGray
        } else {
            Color::White
        }),
    );
    let dot_span = if !overlay_available {
        Span::styled(" ○ DOT:N/A ", Style::default().fg(Color::DarkGray))
    } else if !overlay_enabled {
        Span::styled(" ○ DOT:OFF ", Style::default().fg(Color::DarkGray))
    } else if params.bypass {
        Span::styled(" ○ DOT:BYP ", Style::default().fg(Color::DarkGray))
    } else if threshold_hit {
        Span::styled(
            " ● DOT:ON  ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " ○ DOT:ON  ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    };

    // Track clickable badge coordinates on Header row 1.
    let hdr_x = chunks[0].x.saturating_add(1);
    let hdr_y = chunks[0].y.saturating_add(1);
    let mute_x = hdr_x
        .saturating_add(state_span.width() as u16)
        .saturating_add(sep.width() as u16);
    app.mute_area = Rect {
        x: mute_x,
        y: hdr_y,
        width: mute_span.width() as u16,
        height: 1,
    };
    let dot_x = mute_x
        .saturating_add(mute_span.width() as u16)
        .saturating_add(sep.width() as u16);
    app.dot_area = Rect {
        x: dot_x,
        y: hdr_y,
        width: dot_span.width() as u16,
        height: 1,
    };

    let lat_span = Span::styled(
        format!(
            " Latency: in {in_lat_ms:.1}ms + la {lookahead_ms:.1}ms + out {out_lat_ms:.1}ms  dropped: {dropped} "
        ),
        Style::default().fg(Color::Gray),
    );
    let src_span = Span::styled(
        format!(" {} -> {} ", app.source, app.sink),
        Style::default().fg(Color::DarkGray),
    );

    let header = Paragraph::new(vec![
        Line::from(vec![
            state_span,
            sep.clone(),
            mute_span,
            sep.clone(),
            dot_span,
            sep.clone(),
            mode_span,
            sep.clone(),
            pitch_span,
            sep.clone(),
            hang_span,
            sep.clone(),
            gain_span,
        ]),
        Line::from(vec![lat_span, sep, src_span]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" ft710-ctl :: rig-audio (CW Squelch) ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, chunks[0]);

    // 2. Main Squelch Meter + Interactive Slider Panel
    let panel = chunks[1];
    let inner_x = panel.x.saturating_add(1);
    let inner_w = panel.width.saturating_sub(2);

    let (min_val, max_val, cur_val, thresh_val, scale_l, scale_r, val_label, thresh_label) =
        match params.mode {
            SquelchMode::Purity | SquelchMode::Narrow => (
                0.0f32,
                100.0f32,
                purity_pct,
                params.purity_threshold_pct,
                "0% (noise)",
                "100% (pure CW)",
                format!("{purity_pct:5.1}%"),
                format!("Threshold: {:.0}%", params.purity_threshold_pct),
            ),
            SquelchMode::Level => (
                MIN_LEVEL_THRESHOLD_DB,
                MAX_LEVEL_THRESHOLD_DB,
                level_db,
                params.level_threshold_db,
                "-60 dBFS",
                "0 dBFS",
                format!("{level_db:6.1} dBFS"),
                format!("Threshold: {:.1} dBFS", params.level_threshold_db),
            ),
        };

    let bar_width = inner_w.saturating_sub(18).max(10) as usize;
    let val_frac = ((cur_val - min_val) / (max_val - min_val)).clamp(0.0, 1.0);
    let thr_frac = ((thresh_val - min_val) / (max_val - min_val)).clamp(0.0, 1.0);
    let fill_cols = (val_frac * bar_width as f32).round() as usize;
    let thr_col = ((thr_frac * (bar_width.saturating_sub(1)) as f32).round() as usize)
        .min(bar_width.saturating_sub(1));

    app.slider_area = Rect {
        x: inner_x.saturating_add(1),
        y: panel.y.saturating_add(3),
        width: bar_width as u16,
        height: 1,
    };

    let mut meter_spans = Vec::with_capacity(bar_width + 4);
    meter_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..bar_width {
        if i == thr_col {
            meter_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < fill_cols {
            let color = if params.bypass {
                Color::Yellow
            } else if gate_open {
                Color::Green
            } else {
                Color::Cyan
            };
            meter_spans.push(Span::styled("█", Style::default().fg(color)));
        } else {
            meter_spans.push(Span::styled("░", Style::default().fg(Color::DarkGray)));
        }
    }
    meter_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    meter_spans.push(Span::styled(
        val_label,
        Style::default()
            .fg(if gate_open { Color::Green } else { Color::White })
            .add_modifier(Modifier::BOLD),
    ));

    let arrow_pad = " ".repeat(thr_col + 1);
    let pointer_line = Line::from(vec![
        Span::raw(arrow_pad),
        Span::styled(
            format!("▲ {thresh_label}"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);

    let scale_gap = bar_width
        .saturating_add(2)
        .saturating_sub(scale_l.len() + scale_r.len());
    let scale_line = Line::from(Span::styled(
        format!("{scale_l}{}{scale_r}", " ".repeat(scale_gap)),
        Style::default().fg(Color::DarkGray),
    ));

    let sub_bar_w = bar_width.saturating_sub(6).max(10);

    // Interactive Volume slider bar (line index 5 inside panel -> panel.y + 6)
    let vol_frac = (vol_pct as f32 / MAX_VOL_SLIDER_PCT as f32).clamp(0.0, 1.0);
    let vol_col = ((vol_frac * (sub_bar_w.saturating_sub(1)) as f32).round() as usize)
        .min(sub_bar_w.saturating_sub(1));
    let unity_col = (((100.0 / MAX_VOL_SLIDER_PCT as f32) * (sub_bar_w.saturating_sub(1)) as f32)
        .round() as usize)
        .min(sub_bar_w.saturating_sub(1));

    app.vol_area = Rect {
        x: inner_x.saturating_add(7), // after "Vol:  ["
        y: panel.y.saturating_add(6),
        width: sub_bar_w as u16,
        height: 1,
    };

    let mut vol_spans = Vec::with_capacity(sub_bar_w + 6);
    vol_spans.push(Span::styled("Vol:  ", Style::default().fg(Color::Gray)));
    vol_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..sub_bar_w {
        if i == vol_col {
            vol_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(if params.mute {
                        Color::Red
                    } else {
                        Color::Yellow
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < vol_col {
            let fill_color = if params.mute {
                Color::DarkGray
            } else if i > unity_col {
                Color::Yellow
            } else {
                Color::Green
            };
            vol_spans.push(Span::styled("━", Style::default().fg(fill_color)));
        } else if i == unity_col {
            vol_spans.push(Span::styled("│", Style::default().fg(Color::DarkGray)));
        } else {
            vol_spans.push(Span::styled("─", Style::default().fg(Color::DarkGray)));
        }
    }
    vol_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    vol_spans.push(Span::styled(
        format!("{vol_pct:3}%"),
        Style::default()
            .fg(if params.mute {
                Color::DarkGray
            } else if vol_pct > 100 {
                Color::Yellow
            } else {
                Color::Green
            })
            .add_modifier(Modifier::BOLD),
    ));
    if params.mute {
        vol_spans.push(Span::styled(
            " (MUTED)",
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let vol_line = Line::from(vol_spans);

    // Interactive Hang Time slider bar (line index 6 inside panel -> panel.y + 7)
    let hang_bar_w = sub_bar_w;
    let hang_frac =
        ((params.hang_ms - MIN_HANG_MS) as f32 / (MAX_HANG_MS - MIN_HANG_MS) as f32).clamp(0.0, 1.0);
    let hang_col = ((hang_frac * (hang_bar_w.saturating_sub(1)) as f32).round() as usize)
        .min(hang_bar_w.saturating_sub(1));

    app.hang_area = Rect {
        x: inner_x.saturating_add(7), // after "Hang: ["
        y: panel.y.saturating_add(7),
        width: hang_bar_w as u16,
        height: 1,
    };

    let mut hang_spans = Vec::with_capacity(hang_bar_w + 5);
    hang_spans.push(Span::styled("Hang: ", Style::default().fg(Color::Gray)));
    hang_spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    for i in 0..hang_bar_w {
        if i == hang_col {
            hang_spans.push(Span::styled(
                "┃",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if i < hang_col {
            hang_spans.push(Span::styled("━", Style::default().fg(Color::Blue)));
        } else {
            hang_spans.push(Span::styled("─", Style::default().fg(Color::DarkGray)));
        }
    }
    hang_spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
    hang_spans.push(Span::styled(
        format!("{:4} ms", params.hang_ms),
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD),
    ));
    let hang_line = Line::from(hang_spans);

    // Gate meter bar (line index 7 inside panel -> panel.y + 8)
    let gate_fill = (gate_gain.clamp(0.0, 1.0) * sub_bar_w as f32).round() as usize;
    let gate_bar = format!(
        "[{}{}] {:3.0}%",
        "█".repeat(gate_fill),
        "░".repeat(sub_bar_w.saturating_sub(gate_fill)),
        gate_gain * 100.0
    );
    let mut gate_spans = vec![
        Span::styled("Gate: ", Style::default().fg(Color::Gray)),
        Span::styled(
            gate_bar,
            Style::default().fg(if params.mute {
                Color::Red
            } else if gate_gain > 0.5 {
                Color::Green
            } else if gate_gain > 0.01 {
                Color::Yellow
            } else {
                Color::DarkGray
            }),
        ),
    ];
    if params.mute {
        gate_spans.push(Span::styled(
            " (MUTED)",
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let gate_line = Line::from(gate_spans);

    // Clickable Closed-Floor toggle line (line index 8 inside panel -> panel.y + 9)
    let floor_label = Span::styled("Floor:", Style::default().fg(Color::Gray));
    let floor_off_span = if !params.soft_dim {
        Span::styled(
            "[ -∞dB ]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  -∞dB  ", Style::default().fg(Color::DarkGray))
    };
    let floor_gap = Span::raw(" ");
    let floor_dim_span = if params.soft_dim {
        Span::styled(
            "[ -20dB ]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  -20dB  ", Style::default().fg(Color::DarkGray))
    };

    let floor_y = panel.y.saturating_add(9);
    let floor_off_x = inner_x
        .saturating_add(floor_label.width() as u16)
        .saturating_add(1);
    let floor_dim_x = floor_off_x
        .saturating_add(floor_off_span.width() as u16)
        .saturating_add(floor_gap.width() as u16);
    app.floor_label_area = Rect {
        x: inner_x,
        y: floor_y,
        width: floor_label.width() as u16,
        height: 1,
    };
    app.floor_off_area = Rect {
        x: floor_off_x,
        y: floor_y,
        width: floor_off_span.width() as u16,
        height: 1,
    };
    app.floor_dim_area = Rect {
        x: floor_dim_x,
        y: floor_y,
        width: floor_dim_span.width() as u16,
        height: 1,
    };

    let floor_line = Line::from(vec![
        floor_label,
        Span::raw(" "),
        floor_off_span,
        floor_gap,
        floor_dim_span,
        Span::styled("  (click to toggle)", Style::default().fg(Color::DarkGray)),
    ]);

    let stats_line = Line::from(vec![
        Span::styled("CW Purity: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{purity_pct:5.1}%"),
            Style::default()
                .fg(if gate_open { Color::Green } else { Color::Cyan })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("    "),
        Span::styled("Peak Bin: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{peak_hz:4} Hz"),
            Style::default().fg(Color::Magenta),
        ),
        Span::raw("    "),
        Span::styled("Input Level: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{level_db:6.1} dBFS"),
            Style::default().fg(Color::White),
        ),
    ]);

    let border_color = if params.bypass {
        Color::Yellow
    } else if gate_open {
        Color::Green
    } else {
        Color::Cyan
    };

    let body = Paragraph::new(vec![
        stats_line,
        scale_line,
        Line::from(meter_spans),
        pointer_line,
        Line::raw(""),
        vol_line,
        hang_line,
        gate_line,
        floor_line,
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" CW Tone Purity & Squelch Threshold (←/→ or drag sliders) ")
            .border_style(Style::default().fg(border_color)),
    );
    f.render_widget(body, panel);

    // 3. Controls footer
    let controls = Paragraph::new(vec![
        Line::from(Span::styled(
            " ←/→ or ↑/↓: Threshold (±1%) │ PgUp/Dn: ±5% │ Shift+↑/↓: Hang (±100ms) │ [/]: Hang (±50ms) │ Mouse: Drag/Click",
            Style::default().fg(Color::Gray),
        )),
        Line::from(Span::styled(
            " Shift+←/→: Pitch (±10 Hz) │ Tab: Mode │ Space: Bypass │ m: Mute │ o: Dot │ +/-: Vol (±5%) │ q: Quit",
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Controls ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(controls, chunks[2]);
}

fn run_headless(cli: &Cli, shared: &Arc<SharedAudio>) {
    let sink_label = cli.sink.as_deref().unwrap_or("<default>");
    let quantum_ms = cli.frames as f64 / cli.rate as f64 * 1000.0;
    println!(
        "rig-audio (headless): {} -> {} ({} Hz mono f32, quantum {} frames / {:.2} ms, pitch {:.0} Hz)",
        cli.source, sink_label, cli.rate, cli.frames, quantum_ms, cli.pitch
    );

    {
        let running = Arc::clone(shared);
        let _ = ctrlc::set_handler(move || {
            running.running.store(false, Ordering::SeqCst);
        });
    }

    let mut last_stats = Instant::now();
    while shared.running.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
        if cli.verbose && last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            let in_ms = shared.in_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
            let out_ms = shared.out_lat_us.load(Ordering::Relaxed) as f32 / 1000.0;
            let purity = shared.purity_x10.load(Ordering::Relaxed) as f32 / 10.0;
            let level = shared.level_db_x10.load(Ordering::Relaxed) as f32 / 10.0;
            let peak = shared.peak_freq_hz.load(Ordering::Relaxed);
            let open = if shared.gate_open.load(Ordering::Relaxed) {
                "OPEN"
            } else {
                "MUTED"
            };
            let dropped = shared.dropped_frames.load(Ordering::Relaxed);
            eprintln!(
                "[rig-audio] {open:5} in={in_ms:.2}ms out={out_ms:.2}ms purity={purity:5.1}% peak={peak}Hz level={level:6.1}dB dropped={dropped}"
            );
        }
    }
}

fn run_tui(cli: &Cli, shared: &Arc<SharedAudio>) -> io::Result<()> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        default_hook(info);
    }));

    let sink_label = cli.sink.clone().unwrap_or_else(|| "<default>".to_string());
    let mut app = TuiApp::new(cli.source.clone(), sink_label);
    let mut guard = TerminalGuard::new()?;

    while !app.should_quit && shared.running.load(Ordering::Relaxed) {
        guard.terminal.draw(|f| draw(f, &mut app, shared))?;

        if event::poll(Duration::from_millis(25))? {
            match event::read()? {
                Event::Key(key) => app.handle_key(key, shared),
                Event::Mouse(mouse) => app.handle_mouse(mouse, shared),
                _ => {}
            }
        }
    }

    shared.running.store(false, Ordering::SeqCst);
    Ok(())
}

fn main() {
    let cli = Cli::parse();

    if cli.frames < 16 || cli.frames > 4096 {
        eprintln!("--frames {} out of range (16..=4096)", cli.frames);
        std::process::exit(1);
    }
    if cli.dot_size < MIN_DOT_SIZE_PX || cli.dot_size > MAX_DOT_SIZE_PX {
        eprintln!(
            "--dot-size {} out of range ({MIN_DOT_SIZE_PX}..={MAX_DOT_SIZE_PX})",
            cli.dot_size
        );
        std::process::exit(1);
    }
    if cli.dot_margin < MIN_DOT_MARGIN_PX || cli.dot_margin > MAX_DOT_MARGIN_PX {
        eprintln!(
            "--dot-margin {} out of range ({MIN_DOT_MARGIN_PX}..={MAX_DOT_MARGIN_PX})",
            cli.dot_margin
        );
        std::process::exit(1);
    }

    let mode = match cli.mode.to_ascii_lowercase().as_str() {
        "purity" => SquelchMode::Purity,
        "narrow" => SquelchMode::Narrow,
        "level" => SquelchMode::Level,
        other => {
            eprintln!("unknown --mode {other} (expected purity, narrow, or level)");
            std::process::exit(1);
        }
    };

    let overlay = match OverlayDot::spawn(cli.dot_size, cli.dot_margin) {
        Ok(ov) => Some(ov),
        Err(e) => {
            if cli.headless || cli.verbose {
                eprintln!("rig-audio: Wayland overlay disabled ({e})");
            }
            None
        }
    };

    let shared = Arc::new(SharedAudio::from_cli(&cli, mode, overlay));
    let (ready_tx, ready_rx) = mpsc::channel();

    let audio_handle = {
        let source = cli.source.clone();
        let sink = cli.sink.clone();
        let rate = cli.rate;
        let frames = cli.frames;
        let shared = Arc::clone(&shared);
        thread::spawn(move || run_audio_loop(source, sink, rate, frames, shared, ready_tx))
    };

    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("rig-audio error: {e}");
            shared.running.store(false, Ordering::SeqCst);
            let _ = audio_handle.join();
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!("rig-audio error: audio thread exited unexpectedly");
            std::process::exit(1);
        }
    }

    if cli.headless {
        run_headless(&cli, &shared);
    } else if let Err(e) = run_tui(&cli, &shared) {
        eprintln!("rig-audio TUI error: {e}");
    }

    shared.running.store(false, Ordering::SeqCst);
    if let Some(ref ov) = shared.overlay {
        ov.set_visible(false);
    }
    let _ = audio_handle.join();
    drop(shared);
}
