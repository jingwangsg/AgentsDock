#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_PATH="${1:?usage: audit_electron_bundle.sh <AgentsDock.app>}"
EXPECTED_BUNDLE_ID="${AGENTSDOCK_EXPECTED_BUNDLE_ID:-com.zhengyiluo.AgentsDock}"
EXPECTED_ELECTRON_VERSION="${AGENTSDOCK_EXPECTED_ELECTRON_VERSION:-43.1.1}"
ASAR_PATH="$APP_PATH/Contents/Resources/app.asar"
INFO_PLIST="$APP_PATH/Contents/Info.plist"
ELECTRON_INFO_PLIST="$APP_PATH/Contents/Frameworks/Electron Framework.framework/Versions/A/Resources/Info.plist"
ASAR_CLI="$ROOT/electron/node_modules/.pnpm/@electron+asar@3.4.1/node_modules/@electron/asar/bin/asar.js"
FUSES_CLI="$ROOT/electron/node_modules/.pnpm/@electron+fuses@1.8.0/node_modules/@electron/fuses/dist/bin.js"

[[ -f "$ASAR_PATH" ]] || { echo "Missing app.asar in $APP_PATH" >&2; exit 2; }
[[ -f "$INFO_PLIST" ]] || { echo "Missing Info.plist in $APP_PATH" >&2; exit 2; }
[[ -f "$ELECTRON_INFO_PLIST" ]] || { echo "Missing Electron Framework Info.plist in $APP_PATH" >&2; exit 2; }
[[ -f "$ASAR_CLI" && -f "$FUSES_CLI" ]] || { echo "Install Electron dependencies before auditing a bundle." >&2; exit 2; }

BUNDLE_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$INFO_PLIST")"
[[ "$BUNDLE_ID" == "$EXPECTED_BUNDLE_ID" ]] || {
  echo "Unexpected bundle identifier: $BUNDLE_ID (wanted $EXPECTED_BUNDLE_ID)" >&2
  exit 2
}

ELECTRON_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$ELECTRON_INFO_PLIST")"
[[ "$ELECTRON_VERSION" == "$EXPECTED_ELECTRON_VERSION" ]] || {
  echo "Unexpected Electron version: $ELECTRON_VERSION (wanted $EXPECTED_ELECTRON_VERSION)" >&2
  exit 2
}

FUSE_REPORT="$(node "$FUSES_CLI" read --app "$APP_PATH")"
for expectation in \
  'RunAsNode is Disabled' \
  'EnableCookieEncryption is Enabled' \
  'EnableNodeOptionsEnvironmentVariable is Disabled' \
  'EnableNodeCliInspectArguments is Disabled' \
  'EnableEmbeddedAsarIntegrityValidation is Enabled' \
  'OnlyLoadAppFromAsar is Enabled'; do
  [[ "$FUSE_REPORT" == *"$expectation"* ]] || {
    echo "Unsafe Electron fuse state: expected '$expectation'" >&2
    echo "$FUSE_REPORT" >&2
    exit 2
  }
done

TEMP_ROOT="${TMPDIR:-/tmp}"
[[ -d "$TEMP_ROOT" && -w "$TEMP_ROOT" ]] || {
  echo "Bundle audit temp directory is unavailable: $TEMP_ROOT" >&2
  exit 2
}
TEMP_DIR="$(/usr/bin/mktemp -d "${TEMP_ROOT%/}/agentsdock-bundle-audit.XXXXXX")"
trap '/bin/rm -rf "$TEMP_DIR"' EXIT
node "$ASAR_CLI" list "$ASAR_PATH" > "$TEMP_DIR/asar-files.txt"

if /usr/bin/grep -Eiq '\.(map|ts|tsx|d\.ts|d\.mts|d\.cts)$' "$TEMP_DIR/asar-files.txt"; then
  echo "The release archive contains source maps or TypeScript sources:" >&2
  /usr/bin/grep -Ei '\.(map|ts|tsx|d\.ts|d\.mts|d\.cts)$' "$TEMP_DIR/asar-files.txt" | /usr/bin/head -20 >&2
  exit 2
fi

node "$ASAR_CLI" extract "$ASAR_PATH" "$TEMP_DIR/app"
node "$ROOT/scripts/verify_coordinated_resources.mjs" "$APP_PATH/Contents/Resources" "$TEMP_DIR/app/package.json"
AUDIT_TARGETS=("$TEMP_DIR/app/out" "$TEMP_DIR/app/package.json")
LEGACY_PRODUCT="$(printf '%s%s' 'Zeni' 'th')"
FORBIDDEN_PATTERN="${LEGACY_PRODUCT}"
# Supply organization-specific patterns privately; never commit private names
# or infrastructure identifiers just to maintain a public denylist.
if [[ -n "${AGENTSDOCK_PRIVATE_CONTENT_PATTERN:-}" ]]; then
  FORBIDDEN_PATTERN+="|${AGENTSDOCK_PRIVATE_CONTENT_PATTERN}"
fi
if /usr/bin/grep -R -I -n -i -E "$FORBIDDEN_PATTERN" "${AUDIT_TARGETS[@]}"; then
  echo "Release code contains a legacy brand, personal host, or personal path." >&2
  exit 2
fi

SECRET_PATTERN='-----BEGIN [A-Z ]*PRIVATE KEY-----|github_pat_[A-Za-z0-9_]{20,}|gh[opusr]_[A-Za-z0-9]{20,}|sk-(proj-|ant-)?[A-Za-z0-9_-]{20,}'
if /usr/bin/grep -R -I -n -E -e "$SECRET_PATTERN" "${AUDIT_TARGETS[@]}"; then
  echo "Release code appears to contain a private key or API token." >&2
  exit 2
fi

NATIVE_DIR="$APP_PATH/Contents/Resources/native"
PERSONAL_PATH_PATTERN='(/Users/[A-Za-z0-9._-]+/|/home/[A-Za-z0-9._-]+/|C:\\Users\\[A-Za-z0-9._-]+\\)'
if [[ -d "$NATIVE_DIR" ]]; then
  while IFS= read -r -d '' NATIVE_FILE; do
    FILE_KIND="$(/usr/bin/file -b "$NATIVE_FILE")"
    if [[ "$NATIVE_FILE" == *.node && "$FILE_KIND" != *Mach-O* ]]; then
      echo "Packaged macOS native addon is not a Mach-O binary ($NATIVE_FILE): $FILE_KIND" >&2
      exit 2
    fi
    if [[ "$FILE_KIND" == *Mach-O* ]]; then
      INSTALL_NAME="$(/usr/bin/otool -D "$NATIVE_FILE" | /usr/bin/tail -n +2 | /usr/bin/tr -d '\r')"
      if [[ -n "$INSTALL_NAME" ]] && printf '%s\n' "$INSTALL_NAME" | /usr/bin/grep -Eiq "$PERSONAL_PATH_PATTERN|/private/var/|/target/|$FORBIDDEN_PATTERN"; then
        echo "Packaged native binary has an unsafe Mach-O install name ($NATIVE_FILE): $INSTALL_NAME" >&2
        exit 2
      fi
    fi
    /usr/bin/strings -a "$NATIVE_FILE" > "$TEMP_DIR/native-strings.txt"
    if /usr/bin/grep -q -i -E "$FORBIDDEN_PATTERN|$PERSONAL_PATH_PATTERN" "$TEMP_DIR/native-strings.txt"; then
      echo "Packaged native binary contains a legacy brand, personal host, or personal path ($NATIVE_FILE):" >&2
      /usr/bin/grep -n -i -E "$FORBIDDEN_PATTERN|$PERSONAL_PATH_PATTERN" "$TEMP_DIR/native-strings.txt" | /usr/bin/head -20 >&2 || true
      exit 2
    fi
    if /usr/bin/grep -q -E -e "$SECRET_PATTERN" "$TEMP_DIR/native-strings.txt"; then
      echo "Packaged native binary appears to contain a private key or API token ($NATIVE_FILE)." >&2
      exit 2
    fi
  done < <(/usr/bin/find "$NATIVE_DIR" -type f -print0)
fi

echo "Audited $APP_PATH: identity, Electron $ELECTRON_VERSION, fuses, source artifacts, native binaries, branding, personal paths, and high-confidence secrets are clean."
