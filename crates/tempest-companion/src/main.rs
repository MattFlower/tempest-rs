//! `tempest-companion [--port N] [--token T] [--session S] [--print-schema]`
//!
//! Serves the companion API on 127.0.0.1. Until pairing exists it takes a
//! development token: `--token`, `TEMPEST_COMPANION_TOKEN`, or one made on
//! first run and kept in `<data dir>/companion/dev-token`.

use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::server::{self, Companion, HEARTBEAT};
use tempest_core::config::Paths;

/// The development port. Session 3 of the mobile plan settles the real
/// default, and gives a released build and a development one each their own.
const DEFAULT_PORT: u16 = 7419;

fn usage() -> ! {
    eprintln!("usage: tempest-companion [--port N] [--token T] [--session S] [--print-schema]");
    std::process::exit(2);
}

fn main() {
    let mut port = DEFAULT_PORT;
    let mut token = std::env::var("TEMPEST_COMPANION_TOKEN").ok().filter(|t| !t.trim().is_empty());
    let mut session = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => port = args.next().and_then(|p| p.parse().ok()).unwrap_or_else(|| usage()),
            "--token" => token = Some(args.next().unwrap_or_else(|| usage())),
            "--session" => session = Some(args.next().unwrap_or_else(|| usage())),
            "--print-schema" => {
                print!("{}", tempest_companion::schema::v1_text());
                return;
            }
            "-h" | "--help" => usage(),
            _ => usage(),
        }
    }
    let paths = Paths::from_env();
    let token = match token {
        Some(token) => token.trim().to_owned(),
        None => match dev_token(&paths.root().join("companion")) {
            Ok(token) => token,
            Err(error) => {
                eprintln!("tempest-companion: cannot keep a development token: {error}");
                std::process::exit(1);
            }
        },
    };
    let session = session.unwrap_or_else(tempest_hc::session_name);
    let core = CoreAddress { socket: tempest_hc::socket_path(&session) };

    let hub = Hub::new();
    hub::follow_core(hub.clone(), core);
    hub::follow_worktrees(hub.clone(), paths.clone(), Duration::from_secs(10));
    let companion = Arc::new(Companion { hub, token, heartbeat: HEARTBEAT });
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    eprintln!(
        "tempest-companion {}: http://{address}/v1 (hc session {session}, token in {})",
        env!("CARGO_PKG_VERSION"),
        paths.root().join("companion/dev-token").display()
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    if let Err(error) = runtime.block_on(server::serve(companion, address)) {
        eprintln!("tempest-companion: {error}");
        std::process::exit(1);
    }
}

/// The token kept in `dir`, made (readable by its owner only) if missing.
fn dev_token(dir: &Path) -> std::io::Result<String> {
    let file = dir.join("dev-token");
    if let Ok(token) = std::fs::read_to_string(&file)
        && !token.trim().is_empty()
    {
        return Ok(token.trim().to_owned());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&file)?;
    std::io::Write::write_all(&mut out, format!("{token}\n").as_bytes())?;
    Ok(token)
}
