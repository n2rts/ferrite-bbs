//! Counts for the station's pages: messages received, by where they came
//! from and their type, and what forwarding sessions moved, per partner;
//! each in equal time buckets. Where a message came from is told in kinds
//! (a partner by call, local users, email, other), never its raw origin,
//! which may be a sender's IP address. Imported mail isn't counted: it
//! arrived before this station did.

use rusqlite::params;

use crate::{IMPORT_ORIGIN, Result, Store};

/// Time buckets: `step` seconds each, aligned so that one starts at
/// `offset` (0 for hours and UTC days; 345 600 for weeks from Monday).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buckets {
    pub step: i64,
    pub offset: i64,
}

impl Buckets {
    pub const HOURS: Self = Self { step: 3600, offset: 0 };
    pub const DAYS: Self = Self { step: 86_400, offset: 0 };
    /// Weeks from Monday 00:00 UTC (1970-01-05 was one).
    pub const WEEKS: Self = Self { step: 7 * 86_400, offset: 4 * 86_400 };

    /// The start of the bucket `t` falls in.
    pub fn of(self, t: i64) -> i64 {
        (t - self.offset).div_euclid(self.step) * self.step + self.offset
    }
}

/// Where a received message came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// Forwarded by this partner (its call, upper case).
    Partner(String),
    /// Posted by a user here: the BBS, the web, NNTP, IMAP, a ttylink call.
    Local,
    /// Internet mail.
    Email,
    /// The rest: APRS messages, White Pages updates, anything else.
    Other,
}

/// One bucket's count of received messages from one source, of one type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub bucket: i64,
    pub source: Source,
    /// `P`, `B`, or `T`, if known.
    pub kind: Option<char>,
    pub messages: i64,
}

/// One bucket's forwarding with one partner, from its sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forwarded {
    pub bucket: i64,
    pub partner: String,
    pub sent: i64,
    pub received: i64,
}

/// A partner's sessions since a time, summed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartnerTotals {
    pub partner: String,
    pub sessions: i64,
    pub ok: i64,
    pub failed: i64,
    pub sent: i64,
    pub received: i64,
    pub declined_by_partner: i64,
    pub declined_by_us: i64,
    pub held: i64,
}

/// The kinds an origin falls in, as SQL over `origin`.
const SOURCE: &str = "CASE \
     WHEN origin LIKE 'fwd:%' THEN 'fwd' \
     WHEN origin LIKE 'smtp:%' OR origin = 'smtp' THEN 'email' \
     WHEN origin LIKE 'mailbox:%' OR origin LIKE 'web:%' OR origin LIKE 'nntp:%' \
       OR origin LIKE 'imap:%' OR origin LIKE 'ttylink:%' THEN 'local' \
     ELSE 'other' END";

impl Store {
    /// Messages received since `since`, per bucket, by source and type.
    pub fn received_counts(&self, since: i64, b: Buckets) -> Result<Vec<Received>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT ((received_at - ?2) / ?3) * ?3 + ?2 AS bucket, {SOURCE} AS source, \
                    CASE WHEN origin LIKE 'fwd:%' THEN upper(substr(origin, 5)) END AS partner, \
                    kind, COUNT(*) \
             FROM messages WHERE received_at >= ?1 AND origin <> ?4 \
             GROUP BY bucket, source, partner, kind ORDER BY bucket"
        ))?;
        let rows = stmt.query_map(params![since, b.offset, b.step, IMPORT_ORIGIN], |r| {
            let source: String = r.get(1)?;
            let partner: Option<String> = r.get(2)?;
            let kind: Option<String> = r.get(3)?;
            Ok(Received {
                bucket: r.get(0)?,
                source: match (source.as_str(), partner) {
                    ("fwd", Some(p)) if !p.is_empty() => Source::Partner(p),
                    ("local", _) => Source::Local,
                    ("email", _) => Source::Email,
                    _ => Source::Other,
                },
                kind: kind.and_then(|k| k.chars().next()),
                messages: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What sessions that began since `since` moved, per bucket of their
    /// start, by partner.
    pub fn forwarded_counts(&self, since: i64, b: Buckets) -> Result<Vec<Forwarded>> {
        let mut stmt = self.conn.prepare(
            "SELECT ((started_at - ?2) / ?3) * ?3 + ?2 AS bucket, partner, SUM(sent), SUM(received) \
             FROM forward_sessions WHERE started_at >= ?1 \
             GROUP BY bucket, partner ORDER BY bucket, partner",
        )?;
        let rows = stmt.query_map(params![since, b.offset, b.step], |r| {
            Ok(Forwarded {
                bucket: r.get(0)?,
                partner: r.get(1)?,
                sent: r.get(2)?,
                received: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// When each session since `since` began: one partner's, or every one's.
    pub fn session_starts(&self, partner: Option<&str>, since: i64) -> Result<Vec<i64>> {
        let partner = partner.map(str::to_ascii_uppercase);
        let mut stmt = self.conn.prepare(
            "SELECT started_at FROM forward_sessions \
             WHERE started_at >= ?1 AND (?2 IS NULL OR partner = ?2) ORDER BY started_at",
        )?;
        let rows = stmt.query_map(params![since, partner], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Messages received since `since` in each public area, counting only
    /// what readers can see (not killed, not held), most first; at most
    /// `limit` areas.
    pub fn area_traffic(&self, since: i64, limit: i64) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT a.name, COUNT(*) AS n FROM message_areas ma \
             JOIN areas a ON a.id = ma.area_id JOIN messages m ON m.id = ma.message_id \
             WHERE a.kind = 'public' AND ma.killed_at IS NULL AND ma.hold_reason IS NULL \
               AND m.received_at >= ?1 AND m.origin <> ?3 \
             GROUP BY a.id ORDER BY n DESC, a.name LIMIT ?2",
        )?;
        let rows =
            stmt.query_map(params![since, limit, IMPORT_ORIGIN], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Each partner's sessions since `since`, summed.
    pub fn partner_totals(&self, since: i64) -> Result<Vec<PartnerTotals>> {
        let mut stmt = self.conn.prepare(
            "SELECT partner, COUNT(*), SUM(outcome = 'ok'), SUM(outcome = 'failed'), SUM(sent), \
                    SUM(received), SUM(declined_by_partner), SUM(declined_by_us), SUM(held) \
             FROM forward_sessions WHERE started_at >= ?1 GROUP BY partner ORDER BY partner",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(PartnerTotals {
                partner: r.get(0)?,
                sessions: r.get(1)?,
                ok: r.get(2)?,
                failed: r.get(3)?,
                sent: r.get(4)?,
                received: r.get(5)?,
                declined_by_partner: r.get(6)?,
                declined_by_us: r.get(7)?,
                held: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Direction, NewMessage, Outcome, SessionCounts, SessionEnd};

    fn message(s: &mut Store, origin: &str, kind: Option<char>, at: i64) {
        s.transaction(|tx| {
            tx.insert_message(&NewMessage {
                kind,
                received_at: Some(at),
                raw: b"Subject: x\r\n\r\nx\r\n".to_vec(),
                origin: origin.into(),
                ..Default::default()
            })
        })
        .unwrap();
    }

    #[test]
    fn buckets_align_to_hours_days_and_mondays() {
        let t = 1_798_567_020; // Tue 2026-12-29 17:57Z
        assert_eq!(Buckets::HOURS.of(t), 1_798_563_600);
        assert_eq!(Buckets::DAYS.of(t), 1_798_502_400);
        assert_eq!(Buckets::WEEKS.of(t), 1_798_416_000, "Monday 2026-12-28");
        let saturday = t + 4 * 86_400;
        assert_eq!(Buckets::WEEKS.of(saturday), 1_798_416_000, "a Saturday: the Monday before");
        assert_eq!(Buckets::DAYS.of(1_798_502_400), 1_798_502_400, "a bucket's own start");
        assert_eq!(Buckets::DAYS.of(1_798_502_399), 1_798_416_000);
    }

    #[test]
    fn received_by_kind_of_source_never_the_raw_origin() {
        let mut s = Store::open_in_memory().unwrap();
        let day = 1_798_502_400;
        message(&mut s, "fwd:q2xyz", Some('B'), day + 10);
        message(&mut s, "fwd:Q2XYZ", Some('B'), day + 20);
        message(&mut s, "fwd:Q3DEF", Some('P'), day + 30);
        message(&mut s, "web:Q3DEF", Some('P'), day + 40);
        message(&mut s, "mailbox:Q3DEF", Some('B'), day + 50);
        message(&mut s, "ttylink:Q4GHI", Some('P'), day + 55);
        message(&mut s, "smtp:192.0.2.7", Some('P'), day + 60);
        message(&mut s, "aprs:Q5JKL", Some('P'), day + 70);
        message(&mut s, "wp", Some('P'), day + 80);
        message(&mut s, IMPORT_ORIGIN, Some('B'), day + 90);
        message(&mut s, "fwd:Q2XYZ", Some('B'), day + 86_400);
        message(&mut s, "fwd:Q2XYZ", Some('B'), day - 1);
        let got = s.received_counts(day, Buckets::DAYS).unwrap();
        let first: Vec<(Source, Option<char>, i64)> = got
            .iter()
            .filter(|r| r.bucket == day)
            .map(|r| (r.source.clone(), r.kind, r.messages))
            .collect();
        assert!(first.contains(&(Source::Partner("Q2XYZ".into()), Some('B'), 2)), "{first:?}");
        assert!(first.contains(&(Source::Partner("Q3DEF".into()), Some('P'), 1)), "{first:?}");
        assert!(first.contains(&(Source::Local, Some('P'), 2)), "web and ttylink: {first:?}");
        assert!(first.contains(&(Source::Local, Some('B'), 1)), "{first:?}");
        assert!(first.contains(&(Source::Email, Some('P'), 1)), "{first:?}");
        assert!(first.contains(&(Source::Other, Some('P'), 2)), "aprs and wp: {first:?}");
        let total: i64 = first.iter().map(|r| r.2).sum();
        assert_eq!(total, 9, "the imported one isn't counted");
        let next: i64 = got.iter().filter(|r| r.bucket == day + 86_400).map(|r| r.messages).sum();
        assert_eq!(next, 1);
        assert!(got.iter().all(|r| r.bucket >= day), "before `since` isn't counted");
    }

    #[test]
    fn areas_by_what_readers_can_see() {
        use crate::AreaKind;
        let mut s = Store::open_in_memory().unwrap();
        let day = 1_798_502_400;
        s.transaction(|tx| {
            let tech = tx.ensure_area("tech", None, AreaKind::Public, true)?;
            let ww = tx.ensure_area("ww", None, AreaKind::Public, true)?;
            let mine = tx.ensure_area("q3def", None, AreaKind::Private, true)?;
            let file = |area: i64, at: i64| -> crate::Result<i64> {
                let m = tx.insert_message(&NewMessage {
                    received_at: Some(at),
                    raw: b"Subject: x

x
"
                    .to_vec(),
                    origin: "fwd:Q2XYZ".into(),
                    ..Default::default()
                })?;
                tx.add_to_area(m, area, None)
            };
            file(tech, day + 1)?;
            file(ww, day + 2)?;
            file(ww, day + 3)?;
            let held = file(ww, day + 4)?;
            tx.set_hold(ww, held, Some(&crate::Hold::Manual))?;
            let killed = file(tech, day + 5)?;
            tx.kill(tech, killed)?;
            file(tech, day - 100)?;
            file(mine, day + 6)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.area_traffic(day, 10).unwrap(),
            [("ww".to_string(), 2), ("tech".to_string(), 1)]
        );
        assert_eq!(s.area_traffic(day, 1).unwrap().len(), 1);
    }

    #[test]
    fn forwarded_and_totals_from_the_sessions() {
        let s = Store::open_in_memory().unwrap();
        let day = 1_798_502_400;
        let session = |p: &str, at: i64, outcome: Outcome, sent: i64, received: i64| {
            let id = s.session_started(p, Direction::Call, "", false, at).unwrap();
            s.session_ended(
                id,
                &SessionEnd {
                    ended_at: at + 60,
                    duration_ms: 60_000,
                    outcome,
                    connected: true,
                    via: None,
                    error: None,
                    counts: SessionCounts {
                        sent,
                        received,
                        declined_by_partner: 1,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        };
        session("Q2XYZ", day + 100, Outcome::Ok, 3, 1);
        session("Q2XYZ", day + 200, Outcome::Failed, 2, 0);
        session("Q3DEF", day + 86_400 + 5, Outcome::Ok, 0, 4);
        session("Q2XYZ", day - 10, Outcome::Ok, 50, 50);
        let cut = s.session_started("Q2XYZ", Direction::Call, "", false, day + 300).unwrap();
        s.interrupt_sessions().unwrap();
        assert!(s.session(cut).unwrap().is_some());
        let f = s.forwarded_counts(day, Buckets::DAYS).unwrap();
        assert_eq!(
            f,
            [
                Forwarded { bucket: day, partner: "Q2XYZ".into(), sent: 5, received: 1 },
                Forwarded { bucket: day + 86_400, partner: "Q3DEF".into(), sent: 0, received: 4 },
            ]
        );
        let t = s.partner_totals(day).unwrap();
        assert_eq!(t.len(), 2);
        // The interrupted one is a session, but neither ok nor failed.
        assert_eq!(
            (t[0].partner.as_str(), t[0].sessions, t[0].ok, t[0].failed),
            ("Q2XYZ", 3, 1, 1)
        );
        assert_eq!((t[0].sent, t[0].received, t[0].declined_by_partner), (5, 1, 2));
        assert_eq!(
            s.session_starts(Some("q2xyz"), day).unwrap(),
            [day + 100, day + 200, day + 300]
        );
        assert_eq!(s.session_starts(None, day).unwrap().len(), 4);
    }
}
