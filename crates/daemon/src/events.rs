//! Warnings and errors, counted by event, for `status` and `check events`:
//! a monitor reads what went wrong recently without reading the journal;
//! and by when they were logged, in the sampler's five-minute slots, until
//! it has recorded them for the web's chart over time.
//! Counted whatever `[log]` lets through to the log itself.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tracing::{Level, Subscriber, field};

/// One event's warnings or errors since the daemon started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    pub level: Level,
    pub count: u64,
    pub last_at: jiff::Timestamp,
}

/// How many warnings and errors were logged. An event logged at both
/// levels is counted at each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub warnings: u64,
    pub errors: u64,
}

/// The warnings and errors logged in each sampling slot (the
/// [`SAMPLE_EVERY`](crate::sampler::SAMPLE_EVERY) from each of its
/// multiples, by when they were logged) that the samples don't have yet.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Unrecorded(BTreeMap<i64, Totals>);

impl Unrecorded {
    /// One logged at `at` (seconds) at `level`.
    pub fn add(&mut self, at: i64, level: Level) {
        let every = crate::sampler::SAMPLE_EVERY.as_secs() as i64;
        let t = self.0.entry(at.div_euclid(every) * every).or_default();
        if level == Level::ERROR {
            t.errors += 1;
        } else {
            t.warnings += 1;
        }
    }

    /// Each slot's, oldest first.
    pub fn slots(&self) -> Vec<(i64, Totals)> {
        self.0.iter().map(|(at, t)| (*at, *t)).collect()
    }

    /// Takes away what the samples have now: `written`, as [`Self::slots`]
    /// gave it. What was logged since stays.
    pub fn recorded(&mut self, written: &[(i64, Totals)]) {
        for (at, w) in written {
            if let Some(t) = self.0.get_mut(at) {
                t.warnings = t.warnings.saturating_sub(w.warnings);
                t.errors = t.errors.saturating_sub(w.errors);
                if *t == Totals::default() {
                    self.0.remove(at);
                }
            }
        }
    }
}

struct Tally {
    by_event: BTreeMap<String, Count>,
    unrecorded: Unrecorded,
}

static TALLY: Mutex<Tally> =
    Mutex::new(Tally { by_event: BTreeMap::new(), unrecorded: Unrecorded(BTreeMap::new()) });

/// Past this many names, the rest are counted under `other` (names are
/// constants, so this is only a backstop).
const MAX_NAMES: usize = 512;

/// Every event counted so far, by name.
pub fn snapshot() -> Vec<(String, Count)> {
    let tally = TALLY.lock().unwrap_or_else(|e| e.into_inner());
    tally.by_event.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The warnings and errors in each slot that the samples don't have yet.
pub fn unrecorded() -> Vec<(i64, Totals)> {
    TALLY.lock().unwrap_or_else(|e| e.into_inner()).unrecorded.slots()
}

/// The samples have `written` now (as [`unrecorded`] gave it).
pub fn recorded(written: &[(i64, Totals)]) {
    TALLY.lock().unwrap_or_else(|e| e.into_inner()).unrecorded.recorded(written);
}

/// Counts each warning and error by its `event` field.
#[derive(Debug)]
pub struct Layer;

impl<S: Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let level = *event.metadata().level();
        if level > Level::WARN {
            return;
        }
        let mut name = EventName(None);
        event.record(&mut name);
        let name = name.0.unwrap_or_else(|| "unnamed".into());
        record(&name, level, jiff::Timestamp::now());
    }
}

fn record(name: &str, level: Level, at: jiff::Timestamp) {
    TALLY.lock().unwrap_or_else(|e| e.into_inner()).add(name, level, at);
}

impl Tally {
    fn add(&mut self, name: &str, level: Level, at: jiff::Timestamp) {
        let counts = &mut self.by_event;
        let key =
            if counts.contains_key(name) || counts.len() < MAX_NAMES { name } else { "other" };
        let c = counts.entry(key.to_string()).or_insert(Count { level, count: 0, last_at: at });
        c.count += 1;
        c.last_at = at;
        // An event logged at both levels is shown at the worse.
        if level < c.level {
            c.level = level;
        }
        self.unrecorded.add(at.as_second(), level);
    }
}

struct EventName(Option<String>);

impl field::Visit for EventName {
    fn record_str(&mut self, f: &field::Field, value: &str) {
        if f.name() == "event" {
            self.0 = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, f: &field::Field, value: &dyn std::fmt::Debug) {
        if f.name() == "event" && self.0.is_none() {
            self.0 = Some(format!("{value:?}").trim_matches('"').to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn warnings_and_errors_are_counted_by_event() {
        let subscriber = tracing_subscriber::registry().with(Layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(event = "events_test.info", "test: not counted");
            tracing::warn!(event = "events_test.warned", "test: warned");
            tracing::warn!(event = "events_test.warned", "test: warned");
            tracing::error!(event = "events_test.failed", error = "x", "test: failed");
        });
        let counts: BTreeMap<String, Count> =
            snapshot().into_iter().filter(|(k, _)| k.starts_with("events_test.")).collect();
        assert_eq!(counts.keys().collect::<Vec<_>>(), ["events_test.failed", "events_test.warned"]);
        assert_eq!(counts["events_test.warned"].count, 2);
        assert_eq!(counts["events_test.warned"].level, Level::WARN);
        assert_eq!(counts["events_test.failed"].level, Level::ERROR);
    }

    /// By the slot each was logged in, at the level it was logged at,
    /// whatever its event is shown at.
    #[test]
    fn warnings_and_errors_are_kept_by_when_and_level() {
        let mut tally = Tally { by_event: BTreeMap::new(), unrecorded: Unrecorded::default() };
        let at = |s: i64| jiff::Timestamp::from_second(s).unwrap();
        for (name, level, t) in [
            ("t.warned", Level::WARN, 1_200),
            ("t.both", Level::WARN, 1_499),
            ("t.both", Level::ERROR, 1_500),
            ("t.both", Level::WARN, 1_799),
            ("t.failed", Level::ERROR, 1_200),
        ] {
            tally.add(name, level, at(t));
        }
        let w = |warnings, errors| Totals { warnings, errors };
        assert_eq!(tally.unrecorded.slots(), [(1_200, w(2, 1)), (1_500, w(1, 1))]);
        assert_eq!(tally.by_event["t.both"].level, Level::ERROR);
    }

    /// What the samples have is taken away, exactly: what was logged
    /// while they were being written stays.
    #[test]
    fn what_was_recorded_is_taken_away() {
        let mut u = Unrecorded::default();
        u.add(1_200, Level::WARN);
        u.add(1_500, Level::ERROR);
        let written = u.slots();
        u.add(1_500, Level::WARN);
        u.add(1_800, Level::WARN);
        u.recorded(&written);
        let t = |warnings, errors| Totals { warnings, errors };
        assert_eq!(u.slots(), [(1_500, t(1, 0)), (1_800, t(1, 0))]);
        u.recorded(&u.slots());
        assert!(u.slots().is_empty());
    }
}
