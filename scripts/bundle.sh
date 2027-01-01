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
#
# The phone daemon (`tempest-companion`) is in a small app of its own,
# Contents/Helpers/TempestCompanion.app, because only an app can carry a
# provisioning profile, and iCloud, which its notifications go through,
# needs one. Its launchd plist is in Contents/Library/LaunchAgents, where
# SMAppService finds it when Settings → Phone turns it on; its label and port
# differ between the channels (tempest_core::companion), so a dev build's
# daemon runs beside a released one's. Its App ID is net.gotempest.companion
# in both.
#
# COMPANION_PROFILE names the Developer ID provisioning profile for that App
# ID. With it and SIGN_IDENTITY the daemon is signed for iCloud. Without,
# it is not, and everything works but notifications. A stable bundle signed
# with SIGN_IDENTITY cannot be made without it: a release must not quietly
# lose them.
#
# It is signed ad hoc, which is enough to run it on this machine. For a
# release, SIGN_IDENTITY names a Developer ID certificate to sign with
# (hardened runtime, timestamped, packaging/entitlements.plist), and DMG=1
# also makes the disk image. HARDENED=1 signs ad hoc but under the hardened
# runtime with the same entitlements, to try what a release may do without
# the certificate. NOTARIZE_PROFILE names a notarytool keychain
# profile (xcrun notarytool store-credentials) to notarise and staple the
# app and the disk image with; the release workflow notarises with its own
# secrets instead.
#
# A stable bundle also holds the cua-driver of scripts/fetch-cua-driver.sh, for
# computer use, and cannot be made without it. CUA_DRIVER names the driver for
# a dev bundle, which otherwise has no computer use, nor any sign of it.
set -eu

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
channel="${CHANNEL:-dev}"
case "$channel" in
    stable) name="Tempest"; identifier="com.tempest.app"; companion_label="com.tempest.app.companion" ;;
    dev) name="Tempest Dev"; identifier="com.tempest.app.dev"; companion_label="com.tempest.app.dev.companion" ;;
    *) echo "CHANNEL must be stable or dev, not '$channel'" >&2; exit 1 ;;
esac
app="target/bundle/$name.app"
companion_id="net.gotempest.companion"
companion="$app/Contents/Helpers/TempestCompanion.app"
icloud_container="iCloud.net.gotempest.Mobile"

# Look at the daemon's profile before the long build, not after. One that
# does not fit would make a daemon macOS kills as it starts, and so no phone
# could connect at all.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
profile="${COMPANION_PROFILE:-}"
if [ -n "$profile" ] && [ -z "${SIGN_IDENTITY:-}" ]; then
    echo "COMPANION_PROFILE goes with a Developer ID: set SIGN_IDENTITY too" >&2
    exit 1
fi
if [ -z "$profile" ] && [ "$channel" = stable ] && [ -n "${SIGN_IDENTITY:-}" ]; then
    echo "A release needs COMPANION_PROFILE, the Developer ID provisioning profile for" >&2
    echo "$companion_id. Without it the phone's notifications would not work." >&2
    exit 1
fi
if [ -n "$profile" ]; then
    security cms -D -i "$profile" -o "$work/profile.plist" 2>/dev/null ||
        { echo "$profile is not a provisioning profile" >&2; exit 1; }
    python3 scripts/check-profile.py "$work/profile.plist" \
        "$companion_id" "$icloud_container" "$SIGN_IDENTITY" > "$work/team"
    sed "s/@TEAM@/$(cat "$work/team")/" packaging/companion.entitlements > "$work/companion.entitlements"
fi

# A stable build is compiled into a directory of its own: left in
# target/release, it would be what `./target/release/tempest-app` runs, on
# the real data directory.
export TEMPEST_CHANNEL="$channel"
if [ "$channel" = stable ]; then
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/stable}"
    built="$CARGO_TARGET_DIR/release"
else
    built="${CARGO_TARGET_DIR:-target}/release"
fi
if [ "$channel" = stable ] && [ -z "${CUA_DRIVER:-}" ]; then
    CUA_DRIVER=$(scripts/fetch-cua-driver.sh)
fi
cargo build --release --workspace

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$app/Contents/Library/LaunchAgents" \
    "$companion/Contents/MacOS"
cp "$built/tempest-app" "$app/Contents/MacOS/tempest-app"
cp "$built/tempest" "$app/Contents/MacOS/tempest"
cp "$built/tempest-hook" "$app/Contents/MacOS/tempest-hook"
cp "$built/tempest-companion" "$companion/Contents/MacOS/tempest-companion"
# For computer use (docs/computer-use.md): the driver, as its makers signed it.
if [ -n "${CUA_DRIVER:-}" ]; then
    cp "$CUA_DRIVER" "$app/Contents/MacOS/cua-driver"
    cp packaging/cua-driver-licenses.txt "$app/Contents/Resources/"
fi
# The release profile keeps line tables for profiling; a shipped app does
# without them.
strip -S "$app/Contents/MacOS/tempest-app" "$app/Contents/MacOS/tempest" \
    "$app/Contents/MacOS/tempest-hook" "$companion/Contents/MacOS/tempest-companion"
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
    <key>NSAppleEventsUsageDescription</key><string>Tempest moves files to the Trash through the Finder.</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

cat > "$companion/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>TempestCompanion</string>
    <key>CFBundleDisplayName</key><string>$name phone daemon</string>
    <key>CFBundleIdentifier</key><string>$companion_id</string>
    <key>CFBundleExecutable</key><string>tempest-companion</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST

# The phone daemon, off until Settings → Phone registers this plist with
# SMAppService. launchd keeps it running (KeepAlive) and starts it without
# Tempest's environment, so it uses the channel's own data directory, port
# and hc session. The label must match tempest_core::companion.
cat > "$app/Contents/Library/LaunchAgents/$companion_label.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$companion_label</string>
    <key>BundleProgram</key><string>Contents/Helpers/TempestCompanion.app/Contents/MacOS/tempest-companion</string>
    <key>ProgramArguments</key><array><string>tempest-companion</string></array>
    <key>AssociatedBundleIdentifiers</key><array><string>$identifier</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
</dict>
</plist>
PLIST

# `sign` takes the entitlements first, or "" for none.
sign() {
    entitlements="$1"
    shift
    if [ -n "${SIGN_IDENTITY:-}" ]; then
        set -- --options runtime --timestamp --sign "$SIGN_IDENTITY" "$@"
    elif [ "${HARDENED:-}" = 1 ]; then
        # Ad hoc, but under the hardened runtime with the release's
        # entitlements: what a signed build may and may not do, tried
        # without the certificate.
        set -- --options runtime --sign - "$@"
    else
        entitlements=""
        set -- --sign - "$@"
    fi
    if [ -n "$entitlements" ]; then
        set -- --entitlements "$entitlements" "$@"
    fi
    codesign --force "$@"
}
# Inside out: the daemon's app and the helpers, then the bundle that holds
# them. The daemon gets none of Tempest's own entitlements: it loads no
# WebKit, records nothing and scripts no other app.
if [ -n "$profile" ]; then
    cp "$profile" "$companion/Contents/embedded.provisionprofile"
    sign "$work/companion.entitlements" "$companion"
else
    sign "" "$companion"
fi
sign packaging/entitlements.plist "$app/Contents/MacOS/tempest" "$app/Contents/MacOS/tempest-hook"
sign packaging/entitlements.plist "$app"
codesign --verify --deep --strict "$app"
# macOS kills a program whose entitlements its profile does not grant, as
# it starts. Better here than on somebody's Mac.
"$companion/Contents/MacOS/tempest-companion" --print-schema > /dev/null ||
    { echo "The phone daemon does not start as it was signed" >&2; exit 1; }

# Send it to Apple and wait; then attach the ticket, so that it opens on a
# machine that is offline.
notarize() {
    xcrun notarytool submit "$1" --keychain-profile "$NOTARIZE_PROFILE" --wait
}
if [ -n "${NOTARIZE_PROFILE:-}" ]; then
    zip="$work/app.zip"
    ditto -c -k --keepParent "$app" "$zip"
    notarize "$zip"
    rm -f "$zip"
    xcrun stapler staple "$app"
fi
echo "$app"

if [ "${DMG:-}" = 1 ]; then
    dmg="target/bundle/$name.dmg"
    staging="$work/dmg"
    mkdir "$staging"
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
