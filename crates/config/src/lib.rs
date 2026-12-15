//! Versioned SKMIX session format and validated persistence.
#![forbid(unsafe_code)]

mod schema;
pub mod storage;
mod template;
mod validation;

pub use schema::*;
pub use skmix_core::{ChannelId, FrameRate, OutputId};
pub use storage::*;
pub use template::sports_template;
pub use validation::*;
