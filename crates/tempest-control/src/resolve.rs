//! Working out which repository or workspace a command means, from an id,
//! a name, a path, or where the caller is.

use tempest_core::workspace::{SourceRepo, Workspace};

use crate::types::ControlError;

fn trimmed(path: &str) -> &str {
    path.trim_end_matches('/')
}

/// The workspace a path is in: the one at that path, or failing that the
/// deepest one containing it (a shell or agent working in a subdirectory).
pub fn workspace_for_path<'a>(all: &'a [Workspace], path: &str) -> Option<&'a Workspace> {
    if path.is_empty() {
        return None;
    }
    let path = trimmed(path);
    all.iter().find(|workspace| trimmed(&workspace.path) == path).or_else(|| {
        all.iter()
            .filter(|workspace| {
                path.strip_prefix(trimmed(&workspace.path))
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|workspace| trimmed(&workspace.path).len())
    })
}

/// The repository named by `spec` (an id, path or name), or else the
/// caller's own, or else the only one there is.
pub fn repo<'a>(
    repos: &'a [SourceRepo],
    workspaces: &[Workspace],
    spec: Option<&str>,
    caller_path: Option<&str>,
) -> Result<&'a SourceRepo, ControlError> {
    if let Some(query) = spec.map(str::trim).filter(|spec| !spec.is_empty()) {
        if let Some(exact) =
            repos.iter().find(|repo| repo.id == query || repo.path == query || repo.name == query)
        {
            return Ok(exact);
        }
        let matches: Vec<&SourceRepo> =
            repos.iter().filter(|repo| repo.name.eq_ignore_ascii_case(query)).collect();
        return match matches.as_slice() {
            [only] => Ok(only),
            [] => Err(ControlError::not_found(
                "repo_not_found",
                format!("Repository not found: {query}"),
            )),
            many => {
                let ids: Vec<&str> = many.iter().map(|repo| repo.id.as_str()).collect();
                Err(ControlError::new(
                    400,
                    "ambiguous_repo",
                    format!(
                        "Repository '{query}' is ambiguous. Specify one of: {}",
                        ids.join(", ")
                    ),
                ))
            }
        };
    }
    let callers = caller_path
        .and_then(|path| workspace_for_path(workspaces, path))
        .and_then(|workspace| repos.iter().find(|repo| repo.path == workspace.repo_path));
    match (callers, repos) {
        (Some(repo), _) => Ok(repo),
        (None, [only]) => Ok(only),
        _ => Err(ControlError::new(
            400,
            "repo_required",
            "Specify --repo <id|name> (no workspace context and multiple repositories are configured)",
        )),
    }
}

/// The workspace named by `spec`: an id, a path (or a path inside one),
/// `<repo>/<workspace>`, or a name. Without `spec`, the caller's own.
pub fn workspace<'a>(
    repos: &[SourceRepo],
    all: &'a [Workspace],
    spec: Option<&str>,
    caller_path: Option<&str>,
) -> Result<&'a Workspace, ControlError> {
    let callers = || caller_path.and_then(|path| workspace_for_path(all, path));
    let Some(spec) = spec.map(str::trim).filter(|spec| !spec.is_empty()) else {
        return callers().ok_or_else(|| {
            ControlError::new(
                400,
                "workspace_required",
                "Specify --workspace <id|name|path> (caller is not inside a known Tempest workspace)",
            )
        });
    };
    let query = trimmed(spec);
    if let Some(found) =
        all.iter().find(|workspace| workspace.id == query || trimmed(&workspace.path) == query)
    {
        return Ok(found);
    }
    if query.starts_with('/')
        && let Some(found) = workspace_for_path(all, query)
    {
        return Ok(found);
    }
    if let Some((repo_name, name)) = query.split_once('/')
        && let Some(repo) = repos.iter().find(|repo| repo.name == repo_name || repo.id == repo_name)
        && let Some(found) =
            all.iter().find(|workspace| workspace.repo_path == repo.path && workspace.name == name)
    {
        return Ok(found);
    }
    let named: Vec<&Workspace> = all.iter().filter(|workspace| workspace.name == query).collect();
    match named.as_slice() {
        [only] => Ok(only),
        [] => Err(ControlError::not_found(
            "workspace_not_found",
            format!("Workspace not found: {spec}"),
        )),
        many => {
            // Several repositories have one by this name: prefer the caller's.
            let same_repo = callers().and_then(|caller| {
                many.iter().find(|workspace| workspace.repo_path == caller.repo_path).copied()
            });
            same_repo.ok_or_else(|| {
                let paths: Vec<&str> = many.iter().map(|workspace| workspace.path.as_str()).collect();
                ControlError::new(
                    400,
                    "ambiguous_workspace",
                    format!(
                        "Workspace name '{query}' matches multiple repos. Specify --workspace with a path, id, or <repo>/<workspace>: {}",
                        paths.join(", ")
                    ),
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempest_core::types::VcsType;

    fn repos() -> Vec<SourceRepo> {
        let repo = |id: &str, name: &str| SourceRepo {
            id: id.into(),
            path: format!("/code/{name}"),
            name: name.into(),
            is_expanded: true,
            vcs_type: VcsType::Git,
        };
        vec![repo("r1", "api"), repo("r2", "web")]
    }

    fn workspaces() -> Vec<Workspace> {
        let workspace = |id: &str, name: &str, path: &str, repo: &str| Workspace {
            id: id.into(),
            name: name.into(),
            path: path.into(),
            repo_path: format!("/code/{repo}"),
        };
        vec![
            workspace("w1", "default", "/code/api", "api"),
            workspace("w2", "fix-login", "/ws/api/fix-login", "api"),
            workspace("w3", "default", "/code/web", "web"),
            workspace("w4", "nested", "/ws/api/fix-login/vendor/nested", "api"),
        ]
    }

    fn code(result: Result<&impl Sized, ControlError>) -> String {
        result.err().map(|error| error.code).unwrap_or_default()
    }

    #[test]
    fn a_path_belongs_to_the_deepest_workspace_containing_it() {
        let all = workspaces();
        let id = |path: &str| workspace_for_path(&all, path).map(|workspace| workspace.id.as_str());
        assert_eq!(id("/ws/api/fix-login/"), Some("w2"));
        assert_eq!(id("/ws/api/fix-login/src/auth"), Some("w2"));
        assert_eq!(id("/ws/api/fix-login/vendor/nested/lib"), Some("w4"));
        assert_eq!(id("/ws/api/fix-login-2"), None, "a sibling with a longer name is not inside");
        assert_eq!(id(""), None);
    }

    #[test]
    fn repositories_resolve_by_id_name_or_where_the_caller_is() {
        let (repos, all) = (repos(), workspaces());
        let id = |spec: Option<&str>, caller: Option<&str>| {
            repo(&repos, &all, spec, caller).map(|repo| repo.id.clone())
        };
        assert_eq!(id(Some("r2"), None).unwrap(), "r2");
        assert_eq!(id(Some("API"), None).unwrap(), "r1");
        assert_eq!(id(Some("/code/web"), None).unwrap(), "r2");
        assert_eq!(id(None, Some("/ws/api/fix-login/src")).unwrap(), "r1");
        assert_eq!(id(Some("nope"), None).unwrap_err().code, "repo_not_found");
        assert_eq!(id(None, Some("/elsewhere")).unwrap_err().code, "repo_required");
        // With a single repository there is nothing to choose.
        assert_eq!(repo(&repos[..1], &all, None, None).unwrap().id, "r1");
    }

    #[test]
    fn workspaces_resolve_by_id_path_qualified_name_or_name() {
        let (repos, all) = (repos(), workspaces());
        let id = |spec: Option<&str>, caller: Option<&str>| {
            workspace(&repos, &all, spec, caller).map(|workspace| workspace.id.clone())
        };
        assert_eq!(id(Some("w2"), None).unwrap(), "w2");
        assert_eq!(id(Some("/ws/api/fix-login/"), None).unwrap(), "w2");
        assert_eq!(id(Some("/ws/api/fix-login/src"), None).unwrap(), "w2");
        assert_eq!(id(Some("web/default"), None).unwrap(), "w3");
        assert_eq!(id(Some("fix-login"), None).unwrap(), "w2");
        assert_eq!(id(None, Some("/code/web/src")).unwrap(), "w3");

        // "default" exists in both repositories.
        assert_eq!(id(Some("default"), None).unwrap_err().code, "ambiguous_workspace");
        assert_eq!(
            id(Some("default"), Some("/ws/api/fix-login")).unwrap(),
            "w1",
            "the caller's repository wins"
        );
        assert_eq!(id(Some("missing"), None).unwrap_err().code, "workspace_not_found");
        assert_eq!(code(workspace(&repos, &all, None, Some("/elsewhere"))), "workspace_required");
        assert_eq!(code(workspace(&repos, &all, Some("  "), None)), "workspace_required");
    }
}
