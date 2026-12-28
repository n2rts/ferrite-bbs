//! Queries for the mailbox (BBS, POP3, web): listing, reading, read state, kills,
//! holds, moves, and accounts.

use rusqlite::{OptionalExtension, Row, params};

use crate::{AreaKind, Hold, RawMessage, Result, Store, Tx};

/// One line of a message listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    /// The message's number in this area (its UID).
    pub uid: i64,
    pub message_id: i64,
    pub bid: Option<String>,
    pub kind: Option<char>,
    pub size: i64,
    pub to_addr: Option<String>,
    pub from_addr: Option<String>,
    pub subject: Option<String>,
    pub date_sent: Option<i64>,
    pub received_at: Option<i64>,
    /// The hold reason, if held.
    pub held: Option<String>,
    /// Whether the listing user has read it. Always false without a user.
    pub read: bool,
}

/// An area as listed to a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AreaSummary {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub kind: AreaKind,
    pub listed: bool,
    pub messages: i64,
    pub unread: i64,
    /// IMAP UIDVALIDITY: fixed for the area's life.
    pub uid_validity: i64,
    /// The UID the next message filed here will get.
    pub next_uid: i64,
}

/// A user account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub login: String,
    pub callsign: Option<String>,
    pub name: Option<String>,
    pub home_bbs: Option<String>,
    pub email: Option<String>,
    pub password_hash: Option<String>,
    /// Comma-separated: user, sysop, bbs, no-send, no-read, guest, disabled.
    pub roles: String,
    pub expert: bool,
    pub last_login_at: Option<i64>,
    /// Lines per page at the BBS prompt: `None` automatic, `Some(0)` off.
    pub page_lines: Option<i64>,
}

impl User {
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.split(',').any(|r| r.trim().eq_ignore_ascii_case(role))
    }

    pub fn is_sysop(&self) -> bool {
        self.has_role("sysop")
    }
}

impl AreaKind {
    fn from_str(s: &str) -> Self {
        match s {
            "private" => Self::Private,
            "hold" => Self::Hold,
            _ => Self::Public,
        }
    }
}

const LIST_COLUMNS: &str = "ma.uid, m.id, m.bid, m.kind, length(m.raw), m.to_addr, m.from_addr,
    m.subject, m.date_sent, m.received_at,
    CASE WHEN ma.hold_reason IS NULL THEN NULL
         WHEN ma.hold_detail IS NULL THEN ma.hold_reason
         WHEN ma.hold_reason = 'other' THEN ma.hold_detail
         ELSE ma.hold_reason || ': ' || ma.hold_detail END";

/// SQL for "user ?1 has read the row in area ?2 with uid `ma.uid`".
const IS_READ: &str = "(COALESCE((SELECT e.is_read FROM read_exceptions e
        WHERE e.user_id = ?1 AND e.area_id = ma.area_id AND e.uid = ma.uid),
     ma.uid <= COALESCE((SELECT r.high_water_uid FROM read_marks r
        WHERE r.user_id = ?1 AND r.area_id = ma.area_id), 0)))";

fn queued_message(r: &Row<'_>) -> rusqlite::Result<QueuedMessage> {
    Ok(QueuedMessage {
        message_id: r.get(0)?,
        partner: r.get(1)?,
        attempts: r.get(2)?,
        updated_at: r.get(3)?,
        bid: r.get(4)?,
        kind: r.get::<_, Option<String>>(5)?.and_then(|k| k.chars().next()),
        to_addr: r.get(6)?,
        recipient: r.get(11)?,
        from_addr: r.get(7)?,
        subject: r.get(8)?,
        raw: r.get(9)?,
        received_at: r.get(10)?,
        eligible_at: r.get(12)?,
    })
}

fn list_entry(r: &Row<'_>) -> rusqlite::Result<ListEntry> {
    Ok(ListEntry {
        uid: r.get(0)?,
        message_id: r.get(1)?,
        bid: r.get(2)?,
        kind: r.get::<_, Option<String>>(3)?.and_then(|k| k.chars().next()),
        size: r.get(4)?,
        to_addr: r.get(5)?,
        from_addr: r.get(6)?,
        subject: r.get(7)?,
        date_sent: r.get(8)?,
        received_at: r.get(9)?,
        held: r.get(10)?,
        read: r.get::<_, Option<bool>>(11)?.unwrap_or(false),
    })
}

fn user_row(r: &Row<'_>) -> rusqlite::Result<User> {
    // A blank field is an unset one. Older versions saved the web form's
    // empty fields as empty text.
    let text = |i: usize| -> rusqlite::Result<Option<String>> {
        Ok(r.get::<_, Option<String>>(i)?.filter(|v| !v.trim().is_empty()))
    };
    Ok(User {
        id: r.get(0)?,
        login: r.get(1)?,
        callsign: r.get(2)?,
        name: text(3)?,
        home_bbs: text(4)?,
        email: text(5)?,
        password_hash: r.get(6)?,
        roles: r.get(7)?,
        expert: r.get(8)?,
        last_login_at: r.get(9)?,
        page_lines: r.get(10)?,
    })
}

const USER_COLUMNS: &str = "id, login, callsign, name, home_bbs, email, password_hash, roles, expert, last_login_at, page_lines";

/// A held message released: the number it had in its area, and the new
/// one a release gives it (F99).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    pub message_id: i64,
    pub was_uid: i64,
    pub uid: i64,
    /// It was held as a loop: released, it's only filed (forwarding is what
    /// loops).
    pub was_loop: bool,
}

/// The `origin` of messages `import-jnos` brought over. They come without
/// their deliveries: JNOS's queues aren't carried over.
pub const IMPORT_ORIGIN: &str = "import:jnos";

/// A message imported held whose last held copy has been released: what
/// routing it needs (see [`Tx::due_import_release`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrouted {
    pub bid: Option<String>,
    pub kind: Option<char>,
    pub to_addr: Option<String>,
    pub from_addr: Option<String>,
    pub raw: Vec<u8>,
    /// Partners JNOS had already forwarded it to.
    pub forwarded: Vec<String>,
}

/// How an imported held message's release was settled (see
/// [`Tx::settle_import_release`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportRelease {
    Routed,
    Local,
    Refused,
    Review,
}

impl ImportRelease {
    fn as_str(self) -> &'static str {
        match self {
            Self::Routed => "routed",
            Self::Local => "local",
            Self::Refused => "refused",
            Self::Review => "review",
        }
    }
}

/// What [`Tx::copy_or_move`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refiled {
    /// Filed in the target under this number.
    Copied(i64),
    /// The target already had it, live, under this number.
    AlreadyThere(i64),
    /// A move found the target already holding a live copy (this number)
    /// that is held where the source isn't, or the other way round. Nothing
    /// changed: removing the source would either lose the last hold (and
    /// strand the deliveries it pauses) or the last filing readers can see.
    /// The sysop releases, holds, or kills one first (F121, F122).
    Conflict(i64),
    /// No such message in the source.
    NoSource,
}

/// A message waiting in the forward queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub message_id: i64,
    pub partner: String,
    pub attempts: i64,
    pub updated_at: i64,
    pub bid: Option<String>,
    pub kind: Option<char>,
    pub to_addr: Option<String>,
    /// Where this delivery goes when it isn't `to_addr`: one recipient of an
    /// alias, or a rewritten address.
    pub recipient: Option<String>,
    pub from_addr: Option<String>,
    pub subject: Option<String>,
    /// When the message arrived here.
    pub received_at: Option<i64>,
    /// When this delivery became eligible to go (queued not held, released,
    /// or requeued by a sysop): the start of its retry window (F129).
    pub eligible_at: Option<i64>,
    pub raw: Vec<u8>,
}

/// The queue for internet mail (as `ferrite_routing::SMTP_QUEUE`, which
/// the store doesn't depend on).
const SMTP: &str = "SMTP";

/// Which of a message's deliveries [`Tx::requeue_deliveries`] puts back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requeue<'a> {
    /// Those whose outcome is unknown (`offered`); or, if there are none and
    /// the message has a single delivery, that one.
    Uncertain,
    /// The one to this address.
    To(&'a str),
    /// Every one that isn't sent or held.
    All,
}

/// A delivery whose outcome nobody confirmed: left `offered` by a stop or a
/// database failure mid-delivery (not retried on its own), or one whose last
/// attempt got no final reply after the end of data (retried, but the peer
/// may already have it). Listed until it's confirmed sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    pub message_id: i64,
    /// Where it goes: the recipient, or the message's own To.
    pub address: String,
    /// The message's own Message-ID ('' without one).
    pub msgid: String,
    pub state: String,
    /// What happened when a peer didn't confirm, e.g. "host:25: no reply
    /// after the end of data (connection closed)"; with its time.
    pub unconfirmed: Option<String>,
    pub unconfirmed_at: Option<i64>,
    /// Offered, and a session owns it: in flight in the running station, or
    /// left so by one that stopped (its next start settles it).
    pub in_flight: bool,
}

/// What the database holds, visible and retained (F138).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageReport {
    /// Every stored message, and their raw bytes.
    pub messages: i64,
    pub raw_bytes: i64,
    /// Filings readers can see (or a sysop, if held), and killed ones kept.
    pub live_filings: i64,
    pub killed_filings: i64,
    /// Messages with no live filing (killed everywhere, or filed nowhere),
    /// and their raw bytes: kept, but nobody can read them in an area.
    pub retained_messages: i64,
    pub retained_bytes: i64,
    /// Delivery rows finished (sent, rejected, or declined), kept as history.
    pub finished_deliveries: i64,
    /// BIDs remembered for refusing duplicates (never purged).
    pub bid_history: i64,
}

/// What a purge would take, or took: messages and their bytes, and the
/// filings and finished deliveries that go with them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Purge {
    pub messages: i64,
    pub raw_bytes: i64,
    pub filings: i64,
    pub deliveries: i64,
}

/// The messages a purge may take (F138): killed in every area they were
/// filed in, the last kill at or before `?1`, and needed by nothing: not in their
/// sender's Sent view (unless the sender removed them there), with no
/// delivery waiting, in flight, held, or unconfirmed, and no White Pages
/// update pending. Held filings are live, so held mail never qualifies.
const PURGEABLE: &str = "
    SELECT m.id FROM messages m
    WHERE EXISTS (SELECT 1 FROM message_areas ma WHERE ma.message_id = m.id)
      AND NOT EXISTS (SELECT 1 FROM message_areas ma
                      WHERE ma.message_id = m.id AND ma.killed_at IS NULL)
      AND (SELECT MAX(ma.killed_at) FROM message_areas ma WHERE ma.message_id = m.id) <= ?1
      AND (m.origin NOT LIKE 'mailbox:%' AND m.origin NOT LIKE 'web:%'
           AND m.origin NOT LIKE 'nntp:%' AND m.origin NOT LIKE 'smtp:%'
           AND m.origin NOT LIKE 'imap:%'
           OR EXISTS (SELECT 1 FROM sent_hidden h WHERE h.message_id = m.id))
      AND NOT EXISTS (SELECT 1 FROM forward_queue q WHERE q.message_id = m.id
                      AND (q.state NOT IN ('sent', 'rejected', 'declined', 'withdrawn')
                           OR (q.unconfirmed IS NOT NULL AND q.state <> 'sent')))
      AND NOT EXISTS (SELECT 1 FROM wp_pending w WHERE w.message_id = m.id)";

/// One of a message's deliveries in a requeue: where it goes, the state it
/// was in, and whether it was put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requeued {
    pub address: String,
    pub was: String,
    pub requeued: bool,
    /// Its state after: `pending`, or `held` while the message is held.
    pub now: String,
    /// Not put back because a session owns it: in flight.
    pub in_flight: bool,
}

/// One delivery in the forward queue, without its message: the one way to
/// name a delivery, through selection, claim, outcome, and recovery (F111).
/// A worker pages through these before loading each message it will
/// actually send (F97).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QueueKey {
    pub message_id: i64,
    pub partner: String,
    /// Where it goes: `None` is the message's own To; `Some` is one
    /// recipient of an alias, or a rewritten address.
    pub recipient: Option<String>,
}

impl QueueKey {
    pub fn new(message_id: i64, partner: &str, recipient: Option<&str>) -> Self {
        Self { message_id, partner: partner.to_string(), recipient: recipient.map(String::from) }
    }

    /// The recipient as the table stores it (`''` for the message's own To).
    fn column(&self) -> &str {
        self.recipient.as_deref().unwrap_or("")
    }
}

/// What a withdrawal (`KS`, Stop sending, a kill) did, by delivery: the
/// partner, or for email the address.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Withdrawn {
    /// Taken back: they won't go.
    pub stopped: Vec<String>,
    /// Being offered at this moment. If that offer goes through, the message
    /// has gone there; if it doesn't, it's withdrawn rather than tried again.
    pub in_flight: Vec<String>,
}

impl Withdrawn {
    /// Nothing was taken back, or is to be.
    pub fn is_empty(&self) -> bool {
        self.stopped.is_empty() && self.in_flight.is_empty()
    }

    fn add(&mut self, other: Withdrawn) {
        for (all, more) in
            [(&mut self.stopped, other.stopped), (&mut self.in_flight, other.in_flight)]
        {
            for name in more {
                if !all.contains(&name) {
                    all.push(name);
                }
            }
        }
    }
}

/// Whether a `forward_queue` row's message has a live hold anywhere. SQL.
const HELD: &str = "EXISTS (SELECT 1 FROM message_areas h
                            WHERE h.message_id = forward_queue.message_id
                              AND h.killed_at IS NULL AND h.hold_reason IS NOT NULL)";

/// A delivery's state once it's put back in its queue (an undone kill, an
/// offer that didn't go): held while the message has a live hold anywhere,
/// otherwise waiting, as it was. SQL, on a `forward_queue` row.
const WAITING_STATE: &str = "CASE WHEN EXISTS (SELECT 1 FROM message_areas h
                                   WHERE h.message_id = forward_queue.message_id
                                     AND h.killed_at IS NULL AND h.hold_reason IS NOT NULL)
                       THEN 'held'
                       WHEN forward_queue.attempts > 0 THEN 'deferred' ELSE 'pending' END";

/// One of a message's deliveries, for reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRow {
    pub partner: String,
    /// `None`: the message's own To.
    pub recipient: Option<String>,
    pub state: String,
    /// Recovery leaves interrupted SMTP deliveries offered without an owner.
    pub in_flight: bool,
}

/// One delivery in the forward queue, for the sysop's listings: what the
/// message is and where it stands, without its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueListing {
    pub message_id: i64,
    pub partner: String,
    /// Where this delivery goes when it isn't the message's own To.
    pub recipient: Option<String>,
    pub to_addr: Option<String>,
    pub from_addr: Option<String>,
    pub subject: Option<String>,
    pub bid: Option<String>,
    pub kind: Option<char>,
    pub size: i64,
    pub state: String,
    pub attempts: i64,
    pub received_at: Option<i64>,
    pub updated_at: i64,
    /// When a deferred delivery is next tried; `None` for the next round.
    pub next_attempt_at: Option<i64>,
    /// Where a sysop can read it at the BBS or on the web: an area and its
    /// number there. `None` when it's filed nowhere (mail only passing
    /// through), or killed everywhere.
    pub filed: Option<(String, i64)>,
    /// Offered, and a session owns it: in flight. Offered without an owner
    /// is an attempt a stop cut off, its outcome unknown.
    pub in_flight: bool,
}

impl QueueListing {
    /// The address this delivery goes to.
    pub fn to(&self) -> &str {
        self.recipient.as_deref().or(self.to_addr.as_deref()).unwrap_or("")
    }
}

const LISTING: &str =
    "SELECT q.message_id, q.partner, NULLIF(q.recipient, ''), m.to_addr, m.from_addr,
        m.subject, m.bid, m.kind, length(m.raw), q.state, q.attempts, m.received_at,
        q.updated_at, q.next_attempt_at, f.name, f.uid,
        q.state = 'offered' AND q.offered_by IS NOT NULL
    FROM forward_queue q JOIN messages m ON m.id = q.message_id
    LEFT JOIN (SELECT ma.message_id, a.name, ma.uid,
                      row_number() OVER (PARTITION BY ma.message_id ORDER BY a.name) AS n
               FROM message_areas ma JOIN areas a ON a.id = ma.area_id
               WHERE ma.killed_at IS NULL) f ON f.message_id = q.message_id AND f.n = 1";

fn queue_listing(r: &Row<'_>) -> rusqlite::Result<QueueListing> {
    let area: Option<String> = r.get(14)?;
    let uid: Option<i64> = r.get(15)?;
    Ok(QueueListing {
        message_id: r.get(0)?,
        partner: r.get(1)?,
        recipient: r.get(2)?,
        to_addr: r.get(3)?,
        from_addr: r.get(4)?,
        subject: r.get(5)?,
        bid: r.get(6)?,
        kind: r.get::<_, Option<String>>(7)?.and_then(|k| k.chars().next()),
        size: r.get(8)?,
        state: r.get(9)?,
        attempts: r.get(10)?,
        received_at: r.get(11)?,
        updated_at: r.get(12)?,
        next_attempt_at: r.get(13)?,
        filed: area.zip(uid),
        in_flight: r.get(16)?,
    })
}

/// A page of an area's listing, newest first, and the totals it's from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AreaPage {
    pub entries: Vec<ListEntry>,
    /// How many match (visible, and the filter if any).
    pub total: i64,
    /// How many of those this user hasn't read.
    pub unread: i64,
}

/// `WHERE` terms for a listing: live, visible (`?3`: held too), and matching
/// `?4` (a substring of subject, sender, or recipient, already folded with
/// [`crate::fold`]) if set. Stored values are folded the same way, by the
/// `ferrite_fold` function every connection has: SQLite's own `lower` folds
/// only ASCII, so `ÉCHO` never matched itself (F96).
const VISIBLE_MATCHING: &str = "ma.killed_at IS NULL AND (?3 OR ma.hold_reason IS NULL)
    AND (?4 IS NULL OR instr(ferrite_fold(COALESCE(m.subject, '')), ?4) > 0
         OR instr(ferrite_fold(COALESCE(m.from_addr, '')), ?4) > 0
         OR instr(ferrite_fold(COALESCE(m.to_addr, '')), ?4) > 0)";

impl Store {
    /// A window of an area's listing for `user_id`, newest first, done in
    /// SQL: visible (held only with `held_too`), matching `filter` if any,
    /// `offset` in, at most `limit` (F96).
    pub fn list_area_page(
        &self,
        area_id: i64,
        user_id: i64,
        held_too: bool,
        filter: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<AreaPage> {
        let filter = filter.map(crate::fold);
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {LIST_COLUMNS}, {IS_READ}
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.area_id = ?2 AND {VISIBLE_MATCHING}
             ORDER BY ma.uid DESC LIMIT ?5 OFFSET ?6"
        ))?;
        let rows =
            stmt.query_map(params![user_id, area_id, held_too, filter, limit, offset], list_entry)?;
        let entries = rows.collect::<rusqlite::Result<_>>()?;
        let (total, unread) = self.conn.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(NOT {IS_READ}), 0)
                 FROM message_areas ma JOIN messages m ON m.id = ma.message_id
                 WHERE ma.area_id = ?2 AND {VISIBLE_MATCHING}"
            ),
            params![user_id, area_id, held_too, filter],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(AreaPage { entries, total, unread })
    }

    /// Messages in `areas` matching `filter`, newest first (by arrival, then
    /// date sent, then area and number, so ties are stable), at most
    /// `limit`; and how many match in all (F96).
    pub fn search(
        &self,
        user_id: i64,
        areas: &[i64],
        held_too: bool,
        filter: &str,
        limit: i64,
    ) -> Result<(Vec<(i64, ListEntry)>, i64)> {
        if areas.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let ids = areas.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",");
        let filter = Some(crate::fold(filter));
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {LIST_COLUMNS}, {IS_READ}, ma.area_id
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.area_id IN ({ids}) AND ?2 = ?2 AND {VISIBLE_MATCHING}
             ORDER BY COALESCE(m.received_at, m.date_sent) DESC, ma.area_id, ma.uid DESC
             LIMIT ?5"
        ))?;
        let rows = stmt.query_map(params![user_id, 0, held_too, filter, limit], |r| {
            Ok((r.get::<_, i64>(12)?, list_entry(r)?))
        })?;
        let hits = rows.collect::<rusqlite::Result<_>>()?;
        let total = self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM message_areas ma JOIN messages m ON m.id = ma.message_id
                 WHERE ma.area_id IN ({ids}) AND ?1 = ?1 AND ?2 = ?2 AND {VISIBLE_MATCHING}"
            ),
            params![user_id, 0, held_too, filter],
            |r| r.get(0),
        )?;
        Ok((hits, total))
    }

    /// Whether anything waits for `partner` (pending or deferred), without
    /// reading any message (F97).
    pub fn has_queued(&self, partner: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM forward_queue
                            WHERE partner = ?1 AND state IN ('pending', 'deferred'))",
            [partner],
            |r| r.get(0),
        )?)
    }

    /// Whether a delivery to `partner` is in flight (`offered`), by forwarding
    /// session `by`, or (`None`) by any: what
    /// [`release_offers`](Tx::release_offers) would put back. A read, so a
    /// session with nothing to put back doesn't need to write.
    pub fn has_offered(&self, partner: &str, by: Option<i64>) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM forward_queue WHERE partner = ?1 AND state = 'offered'
                            AND (?2 IS NULL OR offered_by = ?2))",
            params![partner, by],
            |r| r.get(0),
        )?)
    }

    /// The deliveries waiting for `partner`, as keys, in the order the
    /// queue is served (soonest due first with `due_by`, then by message), at
    /// most `limit`. No message bodies are read (F97).
    pub fn queue_keys(
        &self,
        partner: &str,
        due_by: Option<i64>,
        limit: i64,
    ) -> Result<Vec<QueueKey>> {
        let mut stmt = self.conn.prepare(
            "SELECT message_id, partner, recipient FROM forward_queue
             WHERE partner = ?1 AND state IN ('pending', 'deferred')
               AND (?2 IS NULL OR next_attempt_at IS NULL OR next_attempt_at <= ?2)
             ORDER BY CASE WHEN ?2 IS NULL THEN 0 ELSE COALESCE(next_attempt_at, 0) END,
                      message_id, recipient
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![partner, due_by, limit], |r| {
            let recipient: String = r.get(2)?;
            Ok(QueueKey {
                message_id: r.get(0)?,
                partner: r.get(1)?,
                recipient: (!recipient.is_empty()).then_some(recipient),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Claims one delivery for an attempt: if it's still waiting and due by
    /// `now`, it becomes `offered` (in flight) and is returned with its
    /// message; otherwise (held, sent, deferred, or changed meanwhile) `None`.
    /// One store call, so nothing can change it between the check and the
    /// claim (F98). A hold placed once an attempt is in flight doesn't stop
    /// that attempt: the hold applies to what hasn't been tried.
    /// The attempt owns it (a session number) until its outcome is
    /// recorded: a sysop's requeue leaves it alone meanwhile. One a stop
    /// interrupts loses its owner at the next start
    /// ([`recover_offers`](Tx::recover_offers)): its outcome is uncertain.
    pub fn claim_delivery(&mut self, key: &QueueKey, now: i64) -> Result<Option<QueuedMessage>> {
        let by = self.next_offer_session()?;
        let claimed = self.transaction(|tx| {
            Ok(tx.tx.execute(
                "UPDATE forward_queue SET state = 'offered', offered_by = ?5,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                 WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3
                   AND state IN ('pending', 'deferred')
                   AND (next_attempt_at IS NULL OR next_attempt_at <= ?4)",
                params![key.message_id, key.partner, key.column(), now, by],
            )? == 1)
        })?;
        if !claimed {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT q.message_id, q.partner, q.attempts, q.updated_at, m.bid, m.kind,
                        m.to_addr, m.from_addr, m.subject, m.raw, m.received_at,
                        NULLIF(q.recipient, ''), q.eligible_at
                 FROM forward_queue q JOIN messages m ON m.id = q.message_id
                 WHERE q.message_id = ?1 AND q.partner = ?2 AND q.recipient = ?3",
                params![key.message_id, key.partner, key.column()],
                queued_message,
            )
            .optional()?)
    }

    /// Claims the next deliveries to `partner` after message `after_id` for
    /// an offer, at most `limit`: each still waiting becomes `offered` (in
    /// flight) and is returned with its message. From then a withdrawal
    /// waits on the offer's outcome rather than taking it back
    /// ([`withdraw_unsent`](Tx::withdraw_unsent)). What the session doesn't
    /// finish, [`release_offers`](Tx::release_offers) puts back.
    /// The session (`by`, [`next_offer_session`](Self::next_offer_session))
    /// owns them until it finishes them or its end puts them back.
    pub fn claim_offers(
        &mut self,
        partner: &str,
        after_id: i64,
        limit: i64,
        by: i64,
    ) -> Result<Vec<QueuedMessage>> {
        let batch = self.queued(partner, None, after_id, limit)?;
        if batch.is_empty() {
            return Ok(batch);
        }
        let claimed = self.transaction(|tx| {
            let mut claimed = Vec::with_capacity(batch.len());
            for m in &batch {
                claimed.push(tx.claim_row(m.message_id, &m.partner, m.recipient.as_deref(), by)?);
            }
            Ok(claimed)
        })?;
        Ok(batch.into_iter().zip(claimed).filter_map(|(m, c)| c.then_some(m)).collect())
    }

    /// Claims one delivery for forwarding session `by`, as
    /// [`claim_offers`](Self::claim_offers) does: `None` if it isn't waiting
    /// any more (withdrawn, held, gone).
    pub fn claim_offer(&mut self, key: &QueueKey, by: i64) -> Result<Option<QueuedMessage>> {
        let claimed = self.transaction(|tx| {
            tx.claim_row(key.message_id, &key.partner, key.recipient.as_deref(), by)
        })?;
        if !claimed {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT q.message_id, q.partner, q.attempts, q.updated_at, m.bid, m.kind,
                        m.to_addr, m.from_addr, m.subject, m.raw, m.received_at,
                        NULLIF(q.recipient, ''), q.eligible_at
                 FROM forward_queue q JOIN messages m ON m.id = q.message_id
                 WHERE q.message_id = ?1 AND q.partner = ?2 AND q.recipient = ?3",
                params![key.message_id, key.partner, key.column()],
                queued_message,
            )
            .optional()?)
    }

    /// A number for a new forwarding session's claims, never one in use:
    /// above every one in the queue, and above every one given out since
    /// the store opened.
    pub fn next_offer_session(&mut self) -> Result<i64> {
        let most: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(offered_by), 0) FROM forward_queue",
            [],
            |r| r.get(0),
        )?;
        self.offer_sessions = self.offer_sessions.max(most) + 1;
        Ok(self.offer_sessions)
    }

    /// One delivery with its message, if it's still waiting.
    pub fn queued_one(&self, key: &QueueKey) -> Result<Option<QueuedMessage>> {
        Ok(self
            .conn
            .query_row(
                "SELECT q.message_id, q.partner, q.attempts, q.updated_at, m.bid, m.kind,
                        m.to_addr, m.from_addr, m.subject, m.raw, m.received_at,
                        NULLIF(q.recipient, ''), q.eligible_at
                 FROM forward_queue q JOIN messages m ON m.id = q.message_id
                 WHERE q.message_id = ?1 AND q.partner = ?2 AND q.recipient = ?3
                   AND q.state IN ('pending', 'deferred')",
                params![key.message_id, key.partner, key.column()],
                queued_message,
            )
            .optional()?)
    }

    /// Messages queued for `partner` that are pending or deferred, oldest
    /// first, at most `limit`.
    pub fn forward_queue(&self, partner: &str, limit: i64) -> Result<Vec<QueuedMessage>> {
        self.queued(partner, None, 0, limit)
    }

    /// Like [`forward_queue`](Self::forward_queue), but only messages after
    /// `after_id`: a session pages through the queue, so what it offered and
    /// the partner deferred can't hide what comes next.
    pub fn forward_queue_after(
        &self,
        partner: &str,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<QueuedMessage>> {
        self.queued(partner, None, after_id, limit)
    }

    /// Like [`forward_queue`](Self::forward_queue), but only what's due by
    /// `now`: never tried, or deferred until then or earlier. The limit
    /// applies after that, so messages waiting out a backoff can't crowd out
    /// one that's ready. Soonest due first.
    pub fn due_queue(&self, partner: &str, now: i64, limit: i64) -> Result<Vec<QueuedMessage>> {
        self.queued(partner, Some(now), 0, limit)
    }

    fn queued(
        &self,
        partner: &str,
        due_by: Option<i64>,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<QueuedMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT q.message_id, q.partner, q.attempts, q.updated_at, m.bid, m.kind,
                    m.to_addr, m.from_addr, m.subject, m.raw, m.received_at,
                    NULLIF(q.recipient, ''), q.eligible_at
             FROM forward_queue q JOIN messages m ON m.id = q.message_id
             WHERE q.partner = ?1 AND q.state IN ('pending', 'deferred')
               AND (?3 IS NULL OR q.next_attempt_at IS NULL OR q.next_attempt_at <= ?3)
               AND q.message_id > ?4
             ORDER BY CASE WHEN ?3 IS NULL THEN 0 ELSE COALESCE(q.next_attempt_at, 0) END,
                      q.message_id, q.recipient
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![partner, limit, due_by, after_id], queued_message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The state of one delivery, if it's queued.
    pub fn delivery_state(&self, key: &QueueKey) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT state FROM forward_queue
                 WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3",
                params![key.message_id, key.partner, key.column()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The state of a message's offer to a BBS partner, which gets each
    /// message once, if it's queued there. Not for SMTP, where each recipient
    /// is a delivery of its own: see [`delivery_state`](Self::delivery_state)
    /// (F111).
    pub fn offer_state(&self, message_id: i64, partner: &str) -> Result<Option<String>> {
        if partner.eq_ignore_ascii_case(SMTP) {
            return Err(crate::StoreError::Invalid("SMTP deliveries are per recipient".into()));
        }
        // The one row, whatever address it carries (a rewrite's, say).
        Ok(self
            .conn
            .query_row(
                "SELECT state FROM forward_queue WHERE message_id = ?1 AND partner = ?2",
                params![message_id, partner],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// A message's deliveries: queue, recipient, state.
    pub fn deliveries(&self, message_id: i64) -> Result<Vec<DeliveryRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT partner, NULLIF(recipient, ''), state, state = 'offered' AND offered_by IS NOT NULL
             FROM forward_queue WHERE message_id = ?1
             ORDER BY partner, recipient",
        )?;
        let rows = stmt.query_map([message_id], |r| {
            Ok(DeliveryRow {
                partner: r.get(0)?,
                recipient: r.get(1)?,
                state: r.get(2)?,
                in_flight: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deliveries whose outcome is unknown (`offered` with no owner: an
    /// attempt a stop cut off, not one in flight), as (message id,
    /// address): one line each for the operator, by recipient (F102).
    pub fn forward_uncertain(&self, partner: &str) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT q.message_id, COALESCE(NULLIF(q.recipient, ''), m.to_addr, '')
             FROM forward_queue q JOIN messages m ON m.id = q.message_id
             WHERE q.partner = ?1 AND q.state = 'offered' AND q.offered_by IS NULL
             ORDER BY q.message_id, q.recipient",
        )?;
        let rows = stmt.query_map([partner], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deliveries to `partner` whose outcome nobody confirmed (see
    /// [`Unresolved`]), oldest message first.
    pub fn forward_unresolved(&self, partner: &str) -> Result<Vec<Unresolved>> {
        let mut stmt = self.conn.prepare(
            "SELECT q.message_id, COALESCE(NULLIF(q.recipient, ''), m.to_addr, ''),
                    COALESCE(m.msgid, ''), q.state, q.unconfirmed, q.unconfirmed_at,
                    q.state = 'offered' AND q.offered_by IS NOT NULL
             FROM forward_queue q JOIN messages m ON m.id = q.message_id
             WHERE q.partner = ?1
               AND (q.state = 'offered' OR (q.unconfirmed IS NOT NULL AND q.state <> 'sent'))
             ORDER BY q.message_id, q.recipient",
        )?;
        let rows = stmt.query_map([partner], |r| {
            Ok(Unresolved {
                message_id: r.get(0)?,
                address: r.get(1)?,
                msgid: r.get(2)?,
                state: r.get(3)?,
                unconfirmed: r.get(4)?,
                unconfirmed_at: r.get(5)?,
                in_flight: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What the database holds, visible against retained (F138).
    pub fn storage_report(&self) -> Result<StorageReport> {
        Ok(self.conn.query_row(
            "SELECT
                (SELECT COUNT(*) FROM messages),
                (SELECT COALESCE(SUM(LENGTH(raw)), 0) FROM messages),
                (SELECT COUNT(*) FROM message_areas WHERE killed_at IS NULL),
                (SELECT COUNT(*) FROM message_areas WHERE killed_at IS NOT NULL),
                (SELECT COUNT(*) FROM messages m WHERE NOT EXISTS
                    (SELECT 1 FROM message_areas ma
                     WHERE ma.message_id = m.id AND ma.killed_at IS NULL)),
                (SELECT COALESCE(SUM(LENGTH(raw)), 0) FROM messages m WHERE NOT EXISTS
                    (SELECT 1 FROM message_areas ma
                     WHERE ma.message_id = m.id AND ma.killed_at IS NULL)),
                (SELECT COUNT(*) FROM forward_queue
                 WHERE state IN ('sent', 'rejected', 'declined', 'withdrawn')),
                (SELECT COUNT(*) FROM bid_history)",
            [],
            |r| {
                Ok(StorageReport {
                    messages: r.get(0)?,
                    raw_bytes: r.get(1)?,
                    live_filings: r.get(2)?,
                    killed_filings: r.get(3)?,
                    retained_messages: r.get(4)?,
                    retained_bytes: r.get(5)?,
                    finished_deliveries: r.get(6)?,
                    bid_history: r.get(7)?,
                })
            },
        )?)
    }

    /// What [`Tx::purge`] would take now for this `cutoff`, changing
    /// nothing: a preview.
    pub fn purgeable(&self, cutoff: i64) -> Result<Purge> {
        Ok(self.conn.query_row(
            &format!(
                "WITH p(id) AS ({PURGEABLE}) SELECT
                    (SELECT COUNT(*) FROM p),
                    (SELECT COALESCE(SUM(LENGTH(raw)), 0) FROM messages WHERE id IN p),
                    (SELECT COUNT(*) FROM message_areas WHERE message_id IN p),
                    (SELECT COUNT(*) FROM forward_queue WHERE message_id IN p)"
            ),
            [cutoff],
            |r| {
                Ok(Purge {
                    messages: r.get(0)?,
                    raw_bytes: r.get(1)?,
                    filings: r.get(2)?,
                    deliveries: r.get(3)?,
                })
            },
        )?)
    }

    /// Messages waiting per partner (pending or deferred).
    pub fn forward_counts(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT partner, COUNT(*) FROM forward_queue
             WHERE state IN ('pending', 'deferred') GROUP BY partner",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// As [`forward_counts`](Self::forward_counts), with when the longest
    /// waiting of them became eligible (unix seconds; none if no row says).
    pub fn forward_waiting(&self) -> Result<Vec<(String, i64, Option<i64>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT partner, COUNT(*), MIN(eligible_at) FROM forward_queue
             WHERE state IN ('pending', 'deferred') GROUP BY partner",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What [`forward_counts`](Self::forward_counts) counts, one row per
    /// delivery: pending or deferred, for one partner (any case) or all, by
    /// partner and then oldest first, at most `limit`.
    pub fn forward_listing(&self, partner: Option<&str>, limit: i64) -> Result<Vec<QueueListing>> {
        let mut stmt = self.conn.prepare(&format!(
            "{LISTING}
             WHERE q.state IN ('pending', 'deferred')
               AND (?1 IS NULL OR q.partner = ?1 COLLATE NOCASE)
             ORDER BY q.partner, q.message_id, q.recipient
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![partner, limit], queue_listing)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Personal mail and NTS traffic a BBS partner declined (it has them or
    /// won't take them, and didn't say which), most recent first: each one
    /// is a message that may not have reached anyone. Bulletins aren't
    /// listed: a flood offers each one to every partner, and most of those
    /// have it already.
    pub fn forward_declined(&self, limit: i64) -> Result<Vec<QueueListing>> {
        let mut stmt = self.conn.prepare(&format!(
            "{LISTING}
             WHERE q.state = 'declined' AND m.kind IN ('P', 'T')
             ORDER BY q.updated_at DESC, q.message_id DESC
             LIMIT ?1"
        ))?;
        let rows = stmt.query_map([limit], queue_listing)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every delivery of one message, whatever its state (sent, refused, and
    /// held included), by partner.
    pub fn message_queue(&self, message_id: i64) -> Result<Vec<QueueListing>> {
        let mut stmt = self.conn.prepare(&format!(
            "{LISTING}
             WHERE q.message_id = ?1
             ORDER BY q.partner, q.recipient"
        ))?;
        let rows = stmt.query_map([message_id], queue_listing)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The id of the area named `name` (without regard to case).
    pub fn area_id(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM areas WHERE name = ?1", [name], |r| r.get(0))
            .optional()?)
    }

    /// The users with mail they haven't read in their own mailbox (held
    /// messages, which they can't see, aside): their logins, lower case,
    /// sorted. For the "Mail for:" beacon.
    pub fn mailboxes_with_unread(&self) -> Result<Vec<String>> {
        let unread = IS_READ.replace("?1", "u.id");
        let sql = format!(
            "SELECT lower(u.login) FROM users u JOIN areas a ON a.name = lower(u.login)
             WHERE EXISTS (SELECT 1 FROM message_areas ma
                           WHERE ma.area_id = a.id AND ma.killed_at IS NULL
                             AND ma.hold_reason IS NULL AND NOT {unread})
             ORDER BY 1"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The areas with mail `user_id` hasn't read that arrived after `since`
    /// (Unix seconds), held messages aside, by name, with each one's kind:
    /// what JNOS's `mbox newmail` lists at login.
    pub fn areas_new_since(&self, user_id: i64, since: i64) -> Result<Vec<(String, AreaKind)>> {
        let sql = format!(
            "SELECT a.name, a.kind FROM areas a
             WHERE EXISTS (SELECT 1 FROM message_areas ma JOIN messages m ON m.id = ma.message_id
                           WHERE ma.area_id = a.id AND ma.killed_at IS NULL
                             AND ma.hold_reason IS NULL AND m.received_at > ?2 AND NOT {IS_READ})
             ORDER BY a.name"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![user_id, since], |r| {
            Ok((r.get(0)?, AreaKind::from_str(&r.get::<_, String>(1)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every area with message and unread counts for `user_id`.
    pub fn areas(&self, user_id: i64) -> Result<Vec<AreaSummary>> {
        let sql = format!(
            "SELECT a.id, a.name, a.description, a.kind, a.listed,
                    COUNT(ma.uid),
                    COALESCE(SUM(CASE WHEN ma.uid IS NOT NULL AND NOT {IS_READ} THEN 1 ELSE 0 END), 0),
                    a.uid_validity, a.next_uid
             FROM areas a LEFT JOIN message_areas ma ON ma.area_id = a.id AND ma.killed_at IS NULL
             GROUP BY a.id ORDER BY a.name"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([user_id], |r| {
            Ok(AreaSummary {
                id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                kind: AreaKind::from_str(&r.get::<_, String>(3)?),
                listed: r.get(4)?,
                messages: r.get(5)?,
                unread: r.get(6)?,
                uid_validity: r.get(7)?,
                next_uid: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The messages in an area, oldest first, excluding killed ones. Read state is
    /// for `user_id` (0 for none).
    pub fn list_area(&self, area_id: i64, user_id: i64) -> Result<Vec<ListEntry>> {
        let sql = format!(
            "SELECT {LIST_COLUMNS}, {IS_READ}
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.area_id = ?2 AND ma.killed_at IS NULL ORDER BY ma.uid"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![user_id, area_id], list_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One message by area and number, with its stored bytes.
    pub fn read_message(
        &self,
        area_id: i64,
        uid: i64,
        user_id: i64,
    ) -> Result<Option<(ListEntry, RawMessage)>> {
        let sql = format!(
            "SELECT {LIST_COLUMNS}, {IS_READ}, m.envelope, m.raw
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.area_id = ?2 AND ma.uid = ?3 AND ma.killed_at IS NULL"
        );
        Ok(self
            .conn
            .query_row(&sql, params![user_id, area_id, uid], |r| {
                Ok((list_entry(r)?, RawMessage { envelope: r.get(12)?, raw: r.get(13)? }))
            })
            .optional()?)
    }

    /// Every held message in every area, for the sysop's hold queue: (area name,
    /// area id, entry).
    pub fn held_messages(&self) -> Result<Vec<(String, i64, ListEntry)>> {
        let sql = format!(
            "SELECT {LIST_COLUMNS}, 0, a.name, a.id
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             JOIN areas a ON a.id = ma.area_id
             WHERE ma.hold_reason IS NOT NULL AND ma.killed_at IS NULL
             ORDER BY a.name, ma.uid"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get(12)?, r.get(13)?, list_entry(r)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Held filings, live ones only, by reason (`age`, `loop`, `rule`,
    /// `manual`, `other`): how many, and when the earliest of them arrived
    /// (unix seconds; none if no row says).
    pub fn held_summary(&self) -> Result<Vec<(String, i64, Option<i64>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT ma.hold_reason, COUNT(*), MIN(m.received_at)
             FROM message_areas ma JOIN messages m ON m.id = ma.message_id
             WHERE ma.hold_reason IS NOT NULL AND ma.killed_at IS NULL
             GROUP BY ma.hold_reason ORDER BY ma.hold_reason",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn user_by_login(&self, login: &str) -> Result<Option<User>> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE login = ?1");
        Ok(self.conn.query_row(&sql, [login], user_row).optional()?)
    }

    /// A user's SSH public keys, as stored (OpenSSH one-line form, without
    /// the comment).
    pub fn ssh_keys(&self, user_id: i64) -> Result<Vec<String>> {
        let mut stmt =
            self.conn.prepare("SELECT key FROM ssh_keys WHERE user_id = ?1 ORDER BY added_at")?;
        let rows = stmt.query_map([user_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn users(&self) -> Result<Vec<User>> {
        let mut stmt =
            self.conn.prepare(&format!("SELECT {USER_COLUMNS} FROM users ORDER BY login"))?;
        let rows = stmt.query_map([], user_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

impl Tx<'_> {
    /// Marks one message read for a user. Advances the high-water mark when the
    /// message is the next one in sequence, and records an exception otherwise.
    pub fn mark_read(&self, user_id: i64, area_id: i64, uid: i64) -> Result<()> {
        let hw: i64 = self
            .tx
            .query_row(
                "SELECT high_water_uid FROM read_marks WHERE user_id = ?1 AND area_id = ?2",
                params![user_id, area_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if uid <= hw {
            self.tx.execute(
                "DELETE FROM read_exceptions WHERE user_id = ?1 AND area_id = ?2 AND uid = ?3",
                params![user_id, area_id, uid],
            )?;
            return Ok(());
        }
        if uid == hw + 1 {
            // Advance past this one and any run of already-read exceptions.
            let mut new_hw = uid;
            loop {
                let next_read: Option<bool> = self
                    .tx
                    .query_row(
                        "SELECT is_read FROM read_exceptions WHERE user_id = ?1 AND area_id = ?2 AND uid = ?3",
                        params![user_id, area_id, new_hw + 1],
                        |r| r.get(0),
                    )
                    .optional()?;
                if next_read != Some(true) {
                    break;
                }
                new_hw += 1;
            }
            self.tx.execute(
                // Only the read exceptions just absorbed: unread ones below the
                // old mark stay.
                "DELETE FROM read_exceptions
                 WHERE user_id = ?1 AND area_id = ?2 AND uid > ?3 AND uid <= ?4",
                params![user_id, area_id, hw, new_hw],
            )?;
            self.tx.execute(
                "INSERT INTO read_marks (user_id, area_id, high_water_uid) VALUES (?1, ?2, ?3)
                 ON CONFLICT (user_id, area_id) DO UPDATE SET high_water_uid = excluded.high_water_uid",
                params![user_id, area_id, new_hw],
            )?;
            return Ok(());
        }
        self.tx.execute(
            "INSERT INTO read_exceptions (user_id, area_id, uid, is_read) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT (user_id, area_id, uid) DO UPDATE SET is_read = 1",
            params![user_id, area_id, uid],
        )?;
        Ok(())
    }

    /// Adds an SSH public key (`algorithm base64`). Adding it again is a no-op.
    pub fn add_ssh_key(&self, user_id: i64, key: &str) -> Result<()> {
        self.tx.execute(
            "INSERT OR IGNORE INTO ssh_keys (user_id, key, added_at)
             VALUES (?1, ?2, CAST(strftime('%s', 'now') AS INTEGER))",
            params![user_id, key],
        )?;
        Ok(())
    }

    /// Removes an SSH public key. Returns false if the user didn't have it.
    pub fn remove_ssh_key(&self, user_id: i64, key: &str) -> Result<bool> {
        Ok(self.tx.execute(
            "DELETE FROM ssh_keys WHERE user_id = ?1 AND key = ?2",
            params![user_id, key],
        )? == 1)
    }

    /// Marks one message unread for a user (IMAP's `-FLAGS \Seen`).
    pub fn mark_unread(&self, user_id: i64, area_id: i64, uid: i64) -> Result<()> {
        let hw: i64 = self
            .tx
            .query_row(
                "SELECT high_water_uid FROM read_marks WHERE user_id = ?1 AND area_id = ?2",
                params![user_id, area_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if uid <= hw {
            self.tx.execute(
                "INSERT INTO read_exceptions (user_id, area_id, uid, is_read) VALUES (?1, ?2, ?3, 0)
                 ON CONFLICT (user_id, area_id, uid) DO UPDATE SET is_read = 0",
                params![user_id, area_id, uid],
            )?;
        } else {
            self.tx.execute(
                "DELETE FROM read_exceptions WHERE user_id = ?1 AND area_id = ?2 AND uid = ?3",
                params![user_id, area_id, uid],
            )?;
        }
        Ok(())
    }

    /// Whether `uid` is a live message in the area.
    pub fn is_live(&self, area_id: i64, uid: i64) -> Result<bool> {
        Ok(self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM message_areas
                            WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NULL)",
            params![area_id, uid],
            |r| r.get(0),
        )?)
    }

    /// Kills a message in one area. Returns false if there was no such message.
    /// Killing the last held copy turns the message away: what waited for its
    /// release isn't sent. Killing the last live copy of one that wasn't held
    /// withdraws its deliveries that haven't gone ([`kill_withdrawing`](Self::kill_withdrawing)).
    pub fn kill(&self, area_id: i64, uid: i64) -> Result<bool> {
        Ok(self.kill_withdrawing(area_id, uid)?.is_some())
    }

    /// [`kill`](Self::kill), saying where the message no longer goes: the
    /// deliveries withdrawn (none if it had none left, or a live copy
    /// remains), and any in flight. `None` if there was no such message.
    pub fn kill_withdrawing(&self, area_id: i64, uid: i64) -> Result<Option<Withdrawn>> {
        let Some((message_id, hold)) = self.filing(area_id, uid)? else { return Ok(None) };
        self.tx.execute(
            "UPDATE message_areas SET killed_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NULL",
            params![area_id, uid],
        )?;
        if hold.is_some() {
            self.settle_held(message_id, true)?;
            // Its last held copy killed: an imported message is refused, not
            // routed by some later release of another copy.
            let still_held: bool = self.tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM message_areas WHERE message_id = ?1
                                AND killed_at IS NULL AND hold_reason IS NOT NULL)",
                [message_id],
                |r| r.get(0),
            )?;
            if !still_held {
                self.settle_import_release(
                    message_id,
                    ImportRelease::Refused,
                    Some("its last held copy was killed"),
                )?;
            }
            return Ok(Some(Withdrawn::default()));
        }
        let live: bool = self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM message_areas WHERE message_id = ?1 AND killed_at IS NULL)",
            [message_id],
            |r| r.get(0),
        )?;
        Ok(Some(if live { Withdrawn::default() } else { self.withdraw(message_id, "kill")? }))
    }

    /// Takes back what hasn't gone of a message its sender stops (`KS`, or
    /// Stop sending on the web): every copy of the send, as Sent shows it
    /// (a send to several recipients is stored once each, with the same
    /// origin and bytes). Deliveries waiting (pending, deferred, held)
    /// become `withdrawn`, and only a sysop's requeue sends them; one that
    /// a kill withdrew stays so even if the kill is undone. One being
    /// offered right now is withdrawn if that offer doesn't go through.
    pub fn withdraw_unsent(&self, message_id: i64) -> Result<Withdrawn> {
        let copies: Vec<i64> = {
            let mut stmt = self.tx.prepare(
                "SELECT c.id FROM messages m JOIN messages c
                   ON c.origin = m.origin AND c.raw = m.raw
                 WHERE m.id = ?1 ORDER BY c.id",
            )?;
            let rows = stmt.query_map([message_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut all = Withdrawn::default();
        for id in copies {
            all.add(self.withdraw(id, "stop")?);
        }
        Ok(all)
    }

    /// Withdraws one message's deliveries that haven't gone, `by` a stop or
    /// a kill (see migration 17). A stop outranks a kill: a delivery a kill
    /// withdrew, or asked to, is the sender's stop from then on.
    fn withdraw(&self, message_id: i64, by: &str) -> Result<Withdrawn> {
        let names = |states: &str| -> Result<Vec<String>> {
            let mut stmt = self.tx.prepare(&format!(
                "SELECT DISTINCT CASE WHEN q.partner = '{SMTP}'
                                      THEN COALESCE(NULLIF(q.recipient, ''), m.to_addr, q.partner)
                                      ELSE q.partner END
                 FROM forward_queue q JOIN messages m ON m.id = q.message_id
                 WHERE q.message_id = ?1 AND q.state IN ({states})
                   AND (q.state <> 'offered' OR q.offered_by IS NOT NULL)
                 ORDER BY 1"
            ))?;
            let rows = stmt.query_map([message_id], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let out = Withdrawn {
            stopped: names("'pending', 'deferred', 'held'")?,
            in_flight: names("'offered'")?,
        };
        self.tx.execute(
            "UPDATE forward_queue SET state = 'withdrawn', withdrawn_by = ?2,
                    updated_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE message_id = ?1 AND state IN ('pending', 'deferred', 'held')",
            params![message_id, by],
        )?;
        // In flight: withdrawn if the offer doesn't go through. And a stop
        // takes over from a kill, so undoing the kill doesn't send it.
        self.tx.execute(
            "UPDATE forward_queue SET withdrawn_by = ?2
             WHERE message_id = ?1
               AND ((state = 'offered' AND offered_by IS NOT NULL
                     AND (withdrawn_by IS NULL OR ?2 = 'stop'))
                    OR (state = 'withdrawn' AND withdrawn_by = 'kill' AND ?2 = 'stop'))",
            params![message_id, by],
        )?;
        Ok(out)
    }

    /// Offers to BBS partners that were in flight and never finished (the
    /// session ended without an answer, or the station stopped): back in
    /// the queue, held if the message is held now, or withdrawn if that was
    /// asked for meanwhile. Those of forwarding session `by` (its end), or
    /// (`None`) of every session: at startup, or as a partner's session
    /// starts, which holds the partner to itself, so any left are a gone
    /// session's. Each partner's, or (`None`) every one's; SMTP keeps its
    /// own (an `offered` email's outcome is unknown, for the sysop). Returns
    /// how many.
    pub fn release_offers(&self, partner: Option<&str>, by: Option<i64>) -> Result<usize> {
        Ok(self.tx.execute(
            &format!(
                "UPDATE forward_queue SET
                        state = CASE WHEN withdrawn_by IS NOT NULL THEN 'withdrawn'
                                     ELSE {WAITING_STATE} END,
                        offered_by = NULL,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                 WHERE state = 'offered' AND partner <> '{SMTP}'
                   AND (?1 IS NULL OR partner = ?1) AND (?2 IS NULL OR offered_by = ?2)"
            ),
            params![partner, by],
        )?)
    }

    /// What a station does as it starts, holding the station lock, so no
    /// session can own anything: BBS offers left in flight go back in their
    /// queues ([`release_offers`](Self::release_offers)), and email attempts
    /// left in flight lose their owner, their outcome unknown, for the sysop
    /// (`forward unresolved`, then `forward requeue`). Returns how many of
    /// each.
    pub fn recover_offers(&self) -> Result<(usize, usize)> {
        let released = self.release_offers(None, None)?;
        let uncertain = self.tx.execute(
            "UPDATE forward_queue SET offered_by = NULL
             WHERE state = 'offered' AND offered_by IS NOT NULL",
            [],
        )?;
        Ok((released, uncertain))
    }

    /// Claims one waiting delivery for forwarding session `by`.
    fn claim_row(
        &self,
        message_id: i64,
        partner: &str,
        recipient: Option<&str>,
        by: i64,
    ) -> Result<bool> {
        Ok(self.tx.execute(
            "UPDATE forward_queue SET state = 'offered', offered_by = ?4,
                    updated_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE message_id = ?1 AND partner = ?2 AND recipient = COALESCE(?3, '')
               AND state IN ('pending', 'deferred')",
            params![message_id, partner, recipient, by],
        )? == 1)
    }

    /// Undoes a kill: the filing is live again, under the area's next
    /// number (as a release gives one), so a reader that saw it go (an IMAP
    /// client's EXPUNGE) sees a new message rather than an old number
    /// coming back. Returns the new number, or `None` if it wasn't killed.
    /// For a filing that wasn't held: a held one's kill settled its
    /// deliveries, which this doesn't restore.
    pub fn unkill(&self, area_id: i64, uid: i64) -> Result<Option<i64>> {
        let revived = self.tx.execute(
            "UPDATE message_areas SET killed_at = NULL
             WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NOT NULL AND hold_reason IS NULL",
            params![area_id, uid],
        )?;
        if revived == 0 {
            return Ok(None);
        }
        // What the kill withdrew goes again: only that, not what its sender
        // stopped, as it was (its retry schedule kept), and held if the
        // message is held elsewhere. One in flight just goes on.
        self.tx.execute(
            &format!(
                "UPDATE forward_queue SET
                        state = CASE WHEN state = 'offered' THEN 'offered'
                                     ELSE {WAITING_STATE} END,
                        withdrawn_by = NULL,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER)
                 WHERE withdrawn_by = 'kill' AND state IN ('withdrawn', 'offered')
                   AND message_id =
                       (SELECT message_id FROM message_areas WHERE area_id = ?1 AND uid = ?2)"
            ),
            params![area_id, uid],
        )?;
        Ok(Some(self.renumber(area_id, uid)?))
    }

    /// Gives a released filing the area's next number, so it's new to every
    /// reader that couldn't see it: IMAP sessions learn of it as a new UID (a
    /// lower one would break their ordering), and one that could sees the old
    /// number go. Whoever had read it (a sysop who saw it held) still has.
    /// (F99)
    fn renumber(&self, area_id: i64, uid: i64) -> Result<i64> {
        // Who has read it under the old number, before anything changes.
        let readers: Vec<i64> = {
            let mut stmt = self.tx.prepare(
                "SELECT u.user_id FROM (SELECT user_id FROM read_marks WHERE area_id = ?1
                                        UNION SELECT user_id FROM read_exceptions
                                              WHERE area_id = ?1 AND uid = ?2) u
                 WHERE COALESCE((SELECT e.is_read FROM read_exceptions e
                                 WHERE e.user_id = u.user_id AND e.area_id = ?1 AND e.uid = ?2),
                                ?2 <= COALESCE((SELECT r.high_water_uid FROM read_marks r
                                                WHERE r.user_id = u.user_id AND r.area_id = ?1), 0))",
            )?;
            let rows = stmt.query_map(params![area_id, uid], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let new: i64 = self.tx.query_row(
            "UPDATE areas SET next_uid = next_uid + 1 WHERE id = ?1 RETURNING next_uid - 1",
            [area_id],
            |r| r.get(0),
        )?;
        self.tx.execute(
            "UPDATE message_areas SET uid = ?3 WHERE area_id = ?1 AND uid = ?2",
            params![area_id, uid, new],
        )?;
        self.tx.execute(
            "DELETE FROM read_exceptions WHERE area_id = ?1 AND uid = ?2",
            params![area_id, uid],
        )?;
        for user in readers {
            self.tx.execute(
                "INSERT INTO read_exceptions (user_id, area_id, uid, is_read) VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT (user_id, area_id, uid) DO UPDATE SET is_read = 1",
                params![user, area_id, new],
            )?;
        }
        Ok(new)
    }

    /// Holds a message in an area with a reason, or releases it (`None`).
    /// Holding stops its deliveries not yet tried; releasing the last held
    /// copy sends what waited (F31). A release also gives the message a new
    /// number in the area (F99).
    pub fn set_hold(&self, area_id: i64, uid: i64, hold: Option<&Hold>) -> Result<bool> {
        let Some((message_id, was)) = self.filing(area_id, uid)? else { return Ok(false) };
        let (reason, detail) = match hold {
            Some(h) => {
                let (r, d) = h.columns();
                (Some(r), d)
            }
            None => (None, None),
        };
        self.tx.execute(
            "UPDATE message_areas SET hold_reason = ?3, hold_detail = ?4
             WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NULL",
            params![area_id, uid, reason, detail],
        )?;
        if hold.is_some() {
            self.tx.execute(
                "UPDATE forward_queue SET state = 'held'
                 WHERE message_id = ?1 AND state IN ('pending', 'deferred')",
                [message_id],
            )?;
        } else {
            self.settle_held(message_id, false)?;
            if was.is_some() {
                self.renumber(area_id, uid)?;
            }
        }
        Ok(true)
    }

    /// Releases `uid` if it's held, as [`set_hold`](Self::set_hold) with no
    /// hold does, and says what it became. `None` if it isn't there or isn't
    /// held.
    pub fn release(&self, area_id: i64, uid: i64) -> Result<Option<Released>> {
        let Some((message_id, Some(reason))) = self.filing(area_id, uid)? else { return Ok(None) };
        let was_loop = reason == "loop";
        self.set_hold(area_id, uid, None)?;
        let now: i64 = self.tx.query_row(
            "SELECT uid FROM message_areas
             WHERE area_id = ?1 AND message_id = ?2 AND killed_at IS NULL
             ORDER BY uid DESC LIMIT 1",
            params![area_id, message_id],
            |r| r.get(0),
        )?;
        Ok(Some(Released { message_id, was_uid: uid, uid: now, was_loop }))
    }

    /// Records that an imported message was held in JNOS for something other
    /// than a loop, so its release routes it (JNOS's queues aren't carried
    /// over): the import calls this, and nothing else does. `forwarded`:
    /// the partners JNOS had already sent it to. A second call (the same
    /// message held in another area) adds their marks to the first's.
    pub fn mark_import_release(&self, message_id: i64, forwarded: &[String]) -> Result<()> {
        let mut all: Vec<String> = self
            .tx
            .query_row(
                "SELECT forwarded FROM import_release WHERE message_id = ?1",
                [message_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|f| f.lines().map(String::from).collect())
            .unwrap_or_default();
        for f in forwarded {
            let f = f.trim().to_ascii_uppercase();
            if !f.is_empty() && !all.contains(&f) {
                all.push(f);
            }
        }
        self.tx.execute(
            "INSERT INTO import_release (message_id, forwarded) VALUES (?1, ?2)
             ON CONFLICT (message_id) DO UPDATE SET forwarded = excluded.forwarded",
            params![message_id, all.join("\n")],
        )?;
        Ok(())
    }

    /// An imported held message that is due to be routed now: marked by the
    /// import, not settled yet, and with no live copy still held (it waits
    /// for the last). `None` for any other.
    pub fn due_import_release(&self, message_id: i64) -> Result<Option<Unrouted>> {
        Ok(self
            .tx
            .query_row(
                "SELECT m.bid, m.kind, m.to_addr, m.from_addr, m.raw, i.forwarded
                 FROM import_release i JOIN messages m ON m.id = i.message_id
                 WHERE i.message_id = ?1 AND i.state = 'due'
                   AND NOT EXISTS (SELECT 1 FROM message_areas a
                                   WHERE a.message_id = i.message_id AND a.killed_at IS NULL
                                     AND a.hold_reason IS NOT NULL)",
                [message_id],
                |r| {
                    Ok(Unrouted {
                        bid: r.get(0)?,
                        kind: r.get::<_, Option<String>>(1)?.and_then(|k| k.chars().next()),
                        to_addr: r.get(2)?,
                        from_addr: r.get(3)?,
                        raw: r.get(4)?,
                        forwarded: r
                            .get::<_, String>(5)?
                            .lines()
                            .filter(|l| !l.is_empty())
                            .map(String::from)
                            .collect(),
                    })
                },
            )
            .optional()?)
    }

    /// Settles an imported held message's release, once: a row that's due
    /// becomes `how`, with `note`. Returns whether it was due.
    pub fn settle_import_release(
        &self,
        message_id: i64,
        how: ImportRelease,
        note: Option<&str>,
    ) -> Result<bool> {
        Ok(self.tx.execute(
            "UPDATE import_release SET state = ?2, note = ?3,
                    settled_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE message_id = ?1 AND state = 'due'",
            params![message_id, how.as_str(), note],
        )? > 0)
    }

    /// Releases every held message in an area whose hold reason is `reason`, or
    /// every held message if `reason` is `None`. Returns how many.
    pub fn release_all(&self, area_id: i64, reason: Option<&str>) -> Result<usize> {
        Ok(self.release_all_numbered(area_id, reason)?.len())
    }

    /// [`release_all`](Self::release_all), saying what each became.
    pub fn release_all_numbered(
        &self,
        area_id: i64,
        reason: Option<&str>,
    ) -> Result<Vec<Released>> {
        let held: Vec<(i64, i64, String)> = {
            let mut stmt = self.tx.prepare(
                "SELECT message_id, uid, hold_reason FROM message_areas
                 WHERE area_id = ?1 AND killed_at IS NULL AND hold_reason IS NOT NULL
                   AND (?2 IS NULL OR hold_reason = ?2)
                 ORDER BY uid",
            )?;
            let rows = stmt
                .query_map(params![area_id, reason], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        self.tx.execute(
            "UPDATE message_areas SET hold_reason = NULL, hold_detail = NULL
             WHERE area_id = ?1 AND killed_at IS NULL AND hold_reason IS NOT NULL
               AND (?2 IS NULL OR hold_reason = ?2)",
            params![area_id, reason],
        )?;
        let mut out = Vec::with_capacity(held.len());
        for (id, uid, reason) in held {
            self.settle_held(id, false)?;
            let now = self.renumber(area_id, uid)?;
            out.push(Released {
                message_id: id,
                was_uid: uid,
                uid: now,
                was_loop: reason == "loop",
            });
        }
        Ok(out)
    }

    /// Whether moving `uid` from `from_area` to `to_area` would meet a live
    /// copy there with a different hold state: the target's number if so.
    pub fn refile_conflict(&self, from_area: i64, uid: i64, to_area: i64) -> Result<Option<i64>> {
        if from_area == to_area {
            return Ok(None);
        }
        Ok(self
            .tx
            .query_row(
                "SELECT t.uid FROM message_areas s JOIN message_areas t
                   ON t.message_id = s.message_id AND t.area_id = ?3 AND t.killed_at IS NULL
                 WHERE s.area_id = ?1 AND s.uid = ?2 AND s.killed_at IS NULL
                   AND (s.hold_reason IS NULL) <> (t.hold_reason IS NULL)",
                params![from_area, uid, to_area],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Copies a message into another area (`keep` true) or moves it there,
    /// all in this transaction. A move removes the source only once the
    /// message is live in the target. A killed copy in the target doesn't
    /// count: it's replaced by a live one under a new number (an IMAP client
    /// was told the old number is gone, and it must not come back). A move
    /// onto a live copy held differently changes nothing
    /// ([`Refiled::Conflict`]).
    pub fn copy_or_move(
        &self,
        from_area: i64,
        uid: i64,
        to_area: i64,
        keep: bool,
    ) -> Result<Refiled> {
        let row: Option<(i64, Option<String>, Option<String>)> = self
            .tx
            .query_row(
                "SELECT message_id, hold_reason, hold_detail FROM message_areas
                 WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NULL",
                params![from_area, uid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((message_id, reason, detail)) = row else { return Ok(Refiled::NoSource) };
        if !keep && let Some(there) = self.refile_conflict(from_area, uid, to_area)? {
            return Ok(Refiled::Conflict(there));
        }
        let live: Option<i64> = self
            .tx
            .query_row(
                "SELECT uid FROM message_areas
                 WHERE message_id = ?1 AND area_id = ?2 AND killed_at IS NULL",
                params![message_id, to_area],
                |r| r.get(0),
            )
            .optional()?;
        let result = match live {
            Some(existing) => Refiled::AlreadyThere(existing),
            None => {
                self.tx.execute(
                    "DELETE FROM message_areas
                     WHERE message_id = ?1 AND area_id = ?2 AND killed_at IS NOT NULL",
                    params![message_id, to_area],
                )?;
                let hold = match reason.as_deref() {
                    None => None,
                    Some("age") => Some(Hold::Age),
                    Some("loop") => Some(Hold::Loop),
                    Some("rule") => Some(Hold::Rule(detail.unwrap_or_default())),
                    Some("manual") => Some(Hold::Manual),
                    Some(_) => Some(Hold::Other(detail.unwrap_or_default())),
                };
                Refiled::Copied(self.add_to_area(message_id, to_area, hold.as_ref())?)
            }
        };
        // The message is live in the target now, either way: a move can let
        // go of the source.
        if !keep && from_area != to_area {
            self.tx.execute(
                "DELETE FROM message_areas WHERE area_id = ?1 AND uid = ?2",
                params![from_area, uid],
            )?;
        }
        Ok(result)
    }

    /// Deletes the messages killed everywhere before `cutoff` that nothing
    /// needs (see the rule above `PURGEABLE`), with their filings, read
    /// exceptions, finished deliveries, Sent removals (F138), and import
    /// release marks (export `import_release` first to keep them). BID
    /// history stays, so their BIDs are still refused as duplicates, and no
    /// area's numbering goes back, so no UID is used twice.
    pub fn purge(&self, cutoff: i64) -> Result<Purge> {
        self.tx.execute("CREATE TEMP TABLE IF NOT EXISTS purging (id INTEGER PRIMARY KEY)", [])?;
        self.tx.execute("DELETE FROM purging", [])?;
        self.tx.execute(&format!("INSERT INTO purging (id) {PURGEABLE}"), [cutoff])?;
        let (messages, raw_bytes): (i64, i64) = self.tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(raw)), 0) FROM messages
             WHERE id IN (SELECT id FROM purging)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // Their BIDs are remembered first, however they were stored, so a
        // copy offered again is still refused.
        self.tx.execute(
            "INSERT OR IGNORE INTO bid_history (bid, first_seen, source)
             SELECT bid, COALESCE(received_at, date_sent, CAST(strftime('%s', 'now') AS INTEGER)),
                    'purge'
             FROM messages WHERE id IN (SELECT id FROM purging) AND bid IS NOT NULL",
            [],
        )?;
        self.tx.execute(
            "DELETE FROM read_exceptions WHERE EXISTS (
                 SELECT 1 FROM message_areas ma
                 WHERE ma.message_id IN (SELECT id FROM purging)
                   AND ma.area_id = read_exceptions.area_id AND ma.uid = read_exceptions.uid)",
            [],
        )?;
        let filings = self
            .tx
            .execute("DELETE FROM message_areas WHERE message_id IN (SELECT id FROM purging)", [])?
            as i64;
        let deliveries = self
            .tx
            .execute("DELETE FROM forward_queue WHERE message_id IN (SELECT id FROM purging)", [])?
            as i64;
        self.tx
            .execute("DELETE FROM sent_hidden WHERE message_id IN (SELECT id FROM purging)", [])?;
        self.tx.execute(
            "DELETE FROM import_release WHERE message_id IN (SELECT id FROM purging)",
            [],
        )?;
        self.tx.execute("DELETE FROM messages WHERE id IN (SELECT id FROM purging)", [])?;
        self.tx.execute("DELETE FROM purging", [])?;
        Ok(Purge { messages, raw_bytes, filings, deliveries })
    }

    /// The next value of a named counter, starting at 1.
    pub fn next_counter(&self, name: &str) -> Result<i64> {
        Ok(self.tx.query_row(
            "INSERT INTO counters (name, value) VALUES (?1, 1)
             ON CONFLICT (name) DO UPDATE SET value = value + 1 RETURNING value",
            [name],
            |r| r.get(0),
        )?)
    }

    /// Raises a counter to at least `value`, so [`Tx::next_counter`] hands
    /// out only numbers above it. Never lowers one.
    pub fn raise_counter(&self, name: &str, value: i64) -> Result<()> {
        self.tx.execute(
            "INSERT INTO counters (name, value) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET value = max(value, excluded.value)",
            params![name, value],
        )?;
        Ok(())
    }

    pub fn set_password_hash(&self, user_id: i64, hash: &str) -> Result<()> {
        self.tx
            .execute("UPDATE users SET password_hash = ?2 WHERE id = ?1", params![user_id, hash])?;
        Ok(())
    }

    /// Puts chosen deliveries of a message back in a partner's queue, and
    /// reports every delivery it has there: address, prior state, and
    /// whether it was put back. Sent and held deliveries are never put back
    /// (F102, F103). An empty report: the message isn't in that queue.
    pub fn requeue_deliveries(
        &self,
        message_id: i64,
        partner: &str,
        which: Requeue<'_>,
    ) -> Result<Vec<Requeued>> {
        // An offer a session owns is in flight (or left so by a stop, until
        // the next start settles it): its session records its outcome, and
        // nothing here may take it from it. An offered one without an owner
        // was cut off by a stop, its outcome unknown: the sysop's to decide.
        let rows: Vec<(String, String, String, bool)> = {
            let mut stmt = self.tx.prepare(
                "SELECT q.recipient, COALESCE(NULLIF(q.recipient, ''), m.to_addr, ''), q.state,
                        q.state = 'offered' AND q.offered_by IS NOT NULL
                 FROM forward_queue q JOIN messages m ON m.id = q.message_id
                 WHERE q.message_id = ?1 AND q.partner = ?2 ORDER BY q.recipient",
            )?;
            let rows = stmt.query_map(params![message_id, partner], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let retryable = |state: &str, owned: bool| {
            !owned
                && matches!(state, "offered" | "rejected" | "declined" | "deferred" | "withdrawn")
        };
        let uncertain = rows.iter().filter(|(_, _, s, owned)| s == "offered" && !owned).count();
        let single = rows.len() == 1;
        let chosen = |address: &str, state: &str| match which {
            Requeue::Uncertain if uncertain > 0 => state == "offered",
            Requeue::Uncertain => single,
            Requeue::To(a) => address.eq_ignore_ascii_case(a.trim()),
            Requeue::All => true,
        };
        let mut out = Vec::with_capacity(rows.len());
        for (recipient, address, state, owned) in rows {
            let requeued = retryable(&state, owned) && chosen(&address, &state);
            let mut now = state.clone();
            if requeued {
                // A sysop's requeue starts a new retry window (F129), or,
                // while the message is held, waits for its release, which
                // starts one.
                now = self.tx.query_row(
                    &format!(
                        "UPDATE forward_queue SET
                                state = CASE WHEN {HELD} THEN 'held' ELSE 'pending' END,
                                withdrawn_by = NULL, offered_by = NULL, next_attempt_at = NULL,
                                updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                                eligible_at = CASE WHEN {HELD} THEN NULL
                                              ELSE CAST(strftime('%s', 'now') AS INTEGER) END
                         WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3
                         RETURNING state"
                    ),
                    params![message_id, partner, recipient],
                    |r| r.get(0),
                )?;
            }
            out.push(Requeued { address, was: state, requeued, now, in_flight: owned });
        }
        Ok(out)
    }

    /// A user's page length: `None` automatic, `Some(0)` off.
    pub fn set_page_lines(&self, user_id: i64, lines: Option<i64>) -> Result<()> {
        self.tx
            .execute("UPDATE users SET page_lines = ?2 WHERE id = ?1", params![user_id, lines])?;
        Ok(())
    }

    pub fn set_roles(&self, user_id: i64, roles: &str) -> Result<()> {
        self.tx.execute("UPDATE users SET roles = ?2 WHERE id = ?1", params![user_id, roles])?;
        Ok(())
    }

    /// Updates the fields a user registers. `None` leaves a field unchanged;
    /// a blank one clears it.
    pub fn update_profile(
        &self,
        user_id: i64,
        name: Option<&str>,
        home_bbs: Option<&str>,
        email: Option<&str>,
        expert: Option<bool>,
    ) -> Result<()> {
        let set = |v: Option<&str>| v.map(|v| v.trim().to_string());
        self.tx.execute(
            "UPDATE users SET
                 name = CASE WHEN ?2 IS NULL THEN name ELSE NULLIF(?2, '') END,
                 home_bbs = CASE WHEN ?3 IS NULL THEN home_bbs ELSE NULLIF(?3, '') END,
                 email = CASE WHEN ?4 IS NULL THEN email ELSE NULLIF(?4, '') END,
                 expert = COALESCE(?5, expert)
             WHERE id = ?1",
            params![user_id, set(name), set(home_bbs), set(email), expert],
        )?;
        Ok(())
    }

    pub fn touch_login(&self, user_id: i64, at: i64) -> Result<()> {
        self.tx
            .execute("UPDATE users SET last_login_at = ?2 WHERE id = ?1", params![user_id, at])?;
        Ok(())
    }

    /// The id of the user with this login, creating a bare account if there is
    /// none. Never changes an existing account.
    pub fn ensure_user(&self, login: &str, callsign: Option<&str>) -> Result<i64> {
        self.tx.execute(
            "INSERT INTO users (login, callsign, created_at)
             VALUES (?1, ?2, CAST(strftime('%s', 'now') AS INTEGER))
             ON CONFLICT (login) DO NOTHING",
            params![login, callsign],
        )?;
        Ok(self.tx.query_row("SELECT id FROM users WHERE login = ?1", [login], |r| r.get(0))?)
    }

    /// Kills bulletins sent (or, failing that, received) before `cutoff` (epoch
    /// seconds), in every area. Held messages are left for the sysop. Returns how
    /// many area entries were killed.
    /// A bulletin of unknown age (no date sent, no arrival time) is never
    /// expired: its age can't be known (F47).
    pub fn expire_bulletins(&self, cutoff: i64) -> Result<usize> {
        Ok(self.tx.execute(
            "UPDATE message_areas SET killed_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE killed_at IS NULL AND hold_reason IS NULL
               AND message_id IN (SELECT id FROM messages WHERE kind = 'B'
                                  AND COALESCE(date_sent, received_at) < ?1)",
            [cutoff],
        )?)
    }

    /// Queues a message for a partner, to its own `To`. Queuing it twice is
    /// harmless.
    pub fn queue_forward(&self, message_id: i64, partner: &str) -> Result<()> {
        self.queue_delivery(message_id, partner, None, false)
    }

    /// Queues one delivery: to `recipient` (`None`: the message's own `To`),
    /// waiting for a hold's release if `held`. Queuing it again is harmless;
    /// queuing it ready releases one that was waiting.
    pub fn queue_delivery(
        &self,
        message_id: i64,
        partner: &str,
        recipient: Option<&str>,
        held: bool,
    ) -> Result<()> {
        let recipient = recipient.unwrap_or("");
        self.tx.execute(
            "INSERT INTO forward_queue
                 (message_id, partner, recipient, state, updated_at, eligible_at)
             VALUES (?1, ?2, ?3, CASE WHEN ?4 THEN 'held' ELSE 'pending' END,
                     CAST(strftime('%s', 'now') AS INTEGER),
                     CASE WHEN ?4 THEN NULL ELSE CAST(strftime('%s', 'now') AS INTEGER) END)
             ON CONFLICT (message_id, partner, recipient) DO UPDATE SET state = 'pending',
                     eligible_at = excluded.eligible_at
                 WHERE forward_queue.state = 'held' AND excluded.state = 'pending'",
            params![message_id, partner, recipient, held],
        )?;
        Ok(())
    }

    /// Records how a message's offer to a BBS partner went: `sent`,
    /// `rejected` or `declined` (final), or `deferred` (counts an attempt). A BBS partner
    /// gets each message once, so this is its one delivery; SMTP deliveries
    /// are per recipient and set with
    /// [`set_delivery_state`](Self::set_delivery_state), so SMTP is refused
    /// here (F111). Returns how many rows changed (0 or 1).
    pub fn set_offer_state(&self, message_id: i64, partner: &str, state: &str) -> Result<usize> {
        if partner.eq_ignore_ascii_case(SMTP) {
            return Err(crate::StoreError::Invalid(
                "SMTP deliveries are set one recipient at a time".into(),
            ));
        }
        // The one row, whatever address it carries (a rewrite's, say). One
        // held or withdrawn isn't touched: it wasn't offered. An offer that
        // didn't go (deferred) ends withdrawn if that was asked for while it
        // was in flight, or held if the message was held meanwhile.
        Ok(self.tx.execute(
            &format!(
                "UPDATE forward_queue SET
                        state = CASE WHEN ?3 NOT IN ('deferred', 'pending') THEN ?3
                                     WHEN withdrawn_by IS NOT NULL THEN 'withdrawn'
                                     WHEN {HELD} THEN 'held'
                                     ELSE ?3 END,
                        offered_by = NULL,
                        withdrawn_by = CASE WHEN ?3 IN ('deferred', 'pending')
                                            THEN withdrawn_by END,
                        attempts = attempts + CASE WHEN ?3 = 'deferred' THEN 1 ELSE 0 END,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                        next_attempt_at = NULL
                 WHERE message_id = ?1 AND partner = ?2 AND state NOT IN ('held', 'withdrawn')"
            ),
            params![message_id, partner, state],
        )?)
    }

    /// Sets one delivery's state, and for a deferral when to try again
    /// (`next_attempt`, epoch seconds; `None`: whenever it's next asked for).
    /// A delivery waiting for a hold isn't touched: it hasn't been tried.
    /// Returns whether it changed.
    pub fn set_delivery_state(
        &self,
        key: &QueueKey,
        state: &str,
        next_attempt: Option<i64>,
    ) -> Result<bool> {
        Ok(self.set_state(key, state, next_attempt)? == 1)
    }

    /// Records how a claimed attempt ended: only while the delivery is still
    /// `offered`, so a late result can't overwrite a newer decision (a sysop's
    /// requeue, say). Returns whether it was recorded (F98).
    pub fn finish_delivery(
        &self,
        key: &QueueKey,
        state: &str,
        next_attempt: Option<i64>,
    ) -> Result<bool> {
        // An attempt that didn't go ends withdrawn if that was asked for
        // while it was in flight, or held if the message was held meanwhile.
        Ok(self.tx.execute(
            &format!(
                "UPDATE forward_queue SET
                        state = CASE WHEN ?4 NOT IN ('deferred', 'pending') THEN ?4
                                     WHEN withdrawn_by IS NOT NULL THEN 'withdrawn'
                                     WHEN {HELD} THEN 'held'
                                     ELSE ?4 END,
                        offered_by = NULL,
                        withdrawn_by = CASE WHEN ?4 IN ('deferred', 'pending')
                                            THEN withdrawn_by END,
                        attempts = attempts + CASE WHEN ?4 = 'deferred' THEN 1 ELSE 0 END,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                        next_attempt_at = ?5
                 WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3 AND state = 'offered'"
            ),
            params![key.message_id, key.partner, key.column(), state, next_attempt],
        )? == 1)
    }

    /// Notes that an attempt at this delivery went to the end of data and
    /// got no final reply: `what` says from where and how it ended.
    pub fn note_unconfirmed(&self, key: &QueueKey, what: &str) -> Result<()> {
        self.tx.execute(
            "UPDATE forward_queue SET unconfirmed = ?4,
                    unconfirmed_at = CAST(strftime('%s', 'now') AS INTEGER)
             WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3",
            params![key.message_id, key.partner, key.column(), what],
        )?;
        Ok(())
    }

    fn set_state(&self, key: &QueueKey, state: &str, next_attempt: Option<i64>) -> Result<usize> {
        Ok(self.tx.execute(
            "UPDATE forward_queue SET state = ?4,
                    attempts = attempts + CASE WHEN ?4 = 'deferred' THEN 1 ELSE 0 END,
                    updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                    next_attempt_at = ?5
             WHERE message_id = ?1 AND partner = ?2 AND recipient = ?3
               AND state NOT IN ('held', 'withdrawn')",
            params![key.message_id, key.partner, key.column(), state, next_attempt],
        )?)
    }

    /// After a release or a kill: a message's deliveries waiting for a hold
    /// go once none of its copies is held any more. Released, they're queued;
    /// killed (`refused`), they're dropped, as the sysop turned it away.
    fn settle_held(&self, message_id: i64, refused: bool) -> Result<()> {
        let held: i64 = self.tx.query_row(
            "SELECT COUNT(*) FROM message_areas
             WHERE message_id = ?1 AND killed_at IS NULL AND hold_reason IS NOT NULL",
            [message_id],
            |r| r.get(0),
        )?;
        if held > 0 {
            return Ok(());
        }
        self.settle_wp(message_id, refused)?;
        if refused {
            self.tx.execute(
                "DELETE FROM forward_queue WHERE message_id = ?1 AND state = 'held'",
                [message_id],
            )?;
            // In flight as the sysop refuses it: if that offer doesn't go
            // through, it's withdrawn, for good (a sender's stop stands as it
            // is). One that goes through went.
            self.tx.execute(
                "UPDATE forward_queue SET withdrawn_by = 'refused'
                 WHERE message_id = ?1 AND state = 'offered'
                   AND (withdrawn_by IS NULL OR withdrawn_by = 'kill')",
                [message_id],
            )?;
        } else {
            self.tx.execute(
                "UPDATE forward_queue SET state = 'pending', next_attempt_at = NULL,
                        updated_at = CAST(strftime('%s', 'now') AS INTEGER),
                        eligible_at = CAST(strftime('%s', 'now') AS INTEGER)
                 WHERE message_id = ?1 AND state = 'held'",
                [message_id],
            )?;
        }
        Ok(())
    }

    /// The message filed as `uid` in an area, and its hold reason, if live.
    fn filing(&self, area_id: i64, uid: i64) -> Result<Option<(i64, Option<String>)>> {
        Ok(self
            .tx
            .query_row(
                "SELECT message_id, hold_reason FROM message_areas
                 WHERE area_id = ?1 AND uid = ?2 AND killed_at IS NULL",
                params![area_id, uid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// True if this BID is in the history or on a stored message, including
    /// those stored in this transaction.
    pub fn bid_taken(&self, bid: &str) -> Result<bool> {
        Ok(self.tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM bid_history WHERE bid = ?1)
                 OR EXISTS (SELECT 1 FROM messages WHERE bid = ?1)",
            [bid],
            |r| r.get(0),
        )?)
    }

    /// The id of the named area, if it exists.
    pub fn find_area(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .tx
            .query_row("SELECT id FROM areas WHERE name = ?1", [name], |r| r.get(0))
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewMessage, UserRecord};

    fn setup() -> (Store, i64, i64) {
        let mut s = Store::open_in_memory().unwrap();
        let (user, area) = s
            .transaction(|tx| {
                let user =
                    tx.upsert_user(&UserRecord { login: "Q1ABC".into(), ..Default::default() })?;
                let area = tx.ensure_area("tech", Some("Technical"), AreaKind::Public, true)?;
                for i in 1..=5 {
                    let m = tx.insert_message(&NewMessage {
                        bid: Some(format!("{i}_Q2XYZ")),
                        kind: Some('B'),
                        subject: Some(format!("message {i}")),
                        raw: format!("Subject: message {i}\r\n\r\nbody\r\n").into_bytes(),
                        origin: "test".into(),
                        ..Default::default()
                    })?;
                    tx.add_to_area(m, area, if i == 5 { Some(&Hold::Age) } else { None })?;
                }
                Ok((user, area))
            })
            .unwrap();
        (s, user, area)
    }

    /// The state of message `id`'s delivery to Q2XYZ.
    fn state(s: &Store, id: i64) -> String {
        s.offer_state(id, "Q2XYZ").unwrap().unwrap()
    }

    /// A hold and a withdrawal are separate decisions; neither undoes the
    /// other, in either order. Stopped while held: still stopped once the
    /// hold is released. Stopped, then held, then requeued by the sysop: it
    /// waits for the release, then goes.
    #[test]
    fn a_hold_and_a_stop_both_stand() {
        let (mut s, _, area) = setup();
        s.transaction(|tx| {
            tx.queue_forward(1, "Q2XYZ")?;
            tx.queue_forward(2, "Q2XYZ")
        })
        .unwrap();
        s.transaction(|tx| {
            tx.set_hold(area, 1, Some(&Hold::Manual))?;
            tx.withdraw_unsent(1)
        })
        .unwrap();
        assert_eq!(state(&s, 1), "withdrawn");
        s.transaction(|tx| tx.set_hold(area, 1, None)).unwrap();
        assert_eq!(state(&s, 1), "withdrawn", "the release didn't undo the stop");

        s.transaction(|tx| {
            tx.withdraw_unsent(2)?;
            tx.set_hold(area, 2, Some(&Hold::Manual))
        })
        .unwrap();
        let requeued = s.transaction(|tx| tx.requeue_deliveries(2, "Q2XYZ", Requeue::All)).unwrap();
        assert!(requeued[0].requeued);
        assert_eq!(state(&s, 2), "held", "the requeue didn't undo the hold");
        assert!(s.forward_queue("Q2XYZ", 10).unwrap().is_empty());
        s.transaction(|tx| tx.set_hold(area, 2, None)).unwrap();
        assert_eq!(state(&s, 2), "pending");
    }

    /// KU restores what its kill withdrew, as it was (a deferred one keeps
    /// its retry time), and nothing else: not what the sender stopped
    /// before the kill, nor a delivery withdrawn before migration 17
    /// recorded why.
    #[test]
    fn undoing_a_kill_restores_only_what_it_withdrew() {
        let (mut s, _, area) = setup();
        s.transaction(|tx| {
            for id in 1..=3 {
                tx.queue_forward(id, "Q2XYZ")?;
            }
            tx.set_delivery_state(
                &QueueKey::new(1, "Q2XYZ", None),
                "deferred",
                Some(4_000_000_000),
            )?;
            tx.withdraw_unsent(2).map(|_| ())
        })
        .unwrap();
        let killed: Vec<Withdrawn> = s
            .transaction(|tx| {
                (1..=3).map(|uid| Ok(tx.kill_withdrawing(area, uid)?.unwrap())).collect()
            })
            .unwrap();
        assert_eq!(killed[0].stopped, ["Q2XYZ"]);
        assert!(killed[1].is_empty(), "the sender had already stopped it");
        s.conn
            .execute("UPDATE forward_queue SET withdrawn_by = NULL WHERE message_id = 3", [])
            .unwrap();
        s.transaction(|tx| {
            for uid in 1..=3 {
                tx.unkill(area, uid)?.unwrap();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(state(&s, 1), "deferred");
        let next: Option<i64> = s
            .conn
            .query_row("SELECT next_attempt_at FROM forward_queue WHERE message_id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(next, Some(4_000_000_000), "its retry schedule kept");
        assert_eq!(state(&s, 2), "withdrawn", "the sender's stop stands");
        assert_eq!(state(&s, 3), "withdrawn", "withdrawn for no recorded reason: left alone");
    }

    /// A stop that comes while an offer is in flight waits on its outcome:
    /// one that went is recorded sent; one deferred, or never finished, is
    /// withdrawn; one not stopped goes back in the queue. A kill's request
    /// is the sender's stop once they ask too, so KU doesn't lift it.
    #[test]
    fn a_stop_in_flight_waits_on_the_offer() {
        let (mut s, _, area) = setup();
        s.transaction(|tx| (1..=4).try_for_each(|id| tx.queue_forward(id, "Q2XYZ"))).unwrap();
        assert_eq!(s.claim_offers("Q2XYZ", 0, 10, 1).unwrap().len(), 4);
        let w = s.transaction(|tx| tx.withdraw_unsent(1)).unwrap();
        assert_eq!(w.in_flight, ["Q2XYZ"]);
        assert!(w.stopped.is_empty());
        s.transaction(|tx| {
            tx.withdraw_unsent(2)?;
            tx.kill_withdrawing(area, 3)?;
            tx.withdraw_unsent(3)?;
            tx.unkill(area, 3)?;
            tx.set_offer_state(1, "Q2XYZ", "sent")?;
            tx.set_offer_state(2, "Q2XYZ", "deferred")?;
            tx.release_offers(Some("Q2XYZ"), None)
        })
        .unwrap();
        assert_eq!(state(&s, 1), "sent", "it went: recorded as it happened");
        let owners: i64 = s
            .conn
            .query_row("SELECT COUNT(offered_by) FROM forward_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owners, 0, "only an offer in flight has an owning session");
        assert_eq!(state(&s, 2), "withdrawn", "deferred after the stop");
        assert_eq!(state(&s, 3), "withdrawn", "never finished; the KU didn't lift the stop");
        assert_eq!(state(&s, 4), "pending", "never finished, not stopped: back in the queue");
        // What's withdrawn isn't claimed again.
        let next: Vec<i64> =
            s.claim_offers("Q2XYZ", 0, 10, 1).unwrap().iter().map(|m| m.message_id).collect();
        assert_eq!(next, [4]);
    }

    /// The sysop holds each of three messages in flight and kills its last
    /// held copy: the one confirmed stays sent; the one deferred and the
    /// one never finished (put back as at a restart) are withdrawn, not
    /// offered again.
    #[test]
    fn killing_the_last_held_copy_stops_what_is_in_flight() {
        let (mut s, _, area) = setup();
        s.transaction(|tx| (1..=3).try_for_each(|id| tx.queue_forward(id, "Q2XYZ"))).unwrap();
        assert_eq!(s.claim_offers("Q2XYZ", 0, 10, 1).unwrap().len(), 3);
        s.transaction(|tx| {
            for uid in 1..=3 {
                assert!(tx.set_hold(area, uid, Some(&Hold::Manual))?);
                assert!(tx.kill(area, uid)?);
            }
            tx.set_offer_state(1, "Q2XYZ", "sent")?;
            tx.set_offer_state(2, "Q2XYZ", "deferred")?;
            tx.release_offers(Some("Q2XYZ"), None)
        })
        .unwrap();
        assert_eq!(state(&s, 1), "sent", "a confirmed delivery stays sent");
        let due = s
            .forward_queue("Q2XYZ", 10)
            .unwrap()
            .into_iter()
            .map(|m| m.message_id)
            .collect::<Vec<_>>();
        assert!(due.is_empty(), "killed held messages became eligible again: {due:?}");
        assert_eq!(state(&s, 2), "withdrawn");
        assert_eq!(state(&s, 3), "withdrawn");
    }

    /// A refusal is final: undoing the kill of another filing of the same
    /// message (one that wasn't held) doesn't send what was refused, and a
    /// sender's stop already asked for stays as it was.
    #[test]
    fn a_refusal_outlasts_an_undone_kill_and_keeps_a_stop() {
        let (mut s, _, area) = setup();
        let other =
            s.transaction(|tx| tx.ensure_area("other", None, AreaKind::Public, true)).unwrap();
        let second = s
            .transaction(|tx| {
                tx.queue_forward(1, "Q2XYZ")?;
                tx.queue_forward(2, "Q2XYZ")?;
                tx.add_to_area(1, other, None)
            })
            .unwrap();
        assert_eq!(s.claim_offers("Q2XYZ", 0, 10, 1).unwrap().len(), 2);
        s.transaction(|tx| {
            // 1: filed twice; the plain copy killed, then the held one.
            tx.kill(other, second)?;
            tx.set_hold(area, 1, Some(&Hold::Manual))?;
            tx.kill(area, 1)?;
            tx.unkill(other, second)?;
            // 2: its sender stopped it, then the sysop refused it.
            tx.withdraw_unsent(2)?;
            tx.set_hold(area, 2, Some(&Hold::Manual))?;
            tx.kill(area, 2)?;
            tx.release_offers(Some("Q2XYZ"), None)
        })
        .unwrap();
        assert_eq!(state(&s, 1), "withdrawn", "the undone kill didn't lift the refusal");
        let by: Option<String> = s
            .conn
            .query_row("SELECT withdrawn_by FROM forward_queue WHERE message_id = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(by.as_deref(), Some("stop"), "the sender's stop stands as it was");
    }

    /// A station starting recovers what it left in flight: BBS offers go
    /// back; email attempts keep their state but lose their owner, so a
    /// sysop may requeue them. A requeue never takes an owned one.
    #[test]
    fn a_start_settles_what_was_left_in_flight() {
        let (mut s, _, _) = setup();
        let key = QueueKey::new(1, "SMTP", Some("q3def@example.org"));
        s.transaction(|tx| {
            tx.queue_delivery(1, "SMTP", Some("q3def@example.org"), false)?;
            tx.queue_forward(2, "Q2XYZ")
        })
        .unwrap();
        assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
        let owner = s.next_offer_session().unwrap();
        assert_eq!(s.claim_offers("Q2XYZ", 0, 10, owner).unwrap().len(), 1);
        let held = s.transaction(|tx| tx.requeue_deliveries(1, "SMTP", Requeue::All)).unwrap();
        assert!(!held[0].requeued && held[0].in_flight, "an owned attempt isn't taken");
        assert_eq!(s.transaction(|tx| tx.recover_offers()).unwrap(), (1, 1));
        assert_eq!(state(&s, 2), "pending");
        assert_eq!(s.delivery_state(&key).unwrap().as_deref(), Some("offered"));
        let r = s.transaction(|tx| tx.requeue_deliveries(1, "SMTP", Requeue::Uncertain)).unwrap();
        assert!(r[0].requeued && r[0].now == "pending", "{r:?}");
    }

    /// The same for email in flight: refused, and the attempt deferred, it's
    /// withdrawn.
    #[test]
    fn a_refusal_stops_an_email_in_flight() {
        let (mut s, _, area) = setup();
        let key = QueueKey::new(1, "SMTP", Some("q3def@example.org"));
        s.transaction(|tx| tx.queue_delivery(1, "SMTP", Some("q3def@example.org"), false)).unwrap();
        assert!(s.claim_delivery(&key, i64::MAX).unwrap().is_some());
        s.transaction(|tx| {
            tx.set_hold(area, 1, Some(&Hold::Manual))?;
            tx.kill(area, 1)?;
            tx.finish_delivery(&key, "deferred", Some(4_000_000_000))
        })
        .unwrap();
        assert_eq!(s.delivery_state(&key).unwrap().as_deref(), Some("withdrawn"));
    }

    /// Each forwarding session's end puts back its own offers only: a
    /// cleanup that runs late (a session cut off) can't take a later
    /// session's live ones. A session starting puts back any (it holds its
    /// partner, so any left are a gone session's), as a restart does.
    #[test]
    fn a_sessions_end_puts_back_only_its_own_offers() {
        let (mut s, _, _) = setup();
        s.transaction(|tx| (1..=2).try_for_each(|id| tx.queue_forward(id, "Q2XYZ"))).unwrap();
        let (old, new) = (s.next_offer_session().unwrap(), s.next_offer_session().unwrap());
        assert_ne!(old, new);
        assert_eq!(s.claim_offers("Q2XYZ", 0, 1, old).unwrap().len(), 1);
        assert_eq!(s.claim_offers("Q2XYZ", 1, 1, new).unwrap().len(), 1);
        assert!(s.has_offered("Q2XYZ", Some(old)).unwrap());
        assert_eq!(s.transaction(|tx| tx.release_offers(Some("Q2XYZ"), Some(old))).unwrap(), 1);
        assert_eq!(state(&s, 1), "pending");
        assert_eq!(state(&s, 2), "offered", "the later session's offer is still its own");
        assert!(!s.has_offered("Q2XYZ", Some(old)).unwrap());
        assert_eq!(s.transaction(|tx| tx.release_offers(Some("Q2XYZ"), None)).unwrap(), 1);
        assert_eq!(state(&s, 2), "pending");
        // Numbers given out later are never one still in the queue.
        let n = s.next_offer_session().unwrap();
        assert!(n > new);
    }

    fn read_uids(s: &Store, user: i64, area: i64) -> Vec<i64> {
        s.list_area(area, user).unwrap().into_iter().filter(|e| e.read).map(|e| e.uid).collect()
    }

    /// Who a "Mail for:" beacon names: users with unread mail in their own
    /// mailbox. Read, it's gone; held, it doesn't count; unread bulletins
    /// elsewhere don't either.
    #[test]
    fn mailboxes_with_unread_mail() {
        let (mut s, _, _) = setup();
        let mailbox = |tx: &Tx<'_>, login: &str, hold: Option<&Hold>| -> Result<(i64, i64)> {
            let user = tx.upsert_user(&UserRecord { login: login.into(), ..Default::default() })?;
            let area = tx.ensure_area(&login.to_lowercase(), None, AreaKind::Private, false)?;
            let m = tx.insert_message(&NewMessage {
                kind: Some('P'),
                raw: b"Subject: hi\r\n\r\nhi\r\n".to_vec(),
                origin: "test".into(),
                ..Default::default()
            })?;
            tx.add_to_area(m, area, hold)?;
            Ok((user, area))
        };
        let (q3def, area) = s
            .transaction(|tx| {
                let q3def = mailbox(tx, "Q3DEF", None)?;
                mailbox(tx, "Q4GHI", None)?;
                mailbox(tx, "Q5JKL", Some(&Hold::Manual))?;
                Ok(q3def)
            })
            .unwrap();
        assert_eq!(s.mailboxes_with_unread().unwrap(), ["q3def", "q4ghi"]);
        s.transaction(|tx| tx.mark_read(q3def, area, 1)).unwrap();
        assert_eq!(s.mailboxes_with_unread().unwrap(), ["q4ghi"]);
    }

    #[test]
    fn read_state_marks_and_exceptions() {
        let (mut s, u, a) = setup();
        assert!(read_uids(&s, u, a).is_empty());
        s.transaction(|tx| tx.mark_read(u, a, 3)).unwrap();
        assert_eq!(read_uids(&s, u, a), vec![3], "out of order: an exception");
        s.transaction(|tx| tx.mark_read(u, a, 1)).unwrap();
        s.transaction(|tx| tx.mark_read(u, a, 2)).unwrap();
        // 1 and 2 advance the mark to 2, and absorb the exception for 3.
        assert_eq!(read_uids(&s, u, a), vec![1, 2, 3]);
        let summary = s.areas(u).unwrap();
        assert_eq!((summary[0].messages, summary[0].unread), (5, 2));

        // Unread below the mark is an exception, and survives the mark moving.
        s.transaction(|tx| tx.mark_unread(u, a, 2)).unwrap();
        assert_eq!(read_uids(&s, u, a), vec![1, 3]);
        s.transaction(|tx| tx.mark_read(u, a, 4)).unwrap();
        assert_eq!(read_uids(&s, u, a), vec![1, 3, 4]);
        // Unread above the mark just drops the read exception.
        s.transaction(|tx| tx.mark_read(u, a, 5)).unwrap();
        s.transaction(|tx| tx.mark_unread(u, a, 5)).unwrap();
        s.transaction(|tx| tx.mark_read(u, a, 2)).unwrap();
        assert_eq!(read_uids(&s, u, a), vec![1, 2, 3, 4]);
    }

    #[test]
    fn kill_hold_release_move_copy() {
        let (mut s, u, a) = setup();
        let list = s.list_area(a, u).unwrap();
        assert_eq!(list[4].held.as_deref(), Some("age"));
        s.transaction(|tx| {
            assert!(tx.kill(a, 1)?);
            assert!(!tx.kill(a, 1)?, "already killed");
            assert!(tx.set_hold(a, 2, Some(&Hold::Manual))?);
            assert_eq!(tx.release_all(a, Some("age"))?, 1);
            let b = tx.ensure_area("hold", None, AreaKind::Hold, true)?;
            assert_eq!(tx.copy_or_move(a, 3, b, true)?, Refiled::Copied(1));
            assert_eq!(tx.copy_or_move(a, 3, b, true)?, Refiled::AlreadyThere(1));
            assert_eq!(tx.copy_or_move(a, 4, b, false)?, Refiled::Copied(2));
            assert_eq!(tx.copy_or_move(a, 4, b, false)?, Refiled::NoSource, "moved away");
            // Killed in the target, then copied there again: live under a
            // new number (the old one is never reused).
            assert!(tx.kill(b, 1)?);
            assert_eq!(tx.copy_or_move(a, 3, b, true)?, Refiled::Copied(3));
            assert!(tx.is_live(b, 3)? && tx.is_live(a, 3)? && !tx.is_live(b, 1)?);
            Ok(())
        })
        .unwrap();
        let list = s.list_area(a, u).unwrap();
        // The released one (5) is new mail now, under the next number (F99).
        assert_eq!(list.iter().map(|e| e.uid).collect::<Vec<_>>(), vec![2, 3, 6]);
        assert_eq!(list[0].held.as_deref(), Some("manual"));
        assert_eq!(list[2].held, None, "released");
        assert!(s.read_message(a, 1, u).unwrap().is_none(), "killed");
        let (entry, raw) = s.read_message(a, 3, u).unwrap().unwrap();
        assert_eq!(entry.subject.as_deref(), Some("message 3"));
        assert!(raw.raw.starts_with(b"Subject: message 3"));
    }

    /// A release says what it did, for the log: the message keeps its id
    /// and gets a new number (F99). One that isn't held isn't released.
    #[test]
    fn a_release_says_what_it_became() {
        let (mut s, u, a) = setup();
        let id_of = |s: &Store, uid| {
            s.list_area(a, u).unwrap().into_iter().find(|e| e.uid == uid).unwrap().message_id
        };
        let (id5, id2, id3) = (id_of(&s, 5), id_of(&s, 2), id_of(&s, 3));
        s.transaction(|tx| {
            assert_eq!(tx.release(a, 1)?, None, "not held");
            let r = tx.release(a, 5)?.expect("held for age");
            assert_eq!((r.message_id, r.was_uid), (id5, 5));
            assert!(r.uid > 5, "renumbered: {r:?}");
            assert_eq!(tx.release(a, 5)?, None, "no longer under its old number");
            tx.set_hold(a, 2, Some(&Hold::Manual))?;
            tx.set_hold(a, 3, Some(&Hold::Manual))?;
            let all = tx.release_all_numbered(a, None)?;
            let was: Vec<(i64, i64)> = all.iter().map(|r| (r.message_id, r.was_uid)).collect();
            assert_eq!(was, [(id2, 2), (id3, 3)]);
            assert!(all.iter().all(|r| r.uid > r.was_uid), "{all:?}");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn counters_and_users() {
        let (mut s, u, _) = setup();
        s.transaction(|tx| {
            assert_eq!(tx.next_counter("bid")?, 1);
            assert_eq!(tx.next_counter("bid")?, 2);
            tx.raise_counter("bid", 40)?;
            assert_eq!(tx.next_counter("bid")?, 41);
            tx.raise_counter("bid", 10)?;
            assert_eq!(tx.next_counter("bid")?, 42, "never lowered");
            tx.raise_counter("other", 7)?;
            assert_eq!(tx.next_counter("other")?, 8, "a counter not yet used");
            tx.set_roles(u, "user,sysop")?;
            tx.update_profile(u, Some("Pat"), Some("Q1ABC.#NYC.NY.USA.NOAM"), None, Some(true))?;
            Ok(())
        })
        .unwrap();
        let user = s.user_by_login("q1abc").unwrap().unwrap();
        assert!(user.is_sysop() && user.expert);
        assert_eq!(user.name.as_deref(), Some("Pat"));
        assert_eq!(s.users().unwrap().len(), 1);
    }
}
