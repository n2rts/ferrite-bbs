//! The log, for the sysop: the latest lines the daemon kept (what the
//! journal has too, as `[log]` filters it), newest first, by level,
//! component, and text, a page at a time; and the warnings and errors
//! since the start, by event. Fields are shown as the log gives them; it
//! never holds passwords, message bodies, or subjects (docs/logging.md).

use std::fmt::Write as _;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use crate::insights::{LogLevel, LogLine, LogQuery};
use crate::ui::{self, Nav, Page};
use crate::{Web, esc, seg};

/// Lines per page.
const PAGE: usize = 200;

#[derive(Deserialize, Default)]
pub(crate) struct LogsQuery {
    #[serde(default)]
    level: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    before: Option<u64>,
}

fn level_of(s: &str) -> Option<LogLevel> {
    match s {
        "error" => Some(LogLevel::Error),
        "warn" => Some(LogLevel::Warn),
        "info" => Some(LogLevel::Info),
        _ => None,
    }
}

pub(crate) async fn logs(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<LogsQuery>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let query = LogQuery {
        level: level_of(&q.level),
        event: Some(q.event.trim().to_string()).filter(|e| !e.is_empty()),
        text: Some(q.q.trim().to_string()).filter(|t| !t.is_empty()),
        before: q.before,
        limit: PAGE,
    };
    let (lines, more) = match &web.insights {
        Some(i) => i.logs(&query),
        None => (Vec::new(), false),
    };
    let select = |current: &str| {
        let mut s =
            String::from("<label class=\"field\"><span>Level</span><select name=\"level\">");
        for (v, label) in [
            ("", "Everything kept"),
            ("info", "Info and worse"),
            ("warn", "Warnings and errors"),
            ("error", "Errors"),
        ] {
            let sel = if v == current { " selected" } else { "" };
            let _ = write!(s, "<option value=\"{v}\"{sel}>{label}</option>");
        }
        s.push_str("</select></label>");
        s
    };
    // The newest page follows the log as it grows, an older one stays: the
    // lines and the link to older ones change together, and a filter that
    // matches nothing yet shows what comes to match it.
    let live = q.before.is_none();
    let updated =
        if live { ui::updated(jiff::Timestamp::now().as_second(), None) } else { String::new() };
    let mut body = format!(
        "{updated}<form class=\"card form wide\" method=\"get\" action=\"/sysop/logs\"><div class=\"field-row\">{}\
         <label class=\"field\"><span>Event</span><input name=\"event\" value=\"{}\" placeholder=\"forwarding.\" spellcheck=\"false\">\
         <span class=\"hint\">A component, or the start of an event's name.</span></label>\
         <label class=\"field\"><span>Text</span><input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"a call, an address, a BID\"></label></div>\
         <div class=\"actions\"><button class=\"primary\">Show</button> <a href=\"/sysop/logs\">Clear</a></div></form>",
        select(&q.level),
        esc(&q.event),
        esc(&q.q),
    );
    let live = if live { " data-live=\"30\"" } else { "" };
    let _ = write!(body, "<div id=\"log\"{live}>");
    if lines.is_empty() {
        body.push_str(
            "<div class=\"card section\"><p class=\"empty\">No lines kept match.</p></div>",
        );
    } else {
        body.push_str(
            "<div class=\"card flush section\"><div class=\"table-wrap\"><table class=\"log\"><thead><tr><th>Time (UTC)</th>\
             <th>Level</th><th>Event</th><th>What</th></tr></thead><tbody>",
        );
        for l in &lines {
            body.push_str(&line(l));
        }
        body.push_str("</tbody></table></div></div>");
    }
    if more && let Some(oldest) = lines.last() {
        let _ = write!(
            body,
            "<nav class=\"pager\"><a href=\"/sysop/logs?level={}&event={}&q={}&before={}\" rel=\"next\">Older &rarr;</a></nav>",
            seg(&q.level),
            seg(&q.event),
            seg(&q.q),
            oldest.seq
        );
    }
    body.push_str("</div>");
    let page = Page::new("Logs", Nav::Logs)
        .sub("The latest lines the daemon kept since it started; the journal has the rest.".into());
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// One line as a table row: its span fields (connection, partner) before
/// its own.
fn line(l: &LogLine) -> String {
    let time = jiff::Timestamp::from_millisecond(l.at_ms)
        .map(|t| t.strftime("%m-%d %H:%M:%S").to_string())
        .unwrap_or_default();
    let (class, word) = match l.level {
        LogLevel::Error => ("lvl lvl-error", "error"),
        LogLevel::Warn => ("lvl lvl-warn", "warn"),
        LogLevel::Info => ("lvl", "info"),
        LogLevel::Debug => ("lvl muted", "debug"),
    };
    let mut fields = String::new();
    // A span field the line repeats with the same value, once.
    for (k, v) in l.spans.iter().filter(|s| !l.fields.contains(s)).chain(&l.fields) {
        let _ = write!(fields, "<b>{}</b>={} ", esc(k), esc(v));
    }
    format!(
        "<tr><td class=\"nowrap\">{}</td><td class=\"{class}\">{word}</td><td class=\"nowrap\">\
         <a href=\"/sysop/logs?event={}\">{}</a></td><td>{}<div class=\"fields\">{fields}</div></td></tr>",
        esc(&time),
        seg(&l.event),
        esc(&l.event),
        esc(&l.message),
    )
}
