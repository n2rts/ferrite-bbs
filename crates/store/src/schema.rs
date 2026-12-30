//! Schema migrations, applied in order and tracked with `PRAGMA user_version`.
//!
//! Never edit a migration that has shipped. Add a new one.

pub(crate) const MIGRATIONS: &[&str] = &[
    // 1: initial schema.
    r#"
    CREATE TABLE users (
        id             INTEGER PRIMARY KEY,
        -- Normalized login (upper case for callsigns), unique without regard to case.
        login          TEXT NOT NULL UNIQUE COLLATE NOCASE,
        callsign       TEXT,
        name           TEXT,
        -- Hierarchical home BBS address, as registered.
        home_bbs       TEXT,
        email          TEXT,
        -- Argon2id PHC string; NULL until a password is set or imported.
        password_hash  TEXT,
        -- Comma-separated roles: user, sysop, bbs.
        roles          TEXT NOT NULL DEFAULT 'user',
        created_at     INTEGER NOT NULL,
        last_login_at  INTEGER,
        -- Fields from the source system this version doesn't interpret, verbatim.
        imported_extra TEXT
    );

    CREATE TABLE areas (
        id           INTEGER PRIMARY KEY,
        name         TEXT NOT NULL UNIQUE COLLATE NOCASE,
        description  TEXT,
        kind         TEXT NOT NULL CHECK (kind IN ('public', 'private', 'hold')),
        -- Shown in the area list. Areas that exist only as message files aren't.
        listed       INTEGER NOT NULL DEFAULT 1,
        -- IMAP-style UIDs: strictly increasing within an area, never reused.
        uid_validity INTEGER NOT NULL,
        next_uid     INTEGER NOT NULL DEFAULT 1
    );

    -- One row per message, however many areas or mailboxes it is in. Immutable
    -- except for administrative fields.
    CREATE TABLE messages (
        id            INTEGER PRIMARY KEY,
        bid           TEXT,
        kind          TEXT CHECK (kind IN ('P', 'B', 'T')),
        to_addr       TEXT,
        from_addr     TEXT,
        subject       TEXT,
        date_sent     INTEGER,
        date_sent_raw TEXT,
        received_at   INTEGER,
        -- The source's mailbox separator line (mbox "From "), byte for byte.
        envelope      BLOB,
        -- Headers and body exactly as received. Never re-encoded.
        raw           BLOB NOT NULL,
        -- Where it came from, e.g. "import:jnos".
        origin        TEXT NOT NULL
    );
    CREATE UNIQUE INDEX messages_bid ON messages (bid) WHERE bid IS NOT NULL;

    -- A message's presence in one area or mailbox. Holds and kills live here, so
    -- one recipient killing a message doesn't kill it for the others.
    CREATE TABLE message_areas (
        message_id  INTEGER NOT NULL REFERENCES messages (id),
        area_id     INTEGER NOT NULL REFERENCES areas (id),
        uid         INTEGER NOT NULL,
        hold_reason TEXT CHECK (hold_reason IN ('age', 'loop', 'rule', 'manual', 'other')),
        -- The source's wording, when it isn't one of the reasons above.
        hold_detail TEXT,
        killed_at   INTEGER,
        PRIMARY KEY (area_id, uid),
        UNIQUE (message_id, area_id)
    );

    -- Read state: everything at or below the high-water UID is read, except
    -- exceptions marked unread; above it, exceptions marked read.
    CREATE TABLE read_marks (
        user_id        INTEGER NOT NULL REFERENCES users (id),
        area_id        INTEGER NOT NULL REFERENCES areas (id),
        high_water_uid INTEGER NOT NULL,
        PRIMARY KEY (user_id, area_id)
    );
    CREATE TABLE read_exceptions (
        user_id INTEGER NOT NULL REFERENCES users (id),
        area_id INTEGER NOT NULL REFERENCES areas (id),
        uid     INTEGER NOT NULL,
        is_read INTEGER NOT NULL,
        PRIMARY KEY (user_id, area_id, uid)
    );

    -- Every BID seen, kept longer than the messages themselves.
    CREATE TABLE bid_history (
        bid        TEXT PRIMARY KEY,
        first_seen INTEGER NOT NULL,
        source     TEXT
    );

    -- White Pages: a user's home BBS, and a BBS's full hierarchical address.
    CREATE TABLE wp_users (
        callsign   TEXT PRIMARY KEY,
        home_bbs   TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        source     TEXT
    );
    CREATE TABLE wp_bbs (
        callsign   TEXT PRIMARY KEY,
        hierarchy  TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        source     TEXT
    );
    "#,
    // 2: mailbox support.
    r#"
    -- Named sequences, such as the local BID number.
    CREATE TABLE counters (
        name  TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    );
    -- Expert mode: short prompts, no menus.
    ALTER TABLE users ADD COLUMN expert INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX message_areas_message ON message_areas (message_id);
    "#,
    // 3: forwarding queue.
    r#"
    -- One row per message per partner it must reach.
    CREATE TABLE forward_queue (
        message_id INTEGER NOT NULL REFERENCES messages (id),
        partner    TEXT NOT NULL,
        state      TEXT NOT NULL DEFAULT 'pending'
                   CHECK (state IN ('pending', 'offered', 'sent', 'rejected', 'deferred')),
        attempts   INTEGER NOT NULL DEFAULT 0,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (message_id, partner)
    );
    CREATE INDEX forward_queue_partner ON forward_queue (partner, state);
    "#,
    // 4: SSH public keys.
    r#"
    -- A user's SSH public keys, in OpenSSH one-line form (`ssh-ed25519 AAAA...`).
    CREATE TABLE ssh_keys (
        user_id  INTEGER NOT NULL REFERENCES users (id),
        key      TEXT NOT NULL,
        added_at INTEGER NOT NULL,
        PRIMARY KEY (user_id, key)
    );
    "#,
    // 5: IMAP personal folders: drafts, and what a user removed from Sent.
    r#"
    -- Drafts a mail client saved. Never routed, filed, or forwarded.
    -- AUTOINCREMENT, so a deleted draft's id (its IMAP UID) isn't reused.
    CREATE TABLE drafts (
        id       INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id  INTEGER NOT NULL REFERENCES users (id),
        raw      BLOB NOT NULL,
        seen     INTEGER NOT NULL DEFAULT 0,
        added_at INTEGER NOT NULL
    );
    CREATE INDEX drafts_user ON drafts (user_id);

    -- Messages a user deleted from their Sent view. The message itself stays.
    CREATE TABLE sent_hidden (
        user_id    INTEGER NOT NULL REFERENCES users (id),
        message_id INTEGER NOT NULL REFERENCES messages (id),
        PRIMARY KEY (user_id, message_id)
    );

    -- Sent is found by origin ("mailbox:LOGIN", "smtp:LOGIN", ...).
    CREATE INDEX messages_origin ON messages (origin);
    "#,
    // 6: a user's page length at the BBS prompt. NULL: automatic; 0: off.
    r#"
    ALTER TABLE users ADD COLUMN page_lines INTEGER;
    "#,
    // 7: when a deferred message may be tried again, so the queue can ask for
    // what's due before limiting the batch.
    r#"
    ALTER TABLE forward_queue ADD COLUMN next_attempt_at INTEGER;
    CREATE INDEX forward_queue_due ON forward_queue (partner, state, next_attempt_at);
    "#,
    // 8: a delivery per recipient (an alias can name several internet
    // addresses; a rewrite changes where it goes), and deliveries that wait
    // for a hold to be released.
    r#"
    CREATE TABLE forward_queue_8 (
        message_id      INTEGER NOT NULL REFERENCES messages (id),
        partner         TEXT NOT NULL,
        -- Where it goes, when not the message's own To; '' when it is.
        recipient       TEXT NOT NULL DEFAULT '',
        state           TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('held', 'pending', 'offered', 'sent', 'rejected',
                                         'deferred')),
        attempts        INTEGER NOT NULL DEFAULT 0,
        updated_at      INTEGER NOT NULL,
        next_attempt_at INTEGER,
        PRIMARY KEY (message_id, partner, recipient)
    );
    INSERT INTO forward_queue_8 (message_id, partner, state, attempts, updated_at, next_attempt_at)
        SELECT message_id, partner, state, attempts, updated_at, next_attempt_at
        FROM forward_queue;
    DROP TABLE forward_queue;
    ALTER TABLE forward_queue_8 RENAME TO forward_queue;
    CREATE INDEX forward_queue_partner ON forward_queue (partner, state);
    CREATE INDEX forward_queue_due ON forward_queue (partner, state, next_attempt_at);
    "#,
    // 9: what a held message would teach White Pages, applied when it's
    // released and dropped if it's killed.
    r#"
    CREATE TABLE wp_pending (
        message_id INTEGER NOT NULL REFERENCES messages (id),
        -- 'user': callsign -> home BBS; 'bbs': BBS callsign -> hierarchy.
        kind       TEXT NOT NULL CHECK (kind IN ('user', 'bbs')),
        callsign   TEXT NOT NULL,
        value      TEXT NOT NULL,
        updated_at INTEGER NOT NULL,
        source     TEXT NOT NULL
    );
    CREATE INDEX wp_pending_message ON wp_pending (message_id);
    "#,
    // 10: each message's own Message-ID, parsed from its header ('' if it
    // has none), so Sent can find a client's copy without reading bodies.
    // Filled for new messages on insert, and for older ones when the store
    // opens.
    r#"
    ALTER TABLE messages ADD COLUMN msgid TEXT;
    CREATE INDEX messages_msgid ON messages (msgid) WHERE msgid <> '';
    "#,
    // 11: a delivery whose message went all the way to the end of data with
    // no final reply: the peer may have it. What happened (peer and phase)
    // and when; kept once set, whatever happens next.
    r#"
    ALTER TABLE forward_queue ADD COLUMN unconfirmed TEXT;
    ALTER TABLE forward_queue ADD COLUMN unconfirmed_at INTEGER;
    "#,
    // 12: when a delivery became eligible to go (queued not held, released,
    // or requeued by a sysop): the start of its retry window, apart from the
    // message's age and its last change. Existing ones count from their last
    // change.
    r#"
    ALTER TABLE forward_queue ADD COLUMN eligible_at INTEGER;
    UPDATE forward_queue SET eligible_at = updated_at WHERE state <> 'held';
    "#,
    // 13: one-time codes (TOTP, RFC 6238) that let a sysop who connected by
    // callsign alone use sysop commands. The secret has to be kept as it is:
    // the codes are made from it.
    r#"
    CREATE TABLE totp (
        user_id      INTEGER PRIMARY KEY REFERENCES users (id),
        -- In use; NULL while only a setup is pending.
        secret       BLOB,
        confirmed_at INTEGER,
        -- A setup waiting for its first code.
        pending      BLOB,
        -- The last time step accepted, so each code works once.
        last_step    INTEGER NOT NULL DEFAULT 0,
        -- Wrong codes in a row, and the lockout they led to.
        failures     INTEGER NOT NULL DEFAULT 0,
        locked_until INTEGER
    );
    "#,
    // 14: mail imported held from JNOS, which its release routes (JNOS's
    // queues aren't carried over). A row only for a message the import found
    // held for something other than a loop, so ordinary history and loops
    // never route. It's due until the message's last held copy is released,
    // then settled once: routed, local (a loop's release, or only local
    // deliveries), refused (its last held copy killed), or review (no BID or
    // no destination: not sent under a new identity).
    r#"
    CREATE TABLE import_release (
        message_id INTEGER PRIMARY KEY REFERENCES messages (id),
        state      TEXT NOT NULL DEFAULT 'due',
        -- Partners JNOS had already forwarded it to (X-Forwarded-To), a line each.
        forwarded  TEXT NOT NULL DEFAULT '',
        settled_at INTEGER,
        note       TEXT
    );
    "#,
    // 15: `declined`, a BBS partner's no (B1 `-`, MBL `NO`): it has the
    // message or won't take it, and doesn't say which. Final, as `sent` is,
    // but kept apart from it, so a refusal isn't taken for a delivery.
    r#"
    CREATE TABLE forward_queue_15 (
        message_id      INTEGER NOT NULL REFERENCES messages (id),
        partner         TEXT NOT NULL,
        recipient       TEXT NOT NULL DEFAULT '',
        state           TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('held', 'pending', 'offered', 'sent', 'rejected',
                                         'deferred', 'declined')),
        attempts        INTEGER NOT NULL DEFAULT 0,
        updated_at      INTEGER NOT NULL,
        next_attempt_at INTEGER,
        unconfirmed     TEXT,
        unconfirmed_at  INTEGER,
        eligible_at     INTEGER,
        PRIMARY KEY (message_id, partner, recipient)
    );
    INSERT INTO forward_queue_15 (message_id, partner, recipient, state, attempts, updated_at,
                                  next_attempt_at, unconfirmed, unconfirmed_at, eligible_at)
        SELECT message_id, partner, recipient, state, attempts, updated_at,
               next_attempt_at, unconfirmed, unconfirmed_at, eligible_at
        FROM forward_queue;
    DROP TABLE forward_queue;
    ALTER TABLE forward_queue_15 RENAME TO forward_queue;
    CREATE INDEX forward_queue_partner ON forward_queue (partner, state);
    CREATE INDEX forward_queue_due ON forward_queue (partner, state, next_attempt_at);
    "#,
    // 16: `withdrawn`, a delivery taken back before it went: its message
    // killed (the last live copy), or `KS` by its sender. Final unless a
    // sysop requeues it, or the kill is undone.
    r#"
    CREATE TABLE forward_queue_16 (
        message_id      INTEGER NOT NULL REFERENCES messages (id),
        partner         TEXT NOT NULL,
        recipient       TEXT NOT NULL DEFAULT '',
        state           TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('held', 'pending', 'offered', 'sent', 'rejected',
                                         'deferred', 'declined', 'withdrawn')),
        attempts        INTEGER NOT NULL DEFAULT 0,
        updated_at      INTEGER NOT NULL,
        next_attempt_at INTEGER,
        unconfirmed     TEXT,
        unconfirmed_at  INTEGER,
        eligible_at     INTEGER,
        PRIMARY KEY (message_id, partner, recipient)
    );
    INSERT INTO forward_queue_16 (message_id, partner, recipient, state, attempts, updated_at,
                                  next_attempt_at, unconfirmed, unconfirmed_at, eligible_at)
        SELECT message_id, partner, recipient, state, attempts, updated_at,
               next_attempt_at, unconfirmed, unconfirmed_at, eligible_at
        FROM forward_queue;
    DROP TABLE forward_queue;
    ALTER TABLE forward_queue_16 RENAME TO forward_queue;
    CREATE INDEX forward_queue_partner ON forward_queue (partner, state);
    CREATE INDEX forward_queue_due ON forward_queue (partner, state, next_attempt_at);
    "#,
    // 17: why a delivery was withdrawn. `stop`: its sender's `KS` (or Stop
    // sending on the web); only a sysop's requeue sends it. `kill`: its last
    // live filing was killed; undoing that kill sends it again, unless a
    // `stop` came after. On an `offered` row (in flight), a withdrawal asked
    // for meanwhile: if that offer doesn't go through, the delivery is
    // withdrawn rather than tried again. Rows withdrawn before this have
    // none and count as `stop`: nothing sends them again by itself.
    r#"
    ALTER TABLE forward_queue ADD COLUMN withdrawn_by TEXT
        CHECK (withdrawn_by IN ('stop', 'kill'));
    "#,
    // 18: `refused`, a third reason: the sysop killed the last held copy, so
    // what was in flight then isn't tried again, and no undone kill sends it.
    // And `offered_by`, the forwarding session an `offered` row belongs to:
    // only that session's end puts it back, so a late cleanup can't take a
    // later session's offers.
    r#"
    CREATE TABLE forward_queue_18 (
        message_id      INTEGER NOT NULL REFERENCES messages (id),
        partner         TEXT NOT NULL,
        recipient       TEXT NOT NULL DEFAULT '',
        state           TEXT NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('held', 'pending', 'offered', 'sent', 'rejected',
                                         'deferred', 'declined', 'withdrawn')),
        attempts        INTEGER NOT NULL DEFAULT 0,
        updated_at      INTEGER NOT NULL,
        next_attempt_at INTEGER,
        unconfirmed     TEXT,
        unconfirmed_at  INTEGER,
        eligible_at     INTEGER,
        withdrawn_by    TEXT CHECK (withdrawn_by IN ('stop', 'kill', 'refused')),
        offered_by      INTEGER,
        PRIMARY KEY (message_id, partner, recipient)
    );
    INSERT INTO forward_queue_18 (message_id, partner, recipient, state, attempts, updated_at,
                                  next_attempt_at, unconfirmed, unconfirmed_at, eligible_at,
                                  withdrawn_by)
        SELECT message_id, partner, recipient, state, attempts, updated_at,
               next_attempt_at, unconfirmed, unconfirmed_at, eligible_at, withdrawn_by
        FROM forward_queue;
    DROP TABLE forward_queue;
    ALTER TABLE forward_queue_18 RENAME TO forward_queue;
    CREATE INDEX forward_queue_partner ON forward_queue (partner, state);
    CREATE INDEX forward_queue_due ON forward_queue (partner, state, next_attempt_at);
    "#,
    // 19: forwarding sessions, one row each, kept after the queue rows they
    // moved are purged; and an index the station pages' traffic counts read
    // without touching the messages themselves (`origin` sits after `raw`).
    r#"
    CREATE TABLE forward_sessions (
        id                  INTEGER PRIMARY KEY,
        partner             TEXT NOT NULL,
        direction           TEXT NOT NULL CHECK (direction IN ('call', 'answer')),
        -- A call's connect line that reached the partner, or the service an
        -- answer came in on.
        via                 TEXT NOT NULL DEFAULT '',
        receive_only        INTEGER NOT NULL DEFAULT 0,
        started_at          INTEGER NOT NULL,
        ended_at            INTEGER,
        duration_ms         INTEGER,
        outcome             TEXT NOT NULL DEFAULT 'running'
                            CHECK (outcome IN ('running', 'ok', 'failed', 'interrupted')),
        connected           INTEGER NOT NULL DEFAULT 0,
        error               TEXT,
        sent                INTEGER NOT NULL DEFAULT 0,
        received            INTEGER NOT NULL DEFAULT 0,
        declined_by_partner INTEGER NOT NULL DEFAULT 0,
        declined_by_us      INTEGER NOT NULL DEFAULT 0,
        held                INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX forward_sessions_partner ON forward_sessions (partner, started_at);
    CREATE INDEX forward_sessions_started ON forward_sessions (started_at);
    CREATE INDEX messages_received ON messages (received_at, origin, kind);
    "#,
    // 20: numbers sampled every few minutes, for the charts over time.
    r#"
    CREATE TABLE stat_samples (
        metric TEXT NOT NULL,
        at     INTEGER NOT NULL,
        value  INTEGER NOT NULL,
        PRIMARY KEY (metric, at)
    ) WITHOUT ROWID;
    CREATE INDEX stat_samples_at ON stat_samples (at);
    "#,
];
