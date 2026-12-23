//! The drain report: what a JNOS directory still owes, read without changing
//! anything, so a cutover can compare what was seen before JNOS stopped with
//! the stopped snapshot.
//!
//! Three kinds of finding, kept apart:
//! - **SMTP**: each recipient of each job in `mqueue/`. JNOS writes a job as
//!   `NNN.wrk` (the host it goes to, the envelope sender, then one recipient
//!   a line; a bare name is a local user) and `NNN.txt` (the message), with
//!   the counter in `sequence.seq`, as its own binary was seen to on
//!   2026-12-23. A job still in the queue is owed to every recipient it names.
//! - **Packet**: by JNOS's own `forward.bbs`, each message in an area it
//!   forwards to a partner that has no `X-Forwarded-To` mark for that
//!   partner. Held, loop, and already-in-its-path messages are listed apart.
//! - **Candidates**: with ferrite's routes (a closure from the caller), what
//!   they would send a partner that JNOS's rules wouldn't. A candidate isn't
//!   an obligation: a partner added today matches years of archive.
//!
//! Coverage is the point: a missing, unreadable, or unrecognized input is a
//! gap, and any gap makes the result incomplete, however few findings it has.
//! No bodies, subjects, or credentials are read into it; addresses and
//! Message-IDs are, so the output is evidence to keep access-restricted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use ferrite_core::Callsign;
use serde::{Deserialize, Serialize};

use crate::{find, headers, mbox};

/// The version of the saved inventory's layout.
pub const FORMAT: u32 = 1;

/// What a run found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub format: u32,
    pub source: String,
    /// SHA-256 over every input read, by name and content: the same
    /// snapshot gives the same value.
    pub snapshot: String,
    /// When this ran, UTC.
    pub taken_at: String,
    /// The cutoff the operator gave (when intake closed or JNOS stopped).
    pub cutoff: Option<String>,
    /// What the candidates were routed by (the caller's description), or
    /// `None` for no candidates.
    pub routing: Option<String>,
    /// The most recently modified input, and when.
    pub newest_input: Option<(String, String)>,
    pub sources: Vec<Source>,
    /// Why the result is incomplete; empty when every input was read.
    pub gaps: Vec<String>,
    pub smtp: Vec<SmtpItem>,
    pub smtp_problems: Vec<SmtpProblem>,
    pub partners: Vec<PartnerAreas>,
    pub packet: Vec<PacketItem>,
    pub candidates: Vec<PacketItem>,
    /// Messages ferrite's routes refused or couldn't route (not candidates).
    pub unroutable: usize,
}

impl Inventory {
    /// Whether every expected input was found and read.
    pub fn complete(&self) -> bool {
        self.gaps.is_empty()
    }

    /// Whether the source `name` was found and read (or found empty).
    fn was_read(&self, name: &str) -> bool {
        self.sources.iter().any(|s| s.name == name && matches!(s.state.as_str(), "read" | "empty"))
    }
}

/// An input and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub name: String,
    /// `read`, `empty`, `missing`, or `unreadable`.
    pub state: String,
    pub files: usize,
    /// Not every station has it (its absence isn't a gap).
    pub optional: bool,
}

/// One recipient JNOS's SMTP queue still holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpItem {
    /// Stable across runs: the message's content and the recipient.
    pub key: String,
    pub job: String,
    pub host: String,
    pub sender: String,
    pub recipient: String,
    /// The message, if its data file is there.
    pub data: Option<Payload>,
    /// When the work file was last written, UTC.
    pub queued_at: Option<String>,
}

/// A job's data file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    pub file: String,
    pub bytes: u64,
    pub sha256: String,
    pub message_id: Option<String>,
}

/// A queue file that doesn't make a whole job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpProblem {
    pub key: String,
    pub file: String,
    pub problem: String,
}

/// A partner's areas by `forward.bbs`, and how many of their messages are
/// already marked sent to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartnerAreas {
    pub partner: String,
    pub areas: Vec<String>,
    /// Listed, with no area file: nothing waiting there.
    pub no_file: Vec<String>,
    pub marked: usize,
}

/// A message a partner hasn't been marked as having.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketItem {
    /// Stable across runs: the partner and the message's content.
    pub key: String,
    pub partner: String,
    /// `outstanding`, `held (reason)`, `loop`, `in its path` (the partner's
    /// call is in its R: lines), or for a candidate `candidate`.
    pub state: String,
    pub bid: Option<String>,
    pub kind: Option<String>,
    pub to: Option<String>,
    pub from: Option<String>,
    /// Where it is: `mail/tech.txt#12`, one for each area it's in.
    pub records: Vec<String>,
    pub sha256: String,
    /// The partners it's marked as sent to.
    pub forwarded_to: Vec<String>,
    pub flags: Vec<String>,
}

/// The facts a message is routed by.
#[derive(Debug, Clone, Copy)]
pub struct Facts<'a> {
    pub to: &'a str,
    pub from: Option<&'a str>,
    pub kind: Option<char>,
}

/// Routes a message: the partner queues it goes to, or why it doesn't route.
pub type Route<'a> = &'a dyn Fn(&Facts<'_>) -> Result<Vec<String>, String>;

#[derive(Default)]
pub struct Options<'a> {
    pub cutoff: Option<jiff::Timestamp>,
    /// Ferrite's routes, for candidates, and a description of them.
    pub route: Option<(Route<'a>, String)>,
}

impl fmt::Debug for Options<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("cutoff", &self.cutoff)
            .field("route", &self.route.as_ref().map(|(_, d)| d))
            .finish()
    }
}

/// The SHA-256 of `bytes`, in hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, bytes);
    d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// One message in the area files: the same bytes in several areas are one.
struct Message {
    records: Vec<String>,
    areas: BTreeSet<String>,
    sha256: String,
    bid: Option<String>,
    /// Whether it has a Message-Id at all (one that isn't a BID is mail
    /// entered at this station).
    message_id: bool,
    kind: Option<char>,
    to: Option<String>,
    from: Option<String>,
    hold: Option<String>,
    forwarded: Vec<String>,
    path: Vec<String>,
}

/// The inputs read, for the snapshot identity and the cutoff check.
#[derive(Default)]
struct Inputs {
    files: Vec<(String, Vec<u8>, Option<jiff::Timestamp>)>,
}

impl Inputs {
    fn read(&mut self, dir: &Path, path: &Path) -> std::io::Result<Vec<u8>> {
        let bytes = std::fs::read(path)?;
        let modified = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| jiff::Timestamp::try_from(t).ok());
        self.files.push((relative(dir, path), bytes.clone(), modified));
        Ok(bytes)
    }
}

/// Reports what the JNOS directory `dir` still owes. Reads only.
pub fn outstanding(dir: &Path, opts: &Options<'_>) -> Inventory {
    let mut inv = Inventory {
        format: FORMAT,
        source: dir.display().to_string(),
        taken_at: utc(jiff::Timestamp::now()),
        cutoff: opts.cutoff.map(utc),
        routing: opts.route.as_ref().map(|(_, d)| d.clone()),
        ..Default::default()
    };
    let mut inputs = Inputs::default();

    let messages = read_areas(dir, &mut inv, &mut inputs);
    let by_area = {
        let mut m: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, msg) in messages.iter().enumerate() {
            for a in &msg.areas {
                m.entry(a.as_str()).or_default().push(i);
            }
        }
        m
    };
    let bid_conflicts = bid_conflicts(&messages);

    // Packet: JNOS's own forward.bbs.
    let partners = read_partners(dir, &mut inv, &mut inputs);
    let mut owed: BTreeSet<(String, String)> = BTreeSet::new();
    for (partner, areas) in &partners {
        let mut entry = PartnerAreas {
            partner: partner.clone(),
            areas: areas.clone(),
            no_file: Vec::new(),
            marked: 0,
        };
        let mut seen = BTreeSet::new();
        for a in areas {
            let Some(ids) = by_area.get(a.as_str()) else {
                entry.no_file.push(a.clone());
                continue;
            };
            for &i in ids {
                if !seen.insert(i) {
                    continue;
                }
                let m = &messages[i];
                if marked_for(m, partner) {
                    entry.marked += 1;
                    continue;
                }
                let state = match m.hold.as_deref() {
                    Some(h) if h.eq_ignore_ascii_case("loop") => "loop".to_string(),
                    Some(h) => format!("held ({h})"),
                    None if m.path.iter().any(|c| c == base(partner)) => "in its path".into(),
                    None => "outstanding".into(),
                };
                owed.insert((base(partner).to_string(), m.sha256.clone()));
                inv.packet.push(item(m, partner, state, &bid_conflicts));
            }
        }
        inv.partners.push(entry);
    }

    // Candidates: ferrite's routes, where JNOS's don't agree.
    if let Some((route, _)) = &opts.route {
        let mut routed: BTreeSet<(String, String)> = BTreeSet::new();
        for m in &messages {
            let Some(to) = m.to.as_deref() else { continue };
            let queues = match route(&Facts { to, from: m.from.as_deref(), kind: m.kind }) {
                Ok(q) => q,
                Err(_) => {
                    inv.unroutable += 1;
                    continue;
                }
            };
            for q in queues {
                let q = q.to_ascii_uppercase();
                let b = base(&q).to_string();
                routed.insert((b.clone(), m.sha256.clone()));
                if marked_for(m, &q)
                    || m.path.contains(&b)
                    || owed.contains(&(b.clone(), m.sha256.clone()))
                {
                    continue;
                }
                let mut c = item(m, &q, "candidate".into(), &bid_conflicts);
                if let Some(h) = &m.hold {
                    c.flags.push(format!("held in JNOS ({h})"));
                }
                inv.candidates.push(c);
            }
        }
        for p in &mut inv.packet {
            if !routed.contains(&(base(&p.partner).to_string(), p.sha256.clone())) {
                p.flags.push(format!("ferrite's routes don't send this to {}", p.partner));
            }
        }
    }

    read_mqueue(dir, &mut inv, &mut inputs);
    read_rqueue(dir, &mut inv, &mut inputs);

    // The snapshot's identity, its newest input, and anything changed
    // after the cutoff.
    inputs.files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Vec::new();
    for (name, bytes, modified) in &inputs.files {
        all.extend_from_slice(name.as_bytes());
        all.push(0);
        all.extend_from_slice(bytes.len().to_string().as_bytes());
        all.push(0);
        all.extend_from_slice(bytes);
        if let (Some(cutoff), Some(at)) = (opts.cutoff, modified)
            && *at > cutoff
        {
            inv.gaps.push(format!(
                "{name} was modified at {} UTC, after the cutoff: the snapshot may not be final",
                utc(*at)
            ));
        }
    }
    inv.snapshot = sha256_hex(&all);
    inv.newest_input = inputs
        .files
        .iter()
        .filter_map(|(n, _, at)| at.map(|at| (n, at)))
        .max_by_key(|(_, at)| *at)
        .map(|(n, at)| (n.clone(), utc(at)));
    inv
}

fn read_areas(dir: &Path, inv: &mut Inventory, inputs: &mut Inputs) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    let mut by_sha: HashMap<String, usize> = HashMap::new();
    let Some(mail) = find(dir, "mail") else {
        inv.sources.push(source("mail/", "missing", 0, false));
        inv.gaps.push("no mail directory (mail/ or spool/mail/): no area was read".into());
        return messages;
    };
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&mail) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("txt"))
            .collect(),
        Err(e) => {
            inv.sources.push(source("mail/", "unreadable", 0, false));
            inv.gaps.push(format!("mail/: {e}"));
            return messages;
        }
    };
    files.sort();
    inv.sources.push(source(
        "mail/",
        if files.is_empty() { "empty" } else { "read" },
        files.len(),
        false,
    ));
    for path in files {
        let area = crate::stem(&path);
        let bytes = match inputs.read(dir, &path) {
            Ok(b) => b,
            Err(e) => {
                inv.gaps.push(format!("mail/{area}.txt: {e}"));
                continue;
            }
        };
        let splits = mbox::split(&bytes);
        if splits.preamble.iter().any(|b| !b.is_ascii_whitespace()) {
            inv.gaps.push(format!(
                "mail/{area}.txt: {} bytes before the first message weren't read as mail",
                splits.preamble.len()
            ));
        }
        for (n, s) in splits.messages.iter().enumerate() {
            let record = format!("mail/{area}.txt#{}", n + 1);
            let sha = sha256_hex(s.raw);
            if let Some(&i) = by_sha.get(&sha) {
                messages[i].records.push(record);
                messages[i].areas.insert(area.clone());
                continue;
            }
            let h = headers::Headers::parse(s.raw);
            let bid = h
                .get("Message-Id")
                .and_then(headers::bid_from_message_id)
                .map(|b| b.to_ascii_uppercase());
            let forwarded = h
                .get_all("X-Forwarded-To")
                .flat_map(|v| v.split([',', ' ']))
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_ascii_uppercase())
                .collect();
            by_sha.insert(sha.clone(), messages.len());
            messages.push(Message {
                records: vec![record],
                areas: BTreeSet::from([area.clone()]),
                sha256: sha,
                bid,
                message_id: h.get("Message-Id").is_some(),
                kind: h
                    .get("X-BBS-Msg-Type")
                    .and_then(|t| t.chars().next())
                    .map(|c| c.to_ascii_uppercase()),
                to: h.get("To").or_else(|| h.get("Apparently-To")).map(String::from),
                from: h.get("From").map(String::from),
                hold: h.get("X-BBS-Hold").map(String::from),
                forwarded,
                path: ferrite_core::message::rline_calls(s.raw),
            });
        }
    }
    messages
}

/// Each BID carried by more than one distinct message.
fn bid_conflicts(messages: &[Message]) -> BTreeMap<String, usize> {
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    for b in messages.iter().filter_map(|m| m.bid.clone()) {
        *count.entry(b).or_default() += 1;
    }
    count.retain(|_, n| *n > 1);
    count
}

/// The partners in `forward.bbs` and the areas each is sent, as JNOS reads
/// the file: blocks between `---` lines, the call first, then (with more
/// than one word) the connect line, then area names.
fn read_partners(
    dir: &Path,
    inv: &mut Inventory,
    inputs: &mut Inputs,
) -> Vec<(String, Vec<String>)> {
    let Some(path) = find(dir, "forward.bbs") else {
        inv.sources.push(source("forward.bbs", "missing", 0, false));
        inv.gaps.push("no forward.bbs: what JNOS owes its partners can't be listed".into());
        return Vec::new();
    };
    let text: String = match inputs.read(dir, &path) {
        // A line at a time: UTF-8, or Latin-1 for a line that isn't.
        Ok(bytes) => bytes.split_inclusive(|&b| b == b'\n').map(headers::decode).collect(),
        Err(e) => {
            inv.sources.push(source("forward.bbs", "unreadable", 0, false));
            inv.gaps.push(format!("forward.bbs: {e}"));
            return Vec::new();
        }
    };
    let mut blocks: Vec<Vec<(usize, &str)>> = vec![Vec::new()];
    for (n, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t == "---" {
            blocks.push(Vec::new());
        } else if let Some(b) = blocks.last_mut() {
            b.push((n + 1, t));
        }
    }
    let mut partners = Vec::new();
    for b in blocks.into_iter().filter(|b| !b.is_empty()) {
        let (n, head) = b[0];
        let call = head.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
        if call.parse::<Callsign>().is_err() {
            inv.gaps.push(format!(
                "forward.bbs:{n}: partner {call:?} isn't a callsign; its block wasn't read"
            ));
            continue;
        }
        let mut areas = Vec::new();
        for (i, (_, line)) in b.iter().enumerate().skip(1) {
            if i == 1 && line.split_whitespace().count() > 1 {
                continue;
            }
            areas.extend(line.split_whitespace().map(str::to_ascii_lowercase));
        }
        partners.push((call, areas));
    }
    inv.sources.push(source("forward.bbs", "read", 1, false));
    partners
}

/// JNOS's outgoing SMTP queue.
fn read_mqueue(dir: &Path, inv: &mut Inventory, inputs: &mut Inputs) {
    let Some(q) = find(dir, "mqueue") else {
        inv.sources.push(source("mqueue/", "missing", 0, false));
        inv.gaps.push(
            "no mqueue directory (mqueue/ or spool/mqueue/): the SMTP queue wasn't read; an empty \
             queue is an empty directory"
                .into(),
        );
        return;
    };
    let names = match list(&q) {
        Ok(n) => n,
        Err(e) => {
            inv.sources.push(source("mqueue/", "unreadable", 0, false));
            inv.gaps.push(format!("mqueue/: {e}"));
            return;
        }
    };
    let mut jobs: BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();
    for (name, path, is_file) in &names {
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name.as_str(), ""));
        match (is_file, ext) {
            (true, "wrk") => jobs.entry(stem.to_string()).or_default().0 = Some(path.clone()),
            (true, "txt") => jobs.entry(stem.to_string()).or_default().1 = Some(path.clone()),
            (true, "seq") if name == "sequence.seq" => {}
            (true, "lck") => inv.gaps.push(format!(
                "mqueue/{name}: a lock file: JNOS was running, or stopped in the middle of a job"
            )),
            _ => inv.gaps.push(format!("mqueue/{name}: not a queue file this report knows")),
        }
    }
    inv.sources.push(source(
        "mqueue/",
        if names.is_empty() { "empty" } else { "read" },
        names.len(),
        false,
    ));
    for (job, (wrk, txt)) in jobs {
        let data = match &txt {
            Some(p) => match inputs.read(dir, p) {
                Ok(bytes) => Some(Payload {
                    file: relative(dir, p),
                    bytes: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                    message_id: headers::Headers::parse(&bytes).get("Message-Id").map(String::from),
                }),
                Err(e) => {
                    inv.gaps.push(format!("{}: {e}", relative(dir, p)));
                    None
                }
            },
            None => None,
        };
        let Some(wrk) = wrk else {
            let file = txt.as_deref().map(|p| relative(dir, p)).unwrap_or_default();
            inv.smtp_problems.push(SmtpProblem {
                key: format!(
                    "smtp-orphan:{}",
                    data.as_ref().map_or(file.clone(), |d| d.sha256.clone())
                ),
                file,
                problem:
                    "data without a work file: JNOS won't send it; who it was for isn't recorded"
                        .into(),
            });
            continue;
        };
        let file = relative(dir, &wrk);
        let text = match inputs.read(dir, &wrk) {
            Ok(b) => headers::decode(&b),
            Err(e) => {
                inv.gaps.push(format!("{file}: {e}"));
                continue;
            }
        };
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let recipients: Vec<&str> =
            lines.iter().skip(2).copied().filter(|l| !l.is_empty()).collect();
        if lines.first().is_none_or(|h| h.is_empty()) || recipients.is_empty() {
            inv.gaps.push(format!(
                "{file}: not understood as a work file (host, sender, then recipients)"
            ));
            inv.smtp_problems.push(SmtpProblem {
                key: format!("smtp-unread:{job}"),
                file,
                problem: "work file not understood".into(),
            });
            continue;
        }
        if data.is_none() {
            inv.smtp_problems.push(SmtpProblem {
                key: format!("smtp-nodata:{job}"),
                file: file.clone(),
                problem: "work file without data: the message itself is missing".into(),
            });
        }
        let queued_at = std::fs::metadata(&wrk)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| jiff::Timestamp::try_from(t).ok())
            .map(utc);
        for r in recipients {
            let what = data.as_ref().map_or_else(|| format!("job {job}"), |d| d.sha256.clone());
            inv.smtp.push(SmtpItem {
                key: format!("smtp:{what}:{}", r.to_ascii_lowercase()),
                job: job.clone(),
                host: lines[0].to_string(),
                sender: lines.get(1).copied().unwrap_or_default().to_string(),
                recipient: r.to_string(),
                data: data.clone(),
                queued_at: queued_at.clone(),
            });
        }
    }
}

/// JNOS's queue of received mail not yet delivered (not every station has
/// one). Its format isn't known here, so anything in it is a gap.
fn read_rqueue(dir: &Path, inv: &mut Inventory, inputs: &mut Inputs) {
    let Some(q) = find(dir, "rqueue") else {
        inv.sources.push(source("rqueue/", "missing", 0, true));
        return;
    };
    match list(&q) {
        Ok(names) => {
            inv.sources.push(source(
                "rqueue/",
                if names.is_empty() { "empty" } else { "read" },
                names.len(),
                true,
            ));
            for (name, path, is_file) in names {
                if is_file {
                    let _ = inputs.read(dir, &path);
                }
                inv.gaps.push(format!(
                    "rqueue/{name}: received mail JNOS hadn't delivered; this report doesn't read \
                     that queue, so check it by hand"
                ));
            }
        }
        Err(e) => {
            inv.sources.push(source("rqueue/", "unreadable", 0, true));
            inv.gaps.push(format!("rqueue/: {e}"));
        }
    }
}

/// A directory's entries, in name order: name, path, and whether it's a file.
fn list(dir: &Path) -> std::io::Result<Vec<(String, PathBuf, bool)>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let is_file = e.file_type()?.is_file();
        out.push((e.file_name().to_string_lossy().into_owned(), e.path(), is_file));
    }
    out.sort();
    Ok(out)
}

fn item(
    m: &Message,
    partner: &str,
    state: String,
    conflicts: &BTreeMap<String, usize>,
) -> PacketItem {
    let mut flags = Vec::new();
    match &m.bid {
        // Seen with the station's JNOS (2026-12-23): mail entered there has
        // `<number@host>`, and the BID it's forwarded under is made then and
        // kept nowhere in the directory.
        None if m.message_id => flags.push(
            "its Message-Id isn't a BID: JNOS gives mail entered here one when it forwards it,              and records it nowhere, so a partner may hold it under a BID unknown here"
                .into(),
        ),
        None => flags.push("no BID: a partner can't tell it from a copy it has".into()),
        Some(b) if conflicts.contains_key(b) => {
            flags.push(format!("BID {b} is also on {} other message(s)", conflicts[b] - 1))
        }
        Some(_) => {}
    }
    for f in m.forwarded.iter().filter(|f| f.parse::<Callsign>().is_err()) {
        flags.push(format!(
            "forwarding mark {f:?} isn't a callsign: which partner it means is unclear"
        ));
    }
    PacketItem {
        key: format!("pkt:{}:{}", base(partner), m.sha256),
        partner: partner.to_ascii_uppercase(),
        state,
        bid: m.bid.clone(),
        kind: m.kind.map(String::from),
        to: m.to.clone(),
        from: m.from.clone(),
        records: m.records.clone(),
        sha256: m.sha256.clone(),
        forwarded_to: m.forwarded.clone(),
        flags,
    }
}

/// Whether `m` is marked as sent to `partner`, by base call.
fn marked_for(m: &Message, partner: &str) -> bool {
    m.forwarded.iter().any(|f| base(f) == base(partner))
}

/// A call without its SSID, upper case.
fn base(call: &str) -> &str {
    call.split('-').next().unwrap_or(call)
}

fn source(name: &str, state: &str, files: usize, optional: bool) -> Source {
    Source { name: name.into(), state: state.into(), files, optional }
}

fn relative(dir: &Path, p: &Path) -> String {
    p.strip_prefix(dir).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn utc(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// What changed between two runs (before the stop, and the stopped
/// snapshot), by each finding's key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub kept: usize,
    pub sources: Vec<String>,
}

/// What changed from `before` to `now`.
pub fn compare(before: &Inventory, now: &Inventory) -> Changes {
    let keys = |i: &Inventory| -> BTreeMap<String, String> {
        let mut k = BTreeMap::new();
        for s in &i.smtp {
            k.insert(s.key.clone(), format!("SMTP job {} to {}", s.job, s.recipient));
        }
        for p in &i.smtp_problems {
            k.insert(p.key.clone(), format!("SMTP {}: {}", p.file, p.problem));
        }
        for p in &i.packet {
            k.insert(
                p.key.clone(),
                format!("{} {} ({}) {}", p.partner, p.state, describe(p), p.records.join(" ")),
            );
        }
        for p in &i.candidates {
            k.insert(
                format!("cand:{}", p.key),
                format!("candidate {} ({}) {}", p.partner, describe(p), p.records.join(" ")),
            );
        }
        k
    };
    let (b, n) = (keys(before), keys(now));
    let mut c = Changes {
        added: n.iter().filter(|(k, _)| !b.contains_key(*k)).map(|(_, v)| v.clone()).collect(),
        removed: b.iter().filter(|(k, _)| !n.contains_key(*k)).map(|(_, v)| v.clone()).collect(),
        kept: n.keys().filter(|k| b.contains_key(*k)).count(),
        sources: Vec::new(),
    };
    for s in &now.sources {
        match before.sources.iter().find(|o| o.name == s.name) {
            Some(o) if o.state != s.state || o.files != s.files => c.sources.push(format!(
                "{}: {} ({} files) then, {} ({} files) now",
                s.name, o.state, o.files, s.state, s.files
            )),
            Some(_) => {}
            None => c.sources.push(format!("{}: not reported then, {} now", s.name, s.state)),
        }
    }
    if before.routing != now.routing {
        c.sources.push("the routes used for candidates changed".into());
    }
    c
}

fn describe(p: &PacketItem) -> String {
    p.bid.clone().unwrap_or_else(|| format!("no BID, sha256 {}", &p.sha256[..12]))
}

impl fmt::Display for Inventory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.render(f, usize::MAX)
    }
}

impl Inventory {
    /// The report, with at most `show` candidates listed for each partner
    /// (all are counted, and all are in the saved inventory).
    pub fn render(&self, f: &mut impl fmt::Write, show: usize) -> fmt::Result {
        writeln!(
            f,
            "Outstanding mail in {} (read only; keep this access-restricted)",
            self.source
        )?;
        writeln!(f, "snapshot   {}", self.snapshot)?;
        if let Some((name, at)) = &self.newest_input {
            writeln!(f, "newest     {name}, modified {at}")?;
        }
        writeln!(f, "taken      {}", self.taken_at)?;
        writeln!(f, "cutoff     {}", self.cutoff.as_deref().unwrap_or("not given"))?;
        writeln!(f, "routing    {}", self.routing.as_deref().unwrap_or("none: no candidates"))?;
        writeln!(f)?;
        for s in &self.sources {
            let opt = if s.optional { " (optional)" } else { "" };
            let files = if s.files == 1 { "1 file".into() } else { format!("{} files", s.files) };
            writeln!(f, "  {:<12} {}{opt}, {files}", s.name, s.state)?;
        }
        writeln!(f)?;
        if self.complete() {
            writeln!(f, "COVERAGE   complete: every expected input was found and read")?;
        } else {
            writeln!(
                f,
                "COVERAGE   INCOMPLETE ({}): this result can't show the drain is done",
                self.gaps.len()
            )?;
            for g in &self.gaps {
                writeln!(f, "  - {g}")?;
            }
        }
        writeln!(f)?;

        let jobs: BTreeSet<&str> = self.smtp.iter().map(|s| s.job.as_str()).collect();
        if self.was_read("mqueue/") {
            writeln!(
                f,
                "SMTP, owed by JNOS's queue: {} recipients in {} jobs",
                self.smtp.len(),
                jobs.len()
            )?;
        } else {
            writeln!(f, "SMTP: JNOS's queue wasn't read, so what it owes is unknown")?;
        }
        for s in &self.smtp {
            let data = match &s.data {
                Some(d) => format!(
                    "{} bytes, Message-Id {}",
                    d.bytes,
                    d.message_id.as_deref().unwrap_or("none")
                ),
                None => "NO DATA FILE".into(),
            };
            writeln!(
                f,
                "  job {:<6} to {:<30} via {} from {} ({data}; queued {})",
                s.job,
                s.recipient,
                s.host,
                s.sender,
                s.queued_at.as_deref().unwrap_or("?")
            )?;
        }
        for p in &self.smtp_problems {
            writeln!(f, "  PROBLEM {}: {}", p.file, p.problem)?;
        }
        writeln!(
            f,
            "  (JNOS drops a job once any recipient is accepted: one deferred in that same \
             session is in neither the queue nor its log)"
        )?;
        writeln!(f)?;

        if self.was_read("forward.bbs") {
            writeln!(f, "Packet, owed by JNOS's forward.bbs:")?;
        } else {
            writeln!(
                f,
                "Packet: forward.bbs wasn't read, so what JNOS owes its partners is unknown"
            )?;
        }
        for p in &self.partners {
            let items: Vec<&PacketItem> =
                self.packet.iter().filter(|i| i.partner == p.partner).collect();
            let mut states: BTreeMap<&str, usize> = BTreeMap::new();
            for i in &items {
                *states.entry(state_class(&i.state)).or_default() += 1;
            }
            let states: Vec<String> = states.iter().map(|(s, n)| format!("{n} {s}")).collect();
            writeln!(
                f,
                "  {}: {} areas ({} with no file), {} marked sent, not marked: {}",
                p.partner,
                p.areas.len(),
                p.no_file.len(),
                p.marked,
                if states.is_empty() { "none".into() } else { states.join(", ") }
            )?;
            for i in items {
                line(f, i)?;
            }
        }
        writeln!(f)?;

        if self.routing.is_some() {
            writeln!(
                f,
                "Candidates, ferrite's routes but not JNOS's: {} (not obligations: decide each; \
                 {} messages didn't route)",
                self.candidates.len(),
                self.unroutable
            )?;
            let mut by_partner: BTreeMap<&str, Vec<&PacketItem>> = BTreeMap::new();
            for c in &self.candidates {
                by_partner.entry(c.partner.as_str()).or_default().push(c);
            }
            for (partner, list) in by_partner {
                let mut areas: BTreeMap<String, usize> = BTreeMap::new();
                for c in &list {
                    for r in &c.records {
                        let a = r.trim_start_matches("mail/").split(".txt").next().unwrap_or(r);
                        *areas.entry(a.to_string()).or_default() += 1;
                    }
                }
                let areas: Vec<String> = areas.iter().map(|(a, n)| format!("{a} {n}")).collect();
                writeln!(f, "  {partner}: {} ({})", list.len(), areas.join(", "))?;
                for c in list.iter().take(show) {
                    line(f, c)?;
                }
                if list.len() > show {
                    writeln!(
                        f,
                        "    ... and {} more (all in the saved inventory)",
                        list.len() - show
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn state_class(s: &str) -> &str {
    if s.starts_with("held") { "held" } else { s }
}

fn line(f: &mut impl fmt::Write, i: &PacketItem) -> fmt::Result {
    writeln!(
        f,
        "    {:<12} {:<14} {} to {} {}",
        i.state,
        i.bid.as_deref().unwrap_or("(no BID)"),
        i.kind.as_deref().unwrap_or("?"),
        i.to.as_deref().unwrap_or("?"),
        i.records.join(" ")
    )?;
    for fl in &i.flags {
        writeln!(f, "      ! {fl}")?;
    }
    Ok(())
}

impl fmt::Display for Changes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Since the earlier run: {} added, {} gone, {} unchanged",
            self.added.len(),
            self.removed.len(),
            self.kept
        )?;
        for s in &self.sources {
            writeln!(f, "  source  {s}")?;
        }
        for a in &self.added {
            writeln!(f, "  added   {a}")?;
        }
        for r in &self.removed {
            writeln!(f, "  gone    {r}")?;
        }
        if !self.added.is_empty() || !self.removed.is_empty() || !self.sources.is_empty() {
            writeln!(f, "Explain each change (sent? arrived? moved?) before anything is sent.")?;
        }
        Ok(())
    }
}
