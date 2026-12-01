#!/bin/sh
# Build Tempest 3 and wrap it as a macOS app: target/bundle/Tempest3.app.
#
# The bundle holds the app and, beside it, the `tempest` command line and
# the hook helper, which the app looks for next to its own executable.
# It is signed ad hoc, which is enough to run it on this machine. For a
# release, SIGN_IDENTITY names a Developer ID certificate to sign with
# (hardened runtime, timestamped), and DMG=1 also makes
# target/bundle/Tempest3.dmg; notarising is the release workflow's.
#
# The name and identifier differ from tempest2's ("Tempest",
# com.tempest.app) so that both can be installed until the cutover.
set -eu

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
app="target/bundle/Tempest3.app"

cargo build --release --workspace

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/tempest-app "$app/Contents/MacOS/tempest-app"
cp target/release/tempest "$app/Contents/MacOS/tempest"
cp target/release/tempest-hook "$app/Contents/MacOS/tempest-hook"
# The release profile keeps line tables for profiling; a shipped app does
# without them.
strip -S "$app/Contents/MacOS/tempest-app" "$app/Contents/MacOS/tempest" "$app/Contents/MacOS/tempest-hook"
iconutil -c icns assets/icon.iconset -o "$app/Contents/Resources/Tempest.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Tempest3</string>
    <key>CFBundleDisplayName</key><string>Tempest 3</string>
    <key>CFBundleIdentifier</key><string>com.tempest.app3</string>
    <key>CFBundleExecutable</key><string>tempest-app</string>
    <key>CFBundleIconFile</key><string>Tempest</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

if [ -n "${SIGN_IDENTITY:-}" ]; then
    sign() { codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$@"; }
else
    sign() { codesign --force --sign - "$@"; }
fi
# Inside out: the helpers, then the bundle that holds them.
sign "$app/Contents/MacOS/tempest" "$app/Contents/MacOS/tempest-hook"
sign "$app"
codesign --verify --strict "$app"
echo "$app"

if [ "${DMG:-}" = 1 ]; then
    dmg="target/bundle/Tempest3.dmg"
    staging=$(mktemp -d)
    trap 'rm -rf "$staging"' EXIT
    cp -R "$app" "$staging/"
    ln -s /Applications "$staging/Applications"
    rm -f "$dmg"
    hdiutil create -quiet -volname "Tempest 3" -srcfolder "$staging" -format UDZO "$dmg"
    if [ -n "${SIGN_IDENTITY:-}" ]; then
        codesign --force --timestamp --sign "$SIGN_IDENTITY" "$dmg"
    fi
    echo "$dmg"
fi
