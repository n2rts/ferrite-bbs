# ferrite-bbs

A modernized packet radio BBS and NET/ROM node in Rust. It forwards with
unmodified JNOS, LinBPQ, and FBB peers, and moves a station over from JNOS
(the author's is the first).

`CONTRIBUTING.md` is the contributor-facing version of Layout, Commands, and
Rules below: a new crate, layer, or rule goes in both.

## Layout

Cargo workspace; crates live in `crates/`:

| Crate | Package | Contents |
|---|---|---|
| `core` | `ferrite-core` | Callsign, BID, message type, destination address classifier. No I/O. |
| `net` | `ferrite-net` | Outgoing TCP from a chosen source address (each outgoing service's `source`, and each partner's); never falls back to another address. |
| `config` | `ferrite-config` | TOML schema, strict parsing with file:line:column errors, secrets file. |
| `store` | `ferrite-store` | SQLite schema and migrations. Messages are stored byte for byte; per-area UIDs, holds, and kills; read marks; BID history; White Pages; forwarding session history (`history.rs`); traffic counted in time buckets, by kind of source, never by raw origin (`stats.rs`); numbers sampled every few minutes for charts over time, and how often; what was so at each sampling, in place of an earlier one's at the same time, and what was counted at each time, added to it (`samples.rs`). Synchronous API, and an async handle with bounded admission (`read` jobs are skipped once abandoned; `call` jobs always finish). |
| `routing` | `ferrite-routing` | Routing engine (classify, then per-class rule sections; aliases; partner queues; forward sets; trace), `routes.toml` schema, JNOS `rewrite`/`alias`/`forward.bbs` translator. |
| `mailbox` | `ferrite-mailbox` | BBS session (login, MBL/JNOS-style commands, sysop commands, gateways, `C` onward over NET/ROM through an `Onward` the daemon gives it (`onward.rs`), `CONV` chat; the ttylink call's message for the sysop, `ttylink.rs`) over a transport-neutral `Terminal`; over radio, sysop commands wait for `SYSOP` and a one-time code (`totp.rs`, RFC 6238); `deliver::post`, the one path for posting (route, file, forward queue, BID). |
| `telnet` | `ferrite-telnet` | RFC 854 transport implementing `Terminal` (and `RawTerminal`, plain TCP, binary-clean, for B1 over the internet, calling out with `connect = "tcp host:port"` or called on `[telnet] listen_raw`): line mode, and once a person (not a forwarding partner) has logged in, character mode with server echo and line editing, if the client agrees. For a partner with `b1_over_telnet` (LinFBB), binary as FBB does it: 0xFF doubled, nothing else changed. |
| `ssh` | `ferrite-ssh` | SSH server (russh with ring): the mailbox by BBS password or Ed25519 key (`user key add`), pty line editing; host key made on first start. |
| `smtp` | `ferrite-smtp` | SMTP server (local delivery, `%` source routes, per-RCPT routing; past this station's users' own mailboxes only for the relay list or a login) and the client that drains the `SMTP` forward queue (MX via hickory-resolver, or a smarthost). A message's recipients are stored all or nothing (`deliver::post_all`). |
| `imap` | `ferrite-imap` | IMAP4rev1: INBOX is the personal mailbox, areas are folders; `\Seen` is BBS read state, EXPUNGE kills; Sent (a view of what you sent, plus uploads that aren't copies), Drafts (stored), Trash (moving there kills; no COPY or APPEND); MOVE, sysop refiling in one transaction; IDLE, STARTTLS. |
| `tls` | `ferrite-tls` | rustls (ring) with certificate files reloaded on change; the type-erased stream used for STARTTLS, where a client's hang-up without `close_notify` is an ordinary end. |
| `nntp` | `ferrite-nntp` | NNTP reader: public areas as newsgroups, AUTHINFO, OVER/HDR, POST files a bulletin through routing; STARTTLS. |
| `convers` | `ferrite-convers` | Convers chat: the hub every front end shares (channels 0 to 32767, topics, who may send), the host protocol, and the host link to a convers hub with reconnects. |
| `irc` | `ferrite-irc` | IRC server for the hub: `#9090` is convers channel 9090; BBS logins by SASL PLAIN or `PASS`; IRCv3 `sasl`, `server-time`, `echo-message`, `multi-prefix`. |
| `pop3` | `ferrite-pop3` | POP3 for a user's personal mailbox; deletions kill in the BBS. STLS and port 995; one session per mailbox. Passwords in the clear (SMTP, POP3, IMAP, NNTP) follow `mailbox::auth::password_allowed`: always without `[tls]`, otherwise only with the service's `plaintext_auth`. |
| `aprs` | `ferrite-aprs` | APRS-IS client: login with filter, position (with ambiguity) and status beacons, rotated packet log, reconnect backoff (started over after a connection that lasted); a silent server is taken for gone, and the client sends a `#` keepalive when quiet; messages to the station's call handed to the daemon to file, and acknowledged once it says they were stored, `?APRST`/`?PING?`/`?APRSP`/`?APRSS` answered. |
| `web` | `ferrite-web` | axum web UI, in a frame of its own (`ui.rs`: sidebar navigation, light and dark themes by a cookie, the system's own fonts) with one built-in stylesheet and one script (`static/app.css`, `static/app.js`: chart tooltips, sections that refresh themselves every 30 seconds (with the time they're as of, `ui::updated`, and say so while they can't), the theme without a reload, select all; every page works without it; its behavior is checked by `tests/app.test.cjs`, Node's own test runner on a stand-in for the DOM, and in a browser for layout) and no inline styles or scripts, which every response's Content-Security-Policy forbids. For the sysop, the station's overview (health, today's numbers, traffic charts, what waited for each partner, what was held, and who was connected over time, the most at once per bucket, and the warnings and errors logged, each bucket's sum (a bucket nobody counted in a gap), from the samples (`sampled.rs`, whose charts say how often they're taken), partners with their state, latest sessions, and Call now, warnings and errors, links, capacity), each partner's history (with what waited for it), every forwarding session (`dashboard.rs`), the latest log lines by level, component, and text (`logs.rs`), and the node: its ports' links and frames, and over time their traffic, links up, and nodes known, a time without a sample a gap, never a zero (`radio.rs`), drawn as SVG with a table beside each chart (`charts.rs`) from the store's counts and what the daemon tells it through `insights.rs`. The station page (`station.rs`): for anyone the access list lets in when `[web] public_station` is on (live on a reload), counts by day, and each partner's and neighbor's state now and the day it was last in touch, never users, messages, addresses, connect lines, errors, or a time finer than a day, its body drawn once a minute for everyone who asks; a logged-in user also sees it by the hour, the busiest areas, and the NET/ROM nodes. Also: login (BBS accounts, cookie sessions), areas (filter, pages, mark read), search, read (reply, kill, prev/next), send, Sent (where each went; stop what hasn't gone), settings (registration, password, SSH keys, one-time codes over HTTPS), sysop hold queue, users (each account's name, home BBS, email, expert mode, lines per page, roles, and a new password), forward queue, `/health` (status, readiness, and each listener's state, never its address or the version: it needs no login), Atom feeds (`/feed/{area}`, Basic auth too); HTTPS. The mail pages are `mail.rs`. |
| `ax25` | `ferrite-ax25` | AX.25 frames (address, control, PID, FCS) and the sans-IO connected-mode link (window, T1/N2, REJ, RNR). |
| `axip` | `ferrite-axip` | AXIP (raw IP protocol 93) and AXUDP transports, plus the `axip-bridge` binary. Ports on one local address share a socket; the node hands each frame to its sender's port. A peer named by DNS (`host` for AXIP, `host:port` for AXUDP) is looked up again by the system's resolver every 5 minutes, and at once when its link fails; its port opens even if the name doesn't resolve yet. |
| `netrom` | `ferrite-netrom` | Sans-IO NET/ROM: NODES encode/decode, node table (quality, min quality, obsolescence, split horizon, a filter on whose NODES count), L4 circuits (with G8BPQ's connect extension), transit for other nodes' packets. A neighbor is taken for down when its link fails or it's silent as long as routes last: its routes are the last choice and aren't advertised, and its circuits end when its link fails. Each retry of an unanswered call goes by the next route. |
| `fwd` | `ferrite-fwd` | BBS forwarding over any `Terminal`: SID, MBL/RLI ASCII and FBB B1 compressed (`fbb.rs`, on binary-clean connections only: NET/ROM circuits and plain TCP, `connect = "tcp host:port"`, and telnet to a partner with `b1_over_telnet`, as LinFBB's telnet port wants) both directions, R: lines, BID/loop/age checks. |
| `import` | `ferrite-import` | JNOS importer (areas, history, users.dat, WP) with a byte-for-byte check of every area file, and ferrite's own BID numbering started after JNOS's counter (`mqueue/sequence.seq`: JNOS numbers its BIDs from it and records them nowhere); the read-only drain report (`outstanding.rs`: what JNOS's SMTP queue and `forward.bbs` still owe, apart from what ferrite's routes would add; any input missing, ambiguous, or not understood makes it incomplete; messages identified as the import identifies them, `identity.rs`). |
| `daemon` | `ferrite-daemon` | Binary `ferrite-bbs`: `run`, `check-config` (and `--database`), `status`, `ready`, `check` (a Nagios plugin per mode, `check.rs`; `packaging/nagios/` for NRPE), `import-jnos`, `outstanding-jnos` (exit 2 when incomplete; `--save`, `--compare`), `translate-jnos`, `convert-jnos-config`, `route simulate`, `user` (and `user key`, `user totp`), `forward kick`, `forward requeue` (by delivery: `--to`, `--all`), `forward unresolved`, `storage` (visible vs retained; purge), `nodes broadcast`, `reload` (also SIGHUP; `reload.rs` says what's live); the forwarding scheduler (each round, the partners with mail queued, within their hours, and a partner with `poll_minutes` that long after its latest session with nothing queued; each partner's call its own task, at most `[forward] max_sessions` at once, within `max_session_minutes`; none while a partner is in session either way; a partner calling in while being called is answered receive-only, so one session owns its queue and offers); the forwarding session history (`history.rs`: each session's row, either way, begun as it starts and finished with what it did, even cut off; one still running at a stop is marked interrupted at the next start; pruned after 400 days), which `status` reads each partner's last session from; what the web's station pages see of the daemon (`web_insights.rs`); the numbers it samples every 5 minutes for them, kept 35 days (`sampler.rs`: what waits, what's held, connections, nodes known, each link up and its port's frames, and the warnings and errors logged, at the five minutes each was logged in, with every five minutes sampled, and those left as it stops); the telnet listener; logging, with warnings and errors counted by event for `status`, and by when, until the sampler has written them (`events.rs`) and the latest lines kept for the web (`logring.rs`: what the log shows, with their span fields; 5,000 lines, and 1,000 warnings and errors apart); admin socket or pipe; listener registry. |

Layers, each depending only on the ones above it:
1. `core`, `store`, `tls`, `ax25`, `net`
2. `config` (needs only `core` and `ax25`, to check calls as the node reads them), `routing`, `convers`, `import`, `axip`, `netrom`
3. `mailbox`, and services that need only config (`aprs`)
4. front ends: `telnet`, `ssh`, `smtp`, `pop3`, `imap`, `nntp`, `web`, `irc`, `fwd`
5. `daemon`, the only crate that knows them all

Front ends never depend on each other (test-only dependencies are fine).
Shared account logic, such as passwords and SSH keys, lives in
`mailbox::auth`.

`packaging/` holds the example config, the systemd unit, `install.sh` (install, upgrade, rollback; no RPM, by decision), `test-install.sh`, which rehearses its failure paths against a scratch root (Linux, no root; CI runs it), `smoke-release.sh`, which runs a built binary once for real (CI runs it on its locked release build), and `nagios/` (NRPE commands and the sudo rule for `check`). A `vX.Y.Z` tag makes a draft GitHub Release (`.github/workflows/release.yml`; the steps are in `CONTRIBUTING.md`, "Releases"). `--version` and `status` name the git revision (`crates/daemon/build.rs`). `docs/jnos-parity.md` lists what a JNOS station provides and where each piece stands in ferrite (the cutover checklist; keep it current when a feature lands). `docs/operations.md` is the operator's guide (build, install, configure, network addresses, upgrades, backups, monitoring), including a test server with `[station] isolated = true` (nothing goes out; queues still fill). The production target is
Fedora x86-64 under systemd, running as an unprivileged user with
`CAP_NET_BIND_SERVICE` and `CAP_NET_RAW`.

## Commands

```sh
cargo test --all-targets
cargo clippy --all-targets          # must be warning-free; CI uses -D warnings
cargo fmt --all
cargo deny check                    # dependency licenses, advisories, sources
node --test crates/web/tests/app.test.cjs
                                    # the web's script (Node 20 or later; nothing installed)
cargo about generate --locked --fail packaging/third-party.hbs -o THIRD-PARTY-LICENSES.txt
                                    # release notices (about.toml; CI does it)
cargo run -p ferrite-daemon -- --config packaging/ferrite.toml.example check-config
# Unix-only code (admin socket, signals, permissions) needs a Linux run: WSL or CI.
```

## Rules

- **Clean-room.** Never read, fetch, copy, translate, or paraphrase JNOS source code.
  The same goes for GPL packet software (LinFBB, LinBPQ, conversd). Allowed sources:
  - RFCs and published protocol specifications
  - JNOS user documentation, and JNOS's observed behavior on the wire
  - the station's own data files (for the importer)

  Each protocol crate cites its sources in `SOURCES.md`. Mark anything not yet
  checked against the actual document as unverified.
- **Licenses.** The project is Apache-2.0 (`LICENSE`, chosen 2026-12-22; set
  once in the workspace `Cargo.toml`), to the extent copyright applies: see
  "AI-assisted development" in `README.md`. Every dependency must still be
  permissively licensed; `deny.toml` enforces this. Don't widen its allow list
  to make a build pass. A new crate gets `license.workspace = true`.
  `about.toml` (the release's third-party notices) accepts the same list:
  change both together.
- **No real callsigns** in code, tests, fixtures, examples, or docs. Use the fake
  format `Q#XXX`: Q, one digit, three letters. Q is never issued as a prefix, so
  these can't impersonate anyone. The standard cast:
  - `Q1ABC` is the local station
  - `Q2XYZ` (and `Q2XYZ-7`) is the forwarding partner
  - `Q3DEF`, `Q4GHI`, `Q5JKL` are other stations
  - `QNODE` is a letters-only NET/ROM alias

  Use `example.org` for hostnames. The one exception is the author's own
  credit, `Ryan T. Smith, N2RTS`, in `NOTICE` and at the top of `README.md`.
- **Private data stays out.** Real messages, captures (`*.pcap`), user files, and
  station configs never go in the repo, and `.gitignore` blocks the obvious ones.
  Public test fixtures are synthetic, with calls mapped to `Q#XXX`.
- **Logging** follows `docs/logging.md`: constant `component: event`
  messages, each with a stable `event` (`component.what_happened`, one
  per message) first; fields only from its table (one name per meaning),
  `outcome` and `duration_ms` where something ends, other times in
  `_secs`; each connection in a `conn` span (`listen::serve`), each
  forwarding session in a `forward` one; `daemon/tests/log_standard.rs`
  checks every `tracing` call and span, and the event catalog
  `docs/log-events.txt` (a renamed or removed event is marked `retired`,
  never deleted). Lists by `LogList`, never `Debug`. Store jobs log in
  their caller's span. No passwords, tokens, bodies, or subjects.
- US English in prose, comments, and docs.

## Status

Everything below is done and tested; checked against stock JNOS 2.0r-rc
(the station's own binary), LinBPQ 6.0.26.1, and LinFBB 7.0.15 in an
isolated test network (private harness, outside the repo; each station in
a network namespace with no route out). In service at the author's
station since the cutover (December 2026).

- **Foundation:** `core` types and the address classifier, strict `config`,
  the daemon (`run`, `check-config`, `status`, `ready`, `reload`), the admin
  socket or pipe, the listener registry, CI, `deny.toml`, and the release
  notices (`about.toml`).
- **Store and import:** `ferrite-bbs import-jnos <dir>` is a dry run by
  default; `--db <new file>` keeps the result. `ftpusers` accounts import
  with Argon2id passwords and roles; `convert-jnos-config` writes a starting
  `ferrite.toml` from `autoexec.nos`. `outstanding-jnos <dir>` reports what
  a JNOS directory still owes, for the drain before cutover; it never
  creates deliveries.
- **Routing:** `translate-jnos` converts the JNOS rules, and
  `route simulate --corpus <db>` replays stored mail. The author's whole
  spool replays exactly as JNOS filed it.
- **Accounts and the BBS:** `ferrite-bbs user add|passwd|roles|list` (and
  `user key`, `user totp`); the mailbox over telnet (character mode for
  people), SSH, plain TCP, and radio, with access control by source network;
  White Pages exchange (`mailbox/src/wp.rs`: what a user registered, `/U`,
  outranks a guess, `/G` or `/I`; a known home BBS is offered at login,
  never saved for the user); the `NODES` command.
- **Mail and news:** SMTP in and out (the `!smtp` routing target, MX or a
  smarthost, `user@hostname` senders), POP3, IMAP, NNTP, Atom feeds.
- **Forwarding:** MBL/RLI ASCII and FBB B1 both directions. Partners call in
  (accounts with the `bbs` role) over telnet, plain TCP (`listen_raw`), or
  NET/ROM; the scheduler calls them by `connect = "telnet host:port"`,
  `"tcp host:port"`, `"netrom CALL-n"`, or `"ax25 PORT CALL"` (straight
  over AX.25 on an `[[axip]]` port) (or a list of these, alternates
  tried in order until one connects), each call its own task, from a
  chosen `source` address if set; then the partner's `after_login`
  lines (telnet, TCP) or `after_connect` lines (radio), such as a
  LinBPQ node's `BBS` command. The SID offers `B1F` only where the
  terminal is binary-clean (`Terminal::binary`: NET/ROM circuits and plain
  TCP, and telnet to a partner with `b1_over_telnet`, LinFBB's way). B1 is
  written from the F6FBB documentation and a capture of the live JNOS link:
  `fwd/tests/private_b1.rs` replays the partner's sessions, and ferrite
  answers line for line as JNOS did. The LZHUF codec (`fwd/src/lzhuf.rs`)
  decodes every captured message and keeps its matches within JNOS's
  2,048-byte ring. B2 isn't offered. Daily bulletin expiry.
- **The native stack:** AX.25 links, AXIP/AXUDP ports, and the NET/ROM node
  in one driver task (`daemon/src/node.rs`). Incoming circuits get the
  mailbox, then forwarding on a SID, and so do direct AX.25 connections
  (PID 0xF0): to the station's call at once, to the node's call once the
  caller sends text (NET/ROM there is the node's). Both kinds take places
  under `[limits]`. Raw AXIP is tested on Linux in
  `unshare -rn`. `netrom/tests/private_capture.rs` verifies NODES, NODES
  polls (0xFE, answered), route quality, and L4 packets against the live JNOS
  link.
- **Chat and the rest:** APRS-IS; convers (`CONV` at the BBS prompt, IRC, and
  the host link, all on one hub; with a link, only callsign accounts send;
  `crates/convers/SOURCES.md` says what's unverified); the web UI; finger
  (`finger.rs`). `Terminal::read_line` must be cancel-safe, so chat can wait
  on input and traffic at once.
- **Private tests:** `tests/routing_corpus.rs` (gated on
  `FERRITE_PRIVATE_JNOS` and `FERRITE_PRIVATE_CALL`), the capture tests on
  `FERRITE_PRIVATE_PCAP`, and the saved LZHUF messages on
  `FERRITE_PRIVATE_FBB_BLOCKS` are `#[ignore]`d: run them on purpose with
  `-- --ignored`, and they fail if their input is missing. The blocks
  directory holds nine compressed messages from the first capture (since
  replaced) and eight from the 2026-12-22 one (12 hours, six link sessions),
  which the capture tests run on.
- **Done:** the cutover, in one step straight to the native stack (decided
  2026-12-22; the runbook is the author's, outside the repo). JNOS is
  retired, so the SMTP capture it was wanted for is moot.

## To-do

The GitHub issues are the to-do list
(<https://github.com/n2rts/ferrite-bbs/issues>): features, tests still to
write, and checks against live or reference stations. Add new work there,
not to this file or `docs/`. A `SOURCES.md` row marked unverified, or a
parity row on hold, links the issue that covers it.
