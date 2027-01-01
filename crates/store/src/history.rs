//! Forwarding sessions, one row each, either way: begun when the session
//! starts and finished when it ends, so a session cut off by a shutdown or
//! a crash is still there, marked interrupted at the next start. Kept for
//! the station's pages after the queue rows they moved are purged.

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store, StoreError};

/// Which side opened a forwarding session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// We called the partner.
    Call,
    /// The partner called us.
    Answer,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Answer => "answer",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "call" => Ok(Self::Call),
            "answer" => Ok(Self::Answer),
            _ => Err(StoreError::Invalid(format!("unknown session direction {s:?}"))),
        }
    }
}

/// How a session ended, or that it hasn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Running,
    Ok,
    Failed,
    /// Still running when the daemon stopped: its counts are unknown.
    Interrupted,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "running" => Ok(Self::Running),
            "ok" => Ok(Self::Ok),
            "failed" => Ok(Self::Failed),
            "interrupted" => Ok(Self::Interrupted),
            _ => Err(StoreError::Invalid(format!("unknown session outcome {s:?}"))),
        }
    }
}

/// What a session moved, as far as it got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionCounts {
    pub sent: i64,
    pub received: i64,
    /// Offered, and the partner had it or didn't want it.
    pub declined_by_partner: i64,
    /// Offered to us, and we had it or didn't want it.
    pub declined_by_us: i64,
    /// Received and held (loop or age).
    pub held: i64,
}

/// How a session ended, to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnd {
    pub ended_at: i64,
    pub duration_ms: i64,
    /// `Ok` or `Failed`.
    pub outcome: Outcome,
    /// A link to the partner was made (an answered session always has one).
    pub connected: bool,
    /// The connect line that reached the partner, for a call; kept as it
    /// was begun if `None`.
    pub via: Option<String>,
    pub error: Option<String>,
    pub counts: SessionCounts,
}

/// One forwarding session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: i64,
    /// The partner's callsign, upper case.
    pub partner: String,
    pub direction: Direction,
    /// For a call, the connect line that reached the partner (empty if none
    /// did); for an answer, the service it called in on.
    pub via: String,
    /// Answered while our own call to the partner was under way: it took
    /// what the partner sent and offered nothing.
    pub receive_only: bool,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub outcome: Outcome,
    pub connected: bool,
    pub error: Option<String>,
    pub counts: SessionCounts,
}

/// Which sessions to list; `None` is any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFilter {
    pub partner: Option<String>,
    pub direction: Option<Direction>,
    pub outcome: Option<Outcome>,
    /// Started at or after this time.
    pub since: Option<i64>,
}

/// A partner's sessions, summed up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartnerHistory {
    pub partner: String,
    /// The latest session, finished or not: the one that ended last, one
    /// not ended counted at its start. A partner that calls in while it's
    /// being called is answered as the call goes on, so the session that
    /// began last needn't be the one that ended last.
    pub last: SessionRecord,
    /// When the latest session that ended well ended.
    pub last_ok: Option<i64>,
    /// When the latest session that reached the partner began.
    pub last_contact: Option<i64>,
    /// Sessions that ended in failure after the latest that ended well
    /// (interrupted ones aren't counted either way).
    pub failures_in_a_row: i64,
}

const COLUMNS: &str = "id, partner, direction, via, receive_only, started_at, ended_at, \
     duration_ms, outcome, connected, error, sent, received, declined_by_partner, \
     declined_by_us, held";

fn record(r: &rusqlite::Row<'_>) -> rusqlite::Result<(SessionRecord, String, String)> {
    Ok((
        SessionRecord {
            id: r.get(0)?,
            partner: r.get(1)?,
            direction: Direction::Call,
            via: r.get(3)?,
            receive_only: r.get(4)?,
            started_at: r.get(5)?,
            ended_at: r.get(6)?,
            duration_ms: r.get(7)?,
            outcome: Outcome::Running,
            connected: r.get(9)?,
            error: r.get(10)?,
            counts: SessionCounts {
                sent: r.get(11)?,
                received: r.get(12)?,
                declined_by_partner: r.get(13)?,
                declined_by_us: r.get(14)?,
                held: r.get(15)?,
            },
        },
        r.get(2)?,
        r.get(8)?,
    ))
}

/// The record with its direction and outcome read from their names.
fn finish((mut rec, direction, outcome): (SessionRecord, String, String)) -> Result<SessionRecord> {
    rec.direction = Direction::parse(&direction)?;
    rec.outcome = Outcome::parse(&outcome)?;
    Ok(rec)
}

impl Store {
    /// Begins a session's row; its id, to finish it with.
    pub fn session_started(
        &self,
        partner: &str,
        direction: Direction,
        via: &str,
        receive_only: bool,
        started_at: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO forward_sessions (partner, direction, via, receive_only, started_at, \
             connected) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                partner.to_ascii_uppercase(),
                direction.as_str(),
                via,
                receive_only,
                started_at,
                // An answered session reached us over a link of its own.
                direction == Direction::Answer,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Finishes session `id`, if it's still running.
    pub fn session_ended(&self, id: i64, end: &SessionEnd) -> Result<()> {
        if !matches!(end.outcome, Outcome::Ok | Outcome::Failed) {
            return Err(StoreError::Invalid(format!(
                "a session ends ok or failed, not {}",
                end.outcome.as_str()
            )));
        }
        let c = &end.counts;
        self.conn.execute(
            "UPDATE forward_sessions SET ended_at = ?2, duration_ms = ?3, outcome = ?4, \
             connected = (connected OR ?5), via = COALESCE(?6, via), error = ?7, sent = ?8, \
             received = ?9, declined_by_partner = ?10, declined_by_us = ?11, held = ?12 \
             WHERE id = ?1 AND outcome = 'running'",
            params![
                id,
                end.ended_at,
                end.duration_ms,
                end.outcome.as_str(),
                end.connected,
                end.via,
                end.error,
                c.sent,
                c.received,
                c.declined_by_partner,
                c.declined_by_us,
                c.held,
            ],
        )?;
        Ok(())
    }

    /// Marks every session still running as interrupted: at startup, those
    /// were cut off when the daemon last stopped. How many.
    pub fn interrupt_sessions(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE forward_sessions SET outcome = 'interrupted' WHERE outcome = 'running'",
            [],
        )?)
    }

    /// Removes sessions that began before `cutoff` and have ended. How many.
    pub fn prune_sessions(&self, cutoff: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM forward_sessions WHERE started_at < ?1 AND outcome <> 'running'",
            params![cutoff],
        )?)
    }

    /// Sessions matching `filter`, newest first, `limit` of them from
    /// `offset`; and how many match in all.
    pub fn sessions(
        &self,
        filter: &SessionFilter,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<SessionRecord>, i64)> {
        let partner = filter.partner.as_deref().map(str::to_ascii_uppercase);
        let direction = filter.direction.map(Direction::as_str);
        let outcome = filter.outcome.map(Outcome::as_str);
        let wanted = "(?1 IS NULL OR partner = ?1) AND (?2 IS NULL OR direction = ?2) \
                      AND (?3 IS NULL OR outcome = ?3) AND (?4 IS NULL OR started_at >= ?4)";
        let total: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM forward_sessions WHERE {wanted}"),
            params![partner, direction, outcome, filter.since],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM forward_sessions WHERE {wanted} \
             ORDER BY started_at DESC, id DESC LIMIT ?5 OFFSET ?6"
        ))?;
        let rows = stmt
            .query_map(params![partner, direction, outcome, filter.since, limit, offset], record)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((rows.into_iter().map(finish).collect::<Result<_>>()?, total))
    }

    /// One session, by id.
    pub fn session(&self, id: i64) -> Result<Option<SessionRecord>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM forward_sessions WHERE id = ?1"),
                params![id],
                record,
            )
            .optional()?
            .map(finish)
            .transpose()
    }

    /// When the latest session with `partner` began, either way, however it
    /// went or is going (`None` if there's none): when it last had a turn.
    pub fn last_session_started(&self, partner: &str) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(started_at) FROM forward_sessions WHERE partner = ?1",
            params![partner.to_ascii_uppercase()],
            |r| r.get(0),
        )?)
    }

    /// Each partner's sessions summed up: the latest, the latest that ended
    /// well, the latest contact, and the failures since. Sessions go in the
    /// order they ended (one not ended, at its start), then by id, since a
    /// second is as fine as the times are kept.
    pub fn partner_histories(&self) -> Result<Vec<PartnerHistory>> {
        let partners = self
            .conn
            .prepare("SELECT DISTINCT partner FROM forward_sessions ORDER BY partner")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut latest = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM forward_sessions WHERE partner = ?1 \
             ORDER BY COALESCE(ended_at, started_at) DESC, id DESC LIMIT 1"
        ))?;
        let mut latest_ok = self.conn.prepare(
            "SELECT COALESCE(ended_at, started_at) AS t, id FROM forward_sessions \
             WHERE partner = ?1 AND outcome = 'ok' ORDER BY t DESC, id DESC LIMIT 1",
        )?;
        let mut since = self.conn.prepare(
            "SELECT \
               (SELECT MAX(started_at) FROM forward_sessions \
                WHERE partner = ?1 AND connected), \
               (SELECT COUNT(*) FROM forward_sessions WHERE partner = ?1 \
                AND outcome = 'failed' AND (COALESCE(ended_at, started_at), id) > (?2, ?3))",
        )?;
        let mut out = Vec::with_capacity(partners.len());
        for partner in partners {
            let last = finish(latest.query_row(params![partner], record)?)?;
            let ok: Option<(i64, i64)> =
                latest_ok.query_row(params![partner], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            let (ok_at, ok_id) = ok.unwrap_or((i64::MIN, i64::MIN));
            let (last_contact, failures_in_a_row) =
                since.query_row(params![partner, ok_at, ok_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            out.push(PartnerHistory {
                partner,
                last,
                last_ok: ok.map(|(t, _)| t),
                last_contact,
                failures_in_a_row,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(outcome: Outcome, at: i64, sent: i64) -> SessionEnd {
        SessionEnd {
            ended_at: at,
            duration_ms: 1500,
            outcome,
            connected: true,
            via: None,
            error: (outcome == Outcome::Failed).then(|| "connection reset".into()),
            counts: SessionCounts { sent, received: 2, ..Default::default() },
        }
    }

    #[test]
    fn a_session_is_begun_then_finished_once() {
        let s = Store::open_in_memory().unwrap();
        let id = s.session_started("q2xyz", Direction::Call, "", false, 100).unwrap();
        let rec = s.session(id).unwrap().unwrap();
        assert_eq!(
            (rec.partner.as_str(), rec.outcome, rec.connected),
            ("Q2XYZ", Outcome::Running, false)
        );
        let mut e = end(Outcome::Ok, 160, 3);
        e.via = Some("telnet q2xyz.example.org:23".into());
        s.session_ended(id, &e).unwrap();
        let rec = s.session(id).unwrap().unwrap();
        assert_eq!(rec.outcome, Outcome::Ok);
        assert_eq!((rec.ended_at, rec.duration_ms), (Some(160), Some(1500)));
        assert_eq!(rec.via, "telnet q2xyz.example.org:23");
        assert!(rec.connected);
        assert_eq!(rec.counts, SessionCounts { sent: 3, received: 2, ..Default::default() });
        // A second end changes nothing: the first is what happened.
        s.session_ended(id, &end(Outcome::Failed, 200, 9)).unwrap();
        assert_eq!(s.session(id).unwrap().unwrap(), rec);
        assert!(s.session_ended(id, &end(Outcome::Running, 1, 0)).is_err());
    }

    #[test]
    fn an_answer_is_connected_and_keeps_its_service() {
        let s = Store::open_in_memory().unwrap();
        let id = s.session_started("Q2XYZ", Direction::Answer, "netrom", true, 100).unwrap();
        let mut e = end(Outcome::Ok, 110, 0);
        e.connected = false;
        s.session_ended(id, &e).unwrap();
        let rec = s.session(id).unwrap().unwrap();
        assert_eq!((rec.direction, rec.via.as_str()), (Direction::Answer, "netrom"));
        assert!(rec.connected && rec.receive_only);
    }

    #[test]
    fn interrupted_and_pruned() {
        let s = Store::open_in_memory().unwrap();
        let old = s.session_started("Q2XYZ", Direction::Call, "", false, 100).unwrap();
        s.session_ended(old, &end(Outcome::Ok, 101, 0)).unwrap();
        let cut = s.session_started("Q2XYZ", Direction::Call, "", false, 102).unwrap();
        let new = s.session_started("Q3DEF", Direction::Call, "", false, 500).unwrap();
        s.session_ended(new, &end(Outcome::Ok, 501, 0)).unwrap();
        assert_eq!(s.interrupt_sessions().unwrap(), 1);
        assert_eq!(s.session(cut).unwrap().unwrap().outcome, Outcome::Interrupted);
        // Too late to finish now.
        s.session_ended(cut, &end(Outcome::Ok, 103, 5)).unwrap();
        assert_eq!(s.session(cut).unwrap().unwrap().counts, SessionCounts::default());
        let running = s.session_started("Q2XYZ", Direction::Call, "", false, 50).unwrap();
        assert_eq!(s.prune_sessions(200).unwrap(), 2, "the old ones that ended");
        assert!(s.session(old).unwrap().is_none() && s.session(cut).unwrap().is_none());
        assert!(s.session(running).unwrap().is_some(), "a running one stays");
        assert!(s.session(new).unwrap().is_some());
    }

    #[test]
    fn listed_newest_first_filtered_and_paged() {
        let s = Store::open_in_memory().unwrap();
        for (i, (p, d)) in [
            ("Q2XYZ", Direction::Call),
            ("Q3DEF", Direction::Answer),
            ("Q2XYZ", Direction::Answer),
            ("Q2XYZ", Direction::Call),
        ]
        .into_iter()
        .enumerate()
        {
            let id = s.session_started(p, d, "", false, 100 + i as i64).unwrap();
            let outcome = if i == 3 { Outcome::Failed } else { Outcome::Ok };
            s.session_ended(id, &end(outcome, 200 + i as i64, i as i64)).unwrap();
        }
        let all = SessionFilter::default();
        let (page, total) = s.sessions(&all, 0, 2).unwrap();
        assert_eq!(total, 4);
        assert_eq!(page.iter().map(|r| r.started_at).collect::<Vec<_>>(), [103, 102]);
        let (page, _) = s.sessions(&all, 2, 2).unwrap();
        assert_eq!(page.iter().map(|r| r.started_at).collect::<Vec<_>>(), [101, 100]);
        let mine = SessionFilter { partner: Some("q2xyz".into()), ..Default::default() };
        assert_eq!(s.sessions(&mine, 0, 10).unwrap().1, 3);
        let calls = SessionFilter { direction: Some(Direction::Call), ..mine.clone() };
        assert_eq!(s.sessions(&calls, 0, 10).unwrap().1, 2);
        let failed = SessionFilter { outcome: Some(Outcome::Failed), ..Default::default() };
        let (f, n) = s.sessions(&failed, 0, 10).unwrap();
        assert_eq!((n, f[0].error.as_deref()), (1, Some("connection reset")));
        let since = SessionFilter { since: Some(102), ..Default::default() };
        assert_eq!(s.sessions(&since, 0, 10).unwrap().1, 2);
    }

    #[test]
    fn partner_histories_count_failures_since_the_last_success() {
        let s = Store::open_in_memory().unwrap();
        let session = |p: &str, at: i64, outcome: Option<Outcome>, connected: bool| {
            let id = s.session_started(p, Direction::Call, "", false, at).unwrap();
            if let Some(o) = outcome {
                let mut e = end(o, at + 5, 0);
                e.connected = connected;
                s.session_ended(id, &e).unwrap();
            }
            id
        };
        session("Q2XYZ", 50, Some(Outcome::Ok), true);
        session("Q2XYZ", 100, Some(Outcome::Failed), false);
        session("Q2XYZ", 200, Some(Outcome::Ok), true);
        session("Q2XYZ", 300, Some(Outcome::Failed), true);
        session("Q2XYZ", 400, None, false);
        s.interrupt_sessions().unwrap();
        session("Q2XYZ", 500, Some(Outcome::Failed), false);
        let latest = session("Q2XYZ", 600, None, false);
        session("Q3DEF", 100, Some(Outcome::Failed), false);
        let h = s.partner_histories().unwrap();
        assert_eq!(h.iter().map(|h| h.partner.as_str()).collect::<Vec<_>>(), ["Q2XYZ", "Q3DEF"]);
        assert_eq!(h[0].last.id, latest);
        assert_eq!(h[0].last.outcome, Outcome::Running);
        assert_eq!(h[0].last_ok, Some(205));
        assert_eq!(h[0].last_contact, Some(300), "the failed session at 300 did reach it");
        assert_eq!(h[0].failures_in_a_row, 2, "300 and 500, since 200; 400 was interrupted");
        assert_eq!((h[1].last_ok, h[1].last_contact, h[1].failures_in_a_row), (None, None, 1));
    }

    /// The partner calls in while being called: its call, answered
    /// receive-only, begins after ours and ends before it. Ours ended last,
    /// so ours is the latest, whichever way each went; in the same second,
    /// the one begun later.
    #[test]
    fn crossed_sessions_are_summed_up_by_when_they_ended() {
        let crossed = |ours: Outcome, theirs: Outcome, theirs_ended: i64| {
            let s = Store::open_in_memory().unwrap();
            let call = s.session_started("Q2XYZ", Direction::Call, "", false, 100).unwrap();
            let answer =
                s.session_started("Q2XYZ", Direction::Answer, "netrom", true, 110).unwrap();
            s.session_ended(answer, &end(theirs, theirs_ended, 0)).unwrap();
            s.session_ended(call, &end(ours, 130, 0)).unwrap();
            let h = s.partner_histories().unwrap().pop().unwrap();
            let last = if h.last.id == call { "call" } else { "answer" };
            (last, h.last.outcome, h.last_ok, h.failures_in_a_row)
        };
        let (ok, failed) = (Outcome::Ok, Outcome::Failed);
        assert_eq!(crossed(ok, failed, 120), ("call", ok, Some(130), 0));
        assert_eq!(crossed(failed, ok, 120), ("call", failed, Some(120), 1));
        assert_eq!(crossed(failed, ok, 130), ("answer", ok, Some(130), 0));
        assert_eq!(crossed(ok, ok, 120).2, Some(130), "the success that ended last");
    }

    /// The latest start, either way and however it went, still running
    /// or not, each partner apart.
    #[test]
    fn a_partners_last_session_is_the_one_that_began_last() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.last_session_started("Q2XYZ").unwrap(), None, "none yet");
        let call = s.session_started("Q2XYZ", Direction::Call, "", false, 100).unwrap();
        s.session_ended(call, &end(Outcome::Failed, 110, 0)).unwrap();
        assert_eq!(s.last_session_started("q2xyz").unwrap(), Some(100), "a failed call counts");
        let answer = s.session_started("Q2XYZ", Direction::Answer, "telnet", false, 200).unwrap();
        assert_eq!(s.last_session_started("Q2XYZ").unwrap(), Some(200), "running, answered");
        // Begun before the answer, ended after it: the answer began last.
        let long = s.session_started("Q2XYZ", Direction::Call, "", false, 150).unwrap();
        s.session_ended(long, &end(Outcome::Ok, 300, 1)).unwrap();
        s.session_ended(answer, &end(Outcome::Ok, 250, 0)).unwrap();
        assert_eq!(s.last_session_started("Q2XYZ").unwrap(), Some(200));
        s.session_started("Q3DEF", Direction::Call, "", false, 900).unwrap();
        assert_eq!(s.last_session_started("Q2XYZ").unwrap(), Some(200), "another's isn't");
    }
}
