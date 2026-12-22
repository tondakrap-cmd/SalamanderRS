#!/bin/bash
# Cross-compiles the Windows version on Linux and packs it into
#   target/windows/salamander-rs-<version>-setup.exe     installer (per user, no admin rights)
#   target/windows/salamander-rs-<version>-windows.zip   the same files without an installer
#
# With --tests also builds the unit tests with the DLLs they need, to be run on Windows:
#   target/windows/tests/salamander-rs-tests.exe
#
# GTK 4, libarchive and libsodium come as prebuilt DLLs from conda-forge.
#
# Requirements: cargo with the x86_64-pc-windows-gnu target
# (`rustup target add x86_64-pc-windows-gnu`), mingw-w64, makensis (package nsis),
# rsvg-convert (librsvg2-bin), convert (imagemagick), glib-compile-schemas, python3,
# zip and curl.
#
#   WINDOWS_PREFIX  existing conda prefix with the win-64 packages (default: created in
#                   target/windows/prefix)
#   MICROMAMBA      micromamba command (default: from PATH, or downloaded)
#   CARGO_FLAGS     extra cargo flags, e.g. --offline
set -euo pipefail
cd "$(dirname "$0")/../.."

tests=
case ${1:-} in
    '') ;;
    --tests) tests=1 ;;
    *) echo "usage: $0 [--tests]" >&2; exit 2 ;;
esac

packages=(gtk4=4.24.2 libarchive=3.8.11 libsodium=1.0.22 adwaita-icon-theme pkg-config)
micromamba_url=https://conda.anaconda.org/conda-forge/linux-64/micromamba-2.10.0-1.tar.bz2

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
mkdir -p target/windows
out=$PWD/target/windows
prefix=${WINDOWS_PREFIX:-$out/prefix}

if [ ! -f "$prefix/Library/bin/gtk-4-1.dll" ]; then
    mamba=${MICROMAMBA:-$(command -v micromamba || true)}
    if [ -z "$mamba" ]; then
        mkdir -p "$out/micromamba"
        curl -fsSL "$micromamba_url" | tar -xj -C "$out/micromamba" bin/micromamba
        mamba=$out/micromamba/bin/micromamba
    fi
    MAMBA_ROOT_PREFIX=${MAMBA_ROOT_PREFIX:-$out/mamba-root} "$mamba" create -y -q --platform win-64 \
        -c conda-forge --override-channels -p "$prefix" "${packages[@]}"
fi
library=$prefix/Library

# Everything is put together in a fresh directory.
work=$(mktemp -d "$out/work.XXXXXX")
trap 'rm -rf "${work:?}"' EXIT
build=$work/build
name=salamander-rs-$version
stage=$work/$name
mkdir -p "$build/lib" "$stage/bin"

# Import libraries under the names the crate links (-larchive, -lsodium).
cp "$library/lib/archive.lib" "$build/lib/archive.lib"
cp "$library/lib/libsodium.lib" "$build/lib/sodium.lib"

# Icon, version information and manifest.
icons=()
for size in 16 24 32 48 64 128 256; do
    rsvg-convert -w $size -h $size assets/salamander-rs.svg -o "$build/icon-$size.png"
    icons+=("$build/icon-$size.png")
done
convert "${icons[@]}" "$build/salamander-rs.ico"
cp packaging/windows/salamander-rs.manifest "$build/"
sed -e "s/@VERSION@/$version/g" -e "s/@VERSION_COMMAS@/${version//./,},0/g" \
    packaging/windows/salamander-rs.rc.in > "$build/salamander-rs.rc"
x86_64-w64-mingw32-windres -I "$build" "$build/salamander-rs.rc" -O coff -o "$build/resource.o"

target=${CARGO_TARGET_DIR:-target}/windows-build
windows_cargo() {
    # shellcheck disable=SC2086
    PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH='' \
    PKG_CONFIG_LIBDIR=$library/lib/pkgconfig:$library/share/pkgconfig \
    SALAMANDER_WINDOWS_LIBS=$build/lib SALAMANDER_WINDOWS_RESOURCE=$build/resource.o \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    CARGO_TARGET_DIR=$target \
        cargo "$@" --target x86_64-pc-windows-gnu ${CARGO_FLAGS:-}
}
windows_cargo build --release

x86_64-w64-mingw32-strip -o "$stage/bin/salamander-rs.exe" \
    "$target/x86_64-pc-windows-gnu/release/salamander-rs.exe"
python3 -I packaging/windows/collect.py "$prefix" "$stage"
glib-compile-schemas --strict --targetdir="$stage/share/glib-2.0/schemas" "$library/share/glib-2.0/schemas"
install -Dm0644 assets/salamander-rs.svg "$stage/share/icons/hicolor/scalable/apps/salamander-rs.svg"
sed 's/$/\r/' LICENSE > "$stage/LICENSE.txt"
sed 's/$/\r/' README.md > "$stage/README.txt"

python3 -I packaging/windows/nsis_files.py "$stage" "$build"
makensis -V2 -INPUTCHARSET UTF8 -DVERSION="$version" -DBUILD="$build" \
    -DOUTPUT="$work/$name-setup.exe" packaging/windows/installer.nsi
(cd "$work" && zip -qr9 windows.zip "$name")
mv "$work/$name-setup.exe" "$out/"
mv "$work/windows.zip" "$out/$name-windows.zip"
ls -l "$out/$name-setup.exe" "$out/$name-windows.zip"

if [ -n "$tests" ]; then
    executable=$(CARGO_PROFILE_TEST_DEBUG=0 windows_cargo test --lib --no-run --message-format=json |
        python3 -I -c 'import json, sys
for message in map(json.loads, sys.stdin):
    if message.get("executable") and message["profile"]["test"]:
        print(message["executable"])')
    rm -rf "${out:?}/tests"
    mkdir "$out/tests"
    cp "$stage"/bin/*.dll "$out/tests/"
    cp "$executable" "$out/tests/salamander-rs-tests.exe"
    ls -l "$out/tests/salamander-rs-tests.exe"
fi
