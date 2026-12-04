//! Listening: TLS on each chosen address, and nowhere else
//! (docs/companion-api.md, "Where it listens").
//!
//! Each address has its own listener. Closing one (its network was
//! turned off, or its address went away) also ends every connection that
//! came in through it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::rt::{TokioIo, TokioTimer};
use tempest_core::companion::store::Settings;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use crate::bonjour::Advertiser;
use crate::net::{self, Interface, Network, Target};
use crate::server::{self, Companion};

/// Connections served at once, WebSockets included. One more is dropped
/// unanswered.
pub const MAX_CONNECTIONS: usize = 64;
/// How long a caller has to finish the TLS handshake, and then to send a
/// request's headers.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// How long a connection that is not a WebSocket may stay open. The
/// longest request, a pairing waiting to be allowed, takes two minutes.
pub const MAX_CONNECTION_AGE: Duration = Duration::from_secs(5 * 60);

/// What every request can learn about the connection it came on.
#[derive(Clone)]
pub struct Conn {
    pub peer: SocketAddr,
    /// Closes when the listener this came in through is closed.
    pub closed: watch::Receiver<()>,
    /// Its place among the connections, held until the last of it ends.
    _slot: Arc<OwnedSemaphorePermit>,
}

pub struct Serving {
    pub companion: Arc<Companion>,
    pub tls: TlsAcceptor,
    slots: Arc<Semaphore>,
    runtime: tokio::runtime::Handle,
}

impl Serving {
    pub fn new(
        companion: Arc<Companion>,
        tls: Arc<rustls::ServerConfig>,
        runtime: tokio::runtime::Handle,
    ) -> Arc<Serving> {
        Arc::new(Serving {
            companion,
            tls: TlsAcceptor::from(tls),
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            runtime,
        })
    }
}

/// A listener that is open. Dropping it closes it and its connections.
pub struct Open {
    pub target: Target,
    /// The address really bound (the port, when 0 was asked for).
    pub address: SocketAddr,
    _stop: watch::Sender<()>,
}

/// Listen on `target`, which must be one of `allowed` and an address the
/// daemon may ever use. Refused before any socket is made otherwise.
pub fn open(serving: &Arc<Serving>, target: &Target, allowed: &[Target]) -> std::io::Result<Open> {
    if !allowed.contains(target) || !net::may_ever_bind(target.address.ip()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not an address Settings → Phone chose", target.address.ip()),
        ));
    }
    let listener = std::net::TcpListener::bind(target.address)?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let (stop, stopped) = watch::channel(());
    let serving = serving.clone();
    serving.runtime.clone().spawn(async move {
        match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => accept(listener, serving, stopped).await,
            Err(error) => eprintln!("tempest-companion: cannot listen on {address}: {error}"),
        }
    });
    Ok(Open { target: target.clone(), address, _stop: stop })
}

async fn accept(
    listener: tokio::net::TcpListener,
    serving: Arc<Serving>,
    mut stopped: watch::Receiver<()>,
) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            // Closed, or the `Open` was dropped.
            _ = stopped.changed() => return,
        };
        let Ok((tcp, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        // Full: this one is dropped, unanswered.
        let Ok(slot) = serving.slots.clone().try_acquire_owned() else {
            continue;
        };
        let conn = Conn { peer, closed: stopped.clone(), _slot: Arc::new(slot) };
        tokio::spawn(connection(tcp, serving.clone(), conn));
    }
}

async fn connection(tcp: tokio::net::TcpStream, serving: Arc<Serving>, conn: Conn) {
    let Ok(Ok(tls)) = tokio::time::timeout(PATIENCE, serving.tls.accept(tcp)).await else {
        return;
    };
    let router = server::router(serving.companion.clone());
    let mut closed = conn.closed.clone();
    let service = hyper::service::service_fn(move |mut request: hyper::Request<_>| {
        request.extensions_mut().insert(conn.clone());
        router.clone().oneshot(request.map(axum::body::Body::new))
    });
    let serve = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(PATIENCE)
        .serve_connection(TokioIo::new(tls), service)
        .with_upgrades();
    // A WebSocket leaves this future when it is upgraded, and watches
    // `conn.closed` itself.
    tokio::select! {
        _ = serve => {}
        _ = closed.changed() => {}
        _ = tokio::time::sleep(MAX_CONNECTION_AGE) => {}
    }
}

/// What the daemon listens on now, for `state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub listening: Vec<String>,
    pub errors: Vec<String>,
}

/// Every open listener, kept to what Settings chose.
pub struct Listeners {
    serving: Arc<Serving>,
    open: Vec<Open>,
    bonjour: Advertiser,
}

impl Listeners {
    pub fn new(serving: Arc<Serving>) -> Listeners {
        Listeners { serving, open: Vec::new(), bonjour: Advertiser::default() }
    }

    /// Close what is no longer chosen, open what newly is, and advertise
    /// on the local network's interfaces only.
    pub fn follow(&mut self, settings: &Settings, interfaces: &[Interface]) -> Report {
        let wanted = net::plan(settings, interfaces);
        self.open.retain(|open| wanted.contains(&open.target));
        let mut errors = Vec::new();
        for target in &wanted {
            if self.open.iter().any(|open| open.target == *target) {
                continue;
            }
            match open(&self.serving, target, &wanted) {
                Ok(open) => self.open.push(open),
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => errors
                    .push(format!("{}: the port is in use by another program", target.address)),
                Err(error) => errors.push(format!("{}: {error}", target.address)),
            }
        }
        let local: Vec<u32> = self
            .open
            .iter()
            .filter(|open| open.target.network == Network::Local)
            .map(|open| open.target.index)
            .collect();
        for error in self.bonjour.sync(&local, settings.port) {
            errors.push(format!("Bonjour: {error}"));
        }
        Report {
            listening: self.open.iter().map(|open| open.address.to_string()).collect(),
            errors,
        }
    }

    /// Whether the loopback address, which the app's own check needs, is
    /// being listened on.
    pub fn has_loopback(&self) -> bool {
        self.open.iter().any(|open| open.target.network == Network::Loopback)
    }

    pub fn advertised(&self) -> usize {
        self.bonjour.count()
    }
}
