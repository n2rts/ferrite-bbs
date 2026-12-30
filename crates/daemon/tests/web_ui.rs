//! The web interface as a user and as a sysop: filtering and paging, search,
//! reply and kill on the read page, mark all read, settings (registration,
//! password, SSH keys), and the users and queue pages. Fake calls throughout.

use std::net::SocketAddr;
use std::sync::Arc;

use ferrite_mailbox::Context;
use ferrite_routing::{Routes, Station};
use ferrite_store::{AreaKind, NewMessage, Store, StoreHandle, UserRecord};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The mark on a message the viewer hasn't read.
const NEW: &str = "<span class=\"badge new\">New</span>";

async fn server() -> (SocketAddr, StoreHandle) {
    let mut store = Store::open_in_memory().unwrap();
    store
        .transaction(|tx| {
            for (login, roles) in [("Q3DEF", "user"), ("Q1ABC", "user,sysop")] {
                let id =
                    tx.upsert_user(&UserRecord { login: login.into(), ..Default::default() })?;
                tx.set_roles(id, roles)?;
                tx.set_password_hash(id, &ferrite_store::auth::hash_password("web-pass").unwrap())?;
            }
            let tech = tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
            for (from, subject) in [
                ("Q4GHI@Q2XYZ", "Ohms law"),
                ("Q3DEF@Q1ABC", "Feedline loss"),
                ("Q5JKL@Q2XYZ", "Antenna height"),
            ] {
                let m = tx.insert_message(&NewMessage {
                    kind: Some('B'),
                    from_addr: Some(from.into()),
                    to_addr: Some("TECH@WW".into()),
                    subject: Some(subject.into()),
                    received_at: Some(1_797_681_600),
                    raw: format!("From: {from}\r\nSubject: {subject}\r\n\r\n{subject} text\r\n")
                        .into_bytes(),
                    origin: "test".into(),
                    ..Default::default()
                })?;
                tx.add_to_area(m, tech, None)?;
            }
            Ok(())
        })
        .unwrap();
    let handle = StoreHandle::spawn(store);
    let cx = Arc::new(Context::new(
        handle.clone(),
        Arc::new(Routes::parse("t", "").unwrap()),
        Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec!["q1abc.example.org".into()] },
        None,
        Default::default(),
    ));
    let web = ferrite_web::Web::new(
        cx,
        vec!["127.0.0.0/8".parse().unwrap()],
        || serde_json::json!({ "status": "ok" }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(web.serve(listener));
    (addr, handle)
}

struct Http {
    addr: SocketAddr,
    cookie: String,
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
    let status = out.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

impl Http {
    async fn login(addr: SocketAddr, login: &str) -> Self {
        let (status, r) =
            request(addr, "POST", "/login", "", &format!("login={login}&password=web-pass")).await;
        assert_eq!(status, 303, "{r}");
        let cookie = r
            .lines()
            .find_map(|l| l.strip_prefix("set-cookie: ").or_else(|| l.strip_prefix("Set-Cookie: ")))
            .and_then(|c| c.split(';').next())
            .expect("session cookie")
            .to_string();
        Self { addr, cookie }
    }
    async fn get(&self, path: &str) -> (u16, String) {
        request(self.addr, "GET", path, &self.cookie, "").await
    }
    async fn post(&self, path: &str, form: &str) -> (u16, String) {
        request(self.addr, "POST", path, &self.cookie, form).await
    }
}

/// The element that starts at `open` (a `<div ...>` tag), up to its own
/// `</div>`, nested divs and all.
fn div<'a>(html: &'a str, open: &str) -> &'a str {
    let start = html.find(open).unwrap_or_else(|| panic!("no {open} in {html}"));
    let mut depth = 0;
    let mut i = start;
    loop {
        let rest = &html[i..];
        let (next_open, next_close) = (rest.find("<div"), rest.find("</div>"));
        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                i += o + 4;
            }
            (_, Some(c)) => {
                depth -= 1;
                i += c + 6;
                if depth == 0 {
                    return &html[start..i];
                }
            }
            _ => panic!("{open} isn't closed in {html}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn user_and_sysop_pages() {
    let (addr, store) = server().await;
    let me = Http::login(addr, "q3def").await;

    // Filter within an area, and search across areas.
    let (_, r) = me.get("/area/tech?q=ohms").await;
    assert!(r.contains("Ohms law") && !r.contains("Feedline loss"), "{r}");
    assert!(r.contains("Mark all read") && r.contains("/feed/tech"), "{r}");
    let (_, r) = me.get("/search?q=feedline").await;
    assert!(r.contains("1 found") && r.contains("/area/tech/2"), "{r}");

    // The read page: neighbors, reply, and kill only where allowed.
    let (_, r) = me.get("/area/tech/2").await;
    assert!(
        r.contains("action=\"/area/tech/1\"><button>&larr; Previous")
            && r.contains("action=\"/area/tech/3\"><button>Next"),
        "{r}"
    );
    assert!(
        r.contains("action=\"/post\"><input type=\"hidden\" name=\"kind\" value=\"B\">")
            && r.contains("name=\"to\" value=\"TECH@WW\"")
            && r.contains("name=\"subject\" value=\"Re: Feedline loss\""),
        "{r}"
    );
    // The body to read; the header folded away under it.
    assert!(r.contains("<pre class=\"body\">Feedline loss text"), "{r}");
    assert!(
        r.contains("<summary>Headers</summary><pre class=\"body section\">From: Q3DEF@Q1ABC"),
        "{r}"
    );
    // Every action is a button: no links among them.
    let actions = div(&r, "<div class=\"actions\">");
    assert!(actions.contains("Previous") && actions.contains("Kill"), "{actions}");
    assert!(!actions.contains("<a "), "{actions}");
    assert!(r.contains("/area/tech/2/kill"), "own message: {r}");
    let (_, r) = me.get("/area/tech/1").await;
    assert!(!r.contains("/kill"), "someone else's: {r}");
    assert_eq!(me.post("/area/tech/1/kill", "").await.0, 403);
    assert_eq!(me.post("/area/tech/2/kill", "").await.0, 303);
    let (_, r) = me.get("/area/tech").await;
    assert!(!r.contains("Feedline loss"), "killed: {r}");
    let (_, r) = me.get("/post?kind=B&to=TECH%40WW&subject=Re%3A%20x").await;
    assert!(r.contains("value=\"TECH@WW\"") && r.contains("<option value=\"B\" selected>"), "{r}");

    // Mark all read: what was new isn't.
    let (_, r) = me.get("/area/tech").await;
    assert!(r.contains(NEW), "{r}");
    assert_eq!(me.post("/area/tech/read", "").await.0, 303);
    let (_, r) = me.get("/area/tech").await;
    assert!(!r.contains(NEW) && !r.contains("Mark all read"), "{r}");

    // Settings.
    assert_eq!(me.post("/settings/profile", "name=Pat&home_bbs=q2xyz.%23nj.usa.noam").await.0, 303);
    let (_, r) = me.get("/settings?done=profile").await;
    assert!(
        r.contains("value=\"Pat\"")
            && r.contains("Q2XYZ.#NJ.USA.NOAM")
            && r.contains("Registration saved"),
        "{r}"
    );
    let (_, r) =
        me.post("/settings/password", "current=nope&new=longer-pass&again=longer-pass").await;
    assert!(r.contains("done=wrong"), "{r}");
    let (_, r) = me.post("/settings/password", "current=web-pass&new=a&again=b").await;
    assert!(r.contains("done=mismatch"), "{r}");
    // A real Ed25519 public key, form-encoded.
    let public = russh::keys::PrivateKey::from(
        russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[5; 32]),
    )
    .public_key()
    .to_openssh()
    .unwrap();
    let (_, fingerprint) = ferrite_mailbox::auth::parse_ssh_key(&public).unwrap();
    let encoded: String = format!("{public} me@example.org")
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    let (_, r) = me.post("/settings/keys/add", &format!("key={encoded}")).await;
    assert!(r.contains("done=key-added"), "{r}");
    let (_, r) = me.post("/settings/keys/add", "key=ssh-rsa%20AAAAB3Nza").await;
    assert!(r.contains("done=key-bad"), "{r}");
    let (_, r) = me.get("/settings").await;
    assert!(r.contains(&fingerprint), "{r}");
    let stored = public
        .split(' ')
        .take(2)
        .collect::<Vec<_>>()
        .join("%20")
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let (_, r) = me.post("/settings/keys/remove", &format!("key={stored}")).await;
    assert!(r.contains("done=key-removed"), "{r}");
    let (_, r) = me.get("/settings").await;
    assert!(!r.contains(&fingerprint), "removed: {r}");
    let (_, r) =
        me.post("/settings/password", "current=web-pass&new=longer-pass&again=longer-pass").await;
    assert!(r.contains("done=password"), "{r}");

    // A user can't open the sysop pages.
    assert_eq!(me.get("/sysop/users").await.0, 303);

    // Sysop: roles, which reach the open session at once.
    let op = Http::login(addr, "q1abc").await;
    let (_, r) = op.get("/sysop/users").await;
    assert!(r.contains("Q3DEF") && r.contains("value=\"user,sysop\""), "{r}");
    assert_eq!(op.post("/sysop/users", "login=q3def&roles=user%2Cbogus").await.0, 400);
    assert_eq!(op.post("/sysop/users", "login=q1abc&roles=user").await.0, 400, "own sysop role");
    assert_eq!(op.post("/sysop/users", "login=q3def&roles=user%2Cno-send").await.0, 303);
    let (_, r) = me.get("/post").await;
    assert!(r.contains("can't send"), "{r}");
    let (_, r) = me.get("/").await;
    assert!(
        !r.contains("href=\"/post\"") && !r.contains("action=\"/post\""),
        "no Send offered: {r}"
    );
    let roles = store.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().unwrap().roles;
    assert_eq!(roles, "user,no-send");
    let (_, r) = op.get("/sysop/queue").await;
    assert!(r.contains("Nothing is waiting"), "{r}");
    assert!(!r.contains("unconfirmed outcome"), "{r}");

    // F120: internet mail whose final reply never came is shown apart.
    store
        .call(|s| {
            let id = s.transaction(|tx| {
                let id = tx.insert_message(&ferrite_store::NewMessage {
                    origin: "test".into(),
                    raw: b"Message-ID: <lost@example.net>\r\n\r\nx\r\n".to_vec(),
                    to_addr: Some("pat@example.org".into()),
                    ..Default::default()
                })?;
                tx.queue_forward(id, "SMTP")?;
                Ok(id)
            })?;
            let key = ferrite_store::QueueKey::new(id, "SMTP", None);
            s.claim_delivery(&key, i64::MAX)?;
            s.transaction(|tx| {
                tx.finish_delivery(&key, "deferred", None)?;
                tx.note_unconfirmed(&key, "192.0.2.25:25: no reply after the end of data (closed)")
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = op.get("/sysop/queue").await;
    assert!(r.contains("Internet mail with an unconfirmed outcome"), "{r}");
    assert!(r.contains("&lt;lost@example.net&gt;") && r.contains("pat@example.org"), "{r}");
    assert!(r.contains("no reply after the end of data"), "{r}");
}

/// The web forward queue calls an email attempt in flight in flight, and
/// only one a stop cut off (after the next start) stopped mid-delivery; the
/// message's own page says the same.
#[tokio::test(flavor = "multi_thread")]
async fn the_web_queue_tells_a_live_email_from_an_interrupted_one() {
    let (addr, store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    let id = store
        .call(|s| {
            let id = s
                .transaction(|tx| {
                    let id = tx.insert_message(&NewMessage {
                        origin: "test".into(),
                        raw: b"Subject: status\r\n\r\nbody\r\n".to_vec(),
                        to_addr: Some("one@example.org".into()),
                        ..Default::default()
                    })?;
                    tx.queue_forward(id, "SMTP")?;
                    Ok(id)
                })
                .unwrap();
            let key = ferrite_store::QueueKey::new(id, "SMTP", None);
            assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
            assert!(s.forward_uncertain("SMTP").unwrap().is_empty(), "in flight isn't uncertain");
            id
        })
        .await
        .unwrap();
    let (status, active) = op.get("/sysop/queue").await;
    assert_eq!(status, 200);
    let page = format!("/sysop/queue/{id}");
    let (_, active_page) = op.get(&page).await;
    assert!(active_page.contains("offered: in flight"), "{active_page}");
    store
        .call(|s| {
            assert_eq!(s.transaction(|tx| tx.recover_offers()).unwrap(), (0, 1));
            assert_eq!(s.forward_uncertain("SMTP").unwrap().len(), 1);
        })
        .await
        .unwrap();
    let (status, recovered) = op.get("/sysop/queue").await;
    assert_eq!(status, 200);
    let (_, recovered_page) = op.get(&page).await;
    assert!(recovered_page.contains("offered: outcome unknown"), "{recovered_page}");
    assert!(recovered.contains("one@example.org") && recovered.contains("stopped mid-delivery"));
    assert!(!active.contains("stopped mid-delivery"), "an owned SMTP attempt is still running");
    assert!(active.contains("in flight") && active.contains("one@example.org"));
}

/// The forward queue page lists each waiting message, and each has a page:
/// its deliveries, where it's filed (if anywhere), and the message.
#[tokio::test(flavor = "multi_thread")]
async fn the_forward_queue_shows_its_messages() {
    let (addr, store) = server().await;
    let (bulletin, passing) = store
        .call(|s| {
            let tech = s.area_id("tech")?.unwrap();
            let b = s.list_area(tech, 0)?.into_iter().find(|e| e.uid == 1).unwrap().message_id;
            s.transaction(|tx| {
                tx.queue_forward(b, "Q2XYZ")?;
                let p = tx.insert_message(&NewMessage {
                    kind: Some('P'),
                    from_addr: Some("Q3DEF@Q1ABC".into()),
                    to_addr: Some("Q4GHI@Q2XYZ".into()),
                    subject: Some("Sked <Tuesday>".into()),
                    raw: b"Subject: Sked <Tuesday>\r\n\r\n2 m at 8 pm\r\n".to_vec(),
                    origin: "test".into(),
                    ..Default::default()
                })?;
                tx.queue_forward(p, "Q2XYZ")?;
                Ok((b, p))
            })
        })
        .await
        .unwrap()
        .unwrap();

    let op = Http::login(addr, "q1abc").await;
    let (_, r) = op.get("/sysop/queue").await;
    assert!(r.contains(&format!("/sysop/queue/{bulletin}\">Ohms law</a>")), "{r}");
    assert!(r.contains(&format!("/sysop/queue/{passing}\">Sked &lt;Tuesday&gt;</a>")), "{r}");
    assert!(r.contains("Q4GHI@Q2XYZ") && r.contains("next round"), "{r}");

    let (_, r) = op.get(&format!("/sysop/queue/{bulletin}")).await;
    assert!(r.contains("Filed in <a href=\"/area/tech/1\">tech #1</a>"), "{r}");
    assert!(r.contains("Ohms law text") && r.contains("pending"), "{r}");
    let (_, r) = op.get(&format!("/sysop/queue/{passing}")).await;
    assert!(r.contains("only passing through") && r.contains("2 m at 8 pm"), "{r}");
    assert_eq!(op.get("/sysop/queue/9999").await.0, 404);
    assert!(!r.contains("a partner declined"), "{r}");

    // Declined by the partner: the personal one is listed apart, the
    // bulletin isn't.
    store
        .call(move |s| {
            s.transaction(|tx| {
                tx.set_offer_state(bulletin, "Q2XYZ", "declined")?;
                tx.set_offer_state(passing, "Q2XYZ", "declined")
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (_, r) = op.get("/sysop/queue").await;
    let (_, declined) = r.split_once("a partner declined").expect("a declined section");
    assert!(
        declined.contains(&format!("/sysop/queue/{passing}\">Sked &lt;Tuesday&gt;</a>")),
        "{r}"
    );
    assert!(!declined.contains("Ohms law"), "bulletins aren't listed: {r}");
    assert!(declined.contains("forward requeue"), "{r}");

    let me = Http::login(addr, "q3def").await;
    assert_eq!(me.get(&format!("/sysop/queue/{passing}")).await.0, 303, "sysops only");
}

/// Holds (or releases, with `None`) tech's message `uid`.
async fn hold(store: &StoreHandle, uid: i64, hold: Option<ferrite_store::Hold>) {
    let area = store.call(|s| s.area_id("tech")).await.unwrap().unwrap().unwrap();
    let done = store
        .call(move |s| s.transaction(|tx| tx.set_hold(area, uid, hold.as_ref())))
        .await
        .unwrap()
        .unwrap();
    assert!(done);
}

/// F35: Mark all read marks what the user can see. A message held at the
/// time stays unread, so it shows as new once released. A sysop sees held
/// messages, so theirs are marked too.
#[tokio::test(flavor = "multi_thread")]
async fn mark_all_read_spares_what_was_hidden() {
    let (addr, store) = server().await;
    let me = Http::login(addr, "q3def").await;
    hold(&store, 2, Some(ferrite_store::Hold::Manual)).await;
    let (_, list) = me.get("/area/tech").await;
    assert!(list.contains("Ohms law") && !list.contains("Feedline loss"));
    assert_eq!(me.post("/area/tech/read", "").await.0, 303);
    let (_, list) = me.get("/area/tech").await;
    assert!(!list.contains(NEW), "what was shown is read: {list}");
    hold(&store, 2, None).await;
    let (_, list) = me.get("/area/tech").await;
    assert!(list.contains("Feedline loss"));
    assert_eq!(list.matches(NEW).count(), 1, "the released one is new: {list}");

    // Released, it was renumbered as new mail: it's message 4 now.
    let op = Http::login(addr, "q1abc").await;
    hold(&store, 4, Some(ferrite_store::Hold::Manual)).await;
    assert_eq!(op.post("/area/tech/read", "").await.0, 303);
    hold(&store, 4, None).await;
    let (_, list) = op.get("/area/tech").await;
    assert!(!list.contains(NEW), "the sysop saw it held: {list}");
}

/// F36: a feed entry is the body only, decoded as the web reader decodes it,
/// for CRLF and bare-LF mail, in UTF-8 and in Latin-1.
#[tokio::test(flavor = "multi_thread")]
async fn atom_shows_the_body_in_any_line_ending_and_charset() {
    let cases: [(&str, &[u8]); 4] = [
        ("crlf-utf8", "Subject: crlf-utf8\r\n\r\nCafé\r\n".as_bytes()),
        ("crlf-latin1", b"Subject: crlf-latin1\r\n\r\nCaf\xe9\r\n"),
        ("lf-utf8", "Subject: lf-utf8\n\nCafé\n".as_bytes()),
        ("lf-latin1", b"Subject: lf-latin1\n\nCaf\xe9\n"),
    ];
    let (addr, store) = server().await;
    let me = Http::login(addr, "q3def").await;
    for (subject, raw) in cases {
        let raw = raw.to_vec();
        store
            .call(move |s| {
                let area = s.area_id("tech")?.unwrap();
                s.transaction(|tx| {
                    let m = tx.insert_message(&NewMessage {
                        kind: Some('B'),
                        subject: Some(subject.into()),
                        origin: "test".into(),
                        raw,
                        ..Default::default()
                    })?;
                    tx.add_to_area(m, area, None)
                })
            })
            .await
            .unwrap()
            .unwrap();
    }
    let (status, atom) = me.get("/feed/tech").await;
    assert_eq!(status, 200);
    for (subject, _) in cases {
        let entry = atom
            .split("<entry>")
            .find(|e| e.contains(&format!("<title>{subject}</title>")))
            .unwrap_or_else(|| panic!("{subject}: {atom}"));
        let content = entry
            .split("<content type=\"text\">")
            .nth(1)
            .unwrap()
            .split("</content>")
            .next()
            .unwrap();
        assert_eq!(content, "Café\n", "{subject}");
    }
}

/// F31 in the web's hold queue: Release sends what waited for it, Kill
/// turns it away.
#[tokio::test(flavor = "multi_thread")]
async fn the_hold_queue_releases_and_refuses() {
    let (addr, store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    let area = store.call(|s| s.area_id("tech")).await.unwrap().unwrap().unwrap();
    for (uid, partner) in [(1i64, "Q2XYZ"), (2, "Q4GHI")] {
        store
            .call(move |s| {
                let id =
                    s.list_area(area, 0)?.into_iter().find(|e| e.uid == uid).unwrap().message_id;
                s.transaction(|tx| {
                    tx.set_hold(area, uid, Some(&ferrite_store::Hold::Age))?;
                    tx.queue_delivery(id, partner, None, true)
                })
            })
            .await
            .unwrap()
            .unwrap();
    }
    let waiting = |partner: &'static str| {
        let store = store.clone();
        async move { store.call(move |s| s.forward_queue(partner, 10)).await.unwrap().unwrap().len() }
    };
    assert_eq!((waiting("Q2XYZ").await, waiting("Q4GHI").await), (0, 0));
    let release = format!("action=release&pick={area}%3A1");
    assert_eq!(op.post("/sysop/held", &release).await.0, 303);
    let kill = format!("action=kill&pick={area}%3A2");
    assert_eq!(op.post("/sysop/held", &kill).await.0, 303);
    assert_eq!(waiting("Q2XYZ").await, 1, "released: it goes");
    assert_eq!(waiting("Q4GHI").await, 0, "killed: it doesn't");
}

/// The hold queue selects all or none without scripts, and a held message's
/// own page releases it, then goes back to its area.
#[tokio::test(flavor = "multi_thread")]
async fn hold_queue_selection_and_release_from_the_message() {
    let (addr, store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    hold(&store, 1, Some(ferrite_store::Hold::Age)).await;
    hold(&store, 2, Some(ferrite_store::Hold::Age)).await;
    let (_, r) = op.get("/sysop/held").await;
    assert!(r.contains(">Select all</button>") && r.contains(">Select none</button>"), "{r}");
    assert_eq!(r.matches(" checked>").count(), 0, "{r}");
    let (_, r) = op.get("/sysop/held?select=all").await;
    assert_eq!(r.matches(" checked>").count(), 2, "{r}");
    let (_, r) = op.get("/sysop/held?select=none").await;
    assert_eq!(r.matches(" checked>").count(), 0, "{r}");

    // The message page: Release, besides Kill.
    let (_, r) = op.get("/area/tech/1").await;
    assert!(
        r.contains("value=\"release\">Release</button>") && r.contains(">Kill</button>"),
        "{r}"
    );
    let area = store.call(|s| s.area_id("tech")).await.unwrap().unwrap().unwrap();
    let (status, r) =
        op.post("/sysop/held", &format!("action=release&pick={area}%3A1&back=tech")).await;
    assert_eq!(status, 303, "{r}");
    assert!(r.contains("location: /area/tech") || r.contains("Location: /area/tech"), "{r}");
    let (_, r) = op.get("/sysop/held").await;
    assert!(r.contains("1 held"), "the other stays held: {r}");
    // Not a plain area name: back to the hold queue.
    let (_, r) =
        op.post("/sysop/held", &format!("action=kill&pick={area}%3A2&back=%2F%2Fevil")).await;
    assert!(r.contains("/sysop/held"), "{r}");
    // A message that isn't held has no Release.
    let user = Http::login(addr, "q3def").await;
    let (_, r) = user.get("/area/tech/3").await;
    assert!(!r.contains("Release"), "{r}");
}

/// Sets Q3DEF's roles in the database, as `ferrite-bbs user roles` does.
async fn set_roles(store: &StoreHandle, roles: &'static str) {
    store
        .call(move |s| {
            let id = s.user_by_login("Q3DEF")?.unwrap().id;
            s.transaction(|tx| tx.set_roles(id, roles))
        })
        .await
        .unwrap()
        .unwrap();
}

/// F84: an open session follows the account as the database has it: a role
/// given or taken outside this web server (the CLI, another listener)
/// applies on the next request, and a disabled account is logged out.
#[tokio::test(flavor = "multi_thread")]
async fn sessions_follow_the_account() {
    let (addr, store) = server().await;
    let me = Http::login(addr, "q3def").await;
    assert_eq!(me.get("/sysop/users").await.0, 303, "not a sysop");
    set_roles(&store, "user,sysop").await;
    assert_eq!(me.get("/sysop/users").await.0, 200, "made a sysop elsewhere");
    set_roles(&store, "user").await;
    assert_eq!(me.get("/sysop/users").await.0, 303, "and not any more");
    set_roles(&store, "user,disabled").await;
    let (_, home) = me.get("/").await;
    assert!(home.contains("name=\"password\""), "disabled: logged out: {home}");
    set_roles(&store, "user").await;
    let (_, home) = me.get("/").await;
    assert!(home.contains("name=\"password\""), "the session ended for good: {home}");
}

/// F110: the web takes roles as the CLI and SETROLE do. A bad set changes
/// nothing; a good one is stored in the canonical form.
#[tokio::test(flavor = "multi_thread")]
async fn the_web_parses_roles_like_everyone_else() {
    let (addr, store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    let roles = || async {
        store.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().unwrap().roles
    };
    for (form, status, after) in [
        ("login=q3def&roles=user+sysop+bogus", 400, "user"),
        ("login=q3def&roles=", 400, "user"),
        ("login=q3def&roles=User%2C+SYSOP+user", 303, "user,sysop"),
    ] {
        assert_eq!(op.post("/sysop/users", form).await.0, status, "{form}");
        assert_eq!(roles().await, after, "{form}");
    }
}

/// Registration on the web: a blank field clears it rather than saving it
/// empty, a home BBS has to be an address the network can read, and one
/// White Pages knows is shown beside the field, not filled in.
#[tokio::test(flavor = "multi_thread")]
async fn registration_on_the_web() {
    let (addr, store) = server().await;
    store
        .call(|s| {
            s.transaction(|tx| {
                tx.upsert_wp_user("Q3DEF", "Q2XYZ", 100, "wp-update")?;
                tx.upsert_wp_bbs("Q2XYZ", "Q2XYZ.#NJ.USA.NOAM", 100, "wp-update").map(|_| ())
            })
        })
        .await
        .unwrap()
        .unwrap();
    let me = Http::login(addr, "q3def").await;
    let (_, r) = me.get("/settings").await;
    assert!(r.contains("White Pages lists yours as <code>Q2XYZ.#NJ.USA.NOAM</code>"), "{r}");
    assert!(r.contains("name=\"home_bbs\" value=\"\""), "shown, not filled in: {r}");

    let user = || {
        let s = store.clone();
        async move { s.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().unwrap() }
    };
    // Only a name: the home BBS stays unset, not empty text.
    assert_eq!(me.post("/settings/profile", "name=Pat&home_bbs=").await.0, 303);
    let u = user().await;
    assert_eq!((u.name.as_deref(), u.home_bbs), (Some("Pat"), None));
    // Not an address: nothing saved, and the page says why.
    let (_, r) = me.post("/settings/profile", "name=Sam&home_bbs=my+home").await;
    assert!(r.contains("done=home-bad"), "{r}");
    assert_eq!(user().await.name.as_deref(), Some("Pat"), "nothing saved");
    let (_, r) = me.get("/settings?done=home-bad").await;
    assert!(r.contains("A home BBS is one word"), "{r}");
    // Saved, the hint goes; cleared, the field is unset again.
    assert_eq!(me.post("/settings/profile", "name=Pat&home_bbs=q2xyz").await.0, 303);
    assert_eq!(user().await.home_bbs.as_deref(), Some("Q2XYZ"));
    let (_, r) = me.get("/settings").await;
    assert!(!r.contains("White Pages lists"), "{r}");
    assert_eq!(me.post("/settings/profile", "name=&home_bbs=").await.0, 303);
    let u = user().await;
    assert_eq!((u.name, u.home_bbs), (None, None));
}

/// A sysop edits an account on the web: every field, saved together; a
/// bad home BBS or taking away one's own sysop role saves nothing; the new
/// password works; a blank field clears.
#[tokio::test(flavor = "multi_thread")]
async fn a_sysop_edits_an_account() {
    let (addr, store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    let user_session = Http::login(addr, "q3def").await;
    let (_, r) = op.get("/sysop/users").await;
    assert!(r.contains("href=\"/sysop/users/q3def\""), "{r}");
    let (_, r) = op.get("/sysop/users/Q3DEF").await;
    assert!(r.contains("name=\"home_bbs\"") && r.contains("name=\"password\""), "{r}");

    let form = "name=Pat+Smith&home_bbs=q2xyz.%23nj.usa.noam&email=pat%40example.org&expert=1\
                &page_lines=30&roles=user%2Cno-send&password=new-pass-1";
    let (status, r) = op.post("/sysop/users/Q3DEF", form).await;
    assert_eq!(status, 303, "{r}");
    assert!(r.contains("done=saved"), "{r}");
    let user = || {
        let s = store.clone();
        async move { s.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().unwrap() }
    };
    let u = user().await;
    assert_eq!(u.name.as_deref(), Some("Pat Smith"));
    assert_eq!(u.home_bbs.as_deref(), Some("Q2XYZ.#NJ.USA.NOAM"));
    assert_eq!(u.email.as_deref(), Some("pat@example.org"));
    assert!(u.expert);
    assert_eq!(u.page_lines, Some(30));
    assert_eq!(u.roles, "user,no-send");
    // The new password logs in.
    let (status, _) = request(addr, "POST", "/login", "", "login=q3def&password=new-pass-1").await;
    assert_eq!(status, 303);

    // Nothing saved when part of it is wrong.
    let (_, r) = op.post("/sysop/users/Q3DEF", "name=Other&home_bbs=my+home&roles=user").await;
    assert!(r.contains("done=home-bad"), "{r}");
    assert_eq!(user().await.name.as_deref(), Some("Pat Smith"));
    let (_, r) = op.post("/sysop/users/Q1ABC", "name=Op&roles=user").await;
    assert!(r.contains("done=self-sysop"), "{r}");
    let (_, r) = op.post("/sysop/users/Q3DEF", "name=Pat&roles=user&page_lines=lots").await;
    assert!(r.contains("done=lines-bad"), "{r}");

    // Blank clears; the password stays as it was.
    assert_eq!(op.post("/sysop/users/Q3DEF", "roles=user").await.0, 303);
    let u = user().await;
    assert_eq!((u.name, u.home_bbs, u.email, u.page_lines), (None, None, None, None));
    assert!(!u.expert);
    let (status, _) = request(addr, "POST", "/login", "", "login=q3def&password=new-pass-1").await;
    assert_eq!(status, 303, "the password is unchanged");
    // Not for anyone but a sysop.
    let (status, r) = user_session.get("/sysop/users/Q3DEF").await;
    assert!(status == 303 && !r.contains("name=\"password\""), "{r}");
}

/// Sent: what you sent and where it went; Stop sending takes back what
/// hasn't gone, as KS does at the BBS.
#[tokio::test]
async fn sent_shows_where_mail_went_and_stops_it() {
    let (addr, store) = server().await;
    let id = store
        .call(|s| {
            s.transaction(|tx| {
                let p = tx.insert_message(&NewMessage {
                    kind: Some('P'),
                    from_addr: Some("Q3DEF@Q1ABC".into()),
                    to_addr: Some("Q4GHI@Q2XYZ".into()),
                    subject: Some("Sked <Tuesday>".into()),
                    raw: b"Subject: Sked <Tuesday>\r\n\r\n2 m at 8 pm\r\n".to_vec(),
                    origin: "web:Q3DEF".into(),
                    ..Default::default()
                })?;
                tx.queue_forward(p, "Q2XYZ")?;
                Ok(p)
            })
        })
        .await
        .unwrap()
        .unwrap();
    let me = Http::login(addr, "q3def").await;
    let (_, r) = me.get("/sent").await;
    assert!(r.contains(&format!("/sent/{id}\">Sked &lt;Tuesday&gt;</a>")), "{r}");
    assert!(r.contains("waiting for Q2XYZ"), "{r}");
    let (_, r) = me.get(&format!("/sent/{id}")).await;
    assert!(r.contains("2 m at 8 pm") && r.contains("Stop sending"), "{r}");
    // Someone else's isn't in their Sent.
    let op = Http::login(addr, "q1abc").await;
    assert_eq!(op.get(&format!("/sent/{id}")).await.0, 404);

    assert_eq!(me.post(&format!("/sent/{id}/withdraw"), "").await.0, 303);
    let (_, r) = me.get(&format!("/sent/{id}")).await;
    assert!(r.contains("withdrawn from Q2XYZ") && !r.contains("Stop sending"), "{r}");
    let queued = store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(queued.is_empty(), "{queued:?}");
}

/// A section that refreshes itself is on its page whatever it holds, so
/// each refresh finds it: with no partners and no node, the overview's
/// partners and the node page's ports are still there.
#[tokio::test(flavor = "multi_thread")]
async fn live_sections_are_there_when_empty() {
    let (addr, _store) = server().await;
    let op = Http::login(addr, "q1abc").await;
    let (_, r) = op.get("/sysop").await;
    assert!(
        r.contains("id=\"partners\" data-live=\"30\"><h2>Partners</h2><p class=\"empty\">"),
        "{r}"
    );
    let (_, r) = op.get("/sysop/node").await;
    assert!(r.contains("id=\"ports\" data-live=\"30\"><p class=\"empty\">No AXIP ports"), "{r}");
}

/// Every page carries the security headers, and none has an inline style
/// or script, which the policy would block: anonymous, a user, a sysop.
#[tokio::test(flavor = "multi_thread")]
async fn every_page_carries_the_policy_and_nothing_inline() {
    let (addr, _store) = server().await;
    let me = Http::login(addr, "q3def").await;
    let op = Http::login(addr, "q1abc").await;
    let anon = Http { addr, cookie: String::new() };
    let pages: [(&Http, &str, u16); 31] = [
        (&anon, "/", 200),
        (&anon, "/feed/tech", 401),
        (&anon, "/health", 200),
        (&anon, "/static/app.css", 200),
        (&me, "/", 200),
        (&me, "/area/tech", 200),
        (&me, "/area/tech?q=ohms&page=2", 200),
        (&me, "/area/tech/1", 200),
        (&me, "/area/q3def", 200),
        (&me, "/area/nothing-here", 200),
        (&me, "/search", 200),
        (&me, "/search?q=ohms", 200),
        (&me, "/post", 200),
        (&me, "/sent", 200),
        (&me, "/settings", 200),
        (&me, "/sysop/held", 303),
        (&op, "/sysop/users", 200),
        (&op, "/sysop/users/q3def", 200),
        (&op, "/sysop/queue", 200),
        (&op, "/sysop/held", 200),
        (&op, "/area/tech/2", 200),
        (&op, "/sysop", 200),
        (&op, "/sysop?range=1y", 200),
        (&op, "/sysop/partners", 200),
        (&op, "/sysop/sessions?outcome=failed", 200),
        (&me, "/sysop", 303),
        (&anon, "/station", 303),
        (&me, "/station?range=24h", 200),
        (&op, "/sysop/logs?level=warn", 200),
        (&me, "/sysop/logs", 303),
        (&op, "/sysop/node", 200),
    ];
    for (who, path, want) in pages {
        let (status, r) = who.get(path).await;
        assert_eq!(status, want, "{path}: {r}");
        let lower = r.to_ascii_lowercase();
        for h in [
            "content-security-policy: default-src 'none'; style-src 'self'; script-src 'self'; \
             img-src 'self' data:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; \
             base-uri 'none'\r\n",
            "x-content-type-options: nosniff",
            "referrer-policy: same-origin",
            "x-frame-options: deny",
        ] {
            assert!(lower.contains(h), "{path}: no {h}: {r}");
        }
        if lower.contains("content-type: text/html") {
            for inline in [" style=", "<style"] {
                assert!(!lower.contains(inline), "{path}: {inline}: {r}");
            }
            // One script, the server's own file, and nothing inline.
            let tag = "<script src=\"/static/app.js?v=";
            assert_eq!(lower.matches(tag).count(), 1, "{path}: {r}");
            let at = lower.find(tag).unwrap() + tag.len();
            let (v, after) = lower[at..].split_at(12);
            assert!(v.bytes().all(|b| b.is_ascii_hexdigit()), "{path}: {v}");
            assert!(after.starts_with("\" defer></script>"), "{path}: {after}");
            assert_eq!(lower.matches("<script").count(), 1, "{path}: inline script: {r}");
        }
    }
    // Refused by the access list: the headers all the same.
    let cx = std::sync::Arc::new(Context::new(
        StoreHandle::spawn(Store::open_in_memory().unwrap()),
        Arc::new(Routes::parse("t", "").unwrap()),
        Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] },
        None,
        Default::default(),
    ));
    let web =
        ferrite_web::Web::new(cx, vec!["10.0.0.0/8".parse().unwrap()], || serde_json::json!({}));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere = listener.local_addr().unwrap();
    tokio::spawn(web.serve(listener));
    let (status, r) = request(elsewhere, "GET", "/", "", "").await;
    assert_eq!(status, 403, "{r}");
    assert!(r.to_ascii_lowercase().contains("content-security-policy: default-src 'none'"), "{r}");
}

/// The stylesheet and icon are served with their types and a long cache;
/// pages link them at a URL that changes with their contents.
#[tokio::test(flavor = "multi_thread")]
async fn assets_are_served_and_linked_by_content() {
    let (addr, _store) = server().await;
    let anon = Http { addr, cookie: String::new() };
    let (status, css) = anon.get("/static/app.css").await;
    let lower = css.to_ascii_lowercase();
    assert_eq!(status, 200);
    assert!(lower.contains("content-type: text/css; charset=utf-8"), "{css}");
    assert!(lower.contains("cache-control: public, max-age=31536000, immutable"), "{css}");
    assert!(css.contains("--sans: system-ui"), "the stylesheet itself");
    let (status, icon) = anon.get("/static/icon.svg").await;
    assert_eq!(status, 200);
    assert!(icon.to_ascii_lowercase().contains("content-type: image/svg+xml"), "{icon}");
    assert_eq!(anon.get("/static/secret.toml").await.0, 404);
    let (status, js) = anon.get("/static/app.js").await;
    assert_eq!(status, 200);
    let lower = js.to_ascii_lowercase();
    assert!(lower.contains("content-type: text/javascript; charset=utf-8"), "{js}");
    assert!(lower.contains("cache-control: public, max-age=31536000, immutable"), "{js}");
    assert!(js.contains("\"use strict\";"), "the script itself");
    let (_, page) = anon.get("/").await;
    let at = page.find("/static/app.css?v=").expect("the stylesheet's link") + 18;
    let v = &page[at..at + 12];
    assert!(v.bytes().all(|b| b.is_ascii_hexdigit()), "a content hash: {v}");
}

/// The theme: a choice is a cookie, the page is drawn in it, `auto` clears
/// it, and the form goes back only to a page on this server.
#[tokio::test(flavor = "multi_thread")]
async fn the_theme_is_a_cookie_and_comes_back_here() {
    let (addr, _store) = server().await;
    let (status, r) =
        request(addr, "POST", "/theme", "", "theme=dark&back=%2Fsearch%3Fq%3Dx").await;
    let lower = r.to_ascii_lowercase();
    assert_eq!(status, 303, "{r}");
    assert!(lower.contains("location: /search?q=x"), "{r}");
    assert!(lower.contains("set-cookie: ferrite_theme=dark; path=/; max-age=31536000"), "{r}");
    let (_, r) = request(addr, "GET", "/", "ferrite_theme=dark", "").await;
    assert!(r.contains("<html lang=\"en\" data-theme=\"dark\">"), "{r}");
    assert!(r.contains("value=\"dark\" aria-pressed=\"true\""), "{r}");
    let (_, r) = request(addr, "GET", "/", "ferrite_theme=nonsense", "").await;
    assert!(r.contains("<html lang=\"en\">"), "an unknown theme is the default: {r}");
    let (_, r) = request(addr, "POST", "/theme", "", "theme=auto&back=%2F").await;
    assert!(
        r.to_ascii_lowercase().contains("set-cookie: ferrite_theme=; path=/; max-age=0"),
        "{r}"
    );
    for back in
        ["%2F%2Fevil.example.org%2F", "https%3A%2F%2Fevil.example.org%2F", "%2F%5Cevil.example.org"]
    {
        let (_, r) = request(addr, "POST", "/theme", "", &format!("theme=light&back={back}")).await;
        assert!(r.to_ascii_lowercase().contains("location: /\r\n"), "{back}: {r}");
    }
    assert_eq!(request(addr, "POST", "/theme", "", "theme=purple").await.0, 400);
    // The form on a page comes back to it; on a form's result, home.
    let me = Http::login(addr, "q3def").await;
    let (_, r) = me.get("/search?q=ohms").await;
    assert!(r.contains("name=\"back\" value=\"/search?q=ohms\""), "{r}");
    let (_, r) = me.post("/post", "kind=P&to=&subject=x&body=y").await;
    assert!(r.contains("name=\"back\" value=\"/\""), "{r}");
}

/// The navigation marks where you are, and offers the sysop's pages only
/// to a sysop.
#[tokio::test(flavor = "multi_thread")]
async fn the_navigation_marks_the_current_page() {
    let (addr, _store) = server().await;
    let me = Http::login(addr, "q3def").await;
    let (_, r) = me.get("/search").await;
    assert_eq!(r.matches("aria-current=\"page\"").count(), 2, "sidebar and menu: {r}");
    assert!(r.contains("href=\"/search\" aria-current=\"page\""), "{r}");
    assert!(!r.contains("/sysop/"), "no sysop links for a user: {r}");
    let (_, r) = me.get("/area/q3def").await;
    assert!(r.contains("href=\"/area/q3def\" aria-current=\"page\""), "My mail: {r}");
    let op = Http::login(addr, "q1abc").await;
    let (_, r) = op.get("/sysop/held").await;
    assert!(r.contains("href=\"/sysop/held\" aria-current=\"page\""), "{r}");
    assert!(r.contains("href=\"/sysop/queue\"") && r.contains("href=\"/sysop/users\""), "{r}");
}
