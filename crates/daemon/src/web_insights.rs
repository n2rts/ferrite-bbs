//! What the web's station pages learn from the daemon: its registry, as
//! `ferrite_web::insights` types (the web is a front end and never sees
//! the daemon's own), and Call now, the registry's kick.

use std::sync::Arc;

use ferrite_web::insights::{
    EventCount, Insights, Link, Listener, LogLevel, LogLine, LogQuery, Radio, Session, Snapshot,
    StoppedWorker, StoreWorker, Uplink,
};
use tracing::Level;

use crate::registry::{ListenerState, Registry};

/// The registry, seen by the web.
#[derive(Debug)]
pub struct WebInsights(pub Arc<Registry>);

fn secs(t: jiff::Timestamp) -> i64 {
    t.as_second()
}

impl Insights for WebInsights {
    fn snapshot(&self) -> Snapshot {
        let s = self.0.status_brief();
        Snapshot {
            version: s.version,
            build: s.build,
            started_at: secs(s.started_at),
            ready: s.ready,
            config_generation: s.config_generation,
            reloaded_at: s.reloaded_at.map(secs),
            pending_restart: s.pending_restart,
            listeners: s
                .listeners
                .into_iter()
                .map(|l| {
                    let (state, error) = match l.state {
                        ListenerState::Starting => ("starting", None),
                        ListenerState::Listening => ("listening", None),
                        ListenerState::Stopped => ("stopped", None),
                        ListenerState::Failed { error } => ("failed", Some(error)),
                        ListenerState::Unknown => ("unknown", None),
                    };
                    Listener {
                        name: l.name,
                        transport: l.transport,
                        address: l.address,
                        state: state.into(),
                        error,
                    }
                })
                .collect(),
            in_session: s
                .partners
                .iter()
                .filter(|p| p.in_session)
                .map(|p| p.call.clone())
                .collect(),
            sessions: s
                .sessions
                .into_iter()
                .map(|x| Session { service: x.service, peer: x.peer, since: secs(x.since) })
                .collect(),
            capacity: s.capacity,
            store: s.store.map(|q| StoreWorker {
                capacity: q.capacity,
                queued: q.queued,
                running_ms: q.running_ms,
                max_wait_ms: q.max_wait_ms,
            }),
            stopped_workers: s
                .stopped_workers
                .into_iter()
                .map(|w| StoppedWorker { name: w.name, how: w.how, at: secs(w.at) })
                .collect(),
            events: s
                .events
                .into_iter()
                .map(|e| EventCount {
                    event: e.event,
                    level: e.level,
                    count: e.count,
                    last_at: secs(e.last_at),
                })
                .collect(),
            links: s
                .links
                .into_iter()
                .map(|l| Link {
                    port: l.port,
                    neighbor: l.neighbor,
                    state: l.state,
                    backlog: l.backlog,
                    last_heard: l.last_heard.map(secs),
                    last_nodes: l.last_nodes.map(secs),
                    down: l.down,
                    address: l.address,
                    frames_in: l.frames_in,
                    frames_out: l.frames_out,
                    bytes_in: l.bytes_in,
                    bytes_out: l.bytes_out,
                })
                .collect(),
            radio: s.radio_output.map(|r| Radio {
                sessions: r.sessions,
                held: r.held,
                allowance: r.allowance,
                ended: r.ended,
                kept: r.kept,
                budget: r.budget,
            }),
            convers: s.convers.map(|c| Uplink {
                target: c.target,
                up: c.up,
                since: c.since.map(secs),
                detail: if c.up { c.peer } else { c.reason },
            }),
            aprs: s.aprs.map(|a| Uplink {
                target: a.server,
                up: a.connected,
                since: a.since.map(secs),
                detail: a.error,
            }),
        }
    }

    fn kick(&self, partner: Option<&str>) -> Result<(), String> {
        self.0.kick(partner.map(str::to_string))
    }

    fn logs(&self, q: &LogQuery) -> (Vec<LogLine>, bool) {
        let level = q.level.map(|l| match l {
            LogLevel::Error => Level::ERROR,
            LogLevel::Warn => Level::WARN,
            LogLevel::Info => Level::INFO,
            LogLevel::Debug => Level::DEBUG,
        });
        let (lines, more) = crate::logring::query(&crate::logring::Query {
            level,
            event: q.event.clone(),
            text: q.text.clone(),
            before: q.before,
            after: None,
            limit: q.limit,
        });
        let lines = lines
            .into_iter()
            .map(|l| LogLine {
                seq: l.seq,
                at_ms: l.at_ms,
                level: match l.level {
                    Level::ERROR => LogLevel::Error,
                    Level::WARN => LogLevel::Warn,
                    Level::INFO => LogLevel::Info,
                    _ => LogLevel::Debug,
                },
                event: l.event,
                message: l.message,
                fields: l.fields,
                spans: l.spans,
            })
            .collect();
        (lines, more)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{ListenerInfo, ListenerState};

    /// The registry as the web sees it: listeners with their state (and a
    /// failure's error, for the sysop), the partners in session, and no
    /// copy of the configuration on the way.
    #[test]
    fn the_snapshot_is_the_registry() {
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(Registry::new("t".into(), &config));
        registry.set_listener(ListenerInfo {
            name: "telnet".into(),
            transport: "tcp".into(),
            address: "192.0.2.10:23".into(),
            state: ListenerState::Failed { error: "address in use".into() },
        });
        registry.set_listener(ListenerInfo {
            name: "web".into(),
            transport: "http".into(),
            address: "192.0.2.10:80".into(),
            state: ListenerState::Listening,
        });
        let sessions = ferrite_fwd::Sessions::default();
        registry.set_forward_sessions(sessions.clone());
        registry.update_partner("Q2XYZ", |_| {});
        registry.update_partner("Q3DEF", |_| {});
        let _held = sessions.begin("Q3DEF").unwrap();
        let snap = WebInsights(registry.clone()).snapshot();
        let telnet = snap.listeners.iter().find(|l| l.name == "telnet").unwrap();
        assert_eq!(
            (telnet.state.as_str(), telnet.error.as_deref()),
            ("failed", Some("address in use"))
        );
        assert_eq!(telnet.address, "192.0.2.10:23");
        let web = snap.listeners.iter().find(|l| l.name == "web").unwrap();
        assert_eq!((web.state.as_str(), web.error.as_deref()), ("listening", None));
        assert_eq!(snap.in_session, ["Q3DEF"]);
        // A link's frames and the radio's room, as the node published them.
        registry.set_links(vec![crate::registry::LinkInfo {
            port: "AXIP-1".into(),
            frames_in: 5,
            frames_out: 4,
            bytes_in: 300,
            bytes_out: 200,
            ..Default::default()
        }]);
        registry.set_radio_output(crate::registry::RadioOutput {
            sessions: 2,
            held: 100,
            allowance: 4096,
            ended: 1,
            kept: 50,
            budget: 65_536,
        });
        let snap = WebInsights(registry.clone()).snapshot();
        let l = &snap.links[0];
        assert_eq!((l.frames_in, l.frames_out, l.bytes_in, l.bytes_out), (5, 4, 300, 200));
        let r = snap.radio.as_ref().unwrap();
        assert_eq!(
            (r.sessions, r.held, r.allowance, r.ended, r.kept, r.budget),
            (2, 100, 4096, 1, 50, 65_536)
        );
        assert!(!snap.ready, "a listener failed");
        assert!(snap.started_at > 0 && !snap.capacity.is_empty());
        // The brief status leaves the configuration out; the full one has it.
        assert!(registry.status_brief().config.is_null());
        assert!(!registry.status().config.is_null());
        // Call now is the registry's kick: without a scheduler, it says so.
        // The partner asked for is the registry's to check.
        let unknown = WebInsights(registry.clone()).kick(Some("Q9ZZZ")).unwrap_err();
        assert!(unknown.contains("no forwarding partner Q9ZZZ"), "{unknown}");
        // The kept log lines, with their levels, through the web's types.
        let subscriber = tracing_subscriber::layer::SubscriberExt::with(
            tracing_subscriber::registry(),
            crate::logring::Layer,
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(event = "insights_test.info", "test: info");
            tracing::warn!(event = "insights_test.warn", "test: warn");
        });
        let mine = |level| {
            let q = LogQuery {
                level,
                event: Some("insights_test.".into()),
                limit: 10,
                ..Default::default()
            };
            WebInsights(registry.clone()).logs(&q).0
        };
        let all = mine(None);
        assert_eq!(
            all.iter().map(|l| (l.event.as_str(), l.level)).collect::<Vec<_>>(),
            [("insights_test.warn", LogLevel::Warn), ("insights_test.info", LogLevel::Info)]
        );
        assert_eq!(mine(Some(LogLevel::Warn)).len(), 1, "warnings alone");
        let refused = WebInsights(registry).kick(Some("Q2XYZ")).unwrap_err();
        assert!(refused.contains("forwarding isn't running"), "{refused}");
    }
}
