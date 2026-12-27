//! Adding a repository that is not a folder on this Mac yet: Clone
//! Repository, with the user's own on GitHub to pick from, and New GitHub
//! Repository, which makes one there and clones it.

use std::sync::Arc;

use gpui_kit::Focusable as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Div, Entity, SharedString, Window, div, px};
use parking_lot::Mutex;
use tempest_core::pr::Tools;
use tempest_core::repo_sources::{self, GithubRepo};
use tempest_core::types::VcsType;
use tempest_core::url_utils::repo_name_from_url;
use tempest_core::worktree::{SourceRepo, Worktree, WorktreeManager};

use super::AppView;
use super::dialogs::{Dialog, DialogState};
use crate::theme;

/// The most repositories shown at once; typing narrows them.
const SHOWN: usize = 50;

/// Where a clone is put, and with which tool.
pub(super) struct CloneTo {
    /// Empty means `~/tempest/repos/<its name>`.
    pub path: Entity<InputState>,
    pub with_jj: bool,
    /// With jj: keep a `.git` beside `.jj`, for tools that want one.
    pub colocate: bool,
}

impl CloneTo {
    fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/tempest/repos/…"));
        CloneTo { path, with_jj: false, colocate: false }
    }
}

/// The user's repositories on GitHub, to pick from.
pub(super) enum GithubRepoList {
    Loading,
    Ready(Vec<GithubRepo>),
    Error(String),
}

/// What is to be cloned.
enum Source {
    /// An address, or `owner/repo` on GitHub.
    Existing(String),
    /// One to make on GitHub first: `name` or `organization/name`.
    New { name: String, private: bool },
}

struct Failure {
    error: String,
    /// The repository that was made on GitHub before it went wrong.
    made: Option<String>,
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Failure { error, made: None }
    }
}

/// Clone `source`, made on GitHub first if it is new, and add the clone.
fn clone_and_add(
    source: Source,
    typed_path: &str,
    vcs: VcsType,
    colocate: bool,
    tools: &Tools,
    manager: &Mutex<WorktreeManager>,
) -> Result<(SourceRepo, Vec<Worktree>), Failure> {
    let folder = match &source {
        Source::Existing(address) => repo_name_from_url(address),
        Source::New { name, .. } => repo_sources::new_repo_folder(name)?,
    };
    // Refused before anything is made on GitHub.
    let target = repo_sources::clone_target(typed_path, &folder)?;
    let (cloned, made) = match source {
        Source::Existing(typed) => {
            let address = repo_sources::clone_address(tools, &typed);
            (repo_sources::clone_repository(tools, vcs, &address, &target, colocate), None)
        }
        Source::New { name, private } => {
            let made = repo_sources::create_github_repo(tools, &name, private)?;
            let address = repo_sources::clone_address(tools, &made);
            // Its tests are where it is written; the app's do not wait.
            let pauses: &[_] = if cfg!(test) { &[] } else { &repo_sources::NEW_REPO_PAUSES };
            let cloned =
                repo_sources::clone_new_repository(tools, vcs, &address, &target, colocate, pauses);
            (cloned, Some(made))
        }
    };
    cloned
        .and_then(|()| {
            let mut manager = manager.lock();
            let repo = manager.add_repo(&target.to_string_lossy()).map_err(|error| error.0)?;
            let worktrees = manager.worktrees(&repo.id);
            Ok((repo, worktrees))
        })
        .map_err(|error| Failure { error, made })
}

fn label(text: &'static str) -> Div {
    div().text_size(px(11.)).text_color(theme::subtext()).child(text)
}

fn note(text: impl Into<SharedString>) -> Div {
    div().text_size(px(11.)).text_color(theme::overlay()).child(text.into())
}

fn field(input: &Entity<InputState>) -> Div {
    div()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .child(Input::new(input).appearance(false))
}

impl AppView {
    /// List a repository that was added, in every window.
    pub(super) fn show_added_repo(
        &mut self,
        repo: SourceRepo,
        worktrees: Vec<Worktree>,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            if !core.repos.iter().any(|existing| existing.id == repo.id) {
                core.repos.push(repo.clone());
            }
            core.worktrees.insert(repo.id, worktrees);
            core.refresh_sidebar_info(cx);
            cx.notify();
        });
        cx.notify();
    }

    /// Ask for a repository to clone.
    pub(super) fn open_clone_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let to = CloneTo::new(window, cx);
        self.open_clone_dialog(String::new(), to, window, cx);
    }

    fn open_clone_dialog(
        &mut self,
        address: String,
        to: CloneTo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("owner/repository, or any Git address")
                .default_value(address)
        });
        self.open_dialog(Dialog::Clone { url, repos: GithubRepoList::Loading, to }, window, cx);
        let Some(dialog_id) = self.dialog.as_ref().map(|state| state.id) else {
            return;
        };
        let tools = self.core.read(cx).pr_tools();
        cx.spawn(async move |this, cx| {
            let listed = cx
                .background_executor()
                .spawn(async move { repo_sources::list_github_repos(&tools) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::Clone { repos, .. }, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                {
                    *repos = match listed {
                        Ok(listed) => GithubRepoList::Ready(listed),
                        Err(error) => GithubRepoList::Error(error),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask for a repository to make on GitHub.
    pub(super) fn open_create_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("my-project, or organization/my-project")
        });
        let to = CloneTo::new(window, cx);
        // Private until the user says otherwise: that can be undone.
        self.open_dialog(Dialog::CreateRepo { name, private: true, to }, window, cx);
    }

    /// Clone what the open dialog asks for, made on GitHub first if it is
    /// new, and go to it.
    pub(super) fn submit_clone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let core = self.core.read(cx);
        let (Some(manager), tools) = (core.manager.clone(), core.pr_tools()) else {
            return;
        };
        let Some(state) = self.dialog.as_mut().filter(|state| !state.busy) else {
            return;
        };
        let typed = |input: &Entity<InputState>, cx: &App| input.read(cx).value().trim().to_owned();
        let (source, to) = match &state.dialog {
            Dialog::Clone { url, to, .. } => {
                let address = typed(url, cx);
                if address.is_empty() {
                    return self.fail_dialog("Give the repository's name or address", cx);
                }
                (Source::Existing(address), to)
            }
            Dialog::CreateRepo { name, private, to } => {
                let name = typed(name, cx);
                if let Err(error) = repo_sources::new_repo_folder(&name) {
                    return self.fail_dialog(error, cx);
                }
                (Source::New { name, private: *private }, to)
            }
            _ => return,
        };
        let path = typed(&to.path, cx);
        let (with_jj, colocate) = (to.with_jj, to.colocate);
        let vcs = if with_jj { VcsType::Jj } else { VcsType::Git };
        let dialog_id = state.id;
        state.busy = true;
        state.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let added = {
                let (path, manager) = (path.clone(), Arc::clone(&manager));
                cx.background_executor()
                    .spawn(async move {
                        clone_and_add(source, &path, vcs, colocate, &tools, &manager)
                    })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| {
                // Put away meanwhile, the dialog no longer says how it went,
                // and what is in front is left there.
                let open = this.dialog.as_ref().is_some_and(|state| state.id == dialog_id);
                match added {
                    Ok((repo, worktrees)) => {
                        let first = worktrees.first().map(|worktree| worktree.path.clone());
                        let name = repo.name.clone();
                        this.show_added_repo(repo, worktrees, cx);
                        if !open {
                            this.notice.set(format!("Added {name}"));
                        } else {
                            this.close_dialog(window, cx);
                            if let Some(path) = first {
                                this.select_worktree(&path, window, cx);
                            }
                        }
                    }
                    Err(Failure { error, made }) => {
                        let error = match &made {
                            Some(made) => {
                                format!("{made} is on GitHub now, but was not added. {error}")
                            }
                            None => error,
                        };
                        if !open {
                            this.notice.set(error);
                        } else {
                            // It must not be made twice: what is left to do
                            // is to clone it.
                            if let Some(made) = made {
                                let to = CloneTo { with_jj, colocate, ..CloneTo::new(window, cx) };
                                to.path.update(cx, |input, cx| input.set_value(path, window, cx));
                                this.open_clone_dialog(made, to, window, cx);
                            }
                            this.fail_dialog(error, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether Return creates the repository: not while a button of New
    /// GitHub Repository has the keyboard (Return on Public chooses it).
    pub(super) fn return_creates_repo(
        &self,
        name: &Entity<InputState>,
        to: &CloneTo,
        window: &Window,
        cx: &App,
    ) -> bool {
        [name, &to.path].iter().any(|input| input.read(cx).focus_handle(cx).is_focused(window))
            || self.dialog.as_ref().is_some_and(|state| state.focus.is_focused(window))
    }

    /// The body of Clone Repository.
    pub(super) fn render_clone_repo(
        &self,
        url: &Entity<InputState>,
        repos: &GithubRepoList,
        to: &CloneTo,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Repository"))
            .child(field(url))
            .child(label("Yours on GitHub"))
            .child(self.render_github_repos(url, repos, cx))
            .child(self.render_clone_to(to, busy, cx))
            .into_any_element()
    }

    fn render_github_repos(
        &self,
        url: &Entity<InputState>,
        repos: &GithubRepoList,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let repos = match repos {
            GithubRepoList::Loading => return note("Loading…").into_any_element(),
            GithubRepoList::Error(error) => return note(error.clone()).into_any_element(),
            GithubRepoList::Ready(repos) => repos,
        };
        let typed = url.read(cx).value().trim().to_owned();
        let found = repo_sources::filter_github_repos(repos, &typed);
        if found.is_empty() {
            return note(if repos.is_empty() {
                "You have none there yet."
            } else {
                "None of those pushed to lately match. Any other can still be cloned by its name or address."
            })
            .into_any_element();
        }
        let mut list = div()
            .id("clone-github-repos")
            .debug_selector(|| "clone-github-repos".to_owned())
            .max_h(px(180.))
            .overflow_y_scroll()
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::mantle())
            .p_1()
            .flex()
            .flex_col()
            .gap_0p5();
        for repo in found.into_iter().take(SHOWN) {
            let id = format!("clone-github-repo-{}", repo.slug);
            let (url, slug) = (url.clone(), repo.slug.clone());
            list = list.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id.clone())
                    .flex_none()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .when(repo.slug == typed, |row| row.bg(theme::surface1()))
                    .hover(|style| style.bg(theme::surface0()))
                    .on_click(move |_, window, cx| {
                        url.update(cx, |input, cx| {
                            input.set_value(slug.clone(), window, cx);
                            input.focus(window, cx);
                        });
                    })
                    .child(div().flex_none().text_color(theme::blue()).child(repo.slug.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::subtext())
                            .child(repo.description.clone()),
                    )
                    .when(repo.private, |row| row.child(note("Private").flex_none())),
            );
        }
        list.into_any_element()
    }

    /// The body of New GitHub Repository.
    pub(super) fn render_create_repo(
        &self,
        name: &Entity<InputState>,
        private: bool,
        to: &CloneTo,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choice = |id: &'static str, text: &'static str, is: bool, cx: &mut Context<Self>| {
            let button = Button::new(id)
                .debug_selector(move || id.to_owned())
                .xsmall()
                .disabled(busy)
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(DialogState {
                        busy: false,
                        dialog: Dialog::CreateRepo { private, .. },
                        ..
                    }) = &mut this.dialog
                    {
                        *private = is;
                        cx.notify();
                    }
                }));
            if private == is { button.primary() } else { button.outline() }
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Name"))
            .child(field(name))
            .child(label("Who can see it"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(choice("create-repo-private", "Private", true, cx))
                    .child(choice("create-repo-public", "Public", false, cx))
                    .child(note(if private {
                        "Only you, and those given access on GitHub"
                    } else {
                        "Anyone on the internet"
                    })),
            )
            .child(self.render_clone_to(to, busy, cx))
            .child(note("It starts with a README, so that worktrees have a commit to start from."))
            .into_any_element()
    }

    /// Where the clone goes and with which tool, in both dialogs.
    fn render_clone_to(&self, to: &CloneTo, busy: bool, cx: &mut Context<Self>) -> Div {
        let toggle = |id: &'static str,
                      text: &'static str,
                      on: bool,
                      cx: &mut Context<Self>,
                      set: fn(&mut CloneTo, bool)| {
            Checkbox::new(id)
                .debug_selector(move || id.to_owned())
                .small()
                .checked(on)
                .disabled(busy)
                .label(text)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if let Some(DialogState {
                        busy: false,
                        dialog: Dialog::Clone { to, .. } | Dialog::CreateRepo { to, .. },
                        ..
                    }) = &mut this.dialog
                    {
                        set(to, *checked);
                        cx.notify();
                    }
                }))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Where to put it (empty: ~/tempest/repos/<its name>)"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(field(&to.path)))
                    .child(
                        Button::new("clone-browse")
                            .outline()
                            .small()
                            .disabled(busy)
                            .label("Browse…")
                            .on_click(cx.listener({
                                let path = to.path.clone();
                                move |this, _, window, cx| {
                                    this.browse_for_folder(path.clone(), window, cx)
                                }
                            })),
                    ),
            )
            .child(toggle("clone-with-jj", "Clone with Jujutsu", to.with_jj, cx, |to, on| {
                to.with_jj = on
            }))
            .when(to.with_jj, |body| {
                body.child(toggle(
                    "clone-colocate",
                    "Keep a .git beside it (colocate)",
                    to.colocate,
                    cx,
                    |to, on| to.colocate = on,
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::super::test_support::{Scratch, app_on_repo, app_on_repo_in_root, eventually};
    use super::*;
    use gpui_kit::{
        KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext,
    };

    /// Stand-ins for `gh`, which writes down what it is asked and creates
    /// `me/new`, and for `git`, which clones `me/app` and `me/new` from the
    /// scratch repository while there is no file `offline`. No test here may
    /// reach GitHub.
    struct Fake {
        root: PathBuf,
    }

    impl Fake {
        fn install(scratch: &Scratch, view: &Entity<AppView>, cx: &mut VisualTestContext) -> Self {
            let root = scratch.repo.parent().unwrap().to_owned();
            let real = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
            let gh = script(
                &root.join("gh"),
                &format!(
                    r#"echo "$*" >> '{root}/gh.log'
case "$1 $2" in
"api user/repos"*) echo '[{{"full_name":"me/app","description":"An app","private":true}},{{"full_name":"org/lib","description":null,"private":false}}]' ;;
"repo create") echo https://github.com/me/new ;;
*) exit 1 ;;
esac"#,
                    root = root.display()
                ),
            );
            let git = script(
                &root.join("git"),
                &format!(
                    r#"if [ "$1" = clone ] && [ -e '{root}/offline' ]; then echo 'no network' >&2; exit 128; fi
exec '{real}' -c 'url.{repo}.insteadOf=https://github.com/me/app.git' -c 'url.{repo}.insteadOf=https://github.com/me/new.git' "$@""#,
                    root = root.display(),
                    real = real.display(),
                    repo = scratch.repo.display(),
                ),
            );
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.gh_path = Some(gh);
                    core.config.git_path = Some(git);
                });
            });
            Fake { root }
        }

        /// The repositories `gh` was asked to create, as it was asked.
        fn created(&self) -> Vec<String> {
            let log = std::fs::read_to_string(self.root.join("gh.log")).unwrap_or_default();
            log.lines().filter(|line| line.starts_with("repo create")).map(str::to_owned).collect()
        }
    }

    fn script(path: &Path, body: &str) -> String {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("no {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
    }

    /// The first field of the open dialog, and where the clone goes.
    fn fields(app: &AppView) -> (Entity<InputState>, Entity<InputState>) {
        match app.dialog.as_ref().map(|state| &state.dialog) {
            Some(
                Dialog::Clone { url: first, to, .. } | Dialog::CreateRepo { name: first, to, .. },
            ) => (first.clone(), to.path.clone()),
            _ => panic!("the dialog is not open"),
        }
    }

    fn fill(view: &Entity<AppView>, cx: &mut VisualTestContext, first: &str, path: &Path) {
        let (first, path) = (first.to_owned(), path.to_string_lossy().into_owned());
        view.update_in(cx, |app, window, cx| {
            let (input, to) = fields(app);
            input.update(cx, |input, cx| input.set_value(first, window, cx));
            to.update(cx, |input, cx| input.set_value(path, window, cx));
        });
        cx.run_until_parked();
    }

    /// Wait until the clone at `target` is listed, and in front.
    fn is_gone_to(view: &Entity<AppView>, cx: &mut VisualTestContext, target: &Path) {
        eventually(cx, "the clone is among the repositories", |cx| {
            view.read_with(cx, |app, cx| app.dialog.is_none() && app.core.read(cx).repos.len() == 2)
        });
        assert!(target.join(".git").exists());
        let selected = view.read_with(cx, |app, _| PathBuf::from(app.selected.clone().unwrap()));
        assert_eq!(selected.canonicalize().unwrap(), target.canonicalize().unwrap());
    }

    #[gpui_kit::test]
    fn add_repository_offers_to_clone_or_create_one(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let _fake = Fake::install(&scratch, &view, cx);
        // The first is the folder picker, which is the system's own.
        for (downs, title) in [(2, "clone"), (3, "create")] {
            click(cx, "sidebar-add-repo");
            for _ in 0..downs {
                cx.simulate_keystrokes("down");
            }
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            view.update_in(cx, |app, window, cx| {
                let opened = match app.dialog.as_ref().map(|state| &state.dialog) {
                    Some(Dialog::Clone { .. }) => "clone",
                    Some(Dialog::CreateRepo { .. }) => "create",
                    _ => "neither",
                };
                assert_eq!(opened, title);
                app.close_dialog(window, cx);
            });
        }
    }

    #[gpui_kit::test]
    fn a_repository_is_cloned_by_its_address_and_gone_to(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = Fake::install(&scratch, &view, cx);
        let target = fake.root.join("clones/copy");
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        // Without an address nothing is tried.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.as_ref().unwrap().error.is_some()));
        fill(&view, cx, &scratch.repo.to_string_lossy(), &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
    }

    #[gpui_kit::test]
    fn one_of_the_users_repositories_on_github_is_picked_and_cloned(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = Fake::install(&scratch, &view, cx);
        let clones = fake.root.join("clones");
        std::fs::create_dir(&clones).unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        eventually(cx, "the repositories are listed", |cx| {
            cx.debug_bounds("clone-github-repo-org/lib").is_some()
        });
        click(cx, "clone-github-repo-me/app");
        assert!(cx.debug_bounds("clone-github-repo-org/lib").is_none(), "the list is narrowed");
        let picked = view.read_with(cx, |app, cx| fields(app).0.read(cx).value().to_string());
        assert_eq!(picked, "me/app");
        // Into a folder that is there, under its own name.
        fill(&view, cx, &picked, &clones);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &clones.join("app"));
        assert!(fake.created().is_empty());
    }

    #[gpui_kit::test]
    fn a_repository_is_created_on_github_and_cloned(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = Fake::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        let is_private = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| match app.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::CreateRepo { private, .. }) => *private,
                _ => panic!("the dialog is not open"),
            })
        };
        assert!(is_private(cx), "private until the user says otherwise");

        // Neither a name GitHub would change nor a place that is taken gets
        // as far as GitHub.
        for (name, path) in [("my app", &target), ("new", &scratch.repo.join("notes.txt"))] {
            fill(&view, cx, name, path);
            view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
            eventually(cx, "it is refused", |cx| {
                view.read_with(cx, |app, _| {
                    app.dialog.as_ref().is_some_and(|state| !state.busy && state.error.is_some())
                })
            });
        }
        assert!(fake.created().is_empty());

        // Return on a button is the button's.
        fill(&view, cx, "new", &target);
        view.update_in(cx, |app, window, cx| {
            fields(app).0.update(cx, |input, cx| input.focus(window, cx));
        });
        cx.simulate_keystrokes("tab tab");
        // A button is pressed when the key is let go.
        let keystroke = Keystroke::parse("enter").unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
        cx.run_until_parked();
        assert!(fake.created().is_empty());
        assert!(!is_private(cx), "Return on Public chooses it");

        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
        assert_eq!(fake.created(), ["repo create new --public --add-readme"]);
    }

    #[gpui_kit::test]
    fn a_repository_that_was_created_but_not_cloned_is_not_created_again(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = Fake::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        std::fs::write(fake.root.join("offline"), "").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        fill(&view, cx, "new", &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "it asks to clone it instead", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState { dialog: Dialog::Clone { .. }, error: Some(_), .. })
                )
            })
        });
        view.read_with(cx, |app, cx| {
            let error = app.dialog.as_ref().unwrap().error.clone().unwrap();
            assert!(error.starts_with("me/new is on GitHub now"), "{error}");
            assert!(error.contains("no network"), "{error}");
            let (address, path) = fields(app);
            assert_eq!(address.read(cx).value(), "me/new");
            assert_eq!(path.read(cx).value(), target.to_string_lossy().as_ref());
        });
        std::fs::remove_file(fake.root.join("offline")).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
        assert_eq!(fake.created(), ["repo create new --private --add-readme"]);
    }

    #[gpui_kit::test]
    fn a_dialog_put_away_while_it_works_leaves_what_is_in_front_alone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = Fake::install(&scratch, &view, cx);
        let start = |cx: &mut VisualTestContext, folder: &str| {
            view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
            fill(&view, cx, "new", &fake.root.join(folder));
            view.update_in(cx, |app, window, cx| {
                app.submit_dialog(window, cx);
                app.close_dialog(window, cx);
                app.run_command("create-repo", window, cx);
            });
        };
        let said = |cx: &mut VisualTestContext, text: &str| {
            eventually(cx, text, |cx| {
                view.read_with(cx, |app, _| {
                    app.notice.clone_text().is_some_and(|notice| notice.contains(text))
                })
            });
            view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().expect("the other dialog is still open");
                assert!(state.error.is_none());
                assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            });
        };
        start(cx, "first");
        said(cx, "Added first");
        std::fs::write(fake.root.join("offline"), "").unwrap();
        start(cx, "second");
        said(cx, "me/new is on GitHub now, but was not added.");
    }
}
