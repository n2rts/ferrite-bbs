//! Numbers sampled every few minutes, for the station's charts over time:
//! what waits for each partner, what's held, who's connected, nodes known,
//! each radio link up or down and the frames through its port, all as
//! they were then; and the warnings and errors logged in each five
//! minutes, counted by when they were logged. A metric is a name
//! (`queued:Q2XYZ`, `up:AXIP-1`), a time, and a value, and is always
//! observed or always counted.

use std::time::Duration;

use rusqlite::params;

use crate::{Result, Store};

/// How often the daemon samples (its `sampler`), and so the finest the
/// samples go: the web's charts of them say so.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(300);

/// One sampled value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub metric: String,
    pub at: i64,
    pub value: i64,
}

impl Store {
    /// Records `values` as sampled at `at`; a metric already sampled then
    /// keeps the newer value, and the others their own.
    pub fn record_samples(&mut self, at: i64, values: &[(String, i64)]) -> Result<()> {
        self.transaction(|tx| upsert(tx, at, values))
    }

    /// Records one sampling at `at`: `observed`, what was so then, in place
    /// of whatever was observed at that time, and `counted`, how many of
    /// each thing happened at each time (when it happened, which needn't
    /// be `at`), added to what was counted then. A restart within the
    /// sampler's interval samples the same time again. One time is one
    /// observation, so a metric observed then but not in `observed` (a
    /// queue that emptied) had none: a queue the earlier observation saw
    /// would otherwise be added to queues the later one saw, as if both had
    /// waited at once. But what both runs counted did all happen, so a
    /// metric named in `counted` is never cleared.
    pub fn replace_samples(
        &mut self,
        at: i64,
        observed: &[(String, i64)],
        counted: &[Sample],
    ) -> Result<()> {
        self.transaction(|tx| {
            let earlier: Vec<String> = tx
                .tx
                .prepare("SELECT metric FROM stat_samples WHERE at = ?1")?
                .query_map(params![at], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for metric in earlier.iter().filter(|m| !counted.iter().any(|c| c.metric == **m)) {
                tx.tx.execute(
                    "DELETE FROM stat_samples WHERE metric = ?1 AND at = ?2",
                    params![metric, at],
                )?;
            }
            upsert(tx, at, observed)?;
            add(tx, counted)
        })
    }

    /// Adds `counted` to what was counted at each time, and leaves what
    /// was observed: what the sampler has left to record, as it stops.
    pub fn add_counts(&mut self, counted: &[Sample]) -> Result<()> {
        self.transaction(|tx| add(tx, counted))
    }

    /// Samples since `since` of every metric whose name starts with
    /// `prefix`, by metric and then time.
    pub fn samples(&self, prefix: &str, since: i64) -> Result<Vec<Sample>> {
        let mut stmt = self.conn.prepare(
            "SELECT metric, at, value FROM stat_samples \
             WHERE metric >= ?1 AND metric < ?1 || x'7f' AND at >= ?2 ORDER BY metric, at",
        )?;
        let rows = stmt.query_map(params![prefix, since], |r| {
            Ok(Sample { metric: r.get(0)?, at: r.get(1)?, value: r.get(2)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Removes samples older than `cutoff`. How many.
    pub fn prune_samples(&self, cutoff: i64) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM stat_samples WHERE at < ?1", params![cutoff])?)
    }
}

/// Writes `values` at `at`, each in place of a value already there.
fn upsert(tx: &crate::Tx<'_>, at: i64, values: &[(String, i64)]) -> Result<()> {
    for (metric, value) in values {
        tx.tx.execute(
            "INSERT INTO stat_samples (metric, at, value) VALUES (?1, ?2, ?3) \
             ON CONFLICT (metric, at) DO UPDATE SET value = excluded.value",
            params![metric, at, value],
        )?;
    }
    Ok(())
}

/// Adds each of `counted` to a value already at its time.
fn add(tx: &crate::Tx<'_>, counted: &[Sample]) -> Result<()> {
    for c in counted {
        tx.tx.execute(
            "INSERT INTO stat_samples (metric, at, value) VALUES (?1, ?2, ?3) \
             ON CONFLICT (metric, at) DO UPDATE SET value = value + excluded.value",
            params![c.metric, c.at, c.value],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_by_prefix_and_time_then_pruned() {
        let mut s = Store::open_in_memory().unwrap();
        let v = |pairs: &[(&str, i64)]| {
            pairs.iter().map(|(m, v)| (m.to_string(), *v)).collect::<Vec<_>>()
        };
        s.record_samples(100, &v(&[("queued:Q2XYZ", 3), ("queued:Q3DEF", 0), ("held", 2)]))
            .unwrap();
        s.record_samples(400, &v(&[("queued:Q2XYZ", 5), ("held", 1)])).unwrap();
        s.record_samples(400, &v(&[("queued:Q2XYZ", 6)])).unwrap();
        let q = s.samples("queued:", 0).unwrap();
        assert_eq!(
            q.iter().map(|x| (x.metric.as_str(), x.at, x.value)).collect::<Vec<_>>(),
            [("queued:Q2XYZ", 100, 3), ("queued:Q2XYZ", 400, 6), ("queued:Q3DEF", 100, 0)]
        );
        assert_eq!(s.samples("queued:Q2XYZ", 200).unwrap().len(), 1, "since");
        assert_eq!(s.samples("held", 0).unwrap().len(), 2);
        assert!(s.samples("queue:", 0).unwrap().is_empty(), "a prefix, not a pattern");
        assert_eq!(s.prune_samples(300).unwrap(), 3);
        assert_eq!(s.samples("", 0).unwrap().len(), 2);
    }

    /// A time sampled again is the later observation alone, whatever the
    /// earlier one had; other times keep theirs.
    #[test]
    fn a_time_sampled_again_is_replaced_whole() {
        let mut s = Store::open_in_memory().unwrap();
        let v = |pairs: &[(&str, i64)]| {
            pairs.iter().map(|(m, v)| (m.to_string(), *v)).collect::<Vec<_>>()
        };
        let before = v(&[("queued:Q2XYZ", 4), ("up:AXIP-9", 1), ("held", 1)]);
        s.replace_samples(100, &before, &[]).unwrap();
        s.replace_samples(400, &before, &[]).unwrap();
        s.replace_samples(700, &before, &[]).unwrap();
        s.replace_samples(400, &v(&[("queued:Q3DEF", 5), ("held", 0)]), &[]).unwrap();
        let all = s.samples("", 0).unwrap();
        let at = |t: i64| {
            let mut m: Vec<_> =
                all.iter().filter(|x| x.at == t).map(|x| (x.metric.as_str(), x.value)).collect();
            m.sort();
            m
        };
        assert_eq!(at(400), [("held", 0), ("queued:Q3DEF", 5)]);
        for t in [100, 700] {
            assert_eq!(at(t), [("held", 1), ("queued:Q2XYZ", 4), ("up:AXIP-9", 1)], "at {t}");
        }
    }

    /// What's counted is added to what was counted at its own time, a time
    /// sampled again or not, while what was observed at a time sampled
    /// again is replaced; counts added as the sampler stops leave what was
    /// observed as it was.
    #[test]
    fn counts_at_a_time_sampled_again_add_up() {
        let mut s = Store::open_in_memory().unwrap();
        let v = |pairs: &[(&str, i64)]| {
            pairs.iter().map(|(m, v)| (m.to_string(), *v)).collect::<Vec<_>>()
        };
        let c = |pairs: &[(&str, i64, i64)]| {
            pairs
                .iter()
                .map(|(m, at, v)| Sample { metric: m.to_string(), at: *at, value: *v })
                .collect::<Vec<_>>()
        };
        s.replace_samples(400, &v(&[("held", 1)]), &c(&[("warnings", 400, 3), ("errors", 400, 1)]))
            .unwrap();
        s.replace_samples(400, &v(&[("held", 0)]), &c(&[("warnings", 400, 2), ("errors", 400, 0)]))
            .unwrap();
        s.add_counts(&c(&[("warnings", 400, 1), ("errors", 700, 4)])).unwrap();
        let all: Vec<_> =
            s.samples("", 0).unwrap().into_iter().map(|x| (x.metric, x.at, x.value)).collect();
        let all: Vec<_> = all.iter().map(|(m, t, v)| (m.as_str(), *t, *v)).collect();
        assert_eq!(
            all,
            [("errors", 400, 1), ("errors", 700, 4), ("held", 400, 0), ("warnings", 400, 6)]
        );
    }
}
