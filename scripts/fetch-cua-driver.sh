#!/bin/sh
# Get the cua-driver that computer use is written against
# (docs/computer-use.md), check it, and print where it is. bundle.sh does this
# for a stable build; for a dev build:
#
#   CUA_DRIVER=$(scripts/fetch-cua-driver.sh) scripts/bundle.sh
#
# For another version, change the three values below, DRIVER_VERSION in
# crates/tempest-computer, and packaging/cua-driver-licenses.txt.
set -eu

version=0.85.0
archive_sha256=169e6828410b82f0b5680da806b32e95ab56b0ec768b882f9b0d29257875bfb7
driver_sha256=43f7114f1fde851c656fc31261f2263c639d38ee913970b6a5f1a457674ce79a
team=YCK386LBJ7

cd "$(dirname "$0")/.."
[ "$(uname -m)" = arm64 ] || { echo "only Apple silicon is pinned" >&2; exit 1; }
name="cua-driver-rs-$version-darwin-arm64-binary.tar.gz"
into="target/cua-driver/$version"
is() { echo "$1  $2" | shasum -a 256 -c - >&2; }

# What is there may be from a cache, or half written.
if [ ! -x "$into/cua-driver" ] || ! is "$driver_sha256" "$into/cua-driver"; then
    mkdir -p "$into"
    curl -fsSL --retry 3 -o "$into/$name" \
        "https://github.com/trycua/cua/releases/download/cua-driver-rs-v$version/$name"
    is "$archive_sha256" "$into/$name"
    # The driver alone: the archive also holds libraries we do not use.
    tar xzf "$into/$name" -C "$into" cua-driver
    rm "$into/$name"
    is "$driver_sha256" "$into/cua-driver"
fi
codesign --verify --strict \
    -R="anchor apple generic and certificate leaf[subject.OU] = \"$team\"" "$into/cua-driver" >&2
echo "$PWD/$into/cua-driver"
