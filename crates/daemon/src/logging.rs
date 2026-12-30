//! Structured logging with `tracing`.
//!
//! Logs go to standard error. Under systemd that is the journal. The level comes
//! from `[log]` in the config, with per-subsystem overrides. If `RUST_LOG` is set,
//! it replaces the config's filter entirely, which is useful for one-off debugging.

use std::io::IsTerminal;

use ferrite_config::{Log, LogFormat};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Libraries that log for themselves, in their own words and without an
/// `event`, kept to their errors: ferrite says what matters of theirs in
/// its own lines (a failed TLS handshake is `daemon.connection_closed`).
/// rustls warns at every handshake from a client that names an IP address,
/// and a client retrying in a loop floods the log. `RUST_LOG` lifts this.
const QUIET: &[&str] = &["rustls"];

/// The filter directives for a `[log]` section, for example
/// `info,rustls=error,ferrite_fwd=debug`.
pub fn directives(log: &Log) -> String {
    let mut d = log.level.as_str().to_string();
    for target in QUIET {
        d.push_str(&format!(",{target}=error"));
    }
    for (subsystem, level) in &log.subsystems {
        d.push_str(&format!(",{}={}", subsystem.target(), level));
    }
    d
}

/// Installs the global subscriber. Returns the filter in effect, for logging at
/// startup.
pub fn init(log: &Log) -> anyhow::Result<String> {
    let (filter, source) = match std::env::var("RUST_LOG") {
        Ok(env) if !env.trim().is_empty() => (env, "RUST_LOG"),
        _ => (directives(log), "config"),
    };
    let env_filter = EnvFilter::try_new(&filter)
        .map_err(|e| anyhow::anyhow!("invalid log filter {filter:?} from {source}: {e}"))?;
    // Color only on a terminal; the journal and log files get plain text.
    let ansi = std::io::stderr().is_terminal();
    subscriber(log.format, env_filter, std::io::stderr, ansi)
        .try_init()
        .map_err(|e| anyhow::anyhow!("installing the log subscriber: {e}"))?;
    Ok(format!("{filter} (from {source})"))
}

/// The log to `writer`, in `format`, through `filter`; and under the same
/// filter, the warning counts and the kept lines, which see what the log
/// does.
fn subscriber<W>(
    format: LogFormat,
    filter: EnvFilter,
    writer: W,
    ansi: bool,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    let fmt = tracing_subscriber::fmt::layer().with_writer(writer).with_ansi(ansi);
    let fmt = match format {
        LogFormat::Text => fmt.boxed(),
        LogFormat::Json => fmt.json().boxed(),
    };
    tracing_subscriber::registry().with(
        fmt.and_then(crate::events::Layer).and_then(crate::logring::Layer).with_filter(filter),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directives_include_subsystems() {
        let log: Log =
            toml::from_str("level = \"warn\"\n[subsystems]\nfwd = \"debug\"\naprs = \"trace\"\n")
                .unwrap();
        assert_eq!(directives(&log), "warn,rustls=error,ferrite_aprs=trace,ferrite_fwd=debug");
        EnvFilter::try_new(directives(&log)).unwrap();
    }

    /// The lines kept for the web are the log's: what `[log]` filters out
    /// isn't kept either.
    #[test]
    fn the_kept_lines_are_what_the_log_shows() {
        let log: Log = toml::from_str("level = 'warn'").unwrap();
        let filter = EnvFilter::try_new(directives(&log)).unwrap();
        let sub = subscriber(LogFormat::Text, filter, std::io::sink, false);
        tracing::subscriber::with_default(sub, || {
            tracing::info!(event = "logging_test.filtered", "test: filtered");
            tracing::warn!(event = "logging_test.kept", "test: kept");
        });
        let kept = |e: &str| {
            let q = crate::logring::Query { event: Some(e.into()), limit: 5, ..Default::default() };
            crate::logring::query(&q).0.len()
        };
        assert_eq!(kept("logging_test.kept"), 1);
        assert_eq!(kept("logging_test.filtered"), 0, "the filter applies to them too");
    }
}
