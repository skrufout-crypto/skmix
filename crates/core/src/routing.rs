//! Physical stereo inputs and independently metered output mixes.
use crate::{AudioLevels, ChannelId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AudioBusId {
    #[default]
    Master,
    BusA,
    BusB,
}

impl AudioBusId {
    pub const ALL: [Self; 3] = [Self::Master, Self::BusA, Self::BusB];
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioInputId {
    Channel(ChannelId),
    ExternalCpal,
}

impl AudioInputId {
    pub const ALL: [Self; 5] = [
        Self::Channel(ChannelId::ALL[0]),
        Self::Channel(ChannelId::ALL[1]),
        Self::Channel(ChannelId::ALL[2]),
        Self::Channel(ChannelId::ALL[3]),
        Self::ExternalCpal,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Channel(id) => id.index(),
            Self::ExternalCpal => 4,
        }
    }
}

/// Four independent crosspoints. A destination receiving two tracks takes
/// the arithmetic mean, including in an asymmetric custom matrix.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelMatrix2x2 {
    pub l_to_l: bool,
    pub l_to_r: bool,
    pub r_to_l: bool,
    pub r_to_r: bool,
}

impl Default for ChannelMatrix2x2 {
    fn default() -> Self {
        Self::STEREO
    }
}

impl ChannelMatrix2x2 {
    pub const STEREO: Self = Self {
        l_to_l: true,
        l_to_r: false,
        r_to_l: false,
        r_to_r: true,
    };
    pub const SWAP: Self = Self {
        l_to_l: false,
        l_to_r: true,
        r_to_l: true,
        r_to_r: false,
    };
    pub const MONO_L: Self = Self {
        l_to_l: true,
        l_to_r: true,
        r_to_l: false,
        r_to_r: false,
    };
    pub const MONO_R: Self = Self {
        l_to_l: false,
        l_to_r: false,
        r_to_l: true,
        r_to_r: true,
    };
    pub const MONO_SUM: Self = Self {
        l_to_l: true,
        l_to_r: true,
        r_to_l: true,
        r_to_r: true,
    };

    #[must_use]
    pub fn apply(self, [left, right]: [f32; 2]) -> [f32; 2] {
        let fold = |l, r| match (l, r) {
            (true, false) => left,
            (false, true) => right,
            (true, true) => 0.5 * left + 0.5 * right,
            (false, false) => 0.0,
        };
        [
            fold(self.l_to_l, self.r_to_l),
            fold(self.l_to_r, self.r_to_r),
        ]
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct AudioInputMetrics {
    pub levels: AudioLevels,
    pub sends: [bool; 3],
    pub afv: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioBusMetrics {
    pub levels: AudioLevels,
    pub true_peak_dbtp: [f32; 2],
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
    pub integrated_lufs: f32,
    pub clipped_samples: u64,
}

impl Default for AudioBusMetrics {
    fn default() -> Self {
        Self {
            levels: AudioLevels::default(),
            true_peak_dbtp: [f32::NEG_INFINITY; 2],
            momentary_lufs: f32::NEG_INFINITY,
            short_term_lufs: f32::NEG_INFINITY,
            integrated_lufs: f32::NEG_INFINITY,
            clipped_samples: 0,
        }
    }
}
