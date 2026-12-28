//! An agent asking for the worktree it works in to be archived
//! (`archive_worktree`, `tempest_core::archive_request`). It asks and is
//! answered through labels on its own terminal; nothing is archived while
//! that would interrupt another tab or lose changes, until it says so.

use std::collections::{BTreeMap, HashMap};

use gpui_kit::{App, Context};
use tempest_control::service::busy_doing;
use tempest_core::archive_request::{
    ArchiveAnswer, ArchiveRequest, ArchiveVerdict, BusyTab, from_label, to_label,
};
use tempest_core::time::now_ms;
use tempest_core::types::AgentKind;
use tempest_core::worktree::{Worktree, holds};
use tempest_hc::{HcTerminal, labels};

use super::core::AppCore;

impl AppCore {
    /// The agent in `terminal_id` asks for its worktree to be archived.
    /// `label` is the request as its terminal carries it.
    pub(super) fn archive_asked(&mut self, terminal_id: &str, label: &str, cx: &mut Context<Self>) {
        let Some(request) = from_label::<ArchiveRequest>(label) else {
            return;
        };
        // Every change of a terminal's labels brings all of them again.
        let seen = self.archives_asked.insert(terminal_id.to_owned(), request.id);
        if seen == Some(request.id) || request.has_lapsed(now_ms()) {
            return;
        }
        let (Some(host), Some(manager)) = (self.host.clone(), self.manager.clone()) else {
            return;
        };
        let Some(address) = self.hosted.get(terminal_id).map(|hosted| hosted.address.clone())
        else {
            return;
        };
        let worktree = self.archivable_worktree_of(terminal_id);
        let (terminal_id, label) = (terminal_id.to_owned(), label.to_owned());
        cx.spawn(async move |this, cx| {
            let looked = match worktree.clone() {
                Ok(worktree) => {
                    let host = host.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let changes =
                                manager.lock().worktree_has_uncommitted_changes(&worktree.id);
                            // Last, so that it is as fresh as can be.
                            let terminals = host.hosted().map_err(|error| {
                                format!("what its tabs are doing could not be told ({error}).")
                            })?;
                            Ok((terminals, changes))
                        })
                        .await
                }
                Err(reason) => Err(reason),
            };
            let decided = this.update(cx, |this, cx| {
                let refused = |reason| Some((ArchiveVerdict::Refused { reason }, Vec::new()));
                let (terminals, changes) = match looked {
                    Ok(looked) => looked,
                    Err(reason) => return refused(reason),
                };
                // The agent stopped waiting, and was told that nothing came of it.
                let asking =
                    terminals.get(&terminal_id).and_then(|t| t.labels.get(labels::ARCHIVE));
                if asking != Some(&label) || request.has_lapsed(now_ms()) {
                    return None;
                }
                let worktree = match this.archivable_worktree_of(&terminal_id) {
                    Ok(worktree) => worktree,
                    Err(reason) => return refused(reason),
                };
                let changes = match changes {
                    Ok(changes) => changes,
                    // Losing whatever is there was agreed to.
                    Err(_) if request.discard_changes => false,
                    Err(error) => {
                        return refused(format!(
                            "whether it has uncommitted changes could not be told ({}).",
                            error.0.trim()
                        ));
                    }
                };
                let busy = this.busy_tabs(&worktree.path, &terminal_id, &terminals, cx);
                let there = this.terminals_in(&worktree.path, &terminals);
                let there = there.into_iter().map(|(id, _, _)| id.to_owned()).collect();
                Some((ArchiveVerdict::on(&request, busy, changes), there))
            });
            let Ok(Some((verdict, there))) = decided else {
                return;
            };
            let archiving = verdict == ArchiveVerdict::Archiving;
            // Answered before anything ends, the asking terminal included.
            let answer = to_label(&ArchiveAnswer { id: request.id, verdict });
            {
                let host = host.clone();
                cx.background_executor()
                    .spawn(async move {
                        let answer = BTreeMap::from([(labels::ARCHIVE_ANSWER.to_owned(), answer)]);
                        let _ = host.client().label(&address, &answer);
                    })
                    .await;
            }
            let (true, Ok(worktree)) = (archiving, worktree) else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.show_notice(
                    format!("Archiving {}, as an agent in it asked.", worktree.label()),
                    cx,
                );
                this.archive_worktree_now(worktree, None, None, cx);
            });
            // That ends the terminals of open tabs. One whose worktree has
            // not been shown since the app started has no tab yet, and one
            // from before a rename is not found by the new path: neither is
            // to run on in a folder that is gone.
            cx.background_executor()
                .spawn(async move {
                    for id in there {
                        let _ = host.close(&id);
                    }
                })
                .await;
        })
        .detach();
    }

    /// The worktree a terminal is in, if it is one that can be archived;
    /// otherwise why not.
    fn archivable_worktree_of(&self, terminal_id: &str) -> Result<Worktree, String> {
        // By the tab first: a renamed worktree's terminals keep the label
        // with its old path.
        let by_tab = self.all_trees().into_iter().find_map(|(path, tree)| {
            let has_it = tree
                .all_panes()
                .into_iter()
                .flat_map(|pane| &pane.tabs)
                .any(|tab| tab.terminal_id.as_deref() == Some(terminal_id));
            has_it.then(|| path.to_owned())
        });
        let path = by_tab
            .or_else(|| self.hosted.get(terminal_id).map(|hosted| hosted.worktree.clone()))
            .unwrap_or_default();
        let all = || self.worktrees.values().flatten();
        let Some(worktree) = all().find(|worktree| worktree.path == path) else {
            return Err("this is not a worktree Tempest keeps on this Mac.".to_owned());
        };
        if worktree.path == worktree.repo_path {
            return Err("this is the repository's own folder, not a worktree of it.".to_owned());
        }
        let inside: Vec<&str> = all()
            .filter(|other| holds(&worktree.path, &other.path))
            .map(|other| other.name.as_str())
            .collect();
        if !inside.is_empty() {
            return Err(format!(
                "it holds other worktrees ({}). Those have to be archived first.",
                inside.join(", ")
            ));
        }
        Ok(worktree.clone())
    }

    /// The terminals on this Mac that belong to a worktree, each with its
    /// id and what its tab is called.
    fn terminals_in<'a>(
        &self,
        path: &str,
        terminals: &'a BTreeMap<String, HcTerminal>,
    ) -> Vec<(&'a str, String, &'a HcTerminal)> {
        let tabs: HashMap<&str, &str> = self
            .all_trees()
            .into_iter()
            .filter(|(worktree, _)| *worktree == path)
            .flat_map(|(_, tree)| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .filter_map(|tab| Some((tab.terminal_id.as_deref()?, tab.label.as_str())))
            .collect();
        terminals
            .iter()
            .filter(|(_, terminal)| !tempest_term::hosted::is_remote(&terminal.address))
            .filter_map(|(id, terminal)| {
                let label = |name| terminal.labels.get(name).map(String::as_str);
                let tab = tabs.get(id.as_str()).copied();
                if tab.is_none() && label(labels::WORKTREE) != Some(path) {
                    return None;
                }
                let name = tab.or(label(labels::LABEL)).filter(|name| !name.is_empty());
                let name = name.or(label(labels::KIND)).unwrap_or_default();
                Some((id.as_str(), name.to_owned(), terminal))
            })
            .collect()
    }

    /// What archiving `path` would interrupt, other than in the terminal
    /// `asking` for it: agents and commands in its tabs, scripts in its Run
    /// pane, and editors with unsaved changes.
    fn busy_tabs(
        &self,
        path: &str,
        asking: &str,
        terminals: &BTreeMap<String, HcTerminal>,
        cx: &App,
    ) -> Vec<BusyTab> {
        let mut busy: Vec<BusyTab> = self
            .terminals_in(path, terminals)
            .into_iter()
            .filter(|(id, _, _)| *id != asking)
            .filter_map(|(id, name, terminal)| {
                let kind = terminal.labels.get(labels::KIND).map(String::as_str);
                let agent = kind.and_then(AgentKind::parse).map(|_| id.to_owned());
                Some(BusyTab::new(&name, agent, busy_doing(terminal)?))
            })
            .collect();
        let scripts = self.running_scripts(path, cx);
        busy.extend(scripts.iter().map(|name| BusyTab::new(name, None, "running a script")));
        let unsaved = self.unsaved_editors_in_worktree(path, cx);
        busy.extend(unsaved.iter().map(|name| BusyTab::new(name, None, "holding unsaved changes")));
        busy
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use serde_json::json;
    use tempest_core::pane::PaneTab;
    use tempest_core::types::{PaneTabKind, ScriptOutputBehavior};
    use tempest_hc::{HcClient, HcEvent, RunParams};
    use tempest_term::hosted::SessionHost;

    use super::super::AppView;
    use super::super::test_support::{Scratch, add_second_worktree, app_on_repo, eventually, git};
    use super::*;
    use crate::host_fs::test_support::ScratchHost;
    use crate::palette::ScriptChoice;

    /// Reports a status as an agent's hooks do, then waits.
    fn agent_that_is(state: &str) -> Vec<String> {
        let script = format!("printf '\\033]7501;state={state}:app=claude\\033\\\\'; sleep 600");
        ["/bin/sh", "-c", &script].map(str::to_owned).to_vec()
    }

    /// Start a terminal of Tempest's in a worktree, and return its address.
    fn terminal(
        client: &HcClient,
        id: &str,
        kind: &str,
        worktree: &str,
        argv: Vec<String>,
    ) -> String {
        let label = format!("The {id}");
        let labels = [
            (labels::OWNER, "1"),
            (labels::TERMINAL, id),
            (labels::KIND, kind),
            (labels::WORKTREE, worktree),
            (labels::LABEL, &label),
        ];
        let labels = labels.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let started = client.run(RunParams {
            argv,
            cwd: Some(worktree.to_owned()),
            labels: labels.into(),
            cols: 80,
            rows: 24,
            ..Default::default()
        });
        started.unwrap().address
    }

    /// The app connected to a scratch herdr-core.
    fn connect(host: &ScratchHost, view: &Entity<AppView>, cx: &mut VisualTestContext) {
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
            });
        });
    }

    /// Tell the app what herdr-core has, as its first listing does.
    fn list(host: &ScratchHost, view: &Entity<AppView>, cx: &mut VisualTestContext) {
        let terminals = host.client.list(&BTreeMap::new()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_snapshot(terminals, cx));
        });
    }

    /// Ask as `archive_worktree` does: the label, and the event it raises.
    fn ask(
        host: &ScratchHost,
        address: &str,
        request: ArchiveRequest,
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) {
        let label = BTreeMap::from([(labels::ARCHIVE.to_owned(), to_label(&request))]);
        host.client.label(address, &label).unwrap();
        raise(address, request, view, cx);
    }

    fn raise(
        address: &str,
        request: ArchiveRequest,
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
    ) {
        let event = HcEvent {
            seq: 1,
            kind: "labels".to_owned(),
            terminal: Some(address.to_owned()),
            data: json!({ "labels": { labels::ARCHIVE: to_label(&request) } }),
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.apply_hosted_event(event, cx));
        });
    }

    fn answer(
        host: &ScratchHost,
        address: &str,
        request: ArchiveRequest,
        cx: &mut VisualTestContext,
    ) -> ArchiveVerdict {
        let mut found = None;
        eventually(cx, "the app answers", |_| {
            let labels = host.client.get(address).unwrap().labels;
            let answer = labels.get(labels::ARCHIVE_ANSWER);
            found = answer
                .and_then(|label| from_label::<ArchiveAnswer>(label))
                .filter(|answer| answer.id == request.id);
            found.is_some()
        });
        found.unwrap().verdict
    }

    fn listed(view: &Entity<AppView>, path: &str, cx: &mut VisualTestContext) -> bool {
        view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees.values().flatten().any(|worktree| worktree.path == path)
        })
    }

    fn live(host: &ScratchHost, address: &str) -> bool {
        host.client.get(address).is_ok_and(|terminal| terminal.is_live())
    }

    fn branch_exists(scratch: &Scratch, branch: &str) -> bool {
        std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
            .current_dir(&scratch.repo)
            .output()
            .unwrap()
            .status
            .success()
    }

    #[gpui_kit::test]
    fn an_agent_archives_its_worktree_once_what_is_in_the_way_is_confirmed(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start("archive-asked") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "done-with", &view, cx);
        connect(&host, &view, cx);
        let client = &host.client;
        // The one that asks is working itself, as it is while it asks.
        let asking = terminal(client, "asking", "claude", &worktree, agent_that_is("working"));
        let other = terminal(client, "other", "codex", &worktree, agent_that_is("working"));
        let idle = terminal(client, "idle", "claude", &worktree, agent_that_is("idle"));
        let sleep = ["/bin/sleep", "600"].map(str::to_owned).to_vec();
        let shell = terminal(client, "shell", "shell", &worktree, sleep);
        // Busy, but in another worktree.
        let elsewhere =
            terminal(client, "elsewhere", "claude", &scratch.worktree, agent_that_is("working"));
        eventually(cx, "each agent has said what it is doing", |_| {
            [&asking, &other, &idle, &elsewhere]
                .iter()
                .all(|address| client.get(address).unwrap().status.is_some())
                && client.get(&shell).unwrap().foreground.is_some_and(|it| it.name == "sleep")
        });
        list(&host, &view, cx);
        std::fs::write(Path::new(&worktree).join("notes.txt"), "not committed\n").unwrap();

        // Both are said at once, and nothing has happened.
        let first = ArchiveRequest { id: now_ms(), ..Default::default() };
        ask(&host, &asking, first, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, uncommitted_changes, .. } =
            answer(&host, &asking, first, cx)
        else {
            panic!("two tabs are busy");
        };
        assert!(uncommitted_changes);
        assert_eq!(
            busy_tabs,
            [
                BusyTab::new("The other", Some("other".to_owned()), "working"),
                BusyTab::new("The shell", None, "running sleep"),
            ]
        );
        assert!(Path::new(&worktree).exists() && live(&host, &asking) && live(&host, &other));

        // Confirming the busy tabs does not give away the changes.
        let second = ArchiveRequest { id: first.id + 1, confirm_busy: true, ..first };
        ask(&host, &asking, second, &view, cx);
        assert_eq!(
            answer(&host, &asking, second, cx),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: Vec::new(),
                more_busy_tabs: 0,
                uncommitted_changes: true
            }
        );
        assert!(Path::new(&worktree).exists());

        let third = ArchiveRequest { id: first.id + 2, discard_changes: true, ..second };
        ask(&host, &asking, third, &view, cx);
        eventually(cx, "the worktree is archived", |cx| {
            !Path::new(&worktree).exists() && !listed(&view, &worktree, cx)
        });
        // Its terminals end, though none of them had a tab yet.
        eventually(cx, "its terminals end", |_| {
            [&asking, &other, &idle, &shell].iter().all(|address| !live(&host, address))
        });
        assert!(live(&host, &elsewhere), "another worktree's go on");
        assert!(branch_exists(&scratch, "done-with"), "its branch is kept");
    }

    #[gpui_kit::test]
    fn a_running_script_and_an_unsaved_editor_are_busy_tabs(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-tabs") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "tabs", &view, cx);
        view.update_in(cx, |app, window, cx| app.select_worktree(&worktree, window, cx));
        cx.run_until_parked();
        let script = |name: &str, script: &str| ScriptChoice {
            source: "Custom",
            name: name.to_owned(),
            script: Some(script.to_owned()),
            script_path: None,
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        let running = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).running_scripts(&worktree, cx))
        };
        for choice in [script("Server", "sleep 600"), script("Build", "true")] {
            view.update_in(cx, |app, window, cx| {
                app.run_script(worktree.clone(), choice, window, cx)
            });
        }
        eventually(cx, "one script has ended and the other runs", |cx| {
            let started = view.read_with(cx, |app, cx| {
                app.core.read(cx).run_terminals().filter(|(path, _, _)| *path == worktree).count()
            });
            started == 2 && running(cx) == ["Server"]
        });

        let file = Path::new(&worktree).join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.open_file(&file, None, None, window, cx);
        });
        let mut editor = None;
        eventually(cx, "the file is open", |cx| {
            editor = view.read_with(cx, |app, cx| {
                let editors = &app.core.read(cx).editors;
                editors.values().find(|editor| !editor.read(cx).text(cx).is_empty()).cloned()
            });
            editor.is_some()
        });
        editor.unwrap().update_in(cx, |editor, window, cx| {
            editor.set_text_for_test("typed and not saved\n", window, cx);
        });

        // An agent's tab goes by the name the user sees.
        connect(&host, &view, cx);
        let asking =
            terminal(&host.client, "asking", "claude", &worktree, agent_that_is("working"));
        let helper = terminal(&host.client, "helper", "pi", &worktree, agent_that_is("blocked"));
        eventually(cx, "the helper has said it waits", |_| {
            host.client.get(&helper).unwrap().status.is_some()
        });
        list(&host, &view, cx);
        view.update_in(cx, |app, window, cx| {
            let pane = app.current_pane(cx).unwrap().id.clone();
            let mut tab = PaneTab::new(PaneTabKind::Pi, "Reviewer");
            tab.terminal_id = Some("helper".to_owned());
            app.add_tab(&pane, tab, window, cx);
        });

        let request = ArchiveRequest { id: now_ms(), discard_changes: true, ..Default::default() };
        ask(&host, &asking, request, &view, cx);
        let ArchiveVerdict::Unconfirmed { busy_tabs, uncommitted_changes, .. } =
            answer(&host, &asking, request, cx)
        else {
            panic!("three tabs are busy");
        };
        assert!(!uncommitted_changes);
        assert_eq!(
            busy_tabs,
            [
                BusyTab::new(
                    "Reviewer",
                    Some("helper".to_owned()),
                    "waiting for the user's answer"
                ),
                BusyTab::new("Server", None, "running a script"),
                BusyTab::new("notes.txt", None, "holding unsaved changes"),
            ]
        );
        assert!(Path::new(&worktree).exists());
    }

    #[gpui_kit::test]
    fn what_cannot_be_archived_or_is_no_longer_asked_for_stays(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start("archive-refused") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = add_second_worktree(&scratch, "outer", &view, cx);
        connect(&host, &view, cx);
        let start = |id: &str, folder: &str| {
            terminal(&host.client, id, "claude", folder, agent_that_is("working"))
        };
        let (own, outer) = (start("own", &scratch.worktree), start("outer", &worktree));
        list(&host, &view, cx);
        let confirmed = ArchiveRequest { id: now_ms(), confirm_busy: true, discard_changes: true };
        let why = |verdict| match verdict {
            ArchiveVerdict::Refused { reason } => reason,
            other => panic!("refused, not {other:?}"),
        };

        ask(&host, &own, confirmed, &view, cx);
        let reason = why(answer(&host, &own, confirmed, cx));
        assert!(reason.contains("repository's own folder"), "{reason}");

        // Too old: left in the label from before the app was opened.
        let old = ArchiveRequest { id: confirmed.id - 60_000, ..confirmed };
        ask(&host, &outer, old, &view, cx);
        // Taken back before the app got to it.
        let withdrawn = ArchiveRequest { id: confirmed.id + 1, ..confirmed };
        raise(&outer, withdrawn, &view, cx);
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(Path::new(&worktree).exists() && live(&host, &outer));
        assert!(!host.client.get(&outer).unwrap().labels.contains_key(labels::ARCHIVE_ANSWER));

        // Removing its folder would remove the worktree inside it.
        let inner = Path::new(&worktree).join("inner").to_string_lossy().into_owned();
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "inner", &inner]);
        view.update(cx, |app, cx| app.core.update(cx, |core, cx| core.refresh_worktrees(cx)));
        eventually(cx, "the inner worktree is listed", |cx| listed(&view, &inner, cx));
        let nested = ArchiveRequest { id: confirmed.id + 2, ..confirmed };
        ask(&host, &outer, nested, &view, cx);
        let reason = why(answer(&host, &outer, nested, cx));
        assert!(reason.contains("holds other worktrees (inner)"), "{reason}");
        assert!(Path::new(&inner).exists());
    }
}
