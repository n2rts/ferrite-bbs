//! Every `tracing` call in the source follows `docs/logging.md`: its
//! message is a constant `component: what happened`, its first field an
//! `event` named for the same component, one event to one message, and its
//! fields are from the page's table (a list's only, by `Debug`). Each documented field
//! is used somewhere, so the table doesn't collect names nobody logs.
//! Spans too: a span's name must be one the page describes, and its fields
//! from the table.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A file as LF text, however the checkout ended its lines (Git on Windows
/// may write CRLF).
fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

/// The page's components, and its fields with their value column.
fn standard() -> (Vec<String>, BTreeMap<String, String>) {
    let doc = read(&root().join("docs/logging.md"));
    let start = doc.find("Components: ").expect("the components list") + "Components: ".len();
    let end = start + doc[start..].find("\n\n").unwrap();
    let components = doc[start..end]
        .split(',')
        .map(|c| c.trim().trim_end_matches('.').trim_start_matches("and ").trim_matches('`'))
        .map(String::from)
        .collect();
    let fields_at = doc.find("## Fields").expect("a Fields section");
    let mut fields = BTreeMap::new();
    for line in doc[fields_at..].lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() < 4 || !cells[1].starts_with('`') {
            continue;
        }
        let name = cells[1].trim_matches('`').to_string();
        assert!(fields.insert(name.clone(), cells[2].to_string()).is_none(), "{name} twice");
    }
    (components, fields)
}

/// The Rust files of every crate's `src`.
fn sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for c in std::fs::read_dir(root().join("crates")).unwrap() {
        let src = c.unwrap().path().join("src");
        if src.is_dir() {
            walk(&src, &mut out);
        }
    }
    out.sort();
    out
}

/// One `tracing::level!(...)` call: its line, and its arguments split at
/// the top level.
struct Call {
    line: usize,
    args: Vec<String>,
    /// A span (`info_span!`), whose first argument is its name.
    span: bool,
}

/// The calls in a file, skipping its `#[cfg(test)]` module (test code may
/// log what it likes).
fn calls(text: &str) -> Vec<Call> {
    let text = match text.find("#[cfg(test)]\nmod tests") {
        Some(i) => &text[..i],
        None => text,
    };
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    for level in ["trace", "debug", "info", "warn", "error"] {
        for span in [false, true] {
            let needle = if span {
                format!("tracing::{level}_span!(")
            } else {
                format!("tracing::{level}!(")
            };
            let mut from = 0;
            while let Some(i) = text[from..].find(&needle) {
                let start = from + i + needle.len();
                let (args, end) = split_args(bytes, start);
                out.push(Call { line: text[..start].matches('\n').count() + 1, args, span });
                from = end;
            }
        }
    }
    out.sort_by_key(|c| c.line);
    out
}

/// Splits from `start` (just inside the parenthesis) to the matching close,
/// at top-level commas, minding strings and nesting.
fn split_args(b: &[u8], start: usize) -> (Vec<String>, usize) {
    let (mut depth, mut i, mut cur, mut args) = (1usize, start, Vec::new(), Vec::new());
    let (mut in_str, mut esc) = (false, false);
    while i < b.len() {
        let c = b[i];
        i += 1;
        if in_str {
            cur.push(c);
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            b',' if depth == 1 => {
                args.push(String::from_utf8_lossy(&cur).trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    let last = String::from_utf8_lossy(&cur).trim().to_string();
    if !last.is_empty() {
        args.push(last);
    }
    (args, i)
}

/// A field argument's name and whether it's by `Debug`: `name = ?x`,
/// `?name`, `%name`, `name`.
fn field(arg: &str) -> Option<(String, bool)> {
    let (name, value) = match arg.split_once('=') {
        Some((n, v)) if !v.starts_with('=') => (n.trim(), v.trim()),
        _ => (arg, arg),
    };
    let bare = name.trim_start_matches(['%', '?']);
    let ok = !bare.is_empty()
        && bare.starts_with(|c: char| c.is_ascii_lowercase())
        && bare.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    ok.then(|| (bare.to_string(), value.starts_with('?')))
}

#[test]
fn every_log_line_follows_the_standard() {
    let (components, fields) = standard();
    let doc = read(&root().join("docs/logging.md"));
    let mut used = BTreeSet::new();
    let mut wrong = Vec::new();
    // Each event's message, and each message's event, wherever they're logged.
    let (mut by_event, mut by_message) = (BTreeMap::new(), BTreeMap::new());
    for path in sources() {
        let text = read(&path);
        let rel = path.strip_prefix(root()).unwrap_or(&path).display().to_string();
        for call in calls(&text) {
            let at = format!("{rel}:{}", call.line);
            if call.span {
                let name = call.args.first().map_or("", |a| a.trim_matches('"'));
                if !doc.contains(&format!("`{name}` span")) {
                    wrong.push(format!("{at}: span `{name}` isn't in docs/logging.md"));
                }
                for arg in call.args.iter().skip(1) {
                    match field(arg) {
                        Some((f, _)) if fields.contains_key(&f) => {
                            used.insert(f);
                        }
                        _ => wrong.push(format!("{at}: span field {arg} isn't in docs/logging.md")),
                    }
                }
                continue;
            }
            let Some(m) = call.args.iter().position(|a| a.starts_with('"')) else {
                wrong.push(format!("{at}: no constant message"));
                continue;
            };
            let message = &call.args[m];
            if m + 1 != call.args.len() {
                wrong.push(format!("{at}: arguments after the message"));
            }
            if message.replace("{{", "").replace("}}", "").contains('{') {
                wrong.push(format!("{at}: a value in the message: {message}"));
            }
            let text = message.trim_matches('"');
            let component = match text.split_once(": ") {
                Some((c, _)) if components.iter().any(|k| k == c) => c,
                _ => {
                    wrong.push(format!("{at}: no known component: {message}"));
                    ""
                }
            };
            // The event: first, a literal, named for the message's component.
            let event = call.args[0]
                .strip_prefix("event = \"")
                .and_then(|e| e.strip_suffix('"'))
                .filter(|_| m > 0);
            match event {
                None => wrong.push(format!("{at}: no `event = \"...\"` first")),
                Some(e) => {
                    let prefix = format!("{}.", component.replace([' ', '-'], "_"));
                    let rest = e.strip_prefix(&prefix).unwrap_or("");
                    let named = !rest.is_empty()
                        && rest
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                    if !named {
                        wrong.push(format!("{at}: event {e} isn't `{prefix}what_happened`"));
                    }
                    // A message split over lines reads as Rust joins it.
                    let joined: String = {
                        let mut s = String::new();
                        let mut lines = text.split("\\\n");
                        s.push_str(lines.next().unwrap_or(""));
                        for l in lines {
                            s.push_str(l.trim_start());
                        }
                        s
                    };
                    by_event
                        .entry(e.to_string())
                        .or_insert_with(BTreeSet::new)
                        .insert(joined.clone());
                    by_message.entry(joined).or_insert_with(BTreeSet::new).insert(e.to_string());
                }
            }
            for arg in &call.args[..m] {
                let Some((name, debug)) = field(arg) else {
                    wrong.push(format!("{at}: not a field: {arg}"));
                    continue;
                };
                if !fields.contains_key(&name) {
                    wrong.push(format!("{at}: field `{name}` isn't in docs/logging.md"));
                }
                if debug {
                    wrong.push(format!("{at}: `{name}` by Debug (a list is a LogList)"));
                }
                used.insert(name);
            }
        }
    }
    for (e, messages) in by_event.iter().filter(|(_, m)| m.len() > 1) {
        wrong.push(format!("event {e} has more than one message: {messages:?}"));
    }
    for (m, events) in by_message.iter().filter(|(_, e)| e.len() > 1) {
        wrong.push(format!("message {m:?} has more than one event: {events:?}"));
    }
    // The catalog: every event in the source is in it, active, and every
    // active one is in the source. A retired event stays listed.
    let catalog = read(&root().join("docs/log-events.txt"));
    let (mut active, mut retired) = (BTreeSet::new(), BTreeSet::new());
    let mut last = String::new();
    for line in catalog.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (name, mark) = line.split_once(' ').unwrap_or((line, ""));
        match mark.trim() {
            "" => active.insert(name.to_string()),
            "retired" => retired.insert(name.to_string()),
            other => {
                wrong.push(format!("docs/log-events.txt: {name}: what's `{other}`?"));
                true
            }
        };
        if name <= last.as_str() {
            wrong.push(format!("docs/log-events.txt: {name} is out of order, or twice"));
        }
        last = name.to_string();
    }
    for e in by_event.keys() {
        if retired.contains(e) {
            wrong.push(format!("event {e} is logged, but the catalog says it's retired"));
        } else if !active.contains(e) {
            wrong.push(format!("event {e} isn't in docs/log-events.txt"));
        }
    }
    for e in active.iter().filter(|e| !by_event.contains_key(*e)) {
        wrong.push(format!(
            "docs/log-events.txt: {e} is never logged (if it's gone, mark it retired)"
        ));
    }
    for unused in fields.keys().filter(|f| !used.contains(*f)) {
        wrong.push(format!("docs/logging.md: `{unused}` is never logged"));
    }
    assert!(wrong.is_empty(), "{} problems:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn the_checker_reads_calls_as_written() {
    let src = "fn f() {\n    tracing::info!(peer = %p, ?uids, n, \"x: y {z}\", 3);\n}\n";
    let c = &calls(src)[0];
    assert_eq!(c.line, 2);
    assert_eq!(c.args, ["peer = %p", "?uids", "n", "\"x: y {z}\"", "3"]);
    assert_eq!(field("peer = %p"), Some(("peer".into(), false)));
    assert_eq!(field("?uids"), Some(("uids".into(), true)));
    assert_eq!(field("uids = ?x"), Some(("uids".into(), true)));
    assert_eq!(field("a == b"), None);
}
