#!/bin/zsh
# Builds the lightweight native macOS WKWebView desktop app bundle & installer:
#   v2/dist/AgentsDock.app (~25 MB, zero Chromium, zero Node.js)
#   v2/dist/AgentsDock-2.0.0-mac-arm64.pkg (~9 MB)
#
# Use --fast to build the local variant under v2/dist/fast.
# Reuses the compiled React 19 UI (electron/out/renderer/) inside Apple's native
# WKWebView backed by embedded Rust agentsdock-desktop-host + agentsdock-core (ADK2 QUIC + SQLite WAL).
set -euo pipefail
# Force world-readable default modes even when invoked from restricted shells (e.g. umask 077).
umask 022

PROFILE=release-client
case "$*" in
  '') ;;
  --fast) PROFILE=fast-client ;;
  *) echo "Usage: $0 [--fast]" >&2; exit 2 ;;
esac

V2_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO_ROOT="$(cd "$V2_ROOT/.." && pwd)"
DIST="$V2_ROOT/dist"
if [[ "$PROFILE" == fast-client ]]; then DIST="$DIST/fast"; fi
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

mkdir -p "$DIST" "$V2_ROOT/target"
chmod 755 "$DIST"

echo "==> [0/4] Building electron/out/renderer..."
(cd "$REPO_ROOT/electron" && node scripts/build-wk-renderer.mjs)

echo "==> [1/4] Building Rust agentsdock-desktop-host staticlib (--profile $PROFILE)..."
(
  cd "$V2_ROOT"
  MACOSX_DEPLOYMENT_TARGET=14.0 RUSTFLAGS="$REMAP" "${CARGO_CMD[@]}" build --target-dir "$V2_ROOT/target" --profile "$PROFILE" -p agentsdock-desktop-host
)
HOST_ARCHIVE="$V2_ROOT/target/$PROFILE/libagentsdock_desktop_host.a"
ls -lh "$HOST_ARCHIVE"

echo "==> [2/4] Building Swift 6 WKWebView shell (AgentsDockWebView -> ${APP_NAME}, release)..."
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/agentsdock-webview-pkg.XXXXXX")"
trap 'rm -rf "$SCRATCH"' EXIT
SWIFT_CACHE="$V2_ROOT/target/swift-$PROFILE"
export AGENTSDOCK_DESKTOP_HOST_PROFILE="$PROFILE"
BIN_DIR="$(cd "$V2_ROOT/macos" && swift build --scratch-path "$SWIFT_CACHE" -c release --show-bin-path)"
EXEC_PATH="$BIN_DIR/AgentsDockWebView"
# SwiftPM cannot see external archive content changes. Drop only the link product
# on a mismatch, including when a previous relink was interrupted.
ARCHIVE_HASH="$(shasum -a 256 "$HOST_ARCHIVE" | cut -d' ' -f1)"
if [[ ! -f "$SWIFT_CACHE/host.sha256" || "$(<"$SWIFT_CACHE/host.sha256")" != "$ARCHIVE_HASH" ]]; then
  rm -f "$EXEC_PATH" "$SWIFT_CACHE/host.sha256"
fi
(
  cd "$V2_ROOT/macos"
  swift build --scratch-path "$SWIFT_CACHE" -c release --product AgentsDockWebView
)
[[ -x "$EXEC_PATH" ]] || { echo "Missing compiled executable at $EXEC_PATH" >&2; exit 1; }
echo "$ARCHIVE_HASH" > "$SWIFT_CACHE/host.sha256"

echo "==> [3/4] Assembling ${APP_NAME}.app bundle..."
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources/renderer"
cp "$EXEC_PATH" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"
strip -x "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" || true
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
  <string>203</string>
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

# Normalize permissions before signing so installer extraction as root:wheel
# always produces a world-readable/executable app bundle in /Applications.
chmod -R u+rwX,go+rX,go-w "$APP_BUNDLE"
chmod 755 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"

SIGN_IDENTITY="${AGENTSDOCK_CODESIGN_IDENTITY:-}"
if [[ -z "$SIGN_IDENTITY" ]]; then
  SIGN_IDENTITY="$(
    security find-identity -v -p codesigning 2>/dev/null \
      | awk -F'"' '/"Developer ID Application:/ { print $2; exit }' \
      || true
  )"
fi
if [[ -n "$SIGN_IDENTITY" && "$SIGN_IDENTITY" != "-" ]]; then
  echo "==> Signing ${APP_NAME}.app with Developer ID: ${SIGN_IDENTITY}"
  codesign --force --deep --options runtime --timestamp --sign "$SIGN_IDENTITY" "$APP_BUNDLE"
else
  echo "==> Signing ${APP_NAME}.app with ad-hoc signature"
  codesign --force --deep --sign - "$APP_BUNDLE"
fi
chmod -R u+rwX,go+rX,go-w "$APP_BUNDLE/Contents/_CodeSignature"
codesign --verify --deep --strict "$APP_BUNDLE"

echo "==> [4/4] Packaging ${PKG_PATH}..."
PKG_ROOT="$SCRATCH/root"
PKG_SCRIPTS="$SCRATCH/scripts"
COMPONENT_PLIST="$SCRATCH/component.plist"
mkdir -m 755 -p "$PKG_ROOT" "$PKG_SCRIPTS"
ditto "$APP_BUNDLE" "$PKG_ROOT/${APP_NAME}.app"
chmod -R u+rwX,go+rX,go-w "$PKG_ROOT"
chmod 755 "$PKG_ROOT/${APP_NAME}.app/Contents/MacOS/${APP_NAME}"

cat > "$COMPONENT_PLIST" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<array>
  <dict>
    <key>BundleHasStrictIdentifier</key>
    <true/>
    <key>BundleIsRelocatable</key>
    <false/>
    <key>BundleIsVersionChecked</key>
    <false/>
    <key>BundleOverwriteAction</key>
    <string>upgrade</string>
    <key>RootRelativeBundlePath</key>
    <string>AgentsDock.app</string>
  </dict>
</array>
</plist>
PLIST

# Remove any prior /Applications/AgentsDock.app (e.g. legacy Electron bundle)
# so stale Frameworks/Resources never mix into the v2 bundle and break codesign.
cat > "$PKG_SCRIPTS/preinstall" <<'SCRIPT'
#!/bin/sh
set -eu
DEST="${2:-/Applications}"
TARGET="${DEST%/}/AgentsDock.app"
case "$TARGET" in
  /*/AgentsDock.app)
    if [ -e "$TARGET" ] || [ -L "$TARGET" ]; then
      rm -rf "$TARGET"
    fi
    ;;
esac
SCRIPT
chmod 755 "$PKG_SCRIPTS/preinstall"

INSTALLER_IDENTITY="${AGENTSDOCK_INSTALLER_IDENTITY:-}"
if [[ -z "$INSTALLER_IDENTITY" ]]; then
  INSTALLER_IDENTITY="$(
    security find-identity -v -p basic 2>/dev/null \
      | awk -F'"' '/"Developer ID Installer:/ { print $2; exit }' \
      || true
  )"
fi
PKGBUILD_ARGS=(
  --root "$PKG_ROOT"
  --component-plist "$COMPONENT_PLIST"
  --scripts "$PKG_SCRIPTS"
  --install-location "/Applications"
  --identifier "com.zhengyiluo.AgentsDock"
  --version "2.0.0"
)
if [[ -n "$INSTALLER_IDENTITY" ]]; then
  echo "==> Signing installer pkg with Developer ID: ${INSTALLER_IDENTITY}"
  PKGBUILD_ARGS+=(--sign "$INSTALLER_IDENTITY" --timestamp)
fi
pkgbuild "${PKGBUILD_ARGS[@]}" "$SCRATCH/candidate.pkg"

pkgutil --expand-full "$SCRATCH/candidate.pkg" "$SCRATCH/expanded"
if grep -q '<relocate>' "$SCRATCH/expanded/PackageInfo"; then
  echo "ERROR: PackageInfo still enables bundle relocation" >&2
  exit 1
fi
[[ -x "$SCRATCH/expanded/Scripts/preinstall" ]] || {
  echo "ERROR: Missing executable Scripts/preinstall in expanded pkg" >&2
  exit 1
}
python3 - "$SCRATCH/expanded/Bom" <<'PY'
import subprocess, sys
bom = subprocess.check_output(["lsbom", sys.argv[1]], text=True).splitlines()
seen_exec = False
for line in bom:
    parts = line.split("\t")
    if len(parts) < 2:
        continue
    rel, mode_str = parts[0], parts[1]
    mode = int(mode_str, 8)
    ftype = mode & 0o170000
    if mode == 0:
        raise SystemExit(f"Invalid zero mode in BOM for {rel}")
    if ftype == 0o040000 and (mode & 0o555) != 0o555:
        raise SystemExit(f"Non-traversable dir mode {mode_str} in BOM for {rel}")
    if ftype == 0o100000 and (mode & 0o444) != 0o444:
        raise SystemExit(f"Non-readable file mode {mode_str} in BOM for {rel}")
    if rel == "./AgentsDock.app/Contents/MacOS/AgentsDock":
        seen_exec = True
        if (mode & 0o555) != 0o555:
            raise SystemExit(f"Non-executable binary mode {mode_str} in BOM")
if not seen_exec:
    raise SystemExit("Missing ./AgentsDock.app/Contents/MacOS/AgentsDock in BOM")
PY
PACKED="$SCRATCH/expanded/Payload/${APP_NAME}.app"
codesign --verify --strict --deep "$PACKED"
cmp "$APP_BUNDLE/Contents/MacOS/$APP_NAME" "$PACKED/Contents/MacOS/$APP_NAME"
diff -qr "$RENDERER_OUT" "$PACKED/Contents/Resources/renderer"
chmod 644 "$SCRATCH/candidate.pkg"
mv -f "$SCRATCH/candidate.pkg" "$PKG_PATH"

echo "==> PRIVACY & SIZE SUMMARY =="
echo "binary privacy_hits=$(strings "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" | grep -cE '/Users/|jingwang' || true)"
du -sh "$APP_BUNDLE" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" "$APP_BUNDLE/Contents/Resources/renderer"
ls -lh "$PKG_PATH"
