#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

APP_NAME="P2P Remote.app"
OUT_DIR="$ROOT_DIR/mac"
APP_DIR="$OUT_DIR/$APP_NAME"
BIN_PATH="$ROOT_DIR/apps/p2pkm-ui/src-tauri/target/release/p2premote-ui"

echo "=================================================="
echo "  P2P Remote - Clean & Build macOS App Bundle"
echo "=================================================="

echo ""
echo "[1/6] Checking and uninstalling background services (LaunchAgents/LaunchDaemons)..."
shopt -s nullglob
FOUND_SVC=0
for plist in \
  "$HOME/Library/LaunchAgents/"*p2premote*.plist \
  "$HOME/Library/LaunchAgents/"*p2pkm*.plist \
  "$HOME/Library/LaunchAgents/"*remotep2p*.plist; do
  FOUND_SVC=1
  echo "  - Unloading and removing user LaunchAgent: $plist"
  launchctl bootout "gui/$(id -u)" "$plist" 2>/dev/null || launchctl unload -w "$plist" 2>/dev/null || true
  rm -f "$plist"
done

for plist in \
  "/Library/LaunchDaemons/"*p2premote*.plist \
  "/Library/LaunchDaemons/"*p2pkm*.plist \
  "/Library/LaunchDaemons/"*remotep2p*.plist \
  "/Library/LaunchAgents/"*p2premote*.plist \
  "/Library/LaunchAgents/"*p2pkm*.plist \
  "/Library/LaunchAgents/"*remotep2p*.plist; do
  FOUND_SVC=1
  echo "  - Unloading and removing system service: $plist"
  sudo launchctl bootout system "$plist" 2>/dev/null || sudo launchctl unload -w "$plist" 2>/dev/null || true
  sudo rm -f "$plist"
done
shopt -u nullglob

if [ "$FOUND_SVC" -eq 0 ]; then
  echo "  - No LaunchAgent/LaunchDaemon service found."
fi

echo ""
echo "[2/6] Checking and stopping running app / daemon processes..."
for app_title in "P2P Remote" "Remote P2P"; do
  if pgrep -f "$app_title.app" >/dev/null 2>&1; then
    echo "  - Quitting $app_title..."
    osascript -e "tell application \"$app_title\" to quit" >/dev/null 2>&1 || true
  fi
done
sleep 1

for proc in p2premote-ui p2premote-daemon p2pkm-ui p2pkm-daemon; do
  if pgrep -x "$proc" >/dev/null 2>&1; then
    echo "  - Killing $proc..."
    pkill -9 -x "$proc" 2>/dev/null || true
  fi
done

echo ""
echo "[3/6] Building release binary (p2premote-ui)..."
cargo build --release --manifest-path "$ROOT_DIR/apps/p2pkm-ui/src-tauri/Cargo.toml"

if [ ! -f "$BIN_PATH" ]; then
  echo "[ERROR] Built binary not found at: $BIN_PATH"
  exit 1
fi

echo ""
echo "[4/6] Packaging $APP_NAME into $OUT_DIR..."
mkdir -p "$OUT_DIR"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/p2premote-ui"
chmod +x "$APP_DIR/Contents/MacOS/p2premote-ui"

if [ -f "$ROOT_DIR/apps/p2pkm-ui/src-tauri/icons/icon.icns" ]; then
  cp "$ROOT_DIR/apps/p2pkm-ui/src-tauri/icons/icon.icns" "$APP_DIR/Contents/Resources/icon.icns"
fi

cat > "$APP_DIR/Contents/Info.plist" << 'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>p2premote-ui</string>
  <key>CFBundleIconFile</key>
  <string>icon.icns</string>
  <key>CFBundleIdentifier</key>
  <string>com.p2premote.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>P2P Remote</string>
  <key>CFBundleDisplayName</key>
  <string>P2P Remote</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
EOF

echo ""
echo "[5/6] Ad-hoc signing $APP_NAME..."
codesign --force --deep --sign - "$APP_DIR" || true

echo ""
echo "[6/6] Resetting macOS Accessibility permission (TCC) for com.p2premote.app..."
tccutil reset Accessibility com.p2premote.app || true

echo ""
echo "=================================================="
echo "[SUCCESS] macOS App Bundle created at:"
echo "  $APP_DIR"
echo "=================================================="
echo ""
echo "To install to /Applications, run:"
echo "  rm -rf '/Applications/$APP_NAME' && cp -R '$APP_DIR' '/Applications/$APP_NAME'"
