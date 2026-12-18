//! Real-time loopback traffic, driven by `scripts/network_lab.py`.
#![forbid(unsafe_code)]

#[cfg(feature = "srt")]
#[path = "network_bench/lab.rs"]
mod lab;

#[cfg(feature = "srt")]
fn main() {
    lab::run();
}

#[cfg(not(feature = "srt"))]
fn main() {
    eprintln!("Rebuild the network_bench example with --features srt");
    std::process::exit(2);
}
