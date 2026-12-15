//! C entry points of `native/decklink_shim`. All transfers are synchronous borrows.
use crate::sdi::{
    abi::{self, Config, Device, Error, Frame},
    SdiDevice, Session,
};
use skmix_core::MediaError;
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    slice,
};

#[repr(C)]
struct Sink {
    user: *mut c_void,
    should_stop: unsafe extern "C" fn(*mut c_void) -> i32,
    frame: unsafe extern "C" fn(*mut c_void, *const Frame),
    elapsed: unsafe extern "C" fn(*mut c_void, u64),
}

extern "C" {
    fn skmix_decklink_enumerate(
        out: *mut Device,
        capacity: u32,
        count: *mut u32,
        error: *mut Error,
    ) -> i32;
    fn skmix_decklink_run(cfg: *const Config, sink: *const Sink, error: *mut Error) -> i32;
}

pub(crate) fn enumerate() -> Result<Vec<SdiDevice>, MediaError> {
    // COM initialization and teardown stay on a dedicated MTA thread.
    std::thread::spawn(|| {
        abi::enumerate(
            cfg!(skmix_decklink_mock),
            |devices, capacity, count, error| {
                // SAFETY: The zeroed array has capacity writable elements. The shim
                // never retains its arguments and count/error are separate outputs.
                unsafe { skmix_decklink_enumerate(devices.as_mut_ptr(), capacity, count, error) }
            },
        )
    })
    .join()
    .map_err(|_| MediaError::DeviceUnavailable)?
}

pub(crate) fn run(cfg: &Config, session: &Session) -> Result<(), MediaError> {
    let mut error = Error([0; 512]);
    let sink = Sink {
        user: std::ptr::from_ref(session).cast_mut().cast(),
        should_stop,
        frame,
        elapsed,
    };
    // SAFETY: run joins the callbacks before returning. The shared Session
    // stays alive at this address, with synchronized callback state.
    let code = unsafe { skmix_decklink_run(cfg, &raw const sink, &raw mut error) };
    abi::check(code, &error)
}

// SAFETY: Only run installs this callback, with a live shared Session.
unsafe extern "C" fn should_stop(user: *mut c_void) -> i32 {
    // SAFETY: run holds a shared borrow until the driver has stopped.
    let session = unsafe { &*user.cast::<Session>() };
    i32::from(catch_unwind(AssertUnwindSafe(|| session.service())).unwrap_or(true))
}

// SAFETY: The native duration observer shares the session's callback lifetime.
unsafe extern "C" fn elapsed(user: *mut c_void, nanos: u64) {
    // SAFETY: Session outlives all observers and the histogram is atomic.
    let session = unsafe { &*user.cast::<Session>() };
    session.elapsed(nanos);
}

// SAFETY: The shim owns all referenced buffers for this invocation.
unsafe extern "C" fn frame(user: *mut c_void, raw: *const Frame) {
    // SAFETY: user is our live Session and raw points to the shim's initialized
    // stack descriptor. Neither borrow escapes this synchronous callback.
    let (session, f) = unsafe { (&*user.cast::<Session>(), &*raw) };
    let Some((v, a)) = f.lengths() else {
        session.invalid();
        return;
    };
    // SAFETY: Nonzero ranges only occur for non-null addresses. The SDK
    // guarantees stride*height video and frames*channels complete PCM values.
    let (video, audio) = unsafe {
        (
            if v == 0 {
                &[][..]
            } else {
                slice::from_raw_parts(f.video, v)
            },
            if a == 0 {
                &[][..]
            } else {
                slice::from_raw_parts(f.audio, a)
            },
        )
    };
    if catch_unwind(AssertUnwindSafe(|| session.frame(f, video, audio))).is_err() {
        session.invalid();
    }
}
