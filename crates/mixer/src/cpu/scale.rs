//! Pixel-centred, separable Lanczos-3 tables shared with the GPU backend.
//! Rows have a fixed pitch. Duplicate edge taps are folded into one sample.

/// Destination rectangle [left, top, width, height], rounded to nearest pixel.
pub(crate) fn fit(sw: u32, sh: u32, dw: u32, dh: u32) -> [u32; 4] {
    let round = |value: u64, divisor: u32| {
        u32::try_from((value + u64::from(divisor / 2)) / u64::from(divisor))
            .expect("scaled dimension is bounded by the destination")
            .max(1)
    };
    let horizontal = u64::from(sw) * u64::from(dh);
    let vertical = u64::from(sh) * u64::from(dw);
    let (width, height) = if horizontal >= vertical {
        (dw, round(vertical, sw))
    } else {
        (round(horizontal, sh), dh)
    };
    [(dw - width) / 2, (dh - height) / 2, width, height]
}

pub(crate) struct Axis {
    pub first: Vec<u32>,
    pub counts: Vec<u32>,
    pub taps: u32,
    pub weights: Vec<f32>,
}

fn kernel(distance: f64) -> f64 {
    if distance.abs() >= 3.0 {
        return 0.0;
    }
    if distance.abs() < f64::EPSILON {
        return 1.0;
    }
    let t = distance * std::f64::consts::PI;
    (t.sin() / t) * ((t / 3.0).sin() / (t / 3.0))
}

impl Axis {
    // The setup stage computes sinc in f64 and rounds once into f32 tables.
    // Coordinates are bounded by the validated source and output dimensions.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    pub(crate) fn new(src: u32, dst: u32) -> Self {
        let ratio = f64::from(src) / f64::from(dst);
        let stretch = ratio.max(1.0);
        let taps = if src == dst {
            1
        } else {
            (6 * src.max(dst)).div_ceil(dst)
        };
        let mut axis = Self {
            first: Vec::with_capacity(dst as usize),
            counts: Vec::with_capacity(dst as usize),
            taps,
            weights: vec![0.0; dst as usize * taps as usize],
        };
        let mut row = vec![0.0; taps as usize];
        for (x, weights) in (0..dst).zip(axis.weights.chunks_exact_mut(taps as usize)) {
            let center = (f64::from(x) + 0.5) * ratio - 0.5;
            let start = if src == dst {
                x as i32
            } else {
                (center - 3.0 * stretch).floor() as i32 + 1
            };
            let clamp = |p: i32| u32::try_from(p.clamp(0, src as i32 - 1)).unwrap();
            let first = clamp(start);
            let count = clamp(start + taps as i32 - 1) - first + 1;
            row.fill(0.0);
            for sample in start..start + taps as i32 {
                let slot = (clamp(sample) - first) as usize;
                row[slot] += kernel((f64::from(sample) - center) / stretch);
            }
            let sum: f64 = row.iter().sum();
            for (dst, weight) in weights.iter_mut().zip(&row) {
                *dst = (weight / sum) as f32;
            }
            axis.first.push(first);
            axis.counts.push(count);
        }
        axis
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_the_entire_image() {
        assert_eq!(fit(1280, 720, 1920, 1080), [0, 0, 1920, 1080]);
        assert_eq!(fit(4, 3, 1920, 1080), [240, 0, 1440, 1080]);
        assert_eq!(fit(16, 5, 1920, 1080), [0, 240, 1920, 600]);
        assert_eq!(fit(1, 8192, 1920, 1080), [959, 0, 1, 1080]);
    }

    #[test]
    fn constant_images_survive_extreme_scales_and_edges() {
        for (src, dst) in [(1, 10), (8192, 1), (12, 12), (1280, 1920), (4096, 1920)] {
            let axis = Axis::new(src, dst);
            for (i, row) in axis.weights.chunks_exact(axis.taps as usize).enumerate() {
                assert!(axis.first[i] + axis.counts[i] <= src);
                assert!(axis.counts[i] <= axis.taps);
                let sum: f64 = row.iter().copied().map(f64::from).sum();
                assert!((sum - 1.0).abs() < 1e-6);
                assert!(row[axis.counts[i] as usize..].iter().all(|&x| x == 0.0));
            }
        }
    }
}
