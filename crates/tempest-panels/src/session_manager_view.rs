//! The Session Manager: every terminal herdr-core keeps, Tempest's or not,
//! in this app's core and in any other core running for this user, with
//! what is known about each and where in Tempest it shows.
//!
//! It is there to find what has gone astray: a terminal whose worktree is
//! gone, two terminals for one tab or one agent conversation, a scratch
//! core left running. One a tab shows is a click away; one no tab shows
//! can be ended, a finished one removed, another core stopped.
//!
//! Every listing and every action is a call to a core, so all of it runs
//! off the main thread; the view shows what came back. Other cores are
//! reached only through a socket already on disk: nothing here starts one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, EventEmitter, Hsla, ScrollHandle, SharedString, Window, div, px,
};
use tempest_hc::{HcClient, HcTerminal, labels};

use tempest_ui::theme;

/// How often the open manager looks again.
const POLL: Duration = Duration::from_secs(4);

pub enum SessionManagerEvent {
    /// Bring forward the tab of this terminal (its `tempest.terminal` id),
    /// or its worktree when no tab shows it yet.
    Go(String),
    Close,
}

/// A tab that shows a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabPlace {
    /// The worktree's path.
    pub worktree: String,
    /// The tab's title.
    pub tab: String,
    /// In the worktree's Run pane rather than its panes.
    pub run_pane: bool,
}

/// What the app knows that ties terminals to its worktrees and tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Links {
    /// By terminal id (`tempest.terminal`): the tab showing it.
    pub tabs: HashMap<String, TabPlace>,
    /// By terminal id: the address of the terminal the app follows for it,
    /// which is the one its tab shows when two carry the same id.
    pub followed: HashMap<String, String>,
    /// Every worktree Tempest has, by path: the name to show for it.
    pub worktrees: HashMap<String, String>,
}

/// Where a terminal stands with Tempest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// A tab shows it.
    InTab(TabPlace),
    /// Tempest's, in a worktree Tempest has, but no tab open now shows it.
    /// Going to it opens the worktree.
    InWorktree,
    /// Tempest's, but nothing in Tempest can show it: why.
    Orphaned(&'static str),
    /// Not started by Tempest (`hc run`, another program).
    NotTempest,
    /// In another core than the one this app uses.
    OtherCore,
}

impl Standing {
    /// What is worth looking at first comes first.
    fn rank(&self) -> u8 {
        match self {
            Standing::Orphaned(_) => 0,
            Standing::NotTempest => 1,
            Standing::OtherCore => 2,
            Standing::InWorktree => 3,
            Standing::InTab(_) => 4,
        }
    }
}

/// One core as it was last listed.
#[derive(Clone, Debug)]
pub struct CoreListing {
    /// The session's name (`HC_SESSION`).
    pub name: String,
    pub socket: PathBuf,
    /// The core this app keeps its terminals in.
    pub own: bool,
    /// Its terminals, finished ones too, or why they could not be listed.
    pub terminals: Result<Vec<HcTerminal>, String>,
}

/// A terminal with what was worked out about it.
#[derive(Clone, Debug)]
pub struct Row {
    pub core: String,
    pub terminal: HcTerminal,
    pub standing: Standing,
    /// Why it looks like a duplicate of another, if it does.
    pub duplicate: Option<String>,
}

impl Row {
    fn key(&self) -> String {
        format!("{}/{}", self.core, self.terminal.address)
    }

    fn label(&self, key: &str) -> Option<&str> {
        self.terminal.labels.get(key).map(String::as_str).filter(|value| !value.is_empty())
    }

    /// Whether a click can show it in this app.
    pub fn can_go(&self) -> bool {
        matches!(self.standing, Standing::InTab(_) | Standing::InWorktree)
    }
}

/// Where each terminal stands, and which look like duplicates, across all
/// the cores listed. Rows come in each core's order of worst first.
pub fn classify(cores: &[CoreListing], links: &Links) -> Vec<Row> {
    let duplicates = duplicates(cores);
    let mut rows = Vec::new();
    for core in cores {
        let Ok(terminals) = &core.terminals else {
            continue;
        };
        let start = rows.len();
        for terminal in terminals {
            let standing = standing(terminal, core.own, links);
            let duplicate = duplicates.get(&(core.name.clone(), terminal.address.clone())).cloned();
            rows.push(Row {
                core: core.name.clone(),
                terminal: terminal.clone(),
                standing,
                duplicate,
            });
        }
        rows[start..].sort_by(|a, b| {
            let worst =
                |row: &Row| (!row.terminal.is_live(), row.duplicate.is_none(), row.standing.rank());
            worst(a)
                .cmp(&worst(b))
                .then_with(|| a.label(labels::WORKTREE).cmp(&b.label(labels::WORKTREE)))
                .then_with(|| a.terminal.created_ms.cmp(&b.terminal.created_ms))
        });
    }
    rows
}

fn standing(terminal: &HcTerminal, own: bool, links: &Links) -> Standing {
    let label = |key: &str| terminal.labels.get(key).map(String::as_str).filter(|v| !v.is_empty());
    if !own {
        return Standing::OtherCore;
    }
    if label(labels::OWNER) != Some("1") {
        return Standing::NotTempest;
    }
    let Some(id) = label(labels::TERMINAL) else {
        return Standing::Orphaned("It has no tab id, so no tab can show it");
    };
    // Two with one id: the app follows one, and only that one can show.
    if links.followed.get(id).is_some_and(|address| *address != terminal.address) {
        return Standing::Orphaned("Another terminal with its tab id is the one Tempest shows");
    }
    if let Some(place) = links.tabs.get(id) {
        return Standing::InTab(place.clone());
    }
    match label(labels::WORKTREE) {
        Some(worktree) if links.worktrees.contains_key(worktree) => {
            if terminal.is_live() {
                Standing::InWorktree
            } else {
                Standing::Orphaned("It has finished and no tab shows it")
            }
        }
        Some(_) => Standing::Orphaned("Its worktree is not one Tempest has"),
        None => Standing::Orphaned("It names no worktree"),
    }
}

/// Live terminals that look like copies of one another, by core and
/// address: two in one core with the same tab id, or two anywhere going on
/// with the same agent conversation.
fn duplicates(cores: &[CoreListing]) -> HashMap<(String, String), String> {
    let live = || {
        cores.iter().flat_map(|core| {
            let terminals = core.terminals.as_deref().unwrap_or(&[]);
            terminals.iter().filter(|t| t.is_live()).map(move |t| (core.name.as_str(), t))
        })
    };
    let value =
        |t: &HcTerminal, key: &str| t.labels.get(key).filter(|value| !value.is_empty()).cloned();
    let mut found: HashMap<(String, String), String> = HashMap::new();
    let mut by_id: BTreeMap<(&str, String), Vec<&HcTerminal>> = BTreeMap::new();
    let mut by_session: BTreeMap<String, Vec<(&str, &HcTerminal)>> = BTreeMap::new();
    for (core, terminal) in live() {
        if let Some(id) = value(terminal, labels::TERMINAL) {
            by_id.entry((core, id)).or_default().push(terminal);
        }
        if let Some(session) = value(terminal, labels::SESSION) {
            by_session.entry(session).or_default().push((core, terminal));
        }
    }
    for ((core, id), terminals) in by_id {
        if terminals.len() < 2 {
            continue;
        }
        for terminal in &terminals {
            let others = others(terminals.iter().map(|t| (core, *t)), core, terminal);
            found.insert(
                (core.to_owned(), terminal.address.clone()),
                format!("Shares its tab id {id} with {others}"),
            );
        }
    }
    for (session, terminals) in by_session {
        if terminals.len() < 2 {
            continue;
        }
        for (core, terminal) in &terminals {
            let others = others(terminals.iter().copied(), core, terminal);
            let short: String = session.chars().take(8).collect();
            found.entry((core.to_string(), terminal.address.clone())).or_insert_with(|| {
                format!("Goes on with the same agent conversation ({short}…) as {others}")
            });
        }
    }
    found
}

/// The other terminals of a group, named by address, and by core where it
/// is another.
fn others<'a>(
    group: impl Iterator<Item = (&'a str, &'a HcTerminal)>,
    core: &str,
    terminal: &HcTerminal,
) -> String {
    let names: Vec<String> = group
        .filter(|(other_core, other)| !(*other_core == core && other.address == terminal.address))
        .map(|(other_core, other)| {
            if other_core == core {
                other.address.clone()
            } else {
                format!("{} in {other_core}", other.address)
            }
        })
        .collect();
    names.join(", ")
}

/// List this app's core through its own connection, and every other core
/// with a socket on disk through a connection of its own. A socket that
/// does not answer is a core that has stopped without tidying up.
pub fn list_cores(own: Option<&HcClient>, own_name: &str) -> Vec<CoreListing> {
    let mut cores = Vec::new();
    let everything = BTreeMap::new();
    if let Some(client) = own {
        cores.push(CoreListing {
            name: own_name.to_owned(),
            socket: tempest_hc::socket_path(own_name),
            own: true,
            terminals: client.list_all(&everything).map_err(|error| error.to_string()),
        });
    }
    for (name, socket) in tempest_hc::sessions_on_disk(own_name) {
        if own.is_some() && name == own_name {
            continue;
        }
        let terminals = HcClient::connect_socket(&socket)
            .map_err(|_| "Not answering: its socket was left behind by a core that stopped".into())
            .and_then(|client| client.list_all(&everything).map_err(|error| error.to_string()));
        cores.push(CoreListing { name, socket, own: false, terminals });
    }
    cores
}

/// Something asked of a core from the manager.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    /// End a live terminal's program.
    End { core: String, address: String },
    /// Take a finished terminal off the core's list.
    Remove { core: String, address: String },
    /// Stop another core and everything in it.
    StopCore(String),
}

impl Action {
    fn key(&self) -> String {
        match self {
            Action::End { core, address } => format!("end:{core}/{address}"),
            Action::Remove { core, address } => format!("remove:{core}/{address}"),
            Action::StopCore(core) => format!("stop:{core}"),
        }
    }
}

pub struct SessionManagerView {
    own: Option<HcClient>,
    own_name: String,
    cores: Vec<CoreListing>,
    links: Links,
    rows: Vec<Row>,
    /// Nothing has been listed yet.
    loading: bool,
    show_finished: bool,
    /// Rows showing all their labels, by core and address.
    expanded: HashSet<String>,
    /// The action asked for once, waiting for a second click to confirm.
    armed: Option<String>,
    /// What went wrong with the last action, if it did.
    error: Option<String>,
    /// Bumped by each look, so that an earlier answer arriving late is dropped.
    generation: u64,
    /// The list under the column heads, which stay put while it scrolls.
    scroll: ScrollHandle,
}

impl EventEmitter<SessionManagerEvent> for SessionManagerView {}

impl SessionManagerView {
    /// `own` is the app's connection to its core, if it has one, and
    /// `own_name` that core's session.
    pub fn new(
        own: Option<HcClient>,
        own_name: String,
        links: Links,
        cx: &mut Context<Self>,
    ) -> Self {
        let view = Self {
            own,
            own_name,
            cores: Vec::new(),
            links,
            rows: Vec::new(),
            loading: true,
            show_finished: false,
            expanded: HashSet::new(),
            armed: None,
            error: None,
            generation: 0,
            scroll: ScrollHandle::new(),
        };
        // Tests hand it their cores: it never looks at this Mac's own.
        if cfg!(any(test, feature = "test-support")) {
            return view;
        }
        cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    return;
                }
                cx.background_executor().timer(POLL).await;
            }
        })
        .detach();
        view
    }

    /// For a test: the list's scroll.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scroll(&self) -> &ScrollHandle {
        &self.scroll
    }

    /// For a test: list these cores rather than look.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cores(&mut self, cores: Vec<CoreListing>, cx: &mut Context<Self>) {
        self.generation += 1;
        self.loading = false;
        self.cores = cores;
        self.reclassify(cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Take the app's tabs and worktrees as they now stand. This runs at
    /// every paint of the app, so finding nothing changed does nothing.
    pub fn set_links(&mut self, links: Links, cx: &mut Context<Self>) {
        if links != self.links {
            self.links = links;
            self.reclassify(cx);
        }
    }

    fn reclassify(&mut self, cx: &mut Context<Self>) {
        self.rows = classify(&self.cores, &self.links);
        cx.notify();
    }

    /// List every core again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let own = self.own.clone();
        let own_name = self.own_name.clone();
        cx.spawn(async move |this, cx| {
            let cores = cx
                .background_executor()
                .spawn(async move { list_cores(own.as_ref(), &own_name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.loading = false;
                    this.cores = cores;
                    this.reclassify(cx);
                }
            });
        })
        .detach();
    }

    /// A first click arms an action; a second carries it out.
    fn press(&mut self, action: Action, cx: &mut Context<Self>) {
        let key = action.key();
        // Ending a program is done at once; taking a terminal off the list
        // and stopping a whole core ask for a second click.
        let confirm = !matches!(action, Action::End { .. });
        if confirm && self.armed.as_deref() != Some(key.as_str()) {
            self.armed = Some(key);
            cx.notify();
            return;
        }
        self.armed = None;
        self.error = None;
        let own = self.own.clone().filter(|_| !matches!(action, Action::StopCore(_)));
        let own_name = self.own_name.clone();
        let socket = |core: &str| {
            self.cores.iter().find(|listing| listing.name == core).map(|l| l.socket.clone())
        };
        let target = match &action {
            Action::End { core, .. } | Action::Remove { core, .. } | Action::StopCore(core) => {
                (core.clone(), socket(core))
            }
        };
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move {
                    let (core, socket) = target;
                    let client = match own.filter(|_| core == own_name) {
                        Some(client) => client,
                        None => {
                            let socket = socket.ok_or_else(|| format!("{core} is gone"))?;
                            HcClient::connect_socket(&socket).map_err(|e| e.to_string())?
                        }
                    };
                    match &action {
                        Action::End { address, .. } => client.kill(address),
                        Action::Remove { address, .. } => client.remove(address),
                        Action::StopCore(_) => client.stop_server(),
                    }
                    .map_err(|error| error.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = done {
                    this.error = Some(error);
                }
                this.refresh(cx);
            });
        })
        .detach();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.rows.iter().filter(|row| row.terminal.is_live());
        let (mut count, mut orphaned, mut doubled) = (0, 0, 0);
        for row in live {
            count += 1;
            orphaned += usize::from(matches!(row.standing, Standing::Orphaned(_)));
            doubled += usize::from(row.duplicate.is_some());
        }
        let cores = self.cores.iter().filter(|core| core.terminals.is_ok()).count();
        let summary = if self.loading {
            "Asking herdr-core…".to_owned()
        } else {
            let mut parts = vec![
                plural(cores, "core running", "cores running"),
                plural(count, "live terminal", "live terminals"),
            ];
            if orphaned > 0 {
                parts.push(plural(orphaned, "orphaned", "orphaned"));
            }
            if doubled > 0 {
                parts.push(plural(doubled, "possible duplicate", "possible duplicates"));
            }
            parts.join(" · ")
        };
        let finished = self.rows.iter().filter(|row| !row.terminal.is_live()).count();
        div()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme::surface0())
            .child(Icon::new(IconName::Cpu).with_size(px(18.)).text_color(theme::subtext()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Session Manager"),
                    )
                    .child(
                        div()
                            .id("session-manager-summary")
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child(summary),
                    ),
            )
            .when(finished > 0, |header| {
                header.child(
                    Button::new("session-manager-finished")
                        .ghost()
                        .small()
                        .label(if self.show_finished {
                            "Hide finished".to_owned()
                        } else {
                            format!("Show {finished} finished")
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_finished = !this.show_finished;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("session-manager-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Look again")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("session-manager-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close Session Manager")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SessionManagerEvent::Close))),
            )
    }

    fn render_column_heads(&self) -> impl IntoElement {
        let head =
            |text: &'static str| div().text_size(px(11.)).text_color(theme::overlay()).child(text);
        row_layout()
            .debug_selector(|| "session-manager-heads".to_owned())
            .py_1p5()
            .border_b_1()
            .border_color(theme::surface0())
            .child(div().w(px(CHEVRON_WIDTH)))
            .child(div().flex_1().min_w_0().child(head("Terminal")))
            .child(div().w(px(STATE_WIDTH)).child(head("State")))
            .child(div().w(px(WORKTREE_WIDTH)).child(head("Worktree")))
            .child(div().w(px(PLACE_WIDTH)).child(head("In Tempest")))
            .child(div().w(px(AGE_WIDTH)).child(head("Started")))
            .child(div().w(px(ACTION_WIDTH)))
    }

    /// The band above a core's terminals.
    fn render_core_head(&self, core: &CoreListing, cx: &mut Context<Self>) -> AnyElement {
        let note = match (&core.terminals, core.own) {
            (Err(error), _) => error.clone(),
            (Ok(_), true) => "This app's terminals".to_owned(),
            (Ok(_), false) if is_tempest_session(&core.name) => {
                "Another Tempest's terminals (another build, data folder or test run)".to_owned()
            }
            (Ok(_), false) => "Not Tempest's".to_owned(),
        };
        let live =
            core.terminals.as_ref().map_or(0, |all| all.iter().filter(|t| t.is_live()).count());
        let action = Action::StopCore(core.name.clone());
        let armed = self.armed.as_deref() == Some(action.key().as_str());
        let can_stop = !core.own && core.terminals.is_ok();
        let selector = format!("session-core-{}", core.name);
        row_layout()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector)
            .pt_3()
            .pb_1p5()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(core.name.clone()),
                    )
                    .when(core.terminals.is_ok(), |head| {
                        head.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(plural(live, "live", "live")),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(format!("· {note}")),
                    ),
            )
            .when(can_stop, |head| {
                head.child(
                    Button::new(SharedString::from(format!("session-stop-{}", core.name)))
                        .ghost()
                        .small()
                        .when(armed, |button| button.danger())
                        .label(if armed { "Stop it and its terminals?" } else { "Stop core" })
                        .tooltip("Stop this core and end every program in it")
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.press(action.clone(), cx)),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_row(&self, row: &Row, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let key = row.key();
        let terminal = &row.terminal;
        let expanded = self.expanded.contains(&key);
        let title = row
            .label(labels::LABEL)
            .map(str::to_owned)
            .or_else(|| match &row.standing {
                Standing::InTab(place) => Some(place.tab.clone()),
                _ => None,
            })
            .or_else(|| terminal.name.clone().filter(|name| !name.is_empty()))
            .or_else(|| row.label(labels::KIND).map(kind_name))
            .or_else(|| terminal.foreground.as_ref().map(|fg| fg.name.clone()))
            .unwrap_or_else(|| "Terminal".to_owned());
        let mut facts = vec![terminal.address.clone()];
        if let Some(kind) = row.label(labels::KIND) {
            facts.push(kind_name(kind));
        }
        if let Some(fg) = terminal.foreground.as_ref().filter(|fg| !fg.name.is_empty()) {
            facts.push(fg.name.clone());
        }
        if let Some(pid) = terminal.pid {
            facts.push(format!("pid {pid}"));
        }
        if let Some(session) = row.label(labels::SESSION) {
            facts.push(format!("conversation {}", session.chars().take(8).collect::<String>()));
        }
        let worktree = row.label(labels::WORKTREE);
        let worktree_name = worktree
            .map(|path| self.links.worktrees.get(path).cloned().unwrap_or_else(|| last_part(path)));
        let go = row.can_go().then(|| row.label(labels::TERMINAL).map(str::to_owned)).flatten();
        let action = if terminal.is_live() {
            Action::End { core: row.core.clone(), address: terminal.address.clone() }
        } else {
            Action::Remove { core: row.core.clone(), address: terminal.address.clone() }
        };
        let armed = self.armed.as_deref() == Some(action.key().as_str());
        let in_tab = matches!(row.standing, Standing::InTab(_));
        let toggle_key = key.clone();
        let line = row_layout()
            .id(SharedString::from(format!("session-row-{key}")))
            .py_2()
            .hover(|style| style.bg(theme::mantle()))
            .child(
                div().w(px(CHEVRON_WIDTH)).child(
                    Button::new(SharedString::from(format!("session-more-{key}")))
                        .ghost()
                        .xsmall()
                        .icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                        .tooltip(if expanded { "Fewer details" } else { "All its details" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded.remove(&toggle_key) {
                                this.expanded.insert(toggle_key.clone());
                            }
                            cx.notify();
                        })),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr_2()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(SharedString::from(format!("session-go-{key}")))
                            .text_size(px(13.))
                            .truncate()
                            .when_some(go, |title, id| {
                                title
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(theme::blue()))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(SessionManagerEvent::Go(id.clone()))
                                    }))
                            })
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .truncate()
                            .child(facts.join(" · ")),
                    ),
            )
            .child(div().w(px(STATE_WIDTH)).pr_2().child(render_state(terminal)))
            .child(
                div()
                    .w(px(WORKTREE_WIDTH))
                    .pr_2()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .truncate()
                            .child(worktree_name.unwrap_or_else(|| "—".to_owned())),
                    )
                    .when_some(worktree, |cell, path| {
                        cell.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .truncate()
                                .child(path.to_owned()),
                        )
                    }),
            )
            .child(div().w(px(PLACE_WIDTH)).pr_2().child(render_place(row)))
            .child(div().w(px(AGE_WIDTH)).text_size(px(12.)).text_color(theme::subtext()).child(
                if terminal.created_ms == 0 {
                    "—".to_owned()
                } else {
                    format!("{} ago", tempest_core::attention::elapsed(terminal.created_ms, now))
                },
            ))
            .child(
                div().w(px(ACTION_WIDTH)).flex().justify_end().child(
                    Button::new(SharedString::from(format!("session-act-{key}")))
                        .small()
                        .map(|button| match (&action, armed) {
                            // Ending is one click: a plain button, not a ghost.
                            (Action::End { .. }, _) => button.outline().label("End"),
                            (_, false) => button.ghost().icon(IconName::Trash).label("Remove"),
                            (_, true) => button.ghost().danger().label("Remove?"),
                        })
                        .tooltip(match (&action, in_tab) {
                            (Action::End { .. }, true) => {
                                "End its program (its tab will show that it ended)"
                            }
                            (Action::End { .. }, false) => "End its program",
                            _ => "Take it off herdr-core's list",
                        })
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.press(action.clone(), cx)),
                        ),
                ),
            );
        div()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::surface0())
            .child(line)
            .when_some(row.duplicate.clone(), |block, why| {
                block.child(notice_line(IconName::Copy, theme::yellow(), why))
            })
            .when_some(
                match &row.standing {
                    Standing::Orphaned(why) => Some(*why),
                    _ => None,
                },
                |block, why| block.child(notice_line(IconName::TriangleAlert, theme::red(), why)),
            )
            .when(expanded, |block| block.child(render_details(terminal, now)))
            .into_any_element()
    }
}

/// A line under a row saying what is odd about it.
fn notice_line(icon: IconName, colour: Hsla, text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .pl(px(16. + CHEVRON_WIDTH))
        .pb_1p5()
        .text_size(px(11.))
        .text_color(colour)
        .child(Icon::new(icon).with_size(px(12.)))
        .child(text.into())
}

/// Everything else known about a terminal.
fn render_details(terminal: &HcTerminal, now: u64) -> impl IntoElement {
    let mut facts: Vec<(String, String)> = Vec::new();
    let mut fact = |name: &str, value: String| facts.push((name.to_owned(), value));
    fact("Address", terminal.address.clone());
    if let Some(name) = terminal.name.as_ref().filter(|name| !name.is_empty()) {
        fact("Name", name.clone());
    }
    fact("State", terminal.state.clone());
    if let Some(code) = terminal.exit_code {
        fact("Exit code", code.to_string());
    }
    if let Some(pid) = terminal.pid {
        fact("Process", pid.to_string());
    }
    if let Some(fg) = &terminal.foreground {
        fact("In front", format!("{} (pid {})", fg.name, fg.pid));
    }
    let cwd = terminal.foreground.as_ref().map_or("", |fg| fg.cwd.as_str());
    let cwd = if cwd.is_empty() { terminal.cwd.as_str() } else { cwd };
    if !cwd.is_empty() {
        fact("Folder", cwd.to_owned());
    }
    fact("Size", format!("{} × {}", terminal.cols, terminal.rows));
    if terminal.created_ms > 0 {
        let seconds = (terminal.created_ms / 1000) as i64;
        let date = tempest_core::time::local_date(seconds).unwrap_or_default();
        let ago = tempest_core::attention::elapsed(terminal.created_ms, now);
        fact("Started", format!("{date} ({ago} ago)"));
    }
    if let Some(status) = &terminal.status {
        let mut text = status.state.clone();
        if let Some(kind) = &status.kind {
            text.push_str(&format!(" ({kind})"));
        }
        if !status.msg.is_empty() {
            text.push_str(&format!(": {}", status.msg));
        }
        fact("Status", text);
    }
    if terminal.turn > 0 {
        fact("Turns", terminal.turn.to_string());
    }
    for (key, value) in &terminal.labels {
        fact(key, value.clone());
    }
    div().flex().flex_col().gap_0p5().pl(px(16. + CHEVRON_WIDTH)).pr_4().pb_2().children(
        facts.into_iter().map(|(name, value)| {
            div()
                .flex()
                .gap_2()
                .text_size(px(11.))
                .child(div().w(px(150.)).flex_none().text_color(theme::overlay()).child(name))
                .child(div().flex_1().min_w_0().text_color(theme::subtext()).child(value))
        }),
    )
}

fn render_state(terminal: &HcTerminal) -> impl IntoElement {
    let (text, colour) = if !terminal.is_live() {
        let text = match terminal.exit_code {
            Some(code) => format!("Finished ({code})"),
            None => "Finished".to_owned(),
        };
        (text, theme::overlay())
    } else {
        match terminal.reported_state() {
            Some("working") => ("Working".to_owned(), theme::blue()),
            Some("blocked") => ("Needs input".to_owned(), theme::yellow()),
            Some("error") => ("Error".to_owned(), theme::red()),
            Some("done") => ("Done".to_owned(), theme::green()),
            Some("idle") => ("Idle".to_owned(), theme::subtext()),
            _ => ("Running".to_owned(), theme::subtext()),
        }
    };
    div().text_size(px(12.)).text_color(colour).child(text)
}

fn render_place(row: &Row) -> impl IntoElement {
    let (text, colour) = match &row.standing {
        Standing::InTab(place) if place.run_pane => ("In the Run pane".to_owned(), theme::green()),
        Standing::InTab(_) => ("In a tab".to_owned(), theme::green()),
        Standing::InWorktree => ("No tab open".to_owned(), theme::subtext()),
        Standing::Orphaned(_) => ("Orphaned".to_owned(), theme::red()),
        Standing::NotTempest => ("Not Tempest's".to_owned(), theme::overlay()),
        Standing::OtherCore => ("Another core".to_owned(), theme::overlay()),
    };
    div().text_size(px(12.)).text_color(colour).child(text)
}

const CHEVRON_WIDTH: f32 = 28.;
const STATE_WIDTH: f32 = 110.;
const WORKTREE_WIDTH: f32 = 220.;
const PLACE_WIDTH: f32 = 120.;
const AGE_WIDTH: f32 = 80.;
const ACTION_WIDTH: f32 = 100.;

fn row_layout() -> gpui_kit::Div {
    div().w_full().flex().items_center().px_4()
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Whether a session's name is one a Tempest build or test run would use.
fn is_tempest_session(name: &str) -> bool {
    name == "tempest" || name.starts_with("tempest3") || name.starts_with("tempest-")
}

/// A tab kind as the app names it.
fn kind_name(kind: &str) -> String {
    match kind {
        "claude" => "Claude",
        "codex" => "Codex",
        "pi" => "Pi",
        "antigravity" => "Antigravity",
        "vibe" => "Mistral Vibe",
        "shell" => "Shell",
        "run" => "Run script",
        other => return other.to_owned(),
    }
    .to_owned()
}

/// The last part of a path: a worktree Tempest does not know, by its folder.
fn last_part(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_owned()
}

impl Render for SessionManagerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = tempest_core::time::now_ms();
        let mut rows: Vec<AnyElement> = Vec::new();
        let cores = self.cores.clone();
        let listed = self.rows.clone();
        for core in &cores {
            rows.push(self.render_core_head(core, cx));
            let mine = listed
                .iter()
                .filter(|row| row.core == core.name)
                .filter(|row| self.show_finished || row.terminal.is_live());
            for row in mine {
                rows.push(self.render_row(row, now, cx));
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .child(self.render_header(cx))
            .when_some(self.error.clone(), |view, error| {
                view.child(notice_line(IconName::CircleAlert, theme::red(), error))
            })
            .when(self.own.is_none(), |view| {
                view.child(notice_line(
                    IconName::Info,
                    theme::subtext(),
                    "This run of Tempest keeps its terminals itself, not in herdr-core: only other cores are listed",
                ))
            })
            .child(self.render_column_heads())
            .child(
                div()
                    .id("session-manager-rows")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .when(!self.loading && self.cores.is_empty(), |list| {
                        list.child(
                            div()
                                .p_4()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("No herdr-core is running."),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(address: &str, labels: &[(&str, &str)]) -> HcTerminal {
        HcTerminal {
            address: address.into(),
            state: "live".into(),
            labels: labels.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            ..HcTerminal::default()
        }
    }

    fn ours(id: &str, worktree: &str) -> Vec<(&'static str, String)> {
        vec![
            (labels::OWNER, "1".into()),
            (labels::TERMINAL, id.into()),
            (labels::WORKTREE, worktree.into()),
            (labels::KIND, "claude".into()),
        ]
    }

    fn with(address: &str, labels: Vec<(&str, String)>) -> HcTerminal {
        let pairs: Vec<(&str, &str)> = labels.iter().map(|(k, v)| (*k, v.as_str())).collect();
        terminal(address, &pairs)
    }

    fn core(name: &str, own: bool, terminals: Vec<HcTerminal>) -> CoreListing {
        CoreListing { name: name.into(), socket: PathBuf::new(), own, terminals: Ok(terminals) }
    }

    fn links() -> Links {
        let place = TabPlace { worktree: "/w/a".into(), tab: "Claude".into(), run_pane: false };
        Links {
            tabs: HashMap::from([("tab-1".to_owned(), place)]),
            followed: HashMap::from([("tab-1".to_owned(), "t1".to_owned())]),
            worktrees: HashMap::from([
                ("/w/a".to_owned(), "repo / a".to_owned()),
                ("/w/b".to_owned(), "repo / b".to_owned()),
            ]),
        }
    }

    fn standing_of<'a>(rows: &'a [Row], core: &str, address: &str) -> &'a Row {
        rows.iter().find(|row| row.core == core && row.terminal.address == address).unwrap()
    }

    #[test]
    fn each_terminal_is_placed_by_its_labels_and_the_apps_tabs() {
        let mut finished = with("t6", ours("tab-6", "/w/b"));
        finished.state = "finished".into();
        let cores = vec![
            core(
                "mine",
                true,
                vec![
                    with("t1", ours("tab-1", "/w/a")),
                    with("t2", ours("tab-2", "/w/b")),
                    with("t3", ours("tab-3", "/w/gone")),
                    terminal("t4", &[("purpose", "hc run")]),
                    terminal("t5", &[(labels::OWNER, "1")]),
                    finished,
                ],
            ),
            core("other", false, vec![with("t1", ours("tab-9", "/w/a"))]),
        ];
        let rows = classify(&cores, &links());
        let place = |core: &str, address: &str| standing_of(&rows, core, address).standing.clone();
        assert!(matches!(place("mine", "t1"), Standing::InTab(ref p) if p.worktree == "/w/a"));
        assert_eq!(place("mine", "t2"), Standing::InWorktree);
        assert!(matches!(place("mine", "t3"), Standing::Orphaned(why) if why.contains("worktree")));
        assert_eq!(place("mine", "t4"), Standing::NotTempest);
        assert!(matches!(place("mine", "t5"), Standing::Orphaned(why) if why.contains("tab id")));
        assert!(matches!(place("mine", "t6"), Standing::Orphaned(why) if why.contains("finished")));
        assert_eq!(place("other", "t1"), Standing::OtherCore);
        assert!(standing_of(&rows, "mine", "t1").can_go());
        assert!(standing_of(&rows, "mine", "t2").can_go());
        assert!(!standing_of(&rows, "mine", "t3").can_go());
        assert!(!standing_of(&rows, "other", "t1").can_go());

        // Worst first within a core: the orphans, then what is fine, then the finished.
        let order: Vec<&str> = rows
            .iter()
            .filter(|row| row.core == "mine")
            .map(|row| row.terminal.address.as_str())
            .collect();
        assert_eq!(order.last(), Some(&"t6"));
        assert_eq!(order[order.len() - 2], "t1", "{order:?}");
        assert!(order[..2].iter().all(|a| ["t3", "t5"].contains(a)), "{order:?}");
    }

    #[test]
    fn copies_of_one_tab_or_one_conversation_are_pointed_out() {
        let mut agent = ours("tab-1", "/w/a");
        agent.push((labels::SESSION, "abcdef0123456789".into()));
        let mut finished = with("t9", ours("tab-1", "/w/a"));
        finished.state = "finished".into();
        let cores = vec![
            core(
                "mine",
                true,
                vec![
                    with("t1", agent.clone()),
                    // The same tab id again: the app follows t1, not this one.
                    with("t2", ours("tab-1", "/w/a")),
                    // A finished copy is no duplicate: it runs nothing.
                    finished,
                ],
            ),
            // The same conversation going on in another core.
            core("other", false, vec![with("t5", agent)]),
        ];
        let rows = classify(&cores, &links());
        let row = |core: &str, address: &str| standing_of(&rows, core, address);
        let t1 = row("mine", "t1").duplicate.clone().unwrap();
        assert!(t1.contains("tab id tab-1 with t2"), "{t1}");
        let t2 = row("mine", "t2");
        assert!(t2.duplicate.is_some());
        assert!(matches!(t2.standing, Standing::Orphaned(why) if why.contains("Another terminal")));
        let t5 = row("other", "t5").duplicate.clone().unwrap();
        assert!(t5.contains("conversation (abcdef01…) as t1 in mine"), "{t5}");
        assert!(row("mine", "t9").duplicate.is_none());
        // Duplicates come first.
        assert_eq!(rows[0].terminal.address, "t2");
    }

    #[test]
    fn a_core_that_does_not_answer_lists_nothing() {
        let cores = vec![CoreListing {
            name: "gone".into(),
            socket: PathBuf::new(),
            own: false,
            terminals: Err("Not answering".into()),
        }];
        assert!(classify(&cores, &Links::default()).is_empty());
    }

    #[gpui_kit::test]
    fn end_acts_at_once_and_remove_asks_first(cx: &mut gpui_kit::TestAppContext) {
        let view = cx.new(|cx| SessionManagerView::new(None, "mine".into(), Links::default(), cx));
        // The core has gone, so whatever is tried fails: that is how a
        // press that acted shows here.
        let end = Action::End { core: "gone".into(), address: "t1".into() };
        view.update(cx, |view, cx| view.press(end, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.armed.is_none(), "End does not wait for a second click");
            assert!(view.error.as_deref().is_some_and(|e| e.contains("gone")), "{:?}", view.error);
        });

        let remove = Action::Remove { core: "gone".into(), address: "t2".into() };
        view.update(cx, |view, cx| view.press(remove.clone(), cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.armed.as_deref(), Some(remove.key().as_str()));
        });
    }
}
