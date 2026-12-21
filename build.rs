//! Links libarchive and libsodium. Environment variables for packaging:
//!
//! - `SALAMANDER_SODIUM_STATIC`: directory with `libsodium.a`, linked statically. Used by the
//!   RPM for AlmaLinux, where libsodium has another soname or is not in the base repositories.
//! - `SALAMANDER_ARCHIVE_STATIC`: directory with static `libarchive.a` and its dependencies,
//!   used by the Android library (`android/build-native.sh`).
//! - `SALAMANDER_WINDOWS_LIBS`: directory with import libraries of the Windows DLLs, set by
//!   `packaging/windows/build-windows.sh`, which also provides `SALAMANDER_WINDOWS_RESOURCE`,
//!   the compiled icon and version information.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let gui = env::var_os("CARGO_FEATURE_GUI").is_some();
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => link_windows(),
        Ok("android") => link_android(),
        _ => link_linux(gui),
    }
}

fn variable(name: &str) -> Option<String> {
    println!("cargo:rerun-if-env-changed={name}");
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Links system libraries by their stable sonames so only the runtime packages
/// (libarchive13, libsodium23) are needed, not the -dev packages with unversioned symlinks.
fn link_linux(gui: bool) {
    println!("cargo:rustc-link-lib=dylib:+verbatim=libarchive.so.13");
    if !gui {
        return;
    }
    match variable("SALAMANDER_SODIUM_STATIC") {
        Some(dir) => {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=static=sodium");
        }
        None => println!("cargo:rustc-link-lib=dylib:+verbatim=libsodium.so.23"),
    }
}

fn link_windows() {
    if let Some(dir) = variable("SALAMANDER_WINDOWS_LIBS") {
        println!("cargo:rustc-link-search=native={dir}");
    }
    println!("cargo:rustc-link-lib=dylib=archive");
    println!("cargo:rustc-link-lib=dylib=sodium");
    if let Some(resource) = variable("SALAMANDER_WINDOWS_RESOURCE") {
        println!("cargo:rerun-if-changed={resource}");
        println!("cargo:rustc-link-arg-bins={resource}");
    }
}

fn link_android() {
    if let Some(dir) = variable("SALAMANDER_ARCHIVE_STATIC") {
        println!("cargo:rustc-link-search=native={dir}");
    }
    for library in ["archive", "lzma", "zstd", "bz2"] {
        println!("cargo:rustc-link-lib=static={library}");
    }
    // zlib is a part of Android.
    println!("cargo:rustc-link-lib=dylib=z");
}
