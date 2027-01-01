//! The daemon's one view of herdr-core, shared by every phone.
//!
//! `tempest-hc` blocks, so herdr-core is followed on plain threads: one
//! holds the event subscription, another looks for new worktrees now and
//! then, and a third follows the tabs and host folders the app saves.
//! Each change is turned into phone events, numbered, kept in a short
//! history for resuming, and broadcast. Async code only reads the hub; it
//! never calls herdr-core.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};
use tempest_core::config::{PathResolver, Paths};
use tempest_core::hosts::HostFolders;
use tempest_core::worktree::WorktreeManager;
use tempest_hc::{HcClient, HcNotice, labels};
use tokio::sync::broadcast;

use crate::api::{Agent, Event, Terminal, Worktree};
use crate::model::{KnownWorktree, Model, SavedTabs, View, Watched};

/// How many past events are kept for a phone resuming with `since`.
const HISTORY: usize = 1024;
/// How many events may wait for one slow phone before it is sent a fresh
/// snapshot instead.
const BACKLOG: usize = 256;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

struct State {
    model: Model,
    /// Whether herdr-core is reachable and the model follows it.
    connected: bool,
    /// How many times the terminals were listed anew.
    listings: u64,
    seq: u64,
    agents: BTreeMap<String, Agent>,
    terminals: BTreeMap<String, Terminal>,
    worktrees: Vec<Worktree>,
    history: VecDeque<Event>,
}

/// Where a phone picks up: what it missed, then everything new.
pub struct Subscription {
    pub backlog: Vec<Event>,
    pub live: broadcast::Receiver<Event>,
}

pub struct Hub {
    epoch: String,
    state: Mutex<State>,
    sender: broadcast::Sender<Event>,
    /// Held while worktrees are looked for.
    looking: Mutex<()>,
    /// Counts what may matter to the notifier, which waits for it.
    stirred: (Mutex<u64>, Condvar),
    /// The agents phones have open, and until when that is taken to be so.
    open: Mutex<HashMap<String, Instant>>,
}

impl Hub {
    pub fn new() -> Arc<Hub> {
        let (sender, _) = broadcast::channel(BACKLOG);
        Arc::new(Hub {
            epoch: uuid::Uuid::new_v4().simple().to_string()[..12].to_owned(),
            state: Mutex::new(State {
                model: Model::default(),
                connected: false,
                listings: 0,
                seq: 0,
                agents: BTreeMap::new(),
                terminals: BTreeMap::new(),
                worktrees: Vec::new(),
                history: VecDeque::new(),
            }),
            sender,
            looking: Mutex::default(),
            stirred: Default::default(),
            open: Mutex::default(),
        })
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn is_connected(&self) -> bool {
        self.state.lock().connected
    }

    pub fn seq(&self) -> u64 {
        self.state.lock().seq
    }

    pub fn agents(&self) -> Vec<Agent> {
        self.state.lock().agents.values().cloned().collect()
    }

    /// One agent, as the list has it.
    pub fn agent(&self, id: &str) -> Option<Agent> {
        self.state.lock().agents.get(id).cloned()
    }

    pub fn terminals(&self) -> Vec<Terminal> {
        self.state.lock().terminals.values().cloned().collect()
    }

    pub fn worktrees(&self) -> Vec<Worktree> {
        self.state.lock().worktrees.clone()
    }

    /// Every agent as the notifier watches it; `None` while herdr-core
    /// cannot be reached, when nothing is known of them. With it, how many
    /// times they were listed anew: what they did before the last is not
    /// known.
    pub fn watched(&self) -> Option<(u64, BTreeMap<String, Watched>)> {
        let state = self.state.lock();
        state.connected.then(|| (state.listings, state.model.watched()))
    }

    /// Something changed that the notifier should look at.
    pub fn stir(&self) {
        *self.stirred.0.lock() += 1;
        self.stirred.1.notify_all();
    }

    /// Wait until something has changed since `last`, or `within` is over.
    pub fn wait_until_stirred(&self, last: u64, within: Duration) -> u64 {
        let mut count = self.stirred.0.lock();
        let until = Instant::now() + within;
        while *count == last && !self.stirred.1.wait_until(&mut count, until).timed_out() {}
        *count
    }

    /// A phone has this agent in front of it, and will for `lasting` unless
    /// it says so again.
    pub fn looked_at(&self, id: &str, lasting: Duration) {
        let now = Instant::now();
        let mut open = self.open.lock();
        open.retain(|_, until| *until > now);
        let until = open.entry(id.to_owned()).or_insert(now);
        let is_new = *until == now;
        *until = (*until).max(now + lasting);
        drop(open);
        if is_new {
            self.stir();
        }
    }

    /// The agents some phone has in front of it.
    pub fn open_on_a_phone(&self) -> HashSet<String> {
        let now = Instant::now();
        let open = self.open.lock();
        open.iter().filter(|(_, until)| **until > now).map(|(id, _)| id.clone()).collect()
    }

    /// Events after `since` in this epoch if they are all still kept;
    /// otherwise a snapshot. Taken together with the live receiver, so
    /// nothing falls between them.
    pub fn subscribe(&self, since: Option<(&str, u64)>) -> Subscription {
        let state = self.state.lock();
        let live = self.sender.subscribe();
        let resumable = since.filter(|(epoch, seq)| {
            *epoch == self.epoch
                && *seq <= state.seq
                && (*seq == state.seq
                    || state.history.front().is_some_and(|first| first.seq() <= seq + 1))
        });
        let backlog = match resumable {
            Some((_, seq)) => {
                state.history.iter().filter(|event| event.seq() > seq).cloned().collect()
            }
            None => vec![self.snapshot_of(&state, state.seq)],
        };
        Subscription { backlog, live }
    }

    /// Everything, as it is now, numbered `seq`.
    fn snapshot_of(&self, state: &State, seq: u64) -> Event {
        Event::Snapshot {
            seq,
            epoch: self.epoch.clone(),
            worktrees: state.worktrees.clone(),
            agents: state.agents.values().cloned().collect(),
            terminals: state.terminals.values().cloned().collect(),
        }
    }

    fn emit(&self, state: &mut State, event: impl FnOnce(u64) -> Event) {
        state.seq += 1;
        let event = event(state.seq);
        state.history.push_back(event.clone());
        while state.history.len() > HISTORY {
            state.history.pop_front();
        }
        // No receivers is not an error: no phone is connected.
        let _ = self.sender.send(event);
    }

    /// Work the phone's view out again and announce what changed. With
    /// `fresh`, announce it as one snapshot instead (after a resync).
    fn publish(&self, state: &mut State, fresh: bool) {
        self.stir();
        let View { agents, terminals, worktrees } = state.model.view();
        if fresh {
            state.agents = agents;
            state.terminals = terminals;
            state.worktrees = worktrees;
            let snapshot = self.snapshot_of(state, state.seq + 1);
            self.emit(state, |_| snapshot);
            return;
        }
        let gone: Vec<String> =
            state.agents.keys().filter(|id| !agents.contains_key(*id)).cloned().collect();
        for id in gone {
            self.emit(state, |seq| Event::AgentRemoved { seq, id: id.clone() });
        }
        for (id, agent) in &agents {
            if state.agents.get(id) != Some(agent) {
                self.emit(state, |seq| Event::Agent { seq, agent: agent.clone() });
            }
        }
        let gone: Vec<String> =
            state.terminals.keys().filter(|id| !terminals.contains_key(*id)).cloned().collect();
        for id in gone {
            self.emit(state, |seq| Event::TerminalRemoved { seq, id: id.clone() });
        }
        for (id, terminal) in &terminals {
            if state.terminals.get(id) != Some(terminal) {
                self.emit(state, |seq| Event::Terminal { seq, terminal: terminal.clone() });
            }
        }
        if worktrees != state.worktrees {
            self.emit(state, |seq| Event::Worktrees { seq, worktrees: worktrees.clone() });
        }
        state.agents = agents;
        state.terminals = terminals;
        state.worktrees = worktrees;
    }

    pub(crate) fn replace_terminals(&self, terminals: Vec<tempest_hc::HcTerminal>) {
        let mut state = self.state.lock();
        state.model.replace(terminals, now_ms());
        state.connected = true;
        state.listings += 1;
        self.publish(&mut state, true);
    }

    fn apply(&self, event: &tempest_hc::HcEvent) {
        let mut state = self.state.lock();
        state.model.apply(event, now_ms());
        self.publish(&mut state, false);
    }

    fn disconnected(&self) {
        self.state.lock().connected = false;
    }

    pub fn set_worktrees(&self, worktrees: Vec<KnownWorktree>) {
        let mut state = self.state.lock();
        state.model.set_worktrees(worktrees);
        self.publish(&mut state, false);
    }

    /// Look for worktrees now. One look at a time, so that a list made
    /// before a worktree was never takes the place of one made after.
    pub fn look_for_worktrees(&self, paths: &Paths) {
        let _looking = self.looking.lock();
        self.set_worktrees(known_worktrees(paths));
    }

    /// What the app saved of its tabs, and its folders on SSH hosts.
    pub fn set_saved(&self, tabs: Option<SavedTabs>, hosts: HostFolders) {
        let mut state = self.state.lock();
        state.model.set_tabs(tabs);
        state.model.set_host_folders(hosts);
        self.publish(&mut state, false);
    }
}

/// Where herdr-core is: a session's socket.
#[derive(Clone, Debug)]
pub struct CoreAddress {
    pub socket: PathBuf,
}

/// Follow herdr-core for as long as the process lives, reconnecting when
/// it goes away. The daemon never starts herdr-core itself: Tempest and
/// the command line do that.
pub fn follow_core(hub: Arc<Hub>, core: CoreAddress) {
    std::thread::Builder::new()
        .name("companion-hc".into())
        .spawn(move || {
            loop {
                if let Ok(client) = HcClient::connect_socket(&core.socket) {
                    follow_until_lost(&hub, &client);
                    hub.disconnected();
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .expect("start the herdr-core thread");
}

fn follow_until_lost(hub: &Hub, client: &HcClient) {
    let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
    let (notices, heard) = mpsc::channel();
    if client.subscribe(&ours, move |notice| drop(notices.send(notice))).is_err() {
        return;
    }
    // Finished terminals too, which the subscription's snapshot leaves out.
    // Changes since subscribing wait in the channel and apply on top.
    let Ok(all) = client.list_all(&ours) else {
        return;
    };
    hub.replace_terminals(all);
    for notice in heard {
        match notice {
            HcNotice::Event(event) => hub.apply(&event),
            HcNotice::Resync => {
                if !client.is_connected() {
                    return;
                }
                match client.list_all(&ours) {
                    Ok(all) => hub.replace_terminals(all),
                    Err(_) => return,
                }
            }
        }
    }
}

/// Look for new and removed worktrees every `every`, as the app does.
/// Finding them asks git and jj, so it runs on its own thread.
pub fn follow_worktrees(hub: Arc<Hub>, paths: Paths, every: Duration) {
    std::thread::Builder::new()
        .name("companion-worktrees".into())
        .spawn(move || {
            loop {
                hub.look_for_worktrees(&paths);
                std::thread::sleep(every);
            }
        })
        .expect("start the worktree thread");
}

pub fn known_worktrees(paths: &Paths) -> Vec<KnownWorktree> {
    let manager = WorktreeManager::load(paths.clone(), PathResolver::default(), &|_| false);
    let repos = manager.repos();
    manager
        .all_worktrees()
        .into_iter()
        .filter_map(|worktree| {
            let repo = repos.iter().find(|repo| repo.path == worktree.repo_path)?;
            Some(KnownWorktree {
                id: worktree.id,
                name: worktree.name,
                title: worktree.title,
                path: worktree.path,
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                repo_path: repo.path.clone(),
                host: None,
            })
        })
        .collect()
}

/// Follow the files the app keeps its tabs and host folders in, looking
/// every `every` for a change (a file's size or time). The app writes its
/// tabs within half a second of a change, so a short `every` keeps a phone
/// within a second of the window.
pub fn follow_saved(hub: Arc<Hub>, paths: Paths, every: Duration) {
    std::thread::Builder::new()
        .name("companion-saved".into())
        .spawn(move || {
            let tabs_file = paths.session_state_file();
            let hosts_file = paths.root().join("hosts.json");
            let stamp = |file: &std::path::Path| {
                std::fs::metadata(file).ok().map(|meta| (meta.len(), meta.modified().ok()))
            };
            let mut last = None;
            loop {
                let now = (stamp(&tabs_file), stamp(&hosts_file));
                if last.as_ref() != Some(&now) {
                    let tabs = SavedTabs::read(&tabs_file);
                    hub.set_saved(tabs, HostFolders::load(&paths));
                    last = Some(now);
                }
                std::thread::sleep(every);
            }
        })
        .expect("start the saved-tabs thread");
}
