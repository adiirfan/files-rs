#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/28.2.13676358}"
cargo ndk -t arm64-v8a -P 26 -o android/app/src/main/jniLibs build --release -p files-app
if [[ "${1:-}" == "release" ]]; then
    (cd android && ./gradlew --console=plain -q assembleRelease)
    APK=android/app/build/outputs/apk/release/app-release.apk
else
    (cd android && ./gradlew --console=plain -q assembleDebug)
    APK=android/app/build/outputs/apk/debug/app-debug.apk
fi
echo "built $APK ($(du -h "$APK" | cut -f1))"
if [[ "${1:-}" == "install" || "${1:-}" == "release" ]]; then
    timeout 120 adb install -r "$APK"
fi
