//! Ultra-low-latency PipeWire / PulseAudio FT-710 RX audio bridge with CW Squelch DSP.
//!
//! Runs on a dedicated background thread and exchanges controls/telemetry with the UI via
//! lock-free atomics (`SharedRxAudio`). Each processed audio block directly updates:
//! - the Wayland top-right red dot (`OverlayDot`, gated by `overlay_enabled && !bypass && hit`)
//! - the Pico hardware PWM CW signal LED (`PicoOutputControl`, gated by `!bypass && hit`,
//!   independent of the on-screen overlay toggle `o`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libpulse_binding as pulse;
use pulse::context::{Context, FlagSet as ContextFlagSet, State as ContextState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::Mainloop;
use pulse::proplist::Proplist;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet as StreamFlagSet, PeekResult, SeekMode, State as StreamState, Stream};
use pulse::time::MicroSeconds;

use crate::overlay::OverlayDot;
use crate::paddle::PicoOutputControl;
use crate::rx_log::RxEventLogger;
use crate::squelch::{
    CwSquelch, SquelchMode, SquelchParams, ThresholdEdge, DEFAULT_CW_PITCH_HZ, DEFAULT_HANG_MS,
    DEFAULT_LEVEL_THRESHOLD_DB, DEFAULT_PURITY_THRESHOLD_PCT, MAX_CW_PITCH_HZ, MAX_HANG_MS,
    MAX_LEVEL_THRESHOLD_DB, MAX_PURITY_THRESHOLD_PCT, MIN_CW_PITCH_HZ, MIN_HANG_MS,
    MIN_LEVEL_THRESHOLD_DB, MIN_PURITY_THRESHOLD_PCT,
};

pub const DEFAULT_RX_SOURCE: &str =
    "alsa_input.usb-C-Media_Electronics_Inc._USB_Audio_Device-00.mono-fallback";

pub const MAX_VOL_SLIDER_PCT: u32 = 200;

/// Startup configuration for [`RxAudioHandle::spawn`].
#[derive(Debug, Clone)]
pub struct RxAudioConfig {
    pub source: String,
    pub sink: Option<String>,
    pub rate: u32,
    pub frames: u32,
    pub mode: SquelchMode,
    pub pitch_hz: f32,
    pub threshold: Option<f32>,
    pub hang_ms: u32,
    pub bypass: bool,
    pub mute: bool,
    pub overlay_enabled: bool,
    pub volume_pct: u32,
}

impl Default for RxAudioConfig {
    fn default() -> Self {
        Self {
            source: DEFAULT_RX_SOURCE.to_string(),
            sink: None,
            rate: 48_000,
            frames: 128,
            mode: SquelchMode::Purity,
            pitch_hz: DEFAULT_CW_PITCH_HZ,
            threshold: None,
            hang_ms: DEFAULT_HANG_MS,
            bypass: false,
            mute: false,
            overlay_enabled: true,
            volume_pct: 100,
        }
    }
}

/// Lock-free shared control & telemetry between the PipeWire audio thread and the UI.
pub struct SharedRxAudio {
    // Controls (UI -> Audio)
    pub mode: AtomicU8,
    pub pitch_hz: AtomicU32,
    pub purity_thresh_x10: AtomicI32,
    pub level_thresh_x10: AtomicI32,
    pub hang_ms: AtomicU32,
    pub bypass: AtomicBool,
    pub muted: AtomicBool,
    pub soft_dim: AtomicBool,
    pub overlay_enabled: AtomicBool,
    pub gain_x100: AtomicU32,
    pub running: AtomicBool,

    // Telemetry (Audio -> UI)
    pub purity_x10: AtomicU32,
    pub level_db_x10: AtomicI32,
    pub peak_freq_hz: AtomicU32,
    pub gate_gain_x1000: AtomicU32,
    pub gate_open: AtomicBool,
    pub threshold_hit: AtomicBool,
    pub lookahead_x10_ms: AtomicU32,
    pub in_lat_us: AtomicU32,
    pub out_lat_us: AtomicU32,
    pub dropped_frames: AtomicU64,

    // Indicators driven directly from the audio callback
    overlay: Option<OverlayDot>,
    pico_output: Option<PicoOutputControl>,
}

impl SharedRxAudio {
    pub fn from_config(
        cfg: &RxAudioConfig,
        overlay: Option<OverlayDot>,
        pico_output: Option<PicoOutputControl>,
    ) -> Self {
        let purity_th = match (cfg.mode, cfg.threshold) {
            (SquelchMode::Purity | SquelchMode::Narrow, Some(t)) => {
                t.clamp(MIN_PURITY_THRESHOLD_PCT, MAX_PURITY_THRESHOLD_PCT)
            }
            _ => DEFAULT_PURITY_THRESHOLD_PCT,
        };
        let level_th = match (cfg.mode, cfg.threshold) {
            (SquelchMode::Level, Some(t)) => {
                t.clamp(MIN_LEVEL_THRESHOLD_DB, MAX_LEVEL_THRESHOLD_DB)
            }
            _ => DEFAULT_LEVEL_THRESHOLD_DB,
        };

        Self {
            mode: AtomicU8::new(cfg.mode.to_u8()),
            pitch_hz: AtomicU32::new(
                cfg.pitch_hz.clamp(MIN_CW_PITCH_HZ, MAX_CW_PITCH_HZ).round() as u32,
            ),
            purity_thresh_x10: AtomicI32::new((purity_th * 10.0).round() as i32),
            level_thresh_x10: AtomicI32::new((level_th * 10.0).round() as i32),
            hang_ms: AtomicU32::new(cfg.hang_ms.clamp(MIN_HANG_MS, MAX_HANG_MS)),
            bypass: AtomicBool::new(cfg.bypass),
            muted: AtomicBool::new(cfg.mute),
            soft_dim: AtomicBool::new(false),
            overlay_enabled: AtomicBool::new(cfg.overlay_enabled),
            gain_x100: AtomicU32::new(cfg.volume_pct.min(400)),
            running: AtomicBool::new(true),

            purity_x10: AtomicU32::new(0),
            level_db_x10: AtomicI32::new(-900),
            peak_freq_hz: AtomicU32::new(cfg.pitch_hz.round() as u32),
            gate_gain_x1000: AtomicU32::new(0),
            gate_open: AtomicBool::new(false),
            threshold_hit: AtomicBool::new(false),
            lookahead_x10_ms: AtomicU32::new(0),
            in_lat_us: AtomicU32::new(0),
            out_lat_us: AtomicU32::new(0),
            dropped_frames: AtomicU64::new(0),

            overlay,
            pico_output,
        }
    }

    pub fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    pub fn snapshot_params(&self) -> SquelchParams {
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

    /// Synchronize both the Wayland red dot and the Pico PWM CW signal LED with current state.
    #[inline]
    pub fn sync_indicators(&self) {
        let bypass = self.bypass.load(Ordering::Relaxed);
        let hit = self.threshold_hit.load(Ordering::Relaxed);
        self.update_indicators(bypass, hit);
    }

    #[inline]
    fn update_indicators(&self, bypass: bool, threshold_hit: bool) {
        let active = !bypass && threshold_hit;
        if let Some(ref ov) = self.overlay {
            ov.set_visible(active && self.overlay_enabled.load(Ordering::Relaxed));
        }
        // Hardware Pico LED is controlled independently of the on-screen overlay toggle (`o`).
        if let Some(ref po) = self.pico_output {
            po.set_signal_led(active);
        }
    }

    pub fn clear_indicators(&self) {
        if let Some(ref ov) = self.overlay {
            ov.set_visible(false);
        }
        if let Some(ref po) = self.pico_output {
            po.set_signal_led(false);
        }
    }
}

/// Running PipeWire RX audio pass-through handle. Dropping stops the thread cleanly.
pub struct RxAudioHandle {
    shared: Arc<SharedRxAudio>,
    thread: Option<JoinHandle<()>>,
}

impl RxAudioHandle {
    pub fn spawn(
        cfg: RxAudioConfig,
        overlay: Option<OverlayDot>,
        pico_output: Option<PicoOutputControl>,
        logger: Option<RxEventLogger>,
    ) -> Result<Self, String> {
        let shared = Arc::new(SharedRxAudio::from_config(&cfg, overlay, pico_output));
        let (ready_tx, ready_rx) = mpsc::channel();

        let shared_bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("cw-tui-rx-audio".into())
            .spawn(move || {
                run_audio_loop(
                    cfg.source,
                    cfg.sink,
                    cfg.rate,
                    cfg.frames,
                    shared_bg,
                    logger,
                    ready_tx,
                );
            })
            .map_err(|e| format!("failed to spawn RX audio thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shared,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                shared.running.store(false, Ordering::SeqCst);
                shared.clear_indicators();
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                shared.running.store(false, Ordering::SeqCst);
                shared.clear_indicators();
                let _ = handle.join();
                Err("RX audio thread exited unexpectedly".into())
            }
        }
    }

    pub fn shared(&self) -> &Arc<SharedRxAudio> {
        &self.shared
    }

    pub fn stop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.clear_indicators();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RxAudioHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

// ── PipeWire / PulseAudio low-latency bridge ───────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
struct LoggedParamKey {
    mode: u8,
    pitch_hz: u32,
    thresh_x10: i32,
    bypass: bool,
}

impl LoggedParamKey {
    fn from_params(p: &SquelchParams) -> Self {
        let thresh = match p.mode {
            SquelchMode::Purity | SquelchMode::Narrow => p.purity_threshold_pct,
            SquelchMode::Level => p.level_threshold_db,
        };
        Self {
            mode: p.mode.to_u8(),
            pitch_hz: p.pitch_hz.round() as u32,
            thresh_x10: (thresh * 10.0).round() as i32,
            bypass: p.bypass,
        }
    }
}

struct BridgeState {
    play: Rc<RefCell<Stream>>,
    squelch: CwSquelch,
    shared: Arc<SharedRxAudio>,
    logger: Option<RxEventLogger>,
    last_param_key: LoggedParamKey,
    edges: Vec<ThresholdEdge>,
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
    shared: Arc<SharedRxAudio>,
    logger: Option<RxEventLogger>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    if run_audio_inner(
        &source,
        sink.as_deref(),
        rate,
        frames,
        &shared,
        logger,
        ready_tx,
    )
    .is_err()
    {
        shared.running.store(false, Ordering::SeqCst);
        shared.clear_indicators();
    }
}

fn run_audio_inner(
    source: &str,
    sink: Option<&str>,
    rate: u32,
    frames: u32,
    shared: &Arc<SharedRxAudio>,
    logger: Option<RxEventLogger>,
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
            "ft710-ctl cw-tui",
        )
        .map_err(|()| "failed to set application name")?;

    let mut mainloop = Mainloop::new().ok_or("failed to create PulseAudio mainloop")?;
    let mut context = Context::new_with_proplist(&mainloop, "cw-tui-rx", &proplist)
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
        Stream::new(&mut context, "cw-tui-rx-out", &spec, None)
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
    if let Err(e) =
        play_res.and_then(|()| wait_stream_ready(&mut mainloop, &play_stream, "playback"))
    {
        let _ = ready_tx.send(Err(e.clone()));
        return Err(e);
    }

    // 2. Capture stream
    let rec_stream = Rc::new(RefCell::new(
        Stream::new(&mut context, "cw-tui-rx-in", &spec, None)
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

    let init_params = shared.snapshot_params();
    let bridge = Rc::new(RefCell::new(BridgeState {
        play: Rc::clone(&play_stream),
        squelch,
        shared: Arc::clone(shared),
        logger,
        last_param_key: LoggedParamKey::from_params(&init_params),
        edges: Vec::with_capacity(16),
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
                                ref logger,
                                ref mut last_param_key,
                                ref mut edges,
                                ref mut samples,
                                ref mut out_bytes,
                            } = *st;

                            let params = shared.snapshot_params();
                            if let Some(ref log) = logger {
                                let key = LoggedParamKey::from_params(&params);
                                if key != *last_param_key {
                                    *last_param_key = key;
                                    log.log_params(squelch.sample_cursor(), params);
                                }
                            }
                            edges.clear();
                            let meters = if logger.is_some() {
                                squelch.process_with_edges(samples, &params, Some(edges))
                            } else {
                                squelch.process(samples, &params)
                            };
                            if let Some(ref log) = logger {
                                for &edge in edges.iter() {
                                    log.log_edge(edge);
                                }
                            }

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
                            shared.update_indicators(params.bypass, meters.threshold_hit);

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
