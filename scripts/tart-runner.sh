#!/usr/bin/env bash
# Ephemeral Apple Silicon macOS runner for Tempest CI/Release using Tart VMs.
#
# Each CI job gets a fresh APFS copy-on-write clone of a golden macOS VM image
# (`tempest-ci-base`), runs exactly one GitHub Actions job (`--ephemeral`), and
# is destroyed immediately afterward. Only a disk image per slot, holding the
# `sccache` and Cargo registry caches, persists across runs.
#
# Usage:
#   scripts/tart-runner.sh init-base         # one-time: pull & provision golden VM image
#   scripts/tart-runner.sh provision-base    # update git, jj, Rust, sccache, hc and the runner in the existing image
#   scripts/tart-runner.sh run [--once]      # start ephemeral runner loop (Ctrl-C or Tempest's Stop)
#   scripts/tart-runner.sh cleanup           # delete any leftover ephemeral run VMs
#
# See docs/self-hosted-mac-runners.md for full setup instructions and security model.
set -euo pipefail

REPO="${TEMPEST_RUNNER_REPO:-MattFlower/tempest-rs}"
BASE_IMAGE="${TEMPEST_TART_SOURCE:-ghcr.io/cirruslabs/macos-tahoe-xcode:latest}"
BASE_VM="${TEMPEST_TART_BASE_VM:-tempest-ci-base}"
VM_USER="${TEMPEST_TART_USER:-admin}"
VM_PASS="${TEMPEST_TART_PASS:-admin}"
VM_CPUS="${TEMPEST_TART_CPUS:-6}"
VM_MEM_MB="${TEMPEST_TART_MEM_MB:-12288}"
VM_DISK_GB="${TEMPEST_TART_DISK_GB:-200}"
CACHE_DIR="${TEMPEST_TART_CACHE_DIR:-$HOME/.cache/tempest-ci-runner}"
CACHE_DISK_GB="${TEMPEST_TART_CACHE_DISK_GB:-40}"
RUNNER_LABEL="${TEMPEST_RUNNER_LABEL:-tempest-macos}"
RUNNER_PREFIX="${TEMPEST_RUNNER_NAME:-$(scutil --get LocalHostName 2>/dev/null || hostname -s)}"
SLOT="${TEMPEST_RUNNER_SLOT:-1}"
# Oldest git the test suite is known to pass with. Apple's git (2.39 on the
# Sequoia image) fails several tempest-core tests, so the image carries
# Homebrew's git and a job refuses to start on anything older.
MIN_GIT="${TEMPEST_RUNNER_MIN_GIT:-2.54}"
# Seconds before the first try after a failure; doubled for each failure in a
# row, up to the longest.
RETRY_FIRST=10
RETRY_LONGEST=600
# Exit status when GitHub does not accept gh's login (EX_NOPERM).
LOGIN_REJECTED=77

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
RUST_CHANNEL="$(sed -n 's/^channel = "\(.*\)"/\1/p' "$REPO_ROOT/rust-toolchain.toml" | head -1)"
RUST_CHANNEL="${RUST_CHANNEL:-stable}"
HC_VERSION="${TEMPEST_RUNNER_HC_VERSION:-$("$SCRIPT_DIR/install-hc.sh" --version)}"

need() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: missing required command '$1'" >&2
    exit 1
  fi
}

# The ServerAlive options end the ssh of a job whose VM restarted (15 s after
# it is back) or stopped answering (2 min). Without them ssh waits for TCP's own keepalive,
# which kept a slot out of service for 2 hours after each crash.
vm_ssh() {
  local ip="$1"
  shift
  local tmpdir="${TMPDIR:-/tmp}"
  tmpdir="${tmpdir%/}"
  local askpass
  askpass="$(mktemp "${tmpdir}/tart-runner-askpass.XXXXXX")" || return 1
  if ! {
    cat >"$askpass" <<'EOF' && chmod 700 "$askpass"
#!/bin/sh
case "${1:-}" in
  Password:*|*" Password:"*|*"'s password:"*) printf '%s\n' "$TEMPEST_TART_VM_PASS" ;;
  *) exit 1 ;;
esac
EOF
  }; then
    rm -f "$askpass"
    return 1
  fi
  local status=0
  TEMPEST_TART_VM_PASS="$VM_PASS" \
  SSH_ASKPASS="$askpass" \
  SSH_ASKPASS_REQUIRE=force \
    ssh \
    -F /dev/null \
    -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null \
    -o PubkeyAuthentication=no \
    -o IdentitiesOnly=yes \
    -o PreferredAuthentications=keyboard-interactive,password \
    -o LogLevel=ERROR \
    -o ConnectTimeout=5 \
    -o ServerAliveInterval=15 \
    -o ServerAliveCountMax=8 \
    "${VM_USER}@${ip}" "$@" || status=$?
  rm -f "$askpass"
  return "$status"
}

wait_for_vm_ssh() {
  local vm="$1"
  local ip=""
  for _ in $(seq 1 60); do
    ip="$(tart ip "$vm" 2>/dev/null || true)"
    if [ -n "$ip" ] && vm_ssh "$ip" "true" >/dev/null 2>&1; then
      printf '%s\n' "$ip"
      return 0
    fi
    sleep 2
  done
  echo "error: timed out waiting for SSH on VM '$vm'" >&2
  return 1
}

# Makes sure the slot's cache disk $1 exists and that no VM is using it.
#
# The caches are on a disk of their own and not in a folder shared with
# `tart run --dir`: a build's parallel reads and writes in such a folder
# (virtiofs) crash the kernel of a macOS 26 guest, inside AppleVirtIO, which
# lost about one job in eleven (TEM-121). A disk can be attached to only one VM,
# hence one per slot.
prepare_cache_disk() {
  local disk="$1"
  if [ ! -e "$disk" ]; then
    echo "==> Creating cache disk $disk (up to ${CACHE_DISK_GB} GB, takes space as it fills)..."
    # Of this process alone, so that a second runner started on the same slot
    # cannot swap the file while it is being formatted.
    local new="$disk.$$.new" dev="" status=0
    rm -f "$new"
    mkfile -n "${CACHE_DISK_GB}g" "$new" || return 1
    dev="$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nomount "$new" |
      awk 'NR == 1 { print $1 }')"
    if [ -z "$dev" ]; then
      echo "error: could not attach $new to format it" >&2
      rm -f "$new"
      return 1
    fi
    # 501:20 is the image's user, who has to be able to write to the volume.
    newfs_apfs -U 501 -G 20 -v tempest-cache "$dev" || status=$?
    hdiutil detach "$dev" >/dev/null || status=$?
    if [ "$status" -ne 0 ]; then
      echo "error: could not format $new" >&2
      rm -f "$new"
      return 1
    fi
    # Every job changes it, so each backup would hold a whole copy.
    tmutil addexclusion "$new" || true
    # ln, unlike mv, never replaces a disk another runner has put there since.
    ln "$new" "$disk" || status=$?
    rm -f "$new"
    if [ "$status" -ne 0 ] && [ ! -e "$disk" ]; then
      return 1
    fi
  fi

  # A runner stopped a moment ago leaves its VM to the reaper, and `tart run`
  # refuses a disk that is still attached.
  local _
  for _ in $(seq 1 30); do
    lsof -t "$disk" >/dev/null 2>&1 || return 0
    sleep 1
  done
  echo "error: cache disk $disk is in use; is another runner using slot $SLOT?" >&2
  return 1
}

# Boots the existing base VM, brings its tools up to date and stops it again.
# Safe to run repeatedly: each step installs or upgrades in place.
provision_vm() {
  local vm="$1"
  local run_pid=""

  if ! printf '%s\n' "$HC_VERSION" | awk '
    BEGIN { ok = 0 }
    { lines++; if (lines == 1 && $0 ~ /^[0-9]+\.[0-9]+\.[0-9]+$/) ok = 1; else ok = 0 }
    END { exit (lines == 1 && ok ? 0 : 1) }
  '; then
    echo "error: invalid TEMPEST_RUNNER_HC_VERSION (expected single-line X.Y.Z)" >&2
    exit 2
  fi

  echo "==> Starting $vm to install git, jj, Rust ($RUST_CHANNEL), sccache, hc ($HC_VERSION), and actions-runner..."
  tart run "$vm" --no-graphics &
  run_pid=$!
  # shellcheck disable=SC2064
  trap "tart stop '$vm' >/dev/null 2>&1 || true; wait $run_pid 2>/dev/null || true" EXIT

  local ip
  ip="$(wait_for_vm_ssh "$vm")"
  echo "==> VM reachable at $ip; provisioning..."

  # Fetch latest GitHub Actions macOS ARM64 runner URL on the host so the VM
  # does not need GitHub API credentials.
  local runner_url
  runner_url="$(curl -sf https://api.github.com/repos/actions/runner/releases/latest |
    jq -r '.assets[] | select(.name | test("actions-runner-osx-arm64-[0-9.]+\\.tar\\.gz$")) | .browser_download_url' |
    head -1)"
  if [ -z "$runner_url" ]; then
    echo "error: could not resolve latest actions-runner-osx-arm64 tarball URL" >&2
    exit 1
  fi

  vm_ssh "$ip" "bash -euo pipefail -s" "$RUST_CHANNEL" "$runner_url" "$MIN_GIT" "$HC_VERSION" <<'EOF'
RUST_CHANNEL="$1"
RUNNER_URL="$2"
MIN_GIT="$3"
HC_VERSION="$4"
export PATH="$HOME/.local/bin:/opt/homebrew/bin:$HOME/.cargo/bin:$PATH"

# 1. Homebrew's git (the job's PATH puts /opt/homebrew/bin ahead of Apple's
#    /usr/bin/git), jj and sccache, installed or upgraded to the latest.
brew update
for formula in git jj sccache; do
  if brew list --formula "$formula" >/dev/null 2>&1; then
    brew upgrade "$formula" || true
  else
    brew install "$formula"
  fi
done
git_version="$(git --version | awk '{print $3}')"
if [ "$(printf '%s\n%s\n' "$MIN_GIT" "$git_version" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)" != "$MIN_GIT" ]; then
  echo "error: git on PATH is $git_version ($(command -v git)), need $MIN_GIT or later" >&2
  exit 1
fi
jj_version_on_path() {
  if ! command -v jj >/dev/null 2>&1; then
    return 0
  fi
  local tmp=""
  tmp="$(mktemp)"
  if ! jj --version >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    return 0
  fi
  if [ "$(wc -c <"$tmp")" -ne "$(LC_ALL=C tr -d '\0' <"$tmp" | wc -c)" ]; then
    rm -f "$tmp"
    return 0
  fi
  awk '
    NR == 1 {
      sub(/\r$/, "")
      if ($0 ~ /^jj [0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$/) {
        print $2
      }
    }
  ' "$tmp"
  rm -f "$tmp"
}
jj_version="$(jj_version_on_path)"
if [ -z "$jj_version" ]; then
  echo "error: jj on PATH ($(command -v jj 2>/dev/null || echo none)) did not report a version" >&2
  exit 1
fi

# 2. Install rustup and the pinned workspace toolchain + Intel cross-target.
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain "$RUST_CHANNEL" --component rustfmt,clippy
fi
rustup toolchain install "$RUST_CHANNEL" --component rustfmt,clippy
rustup default "$RUST_CHANNEL"
rustup target add x86_64-apple-darwin

# 3. Install pinned herdr-core (hc) into ~/.local/bin so CI jobs on this image
#    do not need to download it from releases.herdr.dev.
hc_version_on_path() {
  if ! command -v hc >/dev/null 2>&1; then
    return 0
  fi
  local tmp=""
  tmp="$(mktemp)"
  if ! hc --version >"$tmp" 2>/dev/null; then
    rm -f "$tmp"
    return 0
  fi
  if [ "$(wc -c <"$tmp")" -ne "$(LC_ALL=C tr -d '\0' <"$tmp" | wc -c)" ]; then
    rm -f "$tmp"
    return 0
  fi
  awk 'NR == 1 && /^hc [0-9]+\.[0-9]+\.[0-9]+([+-][^ ]*)?$/ { v = $2; sub(/[+-].*$/, "", v); print v }' "$tmp"
  rm -f "$tmp"
}
hc_installed="$(hc_version_on_path)"
if [ -z "$hc_installed" ] || [ "$(printf '%s\n%s\n' "$HC_VERSION" "$hc_installed" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)" != "$HC_VERSION" ]; then
  if [ -L "$HOME/.local/bin/hc" ] && [ ! -e "$HOME/.local/bin/hc" ]; then
    rm -f "$HOME/.local/bin/hc"
  fi
  if [ -L "$HOME/.local/bin/herdr-core" ] && [ ! -e "$HOME/.local/bin/herdr-core" ]; then
    rm -f "$HOME/.local/bin/herdr-core"
  fi
  (
    hc_installer="$(mktemp)"
    trap 'rm -f "$hc_installer"' EXIT
    curl -fsSL --retry 3 https://releases.herdr.dev/core/install.sh -o "$hc_installer"
    HC_VERSION="$HC_VERSION" sh "$hc_installer"
  )
fi
hc_after="$(hc_version_on_path)"
if [ -z "$hc_after" ] || [ "$(printf '%s\n%s\n' "$HC_VERSION" "$hc_after" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)" != "$HC_VERSION" ]; then
  echo "error: hc on PATH is ${hc_after:-missing} ($(command -v hc 2>/dev/null || echo none)), need $HC_VERSION or later" >&2
  exit 1
fi

# 4. Install the GitHub Actions runner binary (unconfigured — configured per ephemeral run).
mkdir -p "$HOME/actions-runner"
cd "$HOME/actions-runner"
curl -sSfL "$RUNNER_URL" -o runner.tar.gz
tar -xzf runner.tar.gz
rm -f runner.tar.gz

echo "Provisioned: $(sw_vers -productName) $(sw_vers -productVersion), $(git --version), jj $jj_version, $(rustc --version), $(sccache --version), hc $hc_after, runner $(./config.sh --version)"
EOF

  echo "==> Stopping $vm cleanly..."
  tart stop "$vm"
  wait "$run_pid" 2>/dev/null || true
  trap - EXIT
}

init_base() {
  need tart
  need curl
  need jq

  echo "==> Cloning $BASE_IMAGE into $BASE_VM..."
  if tart list -q | grep -Fxq "$BASE_VM"; then
    echo "error: VM '$BASE_VM' already exists. Delete it first with: tart delete $BASE_VM" >&2
    echo "       (or run 'provision-base' to update the tools in it without changing its macOS)" >&2
    exit 1
  fi
  tart clone "$BASE_IMAGE" "$BASE_VM"
  tart set "$BASE_VM" --cpu "$VM_CPUS" --memory "$VM_MEM_MB" --disk-size "$VM_DISK_GB"

  provision_vm "$BASE_VM"
  echo "==> Base image '$BASE_VM' is ready."
}

provision_base() {
  need tart
  need curl
  need jq

  if ! tart list -q | grep -Fxq "$BASE_VM"; then
    echo "error: base VM '$BASE_VM' not found. Run: scripts/tart-runner.sh init-base" >&2
    exit 1
  fi
  provision_vm "$BASE_VM"
  echo "==> Base image '$BASE_VM' is up to date. Runners pick it up from their next job."
}

# Remove an idle runner registration from GitHub when stopped early, so the
# workflow router does not see a ghost online runner while GitHub waits for
# heartbeat timeout.
deregister_runner() {
  local rid
  rid="$(gh api "repos/${REPO}/actions/runners?per_page=100" 2>/dev/null |
    jq -r --arg name "$1" '.runners[]? | select(.name == $name and .busy == false) | .id' 2>/dev/null |
    head -1 || true)"
  if [ -n "$rid" ]; then
    gh api -X DELETE "repos/${REPO}/actions/runners/${rid}" >/dev/null 2>&1 || true
  fi
}

# Print a token to register a runner with. Returns LOGIN_REJECTED when GitHub
# does not accept gh's login, which trying again would not change.
#
# GitHub counts what a rejected token asks for as asked without a login, and
# allows 60 of those an hour for every machine behind one address together. Two
# runners retrying with an expired token used them up within minutes, for
# everything else on the network too. Once they are gone it answers "API rate
# limit exceeded" and no longer says that the token is bad; only the hint about
# authenticated requests tells that from the limit of a login that works.
registration_token() {
  local said="" status=0
  { said="$(gh api -X POST "repos/${REPO}/actions/runners/registration-token" --jq .token 2>&1 >&3)" ||
    status=$?; } 3>&1
  [ -z "$said" ] || printf '%s\n' "$said" >&2
  [ "$status" -ne 0 ] || return 0
  case "$status:$said" in
  # gh exits with 4 when it has no login at all.
  4:* | *"(HTTP 401)"* | *"Authenticated requests get a higher rate limit"*) return "$LOGIN_REJECTED" ;;
  esac
  return 1
}

# Wait for the runner script (process $1) to be gone, then remove what it left:
# VM $2 and runner registration $3. Runs in a session of its own, so it outlives
# a closed terminal, Tempest's Stop (a hangup, then SIGKILL to the process group
# 1.5 s later) and SIGKILL, none of which leave the script time to clean up.
reap() {
  local owner="$1" vm="$2" runner_name="$3"
  trap '' HUP INT
  while kill -0 "$owner" 2>/dev/null; do
    sleep 1
  done
  # More than once: a clone under way when the script died may finish late.
  local _
  for _ in 1 2 3 4 5; do
    if tart list --source local -q 2>/dev/null | grep -Fxq "$vm"; then
      tart stop --timeout 5 "$vm" >/dev/null 2>&1 || true
      tart delete "$vm" >/dev/null 2>&1 || true
    fi
    sleep 2
  done
  deregister_runner "$runner_name"
}

run_one_job() {
  local vm="tempest-ci-run-${SLOT}-$$"
  local cache_disk="$CACHE_DIR/slot-${SLOT}.img"
  local runner_name="${RUNNER_PREFIX}-slot${SLOT}-$(date +%s)"
  local run_pid=""
  local reaper_pid=""
  local interrupted=0
  local registering=0

  cleanup_vm() {
    # Nothing to ask GitHub about when it never got as far as registering.
    if [ "$registering" = 1 ]; then
      deregister_runner "$runner_name"
    fi
    tart stop "$vm" >/dev/null 2>&1 || true
    if [ -n "$run_pid" ]; then
      wait "$run_pid" 2>/dev/null || true
    fi
    tart delete "$vm" >/dev/null 2>&1 || true
    if [ -n "$reaper_pid" ]; then
      kill "$reaper_pid" 2>/dev/null || true
      wait "$reaper_pid" 2>/dev/null || true
    fi
  }
  on_signal() {
    interrupted=1
    cleanup_vm
    exit 130
  }
  trap cleanup_vm RETURN
  # Only Ctrl-C is handled here, as it also ends the ssh in the foreground. bash
  # holds any other trap until that ssh ends, so HUP and TERM are left to end the
  # script at once, and the reaper cleans up.
  trap on_signal INT

  /usr/bin/perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
    "$BASH" "$SCRIPT_DIR/tart-runner.sh" __reap "$$" "$vm" "$runner_name" \
    </dev/null >/dev/null 2>&1 &
  reaper_pid=$!

  mkdir -p "$CACHE_DIR" || return 1
  prepare_cache_disk "$cache_disk" || return 1

  echo "==> Requesting ephemeral registration token for $REPO..."
  local reg_token token_status=0
  reg_token="$(registration_token)" || token_status=$?
  if [ "$token_status" -eq "$LOGIN_REJECTED" ]; then
    echo "error: GitHub does not accept this Mac's gh login. Run: gh auth login -h github.com" >&2
    echo "       Then start the runner again." >&2
  fi
  [ "$token_status" -eq 0 ] || return "$token_status"
  if [ -z "$reg_token" ]; then
    echo "error: failed to get registration token (check 'gh auth status' and repo admin rights)" >&2
    return 1
  fi

  echo "==> Cloning $BASE_VM -> $vm (APFS copy-on-write)..."
  tart clone "$BASE_VM" "$vm" || return 1
  tart set "$vm" --cpu "$VM_CPUS" --memory "$VM_MEM_MB" || return 1

  echo "==> Booting ephemeral VM $vm (cache disk $cache_disk)..."
  tart run "$vm" --no-graphics --disk="$cache_disk" &
  run_pid=$!

  local ip
  ip="$(wait_for_vm_ssh "$vm")" || return 1
  echo "==> Registering ephemeral runner '$runner_name' (label: $RUNNER_LABEL) on $ip..."

  local job_status=0
  registering=1
  vm_ssh "$ip" "bash -euo pipefail -s" "$REPO" "$runner_name" "$RUNNER_LABEL" "$reg_token" "$MIN_GIT" <<'EOF' || job_status=$?
REPO="$1"
RUNNER_NAME="$2"
RUNNER_LABEL="$3"
REG_TOKEN="$4"
MIN_GIT="$5"

export PATH="$HOME/.local/bin:/opt/homebrew/bin:$HOME/.cargo/bin:$PATH"

# Refuse to take jobs from an image whose git is too old for the test suite:
# better a clear message here than failing tests in CI.
git_version="$(git --version | awk '{print $3}')"
if [ "$(printf '%s\n%s\n' "$MIN_GIT" "$git_version" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)" != "$MIN_GIT" ]; then
  echo "error: git in the base image is $git_version ($(command -v git)), need $MIN_GIT or later." >&2
  echo "       Run: scripts/tart-runner.sh provision-base" >&2
  exit 78
fi
CACHE="/Volumes/tempest-cache"
cache_mounted() {
  case "$(mount)" in
  *" on $CACHE (apfs,"*) return 0 ;;
  *) return 1 ;;
  esac
}
for _ in $(seq 1 30); do
  cache_mounted && break
  sleep 1
done
if ! cache_mounted; then
  echo "warning: the cache disk did not mount; this job builds without a cache." >&2
  echo "         If it keeps happening, delete the slot's .img file on the host." >&2
elif [ ! -w "$CACHE" ]; then
  echo "warning: $(id -un) cannot write to the cache disk; this job builds without a cache." >&2
else
  mkdir -p "$CACHE/sccache" "$CACHE/cargo"
  touch "$CACHE/.metadata_never_index"
  export SCCACHE_DIR="$CACHE/sccache"
  export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-20G}"
  export CARGO_HOME="$CACHE/cargo"
fi

cd "$HOME/actions-runner"
./config.sh \
  --url "https://github.com/${REPO}" \
  --token "$REG_TOKEN" \
  --name "$RUNNER_NAME" \
  --labels "$RUNNER_LABEL" \
  --ephemeral \
  --unattended \
  --replace

# Not on this script's stdin, which holds the lines after it.
run_status=0
./run.sh </dev/null || run_status=$?
# Write the caches out before the VM is stopped, which may not wait for it.
cd "$HOME"
if cache_mounted; then
  diskutil unmount force "$CACHE" >/dev/null || true
fi
# 255 is ssh's own, for a lost connection.
[ "$run_status" -ne 255 ] || run_status=1
exit "$run_status"
EOF
  if [ "$job_status" -eq 255 ]; then
    echo "warning: lost contact with $vm: it crashed, restarted or stopped answering. A job it was running is lost." >&2
  fi
  if [ "$job_status" -ne 0 ]; then
    return "$job_status"
  fi
  echo "==> Job complete on $runner_name; destroying ephemeral VM $vm..."
  [ "$interrupted" = 0 ]
}

run_loop() {
  need tart
  need gh
  need jq
  need lsof

  local once=0
  if [ "${1:-}" = "--once" ]; then
    once=1
  fi

  if ! tart list -q | grep -Fxq "$BASE_VM"; then
    echo "error: base VM '$BASE_VM' not found. Run: scripts/tart-runner.sh init-base" >&2
    exit 1
  fi

  if [ "$once" = 1 ]; then
    local once_status=0
    run_one_job || once_status=$?
    # Set by run_one_job; it would fire again as this function returns.
    trap - RETURN
    return "$once_status"
  fi

  local delay="$RETRY_FIRST"
  while true; do
    local status=0 started="$SECONDS"
    run_one_job || status=$?
    # Set by run_one_job, which has cleaned up: Ctrl-C during the wait below
    # only has to end the script.
    trap - RETURN INT
    # One that failed after running for a while is not failing over and over.
    if [ "$status" -eq 0 ] || [ $((SECONDS - started)) -ge "$RETRY_LONGEST" ]; then
      delay="$RETRY_FIRST"
    fi
    if [ "$status" -eq "$LOGIN_REJECTED" ]; then
      echo "error: stopping the runner loop until gh is logged in again." >&2
      exit "$LOGIN_REJECTED"
    elif [ "$status" -eq 78 ]; then
      # The base image is unfit (git too old): retrying would only fail again.
      echo "error: stopping the runner loop until the base image is updated." >&2
      exit 78
    elif [ "$status" -ne 0 ]; then
      echo "warning: runner iteration exited with status $status; retrying in ${delay}s..." >&2
      sleep "$delay"
      delay=$((delay * 2))
      [ "$delay" -le "$RETRY_LONGEST" ] || delay="$RETRY_LONGEST"
    else
      sleep 2
    fi
  done
}

cleanup_all() {
  need tart
  local found=0
  while IFS= read -r vm; do
    case "$vm" in
    tempest-ci-run-*)
      found=1
      echo "Removing leftover ephemeral VM: $vm"
      tart stop "$vm" >/dev/null 2>&1 || true
      tart delete "$vm" || true
      ;;
    esac
  done < <(tart list -q)
  if [ "$found" = 0 ]; then
    echo "No leftover tempest-ci-run-* VMs found."
  fi
}

case "${1:-}" in
init-base) init_base ;;
provision-base) provision_base ;;
run)
  shift
  run_loop "$@"
  ;;
cleanup) cleanup_all ;;
__reap) # internal: see reap()
  shift
  reap "$@"
  ;;
*)
  echo "Usage: $0 {init-base|provision-base|run [--once]|cleanup}" >&2
  exit 2
  ;;
esac
