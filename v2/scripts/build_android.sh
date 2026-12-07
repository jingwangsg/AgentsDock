#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MOBILE="$ROOT/../mobile-react"
DIST="$ROOT/dist"
APK_OUT="$DIST/AgentsDock-2.0.0-android-arm64.apk"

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
  CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
  RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
  export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }-C link-arg=-Wl,-z,max-page-size=16384 --remap-path-prefix=${ROOT}=/workspace --remap-path-prefix=${CARGO_HOME_DIR}=/cargo --remap-path-prefix=${RUSTUP_HOME_DIR}=/rustup --remap-path-prefix=${HOME}=/src"
  cargo build --profile release-client --target aarch64-linux-android -p agentsdock-android-jni
)
SO_OUT="$MOBILE/modules/agentsdock-rust-core/android/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"
cp "$ROOT/target/aarch64-linux-android/release-client/libagentsdock_core.so" "$SO_OUT"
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
  cp "$SO_OUT" "$ROOT/android/app/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"
  echo "SUCCESS: Built and verified $SO_OUT (BUILD_SO_ONLY=1)"
  exit 0
fi

echo "==> Building the React Native sideload UI with the Rust JNI library..."
if [[ -n "${AGENTSDOCK_RELEASE_STORE_FILE:-}" ]]; then
  export AGENTSDOCK_ANDROID_KEYSTORE_PATH="$AGENTSDOCK_RELEASE_STORE_FILE"
  export AGENTSDOCK_ANDROID_KEYSTORE_PASSWORD="$AGENTSDOCK_RELEASE_STORE_PASSWORD"
  export AGENTSDOCK_ANDROID_KEY_ALIAS="$AGENTSDOCK_RELEASE_KEY_ALIAS"
  export AGENTSDOCK_ANDROID_KEY_PASSWORD="$AGENTSDOCK_RELEASE_KEY_PASSWORD"
elif [[ -z "${AGENTSDOCK_ANDROID_KEYSTORE_PATH:-}" ]]; then
  # Local v2 build 200 used Gradle's default debug certificate; retain its upgrade path.
  export AGENTSDOCK_ANDROID_KEYSTORE_PATH="${ANDROID_USER_HOME:-$HOME/.android}/debug.keystore"
  export AGENTSDOCK_ANDROID_KEYSTORE_PASSWORD=android AGENTSDOCK_ANDROID_KEY_PASSWORD=android
  export AGENTSDOCK_ANDROID_KEY_ALIAS=androiddebugkey
fi
"$ROOT/../scripts/build_android_sideload_apk.sh" --no-bump
BUILT_APK="$MOBILE/android/app/build/outputs/apk/sideload/release/app-sideload-release.apk"
BUILD_TOOLS=("$ANDROID_HOME"/build-tools/*)
"${BUILD_TOOLS[-1]}/apksigner" verify "$BUILT_APK"
# Both clients ship the Rust library. Only the original UI ships the RN bundle and launcher.
"${BUILD_TOOLS[-1]}/aapt2" dump badging "$BUILT_APK" | grep -F "launchable-activity: name='com.zhengyiluo.agentsdock.MainActivity'"
unzip -t "$BUILT_APK" assets/index.android.bundle lib/arm64-v8a/libagentsdock_core.so
if strings "$SO_OUT" | grep '/Users/' >/dev/null; then
  echo "Personal build path in Rust JNI library" >&2
  exit 1
fi
cp "$BUILT_APK" "$APK_OUT"
ls -lh "$APK_OUT"
