//! Settings, on GPUI Kit's Settings component: pages down the side, a
//! search, and fields that take effect as they are changed. Nothing here
//! follows tempest2's dialog.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::setting::{
    NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::{Disableable, Icon, Selectable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{Anchor, AnyElement, App, Context, MouseButton, SharedString, WeakEntity, div, px};
use gpui_kit::{Entity, Window};
use tempest_core::commands::{COMMANDS, Command, CommandCategory, Keymap, effective_keystroke_for};
use tempest_core::config::{
    AppConfig, AutoReviewRepoPolicy, ChangeReviewBackend, ChangeReviewMode,
    DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES, DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT,
    DEFAULT_CHANGE_REVIEW_OMLX_MODEL, DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS,
    DEFAULT_MAX_AUTO_REVIEWS, DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS, DEFAULT_SLOW_TASK_THRESHOLD_MS,
    IssueTracker, MAX_PERF_THRESHOLD_MS, McpToolConfig, NotificationsConfig,
    PerformanceLoggingConfig, PrDefaultsConfig, SessionsOnQuit, WorktreeOrder,
    normalize_loopback_http_endpoint,
};
use tempest_core::formatters::{self, FormatterOption, LspFormattingSupport};
use tempest_core::keystroke::format_keystroke;
use tempest_core::review_stats;
use tempest_core::secrets::{MacKeychain, SecretStore};
use tempest_core::types::PaneTabKind;

use super::AppView;
use super::core::AppCore;
use crate::theme;

type Get<T> = fn(&AppConfig) -> T;
type Set<T> = fn(&mut AppConfig, T);

/// What new worktrees can open with, as the settings file names them
/// and as they are shown.
const PANE_KINDS: [(PaneTabKind, &str, &str); 9] = [
    (PaneTabKind::Claude, "claude", "Claude"),
    (PaneTabKind::Pi, "pi", "Pi"),
    (PaneTabKind::Codex, "codex", "Codex"),
    (PaneTabKind::Antigravity, "antigravity", "Antigravity"),
    (PaneTabKind::Vibe, "vibe", "Mistral Vibe"),
    (PaneTabKind::Shell, "shell", "Shell"),
    (PaneTabKind::Browser, "browser", "Browser"),
    (PaneTabKind::HistoryViewer, "history", "Chat History"),
    (PaneTabKind::KeymapHelp, "shortcuts", "Keyboard Shortcuts"),
];

impl AppCore {
    /// Change the settings: at once here, and on disk soon after.
    pub(super) fn change_config(
        &mut self,
        change: impl FnOnce(&mut AppConfig),
        cx: &mut Context<Self>,
    ) {
        let quotas_were_off = self.config.subscription_quotas_disabled == Some(true);
        let servers_were_on = self.config.lsp_disabled != Some(true);
        let was_light = self.config.theme == Some(tempest_core::config::Theme::Light);
        let updates_were = (self.config.check_for_updates, self.config.install_updates_on_quit);
        let perf_was = self.config.performance_logging.clone();
        let review_telemetry_was = self.config.review_telemetry.clone();
        let browser_auto_was = self.config.browser_automation.clone();
        let computer_use_was = self.config.computer_use.clone();
        let worktree_order_was = self.config.worktree_order.unwrap_or_default();
        let notifications_was = self.config.notifications.clone();
        let pr_auto_review_was = self.config.pr_auto_review.clone();
        let auto_pickup_was = self.config.auto_pickup_disabled;
        let omlx_path_was = self.config.omlx_path.clone();
        change(&mut self.config);
        if omlx_path_was != self.config.omlx_path {
            self.refresh_omlx_availability(cx);
        }
        if notifications_was != self.config.notifications {
            self.apply_notifications_config(cx);
        }
        if pr_auto_review_was != self.config.pr_auto_review {
            self.pr_auto_review.eligibility.clear();
            if self.config.pr_auto_review_config().is_active() {
                self.pr_auto_review.poll_due_now = true;
            } else {
                self.pr_auto_review.last_poll_error = None;
            }
            self.pump_pr_auto_review_queue(cx);
            self.sync_pr_auto_review_to_views(cx);
        }
        if auto_pickup_was != self.config.auto_pickup_disabled {
            self.sync_auto_pickup_pauses(cx);
        }
        if worktree_order_was != self.config.worktree_order.unwrap_or_default()
            && self.config.worktree_order.unwrap_or_default() != WorktreeOrder::Manual
        {
            self.refresh_sidebar_info(cx);
        }
        if review_telemetry_was != self.config.review_telemetry {
            let next_config = self.config.clone();
            let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
            cx.defer(move |cx| {
                for view in views {
                    let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                    if let Some(review) = review {
                        review.update(cx, |review, cx| review.set_config(&next_config, cx));
                    }
                }
            });
        }
        if computer_use_was != self.config.computer_use {
            self.computer_use_changed(cx);
        }
        if browser_auto_was != self.config.browser_automation {
            let next = self.config.browser_automation.clone();
            for browser in self.browsers.values() {
                browser.update(cx, |b, _| b.set_automation_config(next.clone()));
            }
        }
        if updates_were != (self.config.check_for_updates, self.config.install_updates_on_quit) {
            self.update_settings_changed(cx);
        }
        if perf_was != self.config.performance_logging {
            self.sync_perf_trace(cx);
        }
        let is_light = self.config.theme == Some(tempest_core::config::Theme::Light);
        if was_light != is_light {
            theme::set_light(is_light, cx);
        }
        // Turned off, language servers stop now, not when their files are
        // closed. (Turned on, they start with the next file opened.)
        if servers_were_on && self.config.lsp_disabled == Some(true) {
            for editor in self.editors.values() {
                editor.update(cx, |editor, cx| editor.detach_lsp(cx));
            }
            if let Some(lsp) = &self.lsp {
                lsp.stop_all();
            }
        }
        self.sessions_on_quit = self.config.sessions_on_quit.unwrap_or(SessionsOnQuit::Keep);
        if quotas_were_off != (self.config.subscription_quotas_disabled == Some(true)) {
            self.refresh_subscriptions(false, cx);
        }
        // Shortcuts are looked up in a map made from the settings.
        if self.keybinding_overrides != self.config.keybindings {
            self.keybinding_overrides = self.config.keybindings.clone();
            self.keymap = Keymap::new(self.keybinding_overrides.as_ref());
        }
        cx.notify();
        self.save_config(cx);
    }

    /// Apply `performanceLogging` settings to the background performance tracer
    /// and start or stop the main-thread stall monitor accordingly.
    pub(super) fn sync_perf_trace(&mut self, cx: &mut Context<Self>) {
        self.perf_trace.configure(self.config.performance_logging.as_ref());
        if self.perf_trace.is_enabled() && self.live {
            if self.perf_monitor.is_none() {
                let trace = self.perf_trace.clone();
                self.perf_monitor = Some(cx.spawn(async move |_this, cx| {
                    let interval = tempest_core::perf_trace::MONITOR_INTERVAL;
                    let mut expected = std::time::Instant::now() + interval;
                    loop {
                        cx.background_executor().timer(interval).await;
                        let now = std::time::Instant::now();
                        let lag_ms = now.saturating_duration_since(expected).as_millis() as u64;
                        expected = now + interval;
                        trace.record_event_loop_lag(lag_ms);
                    }
                }));
            }
        } else {
            self.perf_monitor = None;
        }
    }

    /// Write the settings as they now stand. One write at a time: two at
    /// once could finish in the wrong order and leave the older on disk.
    pub(super) fn save_config(&mut self, cx: &mut Context<Self>) {
        if self.saving_config {
            self.config_changed_while_saving = true;
            return;
        }
        let (Some(manager), config) = (self.manager.clone(), self.config.clone()) else {
            return;
        };
        let baseline = self.synced_change_review_backend.clone();
        let sent_backend = config.change_review_backend;
        let sent_local_omlx = config.change_review_local_omlx.clone();
        let sent_endpoint_invalid = config.change_review_local_omlx_endpoint_invalid;
        let sent_raw_invalid_endpoint =
            config.change_review_local_omlx_raw_invalid_endpoint.clone();
        let trace = self.perf_trace.clone();
        self.saving_config = true;
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move {
                    trace.measure_result("config.save", None, || {
                        let mut guard = manager.lock();
                        guard.save_config_with_baseline(config, &baseline)?;
                        Ok::<AppConfig, std::io::Error>(guard.config().clone())
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving_config = false;
                match saved {
                    Ok(merged) => {
                        this.synced_change_review_backend =
                            tempest_core::config::ChangeReviewBackendBaseline::from_config(&merged);
                        let sent_ep = sent_local_omlx.as_ref().and_then(|c| c.endpoint.clone());
                        let sent_model = sent_local_omlx.as_ref().and_then(|c| c.model.clone());
                        let merged_ep = merged
                            .change_review_local_omlx
                            .as_ref()
                            .and_then(|c| c.endpoint.clone());
                        let merged_model =
                            merged.change_review_local_omlx.as_ref().and_then(|c| c.model.clone());
                        let prev_ep = sent_ep.clone().unwrap_or_default();
                        let next_ep = merged_ep.clone().unwrap_or_default();
                        let mut synced = false;
                        let mut ep_synced = false;
                        if this.config.change_review_backend == sent_backend
                            && this.config.change_review_backend != merged.change_review_backend
                        {
                            this.config.change_review_backend = merged.change_review_backend;
                            synced = true;
                        }
                        let cur_ep = this
                            .config
                            .change_review_local_omlx
                            .as_ref()
                            .and_then(|c| c.endpoint.clone());
                        let cur_model = this
                            .config
                            .change_review_local_omlx
                            .as_ref()
                            .and_then(|c| c.model.clone());
                        let mut updated_local =
                            this.config.change_review_local_omlx.clone().unwrap_or_default();
                        if cur_ep == sent_ep
                            && this.config.change_review_local_omlx_endpoint_invalid
                                == sent_endpoint_invalid
                            && this.config.change_review_local_omlx_raw_invalid_endpoint
                                == sent_raw_invalid_endpoint
                            && (cur_ep != merged_ep
                                || this.config.change_review_local_omlx_endpoint_invalid
                                    != merged.change_review_local_omlx_endpoint_invalid
                                || this.config.change_review_local_omlx_raw_invalid_endpoint
                                    != merged.change_review_local_omlx_raw_invalid_endpoint)
                        {
                            updated_local.endpoint = merged_ep;
                            this.config.change_review_local_omlx_endpoint_invalid =
                                merged.change_review_local_omlx_endpoint_invalid;
                            this.config.change_review_local_omlx_raw_invalid_endpoint =
                                merged.change_review_local_omlx_raw_invalid_endpoint;
                            synced = true;
                            ep_synced = true;
                        }
                        if cur_model == sent_model && cur_model != merged_model {
                            updated_local.model = merged_model;
                            synced = true;
                        }
                        if synced {
                            this.config.change_review_local_omlx = updated_local.normalized();
                            if ep_synced && prev_ep != next_ep {
                                let windows: Vec<_> = this
                                    .windows
                                    .iter()
                                    .map(|w| (w.handle, w.view.clone()))
                                    .collect();
                                cx.defer(move |cx| {
                                    for (handle, view) in windows {
                                        let _ = handle.update(cx, |_, window, cx| {
                                            if let Some(view) = view.upgrade() {
                                                view.update(cx, |app, cx| {
                                                    app.refresh_local_omlx_endpoint_input(
                                                        Some(&prev_ep),
                                                        &next_ep,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }
                                        });
                                    }
                                });
                            }
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        this.notice.set(format!("Could not save the settings: {error}"));
                        cx.notify();
                    }
                }
                if std::mem::take(&mut this.config_changed_while_saving) {
                    this.save_config(cx);
                }
            });
        })
        .detach();
    }

    /// Give a command a shortcut (`Some(Some(keys))`), take its shortcut
    /// away (`Some(None)`), or put back the one it comes with (`None`).
    pub(super) fn set_keybinding(
        &mut self,
        command: &'static str,
        binding: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            |config| {
                let overrides = config.keybindings.get_or_insert_with(Default::default);
                match binding {
                    Some(binding) => overrides.insert(command.to_owned(), binding),
                    None => overrides.remove(command),
                };
                if overrides.is_empty() {
                    config.keybindings = None;
                }
            },
            cx,
        );
    }

    pub(super) fn env_keychain(&self) -> Result<MacKeychain, tempest_core::secrets::SecretError> {
        #[cfg(test)]
        if let Some(service) = &self.keychain_service {
            return Ok(MacKeychain::new(service.clone()));
        }
        MacKeychain::from_env()
    }
}

impl AppView {
    /// Change the settings: at once here, and on disk soon after.
    pub(super) fn change_config(
        &mut self,
        change: impl FnOnce(&mut AppConfig),
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| core.change_config(change, cx));
    }

    /// Update the Settings local oMLX endpoint input when it has not diverged
    /// from `expected_prev` (or unconditionally when `expected_prev` is `None`,
    /// e.g. on reopening Settings).
    pub(super) fn refresh_local_omlx_endpoint_input(
        &mut self,
        expected_prev: Option<&str>,
        next_ep: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.argument_inputs.as_ref() else {
            return;
        };
        let ep_input = inputs.local_omlx_endpoint();
        let current = ep_input.read(cx).value().to_string();
        if current.trim() == next_ep.trim() {
            return;
        }
        if expected_prev.is_none_or(|prev| current.trim() == prev.trim()) {
            let next = next_ep.to_owned();
            ep_input.update(cx, |input, cx| {
                input.set_value(next, window, cx);
            });
        }
    }

    /// Refresh Change Review backend settings from `config.json` off the main
    /// thread so changes made via `tempest review backend` show up when
    /// Settings opens (and subsequent saves preserve them).
    pub(super) fn sync_change_review_backend_from_disk(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        let before = tempest_core::config::ChangeReviewBackendBaseline::from_config(
            &self.core.read(cx).config,
        );
        cx.spawn_in(window, async move |this, cx| {
            let disk = cx
                .background_executor()
                .spawn(async move { manager.lock().read_change_review_backend_from_disk() })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let prev_ep =
                    before.local_omlx.as_ref().and_then(|c| c.endpoint.clone()).unwrap_or_default();
                let next_ep =
                    disk.local_omlx.as_ref().and_then(|c| c.endpoint.clone()).unwrap_or_default();
                let mut updated = false;
                this.core.update(cx, |core, cx| {
                    if core.config.change_review_backend == before.backend
                        && core.config.change_review_backend != disk.backend
                    {
                        core.config.change_review_backend = disk.backend;
                        core.synced_change_review_backend.backend = disk.backend;
                        updated = true;
                    }
                    let before_ep = before.local_omlx.as_ref().and_then(|c| c.endpoint.clone());
                    let before_model = before.local_omlx.as_ref().and_then(|c| c.model.clone());
                    let disk_ep = disk.local_omlx.as_ref().and_then(|c| c.endpoint.clone());
                    let disk_model = disk.local_omlx.as_ref().and_then(|c| c.model.clone());
                    let cur_ep = core
                        .config
                        .change_review_local_omlx
                        .as_ref()
                        .and_then(|c| c.endpoint.clone());
                    let cur_model =
                        core.config.change_review_local_omlx.as_ref().and_then(|c| c.model.clone());
                    let mut next_local =
                        core.config.change_review_local_omlx.clone().unwrap_or_default();
                    let mut synced_local =
                        core.synced_change_review_backend.local_omlx.clone().unwrap_or_default();
                    if cur_ep == before_ep
                        && core.config.change_review_local_omlx_endpoint_invalid
                            == before.endpoint_invalid
                        && core.config.change_review_local_omlx_raw_invalid_endpoint
                            == before.raw_invalid_endpoint
                        && (cur_ep != disk_ep
                            || core.config.change_review_local_omlx_endpoint_invalid
                                != disk.endpoint_invalid
                            || core.config.change_review_local_omlx_raw_invalid_endpoint
                                != disk.raw_invalid_endpoint)
                    {
                        next_local.endpoint = disk_ep.clone();
                        synced_local.endpoint = disk_ep;
                        core.config.change_review_local_omlx_endpoint_invalid =
                            disk.endpoint_invalid;
                        core.config.change_review_local_omlx_raw_invalid_endpoint =
                            disk.raw_invalid_endpoint.clone();
                        core.synced_change_review_backend.endpoint_invalid = disk.endpoint_invalid;
                        core.synced_change_review_backend.raw_invalid_endpoint =
                            disk.raw_invalid_endpoint;
                        updated = true;
                    }
                    if cur_model == before_model && cur_model != disk_model {
                        next_local.model = disk_model.clone();
                        synced_local.model = disk_model;
                        updated = true;
                    }
                    if updated {
                        core.config.change_review_local_omlx = next_local.normalized();
                        core.synced_change_review_backend.local_omlx = synced_local.normalized();
                        cx.notify();
                    }
                });
                if !disk.endpoint_invalid {
                    this.refresh_local_omlx_endpoint_input(Some(&prev_ep), &next_ep, window, cx);
                }
            });
        })
        .detach();
    }

    /// Give a command a shortcut (`Some(Some(keys))`), take its shortcut
    /// away (`Some(None)`), or put back the one it comes with (`None`).
    pub(super) fn set_keybinding(
        &mut self,
        command: &'static str,
        binding: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| core.set_keybinding(command, binding, cx));
    }

    /// Export a redacted PR Review & Change Review statistics bundle (JSON + Markdown)
    /// off the main thread and reveal it in Finder.
    pub(super) fn export_review_stats(&mut self, cx: &mut Context<Self>) {
        let paths = self.core.read(cx).paths.clone();
        cx.spawn(async move |this, cx| {
            let exported = cx
                .background_executor()
                .spawn(async move { review_stats::export_bundle_files(&paths, None, true) })
                .await;
            let _ = this.update(cx, |this, cx| match exported {
                Ok(files) => {
                    if this.core.read(cx).live {
                        cx.reveal_path(&files.json_path);
                    }
                    this.notice.set(format!(
                        "Exported {} redacted review event(s) to {} and {}.",
                        files.event_count,
                        files.json_path.display(),
                        files.markdown_path.display(),
                    ));
                    cx.notify();
                }
                Err(error) => {
                    this.notice.set(format!("Could not export review statistics: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Copy the redacted Markdown summary of PR Review & Change Review statistics.
    pub(super) fn copy_review_stats_summary(&mut self, cx: &mut Context<Self>) {
        let path = self.core.read(cx).paths.review_telemetry_file();
        cx.spawn(async move |this, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move { review_stats::summarize_telemetry_markdown(&path, true) })
                .await;
            let _ = this.update(cx, |this, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(summary));
                this.notice.set("Copied redacted review statistics summary to clipboard.".into());
                cx.notify();
            });
        })
        .detach();
    }

    /// Remove the local review statistics log and rotated backup.
    pub(super) fn clear_review_stats(&mut self, cx: &mut Context<Self>) {
        let paths = self.core.read(cx).paths.clone();
        cx.spawn(async move |this, cx| {
            let cleared = cx
                .background_executor()
                .spawn(async move { review_stats::clear_telemetry(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice.set(match cleared {
                    Ok(true) => "Cleared local review statistics.".into(),
                    Ok(false) => "No local review statistics to clear.".into(),
                    Err(error) => format!("Could not clear review statistics: {error}"),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Open Settings (if not already open) and select `page` by name or index.
    /// If Settings is open in another window, selects `page` there and brings
    /// that window forward.
    pub(super) fn open_settings_on_page(
        &mut self,
        page: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_sidebar_menus();
        let page_ix = page_index_for(page)
            .filter(|ix| *ix != COMPUTER_USE_PAGE || self.core.read(cx).computer.available);
        if !self.settings_open {
            let existing = {
                let core = self.core.read(cx);
                core.settings_window.filter(|handle| *handle != self.window_handle).map(|handle| {
                    let view =
                        core.windows.iter().find(|w| w.handle == handle).map(|w| w.view.clone());
                    (handle, view)
                })
            };
            if let Some((handle, other_view)) = existing
                && handle
                    .update(cx, |_, other_win, cx| {
                        if let Some(page_ix) = page_ix
                            && let Some(other_view) = other_view.and_then(|v| v.upgrade())
                            && let Some(state) = other_view.read(cx).settings_state.clone()
                        {
                            state.update(cx, |state, cx| {
                                state.set_query("", other_win, cx);
                                state.set_selected_index(
                                    gpui_kit::component::setting::SelectIndex {
                                        page_ix,
                                        group_ix: None,
                                    },
                                    cx,
                                );
                            });
                        }
                        other_win.activate_window();
                    })
                    .is_ok()
            {
                return;
            }
            self.run_command("open-settings", window, cx);
        }
        if let Some(page_ix) = page_ix
            && let Some(state) = self.settings_state.clone()
        {
            state.update(cx, |state, cx| {
                state.set_query("", window, cx);
                state.set_selected_index(
                    gpui_kit::component::setting::SelectIndex { page_ix, group_ix: None },
                    cx,
                );
            });
        }
    }

    /// Close Settings in this window and release the singleton Settings slot.
    pub(super) fn close_settings(&mut self, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        self.save_pickup_instructions(cx);
        self.settings_open = false;
        let handle = self.window_handle;
        self.core.update(cx, |core, _| {
            if core.settings_window == Some(handle) {
                core.settings_window = None;
            }
        });
        cx.notify();
    }

    /// The settings, over the rest of the window, while they are open.
    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.settings_open {
            return None;
        }
        let view = cx.entity().downgrade();
        let close = cx.listener(|this, _, _, cx| this.close_settings(cx));
        let header = div()
            .h(px(40.))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Settings"),
            )
            .child(
                Button::new("settings-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(close),
            );
        let core = self.core.read(cx);
        let built_pages = pages(&view, core);
        let card = div()
            .w(px(880.))
            .max_w(gpui_kit::relative(0.92))
            .h(px(620.))
            .max_h(gpui_kit::relative(0.88))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::base())
            .text_size(px(13.))
            .shadow_xl()
            .overflow_hidden()
            .occlude()
            // A click inside is not a click on what is behind.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(div().flex_1().min_h_0().child({
                let mut settings = Settings::new("tempest-settings")
                    .small()
                    .sidebar_width(px(210.))
                    .pages(built_pages);
                if let Some(state) = &self.settings_state {
                    settings = settings.state(state);
                }
                settings
            }));
        Some(
            div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui_kit::black().opacity(0.45))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_settings(cx)),
                )
                .child(card)
                .into_any_element(),
        )
    }
}

fn read<T: Default>(view: &WeakEntity<AppView>, cx: &App, get: Get<T>) -> T {
    view.upgrade().map(|view| get(&view.read(cx).core.read(cx).config)).unwrap_or_default()
}

fn write<T: 'static>(view: &WeakEntity<AppView>, cx: &mut App, set: Set<T>, value: T) {
    let _ = view.update(cx, |this, cx| this.change_config(|config| set(config, value), cx));
}

/// A switch for something that is on or off.
fn switch(view: &WeakEntity<AppView>, get: Get<bool>, set: Set<bool>) -> SettingField<bool> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::switch(
        move |cx| read(&reader, cx, get),
        move |on, cx| write(&writer, cx, set, on),
    )
}

/// A choice among a few named values.
fn choice(
    view: &WeakEntity<AppView>,
    options: &[(&str, &str)],
    get: Get<SharedString>,
    set: Set<SharedString>,
) -> SettingField<SharedString> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::dropdown(
        options.iter().map(|(value, label)| ((*value).into(), (*label).into())).collect(),
        move |cx| read(&reader, cx, get),
        move |value, cx| write(&writer, cx, set, value),
    )
}

/// A bounded number input.
pub(super) fn number(
    view: &WeakEntity<AppView>,
    options: NumberFieldOptions,
    get: Get<f64>,
    set: Set<f64>,
) -> SettingField<f64> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::number_input(
        options,
        move |cx| read(&reader, cx, get),
        move |value, cx| write(&writer, cx, set, value),
    )
}

fn formatter_option_label(option: FormatterOption) -> SharedString {
    if option.display_name == option.id {
        option.display_name.into()
    } else {
        format!("{} ({})", option.display_name, option.id).into()
    }
}

/// Dropdown options for a formatter picker: `(auto)` first, then eligible
/// formatters, plus any currently configured id that is not eligible (so it
/// stays visible and can be cleared explicitly).
fn formatter_picker_options(
    eligible: &[FormatterOption],
    current: Option<&str>,
) -> Vec<(SharedString, SharedString)> {
    let mut options = Vec::with_capacity(eligible.len() + 2);
    options.push((SharedString::from(""), SharedString::from("(auto)")));
    for option in eligible {
        options.push((SharedString::from(option.id), formatter_option_label(*option)));
    }
    if let Some(current) = current.filter(|id| !id.is_empty())
        && !eligible.iter().any(|option| option.id == current)
    {
        options.push((
            SharedString::from(current.to_owned()),
            SharedString::from(format!("{current} — not eligible")),
        ));
    }
    options
}

fn language_display_name(language_id: &str) -> String {
    match language_id {
        "typescript" => "TypeScript".into(),
        "javascript" => "JavaScript".into(),
        "typescriptreact" => "TypeScript React".into(),
        "javascriptreact" => "JavaScript React".into(),
        "python" => "Python".into(),
        "go" => "Go".into(),
        "rust" => "Rust".into(),
        "json" => "JSON".into(),
        "jsonc" => "JSONC".into(),
        "json5" => "JSON5".into(),
        "html" => "HTML".into(),
        "css" => "CSS".into(),
        "scss" => "SCSS".into(),
        "less" => "Less".into(),
        "markdown" => "Markdown".into(),
        "yaml" => "YAML".into(),
        "shell" => "Shell".into(),
        "c" => "C".into(),
        "cpp" => "C++".into(),
        "dart" => "Dart".into(),
        "terraform" => "Terraform".into(),
        "hcl" => "HCL".into(),
        "lua" => "Lua".into(),
        "java" => "Java".into(),
        "dockerfile" => "Dockerfile".into(),
        other => other.to_owned(),
    }
}

/// The alert sounds macOS comes with, as tempest2 lists them.
const SOUNDS: &[(&str, &str)] = &[
    ("Basso", "Basso"),
    ("Blow", "Blow"),
    ("Bottle", "Bottle"),
    ("Frog", "Frog"),
    ("Funk", "Funk"),
    ("Glass", "Glass"),
    ("Hero", "Hero"),
    ("Morse", "Morse"),
    ("Ping", "Ping"),
    ("Pop", "Pop"),
    ("Purr", "Purr"),
    ("Sosumi", "Sosumi"),
    ("Submarine", "Submarine"),
    ("Tink", "Tink"),
];

/// The agents that can be given extra arguments, by their programs' names.
const ARGUMENT_PROGRAMS: [&str; 6] = ["claude", "codex", "pi", "agy", "vibe", "omlx"];

fn arguments_of(config: &AppConfig, program: &str) -> Vec<String> {
    match program {
        "claude" => config.claude_args.clone(),
        "codex" => config.codex_args.clone().unwrap_or_default(),
        "pi" => config.pi_args.clone().unwrap_or_default(),
        "agy" => config.antigravity_args.clone().unwrap_or_default(),
        "vibe" => config.vibe_args.clone().unwrap_or_default(),
        _ => config.omlx_args.clone().unwrap_or_default(),
    }
}

fn set_arguments(config: &mut AppConfig, program: &str, arguments: Vec<String>) {
    let kept = Some(arguments.clone()).filter(|arguments| !arguments.is_empty());
    match program {
        "claude" => config.claude_args = arguments,
        "codex" => config.codex_args = kept,
        "pi" => config.pi_args = kept,
        "agy" => config.antigravity_args = kept,
        "vibe" => config.vibe_args = kept,
        _ => config.omlx_args = kept,
    }
}

/// Notice prefix used when rejecting an invalid Local oMLX endpoint in Settings.
const LOCAL_OMLX_ENDPOINT_NOTICE_PREFIX: &str = "Local oMLX endpoint not saved:";

/// Where each agent's extra arguments (and validated text settings that must
/// not snap back mid-typing) are typed.
pub(super) struct ArgumentInputs {
    programs: Vec<(&'static str, Entity<InputState>)>,
    local_omlx_endpoint: Entity<InputState>,
}

impl ArgumentInputs {
    pub(super) fn new(config: &AppConfig, window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let programs = ARGUMENT_PROGRAMS
            .into_iter()
            .map(|program| {
                let shown = joined_arguments(&arguments_of(config, program));
                let input = cx.new(|cx| {
                    let mut input = InputState::new(window, cx).placeholder("none");
                    input.set_value(shown, window, cx);
                    input
                });
                // Kept as they are typed.
                cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let arguments = split_arguments(&input.read(cx).value());
                        if arguments != arguments_of(&this.core.read(cx).config, program) {
                            this.change_config(
                                |config| set_arguments(config, program, arguments),
                                cx,
                            );
                        }
                    }
                })
                .detach();
                (program, input)
            })
            .collect();

        let shown_endpoint = config
            .change_review_local_omlx
            .as_ref()
            .and_then(|c| c.endpoint.clone())
            .unwrap_or_default();
        let local_omlx_endpoint = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT);
            input.set_value(shown_endpoint, window, cx);
            input
        });
        cx.subscribe(&local_omlx_endpoint, move |this, input, event: &InputEvent, cx| {
            let raw = input.read(cx).value();
            let trimmed = raw.trim();
            let clear_endpoint_notice = |this: &mut AppView| {
                if this
                    .notice
                    .current()
                    .is_some_and(|(msg, _)| msg.starts_with(LOCAL_OMLX_ENDPOINT_NOTICE_PREFIX))
                {
                    this.notice.clear();
                }
            };
            match event {
                InputEvent::Change => {
                    if trimmed.is_empty() {
                        clear_endpoint_notice(this);
                        let has_endpoint = this
                            .core
                            .read(cx)
                            .config
                            .change_review_local_omlx
                            .as_ref()
                            .is_some_and(|c| c.endpoint.is_some())
                            || this.core.read(cx).config.change_review_local_omlx_endpoint_invalid;
                        if has_endpoint {
                            this.change_config(
                                |config| {
                                    let mut local = config
                                        .change_review_local_omlx
                                        .clone()
                                        .unwrap_or_default();
                                    local.endpoint = None;
                                    config.clear_invalid_change_review_local_omlx_endpoint();
                                    config.change_review_local_omlx = local.normalized();
                                },
                                cx,
                            );
                        } else {
                            cx.notify();
                        }
                    } else if let Some(normalized) = normalize_loopback_http_endpoint(trimmed) {
                        clear_endpoint_notice(this);
                        let current = this
                            .core
                            .read(cx)
                            .config
                            .change_review_local_omlx
                            .as_ref()
                            .and_then(|c| c.endpoint.as_deref());
                        if current != Some(normalized.as_str())
                            || this.core.read(cx).config.change_review_local_omlx_endpoint_invalid
                        {
                            this.change_config(
                                |config| {
                                    let mut local = config
                                        .change_review_local_omlx
                                        .clone()
                                        .unwrap_or_default();
                                    local.endpoint = Some(normalized);
                                    config.clear_invalid_change_review_local_omlx_endpoint();
                                    config.change_review_local_omlx = local.normalized();
                                },
                                cx,
                            );
                        } else {
                            cx.notify();
                        }
                    }
                }
                InputEvent::Blur | InputEvent::PressEnter { .. } => {
                    if !trimmed.is_empty() && normalize_loopback_http_endpoint(trimmed).is_none() {
                        this.notice.set(format!(
                            "{LOCAL_OMLX_ENDPOINT_NOTICE_PREFIX} enter a loopback http:// URL with no path or credentials (for example {DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT})."
                        ));
                        cx.notify();
                    } else {
                        clear_endpoint_notice(this);
                        cx.notify();
                    }
                }
                _ => {}
            }
        })
        .detach();

        Self { programs, local_omlx_endpoint }
    }

    pub(super) fn of(&self, program: &str) -> Option<Entity<InputState>> {
        self.programs.iter().find(|(name, _)| *name == program).map(|(_, input)| input.clone())
    }

    pub(super) fn local_omlx_endpoint(&self) -> Entity<InputState> {
        self.local_omlx_endpoint.clone()
    }
}

/// Arguments as typed on one line: spaces between them, and single or
/// double quotes round one with a space in it. A quote left open takes
/// the rest of the line.
pub(super) fn split_arguments(line: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let (mut quote, mut started) = (None, false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            // Inside double quotes a backslash stands before a quote or a
            // backslash that is meant as itself.
            (Some('"'), '\\') => match chars.next() {
                Some(escaped @ ('"' | '\\')) => current.push(escaped),
                Some(other) => {
                    current.push('\\');
                    current.push(other);
                }
                None => current.push('\\'),
            },
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        arguments.push(current);
    }
    arguments
}

/// Arguments as one line that `split_arguments` reads back the same,
/// whatever is in them.
pub(super) fn joined_arguments(arguments: &[String]) -> String {
    arguments
        .iter()
        .map(|argument| {
            let plain = !argument.is_empty()
                && !argument
                    .contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
            if plain {
                argument.clone()
            } else {
                format!("\"{}\"", argument.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A line of text; for a path, empty means "find it".
fn text(
    view: &WeakEntity<AppView>,
    get: Get<SharedString>,
    set: Set<SharedString>,
) -> SettingField<SharedString> {
    let (reader, writer) = (view.clone(), view.clone());
    SettingField::input(
        move |cx| read(&reader, cx, get),
        move |value, cx| write(&writer, cx, set, value),
    )
}

fn shown(path: &Option<String>) -> SharedString {
    path.clone().unwrap_or_default().into()
}

fn kept(text: SharedString) -> Option<String> {
    Some(text.trim().to_owned()).filter(|text| !text.is_empty())
}

fn notifications(config: &AppConfig) -> tempest_core::config::ResolvedNotificationsConfig {
    NotificationsConfig::resolve(config.notifications.as_ref())
}

fn notify(config: &mut AppConfig) -> &mut NotificationsConfig {
    config.notifications.get_or_insert_with(Default::default)
}

fn tools(config: &mut AppConfig) -> &mut McpToolConfig {
    config.mcp_tools.get_or_insert_with(Default::default)
}

fn tool_on(config: &AppConfig, get: fn(&McpToolConfig) -> Option<bool>) -> bool {
    config.mcp_tools.as_ref().and_then(get) != Some(false)
}

fn pr_default_on(config: &AppConfig, get: fn(&PrDefaultsConfig) -> Option<bool>) -> bool {
    config.pr_defaults.as_ref().and_then(get) == Some(true)
}

fn set_pr_default(
    config: &mut AppConfig,
    which: fn(&mut PrDefaultsConfig) -> &mut Option<bool>,
    on: bool,
) {
    let defaults = config.pr_defaults.get_or_insert_with(Default::default);
    defaults.set(which, on, tempest_core::time::iso8601(tempest_core::time::now_ms()));
    if *defaults == PrDefaultsConfig::default() {
        config.pr_defaults = None;
    }
}

struct WatchedPrRow {
    url: String,
    pr_ref: String,
    title: Option<String>,
    worktree_path: Option<String>,
    worktree_name: Option<String>,
    worktree_listed: bool,
    agent_id: Option<String>,
    auto_fix: bool,
    merge_when_ready: bool,
    auto_archive: bool,
    trouble: Option<String>,
}

fn watched_pull_requests_group(view: &WeakEntity<AppView>, app: &AppCore) -> SettingGroup {
    let mut rows: Vec<WatchedPrRow> = app
        .pr_watch
        .prs
        .iter()
        .filter(|(_, watch)| watch.is_active())
        .map(|(url, watch)| {
            let pr_ref = super::pr_watch::pr_ref_label(url);
            let title = app
                .pr_statuses
                .get(url)
                .and_then(|(_, detail)| detail.as_ref())
                .map(|detail| detail.title.clone())
                .filter(|t| !t.trim().is_empty());
            let worktree_path = watch.worktree_path.clone().or_else(|| app.pr_worktree_path(url));
            let worktree_listed =
                worktree_path.as_deref().is_some_and(|path| app.is_listed_worktree(path));
            let worktree_name =
                worktree_path.as_deref().and_then(|path| app.worktree_display_name(path));
            let trouble = app.pr_work.fix_trouble.get(url).cloned();
            WatchedPrRow {
                url: url.clone(),
                pr_ref,
                title,
                worktree_path,
                worktree_name,
                worktree_listed,
                agent_id: watch.agent_id.clone(),
                auto_fix: watch.auto_fix,
                merge_when_ready: watch.merge_when_ready,
                auto_archive: watch.auto_archive,
                trouble,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.trouble.is_some().cmp(&a.trouble.is_some()).then_with(|| a.url.cmp(&b.url))
    });

    let view = view.clone();
    SettingGroup::new()
        .title("Watched pull requests")
        .description(
            "Pull requests Tempest is currently watching across all worktrees. Turn off Auto-fix or stop watching any pull request here, including ones whose worktree or agent is gone.",
        )
        .item(
            SettingItem::render(move |_, _, _| {
                if rows.is_empty() {
                    return div()
                        .w_full()
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child("No pull requests are currently being watched.")
                        .into_any_element();
                }
                let mut list = div().w_full().flex().flex_col().gap_2();
                for (ix, row) in rows.iter().enumerate() {
                    let mut flags: Vec<&str> = Vec::new();
                    if row.auto_fix {
                        flags.push("Auto-fix");
                    }
                    if row.merge_when_ready {
                        flags.push("Merge when ready");
                    }
                    if row.auto_archive {
                        flags.push("Auto-archive");
                    }
                    let mut meta = flags.join(" · ");
                    if let Some(name) = &row.worktree_name {
                        meta.push_str(&format!(" · {name}"));
                    } else if row.worktree_path.is_some() && !row.worktree_listed {
                        meta.push_str(" · worktree no longer in Tempest");
                    } else if row.auto_fix {
                        meta.push_str(" · worktree not open in Tempest");
                    }

                    let mut header = div().flex().items_baseline().gap_1p5().min_w_0().child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(row.pr_ref.clone()),
                    );
                    if let Some(title) = &row.title {
                        header = header.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::subtext())
                                .child(title.clone()),
                        );
                    }

                    let mut info = div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(header)
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::subtext())
                                .child(meta),
                        );
                    if let Some(trouble) = &row.trouble {
                        info = info.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::red())
                                .child(trouble.clone()),
                        );
                    }

                    let mut controls = div().flex_none().flex().items_center().gap_1p5();
                    if row.worktree_listed
                        && let Some(wt) = row.worktree_path.clone()
                    {
                        let view = view.clone();
                        let agent = row.agent_id.clone();
                        let btn = div().child(
                            Button::new(SharedString::from(format!(
                                "watched-pr-go-worktree-{ix}"
                            )))
                            .outline()
                            .xsmall()
                            .label("Go to Worktree")
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.focus_pr_watch_target(
                                        &wt,
                                        agent.as_deref(),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                        );
                        #[cfg(test)]
                        let btn =
                            btn.debug_selector(move || format!("watched-pr-go-worktree-{ix}"));
                        controls = controls.child(btn);
                    } else if super::pr_watch::has_pr_reference(&row.url) {
                        let view = view.clone();
                        let url = row.url.clone();
                        let btn = div().child(
                            Button::new(SharedString::from(format!("watched-pr-view-{ix}")))
                                .outline()
                                .xsmall()
                                .label("View PR")
                                .on_click(move |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.view_pr_changes(&url, window, cx);
                                    });
                                }),
                        );
                        #[cfg(test)]
                        let btn = btn.debug_selector(move || format!("watched-pr-view-{ix}"));
                        controls = controls.child(btn);
                    }

                    let has_other_options = row.merge_when_ready || row.auto_archive;
                    if row.auto_fix {
                        let view = view.clone();
                        let url = row.url.clone();
                        let button = Button::new(SharedString::from(format!(
                            "watched-pr-autofix-off-{ix}"
                        )))
                        .xsmall()
                        .label("Turn off Auto-fix")
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.core.update(cx, |core, cx| {
                                    core.disable_pr_auto_fix(&url, cx);
                                });
                            });
                        });
                        let button = if has_other_options { button.outline() } else { button.danger() };
                        let btn = div().child(button);
                        #[cfg(test)]
                        let btn =
                            btn.debug_selector(move || format!("watched-pr-autofix-off-{ix}"));
                        controls = controls.child(btn);
                    }
                    if has_other_options {
                        let view = view.clone();
                        let url = row.url.clone();
                        let label = if row.auto_fix { "Stop all" } else { "Stop watching" };
                        let btn = div().child(
                            Button::new(SharedString::from(format!("watched-pr-stop-{ix}")))
                                .danger()
                                .xsmall()
                                .label(label)
                                .on_click(move |_, _, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.core.update(cx, |core, cx| {
                                            core.stop_watching_pr(&url, cx);
                                        });
                                    });
                                }),
                        );
                        #[cfg(test)]
                        let btn = btn.debug_selector(move || format!("watched-pr-stop-{ix}"));
                        controls = controls.child(btn);
                    }

                    list = list.child(
                        div()
                            .w_full()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(if row.trouble.is_some() {
                                theme::red()
                            } else {
                                theme::surface1()
                            })
                            .bg(theme::surface0())
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(info)
                            .child(controls),
                    );
                }
                list.into_any_element()
            })
            .keywords([
                "pr",
                "pull request",
                "auto-fix",
                "autofix",
                "auto-merge",
                "auto-archive",
                "watch",
                "watched",
            ]),
        )
}

fn pages(view: &WeakEntity<AppView>, app: &AppCore) -> Vec<SettingPage> {
    let kinds: Vec<(&str, &str)> =
        PANE_KINDS.iter().map(|(_, value, label)| (*value, *label)).collect();
    let general = SettingPage::new("General")
        .icon(Icon::new(IconName::Settings2))
        .default_open(true)
        .group(
            SettingGroup::new().title("Appearance").item(
                SettingItem::new(
                    "Theme",
                    choice(
                        view,
                        &[("dark", "Dark"), ("light", "Light")],
                        |config| {
                            if config.theme == Some(tempest_core::config::Theme::Light) {
                                "light".into()
                            } else {
                                "dark".into()
                            }
                        },
                        |config, value| {
                            config.theme = Some(if value == "light" {
                                tempest_core::config::Theme::Light
                            } else {
                                tempest_core::config::Theme::Dark
                            });
                        },
                    ),
                )
                .description("Terminals are dark in both."),
            ),
        )
        .group(
            SettingGroup::new()
                .title("Worktrees")
                .item(
                    SettingItem::new(
                        "New worktrees open with",
                        choice(
                            view,
                            &kinds,
                            |config| {
                                let kind = config.default_pane_kind.unwrap_or(PaneTabKind::Claude);
                                // A kind not offered here opens a shell.
                                PANE_KINDS
                                    .iter()
                                    .find(|(candidate, _, _)| *candidate == kind)
                                    .map_or("shell", |(_, value, _)| value)
                                    .into()
                            },
                            |config, value| {
                                config.default_pane_kind = PANE_KINDS
                                    .iter()
                                    .find(|(_, candidate, _)| *candidate == value.as_ref())
                                    .map(|(kind, _, _)| *kind);
                            },
                        ),
                    )
                    .description("The first tab of a worktree that has none."),
                )
                .item(
                    SettingItem::new(
                        "Worktree root",
                        text(
                            view,
                            |config| config.worktree_root.clone().into(),
                            |config, value| {
                                if !value.trim().is_empty() {
                                    config.worktree_root = value.trim().to_owned();
                                }
                            },
                        ),
                    )
                    .description("Where new worktrees are made."),
                )
                .item(
                    SettingItem::new(
                        "Copy .worktreeinclude files",
                        switch(
                            view,
                            |config| config.worktree_include_disabled != Some(true),
                            |config, on| config.worktree_include_disabled = Some(!on),
                        ),
                    )
                    .description(
                        "Copy gitignored files matched by .worktreeinclude into new worktrees before the prepare script runs.",
                    ),
                )
                .item(
                    SettingItem::new(
                        "Worktree order",
                        choice(
                            view,
                            &[
                                ("created", "Creation date"),
                                ("lastModified", "Last modified"),
                                ("manual", "Manual"),
                            ],
                            |config| config.worktree_order.unwrap_or_default().key().into(),
                            |config, value| {
                                config.worktree_order = WorktreeOrder::from_key(value.as_ref());
                            },
                        ),
                    )
                    .description(
                        "How worktrees under each repository are ordered in the sidebar. Drag and drop to reorder when set to Manual.",
                    ),
                ),
        )
        .group(
            SettingGroup::new().title("Terminals").item(
                SettingItem::new(
                    "Keep terminals running when Tempest quits",
                    switch(
                        view,
                        |config| config.sessions_on_quit != Some(SessionsOnQuit::Stop),
                        |config, on| {
                            config.sessions_on_quit =
                                Some(if on { SessionsOnQuit::Keep } else { SessionsOnQuit::Stop })
                        },
                    ),
                )
                .description("Agents carry on, and are there when Tempest is opened again."),
            ),
        )
        .group(
            SettingGroup::new()
                .title("Updates")
                .item(
                    SettingItem::new(
                        "Check for updates automatically",
                        switch(
                            view,
                            |config| config.check_for_updates != Some(false),
                            |config, on| config.check_for_updates = (!on).then_some(false),
                        ),
                    )
                    .description(
                        "A new release is shown in the status bar. Homebrew installs are updated with brew; development builds never update.",
                    ),
                )
                .item(
                    SettingItem::new(
                        "Install updates when Tempest quits",
                        switch(
                            view,
                            |config| config.install_updates_on_quit == Some(true),
                            |config, on| config.install_updates_on_quit = on.then_some(true),
                        ),
                    )
                    .description(
                        "Download a new release when it is found and put it in place on quit, without asking each time.",
                    ),
                ),
        );

    let editor = SettingPage::new("Editor")
        .icon(Icon::new(IconName::FileCode))
        .group(
            SettingGroup::new()
                .title("Editing")
                .item(
                    SettingItem::new(
                        "Open files in",
                        choice(
                            view,
                            &[("nvim", "Neovim"), ("monaco", "Built-in editor")],
                            |config| match config.editor.as_deref() {
                                Some("monaco") => "monaco".into(),
                                _ => "nvim".into(),
                            },
                            |config, value| config.editor = Some(value.to_string()),
                        ),
                    )
                    .description("Neovim runs in a terminal tab."),
                )
                .item(SettingItem::new(
                    "Vim keys in the built-in editor",
                    switch(
                        view,
                        |config| config.monaco_vim_mode == Some(true),
                        |config, on| config.monaco_vim_mode = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new()
                .title("On save, in the built-in editor")
                .item(
                    SettingItem::new(
                        "Format the file",
                        switch(
                            view,
                            |config| {
                                config.formatting.as_ref().and_then(|f| f.format_on_save)
                                    == Some(true)
                            },
                            formatters::set_format_on_save,
                        ),
                    )
                    .description(
                        "With the project's formatter, or the language server where there is none.",
                    ),
                )
                .item(SettingItem::new(
                    "Trim trailing whitespace",
                    switch(
                        view,
                        |config| {
                            config
                                .editor_save_actions
                                .as_ref()
                                .and_then(|actions| actions.trim_trailing_whitespace)
                                == Some(true)
                        },
                        formatters::set_trim_trailing_whitespace,
                    ),
                ))
                .item(
                    SettingItem::new(
                        "End the file with a line ending",
                        switch(
                            view,
                            |config| {
                                config
                                    .editor_save_actions
                                    .as_ref()
                                    .and_then(|actions| actions.insert_final_newline)
                                    == Some(true)
                            },
                            formatters::set_insert_final_newline,
                        ),
                    )
                    .description(
                        "An .editorconfig in the project has the last word on whitespace. These apply to files opened from now on.",
                    ),
                ),
        )
        .group(
            SettingGroup::new().title("Language servers").item(
                SettingItem::new(
                    "Start language servers for open files",
                    switch(
                        view,
                        |config| config.lsp_disabled != Some(true),
                        |config, on| config.lsp_disabled = Some(!on),
                    ),
                )
                .description("A repository can turn them off for itself in its own settings."),
            ),
        )
        .group(default_formatter_group(view, app))
        .group(per_language_formatters_group(view, app));

    let notifications_page = SettingPage::new("Notifications")
        .icon(Icon::new(IconName::Bell))
        .group(
            SettingGroup::new()
                .title("When to notify")
                .item(SettingItem::new(
                    "An agent needs input",
                    switch(
                        view,
                        |config| notifications(config).notify_on_needs_input,
                        |config, on| notify(config).notify_on_needs_input = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "An agent finishes a turn",
                    switch(
                        view,
                        |config| notifications(config).notify_on_turn_finished,
                        |config, on| notify(config).notify_on_turn_finished = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new()
                .title("How")
                .item(SettingItem::new(
                    "Play a sound",
                    switch(
                        view,
                        |config| notifications(config).play_sound,
                        |config, on| notify(config).play_sound = Some(on),
                    ),
                ))
                .item(
                    SettingItem::new(
                        "Sound",
                        choice(
                            view,
                            SOUNDS,
                            |config| notifications(config).sound_name.into(),
                            |config, name| {
                                // Chosen, it is heard, as in System Settings.
                                crate::native::play_sound(&name);
                                notify(config).sound_name = Some(name.to_string());
                            },
                        ),
                    )
                    .description("One of the system's alert sounds."),
                )
                .item(SettingItem::new(
                    "Count waiting agents on the Dock icon",
                    switch(
                        view,
                        |config| notifications(config).show_dock_badge,
                        |config, on| notify(config).show_dock_badge = Some(on),
                    ),
                ))
                .item(
                    SettingItem::new(
                        "Silence all notifications",
                        switch(
                            view,
                            |config| notifications(config).silenced,
                            |config, on| notify(config).silenced = Some(on),
                        ),
                    )
                    .description("Agents are still marked in the sidebar and the Attention list."),
                ),
        );

    let agents = SettingPage::new("Agents")
        .icon(Icon::new(IconName::Bot))
        .group(
            SettingGroup::new()
                .title("Tools offered to agents")
                .description("What agents running in Tempest may ask it to do.")
                .item(SettingItem::new(
                    "Show a web page",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_webpage),
                        |config, on| tools(config).show_webpage = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Show a Mermaid diagram",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_mermaid_diagram),
                        |config, on| tools(config).show_mermaid_diagram = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Show markdown",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.show_markdown),
                        |config, on| tools(config).show_markdown = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Launch and message other agents",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.agent_control),
                        |config, on| tools(config).agent_control = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Drive browser panes",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.browser_control),
                        |config, on| tools(config).browser_control = Some(on),
                    ),
                ))
                .item(SettingItem::new(
                    "Evaluate JavaScript in browser panes",
                    switch(
                        view,
                        |config| tool_on(config, |tools| tools.browser_eval),
                        |config, on| tools(config).browser_eval = Some(on),
                    ),
                )),
        )
        .group(
            SettingGroup::new()
                .title("Change Review")
                .description(
                    "Two independent reviewers check a worktree's change, and only what needs doing is reported. Invoke `/tempest:change-review` in Claude Code, Antigravity, Pi, or Mistral Vibe (or write `tempest:change-review` in Codex) to run one from an agent session; `tempest review` runs one from a terminal whatever is chosen here.",
                )
                .item(
                    SettingItem::new(
                        "Review changes before a pull request",
                        choice(
                            view,
                            &ChangeReviewMode::ALL.map(|mode| (mode.key(), mode.label())),
                            |config| config.change_review.unwrap_or_default().key().into(),
                            |config, key| {
                                config.change_review = ChangeReviewMode::from_key(&key);
                            },
                        ),
                    )
                    .description(
                        "Off: agents are not offered it. When asked: agents run it when you ask for one. Before every pull request: agents are told to run it, and fix what it finds, before opening one. Applies to agents started from now on.",
                    ),
                )
                .item(
                    SettingItem::new(
                        "Verification & harm backend",
                        choice(
                            view,
                            &ChangeReviewBackend::ALL
                                .map(|backend| (backend.key(), backend.label())),
                            |config| config.change_review_backend().key().into(),
                            |config, key| {
                                if let Some(backend) = ChangeReviewBackend::from_key(&key) {
                                    config.set_change_review_backend(backend);
                                }
                            },
                        ),
                    )
                    .description(
                        "Paid frontier (default): runs every stage on existing paid models. Local oMLX (Qwen4 hybrid): shifts Stage::Check and Stage::Harm to local oMLX (~49% lower Claude spend) while keeping Discovery, Pairing, Reading, and second-opinion on paid models. Measured trade-off: local Stage::Check sends more debatable judgement calls into provisional Fix (70/104 vs. Opus 39–44/104) before paid Stage::Reading filters them. Falls back to paid models with a report note if oMLX is unavailable. Takes effect immediately without restarting.",
                    ),
                )
                .item(
                    SettingItem::new("Local oMLX endpoint", {
                        let view = view.clone();
                        SettingField::render(move |_, _, cx| {
                            let input = view.upgrade().and_then(|app| {
                                Some(app.read(cx).argument_inputs.as_ref()?.local_omlx_endpoint())
                            });
                            let Some(input) = input else {
                                return div().into_any_element();
                            };
                            div()
                                .w(px(260.))
                                .rounded_md()
                                .border_1()
                                .border_color(theme::surface1())
                                .child(Input::new(&input).appearance(false))
                                .into_any_element()
                        })
                    })
                    .description(format!(
                        "Loopback http:// URL with no path or credentials (leave empty for {DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT})."
                    )),
                )
                .item(
                    SettingItem::new(
                        "Local oMLX model",
                        text(
                            view,
                            |config| {
                                config
                                    .change_review_local_omlx
                                    .as_ref()
                                    .and_then(|c| c.model.clone())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut local =
                                    config.change_review_local_omlx.clone().unwrap_or_default();
                                local.model = kept(value);
                                config.change_review_local_omlx = local.normalized();
                            },
                        ),
                    )
                    .description(format!(
                        "Model ID served by oMLX for Stage::Check and Stage::Harm (leave empty for {DEFAULT_CHANGE_REVIEW_OMLX_MODEL})."
                    )),
                )
                .item(
                    SettingItem::new(
                        "Second-opinion shadow trial for follow-ups",
                        switch(
                            view,
                            AppConfig::change_review_second_opinion_enabled,
                            AppConfig::set_change_review_second_opinion_enabled,
                        ),
                    )
                    .description(
                        "Opt-in shadow trial (off by default). After a complete first review settles, independently asks gpt-6.1-terra (medium) about eligible focused Follow-ups in newly added files and records only local metadata in change-review-second-opinion.jsonl without changing the report or agent instructions.",
                    ),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Browser automation")
                .description(
                    "Agent browser tabs use an isolated per-worktree cookie store and are restricted to local development origins unless you hand back an external site.",
                )
                .item(SettingItem::new(
                    "Animate agent cursor and highlights",
                    switch(
                        view,
                        |config| {
                            config
                                .browser_automation
                                .as_ref()
                                .and_then(|b| b.overlay_animations)
                                != Some(false)
                        },
                        |config, on| {
                            config
                                .browser_automation
                                .get_or_insert_with(Default::default)
                                .overlay_animations = Some(on);
                        },
                    ),
                ))
                .item(
                    SettingItem::new(
                        "Allow JavaScript evaluation on approved remote sites",
                        switch(
                            view,
                            |config| {
                                config
                                    .browser_automation
                                    .as_ref()
                                    .and_then(|b| b.eval_on_remote_origins)
                                    == Some(true)
                            },
                            |config, on| {
                                config
                                    .browser_automation
                                    .get_or_insert_with(Default::default)
                                    .eval_on_remote_origins = Some(on);
                            },
                        ),
                    )
                    .description(
                        "Off by default: browser_eval only runs on localhost/loopback origins unless enabled.",
                    ),
                ),
        )
        .group(
            SettingGroup::new()
                .title("New pull requests")
                .description(
                    "What a pull request you open from now on is watched for from the start, as if chosen in its menu in the Session panel. Each one can still be changed there; pull requests already open are left as they are.",
                )
                .item(
                    SettingItem::new(
                        "Auto-fix",
                        switch(
                            view,
                            |config| pr_default_on(config, |d| d.auto_fix),
                            |config, on| set_pr_default(config, |d| &mut d.auto_fix, on),
                        ),
                    )
                    .description(
                        "Tell the agent that opened it about merge conflicts, failing checks and review feedback.",
                    ),
                )
                .item(
                    SettingItem::new(
                        "Merge when ready",
                        switch(
                            view,
                            |config| pr_default_on(config, |d| d.merge_when_ready),
                            |config, on| set_pr_default(config, |d| &mut d.merge_when_ready, on),
                        ),
                    )
                    .description("Merge once the checks pass and GitHub says it can be merged, and inform the session."),
                )
                .item(
                    SettingItem::new(
                        "Auto-archive on merge or close",
                        switch(
                            view,
                            |config| pr_default_on(config, |d| d.auto_archive),
                            |config, on| set_pr_default(config, |d| &mut d.auto_archive, on),
                        ),
                    )
                    .description("Archive the worktree it was opened from once it is merged or closed."),
                ),
        )
        .group(watched_pull_requests_group(view, app))
        .group(
            SettingGroup::new()
                .title("PR Triage")
                .description(
                    "Classifies incoming pull requests into straightforward (low-risk, contained, in your area) versus needing deeper human review. You can also edit this from Setup inside PR Triage.",
                )
                .item(
                    SettingItem::new(
                        "Area of responsibility",
                        text(
                            view,
                            |config| {
                                config
                                    .pr_triage
                                    .as_ref()
                                    .map(|t| t.area_of_responsibility.clone())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut triage = config.pr_triage.clone().unwrap_or_default();
                                triage.area_of_responsibility = value.to_string();
                                config.pr_triage = triage.normalized();
                            },
                        ),
                    )
                    .description(
                        "Areas, folders, services, or domains you own. Straightforward PRs must stay within this area.",
                    ),
                )
                .item(
                    SettingItem::new(
                        "Additional review criteria",
                        text(
                            view,
                            |config| {
                                config
                                    .pr_triage
                                    .as_ref()
                                    .and_then(|t| t.extra_criteria.clone())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut triage = config.pr_triage.clone().unwrap_or_default();
                                triage.extra_criteria = kept(value);
                                config.pr_triage = triage.normalized();
                            },
                        ),
                    )
                    .description("Optional extra rules for what requires human review."),
                )
                .item(
                    SettingItem::new(
                        "Classification agent",
                        choice(
                            view,
                            &[
                                ("auto", "Auto (first installed)"),
                                ("claude", "Claude"),
                                ("codex", "Codex"),
                                ("antigravity", "Antigravity"),
                                ("vibe", "Mistral Vibe"),
                            ],
                            |config| {
                                config
                                    .pr_triage
                                    .as_ref()
                                    .and_then(|t| t.agent)
                                    .map(|a| a.as_str())
                                    .unwrap_or("auto")
                                    .into()
                            },
                            |config, value| {
                                use tempest_core::pr::understanding::ReviewAgentKind;
                                let mut triage = config.pr_triage.clone().unwrap_or_default();
                                triage.agent = match value.as_ref() {
                                    "claude" => Some(ReviewAgentKind::Claude),
                                    "codex" => Some(ReviewAgentKind::Codex),
                                    "antigravity" => Some(ReviewAgentKind::Antigravity),
                                    "vibe" => Some(ReviewAgentKind::Vibe),
                                    _ => None,
                                };
                                config.pr_triage = triage.normalized();
                            },
                        ),
                    )
                    .description("Headless agent used to classify pull requests in PR Triage."),
                )
                .item(
                    SettingItem::new(
                        "Include team review requests",
                        switch(
                            view,
                            |config| {
                                config
                                    .pr_triage
                                    .as_ref()
                                    .is_some_and(|t| t.should_include_team_reviews())
                            },
                            |config, on| {
                                let mut triage = config.pr_triage.clone().unwrap_or_default();
                                triage.include_team_reviews = on.then_some(true);
                                config.pr_triage = triage.normalized();
                            },
                        ),
                    )
                    .description(
                        "Also show pull requests requesting review from one of your GitHub teams.",
                    ),
                ),
        )
        .group(
            SettingGroup::new().title("Subscriptions").item(
                SettingItem::new(
                    "Show plan usage in the status bar",
                    switch(
                        view,
                        |config| config.subscription_quotas_disabled != Some(true),
                        |config, on| config.subscription_quotas_disabled = Some(!on),
                    ),
                )
                .description(
                    "Asks Claude, Codex and Antigravity how much of each plan is used, every five minutes.",
                ),
            ),
        )
        .group(
            SettingGroup::new()
                .title("oMLX (local models)")
                .description(
                    "Launch Claude, Codex, Pi, or Mistral Vibe through omlx-cli to use locally hosted models. Leave fields empty to use oMLX's own settings and interactive model picker.",
                )
                .item(
                    SettingItem::new(
                        "Default model",
                        text(
                            view,
                            |config| {
                                config
                                    .omlx
                                    .as_ref()
                                    .and_then(|o| o.model.clone())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut omlx = config.omlx.clone().unwrap_or_default();
                                omlx.model = kept(value);
                                config.omlx = omlx.normalized();
                            },
                        ),
                    )
                    .description("Optional model id passed via --model when none is specified."),
                )
                .item(
                    SettingItem::new(
                        "Server host",
                        text(
                            view,
                            |config| {
                                config
                                    .omlx
                                    .as_ref()
                                    .and_then(|o| o.host.clone())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut omlx = config.omlx.clone().unwrap_or_default();
                                omlx.host = kept(value);
                                config.omlx = omlx.normalized();
                            },
                        ),
                    )
                    .description("Optional oMLX server host passed via --host (default: from oMLX settings)."),
                )
                .item(
                    SettingItem::new(
                        "Server port",
                        text(
                            view,
                            |config| {
                                config
                                    .omlx
                                    .as_ref()
                                    .and_then(|o| o.port)
                                    .map(|p| p.to_string())
                                    .unwrap_or_default()
                                    .into()
                            },
                            |config, value| {
                                let mut omlx = config.omlx.clone().unwrap_or_default();
                                let trimmed = value.trim();
                                if trimmed.is_empty() {
                                    omlx.port = None;
                                } else if let Ok(port) = trimmed.parse::<u16>()
                                    && port > 0
                                {
                                    omlx.port = Some(port);
                                }
                                config.omlx = omlx.normalized();
                            },
                        ),
                    )
                    .description("Optional oMLX server port passed via --port (default: from oMLX settings)."),
                ),
        );

    let path = |title: &'static str, get: Get<SharedString>, set: Set<SharedString>| {
        SettingItem::new(title, text(view, get, set))
    };
    // Inputs of their own: a field kept in step with the settings would
    // take away a space as soon as it was typed.
    let mut extra = SettingGroup::new().title("Extra arguments").description(
        "Given to each agent whenever Tempest starts it, with spaces between; put quotes round one that has a space in it.",
    );
    for program in ARGUMENT_PROGRAMS {
        let view = view.clone();
        extra = extra.item(SettingItem::render(move |_, _, cx| {
            let input =
                view.upgrade().and_then(|app| app.read(cx).argument_inputs.as_ref()?.of(program));
            let Some(input) = input else {
                return div().into_any_element();
            };
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_3()
                .child(div().w(px(64.)).flex_none().text_size(px(13.)).child(program))
                .child(
                    div()
                        .flex_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(&input).appearance(false)),
                )
                .into_any_element()
        }));
    }
    let agents = agents.group(extra);

    let programs = SettingPage::new("Programs")
        .icon(Icon::new(IconName::SquareTerminal))
        .description("Where each program is. Left empty, it is looked for on your PATH.")
        .group(
            SettingGroup::new()
                .title("Version control")
                .item(path("git", |c| shown(&c.git_path), |c, v| c.git_path = kept(v)))
                .item(path("jj", |c| shown(&c.jj_path), |c, v| c.jj_path = kept(v)))
                .item(path("gh", |c| shown(&c.gh_path), |c, v| c.gh_path = kept(v))),
        )
        .group(
            SettingGroup::new()
                .title("Agents")
                .item(path("claude", |c| shown(&c.claude_path), |c, v| c.claude_path = kept(v)))
                .item(path("codex", |c| shown(&c.codex_path), |c, v| c.codex_path = kept(v)))
                .item(path("pi", |c| shown(&c.pi_path), |c, v| c.pi_path = kept(v)))
                .item(path(
                    "agy",
                    |c| shown(&c.antigravity_path),
                    |c, v| c.antigravity_path = kept(v),
                ))
                .item(path("vibe", |c| shown(&c.vibe_path), |c, v| c.vibe_path = kept(v))),
        )
        .group(
            SettingGroup::new()
                .title("Local models")
                .description(
                    "Left empty, Tempest checks your PATH and /Applications/oMLX.app/Contents/MacOS/omlx-cli.",
                )
                .item(path(
                    "omlx-cli",
                    |c| shown(&c.omlx_path),
                    |c, v| c.omlx_path = kept(v),
                )),
        );

    let mut pages = vec![
        general,
        editor,
        notifications_page,
        agents,
        environment_page(view),
        super::hosts::hosts_page(view, app),
        keyboard_page(view),
        programs,
        diagnostics_page(view, app),
        super::phone::phone_page(view),
        super::linear::linear_page(view),
        super::ptrack::ptrack_page(view)
            .group(super::linear::auto_pickup_group(view, IssueTracker::Ptrack)),
        super::claude_cloud::claude_cloud_page(view),
        pr_auto_review_page(view, app),
    ];
    if app.computer.available {
        pages.push(super::computer::computer_use_page(view));
    }
    pages
}

impl AppCore {
    pub(super) fn with_env_keychain_secrets<T>(f: impl FnOnce(Option<&dyn SecretStore>) -> T) -> T {
        let keychain = MacKeychain::from_env().ok();
        let secrets = keychain.as_ref().map(|k| k as &dyn SecretStore);
        f(secrets)
    }
}

pub(super) fn new_pr_auto_review_inputs(
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> super::pr_auto_review::PrAutoReviewSettingsInputs {
    let block_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
    let allow_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
    cx.subscribe_in(&block_input, window, |this, _, event: &InputEvent, window, cx| {
        if let InputEvent::PressEnter { .. } = event {
            this.add_auto_review_repo_entry(false, window, cx);
        }
    })
    .detach();
    cx.subscribe_in(&allow_input, window, |this, _, event: &InputEvent, window, cx| {
        if let InputEvent::PressEnter { .. } = event {
            this.add_auto_review_repo_entry(true, window, cx);
        }
    })
    .detach();
    super::pr_auto_review::PrAutoReviewSettingsInputs { block_input, allow_input, error: None }
}

impl AppView {
    pub(super) fn add_auto_review_repo_entry(
        &mut self,
        allow_list: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.pr_auto_review_inputs.as_mut() else {
            return;
        };
        let input =
            if allow_list { inputs.allow_input.clone() } else { inputs.block_input.clone() };
        let raw = input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            return;
        }
        if !tempest_core::config::PrAutoReviewConfig::is_valid_repo_slug(&raw) {
            inputs.error =
                Some(format!("'{raw}' is not a valid GitHub repository (use owner/repo)."));
            cx.notify();
            return;
        }
        inputs.error = None;
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.add_auto_review_repo_slug(allow_list, raw, cx);
    }

    pub(super) fn add_auto_review_repo_slug(
        &mut self,
        allow_list: bool,
        slug: String,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            move |config| {
                let mut auto = config.pr_auto_review_config();
                if allow_list {
                    auto.allow_list.push(slug);
                } else {
                    auto.block_list.push(slug);
                }
                config.pr_auto_review = auto.normalized();
            },
            cx,
        );
    }

    pub(super) fn remove_auto_review_repo_slug(
        &mut self,
        allow_list: bool,
        slug: String,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            move |config| {
                let mut auto = config.pr_auto_review_config();
                let list = if allow_list { &mut auto.allow_list } else { &mut auto.block_list };
                list.retain(|entry| !entry.eq_ignore_ascii_case(&slug));
                config.pr_auto_review = auto.normalized();
            },
            cx,
        );
    }
}

fn pr_auto_review_page(view: &WeakEntity<AppView>, app: &AppCore) -> SettingPage {
    let cfg = app.config.pr_auto_review_config();
    let in_progress_count = app.in_progress_auto_review_count();
    let last_poll_error = app.pr_auto_review.last_poll_error.clone();
    let active_labels: Vec<String> = app
        .pr_auto_review
        .in_progress
        .iter()
        .map(|((o, r, n), run)| format!("{o}/{r}#{n} — {}", run.info.stage))
        .collect();

    let (reader_global, writer_global) = (view.clone(), view.clone());
    let global_switch = SettingField::switch(
        move |cx| {
            reader_global
                .upgrade()
                .map(|app| {
                    app.read(cx).core.read(cx).config.pr_auto_review_config().is_globally_enabled()
                })
                .unwrap_or(true)
        },
        move |on, cx| {
            let Some(app) = writer_global.upgrade() else {
                return;
            };
            // Route through the window prompt when turning off with reviews in progress.
            let window = app.read(cx).window_handle;
            let app_entity = app.clone();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    app_entity.update(cx, |this, cx| {
                        this.set_pr_auto_review_global_with_prompt(on, window, cx);
                    });
                });
            });
        },
    );

    let (reader_policy, writer_policy) = (view.clone(), view.clone());
    let policy_dropdown = SettingField::dropdown(
        AutoReviewRepoPolicy::ALL
            .iter()
            .map(|p| (SharedString::from(p.key()), SharedString::from(p.label())))
            .collect(),
        move |cx| {
            reader_policy
                .upgrade()
                .map(|app| {
                    SharedString::from(
                        app.read(cx).core.read(cx).config.pr_auto_review_config().policy.key(),
                    )
                })
                .unwrap_or_else(|| SharedString::from(AutoReviewRepoPolicy::Off.key()))
        },
        move |key: SharedString, cx| {
            if let Some(app) = writer_policy.upgrade()
                && let Some(policy) = AutoReviewRepoPolicy::from_key(key.as_ref())
            {
                app.update(cx, |this, cx| {
                    this.change_config(
                        move |config| {
                            let mut auto = config.pr_auto_review_config();
                            auto.policy = policy;
                            config.pr_auto_review = auto.normalized();
                        },
                        cx,
                    );
                });
            }
        },
    );

    let cooldown_field = number(
        view,
        NumberFieldOptions { min: 1.0, max: 1440.0, step: 1.0 },
        |config| f64::from(config.pr_auto_review_config().effective_cooldown_minutes()),
        |config, val| {
            let mut auto = config.pr_auto_review_config();
            auto.cooldown_minutes = Some((val.round() as u32).clamp(1, 1440));
            config.pr_auto_review = auto.normalized();
        },
    );

    let max_runs_field = number(
        view,
        NumberFieldOptions { min: 1.0, max: 50.0, step: 1.0 },
        |config| f64::from(config.pr_auto_review_config().effective_max_auto_reviews()),
        |config, val| {
            let mut auto = config.pr_auto_review_config();
            auto.max_auto_reviews = Some((val.round() as u32).clamp(1, 50));
            config.pr_auto_review = auto.normalized();
        },
    );

    let max_concurrent_field = number(
        view,
        NumberFieldOptions { min: 1.0, max: 10.0, step: 1.0 },
        |config| config.pr_auto_review_config().effective_max_concurrent_reviews() as f64,
        |config, val| {
            let mut auto = config.pr_auto_review_config();
            auto.max_concurrent_reviews = Some((val.round() as u32).clamp(1, 10));
            config.pr_auto_review = auto.normalized();
        },
    );

    let global_group = SettingGroup::new()
        .title("Global control")
        .description(
            "Automatically run Tempest reviews on open pull requests assigned directly to you (not team review requests). Comments are always drafted for your approval before anything is posted to GitHub.",
        )
        .item(
            SettingItem::new("Enable PR Auto-Review globally", global_switch).description(
                "Mirrors the toolbar icon next to Notifications. When off, disables all automatic reviews regardless of the repository policy below.",
            ),
        )
        .item(SettingItem::render({
            let view = view.clone();
            move |_, _, _cx| {
                let (status_text, status_color) = if in_progress_count > 0 {
                    (
                        format!(
                            "{in_progress_count} {} in progress: {}",
                            if in_progress_count == 1 { "review" } else { "reviews" },
                            active_labels.join(", ")
                        ),
                        theme::green(),
                    )
                } else if !cfg.is_globally_enabled() {
                    ("Disabled globally from the toolbar.".to_owned(), theme::overlay())
                } else if cfg.policy == AutoReviewRepoPolicy::Off {
                    ("Turned off in repository policy.".to_owned(), theme::overlay())
                } else if let Some(err) = &last_poll_error {
                    (format!("Polling failed: {err}"), theme::red())
                } else {
                    ("Active and watching pull requests assigned to you.".to_owned(), theme::blue())
                };
                let cancel_view = view.clone();
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(12.))
                            .text_color(status_color)
                            .child(Icon::new(IconName::Bot).with_size(px(13.)))
                            .child(status_text),
                    )
                    .when(in_progress_count > 0, |row| {
                        row.child(
                            Button::new("settings-auto-review-cancel-all")
                                .danger()
                                .xsmall()
                                .label("Cancel All")
                                .on_click(move |_, _, cx| {
                                    if let Some(app) = cancel_view.upgrade() {
                                        app.update(cx, |this, cx| {
                                            this.core.update(cx, |core, cx| {
                                                core.cancel_all_pr_auto_reviews(true, cx);
                                            });
                                        });
                                    }
                                }),
                        )
                    })
                    .into_any_element()
            }
        }));

    let repo_policy_group = SettingGroup::new()
        .title("Repository policy")
        .description("Choose which GitHub repositories are eligible for automatic reviews.")
        .item(
            SettingItem::new("Apply auto-reviews to", policy_dropdown).description(
                "All repositories except block list, only repositories on allow list, or turned off entirely.",
            ),
        )
        .item(render_repo_list_setting(
            view,
            false,
            "Block list",
            "Repositories excluded when applying to all repositories (owner/repo).",
        ))
        .item(render_repo_list_setting(
            view,
            true,
            "Allow list",
            "Repositories included when applying only to the allow list (owner/repo).",
        ));

    let guardrails_group = SettingGroup::new()
        .title("Timing & guardrails")
        .description(
            "Draft pull requests are always ignored automatically. Automatic reviews also wait until CI checks finish and skip pull requests with merge conflicts or changes requested by another human reviewer.",
        )
        .item(
            SettingItem::new("Cooldown period (minutes)", cooldown_field).description(format!(
                "Wait at least this many minutes after creation, readiness, assignment, or a push before automatically reviewing. Default: {DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES} minutes (may be lowered down to 1 minute)."
            )),
        )
        .item(
            SettingItem::new("Automatic reviews per PR", max_runs_field).description(format!(
                "Maximum number of automatic reviews per pull request. Default: {DEFAULT_MAX_AUTO_REVIEWS}. You can always run a manual Fresh Review or Re-review from the Auto-Review tab."
            )),
        )
        .item(
            SettingItem::new("Max concurrent reviews", max_concurrent_field)
                .description(format!(
                    "Maximum number of Tempest PR reviews allowed to run at the same time. Additional reviews wait in a queue. Default: {DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS}."
                ))
                .keywords([
                    "prAutoReview",
                    "maxConcurrentReviews",
                    "concurrency",
                    "throttle",
                    "parallel",
                ]),
        );

    SettingPage::new("PR Auto-Review")
        .icon(Icon::new(IconName::Bot))
        .description("Automatic Tempest reviews for pull requests assigned to you.")
        .group(global_group)
        .group(repo_policy_group)
        .group(guardrails_group)
}

fn render_repo_list_setting(
    view: &WeakEntity<AppView>,
    allow_list: bool,
    title: &'static str,
    description: &'static str,
) -> SettingItem {
    let view = view.clone();
    SettingItem::render(move |_, _, cx| {
        let Some(app) = view.upgrade() else {
            return div().into_any_element();
        };
        let (list, input_opt, error) = {
            let app_ref = app.read(cx);
            let cfg = app_ref.core.read(cx).config.pr_auto_review_config();
            let list = if allow_list { cfg.allow_list } else { cfg.block_list };
            let input_opt = app_ref
                .pr_auto_review_inputs
                .as_ref()
                .map(|i| if allow_list { i.allow_input.clone() } else { i.block_input.clone() });
            let error = app_ref.pr_auto_review_inputs.as_ref().and_then(|i| i.error.clone());
            (list, input_opt, error)
        };
        let kind = if allow_list { "allow" } else { "block" };
        let add_view = view.clone();

        let mut chips = div().flex().flex_wrap().items_center().gap_1p5();
        if list.is_empty() {
            chips = chips.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::overlay())
                    .child("No repositories listed."),
            );
        } else {
            for slug in &list {
                let rm_view = view.clone();
                let slug_rm = slug.clone();
                chips = chips.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .bg(theme::surface0())
                        .border_1()
                        .border_color(theme::surface1())
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.5))
                        .text_color(theme::text())
                        .child(slug.clone())
                        .child(
                            div()
                                .id(SharedString::from(format!("auto-review-rm-{kind}-{slug}")))
                                .cursor_pointer()
                                .text_color(theme::overlay())
                                .hover(|s| s.text_color(theme::red()))
                                .on_click(move |_, _, cx| {
                                    if let Some(app) = rm_view.upgrade() {
                                        let slug_rm = slug_rm.clone();
                                        app.update(cx, |this, cx| {
                                            this.remove_auto_review_repo_slug(
                                                allow_list, slug_rm, cx,
                                            );
                                        });
                                    }
                                })
                                .child(Icon::new(IconName::X).with_size(px(11.))),
                        ),
                );
            }
        }

        let mut col = div().w_full().flex().flex_col().gap_1p5().child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_size(px(13.)).text_color(theme::text()).child(title))
                .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(description)),
        );
        if let Some(input) = input_opt {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&input).appearance(false)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("auto-review-add-{kind}")))
                            .debug_selector(move || format!("auto-review-add-{kind}"))
                            .small()
                            .outline()
                            .label("Add")
                            .on_click(move |_, window, cx| {
                                if let Some(app) = add_view.upgrade() {
                                    app.update(cx, |this, cx| {
                                        this.add_auto_review_repo_entry(allow_list, window, cx);
                                    });
                                }
                            }),
                    ),
            );
        }
        if let Some(err) = error {
            col = col.child(div().text_size(px(11.)).text_color(theme::red()).child(err));
        }
        col.child(chips).into_any_element()
    })
}

/// The last page, since only a build with the driver has it.
pub(super) const COMPUTER_USE_PAGE: usize = 14;

/// Map `TEMPEST_SETTINGS_PAGE` (page name or 0-based index) to its page
/// index in [`pages`], for smoke runs.
pub(super) fn page_index_for(wanted: &str) -> Option<usize> {
    let trimmed = wanted.trim();
    if let Ok(index) = trimmed.parse::<usize>() {
        return (index < COMPUTER_USE_PAGE).then_some(index);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "general" => Some(0),
        "editor" => Some(1),
        "notifications" => Some(2),
        "agents" => Some(3),
        "environment" => Some(4),
        "ssh hosts" | "ssh-hosts" | "hosts" => Some(5),
        "keyboard" => Some(6),
        "programs" => Some(7),
        "diagnostics" => Some(8),
        "phone" => Some(9),
        "linear" => Some(10),
        "ptrack" => Some(11),
        "claude-cloud" | "claude cloud" | "cloud" => Some(12),
        "pr-auto-review" | "pr auto-review" | "auto-review" | "autoreview" => Some(13),
        "computer-use" | "computer use" => Some(COMPUTER_USE_PAGE),
        _ => None,
    }
}

/// Derive LSP formatting support for `language` from the UI's cached server
/// states (populated via `LspNotice::State`), avoiding any lock on the LSP
/// registry during paint.
fn lsp_formatting_support(app: &AppCore, language: &str) -> LspFormattingSupport {
    let mut saw_any = false;
    for state in app.lsp_states.values() {
        let Some(advertises) = state.advertises_formatting else {
            continue;
        };
        let handles_language = tempest_lsp::recipes::RECIPES
            .iter()
            .find(|recipe| recipe.name == state.server_name)
            .map_or(state.language_id == language, |recipe| {
                recipe.language_ids.contains(&language)
            });
        if !handles_language {
            continue;
        }
        saw_any = true;
        if advertises {
            return LspFormattingSupport::Yes;
        }
    }
    if saw_any { LspFormattingSupport::No } else { LspFormattingSupport::Unknown }
}

fn default_formatter_group(view: &WeakEntity<AppView>, app: &AppCore) -> SettingGroup {
    let eligible = formatters::global_default_options(|lang| lsp_formatting_support(app, lang));
    let current = app.config.formatting.as_ref().and_then(|f| f.default_formatter.as_deref());
    let options = formatter_picker_options(&eligible, current);
    let mut keywords: Vec<SharedString> =
        vec!["formatter".into(), "formatting".into(), "defaultFormatter".into()];
    for option in &eligible {
        keywords.push(option.id.into());
        keywords.push(option.display_name.into());
    }
    let (reader, writer) = (view.clone(), view.clone());
    SettingGroup::new()
        .title("Formatters")
        .description(
            "Format Document and format on save use Prettier, gofmt, rustfmt and other external tools, falling back to the language server when none applies.",
        )
        .item(
            SettingItem::new(
                "Default formatter",
                SettingField::dropdown(
                    options,
                    move |cx| {
                        reader
                            .upgrade()
                            .and_then(|app| {
                                app.read(cx)
                                    .core
                                    .read(cx)
                                    .config
                                    .formatting
                                    .as_ref()
                                    .and_then(|f| f.default_formatter.clone())
                            })
                            .unwrap_or_default()
                            .into()
                    },
                    move |value, cx| {
                        let _ = writer.update(cx, |this, cx| {
                            this.change_config(
                                |config| {
                                    formatters::set_default_formatter(config, Some(value.as_ref()));
                                },
                                cx,
                            );
                        });
                    },
                ),
            )
            .description(
                "When set, every language uses this provider instead of picking automatically.",
            )
            .keywords(keywords),
        )
}

fn per_language_formatters_group(view: &WeakEntity<AppView>, app: &AppCore) -> SettingGroup {
    let mut languages: Vec<String> =
        formatters::COMMON_LANGUAGES.iter().map(|&id| id.to_owned()).collect();
    if let Some(configured) = app.config.formatting.as_ref().and_then(|f| f.languages.as_ref()) {
        for language in configured.keys() {
            if !languages.iter().any(|known| known == language) {
                languages.push(language.clone());
            }
        }
    }

    let mut group = SettingGroup::new().title("Formatters by language").description(
        "Force a specific formatter for one language, overriding the global default and project config.",
    );

    for language in languages {
        let eligible =
            formatters::eligible_for_language(&language, lsp_formatting_support(app, &language));
        let configured_entry = app
            .config
            .formatting
            .as_ref()
            .and_then(|f| f.languages.as_ref())
            .and_then(|langs| langs.get(&language));
        let current = configured_entry.and_then(|cfg| cfg.default_formatter.as_deref());
        let has_override = configured_entry.is_some();
        let format_on_save_override = configured_entry.and_then(|cfg| cfg.format_on_save);
        if eligible.is_empty() && !has_override {
            continue;
        }
        let options = formatter_picker_options(&eligible, current);
        let mut keywords: Vec<SharedString> =
            vec!["formatter".into(), "formatting".into(), SharedString::from(language.clone())];
        for option in &eligible {
            keywords.push(option.id.into());
            keywords.push(option.display_name.into());
        }
        let (reader, writer, remover) = (view.clone(), view.clone(), view.clone());
        let (lang_get, lang_set, lang_remove) =
            (language.clone(), language.clone(), language.clone());
        let field = if has_override {
            SettingField::render(move |render_opts, _, cx| {
                let selected: SharedString = reader
                    .upgrade()
                    .and_then(|app| {
                        app.read(cx)
                            .core
                            .read(cx)
                            .config
                            .formatting
                            .as_ref()
                            .and_then(|f| f.languages.as_ref())
                            .and_then(|langs| langs.get(&lang_get))
                            .and_then(|cfg| cfg.default_formatter.clone())
                    })
                    .unwrap_or_default()
                    .into();
                let selected_label = options
                    .iter()
                    .find(|(value, _)| *value == selected)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| selected.clone());
                let menu_options = options.clone();
                let menu_selected = selected.clone();
                let menu_writer = writer.clone();
                let menu_lang = lang_set.clone();
                let remove_writer = remover.clone();
                let remove_lang = lang_remove.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("formatter-lang-{lang_get}")))
                            .label(selected_label)
                            .dropdown_caret(true)
                            .outline()
                            .with_size(render_opts.size())
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                menu_options.iter().fold(menu, |menu, (value, label)| {
                                    let checked = menu_selected == *value;
                                    let chosen = value.clone();
                                    let writer = menu_writer.clone();
                                    let lang = menu_lang.clone();
                                    menu.item(
                                        PopupMenuItem::new(label.clone())
                                            .checked(checked)
                                            .on_click(move |_, _, cx| {
                                                let _ = writer.update(cx, |this, cx| {
                                                    this.change_config(
                                                        |config| {
                                                            formatters::set_language_formatter(
                                                                config,
                                                                &lang,
                                                                Some(chosen.as_ref()),
                                                            );
                                                        },
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                })
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("formatter-remove-{lang_get}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip("Remove language override")
                            .on_click(move |_, _, cx| {
                                let _ = remove_writer.update(cx, |this, cx| {
                                    this.change_config(
                                        |config| {
                                            formatters::remove_language_formatting(
                                                config,
                                                &remove_lang,
                                            );
                                        },
                                        cx,
                                    );
                                });
                            }),
                    )
                    .into_any_element()
            })
        } else {
            SettingField::dropdown(
                options,
                move |cx| {
                    reader
                        .upgrade()
                        .and_then(|app| {
                            app.read(cx)
                                .core
                                .read(cx)
                                .config
                                .formatting
                                .as_ref()
                                .and_then(|f| f.languages.as_ref())
                                .and_then(|langs| langs.get(&lang_get))
                                .and_then(|cfg| cfg.default_formatter.clone())
                        })
                        .unwrap_or_default()
                        .into()
                },
                move |value, cx| {
                    let _ = writer.update(cx, |this, cx| {
                        this.change_config(
                            |config| {
                                formatters::set_language_formatter(
                                    config,
                                    &lang_set,
                                    Some(value.as_ref()),
                                );
                            },
                            cx,
                        );
                    });
                },
            )
        };
        let mut item = SettingItem::new(language_display_name(&language), field).keywords(keywords);
        if let Some(on_save) = format_on_save_override {
            item = item.description(if on_save {
                "formatOnSave is enabled for this language in config.json."
            } else {
                "formatOnSave is disabled for this language in config.json."
            });
        }
        group = group.item(item);
    }

    group
}

/// Performance diagnostics and opt-in review statistics.
fn diagnostics_page(view: &WeakEntity<AppView>, app: &AppCore) -> SettingPage {
    let perf_log_path = app.paths.perf_log_file().to_string_lossy().into_owned();
    let review_log_path = app.paths.review_telemetry_file().to_string_lossy().into_owned();
    let threshold_options =
        NumberFieldOptions { min: 0.0, max: MAX_PERF_THRESHOLD_MS as f64, step: 50.0 };
    let reset_view = view.clone();
    let copy_path = perf_log_path.clone();
    let export_view = view.clone();
    let copy_summary_view = view.clone();
    let clear_view = view.clone();
    let copy_review_path = review_log_path.clone();
    let reveal_review_path = review_log_path.clone();

    SettingPage::new("Diagnostics")
        .icon(Icon::new(IconName::Cpu))
        .description("Local diagnostics and opt-in review statistics. Nothing is sent automatically.")
        .group(
            SettingGroup::new()
                .title("Performance log")
                .item(
                    SettingItem::new(
                        "Background performance log",
                        switch(
                            view,
                            |config| {
                                PerformanceLoggingConfig::resolve(
                                    config.performance_logging.as_ref(),
                                )
                                .enabled
                            },
                            AppConfig::set_performance_logging_enabled,
                        ),
                    )
                    .description(
                        "Writes JSONL entries for slow background tasks and event-loop stalls.",
                    )
                    .keywords(["diagnostics", "performance", "performanceLogging", "jsonl", "log"]),
                )
                .item(
                    SettingItem::new(
                        "Slow task threshold (ms)",
                        number(
                            view,
                            threshold_options.clone(),
                            |config| {
                                PerformanceLoggingConfig::resolve(
                                    config.performance_logging.as_ref(),
                                )
                                .slow_task_threshold_ms as f64
                            },
                            AppConfig::set_slow_task_threshold_ms,
                        ),
                    )
                    .description(format!(
                        "Tasks slower than this are recorded (0–60,000 ms, default {DEFAULT_SLOW_TASK_THRESHOLD_MS} ms)."
                    ))
                    .keywords([
                        "diagnostics",
                        "slowTaskThresholdMs",
                        "slow task",
                        "threshold",
                        "performance",
                    ]),
                )
                .item(
                    SettingItem::new(
                        "Event loop lag threshold (ms)",
                        number(
                            view,
                            threshold_options,
                            |config| {
                                PerformanceLoggingConfig::resolve(
                                    config.performance_logging.as_ref(),
                                )
                                .event_loop_lag_threshold_ms as f64
                            },
                            AppConfig::set_event_loop_lag_threshold_ms,
                        ),
                    )
                    .description(format!(
                        "Stalls longer than this are recorded (0–60,000 ms, default {DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS} ms)."
                    ))
                    .keywords([
                        "diagnostics",
                        "eventLoopLagThresholdMs",
                        "event loop",
                        "lag",
                        "threshold",
                        "performance",
                    ]),
                )
                .item(
                    SettingItem::render(move |_, _, cx| {
                        let is_default = reset_view.upgrade().is_none_or(|app| {
                            PerformanceLoggingConfig::resolve(
                                app.read(cx).core.read(cx).config.performance_logging.as_ref(),
                            )
                            .thresholds_are_default()
                        });
                        let reset = reset_view.clone();
                        div()
                            .w_full()
                            .flex()
                            .justify_end()
                            .child({
                                let button = div().child(
                                    Button::new("diagnostics-reset-thresholds")
                                        .outline()
                                        .xsmall()
                                        .label("Reset Thresholds")
                                        .disabled(is_default)
                                        .on_click(move |_, _, cx| {
                                            let _ = reset.update(cx, |this, cx| {
                                                this.change_config(
                                                    AppConfig::reset_performance_logging_thresholds,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                                #[cfg(test)]
                                let button =
                                    button.debug_selector(|| "diagnostics-reset-thresholds".into());
                                button
                            })
                            .into_any_element()
                    })
                    .keywords(["diagnostics", "reset", "thresholds", "performance"]),
                )
                .item(
                    SettingItem::render(move |_, _, _| {
                        let path_to_copy = copy_path.clone();
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .px_3()
                            .py_2()
                            .bg(theme::surface0())
                            .border_1()
                            .border_color(theme::surface1())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(tempest_ui::theme::mono_font())
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .truncate()
                                    .child(perf_log_path.clone()),
                            )
                            .child(
                                Button::new("diagnostics-copy-log-path")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .tooltip("Copy log path")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(
                                            gpui_kit::ClipboardItem::new_string(
                                                path_to_copy.clone(),
                                            ),
                                        );
                                    }),
                            )
                            .into_any_element()
                    })
                    .keywords(["diagnostics", "log", "path", "backend.jsonl", "performance"]),
                ),
        )
        .group(
            SettingGroup::new()
                .title("Review statistics")
                .description(
                    "Opt-in local metrics for PR Review and Change Review so you can export redacted files to share or analyze in a Tempest session. Never records source code, diffs, comments, or prompts.",
                )
                .item(
                    SettingItem::new(
                        "Gather PR Review and Change Review statistics",
                        switch(
                            view,
                            AppConfig::review_telemetry_enabled,
                            AppConfig::set_review_telemetry_enabled,
                        ),
                    )
                    .description(
                        "Off by default. Records timings, guide verification, findings breakdown, and feature usage to a private local JSONL log.",
                    )
                    .keywords([
                        "diagnostics",
                        "review",
                        "pr review",
                        "change review",
                        "statistics",
                        "telemetry",
                        "reviewTelemetry",
                        "self-improvement",
                    ]),
                )
                .item(
                    SettingItem::render(move |_, _, _| {
                        let export = export_view.clone();
                        let copy_summary = copy_summary_view.clone();
                        let clear = clear_view.clone();
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child({
                                let btn = div().child(
                                    Button::new("diagnostics-review-stats-export")
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .label("Export Redacted Bundle…")
                                        .on_click(move |_, _, cx| {
                                            let _ = export.update(cx, |this, cx| {
                                                this.export_review_stats(cx);
                                            });
                                        }),
                                );
                                #[cfg(test)]
                                let btn =
                                    btn.debug_selector(|| "diagnostics-review-stats-export".into());
                                btn
                            })
                            .child({
                                let btn = div().child(
                                    Button::new("diagnostics-review-stats-copy")
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .label("Copy Redacted Summary")
                                        .on_click(move |_, _, cx| {
                                            let _ = copy_summary.update(cx, |this, cx| {
                                                this.copy_review_stats_summary(cx);
                                            });
                                        }),
                                );
                                #[cfg(test)]
                                let btn =
                                    btn.debug_selector(|| "diagnostics-review-stats-copy".into());
                                btn
                            })
                            .child({
                                let btn = div().child(
                                    Button::new("diagnostics-review-stats-clear")
                                        .outline()
                                        .xsmall()
                                        .label("Clear Data")
                                        .on_click(move |_, _, cx| {
                                            let _ = clear.update(cx, |this, cx| {
                                                this.clear_review_stats(cx);
                                            });
                                        }),
                                );
                                #[cfg(test)]
                                let btn =
                                    btn.debug_selector(|| "diagnostics-review-stats-clear".into());
                                btn
                            })
                            .into_any_element()
                    })
                    .keywords([
                        "diagnostics",
                        "review",
                        "statistics",
                        "export",
                        "debrief",
                        "clear",
                        "telemetry",
                    ]),
                )
                .item(
                    SettingItem::render(move |_, _, _| {
                        let path_to_copy = copy_review_path.clone();
                        let path_to_reveal = reveal_review_path.clone();
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .px_3()
                            .py_2()
                            .bg(theme::surface0())
                            .border_1()
                            .border_color(theme::surface1())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(tempest_ui::theme::mono_font())
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .truncate()
                                    .child(review_log_path.clone()),
                            )
                            .child(
                                Button::new("diagnostics-reveal-review-log")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::FolderOpen)
                                    .tooltip("Reveal in Finder")
                                    .on_click(move |_, _, cx| {
                                        let target = std::path::Path::new(&path_to_reveal);
                                        if target.exists() {
                                            cx.reveal_path(target);
                                        } else if let Some(parent) = target.parent() {
                                            cx.reveal_path(parent);
                                        }
                                    }),
                            )
                            .child(
                                Button::new("diagnostics-copy-review-log-path")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .tooltip("Copy log path")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(
                                            gpui_kit::ClipboardItem::new_string(
                                                path_to_copy.clone(),
                                            ),
                                        );
                                    }),
                            )
                            .into_any_element()
                    })
                    .keywords([
                        "diagnostics",
                        "review",
                        "review-telemetry.jsonl",
                        "path",
                        "telemetry",
                    ]),
                ),
        )
}

/// The agents that can be given environment variables of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum EnvAgent {
    Claude,
    Pi,
    Codex,
    Antigravity,
    Vibe,
}

impl EnvAgent {
    const ALL: [EnvAgent; 5] =
        [EnvAgent::Claude, EnvAgent::Pi, EnvAgent::Codex, EnvAgent::Antigravity, EnvAgent::Vibe];

    fn title(self) -> &'static str {
        match self {
            EnvAgent::Claude => "Claude",
            EnvAgent::Pi => "Pi",
            EnvAgent::Codex => "Codex",
            EnvAgent::Antigravity => "Antigravity",
            EnvAgent::Vibe => "Mistral Vibe",
        }
    }

    fn names(self, config: &AppConfig) -> &Option<Vec<String>> {
        match self {
            EnvAgent::Claude => &config.claude_env_var_names,
            EnvAgent::Pi => &config.pi_env_var_names,
            EnvAgent::Codex => &config.codex_env_var_names,
            EnvAgent::Antigravity => &config.antigravity_env_var_names,
            EnvAgent::Vibe => &config.vibe_env_var_names,
        }
    }

    fn names_mut(self, config: &mut AppConfig) -> &mut Option<Vec<String>> {
        match self {
            EnvAgent::Claude => &mut config.claude_env_var_names,
            EnvAgent::Pi => &mut config.pi_env_var_names,
            EnvAgent::Codex => &mut config.codex_env_var_names,
            EnvAgent::Antigravity => &mut config.antigravity_env_var_names,
            EnvAgent::Vibe => &mut config.vibe_env_var_names,
        }
    }
}

/// For each agent, where a new variable's name and value are typed.
pub(super) struct EnvInputs(Vec<(EnvAgent, Entity<InputState>, Entity<InputState>)>);

impl EnvInputs {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        Self(
            EnvAgent::ALL
                .into_iter()
                .map(|agent| {
                    let name = cx.new(|cx| InputState::new(window, cx).placeholder("NAME"));
                    let value =
                        cx.new(|cx| InputState::new(window, cx).placeholder("value").masked(true));
                    (agent, name, value)
                })
                .collect(),
        )
    }

    fn of(&self, agent: EnvAgent) -> Option<(Entity<InputState>, Entity<InputState>)> {
        self.0
            .iter()
            .find(|(candidate, _, _)| *candidate == agent)
            .map(|(_, name, value)| (name.clone(), value.clone()))
    }
}

impl AppView {
    /// Give an agent an environment variable: the name goes in the
    /// settings, the value in the Keychain, where the launcher finds it.
    fn add_env_var(&mut self, agent: EnvAgent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((name_input, value_input)) = self.env_inputs.as_ref().and_then(|i| i.of(agent))
        else {
            return;
        };
        let name = name_input.read(cx).value().trim().to_owned();
        let value = value_input.read(cx).value().to_string();
        if !tempest_core::secrets::is_valid_env_var_name(&name) {
            self.core.update(cx, |core, cx| {
                core.notice
                    .set(format!("“{name}” is not a name an environment variable can have."));
                cx.notify();
            });
            return;
        }
        if value.is_empty() {
            self.core.update(cx, |core, cx| {
                core.notice.set(format!("{name} needs a value."));
                cx.notify();
            });
            return;
        }
        name_input.update(cx, |input, cx| input.set_value("", window, cx));
        value_input.update(cx, |input, cx| input.set_value("", window, cx));
        // Named in the settings at once, so that nothing done meanwhile
        // (taking the same name from another agent, say) can take the
        // value for unused; taken out again if the Keychain will not keep it.
        let (already, asked, keychain) = self.core.update(cx, |core, cx| {
            let already = agent.names(&core.config).iter().flatten().any(|known| *known == name);
            // Which asking this is, of all those for this name: only the
            // latest may take the name out again if the Keychain refuses.
            core.env_asked += 1;
            let asked = core.env_asked;
            core.env_latest.insert(name.clone(), asked);
            let added = name.clone();
            core.change_config(
                |config| {
                    let names = agent.names_mut(config).get_or_insert_with(Vec::new);
                    if !names.contains(&added) {
                        names.push(added);
                    }
                },
                cx,
            );
            (already, asked, core.env_keychain())
        });
        let core = self.core.clone();
        cx.spawn(async move |_this, cx| {
            let stored = name.clone();
            let kept = in_keychain_order(keychain, move |keychain| keychain.set(&stored, &value))
                .await
                .unwrap_or(Err(tempest_core::secrets::SecretError::Unsupported));
            core.update(cx, |core, cx| {
                let Err(error) = kept else {
                    return;
                };
                core.notice.set(format!(
                    "Could not keep {name} in the {}: {error}",
                    tempest_core::secrets::KEYCHAIN_NAME
                ));
                if !already && core.env_latest.get(&name) == Some(&asked) {
                    let failed = name.clone();
                    core.change_config(
                        |config| {
                            let names = agent.names_mut(config);
                            if let Some(list) = names {
                                list.retain(|kept| *kept != failed);
                                if list.is_empty() {
                                    *names = None;
                                }
                            }
                        },
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Take a variable away from an agent. Its value leaves the Keychain
    /// too, unless another agent is still given the same name.
    fn remove_env_var(&mut self, agent: EnvAgent, name: String, cx: &mut Context<Self>) {
        let removed = name.clone();
        let (still_used, keychain) = self.core.update(cx, |core, cx| {
            core.change_config(
                |config| {
                    let names = agent.names_mut(config);
                    if let Some(list) = names {
                        list.retain(|kept| *kept != removed);
                        if list.is_empty() {
                            *names = None;
                        }
                    }
                },
                cx,
            );
            let still_used = EnvAgent::ALL
                .iter()
                .any(|agent| agent.names(&core.config).iter().flatten().any(|n| *n == name));
            (still_used, core.env_keychain())
        });
        if !still_used {
            let forgotten = in_keychain_order(keychain, move |keychain| keychain.delete(&name));
            let core = self.core.clone();
            cx.spawn(async move |_this, cx| {
                if let Ok(Err(error)) = forgotten.await {
                    core.update(cx, |core, cx| {
                        core.notice.set(format!(
                            "The {} kept the value: {error}",
                            tempest_core::secrets::KEYCHAIN_NAME
                        ));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }
}

/// Do something to the agents' Keychain items after everything asked
/// before it: a value removed and then added again must end up there,
/// whichever of the two the machine would have got to first.
fn in_keychain_order<T: Send + 'static>(
    keychain: Result<MacKeychain, tempest_core::secrets::SecretError>,
    work: impl FnOnce(&MacKeychain) -> Result<T, tempest_core::secrets::SecretError> + Send + 'static,
) -> futures::channel::oneshot::Receiver<Result<T, tempest_core::secrets::SecretError>> {
    type Job = Box<dyn FnOnce() + Send>;
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<Job>> = std::sync::OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, jobs) = std::sync::mpsc::channel::<Job>();
        let _ = std::thread::Builder::new().name("keychain".into()).spawn(move || {
            for job in jobs {
                job();
            }
        });
        sender
    });
    let (done, result) = futures::channel::oneshot::channel();
    let _ = queue.send(Box::new(move || {
        let outcome = keychain.and_then(|keychain| work(&keychain));
        let _ = done.send(outcome);
    }));
    result
}

/// Environment variables for the agents that take them from Tempest.
fn environment_page(view: &WeakEntity<AppView>) -> SettingPage {
    let mut page = SettingPage::new("Environment")
        .icon(Icon::new(IconName::SquareTerminal))
        .description(format!(
            "Variables an agent is started with, such as an API key. Names are kept in the settings; values in your {}.",
            tempest_core::secrets::KEYCHAIN_NAME
        ));
    for agent in EnvAgent::ALL {
        let view = view.clone();
        page = page.group(
            SettingGroup::new()
                .title(agent.title())
                .item(SettingItem::render(move |_, _, cx| environment_field(agent, &view, cx))),
        );
    }
    page
}

fn environment_field(agent: EnvAgent, view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app = app.read(cx);
    let names: Vec<String> = agent.names(&app.core.read(cx).config).clone().unwrap_or_default();
    let mut body = div().w_full().flex().flex_col().gap_1p5();
    if names.is_empty() {
        body = body.child(div().text_size(px(12.)).text_color(theme::overlay()).child("None."));
    }
    for name in names {
        let (remove, removed) = (view.clone(), name.clone());
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(12.))
                        .child(name.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child(format!("in {}", tempest_core::secrets::KEYCHAIN_NAME)),
                )
                .child(
                    Button::new(SharedString::from(format!("env-remove-{agent:?}-{name}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Remove")
                        .on_click(move |_, _, cx| {
                            let _ = remove.update(cx, |this, cx| {
                                this.remove_env_var(agent, removed.clone(), cx)
                            });
                        }),
                ),
        );
    }
    if let Some((name, value)) = app.env_inputs.as_ref().and_then(|inputs| inputs.of(agent)) {
        let add = view.clone();
        let boxed = |input: &Entity<InputState>| {
            div()
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .child(Input::new(input).appearance(false))
        };
        body = body.child(
            div()
                .mt_1()
                .flex()
                .items_center()
                .gap_2()
                .child(boxed(&name).w(px(200.)))
                .child(boxed(&value).flex_1())
                .child(
                    Button::new(SharedString::from(format!("env-add-{agent:?}")))
                        .outline()
                        .xsmall()
                        .label("Add")
                        .on_click(move |_, window, cx| {
                            let _ = add.update(cx, |this, cx| this.add_env_var(agent, window, cx));
                        }),
                ),
        );
    }
    body.into_any_element()
}

/// Every command and its shortcut, by category. A shortcut is changed by
/// clicking it and pressing the new keys.
fn keyboard_page(view: &WeakEntity<AppView>) -> SettingPage {
    let mut page = SettingPage::new("Keyboard").icon(Icon::new(IconName::Keyboard)).description(
        "Click a shortcut, then press the keys it should be. Escape leaves it as it was.",
    );
    for category in CommandCategory::ALL {
        let commands: Vec<&'static Command> =
            COMMANDS.iter().filter(|command| command.category == category).collect();
        if commands.is_empty() {
            continue;
        }
        let mut group = SettingGroup::new().title(category.title());
        for command in commands {
            let view = view.clone();
            group = group.item(SettingItem::new(
                command.label,
                SettingField::render(move |_, _, cx| shortcut_field(command, &view, cx)),
            ));
        }
        page = page.group(group);
    }
    page
}

/// A command's shortcut as a button that records a new one, with ways to
/// take it away or put the original back.
fn shortcut_field(command: &'static Command, view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
    let Some(app) = view.upgrade() else {
        return div().into_any_element();
    };
    let app = app.read(cx);
    let overrides = app.core.read(cx).config.keybindings.as_ref();
    let keys = effective_keystroke_for(command.id, overrides).map(str::to_owned);
    let recording = app.recording_key == Some(command.id);
    let changed = overrides.is_some_and(|overrides| overrides.contains_key(command.id));
    // Another command with the same keys: only one of them will answer.
    let clash = keys.as_ref().and_then(|keys| {
        COMMANDS.iter().find(|other| {
            other.id != command.id
                && effective_keystroke_for(other.id, overrides) == Some(keys.as_str())
        })
    });
    let id = |part: &str| SharedString::from(format!("shortcut-{part}-{}", command.id));
    let (record, clear, reset) = (view.clone(), view.clone(), view.clone());
    let command_id = command.id;
    div()
        .flex()
        .items_center()
        .gap_1()
        .children(clash.map(|other| {
            div()
                .mr_1()
                .text_size(px(11.))
                .text_color(theme::yellow())
                .child(format!("also {}", other.label))
        }))
        .child(
            Button::new(id("record"))
                .outline()
                .xsmall()
                .label(match (&keys, recording) {
                    (_, true) => "Press keys…".to_owned(),
                    (Some(keys), false) => format_keystroke(keys),
                    (None, false) => "None".to_owned(),
                })
                .selected(recording)
                .on_click(move |_, _, cx| {
                    let _ = record.update(cx, |this, cx| {
                        this.recording_key =
                            (this.recording_key != Some(command_id)).then_some(command_id);
                        cx.notify();
                    });
                }),
        )
        .when(keys.is_some(), |row| {
            row.child(
                Button::new(id("clear"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Remove the shortcut")
                    .on_click(move |_, _, cx| {
                        let _ = clear
                            .update(cx, |this, cx| this.set_keybinding(command_id, Some(None), cx));
                    }),
            )
        })
        .when(changed, |row| {
            row.child(
                Button::new(id("reset"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Undo2)
                    .tooltip("Put back the original")
                    .on_click(move |_, _, cx| {
                        let _ =
                            reset.update(cx, |this, cx| this.set_keybinding(command_id, None, cx));
                    }),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{app_on_repo, eventually};
    use gpui_kit::TestAppContext;

    #[test]
    fn arguments_are_split_and_joined_the_same_way() {
        use super::{joined_arguments, split_arguments};
        let split = |line: &str| split_arguments(line);
        assert_eq!(split("  --verbose   --model opus "), ["--verbose", "--model", "opus"]);
        assert_eq!(split(r#"--prompt "two words" -x"#), ["--prompt", "two words", "-x"]);
        assert_eq!(split("--name 'it is' ''"), ["--name", "it is", ""]);
        assert_eq!(split(r#"a"b c"d"#), ["ab cd"]);
        assert!(split("   ").is_empty());
        // What is shown for the settings reads back as the settings.
        for arguments in [
            vec!["--verbose".to_owned(), "two words".to_owned(), String::new()],
            vec![r#"say "hi""#.to_owned()],
            vec![r#"it's "both" and a \ too"#.to_owned(), r"back\slash".to_owned()],
        ] {
            assert_eq!(split(&joined_arguments(&arguments)), arguments);
        }
    }

    #[gpui_kit::test]
    fn an_agents_arguments_are_kept_as_they_are_typed(cx: &mut gpui_kit::TestAppContext) {
        let (_scratch, view, cx) = crate::app_view::test_support::app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        let input =
            view.read_with(cx, |app, _| app.argument_inputs.as_ref().unwrap().of("codex").unwrap());
        // A space at the end is not an argument, and is not taken away.
        // (The page it is on is not the one showing, so it cannot be typed
        // into here: its value is set and the change announced, as typing does.)
        let typed = |text: &'static str, cx: &mut gpui_kit::VisualTestContext| {
            input.update_in(cx, |input, window, cx| {
                input.set_value(text, window, cx);
                cx.emit(super::InputEvent::Change);
            });
            cx.run_until_parked();
        };
        typed("--model \"gpt five\" ", cx);
        view.read_with(cx, |app, cx| {
            assert_eq!(
                app.core.read(cx).config.codex_args.as_deref().unwrap(),
                ["--model", "gpt five"]
            );
        });
        assert_eq!(
            input.read_with(cx, |input, _| input.value().to_string()),
            "--model \"gpt five\" "
        );
        typed("", cx);
        view.read_with(cx, |app, cx| assert_eq!(app.core.read(cx).config.codex_args, None));
    }

    /// Off macOS, Ctrl is the command key: a shortcut recorded with it is
    /// kept as `cmd`, so one keymap serves both systems, and it runs. In a
    /// terminal, Ctrl with a letter is the program's.
    #[cfg(not(target_os = "macos"))]
    #[gpui_kit::test]
    fn off_macos_ctrl_is_the_command_key_but_not_in_a_terminal(cx: &mut TestAppContext) {
        use super::super::AppView;
        use gpui_kit::{Entity, VisualTestContext};

        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let keys = |view: &Entity<AppView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .config
                    .keybindings
                    .as_ref()
                    .and_then(|keys| keys.get("run-pane.toggle").cloned())
                    .flatten()
            })
        };
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        view.update(cx, |app, cx| {
            app.recording_key = Some("run-pane.toggle");
            cx.notify();
        });
        cx.simulate_keystrokes("ctrl-alt-r");
        assert_eq!(keys(&view, cx).as_deref(), Some("cmd+alt+r"));
        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("ctrl-alt-r");
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).run_pane_visible(&worktree)));
        cx.simulate_keystrokes("ctrl-alt-r");
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).run_pane_visible(&worktree)));

        // Given Ctrl+Y, the shortcut runs from anywhere but a terminal.
        view.update(cx, |app, cx| {
            app.set_keybinding("run-pane.toggle", Some(Some("cmd+y".to_owned())), cx)
        });
        let terminal = view.read_with(cx, |app, cx| {
            app.current_pane(cx)
                .and_then(|pane| pane.selected_tab())
                .and_then(|tab| tab.terminal_id.clone())
        });
        view.update(cx, |app, cx| app.focus_terminal(terminal.expect("a terminal tab"), cx));
        eventually(cx, "the terminal has the keyboard", |cx| {
            cx.update(|window, _| {
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains(crate::terminal_view::KEY_CONTEXT))
            })
        });
        cx.simulate_keystrokes("ctrl-y");
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).run_pane_visible(&worktree)));
        // Ctrl+Alt is not a control character: still the shortcut's there.
        view.update(cx, |app, cx| {
            app.set_keybinding("run-pane.toggle", Some(Some("cmd+alt+y".to_owned())), cx)
        });
        cx.simulate_keystrokes("ctrl-alt-y");
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).run_pane_visible(&worktree)));
    }

    #[gpui_kit::test]
    fn a_shortcut_is_recorded_used_removed_and_put_back(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let saved =
            || std::fs::read_to_string(scratch.config.join("config.json")).unwrap_or_default();
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        view.update(cx, |app, cx| {
            app.recording_key = Some("run-pane.toggle");
            cx.notify();
        });
        // Escape leaves the shortcut alone and the settings open.
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |app, cx| {
            assert!(app.recording_key.is_none() && app.settings_open);
            assert!(app.core.read(cx).config.keybindings.is_none());
        });

        view.update(cx, |app, cx| {
            app.recording_key = Some("run-pane.toggle");
            cx.notify();
        });
        cx.simulate_keystrokes("cmd-alt-r");
        view.read_with(cx, |app, cx| {
            assert!(app.recording_key.is_none());
            let keys = app
                .core
                .read(cx)
                .config
                .keybindings
                .as_ref()
                .and_then(|keys| keys.get("run-pane.toggle"));
            assert_eq!(keys, Some(&Some("cmd+alt+r".to_owned())));
        });
        eventually(cx, "the shortcut is saved", |_| saved().contains("cmd+alt+r"));

        // With the settings away, the keys do what they were given to do.
        cx.simulate_keystrokes("escape");
        let worktree = scratch.worktree.clone();
        cx.simulate_keystrokes("cmd-alt-r");
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).run_pane_visible(&worktree)));

        // Removed, they do nothing; put back, the command has none again.
        view.update(cx, |app, cx| app.set_keybinding("run-pane.toggle", Some(None), cx));
        cx.simulate_keystrokes("cmd-alt-r");
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).run_pane_visible(&worktree)));
        view.update(cx, |app, cx| app.set_keybinding("run-pane.toggle", None, cx));
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).config.keybindings.is_none()));
        eventually(cx, "the shortcut is gone from the file", |_| !saved().contains("keybindings"));
    }

    #[test]
    fn formatter_picker_options_include_auto_eligible_and_stale_entries() {
        use super::{FormatterOption, formatter_picker_options};
        let eligible = [
            FormatterOption { id: "ruff", display_name: "Ruff" },
            FormatterOption { id: "gofmt", display_name: "gofmt" },
        ];
        assert_eq!(
            formatter_picker_options(&eligible, None),
            vec![
                ("".into(), "(auto)".into()),
                ("ruff".into(), "Ruff (ruff)".into()),
                ("gofmt".into(), "gofmt".into()),
            ]
        );
        // An existing eligible choice is not duplicated.
        assert_eq!(formatter_picker_options(&eligible, Some("ruff")).len(), 3);
        // A stale choice from an older config stays visible so the user can clear it.
        assert_eq!(
            formatter_picker_options(&eligible, Some("yapf")).last().cloned(),
            Some(("yapf".into(), "yapf — not eligible".into()))
        );
    }

    #[gpui_kit::test]
    fn formatters_and_diagnostics_pages_render_and_persist_to_config(cx: &mut TestAppContext) {
        use gpui_kit::component::setting::SelectIndex;
        use serde_json::json;
        use tempest_core::config::PerformanceLoggingConfig;
        use tempest_core::formatters;

        let (scratch, view, cx) = app_on_repo(cx);
        let config_path = scratch.config.join("config.json");
        let read_disk = || -> Option<serde_json::Value> {
            let text = std::fs::read_to_string(&config_path).ok()?;
            serde_json::from_str(&text).ok()
        };

        // Pre-populate a stale global formatter and a non-common language override to exercise
        // both stale-option display and extra language rows on the Editor page.
        view.update_in(cx, |app, window, cx| {
            app.change_config(
                |config| {
                    formatters::set_default_formatter(config, Some("obsolete-fmt"));
                    formatters::set_language_formatter(config, "dart", Some("dart-format"));
                },
                cx,
            );
            app.run_command("open-settings", window, cx);
        });
        cx.run_until_parked();

        // Switch to Editor page (index 1) and render Formatters + Formatters by language.
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        settings_state.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: 1, group_ix: None }, cx);
        });
        cx.run_until_parked();

        // Update default formatter and a per-language formatter, then verify config.json.
        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    formatters::set_default_formatter(config, Some("prettier"));
                    formatters::set_language_formatter(config, "python", Some("ruff"));
                    formatters::set_language_formatter(config, "dart", Some(""));
                },
                cx,
            );
        });
        eventually(cx, "formatting overrides saved to config.json", |_| {
            read_disk().is_some_and(|disk| {
                disk["formatting"]
                    == json!({
                        "defaultFormatter": "prettier",
                        "languages": {
                            "python": { "defaultFormatter": "ruff" }
                        }
                    })
            })
        });

        // Switch to Diagnostics page (index 8) and exercise all diagnostics settings.
        settings_state.update(cx, |state, cx| {
            state.set_selected_index(SelectIndex { page_ix: 8, group_ix: None }, cx);
        });
        cx.run_until_parked();

        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    config.set_performance_logging_enabled(true);
                    config.set_slow_task_threshold_ms(1200.0);
                    config.set_event_loop_lag_threshold_ms(400.0);
                },
                cx,
            );
        });
        eventually(cx, "performanceLogging saved to config.json", |_| {
            read_disk().is_some_and(|disk| {
                disk["performanceLogging"]
                    == json!({
                        "enabled": true,
                        "slowTaskThresholdMs": 1200,
                        "eventLoopLagThresholdMs": 400
                    })
            })
        });
        // Enabling background performance logging actually records to perf/backend.jsonl.
        let perf_log = scratch.config.join("perf/backend.jsonl");
        eventually(cx, "perf/backend.jsonl records configuration", |_| {
            std::fs::read_to_string(&perf_log)
                .is_ok_and(|text| text.contains(r#""type":"perfLoggingConfigured""#))
        });

        // Search inside Settings finds both per-language formatters and diagnostics.
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("python", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(settings_state.read_with(cx, |state, _| state.selected_index().page_ix), 1);

        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("slowTaskThresholdMs", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(settings_state.read_with(cx, |state, _| state.selected_index().page_ix), 8);

        // Clear search so the full Diagnostics page shows, then click Reset Thresholds.
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("", window, cx);
            state.set_selected_index(SelectIndex { page_ix: 8, group_ix: None }, cx);
        });
        cx.run_until_parked();
        let reset_bounds = cx
            .debug_bounds("diagnostics-reset-thresholds")
            .expect("Reset Thresholds button rendered");
        cx.simulate_click(reset_bounds.center(), gpui_kit::Modifiers::default());
        eventually(cx, "reset performanceLogging thresholds saved", |_| {
            read_disk().is_some_and(|disk| {
                disk["performanceLogging"]
                    == json!({
                        "enabled": true,
                        "slowTaskThresholdMs": 500,
                        "eventLoopLagThresholdMs": 200
                    })
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(
                PerformanceLoggingConfig::resolve(
                    app.core.read(cx).config.performance_logging.as_ref()
                )
                .thresholds_are_default()
            );
        });
    }

    #[gpui_kit::test]
    fn change_review_is_chosen_on_the_agents_page(cx: &mut TestAppContext) {
        use gpui_kit::component::setting::SelectIndex;
        use tempest_core::config::{ChangeReviewBackend, ChangeReviewMode};

        let (scratch, view, cx) = app_on_repo(cx);
        let config_path = scratch.config.join("config.json");
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        // Search finds the row, on the Agents page.
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("Review changes before a pull request", window, cx);
        });
        cx.run_until_parked();
        let agents_page = settings_state.read_with(cx, |state, _| state.selected_index().page_ix);
        assert_eq!(agents_page, 3);
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("", window, cx);
            state.set_selected_index(SelectIndex { page_ix: agents_page, group_ix: None }, cx);
        });
        cx.run_until_parked();

        // Unset, it is "when asked"; a choice is saved under its key.
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).config.change_review, None);
            assert!(!app.core.read(cx).config.change_review_second_opinion_enabled());
            assert_eq!(app.core.read(cx).config.change_review_backend(), ChangeReviewBackend::Paid);
        });
        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    config.change_review = ChangeReviewMode::from_key("off");
                    config.set_change_review_second_opinion_enabled(true);
                    config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
                    config.change_review_local_omlx =
                        tempest_core::config::ChangeReviewLocalOmlxConfig {
                            endpoint: Some("http://127.0.0.1:9123".into()),
                            model: Some("Qwen4-35B-A3B-8bit".into()),
                        }
                        .normalized();
                },
                cx,
            );
        });
        eventually(
            cx,
            "changeReview, backend, and second-opinion toggle saved to config.json",
            |_| {
                std::fs::read_to_string(&config_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .is_some_and(|disk| {
                        disk["changeReview"] == "off"
                            && disk["changeReviewSecondOpinion"] == true
                            && disk["changeReviewBackend"] == "localOmlx"
                            && disk["changeReviewLocalOmlx"]["endpoint"] == "http://127.0.0.1:9123"
                            && disk["changeReviewLocalOmlx"]["model"] == "Qwen4-35B-A3B-8bit"
                    })
            },
        );
        // Toggle back to Paid without restarting.
        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    config.set_change_review_backend(ChangeReviewBackend::Paid);
                },
                cx,
            );
        });
        eventually(cx, "changeReviewBackend reverted to paid in config.json", |_| {
            std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .is_some_and(|disk| disk["changeReviewBackend"] == "paid")
        });

        // External CLI change (`tempest review backend local-omlx`) while app is open
        // must survive an unrelated Settings save in the app (F17).
        let paths = tempest_core::config::Paths::new(scratch.config.clone());
        tempest_core::config::AppConfig::update_locked(&paths, |cfg| {
            cfg.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
            cfg.change_review_local_omlx = tempest_core::config::ChangeReviewLocalOmlxConfig {
                endpoint: Some("http://127.0.0.1:9456".into()),
                model: Some("Qwen4-35B-A3B-8bit".into()),
            }
            .normalized();
            Ok::<_, std::io::Error>((true, ()))
        })
        .unwrap();

        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    config.change_review = ChangeReviewMode::from_key("always");
                },
                cx,
            );
        });
        eventually(
            cx,
            "unrelated save preserves CLI changeReviewBackend and syncs in-memory config",
            |cx| {
                let disk_ok = std::fs::read_to_string(&config_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .is_some_and(|disk| {
                        disk["changeReview"] == "always"
                            && disk["changeReviewBackend"] == "localOmlx"
                            && disk["changeReviewLocalOmlx"]["endpoint"] == "http://127.0.0.1:9456"
                    });
                let mem_ok = view.read_with(cx, |app, cx| {
                    app.core.read(cx).config.change_review_backend()
                        == ChangeReviewBackend::LocalOmlx
                        && app.core.read(cx).config.change_review_local_omlx_endpoint()
                            == "http://127.0.0.1:9456"
                });
                disk_ok && mem_ok
            },
        );
        // F4: closing and reopening Settings refreshes the endpoint text field
        // to match the synced CLI value even when core.config and disk already agree.
        view.update_in(cx, |app, window, cx| {
            app.close_settings(cx);
            app.run_command("open-settings", window, cx);
        });
        eventually(cx, "reopened Settings displays synced CLI endpoint in text input", |cx| {
            view.read_with(cx, |app, cx| {
                app.argument_inputs.as_ref().is_some_and(|i| {
                    i.local_omlx_endpoint().read(cx).value().trim() == "http://127.0.0.1:9456"
                })
            })
        });

        // F11/F17: per-field merge preserves a concurrent CLI --model edit when
        // Settings edits only the endpoint.
        tempest_core::config::AppConfig::update_locked(&paths, |cfg| {
            let mut local = cfg.change_review_local_omlx.clone().unwrap_or_default();
            local.model = Some("Qwen4-CLI-Model".into());
            cfg.change_review_local_omlx = local.normalized();
            Ok::<_, std::io::Error>((true, ()))
        })
        .unwrap();
        view.update(cx, |app, cx| {
            app.change_config(
                |config| {
                    let mut local = config.change_review_local_omlx.clone().unwrap_or_default();
                    local.endpoint = Some("http://127.0.0.1:9555".into());
                    config.clear_invalid_change_review_local_omlx_endpoint();
                    config.change_review_local_omlx = local.normalized();
                },
                cx,
            );
        });
        eventually(
            cx,
            "endpoint-only edit preserves concurrent CLI model change on disk and in memory",
            |cx| {
                let disk_ok = std::fs::read_to_string(&config_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .is_some_and(|disk| {
                        disk["changeReviewLocalOmlx"]["endpoint"] == "http://127.0.0.1:9555"
                            && disk["changeReviewLocalOmlx"]["model"] == "Qwen4-CLI-Model"
                    });
                let mem_ok = view.read_with(cx, |app, cx| {
                    app.core.read(cx).config.change_review_local_omlx_endpoint()
                        == "http://127.0.0.1:9555"
                        && app.core.read(cx).config.change_review_local_omlx_model()
                            == "Qwen4-CLI-Model"
                });
                disk_ok && mem_ok
            },
        );

        // F17: if an unmigrated legacy plaintext `apiKey` is still on disk
        // (e.g. startup Keychain migration failed), an unrelated Settings save
        // must preserve it on disk rather than dropping the user's only credential.
        let mut disk_with_legacy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        disk_with_legacy["changeReviewLocalOmlx"]["apiKey"] =
            serde_json::json!("unmigrated-key-must-survive-settings-save");
        std::fs::write(&config_path, serde_json::to_string_pretty(&disk_with_legacy).unwrap())
            .unwrap();
        view.update(cx, |app, cx| {
            app.change_config(|config| config.set_review_telemetry_enabled(true), cx);
        });
        eventually(cx, "unrelated Settings save preserves unmigrated legacy apiKey", |_| {
            std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .is_some_and(|disk| {
                    disk["reviewTelemetry"]["enabled"] == true
                        && disk["changeReviewLocalOmlx"]["apiKey"]
                            == "unmigrated-key-must-survive-settings-save"
                })
        });
    }

    #[gpui_kit::test]
    fn diagnostics_page_toggles_review_statistics_opt_in_and_exports_redacted_bundle(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let config_path = scratch.config.join("config.json");
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // Off by default (strictly opt-in).
        view.read_with(cx, |app, cx| {
            assert!(!app.core.read(cx).config.review_telemetry_enabled());
        });

        // Search in Settings locates the opt-in setting on the Diagnostics page.
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("Gather PR Review and Change Review statistics", window, cx);
        });
        cx.run_until_parked();
        let diag_page = settings_state.read_with(cx, |state, _| state.selected_index().page_ix);
        assert_eq!(diag_page, 8);

        // Enabling persists reviewTelemetry.enabled = true to config.json.
        view.update(cx, |app, cx| {
            app.change_config(|config| config.set_review_telemetry_enabled(true), cx);
        });
        eventually(cx, "reviewTelemetry saved to config.json", |_| {
            std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .is_some_and(|disk| disk["reviewTelemetry"]["enabled"] == true)
        });

        // Record a sample event and run the Export Review Statistics command.
        tempest_core::review_stats::append_telemetry(
            &paths,
            &tempest_core::review_stats::ReviewTelemetryEvent::PrOpened {
                pr: "SecretCo/app#7".into(),
                head_oid: "abcd1234".into(),
                file_count: 2,
                logic_lines: 10,
                total_lines: 25,
                mechanical_files: 1,
                pure_move_files: 0,
                diff_load_ms: Some(120),
                cached_guide_hit: Some(true),
                ts_ms: 100,
            },
        )
        .unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("review-stats.export", window, cx));
        eventually(cx, "redacted bundle exported", |cx| {
            view.read_with(cx, |app, _| {
                app.notice
                    .as_deref()
                    .is_some_and(|n| n.contains("Exported 1 redacted review event(s)"))
            })
        });

        let exports_dir = paths.review_telemetry_exports_dir();
        let files: Vec<_> =
            std::fs::read_dir(&exports_dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 2, "expected .json and .md export files: {files:?}");
        for file in files {
            let body = std::fs::read_to_string(&file).unwrap();
            assert!(!body.contains("SecretCo"), "export leaked repo name: {body}");
            assert!(!body.contains("abcd1234"), "export leaked commit sha: {body}");
        }
    }

    /// Exercises the Environment page's real Keychain path under a scratch
    /// service name (`TEMPEST_TEST_KEYCHAIN=1`). Always deletes the scratch item.
    #[gpui_kit::test]
    fn environment_page_keychain_round_trip(cx: &mut TestAppContext) {
        if std::env::var("TEMPEST_TEST_KEYCHAIN").as_deref() != Ok("1") {
            return;
        }
        use super::{EnvAgent, MacKeychain, SecretStore};

        struct Cleanup {
            keychain: MacKeychain,
            var: &'static str,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.keychain.delete(self.var);
            }
        }

        let service = format!("tempest3-test-settings-env-{}", std::process::id());
        let keychain = MacKeychain::new(&service);
        let var = "TEMPEST_TEST_ENV_VAR";
        let secret = "fake-smoke-secret-value";
        let _cleanup = Cleanup { keychain: keychain.clone(), var };
        let _ = keychain.delete(var);

        let (scratch, view, cx) = app_on_repo(cx);
        let config_path = scratch.config.join("config.json");
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| core.keychain_service = Some(service.clone()));
            app.run_command("open-settings", window, cx);
        });
        let (name_input, value_input) = view
            .read_with(cx, |app, _| app.env_inputs.as_ref().unwrap().of(EnvAgent::Codex).unwrap());
        name_input.update_in(cx, |input, window, cx| input.set_value(var, window, cx));
        value_input.update_in(cx, |input, window, cx| input.set_value(secret, window, cx));
        view.update_in(cx, |app, window, cx| app.add_env_var(EnvAgent::Codex, window, cx));

        eventually(cx, "variable name saved to config.json", |_| {
            std::fs::read_to_string(&config_path)
                .is_ok_and(|text| text.contains(var) && !text.contains(secret))
        });
        eventually(cx, "variable value written to scratch Keychain service", |_| {
            keychain.get(var) == Ok(Some(secret.to_owned()))
        });

        view.update(cx, |app, cx| app.remove_env_var(EnvAgent::Codex, var.to_owned(), cx));
        eventually(cx, "variable name removed from config.json", |_| {
            std::fs::read_to_string(&config_path).is_ok_and(|text| !text.contains(var))
        });
        eventually(cx, "variable value deleted from scratch Keychain service", |_| {
            keychain.get(var) == Ok(None)
        });
    }

    #[gpui_kit::test]
    fn title_bar_auto_review_toggle_sits_next_to_notifications_and_opens_settings(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{Modifiers, MouseButton, px};
        use tempest_core::config::{AutoReviewRepoPolicy, PrAutoReviewConfig};

        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        core.update(cx, |core, cx| {
            core.change_config(
                |c| {
                    c.pr_auto_review = PrAutoReviewConfig {
                        policy: AutoReviewRepoPolicy::AllExceptBlocked,
                        ..Default::default()
                    }
                    .normalized();
                },
                cx,
            );
        });
        cx.run_until_parked();

        let auto_bounds =
            cx.debug_bounds("title-pr-auto-review").expect("auto-review toggle is drawn");
        let notif_bounds =
            cx.debug_bounds("title-notifications").expect("notifications toggle is drawn");
        assert!(auto_bounds.origin.y < px(34.), "auto-review toggle sits in title bar");
        assert!(
            auto_bounds.right() <= notif_bounds.left() + px(2.),
            "auto-review toggle sits immediately left of notifications toggle"
        );

        assert!(core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_active()));
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            !core
                .read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!core.read_with(cx, |core, _| {
            core.config.pr_auto_review_config().allows_repo("acme", "web")
        }));

        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_active()));

        let expected_page = super::page_index_for("pr-auto-review").expect("settings page");
        cx.simulate_mouse_down(auto_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(auto_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.settings_open));
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        assert_eq!(
            settings_state.read_with(cx, |state, _| state.selected_index().page_ix),
            expected_page
        );
    }
}
