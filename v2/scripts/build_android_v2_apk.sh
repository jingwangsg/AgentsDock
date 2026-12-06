#!/bin/zsh
# Builds & audits the ultra-slim native Android Kotlin + Jetpack Compose + Rust JNI APK:
#   v2/dist/AgentsDock-2.0.0-android-arm64.apk (zero React Native, zero Hermes, R8 + arm64-v8a)
set -euo pipefail

V2_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ANDROID_DIR="$V2_ROOT/android"
DIST_DIR="$V2_ROOT/dist"
SO_PATH="$ANDROID_DIR/app/src/main/jniLibs/arm64-v8a/libagentsdock_core.so"
OUT_APK="$DIST_DIR/AgentsDock-2.0.0-android-arm64.apk"

mkdir -p "$DIST_DIR"

if [[ -z "${JAVA_HOME:-}" ]]; then
  for cand in \
    "/Applications/Android Studio.app/Contents/jbr/Contents/Home" \
    "/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home" \
    "/opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home"; do
    if [[ -d "$cand" ]]; then
      export JAVA_HOME="$cand"
      export PATH="$JAVA_HOME/bin:$PATH"
      break
    fi
  done
fi
if [[ -z "${ANDROID_HOME:-}" ]]; then
  for cand in "$HOME/Library/Android/sdk" "/opt/homebrew/share/android-commandlinetools"; do
    if [[ -d "$cand" ]]; then
      export ANDROID_HOME="$cand"
      export ANDROID_SDK_ROOT="$cand"
      break
    fi
  done
fi

if [[ ! -f "$SO_PATH" || "${REBUILD_RUST_JNI:-0}" == "1" ]]; then
  echo "==> [1/4] Building Rust libagentsdock_core.so (--profile release-client)..."
  BUILD_SO_ONLY=1 bash "$V2_ROOT/scripts/build_android.sh"
fi

echo "==> [2/4] Auditing libagentsdock_core.so (16 KB ELF alignment + privacy scan)..."
ls -lh "$SO_PATH"
PRIV_HITS="$(strings "$SO_PATH" | grep -cE "/Users/|${USER:-__none__}" || true)"
echo "jni privacy_hits=${PRIV_HITS}"
if [[ "$PRIV_HITS" != "0" ]]; then
  echo "ERROR: personal path leaked in libagentsdock_core.so" >&2
  exit 1
fi
python3 - "$SO_PATH" <<'PY'
import struct, sys
data = open(sys.argv[1], "rb").read()
assert data[:4] == b"\x7fELF" and data[4] == 2, "Not 64-bit ELF"
e_phoff = struct.unpack_from("<Q", data, 32)[0]
e_phentsize, e_phnum = struct.unpack_from("<HH", data, 54)
loads = []
for i in range(e_phnum):
    p_type, _flags, _off, _vaddr, _paddr, _filesz, _memsz, p_align = struct.unpack_from(
        "<IIQQQQQQ", data, e_phoff + i * e_phentsize
    )
    if p_type == 1:
        loads.append(p_align)
assert loads and all(a >= 0x4000 for a in loads), f"Bad PT_LOAD align: {loads}"
print("ELF 16KB align OK:", [hex(a) for a in loads])
PY

echo "==> [3/4] Running Android v2 unit tests & building R8-minified native APK..."
(
  cd "$ANDROID_DIR"
  ./gradlew testDebugUnitTest --no-daemon
  if [[ -n "${AGENTSDOCK_RELEASE_STORE_FILE:-${AGENTSDOCK_ANDROID_KEYSTORE_PATH:-}}" ]]; then
    ./gradlew assembleRelease --no-daemon
  else
    ./gradlew assembleSideload --no-daemon
  fi
)

if [[ -f "$ANDROID_DIR/app/build/outputs/apk/release/app-release.apk" && -n "${AGENTSDOCK_RELEASE_STORE_FILE:-${AGENTSDOCK_ANDROID_KEYSTORE_PATH:-}}" ]]; then
  BUILT_APK="$ANDROID_DIR/app/build/outputs/apk/release/app-release.apk"
else
  BUILT_APK="$ANDROID_DIR/app/build/outputs/apk/sideload/app-sideload.apk"
fi
cp "$BUILT_APK" "$OUT_APK"

echo "==> [4/4] APK SIZE & CONTENT AUDIT =="
ls -lh "$OUT_APK"
python3 - "$OUT_APK" <<'PY'
import sys, zipfile
from collections import defaultdict
z = zipfile.ZipFile(sys.argv[1])
comp, raw = defaultdict(int), defaultdict(int)
for info in z.infolist():
    n = info.filename
    if n.startswith("lib/"): cat = "lib"
    elif n.endswith(".dex"): cat = "dex"
    elif n.startswith("res/") or n == "resources.arsc": cat = "res"
    elif n.startswith("assets/"): cat = "assets"
    else: cat = "other"
    comp[cat] += info.compress_size
    raw[cat] += info.file_size
print(f"Total entries: {len(z.infolist())}")
for cat in sorted(comp):
    print(f"  {cat:8s}: {comp[cat]/1048576:6.2f} MiB comp / {raw[cat]/1048576:6.2f} MiB raw")
print(f"  {'TOTAL':8s}: {sum(comp.values())/1048576:6.2f} MiB comp / {sum(raw.values())/1048576:6.2f} MiB raw")
PY
