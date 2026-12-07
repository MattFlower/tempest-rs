//! The folder list of Add a Folder on a host: what is in the folder the
//! field names, asked of the machine as the path is typed, to click through
//! or complete with Tab.

use std::collections::BTreeMap;
use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, SharedString, Window, div, px};
use tempest_core::hosts;

use super::AppView;
use super::dialogs::Dialog;
use crate::theme;

/// How long a listing may take before the list says so.
const LIST_WITHIN: Duration = Duration::from_secs(20);
/// At most this many rows are drawn; typing narrows the rest.
const MAX_ROWS: usize = 200;

/// The folder the field names, and what is in it.
#[derive(Default)]
pub(super) struct HostFolderList {
    /// The folder listed or being listed.
    pub(super) dir: Option<String>,
    /// The names of its folders: `None` while being asked, `Err` with the
    /// reason when it could not be listed.
    pub(super) names: Option<Result<Vec<String>, String>>,
}

/// The parent of a folder the list shows, `None` at the root.
fn parent_of(dir: &str) -> Option<String> {
    if dir == "/" {
        return None;
    }
    let (parent, _) = dir.trim_end_matches('/').rsplit_once('/')?;
    Some(if parent.is_empty() { "/".to_owned() } else { format!("{parent}/") })
}

impl AppView {
    /// List the folder the path field now names, unless it is the one
    /// already listed.
    pub(super) fn follow_host_folder_field(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::AddHostFolder { machine, path, folders }) =
            self.dialog.as_mut().map(|state| &mut state.dialog)
        else {
            return;
        };
        let Some((dir, _)) = hosts::folder_query(path.read(cx).value().trim()) else {
            return cx.notify();
        };
        if folders.dir.as_deref() == Some(dir.as_str()) {
            return cx.notify();
        }
        folders.dir = Some(dir.clone());
        folders.names = None;
        let machine = machine.clone();
        cx.notify();
        let Some(host) = self.core.read(cx).host.clone() else {
            return self.show_host_folders(&dir, Err("herdr-core is not running".to_owned()), cx);
        };
        cx.spawn(async move |this, cx| {
            let asked = dir.clone();
            let listed = cx
                .background_executor()
                .spawn(async move {
                    let argv = ["/bin/sh", "-c", hosts::LIST_FOLDERS_SCRIPT, "_", asked.as_str()];
                    let ran = host
                        .client()
                        .exec_argv(Some(&machine), &argv, None, &BTreeMap::new(), None, LIST_WITHIN)
                        .map_err(|error| error.to_string())?;
                    if ran.timed_out {
                        return Err(format!("{machine} took too long to answer"));
                    }
                    match ran.code {
                        // A listing cut short still has whole names.
                        Some(0) => Ok(hosts::parse_folder_names(&ran.stdout)),
                        Some(2) => Err(format!("{machine} has no folder {asked} to look in")),
                        _ => Err(format!("{asked} could not be listed on {machine}")),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| this.show_host_folders(&dir, listed, cx));
        })
        .detach();
    }

    /// Show what a listing found, if the list still follows that folder.
    pub(super) fn show_host_folders(
        &mut self,
        dir: &str,
        listed: Result<Vec<String>, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::AddHostFolder { folders, .. }) =
            self.dialog.as_mut().map(|state| &mut state.dialog)
            && folders.dir.as_deref() == Some(dir)
        {
            folders.names = Some(listed);
            cx.notify();
        }
    }

    /// Put `value` in the path field and list what it names.
    fn set_host_folder_field(
        &mut self,
        path: &Entity<InputState>,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        path.update(cx, |input, cx| {
            input.set_value(value, window, cx);
            input.focus(window, cx);
        });
        self.follow_host_folder_field(cx);
    }

    /// Tab in the path field: complete the folder name being typed. `false`
    /// when there is nothing to complete, so Tab moves on as usual.
    pub(super) fn complete_host_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(Dialog::AddHostFolder { path, folders, .. }) =
            self.dialog.as_ref().map(|state| &state.dialog)
        else {
            return false;
        };
        if !path.read(cx).focus_handle(cx).is_focused(window) {
            return false;
        }
        let typed = path.read(cx).value().trim().to_owned();
        let Some((dir, _)) = hosts::folder_query(&typed) else {
            return false;
        };
        let Some(Ok(names)) = folders.names.as_ref().filter(|_| folders.dir.as_ref() == Some(&dir))
        else {
            return false;
        };
        let Some(completed) = hosts::complete_folder(&typed, names) else {
            return false;
        };
        let path = path.clone();
        self.set_host_folder_field(&path, completed, window, cx);
        true
    }

    /// The list under the path field.
    pub(super) fn render_host_folder_list(
        &self,
        path: &Entity<InputState>,
        folders: &HostFolderList,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let note = |text: String| {
            div().px_2().py_1().text_size(px(11.)).text_color(theme::overlay()).child(text)
        };
        let typed = path.read(cx).value().trim().to_owned();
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
            .h(px(180.))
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
            Some(Ok(names)) => {
                let found = hosts::matching_folders(names, fragment);
                if found.is_empty() {
                    list.child(note(if fragment.is_empty() {
                        "No folders in here".to_owned()
                    } else {
                        format!("No folders here start with “{fragment}”")
                    }))
                } else {
                    let more = found.len().saturating_sub(MAX_ROWS);
                    for name in found.into_iter().take(MAX_ROWS) {
                        list = list.child(row(
                            format!("host-folder-{name}"),
                            IconName::Folder,
                            name.to_owned(),
                            hosts::folder_choice(dir, name),
                            cx,
                        ));
                    }
                    if more > 0 {
                        list = list.child(note(format!("{more} more: type to narrow them")));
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

    #[test]
    fn up_goes_to_the_parent_and_stops_at_the_root() {
        assert_eq!(parent_of("/home/me").as_deref(), Some("/home/"));
        assert_eq!(parent_of("/home").as_deref(), Some("/"));
        assert_eq!(parent_of("/"), None);
    }

    #[gpui_kit::test]
    fn typing_lists_the_folder_and_clicking_or_tab_goes_into_one(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::test_support::app_on_repo;
        let (_scratch, view, cx) = app_on_repo(cx);
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        view.update_in(cx, |app, window, cx| {
            app.open_add_host_folder("box", window, cx);
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog is open");
            };
            let path = path.clone();
            // Nothing typed: nothing listed.
            app.follow_host_folder_field(cx);
            assert!(app.host_folder_list().dir.is_none());

            // A path names a folder to list; without herdr-core it says so.
            app.set_host_folder_field(&path, "/home/me/co".to_owned(), window, cx);
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me"));
            assert!(matches!(&app.host_folder_list().names, Some(Err(reason)) if reason.contains("herdr-core")));
            // What a listing of it finds is shown; one of another folder is not.
            app.show_host_folders("/home/me", Ok(names(&["code", "codex", "docs"])), cx);
            app.show_host_folders("/elsewhere", Ok(names(&["nope"])), cx);
            assert_eq!(
                app.host_folder_list().names.as_ref().unwrap().as_ref().unwrap(),
                &names(&["code", "codex", "docs"])
            );
            let _ = app.render_dialog(cx);

            // Tab completes what the matches share, then the one left.
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/code");
            path.update(cx, |input, cx| input.set_value("/home/me/d", window, cx));
            assert!(app.complete_host_folder(window, cx));
            assert_eq!(path.read(cx).value(), "/home/me/docs/");
            // Into it: that folder is asked for next.
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me/docs"));
            assert!(!app.complete_host_folder(window, cx), "nothing listed yet");
        });
        // Clicking a row puts its path in the field.
        view.update_in(cx, |app, _, cx| {
            app.show_host_folders("/home/me/docs", Ok(names(&["api"])), cx);
        });
        cx.run_until_parked();
        let row = cx.debug_bounds("host-folder-api").expect("the row is drawn").center();
        cx.simulate_click(row, Default::default());
        view.update_in(cx, |app, _, cx| {
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog stays open");
            };
            assert_eq!(path.read(cx).value(), "/home/me/docs/api/");
            assert_eq!(app.host_folder_list().dir.as_deref(), Some("/home/me/docs/api"));
        });
        cx.run_until_parked();
        let up = cx.debug_bounds("host-folder-up").expect("the row is drawn").center();
        cx.simulate_click(up, Default::default());
        view.update_in(cx, |app, _, cx| {
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog stays open");
            };
            assert_eq!(path.read(cx).value(), "/home/me/docs/");
        });
        // The Tab key itself completes in the field.
        view.update_in(cx, |app, window, cx| {
            app.show_host_folders("/home/me/docs", Ok(names(&["api"])), cx);
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog stays open");
            };
            path.update(cx, |input, cx| {
                input.set_value("/home/me/docs/a", window, cx);
                input.focus(window, cx);
            });
        });
        cx.simulate_keystrokes("tab");
        view.update_in(cx, |app, _, cx| {
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog stays open");
            };
            assert_eq!(path.read(cx).value(), "/home/me/docs/api/");
        });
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
        std::fs::create_dir(there.join("api")).unwrap();
        std::fs::write(there.join("readme"), "x").unwrap();
        let typed = format!("{}/a", there.display());

        let (_scratch, view, cx) = app_on_repo(cx);
        let machines = host.client.machines().unwrap();
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
            });
            app.open_add_host_folder(&host.machine, window, cx);
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog is open");
            };
            let path = path.clone();
            app.set_host_folder_field(&path, typed.clone(), window, cx);
        });
        eventually(cx, "the folder is listed", |cx| {
            view.read_with(cx, |app, _| app.host_folder_list().names.is_some())
        });
        view.read_with(cx, |app, _| {
            let names = app.host_folder_list().names.as_ref().unwrap();
            assert_eq!(names.as_ref().unwrap(), &["api".to_owned(), "app".to_owned()]);
        });
        // A folder that is not there says so.
        view.update_in(cx, |app, window, cx| {
            let Some(Dialog::AddHostFolder { path, .. }) =
                app.dialog.as_ref().map(|state| &state.dialog)
            else {
                panic!("the dialog is open");
            };
            let path = path.clone();
            app.set_host_folder_field(&path, format!("{}/readme/", there.display()), window, cx);
        });
        eventually(cx, "the failure is shown", |cx| {
            view.read_with(cx, |app, _| app.host_folder_list().names.is_some())
        });
        view.read_with(cx, |app, _| {
            let names = app.host_folder_list().names.as_ref().unwrap();
            assert!(names.as_ref().is_err_and(|reason| reason.contains("no folder")), "{names:?}");
        });
    }

    impl AppView {
        fn host_folder_list(&self) -> &HostFolderList {
            match self.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::AddHostFolder { folders, .. }) => folders,
                _ => panic!("Add a Folder is open"),
            }
        }
    }
}
