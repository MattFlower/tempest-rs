#!/bin/sh
# Build Tempest and wrap it as a macOS app.
#
#   scripts/bundle.sh                  target/bundle/Tempest Dev.app
#   CHANNEL=stable scripts/bundle.sh   target/bundle/Tempest.app
#
# The channel is compiled in (TEMPEST_CHANNEL). A stable build is the
# released Tempest: "Tempest", com.tempest.app, data in ~/.config/tempest
# and terminals in the herdr-core session `tempest`. A dev build is
# "Tempest Dev", com.tempest.app.dev, with data in ~/.config/tempest3-dev
# and its own session, so it can be installed and run beside the real one.
#
# The bundle holds the app and, beside it, the `tempest` command line and
# the hook helper, which the app looks for next to its own executable.
# It is signed ad hoc, which is enough to run it on this machine. For a
# release, SIGN_IDENTITY names a Developer ID certificate to sign with
# (hardened runtime, timestamped, packaging/entitlements.plist), and DMG=1
# also makes the disk image. HARDENED=1 signs ad hoc but under the hardened
# runtime with the same entitlements, to try what a release may do without
# the certificate. NOTARIZE_PROFILE names a notarytool keychain
# profile (xcrun notarytool store-credentials) to notarise and staple the
# app and the disk image with; the release workflow notarises with its own
# secrets instead.
set -eu

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
channel="${CHANNEL:-dev}"
case "$channel" in
    stable) name="Tempest"; identifier="com.tempest.app" ;;
    dev) name="Tempest Dev"; identifier="com.tempest.app.dev" ;;
    *) echo "CHANNEL must be stable or dev, not '$channel'" >&2; exit 1 ;;
esac
app="target/bundle/$name.app"

# A stable build is compiled into a directory of its own: left in
# target/release, it would be what `./target/release/tempest-app` runs, on
# the real data directory.
export TEMPEST_CHANNEL="$channel"
built="target/release"
if [ "$channel" = stable ]; then
    export CARGO_TARGET_DIR="target/stable"
    built="target/stable/release"
fi
cargo build --release --workspace

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$built/tempest-app" "$app/Contents/MacOS/tempest-app"
cp "$built/tempest" "$app/Contents/MacOS/tempest"
cp "$built/tempest-hook" "$app/Contents/MacOS/tempest-hook"
# The release profile keeps line tables for profiling; a shipped app does
# without them.
strip -S "$app/Contents/MacOS/tempest-app" "$app/Contents/MacOS/tempest" "$app/Contents/MacOS/tempest-hook"
iconutil -c icns assets/icon.iconset -o "$app/Contents/Resources/Tempest.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$name</string>
    <key>CFBundleDisplayName</key><string>$name</string>
    <key>CFBundleIdentifier</key><string>$identifier</string>
    <key>CFBundleExecutable</key><string>tempest-app</string>
    <key>CFBundleIconFile</key><string>Tempest</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSMicrophoneUsageDescription</key><string>Tempest needs microphone access for voice input in coding agents.</string>
    <key>NSAppleEventsUsageDescription</key><string>Tempest shows notifications and moves files to the Trash through the Finder.</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

if [ -n "${SIGN_IDENTITY:-}" ]; then
    sign() {
        codesign --force --options runtime --timestamp \
            --entitlements packaging/entitlements.plist --sign "$SIGN_IDENTITY" "$@"
    }
elif [ "${HARDENED:-}" = 1 ]; then
    # Ad hoc, but under the hardened runtime with the release's
    # entitlements: what a signed build may and may not do, tried without
    # the certificate.
    sign() {
        codesign --force --options runtime --entitlements packaging/entitlements.plist --sign - "$@"
    }
else
    sign() { codesign --force --sign - "$@"; }
fi
# Inside out: the helpers, then the bundle that holds them.
sign "$app/Contents/MacOS/tempest" "$app/Contents/MacOS/tempest-hook"
sign "$app"
codesign --verify --strict "$app"

# Send it to Apple and wait; then attach the ticket, so that it opens on a
# machine that is offline.
notarize() {
    xcrun notarytool submit "$1" --keychain-profile "$NOTARIZE_PROFILE" --wait
}
if [ -n "${NOTARIZE_PROFILE:-}" ]; then
    zip=$(mktemp -d)/app.zip
    ditto -c -k --keepParent "$app" "$zip"
    notarize "$zip"
    rm -f "$zip"
    xcrun stapler staple "$app"
fi
echo "$app"

if [ "${DMG:-}" = 1 ]; then
    dmg="target/bundle/$name.dmg"
    staging=$(mktemp -d)
    trap 'rm -rf "$staging"' EXIT
    cp -R "$app" "$staging/"
    ln -s /Applications "$staging/Applications"
    rm -f "$dmg"
    hdiutil create -quiet -volname "$name" -srcfolder "$staging" -format UDZO "$dmg"
    if [ -n "${SIGN_IDENTITY:-}" ]; then
        codesign --force --timestamp --sign "$SIGN_IDENTITY" "$dmg"
    fi
    if [ -n "${NOTARIZE_PROFILE:-}" ]; then
        notarize "$dmg"
        xcrun stapler staple "$dmg"
    fi
    echo "$dmg"
fi
