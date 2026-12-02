//! Code Review: the pull requests waiting on the user across GitHub, and
//! for the one that is chosen its summary, its changes, and the means to
//! review, merge or hand it on.
//!
//! Everything that asks GitHub runs `gh` on a background executor.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, Context, Entity, EventEmitter, Hsla, PromptLevel, SharedString,
    Window, div, px,
};
use tempest_core::attention::elapsed;
use tempest_core::pr::Tools;
use tempest_core::pr::review::{
    self, CheckState, Detail, DetailState, ListedPr, Lists, LocalRepo, MergeMethod, Mergeable,
    ReviewEvent, ReviewerState,
};
use tempest_core::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_core::types::PaneTabKind;

use crate::theme;
use crate::vcs_view::{
    DiffScroll, PreparedDiff, button, file_row, prepare_patch_diff, render_diff_rows, section,
};

const LIST_WIDTH: f32 = 340.;
/// How long the lists are good for before they are fetched again.
const LISTS_FRESH: Duration = Duration::from_secs(60);
const TOAST_TIME: Duration = Duration::from_secs(4);

pub enum CodeReviewEvent {
    /// Open this address in a browser.
    OpenUrl(String),
    /// Go to the worktree that has the pull request checked out.
    ShowWorktree(String),
    /// Make a worktree for reviewing a pull request of this repository.
    CheckOut { repo_id: String, slug: String, number: u64 },
    /// Start an agent in the pull request's worktree with this prompt.
    AskAgent { worktree: String, kind: PaneTabKind, label: String, prompt: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Summary,
    Changes,
}

/// A pull request by where it is.
type PrRef = (String, String, u64);

struct ShownDiff {
    files: Vec<Arc<DiffFile>>,
    selected: usize,
    /// Prepared paint-ready rows, pairs, word marks and syntax colours per
    /// file, computed on demand off the main thread and keyed to the theme.
    prepared: Vec<Option<PreparedDiff>>,
    /// Horizontal scroll state for the selected file's diff.
    scroll: DiffScroll,
}

pub struct CodeReviewView {
    tools: Tools,
    window: AnyWindowHandle,
    repos: Vec<LocalRepo>,
    lists: Option<Lists>,
    lists_at: Option<Instant>,
    loading_lists: bool,
    filter: Entity<InputState>,
    selected: Option<PrRef>,
    detail: Option<Result<Detail, String>>,
    page: Page,
    diff: Option<Result<ShownDiff, String>>,
    comment: Entity<TextareaState>,
    reviewer: Entity<InputState>,
    /// What to ask an agent about the pull request; empty asks for a review.
    question: Entity<InputState>,
    busy: Option<&'static str>,
    toast: Option<(String, bool)>,
    toast_count: u64,
    /// Count requests, so an answer about another pull request is ignored.
    request: u64,
    /// Counts the diffs asked for, so that only the latest is shown.
    diff_request: u64,
    /// The diff is shown as two columns.
    side_by_side: bool,
    /// An input to empty once the action under way has succeeded.
    clear_when_done: Option<Typed>,
    /// The theme in which cached diffs were prepared; a change invalidates them.
    theme_light: bool,
}

impl EventEmitter<CodeReviewEvent> for CodeReviewView {}

/// How long ago, in few characters: `now`, `5m`, `3h`, `2d`.
fn short_age(timestamp: &str, now: u64) -> String {
    match parse_iso8601(timestamp) {
        Some(then) if then >= 0 && now.saturating_sub(then as u64) < 60_000 => "now".to_owned(),
        Some(then) if then >= 0 => elapsed(then as u64, now),
        _ => String::new(),
    }
}

fn state_label(state: DetailState) -> (&'static str, Hsla) {
    match state {
        DetailState::Open => ("Open", theme::green()),
        DetailState::Draft => ("Draft", theme::overlay()),
        DetailState::Merged => ("Merged", theme::mauve()),
        DetailState::Closed => ("Closed", theme::red()),
    }
}

fn check_mark(state: CheckState) -> (&'static str, Hsla) {
    match state {
        CheckState::Failure => ("✗", theme::red()),
        CheckState::Pending => ("•", theme::yellow()),
        CheckState::Success => ("✓", theme::green()),
        CheckState::Neutral | CheckState::Skipped => ("–", theme::overlay()),
    }
}

/// One of the two places text is typed to be sent.
#[derive(Clone, Copy)]
enum Typed {
    Comment,
    Reviewer,
}

impl CodeReviewView {
    pub fn new(
        tools: Tools,
        repos: Vec<LocalRepo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter, or paste a pull request's address")
        });
        cx.subscribe(&filter, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            // A pull request named outright is opened, listed or not.
            InputEvent::PressEnter { .. } => {
                if let Some(named) = review::parse_pr_reference(&input.read(cx).value()) {
                    this.select(named, cx);
                }
            }
            _ => {}
        })
        .detach();
        let comment = cx.new(|cx| TextareaState::new(window, cx).placeholder("Leave a comment"));
        let reviewer = cx.new(|cx| InputState::new(window, cx).placeholder("user or org/team"));
        let question = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Ask about this pull request, or leave empty for a review")
        });
        cx.subscribe(&reviewer, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_reviewer(cx);
            }
        })
        .detach();
        let mut view = Self {
            tools,
            window: window.window_handle(),
            repos,
            lists: None,
            lists_at: None,
            loading_lists: false,
            filter,
            selected: None,
            detail: None,
            page: Page::Summary,
            diff: None,
            comment,
            reviewer,
            question,
            busy: None,
            toast: None,
            toast_count: 0,
            request: 0,
            diff_request: 0,
            // Development aid, for screenshots: TEMPEST_REVIEW_SPLIT=1.
            side_by_side: std::env::var_os("TEMPEST_REVIEW_SPLIT").is_some(),
            clear_when_done: None,
            theme_light: theme::is_light(),
        };
        view.load_lists(cx);
        // Development aid, for screenshots: TEMPEST_REVIEW_SELECT=owner/repo#12
        // opens a pull request, and TEMPEST_REVIEW_PAGE=changes its diff.
        if let Some(named) = std::env::var("TEMPEST_REVIEW_SELECT")
            .ok()
            .and_then(|text| review::parse_pr_reference(&text))
        {
            view.select(named, cx);
            if std::env::var("TEMPEST_REVIEW_PAGE").as_deref() == Ok("changes") {
                view.show_page(Page::Changes, cx);
            }
        }
        view
    }

    /// The repositories and worktrees on this machine, as they are now.
    /// Where the chosen pull request is checked out is worked out again
    /// when they change.
    pub fn set_repos(&mut self, repos: Vec<LocalRepo>, cx: &mut Context<Self>) {
        if self.repos == repos {
            return;
        }
        self.repos = repos;
        if matches!(self.detail, Some(Ok(_))) {
            self.load_detail(cx);
        }
    }

    /// The tab came to the front: fetch the lists again if they are old.
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if self.lists_at.is_none_or(|at| at.elapsed() >= LISTS_FRESH) {
            self.load_lists(cx);
        }
    }

    fn load_lists(&mut self, cx: &mut Context<Self>) {
        if self.loading_lists {
            return;
        }
        self.loading_lists = true;
        let tools = self.tools.clone();
        cx.spawn(async move |this, cx| {
            let lists =
                cx.background_executor().spawn(async move { review::fetch_lists(&tools) }).await;
            let _ = this.update(cx, |this, cx| {
                this.loading_lists = false;
                // A failed fetch does not replace lists that were read before.
                if lists.error.is_none() || this.lists.is_none() {
                    this.lists_at = lists.error.is_none().then(Instant::now);
                    this.lists = Some(lists);
                } else if let Some(error) = lists.error {
                    this.show_toast(error, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Show a pull request's changes.
    pub fn open_changes(&mut self, pr: PrRef, cx: &mut Context<Self>) {
        self.select(pr, cx);
        self.show_page(Page::Changes, cx);
    }

    fn select(&mut self, pr: PrRef, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&pr) {
            return;
        }
        self.selected = Some(pr);
        self.detail = None;
        self.diff = None;
        self.page = Page::Summary;
        self.load_detail(cx);
    }

    fn load_detail(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let (tools, repos) = (self.tools.clone(), self.repos.clone());
        cx.spawn(async move |this, cx| {
            let detail = cx
                .background_executor()
                .spawn(async move { review::fetch_detail(&tools, &repos, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.request == request {
                    this.detail = Some(detail);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        // A diff that could not be fetched is asked for again.
        if page == Page::Changes && !matches!(self.diff, Some(Ok(_))) {
            self.load_diff(cx);
        }
        cx.notify();
    }

    fn load_diff(&mut self, cx: &mut Context<Self>) {
        // Its own count: reading the details again (which every change to
        // the worktrees does) must not throw away a diff on its way.
        self.diff_request += 1;
        let request = self.diff_request;
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let wanted = self.selected.clone();
        let tools = self.tools.clone();
        let is_light = theme::is_light();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    review::fetch_diff(&tools, &owner, &repo, number).map(|diff| {
                        let files: Vec<Arc<DiffFile>> =
                            parse_unified_diff_raw(&diff).into_iter().map(Arc::new).collect();
                        let first = files.first().filter(|file| !file.binary).map(|file| {
                            prepare_patch_diff(
                                &file.path,
                                file.old_path.as_deref(),
                                &file.rows,
                                is_light,
                            )
                        });
                        (files, first)
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || this.selected != wanted {
                    return;
                }
                let current_light = theme::is_light();
                let mut needs_reprepare = false;
                this.diff = Some(loaded.map(|(files, first)| {
                    let mut prepared = vec![None; files.len()];
                    if let Some(first) = first {
                        if first.is_light == current_light {
                            prepared[0] = Some(first.into());
                        } else {
                            needs_reprepare = true;
                        }
                    }
                    ShownDiff { files, selected: 0, prepared, scroll: DiffScroll::default() }
                }));
                if needs_reprepare {
                    this.prepare_diff_file(0, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_diff_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let needs_prepare = {
            let Some(Ok(shown)) = &mut self.diff else {
                return;
            };
            let Some(file) = shown.files.get(index) else {
                return;
            };
            if shown.selected == index {
                return;
            }
            shown.selected = index;
            shown.scroll.reset();
            let current_light = theme::is_light();
            !file.binary
                && !file.rows.is_empty()
                && shown
                    .prepared
                    .get(index)
                    .is_none_or(|slot| slot.as_ref().is_none_or(|p| p.is_light != current_light))
        };
        if needs_prepare {
            self.prepare_diff_file(index, cx);
        }
        cx.notify();
    }

    /// Prepare one patch file (word marks, split alignment, syntax colours,
    /// tab expansion and merged highlight runs) off the main thread.
    fn prepare_diff_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let Some(file) = shown.files.get(index).cloned() else {
            return;
        };
        if file.binary || file.rows.is_empty() {
            return;
        }
        let request = self.diff_request;
        let is_light = theme::is_light();
        cx.spawn(async move |this, cx| {
            let parts = cx
                .background_executor()
                .spawn(async move {
                    prepare_patch_diff(&file.path, file.old_path.as_deref(), &file.rows, is_light)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request || parts.is_light != theme::is_light() {
                    return;
                }
                if let Some(Ok(shown)) = &mut this.diff
                    && let Some(slot) = shown.prepared.get_mut(index)
                {
                    *slot = Some(parts.into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.toast = Some((text.into(), is_error));
        self.toast_count += 1;
        let count = self.toast_count;
        if !is_error {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_TIME).await;
                let _ = this.update(cx, |this, cx| {
                    if this.toast_count == count {
                        this.toast = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Do something to the chosen pull request, say how it went, and read
    /// it and the lists again.
    fn act(
        &mut self,
        label: &'static str,
        done: impl Into<String>,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Tools, &str, &str, u64) -> Result<(), String> + Send + 'static,
    ) {
        let Some((owner, repo, number)) = self.selected.clone().filter(|_| self.busy.is_none())
        else {
            return;
        };
        self.busy = Some(label);
        let (tools, done) = (self.tools.clone(), done.into());
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { work(&tools, &owner, &repo, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                // What was typed is kept until it has really been sent.
                let sent = this.clear_when_done.take();
                match outcome {
                    Ok(()) => {
                        let (comment, reviewer) = (this.comment.clone(), this.reviewer.clone());
                        let _ = this.window.update(cx, |_, window, cx| match sent {
                            Some(Typed::Comment) => {
                                comment.update(cx, |input, cx| input.set_value("", window, cx))
                            }
                            Some(Typed::Reviewer) => {
                                reviewer.update(cx, |input, cx| input.set_value("", window, cx))
                            }
                            None => {}
                        });
                        this.show_toast(done, false, cx)
                    }
                    Err(error) => this.show_toast(error, true, cx),
                }
                this.lists_at = None;
                this.load_lists(cx);
                this.load_detail(cx);
                // A merge or a push changes what the diff is.
                this.diff = None;
                if this.page == Page::Changes {
                    this.load_diff(cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn submit_review(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        let body = self.comment.read(cx).value().to_string();
        if event != ReviewEvent::Approve && body.trim().is_empty() {
            return self.show_toast("A comment is required.", true, cx);
        }
        let done = match event {
            ReviewEvent::Approve => "Approved",
            ReviewEvent::RequestChanges => "Changes requested",
            ReviewEvent::Comment => "Comment posted",
        };
        if self.busy.is_some() || self.selected.is_none() {
            return;
        }
        self.clear_when_done = Some(Typed::Comment);
        self.act("Submitting the review…", done, cx, move |tools, owner, repo, number| {
            review::submit_review(tools, owner, repo, number, event, &body)
        });
    }

    fn add_reviewer(&mut self, cx: &mut Context<Self>) {
        let login = self.reviewer.read(cx).value().trim().to_owned();
        if login.is_empty() {
            return;
        }
        if self.busy.is_some() || self.selected.is_none() {
            return;
        }
        self.clear_when_done = Some(Typed::Reviewer);
        let done = format!("Review requested from {login}");
        self.act("Requesting a review…", done, cx, move |tools, owner, repo, number| {
            review::add_reviewer(tools, owner, repo, number, &login)
        });
    }

    fn confirm_merge(&mut self, method: MergeMethod, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Ok(detail)) = &self.detail else {
            return;
        };
        let (head, name) = (
            detail.head_ref_oid.clone(),
            format!("{}/{}#{}", detail.owner, detail.repo, detail.number),
        );
        let how = match method {
            MergeMethod::Merge => "a merge commit",
            MergeMethod::Squash => "squashing",
            MergeMethod::Rebase => "rebasing",
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Merge {name}?"),
            Some(&format!(
                "“{}” will be merged into {} by {how}.",
                detail.title, detail.base_ref_name
            )),
            &["Merge", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.act("Merging…", "Merged", cx, move |tools, owner, repo, number| {
                    review::merge(tools, owner, repo, number, method, &head)
                });
            });
        })
        .detach();
    }

    // --- Rendering ---

    fn render_lists(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.filter.read(cx).value().to_string();
        let now = now_ms();
        let mut list = div().id("review-lists").flex_1().overflow_y_scroll().pb_2();
        match &self.lists {
            None => {
                list = list.child(
                    div().p_3().text_size(px(12.)).text_color(theme::overlay()).child("Loading…"),
                );
            }
            Some(lists) => {
                if let Some(error) = &lists.error {
                    list = list.child(
                        div()
                            .p_3()
                            .text_size(px(12.))
                            .text_color(theme::red())
                            .child(error.clone()),
                    );
                }
                let groups = [
                    ("Needs my review", &lists.needs_my_review),
                    ("Needs my team's review", &lists.needs_team_review),
                    ("Mine", &lists.authored),
                ];
                for (title, prs) in groups {
                    let shown = review::filter_prs(prs, &query);
                    list =
                        list.child(section(format!("{}  {}", title.to_uppercase(), shown.len())));
                    if shown.is_empty() {
                        list = list.child(
                            div()
                                .px_3()
                                .py_1()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("None"),
                        );
                    }
                    for pr in shown {
                        list = list.child(self.pr_row(title, pr, now, cx));
                    }
                }
            }
        }
        div()
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .p_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&self.filter).appearance(false)),
                    )
                    .child(
                        button("review-refresh", if self.loading_lists { "…" } else { "Refresh" })
                            .on_click(cx.listener(|this, _, _, cx| this.load_lists(cx))),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn pr_row(&self, group: &str, pr: &ListedPr, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let named: PrRef = (pr.owner.clone(), pr.repo.clone(), pr.number);
        let selected = self.selected.as_ref() == Some(&named);
        let mut detail = format!("{}/{}#{} · {}", pr.owner, pr.repo, pr.number, pr.author);
        if pr.is_draft {
            detail.push_str(" · draft");
        }
        div()
            .id(SharedString::from(format!("{group}-{}/{}#{}", pr.owner, pr.repo, pr.number)))
            .mx_1()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |row| row.bg(theme::surface1()))
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |this, _, _, cx| this.select(named.clone(), cx)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().flex_1().truncate().child(pr.title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(short_age(&pr.updated_at, now)),
                    ),
            )
            .child(div().truncate().text_size(px(11.)).text_color(theme::overlay()).child(detail))
            .into_any_element()
    }

    fn render_summary(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let mine = detail.viewer_login.as_deref() == Some(detail.author.as_str());
        let open = matches!(detail.state, DetailState::Open | DetailState::Draft);
        let mut body =
            div().id("review-summary").flex_1().overflow_y_scroll().p_4().flex().flex_col().gap_3();

        // Where it is checked out here.
        if let Some(local) = &detail.local {
            let mut asking = None;
            let line = match (&local.worktree_path, local.up_to_date) {
                (Some(_), Some(false)) => {
                    format!("Checked out in {}, behind the pull request", local.repo_name)
                }
                (Some(_), _) => format!("Checked out in {}", local.repo_name),
                (None, _) => {
                    format!("{} is in Tempest; no worktree has this pull request", local.repo_name)
                }
            };
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.))
                .text_color(theme::subtext())
                .child(line);
            if let Some(path) = local.worktree_path.clone() {
                let shown = path.clone();
                row = row.child(button("review-worktree", "Go to Worktree").on_click(cx.listener(
                    move |_, _, _, cx| cx.emit(CodeReviewEvent::ShowWorktree(shown.clone())),
                )));
                // An agent can be asked once the work is here to look at.
                let mut ask = div().flex().items_center().gap_2().child(
                    div()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&self.question).appearance(false)),
                );
                let agents = [
                    ("review-ask-claude", "Ask Claude", PaneTabKind::Claude),
                    ("review-ask-codex", "Ask Codex", PaneTabKind::Codex),
                    ("review-ask-pi", "Ask Pi", PaneTabKind::Pi),
                ];
                for (id, label, kind) in agents {
                    let (worktree, detail) = (path.clone(), detail.clone());
                    ask = ask.child(button(id, label).on_click(cx.listener(
                        move |this, _, window, cx| {
                            let question = this.question.read(cx).value().to_string();
                            this.question.update(cx, |input, cx| input.set_value("", window, cx));
                            cx.emit(CodeReviewEvent::AskAgent {
                                worktree: worktree.clone(),
                                kind,
                                label: format!("PR #{}", detail.number),
                                prompt: review::agent_prompt(&detail, &question),
                            });
                        },
                    )));
                }
                asking = Some(ask);
            } else {
                let (repo_id, number) = (local.repo_id.clone(), detail.number);
                let slug = format!("{}/{}", detail.owner, detail.repo);
                row = row.child(button("review-check-out", "Check Out").on_click(cx.listener(
                    move |_, _, _, cx| {
                        cx.emit(CodeReviewEvent::CheckOut {
                            repo_id: repo_id.clone(),
                            slug: slug.clone(),
                            number,
                        })
                    },
                )));
            }
            body = body.child(row).children(asking);
        }

        // Merge state.
        let merge_note = match detail.mergeable {
            Mergeable::Conflicting => {
                Some(("This branch has conflicts that must be resolved.", theme::red()))
            }
            Mergeable::Unknown if open => {
                Some(("GitHub has not yet said whether this can be merged.", theme::overlay()))
            }
            _ => None,
        };
        if let Some((text, color)) = merge_note {
            body = body.child(div().text_size(px(12.)).text_color(color).child(text));
        }

        // Reviewers
        let mut reviewers =
            div().flex().flex_col().gap_1().child(section("REVIEWERS".into()).px_0());
        if detail.reviewers.is_empty() {
            reviewers = reviewers
                .child(div().text_size(px(12.)).text_color(theme::overlay()).child("No reviewers"));
        }
        for reviewer in &detail.reviewers {
            let (state, color) = match reviewer.state {
                ReviewerState::Requested => ("requested", theme::overlay()),
                ReviewerState::Approved => ("approved", theme::green()),
                ReviewerState::ChangesRequested => ("changes requested", theme::red()),
                ReviewerState::Commented => ("commented", theme::subtext()),
                ReviewerState::Dismissed => ("dismissed", theme::overlay()),
            };
            reviewers = reviewers.child(
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().child(if reviewer.is_team {
                        format!("{} (team)", reviewer.login)
                    } else {
                        reviewer.login.clone()
                    }))
                    .child(div().text_color(color).child(state)),
            );
        }
        if open {
            reviewers = reviewers.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .w(px(220.))
                            .rounded_sm()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&self.reviewer).appearance(false)),
                    )
                    .child(
                        button("review-add-reviewer", "Request Review")
                            .on_click(cx.listener(|this, _, _, cx| this.add_reviewer(cx))),
                    ),
            );
        }
        body = body.child(reviewers);

        // Checks
        if !detail.checks.is_empty() {
            let mut checks = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(section(format!("CHECKS  {}", detail.checks.len())).px_0());
            for (index, check) in detail.checks.iter().enumerate() {
                let (mark, color) = check_mark(check.state);
                let mut row = div()
                    .id(index)
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().w(px(12.)).flex_none().text_color(color).child(mark))
                    .child(div().truncate().child(check.name.clone()))
                    .children(
                        check
                            .workflow
                            .clone()
                            .map(|workflow| div().text_color(theme::overlay()).child(workflow)),
                    );
                if let Some(url) = check.url.clone() {
                    row = row.cursor_pointer().on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(CodeReviewEvent::OpenUrl(url.clone()))
                    }));
                }
                checks = checks.child(row);
            }
            body = body.child(checks);
        }

        // Description
        body = body.child(
            div().flex().flex_col().gap_1().child(section("DESCRIPTION".into()).px_0()).child(
                if detail.body.trim().is_empty() {
                    div().text_size(px(12.)).text_color(theme::overlay()).child("No description")
                } else {
                    // Written in markdown, and read as it.
                    div().text_size(px(13.)).child(
                        gpui_kit::component::text::TextView::markdown(
                            "review-description",
                            detail.body.trim().to_owned(),
                        )
                        .selectable(true),
                    )
                },
            ),
        );

        // Review, and for the author, what to do with it.
        if open {
            let review = |id: &'static str, label: &'static str, event: ReviewEvent| {
                button(id, label)
                    .on_click(cx.listener(move |this, _, _, cx| this.submit_review(event, cx)))
            };
            let mut actions = div().flex().flex_wrap().items_center().gap_1();
            if !mine {
                actions = actions
                    .child(review("review-approve", "Approve", ReviewEvent::Approve))
                    .child(review(
                        "review-request-changes",
                        "Request Changes",
                        ReviewEvent::RequestChanges,
                    ));
            }
            actions = actions.child(review("review-comment", "Comment", ReviewEvent::Comment));
            if detail.state == DetailState::Draft && mine {
                actions = actions.child(button("review-ready", "Ready for Review").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.act(
                            "Marking ready…",
                            "Ready for review",
                            cx,
                            |tools, owner, repo, number| {
                                review::mark_ready(tools, owner, repo, number)
                            },
                        )
                    }),
                ));
            }
            if detail.state == DetailState::Open && detail.mergeable != Mergeable::Conflicting {
                for (id, label, method) in [
                    ("review-squash", "Squash and Merge", MergeMethod::Squash),
                    ("review-merge", "Merge", MergeMethod::Merge),
                    ("review-rebase", "Rebase and Merge", MergeMethod::Rebase),
                ] {
                    actions = actions.child(button(id, label).on_click(cx.listener(
                        move |this, _, window, cx| this.confirm_merge(method, window, cx),
                    )));
                }
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("REVIEW".into()).px_0())
                    .child(
                        div()
                            .h(px(90.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .overflow_hidden()
                            .child(Textarea::new(&self.comment).appearance(false).h(px(90.))),
                    )
                    .child(actions),
            );
        }
        body.into_any_element()
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: String, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let shown = match &self.diff {
            None => return note("Loading the diff…".into(), theme::overlay()),
            Some(Err(error)) => return note(error.clone(), theme::red()),
            Some(Ok(shown)) if shown.files.is_empty() => {
                return note("No changes".into(), theme::overlay());
            }
            Some(Ok(shown)) => shown,
        };
        let mut files = div()
            .id("review-files")
            .w(px(260.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme::surface0())
            .py_1();
        for (index, file) in shown.files.iter().enumerate() {
            files = files.child(
                file_row(
                    format!("review-file-{index}"),
                    &file.path,
                    file.status,
                    index == shown.selected,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_diff_file(index, cx);
                })),
            );
        }
        let selected = shown.selected.min(shown.files.len() - 1);
        let file = &shown.files[selected];
        let body: AnyElement = if file.binary {
            note("Binary file".into(), theme::overlay())
        } else if file.rows.is_empty() {
            note("No lines changed".into(), theme::overlay())
        } else if let Some(prepared) = shown.prepared.get(selected).and_then(Option::as_ref) {
            let id = SharedString::from(format!(
                "review-{}-{}",
                if self.side_by_side { "split" } else { "diff" },
                selected
            ));
            render_diff_rows(id, prepared, shown.scroll.clone(), self.side_by_side)
        } else {
            note("Loading…".into(), theme::overlay())
        };
        let mut title = file.path.clone();
        if let Some(old) = &file.old_path {
            title = format!("{old} → {title}");
        }
        div()
            .size_full()
            .flex()
            .child(files)
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .h(px(28.))
                            .flex_none()
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .border_b_1()
                            .border_color(theme::surface0())
                            .text_size(px(12.))
                            .child(div().truncate().child(title))
                            .child(
                                div()
                                    .text_color(theme::green())
                                    .child(format!("+{}", file.additions)),
                            )
                            .child(
                                div()
                                    .text_color(theme::red())
                                    .child(format!("−{}", file.deletions)),
                            )
                            .child(div().flex_1())
                            .child(
                                button(
                                    "review-diff-layout",
                                    if self.side_by_side { "Unified" } else { "Split" },
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.side_by_side = !this.side_by_side;
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .child(div().flex_1().overflow_hidden().font_family("Menlo").child(body)),
            )
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: String, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let detail = match (&self.selected, &self.detail) {
            (None, _) => return note("Select a pull request".into(), theme::overlay()),
            (Some(_), None) => return note("Loading…".into(), theme::overlay()),
            (Some(_), Some(Err(error))) => return note(error.clone(), theme::red()),
            (Some(_), Some(Ok(detail))) => detail,
        };
        let (state, color) = state_label(detail.state);
        let url = detail.url.clone();
        let page = |id: &'static str, label: String, page: Page| {
            let on = self.page == page;
            button(id, label)
                .when(on, |button| button.bg(theme::surface1()).text_color(theme::text()))
                .on_click(cx.listener(move |this, _, _, cx| this.show_page(page, cx)))
        };
        let header = div()
            .flex_none()
            .px_4()
            .pt_3()
            .pb_2()
            .flex()
            .flex_col()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().truncate().text_size(px(15.)).child(detail.title.clone()))
                    .children(self.busy.map(|busy| {
                        div().text_size(px(12.)).text_color(theme::overlay()).child(busy)
                    }))
                    .child(button("review-open", "Open in Browser").on_click(cx.listener(
                        move |_, _, _, cx| cx.emit(CodeReviewEvent::OpenUrl(url.clone())),
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().text_color(color).child(state))
                    .child(div().text_color(theme::subtext()).child(format!(
                        "{}/{}#{} · {} wants to merge {} into {}",
                        detail.owner,
                        detail.repo,
                        detail.number,
                        detail.author,
                        detail.head_ref_name,
                        detail.base_ref_name
                    )))
                    .children(detail.labels.iter().map(|(name, _)| {
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme::surface0())
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(name.clone())
                    })),
            )
            .child(
                div()
                    .pt_1()
                    .flex()
                    .gap_1()
                    .child(page("review-page-summary", "Summary".into(), Page::Summary))
                    .child(page(
                        "review-page-changes",
                        format!(
                            "Changes  {} files  +{} −{}",
                            detail.changed_files, detail.additions, detail.deletions
                        ),
                        Page::Changes,
                    )),
            );
        let body = match self.page {
            Page::Summary => self.render_summary(detail, cx),
            Page::Changes => self.render_changes(cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().overflow_hidden().child(body))
            .into_any_element()
    }
}

impl Render for CodeReviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_light = theme::is_light();
        if self.theme_light != is_light {
            self.theme_light = is_light;
            if let Some(Ok(shown)) = &mut self.diff {
                shown.prepared.fill(None);
                let selected = shown.selected;
                self.prepare_diff_file(selected, cx);
            }
        }
        div()
            .relative()
            .size_full()
            .flex()
            .bg(theme::base())
            .child(self.render_lists(cx))
            .child(div().flex_1().h_full().overflow_hidden().child(self.render_detail(cx)))
            .children(self.toast.clone().map(|(text, is_error)| {
                div()
                    .id("review-toast")
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(480.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(if is_error { theme::red() } else { theme::surface1() })
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(text)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_short() {
        let now = 1_767_323_045_000; // 2026-01-02T03:04:05Z
        assert_eq!(short_age("2026-01-02T03:03:35Z", now), "now");
        assert_eq!(short_age("2026-01-02T01:04:05Z", now), "2h");
        assert_eq!(short_age("2025-12-26T03:04:05Z", now), "7d");
        assert_eq!(short_age("", now), "");
    }

    #[gpui_kit::test]
    fn code_review_diff_colours_patches_and_scrolls_horizontally(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point};
        use tempest_core::config::PathResolver;
        use tempest_core::vcs::Tool;

        cx.update(gpui_kit::init);
        let resolver = PathResolver::default();
        let tools = Tools {
            git: Tool::new("git", Some("/nonexistent/git".into()), resolver.clone()),
            jj: Tool::new("jj", Some("/nonexistent/jj".into()), resolver.clone()),
            gh: Tool::new("gh", Some("/nonexistent/gh".into()), resolver),
        };
        let (view, cx) =
            cx.add_window_view(|window, cx| CodeReviewView::new(tools, Vec::new(), window, cx));
        cx.run_until_parked();

        let long_pad = "z".repeat(260);
        let patch = format!(
            "diff --git a/src/a.rs b/src/a.rs\n\
             --- a/src/a.rs\n\
             +++ b/src/a.rs\n\
             @@ -1,3 +1,3 @@\n\
             \x20fn alpha() {{\n\
             -    let old_name = \"{long_pad}\";\n\
             +    let new_name = \"{long_pad}\";\n\
             \x20}}\n\
             diff --git a/src/b.rs b/src/b.rs\n\
             --- a/src/b.rs\n\
             +++ b/src/b.rs\n\
             @@ -5,2 +5,2 @@\n\
             -fn beta(x: i32) {{}}\n\
             +fn beta(y: i32) {{}}\n"
        );
        let files: Vec<Arc<DiffFile>> =
            parse_unified_diff_raw(&patch).into_iter().map(Arc::new).collect();
        let first_prepared: PreparedDiff = prepare_patch_diff(
            &files[0].path,
            files[0].old_path.as_deref(),
            &files[0].rows,
            theme::is_light(),
        )
        .into();
        let prepared = vec![Some(first_prepared), None];

        view.update(cx, |view, cx| {
            view.selected = Some(("o".into(), "r".into(), 1));
            view.detail = Some(Ok(Detail {
                owner: "o".into(),
                repo: "r".into(),
                number: 1,
                title: "Test PR".into(),
                body: String::new(),
                url: "https://github.com/o/r/pull/1".into(),
                state: DetailState::Open,
                author: "alice".into(),
                created_at: String::new(),
                updated_at: String::new(),
                head_ref_name: "feat".into(),
                base_ref_name: "main".into(),
                head_ref_oid: "abc".into(),
                is_cross_repository: false,
                additions: 2,
                deletions: 2,
                changed_files: 2,
                mergeable: Mergeable::Mergeable,
                review_decision: None,
                reviewers: Vec::new(),
                checks: Vec::new(),
                labels: Vec::new(),
                viewer_login: None,
                local: None,
            }));
            view.page = Page::Changes;
            view.diff =
                Some(Ok(ShownDiff { files, selected: 0, prepared, scroll: DiffScroll::default() }));
            cx.notify();
        });
        cx.run_until_parked();

        // File 0 overflows horizontally and scrolls on horizontal wheel.
        let body = cx.debug_bounds("diff-body").expect("code review diff body drawn");
        assert!(cx.debug_bounds("diff-h-scrollbar").is_some());
        cx.simulate_event(ScrollEvent {
            position: body.center(),
            delta: ScrollDelta::Pixels(point(px(-150.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert!(shown.scroll.offset() > 100.);
            assert!(shown.prepared[0].is_some());
            assert!(shown.prepared[1].is_none());
        });

        // Selecting file 1 resets horizontal scroll and prepares its patch off the main thread.
        view.update(cx, |view, cx| view.select_diff_file(1, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(shown.selected, 1);
            assert_eq!(shown.scroll.offset(), 0.);
            let second = shown.prepared[1].as_ref().expect("second file's patch prepared");
            assert!(!second.is_light);
            assert!(second.rows.iter().any(|r| !r.runs.is_empty()));
        });

        // A theme mismatch (cached light colours while dark is active) invalidates
        // all cached slots and re-prepares the selected file off the main thread.
        view.update(cx, |view, cx| {
            view.theme_light = true;
            if let Some(Ok(shown)) = &mut view.diff {
                if let Some(slot) = shown.prepared[0].as_mut() {
                    slot.is_light = true;
                }
                if let Some(slot) = shown.prepared[1].as_mut() {
                    slot.is_light = true;
                }
            }
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let shown = view.diff.as_ref().unwrap().as_ref().unwrap();
            assert!(!view.theme_light);
            assert!(shown.prepared[0].is_none(), "stale light cache invalidated");
            assert!(shown.prepared[1].as_ref().is_some_and(|p| !p.is_light));
        });
    }
}
