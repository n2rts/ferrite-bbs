# Running ferrite-bbs

How to build, install, configure, and look after ferrite-bbs on a Linux host
with systemd (written on Fedora). The examples use the fake calls this project
uses everywhere: Q1ABC is your station, Q2XYZ a forwarding partner, and
`192.0.2.x` stands for your own addresses.

## 1. Build

On the host, or anywhere with the same architecture (WSL works):

```sh
sudo dnf install gcc git
curl --proto '=https' -sSf https://sh.rustup.rs | sh   # or dnf install rust cargo
git clone <your copy of the repo> ferrite-bbs && cd ferrite-bbs
cargo build --release --locked
target/release/ferrite-bbs --version
bash packaging/smoke-release.sh target/release/ferrite-bbs
```

`--version` names the git revision the binary was built from, with
`-modified` if tracked files differed from it, along with the compiler and
target. `status` shows the same on its `build` line, so you can tell two
builds of one version apart. The smoke test runs the binary for real once,
on a temporary isolated station, and checks that it starts and becomes
ready. CI does the same with its own release build, and keeps that binary
with its checksum.

Or use a release: unpack `ferrite-bbs-X.Y.Z-linux-x86_64.tar.gz` (check it
against its `.sha256` first) and work from inside it; `build.txt` there says
how the binary was built.

## 2. Install

```sh
sudo packaging/install.sh            # target/release/ferrite-bbs, or a release's binary
```

The first run:
- makes the `ferrite` system user;
- creates `/etc/ferrite-bbs/` with the example `ferrite.toml` and
  `routes.toml`, and `/var/lib/ferrite-bbs/` for the database;
- installs `/etc/systemd/system/ferrite-bbs.service`.

It doesn't start anything. The service runs as `ferrite` with only two
capabilities: low ports (SMTP on 25) and the raw socket AXIP needs.
AX.25 and NET/ROM are ferrite's own, so the kernel's AX.25 support (its
modules, `kissattach`, ax25-tools) isn't needed, and any kernel will do.

## 3. Configure

Start from `packaging/ferrite.toml.example` and `packaging/routes.toml.example`
(the installer puts copies in `/etc/ferrite-bbs/`), which explain every
setting. A station moving from JNOS can have both made from its JNOS files
instead. Copy the JNOS directory somewhere you can read it, say `~/jnos`,
while JNOS is stopped or quiet:

```sh
# The main config and secrets, from autoexec.nos:
ferrite-bbs convert-jnos-config ~/jnos --output /tmp/ferrite.toml
# The routing rules, from rewrite, alias, and forward.bbs:
ferrite-bbs translate-jnos ~/jnos --config /tmp/ferrite.toml --output /tmp/routes.toml
```

Both commands report anything they couldn't translate exactly. Read those
reports, then compare the results with `packaging/ferrite.toml.example`.

`convert-jnos-config` writes `[netrom]` and the `[[axip]]` sections from
JNOS's `attach axip` and `netrom` lines, ready to use. **Don't run ferrite's
node while JNOS still runs the same AXIP link:** two stacks on one link fight
over it. An isolated test server doesn't use them (section 5).

Over radio the BBS answers two ways, as JNOS's does, with the same mailbox
and the same accounts: a NET/ROM circuit to the node, and a direct AX.25
connection. A direct connection to the station's call (`[station]
callsign`) is greeted at once. One to the node's call (`[netrom] call`)
waits for the caller's first data: NET/ROM goes to the node, text to the
mailbox. Either way the caller's callsign is the login: its account if it
has one, a guest if `[mailbox] guest_login` allows, otherwise "Not
permitted."; sysop
commands wait for a one-time code; and a partner that sends its SID
forwards. Each session takes a place under `[limits]` (`netrom` and `ax25`)
and shows in `status`.

An outgoing NET/ROM call waits as long as its own tries take (`[netrom]
timeout_seconds` for each of `retries` + 1: 3 minutes with the defaults)
and 30 s more; each try goes by the next route to the node, so a
neighbor gone quiet holds it for one try. An outgoing AX.25 call waits as
long as its link's tries take on its port (the `[[axip]]` port's `t1_ms`
to start, backed off for each of `retries`: 268 s with the defaults) and
30 s more.
If the caller gives up, ferrite stops retrying that call and withdraws
its unsent requests. Other circuits sharing the same link stay up. An
answer that comes anyway, to a call given up for any reason (the caller
left, the retries ran out, the route went), is told to let go: a NET/ROM
Connect Ack from the node called gets a disconnect request, and an AX.25
UA on the link's own port a DISC, with no session started. That DISC
doesn't disturb a new link to the same station on another port.
Each retry of an unanswered NET/ROM call uses the best route then
available, keeping the same circuit numbers and retry limit. If no route
remains, the call ends. Established circuits keep their original next hop.

An AX.25 link stays on its port through the final acknowledgement and
disconnect. A learned NET/ROM neighbor can be heard on a different port
after its routes age out. Configured neighbors keep their assigned ports.
While a link between two calls is disconnecting on a port (ending
normally, or answering a connect given up), no new one between them
starts there (the far end's UA couldn't say which it answers): `C port
call` says to try again in a moment, and a NET/ROM call's packets wait
for the release, then go on a new link. Another port is unaffected.

When a direct AX.25 session ends, its link stays up until the far end
has taken everything it was sent (a long listing on a slow path can take
many minutes), then disconnects. If none of that data is acknowledged for
five minutes (a far end that only keeps answering busy, say), the link is
disconnected anyway and `ax25.drain_abandoned` says how many bytes were
left. A NET/ROM circuit whose session has ended is held to the same five
minutes (`netrom.drain_abandoned`): a node that answers choked and takes
nothing, as JNOS does, keeps a live session's circuit for as long as it
answers, but not an ended one's.

A radio session (a NET/ROM circuit's, or a direct link's) may have at
most 16 KiB written that the far end hasn't acknowledged; past that, the
session waits until the far end takes some, so a slow or busy station
holds back only its own session. A session that ends leaves at most that
much to finish sending, and what all ended sessions leave is held to
256 KiB in all: past it, the largest is cut off
(`ax25.drain_over_budget`, `netrom.drain_over_budget`). On a link that
also carries NET/ROM, which stays up after the session, the next session
there starts with what the last one left counted against it, and only the
unsent text is dropped, never the NET/ROM (`ax25.ended_text_dropped`). The `radio` line
of `ferrite-bbs status` shows both totals.

An input line over 4,096 bytes keeps its first 4,096, and the rest
up to its line ending is dropped (`ax25.line_cut_short`,
`netrom.line_cut_short`), as over telnet.

At a stop, the node admits nothing new: connects asked for are refused,
a station starting a link gets DM, a new NET/ROM circuit is refused, and
no session starts. It aborts its circuits, disconnects each link once it
has sent what it holds, and goes on reading and answering frames for
that for up to three seconds. A link whose far end still hasn't taken
what it holds is then disconnected anyway, so the far end doesn't keep a
session the stopped node has forgotten, and `ax25.links_left_at_stop`
says how many links didn't finish and how many bytes they held. Then it
saves its routes and lets its sockets go.

If the radio stops while the daemon is serving (a fault: the daemon logs
`daemon.worker_stopped`, and `ready` fails until a restart), what it
showed goes with it: `status`, the web, and the BBS's `P`, `N`, and `J`
show no links, ports, nodes, or heard list rather than the last ones as
if still live, and a NET/ROM or AX.25 connect fails at once.

The node's table of NET/ROM routes is saved every 20 minutes and at
shutdown, in `netrom-routes.txt` in the data directory, and read back at the
next start, aged by the NODES broadcasts it missed while it was down, so a
long outage doesn't bring back routes that have gone. The settings at the
start apply to what's read back: a route `node_filter` now refuses, below
`min_quality`, or through a neighbor whose port is gone isn't restored, and
after a change to `port_quality` only the neighbors themselves are, until
their next broadcasts.

Then install them:

```sh
sudo install -m 0640 -o root -g ferrite /tmp/ferrite.toml /tmp/routes.toml /etc/ferrite-bbs/
# Only if convert-jnos-config said "secrets written to /tmp/secrets.toml",
# or you wrote one yourself (forwarding logins):
sudo install -m 0600 -o ferrite -g ferrite /tmp/secrets.toml /etc/ferrite-bbs/
sudo runuser -u ferrite -- ferrite-bbs --config /etc/ferrite-bbs/ferrite.toml check-config
```

`check-config` reports problems with file, line, and column.

**The secrets file must be named in the config.** `convert-jnos-config`
names it only when it wrote one (an APRS passcode). Otherwise the line is
commented out, and a secrets file you write yourself is silently not read.
Uncomment it under `[paths]`:

```toml
[paths]
secrets_file = "secrets.toml"
```

Forwarding logins go there, one section per partner, keyed by the partner's
call as it appears in `routes.toml`:

```toml
[forward.Q2XYZ]
login = "Q1ABC"        # the name ferrite logs in with at the far end
password = "..."
```

`check-config` lists every partner and how ferrite would reach it:
`telnet to host:port`, `NET/ROM to CALL-n`, or `waits to be called`. A
telnet partner without a login gets a warning, and so does a `secrets.toml`
beside the config that isn't named.

A partner has one forwarding session with ferrite at a time. If it calls
in while ferrite is calling it (the calls cross), the incoming session is
answered, but only takes the partner's mail: ferrite's own call offers
ferrite's, and owns what it has offered (`forwarding.crossed_call`).

Each forwarding round (`[forward] interval_minutes`), ferrite calls the
partners that have mail queued, within their `hours`. A partner with no
connect line waits to be called: rounds and a kick of everyone pass it
by, whatever is queued for it (`forward kick CALL` still tries it, and
its session says why it can't). A partner that has mail for this station
but never calls in would otherwise wait until mail goes its way. Give it
`poll_minutes` in `routes.toml`, and it's also called with nothing queued
once that long has gone by since its latest session began, called or
calling in, connected or not (`forwarding.polling`): a session longer
than that can be followed by a poll at the next round. The check is made
at each round, so the calls come at the first round after, and never
more often than the rounds; `check-config` says so, with a warning if
`poll_minutes` is less than `interval_minutes`. It allows a second for each minute
polled, up to a minute, for the time a round's call takes to begin: a
poll every 60 minutes with 30-minute rounds comes every hour, not every
90 minutes, and a short poll keeps its wait. A poll that has to wait for
a slot (`[forward] max_sessions`) is decided again once it has one, and
isn't made if the partner has called in meanwhile. A session with
nothing to move is recorded like any other, and ends well. A reload
takes a change at the next round; calls already waiting keep their
round's settings.

**TLS.** If you use `[tls]`, the daemon can't read `/etc/letsencrypt/live`.
Have certbot copy the files to it on each renewal, with a deploy hook in
`/etc/letsencrypt/renewal-hooks/deploy/ferrite-bbs`:

```sh
#!/bin/sh
install -D -m 0640 -o root -g ferrite "$RENEWED_LINEAGE/fullchain.pem" /etc/ferrite-bbs/tls/fullchain.pem
install -D -m 0640 -o root -g ferrite "$RENEWED_LINEAGE/privkey.pem" /etc/ferrite-bbs/tls/privkey.pem
```

Point `[tls] cert` and `key` at those files. The daemon picks up renewed
files within five minutes.

**Firewall.** Accept each listener's port only on the interface or from the
networks it's meant for, and AXIP (IP protocol 93) only from each partner's
address. These arrive on the host's input path: a station moving from a
JNOS behind a tun interface had them on the forward path before, so rules
written for JNOS don't cover ferrite. With firewalld, add the ports to the
tunnel's zone (`firewall-cmd --permanent --zone=<zone> --add-port=2300/tcp`,
then `--reload`); with plain nftables, for example:

```sh
nft add rule inet filter input iifname "wg0" ip saddr 192.0.2.1 meta l4proto 93 accept
nft add rule inet filter input iifname "wg0" ip saddr { 44.0.0.0/9, 44.128.0.0/10 } tcp dport { 2300, 25 } accept
```

Cloud hosts filter in front of that as well (an AWS security group).

## 4. Network addresses

A station often has more than one network: a 44Net address over a tunnel,
say, and a LAN or internet address. ferrite leaves the path to the host,
as every other program on it does: listeners take the addresses you name,
and outgoing connections go where the host's routing sends them, from the
address it picks. Set the networks up once in the routing, and ferrite,
mailbox gateways, and a shell's `ping` all follow it.

The examples use a WireGuard tunnel `wg0`, policy routing table 44, the
station's tunnel address `192.0.2.130`, and the networks the tunnel
carries, here AMPRNet's `44.0.0.0/9` and `44.128.0.0/10`. Any tunnel
(WireGuard, IPIP, GRE) works the same way.

- **Listeners.** Each names the exact addresses it takes
  (`listen = ["192.0.2.130:23"]`), so some services answer on one network
  and some on another. A listener's address must be on the host: if it
  isn't already on the tunnel's interface, add it, e.g.
  `ip addr add 192.0.2.130/32 dev lo`, made persistent.
- **Outgoing connections.** Send the tunnel's networks into the tunnel,
  from the station's address:
  ```sh
  # Replies from the station's address go back out the tunnel.
  ip rule add from 192.0.2.130 lookup 44
  # So does everything bound for the tunnel's networks, from any program.
  ip rule add to 44.0.0.0/9 lookup 44
  ip rule add to 44.128.0.0/10 lookup 44
  # In the tunnel, new connections come from the station's address.
  ip route add default dev wg0 src 192.0.2.130 table 44
  ```
  If the host also serves the internet from another address, and an
  internet client could have an address in the tunnel's networks, add
  `ip rule add from <that address> lookup main` at a higher priority (a
  lower number) than the `to` rules, so replies to that client leave the
  way its connection came. With wg-quick, `Table = 44` and `PostUp` lines
  in the tunnel's config can make all of these.
- **A service's own `source`.** Where the routing can't decide, for
  example two services that must reach the same network from different
  addresses, a `source` pins one service's connections to one address of
  the host: `[forward]` (or per partner in `routes.toml`), `[smtp]`,
  `[convers]`, `[aprs]`. A connection given a source either comes from it
  or fails; ferrite never tries another address. Most stations leave these
  unset. `check-config` lists each one set and warns about one the host
  doesn't have. AXIP ports always name their local address (`source` in
  each `[[axip]]`): it's the address the partner's AXIP points at.
- **Never out the internet when the tunnel is down.** When the tunnel's
  interface goes down its routes go with it, and the kernel then looks
  further: table 44 is empty, the main table's default route matches, and
  traffic for the tunnel's networks (AXIP included) would leave by the
  internet connection. A route that doesn't depend on the interface stops
  that, kept at the lowest priority so the tunnel's own route wins while
  it's up:
  ```sh
  # Table 44: a lookup ends here, never in main.
  ip route add unreachable default table 44 metric 4294967295
  ```
  Make it persistent independently of the tunnel (it has no interface, so
  it stays when the tunnel goes down), e.g. a oneshot unit ordered before
  the tunnel's. Check with the tunnel up: `ip route get 44.0.0.1` and
  `ip route get 192.0.2.1 from 192.0.2.130` name the tunnel. In a
  maintenance window, with it down, both say `unreachable`. Leave the main
  table alone on a host that also serves the internet: an unreachable
  route there would drop replies to internet clients that happen to have
  addresses in those networks.
- **An AXUDP neighbor over the internet, and peers named by DNS.** Set its
  `peer` to its `host:port` as the other sysop gives it (a LinBPQ `MAP`
  line names both), and `bind` to the address and port your MAP line gives
  them (10093 if you don't choose). A name on dynamic DNS is fine: ferrite
  asks the system's resolver again every 5 minutes, and at once when the
  link fails, and follows the address when it moves (`axip.peer_resolved`;
  `axip.peer_unresolved` while it doesn't resolve, keeping the last
  address). The firewall has to let the neighbor's UDP in from any
  address, since its address changes; ferrite drops frames from anyone not
  configured. A raw AXIP `peer` can be a host name too, with no port (raw
  IP has none), looked up the same way; its firewall rule then lets IP
  protocol 93 in from any address.
- **A LinBPQ neighbor.** Its sysop's `MAP` line says which kind:
  `MAP CALL address B` is raw AXIP (`kind = "ip"`, `peer` the address),
  and `MAP CALL address UDP port B` is AXUDP. The `B` means it sends
  NODES. Their side needs a `MAP` line for each of your calls it answers,
  one per SSID (seen with LinBPQ 6.0.26.1): the node's call, with `B`,
  and the station's call with SSID 0, which forwarding connects come
  from. If its BBS is reached through the node (connect, then `BBS`),
  give the partner `after_connect = ["BBS"]` in `routes.toml`.
- **More than one neighbor.** A neighbor whose link fails, or that's
  silent for as long as routes through it last (`obsolescence` NODES
  intervals), is taken for down (`netrom.neighbor_down`) until it's heard
  again (`netrom.neighbor_up`). Meanwhile routes through other neighbors
  come first, NODES stops advertising its routes, and circuits through it
  end when its link fails. `status` shows `DOWN` and the address in use
  beside each link. A neighbor counts only on its own port: its call heard
  on another port doesn't keep it up, add routes through it, or take a
  link for its traffic (`netrom.nodes_from_another_port`).

## 5. A test server

A test server is worth having before going live, and alongside it after:
steps 1 to 3 are the same there. Then add one line to `ferrite.toml`:

```toml
[station]
callsign = "Q1ABC"
isolated = true
```

An isolated station sends nothing out. It makes no forwarding calls, sends no
internet mail, and doesn't connect to APRS-IS, the convers hub, or the AXIP
link, so it can't be mistaken for your real station. Mailbox gateways
(`[[mailbox.gateway]]`, finger and telnet) are still listed, but say they're
off, even after a reload. You can leave
`[netrom]`, `[[axip]]`, `[aprs]` and `[convers] link` exactly as
`convert-jnos-config` wrote them. `check-config` and `status` both say
`isolated`, and `forward kick` refuses.

Everything that answers users still works: telnet, SSH, the web, SMTP in,
POP3, IMAP, NNTP, IRC and local `CONV` chat. Mail that would have gone out
waits in its queue, so you can see what *would* have been sent. Look at
`status` (queued per partner) or the web forward queue: that's a good check of
the routing rules on real traffic.

To try it with real mail, import a copy of a JNOS station (section 6):

```sh
sudo ferrite-bbs import-jnos ~/jnos --config /etc/ferrite-bbs/ferrite.toml \
    --db /var/lib/ferrite-bbs/ferrite.db
sudo chown ferrite:ferrite /var/lib/ferrite-bbs/ferrite.db*
sudo systemctl enable --now ferrite-bbs
```

**Treat it as production data.** The copy has your users' mail and their
passwords (JNOS keeps `ftpusers` in plain text; ferrite stores only the
hashes, but the copied JNOS directory still has the originals). Open the
firewall only to your own address, and delete the copied JNOS directory when
you're done with it.

Isolation doesn't stop people *calling in*. A partner with a `bbs` account
could still connect and forward, which is why the firewall matters.

Things worth trying:
- log in over telnet, SSH and the web as yourself and as an ordinary user;
- read, send, reply and kill; check areas, holds and the sysop pages;
- send by SMTP from a mail client, then read by POP3 and IMAP, including
  Sent, Drafts and Trash;
- post a bulletin and check where it filed and which partner queue it joined;
- IRC and `CONV` on the same channel;
- `install.sh` upgrades and `rollback`, with SELinux and firewalld as they
  are in production.

**Starting over.** To re-import a fresh copy at any point, or to clear the test
server before making it live:

```sh
sudo systemctl stop ferrite-bbs
sudo rm -f /var/lib/ferrite-bbs/ferrite.db /var/lib/ferrite-bbs/ferrite.db-wal \
    /var/lib/ferrite-bbs/ferrite.db-shm
sudo rm -rf /var/lib/ferrite-bbs/backups/*   # beside the database, if data_dir is elsewhere
```

Then copy the JNOS files again and import, as above. Keep
`/var/lib/ferrite-bbs/ssh_host_ed25519_key` if you want SSH clients to keep
trusting the server; delete it for a new one. To make a test server live,
take `isolated = true` out of `ferrite.toml`.

## 6. Importing from JNOS

The importer brings a JNOS station's areas, BID history, users (with their
passwords, hashed), and White Pages into a new database. Everything short of
`--db` is a dry run, which can be repeated as often as you like.

```sh
# Import into a scratch database and print the report (a dry run):
ferrite-bbs import-jnos ~/jnos --config /etc/ferrite-bbs/ferrite.toml
# Keep a copy, and replay every message through the new rules:
ferrite-bbs import-jnos ~/jnos --config /etc/ferrite-bbs/ferrite.toml --db /tmp/rehearsal.db
ferrite-bbs route simulate --config /etc/ferrite-bbs/ferrite.toml --corpus /tmp/rehearsal.db
```

The import checks every area file byte for byte. Any bytes it couldn't place in
a message fail the check. With `--db`, the database appears only if the check
passed, and never over an existing file. After a failure nothing is left
behind, so fix the cause and run it again. A byte check can't tell where one
message ends and the next begins, so also read the warnings. A line that looks
like a message separator but has no header after it is reported with its file
offset. Compare the per-area counts with what JNOS shows. The replay opens the
database read-only and fails if it's missing or has nothing to compare. It
says how many messages it replayed, how many were left out and why, and for
how many it compared forwarding queues too (only mail ferrite itself queued
has any). It shows any message the new rules would file somewhere other than
where JNOS put it. Fix
the rules and replay again until there are no differences you can't explain.
Keep the original JNOS spool until well after the station has moved.

Import from a copy that includes `spool/mqueue`. JNOS gives mail entered at
the station a BID only when it forwards it, numbered from its message counter
(`mqueue/sequence.seq`), and records that BID nowhere the import can read.
Ferrite numbers its own BIDs the same way, so the import starts ferrite's
numbering after JNOS's counter (the report's `own BIDs` line). Without the
counter, ferrite starts at 1, repeats BIDs a partner still remembers, and
the partner declines that mail as a duplicate. The same goes the other way:
before JNOS runs again after a rollback, write ferrite's counter into JNOS's
`mqueue/sequence.seq` if it's higher, so JNOS doesn't repeat ferrite's BIDs.
Read it from a stopped copy of the database:
`sqlite3 -readonly copy.db "SELECT value FROM counters WHERE name = 'bid'"`.

Before the cutover, `outstanding-jnos` reports what JNOS still owes. It only
reads, and creates no deliveries anywhere. Run it three times, each to a new
file: before the first drain attempt (JNOS can lose a recipient during it,
below), after the drain just before the stop, and on the stopped snapshot:

```sh
ferrite-bbs outstanding-jnos ~/jnos --config /etc/ferrite-bbs/ferrite.toml --save pre-drain.json
ferrite-bbs outstanding-jnos ~/jnos --config /etc/ferrite-bbs/ferrite.toml \
    --compare pre-drain.json --save pre-stop.json
ferrite-bbs outstanding-jnos ~/jnos-final --config /etc/ferrite-bbs/ferrite.toml \
    --cutoff 2026-12-23T18:00:00Z --compare pre-stop.json --save final.json
```

It lists three things apart:
- each recipient still in JNOS's SMTP queue (`spool/mqueue`), with broken
  jobs (a work file without its message, or the reverse);
- each message that JNOS's `forward.bbs` sends a partner and that has no
  `X-Forwarded-To` mark for it, as outstanding, held, a loop, or already in
  its path. A missing mark is a reason to look, not proof it wasn't sent;
- candidates: what ferrite's routes would send that JNOS's wouldn't. These
  aren't obligations: a partner added since matches the whole archive.

Messages are identified as `import-jnos` identifies them: the same BIDs,
cross-posts, and conflicts. `--compare` matches each finding on everything
that identifies it (an SMTP recipient by job, host, envelope sender,
recipient, and the message's digest), counts duplicates, and warns when the
inputs changed but no finding did.

It exits 2 when its coverage is incomplete:
- a missing queue directory (an empty one is fine);
- a source both at the top level and under `spool/` (which one JNOS uses
  isn't known: run it on a copy with only that one; `import-jnos` refuses
  the same);
- a file it can't read or doesn't recognize, in the queue or among the
  area files (a lock file means JNOS was running; a subdirectory of areas
  isn't read);
- with `--cutoff`, any input or source directory modified after it (a job
  removed changes its directory), or whose time can't be read.

The routes it checks candidates against are the config's, or `--routes`.
A config that's there must load, and without a config or `--routes` it
stops; `--no-routes` is the deliberate way to check only what JNOS owes,
and the report says candidates weren't checked.

Even a complete report doesn't certify delivery. JNOS deletes an SMTP job
once any recipient is accepted, so a recipient deferred in that same
session is left in neither the queue nor JNOS's log: only a copy taken
before the drain still has it. The report and the saved files hold
addresses and Message-IDs: keep them access-restricted. `--save` never
replaces a file; on Unix it's readable only by its owner, and on Windows
it takes its directory's permissions.

## 7. Upgrades

```sh
git pull && cargo build --release --locked
sudo packaging/install.sh
```

The script checks the new binary against your config before changing
anything, and asks it where the database is (`check-config --database`). It
then stops the service; if the service won't stop, the script stops there,
having changed nothing. Until the check passes, an upgrade changes no file
at all: not the binary, the config, or the systemd unit. (The example config
is installed only the first time.) Next it backs up the database to
`backups/` beside it, keeping the last five. Each backup has a manifest
naming the database and the two binaries, and checksums. The script keeps
the old binary as `/usr/bin/ferrite-bbs.previous` and, if the unit changed,
the old unit as `ferrite-bbs.service.previous`. It installs the new ones and
starts the service again. It then waits up to 30 seconds for `ferrite-bbs
ready`: every configured listener up, and none failed. If the new binary
doesn't start, or starts but never becomes ready, the old binary, the old
unit, and this upgrade's own backup are put back automatically. `ferrite-bbs ready` and `status` (`ready yes`) say
the same at any time, as does the web's `/health` (`"ready": true`). `/health`
needs no login, so it names each listener and its state but not its
address, and not the version; `status` has both.

`status` and `ready` talk to whatever daemon is running, which may be
another version (a build in `target/release`, or a binary replaced but not
yet restarted). Fields one side doesn't know are skipped, and a listener
state it doesn't know shows as `unknown` and never counts as listening. An
answer it can't read at all is said as such ("is it a different version?"),
not as no answer. When rehearsing an upgrade, also run the old CLI against
the new service: `/usr/bin/ferrite-bbs.previous status`.

To go back later:

```sh
sudo packaging/install.sh rollback              # the previous binary
sudo packaging/install.sh rollback --database   # ...and the backup from that upgrade
```

The database only migrates forward. A binary older than the database refuses
to start, and the log says it's too new. That's when `--database` is
needed. It restores only the backup taken when the current binary replaced
the previous one, and refuses if there is none. You can run it straight
after a plain `rollback` that didn't start. The plain one records the pair
it undid (`/usr/bin/ferrite-bbs.rollback`), so the second command still
finds that upgrade's backup, and only that one. A rollback also puts back
the unit the upgrade replaced. The backup is copied and
checked before the service is stopped or anything else is changed. The
database it replaces goes to `backups/replaced-*`, so mail that arrived
after the backup isn't lost, but it isn't in the restored database either.
Roll back soon or not at all.

The database itself also guards an upgrade, whatever command opens it (the
daemon, `user`, `forward requeue`). Before it changes anything, it checks
that the file is a ferrite-bbs database whose tables match its version.
Anything else, such as another program's database or a file named by
mistake, is refused untouched, with the path and the reason. An older
station is first copied beside itself as `ferrite.db.before-vN` (N being the
new version), and all of its schema steps commit together or not at all: a
failed upgrade leaves the file at its old version. The copies aren't
removed for you; delete them once the upgrade has proved itself.

**One station per database.** The daemon locks `ferrite.db.lock`, beside
the database, before it opens it, and holds the lock until the database
is closed, its last write done (even past a stop that ran out of time);
a second daemon on the same database is refused at once, before it reads
or changes anything. Whoever holds the lock owns what's in flight: a
forwarding offer, or an email attempt. A start (the lock now its own) puts
back the BBS offers the last run left in flight, and marks its email
attempts uncertain (`smtp.attempts_uncertain`) for `forward unresolved`.
`forward requeue` never takes a delivery a running station has in flight;
with no station running, it takes the lock and does the same recovery
first. An older binary doesn't take the lock: stop it before starting a
newer one. The database is found by its real path first, so a symlink to
it (or to its directory) finds the same lock; a second hard link to the
file doesn't, so give the station one name for its database.

`packaging/test-install.sh` rehearses all of this (a failed stop, a failed
backup, a failed start, a damaged or missing backup, a restore that can't be
copied) against a scratch directory, without root. CI runs it.

## 8. Changing the configuration

Most edits don't need a restart:

```sh
sudo systemctl reload ferrite-bbs      # or: ferrite-bbs reload
```

The files are checked first; if anything is wrong, the running configuration
stays and the error says where (file, line, column). Taking effect at once:
`routes.toml`, the forwarding logins in the secrets file, `[forward]`,
`[expire]`, `[mailbox]`, `[access]`, and every listener's `permit` list.
Anything else (listeners and ports, `[[axip]]`, `[netrom]`, `[convers]`,
`[aprs]`, `[tls]`, paths, logging) is reported as needing a restart, and
`status` keeps saying so until there is one.

## 9. Backups

Apart from the upgrade backups, copy the database regularly. The daemon can
keep running while you do:

```sh
sudo dnf install sqlite        # once
sudo -u ferrite sqlite3 /var/lib/ferrite-bbs/ferrite.db \
    ".backup /var/lib/ferrite-bbs/backups/daily.db"
```

Keep copies off the host, along with `/etc/ferrite-bbs/`. The secrets file is
in there, so store it accordingly.

**Disk use.** Expiry and kills hide messages, but they stay in the database
(and in every backup) until purged, so the file grows with everything that
ever arrived, not with what's visible. `ferrite-bbs storage` shows both,
visible against retained, with bytes. To reclaim the space:

```sh
sudo -u ferrite ferrite-bbs storage --purge-older-than 90           # says what would go
sudo -u ferrite ferrite-bbs storage --purge-older-than 90 --apply   # keeps a copy, then purges
```

A purge takes only messages killed everywhere more than that long ago that
nothing needs. A message still filed anywhere or held is kept. So is one in
its sender's Sent view, and one with a delivery waiting, in flight, or
unconfirmed. BIDs are remembered, so a purged bulletin offered again is
still refused, and message numbers never go back. `[expire]
purge_after_days` does the same every day; it's off (0) unless you set it.
The file then stops growing, except for BID history (about 70 bytes a
bulletin), and reuses the freed space. To shrink the file itself, stop the
daemon and run `sqlite3 ferrite.db VACUUM`.

## 10. Unattended operation

Before leaving a station to run on its own, check on the host itself that
`ferrite-bbs ready` reports every listener up, and that the service comes
back by itself after a restart and a reboot.

### Monitoring

`ferrite-bbs check MODE` is a Nagios plugin: it asks the running daemon
for its status and prints one line (with performance data), exiting 0 OK,
1 WARNING, 2 CRITICAL, or 3 UNKNOWN. A daemon that doesn't answer is
CRITICAL; one this user may not ask is UNKNOWN (the check is set up wrong).

| Mode | Watches | Warning, critical (default) |
|---|---|---|
| `ready` | every listener up, the store and every background worker running | critical when not |
| `partners` | mail waiting for each partner, and internet mail (the SMTP queue), by how long the oldest has waited | 120, 360 minutes |
| `held` | mail held for the sysop to decide (by a rule, or for a reason ferrite doesn't know), by how long the earliest has waited; holds for age, loops, and the sysop's own are counted, not alarmed | 1440, 4320 minutes |
| `links` | each AXIP link's neighbor, by how long since anything was heard from it | 60, 180 minutes |
| `convers` | the convers host link, by how long it has been down | 15, 60 minutes |
| `aprs` | the APRS-IS connection, by how long it has been down | 15, 60 minutes |
| `events` | errors logged in the last `--window` minutes (30); critical for those that lose track of a delivery (`check::CRITICAL_EVENTS`) | an error, a critical one |
| `store` | the store worker: one job running long (milliseconds), or its queue half or nine-tenths full | 5000, 30000 ms |
| `restart` | a configuration change that waits for a restart | warning when there is one |

`--warn` and `--crit` change a mode's thresholds. ferrite calls a partner
only when mail is waiting for it (or every `poll_minutes`, where a partner
has it), so a last session hours ago is normal; `partners` watches the
waiting mail instead. Queue counts and held mail are
read each forwarding round (`[forward] interval_minutes`), so they can be
that far behind. An idle AXIP link shows
`disconnected` in `status`, so `links` goes by when the neighbor was last
heard (NODES broadcasts at least). Each partner's last session, called
or answered, and how many have failed in a row (said when it's more than
one) come from the forwarding session history in the database: every
session either way, with what it did as far as it got and how it ended,
kept 400 days (one cut off by a stop is marked interrupted at the next
start). Sessions count in the order they ended: a partner that calls in
while being called is answered as the call goes on, and whichever of the
two ends last is its last session. `status` shows the same things: when
each link's neighbor was last heard, how long the oldest mail has waited,
the convers link and APRS-IS, and the errors logged since the start. The
check and the daemon should be the same build.

The web's sysop pages show it at a glance: `/sysop` has the health (ready,
listeners, the store worker, a pending restart), today's numbers, what
waits and what's held, traffic over 24 hours to a year (per hour, day, or
week, UTC), and over the same range what waited for each partner, what
was held, and who was connected, each the most at once in the hour, day,
or week, and the warnings and errors logged in each (from the samples
below, so a longer range starts at the first one), each partner's state
and latest sessions with a Call now button, the warnings and errors
since the start, the radio links, and the places for connections in
use. The warnings and errors are counted in the five minutes each was
logged in, and written with the samples; a time with no count (the
daemon wasn't running, or crashed before writing what it had) says "no
sample" in the chart's table and tooltip, never zero. A crash loses what
wasn't written yet: everything since the last write that worked, which
is up to 5 minutes' worth unless writes were failing. A stop writes
what's left, once (if that write fails, it isn't tried again), and
anything shutting down logs after it isn't counted. `/sysop/partners/CALL` is one partner's history,
with what waited for it over time, `/sysop/sessions` every forwarding
session, called or answered, with what it did and why one failed.
`/sysop/node` is the
node: each AXIP port's link, neighbor, and frames and bytes in and out,
and over the last day, week, or month the traffic on each port, how much
of the time each link was up, and the NET/ROM nodes known, from numbers
the daemon samples every 5 minutes and keeps 35 days (a time with no
sample, such as while the daemon was stopped, is a gap and says "no
sample", never a link down); then the node table and who's been heard.
Each chart drawn from these samples says how often they're taken.
`/sysop/logs` has the latest log lines, by level, component, and text:
the last 5,000 since the daemon started, and the last 1,000 warnings and
errors apart, as `[log]` filters them; the journal keeps the rest.

The overview, the node page, and the newest page of the logs say above
their live parts when those are as of, by the server's clock ("Updated
17:57:12Z"), and what isn't live. With scripts on, the live parts
refresh every 30 seconds, and that time with them: on the overview, all
but the charts (health, today's numbers, partners, warnings and errors,
radio links, and places for connections); on the node page, the ports
(reload it for the charts, the node table, and who's been heard); the
newest log lines. A refresh that fails or takes over 25 seconds leaves
them, and that time, as they were, with a notice above them until one
works. Signed out in the meantime, the page is loaded again, which goes
to the login.

`/station` is the station page: traffic, the partners and how they're
doing, and the node's neighbors. Logged-in users see it; with `[web]
public_station = true` (a reload applies it) so does anyone `permit` lets
in, without logging in, and the login page links to it. That public view
shows traffic counted by the day, each partner's call, its state now (in
session, OK, or how many failed in a row) and the day it was last in
contact, and each radio neighbor's call, its link now, and the day it was
last heard. Never logins, subjects, addresses, connect lines, error
text, or the version, and no time finer than a day. It's drawn at most
once a minute however often it's asked for, and visitors who come while
it's being drawn share that drawing.

The checks ask the daemon over the admin socket, which only its group may
use, and that group also reads the database and the config. So NRPE runs
them as the `ferrite` user through one sudo rule rather than joining the
group. From `packaging/nagios/`:

```sh
install -m 0440 sudoers /etc/sudoers.d/ferrite-bbs-nrpe
visudo -cf /etc/sudoers.d/ferrite-bbs-nrpe
install -m 0644 ferrite-bbs.cfg /etc/nrpe.d/ferrite-bbs.cfg
setsebool -P nagios_run_sudo 1   # Fedora: NRPE runs confined
systemctl restart nrpe
```

Test from the Nagios host with `check_nrpe -H <host> -c ferrite_ready`. A
check that prints nothing usually means SELinux refused it:
`ausearch -m avc -ts recent`. Open NRPE's port (5666) only to the Nagios
host, and list it in `allowed_hosts`. Watch the rest the usual way:
`check_disk` on the data directory, the clock (`check_ntp_time`; one-time
codes need it), WireGuard's last handshake, and the listeners from outside
(`check_tcp`, `check_http -u /health`).

## 11. The log

The daemon logs to standard error: under systemd, the journal
(`journalctl -u ferrite-bbs`). `[log]` sets the level and the format, text
or JSON.

Every line is a message that says what happened, `component: what
happened` (`forwarding: confirmed`, `login: failed`), and named fields,
the first of them `event`, a stable name for the same thing
(`forwarding.confirmed`, `login.failed`) for tools to key on. Then `peer` for a
connection's far end, `user` for the account acting, `message_id` and `bid`
for a message, `reason` and `error` for why, `outcome` (`ok` or `failed`)
and `duration_ms` where something ends, other times in `_secs`. The same
name always means the same thing, in every service; `docs/logging.md` lists
them all, and `docs/log-events.txt` every event; an event that's renamed or
removed stays in that list marked `retired`, so check it when you upgrade if
something watches for one. A list (the areas a message was filed in, say) is
one comma-separated string. To follow a field in JSON: `journalctl -u ferrite-bbs -o cat | jq
'select(.fields.bid == "1V4_Q1ABC")'`, or to count failed logins: `jq
'select(.fields.event == "login.failed")'`.

**A message's history.** Every message has one line when it's stored
(`message: stored`, or `message: held` with the reason), whichever way it
came in: the BBS, SMTP, NNTP, the web, or forwarding. The line has its
BID and `message_id`, where it was filed, and the queues it's waiting in. From there,
each forwarding partner's session logs, per message:

| Line | Meaning |
|---|---|
| `forwarding: offered` | The proposal, exactly as sent |
| `forwarding: answered` | The partner's answer: accepted, declined (it has it or won't take it), rejected, or deferred |
| `forwarding: declined` | A warning, for personal mail and NTS traffic only: the partner said no (B1 `-`, MBL `NO`), which means it has the message or won't take it (too large, say) without saying which. The delivery is recorded as `declined`, not sent, and isn't offered again; the web forward queue lists these, and `ferrite-bbs forward requeue N --queue PARTNER` offers one again. A declined bulletin is only counted, in the session's `declined_by_partner` |
| `forwarding: transmitted` | The message went out |
| `forwarding: confirmed` | The partner has it: the queue records it as sent |
| `forwarding: unconfirmed` | The session ended first (an error, an abort, or its time limit): the message stays queued, to be offered again |
| `forwarding: delivered, but not recorded as sent` | The partner has it, but the database didn't take the change: it stays queued, and the partner declines it as a duplicate next time |
| `forwarding: delivered, but held or removed meanwhile` | The partner has it, but a sysop held it (or it was removed) while it was going: it stays held, and if released the partner declines it as a duplicate |

The outcome is logged when the queue's change commits, so a session cut
off by its time limit while that change waits still gets its line.

So `journalctl -u ferrite-bbs | grep 1V4_Q1ABC` follows one message from
submission to the partner's confirmation. Internet mail logs `smtp: sent`,
`not sent` (with the next retry), or `rejected`, per recipient, by the
stored line's `message_id`.

**Connections and sessions.** Every connection's lines, in every service
(and each NET/ROM circuit's or direct AX.25 session, and each web request),
carry a
`conn{conn=N service=... peer=...}` prefix, so one connection's lines can
be picked out: `grep 'conn{conn=42 '`. Each ends with `daemon: connection
closed`, its `outcome` (`ok`, or `failed` with the `error`), and
`duration_ms`. The BBS's own sessions also log why they ended (`session
ended`, with a `reason`: bye, idle timeout, ...).

A forwarding session's lines, its summary at the end included, also carry
a `forward{session=N partner=... direction=call|answer}` prefix. A call
out logs which `connect` line it used (`attempt` of `connects`) and its
`local` and `peer` addresses. `forwarding: session ended` gives its
`outcome`, counts what was sent and received, and its `duration_ms`.

**Failed logins.** Every service logs `login: failed` at warn, with the
`service`, the `peer`, the `login` tried, and the `reason` (no such account,
account disabled, no password, wrong password). Repeats from one address within ten minutes are
counted and logged together. A store that can't be read is logged as an
error, not as failed logins.

**Changes.** Kills, holds, releases (with the message's old and new number),
moves, copies, role and password changes, and SSH keys are logged with the
account that made them, from the BBS, the web, IMAP, and POP3. `ferrite-bbs
user ...` and `forward requeue` change the database directly; they ask the
running daemon to log what they changed and who ran them, and say so if the
daemon isn't running. With `--db` naming some other file (a copy, or a
rehearsal), nothing is logged: it isn't the daemon's database.

Passwords, message bodies, and subjects are never logged.
