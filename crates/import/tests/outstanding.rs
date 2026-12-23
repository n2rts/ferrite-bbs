//! The drain report: an empty queue against a missing one, the queue's
//! problems, JNOS's obligations by its forward.bbs apart from ferrite's
//! candidates, and the comparison of two runs. Synthetic, fake calls; the
//! queue files are laid out as the station's JNOS binary was seen to write
//! them (host, sender, recipients; the message beside it).

use std::path::Path;

use ferrite_import::outstanding::{self, Facts, Inventory, Options};

/// A message as it sits in an area file: separator, header, body, and the
/// blank line before the next separator.
fn msg(headers: &str, body: &str) -> String {
    format!("From q3def Sat Dec 19 14:51:19 2026\r\n{headers}\r\n{body}\r\n\r\n")
}

fn bulletin(bid: &str, extra: &str) -> String {
    msg(
        &format!(
            "Message-Id: <{bid}@q3def.bbs>\r\nFrom: q3def@q3def\r\nTo: tech@ww\r\nX-BBS-Msg-Type: B\r\n{extra}"
        ),
        &format!("bulletin {bid}"),
    )
}

fn write(dir: &Path, name: &str, text: &str) {
    let p = dir.join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

const FORWARD: &str =
    "# partners\r\n---\r\nq2xyz\r\nnetrom Q2XYZ-7\r\ntech q2xyz\r\nnoam\r\n---\r\n";

/// A station with nothing owed: forward.bbs, one area all marked sent, an
/// empty queue.
fn station(dir: &Path) {
    write(dir, "spool/forward.bbs", FORWARD);
    write(dir, "spool/mail/tech.txt", &bulletin("1_Q3DEF", "X-Forwarded-To: Q2XYZ\r\n"));
    std::fs::create_dir_all(dir.join("spool/mqueue")).unwrap();
    write(dir, "spool/mqueue/sequence.seq", "210");
}

fn run(dir: &Path) -> Inventory {
    outstanding::outstanding(dir, &Options::default())
}

#[test]
fn an_empty_queue_is_not_a_missing_one() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    let inv = run(d.path());
    assert!(inv.complete(), "{inv}");
    assert!(inv.smtp.is_empty() && inv.packet.is_empty());
    let q = inv.sources.iter().find(|s| s.name == "mqueue/").unwrap();
    assert_eq!(q.state, "read", "sequence.seq is there");
    assert_eq!(inv.partners[0].marked, 1);
    assert_eq!(inv.partners[0].no_file, ["q2xyz", "noam"]);

    std::fs::remove_file(d.path().join("spool/mqueue/sequence.seq")).unwrap();
    let inv = run(d.path());
    assert!(inv.complete(), "{inv}");
    assert_eq!(inv.sources.iter().find(|s| s.name == "mqueue/").unwrap().state, "empty");

    // Missing: nothing found, and nothing proven.
    std::fs::remove_dir(d.path().join("spool/mqueue")).unwrap();
    let inv = run(d.path());
    assert!(!inv.complete());
    assert!(inv.gaps.iter().any(|g| g.contains("no mqueue directory")), "{:?}", inv.gaps);
    let text = inv.to_string();
    assert!(text.contains("INCOMPLETE"), "{text}");
    assert!(text.contains("queue wasn't read") && !text.contains("0 recipients"), "{text}");

    // So does a missing forward.bbs, or mail directory.
    std::fs::remove_file(d.path().join("spool/forward.bbs")).unwrap();
    std::fs::remove_dir_all(d.path().join("spool/mail")).unwrap();
    let gaps = run(d.path()).gaps.join("\n");
    assert!(gaps.contains("no forward.bbs") && gaps.contains("no mail directory"), "{gaps}");
}

#[test]
fn each_queued_recipient_and_every_broken_job() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    let q = "spool/mqueue";
    // Two recipients left in one job; a job whose message is missing; a
    // message whose job is missing.
    write(
        d.path(),
        &format!("{q}/211.wrk"),
        "example.org\nq5jkl@q1abc.example.org\nq5jkl\none@example.org\n",
    );
    write(
        d.path(),
        &format!("{q}/211.txt"),
        "Message-Id: <210@q1abc.example.org>\nTo: one@example.org\n\nprobe\n",
    );
    write(
        d.path(),
        &format!("{q}/213.wrk"),
        "example.org\nq5jkl@q1abc.example.org\ntwo@example.org\n",
    );
    write(d.path(), &format!("{q}/215.txt"), "To: lost@example.org\n\nlost\n");
    let inv = run(d.path());
    assert!(inv.complete(), "problems are findings, not gaps: {:?}", inv.gaps);
    let to: Vec<(&str, &str)> =
        inv.smtp.iter().map(|s| (s.job.as_str(), s.recipient.as_str())).collect();
    assert_eq!(to, [("211", "q5jkl"), ("211", "one@example.org"), ("213", "two@example.org")]);
    assert_eq!(inv.smtp[0].host, "example.org");
    assert_eq!(inv.smtp[0].sender, "q5jkl@q1abc.example.org");
    assert_eq!(
        inv.smtp[0].data.as_ref().unwrap().message_id.as_deref(),
        Some("<210@q1abc.example.org>")
    );
    assert!(inv.smtp[2].data.is_none());
    let problems: Vec<&str> = inv.smtp_problems.iter().map(|p| p.problem.as_str()).collect();
    assert!(problems[0].starts_with("work file without data"), "{problems:?}");
    assert!(problems[1].starts_with("data without a work file"), "{problems:?}");
    let text = inv.to_string();
    assert!(text.contains("NO DATA FILE") && text.contains("PROBLEM"), "{text}");
    assert!(!text.contains("probe\n") && !text.contains("lost\n"), "no bodies: {text}");

    // A work file that can't be read as one, and a lock file: gaps.
    write(d.path(), &format!("{q}/216.wrk"), "example.org\n");
    write(d.path(), &format!("{q}/217.lck"), "");
    let inv = run(d.path());
    let gaps = inv.gaps.join("\n");
    assert!(gaps.contains("216.wrk: not understood"), "{gaps}");
    assert!(gaps.contains("217.lck: a lock file"), "{gaps}");
}

#[test]
fn owed_by_jnos_rules_listed_by_state() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    let owed = bulletin("2_Q3DEF", "");
    let tech = [
        bulletin("1_Q3DEF", "X-Forwarded-To: Q2XYZ\r\n"),
        owed.clone(),
        bulletin("3_Q3DEF", "X-BBS-Hold: age\r\n"),
        bulletin("4_Q3DEF", "X-BBS-Hold: loop\r\n"),
        msg(
            "Message-Id: <5_Q3DEF@q3def.bbs>\r\nTo: tech@ww\r\nX-BBS-Msg-Type: B\r\n",
            "R:261219/1450Z @:Q2XYZ.#NYC.NY.USA.NOAM\r\nbody",
        ),
        msg("To: tech@ww\r\nX-BBS-Msg-Type: B\r\n", "no bid"),
        msg(
            "Message-Id: <202@q1abc.example.org>\r\nTo: tech@ww\r\nX-BBS-Msg-Type: B\r\n",
            "entered here",
        ),
        bulletin("7_Q3DEF", "X-Forwarded-To: relay.example.org\r\n"),
    ]
    .concat();
    write(d.path(), "spool/mail/tech.txt", &tech);
    // The same message in another area it's forwarded: one item, two places.
    write(d.path(), "spool/mail/q2xyz.txt", &owed);
    // Its BID on different bytes in an area nobody is sent.
    write(d.path(), "spool/mail/wx.txt", &bulletin("2_Q3DEF", "Subject: other\r\n"));
    let inv = run(d.path());
    assert!(inv.complete(), "{:?}", inv.gaps);
    assert_eq!(inv.partners[0].marked, 1);
    assert_eq!(inv.partners[0].no_file, ["noam"]);
    let states: Vec<(Option<&str>, &str)> =
        inv.packet.iter().map(|p| (p.bid.as_deref(), p.state.as_str())).collect();
    assert_eq!(
        states,
        [
            (Some("2_Q3DEF"), "outstanding"),
            (Some("3_Q3DEF"), "held (age)"),
            (Some("4_Q3DEF"), "loop"),
            (Some("5_Q3DEF"), "in its path"),
            (None, "outstanding"),
            (None, "outstanding"),
            (Some("7_Q3DEF"), "outstanding"),
        ]
    );
    assert_eq!(inv.packet[0].records, ["mail/q2xyz.txt#1", "mail/tech.txt#2"]);
    assert!(
        inv.packet[0].flags[0].contains("also on mail/wx.txt#1, which the import keeps without it"),
        "{:?}",
        inv.packet[0].flags
    );
    assert!(inv.packet[4].flags[0].starts_with("no BID"));
    assert!(inv.packet[5].flags[0].starts_with("its Message-Id isn't a BID"));
    assert!(inv.packet[6].flags[0].contains("isn't a callsign"));
    assert!(inv.candidates.is_empty(), "no routes given, no candidates");
}

#[test]
fn ferrite_candidates_are_kept_apart() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    // An old bulletin, sent to Q2XYZ long ago, in an area JNOS sends it;
    // one in an area JNOS doesn't; and a personal message owed to Q2XYZ.
    let tech = [
        bulletin("1_Q3DEF", "X-Forwarded-To: Q2XYZ\r\n"),
        msg(
            "Message-Id: <8_Q3DEF@q3def.bbs>\r\nTo: q4ghi@q2xyz\r\nX-BBS-Msg-Type: P\r\n",
            "personal",
        ),
    ]
    .concat();
    write(d.path(), "spool/mail/tech.txt", &tech);
    write(d.path(), "spool/mail/wx.txt", &bulletin("9_Q3DEF", ""));
    // Ferrite's routes: bulletins to Q2XYZ and to a new partner, Q4GHI-1.
    let route = |f: &Facts<'_>| -> Result<Vec<String>, String> {
        match f.kind {
            Some('B') => Ok(vec!["Q2XYZ".into(), "Q4GHI-1".into()]),
            _ => Ok(Vec::new()),
        }
    };
    let opts = Options { cutoff: None, route: Some((&route, "routes.toml sha256 test".into())) };
    let inv = outstanding::outstanding(d.path(), &opts);
    assert!(inv.complete(), "{:?}", inv.gaps);
    // JNOS's obligation stands, and says ferrite wouldn't send it.
    assert_eq!(inv.packet.len(), 1);
    assert_eq!(inv.packet[0].bid.as_deref(), Some("8_Q3DEF"));
    assert!(inv.packet[0].flags.iter().any(|f| f.contains("ferrite's routes don't send this")));
    // Candidates: the archive matching the new partner, and the area JNOS
    // doesn't send; never what JNOS owes or has marked sent.
    let c: Vec<(&str, Option<&str>)> =
        inv.candidates.iter().map(|c| (c.partner.as_str(), c.bid.as_deref())).collect();
    assert_eq!(
        c,
        [("Q4GHI-1", Some("1_Q3DEF")), ("Q2XYZ", Some("9_Q3DEF")), ("Q4GHI-1", Some("9_Q3DEF"))]
    );
    assert!(inv.candidates.iter().all(|c| c.state == "candidate"));
    let text = inv.to_string();
    assert!(text.contains("not obligations"), "{text}");
}

#[test]
fn two_runs_compared() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/mail/tech.txt", &bulletin("2_Q3DEF", ""));
    let before = run(d.path());
    assert_eq!(before.packet.len(), 1);
    // Saved and read back, as the CLI does.
    let before: Inventory = serde_json::from_str(&serde_json::to_string(&before).unwrap()).unwrap();

    // Sent in the drain (JNOS marked it), and a job queued meanwhile.
    write(d.path(), "spool/mail/tech.txt", &bulletin("2_Q3DEF", "X-Forwarded-To: Q2XYZ\r\n"));
    write(
        d.path(),
        "spool/mqueue/220.wrk",
        "example.org\nq5jkl@q1abc.example.org\nlate@example.org\n",
    );
    write(d.path(), "spool/mqueue/220.txt", "To: late@example.org\n\nlate\n");
    let now = run(d.path());
    assert_ne!(before.snapshot, now.snapshot);
    let c = outstanding::compare(&before, &now);
    assert_eq!(c.removed.len(), 1, "{c}");
    assert!(c.removed[0].contains("2_Q3DEF"), "{c}");
    assert_eq!(c.added.len(), 1, "{c}");
    assert!(c.added[0].contains("late@example.org"), "{c}");
    assert!(c.sources.iter().any(|s| s.starts_with("mqueue/")), "{c}");
    assert_eq!(
        outstanding::compare(&now, &run(d.path())),
        outstanding::Changes { kept: 1, ..Default::default() }
    );
}

#[test]
fn the_cutoff_the_identity_and_reading_only() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(
        d.path(),
        "spool/mqueue/211.wrk",
        "example.org\nq5jkl@q1abc.example.org\none@example.org\n",
    );
    write(d.path(), "spool/mqueue/211.txt", "To: one@example.org\n\nprobe\n");
    let files = |dir: &Path| -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(p) = stack.pop() {
            for e in std::fs::read_dir(&p).unwrap() {
                let e = e.unwrap().path();
                if e.is_dir() {
                    stack.push(e);
                } else {
                    out.push((e.display().to_string(), std::fs::read(&e).unwrap()));
                }
            }
        }
        out.sort();
        out
    };
    let untouched = files(d.path());
    let now = jiff::Timestamp::now();
    let later = Options { cutoff: Some(now + jiff::SignedDuration::from_hours(1)), route: None };
    let a = outstanding::outstanding(d.path(), &later);
    assert!(a.complete(), "{:?}", a.gaps);
    let earlier = Options { cutoff: Some(now - jiff::SignedDuration::from_hours(1)), route: None };
    let b = outstanding::outstanding(d.path(), &earlier);
    assert!(b.gaps.iter().any(|g| g.contains("after the cutoff")), "{:?}", b.gaps);
    assert_eq!(a.snapshot, b.snapshot, "the same inputs, the same identity");
    assert_eq!(files(d.path()), untouched, "nothing written");

    // Received mail JNOS hadn't delivered: listed as a gap, not guessed at.
    write(d.path(), "spool/rqueue/12.txt", "x");
    assert!(run(d.path()).gaps.iter().any(|g| g.starts_with("rqueue/12.txt")));
}

#[test]
fn every_matching_smtp_job_counts_in_the_comparison() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    let job = |id| {
        write(
            d.path(),
            &format!("spool/mqueue/{id}.wrk"),
            "example.org\nsender\none@example.org\n",
        );
        write(d.path(), &format!("spool/mqueue/{id}.txt"), "To: one@example.org\n\nprobe\n");
    };
    job(211);
    let before = run(d.path());
    job(212);
    let after = run(d.path());
    assert_eq!(after.smtp.len(), 2);
    let c = outstanding::compare(&before, &after);
    assert_eq!((c.added.len(), c.kept), (1, 1), "{c}");
    assert!(c.added[0].contains("212"));
    assert_eq!(outstanding::compare(&after, &after).kept, 2);
}

#[test]
fn changing_the_envelope_is_not_an_unchanged_job() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/mqueue/211.txt", "To: one@example.org\n\nprobe\n");
    write(d.path(), "spool/mqueue/211.wrk", "example.org\nsender\none@example.org\n");
    let before = run(d.path());
    write(d.path(), "spool/mqueue/211.wrk", "other.example.org\nanother\none@example.org\n");
    let after = run(d.path());
    let c = outstanding::compare(&before, &after);
    assert_eq!(c.kept, 0, "{c}");
    assert!(!c.added.is_empty() && !c.removed.is_empty(), "{c}");
}

#[test]
fn an_empty_top_level_mqueue_cannot_hide_a_spool_job() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/mqueue/211.txt", "To: one@example.org\n\nprobe\n");
    write(d.path(), "spool/mqueue/211.wrk", "example.org\nsender\none@example.org\n");
    assert_eq!(run(d.path()).smtp.len(), 1);
    std::fs::create_dir(d.path().join("mqueue")).unwrap();
    let inv = run(d.path());
    assert!(!inv.complete() || inv.smtp.len() == 1, "{inv}");
}

#[test]
fn a_bid_rejected_by_the_importer_is_not_a_reliable_identifier() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/mail/tech.txt", &bulletin("123456789_Q3DEF", "X-BBS-Hold: age\r\n"));
    let inv = run(d.path());
    assert_eq!(inv.packet.len(), 1);
    let p = &inv.packet[0];
    assert!(p.bid.is_none() && !p.flags.is_empty(), "{p:?}");
}

#[test]
fn identical_records_in_one_area_do_not_hide_a_bid_conflict() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    let b = bulletin("2_Q3DEF", "X-BBS-Hold: age\r\n");
    write(d.path(), "spool/mail/tech.txt", &b.repeat(2));
    let inv = run(d.path());
    assert!(inv.packet.iter().any(|p| !p.flags.is_empty()), "{inv}");
}

/// What JNOS keeps beside its area files is skipped; anything else in the
/// mail directory, which could be mail, is a gap.
#[test]
fn unknown_things_in_the_mail_directory_are_gaps() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/mail/tech.ind", "index");
    write(d.path(), "spool/mail/q5jkl.usr", "read");
    write(d.path(), "spool/mail/tech.inf", "");
    assert!(run(d.path()).complete());
    write(d.path(), "spool/mail/ham/radio.txt", &bulletin("9_Q3DEF", ""));
    write(d.path(), "spool/mail/tech.lck", "");
    write(d.path(), "spool/mail/tech.bak", "x");
    let gaps = run(d.path()).gaps.join("\n");
    assert!(gaps.contains("mail/ham: a directory"), "{gaps}");
    assert!(gaps.contains("mail/tech.lck: a lock file"), "{gaps}");
    assert!(gaps.contains("mail/tech.bak: not an area file"), "{gaps}");
}

/// The report's messages are the import's: cross-posts, repeats in one
/// file, another envelope, a reused BID, a bad BID, and identical messages
/// without one, all counted alike.
#[test]
fn the_report_identifies_messages_as_the_import_does() {
    let m = |bid: Option<&str>, body: &str, sender: &str| {
        let id = bid.map(|b| format!("Message-Id: <{b}@q3def.bbs>\r\n")).unwrap_or_default();
        format!(
            "From {sender} Sat Dec 19 14:51:19 2026\r\n{id}To: tech@ww\r\nX-BBS-Msg-Type: B\r\n\r\n\
             {body}\r\n\r\n"
        )
    };
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    // The connect line first: a second line of more than one word is it.
    write(d.path(), "spool/forward.bbs", "---\r\nq2xyz\r\nnetrom Q2XYZ-7\r\ntech wx hf\r\n---\r\n");
    let tech = [
        m(Some("1_Q3DEF"), "a", "q3def"),
        m(Some("1_Q3DEF"), "a", "q3def"),
        m(Some("2_Q3DEF"), "b", "q3def"),
        m(Some("123456789_Q3DEF"), "bad", "q3def"),
        m(None, "same", "q3def"),
        m(None, "same", "q3def"),
    ];
    let wx = [
        m(Some("1_Q3DEF"), "a", "q3def"),
        m(Some("2_Q3DEF"), "b", "q4ghi"),
        m(Some("3_Q3DEF"), "c", "q3def"),
    ];
    let hf = [m(Some("3_Q3DEF"), "other", "q3def"), m(Some("1_Q3DEF"), "a", "q3def")];
    write(d.path(), "spool/mail/tech.txt", &tech.concat());
    write(d.path(), "spool/mail/wx.txt", &wx.concat());
    write(d.path(), "spool/mail/hf.txt", &hf.concat());

    let mut store = ferrite_store::Store::open_in_memory().unwrap();
    let imported = ferrite_import::import_jnos(d.path(), &mut store, &Default::default()).unwrap();
    assert!(imported.passed());
    let inv = run(d.path());
    assert!(inv.complete(), "{:?}", inv.gaps);
    assert_eq!(inv.packet.len(), store.count(ferrite_store::Table::Messages).unwrap() as usize);
    let mut bids: Vec<&str> = inv.packet.iter().filter_map(|p| p.bid.as_deref()).collect();
    bids.sort();
    assert_eq!(bids, ["1_Q3DEF", "2_Q3DEF", "3_Q3DEF"]);
    let flagged = inv.packet.iter().filter(|p| !p.flags.is_empty()).count();
    assert_eq!(flagged, inv.packet.len(), "every one is a conflict, a bad BID, or has none");
}

/// An input that changes while no finding does is called out; a file the
/// router reads, found in both places, is a gap like any other.
#[test]
fn quiet_changes_and_ambiguous_routing_inputs() {
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(d.path(), "spool/users.dat", "q5jkl 1797774515 M20 -n Pat\n");
    let before = run(d.path());
    write(d.path(), "spool/users.dat", "q5jkl 1797774515 M20 -n Pat\nq4ghi 1797774515 M20\n");
    let c = outstanding::compare(&before, &run(d.path()));
    assert!(c.inputs_changed_only, "{c}");
    assert!(c.to_string().contains("WARNING"), "{c}");

    write(d.path(), "users.dat", "q5jkl 1797774515 M20\n");
    let gaps = run(d.path()).gaps.join("\n");
    assert!(gaps.contains("both users.dat and spool/users.dat"), "{gaps}");
}

/// A job removed after the cutoff leaves nothing to read, but its directory
/// changed: a gap. (Setting a directory's time back needs Unix.)
#[cfg(unix)]
#[test]
fn a_job_removed_after_the_cutoff_is_a_gap() {
    use std::time::{Duration, SystemTime};
    let d = tempfile::tempdir().unwrap();
    station(d.path());
    write(
        d.path(),
        "spool/mqueue/211.wrk",
        "example.org\nq5jkl@q1abc.example.org\none@example.org\n",
    );
    write(d.path(), "spool/mqueue/211.txt", "To: one@example.org\n\nprobe\n");
    let old = SystemTime::now() - Duration::from_secs(7200);
    let mut all =
        vec![d.path().join("spool"), d.path().join("spool/mail"), d.path().join("spool/mqueue")];
    for dir in all.clone() {
        for e in std::fs::read_dir(dir).unwrap() {
            all.push(e.unwrap().path());
        }
    }
    for p in &all {
        std::fs::File::open(p).unwrap().set_modified(old).unwrap();
    }
    let cutoff = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1);
    let opts = Options { cutoff: Some(cutoff), route: None };
    let inv = outstanding::outstanding(d.path(), &opts);
    assert!(inv.complete(), "{:?}", inv.gaps);
    std::fs::remove_file(d.path().join("spool/mqueue/211.wrk")).unwrap();
    std::fs::remove_file(d.path().join("spool/mqueue/211.txt")).unwrap();
    let inv = outstanding::outstanding(d.path(), &opts);
    assert!(inv.gaps.iter().any(|g| g.starts_with("spool/mqueue/ was modified")), "{:?}", inv.gaps);
}
