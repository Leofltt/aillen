use std::f32::consts::PI;
use crate::dsp::StereoProcessor;

const NUM_MODES: usize = 16;

/// A Mutable Instruments Rings-inspired stereo modal resonator bank.
///
/// Excites 16 tuned 2-pole SVF bandpass modes with odd/even stereo spread.
/// - `freq`: Fundamental frequency in Hz (values <= 127.0 are converted from MIDI note).
/// - `structure`: 0.0..=1.0 — harmonic string -> stiff string -> metallic bell/plate.
/// - `brightness`: 0.0..=1.0 — high-partial energy and damping tilt.
/// - `damping`: 0.0..=1.0 — decay time / Q factor (higher = longer ring).
/// - `position`: 0.0..=1.0 — virtual strike/pluck position along the resonator.
/// - `mix`: 0.0..=1.0 — dry/wet blend (`0.0` bypasses completely).
pub struct RingsResonator {
    sample_rate: f32,
    pub freq: f32,
    pub structure: f32,
    pub brightness: f32,
    pub damping: f32,
    pub position: f32,
    pub mix: f32,

    ic1eq: [f32; NUM_MODES],
    ic2eq: [f32; NUM_MODES],
    g: [f32; NUM_MODES],
    k: [f32; NUM_MODES],
    a1: [f32; NUM_MODES],
    a2: [f32; NUM_MODES],
    a3: [f32; NUM_MODES],
    gains: [f32; NUM_MODES],
    coeffs_dirty: bool,
}

impl RingsResonator {
    pub fn new(sample_rate: f32) -> Self {
        let mut r = Self {
            sample_rate: sample_rate.max(1.0),
            freq: 220.0,
            structure: 0.25,
            brightness: 0.6,
            damping: 0.65,
            position: 0.35,
            mix: 0.0,
            ic1eq: [0.0; NUM_MODES],
            ic2eq: [0.0; NUM_MODES],
            g: [0.0; NUM_MODES],
            k: [0.0; NUM_MODES],
            a1: [0.0; NUM_MODES],
            a2: [0.0; NUM_MODES],
            a3: [0.0; NUM_MODES],
            gains: [0.0; NUM_MODES],
            coeffs_dirty: true,
        };
        r.recompute_modes();
        r
    }

    pub fn set_freq(&mut self, val: f32) {
        let hz = if val <= 127.0 {
            440.0 * 2.0f32.powf((val - 69.0) / 12.0)
        } else {
            val
        };
        self.freq = hz.clamp(20.0, self.sample_rate * 0.42);
        self.coeffs_dirty = true;
    }

    pub fn set_structure(&mut self, val: f32) {
        self.structure = val.clamp(0.0, 1.0);
        self.coeffs_dirty = true;
    }

    pub fn set_brightness(&mut self, val: f32) {
        self.brightness = val.clamp(0.0, 1.0);
        self.coeffs_dirty = true;
    }

    pub fn set_damping(&mut self, val: f32) {
        self.damping = val.clamp(0.0, 1.0);
        self.coeffs_dirty = true;
    }

    pub fn set_position(&mut self, val: f32) {
        self.position = val.clamp(0.0, 1.0);
        self.coeffs_dirty = true;
    }

    pub fn set_mix(&mut self, val: f32) {
        self.mix = val.clamp(0.0, 1.0);
    }

    fn recompute_modes(&mut self) {
        let nyquist_limit = self.sample_rate * 0.45;
        // Map structure: 0.0 -> harmonic, 0.5 -> stiff string, 1.0 -> inharmonic/bell
        let stiffness = if self.structure < 0.5 {
            let t = self.structure * 2.0;
            t * t * 0.015
        } else {
            let t = (self.structure - 0.5) * 2.0;
            0.015 + t * 0.14
        };
        let inharmonic_warp = (self.structure - 0.5).max(0.0) * 2.0;

        // Base Q from damping (exponentially mapped from ~12 up to ~450)
        let base_q = 12.0 * 38.0f32.powf(self.damping);
        // Brightness controls spectral rolloff & high-mode damping
        let rolloff = 1.6 - self.brightness * 1.25;

        for m in 0..NUM_MODES {
            let n = (m + 1) as f32;
            // Stiff-string dispersion + bell-like odd-partial stretching above 0.5
            let stretch = (1.0 + stiffness * n * n).sqrt();
            let bell_shift = 1.0 + inharmonic_warp * 0.18 * ((m % 3) as f32 - 0.5) * (n * 0.25);
            let mode_freq = (self.freq * n * stretch * bell_shift).max(20.0);

            if mode_freq >= nyquist_limit {
                self.gains[m] = 0.0;
                self.g[m] = 0.0;
                self.k[m] = 1.0;
                self.a1[m] = 1.0;
                self.a2[m] = 0.0;
                self.a3[m] = 0.0;
                continue;
            }

            let g = (PI * mode_freq / self.sample_rate).tan();
            // Higher modes damp faster when brightness is low
            let high_damp_factor = 1.0 + (1.0 - self.brightness) * (n - 1.0) * 0.35;
            let q = (base_q / high_damp_factor).max(2.0);
            let k = 1.0 / q;
            let a1 = 1.0 / (1.0 + g * (g + k));
            let a2 = g * a1;
            let a3 = g * a2;

            // Virtual excitation position comb: sin(pi * n * position)
            let pos_weight = (PI * n * self.position.clamp(0.02, 0.98)).sin().abs();
            let amp = (pos_weight / n.powf(rolloff)) * (0.35 + 0.65 * self.brightness);

            self.g[m] = g;
            self.k[m] = k;
            self.a1[m] = a1;
            self.a2[m] = a2;
            self.a3[m] = a3;
            self.gains[m] = amp;
        }
        self.coeffs_dirty = false;
    }
}

impl StereoProcessor for RingsResonator {
    fn process_stereo(&mut self, left: f32, right: f32) -> (f32, f32) {
        if self.mix <= 1e-5 {
            return (left, right);
        }
        if self.coeffs_dirty {
            self.recompute_modes();
        }

        let exciter = (left + right) * 0.5;
        let mut wet_l = 0.0f32;
        let mut wet_r = 0.0f32;

        for m in 0..NUM_MODES {
            let gain = self.gains[m];
            if gain <= 1e-6 {
                continue;
            }
            let v3 = exciter - self.ic2eq[m];
            let v1 = self.a1[m] * self.ic1eq[m] + self.a2[m] * v3;
            let v2 = self.ic2eq[m] + self.a2[m] * self.ic1eq[m] + self.a3[m] * v3;
            self.ic1eq[m] = 2.0 * v1 - self.ic1eq[m];
            self.ic2eq[m] = 2.0 * v2 - self.ic2eq[m];

            // Bandpass output = k * v1 (normalized so peak gain at resonance ~ 1.0)
            let bp = v1 * self.k[m] * gain;
            if m % 2 == 0 {
                wet_l += bp * 0.85;
                wet_r += bp * 0.35;
            } else {
                wet_l += bp * 0.35;
                wet_r += bp * 0.85;
            }
        }

        // Gentle soft-clip safety so high Q / dense input stays musical
        let out_wet_l = (wet_l * 1.4).tanh();
        let out_wet_r = (wet_r * 1.4).tanh();

        let dry = 1.0 - self.mix;
        (
            dry * left + self.mix * out_wet_l,
            dry * right + self.mix * out_wet_r,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rings_bypass_by_default() {
        let mut rings = RingsResonator::new(44100.0);
        let (l, r) = rings.process_stereo(0.42, -0.37);
        assert!((l - 0.42).abs() < 1e-6);
        assert!((r + 0.37).abs() < 1e-6);
    }

    #[test]
    fn test_rings_resonates_after_impulse() {
        let mut rings = RingsResonator::new(44100.0);
        rings.set_freq(60.0); // MIDI C4 -> ~261.63 Hz
        rings.set_damping(0.8);
        rings.set_mix(1.0);

        let _ = rings.process_stereo(1.0, 1.0);
        let mut tail_energy = 0.0f32;
        for _ in 0..512 {
            let (l, r) = rings.process_stereo(0.0, 0.0);
            tail_energy += l.abs() + r.abs();
        }
        assert!(tail_energy > 0.1);
    }
}
