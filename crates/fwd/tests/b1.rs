//! Two stations forward to each other with FBB B1 compression over a
//! binary-clean connection, as on a NET/ROM circuit. Fake calls.

mod support;

use ferrite_core::MessageType;
use ferrite_fwd::{Forwarder, Sid, Summary};
use ferrite_mailbox::{Post, Terminal};
use ferrite_routing::{Routes, Station};
use ferrite_store::{AreaKind, Store, StoreHandle, Table};
use support::Pipe;

fn station(call: &str, partner: &str) -> Forwarder {
    station_with(call, partner, Store::open_in_memory().unwrap())
}

fn station_with(call: &str, partner: &str, mut store: Store) -> Forwarder {
    store
        .transaction(|tx| tx.ensure_area("tech", None, AreaKind::Public, true).map(|_| ()))
        .unwrap();
    let routes = format!(
        "[[partner]]\ncall = \"{partner}\"\nareas = [\"tech\"]\nqueues = [\"{q}\"]\n\n\
         [[hierarchical]]\nhost = \"*.ny.usa.noam\"\ndeliver = [\"{q}\"]\n",
        q = partner.to_ascii_lowercase()
    );
    Forwarder {
        store: StoreHandle::spawn(store),
        routes: ferrite_core::Live::new(Routes::parse("t", &routes).unwrap()),
        station: Station { callsign: call.parse().unwrap(), hosts: vec![] },
        hierarchy: format!("{call}.#NYC.NY.USA.NOAM"),
        hold_older_than: ferrite_core::Live::new(None),
        session_limit: ferrite_core::Live::new(std::time::Duration::from_secs(3600)),
        sessions: Default::default(),
    }
}

async fn post(f: &Forwarder, to: &str, kind: MessageType, subject: &str, body: &[u8]) -> String {
    let (routes, station, to, subject, body) =
        (f.routes.get(), f.station.clone(), to.to_string(), subject.to_string(), body.to_vec());
    let from = format!(
        "{}@{}",
        station.callsign.base().to_ascii_lowercase(),
        f.hierarchy.to_ascii_lowercase()
    );
    f.store
        .call(move |s| {
            ferrite_mailbox::post(
                s,
                &routes,
                &station,
                &Post {
                    kind,
                    to: &to,
                    from: &from,
                    subject: &subject,
                    body: &body,
                    bid: None,
                    origin: "test",
                    received_from: None,
                    raw: None,
                    received: None,
                    force_hold: None,
                    date_sent: None,
                },
            )
        })
        .await
        .unwrap()
        .unwrap()
        .bid
}

/// One session: `caller` calls `answerer`. Returns both summaries and what
/// each side wrote.
async fn session(caller: &Forwarder, answerer: &Forwarder) -> (Summary, Summary, Vec<u8>, Vec<u8>) {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let mut ta = Pipe::new(a);
    let mut tb = Pipe::new(b);
    let caller_call = caller.station.callsign.base().to_string();
    let answerer_call = answerer.station.callsign.base().to_string();
    let answering = async {
        // What the mailbox does on a NET/ROM circuit: the B1 SID and a prompt.
        tb.write_text(&format!("{}\n>\n", ferrite_mailbox::SID_B1)).await.unwrap();
        let sid = Sid::parse(&tb.read_line().await.unwrap().unwrap()).unwrap();
        assert!(sid.b1(), "the caller offers B1 on a binary connection: {sid}");
        let s = answerer.answer(&mut tb, &caller_call, &sid).await.unwrap();
        drop(tb.stream);
        (s, tb.written)
    };
    let calling = async {
        let s = caller.call(&mut ta, &answerer_call).await.unwrap();
        drop(ta.stream);
        (s, ta.written)
    };
    let ((c, cw), (a, aw)) = tokio::join!(calling, answering);
    (c, a, cw, aw)
}

/// A crossed call answered receive-only, with real mail: the caller's
/// bulletin is filed once, and the answering side's claimed delivery and
/// its waiting one are as they were.
async fn receive_only<T: Terminal>(mut ta: T, mut tb: T, binary: bool) {
    let caller = station("Q1ABC", "Q2XYZ");
    let receiver = station("Q2XYZ", "Q1ABC");
    post(&caller, "tech@ww", MessageType::Bulletin, "incoming", b"from caller").await;
    post(&receiver, "tech@ww", MessageType::Bulletin, "claimed", b"busy").await;
    post(&receiver, "tech@ww", MessageType::Bulletin, "waiting", b"later").await;
    let guard = receiver.sessions.begin("Q1ABC").unwrap();
    let id = receiver
        .store
        .call(|s| {
            let owner = s.next_offer_session().unwrap();
            s.claim_offers("Q1ABC", 0, 1, owner).unwrap()[0].message_id
        })
        .await
        .unwrap();
    let answer = async {
        tb.write_text(&format!("{}\n>\n", ferrite_fwd::sid::ours_for(binary))).await.unwrap();
        let sid = Sid::parse(&tb.read_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(sid.b1(), binary);
        receiver.answer_receive_only(&mut tb, "Q1ABC", &sid).await.unwrap()
    };
    let call = async { caller.call(&mut ta, "Q2XYZ").await.unwrap() };
    let (c, r) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(call, answer)
    })
    .await
    .unwrap();
    assert_eq!((c.sent, c.received, r.sent, r.received), (1, 0, 0, 1));
    let filed = area_bodies(&receiver, "tech").await;
    assert_eq!(filed.iter().filter(|m| m.contains("from caller")).count(), 1);
    receiver
        .store
        .call(move |s| {
            assert_eq!(s.offer_state(id, "Q1ABC").unwrap().as_deref(), Some("offered"));
            assert_eq!(s.forward_queue("Q1ABC", 10).unwrap().len(), 1);
        })
        .await
        .unwrap();
    drop(guard);
    assert!(receiver.sessions.begin("Q1ABC").is_some());
}

#[tokio::test]
async fn a_crossed_call_receives_in_b1_and_ascii() {
    let (a, b) = tokio::io::duplex(65536);
    receive_only(Pipe::new(a), Pipe::new(b), true).await;
    let (a, b) = tokio::io::duplex(65536);
    use ferrite_telnet::TelnetTerminal;
    receive_only(TelnetTerminal::new(a, "a"), TelnetTerminal::new(b, "b"), false).await;
}

async fn area_bodies(f: &Forwarder, area: &str) -> Vec<String> {
    let area = area.to_string();
    f.store
        .call(move |s| -> ferrite_store::Result<Vec<String>> {
            let Some(id) = s.area_id(&area)? else { return Ok(vec![]) };
            let mut out = Vec::new();
            for e in s.list_area(id, 0)? {
                let (_, raw) = s.read_message(id, e.uid, 0)?.unwrap();
                out.push(
                    String::from_utf8_lossy(&raw.raw).to_string() + &format!("\nHELD={:?}", e.held),
                );
            }
            Ok(out)
        })
        .await
        .unwrap()
        .unwrap()
}

/// The text lines written, skipping binary message blocks.
fn lines(written: &[u8]) -> Vec<String> {
    let mut text = Vec::new();
    let mut i = 0;
    while i < written.len() {
        if written[i] == 0x01 {
            i += 2 + usize::from(written[i + 1]);
            while written[i] == 0x02 {
                i += 2 + usize::from(written[i + 1]);
            }
            assert_eq!(written[i], 0x04, "a block ends with EOT");
            i += 2;
            text.push(b'\r');
        } else {
            text.push(written[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&text)
        .split('\r')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn b1_exchange_both_ways_in_batches() {
    let a = station("Q1ABC", "Q2XYZ");
    let b = station("Q2XYZ", "Q1ABC");
    // Seven bulletins: two batches. One is long enough for many blocks, with
    // 8-bit text.
    let long = "Line of a long bulletin, café.\r\n".repeat(300);
    let mut bids = Vec::new();
    for i in 0..7 {
        let body = if i == 0 { long.clone() } else { format!("Bulletin {i}.\r\n") };
        bids.push(
            post(&a, "tech@ww", MessageType::Bulletin, &format!("Subject {i}"), body.as_bytes())
                .await,
        );
    }
    post(
        &b,
        "q3def@q3def.#nyc.ny.usa.noam",
        MessageType::Personal,
        "For Q3DEF",
        b"Personal from B.\r\n",
    )
    .await;

    let (caller, answerer, cw, aw) = session(&a, &b).await;
    assert_eq!((caller.sent, caller.received), (7, 1), "{caller:?}");
    assert_eq!((answerer.sent, answerer.received), (1, 7), "{answerer:?}");

    // The shape of the exchange, as JNOS runs it.
    let cl = lines(&cw);
    assert_eq!(cl[0], ferrite_mailbox::SID_B1);
    assert!(cl[1].starts_with("FA B Q1ABC WW TECH "), "{cl:?}");
    assert_eq!(cl.iter().filter(|l| l.starts_with("FA ")).count(), 7);
    assert_eq!(cl.iter().filter(|l| *l == "F>").count(), 2, "batches of five: {cl:?}");
    let al = lines(&aw);
    assert!(al.contains(&"FS +++++".to_string()) && al.contains(&"FS ++".to_string()), "{al:?}");
    assert!(al.iter().any(|l| l.starts_with("FA P Q2XYZ Q3DEF.#NYC.NY.USA.NOAM Q3DEF ")), "{al:?}");
    // B runs out first and says FF; A, with nothing left either, ends it.
    assert_eq!(al.last().map(String::as_str), Some("FF"), "{al:?}");
    assert_eq!(cl.last().map(String::as_str), Some("FQ"), "{cl:?}");

    // B filed every bulletin, text intact, with A's R: line and a blank line
    // before the body.
    let tech = area_bodies(&b, "tech").await;
    assert_eq!(tech.len(), 7);
    let first = tech.iter().find(|m| m.contains("Subject 0")).unwrap();
    assert!(first.contains(&long), "long 8-bit body intact");
    assert!(first.contains("@:Q1ABC.#NYC.NY.USA.NOAM"), "{first}");
    assert!(first.contains(&format!("Message-Id: <{}@", bids[0])), "BID kept");
    assert!(b.store.call(|s| s.forward_queue("Q1ABC", 10)).await.unwrap().unwrap().is_empty());

    // A got B's personal message (held as a loop: routing sends it back to B).
    let held = area_bodies(&a, "hold").await;
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].contains("Personal from B."));

    // Nothing left: the caller says FF, the answerer FQ.
    let (caller, answerer, cw, aw) = session(&a, &b).await;
    assert_eq!((caller.sent, caller.received, answerer.sent, answerer.received), (0, 0, 0, 0));
    assert_eq!(lines(&cw)[1..], ["FF".to_string()]);
    assert_eq!(lines(&aw).last().map(String::as_str), Some("FQ"));

    // Offering B a message it already has is answered "-".
    let id = a.store.call(|s| s.corpus().map(|c| c[0].id)).await.unwrap().unwrap();
    a.store
        .call(move |s| {
            s.transaction(|tx| {
                tx.queue_forward(id, "Q2XYZ")?;
                tx.set_offer_state(id, "Q2XYZ", "pending").map(|_| ())
            })
        })
        .await
        .unwrap()
        .unwrap();
    let (caller, answerer, _, aw) = session(&a, &b).await;
    assert_eq!((caller.declined_by_partner, answerer.declined_by_us), (1, 1));
    assert!(lines(&aw).contains(&"FS -".to_string()));
    assert_eq!(b.store.call(|s| s.count(Table::Messages)).await.unwrap().unwrap(), 8);
    // Declined, not sent: B1's `-` doesn't say it arrived.
    let state = a.store.call(move |s| s.offer_state(id, "Q2XYZ")).await.unwrap().unwrap();
    assert_eq!(state.as_deref(), Some("declined"));
}

/// A partner's `-` is "have it or won't take it": LinBPQ 6.0.26.1 answers a
/// bulletin over its size limit that way (seen 2026-12-25), and it had been
/// recorded as sent. Now both are `declined`: not offered again, and, for
/// personal mail and traffic, a warning and a place in the sysop's list. A
/// declined bulletin is only counted. A sysop's requeue offers one again.
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_offer_is_recorded_as_declined() {
    let logs = support::capture_logs();
    let a = station("Q1ABC", "Q2XYZ");
    let personal =
        post(&a, "q3def@q3def.#nyc.ny.usa.noam", MessageType::Personal, "Hi", b"Hello.\r\n").await;
    let bulletin = post(&a, "tech@ww", MessageType::Bulletin, "Big", b"Large.\r\n").await;
    let mut t =
        support::Script::new(format!("{}\r>\rFS --\rFF\r", ferrite_mailbox::SID_B1).as_bytes());
    let summary = a.call(&mut t, "Q2XYZ").await.unwrap();
    assert_eq!((summary.sent, summary.declined_by_partner), (0, 2), "{summary:?}");

    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(q.is_empty(), "neither is offered again: {q:?}");
    let ids: Vec<i64> = a
        .store
        .call(|s| s.corpus().map(|c| c.iter().map(|m| m.id).collect()))
        .await
        .unwrap()
        .unwrap();
    for id in &ids {
        let id = *id;
        let state = a.store.call(move |s| s.offer_state(id, "Q2XYZ")).await.unwrap().unwrap();
        assert_eq!(state.as_deref(), Some("declined"), "message {id}");
    }
    let listed = a.store.call(|s| s.forward_declined(10)).await.unwrap().unwrap();
    let bids: Vec<_> = listed.iter().filter_map(|l| l.bid.clone()).collect();
    assert_eq!(bids, std::slice::from_ref(&personal), "only the personal one is listed");
    assert!(
        logs.has(&["forwarding: declined", "partner=Q2XYZ", &personal, "kind=P"]),
        "{}",
        logs.text()
    );
    assert!(!logs.has(&["forwarding: declined", &bulletin]), "{}", logs.text());

    // A sysop's requeue puts it back.
    let id = listed[0].message_id;
    let back = a
        .store
        .call(move |s| {
            s.transaction(|tx| {
                tx.requeue_deliveries(id, "Q2XYZ", ferrite_store::Requeue::Uncertain)
            })
        })
        .await
        .unwrap()
        .unwrap();
    assert!(back[0].requeued && back[0].was == "declined", "{back:?}");
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_block_ends_the_session_without_storing() {
    use ferrite_fwd::fbb;
    let b = station("Q2XYZ", "Q1ABC");
    let (x, y) = tokio::io::duplex(64 * 1024);
    let mut caller = Pipe::new(x);
    let mut tb = Pipe::new(y);
    let answering = async {
        let sid = Sid::parse("[JNOS-2.0-B1FHIM$]").unwrap();
        b.answer(&mut tb, "Q1ABC", &sid).await
    };
    let calling = async {
        caller.write_text("FA B Q1ABC WW TECH 77_Q1ABC 20\nF>\n").await.unwrap();
        assert_eq!(caller.read_line().await.unwrap().as_deref(), Some("FS +"));
        let mut block = fbb::encode_message("Bad", b"R:x\r\n\r\nHello\r\n");
        let n = block.len();
        block[n - 3] ^= 0x55; // a data byte, so the checksum fails
        caller.write_bytes(&block).await.unwrap();
        caller.read_line().await.unwrap()
    };
    let (result, reply) = tokio::join!(answering, calling);
    assert!(result.is_err(), "{result:?}");
    assert!(reply.unwrap_or_default().starts_with("***"), "the partner is told");
    assert_eq!(b.store.call(|s| s.count(Table::Messages)).await.unwrap().unwrap(), 0);
}

/// One BID offered twice in a batch: a new one is taken once and the repeat
/// deferred (`+=`); offered twice again once it's here, both are refused
/// (`--`), not one refused and one deferred. JNOS answered both ways on the
/// live link.
#[tokio::test(flavor = "multi_thread")]
async fn a_bid_offered_twice_is_deferred_only_while_new() {
    use ferrite_fwd::fbb;
    let b = station("Q2XYZ", "Q1ABC");
    let offer = "FA B Q1ABC WW TECH 78_Q1ABC 20\rFA B Q1ABC WW TECH 78_Q1ABC 20\rF>\r";
    let mut input = offer.as_bytes().to_vec();
    input.extend(fbb::encode_message("Twice", b"R:x\r\n\r\nOffered twice.\r\n"));
    input.extend(offer.as_bytes());
    input.extend(b"FQ\r");
    let mut t = support::Script::new(&input);
    let summary = b.answer(&mut t, "Q1ABC", &Sid::parse("[JNOS-2.0-B1FHIM$]").unwrap()).await;
    let fs: Vec<String> = lines(&t.written).into_iter().filter(|l| l.starts_with("FS ")).collect();
    assert_eq!(fs, ["FS +=", "FS --"], "{summary:?}");
    assert_eq!(b.store.call(|s| s.count(Table::Messages)).await.unwrap().unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn review_b1_abort_after_accept() {
    let a = station("Q1ABC", "Q2XYZ");
    post(&a, "tech@ww", MessageType::Bulletin, "test", b"example\r\n").await;
    let mut t = support::Script::new(
        format!("{}\r>\rFS +\r*** block error\r", ferrite_mailbox::SID_B1).as_bytes(),
    );
    let r = a.call(&mut t, "Q2XYZ").await;
    assert!(t.written.contains(&1));
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1, "after remote abort: {r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn review_deferred_batch() {
    let a = station("Q1ABC", "Q2XYZ");
    for _ in 0..501 {
        post(&a, "tech@ww", MessageType::Bulletin, "test", b"data\r\n").await;
    }
    let input =
        format!("{}\r>\r{}FS +\rFF\r", ferrite_mailbox::SID_B1, "FS =====\rFF\r".repeat(100));
    let mut t = support::Script::new(input.as_bytes());
    let summary = a.call(&mut t, "Q2XYZ").await.unwrap();
    assert_eq!(
        summary.sent,
        1,
        "proposals made: {}",
        lines(&t.written).iter().filter(|l| l.starts_with("FA ")).count()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn review_failed_post_ack() {
    let b = station("Q2XYZ", "Q1ABC");
    let mut t = support::Script::new(
        b"SB tech @ ww < Q1ABC $1234567890123\rsubject\rbody\r/EX\r*** Done\r",
    );
    let result = b.answer(&mut t, "Q1ABC", &ferrite_fwd::sid::ours()).await;
    let reply = String::from_utf8_lossy(&t.written);
    assert!(
        !(reply.contains("OK\r>\r") && area_bodies(&b, "tech").await.is_empty()),
        "reply={reply:?}, result={result:?}"
    );
}

/// After an interrupted message, LinBPQ 6.0.26.1 asks to resume it from
/// where it got to (`FS !6500=`, seen 2026-12-25). Treated as a deferral,
/// the partner waited for the data and the session hung until it timed
/// out, on every call. Now the whole message goes, its header saying offset
/// 0 (LinBPQ stores it whole), and it's confirmed as usual.
#[tokio::test(flavor = "multi_thread")]
async fn a_resume_request_gets_the_whole_message() {
    let a = station("Q1ABC", "Q2XYZ");
    let body = b"Interrupted once, then asked to resume.\r\n".repeat(200);
    post(&a, "tech@ww", MessageType::Bulletin, "resumed", &body).await;
    post(&a, "tech@ww", MessageType::Bulletin, "deferred", b"later\r\n").await;
    let mut t =
        support::Script::new(format!("{}\r>\rFS !6500=\rFF\r", ferrite_mailbox::SID_B1).as_bytes());
    let summary = a.call(&mut t, "Q2XYZ").await.unwrap();
    assert_eq!(summary.sent, 1);
    // What went out: one message block, from the start.
    let start = t.written.iter().position(|&b| b == 0x01).expect("a message block");
    let header = &t.written[start + 2..start + 2 + usize::from(t.written[start + 1])];
    assert_eq!(header, b"resumed\x000\x00", "offset 0");
    let mut sent = support::Script::new(&t.written[start..]);
    let m = ferrite_fwd::fbb::read_message(&mut sent).await.unwrap().unwrap();
    let text = String::from_utf8_lossy(&m.text);
    assert!(
        text.ends_with(&*String::from_utf8_lossy(&body)),
        "the whole body: {} bytes",
        m.text.len()
    );
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1, "only the deferred one is left");
    assert_eq!(q[0].subject.as_deref(), Some("deferred"));
}

/// F15: the peer accepts two messages and the connection drops right after
/// the last block goes out. Nothing confirmed their arrival, so both stay
/// queued, to be offered again.
#[tokio::test(flavor = "multi_thread")]
async fn a_disconnect_after_the_blocks_leaves_them_queued() {
    let a = station("Q1ABC", "Q2XYZ");
    post(&a, "tech@ww", MessageType::Bulletin, "one", b"first\r\n").await;
    post(&a, "tech@ww", MessageType::Bulletin, "two", b"second\r\n").await;
    let mut t = support::Script::new(format!("{}\r>\rFS ++\r", ferrite_mailbox::SID_B1).as_bytes());
    let r = a.call(&mut t, "Q2XYZ").await;
    assert!(r.is_err(), "{r:?}");
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 2);
}

/// F16 over B1: the receiver can't store what it accepted. It says `***`
/// instead of carrying on, stores nothing, and the sender keeps the message.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_failure_at_the_receiver_keeps_it_queued() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.db");
    let a = station("Q1ABC", "Q2XYZ");
    let b = station_with("Q2XYZ", "Q1ABC", Store::open(&path).unwrap());
    ferrite_store::rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TRIGGER no_store BEFORE INSERT ON messages BEGIN SELECT RAISE(FAIL, 'injected'); END;")
        .unwrap();
    post(&a, "tech@ww", MessageType::Bulletin, "kept", b"Keep me.\r\n").await;
    let (x, y) = tokio::io::duplex(256 * 1024);
    let (mut ta, mut tb) = (Pipe::new(x), Pipe::new(y));
    let answering = async {
        tb.write_text(&format!("{}\n>\n", ferrite_mailbox::SID_B1)).await.unwrap();
        let sid = Sid::parse(&tb.read_line().await.unwrap().unwrap()).unwrap();
        let r = b.answer(&mut tb, "Q1ABC", &sid).await;
        drop(tb.stream);
        (r, tb.written)
    };
    let calling = async {
        let r = a.call(&mut ta, "Q2XYZ").await;
        drop(ta.stream);
        r
    };
    let (sent, (received, written)) = tokio::join!(calling, answering);
    assert!(received.is_err() && sent.is_err(), "{received:?} {sent:?}");
    assert!(String::from_utf8_lossy(&written).contains("*** not stored"));
    assert_eq!(b.store.call(|s| s.count(Table::Messages)).await.unwrap().unwrap(), 0);
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1, "the sender keeps it");
}

/// A message's whole trail is in the log, as JNOS logs it: offered, the
/// partner's answer, transmitted, and confirmed by the partner's next turn.
/// The answering side logs each offer it was given and its answer.
#[tokio::test]
async fn the_log_names_each_offer_and_answer() {
    let logs = support::capture_logs();
    let a = station("Q4GHI", "Q5JKL");
    let b = station("Q5JKL", "Q4GHI");
    let bid =
        post(&a, "q3def@q3def.#nyc.ny.usa.noam", MessageType::Personal, "Hi", b"Hello.\r\n").await;
    session(&a, &b).await;
    let has = |words: &[&str]| assert!(logs.has(words), "{words:?} in:\n{}", logs.text());
    has(&["forwarding: offered", "partner=Q5JKL", "FA P Q4GHI", &bid]);
    has(&["forwarding: answered", "partner=Q5JKL", &bid, "accepted"]);
    has(&["forwarding: transmitted", "partner=Q5JKL", &bid, "compressed="]);
    has(&["forwarding: confirmed", "partner=Q5JKL", &bid]);
    has(&["forwarding: offered to us", "partner=Q4GHI", "FA P Q4GHI", &bid, "accepted"]);
}

/// A message transmitted, then an abort before the partner's next turn:
/// logged as unconfirmed, and never as confirmed. It stays queued.
#[tokio::test]
async fn an_abort_leaves_it_unconfirmed_in_the_log() {
    let logs = support::capture_logs();
    let a = station("Q3DEF", "Q2XYZ");
    let bid = post(&a, "tech@ww", MessageType::Bulletin, "test", b"example\r\n").await;
    let mut t = support::Script::new(
        format!("{}\r>\rFS +\r*** block error\r", ferrite_mailbox::SID_B1).as_bytes(),
    );
    assert!(a.call(&mut t, "Q2XYZ").await.is_err());
    let has = |words: &[&str]| logs.has(words);
    assert!(has(&["forwarding: transmitted", &bid]), "{}", logs.text());
    assert!(has(&["forwarding: unconfirmed", &bid]), "{}", logs.text());
    assert!(!has(&["forwarding: confirmed", &bid]), "{}", logs.text());
}

/// The session cut off by its time limit after a message went: no error
/// path runs, but the log still says it's unconfirmed, and it stays queued.
#[tokio::test]
async fn a_session_cut_off_leaves_it_unconfirmed_in_the_log() {
    use tokio::io::AsyncWriteExt;
    let logs = support::capture_logs();
    let a = station("Q9DEF", "Q2XYZ");
    let bid = post(&a, "tech@ww", MessageType::Bulletin, "test", b"example\r\n").await;
    let (client, mut peer) = tokio::io::duplex(65536);
    let mut t = support::Pipe::new(client);
    peer.write_all(format!("{}\r>\rFS +\r", ferrite_mailbox::SID_B1).as_bytes()).await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), a.call(&mut t, "Q2XYZ"))
            .await
            .is_err()
    );
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1);
    assert!(logs.has(&["forwarding: transmitted", &bid]));
    assert!(logs.has(&["forwarding: unconfirmed", &bid]), "no unconfirmed event after timeout");
}

/// The partner acknowledges a transmitted message after a sysop has held
/// it (`delay` false), or while the store is busy until after the session
/// has been cut off (`delay` true). Either way it went, and the queue and
/// the log both say so: a hold placed once an offer is in flight applies
/// to what hasn't been tried. B1, or MBL ASCII.
async fn acknowledged_in_flight(b1: bool, delay: bool, call: &str) {
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    let logs = support::capture_logs();
    let a = station(call, "Q2XYZ");
    let bid = post(&a, "tech@ww", MessageType::Bulletin, "test", b"example\r\n").await;
    let (client, mut peer) = tokio::io::duplex(65536);
    let mut t = Pipe::new(client);
    let start = if b1 {
        format!("{}\r>\rFS +\r", ferrite_mailbox::SID_B1)
    } else {
        format!("{}\r>\r>\rOK\r", ferrite_fwd::sid::ours())
    };
    peer.write_all(start.as_bytes()).await.unwrap();
    let mut session = Box::pin(a.call(&mut t, "Q2XYZ"));
    // Wait for transmission, then pause the caller at its read of the next turn.
    assert!(tokio::time::timeout(Duration::from_millis(300), &mut session).await.is_err());
    assert!(logs.has(&["forwarding: transmitted", &bid]));
    let id = a
        .store
        .call(move |s| {
            let area = s.area_id("tech").unwrap().unwrap();
            let msg = &s.list_area(area, 0).unwrap()[0];
            if !delay {
                assert!(
                    s.transaction(|tx| tx.set_hold(
                        area,
                        msg.uid,
                        Some(&ferrite_store::Hold::Manual)
                    ))
                    .unwrap()
                );
            }
            msg.message_id
        })
        .await
        .unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    if delay {
        // Queue a barrier ahead of confirmation. StoreHandle::call continues
        // after its caller is dropped, so release it after cancelling the session.
        let store = a.store.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            store
                .call(move |_| {
                    started.send(()).unwrap();
                    let _ = wait.recv_timeout(Duration::from_secs(4));
                })
                .await
                .unwrap();
        });
        ready.await.unwrap();
    }
    peer.write_all(if b1 { b"FQ\r" } else { b">\r" }).await.unwrap();
    peer.shutdown().await.unwrap();
    let result = tokio::time::timeout(Duration::from_millis(200), &mut session).await;
    drop(session);
    drop(release);
    // This read also waits for all preceding writes to finish.
    let state = a
        .store
        .call(move |s| s.delivery_state(&ferrite_store::QueueKey::new(id, "Q2XYZ", None)))
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    if delay {
        assert!(result.is_err());
        assert_eq!(state, "sent");
        assert!(
            !logs.has(&["forwarding: unconfirmed", &bid]),
            "logged as unconfirmed, but recorded as sent: {}",
            logs.text()
        );
        assert!(logs.has(&["forwarding: confirmed", &bid]), "missing committed outcome");
    } else {
        assert_eq!(state, "sent", "it went, held or not");
        assert!(logs.has(&["forwarding: confirmed", &bid]), "{}", logs.text());
        assert!(!logs.has(&["held or removed meanwhile", &bid]), "{}", logs.text());
    }
}

#[tokio::test]
async fn b1_a_message_held_in_flight_is_recorded_as_it_went() {
    acknowledged_in_flight(true, false, "Q6ABC").await;
}

#[tokio::test]
async fn ascii_a_message_held_in_flight_is_recorded_as_it_went() {
    acknowledged_in_flight(false, false, "Q7ABC").await;
}

#[tokio::test]
async fn b1_a_record_after_the_cutoff_is_logged_when_it_commits() {
    acknowledged_in_flight(true, true, "Q8ABC").await;
}

#[tokio::test]
async fn ascii_a_record_after_the_cutoff_is_logged_when_it_commits() {
    acknowledged_in_flight(false, true, "Q9ABC").await;
}

/// The entire FS line is a reply, even if a later payload write fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_b1_decline_survives_a_broken_write_in_the_same_batch() {
    let a = station("Q1ABC", "Q2XYZ");
    let bid =
        post(&a, "q3def@q3def.#nyc.ny.usa.noam", MessageType::Personal, "First", b"Hi.\r\n").await;
    post(&a, "tech@ww", MessageType::Bulletin, "Second", b"Next.\r\n").await;
    let (x, y) = tokio::io::duplex(8192);
    let mut local = Pipe::new(x);
    let peer = async {
        let mut remote = Pipe::new(y);
        remote.write_text(&format!("{}\n>\n", ferrite_mailbox::SID_B1)).await.unwrap();
        let mut offers = Vec::new();
        loop {
            let line = remote.read_line().await.unwrap().unwrap();
            if line.starts_with("FA ") {
                offers.push(line);
            } else if line == "F>" {
                break;
            }
        }
        assert_eq!(offers.len(), 2);
        assert!(offers[0].contains(&bid));
        remote.write_text("FS -+\n").await.unwrap();
        // Drop the peer before it reads the accepted message.
    };
    let (result, ()) = tokio::join!(a.call(&mut local, "Q2XYZ"), peer);
    assert!(result.is_err());
    assert!(local.written.contains(&1), "attempted the message block");
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert_eq!(q.len(), 1, "only the interrupted transfer should be offered again");
    assert_eq!(q[0].subject.as_deref(), Some("Second"));
    let declined = a.store.call(|s| s.forward_declined(10)).await.unwrap().unwrap();
    assert_eq!(declined.len(), 1);
}

/// A complete negative reply needs no follow-up prompt to settle the offer.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_decline_survives_disconnect_before_the_next_prompt() {
    let a = station("Q1ABC", "Q2XYZ");
    let bid =
        post(&a, "q3def@q3def.#nyc.ny.usa.noam", MessageType::Personal, "First", b"Hi.\r\n").await;
    let mut t =
        support::Script::new(format!("{}\r>\r>\rNO\r", ferrite_fwd::sid::ours()).as_bytes());
    assert!(a.call(&mut t, "Q2XYZ").await.is_err());
    assert!(String::from_utf8_lossy(&t.written).contains(&bid), "sent the offer");
    let q = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(q.is_empty(), "the partner already said NO");
    let declined = a.store.call(|s| s.forward_declined(10)).await.unwrap().unwrap();
    assert_eq!(declined.len(), 1);
}

/// A stop asked for while a B1 offer is out (after `F>`), then the partner
/// defers it (`FS =`): the stop said it was in flight, and the delivery ends
/// withdrawn, not back in the queue.
#[tokio::test]
async fn a_deferral_after_a_stop_in_flight_leaves_it_withdrawn() {
    let a = station("Q1ABC", "Q2XYZ");
    post(&a, "tech@ww", MessageType::Bulletin, "Deferred", b"body\r\n").await;
    let id = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap()[0].message_id;
    let (x, y) = tokio::io::duplex(8192);
    let mut local = Pipe::new(x);
    let remote = async {
        let mut peer = Pipe::new(y);
        peer.write_text(&format!("{}\n>\n", ferrite_mailbox::SID_B1)).await.unwrap();
        loop {
            let line = peer.read_line().await.unwrap().unwrap();
            if line.starts_with("F>") {
                break;
            }
        }
        let withdrawn = a
            .store
            .call(move |s| s.transaction(|tx| tx.withdraw_unsent(id)))
            .await
            .unwrap()
            .unwrap();
        peer.write_text("FS =\rFF\r").await.unwrap();
        withdrawn
    };
    let (_, withdrawn) = tokio::join!(a.call(&mut local, "Q2XYZ"), remote);
    assert_eq!(withdrawn.in_flight, ["Q2XYZ"], "told it's in flight");
    assert!(withdrawn.stopped.is_empty());
    let due = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap();
    assert!(due.is_empty(), "a late deferral made a withdrawn message eligible again");
    let state = a.store.call(move |s| s.offer_state(id, "Q2XYZ")).await.unwrap().unwrap();
    assert_eq!(state.as_deref(), Some("withdrawn"));
}

/// The same stop, and the partner hangs up instead of answering: the offer
/// the session didn't finish is withdrawn, not put back.
#[tokio::test]
async fn a_stop_in_flight_holds_when_the_partner_hangs_up() {
    let a = station("Q1ABC", "Q2XYZ");
    post(&a, "tech@ww", MessageType::Bulletin, "Cut off", b"body\r\n").await;
    let id = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap()[0].message_id;
    let (x, y) = tokio::io::duplex(8192);
    let mut local = Pipe::new(x);
    let remote = async {
        let mut peer = Pipe::new(y);
        peer.write_text(&format!("{}\n>\n", ferrite_mailbox::SID_B1)).await.unwrap();
        while !peer.read_line().await.unwrap().unwrap().starts_with("F>") {}
        a.store.call(move |s| s.transaction(|tx| tx.withdraw_unsent(id))).await.unwrap().unwrap()
    };
    let (result, withdrawn) = tokio::join!(a.call(&mut local, "Q2XYZ"), remote);
    assert!(result.is_err());
    assert_eq!(withdrawn.in_flight, ["Q2XYZ"]);
    let state = a.store.call(move |s| s.offer_state(id, "Q2XYZ")).await.unwrap().unwrap();
    assert_eq!(state.as_deref(), Some("withdrawn"));
}

/// A stop that comes the moment an offer is claimed, and the partner takes
/// the message: it went, and is recorded as sent (the stop was told it was
/// in flight), at the partner once.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_in_flight_that_loses_records_the_send() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.db");
    let a = station_with("Q1ABC", "Q2XYZ", Store::open(&path).unwrap());
    let b = station("Q2XYZ", "Q1ABC");
    post(&a, "tech@ww", MessageType::Bulletin, "Too late", b"body\r\n").await;
    let id = a.store.call(|s| s.forward_queue("Q2XYZ", 10)).await.unwrap().unwrap()[0].message_id;
    stop_on_claim(&path);
    session(&a, &b).await;
    let state = a.store.call(move |s| s.offer_state(id, "Q2XYZ")).await.unwrap().unwrap();
    assert_eq!(state.as_deref(), Some("sent"));
    assert_eq!(area_count(&b, "tech").await, 1);
}

/// A session with nothing to put back, send, or receive doesn't write:
/// another writer holding the database (a backup, a sqlite3 shell) doesn't
/// hold it up or fail it.
#[tokio::test]
async fn a_session_with_nothing_to_do_needs_no_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.db");
    let a = station_with("Q1ABC", "Q2XYZ", Store::open(&path).unwrap());
    let lock = ferrite_store::rusqlite::Connection::open(&path).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let mut t = support::Script::new(format!("{}\r>\rFQ\r", ferrite_mailbox::SID_B1).as_bytes());
    let started = std::time::Instant::now();
    a.call(&mut t, "Q2XYZ").await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "it waited on the lock");
    lock.execute_batch("ROLLBACK").unwrap();
}

/// A sender's stop arriving the instant an offer is claimed: a trigger asks
/// for it, as `KS` would then.
fn stop_on_claim(path: &std::path::Path) {
    ferrite_store::rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER stop_on_claim AFTER UPDATE OF state ON forward_queue \
             WHEN NEW.state = 'offered' BEGIN \
               UPDATE forward_queue SET withdrawn_by = 'stop' \
               WHERE message_id = NEW.message_id AND partner = NEW.partner; END;",
        )
        .unwrap();
}

async fn area_count(f: &Forwarder, area: &str) -> usize {
    let area = area.to_string();
    f.store
        .call(move |s| {
            let id = s.area_id(&area)?.unwrap();
            s.list_area(id, 0)
        })
        .await
        .unwrap()
        .unwrap()
        .len()
}
