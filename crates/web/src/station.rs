//! The station page: how much mail moves and where, how the partners are
//! doing, the node's neighbors. Anyone may see it without logging in when
//! `[web] public_station` is on; then it shows counts only, by day, and
//! nothing about users, messages, or addresses (`Public` carries none of
//! them). A logged-in user also sees it by the hour, the busiest areas,
//! and the NET/ROM node table.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use ferrite_store::{Buckets, PartnerHistory, PartnerTotals};
use serde::Deserialize;

use crate::charts::{self, TimeChart};
use crate::traffic::{self, Range};
use crate::ui::{self, Nav, Page};
use crate::{Web, esc};

/// How long the public page's body is kept before the store is asked again:
/// it needs no login, so it mustn't cost a query per visit.
const CACHE_FOR: Duration = Duration::from_secs(60);

#[derive(Deserialize, Default)]
pub(crate) struct StationQuery {
    #[serde(default)]
    range: Option<String>,
}

/// Everything the page draws from the store, for one range.
struct Numbers {
    received: Vec<ferrite_store::Received>,
    week_in: Vec<ferrite_store::Received>,
    forwarded: Vec<ferrite_store::Forwarded>,
    recent: Vec<ferrite_store::Forwarded>,
    histories: Vec<PartnerHistory>,
    totals: Vec<PartnerTotals>,
    areas: Vec<(String, i64)>,
}

pub(crate) async fn station(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<StationQuery>,
) -> Response {
    let me = web.session(&headers).await;
    if me.is_none() && !*web.public_station.get() {
        return Redirect::to("/").into_response();
    }
    // Hours only for a logged-in user: by the hour, a quiet station's
    // traffic says when one person is on.
    let range = match Range::parse(q.range.as_deref()) {
        Range::Day if me.is_none() => Range::Week,
        r => r,
    };
    let title = format!("{} station", web.mailbox.own());
    let page = Page::new(&title, Nav::Station).sub(match &web.mailbox.hierarchy {
        Some(h) => esc(h),
        None => String::new(),
    });
    if me.is_none()
        && let Some(body) = web
            .public_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&range.key())
            .filter(|(at, _)| at.elapsed() < CACHE_FOR)
            .map(|(_, b)| b.clone())
    {
        return ui::render(&web, None, &page, &body).into_response();
    }
    let now = jiff::Timestamp::now().as_second();
    let (b, n) = range.buckets();
    let start = range.start(now);
    let spark_start = Buckets::DAYS.of(now) - 13 * 86_400;
    let week = Buckets::DAYS.of(now) - 6 * 86_400;
    let logged_in = me.is_some();
    let got = web
        .read_store(move |s| {
            Ok(Numbers {
                received: s.received_counts(start, b)?,
                week_in: s.received_counts(week, Buckets::DAYS)?,
                forwarded: s.forwarded_counts(start, b)?,
                recent: s.forwarded_counts(spark_start, Buckets::DAYS)?,
                histories: s.partner_histories()?,
                totals: s.partner_totals(start)?,
                areas: if logged_in { s.area_traffic(start, 10)? } else { Vec::new() },
            })
        })
        .await;
    let numbers = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let body = body(&web, &numbers, range, start, b.step, n, spark_start, now, logged_in);
    if me.is_none() {
        web.public_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(range.key(), (Instant::now(), body.clone()));
    }
    ui::render(&web, me.as_ref(), &page, &body).into_response()
}

#[allow(clippy::too_many_arguments)]
fn body(
    web: &Web,
    x: &Numbers,
    range: Range,
    start: i64,
    step: i64,
    n: usize,
    spark_start: i64,
    now: i64,
    logged_in: bool,
) -> String {
    let calls: Vec<String> =
        web.mailbox.routes.get().partner.iter().map(|p| p.call.to_ascii_uppercase()).collect();
    let in_session = web.insights.as_ref().map(|i| i.snapshot().in_session).unwrap_or_default();
    let nodes = web.mailbox.nodes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ports = web.mailbox.ports.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out = String::new();

    // The numbers at a glance.
    let today = Buckets::DAYS.of(now);
    let day_in: i64 = x.week_in.iter().filter(|r| r.bucket == today).map(|r| r.messages).sum();
    let week_in: i64 = x.week_in.iter().map(|r| r.messages).sum();
    let bulletins: i64 = x.week_in.iter().filter(|r| r.kind == Some('B')).map(|r| r.messages).sum();
    let ok = calls
        .iter()
        .filter(|c| {
            let h = x.histories.iter().find(|h| h.partner == **c);
            matches!(
                traffic::partner_state(h, in_session.iter().any(|p| p == *c)).0,
                "good" | "active"
            )
        })
        .count();
    out.push_str("<div class=\"kpis\">");
    out.push_str(&ui::tile("Received today", &ui::count(day_in), "since 00:00 UTC"));
    out.push_str(&ui::tile("Received this week", &ui::count(week_in), "the last 7 days"));
    let share = if week_in > 0 {
        format!("{}% bulletins", bulletins * 100 / week_in)
    } else {
        String::new()
    };
    out.push_str(&ui::tile("Bulletins this week", &ui::count(bulletins), &share));
    out.push_str(&ui::tile("Partners doing well", &format!("{ok} of {}", calls.len()), ""));
    out.push_str(&ui::tile(
        "NET/ROM nodes known",
        &ui::count(nodes.len() as i64),
        &format!("{} neighbors", ports.len()),
    ));
    out.push_str("</div>");

    // Traffic.
    out.push_str("<div class=\"section\">");
    let ranges: &[Range] = if logged_in { &Range::ALL } else { &Range::ALL[1..] };
    out.push_str(&traffic::range_row("/station?", range, ranges));
    let received = TimeChart {
        id: "station-received",
        title: "Messages received",
        note: range.note(),
        start,
        step,
        series: traffic::received_series(&x.received, start, step, n),
        unit: "messages",
        empty: "Nothing received in this time.",
    };
    let kinds = TimeChart {
        id: "station-kinds",
        title: "By type",
        note: range.note(),
        start,
        step,
        series: traffic::kind_series(&x.received, start, step, n),
        unit: "messages",
        empty: "Nothing received in this time.",
    };
    let sent = TimeChart {
        id: "station-sent",
        title: "Sent to partners",
        note: range.note(),
        start,
        step,
        series: traffic::sent_series(&x.forwarded, &calls, start, step, n),
        unit: "messages",
        empty: "Nothing sent in this time.",
    };
    let _ = write!(
        out,
        "<div class=\"grid two\"><section class=\"card\">{}</section><section class=\"card\">{}</section>\
         <section class=\"card\">{}</section>",
        charts::columns(&received),
        charts::columns(&kinds),
        charts::columns(&sent),
    );
    if logged_in {
        let _ = write!(
            out,
            "<section class=\"card\">{}</section>",
            charts::bars("station-areas", "Busiest areas", range.label(), "messages", &x.areas)
        );
    }
    out.push_str("</div></div>");

    // Partners: their state, never their addresses or errors.
    if !calls.is_empty() {
        out.push_str(
            "<section class=\"card flush section\"><header><h2>Partners</h2></header><div class=\"table-wrap\"><table>\
             <thead><tr><th>Partner</th><th>State</th><th>Last contact</th><th class=\"num\">Sent</th>\
             <th class=\"num\">Received</th><th>14 days</th></tr></thead><tbody>",
        );
        for call in &calls {
            let h = x.histories.iter().find(|h| h.partner == *call);
            let (kind, word) = traffic::partner_state(h, in_session.iter().any(|p| p == call));
            let t = x.totals.iter().find(|t| t.partner == *call).cloned().unwrap_or_default();
            let _ = write!(
                out,
                "<tr><td><strong>{}</strong></td><td>{}</td><td class=\"nowrap\">{}</td><td class=\"num\">{}</td>\
                 <td class=\"num\">{}</td><td>{}</td></tr>",
                esc(call),
                ui::status(kind, &word),
                h.and_then(|h| h.last_contact)
                    .map(|t| ui::ago(t, now))
                    .unwrap_or_else(|| "never".into()),
                ui::count(t.sent),
                ui::count(t.received),
                charts::sparkline(
                    &traffic::exchanged(&x.recent, call, spark_start, 86_400, 14),
                    call
                ),
            );
        }
        let _ = write!(
            out,
            "</tbody></table></div><p class=\"small muted\">Sent and received in the last {}.</p></section>",
            range.label()
        );
    }

    // The node.
    if !ports.is_empty() {
        out.push_str(
            "<section class=\"card flush section\"><header><h2>Radio neighbors</h2></header><div class=\"table-wrap\">\
             <table><thead><tr><th>Neighbor</th><th>Link</th><th>Heard</th></tr></thead><tbody>",
        );
        for p in &ports {
            let kind = if p.link == "connected" { "good" } else { "idle" };
            let _ = write!(
                out,
                "<tr><td><strong>{}</strong></td><td>{}</td><td class=\"nowrap\">{}</td></tr>",
                esc(&p.neighbor),
                ui::status(kind, &p.link),
                p.heard.map(|t| ui::ago(t, now)).unwrap_or_else(|| "never".into()),
            );
        }
        out.push_str("</tbody></table></div></section>");
    }
    if logged_in && !nodes.is_empty() {
        out.push_str(
            "<section class=\"card flush section\"><header><h2>NET/ROM nodes</h2></header><div class=\"table-wrap\">\
             <table><thead><tr><th>Node</th><th>Best route</th><th class=\"num\">Quality</th><th class=\"num\">Routes</th></tr></thead><tbody>",
        );
        for node in &nodes {
            let (via, quality) =
                node.routes.first().map_or((String::new(), 0), |(n, q, _)| (n.clone(), *q));
            let _ = write!(
                out,
                "<tr><td><strong>{}</strong>{}</td><td>{}</td><td class=\"num\">{quality}</td><td class=\"num\">{}</td></tr>",
                esc(&node.call),
                if node.alias.is_empty() {
                    String::new()
                } else {
                    format!(" <span class=\"muted\">{}</span>", esc(&node.alias))
                },
                esc(&via),
                node.routes.len(),
            );
        }
        out.push_str("</tbody></table></div></section>");
    }
    out
}
