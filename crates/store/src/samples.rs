//! Numbers sampled every few minutes, for the station's charts over time:
//! what waits for each partner, what's held, who's connected, nodes known,
//! each radio link up or down and the frames through its port. A metric
//! is a name (`queued:Q2XYZ`, `up:AXIP-1`), a time, and a value.

use rusqlite::params;

use crate::{Result, Store};

/// One sampled value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub metric: String,
    pub at: i64,
    pub value: i64,
}

impl Store {
    /// Records `values` as sampled at `at`; a metric already sampled then
    /// keeps the newer value.
    pub fn record_samples(&mut self, at: i64, values: &[(String, i64)]) -> Result<()> {
        self.transaction(|tx| {
            for (metric, value) in values {
                tx.tx.execute(
                    "INSERT INTO stat_samples (metric, at, value) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (metric, at) DO UPDATE SET value = excluded.value",
                    params![metric, at, value],
                )?;
            }
            Ok(())
        })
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
}
