//! Independent double-precision references. PSNR includes every active byte
//! of the NV12 image, excluding both planes' alignment padding.

use super::pattern::{bar, chart, wave};
use mixer::{ProgramFrame, HEIGHT, WIDTH};
use skmix_core::{ColorMatrix, ColorRange, PixelFormat, VideoFormat, VideoFrame};

fn row(frame: &VideoFrame, plane: usize, y: usize) -> &[u8] {
    let pitch = frame.strides[plane];
    let pos = frame.plane_offsets[plane] + y * pitch;
    &frame.buffer.as_slice()[pos..pos + pitch]
}

#[derive(Default)]
struct ErrorSum {
    squared: f64,
    peak: f64,
    count: u32,
}

impl ErrorSum {
    fn add(&mut self, actual: u8, reference: f64) {
        let diff = f64::from(actual) - reference;
        self.peak = self.peak.max(diff.abs());
        self.squared += diff * diff;
        self.count += 1;
    }

    fn psnr(&self) -> f64 {
        10.0 * (255.0 * 255.0 * f64::from(self.count) / self.squared).log10()
    }
}

pub(super) fn detail(label: &str, pixel: PixelFormat, program: &ProgramFrame) {
    let mut error = ErrorSum::default();
    let mut packed_error = ErrorSum::default();
    let mut high = [0_u32; 3];
    let mut levels = [false; 256];
    let unit = if pixel == PixelFormat::V210 {
        0.25
    } else {
        1.0
    };
    let expected = |x, y| chart(pixel, x, y).map(|code| f64::from(code) * unit);
    for y in 0..HEIGHT as usize {
        let luma = row(&program.nv12, 0, y);
        let uv = row(&program.nv12, 1, y / 2);
        let packed = row(program.uyvy.as_ref().unwrap(), 0, y);
        for x in 0..WIDTH as usize {
            let [target, cb, cr] = expected(x, y);
            let value = luma[x];
            assert!((16..=235).contains(&value));
            error.add(value, target);
            packed_error.add(packed[2 * x + 1], target);
            if y < 384 {
                levels[usize::from(value)] = true;
            } else if y < 512 && pixel == PixelFormat::V210 {
                assert!(matches!(value, 116 | 117));
                high[x / 640] += u32::from(value == 117);
            } else if (512..768).contains(&y) {
                assert_eq!(
                    value,
                    if (x ^ y) & 1 == 0 { 16 } else { 235 },
                    "1:1 line at {x},{y}"
                );
            }
            if x % 2 == 0 {
                packed_error.add(packed[2 * x], cb);
                packed_error.add(packed[2 * x + 2], cr);
                if y % 2 == 0 {
                    let [_, cb2, cr2] = expected(x, y + 1);
                    assert!((16..=240).contains(&uv[x]) && (16..=240).contains(&uv[x + 1]));
                    error.add(uv[x], (cb + cb2) * 0.5);
                    error.add(uv[x + 1], (cr + cr2) * 0.5);
                }
            }
        }
    }
    assert!(
        levels[16..=235].iter().all(|&seen| seen),
        "gradient has missing levels"
    );
    if pixel == PixelFormat::V210 {
        // The three constant patches represent 116.25, 116.50 and 116.75.
        // Quantization without dithering would produce fractions 0 or 1.
        let fractions = high.map(|n| f64::from(n) / (640.0 * 128.0));
        println!("{label} V210 dither fractions={fractions:?}");
        for (observed, expected) in fractions.into_iter().zip([0.25, 0.5, 0.75]) {
            assert!((observed - expected).abs() <= 0.08);
        }
    }
    println!(
        "{label} {pixel:?} 1080p 1:1 NV12 PSNR={:.4} dB max={:.4} UYVY PSNR={:.4} dB max={:.4}",
        error.psnr(),
        error.peak,
        packed_error.psnr(),
        packed_error.peak
    );
    assert_eq!(error.count, WIDTH * HEIGHT * 3 / 2);
    assert_eq!(packed_error.count, WIDTH * HEIGHT * 2);
    for result in [error, packed_error] {
        assert!(result.psnr() >= 45.0);
        assert!(result.peak <= 1.0);
    }
}

// Use an explicit Y'CbCr -> R'G'B' -> Y'CbCr transform here, independent
// of the fused matrix used by the CPU renderer.
fn reference(format: VideoFormat, index: usize) -> [f64; 3] {
    let samples = bar(format, index).map(f64::from);
    let ten_bit = format.pixel_format == PixelFormat::V210;
    let (black, neutral, y_span, c_span) = match (format.color_range, ten_bit) {
        (ColorRange::Limited, false) => (16.0, 128.0, 219.0, 224.0),
        (ColorRange::Limited, true) => (64.0, 512.0, 876.0, 896.0),
        (ColorRange::Full, false) => (0.0, 128.0, 255.0, 255.0),
        (ColorRange::Full, true) => (0.0, 512.0, 1023.0, 1023.0),
    };
    let [red, green, blue] =
        if matches!(format.pixel_format, PixelFormat::Rgba8 | PixelFormat::Bgra8) {
            samples.map(|v| (v - black) / y_span)
        } else {
            let (kr, kb) = match format.color_matrix {
                ColorMatrix::Bt601 => (0.299, 0.114),
                ColorMatrix::Bt709 => (0.2126, 0.0722),
            };
            let luma = (samples[0] - black) / y_span;
            let red = luma + 2.0 * (1.0 - kr) * (samples[2] - neutral) / c_span;
            let blue = luma + 2.0 * (1.0 - kb) * (samples[1] - neutral) / c_span;
            [red, (luma - kr * red - kb * blue) / (1.0 - kr - kb), blue]
        };
    let y = 0.2126 * red + 0.7152 * green + 0.0722 * blue;
    [
        (16.0 + 219.0 * y).clamp(16.0, 235.0),
        (128.0 + 112.0 * (blue - y) / 0.9278).clamp(16.0, 240.0),
        (128.0 + 112.0 * (red - y) / 0.7874).clamp(16.0, 240.0),
    ]
}

pub(super) fn bars(format: VideoFormat, program: &ProgramFrame) -> f64 {
    let mut max_bias = 0.0_f64;
    for index in 0..8 {
        let mut sum = [0_u32; 6];
        let target = reference(format, index);
        for y in 0..8 {
            let luma = row(&program.nv12, 0, y);
            let uv = row(&program.nv12, 1, y / 2);
            let packed = row(program.uyvy.as_ref().unwrap(), 0, y);
            let pos = index * 240 + 112;
            for x in pos..pos + 8 {
                let pair = x & !1;
                let values = [
                    luma[x],
                    uv[pair],
                    uv[pair + 1],
                    packed[2 * x + 1],
                    packed[2 * pair],
                    packed[2 * pair + 2],
                ];
                for (i, code) in values.into_iter().enumerate() {
                    sum[i] += u32::from(code);
                    assert!(
                        (f64::from(code) - target[i % 3]).abs() <= 1.15,
                        "{format:?} bar={index} target={target:?} got={values:?}"
                    );
                }
            }
        }
        for (i, total) in sum.into_iter().enumerate() {
            max_bias = max_bias.max((f64::from(total) / 64.0 - target[i % 3]).abs());
        }
    }
    assert!(max_bias <= 0.2, "{format:?} bias={max_bias}");
    max_bias
}

#[allow(clippy::cast_possible_truncation)]
fn reference_axis(src: u32, dst: u32) -> Vec<f64> {
    let ratio = f64::from(src) / f64::from(dst);
    let stretch = ratio.max(1.0);
    let radius = (stretch * 3.0).ceil() as i32;
    let sinc = |x: f64| if x.abs() < 1e-12 { 1.0 } else { x.sin() / x };
    (0..dst)
        .map(|pos| {
            let center = (f64::from(pos) + 0.5) * ratio - 0.5;
            let mut weight = 0.0;
            let mut total = 0.0;
            for k in -radius..=radius {
                let sample = center.floor() as i32 + k;
                let delta = (center - f64::from(sample)) / stretch;
                if delta.abs() < 3.0 {
                    let x = std::f64::consts::PI * delta;
                    let tap = sinc(x) * sinc(x / 3.0);
                    let clamp = sample.clamp(0, i32::try_from(src - 1).unwrap());
                    total += tap * f64::from(wave(usize::try_from(clamp).unwrap()));
                    weight += tap;
                }
            }
            total / weight
        })
        .collect()
}

pub(super) fn lines(label: &str, src: VideoFormat, output: &VideoFrame) {
    let columns = reference_axis(src.width, WIDTH);
    let rows = reference_axis(src.height, HEIGHT);
    let mut err = ErrorSum::default();
    for (y, vertical) in rows.iter().enumerate() {
        for (&code, horizontal) in row(output, 0, y).iter().zip(&columns) {
            let expected = 125.0 + 55.0 * horizontal + 32.0 * vertical;
            err.add(code, expected.clamp(16.0, 235.0));
        }
    }
    println!(
        "{label} Lanczos3 {}p -> 1080p luma PSNR={:.4} dB max={:.4}",
        src.height,
        err.psnr(),
        err.peak
    );
    assert!(err.psnr() >= 45.0 && err.peak <= 1.35);
}

pub(super) fn aspect(output: &VideoFrame, margins: (usize, usize)) {
    let (left, top) = margins;
    for y in 0..HEIGHT as usize {
        let luma = row(output, 0, y);
        for (x, &value) in luma[..WIDTH as usize].iter().enumerate() {
            let inside = (left..WIDTH as usize - left).contains(&x)
                && (top..HEIGHT as usize - top).contains(&y);
            assert_eq!(
                value,
                if inside { 235 } else { 16 },
                "wrong letterbox at {x},{y}"
            );
        }
    }
}

pub(super) fn export(name: &str, output: &VideoFrame) {
    let Some(dir) = std::env::var_os("SKMIX_COLOR_PNG_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let image = image::RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
        let (x, y) = (x as usize, y as usize);
        let uv = row(output, 1, y / 2);
        let luma = (f64::from(row(output, 0, y)[x]) - 16.0) / 219.0;
        let red = luma + 1.5748 * (f64::from(uv[x | 1]) - 128.0) / 224.0;
        let blue = luma + 1.8556 * (f64::from(uv[x & !1]) - 128.0) / 224.0;
        let green = (luma - 0.2126 * red - 0.0722 * blue) / 0.7152;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        image::Rgb([red, green, blue].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8))
    });
    image.save(dir.join(format!("{name}.png"))).unwrap();
}
