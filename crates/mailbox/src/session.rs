//! A mailbox session: login, then MBL/JNOS-style commands until the user leaves.
//!
//! Command names follow the classic packet BBS conventions (`L`, `R`, `S`, `K`,
//! `A`, ...). The exact wording of prompts and listings is this project's own and
//! hasn't been compared with JNOS output yet.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrite_config::{Gateway, GatewayKind};
use ferrite_core::{Callsign, Live, LogList, MessageType};
use ferrite_routing::{Routes, Station};
use ferrite_store::{AreaKind, Hold, ListEntry, StoreHandle, User, UserRecord};

use crate::deliver::{self, Post, PostError};
use crate::terminal::Terminal;

/// The mailbox's SID. It advertises hierarchical addresses (H), message IDs (M),
/// and BIDs ($). Must match `ferrite_fwd::sid::ours(false)`.
pub const SID: &str = "[FERRITE-0.1-HM$]";
/// The SID on binary-clean connections (NET/ROM), adding FBB B1 compressed
/// forwarding (B1F). Must match `ferrite_fwd::sid::ours(true)`.
pub const SID_B1: &str = "[FERRITE-0.1-B1FHM$]";

/// Everything a session needs, shared by all sessions.
#[derive(Debug)]
pub struct Context {
    pub store: StoreHandle,
    /// The routing rules; replaced on a config reload.
    pub routes: Live<Routes>,
    pub station: Station,
    /// This station's hierarchical address, for From lines.
    pub hierarchy: Option<String>,
    /// `[mailbox]`; replaced on a config reload.
    pub config: Live<ferrite_config::Mailbox>,
    /// Sessions in progress: id -> login.
    pub online: Mutex<BTreeMap<u64, String>>,
    /// The NET/ROM node table, as last published by the node (empty without
    /// one). Shown by the `NODES` command.
    pub nodes: Mutex<Vec<NodeInfo>>,
    /// The node's AX.25 ports, as last published by it (empty without
    /// one). Shown by the `PORTS` command.
    pub ports: Mutex<Vec<PortInfo>>,
    /// The stations heard on those ports, as last published by the node.
    /// Shown by the `JHEARD` command.
    pub heard: Mutex<Vec<HeardInfo>>,
    /// Circuits out through the node, for `C`: set by whatever runs the
    /// node, once it has started (none without one).
    pub onward: Mutex<Option<Arc<dyn crate::Onward>>>,
    pub idle_timeout: Duration,
    /// Convers chat, for `CONV`.
    pub chat: Option<Arc<ferrite_convers::Hub>>,
    /// `[station] isolated`: gateways don't connect out (F118). Fixed at
    /// startup, so a reload of `[mailbox]` can't turn them back on.
    pub isolated: bool,
    next_id: AtomicU64,
}

impl Context {
    pub fn new(
        store: StoreHandle,
        routes: Arc<Routes>,
        station: Station,
        hierarchy: Option<String>,
        config: ferrite_config::Mailbox,
    ) -> Self {
        Self {
            store,
            routes: Live::from_arc(routes),
            station,
            hierarchy,
            config: Live::new(config),
            online: Mutex::new(BTreeMap::new()),
            nodes: Mutex::new(Vec::new()),
            ports: Mutex::new(Vec::new()),
            heard: Mutex::new(Vec::new()),
            onward: Mutex::new(None),
            idle_timeout: Duration::from_secs(30 * 60),
            chat: None,
            isolated: false,
            next_id: AtomicU64::new(1),
        }
    }

    /// The rules a post submitted now is routed by (see [`PostRules`]).
    ///
    /// [`PostRules`]: crate::PostRules
    pub fn post_rules(&self) -> crate::PostRules {
        crate::PostRules { routes: self.routes.get(), station: self.station.clone() }
    }

    /// Turns on `CONV`.
    pub fn with_chat(mut self, hub: Arc<ferrite_convers::Hub>) -> Self {
        self.chat = Some(hub);
        self
    }

    /// An isolated station: gateway commands are answered, but nothing
    /// connects out.
    pub fn isolated(mut self, isolated: bool) -> Self {
        self.isolated = isolated;
        self
    }

    /// The station's callsign, without SSID.
    pub fn own(&self) -> String {
        self.station.callsign.base().to_string()
    }

    /// The From address for mail a local user sends: `login@hierarchy`, or
    /// `login@CALL` without a hierarchy.
    pub fn sender_address(&self, login: &str) -> String {
        let login = login.to_ascii_lowercase();
        match &self.hierarchy {
            Some(h) => format!("{login}@{}", h.to_ascii_lowercase()),
            None => format!("{login}@{}", self.own().to_ascii_lowercase()),
        }
    }
}

/// A NET/ROM destination for the `NODES` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    pub alias: String,
    pub call: String,
    /// (neighbor, quality, obsolescence), best first.
    pub routes: Vec<(String, u8, u8)>,
}

/// One of the node's AX.25 ports, for the `PORTS` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    /// Its name in the config, the one `C port call` takes.
    pub name: String,
    pub neighbor: String,
    /// The link to the neighbor: `connected`, `disconnected`, ...
    pub link: String,
    /// When the neighbor was last heard, Unix seconds.
    pub heard: Option<i64>,
}

/// Back at the BBS after `C` or a gateway. A user who hung up as the far
/// end closed finds the connection gone here: that's no failure, and the
/// next read ends the session as a disconnect. (A hang-up the relay saw
/// ends it already, as [`UserGone`](crate::gateway::UserGone).)
async fn back_at<T: Terminal + ?Sized>(t: &mut T, own: &str) -> io::Result<()> {
    match t.write_text(&format!("\nBack at {own}.\n")).await {
        Err(e) if crate::gateway::gone(&e) => Ok(()),
        other => other,
    }
}

/// Tells the user, if their connection will take it soon, that the session
/// is ending because more was typed than `far` would take
/// ([`RELAY_QUEUE_LIMIT`](crate::gateway::RELAY_QUEUE_LIMIT)). What was
/// typed after is never read: the session ends.
async fn overflow_notice<T: Terminal + ?Sized>(t: &mut T, far: &str) {
    let limit = crate::gateway::RELAY_QUEUE_LIMIT / 1024;
    let text = format!(
        "\nMore than {limit} KiB typed ahead of {far}, which isn't taking it; disconnecting.\n"
    );
    let _ = tokio::time::timeout(crate::gateway::LAST_WORDS, t.write_text(&text)).await;
}

/// Waits for a connection out (`C`, a telnet gateway) while reading what
/// the user types: a line `A` abandons it (`None`), as does hanging up. Any
/// other line is dropped with a reminder, so it isn't run as a command, or
/// sent to the far end, once the wait is over. Enter alone is a line like
/// any other: easy to press by accident, so it doesn't abort.
async fn abortable<T: Terminal + ?Sized, F: std::future::Future>(
    t: &mut T,
    connecting: F,
) -> io::Result<Option<F::Output>> {
    tokio::pin!(connecting);
    loop {
        tokio::select! {
            // A connection that's ready wins over a line typed meanwhile.
            biased;
            done = &mut connecting => return Ok(Some(done)),
            // Cancel-safe, as Terminal requires.
            line = t.read_line() => match line? {
                None => return Ok(None),
                Some(l) if l.trim().eq_ignore_ascii_case("a") => return Ok(None),
                Some(_) => t.write_text("Still trying; A aborts.\n").await?,
            },
        }
    }
}

/// What a withdrawal says of deliveries it caught in flight: being offered
/// now, so they may go, but won't be tried again.
pub fn in_flight_words(names: &[String]) -> String {
    format!(
        "it's being sent to {} right now; if that doesn't finish, it won't be tried again.",
        names.join(", ")
    )
}

/// Where a sent message went, in words: each delivery (forwarded to a
/// partner, emailed, waiting, being sent, held, refused, failed) and each
/// area it's filed in.
pub fn sent_where(
    login: &str,
    filed: &[String],
    deliveries: &[ferrite_store::DeliveryRow],
) -> String {
    // Deliveries in the same state go together: "forwarded to Q2XYZ, Q3DEF".
    // Each state is said with names after it, and without when there are
    // none (internet mail to the message's own To).
    let mut by_state: Vec<(&str, &str, Vec<String>)> = Vec::new();
    for d in deliveries {
        let email = d.partner == ferrite_routing::SMTP_QUEUE;
        let (with, without) = match (d.state.as_str(), email) {
            ("sent", true) => ("emailed to", "emailed"),
            ("rejected", true) => {
                ("email failed for good, not retried:", "email failed for good, not retried")
            }
            ("held", true) => ("email held for", "email held"),
            ("offered", true) if !d.in_flight => (
                "email outcome unknown, no automatic retry for",
                "email outcome unknown, no automatic retry",
            ),
            ("offered", true) => ("being emailed to", "being emailed"),
            ("withdrawn", true) => ("email withdrawn:", "email withdrawn"),
            (_, true) => ("waiting to be emailed to", "waiting to be emailed"),
            ("sent", false) => ("forwarded to", ""),
            ("held", false) => ("held for", ""),
            ("declined", false) => ("declined by", ""),
            ("rejected", false) => ("refused by", ""),
            ("offered", false) => ("being forwarded to", ""),
            ("withdrawn", false) => ("withdrawn from", ""),
            (_, false) => ("waiting for", ""),
        };
        let name = if email { d.recipient.clone() } else { Some(d.partner.clone()) };
        let names = match by_state.iter_mut().find(|(w, _, _)| *w == with) {
            Some((_, _, names)) => names,
            None => {
                by_state.push((with, without, Vec::new()));
                &mut by_state.last_mut().expect("just pushed").2
            }
        };
        if let Some(name) = name.filter(|n| !names.contains(n)) {
            names.push(name);
        }
    }
    let mut out: Vec<String> = by_state
        .into_iter()
        .map(|(with, without, names)| match names.is_empty() {
            true => without.to_string(),
            false => format!("{with} {}", names.join(", ")),
        })
        .collect();
    for area in filed {
        out.push(if area.eq_ignore_ascii_case(login) {
            "in your mailbox".to_string()
        } else if area.eq_ignore_ascii_case("hold") {
            "held for the sysop".to_string()
        } else {
            format!("in {area}")
        });
    }
    out.dedup();
    if out.is_empty() { "kept here".to_string() } else { out.join("; ") }
}

/// A station heard on one of the node's ports, for the `JHEARD` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeardInfo {
    pub call: String,
    pub port: String,
    /// When it was last heard, Unix seconds.
    pub last: i64,
    /// Frames heard from it.
    pub frames: u64,
}

/// How the user is identified.
#[derive(Debug, Clone)]
pub enum Identity {
    /// Ask for login and password (telnet).
    Password,
    /// The link layer already says who it is (an AX.25 or NET/ROM connect).
    Callsign(Callsign),
    /// The transport has already checked the login (SSH).
    Account(User),
}

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Bye,
    Disconnected,
    LoginFailed,
    IdleTimeout,
    /// The account was disabled or removed during the session (F125).
    Revoked,
    /// The far end sent a forwarding SID: hand the connection to the forwarder.
    Forwarding {
        login: String,
        sid: String,
    },
}

impl Ended {
    /// How it ended, for the log's `reason`.
    pub fn reason(&self) -> &'static str {
        match self {
            Ended::Bye => "bye",
            Ended::Disconnected => "disconnected",
            Ended::LoginFailed => "login failed",
            Ended::IdleTimeout => "idle timeout",
            Ended::Revoked => "account disabled or removed",
            Ended::Forwarding { .. } => "forwarding",
        }
    }
}

/// Runs one session to the end.
/// The convers call (JNOS's `convers mycall`): the caller, by callsign as a
/// radio login is, goes straight into convers chat, and the session ends
/// when they leave it.
pub async fn conference<T: Terminal>(t: &mut T, cx: &Context, caller: Callsign) -> io::Result<()> {
    let Some(hub) = cx.chat.clone() else {
        return t.write_text("There's no convers here.\n").await;
    };
    let user = match login(t, cx, Identity::Callsign(caller)).await? {
        Ok(u) => u,
        Err(_) => return Ok(()),
    };
    tracing::info!(
        event = "mailbox.logged_in", user = %user.login, peer = %t.peer(), "mailbox: logged in",
    );
    crate::chat::run(t, cx, &hub, &user, "").await?;
    t.write_text("73!\n").await
}

pub async fn run<T: Terminal>(t: &mut T, cx: &Context, identity: Identity) -> io::Result<Ended> {
    t.write_text(&format!("{} mailbox (ferrite-bbs {})\n", cx.own(), env!("CARGO_PKG_VERSION")))
        .await?;
    let via = match &identity {
        Identity::Password => Via::Telnet,
        Identity::Callsign(_) => Via::Radio,
        Identity::Account(_) => Via::Ssh,
    };
    let user = match login(t, cx, identity).await? {
        Ok(u) => u,
        Err(ended) => return Ok(ended),
    };
    let id = cx.next_id.fetch_add(1, Ordering::Relaxed);
    lock(&cx.online).insert(id, user.login.clone());
    tracing::info!(
        event = "mailbox.logged_in", user = %user.login, peer = %t.peer(), "mailbox: logged in",
    );
    // Interactive output is paged, and the transport may echo and edit lines
    // itself. A BBS logging in to forward gets neither.
    let setting = if user.has_role("bbs") {
        // A partner set for FBB's B1 over telnet is offered B1 in the SID.
        if cx.routes.get().b1_over_telnet(&user.login) && !t.binary() && t.allow_binary() {
            tracing::info!(
                event = "mailbox.b1_over_telnet", user = %user.login,
                "mailbox: B1 over telnet, FBB's way",
            );
        }
        Some(0)
    } else {
        t.interactive().await?;
        user.page_lines.map(|n| u16::try_from(n.max(0)).unwrap_or(u16::MAX))
    };
    let mut paged = crate::paging::Paged::new(t, setting, cx.idle_timeout);
    let result = Session::new(cx, user, via).run(&mut paged).await;
    lock(&cx.online).remove(&id);
    result
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

async fn read<T: Terminal>(t: &mut T, cx: &Context) -> io::Result<Result<String, Ended>> {
    match tokio::time::timeout(cx.idle_timeout, t.read_line()).await {
        Err(_) => Ok(Err(Ended::IdleTimeout)),
        Ok(Ok(None)) => Ok(Err(Ended::Disconnected)),
        Ok(Ok(Some(line))) => Ok(Ok(line)),
        Ok(Err(e)) => Err(e),
    }
}

macro_rules! line_or_end {
    ($t:expr, $cx:expr) => {
        match read($t, $cx).await? {
            Ok(l) => l,
            Err(ended) => return Ok(Err(ended)),
        }
    };
}

async fn login<T: Terminal>(
    t: &mut T,
    cx: &Context,
    identity: Identity,
) -> io::Result<Result<User, Ended>> {
    let identity = match identity {
        Identity::Account(u) => {
            touch(cx, u.id).await?;
            return Ok(Ok(u));
        }
        other => other,
    };
    if let Identity::Callsign(call) = identity {
        let login = call.without_ssid().to_string();
        return Ok(match find_or_guest(cx, &login, &call.to_string()).await? {
            Some(u) => Ok(u),
            None => {
                crate::auth::login_failed(
                    "mailbox",
                    &t.peer(),
                    &login,
                    "no account for this call, and guests aren't allowed",
                );
                t.write_text("Not permitted.\n").await?;
                Err(Ended::LoginFailed)
            }
        });
    }
    for _ in 0..3 {
        t.write_text("login: ").await?;
        let name = line_or_end!(t, cx).trim().to_string();
        if name.is_empty() {
            continue;
        }
        let login =
            name.parse::<Callsign>().map(|c| c.without_ssid().to_string()).unwrap_or(name.clone());
        let user = {
            let l = login.clone();
            cx.store.read(move |s| s.user_by_login(&l)).await.map_err(gone)?.map_err(store_err)?
        };
        let guests = cx.config.get().guest_login && name.parse::<Callsign>().is_ok();
        let mut reason = crate::auth::Denied::NoSuchAccount.reason();
        // A returning guest is let in as on the first visit, and greeted the
        // same, so the two can't be told apart.
        if let Some(u) = user.as_ref().filter(|u| guests && crate::auth::passwordless_guest(u)) {
            touch(cx, u.id).await?;
            t.write_text(GUEST_WELCOME).await?;
            return Ok(Ok(u.clone()));
        }
        if user.is_none() && guests {
            if let Some(u) = find_or_guest(cx, &login, &name).await? {
                t.write_text(GUEST_WELCOME).await?;
                return Ok(Ok(u));
            }
        } else {
            // Always ask for a password, even for an unknown, disabled, or
            // password-less account, so a login can't be probed for which of
            // those it is. Accounts without a password can't log in by telnet;
            // a link-layer connect (AX.25) still can.
            t.write_text("Password: ").await?;
            t.set_echo(false).await?;
            let pw = read(t, cx).await?;
            t.set_echo(true).await?;
            t.write_text("\n").await?;
            let pw = match pw {
                Ok(p) => p,
                Err(e) => return Ok(Err(e)),
            };
            let hash = user
                .as_ref()
                .filter(|u| !u.has_role("disabled"))
                .and_then(|u| u.password_hash.clone());
            reason = match &user {
                None => crate::auth::Denied::NoSuchAccount,
                Some(u) if u.has_role("disabled") => crate::auth::Denied::Disabled,
                Some(u) if u.password_hash.is_none() => crate::auth::Denied::NoPassword,
                Some(_) => crate::auth::Denied::WrongPassword,
            }
            .reason();
            let ok = match hash {
                Some(hash) => tokio::task::spawn_blocking(move || {
                    ferrite_store::auth::verify_password(&hash, &pw)
                })
                .await
                .unwrap_or(false),
                None => false,
            };
            if let (true, Some(u)) = (ok, user) {
                touch(cx, u.id).await?;
                return Ok(Ok(u));
            }
        }
        crate::auth::login_failed("mailbox", &t.peer(), &login, reason);
        t.write_text("Login incorrect.\n").await?;
    }
    Ok(Err(Ended::LoginFailed))
}

const GUEST_WELCOME: &str = "Welcome! You're logged in as a guest: you can read but not send.\n";

/// An existing account, or a new guest account if guests are allowed.
async fn find_or_guest(cx: &Context, login: &str, callsign: &str) -> io::Result<Option<User>> {
    let (login, callsign, guests) =
        (login.to_string(), callsign.to_string(), cx.config.get().guest_login);
    cx.store
        .call(move |s| -> ferrite_store::Result<Option<User>> {
            if let Some(u) = s.user_by_login(&login)? {
                return Ok((!u.has_role("disabled")).then_some(u));
            }
            if !guests {
                return Ok(None);
            }
            s.transaction(|tx| {
                let id = tx.upsert_user(&UserRecord {
                    login: login.clone(),
                    callsign: Some(callsign.to_uppercase()),
                    ..Default::default()
                })?;
                tx.set_roles(id, "user,no-send,guest")
            })?;
            s.user_by_login(&login)
        })
        .await
        .map_err(gone)?
        .map_err(store_err)
}

async fn touch(cx: &Context, id: i64) -> io::Result<()> {
    let now = jiff::Timestamp::now().as_second();
    cx.store
        .call(move |s| s.transaction(|tx| tx.touch_login(id, now)))
        .await
        .map_err(gone)?
        .map_err(store_err)
}

fn gone(e: ferrite_store::StoreGone) -> io::Error {
    io::Error::other(e)
}

fn store_err(e: ferrite_store::StoreError) -> io::Error {
    io::Error::other(e)
}

struct Session<'a> {
    cx: &'a Context,
    user: User,
    /// Current area name and id (the id is `None` if the area doesn't exist yet,
    /// e.g. an empty personal mailbox).
    area: String,
    area_id: Option<i64>,
    /// The message last read, as (area id, number): `SR` without a number
    /// replies to it, but only in that area (F33).
    last_read: Option<(i64, i64)>,
    /// How the session logged in.
    via: Via,
    /// The account holds the sysop role. Over radio, `user` doesn't show it
    /// until a one-time code unlocks it (see [`crate::totp`]).
    holds_sysop: bool,
    unlocked: bool,
    /// Wrong codes given to `SYSOP` in this session.
    wrong_codes: u8,
    /// What this session killed, as (area id, number): `KU` can undo those
    /// (JNOS's kills only take effect at logoff).
    killed: Vec<(i64, i64)>,
}

/// Wrong codes to `SYSOP` before the session ends.
const WRONG_CODES_PER_SESSION: u8 = 3;

/// The account as a session may use it: over radio, without sysop until a
/// one-time code unlocks it. Every check reads the session's `user`, so
/// this is the one place the difference is made.
fn effective(mut user: User, via: Via, unlocked: bool) -> User {
    if via == Via::Radio && !unlocked && user.is_sysop() {
        user.roles =
            user.roles.split(',').filter(|r| r.trim() != "sysop").collect::<Vec<_>>().join(",");
    }
    user
}

/// How a session logged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    /// A password, over telnet.
    Telnet,
    /// The link layer's callsign alone (AX.25, NET/ROM): sysop commands
    /// wait for a one-time code.
    Radio,
    /// SSH, by password or key, over an encrypted connection.
    Ssh,
}

impl Via {
    /// For the log's `via`.
    fn name(self) -> &'static str {
        match self {
            Via::Telnet => "telnet",
            Via::Radio => "radio",
            Via::Ssh => "ssh",
        }
    }
}

impl<'a> Session<'a> {
    fn new(cx: &'a Context, user: User, via: Via) -> Self {
        let area = user.login.to_ascii_lowercase();
        let holds_sysop = user.is_sysop();
        let user = effective(user, via, false);
        Self {
            cx,
            user,
            area,
            area_id: None,
            last_read: None,
            via,
            holds_sysop,
            unlocked: false,
            wrong_codes: 0,
            killed: Vec::new(),
        }
    }

    async fn store<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut ferrite_store::Store) -> ferrite_store::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        self.cx.store.call(f).await.map_err(gone)?.map_err(store_err)
    }

    /// [`store`](Self::store) for a read, skipped if the session goes away
    /// before it starts (F123).
    async fn read_store<R: Send + 'static>(
        &self,
        f: impl FnOnce(&ferrite_store::Store) -> ferrite_store::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        self.cx.store.read(f).await.map_err(gone)?.map_err(store_err)
    }

    async fn run<T: Terminal>(mut self, t: &mut T) -> io::Result<Ended> {
        t.write_text(&format!("{}\n", if t.binary() { SID_B1 } else { SID })).await?;
        self.select_area(&self.area.clone()).await?;
        // A BBS logging in to forward gets the SID and a bare prompt, as JNOS
        // gives one (seen with JNOS 2.0r-rc): no greeting, area, or menu.
        if !self.partner() {
            self.greet(t).await?;
        }

        loop {
            t.reset_paging();
            self.prompt(t).await?;
            let line = match read(t, self.cx).await? {
                Ok(l) => l,
                Err(ended) => return Ok(ended),
            };
            let line = line.trim();
            if line.starts_with('[') && line.ends_with(']') && line.contains('-') {
                return Ok(Ended::Forwarding {
                    login: self.user.login.clone(),
                    sid: line.to_string(),
                });
            }
            // As JNOS: Enter reads the next message, once one has been read
            // in this area (otherwise, as a bare CR often is over the air,
            // it's nothing).
            if line.is_empty() {
                self.read_next(t).await?;
                continue;
            }
            // The account as it is now, before each command (F125).
            match self.refresh_account(t).await? {
                Some(Flow::Continue) => continue,
                Some(Flow::End(e)) => return Ok(e),
                None => {}
            }
            match self.command(t, line).await? {
                Flow::Continue => {}
                Flow::End(e) => return Ok(e),
            }
        }
    }

    /// Takes the account as it is now (see [`crate::auth::current`]). `None`
    /// to go on with the command; `Some` to skip it (the store didn't
    /// answer) or end the session (the account was disabled or removed). If
    /// the roles changed and the current area is no longer readable, the
    /// user is moved to their own mailbox.
    async fn refresh_account<T: Terminal>(&mut self, t: &mut T) -> io::Result<Option<Flow>> {
        match crate::auth::current(&self.cx.store, &self.user).await {
            Ok(Some(fresh)) => {
                self.holds_sysop = fresh.is_sysop();
                let fresh = effective(fresh, self.via, self.unlocked);
                let changed = fresh.roles != self.user.roles;
                self.user = fresh;
                if changed {
                    tracing::info!(
                        event = "mailbox.roles_changed_in_session", user = %self.user.login,
                        roles = %self.user.roles, "mailbox: roles changed during the session",
                    );
                    let (uid, area) = (self.user.id, self.area.clone());
                    let kind = self
                        .read_store(move |s| {
                            Ok(s.areas(uid)?
                                .into_iter()
                                .find(|a| a.name.eq_ignore_ascii_case(&area))
                                .map(|a| a.kind))
                        })
                        .await?;
                    if let Some(kind) = kind
                        && !self.can_read_area(&self.area.clone(), kind)
                    {
                        let mine = self.user.login.to_ascii_lowercase();
                        self.select_area(&mine).await?;
                        t.write_text(&format!("Your access has changed: you're in {mine} now.\n"))
                            .await?;
                    }
                }
                Ok(None)
            }
            Ok(None) => {
                tracing::info!(
                    event = "mailbox.revoked", user = %self.user.login,
                    "mailbox: account disabled or removed; session ended",
                );
                t.write_text("This account is no longer active. 73.\n").await?;
                Ok(Some(Flow::End(Ended::Revoked)))
            }
            Err(_) => {
                t.write_text("Your account can't be checked just now; try again shortly.\n")
                    .await?;
                Ok(Some(Flow::Continue))
            }
        }
    }

    /// A forwarding partner's account (the `bbs` role).
    fn partner(&self) -> bool {
        self.user.has_role("bbs")
    }

    /// The greeting a person gets after login.
    async fn greet<T: Terminal>(&mut self, t: &mut T) -> io::Result<()> {
        let mine = self.unread_in_mailbox().await?;
        let mut hello = format!("Hello {}", self.user.name.as_deref().unwrap_or(&self.user.login));
        if mine > 0 {
            let _ =
                write!(hello, ", you have {mine} new message{}", if mine == 1 { "" } else { "s" });
        }
        t.write_text(&format!("{hello}.\n")).await?;
        // The areas with new mail since the last login, as JNOS's `mbox
        // newmail` lists them (not on a first login, when all of it is).
        if let Some(since) = self.user.last_login_at {
            let uid = self.user.id;
            let areas = self.read_store(move |s| s.areas_new_since(uid, since)).await?;
            let names: Vec<String> = areas
                .into_iter()
                .filter(|(name, kind)| crate::access::may_read(&self.user, name, *kind))
                .map(|(name, _)| name)
                .collect();
            if !names.is_empty() {
                t.write_text(&format!("New mail in: {}\n", names.join("  "))).await?;
            }
        }
        if let Some(motd) = self.cx.config.get().motd.as_deref().filter(|m| !m.trim().is_empty()) {
            t.write_text(&format!("{}\n", motd.trim_end())).await?;
        }
        if self.via == Via::Radio && self.holds_sysop {
            t.write_text(
                "Sysop commands are locked over radio: SYSOP and a one-time code unlock them.\n",
            )
            .await?;
        }
        self.ask_to_register(t).await
    }

    /// What a user hasn't registered, and how. A home BBS White Pages knows
    /// is offered to confirm, never saved for them: saved, it would go out in
    /// our updates as theirs.
    async fn ask_to_register<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let home = self.user.home_bbs.as_deref();
        let usable = home.and_then(crate::wp::home_address);
        let named = self.user.name.is_some();
        if let (Some(h), None) = (home, &usable) {
            t.write_text(&format!(
                "Your home BBS, {h}, isn't a BBS address. {}\n",
                crate::wp::HOME_HELP
            ))
            .await?;
        }
        let ask = match (named, usable.is_some()) {
            (true, true) => return Ok(()),
            (false, true) => "Please register your name: NAME <your name>.",
            (true, false) => "Please register your home BBS: NH <its call>.",
            (false, false) => "Please register: NAME <your name>, then NH <your home BBS>.",
        };
        t.write_text(&format!("{ask}\n")).await?;
        if usable.is_some() || !ferrite_core::Callsign::looks_like(&self.user.login) {
            return Ok(());
        }
        let call = self.user.login.clone();
        // White Pages is a hint here: without it the reminder above stands.
        if let Ok(Some(wp)) = self.read_store(move |s| s.wp_home(&call)).await
            && let Some(wp) = crate::wp::home_address(&wp)
        {
            t.write_text(&format!(
                "White Pages lists your home BBS as {wp}. If that's right: NH {wp}\n"
            ))
            .await?;
        }
        Ok(())
    }

    async fn prompt<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        if self.partner() {
            return t.write_text(">\n").await;
        }
        if self.user.expert {
            t.write_text(&format!("{}> ", self.area)).await
        } else {
            t.write_text(&format!(
                "Area: {}\n?,A,B,H,I,K,L,N,R,S,U,X{} >\n",
                self.area,
                if self.user.is_sysop() { ",@" } else { "" }
            ))
            .await
        }
    }

    async fn command<T: Terminal>(&mut self, t: &mut T, line: &str) -> io::Result<Flow> {
        let (cmd, rest) = match line.split_once(char::is_whitespace) {
            Some((c, r)) => (c.to_ascii_uppercase(), r.trim()),
            None => (line.to_ascii_uppercase(), ""),
        };
        // Every command, as JNOS's `mbox trace` keeps them: what users do.
        tracing::info!(
            event = "mailbox.command", user = %self.user.login, area = %self.area,
            command = %logged_command(&cmd, rest), "mailbox: command",
        );
        // `L>xxx`, `L<xxx`, `L@xxx`: the text may follow without a space.
        let (cmd, rest) = match cmd.as_bytes() {
            [b'L', b'>' | b'<' | b'@', _, ..] if rest.is_empty() => {
                let l = line.trim();
                (cmd[..2].to_string(), l[2..].trim())
            }
            _ => (cmd, rest),
        };
        if let Some(g) =
            self.cx.config.get().gateway.iter().find(|g| g.name.eq_ignore_ascii_case(&cmd)).cloned()
        {
            return match self.gateway(t, &g).await {
                Err(e) if crate::gateway::left(&e) => Ok(Flow::End(Ended::Disconnected)),
                done => done.map(|()| Flow::Continue),
            };
        }
        let sysop = self.user.is_sysop();
        // A bare number reads that message, as JNOS does.
        if rest.is_empty()
            && let Ok(n) = cmd.parse::<i64>()
        {
            self.read_one(t, n, false).await?;
            return Ok(Flow::Continue);
        }
        match cmd.as_str() {
            "B" | "BYE" | "QUIT" => {
                t.write_text(&format!("73! Thank you for using {}.\n", self.cx.own())).await?;
                return Ok(Flow::End(Ended::Bye));
            }
            "?" | "H" | "HELP" => self.help(t).await?,
            "A" | "AREA" | "AF" => self.area_cmd(t, rest, false).await?,
            "AN" => self.area_cmd(t, rest, true).await?,
            // As JNOS lists: L (and LM) the unread, L n [m] from n (to m),
            // LA everything.
            "L" | "LIST" | "LM" => {
                let what =
                    if rest.split_whitespace().next().is_some_and(|w| w.parse::<i64>().is_ok()) {
                        ListWhat::Range
                    } else {
                        ListWhat::Unread
                    };
                self.list(t, what, rest).await?
            }
            "LA" => self.list(t, ListWhat::All, rest).await?,
            "LB" => self.list(t, ListWhat::Kind('B'), rest).await?,
            "LT" => self.list(t, ListWhat::Kind('T'), rest).await?,
            "LL" => self.list(t, ListWhat::Last, rest).await?,
            "LS" => self.list(t, ListWhat::Subject, rest).await?,
            "L>" => self.list(t, ListWhat::To, rest).await?,
            "L<" => self.list(t, ListWhat::From, rest).await?,
            "L@" => self.list(t, ListWhat::At, rest).await?,
            "LH" if sysop => self.list(t, ListWhat::Held, rest).await?,
            "R" | "READ" => self.read_cmd(t, rest, false).await?,
            "RH" | "V" => self.read_cmd(t, rest, true).await?,
            "RM" => self.read_unread(t, false).await?,
            "VM" => self.read_unread(t, true).await?,
            "S" | "SP" | "SB" | "ST" | "SC" => self.send(t, &cmd, rest, None).await?,
            "SF" => self.forward_copy(t, rest).await?,
            "SR" => self.reply(t, rest).await?,
            "K" | "KILL" => self.kill(t, rest).await?,
            "KM" => self.kill_mine(t).await?,
            "KA" => self.kill_all(t).await?,
            "KU" => self.unkill(t, rest).await?,
            // As JNOS: N is the node list; a name is registered with NAME.
            "N" | "NODES" => self.nodes(t, rest).await?,
            "C" | "CONNECT" => match self.connect(t, rest).await {
                Err(e) if crate::gateway::left(&e) => return Ok(Flow::End(Ended::Disconnected)),
                done => done?,
            },
            "NR" | "NROUTE" => self.neighbors(t).await?,
            "P" | "PORTS" => self.ports(t).await?,
            "J" | "JHEARD" => self.jheard(t).await?,
            "SENT" => self.sent(t, rest).await?,
            "KS" => self.kill_sent(t, rest).await?,
            "NAME" => self.register(t, Some(rest).filter(|r| !r.is_empty()), None, None).await?,
            "NH" => self.register(t, None, Some(rest), None).await?,
            "NE" => self.register(t, None, None, Some(rest)).await?,
            "X" => {
                self.user.expert = !self.user.expert;
                let (id, e) = (self.user.id, self.user.expert);
                self.store(move |s| {
                    s.transaction(|tx| tx.update_profile(id, None, None, None, Some(e)))
                })
                .await?;
                t.write_text(if e { "Expert mode on.\n" } else { "Expert mode off.\n" }).await?;
            }
            "I" | "INFO" => {
                let text = self.cx.config.get().info.clone().unwrap_or_else(|| {
                    format!("{} running ferrite-bbs {}.", self.cx.own(), env!("CARGO_PKG_VERSION"))
                });
                t.write_text(&format!("{text}\n")).await?;
            }
            "CONV" | "CHAT" if self.cx.chat.is_some() => {
                let hub = self.cx.chat.clone().expect("checked");
                // Chat arrives on its own; a more-prompt would hold it up.
                t.suspend_paging(true);
                let ended = crate::chat::run(t, self.cx, &hub, &self.user, rest).await;
                t.suspend_paging(false);
                if let Some(ended) = ended? {
                    return Ok(Flow::End(ended));
                }
            }
            "M" | "U" => {
                let online: Vec<String> = lock(&self.cx.online).values().cloned().collect();
                t.write_text(&format!("Online: {}\n", online.join(", "))).await?;
            }
            "ML" => self.past_users(t, rest).await?,
            // JNOS's keyboard chat with the operator; there's no console here.
            "OP" | "OPERATOR" => {
                let own = self.cx.station.callsign.base().to_string();
                t.write_text(&format!(
                    "The sysop isn't at the keyboard. Leave a message: SP {own}\n"
                ))
                .await?;
            }
            "Q" | "QUERY" => t.write_text("There's no callbook here.\n").await?,
            // Sysop commands.
            "MM" | "MC" if sysop => self.move_copy(t, rest, cmd == "MC").await?,
            "HOLD" if sysop => self.hold(t, rest).await?,
            "LF" if sysop => self.list_queue(t, rest).await?,
            "RF" if sysop => self.read_queued(t, rest).await?,
            "REL" | "RELEASE" if sysop => self.release(t, rest).await?,
            "USERS" if sysop => self.users(t).await?,
            "SETROLE" if sysop => self.set_role(t, rest).await?,
            "PASSWD" => self.passwd(t, rest).await?,
            "SYSOP" => {
                if let Some(flow) = self.unlock(t, rest).await? {
                    return Ok(flow);
                }
            }
            "TOTP" if sysop && self.via == Via::Ssh => self.totp(t, rest).await?,
            // OP is FBB's name for it.
            "PAGE" | "XM" => self.page(t, rest).await?,
            _ => t.write_text(&format!("Unknown command {cmd}. Type ? for help.\n")).await?,
        }
        Ok(Flow::Continue)
    }

    async fn help<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let mut h = String::from(
            "A [area]        list areas, or change to one\n\
             L  LA  L n [m]  list unread / all / from n (to m)\n\
             LB LT LL n      list bulletins / traffic / the last n\n\
             LS text  L> to  L< from  L@ bbs   list by subject, To, From, @BBS\n\
             R n...  n       read (V n, RH n: with full headers); Enter reads the next\n\
             RM  VM          read the unread here (VM: with full headers)\n\
             SP call[@bbs]   send personal mail; SB cat@dist a bulletin; ST zip@ntsXX traffic\n\
             SC call         send, with copies (asks Cc:); SF call [n] send a copy on\n\
             SR [n]  SENT [n] reply to a message; what you sent, and where it went\n\
             K n...  KM  KA  kill messages / your read mail / all of your mailbox\n\
             KU n  KS n      undo a kill this session; stop one you sent going on\n\
             NAME name  NH bbs  NE email   register your name, home BBS, email\n\
             X               expert mode on/off\n\
             N [node] NR C n nodes (routes to one), neighbors; C n or C port call connects\n\
             I  M  ML [n]  P  J  info, who's on, who has been on; AX.25 ports, heard\n\
             AN              areas with unread mail\n\
             XM [n|AUTO]     lines per page (0 for no paging); also PAGE\n\
             B               bye\n\
             PASSWD          change your password\n",
        );
        if self.cx.chat.is_some() {
            h.push_str(
                "CONV [n]        convers chat (in channel n)
",
            );
        }
        for g in &self.cx.config.get().gateway {
            let what = g.description.as_deref().unwrap_or(&g.target);
            let off = if self.cx.isolated { " (off: this station is isolated)" } else { "" };
            let _ = writeln!(h, "{:<15} {what}{off}", g.name);
        }
        if self.user.is_sysop() {
            h.push_str(
                "Sysop: LH (held), HOLD n [reason], REL n|ALL [reason], MM/MC n area,\n\
                 \x20      LF [partner] (forward queue), RF n (read from it),\n\
                 \x20      USERS, SETROLE call roles, PASSWD call\n",
            );
            if self.via == Via::Ssh {
                h.push_str(
                    "       TOTP [NEW | code | OFF code]  one-time codes for SYSOP over radio\n",
                );
            }
        } else if self.holds_sysop && self.via == Via::Radio {
            h.push_str("SYSOP [code]    unlock sysop commands with a one-time code\n");
        }
        t.write_text(&h).await
    }

    /// `PAGE`: show the page length; `PAGE n` sets it (0 for off); `PAGE
    /// AUTO` follows the screen again.
    async fn page<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let rest = rest.trim();
        if !rest.is_empty() {
            let setting = if rest.eq_ignore_ascii_case("auto") {
                None
            } else {
                match rest.parse::<u16>() {
                    Ok(n) if n == 0 || (4..=500).contains(&n) => Some(n),
                    _ => {
                        return t
                            .write_text("Usage: PAGE n (4 to 500), PAGE 0 for none, or PAGE AUTO\n")
                            .await;
                    }
                }
            };
            let (id, stored) = (self.user.id, setting.map(i64::from));
            self.store(move |s| s.transaction(|tx| tx.set_page_lines(id, stored))).await?;
            self.user.page_lines = stored;
            t.set_page_lines(setting);
        }
        let (setting, now) = t.page_lines();
        let how = match (setting, now) {
            (Some(0), _) | (None, 0) => "Paging is off.".to_string(),
            (Some(n), _) => format!("Paging: {n} lines per page."),
            (None, n) => format!("Paging: {n} lines per page (automatic)."),
        };
        t.write_text(&format!("{how}\n")).await
    }

    // ---- areas ----

    fn can_read_area(&self, name: &str, kind: AreaKind) -> bool {
        crate::access::may_read(&self.user, name, kind)
    }

    /// The current area's id. One that didn't exist when selected (a personal
    /// mailbox before its first message) is looked up again, since mail may
    /// have created it since (F34).
    async fn area(&self) -> io::Result<Option<i64>> {
        if self.area_id.is_some() {
            return Ok(self.area_id);
        }
        let n = self.area.clone();
        self.read_store(move |s| s.area_id(&n)).await
    }

    async fn select_area(&mut self, name: &str) -> io::Result<bool> {
        let n = name.to_ascii_lowercase();
        let id = self.read_store(move |s| s.area_id(&n)).await?;
        self.area = name.to_ascii_lowercase();
        self.area_id = id;
        Ok(id.is_some())
    }

    /// `A` (and `AF`) lists the areas, `AN` only those with unread mail, and
    /// `A name` changes to one.
    async fn area_cmd<T: Terminal>(
        &mut self,
        t: &mut T,
        rest: &str,
        new_only: bool,
    ) -> io::Result<()> {
        let uid = self.user.id;
        let areas = self.read_store(move |s| s.areas(uid)).await?;
        if rest.is_empty() {
            let mut out = String::from("Area         Msgs   New  Description\n");
            for a in areas.iter().filter(|a| self.can_read_area(&a.name, a.kind)) {
                if !a.listed && a.messages == 0 && !self.user.is_sysop() {
                    continue;
                }
                if new_only && a.unread == 0 {
                    continue;
                }
                let _ = writeln!(
                    out,
                    "{:<12} {:>4}  {:>4}  {}",
                    a.name,
                    a.messages,
                    a.unread,
                    a.description.as_deref().unwrap_or("")
                );
            }
            return t.write_text(&out).await;
        }
        let want = rest.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
        let known = areas.iter().find(|a| a.name.eq_ignore_ascii_case(&want));
        let ok = match known {
            Some(a) => self.can_read_area(&a.name, a.kind),
            None => want == self.user.login.to_ascii_lowercase(),
        };
        if !ok {
            return t.write_text(&format!("No such area: {want}\n")).await;
        }
        self.select_area(&want).await?;
        let (count, unread) = known.map_or((0, 0), |a| (a.messages, a.unread));
        t.write_text(&format!("{want}: {count} messages, {unread} new.\n")).await
    }

    async fn current_list(&self) -> io::Result<Vec<ListEntry>> {
        let Some(area) = self.area().await? else { return Ok(Vec::new()) };
        let uid = self.user.id;
        let mut list = self.read_store(move |s| s.list_area(area, uid)).await?;
        if !self.user.is_sysop() {
            list.retain(|e| e.held.is_none());
        }
        Ok(list)
    }

    async fn unread_in_mailbox(&self) -> io::Result<i64> {
        let (uid, login) = (self.user.id, self.user.login.to_ascii_lowercase());
        let areas = self.read_store(move |s| s.areas(uid)).await?;
        Ok(areas.iter().find(|a| a.name == login).map_or(0, |a| a.unread))
    }

    // ---- listing and reading ----

    async fn list<T: Terminal>(&self, t: &mut T, what: ListWhat, rest: &str) -> io::Result<()> {
        let text = rest.trim().to_ascii_lowercase();
        if matches!(what, ListWhat::Subject | ListWhat::To | ListWhat::From | ListWhat::At)
            && text.is_empty()
        {
            return t.write_text("List by what? (LS subject, L> to, L< from, L@ bbs)\n").await;
        }
        let mut list = self.current_list().await?;
        let nums: Vec<i64> = rest.split_whitespace().map_while(|w| w.parse().ok()).collect();
        let has = |field: &Option<String>| {
            field.as_deref().is_some_and(|f| f.to_ascii_lowercase().contains(&text))
        };
        match what {
            ListWhat::Unread => list.retain(|e| !e.read),
            ListWhat::All => {}
            ListWhat::Range => {
                let (from, to) = (nums[0], nums.get(1).copied().unwrap_or(i64::MAX));
                list.retain(|e| (from..=to).contains(&e.uid));
            }
            ListWhat::Kind(k) => list.retain(|e| e.kind == Some(k)),
            ListWhat::Last => {
                let keep = nums.first().copied().unwrap_or(10).max(0) as usize;
                let skip = list.len().saturating_sub(keep);
                list.drain(..skip);
            }
            ListWhat::Subject => list.retain(|e| has(&e.subject)),
            ListWhat::To => list.retain(|e| has(&e.to_addr)),
            ListWhat::From => list.retain(|e| has(&e.from_addr)),
            // The BBS part of the To address: `L@ ntsny`, `L@ q2xyz`.
            ListWhat::At => list.retain(|e| {
                e.to_addr
                    .as_deref()
                    .and_then(|a| a.split_once('@'))
                    .is_some_and(|(_, at)| at.to_ascii_lowercase().contains(&text))
            }),
            ListWhat::Held => list.retain(|e| e.held.is_some()),
        }
        if list.is_empty() {
            return t.write_text("No messages.\n").await;
        }
        let mut out = String::from("Msg#  Stat  Size To           From       Date/Time  Subject\n");
        // Newest first, as packet BBSs list.
        for e in list.iter().rev() {
            out.push_str(&list_line(e));
            out.push('\n');
            if let Some(h) = &e.held {
                let _ = writeln!(out, "      held: {h}");
            }
        }
        t.write_text(&out).await
    }

    async fn read_cmd<T: Terminal>(&mut self, t: &mut T, rest: &str, full: bool) -> io::Result<()> {
        let nums = numbers(rest);
        if nums.is_empty() {
            return t.write_text("Read which message? (R n)\n").await;
        }
        for n in nums {
            self.read_one(t, n, full).await?;
            if t.output_stopped() {
                break;
            }
        }
        Ok(())
    }

    async fn read_one<T: Terminal>(&mut self, t: &mut T, n: i64, full: bool) -> io::Result<()> {
        let Some(area) = self.area().await? else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let uid = self.user.id;
        let got = self.read_store(move |s| s.read_message(area, n, uid)).await?;
        let Some((entry, raw)) = got.filter(|(e, _)| e.held.is_none() || self.user.is_sysop())
        else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let mut head = format!("Message #{n}\n");
        if full {
            t.write_text(&head).await?;
            t.write_raw(&raw.raw).await?;
        } else {
            for (label, v) in [
                ("Date", fmt_date(entry.date_sent)),
                ("From", entry.from_addr.clone().unwrap_or_default()),
                ("To", entry.to_addr.clone().unwrap_or_default()),
                ("Subject", entry.subject.clone().unwrap_or_default()),
                ("BID", entry.bid.clone().unwrap_or_default()),
            ] {
                let _ = writeln!(head, "{label}: {v}");
            }
            if let Some(h) = &entry.held {
                let _ = writeln!(head, "Held: {h}");
            }
            head.push('\n');
            t.write_text(&head).await?;
            t.write_raw(ferrite_core::message::body_of(&raw.raw)).await?;
        }
        t.write_text("\n").await?;
        // Stopped partway (Q at the more-prompt, a timeout, a disconnect):
        // the rest wasn't seen, so it isn't read, and KM won't take it (F32).
        if t.output_stopped() {
            return Ok(());
        }
        self.store(move |s| s.transaction(|tx| tx.mark_read(uid, area, n))).await?;
        self.last_read = Some((area, n));
        Ok(())
    }

    /// `RM` (and `VM`, with every header): all the unread messages in this
    /// area, as JNOS reads them.
    async fn read_unread<T: Terminal>(&mut self, t: &mut T, full: bool) -> io::Result<()> {
        let unread: Vec<i64> =
            self.current_list().await?.iter().filter(|e| !e.read).map(|e| e.uid).collect();
        if unread.is_empty() {
            return t.write_text("No unread messages here.\n").await;
        }
        for n in unread {
            self.read_one(t, n, full).await?;
            if t.output_stopped() {
                break;
            }
        }
        Ok(())
    }

    /// Enter: the message after the one last read here, if there is one.
    async fn read_next<T: Terminal>(&mut self, t: &mut T) -> io::Result<()> {
        let here = self.area().await?;
        let Some(last) = self.last_read.filter(|(a, _)| Some(*a) == here).map(|(_, n)| n) else {
            return Ok(());
        };
        let next = self.current_list().await?.iter().map(|e| e.uid).filter(|u| *u > last).min();
        match next {
            Some(n) => self.read_one(t, n, false).await,
            None => t.write_text("No more messages here.\n").await,
        }
    }

    /// `SF call[@bbs] [n]`: a copy of message n (or the one last read) sent
    /// on to someone, as JNOS's SF does.
    async fn forward_copy<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let mut words = rest.split_whitespace();
        let Some(to) = words.next() else {
            return t.write_text("Usage: SF call[@bbs] [n]\n").await;
        };
        let here = self.area().await?;
        let last = self.last_read.filter(|(a, _)| Some(*a) == here).map(|(_, n)| n);
        let Some(n) = words.next().and_then(|w| w.parse::<i64>().ok()).or(last) else {
            return t.write_text("Forward which message? (SF call n, or read it first)\n").await;
        };
        let Some(area) = here else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let uid = self.user.id;
        let got = self.read_store(move |s| s.read_message(area, n, uid)).await?;
        let Some((e, raw)) = got.filter(|(e, _)| e.held.is_none() || self.user.is_sysop()) else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let subject = e.subject.clone().unwrap_or_default();
        let mut body = format!(
            "Forwarded by {}. Originally from {}, to {}:\r\n\r\n",
            self.user.login,
            e.from_addr.as_deref().unwrap_or("?"),
            e.to_addr.as_deref().unwrap_or("?")
        )
        .into_bytes();
        body.extend_from_slice(ferrite_core::message::body_of(&raw.raw));
        self.post_to(t, MessageType::Personal, to, None, None, &subject, &body).await
    }

    // ---- sending ----

    async fn send<T: Terminal>(
        &mut self,
        t: &mut T,
        cmd: &str,
        rest: &str,
        subject: Option<String>,
    ) -> io::Result<()> {
        if !crate::access::may_send(&self.user) {
            return t.write_text("Sorry, this account can't send messages. Ask the sysop.\n").await;
        }
        let kind = match cmd {
            "SB" => MessageType::Bulletin,
            "ST" => MessageType::Traffic,
            _ => MessageType::Personal,
        };
        let Some(mut args) = SendArgs::parse(rest) else {
            return t.write_text("Usage: SP call[@bbs] [< from] [$bid]\n").await;
        };
        // A mistyped address is caught now, not after the message is typed.
        if let Err(e) = ferrite_core::address::check_syntax(&args.to) {
            return t.write_text(&format!("Not an address: {} ({e}).\n", args.to)).await;
        }
        // Naming yourself is allowed: the RRI/DTN batch format puts the
        // station of origin there (`ST 75025@NTSTX < Q1ABC`), normally the
        // operator's own call.
        if args.from.as_deref().is_some_and(|f| self.is_me(f)) {
            args.from = None;
        }
        if args.from.is_some() && !(self.user.is_sysop() || self.user.has_role("bbs")) {
            return t.write_text("Only the sysop can send as someone else.\n").await;
        }
        let subject = match subject {
            Some(s) => s,
            None => {
                t.write_text("Subject: ").await?;
                match read(t, self.cx).await? {
                    Ok(s) => s.trim().to_string(),
                    Err(_) => return Ok(()),
                }
            }
        };
        t.write_text(
            "Enter message. End with /EX or Ctrl-Z on a line of its own. /ABORT cancels.\n",
        )
        .await?;
        let mut body = Vec::new();
        loop {
            let line = match read(t, self.cx).await? {
                Ok(l) => l,
                Err(_) => return Ok(()),
            };
            let trimmed = line.trim_end();
            if trimmed.eq_ignore_ascii_case("/EX") || trimmed.starts_with('\u{1a}') {
                break;
            }
            if trimmed.eq_ignore_ascii_case("/ABORT") {
                return t.write_text("Message canceled.\n").await;
            }
            body.extend_from_slice(line.as_bytes());
            body.extend_from_slice(b"\r\n");
        }

        // SC: copies to others, each its own message (and BID).
        let mut copies = Vec::new();
        if cmd == "SC" {
            t.write_text("Cc: ").await?;
            if let Ok(cc) = read(t, self.cx).await? {
                copies = cc
                    .split(',')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(String::from)
                    .collect();
            }
        }
        let (from, bid) = (args.from.clone(), args.bid.clone());
        self.post_to(t, kind, &args.to, from, bid, &subject, &body).await?;
        for cc in copies {
            self.post_to(t, kind, &cc, args.from.clone(), None, &subject, &body).await?;
        }
        Ok(())
    }

    /// Posts one message the user has written, and says what became of it.
    #[allow(clippy::too_many_arguments)]
    async fn post_to<T: Terminal>(
        &mut self,
        t: &mut T,
        kind: MessageType,
        to: &str,
        from: Option<String>,
        bid: Option<String>,
        subject: &str,
        body: &[u8],
    ) -> io::Result<()> {
        let from = from.unwrap_or_else(|| self.sender_address());
        let origin = format!("mailbox:{}", self.user.login);
        let (routes, station, to, subject, body) = (
            self.cx.routes.get(),
            self.cx.station.clone(),
            to.to_string(),
            subject.to_string(),
            body.to_vec(),
        );
        let result = self
            .cx
            .store
            .call(move |s| {
                deliver::post(
                    s,
                    &routes,
                    &station,
                    &Post {
                        kind,
                        to: &to,
                        from: &from,
                        subject: &subject,
                        body: &body,
                        bid: bid.as_deref(),
                        origin: &origin,
                        received_from: None,
                        raw: None,
                        received: None,
                        force_hold: None,
                        date_sent: None,
                    },
                )
            })
            .await
            .map_err(gone)?;
        match result {
            Ok(p) => {
                // How it came in (the stored origin names only the account):
                // the peer says telnet, plain TCP, SSH, or the radio call.
                tracing::info!(
                    event = "mailbox.message_entered", user = %self.user.login,
                    via = self.via.name(), peer = %t.peer(), message_id = p.message_id,
                    bid = %p.bid, "mailbox: message entered",
                );
                let mut msg = format!("Message queued, BID {}.", p.bid);
                if let Some(h) = p.filings.iter().find_map(|f| f.hold.as_ref()) {
                    let _ = write!(msg, " It's held for the sysop: {h}.");
                }
                t.write_text(&format!("{msg}\n")).await
            }
            Err(PostError::Store(e)) => Err(store_err(e)),
            Err(e) => t.write_text(&format!("Not sent: {e}\n")).await,
        }
    }

    async fn reply<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let here = self.area().await?;
        let last = self.last_read.filter(|(a, _)| Some(*a) == here).map(|(_, n)| n);
        let Some(n) = numbers(rest).first().copied().or(last) else {
            return t.write_text("Reply to which message? (SR n)\n").await;
        };
        let Some(area) = here else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let uid = self.user.id;
        let Some((e, _)) = self.read_store(move |s| s.read_message(area, n, uid)).await? else {
            return t.write_text(&format!("No message {n}.\n")).await;
        };
        let to = e.from_addr.clone().unwrap_or_default();
        let subject = e.subject.clone().unwrap_or_default();
        let subject = if subject.to_ascii_lowercase().starts_with("re:") {
            subject
        } else {
            format!("Re: {subject}")
        };
        t.write_text(&format!("Replying to {to}, subject {subject}\n")).await?;
        self.send(t, "SP", &to, Some(subject)).await
    }

    fn sender_address(&self) -> String {
        self.cx.sender_address(&self.user.login)
    }

    /// Whether `who` (a call, with or without SSID or `@bbs`) is this user.
    fn is_me(&self, who: &str) -> bool {
        let base = |s: &str| -> String {
            let s = s.split('@').next().unwrap_or(s);
            s.parse::<Callsign>()
                .map(|c| c.without_ssid().to_string())
                .unwrap_or_else(|_| s.to_string())
                .to_ascii_uppercase()
        };
        let who = base(who);
        who == base(&self.user.login)
            || self.user.callsign.as_deref().is_some_and(|c| base(c) == who)
    }

    // ---- killing ----

    async fn kill<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(area) = self.area().await? else {
            return t.write_text("Nothing to kill here.\n").await;
        };
        let list = self.current_list().await?;
        let me = self.user.login.to_ascii_lowercase();
        let own_box = self.area == me;
        let mut out = String::new();
        for n in numbers(rest) {
            let Some(e) = list.iter().find(|e| e.uid == n) else {
                let _ = writeln!(out, "No message {n}.");
                continue;
            };
            let mine =
                own_box || crate::access::may_kill(&self.user, &self.area, e.from_addr.as_deref());
            if !(mine || self.user.is_sysop()) {
                let _ = writeln!(out, "Message {n} isn't yours to kill.");
                continue;
            }
            let killed =
                self.store(move |s| s.transaction(|tx| tx.kill_withdrawing(area, n))).await?;
            let withdrawn = killed.clone().unwrap_or_default();
            let killed = killed.is_some();
            // Each as it's done: a later one failing doesn't hide it.
            if killed {
                if e.held.is_none() {
                    self.killed.push((area, n));
                }
                tracing::info!(
                    event = "mailbox.killed", user = %self.user.login, area = %self.area, uid = n,
                    message_id = e.message_id, bid = e.bid.as_deref().unwrap_or(""),
                    "mailbox: killed",
                );
            }
            let _ = writeln!(
                out,
                "{}",
                if killed { format!("Message {n} killed.") } else { format!("No message {n}.") }
            );
            if !withdrawn.is_empty() {
                self.log_withdrawn(e.message_id, &withdrawn, "kill");
            }
            if !withdrawn.stopped.is_empty() {
                let _ = writeln!(out, "  It won't go to {} now.", withdrawn.stopped.join(", "));
            }
            if !withdrawn.in_flight.is_empty() {
                let _ = writeln!(out, "  {}", in_flight_words(&withdrawn.in_flight));
            }
        }
        t.write_text(&out).await
    }

    /// `KS n`: the deliveries of a message this user sent that haven't gone
    /// yet are taken back (a sysop, anyone's): what's gone can't be. The
    /// message stays in what they sent, and wherever it's filed here.
    async fn kill_sent<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(n) = rest.trim().trim_start_matches('#').parse::<i64>().ok() else {
            return t.write_text("Usage: KS n (a number from SENT)\n").await;
        };
        let (uid, login) = (self.user.id, self.user.login.clone());
        let mine =
            self.read_store(move |s| s.sent_by(uid, &login)).await?.iter().any(|e| e.uid == n);
        let exists = mine || self.read_store(move |s| s.message_raw(n)).await?.is_some();
        if !mine && !(self.user.is_sysop() && exists) {
            return t.write_text(&format!("You haven't sent a message {n}.\n")).await;
        }
        let withdrawn = self.store(move |s| s.transaction(|tx| tx.withdraw_unsent(n))).await?;
        let (filed, deliveries) = self.read_store(move |s| s.sent_where(n)).await?;
        let now = sent_where(&self.user.login, &filed, &deliveries);
        if withdrawn.is_empty() {
            return t.write_text(&format!("Nothing of #{n} left to stop: {now}.\n")).await;
        }
        self.log_withdrawn(n, &withdrawn, "ks");
        let mut out = String::new();
        if !withdrawn.stopped.is_empty() {
            let _ = write!(out, "#{n} won't go to {} now. ", withdrawn.stopped.join(", "));
        }
        if !withdrawn.in_flight.is_empty() {
            let _ = write!(out, "#{n}: {} ", in_flight_words(&withdrawn.in_flight));
        }
        t.write_text(&format!("{out}Where it is: {now}.\n")).await
    }

    fn log_withdrawn(&self, message_id: i64, withdrawn: &ferrite_store::Withdrawn, how: &str) {
        tracing::info!(
            event = "mailbox.forward_withdrawn", user = %self.user.login, message_id,
            withdrawn = %LogList(&withdrawn.stopped), in_flight = %LogList(&withdrawn.in_flight),
            reason = how, "mailbox: deliveries that hadn't gone taken back",
        );
    }

    /// `KA`: everything in this area, as JNOS's does: in your own mailbox,
    /// or anywhere for the sysop.
    async fn kill_all<T: Terminal>(&mut self, t: &mut T) -> io::Result<()> {
        let own_box = self.area == self.user.login.to_ascii_lowercase();
        if !(own_box || self.user.is_sysop()) {
            return t.write_text("KA kills everything in your own mailbox only.\n").await;
        }
        let uids: Vec<i64> = self.current_list().await?.iter().map(|e| e.uid).collect();
        if uids.is_empty() {
            return t.write_text("No messages.\n").await;
        }
        let list = uids.iter().map(i64::to_string).collect::<Vec<_>>().join(" ");
        self.kill(t, &list).await
    }

    /// `KU n`: undoes a kill this session made (JNOS's kills only take
    /// effect at logoff). The message comes back under a new number.
    async fn unkill<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(area) = self.area().await? else {
            return t.write_text("Nothing to unkill here.\n").await;
        };
        let nums = numbers(rest);
        if nums.is_empty() {
            return t.write_text("Unkill which message? (KU n)\n").await;
        }
        let mut out = String::new();
        for n in nums {
            if !self.killed.contains(&(area, n)) {
                let _ = writeln!(out, "Message {n} wasn't killed in this session.");
                continue;
            }
            match self.store(move |s| s.transaction(|tx| tx.unkill(area, n))).await? {
                Some(now) => {
                    self.killed.retain(|k| *k != (area, n));
                    tracing::info!(
                        event = "mailbox.unkilled", user = %self.user.login, area = %self.area,
                        was_uid = n, uid = now, "mailbox: unkilled",
                    );
                    let _ = writeln!(out, "Message {n} restored as #{now}.");
                }
                None => {
                    let _ = writeln!(out, "Message {n} can't be restored.");
                }
            }
        }
        t.write_text(&out).await
    }

    async fn kill_mine<T: Terminal>(&mut self, t: &mut T) -> io::Result<()> {
        let login = self.user.login.clone();
        self.select_area(&login).await?;
        let Some(area) = self.area().await? else {
            return t.write_text("No personal mail.\n").await;
        };
        let read: Vec<i64> =
            self.current_list().await?.iter().filter(|e| e.read).map(|e| e.uid).collect();
        let n = read.len();
        let uids = read.clone();
        // One transaction: all of them are killed, or none.
        self.store(move |s| {
            s.transaction(|tx| {
                for uid in &read {
                    tx.kill(area, *uid)?;
                }
                Ok(())
            })
        })
        .await?;
        self.killed.extend(uids.iter().map(|u| (area, *u)));
        if n > 0 {
            tracing::info!(
                event = "mailbox.killed_read", user = %self.user.login, area = %self.area,
                uids = %LogList(&uids), "mailbox: killed the read ones (KM)",
            );
        }
        t.write_text(&format!("{n} read message{} killed.\n", if n == 1 { "" } else { "s" })).await
    }

    // ---- registration ----

    async fn register<T: Terminal>(
        &mut self,
        t: &mut T,
        name: Option<&str>,
        home: Option<&str>,
        email: Option<&str>,
    ) -> io::Result<()> {
        let clean = |v: Option<&str>| v.map(str::trim).filter(|v| !v.is_empty()).map(String::from);
        let (name, home, email) = (clean(name), clean(home), clean(email));
        let home = match home.as_deref().map(|h| (h, crate::wp::home_address(h))) {
            Some((_, Some(h))) => Some(h),
            Some((given, None)) => {
                return t
                    .write_text(&format!("Not saved: {given}. {}\n", crate::wp::HOME_HELP))
                    .await;
            }
            None => None,
        };
        if name.is_none() && home.is_none() && email.is_none() {
            return t
                .write_text(&format!(
                    "Name: {}\nHome BBS: {}\nEmail: {}\n",
                    self.user.name.as_deref().unwrap_or("-"),
                    self.user.home_bbs.as_deref().unwrap_or("-"),
                    self.user.email.as_deref().unwrap_or("-")
                ))
                .await;
        }
        let id = self.user.id;
        let (n, h, e) = (name.clone(), home.clone(), email.clone());
        self.store(move |s| {
            s.transaction(|tx| {
                tx.update_profile(id, n.as_deref(), h.as_deref(), e.as_deref(), None)
            })
        })
        .await?;
        if let Some(n) = name {
            self.user.name = Some(n);
        }
        if let Some(h) = home {
            self.user.home_bbs = Some(h);
        }
        if let Some(e) = email {
            self.user.email = Some(e);
        }
        t.write_text("Saved.\n").await
    }

    async fn passwd<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let target = rest.trim();
        let login = if target.is_empty() {
            self.user.login.clone()
        } else if self.user.is_sysop() {
            target.to_uppercase()
        } else {
            return t.write_text("Only the sysop can set another user's password.\n").await;
        };
        t.write_text("New password: ").await?;
        t.set_echo(false).await?;
        let pw = read(t, self.cx).await?;
        t.set_echo(true).await?;
        t.write_text("\n").await?;
        let Ok(pw) = pw else { return Ok(()) };
        if pw.chars().count() < 6 {
            return t.write_text("Too short: use at least 6 characters.\n").await;
        }
        let hash = tokio::task::spawn_blocking(move || ferrite_store::auth::hash_password(&pw))
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        let l = login.clone();
        let done = self
            .store(move |s| {
                let Some(u) = s.user_by_login(&l)? else { return Ok(false) };
                s.transaction(|tx| tx.set_password_hash(u.id, &hash))?;
                Ok(true)
            })
            .await?;
        if done {
            tracing::info!(
                event = "mailbox.password_changed", user = %self.user.login, account = %login,
                "mailbox: password changed",
            );
        }
        t.write_text(if done { "Password changed.\n" } else { "No such user.\n" }).await
    }

    // ---- NET/ROM ----

    /// `NR`: the NET/ROM neighbors, with how many destinations each is
    /// the way to and its best quality.
    /// `SENT`: what this user sent, from anywhere (the BBS, the web, NNTP,
    /// email), newest first, and where each went; `SENT n` reads one. The
    /// same messages IMAP's Sent shows.
    async fn sent<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let (uid, login) = (self.user.id, self.user.login.clone());
        let list = self.read_store(move |s| s.sent_by(uid, &login)).await?;
        let want = rest.trim();
        if !want.is_empty() {
            let Some(n) = want.trim_start_matches('#').parse::<i64>().ok() else {
                return t.write_text("Usage: SENT, or SENT n to read one\n").await;
            };
            let Some(e) = list.into_iter().find(|e| e.uid == n) else {
                return t.write_text(&format!("You haven't sent a message {n}.\n")).await;
            };
            let found = self.read_store(move |s| Ok((s.message_raw(n)?, s.sent_where(n)?))).await?;
            let (Some(raw), (filed, deliveries)) = found else {
                return t.write_text(&format!("You haven't sent a message {n}.\n")).await;
            };
            let mut head = format!("Sent #{n}\n");
            for (label, v) in [
                ("Date", fmt_date(e.date_sent.or(e.received_at))),
                ("From", e.from_addr.clone().unwrap_or_default()),
                ("To", e.to_addr.clone().unwrap_or_default()),
                ("Subject", e.subject.clone().unwrap_or_default()),
                ("BID", e.bid.clone().unwrap_or_default()),
                ("Where", sent_where(&self.user.login, &filed, &deliveries)),
            ] {
                let _ = writeln!(head, "{label}: {v}");
            }
            head.push('\n');
            t.write_text(&head).await?;
            t.write_raw(ferrite_core::message::body_of(&raw)).await?;
            return t.write_text("\n").await;
        }
        if list.is_empty() {
            return t.write_text("You haven't sent anything from here.\n").await;
        }
        // The latest 20, newest first, with where each went.
        let latest: Vec<ListEntry> = list.into_iter().rev().take(20).collect();
        let ids: Vec<i64> = latest.iter().map(|e| e.uid).collect();
        let wheres = self
            .read_store(move |s| {
                ids.iter().map(|&id| s.sent_where(id)).collect::<Result<Vec<_>, _>>()
            })
            .await?;
        let mut out =
            String::from("     #  Date   To                    Subject              Where\n");
        for (e, (filed, deliveries)) in latest.iter().zip(&wheres) {
            let date = e
                .date_sent
                .or(e.received_at)
                .and_then(|s| jiff::Timestamp::from_second(s).ok())
                .map(|t| t.strftime("%m/%d").to_string())
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "{:>6}  {date:<5}  {:<20.20}  {:<19.19}  {}",
                e.uid,
                e.to_addr.as_deref().unwrap_or(""),
                e.subject.as_deref().unwrap_or(""),
                sent_where(&self.user.login, filed, deliveries)
            );
        }
        out.push_str("SENT n reads one.\n");
        t.write_text(&out).await
    }

    /// `JHEARD`: the stations heard on the node's ports, latest first.
    async fn jheard<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let mut heard = lock(&self.cx.heard).clone();
        if heard.is_empty() {
            return t.write_text("Nothing heard.\n").await;
        }
        heard.sort_by_key(|h| std::cmp::Reverse(h.last));
        let now = jiff::Timestamp::now().as_second();
        let mut out = String::from("Call        Port          Last heard     Frames\n");
        for h in &heard {
            let ago = (now - h.last).max(0);
            let when = match ago {
                s if s < 60 => "just now".to_string(),
                s if s < 3600 => format!("{} min ago", s / 60),
                s if s < 2 * 86_400 => format!("{} h ago", s / 3600),
                s => format!("{} days ago", s / 86_400),
            };
            let _ = writeln!(out, "{:<11} {:<13} {when:<14} {:>6}", h.call, h.port, h.frames);
        }
        t.write_text(&out).await
    }

    /// `PORTS`: the node's AX.25 ports, the names `C port call` takes.
    async fn ports<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let ports = lock(&self.cx.ports).clone();
        if ports.is_empty() {
            return t.write_text("No AX.25 ports here.\n").await;
        }
        let now = jiff::Timestamp::now().as_second();
        let mut out = String::from("Port          Neighbor    Link          Heard\n");
        for p in &ports {
            let heard = match p.heard.map(|h| (now - h).max(0)) {
                None => "never".to_string(),
                Some(s) if s < 60 => "just now".to_string(),
                Some(s) if s < 3600 => format!("{} min ago", s / 60),
                Some(s) if s < 2 * 86_400 => format!("{} h ago", s / 3600),
                Some(s) => format!("{} days ago", s / 86_400),
            };
            let _ = writeln!(out, "{:<13} {:<11} {:<13} {heard}", p.name, p.neighbor, p.link);
        }
        out.push_str("C port call connects straight to a station on one.\n");
        t.write_text(&out).await
    }

    async fn neighbors<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let table = lock(&self.cx.nodes).clone();
        let mut by: std::collections::BTreeMap<String, (usize, u8)> = Default::default();
        for n in &table {
            for (neighbor, quality, _) in &n.routes {
                let e = by.entry(neighbor.clone()).or_default();
                e.0 += 1;
                e.1 = e.1.max(*quality);
            }
        }
        if by.is_empty() {
            return t.write_text("No NET/ROM neighbors known.\n").await;
        }
        let mut out = String::from("Neighbor    Destinations  Best quality\n");
        for (neighbor, (count, quality)) in by {
            let _ = writeln!(out, "{neighbor:<11} {count:>12}  {quality:>12}");
        }
        t.write_text(&out).await
    }

    /// `ML [n | call]`: who has logged in, most recent first (the last 20,
    /// or n), or when one call last did.
    async fn past_users<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let mut users = self.read_store(|s| s.users()).await?;
        users.retain(|u| u.last_login_at.is_some());
        users.sort_by_key(|u| std::cmp::Reverse(u.last_login_at));
        let arg = rest.split_whitespace().next().unwrap_or_default();
        if !arg.is_empty() && arg.parse::<usize>().is_err() {
            let u = users.iter().find(|u| u.login.eq_ignore_ascii_case(arg));
            return t
                .write_text(&match u {
                    Some(u) => format!("{} last on {}\n", u.login, fmt_date(u.last_login_at)),
                    None => format!("{} hasn't logged in here.\n", arg.to_ascii_uppercase()),
                })
                .await;
        }
        let n = arg.parse().unwrap_or(20);
        let mut out = String::new();
        for u in users.iter().take(n) {
            let _ = writeln!(out, "{:<10} {}", u.login, fmt_date(u.last_login_at));
        }
        if out.is_empty() {
            out.push_str("Nobody has logged in yet.\n");
        }
        t.write_text(&out).await
    }

    async fn nodes<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let mut table = lock(&self.cx.nodes).clone();
        if table.is_empty() {
            return t.write_text("No NET/ROM nodes known.\n").await;
        }
        let want = rest.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();

        // An exact alias or call: every route to that node.
        if let Some(n) =
            table.iter().find(|n| !want.is_empty() && (n.alias == want || n.call == want))
        {
            let name = if n.alias.is_empty() {
                n.call.clone()
            } else {
                format!("{} ({})", n.alias, n.call)
            };
            let mut out = format!(
                "{name}: {} route{}\n",
                n.routes.len(),
                if n.routes.len() == 1 { "" } else { "s" }
            );
            for (i, (neighbor, quality, obs)) in n.routes.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "  {}. via {neighbor:<10} quality {quality:>3}   lapses after {obs} more broadcast{} unheard",
                    i + 1,
                    if *obs == 1 { "" } else { "s" }
                );
            }
            return t.write_text(&out).await;
        }

        // Otherwise a list, narrowed to names containing the text if any.
        table.retain(|n| want.is_empty() || n.alias.contains(&want) || n.call.contains(&want));
        if table.is_empty() {
            return t.write_text(&format!("No nodes match {want}.\n")).await;
        }
        table.sort_by(|a, b| a.alias.cmp(&b.alias).then_with(|| a.call.cmp(&b.call)));
        let mut out = String::from("Alias   Call        Quality  Via\n");
        for n in &table {
            let (via, q) = n.routes.first().map_or(("-", 0), |(v, q, _)| (v.as_str(), *q));
            let _ = writeln!(out, "{:<7} {:<11} {q:>7}  {via}", n.alias, n.call);
        }
        let _ = writeln!(
            out,
            "{} node{}. NODES <alias> shows its routes; NODES <text> narrows the list.",
            table.len(),
            if table.len() == 1 { "" } else { "s" }
        );
        t.write_text(&out).await
    }

    // ---- sysop ----

    async fn move_copy<T: Terminal>(
        &mut self,
        t: &mut T,
        rest: &str,
        copy: bool,
    ) -> io::Result<()> {
        let mut parts = rest.split_whitespace().collect::<Vec<_>>();
        let Some(target) = parts.pop().map(str::to_ascii_lowercase) else {
            return t.write_text("Usage: MM n... area (MC to copy)\n").await;
        };
        let Some(from) = self.area().await? else {
            return t.write_text("No messages here.\n").await;
        };
        let nums = numbers(&parts.join(" "));
        let tgt = target.clone();
        let results = self
            .store(move |s| {
                s.transaction(|tx| {
                    let kind = if tgt == "hold" { AreaKind::Hold } else { AreaKind::Public };
                    let to = tx.ensure_area(&tgt, None, kind, kind == AreaKind::Public)?;
                    nums.iter()
                        .map(|n| Ok((*n, tx.copy_or_move(from, *n, to, copy)?)))
                        .collect::<ferrite_store::Result<Vec<_>>>()
                })
            })
            .await?;
        let refiled: Vec<i64> = results
            .iter()
            .filter(|(_, r)| {
                matches!(
                    r,
                    ferrite_store::Refiled::Copied(_) | ferrite_store::Refiled::AlreadyThere(_)
                )
            })
            .map(|(n, _)| *n)
            .collect();
        if !refiled.is_empty() {
            let (user, area) = (&self.user.login, &self.area);
            if copy {
                tracing::info!(
                    event = "mailbox.copied", %user, %area, to_area = %target, uids = %LogList(&refiled),
                    "mailbox: copied",
                );
            } else {
                tracing::info!(
                    event = "mailbox.moved", %user, %area, to_area = %target, uids = %LogList(&refiled),
                    "mailbox: moved",
                );
            }
        }
        let mut out = String::new();
        for (n, r) in results {
            let verb = if copy { "copied to" } else { "moved to" };
            let _ = match r {
                ferrite_store::Refiled::Copied(new) => {
                    writeln!(out, "Message {n} {verb} {target} as #{new}.")
                }
                ferrite_store::Refiled::AlreadyThere(there) if copy => {
                    writeln!(out, "Message {n} is already in {target} as #{there}.")
                }
                ferrite_store::Refiled::AlreadyThere(there) => {
                    writeln!(out, "Message {n} {verb} {target}, where it was already #{there}.")
                }
                ferrite_store::Refiled::Conflict(there) => writeln!(
                    out,
                    "Message {n} not moved: {target} already has it as #{there}, and one copy \
                     is held while the other isn't. Release, hold, or kill one copy first."
                ),
                ferrite_store::Refiled::NoSource => writeln!(out, "Message {n}: not found."),
            };
        }
        t.write_text(&out).await
    }

    async fn hold<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(area) = self.area().await? else {
            return t.write_text("No messages here.\n").await;
        };
        let (nums, reason) = split_numbers(rest);
        let reason = if reason.is_empty() { format!("by {}", self.user.login) } else { reason };
        let hold = Hold::Other(format!("manual: {reason}"));
        let n = nums.len();
        let picked = nums.clone();
        let done = self
            .store(move |s| {
                s.transaction(|tx| {
                    let mut done = 0;
                    for uid in &nums {
                        if tx.set_hold(area, *uid, Some(&hold))? {
                            done += 1;
                        }
                    }
                    Ok(done)
                })
            })
            .await?;
        if done > 0 {
            tracing::info!(
                event = "mailbox.held", user = %self.user.login, area = %self.area, uids = %LogList(&picked),
                messages = done, %reason, "mailbox: held",
            );
        }
        t.write_text(&format!("{done} of {n} held.\n")).await
    }

    async fn release<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(area) = self.area().await? else {
            return t.write_text("No messages here.\n").await;
        };
        let mut words = rest.split_whitespace();
        if words.clone().next().is_some_and(|w| w.eq_ignore_ascii_case("all")) {
            words.next();
            let reason = words.next().map(str::to_ascii_lowercase);
            let rules = self.cx.post_rules();
            let (released, routed) = self
                .store(move |s| {
                    crate::deliver::release_and_route(s, &rules, |tx| {
                        tx.release_all_numbered(area, reason.as_deref())
                    })
                })
                .await?;
            self.log_released(&released);
            crate::deliver::log_routed(&routed);
            return t.write_text(&format!("{} released.\n", released.len())).await;
        }
        let nums = numbers(rest);
        let n = nums.len();
        let rules = self.cx.post_rules();
        let (released, routed) = self
            .store(move |s| {
                crate::deliver::release_and_route(s, &rules, |tx| {
                    let mut out = Vec::new();
                    for uid in &nums {
                        out.extend(tx.release(area, *uid)?);
                    }
                    Ok(out)
                })
            })
            .await?;
        self.log_released(&released);
        crate::deliver::log_routed(&routed);
        t.write_text(&format!("{} of {n} released.\n", released.len())).await
    }

    /// A release renumbers the message (F99): the log has both numbers, and
    /// the message's own id, which doesn't change.
    fn log_released(&self, released: &[ferrite_store::Released]) {
        for r in released {
            tracing::info!(
                event = "mailbox.released", user = %self.user.login, area = %self.area,
                message_id = r.message_id, was_uid = r.was_uid, uid = r.uid, "mailbox: released",
            );
        }
    }

    /// `LF [partner]`: what's waiting to be forwarded, by partner. Numbers
    /// are the queue's own (one per message, across areas), for `RF`.
    async fn list_queue<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let partner = rest.split_whitespace().next().map(str::to_uppercase);
        let wanted = partner.clone();
        let (counts, list) = self
            .read_store(move |s| {
                Ok((s.forward_counts()?, s.forward_listing(wanted.as_deref(), QUEUE_LISTED)?))
            })
            .await?;
        if list.is_empty() {
            let which = partner.map(|p| format!(" for {p}")).unwrap_or_default();
            return t.write_text(&format!("Nothing is waiting to be forwarded{which}.\n")).await;
        }
        let mut out =
            String::from("Queue# Partner   T  Size To           From       Received   Subject\n");
        for l in &list {
            out.push_str(&queue_line(l));
            out.push('\n');
            if l.state == "deferred" || l.attempts > 0 {
                let next = match l.next_attempt_at {
                    Some(n) if l.state == "deferred" => {
                        format!(", next after {}", fmt_date(Some(n)))
                    }
                    _ => String::new(),
                };
                let _ = writeln!(out, "       {}, {} tries{next}", l.state, l.attempts);
            }
        }
        let total: i64 = counts
            .iter()
            .filter(|(c, _)| partner.as_deref().is_none_or(|p| c.eq_ignore_ascii_case(p)))
            .map(|(_, n)| n)
            .sum();
        if total > list.len() as i64 {
            let _ = writeln!(out, "(the first {} of {total})", list.len());
        }
        out.push_str("RF n reads one. To forward now: ferrite-bbs forward kick.\n");
        t.write_text(&out).await
    }

    /// `RF n`: one message from the forward queue, by its queue number:
    /// where it's going, where it's filed, and the message. Reading it here
    /// marks nothing read.
    async fn read_queued<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let Some(id) = rest.split_whitespace().next().and_then(|n| n.parse::<i64>().ok()) else {
            return t.write_text("Read which? (RF n, with n from LF)\n").await;
        };
        let (deliveries, raw) =
            self.read_store(move |s| Ok((s.message_queue(id)?, s.message_raw(id)?))).await?;
        let (Some(m), Some(raw)) = (deliveries.first(), raw) else {
            return t.write_text(&format!("No message {id} in the forward queue.\n")).await;
        };
        let mut head = format!("Queued message #{id}\n");
        for (label, v) in [
            ("From", m.from_addr.clone().unwrap_or_default()),
            ("To", m.to_addr.clone().unwrap_or_default()),
            ("Subject", m.subject.clone().unwrap_or_default()),
            ("BID", m.bid.clone().unwrap_or_default()),
            ("Received", fmt_date(m.received_at)),
        ] {
            let _ = writeln!(head, "{label}: {v}");
        }
        let filed = match &m.filed {
            Some((area, uid)) => format!("{area} #{uid}"),
            None => "nowhere here (passing through)".into(),
        };
        let _ = writeln!(head, "Filed: {filed}");
        for d in &deliveries {
            let to = if d.recipient.is_some() { format!(" to {}", d.to()) } else { String::new() };
            let _ = writeln!(head, "Forward: {}{to}, {}, {} tries", d.partner, d.state, d.attempts);
        }
        head.push('\n');
        t.write_text(&head).await?;
        t.write_raw(ferrite_core::message::body_of(&raw)).await?;
        t.write_text("\n").await
    }

    /// `SYSOP [code]`: over radio, a one-time code unlocks sysop commands
    /// for the rest of the session. Too many wrong codes end the session.
    async fn unlock<T: Terminal>(&mut self, t: &mut T, rest: &str) -> io::Result<Option<Flow>> {
        if !self.holds_sysop {
            t.write_text("SYSOP is for sysop accounts.\n").await?;
            return Ok(None);
        }
        if self.via != Via::Radio || self.unlocked {
            t.write_text("Sysop commands are already yours in this session.\n").await?;
            return Ok(None);
        }
        let code = if rest.is_empty() {
            t.write_text("One-time code: ").await?;
            match read(t, self.cx).await? {
                Ok(l) => l,
                Err(ended) => return Ok(Some(Flow::End(ended))),
            }
        } else {
            rest.to_string()
        };
        let now = jiff::Timestamp::now().as_second();
        let (login, peer) = (self.user.login.clone(), t.peer());
        match crate::totp::check(&self.cx.store, self.user.id, &code, now).await {
            Ok(crate::totp::Checked::Accepted) => {
                self.unlocked = true;
                tracing::info!(
                    event = "mailbox.sysop_unlocked", user = %login, %peer,
                    "mailbox: sysop commands unlocked by one-time code",
                );
                t.write_text("Sysop commands unlocked for this session.\n").await?;
                // Take the account with sysop now, so the next prompt shows it.
                return self.refresh_account(t).await;
            }
            Ok(crate::totp::Checked::Refused) => {
                self.wrong_codes += 1;
                tracing::warn!(
                    event = "mailbox.sysop_wrong_code", user = %login, %peer,
                    "mailbox: wrong one-time code for SYSOP",
                );
                if self.wrong_codes >= WRONG_CODES_PER_SESSION {
                    t.write_text("Too many wrong codes. 73.\n").await?;
                    return Ok(Some(Flow::End(Ended::LoginFailed)));
                }
                t.write_text("That code isn't right.\n").await?;
            }
            Ok(crate::totp::Checked::Locked(until)) => {
                tracing::warn!(
                    event = "mailbox.sysop_locked", user = %login, %peer, until,
                    "mailbox: one-time codes locked for SYSOP",
                );
                t.write_text(&format!(
                    "Too many wrong codes: they're refused for this account until {}.\n",
                    fmt_date(Some(until))
                ))
                .await?;
                return Ok(Some(Flow::End(Ended::LoginFailed)));
            }
            Ok(crate::totp::Checked::NotSetUp) => {
                t.write_text(
                    "No one-time code is set up for this account. Set one up in the web's \
                     settings, or with TOTP at the prompt over SSH.\n",
                )
                .await?;
            }
            Err(_) => {
                t.write_text("Codes can't be checked just now; try again shortly.\n").await?;
            }
        }
        Ok(None)
    }

    /// `TOTP [NEW | code | OFF code]`, over SSH only: set up, confirm, or
    /// remove the one-time codes that unlock sysop commands over radio.
    async fn totp<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        use crate::totp;
        let id = self.user.id;
        let now = jiff::Timestamp::now().as_second();
        let mut words = rest.split_whitespace();
        let first = words.next().map(str::to_ascii_uppercase);
        match first.as_deref() {
            None => {
                let state = self.read_store(move |s| s.totp(id)).await?;
                let text = match state
                    .as_ref()
                    .and_then(|s| s.confirmed_at.filter(|_| s.secret.is_some()))
                {
                    Some(at) => format!(
                        "One-time codes are set up (since {}). TOTP NEW replaces them; \
                         TOTP OFF code removes them.\n",
                        fmt_date(Some(at))
                    ),
                    None => "One-time codes aren't set up. TOTP NEW sets them up.\n".to_string(),
                };
                t.write_text(&text).await
            }
            Some("NEW") => {
                let Ok(secret) = totp::begin(&self.cx.store, id).await else {
                    return t
                        .write_text("Codes can't be set up just now; try again shortly.\n")
                        .await;
                };
                let uri = totp::uri(&secret, &self.user.login, &self.cx.station.callsign);
                let mut out = String::from(
                    "Scan this with an authenticator app, or type in the key below it.\n\n",
                );
                out.push_str(&totp::qr_text(&uri).unwrap_or_default());
                let _ = write!(
                    out,
                    "\nKey: {}\n(time-based, 6 digits, every 30 seconds)\n\
                     Then type TOTP and the code the app shows, to finish.\n",
                    totp::grouped(&totp::base32(&secret))
                );
                tracing::info!(
                    event = "mailbox.one_time_code_setup_started", user = %self.user.login,
                    "mailbox: one-time code setup started",
                );
                // All at once: a more-prompt part way would split the code.
                t.suspend_paging(true);
                let written = t.write_text(&out).await;
                t.suspend_paging(false);
                written
            }
            Some("OFF") => {
                let code = words.collect::<Vec<_>>().join("");
                if code.is_empty() {
                    return t
                        .write_text(
                            "TOTP OFF and a current code. Lost the app? The station's \
                             operator can remove it: ferrite-bbs user totp remove.\n",
                        )
                        .await;
                }
                match totp::check(&self.cx.store, id, &code, now).await {
                    Ok(totp::Checked::Accepted) => {
                        self.store(move |s| s.transaction(|tx| tx.totp_remove(id))).await?;
                        tracing::info!(
                            event = "mailbox.one_time_codes_removed", user = %self.user.login,
                            "mailbox: one-time codes removed",
                        );
                        t.write_text("One-time codes removed: sysop commands over radio are off.\n")
                            .await
                    }
                    Ok(totp::Checked::NotSetUp) => {
                        t.write_text("One-time codes aren't set up.\n").await
                    }
                    Ok(totp::Checked::Locked(until)) => {
                        t.write_text(&format!(
                            "Too many wrong codes: refused until {}.\n",
                            fmt_date(Some(until))
                        ))
                        .await
                    }
                    Ok(totp::Checked::Refused) => t.write_text("That code isn't right.\n").await,
                    Err(_) => t.write_text("Codes can't be checked just now.\n").await,
                }
            }
            Some(_) => match totp::confirm(&self.cx.store, id, rest, now).await {
                Ok(totp::Confirmed::Done) => {
                    tracing::info!(
                        event = "mailbox.one_time_codes_set_up", user = %self.user.login,
                        "mailbox: one-time codes set up",
                    );
                    t.write_text(
                        "One-time codes are set up. Over radio, SYSOP and a code unlock sysop \
                         commands.\n",
                    )
                    .await
                }
                Ok(totp::Confirmed::Wrong) => {
                    t.write_text(
                        "That code doesn't match. Check the phone's clock, or TOTP NEW to start \
                         again.\n",
                    )
                    .await
                }
                Ok(totp::Confirmed::NothingPending) => {
                    t.write_text("Nothing to confirm: TOTP NEW first.\n").await
                }
                Err(_) => t.write_text("Codes can't be set up just now.\n").await,
            },
        }
    }

    async fn users<T: Terminal>(&self, t: &mut T) -> io::Result<()> {
        let users = self.read_store(|s| s.users()).await?;
        let mut out = String::from("Login      Roles                 Name / home BBS\n");
        for u in users {
            let _ = writeln!(
                out,
                "{:<10} {:<21} {} {}",
                u.login,
                u.roles,
                u.name.as_deref().unwrap_or("-"),
                u.home_bbs.as_deref().unwrap_or("")
            );
        }
        t.write_text(&out).await
    }

    /// `SETROLE call roles`: everything after the call is the roles, parsed
    /// as everywhere else (F110). Nothing changes unless all of it is good.
    async fn set_role<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        let rest = rest.trim();
        let (login, roles) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if login.is_empty() || roles.trim().is_empty() {
            return t
                .write_text(&format!(
                    "Usage: SETROLE call roles (any of {})\n",
                    crate::auth::ROLES.join(", ")
                ))
                .await;
        }
        let roles = match crate::auth::parse_roles(roles) {
            Ok(r) => r,
            Err(e) => return t.write_text(&format!("Not changed: {e}.\n")).await,
        };
        let login = login.to_uppercase();
        if login.eq_ignore_ascii_case(&self.user.login) && !roles.split(',').any(|r| r == "sysop") {
            return t.write_text("Not changed: that would take away your own sysop role.\n").await;
        }
        let (l, r) = (login.clone(), roles.clone());
        let done = self
            .store(move |s| {
                let Some(u) = s.user_by_login(&l)? else { return Ok(false) };
                s.transaction(|tx| tx.set_roles(u.id, &r))?;
                Ok(true)
            })
            .await?;
        if done {
            tracing::info!(
                event = "mailbox.roles_changed", user = %self.user.login, account = %login, %roles,
                "mailbox: roles changed",
            );
            t.write_text(&format!("Roles of {login}: {roles}.\n")).await
        } else {
            t.write_text("No such user.\n").await
        }
    }

    // ---- onward connections ----

    /// `C node`: a NET/ROM circuit to another node, from this user's call,
    /// joined to the session until either end disconnects.
    async fn connect<T: Terminal>(&self, t: &mut T, rest: &str) -> io::Result<()> {
        // `C node` over NET/ROM, or `C port call` straight over AX.25.
        let words: Vec<&str> = rest.split_whitespace().collect();
        let (port, want) = match words[..] {
            [node] => (None, node),
            [port, call] => (Some(port), call),
            _ => {
                return t
                    .write_text("Usage: C node (a call or alias from N), or C port call\n")
                    .await;
            }
        };
        if self.cx.isolated {
            return t.write_text("Connecting out is off while this station is isolated.\n").await;
        }
        // The circuit carries the user's call onto the network: only an
        // account that may send, with a callsign for a login.
        if !crate::access::may_send(&self.user) {
            return t.write_text("This account can't connect out.\n").await;
        }
        let Ok(call) = self.user.login.parse::<Callsign>() else {
            return t.write_text("Connecting out needs a callsign account.\n").await;
        };
        let onward = self.cx.onward.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(onward) = onward else {
            return t.write_text("There's no NET/ROM node here.\n").await;
        };
        // An alias from the node table, or a call as given; on a port, the
        // call as given.
        let dest = match port {
            Some(_) => want.to_ascii_uppercase(),
            None => self
                .cx
                .nodes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|n| n.alias.eq_ignore_ascii_case(want) || n.call.eq_ignore_ascii_case(want))
                .map(|n| n.call.clone())
                .unwrap_or_else(|| want.to_ascii_uppercase()),
        };
        let user = call.base().to_string();
        tracing::info!(
            event = "mailbox.connect", user = %self.user.login, target = %dest,
            "mailbox: connecting out",
        );
        match port {
            Some(p) => t.write_text(&format!("Trying {dest} on {p}... (A aborts)\n")).await?,
            None => t.write_text(&format!("Trying {dest}... (A aborts)\n")).await?,
        }
        let started = std::time::Instant::now();
        let connecting = match port {
            Some(p) => onward.connect_on(&user, p, &dest),
            None => onward.connect(&user, &dest),
        };
        let Some(opened) = abortable(t, connecting).await? else {
            tracing::info!(
                event = "mailbox.connect_aborted", user = %self.user.login, target = %dest,
                "mailbox: connecting out abandoned by the user",
            );
            return t.write_text("Aborted.\n").await;
        };
        let mut link = match opened {
            Ok(link) => link,
            Err(e) => {
                tracing::info!(
                    event = "mailbox.connect_failed", user = %self.user.login, target = %dest,
                    error = %e, "mailbox: connecting out failed",
                );
                return t.write_text(&format!("{dest}: {e}\n")).await;
            }
        };
        t.write_text(&format!("Connected to {dest}. Disconnect there to come back.\n")).await?;
        t.suspend_paging(true);
        let relayed = crate::onward::relay(t, &mut link).await;
        t.suspend_paging(false);
        drop(link);
        tracing::info!(
            event = "mailbox.connect_ended", user = %self.user.login, target = %dest,
            outcome = match &relayed {
                Ok(()) => "ok",
                Err(e) if crate::gateway::left(e) => "ok",
                Err(_) => "failed",
            },
            duration_ms = started.elapsed().as_millis() as u64, "mailbox: connection out ended",
        );
        if let Err(e) = &relayed
            && let Some(bytes) = crate::gateway::overflowed(e)
        {
            tracing::warn!(
                event = "mailbox.relay_overflow", user = %self.user.login, target = %dest, bytes,
                "mailbox: more typed than the far end would take; session ended",
            );
            overflow_notice(t, &dest).await;
        }
        relayed?;
        back_at(t, &self.cx.own()).await
    }

    // ---- gateways ----

    async fn gateway<T: Terminal>(&self, t: &mut T, g: &Gateway) -> io::Result<()> {
        if self.cx.isolated {
            // Still recognized, so the name doesn't fall through to another
            // command; just not connected (F118).
            return t
                .write_text(&format!(
                    "{}: gateways are off while this station is isolated.\n",
                    g.name
                ))
                .await;
        }
        match g.kind {
            GatewayKind::Finger => {
                let (user, host) = g.target.split_once('@').unwrap_or(("", g.target.as_str()));
                let addr = if host.contains(':') { host.to_string() } else { format!("{host}:79") };
                tracing::info!(
                    event = "mailbox.gateway_finger", user = %self.user.login, gateway = %g.name,
                    target = %addr, "mailbox: gateway (finger)",
                );
                t.write_text(&format!("Trying {addr}...\n")).await?;
                match finger(&addr, user).await {
                    Ok(text) => t.write_raw(&text).await?,
                    Err(e) => {
                        tracing::info!(
                            event = "mailbox.gateway_failed", user = %self.user.login,
                            gateway = %g.name, target = %addr, error = %e,
                            "mailbox: gateway failed",
                        );
                        t.write_text(&format!("{}: {e}\n", g.name)).await?
                    }
                }
                t.write_text("\n").await
            }
            GatewayKind::Telnet => {
                let addr = if g.target.contains(':') {
                    g.target.clone()
                } else {
                    format!("{}:23", g.target)
                };
                tracing::info!(
                    event = "mailbox.gateway_telnet", user = %self.user.login, gateway = %g.name,
                    target = %addr, "mailbox: gateway (telnet)",
                );
                t.write_text(&format!("Trying {addr}... (A aborts)\n")).await?;
                let connecting = tokio::time::timeout(
                    Duration::from_secs(30),
                    ferrite_net::connect(&addr, None),
                );
                let Some(connect) = abortable(t, connecting).await? else {
                    tracing::info!(
                        event = "mailbox.connect_aborted", user = %self.user.login,
                        target = %addr, "mailbox: connecting out abandoned by the user",
                    );
                    return t.write_text("Aborted.\n").await;
                };
                match connect {
                    Ok(Ok(stream)) => {
                        t.write_text("Connected. Disconnect from the far end to come back.\n")
                            .await?;
                        match t.bridge(stream).await {
                            Ok(()) => back_at(t, &self.cx.own()).await,
                            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                                t.write_text("That gateway isn't available on this connection.\n")
                                    .await
                            }
                            Err(e) => {
                                if let Some(bytes) = crate::gateway::overflowed(&e) {
                                    tracing::warn!(
                                        event = "mailbox.relay_overflow", user = %self.user.login,
                                        gateway = %g.name, target = %addr, bytes,
                                        "mailbox: more typed than the far end would take; session ended",
                                    );
                                    overflow_notice(t, &g.name).await;
                                }
                                Err(e)
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::info!(
                            event = "mailbox.gateway_failed", user = %self.user.login,
                            gateway = %g.name, target = %addr, error = %e,
                            "mailbox: gateway failed",
                        );
                        t.write_text(&format!("{}: {e}\n", g.name)).await
                    }
                    Err(_) => {
                        tracing::info!(
                            event = "mailbox.gateway_failed", user = %self.user.login,
                            gateway = %g.name, target = %addr, error = "timed out",
                            "mailbox: gateway failed",
                        );
                        t.write_text(&format!("{}: timed out\n", g.name)).await
                    }
                }
            }
        }
    }
}

enum Flow {
    Continue,
    End(Ended),
}

#[derive(Debug, Clone, Copy)]
/// What a list command lists, as JNOS's do.
enum ListWhat {
    /// `L`, `LM`: what this user hasn't read.
    Unread,
    /// `L n [m]`: from n, to m.
    Range,
    /// `LA`: everything.
    All,
    /// `LB` bulletins, `LT` traffic.
    Kind(char),
    /// `LL n`: the last n.
    Last,
    /// `LS text`: by subject.
    Subject,
    /// `L> text`: by To.
    To,
    /// `L< text`: by From.
    From,
    /// `L@ text`: by the BBS the To address names.
    At,
    /// `LH`: held (sysops).
    Held,
}

/// RFC 1288 query: send `user`, read the reply (at most 64 KiB, 30 s).
async fn finger(addr: &str, user: &str) -> io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let work = async {
        let mut s = ferrite_net::connect(addr, None).await?;
        s.write_all(format!("{user}\r\n").as_bytes()).await?;
        let mut out = Vec::new();
        s.take(64 * 1024).read_to_end(&mut out).await?;
        Ok::<_, io::Error>(out)
    };
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out"))?
}

/// The arguments of `SP to [@ bbs] [< from] [$bid]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SendArgs {
    to: String,
    from: Option<String>,
    bid: Option<String>,
}

impl SendArgs {
    fn parse(rest: &str) -> Option<Self> {
        let mut words = rest.split_whitespace().peekable();
        let mut to = words.next()?.to_string();
        let (mut from, mut bid) = (None, None);
        while let Some(w) = words.next() {
            if w == "@" {
                to = format!("{to}@{}", words.next()?);
            } else if let Some(at) = w.strip_prefix('@') {
                to = format!("{to}@{at}");
            } else if w == "<" {
                from = Some(words.next()?.to_string());
            } else if let Some(f) = w.strip_prefix('<') {
                from = Some(f.to_string());
            } else if w == "$" {
                bid = Some(words.next()?.to_string());
            } else {
                // Anything else must be `$bid`.
                bid = Some(w.strip_prefix('$')?.to_string());
            }
        }
        if to.starts_with(['@', '<', '$']) {
            return None;
        }
        Some(Self { to: to.to_ascii_lowercase(), from, bid })
    }
}

/// `1 3-5 9` -> `[1, 3, 4, 5, 9]`. Ranges are capped at 1000 numbers.
fn numbers(s: &str) -> Vec<i64> {
    split_numbers(s).0
}

/// Leading numbers and ranges, and the text after them (e.g. a hold reason).
fn split_numbers(s: &str) -> (Vec<i64>, String) {
    let mut out = Vec::new();
    let mut words = s.split_whitespace().peekable();
    while let Some(w) = words.peek() {
        let parsed = match w.split_once('-') {
            Some((a, b)) => match (a.parse::<i64>(), b.parse::<i64>()) {
                (Ok(a), Ok(b)) if a <= b && b - a < 1000 => Some((a..=b).collect::<Vec<_>>()),
                _ => None,
            },
            None => w.parse::<i64>().ok().map(|n| vec![n]),
        };
        match parsed {
            Some(ns) => {
                out.extend(ns);
                words.next();
            }
            None => break,
        }
    }
    (out, words.collect::<Vec<_>>().join(" "))
}

fn fmt_date(t: Option<i64>) -> String {
    t.and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

fn list_line(e: &ListEntry) -> String {
    let stat = format!(
        "{}{}{}",
        e.kind.unwrap_or('?'),
        if e.read { ' ' } else { 'N' },
        if e.held.is_some() { 'H' } else { ' ' }
    );
    let date = e
        .date_sent
        .or(e.received_at)
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map(|t| t.strftime("%m%d/%H%M").to_string())
        .unwrap_or_else(|| "    /    ".into());
    let short = |s: Option<&str>, n: usize| {
        let s = s.unwrap_or_default();
        let s = s.split('@').next().unwrap_or(s);
        s.chars().take(n).collect::<String>()
    };
    let to = e.to_addr.as_deref().unwrap_or_default();
    let to: String = to.chars().take(12).collect();
    let subject: String = e.subject.as_deref().unwrap_or_default().chars().take(30).collect();
    format!(
        "{:>4}  {stat}  {:>5} {to:<12} {:<10} {date}  {subject}",
        e.uid,
        e.size,
        short(e.from_addr.as_deref(), 10)
    )
}

/// How many waiting deliveries `LF` lists.
const QUEUE_LISTED: i64 = 200;

fn queue_line(l: &ferrite_store::QueueListing) -> String {
    let date = l
        .received_at
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map(|t| t.strftime("%m%d/%H%M").to_string())
        .unwrap_or_else(|| "    /    ".into());
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let from = l.from_addr.as_deref().unwrap_or_default();
    let from = from.split('@').next().unwrap_or(from);
    format!(
        "{:>6} {:<9} {}  {:>5} {:<12} {:<10} {date}  {}",
        l.message_id,
        cut(&l.partner, 9),
        l.kind.unwrap_or('?'),
        l.size,
        cut(l.to(), 12),
        cut(from, 10),
        cut(l.subject.as_deref().unwrap_or_default(), 30)
    )
}

/// A command for the log, as typed but with any one-time code hidden
/// (`SYSOP 123456`, `TOTP 123456`, `TOTP OFF 123456`): it's a credential
/// for half a minute, and the log keeps no credentials. Passwords and
/// message text are typed at their own prompts, never on a command line.
fn logged_command(cmd: &str, rest: &str) -> String {
    let secret = matches!(cmd, "SYSOP" | "TOTP");
    let words: Vec<&str> = rest
        .split_whitespace()
        .map(|w| if secret && w.bytes().all(|b| b.is_ascii_digit()) { "***" } else { w })
        .collect();
    if words.is_empty() { cmd.to_string() } else { format!("{cmd} {}", words.join(" ")) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_time_codes_are_kept_out_of_the_log() {
        use super::logged_command as l;
        assert_eq!(l("SYSOP", "123456"), "SYSOP ***");
        assert_eq!(l("TOTP", "OFF 654321"), "TOTP OFF ***");
        assert_eq!(l("TOTP", "NEW"), "TOTP NEW");
        assert_eq!(l("SYSOP", ""), "SYSOP");
        assert_eq!(l("R", "12"), "R 12", "only codes are hidden");
        assert_eq!(l("SP", "q4ghi@q2xyz  $1_Q1ABC"), "SP q4ghi@q2xyz $1_Q1ABC");
    }

    use super::*;

    #[test]
    fn send_args() {
        let a = SendArgs::parse("Q3DEF @ Q2XYZ $1234_Q1ABC").unwrap();
        assert_eq!(
            a,
            SendArgs { to: "q3def@q2xyz".into(), from: None, bid: Some("1234_Q1ABC".into()) }
        );
        let a = SendArgs::parse("tech@ww < q5jkl").unwrap();
        assert_eq!((a.to.as_str(), a.from.as_deref()), ("tech@ww", Some("q5jkl")));
        assert_eq!(SendArgs::parse("").map(|a| a.to), None);
        assert_eq!(SendArgs::parse("q3def extra"), None);
    }

    #[test]
    fn number_ranges() {
        assert_eq!(numbers("1 3-5 9"), vec![1, 3, 4, 5, 9]);
        assert_eq!(split_numbers("4 7 spam from q5jkl"), (vec![4, 7], "spam from q5jkl".into()));
        assert!(numbers("1-100000").is_empty(), "absurd ranges are refused");
    }

    #[test]
    fn body_after_headers() {}
}
