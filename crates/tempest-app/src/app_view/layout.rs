//! The sizes of the panels, kept between runs. tempest2 keeps these in
//! its web view's local storage; here they have a small file of their
//! own beside the settings.

use gpui_kit::Context;
pub(super) use tempest_core::layout::{Layout, RunPaneLayout};

use super::AppView;

impl AppView {
    /// The layout as it stands.
    fn layout(&self) -> Layout {
        Layout {
            sidebar_width: Some(self.sidebar_width),
            session_panel_width: Some(self.session_panel_width),
            session_panel_visible: self.session_panel_visible,
            run_panes: self.run_pane_layouts(),
            open_directories: self.open_directories(),
            git_list_width: self.git_list_width,
            jj_list_width: self.jj_list_width,
            ai_panel_ratio: self.ai_panel_ratio,
            core_install_declined: self.core_install_declined,
            skipped_update: self.updates.skipped.clone(),
        }
    }

    /// Take up a layout read from disk, within what the panels allow.
    pub(super) fn apply_layout(&mut self, layout: Layout) {
        if let Some(width) = layout.sidebar_width.filter(|width| width.is_finite()) {
            self.sidebar_width = width.clamp(180., 520.);
        }
        if let Some(width) = layout.session_panel_width.filter(|width| width.is_finite()) {
            self.session_panel_width = width.clamp(220., 640.);
        }
        self.session_panel_visible = layout.session_panel_visible;
        self.restore_run_panes(&layout.run_panes);
        self.remembered_directories = layout.open_directories;
        self.git_list_width = layout.git_list_width.filter(|width| width.is_finite());
        self.jj_list_width = layout.jj_list_width.filter(|width| width.is_finite());
        self.ai_panel_ratio = layout.ai_panel_ratio.filter(|ratio| ratio.is_finite());
        self.core_install_declined = layout.core_install_declined;
        self.updates.skipped = layout.skipped_update;
        self.saved_layout = self.layout();
    }

    /// Write the layout, soon, if it has changed since it was last
    /// written. Changes close together share one write, and there is only
    /// ever one write under way. Cheap to call often: it is called
    /// whenever a drag ends or a panel is shown or hidden.
    pub(super) fn save_layout(&mut self, cx: &mut Context<Self>) {
        if !self.live || self.layout_save_scheduled || self.layout() == self.saved_layout {
            return;
        }
        self.layout_save_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
            let Ok((layout, paths)) = this.update(cx, |this, _| {
                let layout = this.layout();
                this.saved_layout = layout.clone();
                (layout, this.paths.clone())
            }) else {
                return;
            };
            let _ = cx.background_executor().spawn(async move { layout.save(&paths) }).await;
            let _ = this.update(cx, |this, cx| {
                this.layout_save_scheduled = false;
                // Something may have changed while that was being written.
                this.save_layout(cx);
            });
        })
        .detach();
    }
}
