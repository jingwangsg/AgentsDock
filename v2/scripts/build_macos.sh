#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/dist"
APP_NAME="AgentsDockV2"
APP_BUNDLE="$DIST/${APP_NAME}.app"
PKG_PATH="$DIST/${APP_NAME}-2.0.0-mac-arm64.pkg"

mkdir -p "$DIST"

echo "==> [1/5] Building Rust agentsdock-core staticlib (release)..."
(cd "$ROOT" && cargo build --release -p agentsdock-core)

echo "==> [2/5] Running macOS Swift tests (real Swift -> C ABI -> Rust core)..."
(cd "$ROOT/macos" && swift test)

echo "==> [3/5] Building native macOS Swift 6 release binary..."
(cd "$ROOT/macos" && swift build -c release)

BIN_DIR="$(cd "$ROOT/macos" && swift build -c release --show-bin-path)"
EXEC_PATH="$BIN_DIR/AgentsDockV2"
RES_BUNDLE="$BIN_DIR/AgentsDockV2Mac_AgentsDockMacApp.bundle"
[[ -x "$EXEC_PATH" ]] || { echo "Missing compiled executable at $EXEC_PATH" >&2; exit 1; }

echo "==> [4/5] Assembling ${APP_NAME}.app bundle with fonts, icons, and Info.plist..."
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$EXEC_PATH" "$APP_BUNDLE/Contents/MacOS/$APP_NAME"
if [[ -d "$RES_BUNDLE" ]]; then
  cp -R "$RES_BUNDLE" "$APP_BUNDLE/Contents/Resources/"
fi

# Generate native .icns icon from original AgentsDock icon
ICON_SRC="$ROOT/macos/Sources/AgentsDockMacApp/Resources/Icons/agentsdock-icon.png"
if [[ -f "$ICON_SRC" ]]; then
  ICONSET_TMP="$(mktemp -d "${TMPDIR:-/tmp}/adk-iconset.XXXXXX")/AppIcon.iconset"
  mkdir -p "$ICONSET_TMP"
  for sz in 16 32 128 256 512; do
    /usr/bin/sips -z $sz $sz "$ICON_SRC" --out "$ICONSET_TMP/icon_${sz}x${sz}.png" >/dev/null 2>&1 || true
    sz2=$((sz * 2))
    /usr/bin/sips -z $sz2 $sz2 "$ICON_SRC" --out "$ICONSET_TMP/icon_${sz}x${sz}@2x.png" >/dev/null 2>&1 || true
  done
  /usr/bin/iconutil -c icns "$ICONSET_TMP" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns" || true
  rm -rf "$(dirname "$ICONSET_TMP")"
fi

cat > "$APP_BUNDLE/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>AgentsDockV2</string>
  <key>CFBundleDisplayName</key>
  <string>AgentsDock v2</string>
  <key>CFBundleIdentifier</key>
  <string>com.zhengyiluo.AgentsDockV2</string>
  <key>CFBundleVersion</key>
  <string>200</string>
  <key>CFBundleShortVersionString</key>
  <string>2.0.0</string>
  <key>CFBundleExecutable</key>
  <string>AgentsDockV2</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsArbitraryLoads</key>
    <true/>
  </dict>
</dict>
</plist>
PLIST

/usr/bin/codesign --force --deep --sign - "$APP_BUNDLE"
/usr/bin/codesign --verify --deep --strict "$APP_BUNDLE"

echo "==> [5/5] Packaging and verifying $PKG_PATH..."
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/adk-v2-pkg.XXXXXX")"
trap 'rm -rf "$SCRATCH"' EXIT
rm -f "$PKG_PATH"

/usr/bin/pkgbuild \
  --component "$APP_BUNDLE" \
  --install-location "/Applications" \
  --identifier "com.zhengyiluo.AgentsDockV2" \
  --version "2.0.0" \
  "$SCRATCH/component.pkg"

/usr/bin/productbuild \
  --package "$SCRATCH/component.pkg" \
  "$PKG_PATH"

# Expand and verify packaged signature (same rigor as scripts/build_electron_local_pkg.sh)
/usr/sbin/pkgutil --expand-full "$PKG_PATH" "$SCRATCH/expanded"
PACKED_APP=("$SCRATCH"/expanded/*.pkg/Payload/AgentsDockV2.app)
/usr/bin/codesign --verify --deep --strict "${PACKED_APP[1]}"

ls -lh "$APP_BUNDLE/Contents/MacOS/$APP_NAME" "$PKG_PATH"
echo "SUCCESS: Built and verified $PKG_PATH"
