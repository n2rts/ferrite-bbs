//! The web interface: log in; list, filter, and page through areas; search
//! everything; read with previous/next, reply, and kill (as the BBS allows);
//! send; mark an area read; settings (registration, password, SSH keys). For
//! sysops: the station's overview, partners, and forwarding sessions
//! (`dashboard.rs`, charts drawn as SVG in `charts.rs`), the hold queue,
//! accounts and roles, and the forward queue. Plus
//! `/health` for monitoring, and an Atom feed per area at `/feed/{area}`.
//!
//! Server-rendered HTML, one stylesheet and one script of its own
//! (`static/app.css`, and `static/app.js`, which only adds to pages that
//! work without it), and no inline styles or scripts: every response carries a Content-Security-
//! Policy that allows neither (`ui.rs`). Everything shown is escaped.
//! Sessions are a random token in an `HttpOnly`, `SameSite=Strict` cookie;
//! the viewer's theme is a cookie of its own. Accounts and passwords are
//! the BBS's. Feed readers can't use the login form, so feeds
//! also take HTTP Basic authentication: serve them over HTTPS (`listen_tls`)
//! when they leave 44net.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Form, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use ferrite_config::Cidr;
use ferrite_mailbox::Context;
use ferrite_store::{AreaKind, ListEntry};
use serde::Deserialize;

mod account;
mod charts;
mod dashboard;
pub mod insights;
mod logs;
mod mail;
mod radio;
mod station;
mod sysop;
mod traffic;
mod ui;

const SESSION_COOKIE: &str = "ferrite_session";
const SESSION_LIFETIME: Duration = Duration::from_secs(12 * 3600);

#[derive(Debug, Clone)]
struct Login {
    user_id: i64,
    login: String,
    sysop: bool,
    can_send: bool,
    /// The `no-read` role: only their own mailbox.
    no_read: bool,
    expires: Instant,
}

/// The public station page as last drawn for one range: when, and its body.
type Drawn = tokio::sync::Mutex<Option<(Instant, String)>>;

/// Shared state for the web server.
#[derive(Clone)]
pub struct Web {
    mailbox: Arc<Context>,
    permit: ferrite_core::Live<Vec<Cidr>>,
    sessions: Arc<Mutex<HashMap<String, Login>>>,
    health: Arc<dyn Fn() -> serde_json::Value + Send + Sync>,
    /// Places for connections, and for HTTPS handshakes in progress (F124).
    connections: Arc<Admission>,
    handshakes: Arc<Admission>,
    /// What only the daemon knows, for the station pages; none in tests
    /// that don't need it.
    insights: Option<Arc<dyn insights::Insights>>,
    /// `[web] public_station`: the station page without a login.
    public_station: ferrite_core::Live<bool>,
    /// The public station page's body for each range (in `Range::ALL`'s
    /// order), and when it was drawn; each locked while it's drawn, so
    /// visitors at once share one drawing.
    public_cache: Arc<[Drawn; traffic::Range::ALL.len()]>,
}

use ferrite_core::admission::{Admission, Ticket};

/// Connections served at once, without [`Web::with_places`].
pub const DEFAULT_CONNECTIONS: usize = 128;
/// HTTPS handshakes in progress at once, without [`Web::with_places`].
pub const DEFAULT_HANDSHAKES: usize = 32;

impl std::fmt::Debug for Web {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Web").finish_non_exhaustive()
    }
}

impl Web {
    /// `health` supplies the `/health` body, e.g. from the daemon's registry.
    pub fn new(
        mailbox: Arc<Context>,
        permit: Vec<Cidr>,
        health: impl Fn() -> serde_json::Value + Send + Sync + 'static,
    ) -> Self {
        Self {
            mailbox,
            permit: ferrite_core::Live::new(permit),
            sessions: Arc::default(),
            health: Arc::new(health),
            connections: Admission::new("web", DEFAULT_CONNECTIONS),
            handshakes: Admission::new("https handshakes", DEFAULT_HANDSHAKES),
            insights: None,
            public_station: ferrite_core::Live::new(false),
            public_cache: Arc::default(),
        }
    }

    /// Counts connections in `connections` and HTTPS handshakes in
    /// `handshakes` (the daemon's, so `status` shows them). A connection
    /// with no place is closed as soon as it's accepted; one held until it
    /// closes, however it ends.
    pub fn with_places(mut self, connections: Arc<Admission>, handshakes: Arc<Admission>) -> Self {
        self.connections = connections;
        self.handshakes = handshakes;
        self
    }

    /// Uses `permit` as the access list, shared with whoever updates it
    /// (the daemon, on a config reload).
    pub fn with_permit(mut self, permit: ferrite_core::Live<Vec<Cidr>>) -> Self {
        self.permit = permit;
        self
    }

    /// `[web] public_station`, shared with whoever updates it (the daemon,
    /// on a config reload).
    pub fn with_public_station(mut self, public: ferrite_core::Live<bool>) -> Self {
        self.public_station = public;
        self
    }

    /// Where the station pages learn what only the running daemon knows,
    /// and ask it for a forwarding call.
    pub fn with_insights(mut self, insights: Arc<dyn insights::Insights>) -> Self {
        self.insights = Some(insights);
        self
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/", get(mail::home))
            .route("/login", post(login))
            .route("/logout", post(logout))
            .route("/area/{name}", get(mail::area))
            .route("/area/{name}/read", post(mail::read_all))
            .route("/area/{name}/{uid}", get(mail::read))
            .route("/area/{name}/{uid}/kill", post(mail::kill))
            .route("/search", get(mail::search))
            .route("/post", get(mail::post_form).post(mail::post_submit))
            .route("/sent", get(mail::sent_list))
            .route("/sent/{id}", get(mail::sent_one))
            .route("/sent/{id}/withdraw", post(mail::sent_withdraw))
            .route("/settings", get(account::settings))
            .route("/settings/profile", post(account::profile))
            .route("/settings/password", post(account::password))
            .route("/settings/keys/add", post(account::key_add))
            .route("/settings/keys/remove", post(account::key_remove))
            .route("/settings/totp/new", post(account::totp_new))
            .route("/settings/totp/confirm", post(account::totp_confirm))
            .route("/settings/totp/remove", post(account::totp_remove))
            .route("/station", get(station::station))
            .route("/sysop", get(dashboard::overview))
            .route("/sysop/partners", get(dashboard::partners_page))
            .route("/sysop/partners/{call}", get(dashboard::partner))
            .route("/sysop/partners/{call}/call", post(dashboard::call_now))
            .route("/sysop/sessions", get(dashboard::sessions_page))
            .route("/sysop/logs", get(logs::logs))
            .route("/sysop/node", get(radio::node))
            .route("/sysop/users", get(sysop::users).post(sysop::set_roles))
            .route("/sysop/users/{login}", get(sysop::account).post(sysop::save_account))
            .route("/sysop/queue", get(sysop::queue))
            .route("/sysop/queue/{id}", get(sysop::queued))
            .route("/feed/{name}", get(feed))
            .route("/sysop/held", get(sysop::held))
            .route("/sysop/held", post(sysop::held_action))
            .route("/health", get(health))
            .route("/static/{name}", get(static_file))
            .route("/theme", post(set_theme))
            .layer(middleware::from_fn_with_state(self.clone(), access))
            .with_state(self)
    }

    /// Serves on `listener` until the process ends.
    pub async fn serve(self, listener: tokio::net::TcpListener) -> std::io::Result<()> {
        self.serve_until(listener, std::future::pending()).await
    }

    /// Serves on `listener` until `stop` resolves, then finishes the
    /// requests under way and returns `Ok`.
    pub async fn serve_until(
        self,
        listener: tokio::net::TcpListener,
        stop: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let places = self.connections.clone();
        axum::serve(
            PlainListener { inner: listener, places },
            self.router()
                .layer(axum::Extension(Https(false)))
                .into_make_service_with_connect_info::<Peer>(),
        )
        .with_graceful_shutdown(stop)
        .await
    }

    /// The session a request belongs to, with the account as the database
    /// has it now: roles changed by the CLI, another listener, or another
    /// sysop apply at once, and a disabled or removed account is logged out
    /// (F84).
    async fn session(&self, headers: &HeaderMap) -> Option<Login> {
        let token = cookie(headers, SESSION_COOKIE)?;
        let cached = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            sessions.retain(|_, s| s.expires > now);
            sessions.get(&token).cloned()?
        };
        let login = cached.login.clone();
        let user = match self.mailbox.store.read(move |s| s.user_by_login(&login)).await {
            Ok(Ok(u)) => u,
            // The store didn't answer: no session, rather than stale rights.
            _ => return None,
        };
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match user.filter(|u| u.id == cached.user_id && !u.has_role("disabled")) {
            None => {
                sessions.remove(&token);
                None
            }
            Some(u) => {
                let entry = sessions.get_mut(&token)?;
                entry.sysop = u.is_sysop();
                entry.can_send = !u.has_role("no-send");
                entry.no_read = u.has_role("no-read");
                Some(entry.clone())
            }
        }
    }

    /// After a sysop changes an account's roles, its open sessions follow.
    fn refresh_sessions(&self, user_id: i64, roles: &str) {
        let has = |r: &str| roles.split(',').any(|x| x == r);
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|_, l| !(l.user_id == user_id && has("disabled")));
        for l in sessions.values_mut().filter(|l| l.user_id == user_id) {
            l.sysop = has("sysop");
            l.can_send = !has("no-send");
            l.no_read = has("no-read");
        }
    }

    async fn store<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut ferrite_store::Store) -> ferrite_store::Result<R> + Send + 'static,
    ) -> Result<R, Response> {
        match self.mailbox.store.call(f).await {
            Ok(Ok(r)) => Ok(r),
            _ => Err((StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response()),
        }
    }

    /// [`store`](Self::store) for a read, skipped if the request goes away
    /// before it starts (F123).
    async fn read_store<R: Send + 'static>(
        &self,
        f: impl FnOnce(&ferrite_store::Store) -> ferrite_store::Result<R> + Send + 'static,
    ) -> Result<R, Response> {
        match self.mailbox.store.read(f).await {
            Ok(Ok(r)) => Ok(r),
            _ => Err((StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response()),
        }
    }

    /// Serves HTTPS on `listener` with the station certificate.
    pub async fn serve_tls(
        self,
        listener: tokio::net::TcpListener,
        tls: Arc<ferrite_tls::Tls>,
    ) -> std::io::Result<()> {
        self.serve_tls_until(listener, tls, std::future::pending()).await
    }

    /// [`serve_tls`](Self::serve_tls) until `stop` resolves.
    pub async fn serve_tls_until(
        self,
        listener: tokio::net::TcpListener,
        tls: Arc<ferrite_tls::Tls>,
        stop: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let local = listener.local_addr()?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (places, handshaking) = (self.connections.clone(), self.handshakes.clone());
        // The accept loop is part of this future, not a detached task, and
        // owns the listener and the handshakes: when this future is dropped,
        // the port is free at once and handshakes in progress stop (F100).
        // Handshakes run as tasks of their own, so a slow client can't hold
        // up the others.
        let accepting = async move {
            let mut handshakes = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((sock, peer)) => {
                            // A connection's place, and a handshake's, before
                            // any work (F124). The handshake's is given back
                            // when it ends; the connection's travels with it
                            // to the server and lasts as long as it does.
                            let Some(place) = places.try_admit() else {
                                tracing::debug!(
                                    event = "https.refused_connections", %peer,
                                    "https: refused, too many connections",
                                );
                                continue;
                            };
                            let Some(shaking) = handshaking.try_admit() else {
                                tracing::debug!(
                                    event = "https.refused_handshakes", %peer,
                                    "https: refused, too many handshakes",
                                );
                                continue;
                            };
                            let (tls, tx) = (tls.clone(), tx.clone());
                            handshakes.spawn(async move {
                                let accepted = tls.accept(sock).await;
                                drop(shaking);
                                match accepted {
                                    Ok(s) => {
                                        let _ = tx.send((Ticketed { io: s, _place: place }, peer)).await;
                                    }
                                    Err(e) => tracing::debug!(
                                        event = "https.tls_handshake_failed", %peer, error = %e,
                                        "https: TLS handshake failed",
                                    ),
                                }
                            });
                        }
                        Err(e) => {
                            tracing::warn!(
                                event = "https.accept_failed", error = %e, "https: accept failed",
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    },
                    Some(_) = handshakes.join_next() => {}
                    () = tx.closed() => return,
                }
            }
        };
        let serving = axum::serve(
            TlsListener { rx, local },
            self.router()
                .layer(axum::Extension(Https(true)))
                .into_make_service_with_connect_info::<Peer>(),
        )
        .with_graceful_shutdown(stop);
        tokio::select! {
            r = serving => r,
            () = accepting => Err(std::io::Error::other("https: the accept loop ended")),
        }
    }
}

/// Whether a request came in over HTTPS: set by the listener it arrived on.
/// One-time code secrets are shown only over HTTPS.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Https(pub bool);

/// The client's address, for the access check, from either listener.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl
    axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for Peer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, TlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, PlainListener>>
    for Peer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, PlainListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// A connection with its place: given back when the connection is dropped.
#[derive(Debug)]
pub struct Ticketed<Io> {
    io: Io,
    _place: Ticket,
}

impl<Io: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Ticketed<Io> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<Io: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Ticketed<Io> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// Plain HTTP connections, each with a place; one with none is closed at
/// once (F124).
#[derive(Debug)]
pub struct PlainListener {
    inner: tokio::net::TcpListener,
    places: Arc<Admission>,
}

impl axum::serve::Listener for PlainListener {
    type Io = Ticketed<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((io, peer)) => match self.places.try_admit() {
                    Some(place) => {
                        let _ = io.set_nodelay(true);
                        return (Ticketed { io, _place: place }, peer);
                    }
                    None => tracing::debug!(
                        event = "http.refused_connections", %peer,
                        "http: refused, too many connections",
                    ),
                },
                Err(e) => {
                    tracing::warn!(event = "http.accept_failed", error = %e, "http: accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// TLS connections whose handshake has finished.
#[derive(Debug)]
pub struct TlsListener {
    rx: tokio::sync::mpsc::Receiver<(Ticketed<ferrite_tls::BoxIo>, SocketAddr)>,
    local: SocketAddr,
}

impl axum::serve::Listener for TlsListener {
    type Io = Ticketed<ferrite_tls::BoxIo>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(c) => c,
            // The accept task has ended: nothing more will arrive.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// Refuses connections from outside the permitted networks.
async fn access(
    State(web): State<Web>,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    req: Request,
    next: Next,
) -> Response {
    if !ferrite_config::permits(&web.permit.get(), peer.ip()) {
        let mut refused =
            (StatusCode::FORBIDDEN, "not permitted from this network").into_response();
        ui::security_headers(refused.headers_mut());
        return refused;
    }
    // One request's lines share a span (axum runs each connection in a
    // task of its own, out of reach of one per connection).
    use tracing::Instrument;
    let https = req.extensions().get::<Https>().is_some_and(|h| h.0);
    let span =
        ferrite_mailbox::connection_span(if https { "https" } else { "http" }, &peer.to_string());
    // The theme to draw the page in, and where the theme form comes back
    // to: this page, if it can be fetched again (a form's result can't).
    let cx = ui::RequestCx {
        theme: cookie(req.headers(), ui::THEME_COOKIE)
            .and_then(|t| ui::Theme::parse(&t))
            .unwrap_or_default(),
        path: match req.method() {
            &axum::http::Method::GET => {
                req.uri().path_and_query().map_or("/", |p| p.as_str()).to_string()
            }
            _ => "/".to_string(),
        },
    };
    let mut resp = ui::REQUEST.scope(cx, next.run(req)).instrument(span).await;
    ui::security_headers(resp.headers_mut());
    resp
}

/// The stylesheet and the icon.
async fn static_file(Path(name): Path<String>) -> Response {
    ui::asset(&name)
}

#[derive(Deserialize)]
struct ThemeForm {
    theme: String,
    #[serde(default)]
    back: String,
}

/// Sets the viewer's theme (a cookie; `auto` clears it), then goes back to
/// the page it was chosen on.
async fn set_theme(Form(f): Form<ThemeForm>) -> Response {
    let Some(theme) = ui::Theme::parse(&f.theme) else {
        return (StatusCode::BAD_REQUEST, "no such theme").into_response();
    };
    // Lax, not Strict: a link from elsewhere still shows the chosen theme,
    // and it grants nothing.
    let cookie = match theme {
        ui::Theme::Auto => {
            format!("{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax", ui::THEME_COOKIE)
        }
        t => format!(
            "{}={}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax",
            ui::THEME_COOKIE,
            t.as_str()
        ),
    };
    let mut resp = Redirect::to(local_path(&f.back)).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/// `back` if it's a path on this server, else the home page: a form's
/// return address can't send anyone elsewhere.
fn local_path(back: &str) -> &str {
    let local = back.starts_with('/')
        && !back.starts_with("//")
        && !back.contains('\\')
        && back.bytes().all(|b| b.is_ascii_graphic());
    if local { back } else { "/" }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
}

/// HTML-escapes text.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escapes a path segment (area names are simple, but stay safe).
fn seg(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn login_page(web: &Web, message: &str) -> Response {
    ui::login(web, message).into_response()
}

#[derive(Deserialize)]
struct LoginForm {
    login: String,
    password: String,
}

async fn login(
    State(web): State<Web>,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    Form(f): Form<LoginForm>,
) -> Response {
    let login = f.login.trim().to_uppercase();
    // The check waits a second after a refusal, to slow guessing.
    let u = match ferrite_mailbox::auth::check(&web.mailbox.store, &login, &f.password).await {
        Ok(u) => u,
        Err(ferrite_mailbox::auth::Denied::Unavailable(e)) => {
            tracing::error!(
                event = "login.store_unavailable", service = "web", %peer, login, error = %e,
                "login: can't check: the account store didn't answer",
            );
            return (StatusCode::SERVICE_UNAVAILABLE, "can't check logins just now")
                .into_response();
        }
        Err(d) => {
            ferrite_mailbox::auth::login_failed("web", &peer.to_string(), &login, d.reason());
            return login_page(&web, "Login incorrect.");
        }
    };
    let mut raw = [0u8; 32];
    if getrandom::fill(&mut raw).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "no randomness").into_response();
    }
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let session = Login {
        user_id: u.id,
        login: u.login.clone(),
        sysop: u.is_sysop(),
        can_send: !u.has_role("no-send"),
        no_read: u.has_role("no-read"),
        expires: Instant::now() + SESSION_LIFETIME,
    };
    web.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(token.clone(), session);
    tracing::info!(event = "web.logged_in", %peer, user = %u.login, "web: logged in");
    let cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_LIFETIME.as_secs()
    );
    let mut resp = Redirect::to("/").into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn logout(State(web): State<Web>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie(&headers, SESSION_COOKIE) {
        web.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&token);
    }
    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("ferrite_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"),
    );
    resp
}

/// The login from the session cookie, or else from HTTP Basic credentials
/// (for feed readers). Basic logins don't make a session.
async fn feed_login(web: &Web, headers: &HeaderMap) -> Option<Login> {
    if let Some(l) = web.session(headers).await {
        return Some(l);
    }
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, b64) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = ferrite_core::base64::decode(b64.trim())?;
    let (login, password) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
    let u = ferrite_mailbox::auth::verify(&web.mailbox.store, login, password).await?;
    Some(Login {
        user_id: u.id,
        login: u.login.clone(),
        sysop: u.is_sysop(),
        can_send: !u.has_role("no-send"),
        no_read: u.has_role("no-read"),
        expires: Instant::now(),
    })
}

/// How many messages a feed carries: the newest.
const FEED_ENTRIES: usize = 50;

/// An Atom feed (RFC 4287) of an area's newest messages, with their text.
async fn feed(State(web): State<Web>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let Some(me) = feed_login(&web, &headers).await else {
        let mut resp = (StatusCode::UNAUTHORIZED, "log in with your BBS account").into_response();
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"ferrite-bbs\""),
        );
        return resp;
    };
    let name = name.trim_end_matches(".atom").to_ascii_lowercase();
    let id = match readable(&web, &me, &name).await {
        Ok(Some(id)) => id,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such area").into_response(),
        Err(r) => return r,
    };
    let sysop = me.sysop;
    let entries = match web
        .read_store(move |s| {
            // The newest entries only, from the database (F96).
            let newest = s.list_area_page(id, 0, sysop, None, 0, FEED_ENTRIES as i64)?.entries;
            let mut out = Vec::with_capacity(newest.len());
            for e in newest {
                if let Some((e, raw)) = s.read_message(id, e.uid, 0)? {
                    out.push((e, raw.raw));
                }
            }
            Ok(out)
        })
        .await
    {
        Ok(e) => e,
        Err(r) => return r,
    };
    let host = web
        .mailbox
        .station
        .hosts
        .first()
        .cloned()
        .unwrap_or_else(|| web.mailbox.station.callsign.base().to_ascii_lowercase());
    let own = web.mailbox.station.callsign.base().to_string();
    let stamp = |e: &ListEntry| {
        e.received_at
            .or(e.date_sent)
            .and_then(|t| jiff::Timestamp::from_second(t).ok())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let updated = entries
        .first()
        .map(|(e, _)| stamp(e))
        .unwrap_or_else(|| jiff::Timestamp::UNIX_EPOCH.strftime("%Y-%m-%dT%H:%M:%SZ").to_string());
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    let _ = write!(
        x,
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n<title>{} at {}</title>\n\
         <id>tag:{},2026:area/{}</id>\n<updated>{updated}</updated>\n\
         <link rel=\"alternate\" href=\"/area/{}\"/>\n",
        xml(&name),
        xml(&own),
        xml(&host),
        xml(&name),
        seg(&name)
    );
    for (e, raw) in &entries {
        // The body only, decoded as the web reader does (F36).
        let body = ferrite_core::message::body_of(raw);
        let text = ferrite_core::message::decode_text(body).replace("\r\n", "\n");
        let _ = write!(
            x,
            "<entry>\n<title>{}</title>\n<id>tag:{},2026:area/{}/{}</id>\n\
             <updated>{}</updated>\n<author><name>{}</name></author>\n\
             <link rel=\"alternate\" href=\"/area/{}/{}\"/>\n\
             <content type=\"text\">{}</content>\n</entry>\n",
            xml(e.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)")),
            xml(&host),
            xml(&name),
            e.uid,
            stamp(e),
            xml(e.from_addr.as_deref().unwrap_or("unknown")),
            seg(&name),
            e.uid,
            xml(&text)
        );
    }
    x.push_str("</feed>\n");
    ([(header::CONTENT_TYPE, "application/atom+xml; charset=utf-8")], x).into_response()
}

/// Escapes text for XML, dropping the control characters XML 1.0 forbids.
fn xml(s: &str) -> String {
    esc(&s.chars().filter(|&c| c >= ' ' || matches!(c, '\t' | '\n' | '\r')).collect::<String>())
}

/// The area id if `me` may read it.
async fn readable(web: &Web, me: &Login, name: &str) -> Result<Option<i64>, Response> {
    let n = name.to_ascii_lowercase();
    let mine = n == me.login.to_ascii_lowercase();
    let found = web
        .read_store(move |s| -> ferrite_store::Result<Option<(i64, AreaKind)>> {
            let Some(id) = s.area_id(&n)? else { return Ok(None) };
            let kind =
                s.areas(0)?.into_iter().find(|a| a.id == id).map_or(AreaKind::Public, |a| a.kind);
            Ok(Some((id, kind)))
        })
        .await?;
    Ok(found
        .filter(|(_, kind)| me.sysop || mine || (*kind == AreaKind::Public && !me.no_read))
        .map(|(id, _)| id))
}

async fn health(State(web): State<Web>) -> Response {
    axum::Json((web.health)()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(esc("<b>\"x\" & 'y'</b>"), "&lt;b&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/b&gt;");
        assert_eq!(seg("wx-nyc"), "wx-nyc");
        assert_eq!(seg("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; ferrite_session=abc; b=2"));
        assert_eq!(cookie(&h, SESSION_COOKIE).as_deref(), Some("abc"));
        assert_eq!(cookie(&h, "nope"), None);
    }
}
