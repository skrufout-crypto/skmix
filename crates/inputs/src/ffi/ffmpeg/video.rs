use std::time::Instant;

use skmix_core::{
    ColorMatrix, ColorRange, FramePool, MediaError, PixelFormat, PlaneLayout, Pts90k, VideoFormat,
    VideoFrame, BUFFER_ALIGNMENT,
};

use super::{av, codec, Codec, Frame};

type Pix = av::AVPixelFormat;
type Space = av::AVColorSpace;
type Range = av::AVColorRange;

fn matrix(frame: Space, stream: Space, height: u32) -> ColorMatrix {
    for space in [frame, stream] {
        match space {
            Space::AVCOL_SPC_BT709 => return ColorMatrix::Bt709,
            Space::AVCOL_SPC_BT470BG | Space::AVCOL_SPC_SMPTE170M => return ColorMatrix::Bt601,
            _ => {}
        }
    }
    if height >= 720 {
        ColorMatrix::Bt709
    } else {
        ColorMatrix::Bt601
    }
}

fn range(frame: Range, stream: Range, jpeg: bool) -> ColorRange {
    for value in [frame, stream] {
        match value {
            Range::AVCOL_RANGE_JPEG => return ColorRange::Full,
            Range::AVCOL_RANGE_MPEG => return ColorRange::Limited,
            _ => {}
        }
    }
    if jpeg {
        ColorRange::Full
    } else {
        ColorRange::Limited
    }
}

pub(super) fn convert(
    codec: &Codec,
    frame: &Frame,
    staging: &mut Frame,
    pool: &FramePool,
    pts: Pts90k,
    sequence: u64,
) -> Result<VideoFrame, MediaError> {
    let image = if codec::hardware(frame) {
        codec::download(frame, staging)?;
        staging.data()
    } else {
        frame.data()
    };
    let metadata = frame.data();
    let height = u32::try_from(image.height).map_err(|_| MediaError::UnsupportedFormat)?;
    let format = VideoFormat {
        width: u32::try_from(image.width).map_err(|_| MediaError::UnsupportedFormat)?,
        height,
        pixel_format: PixelFormat::Nv12,
        color_matrix: matrix(metadata.colorspace, codec.matrix, height),
        color_range: range(
            metadata.color_range,
            codec.range,
            image.format == Pix::AV_PIX_FMT_YUVJ420P as i32,
        ),
        source_fps: Some(f64::from(codec.rate.num) / f64::from(codec.rate.den)),
    };
    let layout = format.compute_layout(BUFFER_ALIGNMENT)?;
    let mut buffer = pool.try_acquire().ok_or(MediaError::PoolExhausted)?;
    let available = buffer.len();
    let target =
        buffer
            .as_mut_slice()
            .get_mut(..layout.total_bytes)
            .ok_or(MediaError::BufferTooSmall {
                required: layout.total_bytes,
                available,
            })?;
    copy_nv12(image, target, layout, format.width as usize)?;
    VideoFrame::new(
        buffer.into_shared(),
        format,
        BUFFER_ALIGNMENT,
        pts,
        Instant::now(),
        sequence,
    )
}

fn copy_nv12(
    image: &av::AVFrame,
    target: &mut [u8],
    layout: PlaneLayout,
    width: usize,
) -> Result<(), MediaError> {
    let packed = image.format == Pix::AV_PIX_FMT_NV12 as i32;
    if !packed
        && image.format != Pix::AV_PIX_FMT_YUV420P as i32
        && image.format != Pix::AV_PIX_FMT_YUVJ420P as i32
    {
        return Err(MediaError::UnsupportedFormat);
    }
    let (luma, chroma) = target.split_at_mut(layout.plane_offsets[1]);
    let row = |plane: usize, y: usize, bytes: usize| {
        let stride = image.linesize[plane];
        if image.data[plane].is_null() || (stride.unsigned_abs() as usize) < bytes {
            return Err(MediaError::UnsupportedFormat);
        }
        let offset = isize::try_from(y)
            .map_err(|_| MediaError::SizeOverflow)?
            .checked_mul(stride as isize)
            .ok_or(MediaError::SizeOverflow)?;
        // SAFETY: The live decoded frame owns the validated 4:2:0 planes. The
        // exact layout below limits row indices to height (Y) or height/2 (UV).
        // Negative stride is relative to the first display row. Only initialized
        // pixels are borrowed, without any padding, on the decoder thread.
        Ok(unsafe { std::slice::from_raw_parts(image.data[plane].offset(offset), bytes) })
    };
    for (y, dest) in luma.chunks_exact_mut(layout.strides[0]).enumerate() {
        dest[..width].copy_from_slice(row(0, y, width)?);
        dest[width..].fill(0);
    }
    for (y, dest) in chroma.chunks_exact_mut(layout.strides[1]).enumerate() {
        if packed {
            dest[..width].copy_from_slice(row(1, y, width)?);
        } else {
            let u = row(1, y, width / 2)?;
            let v = row(2, y, width / 2)?;
            for (pair, (&u, &v)) in dest[..width].chunks_exact_mut(2).zip(u.iter().zip(v)) {
                pair[0] = u;
                pair[1] = v;
            }
        }
        dest[width..].fill(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_luma_stride_and_padded_chroma_pack_to_nv12() {
        let mut y = [5u8, 6, 7, 8, 99, 99, 1, 2, 3, 4, 99, 99];
        let mut u = [11u8, 12, 99];
        let mut v = [13u8, 14, 99];
        let mut uv = [11u8, 13, 12, 14, 99];
        let frame = Frame::new().unwrap();
        let mut descriptor = *frame.data();
        descriptor.width = 4;
        descriptor.height = 2;
        descriptor.data[0] = y.as_mut_ptr().wrapping_add(6);
        descriptor.linesize[0] = -6;
        descriptor.data[1] = u.as_mut_ptr();
        descriptor.data[2] = v.as_mut_ptr();
        descriptor.linesize[1] = 3;
        descriptor.linesize[2] = 3;
        let layout = PlaneLayout {
            strides: [8, 8, 0],
            plane_offsets: [0, 16, 0],
            total_bytes: 24,
        };
        for pix in [Pix::AV_PIX_FMT_YUV420P, Pix::AV_PIX_FMT_NV12] {
            descriptor.format = pix as i32;
            if pix == Pix::AV_PIX_FMT_NV12 {
                descriptor.data[1] = uv.as_mut_ptr();
                descriptor.linesize[1] = 5;
            }
            let mut out = [99; 24];
            copy_nv12(&descriptor, &mut out, layout, 4).unwrap();
            assert_eq!(&out[0..8], [1, 2, 3, 4, 0, 0, 0, 0]);
            assert_eq!(&out[8..16], [5, 6, 7, 8, 0, 0, 0, 0]);
            assert_eq!(&out[16..24], [11, 13, 12, 14, 0, 0, 0, 0]);
        }
    }

    #[test]
    fn frame_colour_precedes_stream_then_hd_and_sd_defaults() {
        let unknown = Space::AVCOL_SPC_UNSPECIFIED;
        assert_eq!(matrix(unknown, unknown, 720), ColorMatrix::Bt709);
        assert_eq!(matrix(unknown, unknown, 576), ColorMatrix::Bt601);
        assert_eq!(
            matrix(unknown, Space::AVCOL_SPC_SMPTE170M, 1080),
            ColorMatrix::Bt601
        );
        assert_eq!(
            matrix(Space::AVCOL_SPC_BT709, Space::AVCOL_SPC_BT470BG, 576),
            ColorMatrix::Bt709
        );
        let auto = Range::AVCOL_RANGE_UNSPECIFIED;
        assert_eq!(range(auto, auto, false), ColorRange::Limited);
        assert_eq!(range(auto, auto, true), ColorRange::Full);
        assert_eq!(
            range(Range::AVCOL_RANGE_JPEG, Range::AVCOL_RANGE_MPEG, false),
            ColorRange::Full
        );
    }
}
