//! Recovery commands and what they say: `forward requeue` by delivery, the
//! reasons it gives, inspection commands that don't create databases, and a
//! failed queue poll told apart from an empty queue. Temporary files only.
//! Fake calls throughout.

use std::path::Path;
use std::process::{Command, Output};

use ferrite_store::{NewMessage, Store};

/// A database with one message whose SMTP deliveries are in `states`
/// (address, state); returns its path holder and the message id.
fn queued(dir: &Path, states: &[(&str, &str)]) -> i64 {
    let mut s = Store::open(&dir.join("station.db")).unwrap();
    s.transaction(|tx| {
        let id = tx.insert_message(&NewMessage {
            origin: "test".into(),
            to_addr: Some("team".into()),
            raw: b"Subject: test\r\n\r\nbody\r\n".to_vec(),
            ..Default::default()
        })?;
        for (to, state) in states {
            let to = (!to.is_empty()).then_some(*to);
            tx.queue_delivery(id, "SMTP", to, false)?;
            tx.set_delivery_state(&ferrite_store::QueueKey::new(id, "SMTP", to), state, None)?;
        }
        Ok(id)
    })
    .unwrap()
}

fn requeue(dir: &Path, id: i64, extra: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"));
    c.args(["forward", "requeue", &id.to_string(), "--db"]).arg(dir.join("station.db")).args(extra);
    c.output().unwrap()
}

fn states(dir: &Path, id: i64) -> Vec<(String, String)> {
    let s = Store::open(&dir.join("station.db")).unwrap();
    s.deliveries(id)
        .unwrap()
        .into_iter()
        .map(|d| (d.recipient.unwrap_or_default(), d.state))
        .collect()
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

const MIXED: &[(&str, &str)] = &[
    ("one@example.org", "offered"),
    ("two@example.org", "rejected"),
    ("three@example.org", "deferred"),
];

/// A running station's session has a BBS offer in flight (the station
/// holds its lock): `forward requeue` leaves it alone, so the partner's
/// confirmation, after a sysop's hold, is still recorded as sent, and a
/// release doesn't make it eligible again.
#[test]
fn requeue_leaves_a_running_stations_offer_alone() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[]);
    let _station = ferrite_daemon::station_lock(&dir.path().join("station.db")).unwrap().unwrap();
    let mut db = Store::open(&dir.path().join("station.db")).unwrap();
    let (area, uid) = db
        .transaction(|tx| {
            let area = tx.ensure_area("tech", None, ferrite_store::AreaKind::Public, true)?;
            let uid = tx.add_to_area(id, area, None)?;
            tx.queue_forward(id, "Q2XYZ")?;
            Ok((area, uid))
        })
        .unwrap();
    let owner = db.next_offer_session().unwrap();
    assert_eq!(db.claim_offers("Q2XYZ", 0, 1, owner).unwrap().len(), 1);
    let out = requeue(dir.path(), id, &["--queue", "Q2XYZ"]);
    // The partner confirms after a sysop places a hold.
    db.transaction(|tx| tx.set_hold(area, uid, Some(&ferrite_store::Hold::Manual))).unwrap();
    let recorded = db.transaction(|tx| tx.set_offer_state(id, "Q2XYZ", "sent")).unwrap();
    db.transaction(|tx| tx.set_hold(area, uid, None)).unwrap();
    let state = db.offer_state(id, "Q2XYZ").unwrap();
    assert_eq!((recorded, state.as_deref()), (1, Some("sent")), "{}", text(&out));
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("in flight in the running station"), "{}", text(&out));
}

/// The same for an email attempt in flight: its outcome is the attempt's
/// to record, not a requeue's to take, even by `--all`.
#[test]
fn requeue_leaves_a_running_stations_email_alone() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[("one@example.org", "pending")]);
    let _station = ferrite_daemon::station_lock(&dir.path().join("station.db")).unwrap().unwrap();
    let mut db = Store::open(&dir.path().join("station.db")).unwrap();
    let key = ferrite_store::QueueKey::new(id, "SMTP", Some("one@example.org"));
    assert!(db.claim_delivery(&key, i64::MAX).unwrap().is_some());
    let out = requeue(dir.path(), id, &["--all"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(db.transaction(|tx| tx.finish_delivery(&key, "sent", None)).unwrap());
    assert_eq!(db.delivery_state(&key).unwrap().as_deref(), Some("sent"));
}

/// With no station running, what one left in flight is settled first, as
/// its start would: the BBS offer goes back in the queue, and the email
/// attempt, its outcome unknown, is the sysop's to requeue, which works.
#[test]
fn requeue_with_the_station_stopped_settles_what_it_left() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[("one@example.org", "pending")]);
    let mut db = Store::open(&dir.path().join("station.db")).unwrap();
    db.transaction(|tx| tx.queue_forward(id, "Q2XYZ")).unwrap();
    let key = ferrite_store::QueueKey::new(id, "SMTP", Some("one@example.org"));
    assert!(db.claim_delivery(&key, i64::MAX).unwrap().is_some());
    let owner = db.next_offer_session().unwrap();
    assert_eq!(db.claim_offers("Q2XYZ", 0, 1, owner).unwrap().len(), 1);
    drop(db);
    let out = requeue(dir.path(), id, &["--to", "one@example.org"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("1 offers it left in flight put back, 1 interrupted emails"));
    let db = Store::open(&dir.path().join("station.db")).unwrap();
    assert_eq!(db.delivery_state(&key).unwrap().as_deref(), Some("pending"));
    assert_eq!(db.offer_state(id, "Q2XYZ").unwrap().as_deref(), Some("pending"));
}

/// A withdrawn delivery requeued while its message is held waits for the
/// release, and the report says so, not "pending".
#[test]
fn requeue_reports_a_held_delivery_as_held() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[]);
    let mut db = Store::open(&dir.path().join("station.db")).unwrap();
    db.transaction(|tx| {
        let area = tx.ensure_area("tech", None, ferrite_store::AreaKind::Public, true)?;
        let uid = tx.add_to_area(id, area, None)?;
        tx.queue_forward(id, "Q2XYZ")?;
        tx.withdraw_unsent(id)?;
        tx.set_hold(area, uid, Some(&ferrite_store::Hold::Manual))?;
        Ok(())
    })
    .unwrap();
    let out = requeue(dir.path(), id, &["--queue", "Q2XYZ"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(db.offer_state(id, "Q2XYZ").unwrap().as_deref(), Some("held"));
    let report = text(&out);
    assert!(report.contains("held") && !report.contains("-> pending"), "{report}");
}

/// `forward unresolved` on a BBS queue: an offer a session owns is in
/// flight, settled by the station, not an email to requeue.
#[test]
fn unresolved_says_a_bbs_offer_is_the_stations_to_settle() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[]);
    let mut db = Store::open(&dir.path().join("station.db")).unwrap();
    db.transaction(|tx| tx.queue_forward(id, "Q2XYZ")).unwrap();
    let owner = db.next_offer_session().unwrap();
    assert_eq!(db.claim_offers("Q2XYZ", 0, 1, owner).unwrap().len(), 1);
    let out = Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"))
        .args(["forward", "unresolved", "--queue", "Q2XYZ", "--db"])
        .arg(dir.path().join("station.db"))
        .output()
        .unwrap();
    let report = text(&out);
    assert!(out.status.success() && report.contains("offered"), "{report}");
    assert!(!report.contains("not retried") && !report.contains("forward requeue"), "{report}");
}

/// A symlink to the station's database names the same station: requeue
/// through it finds the running station's lock, and takes nothing it has in
/// flight, email or BBS.
#[cfg(unix)]
#[test]
fn requeue_through_a_symlink_finds_the_running_station() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[("one@example.org", "pending")]);
    let path = dir.path().join("station.db");
    let alias = dir.path().join("current.db");
    std::os::unix::fs::symlink("station.db", &alias).unwrap();
    let _station = ferrite_daemon::station_lock(&path).unwrap().unwrap();
    let mut db = Store::open(&path).unwrap();
    db.transaction(|tx| tx.queue_forward(id, "Q2XYZ")).unwrap();
    let by = db.next_offer_session().unwrap();
    assert_eq!(db.claim_offers("Q2XYZ", 0, 1, by).unwrap().len(), 1);
    let key = ferrite_store::QueueKey::new(id, "SMTP", Some("one@example.org"));
    assert!(db.claim_delivery(&key, i64::MAX).unwrap().is_some());

    let out = Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"))
        .args(["forward", "requeue", &id.to_string(), "--db"])
        .arg(&alias)
        .args(["--queue", "SMTP", "--to", "one@example.org"])
        .output()
        .unwrap();
    let bbs = db.offer_state(id, "Q2XYZ").unwrap();
    let email = db.delivery_state(&key).unwrap();
    assert_eq!(
        (bbs.as_deref(), email.as_deref(), db.has_offered("Q2XYZ", Some(by)).unwrap()),
        (Some("offered"), Some("offered"), true),
        "{}",
        text(&out)
    );
    assert!(!out.status.success());
}

/// Every way of choosing (the default, `--all`, `--to`), on either queue,
/// leaves a running station's live email attempt and BBS offer alone; both
/// outcomes are then recorded.
#[test]
fn no_requeue_choice_takes_what_is_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[("one@example.org", "pending")]);
    let path = dir.path().join("station.db");
    let _station = ferrite_daemon::station_lock(&path).unwrap().unwrap();
    let mut db = Store::open(&path).unwrap();
    db.transaction(|tx| tx.queue_forward(id, "Q2XYZ")).unwrap();
    let by = db.next_offer_session().unwrap();
    assert_eq!(db.claim_offers("Q2XYZ", 0, 1, by).unwrap().len(), 1);
    let key = ferrite_store::QueueKey::new(id, "SMTP", Some("one@example.org"));
    assert!(db.claim_delivery(&key, i64::MAX).unwrap().is_some());
    for (queue, address) in [("Q2XYZ", "team"), ("SMTP", "one@example.org")] {
        for choice in [vec![], vec!["--all"], vec!["--to", address]] {
            let mut args = vec!["--queue", queue];
            args.extend(choice);
            let out = requeue(dir.path(), id, &args);
            assert!(!out.status.success() && text(&out).contains("in flight"), "{}", text(&out));
            assert!(db.has_offered("Q2XYZ", Some(by)).unwrap());
            assert!(db.forward_unresolved("SMTP").unwrap()[0].in_flight);
        }
    }
    assert!(db.transaction(|tx| tx.finish_delivery(&key, "sent", None)).unwrap());
    assert_eq!(db.transaction(|tx| tx.set_offer_state(id, "Q2XYZ", "sent")).unwrap(), 1);
    assert!(db.deliveries(id).unwrap().iter().all(|d| d.state == "sent"));
}

/// The lock file, made by whoever comes first, is readable by everyone,
/// whatever their umask: the station's account must be able to open it to
/// lock it, even if a command run as root with umask 077 made it.
#[cfg(unix)]
#[test]
fn the_lock_file_is_readable_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[("one@example.org", "rejected")]);
    let db = dir.path().join("station.db");
    let out = Command::new("sh")
        .arg("-c")
        .arg("umask 077; exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_ferrite-bbs"))
        .args(["forward", "requeue", &id.to_string(), "--all", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let mode = std::fs::metadata(ferrite_daemon::lock_path(&db)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.into(), b.into())
}

/// F102: by default only the delivery whose outcome is unknown goes back;
/// every delivery is listed with its state. `--to` picks one; `--all` all
/// that can go.
#[test]
fn requeue_chooses_deliveries() {
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), MIXED);
    let out = requeue(dir.path(), id, &[]);
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    for a in ["one@example.org", "two@example.org", "three@example.org"] {
        assert!(t.contains(a), "{a}: {t}");
    }
    assert!(t.contains("one@example.org: offered -> pending"), "{t}");
    assert_eq!(
        states(dir.path(), id),
        [
            pair("one@example.org", "pending"),
            pair("three@example.org", "deferred"),
            pair("two@example.org", "rejected")
        ],
        "the others keep their state"
    );

    let out = requeue(dir.path(), id, &["--to", "two@example.org"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(states(dir.path(), id)[2], pair("two@example.org", "pending"));
    assert_eq!(states(dir.path(), id)[1], pair("three@example.org", "deferred"), "untouched");

    let out = requeue(dir.path(), id, &["--all"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(states(dir.path(), id).iter().all(|(_, s)| s == "pending"));
}

/// F103: when nothing can go back, it says why, per delivery, and fails.
#[test]
fn requeue_gives_its_reasons() {
    for (state, reason) in [("held", "waits for a hold"), ("sent", "already delivered")] {
        let dir = tempfile::tempdir().unwrap();
        let id = queued(dir.path(), &[("", state)]);
        let out = requeue(dir.path(), id, &[]);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(!out.status.success(), "{state}");
        assert!(err.contains(state) && err.contains(reason), "{state}: {err}");
        assert!(err.contains("team"), "the message's own To is shown: {err}");
        assert_eq!(states(dir.path(), id), [pair("", state)], "unchanged");
    }
    let dir = tempfile::tempdir().unwrap();
    let id = queued(dir.path(), &[]);
    let out = requeue(dir.path(), id, &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("isn't in the SMTP queue"));
}

/// F104: listing users on a database that doesn't exist fails and leaves
/// nothing behind.
#[test]
fn user_list_needs_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("typo.db");
    let out = Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"))
        .args(["user", "list", "--db"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(!out.status.success() && !path.exists(), "{}", text(&out));
}

/// F105: a poll that can't read the queue is a failure, not an empty queue.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_poll_isnt_an_empty_queue() {
    let client = |store| ferrite_smtp::Client {
        store,
        hostname: "q1abc.example.org".into(),
        smarthost: Some("127.0.0.1:9".into()),
        give_up: std::time::Duration::from_secs(86_400),
        unrecorded: Default::default(),
        internet_sender: None,
        source: None,
    };
    let stopped = ferrite_store::StoreHandle::spawn(Store::open_in_memory().unwrap());
    stopped.shutdown();
    while stopped.is_alive() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let c = client(stopped);
    assert!(c.poll().await.is_err(), "the store is gone");
    assert!(c.uncertain().await.is_err());
    let c = client(ferrite_store::StoreHandle::spawn(Store::open_in_memory().unwrap()));
    assert_eq!(c.poll().await, Ok(0), "empty, and said so");
    assert_eq!(c.uncertain().await, Ok(vec![]));
}

/// F110: the CLI takes roles as SETROLE and the web do.
#[test]
fn the_cli_parses_roles_like_everyone_else() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("station.db");
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ferrite-bbs"))
            .args(["user"])
            .args(args)
            .args(["--db"])
            .arg(&db)
            .output()
            .unwrap()
    };
    let out = cli(&["add", "Q3DEF", "--roles", "user"]);
    assert!(out.status.success(), "{}", text(&out));
    let roles = || Store::open(&db).unwrap().user_by_login("Q3DEF").unwrap().unwrap().roles;
    for (input, ok, after) in [
        ("user sysop bogus", false, "user"),
        ("", false, "user"),
        ("User, SYSOP user", true, "user,sysop"),
    ] {
        let out = cli(&["roles", "Q3DEF", input]);
        assert_eq!(out.status.success(), ok, "{input:?}: {}", text(&out));
        assert_eq!(roles(), after, "{input:?}");
    }
}
