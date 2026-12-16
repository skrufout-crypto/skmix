//! Versioned SKMIX session format and validated persistence.
#![forbid(unsafe_code)]

mod routing;
mod schema;
pub mod storage;
mod template;
mod validation;

pub use routing::*;
pub use schema::*;
pub use skmix_core::{AudioBusId, AudioInputId, ChannelId, ChannelMatrix2x2, FrameRate, OutputId};
pub use storage::*;
pub use template::sports_template;
pub use validation::*;
