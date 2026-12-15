//! Mirror of `native/skmix_sdi.h`. No vendor object crosses the ABI.
use super::SdiDevice;
use skmix_config::{InputSourceConfig, SdiPixelFormat};
use skmix_core::MediaError;

#[repr(C)]
pub(crate) struct Error(pub [u8; 512]);

pub(crate) fn check(code: i32, error: &Error) -> Result<(), MediaError> {
    if code == 0 {
        return Ok(());
    }
    let message = format!("SDI error {code}: {}", text(&error.0));
    Err(if code == 2 {
        MediaError::InvalidConfig(message)
    } else {
        MediaError::Fatal(message)
    })
}

fn text(field: &[u8]) -> String {
    String::from_utf8_lossy(field.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Device {
    id: i64,
    index: u32,
    channels: u32,
    name: [u8; 256],
    model: [u8; 128],
    serial: [u8; 128],
    status_known: u32,
    busy: u32,
    signal_locked: u32,
    full_duplex: u32,
    inactive: u32,
}

impl Device {
    const EMPTY: Self = Self {
        id: 0,
        index: 0,
        channels: 0,
        name: [0; 256],
        model: [0; 128],
        serial: [0; 128],
        status_known: 0,
        busy: 0,
        signal_locked: 0,
        full_duplex: 0,
        inactive: 0,
    };

    fn public(self, mock: bool) -> SdiDevice {
        SdiDevice {
            index: self.index,
            channels: self.channels,
            name: text(&self.name),
            model: text(&self.model),
            serial: text(&self.serial),
            persistent_id: self.id,
            busy: (self.status_known != 0).then_some(self.busy),
            signal_locked: self.signal_locked != 0,
            full_duplex: self.full_duplex != 0,
            inactive: self.inactive != 0,
            mock,
        }
    }
}

pub(crate) fn enumerate(
    mock: bool,
    read: impl Fn(&mut [Device], u32, &mut u32, &mut Error) -> i32,
) -> Result<Vec<SdiDevice>, MediaError> {
    let mut capacity = 16;
    loop {
        let mut count = 0;
        let mut error = Error([0; 512]);
        let mut list = vec![Device::EMPTY; capacity as usize];
        check(read(&mut list, capacity, &mut count, &mut error), &error)?;
        if count <= capacity {
            return Ok(list
                .into_iter()
                .take(count as usize)
                .map(|d| d.public(mock))
                .collect());
        }
        if count > 4096 {
            return Err(MediaError::SizeOverflow);
        }
        capacity = count;
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct Config {
    id: i64,
    index: u32,
    has_id: u32,
    full_duplex: u32,
    channel: u32,
    multi_format: u32,
    pub pixel_format: u32,
    serial: [u8; 128],
}

impl Config {
    pub(crate) fn from_source(source: &InputSourceConfig) -> Result<Self, MediaError> {
        let mut cfg = Self {
            id: 0,
            index: 0,
            has_id: 0,
            full_duplex: 0,
            channel: 0,
            multi_format: 0,
            pixel_format: 0,
            serial: [0; 128],
        };
        let format = match source {
            #[cfg(feature = "decklink")]
            InputSourceConfig::DeckLink {
                device_index,
                device_persistent_id,
                duplex_mode,
                pixel_format,
            } => {
                cfg.id = device_persistent_id.unwrap_or_default();
                cfg.index = *device_index;
                cfg.has_id = u32::from(device_persistent_id.is_some());
                cfg.full_duplex = u32::from(*duplex_mode == skmix_config::DeckLinkDuplex::Full);
                pixel_format
            }
            #[cfg(feature = "aja-ntv2")]
            InputSourceConfig::AjaCorvid {
                device_index,
                device_serial,
                sdi_channel,
                multi_format,
                pixel_format,
            } => {
                if !(1..=8).contains(sdi_channel) {
                    return Err(MediaError::InvalidConfig(
                        "SDI channel must be 1..=8".into(),
                    ));
                }
                if let Some(serial) = device_serial {
                    if serial.len() >= cfg.serial.len()
                        || serial.trim().is_empty()
                        || serial.contains('\0')
                    {
                        return Err(MediaError::InvalidConfig("invalid Corvid serial".into()));
                    }
                    cfg.serial[..serial.len()].copy_from_slice(serial.as_bytes());
                }
                cfg.index = *device_index;
                cfg.channel = u32::from(*sdi_channel);
                cfg.multi_format = u32::from(*multi_format);
                pixel_format
            }
            _ => return Err(MediaError::UnsupportedFormat),
        };
        cfg.pixel_format = u32::from(*format == SdiPixelFormat::V210);
        Ok(cfg)
    }
}

#[repr(C)]
pub(crate) struct Frame {
    pub video: *const u8,
    pub audio: *const u8,
    pub video_pts: i64,
    pub audio_pts: i64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub pixel_format: u32,
    pub no_signal: u32,
    pub audio_frames: u32,
    pub audio_channels: u32,
    pub audio_bits: u32,
}

impl Frame {
    // Limit foreign ranges before constructing any slice, including on loss.
    pub(crate) fn lengths(&self) -> Option<(usize, usize)> {
        if self.no_signal != 0 {
            return Some((0, 0));
        }
        let mut v = 0;
        let mut a = 0;
        if !self.video.is_null() {
            if !(1..=8192).contains(&self.width)
                || !(1..=4320).contains(&self.height)
                || !(1..=65536).contains(&self.stride)
                || self.pixel_format > 1
                || self.fps_num == 0
                || self.fps_den == 0
            {
                return None;
            }
            v = (self.stride * self.height) as usize;
        }
        if !self.audio.is_null() {
            if !(1..=48000).contains(&self.audio_frames)
                || !(1..=16).contains(&self.audio_channels)
                || !matches!(self.audio_bits, 16 | 32)
            {
                return None;
            }
            a = (self.audio_frames * self.audio_channels * (self.audio_bits / 8)) as usize;
        }
        Some((v, a))
    }
}
