//! `ferrite-bbs check MODE`: one line and an exit code in the Nagios plugin
//! convention (0 OK, 1 WARNING, 2 CRITICAL, 3 UNKNOWN), from the running
//! daemon's status report, for NRPE and the like. Each mode is a function of
//! the report and the time, so it's tested without a daemon.

use std::fmt::Write as _;

use crate::registry::{ListenerState, StatusReport};

/// What a check found, in the plugin convention's order of severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Code {
    Ok = 0,
    Warning = 1,
    Critical = 2,
    Unknown = 3,
}

impl Code {
    fn word(self) -> &'static str {
        match self {
            Code::Ok => "OK",
            Code::Warning => "WARNING",
            Code::Critical => "CRITICAL",
            Code::Unknown => "UNKNOWN",
        }
    }
}

/// The modes, with what each watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// Every listener up, the store and every background worker running.
    Ready,
    /// Mail waiting for a partner, or as internet mail, by how long the
    /// oldest has waited.
    Partners,
    /// Mail held for the sysop to decide (held by a rule, or for a reason
    /// this version doesn't know), by how long the earliest has waited.
    Held,
    /// Each AXIP link's neighbor, by how long since it was last heard.
    Links,
    /// The convers host link, by how long it has been down.
    Convers,
    /// The APRS-IS connection, by how long it has been down.
    Aprs,
    /// Errors logged recently; those that lose track of a delivery, critical.
    Events,
    /// The store worker: a job running long, or its queue filling.
    Store,
    /// A configuration change that waits for a restart.
    Restart,
}

/// Thresholds. Minutes, except for `store` (milliseconds of one job
/// running), each mode with its own defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub warn: Option<u64>,
    pub crit: Option<u64>,
    /// `events`: how far back an error counts.
    pub window: Option<u64>,
}

/// Events that mean a delivery's outcome or a message may be lost: someone
/// must look, whatever their level.
pub const CRITICAL_EVENTS: &[&str] = &[
    "forwarding.delivered_not_recorded",
    "forwarding.received_message_not_stored",
    "smtp.delivered_not_recorded",
    "smtp.outcome_not_recorded",
    "store.job_panicked",
];

/// One check's result: the code, the line, and performance data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub code: Code,
    pub text: String,
    pub perf: Vec<String>,
}

impl Outcome {
    fn new(code: Code, text: impl Into<String>) -> Self {
        Self { code, text: text.into(), perf: Vec::new() }
    }

    /// The plugin's output line: `FERRITE MODE CODE - text | perf`.
    pub fn line(&self, mode: Mode) -> String {
        let name = format!("{mode:?}").to_ascii_uppercase();
        let mut l = format!("FERRITE {name} {} - {}", self.code.word(), self.text);
        if !self.perf.is_empty() {
            let _ = write!(l, " | {}", self.perf.join(" "));
        }
        l
    }
}

/// The status couldn't be read: the daemon isn't answering (critical), or
/// this user may not ask it (unknown: the check itself is broken).
pub fn unreachable(error: &anyhow::Error) -> Outcome {
    let denied = error.chain().any(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    });
    if denied {
        Outcome::new(Code::Unknown, format!("can't ask the daemon: {error:#}"))
    } else {
        Outcome::new(Code::Critical, format!("the daemon isn't answering: {error:#}"))
    }
}

pub fn evaluate(mode: Mode, r: &StatusReport, now: jiff::Timestamp, limits: Limits) -> Outcome {
    match mode {
        Mode::Ready => ready(r),
        Mode::Partners => partners(r, now, limits.warn.unwrap_or(120), limits.crit.unwrap_or(360)),
        Mode::Held => held(r, now, limits.warn.unwrap_or(1440), limits.crit.unwrap_or(4320)),
        Mode::Links => links(r, now, limits.warn.unwrap_or(60), limits.crit.unwrap_or(180)),
        Mode::Convers => convers(r, now, limits.warn.unwrap_or(15), limits.crit.unwrap_or(60)),
        Mode::Aprs => aprs(r, now, limits.warn.unwrap_or(15), limits.crit.unwrap_or(60)),
        Mode::Events => events(r, now, limits.window.unwrap_or(30)),
        Mode::Store => store(r, limits.warn.unwrap_or(5_000), limits.crit.unwrap_or(30_000)),
        Mode::Restart => restart(r),
    }
}

/// Seconds from `then` to `now`, never negative.
fn age(now: jiff::Timestamp, then: jiff::Timestamp) -> u64 {
    (now.as_second() - then.as_second()).max(0) as u64
}

/// A span in a few words: `45s`, `12m`, `3h 5m`, `2d 4h`.
fn span(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, _) => format!("{m}m"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// The code for an age in seconds against limits in minutes.
fn by_age(secs: u64, warn: u64, crit: u64) -> Code {
    if secs >= crit * 60 {
        Code::Critical
    } else if secs >= warn * 60 {
        Code::Warning
    } else {
        Code::Ok
    }
}

/// A perfdata label, quoted as the convention allows any text.
fn label(s: &str) -> String {
    format!("'{}'", s.replace('\'', ""))
}

fn ready(r: &StatusReport) -> Outcome {
    let mut wrong = Vec::new();
    for w in &r.stopped_workers {
        wrong.push(format!("{} {} at {}", w.name, w.how, w.at));
    }
    for l in &r.listeners {
        match &l.state {
            ListenerState::Listening => {}
            ListenerState::Failed { error } => {
                wrong.push(format!("{} {} failed: {error}", l.name, l.address))
            }
            other => wrong.push(format!("{} {} {other:?}", l.name, l.address).to_lowercase()),
        }
    }
    let listening = r.listeners.iter().filter(|l| l.state == ListenerState::Listening).count();
    let mut o = if r.ready {
        Outcome::new(
            Code::Ok,
            format!("ready, up {}, {listening} listeners", span(r.uptime_seconds)),
        )
    } else if wrong.is_empty() {
        Outcome::new(Code::Critical, "not ready (starting, or the store isn't running)")
    } else {
        Outcome::new(Code::Critical, format!("not ready: {}", wrong.join("; ")))
    };
    o.perf.push(format!("listeners={listening}"));
    o.perf.push(format!("uptime={}s", r.uptime_seconds));
    o
}

fn partners(r: &StatusReport, now: jiff::Timestamp, warn: u64, crit: u64) -> Outcome {
    let mut code = Code::Ok;
    let mut parts = Vec::new();
    let mut perf = Vec::new();
    // Internet mail waits in its own queue, judged the same way.
    let smtp = r.smtp_queue.as_ref().map(|q| crate::registry::PartnerInfo {
        call: "SMTP".into(),
        queued: q.queued,
        waiting_since: q.waiting_since,
        ..Default::default()
    });
    for p in r.partners.iter().chain(smtp.iter()) {
        perf.push(format!("{}={}", label(&format!("{}_queued", p.call)), p.queued));
        if p.queued == 0 {
            continue;
        }
        let waited = p.waiting_since.map(|t| age(now, t));
        let c = waited.map_or(Code::Ok, |w| by_age(w, warn, crit));
        code = code.max(c);
        let mut s = format!("{} {} queued", p.call, p.queued);
        if let Some(w) = waited {
            let _ = write!(s, ", oldest waiting {}", span(w));
        }
        if let Some(res) = p.last_result.as_deref().filter(|r| r.starts_with("failed")) {
            let _ = write!(s, ", last session {res}");
            if p.failures_in_a_row > 1 {
                let _ = write!(s, " ({} failed in a row)", p.failures_in_a_row);
            }
        }
        parts.push(s);
        if let Some(w) = waited {
            perf.push(format!("{}={w}s", label(&format!("{}_waiting", p.call))));
        }
    }
    if let Some(e) = &r.partners_error {
        code = code.max(Code::Warning);
        parts.push(format!("queue counts can't be read: {e}"));
    }
    let text = match (r.partners.is_empty() && smtp.is_none(), parts.is_empty()) {
        (true, _) => "no forwarding partners".to_string(),
        (false, true) if smtp.is_some() => {
            format!("nothing waiting for {} partner(s) or as internet mail", r.partners.len())
        }
        (false, true) => format!("nothing waiting for {} partner(s)", r.partners.len()),
        (false, false) => parts.join("; "),
    };
    Outcome { code, text, perf }
}

/// Holds that wait for the sysop: a rule's, or one this version doesn't
/// know. Old bulletins held for age (an import brings many), loops, and the
/// sysop's own holds are counted but never alarm.
const DECIDE: &[&str] = &["rule", "other"];

fn held(r: &StatusReport, now: jiff::Timestamp, warn: u64, crit: u64) -> Outcome {
    let waiting: Vec<_> = r.held.iter().filter(|h| DECIDE.contains(&h.reason.as_str())).collect();
    let count: i64 = waiting.iter().map(|h| h.count).sum();
    let oldest = waiting.iter().filter_map(|h| h.oldest).min();
    let perf = r.held.iter().map(|h| format!("{}={}", label(&h.reason), h.count)).collect();
    let others: Vec<String> = r
        .held
        .iter()
        .filter(|h| !DECIDE.contains(&h.reason.as_str()))
        .map(|h| format!("{} {}", h.reason, h.count))
        .collect();
    let also = if others.is_empty() {
        String::new()
    } else {
        format!(" (also held: {})", others.join(", "))
    };
    if count == 0 {
        return Outcome { code: Code::Ok, text: format!("nothing held for the sysop{also}"), perf };
    }
    let (code, waited) = match oldest {
        Some(t) => {
            (by_age(age(now, t), warn, crit), format!(", the earliest {} ago", span(age(now, t))))
        }
        None => (Code::Ok, String::new()),
    };
    Outcome { code, text: format!("{count} held for the sysop{waited}{also}"), perf }
}

fn links(r: &StatusReport, now: jiff::Timestamp, warn: u64, crit: u64) -> Outcome {
    if r.links.is_empty() {
        return Outcome::new(Code::Ok, "no AXIP links");
    }
    let mut code = Code::Ok;
    let mut parts = Vec::new();
    let mut perf = Vec::new();
    for l in &r.links {
        // Never heard: counted from the start, so a link that's never come
        // up alarms once the start is long enough ago.
        let (secs, heard) = match l.last_heard {
            Some(t) => (age(now, t), true),
            None => (r.uptime_seconds, false),
        };
        code = code.max(by_age(secs, warn, crit));
        parts.push(if heard {
            format!("{} heard {} ago", l.neighbor, span(secs))
        } else {
            format!("{} not heard since the start, {} ago", l.neighbor, span(secs))
        });
        perf.push(format!("{}={secs}s", label(&format!("{}_heard", l.neighbor))));
    }
    Outcome { code, text: parts.join("; "), perf }
}

fn convers(r: &StatusReport, now: jiff::Timestamp, warn: u64, crit: u64) -> Outcome {
    let Some(c) = &r.convers else {
        return Outcome::new(Code::Ok, "no convers link configured (or the station is isolated)");
    };
    if c.up {
        let peer = c.peer.as_deref().map(|p| format!(" ({p})")).unwrap_or_default();
        let mut o = Outcome::new(
            Code::Ok,
            format!("up to {}{peer}, {} remote users", c.target, c.remote_users),
        );
        o.perf.push(format!("remote_users={}", c.remote_users));
        return o;
    }
    let secs = c.since.map_or(r.uptime_seconds, |t| age(now, t));
    let why = c.reason.as_deref().unwrap_or("not connected yet");
    Outcome::new(
        by_age(secs, warn, crit),
        format!("down to {} for {}: {why}", c.target, span(secs)),
    )
}

fn aprs(r: &StatusReport, now: jiff::Timestamp, warn: u64, crit: u64) -> Outcome {
    let Some(a) = &r.aprs else {
        return Outcome::new(Code::Ok, "no APRS-IS server configured (or the station is isolated)");
    };
    if a.connected {
        let heard =
            a.last_heard.map(|t| format!(", heard {} ago", span(age(now, t)))).unwrap_or_default();
        let verified = if a.verified { "verified" } else { "not verified (no beacons)" };
        return Outcome::new(Code::Ok, format!("connected to {}, {verified}{heard}", a.server));
    }
    let secs = a.since.map_or(r.uptime_seconds, |t| age(now, t));
    let why = a.error.as_deref().unwrap_or("not connected yet");
    Outcome::new(
        by_age(secs, warn, crit),
        format!("down to {} for {}: {why}", a.server, span(secs)),
    )
}

fn events(r: &StatusReport, now: jiff::Timestamp, window: u64) -> Outcome {
    let recent: Vec<_> = r.events.iter().filter(|e| age(now, e.last_at) < window * 60).collect();
    let critical: Vec<_> =
        recent.iter().filter(|e| CRITICAL_EVENTS.contains(&e.event.as_str())).collect();
    // Errors besides the critical ones, so neither hides the other.
    let errors: Vec<_> = recent
        .iter()
        .filter(|e| e.level == "error" && !CRITICAL_EVENTS.contains(&e.event.as_str()))
        .collect();
    let total = |level: &str| -> u64 {
        r.events.iter().filter(|e| e.level == level).map(|e| e.count).sum()
    };
    let list = |v: &[&&crate::registry::EventInfo]| {
        v.iter().map(|e| format!("{} x{}", e.event, e.count)).collect::<Vec<_>>().join(", ")
    };
    let mut o = if !critical.is_empty() {
        let also =
            if errors.is_empty() { String::new() } else { format!("; errors: {}", list(&errors)) };
        Outcome::new(
            Code::Critical,
            format!("in the last {window}m: {} (see the journal){also}", list(&critical)),
        )
    } else if !errors.is_empty() {
        Outcome::new(Code::Warning, format!("errors in the last {window}m: {}", list(&errors)))
    } else {
        Outcome::new(Code::Ok, format!("no errors in the last {window}m"))
    };
    o.perf.push(format!("errors={}c", total("error")));
    o.perf.push(format!("warnings={}c", total("warn")));
    o
}

fn store(r: &StatusReport, warn_ms: u64, crit_ms: u64) -> Outcome {
    let Some(q) = &r.store else {
        return Outcome::new(Code::Critical, "no store worker");
    };
    let running = q.running_ms.unwrap_or(0);
    let fill = (q.queued * 100).checked_div(q.capacity).unwrap_or(0);
    let code = if running >= crit_ms || fill >= 90 {
        Code::Critical
    } else if running >= warn_ms || fill >= 50 {
        Code::Warning
    } else {
        Code::Ok
    };
    let mut text = format!("{} of {} queued", q.queued, q.capacity);
    if q.running_ms.is_some() {
        let _ = write!(text, ", a job running for {running} ms");
    }
    let mut o = Outcome::new(code, text);
    o.perf.push(format!("queued={};;;0;{}", q.queued, q.capacity));
    o.perf.push(format!("running={running}ms;{warn_ms};{crit_ms}"));
    o.perf.push(format!("refused={}c", q.refused));
    o
}

fn restart(r: &StatusReport) -> Outcome {
    if r.pending_restart.is_empty() {
        Outcome::new(Code::Ok, "the configuration in effect is the files'")
    } else {
        Outcome::new(
            Code::Warning,
            format!("changed, waiting for a restart: {}", r.pending_restart.join(", ")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::*;

    fn now() -> jiff::Timestamp {
        "2026-12-27T12:00:00Z".parse().unwrap()
    }

    fn ago(secs: i64) -> jiff::Timestamp {
        jiff::Timestamp::from_second(now().as_second() - secs).unwrap()
    }

    fn report() -> StatusReport {
        serde_json::from_value(serde_json::json!({
            "version": "0.1.0", "pid": 1, "started_at": "2026-12-27T00:00:00Z",
            "uptime_seconds": 43_200, "config_path": "/etc/ferrite-bbs/ferrite.toml",
            "config": {}, "ready": true,
        }))
        .unwrap()
    }

    fn run(mode: Mode, r: &StatusReport) -> Outcome {
        evaluate(mode, r, now(), Limits::default())
    }

    #[test]
    fn ready_names_what_isnt() {
        let mut r = report();
        r.listeners.push(ListenerInfo {
            name: "telnet".into(),
            transport: "tcp".into(),
            address: "192.0.2.130:23".into(),
            state: ListenerState::Listening,
        });
        let o = run(Mode::Ready, &r);
        assert_eq!(o.code, Code::Ok);
        assert_eq!(
            o.line(Mode::Ready),
            "FERRITE READY OK - ready, up 12h 0m, 1 listeners | listeners=1 uptime=43200s"
        );
        r.ready = false;
        r.listeners[0].state = ListenerState::Failed { error: "in use".into() };
        r.stopped_workers.push(StoppedWorker {
            name: "expiry".into(),
            how: "panicked".into(),
            at: ago(60),
        });
        let o = run(Mode::Ready, &r);
        assert_eq!(o.code, Code::Critical);
        assert!(
            o.text.contains("expiry panicked")
                && o.text.contains("telnet 192.0.2.130:23 failed: in use"),
            "{}",
            o.text
        );
    }

    /// Mail waiting is judged by how long the oldest has waited, not by the
    /// last session: a quiet partner with nothing queued is fine.
    #[test]
    fn partners_by_the_oldest_waiting() {
        let mut r = report();
        r.partners.push(PartnerInfo {
            call: "Q2XYZ".into(),
            last_session: Some(ago(86_400)),
            ..Default::default()
        });
        assert_eq!(run(Mode::Partners, &r).code, Code::Ok, "nothing queued, a day since a call");
        r.partners[0].queued = 3;
        r.partners[0].waiting_since = Some(ago(30 * 60));
        assert_eq!(run(Mode::Partners, &r).code, Code::Ok);
        r.partners[0].waiting_since = Some(ago(3 * 3600));
        r.partners[0].last_result = Some("failed: no route".into());
        let o = run(Mode::Partners, &r);
        assert_eq!(o.code, Code::Warning);
        assert!(
            o.text.contains("Q2XYZ 3 queued, oldest waiting 3h 0m, last session failed: no route"),
            "{}",
            o.text
        );
        assert!(o.perf.contains(&"'Q2XYZ_waiting'=10800s".to_string()), "{:?}", o.perf);
        // A failure that's one of several says how many, as status does.
        r.partners[0].failures_in_a_row = 3;
        let o = run(Mode::Partners, &r);
        assert!(o.text.contains("last session failed: no route (3 failed in a row)"), "{}", o.text);
        assert_eq!(o.code, Code::Warning, "judged by the wait still");
        r.partners[0].failures_in_a_row = 1;
        assert!(!run(Mode::Partners, &r).text.contains("in a row"));
        r.partners[0].waiting_since = Some(ago(7 * 3600));
        assert_eq!(run(Mode::Partners, &r).code, Code::Critical);
        let tight = Limits { warn: Some(10), crit: Some(20), window: None };
        r.partners[0].waiting_since = Some(ago(15 * 60));
        assert_eq!(evaluate(Mode::Partners, &r, now(), tight).code, Code::Warning);
    }

    #[test]
    fn internet_mail_waits_like_a_partner() {
        let mut r = report();
        r.smtp_queue = Some(QueueInfo { queued: 0, waiting_since: None });
        assert_eq!(
            run(Mode::Partners, &r).text,
            "nothing waiting for 0 partner(s) or as internet mail"
        );
        r.smtp_queue = Some(QueueInfo { queued: 2, waiting_since: Some(ago(4 * 3600)) });
        let o = run(Mode::Partners, &r);
        assert_eq!(o.code, Code::Warning);
        assert!(o.text.starts_with("SMTP 2 queued, oldest waiting 4h 0m"), "{}", o.text);
    }

    /// Held mail alarms only when it waits for a decision: an import's
    /// thousand old bulletins held for age never do.
    #[test]
    fn held_for_the_sysop() {
        let mut r = report();
        assert_eq!(run(Mode::Held, &r).text, "nothing held for the sysop");
        let held = |reason: &str, count, secs| HeldInfo {
            reason: reason.into(),
            count,
            oldest: Some(ago(secs)),
        };
        r.held.push(held("age", 948, 400 * 86_400));
        r.held.push(held("loop", 2, 3 * 86_400));
        let o = run(Mode::Held, &r);
        assert_eq!(o.code, Code::Ok);
        assert_eq!(o.text, "nothing held for the sysop (also held: age 948, loop 2)");
        r.held.push(held("rule", 1, 3600));
        let o = run(Mode::Held, &r);
        assert_eq!(o.code, Code::Ok, "an hour: not yet");
        assert!(o.text.starts_with("1 held for the sysop, the earliest 1h 0m ago"), "{}", o.text);
        r.held[2] = held("rule", 1, 2 * 86_400);
        assert_eq!(run(Mode::Held, &r).code, Code::Warning);
        r.held.push(held("other", 1, 4 * 86_400));
        let o = run(Mode::Held, &r);
        assert_eq!(o.code, Code::Critical);
        assert!(o.text.starts_with("2 held for the sysop, the earliest 4d 0h ago"), "{}", o.text);
        assert!(o.perf.contains(&"'age'=948".to_string()), "{:?}", o.perf);
    }

    #[test]
    fn links_by_when_last_heard() {
        let mut r = report();
        assert_eq!(run(Mode::Links, &r).code, Code::Ok, "none configured");
        r.links.push(LinkInfo {
            port: "AXIP".into(),
            neighbor: "Q2XYZ-7".into(),
            state: "disconnected".into(),
            last_heard: Some(ago(10 * 60)),
            ..Default::default()
        });
        let o = run(Mode::Links, &r);
        assert_eq!((o.code, o.text.as_str()), (Code::Ok, "Q2XYZ-7 heard 10m ago"), "idle is fine");
        r.links[0].last_heard = Some(ago(2 * 3600));
        assert_eq!(run(Mode::Links, &r).code, Code::Warning);
        r.links[0].last_heard = None;
        let o = run(Mode::Links, &r);
        assert_eq!(o.code, Code::Critical, "never heard, twelve hours up");
        assert!(o.text.contains("not heard since the start"), "{}", o.text);
        r.uptime_seconds = 120;
        assert_eq!(run(Mode::Links, &r).code, Code::Ok, "just started");
    }

    #[test]
    fn convers_and_aprs_by_how_long_down() {
        let mut r = report();
        assert_eq!(run(Mode::Convers, &r).code, Code::Ok, "not configured");
        assert_eq!(run(Mode::Aprs, &r).code, Code::Ok, "not configured");
        r.convers = Some(ConversInfo {
            target: "192.0.2.2:3600".into(),
            up: true,
            since: Some(ago(3600)),
            peer: Some("hub_x".into()),
            remote_users: 4,
            ..Default::default()
        });
        assert_eq!(run(Mode::Convers, &r).text, "up to 192.0.2.2:3600 (hub_x), 4 remote users");
        r.convers = Some(ConversInfo {
            target: "192.0.2.2:3600".into(),
            since: Some(ago(20 * 60)),
            reason: Some("connect timed out".into()),
            ..Default::default()
        });
        let o = run(Mode::Convers, &r);
        assert_eq!(o.code, Code::Warning);
        assert_eq!(o.text, "down to 192.0.2.2:3600 for 20m: connect timed out");

        r.aprs = Some(AprsInfo {
            server: "192.0.2.3:14580".into(),
            connected: true,
            verified: true,
            since: Some(ago(600)),
            last_heard: Some(ago(5)),
            ..Default::default()
        });
        assert_eq!(
            run(Mode::Aprs, &r).text,
            "connected to 192.0.2.3:14580, verified, heard 5s ago"
        );
        r.aprs = Some(AprsInfo {
            server: "192.0.2.3:14580".into(),
            since: Some(ago(2 * 3600)),
            error: Some("connect timed out".into()),
            ..Default::default()
        });
        assert_eq!(run(Mode::Aprs, &r).code, Code::Critical);
    }

    #[test]
    fn events_in_the_window() {
        let mut r = report();
        let event = |event: &str, level: &str, secs| EventInfo {
            event: event.into(),
            level: level.into(),
            count: 2,
            last_at: ago(secs),
        };
        r.events.push(event("aprs_is.connection_failed", "warn", 60));
        r.events.push(event("daemon.listener_failed_to_start", "error", 3 * 3600));
        let o = run(Mode::Events, &r);
        assert_eq!(o.code, Code::Ok, "a warning, and an old error: {}", o.text);
        assert_eq!(o.perf, ["errors=2c", "warnings=2c"]);
        r.events.push(event("expiry.purge_failed", "error", 60));
        let o = run(Mode::Events, &r);
        assert_eq!(o.code, Code::Warning);
        assert_eq!(o.text, "errors in the last 30m: expiry.purge_failed x2");
        r.events.push(event("forwarding.delivered_not_recorded", "error", 600));
        assert_eq!(run(Mode::Events, &r).code, Code::Critical);
        let wide = Limits { window: Some(240), ..Default::default() };
        assert!(
            evaluate(Mode::Events, &r, now(), wide)
                .text
                .contains("daemon.listener_failed_to_start")
        );
    }

    #[test]
    fn store_and_restart() {
        let mut r = report();
        assert_eq!(run(Mode::Store, &r).code, Code::Critical, "no store");
        r.store = Some(StoreQueue { capacity: 256, queued: 3, ..Default::default() });
        assert_eq!(run(Mode::Store, &r).code, Code::Ok);
        r.store = Some(StoreQueue {
            capacity: 256,
            queued: 3,
            running_ms: Some(8_000),
            ..Default::default()
        });
        assert_eq!(run(Mode::Store, &r).code, Code::Warning);
        r.store = Some(StoreQueue { capacity: 256, queued: 240, ..Default::default() });
        assert_eq!(run(Mode::Store, &r).code, Code::Critical, "nearly full");

        assert_eq!(run(Mode::Restart, &r).code, Code::Ok);
        r.pending_restart.push("telnet".into());
        assert_eq!(run(Mode::Restart, &r).code, Code::Warning);
    }

    #[test]
    fn an_unreachable_daemon() {
        let gone = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context("connecting to /run/ferrite-bbs/admin.sock");
        assert_eq!(unreachable(&gone).code, Code::Critical);
        let denied =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(unreachable(&denied).code, Code::Unknown);
    }
}
