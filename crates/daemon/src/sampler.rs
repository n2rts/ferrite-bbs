//! Numbers sampled every few minutes for the web's charts over time (the
//! store's `samples.rs`): what waits for each partner and for email,
//! what's held, open connections, NET/ROM nodes known, each radio link up
//! or down, and the frames through each port; and how many warnings and
//! errors were logged in each five minutes, by when. Kept
//! [`SAMPLES_DAYS`] days; `history::prune` removes older ones.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ferrite_mailbox::Context;
use ferrite_store::{Sample, StoreHandle};
use tokio::sync::watch;

use crate::events::Totals;
use crate::registry::Registry;

/// How often the numbers are sampled (the store's, so the web's charts
/// can say it).
pub use ferrite_store::SAMPLE_EVERY;

/// How long samples are kept, in days.
pub const SAMPLES_DAYS: i64 = 35;

/// The numbers the daemon itself knows, as metrics: connections, nodes,
/// and each link (up unless taken for down: an idle AXIP link is
/// `disconnected` and well) with its port's frames in and out.
pub fn live_values(registry: &Registry, mailbox: &Context) -> Vec<(String, i64)> {
    let status = registry.status_brief();
    let mut values = vec![
        ("sessions".to_string(), status.sessions.len() as i64),
        ("nodes".to_string(), mailbox.nodes.lock().unwrap_or_else(|e| e.into_inner()).len() as i64),
    ];
    for l in &status.links {
        values.push((format!("up:{}", l.port), i64::from(!l.down)));
        values.push((format!("rx:{}", l.port), i64::try_from(l.frames_in).unwrap_or(i64::MAX)));
        values.push((format!("tx:{}", l.port), i64::try_from(l.frames_out).unwrap_or(i64::MAX)));
    }
    values
}

/// Where the warnings and errors logged come from, by the slot each was
/// logged in: the daemon's own log (`events`), or a test's.
pub(crate) trait Logged {
    /// Each slot's that the samples don't have yet.
    fn unrecorded(&self) -> Vec<(i64, Totals)>;
    /// The samples have `written` now (as `unrecorded` gave it).
    fn recorded(&self, written: &[(i64, Totals)]);
}

/// The daemon's own log.
struct Log;

impl Logged for Log {
    fn unrecorded(&self) -> Vec<(i64, Totals)> {
        crate::events::unrecorded()
    }

    fn recorded(&self, written: &[(i64, Totals)]) {
        crate::events::recorded(written);
    }
}

/// What each slot in `slots` had logged, from `logged` (none where it has
/// none), as the counted metrics at the slot's time.
fn counted(logged: &[(i64, Totals)], slots: &BTreeSet<i64>) -> Vec<Sample> {
    let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let mut at: BTreeMap<i64, Totals> = slots.iter().map(|s| (*s, Totals::default())).collect();
    at.extend(logged.iter().copied());
    at.into_iter()
        .flat_map(|(at, t)| {
            [
                Sample { metric: "warnings".into(), at, value: n(t.warnings) },
                Sample { metric: "errors".into(), at, value: n(t.errors) },
            ]
        })
        .collect()
}

/// Samples every [`SAMPLE_EVERY`] until `stop`, at times on its multiples
/// (so two samples are never moments apart), each time all of it at once:
/// a restart within the interval samples the same time again, and the new
/// observation replaces the old one whole. With each, the warnings and
/// errors logged that the samples don't have yet, at the slot each was
/// logged in, added to what's there (an earlier run's, at a time sampled
/// again); and the slot sampled, zero if nothing was logged in it, so a
/// time nobody counted in has none. Those left as it stops are written
/// too. One that can't be written is said once, and what it had is
/// written with the next.
pub async fn sample(
    store: StoreHandle,
    registry: Arc<Registry>,
    mailbox: Arc<Context>,
    stop: watch::Receiver<bool>,
) {
    sample_counting(store, registry, mailbox, stop, Log).await;
}

async fn sample_counting(
    store: StoreHandle,
    registry: Arc<Registry>,
    mailbox: Arc<Context>,
    mut stop: watch::Receiver<bool>,
    logged: impl Logged,
) {
    let mut tick = tokio::time::interval(SAMPLE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failing = false;
    // The slots sampled whose counts aren't written yet.
    let mut sampled: BTreeSet<i64> = BTreeSet::new();
    loop {
        let stopping = tokio::select! {
            _ = tick.tick() => false,
            _ = stop.wait_for(|s| *s) => true,
        };
        let every = SAMPLE_EVERY.as_secs() as i64;
        let at = jiff::Timestamp::now().as_second().div_euclid(every) * every;
        // What the samples wouldn't keep anyway is let go, so a store that
        // fails for weeks doesn't keep it here instead.
        let kept = at - SAMPLES_DAYS * 86_400;
        let (old, unrecorded): (Vec<_>, Vec<_>) =
            logged.unrecorded().into_iter().partition(|(slot, _)| *slot < kept);
        logged.recorded(&old);
        sampled.retain(|slot| *slot >= kept);
        let written = if stopping {
            if unrecorded.is_empty() && sampled.is_empty() {
                return;
            }
            let counts = counted(&unrecorded, &sampled);
            store.call(move |s| s.add_counts(&counts)).await
        } else {
            sampled.insert(at);
            let counts = counted(&unrecorded, &sampled);
            let values = live_values(&registry, &mailbox);
            store
                .call(move |s| {
                    let mut values = values;
                    for (queue, n, _) in s.forward_waiting()? {
                        values.push((format!("queued:{queue}"), n));
                    }
                    values.push(("held".into(), s.held_summary()?.iter().map(|h| h.1).sum()));
                    s.replace_samples(at, &values, &counts)
                })
                .await
        };
        let error = match written {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        match error {
            None => {
                failing = false;
                logged.recorded(&unrecorded);
                sampled.clear();
            }
            Some(error) if !failing => {
                tracing::warn!(
                    event = "daemon.samples_not_recorded", error = %error,
                    "daemon: the station's numbers not sampled for the charts",
                );
                failing = true;
            }
            Some(_) => {}
        }
        if stopping {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Unrecorded;
    use ferrite_store::{NewMessage, Store};
    use std::time::Duration;
    use tracing::Level;

    /// A test's log, kept as the daemon's is; says each time the sampler
    /// asks for it.
    #[derive(Clone, Default)]
    struct Fake {
        slots: Arc<std::sync::Mutex<Unrecorded>>,
        asked: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    }

    impl Fake {
        fn log(&self, at: i64, level: Level, n: usize) {
            for _ in 0..n {
                self.slots.lock().unwrap().add(at, level);
            }
        }
    }

    impl Logged for Fake {
        fn unrecorded(&self) -> Vec<(i64, Totals)> {
            if let Some(asked) = &self.asked {
                let _ = asked.send(());
            }
            self.slots.lock().unwrap().slots()
        }

        fn recorded(&self, written: &[(i64, Totals)]) {
            self.slots.lock().unwrap().recorded(written);
        }
    }

    /// The first sample is taken at once, at a multiple of the interval:
    /// what waits for each queue, what's held, connections, nodes known,
    /// and each link with its port's frames, in place of all an earlier
    /// run of the daemon observed at that time; and the warnings and errors
    /// logged, at the slot each was logged in, added to what it counted
    /// there, and those left, as the sampler stops.
    #[tokio::test]
    async fn the_numbers_are_sampled() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .transaction(|tx| {
                let m = tx.insert_message(&NewMessage {
                    raw: b"Subject: x\r\n\r\nx\r\n".to_vec(),
                    origin: "test".into(),
                    ..Default::default()
                })?;
                tx.queue_forward(m, "Q2XYZ")
            })
            .unwrap();
        // What a run before a restart sampled at this time (and the next,
        // should the test cross into it): a queue since emptied, a port
        // since gone, and the warnings it logged.
        let every = SAMPLE_EVERY.as_secs() as i64;
        let at = jiff::Timestamp::now().as_second().div_euclid(every) * every;
        let before = [
            ("queued:OLD".into(), 4),
            ("up:GONE".into(), 1),
            ("held".into(), 0),
            ("warnings".into(), 4),
        ];
        for t in [at, at + every] {
            store.record_samples(t, &before).unwrap();
        }
        let handle = StoreHandle::spawn(store);
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(Registry::new("t".into(), &config));
        registry.set_links(vec![crate::registry::LinkInfo {
            port: "AXIP-1".into(),
            neighbor: "Q2XYZ-7".into(),
            frames_in: 7,
            frames_out: 3,
            ..Default::default()
        }]);
        let mailbox = Arc::new(Context::new(
            handle.clone(),
            Arc::new(ferrite_routing::Routes::default()),
            ferrite_routing::Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] },
            None,
            Default::default(),
        ));
        *mailbox.nodes.lock().unwrap() = vec![ferrite_mailbox::NodeInfo {
            alias: "QNODE".into(),
            call: "Q3DEF-2".into(),
            routes: vec![],
        }];
        // Logged in the five minutes before, and not written yet.
        let logged = Fake::default();
        logged.log(at - every + 10, Level::WARN, 2);
        logged.log(at - every + 20, Level::ERROR, 1);
        let (stop_tx, stop) = watch::channel(false);
        let task =
            tokio::spawn(sample_counting(handle.clone(), registry, mailbox, stop, logged.clone()));
        let mut got = Vec::new();
        for _ in 0..200 {
            got = handle.read(|s| s.samples("", 0)).await.unwrap().unwrap();
            if got.iter().any(|s| s.metric == "queued:Q2XYZ") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let value = |m: &str| got.iter().find(|s| s.metric == m).map(|s| s.value);
        assert_eq!(value("queued:Q2XYZ"), Some(1), "{got:?}");
        let stamp = got.iter().find(|s| s.metric == "queued:Q2XYZ").unwrap().at;
        let mut then: Vec<&str> =
            got.iter().filter(|s| s.at == stamp).map(|s| s.metric.as_str()).collect();
        then.sort_unstable();
        assert_eq!(
            then,
            [
                "errors",
                "held",
                "nodes",
                "queued:Q2XYZ",
                "rx:AXIP-1",
                "sessions",
                "tx:AXIP-1",
                "up:AXIP-1",
                "warnings"
            ]
        );
        assert_eq!((value("held"), value("sessions"), value("nodes")), (Some(0), Some(0), Some(1)));
        assert_eq!(
            (value("up:AXIP-1"), value("rx:AXIP-1"), value("tx:AXIP-1")),
            (Some(1), Some(7), Some(3))
        );
        assert!(got.iter().all(|s| s.at % SAMPLE_EVERY.as_secs() as i64 == 0), "{got:?}");
        // At the slot they were logged in, not the sample's; and the
        // sample's slot counted too, though nothing was logged in it, the
        // earlier run's warnings there kept.
        let there = |m: &str, t: i64| got.iter().find(|s| s.metric == m && s.at == t);
        let there = |m: &str, t: i64| there(m, t).map(|s| s.value);
        let before = at - every;
        assert_eq!((there("warnings", before), there("errors", before)), (Some(2), Some(1)));
        assert_eq!((there("warnings", stamp), there("errors", stamp)), (Some(4), Some(0)));
        // More, at the end of the slot before and in this one, then the
        // stop: each at its own slot, added to what's there, nothing twice.
        logged.log(before + 299, Level::WARN, 1);
        logged.log(at + 30, Level::WARN, 2);
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        let got = handle.read(|s| s.samples("", 0)).await.unwrap().unwrap();
        let there = |m: &str, t: i64| got.iter().find(|s| s.metric == m && s.at == t);
        let there = |m: &str, t: i64| there(m, t).map(|s| s.value);
        assert_eq!((there("warnings", before), there("warnings", at)), (Some(3), Some(6)));
        let all = |m: &str| got.iter().filter(|s| s.metric == m).map(|s| s.value).sum::<i64>();
        assert_eq!((all("warnings"), all("errors")), (3 + 6 + 4, 1), "{got:?}");
        assert!(logged.slots.lock().unwrap().slots().is_empty());
    }

    /// Every slot sampled is counted, zero or not, with every slot that
    /// had anything logged.
    #[test]
    fn every_slot_sampled_is_counted_zero_or_not() {
        let t = |warnings, errors| Totals { warnings, errors };
        let got = counted(&[(300, t(2, 0)), (900, t(0, 1))], &BTreeSet::from([0, 300]));
        let got: Vec<_> = got.iter().map(|s| (s.metric.as_str(), s.at, s.value)).collect();
        assert_eq!(
            got,
            [
                ("warnings", 0, 0),
                ("errors", 0, 0),
                ("warnings", 300, 2),
                ("errors", 300, 0),
                ("warnings", 900, 0),
                ("errors", 900, 1)
            ]
        );
    }

    /// A sampling that can't be written (the store is read-only here)
    /// keeps what it had: written with the next, at the slots it was
    /// logged in, and never again. From the review of the uncommitted
    /// change, adapted.
    #[tokio::test(start_paused = true)]
    async fn what_a_failed_sampling_had_is_written_once_with_the_next() {
        // The store is a real thread: keep Tokio from advancing its paused
        // clock by five minutes while it waits for it.
        let guard = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        drop(Store::open(&path).unwrap());
        let handle = StoreHandle::spawn(Store::open_existing(&path).unwrap());
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(Registry::new("t".into(), &config));
        let mailbox = Arc::new(Context::new(
            handle.clone(),
            Arc::new(ferrite_routing::Routes::default()),
            ferrite_routing::Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] },
            None,
            Default::default(),
        ));
        let every = SAMPLE_EVERY.as_secs() as i64;
        let at = jiff::Timestamp::now().as_second().div_euclid(every) * every;
        let (tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let logged = Fake { asked: Some(tx), ..Default::default() };
        logged.log(at, Level::WARN, 2);
        logged.log(at, Level::ERROR, 1);
        let (stop_tx, stop) = watch::channel(false);
        let task =
            tokio::spawn(sample_counting(handle.clone(), registry, mailbox, stop, logged.clone()));
        tokio::time::advance(Duration::from_millis(1)).await;
        // On this one-thread runtime the sampler queues its write before
        // the test goes on; the store is made writable after it fails.
        asked.recv().await.unwrap();
        handle
            .call(move |s| {
                assert!(s.samples("", 0).unwrap().is_empty());
                *s = Store::open(&path).unwrap();
            })
            .await
            .unwrap();
        logged.log(at - every, Level::WARN, 3);
        logged.log(at - every, Level::ERROR, 2);
        for _ in 0..2 {
            tokio::time::advance(SAMPLE_EVERY).await;
            asked.recv().await.unwrap();
            let got = handle.read(|s| s.samples("", 0)).await.unwrap().unwrap();
            let sum = |m: &str| got.iter().filter(|s| s.metric == m).map(|s| s.value).sum::<i64>();
            assert_eq!((sum("warnings"), sum("errors")), (5, 3), "{got:?}");
            let slots: BTreeSet<i64> = got.iter().map(|s| s.at).collect();
            assert!(slots.contains(&(at - every)) && slots.contains(&at), "{got:?}");
        }
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        guard.abort();
        assert!(logged.slots.lock().unwrap().slots().is_empty());
    }
}
