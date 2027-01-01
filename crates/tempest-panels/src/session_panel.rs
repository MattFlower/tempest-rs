//! The Session panel: what the agent in front has done so far. Its
//! environment, how full its context window is, the files it changed,
//! the pages it showed, the pull requests it opened and what it looked up.
//!
//! The transcript is read off the main thread, every few seconds while
//! the panel is open, and only what was appended since the last read. For a
//! folder on an SSH host it is read there ([`PanelHost`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, EventEmitter, Hsla, SharedString, Window, div, px, relative};
use parking_lot::Mutex;
use tempest_core::attention::elapsed;
use tempest_core::change_review::progress::{
    ReviewProgress, ReviewStage, TaskState, list_active_reviews, list_reports,
};
use tempest_core::change_review::{ReviewReport, Tier};
use tempest_core::config::Paths;
use tempest_core::pr::review::{CheckState, Detail, DetailState, Mergeable};
use tempest_core::pr::watch::Watch;
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_history::insights::service::{AgentKind, ContextUsage, Insights, Request, Service};
use tempest_history::insights::{ArtifactKind, ContextKey, PlanFile, SourceKind};

use tempest_ui::ai_context_view::History;
use tempest_ui::theme;

pub const WIDTH: f32 = 300.;
const POLL: Duration = Duration::from_secs(3);
const POLL_ACTIVE_REVIEW: Duration = Duration::from_secs(1);
/// How often a host is asked for the branch and changes of its folder.
const HOST_WORK_EVERY: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub enum SessionPanelEvent {
    /// Open a file this session changed in the built-in editor with its
    /// session changes marked.
    OpenChangedFile { path: String, request: Request },
    /// Open a plan file written for this session in the Markdown viewer.
    OpenPlanFile(String),
    /// Open a plan file written for this session in the built-in editor.
    OpenPlanInEditor(String),
    /// Open this address in a browser tab.
    OpenUrl(String),
    /// Open this address in the system's browser.
    OpenExternally(String),
    /// Ask what a new pull request should say.
    CreatePr { draft: bool },
    /// Push the work to the worktree's pull request.
    PushPr,
    /// Ask for the address of a pull request that is the worktree's.
    LinkPr,
    /// Show a pull request's changes in PR Review.
    ViewChanges(String),
    /// Turn one of a pull request's watch options on or off.
    SetWatch { url: String, option: WatchOption, on: bool },
    /// Convert a pull request to a draft, or mark it ready for review.
    SetDraft { url: String, draft: bool },
    /// Leave a pull request out of the list.
    Dismiss(String),
    /// The pull requests the session opened, newest first, so that the
    /// app keeps up with them.
    /// `agent` is the kind of the agent whose session listed them.
    Listed { worktree_path: String, agent: Option<AgentKind>, urls: Vec<String> },
    /// Open the Change Reviews screen focused on this worktree (and optional review id).
    OpenChangeReviews { worktree_path: String, review_id: Option<String> },
}

/// Which of a pull request's watch options a menu item is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchOption {
    AutoFix,
    MergeWhenReady,
    AutoArchive,
}

/// The branch checked out in a host's folder, and its changes from the trunk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostWork {
    pub branch: Option<String>,
    /// None when they could not be counted.
    pub diff: Option<tempest_core::vcs::DiffStats>,
}

type ReadInsights = Arc<dyn Fn(&Request) -> Result<Insights, String> + Send + Sync>;

/// How the panel asks a host about one of its folders.
#[derive(Clone)]
pub struct PanelHost {
    /// What a session there has done.
    pub insights: ReadInsights,
    /// What there is to say of it without asking the host.
    pub basics: Arc<dyn Fn(&Request) -> Insights + Send + Sync>,
    pub work: Arc<dyn Fn() -> Result<HostWork, String> + Send + Sync>,
}

/// The agent tab the panel is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub request: Request,
    /// The worktree is a folder on an SSH host.
    pub on_host: bool,
    /// The tab's label, shown until the session has a title.
    pub label: String,
    /// The pull request opened from the worktree, if one was.
    pub pr_url: Option<String>,
    /// The tracked issue the worktree was started from, if any.
    pub issue: Option<tempest_core::issue::LinkedIssue>,
    /// The worktree's branch (or bookmark), and its changes from the trunk.
    pub branch: Option<String>,
    pub diff: Option<tempest_core::vcs::DiffStats>,
    /// What GitHub last said about each pull request, by address.
    pub statuses: std::collections::BTreeMap<String, Detail>,
    /// What each pull request is watched for, by address.
    pub watches: std::collections::BTreeMap<String, Watch>,
    /// The web pages open in the worktree's browser tabs: address and label.
    pub browser_urls: Vec<(String, String)>,
}

pub struct SessionPanel {
    /// The sections folded away, by their headings.
    folded: std::collections::HashSet<&'static str>,
    history: History,
    service: Arc<Mutex<Service>>,
    paths: Paths,
    target: Option<Target>,
    insights: Option<Insights>,
    /// Active (in-flight) change review for the current worktree, if any.
    active_review: Option<ReviewProgress>,
    /// Saved change reviews for the current worktree, newest first.
    recent_reviews: Vec<ReviewReport>,
    /// Counts requests, so an answer about another tab is ignored.
    request: u64,
    /// Every pull request is listed, not only the first few.
    show_all_prs: bool,
    /// Reads the session when the worktree is on an SSH host.
    host: Option<PanelHost>,
    /// The request a host has not answered yet: it is not asked again
    /// meanwhile, or one slower than the polling would never be heard.
    host_asked: Option<u64>,
    /// The branch and changes of a host's folder, as last read.
    host_work: Option<HostWork>,
    /// When they were last asked for, answered or not.
    host_work_asked: Option<Instant>,
    /// Why the host could not be asked, if it could not.
    host_error: Option<String>,
    /// Out of sight: a host is left alone.
    hidden: bool,
}

/// How many pull requests are listed before "Show more".
pub const PRS_SHOWN: usize = 4;

/// A pull request's address as statuses and watches are kept under it.
fn canonical(url: &str) -> String {
    tempest_core::pr::review::canonical_pr_url(url).unwrap_or_else(|| url.to_owned())
}

/// The pull requests a session opened, newest first, each once.
fn session_prs(insights: &Insights) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for pr in insights.pull_requests.iter().rev() {
        let url = canonical(&pr.url);
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

impl EventEmitter<SessionPanelEvent> for SessionPanel {}

/// How full a context window is, as a rounded whole-number percentage
/// (halves rounded up).
fn context_percent(context: &ContextUsage) -> u128 {
    let window = u128::from(context.window_tokens.max(1));
    let used = u128::from(context.used_tokens);
    (used * 100 + window / 2) / window
}

/// A token count in few characters: `950`, `1.5k`, `42k`, `1.2M`.
fn format_tokens(count: u64) -> String {
    // One decimal, halves rounded up, and no ".0".
    let trim = |value: f64| {
        format!("{:.1}", (value * 10.).round() / 10.).trim_end_matches(".0").to_owned()
    };
    match count {
        1_000_000.. => format!("{}M", trim(count as f64 / 1_000_000.)),
        10_000.. => format!("{}k", (count as f64 / 1000.).round()),
        1000.. => format!("{}k", trim(count as f64 / 1000.)),
        _ => count.to_string(),
    }
}

/// A path as the panel shows it: relative to where the session runs,
/// or with `~` for the home directory.
fn display_path(path: &str, cwd: &str, home: &str) -> String {
    let below = |dir: &str| path.strip_prefix(dir).filter(|rest| rest.starts_with('/'));
    if !cwd.is_empty()
        && let Some(rest) = below(cwd.trim_end_matches('/'))
    {
        return rest.trim_start_matches('/').to_owned();
    }
    if !home.is_empty() && (path == home || below(home).is_some()) {
        return format!("~{}", &path[home.len()..]);
    }
    path.to_owned()
}

/// A search query as Sources shows it, without secrets (also decoding
/// percent-encoded credentials and masking bare copies of secrets collected
/// from sibling Sources rows in the same session).
fn search_label_with_extra(query: &str, extra: &tempest_core::redact::CollectedSecrets) -> String {
    tempest_core::redact::without_secrets_in_search_query(query, extra)
}

#[cfg(test)]
fn search_label(query: &str) -> String {
    search_label_with_extra(query, &tempest_core::redact::CollectedSecrets::default())
}

/// An address as its host and the rest, without what in it may be secret.
fn url_label(url: &str) -> (String, String) {
    let url = tempest_core::url_utils::page_without_secrets(url);
    let Some((_, after)) = url.split_once("://") else {
        return (url, String::new());
    };
    let after = after.split('#').next().unwrap_or(after);
    match after.find(['/', '?']) {
        Some(at) => {
            let rest = &after[at..];
            (after[..at].to_owned(), if rest == "/" { String::new() } else { rest.to_owned() })
        }
        None => (after.to_owned(), String::new()),
    }
}

/// How long ago, for a row: `now`, `5m`, `3h`, `2d`.
fn relative_time(timestamp: Option<&str>, now: u64) -> String {
    match timestamp.and_then(parse_iso8601) {
        Some(then) if then >= 0 && now.saturating_sub(then as u64) < 60_000 => "now".to_owned(),
        Some(then) if then >= 0 => elapsed(then as u64, now),
        _ => String::new(),
    }
}

fn category_color(key: ContextKey) -> Hsla {
    match key {
        ContextKey::System => theme::overlay(),
        ContextKey::Attachments => theme::mauve(),
        ContextKey::User => theme::green(),
        ContextKey::Assistant => theme::blue(),
        ContextKey::ToolCalls => theme::yellow(),
        ContextKey::ToolResults => theme::red(),
    }
}

impl SessionPanel {
    pub fn new(
        history: History,
        service: Arc<Mutex<Service>>,
        paths: Paths,
        cx: &mut Context<Self>,
    ) -> Self {
        // A running session keeps writing: read what is new. Poll faster while
        // a change review is actively running so progress and elapsed time stay live.
        cx.spawn(async move |this, cx| {
            loop {
                let delay = this
                    .read_with(cx, |panel, _| {
                        if panel.active_review.is_some() { POLL_ACTIVE_REVIEW } else { POLL }
                    })
                    .unwrap_or(POLL);
                cx.background_executor().timer(delay).await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            // Environment, Context, and Files start folded so the panel keeps
            // the Changes summary + PR look until opened.
            folded: std::collections::HashSet::from(["Environment", "Context", "Files"]),
            history,
            service,
            paths,
            target: None,
            insights: None,
            active_review: None,
            recent_reviews: Vec::new(),
            request: 0,
            show_all_prs: false,
            host: None,
            host_asked: None,
            host_work: None,
            host_work_asked: None,
            host_error: None,
            hidden: false,
        }
    }

    /// Canonical pull request URLs currently displayed from the active
    /// session's transcript for `worktree_path` (newest first), or `None` if
    /// insights have not loaded for that worktree yet.
    pub fn listed_pr_urls_for(&self, worktree_path: &str) -> Option<Vec<String>> {
        let target = self.target.as_ref()?;
        if target.request.workspace_path != worktree_path {
            return None;
        }
        self.insights.as_ref().map(session_prs)
    }

    /// How to reach the host of the next target, if it is on one.
    pub fn set_host(&mut self, host: Option<PanelHost>) {
        self.host = host;
    }

    /// The panel is not on screen. It is again with the next target.
    pub fn hide(&mut self) {
        self.hidden = true;
    }

    fn on_host(&self) -> bool {
        self.target.as_ref().is_some_and(|target| target.on_host)
    }

    /// Point the panel at an agent tab, or at none.
    pub fn set_target(&mut self, target: Option<Target>, cx: &mut Context<Self>) {
        let shown_again = std::mem::take(&mut self.hidden);
        if self.target == target {
            if shown_again && self.on_host() {
                self.refresh(cx);
            }
            return;
        }
        // Another session: what is shown is no longer about it.
        let same_session =
            self.target.as_ref().map(|t| &t.request) == target.as_ref().map(|t| &t.request);
        let same_worktree = self.target.as_ref().map(|t| t.request.workspace_path.as_str())
            == target.as_ref().map(|t| t.request.workspace_path.as_str());
        self.target = target;
        if !same_worktree {
            self.active_review = None;
            self.recent_reviews.clear();
            self.host_work = None;
            self.host_work_asked = None;
        }
        if !same_session {
            // What is still being read is of the one before.
            self.request += 1;
            self.insights = None;
            self.host_error = None;
            self.host_asked = None;
        }
        if !same_session || shown_again && self.on_host() {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// Trigger an immediate refresh (e.g. right after starting a review in the app).
    pub fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn active_review(&self) -> Option<&ReviewProgress> {
        self.active_review.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn host_work(&self) -> Option<&HostWork> {
        self.host_work.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn recent_review_count(&self) -> usize {
        self.recent_reviews.len()
    }

    /// [`Self::refresh`] for a folder on an SSH host.
    fn refresh_on_host(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.hidden || self.host_asked.is_some() {
            return;
        }
        let Some(host) = self.host.clone() else {
            self.host_error =
                Some("Tempest is running without herdr-core, so it cannot reach hosts.".to_owned());
            return cx.notify();
        };
        self.request += 1;
        let request = self.request;
        self.host_asked = Some(request);
        let work_due = self.host_work_asked.is_none_or(|at| at.elapsed() >= HOST_WORK_EVERY);
        let worktree_path = target.request.workspace_path.clone();
        cx.spawn(async move |this, cx| {
            let (insights, work) = cx
                .background_executor()
                .spawn(async move {
                    let insights = (host.insights)(&target.request);
                    (insights, work_due.then(|| (host.work)()))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.host_asked != Some(request) {
                    return;
                }
                this.host_asked = None;
                if let Some(work) = work {
                    this.host_work_asked = Some(Instant::now());
                    // Without an answer, what was last read stands.
                    if let Ok(mut work) = work {
                        // Nor were the changes counted: those of this branch
                        // stay, if its name says for sure that it is the same.
                        let is_sure = |name: &String| !name.contains(char::REPLACEMENT_CHARACTER);
                        if work.diff.is_none()
                            && let Some(before) = this.host_work.take()
                            && before.branch == work.branch
                            && work.branch.as_ref().is_some_and(is_sure)
                        {
                            work.diff = before.diff;
                        }
                        this.host_work = Some(work);
                    }
                }
                match insights {
                    Ok(insights) => {
                        this.host_error = None;
                        this.show_insights(insights, worktree_path, cx);
                    }
                    // What was read before is still what the session did.
                    Err(error) => {
                        this.host_error =
                            Some(tempest_core::url_utils::without_secrets_in_output(&error))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Take over what was read of the session. Whether it is news.
    fn show_insights(
        &mut self,
        insights: Insights,
        worktree_path: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.insights.as_ref() == Some(&insights) {
            return false;
        }
        let urls = session_prs(&insights);
        let listed = self.insights.as_ref().map(session_prs);
        let agent = insights.agent_kind;
        self.insights = Some(insights);
        if listed.as_ref() != Some(&urls) {
            cx.emit(SessionPanelEvent::Listed { worktree_path, agent, urls });
        }
        true
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(target) = self.target.clone().filter(|_| self.on_host()) {
            return self.refresh_on_host(target, cx);
        }
        self.request += 1;
        let request = self.request;
        let Some(target) = self.target.clone() else {
            return;
        };
        let (history, service, paths) =
            (self.history.clone(), self.service.clone(), self.paths.clone());
        let worktree_path = target.request.workspace_path.clone();
        let review_wt = worktree_path.clone();
        cx.spawn(async move |this, cx| {
            let (insights, active_review, recent_reviews) = cx
                .background_executor()
                .spawn(async move {
                    let insights = service.lock().insights(history.aggregator(), &target.request);
                    let active = list_active_reviews(&paths, Some(&review_wt)).into_iter().next();
                    let recent = list_reports(&paths, Some(&review_wt));
                    (insights, active, recent)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                let mut changed = this.show_insights(insights, worktree_path, cx);
                if this.active_review != active_review {
                    this.active_review = active_review;
                    changed = true;
                }
                if this.recent_reviews != recent_reviews {
                    this.recent_reviews = recent_reviews;
                    changed = true;
                }
                if changed || this.active_review.is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- Rendering ---

    fn section(title: &str) -> gpui_kit::Div {
        div()
            .px_3()
            .pt_3()
            .pb_1()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .child(title.to_uppercase())
    }

    /// The heading of a section that can be folded away: click it to fold or
    /// unfold. An optional summary (such as a count or percentage) sits beside
    /// the title.
    fn folding_section(
        &self,
        title: &'static str,
        summary: Option<String>,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        use gpui_kit::component::{Icon, IconName, Sizable as _};
        let folded = self.folded.contains(title);
        let mut heading = div()
            .id(SharedString::from(format!("panel-section-{title}")))
            .debug_selector(move || format!("panel-section-{title}"))
            .px_3()
            .pt_3()
            .pb_1()
            .flex()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(theme::overlay())
            .hover(|style| style.text_color(theme::text()))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.folded.remove(title) {
                    this.folded.insert(title);
                }
                cx.notify();
            }))
            .child(
                Icon::new(if folded { IconName::ChevronRight } else { IconName::ChevronDown })
                    .with_size(px(11.)),
            )
            .child(title.to_uppercase());
        if let Some(summary) = summary {
            heading = heading.child(
                div()
                    .debug_selector(move || format!("panel-section-{title}-summary"))
                    .pl_1()
                    .child(summary),
            );
        }
        heading
    }

    fn key_value(label: &'static str, value: String) -> gpui_kit::Div {
        div()
            .px_3()
            .py_0p5()
            .flex()
            .gap_2()
            .text_size(px(12.))
            .child(div().w(px(72.)).flex_none().text_color(theme::overlay()).child(label))
            .child(div().flex_1().truncate().child(value))
    }

    fn row(id: String) -> gpui_kit::Stateful<gpui_kit::Div> {
        let name = id.clone();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || name)
            .mx_1()
            .px_2()
            .h(px(24.))
            .flex()
            .items_center()
            .gap_2()
            .rounded_sm()
            .text_size(px(12.))
            .hover(|style| style.bg(theme::surface0()))
    }

    fn empty(text: &'static str) -> gpui_kit::Div {
        div().px_3().py_1().text_size(px(12.)).text_color(theme::overlay()).child(text)
    }

    fn render_environment(
        &self,
        insights: &Insights,
        home: &str,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let section = div().child(self.folding_section("Environment", None, cx));
        if self.folded.contains("Environment") {
            return section;
        }
        let mut details = div()
            .debug_selector(|| "panel-environment-body".to_owned())
            .child(Self::key_value(
                "Machine",
                format!("{}@{}", insights.machine.user, insights.machine.hostname),
            ))
            .child(Self::key_value("Folder", display_path(&insights.cwd, "", home)));
        if let Some(branch) = &insights.git_branch {
            let worktree = if insights.is_worktree == Some(true) { " (worktree)" } else { "" };
            details = details.child(Self::key_value("Branch", format!("{branch}{worktree}")));
        }
        if let Some(model) = &insights.model {
            details = details.child(Self::key_value("Model", model.clone()));
        }
        for dir in &insights.additional_directories {
            details = details.child(Self::key_value("Added dir", display_path(dir, "", home)));
        }
        if insights.turns > 0 || insights.tool_calls > 0 {
            details = details.child(Self::key_value(
                "Activity",
                format!("{} turns · {} tool calls", insights.turns, insights.tool_calls),
            ));
        }
        section.child(details)
    }

    fn render_context(&self, insights: &Insights, cx: &mut Context<Self>) -> gpui_kit::Div {
        let folded = self.folded.contains("Context");
        let collapsed_summary = folded
            .then(|| {
                insights.context.as_ref().map(|context| format!("{}%", context_percent(context)))
            })
            .flatten();
        let heading = self.folding_section("Context", collapsed_summary, cx);
        if folded {
            return div().child(heading);
        }
        let Some(context) = &insights.context else {
            return div().child(heading).child(
                div().debug_selector(|| "panel-context-body".to_owned()).child(Self::empty(
                    if insights.session_id.is_some() {
                        "No usage reported yet"
                    } else {
                        "No session yet"
                    },
                )),
            );
        };
        let window = context.window_tokens.max(1) as f32;
        let percent = context_percent(context);
        let mut bar =
            div().mx_3().h(px(8.)).flex().rounded_sm().overflow_hidden().bg(theme::surface0());
        let mut legend = div().pt_1();
        for category in &context.categories {
            let color = category_color(category.key);
            bar = bar.child(div().h_full().w(relative(category.tokens as f32 / window)).bg(color));
            legend = legend.child(
                div()
                    .px_3()
                    .py_0p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .child(div().size(px(8.)).flex_none().rounded_sm().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme::subtext())
                            .child(category.label),
                    )
                    .child(
                        div().text_color(theme::overlay()).child(format_tokens(category.tokens)),
                    ),
            );
        }
        let mut summary = format!(
            "{} of {} ({percent}%)",
            format_tokens(context.used_tokens),
            format_tokens(context.window_tokens)
        );
        if context.compactions > 0 {
            summary.push_str(&format!(" · compacted {}×", context.compactions));
        }
        div().child(heading).child(
            div()
                .debug_selector(|| "panel-context-body".to_owned())
                .child(div().px_3().pb_1().text_size(px(12.)).child(summary))
                .child(bar)
                .child(legend),
        )
    }

    /// The pull requests listed: the worktree's own, then those the
    /// session opened, newest first; none that were dismissed.
    fn listed_prs(&self, insights: &Insights) -> Vec<String> {
        let target = self.target.as_ref();
        let own = target.and_then(|t| t.pr_url.as_deref()).map(canonical);
        let mut urls: Vec<String> = Vec::new();
        for url in own.into_iter().chain(session_prs(insights)) {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        let dismissed = |url: &String| {
            target.and_then(|t| t.watches.get(url)).is_some_and(|watch| watch.dismissed)
        };
        urls.retain(|url| !dismissed(url));
        urls
    }

    /// The worktree's changes in one line, what can be done with them,
    /// and the pull requests.
    fn render_changes(&self, insights: &Insights, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::button::{Button, DropdownButton};
        use gpui_kit::component::menu::PopupMenuItem;
        use gpui_kit::component::{Icon, Sizable as _};

        let Some(target) = &self.target else {
            return div().into_any_element();
        };
        let mut section = div()
            .debug_selector(|| "panel-changes-section".to_owned())
            .child(Self::section("Changes"));
        let view = cx.entity().downgrade();
        // Whether the worktree's own pull request is one more can be pushed to.
        let open_pr = target.pr_url.as_ref().is_some_and(|url| {
            target
                .statuses
                .get(url)
                .is_none_or(|detail| matches!(detail.state, DetailState::Open | DetailState::Draft))
        });
        let emit = move |event: fn() -> SessionPanelEvent| {
            let view = view.clone();
            move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut gpui_kit::App| {
                let view = view.clone();
                window.defer(cx, move |_, cx| {
                    let _ = view.update(cx, |_, cx| cx.emit(event()));
                });
            }
        };
        let main = if open_pr {
            Button::new("panel-push-pr").label("Push").tooltip("Push to the pull request")
        } else {
            Button::new("panel-create-pr").label("Create PR")
        };
        let main = main.on_click(emit(if open_pr {
            || SessionPanelEvent::PushPr
        } else {
            || SessionPanelEvent::CreatePr { draft: false }
        }));
        let menu_emit = emit.clone();
        let split = DropdownButton::new("panel-pr-actions").small().button(main).dropdown_menu(
            move |menu, _, _| {
                menu.item(
                    PopupMenuItem::new("Create PR…")
                        .on_click(menu_emit(|| SessionPanelEvent::CreatePr { draft: false })),
                )
                .item(
                    PopupMenuItem::new("Create Draft PR…")
                        .on_click(menu_emit(|| SessionPanelEvent::CreatePr { draft: true })),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Link Existing PR…")
                        .on_click(menu_emit(|| SessionPanelEvent::LinkPr)),
                )
            },
        );
        let work = self.host_work.as_ref();
        let diff = target.diff.or_else(|| work?.diff);
        let stats = diff.filter(|diff| diff.files_changed > 0);
        let branch = target.branch.clone().or_else(|| work?.branch.clone()).unwrap_or_else(|| {
            let unread = target.on_host && work.is_none();
            if unread { "Branch not read yet" } else { "No branch" }.to_owned()
        });
        section = section.child(
            div()
                .debug_selector(|| "panel-changes-summary".to_owned())
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.))
                .child(
                    Icon::new(IconName::FileDiff).with_size(px(14.)).text_color(theme::overlay()),
                )
                .child(
                    div().flex_1().min_w_0().truncate().text_color(theme::subtext()).child(branch),
                )
                .when_some(stats, |row, stats| {
                    row.child(
                        div()
                            .flex_none()
                            .text_color(theme::green())
                            .child(format!("+{}", stats.additions)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::red())
                            .child(format!("−{}", stats.deletions)),
                    )
                })
                .child(div().flex_none().child(split)),
        );

        if let Some(review_row) = self.render_change_review_summary(now_ms(), cx) {
            section = section.child(review_row);
        }
        let urls = self.listed_prs(insights);
        let shown = if self.show_all_prs { urls.len() } else { urls.len().min(PRS_SHOWN) };
        for (index, url) in urls.iter().take(shown).enumerate() {
            section = section.child(self.render_pr_row(index, url, insights, cx));
        }
        if urls.len() > PRS_SHOWN {
            let more = self.show_all_prs;
            section = section.child(
                div()
                    .id("panel-prs-more")
                    .debug_selector(|| "panel-prs-more".to_owned())
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme::text()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_all_prs = !this.show_all_prs;
                        cx.notify();
                    }))
                    .child(if more { "Show fewer" } else { "Show more" }),
            );
        }
        section.into_any_element()
    }

    /// The ticket and plan files guiding this session, shown above Changes.
    fn render_instructions(
        &self,
        insights: &Insights,
        home: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let issue = self.target.as_ref().and_then(|target| target.issue.as_ref());
        if issue.is_none() && insights.plans.is_empty() {
            return None;
        }
        let mut section = div()
            .debug_selector(|| "panel-instructions-section".to_owned())
            .child(Self::section("Instructions"));
        if let Some(issue) = issue {
            section = section.child(self.render_issue_row(issue, cx));
        }
        for (index, plan) in insights.plans.iter().enumerate() {
            section = section.child(self.render_plan_row(index, plan, &insights.cwd, home, cx));
        }
        Some(section.into_any_element())
    }

    fn render_plan_row(
        &self,
        index: usize,
        plan: &PlanFile,
        cwd: &str,
        home: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
        use gpui_kit::component::{Icon, Sizable as _};

        let view = cx.entity().downgrade();
        let menu_path = plan.path.clone();
        let more = Button::new(SharedString::from(format!("plan-menu-{index}")))
            .ghost()
            .xsmall()
            .icon(IconName::Ellipsis)
            .dropdown_menu(move |menu, _, _| {
                let open_editor = {
                    let (view, path) = (view.clone(), menu_path.clone());
                    PopupMenuItem::new("Open in editor").on_click(move |_, window, cx| {
                        let (view, path) = (view.clone(), path.clone());
                        window.defer(cx, move |_, cx| {
                            let _ = view.update(cx, |_, cx| {
                                cx.emit(SessionPanelEvent::OpenPlanInEditor(path))
                            });
                        });
                    })
                };
                let copy = {
                    let path = menu_path.clone();
                    PopupMenuItem::new("Copy path").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path.clone()))
                    })
                };
                menu.item(open_editor).item(copy)
            });

        let shown_path = display_path(&plan.path, cwd, home);
        let subtitle = if shown_path == plan.title { "Plan".to_owned() } else { shown_path };
        let open_path = plan.path.clone();
        div()
            .id(SharedString::from(format!("panel-plan:{}", plan.path)))
            .debug_selector(move || format!("panel-plan-{index}"))
            .mx_1()
            .px_2()
            .py_1()
            .flex()
            .items_start()
            .gap_2()
            .rounded_sm()
            .text_size(px(12.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(SessionPanelEvent::OpenPlanFile(open_path.clone()))
            }))
            .child(
                div().pt(px(2.)).flex_none().child(
                    Icon::new(IconName::BookOpen).with_size(px(14.)).text_color(theme::blue()),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(plan.title.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(subtitle),
                    ),
            )
            .child(div().flex_none().child(more))
            .into_any_element()
    }

    fn open_url_event(url: String, event: &gpui_kit::ClickEvent) -> SessionPanelEvent {
        if tempest_ui::keys::command_held(&event.modifiers()) {
            SessionPanelEvent::OpenExternally(url)
        } else {
            SessionPanelEvent::OpenUrl(url)
        }
    }

    fn render_issue_row(
        &self,
        issue: &tempest_core::issue::LinkedIssue,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
        use gpui_kit::component::{Icon, Sizable as _};

        let view = cx.entity().downgrade();
        let menu_url = issue.url.clone();
        let open_label = match issue.source {
            tempest_core::issue::IssueSource::Github => "Open on GitHub",
            tempest_core::issue::IssueSource::Linear => "Open in Linear",
            tempest_core::issue::IssueSource::Ptrack => "Open in ptrack",
        };
        let more =
            Button::new("issue-menu").ghost().xsmall().icon(IconName::Ellipsis).dropdown_menu(
                move |menu, _, _| {
                    let open_ext = {
                        let (view, url) = (view.clone(), menu_url.clone());
                        PopupMenuItem::new(open_label).on_click(move |_, window, cx| {
                            let (view, url) = (view.clone(), url.clone());
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |_, cx| {
                                    cx.emit(SessionPanelEvent::OpenExternally(url))
                                });
                            });
                        })
                    };
                    let copy = {
                        let url = menu_url.clone();
                        PopupMenuItem::new("Copy link").on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(url.clone()))
                        })
                    };
                    menu.item(open_ext).item(copy)
                },
            );

        let subtitle = match &issue.repo_slug {
            Some(slug) if !slug.is_empty() => format!("{slug}#{} · issue", issue.number),
            _ => match issue.source.tracker() {
                Some(tracker) => format!("{} · {tracker} issue", issue.label()),
                None => format!("#{} · issue", issue.number),
            },
        };
        let open_url = issue.url.clone();
        div()
            .id("panel-linked-issue")
            .debug_selector(|| "panel-linked-issue".to_owned())
            .mx_1()
            .px_2()
            .py_1()
            .flex()
            .items_start()
            .gap_2()
            .rounded_sm()
            .text_size(px(12.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                cx.emit(Self::open_url_event(open_url.clone(), event))
            }))
            .child(div().pt(px(2.)).flex_none().child(
                Icon::new(IconName::CircleAlert).with_size(px(14.)).text_color(theme::green()),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(issue.title.clone()))
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(subtitle)),
            )
            .child(div().flex_none().child(more))
            .into_any_element()
    }

    fn render_pr_row(
        &self,
        index: usize,
        url: &str,
        insights: &Insights,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
        use gpui_kit::component::{Icon, Sizable as _};

        let target = self.target.as_ref().expect("rows are drawn for a target");
        let detail = target.statuses.get(url);
        let watch = target.watches.get(url).cloned().unwrap_or_default();
        let (owner_repo, number) = match tempest_core::pr::review::parse_pr_reference(url) {
            Some((owner, repo, number)) => (format!("{owner}/{repo}"), number),
            None => (url.to_owned(), 0),
        };
        let _ = insights;
        let state = detail.map(|detail| detail.state);
        let color = match state {
            Some(DetailState::Open) => theme::green(),
            Some(DetailState::Draft) | None => theme::overlay(),
            Some(DetailState::Merged) => theme::mauve(),
            Some(DetailState::Closed) => theme::red(),
        };
        let title = detail
            .map(|detail| detail.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| owner_repo.clone());
        // Under the title: the number, and how the checks stand.
        let mut facts: Vec<(String, Hsla)> = vec![(format!("#{number}"), theme::overlay())];
        if let Some(detail) = detail {
            let count =
                |state: CheckState| detail.checks.iter().filter(|c| c.state == state).count();
            match state {
                Some(DetailState::Merged) => facts.push(("merged".into(), theme::mauve())),
                Some(DetailState::Closed) => facts.push(("closed".into(), theme::red())),
                Some(DetailState::Draft) => facts.push(("draft".into(), theme::overlay())),
                _ => {}
            }
            if matches!(state, Some(DetailState::Open | DetailState::Draft)) {
                if detail.mergeable == Mergeable::Conflicting {
                    facts.push(("conflicts".into(), theme::red()));
                }
                let (failed, pending) = (count(CheckState::Failure), count(CheckState::Pending));
                if failed > 0 {
                    facts.push((format!("{failed} failing"), theme::red()));
                } else if pending > 0 {
                    facts.push((format!("{pending} running"), theme::yellow()));
                } else if !detail.checks.is_empty() {
                    facts.push(("checks pass".into(), theme::green()));
                }
            }
        }
        let watching: Vec<&str> = [
            (watch.auto_fix, "auto-fix"),
            (watch.merge_when_ready, "auto-merge"),
            (watch.auto_archive, "auto-archive"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        if !watching.is_empty() {
            facts.push((watching.join(" · "), theme::blue()));
        }
        let mut second = div().flex().gap_1p5().text_size(px(11.));
        for (text, color) in facts {
            second = second.child(div().text_color(color).child(text));
        }

        let view = cx.entity().downgrade();
        let menu_url = url.to_owned();
        let is_draft = state == Some(DetailState::Draft);
        let is_open = matches!(state, Some(DetailState::Open | DetailState::Draft) | None);
        // A host's folder is not archived from here.
        let can_archive = !self.on_host();
        let more = Button::new(SharedString::from(format!("pr-menu-{index}")))
            .ghost()
            .xsmall()
            .icon(IconName::Ellipsis)
            .dropdown_menu(move |menu, _, _| {
                let item = |label: &str, event: SessionPanelEvent| {
                    let (view, event) = (view.clone(), std::rc::Rc::new(event));
                    PopupMenuItem::new(label.to_owned()).on_click(move |_, window, cx| {
                        let (view, event) = (view.clone(), event.clone());
                        // After the menu has closed and given focus back.
                        window.defer(cx, move |_, cx| {
                            let _ = view.update(cx, |_, cx| cx.emit(event.as_ref().clone()));
                        });
                    })
                };
                let url = menu_url.clone();
                let toggle = |label: &str, option: WatchOption, on: bool| {
                    item(label, SessionPanelEvent::SetWatch { url: url.clone(), option, on: !on })
                        .checked(on)
                        // A done one can still be turned off.
                        .disabled(!is_open && !on)
                };
                let copy = {
                    let url = url.clone();
                    PopupMenuItem::new("Copy link").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(url.clone()))
                    })
                };
                menu.item(item("Open on GitHub", SessionPanelEvent::OpenExternally(url.clone())))
                    .item(copy)
                    .separator()
                    .item(item("View changes", SessionPanelEvent::ViewChanges(url.clone())))
                    .separator()
                    .item(toggle("Auto-fix", WatchOption::AutoFix, watch.auto_fix))
                    .item(toggle(
                        "Merge when ready",
                        WatchOption::MergeWhenReady,
                        watch.merge_when_ready,
                    ))
                    .when(can_archive || watch.auto_archive, |menu| {
                        menu.item(toggle(
                            "Auto-archive on merge or close",
                            WatchOption::AutoArchive,
                            watch.auto_archive,
                        ))
                    })
                    .separator()
                    .item(
                        item(
                            if is_draft { "Ready for review" } else { "Convert to draft" },
                            SessionPanelEvent::SetDraft { url: url.clone(), draft: !is_draft },
                        )
                        .disabled(state.is_none() || !is_open),
                    )
                    .separator()
                    .item(item("Dismiss", SessionPanelEvent::Dismiss(url.clone())))
            });

        let open = url.to_owned();
        div()
            .id(SharedString::from(format!("pr-row-{index}")))
            .debug_selector(move || format!("pr-row-{index}"))
            .mx_1()
            .px_2()
            .py_1()
            .flex()
            .items_start()
            .gap_2()
            .rounded_sm()
            .text_size(px(12.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                cx.emit(Self::open_url_event(open.clone(), event))
            }))
            .child(
                div().pt(px(2.)).flex_none().child(
                    Icon::new(IconName::GitPullRequest).with_size(px(14.)).text_color(color),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(title))
                    .child(second),
            )
            .child(div().flex_none().child(more))
            .into_any_element()
    }

    fn render_active_change_review(
        &self,
        run: &ReviewProgress,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::{Icon, Sizable as _};

        let secs = now.saturating_sub(run.started_at_ms) / 1000;
        let elapsed_text = if secs < 60 {
            format!("{secs}s")
        } else {
            format!("{}m {:02}s", secs / 60, secs % 60)
        };
        let current_phase = run.stage.phase_index();
        let phases = ["Diff", "Review", "Pair", "Check"];

        let mut stepper = div().flex().items_center().gap_1().pt_1();
        for (idx, label) in phases.iter().enumerate() {
            let done = idx < current_phase;
            let active = idx == current_phase;
            let color = if done {
                theme::green()
            } else if active {
                theme::blue()
            } else {
                theme::overlay()
            };
            let bg = if done {
                theme::green().opacity(0.14)
            } else if active {
                theme::blue().opacity(0.18)
            } else {
                theme::surface0()
            };
            let mut pill = div()
                .flex_1()
                .px_1()
                .py_0p5()
                .rounded_sm()
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .gap_0p5()
                .text_size(px(10.))
                .text_color(color);
            if done {
                pill = pill.child(Icon::new(IconName::Check).with_size(px(9.)));
            }
            pill = pill.child((*label).to_owned());
            stepper = stepper.child(pill);
        }

        let mut header_right = div().flex().items_center().gap_1().flex_none();
        if let Some(src) = run.source_label() {
            header_right = header_right.child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(theme::surface1())
                    .text_size(px(9.5))
                    .text_color(theme::subtext())
                    .child(src.to_owned()),
            );
        }
        header_right = header_right
            .child(div().text_size(px(10.5)).text_color(theme::overlay()).child(elapsed_text))
            .child(
                div()
                    .text_color(theme::overlay())
                    .group_hover("panel-change-review-active", |style| {
                        style.text_color(theme::text())
                    })
                    .child(Icon::new(IconName::ChevronRight).with_size(px(11.))),
            );

        let wt = run.worktree.clone();
        let review_id = Some(run.id.clone());
        let mut card = div()
            .id("panel-change-review-active")
            .debug_selector(|| "panel-change-review-active".to_owned())
            .group("panel-change-review-active")
            .mx_2()
            .mt_2()
            .p_2p5()
            .rounded_md()
            .bg(theme::mantle())
            .border_1()
            .border_color(theme::blue().opacity(0.45))
            .cursor_pointer()
            .hover(|s| s.bg(theme::surface0()))
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new("Open in Change Reviews")
                    .build(window, cx)
            })
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(SessionPanelEvent::OpenChangeReviews {
                    worktree_path: wt.clone(),
                    review_id: review_id.clone(),
                });
            }))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(div().size(px(7.)).flex_none().rounded_full().bg(theme::blue()))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .truncate()
                                    .group_hover("panel-change-review-active", |style| {
                                        style.text_color(theme::blue())
                                    })
                                    .child("Change Review"),
                            ),
                    )
                    .child(header_right),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .child(div().text_color(theme::subtext()).truncate().child(run.stage.label()))
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::blue())
                            .child(format!("{}%", run.percent())),
                    ),
            )
            .child(
                div()
                    .h(px(5.))
                    .w_full()
                    .rounded_full()
                    .overflow_hidden()
                    .bg(theme::surface1())
                    .child(div().h_full().w(relative(run.progress_fraction())).bg(theme::blue())),
            )
            .child(stepper);

        // Per-reviewer breakdown while reviewing (or as compact summary during later stages)
        if !run.reviewers.is_empty() {
            let mut rows = div().pt_1().flex().flex_col().gap_0p5();
            for task in &run.reviewers {
                let (dot_color, status) = match task.state {
                    TaskState::Pending => (theme::overlay(), "pending".to_owned()),
                    TaskState::Running => (theme::blue(), "running…".to_owned()),
                    TaskState::Done => (theme::green(), format!("{} found", task.reported)),
                    TaskState::Failed => (theme::red(), "failed".to_owned()),
                };
                rows = rows.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .text_size(px(10.5))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .child(div().size(px(6.)).flex_none().rounded_full().bg(dot_color))
                                .child(
                                    div()
                                        .truncate()
                                        .text_color(theme::subtext())
                                        .child(task.label.clone()),
                                ),
                        )
                        .child(div().flex_none().text_color(dot_color).child(status)),
                );
            }
            card = card.child(rows);
        }

        if run.check_total > 0
            && matches!(
                run.stage,
                ReviewStage::Checking | ReviewStage::CheckingReading | ReviewStage::WeighingHarm
            )
        {
            card = card.child(
                div().pt_0p5().text_size(px(10.5)).text_color(theme::overlay()).child(format!(
                    "{}/{} check batches done",
                    run.check_completed.min(run.check_total),
                    run.check_total
                )),
            );
        }

        card.into_any_element()
    }

    fn render_change_review_summary(&self, now: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::{Icon, Sizable as _};

        let latest = self.recent_reviews.first()?;
        let count = self.recent_reviews.len();
        let fix = latest.in_tier(Tier::Fix).count();
        let ask = latest.in_tier(Tier::Ask).count();
        let partial = latest.reviewers.iter().any(|r| r.error.is_some());
        let (icon_color, status_text) = if fix > 0 {
            let suffix = if partial { " (partial)" } else { "" };
            (theme::red(), format!("{fix} fix, {ask} ask{suffix}"))
        } else if ask > 0 {
            let suffix = if partial { " (partial)" } else { "" };
            (theme::yellow(), format!("{ask} ask first{suffix}"))
        } else if partial {
            (theme::yellow(), "Partial (0 found)".to_owned())
        } else {
            (theme::green(), "Clean".to_owned())
        };
        let age = if now.saturating_sub(latest.created_at_ms) < 60_000 {
            "now".to_owned()
        } else {
            elapsed(latest.created_at_ms, now)
        };
        let src = match latest.invoked_by.as_deref() {
            Some("mcp") => " · MCP",
            Some("cli") => " · CLI",
            Some("app") => " · App",
            _ => "",
        };
        let subtitle = format!(
            "{status_text}{src} · {age} · {count} {}",
            if count == 1 { "run" } else { "runs" }
        );
        let wt = latest.worktree.clone();
        let latest_id = Some(latest.id.clone());
        Some(
            div()
                .id("panel-change-review-summary")
                .debug_selector(|| "panel-change-review-summary".to_owned())
                .group("panel-change-review-summary")
                .mx_1()
                .px_2()
                .py_1()
                .flex()
                .items_start()
                .gap_2()
                .rounded_sm()
                .text_size(px(12.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface0()))
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new("Open in Change Reviews")
                        .build(window, cx)
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SessionPanelEvent::OpenChangeReviews {
                        worktree_path: wt.clone(),
                        review_id: latest_id.clone(),
                    });
                }))
                .child(div().pt(px(2.)).flex_none().child(
                    Icon::new(IconName::FileSearch).with_size(px(14.)).text_color(icon_color),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .group_hover("panel-change-review-summary", |style| {
                                    style.text_color(theme::blue())
                                })
                                .child("Change Reviews"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .truncate()
                                .child(subtitle),
                        ),
                )
                .child(
                    div()
                        .pt(px(2.))
                        .flex_none()
                        .text_color(theme::overlay())
                        .group_hover("panel-change-review-summary", |style| {
                            style.text_color(theme::text())
                        })
                        .child(Icon::new(IconName::ChevronRight).with_size(px(12.))),
                )
                .into_any_element(),
        )
    }

    fn render_body(&self, insights: &Insights, cx: &mut Context<Self>) -> AnyElement {
        let home = insights.machine.home.clone();
        let now = now_ms();
        let mut body = div().id("session-panel-body").flex_1().overflow_y_scroll().pb_3();

        if let Some(run) = &self.active_review {
            body = body.child(self.render_active_change_review(run, now, cx));
        }

        // Environment
        body = body.child(self.render_environment(insights, &home, cx));
        // The context window is an agent's.
        if insights.agent_kind.is_some() {
            body = body.child(self.render_context(insights, cx));
        }
        if let Some(instructions) = self.render_instructions(insights, &home, cx) {
            body = body.child(instructions);
        }
        body = body.child(self.render_changes(insights, cx));
        let folded = |title: &str| self.folded.contains(title);

        // Files edited by this session: click opens with session changes marked.
        if insights.agent_kind.is_some() && !insights.files.is_empty() {
            body = body.child(self.folding_section(
                "Files",
                Some(insights.files.len().to_string()),
                cx,
            ));
            let request =
                self.target.as_ref().map(|target| target.request.clone()).unwrap_or_else(|| {
                    Request {
                        workspace_path: insights.cwd.clone(),
                        agent_kind: insights.agent_kind,
                        session_id: insights.session_id.clone(),
                    }
                });
            let session_key =
                format!("{:?}:{}", request.agent_kind, request.session_id.as_deref().unwrap_or(""));
            for file in insights.files.iter().filter(|_| !folded("Files")) {
                let path = file.path.clone();
                let request = request.clone();
                let shown = display_path(&file.path, &insights.cwd, &home);
                let (name, dir) =
                    shown.rsplit_once('/').map_or((shown.as_str(), ""), |(dir, name)| (name, dir));
                // Key by session + file path so a 3 s poll reordering the list
                // between mouse-down and mouse-up cannot route the click to a
                // different file.
                let mut row = Self::row(format!("session-file:{session_key}:{}", file.path))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenChangedFile {
                            path: path.clone(),
                            request: request.clone(),
                        })
                    }))
                    .child(div().flex_none().max_w(px(150.)).truncate().child(name.to_owned()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(dir.to_owned()),
                    );
                if file.added > 0 {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::green())
                            .child(format!("+{}", file.added)),
                    );
                }
                if file.removed > 0 {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::red())
                            .child(format!("−{}", file.removed)),
                    );
                }
                body = body.child(row);
            }
        }

        // Artifacts
        if !insights.artifacts.is_empty() {
            body = body.child(self.folding_section(
                "Artifacts",
                Some(insights.artifacts.len().to_string()),
                cx,
            ));
        }
        let artifacts = insights.artifacts.iter().enumerate().filter(|_| !folded("Artifacts"));
        for (index, artifact) in artifacts {
            let kind = match artifact.kind {
                ArtifactKind::Webpage => "page",
                ArtifactKind::Markdown => "doc",
                ArtifactKind::Mermaid => "diagram",
                ArtifactKind::Published => "published",
            };
            // A published page opens where it is; the others open their rendered file.
            let address = match (&artifact.url, &artifact.file_path) {
                (Some(url), _) => Some(url.clone()),
                (None, Some(file)) => Some(tempest_core::url_utils::file_url(file)),
                (None, None) => None,
            };
            let mut row = Self::row(format!("artifact-{index}"))
                .child(div().flex_1().truncate().child(artifact.title.clone()))
                .child(
                    div().flex_none().text_size(px(11.)).text_color(theme::overlay()).child(kind),
                );
            if artifact.updates > 1 {
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(format!("×{}", artifact.updates)),
                );
            }
            // A click opens it in a browser tab, ⌘-click in the system's browser.
            if let Some(address) = address {
                let open_externally =
                    tempest_core::keystroke::shortcut_label("⌘-click to open in your browser");
                let tip = match artifact.kind {
                    ArtifactKind::Published => format!("{address}\n{open_externally}"),
                    _ => open_externally.to_owned(),
                };
                row = row
                    .cursor_pointer()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                        cx.emit(Self::open_url_event(address.clone(), event))
                    }));
            } else {
                row = row.text_color(theme::overlay());
            }
            body = body.child(row);
        }

        // Sources: what the session searched for and fetched, and the
        // pages open in the worktree's browser tabs.
        let browser_urls =
            self.target.as_ref().map(|target| target.browser_urls.clone()).unwrap_or_default();
        let source_count = insights.sources.len() + browser_urls.len();
        if source_count > 0 {
            body = body.child(self.folding_section("Sources", Some(source_count.to_string()), cx));
        }
        let mut shared_search_secrets = tempest_core::redact::CollectedSecrets::default();
        if !folded("Sources") {
            // Collect from Search rows first so earlier Fetch rows cannot
            // displace Search credentials from the bounded shared budget.
            for source in insights.sources.iter().filter(|s| s.kind == SourceKind::Search) {
                tempest_core::redact::collect_search_query_secrets(
                    &source.target,
                    &mut shared_search_secrets,
                );
            }
            for source in insights.sources.iter().filter(|s| s.kind != SourceKind::Search) {
                tempest_core::redact::collect_search_query_secrets(
                    &source.target,
                    &mut shared_search_secrets,
                );
            }
        }
        let sources = insights.sources.iter().enumerate().filter(|_| !folded("Sources"));
        for (index, source) in sources {
            let mut row = Self::row(format!("source-{index}"));
            row = match source.kind {
                SourceKind::Search => {
                    // The same search, in a browser tab (redacted so clicking
                    // a query that contained a secret does not send it out).
                    let shown = search_label_with_extra(&source.target, &shared_search_secrets);
                    let url = tempest_core::url_utils::search_url(&shown);
                    row.cursor_pointer()
                        .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                            cx.emit(Self::open_url_event(url.clone(), event))
                        }))
                        .child(div().flex_none().text_color(theme::overlay()).child("search"))
                        .child(div().flex_1().truncate().child(shown))
                }
                SourceKind::Fetch => {
                    let (host, rest) = url_label(&source.target);
                    let url = source.target.clone();
                    row.cursor_pointer()
                        .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                            cx.emit(Self::open_url_event(url.clone(), event))
                        }))
                        .child(div().flex_none().max_w(px(140.)).truncate().child(host))
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(rest),
                        )
                }
            };
            let mut detail = relative_time(source.last_at.as_deref(), now);
            if source.count > 1 {
                detail = format!("×{} {detail}", source.count);
            }
            body = body.child(row.child(
                div().flex_none().text_size(px(11.)).text_color(theme::overlay()).child(detail),
            ));
        }
        if !browser_urls.is_empty() && !folded("Sources") {
            body = body.child(
                div()
                    .px_3()
                    .pt_2()
                    .pb_0p5()
                    .text_size(px(10.))
                    .text_color(theme::overlay())
                    .child("OPEN IN BROWSER PANES"),
            );
        }
        let open_pages = browser_urls.into_iter().enumerate().filter(|_| !folded("Sources"));
        for (index, (url, _)) in open_pages {
            let (host, rest) = url_label(&url);
            body = body.child(
                Self::row(format!("browser-source-{index}"))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, event: &gpui_kit::ClickEvent, _, cx| {
                        cx.emit(Self::open_url_event(url.clone(), event))
                    }))
                    .child(div().flex_none().max_w(px(140.)).truncate().child(host))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(rest),
                    ),
            );
        }
        body.into_any_element()
    }
}

impl Render for SessionPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = div()
            .w_full()
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme::surface0())
            .bg(theme::crust());
        let Some(target) = &self.target else {
            return panel.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .text_color(theme::overlay())
                    .child(div().text_size(px(13.)).child("No worktree selected")),
            );
        };
        let agent = match target.request.agent_kind {
            Some(AgentKind::Claude) => "Claude",
            Some(AgentKind::Codex) => "Codex",
            Some(AgentKind::Pi) => "Pi",
            Some(AgentKind::Antigravity) => "Antigravity",
            Some(AgentKind::Vibe) => "Mistral Vibe",
            None => "Agent",
        };
        let title = self.insights.as_ref().and_then(|insights| insights.title.clone());
        let session = match (&target.request.agent_kind, &target.request.session_id) {
            (None, _) => "No agent in this worktree".to_owned(),
            (Some(_), Some(id)) => format!("{agent} · {}", id.rsplit('/').next().unwrap_or(id)),
            (Some(_), None) => format!("{agent} · no session yet"),
        };
        let header = div()
            .flex_none()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .truncate()
                    .text_size(px(13.))
                    .child(title.unwrap_or_else(|| target.label.clone())),
            )
            .child(div().truncate().text_size(px(11.)).text_color(theme::overlay()).child(session));
        let error = self.host_error.clone();
        // The ticket, branch and pull requests do not depend on the transcript.
        let basics = || {
            let host = self.host.as_ref().filter(|_| error.is_some())?;
            Some((host.basics)(&self.target.as_ref()?.request))
        };
        let body = match self.insights.clone().or_else(basics) {
            Some(insights) => Some(self.render_body(&insights, cx)),
            None if error.is_some() => None,
            None => Some(Self::empty("Reading the session…").into_any_element()),
        };
        panel
            .child(header)
            .children(error.map(|error| {
                div()
                    .debug_selector(|| "panel-host-error".to_owned())
                    .flex_none()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::yellow())
                    .child(error)
            }))
            .children(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_paths_and_addresses_are_shortened() {
        let shown: Vec<String> =
            [950, 1000, 1500, 9999, 10_000, 42_400, 999_999, 1_000_000, 1_250_000]
                .map(format_tokens)
                .into();
        assert_eq!(shown, ["950", "1k", "1.5k", "10k", "10k", "42k", "1000k", "1M", "1.3M"]);

        assert_eq!(display_path("/ws/app/src/a.rs", "/ws/app", "/Users/me"), "src/a.rs");
        assert_eq!(display_path("/ws/app/src/a.rs", "/ws/app/", "/Users/me"), "src/a.rs");
        assert_eq!(
            display_path("/ws/application/a.rs", "/ws/app", "/Users/me"),
            "/ws/application/a.rs"
        );
        assert_eq!(display_path("/Users/me/notes/a.md", "/ws/app", "/Users/me"), "~/notes/a.md");
        assert_eq!(display_path("/Users/me", "", "/Users/me"), "~");
        assert_eq!(display_path("/etc/hosts", "/ws/app", "/Users/me"), "/etc/hosts");

        let label = |url: &str| url_label(url);
        assert_eq!(
            label("https://example.com/docs/a?x=1#top"),
            ("example.com".into(), "/docs/a?…".into())
        );
        assert_eq!(label("https://u:pw@x.test/a?k=demo"), ("x.test".into(), "/a?…".into()));
        assert_eq!(label("https://example.com/"), ("example.com".into(), String::new()));
        assert_eq!(label("https://example.com"), ("example.com".into(), String::new()));
        assert_eq!(label("not a url"), ("not a url".into(), String::new()));
        assert_eq!(
            label("Authorization: Bearer demo-token-12345 https://example.com/api"),
            ("Authorization: Bearer …".into(), String::new())
        );
        assert_eq!(
            label("https://example.com/Authorization: Basic dXNlcjpwYXNz"),
            ("example.com".into(), "/Authorization: Basic …".into())
        );
        assert_eq!(
            search_label("curl -H 'Authorization: Bearer demo-token-12345' 401"),
            "curl -H 'Authorization: Bearer …' 401"
        );
        assert_eq!(search_label("Authorization: Basic dXNlcjpwYXNz"), "Authorization: Basic …");
        assert_eq!(search_label("why did apikey%3Ddemo-pass fail"), "why did apikey=… fail");

        let now = 1_767_323_045_000; // 2026-01-02T03:04:05Z
        assert_eq!(relative_time(Some("2026-01-02T03:03:35Z"), now), "now");
        assert_eq!(relative_time(Some("2026-01-02T02:04:05Z"), now), "1h");
        assert_eq!(relative_time(Some("soon"), now), "");
        assert_eq!(relative_time(None, now), "");
    }

    #[gpui_kit::test]
    fn searches_and_open_browser_pages_are_among_the_sources(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;
        use tempest_history::insights::{PullRequest, Source};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let history = History::default();
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                history,
                Arc::new(Mutex::new(service)),
                Paths::new(dir.path().join("data")),
                cx,
            )
        });
        let linked = "https://github.com/o/r/pull/12".to_owned();
        let linked_issue = tempest_core::issue::LinkedIssue {
            source: tempest_core::issue::IssueSource::Github,
            number: 42,
            title: "Fix login timeout".into(),
            url: "https://github.com/o/r/issues/42".into(),
            repo_slug: Some("o/r".into()),
            identifier: None,
        };
        let target = Target {
            request: Request {
                workspace_path: dir.path().to_string_lossy().into_owned(),
                agent_kind: None,
                session_id: None,
            },
            on_host: false,
            label: "ws".into(),
            pr_url: Some(linked.clone()),
            issue: Some(linked_issue.clone()),
            branch: Some("feature".into()),
            diff: None,
            statuses: Default::default(),
            watches: [(
                "https://github.com/o/r/pull/9".to_owned(),
                Watch { dismissed: true, ..Watch::default() },
            )]
            .into(),
            browser_urls: vec![("https://bun.sh/docs".into(), "Docs".into())],
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();
        // What a session would have looked up and opened.
        panel.update(cx, |panel, cx| {
            let insights = panel.insights.as_mut().expect("the worktree was read");
            insights.sources = vec![
                Source {
                    target: "gpui list & scroll".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "Authorization: Bearer demo-token-12345".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "apikey=orchid-pass".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "why was orchid-pass rejected".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "why did apikey%3Dpercent-pass fail".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "https://user:fetched-pass@example.test/docs".into(),
                    kind: SourceKind::Fetch,
                    count: 1,
                    last_at: None,
                },
                Source {
                    target: "why was fetched-pass rejected".into(),
                    kind: SourceKind::Search,
                    count: 1,
                    last_at: None,
                },
            ];
            insights.pull_requests = vec![
                PullRequest { url: linked.clone(), repo: "o/r".into(), number: 12 },
                PullRequest {
                    url: "https://github.com/o/r/pull/9".into(),
                    repo: "o/r".into(),
                    number: 9,
                },
                PullRequest {
                    url: "https://github.com/o/r/pull/14".into(),
                    repo: "o/r".into(),
                    number: 14,
                },
            ];
            cx.notify();
        });
        cx.run_until_parked();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| match event {
                SessionPanelEvent::OpenUrl(url) => seen.borrow_mut().push(("tab", url.clone())),
                SessionPanelEvent::OpenExternally(url) => {
                    seen.borrow_mut().push(("system", url.clone()))
                }
                _ => {}
            })
            .detach();
        });
        // The worktree's own pull request first, then the session's newest;
        // the dismissed one is left out, and the same one is not listed twice.
        let listed =
            panel.read_with(cx, |panel, _| panel.listed_prs(panel.insights.as_ref().unwrap()));
        assert_eq!(listed, [linked.as_str(), "https://github.com/o/r/pull/14"]);
        assert!(cx.debug_bounds("pr-row-2").is_none());
        // A search is run again in a browser; a page that is open is gone
        // to; the linked issue and a pull request are shown.
        for name in ["source-0", "browser-source-0", "panel-linked-issue", "pr-row-1"] {
            let at = cx.debug_bounds(name).unwrap_or_else(|| panic!("{name} is drawn")).center();
            cx.simulate_click(at, Modifiers::default());
        }
        assert_eq!(
            *opened.borrow(),
            [
                ("tab", "https://www.google.com/search?q=gpui%20list%20%26%20scroll".to_owned()),
                ("tab", "https://bun.sh/docs".to_owned()),
                ("tab", linked_issue.url.clone()),
                ("tab", "https://github.com/o/r/pull/14".to_owned()),
            ]
        );
        opened.borrow_mut().clear();

        // Command-click opens any of them in the default OS browser; Option-click stays in-app.
        for name in ["source-0", "browser-source-0", "panel-linked-issue", "pr-row-1"] {
            let at = cx.debug_bounds(name).unwrap_or_else(|| panic!("{name} is drawn")).center();
            cx.simulate_click(at, Modifiers::command());
        }
        assert_eq!(
            *opened.borrow(),
            [
                ("system", "https://www.google.com/search?q=gpui%20list%20%26%20scroll".to_owned()),
                ("system", "https://bun.sh/docs".to_owned()),
                ("system", linked_issue.url.clone()),
                ("system", "https://github.com/o/r/pull/14".to_owned()),
            ]
        );
        opened.borrow_mut().clear();
        let issue_at = cx.debug_bounds("panel-linked-issue").expect("issue row is drawn").center();
        cx.simulate_click(issue_at, Modifiers::alt());
        assert_eq!(*opened.borrow(), [("tab", linked_issue.url.clone())]);

        // Clicking a search source that contained a secret opens the redacted query,
        // including bare copies from sibling queries and percent-encoded assignments.
        opened.borrow_mut().clear();
        for (row, forbidden) in [
            ("source-1", "demo-token-12345"),
            ("source-3", "orchid-pass"),
            ("source-4", "percent-pass"),
            ("source-6", "fetched-pass"),
        ] {
            let bounds = cx.debug_bounds(row).unwrap_or_else(|| panic!("{row} is drawn")).center();
            cx.simulate_click(bounds, Modifiers::default());
            let last = opened.borrow().last().expect("click opened a search").1.clone();
            assert!(!last.contains(forbidden), "{row} leaked {forbidden} in {last}");
        }

        // Folded away, neither kind of source is drawn; the count stays.
        panel.update(cx, |panel, cx| {
            panel.folded.insert("Sources");
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("source-0").is_none());
        assert!(cx.debug_bounds("browser-source-0").is_none());
    }

    #[gpui_kit::test]
    fn clicking_a_changed_file_emits_open_changed_file_with_session_request(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_history::insights::ChangedFile;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let history = History::default();
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                history,
                Arc::new(Mutex::new(service)),
                Paths::new(dir.path().join("data")),
                cx,
            )
        });
        let request = Request {
            workspace_path: dir.path().to_string_lossy().into_owned(),
            agent_kind: Some(AgentKind::Claude),
            session_id: Some("sess-123".into()),
        };
        let target = Target {
            request: request.clone(),
            on_host: false,
            label: "Claude".into(),
            pr_url: None,
            issue: None,
            branch: Some("main".into()),
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();
        let edited_path = dir.path().join("src/lib.rs").to_string_lossy().into_owned();
        panel.update(cx, |panel, cx| {
            let insights = panel.insights.as_mut().expect("insights loaded");
            insights.files = vec![ChangedFile {
                path: edited_path.clone(),
                edits: 1,
                added: 4,
                removed: 1,
                last_at: None,
            }];
            cx.notify();
        });
        cx.run_until_parked();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| {
                if let SessionPanelEvent::OpenChangedFile { path, request } = event {
                    seen.borrow_mut().push((path.clone(), request.clone()));
                }
            })
            .detach();
        });

        let row_id: &'static str =
            Box::leak(format!("session-file:Some(Claude):sess-123:{edited_path}").into_boxed_str());
        // Starts folded so the panel keeps its compact Changes + PR look until opened.
        assert!(cx.debug_bounds(row_id).is_none());
        let heading =
            cx.debug_bounds("panel-section-Files").expect("Files heading is drawn").center();
        cx.simulate_click(heading, Modifiers::default());
        cx.run_until_parked();

        let at = cx.debug_bounds(row_id).expect("file row is drawn once unfolded").center();
        cx.simulate_click(at, Modifiers::default());
        assert_eq!(*opened.borrow(), [(edited_path, request)]);

        // Clicking the heading again folds it back and hides the rows.
        cx.simulate_click(heading, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(row_id).is_none());
    }
    #[gpui_kit::test]
    fn an_artifact_opens_in_a_browser_tab_or_with_command_in_the_systems_browser(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_history::insights::Artifact;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                History::default(),
                Arc::new(Mutex::new(service)),
                Paths::new(dir.path().join("data")),
                cx,
            )
        });
        let target = Target {
            request: Request {
                workspace_path: dir.path().to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("sess-1".into()),
            },
            on_host: false,
            label: "Claude".into(),
            pr_url: None,
            issue: None,
            branch: None,
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();
        let url = "https://claude.ai/artifact/UDyEucAu3QWdTsvYkjQ1aE";
        panel.update(cx, |panel, cx| {
            panel.insights.as_mut().expect("insights loaded").artifacts = vec![Artifact {
                id: None,
                kind: ArtifactKind::Published,
                title: "Feature Priorities".into(),
                file_path: None,
                url: Some(url.into()),
                updates: 2,
                last_at: None,
            }];
            cx.notify();
        });
        cx.run_until_parked();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| match event {
                SessionPanelEvent::OpenUrl(url) => seen.borrow_mut().push(("tab", url.clone())),
                SessionPanelEvent::OpenExternally(url) => {
                    seen.borrow_mut().push(("system", url.clone()))
                }
                _ => {}
            })
            .detach();
        });
        let at = cx.debug_bounds("artifact-0").expect("artifact row is drawn").center();
        cx.simulate_click(at, Modifiers::default());
        cx.simulate_click(at, Modifiers::command());
        cx.simulate_click(at, Modifiers::alt());
        assert_eq!(
            *opened.borrow(),
            [("tab", url.to_owned()), ("system", url.to_owned()), ("tab", url.to_owned())]
        );
    }

    #[gpui_kit::test]
    fn live_change_review_progress_and_summary_appear_and_open_screen(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use tempest_core::change_review::progress::{
            ReviewProgress, ReviewStage, ReviewerTaskProgress, TaskState, remove_progress,
            save_progress,
        };
        use tempest_core::change_review::save_report;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let data_paths = Paths::new(dir.path().join("data"));
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_string_lossy().into_owned();

        let now = now_ms();
        let live = ReviewProgress {
            id: "cr-panel-live".to_owned(),
            worktree: wt_str.clone(),
            pid: std::process::id(),
            started_at_ms: now.saturating_sub(25_000),
            updated_at_ms: now,
            stage: ReviewStage::Reviewing,
            invoked_by: Some("mcp".to_owned()),
            base_name: Some("main".to_owned()),
            files_changed: 2,
            additions: 15,
            deletions: 3,
            reviewers: vec![
                ReviewerTaskProgress {
                    label: "Claude".to_owned(),
                    state: TaskState::Done,
                    reported: 2,
                    error: None,
                },
                ReviewerTaskProgress {
                    label: "Codex".to_owned(),
                    state: TaskState::Running,
                    reported: 0,
                    error: None,
                },
            ],
            check_total: 0,
            check_completed: 0,
            findings_so_far: 0,
            detail: Some("2 files (+15 −3) against main".to_owned()),
        };
        save_progress(&data_paths, &live).unwrap();

        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                History::default(),
                Arc::new(Mutex::new(service)),
                data_paths.clone(),
                cx,
            )
        });
        let target = Target {
            request: Request {
                workspace_path: wt_str.clone(),
                agent_kind: Some(AgentKind::Claude),
                session_id: None,
            },
            on_host: false,
            label: "Claude".into(),
            pr_url: None,
            issue: None,
            branch: Some("feature".into()),
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();

        assert!(panel.read_with(cx, |p, _| p.active_review().is_some()));
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| {
                if let SessionPanelEvent::OpenChangeReviews { worktree_path, review_id } = event {
                    seen.borrow_mut().push((worktree_path.clone(), review_id.clone()));
                }
            })
            .detach();
        });
        let at = cx
            .debug_bounds("panel-change-review-active")
            .expect("active change review card is rendered")
            .center();
        cx.simulate_click(at, Modifiers::default());
        assert_eq!(opened.borrow().len(), 1);
        assert_eq!(opened.borrow()[0].1.as_deref(), Some("cr-panel-live"));

        // Once finished, the active card disappears and the summary row appears.
        remove_progress(&data_paths, "cr-panel-live");
        let report = ReviewReport {
            schema_version: tempest_core::change_review::REPORT_SCHEMA_VERSION,
            id: "cr-panel-live".to_owned(),
            worktree: wt_str,
            repository: None,
            base_name: "main".to_owned(),
            base: "aaaa1111".to_owned(),
            head: "bbbb2222".to_owned(),
            created_at_ms: now,
            files_changed: 2,
            additions: 15,
            deletions: 3,
            reviewers: vec![tempest_core::change_review::ReviewerRun {
                agent: "Claude".to_owned(),
                summary: String::new(),
                reported: 1,
                ..Default::default()
            }],
            focused: None,
            checker: None,
            stages: None,
            request: None,
            invoked_by: Some("mcp".to_owned()),
            reviewed_tree: None,
            round: None,
            harm_stage: None,
            findings: vec![tempest_core::change_review::Finding {
                architecture: false,
                id: "F1".to_owned(),
                tier: Tier::Fix,
                severity: tempest_core::change_review::Severity::Major,
                title: "Bug".to_owned(),
                file: "src/lib.rs".to_owned(),
                line: 4,
                failure_scenario: "Fails.".to_owned(),
                consequence: tempest_core::change_review::Consequence::Crash,
                trigger: tempest_core::change_review::Trigger::NormalUse,
                origin: tempest_core::change_review::Origin::Introduced,
                evidence: String::new(),
                rule: String::new(),
                security: false,
                focused: false,
                reviewers: vec!["Claude".to_owned()],
                corroborated: false,
                grounded: false,
                why: String::new(),
                withheld_as: None,
                check: None,
                carried: None,
            }],
            notes: Vec::new(),
        };
        save_report(&data_paths, &report).unwrap();
        panel.update(cx, |panel, cx| panel.refresh_now(cx));
        cx.run_until_parked();

        assert!(panel.read_with(cx, |p, _| p.active_review().is_none()));
        assert_eq!(panel.read_with(cx, |p, _| p.recent_review_count()), 1);
        assert!(cx.debug_bounds("panel-change-review-active").is_none());
        let summary_at = cx
            .debug_bounds("panel-change-review-summary")
            .expect("completed change review summary row is rendered")
            .center();
        cx.simulate_click(summary_at, Modifiers::default());
        assert_eq!(opened.borrow().len(), 2);
        assert_eq!(opened.borrow()[1].1.as_deref(), Some("cr-panel-live"));
    }

    #[test]
    fn context_percent_rounds_and_handles_zero_window() {
        let usage = |used_tokens, window_tokens| ContextUsage {
            used_tokens,
            window_tokens,
            categories: Vec::new(),
            compactions: 0,
        };
        assert_eq!(context_percent(&usage(0, 200_000)), 0);
        assert_eq!(context_percent(&usage(1_000, 200_000)), 1);
        assert_eq!(context_percent(&usage(29_000, 200_000)), 15);
        assert_eq!(context_percent(&usage(84_000, 200_000)), 42);
        assert_eq!(context_percent(&usage(1, 3)), 33);
        assert_eq!(context_percent(&usage(2, 3)), 67);
        assert_eq!(context_percent(&usage(200_000, 200_000)), 100);
        assert_eq!(context_percent(&usage(0, 0)), 0);
        assert_eq!(context_percent(&usage(288_230_376_151_711_744, 1)), 28_823_037_615_171_174_400);
    }

    #[gpui_kit::test]
    fn environment_and_context_start_collapsed_and_toggle(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;
        use tempest_history::insights::service::ContextCategory;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                History::default(),
                Arc::new(Mutex::new(service)),
                Paths::new(dir.path().join("data")),
                cx,
            )
        });
        let target = Target {
            request: Request {
                workspace_path: dir.path().to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("sess-1".into()),
            },
            on_host: false,
            label: "Claude".into(),
            pr_url: None,
            issue: None,
            branch: Some("main".into()),
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();

        // Before usage is reported: both sections start collapsed, and Context
        // has no percentage summary yet.
        assert!(cx.debug_bounds("panel-section-Environment").is_some());
        assert!(cx.debug_bounds("panel-environment-body").is_none());
        assert!(cx.debug_bounds("panel-section-Context").is_some());
        assert!(cx.debug_bounds("panel-section-Context-summary").is_none());
        assert!(cx.debug_bounds("panel-context-body").is_none());

        // Once context usage is available, collapsed Context shows the percent
        // summary beside its heading while keeping the full breakdown hidden.
        panel.update(cx, |panel, cx| {
            panel.insights.as_mut().expect("insights loaded").context = Some(ContextUsage {
                used_tokens: 84_000,
                window_tokens: 200_000,
                categories: vec![ContextCategory {
                    key: ContextKey::User,
                    label: ContextKey::User.label(),
                    tokens: 84_000,
                }],
                compactions: 1,
            });
            cx.notify();
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("panel-section-Context-summary").is_some());
        assert!(cx.debug_bounds("panel-context-body").is_none());

        // Clicking Environment unfolds its details, and clicking again folds them back.
        let env_heading = cx
            .debug_bounds("panel-section-Environment")
            .expect("Environment heading is drawn")
            .center();
        cx.simulate_click(env_heading, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("panel-environment-body").is_some());

        cx.simulate_click(env_heading, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("panel-environment-body").is_none());

        // Clicking Context unfolds the full breakdown and hides the collapsed percent
        // summary in the heading; clicking again restores the collapsed view.
        let ctx_heading =
            cx.debug_bounds("panel-section-Context").expect("Context heading is drawn").center();
        cx.simulate_click(ctx_heading, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("panel-context-body").is_some());
        assert!(cx.debug_bounds("panel-section-Context-summary").is_none());

        cx.simulate_click(ctx_heading, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("panel-context-body").is_none());
        assert!(cx.debug_bounds("panel-section-Context-summary").is_some());
    }

    #[gpui_kit::test]
    fn instructions_section_shows_issue_and_plans_above_changes(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Modifiers;

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(
            dir.path().join("claude"),
            dir.path().join("codex"),
            dir.path().join("brain"),
        );
        let (panel, cx) = cx.add_window_view(|_, cx| {
            SessionPanel::new(
                History::default(),
                Arc::new(Mutex::new(service)),
                Paths::new(dir.path().join("data")),
                cx,
            )
        });
        let base_target = Target {
            request: Request {
                workspace_path: dir.path().to_string_lossy().into_owned(),
                agent_kind: Some(AgentKind::Claude),
                session_id: Some("sess-inst".into()),
            },
            on_host: false,
            label: "Claude".into(),
            pr_url: None,
            issue: None,
            branch: Some("mattflower/tem-17".into()),
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(base_target.clone()), cx));
        cx.run_until_parked();

        // With neither a ticket nor plan files, Instructions is hidden while Changes is shown.
        assert!(cx.debug_bounds("panel-instructions-section").is_none());
        assert!(cx.debug_bounds("panel-changes-section").is_some());

        let linear_issue = tempest_core::issue::LinkedIssue {
            source: tempest_core::issue::IssueSource::Linear,
            number: 17,
            title: "Linear issue in \"Changes\" section".into(),
            url: "https://linear.app/tempest-rs/issue/TEM-17".into(),
            repo_slug: None,
            identifier: Some("TEM-17".into()),
        };
        let mut with_issue = base_target.clone();
        with_issue.issue = Some(linear_issue.clone());
        panel.update(cx, |panel, cx| panel.set_target(Some(with_issue), cx));
        cx.run_until_parked();

        let plan_a = dir.path().join("docs/plans/tem-17.md").to_string_lossy().into_owned();
        let plan_b = dir.path().join("claude/plans/quiet-river.md").to_string_lossy().into_owned();
        panel.update(cx, |panel, cx| {
            panel.insights.as_mut().expect("insights loaded").plans = vec![
                PlanFile {
                    path: plan_a.clone(),
                    title: "Instructions Section Plan".into(),
                    last_at: Some("2026-12-07T12:00:00Z".into()),
                },
                PlanFile { path: plan_b.clone(), title: "quiet-river.md".into(), last_at: None },
            ];
            cx.notify();
        });
        cx.run_until_parked();

        let instructions =
            cx.debug_bounds("panel-instructions-section").expect("Instructions section is drawn");
        let changes = cx.debug_bounds("panel-changes-section").expect("Changes section is drawn");
        let changes_summary =
            cx.debug_bounds("panel-changes-summary").expect("Changes summary is drawn");
        let issue_bounds = cx.debug_bounds("panel-linked-issue").expect("issue row is drawn");
        let plan0_bounds = cx.debug_bounds("panel-plan-0").expect("first plan row is drawn");
        let plan1_bounds = cx.debug_bounds("panel-plan-1").expect("second plan row is drawn");

        // Instructions sits above Changes, with the ticket and plan links above Changes' summary.
        assert!(instructions.bottom() <= changes.origin.y);
        assert!(issue_bounds.origin.y < changes_summary.origin.y);
        assert!(plan0_bounds.origin.y < changes_summary.origin.y);
        assert!(plan1_bounds.origin.y < changes_summary.origin.y);

        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| match event {
                SessionPanelEvent::OpenUrl(url) => seen.borrow_mut().push(("url", url.clone())),
                SessionPanelEvent::OpenPlanFile(path) => {
                    seen.borrow_mut().push(("plan", path.clone()))
                }
                _ => {}
            })
            .detach();
        });
        cx.simulate_click(issue_bounds.center(), Modifiers::default());
        cx.simulate_click(plan0_bounds.center(), Modifiers::default());
        cx.simulate_click(plan1_bounds.center(), Modifiers::default());
        assert_eq!(
            *events.borrow(),
            [("url", linear_issue.url), ("plan", plan_a), ("plan", plan_b)]
        );

        // With no ticket, plan files alone still show Instructions above Changes.
        panel.update(cx, |panel, cx| panel.set_target(Some(base_target), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("panel-linked-issue").is_none());
        let instructions = cx
            .debug_bounds("panel-instructions-section")
            .expect("Instructions stays shown for plans");
        let changes = cx.debug_bounds("panel-changes-section").expect("Changes is drawn");
        assert!(instructions.bottom() <= changes.origin.y);
        assert!(cx.debug_bounds("panel-plan-0").is_some());
    }

    /// A slow host is asked once at a time, is left alone while the panel is
    /// hidden, and one out of reach says so without losing what was read.
    #[gpui_kit::test]
    fn a_host_is_asked_only_while_shown_and_its_trouble_is_said(cx: &mut gpui_kit::TestAppContext) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service =
            Service::new(dir.path().join("a"), dir.path().join("b"), dir.path().join("c"));
        let (asked, reachable) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(true)));
        let read = {
            let history = History::default();
            let gone = |name: &str| dir.path().join("none").join(name);
            let service = Mutex::new(Service::new(gone("a"), gone("b"), gone("c")));
            move |request: &Request| service.lock().insights(history.aggregator(), request)
        };
        let read = Arc::new(read);
        let basics = read.clone();
        let git_answers = Arc::new(AtomicBool::new(true));
        let work = git_answers.clone();
        let now = Arc::new(Mutex::new(HostWork { branch: Some("feature".into()), diff: None }));
        let work_now = now.clone();
        let host = PanelHost {
            insights: {
                let (asked, reachable) = (asked.clone(), reachable.clone());
                Arc::new(move |request| {
                    asked.fetch_add(1, Ordering::Relaxed);
                    match reachable.load(Ordering::Relaxed) {
                        true => Ok(read(request)),
                        false => {
                            Err("box is unreachable: Authorization: Bearer demo-token-12345"
                                .to_owned())
                        }
                    }
                })
            },
            basics: Arc::new(move |request| basics(request)),
            work: Arc::new(move || match work.load(Ordering::Relaxed) {
                true => Ok(work_now.lock().clone()),
                false => Err("git took too long".to_owned()),
            }),
        };
        let (panel, cx) = cx.add_window_view(|_, cx| {
            let paths = Paths::new(dir.path().join("data"));
            SessionPanel::new(History::default(), Arc::new(Mutex::new(service)), paths, cx)
        });
        let target = Target {
            request: Request {
                workspace_path: "ssh://box/srv/app".into(),
                agent_kind: None,
                session_id: None,
            },
            on_host: true,
            label: "app".into(),
            pr_url: None,
            issue: None,
            branch: None,
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| {
            panel.set_host(Some(host));
            panel.set_target(Some(target.clone()), cx);
            panel.refresh_now(cx);
        });
        cx.run_until_parked();
        assert_eq!(asked.load(Ordering::Relaxed), 1, "not asked again before it answers");
        assert!(cx.debug_bounds("panel-changes-summary").is_some());
        assert_eq!(
            panel.read_with(cx, |p, _| p.host_work().cloned()).unwrap().branch.as_deref(),
            Some("feature")
        );

        reachable.store(false, Ordering::Relaxed);
        cx.executor().advance_clock(POLL);
        cx.run_until_parked();
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        assert!(cx.debug_bounds("panel-host-error").is_some());
        panel.read_with(cx, |panel, _| {
            let err = panel.host_error.as_deref().unwrap_or("");
            assert!(
                err.contains("box is unreachable")
                    && err.contains("Authorization: Bearer …")
                    && !err.contains("demo-token-12345"),
                "{err}"
            );
        });
        assert!(cx.debug_bounds("panel-changes-summary").is_some(), "what was read stays");

        panel.update(cx, |panel, _| panel.hide());
        cx.executor().advance_clock(POLL * 3);
        cx.run_until_parked();
        assert_eq!(asked.load(Ordering::Relaxed), 2, "a hidden panel asks nothing");

        reachable.store(true, Ordering::Relaxed);
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();
        assert_eq!(asked.load(Ordering::Relaxed), 3);
        assert!(cx.debug_bounds("panel-host-error").is_none());

        // Git alone not answering takes nothing away.
        let branch = |cx: &mut gpui_kit::VisualTestContext| {
            panel.read_with(cx, |p, _| p.host_work().and_then(|work| work.branch.clone()))
        };
        git_answers.store(false, Ordering::Relaxed);
        panel.update(cx, |panel, cx| {
            panel.host_work_asked = None;
            panel.refresh_now(cx);
        });
        cx.run_until_parked();
        assert_eq!(branch(cx).as_deref(), Some("feature"));

        // Nor do changes that could not be counted, unless the branch is another.
        git_answers.store(true, Ordering::Relaxed);
        let counted = tempest_core::vcs::DiffStats { additions: 3, ..Default::default() };
        for (branch, diff, shown) in [
            (Some("feature"), Some(counted), Some(3)),
            (Some("feature"), None, Some(3)),
            (Some("other"), None, None),
            (Some("feature"), None, None),
            // Of two commits, or of two names that cannot be shown.
            (None, Some(counted), Some(3)),
            (None, None, None),
            (Some("topic-\u{fffd}"), Some(counted), Some(3)),
            (Some("topic-\u{fffd}"), None, None),
            (Some("feature"), None, None),
        ] {
            *now.lock() = HostWork { branch: branch.map(str::to_owned), diff };
            panel.update(cx, |panel, cx| {
                panel.host_work_asked = None;
                panel.refresh_now(cx);
            });
            cx.run_until_parked();
            let diff = panel.read_with(cx, |p, _| p.host_work().unwrap().diff);
            assert_eq!(diff.map(|diff| diff.additions), shown, "{branch:?}");
        }

        // The session alone not being read leaves the folder's branch.
        reachable.store(false, Ordering::Relaxed);
        panel.update(cx, |panel, cx| {
            let mut other = panel.target.clone().unwrap();
            other.request.workspace_path = "ssh://box/srv/other".into();
            panel.set_target(Some(other), cx);
        });
        cx.run_until_parked();
        assert_eq!(branch(cx).as_deref(), Some("feature"));
        assert!(cx.debug_bounds("panel-host-error").is_some());
        assert!(cx.debug_bounds("panel-changes-summary").is_some());
    }

    /// What was being read of a session here when a folder on a host was chosen
    /// is not shown as that folder's.
    #[gpui_kit::test]
    fn a_session_here_is_not_shown_for_a_host_out_of_reach(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().unwrap();
        let service =
            Service::new(dir.path().join("a"), dir.path().join("b"), dir.path().join("c"));
        let (panel, cx) = cx.add_window_view(|_, cx| {
            let paths = Paths::new(dir.path().join("data"));
            SessionPanel::new(History::default(), Arc::new(Mutex::new(service)), paths, cx)
        });
        let target = |workspace_path: &str, on_host| Target {
            request: Request {
                workspace_path: workspace_path.into(),
                agent_kind: None,
                session_id: None,
            },
            on_host,
            label: "app".into(),
            pr_url: None,
            issue: None,
            branch: None,
            diff: None,
            statuses: Default::default(),
            watches: Default::default(),
            browser_urls: Vec::new(),
        };
        panel.update(cx, |panel, cx| {
            panel.set_target(Some(target("/srv/local", false)), cx);
            panel.set_host(None);
            panel.set_target(Some(target("ssh://box/srv/app", true)), cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            assert!(panel.insights.is_none());
            assert!(panel.host_error.is_some());
        });
    }
}
