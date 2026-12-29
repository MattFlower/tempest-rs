//! This Mac's ssh-agent, forwarded to the SSH hosts the user has allowed
//! it for (Settings → SSH Hosts, "Forward SSH agent"), so git there can use
//! the keys here: cloning a repository for a new worktree, fetching, and
//! pushing from the Git view or from a terminal or agent there.
//!
//! One forwarding session per host (`tempest_core::port_forward::agent`),
//! running while the host is connected and the user allows it, started
//! again when it ends, and stopped when the user turns it off, the host
//! goes, or herdr-core cannot say which hosts are connected. All of it runs
//! off the main thread; the main thread only keeps the state below.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::Context;
use parking_lot::Mutex;
use tempest_core::port_forward::agent::{self, AgentTunnel, build_agent_forward_args};
use tempest_hc::Machine;
use tempest_term::hosted::SessionHost;

use super::core::AppCore;
use crate::host_fs;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const HOME_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);

/// Where one host's forward stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AgentForwardStatus {
    Starting,
    Active,
    /// It could not start, or it ended; it is tried again after a while.
    Failed(String),
}

#[derive(Debug)]
pub(super) struct AgentForwardEntry {
    pub(super) status: AgentForwardStatus,
    /// The SSH target and the socket there it was started for.
    target: String,
    socket: String,
    /// Tells a start that finished from one that was given up on.
    generation: u64,
    /// Set when this entry is given up on: a start still under way then
    /// runs no `ssh`, or ends the one it ran, and publishes nothing.
    cancel: Arc<AtomicBool>,
    failures: u32,
    retry_at: Option<Instant>,
    /// A check on the running `ssh` is under way.
    checking: bool,
}

impl Drop for AgentForwardEntry {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// The running `ssh` processes, by machine, with the generation each was
/// started as. A start puts its tunnel here only while holding the lock
/// and seeing its entry not cancelled, so a stop that takes the lock after
/// cancelling always finds what there is to stop.
pub(super) type AgentTunnels = Arc<Mutex<HashMap<String, (u64, AgentTunnel)>>>;

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(5u64.saturating_mul(1 << failures.min(6))).min(MAX_RETRY_DELAY)
}

/// Where programs on `machine` will reach the forwarded agent: asks the
/// host for its `$HOME`. Blocks: run it off the main thread.
pub(super) fn resolve_agent_socket(
    host: &SessionHost,
    machine: &str,
    client_id: &str,
) -> Result<String, String> {
    let name = agent::socket_name(client_id, machine)
        .ok_or("This installation's id cannot name a socket")?;
    let out = host
        .client()
        .exec(Some(machine), "printf %s \"$HOME\"", None, HOME_TIMEOUT)
        .map_err(|error| host_fs::hc_error(machine, error))?;
    if !out.succeeded() {
        return Err(format!("Could not ask {machine} for its home folder"));
    }
    if host.client().known_windows(machine).is_some() {
        return Err(format!("{machine} runs Windows, where ssh-agent cannot be forwarded to"));
    }
    agent::socket_path(&String::from_utf8_lossy(&out.stdout), &name)
}

impl AppCore {
    /// Whether this Mac's ssh-agent may be forwarded to `machine`: the user
    /// allowed it for the machine's exact current SSH target.
    pub(super) fn forward_agent_allowed(&self, machine: &str) -> bool {
        let Some(target) = self.machine_target(machine) else {
            return false;
        };
        self.host_folders.forward_agent_for(machine, target)
    }

    /// Bring every host's forward to what it should be: running where the
    /// user allows it and herdr-core has just said the host is connected,
    /// stopped everywhere else; and the socket programs there are given,
    /// set where it is allowed and cleared everywhere else. Called on every
    /// look at herdr-core's machines (every three seconds), when its
    /// connection is found to have ended, and when the setting changes.
    pub(super) fn supervise_agent_forwards(&mut self, cx: &mut Context<Self>) {
        // Allowed at the machine's current target, connected or not: its
        // terminals are given the socket's path, which stays the same.
        let allowed: HashMap<String, String> = self
            .machines
            .iter()
            .filter(|machine| !machine.via)
            .filter_map(|machine| {
                let socket =
                    self.host_folders.forward_agent_socket_for(&machine.name, &machine.target)?;
                Some((machine.name.clone(), socket.to_owned()))
            })
            .collect();
        for machine in host_fs::agent_socket_machines() {
            if !allowed.contains_key(&machine) {
                host_fs::set_agent_socket(&machine, None);
            }
        }
        for (machine, socket) in &allowed {
            if host_fs::agent_socket(machine).as_ref() != Some(socket) {
                host_fs::set_agent_socket(machine, Some(socket.clone()));
            }
        }

        // Running only on what herdr-core has just said is connected: when
        // it cannot be asked, none is.
        let wanted: HashMap<String, (String, String)> = if self.machines_verified {
            self.machines
                .iter()
                .filter(|machine| machine.is_connected())
                .filter_map(|machine| {
                    let socket = allowed.get(&machine.name)?;
                    Some((machine.name.clone(), (machine.target.clone(), socket.clone())))
                })
                .collect()
        } else {
            HashMap::new()
        };

        let gone: Vec<String> = self
            .agent_forwards
            .iter()
            .filter(|(machine, entry)| {
                wanted.get(*machine) != Some(&(entry.target.clone(), entry.socket.clone()))
            })
            .map(|(machine, _)| machine.clone())
            .collect();
        for machine in gone {
            if let Some(entry) = self.agent_forwards.remove(&machine) {
                let generation = entry.generation;
                drop(entry); // cancels a start still under way
                self.stop_agent_tunnel_of(&machine, generation, cx);
            }
            cx.notify();
        }

        let now = Instant::now();
        for (machine, (target, socket)) in wanted {
            match self.agent_forwards.get_mut(&machine) {
                None => self.start_agent_forward(&machine, &target, &socket, cx),
                Some(entry) => match &entry.status {
                    AgentForwardStatus::Starting => {}
                    AgentForwardStatus::Failed(_) => {
                        if entry.retry_at.is_some_and(|at| at <= now) {
                            self.start_agent_forward(&machine, &target, &socket, cx);
                        }
                    }
                    AgentForwardStatus::Active => {
                        if !entry.checking {
                            entry.checking = true;
                            let generation = entry.generation;
                            self.check_agent_tunnel(&machine, generation, cx);
                        }
                    }
                },
            }
        }
    }

    fn start_agent_forward(
        &mut self,
        machine: &str,
        target: &str,
        socket: &str,
        cx: &mut Context<Self>,
    ) {
        let generation = self.agent_forward_generation.wrapping_add(1);
        self.agent_forward_generation = generation;
        let failures = self.agent_forwards.get(machine).map_or(0, |entry| entry.failures);
        let cancel = Arc::new(AtomicBool::new(false));
        // Replacing an entry drops (and so cancels) the one before.
        self.agent_forwards.insert(
            machine.to_owned(),
            AgentForwardEntry {
                status: AgentForwardStatus::Starting,
                target: target.to_owned(),
                socket: socket.to_owned(),
                generation,
                cancel: cancel.clone(),
                failures,
                retry_at: None,
                checking: false,
            },
        );
        cx.notify();
        let tracker = self.port_forward_tracker.clone();
        let tunnels = self.agent_tunnels.clone();
        let ssh_binary = self.agent_forward_ssh.clone();
        let local = self.agent_forward_local.clone();
        let (machine, target, socket) = (machine.to_owned(), target.to_owned(), socket.to_owned());
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn({
                    let machine = machine.clone();
                    async move {
                        let local = match local {
                            Some(local) => local,
                            None => agent::local_agent_socket()?,
                        };
                        let args =
                            build_agent_forward_args(&machine, &target, &socket, &local, &[])?;
                        let tunnel = AgentTunnel::start(
                            &machine,
                            &ssh_binary,
                            &args,
                            STARTUP_TIMEOUT,
                            cancel.clone(),
                            Some(tracker),
                        )?;
                        let mut running = tunnels.lock();
                        if cancel.load(Ordering::Acquire) {
                            drop(running);
                            drop(tunnel);
                            return Err("The forward was stopped".to_owned());
                        }
                        running.insert(machine, (generation, tunnel));
                        Ok::<(), String>(())
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(entry) =
                    this.agent_forwards.get_mut(&machine).filter(|e| e.generation == generation)
                else {
                    // Given up on while it started: it has stopped itself.
                    return;
                };
                match started {
                    Ok(()) => entry.status = AgentForwardStatus::Active,
                    Err(error) => {
                        eprintln!("tempest: could not forward the ssh-agent to {machine}: {error}");
                        entry.status = AgentForwardStatus::Failed(error);
                        entry.retry_at = Some(Instant::now() + retry_delay(entry.failures));
                        entry.failures = entry.failures.saturating_add(1);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// See whether the `ssh` of a running forward has ended.
    fn check_agent_tunnel(&mut self, machine: &str, generation: u64, cx: &mut Context<Self>) {
        let tunnels = self.agent_tunnels.clone();
        let machine = machine.to_owned();
        cx.spawn(async move |this, cx| {
            let ended = cx
                .background_executor()
                .spawn({
                    let machine = machine.clone();
                    async move {
                        let mut tunnels = tunnels.lock();
                        match tunnels.get_mut(&machine) {
                            Some((started, tunnel)) if *started == generation => {
                                let why = tunnel.exited()?;
                                tunnels.remove(&machine);
                                Some(why)
                            }
                            _ => Some("The forward is no longer running".to_owned()),
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(entry) = this.agent_forwards.get_mut(&machine) else {
                    return;
                };
                if entry.generation != generation {
                    return;
                }
                entry.checking = false;
                match ended {
                    // Still running: it has held, so a later end starts afresh.
                    None => entry.failures = 0,
                    Some(why) => {
                        eprintln!("tempest: the ssh-agent forward to {machine} ended: {why}");
                        // Started again on the next look the first time, then
                        // after longer and longer waits if it keeps ending.
                        let now = Instant::now();
                        entry.retry_at = Some(if entry.failures == 0 {
                            now
                        } else {
                            now + retry_delay(entry.failures)
                        });
                        entry.status = AgentForwardStatus::Failed(why);
                        entry.failures = entry.failures.saturating_add(1);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// End the `ssh` started as `generation` for `machine`, if it runs: one
    /// started again since is left alone.
    fn stop_agent_tunnel_of(&mut self, machine: &str, generation: u64, cx: &mut Context<Self>) {
        let tunnels = self.agent_tunnels.clone();
        let machine = machine.to_owned();
        cx.background_executor()
            .spawn(async move {
                let mut tunnels = tunnels.lock();
                if tunnels.get(&machine).is_some_and(|(started, _)| *started == generation) {
                    let tunnel = tunnels.remove(&machine);
                    drop(tunnels);
                    drop(tunnel);
                }
            })
            .detach();
    }

    /// What Settings → SSH Hosts says about the forward to `machine`.
    pub(super) fn agent_forward_status(&self, machine: &str) -> Option<&AgentForwardStatus> {
        self.agent_forwards.get(machine).map(|entry| &entry.status)
    }

    /// Allow forwarding to `machine` at `target`, programs there reaching
    /// it at `socket`, and start it.
    pub(super) fn allow_agent_forward(
        &mut self,
        machine: &str,
        target: &str,
        socket: &str,
        cx: &mut Context<Self>,
    ) {
        self.host_folders.set_forward_agent_for(machine, Some((target, socket)));
        self.save_host_folders(cx);
        self.supervise_agent_forwards(cx);
        cx.notify();
    }

    /// Stop forwarding to `machine`, at once.
    pub(super) fn disallow_agent_forward(&mut self, machine: &str, cx: &mut Context<Self>) {
        self.host_folders.set_forward_agent_for(machine, None);
        host_fs::set_agent_socket(machine, None);
        self.save_host_folders(cx);
        self.supervise_agent_forwards(cx);
        cx.notify();
    }
}

/// What Settings → SSH Hosts says beside "Forward SSH agent". `verified` is
/// `AppCore::machines_verified`: without it no forward is started, whatever
/// `machine` was last said to be.
pub(super) fn settings_hint(
    machine: &Machine,
    allowed: bool,
    status: Option<&AgentForwardStatus>,
    verified: bool,
) -> String {
    match (allowed, status) {
        (false, _) if machine.via => {
            "Only for hosts reached with ssh, not through a command".into()
        }
        (false, _) => {
            "Off by default · lets git there use this Mac's SSH keys (clone, fetch, push)".into()
        }
        (true, Some(AgentForwardStatus::Active)) => {
            "Forwarding · git there can use this Mac's SSH keys".into()
        }
        (true, Some(AgentForwardStatus::Failed(why))) => format!("Not forwarding: {why}"),
        (true, _) if !machine.is_connected() => "Forwarded again when the host connects".into(),
        (true, None) if !verified => {
            "Not forwarding: waiting for herdr-core to say which hosts are connected".into()
        }
        (true, _) => "Starting…".into(),
    }
}

/// The `ssh` that forwards are started with.
pub(super) fn default_ssh() -> PathBuf {
    PathBuf::from("ssh")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Turned on, the forward is made: OpenSSH's agent forwarding (not a
    /// socket tunnel) with no port forwards, and the link on the host is
    /// made in a private directory; git there is given its path. When
    /// herdr-core cannot be asked which hosts are connected the forward
    /// stops, and what it said over a connection that has closed since does
    /// not start it; a start given up on leaves nothing running; turned off,
    /// git there is no longer given the path.
    #[gpui_kit::test]
    fn forwarding_the_agent_starts_ssh_and_gives_git_the_socket(cx: &mut gpui_kit::TestAppContext) {
        use super::super::host_repos::HcRunner;
        use super::super::test_support::{app_on_repo, core_that_hung_up, eventually};
        use crate::host_fs::test_support::ScratchHost;
        use tempest_core::host_worktrees::HostRunner as _;

        let Some(host) = ScratchHost::start_with_isolated_home("agentfwd") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().display().to_string();
        let (_scratch, view, cx) = app_on_repo(cx);

        // An `ssh` that runs the session's command here, with the far home
        // and a stand-in for the agent socket sshd would make; slow to
        // connect while `slow` is there.
        let bin = tempfile::Builder::new().prefix("tfs").tempdir_in("/tmp").unwrap();
        let session_agent = bin.path().join("agent");
        let _listener = std::os::unix::net::UnixListener::bind(&session_agent).unwrap();
        let ssh = bin.path().join("ssh");
        let args_seen = bin.path().join("args");
        let slow = bin.path().join("slow");
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\necho \"$@\" > {seen}\n[ -e {slow} ] && sleep 0.6\nfor a; do last=$a; done\nHOME={home} SSH_AUTH_SOCK={agent} exec /bin/sh -c \"$last\"\n",
                seen = args_seen.display(),
                slow = slow.display(),
                home = far_home,
                agent = session_agent.display(),
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The scratch host is reached through a script; to Tempest it is
        // one reached with ssh, which the fake `ssh` stands in for.
        let mut machines = host.client.machines().unwrap();
        let target = "me@box.example".to_owned();
        for machine in &mut machines {
            machine.via = false;
            machine.target = target.clone();
        }
        let session = SessionHost::from_client(host.client.clone());
        let socket = resolve_agent_socket(&session, "box", "agentfwdtest").unwrap();
        assert!(socket.starts_with(&format!("{far_home}/.local/share/tempest/ssh-agent/")));
        let tracker = view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(session.clone());
                core.machines = machines.clone();
                core.machines_verified = true;
                core.agent_forward_ssh = ssh.clone();
                core.agent_forward_local = Some("/tmp/tempest-test-agent.sock".into());
                // Not allowed: nothing is started.
                core.supervise_agent_forwards(cx);
                assert!(core.agent_forward_status("box").is_none());
                // Allowed: programs there are given the path at once.
                core.allow_agent_forward("box", &target, &socket, cx);
                assert_eq!(host_fs::agent_socket("box").as_deref(), Some(socket.as_str()));
                core.port_forward_tracker.clone()
            })
        });
        let active = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let status = app.core.read(cx).agent_forward_status("box").cloned();
                if let Some(AgentForwardStatus::Failed(why)) = &status {
                    panic!("the forward failed: {why}");
                }
                status == Some(AgentForwardStatus::Active)
            })
        };
        eventually(cx, "the agent is forwarded", active);
        assert_eq!(tracker.active_count(), 1);
        let args = std::fs::read_to_string(&args_seen).unwrap();
        assert!(args.contains("ForwardAgent=/tmp/tempest-test-agent.sock"), "{args}");
        assert!(args.contains("ClearAllForwardings=yes"), "{args}");
        assert!(!args.contains(" -R "), "{args}");
        assert_eq!(
            std::fs::read_link(&socket).unwrap(),
            session_agent,
            "the link there is the session's agent"
        );
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = std::path::Path::new(&socket).parent().unwrap();
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        // git there (through the runner new worktrees use) is given it.
        let runner = HcRunner { host: session.clone(), machine: "box".into() };
        let echo = |runner: &HcRunner| {
            runner
                .run(
                    &["/bin/sh", "-c", "printf %s \"${SSH_AUTH_SOCK-}\""],
                    None,
                    Duration::from_secs(20),
                )
                .unwrap()
                .stdout
        };
        assert_eq!(echo(&runner), socket);

        // herdr-core cannot be asked: the forward stops, and comes back
        // once it answers again.
        let verified = |cx: &mut gpui_kit::VisualTestContext, verified: bool| {
            view.update_in(cx, |app, _, cx| {
                app.core.update(cx, |core, cx| {
                    core.machines_verified = verified;
                    core.supervise_agent_forwards(cx);
                })
            })
        };
        verified(cx, false);
        eventually(cx, "the forward stops while unverified", |_| tracker.active_count() == 0);
        eventually(cx, "the link goes with the session", |_| {
            std::fs::symlink_metadata(&socket).is_err()
        });
        verified(cx, true);
        eventually(cx, "the agent is forwarded again", active);

        // herdr-core said that the host is connected, and its connection closed
        // before that was handled: nothing is started.
        verified(cx, false);
        eventually(cx, "the forward stops", |_| tracker.active_count() == 0);
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let mut looked = |host: SessionHost| {
                    core.host = Some(host);
                    core.take_polled_machines(core.host_generation, Ok(machines.clone()), cx);
                    core.supervise_agent_forwards(cx);
                    core.agent_forward_status("box").cloned()
                };
                assert_eq!(looked(core_that_hung_up()), None);
                // Over a connection that is still up, it is.
                assert_eq!(looked(session.clone()), Some(AgentForwardStatus::Starting));
            })
        });
        eventually(cx, "the agent is forwarded once more", active);

        // A look besides the regular ones that is only slow, or was over a
        // connection that another has replaced, stops nothing.
        let status = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).agent_forward_status("box").cloned())
        };
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let given_up = core.host_generation;
                let late = tempest_hc::HcError::Timeout("machine.list".into());
                core.take_machines_answer(given_up, Err(late), cx);
                core.host_generation += 1;
                core.take_machines_answer(given_up, Err(tempest_hc::HcError::Disconnected), cx);
                assert!(core.machines_verified);
            })
        });
        assert_eq!(status(cx), Some(AgentForwardStatus::Active));

        // One that finds the connection closed stops the forward, before
        // Tempest hears of that otherwise.
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(core_that_hung_up());
                core.refresh_machines(cx);
            })
        });
        eventually(cx, "the look stops the forward", |cx| status(cx).is_none());
        eventually(cx, "its ssh ends", |_| tracker.active_count() == 0);
        view.read_with(cx, |app, cx| assert!(!app.core.read(cx).reconnecting));

        // Hearing that the connection ended stops one that runs. Connected to
        // again, herdr-core has to say first that the host is connected.
        let connected_again = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, _, cx| {
                app.core.update(cx, |core, cx| {
                    core.host = Some(session.clone());
                    core.host_generation += 1;
                    core.reconnecting = false;
                    core.supervise_agent_forwards(cx);
                    assert!(core.agent_forward_status("box").is_none());
                })
            })
        };
        connected_again(cx);
        verified(cx, true);
        eventually(cx, "the agent is forwarded after the look", active);
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.host = Some(core_that_hung_up());
                core.watch_session_host(cx);
            })
        });
        eventually(cx, "Tempest hears of it", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).reconnecting)
        });
        assert_eq!(status(cx), None);
        eventually(cx, "its ssh ends", |_| tracker.active_count() == 0);
        connected_again(cx);

        // A start that was still to run then runs no `ssh`.
        std::fs::remove_file(&args_seen).unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.machines_verified = true;
                core.supervise_agent_forwards(cx);
                let status = core.agent_forward_status("box").cloned();
                assert_eq!(status, Some(AgentForwardStatus::Starting));
                core.session_host_lost(cx);
                assert!(core.agent_forward_status("box").is_none());
            })
        });
        cx.run_until_parked();
        assert_eq!(tracker.active_count(), 0);
        assert!(!args_seen.exists(), "the start was given up on");
        connected_again(cx);

        // Turned off while a start is under way: nothing is left running.
        verified(cx, false);
        eventually(cx, "the forward stops", |_| tracker.active_count() == 0);
        std::fs::write(&slow, "").unwrap();
        verified(cx, true);
        view.read_with(cx, |app, cx| {
            let status = app.core.read(cx).agent_forward_status("box").cloned();
            assert_eq!(status, Some(AgentForwardStatus::Starting));
        });
        eventually(cx, "the slow ssh runs", |_| tracker.active_count() == 1);
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| core.disallow_agent_forward("box", cx))
        });
        assert!(host_fs::agent_socket("box").is_none());
        eventually(cx, "the given-up start ends its ssh", |_| tracker.active_count() == 0);
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(tracker.active_count(), 0, "nothing starts after it was turned off");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.agent_forward_status("box").is_none());
            assert!(core.agent_tunnels.lock().is_empty());
        });
        assert_ne!(echo(&runner), socket);
    }

    /// A forward that herdr-core's loss stopped is not said to be starting,
    /// though the host was connected when last heard of.
    #[test]
    fn settings_say_starting_only_while_a_forward_can_start() {
        let machine = |state: &str| -> Machine {
            let machine = serde_json::json!({ "name": "box", "target": "box", "state": state });
            serde_json::from_value(machine).unwrap()
        };
        let (up, down) = (machine("connected"), machine("unreachable"));
        let waiting = "Not forwarding: waiting for herdr-core to say which hosts are connected";
        assert_eq!(settings_hint(&up, true, None, false), waiting);
        assert_eq!(settings_hint(&up, true, None, true), "Starting…");
        let starting = Some(&AgentForwardStatus::Starting);
        assert_eq!(settings_hint(&up, true, starting, true), "Starting…");
        for verified in [false, true] {
            let hint = settings_hint(&down, true, None, verified);
            assert_eq!(hint, "Forwarded again when the host connects");
            // Nor while one that was starting is still to be stopped.
            assert_eq!(settings_hint(&down, true, starting, verified), hint);
            assert!(settings_hint(&up, false, None, verified).starts_with("Off by default"));
        }
    }

    #[test]
    fn retries_wait_longer_each_time_up_to_five_minutes() {
        assert_eq!(retry_delay(0), Duration::from_secs(5));
        assert_eq!(retry_delay(1), Duration::from_secs(10));
        assert_eq!(retry_delay(10), MAX_RETRY_DELAY);
    }
}
