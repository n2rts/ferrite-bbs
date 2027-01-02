//! The sysop's station pages: the overview (health, numbers, traffic,
//! partners), the partners and one partner's history, every session, and
//! Call now. A fake daemon stands behind them. Fake calls throughout.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use ferrite_mailbox::Context;
use ferrite_routing::{Routes, Station};
use ferrite_store::{
    Direction, NewMessage, Outcome, Sample, SessionCounts, SessionEnd, Store, StoreHandle,
    UserRecord,
};
use ferrite_web::insights::{
    EventCount, Insights, Link, Listener, LogLevel, LogLine, LogQuery, Snapshot,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The daemon, as far as the pages need one: a snapshot, and the calls
/// asked for.
#[derive(Default)]
struct Fake {
    kicks: Mutex<Vec<Option<String>>>,
    refuse: Mutex<Option<String>>,
    /// A listener failed: not ready.
    broken: std::sync::atomic::AtomicBool,
    /// The last log query asked of it.
    asked: Mutex<Option<LogQuery>>,
}

impl Insights for Fake {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            version: "0.1.0".into(),
            build: "ferrite-bbs 0.1.0 (test)".into(),
            started_at: now() - 3 * 86_400,
            ready: !self.broken.load(std::sync::atomic::Ordering::Relaxed),
            listeners: vec![Listener {
                name: "telnet".into(),
                transport: "tcp".into(),
                address: "192.0.2.10:23".into(),
                state: "listening".into(),
                error: None,
            }],
            in_session: vec!["Q3DEF".into()],
            events: vec![EventCount {
                event: "forwarding.connect_failed".into(),
                level: "warn".into(),
                count: 4,
                last_at: now() - 600,
            }],
            links: vec![Link {
                port: "AXIP-1".into(),
                neighbor: "Q2XYZ-9".into(),
                state: "connected".into(),
                last_heard: Some(now() - 120),
                frames_in: 1234,
                frames_out: 987,
                bytes_in: 56_789,
                bytes_out: 43_210,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn kick(&self, partner: Option<&str>) -> Result<(), String> {
        if let Some(why) = self.refuse.lock().unwrap().clone() {
            return Err(why);
        }
        self.kicks.lock().unwrap().push(partner.map(String::from));
        Ok(())
    }

    fn logs(&self, q: &LogQuery) -> (Vec<LogLine>, bool) {
        *self.asked.lock().unwrap() = Some(q.clone());
        if q.text.as_deref() == Some("nothing yet") {
            return (Vec::new(), false);
        }
        let line = |seq, level, event: &str, message: &str| LogLine {
            seq,
            at_ms: now() * 1000,
            level,
            event: event.into(),
            message: message.into(),
            fields: Vec::new(),
            spans: Vec::new(),
        };
        let mut warn = line(
            42,
            LogLevel::Warn,
            "forwarding.connect_failed",
            "forwarding: can't connect; trying the next",
        );
        warn.fields = vec![
            ("error".into(), "<script>alert(1)</script>".into()),
            ("peer".into(), "192.0.2.1:4000".into()),
        ];
        warn.spans = vec![("peer".into(), "192.0.2.1:4000".into())];
        (
            vec![warn, line(41, LogLevel::Info, "forwarding.connected", "forwarding: connected")],
            true,
        )
    }
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Where a page's "Updated" line is, having checked it's first in the
/// body, under the title, and so the first of the page's live sections
/// (app.js says above it when a refresh fails), gives the time now, to the
/// second, and then `except`, what isn't live.
fn updated(page: &str, except: &str) -> usize {
    let open = "<p class=\"updated\" id=\"updated\" data-live=\"30\">Updated <time datetime=\"";
    let at = page.find(open).expect("an Updated line");
    assert_eq!(block(page, "<div class=\"page-head\">").1, at, "under the title: {page}");
    assert_eq!(page.find("data-live"), Some(at + open.find("data-live").unwrap()), "{page}");
    let iso = page[at + open.len()..].split('"').next().unwrap();
    let t: jiff::Timestamp = iso.parse().unwrap();
    let time = format!("{open}{iso}\">{}</time>{except}</p>", t.strftime("%H:%M:%SZ"));
    assert!(page[at..].starts_with(&time), "{page}");
    assert!((now() - t.as_second()).abs() <= 5, "{iso}");
    at
}

/// The `<div>` with `id`, from its start to its end.
fn div<'a>(page: &'a str, id: &str) -> &'a str {
    let (start, end) = block(page, &format!("<div id=\"{id}\""));
    &page[start..end]
}

/// Where the `<div>` that `open` starts begins and ends.
fn block(page: &str, open: &str) -> (usize, usize) {
    let start = page.find(open).expect(open);
    let mut depth = 0;
    let mut at = start;
    loop {
        let open = page[at..].find("<div").map(|i| at + i);
        let close = page[at..].find("</div>").map(|i| at + i).expect("closed");
        match open {
            Some(o) if o < close => {
                depth += 1;
                at = o + 4;
            }
            _ => {
                depth -= 1;
                at = close + 6;
                if depth == 0 {
                    return (start, at);
                }
            }
        }
    }
}

const ROUTES: &str = "[[partner]]\ncall = 'Q2XYZ'\nconnect = 'telnet q2xyz.example.org:23'\nareas = ['tech']\n\n\
                      [[partner]]\ncall = 'Q3DEF'\nconnect = 'netrom Q3DEF-9'\nareas = ['tech']\n";

async fn server() -> (SocketAddr, StoreHandle, Arc<Fake>) {
    let mut store = Store::open_in_memory().unwrap();
    let t = now();
    store
        .transaction(|tx| {
            for (login, roles) in [("Q4GHI", "user"), ("Q1ABC", "user,sysop")] {
                let id =
                    tx.upsert_user(&UserRecord { login: login.into(), ..Default::default() })?;
                tx.set_roles(id, roles)?;
                tx.set_password_hash(id, &ferrite_store::auth::hash_password("web-pass").unwrap())?;
            }
            for (origin, kind) in [("fwd:Q2XYZ", 'B'), ("fwd:Q2XYZ", 'B'), ("web:Q4GHI", 'P')] {
                let m = tx.insert_message(&NewMessage {
                    kind: Some(kind),
                    received_at: Some(t),
                    raw: b"Subject: x\r\n\r\nx\r\n".to_vec(),
                    origin: origin.into(),
                    ..Default::default()
                })?;
                tx.queue_forward(m, "Q3DEF")?;
            }
            // Internet mail waiting: email's queue, not a partner's.
            let mail = tx.insert_message(&NewMessage {
                kind: Some('P'),
                received_at: Some(t - 2 * 86_400),
                raw: b"Subject: y\r\n\r\ny\r\n".to_vec(),
                origin: "web:Q4GHI".into(),
                ..Default::default()
            })?;
            tx.queue_forward(mail, ferrite_routing::SMTP_QUEUE)?;
            Ok(())
        })
        .unwrap();
    let session =
        |s: &Store, p: &str, way, at: i64, outcome, connected, error: Option<&str>, sent| {
            let id = s
                .session_started(
                    p,
                    way,
                    if way == Direction::Answer { "telnet" } else { "" },
                    false,
                    at,
                )
                .unwrap();
            s.session_ended(
                id,
                &SessionEnd {
                    ended_at: at + 30,
                    duration_ms: 30_000,
                    outcome,
                    connected,
                    via: connected.then(|| "telnet q2xyz.example.org:23".to_string()),
                    error: error.map(String::from),
                    counts: SessionCounts { sent, received: 1, ..Default::default() },
                },
            )
            .unwrap();
        };
    session(&store, "Q2XYZ", Direction::Call, t - 7200, Outcome::Ok, true, None, 5);
    session(
        &store,
        "Q2XYZ",
        Direction::Call,
        t - 3600,
        Outcome::Failed,
        false,
        Some("connection refused"),
        0,
    );
    session(
        &store,
        "Q2XYZ",
        Direction::Call,
        t - 1800,
        Outcome::Failed,
        false,
        Some("connection refused"),
        0,
    );
    session(&store, "Q3DEF", Direction::Answer, t - 900, Outcome::Ok, true, None, 2);
    // Samples, as the sampler takes them: a port's counters rising, its
    // link up, the nodes known, who's connected, what's held, and what
    // waits for Q3DEF (a queue with nothing in it has no reading).
    let readings = [(100, 1, 1, 0, 2), (160, 1, 2, 1, 0), (220, 0, 0, 1, 5), (300, 1, 1, 0, 1)];
    for (i, (rx, up, sessions, held, queued)) in readings.into_iter().enumerate() {
        let at = (t - 3 * 3600 + i as i64 * 1800) / 300 * 300;
        let mut values = vec![
            ("rx:AXIP-1".to_string(), rx),
            ("tx:AXIP-1".to_string(), rx / 2),
            ("up:AXIP-1".to_string(), up),
            ("nodes".to_string(), 12),
            ("sessions".to_string(), sessions),
            ("held".to_string(), held),
        ];
        if queued > 0 {
            values.push(("queued:Q3DEF".to_string(), queued));
        }
        store.record_samples(at, &values).unwrap();
    }
    let handle = StoreHandle::spawn(store);
    let cx = Arc::new(Context::new(
        handle.clone(),
        Arc::new(Routes::parse("t", ROUTES).unwrap()),
        Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec!["q1abc.example.org".into()] },
        None,
        Default::default(),
    ));
    let fake = Arc::new(Fake::default());
    let web = ferrite_web::Web::new(
        cx,
        vec!["127.0.0.0/8".parse().unwrap()],
        || serde_json::json!({ "status": "ok" }),
    )
    .with_insights(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(web.serve(listener));
    (addr, handle, fake)
}

/// (status, whole response).
async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    form: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if !cookie.is_empty() {
        req.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    if method == "POST" {
        req.push_str(&format!(
            "Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
            form.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(form);
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    (out.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0), out)
}

async fn login(addr: SocketAddr, who: &str) -> String {
    let (status, r) =
        request(addr, "POST", "/login", "", &format!("login={who}&password=web-pass")).await;
    assert_eq!(status, 303, "{r}");
    r.lines()
        .find_map(|l| l.strip_prefix("set-cookie: ").or_else(|| l.strip_prefix("Set-Cookie: ")))
        .and_then(|c| c.split(';').next())
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_overview_shows_health_numbers_traffic_and_partners() {
    let (addr, _store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (status, r) = request(addr, "GET", "/sysop", &op, "").await;
    assert_eq!(status, 200, "{r}");
    // Health, from the daemon.
    assert!(r.contains("<span class=\"status good\">Ready</span>"), "{r}");
    // The parts that change by the minute refresh themselves (app.js),
    // and the time they're as of with them.
    for part in ["health", "kpis", "partners", "status-details"] {
        assert!(r.contains(&format!("id=\"{part}\" data-live=\"30\"")), "{part}: {r}");
    }
    let except = ", all but the charts: reload the page for new ones";
    assert!(updated(&r, except) < r.find("id=\"health\"").unwrap(), "{r}");
    assert!(r.contains("1 of 1 listeners up"), "{r}");
    // Today's numbers, from the store.
    assert!(
        r.contains("<span class=\"label\">Received today</span><span class=\"value\">3</span>"),
        "{r}"
    );
    assert!(r.contains("href=\"/sysop/queue\">3</a>"), "three waiting for Q3DEF: {r}");
    assert!(
        r.contains("<span class=\"label\">Email waiting</span><span class=\"value\">1</span>"),
        "the email apart: {r}"
    );
    // Traffic charts, each with its table.
    assert!(
        r.contains("<h3>Messages received</h3>") && r.contains("<h3>Sent to partners</h3>"),
        "{r}"
    );
    assert!(r.contains("<th class=\"num\">From partners</th>"), "{r}");
    // Partners: their state in words, from the history and the daemon.
    assert!(r.contains("<span class=\"status warning\">2 failed in a row</span>"), "{r}");
    assert!(r.contains("<span class=\"status active\">In session</span>"), "{r}");
    assert!(r.contains("action=\"/sysop/partners/q2xyz/call\""), "{r}");
    // What went wrong, and the radio.
    assert!(r.contains("forwarding.connect_failed") && r.contains("Q2XYZ-9"), "{r}");
    // Not for users.
    let user = login(addr, "Q4GHI").await;
    assert_eq!(request(addr, "GET", "/sysop", &user, "").await.0, 303);
    assert_eq!(request(addr, "GET", "/sysop/partners", &user, "").await.0, 303);
    assert_eq!(request(addr, "GET", "/sysop/sessions", &user, "").await.0, 303);
    // A daemon that isn't ready says so.
    _fake.broken.store(true, std::sync::atomic::Ordering::Relaxed);
    let (_, r) = request(addr, "GET", "/sysop", &op, "").await;
    assert!(r.contains("<span class=\"status critical\">Not ready</span>"), "{r}");
}

/// #6: what waited for each partner, what was held, and who was
/// connected, over time from the samples: each hour's most at one sample,
/// a queue sampled empty a zero, an hour not sampled no sample.
#[tokio::test(flavor = "multi_thread")]
async fn what_waited_and_was_held_is_charted_from_the_samples() {
    let (addr, store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let chart = |r: &str, id: &str| {
        let c = &r[r.find(&format!("id=\"{id}\"")).expect(id)..];
        c[..c.find("</details>").unwrap()].to_string()
    };
    let cells = |c: &str| -> Vec<String> {
        c.split("<td class=\"num\">")
            .skip(1)
            .filter_map(|c| c.split('<').next())
            .map(str::to_string)
            .collect()
    };
    let most = |c: &str| cells(c).iter().filter_map(|v| v.parse::<i64>().ok()).max();
    let (status, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert_eq!(status, 200, "{r}");
    for title in ["Waiting for partners", "Held", "Connected"] {
        assert!(r.contains(&format!("<h3>{title}</h3>")), "{title}: {r}");
    }
    for id in ["waiting", "held", "connected"] {
        let c = chart(&r, id);
        assert!(c.contains("sampled every 5 minutes, most at once per hour, UTC"), "{c}");
    }
    let waiting = chart(&r, "waiting");
    assert_eq!(most(&waiting), Some(5), "{waiting}");
    assert!(waiting.contains("Q3DEF"), "{waiting}");
    assert!(!waiting.contains("Q2XYZ"), "only a partner that had anything: {waiting}");
    assert!(cells(&waiting).last().is_some_and(|c| c == "no sample"), "this hour: {waiting}");
    assert_eq!(most(&chart(&r, "held")), Some(1));
    assert_eq!(most(&chart(&r, "connected")), Some(2));

    // Each partner's own: one with nothing waiting is at zero where sampled,
    // and a queue whose name only begins with the partner's isn't its.
    store
        .call(|s| {
            let at = s.samples("held", 0)?[0].at;
            s.record_samples(at, &[("queued:Q3DEFX".to_string(), 9)])
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = request(addr, "GET", "/sysop/partners/q3def?range=24h", &op, "").await;
    assert!(r.contains("<h3>Waiting for it</h3>"), "{r}");
    let c = chart(&r, "partner-waiting");
    assert_eq!(most(&c), Some(5));
    assert!(c.contains("sampled every 5 minutes, most at once per hour, UTC"), "{c}");
    let (_, r) = request(addr, "GET", "/sysop/partners/q2xyz?range=24h", &op, "").await;
    let c = chart(&r, "partner-waiting");
    assert_eq!(most(&c), Some(0), "sampled, nothing waiting: {c}");
    assert!(c.contains(">no sample<"), "{c}");
}

/// Nothing sampled in the range says so; sampled with only email
/// waiting (its queue named in any case), nothing waited for partners.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_with_only_email_is_empty_but_was_sampled() {
    let (addr, store, _) = server().await;
    let op = login(addr, "Q1ABC").await;
    store.call(|s| s.prune_samples(i64::MAX)).await.unwrap().unwrap();
    let waiting = |r: &str| {
        r.split_once("id=\"waiting\"").unwrap().1.split_once("</figure>").unwrap().0.to_owned()
    };
    let (_, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert!(waiting(&r).contains("Nothing sampled in this time."));
    store
        .call(|s| s.record_samples(now(), &[("held".into(), 0), ("queued:smtp".into(), 5)]))
        .await
        .unwrap()
        .unwrap();
    let (_, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert!(waiting(&r).contains("Nothing waited for partners in this time."));
}

/// A restart within the five minutes samples the same time again: what
/// waited then is the later observation's, never added to the earlier's
/// (no one time had more than five in the queues no partner has).
#[tokio::test(flavor = "multi_thread")]
async fn a_time_sampled_again_doesnt_add_up_two_observations() {
    let (addr, store, _) = server().await;
    let op = login(addr, "Q1ABC").await;
    store
        .call(|s| {
            s.prune_samples(i64::MAX)?;
            let at = now() / 300 * 300;
            s.replace_samples(at, &[("held".into(), 0), ("queued:Q7AAA".into(), 4)], &[])?;
            s.replace_samples(at, &[("held".into(), 0), ("queued:Q8BBB".into(), 5)], &[])
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    let chart = r.split_once("id=\"waiting\"").unwrap().1.split_once("</figure>").unwrap().0;
    assert!(chart.contains("Other"));
    let most = chart
        .split("<td class=\"num\">")
        .skip(1)
        .filter_map(|s| s.split('<').next()?.parse::<i64>().ok())
        .max();
    assert_eq!(most, Some(5), "the two queues were never nonempty at the same time");
}

/// #6: the warnings and errors logged, over time, as the daemon counted
/// them: each hour's sum, a restart's and the stop's added in. An hour
/// nobody counted in is a gap, never a zero (from the review of the
/// uncommitted change); counted zeros are drawn as such, and before the
/// first count nothing is drawn.
#[tokio::test(flavor = "multi_thread")]
async fn warnings_and_errors_are_charted_as_counted() {
    let (addr, store, _) = server().await;
    let op = login(addr, "Q1ABC").await;
    let logged = |at: i64, w: i64, e: i64| {
        vec![
            Sample { metric: "warnings".into(), at, value: w },
            Sample { metric: "errors".into(), at, value: e },
        ]
    };
    let chart = |r: &str| {
        r.split_once("id=\"logged\"").unwrap().1.split_once("</figure>").unwrap().0.to_owned()
    };
    let hour = now() / 3600 * 3600;
    store
        .call(move |s| {
            s.prune_samples(i64::MAX)?;
            // Three hours ago, two samplings; two hours ago, none; an hour
            // ago, one, then a restart's at the same time, then a stop's,
            // with what was logged in the five minutes after.
            let held = [("held".to_string(), 0)];
            let (three, one) = (hour - 3 * 3600, hour - 3600);
            s.replace_samples(three, &held, &logged(three, 2, 1))?;
            s.replace_samples(three + 300, &held, &logged(three + 300, 3, 0))?;
            s.replace_samples(one, &held, &logged(one, 0, 1))?;
            s.replace_samples(one, &held, &logged(one, 2, 0))?;
            s.add_counts(&logged(one + 300, 1, 0))
        })
        .await
        .unwrap()
        .unwrap();
    let (status, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert_eq!(status, 200, "{r}");
    let c = chart(&r);
    assert!(c.contains("<h3>Warnings and errors</h3>"), "{c}");
    assert!(c.contains("sampled every 5 minutes, per hour, UTC"), "{c}");
    assert!(c.contains("10 logged in all, at most 6 in one period"), "{c}");
    let head = c.find("<th class=\"num\">Warnings</th><th class=\"num\">Errors</th>");
    assert!(head.is_some(), "{c}");
    let cells: Vec<&str> =
        c.split("<td class=\"num\">").skip(1).filter_map(|c| c.split('<').next()).collect();
    // Warnings, errors, and both, from three hours ago to this one.
    assert_eq!(
        cells,
        [
            "5",
            "1",
            "6",
            "no sample",
            "no sample",
            "no sample",
            "3",
            "1",
            "4",
            "no sample",
            "no sample",
            "no sample"
        ],
        "{c}"
    );
    assert!(c.contains("Warnings\tno sample\ts1\nErrors\tno sample\ts2"), "{c}");

    store
        .call(move |s| {
            s.prune_samples(i64::MAX)?;
            s.replace_samples(hour, &[], &logged(hour, 0, 0))
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert!(chart(&r).contains(">0</td>"), "a sampled zero");
    assert!(!chart(&r).contains(">no sample<"));
    store.call(|s| s.prune_samples(i64::MAX)).await.unwrap().unwrap();
    let (_, r) = request(addr, "GET", "/sysop?range=24h", &op, "").await;
    assert!(chart(&r).contains("Nothing sampled in this time."), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partners_page_has_its_history() {
    let (addr, _store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (_, r) = request(addr, "GET", "/sysop/partners", &op, "").await;
    assert!(
        r.contains("href=\"/sysop/partners/q2xyz\"")
            && r.contains("href=\"/sysop/partners/q3def\""),
        "{r}"
    );
    assert!(r.contains("telnet q2xyz.example.org:23"), "connect lines, for the sysop: {r}");
    let (status, r) = request(addr, "GET", "/sysop/partners/q2xyz?range=7d", &op, "").await;
    assert_eq!(status, 200, "{r}");
    assert!(r.contains("<h1>Q2XYZ</h1>"), "{r}");
    assert!(r.contains("href=\"/sysop/partners/q2xyz?range=7d\" aria-current=\"page\""), "{r}");
    assert_eq!(r.matches("Didn&#39;t connect").count(), 2, "{r}");
    assert!(r.contains("connection refused"), "the error, for the sysop: {r}");
    assert!(r.contains("<h3>When sessions start</h3>"), "{r}");
    assert!(r.contains("<span class=\"label\">Sent</span><span class=\"value\">5</span>"), "{r}");
    assert_eq!(request(addr, "GET", "/sysop/partners/q9zzz", &op, "").await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_filtered_and_paged() {
    let (addr, _store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (_, r) = request(addr, "GET", "/sysop/sessions", &op, "").await;
    assert!(r.contains("4 sessions."), "{r}");
    let (_, r) = request(addr, "GET", "/sysop/sessions?outcome=failed", &op, "").await;
    assert!(r.contains("2 sessions.") && !r.contains("<td>Answered"), "{r}");
    let (_, r) = request(addr, "GET", "/sysop/sessions?partner=q3def&way=answer", &op, "").await;
    assert!(r.contains("1 sessions.") && r.contains("<td>Answered</td>"), "{r}");
    assert!(r.contains("<option value=\"Q3DEF\" selected>"), "{r}");
    let (_, r) = request(addr, "GET", "/sysop/sessions?way=call", &op, "").await;
    assert!(r.contains("3 sessions.") && !r.contains("<td>Answered"), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn call_now_asks_the_daemon_and_says_so() {
    let (addr, _store, fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (status, r) =
        request(addr, "POST", "/sysop/partners/q2xyz/call", &op, "back=%2Fsysop%2Fpartners").await;
    assert_eq!(status, 303, "{r}");
    assert!(r.to_ascii_lowercase().contains("location: /sysop/partners?called=q2xyz"), "{r}");
    assert_eq!(*fake.kicks.lock().unwrap(), [Some("Q2XYZ".to_string())]);
    let (_, r) = request(addr, "GET", "/sysop/partners?called=Q2XYZ", &op, "").await;
    assert!(r.contains("Calling Q2XYZ now."), "{r}");
    // Back only to a page here.
    let (_, r) =
        request(addr, "POST", "/sysop/partners/q2xyz/call", &op, "back=%2F%2Fevil.example.org")
            .await;
    assert!(r.to_ascii_lowercase().contains("location: /?called=q2xyz"), "{r}");
    // A partner the rules don't name; a user; the daemon saying no.
    assert_eq!(request(addr, "POST", "/sysop/partners/q9zzz/call", &op, "").await.0, 404);
    let user = login(addr, "Q4GHI").await;
    assert_eq!(request(addr, "POST", "/sysop/partners/q2xyz/call", &user, "").await.0, 303);
    assert_eq!(fake.kicks.lock().unwrap().len(), 2, "the user's call wasn't asked");
    *fake.refuse.lock().unwrap() = Some("this station is isolated".into());
    let (status, r) = request(addr, "POST", "/sysop/partners/q3def/call", &op, "").await;
    assert_eq!(status, 409, "{r}");
    assert!(r.contains("Can't call Q3DEF now: this station is isolated"), "{r}");
}

/// The log page asks the daemon for what the form says, shows each line
/// escaped with its span fields, and pages back by place in the log; the
/// overview's warnings link to their lines.
#[tokio::test(flavor = "multi_thread")]
async fn the_log_page_shows_the_kept_lines() {
    let (addr, _store, fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (status, r) =
        request(addr, "GET", "/sysop/logs?level=warn&event=forwarding.&q=Q2XYZ", &op, "").await;
    assert_eq!(status, 200, "{r}");
    let asked = fake.asked.lock().unwrap().clone().expect("the daemon was asked");
    assert_eq!(asked.level, Some(LogLevel::Warn));
    assert_eq!(asked.event.as_deref(), Some("forwarding."));
    assert_eq!((asked.text.as_deref(), asked.before, asked.limit), (Some("Q2XYZ"), None, 200));
    assert!(r.contains("forwarding.connect_failed") && r.contains("can&#39;t connect"), "{r}");
    assert!(r.contains("&lt;script&gt;") && !r.contains("<script>"), "escaped: {r}");
    assert_eq!(r.matches("<b>peer</b>=192.0.2.1:4000").count(), 1, "the span's, once: {r}");
    assert!(r.contains("before=41\" rel=\"next\">Older"), "{r}");
    assert!(r.contains("id=\"log\" data-live=\"30\""), "the newest page follows the log: {r}");
    let (_, older) = request(addr, "GET", "/sysop/logs?before=41", &op, "").await;
    assert!(older.contains("id=\"log\">"), "an older page stays: {older}");
    let (_, _) = request(addr, "GET", "/sysop/logs?before=41", &op, "").await;
    assert_eq!(fake.asked.lock().unwrap().clone().unwrap().before, Some(41));
    let (_, r) = request(addr, "GET", "/sysop", &op, "").await;
    assert!(r.contains("href=\"/sysop/logs?event=forwarding.connect_failed\""), "{r}");
    let user = login(addr, "Q4GHI").await;
    assert_eq!(request(addr, "GET", "/sysop/logs", &user, "").await.0, 303);
}

/// What refreshes on the newest page is the lines and the link to older
/// ones together, so the link always follows the lines shown; and a filter
/// that matches nothing yet refreshes too, to show what comes to match it.
#[tokio::test(flavor = "multi_thread")]
async fn the_newest_log_page_refreshes_with_its_link_and_when_empty() {
    let (addr, _store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (_, r) = request(addr, "GET", "/sysop/logs", &op, "").await;
    assert_eq!(r.matches("<div").count(), r.matches("</div>").count(), "each closed: {r}");
    assert!(updated(&r, "") < r.find("<div id=\"log\"").unwrap(), "{r}");
    let live = div(&r, "log");
    assert!(live.starts_with("<div id=\"log\" data-live=\"30\">"), "{live}");
    assert!(live.contains("forwarding.connected"), "{live}");
    assert!(live.ends_with("before=41\" rel=\"next\">Older &rarr;</a></nav></div>"), "{live}");
    let (_, r) = request(addr, "GET", "/sysop/logs?q=nothing+yet", &op, "").await;
    let live = div(&r, "log");
    assert!(live.starts_with("<div id=\"log\" data-live=\"30\">"), "{r}");
    assert!(live.contains("No lines kept match."), "{live}");
    let (_, r) = request(addr, "GET", "/sysop/logs?q=nothing+yet&before=41", &op, "").await;
    assert!(div(&r, "log").contains("No lines kept match.") && !r.contains("data-live"), "{r}");
}

/// The node page: each port with its link and its frames now, and over
/// time from the samples: traffic, links up, and nodes known.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_page_shows_the_ports_and_their_history() {
    let (addr, _store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let (status, r) = request(addr, "GET", "/sysop/node?range=24h", &op, "").await;
    assert_eq!(status, 200, "{r}");
    assert!(r.contains("<strong>AXIP-1</strong>") && r.contains("Q2XYZ-9"), "{r}");
    assert!(r.contains("<td class=\"num\">1,234</td><td class=\"num\">987</td>"), "frames: {r}");
    assert!(r.contains("<td class=\"num\">56.8K</td><td class=\"num\">43.2K</td>"), "bytes: {r}");
    assert!(r.contains("id=\"ports\" data-live=\"30\""), "{r}");
    let except = ", the ports only: reload the page for the rest";
    assert!(updated(&r, except) < r.find("id=\"ports\"").unwrap(), "{r}");
    // Over time: the counters' rises (60 + 60 + 80 in, half that out).
    assert!(r.contains("<h3>Frames through each port</h3>"), "{r}");
    assert_eq!(r.matches("sampled every 5 minutes, per hour, UTC").count(), 3, "each chart: {r}");
    let table = &r[r.find("id=\"port-frames\"").unwrap()..];
    let table = &table[table.find("<details").unwrap()..table.find("</details>").unwrap()];
    let total: i64 = table
        .split("<td class=\"num\">")
        .skip(1)
        .filter_map(|c| c.split('<').next())
        .filter_map(|v| v.replace(',', "").parse::<i64>().ok())
        .sum();
    assert_eq!(total, 300, "{table}");
    assert!(
        r.contains("<h3>Links up, % of the time</h3>")
            && r.contains("<h3>NET/ROM nodes known</h3>"),
        "{r}"
    );
    assert!(r.contains("href=\"/sysop/node\" aria-current=\"page\""), "{r}");
    // From the first sample (three hours back), not the whole day.
    let up = &r[r.find("id=\"link-up\"").unwrap()..];
    let up = &up[up.find("<tbody>").unwrap()..up.find("</tbody>").unwrap()];
    let rows = up.matches("<tr>").count();
    assert!((3..=5).contains(&rows), "{rows} rows: {up}");
    // The week, unless asked.
    let (_, r) = request(addr, "GET", "/sysop/node", &op, "").await;
    assert!(r.contains("href=\"/sysop/node?range=7d\" aria-current=\"page\""), "{r}");
    // A range the samples don't cover is the week.
    let (_, r) = request(addr, "GET", "/sysop/node?range=1y", &op, "").await;
    assert!(r.contains("href=\"/sysop/node?range=7d\" aria-current=\"page\""), "{r}");
    assert!(!r.contains("href=\"/sysop/node?range=1y\""), "not offered: {r}");
    let user = login(addr, "Q4GHI").await;
    assert_eq!(request(addr, "GET", "/sysop/node", &user, "").await.0, 303);
}

/// Links up and nodes known are what the samples saw: an hour nobody
/// sampled (the last was 90 minutes ago) is no sample, not a link down;
/// and a link seen down every time is drawn at 0%, not taken for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_page_tells_no_sample_from_down() {
    let (addr, store, _fake) = server().await;
    let op = login(addr, "Q1ABC").await;
    let table = |r: &str, id: &str| {
        let c = &r[r.find(&format!("id=\"{id}\"")).unwrap()..];
        c[c.find("<tbody>").unwrap()..c.find("</tbody>").unwrap()].to_string()
    };
    let (_, r) = request(addr, "GET", "/sysop/node?range=24h", &op, "").await;
    for id in ["link-up", "nodes-known"] {
        let t = table(&r, id);
        let now = t.rsplit("<tr>").next().unwrap();
        assert!(now.contains(">no sample<") && !now.contains(">0<"), "{id}, this hour: {t}");
        assert!(t.contains(">100<") || t.contains(">12<"), "{id}: {t}");
    }
    store
        .call(|s| {
            for up in s.samples("up:", 0)? {
                s.record_samples(up.at, &[(up.metric, 0)])?;
            }
            Ok::<_, ferrite_store::StoreError>(())
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = request(addr, "GET", "/sysop/node?range=24h", &op, "").await;
    assert!(!r.contains("No links sampled in this time."), "{r}");
    let t = table(&r, "link-up");
    assert!(t.contains("<td class=\"num\">0</td>") && !t.contains(">100<"), "{t}");
}
