//! Native USB and `PCIe` inputs. Each connection owns a fresh reader and codecs.
//! The channel's timeline survives device loss and re-enumeration.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use skmix_config::CapturePixelPref;
use skmix_core::{
    AudioFormat, AudioFrame, ChannelId, ColorMatrix, ColorRange, FramePool, InputSender,
    InputStatus, MediaError, PixelFormat, Pts90k, ReconnectBackoff, VideoFormat, VideoFrame,
    VideoInput, BUFFER_ALIGNMENT, SIGNAL_LOSS_TIMEOUT,
};

use crate::{
    ffi::ffmpeg::MjpegDecoder,
    worker::{StopToken, Worker},
    InputPools,
};

#[cfg(windows)]
#[allow(unsafe_code)]
mod media_foundation;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod v4l2;
#[cfg(windows)]
use media_foundation as platform;
#[cfg(target_os = "linux")]
use v4l2 as platform;

#[derive(Clone, Debug)]
pub struct CaptureConfig {
    pub device_name_or_id: String,
    pub audio_device_name: Option<String>,
    pub preferred_format: CapturePixelPref,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_channel_pair: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureDevice {
    pub id: String,
    pub name: String,
    pub audio_device_name: Option<String>,
    pub audio_device_id: Option<String>,
}

/// Enumerate video capture devices and any associated audio endpoints.
/// On Windows use the symbolic link as the stable identifier.
///
/// # Errors
/// Returns an error when the platform capture service is unavailable.
pub fn enumerate() -> Result<Vec<CaptureDevice>, MediaError> {
    platform::enumerate()
}

/// Native transport selected before any MJPEG decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFormat {
    Nv12,
    Yuy2,
    Mjpeg,
}

impl CaptureFormat {
    fn order(pref: CapturePixelPref) -> &'static [Self] {
        match pref {
            CapturePixelPref::AutoUncompressedFirst => &[Self::Nv12, Self::Yuy2, Self::Mjpeg],
            CapturePixelPref::Nv12 => &[Self::Nv12],
            CapturePixelPref::Yuy2 => &[Self::Yuy2],
            CapturePixelPref::Mjpeg => &[Self::Mjpeg],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::Yuy2 => "YUY2/YUYV",
            Self::Mjpeg => "MJPEG",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Mode {
    transport: CaptureFormat,
    format: VideoFormat,
    stride: usize,
}

impl Mode {
    fn new(config: &CaptureConfig, transport: CaptureFormat, fps: f64, stride: usize) -> Self {
        let pixel_format = match transport {
            CaptureFormat::Nv12 | CaptureFormat::Mjpeg => PixelFormat::Nv12,
            CaptureFormat::Yuy2 => PixelFormat::Yuyv422,
        };
        let row_bytes = config.width as usize
            * if transport == CaptureFormat::Yuy2 {
                2
            } else {
                1
            };
        Self {
            transport,
            stride: if stride == 0 { row_bytes } else { stride },
            format: VideoFormat {
                width: config.width,
                height: config.height,
                pixel_format,
                color_matrix: if config.height >= 720 {
                    ColorMatrix::Bt709
                } else {
                    ColorMatrix::Bt601
                },
                color_range: ColorRange::Limited,
                source_fps: Some(fps),
            },
        }
    }

    fn copy(self, bytes: &[u8], pool: &FramePool) -> Result<Sample, MediaError> {
        let at = Instant::now();
        if self.transport == CaptureFormat::Mjpeg {
            if bytes.is_empty() {
                return Err(MediaError::SignalLost);
            }
            return Ok(Sample::Jpeg(bytes.to_vec(), at));
        }
        let src = self.format.compute_layout(1)?;
        let dst = self.format.compute_layout(BUFFER_ALIGNMENT)?;
        let row = src.strides[0];
        let rows = src.total_bytes / row;
        // A single-planar NV12 buffer places UV immediately after the Y rows.
        // Lock() on an IMF2DBuffer can return a tightly packed representation.
        let stride = if bytes.len() == src.total_bytes {
            row
        } else {
            self.stride
        };
        let needed = stride
            .checked_mul(rows - 1)
            .and_then(|n| n.checked_add(row))
            .ok_or(MediaError::SizeOverflow)?;
        if stride < row || bytes.len() < needed {
            return Err(MediaError::SignalLost);
        }
        let mut data = pool.try_acquire().ok_or(MediaError::PoolExhausted)?;
        let available = data.len();
        let target =
            data.as_mut_slice()
                .get_mut(..dst.total_bytes)
                .ok_or(MediaError::BufferTooSmall {
                    required: dst.total_bytes,
                    available,
                })?;
        for (input, output) in bytes
            .chunks(stride)
            .zip(target.chunks_exact_mut(dst.strides[0]))
        {
            output[..row].copy_from_slice(&input[..row]);
        }
        Ok(Sample::Raw(VideoFrame::new(
            data.into_shared(),
            self.format,
            BUFFER_ALIGNMENT,
            Pts90k(0),
            at,
            0,
        )?))
    }
}

fn matches_rate(requested: u32, actual: f64) -> bool {
    // Broadcast devices frequently expose 60000/1001 as their "60" mode.
    (f64::from(requested) - actual).abs() <= f64::from(requested) * 0.0011
}

enum Sample {
    Raw(VideoFrame),
    Jpeg(Vec<u8>, Instant),
}

const POLL: Duration = Duration::from_millis(8);

trait Session {
    fn mode(&self) -> Mode;
    /// Every read is bounded by POLL. Audio cannot reset the video watchdog.
    fn read(&mut self, output: &mut Output) -> Result<Option<Sample>, MediaError>;
}

type Selection = Arc<Mutex<Option<CaptureFormat>>>;

pub struct CaptureInput {
    worker: Worker,
    config: CaptureConfig,
    pools: InputPools,
    selected: Selection,
    audio_enabled: bool,
    // The global MF service follows the lifetime of the adapter. Worker is
    // the first field so it always joins before this final guard is released.
    #[cfg(windows)]
    foundation: Option<media_foundation::Foundation>,
}

impl CaptureInput {
    #[must_use]
    pub fn new(id: ChannelId, pools: InputPools, config: CaptureConfig) -> Self {
        Self {
            worker: Worker::new(id),
            config,
            pools,
            selected: Selection::default(),
            audio_enabled: true,
            #[cfg(windows)]
            foundation: None,
        }
    }

    /// Disable opening audio endpoints, including automatic device pairing.
    #[must_use]
    pub fn with_audio(mut self, enabled: bool) -> Self {
        self.audio_enabled = enabled;
        self
    }

    /// The last negotiated camera format, including compressed MJPEG.
    #[must_use]
    pub fn selected_format(&self) -> Option<CaptureFormat> {
        *self
            .selected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl VideoInput for CaptureInput {
    fn channel(&self) -> ChannelId {
        self.worker.channel()
    }

    fn start(&mut self, sender: InputSender) -> Result<(), MediaError> {
        let config = self.config.clone();
        if config.audio_channel_pair > 7
            || config.device_name_or_id.trim().is_empty()
            || config.device_name_or_id.contains('\0')
            || config
                .audio_device_name
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(MediaError::InvalidConfig(
                "invalid capture device or stereo pair".into(),
            ));
        }
        Mode::new(&config, CaptureFormat::Nv12, f64::from(config.fps), 0)
            .format
            .compute_layout(BUFFER_ALIGNMENT)?;
        #[cfg(windows)]
        if self.foundation.is_none() {
            self.foundation = Some(media_foundation::Foundation::new()?);
        }
        let pools = self.pools.clone();
        let selected = Arc::clone(&self.selected);
        let backoff = ReconnectBackoff::new(u64::from(self.channel().get()));
        let audio_enabled = self.audio_enabled;
        self.worker.start(sender, move |tx, stop| {
            let video = pools.video.clone();
            let output = Output::new(tx, pools, config.audio_channel_pair);
            run(output, &stop, &selected, backoff, || {
                platform::open(&config, &video, audio_enabled)
            })
        })
    }

    fn stop(&mut self) -> Result<(), MediaError> {
        self.worker.stop()
    }
}

fn run<S: Session>(
    mut output: Output,
    stop: &StopToken,
    selected: &Selection,
    mut backoff: ReconnectBackoff,
    mut open: impl FnMut() -> Result<S, MediaError>,
) -> Result<(), MediaError> {
    *selected
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    while !stop.is_stopped() {
        let before = output.video_seq;
        let result = open().and_then(|mut source| {
            let mode = source.mode();
            *selected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mode.transport);
            tracing::info!(
                transport = mode.transport.label(),
                width = mode.format.width,
                height = mode.format.height,
                fps = mode.format.source_fps,
                "native capture selected"
            );
            output.stream(&mut source, stop)
        });
        if stop.is_stopped() {
            break;
        }
        if let Err(error) = result {
            if !error.is_recoverable() {
                return Err(error);
            }
            tracing::warn!(%error, "capture device unavailable, reopening");
        }
        if output.video_seq > before {
            backoff.reset();
        }
        let now = Instant::now();
        // A cable may return after a long outage. Keep the next discovery
        // attempt within the five-second USB recovery budget.
        let delay = backoff.next_delay().min(Duration::from_secs(2));
        if backoff.attempt() == 1 {
            output.sender.set_status(InputStatus::SignalLost);
            if !stop.wait_until(now + Duration::from_millis(100)) {
                break;
            }
        }
        output.sender.set_status(InputStatus::Reconnecting {
            attempt: backoff.attempt(),
        });
        if !stop.wait_until(now + delay) {
            break;
        }
    }
    Ok(())
}

struct Output {
    sender: InputSender,
    pools: InputPools,
    pair: usize,
    origin: Instant,
    last_video: i64,
    video_seq: u64,
    audio_origin: i64,
    audio_count: i64,
    audio_seq: u64,
}

impl Output {
    fn new(sender: InputSender, pools: InputPools, pair: u8) -> Self {
        Self {
            sender,
            pools,
            pair: usize::from(pair),
            origin: Instant::now(),
            last_video: -1,
            video_seq: 0,
            audio_origin: 0,
            audio_count: 0,
            audio_seq: 0,
        }
    }

    fn ticks(&self, now: Instant) -> i64 {
        i64::try_from(now.saturating_duration_since(self.origin).as_nanos() * 9 / 100_000)
            .unwrap_or(i64::MAX)
    }

    fn reset_audio_clock(&mut self, now: Instant) {
        // After device loss or an audio overrun there may be an unmeasured
        // gap. Keep both that gap and the end of the last published packet.
        let previous_end = self.audio_origin + self.audio_count * 15 / 8;
        self.audio_origin = self.ticks(now).max(previous_end);
        self.audio_count = 0;
    }

    fn stream(&mut self, source: &mut impl Session, stop: &StopToken) -> Result<(), MediaError> {
        let mode = source.mode();
        let mut decoder = if mode.transport == CaptureFormat::Mjpeg {
            Some(MjpegDecoder::new(mode.format.width, mode.format.height)?)
        } else {
            None
        };
        let mut last_packet = Instant::now();
        self.reset_audio_clock(last_packet);
        let mut active = false;
        while !stop.is_stopped() {
            if last_packet.elapsed() >= SIGNAL_LOSS_TIMEOUT {
                return Err(MediaError::Timeout);
            }
            let sample = match source.read(self) {
                Ok(Some(item)) => item,
                Ok(None) => continue,
                Err(MediaError::PoolExhausted) => {
                    last_packet = Instant::now();
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut frame = match sample {
                Sample::Raw(frame) => frame,
                Sample::Jpeg(bytes, at) => {
                    let decoder = decoder.as_mut().ok_or(MediaError::UnsupportedFormat)?;
                    let mut frame = match decoder.decode(&bytes, &self.pools.video) {
                        Ok(frame) => frame,
                        Err(MediaError::PoolExhausted) => {
                            last_packet = Instant::now();
                            continue;
                        }
                        Err(MediaError::SignalLost) => continue,
                        Err(error) => return Err(error),
                    };
                    frame.capture_instant = at;
                    frame.format.source_fps = mode.format.source_fps;
                    frame
                }
            };
            last_packet = Instant::now();
            let ticks = self.ticks(frame.capture_instant).max(self.last_video + 1);
            frame.pts = Pts90k(ticks);
            self.last_video = ticks;
            frame.sequence = self.video_seq;
            self.video_seq += 1;
            if !active {
                self.sender.set_status(InputStatus::Active {
                    format: frame.format,
                });
                active = true;
            }
            self.sender.push_video(frame);
        }
        Ok(())
    }

    fn audio(&mut self, samples: &[f32], channels: usize) -> Result<(), MediaError> {
        if channels == 0 || samples.len() % channels != 0 {
            return Err(MediaError::InvalidAudioFormat);
        }
        let first = self.pair * 2;
        if first >= channels {
            return Err(MediaError::InvalidConfig(
                "capture stereo pair unavailable".into(),
            ));
        }
        let second = (first + 1).min(channels - 1);
        let at = Instant::now();
        let mut data = samples;
        while !data.is_empty() {
            let Some(mut buffer) = self.pools.audio.try_acquire() else {
                self.audio_count +=
                    i64::try_from(data.len() / channels).map_err(|_| MediaError::SizeOverflow)?;
                break;
            };
            let count = (data.len() / channels).min(buffer.len() / 8);
            if count == 0 {
                return Err(MediaError::BufferTooSmall {
                    required: 8,
                    available: buffer.len(),
                });
            }
            for (dest, input) in buffer
                .as_mut_slice()
                .chunks_exact_mut(8)
                .zip(data.chunks_exact(channels))
            {
                dest[..4].copy_from_slice(&input[first].to_le_bytes());
                dest[4..].copy_from_slice(&input[second].to_le_bytes());
            }
            let pts = Pts90k(self.audio_origin + self.audio_count * 15 / 8);
            let audio = AudioFrame::new(
                buffer.into_shared(),
                AudioFormat::STEREO_48K,
                count,
                pts,
                at,
                self.audio_seq,
            )?;
            self.audio_seq += 1;
            self.audio_count += i64::try_from(count).map_err(|_| MediaError::SizeOverflow)?;
            data = &data[count * channels..];
            match self.sender.try_push_audio(audio) {
                Ok(()) | Err(MediaError::QueueFull) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
