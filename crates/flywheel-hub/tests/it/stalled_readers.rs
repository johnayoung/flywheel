use crate::support;

use flywheel_hub::{Hub, HubOptions, ServerOptions, serve};
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SEND_TIMEOUT: Duration = Duration::from_secs(1);
const SMALL_BUFFER: u32 = 4096;

type Ws = WebSocketStream<TcpStream>;

struct TestHub {
    _dir: tempfile::TempDir,
    addr: SocketAddr,
    token: String,
    hub: Arc<Hub>,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl TestHub {
    async fn start(machines: &[(&str, String)]) -> Self {
        flywheel_hub::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        if !machines.is_empty() {
            let records: Vec<Value> = machines
                .iter()
                .map(|(name, url)| json!({ "name": name, "url": url, "credential": "c", "added": 0 }))
                .collect();
            std::fs::write(
                state.join("machines.json"),
                json!({ "machines": records }).to_string(),
            )
            .unwrap();
        }
        let mut options = HubOptions::new(state);
        options.default_shell = vec!["/bin/sh".into()];
        let hub = support::open_hub(options);
        let token = hub.token().expose().to_owned();
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(SMALL_BUFFER).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(64).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            Arc::clone(&hub),
            ServerOptions {
                ws_send_timeout: Some(SEND_TIMEOUT),
                ..ServerOptions::default()
            },
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            _dir: dir,
            addr,
            token,
            hub,
            stop: Some(stop),
            server: Some(server),
        }
    }

    async fn ws(&self, path: &str, small: bool) -> Ws {
        let socket = TcpSocket::new_v4().unwrap();
        if small {
            socket.set_recv_buffer_size(SMALL_BUFFER).unwrap();
        }
        let stream = socket.connect(self.addr).await.unwrap();
        let mut request = format!("ws://{}{path}", self.addr)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        tokio_tungstenite::client_async(request, stream)
            .await
            .unwrap()
            .0
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        reqwest::Client::new()
            .post(format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        timeout(Duration::from_secs(15), self.server.take().unwrap())
            .await
            .expect("server shut down in time")
            .unwrap()
            .unwrap();
    }
}

async fn write_until<S>(
    sink: &mut S,
    message: Message,
    done: impl Future<Output = ()>,
    within: Duration,
    kept: &str,
) -> usize
where
    S: Sink<Message> + Unpin,
{
    tokio::pin!(done);
    let give_up = tokio::time::sleep(within);
    tokio::pin!(give_up);
    let mut wrote = 0;
    let mut open = true;
    loop {
        tokio::select! {
            () = &mut done => return wrote,
            () = &mut give_up => panic!("{kept} ({wrote} messages written in {within:?})"),
            sent = timeout(Duration::from_millis(300), sink.send(message.clone())), if open => {
                match sent {
                    Ok(Ok(())) => wrote += 1,
                    Ok(Err(_)) => open = false,
                    Err(_) => {}
                }
            }
        }
    }
}

async fn ends_within(ws: &mut Ws, within: Duration) -> usize {
    let deadline = Instant::now() + within;
    let mut left = 0;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match timeout(wait, ws.next()).await {
            Err(_) => panic!("still open after {within:?} ({left} messages read)"),
            Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return left,
            Ok(Some(Ok(_))) => left += 1,
        }
    }
}

async fn next_of(ws: &mut Ws, kind: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match timeout(wait, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                if value["type"] == kind {
                    return value;
                }
            }
            Ok(Some(Ok(_))) => {}
            other => panic!("no {kind:?} message: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_events_reader_is_dropped_and_frees_its_viewer() {
    let hub = TestHub::start(&[]).await;
    let mut healthy = hub.ws("/api/events?client=healthy", false).await;
    next_of(&mut healthy, "snapshot").await;
    let mut stalled = hub.ws("/api/events?client=stalled", true).await;
    stalled
        .send(Message::text(
            json!({ "type": "view", "session_id": null, "present": true }).to_string(),
        ))
        .await
        .unwrap();
    let present = |hub: &TestHub| {
        hub.hub
            .activity()
            .last_active("stalled")
            .is_some_and(|at| chrono::Utc::now() - at < chrono::Duration::milliseconds(200))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !present(&hub) {
        assert!(Instant::now() < deadline, "the view never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let gone = async {
        while present(&hub) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let wrote = write_until(
        &mut stalled,
        Message::text("?"),
        gone,
        Duration::from_secs(60),
        "the stalled reader was kept",
    )
    .await;
    assert!(wrote > 0);
    let repo = hub._dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let made = hub
        .post(
            "/api/workspaces",
            json!({ "name": "after", "folders": [repo] }),
        )
        .await;
    assert!(made["id"].is_string(), "{made}");
    next_of(&mut healthy, "sessions").await;
    ends_within(&mut stalled, Duration::from_secs(10)).await;
    hub.shutdown().await;
}

#[derive(Debug)]
enum Seen {
    Ended { path: String, wrote: usize },
}

async fn stand_in_machine(
    mut listen: mpsc::Receiver<()>,
) -> (String, mpsc::UnboundedReceiver<Seen>) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(SMALL_BUFFER).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(16).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen, seen_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut deaf: Vec<(String, Ws)> = Vec::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { return };
                    let mut path = String::new();
                    let ws = tokio_tungstenite::accept_hdr_async(
                        stream,
                        |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                         response| {
                            path = request.uri().path().to_owned();
                            Ok(response)
                        },
                    )
                    .await
                    .unwrap();
                    if path == "/api/deaf" {
                        deaf.push((path, ws));
                        continue;
                    }
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let (mut tx, mut rx) = ws.split();
                        let mut wrote = 0;
                        let frame = Message::binary(vec![b'x'; 16 * 1024]);
                        loop {
                            tokio::select! {
                                sent = tx.send(frame.clone()) => {
                                    if sent.is_err() { break; }
                                    wrote += 1;
                                }
                                read = rx.next() => match read {
                                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                                    Some(Ok(_)) => {}
                                },
                            }
                        }
                        let _ = seen.send(Seen::Ended { path, wrote });
                    });
                }
                Some(()) = listen.recv() => {
                    for (path, mut ws) in deaf.drain(..) {
                        let seen = seen.clone();
                        tokio::spawn(async move {
                            while let Some(Ok(message)) = ws.next().await {
                                if message.is_close() { break; }
                            }
                            let _ = seen.send(Seen::Ended { path, wrote: 0 });
                        });
                    }
                }
            }
        }
    });
    (url, seen_rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_machine_proxy_drops_a_stalled_side_either_way() {
    let (listen, listen_rx) = mpsc::channel(1);
    let (url, mut seen) = stand_in_machine(listen_rx).await;
    let hub = TestHub::start(&[("box", url)]).await;

    let mut healthy = hub.ws("/m/box/api/flood", false).await;
    let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (stop_reading, mut stopped) = oneshot::channel::<()>();
    let reader = tokio::spawn({
        let frames = Arc::clone(&frames);
        async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => return Ok(healthy),
                    next = healthy.next() => match next {
                        Some(Ok(Message::Binary(_))) => {
                            frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        Some(Ok(_)) => {}
                        other => return Err(format!("the healthy relay ended: {other:?}")),
                    },
                }
            }
        }
    });
    let mut stalled = hub.ws("/m/box/api/flood", true).await;
    let ended = timeout(SEND_TIMEOUT * 6, seen.recv())
        .await
        .expect("the stalled relay was kept")
        .unwrap();
    let Seen::Ended { path, wrote } = ended;
    assert_eq!(path, "/api/flood");
    assert!(wrote > 0);
    let at = frames.load(std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(SEND_TIMEOUT * 2).await;
    let after = frames.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        after > at + 10,
        "the healthy relay goes on: {at} -> {after}"
    );
    ends_within(&mut stalled, Duration::from_secs(10)).await;
    let _ = stop_reading.send(());
    let healthy = reader.await.unwrap().unwrap();
    assert!(
        seen.try_recv().is_err(),
        "only the stalled relay's machine connection ended"
    );
    drop(healthy);
    assert!(matches!(
        timeout(Duration::from_secs(10), seen.recv()).await,
        Ok(Some(Seen::Ended { .. }))
    ));

    let (mut to_machine, mut from_machine) = hub.ws("/m/box/api/deaf", false).await.split();
    let lost = async {
        loop {
            match from_machine.next().await {
                Some(Ok(Message::Close(frame))) => {
                    assert_eq!(frame.map(|f| u16::from(f.code)), Some(1011));
                    return;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            }
        }
    };
    let wrote = write_until(
        &mut to_machine,
        Message::binary(vec![b'y'; 16 * 1024]),
        lost,
        Duration::from_secs(60),
        "the relay to a deaf machine was kept",
    )
    .await;
    assert!(wrote > 0);
    listen.send(()).await.unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(10), seen.recv()).await,
        Ok(Some(Seen::Ended { .. }))
    ));
    hub.shutdown().await;
}
