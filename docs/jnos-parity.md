# JNOS parity

What a JNOS station provides, and where each piece stands in ferrite. It's
the list a cutover is checked against: verifying that what's implemented
works is a different review from checking that everything a station
depends on exists. Sources: JNOS's user documentation (the mailbox
commands are Appendix A of the JNOS 2 manual), JNOS's configuration
commands, its behavior on the wire, and ferrite's code and tests. Nothing
here comes from JNOS source code.

Each capability has one status:

| Status | Meaning |
|---|---|
| **Verified** | Equivalent, and checked against JNOS (a capture, or the interop harness), or against another BBS the notes name (LinBPQ, LinFBB) where JNOS wasn't tried |
| **Implemented** | Equivalent in ferrite's tests, not yet checked against JNOS, another BBS, or a real client |
| **Partial** | Some of it, or with a difference a user or sysop would notice |
| **Missing** | Not there |
| **Not planned** | Not there, left out on purpose; the notes say why. A station that needs it can ask |
| **Retired** | Replaced on purpose by something else, named |
| **Host** | The operating system does it (routing, DNS, scheduling) |
| **Not yet classified** | What the JNOS feature does still needs checking |

Whether a station *needs* a missing piece is the station's question, not
this page's: an operator records that with their own cutover notes, from
what the station's users actually do (JNOS's `mbox trace` log records
every mailbox command).

## 1. Services, listeners, scheduled jobs

| JNOS | Status | Notes |
|---|---|---|
| `start ax25`, `start netrom` | Verified | NET/ROM circuits, NODES, polls, and B1 replayed from captures |
| `start telnet` | Verified | The BBS over telnet; also plain TCP (`listen_raw`) and SSH |
| `start smtp` (server and client) | Verified | Both ways with JNOS 2.0r-rc in the interop harness (plain SMTP; JNOS with `smtp sendlzw on` doesn't try XLZW). No capture of the live station's SMTP |
| `start pop3` | Implemented | |
| `start finger` | Implemented | |
| `start forward` | Verified | Scheduler; partners call in or are called |
| `start convers` (the convers server) | Partial | Users chat with `CONV` and IRC, `[convers] link` joins a hub, and AX.25 callers to `[netrom] convers_call` (JNOS's `convers mycall`) go straight into chat. Not planned: a convers port (3600) for clients and hosts to connect to, which nothing showed the station's users relied on |
| `start httpvnc` | Retired | ferrite's web interface |
| `start ftp` | Missing | File transfer; see the file commands in section 2. On hold, the station's choice (2026-12-27): [#4](https://github.com/n2rts/ferrite-bbs/issues/4) |
| `start ttylink` | Missing | JNOS's telnet ttylink service (keyboard chat with the console, which ferrite hasn't got). The AX.25 ttylink call is in section 3. On hold, the station's choice (2026-12-27): [#21](https://github.com/n2rts/ferrite-bbs/issues/21) |
| `start trace`, `trace` | Retired | The log (`docs/logging.md`) |
| `start rip`, `rip ...` | Host | AMPRNet routes are the host's (`docs/operations.md`, section 4) |
| `at ... "mbox kick"` | Retired | `[forward] interval_minutes` |
| `at ... "wp kick"`, `"wp update"` | Retired | `[wp] update_hours` |
| `at ... "expire"` | Partial | Daily, `[expire] bulletin_days` for every area alike; JNOS can set ages per area. On hold, the station's choice (2026-12-27): [#22](https://github.com/n2rts/ferrite-bbs/issues/22) |
| `at ... "netrom save"`, `netrom load` | Implemented | Saved every 20 minutes and at shutdown (`netrom-routes.txt` in the data directory), restored at start aged by the broadcasts missed while down, under today's settings: a route the node filter now refuses, below the minimum quality, through a neighbor with no port now, or learned at another port quality isn't put back |
| `at ... "tcp clean"`, shell housekeeping | Retired | Nothing to clean |
| `motd` | Implemented | `[mailbox] motd`, after the greeting |

## 2. Mailbox commands

| JNOS | Status | Notes |
|---|---|---|
| `?`, `H`, `HELP` | Implemented | |
| `A`, `AF`, `AN`, `A name` | Implemented | `A` and `AF` both show descriptions; `AN` the areas with unread mail |
| `B`, `BYE` | Implemented | |
| `L` (unread), `LM`, `L n [m]`, `LA`, `LB`, `LT`, `LL n` | Implemented | As JNOS: `L` and `LM` list the unread |
| `LS subject`, `L> to`, `L< from`, `L@ bbs` | Implemented | With or without a space before the text |
| `R n`, a bare number, Enter (the next), `RM` | Implemented | As JNOS: `RM` reads the unread in this area; Enter reads the next once one has been read here |
| `V`, `VM` | Implemented | `V` (and `RH`) read with every header, `VM` the unread |
| `VH` (sysop: held, verbose) | Partial | `LH` lists them, `V n` reads one with every header: the same, in two steps. Not planned as one command |
| `S`, `SP`, `SB`, `ST`, `SR` | Implemented | |
| `SC` (copies, asks Cc:) | Implemented | Each copy is its own message |
| `SF user [n]` (send a copy on) | Implemented | |
| `K n`, `KM` | Implemented | As in JNOS, a killed message isn't forwarded: killing its last live copy withdraws what hasn't gone (`KU` undoes both, but not a `KS` before it). `KS n` stops a message you sent that isn't filed here (personal mail for another BBS), from `SENT`: every recipient of it. One being offered at that moment is said to be; if the offer doesn't go through, it isn't tried again. A hold stays in force through both |
| `KA`, `KU` (unkill) | Implemented | `KA` in your own mailbox (anywhere for the sysop); `KU` undoes this session's kills, the message getting a new number |
| `M`, `ML [n \| call]` | Partial | `M` (and `U`) who's on now; `ML` who has been on and when. Not planned: JNOS's connection counts |
| `MS` (system statistics) | Not planned | `ferrite-bbs status` gives the sysop the station's state; `I` tells users about the station |
| `MC`, `MM` | Implemented | Sysop copy and move |
| `N`, `NODES`, `N node`, `NR` | Implemented | As JNOS: `N` lists nodes; a name is registered with `NAME` (and shown with `NAME` alone), not `N` |
| `NRR` | Not planned | NET/ROM route record: a diagnostic few nodes answer; `NR` and `N node` show the routes |
| `C` (connect onward) | Implemented | `C node` (a call or an alias from `N`) opens a NET/ROM circuit from the user's call, and `C port call` a direct AX.25 connection on one of the `[[axip]]` ports (the link stays on that port while it lasts, whatever else connects), until either end disconnects; accounts that may send only. While it's connecting, `A` on a line of its own gives up (Enter alone doesn't, nor does another line, which is dropped rather than run afterwards); the telnet gateway likewise |
| `T`, `TELNET host` | Partial | Named telnet gateways (`[[mailbox.gateway]]`), on every connection. Not planned: `T` to any host, which would let any user open connections from the station to anywhere |
| `F`, `FINGER` | Partial | Named finger gateways. Not planned: `F user@host` to any host, for the same reason as `T` |
| `J`, `JHEARD` | Implemented | The stations heard on each AX.25 port, latest first: when, and how many frames (the last 100 a port) |
| `IH` (IP heard) | Retired | JNOS's own IP stack's heard list; ferrite uses the host's network stack |
| `P`, `PORTS` | Implemented | Each AX.25 port: its name (what `C port call` takes), neighbor, link, and when it was last heard |
| `PING` | Not planned | An ICMP ping from the station, for users: the host's own `ping` is the sysop's |
| `IP` (IP routes) | Retired | The host's routing |
| `I`, `INFO` | Implemented | |
| `OP`, `OPERATOR` | Partial | As JNOS when no one is attending: the sysop isn't at the keyboard, leave a message (and the ttylink call takes one). Not planned: keyboard chat, which needs a console; `CONV` and IRC reach a sysop who's there |
| `Q` (callbook query) | Partial | Says there's no callbook. Not planned: a callbook lookup, which needs an online callbook service |
| `CONV [channel]` | Implemented | |
| `D`, `DU`, `U`, `W`, `Z` (files) | Missing | Download, upload, list, delete files: they go with `start ftp`. On hold, the station's choice (2026-12-27): [#4](https://github.com/n2rts/ferrite-bbs/issues/4) |
| `E`, `ESCAPE` | Not planned | A gateway or `C` session ends when the far end closes, or after 30 idle minutes (more than 256 KiB typed ahead of a far end that isn't taking it ends the whole session); an escape character typed over a packet link is easily sent by mistake |
| `X` | Implemented | Expert prompt |
| `XA` (the area in the prompt) | Partial | Ferrite's prompt always names the area, expert or not; no toggle is planned, since there's nothing to turn on |
| `XN` (the node's alias and call in the prompt) | Not planned | Ferrite's prompt is its own (the area); the node's alias and call are in `I` and `N` |
| `XP` (line mode) | Partial | Ferrite's telnet negotiates line or character mode itself (character mode, with line editing, for people); no toggle is planned |
| `XR` (a `Reply-to:` header on mail sent) | Not planned | Replies reach the sender at their From address, which ferrite always writes (`call@` the station's address) |
| `XM n` | Implemented | Also `PAGE n` |

`X` toggles expert mode, and the `X` commands after it are settings of
their own. What each does was seen on stock JNOS 2.0r-rc (2026-12-27):
`XA` and `XN` add the area and the node to the prompt, `XP` answers
`LINEMODE is now disabled`, and `XR` `'Reply-to: ' header is not added when
sending mail.` `XG` is refused there (`XG invalid.`), so it isn't listed.

## 3. AX.25, NET/ROM, the node

| JNOS | Status | Notes |
|---|---|---|
| NET/ROM circuits to the node, the mailbox on them | Verified | |
| Direct AX.25 to the station's call (`ax25 mycall`) | Verified | The mailbox, greeted at once. From the JNOS console and from LinBPQ (direct L2) in the harness |
| Direct AX.25 to the BBS call and alias (`ax25 bbscall`, `ax25 alias`) | Verified | `[netrom] mailbox_calls`; both reached the mailbox in the harness (2026-12-26) |
| Direct AX.25 to the node's call | Verified | The caller's first data decides: NET/ROM, or text for the mailbox (from the JNOS console in the harness). The node's alias is not an AX.25 destination ferrite answers: only its call is |
| `ax25 ttycall` | Implemented | `[netrom] ttylink_call`: with no console here, a direct AX.25 connection to it leaves the sysop a message (personal mail to the station's call), account or not; JNOS gave callers the console only when attended |
| NODES broadcasts, polls, quality, obsolescence | Verified | |
| NET/ROM transit (relaying other nodes' circuits) | Implemented | `[netrom] transit` (on by default): a packet for another node goes to the next hop in the node table, TTL one less; dropped when the TTL runs out, with no route, or when the route leads back where it came from. Off, the NODES broadcast names only this node, so no neighbor learns a route through it |
| `netrom nodefilter` | Implemented | `[netrom] node_filter` (`none`, `accept`, `reject`) and `node_filter_neighbors`. A neighbor filtered out is still a destination itself |
| `netrom g8bpq` | Implemented | `[netrom] g8bpq`: connect requests carry the round-trip time (two bytes, seconds, low first), and an extended request is answered with the TTL, as the station's JNOS sent them (capture, 2026-12-22). Ferrite sending them isn't checked against a peer yet |
| `mbox mailfor` ("mail for" beacons) | Implemented | `[netrom] mail_for_seconds`, `mail_for_ports` (`mbox mport`), `mail_for_exclude`: a UI frame to `MAIL`, `Mail for: ` and the mailboxes with unread mail, as stock JNOS 2.0r-rc sends it; none while nobody has mail |
| Outgoing direct AX.25 forwarding | Implemented | `connect = "ax25 PORT CALL"` in a partner's `routes.toml` entry: from the station's call, on that `[[axip]]` port |
| AX.25 link parameters (`maxframe`, `paclen`, `irtt`, `retries`) | Implemented | `[[axip]]`, for every link on the port, incoming or out, whoever the other end is; each link stays on the port it started on, and frames for it from another port are ignored (a connect request there is answered DM) |

## 4. Mail and traffic

| JNOS | Status | Notes |
|---|---|---|
| Personal mail, bulletins, areas | Verified | The author's whole spool replays as JNOS filed it |
| NTS traffic: routing and filing | Verified | Same replay |
| NTS traffic: `LT`, `L> zip`, `L@ ntsxx` | Implemented | Section 2 |
| `rewrite`, `alias`, `forward.bbs` | Verified | `translate-jnos`, replayed |
| `!ng!` (newsgroup) alias targets | Retired | Ferrite's NNTP serves the areas as newsgroups (`[nntp]`); the router skips these targets. The station's JNOS posted to a news server it never ran |
| Holds: loop, age, sysop | Implemented | |
| White Pages exchange | Verified | In the harness: updates out, with the full hierarchical home address, stored by LinBPQ and LinFBB (ZIP, name, and QTH too, when a line has them); JNOS files them unread in its `wp` mailbox and learns homes from message headers instead ([#13](https://github.com/n2rts/ferrite-bbs/issues/13)). Updates in, proposed to `WP` (`FA P ... WP`, the form the live stations use), read and not filed, LinBPQ's own populated ones included. Only those forms: the harness JNOS's own `wp update now` proposed its updates to the station's call, and they arrived as personal mail |
| `mbox haddress`, `mbox register` | Implemented | |
| `third-party` | Partial | On (JNOS's default) is how ferrite works: any account allowed to send may send anywhere. Off (JNOS's `S` delivering to local accounts only) isn't implemented, and `convert-jnos-config` notes the directive rather than converting it: a station that had it off loses that restriction |
| `mbox newmail` | Implemented | At login, `New mail in:` and the areas with unread mail that came since the last login (held mail aside, only areas the user can read), as JNOS lists them; `AN` lists every area with unread mail |

## 5. Forwarding

| JNOS | Status | Notes |
|---|---|---|
| FBB B1, both directions | Verified | Nine captured sessions replayed |
| MBL/RLI ASCII | Verified | Against JNOS, LinBPQ, LinFBB in the harness |
| Alternate connect lines | Verified | With LinBPQ in the harness (2026-12-24/25); not tried with JNOS |
| A lost confirmation on a BBS partner | Verified | Logged (`forwarding.unconfirmed`) and left queued, to be offered again. A partner that has it usually declines it by BID, but a decline (B1 `-`, MBL `NO`) can also be a refusal, so it's recorded `declined`, not sent (docs/operations.md, "The log"): for mail that matters, check with the partner. With JNOS killed mid-batch in the harness, everything stayed queued, went again, and arrived once each. SMTP, with no BID, lists such deliveries for `forward unresolved` instead |
| Winlink (`mbox winlinkcalls`) | Not planned | JNOS 2.0 forwards with Winlink's CMS servers by B2F over telnet, with Winlink's own login. Ferrite has no B2F, and the station's JNOS never had a Winlink forward entry (its `winlinkcalls` was set, nothing used it) |

## 6. Internet mail, news, chat, APRS

| JNOS | Status | Notes |
|---|---|---|
| SMTP relay, MX or smarthost | Implemented | |
| SMTP XLZW compression | Retired | Declined in EHLO; plain SMTP |
| POP3 with `ftpusers` passwords | Implemented | |
| NNTP | Implemented | ferrite's own reader |
| Convers hub link | Implemented | Unverified against a real hub: [#26](https://github.com/n2rts/ferrite-bbs/issues/26) |
| APRS-IS login, beacons, packet log | Implemented | |
| APRS messaging | Partial | Messages to the station's APRS call are filed as personal mail to the station, and acknowledged only once stored: a repeat while storing is ignored, one after it is acknowledged again, and one after a failure (or a full inbox) tries again. Numbered and unnumbered messages are told apart. That memory lasts two hours and not across a restart, when a message whose ack was lost may be filed twice, never lost. `?APRST`, `?PING?`, `?APRSP`, `?APRSS` are answered; `g/CALL` in the login filter lets them through. Not planned: the `EMAIL` gateway (mail from anyone on APRS, unauthenticated) and sending messages from the BBS |

## 7. Migration and rollback

What the import and rollback cover. Some of a general move isn't here, by
the author's station's choice (its sysop was its only active user), and
another station should decide for itself:

- **POP3 passwords.** Ferrite's POP3 takes the BBS password; JNOS's
  separate `popusers` passwords aren't imported.
- **Read state.** JNOS's per-user read marks aren't imported: everything
  starts unread.
- **Pending deliveries.** Messages are imported, what JNOS still owed
  isn't: drain its queues first. `outstanding-jnos` reports what's left,
  read-only.
- **Rollback evidence.** A delivery ferrite marked sent was confirmed by
  the partner; a declined one may have been a duplicate or a refusal.
  Reconcile by BID before reposting anything to JNOS.

| What | Status | Notes |
|---|---|---|
| Messages, byte for byte | Verified | `import-jnos` checks every area file |
| BID history | Implemented | |
| Accounts (`ftpusers`, `users.dat`) | Implemented | |
| BIDs of mail entered at JNOS | Partial | JNOS gives such mail a BID only when it forwards it, numbered from `mqueue/sequence.seq`, and records it nowhere (its `Message-Id` is `<number@host>`), so it imports without a BID. The import starts ferrite's own numbering after JNOS's counter, so new BIDs don't repeat JNOS's; it can't recover the BIDs JNOS already gave, and without `spool/mqueue` in the copy numbering starts at 1. Copies that come back carry the station's R: line and are caught as loops; released held ones are set aside for the sysop. The counter on rollback: [operations, section 6](operations.md#6-importing-from-jnos) |
| Mail held in JNOS | Implemented | The import marks what JNOS held (not loops, not history); releasing its last held copy routes it once, leaving out the partners JNOS had forwarded it to and stations in its R: lines; no BID or no destination sets it aside for the sysop. A kill of the last held copy refuses it |

## 8. Running the station

| JNOS | Status | Notes |
|---|---|---|
| Console commands | Retired | `ferrite-bbs` subcommands, the admin socket, the web's sysop pages |
| `mbox kick`, `forward kick` | Implemented | `ferrite-bbs forward kick` |
| `netrom` table and route commands | Partial | `N`, `NR`, `PORTS`, `JHEARD` at the BBS, `status`; the table is saved across restarts. Not planned: permanent routes (`netrom route add`; the station had none), `route info`, `hidden`, and `derate`, which with one neighbor changes nothing |
| Logs | Implemented | `docs/logging.md` |
