//! Session-level ownership. The same counters are held by capture, discovery
//! and output sockets. Lazy acquisition also allows systems without the SDK.
use skmix_core::{MediaError, OutputId};

#[derive(Default)]
pub struct RuntimeGuards {
    #[cfg(feature = "srt")]
    srt: Option<crate::srt_out::SrtRuntime>,
    #[cfg(feature = "ndi")]
    ndi: Option<skmix_inputs::ndi::NdiLifecycle>,
}

impl RuntimeGuards {
    /// Pin a network runtime before opening the first consumer. Dropping
    /// individual outputs no longer unloads the process-wide library.
    /// # Errors
    /// Returns initialization failures. Other guards remain usable.
    pub fn ensure(&mut self, id: OutputId) -> Result<(), MediaError> {
        #[cfg(feature = "srt")]
        if id == OutputId::Srt && self.srt.is_none() {
            self.srt = Some(crate::srt_out::SrtRuntime::acquire()?);
        }
        #[cfg(feature = "ndi")]
        if id == OutputId::Ndi && self.ndi.is_none() {
            self.ndi = Some(skmix_inputs::ndi::NdiLifecycle::load()?);
        }
        Ok(())
    }
}
