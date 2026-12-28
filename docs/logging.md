# Logging

How ferrite's log lines are written, for anyone adding one. The operator's
view (what the lines mean, and how to follow a message) is in
`docs/operations.md`, "The log".

The log is plain text by default, and JSON with `[log] format = "json"`.
Either way each line is a message plus named fields, and both are an
interface: operators grep for messages, and log collectors index fields.
`crates/daemon/tests/log_standard.rs` reads every `tracing` call in the
source and checks it against this page, including the field table below.

## Messages

- **`component: what happened`**, in lowercase, with a component from
  the list below: `forwarding: confirmed`, `smtp: sent`, `login: failed`.
- **A constant string.** Values go in fields, never into the text, so one
  kind of event is always the same message, to grep or count. No `{}`
  and no arguments after the message.
- **A message is a name.** Changing one changes the interface: if
  `docs/operations.md` lists it, update it there too.
- **Every line has an `event`**, its first field: a stable name for the
  kind of event, `component.what_happened` in lowercase with underscores
  (`forwarding.confirmed`, `login.failed`), its component the message's.
  One event, one message, both ways. The event is what tools key on: a
  message may be reworded for people, an event name isn't changed.
- **Every event is in `docs/log-events.txt`**, the catalog, and the test
  holds the source to it. A new event is added there. One that goes away,
  or is renamed, stays there marked `retired`: a rename can't happen
  without saying so, and anyone watching for the old name can be told.

Components: `admin`, `aprs-is`, `ax25`, `axip`, `config`, `convers`,
`daemon`, `expiry`, `forwarding`, `http`, `https`, `imap`, `irc`, `login`,
`mailbox`, `message`, `netrom`, `nntp`, `pop3`, `routing`, `smtp`, `ssh`,
`store`, `tcp`, `telnet`, `tls`, `web`, `white pages`.

## Levels

| Level | For |
|---|---|
| `error` | Something is broken, or data may be lost, and the operator has to act: a listener that won't start, a delivery whose outcome is unknown. |
| `warn` | A failure or refusal that may need a look: a failed login, a partner that can't be reached, a message held for the sysop. |
| `info` | What an operator may want later, in normal running: sessions, logins, each step of a message's trail, every change anyone makes. |
| `debug` | Detail for chasing a problem: per packet, per line, per refused connection. |

Libraries that log for themselves (rustls) are kept to their errors:
ferrite reports what matters of theirs in its own lines, and rustls warns
at every handshake from a client that names an IP address. `RUST_LOG`,
which replaces `[log]` entirely, lets them through for debugging.

## Values

- Strings, addresses, and errors by `Display` (`%`); numbers and booleans
  as they are.
- Never by `Debug` (`?`): it gives Rust's notation, not data.
- A list (the table says which) as one string of comma-separated items,
  `general,tech`, with `%ferrite_core::LogList(&items)`. `tracing` has no
  stable way to record an array, so the same string goes to text and
  JSON; split it at commas. An item never holds a comma.
- How long something took that just ended (a connection, a session):
  `duration_ms`, milliseconds. Other spans of time in whole seconds, in a
  field ending `_secs`. Times as RFC 3339.
- Counts are plural nouns (`messages`, `entries`), never `n`.
- **Never** passwords, authentication tokens, one-time codes, message
  bodies, or subjects. SSH keys by fingerprint.

- A line that ends a connection or session has an `outcome`: `ok`, or
  `failed` with the `error`.

## Correlation

Every connection's lines are inside a `conn` span: `conn` (a number, new
for each since the daemon started), `service`, and `peer`. That's every
TCP service, each NET/ROM circuit's session, and, for the web, each
request. The listener ends each connection with `daemon: connection
closed`, its `outcome`, and `duration_ms`.

A forwarding session's lines are inside a `forward` span too (inside the
connection's, when the partner called in): `session` (a number, one per
session), `partner`, and `direction` (`call` or `answer`). It ends with
`forwarding: session ended`.

Lines about a message carry `message_id`, and `bid` where it has one, in
every service, so one message can be followed from where it was stored to
where it went.

## Fields

Only these names. One name per meaning, one meaning per name: a new kind
of value gets a row here first.

### Who and where

| Field | Value | Meaning |
|---|---|---|
| `event` | string | The kind of event: `component.what_happened`, one per message |
| `service` | string | The front end or listener: `telnet`, `tcp`, `ssh`, `smtp`, `pop3`, `imap`, `nntp`, `irc`, `web`, and their TLS forms |
| `peer` | address | The far end of a connection, whichever side opened it |
| `local` | address | Our end of a connection, or the local address an AXIP socket is bound to |
| `listen` | address | A listener's address, socket path, or pipe name |
| `target` | string | Where we were told to connect, as configured (`host:port`) |
| `user` | string | The BBS account acting, once logged in |
| `login` | string | The name offered at a login that didn't succeed (it may be no account at all) |
| `account` | string | An account acted on by someone else (a password or role change) |
| `local_user` | string | The operating system account that ran a command |
| `method` | string | How a login was made: `password`, `key`, `sasl`, `pass` |
| `partner` | callsign | A forwarding partner |
| `neighbor` | callsign | An AX.25 or NET/ROM neighbor |
| `call` | callsign | Our own callsign, as sent somewhere (APRS-IS) |
| `node` | callsign | A NET/ROM node |
| `called` | callsign | The NET/ROM node a call of ours was placed to, beside a `node` that answered |
| `alias` | string | A NET/ROM alias |
| `circuit` | number | A NET/ROM circuit |
| `port` | string | An AXIP port, by its name in the config |
| `other_port` | string | A second AXIP port, in a conflict with `port` |
| `transport` | string | An AXIP port's kind, as the config spells it: `ip` or `udp` |
| `connect` | string | A partner's `connect` line |
| `connects` | number | How many `connect` lines the partner has |
| `attempt` | number | Which try this is, from 1: a delivery's, or a `connect` line's |
| `sid` | string | A forwarding SID, as received |
| `b1` | boolean | Whether the session uses FBB B1 |
| `gateway` | string | A mailbox gateway, by name |
| `hub` | string | A convers hub, by the name it gave |
| `software` | string | The software a convers hub said it runs |
| `nick` | string | A convers nickname |
| `channel` | number | A convers channel |
| `host` | string | The host a convers topic came from |

### Messages

| Field | Value | Meaning |
|---|---|---|
| `message_id` | number | A stored message, by its id in the database: the same in every line about it |
| `bid` | string | A message's BID |
| `header_message_id` | string | A message's own `Message-ID` header |
| `kind` | string | A message's type letter: `P`, `B`, `T` |
| `from` | address | A message's sender |
| `to` | address | A message's recipient, or where a White Pages update goes |
| `origin` | string | How a message came to be posted: `mailbox:LOGIN`, `smtp:LOGIN` (or the sender's address, unauthenticated), `nntp:LOGIN`, `imap:LOGIN`, `web:LOGIN`, `fwd:PARTNER`, `wp` |
| `via` | string | How a BBS user is connected: `telnet`, `radio`, `ssh` |
| `area` | string | An area, by name |
| `to_area` | string | The area a message was moved or copied to |
| `area_id` | number | An area, by its id, where the name isn't at hand |
| `folder` | string | An IMAP folder |
| `uid` | number | A message's number in its area |
| `uids` | list | Several messages' numbers in one area |
| `was_uid` | number | A message's number before it was renumbered (released from hold) |
| `filed` | list | The areas a message was filed in |
| `queued` | list | The forward queues a message is ready to go in |
| `waiting` | list | The forward queues a message waits in, until it's released |
| `withdrawn` | list | Where a message no longer goes, taken back before it went: each partner, or for email the address |
| `in_flight` | list | Where a message was being offered when it was withdrawn: it may have gone; if not, it isn't tried again |
| `state` | string | A delivery's state in its queue: `pending`, `sent`, `declined`, `held`, ... |
| `proposal` | string | A forwarding proposal, exactly as sent or received |
| `answer` | string | What was said to a proposal. The partner's: `accepted`, `declined` (text `NO`: it has it or won't take it), `rejected` (`REJ`), `deferred`, or in B1 `rejected or duplicate` (it doesn't say which) and `resume asked` (the whole message is sent). Ours: `accepted`, `declined`, `deferred` |
| `reply` | string | A reply from the far end, as received |
| `bytes` | number | A size in bytes |
| `compressed` | number | A size in bytes, compressed |
| `messages` | number | How many messages |

### Outcomes and counts

| Field | Value | Meaning |
|---|---|---|
| `outcome` | string | How a connection or session ended: `ok` or `failed` |
| `reason` | string | Why: a refusal, a hold, a session's end, something dropped. A short stable phrase |
| `error` | string | An error, as it describes itself |
| `removed` | boolean | Whether something was there to remove |
| `busy` | boolean | Whether the AX.25 receiver is now busy |
| `backlog` | number | Frames waiting for sessions to read them |
| `entries` | number | How many entries (NODES, White Pages) |
| `neighbors` | number | How many neighbors |
| `partners` | number | How many forwarding partners |
| `failures` | number | How many failures, counted together |
| `repeats` | number | How many times the same thing happened again before this line |
| `workers` | number | How many background workers |
| `sessions` | number | How many sessions |
| `known` | number | How many nodes are known |
| `missed` | number | Scheduled NODES broadcasts missed while the node was down |
| `recent` | boolean | Whether an answer was sent recently |
| `packets` | number | How many packets |
| `updates` | number | How many White Pages updates |
| `sent` | number | Messages a forwarding session sent |
| `received` | number | Messages a forwarding session received |
| `declined_by_partner` | number | Messages offered that the partner had or didn't want |
| `declined_by_us` | number | Messages offered to us that we had or didn't want |
| `received_held` | number | Messages received and held (loop or age) |

### Time

| Field | Value | Meaning |
|---|---|---|
| `duration_ms` | number | How long a connection or session lasted, in milliseconds |
| `retry_in_secs` | number | When the next try is due |
| `failed_for_secs` | number | How long something has been failing (or had failed, once it works again) |
| `over_secs` | number | The time a count covers |
| `until` | time | When a lock ends |
| `topic_time` | number | A convers topic's time, as the hub sent it (Unix seconds) |
| `days` | number | An age limit, in days |

### The rest

| Field | Value | Meaning |
|---|---|---|
| `path` | string | A file |
| `backup_path` | string | The copy kept of a file before it's changed |
| `from_version` | number | A schema version before an upgrade |
| `to_version` | number | A schema version after it |
| `version` | string | ferrite's own version |
| `station` | callsign | The station's callsign |
| `filter` | string | The log filter in effect |
| `fingerprint` | string | A key or certificate's SHA-256 fingerprint |
| `worker` | string | A background worker, by name |
| `operation` | string | Which operation failed |
| `command` | string | A command: one that was run, or one to run |
| `change` | string | What a change changed, in words |
| `roles` | string | An account's roles |
| `warning` | string | A warning about the configuration |
| `line` | string | A protocol line, as received |
| `max_bytes` | number | A length limit |
| `pid` | number | An AX.25 protocol id |

### Span fields

| Field | Value | Meaning |
|---|---|---|
| `conn` | number | A connection, in the `conn` span |
| `session` | number | A forwarding session, in the `forward` span |
| `direction` | string | A forwarding session's: `call` or `answer` |
