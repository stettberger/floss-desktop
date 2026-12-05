//! A small streaming resampler for the voice path: windowed-sinc
//! interpolation at a fixed ratio, mono, f32.
//!
//! The rates involved are small and fixed (44.1 kHz music to 16 or 8 kHz
//! SCO, 8 kHz CVSD up to the 16 kHz mic node), so a direct filter is cheap
//! enough: 16 taps per output sample from a precomputed table.

use std::collections::VecDeque;

/// Filter half-width in input samples (scaled when downsampling).
const HALF_TAPS: usize = 8;
/// Table resolution: sub-sample phases between two input samples.
const PHASES: usize = 512;

pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Width of one filter tap in input samples (> 1 when downsampling, so
    /// the low-pass sits below the output Nyquist frequency).
    scale: f64,
    half: usize,
    /// Kernel over [-HALF_TAPS, HALF_TAPS] filter units, PHASES entries each.
    table: Vec<f32>,
    /// Input history; `pos` is the next output's position in it.
    hist: VecDeque<f32>,
    pos: f64,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Resampler {
        let step = from as f64 / to as f64;
        let scale = step.max(1.0);
        let half = (HALF_TAPS as f64 * scale).ceil() as usize;
        // The table is in filter units (input samples / scale), where the
        // cutoff sits a little below Nyquist of the lower rate.
        let cutoff = 0.92;
        let n = 2 * HALF_TAPS * PHASES + 1;
        let table = (0..n)
            .map(|i| {
                let x = i as f64 / PHASES as f64 - HALF_TAPS as f64;
                let sinc = if x == 0.0 {
                    cutoff
                } else {
                    (std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x)
                };
                // Blackman window over [-HALF_TAPS, HALF_TAPS].
                let w = 2.0 * std::f64::consts::PI * (x + HALF_TAPS as f64) / (2 * HALF_TAPS) as f64;
                let win = 0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos();
                (sinc * win) as f32
            })
            .collect();
        let mut hist = VecDeque::new();
        // Start with silence so the first output has its left context.
        hist.extend(std::iter::repeat_n(0.0, half));
        Resampler { step, scale, half, table, hist, pos: half as f64 }
    }

    pub fn is_identity(&self) -> bool {
        self.step == 1.0
    }

    /// Feeds input samples and appends every output sample they complete.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        self.hist.extend(input);
        let half = self.half as f64;
        while self.pos + half < self.hist.len() as f64 {
            let center = self.pos.floor() as isize;
            let frac = self.pos - center as f64;
            let mut acc = 0.0f32;
            for k in -(self.half as isize) + 1..=self.half as isize {
                let i = center + k;
                if i < 0 {
                    continue;
                }
                // Distance from the output point to input sample i, in
                // filter units (input samples / scale).
                let d = (k as f64 - frac) / self.scale;
                let t = (d + HALF_TAPS as f64) * PHASES as f64;
                if t < 0.0 || t >= (self.table.len() - 1) as f64 {
                    continue;
                }
                let j = t as usize;
                let f = (t - j as f64) as f32;
                let h = self.table[j] * (1.0 - f) + self.table[j + 1] * f;
                acc += self.hist[i as usize] * h;
            }
            out.push(acc / self.scale as f32);
            self.pos += self.step;
        }
        // Drop history no future output needs.
        let keep_from = (self.pos.floor() as usize).saturating_sub(self.half);
        if keep_from > 0 {
            self.hist.drain(..keep_from);
            self.pos -= keep_from as f64;
        }
    }
}

pub fn s16_to_f32(pcm: &[u8], out: &mut Vec<f32>) {
    out.extend(pcm.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0));
}

/// Interleaved stereo S16LE to mono f32 (average of both channels).
pub fn stereo_s16_to_mono_f32(pcm: &[u8], out: &mut Vec<f32>) {
    out.extend(pcm.as_chunks::<4>().0.iter().map(|b| {
        let l = i16::from_le_bytes([b[0], b[1]]) as f32;
        let r = i16::from_le_bytes([b[2], b[3]]) as f32;
        (l + r) / 65536.0
    }));
}

pub fn f32_to_s16(samples: &[f32], out: &mut Vec<u8>) {
    for s in samples {
        let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, n: usize) -> Vec<f32> {
        (0..n).map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin() as f32).collect()
    }

    /// Amplitude of `freq` in `x` (single-bin DFT), skipping the start.
    fn level(x: &[f32], rate: u32, freq: f64) -> f64 {
        let x = &x[x.len() / 4..];
        let (mut re, mut im) = (0.0, 0.0);
        for (i, s) in x.iter().enumerate() {
            let p = 2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64;
            re += *s as f64 * p.cos();
            im += *s as f64 * p.sin();
        }
        2.0 * (re * re + im * im).sqrt() / x.len() as f64
    }

    fn run(from: u32, to: u32, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = Vec::new();
        for c in input.chunks(chunk) {
            r.process(c, &mut out);
        }
        out
    }

    #[test]
    fn rate_is_right() {
        for (from, to) in [(44_100, 16_000), (44_100, 8_000), (8_000, 16_000), (32_000, 16_000)] {
            let out = run(from, to, &vec![0.0; from as usize], 441);
            let want = to as f64;
            assert!((out.len() as f64 - want).abs() < 40.0, "{from}->{to}: {}", out.len());
        }
    }

    #[test]
    fn passband_keeps_level() {
        for (from, to) in [(44_100, 16_000), (44_100, 8_000), (8_000, 16_000)] {
            let out = run(from, to, &sine(from, 1000.0, from as usize), 160);
            let l = level(&out, to, 1000.0);
            assert!((l - 1.0).abs() < 0.03, "{from}->{to}: 1 kHz at {l}");
        }
    }

    #[test]
    fn downsampling_removes_what_does_not_fit() {
        // 10 kHz does not fit into 16 kHz (Nyquist 8 kHz); it must not
        // alias down to 6 kHz.
        let out = run(44_100, 16_000, &sine(44_100, 10_000.0, 44_100), 256);
        let alias = level(&out, 16_000, 6_000.0);
        assert!(alias < 0.01, "alias at {alias}");
    }

    #[test]
    fn conversions_round_trip() {
        let mut f = Vec::new();
        s16_to_f32(&[0x00, 0x40, 0x00, 0xc0], &mut f);
        assert_eq!(f, [0.5, -0.5]);
        let mut b = Vec::new();
        f32_to_s16(&f, &mut b);
        assert_eq!(b, [0x00, 0x40, 0x00, 0xc0]);
    }
}
