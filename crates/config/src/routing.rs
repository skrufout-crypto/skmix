//! An additive extension of schema 1. Old source choices expand into explicit
//! Master sends only on import, never when reopening a custom mix.
use crate::{
    AppConfig, AudioBusId, AudioInputId, AudioSource, ChannelMatrix2x2, OutputId, OutputsConfig,
};
use serde::{Deserialize, Serialize};
use skmix_core::{AudioSourceSelect, ControlCommand};

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioInputConfig {
    pub channel_matrix: ChannelMatrix2x2,
    pub gain_db: f32,
    pub muted: bool,
    pub afv: bool,
    pub send_master: bool,
    pub send_a: bool,
    pub send_b: bool,
}

impl AudioInputConfig {
    #[must_use]
    pub const fn sends(self) -> [bool; 3] {
        [self.send_master, self.send_a, self.send_b]
    }

    pub fn set_send(&mut self, bus: AudioBusId, enabled: bool) {
        match bus {
            AudioBusId::Master => self.send_master = enabled,
            AudioBusId::BusA => self.send_a = enabled,
            AudioBusId::BusB => self.send_b = enabled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioBusConfig {
    pub gain_db: f32,
    pub muted: bool,
    pub target_lufs: f32,
}

impl Default for AudioBusConfig {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            muted: false,
            target_lufs: -23.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "WireAudio")]
pub struct AudioConfig {
    pub source: AudioSource,
    pub gain_db: f32,
    pub muted: bool,
    pub aac_bitrate_kbps: u32,
    pub external_device_name: Option<String>,
    pub inputs: [AudioInputConfig; 5],
    pub buses: [AudioBusConfig; 3],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAudio {
    source: AudioSource,
    gain_db: f32,
    muted: bool,
    aac_bitrate_kbps: u32,
    external_device_name: Option<String>,
    inputs: Option<[AudioInputConfig; 5]>,
    buses: Option<[AudioBusConfig; 3]>,
}

impl From<WireAudio> for AudioConfig {
    fn from(mut w: WireAudio) -> Self {
        // A legacy session stored the capture device inside the Master selector.
        // Move it once so selecting another Master cannot lose an active Ext send.
        if let (None, None, AudioSource::ExternalCpal { device_name }) =
            (&w.inputs, &w.external_device_name, &mut w.source)
        {
            w.external_device_name = (!device_name.is_empty()).then(|| std::mem::take(device_name));
        }
        let inputs = w.inputs.unwrap_or_else(|| preset(&w.source));
        let buses = w.buses.unwrap_or_else(|| {
            let mut buses = [AudioBusConfig::default(); 3];
            buses[0].gain_db = w.gain_db;
            buses[0].muted = w.muted;
            buses
        });
        Self {
            source: w.source,
            gain_db: w.gain_db,
            muted: w.muted,
            aac_bitrate_kbps: w.aac_bitrate_kbps,
            external_device_name: w.external_device_name,
            inputs,
            buses,
        }
    }
}

fn preset(source: &AudioSource) -> [AudioInputConfig; 5] {
    std::array::from_fn(|i| AudioInputConfig {
        send_master: match source {
            AudioSource::Channel(id) => usize::from(*id) == i,
            AudioSource::ExternalCpal { .. } => i == 4,
            AudioSource::AudioFollowVideo => i < 4,
        },
        afv: matches!(source, AudioSource::AudioFollowVideo) && i < 4,
        ..AudioInputConfig::default()
    })
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            inputs: preset(&AudioSource::AudioFollowVideo),
            buses: [AudioBusConfig::default(); 3],
            source: AudioSource::AudioFollowVideo,
            gain_db: 0.0,
            muted: false,
            aac_bitrate_kbps: 256,
            external_device_name: None,
        }
    }
}

impl AudioConfig {
    /// Apply a real-time control to the persisted and live copies of the mix.
    pub fn apply_command(&mut self, command: &ControlCommand) {
        match *command {
            ControlCommand::SetAudioSource(ref source) => {
                self.source = match source {
                    AudioSourceSelect::Channel(id) => AudioSource::Channel(id.get()),
                    AudioSourceSelect::AudioFollowVideo => AudioSource::AudioFollowVideo,
                    AudioSourceSelect::ExternalCpal => AudioSource::ExternalCpal {
                        device_name: String::new(),
                    },
                };
                for (input, selection) in self.inputs.iter_mut().zip(preset(&self.source)) {
                    input.afv = selection.afv;
                    input.send_master = selection.send_master;
                }
            }
            ControlCommand::SetInputChannelMatrix(id, matrix) => {
                self.inputs[id.index()].channel_matrix = matrix;
            }
            ControlCommand::SetInputBusSend(id, bus, enabled) => {
                self.inputs[id.index()].set_send(bus, enabled);
            }
            ControlCommand::SetInputGainDb(id, gain) if gain.is_finite() => {
                self.inputs[id.index()].gain_db = gain.clamp(-60.0, 12.0);
            }
            ControlCommand::SetInputMute(id, mute) => self.inputs[id.index()].muted = mute,
            ControlCommand::SetInputAfv(id, enabled) => {
                self.inputs[id.index()].afv = enabled && id != AudioInputId::ExternalCpal;
            }
            ControlCommand::SetAudioGainDb(gain) => {
                self.apply_command(&ControlCommand::SetBusGainDb(AudioBusId::Master, gain));
            }
            ControlCommand::SetAudioMute(mute) => {
                self.apply_command(&ControlCommand::SetBusMute(AudioBusId::Master, mute));
            }
            ControlCommand::SetBusGainDb(bus, gain) if gain.is_finite() => {
                let db = gain.clamp(-60.0, 12.0);
                self.buses[bus.index()].gain_db = db;
                if bus == AudioBusId::Master {
                    self.gain_db = db;
                }
            }
            ControlCommand::SetBusMute(bus, mute) => {
                self.buses[bus.index()].muted = mute;
                if bus == AudioBusId::Master {
                    self.muted = mute;
                }
            }
            _ => {}
        }
    }
}

impl AppConfig {
    pub fn apply_audio_command(&mut self, command: &ControlCommand) {
        if let ControlCommand::SetOutputAudioBus(output, bus) = *command {
            self.outputs.set_audio_bus(output, bus);
        } else {
            self.audio.apply_command(command);
        }
    }
}

impl OutputsConfig {
    #[must_use]
    pub fn audio_bus(&self, id: OutputId) -> AudioBusId {
        match id {
            OutputId::Rtmp1 => self.rtmp[0].audio_bus,
            OutputId::Rtmp2 => self.rtmp[1].audio_bus,
            OutputId::Recorder => self.recording.audio_bus,
            OutputId::Srt => self.srt.audio_bus,
            OutputId::Ndi => self.ndi.audio_bus,
            OutputId::Sdi => self.sdi.audio_bus,
            OutputId::Hdmi => self.hdmi.audio_bus,
        }
    }

    pub fn set_audio_bus(&mut self, id: OutputId, bus: AudioBusId) {
        match id {
            OutputId::Rtmp1 => self.rtmp[0].audio_bus = bus,
            OutputId::Rtmp2 => self.rtmp[1].audio_bus = bus,
            OutputId::Recorder => self.recording.audio_bus = bus,
            OutputId::Srt => self.srt.audio_bus = bus,
            OutputId::Ndi => self.ndi.audio_bus = bus,
            OutputId::Sdi => self.sdi.audio_bus = bus,
            OutputId::Hdmi => self.hdmi.audio_bus = bus,
        }
    }
}
