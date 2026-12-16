//! Master-clock driven stereo audio. One asynchronous sinc resampler per input.
#![forbid(unsafe_code)]

#[cfg(test)]
mod drift;
mod engine;
#[cfg(feature = "cpal")]
mod external;
mod lane;
mod loudness;
mod process;

pub use engine::AudioEngine;
#[cfg(feature = "cpal")]
pub use external::{CpalInput, CpalStats};
pub use lane::{LaneStats, TARGET_MS};
pub use process::{AudioProcessor, AudioStats, RAMP_SAMPLES};
