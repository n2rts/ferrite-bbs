//! What waited, what was held, and who was connected, over time, from the
//! samples the daemon takes every few minutes: each bucket's most at any
//! one sample, since what waits comes and goes between them (a mean over a
//! day would flatten a queue that filled and drained to nothing). A bucket
//! nothing was sampled in is a gap, never a zero. And the warnings and
//! errors logged, which the daemon counts between its samplings: each
//! bucket's sum.

use std::collections::BTreeMap;

use ferrite_store::Sample;

use crate::charts::{Series, Slot};
use crate::traffic::slot_of;

/// The metric every sample of the queues has: `held` is recorded in the
/// same job as each `queued:` one, zero or not, so its times are the times
/// the queues were read. A queue is recorded only while something waits in
/// it, so one without a reading then had nothing.
pub(crate) const TICK: &str = "held";

/// A chart of samples' note: how often they're taken, then `what` each
/// point is (`per hour, UTC`).
pub(crate) fn note(what: &str) -> String {
    format!("sampled every {}, {what}", every(ferrite_store::SAMPLE_EVERY.as_secs()))
}

/// An interval of `secs`, in words: `5 minutes`, `minute`, `90 seconds`.
fn every(secs: u64) -> String {
    match (secs / 60, secs % 60) {
        (1, 0) => "minute".into(),
        (m, 0) => format!("{m} minutes"),
        _ => format!("{secs} seconds"),
    }
}

/// Bucket `t` falls in, of `n` from `start`, if any.
fn index(t: i64, start: i64, step: i64, n: usize) -> Option<usize> {
    let i = (t - start).div_euclid(step);
    (0..n as i64).contains(&i).then_some(i as usize)
}

/// Each bucket's most at one sample time of what `samples` add up to
/// then (a group of queues is their sum at each time); zero in a bucket
/// sampled (`ticks`) with none of its own, none in one not sampled.
pub(crate) fn peak<'a>(
    ticks: &[i64],
    samples: impl IntoIterator<Item = &'a Sample>,
    start: i64,
    step: i64,
    n: usize,
) -> Vec<Option<i64>> {
    let mut at: BTreeMap<i64, i64> = BTreeMap::new();
    for s in samples {
        *at.entry(s.at).or_default() += s.value;
    }
    let mut out = vec![None; n];
    for t in ticks {
        if let Some(i) = index(*t, start, step, n) {
            out[i].get_or_insert(0);
        }
    }
    for (t, v) in at {
        if let Some(Some(most)) = index(t, start, step, n).map(|i| &mut out[i]) {
            *most = (*most).max(v);
        }
    }
    out
}

/// How many `samples` counted in each bucket (what was counted between
/// samplings, such as the warnings logged): their sum; none in a bucket
/// with no sample, when nothing was counting.
pub(crate) fn summed<'a>(
    samples: impl IntoIterator<Item = &'a Sample>,
    start: i64,
    step: i64,
    n: usize,
) -> Vec<Option<i64>> {
    let mut out = vec![None; n];
    for s in samples {
        if let Some(i) = index(s.at, start, step, n) {
            *out[i].get_or_insert(0) += s.value;
        }
    }
    out
}

/// What waited for each partner, from the `queued:` samples: in
/// `partners`' order, the ninth on folded into "Other" with any queue no
/// partner has (email's apart); only those that had anything waiting.
pub(crate) fn waiting(
    partners: &[String],
    queued: &[Sample],
    ticks: &[i64],
    start: i64,
    step: i64,
    n: usize,
) -> Vec<(String, Slot, Vec<Option<i64>>)> {
    let queue = |s: &Sample| s.metric.strip_prefix("queued:").map(str::to_string);
    let bbs: Vec<&Sample> = queued
        .iter()
        .filter(|s| queue(s).is_some_and(|q| !q.eq_ignore_ascii_case(ferrite_routing::SMTP_QUEUE)))
        .collect();
    let mut out = Vec::new();
    for p in partners {
        let Slot::S(_) = slot_of(partners, p) else { continue };
        let own =
            bbs.iter().copied().filter(|s| queue(s).is_some_and(|q| q.eq_ignore_ascii_case(p)));
        out.push((p.to_ascii_uppercase(), slot_of(partners, p), peak(ticks, own, start, step, n)));
    }
    let others = bbs
        .iter()
        .copied()
        .filter(|s| queue(s).is_some_and(|q| slot_of(partners, &q) == Slot::Other));
    out.push(("Other".into(), Slot::Other, peak(ticks, others, start, step, n)));
    out.retain(|(_, _, values)| values.iter().any(|v| v.is_some_and(|v| v > 0)));
    out
}

/// Readings ready for [`crate::charts::readings`]: from the first bucket
/// anything was sampled in (before it there's nothing to say, not nothing
/// waiting), each series with the buckets it was sampled in.
pub(crate) struct Readings {
    pub series: Vec<Series>,
    pub seen: Vec<Vec<bool>>,
    /// The first bucket drawn.
    pub start: i64,
    /// Whether anything was sampled in the range at all.
    pub sampled: bool,
}

pub(crate) fn readings(
    named: Vec<(String, Slot, Vec<Option<i64>>)>,
    ticks: &[i64],
    start: i64,
    step: i64,
    n: usize,
) -> Readings {
    let first = ticks.iter().copied().filter(|t| *t >= start).min();
    let skip = first.map_or(n, |t| ((t - start) / step).clamp(0, n as i64) as usize);
    let (series, seen) = named
        .into_iter()
        .map(|(name, slot, r)| {
            let r = &r[skip.min(r.len())..];
            let values = r.iter().map(|v| v.unwrap_or(0)).collect();
            (Series { name, slot, values }, r.iter().map(Option::is_some).collect())
        })
        .unzip();
    Readings { series, seen, start: start + skip as i64 * step, sampled: first.is_some() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(metric: &str, at: i64, value: i64) -> Sample {
        Sample { metric: metric.into(), at, value }
    }

    /// The most at one time in each bucket; an empty queue sampled is a
    /// zero, a bucket not sampled is none; a group is summed at each time
    /// before its most is taken.
    #[test]
    fn a_bucket_has_the_most_at_one_sample_time() {
        let ticks = [0, 300, 600, 3600, 3900];
        let s = [sample("queued:Q2XYZ", 0, 2), sample("queued:Q2XYZ", 300, 5)];
        assert_eq!(peak(&ticks, &s, 0, 3600, 3), [Some(5), Some(0), None]);
        let group = [sample("a", 0, 2), sample("b", 0, 2), sample("a", 300, 3)];
        assert_eq!(peak(&ticks, &group, 0, 3600, 1), [Some(4)], "2 + 2 at once, not 3");
        // A reading at a time not sampled (it can't be) doesn't make one.
        assert_eq!(peak(&[], &s, 0, 3600, 1), [None]);
    }

    /// Partners in their order, the ninth on and queues no partner has in
    /// "Other", email apart, and only those that had anything waiting.
    #[test]
    fn what_waited_is_by_partner() {
        let partners: Vec<String> = (1..=9).map(|i| format!("Q{i}ABC")).collect();
        let ticks = [0, 300];
        let queued = [
            sample("queued:Q2ABC", 0, 3),
            sample("queued:q1abc", 300, 1),
            sample("queued:Q9ABC", 0, 2),
            sample("queued:Q5XYZ", 0, 4),
            sample(&format!("queued:{}", ferrite_routing::SMTP_QUEUE), 0, 7),
        ];
        let got = waiting(&partners, &queued, &ticks, 0, 3600, 1);
        let got: Vec<(&str, Slot, Option<i64>)> =
            got.iter().map(|(n, s, v)| (n.as_str(), *s, v[0])).collect();
        assert_eq!(
            got,
            [
                ("Q1ABC", Slot::S(1), Some(1)),
                ("Q2ABC", Slot::S(2), Some(3)),
                ("Other", Slot::Other, Some(6)),
            ]
        );
        assert!(waiting(&partners, &[], &ticks, 0, 3600, 1).is_empty(), "nothing waited");
    }

    /// What was counted is summed in each bucket; one with nothing
    /// counted is none, not a zero.
    #[test]
    fn counts_are_summed_in_each_bucket() {
        let s = [sample("warnings", 0, 2), sample("warnings", 300, 3), sample("warnings", 3600, 0)];
        assert_eq!(summed(&s, 0, 3600, 3), [Some(5), Some(0), None]);
    }

    /// Drawn from the first bucket sampled; none sampled, nothing drawn.
    #[test]
    fn readings_start_at_the_first_sample() {
        let named = vec![("Held".to_string(), Slot::S(1), vec![None, Some(0), Some(2)])];
        let r = readings(named.clone(), &[4000, 8000], 0, 3600, 3);
        assert_eq!((r.start, r.sampled), (3600, true));
        assert_eq!(r.series[0].values, [0, 2]);
        assert_eq!(r.seen, [vec![true, true]]);
        let r = readings(named, &[], 0, 3600, 3);
        assert!(!r.sampled && r.series[0].values.is_empty());
    }

    /// The note says how often, in minutes when it's whole ones.
    #[test]
    fn the_interval_is_said_in_words() {
        assert_eq!(note("per hour, UTC"), "sampled every 5 minutes, per hour, UTC");
        let said: Vec<String> = [60, 300, 90, 30].into_iter().map(every).collect();
        assert_eq!(said, ["minute", "5 minutes", "90 seconds", "30 seconds"]);
    }
}
