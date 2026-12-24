#!/bin/bash
# Builds libsalamander_rs.so (the Rust core with libarchive inside) for Android into
# android/app/src/main/jniLibs/<abi>/. Called by build-android.sh.
#
# Requirements: cargo with the Android targets, cmake, ninja, curl and the NDK.
#
#   ANDROID_NDK_HOME  NDK (default: the newest one in $ANDROID_HOME/ndk)
#   ABIS              what to build (default: "arm64-v8a armeabi-v7a x86_64")
#   CARGO_FLAGS       extra cargo flags, e.g. --offline
set -euo pipefail
cd "$(dirname "$0")/.."

api=26
ndk=${ANDROID_NDK_HOME:-$(ls -d "${ANDROID_HOME:?nastavte ANDROID_HOME}"/ndk/* | sort -V | tail -1)}
tools=$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin
mkdir -p target/android/sources
out=$PWD/target/android

# Unmodified upstream releases from a dated, immutable snapshot of the Ubuntu archive.
mirror=http://snapshot.ubuntu.com/ubuntu/20261215T000000Z/pool/main
sources=(
    "888c934f9d95648ecb9163dc8e23ab80a476ecb81a8f1154704a227b5b676dde liba/libarchive/libarchive_3.8.9.orig.tar.xz"
    "fff1ffcf2b0da84d308a14de513a1aa23d4e9aa3464d17e64b9714bfdd0bbfb6 x/xz-utils/xz-utils_5.8.3.orig.tar.xz"
    "0c092ef267edce57ba7f3f2645c861f72eaf5e76273c6c3632869423464b90a5 libz/libzstd/libzstd_1.5.7+dfsg.orig.tar.xz"
    "ab5a03176ee106d3f0fa90e381da478ddae405918153cca248e682cd0c4a2269 b/bzip2/bzip2_1.0.8.orig.tar.gz"
)
for entry in "${sources[@]}"; do
    sum=${entry%% *}
    path=${entry#* }
    file=$out/sources/${path##*/}
    [ -f "$file" ] || curl -fsSL "$mirror/$path" -o "$file"
    echo "$sum  $file" | sha256sum -c --quiet
    dir=$out/sources/$(basename "$path" | sed 's/_.*//')
    if [ ! -d "$dir" ]; then
        mkdir "$dir.part"
        tar -xf "$file" -C "$dir.part" --strip-components=1
        mv "$dir.part" "$dir"
    fi
done
src=$out/sources

build_libraries() {
    local abi=$1 clang=$2 prefix=$3
    local common=(-G Ninja -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF
        -DCMAKE_TOOLCHAIN_FILE="$ndk/build/cmake/android.toolchain.cmake"
        -DANDROID_ABI="$abi" -DANDROID_PLATFORM=android-$api
        -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_FIND_ROOT_PATH="$prefix")
    local build=$prefix/build

    mkdir -p "$build/bzip2" "$prefix/lib" "$prefix/include"
    (
        cd "$build/bzip2"
        for file in blocksort huffman crctable randtable compress decompress bzlib; do
            "$clang" -O2 -fPIC -D_FILE_OFFSET_BITS=64 -c "$src/bzip2/$file.c"
        done
        "$tools/llvm-ar" rcs "$prefix/lib/libbz2.a" ./*.o
        cp "$src/bzip2/bzlib.h" "$prefix/include/"
    )
    cmake -S "$src/xz-utils" -B "$build/xz" "${common[@]}" -DBUILD_TESTING=OFF \
        -DXZ_TOOL_XZ=OFF -DXZ_TOOL_XZDEC=OFF -DXZ_TOOL_LZMADEC=OFF -DXZ_TOOL_LZMAINFO=OFF \
        -DXZ_TOOL_SCRIPTS=OFF -DXZ_DOC=OFF -DXZ_NLS=OFF
    cmake --build "$build/xz" --target install
    cmake -S "$src/libzstd/build/cmake" -B "$build/zstd" "${common[@]}" \
        -DZSTD_BUILD_PROGRAMS=OFF -DZSTD_BUILD_SHARED=OFF -DZSTD_BUILD_TESTS=OFF -DZSTD_LEGACY_SUPPORT=OFF
    cmake --build "$build/zstd" --target install
    cmake -S "$src/libarchive" -B "$build/libarchive" "${common[@]}" \
        -DENABLE_TEST=OFF -DENABLE_TAR=OFF -DENABLE_CPIO=OFF -DENABLE_CAT=OFF -DENABLE_UNZIP=OFF \
        -DENABLE_OPENSSL=OFF -DENABLE_MBEDTLS=OFF -DENABLE_NETTLE=OFF -DENABLE_LIBB2=OFF \
        -DENABLE_LZ4=OFF -DENABLE_LZO=OFF -DENABLE_EXPAT=OFF -DENABLE_LIBXML2=OFF \
        -DENABLE_PCREPOSIX=OFF -DENABLE_PCRE2POSIX=OFF -DENABLE_ICONV=OFF -DENABLE_WERROR=OFF \
        -DENABLE_LZMA=ON -DENABLE_ZSTD=ON -DENABLE_BZip2=ON -DENABLE_ZLIB=ON \
        -DLIBLZMA_LIBRARY="$prefix/lib/liblzma.a" -DLIBLZMA_INCLUDE_DIR="$prefix/include" \
        -DZSTD_LIBRARY="$prefix/lib/libzstd.a" -DZSTD_INCLUDE_DIR="$prefix/include" \
        -DBZIP2_LIBRARIES="$prefix/lib/libbz2.a" -DBZIP2_LIBRARY="$prefix/lib/libbz2.a" \
        -DBZIP2_INCLUDE_DIR="$prefix/include"
    cmake --build "$build/libarchive" --target install
    for need in HAVE_LIBZ HAVE_LIBLZMA HAVE_LIBZSTD HAVE_LIBBZ2; do
        grep -q "#define $need 1" "$build/libarchive/config.h" || { echo "libarchive: chybí $need" >&2; exit 1; }
    done
    touch "$prefix/complete"
}

for abi in ${ABIS:-arm64-v8a armeabi-v7a x86_64}; do
    case $abi in
        arm64-v8a) target=aarch64-linux-android clang=$tools/aarch64-linux-android$api-clang ;;
        armeabi-v7a) target=armv7-linux-androideabi clang=$tools/armv7a-linux-androideabi$api-clang ;;
        x86_64) target=x86_64-linux-android clang=$tools/x86_64-linux-android$api-clang ;;
        *) echo "neznámé ABI: $abi" >&2; exit 1 ;;
    esac
    prefix=$out/$abi
    if [ ! -f "$prefix/complete" ]; then
        mkdir -p "$prefix"
        build_libraries "$abi" "$clang" "$prefix" > "$prefix/build.log" 2>&1 || {
            tail -30 "$prefix/build.log" >&2
            exit 1
        }
    fi
    linker=CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER
    # `ring`, the cryptography of SSH, compiles C and assembler.
    # shellcheck disable=SC2086
    env "$linker=$clang" "CC_${target//-/_}=$clang" "AR_${target//-/_}=$tools/llvm-ar" SALAMANDER_ARCHIVE_STATIC="$prefix/lib" CARGO_TARGET_DIR="$out/cargo" \
        cargo rustc --release --lib --no-default-features --crate-type cdylib --target "$target" \
        ${CARGO_FLAGS:-} -- -C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,--exclude-libs,ALL
    mkdir -p "android/app/src/main/jniLibs/$abi"
    "$tools/llvm-strip" -o "android/app/src/main/jniLibs/$abi/libsalamander_rs.so" \
        "$out/cargo/$target/release/libsalamander_rs.so"
done
