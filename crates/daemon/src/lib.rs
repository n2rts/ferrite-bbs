//! The ferrite-bbs daemon: startup, the admin endpoint, logging, and signal
//! handling. The binary in `main.rs` is a thin command-line front end over this.

/// This build: the package version, the git revision it was built from,
/// the compiler, and the target (F137). `--version` and `status` show it.
pub const BUILD: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FERRITE_BUILD_REV"),
    ", ",
    env!("FERRITE_BUILD_RUSTC"),
    ", ",
    env!("FERRITE_BUILD_TARGET"),
    ")"
);

pub mod admin;
pub mod check;
pub mod events;
pub mod finger;
pub mod forward;
pub mod history;
pub mod jnos_config;
pub mod listen;
pub mod logging;
pub mod logring;
pub mod node;
pub mod registry;
pub mod reload;
pub mod route_cmd;
pub mod sampler;
pub mod telnet;
pub mod user_cmd;
pub mod web_insights;
pub mod workers;

use std::sync::Arc;

use anyhow::Context;
use ferrite_config::Loaded;
use ferrite_core::Live;
use tokio::sync::watch;

use crate::registry::Registry;

/// Runs the daemon until it receives Ctrl-C or SIGTERM.
/// Lets the registry (the admin `reload` request, SIGHUP) reload through
/// `reloader`. The hook holds the reloader weakly: the reloader holds the
/// registry, and a strong reference back would keep both alive for ever
/// (F101). The daemon keeps the reloader for as long as it runs.
pub fn install_reload(registry: &Arc<Registry>, reloader: &Arc<reload::Reloader>) {
    let r = Arc::downgrade(reloader);
    registry.set_reload(Arc::new(move || {
        let result = match r.upgrade() {
            Some(r) => r.reload(),
            None => Err("the daemon is stopping".to_string()),
        };
        match &result {
            Ok(m) => tracing::info!(
                event = "daemon.configuration_reloaded", change = %m,
                "daemon: configuration reloaded",
            ),
            Err(e) => tracing::warn!(
                event = "daemon.configuration_not_reloaded", error = %e,
                "daemon: configuration not reloaded",
            ),
        }
        result
    }));
}

/// How long shutdown waits for connections and workers to finish.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs the daemon until SIGTERM or Ctrl-C.
pub async fn run(loaded: Loaded) -> anyhow::Result<()> {
    run_until(loaded, shutdown_signal(), DRAIN).await
}

/// Runs the daemon until `shutdown` resolves. Shutdown then stops new
/// connections and signals every worker, waits up to `drain` for connections
/// and workers to finish, and lets the store finish what it was given (F62).
pub async fn run_until(
    loaded: Loaded,
    shutdown: impl std::future::Future<Output = ()>,
    drain: std::time::Duration,
) -> anyhow::Result<()> {
    let config = &loaded.config;
    tracing::info!(
        event = "daemon.starting", version = env!("CARGO_PKG_VERSION"),
        station = %config.station.callsign, path = %loaded.path.display(), "daemon: starting",
    );
    for w in &loaded.warnings {
        tracing::warn!(event = "config.warning", warning = %w, "config: warning");
    }
    let isolated = config.station.isolated;
    if isolated {
        tracing::warn!(
            event = "daemon.isolated",
            "daemon: isolated: nothing goes out (no forwarding calls, internet mail, APRS-IS, \
             convers link, AXIP/NET/ROM, or mailbox gateways); queues still fill",
        );
    }

    // TLS files first: a certificate that can't be read stops startup before
    // anything is opened or started (F60).
    let tls = match &config.tls {
        Some(t) => {
            let loaded = ferrite_tls::Tls::load(&t.cert, &t.key)
                .with_context(|| format!("loading the TLS certificate {}", t.cert.display()))?;
            tracing::info!(
                event = "tls.certificate_loaded", path = %t.cert.display(),
                "tls: certificate loaded",
            );
            Some(loaded)
        }
        None => None,
    };

    std::fs::create_dir_all(&config.paths.data_dir)
        .with_context(|| format!("creating data directory {}", config.paths.data_dir.display()))?;

    let registry = Arc::new(Registry::new(loaded.path.display().to_string(), config));
    let (stop_tx, stop_rx) = watch::channel(false);
    // Workers that shutdown waits for.
    let mut workers = workers::Workers::new();

    // The store, on its own thread. First the station lock: until it's
    // ours, another daemon may be running on this database, and nothing
    // here may change it (not even a migration, or the recovery below,
    // which would take a running station's offers from it). The store
    // thread keeps the lock until it has closed the database.
    let db = station_path(&config.paths.database())?;
    let Some(station_guard) = station_lock(&db)? else {
        anyhow::bail!(
            "another ferrite-bbs is already running on {} (it holds {})",
            db.display(),
            lock_path(&db).display()
        );
    };
    let mut store =
        ferrite_store::Store::open(&db).with_context(|| format!("opening {}", db.display()))?;
    tracing::info!(event = "store.open", path = %db.display(), "store: open");
    // What the station left in flight when it last stopped: offers to BBS
    // partners go back in their queues (the partner's BID check stops a
    // duplicate), or are withdrawn if that was asked for meanwhile; email
    // attempts are marked uncertain, for the sysop.
    let (released, uncertain) = store
        .transaction(|tx| tx.recover_offers())
        .context("recovering what was left in flight")?;
    if released > 0 {
        tracing::info!(
            event = "forwarding.offers_released",
            messages = released,
            "forwarding: offers left in flight put back",
        );
    }
    if uncertain > 0 {
        tracing::warn!(
            event = "smtp.attempts_uncertain",
            messages = uncertain,
            "smtp: email attempts left in flight, outcome unknown (see forward unresolved)",
        );
    }
    // Sessions still running when the station stopped: their counts are
    // lost, and the history says so.
    let interrupted =
        store.interrupt_sessions().context("marking interrupted forwarding sessions")?;
    if interrupted > 0 {
        tracing::info!(
            event = "forwarding.sessions_interrupted",
            sessions = interrupted,
            "forwarding: sessions cut off by the last stop marked interrupted",
        );
    }
    let (store, store_closed) = ferrite_store::StoreHandle::spawn_guarded(store, station_guard);

    // Routing rules.
    let routes_path = &config.paths.routes_file;
    let routes = if routes_path.exists() {
        let r = ferrite_routing::Routes::load(routes_path)?;
        tracing::info!(
            event = "routing.rules_loaded", path = %routes_path.display(),
            partners = r.partner.len(), "routing: rules loaded",
        );
        r
    } else {
        tracing::warn!(
            event = "routing.no_rules_file", path = %routes_path.display(),
            "routing: no rules file; using built-in defaults",
        );
        ferrite_routing::Routes::default()
    };
    #[cfg(test)]
    let _ = OBSERVE_STORE.try_with(|capture| capture.send(store.clone()));
    let station = ferrite_routing::Station {
        callsign: config.station.callsign.clone(),
        hosts: config.station.hostname.iter().map(|h| h.to_lowercase()).collect(),
    };
    // Convers chat: one hub for CONV, IRC, and the host link.
    let chat = ferrite_convers::Hub::new(ferrite_convers::Options {
        host: config
            .convers
            .host
            .clone()
            .unwrap_or_else(|| config.station.callsign.base().to_ascii_lowercase()),
        linked: config.convers.link.is_some(),
        default_channel: config.convers.default_channel,
        max_channels: 20,
    });
    if let Some(addr) = config.convers.link.as_ref().filter(|_| !isolated) {
        registry.set_chat_link(chat.clone(), addr.clone());
        workers.spawn(
            "convers link",
            ferrite_convers::link::run(
                chat.clone(),
                ferrite_convers::link::Settings {
                    source: config.convers.source,
                    ..ferrite_convers::link::Settings::new(addr.clone())
                },
                stop_rx.clone(),
            ),
        );
    }
    let mailbox = Arc::new(
        ferrite_mailbox::Context::new(
            store,
            Arc::new(routes),
            station,
            config.station.hierarchy.clone(),
            config.mailbox.clone(),
        )
        .with_chat(chat.clone())
        .isolated(isolated),
    );
    registry.set_routes(mailbox.routes.clone());
    registry.set_store(mailbox.store.clone());

    let forwarder = Arc::new(ferrite_fwd::Forwarder {
        store: mailbox.store.clone(),
        routes: mailbox.routes.clone(),
        station: mailbox.station.clone(),
        hierarchy: config
            .station
            .hierarchy
            .clone()
            .unwrap_or_else(|| config.station.callsign.base().to_string()),
        hold_older_than: Live::new(reload::hold_older_than(config)),
        session_limit: Live::new(reload::session_limit(config)),
        sessions: Default::default(),
    });
    registry.set_forward_sessions(forwarder.sessions.clone());
    let node = if isolated {
        None
    } else {
        node::start(
            &config.netrom,
            &config.axip,
            Some(config.paths.data_dir.join(node::ROUTES_FILE)),
            mailbox.clone(),
            forwarder.clone(),
            registry.clone(),
            stop_rx.clone(),
        )
        .await
    };
    let node = node.map(|(n, radio)| {
        // The radio's sockets, readers, and driver: waited for at a stop.
        workers.spawn("radio", radio);
        n
    });
    if let Some(n) = &node {
        *mailbox.onward.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(n.clone()));
    }
    let (kick_tx, kick_rx) = tokio::sync::mpsc::channel(4);
    registry.set_kick(kick_tx);
    let sched = forward::Scheduler {
        fwd: forwarder.clone(),
        node,
        settings: Live::new(reload::ForwardSettings::initial(
            config,
            &loaded.secrets,
            &forwarder.routes.get(),
        )),
        registry: registry.clone(),
        isolated,
    };
    let forward_settings = sched.settings.clone();
    workers.spawn("forwarding", forward::scheduler(sched, kick_rx, stop_rx.clone()));
    let expire = Live::new(config.expire.clone());
    workers
        .spawn("expiry", forward::expiry(mailbox.store.clone(), expire.clone(), stop_rx.clone()));
    workers.spawn("history", history::prune(mailbox.store.clone(), stop_rx.clone()));
    workers.spawn(
        "samples",
        sampler::sample(mailbox.store.clone(), registry.clone(), mailbox.clone(), stop_rx.clone()),
    );

    if config.aprs.server.is_some() && !isolated {
        let call =
            config.aprs.callsign.clone().unwrap_or_else(|| config.station.callsign.to_string());
        // Like JNOS: without a configured passcode, compute it from the call.
        let passcode =
            loaded.secrets.aprs_passcode.unwrap_or_else(|| ferrite_aprs::passcode(&call));
        let status = ferrite_aprs::Status::default();
        registry.set_aprs(status.clone(), config.aprs.server.clone().unwrap_or_default());
        // Messages to the APRS call: filed as personal mail to the station.
        let (inbox, mut received) = tokio::sync::mpsc::channel::<ferrite_aprs::Received>(32);
        // And whether each was stored: only then is it acknowledged.
        let (filed, filed_rx) = tokio::sync::mpsc::channel::<ferrite_aprs::Filed>(32);
        let cx = mailbox.clone();
        workers.spawn("aprs-is messages", async move {
            while let Some(m) = received.recv().await {
                let (rules, own) =
                    (cx.post_rules(), cx.station.callsign.base().to_ascii_lowercase());
                let (from, subject, origin) = (
                    m.from.to_ascii_lowercase(),
                    format!("APRS message from {}", m.from.to_ascii_uppercase()),
                    format!("aprs:{}", m.from.to_ascii_uppercase()),
                );
                let body = format!("{}\r\n", m.text);
                let (key, sender) = (m.key, m.from);
                let posted = cx
                    .store
                    .call(move |s| {
                        rules.post(
                            s,
                            &ferrite_mailbox::Post {
                                kind: ferrite_core::MessageType::Personal,
                                to: &own,
                                from: &from,
                                subject: &subject,
                                body: body.as_bytes(),
                                bid: None,
                                origin: &origin,
                                received_from: None,
                                raw: None,
                                received: None,
                                force_hold: None,
                                date_sent: None,
                            },
                        )
                    })
                    .await;
                let failed = match posted {
                    Ok(Ok(_)) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(e) => Some(e.to_string()),
                };
                let stored = failed.is_none();
                if let Some(error) = failed {
                    tracing::warn!(
                        event = "aprs_is.message_not_stored", from = %sender, error = %error,
                        "aprs-is: message not stored; not acknowledged",
                    );
                }
                if filed.send(ferrite_aprs::Filed { key, stored }).await.is_err() {
                    return;
                }
            }
        });
        workers.spawn(
            "aprs-is",
            ferrite_aprs::run_with_inbox(
                config.aprs.clone(),
                call,
                passcode,
                status,
                stop_rx.clone(),
                inbox,
                filed_rx,
            ),
        );
    }

    // White Pages: forget stale entries daily, whether or not this station
    // sends updates (F52).
    let (sends, expires) = wp_tasks(&config.wp);
    if expires {
        let (cx, age, mut stop) = (mailbox.clone(), config.wp.age_days, stop_rx.clone());
        workers.spawn("white pages expiry", async move {
            let mut wait = std::time::Duration::from_secs(10 * 60);
            loop {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    _ = stop.changed() => return,
                }
                wait = std::time::Duration::from_secs(86_400);
                let age = std::time::Duration::from_secs(age * 86_400);
                match cx.store.call(move |s| ferrite_mailbox::wp::expire(s, age)).await {
                    Ok(Ok(n)) if n > 0 => tracing::info!(
                        event = "white_pages.expired",
                        entries = n,
                        "white pages: expired",
                    ),
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::warn!(
                        event = "white_pages.expiry_failed", error = %e,
                        "white pages: expiry failed",
                    ),
                    Err(_) => return,
                }
            }
        });
    }
    // Updates to partners, every update_hours; the first a few minutes after
    // startup. Destinations that couldn't be sent to are tried once more half
    // an hour later; the others wait for the next round (F51).
    if sends {
        let (cx, wpc, mut stop) = (mailbox.clone(), config.wp.clone(), stop_rx.clone());
        workers.spawn("white pages updates", async move {
            let mut wait = WP_FIRST_ROUND;
            let mut retry: Option<Vec<String>> = None;
            loop {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    _ = stop.changed() => return,
                }
                let (routes, station, hier) =
                    (cx.routes.get(), cx.station.clone(), cx.hierarchy.clone());
                let retrying = retry.is_some();
                let dests = retry.take().unwrap_or_else(|| wpc.destinations.clone());
                let result = cx
                    .store
                    .call(move |s| {
                        ferrite_mailbox::wp::send_updates(
                            s,
                            &routes,
                            &station,
                            hier.as_deref(),
                            &dests,
                        )
                    })
                    .await;
                let failed = match result {
                    Ok(Ok(out)) => {
                        tracing::info!(
                            event = "white_pages.updates_queued",
                            updates = out.sent,
                            "white pages: updates queued",
                        );
                        for (dest, why) in &out.failed {
                            tracing::warn!(
                                event = "white_pages.update_not_sent", to = %dest, error = %why,
                                "white pages: update not sent",
                            );
                        }
                        out.failed.into_iter().map(|(d, _)| d).collect()
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(
                            event = "white_pages.update_failed", error = %e,
                            "white pages: update failed",
                        );
                        Vec::new()
                    }
                    Err(_) => return,
                };
                (wait, retry) = wp_next_round(wpc.update_hours, retrying, failed);
            }
        });
    }

    let hostname = config
        .station
        .hostname
        .clone()
        .unwrap_or_else(|| config.station.callsign.base().to_ascii_lowercase());
    // Each listener's access list, live: a reload replaces them all.
    let mut permits: Vec<(Live<Vec<ferrite_config::Cidr>>, reload::PermitOf)> = Vec::new();
    let mut permit_for = |of: reload::PermitOf| {
        let live = Live::new(reload::permit(config, of));
        permits.push((live.clone(), of));
        live
    };

    for addr in &config.telnet.listen {
        let cx = mailbox.clone();
        let fwd = forwarder.clone();
        tokio::spawn(listen::serve(
            "telnet",
            *addr,
            permit_for(|c| c.telnet.permit.clone()),
            registry.clone(),
            stop_rx.clone(),
            move |stream, peer| telnet::session(stream, peer, cx.clone(), fwd.clone()),
        ));
    }
    for addr in &config.telnet.listen_raw {
        let cx = mailbox.clone();
        let fwd = forwarder.clone();
        tokio::spawn(listen::serve(
            "tcp",
            *addr,
            permit_for(|c| c.telnet.permit.clone()),
            registry.clone(),
            stop_rx.clone(),
            move |stream, peer| telnet::raw_session(stream, peer, cx.clone(), fwd.clone()),
        ));
    }

    // TLS for every service that offers it (loaded at the start), reloaded
    // when the files change.
    if let Some(t) = &tls {
        workers.spawn(
            "certificate reload",
            t.clone().watch(std::time::Duration::from_secs(300), stop_rx.clone()),
        );
    }

    let smtp = Arc::new(ferrite_smtp::Server {
        plaintext_auth: config.smtp.plaintext_auth,
        mailbox: mailbox.clone(),
        hostname: hostname.clone(),
        relay: config.smtp.relay.clone(),
        max_size: config.smtp.max_size,
        tls: tls.clone(),
    });
    listen::serve_pair(
        listen::Pair {
            names: ("smtp", "smtps"),
            listen: &config.smtp.listen,
            listen_tls: &config.smtp.listen_tls,
        },
        || permit_for(|c| c.smtp.permit.clone()),
        tls.clone(),
        &registry,
        &stop_rx,
        smtp.clone(),
        |s, stream, peer| async move { s.session(stream, peer).await },
        |s, stream, peer| async move { s.session_tls(stream, peer).await },
    );
    // Outgoing internet mail, every minute.
    let client = ferrite_smtp::Client {
        store: mailbox.store.clone(),
        hostname: hostname.clone(),
        smarthost: config.smtp.smarthost.clone(),
        source: config.smtp.source,
        give_up: std::time::Duration::from_secs(config.smtp.give_up_hours * 3600),
        unrecorded: Default::default(),
        // With a DNS name, BBS senders go out as addresses there, so replies
        // come back to the SMTP listener.
        internet_sender: config.station.hostname.clone().map(|domain| {
            ferrite_smtp::InternetSender {
                domain,
                station: config.station.callsign.base().to_string(),
            }
        }),
    };
    if !isolated {
        workers.spawn(
            "outbound smtp",
            client.run(std::time::Duration::from_secs(60), stop_rx.clone()),
        );
    }

    for addr in &config.finger.listen {
        let cx = mailbox.clone();
        tokio::spawn(listen::serve(
            "finger",
            *addr,
            permit_for(|c| c.finger.permit.clone()),
            registry.clone(),
            stop_rx.clone(),
            move |stream, _peer| {
                let cx = cx.clone();
                async move {
                    finger::session(stream, cx).await;
                    Ok(())
                }
            },
        ));
    }

    // The web interface. axum runs its own accept loop; the access list is
    // enforced inside it.
    // `[web] public_station`: one for every web listener, and the reloader.
    let public_station = Live::new(config.web.public_station);
    let web_addrs = config.web.listen.iter().map(|a| (*a, None));
    let web_tls = config.web.listen_tls.iter().map(|a| (*a, tls.clone()));
    for (addr, tls) in web_addrs.chain(web_tls).collect::<Vec<_>>() {
        let reg = registry.clone();
        let web_permit = permit_for(|c| c.web.permit.clone());
        let web = ferrite_web::Web::new(mailbox.clone(), Vec::new(), move || {
            let s = reg.status();
            // Alive isn't ready: "ok" only when every listener is up (F61).
            let failed = s
                .listeners
                .iter()
                .any(|l| matches!(l.state, registry::ListenerState::Failed { .. }))
                || !s.stopped_workers.is_empty();
            let store = if reg.store_alive() { "ok" } else { "stopped" };
            serde_json::json!({
                "status": if s.ready { "ok" } else if failed || store != "ok" { "degraded" } else { "starting" },
                "ready": s.ready,
                "store": store,
                "uptime_seconds": s.uptime_seconds,
                "listeners": s
                    .listeners
                    .iter()
                    .map(|l| {
                        let state = match l.state {
                            registry::ListenerState::Starting => "starting",
                            registry::ListenerState::Listening => "listening",
                            registry::ListenerState::Stopped => "stopped",
                            registry::ListenerState::Failed { .. } => "failed",
                            registry::ListenerState::Unknown => "unknown",
                        };
                        serde_json::json!({ "name": l.name, "transport": l.transport, "state": state })
                    })
                    .collect::<Vec<_>>(),
                "sessions": s.sessions.len(),
                "stopped_workers": s.stopped_workers,
            })
        })
        .with_permit(web_permit)
        .with_places(registry.admission("web"), registry.handshakes())
        .with_insights(Arc::new(web_insights::WebInsights(registry.clone())))
        .with_public_station(public_station.clone());
        let registry = registry.clone();
        let record = {
            let (registry, https) = (registry.clone(), tls.is_some());
            move |state| {
                registry.set_listener(registry::ListenerInfo {
                    name: "web".into(),
                    transport: if https { "https" } else { "http" }.into(),
                    address: addr.to_string(),
                    state,
                })
            }
        };
        record(registry::ListenerState::Starting);
        let stop = stop_rx.clone();
        tokio::spawn(async move {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => {
                    tracing::info!(
                        event = "daemon.listening", service = "web", listen = %addr,
                        "daemon: listening",
                    );
                    record(registry::ListenerState::Listening);
                    // Served until the daemon stops; how it ended is recorded
                    // either way (F113).
                    let info = registry::ListenerInfo {
                        name: "web".into(),
                        transport: if tls.is_some() { "https" } else { "http" }.into(),
                        address: addr.to_string(),
                        state: registry::ListenerState::Listening,
                    };
                    let until = listen::stopped(stop.clone());
                    let serving = async move {
                        match tls {
                            Some(tls) => web.serve_tls_until(l, tls, until).await,
                            None => web.serve_until(l, until).await,
                        }
                    };
                    listen::supervise(registry.clone(), info, serving, stop).await;
                }
                Err(e) => {
                    tracing::error!(
                        event = "daemon.listener_failed_to_start", service = "web", listen = %addr,
                        error = %e, "daemon: listener failed to start",
                    );
                    record(registry::ListenerState::Failed { error: e.to_string() });
                }
            }
        });
    }

    let imap = Arc::new(ferrite_imap::Server {
        plaintext_auth: config.imap.plaintext_auth(),
        store: mailbox.store.clone(),
        hostname: hostname.clone(),
        tls: tls.clone(),
        poll: std::time::Duration::from_secs(10),
    });
    listen::serve_pair(
        listen::Pair {
            names: ("imap", "imaps"),
            listen: &config.imap.listen,
            listen_tls: &config.imap.listen_tls,
        },
        || permit_for(|c| c.imap.permit.clone()),
        tls.clone(),
        &registry,
        &stop_rx,
        imap.clone(),
        |s, stream, peer| s.session(stream, peer),
        |s, stream, peer| s.session_tls(stream, peer),
    );

    let nntp = Arc::new(ferrite_nntp::Server {
        plaintext_auth: config.nntp.plaintext_auth(),
        mailbox: mailbox.clone(),
        hostname: hostname.clone(),
        tls: tls.clone(),
        max_size: config.smtp.max_size,
    });
    listen::serve_pair(
        listen::Pair {
            names: ("nntp", "nntps"),
            listen: &config.nntp.listen,
            listen_tls: &config.nntp.listen_tls,
        },
        || permit_for(|c| c.nntp.permit.clone()),
        tls.clone(),
        &registry,
        &stop_rx,
        nntp.clone(),
        |s, stream, peer| s.session(stream, peer),
        |s, stream, peer| s.session_tls(stream, peer),
    );

    let irc = Arc::new(ferrite_irc::Server {
        tls_offered: tls.is_some(),
        plaintext_auth: config.irc.plaintext_auth(),
        hub: chat.clone(),
        store: mailbox.store.clone(),
        hostname: hostname.clone(),
    });
    listen::serve_pair(
        listen::Pair {
            names: ("irc", "ircs"),
            listen: &config.irc.listen,
            listen_tls: &config.irc.listen_tls,
        },
        || permit_for(|c| c.irc.permit.clone()),
        tls.clone(),
        &registry,
        &stop_rx,
        irc.clone(),
        |s, stream, peer| async move { s.session(stream, peer).await },
        |s, stream, peer| async move { s.session_tls(stream, peer).await },
    );

    if !config.ssh.listen.is_empty() {
        let path = config
            .ssh
            .host_key
            .clone()
            .unwrap_or_else(|| config.paths.data_dir.join("ssh_host_ed25519_key"));
        let key = ferrite_ssh::host_key(&path)
            .with_context(|| format!("loading the SSH host key {}", path.display()))?;
        let ssh = Arc::new(ferrite_ssh::Server::new(mailbox.clone(), key));
        for addr in &config.ssh.listen {
            let server = ssh.clone();
            tokio::spawn(listen::serve(
                "ssh",
                *addr,
                permit_for(|c| c.ssh.permit.clone()),
                registry.clone(),
                stop_rx.clone(),
                move |stream, peer| server.clone().session(stream, peer),
            ));
        }
    }

    let pop3 = Arc::new(ferrite_pop3::Server {
        store: mailbox.store.clone(),
        hostname,
        tls: tls.clone(),
        plaintext_auth: config.pop3.plaintext_auth,
        leases: Default::default(),
    });
    listen::serve_pair(
        listen::Pair {
            names: ("pop3", "pop3s"),
            listen: &config.pop3.listen,
            listen_tls: &config.pop3.listen_tls,
        },
        || permit_for(|c| c.pop3.permit.clone()),
        tls.clone(),
        &registry,
        &stop_rx,
        pop3.clone(),
        |s, stream, peer| s.session(stream, peer),
        |s, stream, peer| s.session_tls(stream, peer),
    );

    // Reloading: SIGHUP (systemctl reload) or the admin `reload` request.
    let reloader = Arc::new(
        reload::Reloader::new(
            loaded.path.clone(),
            config.clone(),
            loaded.secrets.clone(),
            mailbox.routes.clone(),
            mailbox.config.clone(),
            forwarder.hold_older_than.clone(),
            forwarder.session_limit.clone(),
            forward_settings,
            expire,
            permits,
            registry.clone(),
        )
        .with_public_station(public_station),
    );
    install_reload(&registry, &reloader);
    #[cfg(unix)]
    {
        let (registry, mut stop) = (registry.clone(), stop_rx.clone());
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let Ok(mut hup) = signal(SignalKind::hangup()) else {
                tracing::warn!(
                    event = "daemon.no_sighup",
                    "daemon: can't listen for SIGHUP; reload with `ferrite-bbs reload`",
                );
                return;
            };
            loop {
                tokio::select! {
                    _ = hup.recv() => {
                        tracing::info!(
                            event = "daemon.sighup", "daemon: SIGHUP: reloading the configuration",
                        );
                        let _ = registry.reload();
                    }
                    _ = stop.wait_for(|s| *s) => return,
                }
            }
        });
    }

    let endpoint = loaded.admin_socket();
    registry.set_listener(registry::ListenerInfo {
        name: "admin".into(),
        transport: "local".into(),
        address: endpoint.display().to_string(),
        state: registry::ListenerState::Starting,
    });
    let mut admin = tokio::spawn({
        let registry = registry.clone();
        async move { admin::serve(&endpoint, registry, stop_rx).await }
    });
    registry.startup_done();

    let store = mailbox.store.clone();
    let mut shutdown = std::pin::pin!(shutdown);
    let mut admin_done = false;
    let fatal = loop {
        tokio::select! {
            () = &mut shutdown => break None,
            result = &mut admin, if !admin_done => {
                // The admin task ends before shutdown only when it couldn't
                // start. Another daemon owning the endpoint is fatal;
                // anything else has already been logged and recorded, and
                // the daemon keeps running.
                match result.context("admin task panicked").and_then(|r| r) {
                    Err(e) => break Some(e),
                    Ok(()) => admin_done = true,
                }
            }
            // A worker that ends while the daemon serves has stopped a
            // feature: said once, recorded, and the daemon isn't ready
            // (A34.2). Nothing it was doing is retried here.
            (name, how) = workers.next_exit() => {
                tracing::error!(
                    event = "daemon.worker_stopped", worker = name, reason = %how,
                    "daemon: a background worker stopped; that feature is off until a restart",
                );
                registry.worker_stopped(name, &how);
            }
        }
    };
    tracing::info!(event = "daemon.shutting_down", "daemon: shutting down");
    // Stop taking connections, and tell every worker, on every path (F62).
    let _ = stop_tx.send(true);
    if !admin.is_finished()
        && let Ok(Err(e)) = (&mut admin).await
    {
        tracing::warn!(
            event = "admin.stopped_with_an_error", error = %e, "admin: stopped with an error",
        );
    }
    drain_work(&registry, &mut workers, drain).await;
    // Stop follows the writes already admitted. A timeout ends the wait,
    // but the store still owns the station until its last write finishes.
    store.shutdown();
    if tokio::time::timeout(drain, store_closed).await.is_err() {
        tracing::warn!(event = "store.drain_overdue", "store: didn't finish in time");
    }
    tracing::info!(event = "daemon.stopped", "daemon: stopped");
    match fatal {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Waits for connections in progress and the workers to finish, up to
/// `drain`; then says what's left, which ends with the process.
async fn drain_work(
    registry: &Registry,
    workers: &mut workers::Workers,
    drain: std::time::Duration,
) {
    let deadline = tokio::time::Instant::now() + drain;
    workers.finish_by(deadline).await;
    while registry.open_sessions() > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (left, sessions) = (workers.len(), registry.open_sessions());
    if left > 0 || sessions > 0 {
        tracing::warn!(
            event = "daemon.shutdown_overdue",
            workers = left,
            sessions,
            "daemon: shutdown not finished in time; ending them",
        );
    }
    workers.abort_all();
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!(
                    event = "daemon.no_sigterm", error = %e,
                    "daemon: can't listen for SIGTERM; Ctrl-C only",
                );
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The first round of White Pages updates goes this long after startup.
const WP_FIRST_ROUND: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// After a round of White Pages updates, how long until the next and whom it
/// sends to (`None`: every destination). Destinations that couldn't be sent
/// to get one more try half an hour later, unless this round was that try;
/// otherwise every `update_hours` (F51).
fn wp_next_round(
    update_hours: u64,
    retrying: bool,
    failed: Vec<String>,
) -> (std::time::Duration, Option<Vec<String>>) {
    if failed.is_empty() || retrying {
        (std::time::Duration::from_secs(update_hours * 3600), None)
    } else {
        (std::time::Duration::from_secs(30 * 60), Some(failed))
    }
}

/// Which White Pages tasks run: (send updates, expire entries). Expiry
/// doesn't depend on sending (F52); `age_days = 0` keeps entries forever.
fn wp_tasks(wp: &ferrite_config::WhitePages) -> (bool, bool) {
    (!wp.destinations.is_empty() && wp.update_hours > 0, wp.age_days > 0)
}

/// Resolve the database before choosing either the lock or the SQLite path.
/// An absent database is normal at first start. A dangling symlink is not.
pub fn station_path(db: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    match std::fs::canonicalize(db) {
        Ok(path) => Ok(path),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(db)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(db.to_owned())
        }
        Err(e) => Err(e).with_context(|| format!("resolving database {}", db.display())),
    }
}

/// Where the station lock for database `db` is: beside it, `<db>.lock`.
/// The file stays; only the lock on it comes and goes.
pub fn lock_path(db: &std::path::Path) -> std::path::PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    db.with_file_name(name)
}

/// Takes the station lock for database `db`, if nobody holds it: the
/// running daemon holds it from before it opens the database until it has
/// stopped. Whoever holds it owns every offer in flight there, and may
/// recover what a stopped station left. `Ok(None)`: someone holds it (a
/// running daemon). The lock goes with the file handle.
pub fn station_lock(db: &std::path::Path) -> anyhow::Result<Option<std::fs::File>> {
    let path = lock_path(&station_path(db)?);
    // Read-only once it exists: a lock needs no more, and a file another
    // account made (a sysop's command run as root) still locks.
    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let f = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            // Readable by all, whatever the umask of whoever made it (root
            // with 077, say): the station's own account must be able to
            // open it to lock it. It holds nothing.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o644))
                    .with_context(|| format!("setting the mode of {}", path.display()))?;
            }
            f
        }
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// The first error writing a command's output, if there was one: see
/// [`say`].
static OUTPUT_FAILED: std::sync::Mutex<Option<std::io::ErrorKind>> = std::sync::Mutex::new(None);

/// Writes a command's output to stdout (a line with [`say!`], part of one
/// with [`say_part!`]). If a write fails, the rest of the output is
/// skipped, but the command goes on and finishes what it owes (an audit,
/// a cleanup, a commit): the failure only decides its exit status, at the
/// end ([`output_status`]). A reader that has gone away
/// (`ferrite-bbs status | head -n 4`) is quiet; any other write error is
/// said on stderr. For the commands only: the daemon writes nothing to
/// stdout.
pub fn say(args: std::fmt::Arguments<'_>, line: bool) {
    use std::io::Write;
    let mut failed = OUTPUT_FAILED.lock().unwrap_or_else(|e| e.into_inner());
    if failed.is_some() {
        return;
    }
    let mut out = std::io::stdout().lock();
    let written =
        out.write_fmt(args).and_then(|()| if line { out.write_all(b"\n") } else { Ok(()) });
    if let Err(e) = written {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("ferrite-bbs: writing the output: {e}");
        }
        *failed = Some(e.kind());
    }
}

/// A finished command's exit status, given what became of its output: 141
/// if its reader went away (as a shell reports SIGPIPE), 1 if writing
/// failed otherwise, or `code`, the command's own. Flushes what's left
/// first.
pub fn output_status(code: std::process::ExitCode) -> std::process::ExitCode {
    use std::io::Write;
    let mut failed = OUTPUT_FAILED.lock().unwrap_or_else(|e| e.into_inner());
    if failed.is_none()
        && let Err(e) = std::io::stdout().flush()
    {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            eprintln!("ferrite-bbs: writing the output: {e}");
        }
        *failed = Some(e.kind());
    }
    match *failed {
        None => code,
        Some(std::io::ErrorKind::BrokenPipe) => std::process::ExitCode::from(141),
        Some(_) => std::process::ExitCode::FAILURE,
    }
}

/// A line of a command's output: [`say`].
#[macro_export]
macro_rules! say {
    () => { $crate::say(format_args!(""), true) };
    ($($arg:tt)*) => { $crate::say(format_args!($($arg)*), true) };
}

/// Part of a line of a command's output: [`say`].
#[macro_export]
macro_rules! say_part {
    ($($arg:tt)*) => { $crate::say(format_args!($($arg)*), false) };
}

#[cfg(test)]
tokio::task_local! {
    static OBSERVE_STORE: tokio::sync::mpsc::UnboundedSender<ferrite_store::StoreHandle>;
}

#[cfg(test)]
mod history_tests {
    /// A session still running when the station stopped is marked
    /// interrupted when it starts again.
    #[tokio::test]
    async fn sessions_left_running_are_interrupted_at_the_next_start() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bbs.toml");
        let endpoint = if cfg!(windows) {
            std::path::PathBuf::from(format!(r"\\.\pipe\ferrite-history-{}", std::process::id()))
        } else {
            dir.path().join("admin.sock")
        };
        std::fs::write(&config, format!(
            "[station]\ncallsign = 'Q1ABC'\nisolated = true\n[paths]\ndata_dir = '.'\n[admin]\nsocket = '{}'\n",
            endpoint.display()
        )).unwrap();
        let loaded = ferrite_config::load(&config).unwrap();
        let db = loaded.config.paths.database();
        let id = ferrite_store::Store::open(&db)
            .unwrap()
            .session_started("Q2XYZ", ferrite_store::Direction::Call, "", false, 100)
            .unwrap();
        let (capture, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(super::OBSERVE_STORE.scope(
            capture,
            super::run_until(loaded, async { stopped.await.unwrap() }, Duration::from_millis(100)),
        ));
        let handle = received.recv().await.unwrap();
        let rec = handle.read(move |s| s.session(id)).await.unwrap().unwrap().unwrap();
        assert_eq!(rec.outcome, ferrite_store::Outcome::Interrupted);
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    }
}

#[cfg(test)]
mod shutdown_tests {
    /// D06. With every store permit occupied, release from Drop may have
    /// to wait for admission while Stop goes straight to the worker.
    #[tokio::test]
    async fn mixed_results_survive_saturated_store_shutdown_and_restart() {
        use ferrite_store::{NewMessage, QueueKey, Store};
        use std::time::Duration;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bbs.toml");
        let endpoint = if cfg!(windows) {
            std::path::PathBuf::from(format!(r"\\.\pipe\ferrite-mixed-{}", std::process::id()))
        } else {
            dir.path().join("admin.sock")
        };
        std::fs::write(&config, format!(
            "[station]\ncallsign = 'Q1ABC'\nisolated = true\n[paths]\ndata_dir = '.'\n[admin]\nsocket = '{}'\n",
            endpoint.display()
        )).unwrap();
        let loaded = ferrite_config::load(&config).unwrap();
        let db = loaded.config.paths.database();
        let (capture, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(super::OBSERVE_STORE.scope(
            capture,
            super::run_until(loaded, async { stopped.await.unwrap() }, Duration::from_millis(100)),
        ));
        let handle = received.recv().await.unwrap();
        let (first, second, by) = handle
            .call(|s| {
                let ids = s
                    .transaction(|tx| {
                        let mut ids = Vec::new();
                        for bid in ["1_Q1ABC", "2_Q1ABC"] {
                            let id = tx.insert_message(&NewMessage {
                                origin: "test".into(),
                                bid: Some(bid.to_owned()),
                                raw: format!("Subject: {bid}\r\n\r\nbody\r\n").into_bytes(),
                                ..Default::default()
                            })?;
                            tx.queue_forward(id, "Q2XYZ")?;
                            ids.push(id);
                        }
                        tx.queue_forward(ids[1], "SMTP")?;
                        Ok(ids)
                    })
                    .unwrap();
                let by = s.next_offer_session().unwrap();
                assert_eq!(s.claim_offers("Q2XYZ", 0, 2, by).unwrap().len(), 2);
                assert!(
                    s.claim_delivery(&QueueKey::new(ids[1], "SMTP", None), i64::MAX)
                        .unwrap()
                        .is_some()
                );
                (ids[0], ids[1], by)
            })
            .await
            .unwrap();
        let (resume, wait) = std::sync::mpsc::channel();
        let (entered, blocked) = oneshot::channel();
        handle.call_later(move |_| {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(15)).unwrap();
        });
        blocked.await.unwrap();
        let cap = handle.stats().capacity;
        assert!(cap >= 2);
        handle.call_later(move |s| {
            assert_eq!(s.transaction(|tx| tx.set_offer_state(first, "Q2XYZ", "sent")).unwrap(), 1);
        });
        for _ in 2..cap {
            handle.call_later(|_| {});
        }
        assert_eq!(handle.stats().queued, cap - 1);
        handle.call_later(move |s| {
            s.transaction(|tx| tx.release_offers(Some("Q2XYZ"), Some(by))).unwrap();
        });
        tokio::task::yield_now().await;
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
        assert!(handle.is_alive());
        assert!(super::station_lock(&db).unwrap().is_none());
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while super::station_lock(&db).unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        {
            let s = Store::open_existing(&db).unwrap();
            assert_eq!(s.offer_state(first, "Q2XYZ").unwrap().as_deref(), Some("sent"));
            let old = s.offer_state(second, "Q2XYZ").unwrap();
            eprintln!("Before restart, unconfirmed BBS state = {old:?}");
            assert!(matches!(old.as_deref(), Some("offered" | "pending")));
        }
        super::run_until(ferrite_config::load(&config).unwrap(), async {}, Duration::from_secs(2))
            .await
            .unwrap();
        let s = Store::open_existing(&db).unwrap();
        assert_eq!(s.offer_state(first, "Q2XYZ").unwrap().as_deref(), Some("sent"));
        assert_eq!(s.message_bid(first).unwrap().as_deref(), Some("1_Q1ABC"));
        let due = s.due_queue("Q2XYZ", i64::MAX, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].message_id, due[0].bid.as_deref()), (second, Some("2_Q1ABC")));
        assert!(s.forward_queue("SMTP", 10).unwrap().is_empty());
        let uncertain = s.forward_uncertain("SMTP").unwrap();
        assert_eq!(uncertain.len(), 1);
        assert_eq!(uncertain[0].0, second);
    }

    /// D06: the store overruns the shutdown deadline with results still
    /// queued. The daemon returns on time, but the station stays the old
    /// store's until its last write is done: no successor can take the
    /// lock and reclaim what those results then overwrite. Afterwards the
    /// lock is free.
    #[tokio::test]
    async fn overdue_store_retains_station_ownership_until_its_last_write() {
        use ferrite_store::{NewMessage, QueueKey, Store};
        use std::time::Duration;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bbs.toml");
        let endpoint = if cfg!(windows) {
            std::path::PathBuf::from(format!(r"\\.\pipe\ferrite-drain-{}", std::process::id()))
        } else {
            dir.path().join("admin.sock")
        };
        std::fs::write(&config, format!(
            "[station]\ncallsign = 'Q1ABC'\nisolated = true\n[paths]\ndata_dir = '.'\n[admin]\nsocket = '{}'\n",
            endpoint.display()
        )).unwrap();
        let loaded = ferrite_config::load(&config).unwrap();
        let db = loaded.config.paths.database();
        let (capture, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(super::OBSERVE_STORE.scope(
            capture,
            super::run_until(loaded, async { stopped.await.unwrap() }, Duration::from_millis(100)),
        ));
        let handle = received.recv().await.unwrap();
        let (id, key) = handle
            .call(|s| {
                let id = s
                    .transaction(|tx| {
                        let id = tx.insert_message(&NewMessage {
                            origin: "test".into(),
                            raw: b"Subject: held commit\r\n\r\nbody\r\n".to_vec(),
                            ..Default::default()
                        })?;
                        tx.queue_forward(id, "Q2XYZ")?;
                        tx.queue_forward(id, "SMTP")?;
                        Ok(id)
                    })
                    .unwrap();
                let owner = s.next_offer_session().unwrap();
                assert_eq!(s.claim_offers("Q2XYZ", 0, 1, owner).unwrap().len(), 1);
                let key = QueueKey::new(id, "SMTP", None);
                assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
                (id, key)
            })
            .await
            .unwrap();
        // Stall a job before either outcome reaches SQLite. Both writes
        // have been admitted to the real store before shutdown starts.
        let (resume, wait) = std::sync::mpsc::channel();
        let (entered, blocked) = oneshot::channel();
        handle.call_later(move |_| {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(15)).unwrap();
        });
        blocked.await.unwrap();
        let (result, completed) = oneshot::channel();
        let old_key = key.clone();
        handle.call_later(move |s| {
            let changed = s
                .transaction(|tx| {
                    Ok((
                        tx.set_offer_state(id, "Q2XYZ", "sent")?,
                        tx.finish_delivery(&old_key, "sent", None)?,
                    ))
                })
                .unwrap();
            result.send(changed).unwrap();
        });
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
        assert!(handle.is_alive());
        let second = super::station_lock(&db).unwrap();
        // Model a successor only if the actual station lock was handed out.
        if second.is_some() {
            let mut s = Store::open(&db).unwrap();
            assert_eq!(s.transaction(|tx| tx.recover_offers()).unwrap(), (1, 1));
            let owner = s.next_offer_session().unwrap();
            assert_eq!(s.claim_offers("Q2XYZ", 0, 1, owner).unwrap().len(), 1);
            let report = s
                .transaction(|tx| tx.requeue_deliveries(id, "SMTP", ferrite_store::Requeue::All))
                .unwrap();
            assert!(report[0].requeued);
            assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
        }
        resume.send(()).unwrap();
        assert_eq!(completed.await.unwrap(), (1, true));
        let check = Store::open_existing(&db).unwrap();
        let bbs = check.offer_state(id, "Q2XYZ").unwrap();
        let smtp = check.delivery_state(&key).unwrap();
        assert!(
            second.is_none(),
            "lock handed out early, replacement rows after old results: BBS {bbs:?}, SMTP {smtp:?}"
        );
        assert_eq!((bbs.as_deref(), smtp.as_deref()), (Some("sent"), Some("sent")));
        tokio::time::timeout(Duration::from_secs(3), async {
            while super::station_lock(&db).unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod wp_task_tests {
    use super::*;

    /// F101: the reload hook doesn't keep the registry and reloader alive:
    /// set up and torn down again and again, both go.
    #[test]
    fn the_reload_hook_doesnt_keep_the_daemon_alive() {
        let config: ferrite_config::Config = toml::from_str(
            "[station]
callsign = 'Q1ABC'",
        )
        .unwrap();
        for _ in 0..3 {
            let registry = Arc::new(Registry::new("test".into(), &config));
            let reloader = Arc::new(reload::Reloader::new(
                std::path::PathBuf::from("none.toml"),
                config.clone(),
                Default::default(),
                Live::new(Default::default()),
                Live::new(config.mailbox.clone()),
                Live::new(None),
                Live::new(reload::session_limit(&config)),
                Live::new(reload::ForwardSettings::initial(
                    &config,
                    &Default::default(),
                    &Default::default(),
                )),
                Live::new(config.expire.clone()),
                Vec::new(),
                registry.clone(),
            ));
            install_reload(&registry, &reloader);
            let (r, g) = (Arc::downgrade(&registry), Arc::downgrade(&reloader));
            drop(reloader);
            assert!(registry.reload().is_err(), "the daemon is stopping: no reload");
            drop(registry);
            assert!(r.upgrade().is_none() && g.upgrade().is_none(), "both freed");
        }
    }

    /// #13: rounds every `update_hours`; a destination that couldn't be
    /// sent to gets one more try half an hour later, then waits for the
    /// next round like the rest.
    #[test]
    fn white_pages_rounds_and_one_retry() {
        let hours = |n: u64| std::time::Duration::from_secs(n * 3600);
        let late = vec!["Q5JKL".to_string()];
        assert_eq!(wp_next_round(12, false, vec![]), (hours(12), None), "all sent");
        assert_eq!(
            wp_next_round(12, false, late.clone()),
            (std::time::Duration::from_secs(30 * 60), Some(late.clone())),
            "one more try, for that one alone"
        );
        assert_eq!(wp_next_round(12, true, late), (hours(12), None), "that try failed too");
        assert_eq!(wp_next_round(24, true, vec![]), (hours(24), None), "the try went");
        assert_eq!(WP_FIRST_ROUND, std::time::Duration::from_secs(600));
    }

    #[test]
    fn white_pages_expiry_runs_without_updates() {
        let wp = |destinations: Vec<String>, update_hours, age_days| ferrite_config::WhitePages {
            destinations,
            update_hours,
            age_days,
        };
        assert_eq!(wp_tasks(&wp(vec![], 24, 180)), (false, true), "no destinations");
        assert_eq!(wp_tasks(&wp(vec!["Q2XYZ".into()], 0, 180)), (false, true), "no updates");
        assert_eq!(wp_tasks(&wp(vec!["Q2XYZ".into()], 24, 180)), (true, true));
        assert_eq!(wp_tasks(&wp(vec!["Q2XYZ".into()], 24, 0)), (true, false), "kept forever");
    }
}
