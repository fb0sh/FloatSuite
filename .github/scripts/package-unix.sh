#!/usr/bin/env bash
set -euo pipefail

os=$1
bin=$2
dist=$3
app_id=com.floatsuite.ide
mkdir -p "$dist"

case "$os" in
  macOS)
    contents="$dist/FloatSuite.app/Contents"
    mkdir -p "$contents/MacOS" "$contents/Resources"
    install -m 755 "$bin" "$contents/MacOS/floatsuite"
    cp assets/icons/floatsuite.icns "$contents/Resources/"
    # Keep the CLI usable even after the bundle is moved to Applications.
    ln "$contents/MacOS/floatsuite" "$dist/floatsuite"
    version=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "floatsuite-app"))')
    cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$app_id</string>
  <key>CFBundleName</key><string>FloatSuite</string>
  <key>CFBundleExecutable</key><string>floatsuite</string>
  <key>CFBundleIconFile</key><string>floatsuite.icns</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version%%-*}</string>
  <key>CFBundleVersion</key><string>${GITHUB_RUN_NUMBER:-1}</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
    ;;
  Linux)
    install -m 755 "$bin" "$dist/floatsuite"
    mkdir -p "$dist/share/applications"
    cat > "$dist/share/applications/$app_id.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=FloatSuite
Exec=floatsuite
Icon=$app_id
Terminal=false
Categories=Development;Network;
EOF
    for size in 16 24 32 48 64 128 256 512; do
      install -Dm644 "assets/icons/png/$size.png" \
        "$dist/share/icons/hicolor/${size}x${size}/apps/$app_id.png"
    done
    ;;
  *) echo "Unsupported platform: $os" >&2; exit 1 ;;
esac
