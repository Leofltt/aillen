use crate::dsp::AudioProcessor;

/// A digital audio degrader applying bit-depth quantization reduction and sample-and-hold downsampling.
pub struct Bitcrusher {
    /// Quantization bit depth (1.0 to 16.0, 16.0 = bypass)
    pub bits: f32,
    /// Sample rate divider (1 = bypass, >1 = hold samples for N steps)
    pub downsample: usize,

    sample_count: usize,
    held_sample: f32,
    last_bits: f32,
    cached_steps: f32,
}

impl Bitcrusher {
    pub fn new(bits: f32, downsample: usize) -> Self {
        let clamped_bits = bits.clamp(1.0, 16.0);
        Self {
            bits: clamped_bits,
            downsample: downsample.max(1),
            sample_count: 0,
            held_sample: 0.0,
            last_bits: clamped_bits,
            cached_steps: 2.0_f32.powf(clamped_bits),
        }
    }

    /// Resets sample-and-hold state to zero.
    pub fn reset(&mut self) {
        self.sample_count = 0;
        self.held_sample = 0.0;
    }
}

impl Default for Bitcrusher {
    fn default() -> Self {
        Self {
            bits: 16.0,
            downsample: 1,
            sample_count: 0,
            held_sample: 0.0,
            last_bits: 16.0,
            cached_steps: 65536.0,
        }
    }
}

impl AudioProcessor for Bitcrusher {
    fn process(&mut self, input: f32) -> f32 {
        // Bypass check
        if self.bits >= 15.99 && self.downsample <= 1 {
            return input;
        }

        // 1. Sample-and-Hold Downsampling
        if self.sample_count == 0 {
            self.held_sample = input;
        }
        self.sample_count = (self.sample_count + 1) % self.downsample.max(1);

        let sampled = self.held_sample;

        // 2. Bit Depth Quantization
        if self.bits < 15.99 {
            if (self.bits - self.last_bits).abs() > 1e-6 {
                self.cached_steps = 2.0_f32.powf(self.bits.clamp(1.0, 16.0));
                self.last_bits = self.bits;
            }
            (sampled * self.cached_steps).round() / self.cached_steps
        } else {
            sampled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bitcrusher_bypass() {
        let mut bc = Bitcrusher::default();
        assert_eq!(bc.process(0.54321), 0.54321);
    }

    #[test]
    fn test_bitcrusher_quantize() {
        let mut bc = Bitcrusher::new(4.0, 1);
        let out = bc.process(0.33);
        // 4 bits = 16 steps
        assert!((out - 0.3125).abs() < 1e-4);
    }
}
