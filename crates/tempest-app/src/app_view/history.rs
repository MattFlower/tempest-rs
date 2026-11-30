//! Chat History tabs, and tabs of which one is enough.

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::pane::{PaneTab, default_workspace_tab};
use tempest_core::types::PaneTabKind;
use tempest_history::ProviderId;

use super::AppView;
use crate::history_view::{HistoryView, HistoryViewEvent};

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
}
