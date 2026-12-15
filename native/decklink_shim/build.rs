//! Called by `crates/inputs/build.rs` only for a configured `DeckLink` SDK.
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn sdk_include(root: &Path, windows: bool) -> PathBuf {
    let (file, platform) = if windows {
        ("DeckLinkAPI.idl", "Win")
    } else {
        ("DeckLinkAPI.h", "Linux")
    };
    let os = root.join(platform);
    [
        os.join("include"),
        os,
        root.join("include"),
        root.to_owned(),
    ]
    .into_iter()
    .find(|dir| dir.join(file).is_file())
    .unwrap_or_else(|| panic!("Cannot find {platform}/include/{file} under DECKLINK_SDK_DIR"))
}

fn generate_midl(cpp: &mut cc::Build, include: &Path, output: &Path) {
    // Rust can locate MSVC even from a regular PowerShell session. Use the
    // same Windows Kit and compiler environment for MIDL's C preprocessor.
    let compiler = cpp.get_compiler();
    let midl = compiler
        .get_envs()
        .rfind(|(key, _)| key.eq_ignore_ascii_case(std::ffi::OsStr::new("PATH")))
        .and_then(|(_, path)| {
            env::split_paths(path)
                .map(|dir| dir.join("midl.exe"))
                .find(|file| file.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("midl.exe"));
    let mut command = Command::new(midl);
    let status = command
        .envs(compiler.get_envs())
        .current_dir(output)
        .args(["/nologo", "/env", "x64", "/char", "signed", "/I"])
        .arg(include)
        .args([
            "/h",
            "DeckLinkAPI_h.h",
            "/iid",
            "DeckLinkAPI_i.c",
            "/tlb",
            "DeckLinkAPI.tlb",
        ])
        .arg(include.join("DeckLinkAPI.idl"))
        .status()
        .expect("Install the x64 Windows SDK with MIDL and MSVC");
    assert!(status.success(), "MIDL failed to compile DeckLinkAPI.idl");
    cpp.include(output)
        .file(output.join("DeckLinkAPI_i.c"))
        .flag("/EHsc");
}

pub fn build() {
    let sdk = PathBuf::from(env::var_os("DECKLINK_SDK_DIR").expect("missing DECKLINK_SDK_DIR"));
    assert!(sdk.is_absolute(), "DECKLINK_SDK_DIR must be absolute");
    let windows = match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => true,
        Ok("linux") => false,
        _ => panic!("DeckLink capture requires Windows or Linux"),
    };
    let include = sdk_include(&sdk, windows);
    let shim = Path::new("../../native/decklink_shim");
    println!("cargo:rerun-if-env-changed=DECKLINK_SDK_DIR");
    println!("cargo:rerun-if-changed={}", include.display());
    println!("cargo:rerun-if-changed={}", shim.display());
    println!("cargo:rerun-if-changed=../../native/skmix_sdi.h");

    let mut cpp = cc::Build::new();
    cpp.cpp(true)
        .std("c++17")
        .include(&include)
        .file(shim.join("decklink_shim.cpp"));
    let header = if windows {
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("missing OUT_DIR"));
        generate_midl(&mut cpp, &include, &out);
        out.join("DeckLinkAPI_h.h")
    } else {
        cpp.file(include.join("DeckLinkAPIDispatch.cpp"));
        include.join("DeckLinkAPI.h")
    };
    // Modern SDKs move CPU access from the frame to IDeckLinkVideoBuffer.
    let contents = fs::read(header).expect("Cannot read DeckLink API header");
    if contents
        .split(|c| !c.is_ascii_alphanumeric() && *c != b'_')
        .any(|token| token == b"IID_IDeckLinkVideoBuffer")
    {
        cpp.define("SKMIX_DECKLINK_VIDEO_BUFFER", None);
    }
    cpp.compile("skmix_decklink");
    if windows {
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=oleaut32");
        println!("cargo:rustc-link-lib=uuid");
    } else {
        println!("cargo:rustc-link-lib=dl");
        println!("cargo:rustc-link-lib=pthread");
    }
}
