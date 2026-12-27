//! Where the repositories a user adds come from, besides a folder already
//! on this Mac: a clone of one at some address, one of theirs on GitHub, or
//! a new one made there.
//!
//! Everything here runs `git`, `jj` or `gh` and blocks. None of it needs the
//! [`WorktreeManager`](crate::worktree::WorktreeManager), whose lock should
//! not be held for as long as a clone can take: add the clone to it after.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::agents::shell_quote;
use crate::config::home_dir;
use crate::pr::{Tools, parse_github_remote, pr_gh as gh, pr_gh_error as gh_error};
use crate::types::VcsType;
use crate::url_utils::repo_name_from_url;

/// How many repositories GitHub is asked for: the most one request returns.
pub const GITHUB_REPO_LIMIT: usize = 100;

/// How long to wait before each further try at cloning a repository that was
/// made a moment ago: GitHub can answer that it is not there yet.
pub const NEW_REPO_PAUSES: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

// --- Cloning ---

/// The folder a clone is to be put in, which is not there yet: what the user
/// typed, or `~/tempest/repos/<name>` when that is nothing. A folder that is
/// there already (one chosen with Browse, say) is where the clone goes
/// *into*, under the repository's own name.
pub fn clone_target(typed: &str, name: &str) -> Result<PathBuf, String> {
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
    if target.exists() {
        return Err(already_there(&target));
    }
    Ok(target)
}

fn already_there(target: &Path) -> String {
    format!("Path already exists: {}", target.display())
}

/// The address to clone for what was typed: `owner/repo` is a repository on
/// GitHub, reached the way the user told `gh` to (SSH or HTTPS). Anything
/// else is an address already.
pub fn clone_address(tools: &Tools, typed: &str) -> String {
    let typed = typed.trim();
    if !is_github_slug(typed) {
        return typed.to_owned();
    }
    let ssh = gh(tools, &["config", "get", "git_protocol", "--host", "github.com"])
        .is_ok_and(|output| output.code == 0 && output.stdout.trim() == "ssh");
    if ssh {
        format!("git@github.com:{typed}.git")
    } else {
        format!("https://github.com/{typed}.git")
    }
}

/// Clone `address` to `target`, as [`clone_target`] gave it. With jj,
/// `colocate` keeps a `.git` beside `.jj`.
pub fn clone_repository(
    tools: &Tools,
    vcs: VcsType,
    address: &str,
    target: &Path,
    colocate: bool,
) -> Result<(), String> {
    if address.trim().is_empty() || address.starts_with('-') {
        return Err("That is not a repository's address".to_owned());
    }
    if target.exists() {
        return Err(already_there(target));
    }
    let parent = target.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;

    // Cloned beside where it is to go, under a name of our own, and moved
    // there when it is whole. A clone that fails leaves nothing of ours
    // behind, and nothing that was there is ever removed.
    let staging =
        parent.join(format!(".tempest-clone-{}-{}", std::process::id(), crate::time::now_ms()));
    let staging_str = staging.to_string_lossy().into_owned();
    let (tool, args): (_, Vec<&str>) = match vcs {
        VcsType::Jj => {
            let flag = if colocate { "--colocate" } else { "--no-colocate" };
            (&tools.jj, vec!["git", "clone", flag, "--", address, &staging_str])
        }
        VcsType::Git => (&tools.git, vec!["clone", "--", address, &staging_str]),
    };
    let env = clone_env(tools, address);
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let output = tool.output_with_env(&args, parent, &env).map_err(|error| error.0)?;
    if output.code != 0 {
        let _ = std::fs::remove_dir_all(&staging);
        let detail = if output.stderr.is_empty() { output.stdout } else { output.stderr };
        return Err(format!("Clone failed (exit {}):\n{}", output.code, detail.trim()));
    }
    // Not over anything that has appeared there meanwhile.
    if target.exists() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(already_there(target));
    }
    if let Err(error) = std::fs::rename(&staging, target) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("Could not put the clone in place: {error}"));
    }
    Ok(())
}

/// What a clone runs with. There is no terminal to ask for a password in, so
/// git is told not to try. For GitHub over HTTPS it may ask `gh` for the
/// user's sign-in, after any helper of the user's own: a private repository
/// `gh` can list can then be cloned too. jj runs git, so this reaches both.
fn clone_env(tools: &Tools, address: &str) -> Vec<(&'static str, String)> {
    let mut env = vec![("GIT_TERMINAL_PROMPT", "0".to_owned())];
    if address.to_ascii_lowercase().starts_with("https://github.com/")
        && let Some(gh) = tools.gh.resolved_path()
    {
        env.extend([
            ("GIT_CONFIG_COUNT", "1".to_owned()),
            ("GIT_CONFIG_KEY_0", "credential.https://github.com.helper".to_owned()),
            (
                "GIT_CONFIG_VALUE_0",
                format!("!{} auth git-credential", shell_quote(&gh.to_string_lossy())),
            ),
        ]);
    }
    env
}

/// Clone a repository [`create_github_repo`] has just made, trying again
/// after each of `pauses` ([`NEW_REPO_PAUSES`]) while it cannot be cloned.
pub fn clone_new_repository(
    tools: &Tools,
    vcs: VcsType,
    address: &str,
    target: &Path,
    colocate: bool,
    pauses: &[Duration],
) -> Result<(), String> {
    let mut cloned = clone_repository(tools, vcs, address, target, colocate);
    for pause in pauses {
        if cloned.is_ok() || target.exists() {
            break;
        }
        std::thread::sleep(*pause);
        cloned = clone_repository(tools, vcs, address, target, colocate);
    }
    cloned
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

/// The user's repositories on GitHub, and those of others and of
/// organizations they work on: the last [`GITHUB_REPO_LIMIT`] pushed to.
pub fn list_github_repos(tools: &Tools) -> Result<Vec<GithubRepo>, String> {
    let path = format!("user/repos?sort=pushed&per_page={GITHUB_REPO_LIMIT}");
    let output = gh(tools, &["api", &path])?;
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
pub fn new_repo_folder(name: &str) -> Result<String, String> {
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

/// Make a repository on GitHub and return what [`clone_address`] takes for
/// it. `name` is one [`new_repo_folder`] accepts. It begins with a README, so
/// that there is a commit for worktrees to start from.
pub fn create_github_repo(tools: &Tools, name: &str, private: bool) -> Result<String, String> {
    let visibility = if private { "--private" } else { "--public" };
    let output = gh(tools, &["repo", "create", name, visibility, "--add-readme"])?;
    if output.code != 0 {
        return Err(gh_error(&output, "Could not create the repository on GitHub."));
    }
    // gh prints the new repository's page.
    let page = output.stdout.lines().map(str::trim).rfind(|line| line.starts_with("https://"));
    page.map(|page| parse_github_remote(page).unwrap_or_else(|| page.to_owned()))
        .or_else(|| name.contains('/').then(|| name.to_owned()))
        .ok_or_else(|| {
            format!("{name} was created on GitHub, but gh did not say where. Clone it from there.")
        })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::AppConfig;
    use crate::vcs::test_support::{git_repo, has, resolver, scratch};

    /// The tools, with `script` standing in for `gh`: nothing here may
    /// reach the developer's own GitHub account.
    fn tools(root: &Path, script: &str) -> Tools {
        let gh = root.join("fake gh");
        std::fs::write(&gh, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gh_path = Some(gh.to_string_lossy().into_owned());
        Tools::new(&AppConfig { gh_path, ..Default::default() }, &resolver())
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
            assert!(refused.starts_with("Give the whole path"), "{place}: {}", refused);
        }
    }

    #[test]
    fn a_clone_is_whole_or_not_there() {
        let (_dir, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        let upstream = upstream.to_str().unwrap();
        let tools = tools(&root, "exit 1");
        let clones = root.join("clones");

        let app = clones.join("app");
        clone_repository(&tools, VcsType::Git, upstream, &app, false).unwrap();
        assert!(app.join(".git").is_dir());
        let again = clone_repository(&tools, VcsType::Git, upstream, &app, false).unwrap_err();
        assert!(again.starts_with("Path already exists"), "{}", again);

        let missing = clones.join("missing");
        let failed =
            clone_repository(&tools, VcsType::Git, "/no/such/repo", &missing, false).unwrap_err();
        assert!(failed.starts_with("Clone failed (exit "), "{}", failed);
        for address in ["", "--upload-pack=x"] {
            let refused =
                clone_repository(&tools, VcsType::Git, address, &missing, false).unwrap_err();
            assert_eq!(refused, "That is not a repository's address");
        }
        // Nothing of ours is left beside it.
        let there: Vec<_> =
            std::fs::read_dir(&clones).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(there, ["app"]);
    }

    #[test]
    fn a_clone_with_jj_keeps_a_git_directory_when_asked() {
        if !has("jj") {
            return;
        }
        let (_dir, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        let tools = tools(&root, "exit 1");
        for colocate in [false, true] {
            let target = root.join(format!("colocate-{colocate}"));
            let address = upstream.to_str().unwrap();
            clone_repository(&tools, VcsType::Jj, address, &target, colocate).unwrap();
            assert!(target.join(".jj").is_dir());
            assert_eq!(target.join(".git").exists(), colocate);
        }
    }

    #[test]
    fn a_name_on_github_is_cloned_the_way_gh_is_set_up() {
        let (_dir, root) = scratch();
        let ssh =
            tools(&root, r#"[ "$*" = "config get git_protocol --host github.com" ] && echo ssh"#);
        assert_eq!(clone_address(&ssh, " me/app "), "git@github.com:me/app.git");
        assert_eq!(clone_address(&ssh, "me/.github"), "git@github.com:me/.github.git");
        for address in ["https://github.com/me/app", "git@host:me/app.git", "/src/app", "a/b/c"] {
            assert_eq!(clone_address(&ssh, address), address);
        }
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
        let env = clone_env(&tools, "https://github.com/me/app.git");
        let mut env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        // Without the developer's own helpers, which would be asked first.
        env.extend([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")]);
        let input = b"protocol=https\nhost=github.com\n\n";
        let filled =
            tools.git.output_with_env_and_stdin(&["credential", "fill"], &root, &env, input);
        let filled = filled.unwrap();
        assert!(filled.stdout.contains("password=secret"), "{}{}", filled.stdout, filled.stderr);

        for address in ["https://example.com/me/app.git", "git@github.com:me/app.git", "/src/app"] {
            assert_eq!(clone_env(&tools, address), [("GIT_TERMINAL_PROMPT", "0".to_owned())]);
        }
    }

    #[test]
    fn github_repositories_are_listed_and_narrowed() {
        let (_dir, root) = scratch();
        let listing = tools(
            &root,
            r#"[ "$1 $2" = "api user/repos?sort=pushed&per_page=100" ] || exit 1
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
        assert!(create_github_repo(&quiet, "app", true).unwrap_err().contains("was created"));
        let taken = tools(&root, "echo 'Name already exists on this account' >&2; exit 1");
        assert_eq!(
            create_github_repo(&taken, "app", true).unwrap_err(),
            "Name already exists on this account"
        );
    }

    #[test]
    fn a_new_repository_is_tried_again_until_it_can_be_cloned() {
        let (_dir, root) = scratch();
        let upstream = git_repo(&root, "upstream");
        let tools = tools(&root, "exit 1");
        let (late, target) = (root.join("late"), root.join("clone"));
        let clone = |pauses: &[Duration]| {
            let address = late.to_str().unwrap();
            clone_new_repository(&tools, VcsType::Git, address, &target, false, pauses)
        };
        let failed = clone(&[Duration::ZERO]).unwrap_err();
        assert!(failed.starts_with("Clone failed"), "{}", failed);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                std::fs::rename(&upstream, &late).unwrap();
            });
            clone(&[Duration::from_millis(100); 100]).unwrap();
        });
        assert!(target.join(".git").is_dir());
    }
}
