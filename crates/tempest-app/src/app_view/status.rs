//! The status bar: where the worktree stands, how much of each
//! subscription is used, and what today has cost. Each figure opens a
//! card of detail when the pointer rests on it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::hover_card::HoverCard;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{Anchor, AnyElement, Context, Hsla, SharedString, WeakEntity, div, px};
use tempest_core::secrets::{MacKeychain, SecretStore};
use tempest_core::subscription::{self, Level, ProviderId, Quota, Status};
use tempest_core::usage::{self, UsageTokens};

use super::AppView;
use super::core::AppCore;
use crate::theme;

/// The height of the status bar.
const HEIGHT: f32 = 34.;
/// How long the pointer rests on a figure before its card opens.
const CARD_DELAY: Duration = Duration::from_millis(150);

/// How long a provider may take to answer, in all: longer when the user
/// asked, since they may be answering a Keychain dialog.
const PROBE_DEADLINE: Duration = Duration::from_secs(45);
const MANUAL_PROBE_DEADLINE: Duration = Duration::from_secs(75);

/// Ask one provider, giving up at the deadline. Blocks: call it off the
/// main thread. `None` is "no answer in time".
fn probe_with_deadline(
    provider: ProviderId,
    config: &tempest_core::config::AppConfig,
    manual: bool,
) -> Option<subscription::Outcome> {
    let config = config.clone();
    let (answer, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // What the user keeps in the Keychain for an agent goes to its
        // probe, as it goes to the agent itself.
        let secrets = |names: &Option<Vec<String>>| -> BTreeMap<String, String> {
            let Ok(keychain) = MacKeychain::from_env() else {
                return BTreeMap::new();
            };
            names
                .iter()
                .flatten()
                .filter_map(|name| Some((name.clone(), keychain.get(name).ok()??)))
                .collect()
        };
        let outcome = match provider {
            ProviderId::Claude => subscription::fetch_claude_subscription(manual),
            ProviderId::Codex => subscription::fetch_codex_subscription(
                config.codex_path.as_deref(),
                &secrets(&config.codex_env_var_names),
            ),
            ProviderId::Antigravity => subscription::fetch_antigravity_subscription(
                config.antigravity_path.as_deref(),
                &secrets(&config.antigravity_env_var_names),
            ),
        };
        let _ = answer.send(outcome);
    });
    answered.recv_timeout(if manual { MANUAL_PROBE_DEADLINE } else { PROBE_DEADLINE }).ok()
}

/// The colour that says how full a quota is.
fn level_colour(used_percent: u32) -> Hsla {
    match subscription::usage_level(used_percent) {
        Level::Critical => theme::red(),
        Level::High => theme::yellow(),
        Level::Fine => theme::green(),
    }
}

impl AppCore {
    /// Ask each provider how much of its plan is used, if it is time to
    /// (or `force`: the user asked). What is known is shown at once; the
    /// answers follow.
    pub(super) fn refresh_subscriptions(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.config.subscription_quotas_disabled == Some(true) {
            self.subscriptions = None;
            return;
        }
        let service = self.subscription_service.clone();
        let cache = self.paths.subscription_usage_file();
        let config = self.config.clone();
        let trace = self.perf_trace.clone();
        cx.spawn(async move |this, cx| {
            let begun = {
                let service = service.clone();
                cx.background_executor()
                    .spawn(async move {
                        let now = tempest_core::time::now_ms();
                        let mut slot = service.lock();
                        let service = slot
                            .get_or_insert_with(|| subscription::Service::load(Some(&cache), now));
                        let due = service.begin(force, now);
                        (due, service.response(now))
                    })
                    .await
            };
            let (due, shown) = begun;
            let alive = this.update(cx, |this, cx| this.show_subscriptions(shown, cx));
            if alive.is_err() {
                return;
            }
            // Each provider is asked and answered for on its own: one
            // that is slow, or stuck, holds up nobody else.
            for provider in due {
                let (service, config, this, trace) =
                    (service.clone(), config.clone(), this.clone(), trace.clone());
                cx.spawn(async move |cx| {
                    let shown = cx
                        .background_executor()
                        .spawn(async move {
                            let details = [
                                ("provider", serde_json::json!(provider.display_name())),
                                ("force", serde_json::json!(force)),
                            ];
                            let outcome =
                                trace.measure_sync("subscription.probe", Some(&details), || {
                                    probe_with_deadline(provider, &config, force)
                                });
                            let now = tempest_core::time::now_ms();
                            let mut slot = service.lock();
                            let service = slot.as_mut()?;
                            match outcome {
                                Some(outcome) => service.finish(provider, outcome, now),
                                None => service.fail(
                                    provider,
                                    &format!("{} quota check timed out", provider.display_name()),
                                    now,
                                ),
                            }
                            Some(service.response(now))
                        })
                        .await;
                    if let Some(shown) = shown {
                        let _ = this.update(cx, |this, cx| this.show_subscriptions(shown, cx));
                    }
                })
                .detach();
            }
        })
        .detach();
    }

    /// Show what the service now knows, unless the figures have been
    /// turned off since it was asked.
    fn show_subscriptions(&mut self, shown: subscription::Response, cx: &mut Context<Self>) {
        self.subscriptions =
            (self.config.subscription_quotas_disabled != Some(true)).then_some(shown);
        cx.notify();
    }

    /// Keep the subscription figures current: look once a minute; the
    /// service decides whether five have passed.
    pub(super) fn watch_subscriptions(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, cx| this.refresh_subscriptions(false, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(60)).await;
            }
        })
        .detach();
    }
}

impl AppView {
    /// The status bar along the bottom.
    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = div()
            .h(px(HEIGHT))
            .w_full()
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme::mantle())
            .border_t_1()
            .border_color(theme::surface0())
            .text_size(px(12.))
            .text_color(theme::subtext());

        // The branch or bookmark, and what has changed on it.
        let (branch, stats, usage_shown) = {
            let core = self.core.read(cx);
            let info = self.selected.as_ref().and_then(|path| core.sidebar_info.get(path));
            (
                info.and_then(|info| info.bookmark_name.clone()),
                info.and_then(|info| info.diff_stats).filter(|stats| stats.files_changed > 0),
                core.usage.clone(),
            )
        };
        if let Some(branch) = branch {
            bar = bar.child(
                div()
                    .id("status-branch")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
                    .tooltip(|window, cx| Tooltip::new("Version Control").build(window, cx))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.run_command("vcs-view", window, cx)),
                    )
                    .child(Icon::new(IconName::GitBranch).with_size(px(13.)))
                    .child(branch),
            );
        }
        if let Some(stats) = stats {
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_color(theme::green()).child(format!("+{}", stats.additions)))
                    .child(div().text_color(theme::red()).child(format!("−{}", stats.deletions))),
            );
        }
        bar = bar.child(div().flex_1());

        bar = bar.children(self.render_update_pill(cx));
        bar = bar.children(self.render_lsp_pill(cx));
        bar = bar.children(self.render_subscription_pills(cx));

        if let Some(shown) = &usage_shown
            && let Some(today) = shown.data.daily_totals
        {
            let stale = shown.is_stale;
            let agents = usage::sort_agent_breakdowns(&shown.data.agent_breakdowns);
            bar = bar.child(usage_pill(
                "status-usage-today",
                "TODAY",
                today,
                "Today's Usage".into(),
                (agents.len() > 1).then(|| format!("{} agents", agents.len())),
                Some(agents),
                stale,
            ));
            let project = self.selected.as_ref().and_then(|path| {
                let tokens = shown.data.project_breakdowns.get(&usage::project_slug(path))?;
                Some((path.rsplit('/').next().unwrap_or(path).to_owned(), *tokens))
            });
            if let Some((name, tokens)) = project {
                bar = bar.child(usage_pill(
                    "status-usage-project",
                    "PROJECT",
                    tokens,
                    name.into(),
                    Some("Claude".to_owned()),
                    None,
                    stale,
                ));
            }
        }
        bar.into_any_element()
    }

    /// For smoke runs, which cannot rest a pointer anywhere:
    /// `TEMPEST_DEBUG_CARD=usage` or `=subscriptions` shows that card.
    pub(super) fn render_debug_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let which = std::env::var("TEMPEST_DEBUG_CARD").ok()?;
        let core = self.core.read(cx);
        let shown = match which.as_str() {
            "subscriptions" => {
                let shown = core.subscriptions.as_ref()?;
                subscription_card(
                    &shown.providers,
                    shown.fetched_at,
                    shown.is_refreshing,
                    cx.entity().downgrade(),
                )
            }
            _ => {
                let shown = core.usage.as_ref()?;
                let agents = usage::sort_agent_breakdowns(&shown.data.agent_breakdowns);
                usage_card(
                    "Today's Usage".into(),
                    Some(format!("{} agents", agents.len())),
                    shown.data.daily_totals?,
                    Some(&agents),
                    shown.is_stale,
                )
            }
        };
        Some(div().absolute().bottom(px(HEIGHT)).right_3().child(shown).into_any_element())
    }

    /// One pill for the subscriptions that answered: each provider's
    /// fullest window. The card lists every window of every provider.
    fn render_subscription_pills(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.core.read(cx).subscriptions.clone()?;
        let answered: Vec<&Quota> =
            shown.providers.iter().filter(|quota| quota.headline().is_some()).collect();
        let loading = shown.providers.iter().any(|quota| quota.status == Status::Loading);
        let mut pill = div()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(theme::surface0())
            .text_size(px(11.));
        if answered.is_empty() {
            pill = pill.child(div().text_color(theme::overlay()).child(if loading {
                "Plans: checking…"
            } else {
                "Plans: unavailable"
            }));
        }
        for quota in &answered {
            let Some(headline) = quota.headline() else {
                continue;
            };
            pill = pill.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .when(quota.is_stale, |entry| entry.opacity(0.7))
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::subtext())
                            .child(quota.short_name.clone()),
                    )
                    .child(
                        div()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(level_colour(headline.used_percent))
                            .child(format!("{}%", headline.used_percent)),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(theme::overlay())
                            .child(headline.label.clone()),
                    ),
            );
        }
        let (providers, fetched_at, refreshing) =
            (Arc::new(shown.providers.clone()), shown.fetched_at, shown.is_refreshing);
        let view = cx.entity().downgrade();
        Some(
            HoverCard::new("status-subscriptions")
                .anchor(Anchor::BottomRight)
                .open_delay(CARD_DELAY)
                .appearance(false)
                .trigger(pill)
                .content(move |_, _, _| {
                    subscription_card(&providers, fetched_at, refreshing, view.clone())
                })
                .into_any_element(),
        )
    }
}

/// Name an element so that a test can find where it was drawn.
#[cfg(test)]
fn marked(element: gpui_kit::Div, name: &'static str) -> gpui_kit::Div {
    element.debug_selector(move || name.to_owned())
}

#[cfg(not(test))]
fn marked(element: gpui_kit::Div, _: &'static str) -> gpui_kit::Div {
    element
}

/// How a language server's state is said, and in what colour.
fn server_status(status: tempest_lsp::server::Status) -> (&'static str, gpui_kit::Hsla) {
    use tempest_lsp::server::Status;
    match status {
        Status::Installing => ("installing", theme::yellow()),
        Status::Starting => ("starting", theme::yellow()),
        Status::Ready => ("ready", theme::green()),
        Status::Indexing => ("indexing", theme::blue()),
        Status::Error => ("error", theme::red()),
        Status::Stopped => ("stopped", theme::overlay()),
    }
}

/// How many of a server's last log lines its card shows.
const LOG_LINES: usize = 10;

/// The end of a server's log, as the card shows it: the last lines that
/// say anything, each cut to a length that fits.
fn log_tail(lines: &[String]) -> Vec<String> {
    let said: Vec<&String> = lines.iter().filter(|line| !line.trim().is_empty()).collect();
    said[said.len().saturating_sub(LOG_LINES)..]
        .iter()
        .map(|line| {
            let line = line.trim_end();
            match line.char_indices().nth(160) {
                Some((cut, _)) => format!("{}…", &line[..cut]),
                None => line.to_owned(),
            }
        })
        .collect()
}

impl AppView {
    /// The language servers of the current worktree: how many, a dot for
    /// the worst of their states, and each by name on hover, with the end
    /// of what it has logged. Nothing when none has been asked for.
    fn render_lsp_pill(&self, cx: &gpui_kit::App) -> Option<AnyElement> {
        use tempest_lsp::server::Status;
        let worktree = self.selected.as_ref()?;
        let core = self.core.read(cx);
        let servers: Vec<_> = core
            .lsp_states
            .values()
            .filter(|state| &state.workspace_path == worktree)
            .cloned()
            .collect();
        if servers.is_empty() {
            return None;
        }
        // The state most in need of being seen.
        let worst = [Status::Error, Status::Installing, Status::Starting, Status::Indexing]
            .into_iter()
            .find(|status| servers.iter().any(|server| server.status == *status))
            .unwrap_or(Status::Ready);
        let pill = marked(div(), "status-lsp")
            .flex()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
            .child(div().size(px(6.)).rounded_full().bg(server_status(worst).1))
            .child(format!("LSP {}", servers.len()));
        let registry = core.lsp.clone();
        let memory = core.lsp_memory.clone();
        Some(
            HoverCard::new("status-lsp-card")
                .anchor(Anchor::BottomRight)
                .open_delay(CARD_DELAY)
                .appearance(false)
                .trigger(pill)
                .content(move |_, _, _| {
                    let mut body = div().p_3().flex().flex_col().gap_2().min_w(px(260.));
                    for server in &servers {
                        let (word, colour) = server_status(server.status);
                        let mut row = div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(div().size(px(6.)).flex_none().rounded_full().bg(colour))
                            .child(div().flex_1().child(server.server_name.clone()))
                            .children(memory.get(&server.id).map(|shown| {
                                marked(div(), "status-lsp-memory")
                                    .font_family(tempest_ui::theme::mono_font())
                                    .text_color(theme::overlay())
                                    .child(shown.clone())
                            }))
                            .child(div().text_color(theme::subtext()).child(word));
                        if server.restart_count > 0 {
                            row = row.child(chip(format!("restarted {}×", server.restart_count)));
                        }
                        body = body.child(row);
                        if let Some(error) = &server.last_error {
                            body = body.child(
                                div()
                                    .pl_4()
                                    .max_w(px(360.))
                                    .text_size(px(11.))
                                    .text_color(theme::red())
                                    .child(error.clone()),
                            );
                        }
                        // What the server has logged lately, read when the
                        // card is drawn.
                        let log = registry
                            .as_ref()
                            .map(|registry| log_tail(&registry.log(&server.id)))
                            .unwrap_or_default();
                        if !log.is_empty() {
                            let mut lines = marked(div(), "status-lsp-log")
                                .pl_4()
                                .max_w(px(520.))
                                .flex()
                                .flex_col()
                                .font_family(tempest_ui::theme::mono_font())
                                .text_size(px(10.))
                                .text_color(theme::overlay());
                            for line in log {
                                lines = lines.child(div().truncate().child(line));
                            }
                            body = body.child(lines);
                        }
                    }
                    card(
                        div().child(
                            div()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child("Language Servers"),
                        ),
                        body,
                    )
                })
                .into_any_element(),
        )
    }
}

/// The frame every card has: a header over a body, above the bar.
fn card(header: gpui_kit::Div, body: impl IntoElement) -> gpui_kit::Div {
    marked(div(), "status-card")
        .mb_2()
        .rounded_lg()
        .border_1()
        .border_color(theme::surface1())
        .bg(theme::base())
        .shadow_xl()
        .overflow_hidden()
        .text_color(theme::text())
        .child(
            header
                .px_3()
                .py_2()
                .flex()
                .items_center()
                .gap_3()
                .bg(theme::mantle())
                .border_b_1()
                .border_color(theme::surface0()),
        )
        .child(body)
}

fn chip(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(theme::surface0())
        .text_size(px(10.))
        .text_color(theme::subtext())
        .child(text.into())
}

fn stale_badge() -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(10.))
        .text_color(theme::subtext())
        .child(div().size(px(6.)).rounded_full().bg(theme::yellow()))
        .child("stale")
}

/// A pill of token counts and cost, with a card of the full figures.
fn usage_pill(
    id: &'static str,
    label: &'static str,
    totals: UsageTokens,
    title: SharedString,
    subtitle: Option<String>,
    agents: Option<Vec<(String, UsageTokens)>>,
    stale: bool,
) -> AnyElement {
    let count = |mark: IconName, tokens: f64| {
        div()
            .flex()
            .items_center()
            .gap_0p5()
            .child(Icon::new(mark).with_size(px(10.)).text_color(theme::overlay()))
            .child(usage::format_tokens(tokens))
    };
    let pill = marked(div(), id)
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(theme::surface0())
        .text_size(px(11.))
        .when(stale, |pill| pill.opacity(0.7))
        .child(
            div()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::subtext())
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_color(theme::text())
                .child(count(IconName::ArrowDown, totals.input_tokens))
                .child(count(IconName::ArrowUp, totals.output_tokens))
                .child(count(IconName::RefreshCw, totals.cache_read_tokens)),
        )
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme::green())
                .child(usage::format_cost(totals.total_cost)),
        );
    let agents = Arc::new(agents);
    HoverCard::new(id)
        .anchor(Anchor::BottomRight)
        .open_delay(CARD_DELAY)
        .appearance(false)
        .trigger(pill)
        .content(move |_, _, _| {
            usage_card(title.clone(), subtitle.clone(), totals, agents.as_ref().as_deref(), stale)
        })
        .into_any_element()
}

/// The table behind a usage pill: every count in full, by agent when
/// there are agents to tell apart.
fn usage_card(
    title: SharedString,
    subtitle: Option<String>,
    totals: UsageTokens,
    agents: Option<&[(String, UsageTokens)]>,
    stale: bool,
) -> gpui_kit::Div {
    type Column = (&'static str, fn(&UsageTokens) -> String);
    const COLUMNS: [Column; 6] = [
        ("Input", |tokens| usage::format_tokens_exact(tokens.input_tokens)),
        ("Output", |tokens| usage::format_tokens_exact(tokens.output_tokens)),
        ("Cache Create", |tokens| usage::format_tokens_exact(tokens.cache_creation_tokens)),
        ("Cache Read", |tokens| usage::format_tokens_exact(tokens.cache_read_tokens)),
        ("Total Tokens", |tokens| usage::format_tokens_exact(tokens.total_tokens)),
        ("Cost", |tokens| usage::format_cost(tokens.total_cost)),
    ];
    let cell = |text: String| div().w(px(104.)).flex_none().text_right().child(text);
    let name = |text: String| div().w(px(96.)).flex_none().truncate().child(text);
    let row = |label: Option<String>, tokens: &UsageTokens, total: bool| {
        let mut row =
            div().px_3().flex().items_center().font_family(tempest_ui::theme::mono_font());
        row = if total { row.py_2() } else { row.py_1p5() };
        if agents.is_some() {
            row = row.child(
                name(label.unwrap_or_default())
                    .font_family(".SystemUIFont")
                    .text_color(if total { theme::text() } else { theme::subtext1() })
                    .when(total, |name| name.font_weight(gpui_kit::FontWeight::SEMIBOLD)),
            );
        }
        for (index, (_, format)) in COLUMNS.iter().enumerate() {
            let cost = index == COLUMNS.len() - 1;
            row = row.child(cell(format(tokens)).text_color(match (total, cost) {
                (true, true) => theme::green(),
                (true, false) => theme::text(),
                (false, _) => theme::subtext(),
            }));
        }
        row
    };

    let mut header = div().child(
        div()
            .flex_1()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div().text_size(px(12.)).font_weight(gpui_kit::FontWeight::SEMIBOLD).child(title),
            )
            .children(subtitle.map(chip)),
    );
    if let Some(rate) = totals.cache_hit_rate() {
        header = header.child(
            div()
                .text_size(px(11.))
                .font_family(tempest_ui::theme::mono_font())
                .text_color(theme::teal())
                .child(format!("{rate:.1}% cache hit")),
        );
    }
    if stale {
        header = header.child(stale_badge());
    }

    let mut heads =
        div().px_3().py_1p5().flex().items_center().text_size(px(10.)).text_color(theme::overlay());
    if agents.is_some() {
        heads = heads.child(name("Agent".to_owned()));
    }
    for (label, _) in COLUMNS {
        heads = heads.child(cell(label.to_owned()));
    }
    let mut table = div()
        .flex()
        .flex_col()
        .text_size(px(11.))
        .child(heads.border_b_1().border_color(theme::surface0()));
    for (label, tokens) in agents.into_iter().flatten() {
        table = table.child(
            row(Some(label.clone()), tokens, false).border_b_1().border_color(theme::surface0()),
        );
    }
    let total = row(Some("Total".to_owned()), &totals, true);
    table = table.child(if agents.is_some_and(|agents| !agents.is_empty()) {
        total.bg(theme::surface0()).border_t_1().border_color(theme::surface2())
    } else {
        total
    });
    card(header, table)
}

/// The card behind the subscription pill: every provider, its plan, each
/// window with a bar and when it resets; and a way to ask again.
fn subscription_card(
    providers: &[Quota],
    fetched_at: Option<u64>,
    refreshing: bool,
    view: WeakEntity<AppView>,
) -> gpui_kit::Div {
    let now = tempest_core::time::now_ms();
    let stale = providers.iter().filter(|quota| quota.is_stale).count();
    let updated = match (refreshing, fetched_at) {
        (true, _) => "Refreshing…".to_owned(),
        (false, None) => "Not updated yet".to_owned(),
        (false, Some(at)) => {
            let age = format!("Updated {}", subscription::format_relative_age(at, now));
            if stale > 0 { format!("{age} · {stale} stale") } else { age }
        }
    };
    let header = div()
        .child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child("Subscription Quotas"),
                )
                .child(div().text_size(px(10.)).text_color(theme::overlay()).child(updated)),
        )
        .child(
            Button::new("subscriptions-refresh")
                .ghost()
                .xsmall()
                .icon(IconName::RefreshCw)
                .label(if refreshing { "Refreshing" } else { "Refresh" })
                .disabled(refreshing)
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.core.update(cx, |core, cx| core.refresh_subscriptions(true, cx));
                    });
                }),
        );

    let mut body = div().w(px(340.)).p_3().flex().flex_col().gap_3();
    for (index, quota) in providers.iter().enumerate() {
        let mut section = div().flex().flex_col().gap_1p5();
        if index > 0 {
            section = section.pt_3().border_t_1().border_color(theme::surface0());
        }
        let state = match quota.status {
            _ if quota.is_stale => Some(("stale", theme::yellow())),
            Status::Loading => Some(("loading…", theme::overlay())),
            Status::Unavailable => Some(("unavailable", theme::overlay())),
            Status::Error => Some(("error", theme::red())),
            Status::Ok => None,
        };
        section =
            section.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(quota.display_name.clone()),
                    )
                    .children(quota.plan_label.clone().map(chip))
                    .child(div().flex_1())
                    .children(state.map(|(word, colour)| {
                        div().text_size(px(10.)).text_color(colour).child(word)
                    })),
            );
        // Windows under the heading of their group, in the order given.
        let mut group: Option<&str> = None;
        for window in &quota.windows {
            if window.group.as_deref() != group {
                group = window.group.as_deref();
                if let Some(name) = group {
                    section = section.child(
                        div()
                            .pt_1()
                            .text_size(px(10.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme::overlay())
                            .child(name.to_owned()),
                    );
                }
            }
            let colour = level_colour(window.used_percent);
            let resets = subscription::format_reset_countdown(window.resets_at, now);
            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.))
                    .child(div().w(px(104.)).flex_none().truncate().child(window.label.clone()))
                    .child(
                        div().flex_1().h(px(5.)).rounded_full().bg(theme::surface0()).child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(colour)
                                .w(gpui_kit::relative(window.used_percent as f32 / 100.)),
                        ),
                    )
                    .child(
                        div()
                            .w(px(34.))
                            .flex_none()
                            .text_right()
                            .font_family(tempest_ui::theme::mono_font())
                            .text_color(colour)
                            .child(format!("{}%", window.used_percent)),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .flex_none()
                            .text_right()
                            .text_size(px(10.))
                            .text_color(theme::overlay())
                            .child(resets.unwrap_or_default()),
                    ),
            );
        }
        if let Some(note) = &quota.extra_note {
            section = section
                .child(div().text_size(px(10.)).text_color(theme::overlay()).child(note.clone()));
        }
        if let Some(error) = quota.error.as_ref().filter(|_| quota.status != Status::Loading) {
            section = section.child(
                div()
                    .text_size(px(10.))
                    .text_color(if quota.status == Status::Error || quota.is_stale {
                        theme::yellow()
                    } else {
                        theme::overlay()
                    })
                    .child(error.clone()),
            );
        }
        body = body.child(section);
    }
    card(header, body)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::app_on_repo;
    use super::*;
    use gpui_kit::TestAppContext;
    use tempest_core::usage::{UsageData, UsageResponse};

    #[gpui_kit::test]
    fn resting_the_pointer_on_a_figure_opens_its_card(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let tokens = UsageTokens {
            input_tokens: 1_200.,
            output_tokens: 300.,
            cache_creation_tokens: 0.,
            cache_read_tokens: 9_000.,
            total_tokens: 10_500.,
            total_cost: 1.5,
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.usage = Some(UsageResponse {
                    data: UsageData {
                        daily_totals: Some(tokens),
                        agent_breakdowns: BTreeMap::from([("claude".to_owned(), tokens)]),
                        project_breakdowns: BTreeMap::new(),
                    },
                    is_stale: false,
                });
                cx.notify();
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let pill = cx.debug_bounds("status-usage-today").expect("the pill is drawn");
        assert!(cx.debug_bounds("status-card").is_none());

        cx.simulate_mouse_move(pill.center(), None, Default::default());
        cx.executor().advance_clock(CARD_DELAY + Duration::from_millis(50));
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        });
        let card = cx.debug_bounds("status-card").expect("the card opened");
        // Above the bar, and not wider than the window.
        assert!(card.bottom() <= pill.top(), "{card:?} is not above {pill:?}");
        let width = cx.update(|window, _| window.viewport_size().width);
        assert!(card.left() >= px(0.) && card.right() <= width, "{card:?} leaves the window");
    }

    #[test]
    fn the_end_of_a_log_is_what_is_shown() {
        let lines: Vec<String> = (1..=14).map(|number| format!("line {number}  ")).collect();
        let tail = log_tail(&lines);
        assert_eq!(tail.len(), LOG_LINES);
        assert_eq!((tail[0].as_str(), tail[LOG_LINES - 1].as_str()), ("line 5", "line 14"));
        // Empty lines are not counted, and a long one is cut where a character ends.
        let long = "é".repeat(200);
        let tail = log_tail(&["first".to_owned(), "  ".to_owned(), long]);
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[1].chars().count(), 161);
        assert!(log_tail(&[]).is_empty());
    }

    #[gpui_kit::test]
    fn the_language_servers_card_shows_what_a_server_logged_and_holds(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some(registry) = crate::lsp::testing::fake_registry(&scratch.config) else {
            eprintln!("skipped: python3 is not installed");
            return;
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.lsp = Some(registry.clone()));
        });
        let file = format!("{}/notes.txt", scratch.worktree);
        view.update_in(cx, |app, window, cx| app.open_file(&file, None, None, window, cx));
        // The stand-in logs a line once it is up.
        super::super::test_support::eventually(cx, "the server has logged", |_| {
            registry.states().iter().any(|state| !registry.log(&state.id).is_empty())
                && registry.ready_process(&scratch.worktree, "plaintext").is_some()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                for state in registry.states() {
                    core.lsp_states.insert(state.id.clone(), state);
                }
                core.watch_lsp_memory(cx);
                cx.notify();
            });
        });
        // The first sample comes one interval later.
        cx.executor().advance_clock(tempest_lsp::memory::SAMPLE_INTERVAL);
        super::super::test_support::eventually(cx, "the server's memory is sampled", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).lsp_memory.values().any(|shown| shown != "—")
            })
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let pill = cx.debug_bounds("status-lsp").expect("the pill is drawn");
        cx.simulate_mouse_move(pill.center(), None, Default::default());
        cx.executor().advance_clock(CARD_DELAY + Duration::from_millis(50));
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
        });
        let log = cx.debug_bounds("status-lsp-log").expect("the log is in the card");
        assert!(log.size.height > px(0.) && log.bottom() <= pill.top());
        cx.debug_bounds("status-lsp-memory").expect("the server's memory is in the card");
        registry.stop_all_and_wait();
    }
}
