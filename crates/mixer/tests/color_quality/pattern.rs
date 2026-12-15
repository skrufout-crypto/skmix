//! Deterministic source tables in their native wire layouts. Padding is
//! poisoned so a hard-coded stride or an extra pixel is visible on output.

use std::time::Instant;

use skmix_core::{
    ColorMatrix, ColorRange, FramePool, PixelFormat, Pts90k, VideoFormat, VideoFrame,
};

#[derive(Clone, Copy)]
pub(super) enum Pattern {
    Chart,
    Bars,
    Lines,
    White,
}

pub(super) fn format(pixel_format: PixelFormat, width: u32, height: u32) -> VideoFormat {
    VideoFormat {
        width,
        height,
        pixel_format,
        color_matrix: ColorMatrix::Bt709,
        color_range: ColorRange::Limited,
        source_fps: Some(60.0),
    }
}

/// One image contains a ramp, three 1/4-code test patches, a Nyquist
/// checkerboard, legal 709 colour bars, and alternating chroma rows.
pub(super) fn chart(pixel: PixelFormat, x: usize, y: usize) -> [u16; 3] {
    const BARS: [[u16; 3]; 8] = [
        [235, 128, 128],
        [219, 16, 138],
        [188, 154, 16],
        [173, 42, 26],
        [78, 214, 230],
        [63, 102, 240],
        [32, 240, 118],
        [16, 128, 128],
    ];
    let codes = match y {
        0..384 => [64 + u16::try_from(x * 876 / 1919).unwrap(), 512, 512],
        384..512 => [465 + u16::try_from(x / 640).unwrap(), 512, 512],
        512..768 => [if (x ^ y) & 1 == 0 { 64 } else { 940 }, 512, 512],
        768..1024 => BARS[x / 240].map(|n| n * 4),
        _ => {
            let line = if pixel == PixelFormat::Nv12 { y / 2 } else { y };
            if line & 1 == 0 {
                [512, 400, 700]
            } else {
                [512, 736, 200]
            }
        }
    };
    if pixel == PixelFormat::V210 {
        codes
    } else {
        codes.map(|n| n / 4)
    }
}

/// Deliberately uneven red/blue and Cb/Cr levels distinguish all byte orders.
pub(super) fn bar(format: VideoFormat, index: usize) -> [u16; 3] {
    let rgb = matches!(format.pixel_format, PixelFormat::Rgba8 | PixelFormat::Bgra8);
    let limited = format.color_range == ColorRange::Limited;
    let (lo, hi) = if limited { (16, 235) } else { (0, 255) };
    if rgb {
        return [
            [lo; 3],
            [hi; 3],
            [hi, lo, lo],
            [lo, hi, lo],
            [lo, lo, hi],
            [73, 126, 185],
            [201, 70, 121],
            [40, 89, 181],
        ][index];
    }
    let triplet = [
        [lo, 128, 128],
        [hi, 128, 128],
        [66, 100, 191],
        [145, 72, 48],
        [39, 202, 119],
        [104, 110, 97],
        [178, 136, 188],
        [87, 177, 71],
    ][index];
    if format.pixel_format != PixelFormat::V210 {
        return triplet;
    }
    match index {
        1 if !limited => [1023, 512, 512],
        0 | 1 => triplet.map(|n| n * 4),
        _ => [4 * triplet[0] + 1, 4 * triplet[1] + 2, 4 * triplet[2] + 3],
    }
}

pub(super) fn wave(position: usize) -> i16 {
    if position % 11 < 3 {
        1
    } else {
        -1
    }
}

fn pixel(pattern: Pattern, fmt: VideoFormat, x: usize, y: usize) -> [u16; 3] {
    match pattern {
        Pattern::Chart => chart(fmt.pixel_format, x, y),
        Pattern::Bars => bar(fmt, x * 8 / fmt.width as usize),
        Pattern::Lines => [
            u16::try_from(125 + 55 * wave(x) + 32 * wave(y)).unwrap(),
            128,
            128,
        ],
        Pattern::White => [235, 128, 128],
    }
}

fn pack_v210(dst: &mut [u8], samples: [[u16; 3]; 6]) {
    let [[y0, u0, v0], [y1, _, _], [y2, u2, v2], [y3, _, _], [y4, u4, v4], [y5, _, _]] = samples;
    // Both high bits deliberately set in each word. The decoder must mask them.
    for (out, codes) in
        dst.chunks_exact_mut(4)
            .zip([[u0, y0, v0], [y1, u2, y2], [v2, y3, u4], [y4, v4, y5]])
    {
        let [lo, mid, hi] = codes.map(u32::from);
        out.copy_from_slice(&(0xc000_0000 | lo | (mid << 10) | (hi << 20)).to_le_bytes());
    }
}

pub(super) fn source(fmt: VideoFormat, pattern: Pattern) -> VideoFrame {
    let layout = fmt.compute_layout(256).unwrap();
    let pool = FramePool::new("quality input", 1, layout.total_bytes);
    let mut lease = pool.try_acquire().unwrap();
    let bytes = lease.as_mut_slice();
    bytes.fill(0xed);
    let width = fmt.width as usize;
    for y in 0..fmt.height as usize {
        let start = y * layout.strides[0];
        let value = |x| pixel(pattern, fmt, x, y);
        let as_byte = |x| value(x).map(|n| u8::try_from(n).unwrap());
        match fmt.pixel_format {
            PixelFormat::Nv12 => {
                for x in 0..width {
                    let [luma, cb, cr] = as_byte(x);
                    bytes[start + x] = luma;
                    if (y | x) & 1 == 0 {
                        let offset = layout.plane_offsets[1] + (y / 2) * layout.strides[1] + x;
                        bytes[offset..offset + 2].copy_from_slice(&[cb, cr]);
                    }
                }
            }
            PixelFormat::V210 => {
                for x in (0..width).step_by(6) {
                    let offset = start + x / 6 * 16;
                    pack_v210(
                        &mut bytes[offset..offset + 16],
                        std::array::from_fn(|i| value((x + i).min(width - 1))),
                    );
                }
            }
            PixelFormat::Uyvy422 | PixelFormat::Yuyv422 => {
                for x in (0..width).step_by(2) {
                    let [luma, cb, cr] = as_byte(x);
                    let next = as_byte(x + 1)[0];
                    let pair = if fmt.pixel_format == PixelFormat::Uyvy422 {
                        [cb, luma, cr, next]
                    } else {
                        [luma, cb, next, cr]
                    };
                    let pos = start + 2 * x;
                    bytes[pos..pos + 4].copy_from_slice(&pair);
                }
            }
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                for x in 0..width {
                    let [red, green, blue] = as_byte(x);
                    let alpha = if x % 2 == 0 { 0 } else { 255 };
                    let rgba = if fmt.pixel_format == PixelFormat::Rgba8 {
                        [red, green, blue, alpha]
                    } else {
                        [blue, green, red, alpha]
                    };
                    let pos = start + 4 * x;
                    bytes[pos..pos + 4].copy_from_slice(&rgba);
                }
            }
        }
    }
    VideoFrame::new(lease.into_shared(), fmt, 256, Pts90k(0), Instant::now(), 0).unwrap()
}
