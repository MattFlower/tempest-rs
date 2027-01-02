#!/bin/sh
# Install the pinned herdr-core (`hc`) version used by CI and Tart runners.
#
# Usage:
#   scripts/install-hc.sh            # install into $HC_INSTALL_DIR (~/.local/bin) if missing or older
#   scripts/install-hc.sh --version  # print the pinned version and exit
set -eu

PINNED_VERSION="0.1.22"
INSTALLER_URL="${HERDR_INSTALLER_URL:-https://releases.herdr.dev/core/install.sh}"

if [ "$#" -eq 1 ] && [ "$1" = "--version" ]; then
  printf '%s\n' "$PINNED_VERSION"
  exit 0
fi

if [ "$#" -ne 0 ]; then
  echo "Usage: $0 [--version]" >&2
  exit 2
fi

VERSION="${HC_VERSION:-$PINNED_VERSION}"
if ! printf '%s\n' "$VERSION" | awk '
  BEGIN { ok = 0 }
  { lines++; if (lines == 1 && $0 ~ /^[0-9]+\.[0-9]+\.[0-9]+$/) ok = 1; else ok = 0 }
  END { exit (lines == 1 && ok ? 0 : 1) }
'; then
  echo "error: invalid HC_VERSION (expected single-line X.Y.Z)" >&2
  exit 2
fi

BIN_DIR="${HC_INSTALL_DIR:-$HOME/.local/bin}"
export PATH="$BIN_DIR:$PATH"

parse_version() {
  printf '%s\n' "$1" | awk '
    NR == 1 && /^hc [0-9]+\.[0-9]+\.[0-9]+([+-][^ ]*)?$/ {
      v = $2
      sub(/[+-].*$/, "", v)
      print v
    }
  '
}

version_ge() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    na = split(a, av, ".")
    nb = split(b, bv, ".")
    if (na != 3 || nb != 3) exit 1
    for (i = 1; i <= 3; i++) {
      if (av[i] + 0 > bv[i] + 0) exit 0
      if (av[i] + 0 < bv[i] + 0) exit 1
    }
    exit 0
  }'
}

current_hc_version() {
  if ! command -v hc >/dev/null 2>&1; then
    return 0
  fi
  if ! out="$(hc --version 2>/dev/null)"; then
    return 0
  fi
  printf '%s\n' "$out"
}

installed_out="$(current_hc_version)"
installed_ver="$(parse_version "$installed_out")"
if [ -n "$installed_ver" ] && version_ge "$installed_ver" "$VERSION"; then
  printf 'hc %s\n' "$installed_ver"
  exit 0
fi

# Clear dangling symlinks (for example from a partial cache restore) so the
# upstream installer does not fail when creating ~/.local/bin/hc.
if [ -L "$BIN_DIR/hc" ] && [ ! -e "$BIN_DIR/hc" ]; then
  rm -f "$BIN_DIR/hc"
fi
if [ -L "$BIN_DIR/herdr-core" ] && [ ! -e "$BIN_DIR/herdr-core" ]; then
  rm -f "$BIN_DIR/herdr-core"
fi

tmpdir="${TMPDIR:-/tmp}"
tmpdir="${tmpdir%/}"
installer="$(mktemp "${tmpdir}/install-hc.XXXXXX")"
trap 'rm -f "$installer"' EXIT

curl -fsSL --retry 3 "$INSTALLER_URL" -o "$installer"
HC_VERSION="$VERSION" HC_INSTALL_DIR="$BIN_DIR" sh "$installer"

after_out="$(current_hc_version)"
after_ver="$(parse_version "$after_out")"
if [ -z "$after_ver" ] || ! version_ge "$after_ver" "$VERSION"; then
  echo "error: expected hc >= $VERSION after install, found '${after_ver:-missing}'" >&2
  exit 1
fi
printf 'hc %s\n' "$after_ver"
