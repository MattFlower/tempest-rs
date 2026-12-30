//! The folder list of Add a Folder on a host: what is in the folder the
//! field names, asked of the machine as the path is typed, to click through
//! or complete with Tab.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, SharedString, Window, div, px};
use tempest_core::host_os::HostOs;
use tempest_core::hosts;

use super::AppView;
use super::dialogs::{Dialog, DialogState};
use crate::theme;

/// How long a listing may take before the list says so.
const LIST_WITHIN: Duration = Duration::from_secs(20);
/// How long typing pauses before the host is asked.
const PAUSE: Duration = Duration::from_millis(150);
/// Numbers each listing asked for, in every dialog, so that a reply is
/// shown only by the list that asked for it, and only while it still wants it.
static NEXT_LISTING: AtomicU64 = AtomicU64::new(1);

/// The folder the field names, and the folders in it that begin with what
/// is typed after it: no more than [`hosts::FOLDER_LIST_LIMIT`].
#[derive(Default)]
pub(super) struct HostFolderList {
    /// The folder listed or being listed.
    pub(super) dir: Option<String>,
    /// The start of a name the host was asked for.
    pub(super) fragment: String,
    /// The names of the folders that begin with it: `None` while being
    /// asked, `Err` with the reason when they could not be listed.
    pub(super) names: Option<Result<Vec<String>, String>>,
    /// More begin with it than were listed.
    pub(super) more: bool,
    /// The number of the listing last asked for (see [`NEXT_LISTING`]).
    pub(super) asked: u64,
    /// Whether this listing was checked as a Windows-only path (`C:/…` or
    /// `\\server\share…`).
    pub(super) windows_only: bool,
    /// Set once the host itself reported that it does not run Windows.
    pub(super) not_windows: bool,
}

enum FolderListing {
    Listed(Vec<String>, bool),
    Failed(String),
    NotWindows,
}

impl HostFolderList {
    /// Whether what is asked for, or was listed, already has every folder of
    /// `dir` that begins with `fragment`: a complete listing of a shorter
    /// start of the same name is narrowed here rather than asked again.
    fn covers(&self, dir: &str, fragment: &str, windows_only: bool) -> bool {
        if self.dir.as_deref() != Some(dir) || (windows_only && !self.windows_only) {
            return false;
        }
        match &self.names {
            None => fragment == self.fragment && windows_only == self.windows_only,
            Some(Err(_)) => false,
            Some(Ok(_)) => {
                fragment == self.fragment
                    || (!self.more
                        && fragment.starts_with(self.fragment.as_str())
                        // Hidden folders were left out unless a `.` was asked for.
                        && (self.fragment.starts_with('.') || !fragment.starts_with('.')))
            }
        }
    }
}

/// The parent of a folder the list shows, `None` at the root (`/`, `C:/`, or
/// a network share's `//server/share`).
fn parent_of(dir: &str) -> Option<String> {
    let trimmed = dir.trim_end_matches('/');
    if hosts::share_root(trimmed) == Some(trimmed) {
        return None;
    }
    // A root (`/`, `C:/`) has no `/` but the one it ends in.
    let slash = trimmed.rfind('/')?;
    Some(dir[..=slash].to_owned())
}

impl AppView {
    /// Interpret what is typed in the folder field for `machine`, keeping
    /// Windows-only spellings (`C:\…`, `\\server\share…`) as typed once the
    /// machine is known not to run Windows. Also returns whether the typed
    /// path is Windows-only.
    fn typed_host_folder(
        &self,
        machine: &str,
        raw: &str,
        not_windows: bool,
        cx: &App,
    ) -> (String, bool) {
        let windows_only = hosts::is_windows_only_path(raw);
        let known_non_windows = not_windows
            || self
                .core
                .read(cx)
                .host_helpers
                .get(machine)
                .and_then(|state| state.os())
                .is_some_and(|os| os != HostOs::Windows);
        let typed = if windows_only && known_non_windows {
            raw.to_owned()
        } else {
            hosts::typed_path_there(raw)
        };
        (typed, windows_only)
    }

    /// Ask the host for the folders the path field now names, unless what
    /// was listed (or is being listed) already has them. What could not be
    /// listed is asked for again.
    pub(super) fn follow_host_folder_field(&mut self, cx: &mut Context<Self>) {
        let Some((machine, raw, not_windows)) =
            self.dialog.as_ref().and_then(|state| match &state.dialog {
                Dialog::AddHostFolder { machine, path, folders } => {
                    Some((machine.clone(), path.read(cx).value().to_string(), folders.not_windows))
                }
                _ => None,
            })
        else {
            return;
        };
        // Spaces at the end may be part of a name; at the start they are not.
        let (typed, windows_only) =
            self.typed_host_folder(&machine, raw.trim_start(), not_windows, cx);
        let Some((dir, fragment)) = hosts::folder_query(&typed) else {
            return cx.notify();
        };
        let Some(Dialog::AddHostFolder { folders, .. }) =
            self.dialog.as_mut().map(|state| &mut state.dialog)
        else {
            return;
        };
        if folders.covers(&dir, fragment, windows_only) {
            return cx.notify();
        }
        let asked = NEXT_LISTING.fetch_add(1, Ordering::Relaxed);
        let glob = hosts::folder_glob(fragment);
        folders.dir = Some(dir.clone());
        folders.fragment = fragment.to_owned();
        folders.names = None;
        folders.more = false;
        folders.asked = asked;
        folders.windows_only = windows_only;
        cx.notify();
        let Some(host) = self.core.read(cx).host.clone() else {
            return self.show_host_folders(asked, Err("herdr-core is not running".to_owned()), cx);
        };
        cx.spawn(async move |this, cx| {
            // While a name is being typed, ask only once it pauses.
            cx.background_executor().timer(PAUSE).await;
            let still = this.update(cx, |this, _| this.host_folders_asked() == Some(asked));
            if !matches!(still, Ok(true)) {
                return;
            }
            let listed = cx
                .background_executor()
                .spawn(async move {
                    let limit = hosts::FOLDER_LIST_LIMIT.to_string();
                    let only_windows = if windows_only { "1" } else { "0" };
                    let argv = [
                        "/bin/sh",
                        "-c",
                        hosts::LIST_FOLDERS_SCRIPT,
                        "_",
                        &dir,
                        &glob,
                        &limit,
                        only_windows,
                    ];
                    let ran = match host.client().exec_argv(
                        Some(&machine),
                        &argv,
                        None,
                        &BTreeMap::new(),
                        None,
                        LIST_WITHIN,
                    ) {
                        Ok(ran) => ran,
                        Err(error) => return FolderListing::Failed(error.to_string()),
                    };
                    if ran.timed_out {
                        return FolderListing::Failed(format!("{machine} took too long to answer"));
                    }
                    match ran.code {
                        Some(0) if !ran.truncated => {
                            let (names, more) = hosts::parse_folder_names(&ran.stdout);
                            FolderListing::Listed(names, more)
                        }
                        Some(0) => {
                            FolderListing::Failed(format!("{machine} said too much about {dir}"))
                        }
                        Some(2) => FolderListing::Failed(format!("{machine} has no folder {dir}")),
                        Some(3) => {
                            FolderListing::Failed(format!("{dir} on {machine} is not a folder"))
                        }
                        Some(4) => {
                            FolderListing::Failed(format!("You may not look in {dir} on {machine}"))
                        }
                        Some(hosts::NOT_WINDOWS_PATH_EXIT) => FolderListing::NotWindows,
                        _ => {
                            FolderListing::Failed(format!("{dir} could not be listed on {machine}"))
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| match listed {
                FolderListing::Listed(names, more) => {
                    this.show_host_folders(asked, Ok((names, more)), cx)
                }
                FolderListing::Failed(reason) => this.show_host_folders(asked, Err(reason), cx),
                FolderListing::NotWindows => this.mark_host_folders_not_windows(asked, cx),
            });
        })
        .detach();
    }

    /// The host answered that it does not run Windows, so Windows-only
    /// spellings (`C:\…`, `\\server\share…`) are not listed there.
    fn mark_host_folders_not_windows(&mut self, asked: u64, cx: &mut Context<Self>) {
        if let Some(Dialog::AddHostFolder { folders, .. }) =
            self.dialog.as_mut().map(|state| &mut state.dialog)
            && folders.asked == asked
        {
            folders.not_windows = true;
            folders.dir = None;
            folders.names = None;
            folders.more = false;
            cx.notify();
        }
    }

    /// The number of the listing the open Add a Folder last asked for.
    fn host_folders_asked(&self) -> Option<u64> {
        match self.dialog.as_ref().map(|state| &state.dialog) {
            Some(Dialog::AddHostFolder { folders, .. }) => Some(folders.asked),
            _ => None,
        }
    }

    /// Show what listing `asked` found (the names, and whether there were
    /// more), if it is the last one this list asked for: a reply from another
    /// host's dialog, or an older listing of the same folder, is not.
    pub(super) fn show_host_folders(
        &mut self,
        asked: u64,
        listed: Result<(Vec<String>, bool), String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::AddHostFolder { folders, .. }) =
            self.dialog.as_mut().map(|state| &mut state.dialog)
            && folders.asked == asked
        {
            let (names, more) = match listed {
                Ok((names, more)) => (Ok(names), more),
                Err(reason) => (Err(reason), false),
            };
            folders.names = Some(names);
            folders.more = more;
            cx.notify();
        }
    }

    /// Put `value` in the path field and list what it names. Not while the
    /// dialog is adding the folder already submitted.
    fn set_host_folder_field(
        &mut self,
        path: &Entity<InputState>,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog.as_ref().is_none_or(|state| state.busy) {
            return;
        }
        path.update(cx, |input, cx| {
            input.set_value(value, window, cx);
            input.focus(window, cx);
        });
        self.follow_host_folder_field(cx);
    }

    /// Tab in the path field: complete the folder name being typed, when
    /// the caret is at the end and the folders that begin with it are all
    /// known. Tab stays in the field either way, as in a shell (Shift-Tab
    /// still leaves it). `false` when the field does not have the keyboard.
    pub(super) fn complete_host_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(DialogState {
            dialog: Dialog::AddHostFolder { machine, path, folders },
            busy,
            ..
        }) = self.dialog.as_ref()
        else {
            return false;
        };
        let input = path.read(cx);
        if !input.focus_handle(cx).is_focused(window) {
            return false;
        }
        let value = input.value();
        let caret = input.selected_range();
        if *busy || !caret.is_empty() || caret.end != value.len() {
            return true;
        }
        let (typed, windows_only) =
            self.typed_host_folder(machine, value.trim_start(), folders.not_windows, cx);
        let Some((dir, fragment)) = hosts::folder_query(&typed) else {
            return true;
        };
        let Some(Ok(names)) = folders.names.as_ref() else {
            return true;
        };
        if folders.more || !folders.covers(&dir, fragment, windows_only) {
            return true;
        }
        if let Some(completed) = hosts::complete_folder(&typed, names) {
            let path = path.clone();
            self.set_host_folder_field(&path, completed, window, cx);
        }
        true
    }

    /// The list under the path field.
    pub(super) fn render_host_folder_list(
        &self,
        machine: &str,
        path: &Entity<InputState>,
        folders: &HostFolderList,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let note = |text: String| {
            div().px_2().py_1().text_size(px(11.)).text_color(theme::overlay()).child(text)
        };
        let (typed, _) = self.typed_host_folder(
            machine,
            path.read(cx).value().trim_start(),
            folders.not_windows,
            cx,
        );
        let (Some(dir), Some((_, fragment))) =
            (folders.dir.as_deref(), hosts::folder_query(&typed))
        else {
            return note("Type a path from / to see the folders in it.".to_owned())
                .into_any_element();
        };
        let row =
            |id: String, icon: IconName, text: String, value: String, cx: &mut Context<Self>| {
                let path = path.clone();
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id.clone())
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .hover(|style| style.bg(theme::surface0()))
                    .child(Icon::new(icon).with_size(px(13.)).text_color(theme::overlay()))
                    .child(div().truncate().child(text))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_host_folder_field(&path, value.clone(), window, cx);
                    }))
            };
        let mut list = div()
            .id("host-folder-list")
            .debug_selector(|| "host-folder-list".to_owned())
            .h(px(250.))
            .overflow_y_scroll()
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::mantle())
            .p_1()
            .flex()
            .flex_col();
        if let Some(parent) = parent_of(dir) {
            list = list.child(row(
                "host-folder-up".to_owned(),
                IconName::ArrowUp,
                "..".to_owned(),
                parent,
                cx,
            ));
        }
        list = match &folders.names {
            None => list.child(note("Looking…".to_owned())),
            Some(Err(reason)) => list.child(note(reason.clone())),
            // Listed for a shorter start of the name: narrowed here.
            Some(Ok(names)) => {
                let found = hosts::matching_folders(names, fragment);
                if found.is_empty() {
                    list.child(note(if fragment.is_empty() {
                        "No folders in here".to_owned()
                    } else {
                        format!("No folders here start with “{fragment}”")
                    }))
                } else {
                    for name in found {
                        list = list.child(row(
                            format!("host-folder-{name}"),
                            IconName::Folder,
                            name.to_owned(),
                            hosts::folder_choice(dir, name),
                            cx,
                        ));
                    }
                    if folders.more {
                        list = list.child(note(
                            "There are more: type more of the name to narrow them".to_owned(),
                        ));
                    }
                    list
                }
            }
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("In {dir} (Tab completes)")),
            )
            .child(list)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn up_goes_to_the_parent_and_stops_at_the_root() {
        assert_eq!(parent_of("/home/me").as_deref(), Some("/home/"));
        assert_eq!(parent_of("/home").as_deref(), Some("/"));
        assert_eq!(parent_of("/"), None);
        assert_eq!(parent_of("C:/Users").as_deref(), Some("C:/"));
        assert_eq!(parent_of("C:/"), None);
        assert_eq!(parent_of("//server/share/App/sub").as_deref(), Some("//server/share/App/"));
        assert_eq!(parent_of("//server/share/App").as_deref(), Some("//server/share/"));
        assert_eq!(parent_of("//server/share"), None);
        assert_eq!(parent_of("//server/share/"), None);
    }

    #[test]
    fn a_complete_listing_is_narrowed_and_a_partial_one_asked_again() {
        let listed = |fragment: &str, more: bool| HostFolderList {
            dir: Some("/srv".to_owned()),
            fragment: fragment.to_owned(),
            names: Some(Ok(names(&["code"]))),
            more,
            asked: 1,
            windows_only: false,
            not_windows: false,
        };
        assert!(listed("co", false).covers("/srv", "co", false));
        assert!(listed("co", false).covers("/srv", "cod", false));
        assert!(listed("", false).covers("/srv", "anything", false));
        assert!(!listed("", false).covers("/srv", ".c", false), "hidden ones were left out");
        assert!(listed(".", false).covers("/srv", ".c", false));
        assert!(!listed("co", false).covers("/srv", "c", false), "a shorter start");
        assert!(!listed("co", false).covers("/elsewhere", "co", false));
        assert!(listed("co", true).covers("/srv", "co", false));
        assert!(!listed("co", true).covers("/srv", "cod", false), "there were more");
        assert!(
            !listed("co", false).covers("/srv", "co", true),
            "a POSIX listing must not satisfy a Windows-only path"
        );
        let windows_listed = HostFolderList { windows_only: true, ..listed("co", false) };
        assert!(windows_listed.covers("/srv", "co", true));
        assert!(windows_listed.covers("/srv", "co", false));
        let failed = HostFolderList { names: Some(Err("no".to_owned())), ..listed("co", false) };
        assert!(!failed.covers("/srv", "co", false));
        let asking = HostFolderList { names: None, ..listed("co", false) };
        assert!(asking.covers("/srv", "co", false));
        assert!(!asking.covers("/srv", "cod", false));
        let asking_windows =
            HostFolderList { names: None, windows_only: true, ..listed("co", false) };
        assert!(asking_windows.covers("/srv", "co", true));
        assert!(
            !asking_windows.covers("/srv", "co", false),
            "a pending Windows-only lookup must not swallow a POSIX lookup"
        );
    }

    #[gpui_kit::test]
    fn typing_lists_the_folder_and_clicking_or_tab_goes_into_one(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            let path = app.host_folder_field();
            // Nothing typed: nothing listed.
            app.follow_host_folder_field(cx);
            assert!(app.host_folder_list().dir.is_none());

            // A path names a folder to list; without herdr-core it says so.
            app.set_host_folder_field(&path, "/home/me/co".to_owned(), window, cx);
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me"));
            assert_eq!(app.host_folder_list().fragment, "co");
            assert!(matches!(&app.host_folder_list().names, Some(Err(reason)) if reason.contains("herdr-core")));
            // A folder that could not be listed is asked for again.
            let failed = app.host_folder_list().asked;
            app.follow_host_folder_field(cx);
            assert!(app.host_folder_list().asked > failed);
            // What the last listing asked for finds is shown; an older one's
            // reply (another host's, or of a folder typed before) is not.
            app.listed("/home/me", &["code", "codex"], false, cx);
            let stale = app.host_folder_list().asked - 1;
            app.show_host_folders(stale, Ok((names(&["nope"]), false)), cx);
            assert_eq!(
                app.host_folder_list().names.as_ref().unwrap().as_ref().unwrap(),
                &names(&["code", "codex"])
            );
            let _ = app.render_dialog(cx);

            // Tab completes what the matches share; typing on is narrowed
            // here, not asked again.
            let asked = app.host_folder_list().asked;
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/code");
            assert_eq!(app.host_folder_list().asked, asked);
            // With more folders than were listed, Tab completes nothing but
            // stays in the field.
            app.set_host_folder_field(&path, "/home/me/d".to_owned(), window, cx);
            app.listed("/home/me", &["d1", "d2"], true, cx);
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/d");
            // Typing more asks again, and then the one left is completed.
            app.set_host_folder_field(&path, "/home/me/do".to_owned(), window, cx);
            assert_eq!(app.host_folder_list().fragment, "do");
            app.listed("/home/me", &["docs"], false, cx);
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/docs/");
            // Into it: that folder is asked for next; until it answers, Tab
            // stays in the field and changes nothing.
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me/docs"));
            assert!(app.complete_host_folder(window, cx), "nothing listed yet");
            assert_eq!(path.read(cx).value(), "/home/me/docs/");
        });
        // Clicking a row puts its path in the field.
        view.update_in(cx, |app, _, cx| app.listed("/home/me/docs", &["api"], false, cx));
        cx.run_until_parked();
        let row = cx.debug_bounds("host-folder-api").expect("the row is drawn").center();
        cx.simulate_click(row, Default::default());
        assert_eq!(app_path(&view, cx), "/home/me/docs/api/");
        view.read_with(cx, |app, _| {
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me/docs/api"));
        });
        cx.run_until_parked();
        let up = cx.debug_bounds("host-folder-up").expect("the row is drawn").center();
        cx.simulate_click(up, Default::default());
        assert_eq!(app_path(&view, cx), "/home/me/docs/");

        // The Tab key itself completes, and keeps the keyboard in the field.
        view.update_in(cx, |app, window, cx| {
            let path = app.host_folder_field();
            path.update(cx, |input, cx| {
                input.set_value("/home/me/docs/a", window, cx);
                input.focus(window, cx);
            });
            app.follow_host_folder_field(cx);
            app.listed("/home/me/docs", &["api"], false, cx);
        });
        // Not with the caret before the end: that is not the name being typed.
        cx.simulate_keystrokes("left tab");
        assert_eq!(app_path(&view, cx), "/home/me/docs/a");
        assert!(field_focused(&view, cx), "Tab stays in the field");
        cx.simulate_keystrokes("right tab");
        assert_eq!(app_path(&view, cx), "/home/me/docs/api/");
        cx.simulate_keystrokes("tab");
        assert!(field_focused(&view, cx), "with nothing to complete, too");

        // While the folder submitted is being added, the list changes nothing.
        view.update_in(cx, |app, _, cx| app.listed("/home/me/docs/api", &["v1"], false, cx));
        cx.run_until_parked();
        view.update(cx, |app, _| app.dialog.as_mut().unwrap().busy = true);
        let row = cx.debug_bounds("host-folder-v1").expect("the row is drawn").center();
        cx.simulate_click(row, Default::default());
        assert_eq!(app_path(&view, cx), "/home/me/docs/api/");
        view.update_in(cx, |app, window, cx| {
            let path = app.host_folder_field();
            path.update(cx, |input, cx| {
                input.set_value("/home/me/docs/api/v", window, cx);
                input.focus(window, cx);
            });
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/docs/api/v");
        });
    }

    fn app_path(view: &Entity<AppView>, cx: &mut gpui_kit::VisualTestContext) -> String {
        view.read_with(cx, |app, cx| app.host_folder_field().read(cx).value().to_string())
    }

    fn field_focused(view: &Entity<AppView>, cx: &mut gpui_kit::VisualTestContext) -> bool {
        view.update_in(cx, |app, window, cx| {
            app.host_folder_field().read(cx).focus_handle(cx).is_focused(window)
        })
    }

    #[gpui_kit::test]
    fn the_folders_are_asked_of_the_machine(cx: &mut gpui_kit::TestAppContext) {
        use super::super::test_support::{app_on_repo, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start("folders") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let there = tempfile::tempdir().unwrap();
        let there = there.path().canonicalize().unwrap();
        std::fs::create_dir(there.join("app")).unwrap();
        std::fs::create_dir(there.join("Api")).unwrap();
        for n in 0..15 {
            std::fs::create_dir(there.join(format!("b{n:02}"))).unwrap();
        }
        std::fs::write(there.join("readme"), "x").unwrap();

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
            });
            app.open_add_host_folder(&host.machine, window, cx);
        });
        // The field starts at the home folder there, and lists it.
        eventually(cx, "home is filled in", |cx| app_path(&view, cx).ends_with('/'));
        let ask = |typed: String, cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                let path = app.host_folder_field();
                app.set_host_folder_field(&path, typed, window, cx);
            });
            // Past the pause that waits for typing to stop.
            cx.executor().advance_clock(PAUSE);
            eventually(cx, "the folder is listed", |cx| {
                view.read_with(cx, |app, _| app.host_folder_list().names.is_some())
            });
            view.read_with(cx, |app, _| {
                let list = app.host_folder_list();
                (list.names.clone().unwrap(), list.more)
            })
        };
        // Those that begin with what is typed, either case.
        assert_eq!(ask(format!("{}/a", there.display()), cx), (Ok(names(&["Api", "app"])), false));
        // No more than ten, and it says there are more.
        let (some, more) = ask(format!("{}/b", there.display()), cx);
        assert_eq!(some.unwrap().len(), hosts::FOLDER_LIST_LIMIT);
        assert!(more);
        assert_eq!(ask(format!("{}/b1", there.display()), cx).0.unwrap().len(), 5);
        // A file is not a folder to look in.
        let (failed, _) = ask(format!("{}/readme/", there.display()), cx);
        assert!(failed.is_err_and(|reason| reason.contains("is not a folder")));

        // A Windows-style `\\…` share path is not listed on a non-Windows host,
        // even when `//…` names an existing folder there.
        let backslash_share = format!("\\{}\\a", there.display()).replace('/', "\\");
        view.update_in(cx, |app, window, cx| {
            let path = app.host_folder_field();
            app.set_host_folder_field(&path, backslash_share, window, cx);
        });
        cx.executor().advance_clock(PAUSE);
        eventually(cx, "the machine refuses the Windows-only share", |cx| {
            view.read_with(cx, |app, _| app.host_folder_list().not_windows)
        });
        view.read_with(cx, |app, _| {
            assert!(app.host_folder_list().dir.is_none());
            assert!(app.host_folder_list().names.is_none());
        });
        // Normal POSIX paths still list afterwards.
        assert_eq!(ask(format!("{}/a", there.display()), cx), (Ok(names(&["Api", "app"])), false));
    }

    #[gpui_kit::test]
    fn share_paths_with_backslashes_list_and_complete_and_stop_at_the_share_root(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            let path = app.host_folder_field();

            // Incomplete share paths do not list `/` or `//server`.
            for incomplete in [r"\\", r"\\server", r"\\server\", r"\\server\share"] {
                app.set_host_folder_field(&path, incomplete.to_owned(), window, cx);
                assert!(app.host_folder_list().dir.is_none(), "{incomplete}");
            }

            // Typing under `\\server\share\` lists `//server/share` and Tab completes.
            app.set_host_folder_field(&path, r"\\server\share\a".to_owned(), window, cx);
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("//server/share"));
            assert_eq!(app.host_folder_list().fragment, "a");
            app.listed("//server/share", &["App"], false, cx);
        });
        // At the share root there is no `..` row.
        cx.run_until_parked();
        assert!(cx.debug_bounds("host-folder-up").is_none());
        assert!(cx.debug_bounds("host-folder-App").is_some());

        // Tab completes to `//server/share/App/`, which does have `..` back to `//server/share/`.
        view.update_in(cx, |app, window, cx| {
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(app.host_folder_field().read(cx).value(), "//server/share/App/");
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("//server/share/App"));
            app.listed("//server/share/App", &["src"], false, cx);
        });
        cx.run_until_parked();
        let up = cx.debug_bounds("host-folder-up").expect("parent row inside share").center();
        cx.simulate_click(up, Default::default());
        assert_eq!(app_path(&view, cx), "//server/share/");

        // On a host already known to run Linux, `\\server\share\a` is not listed at all.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.pretend_linux("box", "/home/me"));
            app.open_add_host_folder("box", window, cx);
            let path = app.host_folder_field();
            app.set_host_folder_field(&path, r"\\server\share\a".to_owned(), window, cx);
            assert!(app.host_folder_list().dir.is_none());
        });
    }

    impl AppView {
        /// As if the listing last asked for, of `dir`, found `found`.
        fn listed(&mut self, dir: &str, found: &[&str], more: bool, cx: &mut Context<Self>) {
            assert_eq!(self.host_folder_list().dir.as_deref(), Some(dir));
            let asked = self.host_folder_list().asked;
            self.show_host_folders(asked, Ok((names(found), more)), cx);
        }

        fn host_folder_list(&self) -> &HostFolderList {
            match self.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::AddHostFolder { folders, .. }) => folders,
                _ => panic!("Add a Folder is open"),
            }
        }

        fn host_folder_field(&self) -> Entity<InputState> {
            match self.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::AddHostFolder { path, .. }) => path.clone(),
                _ => panic!("Add a Folder is open"),
            }
        }
    }
}
