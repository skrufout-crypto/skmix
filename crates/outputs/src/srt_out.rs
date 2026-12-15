//! SRT transport for the isolated MPEG-TS muxing worker. Each connection owns
//! its native socket. The output worker keeps the runtime alive across retries.

pub(crate) use crate::ffi::srt::SrtRuntime;
pub use crate::ffi::srt::SrtSocket as SrtOutput;
