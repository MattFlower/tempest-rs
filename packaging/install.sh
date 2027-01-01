#!/bin/sh
# Install Tempest, or bring an installed Tempest up to date.
#
#   curl -fsSL https://gotempest.net/install.sh | sh
#
# On macOS (Apple silicon): downloads Tempest.zip from GitHub, verifies its
# SHA-256, Developer ID signature, and Gatekeeper notarisation, installs
# Tempest.app in /Applications (or ~/Applications), and links `tempest` into
# ~/.local/bin.
#
# On Linux (x86_64 / aarch64): downloads Tempest-linux-<arch>.tar.gz from
# GitHub, verifies its SHA-256 against SHA256SUMS, installs into
# ~/.local/share/tempest-app (separate from ~/.local/share/tempest, which
# SSH-host mode uses), links `tempest-app` and `tempest` into ~/.local/bin,
# and installs the `.desktop` entry and hicolor icons.
#
# Settings, all optional:
#   TEMPEST_VERSION=0.28.0     install this version rather than the latest
#   TEMPEST_INSTALL_DIR=dir    where to install Tempest.app (macOS) or tempest/ (Linux)
#   TEMPEST_BIN_DIR=dir        link the binaries here (default ~/.local/bin)
#   TEMPEST_NO_CLI=1           do not link the `tempest` command line
#   TEMPEST_QUIT=1             quit a running Tempest without asking
#   TEMPEST_REPOSITORY=o/r     the GitHub repository releases come from
#
# The whole script is a function called on its last line, so a download
# cut short runs nothing.

set -eu
umask 022

TEAM_ID="24P9P34MKT"
BUNDLE_ID="com.tempest.app"
MACOS_ARCHIVE="Tempest.zip"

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

# The pids of processes running the app at this executable path (which may
# have spaces in it: the whole of the command is compared, not its first word).
running_pids_exe() {
    ps -axo pid=,comm= | awk -v exe="$1" '
        { pid = $1; sub(/^ *[0-9]+ +/, ""); if ($0 == exe) print pid }'
}

fetch() {
    curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
        --retry 2 -A "tempest-install" "$@"
}

sha256_of() {
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum "$1" | awk '{ print tolower($1) }'
    else
        shasum -a 256 "$1" | awk '{ print tolower($1) }'
    fi
}

resolve_release() {
    repository="${TEMPEST_REPOSITORY:-MattFlower/tempest-rs}"
    case "$repository" in
        */*) ;;
        *) die "TEMPEST_REPOSITORY must be owner/name, not '$repository'." ;;
    esac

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
}

install_macos() {
    ARCHIVE="$MACOS_ARCHIVE"
    major=$(sw_vers -productVersion | cut -d. -f1)
    [ "$major" -ge 13 ] 2>/dev/null || die "Tempest needs macOS 13 or later; this is $(sw_vers -productVersion)."
    # The release is built for Apple silicon. (Not `uname -m`, which says
    # x86_64 under Rosetta.)
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] ||
        die "Tempest is built for Macs with Apple silicon; this Mac has an Intel processor."
    for tool in curl ditto codesign spctl shasum plutil; do
        command -v "$tool" > /dev/null 2>&1 || die "$tool is missing."
    done

    resolve_release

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

    # A copy Homebrew installed is Homebrew's to update.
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
    actual=$(sha256_of "$work/$ARCHIVE")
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
    exe="$app/Contents/MacOS/tempest-app"
    pids=$(running_pids_exe "$exe")
    if [ -n "$pids" ]; then
        if [ "${TEMPEST_QUIT:-}" = 1 ] || confirm "Tempest is running. Quit it now to update? Terminals and agents kept by herdr-core keep running; without herdr-core they end (and so does this script, if it runs in one of them)."; then
            step "Quitting Tempest"
            osascript -e "tell application \"$app\" to quit" > /dev/null 2>&1 || true
            waited=0
            while [ -n "$(running_pids_exe "$exe")" ]; do
                waited=$((waited + 1))
                [ "$waited" -le 60 ] || die "Tempest did not quit. Quit it yourself and run this again."
                sleep 1
            done
        else
            die "Tempest is running. Quit it and run this again, or set TEMPEST_QUIT=1."
        fi
    fi

    # One installation at a time: Tempest's own updater takes the same lock.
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
    if [ -n "$(running_pids_exe "$exe")" ]; then
        die "Tempest was opened again. Quit it and run this again."
    fi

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

# Find PIDs on Linux whose resolved `/proc/<pid>/exe` matches `$1`.
# Handles paths with spaces and processes launched via `~/.local/bin/tempest-app`.
running_pids_linux() {
    target=$(readlink -f "$1" 2>/dev/null || printf '%s' "$1")
    for link in /proc/[0-9]*/exe; do
        [ -L "$link" ] || continue
        resolved=$(readlink -f "$link" 2>/dev/null || true)
        if [ "$resolved" = "$target" ]; then
            pid="${link#/proc/}"
            printf '%s\n' "${pid%/exe}"
        fi
    done
}

install_linux() {
    raw_arch=$(uname -m)
    case "$raw_arch" in
        x86_64|amd64) arch="x86_64" ;;
        aarch64|arm64) arch="aarch64" ;;
        *) die "Tempest has Linux packages for x86_64 and aarch64; this machine is $raw_arch." ;;
    esac
    for tool in curl tar; do
        command -v "$tool" > /dev/null 2>&1 || die "$tool is missing."
    done
    if ! command -v sha256sum > /dev/null 2>&1 && ! command -v shasum > /dev/null 2>&1; then
        die "sha256sum (or shasum) is missing."
    fi

    ARCHIVE="Tempest-linux-${arch}.tar.gz"
    resolve_release

    xdg_data="${XDG_DATA_HOME:-$HOME/.local/share}"
    if [ -n "${TEMPEST_INSTALL_DIR:-}" ]; then
        install_parent="$TEMPEST_INSTALL_DIR"
    else
        install_parent="$xdg_data"
    fi
    mkdir -p "$install_parent" || die "Could not create $install_parent."
    [ -w "$install_parent" ] || die "$install_parent is not writable. Choose another folder with TEMPEST_INSTALL_DIR."
    install_parent=$(cd "$install_parent" && pwd -P)
    # Keep the desktop installation in `tempest-app/` so it never collides with
    # `~/.local/share/tempest`, which SSH-host mode uses for its helpers and data.
    app="$install_parent/tempest-app"

    if [ -d "$app" ]; then
        installed=$(cat "$app/VERSION" 2>/dev/null || echo unknown)
        if [ "$installed" = "$version" ]; then
            step "Tempest $version is already in $app; installing it again"
        else
            step "Replacing Tempest $installed in $app with $version"
        fi
    else
        step "Installing Tempest $version in $app"
    fi

    work=$(mktemp -d "${TMPDIR:-/tmp}/tempest-install.XXXXXX")
    trap 'rm -rf "$work"' EXIT INT TERM

    step "Downloading $ARCHIVE"
    fetch -o "$work/$ARCHIVE" "$base/$ARCHIVE" || die "Could not download $base/$ARCHIVE."
    fetch -o "$work/SHA256SUMS" "$base/SHA256SUMS" ||
        die "Could not download SHA256SUMS for $tag."
    expected=$(awk -v name="$ARCHIVE" '{ file = $2; sub(/^\*/, "", file) } file == name { print tolower($1) }' "$work/SHA256SUMS")
    printf '%s' "$expected" | grep -Eq '^[0-9a-f]{64}$' || die "The release publishes no SHA-256 for $ARCHIVE."
    actual=$(sha256_of "$work/$ARCHIVE")
    [ "$actual" = "$expected" ] || die "The download's SHA-256 is $actual, but the release says $expected."
    say "    SHA-256 matches: $actual"

    mkdir -p "$work/unpacked"
    tar -xzf "$work/$ARCHIVE" -C "$work/unpacked" || die "Could not unpack $ARCHIVE."
    new="$work/unpacked/tempest"
    [ -d "$new" ] || die "$ARCHIVE does not hold a tempest/ directory."
    for bin in tempest-app tempest tempest-hook tempest-companion; do
        [ -x "$new/bin/$bin" ] || die "$ARCHIVE is missing bin/$bin."
    done
    got=$(cat "$new/VERSION" 2>/dev/null || true)
    [ "$got" = "$version" ] || die "The package says it is version '$got', not $version."

    # Stage on the destination filesystem before testing execution so systems
    # with `/tmp` mounted `noexec` still pass the dynamic-loader check, and so
    # any incompatible package aborts before stopping a running Tempest.
    incoming="$install_parent/.tempest-app.incoming.$$"
    outgoing="$install_parent/.tempest-app.outgoing.$$"
    rm -rf "$incoming"
    trap 'rm -rf "$work" "$incoming"' EXIT INT TERM
    cp -a "$new" "$incoming" || die "Could not copy Tempest into $install_parent."

    # Verify the dynamic loader can actually execute the new binaries on this
    # system (glibc version and shared libraries) before touching an existing install.
    "$incoming/bin/tempest-app" --version > /dev/null 2> "$work/load-check.txt" ||
        die "The downloaded tempest-app cannot run on this system: $(cat "$work/load-check.txt")"
    "$incoming/bin/tempest" --version > /dev/null 2> "$work/load-check.txt" ||
        die "The downloaded tempest CLI cannot run on this system: $(cat "$work/load-check.txt")"

    # Refuse to replace a running installation (sending SIGTERM directly would
    # bypass Tempest's unsaved-editor prompt) unless TEMPEST_QUIT=1 is explicit.
    exe="$app/bin/tempest-app"
    pids=$(running_pids_linux "$exe")
    if [ -n "$pids" ]; then
        if [ "${TEMPEST_QUIT:-}" = 1 ]; then
            step "Stopping Tempest"
            for pid in $pids; do
                kill "$pid" 2>/dev/null || true
            done
            waited=0
            while [ -n "$(running_pids_linux "$exe")" ]; do
                waited=$((waited + 1))
                [ "$waited" -le 60 ] || die "Tempest did not quit. Quit it yourself and run this again."
                sleep 1
            done
        else
            die "Tempest is running. Save any unsaved files, quit Tempest, and run this again (or set TEMPEST_QUIT=1 to stop it immediately)."
        fi
    fi

    lock="$install_parent/.tempest-app.lock"
    waited=0
    until mkdir "$lock" 2> /dev/null; do
        if [ -n "$(find "$lock" -maxdepth 0 -mmin +10 2> /dev/null)" ]; then
            rm -rf "$lock"
            continue
        fi
        waited=$((waited + 1))
        [ "$waited" -le 120 ] || die "Another installation of Tempest is under way in $install_parent."
        sleep 1
    done
    trap 'rm -rf "$work" "$incoming" "$lock"' EXIT INT TERM
    if [ -n "$(running_pids_linux "$exe")" ]; then
        die "Tempest was opened again. Quit it and run this again."
    fi

    if [ -e "$app" ]; then
        mv "$app" "$outgoing" || die "Could not move the old Tempest aside."
    fi
    if [ -e "$app" ] || ! mv "$incoming" "$app"; then
        if [ -e "$app" ]; then
            rm -rf "$outgoing"
        elif [ -e "$outgoing" ]; then
            mv "$outgoing" "$app"
        fi
        die "Could not put Tempest in $install_parent."
    fi
    rm -rf "$outgoing"
    say "    Installed $app"

    # Link `tempest-app` and (unless TEMPEST_NO_CLI=1) `tempest`.
    bin="${TEMPEST_BIN_DIR:-$HOME/.local/bin}"
    mkdir -p "$bin" || die "Could not create $bin."

    link_bin() {
        name="$1"
        target="$app/bin/$name"
        link="$bin/$name"
        if [ -L "$link" ]; then
            case "$(readlink "$link")" in
                */tempest-app/bin/"$name")
                    ln -sf "$target" "$link"
                    say "    Linked $link" ;;
                *)
                    warn "$link points to $(readlink "$link"), which is not Tempest's; left as it is." ;;
            esac
        elif [ -e "$link" ]; then
            warn "$link already exists and is not a link to Tempest; left as it is."
        else
            ln -s "$target" "$link"
            say "    Linked $link"
        fi
    }

    link_bin tempest-app
    if [ "${TEMPEST_NO_CLI:-}" != 1 ]; then
        link_bin tempest
    fi

    # Install desktop entry and icons for application launchers.
    apps_dir="$xdg_data/applications"
    mkdir -p "$apps_dir"
    if [ -f "$app/share/applications/$BUNDLE_ID.desktop" ]; then
        awk -v exe="$app/bin/tempest-app" '
            /^Exec=tempest-app/ {
                escaped = exe
                gsub(/\\/, "\\\\", escaped)
                gsub(/"/, "\\\"", escaped)
                print "Exec=\"" escaped "\""
                next
            }
            { print }
        ' "$app/share/applications/$BUNDLE_ID.desktop" > "$apps_dir/$BUNDLE_ID.desktop"
        say "    Installed $apps_dir/$BUNDLE_ID.desktop"
    fi
    if [ -d "$app/share/icons/hicolor" ]; then
        for size in 16 32 128 256 512; do
            icon="$app/share/icons/hicolor/${size}x${size}/apps/$BUNDLE_ID.png"
            if [ -f "$icon" ]; then
                dest="$xdg_data/icons/hicolor/${size}x${size}/apps"
                mkdir -p "$dest"
                cp "$icon" "$dest/$BUNDLE_ID.png"
            fi
        done
        if command -v gtk-update-icon-cache > /dev/null 2>&1; then
            gtk-update-icon-cache -q -t -f "$xdg_data/icons/hicolor" 2>/dev/null || true
        fi
    fi
    if command -v update-desktop-database > /dev/null 2>&1; then
        update-desktop-database -q "$apps_dir" 2>/dev/null || true
    fi

    case ":$PATH:" in
        *":$bin:"*) ;;
        *)
            say "    $bin is not on your PATH. Add it in your shell's profile:"
            say "        export PATH=\"$bin:\$PATH\"" ;;
    esac

    say ""
    say "Tempest $version is installed. Launch it from your application menu, or run: tempest-app"
    say "It checks for new releases automatically; Settings → General turns that off."
}

main() {
    [ "$(id -u)" != 0 ] || die "Run this as yourself, not as root: it installs for you and never needs sudo."
    case "$(uname -s)" in
        Darwin) install_macos "$@" ;;
        Linux) install_linux "$@" ;;
        *) die "Tempest runs on macOS and Linux (not $(uname -s))." ;;
    esac
}

main "$@"
