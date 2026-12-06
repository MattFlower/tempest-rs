//! A typed client over Linear's GraphQL API.
//!
//! Each query is a constant here with the Rust types its answer is read
//! into, so a field Linear stops sending turns into an error naming it rather
//! than an empty value. [`IssueQuery`] says which issues to find (assigned to
//! me, open, in these teams, with these labels…) and becomes Linear's
//! `IssueFilter`; [`LinearClient::search_issues`] pages through the result.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::credentials::{Account, Auth, Credentials};
use crate::http;
use crate::{Error, Result};

/// A client for the signed-in person.
#[derive(Clone, Debug)]
pub struct LinearClient {
    auth: Auth,
}

/// The signed-in person.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: String,
    pub organization: Organization,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Organization {
    pub name: String,
    pub url_key: String,
}

impl Viewer {
    pub fn account(&self) -> Account {
        Account {
            name: self.name.clone(),
            email: self.email.clone(),
            organization: self.organization.name.clone(),
            url_key: self.organization.url_key.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowState {
    pub name: String,
    /// `triage`, `backlog`, `unstarted`, `started`, `completed` or `canceled`.
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Team {
    pub key: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Labels {
    pub nodes: Vec<Named>,
}

/// An issue as lists show it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub id: String,
    /// `TEM-9`.
    pub identifier: String,
    /// Linear's schema has this as a float.
    pub number: f64,
    pub title: String,
    pub url: String,
    pub updated_at: String,
    /// 0 none, 1 urgent, 2 high, 3 medium, 4 low.
    #[serde(default)]
    pub priority: f64,
    pub state: WorkflowState,
    pub team: Team,
    pub assignee: Option<Named>,
    pub creator: Option<Named>,
    #[serde(default)]
    pub labels: Labels,
}

/// An issue in full.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub description: Option<String>,
    /// The branch name Linear suggests (`me/tem-9-title`).
    pub branch_name: String,
}

/// One page of a search.
#[derive(Clone, Debug, PartialEq)]
pub struct Page<T> {
    pub nodes: Vec<T>,
    /// Pass to the next call to go on, when there is more.
    pub next: Option<String>,
}

/// Whose issues.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mine {
    /// Anyone's.
    #[default]
    Any,
    Assigned,
    Created,
    AssignedOrCreated,
}

/// Which issues to find. The default finds every issue the signed-in
/// person can see, most recently updated first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IssueQuery {
    pub mine: Mine,
    /// Leave out completed and canceled issues.
    pub open_only: bool,
    /// Only these workflow state types (`started`, `unstarted`…).
    pub state_types: Vec<String>,
    /// Only these workflow states, by name (`In Progress`…).
    pub state_names: Vec<String>,
    /// Only these teams, by key (`TEM`).
    pub team_keys: Vec<String>,
    /// Only issues with at least one of these labels, by name.
    pub label_names: Vec<String>,
    /// Only these priorities (1 urgent … 4 low, 0 none).
    pub priorities: Vec<u8>,
    /// Only issues whose title contains this, case ignored.
    pub title_contains: Option<String>,
}

impl IssueQuery {
    /// Open issues assigned to or created by the signed-in person: what
    /// New Worktree's From Linear lists.
    pub fn open_mine() -> Self {
        Self { mine: Mine::AssignedOrCreated, open_only: true, ..Self::default() }
    }

    /// Linear's `IssueFilter` for this query.
    pub fn filter(&self) -> Value {
        let mut parts: Vec<Value> = Vec::new();
        let me = json!({ "isMe": { "eq": true } });
        match self.mine {
            Mine::Any => {}
            Mine::Assigned => parts.push(json!({ "assignee": me })),
            Mine::Created => parts.push(json!({ "creator": me })),
            Mine::AssignedOrCreated => {
                parts.push(json!({ "or": [{ "assignee": me }, { "creator": me }] }))
            }
        }
        if self.open_only {
            parts.push(json!({ "state": { "type": { "nin": ["completed", "canceled"] } } }));
        }
        if !self.state_types.is_empty() {
            parts.push(json!({ "state": { "type": { "in": self.state_types } } }));
        }
        if !self.state_names.is_empty() {
            parts.push(json!({ "state": { "name": { "in": self.state_names } } }));
        }
        if !self.team_keys.is_empty() {
            parts.push(json!({ "team": { "key": { "in": self.team_keys } } }));
        }
        if !self.label_names.is_empty() {
            parts.push(json!({ "labels": { "some": { "name": { "in": self.label_names } } } }));
        }
        if !self.priorities.is_empty() {
            parts.push(json!({ "priority": { "in": self.priorities } }));
        }
        if let Some(text) = self.title_contains.as_deref().filter(|t| !t.is_empty()) {
            parts.push(json!({ "title": { "containsIgnoreCase": text } }));
        }
        match parts.len() {
            0 => json!({}),
            1 => parts.pop().unwrap_or_default(),
            _ => json!({ "and": parts }),
        }
    }
}

const SUMMARY_FIELDS: &str = "id identifier number title url updatedAt priority \
     state { name type } team { key name } assignee { name } creator { name } \
     labels { nodes { name } }";

const VIEWER_QUERY: &str = "query Viewer { viewer { id name email organization { name urlKey } } }";

fn issue_query() -> String {
    format!(
        "query Issue($id: String!) {{ issue(id: $id) {{ {SUMMARY_FIELDS} description branchName }} }}"
    )
}

fn search_query() -> String {
    format!(
        "query Issues($filter: IssueFilter, $first: Int!, $after: String) {{ \
           issues(filter: $filter, first: $first, after: $after, orderBy: updatedAt) {{ \
             nodes {{ {SUMMARY_FIELDS} }} pageInfo {{ hasNextPage endCursor }} }} }}"
    )
}

#[derive(Deserialize)]
struct ViewerData {
    viewer: Viewer,
}

#[derive(Deserialize)]
struct IssueData {
    issue: Option<Issue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
struct IssuesData {
    issues: Connection<IssueSummary>,
}

/// What a GraphQL answer says, if not its data.
enum Answer {
    Data(Value),
    /// Linear did not accept who was asking.
    Refused(String),
    Failed(Error),
}

fn read_answer(reply: &http::Reply) -> Answer {
    let Some(json) = reply.json() else {
        return Answer::Failed(Error::Network(format!(
            "Linear answered HTTP {} with something other than JSON",
            reply.status
        )));
    };
    if let Some(error) = json["errors"].as_array().and_then(|errors| errors.first()) {
        let message = error["message"].as_str().unwrap_or("unknown error").to_owned();
        let code = error["extensions"]["code"].as_str().unwrap_or_default();
        if reply.status == 401 || code == "AUTHENTICATION_ERROR" {
            return Answer::Refused(message);
        }
        return Answer::Failed(Error::Api(message));
    }
    if reply.status == 401 {
        return Answer::Refused(format!("HTTP {}", reply.status));
    }
    match json.get("data") {
        Some(data) if !data.is_null() => Answer::Data(data.clone()),
        _ => Answer::Failed(Error::Api(format!("HTTP {} and no data", reply.status))),
    }
}

impl LinearClient {
    pub fn new(auth: Auth) -> Self {
        Self { auth }
    }

    /// The signed-in person's kept sign-in, against Linear itself.
    pub fn from_env() -> Self {
        Self::new(Auth::from_env())
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// Send a query with these credentials, refreshing once if Linear
    /// refuses them.
    fn send(&self, credentials: Credentials, body: &Value) -> Result<Value> {
        let mut credentials = credentials;
        for attempt in 0..2 {
            let authorization = credentials.authorization();
            let reply = http::post_json(&self.auth.endpoints().api, Some(&authorization), body)?;
            match read_answer(&reply) {
                Answer::Data(data) => return Ok(data),
                Answer::Failed(error) => return Err(error),
                Answer::Refused(detail) if attempt == 0 => {
                    credentials = self.auth.after_refusal(&credentials, &detail)?;
                }
                Answer::Refused(detail) => return Err(Error::SignInExpired(detail)),
            }
        }
        unreachable!("the loop returns on its second pass")
    }

    /// Run a query and read its `data` into `T`.
    pub fn query<T: DeserializeOwned>(&self, query: &str, variables: Value) -> Result<T> {
        self.query_as(self.auth.current()?, query, variables)
    }

    fn query_as<T: DeserializeOwned>(
        &self,
        credentials: Credentials,
        query: &str,
        variables: Value,
    ) -> Result<T> {
        let data = self.send(credentials, &json!({ "query": query, "variables": variables }))?;
        serde_json::from_value(data)
            .map_err(|error| Error::Api(format!("an answer Tempest could not read: {error}")))
    }

    /// The signed-in person.
    pub fn viewer(&self) -> Result<Viewer> {
        self.query::<ViewerData>(VIEWER_QUERY, json!({})).map(|data| data.viewer)
    }

    /// Who `credentials` belong to, before they are kept: checks a pasted
    /// key or a new sign-in. A refusal is not refreshed.
    pub fn viewer_for(&self, credentials: &Credentials) -> Result<Viewer> {
        let body = json!({ "query": VIEWER_QUERY, "variables": {} });
        let reply =
            http::post_json(&self.auth.endpoints().api, Some(&credentials.authorization()), &body)?;
        match read_answer(&reply) {
            Answer::Data(data) => serde_json::from_value::<ViewerData>(data)
                .map(|data| data.viewer)
                .map_err(|error| Error::Api(format!("an answer Tempest could not read: {error}"))),
            Answer::Refused(detail) => Err(Error::SignInExpired(detail)),
            Answer::Failed(error) => Err(error),
        }
    }

    /// One issue by identifier (`TEM-9`) or ID; `None` if there is none the
    /// signed-in person can see.
    pub fn issue(&self, id: &str) -> Result<Option<Issue>> {
        match self.query::<IssueData>(&issue_query(), json!({ "id": id })) {
            Ok(data) => Ok(data.issue),
            // Linear answers an unknown issue with an error, not null.
            Err(Error::Api(message)) if message.to_ascii_lowercase().contains("not found") => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// One page (`first` at most 250) of the issues `query` finds, after
    /// the page `after` ended.
    pub fn search_issues(
        &self,
        query: &IssueQuery,
        first: u32,
        after: Option<&str>,
    ) -> Result<Page<IssueSummary>> {
        let variables =
            json!({ "filter": query.filter(), "first": first.clamp(1, 250), "after": after });
        let data: IssuesData = self.query(&search_query(), variables)?;
        let next =
            data.issues.page_info.has_next_page.then_some(()).and(data.issues.page_info.end_cursor);
        Ok(Page { nodes: data.issues.nodes, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_become_linear_filters() {
        assert_eq!(IssueQuery::default().filter(), json!({}));
        assert_eq!(
            IssueQuery { mine: Mine::Assigned, ..Default::default() }.filter(),
            json!({ "assignee": { "isMe": { "eq": true } } })
        );
        let query = IssueQuery {
            team_keys: vec!["TEM".into()],
            label_names: vec!["Bug".into()],
            priorities: vec![1, 2],
            ..IssueQuery::open_mine()
        };
        assert_eq!(
            query.filter(),
            json!({ "and": [
                { "or": [
                    { "assignee": { "isMe": { "eq": true } } },
                    { "creator": { "isMe": { "eq": true } } }
                ] },
                { "state": { "type": { "nin": ["completed", "canceled"] } } },
                { "team": { "key": { "in": ["TEM"] } } },
                { "labels": { "some": { "name": { "in": ["Bug"] } } } },
                { "priority": { "in": [1, 2] } }
            ] })
        );
    }
}
