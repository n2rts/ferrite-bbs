//! The latest log lines, kept in memory for the web's sysop pages: exactly
//! what the log shows (`[log]` filters them the same way), with each line's
//! fields and those of the `conn` and `forward` spans it's in. Two rings:
//! the last [`ALL`] lines, and the last [`PROBLEMS`] warnings and errors,
//! so a flood of info lines can't push out what went wrong. Lost at a
//! restart; the journal keeps the rest.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// How many lines of any level are kept.
pub const ALL: usize = 5000;
/// How many warnings and errors are kept, apart.
pub const PROBLEMS: usize = 1000;

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Its place in the log since the start: later lines, larger numbers.
    pub seq: u64,
    /// Unix milliseconds.
    pub at_ms: i64,
    pub level: Level,
    pub event: String,
    pub message: String,
    /// Its own fields, `event` aside, in order.
    pub fields: Vec<(String, String)>,
    /// The fields of the spans it's in, outermost first.
    pub spans: Vec<(String, String)>,
}

/// The two rings, and how many each keeps.
struct Rings {
    next: u64,
    all: VecDeque<Line>,
    problems: VecDeque<Line>,
    all_cap: usize,
    problems_cap: usize,
}

impl Rings {
    const fn new(all_cap: usize, problems_cap: usize) -> Self {
        Self { next: 1, all: VecDeque::new(), problems: VecDeque::new(), all_cap, problems_cap }
    }

    fn push(&mut self, mut line: Line) {
        line.seq = self.next;
        self.next += 1;
        if line.level <= Level::WARN {
            if self.problems.len() == self.problems_cap {
                self.problems.pop_front();
            }
            self.problems.push_back(line.clone());
        }
        if self.all.len() == self.all_cap {
            self.all.pop_front();
        }
        self.all.push_back(line);
    }
}

static RINGS: Mutex<Rings> = Mutex::new(Rings::new(ALL, PROBLEMS));

fn push(line: Line) {
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).push(line);
}

/// Which lines to give.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// The least severe level wanted: `Level::WARN` for warnings and errors.
    pub level: Option<Level>,
    /// Lines whose event starts with this (a component, `forwarding.`).
    pub event: Option<String>,
    /// Lines with this anywhere in their message, fields, or spans, any case.
    pub text: Option<String>,
    /// Lines before this one (for the next page back).
    pub before: Option<u64>,
    /// Lines after this one (for what's new since).
    pub after: Option<u64>,
    pub limit: usize,
}

/// Lines matching `q`, newest first, at most `q.limit`; and whether older
/// ones match too.
pub fn query(q: &Query) -> (Vec<Line>, bool) {
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).query(q)
}

impl Rings {
    fn query(&self, q: &Query) -> (Vec<Line>, bool) {
        let r = self;
        // Warnings and errors come from their own ring, which keeps them longer.
        let ring = if q.level.is_some_and(|l| l <= Level::WARN) { &r.problems } else { &r.all };
        let text = q.text.as_deref().map(str::to_ascii_lowercase).filter(|t| !t.is_empty());
        let mut out = Vec::new();
        let mut more = false;
        for line in ring.iter().rev() {
            if q.before.is_some_and(|b| line.seq >= b) || q.after.is_some_and(|a| line.seq <= a) {
                continue;
            }
            if q.level.is_some_and(|l| line.level > l) {
                continue;
            }
            if q.event.as_deref().is_some_and(|e| !line.event.starts_with(e)) {
                continue;
            }
            if let Some(t) = &text
                && !matches(line, t)
            {
                continue;
            }
            if out.len() == q.limit {
                more = true;
                break;
            }
            out.push(line.clone());
        }
        (out, more)
    }
}

fn matches(line: &Line, t: &str) -> bool {
    let has = |s: &str| s.to_ascii_lowercase().contains(t);
    has(&line.event)
        || has(&line.message)
        || line.fields.iter().chain(&line.spans).any(|(k, v)| has(k) || has(v))
}

/// Keeps every line the log keeps (it sits under the same filter).
#[derive(Debug)]
pub struct Layer;

/// A span's fields, kept with it for the lines inside it.
struct SpanFields(Vec<(String, String)>);

#[derive(Default)]
struct Fields {
    message: String,
    event: String,
    pairs: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, f: &Field, v: &str) {
        self.put(f, v.to_string());
    }

    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        let mut s = String::new();
        let _ = write!(s, "{v:?}");
        self.put(f, s);
    }
}

impl Fields {
    fn put(&mut self, f: &Field, v: String) {
        match f.name() {
            "message" => self.message = v,
            "event" => self.event = v,
            name => self.pairs.push((name.to_string(), v)),
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for Layer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut f = Fields::default();
        attrs.record(&mut f);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanFields(f.pairs));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let mut f = Fields::default();
        values.record(&mut f);
        if let Some(span) = ctx.span(id) {
            let mut ext = span.extensions_mut();
            match ext.get_mut::<SpanFields>() {
                Some(fields) => {
                    for (k, v) in f.pairs {
                        match fields.0.iter_mut().find(|(n, _)| *n == k) {
                            Some(slot) => slot.1 = v,
                            None => fields.0.push((k, v)),
                        }
                    }
                }
                None => ext.insert(SpanFields(f.pairs)),
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut f = Fields::default();
        event.record(&mut f);
        let mut spans = Vec::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(fields) = span.extensions().get::<SpanFields>() {
                    spans.extend(fields.0.iter().cloned());
                }
            }
        }
        push(Line {
            seq: 0,
            at_ms: jiff::Timestamp::now().as_millisecond(),
            level: *event.metadata().level(),
            event: f.event,
            message: f.message,
            fields: f.pairs,
            spans,
        });
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    fn mine(lines: &[Line]) -> Vec<&str> {
        lines
            .iter()
            .filter(|l| l.event.starts_with("logring_test."))
            .map(|l| l.event.as_str())
            .collect()
    }

    /// Lines are kept with their fields and their spans', newest first;
    /// warnings and errors can be asked for alone, by component, by text,
    /// and paged by their place in the log.
    #[test]
    fn lines_are_kept_with_their_spans_and_found() {
        let subscriber = tracing_subscriber::registry().with(Layer);
        tracing::subscriber::with_default(subscriber, || {
            let conn = tracing::info_span!(
                "conn",
                conn = 7u64,
                service = "telnet",
                peer = "192.0.2.1:4000"
            );
            let _in = conn.enter();
            tracing::info!(event = "logring_test.one", user = "Q3DEF", "test: one");
            tracing::warn!(event = "logring_test.two", error = "refused", "test: two");
            // A span field recorded after the span began.
            let fwd = tracing::info_span!("forward", session = tracing::field::Empty);
            fwd.record("session", 3u64);
            let _f = fwd.enter();
            tracing::error!(event = "logring_test.three", "test: three");
        });
        let all = Query { event: Some("logring_test.".into()), limit: 10, ..Default::default() };
        let (lines, more) = query(&all);
        assert_eq!(mine(&lines), ["logring_test.three", "logring_test.two", "logring_test.one"]);
        assert!(!more);
        let one = lines.iter().find(|l| l.event == "logring_test.one").unwrap();
        assert_eq!(one.message, "test: one");
        assert_eq!(one.fields, [("user".to_string(), "Q3DEF".to_string())]);
        assert!(one.spans.contains(&("peer".into(), "192.0.2.1:4000".into())), "{:?}", one.spans);
        let three = &lines[0];
        assert!(three.spans.contains(&("session".into(), "3".into())), "{:?}", three.spans);
        assert!(!one.spans.iter().any(|(k, _)| k == "session"), "only inside that span");
        assert!(lines[0].seq > lines[1].seq && lines[1].seq > lines[2].seq);

        let problems = Query { level: Some(Level::WARN), ..all.clone() };
        let errors = Query { level: Some(Level::ERROR), ..all.clone() };
        assert_eq!(mine(&query(&errors).0), ["logring_test.three"], "errors alone");
        assert_eq!(mine(&query(&problems).0), ["logring_test.three", "logring_test.two"]);
        let text = Query { text: Some("REFUSED".into()), ..all.clone() };
        assert_eq!(mine(&query(&text).0), ["logring_test.two"]);
        let by_span = Query { text: Some("192.0.2.1".into()), ..all.clone() };
        assert_eq!(query(&by_span).0.len(), 3, "span fields are searched too");
        let first = Query { limit: 1, ..all.clone() };
        let (page, more) = query(&first);
        assert_eq!((mine(&page), more), (vec!["logring_test.three"], true));
        let older = Query { before: Some(page[0].seq), ..all.clone() };
        assert_eq!(mine(&query(&older).0), ["logring_test.two", "logring_test.one"]);
        let newer = Query { after: Some(lines[1].seq), ..all.clone() };
        assert_eq!(mine(&query(&newer).0), ["logring_test.three"]);
    }

    /// Info lines can't push out the warnings: those have a ring of their
    /// own. (Small rings of its own, not the daemon's.)
    #[test]
    fn a_flood_of_info_keeps_the_warnings() {
        let mut r = Rings::new(5, 2);
        let line = |level, event: &str| Line {
            seq: 0,
            at_ms: 0,
            level,
            event: event.into(),
            message: String::new(),
            fields: Vec::new(),
            spans: Vec::new(),
        };
        r.push(line(Level::WARN, "kept"));
        for _ in 0..10 {
            r.push(line(Level::INFO, "flood"));
        }
        let kept =
            |level| Query { level, event: Some("kept".into()), limit: 10, ..Default::default() };
        assert!(r.query(&kept(None)).0.is_empty(), "gone from the ring of everything");
        assert_eq!(r.query(&kept(Some(Level::WARN))).0.len(), 1, "kept among the warnings");
        assert_eq!((r.all.len(), r.problems.len()), (5, 1), "each at most its size");
        for _ in 0..3 {
            r.push(line(Level::ERROR, "worse"));
        }
        assert_eq!(r.problems.len(), 2);
        assert!(r.query(&kept(Some(Level::WARN))).0.is_empty(), "the oldest problem goes first");
    }
}
