//! What the web shows of the running station that only the daemon knows:
//! listeners, who's connected, capacity, the store worker, warnings and
//! errors, the radio links, the convers and APRS-IS links, which partners
//! are in session; and the one thing a page may ask of it, a forwarding
//! call now. The daemon implements [`Insights`] (the web is a front end and
//! never reaches into it); without one, the pages show what the store
//! knows. History (sessions, traffic) comes from the store.

use ferrite_core::admission::AdmissionStats;

/// The running station, as the daemon sees it.
pub trait Insights: Send + Sync + 'static {
    /// Everything at once, as of now.
    fn snapshot(&self) -> Snapshot;

    /// Asks the scheduler to call `partner` (or every partner) now, as
    /// `ferrite-bbs forward kick` does. Why not, if it can't.
    fn kick(&self, partner: Option<&str>) -> Result<(), String>;

    /// The latest log lines matching `q`, newest first, and whether older
    /// ones match too. None, unless the daemon keeps them.
    fn logs(&self, q: &LogQuery) -> (Vec<LogLine>, bool) {
        let _ = q;
        (Vec::new(), false)
    }
}

/// A log line's level, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

/// Which log lines to give.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogQuery {
    /// The least severe level wanted.
    pub level: Option<LogLevel>,
    /// Lines whose event starts with this.
    pub event: Option<String>,
    /// Lines with this in their message, fields, or spans, any case.
    pub text: Option<String>,
    /// Lines before this one: the next page back.
    pub before: Option<u64>,
    pub limit: usize,
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// Its place in the log: later lines, larger numbers.
    pub seq: u64,
    /// Unix milliseconds.
    pub at_ms: i64,
    pub level: LogLevel,
    pub event: String,
    pub message: String,
    pub fields: Vec<(String, String)>,
    /// The fields of the spans it's in (the connection, the forwarding
    /// session), outermost first.
    pub spans: Vec<(String, String)>,
}

/// The station as of one moment. Times are Unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub version: String,
    /// The build: version, revision, compiler, target.
    pub build: String,
    pub started_at: i64,
    /// Every listener up, the store and every worker running.
    pub ready: bool,
    pub config_generation: u64,
    pub reloaded_at: Option<i64>,
    /// Changed sections that wait for a restart.
    pub pending_restart: Vec<String>,
    pub listeners: Vec<Listener>,
    /// Forwarding partners in session now, either way.
    pub in_session: Vec<String>,
    pub sessions: Vec<Session>,
    /// Places for connections: overall, each service's, HTTPS handshakes.
    pub capacity: Vec<AdmissionStats>,
    pub store: Option<StoreWorker>,
    pub stopped_workers: Vec<StoppedWorker>,
    /// Warnings and errors since the start, by event.
    pub events: Vec<EventCount>,
    pub links: Vec<Link>,
    /// The radio's output, when the node is running.
    pub radio: Option<Radio>,
    pub convers: Option<Uplink>,
    pub aprs: Option<Uplink>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listener {
    pub name: String,
    pub transport: String,
    pub address: String,
    /// `starting`, `listening`, `stopped`, `failed`, or `unknown`.
    pub state: String,
    pub error: Option<String>,
}

/// A connection in progress.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub service: String,
    pub peer: String,
    pub since: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreWorker {
    pub capacity: usize,
    pub queued: usize,
    /// How long the job running now has run, if one is.
    pub running_ms: Option<u64>,
    pub max_wait_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoppedWorker {
    pub name: String,
    pub how: String,
    pub at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventCount {
    pub event: String,
    /// `warn` or `error`.
    pub level: String,
    pub count: u64,
    pub last_at: i64,
}

/// An AX.25 link to a NET/ROM neighbor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Link {
    pub port: String,
    pub neighbor: String,
    pub state: String,
    /// Bytes sent but not acknowledged, or waiting.
    pub backlog: usize,
    pub last_heard: Option<i64>,
    pub last_nodes: Option<i64>,
    /// Taken for down: routes through other neighbors come first.
    pub down: bool,
    /// Where its frames go, or `unresolved`.
    pub address: Option<String>,
    /// Frames through its port since the start, and their payload bytes.
    pub frames_in: u64,
    pub frames_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// What the radio holds to send, all told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Radio {
    /// Sessions with a terminal, and what they've written that the far end
    /// hasn't acknowledged, in bytes; each session's most.
    pub sessions: usize,
    pub held: usize,
    pub allowance: usize,
    /// Links and circuits whose sessions ended, still sending their last
    /// words; what those hold, and their most all told.
    pub ended: usize,
    pub kept: usize,
    pub budget: usize,
}

/// A link out to a service: the convers hub, APRS-IS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uplink {
    pub target: String,
    pub up: bool,
    /// Up since, or down since.
    pub since: Option<i64>,
    /// Why it's down, or who's at the far end.
    pub detail: Option<String>,
}
