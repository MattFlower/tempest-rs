//! `computer.sock`: agents' requests, judged and carried out one at a time.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tempest_core::config::Paths;

use crate::control::{Control, Status};
use crate::driver::Driver;
use crate::policy::Approved;
use crate::request::Call;
use crate::view::Shown;
use crate::{Granted, Request, macos};

const MAX_REQUEST: u64 = 64 * 1024;
const MAX_WAITING: usize = 16;

/// Computer use while it is on. Dropping it turns it off, and may wait a
/// moment for the driver to end: not for the main thread.
pub struct Server {
    over: Arc<AtomicBool>,
    socket: PathBuf,
    control: Arc<Control>,
    /// There is one desktop, so one thing is done at a time.
    desk: Arc<Mutex<Desk>>,
}

struct Desk {
    paths: Paths,
    control: Arc<Control>,
    driver: Option<Running>,
    shown: Shown,
}

/// The driver, and what it was started for: macOS tells a process once what
/// it is granted, and the driver reads its limits once.
struct Running {
    driver: Driver,
    granted: Granted,
    approved: Approved,
}

impl Server {
    /// Start listening. `changed` is called, on any thread, whenever
    /// [`Server::status`] may have something new. Not for the main thread.
    pub fn start(
        paths: &Paths,
        approved: Approved,
        stopped: bool,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Server> {
        let socket = paths.computer_socket();
        if let Some(parent) = socket.parent().filter(|parent| !parent.is_dir()) {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        if let Ok(there) = std::fs::symlink_metadata(&socket) {
            if !there.file_type().is_socket() || UnixStream::connect(&socket).is_ok() {
                return Err(std::io::ErrorKind::AddrInUse.into());
            }
            std::fs::remove_file(&socket)?;
        }
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let control = Control::new(approved, stopped, changed);
        let desk = Arc::new(Mutex::new(Desk {
            paths: paths.clone(),
            control: control.clone(),
            driver: None,
            shown: Shown::default(),
        }));
        let over = Arc::new(AtomicBool::new(false));
        let (ended, at_desk, controlled) = (over.clone(), desk.clone(), control.clone());
        std::thread::Builder::new()
            .name("tempest-computer".into())
            .spawn(move || accept(&listener, &ended, &at_desk, &controlled))?;
        Ok(Server { over, socket, control, desk })
    }

    pub fn status(&self) -> Status {
        self.control.status()
    }

    /// Stop every agent at once, in the middle of an action too, until
    /// [`Server::resume`]. Does not wait: this one is for the main thread.
    pub fn stop(&self) {
        self.control.stop();
    }

    pub fn resume(&self) {
        self.control.resume();
    }

    pub fn set_approved(&self, approved: Approved) {
        self.control.set_approved(approved);
    }

    /// The user's no to an agent that asked for `app`.
    pub fn deny(&self, app: &str) {
        self.control.deny(app);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Release);
        // Wakes the listener, which then sees that it is over.
        let _ = UnixStream::connect(&self.socket);
        let _ = std::fs::remove_file(&self.socket);
        self.control.stop();
        // What was under way has just lost its driver.
        if let Some(mut desk) = self.desk.try_lock_for(Duration::from_secs(5)) {
            desk.driver = None;
        }
    }
}

fn accept(
    listener: &UnixListener,
    over: &AtomicBool,
    desk: &Arc<Mutex<Desk>>,
    control: &Arc<Control>,
) {
    let waiting = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        if over.load(Ordering::Acquire) {
            return;
        }
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if waiting.fetch_add(1, Ordering::AcqRel) >= MAX_WAITING {
            waiting.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let (desk, control, waiting) = (desk.clone(), control.clone(), waiting.clone());
        std::thread::spawn(move || {
            let _ = serve(stream, &desk, &control);
            waiting.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

fn serve(mut stream: UnixStream, desk: &Mutex<Desk>, control: &Control) -> std::io::Result<()> {
    if !same_user(&stream) {
        return Ok(());
    }
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    let answer = match serde_json::from_str::<Call>(&line) {
        Ok(call) => match &call.request {
            // These two do not wait for the desk.
            Request::Apps {} => Ok(apps(control)),
            Request::RequestApp { app } => ask(control, app, call.token),
            request => desk.lock().answer(request, &caller(&stream), call.token.as_deref()),
        },
        Err(error) => Err(format!("Not something that can be asked: {error}")),
    };
    let answer = match answer {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(error) => json!({ "ok": false, "error": error }),
    };
    stream.write_all(format!("{answer}\n").as_bytes())
}

/// The approved apps, and what stands in the way of using them.
fn apps(control: &Control) -> Value {
    let apps: Vec<Value> = control
        .approved()
        .apps()
        .iter()
        .map(|app| json!({ "app": app, "running": !macos::running(app).is_empty() }))
        .collect();
    json!({
        "apps": apps,
        "granted": macos::granted(false),
        "stoppedByUser": control.status().stopped,
    })
}

/// Have the user asked for an app, named as its own bundle names it and not
/// as the agent does.
fn ask(control: &Control, app: &str, token: Option<String>) -> Result<Value, String> {
    if control.must_ask(app)? {
        let found = macos::installed(app)
            .ok_or_else(|| format!("No app with the bundle identifier {app} is installed"))?;
        control.ask(found, token)?;
    }
    Ok(json!({ "approved": app }))
}

impl Desk {
    fn answer(
        &mut self,
        request: &Request,
        caller: &str,
        token: Option<&str>,
    ) -> Result<Value, String> {
        let app = self.control.allowed(request.app().unwrap_or_default())?;
        self.control.begin(&app, token)?;
        let answer = self.carry_out(request, &app, caller);
        self.control.end();
        // Cut short by the user, it failed for a reason the driver does not
        // know; and what was read meanwhile is not handed over any more.
        self.control.allowed(&app)?;
        answer
    }

    fn carry_out(&mut self, request: &Request, app: &str, caller: &str) -> Result<Value, String> {
        if let Request::Open { .. } = request {
            return open(app);
        }
        let granted = macos::granted(false);
        if !granted.accessibility || !granted.screen_recording {
            return Err("Tempest needs Accessibility and Screen Recording, which only the user \
                        can grant (Tempest's Settings → Computer Use shows how)."
                .into());
        }
        let pid = *macos::running(app)
            .first()
            .ok_or_else(|| format!("{app} is not running; open it with computer_open"))?;
        let (tool, args) = request.driver_call(pid)?.ok_or("Not something to do in an app")?;
        // First, since a new driver knows nothing of what was read before.
        self.ready(granted)?;
        if let Some((window, element)) = request.element()
            && !self.shown.has(caller, window, element)
        {
            return Err(format!(
                "'{element}' is not in your latest computer_read of window {window}: read it again"
            ));
        }
        let driver = &mut self.driver.as_mut().ok_or("cua-driver is not running")?.driver;
        let mut answer = driver.call(tool, args, caller)?;
        if let Request::Read { window, find, .. } = request {
            self.shown.read(caller, *window, find.as_deref(), &mut answer);
        }
        Ok(answer)
    }

    /// Have a driver that runs and knows of `granted` and the apps approved
    /// now.
    fn ready(&mut self, granted: Granted) -> Result<(), String> {
        let approved = self.control.approved();
        let good = self.driver.as_ref().is_some_and(|running| {
            running.granted == granted
                && running.approved == approved
                && running.driver.is_running()
        });
        if good {
            return Ok(());
        }
        self.driver = None;
        self.shown = Shown::default();
        let mut driver = Driver::start(&self.paths, &approved)?;
        self.control.hold(driver.killer(), &approved)?;
        has_the_same(&mut driver)?;
        self.driver = Some(Running { driver, granted, approved });
        Ok(())
    }
}

/// Tempest has both permissions; make sure that macOS gives them to the
/// driver too. It does not when Tempest's own signature is not a valid one.
fn has_the_same(driver: &mut Driver) -> Result<(), String> {
    let answer = driver.call("check_permissions", json!({}), "tempest")?;
    let has = &answer["structuredContent"];
    if has["accessibility"] == true && has["screen_recording"] == true {
        return Ok(());
    }
    Err("Tempest has Accessibility and Screen Recording, but macOS does not extend them to its \
         driver. This build of Tempest is probably not signed properly."
        .into())
}

/// Start an app without bringing it to the front.
fn open(app: &str) -> Result<Value, String> {
    let done = Command::new("/usr/bin/open")
        .args(["-g", "-b", app])
        .output()
        .map_err(|error| format!("Could not open {app}: {error}"))?;
    if done.status.success() {
        Ok(json!({ "opened": app }))
    } else {
        Err(format!("Could not open {app}: {}", String::from_utf8_lossy(&done.stderr).trim()))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn same_user(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: writes one ucred of ours for a socket that is open.
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut size,
        ) == 0
            && cred.uid == libc::geteuid()
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn same_user(stream: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: writes two integers of ours for a socket that is open.
    unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) == 0 && uid == libc::geteuid()
    }
}

/// Who asks, by process: each agent has its own `tempest mcp`.
fn caller(stream: &UnixStream) -> String {
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut size = size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: writes one pid of ours for a socket that is open.
        let got = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut size,
            )
        };
        if got == 0 {
            return format!("agent-{pid}");
        }
    }
    let _ = stream;
    "agent".into()
}

/// Whether there is something to talk to at `socket`.
pub fn is_on(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok_and(|stream| same_user(&stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client, control};

    fn start(paths: &Paths, apps: &[&str]) -> std::io::Result<Server> {
        Server::start(paths, Approved::of(apps), false, || {})
    }

    fn windows(app: &str) -> Request {
        Request::Windows { app: app.into() }
    }

    /// Limits are Tempest's to keep first: none of this starts a driver.
    #[test]
    fn refuses_what_is_not_approved_and_ends_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let server = start(&paths, &["org.example.never-installed"]).unwrap();
        let socket = paths.computer_socket();
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(is_on(&socket));
        // A second Tempest does not take it over.
        assert!(start(&paths, &[]).is_err());

        for (app, why) in [("com.apple.Terminal", "never"), ("com.apple.TextEdit", "not approved")]
        {
            for request in [
                Request::Open { app: app.into() },
                windows(app),
                Request::Read { app: app.into(), window: 1, find: None, picture: true },
            ] {
                let refused = client::call(&socket, request, None).unwrap_err();
                assert!(refused.contains(why), "{refused}");
            }
        }
        drop(server);
        assert!(!socket.exists());
    }

    #[test]
    fn a_stopped_server_refuses_approved_apps_until_it_is_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let app = "org.example.never-installed";
        let server = start(&paths, &[app]).unwrap();
        let ask = |request| client::call(&paths.computer_socket(), request, None);
        server.stop();
        assert_eq!(ask(windows(app)).unwrap_err(), control::STOPPED);
        assert_eq!(ask(Request::Apps {}).unwrap()["stoppedByUser"], true);
        server.resume();
        assert_ne!(ask(windows(app)).unwrap_err(), control::STOPPED);
        assert!(server.status().driving.is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_agent_gets_an_app_when_the_user_says_yes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let server = start(&paths, &[]).unwrap();
        let socket = paths.computer_socket();
        let request = |app: &str| Request::RequestApp { app: app.into() };
        let refused = client::call(&socket, request("org.example.none"), None).unwrap_err();
        assert!(refused.contains("installed"), "{refused}");
        let asking = std::thread::spawn(move || {
            client::call(&socket, request("com.apple.textedit"), Some("mine".into()))
        });
        while server.status().asks.is_empty() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let asked = server.status().asks.remove(0);
        assert_eq!(
            (asked.app.id.as_str(), asked.app.name.as_str()),
            ("com.apple.TextEdit", "TextEdit")
        );
        assert_eq!(asked.token.as_deref(), Some("mine"));
        server.set_approved(Approved::of(&[asked.app.id]));
        assert!(asking.join().unwrap().is_ok());
    }

    #[test]
    fn leaves_what_is_not_a_socket_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        std::fs::write(paths.computer_socket(), "mine").unwrap();
        assert!(start(&paths, &["a.b"]).is_err());
        assert_eq!(std::fs::read(paths.computer_socket()).unwrap(), b"mine");
    }
}
