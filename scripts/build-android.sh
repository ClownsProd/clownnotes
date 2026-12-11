#!/usr/bin/env bash
# Builds the Android app: the Rust library for each ABI with cargo-ndk, then
# the APK with Gradle. Needs ANDROID_HOME and ANDROID_NDK_HOME (NDK r27),
# cargo-ndk and the Rust targets aarch64-linux-android / x86_64-linux-android.
#   scripts/build-android.sh                 debug APK, arm64 (phones)
#   scripts/build-android.sh --release       release APK
#   ABIS="arm64-v8a x86_64" scripts/…        more ABIs (x86_64: emulator)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
mode=debug
cargo_flags=()
if [[ "${1:-}" == "--release" ]]; then mode=release; cargo_flags=(--release); fi
targets=()
for abi in ${ABIS:-arm64-v8a}; do targets+=(-t "$abi"); done
cargo ndk "${targets[@]}" -P 26 -o android/app/src/main/jniLibs build -p clown-app --lib "${cargo_flags[@]}"
task=assemble${mode^}
(cd android && ./gradlew --no-daemon "$task")
ls -la android/app/build/outputs/apk/"$mode"/
