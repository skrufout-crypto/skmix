use std::{mem::MaybeUninit, ptr, time::Instant};

use skmix_core::{AudioFormat, AudioFrame, FramePool, MediaError, Pts90k};

use super::{av, check, rescale, Frame, Time, TICKS};

const SAMPLES: Time = Time {
    num: 1,
    den: 48_000,
};
const SAMPLE_BYTES: usize = size_of::<[f32; 2]>();

pub(super) struct Audio {
    ctx: *mut av::SwrContext,
    format: Option<(i32, i32, i32)>,
    position: i64,
    sequence: u64,
    pending: bool,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            ctx: ptr::null_mut(),
            format: None,
            position: 0,
            sequence: 0,
            pending: false,
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // SAFETY: Audio uniquely owns its resampler, including any delayed
        // samples. The pointer can be null before the first audio frame.
        unsafe { av::swr_free(&raw mut self.ctx) };
    }
}

impl Audio {
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn prepare(
        &mut self,
        frame: &mut Frame,
        format: av::AVSampleFormat,
        pts: i64,
    ) -> Result<(), MediaError> {
        let data = frame.data();
        let key = (data.format, data.ch_layout.nb_channels, data.sample_rate);
        if data.format != format as i32
            || data.sample_rate <= 0
            || data.ch_layout.nb_channels <= 0
            || data.nb_samples <= 0
            || data.extended_data.is_null()
        {
            return Err(MediaError::UnsupportedFormat);
        }
        if let Some(active) = self.format {
            return if active == key {
                Ok(())
            } else {
                Err(MediaError::UnsupportedFormat)
            };
        }
        self.position = rescale(pts, TICKS, SAMPLES);
        let mut stereo = MaybeUninit::<av::AVChannelLayout>::uninit();
        // SAFETY: default initializes the output layout. swr copies both
        // layouts, including the live decoder frame's input channel map. The
        // temporary stereo layout is released even when allocation fails.
        let rc = unsafe {
            av::av_channel_layout_default(stereo.as_mut_ptr(), 2);
            let result = av::swr_alloc_set_opts2(
                &raw mut self.ctx,
                stereo.as_mut_ptr(),
                av::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                SAMPLES.den,
                &raw mut (*frame.0).ch_layout,
                format,
                key.2,
                0,
                ptr::null_mut(),
            );
            av::av_channel_layout_uninit(stereo.as_mut_ptr());
            result
        };
        check(rc, "allocate resampler")?;
        // SAFETY: Successful allocation transferred an exclusive context to self.
        let rc = unsafe { av::swr_init(self.ctx) };
        check(rc, "initialize resampler")?;
        self.format = Some(key);
        Ok(())
    }

    /// Keep a full output buffer's remainder in swr. Supplying the same valid
    /// planes with count zero continues conversion without flushing the filter.
    /// Only a true EOF passes a null input and drains the filter itself.
    pub(super) fn convert(
        &mut self,
        input: Option<&Frame>,
        pool: &FramePool,
    ) -> Result<Option<AudioFrame>, MediaError> {
        if self.format.is_none() {
            return Ok(None);
        }
        let Some(mut buffer) = pool.try_acquire() else {
            // Drop this block and delayed samples instead of retrying a full
            // pool indefinitely during pending output or at EOF. The next
            // decoded block establishes its own timestamp from the stream.
            *self = Self {
                sequence: self.sequence,
                ..Self::default()
            };
            return Err(MediaError::PoolExhausted);
        };
        let capacity =
            i32::try_from(buffer.len() / SAMPLE_BYTES).map_err(|_| MediaError::SizeOverflow)?;
        if capacity == 0 {
            return Err(MediaError::BufferTooSmall {
                required: SAMPLE_BYTES,
                available: buffer.len(),
            });
        }
        let (planes, count) = input.map_or((ptr::null_mut(), 0), |frame| {
            let data = frame.data();
            (
                data.extended_data.cast::<*const u8>(),
                if self.pending { 0 } else { data.nb_samples },
            )
        });
        let mut out = buffer.as_mut_slice().as_mut_ptr();
        // SAFETY: prepare validated the input frame's format, channel count
        // and rate. Its extended planes stay referenced during this call.
        // Output is one uniquely writable, aligned f32 stereo plane, bounded
        // by capacity. Neither the output nor input pointers are retained.
        let written = unsafe { av::swr_convert(self.ctx, &raw mut out, capacity, planes, count) };
        check(written, "resample audio")?;
        self.pending = written == capacity;
        if written == 0 {
            return Ok(None);
        }
        let start = self.position;
        self.position = start
            .checked_add(i64::from(written))
            .ok_or(MediaError::SizeOverflow)?;
        // libavcodec normally applies skip_samples. After a seek there may
        // still be a negative-timestamp prefix before the edit-list origin.
        let skip = start.saturating_neg().clamp(0, i64::from(written));
        if skip == i64::from(written) {
            return Ok(None);
        }
        let skip = usize::try_from(skip).map_err(|_| MediaError::SizeOverflow)?;
        let size = usize::try_from(written).map_err(|_| MediaError::SizeOverflow)?;
        if skip != 0 {
            buffer
                .as_mut_slice()
                .copy_within(skip * SAMPLE_BYTES..size * SAMPLE_BYTES, 0);
        }
        let pts = Pts90k(rescale(start.max(0), SAMPLES, TICKS));
        let frame = AudioFrame::new(
            buffer.into_shared(),
            AudioFormat::STEREO_48K,
            size - skip,
            pts,
            Instant::now(),
            self.sequence,
        )?;
        self.sequence += 1;
        Ok(Some(frame))
    }
}
