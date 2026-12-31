//! The user's own settings: registration (name, home BBS, expert mode), the
//! password, and SSH keys.

use std::fmt::Write as _;

use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use crate::ui::{self, Nav, Page};
use crate::{Https, Web, esc};

/// Outcome codes shown after a change. Fixed texts, so nothing from the
/// request is reflected into the page.
fn notice(code: &str) -> &'static str {
    match code {
        "profile" => "Registration saved.",
        "home-bad" => ferrite_mailbox::wp::HOME_HELP,
        "password" => "Password changed.",
        "wrong" => "That isn't your current password.",
        "short" => "Use at least 6 characters.",
        "mismatch" => "The new passwords don't match.",
        "key-added" => "Key added.",
        "key-removed" => "Key removed.",
        "key-bad" => "That isn't an Ed25519 public key (ssh-ed25519 AAAA...).",
        "totp-started" => "Scan the code below, then enter the code your app shows.",
        "totp-done" => "One-time codes are set up.",
        "totp-wrong" => "That code doesn't match. Check the phone's clock, or start again.",
        "totp-removed" => "One-time codes removed.",
        "totp-https" => "One-time codes can only be set up over HTTPS.",
        _ => "",
    }
}

#[derive(Deserialize)]
pub(crate) struct Notice {
    #[serde(default)]
    done: String,
}

pub(crate) async fn settings(
    State(web): State<Web>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
    Query(q): Query<Notice>,
) -> Response {
    let https = https.is_some_and(|Extension(Https(h))| h);
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let login = me.login.clone();
    let (user, keys, totp, wp) = match web
        .read_store(move |s| {
            let u = s.user_by_login(&login)?;
            let (keys, totp) = match &u {
                Some(u) => (s.ssh_keys(u.id)?, s.totp(u.id)?),
                None => (Vec::new(), None),
            };
            let wp = s.wp_home(&login)?;
            Ok((u, keys, totp, wp))
        })
        .await
    {
        Ok(x) => x,
        Err(r) => return r,
    };
    let Some(user) = user else { return Redirect::to("/").into_response() };
    let mut body = String::new();
    let n = notice(&q.done);
    if !n.is_empty() {
        let _ = write!(body, "<p class=\"notice\">{}</p>", esc(n));
    }
    // A home BBS White Pages knows is shown, not filled in: saved, it would
    // go out in this station's updates as the user's own.
    let hint = match (&user.home_bbs, wp.as_deref().and_then(ferrite_mailbox::wp::home_address)) {
        (None, Some(h)) => {
            format!(
                "<span class=\"hint\">White Pages lists yours as <code>{}</code>.</span>",
                esc(&h)
            )
        }
        _ => String::new(),
    };
    let _ = write!(
        body,
        "<div class=\"grid two\"><section class=\"card\"><h2>Registration</h2>\
         <form class=\"form\" method=\"post\" action=\"/settings/profile\">\
         <label class=\"field\"><span>Name</span><input name=\"name\" value=\"{}\" autocomplete=\"name\"></label>\
         <label class=\"field\"><span>Home BBS</span><input name=\"home_bbs\" value=\"{}\" placeholder=\"Q2XYZ.#NJ.USA.NOAM\" \
         spellcheck=\"false\">{hint}</label>\
         <div class=\"checks\"><label><input type=\"checkbox\" name=\"expert\" value=\"1\"{}> Expert mode at the BBS prompt \
         (short prompts)</label></div>\
         <div class=\"actions\"><button class=\"primary\">Save</button></div></form></section>",
        esc(user.name.as_deref().unwrap_or("")),
        esc(user.home_bbs.as_deref().unwrap_or("")),
        if user.expert { " checked" } else { "" }
    );
    body.push_str(
        "<section class=\"card\"><h2>Password</h2><form class=\"form\" method=\"post\" action=\"/settings/password\">\
         <label class=\"field\"><span>Current</span><input type=\"password\" name=\"current\" autocomplete=\"current-password\"></label>\
         <label class=\"field\"><span>New</span><input type=\"password\" name=\"new\" autocomplete=\"new-password\"></label>\
         <label class=\"field\"><span>New again</span><input type=\"password\" name=\"again\" autocomplete=\"new-password\"></label>\
         <div class=\"actions\"><button class=\"primary\">Change password</button></div></form></section></div>",
    );
    body.push_str("<section class=\"card section\"><h2>SSH keys</h2>");
    if keys.is_empty() {
        body.push_str(
            "<p class=\"muted\">None yet. With a key you can log in by SSH without a password.</p>",
        );
    } else {
        body.push_str(
            "<div class=\"table-wrap\"><table><thead><tr><th>Fingerprint</th><th></th></tr></thead><tbody>",
        );
        for k in &keys {
            let fp = ferrite_mailbox::auth::ssh_fingerprint(k);
            let _ = write!(
                body,
                "<tr><td><code>{}</code></td><td class=\"num\"><form method=\"post\" action=\"/settings/keys/remove\">\
                 <input type=\"hidden\" name=\"key\" value=\"{}\"><button class=\"danger\">Remove</button></form></td></tr>",
                esc(&fp),
                esc(k)
            );
        }
        body.push_str("</tbody></table></div>");
    }
    body.push_str(
        "<form class=\"form section\" method=\"post\" action=\"/settings/keys/add\"><label class=\"field\">\
         <span>Add a public key</span><textarea name=\"key\" rows=\"3\" cols=\"80\" spellcheck=\"false\"></textarea>\
         <span class=\"hint\">The contents of <code>~/.ssh/id_ed25519.pub</code>.</span></label>\
         <div class=\"actions\"><button>Add key</button></div></form></section>",
    );
    if user.is_sysop() {
        body.push_str(&totp_section(&web, &user.login, totp.as_ref(), https));
    }
    let page =
        Page::new("Settings", Nav::Settings).sub(format!("Your account, {}.", esc(&me.login)));
    ui::render(&web, Some(&me), &page, &body).into_response()
}

/// One-time codes, for a sysop: what's set up, a pending setup's QR code
/// and key (over HTTPS only), and the forms to start, confirm, or remove.
fn totp_section(web: &Web, login: &str, t: Option<&ferrite_store::Totp>, https: bool) -> String {
    use ferrite_mailbox::totp;
    let mut s = String::from(
        "<section class=\"card section\"><h2 id=\"totp\">One-time codes</h2><p>For sysop commands over radio, where a \
         callsign is all there is: at the BBS prompt, <code>SYSOP</code> and the code an \
         authenticator app shows unlock them for that session.</p>",
    );
    let in_use = t.and_then(|t| t.secret.as_ref().and(t.confirmed_at));
    let pending = t.and_then(|t| t.pending.as_deref());
    match in_use {
        Some(at) => {
            let when = jiff::Timestamp::from_second(at)
                .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_default();
            let _ = write!(s, "<p>Set up {when}.</p>");
        }
        None => s.push_str("<p>Not set up: sysop commands are off over radio.</p>"),
    }
    match (pending, https) {
        (Some(secret), true) => {
            let uri = totp::uri(secret, login, &web.mailbox.station.callsign);
            let _ = write!(
                s,
                "<p>Scan this with an authenticator app, or type in the key.</p>{}\
                 <p>Key: <code>{}</code> (time-based, 6 digits, every 30 seconds)</p>\
                 <form method=\"post\" action=\"/settings/totp/confirm\"><p><label>Code from the app \
                 <input name=\"code\" inputmode=\"numeric\" autocomplete=\"one-time-code\" size=\"8\"></label> \
                 <button>Finish setting up</button></p></form>",
                totp::qr_svg(&uri).unwrap_or_default(),
                esc(&totp::grouped(&totp::base32(secret)))
            );
        }
        (_, true) => {
            let label = if in_use.is_some() { "Replace with a new one" } else { "Set up" };
            let _ = write!(
                s,
                "<form method=\"post\" action=\"/settings/totp/new\"><p><button>{label}</button></p></form>"
            );
        }
        (_, false) => s.push_str(
            "<p>Setting up shows a secret, so it's offered only over HTTPS: open this page \
             with <code>https://</code>, or use <code>TOTP</code> at the BBS prompt over SSH.</p>",
        ),
    }
    if in_use.is_some() {
        s.push_str(
            "<form method=\"post\" action=\"/settings/totp/remove\"><p><label>Password \
             <input type=\"password\" name=\"password\" autocomplete=\"current-password\"></label> \
             <button class=\"danger\">Remove</button></p></form>",
        );
    }
    s.push_str("</section>");
    s
}

/// Starts a setup: a new pending secret, shown on the settings page.
pub(crate) async fn totp_new(
    State(web): State<Web>,
    headers: HeaderMap,
    https: Option<Extension<Https>>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    if !https.is_some_and(|Extension(Https(h))| h) {
        return Redirect::to("/settings?done=totp-https").into_response();
    }
    match ferrite_mailbox::totp::begin(&web.mailbox.store, me.user_id).await {
        Ok(_) => {
            tracing::info!(
                event = "web.one_time_code_setup_started", user = %me.login,
                "web: one-time code setup started",
            );
            Redirect::to("/settings?done=totp-started#totp").into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct CodeForm {
    code: String,
}

/// Finishes a setup with a code from the pending secret.
pub(crate) async fn totp_confirm(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<CodeForm>,
) -> Response {
    use ferrite_mailbox::totp::Confirmed;
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    let now = jiff::Timestamp::now().as_second();
    match ferrite_mailbox::totp::confirm(&web.mailbox.store, me.user_id, &f.code, now).await {
        Ok(Confirmed::Done) => {
            tracing::info!(
                event = "web.one_time_codes_set_up", user = %me.login, "web: one-time codes set up",
            );
            Redirect::to("/settings?done=totp-done#totp").into_response()
        }
        Ok(Confirmed::Wrong | Confirmed::NothingPending) => {
            Redirect::to("/settings?done=totp-wrong#totp").into_response()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct RemoveForm {
    password: String,
}

/// Removes the codes, given the account's password.
pub(crate) async fn totp_remove(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<RemoveForm>,
) -> Response {
    let Some(me) = web.session(&headers).await.filter(|m| m.sysop) else {
        return Redirect::to("/").into_response();
    };
    if ferrite_mailbox::auth::verify(&web.mailbox.store, &me.login, &f.password).await.is_none() {
        return Redirect::to("/settings?done=wrong#totp").into_response();
    }
    let id = me.user_id;
    match web.store(move |s| s.transaction(|tx| tx.totp_remove(id))).await {
        Ok(_) => {
            tracing::info!(
                event = "web.one_time_codes_removed", user = %me.login,
                "web: one-time codes removed",
            );
            Redirect::to("/settings?done=totp-removed#totp").into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub(crate) struct ProfileForm {
    name: String,
    home_bbs: String,
    #[serde(default)]
    expert: Option<String>,
}

pub(crate) async fn profile(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<ProfileForm>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    // A field left blank clears it; a home BBS has to be one the network can
    // read, or nothing is saved.
    let name = f.name.trim().to_string();
    let home = match f.home_bbs.trim() {
        "" => String::new(),
        h => match ferrite_mailbox::wp::home_address(h) {
            Some(h) => h,
            None => return Redirect::to("/settings?done=home-bad").into_response(),
        },
    };
    let expert = f.expert.is_some();
    let id = me.user_id;
    match web
        .store(move |s| {
            s.transaction(|tx| tx.update_profile(id, Some(&name), Some(&home), None, Some(expert)))
        })
        .await
    {
        Ok(()) => Redirect::to("/settings?done=profile").into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub(crate) struct PasswordForm {
    current: String,
    new: String,
    again: String,
}

pub(crate) async fn password(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<PasswordForm>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    if f.new != f.again {
        return Redirect::to("/settings?done=mismatch").into_response();
    }
    if f.new.chars().count() < 6 {
        return Redirect::to("/settings?done=short").into_response();
    }
    if ferrite_mailbox::auth::verify(&web.mailbox.store, &me.login, &f.current).await.is_none() {
        return Redirect::to("/settings?done=wrong").into_response();
    }
    let new = f.new;
    let Ok(Ok(hash)) =
        tokio::task::spawn_blocking(move || ferrite_store::auth::hash_password(&new)).await
    else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "couldn't hash").into_response();
    };
    let id = me.user_id;
    match web.store(move |s| s.transaction(|tx| tx.set_password_hash(id, &hash))).await {
        Ok(()) => {
            tracing::info!(
                event = "web.password_changed", user = %me.login, "web: password changed",
            );
            Redirect::to("/settings?done=password").into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub(crate) struct KeyForm {
    key: String,
}

pub(crate) async fn key_add(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<KeyForm>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let Ok((stored, fp)) = ferrite_mailbox::auth::parse_ssh_key(&f.key) else {
        return Redirect::to("/settings?done=key-bad").into_response();
    };
    let id = me.user_id;
    match web.store(move |s| s.transaction(|tx| tx.add_ssh_key(id, &stored))).await {
        Ok(()) => {
            tracing::info!(
                event = "web.ssh_key_added", user = %me.login, fingerprint = %fp,
                "web: SSH key added",
            );
            Redirect::to("/settings?done=key-added").into_response()
        }
        Err(r) => r,
    }
}

pub(crate) async fn key_remove(
    State(web): State<Web>,
    headers: HeaderMap,
    Form(f): Form<KeyForm>,
) -> Response {
    let Some(me) = web.session(&headers).await else { return Redirect::to("/").into_response() };
    let (id, key) = (me.user_id, f.key.trim().to_string());
    let fingerprint = ferrite_mailbox::auth::ssh_fingerprint(&key);
    match web.store(move |s| s.transaction(|tx| tx.remove_ssh_key(id, &key))).await {
        Ok(removed) => {
            tracing::info!(
                event = "web.ssh_key_removed", user = %me.login, fingerprint = %fingerprint,
                removed, "web: SSH key removed",
            );
            Redirect::to("/settings?done=key-removed").into_response()
        }
        Err(r) => r,
    }
}
