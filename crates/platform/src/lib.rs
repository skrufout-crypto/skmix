//! Thread-affine operating system services. Handles never escape this crate.
#![deny(unsafe_code)]

mod crash;
#[cfg(all(windows, feature = "mem-diag"))]
pub use os::memory;
#[allow(unsafe_code)]
mod os;
pub use crash::{failed, install_crash_handler};

pub use os::{writer_cycles, Execution, ProAudio, Resources};

#[derive(Default, Debug, Clone, Copy)]
pub struct Sample {
    pub rss: u64,
    pub private_bytes: u64,
    pub handles: u32,
    pub threads: u32,
    pub cycles: Option<u64>,
    pub cpu_us: u64,
    pub logical: u32,
    pub reference_mhz: Option<u32>,
    pub gpu: [Option<f64>; 3],
    pub other_gpu: Option<f64>,
}

fn logical_cpus() -> u32 {
    std::thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok())
        .unwrap_or(1)
}

#[cfg(not(windows))]
pub use os::writer_us;

#[cfg(windows)]
#[must_use]
pub const fn writer_us() -> Option<u64> {
    None
}
