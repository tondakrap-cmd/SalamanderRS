//! Links libarchive and libsodium. Environment variables for packaging:
//!
//! - `SALAMANDER_SODIUM_STATIC`: directory with `libsodium.a`, linked statically. Used by the
//!   RPM for AlmaLinux, where libsodium has another soname or is not in the base repositories.
//! - `SALAMANDER_OLD_GLIBC`: the object of `packaging/rpm/old-glibc.s`, linked to the RPM so that
//!   it runs with the older glibc of AlmaLinux 9.
//! - `SALAMANDER_ARCHIVE_STATIC`: directory with static `libarchive.a` and its dependencies,
//!   used by the Android library (`android/build-native.sh`).
//! - `SALAMANDER_WINDOWS_LIBS`: directory with import libraries of the Windows DLLs, set by
//!   `packaging/windows/build-windows.sh`, which also provides `SALAMANDER_WINDOWS_RESOURCE`,
//!   the compiled icon and version information.

use std::env;
use std::path::Path;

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

fn link_linux(gui: bool) {
    for name in ["PKG_CONFIG_PATH", "PKG_CONFIG_LIBDIR"] {
        variable(name);
    }
    // Installing, upgrading or removing a development package changes one of these directories,
    // so the libraries are looked up again.
    for dir in pkg_config::get_variable("pkg-config", "pc_path").iter().flat_map(env::split_paths) {
        if dir.is_dir() {
            println!("cargo:rerun-if-changed={}", dir.display());
        }
    }
    link_shared("libarchive", "archive", "libarchive.so.13");
    if !gui {
        return;
    }
    if let Some(object) = variable("SALAMANDER_OLD_GLIBC") {
        println!("cargo:rerun-if-changed={object}");
        for argument in [&object, "-Wl,--wrap=hypot", "-Wl,--wrap=hypotf"] {
            println!("cargo:rustc-link-arg-bins={argument}");
        }
    }
    match variable("SALAMANDER_SODIUM_STATIC") {
        Some(dir) => {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=static=sodium");
        }
        None => link_shared("libsodium", "sodium", "libsodium.so.23"),
    }
}

/// Links the library of the development package `package`, whatever its soname is (Arch has
/// libsodium.so.26); the linker reads it from the library. Without the development package
/// `soname` is linked, so the runtime packages (libarchive13, libsodium23) are enough.
fn link_shared(package: &str, name: &str, soname: &str) {
    let library = pkg_config::get_variable(package, "libdir")
        .ok()
        .map(|dir| Path::new(&dir).join(format!("lib{name}.so")))
        .and_then(|link| Some((link.parent()?.to_owned(), link.canonicalize().ok()?)));
    match library {
        Some((dir, file)) => {
            // The file has the version in its name, so an upgrade replaces it with another one.
            println!("cargo:rerun-if-changed={}", file.display());
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-lib=dylib={name}");
        }
        None => println!("cargo:rustc-link-lib=dylib:+verbatim={soname}"),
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
