//! Lock-free, low-latency multi-style CW sidetone synthesizer using `cpal`.

use std::f32::consts::{PI, TAU};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, Stream, StreamConfig, SupportedStreamConfig};

pub const DEFAULT_TONE_HZ: u32 = 700;
pub const DEFAULT_VOLUME: f32 = 0.4;
const VOL_SMOOTH_MS: f32 = 10.0;

/// Selectable CW sidetone synthesis styles (cycled with `Tab` / `Shift+Tab` in `cw-tui`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SidetoneStyle {
    /// Clean pure sine wave with smooth raised-cosine edges.
    Pure = 0,
    /// Snappy modern transceiver tone (1.2 ms raised-cosine + subtle 2nd harmonic).
    Crisp = 1,
    /// Vintage tube rig warmth (gentle even harmonics + 4 ms smooth edges).
    Warm = 2,
    /// Passive piezo buzzer feel (filtered odd-harmonic square + snappy 1.2 ms edges).
    Buzzer = 3,
    /// Classic NES / GameBoy 25% duty anti-aliased pulse wave.
    EightBit = 4,
    /// Retro arcade 12.5% narrow pulse with subtle shimmer.
    Chiptune = 5,
    /// Drawbar organ harmonic stack (1x + 2x + 3x + 4x).
    Organ = 6,
    /// Crisp FM bell ping at onset settling into a clean carrier.
    Bell = 7,
    /// Marimba / plucked mallet attack with gentle sustain.
    Pluck = 8,
    /// Vintage relay / sounder click transient on key-down & key-up + clean sine.
    Clicky = 9,
    /// 1912 Marconi spark-gap transmitter (100 Hz AC hum modulation + spark rasp).
    Spark = 10,
    /// Submarine sonar ping with subtle pitch settle and airy ~45 ms decay tail.
    Submarine = 11,
    /// Soft breathy flute with gentle 5 ms attack and light air noise.
    Flute = 12,
    /// Sci-fi pulse laser with fast 12 ms downward pitch chirp on onset.
    Laser = 13,
}

impl SidetoneStyle {
    pub const ALL: [Self; 14] = [
        Self::Pure,
        Self::Crisp,
        Self::Warm,
        Self::Buzzer,
        Self::EightBit,
        Self::Chiptune,
        Self::Organ,
        Self::Bell,
        Self::Pluck,
        Self::Clicky,
        Self::Spark,
        Self::Submarine,
        Self::Flute,
        Self::Laser,
    ];

    pub fn from_u8(v: u8) -> Self {
        Self::ALL
            .get(v as usize)
            .copied()
            .unwrap_or(Self::Pure)
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn next(self) -> Self {
        let idx = (self as usize + 1) % Self::ALL.len();
        Self::ALL[idx]
    }

    pub fn prev(self) -> Self {
        let idx = (self as usize + Self::ALL.len() - 1) % Self::ALL.len();
        Self::ALL[idx]
    }

    /// Parse a CLI name (case-insensitive, supports common aliases).
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "pure" | "sine" => Some(Self::Pure),
            "crisp" | "rig" | "sharp" => Some(Self::Crisp),
            "warm" | "tube" | "vintage" => Some(Self::Warm),
            "buzzer" | "piezo" | "pico" => Some(Self::Buzzer),
            "8bit" | "8-bit" | "nes" | "pulse" => Some(Self::EightBit),
            "chiptune" | "chip" | "arcade" => Some(Self::Chiptune),
            "organ" | "hammond" => Some(Self::Organ),
            "bell" | "fm" | "chime" => Some(Self::Bell),
            "pluck" | "marimba" | "wood" => Some(Self::Pluck),
            "clicky" | "relay" | "sounder" => Some(Self::Clicky),
            "spark" | "marconi" => Some(Self::Spark),
            "submarine" | "sonar" | "ping" => Some(Self::Submarine),
            "flute" | "airy" => Some(Self::Flute),
            "laser" | "scifi" | "zap" => Some(Self::Laser),
            _ => None,
        }
    }

    /// Short badge label for the TUI header.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pure => "Pure",
            Self::Crisp => "Crisp",
            Self::Warm => "Warm",
            Self::Buzzer => "Buzzer",
            Self::EightBit => "8-Bit",
            Self::Chiptune => "Chip",
            Self::Organ => "Organ",
            Self::Bell => "Bell",
            Self::Pluck => "Pluck",
            Self::Clicky => "Clicky",
            Self::Spark => "Spark",
            Self::Submarine => "Sonar",
            Self::Flute => "Flute",
            Self::Laser => "Laser",
        }
    }

    /// Brief description shown in the footer notice on switch.
    pub fn description(self) -> &'static str {
        match self {
            Self::Pure => "clean pure sine",
            Self::Crisp => "snappy rig tone (1.2ms)",
            Self::Warm => "vintage tube warmth",
            Self::Buzzer => "passive piezo buzzer",
            Self::EightBit => "NES 25% pulse wave",
            Self::Chiptune => "retro arcade 12.5% pulse",
            Self::Organ => "drawbar organ harmonics",
            Self::Bell => "crisp FM bell ping",
            Self::Pluck => "marimba mallet pluck",
            Self::Clicky => "mechanical relay + sine",
            Self::Spark => "1912 spark-gap transmitter",
            Self::Submarine => "submarine sonar ping",
            Self::Flute => "soft breathy flute",
            Self::Laser => "sci-fi pitch-chirp laser",
        }
    }

    fn ramp_ms(self) -> (f32, f32) {
        // (attack_ms, release_ms)
        match self {
            Self::Pure => (2.0, 2.0),
            Self::Crisp => (1.2, 1.2),
            Self::Warm => (4.0, 4.5),
            Self::Buzzer => (1.2, 1.2),
            Self::EightBit => (1.2, 1.2),
            Self::Chiptune => (1.3, 1.3),
            Self::Organ => (2.5, 3.0),
            Self::Bell => (0.8, 6.0),
            Self::Pluck => (0.8, 3.5),
            Self::Clicky => (1.5, 1.8),
            Self::Spark => (1.0, 1.5),
            Self::Submarine => (2.0, 45.0),
            Self::Flute => (5.0, 5.5),
            Self::Laser => (1.0, 2.0),
        }
    }
}

/// Lock-free handle shared between the audio callback, paddle thread, TCP reader, and TUI.
#[derive(Clone)]
pub struct SidetoneControl {
    paddle_key: Arc<AtomicBool>,
    local_key: Arc<AtomicBool>,
    server_key: Arc<AtomicBool>,
    /// When false (practice / beep-only mode), ignore `server_key` and sound only local keys.
    tx_enabled: Arc<AtomicBool>,
    /// True while the local paddle owns TX (`\key 1/0`); suppresses echoed `!key` from `server`
    /// so TCP round-trip delay cannot stretch/weight paddle elements.
    paddle_owns: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    freq_hz: Arc<AtomicU32>,
    /// Sidetone volume in percent (`0..=100`).
    volume_pct: Arc<AtomicU32>,
    /// Synthesis style index (`SidetoneStyle as u8`).
    style: Arc<AtomicU8>,
}

impl SidetoneControl {
    pub fn new(freq_hz: u32, muted: bool) -> Self {
        Self {
            paddle_key: Arc::new(AtomicBool::new(false)),
            local_key: Arc::new(AtomicBool::new(false)),
            server_key: Arc::new(AtomicBool::new(false)),
            tx_enabled: Arc::new(AtomicBool::new(true)),
            paddle_owns: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(muted)),
            freq_hz: Arc::new(AtomicU32::new(freq_hz.clamp(200, 2000))),
            volume_pct: Arc::new(AtomicU32::new((DEFAULT_VOLUME * 100.0).round() as u32)),
            style: Arc::new(AtomicU8::new(SidetoneStyle::Pure.to_u8())),
        }
    }

    pub fn set_paddle_key(&self, down: bool) {
        if down {
            self.paddle_owns.store(true, Ordering::Relaxed);
        }
        self.paddle_key.store(down, Ordering::Relaxed);
    }

    pub fn set_local_key(&self, down: bool) {
        self.local_key.store(down, Ordering::Relaxed);
    }

    pub fn set_tx_enabled(&self, enabled: bool) {
        self.tx_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn release_paddle_ownership(&self) {
        self.paddle_owns.store(false, Ordering::Relaxed);
    }

    pub fn set_server_key(&self, down: bool) {
        self.server_key.store(down, Ordering::Relaxed);
    }

    pub fn is_key_down(&self) -> bool {
        if !self.tx_enabled.load(Ordering::Relaxed) {
            self.paddle_key.load(Ordering::Relaxed) || self.local_key.load(Ordering::Relaxed)
        } else if self.paddle_owns.load(Ordering::Relaxed) {
            self.paddle_key.load(Ordering::Relaxed)
        } else {
            self.paddle_key.load(Ordering::Relaxed) || self.server_key.load(Ordering::Relaxed)
        }
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn toggle_mute(&self) -> bool {
        let prev = self.muted.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn freq_hz(&self) -> u32 {
        self.freq_hz.load(Ordering::Relaxed)
    }

    pub fn volume_pct(&self) -> u32 {
        self.volume_pct.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, volume: f32) {
        let pct = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
        self.volume_pct.store(pct, Ordering::Relaxed);
    }

    pub fn adjust_volume_pct(&self, delta: i32) -> u32 {
        let cur = self.volume_pct.load(Ordering::Relaxed) as i32;
        let next = (cur + delta).clamp(0, 100) as u32;
        self.volume_pct.store(next, Ordering::Relaxed);
        next
    }

    pub fn style(&self) -> SidetoneStyle {
        SidetoneStyle::from_u8(self.style.load(Ordering::Relaxed))
    }

    pub fn set_style(&self, style: SidetoneStyle) {
        self.style.store(style.to_u8(), Ordering::Relaxed);
    }

    pub fn next_style(&self) -> SidetoneStyle {
        let next = self.style().next();
        self.set_style(next);
        next
    }

    pub fn prev_style(&self) -> SidetoneStyle {
        let prev = self.style().prev();
        self.set_style(prev);
        prev
    }

    fn volume(&self) -> f32 {
        self.volume_pct.load(Ordering::Relaxed) as f32 / 100.0
    }

    fn should_sound(&self) -> bool {
        !self.muted.load(Ordering::Relaxed) && self.is_key_down()
    }
}

/// Active audio output stream. Dropping this stops the sidetone cleanly.
pub struct Sidetone {
    _stream: Stream,
}

impl Sidetone {
    /// Start a low-latency sidetone stream on the system's default output device.
    pub fn start(control: SidetoneControl, volume: f32) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no audio output device found".to_string())?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("failed to query audio config: {e}"))?;

        let sample_format = supported.sample_format();
        let config = pick_low_latency_config(&supported);
        control.set_volume(volume);

        let stream = build_stream(&device, &config, sample_format, control.clone()).or_else(|_| {
            // Fall back to default buffer size if the driver rejects a fixed 128-frame buffer.
            let fallback: StreamConfig = supported.into();
            build_stream(&device, &fallback, sample_format, control)
        })?;

        stream
            .play()
            .map_err(|e| format!("failed to start audio stream: {e}"))?;

        Ok(Self { _stream: stream })
    }
}

fn pick_low_latency_config(supported: &SupportedStreamConfig) -> StreamConfig {
    let mut cfg: StreamConfig = supported.clone().into();
    cfg.buffer_size = BufferSize::Fixed(128);
    cfg
}

/// PolyBLEP anti-aliasing correction for discontinuities in pulse/square waveforms.
#[inline(always)]
fn poly_blep(t: f32, dt: f32) -> f32 {
    if t < dt {
        let x = t / dt;
        x + x - x * x - 1.0
    } else if t > 1.0 - dt {
        let x = (t - 1.0) / dt;
        x * x + x + x + 1.0
    } else {
        0.0
    }
}

/// Band-limited pulse wave with duty cycle `duty` (`0.0..1.0`) at normalized phase `t` (`0.0..1.0`).
#[inline(always)]
fn blep_pulse(t: f32, dt: f32, duty: f32) -> f32 {
    let mut y = if t < duty { 1.0 } else { -1.0 };
    y += poly_blep(t, dt);
    let mut t2 = t - duty;
    if t2 < 0.0 {
        t2 += 1.0;
    }
    y -= poly_blep(t2, dt);
    // Remove DC offset for asymmetric duty cycles
    y - (2.0 * duty - 1.0)
}

struct ToneState {
    /// Normalized main oscillator phase in `[0.0, 1.0)`.
    phase: f32,
    /// Secondary modulator / LFO / hum phase in `[0.0, 1.0)`.
    mod_phase: f32,
    /// Linear envelope progress in `[0.0, 1.0]`, shaped via raised-cosine on output.
    env: f32,
    vol: f32,
    vol_alpha: f32,
    sample_rate: f32,
    inv_sr: f32,
    prev_sound: bool,
    /// Elapsed seconds since the most recent key-on edge (for onset transients).
    on_time_s: f32,
    /// Short mechanical click transient amplitude (`Clicky` style).
    click_env: f32,
    /// Fast xorshift32 PRNG state for breath/click/spark noise.
    rng: u32,
    /// One-pole low-pass filter state for colored noise / buzzer / spark shaping.
    lp_state: f32,
    /// Secondary high-pass / band-pass state for click & spark filtering.
    hp_state: f32,
    control: SidetoneControl,
}

impl ToneState {
    fn new(sample_rate: u32, control: SidetoneControl) -> Self {
        let sr = sample_rate.max(8000) as f32;
        let vol_alpha = 1.0 - (-1.0 / (sr * (VOL_SMOOTH_MS / 1000.0))).exp();
        let init_vol = control.volume();
        Self {
            phase: 0.0,
            mod_phase: 0.0,
            env: 0.0,
            vol: init_vol,
            vol_alpha,
            sample_rate: sr,
            inv_sr: 1.0 / sr,
            prev_sound: false,
            on_time_s: 0.0,
            click_env: 0.0,
            rng: 0x1234_5678,
            lp_state: 0.0,
            hp_state: 0.0,
            control,
        }
    }

    #[inline(always)]
    fn next_noise(&mut self) -> f32 {
        // Xorshift32 -> uniform [-1.0, 1.0]
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (x as i32 as f32) * (1.0 / i32::MAX as f32)
    }

    #[inline(always)]
    fn next_sample(&mut self) -> f32 {
        let target_vol = self.control.volume();
        self.vol += self.vol_alpha * (target_vol - self.vol);

        let style = self.control.style();
        let sound = self.control.should_sound();

        // Detect key-on / key-off edges for onset transients & mechanical relay clicks.
        if sound && !self.prev_sound {
            self.on_time_s = 0.0;
            if style == SidetoneStyle::Clicky {
                self.click_env = 1.0;
            }
        } else if !sound && self.prev_sound && style == SidetoneStyle::Clicky {
            self.click_env = 0.7;
        }
        self.prev_sound = sound;

        let (attack_ms, release_ms) = style.ramp_ms();
        if sound {
            let step = 1.0 / (self.sample_rate * (attack_ms / 1000.0)).max(1.0);
            self.env = (self.env + step).min(1.0);
            self.on_time_s += self.inv_sr;
        } else {
            let step = 1.0 / (self.sample_rate * (release_ms / 1000.0)).max(1.0);
            self.env = (self.env - step).max(0.0);
        }

        // Decay mechanical click transient (time constant ~1.2 ms).
        let click_active = self.click_env > 1e-4;
        if click_active {
            self.click_env *= 1.0 - (self.inv_sr / 0.0012).min(0.95);
        } else {
            self.click_env = 0.0;
        }

        if self.env == 0.0 && !click_active {
            self.phase = 0.0;
            self.mod_phase = 0.0;
            self.lp_state = 0.0;
            self.hp_state = 0.0;
            return 0.0;
        }

        // Raised-cosine envelope shaping for click-free edges.
        let shaped_env = 0.5 * (1.0 - (PI * self.env).cos());

        let base_freq = self.control.freq_hz() as f32;
        let inst_freq = match style {
            SidetoneStyle::Laser => {
                // Fast downward chirp from 2.4x pitch to 1.0x over ~12 ms.
                base_freq * (1.0 + 1.4 * (-self.on_time_s / 0.0045).exp())
            }
            SidetoneStyle::Submarine => {
                // Subtle +1.8% sonar ping settle over ~15 ms.
                base_freq * (1.0 + 0.018 * (-self.on_time_s / 0.015).exp())
            }
            SidetoneStyle::Chiptune => {
                // Crisp subtle chip vibrato (~18 Hz, ±0.45%).
                let vib = (self.mod_phase * TAU).sin();
                base_freq * (1.0 + 0.0045 * vib)
            }
            _ => base_freq,
        };

        let dt = (inst_freq * self.inv_sr).clamp(1e-5, 0.45);
        let p = self.phase;
        let rad = p * TAU;

        let mod_rate = match style {
            SidetoneStyle::Chiptune => 18.0,
            SidetoneStyle::Spark => 100.0, // classic 50 Hz full-wave rectified / 100 Hz spark buzz
            SidetoneStyle::Bell => base_freq * 2.756, // inharmonic bell ratio
            _ => 0.0,
        };
        if mod_rate > 0.0 {
            self.mod_phase = (self.mod_phase + mod_rate * self.inv_sr).fract();
        }

        // Synthesize loudness-matched raw waveform for the chosen style.
        let raw = match style {
            SidetoneStyle::Pure => rad.sin(),
            SidetoneStyle::Crisp => {
                // Clean carrier with a hint of 2nd harmonic for presence.
                0.96 * rad.sin() + 0.07 * (2.0 * rad).sin()
            }
            SidetoneStyle::Warm => {
                // Gentle tube-like harmonic bloom.
                0.86 * rad.sin() + 0.16 * (2.0 * rad).sin() + 0.05 * (3.0 * rad).sin()
            }
            SidetoneStyle::Buzzer => {
                // Band-limited square filtered through a piezo-like rolloff.
                let sq = blep_pulse(p, dt, 0.5);
                let alpha = (TAU * (base_freq * 3.2) * self.inv_sr).min(0.8);
                self.lp_state += alpha * (sq - self.lp_state);
                self.lp_state * 0.68
            }
            SidetoneStyle::EightBit => {
                // Classic NES 25% pulse wave (anti-aliased, loudness-matched).
                blep_pulse(p, dt, 0.25) * 0.62
            }
            SidetoneStyle::Chiptune => {
                // Narrow 12.5% arcade pulse + faint octave sparkle.
                blep_pulse(p, dt, 0.125) * 0.74 + 0.12 * (2.0 * rad).sin()
            }
            SidetoneStyle::Organ => {
                // Classic drawbar organ blend.
                0.68 * rad.sin()
                    + 0.28 * (2.0 * rad).sin()
                    + 0.16 * (3.0 * rad).sin()
                    + 0.09 * (4.0 * rad).sin()
            }
            SidetoneStyle::Bell => {
                // FM bell strike: modulation index decays quickly from 2.2 -> 0.12.
                let fm_idx = 0.12 + 2.1 * (-self.on_time_s / 0.028).exp();
                let fm = (rad + fm_idx * (self.mod_phase * TAU).sin()).sin();
                let strike_boost = 0.72 + 0.35 * (-self.on_time_s / 0.040).exp();
                fm * strike_boost
            }
            SidetoneStyle::Pluck => {
                // Marimba-like woody attack (4th harmonic burst) decaying to warm sustain.
                let mallet = (-self.on_time_s / 0.014).exp();
                let body = 0.58 + 0.45 * (-self.on_time_s / 0.055).exp();
                let wave =
                    rad.sin() * body + 0.32 * mallet * (4.0 * rad).sin() + 0.14 * mallet * (2.0 * rad).sin();
                wave * 0.85
            }
            SidetoneStyle::Clicky => {
                // Crisp sine carrier; mechanical click transient added below.
                rad.sin() * 0.94
            }
            SidetoneStyle::Spark => {
                // 1912 Marconi spark-gap: rectified 100 Hz buzz + band-limited spark noise.
                let hum = 0.35 + 0.65 * (self.mod_phase * TAU).sin().abs();
                let n = self.next_noise();
                let lp_a = (TAU * (base_freq * 2.2) * self.inv_sr).min(0.8);
                let hp_a = (TAU * (base_freq * 0.6) * self.inv_sr).min(0.5);
                self.lp_state += lp_a * (n - self.lp_state);
                self.hp_state += hp_a * (self.lp_state - self.hp_state);
                let spark_noise = self.lp_state - self.hp_state;
                let buzz = (0.75 * rad.sin() + 0.30 * (3.0 * rad).sin() + 0.85 * spark_noise) * hum;
                (buzz * 1.4).tanh() * 0.80
            }
            SidetoneStyle::Submarine => {
                // Pure haunting sonar ping (45 ms smooth tail handled by release_ms).
                (0.95 * rad.sin() + 0.08 * (2.0 * rad).sin()) * 0.96
            }
            SidetoneStyle::Flute => {
                // Soft fundamental + 2nd harmonic + delicate filtered breath noise.
                let n = self.next_noise();
                let alpha = (TAU * (base_freq * 1.8) * self.inv_sr).min(0.6);
                self.lp_state += alpha * (n - self.lp_state);
                let breath = self.lp_state * (0.28 + 0.45 * (-self.on_time_s / 0.025).exp());
                0.82 * rad.sin() + 0.18 * (2.0 * rad).sin() + breath * 0.22
            }
            SidetoneStyle::Laser => {
                // Slightly saturated chirping pulse.
                let core = 0.82 * rad.sin() + 0.26 * (2.0 * rad).sin() + 0.12 * (3.0 * rad).sin();
                (core * 1.35).tanh() * 0.88
            }
        };

        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }

        let mut out = raw * shaped_env;

        // Add crisp band-passed mechanical click transient on key edges for `Clicky`.
        if style == SidetoneStyle::Clicky && click_active {
            let n = self.next_noise();
            let lp_a = (TAU * 3200.0 * self.inv_sr).min(0.85);
            let hp_a = (TAU * 900.0 * self.inv_sr).min(0.5);
            self.lp_state += lp_a * (n - self.lp_state);
            self.hp_state += hp_a * (self.lp_state - self.hp_state);
            let click = (self.lp_state - self.hp_state) * self.click_env * 1.35;
            out += click;
        }

        (out * self.vol).clamp(-1.0, 1.0)
    }
}

fn build_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    control: SidetoneControl,
) -> Result<Stream, String> {
    let channels = config.channels as usize;
    let mut state = ToneState::new(config.sample_rate.0, control);
    let err_fn = |_err| {};

    let res = match format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(channels) {
                    let s = state.next_sample();
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                for frame in data.chunks_mut(channels) {
                    let s = (state.next_sample() * i16::MAX as f32) as i16;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| {
                for frame in data.chunks_mut(channels) {
                    let s = ((state.next_sample() * 0.5 + 0.5) * u16::MAX as f32) as u16;
                    for ch in frame.iter_mut() {
                        *ch = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        other => return Err(format!("unsupported sample format: {other:?}")),
    };

    res.map_err(|e| format!("failed to build audio stream: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paddle_ownership_ignores_delayed_server_key_echo() {
        let ctrl = SidetoneControl::new(700, false);

        // Keyboard / server keying works normally when paddle does not own TX.
        ctrl.set_server_key(true);
        assert!(ctrl.is_key_down());
        ctrl.set_server_key(false);
        assert!(!ctrl.is_key_down());

        // Paddle press takes ownership; delayed server echo cannot stretch release.
        ctrl.set_paddle_key(true);
        assert!(ctrl.is_key_down());
        ctrl.set_server_key(true); // echoed `!key 1` arrives from server
        ctrl.set_paddle_key(false); // paddle releases first
        assert!(
            !ctrl.is_key_down(),
            "delayed server `!key 0` must not keep sidetone held after paddle release"
        );
        ctrl.set_server_key(false);

        // Once ownership is released (on `!tx 0` or non-empty `!buf`), server keying resumes.
        ctrl.release_paddle_ownership();
        ctrl.set_server_key(true);
        assert!(ctrl.is_key_down());

        // In practice (tx_enabled = false) mode, server_key is ignored while local/paddle work.
        ctrl.set_tx_enabled(false);
        assert!(!ctrl.is_key_down());
        ctrl.set_local_key(true);
        assert!(ctrl.is_key_down());
        ctrl.set_local_key(false);
        assert!(!ctrl.is_key_down());
        assert_eq!(ctrl.adjust_volume_pct(15), 55);
        assert_eq!(ctrl.adjust_volume_pct(-200), 0);
        assert_eq!(ctrl.adjust_volume_pct(200), 100);
    }

    #[test]
    fn all_sidetone_styles_cycle_and_synthesize_cleanly() {
        let ctrl = SidetoneControl::new(700, false);
        ctrl.set_volume(0.8);

        // Cycling forward and backward visits every style cleanly.
        let mut cur = ctrl.style();
        assert_eq!(cur, SidetoneStyle::Pure);
        for _ in 0..SidetoneStyle::ALL.len() {
            cur = ctrl.next_style();
        }
        assert_eq!(cur, SidetoneStyle::Pure);
        assert_eq!(ctrl.prev_style(), *SidetoneStyle::ALL.last().unwrap());
        ctrl.set_style(SidetoneStyle::Pure);

        // Every style produces finite, non-silent audio on key-down and settles to 0 on key-up.
        for &style in &SidetoneStyle::ALL {
            ctrl.set_style(style);
            let mut state = ToneState::new(48_000, ctrl.clone());

            ctrl.set_paddle_key(true);
            let mut peak = 0.0f32;
            for _ in 0..2400 {
                // 50 ms key-down
                let s = state.next_sample();
                assert!(s.is_finite(), "NaN/Inf in style {:?}", style);
                assert!(s.abs() <= 1.0, "clipped in style {:?}", style);
                peak = peak.max(s.abs());
            }
            assert!(peak > 0.15, "style {:?} too quiet (peak={peak})", style);

            ctrl.set_paddle_key(false);
            let mut tail_last = 0.0f32;
            for _ in 0..4800 {
                // 100 ms key-up (covers 45 ms Submarine tail)
                tail_last = state.next_sample();
                assert!(tail_last.is_finite(), "NaN/Inf in tail of {:?}", style);
            }
            assert_eq!(
                tail_last, 0.0,
                "style {:?} did not settle to silence",
                style
            );
        }
    }
}
