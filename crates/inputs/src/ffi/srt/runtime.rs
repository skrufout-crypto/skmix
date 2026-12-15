use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, TryLockError,
    },
    thread,
    time::Duration,
};

use skmix_core::MediaError;

use super::raw;

struct State {
    references: usize,
    started: bool,
    reaper: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    references: 0,
    started: false,
    reaper: false,
});

pub(crate) struct SrtRuntime(());

impl SrtRuntime {
    pub(crate) fn acquire() -> Result<Self, MediaError> {
        Self::acquire_cancellable(&AtomicBool::new(false))
    }

    pub(crate) fn acquire_cancellable(stop: &AtomicBool) -> Result<Self, MediaError> {
        // A new channel can arrive while a previous generation's native
        // garbage collector is joining. Keep this wait interruptible too.
        let mut state = loop {
            if stop.load(Ordering::Acquire) {
                return Err(MediaError::Disconnected);
            }
            match STATE.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(err)) => break err.into_inner(),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
            }
        };
        if !state.started {
            // SAFETY: Process-wide startup, logging policy and cleanup are
            // serialized. No sockets exist until the first startup succeeds.
            unsafe {
                if raw::srt_startup() < 0 {
                    return Err(MediaError::Network("SRT startup failed".into()));
                }
                // Never let native diagnostics print connection parameters.
                raw::srt_setloglevel(-1);
            }
            state.started = true;
        }
        state.references += 1;
        Ok(Self(()))
    }
}

fn cleanup_if_idle() {
    // Let a channel restart immediately without tearing down the native
    // worker pool. A restarted channel takes a new reference under the lock.
    thread::sleep(Duration::from_millis(250));
    let mut state = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.references == 0 && state.started {
        // SAFETY: All socket destructors completed before the count reached
        // zero. The same lock excludes new startup until cleanup returns.
        unsafe { raw::srt_cleanup() };
        state.started = false;
    }
    state.reaper = false;
}

impl Drop for SrtRuntime {
    fn drop(&mut self) {
        let mut state = STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.references -= 1;
        if state.references == 0 && !state.reaper {
            state.reaper = true;
            // The final native garbage-collector join must not delay stop().
            if thread::Builder::new()
                .name("srt-cleanup".into())
                .spawn(cleanup_if_idle)
                .is_err()
            {
                drop(state);
                cleanup_if_idle();
            }
        }
    }
}
