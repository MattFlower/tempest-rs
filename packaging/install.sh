#!/bin/sh
# Install Tempest, or bring an installed Tempest up to date.
#
#   curl -fsSL https://gotempest.net/install.sh | sh
#
# It downloads Tempest.zip from the latest release on GitHub (or the one
# TEMPEST_VERSION names), checks it before anything is installed (its
# SHA-256 against the checksum the release publishes, its code signature,
# which must be Tempest's Developer ID team, and Gatekeeper's assessment,
# which requires Apple's notarisation), and puts Tempest.app in
# /Applications, or in ~/Applications when /Applications cannot be written
# to. It never uses sudo. It then links the `tempest` command line into
# ~/.local/bin, unless something that is not Tempest's is already there.
#
# Settings, all optional:
#   TEMPEST_VERSION=0.28.0     install this version rather than the latest
#   TEMPEST_INSTALL_DIR=dir    put Tempest.app here
#   TEMPEST_BIN_DIR=dir        link the command line here (default ~/.local/bin)
#   TEMPEST_NO_CLI=1           do not link the command line
#   TEMPEST_QUIT=1             quit a running Tempest without asking
#   TEMPEST_REPOSITORY=o/r     the GitHub repository releases come from
#
# The whole script is a function called on its last line, so a download
# cut short runs nothing.

set -eu

TEAM_ID="24P9P34MKT"
BUNDLE_ID="com.tempest.app"
ARCHIVE="Tempest.zip"

say() { printf '%s\n' "$*"; }
step() { printf '==> %s\n' "$*"; }
warn() { printf 'Warning: %s\n' "$*" >&2; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

# Ask a yes-or-no question on the terminal, even when the script itself
# came down a pipe. No terminal means no.
confirm() {
    if (: < /dev/tty > /dev/tty) 2> /dev/null; then
        printf '%s [y/N] ' "$1" > /dev/tty
        read -r answer < /dev/tty || answer=
        case "$answer" in [yY]|[yY][eE][sS]) return 0 ;; esac
    fi
    return 1
}

# The pids of processes running the app at this path (which may have
# spaces in it: the whole of the command is compared, not its first word).
running_pids() {
    ps -axo pid=,comm= | awk -v exe="$1/Contents/MacOS/tempest-app" '
        { pid = $1; sub(/^ *[0-9]+ +/, ""); if ($0 == exe) print pid }'
}

fetch() {
    curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
        --retry 2 -A "tempest-install" "$@"
}

main() {
    [ "$(uname -s)" = Darwin ] || die "Tempest runs on macOS only."
    major=$(sw_vers -productVersion | cut -d. -f1)
    [ "$major" -ge 13 ] 2>/dev/null || die "Tempest needs macOS 13 or later; this is $(sw_vers -productVersion)."
    # The release is built for Apple silicon. (Not `uname -m`, which says
    # x86_64 under Rosetta.)
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] ||
        die "Tempest is built for Macs with Apple silicon; this Mac has an Intel processor."
    [ "$(id -u)" != 0 ] || die "Run this as yourself, not as root: it installs for you and never needs sudo."
    for tool in curl ditto codesign spctl shasum plutil; do
        command -v "$tool" > /dev/null 2>&1 || die "$tool is missing."
    done

    repository="${TEMPEST_REPOSITORY:-MattFlower/tempest-rs}"
    case "$repository" in
        */*) ;;
        *) die "TEMPEST_REPOSITORY must be owner/name, not '$repository'." ;;
    esac

    # Which release.
    if [ -n "${TEMPEST_VERSION:-}" ]; then
        version="${TEMPEST_VERSION#v}"
    else
        step "Finding the latest release"
        latest=$(fetch -o /dev/null -w '%{url_effective}' "https://github.com/$repository/releases/latest") ||
            die "Could not reach GitHub."
        version="${latest##*/tag/v}"
        [ "$version" != "$latest" ] || die "GitHub did not name a latest release ($latest)."
    fi
    printf '%s' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$' ||
        die "'$version' is not a version."
    tag="v$version"
    base="https://github.com/$repository/releases/download/$tag"

    # Where it goes.
    if [ -n "${TEMPEST_INSTALL_DIR:-}" ]; then
        dir="$TEMPEST_INSTALL_DIR"
        mkdir -p "$dir" || die "Could not create $dir."
    elif [ -w /Applications ]; then
        dir=/Applications
    else
        dir="$HOME/Applications"
        say "/Applications is not writable by $(id -un), so Tempest goes in $dir."
        mkdir -p "$dir" || die "Could not create $dir."
    fi
    [ -w "$dir" ] || die "$dir is not writable. Choose another folder with TEMPEST_INSTALL_DIR."
    dir=$(cd "$dir" && pwd -P)
    app="$dir/Tempest.app"

    # A copy Homebrew installed is Homebrew's to update. The cask puts it
    # in /Applications or ~/Applications, however this script was told
    # where to go.
    home_apps=$( (cd "$HOME/Applications" 2>/dev/null && pwd -P) || echo "$HOME/Applications")
    if [ -d "$app" ] && { [ "$dir" = /Applications ] || [ "$dir" = "$home_apps" ]; }; then
        for caskroom in "${HOMEBREW_PREFIX:-/opt/homebrew}/Caskroom/tempest" /opt/homebrew/Caskroom/tempest /usr/local/Caskroom/tempest; do
            if [ -d "$caskroom" ]; then
                die "Tempest in $dir was installed with Homebrew. Update it with: brew upgrade --cask tempest"
            fi
        done
    fi

    if [ -d "$app" ]; then
        installed=$(plutil -extract CFBundleShortVersionString raw -o - "$app/Contents/Info.plist" 2>/dev/null || echo unknown)
        if [ "$installed" = "$version" ]; then
            step "Tempest $version is already in $dir; installing it again"
        else
            step "Replacing Tempest $installed in $dir with $version"
        fi
    else
        step "Installing Tempest $version in $dir"
    fi

    work=$(mktemp -d "${TMPDIR:-/tmp}/tempest-install.XXXXXX")
    trap 'rm -rf "$work"' EXIT INT TERM

    # Download and check.
    step "Downloading $ARCHIVE"
    fetch -o "$work/$ARCHIVE" "$base/$ARCHIVE" || die "Could not download $base/$ARCHIVE."
    expected=
    if fetch -o "$work/SHA256SUMS" "$base/SHA256SUMS" 2>/dev/null; then
        expected=$(awk -v name="$ARCHIVE" '{ file = $2; sub(/^\*/, "", file) } file == name { print tolower($1) }' "$work/SHA256SUMS")
    else
        # Releases before the checksums file: the digest GitHub keeps for the asset.
        fetch -o "$work/release.json" -H "Accept: application/vnd.github+json" \
            "https://api.github.com/repos/$repository/releases/tags/$tag" ||
            die "Could not read the release's description from GitHub."
        i=0
        while name=$(plutil -extract "assets.$i.name" raw -o - "$work/release.json" 2>/dev/null); do
            if [ "$name" = "$ARCHIVE" ]; then
                digest=$(plutil -extract "assets.$i.digest" raw -o - "$work/release.json" 2>/dev/null || true)
                expected=$(printf '%s' "${digest#sha256:}" | tr 'A-F' 'a-f')
                break
            fi
            i=$((i + 1))
        done
    fi
    printf '%s' "$expected" | grep -Eq '^[0-9a-f]{64}$' || die "The release publishes no SHA-256 for $ARCHIVE."
    actual=$(shasum -a 256 "$work/$ARCHIVE" | awk '{ print $1 }')
    [ "$actual" = "$expected" ] || die "The download's SHA-256 is $actual, but the release says $expected."
    say "    SHA-256 matches: $actual"

    ditto -x -k "$work/$ARCHIVE" "$work/unpacked" || die "Could not unpack $ARCHIVE."
    new="$work/unpacked/Tempest.app"
    [ -d "$new" ] || die "$ARCHIVE does not hold Tempest.app."
    identifier=$(plutil -extract CFBundleIdentifier raw -o - "$new/Contents/Info.plist" 2>/dev/null || true)
    [ "$identifier" = "$BUNDLE_ID" ] || die "The app's identifier is '$identifier', not $BUNDLE_ID."
    got=$(plutil -extract CFBundleShortVersionString raw -o - "$new/Contents/Info.plist" 2>/dev/null || true)
    [ "$got" = "$version" ] || die "The app says it is version '$got', not $version."
    codesign --verify --deep --strict "$new" 2> "$work/codesign.txt" ||
        die "The app's signature is not valid: $(tail -n 1 "$work/codesign.txt")"
    team=$(codesign -dv "$new" 2>&1 | sed -n 's/^TeamIdentifier=//p')
    [ "$team" = "$TEAM_ID" ] || die "The app is signed by team '$team', not Tempest's ($TEAM_ID)."
    spctl --assess --type execute "$new" 2> "$work/spctl.txt" ||
        die "Gatekeeper refuses the app: $(tail -n 1 "$work/spctl.txt")"
    say "    Signed by team $TEAM_ID and accepted by Gatekeeper"

    # Not while it runs.
    pids=$(running_pids "$app")
    if [ -n "$pids" ]; then
        if [ "${TEMPEST_QUIT:-}" = 1 ] || confirm "Tempest is running. Quit it now to update? Terminals and agents kept by herdr-core keep running; without herdr-core they end (and so does this script, if it runs in one of them)."; then
            step "Quitting Tempest"
            osascript -e "tell application \"$app\" to quit" > /dev/null 2>&1 || true
            waited=0
            while [ -n "$(running_pids "$app")" ]; do
                waited=$((waited + 1))
                [ "$waited" -le 60 ] || die "Tempest did not quit. Quit it yourself and run this again."
                sleep 1
            done
        else
            die "Tempest is running. Quit it and run this again, or set TEMPEST_QUIT=1."
        fi
    fi

    # One installation at a time: Tempest's own updater, which may have
    # started as Tempest quit, takes the same lock.
    lock="$dir/.Tempest.app.lock"
    waited=0
    until mkdir "$lock" 2> /dev/null; do
        if [ -n "$(find "$lock" -maxdepth 0 -mmin +10 2> /dev/null)" ]; then
            rm -rf "$lock"
            continue
        fi
        [ "$waited" -eq 0 ] && say "    Waiting for Tempest's own update to finish"
        waited=$((waited + 1))
        [ "$waited" -le 120 ] || die "Another installation of Tempest is under way in $dir."
        sleep 1
    done
    trap 'rm -rf "$work" "$lock"' EXIT INT TERM
    if [ -n "$(running_pids "$app")" ]; then
        die "Tempest was opened again. Quit it and run this again."
    fi

    # Copy beside the old one, then swap with two renames on one volume.
    # The copy is never moved into an app that is there again: mv would
    # put it inside.
    incoming="$dir/.Tempest.app.incoming.$$"
    outgoing="$dir/.Tempest.app.outgoing.$$"
    rm -rf "$incoming"
    ditto "$new" "$incoming" || { rm -rf "$incoming"; die "Could not copy Tempest into $dir."; }
    if [ -e "$app" ]; then
        mv "$app" "$outgoing" || { rm -rf "$incoming"; die "Could not move the old Tempest aside."; }
    fi
    if [ -e "$app" ] || ! mv "$incoming" "$app"; then
        rm -rf "$incoming"
        if [ -e "$app" ]; then
            rm -rf "$outgoing"
        elif [ -e "$outgoing" ]; then
            mv "$outgoing" "$app"
        fi
        die "Could not put Tempest in $dir."
    fi
    rm -rf "$outgoing"
    say "    Installed $app"

    # The command line.
    if [ "${TEMPEST_NO_CLI:-}" != 1 ]; then
        bin="${TEMPEST_BIN_DIR:-$HOME/.local/bin}"
        link="$bin/tempest"
        cli="$app/Contents/MacOS/tempest"
        mkdir -p "$bin" || die "Could not create $bin."
        if [ -L "$link" ]; then
            case "$(readlink "$link")" in
                */Tempest.app/Contents/MacOS/tempest)
                    ln -sf "$cli" "$link"
                    say "    Linked $link" ;;
                *)
                    warn "$link points to $(readlink "$link"), which is not Tempest's; left as it is." ;;
            esac
        elif [ -e "$link" ]; then
            warn "$link already exists and is not a link to Tempest; left as it is."
        else
            ln -s "$cli" "$link"
            say "    Linked $link"
        fi
        case ":$PATH:" in
            *":$bin:"*)
                found=$(command -v tempest 2>/dev/null || true)
                if [ -n "$found" ] && [ "$found" != "$link" ]; then
                    say "    Note: \`tempest\` on your PATH is $found, which comes before $link."
                fi ;;
            *)
                say "    $bin is not on your PATH. To use the \`tempest\` command, add it in your shell's profile:"
                say "        export PATH=\"$bin:\$PATH\"" ;;
        esac
    fi

    say ""
    say "Tempest $version is installed. Open it from $dir, or run: open \"$app\""
    say "It checks for updates itself; Settings → General turns that off."
}

main "$@"
