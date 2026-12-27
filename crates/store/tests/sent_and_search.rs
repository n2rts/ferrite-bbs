//! F139: one rule says which stored messages are the same send, for Sent's
//! listing and for removing from it: the same bytes from the same sender.
//! F96: search folds stored text and the query the same way, accents
//! included. Synthetic data.

use ferrite_store::{AreaKind, NewMessage, Store, UserRecord};

fn sent(s: &mut Store, origin: &str, raw: &str) -> i64 {
    s.transaction(|tx| {
        tx.insert_message(&NewMessage {
            origin: origin.into(),
            raw: raw.as_bytes().to_vec(),
            ..Default::default()
        })
    })
    .unwrap()
}

fn ids(s: &Store, login: &str) -> Vec<i64> {
    let user = s.user_by_login(login).unwrap().unwrap().id;
    s.sent_by(user, login).unwrap().into_iter().map(|e| e.uid).collect()
}

#[test]
fn sent_groups_by_bytes_alone() {
    let mut s = Store::open_in_memory().unwrap();
    let me_id = s
        .transaction(|tx| {
            tx.upsert_user(&UserRecord { login: "Q4GHI".into(), ..Default::default() })?;
            tx.upsert_user(&UserRecord { login: "Q3DEF".into(), ..Default::default() })
        })
        .unwrap();
    let me = "smtp:Q3DEF";
    // Two recipient copies of one send, and a different message reusing its
    // ID with the same length: the review's red, red, tan.
    let red = sent(&mut s, me, "Message-ID: <a@x>\r\n\r\nred");
    let red2 = sent(&mut s, me, "Message-ID: <a@x>\r\n\r\nred");
    let tan = sent(&mut s, me, "Message-ID: <a@x>\r\n\r\ntan");
    // The same ID again, a different length.
    let longer = sent(&mut s, me, "Message-ID: <a@x>\r\n\r\nlonger");
    // No ID: copies merge, different bytes don't.
    let plain = sent(&mut s, me, "Subject: no id\r\n\r\nsame");
    let plain2 = sent(&mut s, me, "Subject: no id\r\n\r\nsame");
    let other = sent(&mut s, me, "Subject: no id\r\n\r\ndiff");
    // Someone else's message with the very same bytes as `red`.
    let theirs = sent(&mut s, "smtp:Q4GHI", "Message-ID: <a@x>\r\n\r\nred");

    assert_eq!(ids(&s, "Q3DEF"), [red, tan, longer, plain, other], "one entry per send");
    assert_eq!(ids(&s, "Q4GHI"), [theirs]);
    let _ = (red2, plain2);

    // Removing `red` removes its copy too, and nothing else: not `tan`
    // (same ID and length), and not the other user's identical message.
    s.transaction(|tx| tx.hide_sent(me_id, red)).unwrap();
    assert_eq!(ids(&s, "Q3DEF"), [tan, longer, plain, other]);
    assert_eq!(ids(&s, "Q4GHI"), [theirs], "someone else's copy is theirs");
    // The same for messages without an ID.
    s.transaction(|tx| tx.hide_sent(me_id, plain2)).unwrap();
    assert_eq!(ids(&s, "Q3DEF"), [tan, longer, other]);
}

#[test]
fn search_folds_accents_like_the_query() {
    let mut s = Store::open_in_memory().unwrap();
    let area = s
        .transaction(|tx| {
            let a = tx.ensure_area("tech", None, AreaKind::Public, true)?;
            for subject in ["ÉCHO", "écho", "ECHO"] {
                let id = tx.insert_message(&NewMessage {
                    origin: "test".into(),
                    subject: Some(subject.into()),
                    raw: format!("Subject: {subject}\r\n\r\nx").into_bytes(),
                    ..Default::default()
                })?;
                tx.add_to_area(id, a, None)?;
            }
            Ok(a)
        })
        .unwrap();
    let page = |q: &str| s.list_area_page(area, 0, false, Some(q), 0, 10).unwrap();
    let found = |q: &str| {
        let p = page(q);
        let mut subjects: Vec<String> = p.entries.into_iter().filter_map(|e| e.subject).collect();
        subjects.sort();
        (subjects, p.total)
    };
    // Either spelling of the accented word finds both, the stored capital
    // included; the plain one stays apart.
    for q in ["ÉCHO", "écho", "Écho"] {
        assert_eq!(found(q), (vec!["ÉCHO".to_string(), "écho".to_string()], 2), "{q}");
    }
    assert_eq!(found("echo"), (vec!["ECHO".to_string()], 1), "the ASCII control");
    let (hits, total) = s.search(0, &[area], false, "ÉCHO", 10).unwrap();
    assert_eq!((hits.len(), total), (2, 2), "across areas too");
}

/// Where a send went, for `SENT`: a message to two recipients is stored
/// once for each, with the same bytes, and the status covers both copies,
/// whichever one is asked about.
#[test]
fn where_a_send_to_two_went() {
    let mut s = Store::open_in_memory().unwrap();
    let raw = b"Message-ID: <x@q1abc>\r\nSubject: Net\r\n\r\nTonight at 8\r\n".to_vec();
    let (a, b) = s
        .transaction(|tx| {
            let mailbox = tx.ensure_area("q4ghi", None, AreaKind::Private, false)?;
            let mut ids = Vec::new();
            for to in ["q4ghi", "q5jkl@q2xyz"] {
                ids.push(tx.insert_message(&NewMessage {
                    to_addr: Some(to.into()),
                    origin: "smtp:Q3DEF".into(),
                    raw: raw.clone(),
                    ..Default::default()
                })?);
            }
            tx.add_to_area(ids[0], mailbox, None)?;
            tx.queue_delivery(ids[1], "Q2XYZ", None, false)?;
            Ok((ids[0], ids[1]))
        })
        .unwrap();
    for id in [a, b] {
        let (filed, deliveries) = s.sent_where(id).unwrap();
        assert_eq!(filed, ["q4ghi"]);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(
            (deliveries[0].partner.as_str(), deliveries[0].state.as_str()),
            ("Q2XYZ", "pending")
        );
    }
}
