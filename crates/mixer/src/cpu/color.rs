//! Working values are unclipped f32 BT.709 `Y'CbCr` in output code units.
//! The RGB matrix and offsets commute with the normalized Lanczos passes.
//! Keeping fractional code values through both filters avoids an intermediate
//! quantization, including for ten-bit input.

use skmix_core::{ColorMatrix, ColorRange, PixelFormat, VideoFormat};

use super::{Image, Pixel};
use crate::{HEIGHT, NV12_STRIDE, UYVY_STRIDE, WIDTH};

const KR: f32 = 0.2126;
const KB: f32 = 0.0722;
const KG: f32 = 1.0 - KR - KB;

pub(super) struct Conversion {
    black: f32,
    neutral: f32,
    y_gain: f32,
    chroma: [[f32; 2]; 3],
}

impl Conversion {
    pub(super) fn new(format: VideoFormat) -> Self {
        let ten_bit = format.pixel_format == PixelFormat::V210;
        let scale = if ten_bit { 4.0 } else { 1.0 };
        let (black, y_span, c_span) = match format.color_range {
            ColorRange::Limited => (16.0 * scale, 219.0 * scale, 224.0 * scale),
            ColorRange::Full if ten_bit => (0.0, 1023.0, 1023.0),
            ColorRange::Full => (0.0, 255.0, 255.0),
        };
        // Express the difference Y'709 - Y'source as a linear combination
        // of source Cb and Cr, then derive output Cb and Cr from that Y'.
        let (kr, kb) = match format.color_matrix {
            ColorMatrix::Bt601 => (0.299, 0.114),
            ColorMatrix::Bt709 => (KR, KB),
        };
        let b = 2.0 * (1.0 - kb);
        let r = 2.0 * (1.0 - kr);
        let ratio = KG / (1.0 - kr - kb);
        let dy_u = b * (KB - ratio * kb);
        let dy_v = r * (KR - ratio * kr);
        let us = 224.0 / (2.0 * (1.0 - KB) * c_span);
        let vs = 224.0 / (2.0 * (1.0 - KR) * c_span);
        Self {
            black,
            neutral: 128.0 * scale,
            y_gain: 219.0 / y_span,
            chroma: [
                [dy_u * 219.0 / c_span, dy_v * 219.0 / c_span],
                [(b - dy_u) * us, -dy_v * us],
                [-dy_u * vs, (r - dy_v) * vs],
            ],
        }
    }

    fn rgb(&self, r: u8, g: u8, b: u8) -> Pixel {
        let (r, g, b) = (f32::from(r), f32::from(g), f32::from(b));
        let y = KR * r + KG * g + KB * b;
        let chroma_scale = self.y_gain * (224.0 / 219.0);
        [
            16.0 + (y - self.black) * self.y_gain,
            128.0 + (b - y) * (chroma_scale / (2.0 * (1.0 - KB))),
            128.0 + (r - y) * (chroma_scale / (2.0 * (1.0 - KR))),
        ]
    }

    // Both luma samples in a 4:2:2 pair have the same chroma correction.
    fn pair(&self, dest: &mut [Pixel], y0: f32, u: f32, y1: f32, v: f32) {
        let u = u - self.neutral;
        let v = v - self.neutral;
        let delta = |[a, b]: [f32; 2]| a * u + b * v;
        let offset = 16.0 + delta(self.chroma[0]);
        let cb = 128.0 + delta(self.chroma[1]);
        let cr = 128.0 + delta(self.chroma[2]);
        dest[0] = [(y0 - self.black) * self.y_gain + offset, cb, cr];
        dest[1] = [(y1 - self.black) * self.y_gain + offset, cb, cr];
    }

    pub(super) fn row(&self, image: &Image, y: usize, dest: &mut [Pixel]) {
        let row = image.line(0, y);
        match image.format.pixel_format {
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
                let red = if image.format.pixel_format == PixelFormat::Rgba8 {
                    0
                } else {
                    2
                };
                for (target, src) in dest.iter_mut().zip(row.chunks_exact(4)) {
                    *target = self.rgb(src[red], src[1], src[2 - red]);
                }
            }
            PixelFormat::Nv12 => {
                let uv = image.line(1, y / 2);
                for ((target, luma), chroma) in dest
                    .chunks_exact_mut(2)
                    .zip(row.chunks_exact(2))
                    .zip(uv.chunks_exact(2))
                {
                    self.pair(
                        target,
                        luma[0].into(),
                        chroma[0].into(),
                        luma[1].into(),
                        chroma[1].into(),
                    );
                }
            }
            PixelFormat::Uyvy422 | PixelFormat::Yuyv422 => {
                let l = usize::from(image.format.pixel_format == PixelFormat::Uyvy422);
                for (target, src) in dest.chunks_exact_mut(2).zip(row.chunks_exact(4)) {
                    self.pair(
                        target,
                        src[l].into(),
                        src[1 - l].into(),
                        src[l + 2].into(),
                        src[3 - l].into(),
                    );
                }
            }
            PixelFormat::V210 => {
                for (target, group) in dest.chunks_mut(6).zip(row.chunks_exact(16)) {
                    for (dst, [y0, cb, y1, cr]) in target.chunks_exact_mut(2).zip(v210(group)) {
                        self.pair(dst, y0.into(), cb.into(), y1.into(), cr.into());
                    }
                }
            }
        }
    }
}

/// Four little-endian words carry three pairs, with two spare bits per word.
#[allow(clippy::cast_possible_truncation)]
fn v210(src: &[u8]) -> [[u16; 4]; 3] {
    let word = |i: usize| u32::from_le_bytes(src[i..i + 4].try_into().unwrap());
    let (a, b, c, d) = (word(0), word(4), word(8), word(12));
    let bits = |w: u32, shift: u32| ((w >> shift) & 1023) as u16;
    [
        [bits(a, 10), bits(a, 0), bits(b, 0), bits(a, 20)],
        [bits(b, 20), bits(b, 10), bits(c, 10), bits(c, 0)],
        [bits(d, 0), bits(c, 20), bits(d, 20), bits(d, 10)],
    ]
}

fn threshold(x: usize, y: usize) -> f32 {
    const BAYER: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    (f32::from(BAYER[(y & 3) * 4 + (x & 3)]) + 0.5) / 16.0
}

// Clamp before narrowing; codes are positive so truncation implements floor.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn quantize(code: f32, bias: f32, maximum: f32) -> u8 {
    (code + bias).clamp(16.0, maximum) as u8
}

pub(super) fn pack(pixels: &[Pixel], nv12: &mut [u8], mut uyvy: Option<&mut [u8]>) {
    let width = WIDTH as usize;
    let (y_plane, uv_plane) = nv12.split_at_mut(NV12_STRIDE * HEIGHT as usize);
    for (row, block) in pixels.chunks_exact(2 * width).enumerate() {
        let (top, bottom) = block.split_at(width);
        let (y0, y1) =
            y_plane[2 * row * NV12_STRIDE..][..2 * NV12_STRIDE].split_at_mut(NV12_STRIDE);
        let uv = &mut uv_plane[row * NV12_STRIDE..][..NV12_STRIDE];
        y0[width..].fill(0);
        y1[width..].fill(0);
        uv[width..].fill(0);
        for x in (0..width).step_by(2) {
            let (a, b, c, d) = (top[x], top[x + 1], bottom[x], bottom[x + 1]);
            y0[x] = quantize(a[0], threshold(x, row * 2), 235.0);
            y0[x + 1] = quantize(b[0], threshold(x + 1, row * 2), 235.0);
            y1[x] = quantize(c[0], threshold(x, row * 2 + 1), 235.0);
            y1[x + 1] = quantize(d[0], threshold(x + 1, row * 2 + 1), 235.0);
            let bias = threshold(x / 2, row);
            uv[x] = quantize((a[1] + b[1] + c[1] + d[1]) * 0.25, bias, 240.0);
            uv[x + 1] = quantize((a[2] + b[2] + c[2] + d[2]) * 0.25, bias, 240.0);
            if let Some(out) = uyvy.as_deref_mut() {
                let pos = row * 2 * UYVY_STRIDE + 2 * x;
                let bias = threshold(x / 2, row * 2);
                out[pos] = quantize((a[1] + b[1]) * 0.5, bias, 240.0);
                out[pos + 1] = y0[x];
                out[pos + 2] = quantize((a[2] + b[2]) * 0.5, bias, 240.0);
                out[pos + 3] = y0[x + 1];
                let pos = pos + UYVY_STRIDE;
                let bias = threshold(x / 2, row * 2 + 1);
                out[pos] = quantize((c[1] + d[1]) * 0.5, bias, 240.0);
                out[pos + 1] = y1[x];
                out[pos + 2] = quantize((c[2] + d[2]) * 0.5, bias, 240.0);
                out[pos + 3] = y1[x + 1];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v210_all_three_pairs_ignore_spare_bits_and_keep_low_bits() {
        // Twelve consecutive 10-bit fields. Nonzero reserved bits in each
        // word must not alter either of the adjacent samples.
        let fields = [0, 1, 2, 3, 511, 512, 513, 920, 928, 1021, 1022, 1023];
        let mut bytes = [0_u8; 16];
        for (src, dst) in fields.chunks_exact(3).zip(bytes.chunks_exact_mut(4)) {
            let word = 0xc000_0000_u32 | src[0] | (src[1] << 10) | (src[2] << 20);
            dst.copy_from_slice(&word.to_le_bytes());
        }
        assert_eq!(
            v210(&bytes),
            [[1, 0, 3, 2], [512, 511, 920, 513], [1021, 928, 1023, 1022]]
        );
    }
}
