#!/bin/zsh
# Builds the Android APK (Rust JNI core + mobile-react UI):
#   v2/dist/AgentsDock-2.0.0-android-arm64.apk
#
# Usage: v2/scripts/build_android.sh [--fast] [--bump]
#   --fast   Incremental local Rust build. Keep its APK and JNI library under v2/dist/fast.
#   --bump   Increment mobile-react/app.json expo.android.versionCode and its two contract tests.
#   BUILD_SO_ONLY=1  Only cross-compile and verify libagentsdock_core.so.
set -euo pipefail

BUMP=0
PROFILE=release-client
for arg in "$@"; do
  case "$arg" in
    --fast) PROFILE=fast-client ;;
    --bump) BUMP=1 ;;
    *) echo "Usage: $0 [--fast] [--bump]" >&2; exit 2 ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MOBILE="$ROOT/../mobile-react"
GRADLE_FILE="$MOBILE/android/app/build.gradle"
TESTS=(tests/android-platform-contract.test.mjs tests/android-updater-contract.test.mjs)
DIST="$ROOT/dist"
JNI_DIR="$MOBILE/modules/agentsdock-rust-core/android/src/main/jniLibs"
if [[ "$PROFILE" == fast-client ]]; then
  DIST="$DIST/fast"
  JNI_DIR="$DIST/jniLibs"
fi
APK_OUT="$DIST/AgentsDock-2.0.0-android-arm64.apk"

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
# Fixed JDK and Android SDK paths so another JAVA_HOME cannot alter the build.
export JAVA_HOME="/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home"
export ANDROID_HOME="/opt/homebrew/share/android-commandlinetools"
export PATH="${CARGO_HOME_DIR}/bin:/opt/homebrew/bin:$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:$PATH"

NDK="$ANDROID_HOME/ndk/27.1.12297006"
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/darwin-x86_64/bin"

# Cross-compilation also locks the host profile for build scripts and proc macros.
TARGET_DIR="$ROOT/target/android"
mkdir -p "$DIST" "$JNI_DIR/arm64-v8a"

echo "==> [1/4] Cross-compiling Rust JNI libagentsdock_core.so (aarch64-linux-android)..."
(
  cd "$ROOT"
  export CC_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android24-clang"
  export CXX_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android24-clang++"
  export AR_aarch64_linux_android="$TOOLCHAIN/llvm-ar"
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/aarch64-linux-android24-clang"
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR="$TOOLCHAIN/llvm-ar"
  export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C link-arg=-Wl,-z,max-page-size=16384 --remap-path-prefix=${ROOT}=/workspace --remap-path-prefix=${CARGO_HOME_DIR}=/cargo --remap-path-prefix=${RUSTUP_HOME_DIR}=/rustup --remap-path-prefix=${HOME}=/src"
  cargo build --target-dir "$TARGET_DIR" --profile "$PROFILE" --target aarch64-linux-android -p agentsdock-android-jni
)
SO_OUT="$JNI_DIR/arm64-v8a/libagentsdock_core.so"
BUILT_SO="$TARGET_DIR/aarch64-linux-android/$PROFILE/libagentsdock_core.so"
cmp -s "$BUILT_SO" "$SO_OUT" || cp "$BUILT_SO" "$SO_OUT"
ls -lh "$SO_OUT"
python3 - "$SO_OUT" <<'PY'
import struct, sys

so_path = sys.argv[1]
data = open(so_path, 'rb').read()
if len(data) < 64 or data[:4] != b'\x7fELF' or data[4] != 2:
    raise SystemExit(f'Invalid ELF64 binary: {so_path}')
endian = '<' if data[5] == 1 else '>'
e_phoff = struct.unpack_from(f'{endian}Q', data, 32)[0]
e_phentsize, e_phnum = struct.unpack_from(f'{endian}HH', data, 54)
if e_phentsize < 56 or e_phnum == 0 or e_phoff + e_phentsize * e_phnum > len(data):
    raise SystemExit(f'Corrupt ELF64 program headers: {so_path}')
load_count = 0
for i in range(e_phnum):
    off = e_phoff + i * e_phentsize
    p_type = struct.unpack_from(f'{endian}I', data, off)[0]
    if p_type != 1:  # PT_LOAD
        continue
    load_count += 1
    p_align = struct.unpack_from(f'{endian}Q', data, off + 48)[0]
    if p_align < 0x4000 or (p_align % 0x4000) != 0:
        raise SystemExit(
            f'{so_path} PT_LOAD[{i}] has p_align=0x{p_align:x}; Android 15+ requires >= 0x4000 (16 KB)'
        )
if load_count == 0:
    raise SystemExit(f'No PT_LOAD segments found in {so_path}')
print(f'Verified 16 KB ELF alignment ({load_count} PT_LOAD segments >= 0x4000): {so_path}')
PY

if [[ "${BUILD_SO_ONLY:-0}" == "1" ]]; then
  if [[ "$PROFILE" == release-client ]]; then
    mkdir -p "$ROOT/android/app/src/main/jniLibs/arm64-v8a"
    cp "$SO_OUT" "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"
  fi
  echo "SUCCESS: Built and verified $SO_OUT (BUILD_SO_ONLY=1)"
  exit 0
fi

[[ -f "$GRADLE_FILE" ]] || {
  echo "mobile-react/android is not generated: run \`pnpm exec expo prebuild --platform android\` in mobile-react first." >&2
  exit 2
}

echo "==> [2/4] Syncing Android version code and signing config..."
cd "$MOBILE"
CODE="$(node -p "require('./app.json').expo.android.versionCode")"
[[ "$CODE" == <-> ]] || { echo "mobile-react/app.json has no numeric expo.android.versionCode: $CODE" >&2; exit 1; }
if (( BUMP )); then
  NEXT=$(( CODE + 1 ))
  /usr/bin/sed -i '' "s/\"versionCode\": $CODE,/\"versionCode\": $NEXT,/" app.json
  [[ "$(node -p "require('./app.json').expo.android.versionCode")" == "$NEXT" ]] || {
    echo "Could not set the version code to $NEXT in mobile-react/app.json" >&2
    exit 1
  }
  /usr/bin/sed -i '' "s/assert.equal(config.android.versionCode, $CODE)/assert.equal(config.android.versionCode, $NEXT)/" $TESTS
  CODE="$NEXT"
fi
for TEST in $TESTS; do
  grep -qF "assert.equal(config.android.versionCode, $CODE)" "$TEST" || {
    echo "mobile-react/$TEST does not pin version code $CODE: it needs assert.equal(config.android.versionCode, $CODE)." >&2
    exit 1
  }
done
VERSION="$(node -p "require('./app.json').expo.version")"
# load-bearing: gradle reads versionCode from the git-ignored generated build.gradle, which app.json edits do not reach.
if ! grep -Eq "^[[:space:]]+versionCode $CODE$" "$GRADLE_FILE"; then
  /usr/bin/sed -i '' -E "s/^([[:space:]]+versionCode) [0-9]+$/\1 $CODE/" "$GRADLE_FILE"
fi

if [[ -n "${AGENTSDOCK_RELEASE_STORE_FILE:-}" ]]; then
  export AGENTSDOCK_ANDROID_KEYSTORE_PATH="$AGENTSDOCK_RELEASE_STORE_FILE"
  export AGENTSDOCK_ANDROID_KEYSTORE_PASSWORD="$AGENTSDOCK_RELEASE_STORE_PASSWORD"
  export AGENTSDOCK_ANDROID_KEY_ALIAS="$AGENTSDOCK_RELEASE_KEY_ALIAS"
  export AGENTSDOCK_ANDROID_KEY_PASSWORD="$AGENTSDOCK_RELEASE_KEY_PASSWORD"
elif [[ -z "${AGENTSDOCK_ANDROID_KEYSTORE_PATH:-}" ]]; then
  # Local v2 build 200+ uses Gradle's default debug certificate; keep it for in-place upgrades.
  export AGENTSDOCK_ANDROID_KEYSTORE_PATH="${ANDROID_USER_HOME:-$HOME/.android}/debug.keystore"
  export AGENTSDOCK_ANDROID_KEYSTORE_PASSWORD=android AGENTSDOCK_ANDROID_KEY_PASSWORD=android
  export AGENTSDOCK_ANDROID_KEY_ALIAS=androiddebugkey
fi

echo "==> [3/4] Syncing WebView assets and building the React Native sideload UI with the Rust JNI library..."
node "$MOBILE/scripts/sync-android-webview-assets.mjs"
(cd "$MOBILE/android" && ./gradlew --console=plain -PreactNativeArchitectures=arm64-v8a \
  -PagentsDockJniDir="$JNI_DIR" --init-script "$ROOT/scripts/android_bundle_inputs.gradle" :app:assembleSideloadRelease)

echo "==> [4/4] Verifying APK signature, manifest, bundle, and privacy..."
BUILT_APK="$MOBILE/android/app/build/outputs/apk/sideload/release/app-sideload-release.apk"
BUILD_TOOLS=("$ANDROID_HOME"/build-tools/*)
"${BUILD_TOOLS[-1]}/apksigner" verify "$BUILT_APK"
BADGING="$("${BUILD_TOOLS[-1]}/aapt2" dump badging "$BUILT_APK")"
FIRST_LINE="$(printf '%s\n' "$BADGING" | /usr/bin/sed -n 1p)"
[[ "$FIRST_LINE" == *"versionCode='$CODE' versionName='$VERSION'"* ]] || {
  echo "Expected versionName='$VERSION' versionCode='$CODE', got: $FIRST_LINE" >&2
  exit 1
}
printf '%s\n' "$BADGING" | grep -F "launchable-activity: name='com.zhengyiluo.agentsdock.MainActivity'"
unzip -t "$BUILT_APK" assets/index.android.bundle lib/arm64-v8a/libagentsdock_core.so assets/webview/mermaid.html assets/webview/pdf-viewer.html assets/webview/monaco-diff.html assets/webview/code-editor.html assets/webview/terminal-page.js assets/webview/xterm.css
if strings "$SO_OUT" | grep '/Users/' >/dev/null; then
  echo "Personal build path in Rust JNI library" >&2
  exit 1
fi
cp "$BUILT_APK" "$APK_OUT"
ls -lh "$APK_OUT"
