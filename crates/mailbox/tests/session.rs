//! Scripted mailbox sessions against an in-memory store. All calls are fake.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use ferrite_mailbox::{Context, Ended, Identity, Terminal, run};
use ferrite_routing::{Routes, Station};
use ferrite_store::{AreaKind, Store, StoreHandle, Table, UserRecord};

/// Plays a script of input lines and collects the output. Three lines are
/// stage directions, not input: `(wait)` never answers (for timeouts),
/// `(later)` pauses a moment (for the far end of a connection to act), and
/// `(mail)` delivers a personal message to Q3DEF, as another session would.
struct Script {
    input: VecDeque<String>,
    output: String,
    store: Option<StoreHandle>,
    /// Once the input has run out, writes fail as on a connection the
    /// user has hung up.
    hangs_up: bool,
    hung_up: bool,
}

impl Script {
    fn new(lines: &[&str]) -> Self {
        Self {
            input: lines.iter().map(|s| s.to_string()).collect(),
            output: String::new(),
            store: None,
            hangs_up: false,
            hung_up: false,
        }
    }
}

impl Terminal for Script {
    async fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            match self.input.front().map(String::as_str) {
                Some("(wait)") => std::future::pending::<()>().await,
                // Taken only once the pause is over: dropped partway (the
                // relay's other side came first), it pauses again next time.
                Some("(later)") => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    self.input.pop_front();
                }
                Some("(mail)") => {
                    self.input.pop_front();
                    let store = self.store.clone().expect("a store for (mail)");
                    store
                        .call(|s| {
                            s.transaction(|tx| {
                                let a = tx.ensure_area("q3def", None, AreaKind::Private, false)?;
                                let m = tx.insert_message(&ferrite_store::NewMessage {
                                    kind: Some('P'),
                                    subject: Some("Arrived meanwhile".into()),
                                    to_addr: Some("q3def".into()),
                                    raw: b"Subject: Arrived meanwhile\r\n\r\nHello.\r\n".to_vec(),
                                    origin: "test".into(),
                                    ..Default::default()
                                })?;
                                tx.add_to_area(m, a, None)
                            })
                        })
                        .await
                        .unwrap()
                        .unwrap();
                }
                _ => {
                    let line = self.input.pop_front();
                    self.hung_up |= line.is_none() && self.hangs_up;
                    return Ok(line);
                }
            }
        }
    }
    async fn write_text(&mut self, text: &str) -> io::Result<()> {
        if self.hung_up {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.output.push_str(text);
        Ok(())
    }
    async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.push_str(&String::from_utf8_lossy(bytes));
        Ok(())
    }
    fn peer(&self) -> String {
        "test".into()
    }
}

const ROUTES: &str = r#"
[[partner]]
call = "Q2XYZ"
areas = ["tech"]
queues = ["q2xyz"]

[[hierarchical]]
host = "*.ny.usa.noam"
deliver = ["q2xyz"]
"#;

fn context(gateways: Vec<ferrite_config::Gateway>) -> (Context, StoreHandle) {
    let mut store = Store::open_in_memory().unwrap();
    store
        .transaction(|tx| {
            tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
            for (login, pw, roles) in
                [("Q3DEF", "secret-3", "user"), ("Q1ABC", "sysop-pw", "user,sysop")]
            {
                let id = tx.upsert_user(&UserRecord {
                    login: login.into(),
                    callsign: Some(login.into()),
                    name: Some("Pat".into()),
                    home_bbs: Some("Q1ABC".into()),
                    ..Default::default()
                })?;
                tx.set_password_hash(id, &ferrite_store::auth::hash_password(pw).unwrap())?;
                tx.set_roles(id, roles)?;
                tx.update_profile(id, None, None, None, Some(true))?;
            }
            Ok(())
        })
        .unwrap();
    let handle = StoreHandle::spawn(store);
    let station = Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] };
    let config = ferrite_config::Mailbox { gateway: gateways, ..Default::default() };
    let cx = Context::new(
        handle.clone(),
        Arc::new(Routes::parse("test", ROUTES).unwrap()),
        station,
        Some("Q1ABC.#NYC.NY.USA.NOAM".into()),
        config,
    );
    (cx, handle)
}

async fn session(cx: &Context, lines: &[&str]) -> (Ended, String) {
    let mut t = Script::new(lines);
    let ended = run(&mut t, cx, Identity::Password).await.unwrap();
    (ended, t.output)
}

#[tokio::test]
async fn post_list_read_kill() {
    let (cx, store) = context(vec![]);
    let (ended, out) = session(
        &cx,
        &[
            "q3def",
            "secret-3",
            "SB tech@ww",
            "A new radio",
            "It works.",
            "/EX",
            "A tech",
            "L",
            "R 1",
            "K 1",
            "L",
            "B",
        ],
    )
    .await;
    assert_eq!(ended, Ended::Bye, "{out}");
    assert!(out.contains("[FERRITE-"), "SID sent after login:\n{out}");
    assert!(out.contains("Message queued, BID 1_Q1ABC."), "{out}");
    assert!(out.contains("tech: 1 messages"), "{out}");
    assert!(out.contains("A new radio"), "{out}");
    assert!(out.contains("It works."), "body shown:\n{out}");
    assert!(out.contains("From: q3def@q1abc.#nyc.ny.usa.noam"), "{out}");
    assert!(out.contains("Message 1 killed."), "{out}");
    assert!(out.contains("No messages."), "{out}");
    // Filed in tech and queued for the partner that carries tech.
    let queued = store.call(|s| s.count(Table::ForwardQueue)).await.unwrap().unwrap();
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn personal_mail_routes_to_the_partner_queue() {
    let (cx, store) = context(vec![]);
    let (_, out) = session(
        &cx,
        &["q3def", "secret-3", "SP q4ghi@q4ghi.#nyc.ny.usa.noam", "Hi", "Hello.", "/EX", "B"],
    )
    .await;
    assert!(out.contains("Message queued"), "{out}");
    let (areas, queued) = store
        .call(|s| {
            Ok::<_, ferrite_store::StoreError>((
                s.count(Table::MessageAreas)?,
                s.count(Table::ForwardQueue)?,
            ))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!((areas, queued), (0, 1), "not filed locally; queued for Q2XYZ");
}

#[tokio::test]
async fn failed_logins_and_guests() {
    let (cx, _) = context(vec![]);
    let (ended, out) = session(&cx, &["q3def", "wrong", "q3def", "wrong", "q3def", "wrong"]).await;
    assert_eq!(ended, Ended::LoginFailed);
    assert_eq!(out.matches("Login incorrect.").count(), 3);

    // An unknown callsign gets a guest account that can read but not send.
    let (ended, out) = session(&cx, &["q5jkl", "SP q3def", "B"]).await;
    assert_eq!(ended, Ended::Bye, "{out}");
    assert!(out.contains("logged in as a guest"), "{out}");
    assert!(out.contains("can't send"), "{out}");
    // An account without a password is asked for one like any other, so a
    // login can't be probed, and then refused.
    let (cx, store) = context(vec![]);
    store
        .call(|s| s.transaction(|tx| tx.ensure_user("Q4GHI", Some("Q4GHI")).map(|_| ())))
        .await
        .unwrap()
        .unwrap();
    let (ended, out) = session(&cx, &["q4ghi", "", "q4ghi", "", "q4ghi", ""]).await;
    assert_eq!(ended, Ended::LoginFailed);
    assert_eq!(out.matches("Password: ").count(), 3, "{out}");
    // A name that isn't a callsign is refused.
    let (ended, _) = session(&cx, &["nobody", "", "x", "", "y", ""]).await;
    assert_eq!(ended, Ended::LoginFailed);
}

/// A guest comes back by callsign alone, greeted as on the first visit.
/// Other accounts without a password are still refused, a guest given a
/// password logs in with it, and with guests turned off nobody gets in as one.
#[tokio::test]
async fn a_guest_logs_in_again() {
    let (cx, store) = context(vec![]);
    let (_, first) = session(&cx, &["q5jkl", "B"]).await;
    assert!(first.contains("logged in as a guest"), "{first}");
    let roles = store.call(|s| s.user_by_login("Q5JKL")).await.unwrap().unwrap().unwrap().roles;
    assert_eq!(roles, "user,no-send,guest");
    let (ended, again) = session(&cx, &["q5jkl", "U", "B"]).await;
    assert_eq!(ended, Ended::Bye, "{again}");
    assert!(again.contains("logged in as a guest") && !again.contains("Password:"), "{again}");
    assert!(again.contains("Online: Q5JKL"), "{again}");
    // Still read-only.
    let (_, out) = session(&cx, &["q5jkl", "SP q3def", "B"]).await;
    assert!(out.contains("can't send"), "{out}");

    // Not a guest: an account without a password is still refused.
    store
        .call(|s| s.transaction(|tx| tx.ensure_user("Q4GHI", Some("Q4GHI")).map(|_| ())))
        .await
        .unwrap()
        .unwrap();
    let (ended, _) = session(&cx, &["q4ghi", "", "q4ghi", "", "q4ghi", ""]).await;
    assert_eq!(ended, Ended::LoginFailed);

    // A guest given a password logs in with it, like anyone else.
    store
        .call(|s| {
            let id = s.user_by_login("Q5JKL")?.unwrap().id;
            let hash = ferrite_store::auth::hash_password("guest-pw").unwrap();
            s.transaction(|tx| tx.set_password_hash(id, &hash))
        })
        .await
        .unwrap()
        .unwrap();
    let (ended, out) = session(&cx, &["q5jkl", "nope", "q5jkl", "guest-pw", "B"]).await;
    assert_eq!(ended, Ended::Bye, "{out}");
    assert!(out.contains("Login incorrect.") && !out.contains("logged in as a guest"), "{out}");

    // Guests turned off: a returning guest is refused too.
    let (cx, store) = context(vec![]);
    session(&cx, &["q5jkl", "B"]).await;
    cx.config.set(ferrite_config::Mailbox { guest_login: false, ..Default::default() });
    let (ended, _) = session(&cx, &["q5jkl", "", "q5jkl", "", "q5jkl", ""]).await;
    assert_eq!(ended, Ended::LoginFailed);
    drop(store);
}

#[tokio::test]
async fn sysop_hold_release_move() {
    let (cx, _) = context(vec![]);
    session(
        &cx,
        &[
            "q3def",
            "secret-3",
            "SB tech@ww",
            "one",
            "x",
            "/EX",
            "SB tech@ww",
            "two",
            "y",
            "/EX",
            "B",
        ],
    )
    .await;
    let (_, out) = session(
        &cx,
        &[
            "q1abc",
            "sysop-pw",
            "A tech",
            "HOLD 1 spam",
            "LH",
            "REL ALL",
            "LH",
            "MM 2 hold",
            "L",
            "B",
        ],
    )
    .await;
    assert!(out.contains("1 of 1 held."), "{out}");
    assert!(out.contains("held: manual: spam"), "{out}");
    assert!(out.contains("1 released."), "{out}");
    assert!(out.contains("Message 2 moved to hold as #1."), "{out}");

    // Ordinary users can't use sysop commands, or see held messages.
    let (_, out) = session(&cx, &["q3def", "secret-3", "A tech", "HOLD 1", "B"]).await;
    assert!(out.contains("Unknown command HOLD"), "{out}");
}

/// LF lists the forward queue, by partner; RF reads one of its messages by
/// queue number, filed here or only passing through. Sysops only.
#[tokio::test]
async fn sysop_lists_and_reads_the_forward_queue() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", "LF", "B"]).await;
    assert!(out.contains("Nothing is waiting to be forwarded."), "{out}");
    session(
        &cx,
        &[
            "q3def",
            "secret-3",
            "SB tech@ww",
            "Coax for sale",
            "RG-8, 30 m.",
            "/EX",
            "SP q4ghi@q4ghi.#nyc.ny.usa.noam",
            "Sked",
            "Tuesday, 2 m.",
            "/EX",
            "B",
        ],
    )
    .await;
    let (_, out) =
        session(&cx, &["q1abc", "sysop-pw", "LF", "LF q5jkl", "RF 1", "RF 2", "RF 99", "RF", "B"])
            .await;
    assert!(out.contains("Queue# Partner"), "{out}");
    let rows: Vec<&str> = out.lines().filter(|l| l.contains(" Q2XYZ ")).collect();
    assert_eq!(rows.len(), 2, "{out}");
    assert!(
        rows[0].starts_with("     1 Q2XYZ     B") && rows[0].contains("Coax for sale"),
        "{out}"
    );
    assert!(rows[1].contains("q4ghi@q4ghi.") && rows[1].contains("Sked"), "{out}");
    assert!(out.contains("Nothing is waiting to be forwarded for Q5JKL."), "{out}");
    assert!(out.contains("Queued message #1") && out.contains("Filed: tech #1"), "{out}");
    assert!(out.contains("RG-8, 30 m."), "{out}");
    assert!(out.contains("Filed: nowhere here (passing through)"), "{out}");
    assert!(
        out.contains("Forward: Q2XYZ, pending, 0 tries") && out.contains("Tuesday, 2 m."),
        "{out}"
    );
    assert!(out.contains("No message 99 in the forward queue."), "{out}");
    assert!(out.contains("Read which? (RF n, with n from LF)"), "{out}");

    let (_, out) = session(&cx, &["q3def", "secret-3", "LF", "RF 1", "B"]).await;
    assert!(out.contains("Unknown command LF") && out.contains("Unknown command RF"), "{out}");
}

/// A forwarding partner (the `bbs` role) gets the SID and a bare prompt,
/// as JNOS gives one: no greeting, area, or command menu. A person still
/// gets them.
#[tokio::test]
async fn a_partner_gets_only_the_sid_and_a_prompt() {
    let (cx, store) = context(vec![]);
    store
        .call(|s| {
            s.transaction(|tx| {
                let id = tx.upsert_user(&UserRecord {
                    login: "Q2XYZ".into(),
                    callsign: Some("Q2XYZ".into()),
                    ..Default::default()
                })?;
                tx.set_roles(id, "user,bbs")
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (ended, out) = session_as(&cx, radio("Q2XYZ"), &["[JNOS-2.0-B1FHIM$]"]).await;
    assert!(matches!(ended, Ended::Forwarding { .. }), "{ended:?}");
    let after_sid = out.split_once("$]\n").map(|(_, rest)| rest).unwrap_or(&out);
    assert_eq!(after_sid, ">\n", "the whole session after the SID:\n{out}");
    let (_, out) = session_as(&cx, radio("Q3DEF"), &["B"]).await;
    // (Test users are in expert mode: the prompt is the area name.)
    assert!(out.contains("Hello Pat") && out.contains("q3def> "), "{out}");
}

#[tokio::test]
async fn a_forwarding_sid_hands_over() {
    let (cx, _) = context(vec![]);
    let (ended, _) = session(&cx, &["q1abc", "sysop-pw", "[JNOS-2.0-B1FHIM$]"]).await;
    assert_eq!(
        ended,
        Ended::Forwarding { login: "Q1ABC".into(), sid: "[JNOS-2.0-B1FHIM$]".into() }
    );
}

#[tokio::test]
async fn finger_gateway() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"nyc\r\n");
        s.write_all(b"Sunny, 20 C\r\n").await.unwrap();
    });
    let g = ferrite_config::Gateway {
        name: "WX".into(),
        kind: ferrite_config::GatewayKind::Finger,
        target: format!("nyc@{addr}"),
        description: Some("weather".into()),
    };
    let (cx, _) = context(vec![g]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "wx", "B"]).await;
    assert!(out.contains("Sunny, 20 C"), "{out}");
}

#[tokio::test]
async fn nodes_command() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "NODES", "B"]).await;
    assert!(out.contains("No NET/ROM nodes known."), "{out}");

    *cx.nodes.lock().unwrap() = vec![
        ferrite_mailbox::NodeInfo {
            alias: "QXYZ".into(),
            call: "Q2XYZ-7".into(),
            routes: vec![("Q2XYZ-7".into(), 203, 6)],
        },
        ferrite_mailbox::NodeInfo {
            alias: "BBSDEF".into(),
            call: "Q3DEF-4".into(),
            routes: vec![("Q2XYZ-7".into(), 161, 5), ("Q4GHI-7".into(), 160, 1)],
        },
    ];
    let (_, out) = session(
        &cx,
        &["q3def", "secret-3", "NODES", "NODES bbsdef", "NODES BBS", "NODES zzz", "B"],
    )
    .await;
    // The list, by alias, with the best route.
    let list = out.find("BBSDEF  Q3DEF-4").expect("list row");
    assert!(list < out.find("QXYZ    Q2XYZ-7").expect("second row"), "{out}");
    assert!(out.contains("2 nodes."), "{out}");
    // One node's routes.
    assert!(out.contains("BBSDEF (Q3DEF-4): 2 routes"), "{out}");
    assert!(
        out.contains("2. via Q4GHI-7    quality 160   lapses after 1 more broadcast unheard"),
        "{out}"
    );
    // A filter.
    assert!(out.contains("1 node. NODES <alias>"), "{out}");
    assert!(out.contains("No nodes match ZZZ."), "{out}");
}

/// The RRI/DTN batch format, pasted at the prompt by an ordinary user: each
/// message is `ST zip@NTSst < station of origin`, the town line as the
/// subject, the radiogram, and /EX. The station of origin is the operator.
#[tokio::test]
async fn an_rri_batch_pasted_at_the_prompt() {
    let (cx, store) = context(vec![]);
    let (_, out) = session(
        &cx,
        &[
            "q3def",
            "secret-3",
            "ST 52548@NTSIA < Q3DEF",
            "P CHILLICOTHE Q4GHI",
            "",
            "100 P Q3DEF 14 PLANO TX FEB 14",
            "PAT EXAMPLE Q4GHI",
            "CHILLICOTHE IA 52548",
            "BT",
            "NEED EXTENDED NET SUPPORT X",
            "PLEASE ADVISE SCHEDULE 73",
            "BT",
            "PAT Q3DEF",
            "",
            "/EX",
            "ST 54457 @ NTSWI < Q3DEF-5",
            "P NEKOOSA Q5JKL",
            "",
            "101 P Q3DEF 14 PLANO TX FEB 14",
            "BT",
            "SECOND MESSAGE",
            "BT",
            "",
            "/EX",
            "ST 10001@NTSNY < Q5JKL",
            "B",
        ],
    )
    .await;
    assert_eq!(out.matches("Message queued").count(), 2, "{out}");
    assert!(
        out.contains("Only the sysop can send as someone else."),
        "another call still isn't allowed:\n{out}"
    );
    let kinds: Vec<(Option<char>, Option<String>)> = store
        .call(|s| s.corpus().map(|c| c.into_iter().map(|m| (m.kind, m.to_addr)).collect()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        kinds,
        [(Some('T'), Some("52548@ntsia".into())), (Some('T'), Some("54457@ntswi".into()))]
    );
}

/// PAGE sets the page length, saved with the account; long output stops at
/// the more-prompt, Enter continues, Q drops the rest.
#[tokio::test]
async fn paging_at_the_prompt() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "PAGE 5", "?", "", "q", "PAGE", "B"]).await;
    assert!(out.contains("Paging: 5 lines per page."), "{out}");
    assert_eq!(out.matches("-- more: Enter continues, Q stops --").count(), 2, "{out}");
    assert!(!out.contains("PASSWD          change"), "Q dropped the end of the help:\n{out}");
    // Saved: the next login pages the same way; PAGE 0 turns it off.
    let (_, out) = session(&cx, &["q3def", "secret-3", "PAGE", "PAGE 0", "?", "B"]).await;
    assert!(out.contains("Paging: 5 lines per page."), "{out}");
    assert!(out.contains("Paging is off."), "{out}");
    assert!(!out.contains("-- more"), "{out}");
    assert!(out.contains("PASSWD          change"), "{out}");
    // Out of range.
    let (_, out) = session(&cx, &["q3def", "secret-3", "PAGE 2", "B"]).await;
    assert!(out.contains("Usage: PAGE n"), "{out}");
}

/// Read marks for Q3DEF in an area, oldest first.
async fn read_marks(store: &StoreHandle, area: &'static str) -> Vec<bool> {
    store
        .call(move |s| {
            let uid = s.user_by_login("Q3DEF")?.unwrap().id;
            let Some(area) = s.area_id(area)? else { return Ok(vec![]) };
            Ok::<_, ferrite_store::StoreError>(
                s.list_area(area, uid)?.into_iter().map(|e| e.read).collect(),
            )
        })
        .await
        .unwrap()
        .unwrap()
}

/// Two bulletins in tech, posted by Q3DEF.
const TWO_BULLETINS: [&str; 10] = [
    "q3def",
    "secret-3",
    "SB tech@ww",
    "one",
    "first",
    "/EX",
    "SB tech@ww",
    "two",
    "second",
    "/EX",
];

async fn with_bulletins(cx: &Context, then: &[&str]) -> String {
    let lines: Vec<&str> = TWO_BULLETINS.iter().chain(then).copied().collect();
    session(cx, &lines).await.1
}

/// F32: Q at the more-prompt stops the command. What wasn't shown in full
/// stays unread: the message it stopped in, and the ones after it.
#[tokio::test]
async fn q_at_the_pager_leaves_the_rest_unread() {
    let (cx, store) = context(vec![]);
    let out = with_bulletins(&cx, &["A tech", "PAGE 4", "R 1 2", "Q", "B"]).await;
    assert!(out.contains("-- more") && !out.contains("Message #2"), "{out}");
    assert_eq!(read_marks(&store, "tech").await, [false, false], "{out}");
}

/// A message shown in full before the user stops stays read.
#[tokio::test]
async fn messages_shown_before_q_stay_read() {
    let (cx, store) = context(vec![]);
    let out = with_bulletins(&cx, &["A tech", "PAGE 12", "R 1 2", "Q", "B"]).await;
    assert!(out.contains("Message #2") && out.contains("-- more"), "{out}");
    assert!(!out.contains("second"), "stopped inside #2: {out}");
    assert_eq!(read_marks(&store, "tech").await, [true, false], "{out}");
}

/// Going away at the more-prompt, by disconnecting or by not answering,
/// is the same as Q.
#[tokio::test]
async fn disconnect_or_timeout_at_the_pager() {
    let (cx, store) = context(vec![]);
    let out = with_bulletins(&cx, &["A tech", "PAGE 4", "R 1 2"]).await;
    assert!(out.contains("-- more"), "{out}");
    assert_eq!(read_marks(&store, "tech").await, [false, false], "disconnect: {out}");

    let (mut cx, store) = context(vec![]);
    cx.idle_timeout = std::time::Duration::from_millis(200);
    let out = with_bulletins(&cx, &["A tech", "PAGE 4", "R 1 2", "(wait)"]).await;
    assert!(out.contains("-- more"), "{out}");
    assert_eq!(read_marks(&store, "tech").await, [false, false], "timeout: {out}");
}

/// RM stops at Q too, and KM afterwards kills nothing unseen.
#[tokio::test]
async fn rm_stops_at_q_and_km_spares_the_rest() {
    let (cx, store) = context(vec![]);
    let (_, seed) = session(
        &cx,
        &[
            "q1abc", "sysop-pw", "SP q3def", "First", "a", "/EX", "SP q3def", "Second", "b", "/EX",
            "B",
        ],
    )
    .await;
    assert!(seed.contains("Message queued"), "{seed}");
    let (_, out) = session(&cx, &["q3def", "secret-3", "PAGE 4", "RM", "Q", "KM", "B"]).await;
    assert!(out.contains("-- more") && out.contains("0 read messages killed"), "{out}");
    assert_eq!(read_marks(&store, "q3def").await, [false, false], "{out}");
}

/// F33: SR without a number replies to the message last read only in the
/// area it was read in. After KM or A moves elsewhere, it asks; after RM it
/// replies to what RM showed (RM reads the unread in the current area, as
/// JNOS's does, so the personal mailbox is chosen first).
#[tokio::test]
async fn reply_needs_a_number_after_changing_area() {
    let (cx, _) = context(vec![]);
    let (_, seed) =
        session(&cx, &["q1abc", "sysop-pw", "SP q3def", "Private subject", "unread", "/EX", "B"])
            .await;
    assert!(seed.contains("Message queued"), "{seed}");
    for change in ["KM", "A q3def"] {
        let out = with_bulletins(&cx, &["PAGE 0", "A tech", "R 1", change, "SR", "B"]).await;
        assert!(out.contains("Reply to which message?"), "{change}: {out}");
        assert!(
            !out.contains("Re: Private subject") && !out.contains("Re: one"),
            "{change}: {out}"
        );
    }
    let out =
        with_bulletins(&cx, &["PAGE 0", "A tech", "R 1", "A q3def", "RM", "SR", "/ABORT", "B"])
            .await;
    assert!(out.contains("Re: Private subject") && !out.contains("Re: one"), "{out}");
    // In the same area it still works.
    let out = with_bulletins(&cx, &["PAGE 0", "A tech", "R 1", "SR", "/ABORT", "B"]).await;
    assert!(out.contains("Replying to") && out.contains("Re: one"), "{out}");
}

/// F34: a personal mailbox made during the session (by the user's own
/// message, or mail from elsewhere) is seen at once.
#[tokio::test]
async fn a_new_personal_mailbox_is_seen_at_once() {
    let (cx, store) = context(vec![]);
    let (_, out) =
        session(&cx, &["q3def", "secret-3", "SP q3def", "Selftest", "body", "/EX", "L", "B"]).await;
    assert!(out.contains("Message queued"), "{out}");
    assert_eq!(store.call(|s| s.count(Table::MessageAreas)).await.unwrap().unwrap(), 1);
    assert!(out.contains("Selftest"), "{out}");

    let (cx, store) = context(vec![]);
    let mut t = Script::new(&["q3def", "secret-3", "L", "(mail)", "L", "R 1", "B"]);
    t.store = Some(store.clone());
    run(&mut t, &cx, Identity::Password).await.unwrap();
    let out = t.output;
    assert!(out.contains("No messages.") && out.contains("Arrived meanwhile"), "{out}");
    assert!(out.contains("Hello."), "{out}");
}

/// F31 at the BBS prompt: a sysop's HOLD stops a bulletin's forwarding and
/// RELEASE resumes it.
#[tokio::test]
async fn hold_and_release_at_the_prompt() {
    let (cx, store) = context(vec![]);
    let queued =
        || async { store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap().len() };
    let (_, out) =
        session(&cx, &["q1abc", "sysop-pw", "SB tech@ww", "Held", "body", "/EX", "B"]).await;
    assert!(out.contains("Message queued"), "{out}");
    assert_eq!(queued().await, 1);
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", "A tech", "HOLD 1 check", "B"]).await;
    assert!(out.contains("1 of 1 held"), "{out}");
    assert_eq!(queued().await, 0, "held: not offered");
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", "A tech", "RELEASE 1", "B"]).await;
    assert_eq!(queued().await, 1, "released: it goes: {out}");
}

/// F110: SETROLE takes everything after the call, parsed as every interface
/// parses roles; anything wrong leaves the roles as they were.
#[tokio::test]
async fn setrole_parses_the_whole_line() {
    let (cx, store) = context(vec![]);
    let roles = || async {
        store.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().unwrap().roles
    };
    for (input, said, after) in [
        ("SETROLE Q3DEF user sysop bogus", "Not changed: unknown role", "user"),
        ("SETROLE Q3DEF", "Usage: SETROLE", "user"),
        ("SETROLE Q3DEF User, SYSOP user", "Roles of Q3DEF: user,sysop.", "user,sysop"),
        ("SETROLE Q1ABC user", "your own sysop role", "user,sysop"),
    ] {
        let (_, out) = session(&cx, &["q1abc", "sysop-pw", input, "B"]).await;
        assert!(out.contains(said), "{input}: {out}");
        assert_eq!(roles().await, after, "{input}");
    }
}

/// F121, F122 at the prompt: MM onto a copy that's held while this one
/// isn't is refused and says why; nothing moves.
#[tokio::test]
async fn mm_onto_a_copy_held_differently_is_refused() {
    let (cx, store) = context(vec![]);
    let (_, out) =
        session(&cx, &["q3def", "secret-3", "SB tech@ww", "Twice filed", "Body.", "/EX", "B"])
            .await;
    assert!(out.contains("Message"), "{out}");
    let uid = store
        .call(|s| {
            let tech = s.area_id("tech")?.unwrap();
            let uid = s.list_area(tech, 0)?.last().unwrap().uid;
            s.transaction(|tx| {
                let review = tx.ensure_area("review", None, AreaKind::Public, true)?;
                if let ferrite_store::Refiled::Copied(u) =
                    tx.copy_or_move(tech, uid, review, true)?
                {
                    tx.set_hold(review, u, Some(&ferrite_store::Hold::Manual))?;
                }
                Ok(uid)
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (_, out) =
        session(&cx, &["q1abc", "sysop-pw", "A tech", &format!("MM {uid} review"), "L", "B"]).await;
    assert!(out.contains(&format!("Message {uid} not moved: review already has it")), "{out}");
    assert!(out.contains("Twice filed"), "still listed in tech: {out}");
}

/// A session that logged in as `identity`, with `lines` typed.
async fn session_as(cx: &Context, identity: Identity, lines: &[&str]) -> (Ended, String) {
    let mut t = Script::new(lines);
    let ended = run(&mut t, cx, identity).await.unwrap();
    (ended, t.output)
}

fn radio(call: &str) -> Identity {
    Identity::Callsign(call.parse().unwrap())
}

async fn ssh(store: &StoreHandle, login: &'static str) -> Identity {
    Identity::Account(store.call(move |s| s.user_by_login(login)).await.unwrap().unwrap().unwrap())
}

/// The current time step, after waiting out the end of one that has less
/// than five seconds left, so a test's codes stay within the window.
async fn fresh_step() -> i64 {
    use ferrite_mailbox::totp::{STEP, step_at};
    let now = jiff::Timestamp::now().as_second();
    if now.rem_euclid(STEP) > STEP - 5 {
        tokio::time::sleep(std::time::Duration::from_secs(
            (STEP - now.rem_euclid(STEP) + 1) as u64,
        ))
        .await;
    }
    step_at(jiff::Timestamp::now().as_second())
}

/// The code for `step` from Q1ABC's secret in use, or its pending one.
async fn code(store: &StoreHandle, step: i64, pending: bool) -> String {
    let t = store
        .call(|s| {
            let id = s.user_by_login("Q1ABC")?.unwrap().id;
            s.totp(id)
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let secret = if pending { t.pending } else { t.secret }.unwrap();
    format!("{:06}", ferrite_mailbox::totp::hotp(&secret, step as u64))
}

/// Over radio, a sysop's callsign gets an ordinary session; a one-time code
/// set up over SSH unlocks sysop commands, once per code. Telnet (by
/// password) is as before, and TOTP is offered only over SSH.
#[tokio::test]
async fn sysop_over_radio_needs_a_one_time_code() {
    let (cx, store) = context(vec![]);
    let (_, out) = session_as(&cx, radio("Q1ABC-3"), &["USERS", "?", "SYSOP 123456", "B"]).await;
    assert!(out.contains("Sysop commands are locked over radio"), "{out}");
    assert!(out.contains("Unknown command USERS"), "{out}");
    assert!(out.contains("SYSOP [code]") && !out.contains("Sysop: LH"), "help: {out}");
    assert!(out.contains("No one-time code is set up"), "{out}");
    // By password over telnet, nothing changes; TOTP isn't offered there.
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", "USERS", "TOTP NEW", "B"]).await;
    assert!(out.contains("Q3DEF") && out.contains("Unknown command TOTP"), "{out}");

    // Set up over SSH: the key and QR code, then a code to confirm.
    let s = fresh_step().await;
    let (_, out) =
        session_as(&cx, ssh(&store, "Q1ABC").await, &["?", "TOTP", "TOTP NEW", "B"]).await;
    assert!(out.contains("TOTP [NEW | code | OFF code]"), "help: {out}");
    assert!(
        out.contains("aren't set up") && out.contains("Key: ") && out.contains('\u{2588}'),
        "{out}"
    );
    let wrong =
        format!("{:06}", (code(&store, s - 1, true).await.parse::<u32>().unwrap() + 1) % 1_000_000);
    let confirm = format!("TOTP {}", code(&store, s - 1, true).await);
    let (_, out) = session_as(
        &cx,
        ssh(&store, "Q1ABC").await,
        &[&format!("TOTP {wrong}"), &confirm, "TOTP", "B"],
    )
    .await;
    assert!(out.contains("doesn't match") && out.contains("are set up (since"), "{out}");

    // Over radio: the code unlocks, once.
    let now = code(&store, s, false).await;
    let (_, out) = session_as(&cx, radio("Q1ABC"), &["SYSOP", &now, "USERS", "SYSOP", "B"]).await;
    assert!(out.contains("One-time code: ") && out.contains("unlocked for this session"), "{out}");
    assert!(out.contains("Q3DEF") && out.contains("already yours"), "{out}");
    let (ended, out) = session_as(
        &cx,
        radio("Q1ABC"),
        &[&format!("SYSOP {now}"), &format!("SYSOP {now}"), &format!("SYSOP {wrong}"), "USERS"],
    )
    .await;
    assert_eq!(ended, Ended::LoginFailed, "three wrong codes end it: {out}");
    assert_eq!(out.matches("That code isn't right.").count(), 2, "a used code is wrong: {out}");
    assert!(out.contains("Too many wrong codes. 73."), "{out}");

    // Not for anyone else, and removed with a current code.
    let (_, out) = session_as(&cx, radio("Q3DEF"), &["SYSOP 123456", "B"]).await;
    assert!(
        out.contains("SYSOP is for sysop accounts.") && !out.contains("locked over radio"),
        "{out}"
    );
    let off = format!("TOTP OFF {}", code(&store, s + 1, false).await);
    let (_, out) = session_as(&cx, ssh(&store, "Q1ABC").await, &["TOTP OFF", &off, "B"]).await;
    assert!(out.contains("ferrite-bbs user totp remove") && out.contains("codes removed"), "{out}");
    let (_, out) = session_as(&cx, radio("Q1ABC"), &["SYSOP 123456", "B"]).await;
    assert!(out.contains("No one-time code is set up"), "{out}");
}

/// The QR code names the station with its SSID, so that an authenticator
/// app tells two BBSes of one call apart.
#[tokio::test]
async fn the_code_names_the_station_with_its_ssid() {
    use ferrite_mailbox::totp::{base32, qr_text};
    let (mut cx, store) = context(vec![]);
    cx.station.callsign = "Q1ABC-1".parse().unwrap();
    let (_, out) = session_as(&cx, ssh(&store, "Q1ABC").await, &["TOTP NEW", "B"]).await;
    let pending = store
        .call(|s| {
            let id = s.user_by_login("Q1ABC")?.unwrap().id;
            s.totp(id)
        })
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .pending
        .unwrap();
    let uri = format!(
        "otpauth://totp/ferrite-bbs%20Q1ABC-1:Q1ABC?secret={}\
         &issuer=ferrite-bbs%20Q1ABC-1&algorithm=SHA1&digits=6&period=30",
        base32(&pending)
    );
    assert!(out.contains(&qr_text(&uri).unwrap()), "{out}");
}

/// Wrong codes across sessions lead to a lockout, which ends the session
/// that hits it; even the right code is refused until it passes.
#[tokio::test]
async fn wrong_codes_lock_sysop_out_for_a_while() {
    let (cx, store) = context(vec![]);
    let s = fresh_step().await;
    session_as(&cx, ssh(&store, "Q1ABC").await, &["TOTP NEW", "B"]).await;
    let confirm = format!("TOTP {}", code(&store, s - 1, true).await);
    session_as(&cx, ssh(&store, "Q1ABC").await, &[&confirm, "B"]).await;
    let right = code(&store, s, false).await;
    let wrong = format!("{:06}", (right.parse::<u32>().unwrap() + 1) % 1_000_000);
    let attempt = format!("SYSOP {wrong}");
    // Two sessions of two wrong codes each, then the fifth locks.
    for _ in 0..2 {
        session_as(&cx, radio("Q1ABC"), &[&attempt, &attempt, "B"]).await;
    }
    let (ended, out) = session_as(&cx, radio("Q1ABC"), &[&attempt, "B"]).await;
    assert_eq!(ended, Ended::LoginFailed);
    assert!(out.contains("refused for this account until"), "{out}");
    let (_, out) =
        session_as(&cx, radio("Q1ABC"), &[&format!("SYSOP {right}"), "USERS", "B"]).await;
    assert!(out.contains("refused for this account until") && !out.contains("Q3DEF"), "{out}");
}

/// The list commands, as JNOS's are: L the unread, LA everything, L n m a
/// range, LB and LT by type, LS by subject, L> by To, L< by From, L@ by the
/// BBS in To (with or without a space).
#[tokio::test]
async fn list_commands_select_as_jnos_does() {
    let (cx, store) = context(vec![]);
    let messages = [
        ('B', "tech@ww", "q4ghi@q4ghi", "Radio news"),
        ('T', "10001@ntsny", "q5jkl@q5jkl", "QTC 1 Albany"),
        ('B', "tech@ww", "q3def@q1abc", "Antenna"),
        ('T', "12345@ntsca", "q4ghi@q4ghi", "QTC 2 Fresno"),
    ];
    store
        .call(move |s| {
            s.transaction(|tx| {
                let a = tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
                for (kind, to, from, subject) in messages {
                    let m = tx.insert_message(&ferrite_store::NewMessage {
                        kind: Some(kind),
                        to_addr: Some(to.into()),
                        from_addr: Some(from.into()),
                        subject: Some(subject.into()),
                        raw: format!("Subject: {subject}\r\n\r\nbody\r\n").into_bytes(),
                        origin: "test".into(),
                        ..Default::default()
                    })?;
                    tx.add_to_area(m, a, None)?;
                }
                Ok(())
            })
        })
        .await
        .unwrap()
        .unwrap();
    let all = ["Radio news", "QTC 1 Albany", "Antenna", "QTC 2 Fresno"];
    // What `cmd` lists, after `before`: the subjects shown.
    let lists = |before: &'static [&'static str], cmd: &'static str| {
        let cx = &cx;
        async move {
            let mut lines = vec!["q3def", "secret-3", "A tech"];
            lines.extend_from_slice(before);
            lines.extend(["X", cmd, "B"]);
            let (_, out) = session(cx, &lines).await;
            let after = out.rsplit_once("Expert mode").map(|(_, a)| a.to_string()).unwrap();
            all.iter().filter(|s| after.contains(*s)).copied().collect::<Vec<_>>()
        }
    };
    assert_eq!(lists(&["R 1"], "L").await, ["QTC 1 Albany", "Antenna", "QTC 2 Fresno"]);
    assert_eq!(lists(&["R 1"], "LA").await, all);
    assert_eq!(lists(&[], "L 2 3").await, ["QTC 1 Albany", "Antenna"]);
    assert_eq!(lists(&[], "LT").await, ["QTC 1 Albany", "QTC 2 Fresno"]);
    assert_eq!(lists(&[], "LB").await, ["Radio news", "Antenna"]);
    assert_eq!(lists(&[], "LS antenna").await, ["Antenna"]);
    assert_eq!(lists(&[], "L> 10001").await, ["QTC 1 Albany"]);
    assert_eq!(lists(&[], "L< q4ghi").await, ["Radio news", "QTC 2 Fresno"]);
    assert_eq!(lists(&[], "L@ntsca").await, ["QTC 2 Fresno"]);
    assert_eq!(lists(&[], "L@ NTSNY").await, ["QTC 1 Albany"]);
    assert!(lists(&[], "LS").await.is_empty());
}

/// Where JNOS and MBL differ, JNOS's meaning: N lists nodes and NAME
/// registers a name; OP is the operator (not at the keyboard), XM the page
/// length, Q the callbook (none), M and ML who's on and who has been.
#[tokio::test]
async fn jnos_meanings_where_they_differ() {
    let (cx, store) = context(vec![]);
    let (ended, out) = session(
        &cx,
        &["q3def", "secret-3", "N", "NAME Robin", "NAME", "OP", "XM 0", "Q", "M", "ML", "B"],
    )
    .await;
    assert_eq!(ended, Ended::Bye, "Q doesn't log off: {out}");
    assert!(out.contains("No NET/ROM nodes known."), "N is the node list: {out}");
    assert!(out.contains("Name: Robin"), "NAME registers, NAME alone shows: {out}");
    assert!(out.contains("The sysop isn't at the keyboard. Leave a message: SP Q1ABC"), "{out}");
    assert!(out.contains("There's no callbook here."), "{out}");
    assert!(out.contains("Online: "), "{out}");
    assert!(
        out.lines()
            .any(|l| l.trim_start_matches("q3def> ").starts_with("Q3DEF ") && l.contains("UTC")),
        "ML: {out}"
    );
    let name =
        store.call(|s| s.user_by_login("Q3DEF")).await.unwrap().unwrap().and_then(|u| u.name);
    assert_eq!(name.as_deref(), Some("Robin"));
}

/// JNOS's reading habits: a bare number reads that message, and Enter the
/// next once one has been read here (not before: a bare CR is common over
/// the air). VM reads the unread with every header.
#[tokio::test]
async fn a_number_reads_and_enter_reads_the_next() {
    let (cx, _) = context(vec![]);
    let out = with_bulletins(&cx, &["PAGE 0", "A tech", "", "1", "", "", "B"]).await;
    let first = out.find("Message #1").expect("1 read");
    assert!(out[first..].contains("Message #2"), "Enter read the next: {out}");
    assert!(out.contains("No more messages here."), "{out}");
    assert_eq!(out.matches("Message #1").count(), 1, "Enter before any read reads nothing: {out}");
    let (cx, _) = context(vec![]);
    let out = with_bulletins(&cx, &["PAGE 0", "A tech", "VM", "B"]).await;
    assert!(out.contains("Message #1") && out.contains("Message #2"), "{out}");
    assert!(out.contains("Message-ID:") || out.contains("Message-Id:"), "with headers: {out}");
}

/// KA kills everything in your own mailbox (only there); KU brings back what
/// this session killed, under a new number. SC sends copies to the Cc list;
/// SF sends a copy of a message on.
#[tokio::test]
async fn kill_all_unkill_copies_and_forward() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(
        &cx,
        &["q1abc", "sysop-pw", "SC q3def", "Hello", "first line", "/EX", "q1abc, q4ghi", "B"],
    )
    .await;
    assert_eq!(out.matches("Message queued").count(), 3, "to q3def, and two copies: {out}");
    let (_, out) = session(
        &cx,
        &[
            "q3def", "secret-3", "PAGE 0", "A tech", "KA", "A q3def", "R 1", "SF q5jkl", "KA", "L",
            "KU 1", "LA", "B",
        ],
    )
    .await;
    assert!(out.contains("KA kills everything in your own mailbox only."), "{out}");
    assert!(out.matches("Message queued").count() == 1, "SF sent a copy: {out}");
    assert!(out.contains("Message 1 killed."), "{out}");
    assert!(out.contains("Message 1 restored as #"), "{out}");
    assert!(out.rsplit_once("restored").unwrap().1.contains("Hello"), "back in the list: {out}");
}

/// The welcome message (JNOS's motd) comes after the greeting.
#[tokio::test]
async fn the_motd_follows_the_greeting() {
    let (cx, _) = context(vec![]);
    cx.config.set(ferrite_config::Mailbox {
        motd: Some("NTS desk open: LT lists the traffic.".into()),
        ..Default::default()
    });
    let (_, out) = session(&cx, &["q3def", "secret-3", "B"]).await;
    let hello = out.find("Hello Pat.").expect("greeted");
    assert!(out[hello..].contains("NTS desk open: LT lists the traffic."), "{out}");
}

/// A node at the far end of `C`: greets, answers each line, and on BYE says
/// 73 and disconnects. Q5JKL-7 can't be reached; Q4GHI-7 never answers;
/// Q3DEF-7 greets, then takes nothing more (as a stalled circuit).
#[derive(Debug, Default)]
struct FarNode {
    asked: std::sync::Mutex<Vec<(String, String)>>,
    heard: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// Set once a connect to Q4GHI-7 is given up (its future dropped).
    given_up: Arc<std::sync::atomic::AtomicBool>,
    /// Set once the session has let go of the Q3DEF-7 circuit.
    released: Arc<std::sync::atomic::AtomicBool>,
}

/// Sets its flag when dropped.
struct OnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl ferrite_mailbox::Onward for FarNode {
    fn connect_on(
        &self,
        user: &str,
        port: &str,
        dest: &str,
    ) -> ferrite_mailbox::onward::Connecting<'_> {
        self.asked.lock().unwrap().push((user.into(), format!("{port} {dest}")));
        Box::pin(async { Err(io::Error::other("no answer on that port")) })
    }

    fn connect(&self, user: &str, dest: &str) -> ferrite_mailbox::onward::Connecting<'_> {
        self.asked.lock().unwrap().push((user.into(), dest.into()));
        if dest == "Q4GHI-7" {
            let guard = OnDrop(self.given_up.clone());
            return Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            });
        }
        if dest == "Q3DEF-7" {
            let released = OnDrop(self.released.clone());
            return Box::pin(async move {
                let (from_tx, from) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
                let (to, to_rx) =
                    tokio::sync::mpsc::channel::<ferrite_mailbox::onward::RelayLine>(1);
                tokio::spawn(async move {
                    let _held = to_rx;
                    from_tx.send(b"Welcome to QDEF\rq3def> ".to_vec()).await.unwrap();
                    from_tx.closed().await;
                    drop(released);
                });
                Ok(ferrite_mailbox::OnwardLink { from, to })
            });
        }
        let reachable = dest != "Q5JKL-7";
        let heard = self.heard.clone();
        Box::pin(async move {
            if !reachable {
                return Err(io::Error::other("no route to that node"));
            }
            let (from_tx, from) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
            let (to, mut to_rx) =
                tokio::sync::mpsc::channel::<ferrite_mailbox::onward::RelayLine>(8);
            tokio::spawn(async move {
                // A prompt with no line ending, as BBSs send them.
                from_tx.send(b"Welcome to QXYZ\rq2xyz> ".to_vec()).await.unwrap();
                while let Some(line) = to_rx.recv().await {
                    let line = line.bytes;
                    heard.lock().unwrap().push(line.clone());
                    if line == b"BYE\r" {
                        from_tx.send(b"73\r".to_vec()).await.unwrap();
                        return;
                    }
                    let text = String::from_utf8_lossy(&line).trim_end().to_string();
                    let answer = format!("you said {text}\rq2xyz> ");
                    from_tx.send(answer.into_bytes()).await.unwrap();
                }
            });
            Ok(ferrite_mailbox::OnwardLink { from, to })
        })
    }
}

/// `C`: an alias from the node table, a circuit from the user's call, each
/// line out with CR, the far end's prompt shown as it comes, and back at
/// the BBS when the far end disconnects.
#[tokio::test]
async fn connect_through_the_node() {
    let (cx, _) = context(vec![]);
    *cx.nodes.lock().unwrap() = vec![ferrite_mailbox::NodeInfo {
        alias: "QXYZ".into(),
        call: "Q2XYZ-7".into(),
        routes: vec![("Q2XYZ-7".into(), 203, 6)],
    }];
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let (_, out) =
        session(&cx, &["q3def", "secret-3", "C qxyz", "hello", "BYE", "(later)", "B"]).await;
    assert_eq!(*node.asked.lock().unwrap(), [("Q3DEF".to_string(), "Q2XYZ-7".to_string())]);
    assert_eq!(*node.heard.lock().unwrap(), [b"hello\r".to_vec(), b"BYE\r".to_vec()]);
    assert!(out.contains("Trying Q2XYZ-7... (A aborts)\nConnected to Q2XYZ-7."), "{out}");
    assert!(out.contains("Welcome to QXYZ\r\nq2xyz> "), "{out}");
    assert!(out.contains("you said hello\r\n"), "{out}");
    assert!(out.contains("73\r\n\nBack at Q1ABC."), "{out}");
    assert!(
        out.contains(
            "Back at Q1ABC.
q3def> 73! Thank you"
        ),
        "the session goes on: {out}"
    );

    // A node that can't be reached says why; a call not in the table is
    // tried as given.
    let (_, out) = session(&cx, &["q3def", "secret-3", "C q5jkl-7", "B"]).await;
    assert!(out.contains("Q5JKL-7: no route to that node"), "{out}");
}

/// `C` to a node that doesn't answer: a line typed meanwhile isn't a
/// command (nor Enter alone an abort); `A` gives up at once, and the
/// session goes on.
#[tokio::test]
async fn a_connect_that_hangs_is_aborted_with_a() {
    let (cx, _) = context(vec![]);
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let (_, out) = session(&cx, &["q3def", "secret-3", "C q4ghi-7", "L", "", "a", "B"]).await;
    assert!(out.contains("Trying Q4GHI-7... (A aborts)"), "{out}");
    assert_eq!(out.matches("Still trying; A aborts.").count(), 2, "L and Enter: {out}");
    assert!(out.contains("Aborted."), "{out}");
    assert!(!out.contains("No messages") && !out.contains("Msg#"), "L wasn't run: {out}");
    assert!(out.contains("73! Thank you"), "the session goes on: {out}");
    assert!(node.heard.lock().unwrap().is_empty());
    assert!(node.given_up.load(std::sync::atomic::Ordering::SeqCst), "the connect given up");
}

/// A circuit whose far end has stopped taking data (M06): what the user
/// types waits for it, but the relay still sees the user hang up, and lets
/// the circuit go.
#[tokio::test]
async fn hanging_up_on_a_stalled_circuit_ends_the_relay() {
    let (cx, _) = context(vec![]);
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let lines = ["q3def", "secret-3", "C q3def-7", "one", "two", "three"];
    let (_, out) = tokio::time::timeout(std::time::Duration::from_secs(5), session(&cx, &lines))
        .await
        .expect("the relay ends with the caller");
    assert!(out.contains("Connected to Q3DEF-7."), "{out}");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !node.released.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the circuit let go");
}

/// More pasted into `C` than a stalled far end will take, past the relay
/// limit (M06): the user is told, the session ends with the overflow, and
/// what was pasted after is never run as commands.
#[tokio::test]
async fn pasting_past_the_relay_limit_ends_the_session() {
    use ferrite_mailbox::gateway::{RELAY_QUEUE_LIMIT, overflowed};
    let (cx, _) = context(vec![]);
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let line = "x".repeat(4000);
    let mut lines = vec!["q3def", "secret-3", "C q3def-7"];
    lines.extend(std::iter::repeat_n(line.as_str(), RELAY_QUEUE_LIMIT / 4000 + 2));
    lines.extend(["L", "B"]);
    let mut t = Script::new(&lines);
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run(&mut t, &cx, Identity::Password),
    )
    .await
    .expect("ended at once");
    let e = ended.expect_err("ended by the overflow");
    assert!(overflowed(&e).is_some_and(|q| q <= RELAY_QUEUE_LIMIT), "{e}");
    let out = &t.output;
    assert!(
        out.contains(
            "More than 256 KiB typed ahead of Q3DEF-7, which isn't taking it; disconnecting."
        ),
        "{out}"
    );
    assert!(!out.contains("Msg#") && !out.contains("No messages") && !out.contains("73!"), "{out}");
    assert_eq!(t.input.iter().filter(|l| *l == "L").count(), 1, "never read");
}

/// The user hangs up during `C` (M06, live): the session ends as a
/// disconnect, not a failure, though "Back at" finds the connection gone.
#[tokio::test]
async fn hanging_up_during_c_is_a_disconnect() {
    let (cx, _) = context(vec![]);
    *cx.onward.lock().unwrap() = Some(Arc::new(FarNode::default()));
    let mut t = Script::new(&["q3def", "secret-3", "C q2xyz-7", "hello"]);
    t.hangs_up = true;
    let ended = run(&mut t, &cx, Identity::Password).await.expect("no failure");
    assert!(matches!(ended, Ended::Disconnected), "{ended:?}");
    assert!(t.output.contains("Connected to Q2XYZ-7."), "{}", t.output);
}

/// The caller hangs up while `C` is still waiting (M05): the connect is
/// given up then, not when it would have answered, and the session ends.
/// (The node, its waiter gone, disconnects an answer that comes later.)
#[tokio::test]
async fn hanging_up_during_a_connect_gives_it_up() {
    let (cx, _) = context(vec![]);
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let lines = ["q3def", "secret-3", "C q4ghi-7"];
    let (_, out) = tokio::time::timeout(std::time::Duration::from_secs(5), session(&cx, &lines))
        .await
        .expect("the session ends with the caller");
    assert!(out.contains("Trying Q4GHI-7... (A aborts)"), "{out}");
    assert!(node.given_up.load(std::sync::atomic::Ordering::SeqCst), "the connect given up");
    assert!(node.heard.lock().unwrap().is_empty());
}

#[tokio::test]
async fn connect_is_refused_when_it_should_be() {
    let (cx, store) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "C", "C qxyz", "B"]).await;
    assert!(out.contains("Usage: C node"), "{out}");
    assert!(out.contains("There's no NET/ROM node here."), "{out}");

    // An account that can't send can't put its call on the network.
    store
        .call(|s| {
            s.transaction(|tx| {
                let id =
                    tx.upsert_user(&UserRecord { login: "Q4GHI".into(), ..Default::default() })?;
                tx.set_password_hash(id, &ferrite_store::auth::hash_password("pw-4").unwrap())?;
                tx.set_roles(id, "user,no-send")
            })
        })
        .await
        .unwrap()
        .unwrap();
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let (_, out) = session(&cx, &["q4ghi", "pw-4", "C qxyz", "B"]).await;
    assert!(out.contains("This account can't connect out."), "{out}");
    assert!(node.asked.lock().unwrap().is_empty());

    // Nor does an isolated station.
    let cx = cx.isolated(true);
    let (_, out) = session(&cx, &["q3def", "secret-3", "C qxyz", "B"]).await;
    assert!(out.contains("Connecting out is off while this station is isolated."), "{out}");
    assert!(node.asked.lock().unwrap().is_empty());
}

/// A new user is asked for what they haven't registered. A home BBS White
/// Pages knows is offered to confirm, not saved for them, and `NH` takes
/// only an address the network can read.
#[tokio::test]
async fn registration_asks_and_white_pages_only_suggests() {
    let (cx, store) = context(vec![]);
    store
        .call(|s| {
            s.transaction(|tx| {
                tx.upsert_wp_user("Q5JKL", "Q2XYZ", 100, "wp-update")?;
                tx.upsert_wp_bbs("Q2XYZ", "Q2XYZ.#NJ.USA.NOAM", 100, "wp-update").map(|_| ())
            })
        })
        .await
        .unwrap()
        .unwrap();
    // A first visit, as a guest: both asked for, and White Pages' answer offered.
    let (_, out) = session(&cx, &["q5jkl", "NH", "B"]).await;
    assert!(out.contains("Please register: NAME <your name>, then NH <your home BBS>."), "{out}");
    assert!(
        out.contains(
            "White Pages lists your home BBS as Q2XYZ.#NJ.USA.NOAM. If that's right: NH Q2XYZ.#NJ.USA.NOAM"
        ),
        "{out}"
    );
    assert!(out.contains("Home BBS: -"), "not saved for them: {out}");

    // NH refuses what isn't a BBS address, and saves what is.
    let (_, out) = session(&cx, &["q5jkl", "NH my home", "NH Q2XYZ-1", "NH", "B"]).await;
    assert_eq!(out.matches("Not saved:").count(), 2, "{out}");
    assert!(out.contains("A home BBS is one word"), "{out}");
    assert!(out.contains("Home BBS: -"), "{out}");
    let (_, out) = session(&cx, &["q5jkl", "NH q2xyz.#nj.usa.noam", "NH", "B"]).await;
    assert!(out.contains("Home BBS: Q2XYZ.#NJ.USA.NOAM"), "{out}");

    // Then only the name is asked for, and White Pages isn't mentioned.
    let (_, out) = session(&cx, &["q5jkl", "NAME Sam", "B"]).await;
    assert!(out.contains("Please register your name: NAME <your name>."), "{out}");
    assert!(!out.contains("White Pages lists"), "{out}");
    // And with both, nothing.
    let (_, out) = session(&cx, &["q5jkl", "B"]).await;
    assert!(out.contains("Hello Sam.") && !out.contains("Please register"), "{out}");

    // A home saved before NH checked is pointed out, and asked for again.
    store
        .call(|s| {
            let id = s.user_by_login("Q5JKL")?.unwrap().id;
            s.transaction(|tx| tx.update_profile(id, None, Some("MY HOME"), None, None))
        })
        .await
        .unwrap()
        .unwrap();
    let (_, out) = session(&cx, &["q5jkl", "B"]).await;
    assert!(out.contains("Your home BBS, MY HOME, isn't a BBS address."), "{out}");
    assert!(out.contains("Please register your home BBS: NH <its call>."), "{out}");
    assert!(out.contains("White Pages lists your home BBS as Q2XYZ.#NJ.USA.NOAM"), "{out}");
}

/// `C port call`: straight over AX.25 on a port, from the user's call, the
/// call as given (no alias lookup); what the node says when it can't, the
/// user is told.
#[tokio::test]
async fn connect_on_a_port() {
    let (cx, _) = context(vec![]);
    let node = Arc::new(FarNode::default());
    *cx.onward.lock().unwrap() = Some(node.clone());
    let (_, out) = session(&cx, &["q3def", "secret-3", "C TO-Q2 q5jkl", "C a b c", "B"]).await;
    assert_eq!(node.asked.lock().unwrap().as_slice(), [("Q3DEF".into(), "TO-Q2 Q5JKL".into())]);
    assert!(out.contains("Trying Q5JKL on TO-Q2..."), "{out}");
    assert!(out.contains("Q5JKL: no answer on that port"), "{out}");
    assert!(out.contains("or C port call"), "three words: the usage: {out}");
}

/// `PORTS`: the node's AX.25 ports, the names `C port call` takes, each
/// with its neighbor, link, and when it was last heard; none without a node.
#[tokio::test]
async fn ports_lists_the_node_s_ports() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "P", "B"]).await;
    assert!(out.contains("No AX.25 ports here."), "{out}");
    *cx.ports.lock().unwrap() = vec![ferrite_mailbox::PortInfo {
        name: "TO-Q2".into(),
        neighbor: "Q2XYZ-7".into(),
        link: "connected".into(),
        heard: Some(jiff::Timestamp::now().as_second() - 120),
    }];
    let (_, out) = session(&cx, &["q3def", "secret-3", "PORTS", "B"]).await;
    let row = out.lines().find(|l| l.starts_with("TO-Q2")).unwrap_or_else(|| panic!("{out}"));
    assert!(
        row.contains("Q2XYZ-7") && row.contains("connected") && row.contains("2 min ago"),
        "{row}"
    );
    assert!(out.contains("C port call connects"), "{out}");
}

/// `SENT`: what the user sent, newest first, and where each went (one
/// waiting for the partner, one with no route held for the sysop); `SENT
/// n` reads one, and only one of theirs.
#[tokio::test]
async fn sent_lists_what_was_sent_and_where_it_went() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "SENT", "B"]).await;
    assert!(out.contains("You haven't sent anything from here."), "{out}");
    let send = ["SP q4ghi@q2xyz.ny.usa.noam", "Sked tonight", "80 m at 0100Z?", "/EX"];
    let no_route = ["SP q5jkl@q9zzz", "Lost one", "Nowhere to go.", "/EX"];
    let lines: Vec<&str> =
        ["q3def", "secret-3"].into_iter().chain(send).chain(no_route).chain(["B"]).collect();
    session(&cx, &lines).await;
    let (_, out) = session(&cx, &["q3def", "secret-3", "SENT", "B"]).await;
    let row = out.lines().find(|l| l.contains("Sked tonight")).unwrap_or_else(|| panic!("{out}"));
    assert!(row.contains("q4ghi@q2xyz.ny.") && row.contains("waiting for Q2XYZ"), "{row}");
    let held = out.lines().find(|l| l.contains("Lost one")).unwrap_or_else(|| panic!("{out}"));
    assert!(held.contains("held for the sysop"), "{held}");
    assert!(out.find("Lost one") < out.find("Sked tonight"), "newest first: {out}");
    let n: i64 = row.split_whitespace().next().unwrap().parse().unwrap();
    let (_, out) = session(&cx, &["q3def", "secret-3", &format!("SENT {n}"), "B"]).await;
    assert!(out.contains(&format!("Sent #{n}")) && out.contains("80 m at 0100Z?"), "{out}");
    assert!(out.contains("Where: waiting for Q2XYZ"), "{out}");
    // Someone else's isn't theirs to read.
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", &format!("SENT {n}"), "B"]).await;
    assert!(out.contains(&format!("You haven't sent a message {n}.")), "{out}");
}

/// `mbox newmail`: at login, the areas with mail that came since the last
/// one and is still unread, as JNOS lists them; a held message doesn't
/// count, nor an area the user can't read.
#[tokio::test]
async fn new_mail_areas_at_login() {
    let (cx, store) = context(vec![]);
    store
        .call(|s| {
            let now = jiff::Timestamp::now().as_second();
            let id = s.user_by_login("Q3DEF")?.unwrap().id;
            s.transaction(|tx| {
                tx.touch_login(id, now - 3600)?;
                let tech = tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
                let private = tx.ensure_area("q4ghi", None, AreaKind::Private, false)?;
                let wx = tx.ensure_area("wx", None, AreaKind::Public, true)?;
                for (area, hold) in
                    [(tech, None), (private, None), (wx, Some(&ferrite_store::Hold::Manual))]
                {
                    let m = tx.insert_message(&ferrite_store::NewMessage {
                        kind: Some('B'),
                        received_at: Some(now),
                        raw: b"Subject: x\r\n\r\nx\r\n".to_vec(),
                        origin: "test".into(),
                        ..Default::default()
                    })?;
                    tx.add_to_area(m, area, hold)?;
                }
                Ok(())
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (_, out) = session(&cx, &["q3def", "secret-3", "B"]).await;
    let line =
        out.lines().find(|l| l.starts_with("New mail in:")).unwrap_or_else(|| panic!("{out}"));
    assert_eq!(line, "New mail in: tech", "not someone else's mailbox, not held: {out}");
}

/// `JHEARD`: the stations heard on the node's ports, latest first; nothing
/// without a node.
#[tokio::test]
async fn jheard_lists_who_was_heard() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "J", "B"]).await;
    assert!(out.contains("Nothing heard."), "{out}");
    let now = jiff::Timestamp::now().as_second();
    *cx.heard.lock().unwrap() = vec![
        ferrite_mailbox::HeardInfo {
            call: "Q3DEF".into(),
            port: "TO-Q2".into(),
            last: now - 7200,
            frames: 3,
        },
        ferrite_mailbox::HeardInfo {
            call: "Q2XYZ-7".into(),
            port: "TO-Q2".into(),
            last: now,
            frames: 41,
        },
    ];
    let (_, out) = session(&cx, &["q3def", "secret-3", "JHEARD", "B"]).await;
    let first = out.find("Q2XYZ-7").unwrap_or_else(|| panic!("{out}"));
    assert!(first < out.find("Q3DEF ").unwrap(), "latest first: {out}");
    assert!(out.contains("just now") && out.contains("2 h ago") && out.contains("41"), "{out}");
}

/// The convers call (JNOS's `convers mycall`): the caller, by callsign, goes
/// straight into chat, and leaving it ends the session; with no convers
/// here, they're told so.
#[tokio::test]
async fn the_convers_call_goes_straight_into_chat() {
    let (cx, _) = context(vec![]);
    let caller: ferrite_core::Callsign = "Q3DEF".parse().unwrap();
    let mut t = Script::new(&[]);
    ferrite_mailbox::conference(&mut t, &cx, caller.clone()).await.unwrap();
    assert!(t.output.contains("There's no convers here."), "{}", t.output);

    let hub = ferrite_convers::Hub::new(ferrite_convers::Options {
        host: "q1abc".into(),
        linked: false,
        default_channel: 0,
        max_channels: 20,
    });
    let cx = cx.with_chat(hub.clone());
    let mut t = Script::new(&["Good evening", "/q"]);
    ferrite_mailbox::conference(&mut t, &cx, caller).await.unwrap();
    assert!(!t.output.contains("login:"), "no login prompt: {}", t.output);
    assert!(t.output.trim_end().ends_with("73!"), "{}", t.output);
    assert!(hub.members(0).is_empty(), "gone from the channel once done");
}

/// Internet mail that failed for good isn't said to be waiting: `SENT`
/// and `SENT n` name each recipient with how it went.
#[tokio::test]
async fn sent_says_which_email_failed_for_good() {
    let (cx, store) = context(vec![]);
    let n = store
        .call(|s| {
            s.transaction(|tx| {
                let id = tx.insert_message(&ferrite_store::NewMessage {
                    kind: Some('P'),
                    to_addr: Some("one@example.org".into()),
                    from_addr: Some("q3def@q1abc".into()),
                    subject: Some("Failed mail".into()),
                    raw: b"From: q3def@q1abc
To: one@example.org, two@example.org
Subject: Failed mail

Body
"
                    .to_vec(),
                    origin: "smtp:Q3DEF".into(),
                    ..Default::default()
                })?;
                for (rcpt, state) in [("one@example.org", "rejected"), ("two@example.org", "sent")]
                {
                    tx.queue_delivery(id, "SMTP", Some(rcpt), false)?;
                    let key = ferrite_store::QueueKey::new(id, "SMTP", Some(rcpt));
                    assert!(tx.set_delivery_state(&key, state, None)?);
                }
                Ok(id)
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (_, out) = session(&cx, &["q3def", "secret-3", "SENT", &format!("SENT {n}"), "B"]).await;
    assert!(out.contains("Failed mail"), "{out}");
    assert!(!out.contains("waiting to be emailed"), "{out}");
    // Both in the list and in the detail (`Where:`).
    for said in
        ["email failed for good, not retried: one@example.org", "emailed to two@example.org"]
    {
        assert_eq!(out.matches(said).count(), 2, "{said}: {out}");
    }
}

/// SENT tells an email being sent now from one a stop cut off: the second
/// is "outcome unknown", not "being emailed", and KS has nothing to stop.
#[tokio::test]
async fn sent_tells_a_live_email_from_an_interrupted_one() {
    let (cx, store) = context(vec![]);
    let id = store
        .call(|s| {
            let id = s
                .transaction(|tx| {
                    let id = tx.insert_message(&ferrite_store::NewMessage {
                        origin: "smtp:Q3DEF".into(),
                        kind: Some('P'),
                        from_addr: Some("q3def@q1abc".into()),
                        to_addr: Some("one@example.org".into()),
                        subject: Some("Status check".into()),
                        raw: b"Subject: Status check\r\n\r\nbody\r\n".to_vec(),
                        ..Default::default()
                    })?;
                    tx.queue_delivery(id, "SMTP", Some("one@example.org"), false)?;
                    Ok(id)
                })
                .unwrap();
            let key = ferrite_store::QueueKey::new(id, "SMTP", Some("one@example.org"));
            assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
            id
        })
        .await
        .unwrap();
    let detail = format!("SENT {id}");
    let lines = ["q3def", "secret-3", "SENT", &detail, "B"];
    let (_, live) = session(&cx, &lines).await;
    assert_eq!(live.matches("being emailed to one@example.org").count(), 2, "{live}");
    store
        .call(|s| assert_eq!(s.transaction(|tx| tx.recover_offers()).unwrap(), (0, 1)))
        .await
        .unwrap();
    let (_, recovered) = session(&cx, &lines).await;
    assert_eq!(recovered.matches("email outcome unknown").count(), 2, "{recovered}");
    assert_eq!(
        recovered.matches("one@example.org").count(),
        live.matches("one@example.org").count()
    );
    assert!(
        !recovered.contains("being emailed") && !recovered.contains("waiting to be emailed"),
        "{recovered}"
    );
    let (_, reply) = session(&cx, &["q3def", "secret-3", &format!("KS {id}"), "B"]).await;
    assert!(reply.contains("Nothing of") && !reply.contains("being sent to"), "{reply}");
}

/// A doubled @ is refused when the message is begun, before its subject
/// and body are typed, and nothing is stored.
#[tokio::test]
async fn a_doubled_at_is_refused_at_once() {
    let (cx, _) = context(vec![]);
    let (_, out) = session(&cx, &["q3def", "secret-3", "SP q4ghi@@q2xyz", "B"]).await;
    assert!(out.contains("Not an address: q4ghi@@q2xyz (two @ together)."), "{out}");
    assert!(!out.contains("Subject:"), "{out}");
    let (_, out) = session(&cx, &["q3def", "secret-3", "SENT", "B"]).await;
    assert!(out.contains("You haven't sent anything from here."), "{out}");
}

/// `KS n`: what hasn't gone of a message you sent is taken back; it stays
/// in what you sent, marked withdrawn. Only yours (or, for the sysop,
/// anyone's).
#[tokio::test]
async fn ks_takes_back_what_hasnt_gone() {
    let (cx, store) = context(vec![]);
    let send = ["SP q4ghi@q2xyz.ny.usa.noam", "Sked tonight", "80 m at 0100Z?", "/EX"];
    let lines: Vec<&str> = ["q3def", "secret-3"].into_iter().chain(send).chain(["B"]).collect();
    session(&cx, &lines).await;
    let (_, out) = session(&cx, &["q3def", "secret-3", "SENT", "B"]).await;
    let row = out.lines().find(|l| l.contains("Sked tonight")).unwrap_or_else(|| panic!("{out}"));
    let n: i64 = row.split_whitespace().next().unwrap().parse().unwrap();
    let (_, out) =
        session(&cx, &["q3def", "secret-3", &format!("KS {n}"), &format!("SENT {n}"), "B"]).await;
    assert!(out.contains(&format!("#{n} won't go to Q2XYZ now.")), "{out}");
    assert!(out.contains("Where: withdrawn from Q2XYZ"), "{out}");
    let due = store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(due.is_empty(), "still queued: {due:?}");
    let (_, out) = session(&cx, &["q3def", "secret-3", &format!("KS {n}"), "B"]).await;
    assert!(out.contains(&format!("Nothing of #{n} left to stop: withdrawn from Q2XYZ.")), "{out}");
    // Not someone else's; the sysop's may.
    let (_, out) = session(&cx, &["q1abc", "sysop-pw", &format!("KS {n}"), "B"]).await;
    assert!(out.contains(&format!("Nothing of #{n} left to stop")), "{out}");
}

/// Killing the last live copy of a message withdraws what hasn't gone of
/// it (as JNOS doesn't forward a killed message); undoing the kill sends it
/// again.
#[tokio::test]
async fn a_killed_message_isnt_forwarded() {
    let (cx, _) = context(vec![]);
    let lines = [
        "q3def",
        "secret-3",
        "SB tech@ww",
        "Net tonight",
        "On 3.950 at 0100Z.",
        "/EX",
        "A tech",
        "K 1",
        "SENT",
        "KU 1",
        "SENT",
        "B",
    ];
    let (_, out) = session(&cx, &lines).await;
    assert!(out.contains("Message 1 killed.\n  It won't go to Q2XYZ now."), "{out}");
    let rows: Vec<&str> = out.lines().filter(|l| l.contains("Net tonight")).collect();
    assert_eq!(rows.len(), 2, "{out}");
    assert!(rows[0].contains("withdrawn from Q2XYZ"), "{}", rows[0]);
    assert!(rows[1].contains("waiting for Q2XYZ"), "after KU: {}", rows[1]);
}

/// KS, then a kill of the same message and KU: the kill withdrew nothing,
/// so undoing it sends nothing; the sender's stop stands.
#[tokio::test]
async fn undoing_a_kill_doesnt_undo_an_earlier_ks() {
    let (cx, store) = context(vec![]);
    session(&cx, &["q3def", "secret-3", "SB tech@ww", "Cancelled bulletin", "body", "/EX", "B"])
        .await;
    let n = store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap()[0].message_id;
    let (_, out) = session(
        &cx,
        &["q3def", "secret-3", &format!("KS {n}"), "A tech", "K 1", "KU 1", "SENT", "B"],
    )
    .await;
    assert!(out.contains("won't go to Q2XYZ now.") && out.contains("Message 1 killed."), "{out}");
    let due = store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(due.is_empty(), "KU restored an earlier KS: {out}");
}

/// A send to two addresses is stored once each and is one entry in SENT:
/// KS stops both, and says so by address.
#[tokio::test]
async fn ks_stops_every_copy_of_a_send() {
    let (cx, store) = context(vec![]);
    let n = store.call(|s| s.transaction(|tx| {
        let mut ids=Vec::new();
        for address in ["one@example.org", "two@example.org"] {
            let id=tx.insert_message(&ferrite_store::NewMessage {
                kind:Some('P'), to_addr:Some(address.into()), from_addr:Some("q3def@q1abc".into()),
                origin:"smtp:Q3DEF".into(), subject:Some("Grouped".into()),
                raw:b"From: q3def@q1abc\r\nTo: one@example.org, two@example.org\r\nSubject: Grouped\r\n\r\nBody\r\n".to_vec(),
                ..Default::default()
            })?;
            tx.queue_delivery(id,"SMTP",Some(address),false)?;
            ids.push(id);
        }
        Ok(ids[0])
    })).await.unwrap().unwrap();
    let (_, out) =
        session(&cx, &["q3def", "secret-3", "SENT", &format!("KS {n}"), &format!("SENT {n}"), "B"])
            .await;
    let (_, rows) = store.call(move |s| s.sent_where(n)).await.unwrap().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.state == "withdrawn"), "a recipient remained pending: {out}");
    assert!(out.contains("won't go to one@example.org, two@example.org now."), "{out}");
}

/// KS while the message is being offered: it says so, rather than claiming
/// it stopped, and the offer's outcome decides.
#[tokio::test]
async fn ks_says_when_a_message_is_in_flight() {
    let (cx, store) = context(vec![]);
    session(&cx, &["q3def", "secret-3", "SB tech@ww", "Going now", "body", "/EX", "B"]).await;
    let claimed = store.call(|s| s.claim_offers("Q2XYZ", 0, 10, 1)).await.unwrap().unwrap();
    let n = claimed[0].message_id;
    let (_, out) = session(&cx, &["q3def", "secret-3", &format!("KS {n}"), "B"]).await;
    assert!(
        out.contains(&format!("#{n}: it's being sent to Q2XYZ right now;"))
            && !out.contains("won't go to"),
        "{out}"
    );
    store
        .call(|s| s.transaction(|tx| tx.release_offers(Some("Q2XYZ"), None)))
        .await
        .unwrap()
        .unwrap();
    let state = store.call(move |s| s.offer_state(n, "Q2XYZ")).await.unwrap().unwrap();
    assert_eq!(state.as_deref(), Some("withdrawn"), "it didn't go, so it's withdrawn");
}

/// A sysop's hold, then the sender's KS, then the sysop requeues it: the
/// hold still stands, so it waits for a release rather than going.
#[tokio::test]
async fn a_requeue_after_ks_still_waits_for_the_hold() {
    let (cx, store) = context(vec![]);
    session(&cx, &["q3def", "secret-3", "SB tech@ww", "Held bulletin", "body", "/EX", "B"]).await;
    let n = store
        .call(|s| {
            let area = s.area_id("tech")?.unwrap();
            let item = &s.list_area(area, 0)?[0];
            s.transaction(|tx| {
                assert!(tx.set_hold(area, item.uid, Some(&ferrite_store::Hold::Manual))?);
                Ok(item.message_id)
            })
        })
        .await
        .unwrap()
        .unwrap();
    session(&cx, &["q3def", "secret-3", &format!("KS {n}"), "B"]).await;
    store
        .call(move |s| {
            s.transaction(|tx| tx.requeue_deliveries(n, "Q2XYZ", ferrite_store::Requeue::All))
        })
        .await
        .unwrap()
        .unwrap();
    let due = store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(due.is_empty(), "manual hold still present but the delivery is eligible");
}
