#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

APP_NAME="P2P Remote.app"
OUT_DIR="$ROOT_DIR/mac"
APP_DIR="$OUT_DIR/$APP_NAME"
BUILD_PROFILE="${BUILD_PROFILE:-release-fast}"
if [ "$BUILD_PROFILE" = "release" ]; then
  CARGO_PROFILE_ARGS=(--release)
  BIN_PATH="$ROOT_DIR/apps/p2pkm-ui/src-tauri/target/release/p2premote-ui"
else
  CARGO_PROFILE_ARGS=(--profile "$BUILD_PROFILE")
  BIN_PATH="$ROOT_DIR/apps/p2pkm-ui/src-tauri/target/$BUILD_PROFILE/p2premote-ui"
fi
SIGN_IDENTITY="${SIGN_IDENTITY:-P2P Remote Local Dev}"
FORCE_RESET_TCC=0
OPEN_APP=0

for arg in "$@"; do
  case "$arg" in
    --reset-tcc) FORCE_RESET_TCC=1 ;;
    --open) OPEN_APP=1 ;;
  esac
done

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
  if [ "$(basename "$plist")" = "com.p2premote.login.plist" ]; then
    continue
  fi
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
echo "[3/6] Building binary (p2premote-ui) [profile: $BUILD_PROFILE]..."
cargo build "${CARGO_PROFILE_ARGS[@]}" --manifest-path "$ROOT_DIR/apps/p2pkm-ui/src-tauri/Cargo.toml"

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
echo "[5/6] Code signing $APP_NAME with persistent Keychain certificate ($SIGN_IDENTITY)..."
LOGIN_KEYCHAIN="$(security login-keychain 2>/dev/null | sed 's/^[[:space:]]*"//;s/"[[:space:]]*$//' || true)"
if [ -z "$LOGIN_KEYCHAIN" ]; then
  LOGIN_KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
fi

CERT_CREATED=0
USED_PERSISTENT_SIGN=0

if ! security find-identity -v -p codesigning "$LOGIN_KEYCHAIN" 2>/dev/null | grep -Fq "\"$SIGN_IDENTITY\""; then
  echo "  - Certificate '$SIGN_IDENTITY' not found in login keychain. Creating self-signed Code Signing cert (one-time setup)..."
  TMP_CERT_DIR="$(mktemp -d)"
  OPENSSL_BIN="/usr/bin/openssl"
  if [ ! -x "$OPENSSL_BIN" ]; then
    OPENSSL_BIN="openssl"
  fi
  cat > "$TMP_CERT_DIR/cert.cnf" << EOF
[req]
distinguished_name = req_dn
x509_extensions = codesign_ext
prompt = no

[req_dn]
CN = $SIGN_IDENTITY

[codesign_ext]
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF
  P12_PASS="p2premote-local-sign"
  if "$OPENSSL_BIN" req -x509 -newkey rsa:2048 -nodes \
      -keyout "$TMP_CERT_DIR/key.pem" \
      -out "$TMP_CERT_DIR/cert.pem" \
      -days 3650 \
      -config "$TMP_CERT_DIR/cert.cnf" >/dev/null 2>&1 \
    && "$OPENSSL_BIN" pkcs12 -export \
      -inkey "$TMP_CERT_DIR/key.pem" \
      -in "$TMP_CERT_DIR/cert.pem" \
      -out "$TMP_CERT_DIR/cert.p12" \
      -passout "pass:$P12_PASS" >/dev/null 2>&1; then
    if security import "$TMP_CERT_DIR/cert.p12" -k "$LOGIN_KEYCHAIN" -P "$P12_PASS" \
        -T /usr/bin/codesign -T /usr/bin/security >/dev/null 2>&1; then
      echo "  - Imported '$SIGN_IDENTITY' into $LOGIN_KEYCHAIN"
      echo "  - Trusting '$SIGN_IDENTITY' for Code Signing (macOS may prompt for Touch ID / password once)..."
      security add-trusted-cert -r trustRoot -p codeSign -k "$LOGIN_KEYCHAIN" "$TMP_CERT_DIR/cert.pem" || true
      CERT_CREATED=1
    else
      echo "  - [WARN] Failed to import certificate into Keychain."
    fi
  else
    echo "  - [WARN] Failed to generate self-signed certificate via openssl."
  fi
  rm -rf "$TMP_CERT_DIR"
fi

if security find-identity -v -p codesigning "$LOGIN_KEYCHAIN" 2>/dev/null | grep -Fq "\"$SIGN_IDENTITY\""; then
  if codesign --force --deep --sign "$SIGN_IDENTITY" "$APP_DIR"; then
    USED_PERSISTENT_SIGN=1
    echo "  - Signed $APP_NAME with '$SIGN_IDENTITY' (macOS TCC permissions will persist across rebuilds)."
  fi
fi

if [ "$USED_PERSISTENT_SIGN" -eq 0 ]; then
  echo "  - [WARN] Falling back to ad-hoc signing (-). macOS will require re-granting permissions after rebuild."
  codesign --force --deep --sign - "$APP_DIR" || true
fi

echo ""
if [ "$FORCE_RESET_TCC" -eq 1 ] || [ "$CERT_CREATED" -eq 1 ] || [ "$USED_PERSISTENT_SIGN" -eq 0 ]; then
  echo "[6/6] Removing old P2P Remote entries from macOS Privacy & Security (TCC)..."
  TCC_SERVICES=(
    "Accessibility"
    "ScreenCapture"
    "ListenEvent"
    "PostEvent"
  )
  TCC_BUNDLE_IDS=(
    "com.p2premote.app"
    "com.p2pkm.app"
    "com.p2pkm.ui"
    "com.remotep2p.app"
  )

  for svc in "${TCC_SERVICES[@]}"; do
    for bid in "${TCC_BUNDLE_IDS[@]}"; do
      if tccutil reset "$svc" "$bid" >/dev/null 2>&1; then
        if [ "$bid" = "com.p2premote.app" ]; then
          echo "  - Removed $bid from $svc"
        fi
      elif sudo tccutil reset "$svc" "$bid" >/dev/null 2>&1; then
        if [ "$bid" = "com.p2premote.app" ]; then
          echo "  - Removed $bid from $svc (via sudo)"
        fi
      else
        if [ "$bid" = "com.p2premote.app" ]; then
          echo "  - [WARN] Could not reset $svc for $bid (may not exist or requires manual removal)"
        fi
      fi
    done
  done
else
  echo "[6/6] Preserving existing macOS Privacy & Security permissions (signed with persistent cert '$SIGN_IDENTITY')."
  echo "  - (Run './build-mac-ex.sh --reset-tcc' if you ever want to force-clear TCC permissions.)"
fi

LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [ -x "$LSREGISTER" ]; then
  "$LSREGISTER" -f "$APP_DIR" >/dev/null 2>&1 || true
fi

echo ""
echo "=================================================="
echo "[SUCCESS] macOS App Bundle created at:"
echo "  $APP_DIR"
echo "=================================================="
echo ""

if [ "$OPEN_APP" -eq 1 ]; then
  echo "[--open] Installing to /Applications/$APP_NAME and launching..."
  rm -rf "/Applications/$APP_NAME"
  cp -R "$APP_DIR" "/Applications/$APP_NAME"
  if [ -x "$LSREGISTER" ]; then
    "$LSREGISTER" -f "/Applications/$APP_NAME" >/dev/null 2>&1 || true
  fi
  open "/Applications/$APP_NAME"
else
  echo "To install to /Applications and launch, run:"
  echo "  ./build-mac-ex.sh --open"
  echo "Or manually:"
  echo "  rm -rf '/Applications/$APP_NAME' && cp -R '$APP_DIR' '/Applications/$APP_NAME'"
fi
