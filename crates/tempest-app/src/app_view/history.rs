//! Chat History tabs, and tabs of which one is enough.

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::pane::{PaneTab, default_workspace_tab};
use tempest_core::types::PaneTabKind;
use tempest_history::ProviderId;

use super::AppView;
use crate::history_view::{HistoryView, HistoryViewEvent};
use crate::session_panel::{SessionPanel, SessionPanelEvent, Target};
use tempest_history::insights::service::{AgentKind, Request, Service};

impl AppView {
    /// Show the workspace's tab of this kind, opening one if there is none.
    pub(super) fn show_single_tab(
        &mut self,
        kind: PaneTabKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.current_tree().and_then(|(_, tree)| {
            tree.all_panes().into_iter().find_map(|pane| {
                let tab = pane.tabs.iter().find(|tab| tab.kind == kind)?;
                Some((pane.id.clone(), tab.id.clone()))
            })
        });
        match existing {
            Some((pane_id, tab_id)) => self.select_tab(&pane_id, &tab_id, window, cx),
            None => {
                if let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) {
                    self.add_tab(&pane_id, default_workspace_tab(Some(kind)), window, cx);
                }
            }
        }
    }

    /// Make the history view when a history tab is open, and keep it on
    /// the selected workspace.
    pub(super) fn sync_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.current_tree().is_some_and(|(_, tree)| {
            tree.all_panes()
                .into_iter()
                .any(|pane| pane.tabs.iter().any(|tab| tab.kind == PaneTabKind::HistoryViewer))
        });
        if !open {
            return;
        }
        let workspace = self.selected.clone();
        match &self.history_view {
            Some(view) => view.update(cx, |view, cx| view.set_workspace(workspace, cx)),
            None => {
                let history = self.history.clone();
                let view = cx.new(|cx| HistoryView::new(history, workspace, window, cx));
                cx.subscribe_in(&view, window, |this, _, event: &HistoryViewEvent, window, cx| {
                    let HistoryViewEvent::Resume(provider, id) = event;
                    this.resume_session(*provider, id.clone(), window, cx);
                })
                .detach();
                self.history_view = Some(view);
            }
        }
    }

    /// Continue a past session in a new tab of the pane in front.
    fn resume_session(
        &mut self,
        provider: ProviderId,
        session: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane_id) = self.current_pane().map(|pane| pane.id.clone()) else {
            return;
        };
        let (kind, label) = match provider {
            ProviderId::Claude => (PaneTabKind::Claude, "Claude"),
            ProviderId::Codex => (PaneTabKind::Codex, "Codex"),
            ProviderId::Pi => (PaneTabKind::Pi, "Pi"),
            ProviderId::Antigravity => (PaneTabKind::Antigravity, "Antigravity"),
        };
        let mut tab = PaneTab::new(kind, label);
        tab.terminal_id = default_workspace_tab(Some(kind)).terminal_id;
        tab.session_id = Some(session);
        tab.resume = true;
        self.add_tab(&pane_id, tab, window, cx);
    }

    /// The agent tab the Session panel is about: the one in front if it
    /// is an agent's, else the one it was last about, else the first.
    fn session_panel_target(&mut self) -> Option<Target> {
        let agent_kind = |kind: PaneTabKind| match kind {
            PaneTabKind::Claude => Some(AgentKind::Claude),
            PaneTabKind::Codex => Some(AgentKind::Codex),
            PaneTabKind::Pi => Some(AgentKind::Pi),
            PaneTabKind::Antigravity => Some(AgentKind::Antigravity),
            _ => None,
        };
        let (path, tree) = self.current_tree()?;
        let path = path.to_owned();
        let browser_urls = tree.browser_urls();
        let agents: Vec<&PaneTab> = tree
            .all_panes()
            .into_iter()
            .flat_map(|pane| &pane.tabs)
            .filter(|tab| agent_kind(tab.kind).is_some())
            .collect();
        let in_front =
            self.current_pane().and_then(|pane| pane.selected_tab()).map(|tab| tab.id.as_str());
        let last = self.session_panel_tabs.get(&path).map(String::as_str);
        let tab = agents
            .iter()
            .find(|tab| Some(tab.id.as_str()) == in_front)
            .or_else(|| agents.iter().find(|tab| Some(tab.id.as_str()) == last))
            .or(agents.first())
            .copied();
        // Without an agent the panel is about the workspace alone.
        let target = Target {
            request: Request {
                workspace_path: path.clone(),
                agent_kind: tab.and_then(|tab| agent_kind(tab.kind)),
                session_id: tab.and_then(|tab| tab.session_id.clone()),
            },
            label: match tab {
                Some(tab) => tab.label.clone(),
                None => path.rsplit('/').next().unwrap_or(&path).to_owned(),
            },
            pr_url: self
                .session
                .as_ref()
                .and_then(|session| session.pr_state(&path))
                .map(|pr| super::pr_watch::pr_key(&pr.pr_url)),
            branch: self.sidebar_info.get(&path).and_then(|info| info.bookmark_name.clone()),
            diff: self.sidebar_info.get(&path).and_then(|info| info.diff_stats),
            statuses: self
                .pr_statuses
                .iter()
                .filter_map(|(url, (_, detail))| Some((url.clone(), detail.clone()?)))
                .collect(),
            watches: self.pr_watch.prs.clone(),
            browser_urls,
        };
        if let Some(tab_id) = tab.map(|tab| tab.id.clone()) {
            self.session_panel_tabs.insert(path, tab_id);
        }
        Some(target)
    }

    /// The terminal of the agent tab the Session panel is about, if any.
    pub(super) fn session_panel_agent_terminal(&self) -> Option<String> {
        let (path, tree) = self.current_tree()?;
        let tab_id = self.session_panel_tabs.get(path)?;
        tree.all_panes()
            .into_iter()
            .flat_map(|pane| &pane.tabs)
            .find(|tab| &tab.id == tab_id)
            .and_then(|tab| tab.terminal_id.clone())
    }

    /// Make the Session panel when it is first shown, and keep it on the
    /// agent in front.
    pub(super) fn sync_session_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Not for a folder on a host: what the panel reads is on this machine.
        if !self.session_panel_visible || self.selected_host().is_some() {
            return;
        }
        self.refresh_pr_detail(cx);
        let target = self.session_panel_target();
        let panel = match &self.session_panel {
            Some(panel) => panel.clone(),
            None => {
                let home = tempest_core::config::home_dir();
                let service = Service::new(
                    home.join(".claude"),
                    home.join(".codex"),
                    home.join(".gemini/antigravity-cli/brain"),
                );
                let history = self.history.clone();
                let service = std::sync::Arc::new(parking_lot::Mutex::new(service));
                let panel = cx.new(|cx| SessionPanel::new(history, service, cx));
                cx.subscribe_in(
                    &panel,
                    window,
                    |this, _, event: &SessionPanelEvent, window, cx| match event {
                        SessionPanelEvent::OpenUrl(url) => {
                            this.open_in_browser_tab(&url.clone(), window, cx)
                        }
                        SessionPanelEvent::OpenExternally(url) => cx.open_url(url),
                        SessionPanelEvent::CreatePr { draft } => {
                            this.open_pr_dialog(*draft, window, cx)
                        }
                        SessionPanelEvent::PushPr => this.open_or_update_pr(false, window, cx),
                        SessionPanelEvent::LinkPr => this.open_link_pr(window, cx),
                        SessionPanelEvent::ViewChanges(url) => {
                            this.view_pr_changes(&url.clone(), window, cx)
                        }
                        SessionPanelEvent::SetWatch { url, option, on } => {
                            this.set_pr_watch_option(&url.clone(), *option, *on, window, cx)
                        }
                        SessionPanelEvent::SetDraft { url, draft } => {
                            this.set_pr_draft(&url.clone(), *draft, window, cx)
                        }
                        SessionPanelEvent::Dismiss(url) => this.dismiss_pr(&url.clone(), cx),
                        SessionPanelEvent::Listed { workspace_path, urls } => {
                            this.panel_prs.insert(workspace_path.clone(), urls.clone());
                        }
                    },
                )
                .detach();
                self.session_panel = Some(panel.clone());
                panel
            }
        };
        panel.update(cx, |panel, cx| panel.set_target(target, cx));
    }
}
