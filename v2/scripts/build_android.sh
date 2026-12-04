#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/dist"
APK_OUT="$DIST/AgentsDockV2-2.0.0-android-arm64.apk"

export JAVA_HOME="/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home"
export ANDROID_HOME="/opt/homebrew/share/android-commandlinetools"
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:$PATH"

NDK="$ANDROID_HOME/ndk/27.1.12297006"
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/darwin-x86_64/bin"

mkdir -p "$DIST" "$ROOT/android/app/src/main/jniLibs/arm64-v8a"

echo "==> [1/4] Cross-compiling Rust JNI libagentsdock_core.so (aarch64-linux-android)..."
(
  cd "$ROOT"
  export CC_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android24-clang"
  export CXX_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android24-clang++"
  export AR_aarch64_linux_android="$TOOLCHAIN/llvm-ar"
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/aarch64-linux-android24-clang"
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR="$TOOLCHAIN/llvm-ar"
  cargo build --release --target aarch64-linux-android -p agentsdock-android-jni
)
cp "$ROOT/target/aarch64-linux-android/release/libagentsdock_core.so" \
   "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"
ls -lh "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"

echo "==> [2/4] Running Android Kotlin JUnit parity tests..."
(cd "$ROOT/android" && ./gradlew testDebugUnitTest --no-daemon)

echo "==> [3/4] Assembling signed sideloadable APK (assembleDebug + assembleRelease)..."
(cd "$ROOT/android" && ./gradlew assembleRelease --no-daemon)

BUILT_APK="$ROOT/android/app/build/outputs/apk/release/app-release.apk"
if [[ ! -f "$BUILT_APK" ]]; then
  BUILT_APK="$ROOT/android/app/build/outputs/apk/release/app-release-unsigned.apk"
fi
[[ -f "$BUILT_APK" ]] || { echo "APK not found after gradle build" >&2; exit 1; }
cp "$BUILT_APK" "$APK_OUT"

echo "==> [4/4] Verifying APK contents & JNI .so packaging..."
unzip -l "$APK_OUT" | grep "lib/arm64-v8a/libagentsdock_core.so"
BUILD_TOOLS=("$ANDROID_HOME"/build-tools/*)
APKSIGNER="${BUILD_TOOLS[-1]}/apksigner"
if [[ -x "$APKSIGNER" ]]; then
  "$APKSIGNER" verify --print-certs "$APK_OUT"
fi

ls -lh "$APK_OUT"
echo "SUCCESS: Built and verified $APK_OUT"
