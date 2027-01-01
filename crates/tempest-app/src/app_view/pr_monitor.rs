//! Process-wide PR review-comment monitor runtime on [`AppCore`].
//!
//! Coordinates [`PrMonitorStore`], [`PrSocketServer`] (`pr-channel.sock`), and
//! periodic background `gh` polling without ever performing blocking I/O on the
//! main thread.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::{Context, Task};
pub(super) use tempest_core::pr::monitor::PausedMonitor;
use tempest_core::pr::monitor::{
    DEFAULT_POLL_INTERVAL_SECS, DraftPostBody, PrMonitorConfig, PrMonitorStore,
    fetch_poll_snapshot, new_comment_event_json, post_reply_to_github,
};
use tempest_core::pr::socket_server::PrSocketServer;
use tempest_core::time::{iso8601, now_ms};

use super::core::AppCore;

const DRAFT_ACK_TIMEOUT: Duration = Duration::from_secs(5);

type IncomingDraft = (String, DraftPostBody, std::sync::mpsc::SyncSender<bool>);

/// Process-wide PR monitor runtime state owned by [`AppCore`].
#[derive(Default)]
pub(super) struct PrMonitorWork {
    pub(super) store: PrMonitorStore,
    pub(super) socket: Option<Arc<PrSocketServer>>,
    /// Previous socket server whose background accept loop is still tearing down;
    /// awaited off the main thread before binding a replacement socket so rapid
    /// stop/start never races with `AddrInUse`.
    stopping_socket: Option<Arc<PrSocketServer>>,
    socket_starting: bool,
    pending_socket_starts: Vec<(String, u64)>,
    generation: HashMap<String, u64>,
    next_gen: u64,
    pub(super) busy: HashSet<String>,
    pub(super) errors: HashMap<String, String>,
    pub(super) approving: HashSet<String>,
    /// Active in-flight poll keyed by worktree -> monitor generation that started it.
    polling: HashMap<String, u64>,
    poll_tasks: HashMap<String, Task<()>>,
    /// For each worktree whose monitor was started and not stopped, also while
    /// it is paused: set when it is stopped, for the tasks that still have
    /// comments of it to send.
    stopped: HashMap<String, Arc<AtomicBool>>,
    draft_rx_task: Option<Task<()>>,
}

impl PrMonitorWork {
    fn bump_gen(&mut self, worktree: &str) -> u64 {
        self.next_gen += 1;
        let generation = self.next_gen;
        self.generation.insert(worktree.to_owned(), generation);
        generation
    }

    /// Have the comments of `worktree`'s monitor that are not in the socket yet
    /// dropped. To be called before the socket is cleared of the others.
    fn drop_unsent(&mut self, worktree: &str) {
        if let Some(stopped) = self.stopped.remove(worktree) {
            stopped.store(true, Ordering::Release);
        }
    }
}

impl AppCore {
    /// Start monitoring a pull request for review comments in `config.worktree_path`.
    /// Lazily binds `pr-channel.sock` on a background thread and polls GitHub
    /// immediately and every 60 s thereafter.
    pub(super) fn start_pr_monitor(&mut self, config: PrMonitorConfig, cx: &mut Context<Self>) {
        self.pr_monitor.drop_unsent(&config.worktree_path);
        if let Some(socket) = self.pr_monitor.socket.clone() {
            let worktree = config.worktree_path.clone();
            cx.background_executor()
                .spawn(async move {
                    socket.clear_workspace(&worktree);
                })
                .detach();
        }
        self.run_pr_monitor(config, cx);
    }

    /// [`Self::start_pr_monitor`], leaving what waits in the socket for the
    /// worktree's agent.
    fn run_pr_monitor(&mut self, config: PrMonitorConfig, cx: &mut Context<Self>) {
        let worktree = config.worktree_path.clone();
        self.pr_monitor.poll_tasks.remove(&worktree);
        self.pr_monitor.polling.remove(&worktree);
        self.pr_monitor.errors.remove(&worktree);
        let generation = self.pr_monitor.bump_gen(&worktree);
        self.pr_monitor.store.start_monitor(config);

        if self.pr_monitor.socket.is_some() {
            self.pr_monitor.busy.remove(&worktree);
            self.spawn_pr_monitor_poll_loop(worktree, generation, cx);
            cx.notify();
            return;
        }

        self.pr_monitor.busy.insert(worktree.clone());
        self.pr_monitor.pending_socket_starts.push((worktree, generation));
        if self.pr_monitor.socket_starting {
            cx.notify();
            return;
        }

        self.pr_monitor.socket_starting = true;
        let socket_path = self.paths.pr_channel_socket();
        let prev_socket = self.pr_monitor.stopping_socket.take();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (tx, mut rx) = mpsc::unbounded::<IncomingDraft>();
            let started = cx
                .background_executor()
                .spawn(async move {
                    if let Some(old) = prev_socket {
                        old.wait_stopped();
                    }
                    PrSocketServer::start(socket_path, move |ws, draft| {
                        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
                        if tx.unbounded_send((ws, draft, ack_tx)).is_err() {
                            return false;
                        }
                        ack_rx.recv_timeout(DRAFT_ACK_TIMEOUT).unwrap_or(false)
                    })
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                core.pr_monitor.socket_starting = false;
                let pending = std::mem::take(&mut core.pr_monitor.pending_socket_starts);

                match started {
                    Ok(server) => {
                        let server = Arc::new(server);
                        if core.pr_monitor.store.is_empty() {
                            server.stop();
                            core.pr_monitor.stopping_socket = Some(server);
                            for (wt, _) in pending {
                                core.pr_monitor.busy.remove(&wt);
                            }
                            cx.notify();
                            return;
                        }
                        core.pr_monitor.socket = Some(server);
                        let rx_task = cx.spawn(async move |this, cx| {
                            while let Some((ws, draft, ack_tx)) = rx.next().await {
                                let res = this.update(cx, |core, cx| {
                                    core.receive_pr_monitor_draft(ws, draft, cx)
                                });
                                match res {
                                    Ok(accepted) => {
                                        let _ = ack_tx.send(accepted);
                                    }
                                    Err(_) => {
                                        let _ = ack_tx.send(false);
                                        break;
                                    }
                                }
                            }
                        });
                        core.pr_monitor.draft_rx_task = Some(rx_task);

                        for (wt, g) in pending {
                            core.pr_monitor.busy.remove(&wt);
                            if core.pr_monitor.generation.get(&wt) == Some(&g)
                                && core.pr_monitor.store.is_monitoring(&wt)
                            {
                                core.spawn_pr_monitor_poll_loop(wt, g, cx);
                            }
                        }
                    }
                    Err(err) => {
                        let msg = format!("Could not start PR channel socket: {err}");
                        for (wt, g) in pending {
                            core.pr_monitor.busy.remove(&wt);
                            if core.pr_monitor.generation.get(&wt) == Some(&g) {
                                core.pr_monitor.store.stop_monitor(&wt);
                                core.pr_monitor.errors.insert(wt, msg.clone());
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Go on with a monitor that [`Self::pause_pr_monitor`] ended, with what it
    /// had seen and its drafts.
    pub(super) fn resume_pr_monitor(&mut self, paused: PausedMonitor, cx: &mut Context<Self>) {
        self.run_pr_monitor(paused.config().clone(), cx);
        self.pr_monitor.store.resume_monitor(paused);
    }

    /// Stop monitoring `worktree_path`, which may yet be kept. Comments that its
    /// agent has not had count as seen, so they are still sent to the socket and
    /// go on waiting there until [`Self::stop_pr_monitor`].
    pub(super) fn pause_pr_monitor(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        self.pr_monitor.bump_gen(worktree_path);
        self.pr_monitor.poll_tasks.remove(worktree_path);
        self.pr_monitor.polling.remove(worktree_path);
        self.pr_monitor.busy.remove(worktree_path);
        self.pr_monitor.errors.remove(worktree_path);
        if self.pr_monitor.store.stop_monitor(worktree_path) {
            cx.notify();
        }
    }

    /// Stop monitoring `worktree_path`, clear its drafts, and stop
    /// `pr-channel.sock` if no monitored worktrees remain. Never acquires locks
    /// or performs blocking I/O on the main thread.
    pub(super) fn stop_pr_monitor(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        self.pause_pr_monitor(worktree_path, cx);
        self.pr_monitor.drop_unsent(worktree_path);

        let paused = self.set_aside.values().any(|aside| aside.pr_monitor.is_some());
        if self.pr_monitor.store.is_empty() && !paused {
            if let Some(socket) = self.pr_monitor.socket.take() {
                socket.stop();
                self.pr_monitor.stopping_socket = Some(socket);
            }
            self.pr_monitor.draft_rx_task = None;
        } else if let Some(socket) = self.pr_monitor.socket.clone() {
            let wt = worktree_path.to_owned();
            cx.background_executor()
                .spawn(async move {
                    socket.clear_workspace(&wt);
                })
                .detach();
        }
    }

    /// Trigger an immediate poll for `worktree_path` (e.g. "Check now").
    pub(super) fn poll_pr_monitor_now(&mut self, worktree_path: &str, cx: &mut Context<Self>) {
        let Some(&generation) = self.pr_monitor.generation.get(worktree_path) else {
            return;
        };
        self.poll_pr_monitor_once(worktree_path.to_owned(), generation, cx);
    }

    /// Record a draft submitted by a `tempest-pr` channel server over `pr-channel.sock`.
    /// Returns `true` if an active monitor accepted the draft.
    pub(super) fn receive_pr_monitor_draft(
        &mut self,
        workspace_key: String,
        body: DraftPostBody,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pr_monitor.store.receive_draft(&workspace_key, body, iso8601(now_ms())).is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Approve and POST a draft reply to GitHub off the main thread.
    pub(super) fn approve_pr_monitor_draft(&mut self, draft_id: String, cx: &mut Context<Self>) {
        if self.pr_monitor.approving.contains(&draft_id) {
            return;
        }
        let target = match self.pr_monitor.store.begin_approve_draft(&draft_id) {
            Ok(target) => target,
            Err(_) => {
                cx.notify();
                return;
            }
        };
        let tools = self.pr_tools();
        self.pr_monitor.approving.insert(draft_id.clone());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let posted = cx
                .background_executor()
                .spawn(async move {
                    post_reply_to_github(
                        &tools,
                        &target.owner,
                        &target.repo,
                        target.pr_number,
                        target.comment_id,
                        &target.reply_text,
                    )
                })
                .await;

            let _ = this.update(cx, |core, cx| {
                core.pr_monitor.approving.remove(&draft_id);
                core.finish_pr_monitor_draft(&draft_id, posted);
                cx.notify();
            });
        })
        .detach();
    }

    /// Note how posting a reply ended, also while the worktree it is for is
    /// being archived and may yet be kept.
    pub(super) fn finish_pr_monitor_draft(&mut self, draft_id: &str, posted: Result<(), String>) {
        for aside in self.set_aside.values_mut() {
            if let Some(paused) = &mut aside.pr_monitor
                && paused.finish_approve_draft(draft_id, &posted)
            {
                return;
            }
        }
        self.pr_monitor.store.finish_approve_draft(draft_id, posted);
    }

    /// Edit a draft's reply text in place.
    pub(super) fn update_pr_monitor_draft_text(
        &mut self,
        draft_id: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if self.pr_monitor.store.update_draft_text(&draft_id, text).is_some() {
            cx.notify();
        }
    }

    /// Dismiss a draft reply (removes it from the list).
    pub(super) fn dismiss_pr_monitor_draft(
        &mut self,
        draft_id: String,
        _abandon: bool,
        cx: &mut Context<Self>,
    ) {
        if self.pr_monitor.store.dismiss_draft(&draft_id).is_some() {
            cx.notify();
        }
    }

    /// Stop all PR monitors and close `pr-channel.sock` on app quit without
    /// acquiring locks or blocking the main thread.
    pub(super) fn shutdown_pr_monitors(&mut self) {
        self.pr_monitor.poll_tasks.clear();
        self.pr_monitor.polling.clear();
        self.pr_monitor.busy.clear();
        self.pr_monitor.pending_socket_starts.clear();
        self.pr_monitor.draft_rx_task = None;
        self.pr_monitor.store.shutdown();
        if let Some(socket) = self.pr_monitor.socket.take() {
            socket.stop();
        }
        if let Some(socket) = self.pr_monitor.stopping_socket.take() {
            socket.stop();
        }
    }

    /// Build the read-only monitor snapshot for PR Review's Summary view.
    pub(super) fn pr_monitor_context_for(
        &self,
        worktree_path: &str,
        pr_number: u64,
    ) -> crate::pr_review_view::PrMonitorContext {
        let config = self.pr_monitor.store.get_monitor_config(worktree_path);
        let monitoring = config.is_some_and(|c| c.pr_number == pr_number);
        let (drafts, last_poll) = if monitoring {
            (
                self.pr_monitor.store.get_drafts(worktree_path),
                self.pr_monitor.store.get_last_poll(worktree_path).map(str::to_owned),
            )
        } else {
            (Vec::new(), None)
        };
        crate::pr_review_view::PrMonitorContext {
            worktree_path: worktree_path.to_owned(),
            monitoring,
            last_poll,
            drafts,
            busy: self.pr_monitor.busy.contains(worktree_path),
            error: self.pr_monitor.errors.get(worktree_path).cloned(),
            approving_draft_ids: self.pr_monitor.approving.clone(),
        }
    }

    fn spawn_pr_monitor_poll_loop(
        &mut self,
        worktree: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let wt = worktree.clone();
        let task = cx.spawn(async move |this, cx| {
            loop {
                let active = this
                    .update(cx, |core, cx| {
                        if core.pr_monitor.generation.get(&wt) != Some(&generation)
                            || !core.pr_monitor.store.is_monitoring(&wt)
                        {
                            return false;
                        }
                        core.poll_pr_monitor_once(wt.clone(), generation, cx);
                        true
                    })
                    .unwrap_or(false);
                if !active {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS))
                    .await;
            }
        });
        self.pr_monitor.poll_tasks.insert(worktree, task);
    }

    fn poll_pr_monitor_once(
        &mut self,
        worktree: String,
        expected_gen: u64,
        cx: &mut Context<Self>,
    ) {
        if self.pr_monitor.generation.get(&worktree) != Some(&expected_gen) {
            return;
        }
        if self.pr_monitor.polling.get(&worktree) == Some(&expected_gen) {
            return;
        }
        let Some(config) = self.pr_monitor.store.get_monitor_config(&worktree).cloned() else {
            return;
        };
        let known_user = self.pr_monitor.store.current_user(&worktree).map(str::to_owned);
        let tools = self.pr_tools();
        self.pr_monitor.polling.insert(worktree.clone(), expected_gen);

        cx.spawn(async move |this, cx| {
            let cfg_for_poll = config.clone();
            let fetched =
                cx.background_executor()
                    .spawn(async move {
                        fetch_poll_snapshot(&tools, &cfg_for_poll, known_user.as_deref())
                    })
                    .await;

            let push_job = this
                .update(cx, |core, cx| {
                    // Check generation BEFORE clearing the polling guard so a stale
                    // poll from an earlier monitor activation cannot clear a newer
                    // activation's active poll guard.
                    if core.pr_monitor.generation.get(&worktree) != Some(&expected_gen) {
                        return None;
                    }
                    if core.pr_monitor.polling.get(&worktree) == Some(&expected_gen) {
                        core.pr_monitor.polling.remove(&worktree);
                    }
                    let now = iso8601(now_ms());
                    let job = match fetched {
                        Ok(snapshot) => {
                            let new_comments = core.pr_monitor.store.apply_poll_snapshot(
                                &worktree,
                                config.pr_number,
                                snapshot,
                                now,
                            );
                            if !new_comments.is_empty()
                                && let Some(socket) = core.pr_monitor.socket.clone()
                            {
                                let payloads: Vec<String> =
                                    new_comments.iter().map(new_comment_event_json).collect();
                                let stopped = core.pr_monitor.stopped.entry(worktree.clone());
                                let stopped = stopped.or_default().clone();
                                Some((socket, worktree.clone(), payloads, stopped))
                            } else {
                                None
                            }
                        }
                        Err(err) => {
                            core.pr_monitor.store.mark_poll_complete(
                                &worktree,
                                config.pr_number,
                                now,
                            );
                            eprintln!("[pr-monitor] poll failed for {worktree}: {err}");
                            None
                        }
                    };
                    cx.notify();
                    job
                })
                .ok()
                .flatten();

            if let Some((socket, ws, payloads, stopped)) = push_job {
                cx.background_executor()
                    .spawn(async move {
                        for payload in payloads {
                            socket.send_event_if(&ws, "new_comment", &payload, || {
                                !stopped.load(Ordering::Acquire)
                            });
                        }
                    })
                    .await;
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use tempest_core::pr::channel::post_draft;
    use tempest_core::pr::monitor::{DraftPostBody, DraftStatus, PrMonitorConfig};
    use tempest_core::pr::review::{Detail, DetailState, Local, Mergeable};
    use tempest_core::pr::socket_server::percent_encode_segment;

    use super::super::core::AppCore;
    use super::super::test_support::{Scratch, app_on_repo, eventually};

    #[gpui_kit::test]
    fn a_reply_that_could_not_be_posted_while_its_worktree_was_archived_can_be_sent_again(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let path = scratch.worktree.clone();
        core.update(cx, |core, cx| {
            let store = &mut core.pr_monitor.store;
            store.start_monitor(PrMonitorConfig {
                worktree_path: path.clone(),
                pr_number: 42,
                pr_url: "https://github.com/owner/repo/pull/42".into(),
                owner: "owner".into(),
                repo: "repo".into(),
            });
            let body = DraftPostBody {
                node_id: "PRRC_501".into(),
                reply_text: "Done".into(),
                has_code_change: false,
                commit_description: None,
                commit_ref: None,
            };
            let at = "2026-04-01T10:06:30Z".to_owned();
            let (_, draft, _) = store.receive_draft(&path, body, at).unwrap();
            core.set_worktree_aside(&path, cx);
            core.finish_pr_monitor_draft(&draft.id, Err("no network".into()));
            core.put_worktree_back(&path, cx);
            let drafts = core.pr_monitor.store.get_drafts(&path);
            assert_eq!(drafts.len(), 1);
            assert_eq!(drafts[0].status, DraftStatus::Failed);
            assert_eq!(drafts[0].failure_message.as_deref(), Some("no network"));
        });
    }

    /// A monitor whose poll has just found the comment PRRC_501, with the task
    /// that sends it to the socket still to run. Another worktree is monitored
    /// too, so stopping this one leaves the socket open.
    fn monitor_about_to_send(
        cx: &mut TestAppContext,
    ) -> (Scratch, Entity<AppCore>, &mut VisualTestContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let gh = scratch.config.join("fake-gh");
        let script = r#"#!/bin/sh
case "$*" in
  "api user --jq .login") echo me ;;
  "api repos/owner/repo/pulls/42/comments --paginate")
    echo '[{"id":501,"node_id":"PRRC_501","user":{"login":"reviewer"},"body":"Please add a test","path":"src/lib.rs","line":99,"created_at":"2026-04-01T10:00:00Z","html_url":"https://github.com/owner/repo/pull/42#discussion_r501"}]' ;;
  "api graphql "*) echo '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}' ;;
  *) echo '[]' ;;
esac
"#;
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = |worktree: &str, pr_number| PrMonitorConfig {
            worktree_path: worktree.into(),
            pr_number,
            pr_url: format!("https://github.com/owner/repo/pull/{pr_number}"),
            owner: "owner".into(),
            repo: "repo".into(),
        };
        let core = view.read_with(cx, |app, _| app.core.clone());
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.pr_monitor.store.start_monitor(config("/another/worktree", 7));
            core.start_pr_monitor(config(&scratch.worktree, 42), cx);
        });
        while core.read_with(cx, |core, _| {
            core.pr_monitor.store.get_last_poll(&scratch.worktree).is_none()
        }) {
            assert!(cx.executor().tick(), "the poll never ends");
        }
        (scratch, core, cx)
    }

    /// The first event an agent that connects for `worktree` is sent.
    fn first_event_for_agent(core: &AppCore, worktree: &str) -> String {
        let mut stream = UnixStream::connect(core.paths.pr_channel_socket()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let encoded = percent_encode_segment(worktree);
        write!(stream, "GET /workspace/{encoded}/events HTTP/1.1\r\n\r\n").unwrap();
        let mut lines = BufReader::new(stream).lines().map(|line| line.unwrap());
        lines.find(|line| line.starts_with("data: ")).expect("an event")
    }

    #[gpui_kit::test]
    fn a_comment_about_to_be_sent_when_its_monitor_is_stopped_is_dropped(cx: &mut TestAppContext) {
        let (scratch, core, cx) = monitor_about_to_send(cx);
        let socket = core.update(cx, |core, cx| {
            core.stop_pr_monitor(&scratch.worktree, cx);
            core.pr_monitor.socket.clone().expect("the other worktree is still monitored")
        });
        // Stopping has the worktree cleared in the background, which may come
        // before the comment is sent. Here it always does.
        socket.clear_workspace(&scratch.worktree);
        cx.run_until_parked();

        socket.send_event(&scratch.worktree, "new_comment", "sent since");
        core.read_with(cx, |core, _| {
            assert_eq!(first_event_for_agent(core, &scratch.worktree), "data: sent since");
        });
    }

    #[gpui_kit::test]
    fn a_comment_about_to_be_sent_when_its_worktree_is_archived_waits_in_case_it_is_kept(
        cx: &mut TestAppContext,
    ) {
        let (scratch, core, cx) = monitor_about_to_send(cx);
        // It counts as seen, so no later poll finds it again.
        core.update(cx, |core, cx| core.set_worktree_aside(&scratch.worktree, cx));
        cx.run_until_parked();
        core.update(cx, |core, cx| core.put_worktree_back(&scratch.worktree, cx));
        cx.run_until_parked();

        core.read_with(cx, |core, _| {
            let event = first_event_for_agent(core, &scratch.worktree);
            assert!(event.contains("PRRC_501"), "{event}");
        });
    }

    fn make_own_pr_detail(worktree: String) -> Detail {
        Detail {
            owner: "owner".into(),
            repo: "repo".into(),
            number: 42,
            title: "Port PR monitor".into(),
            body: "Implements review-reply monitoring.".into(),
            state: DetailState::Open,
            author: "me".into(),
            viewer_login: Some("me".into()),
            url: "https://github.com/owner/repo/pull/42".into(),
            head_ref_name: "pr-monitor".into(),
            head_ref_oid: "1111111111111111111111111111111111111111".into(),
            base_ref_name: "main".into(),
            is_cross_repository: false,
            head_owner: String::new(),
            head_repo: None,
            created_at: "2026-04-01T10:00:00Z".into(),
            updated_at: "2026-04-01T10:00:00Z".into(),
            additions: 10,
            deletions: 2,
            changed_files: 1,
            mergeable: Mergeable::Mergeable,
            review_decision: None,
            reviewers: Vec::new(),
            checks: Vec::new(),
            labels: Vec::new(),
            local: Some(Local {
                repo_id: "r1".into(),
                repo_name: "repo".into(),
                worktree_path: Some(worktree),
                up_to_date: Some(true),
            }),
        }
    }

    #[gpui_kit::test]
    fn pr_monitor_polls_streams_sse_receives_edits_approves_and_dismisses_drafts(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let gh = scratch.config.join("fake-gh");
        let reply_file = scratch.config.join("posted-reply.json");
        let gh_script = format!(
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "api repos/owner/repo/pulls/42/comments --paginate")
    cat <<'JSON'
[
  {{"id":501,"node_id":"PRRC_501","user":{{"login":"reviewer"}},"body":"Please add a test","path":"src/lib.rs","line":99,"created_at":"2026-04-01T10:00:00Z","html_url":"https://github.com/owner/repo/pull/42#discussion_r501"}},
  {{"id":502,"node_id":"PRRC_502","user":{{"login":"reviewer"}},"body":"Typo in doc","path":"README.md","line":4,"created_at":"2026-04-01T10:01:00Z","html_url":"https://github.com/owner/repo/pull/42#discussion_r502"}}
]
JSON
    ;;
  "api graphql "*)
    printf '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[]}}}}}}}}}}\n'
    ;;
  "api repos/owner/repo/pulls/42/comments/501/replies --method POST --input -")
    cat > '{}'
    printf '{{"id":900}}\n'
    ;;
  *)
    printf '[]\n'
    ;;
esac
"#,
            reply_file.display()
        );
        std::fs::write(&gh, gh_script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let core = view.read_with(cx, |app, _| app.core.clone());
        let detail = make_own_pr_detail(worktree.clone());

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            });
            app.set_pr_review_open(true, window, cx);
            app.sync_pr_review(window, cx);
        });
        let review = view.read_with(cx, |app, _| app.pr_review.clone().expect("review"));
        review.update(cx, |r, cx| r.inject_detail_for_test(detail.clone(), cx));
        cx.run_until_parked();

        // The monitor toggle card renders on the Summary page for our own checked-out PR.
        assert!(cx.debug_bounds("pr-monitor-section").is_some());

        let monitor_cfg = PrMonitorConfig {
            worktree_path: worktree.clone(),
            pr_number: 42,
            pr_url: detail.url.clone(),
            owner: "owner".into(),
            repo: "repo".into(),
        };

        // Start monitoring the PR.
        core.update(cx, |core, cx| {
            core.start_pr_monitor(monitor_cfg.clone(), cx);
        });

        eventually(cx, "pr-channel socket bound and initial poll completed", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_monitor.socket.is_some()
                    && c.pr_monitor.store.get_last_poll(&worktree).is_some()
            })
        });

        // Rapid stop + immediate restart must sequence teardown and rebind cleanly (no AddrInUse).
        core.update(cx, |core, cx| {
            core.stop_pr_monitor(&worktree, cx);
            core.start_pr_monitor(monitor_cfg.clone(), cx);
        });
        eventually(cx, "restarted monitor rebound socket and polled cleanly", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_monitor.socket.is_some()
                    && !c.pr_monitor.errors.contains_key(&worktree)
                    && c.pr_monitor.store.get_last_poll(&worktree).is_some()
            })
        });

        let sock_path = core.read_with(cx, |c, _| c.paths.pr_channel_socket());
        assert!(sock_path.exists());

        // Connect an SSE client AFTER the initial poll -> queued comments are replayed immediately!
        let encoded = percent_encode_segment(&worktree);
        let connect = || {
            let mut sse = UnixStream::connect(&sock_path).unwrap();
            sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(
                sse,
                "GET /workspace/{encoded}/events HTTP/1.1\r\nAccept: text/event-stream\r\n\r\n"
            )
            .unwrap();
            sse.flush().unwrap();
            let mut reader = BufReader::new(sse);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            // Read the first replayed SSE comment.
            let mut ev = String::new();
            let mut data = String::new();
            let mut blank = String::new();
            reader.read_line(&mut ev).unwrap();
            reader.read_line(&mut data).unwrap();
            reader.read_line(&mut blank).unwrap();
            (reader, ev, data)
        };
        let (reader, ev, data) = connect();
        assert_eq!(ev, "event: new_comment\n");
        assert!(data.contains("PRRC_501"), "expected replayed comment: {data}");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !core.read_with(cx, |c, _| {
            c.pr_monitor.socket.as_ref().is_some_and(|s| s.has_clients(&worktree))
        }) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(core.read_with(cx, |c, _| {
            c.pr_monitor.socket.as_ref().is_some_and(|s| s.has_clients(&worktree))
        }));

        // Submit two drafts via the Unix socket, just like `tempest pr-channel` does.
        // Run `post_draft` on a background thread while the GPUI executor pumps `draft_rx_task`
        // so every synchronous draft acknowledgement round-trip (including the rejected
        // unmonitored workspace) completes without waiting for `DRAFT_ACK_TIMEOUT`.
        let sock_for_post = sock_path.clone();
        let wt_for_post = worktree.clone();
        let post_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let post_done_bg = post_done.clone();
        let post_handle = std::thread::spawn(move || {
            post_draft(
                &sock_for_post,
                &wt_for_post,
                &DraftPostBody {
                    node_id: "PRRC_501".into(),
                    reply_text: "Initial draft".into(),
                    has_code_change: true,
                    commit_description: Some("Add test coverage".into()),
                    commit_ref: Some("abc1234".into()),
                },
            )
            .unwrap();
            post_draft(
                &sock_for_post,
                &wt_for_post,
                &DraftPostBody {
                    node_id: "PRRC_502".into(),
                    reply_text: "Will fix typo".into(),
                    has_code_change: false,
                    commit_description: None,
                    commit_ref: None,
                },
            )
            .unwrap();
            // A draft for an unmonitored workspace is rejected (non-200) instead of silently dropped.
            assert!(
                post_draft(
                    &sock_for_post,
                    "/unmonitored/worktree",
                    &DraftPostBody {
                        node_id: "PRRC_999".into(),
                        reply_text: "Nope".into(),
                        has_code_change: false,
                        commit_description: None,
                        commit_ref: None,
                    },
                )
                .is_err()
            );
            post_done_bg.store(true, std::sync::atomic::Ordering::Release);
        });

        eventually(cx, "both drafts received by AppCore and unmonitored draft rejected", |cx| {
            post_done.load(std::sync::atomic::Ordering::Acquire)
                && core.read_with(cx, |c, _| c.pr_monitor.store.get_drafts(&worktree).len() == 2)
        });
        post_handle.join().unwrap();
        cx.run_until_parked();
        assert!(cx.debug_bounds("pr-draft-card-0").is_some());
        assert!(cx.debug_bounds("pr-draft-card-1").is_some());

        let drafts = core.read_with(cx, |c, _| c.pr_monitor.store.get_drafts(&worktree));
        let d1_id = drafts.iter().find(|d| d.node_id == "PRRC_501").unwrap().id.clone();
        let d2_id = drafts.iter().find(|d| d.node_id == "PRRC_502").unwrap().id.clone();

        // Edit d1's reply text and approve it -> posts updated text via `gh` and marks Sent.
        core.update(cx, |c, cx| {
            c.update_pr_monitor_draft_text(d1_id.clone(), "Added full unit tests.".into(), cx);
            c.approve_pr_monitor_draft(d1_id.clone(), cx);
        });
        eventually(cx, "approved draft posted to GitHub", |cx| {
            core.read_with(cx, |c, _| {
                c.pr_monitor
                    .store
                    .get_draft_by_id(&d1_id)
                    .is_some_and(|d| d.status == DraftStatus::Sent)
            })
        });
        let posted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_file).unwrap()).unwrap();
        assert_eq!(posted["body"], "Added full unit tests.");

        // Dismiss d2 -> removed from store.
        core.update(cx, |c, cx| c.dismiss_pr_monitor_draft(d2_id.clone(), false, cx));
        cx.run_until_parked();
        assert_eq!(core.read_with(cx, |c, _| c.pr_monitor.store.get_drafts(&worktree).len()), 1);

        // Archiving the worktree stops the monitor. If it is kept after all, the
        // monitor goes on, and the draft that was not sent is still there. So is
        // a comment that came while no agent was connected.
        // Closed for every copy of it: a program another test is starting just
        // now has one for a moment, and would pass for the agent.
        reader.get_ref().shutdown(std::net::Shutdown::Both).unwrap();
        drop(reader);
        core.read_with(cx, |c, _| {
            let socket = c.pr_monitor.socket.as_ref().unwrap();
            socket.send_event(&worktree, "new_comment", "PRRC_503");
        });
        core.update(cx, |c, cx| c.set_worktree_aside(&worktree, cx));
        cx.run_until_parked();
        core.read_with(cx, |c, _| {
            assert!(c.pr_monitor.store.is_empty());
            assert!(c.pr_monitor.store.get_drafts(&worktree).is_empty());
        });
        core.update(cx, |c, cx| c.put_worktree_back(&worktree, cx));
        eventually(cx, "the monitor goes on", |cx| {
            core.read_with(cx, |c, _| c.pr_monitor.socket.is_some() && c.pr_monitor.busy.is_empty())
        });
        core.read_with(cx, |c, _| {
            assert!(c.pr_monitor.store.is_monitoring(&worktree));
            assert!(c.pr_monitor.store.get_last_poll(&worktree).is_some());
            let drafts = c.pr_monitor.store.get_drafts(&worktree);
            assert_eq!(drafts.iter().map(|draft| &draft.id).collect::<Vec<_>>(), [&d1_id]);
        });
        let (_reader, _, data) = connect();
        assert!(data.contains("PRRC_503"), "expected the comment that waited: {data}");

        // Forgetting the worktree stops the monitor and closes the socket cleanly.
        core.update(cx, |c, cx| c.forget_worktree(&worktree, cx));
        cx.run_until_parked();
        assert!(core.read_with(cx, |c, _| c.pr_monitor.store.is_empty()));
        assert!(core.read_with(cx, |c, _| c.pr_monitor.socket.is_none()));
    }
}
