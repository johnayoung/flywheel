use super::Peer;
use super::slots::{Admission, Phase, Slots, UNAUTH_PER_CLIENT, unauthenticated_cap};
use super::tls_listen::{Sniffed, TlsAccept, Transport};
use crate::gate::GatedListener;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::net::IpAddr;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, RawSocket};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tower::ServiceExt;

pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const CLOSE_GRACE: Duration = Duration::from_secs(10);
const EVICTED_GRACE: Duration = Duration::from_millis(250);
const SETTLE: Duration = Duration::from_millis(100);
const MIN_CONNECTIONS: usize = 16;
const MAX_CONNECTIONS: usize = 1024;

#[cfg(unix)]
pub fn connection_cap() -> usize {
    let soft = fd_limit().map_or(1024, |(soft, _)| soft);
    usize::try_from(soft / 4)
        .unwrap_or(MAX_CONNECTIONS)
        .clamp(MIN_CONNECTIONS, MAX_CONNECTIONS)
}

#[cfg(windows)]
pub fn connection_cap() -> usize {
    MAX_CONNECTIONS
}

#[cfg(unix)]
fn fd_limit() -> Option<(libc::rlim_t, libc::rlim_t)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one rlimit through a valid pointer.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    (rc == 0).then_some((limit.rlim_cur, limit.rlim_max))
}

#[cfg(unix)]
pub fn raise_fd_limit() {
    let Some((soft, hard)) = fd_limit() else {
        return;
    };
    if soft >= hard {
        return;
    }
    let limit = libc::rlimit {
        rlim_cur: hard,
        rlim_max: hard,
    };
    // SAFETY: setrlimit reads one rlimit through a valid pointer.
    let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
}

#[cfg(unix)]
fn bytes_waiting(fd: RawFd) -> bool {
    let mut byte = 0u8;
    // SAFETY: recv peeks at most one byte into a valid buffer, without
    // blocking or consuming it.
    let n = unsafe {
        libc::recv(
            fd,
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n > 0
}

#[cfg(windows)]
fn bytes_waiting(socket: RawSocket) -> bool {
    use windows_sys::Win32::Networking::WinSock::{MSG_PEEK, SOCKET, recv};
    let Ok(socket) = SOCKET::try_from(socket) else {
        return false;
    };
    let mut byte = 0u8;
    // SAFETY: recv peeks at most one byte into a valid buffer; the
    // connection task owns the socket, so it is open.
    let n = unsafe { recv(socket, &raw mut byte, 1, MSG_PEEK) };
    n > 0
}

async fn closed(close: &mut watch::Receiver<bool>) {
    let _ = close.wait_for(|closing| *closing).await;
}

pub async fn run(
    mut listener: GatedListener,
    app: Router,
    cap: usize,
    trusted_proxies: Vec<IpAddr>,
    tls: Option<TlsAccept>,
    shutdown: impl Future<Output = ()> + Send + 'static,
    closing: watch::Sender<bool>,
) {
    let slots = Arc::new(Slots::new(cap, unauthenticated_cap(cap), UNAUTH_PER_CLIENT));
    let gate = listener.gate().clone();
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);
    let mut shutdown = pin!(shutdown);
    loop {
        let (stream, remote) = tokio::select! {
            accepted = axum::serve::Listener::accept(&mut listener) => accepted,
            () = &mut shutdown => break,
        };
        let ip = remote.ip().to_canonical();
        let local = stream.local_addr().ok();
        let named_later = ip.is_loopback()
            || trusted_proxies.contains(&ip)
            || local.is_some_and(|l| l.ip().to_canonical() == ip);
        let conn = slots.admit((!named_later).then_some(ip));
        let peer = Peer { remote, local };
        let admission = Admission::new(Arc::clone(&slots), Arc::clone(&conn));
        let request_slots = Arc::clone(&slots);
        let request_conn = Arc::clone(&conn);
        #[cfg(unix)]
        let fd = stream.as_raw_fd();
        #[cfg(windows)]
        let fd = stream.as_raw_socket();
        let (stream, secure) = Sniffed::new(stream, tls.clone());
        let service = app
            .clone()
            .map_request(move |mut request: hyper::Request<Incoming>| {
                request_slots.request_started(&request_conn);
                request.extensions_mut().insert(ConnectInfo(peer));
                request.extensions_mut().insert(admission.clone());
                request.extensions_mut().insert(Transport {
                    tls: secure.get().copied().unwrap_or(false),
                });
                request.map(Body::new)
            });
        let mut close = closing.subscribe();
        let gate = gate.clone();
        let slots = Arc::clone(&slots);
        let done = done_tx.clone();
        let accepted = Instant::now();
        tokio::spawn(async move {
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT);
            let mut served = pin!(
                builder
                    .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service))
                    .with_upgrades()
            );
            let mut grace = None;
            loop {
                let (phase, mut deadline) = conn.standing();
                match phase {
                    Phase::Closed => break,
                    Phase::Evicted => match grace {
                        Some(until) => deadline = until,
                        None => {
                            let now = Instant::now();
                            deadline = if conn.has_head() || bytes_waiting(fd) {
                                now + EVICTED_GRACE
                            } else if now < accepted + SETTLE {
                                accepted + SETTLE
                            } else {
                                break;
                            };
                            grace = Some(deadline);
                        }
                    },
                    Phase::Pending | Phase::Main | Phase::Viewer => {}
                }
                let pending = !matches!(phase, Phase::Main | Phase::Viewer);
                tokio::select! {
                    _ = served.as_mut() => break,
                    () = closed(&mut close) => {
                        if !slots.close_if_pending(&conn) {
                            served.as_mut().graceful_shutdown();
                            let _ = served.as_mut().await;
                        }
                        break;
                    }
                    () = gate.frozen(), if pending => {
                        slots.close_if_pending(&conn);
                    }
                    () = tokio::time::sleep_until(deadline), if pending => {
                        slots.close_if_pending(&conn);
                    }
                    () = conn.wake.notified() => {}
                }
            }
            slots.release(&conn);
            drop(done);
        });
    }
    drop(listener);
    let _ = closing.send(true);
    drop(done_tx);
    let _ = tokio::time::timeout(CLOSE_GRACE, done_rx.recv()).await;
}
