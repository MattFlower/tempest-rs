#!/bin/sh
# Build Tempest on Linux and package it as a self-contained tarball with a
# freedesktop `.desktop` entry and hicolor icons.
#
#   scripts/bundle-linux.sh                  target/bundle/Tempest-Dev-linux-<arch>.tar.gz
#   CHANNEL=stable scripts/bundle-linux.sh   target/bundle/Tempest-linux-<arch>.tar.gz
#
# The channel is compiled in (`TEMPEST_CHANNEL`). A stable build uses
# `com.tempest.app`, data in `~/.config/tempest`, and the `herdr-core` session
# `tempest`. A dev build uses `com.tempest.app.dev` and `~/.config/tempest3-dev`
# so it can be installed and run beside a released build.
set -eu
umask 022

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
channel="${CHANNEL:-dev}"
case "$channel" in
    stable)
        name="Tempest"
        slug="Tempest"
        identifier="com.tempest.app"
        root_dir="tempest"
        exec_name="tempest-app"
        ;;
    dev)
        name="Tempest Dev"
        slug="Tempest-Dev"
        identifier="com.tempest.app.dev"
        root_dir="tempest-dev"
        exec_name="tempest-app-dev"
        ;;
    *)
        echo "CHANNEL must be stable or dev, not '$channel'" >&2
        exit 1
        ;;
esac

raw_arch=$(uname -m)
case "$raw_arch" in
    x86_64|amd64) arch="x86_64" ;;
    aarch64|arm64) arch="aarch64" ;;
    *) arch="$raw_arch" ;;
esac

export TEMPEST_CHANNEL="$channel"
if [ "$channel" = stable ]; then
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/stable}"
    built="$CARGO_TARGET_DIR/release"
else
    built="${CARGO_TARGET_DIR:-target}/release"
fi

cargo build --release --workspace

staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
pkg="$staging/$root_dir"

mkdir -p "$pkg/bin" "$pkg/share/applications"
for bin in tempest-app tempest tempest-hook tempest-companion; do
    cp "$built/$bin" "$pkg/bin/$bin"
    strip --strip-debug "$pkg/bin/$bin" 2>/dev/null || strip "$pkg/bin/$bin" 2>/dev/null || true
    chmod 0755 "$pkg/bin/$bin"
done
if [ "$exec_name" != "tempest-app" ]; then
    ln -s tempest-app "$pkg/bin/$exec_name"
fi

printf '%s\n' "$version" > "$pkg/VERSION"

cat > "$pkg/share/applications/$identifier.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=$name
Comment=Native workspace for coding agents
Exec=$exec_name
Icon=$identifier
Terminal=false
Categories=Development;IDE;
StartupWMClass=$identifier
DESKTOP

for size in 16 32 128 256 512; do
    src="assets/icon.iconset/icon_${size}x${size}.png"
    if [ -f "$src" ]; then
        dest="$pkg/share/icons/hicolor/${size}x${size}/apps"
        mkdir -p "$dest"
        cp "$src" "$dest/$identifier.png"
    fi
done

mkdir -p target/bundle
out="target/bundle/${slug}-linux-${arch}.tar.gz"
tar -czf "$out" -C "$staging" "$root_dir"
echo "$out"
