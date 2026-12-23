//! Checking a login and password, for every protocol that asks for one (SMTP
//! AUTH, IMAP, NNTP, IRC SASL). One account database and one hash format.
//! Also the SSH public keys an account can log in with: their accepted form,
//! for the SSH server, the web settings page, and `user key`. And the log of
//! failed logins every service shares.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ferrite_store::{StoreGone, StoreHandle, User};

/// How often repeated failed logins from one address are logged.
const FAILURES_EVERY: Duration = Duration::from_secs(600);
/// Addresses remembered at most. Past this, the ones quiet longest go first.
const FAILURES_KEPT: usize = 1024;

/// Failed logins from one address to one service.
#[derive(Debug)]
struct Failures {
    /// When they were last logged.
    logged: Instant,
    /// When the latest came.
    last: Instant,
    /// Failures since they were last logged, and the latest login tried.
    unlogged: u64,
    login: String,
    reason: &'static str,
}

type Seen = HashMap<(String, String), Failures>;

fn seen() -> std::sync::MutexGuard<'static, Option<Seen>> {
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    SEEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A failed login, for every service: logged at warn with the address, the
/// login tried, and why (`reason`; the client is told only that it failed).
/// The first from an address is logged at once. Repeats from it within ten
/// minutes are counted and logged together, at the next failure after that
/// or, if they stop, by the next sweep, so a guessing run can't flood the
/// log and its end isn't lost.
pub fn login_failed(service: &str, peer: &str, login: &str, reason: &'static str) {
    let now = Instant::now();
    let mut guard = seen();
    let table = guard.get_or_insert_with(HashMap::new);
    if let Some(failures) = note_failure(table, service, peer, login, reason, now) {
        tracing::warn!(
            event = "login.failed",
            service,
            peer,
            login,
            reason,
            failures,
            "login: failed",
        );
    }
    drop_oldest(table, now);
    drop(guard);
    sweep_soon();
}

/// Counts a failure from `peer` (its address, without the port) at `now`:
/// `Some(n)` when it's time to log, with the failures that makes.
fn note_failure(
    seen: &mut Seen,
    service: &str,
    peer: &str,
    login: &str,
    reason: &'static str,
    now: Instant,
) -> Option<u64> {
    let address = match peer.parse::<std::net::SocketAddr>() {
        Ok(a) => a.ip().to_string(),
        Err(_) => peer.to_string(),
    };
    match seen.get_mut(&(service.to_string(), address.clone())) {
        Some(f) if now.duration_since(f.logged) < FAILURES_EVERY => {
            f.unlogged += 1;
            f.last = now;
            f.login = login.to_string();
            f.reason = reason;
            None
        }
        Some(f) => {
            let n = f.unlogged + 1;
            (f.logged, f.last, f.unlogged) = (now, now, 0);
            Some(n)
        }
        None => {
            seen.insert(
                (service.to_string(), address),
                Failures { logged: now, last: now, unlogged: 0, login: login.into(), reason },
            );
            Some(1)
        }
    }
}

/// Keeps the table to [`FAILURES_KEPT`]: past it, the quarter quiet
/// longest go (their counts logged first, if any are unlogged), so the cost
/// of trimming is paid once per many failures.
fn drop_oldest(seen: &mut Seen, now: Instant) {
    if seen.len() <= FAILURES_KEPT {
        return;
    }
    let mut by_age: Vec<((String, String), Instant)> =
        seen.iter().map(|(k, f)| (k.clone(), f.last)).collect();
    by_age.sort_by_key(|(_, last)| *last);
    for (key, _) in by_age.into_iter().take(FAILURES_KEPT / 4) {
        if let Some(f) = seen.remove(&key) {
            log_unlogged(&key, &f, now);
        }
    }
}

/// Logs the failures counted since the last time, if any.
fn log_unlogged((service, peer): &(String, String), f: &Failures, now: Instant) {
    if f.unlogged > 0 {
        let over = now.duration_since(f.logged).as_secs();
        tracing::warn!(
            event = "login.failed_repeats", service = %service, peer = %peer, login = %f.login,
            reason = f.reason, failures = f.unlogged, over_secs = over, "login: failed (repeats)",
        );
    }
}

/// Logs what's due: counts held for ten minutes, and entries an hour quiet
/// (then forgotten). Returns whether anything is left to watch.
fn sweep(seen: &mut Seen, now: Instant) -> bool {
    seen.retain(|key, f| {
        if f.unlogged > 0 && now.duration_since(f.logged) >= FAILURES_EVERY {
            log_unlogged(key, f, now);
            (f.logged, f.unlogged) = (now, 0);
        }
        now.duration_since(f.last) < Duration::from_secs(3600)
    });
    !seen.is_empty()
}

/// Starts the sweeper if it isn't running: once a minute while any address
/// is remembered, then it stops. Without a Tokio runtime (a test), the next
/// failure logs what's due instead.
fn sweep_soon() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    rt.spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let more = seen().as_mut().is_some_and(|s| sweep(s, Instant::now()));
            if !more {
                RUNNING.store(false, Ordering::Release);
                // A failure may have come between the sweep and the flag.
                let empty = seen().as_ref().is_none_or(|s| s.is_empty());
                if empty || RUNNING.swap(true, Ordering::AcqRel) {
                    return;
                }
            }
        }
    });
}

/// Whether a service may take a password on this connection. The one rule
/// for SMTP AUTH, POP3, IMAP, and NNTP: over TLS; or when the service has no
/// TLS to offer (`[tls]` isn't configured, so there is nothing better); or
/// with the service's `plaintext_auth = true`, for clients that can't do TLS
/// on a trusted network. Otherwise the client must start TLS first.
pub fn password_allowed(secure: bool, tls_offered: bool, plaintext_auth: bool) -> bool {
    secure || !tls_offered || plaintext_auth
}

/// Why a login wasn't let in. The client is only told it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    NoSuchAccount,
    Disabled,
    /// The account has no password (a guest, or radio-only).
    NoPassword,
    WrongPassword,
    /// The account store didn't answer, or checking the hash failed: not
    /// the client's doing, and not counted as a failed login.
    Unavailable(String),
}

impl Denied {
    /// For the log.
    pub fn reason(&self) -> &'static str {
        match self {
            Denied::NoSuchAccount => "no such account",
            Denied::Disabled => "account disabled",
            Denied::NoPassword => "account has no password",
            Denied::WrongPassword => "wrong password",
            Denied::Unavailable(_) => "can't check logins now",
        }
    }
}

/// The account for `login` if `password` is right and the account isn't
/// disabled, or why not. A refusal waits a second, to slow guessing.
pub async fn check(store: &StoreHandle, login: &str, password: &str) -> Result<User, Denied> {
    let login = login.split('@').next().unwrap_or(login).trim().to_uppercase();
    let user = match store.read(move |s| s.user_by_login(&login)).await {
        Ok(Ok(u)) => u,
        Ok(Err(e)) => return Err(Denied::Unavailable(e.to_string())),
        Err(e) => return Err(Denied::Unavailable(e.to_string())),
    };
    let denied = match &user {
        None => Some(Denied::NoSuchAccount),
        Some(u) if u.has_role("disabled") => Some(Denied::Disabled),
        Some(u) => match u.password_hash.clone() {
            None => Some(Denied::NoPassword),
            Some(hash) => {
                let pw = password.to_string();
                let checked = tokio::task::spawn_blocking(move || {
                    ferrite_store::auth::verify_password(&hash, &pw)
                })
                .await;
                match checked {
                    Ok(true) => None,
                    Ok(false) => Some(Denied::WrongPassword),
                    Err(e) => return Err(Denied::Unavailable(e.to_string())),
                }
            }
        },
    };
    match (denied, user) {
        (None, Some(u)) => Ok(u),
        (denied, _) => {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Err(denied.unwrap_or(Denied::NoSuchAccount))
        }
    }
}

/// [`check`], logged: a refusal as a failed login (see [`login_failed`]),
/// a store that didn't answer as an error.
pub async fn verify_logged(
    store: &StoreHandle,
    service: &str,
    peer: &str,
    login: &str,
    password: &str,
) -> Option<User> {
    match check(store, login, password).await {
        Ok(u) => Some(u),
        Err(Denied::Unavailable(e)) => {
            tracing::error!(
                event = "login.store_unavailable", service, peer, login, error = %e,
                "login: can't check: the account store didn't answer",
            );
            None
        }
        Err(d) => {
            login_failed(service, peer, login, d.reason());
            None
        }
    }
}

/// [`check`] without saying why: for a password asked again inside a
/// session (the web settings page).
pub async fn verify(store: &StoreHandle, login: &str, password: &str) -> Option<User> {
    check(store, login, password).await.ok()
}

/// The account a session logged in as, as it is now (F125). `Some` with
/// the fresh record if it's the same account (same id) and isn't disabled;
/// `None` if it was disabled, removed, or replaced. `Err` if the store
/// didn't answer: the caller refuses the command rather than use stale
/// rights.
///
/// Every interface calls this before each command (the BBS prompt, IMAP,
/// NNTP, POP3, SMTP's MAIL, IRC), as the web does per request: a role change
/// applies from the next command, the one under way finishing with the roles
/// it started with, and a disabled account's sessions end at their next
/// command. Changes made by another process (`ferrite-bbs user`) count the
/// same, since this reads the database.
pub async fn current(store: &StoreHandle, user: &User) -> Result<Option<User>, StoreGone> {
    let (login, id) = (user.login.clone(), user.id);
    match store.read(move |s| s.user_by_login(&login)).await? {
        Ok(u) => Ok(u.filter(|u| u.id == id && !u.has_role("disabled"))),
        Err(_) => Err(StoreGone),
    }
}

/// Every role an account can have, in the order they're stored.
pub const ROLES: &[&str] = &["user", "sysop", "bbs", "no-send", "no-read", "guest", "disabled"];

/// What each role means, everywhere (F126), for the account editors.
pub const ROLE_MEANINGS: &[(&str, &str)] = &[
    ("user", "an ordinary account"),
    ("sysop", "every area and command, held mail, and accounts"),
    ("bbs", "may log in to forward mail"),
    ("no-send", "can't send: no BBS send commands, NNTP POST, SMTP submission, or chat messages"),
    ("no-read", "only its own mailbox, no public areas"),
    (
        "guest",
        "made by a callsign's first login without an account; with no-send and no password,          logs in again by callsign alone",
    ),
    ("disabled", "can't log in"),
];

/// Whether `user` is a guest who logs in by callsign alone, without a
/// password. Only a guest that can't send, has no password, and holds no
/// role that anyone typing the call shouldn't get.
pub fn passwordless_guest(user: &User) -> bool {
    user.has_role("guest")
        && user.has_role("no-send")
        && user.password_hash.is_none()
        && !["sysop", "bbs", "disabled"].iter().any(|r| user.has_role(r))
}

/// A set of roles as every interface takes it (the CLI, `SETROLE`, the web):
/// names separated by commas or spaces, in any case; each must be one of
/// [`ROLES`]; a name given twice counts once; at least one. Returns them as
/// stored, in [`ROLES`] order (`user,sysop`). Any problem rejects the whole
/// change, so the account keeps its roles (F110).
pub fn parse_roles(input: &str) -> Result<String, String> {
    let mut wanted: Vec<&str> = Vec::new();
    for name in input.split([',', ' ', '\t']).map(str::trim).filter(|n| !n.is_empty()) {
        let lower = name.to_ascii_lowercase();
        let Some(role) = ROLES.iter().find(|r| **r == lower) else {
            return Err(format!("unknown role {name:?}; roles are {}", ROLES.join(", ")));
        };
        if !wanted.contains(role) {
            wanted.push(role);
        }
    }
    if wanted.is_empty() {
        return Err(format!("give at least one role: {}", ROLES.join(", ")));
    }
    // Anyone who types a guest's callsign is that guest.
    if let Some(r) =
        ["sysop", "bbs"].iter().find(|r| wanted.contains(r) && wanted.contains(&"guest"))
    {
        return Err(format!("guest can't go with {r}: anyone can log in as a guest"));
    }
    Ok(ROLES.iter().filter(|r| wanted.contains(r)).copied().collect::<Vec<_>>().join(","))
}

/// SASL PLAIN (RFC 4616): base64 of `authzid NUL authcid NUL password`.
/// Returns (authcid, password). An authzid other than the authcid isn't
/// allowed (no proxy logins).
pub fn sasl_plain(b64: &str) -> Option<(String, String)> {
    let raw = ferrite_core::base64::decode(b64)?;
    let mut parts = raw.split(|&b| b == 0);
    let (authz, authc, pw) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let authc = String::from_utf8(authc.to_vec()).ok()?;
    let authz = String::from_utf8(authz.to_vec()).ok()?;
    if !authz.is_empty() && !authz.eq_ignore_ascii_case(&authc) {
        return None;
    }
    Some((authc, String::from_utf8(pw.to_vec()).ok()?))
}

/// Checks a key the user pasted (`ssh-ed25519 AAAA... comment`) and returns
/// it in the stored form (algorithm and key, no comment), with its SHA-256
/// fingerprint. Only Ed25519 is accepted.
pub fn parse_ssh_key(line: &str) -> Result<(String, String), String> {
    let key = ssh_key::PublicKey::from_openssh(line.trim())
        .map_err(|e| format!("not an OpenSSH public key: {e}"))?;
    if key.algorithm() != ssh_key::Algorithm::Ed25519 {
        return Err(format!("{} keys aren't supported here: use an Ed25519 key", key.algorithm()));
    }
    Ok((stored_ssh_key(&key)?, key.fingerprint(ssh_key::HashAlg::Sha256).to_string()))
}

/// A key in the form it's stored and compared in.
pub fn stored_ssh_key(key: &ssh_key::PublicKey) -> Result<String, String> {
    let mut k = key.clone();
    k.set_comment("");
    k.to_openssh().map(|s| s.trim().to_string()).map_err(|e| e.to_string())
}

/// The SHA-256 fingerprint of a stored key, for listings.
pub fn ssh_fingerprint(stored: &str) -> String {
    ssh_key::PublicKey::from_openssh(stored)
        .map(|k| k.fingerprint(ssh_key::HashAlg::Sha256).to_string())
        .unwrap_or_else(|_| "(unreadable key)".into())
}

#[cfg(test)]
mod tests {

    /// The first failure from an address is logged at once, then repeats
    /// every ten minutes with their count; each address (whatever its port)
    /// and service is counted apart. Repeats that stop are logged by the
    /// sweep, and an address an hour quiet is forgotten.
    #[test]
    fn failed_logins_are_summarized_per_address() {
        use super::{note_failure, sweep};
        use std::time::Duration;
        let mut seen = Default::default();
        let t0 = std::time::Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let fail = |seen: &mut super::Seen, service, peer, s| {
            note_failure(seen, service, peer, "Q3DEF", "wrong password", at(s))
        };
        assert_eq!(fail(&mut seen, "telnet", "192.0.2.7:1000", 0), Some(1));
        assert_eq!(fail(&mut seen, "telnet", "192.0.2.7:1001", 5), None, "same address");
        assert_eq!(fail(&mut seen, "telnet", "192.0.2.8:1000", 6), Some(1));
        assert_eq!(fail(&mut seen, "pop3", "192.0.2.7:1002", 7), Some(1));
        assert_eq!(fail(&mut seen, "telnet", "192.0.2.7:1003", 30), None);
        assert_eq!(
            fail(&mut seen, "telnet", "192.0.2.7:1004", 601),
            Some(3),
            "after ten minutes, with the ones in between"
        );
        assert_eq!(fail(&mut seen, "mailbox", "netrom Q2XYZ-7", 602), Some(1));

        // A burst that stops: the sweep logs it once its ten minutes are up.
        assert_eq!(fail(&mut seen, "telnet", "192.0.2.7:1005", 650), None);
        let held = |seen: &super::Seen| seen[&("telnet".into(), "192.0.2.7".into())].unlogged;
        assert!(sweep(&mut seen, at(700)));
        assert_eq!(held(&seen), 1, "not yet");
        assert!(sweep(&mut seen, at(1201)));
        assert_eq!(held(&seen), 0, "logged by the sweep");
        assert!(!sweep(&mut seen, at(5000)), "an hour quiet: forgotten");
    }

    /// The table never grows past its limit: the ones quiet longest go.
    #[test]
    fn failed_logins_are_bounded() {
        use super::{FAILURES_KEPT, drop_oldest, note_failure};
        let mut seen = Default::default();
        let now = std::time::Instant::now();
        for i in 0..(FAILURES_KEPT * 3) {
            let peer = format!("198.51.{}.{}:23", i / 256, i % 256);
            note_failure(&mut seen, "telnet", &peer, "Q3DEF", "no such account", now);
            drop_oldest(&mut seen, now);
            assert!(seen.len() <= FAILURES_KEPT);
        }
    }

    /// Each refusal says why, for the log (the client is told only that it
    /// failed); a store that's gone is told apart from a wrong password.
    #[tokio::test(start_paused = true)]
    async fn a_refused_login_says_why() {
        use super::{Denied, check};
        let mut store = ferrite_store::Store::open_in_memory().unwrap();
        let hash = ferrite_store::auth::hash_password("right-pass").unwrap();
        store
            .transaction(|tx| {
                let with_password = tx.ensure_user("Q2XYZ", Some("Q2XYZ"))?;
                let disabled = tx.ensure_user("Q3DEF", Some("Q3DEF"))?;
                tx.ensure_user("Q4GHI", Some("Q4GHI"))?;
                tx.set_password_hash(with_password, &hash)?;
                tx.set_password_hash(disabled, &hash)?;
                tx.set_roles(disabled, "disabled")
            })
            .unwrap();
        let store = ferrite_store::StoreHandle::spawn(store);
        assert!(check(&store, "q2xyz", "right-pass").await.is_ok());
        assert_eq!(check(&store, "Q2XYZ", "wrong").await.unwrap_err(), Denied::WrongPassword);
        assert_eq!(check(&store, "Q5JKL", "x").await.unwrap_err(), Denied::NoSuchAccount);
        assert_eq!(check(&store, "Q3DEF", "right-pass").await.unwrap_err(), Denied::Disabled);
        assert_eq!(check(&store, "Q4GHI", "x").await.unwrap_err(), Denied::NoPassword);
        store.shutdown();
        assert!(matches!(check(&store, "Q2XYZ", "right-pass").await, Err(Denied::Unavailable(_))));
    }

    /// Passwords in the clear: over TLS always; without it, only when there
    /// is no TLS to offer or the service says `plaintext_auth`.
    #[test]
    fn passwords_without_tls() {
        use super::password_allowed;
        // (secure, tls offered, plaintext_auth) -> allowed
        for (secure, offered, plain, want) in [
            (true, true, false, true),
            (false, false, false, true),
            (false, true, false, false),
            (false, true, true, true),
        ] {
            assert_eq!(
                password_allowed(secure, offered, plain),
                want,
                "{secure} {offered} {plain}"
            );
        }
    }

    #[test]
    fn roles_parse_the_same_everywhere() {
        for (input, want) in [
            ("user", Ok("user")),
            ("user,sysop", Ok("user,sysop")),
            ("user sysop", Ok("user,sysop")),
            ("User, SYSOP", Ok("user,sysop")),
            ("sysop,user,user", Ok("user,sysop")),
            ("no-send  user", Ok("user,no-send")),
            ("guest no-send user", Ok("user,no-send,guest")),
        ] {
            assert_eq!(parse_roles(input).as_deref(), want, "{input:?}");
        }
        for bad in ["", "  ,", "user sysop bogus", "admin", "user guest sysop", "guest,bbs"] {
            assert!(parse_roles(bad).is_err(), "{bad:?}");
        }
    }
    use super::*;
    use ferrite_core::base64::encode;

    #[test]
    fn ssh_keys_refused() {
        assert!(parse_ssh_key("ssh-ed25519 notbase64").is_err());
        assert!(parse_ssh_key("").is_err());
        assert_eq!(ssh_fingerprint("garbage"), "(unreadable key)");
    }

    #[test]
    fn plain() {
        assert_eq!(
            sasl_plain(&encode(b"\0q1abc\0secret")),
            Some(("q1abc".into(), "secret".into()))
        );
        assert_eq!(sasl_plain(&encode(b"q1abc\0q1abc\0secret")).map(|x| x.0), Some("q1abc".into()));
        assert_eq!(sasl_plain(&encode(b"q2xyz\0q1abc\0secret")), None, "no proxy authorization");
        assert_eq!(sasl_plain(&encode(b"q1abc secret")), None);
        assert_eq!(sasl_plain("not base64!"), None);
    }
}
