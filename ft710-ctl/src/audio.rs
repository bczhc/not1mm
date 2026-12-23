//! Lock-free, low-latency CW sidetone sine-wave generator using `cpal`.

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, Stream, StreamConfig, SupportedStreamConfig};

pub const DEFAULT_TONE_HZ: u32 = 700;
pub const DEFAULT_VOLUME: f32 = 0.4;
const RAMP_MS: f32 = 2.5;
const VOL_SMOOTH_MS: f32 = 10.0;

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

        let stream = build_stream(&device, &config, sample_format, control.clone())
            .or_else(|_| {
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

struct ToneState {
    phase: f32,
    env: f32,
    vol: f32,
    vol_alpha: f32,
    sample_rate: f32,
    ramp_step: f32,
    control: SidetoneControl,
}

impl ToneState {
    fn new(sample_rate: u32, control: SidetoneControl) -> Self {
        let sr = sample_rate.max(8000) as f32;
        let ramp_samples = (sr * (RAMP_MS / 1000.0)).max(1.0);
        let vol_alpha = 1.0 - (-1.0 / (sr * (VOL_SMOOTH_MS / 1000.0))).exp();
        let init_vol = control.volume();
        Self {
            phase: 0.0,
            env: 0.0,
            vol: init_vol,
            vol_alpha,
            sample_rate: sr,
            ramp_step: 1.0 / ramp_samples,
            control,
        }
    }

    #[inline(always)]
    fn next_sample(&mut self) -> f32 {
        let target_vol = self.control.volume();
        self.vol += self.vol_alpha * (target_vol - self.vol);

        let target = if self.control.should_sound() {
            1.0
        } else {
            0.0
        };
        if self.env < target {
            self.env = (self.env + self.ramp_step).min(1.0);
        } else if self.env > target {
            self.env = (self.env - self.ramp_step).max(0.0);
        }

        if self.env == 0.0 {
            self.phase = 0.0;
            return 0.0;
        }

        let freq = self.control.freq_hz() as f32;
        let sample = self.phase.sin() * self.env * self.vol;
        self.phase += TAU * freq / self.sample_rate;
        if self.phase >= TAU {
            self.phase -= TAU;
        }
        sample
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
}
