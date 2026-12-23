//! The drain report: what a JNOS directory still owes, read without changing
//! anything, so a cutover can compare runs before the drain, before the
//! stop, and on the stopped snapshot.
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
//!   A missing mark is a reason to look, not proof it was never sent.
//! - **Candidates**: with ferrite's routes (a closure from the caller), what
//!   they would send a partner that JNOS's rules wouldn't. A candidate isn't
//!   an obligation: a partner added today matches years of archive.
//!
//! It runs in two steps. [`read`] reads every input once: the area files,
//! `forward.bbs`, the queues, and what routing needs (`areas`, `users.dat`,
//! White Pages), each counted in the snapshot's identity and checked against
//! the cutoff. [`Snapshot::report`] then works only from what was read.
//! Messages are identified as the import identifies them (`identity.rs`).
//!
//! Coverage is the point: a missing, unreadable, ambiguous, or unrecognized
//! input is a gap, and any gap makes the result incomplete, however few
//! findings it has. No bodies, subjects, or credentials are kept; addresses
//! and Message-IDs are, so the output is evidence to keep access-restricted.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use ferrite_core::Callsign;
use serde::{Deserialize, Serialize};

use crate::{JnosDirectory, Located, files, headers, identity, locate, mbox};

/// The version of the saved inventory's layout.
pub const FORMAT: u32 = 2;

/// What a run found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub format: u32,
    pub source: String,
    /// SHA-256 over every input read (name, size, digest) and every source's
    /// presence: the same snapshot gives the same value.
    pub snapshot: String,
    /// How many files went into it.
    pub inputs: usize,
    /// When this ran, UTC.
    pub taken_at: String,
    /// The cutoff the operator gave (when intake closed or JNOS stopped).
    pub cutoff: Option<String>,
    /// What the candidates were routed by (outside the JNOS snapshot), or
    /// `None`: candidates weren't checked.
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
    /// Where it was found, relative to the directory.
    pub path: Option<String>,
    /// `read`, `empty`, `missing`, `ambiguous`, or `unreadable`.
    pub state: String,
    pub files: usize,
    /// Not every station has it (its absence isn't a gap).
    pub optional: bool,
}

/// One recipient JNOS's SMTP queue still holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpItem {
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
    pub file: String,
    pub sha256: Option<String>,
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
    pub partner: String,
    /// `outstanding`, `held (reason)`, `loop`, `in its path` (the partner's
    /// call is in its R: lines), or for a candidate `candidate`.
    pub state: String,
    /// The BID the import gives it (none if its Message-Id has none, it
    /// isn't valid, or an earlier message has it).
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

/// [`read`] then [`Snapshot::report`].
pub fn outstanding(dir: &Path, opts: &Options<'_>) -> Inventory {
    read(dir, opts.cutoff).report(opts.route.as_ref().map(|(r, d)| (*r, d.clone())))
}

/// Everything the report uses, read once.
pub struct Snapshot {
    inv: Inventory,
    /// Each area file: its name and bytes, in name order.
    areas: Vec<(String, Vec<u8>)>,
    partners: Vec<(String, Vec<String>)>,
    directory: JnosDirectory,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot").field("snapshot", &self.inv.snapshot).finish()
    }
}

/// A file read, for the snapshot's identity and the cutoff.
struct Input {
    name: String,
    bytes: usize,
    sha256: String,
    modified: Option<jiff::Timestamp>,
}

struct Reader<'a> {
    dir: &'a Path,
    inv: Inventory,
    inputs: Vec<Input>,
}

impl Reader<'_> {
    /// Reads a file, counting it as an input.
    fn read(&mut self, path: &Path) -> std::io::Result<Vec<u8>> {
        let bytes = std::fs::read(path)?;
        self.note(path, &bytes);
        Ok(bytes)
    }

    fn note(&mut self, path: &Path, bytes: &[u8]) {
        self.inputs.push(Input {
            name: relative(self.dir, path),
            bytes: bytes.len(),
            sha256: sha256_hex(bytes),
            modified: modified(path),
        });
    }

    /// Finds a source, at the top level or under `spool/`. Both is a gap:
    /// which one JNOS uses isn't known here, and merging them could hide or
    /// invent mail.
    fn locate(&mut self, name: &str, label: &str, optional: bool) -> Option<PathBuf> {
        match locate(self.dir, name) {
            Located::At(p) => Some(p),
            Located::Missing => {
                self.source(label, None, "missing", 0, optional);
                None
            }
            Located::Both(a, b) => {
                self.source(label, None, "ambiguous", 0, optional);
                self.inv.gaps.push(format!(
                    "both {} and {} exist: which one JNOS uses isn't known here, so neither \
                     was read (run it on a copy with only that one)",
                    relative(self.dir, &a),
                    relative(self.dir, &b)
                ));
                None
            }
        }
    }

    /// Whether `label` was found missing (not ambiguous).
    fn missing(&self, label: &str) -> bool {
        self.inv.sources.iter().any(|s| s.name == label && s.state == "missing")
    }

    fn source(
        &mut self,
        name: &str,
        path: Option<&Path>,
        state: &str,
        files: usize,
        optional: bool,
    ) {
        let path = path.map(|p| relative(self.dir, p));
        self.inv.sources.push(Source {
            name: name.into(),
            path,
            state: state.into(),
            files,
            optional,
        });
    }

    /// A text file a line at a time (UTF-8, or Latin-1 for a line that
    /// isn't), if it's there; a missing optional file is nothing.
    fn optional_text(&mut self, name: &str) -> Option<String> {
        let path = self.locate(name, name, true)?;
        match self.read(&path) {
            Ok(bytes) => {
                self.source(name, Some(&path), "read", 1, true);
                Some(bytes.split_inclusive(|&b| b == b'\n').map(headers::decode).collect())
            }
            Err(e) => {
                self.source(name, Some(&path), "unreadable", 0, true);
                self.inv.gaps.push(format!("{}: {e}", relative(self.dir, &path)));
                None
            }
        }
    }
}

/// Reads everything the report uses from the JNOS directory `dir`. Reads
/// only. `cutoff`: an input modified after it, or whose time can't be read,
/// is a gap.
pub fn read(dir: &Path, cutoff: Option<jiff::Timestamp>) -> Snapshot {
    let mut r = Reader {
        dir,
        inv: Inventory {
            format: FORMAT,
            source: dir.display().to_string(),
            taken_at: utc(jiff::Timestamp::now()),
            cutoff: cutoff.map(utc),
            ..Default::default()
        },
        inputs: Vec::new(),
    };
    let mut dirs: Vec<PathBuf> = Vec::new();

    let areas = read_areas(&mut r, &mut dirs);
    let partners = read_partners(&mut r);
    read_mqueue(&mut r, &mut dirs);
    read_rqueue(&mut r, &mut dirs);

    // What routing needs, from the same snapshot.
    let mut directory = JnosDirectory::default();
    directory.areas.extend(areas.iter().map(|(a, _)| a.clone()));
    if let Some(text) = r.optional_text("areas") {
        directory.areas.extend(files::parse_areas(&text).into_iter().map(|a| a.name));
    }
    for line in r.optional_text("users.dat").iter().flat_map(|t| t.lines()) {
        if let Some(u) = files::parse_user_line(line) {
            directory.users.insert(u.login.to_ascii_lowercase());
        }
    }
    for line in r.optional_text("wp/wpages").iter().flat_map(|t| t.lines()) {
        if let Some((call, bbs, _)) = files::parse_wp_user(line) {
            directory.wp_users.insert(call.to_ascii_lowercase(), bbs.to_ascii_lowercase());
        }
    }
    for line in r.optional_text("wp/wpagebbs").iter().flat_map(|t| t.lines()) {
        if let Some((call, hierarchy, _)) = files::parse_wp_bbs(line) {
            directory.wp_bbs.insert(call.to_ascii_lowercase(), hierarchy.to_ascii_lowercase());
        }
    }

    // The cutoff: every file read, and the directories (a file removed
    // after it changes its directory's time).
    if let Some(cutoff) = cutoff {
        let mut checked: Vec<(String, Option<jiff::Timestamp>)> =
            r.inputs.iter().map(|i| (i.name.clone(), i.modified)).collect();
        checked.extend(dirs.iter().map(|d| (format!("{}/", relative(dir, d)), modified(d))));
        for (name, at) in checked {
            match at {
                None => r.inv.gaps.push(format!(
                    "{name}: its modification time can't be read, so it can't be checked \
                     against the cutoff"
                )),
                Some(at) if at > cutoff => r.inv.gaps.push(format!(
                    "{name} was modified at {}, after the cutoff: the snapshot may not be final",
                    utc(at)
                )),
                Some(_) => {}
            }
        }
    }

    // The snapshot's identity: each file, and each source's presence.
    r.inputs.sort_by(|a, b| a.name.cmp(&b.name));
    let mut manifest = String::new();
    for i in &r.inputs {
        manifest.push_str(&format!("file {} {} {}\n", i.name, i.bytes, i.sha256));
    }
    for s in &r.inv.sources {
        manifest.push_str(&format!(
            "source {} {} {} {}\n",
            s.name,
            s.path.as_deref().unwrap_or("-"),
            s.state,
            s.files
        ));
    }
    r.inv.snapshot = sha256_hex(manifest.as_bytes());
    r.inv.inputs = r.inputs.len();
    r.inv.newest_input = r
        .inputs
        .iter()
        .filter_map(|i| i.modified.map(|at| (&i.name, at)))
        .max_by_key(|(_, at)| *at)
        .map(|(n, at)| (n.clone(), utc(at)));
    Snapshot { inv: r.inv, areas, partners, directory }
}

/// One message in the area files, as the import makes them.
struct Message {
    records: Vec<String>,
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
    flags: Vec<String>,
}

impl Snapshot {
    /// What routing needs to know of the station, from this snapshot.
    pub fn directory(&self) -> &JnosDirectory {
        &self.directory
    }

    /// The report, from what was read: candidates too if `route` is given.
    pub fn report(self, route: Option<(Route<'_>, String)>) -> Inventory {
        let Snapshot { mut inv, areas, partners, .. } = self;
        inv.routing = route.as_ref().map(|(_, d)| d.clone());
        let (messages, by_area) = messages(&areas);

        // Packet: JNOS's own forward.bbs. `of_item`: each item's message.
        let mut owed: HashSet<(String, usize)> = HashSet::new();
        let mut of_item: Vec<usize> = Vec::new();
        for (partner, listed) in &partners {
            let mut entry = PartnerAreas {
                partner: partner.clone(),
                areas: listed.clone(),
                no_file: Vec::new(),
                marked: 0,
            };
            let mut seen = BTreeSet::new();
            for a in listed {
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
                    owed.insert((base(partner).to_string(), i));
                    inv.packet.push(item(m, partner, state));
                    of_item.push(i);
                }
            }
            inv.partners.push(entry);
        }

        // Candidates: ferrite's routes, where JNOS's don't agree.
        if let Some((route, _)) = &route {
            let mut routed: HashSet<(String, usize)> = HashSet::new();
            for (i, m) in messages.iter().enumerate() {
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
                    routed.insert((b.clone(), i));
                    if marked_for(m, &q) || m.path.contains(&b) || owed.contains(&(b.clone(), i)) {
                        continue;
                    }
                    let mut c = item(m, &q, "candidate".into());
                    if let Some(h) = &m.hold {
                        c.flags.push(format!("held in JNOS ({h})"));
                    }
                    inv.candidates.push(c);
                }
            }
            for (p, &i) in inv.packet.iter_mut().zip(&of_item) {
                if !routed.contains(&(base(&p.partner).to_string(), i)) {
                    p.flags.push(format!("ferrite's routes don't send this to {}", p.partner));
                }
            }
        }
        inv
    }
}

/// The messages in the area files, identified as the import identifies
/// them, and which messages each area holds.
fn messages(areas: &[(String, Vec<u8>)]) -> (Vec<Message>, HashMap<&str, Vec<usize>>) {
    let splits: Vec<mbox::Splits<'_>> = areas.iter().map(|(_, b)| mbox::split(b)).collect();
    let hs: Vec<Vec<headers::Headers>> = splits
        .iter()
        .map(|s| s.messages.iter().map(|m| headers::Headers::parse(m.raw)).collect())
        .collect();
    let mut records = Vec::new();
    let mut names = Vec::new();
    for (file, s) in splits.iter().enumerate() {
        for (n, (m, h)) in s.messages.iter().zip(&hs[file]).enumerate() {
            records.push(identity::Record {
                file,
                envelope: m.envelope,
                raw: m.raw,
                message_id: h.get("Message-Id"),
            });
            names.push((file, n, format!("mail/{}.txt#{}", areas[file].0, n + 1)));
        }
    }
    let plan = identity::plan(&records);
    let mut messages: Vec<Message> = Vec::new();
    let mut of_record: Vec<usize> = Vec::with_capacity(plan.len());
    let mut by_area: HashMap<&str, Vec<usize>> = HashMap::new();
    for (k, p) in plan.iter().enumerate() {
        let (file, n, record) = &names[k];
        let i = match p.copy_of {
            Some(j) => {
                let i = of_record[j];
                messages[i].records.push(record.clone());
                i
            }
            None => {
                let h = &hs[*file][*n];
                let raw = splits[*file].messages[*n].raw;
                messages.push(Message {
                    records: vec![record.clone()],
                    sha256: sha256_hex(raw),
                    bid: p.bid.clone(),
                    message_id: h.get("Message-Id").is_some(),
                    kind: h
                        .get("X-BBS-Msg-Type")
                        .and_then(|t| t.chars().next())
                        .map(|c| c.to_ascii_uppercase()),
                    to: h.get("To").or_else(|| h.get("Apparently-To")).map(String::from),
                    from: h.get("From").map(String::from),
                    hold: h.get("X-BBS-Hold").map(String::from),
                    forwarded: h
                        .get_all("X-Forwarded-To")
                        .flat_map(|v| v.split([',', ' ']))
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(|v| v.to_ascii_uppercase())
                        .collect(),
                    path: ferrite_core::message::rline_calls(raw),
                    flags: Vec::new(),
                });
                messages.len() - 1
            }
        };
        of_record.push(i);
        let list = by_area.entry(areas[*file].0.as_str()).or_default();
        if list.last() != Some(&i) {
            list.push(i);
        }
        match &p.note {
            Some(identity::Note::InvalidBid { bid, error }) => messages[i].flags.push(format!(
                "{record}: BID {bid:?} in its Message-Id isn't valid ({error}): the import \
                 drops it"
            )),
            Some(identity::Note::Conflict { bid, by }) => {
                let first = &names[*by].2;
                messages[i].flags.push(format!(
                    "{record}: its BID {bid} is already on {first}: the import keeps this one \
                     without a BID"
                ));
                let j = of_record[*by];
                messages[j].flags.push(format!(
                    "its BID {bid} is also on {record}, which the import keeps without it"
                ));
            }
            None => {}
        }
    }
    (messages, by_area)
}

fn read_areas(r: &mut Reader<'_>, dirs: &mut Vec<PathBuf>) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let Some(mail) = r.locate("mail", "mail/", false) else {
        if r.missing("mail/") {
            r.inv.gaps.push("no mail directory (mail/ or spool/mail/): no area was read".into());
        }
        return out;
    };
    dirs.push(mail.clone());
    let entries = match list(&mail) {
        Ok(n) => n,
        Err(e) => {
            r.source("mail/", Some(&mail), "unreadable", 0, false);
            r.inv.gaps.push(format!("mail/: {e}"));
            return out;
        }
    };
    // Area files are `.txt`. Beside them JNOS keeps `.ind` (its index of an
    // area), `.usr` (a user's read state), and `.inf`, none of them mail.
    // Anything else could be mail this report doesn't read.
    let mut files = Vec::new();
    for (name, path, is_file) in entries {
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
        match (is_file, ext.as_str()) {
            (true, "txt") => files.push(path),
            (true, "ind" | "usr" | "inf") => {}
            (true, "lck") => r.inv.gaps.push(format!(
                "mail/{name}: a lock file: JNOS was running, or stopped with an area open"
            )),
            (false, _) => {
                r.inv.gaps.push(format!("mail/{name}: a directory: any areas in it weren't read"))
            }
            _ => r.inv.gaps.push(format!("mail/{name}: not an area file this report knows")),
        }
    }
    let state = if files.is_empty() { "empty" } else { "read" };
    r.source("mail/", Some(&mail), state, files.len(), false);
    for path in files {
        let area = crate::stem(&path);
        match r.read(&path) {
            Ok(bytes) => {
                let splits = mbox::split(&bytes);
                if splits.preamble.iter().any(|b| !b.is_ascii_whitespace()) {
                    r.inv.gaps.push(format!(
                        "mail/{area}.txt: {} bytes before the first message weren't read as mail",
                        splits.preamble.len()
                    ));
                }
                out.push((area, bytes));
            }
            Err(e) => r.inv.gaps.push(format!("mail/{area}.txt: {e}")),
        }
    }
    out
}

/// The partners in `forward.bbs` and the areas each is sent, as JNOS reads
/// the file: blocks between `---` lines, the call first, then (with more
/// than one word) the connect line, then area names.
fn read_partners(r: &mut Reader<'_>) -> Vec<(String, Vec<String>)> {
    let Some(path) = r.locate("forward.bbs", "forward.bbs", false) else {
        if r.missing("forward.bbs") {
            r.inv.gaps.push("no forward.bbs: what JNOS owes its partners can't be listed".into());
        }
        return Vec::new();
    };
    let text: String = match r.read(&path) {
        Ok(bytes) => bytes.split_inclusive(|&b| b == b'\n').map(headers::decode).collect(),
        Err(e) => {
            r.source("forward.bbs", Some(&path), "unreadable", 0, false);
            r.inv.gaps.push(format!("forward.bbs: {e}"));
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
            r.inv.gaps.push(format!(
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
    r.source("forward.bbs", Some(&path), "read", 1, false);
    partners
}

/// JNOS's outgoing SMTP queue.
fn read_mqueue(r: &mut Reader<'_>, dirs: &mut Vec<PathBuf>) {
    let Some(q) = r.locate("mqueue", "mqueue/", false) else {
        if r.missing("mqueue/") {
            r.inv.gaps.push(
                "no mqueue directory (mqueue/ or spool/mqueue/): the SMTP queue wasn't read; an \
                 empty queue is an empty directory"
                    .into(),
            );
        }
        return;
    };
    dirs.push(q.clone());
    let names = match list(&q) {
        Ok(n) => n,
        Err(e) => {
            r.source("mqueue/", Some(&q), "unreadable", 0, false);
            r.inv.gaps.push(format!("mqueue/: {e}"));
            return;
        }
    };
    let mut jobs: BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();
    for (name, path, is_file) in &names {
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name.as_str(), ""));
        match (is_file, ext) {
            (true, "wrk") => jobs.entry(stem.to_string()).or_default().0 = Some(path.clone()),
            (true, "txt") => jobs.entry(stem.to_string()).or_default().1 = Some(path.clone()),
            (true, "seq") if name == "sequence.seq" => match r.read(path) {
                Ok(_) => {}
                Err(e) => r.inv.gaps.push(format!("{}: {e}", relative(r.dir, path))),
            },
            (true, "lck") => r.inv.gaps.push(format!(
                "mqueue/{name}: a lock file: JNOS was running, or stopped in the middle of a job"
            )),
            _ => r.inv.gaps.push(format!("mqueue/{name}: not a queue file this report knows")),
        }
    }
    let state = if names.is_empty() { "empty" } else { "read" };
    r.source("mqueue/", Some(&q), state, names.len(), false);
    for (job, (wrk, txt)) in jobs {
        let data = match &txt {
            Some(p) => match r.read(p) {
                Ok(bytes) => Some(Payload {
                    file: relative(r.dir, p),
                    bytes: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                    message_id: headers::Headers::parse(&bytes).get("Message-Id").map(String::from),
                }),
                Err(e) => {
                    r.inv.gaps.push(format!("{}: {e}", relative(r.dir, p)));
                    None
                }
            },
            None => None,
        };
        let Some(wrk) = wrk else {
            let file = txt.as_deref().map(|p| relative(r.dir, p)).unwrap_or_default();
            r.inv.smtp_problems.push(SmtpProblem {
                file,
                sha256: data.as_ref().map(|d| d.sha256.clone()),
                problem:
                    "data without a work file: JNOS won't send it; who it was for isn't recorded"
                        .into(),
            });
            continue;
        };
        let file = relative(r.dir, &wrk);
        let text = match r.read(&wrk) {
            Ok(b) => headers::decode(&b),
            Err(e) => {
                r.inv.gaps.push(format!("{file}: {e}"));
                continue;
            }
        };
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let recipients: Vec<&str> =
            lines.iter().skip(2).copied().filter(|l| !l.is_empty()).collect();
        if lines.first().is_none_or(|h| h.is_empty()) || recipients.is_empty() {
            r.inv.gaps.push(format!(
                "{file}: not understood as a work file (host, sender, then recipients)"
            ));
            r.inv.smtp_problems.push(SmtpProblem {
                file,
                sha256: Some(sha256_hex(text.as_bytes())),
                problem: "work file not understood".into(),
            });
            continue;
        }
        if data.is_none() {
            r.inv.smtp_problems.push(SmtpProblem {
                file: file.clone(),
                sha256: None,
                problem: "work file without data: the message itself is missing".into(),
            });
        }
        let queued_at = modified(&wrk).map(utc);
        for rcpt in recipients {
            r.inv.smtp.push(SmtpItem {
                job: job.clone(),
                host: lines[0].to_string(),
                sender: lines.get(1).copied().unwrap_or_default().to_string(),
                recipient: rcpt.to_string(),
                data: data.clone(),
                queued_at: queued_at.clone(),
            });
        }
    }
}

/// JNOS's queue of received mail not yet delivered (not every station has
/// one). Its format isn't known here, so anything in it is a gap.
fn read_rqueue(r: &mut Reader<'_>, dirs: &mut Vec<PathBuf>) {
    let Some(q) = r.locate("rqueue", "rqueue/", true) else { return };
    dirs.push(q.clone());
    match list(&q) {
        Ok(names) => {
            let state = if names.is_empty() { "empty" } else { "read" };
            r.source("rqueue/", Some(&q), state, names.len(), true);
            for (name, path, is_file) in names {
                if is_file {
                    let _ = r.read(&path);
                }
                r.inv.gaps.push(format!(
                    "rqueue/{name}: received mail JNOS hadn't delivered; this report doesn't read \
                     that queue, so check it by hand"
                ));
            }
        }
        Err(e) => {
            r.source("rqueue/", Some(&q), "unreadable", 0, true);
            r.inv.gaps.push(format!("rqueue/: {e}"));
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

fn item(m: &Message, partner: &str, state: String) -> PacketItem {
    let mut flags = m.flags.clone();
    // Seen with the station's JNOS (2026-12-23): mail entered there has
    // `<number@host>`, and the BID it's forwarded under is made then and
    // kept nowhere in the directory.
    if m.bid.is_none() && m.flags.is_empty() {
        flags.push(if m.message_id {
            "its Message-Id isn't a BID: JNOS gives mail entered here one when it forwards it, \
             and records it nowhere, so a partner may hold it under a BID unknown here"
                .into()
        } else {
            "no BID: a partner can't tell it from a copy it has".into()
        });
    }
    for f in m.forwarded.iter().filter(|f| f.parse::<Callsign>().is_err()) {
        flags.push(format!(
            "forwarding mark {f:?} isn't a callsign: which partner it means is unclear"
        ));
    }
    PacketItem {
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

/// A call without its SSID.
fn base(call: &str) -> &str {
    call.split('-').next().unwrap_or(call)
}

fn modified(p: &Path) -> Option<jiff::Timestamp> {
    std::fs::metadata(p).ok()?.modified().ok().and_then(|t| jiff::Timestamp::try_from(t).ok())
}

fn relative(dir: &Path, p: &Path) -> String {
    p.strip_prefix(dir).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn utc(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// What changed between two runs, finding by finding. Each finding is
/// compared on everything that identifies it (an SMTP recipient by job,
/// host, envelope sender, recipient, and the message's digest), and
/// duplicates count: two identical jobs are two findings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub kept: usize,
    pub sources: Vec<String>,
    /// The inputs differ, but no finding does: something changed that the
    /// findings don't show.
    pub inputs_changed_only: bool,
}

/// Each finding of `i`, keyed on what identifies it, with a description.
fn findings(i: &Inventory) -> Vec<(String, String)> {
    let mut k = Vec::new();
    for s in &i.smtp {
        let sha = s.data.as_ref().map_or("no data", |d| d.sha256.as_str());
        k.push((
            format!("smtp\0{}\0{}\0{}\0{}\0{sha}", s.job, s.host, s.sender, s.recipient),
            format!(
                "SMTP job {} to {} via {} from {} (data {})",
                s.job,
                s.recipient,
                s.host,
                s.sender,
                &sha[..sha.len().min(12)]
            ),
        ));
    }
    for p in &i.smtp_problems {
        let sha = p.sha256.as_deref().unwrap_or("-");
        k.push((
            format!("problem\0{}\0{}\0{sha}", p.file, p.problem),
            format!("SMTP {}: {} ({})", p.file, p.problem, &sha[..sha.len().min(12)]),
        ));
    }
    for p in &i.packet {
        k.push((
            format!("packet\0{}\0{}\0{}", p.partner, p.state, p.sha256),
            format!("{} {} ({}) {}", p.partner, p.state, describe(p), p.records.join(" ")),
        ));
    }
    for p in &i.candidates {
        k.push((
            format!("candidate\0{}\0{}", p.partner, p.sha256),
            format!("candidate {} ({}) {}", p.partner, describe(p), p.records.join(" ")),
        ));
    }
    k
}

/// What changed from `before` to `now`.
pub fn compare(before: &Inventory, now: &Inventory) -> Changes {
    let count = |i: &Inventory| {
        let mut m: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for (key, desc) in findings(i) {
            m.entry(key).or_insert((desc, 0)).1 += 1;
        }
        m
    };
    let (b, n) = (count(before), count(now));
    let mut c = Changes::default();
    for (key, (desc, k)) in &n {
        let was = b.get(key).map_or(0, |(_, k)| *k);
        c.kept += was.min(*k);
        c.added.extend(std::iter::repeat_n(desc.clone(), k.saturating_sub(was)));
    }
    for (key, (desc, k)) in &b {
        let is = n.get(key).map_or(0, |(_, k)| *k);
        c.removed.extend(std::iter::repeat_n(desc.clone(), k.saturating_sub(is)));
    }
    for s in &now.sources {
        match before.sources.iter().find(|o| o.name == s.name) {
            Some(o) if o.state != s.state || o.files != s.files || o.path != s.path => {
                c.sources.push(format!(
                    "{}: {} at {} ({} files) then, {} at {} ({} files) now",
                    s.name,
                    o.state,
                    o.path.as_deref().unwrap_or("-"),
                    o.files,
                    s.state,
                    s.path.as_deref().unwrap_or("-"),
                    s.files
                ))
            }
            Some(_) => {}
            None => c.sources.push(format!("{}: not reported then, {} now", s.name, s.state)),
        }
    }
    if before.routing != now.routing {
        c.sources.push("the routes used for candidates changed".into());
    }
    c.inputs_changed_only =
        before.snapshot != now.snapshot && c.added.is_empty() && c.removed.is_empty();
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
        writeln!(f, "snapshot   {} ({} files)", self.snapshot, self.inputs)?;
        if let Some((name, at)) = &self.newest_input {
            writeln!(f, "newest     {name}, modified {at}")?;
        }
        writeln!(f, "taken      {}", self.taken_at)?;
        writeln!(f, "cutoff     {}", self.cutoff.as_deref().unwrap_or("not given"))?;
        writeln!(
            f,
            "routing    {}",
            self.routing.as_deref().unwrap_or("none: candidates not checked")
        )?;
        writeln!(f)?;
        for s in &self.sources {
            let opt = if s.optional { " (optional)" } else { "" };
            let files = if s.files == 1 { "1 file".into() } else { format!("{} files", s.files) };
            let at = s.path.as_deref().map(|p| format!(" at {p}")).unwrap_or_default();
            writeln!(f, "  {:<12} {}{opt}{at}, {files}", s.name, s.state)?;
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
            writeln!(
                f,
                "Packet, owed by JNOS's forward.bbs (a missing mark: look, don't assume):"
            )?;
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
        } else {
            writeln!(f, "Candidates: not checked (no routes)")?;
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
        if self.inputs_changed_only {
            writeln!(
                f,
                "  WARNING the inputs changed (another snapshot) but no finding did: find out \
                 what changed before relying on either run"
            )?;
        }
        if !self.added.is_empty() || !self.removed.is_empty() || !self.sources.is_empty() {
            writeln!(
                f,
                "Explain each change, each recipient on its own (sent? arrived? moved?), before \
                 anything is sent."
            )?;
        }
        Ok(())
    }
}
