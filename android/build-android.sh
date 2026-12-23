#!/bin/bash
# Builds target/android/salamander-rs-<version>.apk (Android 8.0 and newer).
#
# Requirements: those of build-native.sh, JDK 17 or newer, Gradle 8.13+ and the Android SDK
# with platforms;android-36, build-tools and an NDK (r27 or newer) in $ANDROID_HOME.
#
#   GRADLE  gradle command (default: gradle)
#   SALAMANDER_KEYSTORE, SALAMANDER_KEYSTORE_PASSWORD, SALAMANDER_KEY_ALIAS,
#   SALAMANDER_KEY_PASSWORD
#           signing key; without them the package is signed with the local debug key, and a
#           package signed by a different key cannot be installed over it
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
android/build-native.sh
(cd android && ${GRADLE:-gradle} --console=plain :app:testReleaseUnitTest :app:lintRelease :app:assembleRelease)
cp android/app/build/outputs/apk/release/app-release.apk "target/android/salamander-rs-$version.apk"
ls -l "target/android/salamander-rs-$version.apk"
