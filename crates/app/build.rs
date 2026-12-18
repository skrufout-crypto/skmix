#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=skmix.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Use the Windows segment heap for the whole media process, including
        // native libraries. Do not change the allocator of tools or tests.
        let directory = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo package directory");
        println!("cargo:rustc-link-arg-bin=skmix=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=skmix=/MANIFESTINPUT:{directory}/skmix.manifest");
    }
}
