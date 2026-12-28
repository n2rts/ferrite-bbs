//! APRS-IS client: logs in with a server-side filter, sends position and status
//! beacons, logs what it hears, and reconnects with backoff.
//!
//! Formats from the APRS Protocol Reference 1.0.1 (position reports, status
//! reports, position ambiguity) and the APRS-IS documentation (login line,
//! `TCPIP*` path, `#` server comments).

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

/// The `[aprs]` settings live in `ferrite-config` with the rest of the
/// configuration.
pub use ferrite_config::{Aprs as Config, AprsBeacon as Beacon};

/// The software's tocall: APZ is the range for experimental software.
pub const TOCALL: &str = "APZFER";

/// `DDMM.mmN` and `DDDMM.mmW`, with `ambiguity` trailing digits blanked
/// (APRS Protocol Reference, chapter 6).
pub fn format_position(lat: f64, lon: f64, ambiguity: u8) -> Option<(String, String)> {
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let part = |v: f64, deg_digits: usize| {
        let a = v.abs();
        let mut deg = a.trunc() as u32;
        let mut min = ((a - a.trunc()) * 60.0 * 100.0).round() / 100.0;
        if min >= 60.0 {
            deg += 1;
            min = 0.0;
        }
        format!("{deg:0deg_digits$}{min:05.2}")
    };
    let mut la = part(lat, 2);
    let mut lo = part(lon, 3);
    // Blank digits from the right, keeping the decimal point:
    // 4103.45 -> "4103.4 " -> "4103.  " -> "410 .  " -> "41  .  ".
    for s in [&mut la, &mut lo] {
        blank_digits(s, ambiguity.min(4));
    }
    la.push(if lat >= 0.0 { 'N' } else { 'S' });
    lo.push(if lon >= 0.0 { 'E' } else { 'W' });
    Some((la, lo))
}

/// Replaces the last `n` digits of `s` with spaces, leaving the `.` in place.
fn blank_digits(s: &mut String, n: u8) {
    let mut chars: Vec<char> = s.chars().collect();
    let mut left = n;
    for c in chars.iter_mut().rev() {
        if left == 0 {
            break;
        }
        if c.is_ascii_digit() {
            *c = ' ';
            left -= 1;
        }
    }
    *s = chars.into_iter().collect();
}

/// The position report's information field, or `None` if there's no position.
pub fn position_report(b: &Beacon) -> Option<String> {
    let comment = b.comment.as_deref().unwrap_or("");
    if let Some(raw) = &b.position {
        return Some(format!("!{raw}{comment}"));
    }
    let (lat, lon) = format_position(b.latitude?, b.longitude?, b.ambiguity)?;
    let mut sym = b.symbol.chars();
    let (table, code) = (sym.next().unwrap_or('/'), sym.next().unwrap_or('B'));
    Some(format!("!{lat}{table}{lon}{code}{comment}"))
}

/// A complete packet from `call` with the APRS-IS path.
pub fn packet(call: &str, info: &str) -> String {
    format!("{call}>{TOCALL},TCPIP*:{info}")
}

/// The APRS-IS passcode for a callsign: the standard hash of the base call
/// (SSID dropped, upper case), as APRS software computes it when none is
/// configured. The server's `# logresp` says whether it was accepted.
pub fn passcode(call: &str) -> i32 {
    let base = call.split('-').next().unwrap_or(call).to_ascii_uppercase();
    let mut hash: u16 = 0x73e2;
    for pair in base.as_bytes().chunks(2) {
        hash ^= u16::from(pair[0]) << 8;
        if let Some(&b) = pair.get(1) {
            hash ^= u16::from(b);
        }
    }
    i32::from(hash & 0x7fff)
}

/// The login line.
pub fn login_line(call: &str, passcode: i32, filter: Option<&str>) -> String {
    let mut l =
        format!("user {call} pass {passcode} vers ferrite-bbs {}", env!("CARGO_PKG_VERSION"));
    if let Some(f) = filter.filter(|f| !f.trim().is_empty()) {
        l.push_str(&format!(" filter {f}"));
    }
    l
}

/// Resolves once `stop` turns true. The borrow guard is dropped inside, so
/// callers stay `Send`.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// What the client is doing, for `status`: shared between the client and
/// whoever reports on it.
#[derive(Debug, Clone, Default)]
pub struct Status(std::sync::Arc<std::sync::Mutex<State>>);

/// The client's state. Times are unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// Connected since, while connected.
    pub connected_since: Option<i64>,
    /// The server says this login is verified (beacons can go).
    pub verified: bool,
    /// Not connected since, and why as of the latest attempt; none while
    /// connected or before the first attempt.
    pub down_since: Option<i64>,
    pub error: Option<String>,
    /// When the server last sent anything: a packet or a comment.
    pub last_heard: Option<i64>,
}

impl Status {
    pub fn get(&self) -> State {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn connected(&self) {
        self.update(|s| {
            *s = State {
                connected_since: Some(unix_now()),
                last_heard: s.last_heard,
                ..State::default()
            }
        });
    }

    fn disconnected(&self, why: String) {
        self.update(|s| {
            s.connected_since = None;
            s.verified = false;
            s.down_since = s.down_since.or(Some(unix_now()));
            s.error = Some(why);
        });
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// How the client treats a quiet connection. A server sends a `#` comment
/// whenever the connection has been quiet (javAPRSSrvr's `KeepAliveInterval`,
/// 20 seconds by default), so a connection with nothing at all for
/// `silence` is dead: one that died along the way, with no reset, would
/// otherwise be found only at the next beacon. After `keepalive` with
/// nothing sent, the client sends a comment of its own, which servers
/// ignore, so whatever is in between keeps the connection.
///
/// Between connections the client waits `first_backoff`, doubled after
/// each failure up to `max_backoff`. A connection that lasted `stable`
/// starts it over: it worked, so whatever ended it is no reason to wait
/// longer each time.
#[derive(Debug, Clone, Copy)]
struct Timing {
    silence: Duration,
    keepalive: Duration,
    first_backoff: Duration,
    max_backoff: Duration,
    stable: Duration,
}

/// The client's own keepalive: a comment line, which servers ignore.
const KEEPALIVE: &[u8] = b"# ferrite-bbs keepalive\r\n";

const TIMING: Timing = Timing {
    silence: Duration::from_secs(120),
    keepalive: Duration::from_secs(240),
    first_backoff: Duration::from_secs(5),
    max_backoff: Duration::from_secs(5 * 60),
    stable: Duration::from_secs(60),
};

/// A message to this station's APRS call, for whoever files it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// The sender's call, as it came.
    pub from: String,
    pub text: String,
    /// Which message this is, to say back in [`Filed`].
    pub key: String,
}

/// Whether a [`Received`] message was stored: only then is it acknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filed {
    pub key: String,
    pub stored: bool,
}

/// Messages and queries to this station's call (APRS Protocol Reference
/// 1.0.1, chapters 14 and 15).
///
/// A message is handed to the inbox once and acknowledged only when it has
/// been stored ([`Filed`]): a sender repeats a numbered message until it
/// hears an ack, so an ack must never stand for a message that was lost.
/// A repeat while it's being stored is ignored; once stored, each repeat is
/// acknowledged again (the last ack may have been lost). If the inbox can't
/// take it (full, or gone), or storing fails, nothing is acknowledged and
/// the next repeat tries again. Numbered messages are known by sender and
/// id, others by sender and text. This memory doesn't survive a restart: a
/// message whose ack was lost then may be stored twice, never lost.
///
/// `?APRST` and `?PING?` are answered with the query's header as it
/// arrived, `?APRSP` and `?APRSS` with the beacon's position and status.
/// Replies need a verified login, and a sender gets at most one query
/// answer a [`REPLY_EVERY`].
#[derive(Debug, Default)]
struct Messaging {
    inbox: Option<mpsc::Sender<Received>>,
    /// What the inbox says it stored.
    filed: Option<mpsc::Receiver<Filed>>,
    /// Messages handed on, by key: being stored, or stored.
    seen: std::collections::HashMap<String, Seen>,
    /// When each sender was last answered.
    replied: std::collections::HashMap<String, tokio::time::Instant>,
}

#[derive(Debug, Clone)]
struct Seen {
    stored: bool,
    from: String,
    id: Option<String>,
    at: tokio::time::Instant,
}

/// The longest a stored message is remembered.
const REMEMBER: Duration = Duration::from_secs(2 * 3600);
/// The longest a message waits to be stored before a repeat may try again.
const PENDING: Duration = Duration::from_secs(5 * 60);
/// A sender's replies come no closer together than this.
const REPLY_EVERY: Duration = Duration::from_secs(30);

/// A message or query to `call` in an APRS-IS line: the sender, the header
/// (`SRC>DEST,PATH`), the text, and the message id if it has one.
fn addressed_to<'a>(
    line: &'a str,
    call: &str,
) -> Option<(&'a str, &'a str, &'a str, Option<&'a str>)> {
    let (header, info) = line.split_once(':')?;
    let from = header.split('>').next()?;
    let rest = info.strip_prefix(':')?;
    if rest.len() < 10 || rest.as_bytes()[9] != b':' {
        return None;
    }
    if !rest[..9].trim().eq_ignore_ascii_case(call) {
        return None;
    }
    let body = &rest[10..];
    // `{id`, or `{id}ack` (the reply-ack form): the id alone.
    match body.rsplit_once('{') {
        Some((text, tail)) => {
            let id = tail.split('}').next().unwrap_or("");
            let ok = (1..=5).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric());
            Some((from, header, text, ok.then_some(id)))
        }
        None => Some((from, header, body, None)),
    }
}

/// The login filter, with a group-message filter for this station's own
/// call (`g/CALL`, APRS-IS server-side filters) added unless it's there: a
/// range filter alone may not pass the messages addressed to it.
fn with_messages(filter: Option<&str>, call: &str) -> String {
    let own = format!("g/{call}");
    match filter.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) if f.split_whitespace().any(|p| p.eq_ignore_ascii_case(&own)) => f.to_string(),
        Some(f) => format!("{f} {own}"),
        None => own,
    }
}

/// An APRS message to `to`: the addressee padded to nine characters.
fn message(call: &str, to: &str, text: &str) -> String {
    let to: String = to.chars().take(9).collect();
    packet(call, &format!(":{to:<9}:{text}"))
}

/// Runs the client until `stop`, keeping `status` current. `passcode` -1
/// logs in receive-only.
pub async fn run(
    cfg: Config,
    call: String,
    passcode: i32,
    status: Status,
    stop: watch::Receiver<bool>,
) {
    run_timed(cfg, call, passcode, status, stop, TIMING, None).await;
}

/// [`run`], passing messages to this station's call to `inbox`, which
/// says on `filed` whether each was stored (only then is it acknowledged).
pub async fn run_with_inbox(
    cfg: Config,
    call: String,
    passcode: i32,
    status: Status,
    stop: watch::Receiver<bool>,
    inbox: mpsc::Sender<Received>,
    filed: mpsc::Receiver<Filed>,
) {
    run_timed(cfg, call, passcode, status, stop, TIMING, Some((inbox, filed))).await;
}

async fn run_timed(
    cfg: Config,
    call: String,
    passcode: i32,
    status: Status,
    mut stop: watch::Receiver<bool>,
    timing: Timing,
    inbox: Option<(mpsc::Sender<Received>, mpsc::Receiver<Filed>)>,
) {
    let Some(server) = cfg.server.clone() else { return };
    let mut backoff = timing.first_backoff;
    let mut log = PacketLog::new(cfg.log.clone(), cfg.log_max_bytes);
    let (inbox, filed) = inbox.map_or((None, None), |(i, f)| (Some(i), Some(f)));
    let mut messaging = Messaging { inbox, filed, ..Default::default() };
    loop {
        let started = tokio::time::Instant::now();
        let session = connect_and_serve(
            &cfg,
            &server,
            &call,
            passcode,
            &status,
            stop.clone(),
            &mut log,
            timing,
            &mut messaging,
        );
        let result = tokio::select! {
            result = session => result,
            () = stopped(&mut stop) => return,
        };
        if started.elapsed() >= timing.stable {
            backoff = timing.first_backoff;
        }
        {
            match result {
                Ok(()) => {
                    status.disconnected("connection closed".into());
                    tracing::info!(
                        event = "aprs_is.connection_closed", target = %server,
                        "aprs-is: connection closed",
                    )
                }
                Err(e) => {
                    status.disconnected(e.to_string());
                    tracing::warn!(
                        event = "aprs_is.connection_failed", target = %server, error = %e,
                        "aprs-is: connection failed",
                    )
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            () = stopped(&mut stop) => return,
        }
        backoff = (backoff * 2).min(timing.max_backoff);
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_and_serve(
    cfg: &Config,
    server: &str,
    call: &str,
    passcode: i32,
    status: &Status,
    mut stop: watch::Receiver<bool>,
    log: &mut PacketLog,
    timing: Timing,
    messaging: &mut Messaging,
) -> std::io::Result<()> {
    let stream =
        tokio::time::timeout(Duration::from_secs(30), ferrite_net::connect(server, cfg.source))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")
            })??;
    status.connected();
    let (r, mut w) = stream.into_split();
    let mut r = BufReader::new(r);
    w.write_all(
        format!(
            "{}\r\n",
            login_line(call, passcode, Some(&with_messages(cfg.filter.as_deref(), call)))
        )
        .as_bytes(),
    )
    .await?;
    tracing::info!(event = "aprs_is.login_sent", target = %server, %call, "aprs-is: login sent");
    let (mut heard, mut said) = (tokio::time::Instant::now(), tokio::time::Instant::now());

    // Beacons go only once the server says this login is verified, on this
    // connection: an unverified login is receive-only (F68).
    let interval = Duration::from_secs(cfg.beacon.interval_minutes * 60);
    let wants_beacons = cfg.beacon.interval_minutes > 0 && passcode >= 0;
    let mut verified = false;
    let mut next_beacon = tokio::time::Instant::now();
    let mut line = Vec::new();
    loop {
        tokio::select! {
            n = r.read_until(b'\n', &mut line) => {
                if n? == 0 {
                    return Ok(());
                }
                let text = String::from_utf8_lossy(&line).trim_end().to_string();
                line.clear();
                heard = tokio::time::Instant::now();
                status.update(|s| s.last_heard = Some(unix_now()));
                if let Some(c) = text.strip_prefix('#') {
                    match logresp(c, call) {
                        Some(true) => {
                            status.update(|s| s.verified = true);
                            tracing::info!(
                                event = "aprs_is.login_verified", reply = %c.trim(),
                                "aprs-is: login verified",
                            );
                            if !verified {
                                verified = true;
                                next_beacon = tokio::time::Instant::now() + Duration::from_secs(5);
                            }
                        }
                        Some(false) => {
                            status.update(|s| s.verified = false);
                            if wants_beacons {
                                tracing::warn!(
                                    event = "aprs_is.login_not_verified", reply = %c.trim(),
                                    "aprs-is: login not verified (check the passcode); \
                                     receive-only, no beacons",
                                );
                            } else {
                                tracing::info!(
                                    event = "aprs_is.receive_only_login", reply = %c.trim(),
                                    "aprs-is: receive-only login",
                                );
                            }
                            verified = false;
                        }
                        None => {}
                    }
                } else if !text.is_empty() {
                    log.write(&text).await;
                    let can_reply = verified && passcode >= 0;
                    for reply in messaging.heard(&text, call, &cfg.beacon, can_reply) {
                        w.write_all(format!("{reply}\r\n").as_bytes()).await?;
                        said = tokio::time::Instant::now();
                    }
                }
            }
            Some(f) = recv_filed(&mut messaging.filed) => {
                for reply in messaging.stored(&f, call, verified && passcode >= 0) {
                    w.write_all(format!("{reply}\r\n").as_bytes()).await?;
                    said = tokio::time::Instant::now();
                }
            }
            () = tokio::time::sleep_until(next_beacon), if wants_beacons && verified => {
                if let Some(info) = position_report(&cfg.beacon) {
                    w.write_all(format!("{}\r\n", packet(call, &info)).as_bytes()).await?;
                }
                if let Some(status) = &cfg.beacon.status {
                    w.write_all(format!("{}\r\n", packet(call, &format!(">{status}"))).as_bytes()).await?;
                }
                tracing::debug!(event = "aprs_is.beacon_sent", %call, "aprs-is: beacon sent");
                next_beacon = tokio::time::Instant::now() + interval;
                said = tokio::time::Instant::now();
            }
            () = tokio::time::sleep_until(heard + timing.silence) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("nothing from the server for {} s", timing.silence.as_secs()),
                ));
            }
            () = tokio::time::sleep_until(said + timing.keepalive) => {
                w.write_all(KEEPALIVE).await?;
                said = tokio::time::Instant::now();
            }
            () = stopped(&mut stop) => return Ok(()),
        }
    }
}

/// A server comment that answers a login (`logresp CALL verified, server X`
/// or `... unverified, ...`) for `call`: whether it was verified. `None` for
/// anything else, or a reply about another call.
fn logresp(comment: &str, call: &str) -> Option<bool> {
    let mut w = comment.split_whitespace();
    if !w.next()?.eq_ignore_ascii_case("logresp") || !w.next()?.eq_ignore_ascii_case(call) {
        return None;
    }
    match w.next()?.trim_end_matches(',').to_ascii_lowercase().as_str() {
        "verified" => Some(true),
        _ => Some(false),
    }
}

impl Messaging {
    /// What `line` asks of this station, if it's addressed to `call`: the
    /// packets to send back. A message is passed on to the inbox once.
    fn heard(&mut self, line: &str, call: &str, beacon: &Beacon, can_reply: bool) -> Vec<String> {
        let Some((from, header, text, id)) = addressed_to(line, call) else { return vec![] };
        let now = tokio::time::Instant::now();
        let mut out = Vec::new();
        // An acknowledgement (or rejection) of something sent: nothing here
        // sends messages that want one.
        if (text.starts_with("ack") || text.starts_with("rej")) && id.is_none() {
            return out;
        }
        if let Some(query) = text.strip_prefix('?') {
            self.replied.retain(|_, t| now.duration_since(*t) < REPLY_EVERY);
            if !can_reply || self.replied.contains_key(from) {
                return out;
            }
            let query = query.split_whitespace().next().unwrap_or("");
            match query {
                "APRST" | "PING?" => out.push(message(call, from, header)),
                "APRSP" => out.extend(position_report(beacon).map(|p| packet(call, &p))),
                "APRSS" => {
                    out.extend(beacon.status.as_ref().map(|s| packet(call, &format!(">{s}"))))
                }
                _ => {}
            }
            if !out.is_empty() {
                self.replied.insert(from.to_string(), now);
                tracing::debug!(
                    event = "aprs_is.query_answered", from = %from, command = %query,
                    "aprs-is: query answered",
                );
            }
            return out;
        }
        self.seen
            .retain(|_, s| now.duration_since(s.at) < if s.stored { REMEMBER } else { PENDING });
        // Numbered and unnumbered messages apart: an id can't stand for a text.
        let key = match id {
            Some(id) => format!("{} id {id}", from.to_ascii_uppercase()),
            None => format!("{} text {text}", from.to_ascii_uppercase()),
        };
        match self.seen.get(&key) {
            // Stored: acknowledged again, as the last ack may have been lost.
            Some(s) if s.stored => {
                if let (Some(id), true) = (id, can_reply) {
                    out.push(message(call, from, &format!("ack{id}")));
                }
            }
            // Being stored: the ack comes when it is.
            Some(_) => {}
            None => {
                let Some(inbox) = &self.inbox else { return out };
                let handed =
                    Received { from: from.to_string(), text: text.to_string(), key: key.clone() };
                match inbox.try_send(handed) {
                    Ok(()) => {
                        tracing::info!(
                            event = "aprs_is.message_received", from = %from,
                            "aprs-is: message received",
                        );
                        let id = id.map(String::from);
                        let seen = Seen { stored: false, from: from.to_string(), id, at: now };
                        self.seen.insert(key, seen);
                    }
                    // Not taken: no ack, so the sender's next repeat tries again.
                    Err(e) => tracing::warn!(
                        event = "aprs_is.message_not_taken", from = %from,
                        reason = if matches!(e, mpsc::error::TrySendError::Full(_)) { "inbox full" } else { "inbox gone" },
                        "aprs-is: message not taken; not acknowledged",
                    ),
                }
            }
        }
        out
    }

    /// The inbox's word on a message: stored, it's acknowledged now (if it
    /// has an id and the login is verified); not stored, it's forgotten, so
    /// the sender's next repeat tries again.
    fn stored(&mut self, f: &Filed, call: &str, can_reply: bool) -> Vec<String> {
        if !f.stored {
            self.seen.remove(&f.key);
            return vec![];
        }
        let Some(s) = self.seen.get_mut(&f.key) else { return vec![] };
        s.stored = true;
        s.at = tokio::time::Instant::now();
        match (&s.id, can_reply) {
            (Some(id), true) => vec![message(call, &s.from, &format!("ack{id}"))],
            _ => vec![],
        }
    }
}

/// The next word from the inbox, if there is one to hear from.
async fn recv_filed(filed: &mut Option<mpsc::Receiver<Filed>>) -> Option<Filed> {
    match filed {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The packet log: appends, rotating to `<log>.1` past the size limit. A
/// failure is reported (operation and path, never the packet), at most
/// every ten minutes while it lasts, and its end is reported with how many
/// packets went unlogged. Reception goes on regardless (F106).
#[derive(Debug)]
pub struct PacketLog {
    path: Option<std::path::PathBuf>,
    max_bytes: u64,
    trouble: ferrite_core::trouble::Trouble,
    /// Rotation failing doesn't lose packets (the log just grows), so it's
    /// reported apart from writing.
    rotation: ferrite_core::trouble::Trouble,
    /// Packets that couldn't be logged, since the start.
    pub dropped: u64,
    dropped_now: u64,
}

impl PacketLog {
    pub fn new(path: Option<std::path::PathBuf>, max_bytes: u64) -> Self {
        Self {
            path,
            max_bytes,
            trouble: ferrite_core::trouble::Trouble::new(Duration::from_secs(600)),
            rotation: ferrite_core::trouble::Trouble::new(Duration::from_secs(600)),
            dropped: 0,
            dropped_now: 0,
        }
    }

    /// Whether writing to the log is failing now.
    pub fn failing(&self) -> bool {
        self.trouble.failing()
    }

    /// Logs a packet heard.
    pub async fn write(&mut self, text: &str) {
        let Some(path) = self.path.clone() else { return };
        let now = std::time::Instant::now();
        match self.rotate(&path).await {
            Ok(()) => {
                if let ferrite_core::trouble::Say::Recovered { after } = self.rotation.ok(now) {
                    tracing::info!(
                        event = "aprs_is.packet_log_rotates", path = %path.display(),
                        failed_for_secs = after.as_secs(), "aprs-is: the packet log rotates again",
                    );
                }
            }
            Err(e) => {
                if let ferrite_core::trouble::Say::Failing { since, repeats } =
                    self.rotation.failed(now)
                {
                    tracing::warn!(
                        event = "aprs_is.packet_log_rotate_failed", path = %path.display(),
                        error = %e, failed_for_secs = since.as_secs(), repeats,
                        "aprs-is: the packet log can't be rotated; it keeps growing",
                    );
                }
            }
        }
        match self.append(&path, text).await {
            Ok(()) => {
                if let ferrite_core::trouble::Say::Recovered { after } = self.trouble.ok(now) {
                    tracing::info!(
                        event = "aprs_is.packet_log_works", path = %path.display(),
                        packets = std::mem::take(&mut self.dropped_now),
                        failed_for_secs = after.as_secs(), "aprs-is: the packet log works again",
                    );
                }
            }
            Err((op, e)) => {
                self.dropped += 1;
                self.dropped_now += 1;
                if let ferrite_core::trouble::Say::Failing { since, repeats } =
                    self.trouble.failed(now)
                {
                    tracing::warn!(
                        event = "aprs_is.packet_log_failed", path = %path.display(), operation = op,
                        error = %e, failed_for_secs = since.as_secs(), repeats,
                        "aprs-is: packets aren't being logged",
                    );
                }
            }
        }
    }

    async fn append(
        &self,
        path: &std::path::Path,
        text: &str,
    ) -> Result<(), (&'static str, std::io::Error)> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
            .map_err(|e| ("opening", e))?;
        f.write_all(format!("{stamp} {text}\n").as_bytes()).await.map_err(|e| ("writing", e))?;
        // Tokio can finish a file write in the background. Observe its result
        // before reporting recovery or checking the size for rotation.
        f.flush().await.map_err(|e| ("flushing", e))
    }

    /// Moves the log to `<log>.1` once it's past the size limit.
    async fn rotate(&self, path: &std::path::Path) -> std::io::Result<()> {
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.len() > self.max_bytes => {
                let mut old = path.to_path_buf().into_os_string();
                old.push(".1");
                tokio::fs::rename(path, &old).await
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_and_ambiguity() {
        let (la, lo) = format_position(41.0575, -73.80, 0).unwrap();
        assert_eq!((la.as_str(), lo.as_str()), ("4103.45N", "07348.00W"));
        let (la, lo) = format_position(41.0575, -73.80, 2).unwrap();
        assert_eq!((la.as_str(), lo.as_str()), ("4103.  N", "07348.  W"));
        let (la, _) = format_position(41.0575, -73.80, 4).unwrap();
        assert_eq!(la, "41  .  N");
        let (la, lo) = format_position(-33.5, 151.25, 0).unwrap();
        assert_eq!((la.as_str(), lo.as_str()), ("3330.00S", "15115.00E"));
        assert_eq!(format_position(91.0, 0.0, 0), None);
        // Rounding up to 60 minutes carries into the degrees.
        assert_eq!(format_position(40.99999, 0.0, 0).unwrap().0, "4100.00N");
    }

    /// F106: a log that can't be written counts what it loses and works again
    /// once it can; one that can't rotate keeps every packet.
    #[tokio::test]
    async fn the_packet_log_reports_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("aprs.log");
        let mut log = PacketLog::new(Some(path.clone()), 64);
        log.write("Q2XYZ>APRS:>one").await;
        log.write("Q2XYZ>APRS:>two").await;
        assert_eq!(log.dropped, 2, "no directory yet");
        assert!(log.failing());
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        log.write("Q2XYZ>APRS:>three").await;
        assert!(!log.failing(), "works again");
        assert!(std::fs::read_to_string(&path).unwrap().contains(">three"));

        // The rotated name is taken by a directory: rotation fails, logging
        // goes on.
        std::fs::create_dir(dir.path().join("sub").join("aprs.log.1")).unwrap();
        for i in 0..5 {
            log.write(&format!("Q2XYZ>APRS:>more {i} and some length to pass the limit")).await;
        }
        assert_eq!(log.dropped, 2, "nothing lost to a failed rotation");
        assert!(std::fs::read_to_string(&path).unwrap().contains(">more 4"));
    }

    #[test]
    fn login_replies() {
        assert_eq!(logresp(" logresp Q1ABC verified, server T2TEST", "Q1ABC"), Some(true));
        assert_eq!(logresp(" logresp q1abc unverified, server T2TEST", "Q1ABC"), Some(false));
        assert_eq!(logresp(" logresp Q2XYZ verified, server T2TEST", "Q1ABC"), None, "not us");
        assert_eq!(logresp(" aprsc 2.1 server", "Q1ABC"), None);
    }

    #[test]
    fn passcode_hash() {
        // The widely published example: N0CALL logs in with 13023.
        assert_eq!(passcode("N0CALL"), 13023);
        assert_eq!(passcode("n0call-4"), 13023, "SSID and case don't matter");
    }

    #[test]
    fn reports_and_login() {
        let mut b = Beacon {
            latitude: Some(41.0575),
            longitude: Some(-73.80),
            ambiguity: 2,
            ..Default::default()
        };
        b.comment = Some(" Q1ABC BBS".into());
        assert_eq!(position_report(&b).unwrap(), "!4103.  N/07348.  WB Q1ABC BBS");
        // The JNOS-style ready-made position is used as given.
        let b = Beacon { position: Some("4103.  N/07348.  WB".into()), ..Default::default() };
        assert_eq!(position_report(&b).unwrap(), "!4103.  N/07348.  WB");
        assert_eq!(position_report(&Beacon::default()), None);
        assert_eq!(packet("Q1ABC-4", ">BBS"), "Q1ABC-4>APZFER,TCPIP*:>BBS");
        assert!(login_line("Q1ABC-4", -1, Some("r/41/-73/50")).ends_with(" filter r/41/-73/50"));
        assert!(!login_line("Q1ABC-4", 1234, None).contains("filter"));
    }

    #[tokio::test]
    async fn logs_in_beacons_and_logs() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("aprs.log");
        let cfg = Config {
            server: Some(addr.to_string()),
            filter: Some("r/41/-73/50".into()),
            beacon: Beacon {
                interval_minutes: 10,
                position: Some("4103.  N/07348.  WB".into()),
                status: Some("Q1ABC BBS".into()),
                ..Default::default()
            },
            log: Some(log.clone()),
            ..Default::default()
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let status = Status::default();
        let client = tokio::spawn(run(cfg, "Q1ABC-4".into(), 12345, status.clone(), stop_rx));
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r);
        let mut l = String::new();
        r.read_line(&mut l).await.unwrap();
        assert!(l.starts_with("user Q1ABC-4 pass 12345 vers ferrite-bbs"), "{l}");
        w.write_all(b"# logresp Q1ABC-4 verified, server TEST\r\nQ3DEF>APRS,TCPIP*:>hello\r\n")
            .await
            .unwrap();
        let mut beacons = Vec::new();
        for _ in 0..2 {
            let mut l = String::new();
            r.read_line(&mut l).await.unwrap();
            beacons.push(l.trim_end().to_string());
        }
        assert_eq!(
            beacons,
            vec!["Q1ABC-4>APZFER,TCPIP*:!4103.  N/07348.  WB", "Q1ABC-4>APZFER,TCPIP*:>Q1ABC BBS"]
        );
        let st = status.get();
        assert!(st.connected_since.is_some() && st.verified && st.last_heard.is_some(), "{st:?}");
        assert_eq!((st.down_since, st.error.as_deref()), (None, None));
        // The server goes: down since now, and why.
        drop((r, w));
        for _ in 0..100 {
            if status.get().down_since.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let st = status.get();
        assert!(st.connected_since.is_none() && !st.verified && st.down_since.is_some(), "{st:?}");
        assert_eq!(st.error.as_deref(), Some("connection closed"));
        stop_tx.send(true).unwrap();
        client.await.unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(logged.contains("Q3DEF>APRS,TCPIP*:>hello"), "{logged}");
    }

    #[test]
    fn the_filter_asks_for_messages_to_us() {
        assert_eq!(with_messages(Some("r/41/-73/50"), "Q1ABC-4"), "r/41/-73/50 g/Q1ABC-4");
        assert_eq!(
            with_messages(Some("r/41/-73/50 g/q1abc-4"), "Q1ABC-4"),
            "r/41/-73/50 g/q1abc-4"
        );
        assert_eq!(with_messages(None, "Q1ABC-4"), "g/Q1ABC-4");
        assert_eq!(with_messages(Some("  "), "Q1ABC-4"), "g/Q1ABC-4");
    }

    /// Messages and queries to this station's call, as an APRS-IS line
    /// brings them (APRS Protocol Reference 1.0.1, chapters 14 and 15).
    #[test]
    fn what_is_addressed_to_us() {
        fn to_us(l: &str) -> Option<(&str, &str, &str, Option<&str>)> {
            addressed_to(l, "Q1ABC-4")
        }
        assert_eq!(
            to_us("Q3DEF-9>APRS,TCPIP*,qAC,T2X::Q1ABC-4  :Hello there{42"),
            Some(("Q3DEF-9", "Q3DEF-9>APRS,TCPIP*,qAC,T2X", "Hello there", Some("42")))
        );
        // The reply-ack form: the id alone.
        assert_eq!(to_us("Q3DEF>APRS::Q1ABC-4  :Hi{AB}CD").map(|m| m.3), Some(Some("AB")));
        assert_eq!(to_us("Q3DEF>APRS::q1abc-4  :no id").map(|m| (m.2, m.3)), Some(("no id", None)));
        assert_eq!(to_us("Q3DEF>APRS::Q5JKL    :not ours{1"), None);
        assert_eq!(to_us("Q3DEF>APRS:!4103.  N/07348.  W-"), None, "a position");
        assert_eq!(to_us("Q3DEF>APRS::Q1ABC-4:short"), None, "a malformed addressee");
    }

    const US: &str = "Q1ABC-4";
    const ACK42: &str = "Q1ABC-4>APZFER,TCPIP*::Q3DEF-9  :ack42";

    /// What the daemon says back about a message handed to it.
    fn filed(m: &mut Messaging, r: &Received, stored: bool) -> Vec<String> {
        m.stored(&Filed { key: r.key.clone(), stored }, US, true)
    }

    #[tokio::test]
    async fn messages_are_acknowledged_once_stored_and_passed_on_once() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let beacon = Beacon::default();
        let line = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Sked at 8?{42";
        // Handed on, but no ack until it's stored.
        assert!(m.heard(line, US, &beacon, true).is_empty());
        let r = rx.try_recv().unwrap();
        assert_eq!((r.from.as_str(), r.text.as_str()), ("Q3DEF-9", "Sked at 8?"));
        // A repeat while it's being stored: nothing, and not handed on again.
        assert!(m.heard(line, US, &beacon, true).is_empty());
        assert!(rx.try_recv().is_err());
        // Stored: acknowledged.
        assert_eq!(filed(&mut m, &r, true), [ACK42]);
        // Sent again (our ack was lost): acknowledged again, not passed on twice.
        assert_eq!(m.heard(line, US, &beacon, true), [ACK42]);
        assert!(rx.try_recv().is_err());
        // Without an id: no ack, passed on once.
        let plain = "Q4GHI>APRS::Q1ABC-4  :Thanks";
        assert!(m.heard(plain, US, &beacon, true).is_empty());
        let r = rx.try_recv().unwrap();
        assert_eq!(r.text, "Thanks");
        assert!(filed(&mut m, &r, true).is_empty());
        assert!(m.heard(plain, US, &beacon, true).is_empty());
        assert!(rx.try_recv().is_err());
        // An unverified login sends nothing, but the message is kept.
        let other = "Q5JKL>APRS::Q1ABC-4  :Hi{7";
        assert!(m.heard(other, US, &beacon, false).is_empty());
        let r = rx.try_recv().unwrap();
        assert_eq!(r.text, "Hi");
        assert!(m.stored(&Filed { key: r.key, stored: true }, US, false).is_empty());
        // An acknowledgement of ours: nothing to do.
        assert!(m.heard("Q5JKL>APRS::Q1ABC-4  :ack7", US, &beacon, true).is_empty());
        assert!(rx.try_recv().is_err());
    }

    /// A full inbox can't take a message: no ack, and the retry is handed on.
    #[tokio::test]
    async fn a_full_inbox_does_not_consume_the_retry() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let beacon = Beacon::default();
        let first = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :First{41";
        let second = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Second{42";
        assert!(m.heard(first, US, &beacon, true).is_empty());
        assert!(m.heard(second, US, &beacon, true).is_empty(), "no ack while full");
        assert_eq!(rx.try_recv().unwrap().text, "First");
        assert!(m.heard(second, US, &beacon, true).is_empty());
        let r = rx.try_recv().unwrap();
        assert_eq!(r.text, "Second");
        assert_eq!(filed(&mut m, &r, true), [ACK42]);
    }

    #[tokio::test]
    async fn a_closed_inbox_does_not_acknowledge_new_mail() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let line = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :First{41";
        let replies = m.heard(line, US, &Beacon::default(), true);
        assert!(replies.is_empty(), "reply with a closed inbox {replies:?}");
        assert!(m.seen.is_empty(), "nothing remembered, so a retry tries again");
    }

    /// Storing failed: no ack, and the sender's retry is stored.
    #[tokio::test]
    async fn a_failed_store_lets_the_retry_through() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let beacon = Beacon::default();
        let line = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Sked at 8?{42";
        assert!(m.heard(line, US, &beacon, true).is_empty());
        let r = rx.try_recv().unwrap();
        assert!(filed(&mut m, &r, false).is_empty(), "not stored, not acknowledged");
        assert!(m.heard(line, US, &beacon, true).is_empty());
        let again = rx.try_recv().unwrap();
        assert_eq!(again.text, "Sked at 8?");
        assert_eq!(filed(&mut m, &again, true), [ACK42]);
        // A late word about something forgotten changes nothing.
        assert!(m.stored(&Filed { key: "Q5JKL id 1".into(), stored: true }, US, true).is_empty());
    }

    /// A message waiting too long to be stored may be handed on again.
    #[tokio::test(start_paused = true)]
    async fn a_message_never_answered_for_is_tried_again() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let beacon = Beacon::default();
        let line = "Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Sked at 8?{42";
        assert!(m.heard(line, US, &beacon, true).is_empty());
        rx.try_recv().unwrap();
        tokio::time::advance(PENDING + Duration::from_secs(1)).await;
        assert!(m.heard(line, US, &beacon, true).is_empty());
        assert_eq!(rx.try_recv().unwrap().text, "Sked at 8?");
    }

    #[tokio::test]
    async fn text_without_an_id_cannot_hide_an_unrelated_numbered_message() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut m = Messaging { inbox: Some(tx), ..Default::default() };
        let beacon = Beacon::default();
        let _ = m.heard("Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :42", US, &beacon, true);
        let r = rx.try_recv().unwrap();
        assert_eq!(r.text, "42");
        let _ = filed(&mut m, &r, true);
        let replies = m.heard("Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Different{42", US, &beacon, true);
        assert!(replies.is_empty(), "no ack before it's stored {replies:?}");
        assert_eq!(rx.try_recv().ok().map(|r| r.text).as_deref(), Some("Different"));
    }

    #[tokio::test]
    async fn queries_are_answered_once_in_a_while() {
        let mut m = Messaging::default();
        let beacon = Beacon {
            position: Some("4103.  N/07348.  WB".into()),
            status: Some("Q1ABC BBS".into()),
            ..Default::default()
        };
        let q = |m: &mut Messaging, from: &str, text: &str| {
            m.heard(
                &format!("{from}>APRS,TCPIP*,qAC,T2X::Q1ABC-4  :{text}"),
                "Q1ABC-4",
                &beacon,
                true,
            )
        };
        assert_eq!(
            q(&mut m, "Q3DEF", "?APRST"),
            ["Q1ABC-4>APZFER,TCPIP*::Q3DEF    :Q3DEF>APRS,TCPIP*,qAC,T2X"]
        );
        assert!(q(&mut m, "Q3DEF", "?PING?").is_empty(), "not again so soon");
        assert_eq!(q(&mut m, "Q4GHI", "?APRSP"), ["Q1ABC-4>APZFER,TCPIP*:!4103.  N/07348.  WB"]);
        assert_eq!(q(&mut m, "Q5JKL", "?APRSS"), ["Q1ABC-4>APZFER,TCPIP*:>Q1ABC BBS"]);
        assert!(q(&mut m, "Q2XYZ", "?APRSD").is_empty(), "not one answered here");
        assert!(m.heard("Q2XYZ>APRS::Q1ABC-4  :?APRST", "Q1ABC-4", &beacon, false).is_empty());
    }

    fn quick() -> Timing {
        Timing {
            silence: Duration::from_millis(600),
            keepalive: Duration::from_millis(150),
            first_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(5),
            stable: Duration::from_millis(400),
        }
    }

    fn receive_only(addr: std::net::SocketAddr) -> Config {
        Config { server: Some(addr.to_string()), ..Default::default() }
    }

    /// Quiet on our side, the client says something every `keepalive`; a
    /// server that says nothing for `silence` is taken for gone.
    #[tokio::test]
    async fn keepalives_out_and_silence_ends_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let status = Status::default();
        let client = tokio::spawn(run_timed(
            receive_only(addr),
            "Q1ABC-4".into(),
            -1,
            status.clone(),
            stop_rx,
            quick(),
            None,
        ));
        let (s, _) = listener.accept().await.unwrap();
        let (r, _w) = s.into_split();
        let mut r = BufReader::new(r);
        let mut l = String::new();
        r.read_line(&mut l).await.unwrap();
        assert!(l.starts_with("user Q1ABC-4"), "{l}");
        l.clear();
        r.read_line(&mut l).await.unwrap();
        assert_eq!(l, "# ferrite-bbs keepalive\r\n");
        // Nothing from us, the server: the client gives up on this one.
        let mut gone = None;
        for _ in 0..100 {
            gone = status.get().error;
            if gone.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(gone.as_deref(), Some("nothing from the server for 0 s"));
        // And it comes back.
        tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
        stop_tx.send(true).unwrap();
        client.await.unwrap();
    }

    /// Over the connection: a message goes to the inbox, and its ack goes
    /// out only when the inbox says it was stored.
    #[tokio::test]
    async fn the_ack_goes_out_when_the_inbox_has_stored_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (inbox, mut received) = mpsc::channel(4);
        let (filed_tx, filed_rx) = mpsc::channel(4);
        let client = tokio::spawn(run_timed(
            receive_only(addr),
            "Q1ABC-4".into(),
            12345,
            Status::default(),
            stop_rx,
            TIMING,
            Some((inbox, filed_rx)),
        ));
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r);
        let mut l = String::new();
        r.read_line(&mut l).await.unwrap();
        assert!(l.starts_with("user Q1ABC-4"), "{l}");
        w.write_all(b"# logresp Q1ABC-4 verified, server TEST\r\n").await.unwrap();
        w.write_all(b"Q3DEF-9>APRS,TCPIP*::Q1ABC-4  :Sked at 8?{42\r\n").await.unwrap();
        let m =
            tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap().unwrap();
        assert_eq!(m.text, "Sked at 8?");
        // Nothing back yet: not stored.
        l.clear();
        let early = tokio::time::timeout(Duration::from_millis(200), r.read_line(&mut l)).await;
        assert!(early.is_err(), "sent before it was stored: {l:?}");
        filed_tx.send(Filed { key: m.key, stored: true }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut l)).await.unwrap().unwrap();
        assert_eq!(l, format!("{ACK42}\r\n"));
        stop_tx.send(true).unwrap();
        client.await.unwrap();
    }

    /// The wait between connections doubles while they fail, and starts
    /// over after one that lasted.
    #[tokio::test]
    async fn a_connection_that_lasted_resets_the_wait() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = tokio::spawn(run_timed(
            receive_only(addr),
            "Q1ABC-4".into(),
            -1,
            Status::default(),
            stop_rx,
            quick(),
            None,
        ));
        let mut accepted = Vec::new();
        // Two dropped at once, one kept past `stable` (the server talking),
        // then the next.
        for keep in [false, false, true, false] {
            let (s, _) = listener.accept().await.unwrap();
            accepted.push(tokio::time::Instant::now());
            if keep {
                let (_r, mut w) = s.into_split();
                for _ in 0..5 {
                    w.write_all(b"# server\r\n").await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        stop_tx.send(true).unwrap();
        client.await.unwrap();
        let waits: Vec<u128> = accepted.windows(2).map(|w| (w[1] - w[0]).as_millis()).collect();
        // 200 ms, then 400 ms; after the 500 ms one, 200 ms again, not 800.
        assert!(waits[0] >= 200 && waits[1] >= 400, "doubled: {waits:?}");
        assert!(waits[2] >= 500, "{waits:?}");
        assert!(waits[2] - 500 < 600, "the wait started over: {waits:?}");
    }
}
