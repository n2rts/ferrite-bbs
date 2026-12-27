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
| **Verified** | Equivalent, and checked against JNOS (a capture, or the interop harness) |
| **Implemented** | Equivalent in ferrite's tests, not yet checked against JNOS or a real client |
| **Partial** | Some of it, or with a difference a user or sysop would notice |
| **Missing** | Not there |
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
| `start smtp` (server and client) | Implemented | No capture of JNOS SMTP yet |
| `start pop3` | Implemented | |
| `start finger` | Implemented | |
| `start forward` | Verified | Scheduler; partners call in or are called |
| `start convers` (the convers server) | Partial | Users chat with `CONV` and IRC, `[convers] link` joins a hub, and AX.25 callers to `[netrom] convers_call` (JNOS's `convers mycall`) go straight into chat; clients and hosts that connected to JNOS's convers port (3600) have no server to reach |
| `start httpvnc` | Retired | ferrite's web interface |
| `start ftp` | Missing | File transfer; see the file commands in section 2 |
| `start ttylink` | Missing | Keyboard chat with the console; ferrite has no console |
| `start trace`, `trace` | Retired | The log (`docs/logging.md`) |
| `start rip`, `rip ...` | Host | AMPRNet routes are the host's (`docs/operations.md`, section 4) |
| `at ... "mbox kick"` | Retired | `[forward] interval_minutes` |
| `at ... "wp kick"`, `"wp update"` | Retired | `[wp] update_hours` |
| `at ... "expire"` | Partial | Daily, `[expire] bulletin_days` for every area alike; JNOS can set ages per area |
| `at ... "netrom save"`, `netrom load` | Implemented | Saved every 20 minutes and at shutdown (`netrom-routes.txt` in the data directory), restored at start aged by the broadcasts missed while down |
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
| `VH` (sysop: held, verbose) | Partial | `LH` lists them, `V n` reads one |
| `S`, `SP`, `SB`, `ST`, `SR` | Implemented | |
| `SC` (copies, asks Cc:) | Implemented | Each copy is its own message |
| `SF user [n]` (send a copy on) | Implemented | |
| `K n`, `KM` | Implemented | |
| `KA`, `KU` (unkill) | Implemented | `KA` in your own mailbox (anywhere for the sysop); `KU` undoes this session's kills, the message getting a new number |
| `M`, `ML [n \| call]` | Partial | `M` (and `U`) who's on now; `ML` who has been on and when, without JNOS's connection counts |
| `MS` (system statistics) | Missing | |
| `MC`, `MM` | Implemented | Sysop copy and move |
| `N`, `NODES`, `N node`, `NR` | Implemented | As JNOS: `N` lists nodes; a name is registered with `NAME` (and shown with `NAME` alone), not `N` |
| `NRR` | Missing | NET/ROM route record |
| `C` (connect onward) | Implemented | `C node` (a call or an alias from `N`) opens a NET/ROM circuit from the user's call, and `C port call` a direct AX.25 connection on one of the `[[axip]]` ports, until either end disconnects; accounts that may send only |
| `T`, `TELNET host` | Partial | Named telnet gateways (`[[mailbox.gateway]]`), on every connection; no free `T host` |
| `F`, `FINGER` | Partial | Named finger gateways; no `F user` or `F user@host` |
| `J`, `JHEARD` | Implemented | The stations heard on each AX.25 port, latest first: when, and how many frames (the last 100 a port) |
| `IH` (IP heard) | Retired | JNOS's own IP stack's heard list; ferrite uses the host's network stack |
| `P`, `PORTS` | Implemented | Each AX.25 port: its name (what `C port call` takes), neighbor, link, and when it was last heard |
| `PING` | Missing | |
| `IP` (IP routes) | Retired | The host's routing |
| `I`, `INFO` | Implemented | |
| `OP`, `OPERATOR` | Partial | As JNOS when no one is attending: the sysop isn't at the keyboard, leave a message. No keyboard chat |
| `Q` (callbook query) | Partial | Says there's no callbook (it no longer logs off) |
| `CONV [channel]` | Implemented | |
| `D`, `DU`, `U`, `W`, `Z` (files) | Missing | Download, upload, list, delete files |
| `E`, `ESCAPE` | Missing | A gateway session ends when the far end closes (or after 30 idle minutes) |
| `X` | Implemented | Expert prompt |
| `XA` (the area in the prompt) | Partial | Ferrite's prompt always names the area, expert or not; there's no toggle |
| `XN` (the node's alias and call in the prompt) | Missing | |
| `XP` (line mode) | Partial | Ferrite's telnet negotiates line or character mode itself (character mode, with line editing, for people); the user can't switch it |
| `XR` (a `Reply-to:` header on mail sent) | Missing | |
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
| Direct AX.25 to the station's call (`ax25 mycall`) | Implemented | The mailbox, greeted at once |
| Direct AX.25 to the BBS call and alias (`ax25 bbscall`, `ax25 alias`) | Implemented | `[netrom] mailbox_calls` |
| Direct AX.25 to the node's call | Implemented | The caller's first data decides: NET/ROM, or text for the mailbox |
| `ax25 ttycall` | Implemented | `[netrom] ttylink_call`: with no console here, a direct AX.25 connection to it leaves the sysop a message (personal mail to the station's call), account or not; JNOS gave callers the console only when attended |
| NODES broadcasts, polls, quality, obsolescence | Verified | |
| NET/ROM transit (relaying other nodes' circuits) | Implemented | `[netrom] transit` (on by default): a packet for another node goes to the next hop in the node table, TTL one less; dropped when the TTL runs out, with no route, or when the route leads back where it came from |
| `netrom nodefilter` | Implemented | `[netrom] node_filter` (`none`, `accept`, `reject`) and `node_filter_neighbors`. A neighbor filtered out is still a destination itself |
| `netrom g8bpq` | Implemented | `[netrom] g8bpq`: connect requests carry the round-trip time (two bytes, seconds, low first), and an extended request is answered with the TTL, as the station's JNOS sent them (capture, 2026-12-22) |
| `mbox mailfor` ("mail for" beacons) | Implemented | `[netrom] mail_for_seconds`, `mail_for_ports` (`mbox mport`), `mail_for_exclude`: a UI frame to `MAIL`, `Mail for: ` and the mailboxes with unread mail, as stock JNOS 2.0r-rc sends it; none while nobody has mail |
| Outgoing direct AX.25 forwarding | Implemented | `connect = "ax25 PORT CALL"` in a partner's `routes.toml` entry: from the station's call, on that `[[axip]]` port |
| AX.25 link parameters (`maxframe`, `paclen`, `irtt`, `retries`) | Implemented | `[[axip]]` |

## 4. Mail and traffic

| JNOS | Status | Notes |
|---|---|---|
| Personal mail, bulletins, areas | Verified | The author's whole spool replays as JNOS filed it |
| NTS traffic: routing and filing | Verified | Same replay |
| NTS traffic: `LT`, `L> zip`, `L@ ntsxx` | Implemented | Section 2 |
| `rewrite`, `alias`, `forward.bbs` | Verified | `translate-jnos`, replayed |
| `!ng!` (newsgroup) alias targets | Retired | Ferrite's NNTP serves the areas as newsgroups (`[nntp]`); the router skips these targets. The station's JNOS posted to a news server it never ran |
| Holds: loop, age, sysop | Implemented | |
| White Pages exchange | Implemented | |
| `mbox haddress`, `mbox register` | Implemented | |
| `third-party` | Implemented | JNOS's default (on): any account allowed to send may send anywhere. Off, JNOS's `S` delivers to local accounts only |
| `mbox newmail` | Implemented | At login, `New mail in:` and the areas with unread mail that came since the last login (held mail aside, only areas the user can read), as JNOS lists them; `AN` lists every area with unread mail |

## 5. Forwarding

| JNOS | Status | Notes |
|---|---|---|
| FBB B1, both directions | Verified | Nine captured sessions replayed |
| MBL/RLI ASCII | Verified | Against JNOS, LinBPQ, LinFBB in the harness |
| Alternate connect lines | Implemented | |
| A lost confirmation on a BBS partner | Implemented | Logged (`forwarding.unconfirmed`), stays queued, offered again; a partner that has it refuses it by BID, so nothing is lost or doubled. SMTP, with no BID, lists such deliveries for `forward unresolved` instead |
| Winlink (`mbox winlinkcalls`) | Missing | |

## 6. Internet mail, news, chat, APRS

| JNOS | Status | Notes |
|---|---|---|
| SMTP relay, MX or smarthost | Implemented | |
| SMTP XLZW compression | Retired | Declined in EHLO; plain SMTP |
| POP3 with `ftpusers` passwords | Implemented | |
| NNTP | Implemented | ferrite's own reader |
| Convers hub link | Implemented | Unverified against a real hub |
| APRS-IS login, beacons, packet log | Implemented | |
| APRS messaging | Partial | Messages to the station's APRS call are acknowledged (each copy) and filed once as personal mail to the station; `?APRST`, `?PING?`, `?APRSP`, `?APRSS` are answered. No `EMAIL` gateway, and messages can't be sent from the BBS. (`aprs listen` itself starts the APRS-IS client, which `[aprs]` is) |

## 7. Migration and rollback

| What | Status | Notes |
|---|---|---|
| Messages, byte for byte | Verified | `import-jnos` checks every area file |
| BID history | Implemented | |
| Accounts (`ftpusers`, `users.dat`) | Implemented | |
| BIDs of mail entered at JNOS | Host | JNOS makes them when it forwards and records them nowhere (its `Message-Id` is `<number@host>`), so they import without a BID. Copies that come back carry the station's R: line and are caught as loops; released held ones are set aside for the sysop |
| Mail held in JNOS | Implemented | The import marks what JNOS held (not loops, not history); releasing its last held copy routes it once, leaving out the partners JNOS had forwarded it to and stations in its R: lines; no BID or no destination sets it aside for the sysop. A kill of the last held copy refuses it |

## 8. Running the station

| JNOS | Status | Notes |
|---|---|---|
| Console commands | Retired | `ferrite-bbs` subcommands, the admin socket, the web's sysop pages |
| `mbox kick`, `forward kick` | Implemented | `ferrite-bbs forward kick` |
| `netrom` table and route commands | Partial | `N`, `NR` at the BBS, `status`; the table is saved across restarts |
| Logs | Implemented | `docs/logging.md` |
