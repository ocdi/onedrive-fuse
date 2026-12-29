//! Graph uses Socket.IO v4 over a direct Engine.IO WebSocket. Only the
//! notification event matters; all file data comes from the delta feed.
use super::{Connection, Drive, RetryAfter, Wake, now};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream, connect_async_with_config,
    tungstenite::{Error, Message, protocol::WebSocketConfig},
};
use url::Url;

impl Wake {
    pub(super) fn throttle(&self, delay: Duration) {
        let mut state = self.state.lock();
        state.throttled_until = state.throttled_until.max(now().saturating_add(delay));
        state.pending = true;
        self.changed.notify_all();
    }

    fn connection(&self, next: Connection) {
        let mut state = self.state.lock();
        // Close both gaps: changes before subscription and changes in flight
        // when the socket died. Failed discovery alone needs no extra poll.
        if next == Connection::Connected || state.connection == Connection::Connected {
            state.pending = true;
            self.changed.notify_all();
        }
        state.connection = next;
    }

    fn notification(&self) {
        let mut state = self.state.lock();
        if !state.pending {
            state.pending = true;
            self.changed.notify_all();
        }
    }

    fn wait_to_connect(&self, earliest: Duration) -> bool {
        let mut state = self.state.lock();
        while !state.stopping {
            // Serialize discovery with the whole delta round, including
            // authorization, HTTP retries and pagination. Only a successful
            // delta round clears the shared Graph throttle.
            if state.disconnected
                || matches!(state.phase, super::Phase::Checking)
                || !state.throttled_until.is_zero()
            {
                self.changed.wait(&mut state);
                continue;
            }
            let left = earliest.max(state.socket_retry_at).saturating_sub(now());
            if left.is_zero() {
                state.discovering = true;
                return true;
            }
            self.changed
                .wait_for(&mut state, left.min(Duration::from_secs(5)));
        }
        false
    }

    fn discovered(&self) {
        let mut state = self.state.lock();
        state.discovering = false;
        if matches!(state.phase, super::Phase::Checking) {
            self.changed.notify_all();
        }
    }
}

pub(super) struct Listener {
    worker: JoinHandle<()>,
    done: std::sync::mpsc::Receiver<()>,
}

impl Listener {
    pub(super) fn finish(self) {
        // A blocking discovery GET can outlive the mount by up to its five
        // second timeout. It cannot renew credentials or open a socket after stop.
        if self.done.recv_timeout(Duration::from_secs(1)).is_ok() {
            let _ = self.worker.join();
        }
    }
}

pub(super) fn start(drive: Arc<dyn Drive>, wake: Arc<Wake>) -> Option<Listener> {
    let signal = wake.clone();
    let (tx, done) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("onedrive-notifications".into())
        .spawn(move || {
            listen(&*drive, &signal);
            signal.connection(Connection::Unsupported);
            let _ = tx.send(());
        })
        .map(|worker| Listener { worker, done })
        .map_err(|_| wake.connection(Connection::Unsupported))
        .ok()
}

fn listen(drive: &dyn Drive, wake: &Wake) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut delay = Duration::ZERO;
    while wake.wait_to_connect(now() + delay) {
        let started = now();
        let result = drive.notification_url();
        if let Err(e) = &result
            && let Some(after) = e.downcast_ref::<RetryAfter>()
        {
            wake.throttle(after.0);
        }
        wake.discovered();
        match result {
            Ok(None) => break,
            Ok(Some(url)) => {
                let Some((endpoint, namespace)) = endpoint(&url) else {
                    break;
                };
                // Cancel even a stalled TLS handshake or write on unmount.
                runtime.block_on(run_until_stopped(endpoint, namespace, wake));
            }
            Err(_) => {}
        }
        if wake.state.lock().connection == Connection::Connected
            && now() - started >= Duration::from_secs(60)
        {
            delay = Duration::ZERO;
        }
        wake.connection(Connection::Fallback);
        delay = reconnect_delay(delay);
    }
    runtime.shutdown_background();
}

fn reconnect_delay(previous: Duration) -> Duration {
    (previous * 2).clamp(Duration::from_secs(5), Duration::from_secs(300))
}

async fn run_until_stopped(endpoint: Url, namespace: String, wake: &Wake) {
    let mut session = std::pin::pin!(connect(endpoint, namespace, wake));
    loop {
        {
            let state = wake.state.lock();
            if state.stopping || state.disconnected {
                break;
            }
        }
        let before = now();
        if timeout(Duration::from_millis(500), &mut session)
            .await
            .is_ok()
            || now() - before > Duration::from_secs(2)
        {
            break;
        }
    }
}

// As in io(notificationUrl), the URL path is the namespace, not the
// transport path. Preserve the signed query and never forward a Graph bearer.
fn endpoint(raw: &str) -> Option<(Url, String)> {
    let mut url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path().contains(',')
    {
        return None;
    }
    let namespace = match url.path() {
        "/" => String::new(),
        path => format!("{path},"),
    };
    url.set_scheme("wss").ok()?;
    url.set_path("/socket.io/");
    url.query_pairs_mut()
        .append_pair("EIO", "4")
        .append_pair("transport", "websocket");
    Some((url, namespace))
}

async fn connect(url: Url, namespace: String, wake: &Wake) {
    let config = WebSocketConfig::default()
        .max_message_size(Some(1024 * 1024))
        .max_frame_size(Some(1024 * 1024));
    let open = connect_async_with_config(url.as_str(), Some(config), false);
    match timeout(Duration::from_secs(10), open).await {
        Ok(Ok((socket, _))) => {
            session(socket, &namespace, wake).await;
        }
        Ok(Err(Error::Http(response))) if matches!(response.status().as_u16(), 429 | 503) => {
            let delay = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(crate::graph::retry_after)
                .unwrap_or(30);
            // The socket host is separate from Graph. Keep polling the drive.
            wake.state.lock().socket_retry_at = now().saturating_add(Duration::from_secs(delay));
        }
        _ => {}
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Heartbeat {
    ping_interval: u64,
    ping_timeout: u64,
}

async fn session<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    namespace: &str,
    wake: &Wake,
) -> Option<()> {
    let mut deadline = now() + Duration::from_secs(10);
    let mut heartbeat = None;
    let mut connected = false;
    loop {
        let remaining = deadline.checked_sub(now())?;
        let frame = timeout(remaining, socket.next()).await.ok()??.ok()?;
        let text = match frame {
            Message::Text(s) => s,
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return None,
        };
        if heartbeat.is_none() {
            let h: Heartbeat = serde_json::from_str(text.strip_prefix('0')?).ok()?;
            heartbeat = Some(
                Duration::from_millis(h.ping_interval.checked_add(h.ping_timeout)?)
                    .min(Duration::from_secs(120)),
            );
            timeout(
                deadline.checked_sub(now())?,
                socket.send(Message::text(format!("40{namespace}"))),
            )
            .await
            .ok()?
            .ok()?;
        } else if text == "2" {
            timeout(
                deadline.checked_sub(now())?,
                socket.send(Message::text("3")),
            )
            .await
            .ok()?
            .ok()?;
            if connected {
                deadline = now() + heartbeat?;
            }
        } else if !connected {
            let ack = text.strip_prefix("40")?.strip_prefix(namespace)?;
            if !ack.is_empty() && !ack.starts_with('{') {
                return None;
            }
            connected = true;
            deadline = now() + heartbeat?;
            wake.connection(Connection::Connected);
        } else {
            // Disconnect, expired subscription or protocol error: rediscover.
            let payload = text.strip_prefix("42")?.strip_prefix(namespace)?;
            let event: serde_json::Value = serde_json::from_str(payload).ok()?;
            if event.get(0)?.as_str()? == "notification" {
                wake.notification();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as D;
    use tokio_tungstenite::tungstenite::accept;

    #[test]
    fn transport_keeps_signed_query_and_uses_namespace() {
        let (url, ns) = endpoint("https://example.invalid/a/b?key=a%2Fb%3D").unwrap();
        assert_eq!(
            url.as_str(),
            "wss://example.invalid/socket.io/?key=a%2Fb%3D&EIO=4&transport=websocket"
        );
        assert_eq!(ns, "/a/b,");
        assert_eq!(endpoint("https://example.invalid/").unwrap().1, "");
        assert!(endpoint("http://example.invalid/").is_none());
        assert!(endpoint("https://user@example.invalid/").is_none());
    }

    #[test]
    fn idle_comparison_and_missed_notification_reconciliation() {
        let secs = D::from_secs;
        let mut state = super::super::State::default();
        let poll = state.schedule(secs(30), D::ZERO, None, D::ZERO);
        state.connection = Connection::Connected;
        let reconcile = state.schedule(secs(30), D::ZERO, None, D::ZERO);
        assert_eq!((3600 / poll.as_secs(), 3600 / reconcile.as_secs()), (12, 4));
        assert_eq!(state.schedule(secs(30), D::ZERO, None, secs(900)), D::ZERO);
        // An edit one second after a completed check, with immediate delivery.
        state.pending = true;
        assert_eq!(state.schedule(secs(30), D::ZERO, None, secs(1)), D::ZERO);
        assert_eq!(poll - secs(1), secs(299));
    }

    #[test]
    fn burst_during_check_survives_retry_and_disconnect_restores_polling() {
        let secs = D::from_secs;
        let wake = Wake::default();
        wake.connection(Connection::Connected);
        assert!(wake.wait(secs(30), now().saturating_sub(secs(2)), None));
        for _ in 0..100 {
            wake.notification();
        }
        {
            let mut state = wake.state.lock();
            assert_eq!(
                state.schedule(secs(30), secs(10), Some(secs(60)), secs(11)),
                secs(59)
            );
            state.throttled_until = secs(100);
            assert_eq!(state.schedule(secs(30), secs(10), None, secs(11)), secs(89));
            state.throttled_until = D::ZERO;
        }
        assert!(wake.wait(secs(30), now().saturating_sub(secs(2)), None));
        assert!(!wake.state.lock().pending);
        wake.connection(Connection::Fallback);
        assert!(wake.state.lock().pending);
        assert!(wake.wait(secs(30), now().saturating_sub(secs(2)), None));
        assert_eq!(
            wake.state
                .lock()
                .schedule(secs(30), secs(10), None, secs(10)),
            secs(300)
        );
        assert!(wake.report().unwrap().contains("disconnected; polling"));
    }

    #[test]
    fn discovery_cannot_interrupt_delta_pages_or_replays_after_a_throttle() {
        let wake = Wake::default();
        wake.state.lock().phase = super::super::Phase::Waiting(D::from_secs(5));
        assert!(wake.wait_to_connect(now()));
        wake.throttle(D::ZERO);
        wake.discovered();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                if wake.wait_to_connect(now()) {
                    tx.send(()).unwrap();
                    wake.discovered();
                    wake.stop();
                }
            });
            assert!(rx.recv_timeout(D::from_millis(20)).is_err());
            assert!(wake.wait(
                D::from_secs(30),
                now().saturating_sub(D::from_secs(2)),
                Some(D::ZERO)
            ));
            // Discovery stays blocked during the entire round.
            assert!(rx.recv_timeout(D::from_millis(20)).is_err());
            assert!(!wake.wait(D::from_secs(30), now(), None));
            rx.try_recv().unwrap();
        });
    }

    #[test]
    fn shutdown_does_not_wait_for_stalled_discovery() {
        let (tx, done) = std::sync::mpsc::channel();
        let (release, stall) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = stall.recv_timeout(D::from_secs(5));
            let _ = tx.send(());
        });
        let before = now();
        Listener { worker, done }.finish();
        release.send(()).unwrap();
        assert!(now() - before < D::from_secs(2));
    }

    #[test]
    fn socket_throttling_leaves_adaptive_polling_active() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("ws://{}/socket.io/", server.local_addr().unwrap())).unwrap();
        let wake = Wake::default();
        let start = now();
        thread::scope(|s| {
            s.spawn(|| {
                let (mut stream, _) = server.accept().unwrap();
                assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
                stream
                    .write_all(
                        b"HTTP/1.1 429 Busy\r\nRetry-After: 600\r\nContent-Length: 0\r\n\r\n",
                    )
                    .unwrap();
            });
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_until_stopped(url, String::new(), &wake));
        });
        wake.connection(Connection::Fallback);
        let mut state = wake.state.lock();
        assert!(state.socket_retry_at >= start + D::from_secs(600));
        state.last_request = Some(start);
        assert_eq!(
            state.schedule(D::from_secs(30), start, None, start),
            D::from_secs(5)
        );
    }

    #[test]
    fn reconnect_is_bounded_and_shutdown_interrupts_retry_after() {
        let mut delay = D::ZERO;
        for seconds in [5, 10, 20, 40, 80, 160, 300, 300] {
            delay = reconnect_delay(delay);
            assert_eq!(delay, D::from_secs(seconds));
        }
        let wake = Wake::default();
        wake.throttle(D::from_secs(600));
        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| tx.send(wake.wait_to_connect(now())).unwrap());
            assert!(rx.recv_timeout(D::from_millis(20)).is_err());
            wake.stop();
            assert!(!rx.recv_timeout(D::from_secs(1)).unwrap());
        });
    }

    #[test]
    fn loopback_notification_heartbeat_expiry_network_loss_and_shutdown() {
        for reason in ["expiry", "eof", "stop", "heartbeat"] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url =
                Url::parse(&format!("ws://{}/socket.io/", server.local_addr().unwrap())).unwrap();
            let wake = Wake::default();
            thread::scope(|s| {
                let worker = s.spawn(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(run_until_stopped(url, "/drive,".into(), &wake));
                });
                let (tcp, _) = server.accept().unwrap();
                tcp.set_read_timeout(Some(D::from_secs(3))).unwrap();
                let mut server = accept(tcp).unwrap();
                let period = if reason == "heartbeat" { 250 } else { 25000 };
                server
                    .send(Message::text(format!(
                        r#"0{{"pingInterval":{period},"pingTimeout":100}}"#
                    )))
                    .unwrap();
                assert_eq!(server.read().unwrap(), Message::text("40/drive,"));
                server
                    .send(Message::text(r#"40/drive,{"sid":"test"}"#))
                    .unwrap();
                server.send(Message::text("2")).unwrap();
                assert_eq!(server.read().unwrap(), Message::text("3"));
                assert!(wake.report().unwrap().contains("Notifications: connected"));
                wake.state.lock().pending = false;
                for _ in 0..10 {
                    server
                        .send(Message::text(r#"42/drive,["notification",{}]"#))
                        .unwrap();
                }
                server.send(Message::text("2")).unwrap();
                assert_eq!(server.read().unwrap(), Message::text("3"));
                assert!(wake.state.lock().pending);
                let before = now();
                match reason {
                    "expiry" => server.send(Message::text("41/drive,")).unwrap(),
                    "eof" => drop(server),
                    "stop" => wake.stop(),
                    _ => {}
                }
                worker.join().unwrap();
                assert!(now() - before < D::from_secs(2));
            });
        }
    }
}
