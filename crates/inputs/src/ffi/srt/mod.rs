//! Socket and custom MPEG-TS transport for the `FFmpeg` adapter. No native
//! descriptor or callback is exposed to the channel implementation.
#![forbid(unsafe_op_in_unsafe_fn)]

mod avio;
mod runtime;
mod socket;

pub(super) use avio::Avio;
pub(crate) use runtime::SrtRuntime;
pub(crate) use socket::{Listener, SrtSocket};

// Generated directly from the installed C SDK. C identifiers, the complete
// enum constants and layout details are outside the handwritten Rust API.
#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code
)]
#[allow(clippy::upper_case_acronyms)]
mod raw {
    include!(concat!(env!("OUT_DIR"), "/srt_bindings.rs"));
}

/// Statistics of one connection. Loss and rate cover the last sampling window.
#[derive(Debug, Clone, Copy, Default)]
pub struct SrtStats {
    pub rtt_ms: f64,
    pub loss_pct: f64,
    pub mbps: f64,
    pub packets: i64,
}
