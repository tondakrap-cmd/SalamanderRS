#!/bin/bash
# Builds target/rpm/salamander-rs-<version>-1.x86_64.rpm for AlmaLinux / RHEL 9 and 10.
#
# Requirements: cargo with the GTK 4 development files, a static libsodium (libsodium.a),
# binutils and rpmbuild. The binary may need only symbols of glibc <= 2.34, which is checked;
# newer ones used by Rust's std are weak, and others are replaced in old-glibc.s.
#
#   SODIUM_STATIC_DIR  directory with libsodium.a (default: first of /usr/lib64,
#                      /usr/lib/x86_64-linux-gnu that contains it)
#   RPMBUILD           rpmbuild command (default: rpmbuild)
#   CARGO_FLAGS        extra cargo flags, e.g. --offline
set -euo pipefail
cd "$(dirname "$0")/../.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
sodium=${SODIUM_STATIC_DIR:-}
if [ -z "$sodium" ]; then
    for dir in /usr/lib64 /usr/lib/x86_64-linux-gnu; do
        [ -f "$dir/libsodium.a" ] && sodium=$dir && break
    done
fi
[ -f "$sodium/libsodium.a" ] || { echo "libsodium.a nenalezena; nastavte SODIUM_STATIC_DIR" >&2; exit 1; }

target=${CARGO_TARGET_DIR:-target}/rpm-build
mkdir -p "$target"
object=$(cd "$target" && pwd)/old-glibc.o
as --64 -o "$object" packaging/rpm/old-glibc.s
# shellcheck disable=SC2086
SALAMANDER_OLD_GLIBC=$object SALAMANDER_SODIUM_STATIC=$sodium CARGO_TARGET_DIR=$target cargo build --release ${CARGO_FLAGS:-}
binary=$target/release/salamander-rs
if readelf -d "$binary" | grep -q 'libsodium'; then
    echo "libsodium není přilinkována staticky" >&2
    exit 1
fi
newer=$(readelf -W --dyn-syms "$binary" | awk '$5 != "WEAK" && match($0, /@GLIBC_2\.[0-9]+/) &&
    substr($0, RSTART + 9, RLENGTH - 9) + 0 > 34 { print $8 }')
if [ -n "$newer" ]; then
    echo "Binárka potřebuje novější glibc než 2.34 z AlmaLinuxu 9:" $newer >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/SOURCES"
strip -o "$work/SOURCES/salamander-rs" "$binary"
cp assets/cz.k4.salamander-rs.desktop assets/salamander-rs.svg LICENSE README.md "$work/SOURCES/"
${RPMBUILD:-rpmbuild} -bb \
    --define "_topdir $work" \
    --define "pkg_version $version" \
    packaging/rpm/salamander-rs.spec
mkdir -p target/rpm
cp "$work"/RPMS/x86_64/*.rpm target/rpm/
ls -l target/rpm/salamander-rs-"$version"-*.rpm
