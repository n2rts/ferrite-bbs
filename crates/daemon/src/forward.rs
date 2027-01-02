//! Forwarding in the daemon: answering partners that call in over telnet,
//! calling partners on a schedule, and the daily expiry job.

use std::sync::Arc;
use std::time::Duration;

use ferrite_config::ForwardLogin;
use ferrite_core::Live;
use ferrite_fwd::{Forwarder, Sid};
use ferrite_mailbox::Terminal;
use ferrite_routing::Partner;
use ferrite_store::StoreHandle;
use ferrite_telnet::TelnetTerminal;
use tokio::net::TcpStream;
use tokio::sync::watch;

/// A partner logged in and sent its SID, on `service` (`telnet`, `tcp`,
/// `netrom`, `ax25`). Only BBS accounts may forward.
pub async fn answer<T: Terminal>(
    t: &mut T,
    fwd: &Forwarder,
    login: &str,
    sid: &str,
    service: &str,
) {
    use tracing::Instrument;
    let span = ferrite_fwd::session_span(login, "answer");
    answer_in_session(t, fwd, login, sid, service).instrument(span).await
}

async fn answer_in_session<T: Terminal>(
    t: &mut T,
    fwd: &Forwarder,
    login: &str,
    sid: &str,
    service: &str,
) {
    let started = std::time::Instant::now();
    let l = login.to_string();
    let is_bbs = matches!(
        fwd.store.read(move |s| s.user_by_login(&l)).await,
        Ok(Ok(Some(u))) if u.has_role("bbs") && !u.has_role("disabled")
    );
    if !is_bbs {
        tracing::warn!(
            event = "forwarding.refused_no_bbs_role", user = %login, %sid,
            "forwarding: refused: the account doesn't have the bbs role",
        );
        let _ = t.write_text("*** This account isn't set up for forwarding.\n").await;
        return;
    }
    let Some(sid) = Sid::parse(sid) else {
        let _ = t.write_text("*** That SID isn't understood.\n").await;
        return;
    };
    // In session meanwhile, so the scheduler doesn't call it too. If we're
    // calling it already (the calls crossed), it's still answered, but only
    // to take what it sends: that call owns the partner's queue.
    let in_session = fwd.sessions.begin(login);
    if in_session.is_none() {
        tracing::info!(
            event = "forwarding.crossed_call", partner = %login,
            "forwarding: called while calling it; taking its mail, offering none",
        );
    }
    let recording = crate::history::begin(
        &fwd.store,
        login,
        ferrite_store::Direction::Answer,
        service,
        in_session.is_none(),
    )
    .await;
    // As long as a call may take: while it lasts, the partner isn't called.
    let limit = *fwd.session_limit.get();
    let mut summary = ferrite_fwd::Summary::default();
    let session = async {
        if in_session.is_some() {
            fwd.answer_counting(t, login, &sid, &mut summary).await
        } else {
            fwd.answer_receive_only_counting(t, login, &sid, &mut summary).await
        }
    };
    let result = match tokio::time::timeout(limit, session).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("the session went past {}", span(limit)),
        )),
    };
    drop(in_session);
    log_session_end(login, &result, &summary, started);
    recording.end(&result, &summary, None, true).await;
}

/// A forwarding session's last line: what it did (as far as it got, if it
/// failed), and how long it took.
fn log_session_end(
    partner: &str,
    result: &std::io::Result<()>,
    s: &ferrite_fwd::Summary,
    started: std::time::Instant,
) {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(()) => tracing::info!(
            event = "forwarding.session_ended", %partner, outcome = "ok", sent = s.sent,
            received = s.received, declined_by_partner = s.declined_by_partner,
            declined_by_us = s.declined_by_us, received_held = s.held, duration_ms,
            "forwarding: session ended",
        ),
        Err(e) => tracing::warn!(
            event = "forwarding.session_ended", %partner, outcome = "failed", error = %e,
            sent = s.sent, received = s.received, declined_by_partner = s.declined_by_partner,
            declined_by_us = s.declined_by_us, received_held = s.held, duration_ms,
            "forwarding: session ended",
        ),
    }
}

/// The forwarding schedule's inputs. Partners come from the forwarder's
/// routing rules; those, the logins, and the interval are read afresh each
/// round, so a config reload takes effect at the next one.
#[derive(Debug)]
pub struct Scheduler {
    pub fwd: Arc<Forwarder>,
    pub node: Option<crate::node::NodeHandle>,
    /// Partners, logins, and interval, taken once per round (F112).
    pub settings: Live<crate::reload::ForwardSettings>,
    pub registry: Arc<crate::registry::Registry>,
    /// A test station: keep the queues up to date, but never call.
    pub isolated: bool,
}

/// Calls each partner on the schedule, or at once when kicked, until `stop`.
pub async fn scheduler(
    sched: Scheduler,
    mut kicks: tokio::sync::mpsc::Receiver<Option<String>>,
    mut stop: watch::Receiver<bool>,
) {
    let Scheduler { fwd, node, settings, registry, isolated } = sched;
    // A short delay first, so startup finishes before the first call: 30
    // seconds, or a round if that's sooner (only in tests: a configured
    // round is a minute at least).
    let first = Duration::from_secs(30).min(settings.get().interval);
    let mut next = tokio::time::Instant::now() + first;
    let mut trouble = ferrite_core::trouble::Trouble::new(Duration::from_secs(600));
    // Each partner's call runs on its own, at most `max_sessions` at once.
    let slots = Arc::new(Slots::default());
    // Partners with a call waiting for a slot or under way.
    let calling = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut calls = tokio::task::JoinSet::new();
    loop {
        let partners = settings.get().partners.clone();
        let refreshed = publish(&fwd.store, &partners, &registry).await;
        let now = std::time::Instant::now();
        match &refreshed {
            Ok(()) => {
                if let ferrite_core::trouble::Say::Recovered { after } = trouble.ok(now) {
                    tracing::info!(
                        event = "forwarding.queue_counts_readable",
                        failed_for_secs = after.as_secs(),
                        "forwarding: queue counts can be read again",
                    );
                }
            }
            Err(e) => {
                if let ferrite_core::trouble::Say::Failing { since, repeats } = trouble.failed(now)
                {
                    tracing::warn!(
                        event = "forwarding.queue_counts_unreadable", error = %e,
                        failed_for_secs = since.as_secs(), repeats,
                        "forwarding: queue counts couldn't be read; status shows old ones",
                    );
                }
            }
        }
        registry.partners_refreshed(refreshed);
        // A kick calls now, ignoring hours and an empty queue: it's also how to
        // collect mail waiting at the partner.
        let kick = tokio::select! {
            () = tokio::time::sleep_until(next) => None,
            Some(k) = kicks.recv() => Some(k),
            // A call finished: refresh the queue counts for status.
            Some(_) = calls.join_next(), if !calls.is_empty() => continue,
            () = stopped(&mut stop) => {
                // Calls under way end as a dropped connection would: what
                // wasn't confirmed stays queued.
                calls.abort_all();
                while calls.join_next().await.is_some() {}
                return;
            }
        };
        let forced = kick.is_some();
        let only = kick.flatten().map(|p| p.to_ascii_uppercase());
        // One snapshot for the whole round: partners and their logins from the
        // same reload (F112).
        let round = settings.get();
        registry.forward_round(round.generation);
        if !forced {
            next = tokio::time::Instant::now() + round.interval;
        }
        if isolated {
            continue;
        }
        for p in &round.partners {
            if only.as_deref().is_some_and(|o| !p.call.eq_ignore_ascii_case(o)) {
                continue;
            }
            let call = p.call.to_uppercase();
            // One with no connect line waits to be called: a round, or a
            // kick of everyone, would only record a failure each time ("no
            // connect line"), one more in a row. A kick naming it tries.
            if only.is_none() && p.connects().next().is_none() {
                tracing::debug!(
                    event = "forwarding.not_calling", partner = %call,
                    reason = "no connect line: waits to be called",
                    "forwarding: not calling",
                );
                continue;
            }
            if lock(&calling).contains(&call) {
                tracing::debug!(
                    event = "forwarding.not_calling_call_pending", partner = %call,
                    "forwarding: not calling: a call is waiting or under way",
                );
                continue;
            }
            if fwd.sessions.contains(&call) {
                tracing::debug!(
                    event = "forwarding.not_calling_in_session", partner = %call,
                    "forwarding: not calling: already in session",
                );
                continue;
            }
            let why = if forced {
                None
            } else {
                match due(&fwd.store, p, jiff::Timestamp::now()).await {
                    Ok(why) => Some(why),
                    Err(why) => {
                        tracing::debug!(
                            event = "forwarding.not_calling", partner = %call, reason = %why,
                            "forwarding: not calling",
                        );
                        continue;
                    }
                }
            };
            lock(&calling).insert(call.clone());
            let call_one = CallOne {
                fwd: fwd.clone(),
                node: node.clone(),
                registry: registry.clone(),
                settings: settings.clone(),
                slots: slots.clone(),
                calling: calling.clone(),
                partner: p.clone(),
                logins: round.clone(),
                poll: why == Some(Why::Poll),
            };
            calls.spawn(call_one.run());
        }
    }
}

/// One partner's call, as its own task: it waits for a free slot, then
/// forwards, within the session limit. A slow or silent partner holds up
/// nobody else.
struct CallOne {
    fwd: Arc<Forwarder>,
    node: Option<crate::node::NodeHandle>,
    registry: Arc<crate::registry::Registry>,
    settings: Live<crate::reload::ForwardSettings>,
    slots: Arc<Slots>,
    calling: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    partner: Partner,
    /// The round's settings, for this partner's login (F112).
    logins: Arc<crate::reload::ForwardSettings>,
    /// Called with nothing queued, for its turn to send ([`Why::Poll`]).
    poll: bool,
}

impl CallOne {
    async fn run(self) {
        use tracing::Instrument;
        let call = self.partner.call.to_uppercase();
        let slot = self.slots.take(|| self.settings.get().max_sessions).await;
        // A poll that waited for its slot is decided again, still by its
        // round's settings (F112): the partner may have called in and had
        // its turn meanwhile. Mail queued since makes it an ordinary call.
        let poll = if self.poll {
            match due(&self.fwd.store, &self.partner, jiff::Timestamp::now()).await {
                Ok(why) => why == Why::Poll,
                Err(why) => {
                    tracing::debug!(
                        event = "forwarding.not_calling", partner = %call, reason = %why,
                        "forwarding: not calling",
                    );
                    drop(slot);
                    lock(&self.calling).remove(&call);
                    return;
                }
            }
        } else {
            false
        };
        // It may have called in while this call waited, and be in session.
        let result = match self.fwd.sessions.begin(&call) {
            None => {
                tracing::debug!(
                    event = "forwarding.not_calling_called_in", partner = %call,
                    "forwarding: not calling: it called in meanwhile",
                );
                None
            }
            Some(in_session) => {
                let started = std::time::Instant::now();
                let limit = self.settings.get().session_limit;
                // The session's span covers the time limit and the summary
                // too, so they're logged with its session number.
                let session_span = ferrite_fwd::session_span(&call, "call");
                if poll {
                    session_span.in_scope(|| {
                        tracing::info!(
                            event = "forwarding.polling", partner = %call,
                            "forwarding: polling: nothing queued; calling for its turn to send",
                        );
                    });
                }
                let recording = crate::history::begin(
                    &self.fwd.store,
                    &call,
                    ferrite_store::Direction::Call,
                    "",
                    false,
                )
                .instrument(session_span.clone())
                .await;
                let (mut summary, mut via) = (ferrite_fwd::Summary::default(), None);
                let session = call_partner_in_session(
                    &self.fwd,
                    self.node.as_ref(),
                    &self.partner,
                    &self.logins,
                    &mut summary,
                    &mut via,
                );
                let result = match tokio::time::timeout(limit, session)
                    .instrument(session_span.clone())
                    .await
                {
                    Ok(r) => r,
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("the session went past {}", span(limit)),
                    )),
                };
                drop(in_session);
                session_span.in_scope(|| log_session_end(&call, &result, &summary, started));
                Some((result, summary, via, recording, session_span))
            }
        };
        drop(slot);
        lock(&self.calling).remove(&call);
        let Some((result, summary, via, recording, session_span)) = result else { return };
        // Recorded once the partner and the slot are free: a slow store
        // holds up neither.
        let connected = via.is_some();
        recording.end(&result, &summary, via, connected).instrument(session_span).await;
        self.registry.update_partner(&call, |info| {
            info.last_session = Some(jiff::Timestamp::now());
            info.last_result = Some(match &result {
                Ok(()) => format!("sent {}, received {}", summary.sent, summary.received),
                Err(e) => format!("failed: {e}"),
            });
        });
    }
}

/// A time limit in words: whole minutes, or seconds below one.
fn span(d: Duration) -> String {
    let (n, unit) =
        if d.as_secs() >= 60 { (d.as_secs() / 60, "minute") } else { (d.as_secs(), "second") };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Slots for outgoing calls: at most `max` at once, `max` read afresh each
/// time (a reload changes it).
#[derive(Debug, Default)]
struct Slots {
    running: std::sync::Mutex<usize>,
    freed: tokio::sync::Notify,
}

impl Slots {
    async fn take(self: &Arc<Self>, max: impl Fn() -> usize) -> Slot {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut running = lock(&self.running);
                if *running < max().max(1) {
                    *running += 1;
                    return Slot(self.clone());
                }
            }
            freed.await;
        }
    }
}

/// A taken slot; dropping it frees it.
struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        *lock(&self.0.running) -= 1;
        self.0.freed.notify_waiters();
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Resolves once `stop` turns true; keeps the borrow guard inside, so the
/// scheduler future stays `Send`.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// Updates each partner's queue depth in the registry, for `status`, and
/// drops partners the rules no longer name (F63). `Err` if the counts
/// couldn't be read: status then keeps the old ones, marked stale (F105).
async fn publish(
    store: &StoreHandle,
    partners: &[Partner],
    registry: &crate::registry::Registry,
) -> Result<(), String> {
    registry.reconcile_partners(partners);
    let (counts, held, histories) = match store
        .read(|s| {
            Ok::<_, ferrite_store::StoreError>((
                s.forward_waiting()?,
                s.held_summary()?,
                s.partner_histories()?,
            ))
        })
        .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return Err(format!("reading queue counts: {e}")),
        Err(_) => return Err("the store isn't running".into()),
    };
    for p in partners {
        let call = p.call.to_uppercase();
        let (queued, since) =
            counts.iter().find(|(c, ..)| *c == call).map_or((0, None), |(_, n, t)| (*n, *t));
        let connect = connect_summary(p);
        let history = histories.iter().find(|h| h.partner == call);
        let at = |t: i64| jiff::Timestamp::from_second(t).ok();
        registry.update_partner(&call, |info| {
            info.queued = queued;
            info.waiting_since = since.and_then(at);
            info.connect = connect.clone();
            // Calls and answers alike, and from before a restart. One still
            // running leaves the last one that ended as it was.
            if let Some(h) = history {
                info.last_ok = h.last_ok.and_then(at);
                info.failures_in_a_row = h.failures_in_a_row;
                let last = &h.last;
                if let Some(said) =
                    crate::history::describe(last.outcome, &last.counts, last.error.as_deref())
                {
                    info.last_session = last.ended_at.or(Some(last.started_at)).and_then(at);
                    info.last_result = Some(said);
                }
            }
        });
    }
    let at = |t: Option<i64>| t.and_then(|t| jiff::Timestamp::from_second(t).ok());
    let smtp = counts.iter().find(|(q, ..)| q == ferrite_routing::SMTP_QUEUE).map_or_else(
        Default::default,
        |(_, n, t)| crate::registry::QueueInfo { queued: *n, waiting_since: at(*t) },
    );
    let held = held
        .into_iter()
        .map(|(reason, count, oldest)| crate::registry::HeldInfo {
            reason,
            count,
            oldest: at(oldest),
        })
        .collect();
    registry.set_queue_and_held(smtp, held);
    Ok(())
}

/// A partner's `connect` lines in a few words, for `status`: the first,
/// and how many alternates follow it.
pub fn connect_summary(p: &Partner) -> String {
    let all: Vec<&str> = p.connects().collect();
    match all[..] {
        [] => String::new(),
        [one] => one.to_string(),
        [first, ..] => {
            let n = all.len() - 1;
            format!("{first} (+{n} alternate{})", if n == 1 { "" } else { "s" })
        }
    }
}

/// One forwarding session with `p`: its `connect` lines are tried in order,
/// and the first that connects carries the session. Once one has connected,
/// no other is tried, whatever happens in the session.
/// One call in its own session span (the scheduler makes its own, to cover
/// the time limit and summary).
#[cfg(test)]
async fn call_partner(
    fwd: &Forwarder,
    node: Option<&crate::node::NodeHandle>,
    p: &Partner,
    round: &crate::reload::ForwardSettings,
) -> std::io::Result<ferrite_fwd::Summary> {
    use tracing::Instrument;
    // One session's lines, from the first connect attempt on, share a span.
    let span = ferrite_fwd::session_span(&p.call, "call");
    let mut summary = ferrite_fwd::Summary::default();
    call_partner_in_session(fwd, node, p, round, &mut summary, &mut None)
        .instrument(span)
        .await
        .map(|()| summary)
}

/// Counts into `summary` as it goes, and sets `via` to the connect line
/// that reached the partner, if one did.
async fn call_partner_in_session(
    fwd: &Forwarder,
    node: Option<&crate::node::NodeHandle>,
    p: &Partner,
    round: &crate::reload::ForwardSettings,
    summary: &mut ferrite_fwd::Summary,
    via: &mut Option<String>,
) -> std::io::Result<()> {
    let connects: Vec<&str> = p.connects().collect();
    let mut failed: Vec<String> = Vec::new();
    let mut kind = std::io::ErrorKind::Other;
    for (i, c) in connects.iter().enumerate() {
        match open_link(fwd, node, p, c, round).await {
            Ok(link) => {
                let (local, remote) = match &link {
                    Link::Radio(_) => (fwd.station.callsign.base().to_string(), c.to_string()),
                    Link::Tcp { stream, .. } => (
                        stream.local_addr().map(|a| a.to_string()).unwrap_or_default(),
                        stream.peer_addr().map(|a| a.to_string()).unwrap_or_default(),
                    ),
                };
                // Line 1 is the main connect line; higher ones are alternates.
                tracing::info!(
                    event = "forwarding.connected", partner = %p.call, connect = %c,
                    attempt = i + 1, connects = connects.len(), %local, peer = %remote,
                    "forwarding: connected",
                );
                *via = Some(c.to_string());
                return run_link(fwd, p, link, summary).await;
            }
            Err(e) => {
                if i + 1 < connects.len() {
                    tracing::warn!(
                        event = "forwarding.connect_failed", partner = %p.call, connect = %c,
                        error = %e, "forwarding: can't connect; trying the next",
                    );
                }
                kind = e.kind();
                failed.push(if connects.len() > 1 { format!("{c}: {e}") } else { e.to_string() });
            }
        }
    }
    if failed.is_empty() {
        return Err(std::io::Error::other("no connect line"));
    }
    Err(std::io::Error::new(kind, failed.join("; ")))
}

/// A connection made to a partner, not yet logged in: over radio (a NET/ROM
/// circuit or an AX.25 link), or TCP.
enum Link {
    Radio(crate::node::RadioTerminal),
    Tcp { raw: bool, stream: TcpStream, addr: String, login: ForwardLogin },
}

/// Opens one `connect` line: the NET/ROM circuit, or the TCP connection.
async fn open_link(
    fwd: &Forwarder,
    node: Option<&crate::node::NodeHandle>,
    p: &Partner,
    c: &str,
    round: &crate::reload::ForwardSettings,
) -> std::io::Result<Link> {
    if let Some((port, dest)) = ax25_target(c) {
        let node = node.ok_or_else(|| {
            std::io::Error::other("ax25 connect, but no node (and so no ports) is configured")
        })?;
        let local =
            ferrite_ax25::Address::new(fwd.station.callsign.base(), 0).expect("station call");
        let mut t = node.connect_ax25(local, &port, dest).await?;
        // A line first: on a direct AX.25 connection JNOS 2.0r-rc sends its
        // SID only once the caller has said something (seen 2026-12-27);
        // over NET/ROM it sends it at once. A BBS that has spoken already
        // takes it as an empty line. With `after_connect` lines, they're
        // what is said first, to a node and not a BBS.
        if p.after_connect.is_empty() {
            t.write_text("\n").await?;
        }
        return Ok(Link::Radio(t));
    }
    if let Some(dest) = netrom_target(c) {
        let node = node.ok_or_else(|| {
            std::io::Error::other("netrom connect, but no NET/ROM node is configured")
        })?;
        let user =
            ferrite_ax25::Address::new(fwd.station.callsign.base(), 0).expect("station call");
        return Ok(Link::Radio(node.connect(user, dest).await?));
    }
    let (raw, addr) =
        ip_target(c).ok_or_else(|| std::io::Error::other("no usable connect string"))?;
    let logins = &round.logins;
    let login = logins
        .get(&p.call.to_uppercase())
        .or_else(|| logins.get(&p.call))
        .ok_or_else(|| std::io::Error::other("no login for this partner in the secrets file"))?
        .clone();
    // The partner's own source, else [forward]'s. Never another: a call that
    // can't be made from it fails.
    let stream = open(&addr, p.source.or(round.source)).await?;
    Ok(Link::Tcp { raw, stream, addr, login })
}

/// The session over an opened link.
async fn run_link(
    fwd: &Forwarder,
    p: &Partner,
    link: Link,
    summary: &mut ferrite_fwd::Summary,
) -> std::io::Result<()> {
    match link {
        Link::Radio(mut t) => {
            // Reaching a node, not its BBS: its command for the BBS (`BBS`
            // on a LinBPQ node) first, as after a login by telnet or TCP.
            for line in &p.after_connect {
                t.write_text(&format!("{line}\n")).await?;
            }
            fwd.call_counting(&mut t, &p.call.to_uppercase(), summary).await
        }
        Link::Tcp { raw: true, stream, addr, login } => {
            call_raw(fwd, p, stream, &addr, &login, summary).await
        }
        Link::Tcp { raw: false, stream, addr, login } => {
            call(fwd, p, stream, &addr, &login, summary).await
        }
    }
}

/// Why a round calls a partner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Something is queued for it.
    Queued,
    /// Nothing is, but its `poll_minutes` have gone by since its latest
    /// session: its turn to send (#20).
    Poll,
}

/// The most slack a poll has: a round's call begins a little after the
/// round does, so without any a partner polled every so many rounds' worth
/// of minutes would be called a round late each time. It's a second for
/// each minute polled, up to this: a whole minute would leave a poll every
/// minute or two no wait at all after the latest session.
const POLL_GRACE_SECS: i64 = 60;

/// Whether a round at `now` calls `p`, and why; or why not.
async fn due(store: &StoreHandle, p: &Partner, now: jiff::Timestamp) -> Result<Why, String> {
    if let Some(h) = &p.hours
        && let Some(window) = ferrite_routing::rules::parse_hours(h)
    {
        let hour = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).hour() as u8;
        if !ferrite_routing::rules::in_hours(window, hour) {
            return Err(format!("outside hours {h}"));
        }
    }
    let call = p.call.to_uppercase();
    let polled = p.poll_minutes.is_some();
    let read = store
        .read(move |s| {
            if s.has_queued(&call)? {
                return Ok((true, None));
            }
            let last = if polled { s.last_session_started(&call)? } else { None };
            Ok::<_, ferrite_store::StoreError>((false, last))
        })
        .await;
    let Ok(Ok((queued, last))) = read else { return Err("store unavailable".into()) };
    match p.poll_minutes {
        _ if queued => Ok(Why::Queued),
        Some(minutes) if poll_due(minutes, last, now.as_second()) => Ok(Why::Poll),
        Some(_) => Err("nothing queued, and not due to poll".into()),
        None => Err("nothing queued".into()),
    }
}

/// Whether a partner polled every `minutes` is due at `now` (Unix
/// seconds), its latest session having begun at `last` (if it has had
/// one), less a second's grace for each of its minutes, up to
/// [`POLL_GRACE_SECS`].
fn poll_due(minutes: u64, last: Option<i64>, now: i64) -> bool {
    let every = i64::try_from(minutes.saturating_mul(60)).unwrap_or(i64::MAX);
    let grace = POLL_GRACE_SECS.min(every / 60);
    last.is_none_or(|t| now.saturating_sub(t).saturating_add(grace) >= every)
}

/// `ax25 PORT CALL`: the partner's BBS, straight over AX.25 on one of the
/// node's `[[axip]]` ports.
fn ax25_target(c: &str) -> Option<(String, ferrite_ax25::Address)> {
    let mut w = c.split_whitespace();
    if !w.next()?.eq_ignore_ascii_case("ax25") {
        return None;
    }
    let (port, call) = (w.next()?, w.next()?);
    if w.next().is_some() {
        return None;
    }
    Some((port.to_string(), ferrite_ax25::Address::parse(call)?))
}

/// `netrom CALL-n`: the partner's node.
fn netrom_target(c: &str) -> Option<ferrite_ax25::Address> {
    let c = c.trim();
    let (kind, rest) = c.split_once(char::is_whitespace)?;
    kind.eq_ignore_ascii_case("netrom").then(|| ferrite_ax25::Address::parse(rest.trim())).flatten()
}

/// `telnet host:port` (or JNOS's `telnet host port`), or `tcp host:port`, a
/// plain TCP connection: whether it's plain, and the address. The port is 23
/// if none is given. Other kinds (`netrom ...`) aren't served here, and
/// neither is anything after the port (F116: `host port` used to become one
/// host name).
fn ip_target(c: &str) -> Option<(bool, String)> {
    let c = c.trim();
    let (kind, rest) = c.split_once(char::is_whitespace)?;
    let raw = match kind.to_ascii_lowercase().as_str() {
        "telnet" => false,
        "tcp" => true,
        _ => return None,
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    let addr = match words[..] {
        [host] if host.contains(':') => host.to_string(),
        [host] => format!("{host}:23"),
        [host, port] if !host.contains(':') && port.parse::<u16>().is_ok() => {
            format!("{host}:{port}")
        }
        _ => return None,
    };
    Some((raw, addr))
}

/// How the scheduler reaches `p`, for `check-config`: for each connect
/// line in order, `Ok` with a description or `Err` with what's wrong. None
/// means it waits to be called. `login` is whether the secrets file has a
/// login for it; `node` whether `[netrom]` is configured; `ports` the
/// `[[axip]]` ports' names; `source` is `[forward] source`.
pub fn describe_connect(
    p: &Partner,
    login: bool,
    node: bool,
    ports: &[String],
    source: Option<std::net::IpAddr>,
) -> Vec<Result<String, String>> {
    p.connects()
        .map(|c| {
            // Counted, not shown: they may hold what shouldn't be in a log,
            // and check-config's output goes to the journal at each start.
            let field = if is_radio(c) { "after_connect" } else { "after_login" };
            let sending = match lines_for(p, c).len() {
                0 => String::new(),
                1 => format!(", sending its {field} line first"),
                n => format!(", sending its {n} {field} lines first"),
            };
            describe_one(p, c, login, node, ports, source).map(|how| how + &sending)
        })
        .collect()
}

/// Whether `c` is a radio connect line (`ax25` or `netrom`).
fn is_radio(c: &str) -> bool {
    ax25_target(c).is_some() || netrom_target(c).is_some()
}

/// The lines `p` is sent before forwarding on connect line `c`: its
/// `after_connect` over radio, its `after_login` by telnet or TCP.
fn lines_for<'a>(p: &'a Partner, c: &str) -> &'a [String] {
    if is_radio(c) { &p.after_connect } else { &p.after_login }
}

/// For `check-config`: lines `p` has that none of its connect lines
/// would send (`after_login` with only radio lines, say).
pub fn unsent_lines(p: &Partner) -> Vec<String> {
    let mut unsent = Vec::new();
    if !p.after_login.is_empty() && p.connects().all(is_radio) {
        unsent.push(
            "after_login is sent only by telnet or tcp, and no connect line is one              (for ax25 or netrom, use after_connect)"
                .to_string(),
        );
    }
    if !p.after_connect.is_empty() && !p.connects().any(is_radio) {
        unsent.push(
            "after_connect is sent only over ax25 or netrom, and no connect line is one              (for telnet or tcp, use after_login)"
                .to_string(),
        );
    }
    unsent
}

fn describe_one(
    p: &Partner,
    c: &str,
    login: bool,
    node: bool,
    ports: &[String],
    source: Option<std::net::IpAddr>,
) -> Result<String, String> {
    if let Some((port, dest)) = ax25_target(c) {
        return if !node {
            Err(format!("connect = {c:?} needs [netrom], which isn't configured"))
        } else if !ports.iter().any(|p| p.eq_ignore_ascii_case(&port)) {
            Err(format!("connect = {c:?}: there's no [[axip]] port {port}"))
        } else {
            Ok(format!("AX.25 to {dest} on {port}"))
        };
    }
    if let Some(dest) = netrom_target(c) {
        return if node {
            Ok(format!("NET/ROM to {dest}"))
        } else {
            Err(format!("connect = {c:?} needs [netrom], which isn't configured"))
        };
    }
    if let Some((raw, addr)) = ip_target(c) {
        let how = match (raw, p.b1_over_telnet) {
            (true, _) => "plain TCP (B1 possible)",
            (false, true) => "telnet, B1 with 0xFF doubled (FBB's way)",
            (false, false) => "telnet",
        };
        let from = p.source.or(source).map(|s| format!(", from {s}")).unwrap_or_default();
        return if login {
            Ok(format!("{how} to {addr}{from}"))
        } else {
            Err(format!(
                "connect = {c:?}, but the secrets file has no [forward.{}] login",
                p.call.to_uppercase()
            ))
        };
    }
    Err(format!(
        "connect = {c:?} isn't understood: use \"telnet host:port\", \"tcp host:port\", \"netrom CALL-n\" or \"ax25 PORT CALL\""
    ))
}

/// Connects to a partner at `addr`, from `source` if `[forward] source` is
/// set, within a minute.
async fn open(addr: &str, source: Option<std::net::IpAddr>) -> std::io::Result<TcpStream> {
    let stream = tokio::time::timeout(Duration::from_secs(60), ferrite_net::connect(addr, source))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn call(
    fwd: &Forwarder,
    p: &Partner,
    stream: TcpStream,
    addr: &str,
    login: &ForwardLogin,
    summary: &mut ferrite_fwd::Summary,
) -> std::io::Result<()> {
    let mut t = TelnetTerminal::new(stream, format!("forward {addr}"));
    log_in(&mut t, login).await?;
    for line in &p.after_login {
        t.write_text(&format!("{line}\n")).await?;
    }
    if p.b1_over_telnet {
        t.allow_binary();
    }
    fwd.call_counting(&mut t, &p.call.to_uppercase(), summary).await
}

/// Calls `p` over a plain TCP connection: binary-clean, so B1 can run if the
/// partner offers it. Nothing prompts there (LinBPQ's FBB port says nothing
/// until it has a login), so the login and password go as lines at once,
/// then the partner's `after_login` lines (`BBS` for a LinBPQ node).
async fn call_raw(
    fwd: &Forwarder,
    p: &Partner,
    stream: TcpStream,
    addr: &str,
    login: &ForwardLogin,
    summary: &mut ferrite_fwd::Summary,
) -> std::io::Result<()> {
    let mut t = ferrite_telnet::RawTerminal::new(stream, format!("forward tcp {addr}"));
    t.write_text(&format!("{}\n", login.login)).await?;
    if let Some(pw) = &login.password {
        t.write_text(&format!("{pw}\n")).await?;
    }
    for line in &p.after_login {
        t.write_text(&format!("{line}\n")).await?;
    }
    fwd.call_counting(&mut t, &p.call.to_uppercase(), summary).await
}

/// Answers the partner's login prompts. JNOS asks `Password [6b2aaf5b] : `,
/// a challenge in brackets that a plain password also answers (observed
/// against JNOS 2.0r-rc); FBB asks `Callsign : ` and `Password : `, a space
/// before each colon (LinFBB 7.04 and 7.0.15); LinBPQ's telnet port asks
/// `user:` and `password:` (6.0.26.1); ferrite asks `Password: `.
async fn log_in(t: &mut TelnetTerminal<TcpStream>, login: &ForwardLogin) -> std::io::Result<()> {
    let closed = || std::io::Error::other("closed during login");
    prompt(t, &["login:", "callsign:", "callsign :", "user:"]).await?.ok_or_else(closed)?;
    t.write_text(&format!("{}\n", login.login)).await?;
    if let Some(pw) = &login.password {
        let which =
            prompt(t, &["password:", "password [", "password :"]).await?.ok_or_else(closed)?;
        if which == 1 {
            prompt(t, &["]:", "] :"]).await?.ok_or_else(closed)?;
        }
        t.write_text(&format!("{pw}\n")).await?;
    }
    Ok(())
}

/// Waits up to a minute for one of `what`.
async fn prompt(
    t: &mut TelnetTerminal<TcpStream>,
    what: &[&str],
) -> std::io::Result<Option<usize>> {
    tokio::time::timeout(Duration::from_secs(60), t.expect(what))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no login prompt"))?
}

/// How often expiry looks at the clock and its settings.
const EXPIRY_TICK: Duration = Duration::from_secs(30);

/// Whether expiry runs now (F131): once per UTC day, at or after `at`
/// (`(hour, minute)`), unless it already ran that day (`last_run`) or is
/// off. The settings are read afresh each time, so a reload of the time or
/// the age applies within a tick, from one consistent configuration:
/// - a time moved later than now waits for it; one moved earlier, past now,
///   runs at once if today's run hasn't happened;
/// - turned off (`bulletin_days = 0`), nothing runs; turned on again the
///   same day after `at`, it runs then;
/// - after downtime, or a clock jump forward, a day whose time has passed
///   and that hasn't run, runs once (catch-up); a jump back to a day that
///   already ran doesn't run it again;
/// - at midnight a new day begins.
pub fn expiry_due(
    cfg: &ferrite_config::Expire,
    now: &jiff::ZonedDateTime,
    last_run: Option<jiff::civil::Date>,
) -> bool {
    if cfg.bulletin_days == 0 {
        return false;
    }
    let today = now.date();
    if last_run.is_some_and(|d| d >= today) {
        return false;
    }
    // Checked when the config was loaded (F59).
    let (h, m) = cfg.time().unwrap_or((2, 15));
    now.time() >= jiff::civil::Time::constant(h, m, 0, 0)
}

/// Kills old bulletins once a day at `at` (`HH:MM` UTC); see [`expiry_due`].
pub async fn expiry(
    store: StoreHandle,
    settings: Live<ferrite_config::Expire>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_run: Option<jiff::civil::Date> = None;
    let mut tick = tokio::time::interval(EXPIRY_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        let cfg = settings.get();
        let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC);
        if !expiry_due(&cfg, &now, last_run) {
            continue;
        }
        let days = cfg.bulletin_days;
        let cutoff = now.timestamp().as_second() - days as i64 * 86_400;
        match store.call(move |s| s.transaction(|tx| tx.expire_bulletins(cutoff))).await {
            Ok(Ok(n)) => {
                last_run = Some(now.date());
                tracing::info!(
                    event = "expiry.old_bulletins_killed",
                    messages = n,
                    days,
                    "expiry: old bulletins killed",
                );
            }
            // Tried again at the next tick.
            Ok(Err(e)) => {
                tracing::warn!(
                    event = "expiry.bulletins_not_expired", error = %e,
                    "expiry: bulletins not expired",
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    event = "expiry.bulletins_not_expired", error = %e,
                    "expiry: bulletins not expired",
                );
                continue;
            }
        }
        // And, if asked for, what was killed long enough ago (F138).
        let purge_days = cfg.purge_after_days;
        if purge_days > 0 {
            let before = now.timestamp().as_second() - purge_days as i64 * 86_400;
            match store.call(move |s| s.transaction(|tx| tx.purge(before))).await {
                Ok(Ok(p)) => tracing::info!(
                    event = "expiry.killed_messages_purged",
                    messages = p.messages,
                    bytes = p.raw_bytes,
                    days = purge_days,
                    "expiry: killed messages purged",
                ),
                Ok(Err(e)) => tracing::warn!(
                    event = "expiry.purge_failed", error = %e, "expiry: purge failed",
                ),
                Err(e) => tracing::warn!(
                    event = "expiry.purge_failed", error = %e, "expiry: purge failed",
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::expiry_due;

    /// `ax25 PORT CALL`: a port and the partner's call, nothing else; and
    /// check-config says where it goes, or what's wrong.
    #[test]
    fn the_ax25_connect_line() {
        let call = |s: &str| ferrite_ax25::Address::parse(s).unwrap();
        assert_eq!(super::ax25_target("ax25 TO-Q2 Q2XYZ"), Some(("TO-Q2".into(), call("Q2XYZ"))));
        assert_eq!(
            super::ax25_target("AX25  TO-Q2  q2xyz-4"),
            Some(("TO-Q2".into(), call("Q2XYZ-4")))
        );
        assert_eq!(super::ax25_target("ax25 TO-Q2"), None);
        assert_eq!(super::ax25_target("ax25 TO-Q2 Q2XYZ extra"), None);
        assert_eq!(super::ax25_target("netrom Q2XYZ-7"), None);
        let p = ferrite_routing::Partner {
            call: "Q2XYZ".into(),
            connect: vec!["ax25 TO-Q2 Q2XYZ".into(), "ax25 TO-Q9 Q2XYZ".into()],
            ..Default::default()
        };
        let ports = ["TO-Q2".to_string()];
        let ways = super::describe_connect(&p, false, true, &ports, None);
        assert_eq!(ways[0].as_deref(), Ok("AX.25 to Q2XYZ on TO-Q2"));
        assert!(ways[1].as_ref().unwrap_err().contains("no [[axip]] port TO-Q9"), "{ways:?}");
        let ways = super::describe_connect(&p, false, false, &ports, None);
        assert!(ways[0].as_ref().unwrap_err().contains("needs [netrom]"), "{ways:?}");
        // Each line names what it sends first: radio after_connect, telnet
        // and TCP after_login. Lines that nothing sends are a warning.
        let mut p = ferrite_routing::Partner {
            connect: vec!["ax25 TO-Q2 Q2XYZ-7".into(), "tcp 192.0.2.1:8772".into()],
            after_connect: vec!["BBS".into()],
            ..p
        };
        let ways = super::describe_connect(&p, true, true, &ports, None);
        assert_eq!(
            ways[0].as_deref(),
            Ok("AX.25 to Q2XYZ-7 on TO-Q2, sending its after_connect line first")
        );
        assert_eq!(ways[1].as_deref(), Ok("plain TCP (B1 possible) to 192.0.2.1:8772"));
        p.after_login = vec!["BBS".into(), "private-value".into()];
        let ways = super::describe_connect(&p, true, true, &ports, None);
        assert!(
            ways[1].as_ref().unwrap().ends_with("8772, sending its 2 after_login lines first"),
            "counted, not shown: {ways:?}"
        );
        assert!(super::unsent_lines(&p).is_empty());
        p.connect.truncate(1);
        let unsent = super::unsent_lines(&p);
        assert!(unsent.len() == 1 && unsent[0].contains("use after_connect"), "{unsent:?}");
        p.connect = vec!["telnet 192.0.2.1:23".into()];
        let unsent = super::unsent_lines(&p);
        assert!(unsent.len() == 1 && unsent[0].contains("use after_login"), "{unsent:?}");
    }

    /// A partner's BBS reached through its node, LinBPQ's way (connect to
    /// the node, then `BBS`), straight over AX.25 or by NET/ROM: the
    /// `after_connect` lines are the first thing said, and the node's own
    /// words before the BBS's SID are passed over. Without them, a direct
    /// AX.25 connection opens with an empty line, for JNOS; `after_login`
    /// isn't sent over radio.
    #[tokio::test]
    async fn after_login_over_radio_reaches_the_bbs_behind_a_node() {
        let station = ferrite_ax25::Address::parse("Q1ABC").unwrap();
        for (connect, after) in [
            ("ax25 TO-Q3 Q3DEF-7", vec!["BBS"]),
            ("netrom Q3DEF-7", vec!["BBS"]),
            ("ax25 TO-Q3 Q3DEF-7", vec![]),
        ] {
            let (node, mut ends) = crate::node::fake_node(station.clone());
            let near = forwarder("Q1ABC", &[("Q3DEF", connect)]);
            let mut p = near.routes.get().partner[0].clone();
            p.after_connect = after.iter().map(|l| l.to_string()).collect();
            p.after_login = vec!["NOT-BY-RADIO".into()];
            let round = crate::reload::ForwardSettings {
                generation: 0,
                partners: vec![],
                logins: Default::default(),
                interval: std::time::Duration::from_secs(3600),
                max_sessions: 1,
                session_limit: std::time::Duration::from_secs(60),
                source: None,
            };
            let call =
                tokio::spawn(
                    async move { super::call_partner(&near, Some(&node), &p, &round).await },
                );
            let within = std::time::Duration::from_secs(5);
            let mut far = tokio::time::timeout(within, ends.recv()).await.unwrap().unwrap();
            assert_eq!(far.how, connect);
            far.say("Q3DEF-7 QDEF test node\r");
            async fn heard(far: &mut crate::node::FarEnd) -> String {
                let piece =
                    tokio::time::timeout(std::time::Duration::from_secs(5), far.heard.recv());
                String::from_utf8(piece.await.expect("nothing said").unwrap()).unwrap()
            }
            let first = heard(&mut far).await;
            let expected = if after.is_empty() { "\r" } else { "BBS\r" };
            assert_eq!(first, expected, "{connect} {after:?}: what's said first");
            far.say("Q3DEF:Q3DEF-7} Connected to BBS\r[BPQ-6.0.26.1-IHJM$]\rde Q3DEF>\r");
            let sid = heard(&mut far).await;
            assert!(sid.starts_with("[FERRITE-"), "{connect} {after:?}: then our SID: {sid:?}");
            drop(far);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), call).await;
        }
    }

    /// A station for these tests: `call`, with `partners` (call, connect).
    fn forwarder(call: &str, partners: &[(&str, &str)]) -> super::Forwarder {
        let mut routes = String::new();
        for (p, connect) in partners {
            routes +=
                &format!("[[partner]]\ncall = '{p}'\nconnect = '{connect}'\nareas = ['tech']\n");
        }
        super::Forwarder {
            store: ferrite_store::StoreHandle::spawn(
                ferrite_store::Store::open_in_memory().unwrap(),
            ),
            routes: super::Live::new(ferrite_routing::Routes::parse("t", &routes).unwrap()),
            station: ferrite_routing::Station { callsign: call.parse().unwrap(), hosts: vec![] },
            hierarchy: format!("{call}.#NYC.NY.USA.NOAM"),
            hold_older_than: super::Live::new(None),
            session_limit: super::Live::new(std::time::Duration::from_secs(3600)),
            sessions: Default::default(),
        }
    }

    /// `status` takes each partner's last session from the history, so an
    /// answered one shows (the scheduler sees only its own calls), and so
    /// does one from before a restart; one still running doesn't replace
    /// the last that ended.
    #[tokio::test]
    async fn status_shows_the_last_session_either_way() {
        use ferrite_store::{Direction, Outcome, SessionCounts, SessionEnd};
        let fwd = forwarder("Q1ABC", &[("Q2XYZ", "telnet 192.0.2.1:23")]);
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = crate::registry::Registry::new("t".into(), &config);
        let partners = fwd.routes.get().partner.clone();
        let session = |direction, outcome: Option<Outcome>, at: i64| {
            let store = fwd.store.clone();
            async move {
                store
                    .call(move |s| {
                        let id = s.session_started("Q2XYZ", direction, "telnet", false, at)?;
                        if let Some(outcome) = outcome {
                            s.session_ended(
                                id,
                                &SessionEnd {
                                    ended_at: at + 60,
                                    duration_ms: 60_000,
                                    outcome,
                                    connected: true,
                                    via: None,
                                    error: None,
                                    counts: SessionCounts {
                                        sent: 2,
                                        received: 1,
                                        ..Default::default()
                                    },
                                },
                            )?;
                        }
                        Ok::<_, ferrite_store::StoreError>(())
                    })
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let last = |registry: &crate::registry::Registry| {
            let p = registry.status().partners.into_iter().find(|p| p.call == "Q2XYZ").unwrap();
            (p.last_session.map(|t| t.as_second()), p.last_result, p.last_ok.map(|t| t.as_second()))
        };
        super::publish(&fwd.store, &partners, &registry).await.unwrap();
        assert_eq!(last(&registry), (None, None, None), "no sessions yet");
        session(Direction::Answer, Some(Outcome::Ok), 1_000).await;
        super::publish(&fwd.store, &partners, &registry).await.unwrap();
        let said = Some("sent 2, received 1".to_string());
        assert_eq!(last(&registry), (Some(1_060), said.clone(), Some(1_060)));
        session(Direction::Call, None, 2_000).await;
        super::publish(&fwd.store, &partners, &registry).await.unwrap();
        assert_eq!(last(&registry), (Some(1_060), said, Some(1_060)), "a running one waits");
    }

    /// A partner that calls in, gives its SID, and then says nothing more,
    /// with no disconnect (seen at 30% loss in the test network): the
    /// session ends at `max_session_minutes`, as a call does, so the partner
    /// can be called again.
    #[tokio::test]
    async fn an_answered_session_has_the_same_limit() {
        use tokio::io::AsyncWriteExt;
        let fwd = forwarder("Q1ABC", &[("Q2XYZ", "telnet 192.0.2.1:23")]);
        fwd.session_limit.set(std::time::Duration::from_millis(500));
        fwd.store
            .call(|s| {
                s.transaction(|tx| {
                    let id = tx.upsert_user(&ferrite_store::UserRecord {
                        login: "Q2XYZ".into(),
                        ..Default::default()
                    })?;
                    tx.set_roles(id, "user,bbs")
                })
            })
            .await
            .unwrap()
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let partner = tokio::spawn(async move {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(b"[JNOS-2.0r-rc-B1FHIM$]\r").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let (stream, _) = listener.accept().await.unwrap();
        let mut t = super::TelnetTerminal::new(stream, "test");
        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::answer(&mut t, &fwd, "Q2XYZ", "[JNOS-2.0r-rc-B1FHIM$]", "telnet"),
        )
        .await;
        assert!(ended.is_ok(), "the answered session ended on its own");
        assert!(!fwd.sessions.contains("Q2XYZ"), "and the partner can be called again");
        let row = &history(&fwd, "Q2XYZ").await[0];
        assert_eq!((row.direction, row.via.as_str()), (ferrite_store::Direction::Answer, "telnet"));
        assert_eq!(row.outcome, ferrite_store::Outcome::Failed);
        assert!(row.connected && !row.receive_only, "{row:?}");
        partner.abort();
    }

    /// A partner that logs us in and then never says another word.
    async fn silent_partner() -> std::net::SocketAddr {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"login: ").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            drop(s);
        });
        addr
    }

    /// A partner that logs us in and forwards, with ferrite's own code.
    async fn working_partner() -> std::net::SocketAddr {
        working_partner_and_far().await.0
    }

    /// [`working_partner`], and its forwarder, for what it was sent.
    async fn working_partner_and_far() -> (std::net::SocketAddr, std::sync::Arc<super::Forwarder>) {
        use ferrite_mailbox::Terminal;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let kept = std::sync::Arc::new(forwarder("Q3DEF", &[("Q1ABC", "telnet 192.0.2.1:23")]));
        let far = kept.clone();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut t = super::TelnetTerminal::new(s, "far");
            t.write_text("login: ").await.unwrap();
            t.read_line().await.unwrap();
            t.write_text("Password: ").await.unwrap();
            t.read_line().await.unwrap();
            t.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours())).await.unwrap();
            let sid = super::Sid::parse(&t.read_line().await.unwrap().unwrap()).unwrap();
            far.answer(&mut t, "Q1ABC", &sid).await.unwrap();
        });
        (addr, kept)
    }

    /// The sessions recorded with `call`, newest first.
    async fn history(fwd: &super::Forwarder, call: &str) -> Vec<ferrite_store::SessionRecord> {
        let f = ferrite_store::SessionFilter { partner: Some(call.into()), ..Default::default() };
        fwd.store.read(move |s| s.sessions(&f, 0, 10)).await.unwrap().unwrap().0
    }

    /// What happens while a poll waits for its slot.
    enum WhileWaiting {
        Nothing,
        /// The partner calls in and finishes.
        Incoming,
        /// A reload turns polling off.
        Disable,
        /// A bulletin is queued for the partner.
        QueueMail,
    }

    /// #20: a poll due at its round waits behind another call for the one
    /// slot while `change` happens; how many calls were made. One with mail
    /// queued meanwhile is checked to have delivered it, and once only.
    async fn poll_waiting_for_a_slot(change: WhileWaiting) -> usize {
        use ferrite_store::Direction;
        use std::sync::Arc;
        let (addr, far) = working_partner_and_far().await;
        let fwd = Arc::new(forwarder("Q1ABC", &[("Q3DEF", &format!("telnet {addr}"))]));
        let mut p = fwd.routes.get().partner[0].clone();
        p.poll_minutes = Some(120);
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("t".into(), &config));
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        let settings = super::Live::new(crate::reload::ForwardSettings {
            generation: 0,
            partners: vec![p.clone()],
            logins: [("Q3DEF".to_string(), login)].into(),
            interval: std::time::Duration::from_secs(1800),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(5),
            source: None,
        });
        let slots = Arc::new(super::Slots::default());
        let blocker = slots.take(|| 1).await;
        let calling = Arc::new(std::sync::Mutex::new(["Q3DEF".to_string()].into()));
        let now = jiff::Timestamp::now();
        assert_eq!(super::due(&fwd.store, &p, now).await, Ok(super::Why::Poll));
        let call = super::CallOne {
            fwd: fwd.clone(),
            node: None,
            registry,
            settings: settings.clone(),
            slots,
            calling: calling.clone(),
            partner: p,
            logins: settings.get(),
            poll: true,
        };
        let pending = call.run();
        tokio::pin!(pending);
        tokio::select! { biased;
            _ = &mut pending => panic!("it went ahead without a slot"),
            _ = std::future::ready(()) => {}
        }
        if matches!(change, WhileWaiting::Incoming) {
            let guard = fwd.sessions.begin("Q3DEF").unwrap();
            let rec =
                crate::history::begin(&fwd.store, "Q3DEF", Direction::Answer, "telnet", false)
                    .await;
            rec.end(&Ok(()), &ferrite_fwd::Summary::default(), None, true).await;
            drop(guard);
        }
        if matches!(change, WhileWaiting::Disable) {
            let mut changed = (*settings.get()).clone();
            changed.generation += 1;
            changed.partners[0].poll_minutes = None;
            settings.set(changed);
        }
        let queued = if matches!(change, WhileWaiting::QueueMail) {
            post_tech(&fwd, b"Queued while waiting for the slot.\r\n").await;
            let mut keys =
                fwd.store.read(|s| s.queue_keys("Q3DEF", None, 2)).await.unwrap().unwrap();
            assert_eq!(keys.len(), 1);
            keys.pop()
        } else {
            None
        };
        drop(blocker);
        pending.await;
        assert!(!super::lock(&calling).contains("Q3DEF"), "no longer waiting or calling");
        assert!(!fwd.sessions.contains("Q3DEF"));
        let rows = history(&fwd, "Q3DEF").await;
        if let Some(key) = queued {
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].outcome, rows[0].counts.sent), (ferrite_store::Outcome::Ok, 1));
            let state = fwd.store.read(move |s| s.delivery_state(&key)).await.unwrap().unwrap();
            assert_eq!(state.as_deref(), Some("sent"));
            let stored = first_in_tech(&far).await;
            assert!(
                String::from_utf8_lossy(&stored).contains("Queued while waiting for the slot.")
            );
        }
        rows.into_iter().filter(|r| r.direction == Direction::Call).count()
    }

    /// #20: a poll that waited for a slot is decided again once it has one,
    /// and isn't made if the partner called in meanwhile: it had its turn.
    #[tokio::test]
    async fn a_waiting_poll_isnt_made_once_the_partner_has_called_in() {
        assert_eq!(poll_waiting_for_a_slot(WhileWaiting::Incoming).await, 0);
    }

    /// #20: decided again by its round's settings, as the round's other
    /// calls are (F112): a reload meanwhile counts from the next round.
    #[tokio::test]
    async fn a_waiting_poll_keeps_its_rounds_settings() {
        assert_eq!(poll_waiting_for_a_slot(WhileWaiting::Disable).await, 1);
    }

    /// #20: a poll that waited while mail was queued for the partner is an
    /// ordinary call once it has its slot: the one call delivers it, and
    /// the delivery is recorded as sent.
    #[tokio::test]
    async fn a_waiting_poll_delivers_what_was_queued_meanwhile() {
        assert_eq!(poll_waiting_for_a_slot(WhileWaiting::QueueMail).await, 1);
    }

    /// #20: a poll says so in the log (`forwarding.polling`), with its
    /// partner, in its session's span; one that became an ordinary call
    /// while it waited doesn't.
    #[tokio::test]
    #[ignore = "reads the process-wide log ring; run on its own"]
    async fn a_poll_is_logged_with_its_partner_and_session() {
        use tracing_subscriber::layer::SubscriberExt;
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::logring::Layer),
        );
        let query = crate::logring::Query {
            event: Some("forwarding.polling".into()),
            text: Some("Q3DEF".into()),
            limit: 100,
            ..Default::default()
        };
        let after = crate::logring::query(&query).0.first().map(|l| l.seq);
        assert_eq!(poll_waiting_for_a_slot(WhileWaiting::Nothing).await, 1);
        let lines = crate::logring::query(&crate::logring::Query { after, ..query }).0;
        assert_eq!(lines.len(), 1, "{lines:?}");
        // (The ring's event filter is a prefix.)
        assert_eq!(lines[0].event, "forwarding.polling");
        assert!(lines[0].spans.iter().any(|(k, v)| k == "session" && !v.is_empty()));
        assert!(lines[0].fields.iter().any(|(k, v)| k == "partner" && v == "Q3DEF"));

        // One that became an ordinary call, mail having been queued while
        // it waited, doesn't say it's polling; its session's end line shows
        // the log had this call too.
        let mut query = crate::logring::Query {
            event: Some("forwarding.".into()),
            limit: 100,
            ..Default::default()
        };
        query.after = crate::logring::query(&query).0.first().map(|l| l.seq);
        assert_eq!(poll_waiting_for_a_slot(WhileWaiting::QueueMail).await, 1);
        let (lines, more) = crate::logring::query(&query);
        assert!(!more);
        assert!(
            lines.iter().any(|l| l.event == "forwarding.session_ended"
                && l.fields.iter().any(|(k, v)| k == "partner" && v == "Q3DEF")
                && l.fields.iter().any(|(k, v)| k == "sent" && v == "1")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.event == "forwarding.polling"), "{lines:?}");
    }

    /// #20: a poll falls due its minutes after the latest session began,
    /// less a second's grace for each of them (up to a minute), for the
    /// time a round's call takes to begin: a short poll keeps its wait.
    #[test]
    fn a_poll_is_due_its_minutes_after_the_latest_session() {
        use super::poll_due;
        let now = 1_000_000;
        assert!(poll_due(60, None, now), "none yet");
        assert!(poll_due(60, Some(now - 7200), now));
        assert!(poll_due(60, Some(now - 3600), now));
        assert!(poll_due(60, Some(now - 3540), now), "a minute's grace");
        assert!(!poll_due(60, Some(now - 3539), now));
        for (minutes, grace) in [(1, 1), (2, 2), (31, 31), (120, 60)] {
            let every = minutes as i64 * 60;
            assert!(poll_due(minutes, Some(now - every + grace), now), "{minutes}");
            assert!(!poll_due(minutes, Some(now - every + grace + 1), now), "{minutes}");
        }
        assert!(!poll_due(1, Some(now), now), "not at once");
        assert!(!poll_due(60, Some(now + 10), now), "the clock went back");
        assert!(!poll_due(u64::MAX, Some(0), now), "no overflow");
    }

    /// #20: whether a round calls a partner: within its hours, for mail
    /// queued, or with nothing queued once its `poll_minutes` have gone by
    /// since its latest session either way.
    #[tokio::test]
    async fn a_round_calls_for_mail_queued_or_a_poll_due() {
        use super::{Why, due};
        use ferrite_store::Direction;
        let fwd = forwarder("Q1ABC", &[("Q3DEF", "telnet 192.0.2.1:23")]);
        let mut p = fwd.routes.get().partner[0].clone();
        let noon: jiff::Timestamp = "2027-01-01T12:00:00Z".parse().unwrap();
        let began = |direction, minutes_ago: i64| {
            let store = fwd.store.clone();
            let at = noon.as_second() - minutes_ago * 60;
            async move {
                store
                    .call(move |s| s.session_started("Q3DEF", direction, "", false, at))
                    .await
                    .unwrap()
                    .unwrap();
            }
        };
        assert_eq!(due(&fwd.store, &p, noon).await, Err("nothing queued".into()));
        p.poll_minutes = Some(60);
        assert_eq!(due(&fwd.store, &p, noon).await, Ok(Why::Poll), "never had a session");
        began(Direction::Call, 61).await;
        assert_eq!(due(&fwd.store, &p, noon).await, Ok(Why::Poll));
        p.hours = Some("00-06".into());
        assert_eq!(due(&fwd.store, &p, noon).await, Err("outside hours 00-06".into()));
        p.hours = Some("10-13".into());
        assert_eq!(due(&fwd.store, &p, noon).await, Ok(Why::Poll));
        // It called in since: it has had its turn.
        began(Direction::Answer, 30).await;
        let not_yet = Err("nothing queued, and not due to poll".into());
        assert_eq!(due(&fwd.store, &p, noon).await, not_yet);
        post_tech(&fwd, b"For Q3DEF.\r\n").await;
        assert_eq!(due(&fwd.store, &p, noon).await, Ok(Why::Queued));
        p.hours = Some("00-06".into());
        assert_eq!(due(&fwd.store, &p, noon).await, Err("outside hours 00-06".into()));
    }

    /// #20 through the scheduler: a partner with `poll_minutes` and nothing
    /// queued for it is called at a round, and what it has for us comes;
    /// the rounds after find its session too recent, and don't call again.
    /// One without it isn't called at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_polled_partner_is_called_with_nothing_queued_for_it() {
        assert_eq!(calls_in_rounds(Some(60)).await, 1);
        assert_eq!(calls_in_rounds(None).await, 0);
    }

    /// Runs the scheduler for 1.5 seconds of rounds 100 ms apart, with Q3DEF
    /// (polled every `poll` minutes, if at all) holding a bulletin for us
    /// and nothing queued for it; how many times it was called, once what
    /// each call did has been checked.
    async fn calls_in_rounds(poll: Option<u64>) -> usize {
        use ferrite_mailbox::Terminal;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let far = Arc::new(forwarder("Q3DEF", &[("Q1ABC", "telnet 192.0.2.1:23")]));
        post_tech(&far, b"Waiting at the partner.\r\n").await;
        let called = Arc::new(AtomicUsize::new(0));
        let partner = {
            let (far, called) = (far.clone(), called.clone());
            tokio::spawn(async move {
                loop {
                    let (s, _) = listener.accept().await.unwrap();
                    called.fetch_add(1, Ordering::SeqCst);
                    let mut t = super::TelnetTerminal::new(s, "far");
                    t.write_text("login: ").await.unwrap();
                    t.read_line().await.unwrap();
                    t.write_text("Password: ").await.unwrap();
                    t.read_line().await.unwrap();
                    t.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours())).await.unwrap();
                    let sid = super::Sid::parse(&t.read_line().await.unwrap().unwrap()).unwrap();
                    far.answer(&mut t, "Q1ABC", &sid).await.unwrap();
                }
            })
        };

        let near = Arc::new(forwarder("Q1ABC", &[("Q3DEF", "telnet 192.0.2.1:23")]));
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("t".into(), &config));
        registry.set_forward_sessions(near.sessions.clone());
        let mut partners = near.routes.get().partner.clone();
        partners[0].connect = vec![format!("telnet {addr}")];
        partners[0].poll_minutes = poll;
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        let settings = crate::reload::ForwardSettings {
            generation: 0,
            partners,
            logins: [("Q3DEF".to_string(), login)].into(),
            interval: std::time::Duration::from_millis(100),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source: None,
        };
        let sched = super::Scheduler {
            fwd: near.clone(),
            node: None,
            settings: super::Live::new(settings),
            registry: registry.clone(),
            isolated: false,
        };
        let (_kick, kicks) = tokio::sync::mpsc::channel(4);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(super::scheduler(sched, kicks, stopping));
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        stop.send(true).unwrap();
        running.await.unwrap();
        partner.abort();

        let rows = history(&near, "Q3DEF").await;
        let calls = called.load(Ordering::SeqCst);
        assert_eq!(rows.len(), calls, "each call recorded: {rows:?}");
        if calls > 0 {
            // A session with nothing to send isn't a failure.
            assert_eq!((rows[0].outcome, rows[0].counts.sent), (ferrite_store::Outcome::Ok, 0));
            assert_eq!(rows[0].counts.received, 1);
            let stored = first_in_tech(&near).await;
            assert!(String::from_utf8_lossy(&stored).contains("Waiting at the partner."));
        }
        calls
    }

    /// A partner with no connect line waits to be called: rounds with mail
    /// queued for it, and a kick of everyone, don't try to call it (each
    /// try would fail, "no connect line", and count as a failure in a row).
    /// A kick naming it does, and its session says why it can't.
    #[tokio::test]
    async fn a_partner_that_waits_to_be_called_isnt_called() {
        use std::sync::Arc;
        let near = Arc::new(forwarder("Q1ABC", &[("Q3DEF", "telnet 192.0.2.1:23")]));
        post_tech(&near, b"For Q3DEF, when it calls.\r\n").await;
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("t".into(), &config));
        let mut partners = near.routes.get().partner.clone();
        partners[0].connect = vec![];
        partners[0].poll_minutes = Some(1);
        let settings = crate::reload::ForwardSettings {
            generation: 0,
            partners,
            logins: Default::default(),
            interval: std::time::Duration::from_millis(100),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source: None,
        };
        let sched = super::Scheduler {
            fwd: near.clone(),
            node: None,
            settings: super::Live::new(settings),
            registry: registry.clone(),
            isolated: false,
        };
        let (kick, kicks) = tokio::sync::mpsc::channel(4);
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(super::scheduler(sched, kicks, stopping));
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(500));
        pause().await;
        kick.send(None).await.unwrap();
        pause().await;
        let rows = history(&near, "Q3DEF").await;
        assert!(rows.is_empty(), "not called by rounds or a kick of everyone: {rows:?}");

        kick.send(Some("q3def".into())).await.unwrap();
        let rows = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let rows = history(&near, "Q3DEF").await;
                if rows.first().is_some_and(|r| r.ended_at.is_some()) {
                    break rows;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the kick naming it calls it");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].outcome, ferrite_store::Outcome::Failed);
        assert_eq!(rows[0].error.as_deref(), Some("no connect line"));
        stop.send(true).unwrap();
        running.await.unwrap();
    }

    /// A silent partner (Q2XYZ, listed first) and a working one (Q3DEF),
    /// called by one kick with `max_sessions`: the scheduler, its registry,
    /// the forwarder, and how to stop it.
    struct Two {
        fwd: std::sync::Arc<super::Forwarder>,
        registry: std::sync::Arc<crate::registry::Registry>,
        stop: tokio::sync::watch::Sender<bool>,
        running: tokio::task::JoinHandle<()>,
    }

    impl Two {
        fn result(&self, call: &str) -> Option<String> {
            let status = self.registry.status();
            status.partners.iter().find(|p| p.call == call).and_then(|p| p.last_result.clone())
        }

        /// Whether Q3DEF's session finished within `secs`.
        async fn working_done_within(&self, secs: u64) -> bool {
            tokio::time::timeout(std::time::Duration::from_secs(secs), async {
                while self.result("Q3DEF").is_none() {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await
            .is_ok()
        }
    }

    async fn two_partners(max_sessions: usize, limit_secs: u64) -> Two {
        let (silent, working) = (silent_partner().await, working_partner().await);
        scheduled(
            &[("Q2XYZ", &format!("telnet {silent}")), ("Q3DEF", &format!("telnet {working}"))],
            max_sessions,
            limit_secs,
        )
        .await
    }

    /// The scheduler over `partners`, kicked once.
    async fn scheduled(partners: &[(&str, &str)], max_sessions: usize, limit_secs: u64) -> Two {
        let fwd = std::sync::Arc::new(forwarder("Q1ABC", partners));
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let login =
            |l: &str| ferrite_config::ForwardLogin { login: l.into(), password: Some("pw".into()) };
        let settings = crate::reload::ForwardSettings {
            generation: 0,
            partners: fwd.routes.get().partner.clone(),
            logins: partners.iter().map(|(call, _)| (call.to_string(), login("Q1ABC"))).collect(),
            interval: std::time::Duration::from_secs(3600),
            max_sessions,
            session_limit: std::time::Duration::from_secs(limit_secs),
            source: None,
        };
        let registry = std::sync::Arc::new(crate::registry::Registry::new("t".into(), &config));
        registry.set_forward_sessions(fwd.sessions.clone());
        let sched = super::Scheduler {
            fwd: fwd.clone(),
            node: None,
            settings: super::Live::new(settings),
            registry: registry.clone(),
            isolated: false,
        };
        let (kick, kicks) = tokio::sync::mpsc::channel(4);
        registry.set_kick(kick.clone());
        let (stop_tx, stop) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(super::scheduler(sched, kicks, stop));
        kick.send(None).await.unwrap();
        Two { fwd, registry, stop: stop_tx, running }
    }

    /// A partner's `source` overrides `[forward] source`; a source that
    /// can't be used fails the call rather than going out from another
    /// address (192.0.2.1 isn't this host's).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_partners_source_or_none_at_all() {
        let near = forwarder("Q1ABC", &[("Q3DEF", "telnet 127.0.0.1:1")]);
        let login =
            |l: &str| ferrite_config::ForwardLogin { login: l.into(), password: Some("pw".into()) };
        let round = |source: Option<std::net::IpAddr>| crate::reload::ForwardSettings {
            generation: 0,
            partners: vec![],
            logins: [("Q3DEF".to_string(), login("Q1ABC"))].into(),
            interval: std::time::Duration::from_secs(3600),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source,
        };
        let unusable: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let mut p = near.routes.get().partner[0].clone();
        p.connect = vec![format!("telnet {}", working_partner().await)];

        let e = super::call_partner(&near, None, &p, &round(Some(unusable))).await.unwrap_err();
        assert!(e.to_string().contains("source 192.0.2.1"), "{e}");

        p.source = Some([127, 0, 0, 1].into());
        let s = super::call_partner(&near, None, &p, &round(Some(unusable))).await.unwrap();
        assert_eq!(s.sent, 0, "called from the partner's own source");

        p.connect = vec![format!("telnet {}", working_partner().await)];
        p.source = Some(unusable);
        let e = super::call_partner(&near, None, &p, &round(None)).await.unwrap_err();
        assert!(
            e.to_string().contains("source 192.0.2.1"),
            "the partner's, though [forward] has none"
        );
    }

    /// The connect lines are tried in order until one connects. Once one
    /// has, a failed session ends the call: the next isn't tried.
    #[tokio::test(flavor = "multi_thread")]
    async fn alternates_until_one_connects() {
        let near = forwarder("Q1ABC", &[("Q3DEF", "telnet 127.0.0.1:1")]);
        let round = crate::reload::ForwardSettings {
            generation: 0,
            partners: vec![],
            logins: [(
                "Q3DEF".to_string(),
                ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) },
            )]
            .into(),
            interval: std::time::Duration::from_secs(3600),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source: None,
        };
        let closed = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let mut p = near.routes.get().partner[0].clone();
        p.connect = vec![
            "netrom Q3DEF-7".into(),
            format!("telnet {closed}"),
            format!("telnet {}", working_partner().await),
        ];
        let s = super::call_partner(&near, None, &p, &round).await.unwrap();
        assert_eq!(s.sent, 0, "the third line carried the session");

        // None connects: the error names each line and why.
        p.connect.truncate(2);
        let e = super::call_partner(&near, None, &p, &round).await.unwrap_err().to_string();
        assert!(e.starts_with("netrom Q3DEF-7: netrom connect, but no NET/ROM node"), "{e}");
        assert!(e.contains(&format!("; telnet {closed}: ")), "{e}");

        // The first connects, then hangs up before the login.
        let hangs_up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hangs_up_at = hangs_up.local_addr().unwrap();
        tokio::spawn(async move { drop(hangs_up.accept().await) });
        let spare = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        p.connect = vec![
            format!("telnet {hangs_up_at}"),
            format!("telnet {}", spare.local_addr().unwrap()),
        ];
        assert!(super::call_partner(&near, None, &p, &round).await.is_err());
        let called =
            tokio::time::timeout(std::time::Duration::from_millis(300), spare.accept()).await;
        assert!(called.is_err(), "the alternate isn't called once one has connected");
    }

    /// F08: the first connect line is a NET/ROM call given up (unanswered
    /// through its retry), the next reaches the partner by telnet, and the
    /// radio's answer comes late, while that session runs. The late answer
    /// is told to let go and starts nothing: one session, under the
    /// partner's one guard, recorded once, and the bulletin waiting goes
    /// once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_radio_answer_after_the_fallback_starts_nothing() {
        fallback_with_late_answer(false).await;
    }

    /// F08 straight over AX.25: the first connect line is a direct call,
    /// on a port with a short T1 and one retry. The SABM and its retry go
    /// unanswered, and only once the link has given up does the next line
    /// reach the partner by telnet. The far end's UA comes late, while that
    /// session runs: it's disconnected (DISC) and starts nothing, as above.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_direct_answer_after_the_fallback_starts_nothing() {
        fallback_with_late_answer(true).await;
    }

    /// F08, the first line a NET/ROM call or, with `direct`, a direct one.
    async fn fallback_with_late_answer(direct: bool) {
        use ferrite_ax25::Unnumbered;
        use ferrite_mailbox::Terminal;
        use ferrite_netrom::{Opcode, Packet};
        use std::sync::Arc;
        let within = std::time::Duration::from_secs(5);
        // The partner by telnet, held at a gate before its login prompt.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let far = Arc::new(forwarder("Q3DEF", &[("Q1ABC", "telnet 192.0.2.1:23")]));
        let (reached, mut is_reached) = tokio::sync::oneshot::channel();
        let (open_gate, gate) = tokio::sync::oneshot::channel::<()>();
        let partner = {
            let far = far.clone();
            tokio::spawn(async move {
                let (s, _) = listener.accept().await.unwrap();
                let _ = reached.send(());
                gate.await.unwrap();
                let mut t = super::TelnetTerminal::new(s, "far");
                t.write_text("login: ").await.unwrap();
                t.read_line().await.unwrap();
                t.write_text("Password: ").await.unwrap();
                t.read_line().await.unwrap();
                t.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours())).await.unwrap();
                let sid = super::Sid::parse(&t.read_line().await.unwrap().unwrap()).unwrap();
                far.answer(&mut t, "Q1ABC", &sid).await.unwrap()
            })
        };

        let near = Arc::new(forwarder("Q1ABC", &[("Q3DEF", "telnet 192.0.2.1:23")]));
        post_tech(&near, b"Sent once, by telnet.\r\n").await;
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("t".into(), &config));
        registry.set_forward_sessions(near.sessions.clone());
        let mailbox = Arc::new(ferrite_mailbox::Context::new(
            near.store.clone(),
            near.routes.get(),
            near.station.clone(),
            None,
            Default::default(),
        ));
        let (radio, mut neighbor, stop_radio, task) = crate::node::test_radio_with_port(
            "Q3DEF-7",
            mailbox,
            near.clone(),
            registry.clone(),
            direct,
        )
        .await;
        let mut partners = near.routes.get().partner.clone();
        let first_line = if direct { "ax25 TO-NEIGHBOR Q3DEF-7" } else { "netrom Q3DEF-7" };
        partners[0].connect = vec![first_line.into(), format!("telnet {addr}")];
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        let settings = crate::reload::ForwardSettings {
            generation: 0,
            partners,
            logins: [("Q3DEF".to_string(), login)].into(),
            interval: std::time::Duration::from_secs(3600),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source: None,
        };
        let sched = super::Scheduler {
            fwd: near.clone(),
            node: Some(radio),
            settings: super::Live::new(settings),
            registry: registry.clone(),
            isolated: false,
        };
        let (kick, kicks) = tokio::sync::mpsc::channel(4);
        registry.set_kick(kick.clone());
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let running = tokio::spawn(super::scheduler(sched, kicks, stopping));
        kick.send(None).await.unwrap();

        // The radio call: asked for, and again, and never answered.
        let first = if direct {
            neighbor.expect_direct(Unnumbered::Sabm).await;
            neighbor.expect_direct(Unnumbered::Sabm).await;
            // The link gives up 2 seconds after its retry; not before.
            let early =
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut is_reached).await;
            assert!(early.is_err(), "the next line waits for the link to give up");
            None
        } else {
            let first = neighbor.next(within).await.expect("the call");
            assert_eq!(first.opcode, Opcode::ConnectRequest);
            let retry = neighbor.next(within).await.expect("its retry");
            assert_eq!(
                (retry.opcode, retry.index, retry.id),
                (Opcode::ConnectRequest, first.index, first.id)
            );
            Some(first)
        };
        // Given up, and the next line reaches the partner, under its guard.
        tokio::time::timeout(within, is_reached).await.unwrap().unwrap();
        assert_eq!(near.sessions.list(), ["Q3DEF"]);

        // The radio's answer, late: told to let go, and nothing more.
        if let Some(first) = first {
            let late = Packet {
                origin: neighbor.call.clone(),
                dest: neighbor.node.clone(),
                ttl: 10,
                index: first.index,
                id: first.id,
                tx: 3,
                rx: 4,
                opcode: Opcode::ConnectAck,
                flags: 0,
                payload: vec![4],
            };
            neighbor.send(&late).await;
            let disc = neighbor.next(within).await.expect("a disconnect");
            assert_eq!((disc.opcode, disc.index, disc.id), (Opcode::DisconnectRequest, 3, 4));
        } else {
            neighbor.reply_direct(Unnumbered::Ua).await;
            neighbor.expect_direct(Unnumbered::Disc).await;
            neighbor.reply_direct(Unnumbered::Ua).await;
        }
        let quiet = neighbor.next(std::time::Duration::from_millis(500)).await;
        assert!(quiet.is_none(), "nothing more over the radio: {quiet:?}");
        assert_eq!(near.sessions.list(), ["Q3DEF"], "still the one session");

        // The session by telnet goes on, and the bulletin goes, once.
        open_gate.send(()).unwrap();
        let far_summary = tokio::time::timeout(within, partner).await.unwrap().unwrap();
        assert_eq!(far_summary.received, 1);
        let result = || {
            let status = registry.status();
            status.partners.iter().find(|p| p.call == "Q3DEF").and_then(|p| p.last_result.clone())
        };
        tokio::time::timeout(within, async {
            while result().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result().as_deref(), Some("sent 1, received 0"));
        assert!(near.sessions.list().is_empty(), "the guard is let go");
        let rows = history(&near, "Q3DEF").await;
        assert_eq!(rows.len(), 1, "one session: {rows:?}");
        assert_eq!(rows[0].via, format!("telnet {addr}"));
        assert_eq!((rows[0].outcome, rows[0].counts.sent), (ferrite_store::Outcome::Ok, 1));
        let waiting = near.store.read(|s| s.forward_waiting()).await.unwrap().unwrap();
        assert!(waiting.iter().all(|(p, ..)| p != "Q3DEF"), "nothing left waiting: {waiting:?}");
        let stored = first_in_tech(&far).await;
        assert!(String::from_utf8_lossy(&stored).contains("Sent once, by telnet."));
        stop.send(true).unwrap();
        running.await.unwrap();
        stop_radio.send(true).unwrap();
        tokio::time::timeout(within, task).await.unwrap().unwrap();
    }

    /// A NET/ROM circuit the test answers as the partner: our numbers for
    /// it, its own send count, and how much of ours it has had.
    struct FarCircuit {
        index: u8,
        id: u8,
        tx: u8,
        vr: u8,
    }

    impl FarCircuit {
        fn packet(
            &self,
            n: &crate::node::TestNeighbor,
            opcode: ferrite_netrom::Opcode,
        ) -> ferrite_netrom::Packet {
            ferrite_netrom::Packet {
                origin: n.call.clone(),
                dest: n.node.clone(),
                ttl: 10,
                index: self.index,
                id: self.id,
                tx: 0,
                rx: 0,
                opcode,
                flags: 0,
                payload: vec![],
            }
        }

        /// Answers the next call (whatever is still coming from an earlier
        /// one aside): accepted, as circuit 3, ID 4, at the far end.
        async fn answer(n: &mut crate::node::TestNeighbor) -> Self {
            use ferrite_netrom::Opcode;
            let within = std::time::Duration::from_secs(5);
            let request = loop {
                let p = n.next(within).await.expect("a call");
                if p.opcode == Opcode::ConnectRequest {
                    break p;
                }
            };
            let c = FarCircuit { index: request.index, id: request.id, tx: 0, vr: 0 };
            let ack = ferrite_netrom::Packet {
                tx: 3,
                rx: 4,
                payload: vec![4],
                ..c.packet(n, Opcode::ConnectAck)
            };
            n.send(&ack).await;
            c
        }

        async fn say(&mut self, n: &mut crate::node::TestNeighbor, text: &[u8]) {
            let p = ferrite_netrom::Packet {
                tx: self.tx,
                rx: self.vr,
                payload: text.to_vec(),
                ..self.packet(n, ferrite_netrom::Opcode::Info)
            };
            self.tx = self.tx.wrapping_add(1);
            n.send(&p).await;
        }

        /// What the node sends on the circuit, each packet acknowledged as
        /// it comes, until `done` says it's enough.
        async fn hear_until(
            &mut self,
            n: &mut crate::node::TestNeighbor,
            done: impl Fn(&[u8]) -> bool,
        ) -> Vec<u8> {
            use ferrite_netrom::Opcode;
            let mut got = Vec::new();
            while !done(&got) {
                let p =
                    n.next(std::time::Duration::from_secs(5)).await.expect("more from the node");
                // Ours, on the far end's numbers for the circuit.
                if p.opcode != Opcode::Info || (p.index, p.id) != (3, 4) {
                    continue;
                }
                if p.tx == self.vr {
                    got.extend_from_slice(&p.payload);
                    self.vr = self.vr.wrapping_add(1);
                }
                let ack = ferrite_netrom::Packet { rx: self.vr, ..self.packet(n, Opcode::InfoAck) };
                n.send(&ack).await;
            }
            got
        }
    }

    /// How many whole B1 messages (SOH header, STX blocks, EOT and its
    /// checksum) `b` holds.
    fn b1_messages(b: &[u8]) -> usize {
        let (mut i, mut n) = (0, 0);
        while i < b.len() {
            let step = match b[i] {
                0x01 => b.get(i + 1).map(|&l| 2 + usize::from(l)),
                0x02 => b.get(i + 1).map(|&l| 2 + if l == 0 { 256 } else { usize::from(l) }),
                0x04 if i + 1 < b.len() => {
                    n += 1;
                    Some(2)
                }
                _ => None,
            };
            match step {
                Some(s) if i + s <= b.len() => i += s,
                _ => break,
            }
        }
        n
    }

    /// F09: over radio, B1, three messages offered and answered each its own
    /// way (`FS +-=`), and the partner gone before it takes the one it
    /// accepted. Each answer stands as given: the declined one is recorded
    /// and never offered again, the deferred one waits, and so does the one
    /// accepted but never delivered. The next call offers just those two,
    /// the partner takes both, and each goes once.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_answer_stands_when_the_link_is_lost_after_them() {
        use ferrite_netrom::Opcode;
        use std::sync::Arc;
        let near = Arc::new(forwarder("Q1ABC", &[("Q3DEF", "netrom Q3DEF-7")]));
        for body in [b"Accepted.\r\n", b"Declined.\r\n", b"Deferred.\r\n"] {
            post_tech(&near, body).await;
        }
        let queued = |near: &super::Forwarder| {
            let store = near.store.clone();
            async move { store.call(|s| s.forward_queue("Q3DEF", 10)).await.unwrap().unwrap() }
        };
        let ids: Vec<i64> = queued(&near).await.iter().map(|m| m.message_id).collect();
        assert_eq!(ids.len(), 3);
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("t".into(), &config));
        let mailbox = Arc::new(ferrite_mailbox::Context::new(
            near.store.clone(),
            near.routes.get(),
            near.station.clone(),
            None,
            Default::default(),
        ));
        let (radio, mut n, stop_radio, _) =
            crate::node::test_radio("Q3DEF-7", mailbox, near.clone(), registry).await;
        let p = near.routes.get().partner[0].clone();
        let round = crate::reload::ForwardSettings {
            generation: 0,
            partners: vec![],
            logins: Default::default(),
            interval: std::time::Duration::from_secs(3600),
            max_sessions: 1,
            session_limit: std::time::Duration::from_secs(60),
            source: None,
        };
        let sid = b"[FBB-7.0-B1FHM$]\r>\r";
        let offers_end = |b: &[u8]| String::from_utf8_lossy(b).contains("F>");

        // The first call: answered each its own way, then the circuit is gone.
        let call = {
            let (near, radio, p, round) = (near.clone(), radio.clone(), p.clone(), round.clone());
            tokio::spawn(async move { super::call_partner(&near, Some(&radio), &p, &round).await })
        };
        let mut c = FarCircuit::answer(&mut n).await;
        c.say(&mut n, sid).await;
        let offers = String::from_utf8_lossy(&c.hear_until(&mut n, offers_end).await).into_owned();
        assert_eq!(offers.matches("FA ").count(), 3, "{offers}");
        c.say(&mut n, b"FS +-=\r").await;
        n.send(&c.packet(&n, Opcode::DisconnectRequest)).await;
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), call).await;
        assert!(ended.unwrap().unwrap().is_err(), "the session was cut off");

        let waiting: Vec<i64> = queued(&near).await.iter().map(|m| m.message_id).collect();
        assert_eq!(waiting, [ids[0], ids[2]], "the accepted and the deferred wait");
        let state = |id: i64| {
            let store = near.store.clone();
            async move {
                let key = ferrite_store::QueueKey::new(id, "Q3DEF", None);
                store.call(move |s| s.delivery_state(&key)).await.unwrap().unwrap().unwrap()
            }
        };
        assert_eq!(state(ids[1]).await, "declined", "the decline stands");

        // The next call: offered just those two, both taken, each once.
        let call = {
            let near = near.clone();
            tokio::spawn(async move { super::call_partner(&near, Some(&radio), &p, &round).await })
        };
        let mut c = FarCircuit::answer(&mut n).await;
        c.say(&mut n, sid).await;
        let offers = String::from_utf8_lossy(&c.hear_until(&mut n, offers_end).await).into_owned();
        assert_eq!(offers.matches("FA ").count(), 2, "{offers}");
        c.say(&mut n, b"FS ++\r").await;
        let sent = c.hear_until(&mut n, |b| b1_messages(b) == 2).await;
        assert_eq!(b1_messages(&sent), 2);
        c.say(&mut n, b"FF\r").await;
        let last = c.hear_until(&mut n, |b| String::from_utf8_lossy(b).contains("FQ")).await;
        assert!(String::from_utf8_lossy(&last).contains("FQ"));
        n.send(&c.packet(&n, Opcode::DisconnectRequest)).await;
        let summary = tokio::time::timeout(std::time::Duration::from_secs(5), call).await;
        let summary = summary.unwrap().unwrap().unwrap();
        assert_eq!((summary.sent, summary.declined_by_partner), (2, 0));
        assert!(queued(&near).await.is_empty(), "nothing waits");
        assert_eq!((state(ids[0]).await, state(ids[2]).await), ("sent".into(), "sent".into()));
        assert_eq!(state(ids[1]).await, "declined", "still declined");
        stop_radio.send(true).unwrap();
    }

    /// Each partner's call is its own: one that logs in and then goes quiet
    /// doesn't hold up another, which finishes at once. Stopping ends the
    /// quiet one too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_partner_holds_up_nobody_else() {
        let two = two_partners(4, 3600).await;
        assert!(two.working_done_within(10).await, "finished while the silent one waited");
        assert_eq!(two.result("Q3DEF").as_deref(), Some("sent 0, received 0"));
        assert_eq!(two.result("Q2XYZ"), None, "the silent one is still waiting");
        // Both calls are in the history: the working one's has ended, with
        // the line that reached it; the silent one's is still running.
        use ferrite_store::{Direction, Outcome};
        let done = history(&two.fwd, "Q3DEF").await;
        assert_eq!(done.len(), 1);
        assert_eq!((done[0].direction, done[0].outcome), (Direction::Call, Outcome::Ok));
        assert!(done[0].connected && done[0].via.starts_with("telnet 127.0.0.1:"), "{done:?}");
        assert!(done[0].ended_at.is_some() && done[0].error.is_none());
        assert_eq!(history(&two.fwd, "Q2XYZ").await[0].outcome, Outcome::Running);
        assert!(two.fwd.sessions.contains("Q2XYZ") && !two.fwd.sessions.contains("Q3DEF"));
        // status says which is in session now.
        let in_session = |call: &str| {
            two.registry.status().partners.iter().find(|p| p.call == call).unwrap().in_session
        };
        assert!(in_session("Q2XYZ") && !in_session("Q3DEF"));
        two.stop.send(true).unwrap();
        two.running.await.unwrap();
        assert!(!two.fwd.sessions.contains("Q2XYZ"), "stopping ended the silent call");
        assert!(!in_session("Q2XYZ"), "and status says so");
        // Cut off by the stop: the next start marks it interrupted.
        assert_eq!(history(&two.fwd, "Q2XYZ").await[0].outcome, Outcome::Running);
        let status = two.registry.status();
        let ok = status.partners.iter().find(|p| p.call == "Q3DEF").unwrap();
        assert!(ok.last_ok.is_some() && ok.failures_in_a_row == 0, "{ok:?}");
    }

    /// A session past its limit is ended and reported, and frees its slot.
    /// With one slot, both partners get their turn, in whichever order they
    /// took it: the silent one is cut at the limit, the working one done.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_past_its_limit_is_ended() {
        let two = two_partners(1, 1).await;
        let both = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while two.result("Q2XYZ").is_none() || two.result("Q3DEF").is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        assert!(both.await.is_ok(), "both had a turn");
        assert_eq!(two.result("Q2XYZ").as_deref(), Some("failed: the session went past 1 second"));
        assert_eq!(two.result("Q3DEF").as_deref(), Some("sent 0, received 0"));
        assert!(two.fwd.sessions.list().is_empty());
        let cut = &history(&two.fwd, "Q2XYZ").await[0];
        assert_eq!(cut.outcome, ferrite_store::Outcome::Failed);
        assert_eq!(cut.error.as_deref(), Some("the session went past 1 second"));
        assert!(cut.connected, "it got as far as the partner: {cut:?}");
        two.stop.send(true).unwrap();
        two.running.await.unwrap();
    }

    /// A partner nothing reaches: each call is recorded as failed without a
    /// connection, and status counts the failures in a row, from the
    /// history.
    #[tokio::test(flavor = "multi_thread")]
    async fn calls_that_never_connect_are_failures_in_a_row() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let two = scheduled(&[("Q2XYZ", &format!("telnet {closed}"))], 1, 3600).await;
        let failures = |two: &Two| {
            two.registry
                .status()
                .partners
                .iter()
                .find(|p| p.call == "Q2XYZ")
                // Not listed until the scheduler's first refresh.
                .map_or(0, |p| p.failures_in_a_row)
        };
        let counted = |n: i64| {
            let two = &two;
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while failures(two) != n {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                })
                .await
                .is_ok()
            }
        };
        assert!(counted(1).await, "the first failure counted");
        let row = &history(&two.fwd, "Q2XYZ").await[0];
        assert_eq!(row.outcome, ferrite_store::Outcome::Failed);
        assert!(!row.connected && row.via.is_empty(), "{row:?}");
        assert!(row.error.is_some());
        two.registry.kick(Some("Q2XYZ".into())).unwrap();
        assert!(counted(2).await, "and the second");
        let status = two.registry.status();
        let p = status.partners.iter().find(|p| p.call == "Q2XYZ").unwrap();
        assert!(p.last_ok.is_none() && p.last_result.as_deref().unwrap().starts_with("failed: "));
        two.stop.send(true).unwrap();
        two.running.await.unwrap();
    }

    /// With one slot, never two sessions at once; the silent partner ends
    /// up holding it whichever went first (the working one finishes).
    #[tokio::test(flavor = "multi_thread")]
    async fn calls_beyond_max_sessions_wait_for_a_slot() {
        let two = two_partners(1, 3600).await;
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < until {
            assert!(two.fwd.sessions.list().len() <= 1, "{:?}", two.fwd.sessions.list());
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(two.fwd.sessions.list(), ["Q2XYZ"]);
        assert_eq!(two.result("Q2XYZ"), None, "the silent one still has the slot");
        two.stop.send(true).unwrap();
        two.running.await.unwrap();
    }

    /// `tcp host:port`: a plain TCP connection, as to LinBPQ's FBB port. The
    /// login, password and `after_login` lines go out at once (nothing
    /// prompts), our SID offers B1 because the connection is binary-clean,
    /// and a bulletin goes over B1 and arrives intact.
    #[tokio::test(flavor = "multi_thread")]
    async fn b1_over_plain_tcp() {
        use ferrite_mailbox::Terminal;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let far = std::sync::Arc::new(forwarder("Q3DEF", &[("Q1ABC", "telnet 192.0.2.1:23")]));
        let far2 = far.clone();
        let partner = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut t = ferrite_telnet::RawTerminal::new(s, "far");
            let mut first = Vec::new();
            for _ in 0..3 {
                first.push(t.read_line().await.unwrap().unwrap());
            }
            t.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours_for(true))).await.unwrap();
            let their_sid = t.read_line().await.unwrap().unwrap();
            let sid = super::Sid::parse(&their_sid).unwrap();
            let summary = far2.answer(&mut t, "Q1ABC", &sid).await.unwrap();
            (first, their_sid, summary)
        });
        let near = forwarder("Q1ABC", &[("Q3DEF", &format!("tcp {addr}"))]);
        post_tech(&near, b"Sent by B1 over a plain TCP connection.\r\n").await;
        let mut p = near.routes.get().partner[0].clone();
        p.after_login = vec!["BBS".into()];
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        let stream = super::open(&addr.to_string(), None).await.unwrap();
        let mut summary = ferrite_fwd::Summary::default();
        super::call_raw(&near, &p, stream, &addr.to_string(), &login, &mut summary).await.unwrap();
        let (first, their_sid, far_summary) = partner.await.unwrap();
        assert_eq!(first, ["Q1ABC", "pw", "BBS"], "login, password, after_login");
        assert!(super::Sid::parse(&their_sid).unwrap().b1(), "B1 offered: {their_sid}");
        assert_eq!((summary.sent, far_summary.received), (1, 1));
        let body = first_in_tech(&far).await;
        assert!(String::from_utf8_lossy(&body).contains("Sent by B1 over a plain TCP connection."));
    }

    /// Posts a bulletin to tech@ww at `near`.
    async fn post_tech(near: &super::Forwarder, body: &'static [u8]) {
        let (routes, station) = (near.routes.get(), near.station.clone());
        near.store
            .call(move |s| {
                ferrite_mailbox::post(
                    s,
                    &routes,
                    &station,
                    &ferrite_mailbox::Post {
                        kind: ferrite_core::MessageType::Bulletin,
                        to: "tech@ww",
                        from: "q1abc@q1abc.#nyc.ny.usa.noam",
                        subject: "A test bulletin",
                        body,
                        bid: None,
                        origin: "test",
                        received_from: None,
                        raw: None,
                        received: None,
                        force_hold: None,
                        date_sent: None,
                    },
                )
            })
            .await
            .unwrap()
            .unwrap();
    }

    /// The first message filed in tech at `far`, as stored.
    async fn first_in_tech(far: &super::Forwarder) -> Vec<u8> {
        far.store
            .call(|s| {
                let a = s.area_id("tech")?.expect("filed in tech");
                Ok::<_, ferrite_store::StoreError>(s.read_message(a, 1, 0)?.unwrap().1.raw)
            })
            .await
            .unwrap()
            .unwrap()
    }

    /// `[telnet] listen_raw`: a partner calls in over plain TCP, sending its
    /// login and password at once (as ferrite does to LinBPQ's FBB port),
    /// through the mailbox's own login and SID, and the two agree on B1:
    /// ferrite calling ferrite, a bulletin whose compressed form holds 0xFF.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partner_calls_in_over_plain_tcp() {
        let far = forwarder("Q3DEF", &[("Q1ABC", "telnet 192.0.2.1:23")]);
        far.store
            .call(|s| {
                s.transaction(|tx| {
                    let id = tx.upsert_user(&ferrite_store::UserRecord {
                        login: "Q1ABC".into(),
                        callsign: Some("Q1ABC".into()),
                        ..Default::default()
                    })?;
                    tx.set_roles(id, "user,bbs")?;
                    tx.set_password_hash(id, &ferrite_store::auth::hash_password("pw").unwrap())
                })
            })
            .await
            .unwrap()
            .unwrap();
        let cx = std::sync::Arc::new(ferrite_mailbox::Context::new(
            far.store.clone(),
            far.routes.get(),
            far.station.clone(),
            None,
            Default::default(),
        ));
        let far = std::sync::Arc::new(far);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let answering = {
            let far = far.clone();
            tokio::spawn(async move {
                let (s, peer) = listener.accept().await.unwrap();
                let _ = crate::telnet::raw_session(s, peer, cx, far).await;
            })
        };
        let near = forwarder("Q1ABC", &[("Q3DEF", &format!("tcp {addr}"))]);
        let body: &'static [u8] = Box::leak(varied_text().into_boxed_slice());
        post_tech(&near, body).await;
        let p = near.routes.get().partner[0].clone();
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        let stream = super::open(&addr.to_string(), None).await.unwrap();
        let mut summary = ferrite_fwd::Summary::default();
        super::call_raw(&near, &p, stream, &addr.to_string(), &login, &mut summary).await.unwrap();
        assert_eq!(summary.sent, 1);
        answering.await.unwrap();
        let stored = first_in_tech(&far).await;
        let text = String::from_utf8_lossy(&stored);
        assert!(text.contains("V 000 ") && text.contains("V 059 "), "all of it: {text}");
    }

    /// `b1_over_telnet`: B1 over telnet with 0xFF doubled, as to LinFBB's
    /// telnet port. The far end here is ferrite answering such a partner
    /// (as the session does when it logs in). The bulletin is long and
    /// varied enough that its compressed form holds 0xFF bytes, and CRs.
    #[tokio::test(flavor = "multi_thread")]
    async fn b1_over_telnet_fbbs_way() {
        use ferrite_mailbox::Terminal;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let far = std::sync::Arc::new(forwarder("Q4GHI", &[("Q1ABC", "telnet 192.0.2.1:23")]));
        let far2 = far.clone();
        let partner = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut t = super::TelnetTerminal::new(s, "far");
            t.write_text("Callsign : ").await.unwrap();
            t.read_line().await.unwrap();
            t.write_text("Password : ").await.unwrap();
            t.read_line().await.unwrap();
            assert!(t.allow_binary());
            t.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours_for(true))).await.unwrap();
            let their_sid = t.read_line().await.unwrap().unwrap();
            let sid = super::Sid::parse(&their_sid).unwrap();
            let summary = far2.answer(&mut t, "Q1ABC", &sid).await.unwrap();
            (their_sid, summary)
        });
        let near = forwarder("Q1ABC", &[("Q4GHI", &format!("telnet {addr}"))]);
        let body: &'static [u8] = Box::leak(varied_text().into_boxed_slice());
        post_tech(&near, body).await;
        let mut p = near.routes.get().partner[0].clone();
        p.b1_over_telnet = true;
        let login =
            ferrite_config::ForwardLogin { login: "Q1ABC".into(), password: Some("pw".into()) };
        // From the loopback address given as [forward] source.
        let stream = super::open(&addr.to_string(), Some([127, 0, 0, 1].into())).await.unwrap();
        let mut summary = ferrite_fwd::Summary::default();
        super::call(&near, &p, stream, &addr.to_string(), &login, &mut summary).await.unwrap();
        let (their_sid, far_summary) = partner.await.unwrap();
        assert!(super::Sid::parse(&their_sid).unwrap().b1(), "B1 offered: {their_sid}");
        assert_eq!((summary.sent, far_summary.received), (1, 1));
        let stored = first_in_tech(&far).await;
        let text = String::from_utf8_lossy(&stored);
        assert!(text.contains("V 000 ") && text.contains("V 059 "), "all of it: {text}");
        let compressed = ferrite_fwd::fbb::encode_message("A test bulletin", body);
        assert!(compressed.contains(&0xFF) && compressed.contains(&b'\r'), "a real test");
    }

    /// 60 lines of hex, different on each line: compresses poorly.
    fn varied_text() -> Vec<u8> {
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut out = Vec::new();
        for i in 0..60 {
            let mut line = format!("V {i:03} ");
            for _ in 0..8 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                line += &format!("{x:016x}");
            }
            out.extend_from_slice(line.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out
    }

    /// The login LinFBB 7.04 asks for over telnet, byte for byte as seen:
    /// `Callsign : ` and `Password : `, a space before each colon.
    #[tokio::test]
    async fn logs_in_to_fbb_over_telnet() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fbb = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"\xff\xfc\x01Q4GHI test BBS (LinFBB).\r\nCallsign : ").await.unwrap();
            let mut call = String::new();
            r.read_line(&mut call).await.unwrap();
            w.write_all(b"Password : ").await.unwrap();
            let mut pw = String::new();
            r.read_line(&mut pw).await.unwrap();
            (call, pw)
        });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut t = super::TelnetTerminal::new(stream, "test");
        let login = ferrite_config::ForwardLogin {
            login: "Q1ABC".into(),
            password: Some("FWDFROMFERRI".into()),
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), super::log_in(&mut t, &login))
            .await
            .expect("answers FBB's prompts")
            .unwrap();
        let (call, pw) = fbb.await.unwrap();
        assert_eq!((call.trim(), pw.trim()), ("Q1ABC", "FWDFROMFERRI"));
    }

    /// LinBPQ 6.0.26.1's telnet port, byte for byte as seen: it offers to
    /// echo, asks `user:` then `password:`, and lands at its node prompt
    /// unless the account names the BBS; `after_login` then reaches the
    /// mailbox, as on its FBB port.
    #[tokio::test(flavor = "multi_thread")]
    async fn logs_in_to_linbpq_over_telnet() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn line(r: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> String {
            let mut v = Vec::new();
            r.read_until(b'\n', &mut v).await.unwrap();
            // Telnet answers to the option offers may come first (IAC, a
            // verb, then options 3 and 1, all outside printable ASCII).
            let v: Vec<u8> = v.into_iter().filter(|b| (0x20..0x7f).contains(b)).collect();
            String::from_utf8_lossy(&v).trim().to_string()
        }
        let bpq = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"\xff\xfb\x03\xff\xfb\x01user:").await.unwrap();
            let user = line(&mut r).await;
            w.write_all(b"password:").await.unwrap();
            let pw = line(&mut r).await;
            w.write_all(b"Q3DEF-7 QDEF test node\r\n").await.unwrap();
            let after = line(&mut r).await;
            // Then the mailbox, with its SID; our SID answers it.
            w.write_all(b"[BPQ-6.0.26.1-IHJM$]\r\nde Q3DEF>\r\n").await.unwrap();
            let sid = line(&mut r).await;
            (user, pw, after, sid)
        });
        let near = forwarder("Q1ABC", &[("Q3DEF", &format!("telnet {addr}"))]);
        let mut p = near.routes.get().partner[0].clone();
        p.after_login = vec!["BBS".into()];
        let login =
            ferrite_config::ForwardLogin { login: "q1abc".into(), password: Some("pw".into()) };
        let addr = addr.to_string();
        let stream = super::open(&addr, None).await.unwrap();
        // The fake hangs up after our SID; only the login matters here.
        let mut summary = ferrite_fwd::Summary::default();
        let call = super::call(&near, &p, stream, &addr, &login, &mut summary);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), call).await;
        let (user, pw, after, sid) = tokio::time::timeout(std::time::Duration::from_secs(1), bpq)
            .await
            .expect("answers LinBPQ's prompts")
            .unwrap();
        assert_eq!((user.as_str(), pw.as_str(), after.as_str()), ("q1abc", "pw", "BBS"));
        assert!(sid.starts_with("[FERRITE-"), "then our SID: {sid}");
    }

    /// The login JNOS 2.0r-rc asks for over telnet, byte for byte as seen:
    /// the password prompt carries a challenge in brackets, then offers to
    /// echo. The plain password goes after the whole prompt.
    #[tokio::test]
    async fn logs_in_to_jnos_over_telnet() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let jnos = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"\r\nJNOS (q2xyz.example.org)\r\n\r\nlogin: ").await.unwrap();
            let mut call = String::new();
            r.read_line(&mut call).await.unwrap();
            w.write_all(b"Password [6b2aaf5b] : \xff\xfb\x01").await.unwrap();
            let mut pw = Vec::new();
            r.read_until(b'\n', &mut pw).await.unwrap();
            // Telnet answers to the echo offer may come first.
            let pw: Vec<u8> = pw.into_iter().filter(|b| *b < 0xf0).collect();
            (call, String::from_utf8_lossy(&pw).into_owned())
        });
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut t = super::TelnetTerminal::new(stream, "test");
        let login = ferrite_config::ForwardLogin {
            login: "Q1ABC".into(),
            password: Some("fwd-to-jnos".into()),
        };
        super::log_in(&mut t, &login).await.unwrap();
        let (call, pw) = jnos.await.unwrap();
        assert_eq!(call.trim(), "Q1ABC");
        assert_eq!(pw.trim_matches(|c: char| c.is_control() || c == ' '), "fwd-to-jnos");
    }

    fn at(day: i8, h: i8, m: i8) -> jiff::ZonedDateTime {
        jiff::civil::date(2026, 12, day)
            .at(h, m, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
    }

    fn cfg(at: &str, days: u64) -> ferrite_config::Expire {
        ferrite_config::Expire { bulletin_days: days, at: at.into(), purge_after_days: 0 }
    }

    /// F131: once per UTC day at or after `at`, from the settings as they
    /// are at each check.
    #[test]
    fn expiry_runs_once_a_day_from_current_settings() {
        let d21 = Some(jiff::civil::date(2026, 12, 21));
        let d20 = Some(jiff::civil::date(2026, 12, 20));
        let cases = [
            // Not yet, then at the time, then not again that day.
            ("before 02:15", cfg("02:15", 30), at(21, 2, 14), d20, false),
            ("at 02:15", cfg("02:15", 30), at(21, 2, 15), d20, true),
            ("ran today", cfg("02:15", 30), at(21, 9, 0), d21, false),
            // A reload moving the time later than now waits for it.
            ("moved to 22:00, at 02:15", cfg("22:00", 7), at(21, 2, 15), d20, false),
            ("moved to 22:00, at 22:00", cfg("22:00", 7), at(21, 22, 0), d20, true),
            // Moved earlier, past now, on a day that hasn't run: at once.
            ("moved to 01:00, at 02:00", cfg("01:00", 30), at(21, 2, 0), d20, true),
            // Off while asleep: nothing; back on after the time: runs.
            ("turned off", cfg("02:15", 0), at(21, 3, 0), d20, false),
            ("turned on again", cfg("02:15", 30), at(21, 3, 0), d20, true),
            // Midnight starts a new day.
            ("just before midnight, ran", cfg("23:59", 30), at(21, 23, 59), d21, false),
            ("new day, before the time", cfg("23:59", 30), at(22, 0, 0), d21, false),
            ("new day, at the time", cfg("23:59", 30), at(22, 23, 59), d21, true),
            // Downtime: a day that never ran catches up once; a clock set
            // back to a day that ran doesn't run it again.
            ("first start, after the time", cfg("02:15", 30), at(21, 12, 0), None, true),
            ("clock set back a day", cfg("02:15", 30), at(20, 12, 0), d21, false),
        ];
        for (name, c, now, last, want) in cases {
            assert_eq!(expiry_due(&c, &now, last), want, "{name}");
        }
    }
}
