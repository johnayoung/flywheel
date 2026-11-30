//! The HTTP side of a live handoff's freeze ([`crate::handoff`], unix):
//! whether the server accepts connections and requests, and how many are in
//! flight. Every platform serves behind it; only a handoff ever closes it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long the old hub may take to freeze.
pub(crate) const FREEZE_TIMEOUT: Duration = Duration::from_secs(10);

/// The HTTP side of a freeze: whether the server accepts connections and
/// requests, and how many requests are in flight.
#[derive(Debug, Clone)]
pub struct Gate {
    inner: Arc<GateInner>,
}

#[derive(Debug)]
struct GateInner {
    open: tokio::sync::watch::Sender<bool>,
    in_flight: AtomicUsize,
    /// A handoff is under way (a shutdown waits for it) or done.
    handing_off: tokio::sync::watch::Sender<bool>,
    /// The hub is frozen for a handoff: open WebSockets close with
    /// [`crate::server::WS_CLOSE_RESTART`] so clients reconnect (to the
    /// new process, or to this one after a rollback).
    restarting: tokio::sync::watch::Sender<bool>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Gate {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(GateInner {
                open: tokio::sync::watch::Sender::new(true),
                in_flight: AtomicUsize::new(0),
                handing_off: tokio::sync::watch::Sender::new(false),
                restarting: tokio::sync::watch::Sender::new(false),
            }),
        }
    }

    pub fn is_open(&self) -> bool {
        *self.inner.open.borrow()
    }

    pub(crate) fn set_open(&self, open: bool) {
        self.inner.open.send_replace(open);
    }

    pub(crate) fn set_handing_off(&self, on: bool) {
        self.inner.handing_off.send_replace(on);
    }

    pub(crate) fn set_restarting(&self, on: bool) {
        self.inner.restarting.send_replace(on);
    }

    /// Resolves once a handoff has frozen the hub (a WebSocket then closes
    /// with [`crate::server::WS_CLOSE_RESTART`]).
    pub async fn restarting(&self) {
        let mut rx = self.inner.restarting.subscribe();
        let _ = rx.wait_for(|on| *on).await;
    }

    /// Resolves once a handoff has closed the gate (at once while it is
    /// closed): the accept loop drops connections no request has
    /// authenticated, so the freeze never waits on them.
    pub async fn frozen(&self) {
        let mut rx = self.inner.open.subscribe();
        gate_becomes(&mut rx, false).await;
    }

    /// Resolves once no handoff is under way.
    pub async fn handoff_settled(&self) {
        let mut rx = self.inner.handing_off.subscribe();
        let _ = rx.wait_for(|on| !*on).await;
    }

    /// Wait (blocking) until no request is in flight; false after
    /// `timeout`.
    pub(crate) fn drain(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.inner.in_flight.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

/// Counts a request in flight while alive.
struct InFlight(Arc<GateInner>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What a request to a frozen hub is answered (with a 503): a client that
/// recognizes it ([`handing_over`]) retries against the next process.
pub const FROZEN_REPLY: &str = "the hub is handing over to a new process; retry";

/// Whether `error` (an [`crate::endpoint::Endpoint`] call's) is a frozen
/// hub's [`FROZEN_REPLY`]: a handoff is under way, so the same call
/// succeeds against the next process in a moment.
pub fn handing_over(error: &str) -> bool {
    error == format!("{FROZEN_REPLY} (HTTP 503)")
}

/// Middleware: while a handoff has the hub frozen, refuse requests (503,
/// retry in a second: the new hub answers then); count the others, and
/// hand them the [`Gate`] (an extension: WebSockets watch it).
pub async fn gate_requests(
    axum::extract::State(gate): axum::extract::State<Gate>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    gate.inner.in_flight.fetch_add(1, Ordering::AcqRel);
    let guard = InFlight(Arc::clone(&gate.inner));
    if !gate.is_open() {
        drop(guard);
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "1")],
            format!("{FROZEN_REPLY}\n"),
        )
            .into_response();
    }
    request.extensions_mut().insert(gate.clone());
    let response = next.run(request).await;
    drop(guard);
    response
}

/// Resolves once the gate is `open` (at once when it is).
async fn gate_becomes(rx: &mut tokio::sync::watch::Receiver<bool>, open: bool) {
    loop {
        let now = *rx.borrow_and_update();
        if now == open {
            return;
        }
        if rx.changed().await.is_err() {
            // The gate outlives every listener; never reached.
            std::future::pending::<()>().await;
        }
    }
}

/// A TCP listener that accepts only while its [`Gate`] is open (a frozen
/// hub leaves connections in the backlog for its successor).
#[derive(Debug)]
pub struct GatedListener {
    inner: tokio::net::TcpListener,
    gate: Gate,
}

impl GatedListener {
    pub fn new(inner: tokio::net::TcpListener, gate: Gate) -> Self {
        Self { inner, gate }
    }

    pub fn gate(&self) -> &Gate {
        &self.gate
    }
}

impl axum::serve::Listener for GatedListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let mut open = self.gate.inner.open.subscribe();
            gate_becomes(&mut open, true).await;
            tokio::select! {
                accepted = self.inner.accept() => match accepted {
                    Ok(pair) => return pair,
                    Err(e) => {
                        if !matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::ConnectionReset
                        ) {
                            eprintln!("fw hub: accept error: {e}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                },
                () = gate_becomes(&mut open, false) => {}
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}
