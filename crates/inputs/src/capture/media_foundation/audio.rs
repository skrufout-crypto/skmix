//! WASAPI shared, converted by the audio engine to 48 kHz float PCM.

use std::{ptr, slice};

use skmix_core::MediaError;
use windows::{
    core::GUID,
    Win32::{
        Devices::Properties::{
            DEVPKEY_Device_ContainerId, DEVPKEY_Device_FriendlyName, DEVPROPKEY,
        },
        Media::Audio::{
            eCapture, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
            MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
            WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
        },
        System::Com::{
            CoCreateInstance, CoTaskMemFree, StructuredStorage::PropVariantToGUID, CLSCTX_ALL,
            STGM_READ,
        },
        UI::Shell::PropertiesSystem::PROPERTYKEY,
    },
};

use super::{unavailable, Output};

pub(super) struct Endpoint {
    pub(super) name: String,
    pub(super) container: Option<GUID>,
    pub(super) id: String,
    device: IMMDevice,
}

fn key(prop: DEVPROPKEY) -> PROPERTYKEY {
    PROPERTYKEY {
        fmtid: prop.fmtid,
        pid: prop.pid,
    }
}

pub(super) fn endpoints() -> Result<Vec<Endpoint>, MediaError> {
    let mut list = Vec::new();
    // SAFETY: Called only on an initialized COM thread. Each collection item
    // and property value is owned by a COM/PROPVARIANT guard. GetId returns
    // a task-allocator NUL-terminated string which is copied then freed here.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(unavailable)?;
        let devices = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .map_err(unavailable)?;
        for index in 0..devices.GetCount().map_err(unavailable)? {
            let Ok(device) = devices.Item(index) else {
                continue;
            };
            let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                continue;
            };
            let Ok(value) = store.GetValue(&key(DEVPKEY_Device_FriendlyName)) else {
                continue;
            };
            let name = value.to_string();
            let container = store
                .GetValue(&key(DEVPKEY_Device_ContainerId))
                .ok()
                .and_then(|v| PropVariantToGUID(&raw const v).ok());
            let Ok(raw) = device.GetId() else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let id = String::from_utf16_lossy(raw.as_wide());
            CoTaskMemFree(Some(raw.as_ptr().cast()));
            list.push(Endpoint {
                name,
                container,
                id,
                device,
            });
        }
    }
    Ok(list)
}

pub(super) struct Capture {
    packets: IAudioCaptureClient,
    client: IAudioClient,
    channels: usize,
    silence: Vec<f32>,
}

impl Capture {
    pub(super) fn new(devices: &[Endpoint], name: &str, pair: u8) -> Result<Self, MediaError> {
        let mut candidates = devices.iter().filter(|e| e.name == name || e.id == name);
        let endpoint = candidates.next().ok_or(MediaError::DeviceUnavailable)?;
        if candidates.next().is_some() {
            return Err(MediaError::InvalidConfig(
                "ambiguous audio endpoint, use its ID".into(),
            ));
        }
        // SAFETY: Activate takes its own reference. The mix format has a
        // WAVEFORMATEX prefix and must be released using CoTaskMemFree.
        let (client, channels) = unsafe {
            let client: IAudioClient = endpoint
                .device
                .Activate(CLSCTX_ALL, None)
                .map_err(unavailable)?;
            let mix = client.GetMixFormat().map_err(unavailable)?;
            if mix.is_null() {
                return Err(MediaError::DeviceUnavailable);
            }
            let channels = (*mix).nChannels;
            CoTaskMemFree(Some(mix.cast()));
            (client, channels)
        };
        if !(1..=32).contains(&channels) || u16::from(pair) * 2 >= channels {
            return Err(MediaError::InvalidConfig(
                "invalid WASAPI stereo pair".into(),
            ));
        }
        let format = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: 0xfffe,
                nChannels: channels,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * u32::from(channels) * 4,
                nBlockAlign: channels * 4,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: match channels {
                1 => 4,
                2 => 3,
                _ => 0,
            },
            SubFormat: GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71),
        };
        // SAFETY: The packed format's complete extension remains live through
        // Initialize. Shared mode accepts a zero periodicity. GetService and
        // all later packet operations use this same COM apartment.
        let (packets, frames) = unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000,
                    0,
                    &raw const format.Format,
                    None,
                )
                .map_err(unavailable)?;
            let packets: IAudioCaptureClient = client.GetService().map_err(unavailable)?;
            let frames = client.GetBufferSize().map_err(unavailable)?;
            client.Start().map_err(unavailable)?;
            (packets, frames)
        };
        let channels = usize::from(channels);
        Ok(Self {
            packets,
            client,
            channels,
            silence: vec![0.0; frames as usize * channels],
        })
    }

    pub(super) fn pump(&self, output: &mut Output) -> Result<(), MediaError> {
        // Bound bursts so a backlog of audio never hides video loss or stop.
        for _ in 0..8 {
            let mut data = ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            // SAFETY: GetNextPacketSize is nonblocking. All outputs live on
            // this stack. A nonempty packet is paired with exactly one release.
            unsafe {
                if self.packets.GetNextPacketSize().map_err(unavailable)? == 0 {
                    break;
                }
                self.packets
                    .GetBuffer(&raw mut data, &raw mut frames, &raw mut flags, None, None)
                    .map_err(unavailable)?;
            }
            if frames == 0 {
                break;
            }
            if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0.unsigned_abs() != 0 {
                output.reset_audio_clock(std::time::Instant::now());
            }
            let count = frames as usize * self.channels;
            // WASAPI exposes a byte pointer even for float PCM. Check the
            // actual address alignment before forming a typed slice below.
            #[allow(clippy::cast_ptr_alignment)]
            let floats = data.cast::<f32>();
            let result = if count > self.silence.len() {
                Err(MediaError::SignalLost)
            } else if flags & AUDCLNT_BUFFERFLAGS_SILENT.0.unsigned_abs() != 0 {
                output.audio(&self.silence[..count], self.channels)
            } else if floats.is_null() || !floats.is_aligned() {
                Err(MediaError::SignalLost)
            } else {
                // SAFETY: The initialized format is interleaved float PCM.
                // WASAPI owns the packet until ReleaseBuffer below. The slice
                // is used only for the synchronous copy into pooled storage.
                let samples = unsafe { slice::from_raw_parts(floats, count) };
                output.audio(samples, self.channels)
            };
            // SAFETY: Exactly the frame count returned by this GetBuffer is
            // released on the same thread, including all copy error paths.
            unsafe { self.packets.ReleaseBuffer(frames) }.map_err(unavailable)?;
            result?;
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: Initialized, started client on its original apartment.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
