//! Sysop pages: accounts and their roles, the forwarding queue, and the
//! hold queue.

use std::fmt::Write as _;

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use crate::ui::{self, Nav, Page};
use crate::{Web, esc, seg};

/// The roles an account can have, as `ferrite-bbs user roles` takes them.
use ferrite_mailbox::auth::ROLES;

pub(crate) async fn users(State(web): State<Web>, headers: HeaderMap) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let users = match web.read_store(|s| s.users()).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut body = format!(
        "<p>{} accounts. Roles: {}. A login opens its account: name, home BBS, email, and the \
         rest. New accounts: <code>ferrite-bbs user add</code>.</p><div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Login</th>\
         <th>Name</th><th>Home BBS</th><th>Last login</th><th>Roles</th></tr>",
        users.len(),
        ROLES.join(", ")
    );
    for u in &users {
        let last = u
            .last_login_at
            .and_then(|t| jiff::Timestamp::from_second(t).ok())
            .map(|t| t.strftime("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let _ = write!(
            body,
            "<tr><td><a href=\"/sysop/users/{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td>\
             <form method=\"post\" action=\"/sysop/users\"><input type=\"hidden\" name=\"login\" value=\"{}\">\
             <input name=\"roles\" value=\"{}\" size=\"24\"> <button>Save</button></form></td></tr>",
            seg(&u.login.to_ascii_lowercase()),
            esc(&u.login),
            esc(u.name.as_deref().unwrap_or("")),
            esc(u.home_bbs.as_deref().unwrap_or("")),
            last,
            esc(&u.login),
            esc(&u.roles)
        );
    }
    body.push_str("</table></div></div><dl class=\"roles section\">");
    for (role, meaning) in ferrite_mailbox::auth::ROLE_MEANINGS {
        let _ = write!(body, "<dt>{role}</dt><dd>{meaning}</dd>");
    }
    body.push_str(
        "</dl><p>A change applies to the account's open sessions at their next command, on every interface; a disabled account's sessions end there.</p>",
    );
    ui::render(&web, Some(&me), &Page::new("Users", Nav::Users), &body).into_response()
}

#[derive(Deserialize)]
pub(crate) struct RolesForm {
    login: String,
    roles: String,
}

pub(crate) async fn set_roles(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<RolesForm>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    // Parsed as every interface parses roles (F110).
    let roles = match ferrite_mailbox::auth::parse_roles(&f.roles) {
        Ok(r) => r,
        Err(e) => {
            let body = format!("<p class=\"alert\">Not changed: {}.</p>", esc(&e));
            let page = Page::new("Users", Nav::Users);
            return (StatusCode::BAD_REQUEST, ui::render(&web, Some(&me), &page, &body))
                .into_response();
        }
    };
    let login = f.login.trim().to_uppercase();
    if login.eq_ignore_ascii_case(&me.login) && !roles.split(',').any(|r| r == "sysop") {
        let body = "<p class=\"alert\">That would take away your own sysop role. Use another sysop \
                    account, or <code>ferrite-bbs user roles</code>.</p>";
        let page = Page::new("Users", Nav::Users);
        return (StatusCode::BAD_REQUEST, ui::render(&web, Some(&me), &page, body)).into_response();
    }
    let (l, r) = (login.clone(), roles.clone());
    let changed = web
        .store(move |s| {
            let Some(u) = s.user_by_login(&l)? else { return Ok(None) };
            s.transaction(|tx| tx.set_roles(u.id, &r))?;
            Ok(Some(u.id))
        })
        .await;
    match changed {
        Ok(Some(id)) => {
            web.refresh_sessions(id, &roles);
            tracing::info!(
                event = "web.roles_changed", user = %me.login, account = %login, roles = %roles,
                "web: roles changed",
            );
            Redirect::to("/sysop/users").into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "no such user").into_response(),
        Err(r) => r,
    }
}

/// What a save said, by code: fixed texts, so nothing from the request is
/// shown back.
fn account_notice(code: &str) -> &'static str {
    match code {
        "saved" => "Saved.",
        "home-bad" => ferrite_mailbox::wp::HOME_HELP,
        "lines-bad" => "Lines per page is a number (0 for no paging), or blank for automatic.",
        "roles-bad" => "Those roles aren't understood; nothing was saved.",
        "self-sysop" => "That would take away your own sysop role; nothing was saved.",
        "short" => "A password needs at least 6 characters; nothing was saved.",
        _ => "",
    }
}

#[derive(Deserialize)]
pub(crate) struct AccountNotice {
    #[serde(default)]
    done: String,
}

/// One account, for the sysop to change: name, home BBS, email, expert
/// mode, lines per page, roles, and a new password.
pub(crate) async fn account(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(login): Path<String>,
    Query(q): Query<AccountNotice>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let l = login.to_uppercase();
    let user = match web.read_store(move |s| s.user_by_login(&l)).await {
        Ok(Some(u)) => u,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such user").into_response(),
        Err(r) => return r,
    };
    let mut body = String::new();
    let n = account_notice(&q.done);
    if !n.is_empty() {
        let _ = write!(body, "<p class=\"notice\">{}</p>", esc(n));
    }
    let lines = user.page_lines.map(|n| n.to_string()).unwrap_or_default();
    let _ = write!(
        body,
        "<form class=\"card form\" method=\"post\" action=\"/sysop/users/{}\">\
         <div class=\"field-row\"><label class=\"field\"><span>Name</span><input name=\"name\" value=\"{}\"></label>\
         <label class=\"field\"><span>Email</span><input name=\"email\" value=\"{}\"></label></div>\
         <label class=\"field\"><span>Home BBS</span><input name=\"home_bbs\" value=\"{}\" placeholder=\"Q2XYZ.#NJ.USA.NOAM\" \
         spellcheck=\"false\"></label>\
         <div class=\"field-row\"><label class=\"field\"><span>Lines per page</span><input name=\"page_lines\" value=\"{}\" \
         placeholder=\"auto\"><span class=\"hint\">Blank: automatic; 0: no paging.</span></label>\
         <label class=\"field\"><span>Roles</span><input name=\"roles\" value=\"{}\" spellcheck=\"false\">\
         <span class=\"hint\">{}</span></label></div>\
         <div class=\"checks\"><label><input type=\"checkbox\" name=\"expert\" value=\"1\"{}> Expert mode at the BBS prompt</label></div>\
         <label class=\"field\"><span>New password</span><input type=\"password\" name=\"password\" autocomplete=\"new-password\">\
         <span class=\"hint\">Blank: unchanged.</span></label>\
         <div class=\"actions\"><button class=\"primary\">Save</button></div></form>",
        seg(&user.login),
        esc(user.name.as_deref().unwrap_or("")),
        esc(user.email.as_deref().unwrap_or("")),
        esc(user.home_bbs.as_deref().unwrap_or("")),
        esc(&lines),
        esc(&user.roles),
        ROLES.join(", "),
        if user.expert { " checked" } else { "" },
    );
    let actions = format!(
        "{}{}",
        ui::go(&format!("/area/{}", seg(&user.login.to_ascii_lowercase())), "Mailbox", ""),
        ui::go("/sysop/users", "Back to users", "")
    );
    let last = user.last_login_at.map_or("never".to_string(), ui::utc);
    let page = Page::new(&user.login, Nav::Users)
        .crumbs("<a href=\"/sysop/users\">Users</a>".into())
        .sub(format!("Last login {}", esc(&last)))
        .actions(actions)
        .narrow();
    ui::render(&web, Some(&me), &page, &body).into_response()
}

#[derive(Deserialize)]
pub(crate) struct AccountForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    home_bbs: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    expert: Option<String>,
    #[serde(default)]
    page_lines: String,
    #[serde(default)]
    roles: String,
    #[serde(default)]
    password: String,
}

/// Saves an account's fields, all or none: a blank field clears it (the
/// password excepted: blank leaves it), a home BBS must be one the network
/// can read, and roles are checked as everywhere else.
pub(crate) async fn save_account(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(login): Path<String>,
    Form(f): Form<AccountForm>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let login = login.to_uppercase();
    let back = |code: &str| {
        Redirect::to(&format!("/sysop/users/{}?done={code}", seg(&login))).into_response()
    };
    let home = match f.home_bbs.trim() {
        "" => String::new(),
        h => match ferrite_mailbox::wp::home_address(h) {
            Some(h) => h,
            None => return back("home-bad"),
        },
    };
    let lines = match f.page_lines.trim() {
        "" => None,
        n => match n.parse::<u16>() {
            Ok(n) => Some(i64::from(n)),
            Err(_) => return back("lines-bad"),
        },
    };
    let Ok(roles) = ferrite_mailbox::auth::parse_roles(&f.roles) else {
        return back("roles-bad");
    };
    if login.eq_ignore_ascii_case(&me.login) && !roles.split(',').any(|r| r == "sysop") {
        return back("self-sysop");
    }
    let password = f.password;
    let hash = if password.is_empty() {
        None
    } else if password.chars().count() < 6 {
        return back("short");
    } else {
        match tokio::task::spawn_blocking(move || ferrite_store::auth::hash_password(&password))
            .await
        {
            Ok(Ok(h)) => Some(h),
            _ => return (StatusCode::INTERNAL_SERVER_ERROR, "couldn't hash").into_response(),
        }
    };
    let (name, email, expert) =
        (f.name.trim().to_string(), f.email.trim().to_string(), f.expert.is_some());
    let (l, r) = (login.clone(), roles.clone());
    let saved = web
        .store(move |s| {
            let Some(u) = s.user_by_login(&l)? else { return Ok(None) };
            // What changes, in words, for the log.
            let mut changed = Vec::new();
            let differs = |was: &Option<String>, now: &str| was.as_deref().unwrap_or("") != now;
            if differs(&u.name, &name) {
                changed.push("name");
            }
            if differs(&u.home_bbs, &home) {
                changed.push("home BBS");
            }
            if differs(&u.email, &email) {
                changed.push("email");
            }
            if u.expert != expert {
                changed.push("expert mode");
            }
            if u.page_lines != lines {
                changed.push("lines per page");
            }
            if u.roles != r {
                changed.push("roles");
            }
            if hash.is_some() {
                changed.push("password");
            }
            s.transaction(|tx| {
                tx.update_profile(u.id, Some(&name), Some(&home), Some(&email), Some(expert))?;
                tx.set_page_lines(u.id, lines)?;
                tx.set_roles(u.id, &r)?;
                if let Some(h) = &hash {
                    tx.set_password_hash(u.id, h)?;
                }
                Ok(())
            })?;
            Ok(Some((u.id, changed.join(", "))))
        })
        .await;
    match saved {
        Ok(Some((id, change))) => {
            web.refresh_sessions(id, &roles);
            if !change.is_empty() {
                tracing::info!(
                    event = "web.account_changed", user = %me.login, account = %login, %change,
                    "web: account changed",
                );
            }
            back("saved")
        }
        Ok(None) => (StatusCode::NOT_FOUND, "no such user").into_response(),
        Err(r) => r,
    }
}

pub(crate) async fn queue(State(web): State<Web>, headers: HeaderMap) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let (counts, listing, held, unresolved, declined) = match web
        .read_store(|s| {
            Ok((
                s.forward_counts()?,
                s.forward_listing(None, LISTED)?,
                s.held_messages()?.len(),
                s.forward_unresolved(ferrite_routing::SMTP_QUEUE)?,
                s.forward_declined(DECLINED_LISTED)?,
            ))
        })
        .await
    {
        Ok(x) => x,
        Err(r) => return r,
    };
    let mut body = String::new();
    if counts.is_empty() {
        body.push_str("<p>Nothing is waiting to be forwarded.</p>");
    } else {
        body.push_str("<div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Partner</th><th>Waiting</th></tr>");
        for (partner, n) in &counts {
            let _ = write!(body, "<tr><td>{}</td><td>{n}</td></tr>", esc(partner));
        }
        body.push_str(
            "</table></div></div><p>To forward now: <code>ferrite-bbs forward kick</code>.</p>",
        );
        body.push_str(&listing_table(&listing));
        let total: i64 = counts.iter().map(|(_, n)| n).sum();
        if total > listing.len() as i64 {
            let _ = write!(body, "<p>The first {} of {total} are shown.</p>", listing.len());
        }
    }
    let _ = write!(body, "<p><a href=\"/sysop/held\">{held} held</a> for review.</p>");
    // Personal mail and traffic a partner said no to: it has them, or won't
    // take them, and B1 doesn't say which. Bulletins aren't listed.
    if !declined.is_empty() {
        body.push_str(
            "<h2>Personal mail and traffic a partner declined</h2>             <div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Partner</th><th>#</th><th>Type</th><th>To</th><th>From</th>             <th>Subject</th><th>BID</th><th>Declined</th></tr>",
        );
        for l in &declined {
            let subject = l.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)");
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{id}</td><td>{}</td><td>{}</td><td>{}</td>                 <td><a href=\"/sysop/queue/{id}\">{}</a></td><td>{}</td><td>{}</td></tr>",
                esc(&l.partner),
                l.kind.map(String::from).unwrap_or_default(),
                esc(l.to()),
                esc(l.from_addr.as_deref().unwrap_or("")),
                esc(subject),
                esc(l.bid.as_deref().unwrap_or("")),
                when(Some(l.updated_at)),
                id = l.message_id,
            );
        }
        body.push_str(
            "</table></div></div><p>The partner may have these already, or refused them (too large, say). To offer one again: <code>ferrite-bbs forward requeue N --queue PARTNER</code>.</p>",
        );
    }
    // Internet mail whose outcome nobody confirmed (F120): kept apart from
    // what a peer refused, since the far end may have these.
    if !unresolved.is_empty() {
        body.push_str(
            "<h2>Internet mail with an unconfirmed outcome</h2>\
             <div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Message</th><th>To</th><th>State</th><th>What happened</th></tr>",
        );
        for u in &unresolved {
            let what = match (u.in_flight, u.state.as_str(), &u.unconfirmed) {
                (true, _, Some(w)) => format!("in flight. Earlier attempt: {w}"),
                (true, _, None) => "in flight".into(),
                (false, "offered", Some(w)) => {
                    format!("stopped mid-delivery. Earlier attempt: {w}")
                }
                (false, "offered", None) => {
                    "stopped mid-delivery; not retried until requeued".into()
                }
                (_, _, Some(w)) => w.clone(),
                (_, _, None) => "outcome unknown".into(),
            };
            let _ = write!(
                body,
                "<tr><td>{} {}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                u.message_id,
                esc(&u.msgid),
                esc(&u.address),
                esc(&u.state),
                esc(&what)
            );
        }
        body.push_str(
            "</table></div></div><p>The far end may already have these. \
             <code>ferrite-bbs forward unresolved</code> lists them with what to do.</p>",
        );
    }
    let page = Page::new("Forward queue", Nav::Queue)
        .sub("Mail waiting for each partner, and what needs a look.".into());
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// How many waiting deliveries the queue page lists.
const LISTED: i64 = 500;

/// How many declined deliveries it lists, most recent first.
const DECLINED_LISTED: i64 = 100;

fn when(t: Option<i64>) -> String {
    t.and_then(|t| jiff::Timestamp::from_second(t).ok())
        .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// When a waiting delivery goes next.
fn next_try(l: &ferrite_store::QueueListing) -> String {
    match (l.state.as_str(), l.next_attempt_at) {
        ("deferred", Some(t)) => format!("after {}", when(Some(t))),
        _ => "next round".into(),
    }
}

/// The waiting deliveries, each linking to its message.
fn listing_table(listing: &[ferrite_store::QueueListing]) -> String {
    let mut t = String::from(
        "<div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Partner</th><th>#</th><th>Type</th><th>To</th><th>From</th>         <th>Subject</th><th>BID</th><th>Size</th><th>Received</th><th>Tries</th>         <th>Next</th></tr>",
    );
    for l in listing {
        let subject = l.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)");
        let _ = write!(
            t,
            "<tr><td>{}</td><td>{id}</td><td>{}</td><td>{}</td><td>{}</td>             <td><a href=\"/sysop/queue/{id}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td>             <td>{}</td><td>{}</td></tr>",
            esc(&l.partner),
            l.kind.map(String::from).unwrap_or_default(),
            esc(l.to()),
            esc(l.from_addr.as_deref().unwrap_or("")),
            esc(subject),
            esc(l.bid.as_deref().unwrap_or("")),
            l.size,
            when(l.received_at),
            l.attempts,
            next_try(l),
            id = l.message_id,
        );
    }
    t.push_str("</table></div></div>");
    t
}

/// One queued message: its deliveries in every state, where it's filed,
/// and the message itself.
pub(crate) async fn queued(
    State(web): State<Web>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let (deliveries, raw) =
        match web.read_store(move |s| Ok((s.message_queue(id)?, s.message_raw(id)?))).await {
            Ok(x) => x,
            Err(r) => return r,
        };
    let (Some(first), Some(raw)) = (deliveries.first(), raw) else {
        return (StatusCode::NOT_FOUND, "no such message in the forward queue").into_response();
    };
    let mut body = String::new();
    let _ = write!(
        body,
        "<p>From: {}<br>To: {}<br>BID: {}<br>Received: {}<br>Size: {} bytes<br>{}</p>",
        esc(first.from_addr.as_deref().unwrap_or("")),
        esc(first.to_addr.as_deref().unwrap_or("")),
        esc(first.bid.as_deref().unwrap_or("")),
        when(first.received_at),
        first.size,
        match &first.filed {
            Some((area, uid)) =>
                format!("Filed in <a href=\"/area/{}/{uid}\">{} #{uid}</a>", seg(area), esc(area)),
            None => "Not filed in any area here: it's only passing through.".into(),
        }
    );
    body.push_str(
        "<div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th>Partner</th><th>To</th><th>State</th><th>Tries</th><th>Last change</th>         <th>Next</th></tr>",
    );
    for d in &deliveries {
        let waiting = matches!(d.state.as_str(), "pending" | "deferred");
        // Offered is two things: in flight now, or cut off by a stop, its
        // outcome unknown until the sysop checks and requeues it.
        let state = match (d.state.as_str(), d.in_flight) {
            ("offered", true) => "offered: in flight".to_string(),
            ("offered", false) => "offered: outcome unknown, not retried".to_string(),
            (s, _) => s.to_string(),
        };
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&d.partner),
            esc(d.to()),
            esc(&state),
            d.attempts,
            when(Some(d.updated_at)),
            if waiting { next_try(d) } else { String::new() },
        );
    }
    body.push_str("</table></div></div>");
    let text = ferrite_core::message::decode_text(&raw);
    let _ = write!(body, "<pre class=\"body section\">{}</pre>", esc(&text));
    let title = first.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no subject)");
    let page = Page::new(title, Nav::Queue)
        .crumbs("<a href=\"/sysop/queue\">Forward queue</a>".into())
        .actions(ui::go("/sysop/queue", "Back to the forward queue", ""));
    ui::render(&web, Some(&me), &page, &body).into_response()
}

#[derive(Deserialize, Default)]
pub(crate) struct HeldView {
    /// `all` ticks every box (the pages have no scripts to do it).
    #[serde(default)]
    select: String,
}

pub(crate) async fn held(
    State(web): State<Web>,
    headers: HeaderMap,
    Query(view): Query<HeldView>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let list = match web.read_store(|s| s.held_messages()).await {
        Ok(l) => l,
        Err(r) => return r,
    };
    if list.is_empty() {
        let page = Page::new("Hold queue", Nav::Held);
        let body = "<div class=\"card\"><p class=\"empty\">Nothing is held.</p></div>";
        return ui::render(&web, Some(&me), &page, body).into_response();
    }
    let checked = if view.select == "all" { " checked" } else { "" };
    let mut body = format!(
        "<form method=\"post\" action=\"/sysop/held\"><p>{} held. \
         <button formmethod=\"get\" formaction=\"/sysop/held\" name=\"select\" value=\"all\">Select all</button> \
         <button formmethod=\"get\" formaction=\"/sysop/held\" name=\"select\" value=\"none\">Select none</button> \
         Then <button name=\"action\" value=\"release\">Release</button> \
         <button name=\"action\" value=\"kill\">Kill</button></p>\
         <div class=\"card flush section\"><div class=\"table-wrap\"><table><tr><th></th><th>Area</th><th>#</th><th>Reason</th><th>From</th><th>To</th><th>Subject</th></tr>",
        list.len()
    );
    for (area, area_id, e) in &list {
        let _ = write!(
            body,
            "<tr><td><input type=\"checkbox\" name=\"pick\" value=\"{area_id}:{}\"{checked}></td><td>{}</td><td><a href=\"/area/{}/{}\">{}</a></td>\
             <td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            e.uid,
            esc(area),
            seg(area),
            e.uid,
            e.uid,
            esc(e.held.as_deref().unwrap_or("")),
            esc(e.from_addr.as_deref().unwrap_or("")),
            esc(e.to_addr.as_deref().unwrap_or("")),
            esc(e.subject.as_deref().unwrap_or(""))
        );
    }
    body.push_str("</table></div></div></form>");
    let page = Page::new("Hold queue", Nav::Held)
        .sub("Held for a sysop to release or kill: loops, age, rules, and manual holds.".into());
    ui::render(&web, Some(&me), &page, &body).into_response()
}

pub(crate) async fn held_action(
    State(web): State<Web>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    // A repeated `pick` field doesn't fit a struct; parse the form by hand.
    let mut action = String::new();
    let mut picks = Vec::new();
    // Where to go after: an area (from the message page), if it's a plain
    // name, one a form sends as it is; the hold queue otherwise.
    let mut back = None;
    for pair in body.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = v.replace("%3A", ":").replace("%3a", ":");
        match k {
            "action" => action = v,
            "back" => {
                back = Some(v.to_ascii_lowercase()).filter(|n| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
            }
            "pick" => {
                if let Some((a, u)) = v.split_once(':')
                    && let (Ok(a), Ok(u)) = (a.parse::<i64>(), u.parse::<i64>())
                {
                    picks.push((a, u));
                }
            }
            _ => {}
        }
    }
    let kill = match action.as_str() {
        "kill" => true,
        "release" => false,
        _ => return (StatusCode::BAD_REQUEST, "unknown action").into_response(),
    };
    // What each pick became: (area id, uid, the release, or None if killed),
    // and the imported messages a release routed (as at the BBS).
    let rules = web.mailbox.post_rules();
    let result = web
        .store(move |s| {
            if kill {
                return s
                    .transaction(|tx| {
                        let mut done = Vec::new();
                        for (a, u) in &picks {
                            if tx.kill(*a, *u)? {
                                done.push((*a, *u, None));
                            }
                        }
                        Ok(done)
                    })
                    .map(|done| (done, Default::default()));
            }
            let mut done = Vec::new();
            let (_, routed) = ferrite_mailbox::deliver::release_and_route(s, &rules, |tx| {
                let mut released = Vec::new();
                for (a, u) in &picks {
                    if let Some(r) = tx.release(*a, *u)? {
                        done.push((*a, *u, Some(r)));
                        released.push(r);
                    }
                }
                Ok(released)
            })?;
            Ok((done, routed))
        })
        .await;
    match result {
        Ok((done, routed)) => {
            ferrite_mailbox::deliver::log_routed(&routed);
            // Logged once the transaction has committed: all, or none.
            for (area_id, uid, released) in done {
                match released {
                    None => {
                        tracing::info!(
                            event = "web.held_message_killed", user = %me.login, area_id, uid,
                            "web: held message killed",
                        )
                    }
                    Some(r) => tracing::info!(
                        event = "web.held_message_released", user = %me.login, area_id,
                        message_id = r.message_id, was_uid = r.was_uid, uid = r.uid,
                        "web: held message released",
                    ),
                }
            }
            match back {
                Some(area) => Redirect::to(&format!("/area/{}", seg(&area))).into_response(),
                None => Redirect::to("/sysop/held").into_response(),
            }
        }
        Err(r) => r,
    }
}
