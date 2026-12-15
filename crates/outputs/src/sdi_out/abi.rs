//! C layouts from `native/skmix_sdi.h`. The worker exclusively owns Playback.
use skmix_config::{DeckLinkDuplex, SdiOutputTarget, SdiPixelFormat};
use skmix_core::{FrameRate, MediaError};

#[repr(C)]
#[derive(Clone, Copy)]
struct Device {
    id: i64,
    index: u32,
    has_id: u32,
    full_duplex: u32,
    channel: u32,
    multi_format: u32,
    pixel_format: u32,
    serial: [u8; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Config {
    device: Device,
    fps: u32,
    pub(super) preroll: u32,
    audio_channels: u32,
    pub(super) mock_ppm: i32,
}

impl Config {
    pub(super) fn new(
        target: &SdiOutputTarget,
        fps: FrameRate,
        channels: u8,
    ) -> Result<Self, MediaError> {
        let mut device = Device {
            id: 0,
            index: 0,
            has_id: 0,
            full_duplex: 0,
            channel: 0,
            multi_format: 0,
            pixel_format: 0,
            serial: [0; 128],
        };
        let (pixel, preroll) = match target {
            SdiOutputTarget::DeckLink {
                device_index,
                device_persistent_id,
                duplex_mode,
                pixel_format,
                preroll_frames,
            } => {
                device.index = *device_index;
                device.id = device_persistent_id.unwrap_or_default();
                device.has_id = u32::from(device_persistent_id.is_some());
                device.full_duplex = u32::from(*duplex_mode == DeckLinkDuplex::Full);
                (pixel_format, *preroll_frames)
            }
            SdiOutputTarget::AjaCorvid {
                device_index,
                device_serial,
                sdi_channel,
                pixel_format,
                preroll_frames,
            } => {
                if !(1..=8).contains(sdi_channel) {
                    return Err(MediaError::InvalidConfig(
                        "AJA SDI channel must be 1..=8".into(),
                    ));
                }
                if let Some(serial) = device_serial {
                    if serial.len() >= device.serial.len()
                        || serial.trim().is_empty()
                        || serial.contains('\0')
                    {
                        return Err(MediaError::InvalidConfig("invalid Corvid serial".into()));
                    }
                    device.serial[..serial.len()].copy_from_slice(serial.as_bytes());
                }
                device.index = *device_index;
                device.channel = u32::from(*sdi_channel);
                device.multi_format = 1;
                (pixel_format, *preroll_frames)
            }
        };
        if !(2..=5).contains(&preroll) || !matches!(channels, 2 | 8) {
            return Err(MediaError::InvalidConfig(
                "SDI requires 2..=5 preroll frames and 2 or 8 embedded channels".into(),
            ));
        }
        device.pixel_format = u32::from(*pixel == SdiPixelFormat::V210);
        Ok(Self {
            device,
            fps: fps.fps_num(),
            preroll: preroll.into(),
            audio_channels: channels.into(),
            mock_ppm: 0,
        })
    }

    pub(super) fn v210(&self) -> bool {
        self.device.pixel_format != 0
    }

    pub(super) fn samples(&self) -> usize {
        (48_000 / self.fps) as usize
    }

    pub(super) fn has_pcm_clock(&self) -> bool {
        // DeckLink measures samples independently. NTV2 channels 1..=8
        // derive the PCM count from the integer video depth.
        self.device.channel == 0
    }

    // Public frame metadata can be modified. Check both lengths against the
    // device's *actual* configuration immediately before crossing the ABI.
    pub(crate) fn check_buffers(
        &self,
        video: &[u8],
        stride: u32,
        pcm: &[i32],
    ) -> Result<u32, MediaError> {
        let minimum = if self.v210() { 5120 } else { 3840 };
        if stride < minimum
            || video.len() / 1080 < stride as usize
            || pcm.len() != 2 * self.samples()
        {
            return Err(MediaError::UnsupportedFormat);
        }
        Ok(48_000 / self.fps)
    }

    pub(super) fn open(&self) -> Result<Box<dyn Playback>, MediaError> {
        match self.device.channel {
            #[cfg(feature = "decklink")]
            0 => Ok(Box::new(crate::ffi::decklink::Output::open(self)?)),
            #[cfg(feature = "aja-ntv2")]
            1..=8 => Ok(Box::new(crate::ffi::aja::Output::open(self)?)),
            _ => Err(MediaError::InvalidConfig(
                "requested SDI backend was not compiled".into(),
            )),
        }
    }
}

#[repr(C)]
#[derive(Default, Debug)]
pub(crate) struct Counters {
    pub(super) scheduled: u64,
    pub(super) completed: u64,
    pub(super) underruns: u64,
    pub(super) late: u64,
    pub(super) dropped: u64,
    pub(super) latency_ns: u64,
    pub(super) max_latency_ns: u64,
    pub(super) buffered_video: u32,
    pub(super) buffered_audio: u32,
    pub(super) started: u32,
}

#[repr(C)]
pub(crate) struct Error(pub(crate) [u8; 512]);

impl Error {
    pub(crate) fn check(&self, code: i32) -> Result<(), MediaError> {
        if code == 0 {
            return Ok(());
        }
        let bytes = self.0.split(|b| *b == 0).next().unwrap_or_default();
        let text = String::from_utf8_lossy(bytes);
        Err(match code {
            2 => MediaError::InvalidConfig(text.into_owned()),
            3 => MediaError::Fatal(format!("SDI port busy: {text}")),
            _ => MediaError::Fatal(format!("SDI playback failed ({code}): {text}")),
        })
    }
}

/// All operations, including Drop, execute on the original OS thread.
pub(crate) trait Playback {
    fn schedule(
        &mut self,
        video: &[u8],
        stride: u32,
        pcm: &[i32],
        age_ns: u64,
    ) -> Result<(), MediaError>;
    fn poll(&mut self, advance: bool) -> Result<Counters, MediaError>;
    fn close(&mut self) -> Result<(), MediaError>;
}
