# Self-Hosted Apple Silicon Runners (Tart Ephemeral VMs) & `sccache`

GitHub's free-tier `macos-latest` runner provides **3 vCPUs** and **7 GB RAM**.
An Apple Silicon Mac mini or MacBook Pro has **3–5× more CPU cores**, faster
unified memory, and a persistent local SSD cache — cutting macOS CI and release
builds dramatically without paying for larger GitHub runners.

Because `tempest-rs` is a **public open-source repository** and your personal
Macs are also used for other work, the workflows use two safeguards:

1. **Trusted-events-only security gate**: self-hosted runners are **never** used
   for fork pull requests. Only `push` to `main`, `v*` release tags, manual
   `workflow_dispatch`, and same-repo PR branches (pushed by a maintainer) are
   eligible.
2. **Automatic fallback to `macos-latest`**: a fast `route` job (~3–5s on
   `ubuntu-latest`) coordinates across concurrent CI and Release runs by
   waiting briefly (up to 15s, never canceling waiting runs) if an older active
   run is currently routing, then checks how many `tempest-macos` runners are
   online and idle, subtracts any already-queued `tempest-macos` jobs from
   other active runs, and falls back automatically to `macos-latest` when no
   spare slot is available.
   - If **1** Mac runner slot is available: the heaviest job (`test` in CI,
     `build-macos` in Release) runs on your Mac while sibling jobs run in
     parallel on `macos-latest`.
   - If **2+** Mac runner slots are available: both `test` and `lint` (or
     `build-macos` and `test`) run in parallel on your Macs.
   - If **0** Mac runner slots are available (or `ENABLE_SELF_HOSTED_MACOS` is
     unset, or any API probe fails): everything runs on `macos-latest` with
     `Swatinem/rust-cache@v2` + `sccache` (`SCCACHE_GHA_ENABLED=true`).

---

## Why Tart VMs instead of Docker or bare-metal runners?

macOS cannot run native macOS Docker containers. **[Tart](https://tart.run/)**
(Cirrus Labs' open-source CLI on Apple's `Virtualization.framework`) is the
macOS equivalent of build containers:

- **Ephemeral & isolated**: each CI job clones a clean base macOS VM via APFS
  copy-on-write (~1 second, minimal extra disk), runs exactly one job
  (`--ephemeral`), and deletes the VM immediately afterward. CI jobs never
  touch your host keychain, home directory, or personal files.
- **Persistent SSD build cache**: each runner slot has a disk image on the host
  (`~/.cache/tempest-ci-runner/slot-1.img`, `slot-2.img`, …) holding `sccache/`
  and `cargo/` crate downloads, and it is the only thing of the host's attached
  to the VM — so builds stay warm across ephemeral VMs without
  downloading/uploading gigabyte tarballs over GitHub's network cache. See
  [The cache disks](#the-cache-disks).
- **Apple EULA**: Apple allows up to **2 concurrent macOS VMs** per physical
  Apple Silicon Mac.

---

## One-Time GitHub Repository Setup

Nothing routes to self-hosted runners until you explicitly enable both items
below in **Repository → Settings → Secrets and variables → Actions**:

1. **Secret `RUNNER_PROBE_TOKEN`**: a fine-grained Personal Access Token scoped
   **only** to `MattFlower/tempest-rs` with a single permission:
   - **Administration: Read-only** (required by GitHub's
     `GET /repos/{owner}/{repo}/actions/runners` endpoint; `GITHUB_TOKEN` cannot
     read runner status).
2. **Variable `ENABLE_SELF_HOSTED_MACOS`**: set to `true` once at least one
   Mac runner is ready. Set it back to `false` (or delete it) at any time to
   disable self-hosted routing globally.

---

## Setting Up a Mac (Mac mini or Laptop)

### 1. Install prerequisites on the Mac

```sh
brew trust openai/tools
brew install openai/tools/tart gh jq
gh auth login   # needs repo admin scope to mint short-lived runner registration tokens
```

### 2. Build the golden base VM image (one-time per Mac, ~5–10 min)

From a checkout of `tempest-rs`:

```sh
# Defaults: 6 vCPUs, 12 GB RAM, 80 GB sparse disk.
# Tune for the machine (e.g., 8 CPUs / 16 GB on a 24+ GB Mac mini, or 4 CPUs / 8 GB on a laptop):
TEMPEST_TART_CPUS=6 TEMPEST_TART_MEM_MB=12288 scripts/tart-runner.sh init-base
```

This pulls `ghcr.io/cirruslabs/macos-tahoe-xcode:latest` (override with
`TEMPEST_TART_SOURCE`), installs Homebrew's `git`, `jj`, the pinned Rust toolchain
from `rust-toolchain.toml` (plus `rustfmt`, `clippy`, and
`x86_64-apple-darwin`), `sccache`, the pinned `herdr-core` (`hc`, from
`scripts/install-hc.sh --version`), and the GitHub Actions ARM64 runner binary.

The host must run the same macOS as the image or a later one: Tart cannot
boot a guest newer than its host.

Release builds run on these VMs, so the image's Xcode is the SDK the shipped
app links against. Keep it current with the macOS you develop on; the
deployment target (`LSMinimumSystemVersion` in `scripts/bundle.sh`) does not
depend on it.

**Why Homebrew's git:** Apple's `/usr/bin/git` (2.39 on the Sequoia image)
fails several `tempest-core` tests. The job's `PATH` puts `/opt/homebrew/bin`
first, and each job refuses to register if `git` is older than 2.54
(`TEMPEST_RUNNER_MIN_GIT`), with a message telling you to run
`provision-base`.

### 3. Run an ephemeral runner

- **On a laptop (on-demand when plugged in / spare capacity)**:
  ```sh
  scripts/tart-runner.sh run
  ```
  Press `Ctrl-C` anytime to stop cleanly and destroy the ephemeral VM (or pass
  `--once` to handle a single job and exit).

  Pressing Stop in Tempest, closing the terminal or killing the script works
  too: a watcher process outlives it, deletes the VM a few seconds later and
  removes the idle runner from GitHub. A job in progress is lost either way.

- **On a Mac mini (2 concurrent slots for parallel `lint` + `test` or `build-macos` + `test`)**:
  Run two terminals or two LaunchAgents with `TEMPEST_RUNNER_SLOT=1` and
  `TEMPEST_RUNNER_SLOT=2` (for example, 4–6 vCPUs each on a 10–14 core Mac
  mini):
  ```sh
  TEMPEST_RUNNER_SLOT=1 TEMPEST_TART_CPUS=5 TEMPEST_TART_MEM_MB=10240 scripts/tart-runner.sh run
  TEMPEST_RUNNER_SLOT=2 TEMPEST_TART_CPUS=5 TEMPEST_TART_MEM_MB=10240 scripts/tart-runner.sh run
  ```
  If the Mac mini is also used interactively, prefix the command with
  `nice -n 10` so desktop apps always stay snappy.

- **When it cannot start a runner**: the script waits 10 seconds and tries
  again, then twice as long after each failure in a row, up to 10 minutes. If
  GitHub does not accept the Mac's `gh` login (an expired or revoked token), it
  stops with exit status 77. Run `gh auth login -h github.com` and start it
  again.

  It stops because GitHub counts a rejected token's requests as anonymous, and
  allows only 60 of those an hour for all the machines behind one address. A
  runner that kept trying would use them up for the whole network. For the same
  reason, a LaunchAgent for it should not have `KeepAlive` set to restart it
  whatever its exit status.

- **Cleanup** (if a Mac rebooted or lost power mid-job):
  ```sh
  scripts/tart-runner.sh cleanup
  ```

### The cache disks

The script creates a slot's disk image the first time the slot runs, so the
first jobs on a new slot build without a cache. An image can grow to 40 GB
(`TEMPEST_TART_CACHE_DISK_GB`, read only when it is created) and takes only the
space it has used. `TEMPEST_TART_CACHE_DIR` puts the images in another folder;
an external APFS drive is fine. To start over, delete the slot's `.img` while
its runner is stopped.

**Do not go back to sharing a folder (`tart run --dir`).** The caches used to be
in one, and the parallel reads and writes of a build in it crashed the guest's
kernel (macOS 26.6.2, in `com.apple.driver.AppleVirtIO`) in about one job in
eleven (TEM-121). The signs of it:

- GitHub fails the job about 10 minutes after it started with "The self-hosted
  runner lost communication with the server", and has no log for it.
- The VM has restarted: `sysctl kern.boottime` in it is later than the start of
  the job, and `/Library/Logs/DiagnosticReports/.contents.panic` says why.

The runner script notices a restarted VM within seconds, says it lost contact
with it, and moves on to a fresh one. The job it was running has to be run again.

Before the disks, the folder held `sccache/` and `cargo-slot-*/`. Nothing reads
those now; delete them to get the space back.

### Updating the base image

When `rust-toolchain.toml` or the pinned `hc` version changes, or to bring
git, `jj`, `sccache` and the runner binary up to date, update the golden image in
place (jobs already running keep their own clone; new jobs get the update):

```sh
scripts/tart-runner.sh provision-base
```

To move to a newer macOS or Xcode image (or after changing
`TEMPEST_TART_SOURCE`), rebuild it from scratch:

```sh
tart delete tempest-ci-base
scripts/tart-runner.sh init-base
```

---

## Local Developer `sccache` Setup (Optional, No Repo Changes Needed)

You can also share compiled dependency crates across git worktrees and branches
on your own dev machines (Linux and macOS):

```sh
# macOS
brew install sccache
# Arch Linux / Omarchy
sudo pacman -S sccache
```

Add to `~/.cargo/config.toml`:

```toml
[build]
rustc-wrapper = "sccache"
```

Check cache hit rates anytime with `sccache --show-stats`. (Cargo still uses
incremental compilation for workspace crates locally, while `sccache` caches
all ~350 dependency crates across every worktree.)
