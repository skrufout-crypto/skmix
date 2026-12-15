//! Single-planar V4L2 streaming. The v4l mmap `Stream::next` convenience
//! API queues a buffer before every dequeue, even immediately after a poll
//! timeout. Keep queue ownership explicit so timeouts never double-queue.

mod buffers;

use std::io;

use alsa::{
    pcm::{Access, Format as AudioFormat, HwParams, PCM},
    Direction, ValueOr,
};
use skmix_core::{ColorMatrix, ColorRange, FramePool, MediaError};
use v4l::{
    format::{Colorspace, Quantization},
    video::{capture::Parameters, Capture},
    Device, Format, FourCC,
};

use super::{
    matches_rate, CaptureConfig, CaptureDevice, CaptureFormat, Mode, Output, Sample, Session, POLL,
};

pub(super) fn enumerate() -> Result<Vec<CaptureDevice>, MediaError> {
    let mut list = Vec::new();
    for entry in std::fs::read_dir("/dev")? {
        let path = entry?.path();
        let Some(id) = path.to_str() else {
            continue;
        };
        if id
            .strip_prefix("/dev/video")
            .is_none_or(|s| s.parse::<u32>().is_err())
        {
            continue;
        }
        let Ok(device) = Device::with_path(&path) else {
            continue;
        };
        if !device.enum_formats().is_ok_and(|types| !types.is_empty()) {
            continue;
        }
        let name = v4l::context::Node::new(&path)
            .name()
            .unwrap_or_else(|| id.into());
        list.push(CaptureDevice {
            id: id.into(),
            name,
            audio_device_name: None,
            audio_device_id: None,
        });
    }
    list.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(list)
}

// Only an unsupported ioctl or parameter is a reason to try another mode.
// In particular EBUSY, ENODEV and EIO must reach the reconnect loop.
fn candidate<T>(result: io::Result<T>) -> Result<Option<T>, MediaError> {
    match result {
        Ok(item) => Ok(Some(item)),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTTY | libc::ENOTSUP)
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(MediaError::DeviceUnavailable),
    }
}

#[test]
fn transient_errors_during_negotiation_are_retried() {
    for code in [libc::ENODEV, libc::EIO, libc::EBUSY] {
        assert!(matches!(
            candidate::<()>(Err(io::Error::from_raw_os_error(code))),
            Err(MediaError::DeviceUnavailable)
        ));
    }
    assert!(matches!(
        candidate::<()>(Err(io::Error::from_raw_os_error(libc::EINVAL))),
        Ok(None)
    ));
}

fn negotiate(device: &Device, config: &CaptureConfig) -> Result<Mode, MediaError> {
    let supported = device
        .enum_formats()
        .map_err(|_| MediaError::DeviceUnavailable)?;
    // v4l 0.14 returns an empty list if even the first ENUM_FMT fails.
    if supported.is_empty() {
        return Err(MediaError::DeviceUnavailable);
    }
    for &transport in CaptureFormat::order(config.preferred_format) {
        let code = FourCC::new(match transport {
            CaptureFormat::Nv12 => b"NV12",
            CaptureFormat::Yuy2 => b"YUYV",
            CaptureFormat::Mjpeg => b"MJPG",
        });
        if !supported.iter().any(|entry| entry.fourcc == code) {
            continue;
        }
        let wanted = Format::new(config.width, config.height, code);
        let Some(actual) = candidate(device.set_format(&wanted))? else {
            continue;
        };
        if actual.width != config.width || actual.height != config.height || actual.fourcc != code {
            continue;
        }
        let params =
            if let Some(value) = candidate(device.set_params(&Parameters::with_fps(config.fps)))? {
                value
            } else if let Some(current) = candidate(device.params())? {
                current
            } else {
                continue;
            };
        let interval = params.interval;
        let fps = f64::from(interval.denominator) / f64::from(interval.numerator);
        if !matches_rate(config.fps, fps) {
            continue;
        }
        let mut mode = Mode::new(config, transport, fps, actual.stride as usize);
        match actual.colorspace {
            Colorspace::Rec709 => mode.format.color_matrix = ColorMatrix::Bt709,
            Colorspace::SMPTE170M => mode.format.color_matrix = ColorMatrix::Bt601,
            _ => {}
        }
        if matches!(actual.quantization, Quantization::FullRange) {
            mode.format.color_range = ColorRange::Full;
        }
        return Ok(mode);
    }
    Err(MediaError::UnsupportedFormat)
}

struct Audio {
    pcm: PCM,
    channels: usize,
    data: Vec<f32>,
}

impl Audio {
    fn new(name: &str, pair: u8) -> Result<Self, alsa::Error> {
        let pcm = PCM::new(name, Direction::Capture, true)?;
        let channels = (u32::from(pair) + 1) * 2;
        {
            let params = HwParams::any(&pcm)?;
            params.set_access(Access::RWInterleaved)?;
            params.set_channels(channels)?;
            params.set_rate(48_000, ValueOr::Nearest)?;
            params.set_format(AudioFormat::float())?;
            pcm.hw_params(&params)?;
        }
        pcm.prepare()?;
        let channels = channels as usize;
        Ok(Self {
            pcm,
            channels,
            data: vec![0.0; channels * 1024],
        })
    }

    fn pump(&mut self, output: &mut Output) -> Result<(), MediaError> {
        let input = self
            .pcm
            .io_f32()
            .map_err(|_| MediaError::DeviceUnavailable)?;
        for _ in 0..8 {
            match input.readi(&mut self.data) {
                Ok(0) => break,
                Ok(n) => output.audio(&self.data[..n * self.channels], self.channels)?,
                Err(e) if e.errno() == libc::EAGAIN => break,
                Err(e) if e.errno() == libc::EPIPE => {
                    self.pcm
                        .prepare()
                        .map_err(|_| MediaError::DeviceUnavailable)?;
                    output.reset_audio_clock(std::time::Instant::now());
                    break;
                }
                Err(_) => return Err(MediaError::DeviceUnavailable),
            }
        }
        Ok(())
    }
}

struct Reader {
    buffers: buffers::Buffers,
    mode: Mode,
    audio: Option<Audio>,
}

impl Session for Reader {
    fn mode(&self) -> Mode {
        self.mode
    }

    fn read(&mut self, output: &mut Output) -> Result<Option<Sample>, MediaError> {
        if let Some(audio) = &mut self.audio {
            audio.pump(output)?;
        }
        match self
            .buffers
            .read(POLL, |bytes| self.mode.copy(bytes, &output.pools.video))
        {
            Ok(result) => result.map(Some),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(_) => Err(MediaError::DeviceUnavailable),
        }
    }
}

pub(super) fn open(
    config: &CaptureConfig,
    _: &FramePool,
    audio_enabled: bool,
) -> Result<impl Session, MediaError> {
    // Resolve a name afresh after unplug. Direct paths also allow stable
    // /dev/v4l/by-id symlinks even when the kernel assigns a different index.
    let requested = &config.device_name_or_id;
    let path = if requested.starts_with("/dev/") {
        requested.clone()
    } else {
        let mut matching = enumerate()?.into_iter().filter(|d| d.name == *requested);
        let first = matching.next().ok_or(MediaError::DeviceUnavailable)?;
        if matching.next().is_some() {
            return Err(MediaError::InvalidConfig(
                "ambiguous V4L2 name, use a device path".into(),
            ));
        }
        first.id
    };
    let device = Device::with_path(path).map_err(|_| MediaError::DeviceUnavailable)?;
    let mode = negotiate(&device, config)?;
    let audio = config
        .audio_device_name
        .as_deref()
        .filter(|_| audio_enabled)
        .map(|name| Audio::new(name, config.audio_channel_pair))
        .transpose()
        .map_err(|_| MediaError::DeviceUnavailable)?;
    let buffers = buffers::Buffers::start(device).map_err(|_| MediaError::DeviceUnavailable)?;
    Ok(Reader {
        buffers,
        mode,
        audio,
    })
}
