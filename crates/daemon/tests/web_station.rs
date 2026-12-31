//! The station page: off without a login unless `[web] public_station` is
//! on (a reload turns it on and off), and then counts only: no logins,
//! subjects, addresses, connect lines, or errors, whatever the store holds.
//! A logged-in user sees more. Fake calls and documentation addresses.

use std::net::SocketAddr;
use std::sync::Arc;

use ferrite_mailbox::Context;
use ferrite_routing::{Routes, Station};
use ferrite_store::{
    AreaKind, Direction, NewMessage, Outcome, SessionCounts, SessionEnd, Store, StoreHandle,
    UserRecord,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// What must never be on the public page.
const SECRETS: [&str; 7] = [
    "Q4GHI",                     // a user's login, in an origin and a From
    "Pat Example",               // a user's name
    "Secret sked",               // a subject
    "198.51.100.23",             // an email sender's address, in its origin
    "q2xyz.example.org",         // a partner's connect line
    "connection refused by far", // a session's error
    "0.1.0",                     // the version
];

async fn server(public: bool) -> (SocketAddr, ferrite_core::Live<bool>, StoreHandle) {
    server_as("Q1ABC", public).await
}

/// The station as `call`.
async fn server_as(
    call: &str,
    public: bool,
) -> (SocketAddr, ferrite_core::Live<bool>, StoreHandle) {
    let mut store = Store::open_in_memory().unwrap();
    let t = now();
    store
        .transaction(|tx| {
            let id = tx.upsert_user(&UserRecord {
                login: "Q4GHI".into(),
                name: Some("Pat Example".into()),
                ..Default::default()
            })?;
            tx.set_password_hash(id, &ferrite_store::auth::hash_password("web-pass").unwrap())?;
            let tech = tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
            for (origin, kind) in
                [("web:Q4GHI", 'B'), ("smtp:198.51.100.23", 'P'), ("fwd:Q2XYZ", 'B')]
            {
                let m = tx.insert_message(&NewMessage {
                    kind: Some(kind),
                    from_addr: Some("q4ghi@q1abc".into()),
                    subject: Some("Secret sked".into()),
                    received_at: Some(t),
                    raw: b"Subject: Secret sked\r\n\r\nx\r\n".to_vec(),
                    origin: origin.into(),
                    ..Default::default()
                })?;
                tx.add_to_area(m, tech, None)?;
            }
            Ok(())
        })
        .unwrap();
    let id = store.session_started("Q2XYZ", Direction::Call, "", false, t - 600).unwrap();
    store
        .session_ended(
            id,
            &SessionEnd {
                ended_at: t - 590,
                duration_ms: 10_000,
                outcome: Outcome::Failed,
                connected: true,
                via: Some("telnet q2xyz.example.org:23".into()),
                error: Some("connection refused by far".into()),
                counts: SessionCounts { sent: 2, ..Default::default() },
            },
        )
        .unwrap();
    let handle = StoreHandle::spawn(store);
    let routes =
        "[[partner]]\ncall = 'Q2XYZ'\nconnect = 'telnet q2xyz.example.org:23'\nareas = ['tech']\n";
    let cx = Arc::new(Context::new(
        handle.clone(),
        Arc::new(Routes::parse("t", routes).unwrap()),
        Station { callsign: call.parse().unwrap(), hosts: vec!["q1abc.example.org".into()] },
        Some("Q1ABC.#NYC.NY.USA.NOAM".into()),
        Default::default(),
    ));
    // The node: one neighbor on one port, and a node heard through it.
    *cx.ports.lock().unwrap() = vec![ferrite_mailbox::PortInfo {
        name: "AXIP-1".into(),
        neighbor: "Q2XYZ-9".into(),
        link: "connected".into(),
        heard: Some(t - 60),
    }];
    *cx.nodes.lock().unwrap() = vec![ferrite_mailbox::NodeInfo {
        alias: "QNODE".into(),
        call: "Q3DEF-2".into(),
        routes: vec![("Q2XYZ-9".into(), 192, 6)],
    }];
    let live = ferrite_core::Live::new(public);
    let web = ferrite_web::Web::new(
        cx,
        vec!["127.0.0.0/8".parse().unwrap()],
        || serde_json::json!({ "status": "ok" }),
    )
    .with_public_station(live.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(web.serve(listener));
    (addr, live, handle)
}

async fn get(addr: SocketAddr, path: &str, cookie: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if !cookie.is_empty() {
        req.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    (out.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0), out)
}

async fn login(addr: SocketAddr) -> String {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let form = "login=Q4GHI&password=web-pass";
    s.write_all(
        format!(
            "POST /login HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out.lines()
        .find_map(|l| l.strip_prefix("set-cookie: ").or_else(|| l.strip_prefix("Set-Cookie: ")))
        .and_then(|c| c.split(';').next())
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn off_unless_public_and_a_reload_changes_it() {
    let (addr, live, _store) = server(false).await;
    let (status, r) = get(addr, "/station", "").await;
    assert_eq!(status, 303, "a login first: {r}");
    let (_, home) = get(addr, "/", "").await;
    assert!(!home.contains("href=\"/station\""), "not offered: {home}");
    live.set(true);
    let (status, r) = get(addr, "/station", "").await;
    assert_eq!(status, 200, "{r}");
    let (_, home) = get(addr, "/", "").await;
    assert!(home.contains("href=\"/station\""), "offered on the login page: {home}");
    live.set(false);
    assert_eq!(get(addr, "/station", "").await.0, 303);
    // A logged-in user sees it either way.
    let me = login(addr).await;
    assert_eq!(get(addr, "/station", &me).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_public_page_shows_counts_and_nothing_else() {
    let (addr, _live, store) = server(true).await;
    for range in ["", "?range=24h", "?range=7d", "?range=1y"] {
        let (status, r) = get(addr, &format!("/station{range}"), "").await;
        assert_eq!(status, 200, "{r}");
        for secret in SECRETS {
            assert!(!r.contains(secret), "{range}: {secret} on the public page: {r}");
        }
        assert!(!r.contains("Busiest areas") && !r.contains("NET/ROM nodes</h2>"), "{range}: {r}");
        assert!(!r.contains("href=\"/station?range=24h\""), "no hourly view offered: {r}");
    }
    let (_, r) = get(addr, "/station?range=24h", "").await;
    assert!(r.contains("per day, UTC") && !r.contains("per hour"), "by the day only: {r}");
    let (_, r) = get(addr, "/station", "").await;
    assert!(r.contains("<h1>Q1ABC station</h1>") && r.contains("Q1ABC.#NYC.NY.USA.NOAM"), "{r}");
    assert!(
        r.contains("<span class=\"label\">Received today</span><span class=\"value\">3</span>"),
        "{r}"
    );
    assert!(r.contains("<strong>Q2XYZ</strong>") && r.contains("Last session failed"), "{r}");
    assert!(
        r.contains("<th class=\"num\">Local users</th>")
            && r.contains("<th class=\"num\">Email</th>"),
        "{r}"
    );
    // The node's neighbors, but not its table of nodes; Station marked.
    assert!(r.contains("<strong>Q2XYZ-9</strong>") && !r.contains("Q3DEF-2"), "{r}");
    assert!(r.contains("href=\"/station\" aria-current=\"page\""), "{r}");
    // When the partner was last in contact (10 minutes ago) and the
    // neighbor last heard (one), to the day only.
    let day = |t: i64| {
        jiff::Timestamp::from_second(t.div_euclid(86_400) * 86_400)
            .unwrap()
            .strftime("%Y-%m-%d")
            .to_string()
    };
    for t in [now() - 600, now() - 60] {
        assert!(r.contains(&format!("<time datetime=\"{}\">", day(t))), "{r}");
    }
    assert!(!r.contains(" min ago") && !r.contains("just now"), "{r}");

    // Drawn at most once a minute: a new message isn't on it yet, while a
    // logged-in user (never cached) sees it at once.
    let more = store
        .call(|s| {
            s.transaction(|tx| {
                tx.insert_message(&NewMessage {
                    kind: Some('B'),
                    received_at: Some(now()),
                    raw: b"Subject: x\r\n\r\nx\r\n".to_vec(),
                    origin: "fwd:Q2XYZ".into(),
                    ..Default::default()
                })
            })
        })
        .await
        .unwrap();
    assert!(more.is_ok());
    let (_, r) = get(addr, "/station", "").await;
    assert!(
        r.contains("<span class=\"label\">Received today</span><span class=\"value\">3</span>"),
        "the minute's page: {r}"
    );
    let me = login(addr).await;
    let (_, r) = get(addr, "/station", &me).await;
    assert!(
        r.contains("<span class=\"label\">Received today</span><span class=\"value\">4</span>"),
        "{r}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_sees_more() {
    let (addr, _live, _store) = server(true).await;
    let me = login(addr).await;
    let (_, r) = get(addr, "/station?range=24h", &me).await;
    assert!(r.contains("per hour, UTC"), "{r}");
    assert!(
        r.contains("Busiest areas") && r.contains("<td>tech</td><td class=\"num\">3</td>"),
        "{r}"
    );
    assert!(r.contains("href=\"/station?range=24h\" aria-current=\"page\""), "{r}");
    // Still no connect lines or errors: those are the sysop's.
    assert!(!r.contains("q2xyz.example.org") && !r.contains("connection refused by far"), "{r}");
    // The NET/ROM node table too, and when each was last in touch.
    assert!(r.contains("NET/ROM nodes</h2>") && r.contains("<strong>Q3DEF-2</strong>"), "{r}");
    assert!(r.contains(">10 min ago<") && r.contains(">1 min ago<"), "{r}");
}

/// A station with an SSID is named with it on every page and in its
/// feeds, so two BBSes of one call tell apart.
#[tokio::test(flavor = "multi_thread")]
async fn the_pages_name_the_station_with_its_ssid() {
    let (addr, _live, _store) = server_as("Q1ABC-1", true).await;
    let brand = "<span>Q1ABC-1 <small>BBS</small></span>";
    let (_, r) = get(addr, "/", "").await;
    assert!(r.contains("<title>Log in - Q1ABC-1</title>") && r.contains(brand), "{r}");
    let (_, r) = get(addr, "/station", "").await;
    assert!(r.contains("<title>Q1ABC-1 station - Q1ABC-1</title>"), "{r}");
    assert!(r.contains("<h1>Q1ABC-1 station</h1>") && r.contains(brand), "{r}");
    let me = login(addr).await;
    let (_, r) = get(addr, "/", &me).await;
    assert!(r.contains("<title>Areas - Q1ABC-1</title>") && r.contains(brand), "{r}");
    let (_, r) = get(addr, "/feed/tech", &me).await;
    assert!(r.contains("<title>tech at Q1ABC-1</title>"), "{r}");
    // Its address in an entry's ID is the station's DNS name, as before.
    assert!(r.contains("<id>tag:q1abc.example.org,2026:area/tech</id>"), "{r}");
}
