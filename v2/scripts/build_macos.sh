#!/bin/zsh
# Builds the lightweight native macOS WKWebView desktop app bundle & installer:
#   v2/dist/AgentsDock.app (~25 MB, zero Chromium, zero Node.js)
#   v2/dist/AgentsDock-2.0.0-mac-arm64.pkg (~9 MB)
#
# Reuses the compiled React 19 UI (electron/out/renderer/) inside Apple's native
# WKWebView backed by embedded Rust agentsdock-desktop-host + agentsdock-core (ADK2 QUIC + SQLite WAL).
set -euo pipefail

V2_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO_ROOT="$(cd "$V2_ROOT/.." && pwd)"
DIST="$V2_ROOT/dist"
APP_NAME="AgentsDock"
APP_BUNDLE="$DIST/${APP_NAME}.app"
PKG_PATH="$DIST/${APP_NAME}-2.0.0-mac-arm64.pkg"
RENDERER_OUT="$REPO_ROOT/electron/out/renderer"

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
export PATH="${CARGO_HOME_DIR}/bin:/opt/homebrew/bin:/usr/sbin:/sbin:$PATH"
REMAP="--remap-path-prefix=${V2_ROOT}=/workspace --remap-path-prefix=${REPO_ROOT}=/workspace --remap-path-prefix=${CARGO_HOME_DIR}=/cargo --remap-path-prefix=${RUSTUP_HOME_DIR}=/rustup --remap-path-prefix=${HOME}=/src"

CARGO_CMD=(cargo)
if command -v rustup >/dev/null && rustup toolchain list | grep -q '^1\.98\.0'; then
  CARGO_CMD=(cargo +1.98.0)
fi

mkdir -p "$DIST"

echo "==> [0/4] Building electron/out/renderer..."
(cd "$REPO_ROOT/electron" && ./node_modules/.bin/electron-vite build)

echo "==> [1/4] Building Rust agentsdock-desktop-host staticlib (--profile release-client)..."
(
  cd "$V2_ROOT"
  MACOSX_DEPLOYMENT_TARGET=14.0 RUSTFLAGS="$REMAP" "${CARGO_CMD[@]}" build --profile release-client -p agentsdock-desktop-host
)
ls -lh "$V2_ROOT/target/release-client/libagentsdock_desktop_host.a"

echo "==> [2/4] Building Swift 6 WKWebView shell (AgentsDockWebView -> ${APP_NAME}, release)..."
# SwiftPM does not track changes to the external Rust archive supplied via -l.
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/agentsdock-webview-pkg.XXXXXX")"
trap 'rm -rf "$SCRATCH"' EXIT
(
  cd "$V2_ROOT/macos"
  swift build --scratch-path "$SCRATCH/swift" -c release --product AgentsDockWebView
)
BIN_DIR="$(cd "$V2_ROOT/macos" && swift build --scratch-path "$SCRATCH/swift" -c release --show-bin-path)"
EXEC_PATH="$BIN_DIR/AgentsDockWebView"
[[ -x "$EXEC_PATH" ]] || { echo "Missing compiled executable at $EXEC_PATH" >&2; exit 1; }
strip -x "$EXEC_PATH" || true

echo "==> [3/4] Assembling ${APP_NAME}.app bundle..."
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources/renderer"
cp "$EXEC_PATH" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"
chmod 755 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"
cp -R "$RENDERER_OUT/." "$APP_BUNDLE/Contents/Resources/renderer/"
if [[ -f "$REPO_ROOT/electron/build/AgentsDock.icns" ]]; then
  cp "$REPO_ROOT/electron/build/AgentsDock.icns" "$APP_BUNDLE/Contents/Resources/AgentsDock.icns"
fi

cat > "$APP_BUNDLE/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>AgentsDock</string>
  <key>CFBundleExecutable</key>
  <string>AgentsDock</string>
  <key>CFBundleIconFile</key>
  <string>AgentsDock</string>
  <key>CFBundleIdentifier</key>
  <string>com.zhengyiluo.AgentsDock</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>AgentsDock</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>2.0.0</string>
  <key>CFBundleVersion</key>
  <string>201</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsLocalNetworking</key>
    <true/>
  </dict>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

echo "==> [4/4] Packaging ${PKG_PATH}..."
pkgbuild \
  --component "$APP_BUNDLE" \
  --install-location "/Applications" \
  --identifier "com.zhengyiluo.AgentsDock" \
  --version "2.0.0" \
  "$SCRATCH/candidate.pkg"
pkgutil --expand-full "$SCRATCH/candidate.pkg" "$SCRATCH/expanded"
PACKED="$SCRATCH/expanded/Payload/${APP_NAME}.app"
codesign --verify --strict --deep "$PACKED"
cmp "$APP_BUNDLE/Contents/MacOS/$APP_NAME" "$PACKED/Contents/MacOS/$APP_NAME"
diff -qr "$RENDERER_OUT" "$PACKED/Contents/Resources/renderer"
mv -f "$SCRATCH/candidate.pkg" "$PKG_PATH"

echo "==> PRIVACY & SIZE SUMMARY =="
echo "binary privacy_hits=$(strings "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" | grep -cE '/Users/|jingwang' || true)"
du -sh "$APP_BUNDLE" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" "$APP_BUNDLE/Contents/Resources/renderer"
ls -lh "$PKG_PATH"
