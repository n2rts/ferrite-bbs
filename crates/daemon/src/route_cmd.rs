//! `translate-jnos`, `outstanding-jnos`, and `route simulate`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, bail};
use ferrite_core::{Callsign, MessageType};
use ferrite_import::outstanding::{self, Facts, Inventory};
use ferrite_routing::translate::{self, JnosFiles};
use ferrite_routing::{Directory, Input, Outcome, Router, Routes, SMTP_QUEUE, Station};
use ferrite_store::Store;

/// The station identity: `--callsign`, or the config's.
pub fn station(config_path: &Path, callsign: Option<&str>) -> anyhow::Result<Station> {
    let loaded = ferrite_config::load(config_path);
    let callsign: Callsign = match (callsign, &loaded) {
        (Some(c), _) => c.parse().map_err(|e| anyhow::anyhow!("--callsign {c:?}: {e}"))?,
        (None, Ok(l)) => l.config.station.callsign.clone(),
        (None, Err(e)) => bail!("{e}\n(or give --callsign)"),
    };
    let hosts = match &loaded {
        Ok(l) => l.config.station.hostname.iter().map(|h| h.to_lowercase()).collect(),
        Err(_) => Vec::new(),
    };
    Ok(Station { callsign, hosts })
}

pub fn translate_jnos(dir: &Path, output: &Path, station: &Station) -> anyhow::Result<()> {
    if output.exists() {
        bail!("{} already exists; choose a new file", output.display());
    }
    let f = ferrite_import::read_routing_files(dir)?;
    let t = translate::translate(
        &JnosFiles {
            rewrite: f.rewrite.as_deref(),
            alias: f.alias.as_deref(),
            forward: f.forward.as_deref(),
        },
        station,
        &f.areas,
    );
    let text = translate::render(&t, &dir.display().to_string());
    // Prove the output loads before writing it; if it doesn't, the notes say
    // why (a malformed forwarding schedule, say).
    if let Err(e) = Routes::parse(&output.display().to_string(), &text) {
        for n in &t.notes {
            eprintln!("{}: {}", n.source, n.message);
        }
        return Err(anyhow::anyhow!(e).context("the translation doesn't load"));
    }
    std::fs::write(output, &text).with_context(|| format!("writing {}", output.display()))?;
    println!(
        "{} rewrite rules: {} dropped as built in, {} rule copies placed; {} aliases; {} partners",
        t.rules_read,
        t.rules_dropped,
        t.rules_placed,
        t.routes.alias.len(),
        t.routes.partner.len()
    );
    println!("{} review notes (at the top of the file)", t.notes.len());
    println!("written to {}", output.display());
    Ok(())
}

/// What `outstanding-jnos` was asked.
#[derive(Debug, Clone)]
pub struct OutstandingArgs<'a> {
    pub dir: &'a Path,
    pub cutoff: Option<jiff::Timestamp>,
    /// The rules for candidates; `None` for none.
    pub routes: Option<&'a Path>,
    pub callsign: Option<&'a str>,
    pub save: Option<&'a Path>,
    pub compare: Option<&'a Path>,
    pub show: usize,
}

/// `outstanding-jnos`: the drain report (`ferrite_import::outstanding`),
/// printed, and saved or compared if asked. Reads only, but for `save`, a
/// new file. Returns whether coverage was complete.
pub fn outstanding_jnos(config_path: &Path, a: &OutstandingArgs<'_>) -> anyhow::Result<bool> {
    if let Some(s) = a.save
        && s.exists()
    {
        bail!("{} already exists; choose a new file", s.display());
    }
    let before: Option<Inventory> = match a.compare {
        Some(p) => {
            let text =
                std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
            let inv: Inventory = serde_json::from_str(&text)
                .with_context(|| format!("{} isn't a saved inventory", p.display()))?;
            if inv.format != outstanding::FORMAT {
                bail!(
                    "{} has inventory format {}; this build reads {}",
                    p.display(),
                    inv.format,
                    outstanding::FORMAT
                );
            }
            Some(inv)
        }
        None => None,
    };
    // Read the snapshot first: the router's areas, users, and White Pages
    // come from the same bytes the report identifies and checks.
    let snapshot = outstanding::read(a.dir, a.cutoff);
    let routing = match a.routes {
        Some(path) => {
            let station = station(config_path, a.callsign)?;
            let bytes =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let config = std::fs::read(config_path)
                .map(|c| outstanding::sha256_hex(&c))
                .unwrap_or_else(|_| "none".into());
            let what = format!(
                "{} (sha256 {}), config {} (sha256 {config}), station {}",
                path.display(),
                outstanding::sha256_hex(&bytes),
                config_path.display(),
                station.callsign
            );
            let d = snapshot.directory().clone();
            let dir = Directory {
                areas: d.areas,
                users: d.users,
                wp_users: d.wp_users,
                wp_bbs: d.wp_bbs,
            };
            Some((Router::new(Routes::load(path)?, station, dir), what))
        }
        None => None,
    };
    let route = |f: &Facts<'_>| -> Result<Vec<String>, String> {
        let Some((router, _)) = &routing else { return Ok(Vec::new()) };
        let input = Input {
            to: f.to,
            from: f.from,
            kind: f.kind.and_then(MessageType::from_letter),
            received_from: None,
        };
        match router.route(&input).outcome {
            Outcome::Delivered { deliveries, .. } => {
                Ok(deliveries.into_iter().map(|d| d.queue).filter(|q| q != SMTP_QUEUE).collect())
            }
            Outcome::Refused { by } => Err(by),
            Outcome::Failed { reason } => Err(reason),
        }
    };
    let inv = snapshot
        .report(routing.as_ref().map(|(_, what)| (&route as outstanding::Route<'_>, what.clone())));
    let mut text = String::new();
    inv.render(&mut text, a.show)?;
    print!("{text}");
    if let (Some(before), Some(path)) = (&before, a.compare) {
        println!();
        println!(
            "Compared with {} (snapshot {}, taken {})",
            path.display(),
            before.snapshot,
            before.taken_at
        );
        if !before.complete() {
            println!(
                "  (that run's coverage was INCOMPLETE: what it didn't see can't be compared)"
            );
        }
        print!("{}", outstanding::compare(before, &inv));
    }
    if let Some(s) = a.save {
        let json = serde_json::to_string_pretty(&inv)? + "\n";
        write_private(s, json.as_bytes())?;
        println!();
        if cfg!(unix) {
            println!("saved to {} (owner-only; it's evidence)", s.display());
        } else {
            println!(
                "saved to {} (it takes its directory's permissions: keep it somewhere \
                 access-restricted)",
                s.display()
            );
        }
    }
    Ok(inv.complete())
}

/// Writes a new file only its owner can read (on Unix); never replaces one.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path).with_context(|| format!("creating {}", path.display()))?;
    f.write_all(bytes).with_context(|| format!("writing {}", path.display()))?;
    f.sync_all()?;
    Ok(())
}

pub fn router(routes_path: &Path, db: Option<&Path>, station: Station) -> anyhow::Result<Router> {
    let routes = Routes::load(routes_path)?;
    let dir = match db {
        Some(p) => directory(&Store::open_existing(p)?)?,
        None => Directory::default(),
    };
    Ok(Router::new(routes, station, dir))
}

fn directory(store: &Store) -> anyhow::Result<Directory> {
    let d = store.directory()?;
    Ok(Directory {
        areas: d.areas.into_iter().collect(),
        users: d.users.into_iter().collect(),
        wp_users: d.wp_users.into_iter().collect(),
        wp_bbs: d.wp_bbs.into_iter().collect(),
    })
}

pub fn kind(letter: Option<char>) -> anyhow::Result<Option<MessageType>> {
    letter
        .map(|c| {
            MessageType::from_letter(c).ok_or_else(|| anyhow::anyhow!("--type must be P, B, or T"))
        })
        .transpose()
}

pub fn simulate_one(router: &Router, input: &Input<'_>) {
    let r = router.route(input);
    for line in &r.trace {
        println!("  {line}");
    }
    println!("{}", outcome(&r.outcome));
}

fn outcome(o: &Outcome) -> String {
    match o {
        Outcome::Refused { by } => format!("REFUSED by {by}"),
        Outcome::Failed { reason } => format!("FAILED: {reason}"),
        Outcome::Delivered { filings, deliveries, .. } => {
            let mut s = String::from("file: ");
            if filings.is_empty() {
                s.push_str("nothing");
            }
            for (i, f) in filings.iter().enumerate() {
                let _ = write!(s, "{}{}", if i > 0 { ", " } else { "" }, f.area);
                if let Some(h) = &f.hold {
                    let _ = write!(s, " (held: {h})");
                }
            }
            s.push_str("; forward: ");
            if deliveries.is_empty() {
                s.push_str("none");
            }
            for (i, d) in deliveries.iter().enumerate() {
                let _ = write!(s, "{}{}", if i > 0 { ", " } else { "" }, d.queue);
                if let Some(to) = &d.to {
                    let _ = write!(s, " to {to}");
                }
                if let Some(h) = &d.held {
                    let _ = write!(s, " (held: {h})");
                }
            }
            s
        }
    }
}

/// Replays every stored message through the rules and compares the filing with
/// where the message actually is, and for mail that was queued for
/// forwarding, the queues too. The database is opened read-only and must
/// exist (F78). Returns false if anything differs, or if there was nothing
/// to compare (unless `allow_empty`): a rehearsal that compared nothing
/// proves nothing.
pub fn simulate_corpus(
    router: &Router,
    db: &Path,
    show: usize,
    allow_empty: bool,
) -> anyhow::Result<bool> {
    let store = Store::open_existing(db)?;
    let corpus = store.corpus()?;
    let left_out = store.corpus_left_out()?;
    let mut same = 0;
    let mut forwarding_compared = 0;
    let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut examples = Vec::new();
    for m in &corpus {
        let to = m.to_addr.clone().unwrap_or_default();
        let input = Input {
            to: &to,
            from: m.from_addr.as_deref(),
            kind: m.kind.and_then(MessageType::from_letter),
            received_from: None,
        };
        let r = router.route(&input);
        let mut expected: BTreeSet<String> = m.areas.iter().cloned().collect();
        let mut got: BTreeSet<String> = match &r.outcome {
            Outcome::Delivered { filings, .. } => filings.iter().map(|f| f.area.clone()).collect(),
            Outcome::Refused { .. } => ["(refused)".to_string()].into(),
            Outcome::Failed { .. } => ["(failed)".to_string()].into(),
        };
        // Where it was queued, too, when it was (imported JNOS mail never
        // is): matching areas alone don't show the forwarding is right.
        if !m.forwarded.is_empty() {
            forwarding_compared += 1;
            expected.extend(m.forwarded.iter().map(|q| format!("->{q}")));
            if let Outcome::Delivered { forward, .. } = &r.outcome {
                got.extend(forward.iter().map(|q| format!("->{q}")));
            }
        }
        if expected == got {
            same += 1;
            continue;
        }
        let key =
            (join(&expected), if got.is_empty() { "(forward only)".into() } else { join(&got) });
        groups.entry(key).or_default().push(to.clone());
        if examples.len() < show {
            examples.push((m.id, to, m.kind, r));
        }
    }

    let forward_only = corpus.iter().filter(|m| m.areas.is_empty()).count();
    println!(
        "replayed {} messages ({forward_only} forwarded only): {same} placed as stored, {} differ",
        corpus.len(),
        corpus.len() - same
    );
    println!(
        "forwarding compared for {forwarding_compared}; left out: {} killed everywhere, {} never \
         filed or queued (Sent uploads, White Pages updates)",
        left_out.killed, left_out.unfiled
    );
    if corpus.is_empty() && !allow_empty {
        println!("nothing was compared: check the database (or pass --allow-empty)");
        return Ok(false);
    }
    if !groups.is_empty() {
        println!("\ndifferences (JNOS area -> these rules), by count:");
        let mut list: Vec<_> = groups.into_iter().collect();
        list.sort_by_key(|g| std::cmp::Reverse(g.1.len()));
        for ((jnos, ours), tos) in &list {
            let sample: BTreeSet<&String> = tos.iter().collect();
            let sample: Vec<&str> = sample.into_iter().take(4).map(String::as_str).collect();
            println!("  {:>5}  {jnos} -> {ours}   e.g. {}", tos.len(), sample.join(", "));
        }
    }
    for (id, to, kind, r) in &examples {
        println!("\nmessage {id}: to {to} type {}", kind.map_or("-".to_string(), String::from));
        for line in &r.trace {
            println!("  {line}");
        }
        println!("  => {}", outcome(&r.outcome));
    }
    Ok(same == corpus.len())
}

fn join(s: &BTreeSet<String>) -> String {
    s.iter().cloned().collect::<Vec<_>>().join("+")
}
