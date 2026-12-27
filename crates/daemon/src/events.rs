//! Warnings and errors, counted by event, for `status` and `check events`:
//! a monitor reads what went wrong recently without reading the journal.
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

static COUNTS: Mutex<BTreeMap<String, Count>> = Mutex::new(BTreeMap::new());

/// Past this many names, the rest are counted under `other` (names are
/// constants, so this is only a backstop).
const MAX_NAMES: usize = 512;

/// Every event counted so far, by name.
pub fn snapshot() -> Vec<(String, Count)> {
    COUNTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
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
    let mut counts = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let key = if counts.contains_key(name) || counts.len() < MAX_NAMES { name } else { "other" };
    let c = counts.entry(key.to_string()).or_insert(Count { level, count: 0, last_at: at });
    c.count += 1;
    c.last_at = at;
    // An event logged at both levels is shown at the worse.
    if level < c.level {
        c.level = level;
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
}
