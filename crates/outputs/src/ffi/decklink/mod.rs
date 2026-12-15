//! Thread-affine `DeckLink` playback handle. No address is exposed to the mixer.
use crate::sdi_out::abi::{Config, Counters, Error, Playback};
use skmix_core::MediaError;
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

extern "C" {
    fn skmix_decklink_output_open(
        config: *const Config,
        handle: *mut *mut c_void,
        error: *mut Error,
    ) -> i32;
    fn skmix_decklink_output_schedule(
        handle: *mut c_void,
        video: *const u8,
        stride: u32,
        stereo: *const i32,
        audio_frames: u32,
        age_ns: u64,
        error: *mut Error,
    ) -> i32;
    fn skmix_decklink_output_poll(
        handle: *mut c_void,
        advance: u32,
        counters: *mut Counters,
        error: *mut Error,
    ) -> i32;
    fn skmix_decklink_output_close(handle: *mut c_void, error: *mut Error) -> i32;
}

pub(crate) struct Output {
    handle: Option<NonNull<c_void>>,
    config: Config,
}

impl Output {
    pub(crate) fn open(config: &Config) -> Result<Self, MediaError> {
        let mut handle = ptr::null_mut();
        let mut error = Error([0; 512]);
        // SAFETY: The shim copies config and writes to distinct, initialized
        // slots. A successful call transfers one handle to this OS thread.
        let code = unsafe { skmix_decklink_output_open(config, &raw mut handle, &raw mut error) };
        error.check(code)?;
        let handle = NonNull::new(handle).ok_or(MediaError::DeviceUnavailable)?;
        Ok(Self {
            handle: Some(handle),
            config: *config,
        })
    }

    fn handle(&self) -> Result<*mut c_void, MediaError> {
        self.handle
            .map(NonNull::as_ptr)
            .ok_or(MediaError::Disconnected)
    }
}

impl Playback for Output {
    fn schedule(
        &mut self,
        video: &[u8],
        stride: u32,
        pcm: &[i32],
        age_ns: u64,
    ) -> Result<(), MediaError> {
        let handle = self.handle()?;
        let frames = self.config.check_buffers(video, stride, pcm)?;
        let mut error = Error([0; 512]);
        // SAFETY: The validated buffers hold 1080 complete rows and exactly
        // frames stereo pairs. DeckLink copies both before returning. The live
        // handle is owned exclusively by this thread.
        let code = unsafe {
            skmix_decklink_output_schedule(
                handle,
                video.as_ptr(),
                stride,
                pcm.as_ptr(),
                frames,
                age_ns,
                &raw mut error,
            )
        };
        error.check(code)
    }

    fn poll(&mut self, advance: bool) -> Result<Counters, MediaError> {
        let handle = self.handle()?;
        let mut counters = Counters::default();
        let mut error = Error([0; 512]);
        // SAFETY: The handle is live and confined to this thread. The two
        // disjoint writable structs remain valid throughout the call.
        let code = unsafe {
            skmix_decklink_output_poll(
                handle,
                u32::from(advance),
                &raw mut counters,
                &raw mut error,
            )
        };
        error.check(code)?;
        Ok(counters)
    }

    fn close(&mut self) -> Result<(), MediaError> {
        if let Some(handle) = self.handle.take() {
            let mut error = Error([0; 512]);
            // SAFETY: Taking the sole handle consumes it once, including
            // error paths. Close joins native work on the opening thread.
            let code = unsafe { skmix_decklink_output_close(handle.as_ptr(), &raw mut error) };
            error.check(code)?;
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
