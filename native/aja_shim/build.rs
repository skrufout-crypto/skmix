//! Build only the local adapter. Vendor headers and static libraries come
//! from an installed, plugin-free AJA SDK, outside the source tree.
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn library(prefix: &Path, windows: bool) -> PathBuf {
    for subdir in ["lib", "lib64", "lib/x86_64-linux-gnu"] {
        let dir = prefix.join(subdir);
        let plain = dir.join(if windows {
            "ajantv2.lib"
        } else {
            "libajantv2.a"
        });
        if plain.is_file() {
            return plain;
        }
        // The Windows install name depends on the MSVC toolset. Use the
        // release DLL runtime (/MD), including for debug Rust binaries.
        if windows && dir.is_dir() {
            let mut candidates = fs::read_dir(&dir)
                .expect("cannot list AJA library directory")
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("ajantv2_vs") && name.ends_with("_MD.lib")
                })
                .map(|entry| entry.path())
                .filter(|path| path.is_file());
            if let Some(path) = candidates.next() {
                assert!(
                    candidates.next().is_none(),
                    "multiple AJA /MD toolsets in {}",
                    dir.display()
                );
                return path;
            }
        }
    }
    panic!(
        "cannot find a static release libajantv2 under {}",
        prefix.display()
    );
}

pub fn build() {
    let prefix = PathBuf::from(env::var_os("AJA_NTV2_SDK_DIR").expect("missing AJA SDK prefix"));
    let windows = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let headers = prefix.join("include/libajantv2");
    let includes = headers.join("ajantv2/includes");
    assert!(
        includes.join("ntv2card.h").is_file(),
        "AJA_NTV2_SDK_DIR must point to the cmake --install prefix"
    );
    let lib = library(&prefix, windows);
    let dir = "../../native/aja_shim";
    for file in ["aja_shim.cpp", "aja_shim.h", "../skmix_sdi.h"] {
        println!("cargo:rerun-if-changed={dir}/{file}");
    }
    println!("cargo:rerun-if-changed={}", headers.display());
    println!("cargo:rerun-if-changed={}", lib.display());
    let mut compiler = cc::Build::new();
    compiler
        .cpp(true)
        .std("c++17")
        .include(&headers)
        .include(includes)
        .include(headers.join(if windows {
            "ajantv2/src/win"
        } else {
            "ajantv2/src/lin"
        }))
        .define("AJASTATIC", None)
        .define("AJA_USE_CPLUSPLUS11", None)
        .define("NTV2_USE_CPLUSPLUS11", None)
        .define("NTV2_PREVENT_PLUGIN_LOAD", None)
        .file(format!("{dir}/aja_shim.cpp"));
    let system: &[&str] = if windows {
        compiler
            .flag("/EHsc")
            .flag("/utf-8")
            .define("MSWindows", None)
            .define("AJA_WINDOWS", None)
            .define("AJA_NO_AUTOIMPORT", None)
            .define("WIN32_LEAN_AND_MEAN", None)
            .define("NOMINMAX", None)
            .define("_CRT_SECURE_NO_WARNINGS", None);
        &[
            "advapi32", "comctl32", "netapi32", "odbc32", "psapi", "rpcrt4", "setupapi", "shell32",
            "shlwapi", "user32", "wbemuuid", "winmm", "ws2_32", "wsock32", "bcrypt", "ole32",
            "oleaut32",
        ]
    } else {
        compiler.define("AJALinux", None).define("AJA_LINUX", None);
        &["rt", "pthread", "dl", "udev"]
    };
    compiler.compile("skmix_aja_shim");
    println!(
        "cargo:rustc-link-search=native={}",
        lib.parent().unwrap().display()
    );
    let name = lib.file_stem().unwrap().to_str().unwrap();
    println!(
        "cargo:rustc-link-lib=static={}",
        name.strip_prefix("lib").unwrap_or(name)
    );
    for name in system {
        println!("cargo:rustc-link-lib={name}");
    }
}
