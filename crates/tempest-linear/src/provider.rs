//! Linear and ptrack behind [`tempest_core::issue::IssueProvider`]: what New
//! Worktree's From Linear and From ptrack, and `--from-issue TEM-9`, use.

use std::path::Path;

use tempest_core::config::{IssueTracker, Paths, PerTracker, RepoSettings};
use tempest_core::issue::{
    IssueComment, IssueDetail, IssueProvider, IssueRef, IssueSource, IssueSummary, LinkedIssue,
};

use crate::api::{self, IssueQuery, LinearClient};
use crate::credentials::{Connection, Credentials};

/// Both trackers' providers, as the app and the command line hold them.
pub type Providers = PerTracker<LinearIssueProvider>;

/// Both trackers with the sign-ins kept for them.
pub fn from_paths(paths: &Paths) -> Providers {
    PerTracker {
        linear: LinearIssueProvider::new(LinearClient::from_paths(paths)),
        ptrack: LinearIssueProvider::new(LinearClient::ptrack_from_paths(paths)),
    }
}

/// The tracker a repository's tickets are in: the one chosen in its settings,
/// or else the only one connected, or else Linear. Reads the Keychain when
/// none was chosen.
pub fn tracker_of(providers: &Providers, settings: &RepoSettings) -> IssueTracker {
    settings.chosen_tracker().unwrap_or_else(|| {
        default_tracker(
            providers.linear.client.auth().connection().ok().as_ref(),
            providers.ptrack.client.auth().connection().ok().as_ref(),
        )
    })
}

/// Move the issue of a worktree that was deleted to its tracker's Done, if
/// `settings` say so: in the tracker it came from, whichever the repository
/// uses now. Returns what went wrong, and the issue once it was moved.
pub fn finish_issue(
    trackers: &Providers,
    settings: &RepoSettings,
    linked: Option<LinkedIssue>,
    worktree_name: &str,
) -> (Option<String>, Option<LinkedIssue>) {
    let Some(linked) = linked else {
        return (None, None);
    };
    let (Some(tracker), Some(identifier)) = (linked.source.tracker(), linked.identifier.as_deref())
    else {
        return (None, None);
    };
    let config = settings.tracker_config(tracker).cloned().unwrap_or_default();
    if !config.should_move_to_done() {
        return (None, None);
    }
    let target = config.effective_done_status();
    let client = trackers[tracker].client();
    let done = client.update_issue_state_to_done(identifier, linked.workspace().as_deref(), target);
    match done {
        Ok(done) => (done.cleanup_warning, Some(linked)),
        Err(error) => {
            // The link may have been saved before answers were cleaned of the
            // key, with an identifier that repeated it, and the worktree named
            // after that.
            let identifier = tempest_core::redact::without_secrets_in_plain_path(
                &client.without_secret(identifier),
            );
            let archived = match client.is_secret_in_name(worktree_name) {
                true => "the worktree".to_owned(),
                false => tempest_core::redact::shown_host_path(worktree_name),
            };
            let warning = format!(
                "Archived {archived}, but could not move {tracker} issue {identifier} to \"{target}\": {error}"
            );
            (Some(warning), None)
        }
    }
}

/// The tracker of a repository that has not chosen one, by how each is
/// connected (`None`: that could not be read).
pub fn default_tracker(linear: Option<&Connection>, ptrack: Option<&Connection>) -> IssueTracker {
    let only_ptrack = linear == Some(&Connection::NotConnected)
        && ptrack.is_some_and(|ptrack| *ptrack != Connection::NotConnected);
    if only_ptrack { IssueTracker::Ptrack } else { IssueTracker::Linear }
}

/// Issues asked for per page.
const PAGE_SIZE: u32 = 100;

/// The most issues From Linear and From ptrack list (and searches as you type).
const LIST_LIMIT: usize = 250;

/// One tracker's issues for the signed-in person.
#[derive(Clone, Debug)]
pub struct LinearIssueProvider {
    client: LinearClient,
}

impl Default for LinearIssueProvider {
    fn default() -> Self {
        Self::new(LinearClient::from_env())
    }
}

impl LinearIssueProvider {
    pub fn new(client: LinearClient) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &LinearClient {
        &self.client
    }

    /// An issue, and what went wrong if its comments could not all be loaded.
    pub fn fetch_with_warning(
        &self,
        reference: &IssueRef,
    ) -> Result<(IssueDetail, Option<String>), String> {
        let tracker = self.client.tracker();
        let Some(identifier) = &reference.identifier else {
            return Err(format!("Not a {tracker} issue."));
        };
        if reference.source.tracker() != Some(tracker) {
            return Err(format!("Not a {tracker} issue."));
        }
        let shown_identifier = |id: &str| {
            if matches!(self.client.auth().kept(), Ok(Some(Credentials::Claude { .. })))
                && tempest_core::issue::linear::parse_identifier(id).is_none()
            {
                "[REDACTED]".to_owned()
            } else {
                self.client.without_secret(id)
            }
        };
        // Connected via Claude Code there is no HTTP key kept to redact
        // against, so a saved non-identifier (such as one repeating a previous
        // HTTP key) must neither be sent to Claude nor echoed in an error.
        if matches!(self.client.auth().kept(), Ok(Some(Credentials::Claude { .. })))
            && tempest_core::issue::linear::parse_identifier(identifier).is_none()
        {
            return Err(format!("No {tracker} issue [REDACTED] found."));
        }
        // An address on another server is never asked about there: the key is
        // for the connected one.
        if let (IssueTracker::Ptrack, Some(wanted)) = (tracker, &reference.workspace) {
            // Read the sign-in once so `connected` and the key used to clean
            // both addresses come from the same snapshot.
            let kept = self.client.auth().kept().map_err(|error| error.to_string())?;
            let connected = kept.as_ref().and_then(|creds| creds.server_address());
            match connected {
                Some(connected) if connected == *wanted => {}
                Some(connected) => {
                    let wanted =
                        LinearClient::without_secret_with_credentials(wanted, kept.as_ref());
                    let connected =
                        LinearClient::without_secret_with_credentials(connected, kept.as_ref());
                    return Err(format!(
                        "That link is to an issue on {wanted}, but Tempest is connected to the ptrack server {connected}."
                    ));
                }
                None => {
                    let wanted =
                        LinearClient::without_secret_with_credentials(wanted, kept.as_ref());
                    return Err(format!(
                        "{wanted} is not a tracker Tempest is connected to. If it is your ptrack server, connect it in Settings → ptrack."
                    ));
                }
            }
        }
        match self.client.issue_and_warning(identifier) {
            Ok(Some((issue, warning))) => {
                // A link names its workspace; the same identifier in the
                // connected workspace would be another issue.
                let found = tempest_core::issue::url_workspace(tracker, &issue.summary.url);
                match (&reference.workspace, found) {
                    (Some(wanted), Some(found)) if found != *wanted => {
                        let wanted = self.client.without_secret(wanted);
                        let found = self.client.without_secret(&found);
                        let shown = shown_identifier(identifier);
                        Err(format!(
                            "That link is to an issue in the {wanted} workspace, but Tempest is connected to {found}, where {shown} is another issue."
                        ))
                    }
                    // Claude can leave out an issue's address.
                    (Some(wanted), None) => {
                        let wanted = self.client.without_secret(wanted);
                        let shown = shown_identifier(identifier);
                        Err(format!(
                            "That link is to an issue in the {wanted} workspace, but {tracker} did not say which workspace the {shown} it found is in."
                        ))
                    }
                    _ => Ok((detail(tracker, &issue), warning)),
                }
            }
            Ok(None) => {
                let shown = shown_identifier(identifier);
                Err(format!("No {tracker} issue {shown} found."))
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

fn summary(tracker: IssueTracker, issue: &api::IssueSummary) -> IssueSummary {
    IssueSummary {
        source: tracker.into(),
        repo_slug: String::new(),
        number: issue.number as u64,
        title: issue.title.clone(),
        url: issue.url.clone(),
        author: issue.creator.as_ref().map(|c| c.name.clone()).unwrap_or_default(),
        labels: issue.labels.nodes.iter().map(|l| l.name.clone()).collect(),
        updated_at: issue.updated_at.clone(),
        identifier: Some(issue.identifier.clone()),
    }
}

fn comment(comment: &api::Comment) -> IssueComment {
    IssueComment {
        id: comment.id.clone(),
        author: comment.author_name().unwrap_or_default().to_owned(),
        body: comment.body.clone(),
        quoted_text: comment.quoted_text.clone(),
        created_at: comment.created_at.clone(),
        parent_id: comment.parent.as_ref().map(|p| p.id.clone()),
        resolved: comment.resolved_at.is_some(),
    }
}

/// The issue as Tempest's worktree code takes it.
pub fn detail(tracker: IssueTracker, issue: &api::Issue) -> IssueDetail {
    let s = &issue.summary;
    IssueDetail {
        source: tracker.into(),
        repo_slug: String::new(),
        number: s.number as u64,
        title: s.title.clone(),
        body: issue.description.clone().unwrap_or_default(),
        url: s.url.clone(),
        state: s.state.name.clone(),
        author: s.creator.as_ref().map(|c| c.name.clone()).unwrap_or_default(),
        labels: s.labels.nodes.iter().map(|l| l.name.clone()).collect(),
        identifier: Some(s.identifier.clone()),
        branch_name: Some(issue.branch_name.clone()).filter(|b| !b.is_empty()),
        comments: issue.comments.iter().map(comment).collect(),
        comments_truncated: issue.comments_truncated,
    }
}

impl IssueProvider for LinearIssueProvider {
    fn source(&self) -> IssueSource {
        self.client.tracker().into()
    }

    /// Open issues assigned to or created by the signed-in person. The
    /// issues belong to teams, not repositories, so `repo_path` is not used.
    fn list_open_issues(&self, _repo_path: &Path) -> Result<Vec<IssueSummary>, String> {
        const MAX_PAGES: usize = 100;
        let query = IssueQuery::open_mine();
        let mut issues = Vec::new();
        let mut after: Option<String> = None;
        let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            let page = self
                .client
                .search_issues(&query, PAGE_SIZE, after.as_deref())
                .map_err(|error| error.to_string())?;
            issues.extend(page.nodes.iter().map(|issue| summary(self.client.tracker(), issue)));
            match page.next {
                Some(next)
                    if pages < MAX_PAGES
                        && issues.len() < LIST_LIMIT
                        && seen_cursors.insert(next.clone()) =>
                {
                    after = Some(next);
                }
                _ => break,
            }
        }
        issues.truncate(LIST_LIMIT);
        Ok(issues)
    }

    fn fetch_issue(&self, _repo_path: &Path, reference: &IssueRef) -> Result<IssueDetail, String> {
        Ok(self.fetch_with_warning(reference)?.0)
    }
}
