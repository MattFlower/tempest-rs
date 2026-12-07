//! Getting a language server's binary onto the machine: from npm, from a
//! GitHub release, by way of the user's own toolchain, or by finding one
//! they installed.
//!
//! Everything goes under one directory (`<data>/lsp`), with a manifest of
//! what is installed at which version, so a second run finds it at once.
//! Installing blocks; call it from a background thread.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::recipes::{Extract, Installer as Spec, Recipe};

/// Fetches a URL into a file. Replaceable so tests need no network.
pub type Download = Box<dyn Fn(&str, &Path) -> Result<(), String> + Send + Sync>;

pub struct Installer {
    dir: PathBuf,
    /// The `PATH` to look for `bun`, `npm`, `go` and system servers on.
    search_path: String,
    download: Download,
    /// One install at a time: package managers do not share a directory
    /// well, and a second request for the same server should find the
    /// first one's work.
    lock: Mutex<()>,
}

fn find_on_path(search_path: &str, name: &str) -> Option<PathBuf> {
    search_path.split(':').filter(|dir| !dir.is_empty()).map(|dir| Path::new(dir).join(name)).find(
        |candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        },
    )
}

/// Longer than any download or package install should take.
const HELPER_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);
/// How much of what a helper printed is kept, to say what went wrong.
const HELPER_OUTPUT: u64 = 64 * 1024;

/// Run a helper program to its end. `Err` carries what it printed.
fn run(command: &mut Command, what: &str) -> Result<(), String> {
    run_within(command, what, HELPER_LIMIT)
}

/// The same, with the time it may take: a helper that hangs (a stalled
/// download, a package manager waiting on something) is ended, so that
/// the next install is not kept waiting behind it for ever.
fn run_within(command: &mut Command, what: &str, limit: std::time::Duration) -> Result<(), String> {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    crate::keep_only_standard_descriptors(command);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A group of its own, so that what it starts can be ended with it.
        .process_group(0)
        .spawn()
        .map_err(|error| format!("{what} could not be run: {error}"))?;
    let group = child.id() as libc::pid_t;
    let end_group = move || {
        // SAFETY: a signal to the process group made just above, which
        // is this helper's alone.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    };
    // Read as it is written, so a full pipe never holds the helper up;
    // only the start of it is kept.
    // What it printed is waited for only briefly once it has gone: a
    // program it left behind may hold the pipe open for as long as it likes.
    let gather = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let (done, kept) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.by_ref().take(HELPER_OUTPUT).read_to_end(&mut kept);
                let _ = done.send(String::from_utf8_lossy(&kept).into_owned());
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
        });
        kept
    };
    let stdout = gather(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let stderr = gather(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                end_group();
                let _ = child.wait();
                return Err(format!("{what} took too long and was stopped"));
            }
            Err(error) => return Err(format!("{what} could not be waited for: {error}")),
        }
    };
    // Nothing it started is left running behind it.
    end_group();
    if status.success() {
        return Ok(());
    }
    let grace = std::time::Duration::from_millis(500);
    let (stdout, stderr) = (
        stdout.recv_timeout(grace).unwrap_or_default(),
        stderr.recv_timeout(grace).unwrap_or_default(),
    );
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("(no output)");
    let code = status.code().map_or("signal".to_owned(), |code| code.to_string());
    Err(format!("{what} failed (exit {code}): {detail}"))
}

fn curl(url: &str, to: &Path) -> Result<(), String> {
    let mut command = Command::new("/usr/bin/curl");
    command.args(["--fail", "--silent", "--show-error", "--location", "--output"]).arg(to).arg(url);
    run(&mut command, &format!("Downloading {url}"))
}

impl Installer {
    pub fn new(dir: PathBuf, search_path: String) -> Installer {
        Installer { dir, search_path, download: Box::new(curl), lock: Mutex::new(()) }
    }

    /// Use something other than `curl` to fetch release assets.
    pub fn with_download(mut self, download: Download) -> Installer {
        self.download = download;
        self
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join("manifest.json")
    }

    /// The version recorded for each installed server. A manifest that
    /// cannot be read counts as empty.
    fn manifest(&self) -> BTreeMap<String, String> {
        let Ok(text) = std::fs::read_to_string(self.manifest_path()) else {
            return BTreeMap::new();
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return BTreeMap::new();
        };
        if value["version"] != 1 {
            return BTreeMap::new();
        }
        value["servers"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, version)| Some((name.clone(), version.as_str()?.to_owned())))
            .collect()
    }

    fn record(&self, name: &str, version: &str) -> Result<(), String> {
        let mut servers = self.manifest();
        servers.insert(name.to_owned(), version.to_owned());
        let text = serde_json::to_string_pretty(&json!({ "version": 1, "servers": servers }))
            .map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(self.manifest_path(), text))
            .map_err(|error| format!("Could not write the LSP manifest: {error}"))
    }

    fn installed(&self, recipe: &Recipe, binary: &Path) -> bool {
        recipe.version().is_some_and(|version| {
            self.manifest().get(recipe.name).map(String::as_str) == Some(version)
        }) && binary.is_file()
    }

    /// The path of a recipe's binary, installing it first if need be.
    /// `progress` is told what is happening, for the status popover.
    pub fn resolve(&self, recipe: &Recipe, progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
        match recipe.installer {
            Spec::System { binary } => find_on_path(&self.search_path, binary)
                .ok_or_else(|| format!("{} requires {binary} on PATH; not found.", recipe.name)),
            Spec::Npm { package, version, binary, peers } => {
                let path = self.dir.join("node_modules/.bin").join(binary);
                let _one_at_a_time = self.lock.lock().unwrap();
                if !self.installed(recipe, &path) {
                    progress(&format!("Installing {}…", recipe.name));
                    self.npm_install(package, version, peers)?;
                    if !path.is_file() {
                        return Err(format!(
                            "Install completed but binary not found at {}. Check that {package} actually ships {binary} as a bin entry.",
                            path.display()
                        ));
                    }
                    self.record(recipe.name, version)?;
                }
                Ok(path)
            }
            Spec::Github { repo, tag, assets, extract, binary } => {
                let Some(asset) = assets.here() else {
                    return Err(format!(
                        "{} publishes no build for this machine; install {} yourself and put it on PATH.",
                        recipe.name, recipe.name
                    ));
                };
                let root = self.dir.join("bin").join(recipe.name);
                let path = root.join(binary);
                let _one_at_a_time = self.lock.lock().unwrap();
                if self.installed(recipe, &path) {
                    return Ok(path);
                }
                progress(&format!("Downloading {}@{tag}…", recipe.name));
                match self.github_install(repo, tag, asset, extract, binary, &root) {
                    Ok(()) => {
                        let _ =
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                        self.record(recipe.name, tag)?;
                        Ok(path)
                    }
                    // A new version that cannot be fetched does not take
                    // away the one already here.
                    Err(error) => match self.manifest().get(recipe.name) {
                        Some(previous) if path.is_file() => {
                            progress(&format!(
                                "Couldn't install {}@{tag} ({error}); using installed {previous} for now.",
                                recipe.name
                            ));
                            Ok(path)
                        }
                        _ => Err(error),
                    },
                }
            }
            Spec::Toolchain { version, toolchain, hint, args, env, binary } => {
                let path = self.dir.join(binary);
                let Some(program) = find_on_path(&self.search_path, toolchain) else {
                    let hint = if hint.is_empty() { String::new() } else { format!(" {hint}") };
                    return Err(format!(
                        "{} requires '{toolchain}' on PATH; not found.{hint}",
                        recipe.name
                    ));
                };
                let _one_at_a_time = self.lock.lock().unwrap();
                if !self.installed(recipe, &path) {
                    progress(&format!("Installing {} via {toolchain}…", recipe.name));
                    std::fs::create_dir_all(self.dir.join("bin"))
                        .map_err(|error| error.to_string())?;
                    let install_dir = self.dir.to_string_lossy();
                    let mut command = Command::new(program);
                    command.args(args).current_dir(&self.dir).env("PATH", &self.search_path);
                    for (name, value) in env {
                        command.env(name, value.replace("$LSP_INSTALL_DIR", &install_dir));
                    }
                    run(&mut command, &format!("{toolchain} {}", args.join(" ")))?;
                    if !path.is_file() {
                        return Err(format!(
                            "Install completed but binary not found at {}. Check the recipe's binary path and the toolchain's output dir.",
                            path.display()
                        ));
                    }
                    self.record(recipe.name, version)?;
                }
                Ok(path)
            }
        }
    }

    /// Add a package, and its peers, to Tempest's own `node_modules`, with
    /// whichever of Bun and npm the user has.
    fn npm_install(
        &self,
        package: &str,
        version: &str,
        peers: &[(&str, &str)],
    ) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|error| error.to_string())?;
        let manifest = self.dir.join("package.json");
        if !manifest.exists() {
            let contents = json!({
                "name": "tempest-lsp",
                "private": true,
                "description": "Tempest-managed install root for LSP servers. Edit via Tempest, not by hand.",
            });
            std::fs::write(&manifest, format!("{contents:#}\n"))
                .map_err(|error| error.to_string())?;
        }
        let packages: Vec<String> = std::iter::once((package, version))
            .chain(peers.iter().copied())
            .map(|(package, version)| format!("{package}@{version}"))
            .collect();
        let (program, verb): (PathBuf, &[&str]) = if let Some(bun) =
            find_on_path(&self.search_path, "bun")
        {
            (bun, &["add"])
        } else if let Some(npm) = find_on_path(&self.search_path, "npm") {
            (npm, &["install", "--save-exact", "--no-audit", "--no-fund"])
        } else {
            return Err(format!(
                "Installing {package} needs Bun or npm on PATH; neither was found. Install Node.js (https://nodejs.org) or Bun (https://bun.sh)."
            ));
        };
        let name =
            program.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let mut command = Command::new(&program);
        command
            .args(verb)
            .args(&packages)
            .current_dir(&self.dir)
            .env("PATH", &self.search_path)
            .env("NO_COLOR", "1");
        run(&mut command, &format!("{name} {} {}", verb[0], packages[0]))
    }

    /// Download a release asset and unpack it beside the old install, then
    /// swap the two, so a failure half way leaves the old one in place.
    fn github_install(
        &self,
        repo: &str,
        tag: &str,
        asset: &str,
        extract: Extract,
        binary: &str,
        root: &Path,
    ) -> Result<(), String> {
        let staging = root.with_extension("staging");
        let io = |error: std::io::Error| error.to_string();
        let attempt = || -> Result<(), String> {
            let _ = std::fs::remove_dir_all(&staging);
            std::fs::create_dir_all(&staging).map_err(io)?;
            let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
            let downloaded = staging.join(asset);
            (self.download)(&url, &downloaded)?;
            match extract {
                Extract::None => {
                    if asset != binary {
                        std::fs::rename(&downloaded, staging.join(binary)).map_err(io)?;
                    }
                }
                Extract::Gunzip => {
                    run(Command::new("/usr/bin/gunzip").arg("-f").arg(&downloaded), "gunzip")?;
                    let unpacked = staging.join(asset.strip_suffix(".gz").unwrap_or(asset));
                    if unpacked != staging.join(binary) {
                        std::fs::rename(&unpacked, staging.join(binary)).map_err(io)?;
                    }
                }
                Extract::Untar => {
                    let mut tar = Command::new("/usr/bin/tar");
                    tar.arg("-xzf").arg(&downloaded).arg("-C").arg(&staging);
                    run(&mut tar, "tar")?;
                    std::fs::remove_file(&downloaded).map_err(io)?;
                }
                Extract::Unzip => {
                    let mut unzip = Command::new("/usr/bin/unzip");
                    unzip.args(["-q", "-o"]).arg(&downloaded).arg("-d").arg(&staging);
                    run(&mut unzip, "unzip")?;
                    std::fs::remove_file(&downloaded).map_err(io)?;
                }
            }
            // The program must be the archive's own file: a link out of
            // the archive would have us mark, and run, something else.
            let inside = |path: &Path| {
                matches!(
                    (path.canonicalize(), staging.canonicalize()),
                    (Ok(file), Ok(dir)) if file.starts_with(&dir)
                )
            };
            if staging.join(binary).is_file() && !inside(&staging.join(binary)) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(format!("The archive's {binary} points outside the archive."));
            }
            if !staging.join(binary).is_file() {
                return Err(format!(
                    "Install completed but binary not found at {}. Check that the recipe's 'binary' path matches the archive layout.",
                    root.join(binary).display()
                ));
            }
            let _ = std::fs::remove_dir_all(root);
            std::fs::rename(&staging, root).map_err(io)
        };
        let outcome = attempt();
        if outcome.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_that_hangs_is_stopped_and_one_that_fails_says_why() {
        let started = std::time::Instant::now();
        let mut sleep = Command::new("/bin/sleep");
        sleep.arg("30");
        let stopped = run_within(&mut sleep, "sleep", std::time::Duration::from_millis(200));
        assert_eq!(stopped.unwrap_err(), "sleep took too long and was stopped");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        let mut failing = Command::new("/bin/sh");
        failing.args(["-c", "echo why >&2; exit 3"]);
        assert_eq!(run(&mut failing, "sh").unwrap_err(), "sh failed (exit 3): why");
        // One that leaves something behind holding its output is not waited on.
        let started = std::time::Instant::now();
        let mut leaving = Command::new("/bin/sh");
        leaving.args(["-c", "sleep 30 & echo left >&2; exit 4"]);
        assert_eq!(run(&mut leaving, "sh").unwrap_err(), "sh failed (exit 4): left");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(run(Command::new("/usr/bin/true").arg("x"), "true").is_ok());
    }
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn executable(path: &Path, script: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn quiet(_: &str) {}

    const SYSTEM: Recipe = Recipe {
        name: "jdtls",
        language_ids: &["java"],
        installer: Spec::System { binary: "jdtls" },
        args: &[],
    };

    #[test]
    fn a_system_server_is_found_on_the_path_or_reported_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let installer = Installer::new(dir.path().join("lsp"), bin.to_string_lossy().into_owned());
        assert_eq!(
            installer.resolve(&SYSTEM, &quiet).unwrap_err(),
            "jdtls requires jdtls on PATH; not found."
        );
        executable(&bin.join("jdtls"), "#!/bin/sh\n");
        assert_eq!(installer.resolve(&SYSTEM, &quiet).unwrap(), bin.join("jdtls"));
        // A file that cannot be run is not a program.
        std::fs::set_permissions(bin.join("jdtls"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(installer.resolve(&SYSTEM, &quiet).is_err());
    }

    fn release(
        extract: Extract,
        asset: &'static str,
        binary: &'static str,
        tag: &'static str,
    ) -> Recipe {
        Recipe {
            name: "fake-ls",
            language_ids: &["fake"],
            installer: Spec::Github {
                repo: "o/r",
                tag,
                assets: crate::recipes::Assets::everywhere(asset),
                extract,
                binary,
            },
            args: &[],
        }
    }

    /// A downloader that serves `make(path)` and counts its calls.
    fn serving(
        make: impl Fn(&Path) + Send + Sync + 'static,
    ) -> (Download, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let urls = Arc::new(Mutex::new(Vec::new()));
        let (count, seen) = (calls.clone(), urls.clone());
        let download: Download = Box::new(move |url, to| {
            count.fetch_add(1, Ordering::Relaxed);
            seen.lock().unwrap().push(url.to_owned());
            make(to);
            Ok(())
        });
        (download, calls, urls)
    }

    #[test]
    fn a_release_binary_is_downloaded_once_and_then_found() {
        let dir = tempfile::tempdir().unwrap();
        let (download, calls, urls) =
            serving(|to| std::fs::write(to, "#!/bin/sh\necho hi\n").unwrap());
        let installer =
            Installer::new(dir.path().join("lsp"), String::new()).with_download(download);
        let recipe = release(Extract::None, "fake-macos", "fake-macos", "v1");
        let said = Mutex::new(Vec::new());
        let progress = |line: &str| said.lock().unwrap().push(line.to_owned());

        let path = installer.resolve(&recipe, &progress).unwrap();
        assert_eq!(path, dir.path().join("lsp/bin/fake-ls/fake-macos"));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(
            urls.lock().unwrap()[0],
            "https://github.com/o/r/releases/download/v1/fake-macos"
        );
        assert_eq!(*said.lock().unwrap(), ["Downloading fake-ls@v1…"]);
        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("lsp/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest, json!({ "version": 1, "servers": { "fake-ls": "v1" } }));

        // Again: nothing is fetched.
        assert_eq!(installer.resolve(&recipe, &progress).unwrap(), path);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // A newer pinned version is fetched, and replaces the old.
        let newer = release(Extract::None, "fake-macos", "fake-macos", "v2");
        installer.resolve(&newer, &progress).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(!dir.path().join("lsp/bin/fake-ls.staging").exists());
    }

    #[test]
    fn archives_are_unpacked() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        executable(&source.join("tree/bin/fake"), "#!/bin/sh\n");
        std::fs::write(source.join("tree/main.lua"), "").unwrap();

        // A gzipped binary.
        let gz_source = source.clone();
        let (download, ..) = serving(move |to| {
            let bytes = Command::new("/usr/bin/gzip")
                .arg("-c")
                .arg(gz_source.join("tree/bin/fake"))
                .output()
                .unwrap()
                .stdout;
            std::fs::write(to, bytes).unwrap();
        });
        let installer =
            Installer::new(dir.path().join("gz"), String::new()).with_download(download);
        let path = installer
            .resolve(&release(Extract::Gunzip, "fake-darwin.gz", "fake", "v1"), &quiet)
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "#!/bin/sh\n");

        // A tarball whose launcher needs the files around it.
        let tar_source = source.clone();
        let (download, ..) = serving(move |to| {
            let made = Command::new("/usr/bin/tar")
                .arg("-czf")
                .arg(to)
                .arg("-C")
                .arg(tar_source.join("tree"))
                .arg(".")
                .status()
                .unwrap();
            assert!(made.success());
        });
        let installer =
            Installer::new(dir.path().join("tar"), String::new()).with_download(download);
        let path = installer
            .resolve(&release(Extract::Untar, "fake.tar.gz", "bin/fake", "v1"), &quiet)
            .unwrap();
        assert!(path.is_file());
        assert!(path.parent().unwrap().parent().unwrap().join("main.lua").is_file());
        assert!(
            !dir.path().join("tar/bin/fake-ls/fake.tar.gz").exists(),
            "the archive is not kept"
        );

        // A zip with a directory at its top.
        let zip_source = source.clone();
        let (download, ..) = serving(move |to| {
            let made = Command::new("/usr/bin/zip")
                .arg("-q")
                .arg("-r")
                .arg(to)
                .arg("tree")
                .current_dir(&zip_source)
                .status()
                .unwrap();
            assert!(made.success());
        });
        let installer =
            Installer::new(dir.path().join("zip"), String::new()).with_download(download);
        let path = installer
            .resolve(&release(Extract::Unzip, "fake.zip", "tree/bin/fake", "v1"), &quiet)
            .unwrap();
        assert!(path.is_file());
    }

    #[test]
    fn a_failed_upgrade_keeps_the_version_already_installed() {
        let dir = tempfile::tempdir().unwrap();
        let (download, ..) = serving(|to| std::fs::write(to, "old").unwrap());
        let installer =
            Installer::new(dir.path().join("lsp"), String::new()).with_download(download);
        let old = release(Extract::None, "fake", "fake", "v1");
        let path = installer.resolve(&old, &quiet).unwrap();

        let offline = Installer::new(dir.path().join("lsp"), String::new())
            .with_download(Box::new(|url, _| Err(format!("HTTP 404 downloading {url}"))));
        let said = Mutex::new(Vec::new());
        let newer = release(Extract::None, "fake", "fake", "v2");
        assert_eq!(
            offline.resolve(&newer, &|line| said.lock().unwrap().push(line.to_owned())).unwrap(),
            path
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert!(said.lock().unwrap()[1].ends_with("using installed v1 for now."), "{said:?}");

        // With nothing installed, the failure is the answer.
        let fresh = Installer::new(dir.path().join("fresh"), String::new())
            .with_download(Box::new(|_, _| Err("no network".to_owned())));
        assert_eq!(fresh.resolve(&newer, &quiet).unwrap_err(), "no network");
        // An archive without the binary where the recipe says is an error.
        let (download, ..) = serving(|to| std::fs::write(to, "x").unwrap());
        let wrong = Installer::new(dir.path().join("wrong"), String::new()).with_download(download);
        let error = wrong.resolve(&release(Extract::None, "asset", "asset", "v1"), &quiet);
        assert!(error.is_ok());
        let (download, ..) = serving(|to| std::fs::write(to, "x").unwrap());
        let wrong =
            Installer::new(dir.path().join("wrong2"), String::new()).with_download(download);
        let recipe = Recipe {
            installer: Spec::Github {
                repo: "o/r",
                tag: "v1",
                assets: crate::recipes::Assets::everywhere("a.bin"),
                extract: Extract::Untar,
                binary: "bin/x",
            },
            ..old
        };
        assert!(wrong.resolve(&recipe, &quiet).is_err());
        assert!(!dir.path().join("wrong2/bin/fake-ls.staging").exists());
    }

    #[test]
    fn npm_servers_are_installed_with_bun_or_npm() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let recipe = Recipe {
            name: "ts-ls",
            language_ids: &["typescript"],
            installer: Spec::Npm {
                package: "ts-ls",
                version: "1.2.3",
                binary: "ts-ls",
                peers: &[("typescript", "6.0.3")],
            },
            args: &["--stdio"],
        };
        let installer = Installer::new(dir.path().join("lsp"), bin.to_string_lossy().into_owned());
        let error = installer.resolve(&recipe, &quiet).unwrap_err();
        assert!(error.starts_with("Installing ts-ls needs Bun or npm on PATH"), "{error}");

        // A stand-in npm: records how it was called and makes the bin.
        executable(
            &bin.join("npm"),
            "#!/bin/sh\necho \"$@\" >> calls\n/bin/mkdir -p node_modules/.bin\nprintf '#!/bin/sh\\n' > node_modules/.bin/ts-ls\n",
        );
        let path = installer.resolve(&recipe, &quiet).unwrap();
        assert_eq!(path, dir.path().join("lsp/node_modules/.bin/ts-ls"));
        let calls = std::fs::read_to_string(dir.path().join("lsp/calls")).unwrap();
        assert_eq!(
            calls,
            "install --save-exact --no-audit --no-fund ts-ls@1.2.3 typescript@6.0.3\n"
        );
        assert!(dir.path().join("lsp/package.json").is_file());
        // Installed: the package manager is not run again.
        installer.resolve(&recipe, &quiet).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lsp/calls")).unwrap().lines().count(),
            1
        );

        // Bun is preferred when both are there, and a failure carries its output.
        executable(&bin.join("bun"), "#!/bin/sh\necho 'registry unreachable' >&2\nexit 7\n");
        let other = Recipe { name: "other-ls", ..recipe };
        assert_eq!(
            installer.resolve(&other, &quiet).unwrap_err(),
            "bun add ts-ls@1.2.3 failed (exit 7): registry unreachable"
        );
    }

    #[test]
    fn a_toolchain_builds_into_the_install_directory() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let recipe = Recipe {
            name: "gopls",
            language_ids: &["go"],
            installer: Spec::Toolchain {
                version: "v1",
                toolchain: "go",
                hint: "Install Go.",
                args: &["install", "gopls@v1"],
                env: &[("GOBIN", "$LSP_INSTALL_DIR/bin")],
                binary: "bin/gopls",
            },
            args: &[],
        };
        // The stand-in needs `chmod`; a system directory may hold a real `go`.
        let tools = dir.path().join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let chmod = ["/bin/chmod", "/usr/bin/chmod"].into_iter().find(|p| Path::new(p).is_file());
        std::os::unix::fs::symlink(chmod.unwrap(), tools.join("chmod")).unwrap();
        let installer = Installer::new(
            dir.path().join("lsp"),
            format!("{}:{}", bin.display(), tools.display()),
        );
        assert_eq!(
            installer.resolve(&recipe, &quiet).unwrap_err(),
            "gopls requires 'go' on PATH; not found. Install Go."
        );
        // A stand-in `go` that puts its output where GOBIN says.
        executable(
            &bin.join("go"),
            "#!/bin/sh\nprintf '#!/bin/sh\\n' > \"$GOBIN/gopls\"\nchmod +x \"$GOBIN/gopls\"\n",
        );
        let path = installer.resolve(&recipe, &quiet).unwrap();
        assert_eq!(path, dir.path().join("lsp/bin/gopls"));
        assert!(path.is_file());
        assert_eq!(installer.manifest()["gopls"], "v1");
    }

    #[test]
    fn an_unreadable_manifest_counts_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let installer = Installer::new(dir.path().to_owned(), String::new());
        assert!(installer.manifest().is_empty());
        std::fs::write(dir.path().join("manifest.json"), "{ not json").unwrap();
        assert!(installer.manifest().is_empty());
        std::fs::write(dir.path().join("manifest.json"), r#"{"version":2,"servers":{"a":"1"}}"#)
            .unwrap();
        assert!(installer.manifest().is_empty());
        std::fs::write(
            dir.path().join("manifest.json"),
            r#"{"version":1,"servers":{"a":"1","b":5}}"#,
        )
        .unwrap();
        assert_eq!(installer.manifest(), BTreeMap::from([("a".to_owned(), "1".to_owned())]));
    }
}
