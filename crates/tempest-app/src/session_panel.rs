//! The Session panel: what the agent in front has done so far. Its
//! environment, how full its context window is, the files it changed,
//! the pages it showed, the pull requests it opened and what it looked up.
//!
//! The transcript is read off the main thread, every few seconds while
//! the panel is open, and only what was appended since the last read.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, EventEmitter, Hsla, SharedString, Window, div, px, relative};
use parking_lot::Mutex;
use tempest_core::attention::elapsed;
use tempest_core::config::home_dir;
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_history::insights::service::{AgentKind, Insights, Request, Service};
use tempest_history::insights::{ArtifactKind, ContextKey, SourceKind};

use crate::ai_context_view::History;
use crate::theme;

pub(crate) const WIDTH: f32 = 300.;
const POLL: Duration = Duration::from_secs(3);

pub enum SessionPanelEvent {
    /// Open this file (an absolute path) in the editor.
    OpenFile(String),
    /// Open this address in a browser.
    OpenUrl(String),
    /// Open a pull request for the workspace, or push to the one it has.
    OpenOrUpdatePr,
    /// Show the workspace's pull request in a browser.
    ViewPr,
    /// Ask for the address of a pull request that is the workspace's.
    LinkPr,
    /// Ask which pull request to check out into a workspace of its own.
    ReviewPr,
}

/// The agent tab the panel is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub request: Request,
    /// The tab's label, shown until the session has a title.
    pub label: String,
    /// The pull request opened from the workspace, if one was.
    pub pr_url: Option<String>,
    /// What GitHub says about the pull request of the workspace's branch.
    pub pr: Option<tempest_core::pr::detail::PrDetail>,
    /// The web pages open in the workspace's browser tabs: address and label.
    pub browser_urls: Vec<(String, String)>,
}

pub struct SessionPanel {
    /// The lists folded away, by their headings.
    folded: std::collections::HashSet<&'static str>,
    history: History,
    service: Arc<Mutex<Service>>,
    target: Option<Target>,
    insights: Option<Insights>,
    /// Counts requests, so an answer about another tab is ignored.
    request: u64,
}

impl EventEmitter<SessionPanelEvent> for SessionPanel {}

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

/// An address as its host and the rest.
fn url_label(url: &str) -> (String, String) {
    let Some((_, after)) = url.split_once("://") else {
        return (url.to_owned(), String::new());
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
    pub fn new(history: History, service: Arc<Mutex<Service>>, cx: &mut Context<Self>) -> Self {
        // A running session keeps writing: read what is new.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            folded: Default::default(),
            history,
            service,
            target: None,
            insights: None,
            request: 0,
        }
    }

    /// Point the panel at an agent tab, or at none.
    pub fn set_target(&mut self, target: Option<Target>, cx: &mut Context<Self>) {
        if self.target == target {
            return;
        }
        // Another session: what is shown is no longer about it.
        let same_session =
            self.target.as_ref().map(|t| &t.request) == target.as_ref().map(|t| &t.request);
        self.target = target;
        if !same_session {
            self.insights = None;
            self.refresh(cx);
        }
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        let Some(target) = self.target.clone() else {
            return;
        };
        let (history, service) = (self.history.clone(), self.service.clone());
        cx.spawn(async move |this, cx| {
            let insights = cx
                .background_executor()
                .spawn(async move { service.lock().insights(&mut history.lock(), &target.request) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.request == request && this.insights.as_ref() != Some(&insights) {
                    this.insights = Some(insights);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // --- Rendering ---

    fn section(title: &str, count: Option<usize>) -> gpui_kit::Div {
        let title = match count {
            Some(count) => format!("{}  {count}", title.to_uppercase()),
            None => title.to_uppercase(),
        };
        div().px_3().pt_3().pb_1().text_size(px(11.)).text_color(theme::overlay()).child(title)
    }

    /// The heading of a list that can be folded away: click it to fold or
    /// unfold. The count stays in view either way.
    fn folding_section(
        &self,
        title: &'static str,
        count: usize,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        use gpui_kit::component::{Icon, IconName, Sizable as _};
        let folded = self.folded.contains(title);
        div()
            .id(SharedString::from(format!("panel-section-{title}")))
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
            .child(format!("{}  {count}", title.to_uppercase()))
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

    fn render_context(insights: &Insights) -> gpui_kit::Div {
        let Some(context) = &insights.context else {
            return div().child(Self::section("Context", None)).child(Self::empty(
                if insights.session_id.is_some() {
                    "No usage reported yet"
                } else {
                    "No session yet"
                },
            ));
        };
        let window = context.window_tokens.max(1) as f32;
        let percent = (context.used_tokens as f32 / window * 100.).round();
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
        div()
            .child(Self::section("Context", None))
            .child(div().px_3().pb_1().text_size(px(12.)).child(summary))
            .child(bar)
            .child(legend)
    }

    fn render_body(&self, insights: &Insights, cx: &mut Context<Self>) -> AnyElement {
        let home = home_dir().to_string_lossy().into_owned();
        let now = now_ms();
        let mut body = div().id("session-panel-body").flex_1().overflow_y_scroll().pb_3();

        // Environment
        let mut environment = div()
            .child(Self::section("Environment", None))
            .child(Self::key_value(
                "Machine",
                format!("{}@{}", insights.machine.user, insights.machine.hostname),
            ))
            .child(Self::key_value("Folder", display_path(&insights.cwd, "", &home)));
        if let Some(branch) = &insights.git_branch {
            let worktree = if insights.is_worktree == Some(true) { " (worktree)" } else { "" };
            environment =
                environment.child(Self::key_value("Branch", format!("{branch}{worktree}")));
        }
        if let Some(model) = &insights.model {
            environment = environment.child(Self::key_value("Model", model.clone()));
        }
        for dir in &insights.additional_directories {
            environment =
                environment.child(Self::key_value("Added dir", display_path(dir, "", &home)));
        }
        if insights.turns > 0 || insights.tool_calls > 0 {
            environment = environment.child(Self::key_value(
                "Activity",
                format!("{} turns · {} tool calls", insights.turns, insights.tool_calls),
            ));
        }
        body = body.child(environment);
        // The context window and the changes are an agent's.
        let has_agent = insights.agent_kind.is_some();
        if has_agent {
            body = body.child(Self::render_context(insights)).child(self.folding_section(
                "Changes",
                insights.files.len(),
                cx,
            ));
        }
        let folded = |title: &str| self.folded.contains(title);
        if has_agent && insights.files.is_empty() && !folded("Changes") {
            body = body.child(Self::empty("No files changed"));
        }
        for file in insights.files.iter().filter(|_| !folded("Changes")) {
            let path = file.path.clone();
            let shown = display_path(&file.path, &insights.cwd, &home);
            let (name, dir) =
                shown.rsplit_once('/').map_or((shown.as_str(), ""), |(dir, name)| (name, dir));
            body = body.child(
                Self::row(format!("changed-{}", file.path))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenFile(path.clone()))
                    }))
                    .child(div().flex_none().max_w(px(150.)).truncate().child(name.to_owned()))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(dir.to_owned()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::green())
                            .child(format!("+{}", file.added)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::red())
                            .child(format!("−{}", file.removed)),
                    ),
            );
        }

        // Artifacts
        if !insights.artifacts.is_empty() {
            body = body.child(self.folding_section("Artifacts", insights.artifacts.len(), cx));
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
            if let Some(address) = address {
                row = row.cursor_pointer().on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SessionPanelEvent::OpenUrl(address.clone()))
                }));
            } else {
                row = row.text_color(theme::overlay());
            }
            body = body.child(row);
        }

        // Pull requests: the one opened from this workspace, and those the
        // session opened itself.
        let workspace_pr = self.target.as_ref().and_then(|target| target.pr_url.clone());
        body = body.child(Self::section("Pull Requests", None));
        let detail = self.target.as_ref().and_then(|target| target.pr.clone());
        if let Some(detail) = &detail {
            use tempest_core::pr::detail::PrState;
            let (state, color) = match detail.state {
                PrState::Open => ("Open", theme::green()),
                PrState::Draft => ("Draft", theme::overlay()),
                PrState::Merged => ("Merged", theme::mauve()),
                PrState::Closed => ("Closed", theme::red()),
            };
            let open = detail.url.clone();
            body = body.child(
                Self::row("workspace-pr".into())
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenUrl(open.clone()))
                    }))
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::blue())
                            .child(format!("#{}", detail.number)),
                    )
                    .child(div().flex_1().truncate().child(detail.title.clone()))
                    .child(div().flex_none().text_size(px(11.)).text_color(color).child(state)),
            );
            // Checks, reviews and threads, when there are any.
            let mut facts: Vec<(String, Hsla)> = Vec::new();
            if detail.checks_failed > 0 {
                facts.push((format!("{} failing", detail.checks_failed), theme::red()));
            }
            if detail.checks_passed > 0 {
                facts.push((format!("{} passing", detail.checks_passed), theme::green()));
            }
            if detail.reviews.changes_requested > 0 {
                facts.push((
                    format!("{} changes requested", detail.reviews.changes_requested),
                    theme::red(),
                ));
            }
            if detail.reviews.approved > 0 {
                facts.push((format!("{} approved", detail.reviews.approved), theme::green()));
            }
            let open_threads = detail.comments.no_response + detail.comments.unresolved;
            if open_threads > 0 {
                facts.push((format!("{open_threads} open threads"), theme::subtext()));
            }
            if !facts.is_empty() {
                let mut line = div().px_3().pb_1().flex().flex_wrap().gap_2().text_size(px(11.));
                for (text, color) in facts {
                    line = line.child(div().text_color(color).child(text));
                }
                body = body.child(line);
            }
        } else if let Some(url) = &workspace_pr {
            let (_, rest) = url_label(url);
            let open = url.clone();
            body = body.child(
                Self::row("workspace-pr".into())
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenUrl(open.clone()))
                    }))
                    .child(div().flex_none().text_color(theme::blue()).child("this workspace"))
                    .child(div().flex_1().truncate().text_color(theme::subtext()).child(rest)),
            );
        }
        // The address of the workspace's own, to say which of the
        // session's it is.
        let linked = detail.as_ref().map(|detail| &detail.url).or(workspace_pr.as_ref());
        for pull_request in &insights.pull_requests {
            let url = pull_request.url.clone();
            let is_linked = linked == Some(&pull_request.url);
            body = body.child(
                Self::row(format!("pr-{}", pull_request.url))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenUrl(url.clone()))
                    }))
                    .child(
                        div()
                            .flex_none()
                            .text_color(theme::blue())
                            .child(format!("#{}", pull_request.number)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme::subtext())
                            .child(pull_request.repo.clone()),
                    )
                    .when(is_linked, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child("linked"),
                        )
                    }),
            );
        }
        // What can be done about them, under the list, on as many lines
        // as the panel's width needs.
        let action = |id: &'static str, label: &'static str, event: fn() -> SessionPanelEvent| {
            crate::vcs_view::button(id, label)
                .debug_selector(move || id.to_owned())
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(event())))
        };
        let has_pr = workspace_pr.is_some() || self.target.as_ref().is_some_and(|t| t.pr.is_some());
        body = body.child(
            div()
                .px_3()
                .pt_1p5()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(action(
                    "panel-open-pr",
                    if has_pr { "Update PR" } else { "Open PR…" },
                    || SessionPanelEvent::OpenOrUpdatePr,
                ))
                .child(action("panel-view-pr", "View", || SessionPanelEvent::ViewPr))
                .child(action("panel-link-pr", "Link…", || SessionPanelEvent::LinkPr))
                .child(action("panel-review-pr", "Review…", || SessionPanelEvent::ReviewPr)),
        );

        // Sources: what the session searched for and fetched, and the
        // pages open in the workspace's browser tabs.
        let browser_urls =
            self.target.as_ref().map(|target| target.browser_urls.clone()).unwrap_or_default();
        let source_count = insights.sources.len() + browser_urls.len();
        if source_count > 0 {
            body = body.child(self.folding_section("Sources", source_count, cx));
        }
        let sources = insights.sources.iter().enumerate().filter(|_| !folded("Sources"));
        for (index, source) in sources {
            let mut row = Self::row(format!("source-{index}"));
            row = match source.kind {
                SourceKind::Search => {
                    // The same search, in a browser tab.
                    let url = tempest_core::url_utils::search_url(&source.target);
                    row.cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(SessionPanelEvent::OpenUrl(url.clone()))
                        }))
                        .child(div().flex_none().text_color(theme::overlay()).child("search"))
                        .child(div().flex_1().truncate().child(source.target.clone()))
                }
                SourceKind::Fetch => {
                    let (host, rest) = url_label(&source.target);
                    let url = source.target.clone();
                    row.cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(SessionPanelEvent::OpenUrl(url.clone()))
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
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SessionPanelEvent::OpenUrl(url.clone()))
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
                    .child(div().text_size(px(13.)).child("No workspace selected")),
            );
        };
        let agent = match target.request.agent_kind {
            Some(AgentKind::Claude) => "Claude",
            Some(AgentKind::Codex) => "Codex",
            Some(AgentKind::Pi) => "Pi",
            Some(AgentKind::Antigravity) => "Antigravity",
            None => "Agent",
        };
        let title = self.insights.as_ref().and_then(|insights| insights.title.clone());
        let session = match (&target.request.agent_kind, &target.request.session_id) {
            (None, _) => "No agent in this workspace".to_owned(),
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
        let body = match self.insights.clone() {
            Some(insights) => self.render_body(&insights, cx),
            None => Self::empty("Reading the session…").into_any_element(),
        };
        panel.child(header).child(body)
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
            ("example.com".into(), "/docs/a?x=1".into())
        );
        assert_eq!(label("https://example.com/"), ("example.com".into(), String::new()));
        assert_eq!(label("https://example.com"), ("example.com".into(), String::new()));
        assert_eq!(label("not a url"), ("not a url".into(), String::new()));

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
        let history: History = Arc::default();
        let (panel, cx) = cx
            .add_window_view(|_, cx| SessionPanel::new(history, Arc::new(Mutex::new(service)), cx));
        let linked = "https://github.com/o/r/pull/12".to_owned();
        let target = Target {
            request: Request {
                workspace_path: dir.path().to_string_lossy().into_owned(),
                agent_kind: None,
                session_id: None,
            },
            label: "ws".into(),
            pr_url: Some(linked.clone()),
            pr: None,
            browser_urls: vec![("https://bun.sh/docs".into(), "Docs".into())],
        };
        panel.update(cx, |panel, cx| panel.set_target(Some(target), cx));
        cx.run_until_parked();
        // What a session would have looked up and opened.
        panel.update(cx, |panel, cx| {
            let insights = panel.insights.as_mut().expect("the workspace was read");
            insights.sources = vec![Source {
                target: "gpui list & scroll".into(),
                kind: SourceKind::Search,
                count: 1,
                last_at: None,
            }];
            insights.pull_requests =
                vec![PullRequest { url: linked.clone(), repo: "o/r".into(), number: 12 }];
            cx.notify();
        });
        cx.run_until_parked();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (seen, reviews) = (opened.clone(), std::rc::Rc::new(std::cell::Cell::new(0)));
        let asked = reviews.clone();
        cx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event: &SessionPanelEvent, _| match event {
                SessionPanelEvent::OpenUrl(url) => seen.borrow_mut().push(url.clone()),
                SessionPanelEvent::ReviewPr => asked.set(asked.get() + 1),
                _ => {}
            })
            .detach();
        });
        // A search is run again in a browser; a page that is open is gone to.
        for name in ["source-0", "browser-source-0", "panel-review-pr"] {
            let at = cx.debug_bounds(name).unwrap_or_else(|| panic!("{name} is drawn")).center();
            cx.simulate_click(at, Modifiers::default());
        }
        assert_eq!(
            *opened.borrow(),
            ["https://www.google.com/search?q=gpui%20list%20%26%20scroll", "https://bun.sh/docs"]
        );
        assert_eq!(reviews.get(), 1);

        // Folded away, neither kind of source is drawn; the count stays.
        panel.update(cx, |panel, cx| {
            panel.folded.insert("Sources");
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("source-0").is_none());
        assert!(cx.debug_bounds("browser-source-0").is_none());
    }
}
