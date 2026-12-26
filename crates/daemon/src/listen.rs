//! A TCP listener shared by every service: bind, register in `status`, check
//! each connection's source network, and run the service's handler on it.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use ferrite_config::Cidr;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::registry::{ListenerInfo, ListenerState, Registry};

/// Serves `name` on `addr` until `stop` turns true. Each permitted connection is
/// shown in `status` while `handle` runs. The listener is in `status`, as
/// starting, as soon as this is called, so the daemon isn't ready until it
/// has bound (F61). Each connection runs in its own span
/// ([`ferrite_mailbox::connection_span`]), and its result is its last line.
pub fn serve<F, Fut>(
    name: &'static str,
    addr: SocketAddr,
    permit: ferrite_core::Live<Vec<Cidr>>,
    registry: Arc<Registry>,
    stop: watch::Receiver<bool>,
    handle: F,
) -> impl Future<Output = ()> + Send + 'static
where
    F: Fn(TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    registry.set_listener(ListenerInfo {
        name: name.into(),
        transport: "tcp".into(),
        address: addr.to_string(),
        state: ListenerState::Starting,
    });
    run(name, addr, permit, registry, stop, handle)
}

async fn run<F, Fut>(
    name: &'static str,
    addr: SocketAddr,
    permit: ferrite_core::Live<Vec<Cidr>>,
    registry: Arc<Registry>,
    mut stop: watch::Receiver<bool>,
    handle: F,
) where
    F: Fn(TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let record = |state| {
        registry.set_listener(ListenerInfo {
            name: name.into(),
            transport: "tcp".into(),
            address: addr.to_string(),
            state,
        })
    };
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(
                event = "daemon.listener_failed_to_start", service = name, listen = %addr,
                error = %e, "daemon: listener failed to start",
            );
            record(ListenerState::Failed { error: e.to_string() });
            return;
        }
    };
    tracing::info!(event = "daemon.listening", service = name, listen = %addr, "daemon: listening");
    record(ListenerState::Listening);
    let handle = Arc::new(handle);
    // This service's places, shared by its addresses, inside the overall
    // limit (F124). Refusals are logged once in a while, not each time.
    let places = registry.admission(name);
    let mut full = ferrite_core::trouble::Trouble::new(std::time::Duration::from_secs(600));
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    if !ferrite_config::permits(&permit.get(), peer.ip()) {
                        tracing::info!(
                            event = "daemon.connection_refused_access", service = name, %peer,
                            "daemon: connection refused by access list",
                        );
                        continue;
                    }
                    // A place before any work: held by the task, and given
                    // back however it ends.
                    let now = std::time::Instant::now();
                    let Some(ticket) = places.try_admit() else {
                        if let ferrite_core::trouble::Say::Failing { repeats, .. } = full.failed(now) {
                            tracing::warn!(
                                event = "daemon.connection_refused_limit", service = name, %peer,
                                repeats, "daemon: connection refused: too many at once ([limits])",
                            );
                        }
                        continue;
                    };
                    if let ferrite_core::trouble::Say::Recovered { after } = full.ok(now) {
                        tracing::info!(
                            event = "daemon.accepting_connections_again", service = name,
                            failed_for_secs = after.as_secs(),
                            "daemon: accepting connections again",
                        );
                    }
                    let _ = stream.set_nodelay(true);
                    let (handle, registry) = (handle.clone(), registry.clone());
                    tokio::spawn(async move {
                        use tracing::Instrument;
                        let _ticket = ticket;
                        let _guard = registry.session(name, &peer.to_string());
                        let span = ferrite_mailbox::connection_span(name, &peer.to_string());
                        let started = std::time::Instant::now();
                        let result = handle(stream, peer).instrument(span.clone()).await;
                        span.in_scope(|| log_closed(&result, started));
                    });
                }
                Err(e) => tracing::warn!(
                    event = "daemon.accept_failed", service = name, error = %e,
                    "daemon: accept failed",
                ),
            },
            _ = stop.wait_for(|s| *s) => break,
        }
    }
}

/// A connection's last line, in its span (which names the service and the
/// peer): whether it ended normally, and how long it lasted.
pub(crate) fn log_closed(result: &std::io::Result<()>, started: std::time::Instant) {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(()) => tracing::info!(
            event = "daemon.connection_closed",
            outcome = "ok",
            duration_ms,
            "daemon: connection closed",
        ),
        Err(e) => tracing::info!(
            event = "daemon.connection_closed", outcome = "failed", error = %e, duration_ms,
            "daemon: connection closed",
        ),
    }
}

/// A service with plain and implicit-TLS listeners (A33.1).
#[derive(Debug, Clone, Copy)]
pub struct Pair<'a> {
    /// The two names, e.g. `("imap", "imaps")`. They stay separate: status
    /// lists them apart, and admission limits are kept per name.
    pub names: (&'static str, &'static str),
    pub listen: &'a [SocketAddr],
    pub listen_tls: &'a [SocketAddr],
}

/// Starts every listener of `pair` with [`serve`]: `plain` runs a plain
/// connection, `secure` one whose TLS handshake has finished. Each listener
/// gets its own access list from `permit` (so reloads reach it), and errors
/// are logged under the listener's name. Greetings, STARTTLS, and commands
/// stay with the protocol's own session code.
#[allow(clippy::too_many_arguments)]
pub fn serve_pair<S, P, PF, T, TF>(
    pair: Pair<'_>,
    mut permit: impl FnMut() -> ferrite_core::Live<Vec<Cidr>>,
    tls: Option<Arc<ferrite_tls::Tls>>,
    registry: &Arc<Registry>,
    stop: &watch::Receiver<bool>,
    server: Arc<S>,
    plain: P,
    secure: T,
) where
    S: Send + Sync + 'static,
    P: Fn(Arc<S>, TcpStream, SocketAddr) -> PF + Copy + Send + Sync + 'static,
    PF: Future<Output = std::io::Result<()>> + Send + 'static,
    T: Fn(Arc<S>, ferrite_tls::BoxIo, SocketAddr) -> TF + Copy + Send + Sync + 'static,
    TF: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let (name, tls_name) = pair.names;
    for addr in pair.listen {
        let server = server.clone();
        tokio::spawn(serve(
            name,
            *addr,
            permit(),
            registry.clone(),
            stop.clone(),
            move |stream, peer| plain(server.clone(), stream, peer),
        ));
    }
    for addr in pair.listen_tls {
        let tls = tls.clone().expect("config load checks listen_tls has [tls]");
        let server = server.clone();
        tokio::spawn(serve(
            tls_name,
            *addr,
            permit(),
            registry.clone(),
            stop.clone(),
            move |stream, peer| {
                let (server, tls) = (server.clone(), tls.clone());
                async move {
                    let s = tls.accept(stream).await.map_err(|e| {
                        std::io::Error::new(e.kind(), format!("TLS handshake failed: {e}"))
                    })?;
                    secure(server, s, peer).await
                }
            },
        ));
    }
}

/// Runs a listener's serving future (bound already, and recorded as
/// listening) and records how it ended: stopped, when `stop` asked for it;
/// failed otherwise, with the error, or "stopped unexpectedly" if it just
/// returned. So `status` and readiness never show a listener as up after its
/// server has gone (F113).
pub async fn supervise<Fut>(
    registry: Arc<Registry>,
    mut info: ListenerInfo,
    serving: Fut,
    stop: watch::Receiver<bool>,
) where
    Fut: Future<Output = std::io::Result<()>>,
{
    let result = serving.await;
    let asked = *stop.borrow();
    info.state = match (result, asked) {
        (Ok(()), true) => ListenerState::Stopped,
        (Ok(()), false) => {
            tracing::error!(
                event = "daemon.listener_stopped_unexpectedly", service = %info.name,
                listen = %info.address, "daemon: listener stopped unexpectedly",
            );
            ListenerState::Failed { error: "stopped unexpectedly".into() }
        }
        (Err(e), _) => {
            tracing::error!(
                event = "daemon.listener_failed", service = %info.name, listen = %info.address,
                error = %e, "daemon: listener failed",
            );
            ListenerState::Failed { error: e.to_string() }
        }
    };
    registry.set_listener(info);
}

/// Resolves once `stop` turns true.
pub async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    // `tests/support/ports.rs` (relative to `src/listen/tests/`).
    #[path = "../../../tests/support/ports.rs"]
    mod ports;

    fn registry() -> Arc<Registry> {
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let r = Arc::new(Registry::new("test".into(), &config));
        r.startup_done();
        r
    }

    fn info(state: ListenerState) -> ListenerInfo {
        ListenerInfo {
            name: "web".into(),
            transport: "http".into(),
            address: "127.0.0.1:1".into(),
            state,
        }
    }

    fn state(r: &Registry) -> ListenerState {
        r.status().listeners[0].state.clone()
    }

    /// F113: a server that bound and then failed, or just returned, is
    /// recorded as failed, and the daemon isn't ready; one stopped on request
    /// is recorded as stopped.
    #[tokio::test]
    async fn a_listener_is_recorded_as_it_ended() {
        let (_tx, stop) = watch::channel(false);
        let r = registry();
        r.set_listener(info(ListenerState::Listening));
        assert!(r.ready());
        supervise(
            r.clone(),
            info(ListenerState::Listening),
            async { Err(std::io::Error::other("boom")) },
            stop.clone(),
        )
        .await;
        assert_eq!(state(&r), ListenerState::Failed { error: "boom".into() });
        assert!(!r.ready());

        let r = registry();
        supervise(r.clone(), info(ListenerState::Listening), async { Ok(()) }, stop.clone()).await;
        assert_eq!(state(&r), ListenerState::Failed { error: "stopped unexpectedly".into() });

        let (tx, stop) = watch::channel(false);
        let r = registry();
        tx.send(true).unwrap();
        supervise(r.clone(), info(ListenerState::Listening), async { Ok(()) }, stop).await;
        assert_eq!(state(&r), ListenerState::Stopped);
    }

    struct Writer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Writer {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Each connection's lines are in a `conn` span of its own (its number,
    /// service, and peer), and the listener ends each with one line: its
    /// outcome and how long it lasted (docs/logging.md, "Correlation").
    #[tokio::test]
    async fn each_connection_has_its_span_and_closing_line() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A process-wide subscriber: a thread's own default can miss spans
        // whose callsites other tests' threads registered first. Lines are
        // told apart by this test's service name.
        static LOG: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
            std::sync::OnceLock::new();
        let log = LOG.get_or_init(|| {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let w = log.clone();
            let subscriber =
                tracing_subscriber::fmt().json().with_writer(move || Writer(w.clone())).finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
            log
        });

        let addr = ports::free_port();
        let (_tx, stop) = watch::channel(false);
        let permit = ferrite_core::Live::new(vec!["127.0.0.0/8".parse::<Cidr>().unwrap()]);
        // A byte `x` ends normally; anything else fails.
        let handle = |mut s: TcpStream, _| async move {
            let mut b = [0u8];
            s.read_exact(&mut b).await?;
            tracing::info!(user = "Q3DEF", "mailbox: logged in");
            if b[0] == b'x' { Ok(()) } else { Err(std::io::Error::other("boom")) }
        };
        tokio::spawn(serve("span-test", addr, permit, registry(), stop, handle));
        let events = || -> Vec<serde_json::Value> {
            let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
            text.lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                .filter(|e| e["span"]["service"] == "span-test")
                .collect()
        };
        let closed = |e: &serde_json::Value| e["fields"]["message"] == "daemon: connection closed";
        for byte in *b"xy" {
            let mut c = loop {
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            };
            c.write_all(&[byte]).await.unwrap();
            let mut rest = Vec::new();
            let _ = c.read_to_end(&mut rest).await;
        }
        for _ in 0..200 {
            if events().iter().filter(|e| closed(e)).count() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let events = events();
        let mut ends: Vec<_> = events.iter().filter(|e| closed(e)).collect();
        assert_eq!(ends.len(), 2, "{events:?}");
        ends.sort_by_key(|e| e["fields"]["outcome"] != "ok");
        for (end, outcome) in ends.iter().zip(["ok", "failed"]) {
            assert_eq!(end["fields"]["outcome"], outcome);
            assert!(end["fields"]["duration_ms"].is_u64());
            assert_eq!(end["span"]["name"], "conn");
            assert!(end["span"]["peer"].as_str().unwrap().starts_with("127.0.0.1:"));
        }
        assert_eq!(ends[1]["fields"]["error"], "boom");
        assert_ne!(ends[0]["span"]["conn"], ends[1]["span"]["conn"]);
        // A line the session logged is in the same span as its end.
        for end in &ends {
            let conn = &end["span"]["conn"];
            assert!(
                events.iter().any(|e| e["fields"]["message"] == "mailbox: logged in"
                    && &e["span"]["conn"] == conn),
                "{events:?}"
            );
        }
    }
}
