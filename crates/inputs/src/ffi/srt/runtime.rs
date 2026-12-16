use std::sync::Mutex;

use skmix_core::MediaError;

use super::raw;

static REFERENCES: Mutex<usize> = Mutex::new(0);

/// Acquire before starting a channel, release only after its worker has joined.
/// The final release is synchronous so native code cannot outlive process exit.
pub struct SrtRuntime(());

impl SrtRuntime {
    /// Retain the same process runtime for capture, playback and socket restarts.
    ///
    /// # Errors
    /// Returns an error if native startup fails.
    pub fn acquire() -> Result<Self, MediaError> {
        let mut references = REFERENCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *references == 0 {
            // SAFETY: Process-wide startup, logging policy and cleanup are
            // serialized. No sockets exist until the first startup succeeds.
            unsafe {
                if raw::srt_startup() < 0 {
                    return Err(MediaError::Network("SRT startup failed".into()));
                }
                // Never let native diagnostics print connection parameters.
                raw::srt_setloglevel(-1);
            }
        }
        *references += 1;
        Ok(Self(()))
    }
}

impl Drop for SrtRuntime {
    fn drop(&mut self) {
        let mut references = REFERENCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *references -= 1;
        if *references == 0 {
            // SAFETY: Each socket holds a guard through srt_close. All workers
            // have joined, and new acquisitions wait for this call to return.
            unsafe { raw::srt_cleanup() };
        }
    }
}
