//! SKMIX application boundary. No windowing, network or filesystem calls on
//! the Program thread. The UI only sends commands and polls cached state.
#![forbid(unsafe_code)]
#![recursion_limit = "256"]

mod channels;
mod controller;
pub mod logging;
#[cfg(all(windows, feature = "mem-diag"))]
mod memory;
mod monitor;
mod program;
#[cfg(feature = "lab")]
mod rehearsal;
mod resources;
#[cfg(feature = "gui")]
mod window;

pub use controller::{AppController, Launch, Request, Shutdown};
#[cfg(feature = "lab")]
pub use rehearsal::Scenario;
#[cfg(feature = "gui")]
pub use window::run_gui;
