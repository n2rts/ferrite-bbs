//! Forwarding session history, for `status` and the station's pages: each
//! session's row is begun as it starts and finished as it ends, either way
//! (a session cut off by a stop is marked interrupted at the next start),
//! and rows older than [`HISTORY_DAYS`] are pruned once a day.

use std::time::{Duration, Instant};

use ferrite_store::{Direction, Outcome, SessionCounts, SessionEnd, StoreHandle};
use tokio::sync::watch;

/// How long session rows are kept, in days.
pub const HISTORY_DAYS: i64 = 400;

/// How often the prune task looks at the date.
const PRUNE_TICK: Duration = Duration::from_secs(3600);

/// A session whose row has been begun, to finish when it ends.
#[derive(Debug)]
pub struct Recording {
    store: StoreHandle,
    partner: String,
    /// The row, if beginning it worked; a session runs whether or not it's
    /// recorded.
    id: Option<i64>,
    started: Instant,
}

/// Begins `partner`'s session row. `via` is the service an answer came in
/// on; a call's is set as it ends, to the connect line that reached the
/// partner.
pub async fn begin(
    store: &StoreHandle,
    partner: &str,
    direction: Direction,
    via: &str,
    receive_only: bool,
) -> Recording {
    let (p, v) = (partner.to_string(), via.to_string());
    let now = jiff::Timestamp::now().as_second();
    let begun = store.call(move |s| s.session_started(&p, direction, &v, receive_only, now)).await;
    let id = match begun {
        Ok(Ok(id)) => Some(id),
        Ok(Err(e)) => {
            not_recorded(partner, "begin", &e.to_string());
            None
        }
        Err(e) => {
            not_recorded(partner, "begin", &e.to_string());
            None
        }
    };
    Recording { store: store.clone(), partner: partner.to_string(), id, started: Instant::now() }
}

impl Recording {
    /// Finishes the row: how the session ended, what it did as far as it
    /// got, and (for a call) the connect line that reached the partner.
    pub async fn end(
        self,
        result: &std::io::Result<()>,
        summary: &ferrite_fwd::Summary,
        via: Option<String>,
        connected: bool,
    ) {
        let Some(id) = self.id else { return };
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let end = SessionEnd {
            ended_at: jiff::Timestamp::now().as_second(),
            duration_ms: i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX),
            outcome: if result.is_ok() { Outcome::Ok } else { Outcome::Failed },
            connected,
            via,
            error: result.as_ref().err().map(|e| e.to_string()),
            counts: SessionCounts {
                sent: count(summary.sent),
                received: count(summary.received),
                declined_by_partner: count(summary.declined_by_partner),
                declined_by_us: count(summary.declined_by_us),
                held: count(summary.held),
            },
        };
        match self.store.call(move |s| s.session_ended(id, &end)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => not_recorded(&self.partner, "end", &e.to_string()),
            Err(e) => not_recorded(&self.partner, "end", &e.to_string()),
        }
    }
}

fn not_recorded(partner: &str, operation: &str, error: &str) {
    tracing::warn!(
        event = "forwarding.session_not_recorded", %partner, operation, error = %error,
        "forwarding: session not recorded in the history",
    );
}

/// What `status` says of a finished session.
pub fn describe(outcome: Outcome, counts: &SessionCounts, error: Option<&str>) -> Option<String> {
    match outcome {
        Outcome::Running => None,
        Outcome::Ok => Some(format!("sent {}, received {}", counts.sent, counts.received)),
        Outcome::Failed => Some(format!("failed: {}", error.unwrap_or("unknown"))),
        Outcome::Interrupted => Some("interrupted by a stop".into()),
    }
}

/// Prunes session rows older than [`HISTORY_DAYS`], and samples older than
/// [`crate::sampler::SAMPLES_DAYS`], once a UTC day, until `stop`. A prune
/// that fails is tried again at the next tick.
pub async fn prune(store: StoreHandle, mut stop: watch::Receiver<bool>) {
    let mut last_run: Option<jiff::civil::Date> = None;
    let mut tick = tokio::time::interval(PRUNE_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        let now = jiff::Timestamp::now();
        let today = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
        if last_run.is_some_and(|d| d >= today) {
            continue;
        }
        let cutoff = now.as_second() - HISTORY_DAYS * 86_400;
        let samples_cutoff = now.as_second() - crate::sampler::SAMPLES_DAYS * 86_400;
        let pruned = store
            .call(move |s| {
                Ok::<_, ferrite_store::StoreError>((
                    s.prune_sessions(cutoff)?,
                    s.prune_samples(samples_cutoff)?,
                ))
            })
            .await;
        let error = match pruned {
            Ok(Ok((n, samples))) => {
                last_run = Some(today);
                if n > 0 {
                    tracing::info!(
                        event = "expiry.session_history_pruned",
                        sessions = n,
                        days = HISTORY_DAYS,
                        "expiry: old forwarding sessions pruned from the history",
                    );
                }
                if samples > 0 {
                    tracing::info!(
                        event = "expiry.samples_pruned",
                        entries = samples,
                        days = crate::sampler::SAMPLES_DAYS,
                        "expiry: old samples pruned from the charts",
                    );
                }
                continue;
            }
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        tracing::warn!(
            event = "expiry.history_not_pruned", error = %error,
            "expiry: forwarding session history not pruned",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The task prunes at its first tick: rows past the limit go, and
    /// newer ones and running ones stay; samples past theirs go too.
    #[tokio::test]
    async fn prune_removes_sessions_past_the_limit() {
        let store = StoreHandle::spawn(ferrite_store::Store::open_in_memory().unwrap());
        let now = jiff::Timestamp::now().as_second();
        let day = 86_400;
        let ids = store
            .call(move |s| {
                let mut ids = Vec::new();
                for (at, ends) in [
                    (now - (HISTORY_DAYS + 1) * day, true),
                    (now - (HISTORY_DAYS - 1) * day, true),
                    (now - (HISTORY_DAYS + 1) * day, false),
                ] {
                    let id = s.session_started("Q2XYZ", Direction::Call, "", false, at)?;
                    if ends {
                        let end = SessionEnd {
                            ended_at: at + 1,
                            duration_ms: 1000,
                            outcome: Outcome::Ok,
                            connected: true,
                            via: None,
                            error: None,
                            counts: SessionCounts::default(),
                        };
                        s.session_ended(id, &end)?;
                    }
                    ids.push(id);
                }
                // Samples too, past their own limit and within it.
                let samples = crate::sampler::SAMPLES_DAYS;
                s.record_samples(now - (samples + 1) * day, &[("held".into(), 1)])?;
                s.record_samples(now - (samples - 1) * day, &[("held".into(), 2)])?;
                Ok::<_, ferrite_store::StoreError>(ids)
            })
            .await
            .unwrap()
            .unwrap();
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(prune(store.clone(), stop));
        let gone = |id: i64| {
            let store = store.clone();
            async move { store.read(move |s| s.session(id)).await.unwrap().unwrap().is_none() }
        };
        let pruned = tokio::time::timeout(Duration::from_secs(10), async {
            while !gone(ids[0]).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        assert!(pruned.await.is_ok(), "the old session was pruned");
        assert!(!gone(ids[1]).await, "a newer one stays");
        assert!(!gone(ids[2]).await, "and a running one");
        let samples = store.read(|s| s.samples("held", 0)).await.unwrap().unwrap();
        assert_eq!(samples.iter().map(|s| s.value).collect::<Vec<_>>(), [2], "the old sample went");
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    }

    #[test]
    fn what_status_says() {
        let c = SessionCounts { sent: 2, received: 1, ..Default::default() };
        assert_eq!(describe(Outcome::Ok, &c, None).as_deref(), Some("sent 2, received 1"));
        assert_eq!(
            describe(Outcome::Failed, &c, Some("refused")).as_deref(),
            Some("failed: refused")
        );
        assert_eq!(describe(Outcome::Running, &c, None), None);
        assert!(describe(Outcome::Interrupted, &c, None).unwrap().contains("interrupted"));
    }
}
