//! The sysop's view of the station: an overview (health, today's numbers,
//! traffic, partners, what went wrong), the partners and each one's
//! history, and every forwarding session.

use std::fmt::Write as _;

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use ferrite_store::{
    Buckets, Direction, Outcome, PartnerHistory, PartnerTotals, SessionFilter, SessionRecord,
};
use serde::Deserialize;

use crate::charts::{self, Mark, TimeChart};
use crate::insights::Snapshot;
use crate::sampled;
use crate::traffic::{self, Range};
use crate::ui::{self, Nav, Page};
use crate::{Login, Web, esc, seg};

#[derive(Deserialize, Default)]
pub(crate) struct ViewQuery {
    #[serde(default)]
    range: Option<String>,
    /// A partner just asked to be called, for the notice.
    #[serde(default)]
    called: Option<String>,
    #[serde(default)]
    page: Option<usize>,
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// The partners the rules name, in their order, which their colors follow.
fn partners(web: &Web) -> Vec<String> {
    web.mailbox.routes.get().partner.iter().map(|p| p.call.to_ascii_uppercase()).collect()
}

fn snapshot(web: &Web) -> Snapshot {
    web.insights.as_ref().map(|i| i.snapshot()).unwrap_or_default()
}

async fn sysop(web: &Web, headers: &HeaderMap) -> Result<Login, Response> {
    web.session(headers).await.filter(|m| m.sysop).ok_or_else(|| Redirect::to("/").into_response())
}

/// A duration in milliseconds, in words: `840 ms`, `12.4 s`, `3 min 5 s`.
pub(crate) fn duration(ms: i64) -> String {
    match ms {
        i64::MIN..1000 => format!("{} ms", ms.max(0)),
        1000..60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        _ => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

/// The notice after Call now.
fn called_notice(called: Option<&str>, partners: &[String]) -> String {
    match called.and_then(|c| partners.iter().find(|p| p.eq_ignore_ascii_case(c))) {
        Some(p) => format!("<p class=\"notice\">Calling {} now.</p>", esc(p)),
        None => String::new(),
    }
}

/// A partner's Call now button.
fn call_button(call: &str, back: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/sysop/partners/{}/call\"><input type=\"hidden\" name=\"back\" value=\"{}\">\
         <button>Call now</button></form>",
        seg(&call.to_ascii_lowercase()),
        esc(back)
    )
}

/// The latest sessions as an outcome strip, oldest first.
fn strip(sessions: &[SessionRecord]) -> String {
    let marks: Vec<(Mark, String)> = sessions
        .iter()
        .rev()
        .map(|s| {
            let mark = match s.outcome {
                Outcome::Ok => Mark::Ok,
                Outcome::Failed => Mark::Failed,
                Outcome::Interrupted => Mark::Interrupted,
                Outcome::Running => Mark::Running,
            };
            (
                mark,
                format!("{} {}: {}", ui::utc(s.started_at), s.direction.as_str(), outcome_words(s)),
            )
        })
        .collect();
    charts::strip(&marks)
}

fn outcome_words(s: &SessionRecord) -> String {
    match s.outcome {
        Outcome::Ok => format!("ok, sent {}, received {}", s.counts.sent, s.counts.received),
        Outcome::Failed => format!("failed: {}", s.error.as_deref().unwrap_or("unknown")),
        Outcome::Interrupted => "interrupted by a stop".into(),
        Outcome::Running => "under way".into(),
    }
}

/// Sessions as a table, newest first.
fn sessions_table(sessions: &[SessionRecord], show_partner: bool, now: i64) -> String {
    if sessions.is_empty() {
        return "<div class=\"card\"><p class=\"empty\">No sessions.</p></div>".into();
    }
    let mut t = format!(
        "<div class=\"card flush\"><div class=\"table-wrap\"><table><thead><tr><th>Started</th>{}<th>Way</th>\
         <th>Over</th><th class=\"num\">Took</th><th>Outcome</th><th class=\"num\">Sent</th>\
         <th class=\"num\">Received</th><th class=\"num\">Declined</th><th class=\"num\">Held</th></tr></thead><tbody>",
        if show_partner { "<th>Partner</th>" } else { "" }
    );
    for s in sessions {
        let partner = if show_partner {
            format!(
                "<td><a href=\"/sysop/partners/{}\">{}</a></td>",
                seg(&s.partner.to_ascii_lowercase()),
                esc(&s.partner)
            )
        } else {
            String::new()
        };
        let way = match (s.direction, s.receive_only) {
            (Direction::Call, _) => "Called",
            (Direction::Answer, false) => "Answered",
            (Direction::Answer, true) => "Answered, receive-only",
        };
        let (kind, word) = match s.outcome {
            Outcome::Ok => ("good", "OK".to_string()),
            Outcome::Failed if !s.connected => ("critical", "Didn't connect".to_string()),
            Outcome::Failed => ("critical", "Failed".to_string()),
            Outcome::Interrupted => ("idle", "Interrupted".to_string()),
            Outcome::Running => ("active", "Under way".to_string()),
        };
        let error = s
            .error
            .as_deref()
            .map(|e| format!("<div class=\"small muted\">{}</div>", esc(e)))
            .unwrap_or_default();
        let declined = s.counts.declined_by_partner + s.counts.declined_by_us;
        let _ = write!(
            t,
            "<tr><td class=\"nowrap\">{}</td>{partner}<td>{way}</td><td class=\"wrap\">{}</td><td class=\"num\">{}</td>\
             <td class=\"wrap\">{}{error}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
             <td class=\"num\">{}</td></tr>",
            ui::when(s.started_at, now),
            esc(&s.via),
            s.duration_ms.map(duration).unwrap_or_default(),
            ui::status(kind, &word),
            s.counts.sent,
            s.counts.received,
            declined,
            s.counts.held,
        );
    }
    t.push_str("</tbody></table></div></div>");
    t
}

pub(crate) async fn overview(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<ViewQuery>,
) -> Response {
    let me = match sysop(&web, &headers).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let range = Range::parse(q.range.as_deref());
    let (b, n) = range.buckets();
    let now = now();
    let start = range.start(now);
    let today = Buckets::DAYS.of(now);
    let spark_start = today - 13 * 86_400;
    let calls = partners(&web);
    let partner_calls = calls.clone();
    let got = web
        .read_store(move |s| {
            let mut strips = Vec::new();
            for p in &partner_calls {
                let f = SessionFilter { partner: Some(p.clone()), ..Default::default() };
                strips.push(s.sessions(&f, 0, 12)?.0);
            }
            Ok((
                s.received_counts(start, b)?,
                s.forwarded_counts(start, b)?,
                s.received_counts(today, Buckets::DAYS)?,
                s.forwarded_counts(spark_start, Buckets::DAYS)?,
                s.partner_histories()?,
                s.forward_waiting()?,
                s.held_summary()?,
                s.forward_unresolved(ferrite_routing::SMTP_QUEUE)?.len(),
                strips,
                s.area_traffic(start, 8)?,
                (
                    s.samples("queued:", start)?,
                    s.samples(sampled::TICK, start)?,
                    s.samples("sessions", start)?,
                    s.samples("warnings", start)?,
                    s.samples("errors", start)?,
                ),
            ))
        })
        .await;
    let (
        received,
        forwarded,
        today_in,
        recent,
        histories,
        waiting,
        held,
        unconfirmed,
        strips,
        areas,
        (queued_samples, held_samples, session_samples, warning_samples, error_samples),
    ) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let snap = snapshot(&web);
    let mut body = ui::updated(now, Some("all but the charts: reload the page for new ones"));
    body.push_str(&called_notice(q.called.as_deref(), &calls));

    // Health.
    body.push_str(&health(&snap, now));

    // Today, and what's waiting.
    let received_today: i64 = today_in.iter().map(|r| r.messages).sum();
    let sent_today: i64 = recent.iter().filter(|r| r.bucket == today).map(|r| r.sent).sum();
    let bbs_waiting: Vec<&(String, i64, Option<i64>)> =
        waiting.iter().filter(|(p, ..)| p != ferrite_routing::SMTP_QUEUE).collect();
    let queued: i64 = bbs_waiting.iter().map(|w| w.1).sum();
    let oldest = bbs_waiting.iter().filter_map(|w| w.2).min();
    let email: i64 =
        waiting.iter().filter(|(p, ..)| p == ferrite_routing::SMTP_QUEUE).map(|w| w.1).sum();
    let held_total: i64 = held.iter().map(|h| h.1).sum();
    // Held by reason: a part-to-whole bar, its legend giving each count.
    let held_parts: Vec<(String, i64, charts::Slot)> = held
        .iter()
        .enumerate()
        .map(|(i, (reason, n, _))| (reason.clone(), *n, charts::Slot::nth(i)))
        .collect();
    let held_note = charts::segmented("Held by reason", &held_parts);
    let problems: u64 = snap.events.iter().map(|e| e.count).sum();
    body.push_str("<div class=\"kpis section\" id=\"kpis\" data-live=\"30\">");
    body.push_str(&ui::tile("Received today", &ui::count(received_today), "since 00:00 UTC"));
    body.push_str(&ui::tile(
        "Sent to partners today",
        &ui::count(sent_today),
        "by forwarding sessions",
    ));
    body.push_str(&ui::tile(
        "Waiting for partners",
        &format!("<a class=\"value\" href=\"/sysop/queue\">{}</a>", ui::count(queued)),
        &oldest.map(|t| format!("oldest {}", ui::ago(t, now))).unwrap_or_default(),
    ));
    body.push_str(&ui::tile("Email waiting", &ui::count(email), ""));
    body.push_str(&ui::tile(
        "Held",
        &format!("<a class=\"value\" href=\"/sysop/held\">{}</a>", ui::count(held_total)),
        &held_note,
    ));
    let unconfirmed_note =
        if unconfirmed > 0 { ui::status("warning", "may need a look") } else { String::new() };
    body.push_str(&ui::tile(
        "Unconfirmed email",
        &ui::count(unconfirmed as i64),
        &unconfirmed_note,
    ));
    body.push_str(&ui::tile("Warnings and errors", &ui::count(problems as i64), "since the start"));
    body.push_str(&ui::tile(
        "Connected now",
        &ui::count(snap.sessions.len() as i64),
        &sessions_note(&snap),
    ));
    body.push_str("</div>");

    // Traffic.
    body.push_str("<div class=\"section\">");
    body.push_str(&traffic::range_row("/sysop?", range, &Range::ALL));
    body.push_str("<div class=\"grid two\">");
    let inbound = TimeChart {
        id: "received",
        title: "Messages received",
        note: range.note(),
        start,
        step: b.step,
        series: traffic::received_series(&received, start, b.step, n),
        unit: "messages",
        empty: "Nothing received in this time.",
    };
    let outbound = TimeChart {
        id: "sent",
        title: "Sent to partners",
        note: range.note(),
        start,
        step: b.step,
        series: traffic::sent_series(&forwarded, &calls, start, b.step, n),
        unit: "messages",
        empty: "Nothing sent in this time.",
    };
    let kinds = TimeChart {
        id: "kinds",
        title: "By type",
        note: range.note(),
        start,
        step: b.step,
        series: traffic::kind_series(&received, start, b.step, n),
        unit: "messages",
        empty: "Nothing received in this time.",
    };
    let _ = write!(
        body,
        "<section class=\"card\">{}</section><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section><section class=\"card\">{}</section></div></div>",
        charts::columns(&inbound),
        charts::columns(&outbound),
        charts::columns(&kinds),
        charts::bars("areas", "Busiest areas", range.label(), "messages", &areas),
    );

    // What waited, what was held, who was connected, and the warnings and
    // errors logged, over time, from the samples (kept 35 days, so a
    // longer range starts at the first).
    let ticks: Vec<i64> = held_samples.iter().map(|s| s.at).collect();
    let note = sampled::note(&format!("most at once {}", range.note()));
    let sampled_chart = |id, title, r: &sampled::Readings, unit, empty| TimeChart {
        id,
        title,
        note: &note,
        start: r.start,
        step: b.step,
        series: r.series.clone(),
        unit,
        empty,
    };
    let none_sampled = "Nothing sampled in this time.";
    let waited = sampled::readings(
        sampled::waiting(&calls, &queued_samples, &ticks, start, b.step, n),
        &ticks,
        start,
        b.step,
        n,
    );
    let held_over_time = sampled::readings(
        vec![(
            "Held".into(),
            charts::Slot::S(1),
            sampled::peak(&ticks, &held_samples, start, b.step, n),
        )],
        &ticks,
        start,
        b.step,
        n,
    );
    let session_times: Vec<i64> = session_samples.iter().map(|s| s.at).collect();
    let connected = sampled::readings(
        vec![(
            "Connected".into(),
            charts::Slot::S(1),
            sampled::peak(&session_times, &session_samples, start, b.step, n),
        )],
        &session_times,
        start,
        b.step,
        n,
    );
    // Counted in the five minutes each was logged in, with every five
    // minutes the daemon sampled, zero or not: a bucket with none had
    // nobody counting (the daemon stopped, or crashed before writing what
    // it had), so it's a gap, never a zero, and a chart of zeros is drawn
    // as one.
    let counted_times: Vec<i64> = warning_samples.iter().map(|s| s.at).collect();
    let logged = sampled::readings(
        vec![
            (
                "Warnings".into(),
                charts::Slot::S(1),
                sampled::summed(&warning_samples, start, b.step, n),
            ),
            (
                "Errors".into(),
                charts::Slot::S(2),
                sampled::summed(&error_samples, start, b.step, n),
            ),
        ],
        &counted_times,
        start,
        b.step,
        n,
    );
    let logged_note = sampled::note(range.note());
    let _ = write!(
        body,
        "<div class=\"grid two section\"><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section></div>",
        charts::readings(
            &sampled_chart(
                "waiting",
                "Waiting for partners",
                &waited,
                "messages",
                if waited.sampled {
                    "Nothing waited for partners in this time."
                } else {
                    none_sampled
                },
            ),
            &waited.seen
        ),
        charts::readings(
            &sampled_chart("held", "Held", &held_over_time, "messages", none_sampled),
            &held_over_time.seen
        ),
        charts::readings(
            &sampled_chart("connected", "Connected", &connected, "sessions", none_sampled),
            &connected.seen
        ),
        charts::sampled_columns(
            &TimeChart {
                note: &logged_note,
                ..sampled_chart("logged", "Warnings and errors", &logged, "logged", none_sampled)
            },
            &logged.seen
        ),
    );

    // Partners.
    body.push_str(&partner_overview(
        &calls,
        &histories,
        &waiting,
        &recent,
        &strips,
        &snap,
        spark_start,
        now,
    ));

    // What went wrong, the radio, and room: live, like the numbers above
    // that count them.
    body.push_str("<div class=\"grid section\" id=\"status-details\" data-live=\"30\">");
    body.push_str(&events_card(&snap, now));
    body.push_str(&links_card(&snap, now));
    body.push_str(&capacity_card(&snap));
    body.push_str("</div>");

    let sub = if snap.started_at > 0 {
        format!("Up since {}", ui::when(snap.started_at, now))
    } else {
        String::new()
    };
    let page = Page::new("Overview", Nav::Overview).sub(sub);
    ui::render(&web, Some(&me), &page, &body).into_response()
}

fn sessions_note(snap: &Snapshot) -> String {
    let mut by: Vec<(String, usize)> = Vec::new();
    for s in &snap.sessions {
        match by.iter_mut().find(|(k, _)| *k == s.service) {
            Some((_, n)) => *n += 1,
            None => by.push((s.service.clone(), 1)),
        }
    }
    by.sort();
    esc(&by.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", "))
}

/// Ready, listeners, the store, workers, and a pending restart.
fn health(snap: &Snapshot, now: i64) -> String {
    let mut items = Vec::new();
    items.push(if snap.ready {
        ui::status("good", "Ready")
    } else {
        ui::status("critical", "Not ready")
    });
    let listening = snap.listeners.iter().filter(|l| l.state == "listening").count();
    let failed: Vec<&str> =
        snap.listeners.iter().filter(|l| l.state == "failed").map(|l| l.name.as_str()).collect();
    items.push(if failed.is_empty() {
        ui::status("good", &format!("{listening} of {} listeners up", snap.listeners.len()))
    } else {
        ui::status("critical", &format!("Failed: {}", failed.join(", ")))
    });
    if let Some(s) = &snap.store {
        let kind = if s.queued * 10 >= s.capacity * 9 {
            "critical"
        } else if s.queued * 2 >= s.capacity {
            "warning"
        } else {
            "good"
        };
        items.push(ui::status(kind, &format!("Store: {} of {} queued", s.queued, s.capacity)));
    }
    for w in &snap.stopped_workers {
        items.push(ui::status(
            "critical",
            &format!("{} stopped {}: {}", w.name, ui::ago(w.at, now), w.how),
        ));
    }
    if !snap.pending_restart.is_empty() {
        items.push(ui::status(
            "warning",
            &format!("Restart to apply: {}", snap.pending_restart.join(", ")),
        ));
    }
    if let Some(c) = &snap.convers {
        items.push(uplink("Convers", c));
    }
    if let Some(a) = &snap.aprs {
        items.push(uplink("APRS-IS", a));
    }
    let build = if snap.build.is_empty() {
        String::new()
    } else {
        format!("<span class=\"muted small\">{}</span>", esc(&snap.build))
    };
    format!(
        "<section class=\"card\" id=\"health\" data-live=\"30\"><header><h2>Health</h2>{build}</header><div class=\"actions\">{}</div></section>",
        items.join("")
    )
}

fn uplink(name: &str, u: &crate::insights::Uplink) -> String {
    if u.up {
        ui::status("good", &format!("{name} up"))
    } else {
        let why = u.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default();
        ui::status("serious", &format!("{name} down{why}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn partner_overview(
    calls: &[String],
    histories: &[PartnerHistory],
    waiting: &[(String, i64, Option<i64>)],
    recent: &[ferrite_store::Forwarded],
    strips: &[Vec<SessionRecord>],
    snap: &Snapshot,
    spark_start: i64,
    now: i64,
) -> String {
    if calls.is_empty() {
        return "<section class=\"card section\" id=\"partners\" data-live=\"30\"><h2>Partners</h2><p class=\"empty\">No forwarding partners in the routing rules.</p></section>".into();
    }
    let mut t = String::from(
        "<section class=\"card flush section\" id=\"partners\" data-live=\"30\"><header><h2>Partners</h2>\
         <a class=\"small\" href=\"/sysop/partners\">All partners</a></header><div class=\"table-wrap\"><table><thead><tr>\
         <th>Partner</th><th>State</th><th>Last contact</th><th class=\"num\">Waiting</th><th>14 days</th>\
         <th>Latest sessions</th><th></th></tr></thead><tbody>",
    );
    for (i, call) in calls.iter().enumerate() {
        let h = histories.iter().find(|h| h.partner == *call);
        let in_session = snap.in_session.iter().any(|p| p.eq_ignore_ascii_case(call));
        let (kind, word) = traffic::partner_state(h, in_session);
        let (queued, since) =
            waiting.iter().find(|w| w.0 == *call).map_or((0, None), |w| (w.1, w.2));
        let since = since
            .map(|t| format!("<div class=\"small muted\">oldest {}</div>", ui::ago(t, now)))
            .unwrap_or_default();
        let spark =
            charts::sparkline(&traffic::exchanged(recent, call, spark_start, 86_400, 14), call);
        let _ = write!(
            t,
            "<tr><td><a href=\"/sysop/partners/{}\"><strong>{}</strong></a></td><td>{}</td><td class=\"nowrap\">{}</td>\
             <td class=\"num\">{}{since}</td><td>{spark}</td><td>{}</td><td class=\"num\">{}</td></tr>",
            seg(&call.to_ascii_lowercase()),
            esc(call),
            ui::status(kind, &word),
            h.and_then(|h| h.last_contact)
                .map(|t| ui::when(t, now))
                .unwrap_or_else(|| "never".into()),
            ui::count(queued),
            strip(strips.get(i).map(Vec::as_slice).unwrap_or(&[])),
            call_button(call, "/sysop"),
        );
    }
    t.push_str("</tbody></table></div></section>");
    t
}

fn events_card(snap: &Snapshot, now: i64) -> String {
    let mut events: Vec<&crate::insights::EventCount> = snap.events.iter().collect();
    if events.is_empty() {
        return ui::card("Warnings and errors", "", "<p class=\"empty\">None since the start.</p>");
    }
    events.sort_by_key(|e| std::cmp::Reverse(e.last_at));
    let mut t = String::from(
        "<div class=\"table-wrap\"><table><thead><tr><th>Event</th><th class=\"num\">Times</th><th>Last</th></tr></thead><tbody>",
    );
    for e in events.iter().take(10) {
        let kind = if e.level == "error" { "critical" } else { "warning" };
        // Each event links to its lines in the log.
        let _ = write!(
            t,
            "<tr><td><a href=\"/sysop/logs?event={}\">{}</a></td><td class=\"num\">{}</td>\
             <td class=\"nowrap\">{}</td></tr>",
            seg(&e.event),
            ui::status(kind, &e.event),
            ui::count(e.count as i64),
            ui::when(e.last_at, now)
        );
    }
    t.push_str("</tbody></table></div>");
    t.push_str(
        "<p class=\"small\"><a href=\"/sysop/logs?level=warn\">Their lines in the log</a></p>",
    );
    ui::card("Warnings and errors", "since the start, latest first", &t)
}

fn links_card(snap: &Snapshot, now: i64) -> String {
    if snap.links.is_empty() {
        return ui::card("Radio links", "", "<p class=\"empty\">No NET/ROM neighbors.</p>");
    }
    let mut t = String::from(
        "<div class=\"table-wrap\"><table><thead><tr><th>Neighbor</th><th>Link</th><th>Heard</th></tr></thead><tbody>",
    );
    for l in &snap.links {
        let (kind, word) = if l.down {
            ("serious", "down".to_string())
        } else if l.state == "connected" {
            ("good", l.state.clone())
        } else {
            ("idle", l.state.clone())
        };
        let _ = write!(
            t,
            "<tr><td><strong>{}</strong><div class=\"small muted\">{}</div></td><td>{}</td><td class=\"nowrap\">{}</td></tr>",
            esc(&l.neighbor),
            esc(&l.port),
            ui::status(kind, &word),
            l.last_heard.map(|t| ui::when(t, now)).unwrap_or_else(|| "never".into()),
        );
    }
    t.push_str("</tbody></table></div>");
    ui::card("Radio links", "", &t)
}

fn capacity_card(snap: &Snapshot) -> String {
    if snap.capacity.is_empty() {
        return String::new();
    }
    let mut m = String::from("<div class=\"meter\">");
    for c in &snap.capacity {
        let refused =
            if c.refused > 0 { format!(", {} refused", c.refused) } else { String::new() };
        m.push_str(&charts::meter(
            &c.name,
            c.active as u64,
            c.limit as u64,
            &format!("{} of {}{refused}", c.active, c.limit),
        ));
    }
    m.push_str("</div>");
    ui::card("Places for connections", "in use of the limit", &m)
}

/// Every configured partner, with its sessions over a range.
pub(crate) async fn partners_page(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<ViewQuery>,
) -> Response {
    let me = match sysop(&web, &headers).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let range = Range::parse(q.range.as_deref());
    let now = now();
    let start = range.start(now);
    let got = web
        .read_store(move |s| {
            Ok((s.partner_histories()?, s.partner_totals(start)?, s.forward_waiting()?))
        })
        .await;
    let (histories, totals, waiting) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let snap = snapshot(&web);
    let calls = partners(&web);
    let connects: Vec<String> = web
        .mailbox
        .routes
        .get()
        .partner
        .iter()
        .map(|p| p.connects().collect::<Vec<_>>().join(", "))
        .collect();
    let mut body = called_notice(q.called.as_deref(), &calls);
    body.push_str(&traffic::range_row("/sysop/partners?", range, &Range::ALL));
    if calls.is_empty() {
        body.push_str("<div class=\"card\"><p class=\"empty\">No forwarding partners in the routing rules.</p></div>");
    } else {
        body.push_str(
            "<div class=\"card flush\"><div class=\"table-wrap\"><table><thead><tr><th>Partner</th><th>State</th>\
             <th>Last contact</th><th>Last success</th><th class=\"num\">Sessions</th><th class=\"num\">Failed</th>\
             <th class=\"num\">Sent</th><th class=\"num\">Received</th><th class=\"num\">Declined</th>\
             <th class=\"num\">Waiting</th><th></th></tr></thead><tbody>",
        );
        for (call, connect) in calls.iter().zip(&connects) {
            let h = histories.iter().find(|h| h.partner == *call);
            let t = totals.iter().find(|t| t.partner == *call).cloned().unwrap_or_default();
            let in_session = snap.in_session.iter().any(|p| p.eq_ignore_ascii_case(call));
            let (kind, word) = traffic::partner_state(h, in_session);
            let queued = waiting.iter().find(|w| w.0 == *call).map_or(0, |w| w.1);
            let _ = write!(
                body,
                "<tr><td><a href=\"/sysop/partners/{}\"><strong>{}</strong></a><div class=\"small muted\">{}</div></td>\
                 <td>{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\">{}</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
                seg(&call.to_ascii_lowercase()),
                esc(call),
                esc(connect),
                ui::status(kind, &word),
                h.and_then(|h| h.last_contact)
                    .map(|t| ui::when(t, now))
                    .unwrap_or_else(|| "never".into()),
                h.and_then(|h| h.last_ok)
                    .map(|t| ui::when(t, now))
                    .unwrap_or_else(|| "never".into()),
                ui::count(t.sessions),
                ui::count(t.failed),
                ui::count(t.sent),
                ui::count(t.received),
                ui::count(t.declined_by_partner + t.declined_by_us),
                ui::count(queued),
                call_button(call, "/sysop/partners"),
            );
        }
        body.push_str("</tbody></table></div></div>");
    }
    let sub = format!("Sessions in the last {}.", range.label());
    ui::render(&web, Some(&me), &Page::new("Partners", Nav::Partners).sub(sub), &body)
        .into_response()
}

/// Sessions listed per page.
const SESSIONS_PAGE: usize = 50;

/// One partner: how it's doing, its traffic, when it talks, its sessions.
pub(crate) async fn partner(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(call): Path<String>,
    Query(q): Query<ViewQuery>,
) -> Response {
    let me = match sysop(&web, &headers).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let call = call.to_ascii_uppercase();
    let calls = partners(&web);
    let range = Range::parse(q.range.as_deref());
    let (b, n) = range.buckets();
    let now = now();
    let start = range.start(now);
    let wanted = q.page.unwrap_or(1).max(1);
    let c = call.clone();
    let got = web
        .read_store(move |s| {
            let f = SessionFilter { partner: Some(c.clone()), ..Default::default() };
            let (list, total) =
                s.sessions(&f, ((wanted - 1) * SESSIONS_PAGE) as i64, SESSIONS_PAGE as i64)?;
            Ok((
                s.partner_histories()?.into_iter().find(|h| h.partner == c),
                s.partner_totals(start)?.into_iter().find(|t| t.partner == c),
                s.forwarded_counts(start, b)?,
                s.session_starts(Some(&c), now - 90 * 86_400)?,
                s.forward_waiting()?.into_iter().find(|w| w.0 == c),
                list,
                total,
                (s.samples(&format!("queued:{c}"), start)?, s.samples(sampled::TICK, start)?),
            ))
        })
        .await;
    let (history, totals, forwarded, starts, waiting, list, total, (queued, ticks)) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let configured = calls.contains(&call);
    if !configured && history.is_none() {
        return (StatusCode::NOT_FOUND, "no such partner").into_response();
    }
    let snap = snapshot(&web);
    let in_session = snap.in_session.iter().any(|p| p.eq_ignore_ascii_case(&call));
    let (kind, word) = traffic::partner_state(history.as_ref(), in_session);
    let t: PartnerTotals = totals.unwrap_or_default();
    let mut body = called_notice(q.called.as_deref(), &calls);
    body.push_str("<div class=\"kpis\">");
    body.push_str(&ui::tile("State", &ui::status(kind, &word), ""));
    body.push_str(&ui::tile(
        "Last contact",
        &history
            .as_ref()
            .and_then(|h| h.last_contact)
            .map(|t| ui::ago(t, now))
            .unwrap_or_else(|| "never".into()),
        &history.as_ref().and_then(|h| h.last_contact).map(ui::utc).unwrap_or_default(),
    ));
    body.push_str(&ui::tile(
        "Last success",
        &history
            .as_ref()
            .and_then(|h| h.last_ok)
            .map(|t| ui::ago(t, now))
            .unwrap_or_else(|| "never".into()),
        &history.as_ref().and_then(|h| h.last_ok).map(ui::utc).unwrap_or_default(),
    ));
    body.push_str(&ui::tile(
        "Waiting",
        &ui::count(waiting.as_ref().map_or(0, |w| w.1)),
        &waiting
            .as_ref()
            .and_then(|w| w.2)
            .map(|t| format!("oldest {}", ui::ago(t, now)))
            .unwrap_or_default(),
    ));
    let label = range.label();
    body.push_str(&ui::tile("Sent", &ui::count(t.sent), &format!("in {label}")));
    body.push_str(&ui::tile("Received", &ui::count(t.received), &format!("in {label}")));
    let offered = t.sent + t.declined_by_partner;
    let declined_note = if offered > 0 {
        format!("{}% of what was offered", t.declined_by_partner * 100 / offered)
    } else {
        format!("in {label}")
    };
    body.push_str(&ui::tile("Declined by it", &ui::count(t.declined_by_partner), &declined_note));
    body.push_str(&ui::tile("Sessions", &ui::count(t.sessions), &format!("{} failed", t.failed)));
    body.push_str("</div>");
    body.push_str("<div class=\"section\">");
    body.push_str(&traffic::range_row(
        &format!("/sysop/partners/{}?", seg(&call.to_ascii_lowercase())),
        range,
        &Range::ALL,
    ));
    let chart = TimeChart {
        id: "partner-traffic",
        title: "Messages exchanged",
        note: range.note(),
        start,
        step: b.step,
        series: traffic::partner_series(&forwarded, &call, start, b.step, n),
        unit: "messages",
        empty: "Nothing exchanged in this time.",
    };
    // What waited for it, over time, from the samples (its queue's alone:
    // the prefix would take a longer call's too).
    let ticks: Vec<i64> = ticks.iter().map(|s| s.at).collect();
    let own = queued.iter().filter(|s| s.metric.strip_prefix("queued:") == Some(call.as_str()));
    let waited = sampled::readings(
        vec![("Waiting".into(), charts::Slot::S(1), sampled::peak(&ticks, own, start, b.step, n))],
        &ticks,
        start,
        b.step,
        n,
    );
    let note = sampled::note(&format!("most at once {}", range.note()));
    let waited_chart = TimeChart {
        id: "partner-waiting",
        title: "Waiting for it",
        note: &note,
        start: waited.start,
        step: b.step,
        series: waited.series.clone(),
        unit: "messages",
        empty: "Nothing sampled in this time.",
    };
    let _ = write!(
        body,
        "<div class=\"grid two\"><section class=\"card\">{}</section><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section></div></div>",
        charts::lines(&chart),
        charts::heatmap(
            "partner-hours",
            "When sessions start",
            "last 90 days, UTC",
            "sessions",
            &traffic::hour_grid(&starts)
        ),
        charts::readings(&waited_chart, &waited.seen),
    );
    let _ = write!(body, "<h2 class=\"section\">Sessions</h2>");
    body.push_str(&sessions_table(&list, false, now));
    let pages = (total as usize).div_ceil(SESSIONS_PAGE).max(1);
    let base = format!("/sysop/partners/{}?range={}", seg(&call.to_ascii_lowercase()), range.key());
    body.push_str(&ui::pager(wanted.min(pages), pages, |p| format!("{base}&page={p}")));
    let connect = web
        .mailbox
        .routes
        .get()
        .partner
        .iter()
        .find(|p| p.call.eq_ignore_ascii_case(&call))
        .map(|p| p.connects().collect::<Vec<_>>().join(", "))
        .unwrap_or_else(|| "no longer in the routing rules".into());
    let actions = if configured {
        call_button(&call, &format!("/sysop/partners/{}", seg(&call.to_ascii_lowercase())))
    } else {
        String::new()
    };
    let page = Page::new(&call, Nav::Partners)
        .crumbs("<a href=\"/sysop/partners\">Partners</a>".into())
        .sub(esc(&connect))
        .actions(actions);
    ui::render(&web, Some(&me), &page, &body).into_response()
}

#[derive(Deserialize, Default)]
pub(crate) struct SessionsQuery {
    #[serde(default)]
    partner: String,
    #[serde(default)]
    way: String,
    #[serde(default)]
    outcome: String,
    #[serde(default)]
    page: Option<usize>,
}

/// Every forwarding session, newest first, filtered.
pub(crate) async fn sessions_page(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<SessionsQuery>,
) -> Response {
    let me = match sysop(&web, &headers).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let filter = SessionFilter {
        partner: Some(q.partner.trim().to_ascii_uppercase()).filter(|p| !p.is_empty()),
        direction: match q.way.as_str() {
            "call" => Some(Direction::Call),
            "answer" => Some(Direction::Answer),
            _ => None,
        },
        outcome: match q.outcome.as_str() {
            "ok" => Some(Outcome::Ok),
            "failed" => Some(Outcome::Failed),
            "interrupted" => Some(Outcome::Interrupted),
            "running" => Some(Outcome::Running),
            _ => None,
        },
        since: None,
    };
    let wanted = q.page.unwrap_or(1).max(1);
    let f = filter.clone();
    let got = web.read_store(move |s| s.sessions(&f, ((wanted - 1) * 100) as i64, 100)).await;
    let (list, total) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let now = now();
    let calls = partners(&web);
    let select = |name: &str, current: &str, options: &[(&str, &str)]| {
        let mut s = format!(
            "<label class=\"field\"><span>{}</span><select name=\"{}\">",
            esc(&capital(name)),
            name
        );
        for (value, label) in options {
            let sel = if *value == current { " selected" } else { "" };
            let _ = write!(s, "<option value=\"{}\"{sel}>{}</option>", esc(value), esc(label));
        }
        s.push_str("</select></label>");
        s
    };
    let mut partner_options = vec![("", "Any")];
    partner_options.extend(calls.iter().map(|c| (c.as_str(), c.as_str())));
    let current_partner = filter.partner.clone().unwrap_or_default();
    let mut body = format!(
        "<form class=\"card form wide\" method=\"get\" action=\"/sysop/sessions\"><div class=\"field-row\">{}{}{}</div>\
         <div class=\"actions\"><button class=\"primary\">Show</button> <a href=\"/sysop/sessions\">Clear</a></div></form>",
        select("partner", &current_partner, &partner_options),
        select("way", &q.way, &[("", "Either"), ("call", "Called"), ("answer", "Answered")]),
        select(
            "outcome",
            &q.outcome,
            &[
                ("", "Any"),
                ("ok", "OK"),
                ("failed", "Failed"),
                ("interrupted", "Interrupted"),
                ("running", "Under way")
            ]
        ),
    );
    let _ = write!(body, "<p class=\"muted section\">{} sessions.</p>", ui::count(total));
    body.push_str(&sessions_table(&list, true, now));
    let pages = (total as usize).div_ceil(100).max(1);
    let qs = format!(
        "/sysop/sessions?partner={}&way={}&outcome={}",
        seg(&current_partner),
        seg(&q.way),
        seg(&q.outcome)
    );
    body.push_str(&ui::pager(wanted.min(pages), pages, |p| format!("{qs}&page={p}")));
    let page = Page::new("Sessions", Nav::Sessions)
        .sub("Every forwarding session, either way, newest first.".into());
    ui::render(&web, Some(&me), &page, &body).into_response()
}

fn capital(s: &str) -> String {
    match s {
        "way" => "Way".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CallForm {
    #[serde(default)]
    back: String,
}

/// Call now: asks the scheduler to call this partner, as `ferrite-bbs
/// forward kick` does, then goes back to the page it was asked from.
pub(crate) async fn call_now(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(call): Path<String>,
    Form(f): Form<CallForm>,
) -> Response {
    let me = match sysop(&web, &headers).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let call = call.to_ascii_uppercase();
    if !partners(&web).contains(&call) {
        return (StatusCode::NOT_FOUND, "no such partner").into_response();
    }
    let result = match &web.insights {
        Some(i) => i.kick(Some(&call)),
        None => Err("forwarding isn't running".into()),
    };
    match result {
        Ok(()) => {
            tracing::info!(
                event = "web.forward_kicked", user = %me.login, partner = %call,
                "web: forwarding call asked for",
            );
            let back = crate::local_path(&f.back);
            let sep = if back.contains('?') { '&' } else { '?' };
            Redirect::to(&format!("{back}{sep}called={}", seg(&call))).into_response()
        }
        Err(e) => {
            let body = format!("<p class=\"alert\">Can't call {} now: {}</p>", esc(&call), esc(&e));
            let page = Page::new("Call now", Nav::Partners);
            (StatusCode::CONFLICT, ui::render(&web, Some(&me), &page, &body)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_in_words() {
        assert_eq!(duration(840), "840 ms");
        assert_eq!(duration(12_400), "12.4 s");
        assert_eq!(duration(185_000), "3 min 5 s");
        assert_eq!(duration(-5), "0 ms");
    }
}
