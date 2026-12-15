#[cfg(feature = "aja-ntv2")]
#[path = "../../native/aja_shim/build.rs"]
mod aja_build;
#[cfg(feature = "decklink")]
#[path = "../../native/decklink_shim/build.rs"]
mod decklink_build;

#[cfg(any(feature = "decklink", feature = "aja-ntv2"))]
fn adapter(name: &str, variable: &str, build: fn()) {
    println!("cargo:rerun-if-env-changed={variable}");
    println!("cargo:rerun-if-changed=../../native/skmix_sdi.h");
    println!("cargo:rerun-if-changed=../../native/{name}_shim");
    if std::env::var_os(variable).is_some() {
        build();
    } else {
        println!("cargo:rustc-cfg=skmix_{name}_mock");
        println!("cargo:rerun-if-changed=../../native/sdi_mock.cpp");
        let mut cpp = cc::Build::new();
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            cpp.flag("/EHsc");
        }
        // Distinct translation unit names prevent MSVC LNK4255 when both
        // simulated drivers are bundled into the same Rust static archive.
        let unit =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo build directory"))
                .join(format!("mock_{name}.cpp"));
        std::fs::write(&unit, "#include \"sdi_mock.cpp\"\n").expect("write mock translation unit");
        cpp.cpp(true)
            .std("c++17")
            .define(format!("SKMIX_{}", name.to_uppercase()).as_str(), None)
            .include("../../native")
            .file(unit)
            .compile(&format!("skmix_{name}_mock"));
    }
}

fn main() {
    println!("cargo:rustc-check-cfg=cfg(skmix_decklink_mock)");
    println!("cargo:rustc-check-cfg=cfg(skmix_aja_mock)");
    #[cfg(feature = "decklink")]
    adapter("decklink", "DECKLINK_SDK_DIR", decklink_build::build);
    #[cfg(feature = "aja-ntv2")]
    adapter("aja", "AJA_NTV2_SDK_DIR", aja_build::build);
    #[cfg(feature = "srt")]
    build_srt();
}

#[cfg(feature = "srt")]
fn build_srt() {
    use std::{env, path::PathBuf};

    println!("cargo:rerun-if-env-changed=SRT_DIR");
    println!("cargo:rerun-if-env-changed=LIBCLANG_PATH");
    let includes = if let Some(prefix) = env::var_os("SRT_DIR") {
        let prefix = PathBuf::from(prefix);
        let official = prefix.join("lib/Release-x64");
        if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
            && official.join("srt.lib").is_file()
        {
            // The official Haivision MSVC x64 distribution ships static
            // libraries and their dependencies in this directory (libsrt.props).
            println!("cargo:rustc-link-search=native={}", official.display());
            for library in ["srt", "libssl", "libcrypto"] {
                println!("cargo:rustc-link-lib=static={library}");
            }
            for system in ["crypt32", "ws2_32", "user32", "advapi32"] {
                println!("cargo:rustc-link-lib={system}");
            }
        } else {
            println!(
                "cargo:rustc-link-search=native={}",
                prefix.join("lib").display()
            );
            println!("cargo:rustc-link-lib=dylib=srt");
        }
        vec![prefix.join("include")]
    } else {
        let linux = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
        let sdk = pkg_config::Config::new()
            .cargo_metadata(!linux)
            .atleast_version("1.5")
            .probe("srt")
            .expect("install libsrt 1.5 development files or point SRT_DIR at its SDK prefix");
        if linux {
            // Ubuntu's libavformat already loads libsrt-gnutls. Keep the
            // OpenSSL SDK's C++ globals private to avoid symbol interposition
            // and running two destructors on the same state during exit.
            let lib = PathBuf::from(
                pkg_config::get_variable("srt", "libdir")
                    .expect("libsrt pkg-config file must provide libdir"),
            );
            assert!(
                lib.join("libsrt.a").is_file(),
                "install libsrt-openssl-dev with its static archive"
            );
            println!("cargo:rustc-link-search=native={}", lib.display());
            println!("cargo:rustc-link-lib=static:-bundle=srt");
            println!("cargo:rustc-link-arg=-Wl,--exclude-libs,libsrt.a");
            for library in ["stdc++", "ssl", "crypto"] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
        sdk.include_paths
    };
    let mut builder = bindgen::Builder::default()
        .header_contents(
            "skmix_srt.h",
            "#include <srt/srt.h>\n#if SRT_VERSION_MAJOR != 1 || SRT_VERSION_MINOR != 5\n#error Expected libsrt 1.5.x\n#endif\n",
        )
        .allowlist_function("srt_(startup|cleanup|setloglevel|getlasterror|create_socket|close)")
        .allowlist_function("srt_(bind|listen|accept|connect|getsockstate|setsockflag|getsockflag)")
        .allowlist_function("srt_(recvmsg|bistats)")
        .allowlist_type("SRT_ERRNO")
        .prepend_enum_name(false)
        .layout_tests(false)
        .generate_comments(false)
        .derive_debug(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));
    for path in includes {
        builder = builder.clang_arg(format!("-I{}", path.display()));
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build directory"));
    builder
        .generate()
        .expect("could not generate libsrt bindings with libclang")
        .write_to_file(output.join("srt_bindings.rs"))
        .expect("could not write generated bindings");
}
