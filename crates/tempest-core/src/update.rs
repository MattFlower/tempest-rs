//! Keeping a released Tempest up to date: finding the latest release on
//! GitHub, downloading it, checking that it is ours, and putting it in
//! place of the running app once that has quit.
//!
//! The latest release is looked up in [`DESCRIPTION`], a file attached to
//! every release, and not with GitHub's API: the API allows 60 anonymous
//! requests an hour for everything behind one address, so anything else on
//! the network could use them up and leave Tempest unable to check.
//!
//! Nothing here is new machinery. The release's `Tempest.zip` is fetched
//! with `curl`, unpacked with `ditto`, and checked three ways before it is
//! used: its SHA-256 against the release's `SHA256SUMS` (or, for a release
//! made before that file was published, the digest GitHub gives for the
//! asset), its code signature with `codesign`, which must name Tempest's
//! team, and Gatekeeper's verdict with `spctl`, which also requires it to
//! be notarised. The bundle is replaced by a small shell script that waits
//! for the app to quit, checks the signature once more, and swaps the two.
//!
//! Every function that runs a program blocks: call them off the main
//! thread.

use std::cmp::Ordering;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::process::run_with_timeout;

/// Where releases are published.
pub const REPOSITORY: &str = "MattFlower/tempest-rs";
/// The Apple team whose Developer ID signs every release.
pub const TEAM_ID: &str = "24P9P34MKT";
/// The bundle identifier of a released Tempest.
pub const BUNDLE_ID: &str = "com.tempest.app";
/// The release asset an update is made from.
pub const ARCHIVE: &str = "Tempest.zip";
/// The release asset that lists every other asset's SHA-256.
pub const CHECKSUMS: &str = "SHA256SUMS";
/// The release asset that describes the release it is attached to, which
/// `scripts/release_feed.py` writes for the release workflow.
pub const DESCRIPTION: &str = "latest.json";
/// Moves the place releases are looked up, for trying the updater
/// against a release file of one's own (`file://` works). What is found
/// there must still be signed by [`TEAM_ID`].
pub const FEED_ENV: &str = "TEMPEST_UPDATE_FEED";
/// What Homebrew users are told to run instead.
pub const BREW_UPGRADE: &str = "brew upgrade --cask tempest";

/// The version of this build.
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the worktree version is a version")
}

/// A version as releases are tagged: `1.2.3`, with an optional `v` in
/// front and an optional pre-release part (`1.2.3-beta.1`). Build
/// metadata after `+` is ignored, as semver says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// The dot-separated parts after `-`; empty for a release.
    pub pre: Vec<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = core.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse::<u64>().ok())
                .flatten()
        });
        let (major, minor, patch) = (numbers.next()??, numbers.next()??, numbers.next()??);
        if numbers.next().is_some() {
            return None;
        }
        let pre: Vec<String> = match pre {
            Some(pre) => pre.split('.').map(str::to_owned).collect(),
            None => Vec::new(),
        };
        let valid = |part: &String| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if !pre.iter().all(valid) {
            return None;
        }
        Some(Version { major, minor, patch, pre })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    /// Semver precedence: numbers first; a pre-release comes before its
    /// release; pre-release parts compare numerically when both are
    /// numbers, numbers before words, and a longer list after its prefix.
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A file attached to a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// The SHA-256 GitHub computed for it, in lowercase hex, if it gave one.
    pub sha256: Option<String>,
}

/// A published release, as its [`DESCRIPTION`] has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    /// The release notes, in Markdown.
    pub notes: String,
    /// The release's page on GitHub.
    pub page: String,
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|asset| asset.name == name)
    }

    /// Whether this release is newer than `current`. Pre-releases are
    /// never offered: GitHub's "latest" never is one, and a feed that says
    /// otherwise is not followed.
    pub fn is_newer_than(&self, current: &Version) -> bool {
        !self.version.is_prerelease() && self.version > *current
    }
}

/// Read the description of a release: its [`DESCRIPTION`], or what GitHub's
/// API says of it (`GET /repos/{owner}/{repo}/releases/latest`), which has
/// the same fields and more.
pub fn parse_release(json: &str) -> Result<Release, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("not a release: {error}"))?;
    if let Some(message) = value.get("message").and_then(Value::as_str)
        && value.get("tag_name").is_none()
    {
        return Err(format!("GitHub said: {message}"));
    }
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "the release has no tag".to_owned())?
        .to_owned();
    if value.get("draft").and_then(Value::as_bool) == Some(true) {
        return Err(format!("{tag} is a draft"));
    }
    if value.get("prerelease").and_then(Value::as_bool) == Some(true) {
        return Err(format!("{tag} is a pre-release"));
    }
    let version = Version::parse(&tag).ok_or_else(|| format!("{tag} is not a version"))?;
    let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    let name = asset.get("name")?.as_str()?.to_owned();
                    let url = asset.get("browser_download_url")?.as_str()?.to_owned();
                    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
                    let sha256 = asset
                        .get("digest")
                        .and_then(Value::as_str)
                        .and_then(|digest| digest.strip_prefix("sha256:"))
                        .filter(|hex| is_sha256(hex))
                        .map(str::to_ascii_lowercase);
                    Some(Asset { name, url, size, sha256 })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release { tag, version, notes: text("body"), page: text("html_url"), assets })
}

fn is_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The SHA-256 a checksums file (`shasum -a 256` output: the hash, two
/// spaces or a space and `*`, the name) gives for `name`.
pub fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, rest) = line.trim().split_once(char::is_whitespace)?;
        let file = rest.trim_start().trim_start_matches('*');
        (file == name && is_sha256(hash)).then(|| hash.to_ascii_lowercase())
    })
}

/// The SHA-256 of a file, in lowercase hex.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// How this copy of Tempest was put where it is, which decides whether it
/// may replace itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallSource {
    /// A development build (Tempest Dev): never updated.
    Development,
    /// Not running from an app bundle (`cargo run`, `target/…`).
    NotBundled,
    /// Installed by the Homebrew cask, which keeps track of the version:
    /// `brew upgrade --cask tempest` updates it.
    Homebrew,
    /// Run from where macOS moved it to run it (App Translocation): there
    /// is nothing to replace.
    NotInstalled,
    /// The folder it is in cannot be written to by this user.
    ReadOnly,
    /// Installed from the download or the install script: it updates itself.
    Direct,
    /// Released build on a platform without self-update (Linux): checks for
    /// newer releases and notifies the user without downloading or replacing
    /// the binary.
    NotifyOnly,
}

impl InstallSource {
    pub fn updates_itself(&self) -> bool {
        *self == InstallSource::Direct
    }

    /// Whether this installation checks GitHub for newer releases.
    pub fn checks_for_updates(&self) -> bool {
        matches!(self, InstallSource::Direct | InstallSource::Homebrew | InstallSource::NotifyOnly)
    }

    /// Why a check would find nothing to do, for the user.
    pub fn explanation(&self) -> &'static str {
        match self {
            InstallSource::Development => "Development builds of Tempest do not update themselves.",
            InstallSource::NotBundled => {
                "This Tempest is not running from an app bundle, so it cannot update itself."
            }
            InstallSource::Homebrew => {
                "Tempest was installed with Homebrew. Run `brew upgrade --cask tempest` to update it."
            }
            InstallSource::NotInstalled => {
                "Tempest is running from a temporary location macOS moved it to. Move it to the Applications folder to have it update itself."
            }
            InstallSource::ReadOnly => {
                "Tempest cannot write to the folder it is in (a disk image, or a folder you do not own), so it cannot update itself. Install it with the install script, or move it to the Applications folder."
            }
            InstallSource::Direct => "Tempest updates itself.",
            InstallSource::NotifyOnly => {
                "Tempest checks for new releases and shows a notice when one is out. Self-update is not available on this platform yet."
            }
        }
    }
}

/// The app bundle an executable is in: `X.app` for `X.app/Contents/MacOS/x`.
pub fn bundle_of(executable: &Path) -> Option<PathBuf> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_bundle = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension().is_some_and(|extension| extension == "app");
    is_bundle.then(|| bundle.to_path_buf())
}

/// Where Homebrew may keep its record of the cask.
pub fn caskroom_candidates() -> Vec<PathBuf> {
    let mut prefixes: Vec<PathBuf> = std::env::var_os("HOMEBREW_PREFIX")
        .map(PathBuf::from)
        .into_iter()
        .chain(["/opt/homebrew".into(), "/usr/local".into()])
        .collect();
    prefixes.dedup();
    prefixes.into_iter().map(|prefix| prefix.join("Caskroom/tempest")).collect()
}

/// Decide how a bundle was installed, from facts gathered by the caller.
///
/// `cask_installed` is whether Homebrew has the `tempest` cask; the cask
/// puts the app at `/Applications/Tempest.app` (its default `appdir`) or
/// `~/Applications/Tempest.app` (with `--appdir=~/Applications`), so a
/// copy anywhere else was put there some other way.
pub fn install_source(
    bundle: Option<&Path>,
    release_build: bool,
    cask_installed: bool,
    home: &Path,
    parent_writable: bool,
) -> InstallSource {
    if !release_build {
        return InstallSource::Development;
    }
    let Some(bundle) = bundle else {
        return InstallSource::NotBundled;
    };
    // Run from where macOS copied it to run it. (A disk image is a
    // read-only folder, below.)
    if bundle.to_string_lossy().contains("/AppTranslocation/") {
        return InstallSource::NotInstalled;
    }
    let cask_places =
        [PathBuf::from("/Applications/Tempest.app"), home.join("Applications/Tempest.app")];
    if cask_installed && cask_places.iter().any(|place| place == bundle) {
        return InstallSource::Homebrew;
    }
    if !parent_writable {
        return InstallSource::ReadOnly;
    }
    InstallSource::Direct
}

/// How the running app was installed, and its bundle.
pub fn detect_install_source() -> (InstallSource, Option<PathBuf>) {
    if !cfg!(target_os = "macos") {
        let source = if crate::config::is_release() {
            InstallSource::NotifyOnly
        } else {
            InstallSource::Development
        };
        return (source, None);
    }
    let bundle = std::env::current_exe()
        .ok()
        .map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe))
        .and_then(|exe| bundle_of(&exe));
    let cask_installed = caskroom_candidates().iter().any(|dir| dir.is_dir());
    let writable = bundle.as_deref().and_then(Path::parent).is_some_and(is_writable);
    let source = install_source(
        bundle.as_deref(),
        crate::config::is_release(),
        cask_installed,
        &crate::config::home_dir(),
        writable,
    );
    (source, bundle)
}

/// Whether this user may create and remove entries in a folder.
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".tempest-write-test-{}", std::process::id()));
    match std::fs::create_dir(&probe) {
        Ok(()) => {
            let _ = std::fs::remove_dir(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Where releases are looked up, and what they must be.
#[derive(Clone, Debug)]
pub struct Feed {
    /// The address of the latest release's description.
    pub latest: String,
    pub team_id: String,
    pub bundle_id: String,
}

/// Where the latest release's [`DESCRIPTION`] is. GitHub redirects this to
/// the file, and does not count it against the API's limit.
fn latest_description() -> String {
    format!("https://github.com/{REPOSITORY}/releases/latest/download/{DESCRIPTION}")
}

impl Default for Feed {
    fn default() -> Self {
        Feed {
            latest: std::env::var(FEED_ENV).unwrap_or_else(|_| latest_description()),
            team_id: TEAM_ID.to_owned(),
            bundle_id: BUNDLE_ID.to_owned(),
        }
    }
}

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

fn run(command: &[&str], timeout: Duration) -> Result<crate::process::Ran, String> {
    let owned: Vec<String> = command.iter().map(|part| (*part).to_owned()).collect();
    let ran = run_with_timeout(&owned, None, None, None, timeout)
        .ok_or_else(|| format!("{} could not be started", command[0]))?;
    if ran.timed_out {
        return Err(format!("{} took too long", command[0]));
    }
    Ok(ran)
}

fn last_line(ran: &crate::process::Ran) -> String {
    let said = if ran.stderr.trim().is_empty() { &ran.stdout } else { &ran.stderr };
    said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default().trim().to_owned()
}

/// Fetch an address with curl: to a file, or into a string.
fn curl(address: &str, to: Option<&Path>, timeout: Duration) -> Result<String, String> {
    let curl_bin = if cfg!(target_os = "macos") { "/usr/bin/curl" } else { "curl" };
    let mut command = vec![
        curl_bin,
        "--fail-with-body",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https,file",
        "--max-time",
    ];
    let seconds = timeout.as_secs().to_string();
    command.push(&seconds);
    command.extend(["-H", "Accept: application/vnd.github+json", "-A", "Tempest-Updater"]);
    let output;
    if let Some(to) = to {
        output = to.to_string_lossy().into_owned();
        command.extend(["-o", &output]);
    }
    command.push(address);
    let ran = run(&command, timeout + Duration::from_secs(5))?;
    if ran.exit_code != Some(0) {
        // GitHub says why in the body (a rate limit, most often).
        let said = serde_json::from_str::<Value>(&ran.stdout)
            .ok()
            .and_then(|body| body.get("message").and_then(Value::as_str).map(str::to_owned));
        return Err(match said {
            Some(message) => format!("GitHub said: {message}"),
            None => format!("could not fetch {address}: {}", last_line(&ran)),
        });
    }
    Ok(ran.stdout)
}

/// The latest release.
pub fn fetch_latest(feed: &Feed) -> Result<Release, String> {
    parse_release(&curl(&feed.latest, None, CHECK_TIMEOUT)?)
}

/// A release downloaded, unpacked and checked, waiting to be put in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    pub version: Version,
    /// The unpacked `Tempest.app`.
    pub app: PathBuf,
    /// The folder everything was downloaded into, removed once it is used.
    pub dir: PathBuf,
}

fn cache_root() -> PathBuf {
    if cfg!(target_os = "macos") {
        crate::config::home_dir().join("Library/Caches").join(BUNDLE_ID)
    } else if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        && xdg.is_absolute()
    {
        xdg.join("tempest")
    } else {
        crate::config::home_dir().join(".cache/tempest")
    }
}

/// Where downloads wait to be installed.
pub fn updates_dir() -> PathBuf {
    cache_root().join("Updates")
}

/// What the last swap said, kept outside [`updates_dir`] so that clearing
/// old downloads does not lose it.
pub fn swap_log() -> PathBuf {
    cache_root().join("update.log")
}

/// Why the last swap did not happen, from its log: `None` when it worked
/// or said nothing.
pub fn swap_failure(log: &str) -> Option<String> {
    let last = log.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    if last.starts_with("updated ") {
        return None;
    }
    Some(last.strip_prefix("not updated: ").unwrap_or(last).to_owned())
}

/// Remove downloads of this version or older, which are of no more use.
/// A newer one is left: a swap may still be reading it.
pub fn clear_old_downloads(dir: &Path, current: &Version) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let newer =
            Version::parse(&name.to_string_lossy()).is_some_and(|version| version > *current);
        if !newer {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Download a release's archive into `dir/<version>`, check it and unpack
/// it. Nothing is left behind when a check fails.
pub fn download(release: &Release, feed: &Feed, dir: &Path) -> Result<Staged, String> {
    let archive =
        release.asset(ARCHIVE).ok_or_else(|| format!("{} has no {ARCHIVE}", release.tag))?;
    let expected = match release.asset(CHECKSUMS) {
        Some(sums) => checksum_for(&curl(&sums.url, None, CHECK_TIMEOUT)?, ARCHIVE)
            .ok_or_else(|| format!("{CHECKSUMS} of {} does not list {ARCHIVE}", release.tag))?,
        None => archive
            .sha256
            .clone()
            .ok_or_else(|| format!("{} publishes no checksum for {ARCHIVE}", release.tag))?,
    };
    let into = dir.join(release.version.to_string());
    let _ = std::fs::remove_dir_all(&into);
    std::fs::create_dir_all(&into)
        .map_err(|error| format!("could not create {}: {error}", into.display()))?;
    let staged = (|| {
        let zip = into.join(ARCHIVE);
        curl(&archive.url, Some(&zip), DOWNLOAD_TIMEOUT)?;
        let actual =
            sha256_file(&zip).map_err(|error| format!("could not read the download: {error}"))?;
        if actual != expected {
            return Err(format!("the download's SHA-256 is {actual}, not {expected}"));
        }
        let unpacked = into.join("unpacked");
        let ran = run(
            &["/usr/bin/ditto", "-x", "-k", &zip.to_string_lossy(), &unpacked.to_string_lossy()],
            TOOL_TIMEOUT,
        )?;
        if ran.exit_code != Some(0) {
            return Err(format!("could not unpack the download: {}", last_line(&ran)));
        }
        let _ = std::fs::remove_file(&zip);
        let app = unpacked.join("Tempest.app");
        verify_bundle(&app, &feed.team_id, &feed.bundle_id, Some(&release.version))?;
        Ok(Staged { version: release.version.clone(), app, dir: into.clone() })
    })();
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(&into);
    }
    staged
}

/// Read one key of a bundle's Info.plist.
fn info_value(app: &Path, key: &str) -> Option<String> {
    let plist = app.join("Contents/Info.plist");
    let ran = run(
        &["/usr/bin/plutil", "-extract", key, "raw", "-o", "-", &plist.to_string_lossy()],
        TOOL_TIMEOUT,
    )
    .ok()?;
    (ran.exit_code == Some(0)).then(|| ran.stdout.trim().to_owned())
}

/// The team that signed a bundle, as `codesign` reports it; `None` when
/// it is not signed, and `"not set"` when it is signed ad hoc.
pub fn signing_team(app: &Path) -> Option<String> {
    let ran =
        run(&["/usr/bin/codesign", "-dv", "--verbose=2", &app.to_string_lossy()], TOOL_TIMEOUT)
            .ok()?;
    if ran.exit_code != Some(0) {
        return None;
    }
    ran.stderr.lines().find_map(|line| line.strip_prefix("TeamIdentifier=").map(str::to_owned))
}

/// Check that a bundle is an intact Tempest signed by `team_id`, that
/// Gatekeeper would open it, and, when given, that it is `version`.
pub fn verify_bundle(
    app: &Path,
    team_id: &str,
    bundle_id: &str,
    version: Option<&Version>,
) -> Result<(), String> {
    let path = app.to_string_lossy();
    if !app.join("Contents/Info.plist").is_file() {
        return Err(format!("{path} is not an app bundle"));
    }
    let identifier = info_value(app, "CFBundleIdentifier").unwrap_or_default();
    if identifier != bundle_id {
        return Err(format!("the app's identifier is {identifier:?}, not {bundle_id}"));
    }
    if let Some(version) = version {
        let found = info_value(app, "CFBundleShortVersionString").unwrap_or_default();
        if Version::parse(&found).as_ref() != Some(version) {
            return Err(format!("the app says it is version {found:?}, not {version}"));
        }
    }
    let ran = run(&["/usr/bin/codesign", "--verify", "--deep", "--strict", &path], TOOL_TIMEOUT)?;
    if ran.exit_code != Some(0) {
        return Err(format!("its signature is not valid: {}", last_line(&ran)));
    }
    match signing_team(app) {
        Some(team) if team == team_id => {}
        Some(team) => return Err(format!("it is signed by team {team}, not {team_id}")),
        None => return Err("it is not signed".to_owned()),
    }
    let ran =
        run(&["/usr/sbin/spctl", "--assess", "--type", "execute", "-vv", &path], TOOL_TIMEOUT)?;
    if ran.exit_code != Some(0) {
        return Err(format!("Gatekeeper refuses it: {}", last_line(&ran)));
    }
    // With assessments turned off, spctl accepts anything and names no
    // source: notarisation was not checked, so the update is not used.
    if !ran.stderr.lines().any(|line| line.trim() == "source=Notarized Developer ID") {
        return Err(
            "Gatekeeper did not confirm that Apple notarised it (are assessments turned off?)"
                .to_owned(),
        );
    }
    Ok(())
}

/// The script that puts a staged bundle in place once the app has quit:
/// `sh -c SWAP_SCRIPT tempest-update PID NEW TARGET TEAM RELAUNCH`.
///
/// It waits (up to two minutes) for PID to end, then takes the lock
/// `.TARGET-NAME.lock` beside TARGET, which the install script takes too,
/// so two installs never interleave. It refuses if Tempest was opened
/// again from TARGET meanwhile, checks NEW's signature and team again (it
/// waited in a folder this user can write to), copies it beside TARGET so
/// the last step is a rename on one volume, moves TARGET aside, renames the
/// copy into its place, and only then removes the old one. A failure puts
/// TARGET back, and the copy is never moved into a TARGET that is there
/// again. With RELAUNCH=1 it opens the new app. Its last line is
/// `updated TARGET` or `not updated: why`.
pub const SWAP_SCRIPT: &str = r#"set -u
pid=$1 new=$2 target=$3 team=$4 relaunch=$5
fail() { echo "not updated: $*"; exit 1; }
waited=0
while kill -0 "$pid" 2>/dev/null; do
    waited=$((waited + 1))
    [ "$waited" -le 1200 ] || fail "Tempest did not quit within two minutes"
    sleep 0.1
done
parent=$(dirname "$target")
name=$(basename "$target")
lock="$parent/.$name.lock"
waited=0
until mkdir "$lock" 2>/dev/null; do
    if [ -n "$(find "$lock" -maxdepth 0 -mmin +10 2>/dev/null)" ]; then rm -rf "$lock"; continue; fi
    waited=$((waited + 1))
    [ "$waited" -le 1200 ] || fail "another installation of Tempest was under way"
    sleep 0.1
done
trap 'rm -rf "$lock"' EXIT
if ps -axo comm= | grep -Fxq "$target/Contents/MacOS/tempest-app"; then
    fail "Tempest was opened again before it could be updated"
fi
codesign --verify --deep --strict "$new" || fail "the update's signature is not valid"
codesign -dv "$new" 2>&1 | grep -qx "TeamIdentifier=$team" || fail "the update is not signed by $team"
incoming="$parent/.$name.incoming.$$"
outgoing="$parent/.$name.outgoing.$$"
rm -rf "$incoming"
ditto "$new" "$incoming" || { rm -rf "$incoming"; fail "could not copy the update beside $target"; }
if [ -e "$target" ] && ! mv "$target" "$outgoing"; then rm -rf "$incoming"; fail "could not move $target aside"; fi
if [ -e "$target" ] || ! mv "$incoming" "$target"; then
    rm -rf "$incoming"
    if [ -e "$target" ]; then rm -rf "$outgoing"; elif [ -e "$outgoing" ]; then mv "$outgoing" "$target"; fi
    fail "could not put the update in place"
fi
rm -rf "$outgoing"
echo "updated $target"
if [ "$relaunch" = 1 ]; then open "$target"; fi
exit 0
"#;

/// The command that runs [`SWAP_SCRIPT`]. Paths are arguments, never part
/// of the script.
pub fn swap_command(
    pid: u32,
    staged: &Path,
    target: &Path,
    team_id: &str,
    relaunch: bool,
) -> Vec<String> {
    vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        SWAP_SCRIPT.to_owned(),
        "tempest-update".to_owned(),
        pid.to_string(),
        staged.to_string_lossy().into_owned(),
        target.to_string_lossy().into_owned(),
        team_id.to_owned(),
        if relaunch { "1" } else { "0" }.to_owned(),
    ]
}

/// Start the swap and leave it running: it outlives this process, which
/// it waits for. What it says goes to `log`, replacing what was there.
pub fn spawn_swap(command: &[String], log: &Path) -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};
    let (program, arguments) =
        command.split_first().ok_or_else(|| std::io::Error::other("no command"))?;
    // Only this swap's words, so its last line says how it ended.
    let out = std::fs::File::create(log)?;
    let mut building = Command::new(program);
    building.args(arguments).stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // Its own group, so nothing sent to the app's group reaches it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut building, 0);
    building.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text} should parse"))
    }

    #[test]
    fn versions_are_read_as_tags_write_them() {
        assert_eq!(v("0.27.0"), Version { major: 0, minor: 27, patch: 0, pre: vec![] });
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v(" v1.2.3+build.5 "), v("1.2.3"));
        assert_eq!(v("1.2.3-beta.1").pre, vec!["beta", "1"]);
        assert_eq!(v("1.2.3-beta.1").to_string(), "1.2.3-beta.1");
        for bad in
            ["", "1", "1.2", "1.2.3.4", "1.x.3", "v", "1.2.3-", "1.2.3-a..b", "-1.2.3", "1.2.+3"]
        {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn versions_compare_by_semver_precedence() {
        let ordered = [
            "0.9.9",
            "0.27.0-alpha",
            "0.27.0-alpha.1",
            "0.27.0-alpha.beta",
            "0.27.0-beta",
            "0.27.0-beta.2",
            "0.27.0-beta.11",
            "0.27.0-rc.1",
            "0.27.0",
            "0.27.1",
            "0.28.0",
            "1.0.0",
            "10.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("1.0.0").cmp(&v("v1.0.0")), Ordering::Equal);
        assert!(current_version() >= v("0.27.0"));
    }

    fn release_json(tag: &str, extra: &str) -> String {
        format!(
            r#"{{
                "tag_name": "{tag}", "draft": false, "prerelease": false,
                "html_url": "https://github.com/MattFlower/tempest-rs/releases/tag/{tag}",
                "body": "Added:\n- Things",
                {extra}
                "assets": [
                    {{"name": "Tempest.dmg", "size": 28030495,
                      "digest": "sha256:e77e0045337b10b7fbe6f6f1d2bb4ff113c8b056a259ccff5ba0fad2f1cbf632",
                      "browser_download_url": "https://github.com/MattFlower/tempest-rs/releases/download/{tag}/Tempest.dmg"}},
                    {{"name": "Tempest.zip", "size": 23676427,
                      "digest": "sha256:1B6BC24164B59BA791AF8EE2CF59F3C861B6C185737A174C315786E5D40B77F6",
                      "browser_download_url": "https://github.com/MattFlower/tempest-rs/releases/download/{tag}/Tempest.zip"}},
                    {{"name": "odd", "browser_download_url": "x", "digest": "md5:abc"}},
                    {{"size": 3}}
                ]
            }}"#
        )
    }

    #[test]
    fn a_release_is_read_from_githubs_description() {
        let release = parse_release(&release_json("v0.27.0", "")).unwrap();
        assert_eq!(release.tag, "v0.27.0");
        assert_eq!(release.version, v("0.27.0"));
        assert_eq!(release.notes, "Added:\n- Things");
        assert!(release.page.ends_with("/tag/v0.27.0"));
        assert_eq!(release.assets.len(), 3, "an asset without a name or address is skipped");
        let zip = release.asset(ARCHIVE).unwrap();
        assert_eq!(zip.size, 23676427);
        assert_eq!(
            zip.sha256.as_deref(),
            Some("1b6bc24164b59ba791af8ee2cf59f3c861b6c185737a174c315786e5d40b77f6")
        );
        assert_eq!(release.asset("odd").unwrap().sha256, None, "only a SHA-256 digest counts");
        assert!(release.asset(CHECKSUMS).is_none());

        assert!(release.is_newer_than(&v("0.26.9")));
        assert!(!release.is_newer_than(&v("0.27.0")));
        assert!(!release.is_newer_than(&v("0.28.0")));
        assert!(release.is_newer_than(&v("0.27.0-rc.1")));
    }

    /// The API refuses everyone behind an address once 60 anonymous requests
    /// an hour have come from it, whoever made them.
    #[test]
    fn the_latest_release_is_not_looked_up_with_githubs_api() {
        assert_eq!(
            latest_description(),
            "https://github.com/MattFlower/tempest-rs/releases/latest/download/latest.json"
        );
    }

    #[test]
    fn drafts_prereleases_errors_and_junk_are_refused() {
        assert!(parse_release(&release_json("v0.28.0", r#""prerelease": true,"#)).is_err());
        assert!(parse_release(&release_json("v0.28.0", r#""draft": true,"#)).is_err());
        assert!(parse_release(&release_json("nightly", "")).unwrap_err().contains("not a version"));
        let limited = r#"{"message": "API rate limit exceeded", "documentation_url": "x"}"#;
        assert_eq!(parse_release(limited).unwrap_err(), "GitHub said: API rate limit exceeded");
        assert!(parse_release("<html>").is_err());
        // A pre-release that came in anyway is never offered.
        let mut odd = parse_release(&release_json("v0.28.0", "")).unwrap();
        odd.version = v("0.28.0-beta.1");
        assert!(!odd.is_newer_than(&v("0.27.0")));
    }

    #[test]
    fn checksums_are_found_by_file_name() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  Tempest.dmg\n{b} *Tempest.zip\nnothing here\nabc  short\n");
        assert_eq!(checksum_for(&sums, "Tempest.dmg"), Some(a));
        assert_eq!(checksum_for(&sums, "Tempest.zip"), Some("b".repeat(64)));
        assert_eq!(checksum_for(&sums, "short"), None);
        assert_eq!(checksum_for(&sums, "Tempest"), None);
    }

    #[test]
    fn a_files_sha256_is_computed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "abc").unwrap();
        assert_eq!(
            sha256_file(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_last_swaps_failure_is_read_from_its_log() {
        assert_eq!(swap_failure(""), None);
        assert_eq!(swap_failure("updated /Applications/Tempest.app\n"), None);
        assert_eq!(
            swap_failure("updated /A\nnot updated: Tempest did not quit within two minutes\n\n"),
            Some("Tempest did not quit within two minutes".to_owned())
        );
        assert_eq!(swap_failure("codesign: odd\n"), Some("codesign: odd".to_owned()));
    }

    #[test]
    fn old_downloads_are_cleared_and_newer_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["0.26.0", "0.27.0", "0.28.0", "junk"] {
            std::fs::create_dir_all(dir.path().join(name).join("unpacked")).unwrap();
        }
        clear_old_downloads(dir.path(), &v("0.27.0"));
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["0.28.0"]);
        clear_old_downloads(&dir.path().join("missing"), &v("0.27.0"));
    }

    #[test]
    fn the_bundle_of_an_executable_is_found() {
        assert_eq!(
            bundle_of(Path::new("/Applications/Tempest.app/Contents/MacOS/tempest-app")),
            Some(PathBuf::from("/Applications/Tempest.app"))
        );
        assert_eq!(bundle_of(Path::new("/repo/target/release/tempest-app")), None);
        assert_eq!(bundle_of(Path::new("/x/Tempest/Contents/MacOS/tempest-app")), None);
        assert_eq!(bundle_of(Path::new("tempest-app")), None);
    }

    #[test]
    fn how_tempest_was_installed_decides_whether_it_updates_itself() {
        let home = Path::new("/Users/me");
        let at = |path: &str| Some(PathBuf::from(path));
        let source = |bundle: Option<PathBuf>, release, cask, writable| {
            install_source(bundle.as_deref(), release, cask, home, writable)
        };
        let applications = at("/Applications/Tempest.app");
        assert_eq!(source(applications.clone(), false, false, true), InstallSource::Development);
        assert_eq!(source(None, true, false, true), InstallSource::NotBundled);
        assert_eq!(source(applications.clone(), true, false, true), InstallSource::Direct);
        assert_eq!(source(applications.clone(), true, true, true), InstallSource::Homebrew);
        assert_eq!(
            source(at("/Users/me/Applications/Tempest.app"), true, true, true),
            InstallSource::Homebrew
        );
        // The cask is installed, but this copy was put somewhere else.
        assert_eq!(
            source(at("/Users/me/bin/Tempest.app"), true, true, true),
            InstallSource::Direct
        );
        // A disk image cannot be written to; another volume can.
        assert_eq!(
            source(at("/Volumes/Tempest/Tempest.app"), true, false, false),
            InstallSource::ReadOnly
        );
        assert_eq!(
            source(at("/Volumes/Work/Apps/Tempest.app"), true, false, true),
            InstallSource::Direct
        );
        assert_eq!(
            source(
                at("/private/var/folders/x/AppTranslocation/ABC/d/Tempest.app"),
                true,
                false,
                true
            ),
            InstallSource::NotInstalled
        );
        assert_eq!(source(applications, true, false, false), InstallSource::ReadOnly);
        assert!(InstallSource::Direct.updates_itself());
        assert!(!InstallSource::Homebrew.updates_itself());
        assert!(InstallSource::Homebrew.explanation().contains(BREW_UPGRADE));
    }

    #[test]
    fn the_swap_command_passes_paths_as_arguments() {
        let command = swap_command(
            42,
            Path::new("/c/new $(x)/Tempest.app"),
            Path::new("/A/Tempest.app"),
            TEAM_ID,
            true,
        );
        assert_eq!(command[..2], ["/bin/sh", "-c"]);
        assert_eq!(command[2], SWAP_SCRIPT);
        assert_eq!(
            command[3..],
            ["tempest-update", "42", "/c/new $(x)/Tempest.app", "/A/Tempest.app", TEAM_ID, "1"]
        );
    }

    /// A small bundle signed ad hoc (team "not set"), saying `marker`.
    #[cfg(target_os = "macos")]
    fn fake_bundle(at: &Path, marker: &str) {
        std::fs::create_dir_all(at.join("Contents/MacOS")).unwrap();
        std::fs::write(
            at.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.tempest.app</string>
<key>CFBundleExecutable</key><string>tempest-app</string>
<key>CFBundleShortVersionString</key><string>9.9.9</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
        )
        .unwrap();
        std::fs::copy("/bin/sleep", at.join("Contents/MacOS/tempest-app")).unwrap();
        std::fs::create_dir_all(at.join("Contents/Resources")).unwrap();
        std::fs::write(at.join("Contents/Resources/marker"), marker).unwrap();
        let signed = std::process::Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(at)
            .output()
            .unwrap();
        assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_bundle_signed_by_anyone_else_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Tempest.app");
        fake_bundle(&app, "x");
        assert_eq!(signing_team(&app).as_deref(), Some("not set"));
        let refused = verify_bundle(&app, TEAM_ID, BUNDLE_ID, Some(&v("9.9.9"))).unwrap_err();
        assert!(refused.contains("not 24P9P34MKT"), "{refused}");
        let refused = verify_bundle(&app, TEAM_ID, BUNDLE_ID, Some(&v("1.0.0"))).unwrap_err();
        assert!(refused.contains("not 1.0.0"), "{refused}");
        let refused = verify_bundle(&app, TEAM_ID, "com.other", None).unwrap_err();
        assert!(refused.contains("identifier"), "{refused}");
        // Changed after signing.
        std::fs::write(app.join("Contents/Resources/marker"), "tampered").unwrap();
        let refused = verify_bundle(&app, "not set", BUNDLE_ID, None).unwrap_err();
        assert!(refused.contains("signature"), "{refused}");
        assert!(verify_bundle(&dir.path().join("none.app"), TEAM_ID, BUNDLE_ID, None).is_err());
    }

    #[cfg(target_os = "macos")]
    fn run_swap(waiting_for: u32, new: &Path, target: &Path, team: &str) -> std::process::Output {
        let command = swap_command(waiting_for, new, target, team, false);
        std::process::Command::new(&command[0]).args(&command[1..]).output().unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_waits_for_the_app_then_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) =
            (dir.path().join("staged/Tempest.app"), dir.path().join("Apps/Tempest.app"));
        fake_bundle(&new, "new");
        fake_bundle(&target, "old");
        let mut app = std::process::Command::new("sleep").arg("1").spawn().unwrap();
        let pid = app.id();
        // Reaped as soon as it ends, as launchd reaps the real app: a
        // zombie still answers `kill -0`.
        let reaper = std::thread::spawn(move || app.wait());
        let started = std::time::Instant::now();
        let swapped = run_swap(pid, &new, &target, "not set");
        let _ = reaper.join();
        assert!(swapped.status.success(), "{}", String::from_utf8_lossy(&swapped.stderr));
        assert!(started.elapsed() >= Duration::from_millis(900), "it waited for the app");
        assert_eq!(
            std::fs::read_to_string(target.join("Contents/Resources/marker")).unwrap(),
            "new"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path().join("Apps")).unwrap().collect();
        assert_eq!(left.len(), 1, "nothing is left beside it");
        assert!(new.exists(), "the staged copy is the caller's to remove");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_does_not_replace_a_tempest_opened_again_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) =
            (dir.path().join("staged/Tempest.app"), dir.path().join("Apps/Tempest.app"));
        fake_bundle(&new, "new");
        fake_bundle(&target, "old");
        // The old app, opened again (canonical path, as ps shows it).
        let target = std::fs::canonicalize(&target).unwrap();
        let mut reopened = std::process::Command::new(target.join("Contents/MacOS/tempest-app"))
            .arg("30")
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let swapped = run_swap(999_999, &new, &target, "not set");
        let _ = reopened.kill();
        let _ = reopened.wait();
        assert!(!swapped.status.success());
        assert!(String::from_utf8_lossy(&swapped.stdout).contains("opened again"));
        assert_eq!(
            std::fs::read_to_string(target.join("Contents/Resources/marker")).unwrap(),
            "old"
        );
        let left: Vec<_> = std::fs::read_dir(target.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1, "the lock is given back");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_swap_leaves_the_app_alone_when_the_update_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) =
            (dir.path().join("staged/Tempest.app"), dir.path().join("Apps/Tempest.app"));
        fake_bundle(&new, "new");
        fake_bundle(&target, "old");
        let swapped = run_swap(999_999, &new, &target, TEAM_ID);
        assert!(!swapped.status.success());
        assert!(
            String::from_utf8_lossy(&swapped.stdout)
                .contains("not updated: the update is not signed by")
        );
        assert_eq!(
            std::fs::read_to_string(target.join("Contents/Resources/marker")).unwrap(),
            "old"
        );
        // Tampered with while it waited.
        std::fs::write(new.join("Contents/Resources/marker"), "evil").unwrap();
        let swapped = run_swap(999_999, &new, &target, "not set");
        assert!(!swapped.status.success());
        assert_eq!(
            std::fs::read_to_string(target.join("Contents/Resources/marker")).unwrap(),
            "old"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path().join("Apps")).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_download_whose_checksum_is_wrong_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Tempest.zip");
        std::fs::write(&source, "not the real thing").unwrap();
        let address = format!("file://{}", source.display());
        let release = Release {
            tag: "v9.9.9".into(),
            version: v("9.9.9"),
            notes: String::new(),
            page: String::new(),
            assets: vec![Asset {
                name: ARCHIVE.into(),
                url: address,
                size: 18,
                sha256: Some("0".repeat(64)),
            }],
        };
        let updates = dir.path().join("updates");
        let error = download(&release, &Feed::default(), &updates).unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(!updates.join("9.9.9").exists());

        let mut no_sum = release.clone();
        no_sum.assets[0].sha256 = None;
        assert!(download(&no_sum, &Feed::default(), &updates).unwrap_err().contains("no checksum"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_download_that_matches_but_is_not_signed_by_tempest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("build/Tempest.app");
        fake_bundle(&app, "x");
        let zip = dir.path().join("Tempest.zip");
        let zipped = std::process::Command::new("ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&app)
            .arg(&zip)
            .status()
            .unwrap();
        assert!(zipped.success());
        let sums = dir.path().join("SHA256SUMS");
        std::fs::write(&sums, format!("{}  Tempest.zip\n", sha256_file(&zip).unwrap())).unwrap();
        let asset = |name: &str, path: &Path| Asset {
            name: name.into(),
            url: format!("file://{}", path.display()),
            size: 0,
            sha256: None,
        };
        let release = Release {
            tag: "v9.9.9".into(),
            version: v("9.9.9"),
            notes: String::new(),
            page: String::new(),
            assets: vec![asset(ARCHIVE, &zip), asset(CHECKSUMS, &sums)],
        };
        let updates = dir.path().join("updates");
        let error = download(&release, &Feed::default(), &updates).unwrap_err();
        assert!(error.contains("not 24P9P34MKT"), "{error}");
        assert!(!updates.join("9.9.9").exists());
        // Signed ad hoc and accepted as such, it unpacks; Gatekeeper is
        // what refuses it then.
        let feed = Feed { team_id: "not set".into(), ..Feed::default() };
        // Gatekeeper refuses it, or (with assessments off) does not vouch
        // for its notarisation: refused either way.
        let error = download(&release, &feed, &updates).unwrap_err();
        assert!(error.contains("Gatekeeper"), "{error}");
    }
}
