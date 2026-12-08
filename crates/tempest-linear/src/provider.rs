//! Linear behind [`tempest_core::issue::IssueProvider`]: what New Worktree's
//! From Linear and `--from-issue TEM-9` use.

use std::path::Path;

use tempest_core::issue::{
    IssueComment, IssueDetail, IssueProvider, IssueRef, IssueSource, IssueSummary,
};

use crate::api::{self, IssueQuery, LinearClient};

/// Issues asked for per page.
const PAGE_SIZE: u32 = 100;

/// The most issues From Linear lists (and searches as you type).
const LIST_LIMIT: usize = 250;

/// Linear issues for the signed-in person.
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
}

fn summary(issue: &api::IssueSummary) -> IssueSummary {
    IssueSummary {
        source: IssueSource::Linear,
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
pub fn detail(issue: &api::Issue) -> IssueDetail {
    let s = &issue.summary;
    IssueDetail {
        source: IssueSource::Linear,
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
        IssueSource::Linear
    }

    /// Open issues assigned to or created by the signed-in person. Linear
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
            issues.extend(page.nodes.iter().map(summary));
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
        let (IssueSource::Linear, Some(identifier)) = (reference.source, &reference.identifier)
        else {
            return Err("Not a Linear issue.".to_owned());
        };
        match self.client.issue(identifier) {
            Ok(Some(issue)) => {
                // A link names its workspace; the same identifier in the
                // connected workspace would be another issue.
                let found = tempest_core::issue::linear::linear_url_workspace(&issue.summary.url);
                if let Some(wanted) = &reference.workspace
                    && found.as_ref().is_some_and(|found| found != wanted)
                {
                    return Err(format!(
                        "That link is to an issue in the {wanted} workspace, but Tempest is connected to {}, where {identifier} is another issue.",
                        found.unwrap_or_default()
                    ));
                }
                Ok(detail(&issue))
            }
            Ok(None) => Err(format!("No Linear issue {identifier} found.")),
            Err(error) => Err(error.to_string()),
        }
    }
}
