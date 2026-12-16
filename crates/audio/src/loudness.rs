//! Stereo BS.1770 loudness at a fixed 48 kHz. Coefficients from ITU-R
//! BS.1770, Annex 1 tables 1 and 2, and Annex 2 (four-phase FIR).
use crate::lane::Stereo;
use skmix_core::AudioBusMetrics;

#[cfg(test)]
#[path = "loudness_tests.rs"]
mod tests;

const HOP: usize = 4800;
const ABSOLUTE: f64 = -70.0;

#[derive(Default)]
struct Biquad {
    z1: [f64; 2],
    z2: [f64; 2],
}

impl Biquad {
    #[inline]
    fn run(&mut self, mut x: [f64; 2], [b0, b1, b2, a1, a2]: [f64; 5]) -> [f64; 2] {
        for (c, v) in x.iter_mut().enumerate() {
            let y = b0 * *v + self.z1[c];
            self.z1[c] = b1 * *v + self.z2[c] - a1 * y;
            self.z2[c] = b2 * *v - a2 * y;
            *v = y;
        }
        x
    }

    fn flush_denormals(&mut self) {
        for z in self.z1.iter_mut().chain(&mut self.z2) {
            if z.abs() < 1e-100 {
                *z = 0.0;
            }
        }
    }
}

#[derive(Default)]
struct Weight {
    shelf: Biquad,
    high: Biquad,
}

impl Weight {
    #[inline]
    fn energy(&mut self, x: Stereo) -> f64 {
        let y = self.shelf.run(
            x.map(f64::from),
            [
                1.535_124_859_586_97,
                -2.691_696_189_406_38,
                1.198_392_810_852_85,
                -1.690_659_293_182_41,
                0.732_480_774_215_85,
            ],
        );
        let [l, r] = self.high.run(
            y,
            [1.0, -2.0, 1.0, -1.990_047_454_833_98, 0.990_072_250_366_21],
        );
        l * l + r * r
    }
}

// Q13 taps, unity gain at the interpolated rate. Accumulate all four
// phases together so the optimizer can vectorize across them.
const TAPS: [[f32; 4]; 12] = [
    [14., -239., -155., -68.],
    [90., 240., 271., 122.],
    [-161., -424., -477., -218.],
    [272., 730., 832., 390.],
    [-487., -1364., -1641., -838.],
    [1125., 3810., 6388., 7964.],
    [7964., 6388., 3810., 1125.],
    [-838., -1641., -1364., -487.],
    [390., 832., 730., 272.],
    [-218., -477., -424., -161.],
    [122., 271., 240., 90.],
    [-68., -155., -239., 14.],
];

#[derive(Default)]
struct TruePeak {
    delay: [Stereo; 12],
}

impl TruePeak {
    #[inline]
    fn sample(&mut self, sample: Stereo, maxima: &mut Stereo) {
        self.delay.copy_within(1.., 0);
        self.delay[11] = sample;
        let mut y = [[0.0; 4]; 2];
        for (pair, taps) in self.delay.iter().zip(TAPS) {
            for c in 0..2 {
                for (value, tap) in y[c].iter_mut().zip(taps) {
                    *value += pair[c] * tap;
                }
            }
        }
        for c in 0..2 {
            let real = y[c].iter().fold(0.0_f32, |peak, x| peak.max(x.abs())) / 8192.0;
            maxima[c] = maxima[c].max(real).max(sample[c].abs());
        }
    }
}

fn db(energy: f64) -> f64 {
    -0.691 + 10.0 * energy.log10()
}

#[derive(Default, Copy, Clone)]
struct Sum {
    total: f64,
    count: u64,
}

impl Sum {
    #[allow(clippy::cast_precision_loss)]
    fn mean(self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total / self.count as f64
        }
    }
    fn add(&mut self, energy: f64) {
        self.count += 1;
        self.total += energy;
    }
}

#[derive(Default, Clone)]
struct Bucket {
    generation: u64,
    sum: Sum,
}

// Running suffix sums by 0.01 LU, preserving unquantized energies.
// The relative gate has 0.01 LU resolution. The cost is logarithmic
// in the fixed bin count, independent of programme duration. Reset
// invalidates the tree in O(1) even during an eight-hour transmission.
struct Integrated {
    tree: Box<[Bucket]>,
    all: Sum,
    generation: u64,
    reading: f64,
}

impl Integrated {
    fn new() -> Self {
        Self {
            tree: vec![Bucket::default(); 16_385].into_boxed_slice(),
            all: Sum::default(),
            generation: 1,
            reading: f64::NEG_INFINITY,
        }
    }

    fn reset(&mut self) {
        self.all = Sum::default();
        self.generation += 1;
        self.reading = f64::NEG_INFINITY;
    }

    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    fn bucket(lufs: f64) -> usize {
        // Bin 1 holds the loudest blocks. Only the threshold is binned.
        16_384 - (((lufs - ABSOLUTE) * 100.0).round() as usize).min(16_383)
    }

    fn submit(&mut self, energy: f64) {
        let loudness = db(energy);
        if loudness <= ABSOLUTE {
            return;
        }
        self.all.add(energy);
        let mut i = Self::bucket(loudness);
        while let Some(node) = self.tree.get_mut(i) {
            if node.generation != self.generation {
                node.generation = self.generation;
                node.sum = Sum::default();
            }
            node.sum.add(energy);
            i += i & i.wrapping_neg();
        }
        let threshold = db(self.all.mean()) - 10.0;
        if threshold <= ABSOLUTE {
            self.reading = db(self.all.mean());
            return;
        }
        let mut gated = Sum::default();
        let mut i = Self::bucket(threshold).saturating_sub(1).max(1);
        while i > 0 {
            let node = &self.tree[i];
            if node.generation == self.generation {
                gated.total += node.sum.total;
                gated.count += node.sum.count;
            }
            i &= i - 1;
        }
        self.reading = db(gated.mean());
    }
}

// One hundred millisecond hops with a 75% overlap of 400 ms windows.
struct Window<const N: usize> {
    bins: [f64; N],
    pos: usize,
    filled: usize,
    partial: f64,
    samples: usize,
}

impl<const N: usize> Default for Window<N> {
    fn default() -> Self {
        Self {
            bins: [0.0; N],
            pos: 0,
            filled: 0,
            partial: 0.0,
            samples: 0,
        }
    }
}

impl<const N: usize> Window<N> {
    #[inline]
    fn push(&mut self, energy: f64) -> bool {
        self.partial += energy;
        self.samples += 1;
        if self.samples < HOP {
            return false;
        }
        self.bins[self.pos] = self.partial / 4800.0;
        self.pos = (self.pos + 1) % N;
        self.filled = (self.filled + 1).min(N);
        self.partial = 0.0;
        self.samples = 0;
        true
    }
    fn mean(&self, count: usize) -> f64 {
        if self.filled < count {
            return 0.0;
        }
        let sum: f64 = (0..count)
            .map(|i| self.bins[(self.pos + N - i - 1) % N])
            .sum();
        sum / f64::from(u32::try_from(count).unwrap_or(30))
    }
}

pub(super) struct Loudness {
    weight: Weight,
    peak: TruePeak,
    recent: Window<30>,
    blocks: Window<4>,
    integrated: Integrated,
}

impl Loudness {
    pub fn new() -> Self {
        Self {
            weight: Weight::default(),
            peak: TruePeak::default(),
            recent: Window::default(),
            blocks: Window::default(),
            integrated: Integrated::new(),
        }
    }

    pub fn reset(&mut self) {
        self.integrated.reset();
        self.blocks = Window::default();
    }

    #[allow(clippy::cast_possible_truncation)]
    pub fn process(&mut self, frames: &[Stereo], out: &mut AudioBusMetrics) {
        let mut peak = [0.0; 2];
        for &sample in frames {
            out.clipped_samples +=
                u64::from(sample[0].abs() > 1.0) + u64::from(sample[1].abs() > 1.0);
            self.peak.sample(sample, &mut peak);
            let power = self.weight.energy(sample);
            if self.recent.push(power) {
                out.momentary_lufs = db(self.recent.mean(4)) as f32;
                out.short_term_lufs = db(self.recent.mean(30)) as f32;
            }
            if self.blocks.push(power) && self.blocks.filled == 4 {
                self.integrated.submit(self.blocks.mean(4));
            }
        }
        self.weight.shelf.flush_denormals();
        self.weight.high.flush_denormals();
        out.true_peak_dbtp = peak.map(|p| 20.0 * p.log10());
        out.integrated_lufs = self.integrated.reading as f32;
    }
}
