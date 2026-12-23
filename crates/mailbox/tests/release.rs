//! Releasing mail held in JNOS and imported held: `import-jnos` brings
//! messages over without their deliveries, so a release routes them, once,
//! and never back where they've been or round a loop. Fake calls throughout.

use std::sync::Arc;

use ferrite_mailbox::PostRules;
use ferrite_mailbox::deliver::release_and_route;
use ferrite_routing::{Routes, Station};
use ferrite_store::{AreaKind, Hold, IMPORT_ORIGIN, NewMessage, Released, Store, StoreError, Tx};

const ROUTES: &str = r#"
[[hierarchical]]
host = "*.ny.usa.noam"
deliver = ["q2xyz"]

[[nts]]
deliver = ["q2xyz"]

[[partner]]
call = "Q2XYZ"
areas = ["tech"]
queues = ["q2xyz"]

[[partner]]
call = "Q4GHI"
areas = ["tech"]
queues = ["q4ghi"]
"#;

fn rules() -> PostRules {
    PostRules {
        routes: Arc::new(Routes::parse("routes.toml", ROUTES).unwrap()),
        station: Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] },
    }
}

/// A message stored as `import-jnos` stores one (`origin` gives another),
/// filed in `area` with `hold`, and with no deliveries.
fn stored(
    s: &mut Store,
    origin: &str,
    (kind, to): (char, &str),
    rlines: &str,
    area: &str,
    hold: Hold,
) -> (i64, i64, i64) {
    let raw = format!("From: q3def@q1abc\r\nTo: {to}\r\nSubject: test\r\n\r\n{rlines}\r\nbody\r\n");
    s.transaction(|tx| {
        // Each its own BID, as imported mail has (one without is set aside).
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = tx.insert_message(&NewMessage {
            bid: Some(format!("{n}_Q5JKL")),
            kind: Some(kind),
            to_addr: Some(to.into()),
            from_addr: Some("q3def@q1abc".into()),
            raw: raw.into_bytes(),
            origin: origin.into(),
            ..Default::default()
        })?;
        let a = tx.ensure_area(area, None, AreaKind::Public, true)?;
        let uid = tx.add_to_area(id, a, Some(&hold))?;
        if origin == IMPORT_ORIGIN {
            mark_as_imported(tx, id, Some(&hold), "")?;
        }
        Ok((id, a, uid))
    })
    .unwrap()
}

/// What `import-jnos` records of a message it found held: held for
/// something other than a loop, its release routes it, leaving out the
/// partners its `X-Forwarded-To` lines name.
fn mark_as_imported(
    tx: &Tx<'_>,
    id: i64,
    hold: Option<&Hold>,
    raw: &str,
) -> Result<(), StoreError> {
    if hold.is_some_and(|h| !matches!(h, Hold::Loop)) {
        let forwarded: Vec<String> = raw
            .lines()
            .filter_map(|l| l.strip_prefix("X-Forwarded-To:"))
            .map(|v| v.trim().to_string())
            .collect();
        tx.mark_import_release(id, &forwarded)?;
    }
    Ok(())
}

/// Where a message is queued: (partner, how many deliveries there).
fn queued(s: &Store, id: i64) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for partner in ["Q2XYZ", "Q4GHI"] {
        let n =
            s.forward_queue(partner, 100).unwrap().iter().filter(|m| m.message_id == id).count();
        if n > 0 {
            out.push((partner.to_string(), n));
        }
    }
    out
}

fn release(
    s: &mut Store,
    f: impl FnOnce(&Tx<'_>) -> Result<Vec<Released>, StoreError>,
) -> Vec<(i64, Vec<String>)> {
    release_and_route(s, &rules(), f).unwrap().1.routed
}

fn one(area: i64, uid: i64) -> impl FnOnce(&Tx<'_>) -> Result<Vec<Released>, StoreError> {
    move |tx| Ok(tx.release(area, uid)?.into_iter().collect())
}

/// Personal mail, a bulletin, and NTS traffic, each held in JNOS and
/// imported held, go where routing says once released: the bulletin to
/// every partner that carries its area except the one its R: lines say it
/// came through.
#[test]
fn imported_held_mail_is_routed_on_release() {
    let mut s = Store::open_in_memory().unwrap();
    let held = || Hold::Other("held in jnos".into());
    let rl = "R:261223/0608Z @:Q4GHI.#NYC.NY.USA.NOAM";
    let p =
        stored(&mut s, IMPORT_ORIGIN, ('P', "q5jkl@q2xyz.#nyc.ny.usa.noam"), "", "hold", held());
    let b = stored(&mut s, IMPORT_ORIGIN, ('B', "tech@ww"), rl, "tech", held());
    let t = stored(&mut s, IMPORT_ORIGIN, ('T', "10001@ntsny"), "", "hold", held());
    assert!(queued(&s, p.0).is_empty(), "imported without deliveries");

    let routed = release(&mut s, one(p.1, p.2));
    assert_eq!(routed, [(p.0, vec!["Q2XYZ".to_string()])]);
    // All of one area at once: the bulletin.
    let routed = release(&mut s, move |tx| tx.release_all_numbered(b.1, None));
    assert_eq!(routed, [(b.0, vec!["Q2XYZ".to_string()])], "not back to Q4GHI");
    release(&mut s, one(t.1, t.2));

    assert_eq!(queued(&s, p.0), [("Q2XYZ".to_string(), 1)]);
    assert_eq!(queued(&s, b.0), [("Q2XYZ".to_string(), 1)]);
    assert_eq!(queued(&s, t.0), [("Q2XYZ".to_string(), 1)]);
}

/// A message held in two areas is routed by the first release only:
/// releasing both at once, or one later, adds nothing.
#[test]
fn a_message_is_routed_once_however_many_copies_are_released() {
    let mut s = Store::open_in_memory().unwrap();
    let held = || Hold::Other("held in jnos".into());
    let (id, tech, uid) = stored(&mut s, IMPORT_ORIGIN, ('B', "tech@ww"), "", "tech", held());
    let (other, uid2) = s
        .transaction(|tx| {
            let a = tx.ensure_area("hold", None, AreaKind::Public, true)?;
            Ok((a, tx.add_to_area(id, a, Some(&held()))?))
        })
        .unwrap();
    let routed = release(&mut s, move |tx| {
        let mut out: Vec<Released> = tx.release(tech, uid)?.into_iter().collect();
        out.extend(tx.release(other, uid2)?);
        Ok(out)
    });
    assert_eq!(routed.len(), 1, "{routed:?}");
    assert_eq!(queued(&s, id), [("Q2XYZ".to_string(), 1), ("Q4GHI".to_string(), 1)]);
    assert!(release(&mut s, move |tx| tx.release_all_numbered(tech, None)).is_empty());
    assert_eq!(queued(&s, id), [("Q2XYZ".to_string(), 1), ("Q4GHI".to_string(), 1)]);
}

/// A loop's release only files it, imported or not; a message ferrite
/// stored itself isn't routed by a release (its deliveries, if it has
/// any, were made when it was posted).
#[test]
fn loops_and_messages_ferrite_stored_are_not_routed() {
    let mut s = Store::open_in_memory().unwrap();
    let l = stored(&mut s, IMPORT_ORIGIN, ('B', "tech@ww"), "", "tech", Hold::Loop);
    assert!(release(&mut s, one(l.1, l.2)).is_empty());
    assert!(queued(&s, l.0).is_empty(), "a loop stays unsent");

    let own = stored(&mut s, "bbs:Q3DEF", ('B', "tech@ww"), "", "tech", Hold::Manual);
    assert!(release(&mut s, one(own.1, own.2)).is_empty());
    assert!(queued(&s, own.0).is_empty());
}

/// Model the fields persisted by import_message, including the original headers.
fn imported_bulletin(s: &mut Store, hold: Option<Hold>, extra: &str) -> (i64, i64, i64) {
    let raw = format!(
        "From: q3def@q1abc\r\nTo: tech@ww\r\nSubject: test\r\n\
         X-BBS-Msg-Type: B\r\nMessage-ID: <123_Q3DEF@q3def.bbs>\r\n{extra}\r\nbody\r\n"
    );
    s.transaction(|tx| {
        let id = tx.insert_message(&NewMessage {
            bid: Some("123_Q3DEF".into()),
            kind: Some('B'),
            to_addr: Some("tech@ww".into()),
            from_addr: Some("q3def@q1abc".into()),
            raw: raw.into_bytes(),
            origin: IMPORT_ORIGIN.into(),
            ..Default::default()
        })?;
        let a = tx.ensure_area("tech", None, AreaKind::Public, true)?;
        let uid = tx.add_to_area(id, a, hold.as_ref())?;
        mark_as_imported(tx, id, hold.as_ref(), extra)?;
        Ok((id, a, uid))
    })
    .unwrap()
}

#[test]
fn holding_and_releasing_ordinary_imported_history_creates_no_delivery() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = imported_bulletin(&mut s, None, "");
    assert!(s.transaction(|tx| tx.set_hold(area, uid, Some(&Hold::Manual))).unwrap());
    release(&mut s, one(area, uid));
    assert_eq!(queued(&s, id), vec![], "ordinary archive mail");
}

#[test]
fn imported_release_skips_a_partner_already_marked_forwarded() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) =
        imported_bulletin(&mut s, Some(Hold::Age), "X-BBS-Hold: age\r\nX-Forwarded-To: Q2XYZ\r\n");
    release(&mut s, one(area, uid));
    assert_eq!(queued(&s, id), [("Q4GHI".to_string(), 1)]);
}

#[test]
fn separate_releases_wait_for_the_last_held_copy() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = imported_bulletin(&mut s, Some(Hold::Age), "X-BBS-Hold: age\r\n");
    let (other, uid2) = s
        .transaction(|tx| {
            let a = tx.ensure_area("other", None, AreaKind::Public, true)?;
            Ok((a, tx.add_to_area(id, a, Some(&Hold::Age))?))
        })
        .unwrap();
    release(&mut s, one(area, uid));
    assert_eq!(queued(&s, id), vec![], "another copy remains held");
    release(&mut s, one(other, uid2));
    assert_eq!(queued(&s, id), [("Q2XYZ".to_string(), 1), ("Q4GHI".to_string(), 1)]);
}

#[test]
fn a_second_manual_hold_cannot_turn_an_imported_loop_into_outbound_mail() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = imported_bulletin(&mut s, Some(Hold::Loop), "X-BBS-Hold: loop\r\n");
    let released = release_and_route(&mut s, &rules(), one(area, uid)).unwrap().0;
    assert!(queued(&s, id).is_empty());
    let new_uid = released[0].uid;
    assert!(s.transaction(|tx| tx.set_hold(area, new_uid, Some(&Hold::Manual))).unwrap());
    release(&mut s, one(area, new_uid));
    assert_eq!(queued(&s, id), vec![], "previously filed as a loop");
}

/// Imported held mail with no BID (the import drops one another message
/// already uses) isn't sent on under a new identity: its release sets it
/// aside for the sysop, once.
#[test]
fn a_held_message_without_a_bid_is_set_aside() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = s
        .transaction(|tx| {
            let id = tx.insert_message(&NewMessage {
                kind: Some('B'),
                to_addr: Some("tech@ww".into()),
                raw: b"Subject: x\r\n\r\nbody\r\n".to_vec(),
                origin: IMPORT_ORIGIN.into(),
                ..Default::default()
            })?;
            let a = tx.ensure_area("tech", None, AreaKind::Public, true)?;
            let hold = Hold::Age;
            let uid = tx.add_to_area(id, a, Some(&hold))?;
            mark_as_imported(tx, id, Some(&hold), "")?;
            Ok((id, a, uid))
        })
        .unwrap();
    let (_, done) = release_and_route(&mut s, &rules(), one(area, uid)).unwrap();
    assert!(done.routed.is_empty());
    assert_eq!(done.review.len(), 1, "{done:?}");
    assert_eq!(done.review[0].0, id);
    assert!(queued(&s, id).is_empty());
}

/// Killing the last held copy instead refuses it: no later release of
/// another copy routes it.
#[test]
fn killing_the_last_held_copy_refuses_it() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = imported_bulletin(&mut s, Some(Hold::Age), "X-BBS-Hold: age\r\n");
    // An unheld copy elsewhere, then the held one killed.
    let (other, uid2) = s
        .transaction(|tx| {
            let a = tx.ensure_area("other", None, AreaKind::Public, true)?;
            Ok((a, tx.add_to_area(id, a, None)?))
        })
        .unwrap();
    assert!(s.transaction(|tx| tx.kill(area, uid)).unwrap());
    assert!(s.transaction(|tx| tx.set_hold(other, uid2, Some(&Hold::Manual))).unwrap());
    release(&mut s, one(other, uid2));
    assert!(queued(&s, id).is_empty(), "refused when its held copy was killed");
}

/// From a JNOS directory through `import-jnos` to the release: held mail
/// goes to the partners JNOS hadn't forwarded it to yet, ordinary history
/// and a loop go nowhere.
#[test]
fn from_the_jnos_files_to_the_release() {
    let jnos = |bid: &str, extra: &str| {
        format!(
            "From q4ghi@q4ghi Sat Dec 19 14:51:19 2026\r\n\
             Date: 15 Aug 25 18:54:00 GMT\r\n\
             {extra}Message-Id: <{bid}@q4ghi.bbs>\r\n\
             From: q4ghi@q4ghi.#nyc.ny.usa.noam\r\n\
             To: tech@ww\r\n\
             Subject: test {bid}\r\n\
             X-BBS-Msg-Type: B\r\n\
             \r\n\
             body {bid}\r\n\
             \r\n"
        )
    };
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("areas"), "-----\ntech        Technical\n").unwrap();
    std::fs::create_dir(d.path().join("mail")).unwrap();
    let tech = [
        jnos("11_Q4GHI", "X-BBS-Hold: Age\r\nX-Forwarded-To: Q4GHI\r\n"),
        jnos("12_Q4GHI", "X-Forwarded-To: Q2XYZ\r\n"),
        jnos("13_Q4GHI", "X-BBS-Hold: Loop\r\n"),
    ]
    .concat();
    std::fs::write(d.path().join("mail/tech.txt"), tech).unwrap();
    let mut s = Store::open_in_memory().unwrap();
    ferrite_import::import_jnos(d.path(), &mut s, &ferrite_import::Options::default()).unwrap();
    let ids: Vec<i64> = ["11_Q4GHI", "12_Q4GHI", "13_Q4GHI"]
        .iter()
        .map(|b| s.transaction(|tx| tx.message_by_bid(b)).unwrap().unwrap().0)
        .collect();
    let area = s.area_id("tech").unwrap().unwrap();
    // The history copy is held and released too: still nothing.
    let history =
        s.list_area(area, 0).unwrap().into_iter().find(|e| e.message_id == ids[1]).unwrap();
    assert!(s.transaction(|tx| tx.set_hold(area, history.uid, Some(&Hold::Manual))).unwrap());

    release(&mut s, move |tx| tx.release_all_numbered(area, None));
    assert_eq!(queued(&s, ids[0]), [("Q2XYZ".to_string(), 1)], "not Q4GHI: JNOS had sent it");
    assert!(queued(&s, ids[1]).is_empty(), "history");
    assert!(queued(&s, ids[2]).is_empty(), "a loop");
}

/// A release whose transaction fails changes nothing: the mark is still
/// due, and the next release routes the message.
#[test]
fn a_failed_release_leaves_the_mark_due() {
    let mut s = Store::open_in_memory().unwrap();
    let (id, area, uid) = imported_bulletin(&mut s, Some(Hold::Age), "X-BBS-Hold: age\r\n");
    let failed = release_and_route(&mut s, &rules(), move |tx| {
        tx.release(area, uid)?;
        Err(StoreError::Invalid("stopped".into()))
    });
    assert!(failed.is_err());
    assert!(queued(&s, id).is_empty());
    release(&mut s, one(area, uid));
    assert_eq!(queued(&s, id), [("Q2XYZ".to_string(), 1), ("Q4GHI".to_string(), 1)]);
}

/// A settled import mark must not prevent purging this and unrelated messages.
#[test]
fn a_refused_import_does_not_block_purge() {
    let mut s = Store::open_in_memory().unwrap();
    let (_, area, uid) = imported_bulletin(&mut s, Some(Hold::Age), "X-BBS-Hold: age\r\n");
    let (_, other, uid2) = stored(&mut s, "bbs:Q3DEF", ('B', "tech@ww"), "", "tech", Hold::Manual);
    s.transaction(|tx| {
        assert!(tx.kill(area, uid)?);
        assert!(tx.kill(other, uid2)?);
        Ok(())
    })
    .unwrap();
    let preview = s.purgeable(i64::MAX).unwrap();
    assert_eq!(preview.messages, 2);
    let purged = s.transaction(|tx| tx.purge(i64::MAX)).unwrap();
    assert_eq!(purged, preview);
    assert!(s.bid_seen("123_Q3DEF").unwrap());
}
