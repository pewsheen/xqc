#!/usr/bin/env bash
set -euo pipefail

# Packages xQcode.app for macOS (Apple Silicon / Intel) embedding xqcode-desktop, xqcd, xqc, and xqc-mcp.
# Run on macOS with Xcode Command Line Tools + Rust installed:
#   ./scripts/bundle-macos.sh

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="xQcode"
BUNDLE_ID="dev.xqcode.desktop"
VERSION="0.1.0"
OUT_DIR="${ROOT_DIR}/target/macos"
APP_DIR="${OUT_DIR}/${APP_NAME}.app"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: bundle-macos.sh must be run on macOS (detected $(uname -s))." >&2
  echo "Tip: On macOS, run: cargo build --release --workspace && ./scripts/bundle-macos.sh" >&2
  exit 1
fi

if ! xcrun metal --version >/dev/null 2>&1; then
  echo "error: Xcode Metal Toolchain is missing (required by gpui shader compilation)." >&2
  echo "Fix: run 'xcodebuild -downloadComponent MetalToolchain && xcrun --kill-cache' and retry." >&2
  exit 1
fi

echo "==> Building release binaries (xqcode-desktop, xqcd, xqc, xqc-mcp)..."
cargo build --release --locked --manifest-path "${ROOT_DIR}/Cargo.toml" \
  -p xqcode-desktop -p xqcd -p xqcode-cli

echo "==> Assembling ${APP_DIR}..."
rm -rf "${APP_DIR}"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

cp "${ROOT_DIR}/target/release/xqcode-desktop" "${APP_DIR}/Contents/MacOS/xQcode"
cp "${ROOT_DIR}/target/release/xqcd" "${APP_DIR}/Contents/MacOS/xqcd"
cp "${ROOT_DIR}/target/release/xqc" "${APP_DIR}/Contents/MacOS/xqc"
cp "${ROOT_DIR}/target/release/xqc-mcp" "${APP_DIR}/Contents/MacOS/xqc-mcp"
chmod +x "${APP_DIR}/Contents/MacOS/"*

if [[ -f "${ROOT_DIR}/crates/xqcode-desktop/assets/icons/AppIcon.icns" ]]; then
  cp "${ROOT_DIR}/crates/xqcode-desktop/assets/icons/AppIcon.icns" "${APP_DIR}/Contents/Resources/AppIcon.icns"
fi

cat > "${APP_DIR}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>xQcode</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleDisplayName</key>
  <string>${APP_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>xQcode uses the microphone for push-to-talk voice prompts to coding agents.</string>
</dict>
</plist>
EOF

if command -v codesign >/dev/null 2>&1; then
  SIGN_ID="${XQCODE_CODESIGN_IDENTITY:--}"
  echo "==> Signing ${APP_DIR} (identity: ${SIGN_ID})..."
  codesign --force --deep --sign "${SIGN_ID}" "${APP_DIR}"
fi

echo "==> Bundled successfully: ${APP_DIR}"
echo "Launch with: open \"${APP_DIR}\""
