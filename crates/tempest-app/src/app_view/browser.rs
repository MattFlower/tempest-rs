//! Browser tabs: making their pages, keeping each tab's address and
//! label as the page moves, and sending what was picked in a page to an
//! agent.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, Window};
use tempest_control::service::{Caller, Control};
use tempest_control::types::SendMessageParams;
use tempest_core::browser::pick::{Candidate, default_target};
use tempest_core::browser::verify_download_in_root;
use tempest_core::config::{PathResolver, Paths};
use tempest_core::markdown::format_selection_prompt;
use tempest_core::pane::{EditorType, PaneNode, PaneTab, default_worktree_tab};
use tempest_core::pr;
use tempest_core::types::PaneTabKind;
use tempest_term::hosted::SessionHost;

use super::core::AppCore;
use super::{AppView, agents};
use crate::browser_view::{
    BrowserView, BrowserViewEvent, MarkdownAskDelivery, PickAgent, PickDelivery, pick_text,
};

/// How a downloaded file is opened or revealed in the file manager. Called off the main thread.
pub(crate) trait DownloadOpener: Send + Sync {
    fn open(&self, root: &Path, name: &str, reveal: bool) -> Result<(), String>;
}

/// Opens or reveals a verified regular file strictly inside its downloads folder
/// through the desktop (`open` on macOS, `xdg-open` elsewhere).
struct SystemDownloadOpener;

impl DownloadOpener for SystemDownloadOpener {
    fn open(&self, root: &Path, name: &str, reveal: bool) -> Result<(), String> {
        let verified = verify_download_in_root(root, name, &tempest_core::config::home_dir())?;
        let status = tempest_core::process::open_or_reveal(&verified, reveal)
            .map_err(|error| format!("Could not open “{name}”: {error}"))?;
        if status.success() { Ok(()) } else { Err(format!("Could not open “{name}”.")) }
    }
}

/// How a pick reaches an agent's terminal. Called off the main thread.
pub(crate) trait AgentPost: Send + Sync {
    /// Type `text` into agent `id`'s prompt and press Enter (`submit`), or
    /// paste it there without sending it. The error is for the user.
    fn post(&self, id: &str, label: &str, text: &str, submit: bool) -> Result<(), String>;

    /// Same as [`AgentPost::post`], additionally enforcing any concrete
    /// hosted identity (`worktree`, `kind`, `address`) captured on `agent`.
    fn post_agent(&self, agent: &PickAgent, text: &str, submit: bool) -> Result<(), String> {
        self.post(&agent.id, &agent.label, text, submit)
    }
}

/// Through herdr-core, as `send_agent_message` does: `terminal.send`
/// waits out what the user is typing, refuses a permission prompt, and the
/// message goes in the agent's inbox. A paste attaches and writes one
/// bracketed paste, which sends nothing.
struct HerdrPost {
    host: SessionHost,
    paths: Paths,
}

impl HerdrPost {
    fn map_error(label: &str, error: tempest_control::types::ControlError) -> String {
        match error.code.as_str() {
            "agent_needs_input" => format!(
                "{label} is waiting at a prompt, so nothing was typed into it. Answer it, then send again, or Copy."
            ),
            "agent_not_running" | "agent_not_found" => format!("{label} is no longer running."),
            "paste_unsupported" => {
                format!("{label} does not take pastes, so the pick could only be sent (Enter).")
            }
            _ => error.message,
        }
    }
}

impl AgentPost for HerdrPost {
    fn post(&self, id: &str, label: &str, text: &str, submit: bool) -> Result<(), String> {
        let mut control =
            Control::new(self.host.client().clone(), self.paths.clone(), Caller::default());
        let done = if submit {
            control
                .send(SendMessageParams {
                    target_id: id.to_owned(),
                    message: text.to_owned(),
                    no_header: true,
                    ..Default::default()
                })
                .map(drop)
        } else {
            control.paste(id, text)
        };
        done.map_err(|error| Self::map_error(label, error))
    }

    fn post_agent(&self, agent: &PickAgent, text: &str, submit: bool) -> Result<(), String> {
        let mut control =
            Control::new(self.host.client().clone(), self.paths.clone(), Caller::default());
        let done = if submit {
            control
                .send(SendMessageParams {
                    target_id: agent.id.clone(),
                    message: text.to_owned(),
                    no_header: true,
                    expected_address: agent.address.clone(),
                    expected_worktree: agent.worktree.clone(),
                    expected_kind: agent.kind.clone(),
                    expected_machine_target: agent.machine_target.clone(),
                    expected_machine_id: agent.machine_id.clone(),
                    expected_instance: agent.instance.clone(),
                    expected_created_ms: agent.created_ms,
                    ..Default::default()
                })
                .map(drop)
        } else {
            control.paste(&agent.id, text)
        };
        done.map_err(|error| Self::map_error(&agent.label, error))
    }
}

/// The agents in a worktree a pick from `browser_tab` could go to, with
/// what the default is chosen by: live agents only, and for each one on
/// screen in another pane, how far that pane is from the browser's.
pub(super) fn pick_candidates(
    tree: &PaneNode,
    browser_tab: &str,
    hosted: &HashMap<String, agents::Hosted>,
) -> Vec<(PickAgent, Candidate)> {
    let panes = tree.all_panes();
    let here = panes.iter().position(|pane| pane.tabs.iter().any(|tab| tab.id == browser_tab));
    let mut found = Vec::new();
    for (index, pane) in panes.iter().enumerate() {
        let shown = pane.selected_tab().map(|tab| tab.id.as_str());
        for tab in pane.tabs.iter().filter(|tab| tab.kind.is_agent()) {
            let Some(terminal) = tab.terminal_id.as_deref() else {
                continue;
            };
            let Some(running) = hosted.get(terminal) else {
                continue;
            };
            let beside = match here {
                Some(here) if here != index && shown == Some(tab.id.as_str()) => {
                    Some(here.abs_diff(index))
                }
                _ => None,
            };
            let mut label = tab.label.trim().to_owned();
            if label.is_empty() {
                label = running.kind.clone();
            }
            if running.state.as_deref() == Some("blocked") {
                label.push_str(" (waiting at a prompt)");
            }
            let remote = tempest_term::hosted::is_remote(&running.address);
            found.push((
                PickAgent {
                    id: terminal.to_owned(),
                    label,
                    remote,
                    worktree: Some(running.worktree.clone()),
                    kind: Some(running.kind.clone()),
                    address: Some(running.address.clone()),
                    instance: running.instance.clone(),
                    created_ms: Some(running.created_ms),
                    ..Default::default()
                },
                Candidate { id: terminal.to_owned(), beside },
            ));
        }
    }
    found
}

fn route_browser_event_to_owner(
    core: &AppCore,
    tab_id: &str,
    cx: &mut Context<AppCore>,
    action: impl FnOnce(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) {
    let target = core
        .window_owning_tab(tab_id)
        .or_else(|| core.active_or_first_window())
        .map(|w| (w.handle, w.view.clone()));
    if let Some((handle, owner_view)) = target {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = owner_view.update(cx, |app, cx| action(app, window, cx));
            });
        });
    }
}

impl AppCore {
    /// Build the [`AgentPost`] transport for sending text into a live agent's
    /// terminal: a test stand-in if configured, else `tempest-control` over herdr-core.
    pub(super) fn agent_post(&self) -> Option<Arc<dyn AgentPost>> {
        self.pick_post.clone().or_else(|| {
            let host = self.host.clone()?;
            Some(Arc::new(HerdrPost { host, paths: self.paths.clone() }) as Arc<dyn AgentPost>)
        })
    }

    /// Subscribe to a [`BrowserView`]'s events on [`AppCore`] so the subscription
    /// survives moving the tab between windows and closing the original window.
    pub(super) fn subscribe_browser(
        &mut self,
        view: &Entity<BrowserView>,
        tab_id: String,
        is_browser: bool,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe(view, move |core, view, event: &BrowserViewEvent, cx| {
            match event {
                // A viewer's tab is named after its file, not its page.
                BrowserViewEvent::Changed if is_browser => {
                    let (url, label) = {
                        let view = view.read(cx);
                        (view.persisted_url(), view.label())
                    };
                    core.browser_moved(&tab_id, url, label, cx);
                }
                BrowserViewEvent::Changed => {}
                BrowserViewEvent::Notice(text) => {
                    core.notice.set(text.clone());
                    cx.notify();
                }
                BrowserViewEvent::OpenExternally(url) => cx.open_url(url),
                BrowserViewEvent::OpenInTab(url) => {
                    let url = url.clone();
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        app.open_in_browser_tab(&url, window, cx);
                    });
                }
                BrowserViewEvent::OpenInNewTab(url) => {
                    let (tid, url) = (tab_id.clone(), url.clone());
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        app.open_url_in_pane_of(&tid, &url, window, cx);
                    });
                }
                BrowserViewEvent::OpenDownloadedFile { root, name, reveal } => {
                    core.open_downloaded_file(root.clone(), name.clone(), *reveal, cx);
                }
                BrowserViewEvent::PickOpened => core.offer_pick_agents(&tab_id, &view, cx),
                BrowserViewEvent::SendPick(delivery) => {
                    let (view, delivery) = (view.clone(), delivery.clone());
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        app.deliver_pick(view, delivery, window, cx);
                    });
                }
                BrowserViewEvent::MarkdownAskOpened => {
                    core.offer_markdown_ask_agents(&tab_id, &view, cx);
                }
                BrowserViewEvent::AskAboutMarkdown(delivery) => {
                    let (tid, view, delivery) = (tab_id.clone(), view.clone(), delivery.clone());
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        app.deliver_markdown_ask(&tid, view, delivery, window, cx);
                    });
                }
                BrowserViewEvent::EditFile(file) => {
                    let file = file.clone();
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        let kind = if app.core.read(cx).builtin_editor_is_default() {
                            EditorType::BuiltIn
                        } else {
                            EditorType::Neovim
                        };
                        app.open_file(&file, None, Some(kind), window, cx);
                    });
                }
                BrowserViewEvent::ControlStateChanged => cx.notify(),
                BrowserViewEvent::ForgetAgentLogins(wt) => {
                    let wt = wt.clone();
                    route_browser_event_to_owner(core, &tab_id, cx, move |app, window, cx| {
                        app.forget_agent_logins_for_worktree(&wt, window, cx);
                    });
                }
                BrowserViewEvent::HostLoopbackRequested { url, remote_port } => {
                    let Some((worktree, _)) = core.trees_for_tab(&tab_id) else {
                        return;
                    };
                    let Some((machine, _)) = tempest_core::hosts::parse_host_path(&worktree) else {
                        return;
                    };
                    let machine = machine.to_owned();
                    let parsed = tempest_core::port_forward::parse_loopback_url(url);
                    let existing = core
                        .port_forwards
                        .find(&worktree, *remote_port)
                        .or_else(|| core.port_forwards.find_by_local_port(&worktree, *remote_port))
                        .filter(|f| {
                            matches!(f.state, tempest_core::port_forward::ForwardState::Active)
                        })
                        .cloned();
                    if let Some(fwd) = existing {
                        let rewritten = parsed
                            .map(|p| p.rewrite_for_forward(fwd.local_port, fwd.ipv6_bound))
                            .unwrap_or_else(|| fwd.local_url());
                        core.port_forwards.attach_tab(&fwd.id, &tab_id, std::time::Instant::now());
                        let badge = super::port_forwards::forward_badge_of(&fwd);
                        let target_view = view.clone();
                        let tab_owned = tab_id.clone();
                        let worktree_owned = worktree.clone();
                        core.sync_worktree_browser_forwards(&worktree_owned, cx);
                        route_browser_event_to_owner(core, &tab_owned, cx, move |_, window, cx| {
                            target_view.update(cx, |v, cx| {
                                v.clear_forward_offer(cx);
                                v.set_forward_badge(Some(badge), cx);
                                v.navigate_direct(&rewritten, window, cx);
                            });
                        });
                    } else {
                        let url_owned = url.clone();
                        let port = *remote_port;
                        let target_view = view.clone();
                        cx.defer(move |cx| {
                            target_view.update(cx, |v, cx| {
                                v.show_forward_offer(machine, port, url_owned, cx);
                            });
                        });
                    }
                }
                BrowserViewEvent::AcceptForwardOffer { url, remote_port } => {
                    let Some((worktree, _)) = core.trees_for_tab(&tab_id) else {
                        return;
                    };
                    let url_owned = url.clone();
                    let port = *remote_port;
                    let target_view = view.clone();
                    let tab_owned = tab_id.clone();
                    let rx = core.ensure_port_forward(
                        &worktree,
                        port,
                        tempest_core::port_forward::ForwardInitiator::User,
                        false,
                        Some(&tab_id),
                        cx,
                    );
                    cx.spawn(async move |this, cx| {
                        let outcome = rx.await;
                        let _ = this.update(cx, |core, cx| match outcome {
                            Ok(Ok((fwd, reused))) => {
                                let rewritten =
                                    tempest_core::port_forward::parse_loopback_url(&url_owned)
                                        .map(|p| {
                                            p.rewrite_for_forward(fwd.local_port, fwd.ipv6_bound)
                                        })
                                        .unwrap_or_else(|| fwd.local_url());
                                if fwd.is_remapped() {
                                    core.notice.set(
                                        tempest_core::port_forward::describe_forward_action(
                                            &fwd.machine,
                                            fwd.remote_port,
                                            fwd.local_port,
                                            &fwd.local_url(),
                                            reused,
                                        ),
                                    );
                                }
                                let badge = super::port_forwards::forward_badge_of(&fwd);
                                let view_for_nav = target_view.clone();
                                route_browser_event_to_owner(
                                    core,
                                    &tab_owned,
                                    cx,
                                    move |_, window, cx| {
                                        view_for_nav.update(cx, |v, cx| {
                                            v.clear_forward_offer(cx);
                                            v.set_forward_badge(Some(badge), cx);
                                            v.navigate_direct(&rewritten, window, cx);
                                        });
                                    },
                                );
                                cx.notify();
                            }
                            Ok(Err(err)) => {
                                let msg = err.to_string();
                                let view_for_err = target_view.clone();
                                cx.defer(move |cx| {
                                    view_for_err
                                        .update(cx, |v, cx| v.set_forward_offer_failed(msg, cx));
                                });
                            }
                            Err(_) => {
                                let view_for_err = target_view.clone();
                                cx.defer(move |cx| {
                                    view_for_err.update(cx, |v, cx| {
                                        v.set_forward_offer_failed(
                                            "Port forward was cancelled.".to_owned(),
                                            cx,
                                        );
                                    });
                                });
                            }
                        });
                    })
                    .detach();
                }
                BrowserViewEvent::StopForward(forward_id) => {
                    core.stop_port_forward(forward_id, cx);
                }
                BrowserViewEvent::NavigatedAwayFromForward => {
                    core.port_forwards.detach_tab(&tab_id, std::time::Instant::now());
                }
            }
        })
        .detach();
    }

    /// Open a downloaded file (or reveal it in Finder) off the main thread,
    /// validating that `name` stays a regular file strictly inside `root`.
    fn open_downloaded_file(
        &mut self,
        root: PathBuf,
        name: String,
        reveal: bool,
        cx: &mut Context<Self>,
    ) {
        let opener: Arc<dyn DownloadOpener> =
            self.download_opener.clone().unwrap_or_else(|| Arc::new(SystemDownloadOpener));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { opener.open(&root, &name, reveal) })
                .await;
            if let Err(why) = result {
                let _ = this.update(cx, |this, cx| {
                    this.notice.set(why);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Find the worktree and all pane trees (primary + any detached windows)
    /// associated with `tab_id`.
    fn trees_for_tab(&self, tab_id: &str) -> Option<(String, Vec<&PaneNode>)> {
        let worktree = self
            .trees
            .iter()
            .find_map(|(wt, tree)| {
                tree.all_panes()
                    .iter()
                    .any(|p| p.tabs.iter().any(|t| t.id == tab_id))
                    .then(|| wt.clone())
            })
            .or_else(|| {
                self.windows.iter().find_map(|w| {
                    let tree = w.detached_tree.as_ref()?;
                    tree.all_panes()
                        .iter()
                        .any(|p| p.tabs.iter().any(|t| t.id == tab_id))
                        .then(|| w.worktree.clone())
                        .flatten()
                })
            })?;
        let mut trees: Vec<&PaneNode> = Vec::new();
        if let Some(primary) = self.trees.get(&worktree) {
            trees.push(primary);
        }
        for w in &self.windows {
            if w.worktree.as_deref() == Some(worktree.as_str())
                && let Some(tree) = w.detached_tree.as_ref()
            {
                trees.push(tree);
            }
        }
        Some((worktree, trees))
    }

    /// Find the live agents in the worktree holding `tab_id`, plus the
    /// default target (nearest visible beside it, else `last`, else first).
    fn resolve_pick_agents(
        &self,
        tab_id: &str,
        last: Option<&str>,
    ) -> (Vec<PickAgent>, Option<String>) {
        let Some((_, trees)) = self.trees_for_tab(tab_id) else {
            return (Vec::new(), None);
        };
        let mut found = Vec::new();
        for tree in trees {
            found.extend(pick_candidates(tree, tab_id, &self.hosted));
        }
        let candidates: Vec<Candidate> = found.iter().map(|(_, c)| c.clone()).collect();
        let default = default_target(&candidates, last).map(str::to_owned);
        let agents = found.into_iter().map(|(agent, _)| agent).collect();
        (agents, default)
    }

    /// Tell a browser's Send bar which agents its pick may go to.
    fn offer_pick_agents(
        &mut self,
        tab_id: &str,
        view: &Entity<BrowserView>,
        cx: &mut Context<Self>,
    ) {
        let last = view.read(cx).last_pick_target().map(str::to_owned);
        let (agents, default) = self.resolve_pick_agents(tab_id, last.as_deref());
        view.update(cx, |view, cx| view.set_pick_agents(agents, default, cx));
    }

    /// Tell a markdown viewer's Ask bar which agents a selected passage may
    /// go to. Includes live in-process local agent tabs when running without
    /// herdr-core, and prefers a live Claude tab when no agent is visibly
    /// beside the viewer and no prior target was chosen.
    fn offer_markdown_ask_agents(
        &mut self,
        tab_id: &str,
        view: &Entity<BrowserView>,
        cx: &mut Context<Self>,
    ) {
        let last = view.read(cx).last_pick_target().map(str::to_owned);
        let located = self.trees_for_tab(tab_id);
        let mut found = Vec::new();
        if let Some((_, trees)) = &located {
            for tree in trees {
                found.extend(pick_candidates(tree, tab_id, &self.hosted));
            }
        }
        // When running without herdr-core (TEMPEST_NO_DAEMON=1), also detect
        // live local agent tabs so Ask does not spawn a duplicate Claude.
        if self.host.is_none()
            && let Some((worktree_path, trees)) = &located
        {
            let known: HashSet<String> = found.iter().map(|(a, _)| a.id.clone()).collect();
            for tree in trees {
                let panes = tree.all_panes();
                let here =
                    panes.iter().position(|pane| pane.tabs.iter().any(|tab| tab.id == tab_id));
                for (index, pane) in panes.iter().enumerate() {
                    let shown = pane.selected_tab().map(|tab| tab.id.as_str());
                    for tab in pane.tabs.iter().filter(|tab| tab.kind.is_agent()) {
                        let Some(terminal) = tab.terminal_id.as_deref() else {
                            continue;
                        };
                        if known.contains(terminal) {
                            continue;
                        }
                        let alive = self
                            .terminals
                            .get(&(worktree_path.clone(), terminal.to_owned()))
                            .is_some_and(|tv| tv.read(cx).exit_code().is_none());
                        if !alive {
                            continue;
                        }
                        let beside = match here {
                            Some(here) if here != index && shown == Some(tab.id.as_str()) => {
                                Some(here.abs_diff(index))
                            }
                            _ => None,
                        };
                        let mut label = tab.label.trim().to_owned();
                        if label.is_empty() {
                            label = format!("{:?}", tab.kind);
                        }
                        found.push((
                            PickAgent {
                                id: terminal.to_owned(),
                                label,
                                remote: false,
                                worktree: Some(worktree_path.clone()),
                                ..Default::default()
                            },
                            Candidate { id: terminal.to_owned(), beside },
                        ));
                    }
                }
            }
        }
        let candidates: Vec<Candidate> = found.iter().map(|(_, c)| c.clone()).collect();
        let beside_or_last = candidates.iter().any(|c| c.beside.is_some())
            || last.as_deref().is_some_and(|l| candidates.iter().any(|c| c.id == l));
        let default = if beside_or_last {
            default_target(&candidates, last.as_deref()).map(str::to_owned)
        } else {
            // Prefer a live Claude tab as initial default (matching tempest2)
            // when no agent is visibly beside the viewer.
            let first_claude = located.as_ref().and_then(|(_, trees)| {
                trees
                    .iter()
                    .flat_map(|tree| tree.all_panes())
                    .flat_map(|pane| pane.tabs.iter())
                    .filter(|tab| tab.kind == PaneTabKind::Claude)
                    .filter_map(|tab| tab.terminal_id.as_deref())
                    .find(|id| candidates.iter().any(|c| c.id == *id))
                    .map(str::to_owned)
            });
            first_claude.or_else(|| default_target(&candidates, None).map(str::to_owned))
        };
        let agents = found.into_iter().map(|(agent, _)| agent).collect();
        view.update(cx, |view, cx| view.set_markdown_ask_agents(agents, default, cx));
    }

    /// A page went somewhere: its tab remembers where, and is named after it.
    fn browser_moved(&mut self, tab_id: &str, url: String, label: String, cx: &mut Context<Self>) {
        if let Some((path, pane_id)) = self.trees.iter().find_map(|(path, tree)| {
            let pane = tree.all_panes().into_iter().find(|pane| {
                pane.tabs.iter().any(|tab| {
                    tab.id == tab_id
                        && (tab.browser_url.as_deref() != Some(&url) || tab.label != label)
                })
            })?;
            Some((path.clone(), pane.id.clone()))
        }) && let Some(tree) = self.trees.get(&path)
        {
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.browser_url = Some(url.clone());
                    tab.label = label.clone();
                }
                pane
            });
            self.trees.insert(path.clone(), tree);
            self.save_tree(&path, cx);
            cx.notify();
            return;
        }
        // Check detached windows too.
        let mut updated = false;
        for record in &mut self.windows {
            let Some(tree) = record.detached_tree.as_ref() else {
                continue;
            };
            let Some(pane_id) = tree.all_panes().into_iter().find_map(|pane| {
                pane.tabs
                    .iter()
                    .any(|tab| {
                        tab.id == tab_id
                            && (tab.browser_url.as_deref() != Some(&url) || tab.label != label)
                    })
                    .then(|| pane.id.clone())
            }) else {
                continue;
            };
            let next = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.browser_url = Some(url.clone());
                    tab.label = label.clone();
                }
                pane
            });
            record.detached_tree = Some(next);
            updated = true;
            break;
        }
        if updated {
            self.save_windows_state(cx);
            cx.notify();
        }
    }

    /// Record positive GUI-launch provenance (`gui_launched_terminal = true`) on
    /// the local tab whose terminal Tempest GUI just launched, persisting it to
    /// `session-state.json` so legitimate GUI launches keep trusted authority
    /// across restarts while legacy (`None`) and adopted tabs fail closed.
    pub(super) fn mark_tab_gui_launched(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(tree) = self.trees.get(worktree_path).cloned()
            && let Some(pane_id) = tree.all_panes().into_iter().find_map(|pane| {
                pane.tabs
                    .iter()
                    .find(|t| {
                        t.terminal_id.as_deref() == Some(terminal_id) && !t.gui_launched_terminal
                    })
                    .map(|_| pane.id.clone())
            })
        {
            let updated = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                for tab in &mut pane.tabs {
                    if tab.terminal_id.as_deref() == Some(terminal_id) {
                        tab.gui_launched_terminal = true;
                    }
                }
                pane
            });
            self.trees.insert(worktree_path.to_owned(), updated);
            self.save_tree(worktree_path, cx);
            return;
        }
        for record in &mut self.windows {
            if record.worktree.as_deref() != Some(worktree_path) {
                continue;
            }
            let Some(tree) = record.detached_tree.as_ref() else {
                continue;
            };
            let Some(pane_id) = tree.all_panes().into_iter().find_map(|pane| {
                pane.tabs
                    .iter()
                    .find(|t| {
                        t.terminal_id.as_deref() == Some(terminal_id) && !t.gui_launched_terminal
                    })
                    .map(|_| pane.id.clone())
            }) else {
                continue;
            };
            let updated = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                for tab in &mut pane.tabs {
                    if tab.terminal_id.as_deref() == Some(terminal_id) {
                        tab.gui_launched_terminal = true;
                    }
                }
                pane
            });
            record.detached_tree = Some(updated);
            self.save_windows_state(cx);
            break;
        }
    }

    /// Seed trusted `(terminal_id -> worktree)` bindings strictly from Tempest's
    /// own persisted `session-state.json` pane trees, requiring explicit positive
    /// GUI-launch provenance (`gui_launched_terminal == Some(true)`). Legacy
    /// session records without provenance (`None`) and adopted stray tabs fail
    /// closed and never receive trusted browser authority.
    pub(super) fn seed_trusted_terminal_worktrees_from_session(
        &mut self,
        session: &tempest_core::session_state::SessionStateStore,
    ) {
        for (wt, state) in session.all_pane_states() {
            if tempest_core::hosts::is_host_path(wt) {
                continue;
            }
            for tab in state.tabs() {
                if tab.gui_launched_terminal != Some(true) {
                    continue;
                }
                if let Some(tid) = tab.terminal_id.as_deref() {
                    self.trusted_terminal_worktrees
                        .entry(tid.to_owned())
                        .or_insert_with(|| wt.to_owned());
                }
            }
        }
        for saved_win in session.windows() {
            let (Some(wt), Some(state)) =
                (saved_win.worktree_path.as_deref(), saved_win.pane_tree.as_ref())
            else {
                continue;
            };
            if tempest_core::hosts::is_host_path(wt) {
                continue;
            }
            for tab in state.tabs() {
                if tab.gui_launched_terminal != Some(true) {
                    continue;
                }
                if let Some(tid) = tab.terminal_id.as_deref() {
                    self.trusted_terminal_worktrees
                        .entry(tid.to_owned())
                        .or_insert_with(|| wt.to_owned());
                }
            }
        }
    }

    /// Mint (or reuse for the same live terminal) a random 256-bit capability token
    /// (`TEMPEST_BROWSER_TOKEN`) bound to one local terminal and worktree, stored
    /// strictly in memory on `AppCore`. Also pins the terminal's trusted worktree.
    pub(super) fn mint_browser_token(
        &mut self,
        worktree: String,
        terminal_id: String,
        kind: &str,
        tab_label: String,
    ) -> String {
        self.trusted_terminal_worktrees
            .entry(terminal_id.clone())
            .or_insert_with(|| worktree.clone());
        if let Some((existing_token, _)) = self
            .browser_tokens
            .iter()
            .find(|(_, g)| g.terminal_id == terminal_id && g.worktree == worktree)
        {
            return existing_token.clone();
        }
        self.browser_tokens.retain(|_, g| g.terminal_id != terminal_id);
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let is_agent = matches!(kind, "claude" | "codex" | "pi" | "antigravity" | "vibe");
        let agent_label =
            if !tab_label.trim().is_empty() { tab_label } else { default_agent_label(Some(kind)) };
        self.browser_tokens.insert(
            token.clone(),
            BrowserTokenGrant {
                worktree,
                terminal_id: terminal_id.clone(),
                agent_id: is_agent.then_some(terminal_id),
                agent_label,
            },
        );
        token
    }

    /// Revoke all browser capability tokens and trusted worktree pins for a closed
    /// or finished terminal so surviving child processes lose browser access.
    pub(super) fn revoke_terminal_browser_grant(&mut self, terminal_id: &str) {
        self.browser_tokens.retain(|_, grant| grant.terminal_id != terminal_id);
        self.remote_browser_grants.retain(|_, grant| grant.terminal_id != terminal_id);
        self.trusted_terminal_worktrees.remove(terminal_id);
    }

    /// Canonicalize known local worktree paths off the main thread so
    /// `browser.sock` caller matching and editor worktree-guard matching never
    /// block the GUI thread.
    pub(super) fn refresh_worktree_canon_cache(&mut self, cx: &mut Context<Self>) {
        self.sync_known_worktree_guards();
        let local_paths: Vec<String> = self
            .trees
            .keys()
            .map(String::as_str)
            .chain(self.worktrees.values().flatten().map(|w| w.path.as_str()))
            .chain(
                self.fan_out_runs
                    .iter()
                    .flat_map(|run| run.contestants.iter().map(|c| c.worktree_path.as_str())),
            )
            .chain(self.keep_deleting_worktrees.iter().map(String::as_str))
            .filter(|p| !tempest_core::hosts::is_host_path(p))
            .filter(|p| !self.worktree_canon_cache.contains_key(*p))
            .map(str::to_owned)
            .collect();
        if local_paths.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let resolved: Vec<(String, PathBuf)> = cx
                .background_executor()
                .spawn(async move {
                    local_paths
                        .into_iter()
                        .filter_map(|p| std::fs::canonicalize(&p).ok().map(|c| (p, c)))
                        .collect()
                })
                .await;
            let _ = this.update(cx, |core, _| {
                let mut reg =
                    core.worktree_guard_registry.lock().unwrap_or_else(|e| e.into_inner());
                for (raw, canon) in resolved {
                    reg.insert_canon_root(raw.clone(), canon.clone());
                    core.worktree_canon_cache.insert(raw, canon);
                }
            });
        })
        .detach();
    }

    fn resolve_browser_caller(
        &self,
        caller: &tempest_core::browser::protocol::BrowserCaller,
        caller_canon_path: Option<&Path>,
        peer_ancestry: &[u32],
        remote_identity: Option<&crate::browser_server::RemoteBrowserCaller>,
    ) -> Result<ResolvedBrowserCaller, tempest_core::browser::protocol::BrowserError> {
        use tempest_core::browser::protocol::BrowserError;

        if let Some(remote) = remote_identity {
            let Some(hosted) = self.hosted.get(&remote.terminal_id) else {
                return Err(BrowserError::forbidden(
                    "unauthorized",
                    "Remote terminal is no longer live.",
                ));
            };
            if !tempest_term::hosted::is_remote(&hosted.address)
                || hosted.address.split('/').next() != Some(remote.machine.as_str())
                || hosted.worktree != remote.worktree
                || self.host_folders.find(&remote.worktree).is_none()
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Remote terminal is not bound to this host worktree.",
                ));
            }
            if let Some(claimed_id) = caller.agent_id.as_deref().or(caller.terminal_id.as_deref())
                && claimed_id != remote.terminal_id
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Caller agent ID does not match the remote terminal.",
                ));
            }
            if let Some(claimed_wt) = caller.worktree_path.as_deref()
                && claimed_wt != remote.worktree
                && tempest_core::hosts::parse_host_path(&remote.worktree).map(|(_, path)| path)
                    != Some(claimed_wt)
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Agents may only access browser tabs in their own worktree.",
                ));
            }
            return Ok(ResolvedBrowserCaller {
                worktree: remote.worktree.clone(),
                machine: Some(remote.machine.clone()),
                agent_id: remote.agent_id.clone(),
                terminal_id: Some(remote.terminal_id.clone()),
                agent_label: remote.agent_label.clone(),
            });
        }

        if !peer_ancestry.is_empty()
            && let Some((tid, hosted)) = self.hosted.iter().find(|(_, h)| {
                !tempest_term::hosted::is_remote(&h.address)
                    && h.pid.is_some_and(|pid| peer_ancestry.contains(&pid))
            })
        {
            let Some(pinned_wt) = self.trusted_terminal_worktrees.get(tid) else {
                return Err(BrowserError::forbidden(
                    "unauthorized",
                    "Terminal has no trusted local worktree binding.",
                ));
            };
            if !self.worktree_matches(&hosted.worktree, pinned_wt, None) {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Terminal worktree label changed after launch; refusing browser access.",
                ));
            }
            if tempest_core::hosts::is_host_path(pinned_wt) {
                return Err(BrowserError::new(
                    400,
                    "unsupported_on_host",
                    "Browser driving is not supported for SSH host agents yet.",
                ));
            }
            if let Some(tok) = caller.auth_token.as_deref()
                && let Some(grant) = self.browser_tokens.get(tok)
                && !self.worktree_matches(&grant.worktree, pinned_wt, None)
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Browser capability token does not match the calling terminal's worktree.",
                ));
            }
            if let Some(claimed_id) = caller.agent_id.as_deref().or(caller.terminal_id.as_deref())
                && claimed_id != tid
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Caller agent ID does not match the socket peer's owning terminal.",
                ));
            }
            if let Some(claimed_wt) = caller.worktree_path.as_deref()
                && !self.worktree_matches(claimed_wt, pinned_wt, caller_canon_path)
            {
                return Err(BrowserError::forbidden(
                    "cross_worktree_forbidden",
                    "Agents may only access browser tabs in their own worktree.",
                ));
            }
            let tab_label = self.tab_label_for_terminal(tid);
            let agent_label = tab_label
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| default_agent_label(Some(&hosted.kind)));
            let is_agent =
                matches!(hosted.kind.as_str(), "claude" | "codex" | "pi" | "antigravity" | "vibe");
            return Ok(ResolvedBrowserCaller {
                worktree: pinned_wt.clone(),
                machine: None,
                agent_id: is_agent.then(|| tid.clone()),
                terminal_id: Some(tid.clone()),
                agent_label,
            });
        }

        if let Some(token) = caller.auth_token.as_deref().filter(|t| !t.is_empty()) {
            if let Some(grant) = self.browser_tokens.get(token) {
                if let Some(pinned_wt) = self.trusted_terminal_worktrees.get(&grant.terminal_id)
                    && !self.worktree_matches(&grant.worktree, pinned_wt, None)
                {
                    return Err(BrowserError::forbidden(
                        "cross_worktree_forbidden",
                        "Browser capability token does not match the terminal's pinned worktree.",
                    ));
                }
                if tempest_core::hosts::is_host_path(&grant.worktree) {
                    return Err(BrowserError::new(
                        400,
                        "unsupported_on_host",
                        "Browser driving is not supported for SSH host agents yet.",
                    ));
                }
                if let Some(claimed_id) =
                    caller.agent_id.as_deref().or(caller.terminal_id.as_deref())
                    && claimed_id != grant.terminal_id
                {
                    return Err(BrowserError::forbidden(
                        "cross_worktree_forbidden",
                        "Caller agent ID does not match the presented browser capability token.",
                    ));
                }
                if let Some(claimed_wt) = caller.worktree_path.as_deref()
                    && !self.worktree_matches(claimed_wt, &grant.worktree, caller_canon_path)
                {
                    return Err(BrowserError::forbidden(
                        "cross_worktree_forbidden",
                        "Agents may only access browser tabs in their own worktree.",
                    ));
                }
                return Ok(ResolvedBrowserCaller {
                    worktree: grant.worktree.clone(),
                    machine: None,
                    agent_id: grant.agent_id.clone(),
                    terminal_id: Some(grant.terminal_id.clone()),
                    agent_label: grant.agent_label.clone(),
                });
            }

            if !caller.via_mcp
                && let Some(cli_secret) = self.browser_cli_token.as_deref()
                && constant_time_eq(token.as_bytes(), cli_secret.as_bytes())
            {
                let candidate = caller.worktree_path.as_deref().or(caller.cwd.as_deref());
                if let Some(raw) = candidate {
                    if tempest_core::hosts::is_host_path(raw) {
                        return Err(BrowserError::new(
                            400,
                            "unsupported_on_host",
                            "Browser driving is not supported for SSH host worktrees yet.",
                        ));
                    }
                    if let Some(worktree) = self.match_local_worktree(raw, caller_canon_path) {
                        return Ok(ResolvedBrowserCaller {
                            worktree,
                            machine: None,
                            agent_id: None,
                            terminal_id: None,
                            agent_label: default_agent_label(caller.agent_kind.as_deref()),
                        });
                    }
                }
                return Err(BrowserError::forbidden(
                    "worktree_not_found",
                    "Could not match CLI caller to an open local Tempest worktree.",
                ));
            }
        }

        Err(BrowserError::forbidden(
            "unauthorized",
            "Browser control requires an authenticated Tempest terminal capability token (run inside a Tempest terminal or set TEMPEST_BROWSER_TOKEN).",
        ))
    }

    pub(super) fn tab_label_for_terminal(&self, terminal_id: &str) -> Option<String> {
        self.trees
            .values()
            .chain(self.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
            .find_map(|tree| {
                tree.all_panes().into_iter().find_map(|pane| {
                    pane.tabs
                        .iter()
                        .find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))
                        .map(|tab| tab.label.clone())
                })
            })
    }

    fn worktree_matches(&self, candidate: &str, worktree: &str, canon: Option<&Path>) -> bool {
        if normalize_lexical(candidate) == normalize_lexical(worktree) {
            return true;
        }
        if let (Some(c), Some(w_canon)) = (canon, self.worktree_canon_cache.get(worktree)) {
            return c == w_canon;
        }
        false
    }

    fn match_local_worktree(&self, candidate: &str, cand_canon: Option<&Path>) -> Option<String> {
        let cand_norm = normalize_lexical(candidate);
        let cand_path = Path::new(&cand_norm);
        let mut known: Vec<&str> = self
            .trees
            .keys()
            .map(String::as_str)
            .chain(self.worktrees.values().flatten().map(|w| w.path.as_str()))
            .filter(|p| !tempest_core::hosts::is_host_path(p))
            .collect();
        known.sort_by_key(|p| std::cmp::Reverse(p.len()));
        known.dedup();
        for wt in known {
            let wt_norm = normalize_lexical(wt);
            let wt_path = Path::new(&wt_norm);
            if cand_path == wt_path || cand_path.starts_with(wt_path) {
                return Some(wt.to_owned());
            }
            if let (Some(c), Some(w_canon)) = (cand_canon, self.worktree_canon_cache.get(wt))
                && (c == w_canon || c.starts_with(w_canon))
            {
                return Some(wt.to_owned());
            }
        }
        None
    }

    fn authorize_agent_tab(
        &self,
        caller_worktree: &str,
        tab_id: &str,
        cx: &gpui_kit::App,
    ) -> Result<Entity<BrowserView>, tempest_core::browser::protocol::BrowserError> {
        use tempest_core::browser::protocol::BrowserError;

        let owner_worktree = self
            .trees
            .iter()
            .find_map(|(wt, tree)| {
                tree.all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .any(|t| t.id == tab_id && t.kind == PaneTabKind::Browser)
                    .then_some(wt.as_str())
            })
            .or_else(|| {
                self.windows.iter().find_map(|w| {
                    let wt = w.worktree.as_deref()?;
                    let tree = w.detached_tree.as_ref()?;
                    tree.all_panes()
                        .into_iter()
                        .flat_map(|p| p.tabs.iter())
                        .any(|t| t.id == tab_id && t.kind == PaneTabKind::Browser)
                        .then_some(wt)
                })
            });
        let Some(owner_worktree) = owner_worktree else {
            return Err(BrowserError::not_found(
                "tab_not_found",
                format!("No browser tab with id '{tab_id}'."),
            ));
        };
        if owner_worktree != caller_worktree {
            return Err(BrowserError::forbidden(
                "cross_worktree_forbidden",
                "Agents may only access browser tabs in their own worktree.",
            ));
        }
        let Some(view) = self.browsers.get(tab_id).cloned() else {
            return Err(BrowserError::forbidden(
                "tab_not_authorized",
                "This tab is owned by the user and is not authorized for agent access.",
            ));
        };
        view.read(cx).control_state().check_agent_access(caller_worktree).map_err(|denied| {
            BrowserError::new(denied.status(), denied.code(), denied.message())
        })?;
        Ok(view)
    }
}

impl AppView {
    /// Open `url` in the desktop's default browser when embedded browser panes
    /// are unavailable on this platform (live Linux builds). Returns `true` if
    /// handled externally so callers skip opening an empty stub browser tab.
    fn open_external_when_browser_unavailable(
        &mut self,
        url: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if cfg!(target_os = "macos") || !self.core.read(cx).live {
            return false;
        }
        let trimmed = url.trim();
        if trimmed.is_empty() {
            self.core.update(cx, |core, cx| {
                core.notice.set(
                    "The built-in browser pane is not available on Linux yet; links open in your default browser."
                        .to_owned(),
                );
                cx.notify();
            });
            return true;
        }
        // Pass the full URL (including any `file://...?query#fragment`) directly
        // to the desktop opener so queries and fragments are preserved.
        cx.open_url(trimmed);
        true
    }

    /// Open a checked-out HTML file from `worktree` in the desktop's default
    /// browser, verifying canonical containment and that the working-copy file
    /// still matches `head_oid` byte-for-byte before launching.
    pub(super) fn open_external_html_from_worktree(
        &mut self,
        worktree: String,
        rel_path: String,
        head_oid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tools = self.core.read(cx).pr_tools();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let root = std::fs::canonicalize(&worktree)
                        .map_err(|err| format!("Could not resolve worktree {worktree}: {err}"))?;
                    let target = std::fs::canonicalize(root.join(&rel_path))
                        .map_err(|err| format!("Could not find {rel_path} in worktree: {err}"))?;
                    if !target.starts_with(&root) || !target.is_file() {
                        return Err(format!(
                            "Refusing to open {rel_path}: outside worktree or not a regular file."
                        ));
                    }
                    pr::review::verify_worktree_file_matches_commit(
                        &tools, &root, &head_oid, &rel_path,
                    )?;
                    let status = tempest_core::process::open_or_reveal(&target, false)
                        .map_err(|err| format!("Could not open {rel_path} in browser: {err}"))?;
                    if !status.success() {
                        return Err(format!(
                            "Could not open {rel_path} in browser (exit {status})."
                        ));
                    }
                    Ok(())
                })
                .await;
            if let Err(msg) = outcome {
                let _ = this.update(cx, |this, cx| {
                    this.core.update(cx, |core, cx| {
                        core.notice.set(msg);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    /// Open an address in a new browser tab of the pane in front. An
    /// empty address opens a tab waiting for one.
    pub(super) fn open_in_browser_tab(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_external_when_browser_unavailable(url, cx) {
            return;
        }
        let Some(pane_id) = self.current_pane(cx).map(|pane| pane.id.clone()) else {
            // No worktree to put a tab in: the default browser will do.
            if !url.is_empty() {
                cx.open_url(url);
            }
            return;
        };
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Browser");
        tab.browser_url = Some(url.to_owned());
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Prefer a visible sibling pane beside `source_tab_id` (so the source tab
    /// stays visible in a split layout), falling back to `source_tab_id`'s own
    /// pane or the currently focused pane. When a pane is maximized, returns
    /// that maximized pane so the newly opened tab is visible on screen.
    pub(super) fn preferred_pane_beside_tab(
        &self,
        source_tab_id: Option<&str>,
        cx: &gpui_kit::App,
    ) -> Option<String> {
        self.current_tree(cx)
            .and_then(|(path, tree)| {
                if let Some(maximized) =
                    self.maximized_panes.get(path).filter(|id| tree.find_pane(id).is_some())
                {
                    return Some(maximized.clone());
                }
                let panes = tree.all_panes();
                if let Some(tab_id) = source_tab_id {
                    let beside = panes
                        .iter()
                        .find(|pane| !pane.tabs.iter().any(|tab| tab.id == tab_id))
                        .map(|pane| pane.id.clone());
                    let same = panes
                        .iter()
                        .find(|pane| pane.tabs.iter().any(|tab| tab.id == tab_id))
                        .map(|pane| pane.id.clone());
                    beside.or(same)
                } else {
                    None
                }
            })
            .or_else(|| self.current_pane(cx).map(|pane| pane.id.clone()))
    }

    /// Open an address clicked in a terminal in a new browser tab. When
    /// the window has another visible pane beside the terminal's own, open
    /// the tab there so the terminal stays visible; otherwise open it in
    /// front in the terminal's pane.
    pub(super) fn open_url_from_terminal(
        &mut self,
        terminal_tab_id: Option<&str>,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_external_when_browser_unavailable(url, cx) {
            return;
        }
        if let Some(path) = self.selected.clone() {
            // Clicking a link in the Run pane while the Git/jj view covers
            // the panes brings the panes back so the new tab is visible.
            self.vcs_mode.remove(&path);
        }
        let Some(pane_id) = self.preferred_pane_beside_tab(terminal_tab_id, cx) else {
            if !url.is_empty() {
                cx.open_url(url);
            }
            return;
        };
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Browser");
        tab.browser_url = Some(url.to_owned());
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Open an address in a new browser tab beside `tab_id` (in its pane,
    /// falling back to the pane in front).
    fn open_url_in_pane_of(
        &mut self,
        tab_id: &str,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_external_when_browser_unavailable(url, cx) {
            return;
        }
        let pane_id = self
            .current_tree(cx)
            .and_then(|(_, tree)| {
                tree.all_panes()
                    .into_iter()
                    .find(|pane| pane.tabs.iter().any(|tab| tab.id == tab_id))
                    .map(|pane| pane.id.clone())
            })
            .or_else(|| self.current_pane(cx).map(|pane| pane.id.clone()));
        let Some(pane_id) = pane_id else {
            if !url.is_empty() {
                cx.open_url(url);
            }
            return;
        };
        let mut tab = PaneTab::new(PaneTabKind::Browser, "Browser");
        tab.browser_url = Some(url.to_owned());
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// Show the selected worktree's repository on GitHub.
    pub(super) fn open_repo_in_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (repo_path, tools, place) = {
            let core = self.core.read(cx);
            let repo_path = self.selected.as_deref().and_then(|path| {
                let worktree =
                    core.worktrees.values().flatten().find(|worktree| worktree.path == path)?;
                Some(PathBuf::from(&worktree.repo_path))
            });
            // A folder on a host: its remote is read there.
            let place =
                self.selected_host().and(self.selected.as_deref()).map(|path| core.pr_place(path));
            (repo_path, pr::Tools::new(&core.config, &PathResolver::default()), place)
        };
        if repo_path.is_none() && place.is_none() {
            return;
        }
        let no_remote = || "This repository has no GitHub remote.".to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let slug = cx
                .background_executor()
                .spawn(async move {
                    match (place, repo_path) {
                        (Some(place), _) => match place? {
                            super::pr::PrPlace::Host { runner, folder } => {
                                pr::host::origin_slug(&runner, &folder)
                            }
                            super::pr::PrPlace::Here => Err(no_remote()),
                        },
                        (None, Some(repo_path)) => pr::review::repo_slugs(&tools, &repo_path)
                            .into_iter()
                            .next()
                            .ok_or_else(no_remote),
                        (None, None) => Err(no_remote()),
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match slug {
                Ok(slug) => {
                    this.open_in_browser_tab(&format!("https://github.com/{slug}"), window, cx)
                }
                Err(error) => {
                    this.core.update(cx, |core, cx| {
                        core.notice.set(error);
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    /// Make the page of each browser tab that is in front, and drop the
    /// pages of tabs that are gone.
    pub(super) fn sync_browsers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pages = self.core.update(cx, |core, _| std::mem::take(&mut core.pages_to_show));
        for (worktree, terminal, url) in pages {
            self.show_page(&worktree, &terminal, &url, window, cx);
        }
        let closed: Vec<Entity<BrowserView>> = self.core.update(cx, |core, _| {
            let open: HashSet<String> = core
                .trees
                .values()
                .chain(core.windows.iter().filter_map(|w| w.detached_tree.as_ref()))
                .flat_map(PaneNode::all_panes)
                .flat_map(|pane| pane.tabs.iter())
                .filter(|tab| is_page_tab(tab.kind))
                .map(|tab| tab.id.clone())
                .collect();
            let closed: Vec<Entity<BrowserView>> = core
                .browsers
                .iter()
                .filter(|(tab_id, _)| !open.contains(*tab_id))
                .map(|(_, view)| view.clone())
                .collect();
            core.browsers.retain(|tab_id, _| open.contains(tab_id));
            core.on_browser_tabs_synced(&open, std::time::Instant::now());
            closed
        });
        for view in closed {
            view.update(cx, |view, cx| view.on_tab_closed(cx));
        }
        let in_front: Vec<PaneTab> = match self.current_tree(cx) {
            Some((_, tree)) => {
                let core = self.core.read(cx);
                tree.all_panes()
                    .into_iter()
                    .filter_map(|pane| pane.selected_tab())
                    .filter(|tab| is_page_tab(tab.kind) && !core.browsers.contains_key(&tab.id))
                    .cloned()
                    .collect()
            }
            None => Vec::new(),
        };
        for tab in in_front {
            let (
                previews,
                remote_root,
                automation,
                repo_path,
                bookmarks_dir,
                downloads,
                captures_dir,
            ) = {
                let core = self.core.read(cx);
                let repo_path = self.selected.as_ref().and_then(|path| {
                    let worktree = core
                        .worktrees
                        .values()
                        .flatten()
                        .find(|worktree| &worktree.path == path)?;
                    Some(worktree.repo_path.clone())
                });
                (
                    core.paths.markdown_previews_dir(),
                    core.paths.root().join("mcp-pages").join("remote"),
                    core.config.browser_automation.clone(),
                    repo_path,
                    core.paths.bookmarks_dir(),
                    core.browser_downloads.clone(),
                    core.paths.browser_captures_dir(),
                )
            };
            let host_machine = self
                .selected
                .as_deref()
                .and_then(tempest_core::hosts::parse_host_path)
                .map(|(m, _)| m.to_owned());
            let mut deferred_host_offer: Option<(String, u16, String)> = None;
            let mut deferred_active_url: Option<String> = None;
            let mut initial_badge: Option<crate::browser_view::ForwardBadge> = None;
            let view = match (tab.kind, &tab.markdown_file_path, &tab.image_file_path) {
                (PaneTabKind::MarkdownViewer, Some(file), _) => {
                    let file = PathBuf::from(file);
                    cx.new(|cx| BrowserView::viewer(file, true, &previews, window, cx))
                }
                (PaneTabKind::ImageViewer, _, Some(file)) => {
                    let file = PathBuf::from(file);
                    cx.new(|cx| BrowserView::viewer(file, false, &previews, window, cx))
                }
                _ => {
                    let url = tab.browser_url.clone().unwrap_or_default();
                    let remote_file =
                        tempest_core::url_utils::file_url_to_path(&url).filter(|path| {
                            path.starts_with(&remote_root)
                                && !path
                                    .components()
                                    .any(|c| matches!(c, std::path::Component::ParentDir))
                        });
                    match remote_file {
                        Some(file) => {
                            cx.new(|cx| BrowserView::new_confined_remote(&url, file, window, cx))
                        }
                        None if tab.browser_isolated == Some(true) => {
                            let wt = self.selected.clone().unwrap_or_default();
                            let control = tempest_core::browser::control::ControlState::Revoked {
                                worktree: wt.clone(),
                            };
                            if let (Some(machine), Some(parsed)) = (
                                host_machine.as_ref(),
                                tempest_core::port_forward::parse_loopback_url(&url),
                            ) {
                                // Never load a persisted loopback URL immediately on a
                                // restored host agent tab (the old local port may now belong
                                // to an unrelated Mac service); open blank and offer Forward & Open.
                                deferred_host_offer =
                                    Some((machine.clone(), parsed.port, url.clone()));
                                cx.new(|cx| {
                                    BrowserView::new_agent("", control, automation, wt, window, cx)
                                })
                            } else {
                                cx.new(|cx| {
                                    BrowserView::new_agent(
                                        &url, control, automation, wt, window, cx,
                                    )
                                })
                            }
                        }
                        None => {
                            if let (Some(machine), Some(wt), Some(parsed)) = (
                                host_machine.as_ref(),
                                self.selected.as_deref(),
                                tempest_core::port_forward::parse_loopback_url(&url),
                            ) {
                                // Persisted URLs store the logical remote port, never a
                                // remapped Mac local port: look up ONLY by attached tab id
                                // or remote port (never by local port).
                                let existing = self.core.update(cx, |core, _| {
                                    let fwd = core
                                        .port_forwards
                                        .find_for_tab(&tab.id)
                                        .or_else(|| core.port_forwards.find(wt, parsed.port))
                                        .filter(|f| {
                                            matches!(
                                                f.state,
                                                tempest_core::port_forward::ForwardState::Active
                                            )
                                        })
                                        .cloned()?;
                                    core.port_forwards.attach_tab(
                                        &fwd.id,
                                        &tab.id,
                                        std::time::Instant::now(),
                                    );
                                    Some(fwd)
                                });
                                if let Some(fwd) = existing {
                                    initial_badge =
                                        Some(super::port_forwards::forward_badge_of(&fwd));
                                    deferred_active_url = Some(
                                        parsed.rewrite_for_forward(fwd.local_port, fwd.ipv6_bound),
                                    );
                                    // Construct blank first so loopback confinement rules
                                    // are installed BEFORE navigating to the forwarded URL.
                                    cx.new(|cx| BrowserView::new("", window, cx))
                                } else {
                                    // Do not hit this Mac's localhost on a restored or opened
                                    // host-worktree tab; offer to forward from the host instead.
                                    deferred_host_offer =
                                        Some((machine.clone(), parsed.port, url.clone()));
                                    cx.new(|cx| BrowserView::new("", window, cx))
                                }
                            } else {
                                cx.new(|cx| BrowserView::new(&url, window, cx))
                            }
                        }
                    }
                }
            };
            let is_browser = tab.kind == PaneTabKind::Browser;
            if let (true, Some(repo_path)) = (is_browser, repo_path) {
                view.update(cx, |view, cx| view.set_bookmark_store(bookmarks_dir, repo_path, cx));
            }
            view.update(cx, |view, cx| view.set_downloads(downloads, cx));
            if is_browser {
                view.update(cx, |view, cx| {
                    view.set_captures_dir(captures_dir);
                    if host_machine.is_some() {
                        view.set_host_machine(host_machine.clone(), cx);
                    }
                    if let Some(badge) = initial_badge.take() {
                        view.set_forward_badge(Some(badge), cx);
                    }
                    if let Some((machine, port, req_url)) = deferred_host_offer.take() {
                        view.show_forward_offer(machine, port, req_url, cx);
                    }
                });
                if let Some(wt) = self.selected.clone()
                    && host_machine.is_some()
                {
                    let endpoints = self
                        .core
                        .read(cx)
                        .port_forwards
                        .allowed_loopback_endpoints_for_worktree(&wt);
                    view.update(cx, |v, cx| {
                        if v.is_confined_to_worktree() {
                            v.set_allowed_loopback_endpoints(Some(endpoints));
                        }
                        if let Some(target_url) = deferred_active_url.take() {
                            v.navigate_direct(&target_url, window, cx);
                        }
                    });
                }
            }
            let tab_id = tab.id.clone();
            self.core.update(cx, |core, cx| {
                core.subscribe_browser(&view, tab_id.clone(), is_browser, cx);
                core.browsers.insert(tab_id, view);
            });
            // A page made for the tab the user is on takes the keyboard,
            // as the tab's content does when it is chosen. A page made
            // elsewhere (an agent's, in the pane beside) leaves it alone.
            let current = self.current_pane(cx).and_then(|pane| pane.selected_tab());
            if current.is_some_and(|current| current.id == tab.id) {
                self.refocus = true;
            }
        }
    }

    /// Bring a live agent's tab forward in the current worktree.
    pub(super) fn select_agent_tab(
        &mut self,
        terminal_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let found = self.current_tree(cx).and_then(|(_, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab =
                    pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(terminal_id))?;
                Some((pane.id.clone(), tab.id.clone()))
            })
        });
        if let Some((pane_id, tab_id)) = found {
            self.select_tab(&pane_id, &tab_id, window, cx);
        }
    }

    /// Send a selected markdown passage to an agent (or start a new Claude
    /// tab in continue mode when none is running, matching tempest2).
    fn deliver_markdown_ask(
        &mut self,
        tab_id: &str,
        view: Entity<BrowserView>,
        delivery: MarkdownAskDelivery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let MarkdownAskDelivery { request_id, agent, file, selection, question, submit } = delivery;
        let prompt = format_selection_prompt(&file.to_string_lossy(), &selection, Some(&question));
        let Some(agent) = agent else {
            let tab_id = tab_id.to_owned();
            let claude_path = self.core.read(cx).config.claude_path.clone();
            cx.spawn_in(window, async move |this, cx| {
                let resolved = cx
                    .background_executor()
                    .spawn(async move {
                        PathResolver::default()
                            .resolve("claude", claude_path.as_deref())
                            .map_err(|error| error.to_string())
                    })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if !view.read(cx).is_markdown_ask_in_flight(request_id) {
                        return;
                    }
                    if let Err(why) = resolved {
                        view.update(cx, |view, cx| {
                            view.markdown_ask_sent(request_id, None, Err(why), cx)
                        });
                        return;
                    }
                    let pane_id = this
                        .current_tree(cx)
                        .and_then(|(_, tree)| {
                            tree.all_panes()
                                .into_iter()
                                .find(|pane| pane.tabs.iter().any(|tab| tab.id == tab_id))
                                .map(|pane| pane.id.clone())
                        })
                        .or_else(|| this.current_pane(cx).map(|pane| pane.id.clone()));
                    let Some(pane_id) = pane_id else {
                        view.update(cx, |view, cx| {
                            view.markdown_ask_sent(
                                request_id,
                                None,
                                Err("No pane is open to start Claude in.".into()),
                                cx,
                            )
                        });
                        return;
                    };
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.terminal_id = default_worktree_tab(Some(PaneTabKind::Claude)).terminal_id;
                    tab.resume = true;
                    if let (Some(worktree), Some(terminal)) =
                        (this.selected.clone(), tab.terminal_id.clone())
                    {
                        this.core.update(cx, |core, _| {
                            core.first_prompts.insert((worktree, terminal), prompt);
                        });
                    }
                    view.update(cx, |view, cx| {
                        view.markdown_ask_sent(request_id, None, Ok(()), cx)
                    });
                    this.add_tab(&pane_id, tab, window, cx);
                    this.core.update(cx, |core, cx| {
                        core.notice.set("Started Claude with the passage.".to_owned());
                        cx.notify();
                    });
                });
            })
            .detach();
            return;
        };
        let post = self.core.read(cx).agent_post();
        cx.spawn_in(window, async move |this, cx| {
            let (id, label) = (agent.id.clone(), agent.label.clone());
            let posted = cx
                .background_executor()
                .spawn(async move {
                    match post {
                        Some(post) => {
                            post.post(&agent.id, &agent.label, &prompt, submit).map(|_| None)
                        }
                        None => Ok(Some(prompt)),
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let still_current = view.read(cx).is_markdown_ask_in_flight(request_id);
                let mut focus_agent = false;
                let result = match posted {
                    Ok(Some(text)) => {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                        this.core.update(cx, |core, cx| {
                            core.notice.set(
                                "Terminals are not hosted by herdr-core here, so the passage was copied to the clipboard instead."
                                    .to_owned(),
                            );
                            cx.notify();
                        });
                        Ok(())
                    }
                    Ok(None) => {
                        focus_agent = true;
                        this.core.update(cx, |core, cx| {
                            core.notice.set(if submit {
                                format!("Sent passage to {label}.")
                            } else {
                                format!("Pasted passage into {label}'s prompt.")
                            });
                            cx.notify();
                        });
                        Ok(())
                    }
                    Err(why) => Err(why),
                };
                if still_current {
                    view.update(cx, |view, cx| {
                        view.markdown_ask_sent(request_id, Some(&id), result, cx)
                    });
                }
                if focus_agent {
                    this.select_agent_tab(&id, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Send a pick to an agent, off the main thread, and tell the browser
    /// how it went. Without herdr-core there is no way into an agent's
    /// terminal from here: the text is copied instead.
    fn deliver_pick(
        &mut self,
        view: Entity<BrowserView>,
        delivery: PickDelivery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PickDelivery { agent, pick, screenshot, full_capture, submit } = delivery;
        // A path here means nothing on another machine.
        let (screenshot, full_capture) =
            if agent.remote { (None, None) } else { (screenshot, full_capture) };
        let post = self.core.read(cx).agent_post();
        cx.spawn_in(window, async move |this, cx| {
            let (id, label) = (agent.id.clone(), agent.label.clone());
            let posted = cx
                .background_executor()
                .spawn(async move {
                    let text = pick_text(&pick, screenshot.as_deref(), full_capture.as_deref());
                    match post {
                        Some(post) => post.post(&agent.id, &agent.label, &text, submit).map(|_| None),
                        None => Ok(Some(text)),
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let result = match posted {
                    Ok(Some(text)) => {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                        this.core.update(cx, |core, cx| {
                            core.notice.set(
                                "Terminals are not hosted by herdr-core here, so the pick was copied to the clipboard instead."
                                    .to_owned(),
                            );
                            cx.notify();
                        });
                        Ok(())
                    }
                    Ok(None) => {
                        this.core.update(cx, |core, cx| {
                            core.notice.set(if submit {
                                format!("Sent the pick to {label}.")
                            } else {
                                format!("Pasted the pick into {label}'s prompt.")
                            });
                            cx.notify();
                        });
                        Ok(())
                    }
                    Err(why) => Err(why),
                };
                view.update(cx, |view, cx| view.pick_sent(&id, result, window, cx));
                cx.notify();
            });
        })
        .detach();
    }

    /// An agent asked for a page to be shown: reload the tab that has it,
    /// or give it a tab. The tab goes in front only in a pane other than
    /// the agent's own, so the agent's terminal is never covered.
    fn show_page(
        &mut self,
        worktree: &str,
        terminal: &str,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let remote_root = self.core.read(cx).paths.root().join("mcp-pages").join("remote");
        let remote_mirror_key = |candidate: &str| -> Option<(String, String)> {
            let path = tempest_core::url_utils::file_url_to_path(candidate)?;
            let rel = path.strip_prefix(&remote_root).ok()?;
            let mut comps = rel.components();
            let machine = comps.next()?.as_os_str().to_str()?.to_owned();
            let file_name = comps.next()?.as_os_str().to_str()?;
            if comps.next().is_some() {
                return None;
            }
            let stem = file_name.strip_suffix(".html")?;
            let uuid = stem.split("-g").next()?;
            tempest_core::host_helpers::is_strict_uuid(uuid).then(|| (machine, uuid.to_owned()))
        };
        let incoming_remote_key = remote_mirror_key(url);

        enum Action {
            ReloadExisting {
                view: Option<Entity<BrowserView>>,
                owner_handle: Option<gpui_kit::AnyWindowHandle>,
            },
            Added,
            None,
        }
        let action = self.core.update(cx, |core, cx| {
            // Check detached windows first for an already-open tab matching `url`.
            for record in &mut core.windows {
                if record.worktree.as_deref() != Some(worktree) {
                    continue;
                }
                let Some(tree) = record.detached_tree.as_ref() else {
                    continue;
                };
                if let Some((pane_id, tab_id)) = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| {
                        tab.kind == PaneTabKind::Browser
                            && tab.browser_url.as_deref().is_some_and(|existing_url| {
                                existing_url == url
                                    || (incoming_remote_key.is_some()
                                        && remote_mirror_key(existing_url) == incoming_remote_key)
                            })
                    })?;
                    Some((pane.id.clone(), tab.id.clone()))
                }) {
                    let owner_handle = Some(record.handle);
                    if incoming_remote_key.is_some() {
                        let updated = tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                                tab.browser_url = Some(url.to_owned());
                            }
                            pane
                        });
                        record.detached_tree = Some(updated);
                        core.save_windows_state(cx);
                    }
                    let view = core.browsers.get(&tab_id).cloned();
                    cx.notify();
                    return Action::ReloadExisting { view, owner_handle };
                }
            }
            // Also check primary tree for an already-open tab matching `url`.
            if let Some(tree) = core.trees.get(worktree).cloned() {
                let existing = tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| {
                        tab.kind == PaneTabKind::Browser
                            && tab.browser_url.as_deref().is_some_and(|existing_url| {
                                existing_url == url
                                    || (incoming_remote_key.is_some()
                                        && remote_mirror_key(existing_url) == incoming_remote_key)
                            })
                    })?;
                    Some((pane.id.clone(), tab.id.clone()))
                });
                if let Some((pane_id, tab_id)) = existing {
                    if incoming_remote_key.is_some() {
                        let updated = tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                                tab.browser_url = Some(url.to_owned());
                            }
                            pane
                        });
                        core.trees.insert(worktree.to_owned(), updated);
                        core.save_tree(worktree, cx);
                    }
                    let view = core.browsers.get(&tab_id).cloned();
                    let owner_handle = core.primary_window_for(worktree).map(|w| w.handle);
                    cx.notify();
                    return Action::ReloadExisting { view, owner_handle };
                }
            }
            // Resolve where the sending terminal lives: if it is in a detached
            // window and no primary window is showing `worktree`, add the new
            // page tab into that detached window's tree rather than dropping it
            // or inserting into a parked/unhydrated primary tree.
            let sender_detached_win = core
                .locate_terminal_in_any(worktree, terminal)
                .and_then(|(detached_id, _, _)| detached_id);
            if let Some(detached_id) = sender_detached_win
                && core.primary_window_for(worktree).is_none()
                && let Some(record) = core.window_by_id_mut(&detached_id)
                && let Some(tree) = record.detached_tree.clone()
            {
                let panes = tree.all_panes();
                let holds_agent = |pane: &&&tempest_core::pane::Pane| {
                    pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal))
                };
                let beside =
                    panes.iter().find(|pane| !holds_agent(pane)).map(|pane| pane.id.clone());
                let Some(pane_id) =
                    beside.clone().or_else(|| panes.first().map(|pane| pane.id.clone()))
                else {
                    return Action::None;
                };
                let mut tab = PaneTab::new(PaneTabKind::Browser, "Page");
                tab.browser_url = Some(url.to_owned());
                let in_front = beside.is_some();
                let updated = tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if in_front {
                        pane.selected_tab_id = Some(tab.id.clone());
                    }
                    pane.tabs.push(tab.clone());
                    pane
                });
                record.detached_tree = Some(updated);
                core.save_windows_state(cx);
                if !in_front {
                    core.notice.set("The agent's page is in a new “Page” tab.".to_owned());
                }
                cx.notify();
                return Action::Added;
            }
            if !core.trees.contains_key(worktree) {
                core.ensure_worktree_tree(worktree, cx);
            }
            let Some(tree) = core.trees.get(worktree).cloned() else {
                return Action::None;
            };
            let panes = tree.all_panes();
            let holds_agent = |pane: &&&tempest_core::pane::Pane| {
                pane.tabs.iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal))
            };
            let beside = panes.iter().find(|pane| !holds_agent(pane)).map(|pane| pane.id.clone());
            let Some(pane_id) =
                beside.clone().or_else(|| panes.first().map(|pane| pane.id.clone()))
            else {
                return Action::None;
            };
            let mut tab = PaneTab::new(PaneTabKind::Browser, "Page");
            tab.browser_url = Some(url.to_owned());
            let in_front = beside.is_some();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                if in_front {
                    pane.selected_tab_id = Some(tab.id.clone());
                }
                pane.tabs.push(tab.clone());
                pane
            });
            core.trees.insert(worktree.to_owned(), tree);
            core.save_tree(worktree, cx);
            if !in_front {
                core.notice.set("The agent's page is in a new “Page” tab.".to_owned());
            }
            cx.notify();
            Action::Added
        });
        match action {
            Action::ReloadExisting { view: Some(view), owner_handle } => {
                let url_owned = url.to_owned();
                let is_remote = incoming_remote_key.is_some();
                if let Some(handle) = owner_handle
                    && handle != self.window_handle
                {
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, owner_window, cx| {
                            if is_remote
                                && let Some(file) =
                                    tempest_core::url_utils::file_url_to_path(&url_owned)
                            {
                                view.update(cx, |view, cx| {
                                    view.update_confined_remote(&url_owned, file, owner_window, cx)
                                });
                            } else {
                                view.update(cx, |view, cx| {
                                    view.navigate(&url_owned, owner_window, cx)
                                });
                            }
                        });
                    });
                } else if is_remote
                    && let Some(file) = tempest_core::url_utils::file_url_to_path(url)
                {
                    view.update(cx, |view, cx| view.update_confined_remote(url, file, window, cx));
                } else {
                    view.update(cx, |view, cx| view.navigate(url, window, cx));
                }
                cx.notify();
            }
            Action::ReloadExisting { view: None, .. } | Action::Added => {
                cx.notify();
            }
            Action::None => {}
        }
    }

    /// Show a markdown file or an image in its viewer, in the tab that
    /// already has it or in a new one.
    pub(super) fn open_in_viewer(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_viewer_in_pane(path, None, window, cx);
    }

    pub(super) fn open_in_viewer_in_pane(
        &mut self,
        path: &str,
        preferred_pane: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((worktree_path, tree)) =
            self.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone()))
        else {
            return;
        };
        let shows = |tab: &PaneTab| {
            tab.markdown_file_path.as_deref() == Some(path)
                || tab.image_file_path.as_deref() == Some(path)
        };
        let existing = tree.all_panes().into_iter().find_map(|pane| {
            let tab = pane.tabs.iter().find(|tab| is_page_tab(tab.kind) && shows(tab))?;
            Some((pane.id.clone(), tab.id.clone()))
        });
        if let Some((pane_id, tab_id)) = existing {
            if self.maximized_panes.get(&worktree_path).is_some_and(|max| max != &pane_id) {
                self.maximized_panes.remove(&worktree_path);
            }
            return self.select_tab(&pane_id, &tab_id, window, cx);
        }
        // Check if another window (e.g. a detached window) already owns this viewer tab.
        let other_owner = {
            let core = self.core.read(cx);
            core.windows.iter().find_map(|w| {
                if w.handle == self.window_handle {
                    return None;
                }
                let tree = if w.detached {
                    w.detached_tree.as_ref()?
                } else {
                    core.trees.get(w.worktree.as_deref()?)?
                };
                tree.all_panes().into_iter().find_map(|pane| {
                    let tab = pane.tabs.iter().find(|tab| is_page_tab(tab.kind) && shows(tab))?;
                    Some((w.handle, w.view.clone(), pane.id.clone(), tab.id.clone()))
                })
            })
        };
        if let Some((handle, view, pane_id, tab_id)) = other_owner {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ =
                        view.update(cx, |app, cx| app.select_tab(&pane_id, &tab_id, window, cx));
                });
            });
            return;
        }
        let pane_id = preferred_pane
            .filter(|id| tree.find_pane(id).is_some())
            .map(str::to_owned)
            .or_else(|| self.current_pane(cx).map(|pane| pane.id.clone()));
        let Some(pane_id) = pane_id else {
            return;
        };
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let tab = if tempest_core::files::is_markdown_file(path) {
            let mut tab = PaneTab::new(PaneTabKind::MarkdownViewer, name);
            tab.markdown_file_path = Some(path.to_owned());
            tab
        } else {
            let mut tab = PaneTab::new(PaneTabKind::ImageViewer, name);
            tab.image_file_path = Some(path.to_owned());
            tab
        };
        self.add_tab(&pane_id, tab, window, cx);
    }

    // ---- Agent → Browser RPC dispatcher (browser.sock) ----------------------

    /// Wipe isolated agent cookies/storage for `worktree_path` (both persistent
    /// and active ephemeral agent stores), awaiting WebKit completion BEFORE
    /// reloading open agent tabs and announcing success.
    pub(super) fn forget_agent_logins_for_worktree(
        &mut self,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_ids: Vec<String> = {
            let core = self.core.read(cx);
            let mut ids: Vec<String> = core
                .trees
                .get(worktree_path)
                .map(|tree| {
                    tree.all_panes()
                        .into_iter()
                        .flat_map(|p| p.tabs.iter())
                        .filter(|t| t.kind == PaneTabKind::Browser)
                        .map(|t| t.id.clone())
                        .collect()
                })
                .unwrap_or_default();
            for w in &core.windows {
                if w.worktree.as_deref() == Some(worktree_path)
                    && let Some(tree) = w.detached_tree.as_ref()
                {
                    ids.extend(
                        tree.all_panes()
                            .into_iter()
                            .flat_map(|p| p.tabs.iter())
                            .filter(|t| t.kind == PaneTabKind::Browser)
                            .map(|t| t.id.clone()),
                    );
                }
            }
            ids
        };
        let mut isolated_views: Vec<Entity<BrowserView>> = Vec::new();
        let mut ephemeral_waiters = Vec::new();
        for tab_id in tab_ids {
            if let Some(view) = self.core.read(cx).browsers.get(&tab_id).cloned()
                && view.read(cx).control_state().is_isolated_agent_tab()
            {
                if view.read(cx).is_ephemeral_store() {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    view.read(cx).clear_own_data_store(move |res| {
                        let _ = tx.send(res);
                    });
                    ephemeral_waiters.push(rx);
                }
                isolated_views.push(view);
            }
        }
        let (store_tx, store_rx) = futures::channel::oneshot::channel();
        // Keep the data store identifier intact because open tabs are reloaded in place;
        // identifier deletion is reserved for `forget_worktree` after views are dropped.
        crate::browser_view::clear_worktree_agent_logins(worktree_path, false, move |res| {
            let _ = store_tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let mut first_err: Option<String> = None;
            if let Ok(Err(err)) = store_rx.await {
                first_err = Some(err);
            }
            for rx in ephemeral_waiters {
                if let Ok(Err(err)) = rx.await
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
            let _ = this.update_in(cx, |app, window, cx| {
                for view in isolated_views {
                    view.update(cx, |b, cx| b.reload(window, cx));
                }
                app.core.update(cx, |core, cx| {
                    core.notice.set(match first_err {
                        Some(err) => format!("Failed to clear some agent browser logins: {err}"),
                        None => "Cleared agent browser logins for this worktree.".into(),
                    });
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Dispatch one incoming `browser.sock` RPC request with strict worktree
    /// scoping, authenticated caller binding, `mcpTools` gating, and tab ownership checks.
    pub(crate) fn handle_browser_rpc(
        &mut self,
        rpc: crate::browser_server::IncomingBrowserRpc,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tempest_core::browser::control::ControlStateKind;
        use tempest_core::browser::protocol::{
            BrowserError, BrowserRequest, CloseResponse, OpenResponse, TabSummary, TabsResponse,
        };

        let crate::browser_server::IncomingBrowserRpc {
            caller,
            caller_canon_path,
            peer_ancestry,
            remote_identity,
            request,
            reply,
            cancelled,
        } = rpc;

        // Enforce `mcpTools.browserControl` unconditionally so an agent cannot
        // bypass the disabled-tool gate by omitting `TEMPEST_AGENT_ID` or calling CLI.
        if self.core.read(cx).config.mcp_tools.as_ref().and_then(|c| c.browser_control)
            == Some(false)
        {
            let _ = reply.send(Err(BrowserError::forbidden(
                "tool_disabled",
                "Browser driving tools are disabled in Settings (mcpTools.browserControl).",
            )));
            return;
        }

        let resolved = match self.core.read(cx).resolve_browser_caller(
            &caller,
            caller_canon_path.as_deref(),
            &peer_ancestry,
            remote_identity.as_ref(),
        ) {
            Ok(r) => r,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        match request {
            BrowserRequest::Tabs {} => {
                let mut tabs = Vec::new();
                let core = self.core.read(cx);
                let mut push_from_tree = |tree: &PaneNode, tree_visible: bool| {
                    for pane in tree.all_panes() {
                        let selected_id = pane.selected_tab().map(|t| t.id.as_str());
                        for tab in &pane.tabs {
                            if tab.kind != PaneTabKind::Browser {
                                continue;
                            }
                            let Some(view) = core.browsers.get(&tab.id) else {
                                continue;
                            };
                            let v = view.read(cx);
                            if !v.control_state().is_isolated_agent_tab() {
                                continue;
                            }
                            let control_state = v.control_state().kind();
                            let (url, title) = if control_state == ControlStateKind::AgentDriving {
                                (v.committed_url().to_owned(), v.current_title().to_owned())
                            } else {
                                (String::new(), String::new())
                            };
                            tabs.push(TabSummary {
                                tab_id: tab.id.clone(),
                                worktree_path: resolved.worktree.clone(),
                                url,
                                title,
                                loading: v.is_loading(),
                                control_state,
                                visible: tree_visible && selected_id == Some(tab.id.as_str()),
                                agent_label: v.control_state().agent_label().map(str::to_owned),
                            });
                        }
                    }
                };
                if let Some(tree) = core.trees.get(&resolved.worktree) {
                    let is_shown = core.primary_window_for_worktree(&resolved.worktree).is_some();
                    push_from_tree(tree, is_shown);
                }
                for w in &core.windows {
                    if w.worktree.as_deref() == Some(resolved.worktree.as_str())
                        && let Some(tree) = w.detached_tree.as_ref()
                    {
                        push_from_tree(tree, true);
                    }
                }
                let resp = TabsResponse { worktree_path: resolved.worktree, tabs };
                let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
            }

            BrowserRequest::Open { url, focus, ephemeral } => {
                // In an SSH host worktree, loopback addresses refer to the host's
                // loopback: forward (or reuse) the port from the worktree's host
                // and open the forwarded local address.
                if let (Some(machine), Some(parsed)) =
                    (resolved.machine.clone(), tempest_core::port_forward::parse_loopback_url(&url))
                {
                    let allows =
                        self.core.read(cx).host_folders.allows_agent_port_forwards(&machine);
                    if let Err(err) = tempest_core::port_forward::check_agent_forward_policy(
                        &resolved.worktree,
                        parsed.port,
                        allows,
                    ) {
                        let _ = reply.send(Err(BrowserError::new(
                            err.status(),
                            err.code(),
                            err.to_string(),
                        )));
                        return;
                    }
                    let rx = self.core.update(cx, |core, cx| {
                        core.ensure_port_forward(
                            &resolved.worktree,
                            parsed.port,
                            tempest_core::port_forward::ForwardInitiator::Agent {
                                label: resolved.agent_label.clone(),
                            },
                            false,
                            None,
                            cx,
                        )
                    });
                    let requested_url = url.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        let fwd_res = match rx.await {
                            Ok(Ok(pair)) => pair,
                            Ok(Err(err)) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    err.status(),
                                    err.code(),
                                    err.to_string(),
                                )));
                                return;
                            }
                            Err(_) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    503,
                                    "forward_cancelled",
                                    "Port forward was cancelled.",
                                )));
                                return;
                            }
                        };
                        let (fwd, reused) = fwd_res;
                        let rewritten = parsed.rewrite_for_forward(fwd.local_port, fwd.ipv6_bound);
                        let badge = super::port_forwards::forward_badge_of(&fwd);
                        let opened = this.update_in(cx, |app, window, cx| {
                            // Revalidate per-host opt-out after the async start finishes so
                            // toggling agent forwards off mid-flight never opens a tab.
                            let still_allowed = app
                                .core
                                .read(cx)
                                .host_folders
                                .allows_agent_port_forwards(&machine);
                            if !still_allowed {
                                return Err(BrowserError::forbidden(
                                    "agent_port_forwards_disabled",
                                    format!(
                                        "Agent port forwarding is disabled for {machine} in Settings → SSH Hosts."
                                    ),
                                ));
                            }
                            let is_active = app.core.read(cx).port_forwards.get(&fwd.id).is_some_and(
                                |f| matches!(f.state, tempest_core::port_forward::ForwardState::Active),
                            );
                            if !is_active {
                                return Err(BrowserError::new(
                                    503,
                                    "forward_cancelled",
                                    "Port forward stopped before the tab could open.",
                                ));
                            }
                            let opened = app.open_agent_browser_tab(
                                &resolved,
                                &rewritten,
                                Some(&requested_url),
                                focus,
                                ephemeral,
                                window,
                                cx,
                            )?;
                            app.core.update(cx, |core, cx| {
                                core.port_forwards.attach_tab(
                                    &fwd.id,
                                    &opened.tab_id,
                                    std::time::Instant::now(),
                                );
                                let allowed_endpoints = core
                                    .port_forwards
                                    .allowed_loopback_endpoints_for_worktree(&resolved.worktree);
                                opened.view.update(cx, |v, cx| {
                                    v.set_allowed_loopback_endpoints(Some(allowed_endpoints));
                                    v.set_forward_badge(Some(badge), cx);
                                });
                                core.sync_worktree_browser_forwards(&resolved.worktree, cx);
                            });
                            Ok::<_, BrowserError>(opened)
                        });
                        let opened = match opened {
                            Ok(Ok(o)) => o,
                            Ok(Err(err)) => {
                                let _ = reply.send(Err(err));
                                return;
                            }
                            Err(_) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    503,
                                    "app_shutting_down",
                                    "Tempest window closed while opening tab.",
                                )));
                                return;
                            }
                        };
                        let OpenedAgentTab { tab_id, view, load_rx, live: _live } = opened;
                        if let Some(rx) = load_rx
                            && let Err(err) = crate::browser_view::await_load_or_cancel(
                                cx,
                                std::time::Duration::from_secs(30),
                                rx,
                                &cancelled,
                            )
                            .await
                        {
                            let _ = reply.send(Err(err));
                            return;
                        }
                        let note = tempest_core::port_forward::describe_forward_action(
                            &fwd.machine,
                            fwd.remote_port,
                            fwd.local_port,
                            &rewritten,
                            reused,
                        );
                        let remapped = fwd.is_remapped();
                        let forwarded = Some(tempest_core::browser::protocol::ForwardedInfo {
                            host: fwd.machine,
                            remote_port: fwd.remote_port,
                            local_port: fwd.local_port,
                            remapped,
                            reused,
                            requested_url,
                            note,
                        });
                        let worktree_path = resolved.worktree;
                        let resp = view.read_with(cx, |b, _| OpenResponse {
                            tab_id: tab_id.clone(),
                            worktree_path: worktree_path.clone(),
                            url: b.current_url().to_owned(),
                            title: b.current_title().to_owned(),
                            control_state: b.control_state().kind(),
                            forwarded,
                        });
                        let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
                    })
                    .detach();
                    return;
                }

                let empty_grants = std::collections::BTreeSet::new();
                let loopback_scope = resolved.machine.as_ref().map(|_| {
                    self.core
                        .read(cx)
                        .port_forwards
                        .allowed_loopback_endpoints_for_worktree(&resolved.worktree)
                });
                if let tempest_core::browser::policy::OriginDecision::Denied { reason } =
                    tempest_core::browser::policy::check_agent_origin_with_loopback_scope(
                        &url,
                        &empty_grants,
                        self.core.read(cx).config.browser_automation.as_ref(),
                        loopback_scope.as_deref(),
                    )
                {
                    let _ = reply.send(Err(BrowserError::forbidden("origin_not_allowed", reason)));
                    return;
                }
                let opened = match self
                    .open_agent_browser_tab(&resolved, &url, None, focus, ephemeral, window, cx)
                {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
                let OpenedAgentTab { tab_id, view, load_rx, live } = opened;
                let worktree_path = resolved.worktree;
                cx.spawn_in(window, async move |_, cx| {
                    let _live = live;
                    if let Some(rx) = load_rx
                        && let Err(err) = crate::browser_view::await_load_or_cancel(
                            cx,
                            std::time::Duration::from_secs(30),
                            rx,
                            &cancelled,
                        )
                        .await
                    {
                        let _ = reply.send(Err(err));
                        return;
                    }
                    let resp = view.read_with(cx, |b, _| OpenResponse {
                        tab_id: tab_id.clone(),
                        worktree_path: worktree_path.clone(),
                        url: b.current_url().to_owned(),
                        title: b.current_title().to_owned(),
                        control_state: b.control_state().kind(),
                        forwarded: None,
                    });
                    let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
                })
                .detach();
            }

            BrowserRequest::Navigate { tab_id, target } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                if let (Some(machine), tempest_core::browser::protocol::NavigateTarget::Url { url }) =
                    (resolved.machine.clone(), &target)
                    && let Some(parsed) = tempest_core::port_forward::parse_loopback_url(url)
                {
                    let allows =
                        self.core.read(cx).host_folders.allows_agent_port_forwards(&machine);
                    if let Err(err) = tempest_core::port_forward::check_agent_forward_policy(
                        &resolved.worktree,
                        parsed.port,
                        allows,
                    ) {
                        let _ = reply.send(Err(BrowserError::new(
                            err.status(),
                            err.code(),
                            err.to_string(),
                        )));
                        return;
                    }
                    let requested_url = url.clone();
                    let rx = self.core.update(cx, |core, cx| {
                        core.ensure_port_forward(
                            &resolved.worktree,
                            parsed.port,
                            tempest_core::port_forward::ForwardInitiator::Agent {
                                label: resolved.agent_label.clone(),
                            },
                            false,
                            Some(&tab_id),
                            cx,
                        )
                    });
                    cx.spawn_in(window, async move |this, cx| {
                        let (fwd, reused) = match rx.await {
                            Ok(Ok(pair)) => pair,
                            Ok(Err(err)) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    err.status(),
                                    err.code(),
                                    err.to_string(),
                                )));
                                return;
                            }
                            Err(_) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    503,
                                    "forward_cancelled",
                                    "Port forward was cancelled.",
                                )));
                                return;
                            }
                        };
                        let rewritten = parsed.rewrite_for_forward(fwd.local_port, fwd.ipv6_bound);
                        let badge = super::port_forwards::forward_badge_of(&fwd);
                        let gate_check = this.update(cx, |app, cx| {
                            if !app.core.read(cx).host_folders.allows_agent_port_forwards(&machine)
                            {
                                return Err(BrowserError::forbidden(
                                    "agent_port_forwards_disabled",
                                    format!(
                                        "Agent port forwarding is disabled for {machine} in Settings → SSH Hosts."
                                    ),
                                ));
                            }
                            let is_active = app.core.read(cx).port_forwards.get(&fwd.id).is_some_and(
                                |f| matches!(f.state, tempest_core::port_forward::ForwardState::Active),
                            );
                            if !is_active {
                                return Err(BrowserError::new(
                                    503,
                                    "forward_cancelled",
                                    "Port forward stopped before navigation could start.",
                                ));
                            }
                            app.core.update(cx, |core, cx| {
                                core.port_forwards.attach_tab(
                                    &fwd.id,
                                    &tab_id,
                                    std::time::Instant::now(),
                                );
                                let allowed_endpoints = core
                                    .port_forwards
                                    .allowed_loopback_endpoints_for_worktree(&resolved.worktree);
                                view.update(cx, |v, cx| {
                                    v.set_allowed_loopback_endpoints(Some(allowed_endpoints));
                                    v.set_forward_badge(Some(badge), cx);
                                });
                                core.sync_worktree_browser_forwards(&resolved.worktree, cx);
                            });
                            Ok(())
                        });
                        match gate_check {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                let _ = reply.send(Err(err));
                                return;
                            }
                            Err(_) => {
                                let _ = reply.send(Err(BrowserError::new(
                                    503,
                                    "window_closed",
                                    "Window closed before navigation could start.",
                                )));
                                return;
                            }
                        }
                        let res = crate::browser_view::run_agent_navigate(
                            view,
                            tab_id,
                            tempest_core::browser::protocol::NavigateTarget::Url {
                                url: rewritten.clone(),
                            },
                            dispatch_epoch,
                            cancelled,
                            cx,
                        )
                        .await
                        .map(|mut resp| {
                            let note = tempest_core::port_forward::describe_forward_action(
                                &fwd.machine,
                                fwd.remote_port,
                                fwd.local_port,
                                &rewritten,
                                reused,
                            );
                            let remapped = fwd.is_remapped();
                            resp.forwarded = Some(tempest_core::browser::protocol::ForwardedInfo {
                                host: fwd.machine,
                                remote_port: fwd.remote_port,
                                local_port: fwd.local_port,
                                remapped,
                                reused,
                                requested_url,
                                note,
                            });
                            serde_json::to_value(resp).unwrap_or_default()
                        });
                        let _ = reply.send(res);
                    })
                    .detach();
                    return;
                }
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_navigate(
                        view,
                        tab_id,
                        target,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Snapshot { tab_id, selector, max_depth, interactive_only } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_snapshot(
                        view,
                        tab_id,
                        selector,
                        max_depth,
                        interactive_only,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Screenshot { tab_id, element_ref, selector, rect } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                let config_root = self.core.read(cx).paths.root().to_path_buf();
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_screenshot(
                        view,
                        tab_id,
                        crate::browser_view::AgentScreenshotOptions { element_ref, selector, rect },
                        config_root,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Console { tab_id, level, since, clear } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let resp =
                    view.update(cx, |b, cx| b.query_console(tab_id, level, since, clear, cx));
                let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
            }

            BrowserRequest::Click { tab_id, element_ref, selector, x, y } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                let verb = match (&element_ref, &selector) {
                    (Some(r), _) => format!("Clicking {r}…"),
                    (None, Some(s)) => format!("Clicking {s}…"),
                    _ => "Clicking page…".into(),
                };
                let args = serde_json::json!({
                    "ref": element_ref,
                    "selector": selector,
                    "x": x,
                    "y": y,
                });
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_action(
                        view,
                        tab_id,
                        "click",
                        args,
                        verb,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Type { tab_id, element_ref, selector, text, clear, submit } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                let verb = match (&element_ref, &selector) {
                    (Some(r), _) => format!("Typing into {r}…"),
                    (None, Some(s)) => format!("Typing into {s}…"),
                    _ => "Typing…".into(),
                };
                let args = serde_json::json!({
                    "ref": element_ref,
                    "selector": selector,
                    "text": text,
                    "clear": clear,
                    "submit": submit,
                });
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_action(
                        view,
                        tab_id,
                        "type",
                        args,
                        verb,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Press { tab_id, key, element_ref } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                let verb = format!("Pressing {key}…");
                let args = serde_json::json!({ "key": key, "ref": element_ref });
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_action(
                        view,
                        tab_id,
                        "press",
                        args,
                        verb,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Wait { tab_id, selector, text, load, network_idle, timeout_ms } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_wait(
                        view,
                        tab_id,
                        crate::browser_view::AgentWaitOptions {
                            selector,
                            text,
                            load,
                            network_idle,
                            timeout_ms,
                        },
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::RequestUser { tab_id, reason, url, timeout_secs } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                // Surface an app notice so the user notices immediately even if on another tab.
                let label =
                    view.read(cx).control_state().agent_label().unwrap_or("Agent").to_owned();
                self.core.update(cx, |core, cx| {
                    core.notice.set(format!("{label} needs you in the browser: {reason}"));
                    cx.notify();
                });
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_request_user(
                        view,
                        tab_id,
                        reason,
                        url,
                        timeout_secs,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Eval { tab_id, expression } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let dispatch_epoch = view.read(cx).control_epoch();
                let mcp_config = self.core.read(cx).config.mcp_tools.clone();
                cx.spawn_in(window, async move |_, cx| {
                    let res = crate::browser_view::run_agent_eval(
                        view,
                        tab_id,
                        expression,
                        mcp_config,
                        dispatch_epoch,
                        cancelled,
                        cx,
                    )
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default());
                    let _ = reply.send(res);
                })
                .detach();
            }

            BrowserRequest::Close { tab_id } => {
                let view =
                    match self.core.read(cx).authorize_agent_tab(&resolved.worktree, &tab_id, cx) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let removed_from_primary = self.core.update(cx, |core, cx| {
                    if let Some(tree) = core.trees.get(&resolved.worktree).cloned()
                        && let Some(pane_id) = tree
                            .all_panes()
                            .into_iter()
                            .find(|p| p.tabs.iter().any(|t| t.id == tab_id))
                            .map(|p| p.id.clone())
                    {
                        let updated = super::tree_without_tab(&tree, &pane_id, &tab_id);
                        core.trees.insert(resolved.worktree.clone(), updated);
                        core.drop_closed_terminals(cx);
                        core.save_tree(&resolved.worktree, cx);
                        core.browsers.remove(&tab_id);
                        cx.notify();
                        return Some(None);
                    }
                    // Check detached windows for `resolved.worktree`.
                    let found_detached = core.windows.iter().find_map(|record| {
                        if record.worktree.as_deref() != Some(resolved.worktree.as_str()) {
                            return None;
                        }
                        let tree = record.detached_tree.as_ref()?;
                        let pane_id = tree
                            .all_panes()
                            .into_iter()
                            .find(|p| p.tabs.iter().any(|t| t.id == tab_id))
                            .map(|p| p.id.clone())?;
                        let total_tabs: usize = tree.all_panes().iter().map(|p| p.tabs.len()).sum();
                        Some((record.id.clone(), record.handle, pane_id, tree.clone(), total_tabs))
                    });
                    if let Some((win_id, handle, pane_id, tree, total_tabs)) = found_detached {
                        // Determine last-tab status BEFORE `tree_without_tab` (which
                        // synthesizes a replacement shell tab on last-tab removal).
                        if total_tabs <= 1 && core.window_count() > 1 {
                            core.unregister_window(&win_id, cx);
                            return Some(Some(handle));
                        }
                        let updated = super::tree_without_tab(&tree, &pane_id, &tab_id);
                        if let Some(record) = core.window_by_id_mut(&win_id) {
                            record.detached_tree = Some(updated);
                        }
                        core.drop_closed_terminals(cx);
                        core.browsers.remove(&tab_id);
                        core.save_windows_state(cx);
                        cx.notify();
                        return Some(None);
                    }
                    None
                });
                let Some(close_detached_window) = removed_from_primary else {
                    let _ = reply.send(Err(BrowserError::not_found(
                        "tab_not_found",
                        format!("Browser tab '{tab_id}' not found."),
                    )));
                    return;
                };
                view.update(cx, |b, cx| b.on_tab_closed(cx));
                if let Some(empty_handle) = close_detached_window {
                    cx.defer(move |cx| {
                        let _ = empty_handle.update(cx, |_, window, _| window.remove_window());
                    });
                }
                let resp = CloseResponse { tab_id, closed: true };
                let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
            }

            BrowserRequest::Forward { port } => {
                let allows = resolved
                    .machine
                    .as_deref()
                    .is_some_and(|m| self.core.read(cx).host_folders.allows_agent_port_forwards(m));
                if let Err(err) = tempest_core::port_forward::check_agent_forward_policy(
                    &resolved.worktree,
                    port,
                    allows,
                ) {
                    let _ = reply.send(Err(BrowserError::new(
                        err.status(),
                        err.code(),
                        err.to_string(),
                    )));
                    return;
                }
                let rx = self.core.update(cx, |core, cx| {
                    core.ensure_port_forward(
                        &resolved.worktree,
                        port,
                        tempest_core::port_forward::ForwardInitiator::Agent {
                            label: resolved.agent_label.clone(),
                        },
                        true,
                        None,
                        cx,
                    )
                });
                cx.spawn_in(window, async move |_, _| {
                    let out = match rx.await {
                        Ok(Ok((fwd, reused))) => {
                            let summary = super::port_forwards::port_forward_summary(&fwd);
                            let note = tempest_core::port_forward::describe_forward_action(
                                &fwd.machine,
                                fwd.remote_port,
                                fwd.local_port,
                                &summary.local_url,
                                reused,
                            );
                            Ok(serde_json::to_value(
                                tempest_core::browser::protocol::ForwardResponse {
                                    forward: summary,
                                    reused,
                                    note,
                                },
                            )
                            .unwrap_or_default())
                        }
                        Ok(Err(err)) => {
                            Err(BrowserError::new(err.status(), err.code(), err.to_string()))
                        }
                        Err(_) => Err(BrowserError::new(
                            503,
                            "forward_cancelled",
                            "Port forward was cancelled.",
                        )),
                    };
                    let _ = reply.send(out);
                })
                .detach();
            }

            BrowserRequest::Forwards {} => {
                let forwards: Vec<_> = self
                    .core
                    .read(cx)
                    .port_forwards
                    .for_worktree(&resolved.worktree)
                    .map(super::port_forwards::port_forward_summary)
                    .collect();
                let resp = tempest_core::browser::protocol::ForwardsResponse {
                    worktree_path: resolved.worktree,
                    host: resolved.machine,
                    forwards,
                };
                let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
            }

            BrowserRequest::Unforward { port } => {
                let Some(_machine) = resolved.machine else {
                    let err = tempest_core::port_forward::AgentForwardError::NotHostWorktree;
                    let _ = reply.send(Err(BrowserError::new(
                        err.status(),
                        err.code(),
                        err.to_string(),
                    )));
                    return;
                };
                let found_id = self
                    .core
                    .read(cx)
                    .port_forwards
                    .find(&resolved.worktree, port)
                    .map(|f| f.id.clone());
                let Some(id) = found_id else {
                    let _ = reply.send(Err(BrowserError::not_found(
                        "forward_not_found",
                        format!("No active port forward for host port {port} in this worktree."),
                    )));
                    return;
                };
                let stopped = self.core.update(cx, |core, cx| core.stop_port_forward(&id, cx));
                let Some(fwd) = stopped else {
                    let _ = reply.send(Err(BrowserError::not_found(
                        "forward_not_found",
                        format!("No active port forward for host port {port} in this worktree."),
                    )));
                    return;
                };
                let resp = tempest_core::browser::protocol::UnforwardResponse {
                    host: fwd.machine,
                    remote_port: fwd.remote_port,
                    local_port: fwd.local_port,
                    stopped: true,
                };
                let _ = reply.send(Ok(serde_json::to_value(resp).unwrap_or_default()));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_agent_browser_tab(
        &mut self,
        caller: &ResolvedBrowserCaller,
        url: &str,
        persisted_url_override: Option<&str>,
        focus: bool,
        ephemeral: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<OpenedAgentTab, tempest_core::browser::protocol::BrowserError> {
        use tempest_core::browser::control::ControlState;
        use tempest_core::browser::protocol::BrowserError;

        let persisted_url = persisted_url_override.unwrap_or(url);
        let (
            tab_id,
            automation,
            repo_path,
            bookmarks_dir,
            downloads,
            captures_dir,
            allowed_endpoints,
        ) = self.core.update(cx, |core, cx| {
            let Some(tree) = core.trees.get(&caller.worktree).cloned() else {
                return Err(BrowserError::forbidden(
                    "worktree_not_found",
                    format!("Worktree '{}' is not open in Tempest.", caller.worktree),
                ));
            };

            let panes = tree.all_panes();
            let beside = caller.terminal_id.as_deref().and_then(|tid| {
                panes.iter().find(|p| !p.tabs.iter().any(|t| t.terminal_id.as_deref() == Some(tid)))
            });
            let Some(target_pane) = beside.or_else(|| panes.first()) else {
                return Err(BrowserError::new(500, "no_pane", "Worktree has no panes."));
            };
            let pane_id = target_pane.id.clone();
            let show_in_front = beside.is_some() || focus;

            let mut tab = PaneTab::new(PaneTabKind::Browser, "Agent Browser");
            tab.browser_url = Some(persisted_url.to_owned());
            tab.browser_isolated = Some(true);
            tab.browser_ephemeral = ephemeral;
            let tab_id = tab.id.clone();

            let updated = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                pane.tabs.push(tab.clone());
                if show_in_front {
                    pane.selected_tab_id = Some(tab.id.clone());
                }
                pane
            });
            core.trees.insert(caller.worktree.clone(), updated);
            core.save_tree(&caller.worktree, cx);

            let repo_path = core
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == caller.worktree)
                .map(|w| w.repo_path.clone());
            let allowed_endpoints = caller.machine.as_ref().map(|_| {
                core.port_forwards.allowed_loopback_endpoints_for_worktree(&caller.worktree)
            });
            Ok((
                tab_id,
                core.config.browser_automation.clone(),
                repo_path,
                core.paths.bookmarks_dir(),
                core.browser_downloads.clone(),
                core.paths.browser_captures_dir(),
                allowed_endpoints,
            ))
        })?;

        let control = ControlState::agent_driving(
            caller.agent_id.clone(),
            caller.agent_label.clone(),
            caller.worktree.clone(),
            ephemeral,
        );
        let wt_path = caller.worktree.clone();
        // On SSH host worktrees, install the confirmed active loopback scope
        // BEFORE initiating navigation so WebKit's `NavigationGate` and
        // `WKContentRuleList` allow the forwarded endpoint while confining all others.
        let view = if let Some(endpoints) = allowed_endpoints {
            let v =
                cx.new(|cx| BrowserView::new_agent("", control, automation, wt_path, window, cx));
            v.update(cx, |b, cx| {
                b.set_allowed_loopback_endpoints(Some(endpoints));
                if !url.is_empty() {
                    b.navigate_direct(url, window, cx);
                }
            });
            v
        } else {
            cx.new(|cx| BrowserView::new_agent(url, control, automation, wt_path, window, cx))
        };

        if let Some(repo_path) = repo_path {
            view.update(cx, |v, cx| v.set_bookmark_store(bookmarks_dir, repo_path, cx));
        }
        view.update(cx, |v, cx| {
            v.set_downloads(downloads, cx);
            v.set_captures_dir(captures_dir);
        });

        let load_rx = if url.eq_ignore_ascii_case("about:blank") {
            None
        } else {
            view.update(cx, |v, _| v.wait_for_load_receiver())
        };
        self.core.update(cx, |core, cx| {
            core.subscribe_browser(&view, tab_id.clone(), true, cx);
            core.browsers.insert(tab_id.clone(), view.clone());
            cx.notify();
        });
        cx.notify();
        let live = view.update(cx, |v, cx| v.hold_live(cx));
        Ok(OpenedAgentTab { tab_id, view, load_rx, live })
    }
}

/// In-memory capability grant for one `TEMPEST_BROWSER_TOKEN` minted by `AppView`.
#[derive(Clone, Debug)]
pub(super) struct BrowserTokenGrant {
    pub worktree: String,
    pub terminal_id: String,
    pub agent_id: Option<String>,
    pub agent_label: String,
}

struct OpenedAgentTab {
    tab_id: String,
    view: Entity<BrowserView>,
    load_rx: Option<futures::channel::oneshot::Receiver<Result<(), String>>>,
    /// Keeps the page running while it loads.
    live: crate::browser_view::AgentUseGuard,
}

struct ResolvedBrowserCaller {
    worktree: String,
    machine: Option<String>,
    agent_id: Option<String>,
    terminal_id: Option<String>,
    agent_label: String,
}

pub(super) fn default_agent_label_for(kind: &str) -> String {
    default_agent_label(Some(kind))
}

fn default_agent_label(kind: Option<&str>) -> String {
    match kind.map(|k| k.to_ascii_lowercase()).as_deref() {
        Some("claude") => "Claude".into(),
        Some("codex") => "Codex".into(),
        Some("pi") => "Pi".into(),
        Some("antigravity") => "Antigravity".into(),
        Some("vibe") => "Mistral Vibe".into(),
        _ => "Agent".into(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_lexical(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(rest) = trimmed.strip_prefix("/private/var/") {
            return format!("/var/{rest}");
        }
        if let Some(rest) = trimmed.strip_prefix("/private/tmp/") {
            return format!("/tmp/{rest}");
        }
        if trimmed == "/private/tmp" {
            return "/tmp".to_owned();
        }
    }
    trimmed.to_owned()
}

/// The kinds of tab whose content is a page.
fn is_page_tab(kind: PaneTabKind) -> bool {
    matches!(kind, PaneTabKind::Browser | PaneTabKind::MarkdownViewer | PaneTabKind::ImageViewer)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use std::collections::HashMap;
    use std::sync::Arc;

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use tempest_core::browser::pick::{Candidate, PickMessage, default_target};
    use tempest_core::pane::PaneTab;
    use tempest_core::types::PaneTabKind;

    use super::super::test_support::{app_on_repo, eventually};
    use super::super::{AppView, agents};
    use super::{AgentPost, pick_candidates};
    use crate::browser_view::{BrowserView, DownloadReply, PageEvent};

    /// A browser tab with no address, so nothing is asked of the network.
    /// (A test window has no page behind it either.)
    fn browser_tab(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Entity<BrowserView> {
        view.update_in(cx, |app, window, cx| app.run_command("new-browser", window, cx));
        eventually(cx, "the browser tab has its view", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 1)
        });
        view.read_with(cx, |app, cx| app.core.read(cx).browsers.values().next().unwrap().clone())
    }

    /// A navigation's failure, as the page tells of it now.
    fn failure(browser: &BrowserView, address: &str, code: i64) -> PageEvent {
        PageEvent::Failed {
            url: address.to_owned(),
            domain: "NSURLErrorDomain".to_owned(),
            code,
            detail: "A server with the specified hostname could not be found.".to_owned(),
            navigation: browser.navigation(),
        }
    }

    fn address_focused(browser: &Entity<BrowserView>, cx: &mut VisualTestContext) -> bool {
        browser.update_in(cx, |browser, window, cx| browser.address_is_focused(window, cx))
    }

    #[gpui_kit::test]
    fn a_browser_pane_has_its_own_keys(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        // A new tab waits in its address field, so the keys apply at once.
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));

        cx.simulate_keystrokes("cmd-=");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.1);
        cx.simulate_keystrokes("cmd-+");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.25);
        cx.simulate_keystrokes("cmd--");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.1);
        cx.simulate_keystrokes("cmd-0");
        assert_eq!(browser.read_with(cx, |browser, _| browser.zoom()), 1.);

        cx.simulate_keystrokes("cmd-f");
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));
        assert!(!address_focused(&browser, cx));
        // Escape in the bar puts it away, and the pane keeps the keyboard.
        cx.simulate_keystrokes("escape");
        assert!(!browser.read_with(cx, |browser, _| browser.find_is_open()));
        cx.simulate_keystrokes("cmd-g");
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));
        cx.simulate_keystrokes("cmd-l");
        assert!(address_focused(&browser, cx));
    }

    #[gpui_kit::test]
    fn cmd_shift_c_copies_browser_url_to_clipboard(cx: &mut TestAppContext) {
        use tempest_core::port_forward::ForwardState;

        let (scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));

        // On a blank tab with no URL, Cmd+Shift+C leaves the clipboard alone.
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some("before".into()));
        assert_eq!(view.read_with(cx, |app, cx| app.core.read(cx).notice.clone_text()), None);

        // Once a page is loaded, Cmd+Shift+C copies its URL and shows a notice.
        let url = "https://example.com/docs?q=1#top";
        browser.update_in(cx, |browser, window, cx| browser.navigate(url, window, cx));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(url.to_owned()));
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).notice.clone_text()).as_deref(),
            Some("Copied page address.")
        );

        // Typing draft text into the address bar does not change what Cmd+Shift+C copies.
        cx.simulate_keystrokes("cmd-l");
        cx.simulate_input("draft-not-submitted");
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("reset".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(url.to_owned()));

        // A refused URL is not copied.
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate("javascript:alert(1)", window, cx);
        });
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("keep".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some("keep".into()));

        // A failed navigation still copies the address that was attempted.
        let failed_url = "http://no-such-host.invalid/missing";
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate(failed_url, window, cx);
            browser.page_event(failure(browser, failed_url, -1003), window, cx);
        });
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(failed_url.to_owned())
        );

        // A suspended SSH forward copies its logical remote URL rather than about:blank.
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate_direct("http://127.0.0.1:18050/dash?x=1", window, cx);
            browser.set_forward_badge(
                Some(crate::browser_view::ForwardBadge {
                    forward_id: "fwd-1".into(),
                    host: "devbox".into(),
                    remote_port: 3000,
                    local_port: 18050,
                    state: ForwardState::Active,
                    warning: None,
                }),
                cx,
            );
            browser.suspend_for_forward_drop(window, cx);
        });
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("http://localhost:3000/dash?x=1".to_owned())
        );

        // Stopping a forward and requesting a different port copies the new offer URL,
        // not the stale suspended URL from the stopped forward.
        browser.update(cx, |browser, cx| {
            browser.set_forward_badge(None, cx);
            browser.show_forward_offer(
                "devbox".into(),
                4000,
                "http://localhost:4000/new".into(),
                cx,
            );
        });
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("http://localhost:4000/new".to_owned())
        );

        // A pending SSH forward offer over an about:blank tab copies its requested URL.
        view.update_in(cx, |app, window, cx| app.run_command("new-browser", window, cx));
        eventually(cx, "second browser tab exists", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 2)
        });
        let offer_browser = view.read_with(cx, |app, cx| {
            let tab_id = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            app.core.read(cx).browsers.get(&tab_id).unwrap().clone()
        });
        eventually(cx, "second browser address field has keyboard", |cx| {
            address_focused(&offer_browser, cx)
        });
        offer_browser.update_in(cx, |browser, window, cx| {
            browser.navigate("about:blank", window, cx);
            browser.show_forward_offer(
                "devbox".into(),
                3000,
                "http://localhost:3000/pending".into(),
                cx,
            );
        });
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("http://localhost:3000/pending".to_owned())
        );

        // A confined remote HTML tab copies its stored URL even after WebKit commits about:blank.
        let report_file = scratch.config.join("remote-report.html");
        std::fs::write(&report_file, "<h1>Report</h1>").unwrap();
        let report_url = format!("file://{}", report_file.display());
        offer_browser.update_in(cx, |browser, window, cx| {
            browser.update_confined_remote(&report_url, report_file.clone(), window, cx);
            let nav = browser.navigation();
            browser.page_event(
                PageEvent::Finished { url: "about:blank".into(), navigation: nav },
                window,
                cx,
            );
        });
        assert_eq!(
            offer_browser.read_with(cx, |browser, _| browser.url().to_owned()),
            "about:blank"
        );
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("stale".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(report_url));

        // Explicitly navigating that confined tab away to about:blank copies about:blank,
        // not the previous report URL.
        offer_browser.update_in(cx, |browser, window, cx| {
            browser.navigate("about:blank", window, cx);
            let nav = browser.navigation();
            browser.page_event(
                PageEvent::Finished { url: "about:blank".into(), navigation: nav },
                window,
                cx,
            );
        });
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("about:blank".to_owned())
        );

        // A markdown viewer tab is not a web browser, so Cmd+Shift+C does nothing.
        let doc = scratch.repo.join("README.md");
        std::fs::write(&doc, "# Hello\n").unwrap();
        let doc_str = doc.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| app.open_in_viewer(&doc_str, window, cx));
        eventually(cx, "markdown viewer opens", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 3)
        });
        let viewer = view.read_with(cx, |app, cx| {
            let tab_id = app.current_pane(cx).unwrap().selected_tab().unwrap().id.clone();
            app.core.read(cx).browsers.get(&tab_id).unwrap().clone()
        });
        // Focus the viewer's find bar so focus is inside the viewer's BrowserPane context.
        viewer.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(tempest_core::browser::ContextMenuAction::FindInPage),
                window,
                cx,
            );
        });
        assert!(viewer.read_with(cx, |browser, _| browser.find_is_open()));
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("untouched".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some("untouched".into()));

        // Outside a browser pane (e.g. in an editor tab), Cmd+Shift+C does not copy a browser URL.
        view.update_in(cx, |app, window, cx| {
            app.open_file(
                &doc_str,
                None,
                Some(tempest_core::pane::EditorType::BuiltIn),
                window,
                cx,
            );
        });
        eventually(cx, "editor tab is active", |cx| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx)
                    .and_then(|pane| pane.selected_tab())
                    .is_some_and(|tab| tab.kind == PaneTabKind::Editor)
            })
        });
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("editor-clip".into()));
        cx.simulate_keystrokes("cmd-shift-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("editor-clip".into())
        );
    }

    #[gpui_kit::test]
    fn reload_in_a_browser_pane_tries_a_failed_address_again(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));
        // A page that could not be reached is being shown.
        let address = "http://no-such-host.invalid/";
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, address, -1003), window, cx);
            // The page that says so arrives.
            browser.page_event(PageEvent::Committed { navigation: u64::MAX }, window, cx);
        });
        let failed = |cx: &mut VisualTestContext| {
            browser.read_with(cx, |browser, _| browser.failed_address().map(str::to_owned))
        };
        assert_eq!(failed(cx).as_deref(), Some(address));
        assert_eq!(browser.read_with(cx, |browser, _| browser.url().to_owned()), address);
        eventually(cx, "the tab remembers the address", |cx| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.browser_url.as_deref() == Some(address))
            })
        });
        // ⌘R tries the address again, here, rather than refreshing the
        // Git view as it does elsewhere in the app.
        cx.simulate_keystrokes("cmd-r");
        assert_eq!(failed(cx), None);
        assert_eq!(browser.read_with(cx, |browser, _| browser.url().to_owned()), address);
        // And any other page arriving ends the failure too.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, address, -1004), window, cx);
            browser.page_event(PageEvent::Committed { navigation: u64::MAX }, window, cx);
            browser.page_event(PageEvent::Committed { navigation: u64::MAX }, window, cx);
        });
        assert_eq!(failed(cx), None);
    }

    #[gpui_kit::test]
    fn an_error_that_is_no_failure_shows_nothing(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        browser.update_in(cx, |browser, window, cx| {
            // A load that was stopped, and one that became a download.
            for (domain, code) in [("NSURLErrorDomain", -999), ("WebKitErrorDomain", 102)] {
                browser.page_event(
                    PageEvent::Failed {
                        url: "http://127.0.0.1:1/".to_owned(),
                        domain: domain.to_owned(),
                        code,
                        detail: String::new(),
                        navigation: browser.navigation(),
                    },
                    window,
                    cx,
                );
            }
        });
        assert!(browser.read_with(cx, |browser, _| browser.failed_address().is_none()));
    }

    #[gpui_kit::test]
    fn a_failure_heard_late_does_not_take_the_place_of_a_newer_page(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let (gone, next) = ("http://no-such-host.invalid/", "http://127.0.0.1:1/next");
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate(gone, window, cx);
            // It fails, and before that is heard the user goes elsewhere.
            let late = failure(browser, gone, -1003);
            browser.navigate(next, window, cx);
            browser.page_event(late, window, cx);
        });
        browser.read_with(cx, |browser, _| {
            assert_eq!(browser.failed_address(), None);
            assert_eq!(browser.url(), next);
        });
        // The failure of what the pane is still going to is shown.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(failure(browser, next, -1004), window, cx);
        });
        assert_eq!(
            browser
                .read_with(cx, |browser, _| browser.failed_address().map(str::to_owned))
                .as_deref(),
            Some(next)
        );
    }

    #[gpui_kit::test]
    fn a_new_window_opens_where_it_is_if_it_is_a_page(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let ask = |address: &str, from: &str, cx: &mut VisualTestContext| {
            browser.update_in(cx, |browser, window, cx| {
                let (url, from) = (address.to_owned(), from.to_owned());
                browser.page_event(PageEvent::NewWindow { url, from, request: None }, window, cx);
                browser.url().to_owned()
            })
        };
        assert_eq!(ask("javascript:alert(1)", "http://127.0.0.1:1/", cx), "");
        assert_eq!(ask("file:///etc/passwd", "http://127.0.0.1:1/", cx), "");
        assert_eq!(ask("file:///tmp/b.html", "file:///tmp/a.html", cx), "file:///tmp/b.html");
        // The pane is showing a file now, but it is the frame that asks
        // that counts: a web page in a frame of it gets no file.
        assert_eq!(ask("file:///etc/passwd", "http://127.0.0.1:1/frame", cx), "file:///tmp/b.html");
        assert_eq!(ask("file:///etc/passwd", "about:srcdoc", cx), "file:///tmp/b.html");
        assert_eq!(ask("file:///etc/passwd", "", cx), "file:///tmp/b.html");
        let next = "http://127.0.0.1:1/next";
        assert_eq!(ask(next, "file:///tmp/b.html", cx), next);
    }

    /// Stands in for herdr-core: records what would have been typed, or
    /// refuses as a permission prompt would.
    #[derive(Default)]
    struct Recorder {
        posted: parking_lot::Mutex<Vec<(String, String, bool)>>,
        refuse: parking_lot::Mutex<Option<String>>,
    }

    impl AgentPost for Recorder {
        fn post(&self, id: &str, _: &str, text: &str, submit: bool) -> Result<(), String> {
            if let Some(why) = self.refuse.lock().clone() {
                return Err(why);
            }
            self.posted.lock().push((id.to_owned(), text.to_owned(), submit));
            Ok(())
        }
    }

    fn running(address: &str, state: &str) -> agents::Hosted {
        agents::Hosted {
            address: address.to_owned(),
            worktree: String::new(),
            kind: "claude".to_owned(),
            pid: None,
            state: Some(state.to_owned()),
            labelled_at: 0,
            turn: 0,
            seen_turn: 0,
            session: None,
            instance: None,
            created_ms: 0,
            notify_on_complete: true,
        }
    }

    /// Agent tabs behind the browser in its pane (not in front, so nothing
    /// is started for them), each running at the address given.
    fn agents_behind(view: &Entity<AppView>, cx: &mut VisualTestContext, agents: &[(&str, &str)]) {
        let agents: Vec<(String, String)> =
            agents.iter().map(|(id, address)| (id.to_string(), address.to_string())).collect();
        view.update(cx, |app, cx| {
            let (path, tree) =
                app.current_tree(cx).map(|(p, t)| (p.to_owned(), t.clone())).unwrap();
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            let tree = tree.updating_pane(&pane_id, &|pane| {
                let mut pane = pane.clone();
                for (id, _) in &agents {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, format!("Claude {id}"));
                    tab.terminal_id = Some(id.clone());
                    pane.tabs.push(tab);
                }
                pane
            });
            app.core.update(cx, |core, _| {
                core.trees.insert(path, tree);
                for (id, address) in &agents {
                    core.hosted.insert(id.clone(), running(address, "idle"));
                }
            });
        });
    }

    fn element_picked(html: &str) -> PageEvent {
        let message = serde_json::json!({
            "kind": "element",
            "url": "http://127.0.0.1:1/settings",
            "title": "Settings",
            "viewport": {"width": 1280, "height": 800},
            "rect": {"x": 10, "y": 20, "width": 142, "height": 36},
            "element": {
                "selector": "button.save",
                "tag": "button",
                "html": html,
                "text": "Save",
                "styles": {"display": "inline-flex", "padding": "8px 12px"}
            }
        });
        PageEvent::Picked(PickMessage::parse(&message.to_string()).unwrap())
    }

    fn recorder(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Arc<Recorder> {
        let recorder = Arc::new(Recorder::default());
        let post: Arc<dyn AgentPost> = recorder.clone();
        view.update(cx, |app, cx| app.core.update(cx, |core, _| core.pick_post = Some(post)));
        recorder
    }

    fn agents_offered(
        browser: &Entity<BrowserView>,
        cx: &mut VisualTestContext,
    ) -> (Vec<String>, Option<String>) {
        let (agents, target) =
            browser.read_with(cx, |browser, _| browser.pick_bar_agents()).unwrap();
        (agents.into_iter().map(|agent| agent.id).collect(), target)
    }

    #[gpui_kit::test]
    fn picking_starts_and_stops_with_its_key_and_escape(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let picking = |cx: &mut VisualTestContext| browser.read_with(cx, |b, _| b.is_picking());
        // Nothing to pick in a tab with no page.
        cx.simulate_keystrokes("cmd-shift-e");
        assert!(!picking(cx));
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate("http://127.0.0.1:1/", window, cx)
        });
        cx.simulate_keystrokes("cmd-shift-e");
        assert!(picking(cx));
        cx.simulate_keystrokes("cmd-shift-e");
        assert!(!picking(cx));
        cx.simulate_keystrokes("cmd-shift-e");
        cx.simulate_keystrokes("escape");
        assert!(!picking(cx));
        // A new page ends it, and so does the user giving up in the page.
        cx.simulate_keystrokes("cmd-shift-e");
        browser.update_in(cx, |b, window, cx| {
            b.page_event(PageEvent::Committed { navigation: u64::MAX }, window, cx)
        });
        assert!(!picking(cx));
        cx.simulate_keystrokes("cmd-shift-e");
        browser.update_in(cx, |b, window, cx| {
            b.page_event(PageEvent::Picked(PickMessage::Cancel), window, cx)
        });
        assert!(!picking(cx));
        assert!(browser.read_with(cx, |b, _| b.pick_bar_agents().is_none()));
    }

    #[gpui_kit::test]
    fn enter_sends_a_pick_and_shift_enter_pastes_it(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        agents_behind(&view, cx, &[("agent-a", "t1"), ("agent-b", "t2")]);
        let recorder = recorder(&view, cx);
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate("http://127.0.0.1:1/settings", window, cx);
            browser.page_event(element_picked("<button class=\"save\">Save</button>"), window, cx);
        });
        // The bar is open with the worktree's agents, the note has the
        // keyboard, and with none on screen the first is chosen.
        assert_eq!(
            agents_offered(&browser, cx),
            (vec!["agent-a".into(), "agent-b".into()], Some("agent-a".into()))
        );
        assert!(browser.update_in(cx, |b, window, cx| b.pick_note_is_focused(window, cx)));

        browser.update(cx, |browser, _| browser.choose_pick_agent("agent-b"));
        cx.simulate_input("Fix the padding");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the pick is sent", |_| recorder.posted.lock().len() == 1);
        let (id, text, submit) = recorder.posted.lock()[0].clone();
        assert_eq!((id.as_str(), submit), ("agent-b", true));
        assert!(
            text.starts_with(
                "[Browser pick from http://127.0.0.1:1/settings (viewport 1280×800), 1 annotation]"
            ),
            "{text}"
        );
        assert!(text.contains("#1 Element: button.save\nNote: Fix the padding\nHTML: <button class=\"save\">Save</button>"), "{text}");
        eventually(cx, "the bar closes", |cx| {
            browser.read_with(cx, |b, _| b.pick_bar_agents().is_none())
        });
        assert_eq!(
            view.read_with(cx, |app, cx| {
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text())
            })
            .as_deref(),
            Some("Sent the pick to Claude agent-b.")
        );

        // The next pick goes where the last one went, and ⇧Enter leaves
        // it in the prompt.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(element_picked("<b>x</b>"), window, cx);
        });
        assert_eq!(agents_offered(&browser, cx).1.as_deref(), Some("agent-b"));
        cx.simulate_keystrokes("shift-enter");
        eventually(cx, "the pick is pasted", |_| recorder.posted.lock().len() == 2);
        let (id, text, submit) = recorder.posted.lock()[1].clone();
        assert_eq!((id.as_str(), submit), ("agent-b", false));
        // A blank note is left out.
        assert!(!text.contains("Note:"), "{text}");
    }

    #[gpui_kit::test]
    fn a_refused_pick_keeps_its_note_to_send_again(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        agents_behind(&view, cx, &[("agent-a", "t1")]);
        let recorder = recorder(&view, cx);
        *recorder.refuse.lock() = Some("Claude is waiting at a prompt.".into());
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(element_picked("<b>x</b>"), window, cx);
        });
        cx.simulate_input("Make it bold");
        cx.simulate_keystrokes("enter");
        eventually(cx, "the refusal is shown", |cx| {
            browser.read_with(cx, |b, _| b.pick_bar_notice()).as_deref()
                == Some("Claude is waiting at a prompt.")
        });
        // Still open, still with the note; sent once the prompt is answered.
        *recorder.refuse.lock() = None;
        cx.simulate_keystrokes("enter");
        eventually(cx, "the pick is sent", |_| recorder.posted.lock().len() == 1);
        assert!(recorder.posted.lock()[0].1.contains("Note: Make it bold"));
    }

    #[gpui_kit::test]
    fn no_agent_means_nothing_is_sent(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let recorder = recorder(&view, cx);
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(element_picked("<b>x</b>"), window, cx);
        });
        assert_eq!(agents_offered(&browser, cx), (vec![], None));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(recorder.posted.lock().is_empty());
        let notice = browser.read_with(cx, |b, _| b.pick_bar_notice()).unwrap();
        assert!(notice.starts_with("No agent is running"), "{notice}");
        // Escape puts the bar away.
        cx.simulate_keystrokes("escape");
        assert!(browser.read_with(cx, |b, _| b.pick_bar_agents().is_none()));
    }

    #[gpui_kit::test]
    fn a_long_pick_names_its_full_capture_except_to_another_machine(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        agents_behind(&view, cx, &[("here", "t1"), ("there", "devbox/t4")]);
        let recorder = recorder(&view, cx);
        let long = format!("<ul>{}</ul>", "<li>row with some words</li>\n".repeat(200));
        let send_to = |agent: &str, cx: &mut VisualTestContext| {
            browser.update_in(cx, |browser, window, cx| {
                browser.page_event(element_picked(&long), window, cx);
                browser.choose_pick_agent(agent);
            });
            cx.simulate_keystrokes("enter");
        };
        send_to("here", cx);
        eventually(cx, "the pick is sent", |_| recorder.posted.lock().len() == 1);
        let text = recorder.posted.lock()[0].1.clone();
        let captures = scratch.config.join("browser-captures");
        let full = text.lines().last().unwrap().rsplit(": ").next().unwrap().to_owned();
        assert!(text.contains("Full capture (the above is shortened): "), "{text}");
        assert!(full.starts_with(&captures.to_string_lossy().into_owned()), "{full}");
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&full).unwrap()).unwrap();
        assert_eq!(saved["annotations"][0]["target"]["element"]["html"].as_str().unwrap(), long);

        send_to("there", cx);
        eventually(cx, "the pick is sent", |_| recorder.posted.lock().len() == 2);
        let text = recorder.posted.lock()[1].1.clone();
        assert!(
            text.contains("…")
                && !text.contains("Full capture")
                && !text.contains(&captures.to_string_lossy().into_owned()),
            "{text}"
        );
    }

    #[test]
    fn the_default_agent_is_the_one_beside_the_browser() {
        use tempest_core::pane::{Pane, PaneNode};
        let agent = |id: &str| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(id.to_owned());
            tab
        };
        let shell = PaneTab::new(PaneTabKind::Shell, "zsh");
        let mut browser = PaneTab::new(PaneTabKind::Browser, "Page");
        browser.browser_url = Some("http://127.0.0.1:1/".into());
        let browser_id = browser.id.clone();
        // [hidden agent, browser] | [shell in front of an agent] | [agent in front]
        let mut first = Pane::new(Some(agent("hidden")));
        first.tabs.push(browser.clone());
        first.selected_tab_id = Some(browser_id.clone());
        let mut second = Pane::new(Some(shell));
        second.tabs.push(agent("behind"));
        let third = Pane::new(Some(agent("shown")));
        let tree = PaneNode::split(
            vec![PaneNode::Leaf(first), PaneNode::Leaf(second), PaneNode::Leaf(third)],
            None,
        );
        let hosted: HashMap<String, agents::Hosted> = [
            ("hidden", running("t1", "idle")),
            ("behind", running("t2", "idle")),
            ("shown", running("machine/t3", "blocked")),
        ]
        .into_iter()
        .map(|(id, hosted)| (id.to_owned(), hosted))
        .collect();
        let found = pick_candidates(&tree, &browser_id, &hosted);
        let ids: Vec<&str> = found.iter().map(|(agent, _)| agent.id.as_str()).collect();
        assert_eq!(ids, ["hidden", "behind", "shown"]);
        let beside: Vec<Option<usize>> = found.iter().map(|(_, c)| c.beside).collect();
        assert_eq!(beside, [None, None, Some(2)]);
        let shown = &found[2].0;
        assert!(shown.remote);
        assert_eq!(shown.label, "Claude (waiting at a prompt)");
        let candidates: Vec<Candidate> = found.iter().map(|(_, c)| c.clone()).collect();
        assert_eq!(default_target(&candidates, Some("behind")), Some("shown"));
        // An agent that is not running is not offered.
        let mut fewer = hosted.clone();
        fewer.remove("shown");
        assert_eq!(pick_candidates(&tree, &browser_id, &fewer).len(), 2);
    }

    #[gpui_kit::test]
    fn a_download_is_saved_under_a_name_of_its_own_and_told_of(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let downloads = scratch.config.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("report.pdf"), "already here").unwrap();
        browser.update(cx, |browser, _| browser.set_downloads_dir(downloads.clone()));

        let answers: Rc<RefCell<Vec<Option<PathBuf>>>> = Rc::default();
        let ask = |id: usize, cx: &mut VisualTestContext| {
            let heard = answers.clone();
            let reply = DownloadReply::new(move |path: Option<&Path>| {
                heard.borrow_mut().push(path.map(Path::to_owned))
            });
            browser.update_in(cx, |browser, window, cx| {
                let suggested = "../report.pdf".to_owned();
                browser.page_event(PageEvent::DownloadAsked { id, suggested, reply }, window, cx);
            });
        };
        // Another pane is saving a file here already, under a name that
        // differs from the next one free only in its case.
        let elsewhere = tempest_core::browser::DownloadPlaces::shared().hold(
            &downloads,
            "REPORT (1).PDF",
            |path| path.exists(),
        );
        assert_eq!(elsewhere.path(), downloads.join("REPORT (1).PDF"));
        // Two at once, for a name that is taken: each gets its own.
        ask(1, cx);
        ask(2, cx);
        eventually(cx, "both downloads are answered", |_| answers.borrow().len() == 2);
        let mut places = answers.borrow().clone();
        places.sort();
        assert_eq!(
            places,
            [Some(downloads.join("report (2).pdf")), Some(downloads.join("report (3).pdf"))]
        );
        // A place is held until its download ends, and then is free.
        let held = |name: &str| {
            let place =
                tempest_core::browser::DownloadPlaces::shared()
                    .hold(&downloads, name, |path| path.exists());
            place.path() != downloads.join(name)
        };
        assert!(held("Report (2).pdf"));
        drop(elsewhere);
        assert!(!held("report (1).pdf"));
        assert_eq!(std::fs::read_to_string(downloads.join("report.pdf")).unwrap(), "already here");

        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::DownloadFinished(1), window, cx)
        });
        let notice = view
            .read_with(cx, |app, cx| {
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text())
            })
            .unwrap();
        assert!(notice.starts_with("Saved “report ("), "{notice}");
        assert!(notice.contains(&downloads.to_string_lossy().into_owned()), "{notice}");
        browser.update_in(cx, |browser, window, cx| {
            let detail = "The network connection was lost.".to_owned();
            browser.page_event(PageEvent::DownloadFailed { id: 2, detail }, window, cx)
        });
        let notice = view
            .read_with(cx, |app, cx| {
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text())
            })
            .unwrap();
        assert!(notice.starts_with("Could not download “report ("), "{notice}");
        assert!(!held("report (2).pdf") && !held("report (3).pdf"));
    }

    fn markdown_tab(
        scratch: &super::super::test_support::Scratch,
        view: &Entity<AppView>,
        cx: &mut VisualTestContext,
        name: &str,
        content: &str,
    ) -> Entity<BrowserView> {
        let path = scratch.repo.join(name);
        std::fs::write(&path, content).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| app.open_in_viewer(&path_str, window, cx));
        eventually(cx, "the markdown viewer has its view", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 1)
        });
        let browser = view
            .read_with(cx, |app, cx| app.core.read(cx).browsers.values().next().unwrap().clone());
        // Wait for the background render to write the HTML preview.
        let preview = scratch
            .config
            .join("markdown-previews")
            .join(format!("{}.html", tempest_core::worktree::stable_id(&path_str)));
        eventually(cx, "the markdown preview HTML is written", |_| preview.is_file());
        browser
    }

    fn md_selected_from(
        text: &str,
        source_line: Option<usize>,
        url: &str,
        is_main_frame: bool,
    ) -> PageEvent {
        let json = serde_json::json!({
            "kind": "markdown_selection",
            "text": text,
            "sourceLine": source_line,
        });
        PageEvent::MarkdownSelection {
            message: tempest_core::markdown::SelectionMessage::parse(&json.to_string()).unwrap(),
            url: url.to_owned(),
            is_main_frame,
        }
    }

    fn md_selected(browser: &BrowserView, text: &str, source_line: Option<usize>) -> PageEvent {
        let url = browser.markdown_preview_url().unwrap_or_default();
        md_selected_from(text, source_line, &url, true)
    }

    fn md_cleared(browser: &BrowserView) -> PageEvent {
        PageEvent::MarkdownSelection {
            message: tempest_core::markdown::SelectionMessage::parse(
                r#"{"kind":"markdown_selection_clear"}"#,
            )
            .unwrap(),
            url: browser.markdown_preview_url().unwrap_or_default(),
            is_main_frame: true,
        }
    }

    #[gpui_kit::test]
    fn markdown_viewer_remembers_where_its_own_page_was_scrolled(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = markdown_tab(&scratch, &view, cx, "notes.md", "# Notes\n\nBody.\n");
        let preview_url = browser.read_with(cx, |b, _| b.markdown_preview_url()).unwrap();
        let scrolled = |url: &str, is_main_frame: bool, line: usize| PageEvent::MarkdownScroll {
            anchor: tempest_core::markdown::ScrollAnchor::parse(&format!(
                r#"{{"kind":"markdown_scroll","line":{line},"text":"Body.","offset":-8,"y":120}}"#
            ))
            .unwrap(),
            url: url.to_owned(),
            is_main_frame,
        };
        assert_eq!(browser.read_with(cx, |b, _| b.markdown_scroll()), None);

        // Reports from a frame inside the page, or from another page, are not kept.
        browser.update_in(cx, |b, w, cx| {
            b.page_event(scrolled(&preview_url, false, 3), w, cx);
            b.page_event(scrolled("file:///elsewhere.html", true, 3), w, cx);
        });
        assert_eq!(browser.read_with(cx, |b, _| b.markdown_scroll()), None);

        // The page's own report is, and the latest one wins.
        browser.update_in(cx, |b, w, cx| {
            b.page_event(scrolled(&preview_url, true, 1), w, cx);
            b.page_event(scrolled(&format!("{preview_url}#notes"), true, 3), w, cx);
        });
        let kept = browser.read_with(cx, |b, _| b.markdown_scroll()).unwrap();
        assert_eq!((kept.line, kept.text.as_str(), kept.y), (Some(3), "Body.", 120.));
    }

    #[gpui_kit::test]
    fn markdown_selection_asks_agent_with_source_line_and_focuses_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = markdown_tab(
            &scratch,
            &view,
            cx,
            "guide.md",
            "# Guide\n\nIntro paragraph.\n\n```rust\nfn main() {}\n```\n",
        );
        // The rendered HTML preview carries source lines on blocks and code.
        let path_str = scratch.repo.join("guide.md").to_string_lossy().into_owned();
        let preview = scratch
            .config
            .join("markdown-previews")
            .join(format!("{}.html", tempest_core::worktree::stable_id(&path_str)));
        let html = std::fs::read_to_string(&preview).unwrap();
        assert!(html.contains("<h1 data-source-line=\"1\">Guide</h1>"), "{html}");
        assert!(html.contains("<p data-source-line=\"3\">Intro paragraph.</p>"), "{html}");
        assert!(html.contains("data-source-line=\"5\""), "{html}");

        agents_behind(&view, cx, &[("agent-a", "t1"), ("agent-b", "t2")]);
        let recorder = recorder(&view, cx);

        browser.update_in(cx, |browser, window, cx| {
            let ev = md_selected(browser, "fn main() {}", Some(5));
            browser.page_event(ev, window, cx);
        });
        // Selecting text opens the Ask bar without stealing focus (so ⌘C works).
        assert!(!browser.update_in(cx, |b, w, cx| b.markdown_question_is_focused(w, cx)));
        let (sel, agents, target) = browser.read_with(cx, |b, _| b.markdown_ask_state()).unwrap();
        assert_eq!(sel.text, "fn main() {}");
        assert_eq!(sel.source_line, Some(5));
        assert_eq!(
            agents.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["agent-a", "agent-b"]
        );
        assert_eq!(target.as_deref(), Some("agent-a"));

        // One-click Ask without typing a question matches tempest2's exact format.
        browser.update(cx, |browser, cx| {
            browser.choose_markdown_ask_agent("agent-b");
            browser.trigger_markdown_ask(true, cx);
        });
        eventually(cx, "the passage is sent", |_| recorder.posted.lock().len() == 1);
        let (id, text, submit) = recorder.posted.lock()[0].clone();
        assert_eq!((id.as_str(), submit), ("agent-b", true));
        assert_eq!(
            text,
            "Regarding this excerpt from `guide.md` (line 5):\n\n\"\"\"\nfn main() {}\n\"\"\"\n\n"
        );
        eventually(cx, "the Ask bar closes", |cx| {
            browser.read_with(cx, |b, _| b.markdown_ask_state().is_none())
        });
        // The chosen agent tab is brought forward, as in tempest2.
        let selected_terminal = view.read_with(cx, |app, cx| {
            app.current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
        });
        assert_eq!(selected_terminal.as_deref(), Some("agent-b"));

        // Switch back to the markdown viewer tab so its input receives keystrokes.
        view.update_in(cx, |app, window, cx| app.open_in_viewer(&path_str, window, cx));
        cx.run_until_parked();

        // Next selection defaults to the last agent used; typing a question and
        // pressing Shift+Enter pastes without submitting.
        browser.update_in(cx, |browser, window, cx| {
            let ev = md_selected(browser, "Intro paragraph.", Some(3));
            browser.page_event(ev, window, cx);
            browser.focus_markdown_question(window, cx);
        });
        assert_eq!(
            browser.read_with(cx, |b, _| b.markdown_ask_state()).unwrap().2.as_deref(),
            Some("agent-b")
        );
        cx.simulate_input("Clarify this?");
        cx.simulate_keystrokes("shift-enter");
        eventually(cx, "the passage is pasted", |_| recorder.posted.lock().len() == 2);
        let (id, text, submit) = recorder.posted.lock()[1].clone();
        assert_eq!((id.as_str(), submit), ("agent-b", false));
        assert_eq!(
            text,
            "Regarding this excerpt from `guide.md` (line 3):\n\n\"\"\"\nIntro paragraph.\n\"\"\"\n\nClarify this?"
        );
    }

    #[gpui_kit::test]
    fn markdown_selection_clear_and_refusal_and_provenance_behave_safely(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = markdown_tab(&scratch, &view, cx, "notes.md", "# Notes\n\nBody.\n");
        agents_behind(&view, cx, &[("agent-a", "t1")]);
        let recorder = recorder(&view, cx);

        // Selections from other origins or subframes are rejected.
        let preview_url = browser.read_with(cx, |b, _| b.markdown_preview_url()).unwrap();
        browser.update_in(cx, |b, w, cx| {
            b.page_event(md_selected_from("Forged", Some(1), "https://evil.example/", true), w, cx);
            b.page_event(md_selected_from("Subframe", Some(1), &preview_url, false), w, cx);
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_none()));

        // Selections from the preview URL with an in-document #fragment are accepted.
        let with_hash = format!("{preview_url}#notes");
        browser.update_in(cx, |b, w, cx| {
            b.page_event(md_selected_from("Body.", Some(3), &with_hash, true), w, cx);
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_some()));

        // Clearing selection closes the bar when no question was typed.
        browser.update_in(cx, |b, w, cx| {
            let ev = md_cleared(b);
            b.page_event(ev, w, cx);
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_none()));

        // Clearing selection pins the captured excerpt when the user typed a draft.
        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "Body.", Some(3));
            b.page_event(ev, w, cx);
            b.focus_markdown_question(w, cx);
        });
        cx.simulate_input("Draft question");
        browser.update_in(cx, |b, w, cx| {
            let ev = md_cleared(b);
            b.page_event(ev, w, cx);
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_some()));
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_is_pinned()));

        // Refusal keeps the bar open with the notice until retried.
        *recorder.refuse.lock() = Some("Claude is waiting at a prompt.".into());
        cx.simulate_keystrokes("enter");
        eventually(cx, "the refusal is shown", |cx| {
            browser.read_with(cx, |b, _| b.markdown_ask_notice()).as_deref()
                == Some("Claude is waiting at a prompt.")
        });
        *recorder.refuse.lock() = None;
        cx.simulate_keystrokes("enter");
        eventually(cx, "retry succeeds", |_| recorder.posted.lock().len() == 1);
        assert!(recorder.posted.lock()[0].1.ends_with("Draft question"));

        // Copy sanitizes control characters and C1 sequences before writing to clipboard.
        let path_str = scratch.repo.join("notes.md").to_string_lossy().into_owned();
        view.update_in(cx, |app, w, cx| app.open_in_viewer(&path_str, w, cx));
        cx.run_until_parked();
        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "Notes\x1b[201~evil\u{009b}2J", Some(1));
            b.page_event(ev, w, cx);
        });
        browser.update(cx, |b, cx| b.trigger_markdown_copy(cx));
        assert_eq!(
            browser.read_with(cx, |b, _| b.markdown_ask_notice()).as_deref(),
            Some("Copied.")
        );
        let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
        assert!(!copied.contains('\x1b') && !copied.contains('\u{009b}'), "{copied:?}");
        assert!(copied.contains("Notesevil"), "{copied:?}");

        // External link clicks in a markdown viewer open a browser tab instead of replacing it.
        browser.update_in(cx, |b, w, cx| {
            b.page_event(PageEvent::OpenLink("https://example.com/docs".into()), w, cx);
        });
        let opened_url = view.read_with(cx, |app, cx| {
            app.current_pane(cx).and_then(|p| p.selected_tab()).and_then(|t| t.browser_url.clone())
        });
        assert_eq!(opened_url.as_deref(), Some("https://example.com/docs"));

        // Reloading the page (Committed) clears any stale selection bar.
        browser.update_in(cx, |b, w, cx| {
            b.page_event(PageEvent::Committed { navigation: u64::MAX }, w, cx)
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_none()));
    }

    #[gpui_kit::test]
    fn markdown_ask_starts_claude_continue_and_retains_draft_on_missing_binary(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let (scratch, view, cx) = app_on_repo(cx);
        // When claude cannot be resolved, no tab is opened and the draft stays open.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some("/nonexistent/tempest-test-claude".into());
            });
        });
        let browser = markdown_tab(&scratch, &view, cx, "plan.md", "# Plan\n\nStep one.\n");

        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "Step one.\x1b[201~", Some(3));
            b.page_event(ev, w, cx);
        });
        let (_, agents, target) = browser.read_with(cx, |b, _| b.markdown_ask_state()).unwrap();
        assert!(agents.is_empty());
        assert_eq!(target, None);

        // Shift+Enter (paste) with no running agent does not start a new tab.
        browser.update(cx, |b, cx| b.trigger_markdown_ask(false, cx));
        let notice = browser.read_with(cx, |b, _| b.markdown_ask_notice()).unwrap();
        assert!(notice.contains("No agent is running"), "{notice}");

        // Enter with missing claude binary reports error in the bar and creates no Claude tab.
        browser.update(cx, |b, cx| b.trigger_markdown_ask(true, cx));
        eventually(cx, "missing claude error is shown", |cx| {
            browser
                .read_with(cx, |b, _| b.markdown_ask_notice())
                .is_some_and(|n| n.contains("claude") || n.contains("nonexistent"))
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_some()));
        let tab_kind = view.read_with(cx, |app, cx| {
            app.current_pane(cx).and_then(|p| p.selected_tab()).unwrap().kind
        });
        assert_eq!(tab_kind, PaneTabKind::MarkdownViewer);

        // Point claude_path at a stand-in script that atomically records its arguments and exits.
        let args_file = scratch.config.join("claude-args.txt");
        let args_tmp = scratch.config.join("claude-args.txt.tmp");
        let fake_claude = scratch.config.join("fake-claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" > '{}' && mv '{}' '{}'\n",
                args_tmp.display(),
                args_tmp.display(),
                args_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.claude_path = Some(fake_claude.to_string_lossy().into_owned());
            });
        });

        // Retry succeeds: opens a new Claude tab with resume=true (`-c`) and sanitized prompt.
        browser.update(cx, |b, cx| b.trigger_markdown_ask(true, cx));
        eventually(cx, "claude tab is created", |cx| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx)
                    .and_then(|p| p.selected_tab())
                    .is_some_and(|t| t.kind == PaneTabKind::Claude && t.resume)
            })
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_none()));

        let (claude_tab_id, claude_terminal_id) = view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).unwrap();
            (tab.id.clone(), tab.terminal_id.clone().expect("claude terminal id"))
        });
        eventually(cx, "fake claude recorded its arguments", |cx| {
            if args_file.is_file() {
                return true;
            }
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                if let Some(error) = core.tab_errors.get(&claude_tab_id) {
                    panic!("failed to start stand-in claude: {error}");
                }
                if let Some(term_view) = core
                    .terminals
                    .iter()
                    .find(|((_, id), _)| id == &claude_terminal_id)
                    .map(|(_, tv)| tv)
                    && let Some(exit) = term_view.read(cx).exit_code()
                    && !args_file.is_file()
                {
                    let snapshot = term_view.read(cx).terminal().snapshot();
                    let text: String =
                        snapshot.runs.iter().map(|run| run.text.as_str()).collect();
                    panic!(
                        "stand-in claude exited ({exit:?}) without publishing args file; terminal output: {text:?}"
                    );
                }
            });
            false
        });
        let raw = std::fs::read(&args_file).unwrap();
        let args: Vec<String> = raw
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == "-c"), "expected -c in {args:?}");
        assert_eq!(
            args.last().map(String::as_str),
            Some(
                "Regarding this excerpt from `plan.md` (line 3):\n\n\"\"\"\nStep one.\n\"\"\"\n\n"
            )
        );
    }

    #[gpui_kit::test]
    fn markdown_ask_claude_launch_runs_through_login_interactive_shell(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;
        if !tempest_core::shell::is_zsh(tempest_core::shell::login_shell()) {
            eprintln!("skipped: the login shell is not zsh, which ZDOTDIR is for");
            return;
        }

        let (scratch, view, cx) = app_on_repo(cx);
        let zdotdir = scratch.config.join("zdotdir");
        std::fs::create_dir_all(&zdotdir).unwrap();
        std::fs::write(zdotdir.join(".zprofile"), "export TEMPEST_ZPROFILE_OK=from-zprofile\n")
            .unwrap();
        std::fs::write(zdotdir.join(".zshrc"), "export TEMPEST_ZSHRC_OK=from-zshrc\n").unwrap();

        let out_file = scratch.config.join("login-claude-out.txt");
        let out_tmp = scratch.config.join("login-claude-out.txt.tmp");
        let fake_claude = scratch.config.join("fake-login-claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nprintf '%s|%s|' \"$TEMPEST_ZPROFILE_OK\" \"$TEMPEST_ZSHRC_OK\" > '{}' && printf '%s\\0' \"$@\" >> '{}' && mv '{}' '{}'\n",
                out_tmp.display(),
                out_tmp.display(),
                out_tmp.display(),
                out_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.test_zdotdir = Some(zdotdir);
                core.config.claude_path = Some(fake_claude.to_string_lossy().into_owned());
            });
        });

        let browser = markdown_tab(&scratch, &view, cx, "guide.md", "# Guide\n\nCheck login.\n");
        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "Check login.", Some(3));
            b.page_event(ev, w, cx);
        });
        browser.update(cx, |b, cx| b.trigger_markdown_ask(true, cx));

        eventually(cx, "claude tab is created", |cx| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx)
                    .and_then(|p| p.selected_tab())
                    .is_some_and(|t| t.kind == PaneTabKind::Claude && t.resume)
            })
        });
        let (claude_tab_id, claude_terminal_id) = view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).and_then(|p| p.selected_tab()).unwrap();
            (tab.id.clone(), tab.terminal_id.clone().expect("claude terminal id"))
        });
        eventually(cx, "real zsh -lic launched stand-in claude", |cx| {
            if out_file.is_file() {
                return true;
            }
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                if let Some(error) = core.tab_errors.get(&claude_tab_id) {
                    panic!("failed to start stand-in claude: {error}");
                }
                if let Some(term_view) = core
                    .terminals
                    .iter()
                    .find(|((_, id), _)| id == &claude_terminal_id)
                    .map(|(_, tv)| tv)
                    && let Some(exit) = term_view.read(cx).exit_code()
                    && !out_file.is_file()
                {
                    let snapshot = term_view.read(cx).terminal().snapshot();
                    let text: String =
                        snapshot.runs.iter().map(|run| run.text.as_str()).collect();
                    panic!(
                        "stand-in claude exited ({exit:?}) without publishing output; terminal: {text:?}"
                    );
                }
            });
            false
        });
        let raw = std::fs::read(&out_file).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("from-zprofile|from-zshrc|"),
            "expected real zsh -lic to source .zprofile and .zshrc, got {text:?}"
        );
        assert!(text.contains("-c\0"), "expected -c flag in {text:?}");
    }

    #[gpui_kit::test]
    fn stale_markdown_ask_callback_does_not_overwrite_newer_selection(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let browser = markdown_tab(&scratch, &view, cx, "doc.md", "# Doc\n\nOne.\n\nTwo.\n");
        agents_behind(&view, cx, &[("agent-a", "t1")]);

        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "One.", Some(3));
            b.page_event(ev, w, cx);
        });
        // Simulate a newer selection replacing the bar before an old request finishes.
        browser.update_in(cx, |b, w, cx| {
            let ev = md_selected(b, "Two.", Some(5));
            b.page_event(ev, w, cx);
            // Stale completion and stale error from request 1 must be ignored.
            b.markdown_ask_sent(1, Some("agent-a"), Ok(()), cx);
            b.markdown_ask_sent(1, Some("agent-a"), Err("stale failure".into()), cx);
        });
        let (sel, _, _) = browser.read_with(cx, |b, _| b.markdown_ask_state()).unwrap();
        assert_eq!(sel.text, "Two.");
        assert_eq!(browser.read_with(cx, |b, _| b.markdown_ask_notice()), None);
    }

    #[gpui_kit::test]
    fn plain_browser_tab_ignores_markdown_selection_events(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        browser.update_in(cx, |b, w, cx| {
            b.page_event(
                md_selected_from("Should be ignored", Some(1), "https://example.com/", true),
                w,
                cx,
            );
        });
        assert!(browser.read_with(cx, |b, _| b.markdown_ask_state().is_none()));
    }

    #[gpui_kit::test]
    fn escape_in_the_page_closes_the_find_bar(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        eventually(cx, "the address field has the keyboard", |cx| address_focused(&browser, cx));

        // Open find bar, then move focus back to the address field so the bar
        // itself does not have focus.
        cx.simulate_keystrokes("cmd-f");
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));
        cx.simulate_keystrokes("cmd-l");
        assert!(address_focused(&browser, cx));
        // Escape from the page closes the find bar.
        browser
            .update_in(cx, |browser, window, cx| browser.page_event(PageEvent::Escape, window, cx));
        assert!(!browser.read_with(cx, |browser, _| browser.find_is_open()));

        // Escape in the page when the find bar is already closed is a no-op.
        browser
            .update_in(cx, |browser, window, cx| browser.page_event(PageEvent::Escape, window, cx));
        assert!(!browser.read_with(cx, |browser, _| browser.find_is_open()));

        // Escape when the pane chrome has focus also closes the find bar.
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_keystrokes("cmd-l");
        cx.simulate_keystrokes("escape");
        assert!(!browser.read_with(cx, |browser, _| browser.find_is_open()));
    }

    #[derive(Default)]
    struct OpenerRecorder {
        opened: parking_lot::Mutex<Vec<(PathBuf, String, bool)>>,
        fail_with: parking_lot::Mutex<Option<String>>,
    }

    impl super::DownloadOpener for OpenerRecorder {
        fn open(&self, root: &Path, name: &str, reveal: bool) -> Result<(), String> {
            if let Some(error) = self.fail_with.lock().clone() {
                return Err(error);
            }
            self.opened.lock().push((root.to_owned(), name.to_owned(), reveal));
            Ok(())
        }
    }

    #[gpui_kit::test]
    fn downloads_list_records_files_across_tabs_and_opens_or_reveals_them(cx: &mut TestAppContext) {
        use tempest_core::browser::{ContextMenuAction, DownloadStatus};

        let (scratch, view, cx) = app_on_repo(cx);
        let first = browser_tab(&view, cx);
        let downloads = scratch.config.join("downloads-list");
        std::fs::create_dir_all(&downloads).unwrap();
        first.update(cx, |browser, _| browser.set_downloads_dir(downloads.clone()));

        let opener = Arc::new(OpenerRecorder::default());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.download_opener = Some(opener.clone() as Arc<dyn super::DownloadOpener>);
            });
        });

        let saved: Rc<RefCell<Option<PathBuf>>> = Rc::default();
        let heard = saved.clone();
        let reply = DownloadReply::new(move |path: Option<&Path>| {
            *heard.borrow_mut() = path.map(Path::to_owned);
        });
        first.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::DownloadAsked { id: 10, suggested: "archive.tar.gz".into(), reply },
                window,
                cx,
            );
        });
        eventually(cx, "download destination chosen", |_| saved.borrow().is_some());
        let path = saved.borrow().clone().unwrap();
        assert_eq!(path, downloads.join("archive.tar.gz"));

        // While in progress, it appears in the list as InProgress.
        let entries = first.read_with(cx, |browser, cx| browser.download_entries(cx));
        assert_eq!(entries.len(), 1);
        let entry_id = entries[0].id;
        assert_eq!(entries[0].name, "archive.tar.gz");
        assert_eq!(entries[0].path().as_deref(), Some(path.as_path()));
        assert_eq!(entries[0].status, DownloadStatus::InProgress);

        // Clicking Open before it finishes does nothing.
        first.update(cx, |browser, cx| browser.open_download_for_test(entry_id, false, cx));
        cx.run_until_parked();
        assert!(opener.opened.lock().is_empty());

        // Once finished, it updates to Finished and is visible from a second browser tab too.
        first.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::DownloadFinished(10), window, cx);
        });
        view.update_in(cx, |app, window, cx| app.run_command("new-browser", window, cx));
        eventually(cx, "second browser tab exists", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 2)
        });
        let second = view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).unwrap().selected_tab().unwrap();
            app.core.read(cx).browsers[&tab.id].clone()
        });
        let entries = second.read_with(cx, |browser, cx| browser.download_entries(cx));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, DownloadStatus::Finished);

        // Open and Reveal re-read the entry by ID and pass (root, name) to the opener.
        second.update(cx, |browser, cx| browser.open_download_for_test(entry_id, false, cx));
        eventually(cx, "open ran", |_| opener.opened.lock().len() == 1);
        second.update(cx, |browser, cx| browser.open_download_for_test(entry_id, true, cx));
        eventually(cx, "reveal ran", |_| opener.opened.lock().len() == 2);
        assert_eq!(
            *opener.opened.lock(),
            [
                (downloads.clone(), "archive.tar.gz".into(), false),
                (downloads.clone(), "archive.tar.gz".into(), true),
            ]
        );

        // A missing file reports an error notice.
        *opener.fail_with.lock() = Some("“archive.tar.gz” is no longer there.".into());
        second.update(cx, |browser, cx| {
            browser.open_download_for_test(entry_id, false, cx);
        });
        eventually(cx, "error notice shown", |cx| {
            view.read_with(cx, |app, cx| {
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text()).as_deref()
                    == Some("“archive.tar.gz” is no longer there.")
            })
        });

        // Context menu "Downloads" opens the Downloads panel, and Escape closes it.
        second.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(ContextMenuAction::ShowDownloads),
                window,
                cx,
            );
        });
        assert!(second.read_with(cx, |browser, _| browser.downloads_is_open()));
        eventually(cx, "address focused", |cx| address_focused(&second, cx));
        cx.simulate_keystrokes("escape");
        assert!(!second.read_with(cx, |browser, _| browser.downloads_is_open()));
    }

    #[gpui_kit::test]
    fn closing_a_tab_settles_its_in_progress_download(cx: &mut TestAppContext) {
        use tempest_core::browser::DownloadStatus;

        let (scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        let downloads = scratch.config.join("downloads-close");
        std::fs::create_dir_all(&downloads).unwrap();
        browser.update(cx, |browser, _| browser.set_downloads_dir(downloads.clone()));

        let saved: Rc<RefCell<Option<PathBuf>>> = Rc::default();
        let heard = saved.clone();
        let reply = DownloadReply::new(move |path: Option<&Path>| {
            *heard.borrow_mut() = path.map(Path::to_owned);
        });
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::DownloadAsked { id: 99, suggested: "big.iso".into(), reply },
                window,
                cx,
            );
        });
        eventually(cx, "download started", |_| saved.borrow().is_some());

        // Close the browser tab while the download is still in progress.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        eventually(cx, "download settled as failed", |cx| {
            view.read_with(cx, |app, cx| {
                let history = app.core.read(cx).browser_downloads.read(cx);
                !history.has_in_progress()
                    && history
                        .entries()
                        .first()
                        .is_some_and(|e| e.status == DownloadStatus::Failed("Tab closed.".into()))
            })
        });
    }

    #[gpui_kit::test]
    fn context_menu_actions_open_tabs_copy_url_and_toggle_tools(cx: &mut TestAppContext) {
        use tempest_core::browser::ContextMenuAction;

        let (_scratch, view, cx) = app_on_repo(cx);
        let browser = browser_tab(&view, cx);
        browser.update_in(cx, |browser, window, cx| {
            browser.navigate("http://127.0.0.1:1/page", window, cx);
        });

        // Copy Page Address writes the captured menu URL to the clipboard.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(ContextMenuAction::CopyPageUrl(
                    "http://127.0.0.1:1/page".into(),
                )),
                window,
                cx,
            );
        });
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("http://127.0.0.1:1/page".to_owned())
        );

        // Find in Page opens the find bar.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::ContextAction(ContextMenuAction::FindInPage), window, cx);
        });
        assert!(browser.read_with(cx, |browser, _| browser.find_is_open()));

        // Pick Element starts picking.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(ContextMenuAction::PickElement),
                window,
                cx,
            );
        });
        assert!(browser.read_with(cx, |browser, _| browser.is_picking()));

        // Open Link in Default Browser opens externally.
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(ContextMenuAction::OpenLinkInDefaultBrowser(
                    "https://example.com/ext".into(),
                )),
                window,
                cx,
            );
        });
        assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/ext"));

        // Open Link in New Tab adds a new browser tab in the same pane with that URL.
        let before_tabs = view.read_with(cx, |app, cx| app.current_pane(cx).unwrap().tabs.len());
        browser.update_in(cx, |browser, window, cx| {
            browser.page_event(
                PageEvent::ContextAction(ContextMenuAction::OpenLinkInNewTab(
                    "https://example.com/newtab".into(),
                )),
                window,
                cx,
            );
        });
        let after_tab = view.read_with(cx, |app, cx| {
            let pane = app.current_pane(cx).unwrap();
            assert_eq!(pane.tabs.len(), before_tabs + 1);
            pane.selected_tab().unwrap().clone()
        });
        assert_eq!(after_tab.kind, PaneTabKind::Browser);
        assert_eq!(after_tab.browser_url.as_deref(), Some("https://example.com/newtab"));
    }

    #[gpui_kit::test]
    fn markdown_viewer_context_menu_edits_and_finds(cx: &mut TestAppContext) {
        use tempest_core::browser::ContextMenuAction;

        let (scratch, view, cx) = app_on_repo(cx);
        let doc = scratch.repo.join("README.md");
        std::fs::write(&doc, "# Hello\n").unwrap();
        let doc_str = doc.to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| app.open_in_viewer(&doc_str, window, cx));
        eventually(cx, "markdown viewer opens", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.len() == 1)
        });
        let viewer = view
            .read_with(cx, |app, cx| app.core.read(cx).browsers.values().next().unwrap().clone());

        viewer.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::ContextAction(ContextMenuAction::FindInPage), window, cx);
        });
        assert!(viewer.read_with(cx, |browser, _| browser.find_is_open()));
        viewer.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::Escape, window, cx);
        });
        assert!(!viewer.read_with(cx, |browser, _| browser.find_is_open()));

        viewer.update_in(cx, |browser, window, cx| {
            browser.page_event(PageEvent::ContextAction(ContextMenuAction::EditFile), window, cx);
        });
        eventually(cx, "editor tab opened for markdown file", |cx| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx)
                    .and_then(|pane| pane.selected_tab())
                    .is_some_and(|tab| tab.kind == PaneTabKind::Editor)
            })
        });
    }

    // ---- Agent → Browser harness tests -------------------------------------

    struct MockDriver {
        valid_refs: std::sync::Mutex<std::collections::HashSet<String>>,
        actions: std::sync::Mutex<Vec<String>>,
    }

    impl MockDriver {
        fn new() -> Self {
            Self {
                valid_refs: std::sync::Mutex::new(["e1".to_owned(), "e2".to_owned()].into()),
                actions: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl crate::browser_view::AgentPageDriver for MockDriver {
        fn snapshot(
            &self,
            _selector: Option<&str>,
            _interactive_only: bool,
        ) -> Result<
            tempest_core::browser::snapshot::RawDomSnapshot,
            tempest_core::browser::protocol::BrowserError,
        > {
            Ok(tempest_core::browser::snapshot::RawDomSnapshot {
                tree: "- button \"Save\" [ref=e1]\n- textbox \"Name\" [ref=e2]".into(),
                ref_count: 2,
                truncated: false,
                viewport_width: 1280,
                viewport_height: 800,
                has_visible_content: true,
                next_ref_id: Some(3),
            })
        }

        fn click(
            &self,
            element_ref: Option<&str>,
            selector: Option<&str>,
            _x: Option<f64>,
            _y: Option<f64>,
        ) -> Result<String, tempest_core::browser::protocol::BrowserError> {
            if let Some(r) = element_ref
                && !self.valid_refs.lock().unwrap().contains(r)
            {
                return Err(tempest_core::browser::protocol::BrowserError::not_found(
                    "stale_ref",
                    tempest_core::browser::snapshot::stale_ref_message(r),
                ));
            }
            let target = element_ref.or(selector).unwrap_or("point");
            self.actions.lock().unwrap().push(format!("click:{target}"));
            Ok(format!("Clicked {target}"))
        }

        fn type_text(
            &self,
            element_ref: Option<&str>,
            selector: Option<&str>,
            text: &str,
            clear: bool,
            submit: bool,
        ) -> Result<String, tempest_core::browser::protocol::BrowserError> {
            let target = element_ref.or(selector).unwrap_or("unknown");
            self.actions
                .lock()
                .unwrap()
                .push(format!("type:{target}:{text}:clear={clear}:submit={submit}"));
            Ok(format!("Typed into {target}"))
        }

        fn press(
            &self,
            key: &str,
            element_ref: Option<&str>,
        ) -> Result<String, tempest_core::browser::protocol::BrowserError> {
            self.actions.lock().unwrap().push(format!("press:{key}:{element_ref:?}"));
            Ok(format!("Pressed {key}"))
        }

        fn wait(
            &self,
            selector: Option<&str>,
            text: Option<&str>,
            network_idle: bool,
        ) -> Result<String, tempest_core::browser::protocol::BrowserError> {
            Ok(selector
                .map(|s| format!("selector:{s}"))
                .or_else(|| text.map(|t| format!("text:{t}")))
                .unwrap_or_else(|| if network_idle { "network_idle".into() } else { "ok".into() }))
        }

        fn eval(
            &self,
            expression: &str,
        ) -> Result<String, tempest_core::browser::protocol::BrowserError> {
            Ok(serde_json::json!({ "expr": expression }).to_string())
        }

        fn screenshot_png(
            &self,
        ) -> Result<(Vec<u8>, u32, u32), tempest_core::browser::protocol::BrowserError> {
            // Minimal valid 2x2 non-single-color PNG encoded via `image`.
            let mut img = image::RgbaImage::new(2, 2);
            img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
            img.put_pixel(1, 1, image::Rgba([0, 0, 255, 255]));
            let mut png = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            Ok((png, 2, 2))
        }
    }

    fn send_browser_rpc_with_peer(
        view: &Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
        caller: tempest_core::browser::protocol::BrowserCaller,
        peer_ancestry: Vec<u32>,
        request: tempest_core::browser::protocol::BrowserRequest,
    ) -> Result<serde_json::Value, tempest_core::browser::protocol::BrowserError> {
        let (tx, mut rx) = futures::channel::oneshot::channel();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        view.update_in(cx, |app, window, cx| {
            app.handle_browser_rpc(
                crate::browser_server::IncomingBrowserRpc {
                    caller,
                    caller_canon_path: None,
                    peer_ancestry,
                    remote_identity: None,
                    request,
                    reply: tx,
                    cancelled,
                },
                window,
                cx,
            );
        });
        let mut answer = None;
        eventually(cx, "browser RPC replies", |_| {
            if let Ok(Some(res)) = rx.try_recv() {
                answer = Some(res);
            }
            answer.is_some()
        });
        answer.unwrap()
    }

    fn send_browser_rpc(
        view: &Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
        caller: tempest_core::browser::protocol::BrowserCaller,
        request: tempest_core::browser::protocol::BrowserRequest,
    ) -> Result<serde_json::Value, tempest_core::browser::protocol::BrowserError> {
        send_browser_rpc_with_peer(view, cx, caller, Vec::new(), request)
    }

    #[gpui_kit::test]
    fn agent_drives_browser_with_origin_policy_worktree_scoping_and_handoff(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::browser::console::ConsoleFilter;
        use tempest_core::browser::control::ControlStateKind;
        use tempest_core::browser::protocol::{
            BrowserCaller, BrowserRequest, HandoffOutcome, NavigateTarget, OpenResponse,
            RequestUserResponse, ScreenshotResponse, SnapshotResponse, TabsResponse,
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.repo.to_string_lossy().into_owned();

        // Seed a known agent in `hosted` + mint its capability token + open a user-owned browser tab.
        let user_tab = browser_tab(&view, cx);
        let user_tab_id =
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.keys().next().unwrap().clone());
        let _ = user_tab;
        let token_1 = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    "agent-1".into(),
                    crate::app_view::agents::Hosted {
                        address: "t1".into(),
                        worktree: worktree.clone(),
                        kind: "claude".into(),
                        pid: Some(41001),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        notify_on_complete: true,
                    },
                );
                core.mint_browser_token(
                    worktree.clone(),
                    "agent-1".into(),
                    "claude",
                    "Claude".into(),
                )
            })
        });
        let caller = BrowserCaller {
            agent_id: Some("agent-1".into()),
            agent_kind: Some("claude".into()),
            worktree_path: Some(worktree.clone()),
            auth_token: Some(token_1.clone()),
            via_mcp: true,
            ..Default::default()
        };

        // 0. Unauthenticated callers (missing token / forged agent_id / dropped agent_id) are refused.
        let unauth_empty = send_browser_rpc(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree.clone()), ..Default::default() },
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(unauth_empty.code, "unauthorized");

        let forged_id = send_browser_rpc(
            &view,
            cx,
            BrowserCaller {
                agent_id: Some("agent-1".into()),
                worktree_path: Some(worktree.clone()),
                ..Default::default()
            },
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(forged_id.code, "unauthorized");

        // Token bound to agent-1 cannot claim a different worktree.
        let swapped_wt = send_browser_rpc(
            &view,
            cx,
            BrowserCaller {
                agent_id: Some("agent-1".into()),
                worktree_path: Some("/tmp/other-worktree".into()),
                auth_token: Some(token_1.clone()),
                via_mcp: true,
                ..Default::default()
            },
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(swapped_wt.code, "cross_worktree_forbidden");

        // 1. User-owned tab denies agent access AND is omitted from browser_tabs.
        let initial_tabs: TabsResponse = serde_json::from_value(
            send_browser_rpc(&view, cx, caller.clone(), BrowserRequest::Tabs {}).unwrap(),
        )
        .unwrap();
        assert!(initial_tabs.tabs.is_empty(), "UserOwned tabs must not appear in browser_tabs");

        let denied = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Snapshot {
                tab_id: user_tab_id.clone(),
                selector: None,
                max_depth: None,
                interactive_only: false,
            },
        )
        .unwrap_err();
        assert_eq!(denied.code, "tab_not_authorized");

        // 2. Non-local origin is denied by default on browser_open.
        let blocked_open = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Open {
                url: "https://example.com/admin".into(),
                focus: false,
                ephemeral: false,
            },
        )
        .unwrap_err();
        assert_eq!(blocked_open.code, "origin_not_allowed");

        // 3. Local dev origin opens an isolated AgentDriving tab.
        let opened: OpenResponse = serde_json::from_value(
            send_browser_rpc(
                &view,
                cx,
                caller.clone(),
                BrowserRequest::Open {
                    url: "http://localhost:3000/app".into(),
                    focus: false,
                    ephemeral: false,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(opened.control_state, ControlStateKind::AgentDriving);
        let tab_id = opened.tab_id.clone();

        // Attach MockDriver to the newly opened agent BrowserView.
        let driver = Arc::new(MockDriver::new());
        let agent_browser =
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.get(&tab_id).unwrap().clone());
        agent_browser.update(cx, |b, _| b.test_driver = Some(driver.clone()));

        // Feed a console error & failed fetch via the console ingestion path.
        agent_browser.update(cx, |b, _| {
            b.ingest_console_json(r#"{"kind":"console","level":"error","text":"boom"}"#);
            b.ingest_console_json(
                r#"{"kind":"failedRequest","method":"GET","url":"http://localhost:3000/api","status":500}"#,
            );
        });

        // 4. Snapshot, click, stale ref, type, press, wait, console, eval, screenshot.
        let snap: SnapshotResponse = serde_json::from_value(
            send_browser_rpc(
                &view,
                cx,
                caller.clone(),
                BrowserRequest::Snapshot {
                    tab_id: tab_id.clone(),
                    selector: None,
                    max_depth: None,
                    interactive_only: false,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(snap.ref_count, 2);
        assert_eq!(snap.unread_console_errors, 1);
        assert_eq!(snap.unread_failed_requests, 1);

        send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Click {
                tab_id: tab_id.clone(),
                element_ref: Some("e1".into()),
                selector: None,
                x: None,
                y: None,
            },
        )
        .unwrap();
        let stale = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Click {
                tab_id: tab_id.clone(),
                element_ref: Some("e99".into()),
                selector: None,
                x: None,
                y: None,
            },
        )
        .unwrap_err();
        assert_eq!(stale.code, "stale_ref");

        send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Type {
                tab_id: tab_id.clone(),
                element_ref: Some("e2".into()),
                selector: None,
                text: "Alice".into(),
                clear: true,
                submit: true,
            },
        )
        .unwrap();

        let shot: ScreenshotResponse = serde_json::from_value(
            send_browser_rpc(
                &view,
                cx,
                caller.clone(),
                BrowserRequest::Screenshot {
                    tab_id: tab_id.clone(),
                    element_ref: None,
                    selector: None,
                    rect: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(shot.mime_type, "image/png");
        assert!(!shot.data_base64.is_empty());
        assert!(Path::new(&shot.path).is_file());

        let console: tempest_core::browser::protocol::ConsoleResponse = serde_json::from_value(
            send_browser_rpc(
                &view,
                cx,
                caller.clone(),
                BrowserRequest::Console {
                    tab_id: tab_id.clone(),
                    level: ConsoleFilter::All,
                    since: None,
                    clear: false,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(console.entries.len(), 1);
        assert_eq!(console.failed_requests.len(), 1);

        // Eval works on localhost by default.
        send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Eval { tab_id: tab_id.clone(), expression: "1 + 1".into() },
        )
        .unwrap();

        // 5. Cross-worktree agent is forbidden from listing/touching this worktree's tab,
        // even when identified solely via kernel LOCAL_PEERPID ancestry.
        let token_other = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    "agent-other".into(),
                    crate::app_view::agents::Hosted {
                        address: "t2".into(),
                        worktree: "/tmp/other-worktree".into(),
                        kind: "codex".into(),
                        pid: Some(42002),
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms: 0,
                        notify_on_complete: true,
                    },
                );
                core.mint_browser_token(
                    "/tmp/other-worktree".into(),
                    "agent-other".into(),
                    "codex",
                    "Codex".into(),
                )
            })
        });
        let other_caller = BrowserCaller {
            agent_id: Some("agent-other".into()),
            worktree_path: Some("/tmp/other-worktree".into()),
            auth_token: Some(token_other),
            via_mcp: true,
            ..Default::default()
        };
        // Even if agent-other drops all env vars and tries to claim `worktree`,
        // its kernel peer PID ancestry binds it strictly to `/tmp/other-worktree`.
        let pid_spoof = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree.clone()), ..Default::default() },
            vec![42099, 42002],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(pid_spoof.code, "cross_worktree_forbidden");

        let cross = send_browser_rpc(
            &view,
            cx,
            other_caller.clone(),
            BrowserRequest::Click {
                tab_id: tab_id.clone(),
                element_ref: Some("e1".into()),
                selector: None,
                x: None,
                y: None,
            },
        )
        .unwrap_err();
        assert_eq!(cross.code, "cross_worktree_forbidden");
        let other_tabs: TabsResponse = serde_json::from_value(
            send_browser_rpc(&view, cx, other_caller, BrowserRequest::Tabs {}).unwrap(),
        )
        .unwrap();
        assert!(other_tabs.tabs.is_empty());

        // 6. Unilateral Take over locks out the agent, redacts browser_tabs metadata, and pauses console capture.
        agent_browser.update_in(cx, |b, w, cx| b.take_over(w, cx));
        let locked_tabs: TabsResponse = serde_json::from_value(
            send_browser_rpc(&view, cx, caller.clone(), BrowserRequest::Tabs {}).unwrap(),
        )
        .unwrap();
        assert_eq!(locked_tabs.tabs.len(), 1);
        assert_eq!(locked_tabs.tabs[0].control_state, ControlStateKind::UserDriving);
        assert_eq!(locked_tabs.tabs[0].url, "", "URL must be redacted during UserDriving");
        assert_eq!(locked_tabs.tabs[0].title, "", "Title must be redacted during UserDriving");

        let locked = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Snapshot {
                tab_id: tab_id.clone(),
                selector: None,
                max_depth: None,
                interactive_only: false,
            },
        )
        .unwrap_err();
        assert_eq!(locked.code, "user_driving");

        // Console capture is paused during UserDriving.
        agent_browser.update(cx, |b, _| {
            b.ingest_console_json(r#"{"kind":"console","level":"error","text":"oauth secret"}"#);
        });
        // Handback on a local file:// URL must be refused and keep UserDriving!
        agent_browser.update_in(cx, |b, w, cx| {
            b.navigate("file:///etc/hosts", w, cx);
            b.hand_back(cx);
        });
        assert!(
            agent_browser.read_with(cx, |b, _| b.control_state().is_user_driving()),
            "hand_back on file:// must keep UserDriving"
        );
        // Navigate back to localhost and hand back -> resumes AgentDriving without recording paused log.
        agent_browser.update_in(cx, |b, w, cx| {
            b.navigate("http://localhost:3000/", w, cx);
            b.hand_back(cx);
        });
        let console_after: tempest_core::browser::protocol::ConsoleResponse =
            serde_json::from_value(
                send_browser_rpc(
                    &view,
                    cx,
                    caller.clone(),
                    BrowserRequest::Console {
                        tab_id: tab_id.clone(),
                        level: ConsoleFilter::All,
                        since: None,
                        clear: false,
                    },
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(console_after.entries.len(), 1, "secret log during UserDriving was dropped");

        // 7. browser_request_user refuses file:// URLs, and promotes ONLY the landing http(s) origin.
        let file_handoff_err = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::RequestUser {
                tab_id: tab_id.clone(),
                reason: "Inspect local file".into(),
                url: Some("file:///etc/passwd".into()),
                timeout_secs: Some(30),
            },
        )
        .unwrap_err();
        assert_eq!(file_handoff_err.code, "invalid_request");

        let (handoff_tx, mut handoff_rx) = futures::channel::oneshot::channel();
        view.update_in(cx, |app, window, cx| {
            app.handle_browser_rpc(
                crate::browser_server::IncomingBrowserRpc {
                    caller: caller.clone(),
                    caller_canon_path: None,
                    peer_ancestry: Vec::new(),
                    remote_identity: None,
                    request: BrowserRequest::RequestUser {
                        tab_id: tab_id.clone(),
                        reason: "Log in to staging".into(),
                        url: Some("https://accounts.google.com/o/oauth2?code=secret123".into()),
                        timeout_secs: Some(30),
                    },
                    reply: handoff_tx,
                    cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
                window,
                cx,
            );
        });
        eventually(cx, "tab enters UserDriving", |cx| {
            agent_browser.read_with(cx, |b, _| b.control_state().is_user_driving())
        });
        // Enumeration during OAuth handoff MUST NOT leak callback query params!
        let handoff_tabs: TabsResponse = serde_json::from_value(
            send_browser_rpc(&view, cx, caller.clone(), BrowserRequest::Tabs {}).unwrap(),
        )
        .unwrap();
        assert_eq!(handoff_tabs.tabs[0].url, "");
        assert!(!handoff_tabs.tabs[0].url.contains("secret123"));
        // Simulate user landing on staging.myapp.com after OAuth and clicking Hand back.
        agent_browser.update_in(cx, |b, w, cx| {
            b.navigate("https://staging.myapp.com/dashboard", w, cx);
            b.hand_back(cx);
        });
        let mut handoff_answer = None;
        eventually(cx, "handoff RPC resolves", |_| {
            if let Ok(Some(res)) = handoff_rx.try_recv() {
                handoff_answer = Some(res);
            }
            handoff_answer.is_some()
        });
        let handoff: RequestUserResponse =
            serde_json::from_value(handoff_answer.unwrap().unwrap()).unwrap();
        assert_eq!(handoff.outcome, HandoffOutcome::HandedBack);
        assert_eq!(handoff.allowed_origins_added, vec!["https://staging.myapp.com".to_owned()]);

        // Navigating within staging.myapp.com now succeeds, while accounts.google.com is still denied!
        send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Navigate {
                tab_id: tab_id.clone(),
                target: NavigateTarget::Url { url: "https://staging.myapp.com/settings".into() },
            },
        )
        .unwrap();
        let idp_denied = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Navigate {
                tab_id: tab_id.clone(),
                target: NavigateTarget::Url { url: "https://accounts.google.com/o/oauth2".into() },
            },
        )
        .unwrap_err();
        assert_eq!(idp_denied.code, "origin_not_allowed");

        // Eval on remote origin is denied by default even when the origin is allowed for navigation!
        let remote_eval_denied = send_browser_rpc(
            &view,
            cx,
            caller.clone(),
            BrowserRequest::Eval { tab_id: tab_id.clone(), expression: "document.cookie".into() },
        )
        .unwrap_err();
        assert_eq!(remote_eval_denied.code, "eval_not_allowed");

        // 8. Disabling mcpTools.browserControl refuses ALL browser RPCs (MCP and CLI alike).
        view.update(cx, |app, cx| {
            app.change_config(
                |cfg| {
                    cfg.mcp_tools.get_or_insert_with(Default::default).browser_control =
                        Some(false);
                },
                cx,
            );
        });
        let disabled =
            send_browser_rpc(&view, cx, caller.clone(), BrowserRequest::Tabs {}).unwrap_err();
        assert_eq!(disabled.code, "tool_disabled");
        let disabled_no_id = send_browser_rpc(
            &view,
            cx,
            BrowserCaller {
                worktree_path: Some(worktree.clone()),
                auth_token: Some(token_1),
                via_mcp: false,
                ..Default::default()
            },
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(disabled_no_id.code, "tool_disabled");

        // Re-enable and verify Stop permanently revokes control AND redacts browser_tabs.
        view.update(cx, |app, cx| {
            app.change_config(
                |cfg| {
                    cfg.mcp_tools.get_or_insert_with(Default::default).browser_control = Some(true);
                },
                cx,
            );
        });
        agent_browser.update(cx, |b, cx| b.stop_agent(cx));
        let revoked_tabs: TabsResponse = serde_json::from_value(
            send_browser_rpc(&view, cx, caller.clone(), BrowserRequest::Tabs {}).unwrap(),
        )
        .unwrap();
        assert_eq!(revoked_tabs.tabs[0].control_state, ControlStateKind::Revoked);
        assert_eq!(revoked_tabs.tabs[0].url, "");
        let revoked =
            send_browser_rpc(&view, cx, caller, BrowserRequest::Close { tab_id }).unwrap_err();
        assert_eq!(revoked.code, "tab_revoked");
    }

    #[gpui_kit::test]
    fn restored_isolated_agent_tab_never_falls_back_to_user_owned_default_store(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::browser::control::ControlStateKind;

        let (_scratch, view, cx) = app_on_repo(cx);
        let mut isolated_tab = PaneTab::new(PaneTabKind::Browser, "Restored Agent");
        isolated_tab.browser_url = Some("http://localhost:3000/dashboard".into());
        isolated_tab.browser_isolated = Some(true);
        let tab_id = isolated_tab.id.clone();

        view.update_in(cx, |app, window, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            app.add_tab(&pane_id, isolated_tab, window, cx);
        });

        let browser =
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.get(&tab_id).unwrap().clone());
        let state_kind = browser.read_with(cx, |b, _| b.control_state().kind());
        assert_eq!(
            state_kind,
            ControlStateKind::Revoked,
            "Restored isolated agent tab must stay isolated (Revoked), never UserOwned/defaultDataStore"
        );
        assert!(browser.read_with(cx, |b, _| b.control_state().is_isolated_agent_tab()));
    }

    #[gpui_kit::test]
    fn mutable_herdr_label_drift_handoff_privacy_pixel_budget_and_revocation(
        cx: &mut TestAppContext,
    ) {
        use std::collections::BTreeMap;
        use tempest_core::browser::protocol::{
            BrowserCaller, BrowserRequest, CaptureRect, HandoffOutcome, OpenResponse,
            RequestUserResponse,
        };
        use tempest_hc::HcTerminal;
        use tempest_hc::labels;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.repo.to_string_lossy().into_owned();

        // 1. Seed trusted binding from Tempest's own layout/launch record, then
        // adopt terminal `agent-drift` via herdr-core snapshot in `worktree`.
        let make_hc = |addr: &str, tid: &str, pid: u32, wt: &str| HcTerminal {
            address: addr.into(),
            state: "live".into(),
            pid: Some(pid),
            labels: BTreeMap::from([
                (labels::OWNER.into(), "1".into()),
                (labels::TERMINAL.into(), tid.into()),
                (labels::WORKTREE.into(), wt.into()),
                (labels::KIND.into(), "claude".into()),
            ]),
            ..Default::default()
        };
        let tok = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let tok = core.mint_browser_token(
                    worktree.clone(),
                    "agent-drift".into(),
                    "claude",
                    "Claude".into(),
                );
                core.apply_hosted_snapshot(
                    vec![make_hc("t99", "agent-drift", 55100, &worktree)],
                    cx,
                );
                tok
            })
        });
        let caller = BrowserCaller {
            agent_id: Some("agent-drift".into()),
            worktree_path: Some(worktree.clone()),
            auth_token: Some(tok.clone()),
            via_mcp: true,
            ..Default::default()
        };

        // Open an isolated agent tab on localhost.
        let opened: OpenResponse = serde_json::from_value(
            send_browser_rpc_with_peer(
                &view,
                cx,
                caller.clone(),
                vec![55105, 55100],
                BrowserRequest::Open {
                    url: "http://localhost:3000/".into(),
                    focus: true,
                    ephemeral: false,
                },
            )
            .unwrap(),
        )
        .unwrap();
        let tab_id = opened.tab_id;
        let agent_browser =
            view.read_with(cx, |app, cx| app.core.read(cx).browsers.get(&tab_id).unwrap().clone());
        agent_browser.update(cx, |b, _| b.test_driver = Some(Arc::new(MockDriver::new())));

        // 2. Oversized screenshot rect is rejected before native capture.
        let huge_err = send_browser_rpc_with_peer(
            &view,
            cx,
            caller.clone(),
            vec![55105, 55100],
            BrowserRequest::Screenshot {
                tab_id: tab_id.clone(),
                element_ref: None,
                selector: None,
                rect: Some(CaptureRect { x: 0.0, y: 0.0, width: 5000.0, height: 5000.0 }),
            },
        )
        .unwrap_err();
        assert_eq!(huge_err.code, "invalid_request");

        // 3. Running eval taints the document; Take over disposes of the evaluated
        // document AND rejects stale-epoch evals. Also verify that an explicit
        // same-document `#fragment` handoff still disposes of an eval-tainted document!
        send_browser_rpc_with_peer(
            &view,
            cx,
            caller.clone(),
            vec![55105, 55100],
            BrowserRequest::Eval { tab_id: tab_id.clone(), expression: "1 + 1".into() },
        )
        .unwrap();
        let stale_epoch = agent_browser.read_with(cx, |b, _| b.control_epoch());
        assert_eq!(
            agent_browser.read_with(cx, |b, _| b.last_disposed_eval_target().map(str::to_owned)),
            None
        );
        agent_browser.update_in(cx, |b, w, cx| b.take_over(w, cx));
        assert_eq!(
            agent_browser.read_with(cx, |b, _| b.last_disposed_eval_target().map(str::to_owned)),
            Some("http://localhost:3000/".to_owned()),
            "Take over after browser_eval must dispose of the evaluated document"
        );
        let stale_eval = agent_browser
            .update(cx, |b, cx| b.call_agent_eval("1+1", stale_epoch, None, cx))
            .unwrap_err();
        assert_eq!(stale_eval.code, "user_driving");
        agent_browser.update_in(cx, |b, w, cx| {
            b.navigate("http://localhost:3000/", w, cx);
            b.hand_back(cx);
        });
        // Eval again, then hand off to a same-document `#fragment` URL: must STILL dispose!
        send_browser_rpc_with_peer(
            &view,
            cx,
            caller.clone(),
            vec![55105, 55100],
            BrowserRequest::Eval { tab_id: tab_id.clone(), expression: "2 + 2".into() },
        )
        .unwrap();
        let _frag_rx = agent_browser
            .update_in(cx, |b, w, cx| {
                b.begin_user_handoff(
                    "Jump to anchor".into(),
                    Some("http://localhost:3000/#same-doc-fragment".into()),
                    w,
                    cx,
                )
            })
            .unwrap();
        assert_eq!(
            agent_browser.read_with(cx, |b, _| b.last_disposed_eval_target().map(str::to_owned)),
            Some("http://localhost:3000/#same-doc-fragment".to_owned()),
            "Same-document fragment handoff must still dispose of an eval-tainted document"
        );
        agent_browser.update_in(cx, |b, w, cx| {
            b.navigate("http://localhost:3000/", w, cx);
            b.hand_back(cx);
        });

        // 4. Handoff Cancel NEVER discloses live OAuth callback URL or title!
        let (tx_cancel, mut rx_cancel) = futures::channel::oneshot::channel();
        view.update_in(cx, |app, window, cx| {
            app.handle_browser_rpc(
                crate::browser_server::IncomingBrowserRpc {
                    caller: caller.clone(),
                    caller_canon_path: None,
                    peer_ancestry: vec![55105, 55100],
                    remote_identity: None,
                    request: BrowserRequest::RequestUser {
                        tab_id: tab_id.clone(),
                        reason: "Sign in".into(),
                        url: Some("https://accounts.google.com/o/oauth2?code=secret999".into()),
                        timeout_secs: Some(30),
                    },
                    reply: tx_cancel,
                    cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                },
                window,
                cx,
            );
        });
        eventually(cx, "handoff enters UserDriving", |cx| {
            agent_browser.read_with(cx, |b, _| b.control_state().is_user_driving())
        });
        agent_browser.update(cx, |b, cx| b.cancel_handoff(cx));
        let mut cancel_ans = None;
        eventually(cx, "cancel handoff resolves", |_| {
            if let Ok(Some(res)) = rx_cancel.try_recv() {
                cancel_ans = Some(res);
            }
            cancel_ans.is_some()
        });
        let cancel_resp: RequestUserResponse =
            serde_json::from_value(cancel_ans.unwrap().unwrap()).unwrap();
        assert_eq!(cancel_resp.outcome, HandoffOutcome::Cancelled);
        assert_eq!(cancel_resp.url, "", "Cancel must not leak private OAuth URL");
        assert_eq!(cancel_resp.title, "", "Cancel must not leak private title");

        // 5. Simulate mutable herdr-core WORKTREE label mutation across a new snapshot:
        // caller MUST be rejected with cross_worktree_forbidden instead of pivoting worktrees!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(
                    vec![make_hc("t99", "agent-drift", 55100, "/tmp/hijacked-worktree")],
                    cx,
                );
            });
        });
        let drift_err = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller {
                worktree_path: Some("/tmp/hijacked-worktree".into()),
                ..Default::default()
            },
            vec![55105, 55100],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(drift_err.code, "cross_worktree_forbidden");

        // 6. Terminal replacement (same terminal_id under a new herdr-core address)
        // revokes the prior terminal's capability token!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.apply_hosted_snapshot(
                    vec![make_hc("t100", "agent-drift", 55200, &worktree)],
                    cx,
                );
            });
        });
        let replaced_tok =
            send_browser_rpc(&view, cx, caller, BrowserRequest::Tabs {}).unwrap_err();
        assert_eq!(replaced_tok.code, "unauthorized");

        // 7. Full restart + adoption + render + legacy upgrade scenario:
        // - `agent-restart` has explicit positive GUI-launch provenance
        //   (`gui_launched_terminal = true`), persisted to `SessionStateStore`.
        //   Its first snapshot carries a mutated WORKTREE label -> cross_worktree_forbidden.
        // - `agent-legacy-stray` is a pre-change/upgrade session record deserialized
        //   from JSON with NO provenance field (`guiLaunchedTerminal` absent -> `None`),
        //   still running in `herdr-core`! It MUST fail closed (`unauthorized`) on first
        //   restart, after `ensure_worktree_tree` + `save_tree` + `terminal_for`, AND
        //   on a second restart!
        // - `agent-stranger` arrives unverified, is adopted (`adopt_created`), saved,
        //   and rendered (`terminal_for`) -> MUST stay `unauthorized` before and after restart!
        view.update(cx, |app, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
            app.core.update(cx, |core, cx| {
                let mut saved_tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                saved_tab.terminal_id = Some("agent-restart".into());
                saved_tab.gui_launched_terminal = true;
                let updated = core.trees.get(&worktree).unwrap().updating_pane(&pane_id, &|p| {
                    let mut p = p.clone();
                    p.tabs.push(saved_tab.clone());
                    p
                });
                core.trees.insert(worktree.clone(), updated);
                core.save_tree(&worktree, cx);

                // Inject a pre-change/legacy session tab JSON (NO `guiLaunchedTerminal` field!)
                // directly into the persisted `SessionStateStore`, simulating an upgrade with
                // a still-running previously adopted terminal.
                let legacy_tab: tempest_core::pane::PaneTabState =
                    serde_json::from_value(serde_json::json!({
                        "kind": "claude",
                        "label": "Legacy Stray",
                        "terminalId": "agent-legacy-stray"
                    }))
                    .expect("legacy pre-change PaneTabState JSON must deserialize");
                assert_eq!(legacy_tab.gui_launched_terminal, None);
                if let Some(session) = core.session.as_mut()
                    && let Some(mut state) = session.pane_state(&worktree).cloned()
                {
                    if let tempest_core::pane::PaneNodeState::Leaf { ref mut pane } = state {
                        pane.tabs.push(legacy_tab);
                    }
                    session.save_pane_state(&worktree, state);
                }

                // Simulate fresh startup: `self.trees` is empty before `ensure_worktree_tree`.
                core.trees.clear();
                core.trusted_terminal_worktrees.clear();
                core.browser_tokens.clear();
                if let Some(session) = core.session.take() {
                    core.seed_trusted_terminal_worktrees_from_session(&session);
                    core.session = Some(session);
                }
                let legacy_hc = make_hc("t199", "agent-legacy-stray", 56050, &worktree);
                let stranger_hc = make_hc("t201", "agent-stranger", 56200, &worktree);
                core.running.insert("agent-legacy-stray".into(), legacy_hc.clone());
                core.apply_hosted_snapshot(
                    vec![
                        legacy_hc,
                        make_hc("t200", "agent-restart", 56100, "/tmp/hijacked-before-restart"),
                        stranger_hc.clone(),
                    ],
                    cx,
                );
                // Restore & re-save the worktree tree (which reattaches `agent-legacy-stray`),
                // adopt `agent-stranger`, and render/attach BOTH via `terminal_for`!
                core.ensure_worktree_tree(&worktree, cx);
                core.adopt_created("agent-stranger", stranger_hc, cx);

                let legacy_restored = core
                    .trees
                    .get(&worktree)
                    .unwrap()
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.terminal_id.as_deref() == Some("agent-legacy-stray"))
                    .cloned()
                    .expect("legacy stray tab should restore while live");
                assert!(
                    !legacy_restored.gui_launched_terminal,
                    "legacy pre-change tab without provenance must remain untrusted across load/save"
                );
                let _ = core.terminal_for(&legacy_restored, &worktree, cx);
                assert!(
                    !core.trusted_terminal_worktrees.contains_key("agent-legacy-stray"),
                    "attaching a legacy pre-change terminal must NEVER mint a trusted worktree pin"
                );

                let adopted_tab = core
                    .trees
                    .get(&worktree)
                    .unwrap()
                    .all_panes()
                    .into_iter()
                    .flat_map(|p| p.tabs.iter())
                    .find(|t| t.terminal_id.as_deref() == Some("agent-stranger"))
                    .cloned()
                    .expect("stranger tab should be adopted");
                assert!(
                    !adopted_tab.gui_launched_terminal,
                    "adopted tab must NOT carry positive GUI-launch provenance"
                );
                let _ = core.terminal_for(&adopted_tab, &worktree, cx);
                assert!(
                    !core.trusted_terminal_worktrees.contains_key("agent-stranger"),
                    "rendering/attaching an adopted tab must NEVER mint a trusted worktree pin"
                );
            });
        });
        let restart_mismatch = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller {
                worktree_path: Some("/tmp/hijacked-before-restart".into()),
                ..Default::default()
            },
            vec![56105, 56100],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(restart_mismatch.code, "cross_worktree_forbidden");

        let legacy_first_restart = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree.clone()), ..Default::default() },
            vec![56055, 56050],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(legacy_first_restart.code, "unauthorized");

        let unverified_adoption = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree.clone()), ..Default::default() },
            vec![56205, 56200],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(unverified_adoption.code, "unauthorized");

        // 8. Second restart after BOTH the legacy stray tab and newly adopted tab
        // were re-saved to `SessionStateStore`: missing positive provenance stays
        // `None`/`false` across restarts so BOTH remain denied!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trees.clear();
                core.trusted_terminal_worktrees.clear();
                if let Some(session) = core.session.take() {
                    core.seed_trusted_terminal_worktrees_from_session(&session);
                    core.session = Some(session);
                }
                core.apply_hosted_snapshot(
                    vec![
                        make_hc("t199", "agent-legacy-stray", 56050, &worktree),
                        make_hc("t201", "agent-stranger", 56200, &worktree),
                    ],
                    cx,
                );
            });
        });
        let legacy_second_restart = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree.clone()), ..Default::default() },
            vec![56055, 56050],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(legacy_second_restart.code, "unauthorized");

        let post_restart_stranger = send_browser_rpc_with_peer(
            &view,
            cx,
            BrowserCaller { worktree_path: Some(worktree), ..Default::default() },
            vec![56205, 56200],
            BrowserRequest::Tabs {},
        )
        .unwrap_err();
        assert_eq!(post_restart_stranger.code, "unauthorized");
    }

    #[gpui_kit::test]
    fn clicking_terminal_url_opens_browser_tab_in_single_split_maximized_and_run_panes(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::test_support::app_on_repo;
        use crate::terminal_view::TerminalViewEvent;
        use tempest_core::pane::PaneNode;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();

        // 1. Single pane: clicking a URL in the terminal opens a Browser tab in
        // front in that pane (not hidden in the background with an agent notice).
        let (pane1_id, term_id) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tree = core.trees.get(&worktree).expect("worktree tree");
            let pane = tree.all_panes()[0];
            let tab = pane.selected_tab().expect("initial shell tab");
            (pane.id.clone(), tab.terminal_id.clone().expect("terminal id"))
        });

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &worktree,
                    &term_id,
                    &TerminalViewEvent::OpenUrl {
                        url: "https://example.com/single".into(),
                        in_pane: true,
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.notice.is_none(), "should not show agent-page background notice");
            let tree = core.trees.get(&worktree).unwrap();
            let pane = tree.find_pane(&pane1_id).unwrap();
            let selected = pane.selected_tab().expect("selected tab");
            assert_eq!(selected.kind, PaneTabKind::Browser);
            assert_eq!(selected.label, "Browser");
            assert_eq!(selected.browser_url.as_deref(), Some("https://example.com/single"));
        });

        // 2. Split panes: clicking a URL in pane1 opens the Browser tab in front
        // in the sibling pane so the terminal stays visible beside it.
        let pane2 =
            tempest_core::pane::Pane::new(Some(PaneTab::new(PaneTabKind::Shell, "Shell 2")));
        let pane2_id = pane2.id.clone();
        view.update_in(cx, |app, window, cx| {
            let tree = app.core.read(cx).trees.get(&worktree).unwrap().clone();
            let split = PaneNode::Split {
                id: "split-url-test".into(),
                children: vec![tree, PaneNode::Leaf(pane2)],
                ratios: vec![0.5, 0.5],
            };
            app.set_tree(split, window, cx);
        });
        cx.run_until_parked();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &worktree,
                    &term_id,
                    &TerminalViewEvent::OpenUrl {
                        url: "https://example.com/split".into(),
                        in_pane: true,
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tree = core.trees.get(&worktree).unwrap();
            let second = tree.find_pane(&pane2_id).unwrap();
            let selected = second.selected_tab().expect("selected tab in sibling pane");
            assert_eq!(selected.kind, PaneTabKind::Browser);
            assert_eq!(selected.browser_url.as_deref(), Some("https://example.com/split"));
        });

        // 3. Maximized terminal pane: clicking a URL opens the Browser tab in
        // front in the maximized pane rather than in the hidden sibling pane.
        view.update(cx, |app, _| {
            app.maximized_panes.insert(worktree.clone(), pane1_id.clone());
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.on_terminal_event(
                    &worktree,
                    &term_id,
                    &TerminalViewEvent::OpenUrl {
                        url: "https://example.com/maximized".into(),
                        in_pane: true,
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tree = core.trees.get(&worktree).unwrap();
            let first = tree.find_pane(&pane1_id).unwrap();
            let selected = first.selected_tab().expect("selected tab in maximized pane");
            assert_eq!(selected.kind, PaneTabKind::Browser);
            assert_eq!(selected.browser_url.as_deref(), Some("https://example.com/maximized"));
        });

        // 4. Run pane (even while VCS view covers panes): opens a Browser tab
        // in front and brings the panes back.
        view.update(cx, |app, _| {
            app.maximized_panes.remove(&worktree);
            app.vcs_mode.insert(worktree.clone());
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.open_terminal_url_in_tab(&worktree, None, "https://example.com/run", cx);
            });
        });
        cx.run_until_parked();

        view.read_with(cx, |app, cx| {
            assert!(
                !app.vcs_mode.contains(&worktree),
                "VCS overlay dismissed so browser tab is visible"
            );
            let core = app.core.read(cx);
            let tree = core.trees.get(&worktree).unwrap();
            let has_run_tab = tree.all_panes().into_iter().any(|pane| {
                pane.selected_tab().is_some_and(|tab| {
                    tab.kind == PaneTabKind::Browser
                        && tab.browser_url.as_deref() == Some("https://example.com/run")
                })
            });
            assert!(has_run_tab, "Run pane URL opened in a visible browser tab");
        });
    }
}
