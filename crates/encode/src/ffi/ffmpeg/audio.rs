use super::{av, Codec};
use skmix_core::{AudioFormat, AudioFrame, EncodedPacket, MediaError, StreamKind};

const COUNT: usize = 1024;
const COUNT_I32: i32 = 1024;
const DURATION: i64 = 1920;
// At most 256 ms of synthetic PCM per correction. A larger clock jump
// must not block live video by making the worker encode seconds of silence.
const MAX_GAP: i128 = 12 * 1024;

/// One AAC-LC stream. The first input anchors the clock; subsequent packet
/// times are derived from sample counts, including codec priming and drain.
pub struct AudioEncoder {
    codec: Codec,
    fdk: bool,
    staging: [[f32; 2]; COUNT],
    filled: usize,
    position: i64,
    origin: Option<i64>,
    clipped: u64,
}

impl AudioEncoder {
    /// # Errors
    /// Rejects invalid bitrates or a build without a usable AAC encoder.
    pub fn new(kbps: u32) -> Result<Self, MediaError> {
        Self::with_fdk_priority(kbps, true)
    }

    /// Disable FDK preference to force the native `FFmpeg` AAC encoder.
    /// # Errors
    /// Rejects invalid bitrates or a build without a usable AAC encoder.
    pub fn with_fdk_priority(kbps: u32, prefer_fdk: bool) -> Result<Self, MediaError> {
        if !(128..=320).contains(&kbps) {
            return Err(MediaError::InvalidConfig(
                "AAC bitrate outside 128..320 kbps".into(),
            ));
        }
        if cfg!(feature = "gpl-codecs") && prefer_fdk {
            if let Ok(encoder) = Self::open(kbps, true) {
                return Ok(encoder);
            }
            tracing::info!("libfdk_aac unavailable, using native FFmpeg AAC");
        }
        Self::open(kbps, false)
    }

    fn open(kbps: u32, fdk: bool) -> Result<Self, MediaError> {
        let name = if fdk { c"libfdk_aac" } else { c"aac" };
        let mut codec = Codec::new(name, StreamKind::AudioAac)?;
        let fmt = if fdk {
            av::AVSampleFormat::AV_SAMPLE_FMT_S16
        } else {
            av::AVSampleFormat::AV_SAMPLE_FMT_FLTP
        };
        let context = codec.context();
        context.sample_rate = 48_000;
        context.sample_fmt = fmt;
        context.bit_rate = i64::from(kbps) * 1000;
        context.time_base = av::AVRational {
            num: 1,
            den: 48_000,
        };
        // SAFETY: Newly allocated context owns an initially empty layout.
        // The default stereo layout is released by avcodec_free_context.
        unsafe { av::av_channel_layout_default(&raw mut context.ch_layout, 2) };
        let frame = codec.frame();
        frame.format = fmt as i32;
        frame.nb_samples = COUNT_I32;
        frame.sample_rate = 48_000;
        // SAFETY: Frame has its own initially empty AVChannelLayout which
        // is independently released by av_frame_free.
        unsafe { av::av_channel_layout_default(&raw mut frame.ch_layout, 2) };
        if fdk {
            codec.set("afterburner", "1")?;
        }
        codec.open()?;
        if codec.context().frame_size != COUNT_I32 {
            return Err(MediaError::UnsupportedFormat);
        }
        Ok(Self {
            codec,
            fdk,
            staging: [[0.0; 2]; COUNT],
            filled: 0,
            position: 0,
            origin: None,
            clipped: 0,
        })
    }

    #[must_use]
    pub fn extradata(&self) -> &[u8] {
        &self.codec.header
    }
    #[must_use]
    pub const fn name(&self) -> &'static str {
        if self.fdk {
            "libfdk_aac"
        } else {
            "aac"
        }
    }
    #[must_use]
    pub const fn clipped_samples(&self) -> u64 {
        self.clipped
    }

    /// # Errors
    /// Returns malformed input, codec errors or a closed stream.
    pub fn encode(
        &mut self,
        frame: &AudioFrame,
        mut emit: impl FnMut(EncodedPacket),
    ) -> Result<(), MediaError> {
        if self.codec.flushed {
            return Err(MediaError::Disconnected);
        }
        if frame.format != AudioFormat::STEREO_48K || frame.num_samples_per_channel == 0 {
            return Err(MediaError::InvalidAudioFormat);
        }
        let size = frame
            .num_samples_per_channel
            .checked_mul(8)
            .ok_or(MediaError::SizeOverflow)?;
        let data = frame
            .buffer
            .as_slice()
            .get(..size)
            .ok_or(MediaError::InvalidAudioFormat)?;
        let overlap = self.align(frame.pts.0, &mut emit)?;
        for pair in data.chunks_exact(8).skip(overlap) {
            for (dest, bytes) in self.staging[self.filled]
                .iter_mut()
                .zip(pair.chunks_exact(4))
            {
                let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                *dest = if !value.is_finite() {
                    self.clipped += 1;
                    0.0
                } else if value.abs() > 1.0 {
                    self.clipped += 1;
                    value.clamp(-1.0, 1.0)
                } else {
                    value
                };
            }
            self.filled += 1;
            if self.filled == COUNT {
                self.submit(&mut emit)?;
            }
        }
        Ok(())
    }

    // The first sample of a dynamically subscribed track may fall inside
    // an AAC frame. Seed its partial block at the common grid boundary.
    pub(crate) fn align_grid(&mut self, origin: i64, first: i64) {
        let phase = (i128::from(first) - i128::from(origin)).rem_euclid(i128::from(DURATION));
        self.origin = Some(first.saturating_sub(i64::try_from(phase).unwrap_or_default()));
    }

    /// Round each absolute 90 kHz timestamp to the nearest 48 kHz sample
    /// relative to one fixed origin. Rounding block durations independently
    /// would accumulate drift for input sizes not divisible by eight.
    fn align(
        &mut self,
        pts: i64,
        emit: &mut impl FnMut(EncodedPacket),
    ) -> Result<usize, MediaError> {
        let origin = *self.origin.get_or_insert(pts);
        let target = ((i128::from(pts) - i128::from(origin)) * 8 + 7).div_euclid(15);
        let cursor = i128::from(self.position)
            + i128::try_from(self.filled).map_err(|_| MediaError::SizeOverflow)?;
        if target < cursor {
            return Ok(usize::try_from(cursor - target).unwrap_or(usize::MAX));
        }
        let next = i64::try_from(target).map_err(|_| MediaError::SizeOverflow)?;
        if target - cursor > MAX_GAP {
            // Finish any pre-gap samples at their original time. Skip only
            // whole AAC blocks, keeping subsequent PTS on the 1920-tick grid.
            self.pad_tail(emit)?;
            let block = i64::from(COUNT_I32);
            self.position += (next - self.position) / block * block;
        }
        let mut missing = usize::try_from(next - self.position)
            .map_err(|_| MediaError::SizeOverflow)?
            .checked_sub(self.filled)
            .ok_or(MediaError::SizeOverflow)?;
        while missing > 0 {
            let count = missing.min(COUNT - self.filled);
            self.staging[self.filled..self.filled + count].fill([0.0; 2]);
            self.filled += count;
            missing -= count;
            if self.filled == COUNT {
                self.submit(emit)?;
            }
        }
        Ok(0)
    }

    fn pad_tail(&mut self, emit: &mut impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        if self.filled > 0 {
            self.staging[self.filled..].fill([0.0; 2]);
            self.submit(emit)?;
        }
        Ok(())
    }

    fn submit(&mut self, emit: &mut impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        let frame = self.codec.writable()?;
        frame.pts = self.position;
        if self.fdk {
            let plane = frame.data[0].cast::<[u8; 2]>();
            for (i, &v) in self.staging.iter().flatten().enumerate() {
                // Saturating float-to-int conversion maps +1 to i16::MAX.
                #[allow(clippy::cast_possible_truncation)]
                let value = (v * 32768.0).round() as i16;
                // SAFETY: The writable S16 plane holds COUNT packed stereo
                // pairs. Initialize each native sample exactly once.
                unsafe { plane.add(i).write(value.to_ne_bytes()) };
            }
        } else {
            for ch in 0..2 {
                let plane = frame.data[ch].cast::<[u8; 4]>();
                for (i, pair) in self.staging.iter().enumerate() {
                    // SAFETY: The two writable FLTP planes each hold COUNT
                    // native f32 samples. No uninitialized data is borrowed.
                    unsafe { plane.add(i).write(pair[ch].to_ne_bytes()) };
                }
            }
        }
        self.filled = 0;
        self.position = self
            .position
            .checked_add(i64::from(COUNT_I32))
            .ok_or(MediaError::SizeOverflow)?;
        self.codec
            .send(false, self.origin.unwrap_or_default(), DURATION, emit)
    }

    /// Zero-pad the last partial block once, then drain every delayed packet.
    /// # Errors
    /// Propagates submission or drain errors from libavcodec.
    pub fn flush(&mut self, mut emit: impl FnMut(EncodedPacket)) -> Result<(), MediaError> {
        self.pad_tail(&mut emit)?;
        self.codec
            .send(true, self.origin.unwrap_or_default(), DURATION, &mut emit)
    }
}
