//! Numbers sampled every few minutes for the web's charts over time (the
//! store's `samples.rs`): what waits for each partner and for email,
//! what's held, open connections, NET/ROM nodes known, each radio link up
//! or down, and the frames through each port. Kept [`SAMPLES_DAYS`] days;
//! `history::prune` removes older ones.

use std::sync::Arc;

use ferrite_mailbox::Context;
use ferrite_store::StoreHandle;
use tokio::sync::watch;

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

/// Samples every [`SAMPLE_EVERY`] until `stop`, at times on its multiples
/// (so two samples are never moments apart), each time all of it at once:
/// a restart within the interval samples the same time again, and the new
/// observation replaces the old one whole. One that can't be written is
/// said once and tried at the next.
pub async fn sample(
    store: StoreHandle,
    registry: Arc<Registry>,
    mailbox: Arc<Context>,
    mut stop: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(SAMPLE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failing = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        let every = SAMPLE_EVERY.as_secs() as i64;
        let at = jiff::Timestamp::now().as_second().div_euclid(every) * every;
        let values = live_values(&registry, &mailbox);
        let written = store
            .call(move |s| {
                let mut values = values;
                for (queue, n, _) in s.forward_waiting()? {
                    values.push((format!("queued:{queue}"), n));
                }
                values.push(("held".into(), s.held_summary()?.iter().map(|h| h.1).sum()));
                s.replace_samples(at, &values)
            })
            .await;
        let error = match written {
            Ok(Ok(())) => {
                failing = false;
                continue;
            }
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        if !failing {
            tracing::warn!(
                event = "daemon.samples_not_recorded", error = %error,
                "daemon: the station's numbers not sampled for the charts",
            );
            failing = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_store::{NewMessage, Store};
    use std::time::Duration;

    /// The first sample is taken at once, at a multiple of the interval:
    /// what waits for each queue, what's held, connections, nodes known,
    /// and each link with its port's frames; in place of all an earlier
    /// run of the daemon sampled at that time.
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
        // since gone.
        let every = SAMPLE_EVERY.as_secs() as i64;
        let at = jiff::Timestamp::now().as_second().div_euclid(every) * every;
        let before = [("queued:OLD".into(), 4), ("up:GONE".into(), 1), ("held".into(), 0)];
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
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(sample(handle.clone(), registry, mailbox, stop));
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
            ["held", "nodes", "queued:Q2XYZ", "rx:AXIP-1", "sessions", "tx:AXIP-1", "up:AXIP-1"]
        );
        assert_eq!((value("held"), value("sessions"), value("nodes")), (Some(0), Some(0), Some(1)));
        assert_eq!(
            (value("up:AXIP-1"), value("rx:AXIP-1"), value("tx:AXIP-1")),
            (Some(1), Some(7), Some(3))
        );
        assert!(got.iter().all(|s| s.at % SAMPLE_EVERY.as_secs() as i64 == 0), "{got:?}");
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    }
}
