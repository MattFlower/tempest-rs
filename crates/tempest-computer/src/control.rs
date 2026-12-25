//! What the user has the last word on: which apps, whether at all, and who
//! is at it now.
//!
//! Kept apart from the desk, where one action is carried out at a time, so
//! that stopping never waits for the action it is to stop.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::App;
use crate::driver::Killer;
use crate::policy::{Approved, approvable};

/// How long an agent waits for the user's answer about an app. Less than
/// the client waits for an answer from us.
const ANSWER_WITHIN: Duration = Duration::from_secs(120);
/// How long after its last action an agent still counts as at it: agents
/// think between actions.
pub const DRIVING_FOR: Duration = Duration::from_secs(10);
/// The most apps that can be waiting for the user's answer.
const MAX_ASKS: usize = 5;

pub const STOPPED: &str = "The user stopped computer use. Do not try again, or another way, until \
                           they say that you may.";

/// An agent's request for an app the user has not approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub app: App,
    /// The token of the terminal the agent runs in. Tempest gave it out, so
    /// it says who asks, where a name would only be claimed.
    pub token: Option<String>,
}

/// An agent using an app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Driving {
    pub app: String,
    pub token: Option<String>,
    /// The action is under way.
    pub busy: bool,
    pub at: Instant,
}

/// What there is to show the user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub stopped: bool,
    pub asks: Vec<Ask>,
    pub driving: Option<Driving>,
}

impl Status {
    /// Who is using an app at `now`.
    pub fn driving_at(&self, now: Instant) -> Option<&Driving> {
        self.driving.as_ref().filter(|driving| {
            driving.busy || now.saturating_duration_since(driving.at) < DRIVING_FOR
        })
    }
}

struct State {
    approved: Approved,
    /// Refused until Tempest is closed, or the user approves it in Settings.
    denied: BTreeSet<String>,
    status: Status,
    driver: Option<Killer>,
}

pub(crate) struct Control {
    state: Mutex<State>,
    answered: Condvar,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Control {
    pub fn new(
        approved: Approved,
        stopped: bool,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Control> {
        Arc::new(Control {
            state: Mutex::new(State {
                approved,
                denied: BTreeSet::new(),
                status: Status { stopped, ..Status::default() },
                driver: None,
            }),
            answered: Condvar::new(),
            changed: Box::new(changed),
        })
    }

    pub fn status(&self) -> Status {
        self.state.lock().status.clone()
    }

    pub fn approved(&self) -> Approved {
        self.state.lock().approved.clone()
    }

    /// The approved app of this name, or why it is not to be used.
    pub fn allowed(&self, app: &str) -> Result<String, String> {
        self.state.lock().allowed(app)
    }

    /// An action on `app` begins, if it may. Asked again here because the
    /// user may have changed their mind while it waited its turn.
    pub fn begin(&self, app: &str, token: Option<&str>) -> Result<(), String> {
        {
            let mut state = self.state.lock();
            state.allowed(app)?;
            state.status.driving = Some(Driving {
                app: app.to_owned(),
                token: token.map(str::to_owned),
                busy: true,
                at: Instant::now(),
            });
        }
        (self.changed)();
        Ok(())
    }

    pub fn end(&self) {
        if let Some(driving) = &mut self.state.lock().status.driving {
            driving.busy = false;
            driving.at = Instant::now();
        }
        (self.changed)();
    }

    /// The driver that now runs for `approved`, so that it can be ended. An
    /// error: the user changed something while it started.
    pub fn hold(&self, driver: Killer, approved: &Approved) -> Result<(), String> {
        let mut state = self.state.lock();
        if state.status.stopped {
            return Err(STOPPED.into());
        }
        if state.approved != *approved {
            return Err("The approved apps have just changed: try again".into());
        }
        state.driver = Some(driver);
        Ok(())
    }

    /// Stop everything, an action under way included.
    pub fn stop(&self) {
        let driver = {
            let mut state = self.state.lock();
            state.status.stopped = true;
            state.status.asks.clear();
            state.status.driving = None;
            state.driver.take()
        };
        if let Some(driver) = driver {
            driver.kill();
        }
        self.answered.notify_all();
        (self.changed)();
    }

    pub fn resume(&self) {
        self.state.lock().status.stopped = false;
        (self.changed)();
    }

    /// The user's list changed. An app taken off it is let go of at once.
    pub fn set_approved(&self, approved: Approved) {
        let driver = {
            let mut state = self.state.lock();
            let removed = state.approved.apps().iter().any(|app| approved.find(app).is_none());
            state.denied.retain(|app| approved.find(app).is_none());
            state.status.asks.retain(|ask| approved.find(&ask.app.id).is_none());
            if state.status.driving.as_ref().is_some_and(|now| approved.find(&now.app).is_none()) {
                state.status.driving = None;
            }
            state.approved = approved;
            removed.then(|| state.driver.take()).flatten()
        };
        if let Some(driver) = driver {
            driver.kill();
        }
        self.answered.notify_all();
        (self.changed)();
    }

    /// The user said no to an agent that asked for `app`.
    pub fn deny(&self, app: &str) {
        {
            let mut state = self.state.lock();
            state.status.asks.retain(|ask| !ask.app.id.eq_ignore_ascii_case(app));
            state.denied.insert(app.to_ascii_lowercase());
        }
        self.answered.notify_all();
        (self.changed)();
    }

    /// Whether `app` still has to be asked for. An error: it cannot be.
    pub fn must_ask(&self, app: &str) -> Result<bool, String> {
        self.state.lock().must_ask(app)
    }

    /// Ask the user for `app`, and wait for the answer.
    pub fn ask(&self, app: App, token: Option<String>) -> Result<(), String> {
        self.ask_within(app, token, ANSWER_WITHIN)
    }

    fn ask_within(&self, app: App, token: Option<String>, limit: Duration) -> Result<(), String> {
        let id = app.id.clone();
        {
            let mut state = self.state.lock();
            if !state.must_ask(&id)? {
                return Ok(());
            }
            // More than one agent may ask for the same app: one question.
            if !state.is_asked(&id) {
                if state.status.asks.len() >= MAX_ASKS {
                    return Err("The user has not answered the earlier requests yet.".into());
                }
                state.status.asks.push(Ask { app, token });
            }
        }
        (self.changed)();
        let deadline = Instant::now() + limit;
        let mut state = self.state.lock();
        while state.must_ask(&id)? {
            if !state.is_asked(&id) {
                return Err("The user took the answer back.".into());
            }
            if self.answered.wait_until(&mut state, deadline).timed_out() {
                return Err(format!(
                    "The user has not answered yet. Tempest still shows them the request for \
                     {id}: go on with something else, or tell them that you are waiting."
                ));
            }
        }
        Ok(())
    }
}

impl State {
    fn is_asked(&self, app: &str) -> bool {
        self.status.asks.iter().any(|ask| ask.app.id == app)
    }

    fn must_ask(&self, app: &str) -> Result<bool, String> {
        if self.status.stopped {
            return Err(STOPPED.into());
        }
        if self.approved.find(app).is_some() {
            return Ok(false);
        }
        approvable(app)?;
        if self.denied.contains(&app.to_ascii_lowercase()) {
            return Err(denied(app));
        }
        Ok(true)
    }

    fn allowed(&self, app: &str) -> Result<String, String> {
        if self.status.stopped {
            return Err(STOPPED.into());
        }
        if let Some(app) = self.approved.find(app) {
            return Ok(app.to_owned());
        }
        approvable(app)?;
        if self.denied.contains(&app.to_ascii_lowercase()) {
            return Err(denied(app));
        }
        Err(format!(
            "The user has not approved {app}. Ask for it with computer_request_app; do not try \
             another way."
        ))
    }
}

fn denied(app: &str) -> String {
    format!("The user said no to {app}. Do not ask again, and do not try another way.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str) -> App {
        App { id: id.into(), name: "An App".into() }
    }

    fn control(apps: &[&str]) -> Arc<Control> {
        Control::new(Approved::of(apps), false, || {})
    }

    fn asked(control: &Arc<Control>, id: &str) -> std::thread::JoinHandle<Result<(), String>> {
        let (asking, wanted) = (control.clone(), app(id));
        let asked = std::thread::spawn(move || asking.ask(wanted, Some("token".into())));
        while control.status().asks.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        asked
    }

    #[test]
    fn an_agent_waits_for_the_users_yes() {
        let control = control(&["a.b"]);
        assert!(control.begin("org.new", None).unwrap_err().contains("computer_request_app"));
        let waiting = asked(&control, "org.new");
        assert_eq!(
            control.status().asks,
            [Ask { app: app("org.new"), token: Some("token".into()) }]
        );
        control.set_approved(Approved::of(&["a.b", "org.new"]));
        waiting.join().unwrap().unwrap();
        assert!(control.status().asks.is_empty());
        control.begin("org.new", None).unwrap();
    }

    #[test]
    fn a_no_holds_until_the_user_approves_it_themselves() {
        let control = control(&[]);
        let waiting = asked(&control, "org.new");
        control.deny("org.new");
        assert!(waiting.join().unwrap().unwrap_err().contains("said no"));
        assert!(control.ask(app("ORG.new"), None).unwrap_err().contains("said no"));
        assert!(control.status().asks.is_empty(), "the user is not asked again");
        control.set_approved(Approved::of(&["org.new"]));
        control.set_approved(Approved::default());
        assert!(control.must_ask("org.new").unwrap());
    }

    #[test]
    fn what_can_never_be_approved_is_not_asked_for() {
        let control = control(&[]);
        assert!(control.ask(app("com.apple.Terminal"), None).is_err());
        assert!(control.status().asks.is_empty());
    }

    #[test]
    fn an_unanswered_request_stays_for_the_user_and_is_one() {
        let control = control(&[]);
        for _ in 0..2 {
            let answer = control.ask_within(app("org.new"), None, Duration::from_millis(5));
            assert!(answer.unwrap_err().contains("not answered yet"));
        }
        assert_eq!(control.status().asks.len(), 1);
        for index in 0..MAX_ASKS {
            let more = app(&format!("org.new{index}"));
            assert!(control.ask_within(more, None, Duration::from_millis(1)).is_err());
        }
        assert_eq!(control.status().asks.len(), MAX_ASKS);
    }

    #[test]
    fn stopping_ends_everything_until_the_user_resumes() {
        let control = control(&["a.b"]);
        control.begin("a.b", None).unwrap();
        let waiting = asked(&control, "org.new");
        control.stop();
        assert_eq!(waiting.join().unwrap().unwrap_err(), STOPPED);
        let status = control.status();
        assert!(status.stopped && status.asks.is_empty() && status.driving.is_none());
        assert_eq!(control.begin("a.b", None).unwrap_err(), STOPPED);
        assert_eq!(control.ask(app("org.new"), None).unwrap_err(), STOPPED);
        // Approving an app is not a way round it.
        control.set_approved(Approved::of(&["a.b", "org.new"]));
        assert_eq!(control.begin("org.new", None).unwrap_err(), STOPPED);
        control.resume();
        control.begin("a.b", None).unwrap();
    }

    #[test]
    fn an_agent_counts_as_driving_for_a_while_after_an_action() {
        let control = control(&["a.b"]);
        control.begin("a.b", Some("token")).unwrap();
        let later = Instant::now() + DRIVING_FOR * 2;
        assert!(control.status().driving_at(later).is_some(), "still under way");
        control.end();
        assert!(control.status().driving_at(Instant::now()).is_some());
        assert!(control.status().driving_at(later).is_none());
    }

    #[test]
    fn an_app_taken_off_the_list_is_no_longer_driven() {
        let control = control(&["a.b"]);
        control.begin("a.b", None).unwrap();
        control.set_approved(Approved::default());
        assert!(control.status().driving.is_none());
        assert!(control.begin("a.b", None).is_err());
    }
}
