//! The mail pages: areas, an area's listing (filtered, paged), search,
//! reading (previous and next, reply, kill), Sent (where each went; stop
//! what hasn't gone), and sending.

use std::fmt::Write as _;

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use ferrite_core::MessageType;
use ferrite_mailbox::Post;
use ferrite_store::{AreaKind, ListEntry};
use serde::Deserialize;

use crate::ui::{self, Nav, Page};
use crate::{Login, Web, esc, login_page, readable, seg};

/// The mark on a message the viewer hasn't read.
pub(crate) const NEW: &str = "<span class=\"badge new\">New</span>";

/// Messages per page of an area listing.
const PAGE: usize = 100;

/// The most results a search shows.
const SEARCH_LIMIT: usize = 200;

pub(crate) async fn home(State(web): State<Web>, headers: HeaderMap) -> Response {
    let Some(me) = web.session(&headers).await else { return login_page(&web, "") };
    let uid = me.user_id;
    let areas = match web.read_store(move |s| s.areas(uid)).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mine = me.login.to_ascii_lowercase();
    let visible: Vec<_> = areas
        .into_iter()
        .filter(|a| {
            me.sysop
                || (a.kind == AreaKind::Public && !me.no_read && (a.listed || a.messages > 0))
                || a.name == mine
        })
        .collect();
    let unread: i64 = visible.iter().map(|a| a.unread).sum();
    let mut rows = String::new();
    // The viewer's own mailbox first, then the rest as the store lists them.
    let (own, rest): (Vec<_>, Vec<_>) = visible.iter().partition(|a| a.name == mine);
    for a in own.iter().chain(rest.iter()) {
        let new = if a.unread > 0 {
            format!(" <span class=\"badge new count\">{} new</span>", ui::count(a.unread))
        } else {
            String::new()
        };
        let label = if a.name == mine {
            "Your mailbox".to_string()
        } else {
            esc(a.description.as_deref().unwrap_or(""))
        };
        let _ = write!(
            rows,
            "<tr{}><td><a class=\"subject-link\" href=\"/area/{}\">{}</a>{new}</td><td class=\"wrap muted\">{label}</td>\
             <td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            if a.unread > 0 { " class=\"unread\"" } else { "" },
            seg(&a.name),
            esc(&a.name),
            ui::count(a.unread),
            ui::count(a.messages),
        );
    }
    let body = if rows.is_empty() {
        "<div class=\"card\"><p class=\"empty\">No areas to show.</p></div>".to_string()
    } else {
        format!(
            "<div class=\"card flush\"><div class=\"table-wrap\"><table><thead><tr><th>Area</th>\
             <th>Description</th><th class=\"num\">New</th><th class=\"num\">Messages</th></tr></thead>\
             <tbody>{rows}</tbody></table></div></div>"
        )
    };
    let sub = format!("{} areas, {} new", visible.len(), ui::count(unread));
    let actions =
        if me.can_send { ui::go("/post", "Send a message", "primary") } else { String::new() };
    ui::render(&web, Some(&me), &Page::new("Areas", Nav::Areas).sub(sub).actions(actions), &body)
        .into_response()
}

#[derive(Deserialize, Default)]
pub(crate) struct ListQuery {
    #[serde(default)]
    page: Option<usize>,
    /// Filter: subject, from, or to containing this.
    #[serde(default)]
    q: Option<String>,
}

/// One row of a message table; `area` is shown when listing several areas.
fn row(out: &mut String, area_name: &str, e: &ListEntry, show_area: bool) {
    let area = if show_area {
        format!("<td><a href=\"/area/{}\">{}</a></td>", seg(area_name), esc(area_name))
    } else {
        String::new()
    };
    let held = e
        .held
        .as_ref()
        .map(|h| format!(" {}", ui::badge(&format!("held: {h}"), "")))
        .unwrap_or_default();
    let _ = write!(
        out,
        "<tr{}><td class=\"num\">{}</td>{area}<td class=\"wrap\"><a class=\"subject-link\" href=\"/area/{}/{}\">{}</a>{}{held}</td>\
         <td>{}</td><td>{}</td><td class=\"nowrap muted\">{}</td></tr>",
        if e.read { "" } else { " class=\"unread\"" },
        e.uid,
        seg(area_name),
        e.uid,
        esc(e.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)")),
        if e.read { String::new() } else { format!(" {NEW}") },
        esc(e.from_addr.as_deref().unwrap_or("")),
        esc(e.to_addr.as_deref().unwrap_or("")),
        date(e),
    );
}

fn table_head(show_area: bool) -> String {
    format!(
        "<div class=\"card flush\"><div class=\"table-wrap\"><table><thead><tr><th class=\"num\">#</th>{}\
         <th>Subject</th><th>From</th><th>To</th><th>Date</th></tr></thead><tbody>",
        if show_area { "<th>Area</th>" } else { "" }
    )
}

const TABLE_END: &str = "</tbody></table></div></div>";

fn date(e: &ListEntry) -> String {
    e.date_sent.or(e.received_at).map(ui::utc).unwrap_or_default()
}

pub(crate) async fn area(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let name = name.to_ascii_lowercase();
    let own = name.eq_ignore_ascii_case(&me.login);
    let nav = if own { Nav::MyMail } else { Nav::Areas };
    let id = match readable(&web, &me, &name).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            let body = if own {
                "<div class=\"card\"><p class=\"empty\">No mail yet.</p></div>"
            } else {
                "<div class=\"card\"><p class=\"empty\">No such area.</p></div>"
            };
            return ui::render(&web, Some(&me), &Page::new(&name, nav), body).into_response();
        }
        Err(r) => return r,
    };
    let (uid, sysop) = (me.user_id, me.sysop);
    let filter = q.q.as_deref().map(str::trim).filter(|f| !f.is_empty());
    // Visibility, the filter, and the page are applied in the database: only
    // one page is read, however big the area (F96).
    let wanted = q.page.unwrap_or(1).max(1);
    let f = filter.map(String::from);
    let listing = web
        .read_store(move |s| {
            let page = |n: usize| {
                s.list_area_page(id, uid, sysop, f.as_deref(), ((n - 1) * PAGE) as i64, PAGE as i64)
            };
            let first = page(wanted)?;
            let pages = (first.total as usize).div_ceil(PAGE).max(1);
            // Past the end: the last page.
            if wanted > pages { Ok((page(pages)?, pages)) } else { Ok((first, pages)) }
        })
        .await;
    let (listing, pages) = match listing {
        Ok(l) => l,
        Err(r) => return r,
    };
    let page_no = wanted.min(pages);
    let (unread, total, list) = (listing.unread, listing.total, listing.entries);

    let mut actions = format!("<a class=\"button\" href=\"/feed/{}\">Atom feed</a>", seg(&name));
    if unread > 0 {
        let _ = write!(
            actions,
            "<form method=\"post\" action=\"/area/{}/read\"><button>Mark all read</button></form>",
            seg(&name)
        );
    }
    let mut body = format!(
        "<div class=\"toolbar\"><form method=\"get\" action=\"/area/{0}\" role=\"search\">\
         <input type=\"search\" name=\"q\" value=\"{1}\" placeholder=\"Subject, from, or to\" aria-label=\"Filter\">\
         <button>Filter</button>{2}</form></div>",
        seg(&name),
        esc(filter.unwrap_or("")),
        if filter.is_some() {
            format!(" <a href=\"/area/{}\">Clear</a>", seg(&name))
        } else {
            String::new()
        },
    );
    if list.is_empty() {
        body.push_str(if filter.is_some() {
            "<div class=\"card\"><p class=\"empty\">Nothing matches.</p></div>"
        } else {
            "<div class=\"card\"><p class=\"empty\">No messages.</p></div>"
        });
    } else {
        body.push_str(&table_head(false));
        for e in &list {
            row(&mut body, &name, e, false);
        }
        body.push_str(TABLE_END);
        let qs = filter.map(|f| format!("&q={}", seg(f))).unwrap_or_default();
        body.push_str(&ui::pager(page_no, pages, |p| format!("/area/{}?page={p}{qs}", seg(&name))));
    }
    let sub = format!(
        "{} {}, {} new",
        ui::count(total),
        if filter.is_some() { "matching" } else { "messages" },
        ui::count(unread)
    );
    let title = if own { "My mail" } else { name.as_str() };
    let crumbs = if own { String::new() } else { "<a href=\"/\">Areas</a>".to_string() };
    ui::render(
        &web,
        Some(&me),
        &Page::new(title, nav).sub(sub).actions(actions).crumbs(crumbs),
        &body,
    )
    .into_response()
}

pub(crate) async fn read_all(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let id = match readable(&web, &me, &name).await {
        Ok(Some(id)) => id,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such area").into_response(),
        Err(r) => return r,
    };
    // What this user sees: held messages are hidden from all but sysops, and
    // stay unread until they can be seen (F35).
    let (uid, held_too) = (me.user_id, me.sysop);
    match web.store(move |s| s.transaction(|tx| tx.mark_visible_read(uid, id, held_too))).await {
        Ok(_) => {
            Redirect::to(&format!("/area/{}", seg(&name.to_ascii_lowercase()))).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub(crate) struct SearchQuery {
    #[serde(default)]
    q: String,
}

pub(crate) async fn search(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let text = q.q.trim().to_string();
    let mut body = format!(
        "<div class=\"toolbar\"><form method=\"get\" action=\"/search\" role=\"search\">\
         <input type=\"search\" name=\"q\" value=\"{}\" size=\"40\" autofocus placeholder=\"Subject, from, or to\" \
         aria-label=\"Search\"> <button class=\"primary\">Search</button></form></div>",
        esc(&text)
    );
    let page =
        Page::new("Search", Nav::Search).sub("Every area you can read, newest first.".into());
    if text.is_empty() {
        return ui::render(&web, Some(&me), &page, &body).into_response();
    }
    let (uid, sysop, no_read, mine) =
        (me.user_id, me.sysop, me.no_read, me.login.to_ascii_lowercase());
    let t = text.clone();
    // The newest matches only, chosen and counted in the database (F96).
    let found = web
        .read_store(move |s| {
            let areas = s.areas(uid)?;
            let visible: Vec<i64> = areas
                .iter()
                .filter(|a| sysop || a.name == mine || (a.kind == AreaKind::Public && !no_read))
                .map(|a| a.id)
                .collect();
            let (hits, total) = s.search(uid, &visible, sysop, &t, SEARCH_LIMIT as i64)?;
            let named = hits
                .into_iter()
                .map(|(area, e)| {
                    let name = areas.iter().find(|a| a.id == area).map(|a| a.name.clone());
                    (name.unwrap_or_default(), e)
                })
                .collect::<Vec<_>>();
            Ok((named, total))
        })
        .await;
    let (hits, total) = match found {
        Ok(h) => h,
        Err(r) => return r,
    };
    let _ = write!(
        body,
        "<p class=\"muted\">{total} found{}.</p>",
        if total as usize > SEARCH_LIMIT {
            format!(", the newest {SEARCH_LIMIT} shown")
        } else {
            String::new()
        }
    );
    if !hits.is_empty() {
        body.push_str(&table_head(true));
        for (area, e) in hits.iter().take(SEARCH_LIMIT) {
            row(&mut body, area, e, true);
        }
        body.push_str(TABLE_END);
    }
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// Whether `me` may kill a message in `area` from `from`, as at the BBS.
fn may_kill(me: &Login, area: &str, from: Option<&str>) -> bool {
    me.sysop
        || area.eq_ignore_ascii_case(&me.login)
        || ferrite_mailbox::access::sender(from) == me.login.to_ascii_lowercase()
}

pub(crate) async fn read(
    State(web): State<Web>,
    headers: HeaderMap,
    Path((name, n)): Path<(String, i64)>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let name = name.to_ascii_lowercase();
    let id = match readable(&web, &me, &name).await {
        Ok(Some(id)) => id,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such area").into_response(),
        Err(r) => return r,
    };
    let (uid, sysop) = (me.user_id, me.sysop);
    let got = match web
        .read_store(move |s| {
            let m = s.read_message(id, n, uid)?;
            // Neighbors, for previous and next links.
            let list: Vec<i64> = s
                .list_area(id, uid)?
                .into_iter()
                .filter(|e| e.held.is_none() || sysop)
                .map(|e| e.uid)
                .collect();
            let pos = list.iter().position(|&u| u == n);
            let prev = pos.and_then(|p| p.checked_sub(1)).map(|p| list[p]);
            let next = pos.and_then(|p| list.get(p + 1).copied());
            Ok((m, prev, next))
        })
        .await
    {
        Ok(g) => g,
        Err(r) => return r,
    };
    let (got, prev, next) = got;
    let Some((e, raw)) = got.filter(|(e, _)| e.held.is_none() || me.sysop) else {
        return (StatusCode::NOT_FOUND, "no such message").into_response();
    };
    let _ = web.store(move |s| s.transaction(|tx| tx.mark_read(uid, id, n))).await;
    // The body to read; the header, which the facts above sum up, folded
    // away below it.
    let body_bytes = ferrite_core::message::body_of(&raw.raw);
    let text = ferrite_core::message::decode_text(body_bytes);
    let head = ferrite_core::message::decode_text(&raw.raw[..raw.raw.len() - body_bytes.len()])
        .trim_end()
        .to_string();
    // Every action a button, the ones that only go somewhere too (a GET
    // form), so they look and work alike.
    let mut actions = String::from("<div class=\"actions\">");
    if let Some(p) = prev {
        actions.push_str(&ui::go(&format!("/area/{}/{p}", seg(&name)), "&larr; Previous", ""));
    }
    if let Some(x) = next {
        actions.push_str(&ui::go(&format!("/area/{}/{x}", seg(&name)), "Next &rarr;", ""));
    }
    if me.can_send {
        let subject = e.subject.as_deref().unwrap_or("");
        let subject = if subject.to_ascii_lowercase().starts_with("re:") {
            subject.to_string()
        } else {
            format!("Re: {subject}")
        };
        // A bulletin's reply goes to the same area and distribution; personal
        // mail goes back to its sender.
        let (kind, to) = match e.kind {
            Some('B') => ("B", e.to_addr.clone().unwrap_or_default()),
            _ => ("P", e.from_addr.clone().unwrap_or_default()),
        };
        let _ = write!(
            actions,
            "<form method=\"get\" action=\"/post\"><input type=\"hidden\" name=\"kind\" value=\"{kind}\">\
             <input type=\"hidden\" name=\"to\" value=\"{}\"><input type=\"hidden\" name=\"subject\" value=\"{}\">\
             <button class=\"primary\">Reply</button></form>",
            esc(&to),
            esc(&subject)
        );
    }
    // A held message: released here as from the hold queue, then back to
    // its area.
    if e.held.is_some() && me.sysop {
        let _ = write!(
            actions,
            "<form method=\"post\" action=\"/sysop/held\"><input type=\"hidden\" name=\"pick\" value=\"{id}:{n}\">\
             <input type=\"hidden\" name=\"back\" value=\"{}\"><button name=\"action\" value=\"release\">Release</button></form>",
            esc(&name)
        );
    }
    if may_kill(&me, &name, e.from_addr.as_deref()) {
        let _ = write!(
            actions,
            "<form method=\"post\" action=\"/area/{}/{n}/kill\"><button class=\"danger\">Kill</button></form>",
            seg(&name)
        );
    }
    actions.push_str(&ui::go(
        &format!("/area/{}", seg(&name)),
        &format!("Back to {}", esc(&name)),
        "",
    ));
    actions.push_str("</div>");
    let kind = match e.kind {
        Some('B') => "Bulletin",
        Some('T') => "NTS traffic",
        Some('P') => "Personal",
        _ => "",
    };
    let mut facts = format!(
        "<dl class=\"msg-head\"><dt>From</dt><dd>{}</dd><dt>To</dt><dd>{}</dd><dt>Date</dt><dd>{}</dd>",
        esc(e.from_addr.as_deref().unwrap_or("")),
        esc(e.to_addr.as_deref().unwrap_or("")),
        date(&e),
    );
    if !kind.is_empty() {
        let _ = write!(facts, "<dt>Type</dt><dd>{kind}</dd>");
    }
    let _ =
        write!(facts, "<dt>BID</dt><dd><code>{}</code></dd>", esc(e.bid.as_deref().unwrap_or("")));
    if let Some(h) = e.held.as_deref() {
        let _ = write!(facts, "<dt>Held</dt><dd>{}</dd>", ui::status("warning", h));
    }
    facts.push_str("</dl>");
    let headers = if head.is_empty() {
        String::new()
    } else {
        format!(
            "<details class=\"section\"><summary>Headers</summary><pre class=\"body section\">{}</pre></details>",
            esc(&head)
        )
    };
    let body = format!(
        "{actions}<section class=\"card section\">{facts}</section>\
         <section class=\"section\"><pre class=\"body\">{}</pre></section>{headers}",
        esc(&text),
    );
    let title = e.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)");
    let own = name.eq_ignore_ascii_case(&me.login);
    let crumbs = if own {
        format!("<a href=\"/area/{}\">My mail</a> / #{n}", seg(&name))
    } else {
        format!(
            "<a href=\"/\">Areas</a> / <a href=\"/area/{0}\">{1}</a> / #{n}",
            seg(&name),
            esc(&name)
        )
    };
    let nav = if own { Nav::MyMail } else { Nav::Areas };
    ui::render(&web, Some(&me), &Page::new(title, nav).crumbs(crumbs).narrow(), &body)
        .into_response()
}

pub(crate) async fn kill(
    State(web): State<Web>,
    headers: HeaderMap,
    Path((name, n)): Path<(String, i64)>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let name = name.to_ascii_lowercase();
    let id = match readable(&web, &me, &name).await {
        Ok(Some(id)) => id,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such area").into_response(),
        Err(r) => return r,
    };
    let uid = me.user_id;
    let found = match web.read_store(move |s| s.read_message(id, n, uid)).await {
        Ok(f) => f,
        Err(r) => return r,
    };
    let Some((e, _)) = found.filter(|(e, _)| e.held.is_none() || me.sysop) else {
        return (StatusCode::NOT_FOUND, "no such message").into_response();
    };
    if !may_kill(&me, &name, e.from_addr.as_deref()) {
        return (StatusCode::FORBIDDEN, "that message isn't yours to kill").into_response();
    }
    match web.store(move |s| s.transaction(|tx| tx.kill_withdrawing(id, n))).await {
        Ok(withdrawn) => {
            tracing::info!(
                event = "web.killed", user = %me.login, area = %name, messages = n, "web: killed",
            );
            if let Some(w) = withdrawn.filter(|w| !w.is_empty()) {
                tracing::info!(
                    event = "web.forward_withdrawn", user = %me.login, message_id = e.message_id,
                    withdrawn = %ferrite_core::LogList(&w.stopped),
                    in_flight = %ferrite_core::LogList(&w.in_flight), reason = "kill",
                    "web: deliveries that hadn't gone taken back",
                );
            }
            Redirect::to(&format!("/area/{}", seg(&name))).into_response()
        }
        Err(r) => r,
    }
}

/// Whether `me` may see (and stop) message `id` from Sent: one they sent,
/// or any, for the sysop. Its list entry if they sent it.
async fn sent_by_me(web: &Web, me: &Login, id: i64) -> Result<Option<ListEntry>, Response> {
    let (uid, login) = (me.user_id, me.login.clone());
    let mine = web.read_store(move |s| s.sent_by(uid, &login)).await?;
    Ok(mine.into_iter().find(|e| e.uid == id))
}

/// Sent: what this user sent, from anywhere (the web, the BBS, NNTP,
/// email), newest first, with where each went; as `SENT` at the BBS and
/// IMAP's Sent folder.
pub(crate) async fn sent_list(State(web): State<Web>, headers: HeaderMap) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let (uid, login) = (me.user_id, me.login.clone());
    let got = web
        .read_store(move |s| {
            let latest: Vec<ListEntry> =
                s.sent_by(uid, &login)?.into_iter().rev().take(50).collect();
            let wheres =
                latest.iter().map(|e| s.sent_where(e.uid)).collect::<Result<Vec<_>, _>>()?;
            Ok((latest, wheres))
        })
        .await;
    let (latest, wheres) = match got {
        Ok(g) => g,
        Err(r) => return r,
    };
    let page = Page::new("Sent", Nav::Sent)
        .sub("What you sent, from anywhere, and where each went: the latest 50.".into());
    if latest.is_empty() {
        return ui::render(
            &web,
            Some(&me),
            &page,
            "<div class=\"card\"><p class=\"empty\">You haven't sent anything from here.</p></div>",
        )
        .into_response();
    }
    let mut body = String::from(
        "<div class=\"card flush\"><div class=\"table-wrap\"><table><thead><tr><th class=\"num\">#</th>\
         <th>Subject</th><th>To</th><th>Date</th><th>Where</th></tr></thead><tbody>",
    );
    for (e, (filed, deliveries)) in latest.iter().zip(&wheres) {
        let _ = write!(
            body,
            "<tr><td class=\"num\"><a href=\"/sent/{id}\">{id}</a></td>\
             <td class=\"wrap\"><a class=\"subject-link\" href=\"/sent/{id}\">{}</a></td><td>{}</td>\
             <td class=\"nowrap muted\">{}</td><td class=\"wrap\">{}</td></tr>",
            esc(e.subject.as_deref().unwrap_or("(no subject)")),
            esc(e.to_addr.as_deref().unwrap_or("")),
            date(e),
            esc(&ferrite_mailbox::session::sent_where(&me.login, filed, deliveries)),
            id = e.uid,
        );
    }
    body.push_str(TABLE_END);
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// One sent message: where it went, and a button to stop what hasn't gone.
pub(crate) async fn sent_one(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let e = match sent_by_me(&web, &me, id).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return (StatusCode::NOT_FOUND, "you haven't sent that message").into_response();
        }
        Err(r) => return r,
    };
    let got = web.read_store(move |s| Ok((s.message_raw(id)?, s.sent_where(id)?))).await;
    let (raw, (filed, deliveries)) = match got {
        Ok((Some(raw), w)) => (raw, w),
        Ok((None, _)) => return (StatusCode::NOT_FOUND, "no such message").into_response(),
        Err(r) => return r,
    };
    let unsent = deliveries
        .iter()
        .any(|d| d.in_flight || matches!(d.state.as_str(), "pending" | "deferred" | "held"));
    let mut actions = String::from("<div class=\"actions\">");
    if unsent {
        let _ = write!(
            actions,
            "<form method=\"post\" action=\"/sent/{id}/withdraw\"><button class=\"danger\">Stop sending</button></form>"
        );
    }
    actions.push_str(&ui::go("/sent", "Back to Sent", ""));
    actions.push_str("</div>");
    let body = format!(
        "{actions}<section class=\"card section\"><dl class=\"msg-head\"><dt>To</dt><dd>{}</dd>\
         <dt>Date</dt><dd>{}</dd><dt>BID</dt><dd><code>{}</code></dd><dt>Where</dt><dd>{}</dd></dl></section>\
         <section class=\"section\"><pre class=\"body\">{}</pre></section>",
        esc(e.to_addr.as_deref().unwrap_or("")),
        date(&e),
        esc(e.bid.as_deref().unwrap_or("")),
        esc(&ferrite_mailbox::session::sent_where(&me.login, &filed, &deliveries)),
        esc(&ferrite_core::message::decode_text(ferrite_core::message::body_of(&raw))),
    );
    let title = e.subject.as_deref().unwrap_or("(no subject)");
    let page = Page::new(title, Nav::Sent).crumbs("<a href=\"/sent\">Sent</a>".into()).narrow();
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// Stop sending: what hasn't gone of a message this user sent is taken
/// back, as `KS` at the BBS. The sysop may stop anyone's.
pub(crate) async fn sent_withdraw(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let mine = match sent_by_me(&web, &me, id).await {
        Ok(found) => found.is_some(),
        Err(r) => return r,
    };
    if !mine && !me.sysop {
        return (StatusCode::NOT_FOUND, "you haven't sent that message").into_response();
    }
    match web.store(move |s| s.transaction(|tx| tx.withdraw_unsent(id))).await {
        Ok(withdrawn) => {
            if !withdrawn.is_empty() {
                tracing::info!(
                    event = "web.forward_withdrawn", user = %me.login, message_id = id,
                    withdrawn = %ferrite_core::LogList(&withdrawn.stopped),
                    in_flight = %ferrite_core::LogList(&withdrawn.in_flight), reason = "stop",
                    "web: deliveries that hadn't gone taken back",
                );
            }
            Redirect::to(&format!("/sent/{id}")).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct Prefill {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    subject: String,
}

pub(crate) async fn post_form(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(f): Query<Prefill>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let page = Page::new("Send a message", Nav::Send).narrow();
    if !me.can_send {
        return ui::render(
            &web,
            Some(&me),
            &page,
            "<div class=\"card\"><p class=\"empty\">This account can't send messages.</p></div>",
        )
        .into_response();
    }
    let option = |v: &str, label: &str| {
        let sel = if f.kind.eq_ignore_ascii_case(v) { " selected" } else { "" };
        format!("<option value=\"{v}\"{sel}>{label}</option>")
    };
    let body = format!(
        "<form class=\"card form wide\" method=\"post\" action=\"/post\">\
         <div class=\"field-row\"><label class=\"field\"><span>Type</span><select name=\"kind\">{}{}{}</select></label>\
         <label class=\"field\"><span>To</span><input name=\"to\" value=\"{}\" required placeholder=\"q3def@q2xyz or tech@ww\" \
         spellcheck=\"false\"></label></div>\
         <label class=\"field\"><span>Subject</span><input name=\"subject\" value=\"{}\"></label>\
         <label class=\"field\"><span>Message</span><textarea name=\"body\" rows=\"16\" cols=\"80\"{}></textarea>\
         <span class=\"hint\">Plain text. Keep lines under 80 characters for packet readers.</span></label>\
         <div class=\"actions\"><button class=\"primary\">Send</button></div></form>",
        option("P", "Personal"),
        option("B", "Bulletin"),
        option("T", "NTS traffic"),
        esc(&f.to),
        esc(&f.subject),
        if f.to.is_empty() { "" } else { " autofocus" }
    );
    ui::render(&web, Some(&me), &page, &body).into_response()
}

#[derive(Deserialize)]
pub(crate) struct PostForm {
    kind: String,
    to: String,
    subject: String,
    body: String,
}

pub(crate) async fn post_submit(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<PostForm>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    if !me.can_send {
        return (StatusCode::FORBIDDEN, "this account can't send").into_response();
    }
    let Some(kind) = f.kind.chars().next().and_then(MessageType::from_letter) else {
        return (StatusCode::BAD_REQUEST, "bad type").into_response();
    };
    let page = Page::new("Send a message", Nav::Send).narrow();
    let to = f.to.trim().to_ascii_lowercase();
    if to.is_empty() {
        return ui::render(
            &web,
            Some(&me),
            &page,
            "<p class=\"alert\">Who to? Go back and fill in To.</p>",
        )
        .into_response();
    }
    let body: Vec<u8> = f.body.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes();
    let from = web.mailbox.sender_address(&me.login);
    // The rules as they are now, at submission (A32.1).
    let (rules, subject, origin) =
        (web.mailbox.post_rules(), f.subject, format!("web:{}", me.login));
    let result = web
        .mailbox
        .store
        .call(move |s| {
            rules.post(
                s,
                &Post {
                    kind,
                    to: &to,
                    from: &from,
                    subject: &subject,
                    body: &body,
                    bid: None,
                    origin: &origin,
                    received_from: None,
                    raw: None,
                    received: None,
                    force_hold: None,
                    date_sent: None,
                },
            )
        })
        .await;
    let msg = match result {
        Ok(Ok(p)) => format!(
            "<p class=\"notice\">Message queued, BID <code>{}</code>.</p><div class=\"actions\">{}{}</div>",
            esc(&p.bid),
            ui::go("/post", "Send another", "primary"),
            ui::go("/sent", "Sent", "")
        ),
        Ok(Err(e)) => format!("<p class=\"alert\">Not sent: {}</p>", esc(&e.to_string())),
        Err(_) => "<p class=\"alert\">Not sent: store unavailable.</p>".into(),
    };
    ui::render(&web, Some(&me), &page, &msg).into_response()
}
