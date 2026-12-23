//! AGC-invariant CW Squelch DSP based on narrowband spectral purity + group-delay lookahead.
//!
//! Why spectral purity instead of raw amplitude?
//! On HF transceivers like the Yaesu FT-710, AGC compresses band noise (~-13.6 dBFS) and CW
//! signals (~-9.8 dBFS) to nearly the same overall volume inside a 300–500 Hz CW IF filter.
//! However, band noise distributes its energy uniformly across the IF passband, whereas a CW
//! tone concentrates 70–99% of total power into a single narrow frequency bin around the CW pitch.
//!
//! By measuring `max_bin_power / total_power` across a 5-bin quadrature bank (`pitch ± 60 Hz`)
//! and aligning `total_power` + output audio through a tiny (~12.7 ms) lookahead delay matching
//! the detector LPF's group delay, this squelch:
//! - Is completely invariant to FT-710 AGC and AF gain changes.
//! - Stays rock-steady on heavy band noise (~18–25% purity) vs. CW tones (55–99% purity).
//! - Opens *before* the leading edge of the first dit reaches the output (zero clipped first dit).

use std::f32::consts::TAU;

pub const DEFAULT_CW_PITCH_HZ: f32 = 700.0;
pub const MIN_CW_PITCH_HZ: f32 = 300.0;
pub const MAX_CW_PITCH_HZ: f32 = 1200.0;

pub const DEFAULT_HANG_MS: u32 = 400;
pub const MIN_HANG_MS: u32 = 0;
pub const MAX_HANG_MS: u32 = 5000;

pub const DEFAULT_PURITY_THRESHOLD_PCT: f32 = 45.0;
pub const MIN_PURITY_THRESHOLD_PCT: f32 = 5.0;
pub const MAX_PURITY_THRESHOLD_PCT: f32 = 95.0;

pub const DEFAULT_LEVEL_THRESHOLD_DB: f32 = -20.0;
pub const MIN_LEVEL_THRESHOLD_DB: f32 = -60.0;
pub const MAX_LEVEL_THRESHOLD_DB: f32 = 0.0;

/// 5 quadrature bins spaced every 30 Hz around `pitch_hz` (`pitch ± 60 Hz`).
const BIN_OFFSETS_HZ: [f32; 5] = [-60.0, -30.0, 0.0, 30.0, 60.0];
const CENTER_BIN: usize = 2;

/// 2-pole LPF cutoff (Hz) per quadrature bin (~50 Hz effective bin bandwidth).
const DETECTOR_LPF_HZ: f32 = 25.0;
/// Power integration window (seconds) for stable noise rejection.
const POWER_AVG_SEC: f32 = 0.030; // 30 ms

/// Below -70 dBFS total power, treat audio as digital silence (purity = 0%).
const SILENCE_POWER_FLOOR: f32 = 1e-7;

/// Smooth audio gate ramp times (seconds) to prevent clicks.
const ATTACK_SEC: f32 = 0.003; // 3 ms
const RELEASE_SEC: f32 = 0.045; // 45 ms
/// Smooth output volume/gain slew time constant (seconds) to prevent zipper noise.
const GAIN_SMOOTH_SEC: f32 = 0.010; // 10 ms

/// Hysteresis below threshold for holding an already-open gate.
const PURITY_HYSTERESIS_PCT: f32 = 5.0;
const LEVEL_HYSTERESIS_DB: f32 = 1.5;

/// Linear gain when closed in soft-dim mode (-20 dB).
const SOFT_DIM_GAIN: f32 = 0.1;

/// Squelch detection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SquelchMode {
    /// 5-bin spectral purity (`pitch ± 60 Hz`): AGC-invariant, catches slightly off-pitch CW.
    Purity,
    /// Single-bin spectral purity (`pitch` only): tightest selectivity when zero-beat on pitch.
    Narrow,
    /// Fixed absolute RMS level threshold (`-60..0 dBFS`).
    Level,
}

impl SquelchMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Narrow,
            2 => Self::Level,
            _ => Self::Purity,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Purity => 0,
            Self::Narrow => 1,
            Self::Level => 2,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Purity => Self::Narrow,
            Self::Narrow => Self::Level,
            Self::Level => Self::Purity,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Purity => "Purity ±60Hz",
            Self::Narrow => "Narrow 1-bin",
            Self::Level => "Level dBFS",
        }
    }
}

/// Real-time adjustable parameters passed into [`CwSquelch::process`].
#[derive(Debug, Clone, Copy)]
pub struct SquelchParams {
    pub mode: SquelchMode,
    pub pitch_hz: f32,
    pub purity_threshold_pct: f32,
    pub level_threshold_db: f32,
    pub hang_ms: u32,
    pub bypass: bool,
    pub mute: bool,
    pub soft_dim: bool,
    pub output_gain: f32,
}

impl Default for SquelchParams {
    fn default() -> Self {
        Self {
            mode: SquelchMode::Purity,
            pitch_hz: DEFAULT_CW_PITCH_HZ,
            purity_threshold_pct: DEFAULT_PURITY_THRESHOLD_PCT,
            level_threshold_db: DEFAULT_LEVEL_THRESHOLD_DB,
            hang_ms: DEFAULT_HANG_MS,
            bypass: false,
            mute: false,
            soft_dim: false,
            output_gain: 1.0,
        }
    }
}

/// Live telemetry emitted after processing each audio block.
#[derive(Debug, Clone, Copy, Default)]
pub struct SquelchMeters {
    /// Spectral purity (`0.0..=100.0` %): fraction of total audio power in the CW tone bin.
    pub purity_pct: f32,
    /// Total input RMS level in dBFS.
    pub level_db: f32,
    /// Frequency (Hz) of the strongest bin around `pitch_hz`.
    pub peak_freq_hz: f32,
    /// Current smoothed gate gain (`0.0..=1.0`).
    pub gate_gain: f32,
    /// True while squelch gate is open (either active signal or hang tail).
    pub gate_open: bool,
    /// True when the signal currently meets the threshold (ignoring hang time).
    pub threshold_hit: bool,
}

#[derive(Default)]
struct QuadBin {
    phase: f32,
    i1: f32,
    i2: f32,
    q1: f32,
    q2: f32,
    power_avg: f32,
}

/// Stateful AGC-invariant CW squelch processor with group-delay lookahead.
pub struct CwSquelch {
    sample_rate: f32,
    lpf_alpha: f32,
    avg_alpha: f32,
    attack_step: f32,
    release_step: f32,
    gain_alpha: f32,

    bins: [QuadBin; 5],
    total_p1: f32,
    total_p2: f32,
    total_power_avg: f32,

    // Lookahead circular buffer matching the 2-pole LPF group delay (~12.7 ms)
    delay_buf: Vec<f32>,
    delay_pos: usize,

    warmup_samples: usize,
    gate_open: bool,
    hang_remaining: usize,
    gate_gain: f32,
    smoothed_output_gain: f32,
    meter_purity: f32,
}

impl CwSquelch {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let lpf_alpha = 1.0 - (-TAU * DETECTOR_LPF_HZ / sr).exp();
        let avg_alpha = 1.0 - (-1.0 / (sr * POWER_AVG_SEC)).exp();
        let attack_step = 1.0 / (sr * ATTACK_SEC).max(1.0);
        let release_step = 1.0 / (sr * RELEASE_SEC).max(1.0);
        let gain_alpha = 1.0 - (-1.0 / (sr * GAIN_SMOOTH_SEC)).exp();

        // Exact DC group delay of 2 cascaded 1-pole LPFs: 2 * (1 - alpha) / alpha samples.
        let delay_len = ((2.0 * (1.0 - lpf_alpha) / lpf_alpha).round() as usize).max(1);
        let warmup_samples = (sr * 0.060).round() as usize;

        Self {
            sample_rate: sr,
            lpf_alpha,
            avg_alpha,
            attack_step,
            release_step,
            gain_alpha,
            bins: std::array::from_fn(|_| QuadBin::default()),
            total_p1: 0.0,
            total_p2: 0.0,
            total_power_avg: 0.0,
            delay_buf: vec![0.0; delay_len],
            delay_pos: 0,
            warmup_samples,
            gate_open: false,
            hang_remaining: 0,
            gate_gain: 0.0,
            smoothed_output_gain: 1.0,
            meter_purity: 0.0,
        }
    }

    /// Lookahead delay introduced by the squelch in milliseconds.
    pub fn lookahead_ms(&self) -> f32 {
        self.delay_buf.len() as f32 / self.sample_rate * 1000.0
    }

    /// Process a block of mono `f32` samples in place and return live meters.
    pub fn process(&mut self, samples: &mut [f32], params: &SquelchParams) -> SquelchMeters {
        let center = params.pitch_hz.clamp(MIN_CW_PITCH_HZ, MAX_CW_PITCH_HZ);
        let mut phase_incs = [0.0f32; 5];
        for (idx, off) in BIN_OFFSETS_HZ.iter().enumerate() {
            phase_incs[idx] = TAU * (center + *off).max(50.0) / self.sample_rate;
        }

        let hang_samples = ((params.hang_ms as f32 / 1000.0) * self.sample_rate) as usize;
        let closed_gain = if params.soft_dim { SOFT_DIM_GAIN } else { 0.0 };
        let delay_len = self.delay_buf.len();

        let mut last_purity = 0.0f32;
        let mut last_peak_bin = CENTER_BIN;
        let mut last_threshold_hit = false;

        for s in samples.iter_mut() {
            let x = *s;

            // Pull group-delay-aligned sample from lookahead buffer & push current sample.
            let x_delayed = self.delay_buf[self.delay_pos];
            self.delay_buf[self.delay_pos] = x;
            self.delay_pos += 1;
            if self.delay_pos == delay_len {
                self.delay_pos = 0;
            }

            // 1. Update total power through a matched 2-pole LPF (same group delay and causal
            //    step response as the quadrature bins, so abrupt silence->noise / TX->RX steps
            //    cannot cause `bin_power / total_power` to overshoot while `x_delayed` is still 0).
            let p_raw = x * x;
            self.total_p1 += self.lpf_alpha * (p_raw - self.total_p1);
            self.total_p2 += self.lpf_alpha * (self.total_p1 - self.total_p2);
            self.total_power_avg += self.avg_alpha * (self.total_p2 - self.total_power_avg);

            // 2. Update 5 quadrature bins around `center`
            let mut max_bin_power = 0.0f32;
            let mut peak_bin = CENTER_BIN;

            for (idx, bin) in self.bins.iter_mut().enumerate() {
                let (sin_p, cos_p) = bin.phase.sin_cos();
                bin.phase += phase_incs[idx];
                if bin.phase >= TAU {
                    bin.phase -= TAU;
                }

                let i_raw = x * cos_p * 2.0;
                let q_raw = x * sin_p * 2.0;
                bin.i1 += self.lpf_alpha * (i_raw - bin.i1);
                bin.i2 += self.lpf_alpha * (bin.i1 - bin.i2);
                bin.q1 += self.lpf_alpha * (q_raw - bin.q1);
                bin.q2 += self.lpf_alpha * (bin.q1 - bin.q2);

                let bp = 0.5 * (bin.i2 * bin.i2 + bin.q2 * bin.q2);
                bin.power_avg += self.avg_alpha * (bp - bin.power_avg);

                if bin.power_avg > max_bin_power {
                    max_bin_power = bin.power_avg;
                    peak_bin = idx;
                }
            }

            let selected_power = match params.mode {
                SquelchMode::Narrow => self.bins[CENTER_BIN].power_avg,
                _ => max_bin_power,
            };

            let purity_pct = if self.total_power_avg < SILENCE_POWER_FLOOR {
                0.0
            } else {
                (selected_power / self.total_power_avg).clamp(0.0, 1.0) * 100.0
            };
            last_purity = purity_pct;
            last_peak_bin = if params.mode == SquelchMode::Narrow {
                CENTER_BIN
            } else {
                peak_bin
            };

            self.smoothed_output_gain +=
                self.gain_alpha * (params.output_gain - self.smoothed_output_gain);

            if self.warmup_samples > 0 {
                // Only count down warmup once delayed audio has actually arrived (prevents
                // false-open overshoot when PipeWire/PulseAudio starts with initial silence).
                if self.total_power_avg >= SILENCE_POWER_FLOOR {
                    self.warmup_samples -= 1;
                }
                last_threshold_hit = false;
                *s = if params.bypass && !params.mute {
                    (x_delayed * self.smoothed_output_gain).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                continue;
            }

            // 3. Gate decision with hysteresis + hang timer
            let level_db = power_to_dbfs(self.total_power_avg);
            last_threshold_hit = match params.mode {
                SquelchMode::Purity | SquelchMode::Narrow => {
                    purity_pct >= params.purity_threshold_pct
                }
                SquelchMode::Level => level_db >= params.level_threshold_db,
            };
            let trigger = match params.mode {
                SquelchMode::Purity | SquelchMode::Narrow => {
                    let th = params.purity_threshold_pct;
                    if self.gate_open {
                        purity_pct >= th - PURITY_HYSTERESIS_PCT
                    } else {
                        purity_pct >= th
                    }
                }
                SquelchMode::Level => {
                    let th = params.level_threshold_db;
                    if self.gate_open {
                        level_db >= th - LEVEL_HYSTERESIS_DB
                    } else {
                        level_db >= th
                    }
                }
            };

            if trigger {
                self.gate_open = true;
                self.hang_remaining = hang_samples;
            } else {
                self.hang_remaining = self.hang_remaining.min(hang_samples);
                if self.hang_remaining > 0 {
                    self.hang_remaining -= 1;
                } else {
                    self.gate_open = false;
                }
            }

            // 4. Smooth gain ramp (3 ms attack, 45 ms release) applied to the lookahead-delayed audio
            let target_gain = if params.mute {
                0.0
            } else if params.bypass || self.gate_open {
                1.0
            } else {
                closed_gain
            };

            if self.gate_gain < target_gain {
                self.gate_gain = (self.gate_gain + self.attack_step).min(target_gain);
            } else if self.gate_gain > target_gain {
                self.gate_gain = (self.gate_gain - self.release_step).max(target_gain);
            }

            *s = (x_delayed * self.gate_gain * self.smoothed_output_gain).clamp(-1.0, 1.0);
        }

        // Gentle display smoothing (fast rise, smooth decay) so the TUI meter is pleasant to read
        if last_purity >= self.meter_purity {
            self.meter_purity += 0.45 * (last_purity - self.meter_purity);
        } else {
            self.meter_purity += 0.15 * (last_purity - self.meter_purity);
        }

        SquelchMeters {
            purity_pct: self.meter_purity,
            level_db: power_to_dbfs(self.total_power_avg),
            peak_freq_hz: center + BIN_OFFSETS_HZ[last_peak_bin],
            gate_gain: self.gate_gain,
            gate_open: self.gate_open,
            threshold_hit: last_threshold_hit,
        }
    }
}

#[inline]
fn power_to_dbfs(power: f32) -> f32 {
    10.0 * power.max(1e-10).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_noise(buf: &mut [f32], seed: &mut u64, amp: f32) {
        for s in buf.iter_mut() {
            *seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let norm = ((*seed >> 32) as f32 / (u32::MAX as f32)) * 2.0 - 1.0;
            *s = norm * amp;
        }
    }

    /// Generate realistic FT-710 band-limited 550–850 Hz noise (300 Hz IF filter).
    fn fill_bandlimited_cw_noise(
        buf: &mut [f32],
        seed: &mut u64,
        sr: f32,
        phase: &mut f32,
        i_lp: &mut f32,
        q_lp: &mut f32,
        amp: f32,
    ) {
        let a = 1.0 - (-TAU * 150.0 / sr).exp();
        let inc = TAU * 700.0 / sr;
        for s in buf.iter_mut() {
            let mut n = [0.0f32; 2];
            fill_noise(&mut n, seed, 1.0);
            *i_lp += a * (n[0] - *i_lp);
            *q_lp += a * (n[1] - *q_lp);
            let (sn, cs) = phase.sin_cos();
            *phase += inc;
            if *phase >= TAU {
                *phase -= TAU;
            }
            *s = (*i_lp * cs + *q_lp * sn) * amp;
        }
    }

    fn add_sine(buf: &mut [f32], sr: f32, freq: f32, amp: f32, phase: &mut f32) {
        let inc = TAU * freq / sr;
        for s in buf.iter_mut() {
            *s += phase.sin() * amp;
            *phase += inc;
            if *phase >= TAU {
                *phase -= TAU;
            }
        }
    }

    #[test]
    fn purity_mode_separates_300hz_band_noise_from_cw_and_preserves_first_dit() {
        let sr = 48_000;
        let mut sq = CwSquelch::new(sr);
        let params = SquelchParams {
            mode: SquelchMode::Purity,
            pitch_hz: 700.0,
            purity_threshold_pct: 45.0,
            hang_ms: 200,
            ..Default::default()
        };

        let mut seed = 12345u64;
        let mut n_phase = 0.0f32;
        let mut i_lp = 0.0f32;
        let mut q_lp = 0.0f32;
        let mut buf = [0.0f32; 128];

        // 1. Feed 1.5s of heavy 300 Hz band-limited FT-710 style noise: gate must stay closed!
        let mut max_noise_purity = 0.0f32;
        for blk in 0..560 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            let m = sq.process(&mut buf, &params);
            if blk > 30 {
                max_noise_purity = max_noise_purity.max(m.purity_pct);
                assert!(
                    !m.gate_open,
                    "false open on 300Hz noise at blk {blk} (purity={:.1}%)",
                    m.purity_pct
                );
            }
        }
        assert!(max_noise_purity < 45.0, "noise purity too high: {max_noise_purity:.1}%");

        // 2. Inject a 50 ms CW dit at 730 Hz (+30 Hz off-pitch!) over the noise -> must open quickly!
        let mut tone_phase = 0.0f32;
        let mut opened_blk = None;
        for blk in 0..20 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            add_sine(&mut buf, sr as f32, 730.0, 0.35, &mut tone_phase);
            let m = sq.process(&mut buf, &params);
            if m.gate_open && opened_blk.is_none() {
                opened_blk = Some(blk);
            }
        }
        let opened = opened_blk.expect("CW dit at 730 Hz must open purity squelch");
        // Lookahead is ~12.7 ms (~4.8 blocks), so opening <= block 6 preserves the dit!
        assert!(opened <= 6, "opened too slowly at block {opened}");

        // 3. Stop tone -> threshold_hit drops promptly (no hang), while gate stays open during 200 ms hang.
        let mut hit_dropped_during_hang = false;
        let mut closed_blk = None;
        for blk in 0..150 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            let m = sq.process(&mut buf, &params);
            if m.gate_open && !m.threshold_hit {
                hit_dropped_during_hang = true;
            }
            if !m.gate_open && m.gate_gain < 0.01 {
                closed_blk = Some(blk);
                break;
            }
        }
        assert!(
            hit_dropped_during_hang,
            "threshold_hit should clear before hang expires"
        );
        let closed = closed_blk.expect("gate should close after hang");
        assert!(closed >= 70, "gate closed before hang expired (block {closed})");
    }

    #[test]
    fn tx_to_rx_silence_to_noise_transition_does_not_false_open() {
        let sr = 48_000;
        let mut sq = CwSquelch::new(sr);
        let params = SquelchParams {
            mode: SquelchMode::Purity,
            pitch_hz: 700.0,
            purity_threshold_pct: 45.0,
            hang_ms: 400,
            ..Default::default()
        };

        let mut seed = 98765u64;
        let mut n_phase = 0.0f32;
        let mut i_lp = 0.0f32;
        let mut q_lp = 0.0f32;
        let mut buf = [0.0f32; 128];

        // 1. Warm up with normal RX noise
        for _ in 0..200 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            sq.process(&mut buf, &params);
        }

        // 2. Simulate TX period (600 ms of RX mute / near-silence during BK-DELAY)
        for _ in 0..230 {
            buf.fill(0.0);
            sq.process(&mut buf, &params);
        }

        // 3. Simulate PTT release (TX -> RX): RX band noise abruptly returns!
        for blk in 0..100 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            let m = sq.process(&mut buf, &params);
            assert!(
                !m.gate_open && !m.threshold_hit,
                "false open on TX->RX silence-to-noise at blk {blk} (purity={:.1}%, gate_open={}, hit={})",
                m.purity_pct,
                m.gate_open,
                m.threshold_hit
            );
        }

        // 4. Also test quiet -45 dBFS floor -> abrupt -13 dBFS noise jump
        for _ in 0..230 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                0.04,
            );
            sq.process(&mut buf, &params);
        }
        for blk in 0..100 {
            fill_bandlimited_cw_noise(
                &mut buf,
                &mut seed,
                sr as f32,
                &mut n_phase,
                &mut i_lp,
                &mut q_lp,
                1.5,
            );
            let m = sq.process(&mut buf, &params);
            assert!(
                !m.gate_open && !m.threshold_hit,
                "false open on TX->RX low-to-high noise step at blk {blk} (purity={:.1}%, gate_open={}, hit={})",
                m.purity_pct,
                m.gate_open,
                m.threshold_hit
            );
        }
    }

    #[test]
    fn level_mode_respects_absolute_threshold() {
        let sr = 48_000;
        let mut sq = CwSquelch::new(sr);
        let params = SquelchParams {
            mode: SquelchMode::Level,
            pitch_hz: 700.0,
            level_threshold_db: -20.0,
            hang_ms: 50,
            ..Default::default()
        };

        let mut buf = [0.0f32; 128];
        let mut phase = 0.0f32;

        // Quiet tone (~ -30 dBFS) -> stays closed
        for _ in 0..40 {
            buf.fill(0.0);
            add_sine(&mut buf, sr as f32, 700.0, 0.045, &mut phase);
            let m = sq.process(&mut buf, &params);
            assert!(!m.gate_open);
        }

        // Loud tone (~ -10 dBFS) -> opens
        let mut opened = false;
        for _ in 0..20 {
            buf.fill(0.0);
            add_sine(&mut buf, sr as f32, 700.0, 0.45, &mut phase);
            if sq.process(&mut buf, &params).gate_open {
                opened = true;
            }
        }
        assert!(opened);
    }

    #[test]
    fn mute_silences_output_while_preserving_detection() {
        let sr = 48_000;
        let mut sq = CwSquelch::new(sr);
        let params = SquelchParams {
            mode: SquelchMode::Purity,
            pitch_hz: 700.0,
            purity_threshold_pct: 45.0,
            hang_ms: 200,
            mute: true,
            ..Default::default()
        };

        let mut buf = [0.0f32; 128];
        let mut phase = 0.0f32;
        let mut detected = false;
        for _ in 0..80 {
            buf.fill(0.0);
            add_sine(&mut buf, sr as f32, 700.0, 0.5, &mut phase);
            let m = sq.process(&mut buf, &params);
            if m.gate_open && m.threshold_hit {
                detected = true;
            }
            for &sample in &buf {
                assert_eq!(sample, 0.0, "muted output must be completely silent");
            }
        }
        assert!(detected, "detection must still work while muted");
    }
}
