//! Where the repositories a user adds come from, besides a folder already
//! on this Mac: a clone of one at some address, one of theirs on GitHub, or
//! a new one made there.
//!
//! Everything here runs `git`, `jj` or `gh` and blocks. None of it needs the
//! [`WorktreeManager`](crate::worktree::WorktreeManager), whose lock should
//! not be held for as long as a clone can take: add the clone to it after.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::config::home_dir;
use crate::pr::{Tools, parse_github_remote, pr_gh as gh, pr_gh_error as gh_error};
use crate::types::VcsType;
use crate::url_utils::{host_of, repo_name_from_url};

/// How many repositories GitHub is asked for: the most one request returns.
pub const GITHUB_REPO_LIMIT: usize = 100;

/// How long to wait before each further try at cloning a repository that was
/// made a moment ago: GitHub can answer that it is not there yet.
pub const NEW_REPO_PAUSES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// What to clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// An address, or `owner/repo` on GitHub.
    Existing(String),
    /// One to make on GitHub first: `name` or `organization/name`.
    New { name: String, private: bool },
}

/// A repository to put on this Mac, as the user asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneRequest {
    pub source: Source,
    /// Where to, as typed: see [`clone_target`].
    pub path: String,
    pub vcs: VcsType,
    /// With jj: keep a `.git` beside `.jj`, for tools that want one.
    pub colocate: bool,
}

/// A clone that was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cloned {
    pub path: PathBuf,
    /// As in [`CloneError`]: set when it was made on GitHub first.
    pub created: Option<String>,
}

impl Cloned {
    /// What to say when it could not be added to Tempest: that it is there.
    pub fn not_added(&self, error: &str) -> String {
        let place = self.path.display();
        let made = match &self.created {
            Some(created) => {
                format!("{} is on GitHub now, and cloned", without_credentials(created, created))
            }
            None => "The repository was cloned".to_owned(),
        };
        format!(
            "{made} to {place}, but could not be added: {error}\n\
             Add repository → Existing Folder… adds it from there."
        )
    }
}

/// Why there is no clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneError {
    pub message: String,
    /// The repository that was made on GitHub before it went wrong, as
    /// [`Source::Existing`] takes it, or by its name alone when `gh` did not
    /// say where it is. It is not to be made again.
    pub created: Option<String>,
}

impl std::fmt::Display for CloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(created) = &self.created {
            let created = without_credentials(created, created);
            write!(f, "{created} is on GitHub now, but was not added. ")?;
        }
        f.write_str(&self.message)
    }
}

impl From<String> for CloneError {
    fn from(message: String) -> Self {
        CloneError { message, created: None }
    }
}

impl CloneRequest {
    /// What the clone's folder is called. An error if what was typed names
    /// no repository, or none that can be made.
    pub fn folder(&self) -> Result<String, String> {
        match &self.source {
            Source::Existing(address) if address.trim().is_empty() => {
                Err("Give the repository's name or address".to_owned())
            }
            Source::Existing(address) => Ok(folder_name(address)),
            Source::New { name, .. } => new_repo_folder(name),
        }
    }

    /// Clone it, made on GitHub first if it is new, and return where it is.
    /// A new one that cannot be cloned is tried again after each of `pauses`
    /// ([`NEW_REPO_PAUSES`]).
    pub fn run(&self, tools: &Tools, pauses: &[Duration]) -> Result<Cloned, CloneError> {
        let target = clone_target(&self.path, &self.folder()?)?;
        // Before anything is made on GitHub: a place that cannot be written
        // to is found out here.
        let staging = Staging::beside(&target)?;
        let clone = |address: &str| {
            staging.clone(tools, self.vcs, &clone_address(tools, address), self.colocate, &target)
        };
        let created = match &self.source {
            Source::Existing(address) => {
                clone(address)?;
                None
            }
            Source::New { name, private } => {
                let created = create_github_repo(tools, name, *private)?;
                let mut cloned = clone(&created);
                for pause in pauses {
                    if cloned.is_ok() {
                        break;
                    }
                    std::thread::sleep(*pause);
                    cloned = clone(&created);
                }
                match cloned {
                    Ok(()) => Some(created),
                    Err(message) => return Err(CloneError { message, created: Some(created) }),
                }
            }
        };
        Ok(Cloned { path: target, created })
    }
}

// --- Cloning ---

/// What the folder of a clone of `address` is called. A folder's name is seen
/// and kept, so a URL gives it nothing that can be a secret: not its user and
/// password, nor what follows a `?` or `#`. That goes for any scheme, since
/// git can be told of new ones (`insteadOf`) and takes `https::https://…`.
/// Only a place on this Mac is all name, whatever is in it.
fn folder_name(address: &str) -> String {
    let url = address.trim().split_once("://").filter(|(scheme, _)| {
        let on_disk = scheme.contains('/')
            || scheme.rsplit(':').next().is_some_and(|last| last.eq_ignore_ascii_case("file"));
        !on_disk
    });
    let Some((_, rest)) = url else {
        return repo_name_from_url(address);
    };
    let place = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = place.split_once('/').unwrap_or((place, ""));
    let host = authority.rsplit('@').next().unwrap_or_default();
    repo_name_from_url(&format!("{host}/{path}"))
}

/// The folder a clone is to be put in, which is not there yet: what the user
/// typed, or `~/tempest/repos/<name>` when that is nothing. A folder that is
/// there already (one chosen with Browse, say) is where the clone goes
/// *into*, under the repository's own name.
fn clone_target(typed: &str, name: &str) -> Result<PathBuf, String> {
    let typed = typed.trim();
    let target = if typed.is_empty() {
        home_dir().join("tempest/repos").join(name)
    } else {
        let folder = match typed.strip_prefix('~') {
            Some("") => home_dir(),
            Some(rest) if rest.starts_with('/') => home_dir().join(rest.trim_start_matches('/')),
            _ => PathBuf::from(typed),
        };
        if folder.is_absolute() && folder.is_dir() { folder.join(name) } else { folder }
    };
    // One place, said in full: a relative path would be one thing to us and
    // another to the tool, and a `..` in it could name a directory that is
    // already someone's.
    let plain = target.is_absolute()
        && target
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && target.file_name().is_some();
    if !plain {
        return Err(format!(
            "Give the whole path of a new folder, without “..”: {}",
            target.display()
        ));
    }
    not_there(&target)?;
    Ok(target)
}

fn not_there(target: &Path) -> Result<(), String> {
    if target.exists() {
        return Err(format!("Path already exists: {}", target.display()));
    }
    Ok(())
}

/// A folder of our own beside where a clone is to go, removed when dropped.
/// The clone is made in it and moved to its place when it is whole, so that
/// one that fails leaves nothing of ours behind, and nothing that was there
/// is ever removed.
struct Staging {
    dir: PathBuf,
}

impl Staging {
    fn beside(target: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = target.parent().unwrap_or(Path::new("/"));
        let name = format!(
            ".tempest-clone-{}-{}-{}",
            std::process::id(),
            crate::time::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = parent.join(name);
        // Made here and not found here, so it is no other clone's.
        std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::create_dir(&dir))
            .map_err(|error| format!("Cannot put a clone in {}: {error}", parent.display()))?;
        Ok(Staging { dir })
    }

    /// Clone `address`, as [`clone_address`] gave it, and move it to `target`.
    fn clone(
        &self,
        tools: &Tools,
        vcs: VcsType,
        address: &str,
        colocate: bool,
        target: &Path,
    ) -> Result<(), String> {
        if address.is_empty() || address.starts_with('-') {
            return Err("That is not a repository's address".to_owned());
        }
        let clone = self.dir.join("clone");
        // What an earlier try left.
        let _ = std::fs::remove_dir_all(&clone);
        let place = clone.to_string_lossy();
        let (tool, args): (_, Vec<&str>) = match vcs {
            VcsType::Jj => {
                let flag = if colocate { "--colocate" } else { "--no-colocate" };
                (&tools.jj, vec!["git", "clone", flag, "--", address, &place])
            }
            VcsType::Git => (&tools.git, vec!["clone", "--", address, &place]),
        };
        let inherited = std::env::var("GIT_CONFIG_COUNT").ok();
        let env = clone_env(tools, address, inherited.as_deref());
        let env: Vec<(&str, &str)> =
            env.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
        // Run beside the target and not in our own folder: an address can be
        // a path from there.
        let beside = target.parent().unwrap_or(Path::new("/"));
        let output = tool
            .output_with_env(&args, beside, &env)
            .map_err(|error| without_credentials(&error.0, address))?;
        if output.code != 0 {
            let said = if output.stderr.is_empty() { output.stdout } else { output.stderr };
            return Err(format!(
                "Clone failed (exit {}):\n{}",
                output.code,
                without_credentials(said.trim(), address)
            ));
        }
        // Not over anything that has appeared there meanwhile.
        not_there(target)?;
        std::fs::rename(&clone, target)
            .map_err(|error| format!("Could not put the clone in place: {error}"))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `text`, which may quote `address`, without the password or token that an
/// address can carry: it is shown to the user, and stays on screen.
fn without_credentials(text: &str, address: &str) -> String {
    let Some((_, rest)) = address.split_once("://") else {
        return text.to_owned();
    };
    let (rest, extra) = match rest.find(['?', '#']) {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let mut text = text.to_owned();
    // Each by itself: a `#` part is not sent, so what went wrong can be told
    // with the query and without it. The `#` part goes first, since it can
    // have the query's text in it, and never the other way round.
    let (query, fragment) = extra.split_at(extra.find('#').unwrap_or(extra.len()));
    for part in [fragment, query] {
        if part.len() > 1 {
            text = text.replace(part, "");
        }
    }
    if let Some((user, _)) = authority.rsplit_once('@') {
        text = text.replace(&format!("{user}@"), "");
    }
    text
}

/// The address to clone for what was typed: `owner/repo` is a repository on
/// github.com, reached the way the user told `gh` to (SSH or HTTPS). Anything
/// else is an address already; one on github.com is spelled as git and `gh`
/// know that server.
fn clone_address(tools: &Tools, typed: &str) -> String {
    let typed = typed.trim();
    if is_github_slug(typed) {
        let args = ["config", "get", "git_protocol", "--host", "github.com"];
        let ssh =
            gh(tools, &args).is_ok_and(|output| output.code == 0 && output.stdout.trim() == "ssh");
        return if ssh {
            format!("git@github.com:{typed}.git")
        } else {
            format!("https://github.com/{typed}.git")
        };
    }
    if on_github_over_https(typed)
        && let Some((_, rest)) = typed.split_once("://")
    {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let user = authority.rsplit_once('@').map_or(String::new(), |(user, _)| format!("{user}@"));
        return format!("https://{user}github.com/{path}");
    }
    typed.to_owned()
}

/// Whether an address is on github.com over HTTPS, on its usual port.
fn on_github_over_https(address: &str) -> bool {
    let Some((scheme, rest)) = address.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let port = authority.rsplit('@').next().and_then(|host| host.split_once(':'));
    scheme.eq_ignore_ascii_case("https")
        && host_of(address).is_some_and(|host| host.eq_ignore_ascii_case("github.com"))
        && port.is_none_or(|(_, port)| port == "443")
}

/// What a clone runs with. There is no terminal to ask for a password in, so
/// git is told not to try. For GitHub over HTTPS it may ask `gh` for the
/// user's sign-in, after any helper of the user's own: a private repository
/// `gh` can list can then be cloned too. jj runs git, so this reaches both.
///
/// `inherited` is how many settings Tempest's own environment has for git
/// (`GIT_CONFIG_COUNT`): ours comes after them.
fn clone_env(tools: &Tools, address: &str, inherited: Option<&str>) -> Vec<(String, String)> {
    let mut env = vec![("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned())];
    if on_github_over_https(address)
        && let Some(gh) = tools.gh.resolved_path()
    {
        let count: usize = inherited.and_then(|count| count.trim().parse().ok()).unwrap_or(0);
        env.extend([
            ("GIT_CONFIG_COUNT".to_owned(), (count + 1).to_string()),
            (format!("GIT_CONFIG_KEY_{count}"), "credential.https://github.com.helper".to_owned()),
            // Git gives this to a shell, which finds gh's path in the
            // environment: a path in the command would need quoting.
            (
                format!("GIT_CONFIG_VALUE_{count}"),
                "!\"$TEMPEST_CLONE_GH\" auth git-credential".to_owned(),
            ),
            ("TEMPEST_CLONE_GH".to_owned(), gh.to_string_lossy().into_owned()),
        ]);
    }
    env
}

// --- GitHub ---

/// A repository on GitHub the user can clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubRepo {
    /// `owner/repo`.
    pub slug: String,
    pub description: String,
    pub private: bool,
}

/// Whether `text` is `owner/repo` as GitHub names them. Unlike an issue's
/// repository, one may begin with a dot (`owner/.github`).
fn is_github_slug(text: &str) -> bool {
    text.split_once('/').is_some_and(|(owner, repo)| is_owner_name(owner) && is_repo_name(repo))
}

fn is_owner_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

fn is_repo_name(text: &str) -> bool {
    !text.is_empty()
        && text != "."
        && text != ".."
        && !text.starts_with('-')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// The user's repositories on github.com, and those of others and of
/// organizations they work on: the last [`GITHUB_REPO_LIMIT`] pushed to.
/// Not on whichever server `gh` would ask by itself (`GH_HOST`), since
/// `owner/repo` is cloned from github.com.
pub fn list_github_repos(tools: &Tools) -> Result<Vec<GithubRepo>, String> {
    let path = format!("user/repos?sort=pushed&per_page={GITHUB_REPO_LIMIT}");
    let output = gh(tools, &["api", "--hostname", "github.com", &path])?;
    if output.code != 0 {
        return Err(gh_error(&output, "Could not list your GitHub repositories."));
    }
    parse_github_repos(&output.stdout)
        .ok_or_else(|| "Could not read the list of repositories from GitHub.".to_owned())
}

fn parse_github_repos(stdout: &str) -> Option<Vec<GithubRepo>> {
    let Value::Array(items) = serde_json::from_str(stdout).ok()? else {
        return None;
    };
    let repo = |item: &Value| {
        Some(GithubRepo {
            slug: item["full_name"].as_str().filter(|slug| is_github_slug(slug))?.to_owned(),
            description: item["description"].as_str().unwrap_or_default().to_owned(),
            private: item["private"].as_bool() == Some(true),
        })
    };
    Some(items.iter().filter_map(repo).collect())
}

/// Those whose name or description has `query` in it, in the same order.
pub fn filter_github_repos<'a>(repos: &'a [GithubRepo], query: &str) -> Vec<&'a GithubRepo> {
    let query = query.trim().to_lowercase();
    repos
        .iter()
        .filter(|repo| {
            repo.slug.to_lowercase().contains(&query)
                || repo.description.to_lowercase().contains(&query)
        })
        .collect()
}

/// The folder name for a repository to be made on GitHub as `name`, or
/// `organization/name`; an error if it cannot be called that.
fn new_repo_folder(name: &str) -> Result<String, String> {
    let repo = match name.split_once('/') {
        Some((owner, repo)) if is_owner_name(owner) => repo,
        Some(_) => return Err("That is not the name of a GitHub organization or user".to_owned()),
        None => name,
    };
    if repo.is_empty() {
        return Err("Give the repository a name".to_owned());
    }
    if !is_repo_name(repo) {
        return Err("A repository's name can have letters, digits, “-”, “_” and “.” in it, and cannot begin with “-”".to_owned());
    }
    Ok(repo_name_from_url(repo))
}

/// Make a repository on GitHub and return what [`Source::Existing`] takes
/// for it. `name` is one [`new_repo_folder`] accepts. It begins with a README, so
/// that there is a commit for worktrees to start from.
fn create_github_repo(tools: &Tools, name: &str, private: bool) -> Result<String, CloneError> {
    let visibility = if private { "--private" } else { "--public" };
    let output = gh(tools, &["repo", "create", name, visibility, "--add-readme"])?;
    if output.code != 0 {
        return Err(gh_error(&output, "Could not create the repository on GitHub.").into());
    }
    // gh prints the new repository's page.
    let page = output.stdout.lines().map(str::trim).rfind(|line| line.starts_with("https://"));
    page.map(|page| parse_github_remote(page).unwrap_or_else(|| page.to_owned()))
        .or_else(|| name.contains('/').then(|| name.to_owned()))
        .ok_or_else(|| CloneError {
            message: "gh did not say where it is: choose it from your repositories, or give its \
                      address."
                .to_owned(),
            created: Some(name.to_owned()),
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::{AppConfig, PathResolver};

    /// A folder of a test's own, by its real path.
    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    fn script(path: &Path, body: &str) -> Option<String> {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(path.to_string_lossy().into_owned())
    }

    /// The tools, with `body` standing in for `gh`: nothing here may reach
    /// the developer's own GitHub account.
    fn tools(root: &Path, body: &str) -> Tools {
        let gh_path = script(&root.join("fake gh"), body);
        let resolver = PathResolver::with_search_path(std::env::var("PATH").unwrap_or_default());
        Tools::new(&AppConfig { gh_path, ..Default::default() }, &resolver)
    }

    /// A git repository with one commit.
    fn upstream(root: &Path) -> String {
        let made = std::process::Command::new("/bin/sh")
            .args(["-c", "git init -q -b main upstream && cd upstream && git -c user.name=T -c user.email=t@example.com -c commit.gpgsign=false commit -q --allow-empty -m first"])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(made.success());
        root.join("upstream").to_string_lossy().into_owned()
    }

    fn existing(address: &str, path: &Path) -> CloneRequest {
        CloneRequest {
            source: Source::Existing(address.to_owned()),
            path: path.to_string_lossy().into_owned(),
            vcs: VcsType::Git,
            colocate: false,
        }
    }

    fn new(name: &str, path: &Path) -> CloneRequest {
        let source = Source::New { name: name.to_owned(), private: true };
        CloneRequest { source, ..existing("", path) }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_clone_goes_to_one_new_place() {
        let (_dir, root) = scratch();
        let new = root.join("new");
        assert_eq!(clone_target(new.to_str().unwrap(), "app").unwrap(), new);
        // Into a folder that is there, under the repository's name.
        std::fs::create_dir(root.join("app")).unwrap();
        let taken = clone_target(root.to_str().unwrap(), "app").unwrap_err();
        assert_eq!(taken, format!("Path already exists: {}", root.join("app").display()));
        assert_eq!(clone_target(root.to_str().unwrap(), "lib").unwrap(), root.join("lib"));
        // The home directory, said either way.
        let name = "tempest-test-no-such-repository";
        assert_eq!(clone_target("", name).unwrap(), home_dir().join("tempest/repos").join(name));
        assert_eq!(clone_target("~", name).unwrap(), home_dir().join(name));
        assert_eq!(clone_target(&format!("~/{name}"), "app").unwrap(), home_dir().join(name));
        // A place said in part, or by way of `..`.
        for place in ["relative/copy".to_owned(), format!("{}/x/..", root.display())] {
            let refused = clone_target(&place, "app").unwrap_err();
            assert!(refused.starts_with("Give the whole path"), "{place}: {refused}");
        }
    }

    #[test]
    fn a_clone_is_whole_or_not_there() {
        let (_dir, root) = scratch();
        let (upstream, tools) = (upstream(&root), tools(&root, "exit 1"));
        let clones = root.join("clones");
        let app = clones.join("app");
        let made = existing(&upstream, &app).run(&tools, &[]).unwrap();
        assert_eq!(made, Cloned { path: app.clone(), created: None });
        assert!(app.join(".git").is_dir());
        // From a path said from where the clone goes.
        let copy = clones.join("copy");
        existing("./app", &copy).run(&tools, &[]).unwrap();
        assert!(copy.join(".git").is_dir());

        let missing = clones.join("missing");
        for (address, why) in [
            ("/no/such/repo", "Clone failed (exit "),
            ("--upload-pack=x", "That is not a repository's address"),
            (" ", "Give the repository's name or address"),
        ] {
            let failed = existing(address, &missing).run(&tools, &[]).unwrap_err();
            assert!(failed.message.starts_with(why), "{address}: {}", failed.message);
            assert_eq!(failed.created, None);
        }
        // Nothing of ours is left beside it.
        assert_eq!(entries(&clones), ["app", "copy"]);
    }

    #[test]
    fn a_clone_with_jj_keeps_a_git_directory_when_asked() {
        let (_dir, root) = scratch();
        let (upstream, tools) = (upstream(&root), tools(&root, "exit 1"));
        if tools.jj.resolved_path().is_none() {
            return;
        }
        for colocate in [false, true] {
            let target = root.join(format!("colocate-{colocate}"));
            let request =
                CloneRequest { vcs: VcsType::Jj, colocate, ..existing(&upstream, &target) };
            request.run(&tools, &[]).unwrap();
            assert!(target.join(".jj").is_dir());
            assert_eq!(target.join(".git").exists(), colocate);
        }
    }

    #[test]
    fn clones_at_once_beside_each_other_keep_apart() {
        let (_dir, root) = scratch();
        let (one, two) = (root.join("one"), root.join("two"));
        let first = Staging::beside(&one).unwrap();
        std::fs::write(first.dir.join("file"), "mine").unwrap();
        for _ in 0..50 {
            drop(Staging::beside(&two).unwrap());
        }
        assert_eq!(std::fs::read_to_string(first.dir.join("file")).unwrap(), "mine");
        drop(first);
        assert_eq!(entries(&root), [""; 0]);
    }

    #[test]
    fn a_name_on_github_is_cloned_the_way_gh_is_set_up() {
        let (_dir, root) = scratch();
        let ssh =
            tools(&root, r#"[ "$*" = "config get git_protocol --host github.com" ] && echo ssh"#);
        assert_eq!(clone_address(&ssh, " me/app "), "git@github.com:me/app.git");
        assert_eq!(clone_address(&ssh, "me/.github"), "git@github.com:me/.github.git");
        for address in [
            "https://github.com/me/app",
            "https://github.com:8443/me/app",
            "https://me@example.com:443/me/app",
            "http://github.com:443/me/app",
            "git@host:me/app.git",
            "/src/app",
            "a/b/c",
        ] {
            assert_eq!(clone_address(&ssh, address), address);
        }
        assert_eq!(
            clone_address(&ssh, "HTTPS://me@GitHub.com:443/me/app.git"),
            "https://me@github.com/me/app.git"
        );
        let https = tools(&root, "echo https");
        assert_eq!(clone_address(&https, "me/app"), "https://github.com/me/app.git");
        let without_gh = tools(&root, "exit 1");
        assert_eq!(clone_address(&without_gh, "me/app"), "https://github.com/me/app.git");
    }

    #[test]
    fn git_may_ask_gh_for_the_sign_in_to_github_alone() {
        let (_dir, root) = scratch();
        // What git makes of the helper, whose path has a space in it.
        let tools = tools(
            &root,
            r#"[ "$*" = "auth git-credential get" ] && echo username=me && echo password=secret"#,
        );
        // One setting is there already, and stays.
        let env = clone_env(&tools, "https://github.com/me/app.git", Some("1"));
        let mut env: Vec<(&str, &str)> =
            env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        env.extend([
            ("GIT_CONFIG_KEY_0", "http.proxy"),
            ("GIT_CONFIG_VALUE_0", "http://proxy.example"),
            // Without the developer's own helpers, which would be asked first.
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let input = b"protocol=https\nhost=github.com\n\n";
        let filled =
            tools.git.output_with_env_and_stdin(&["credential", "fill"], &root, &env, input);
        let filled = filled.unwrap();
        assert!(filled.stdout.contains("password=secret"), "{}{}", filled.stdout, filled.stderr);
        let proxy = tools.git.output_with_env(&["config", "http.proxy"], &root, &env).unwrap();
        assert_eq!(proxy.stdout.trim(), "http://proxy.example");

        for address in ["https://example.com/me/app.git", "git@github.com:me/app.git", "/src/app"] {
            assert_eq!(
                clone_env(&tools, address, None),
                [("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned())]
            );
        }
    }

    #[test]
    fn what_went_wrong_does_not_repeat_a_password() {
        let (_dir, root) = scratch();
        let address = "https://alice:hunter2@git.example.com/app.git?token=s3cret";
        for git in ["echo \"cannot read $3\" >&2; exit 1", "exec-nothing"] {
            let mut tools = tools(&root, "exit 1");
            let git_path = root.join("git");
            script(&git_path, git);
            if git == "exec-nothing" {
                // It cannot even be started, which quotes how it was run.
                std::fs::write(&git_path, "#!/no/such/interpreter\n").unwrap();
            }
            let config = AppConfig {
                git_path: Some(git_path.to_string_lossy().into_owned()),
                ..Default::default()
            };
            tools.git = Tools::new(&config, &PathResolver::with_search_path(String::new())).git;
            let failed = existing(address, &root.join("app")).run(&tools, &[]).unwrap_err();
            assert!(failed.message.contains("https://…@git.example.com/app.git?…"), "{failed:?}");
            for secret in ["alice", "hunter2", "s3cret"] {
                assert!(!failed.message.contains(secret), "{failed:?}");
            }
        }
    }

    #[test]
    fn a_token_is_left_out_however_much_of_the_address_is_told() {
        let place = "https://example.org/app.git";
        for extra in [
            "?token=s3cret",
            "?token=s3cret#part",
            "?view#token=s3cret?view",
            "#s3cret",
            "#s3cret?part",
            "?",
            "#",
        ] {
            let address = format!("https://alice:hunter2@example.org/app.git{extra}");
            let query = extra.split('#').next().unwrap();
            for told in [extra, query, ""] {
                let text = format!("fatal: '{place}{told}' not found, issue #1?");
                let shown = without_credentials(&text, &address);
                let kept = if told.len() > 1 { "" } else { told };
                assert_eq!(
                    shown,
                    format!("fatal: '{place}{kept}' not found, issue #1?"),
                    "{extra}"
                );
            }
        }
    }

    #[test]
    fn a_clone_that_was_not_added_is_said_to_be_there_without_a_password() {
        for (address, name) in [
            ("https://example.org/app.git?token=s3cret", "app"),
            ("https://example.org/app#s3cret", "app"),
            ("HTTPS://alice:hunter2@example.org/me/app.git/", "app"),
            ("https://alice:hunter2@example.org/?ref=refs/heads/main", "example.org"),
            ("https://alice:hunter2@example.org", "example.org"),
            ("work://team/app.git?token=s3cret", "app"),
            ("https::https://alice:hunter2@example.org/app.git?token=s3cret", "app"),
            // A path is all name, whatever is in it.
            ("./cache://repos/app#v2.git", "app#v2"),
            ("mirrors/cache://repos/app#v2.git", "app#v2"),
            ("/src/c#", "c#"),
            ("/tmp/cache://repos/app#v2.git", "app#v2"),
            ("file:///src/app#v2.git", "app#v2"),
            ("git@example.org:me/app.git", "app"),
            ("me/app", "app"),
        ] {
            assert_eq!(existing(address, Path::new("")).folder().unwrap(), name, "{address}");
        }

        let created = Some("https://alice:hunter2@git.example.com/me/new".to_owned());
        let made = Cloned { path: "/repos/new".into(), created: created.clone() };
        let said = made.not_added("disk full");
        let start = "https://git.example.com/me/new is on GitHub now, and cloned to /repos/new, \
                     but could not be added: disk full";
        assert!(said.starts_with(start), "{said}");
        let said = Cloned { created: None, ..made }.not_added("disk full");
        assert!(said.starts_with("The repository was cloned to /repos/new, but"), "{said}");
        let said = CloneError { message: "no network".to_owned(), created }.to_string();
        assert_eq!(
            said,
            "https://git.example.com/me/new is on GitHub now, but was not added. no network"
        );
    }

    #[test]
    fn github_repositories_are_listed_and_narrowed() {
        let (_dir, root) = scratch();
        let listing = tools(
            &root,
            r#"[ "$*" = "api --hostname github.com user/repos?sort=pushed&per_page=100" ] || exit 1
cat <<'JSON'
[{"full_name":"me/app","description":"The Thing","private":true},
 {"full_name":"org/lib","description":null,"private":false},
 {"full_name":"not a repository"}]
JSON"#,
        );
        let repos = list_github_repos(&listing).unwrap();
        let slugs = |query| {
            filter_github_repos(&repos, query).iter().map(|r| r.slug.as_str()).collect::<Vec<_>>()
        };
        assert_eq!(slugs(""), ["me/app", "org/lib"]);
        assert_eq!(slugs(" ORG"), ["org/lib"]);
        assert_eq!(slugs("thing"), ["me/app"]);
        assert!(repos[0].private && !repos[1].private);

        let signed_out = tools(&root, "echo 'please run: gh auth login' >&2; exit 4");
        assert_eq!(list_github_repos(&signed_out).unwrap_err(), "please run: gh auth login");
        assert!(list_github_repos(&tools(&root, "echo '{}'")).is_err());
    }

    #[test]
    fn a_new_repository_has_a_name_github_takes() {
        assert_eq!(new_repo_folder("app").unwrap(), "app");
        assert_eq!(new_repo_folder("org/my.app_2").unwrap(), "my.app_2");
        for name in ["", "org/", "-app", "my app", "a/b/c", "/app", "..", "--public/app"] {
            assert!(new_repo_folder(name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_repository_is_created_on_github_public_or_private() {
        let (_dir, root) = scratch();
        let log = root.join("log");
        let made = tools(
            &root,
            &format!("echo \"$*\" >> '{}'\necho https://github.com/me/app", log.display()),
        );
        assert_eq!(create_github_repo(&made, "app", true).unwrap(), "me/app");
        assert_eq!(create_github_repo(&made, "me/app", false).unwrap(), "me/app");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "repo create app --private --add-readme\nrepo create me/app --public --add-readme\n"
        );
        // On another server its address is what to clone.
        let elsewhere = tools(&root, "echo https://git.example.com/me/app");
        assert_eq!(
            create_github_repo(&elsewhere, "app", true).unwrap(),
            "https://git.example.com/me/app"
        );
        let quiet = tools(&root, "exit 0");
        assert_eq!(create_github_repo(&quiet, "me/app", true).unwrap(), "me/app");
        // Made, but there is no telling where: it is not to be made again.
        let made = create_github_repo(&quiet, "app", true).unwrap_err();
        assert_eq!(made.created.as_deref(), Some("app"));
        assert!(made.to_string().starts_with("app is on GitHub now, but was not added. gh did"));
        let taken = tools(&root, "echo 'Name already exists on this account' >&2; exit 1");
        assert_eq!(
            create_github_repo(&taken, "app", true).unwrap_err(),
            CloneError::from("Name already exists on this account".to_owned())
        );
    }

    #[test]
    fn nothing_is_created_for_a_place_that_cannot_hold_it() {
        let (_dir, root) = scratch();
        let log = root.join("log");
        let tools = tools(&root, &format!("echo \"$*\" >> '{}'", log.display()));
        std::fs::write(root.join("file"), "").unwrap();
        let sealed = root.join("sealed");
        std::fs::create_dir(&sealed).unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o555)).unwrap();
        for place in [root.join("file/new"), sealed.join("new"), root.join("file")] {
            let failed = new("new", &place).run(&tools, &[]).unwrap_err();
            assert_eq!(failed.created, None);
            assert!(!log.exists(), "{}: {}", place.display(), failed.message);
        }
    }

    #[test]
    fn a_new_repository_is_tried_again_until_it_can_be_cloned() {
        let (_dir, root) = scratch();
        let upstream = upstream(&root);
        // Created at an address that has nothing until the third try.
        let tools = tools(&root, "echo https://git.example.com/me/new");
        let git = script(
            &root.join("git"),
            &format!(
                r#"echo try >> '{root}/tries'
[ "$(wc -l < '{root}/tries')" -ge 3 ] || {{ echo 'not found' >&2; exit 128; }}
exec git clone -q -- '{upstream}' "$4""#,
                root = root.display()
            ),
        );
        let config = AppConfig { git_path: git, ..Default::default() };
        let tools = Tools { git: Tools::new(&config, &PathResolver::default()).git, ..tools };
        let target = root.join("clone");
        let failed = new("me/new", &target).run(&tools, &[Duration::ZERO]).unwrap_err();
        assert_eq!(failed.created.as_deref(), Some("https://git.example.com/me/new"));
        assert!(failed.message.contains("not found"), "{}", failed.message);
        std::fs::remove_file(root.join("tries")).unwrap();
        let made = new("me/new", &target).run(&tools, &[Duration::ZERO; 2]).unwrap();
        assert_eq!(made.created.as_deref(), Some("https://git.example.com/me/new"));
        assert!(target.join(".git").is_dir());
    }
}
