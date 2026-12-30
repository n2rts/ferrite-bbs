//! The station's numbers, made ready to draw: the time ranges a page can
//! show (only these, so a visitor can't ask the store for anything
//! costlier), the series charts are drawn from, each partner's color, and
//! how a partner is doing in a word.

use std::fmt::Write as _;

use ferrite_store::{Buckets, Forwarded, Outcome, PartnerHistory, Received, Source};

use crate::charts::{Series, Slot};
use crate::esc;

/// A span of time a page shows, ending now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Range {
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Range {
    pub(crate) const ALL: [Self; 5] =
        [Self::Day, Self::Week, Self::Month, Self::Quarter, Self::Year];

    /// From a query's `range`; anything else is the default, 30 days.
    pub(crate) fn parse(s: Option<&str>) -> Self {
        Self::ALL.into_iter().find(|r| Some(r.key()) == s).unwrap_or(Self::Month)
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
            Self::Quarter => "90d",
            Self::Year => "1y",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Day => "24 hours",
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::Quarter => "90 days",
            Self::Year => "a year",
        }
    }

    /// Its buckets, and how many.
    pub(crate) fn buckets(self) -> (Buckets, usize) {
        match self {
            Self::Day => (Buckets::HOURS, 24),
            Self::Week => (Buckets::DAYS, 7),
            Self::Month => (Buckets::DAYS, 30),
            Self::Quarter => (Buckets::DAYS, 90),
            Self::Year => (Buckets::WEEKS, 53),
        }
    }

    /// The first bucket's start, for a range ending in `now`'s bucket.
    pub(crate) fn start(self, now: i64) -> i64 {
        let (b, n) = self.buckets();
        b.of(now) - (n as i64 - 1) * b.step
    }

    /// What one bucket is, for a chart's note.
    pub(crate) fn note(self) -> &'static str {
        match self {
            Self::Day => "per hour, UTC",
            Self::Year => "per week, UTC",
            _ => "per day, UTC",
        }
    }
}

/// The row of range links above a page's charts, of those `ranges` this
/// viewer may pick; `path` is the page's own address, its other query
/// already on it (ending in `?` or `&`).
pub(crate) fn range_row(path: &str, current: Range, ranges: &[Range]) -> String {
    let mut out =
        String::from("<nav class=\"toolbar\" aria-label=\"Time range\"><div class=\"actions\">");
    for &r in ranges {
        let here = if r == current {
            " aria-current=\"page\" class=\"button primary\""
        } else {
            " class=\"button\""
        };
        let _ = write!(out, "<a href=\"{}range={}\"{here}>{}</a>", esc(path), r.key(), r.label());
    }
    out.push_str("</div></nav>");
    out
}

/// A partner's color: its place among the configured partners, so it keeps
/// it whatever the others do; past the eighth, or no longer configured,
/// "Other".
pub(crate) fn slot_of(partners: &[String], call: &str) -> Slot {
    partners.iter().position(|p| p.eq_ignore_ascii_case(call)).map_or(Slot::Other, Slot::nth)
}

/// A series of `n` buckets from `start`, filled from `(bucket, value)`.
fn fill(n: usize, start: i64, step: i64, points: impl Iterator<Item = (i64, i64)>) -> Vec<i64> {
    let mut v = vec![0; n];
    for (bucket, value) in points {
        let i = (bucket - start).div_euclid(step);
        if (0..n as i64).contains(&i) {
            v[i as usize] += value;
        }
    }
    v
}

/// A kind of source: its name, its color, and which sources it takes.
type Kind = (&'static str, Slot, fn(&Source) -> bool);

/// Messages received, by where they came from: partners, local users,
/// email, and the rest. Fixed colors, one per kind of source.
pub(crate) fn received_series(rows: &[Received], start: i64, step: i64, n: usize) -> Vec<Series> {
    let kinds: [Kind; 4] = [
        ("From partners", Slot::nth(0), |s| matches!(s, Source::Partner(_))),
        ("Local users", Slot::nth(1), |s| matches!(s, Source::Local)),
        ("Email", Slot::nth(2), |s| matches!(s, Source::Email)),
        ("Other", Slot::Other, |s| matches!(s, Source::Other)),
    ];
    kinds
        .iter()
        .map(|(name, slot, is)| Series {
            name: (*name).into(),
            slot: *slot,
            values: fill(
                n,
                start,
                step,
                rows.iter().filter(|r| is(&r.source)).map(|r| (r.bucket, r.messages)),
            ),
        })
        .filter(|s| s.values.iter().any(|v| *v > 0))
        .collect()
}

/// Messages received, by type: personal, bulletins, NTS traffic.
pub(crate) fn kind_series(rows: &[Received], start: i64, step: i64, n: usize) -> Vec<Series> {
    [("Personal", 'P', 0), ("Bulletins", 'B', 1), ("NTS traffic", 'T', 2)]
        .into_iter()
        .map(|(name, k, slot)| Series {
            name: name.into(),
            slot: Slot::nth(slot),
            values: fill(
                n,
                start,
                step,
                rows.iter().filter(|r| r.kind == Some(k)).map(|r| (r.bucket, r.messages)),
            ),
        })
        .filter(|s| s.values.iter().any(|v| *v > 0))
        .collect()
}

/// What sessions sent, one series per partner, each in its own color.
pub(crate) fn sent_series(
    rows: &[Forwarded],
    partners: &[String],
    start: i64,
    step: i64,
    n: usize,
) -> Vec<Series> {
    let mut calls: Vec<String> =
        rows.iter().filter(|r| r.sent > 0).map(|r| r.partner.clone()).collect();
    calls.sort_by_key(|c| {
        (partners.iter().position(|p| p.eq_ignore_ascii_case(c)).unwrap_or(usize::MAX), c.clone())
    });
    calls.dedup();
    let mut out: Vec<Series> = Vec::new();
    let mut other = vec![0; n];
    for call in calls {
        let values = fill(
            n,
            start,
            step,
            rows.iter().filter(|r| r.partner == call).map(|r| (r.bucket, r.sent)),
        );
        match slot_of(partners, &call) {
            Slot::Other => other.iter_mut().zip(&values).for_each(|(o, v)| *o += v),
            slot => out.push(Series { name: call, slot, values }),
        }
    }
    if other.iter().any(|v| *v > 0) {
        out.push(Series { name: "Other".into(), slot: Slot::Other, values: other });
    }
    out
}

/// One partner's sent and received, per bucket.
pub(crate) fn partner_series(
    rows: &[Forwarded],
    call: &str,
    start: i64,
    step: i64,
    n: usize,
) -> Vec<Series> {
    let mine = || rows.iter().filter(|r| r.partner.eq_ignore_ascii_case(call));
    vec![
        Series {
            name: "Sent".into(),
            slot: Slot::nth(0),
            values: fill(n, start, step, mine().map(|r| (r.bucket, r.sent))),
        },
        Series {
            name: "Received".into(),
            slot: Slot::nth(1),
            values: fill(n, start, step, mine().map(|r| (r.bucket, r.received))),
        },
    ]
}

/// What a partner exchanged per bucket, for a sparkline.
pub(crate) fn exchanged(
    rows: &[Forwarded],
    call: &str,
    start: i64,
    step: i64,
    n: usize,
) -> Vec<i64> {
    fill(
        n,
        start,
        step,
        rows.iter()
            .filter(|r| r.partner.eq_ignore_ascii_case(call))
            .map(|r| (r.bucket, r.sent + r.received)),
    )
}

/// Session starts by weekday (Monday first) and hour, UTC.
pub(crate) fn hour_grid(starts: &[i64]) -> [[i64; 24]; 7] {
    let mut grid = [[0i64; 24]; 7];
    for t in starts {
        // 1970-01-01 was a Thursday: day 3, counting Monday as 0.
        let day = (t.div_euclid(86_400) + 3).rem_euclid(7) as usize;
        let hour = (t.rem_euclid(86_400) / 3600) as usize;
        grid[day][hour] += 1;
    }
    grid
}

/// How a partner is doing: a status shape and a word or two. In session
/// beats the rest; then failures in a row; then the latest session.
pub(crate) fn partner_state(
    h: Option<&PartnerHistory>,
    in_session: bool,
) -> (&'static str, String) {
    if in_session {
        return ("active", "In session".into());
    }
    let Some(h) = h else { return ("idle", "No sessions yet".into()) };
    match (h.failures_in_a_row, h.last.outcome) {
        (n, _) if n >= 3 => ("critical", format!("{n} failed in a row")),
        (n, _) if n > 0 => (
            "warning",
            if n == 1 { "Last session failed".into() } else { format!("{n} failed in a row") },
        ),
        (_, Outcome::Interrupted) => ("idle", "Interrupted by a stop".into()),
        (_, _) if h.last_ok.is_some() => ("good", "OK".into()),
        _ => ("idle", "No contact yet".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_store::{Direction, SessionCounts, SessionRecord};

    #[test]
    fn ranges_are_a_fixed_few() {
        assert_eq!(Range::parse(Some("7d")), Range::Week);
        assert_eq!(Range::parse(Some("1000d")), Range::Month, "anything else is the default");
        assert_eq!(Range::parse(None), Range::Month);
        // The public page's cache has a place for each, by its number.
        for (i, r) in Range::ALL.into_iter().enumerate() {
            assert_eq!(r as usize, i, "{r:?}");
        }
        let now = 1_798_567_020; // Tue 2026-12-29 17:57Z
        assert_eq!(Range::Week.start(now), 1_798_502_400 - 6 * 86_400);
        assert_eq!(Range::Day.start(now), 1_798_563_600 - 23 * 3600);
        assert_eq!(Range::Year.start(now), 1_798_416_000 - 52 * 7 * 86_400, "Mondays");
        let row = range_row("/sysop?", Range::Week, &Range::ALL);
        assert!(row.contains("href=\"/sysop?range=7d\" aria-current=\"page\""), "{row}");
        assert_eq!(row.matches("<a ").count(), 5);
    }

    #[test]
    fn series_fill_their_buckets_and_drop_empty_kinds() {
        let day = 86_400;
        let rows = vec![
            Received {
                bucket: 0,
                source: Source::Partner("Q2XYZ".into()),
                kind: Some('B'),
                messages: 3,
            },
            Received {
                bucket: 0,
                source: Source::Partner("Q3DEF".into()),
                kind: Some('P'),
                messages: 1,
            },
            Received { bucket: day, source: Source::Local, kind: Some('P'), messages: 2 },
            Received { bucket: 9 * day, source: Source::Local, kind: Some('P'), messages: 7 },
        ];
        let s = received_series(&rows, 0, day, 3);
        assert_eq!(s.len(), 2, "no email or other: {s:?}");
        assert_eq!((s[0].name.as_str(), s[0].values.as_slice()), ("From partners", &[4, 0, 0][..]));
        assert_eq!((s[1].name.as_str(), s[1].values.as_slice()), ("Local users", &[0, 2, 0][..]));
        let k = kind_series(&rows, 0, day, 3);
        assert_eq!(
            k.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["Personal", "Bulletins"]
        );
    }

    #[test]
    fn partners_keep_their_colors() {
        let partners = vec!["Q2XYZ".to_string(), "Q3DEF".to_string()];
        assert_eq!(slot_of(&partners, "q3def"), Slot::nth(1));
        assert_eq!(slot_of(&partners, "Q9ZZZ"), Slot::Other);
        let rows = vec![
            Forwarded { bucket: 0, partner: "Q3DEF".into(), sent: 2, received: 1 },
            Forwarded { bucket: 0, partner: "Q9ZZZ".into(), sent: 1, received: 0 },
            Forwarded { bucket: 0, partner: "Q2XYZ".into(), sent: 0, received: 5 },
        ];
        let s = sent_series(&rows, &partners, 0, 86_400, 2);
        // Q2XYZ sent nothing: no series; Q3DEF keeps slot 2; the unknown is Other.
        assert_eq!(
            s.iter().map(|s| (s.name.as_str(), s.slot)).collect::<Vec<_>>(),
            [("Q3DEF", Slot::nth(1)), ("Other", Slot::Other)]
        );
        assert_eq!(exchanged(&rows, "Q2XYZ", 0, 86_400, 2), [5, 0]);
        let p = partner_series(&rows, "q3def", 0, 86_400, 1);
        assert_eq!((p[0].values[0], p[1].values[0]), (2, 1));
    }

    #[test]
    fn the_hour_grid_counts_mondays_first() {
        let tue_1757 = 1_798_567_020;
        let grid = hour_grid(&[tue_1757, tue_1757 + 60, 0]);
        assert_eq!(grid[1][17], 2, "Tuesday 17:00");
        assert_eq!(grid[3][0], 1, "1970-01-01 was a Thursday");
    }

    fn history(failures: i64, outcome: Outcome, ok: bool) -> PartnerHistory {
        PartnerHistory {
            partner: "Q2XYZ".into(),
            last: SessionRecord {
                id: 1,
                partner: "Q2XYZ".into(),
                direction: Direction::Call,
                via: String::new(),
                receive_only: false,
                started_at: 0,
                ended_at: None,
                duration_ms: None,
                outcome,
                connected: true,
                error: None,
                counts: SessionCounts::default(),
            },
            last_ok: ok.then_some(1),
            last_contact: None,
            failures_in_a_row: failures,
        }
    }

    #[test]
    fn a_partners_state_in_a_word() {
        assert_eq!(partner_state(None, true).0, "active");
        assert_eq!(partner_state(None, false).1, "No sessions yet");
        assert_eq!(
            partner_state(Some(&history(0, Outcome::Ok, true)), false),
            ("good", "OK".into())
        );
        assert_eq!(partner_state(Some(&history(1, Outcome::Failed, true)), false).0, "warning");
        assert_eq!(
            partner_state(Some(&history(3, Outcome::Failed, true)), false),
            ("critical", "3 failed in a row".into())
        );
        assert_eq!(partner_state(Some(&history(0, Outcome::Interrupted, true)), false).0, "idle");
        assert_eq!(partner_state(Some(&history(0, Outcome::Ok, false)), false).1, "No contact yet");
    }
}
