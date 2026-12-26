//! Streaming sample-rate converter with a continuously adjustable ratio.
//!
//! One windowed-sinc filter does two jobs: converting between 48 kHz and a device's rate, and
//! the tiny speed changes (parts per million) that keep two free-running clocks in step.
//! It adds a third of a millisecond of delay.

use super::types::SAMPLE_RATE;
use std::f64::consts::PI;

const PHASES: usize = 256;
const BASE_TAPS: usize = 32;
const LANES: usize = 8;
const KAISER_BETA: f64 = 7.0;

pub struct Resampler {
    taps: usize,
    /// `PHASES + 1` filters of `taps` coefficients.
    table: Box<[f32]>,
    /// Input history per channel, stored twice so that the newest `taps` are always contiguous.
    history: [Box<[f32]>; 2],
    write: usize,
    /// Input frames per output frame, nominally.
    ratio: f64,
    /// Position between two input samples and advance per output frame, 32.32 fixed point.
    fraction: u32,
    step: u64,
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-12 {
        term *= (x / (2.0 * k)).powi(2);
        sum += term;
        k += 1.0;
    }
    sum
}

impl Resampler {
    /// Converts the stream's 48 kHz to what an output device runs at.
    pub fn new(device_rate: u32) -> Self {
        Self::between(SAMPLE_RATE, device_rate)
    }

    /// Converts between any two rates, such as a microphone's to the stream's.
    pub fn between(from: u32, to: u32) -> Self {
        let ratio = from as f64 / to as f64;
        // Going down in rate needs a lower cutoff and a proportionally longer filter.
        let scale = ratio.max(1.0);
        let taps = (BASE_TAPS as f64 * scale).ceil() as usize;
        let taps = taps.next_multiple_of(LANES);
        let cutoff = if ratio > 1.0 { 0.92 / ratio } else { 1.0 };
        let half = taps as f64 / 2.0;

        let mut table = vec![0f32; (PHASES + 1) * taps].into_boxed_slice();
        for (phase, filter) in table.chunks_exact_mut(taps).enumerate() {
            let offset = phase as f64 / PHASES as f64;
            let value = |k: usize| {
                let t = k as f64 - (half - 1.0) - offset;
                let x = t * cutoff * PI;
                let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                let w = 1.0 - (t / half).powi(2);
                if w <= 0.0 {
                    0.0
                } else {
                    sinc * bessel_i0(KAISER_BETA * w.sqrt())
                }
            };
            let sum: f64 = (0..taps).map(value).sum();
            for (k, c) in filter.iter_mut().enumerate() {
                *c = (value(k) / sum) as f32;
            }
        }
        let history = || vec![0f32; taps * 2].into_boxed_slice();
        let mut this = Self {
            taps,
            table,
            history: [history(), history()],
            write: 0,
            ratio,
            fraction: 0,
            step: 0,
        };
        this.set_adjust(0.0);
        this
    }

    /// Consumes input faster (positive) or slower (negative) by this fraction.
    pub fn set_adjust(&mut self, adjust: f64) {
        self.step = (self.ratio * (1.0 + adjust) * (1u64 << 32) as f64) as u64;
    }

    /// Nominal input frames per output frame.
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// How far the output trails the newest input, in input frames.
    pub fn delay(&self) -> f64 {
        self.taps as f64 / 2.0
    }

    /// Exact number of input frames the next `output` frames will consume.
    pub fn input_needed(&self, output: usize) -> usize {
        ((self.fraction as u64 + output as u64 * self.step) >> 32) as usize
    }

    /// Most output frames that `input` frames are enough for.
    pub fn output_possible(&self, input: usize) -> usize {
        let available = ((input as u64 + 1) << 32) - 1 - self.fraction as u64;
        (available / self.step) as usize
    }

    pub fn process(
        &mut self,
        output: usize,
        mut input: impl FnMut() -> [f32; 2],
        mut emit: impl FnMut([f32; 2]),
    ) {
        let taps = self.taps;
        for _ in 0..output {
            let position = self.fraction as u64 + self.step;
            for _ in 0..position >> 32 {
                let frame = input();
                for (h, s) in self.history.iter_mut().zip(frame) {
                    h[self.write] = s;
                    h[self.write + taps] = s;
                }
                self.write = (self.write + 1) % taps;
            }
            self.fraction = position as u32;

            let phase = self.fraction as usize >> 24; // top 8 bits select the filter...
            let blend = (self.fraction & 0x00FF_FFFF) as f32 / (1 << 24) as f32; // ...the rest interpolate
            let a = &self.table[phase * taps..][..taps];
            let b = &self.table[(phase + 1) * taps..][..taps];
            let left = &self.history[0][self.write..][..taps];
            let right = &self.history[1][self.write..][..taps];

            // Fixed-size lanes let the compiler use SIMD.
            let (mut l, mut r) = ([0f32; LANES], [0f32; LANES]);
            for (((a, b), hl), hr) in a
                .chunks_exact(LANES)
                .zip(b.chunks_exact(LANES))
                .zip(left.chunks_exact(LANES))
                .zip(right.chunks_exact(LANES))
            {
                for i in 0..LANES {
                    let c = a[i] + (b[i] - a[i]) * blend;
                    l[i] += c * hl[i];
                    r[i] += c * hr[i];
                }
            }
            emit([l.iter().sum(), r.iter().sum()]);
        }
    }
}
