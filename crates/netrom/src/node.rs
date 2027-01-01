//! A NET/ROM node as a sans-IO state machine: the node table (from NODES
//! broadcasts) and L4 circuits that end here. Routing other stations' circuits
//! through this node is out of scope until Phase III; packets for other nodes
//! are dropped.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use ferrite_ax25::Address;

use crate::wire::{self, CHOKE, NAK, Nodes, NodesEntry, Opcode, Packet};

#[derive(Debug, Clone)]
pub struct Params {
    /// Initial time-to-live on packets we originate.
    pub ttl: u8,
    /// L4 window we offer and accept at most.
    pub window: u8,
    /// Quality given to neighbors on this port (JNOS `netrom interface ... quality`).
    pub port_quality: u8,
    /// Routes below this quality are ignored (JNOS `netrom minquality`).
    pub min_quality: u8,
    /// Broadcasts a route survives without being heard again.
    pub obsolescence: u8,
    /// L4 retransmission timeout.
    pub timeout: Duration,
    pub retries: u32,
    /// Largest L4 payload.
    pub max_info: usize,
    /// Routes whose obsolescence count is below this aren't advertised.
    pub min_obsolescence_broadcast: u8,
    /// Whose NODES broadcasts are used (JNOS `netrom nodefilter`).
    pub node_filter: NodeFilter,
    /// G8BPQ's extension to Connect Requests and Acks (JNOS `netrom g8bpq`):
    /// ours carry our round-trip time, and a request that carries one is
    /// answered with our TTL in the Ack.
    pub g8bpq: bool,
    /// Passes on packets for other nodes along the node table (NET/ROM
    /// transit), so circuits between them can run through this node.
    pub transit: bool,
}

/// Which neighbors' NODES broadcasts are used: everyone's, only these, or
/// all but these (JNOS `netrom nodefilter mode none|accept|reject`, with
/// `netrom nodefilter add`). A neighbor whose broadcasts aren't used is
/// still a destination itself; only what it says about other nodes is
/// ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NodeFilter {
    #[default]
    None,
    Accept(Vec<Address>),
    Reject(Vec<Address>),
}

impl NodeFilter {
    /// Whether `neighbor`'s broadcasts are used.
    pub fn allows(&self, neighbor: &Address) -> bool {
        match self {
            NodeFilter::None => true,
            NodeFilter::Accept(n) => n.contains(neighbor),
            NodeFilter::Reject(n) => !n.contains(neighbor),
        }
    }
}

impl Default for Params {
    fn default() -> Self {
        Self {
            ttl: 16,
            window: 4,
            port_quality: 203,
            min_quality: 160,
            obsolescence: 6,
            timeout: Duration::from_secs(30),
            retries: 5,
            max_info: 236,
            min_obsolescence_broadcast: 0,
            node_filter: NodeFilter::None,
            g8bpq: false,
            transit: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub neighbor: Address,
    pub quality: u8,
    pub obsolescence: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Destination {
    pub alias: String,
    /// Best first; at most three.
    pub routes: Vec<Route>,
}

/// The four circuit/sequence bytes of the transport header.
#[derive(Debug, Clone, Copy)]
struct Hdr(u8, u8, u8, u8);

/// A circuit handle: our circuit index.
pub type Circuit = u8;

/// What the node wants done, or reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// Send a NET/ROM packet to a neighbor (in an AX.25 frame, PID CF).
    Send {
        neighbor: Address,
        packet: Vec<u8>,
    },
    /// A remote user connected to us.
    Incoming {
        circuit: Circuit,
        user: Address,
        node: Address,
    },
    /// Our connect request was accepted.
    Connected {
        circuit: Circuit,
    },
    Data {
        circuit: Circuit,
        data: Vec<u8>,
    },
    Closed {
        circuit: Circuit,
        reason: &'static str,
    },
    /// A Connect Ack with a call's numbers (live, or given up lately) from
    /// another call than the one called: ignored, said for the log.
    StrayAck {
        circuit: Circuit,
        from: Address,
        called: Address,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CState {
    Connecting,
    Connected,
    /// Closed by us: sending what's queued, then disconnecting (F20).
    Closing,
    Disconnecting,
}

#[derive(Debug)]
struct Circ {
    id: u8,
    their_index: u8,
    their_id: u8,
    remote: Address,
    neighbor: Address,
    user: Address,
    state: CState,
    window: u8,
    vs: u8,
    vr: u8,
    va: u8,
    unacked: VecDeque<(u8, Vec<u8>)>,
    pending: VecDeque<Vec<u8>>,
    deadline: Option<Instant>,
    retries: u32,
    peer_choked: bool,
    /// Info frames the peer has acknowledged, all told: it only rises
    /// ([`Node::acked_frames`]).
    acked: u64,
}

/// A circuit the peer disconnected lately: kept a while so a repeated
/// disconnect request, after our acknowledgement was lost, is answered with
/// the peer's own circuit numbers, not ours (F69).
#[derive(Debug)]
struct Gone {
    remote: Address,
    index: u8,
    id: u8,
    their_index: u8,
    their_id: u8,
    neighbor: Address,
    until: Instant,
}

/// A call given up before its answer came (cancelled, out of retries, or
/// out of routes): kept a while so a late Connect Ack from its far end is
/// answered with a disconnect, rather than leaving the far end a circuit
/// nobody here will use.
#[derive(Debug)]
struct Cancelled {
    index: u8,
    id: u8,
    /// The node called: only an answer from it is this call's.
    remote: Address,
    until: Instant,
}

/// Whether a Connect Ack from `origin` answers a call to `remote`, whether
/// it accepts or refuses: only from the call asked for, SSID and all,
/// whichever neighbor it came through. Every peer seen answers so (JNOS
/// 2.0, and LinBPQ 6.0.26.1 for a BBS it hosts, which sends from the
/// node's call only after the ack: [`Node::claim`] takes that up on the
/// open circuit). A peer found to answer from another call would get an
/// explicit exception, not a looser rule.
fn answers_for(origin: &Address, remote: &Address) -> bool {
    origin == remote
}

#[derive(Debug)]
pub struct Node {
    pub call: Address,
    pub alias: String,
    params: Params,
    table: BTreeMap<Address, Destination>,
    circuits: HashMap<u8, Circ>,
    /// Where the search for a free circuit index starts: just past the last
    /// one given, so an index isn't reused as soon as its circuit closes.
    next_index: u8,
    next_id: u8,
    gone: Vec<Gone>,
    cancelled: Vec<Cancelled>,
    /// Stopping: a new circuit is refused, before anything is allocated
    /// or acknowledged; open circuits go on (`stop_accepting`).
    refusing: bool,
    /// Neighbors taken for down ([`Node::set_down`]): a route through one
    /// is used only when no other neighbor has a route, and isn't
    /// advertised.
    down: HashSet<Address>,
}

impl Node {
    pub fn new(call: Address, alias: &str, params: Params) -> Self {
        Self {
            call,
            alias: alias.to_ascii_uppercase(),
            params,
            table: BTreeMap::new(),
            circuits: HashMap::new(),
            next_index: 0,
            next_id: 1,
            gone: Vec::new(),
            cancelled: Vec::new(),
            refusing: false,
            down: HashSet::new(),
        }
    }

    /// Takes `neighbor` for down, or up again. Its routes stay in the
    /// table and age as before; while it's down they're the last choice,
    /// and NODES leaves them out, so neighbors aren't sent this way to a
    /// node that can't be reached. Returns whether that changed anything.
    pub fn set_down(&mut self, neighbor: &Address, down: bool) -> bool {
        if down { self.down.insert(neighbor.clone()) } else { self.down.remove(neighbor) }
    }

    /// Whether `neighbor` is taken for down.
    pub fn is_down(&self, neighbor: &Address) -> bool {
        self.down.contains(neighbor)
    }

    /// The route to use for `d`: the best through a neighbor that isn't
    /// down, or with none, the best there is (a station with one neighbor
    /// keeps trying it).
    fn best<'a>(&self, d: &'a Destination) -> Option<&'a Route> {
        d.routes.iter().find(|r| !self.down.contains(&r.neighbor)).or(d.routes.first())
    }

    /// The link to `neighbor` failed: no answer, or out of retries. It's
    /// taken for down. Every circuit through it, open or closing, ends now,
    /// so its session hears at once rather than when it next writes: the
    /// established neighbor isn't swapped for another (the far end knows
    /// the circuit by its path); a disconnect goes its way in case the far
    /// end is there after all. A call not yet answered is sent again by
    /// the best other route, as a retry would (same numbers and budget).
    pub fn neighbor_lost(&mut self, neighbor: &Address, now: Instant) -> Vec<Out> {
        self.down.insert(neighbor.clone());
        let mut out = Vec::new();
        let through: Vec<u8> = self
            .circuits
            .iter()
            .filter(|(_, c)| c.neighbor == *neighbor)
            .map(|(i, _)| *i)
            .collect();
        for index in through {
            let Some(c) = self.circuits.get(&index) else { continue };
            if c.state == CState::Connecting {
                let Some(best) = self.table.get(&c.remote).and_then(|d| self.best(d)) else {
                    continue;
                };
                if best.neighbor == *neighbor {
                    continue;
                }
                let via = best.neighbor.clone();
                let timeout = self.params.timeout;
                let c = self.circuits.get_mut(&index).expect("just seen");
                c.neighbor = via.clone();
                c.deadline = Some(now + timeout);
                let (remote, id, user) = (c.remote.clone(), c.id, c.user.clone());
                let payload = self.connect_request(&user);
                let packet =
                    self.packet(&remote, Hdr(index, id, 0, 0), Opcode::ConnectRequest, 0, payload);
                out.push(Out::Send { neighbor: via, packet });
                continue;
            }
            let (remote, ti, tid) = (c.remote.clone(), c.their_index, c.their_id);
            let packet =
                self.packet(&remote, Hdr(ti, tid, 0, 0), Opcode::DisconnectRequest, 0, vec![]);
            out.push(Out::Send { neighbor: neighbor.clone(), packet });
            out.push(self.retire(index, "link to the neighbor failed", now));
        }
        out
    }

    /// Where circuit numbers start: the index (0 to 255) and the ID (1 to
    /// 255; 0 is taken as 1). A node started again should start somewhere
    /// else: a peer may still hold a circuit from the last run, and takes a
    /// connect request with that circuit's index and ID as a repeat of it,
    /// answering for the old session (LinBPQ 6.0.26.1 does, seen
    /// 2026-12-25). Both count on from there, so a random start for both
    /// makes a repeat about 1 in 65,000, where the ID alone made it 1 in
    /// 255. The daemon picks a random start; a new node starts at (0, 1).
    pub fn start_circuits_at(&mut self, index: u8, id: u8) {
        self.next_index = index;
        self.next_id = id.max(1);
    }

    pub fn table(&self) -> &BTreeMap<Address, Destination> {
        &self.table
    }

    /// The quality of a neighbor heard directly, which routes learned from
    /// it are figured from.
    pub fn port_quality(&self) -> u8 {
        self.params.port_quality
    }

    /// Adds a neighbor as a destination with the port quality, so circuits to it
    /// work before its first broadcast arrives.
    pub fn add_neighbor(&mut self, neighbor: &Address, alias: &str) {
        let q = self.params.port_quality;
        let obs = self.params.obsolescence;
        self.update(neighbor.clone(), alias, neighbor.clone(), q, obs);
    }

    fn update(
        &mut self,
        dest: Address,
        alias: &str,
        neighbor: Address,
        quality: u8,
        obsolescence: u8,
    ) {
        let d = self.table.entry(dest).or_default();
        if !alias.is_empty() {
            d.alias = alias.to_string();
        }
        match d.routes.iter_mut().find(|r| r.neighbor == neighbor) {
            Some(r) => {
                r.quality = quality;
                r.obsolescence = obsolescence;
            }
            None => d.routes.push(Route { neighbor, quality, obsolescence }),
        }
        d.routes.sort_by_key(|r| std::cmp::Reverse(r.quality));
        d.routes.truncate(3);
    }

    /// Learns routes from a neighbor's NODES broadcast.
    pub fn receive_nodes(&mut self, neighbor: &Address, nodes: &Nodes) {
        let (pq, minq, obs) = (
            u32::from(self.params.port_quality),
            self.params.min_quality,
            self.params.obsolescence,
        );
        self.update(neighbor.clone(), &nodes.alias, neighbor.clone(), pq as u8, obs);
        if !self.params.node_filter.allows(neighbor) {
            return;
        }
        for e in &nodes.entries {
            // Not ourselves, and not routes the neighbor learned through us.
            if e.dest == self.call || e.neighbor == self.call || e.dest == *neighbor {
                continue;
            }
            let q = ((u32::from(e.quality) * pq + 128) / 256) as u8;
            if q < minq {
                // Advertised, but too poor to use: this neighbor's route to
                // it goes now, rather than staying best until it ages out
                // (F71). A destination the broadcast leaves out keeps its
                // route until then.
                if let Some(d) = self.table.get_mut(&e.dest) {
                    d.routes.retain(|r| r.neighbor != *neighbor);
                }
                continue;
            }
            self.update(e.dest.clone(), &e.alias, neighbor.clone(), q, obs);
        }
        self.table.retain(|_, d| !d.routes.is_empty());
    }

    /// Ages every route by one broadcast interval, dropping those not heard.
    pub fn obsolesce(&mut self) {
        for d in self.table.values_mut() {
            for r in &mut d.routes {
                r.obsolescence = r.obsolescence.saturating_sub(1);
            }
            d.routes.retain(|r| r.obsolescence > 0);
        }
        self.table.retain(|_, d| !d.routes.is_empty());
    }

    /// The table as it would be saved across a restart: each destination,
    /// its alias, and each of its routes.
    pub fn saved_routes(&self) -> Vec<(Address, String, Route)> {
        self.table
            .iter()
            .flat_map(|(dest, d)| {
                d.routes.iter().map(|r| (dest.clone(), d.alias.clone(), r.clone()))
            })
            .collect()
    }

    /// Puts routes saved before a restart back, each `missed` broadcasts
    /// older: the scheduled broadcasts the node was down for, each of which
    /// would have aged it once. A route whose count runs out is gone, as it
    /// would have been had the node stayed up and heard nothing, so a long
    /// outage can't bring back a route that's no longer there. A route the
    /// node already has (learned since) is kept as it is.
    ///
    /// Today's policy applies, as to a broadcast heard now: a route learned
    /// from a neighbor the node filter now refuses, or below the minimum
    /// quality, isn't put back. A neighbor itself comes back at today's port
    /// quality. (A route learned at another port quality is the caller's to
    /// leave out: its saved quality was figured from that one.)
    pub fn restore(&mut self, saved: &[(Address, String, Route)], missed: u8) {
        for (dest, alias, r) in saved {
            let obsolescence = r.obsolescence.saturating_sub(missed);
            if obsolescence == 0 || *dest == self.call || r.neighbor == self.call {
                continue;
            }
            let itself = *dest == r.neighbor;
            let allowed =
                self.params.node_filter.allows(&r.neighbor) && r.quality >= self.params.min_quality;
            if !itself && !allowed {
                continue;
            }
            let quality = if itself { self.params.port_quality } else { r.quality };
            let known = self
                .table
                .get(dest)
                .is_some_and(|d| d.routes.iter().any(|k| k.neighbor == r.neighbor));
            if !known {
                self.update(dest.clone(), alias, r.neighbor.clone(), quality, obsolescence);
            }
        }
    }

    /// Our NODES broadcast(s): every destination's best route, at most 11
    /// entries per frame. Without transit, only this node itself (the
    /// alias, no entries): a route through it would be one it drops.
    pub fn nodes_broadcast(&self) -> Vec<Vec<u8>> {
        let entries: Vec<NodesEntry> = self
            .table
            .iter()
            .filter(|_| self.params.transit)
            .filter_map(|(dest, d)| {
                // Only through a neighbor that isn't down.
                let best = d.routes.iter().find(|r| !self.down.contains(&r.neighbor))?;
                if best.obsolescence < self.params.min_obsolescence_broadcast {
                    return None;
                }
                Some(NodesEntry {
                    dest: dest.clone(),
                    alias: d.alias.clone(),
                    neighbor: best.neighbor.clone(),
                    quality: best.quality,
                })
            })
            .collect();
        if entries.is_empty() {
            return vec![Nodes { alias: self.alias.clone(), entries: vec![] }.encode()];
        }
        entries
            .chunks(11)
            .map(|c| Nodes { alias: self.alias.clone(), entries: c.to_vec() }.encode())
            .collect()
    }

    /// The neighbor to reach `dest` through: the best route through a
    /// neighbor that isn't down, or failing that the best there is.
    pub fn route_to(&self, dest: &Address) -> Option<Address> {
        self.best(self.table.get(dest)?).map(|r| r.neighbor.clone())
    }

    fn alloc(&mut self) -> Option<(u8, u8)> {
        let index = (0..=255u8)
            .map(|i| self.next_index.wrapping_add(i))
            .find(|i| !self.circuits.contains_key(i))?;
        self.next_index = index.wrapping_add(1);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        Some((index, id))
    }

    fn packet(
        &self,
        dest: &Address,
        h: Hdr,
        opcode: Opcode,
        flags: u8,
        payload: Vec<u8>,
    ) -> Vec<u8> {
        let Hdr(index, id, tx, rx) = h;
        Packet {
            origin: self.call.clone(),
            dest: dest.clone(),
            ttl: self.params.ttl,
            index,
            id,
            tx,
            rx,
            opcode,
            flags,
            payload,
        }
        .encode()
    }

    /// Opens a circuit for `user` to `dest`.
    pub fn connect(
        &mut self,
        user: &Address,
        dest: &Address,
        now: Instant,
    ) -> Result<(Circuit, Vec<Out>), &'static str> {
        let neighbor = self.route_to(dest).ok_or("no route to that node")?;
        let (index, id) = self.alloc().ok_or("no free circuits")?;
        let payload = self.connect_request(user);
        let p = self.packet(dest, Hdr(index, id, 0, 0), Opcode::ConnectRequest, 0, payload);
        self.circuits.insert(
            index,
            Circ {
                id,
                their_index: 0,
                their_id: 0,
                remote: dest.clone(),
                neighbor: neighbor.clone(),
                user: user.clone(),
                state: CState::Connecting,
                window: self.params.window,
                vs: 0,
                vr: 0,
                va: 0,
                unacked: VecDeque::new(),
                pending: VecDeque::new(),
                deadline: Some(now + self.params.timeout),
                retries: 0,
                peer_choked: false,
                acked: 0,
            },
        );
        Ok((index, vec![Out::Send { neighbor, packet: p }]))
    }

    /// Queues data on a circuit and sends what the window allows.
    pub fn send(&mut self, circuit: Circuit, data: &[u8], now: Instant) -> Vec<Out> {
        let max = self.params.max_info.max(1);
        if let Some(c) = self.circuits.get_mut(&circuit) {
            for chunk in data.chunks(max) {
                c.pending.push_back(chunk.to_vec());
            }
        }
        self.pump(circuit, now)
    }

    /// Bytes queued or unacknowledged on a circuit.
    pub fn backlog(&self, circuit: Circuit) -> usize {
        self.circuits.get(&circuit).map_or(0, |c| {
            c.unacked.iter().map(|(_, d)| d.len()).sum::<usize>()
                + c.pending.iter().map(Vec::len).sum::<usize>()
        })
    }

    fn pump(&mut self, circuit: Circuit, now: Instant) -> Vec<Out> {
        let timeout = self.params.timeout;
        let Some(c) = self.circuits.get_mut(&circuit) else { return vec![] };
        // A close whose data is all acknowledged disconnects now, even if the
        // last acknowledgement choked us: choke stops data, not the
        // disconnect (F26).
        if c.state == CState::Closing && c.pending.is_empty() && c.unacked.is_empty() {
            return self.abort(circuit, now);
        }
        if !matches!(c.state, CState::Connected | CState::Closing) {
            return vec![];
        }
        if c.peer_choked {
            // Waiting for the peer to unchoke. With data waiting (or a close),
            // a timer runs, so a lost unchoke can't stall it forever: when it
            // fires, one frame goes as a probe, and the usual retries end the
            // circuit if the peer stops answering (F26, F70). A choked answer
            // counts, taking the frame or not (#28).
            if c.state == CState::Closing || !c.pending.is_empty() {
                c.deadline.get_or_insert(now + timeout);
            }
            return vec![];
        }
        let mut sends = Vec::new();
        let (remote, ti, tid) = (c.remote.clone(), c.their_index, c.their_id);
        loop {
            let c = self.circuits.get_mut(&circuit).expect("present");
            if c.vs.wrapping_sub(c.va) >= c.window {
                break;
            }
            let Some(data) = c.pending.pop_front() else { break };
            let (vs, vr) = (c.vs, c.vr);
            c.unacked.push_back((vs, data.clone()));
            c.vs = c.vs.wrapping_add(1);
            c.deadline.get_or_insert(now + timeout);
            let neighbor = c.neighbor.clone();
            let p = self.packet(&remote, Hdr(ti, tid, vs, vr), Opcode::Info, 0, data);
            sends.push(Out::Send { neighbor, packet: p });
        }
        let drained = self.circuits.get(&circuit).is_some_and(|c| {
            c.state == CState::Closing && c.pending.is_empty() && c.unacked.is_empty()
        });
        if drained {
            sends.extend(self.abort(circuit, now));
        }
        sends
    }

    /// Info frames the peer has acknowledged on `circuit`, all told (0 for
    /// one that isn't there): progress, for a caller waiting on a close.
    /// A choked answer that takes nothing doesn't count.
    pub fn acked_frames(&self, circuit: Circuit) -> u64 {
        self.circuits.get(&circuit).map_or(0, |c| c.acked)
    }

    /// Circuits closing (their sessions ended) with data still to go, and
    /// how much: what the node keeps for sessions that are gone.
    pub fn closing(&self) -> Vec<(Circuit, usize)> {
        self.circuits
            .iter()
            .filter(|(_, c)| c.state == CState::Closing)
            .map(|(&i, _)| (i, self.backlog(i)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    /// Closes a circuit gracefully: what's queued is still sent and
    /// acknowledged, then it disconnects. A peer that stops answering ends
    /// it after the usual retries; one that answers but takes nothing
    /// (choked, #28) holds it until the caller aborts it, as the daemon
    /// does once nothing is acknowledged for five minutes.
    pub fn close(&mut self, circuit: Circuit, now: Instant) -> Vec<Out> {
        let Some(c) = self.circuits.get_mut(&circuit) else { return vec![] };
        match c.state {
            CState::Connected => {
                c.state = CState::Closing;
                self.pump(circuit, now)
            }
            CState::Closing | CState::Disconnecting => vec![],
            CState::Connecting => self.abort(circuit, now),
        }
    }

    /// Disconnects every circuit at once, as the node stops: otherwise each
    /// far end keeps a session this node has forgotten, and LinBPQ 6.0.26.1
    /// takes the next connect from the same user as part of it (no Connect
    /// Ack; its old data instead).
    /// From now on, a request for a new circuit is refused (a choked
    /// Connect Ack, as when no circuit is free), so its caller hears no,
    /// not a connection that's then dropped. Circuits already open, and a
    /// repeated request for one, are handled as before. For a stop.
    pub fn stop_accepting(&mut self) {
        self.refusing = true;
    }

    pub fn abort_all(&mut self, now: Instant) -> Vec<Out> {
        let open: Vec<Circuit> = self
            .circuits
            .iter()
            .filter(|(_, c)| !matches!(c.state, CState::Disconnecting))
            .map(|(&i, _)| i)
            .collect();
        open.into_iter().flat_map(|c| self.abort(c, now)).collect()
    }

    /// Disconnects a circuit at once, dropping anything not yet sent.
    pub fn abort(&mut self, circuit: Circuit, now: Instant) -> Vec<Out> {
        let timeout = self.params.timeout;
        let Some(c) = self.circuits.get_mut(&circuit) else { return vec![] };
        // Before the Connect Ack there are no far-end circuit numbers to
        // send a disconnect to.
        if c.state == CState::Connecting {
            return vec![self.retire(circuit, "connect cancelled", now)];
        }
        c.state = CState::Disconnecting;
        c.pending.clear();
        c.unacked.clear();
        c.deadline = Some(now + timeout);
        c.retries = 0;
        let (remote, ti, tid, neighbor) =
            (c.remote.clone(), c.their_index, c.their_id, c.neighbor.clone());
        vec![Out::Send {
            neighbor,
            packet: self.packet(&remote, Hdr(ti, tid, 0, 0), Opcode::DisconnectRequest, 0, vec![]),
        }]
    }

    /// Ends circuit `index` here. One still being called is remembered for
    /// as long as its far end could still answer, so a late Connect Ack
    /// gets a disconnect; however it ended, the caller hears `reason`.
    fn retire(&mut self, index: u8, reason: &'static str, now: Instant) -> Out {
        if let Some(c) = self.circuits.remove(&index)
            && c.state == CState::Connecting
        {
            let until = now + self.params.timeout * (self.params.retries + 1);
            self.cancelled.retain(|k| k.until > now);
            self.cancelled.push(Cancelled { index, id: c.id, remote: c.remote, until });
        }
        Out::Closed { circuit: index, reason }
    }

    /// Handles a NET/ROM packet from a neighbor.
    /// Whether `p`, which came over the link to `neighbor`, is from the far
    /// end of the open circuit its numbers name. Normally that's its origin.
    /// But a LinBPQ node answers a circuit opened to one of its application
    /// calls (a BBS) from the node itself: the Connect Ack comes from the
    /// call we asked for, everything after it from the node (seen with
    /// LinBPQ 6.0.26.1). So once a circuit is open, a packet with its numbers,
    /// over its own neighbor link, from the node hosting that call is taken
    /// as from the far end, and becomes the circuit's remote. The hosting
    /// node is the neighbor itself, or a call with the same base (Q3DEF-7 for
    /// Q3DEF). Any other node behind that neighbor still isn't (F69).
    fn claim(&mut self, p: &Packet, neighbor: &Address) -> bool {
        let Some(c) = self.circuits.get_mut(&p.index) else { return false };
        if c.id != p.id {
            return false;
        }
        if c.remote == p.origin {
            return true;
        }
        let hosting = p.origin == *neighbor || p.origin.call() == c.remote.call();
        if c.state != CState::Connecting && c.neighbor == *neighbor && hosting {
            c.remote = p.origin.clone();
            return true;
        }
        false
    }

    /// Our Connect Request's payload: with G8BPQ's extension if it's on.
    fn connect_request(&self, user: &Address) -> Vec<u8> {
        let window = self.params.window;
        if self.params.g8bpq {
            let rtt = u16::try_from(self.params.timeout.as_secs()).unwrap_or(u16::MAX);
            wire::connect_request_payload_bpq(window, user, &self.call, rtt)
        } else {
            wire::connect_request_payload(window, user, &self.call)
        }
    }

    /// A packet for another node, passed on towards it: the TTL one less,
    /// the rest as it came. Dropped when the TTL runs out, when there's no
    /// route, or when the route leads back to where it came from (a loop).
    fn relay(&self, from: &Address, bytes: &[u8]) -> Vec<Out> {
        let Some(dest) = wire::l3_dest(bytes) else { return vec![] };
        if !self.params.transit || bytes[14] <= 1 {
            return vec![];
        }
        let Some(next) = self.route_to(&dest).filter(|n| n != from) else { return vec![] };
        let mut packet = bytes.to_vec();
        packet[14] -= 1;
        vec![Out::Send { neighbor: next, packet }]
    }

    pub fn receive(&mut self, neighbor: &Address, bytes: &[u8], now: Instant) -> Vec<Out> {
        if wire::l3_dest(bytes).is_some_and(|d| d != self.call) {
            return self.relay(neighbor, bytes);
        }
        let Some(p) = Packet::decode(bytes) else { return vec![] };
        if matches!(
            p.opcode,
            Opcode::Info | Opcode::InfoAck | Opcode::DisconnectRequest | Opcode::DisconnectAck
        ) {
            // Takes the remote's node in place of its application call.
            self.claim(&p, neighbor);
        }
        let mut out = Vec::new();
        match p.opcode {
            Opcode::ConnectRequest => {
                let Some((window, user, node)) = wire::parse_connect_request(&p.payload) else {
                    return out;
                };
                // A repeated request for a circuit we already accepted: ack again.
                let existing = self
                    .circuits
                    .iter()
                    .find(|(_, c)| {
                        c.remote == p.origin && c.their_index == p.index && c.their_id == p.id
                    })
                    .map(|(i, c)| (*i, c.id, c.window));
                let (index, id, w, fresh) = match existing {
                    Some((i, id, w)) => (i, id, w, false),
                    None => {
                        let free = if self.refusing { None } else { self.alloc() };
                        let Some((i, id)) = free else {
                            let refuse = self.packet(
                                &p.origin,
                                Hdr(p.index, p.id, 0, 0),
                                Opcode::ConnectAck,
                                CHOKE,
                                vec![0],
                            );
                            return vec![Out::Send { neighbor: neighbor.clone(), packet: refuse }];
                        };
                        (i, id, window.min(self.params.window).max(1), true)
                    }
                };
                if fresh {
                    self.circuits.insert(
                        index,
                        Circ {
                            id,
                            their_index: p.index,
                            their_id: p.id,
                            remote: p.origin.clone(),
                            neighbor: neighbor.clone(),
                            user: user.clone(),
                            state: CState::Connected,
                            window: w,
                            vs: 0,
                            vr: 0,
                            va: 0,
                            unacked: VecDeque::new(),
                            pending: VecDeque::new(),
                            deadline: None,
                            retries: 0,
                            peer_choked: false,
                            acked: 0,
                        },
                    );
                }
                // G8BPQ-style, with our TTL, to a request that is (JNOS:
                // "conack frames have one extra byte to contain TTL").
                let mut payload = vec![w];
                if self.params.g8bpq && wire::is_bpq_connect_request(&p.payload) {
                    payload.push(self.params.ttl);
                }
                let ack = self.packet(
                    &p.origin,
                    Hdr(p.index, p.id, index, id),
                    Opcode::ConnectAck,
                    0,
                    payload,
                );
                out.push(Out::Send { neighbor: neighbor.clone(), packet: ack });
                if fresh {
                    out.push(Out::Incoming { circuit: index, user, node });
                }
            }
            Opcode::ConnectAck => {
                let Some(c) = self.circuits.get_mut(&p.index).filter(|c| {
                    c.id == p.id
                        && c.state == CState::Connecting
                        && answers_for(&p.origin, &c.remote)
                }) else {
                    // The answer to a call given up meanwhile: the far end
                    // has a circuit for it now, so it's told to let go, with
                    // the numbers the ack gave.
                    self.cancelled.retain(|k| k.until > now);
                    // The call's numbers, but from another call: said, and
                    // left alone.
                    let called = self
                        .circuits
                        .get(&p.index)
                        .filter(|c| c.id == p.id && c.state == CState::Connecting)
                        .map(|c| &c.remote)
                        .or_else(|| {
                            let k =
                                self.cancelled.iter().find(|k| k.index == p.index && k.id == p.id);
                            k.map(|k| &k.remote)
                        });
                    if let Some(called) = called.filter(|c| !answers_for(&p.origin, c)) {
                        out.push(Out::StrayAck {
                            circuit: p.index,
                            from: p.origin.clone(),
                            called: called.clone(),
                        });
                        return out;
                    }
                    let late = self.cancelled.iter().any(|k| {
                        k.index == p.index && k.id == p.id && answers_for(&p.origin, &k.remote)
                    });
                    if late && p.flags & CHOKE == 0 {
                        let disc = self.packet(
                            &p.origin,
                            Hdr(p.tx, p.rx, 0, 0),
                            Opcode::DisconnectRequest,
                            0,
                            vec![],
                        );
                        out.push(Out::Send { neighbor: neighbor.clone(), packet: disc });
                    }
                    return out;
                };
                if p.flags & CHOKE != 0 {
                    // Remembered as any call given up is: a retry that
                    // crossed the refusal may still be taken, and its
                    // acceptance is then told to let go (N21).
                    out.push(self.retire(p.index, "refused", now));
                    return out;
                }
                // Answered over another of our routes to it (a retry went by
                // the next route, and an earlier try's answer came): that's
                // a path that works, so the circuit goes that way (#27).
                if *neighbor != c.neighbor
                    && self
                        .table
                        .get(&c.remote)
                        .is_some_and(|d| d.routes.iter().any(|r| r.neighbor == *neighbor))
                {
                    c.neighbor = neighbor.clone();
                }
                c.their_index = p.tx;
                c.their_id = p.rx;
                c.window = p.payload.first().copied().unwrap_or(1).clamp(1, c.window);
                c.state = CState::Connected;
                c.deadline = None;
                c.retries = 0;
                out.push(Out::Connected { circuit: p.index });
                out.extend(self.pump(p.index, now));
            }
            Opcode::Info | Opcode::InfoAck => {
                let timeout = self.params.timeout;
                let Some(c) = self.circuits.get_mut(&p.index).filter(|c| {
                    c.id == p.id && c.remote == p.origin && c.state != CState::Connecting
                }) else {
                    return out;
                };
                // Acknowledge what the peer has received.
                let outstanding = c.vs.wrapping_sub(c.va);
                if p.rx.wrapping_sub(c.va) <= outstanding && p.rx != c.va {
                    while c.va != p.rx {
                        c.unacked.pop_front();
                        c.va = c.va.wrapping_add(1);
                        c.retries = 0;
                        c.acked += 1;
                    }
                    // Progress restarts the data timer; an unchanged N(R)
                    // doesn't (F22). While disconnecting the disconnect owns
                    // the timer (F21).
                    if c.state != CState::Disconnecting {
                        c.deadline = if c.unacked.is_empty() { None } else { Some(now + timeout) };
                    }
                }
                c.peer_choked = p.flags & CHOKE != 0;
                // A choked answer is still an answer: the peer is there, only
                // busy. JNOS drops what arrives while it's choked and takes
                // nothing, so counting those tries would end a circuit whose
                // peer answers every one; LinBPQ keeps its own circuit to a
                // choked JNOS that way (#28). Not while disconnecting: those
                // retries are the Disconnect Request's, which this doesn't
                // answer.
                if c.peer_choked && matches!(c.state, CState::Connected | CState::Closing) {
                    c.retries = 0;
                }
                let mut resend = Vec::new();
                if p.opcode == Opcode::InfoAck && p.flags & NAK != 0 {
                    resend = c.unacked.iter().cloned().collect::<Vec<_>>();
                }
                let (remote, ti, tid, nb) =
                    (c.remote.clone(), c.their_index, c.their_id, c.neighbor.clone());
                if p.opcode == Opcode::Info {
                    let gap = p.tx != c.vr;
                    if !gap {
                        c.vr = c.vr.wrapping_add(1);
                        out.push(Out::Data { circuit: p.index, data: p.payload.clone() });
                    }
                    let vr = c.vr;
                    let flags = if gap && p.tx.wrapping_sub(vr) < 128 { NAK } else { 0 };
                    out.push(Out::Send {
                        neighbor: nb.clone(),
                        packet: self.packet(
                            &remote,
                            Hdr(ti, tid, 0, vr),
                            Opcode::InfoAck,
                            flags,
                            vec![],
                        ),
                    });
                }
                let vr = self.circuits.get(&p.index).map_or(0, |c| c.vr);
                for (seq, data) in resend {
                    out.push(Out::Send {
                        neighbor: nb.clone(),
                        packet: self.packet(&remote, Hdr(ti, tid, seq, vr), Opcode::Info, 0, data),
                    });
                }
                out.extend(self.pump(p.index, now));
            }
            Opcode::DisconnectRequest => {
                self.gone.retain(|g| g.until > now);
                let linger = self.params.timeout * (self.params.retries + 1);
                if let Some(c) =
                    self.circuits.get(&p.index).filter(|c| c.id == p.id && c.remote == p.origin)
                {
                    let ack = self.packet(
                        &c.remote,
                        Hdr(c.their_index, c.their_id, 0, 0),
                        Opcode::DisconnectAck,
                        0,
                        vec![],
                    );
                    out.push(Out::Send { neighbor: c.neighbor.clone(), packet: ack });
                    self.gone.push(Gone {
                        remote: c.remote.clone(),
                        index: p.index,
                        id: p.id,
                        their_index: c.their_index,
                        their_id: c.their_id,
                        neighbor: c.neighbor.clone(),
                        until: now + linger,
                    });
                    self.circuits.remove(&p.index);
                    out.push(Out::Closed { circuit: p.index, reason: "disconnected by peer" });
                } else if let Some(g) = self
                    .gone
                    .iter()
                    .find(|g| g.remote == p.origin && g.index == p.index && g.id == p.id)
                {
                    // A repeat: our acknowledgement was lost. Answer with the
                    // peer's numbers, as the first time.
                    let ack = self.packet(
                        &g.remote,
                        Hdr(g.their_index, g.their_id, 0, 0),
                        Opcode::DisconnectAck,
                        0,
                        vec![],
                    );
                    out.push(Out::Send { neighbor: g.neighbor.clone(), packet: ack });
                } else {
                    // Unknown circuit: ack anyway so the peer can let go.
                    let ack = self.packet(
                        &p.origin,
                        Hdr(p.index, p.id, 0, 0),
                        Opcode::DisconnectAck,
                        0,
                        vec![],
                    );
                    out.push(Out::Send { neighbor: neighbor.clone(), packet: ack });
                }
            }
            Opcode::DisconnectAck => {
                // Only for a circuit we're disconnecting, from its remote: an
                // acknowledgement with stray numbers mustn't close another
                // circuit (F69).
                if self.circuits.get(&p.index).is_some_and(|c| {
                    c.id == p.id && c.remote == p.origin && c.state == CState::Disconnecting
                }) {
                    self.circuits.remove(&p.index);
                    out.push(Out::Closed { circuit: p.index, reason: "disconnected" });
                }
            }
        }
        out
    }

    /// The earliest timer, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.circuits.values().filter_map(|c| c.deadline).min()
    }

    /// When the first of the circuits remembered after they ended (calls
    /// given up, circuits the peer disconnected) may be forgotten: a
    /// [`tick`](Self::tick) then drops it, so an idle node keeps none past
    /// its time.
    pub fn forget_by(&self) -> Option<Instant> {
        let cancelled = self.cancelled.iter().map(|k| k.until);
        cancelled.chain(self.gone.iter().map(|g| g.until)).min()
    }

    /// Runs timers: retransmits, or gives up after `retries`; and forgets
    /// what's remembered past its time ([`forget_by`](Self::forget_by)).
    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        self.cancelled.retain(|k| k.until > now);
        self.gone.retain(|g| g.until > now);
        let mut out = Vec::new();
        let mut probe = Vec::new();
        let due: Vec<u8> = self
            .circuits
            .iter()
            .filter(|(_, c)| c.deadline.is_some_and(|d| now >= d))
            .map(|(i, _)| *i)
            .collect();
        for index in due {
            let (retries_max, timeout) = (self.params.retries, self.params.timeout);
            let Some(c) = self.circuits.get_mut(&index) else { continue };
            c.retries += 1;
            if c.retries > retries_max {
                out.push(self.retire(index, "timed out", now));
                continue;
            }
            // Keep the same circuit numbers and retry budget, but each try
            // of an unanswered call goes by the next route, in order of
            // quality and round again (#27). A first hop gone quiet holds
            // the call for one try, not until its link gives up, which can
            // take longer than the caller waits; a withdrawn one doesn't
            // strand it. Neighbors taken for down are passed over while
            // another is there; with one route, every try takes it.
            if c.state == CState::Connecting {
                let next = self.table.get(&c.remote).and_then(|d| {
                    let up: Vec<&Route> =
                        d.routes.iter().filter(|r| !self.down.contains(&r.neighbor)).collect();
                    let pool = if up.is_empty() { d.routes.iter().collect() } else { up };
                    let after =
                        pool.iter().position(|r| r.neighbor == c.neighbor).map_or(0, |i| i + 1);
                    pool.get(after % pool.len().max(1)).copied()
                });
                let Some(next) = next else {
                    out.push(self.retire(index, "no route to that node", now));
                    continue;
                };
                c.neighbor = next.neighbor.clone();
            }
            c.deadline = Some(now + timeout);
            let (remote, nb, ti, tid, id, user, state, vr) = (
                c.remote.clone(),
                c.neighbor.clone(),
                c.their_index,
                c.their_id,
                c.id,
                c.user.clone(),
                c.state,
                c.vr,
            );
            let unacked: Vec<(u8, Vec<u8>)> = c.unacked.iter().cloned().collect();
            // Choked with data waiting and nothing out: the unchoke may have
            // been lost, so try one frame (F70).
            if matches!(state, CState::Connected | CState::Closing)
                && c.peer_choked
                && c.unacked.is_empty()
                && !c.pending.is_empty()
            {
                c.peer_choked = false;
                probe.push(index);
            }
            match state {
                CState::Connecting => {
                    let payload = self.connect_request(&user);
                    out.push(Out::Send {
                        neighbor: nb,
                        packet: self.packet(
                            &remote,
                            Hdr(index, id, 0, 0),
                            Opcode::ConnectRequest,
                            0,
                            payload,
                        ),
                    });
                }
                CState::Disconnecting => {
                    out.push(Out::Send {
                        neighbor: nb,
                        packet: self.packet(
                            &remote,
                            Hdr(ti, tid, 0, 0),
                            Opcode::DisconnectRequest,
                            0,
                            vec![],
                        ),
                    });
                }
                CState::Connected | CState::Closing => {
                    for (seq, data) in unacked {
                        out.push(Out::Send {
                            neighbor: nb.clone(),
                            packet: self.packet(
                                &remote,
                                Hdr(ti, tid, seq, vr),
                                Opcode::Info,
                                0,
                                data,
                            ),
                        });
                    }
                }
            }
        }
        for index in probe {
            out.extend(self.pump_one(index, now));
        }
        out
    }

    /// Sends one waiting frame on a circuit, whatever its window: the probe
    /// after a choke that lasted a timeout.
    fn pump_one(&mut self, circuit: Circuit, now: Instant) -> Vec<Out> {
        let timeout = self.params.timeout;
        let Some(c) = self.circuits.get_mut(&circuit) else { return vec![] };
        let Some(data) = c.pending.pop_front() else { return vec![] };
        let (vs, vr) = (c.vs, c.vr);
        c.unacked.push_back((vs, data.clone()));
        c.vs = c.vs.wrapping_add(1);
        c.deadline = Some(now + timeout);
        let (remote, ti, tid, neighbor) =
            (c.remote.clone(), c.their_index, c.their_id, c.neighbor.clone());
        let p = self.packet(&remote, Hdr(ti, tid, vs, vr), Opcode::Info, 0, data);
        vec![Out::Send { neighbor, packet: p }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> Address {
        Address::parse(s).unwrap()
    }

    fn pair() -> (Node, Node) {
        let p = Params { max_info: 8, window: 2, ..Default::default() };
        let mut x = Node::new(a("Q1ABC-7"), "QABC", p.clone());
        let mut y = Node::new(a("Q2XYZ-7"), "QXYZ", p);
        x.add_neighbor(&y.call.clone(), "QXYZ");
        y.add_neighbor(&x.call.clone(), "QABC");
        (x, y)
    }

    /// Shuttles packets until quiet; returns (data at x, data at y, other events).
    fn run(
        x: &mut Node,
        y: &mut Node,
        first: Vec<Out>,
        from_x: bool,
        now: Instant,
        drop: &mut dyn FnMut(&[u8]) -> bool,
    ) -> (Vec<u8>, Vec<u8>, Vec<Out>) {
        let mut q: VecDeque<(bool, Vec<u8>)> = VecDeque::new();
        let (mut dx, mut dy, mut ev) = (Vec::new(), Vec::new(), Vec::new());
        let mut absorb = |outs: Vec<Out>, at_x: bool, q: &mut VecDeque<(bool, Vec<u8>)>| {
            for o in outs {
                match o {
                    Out::Send { packet, .. } => q.push_back((at_x, packet)),
                    Out::Data { data, .. } => {
                        if at_x {
                            dx.extend(data)
                        } else {
                            dy.extend(data)
                        }
                    }
                    other => ev.push(other),
                }
            }
        };
        absorb(first, from_x, &mut q);
        let mut n = 0;
        while let Some((sent_by_x, pkt)) = q.pop_front() {
            n += 1;
            assert!(n < 1000);
            if drop(&pkt) {
                continue;
            }
            if sent_by_x {
                let from = x.call.clone();
                let outs = y.receive(&from, &pkt, now);
                absorb(outs, false, &mut q);
            } else {
                let from = y.call.clone();
                let outs = x.receive(&from, &pkt, now);
                absorb(outs, true, &mut q);
            }
        }
        (dx, dy, ev)
    }

    #[test]
    fn circuit_connect_transfer_close() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert!(ev.contains(&Out::Connected { circuit: c }));
        let incoming = ev.iter().find_map(|e| match e {
            Out::Incoming { circuit, user, node } => Some((*circuit, user.clone(), node.clone())),
            _ => None,
        });
        let (yc, user, node) = incoming.expect("incoming at y");
        assert_eq!((user, node), (a("Q3DEF"), a("Q1ABC-7")));

        let outs = x.send(c, b"a long line that needs several packets\r", now);
        let (_, at_y, _) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert_eq!(at_y, b"a long line that needs several packets\r");
        let outs = y.send(yc, b"reply\r", now);
        let (at_x, _, _) = run(&mut x, &mut y, outs, false, now, &mut |_| false);
        assert_eq!(at_x, b"reply\r");
        assert_eq!(x.backlog(c), 0);

        let outs = x.close(c, now);
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert!(ev.iter().any(|e| matches!(e, Out::Closed { circuit, .. } if *circuit == c)));
        assert!(ev.iter().any(|e| matches!(e, Out::Closed { circuit, .. } if *circuit == yc)));
    }

    #[test]
    fn lost_info_is_retransmitted() {
        let (mut x, mut y) = pair();
        let mut now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        run(&mut x, &mut y, outs, true, now, &mut |_| false);
        // Drop the first Info packet once.
        let mut dropped = false;
        let outs = x.send(c, b"0123456789abcdef", now);
        let (_, at_y, _) = run(&mut x, &mut y, outs, true, now, &mut |p| {
            let info = Packet::decode(p).is_some_and(|p| p.opcode == Opcode::Info && p.tx == 0);
            let hit = info && !dropped;
            dropped |= hit;
            hit
        });
        // The second packet arrived out of order and was NAKed; whatever got
        // through is in order.
        assert!(b"0123456789abcdef".starts_with(&at_y));
        now += Duration::from_secs(31);
        let outs = x.tick(now);
        let (_, rest, _) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let mut all = at_y;
        all.extend(rest);
        assert_eq!(all, b"0123456789abcdef");
        assert_eq!(x.backlog(c), 0);
    }

    /// Routes saved before a restart come back aged by the broadcasts the
    /// node missed: one whose count runs out doesn't come back at all, and
    /// one learned since is kept as it is.
    #[test]
    fn restored_routes_age_by_the_downtime() {
        let a = |s: &str| Address::parse(s).unwrap();
        let mut n = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        let route =
            |via: &str, quality, obsolescence| Route { neighbor: a(via), quality, obsolescence };
        let saved = vec![
            (a("Q3DEF-7"), "QDEF".to_string(), route("Q2XYZ-7", 200, 6)),
            (a("Q4GHI-7"), "QGHI".to_string(), route("Q2XYZ-7", 180, 2)),
            (a("Q5JKL-7"), "QJKL".to_string(), route("Q2XYZ-7", 190, 6)),
        ];
        // Q5JKL heard of since the start: newer than what was saved.
        n.update(a("Q5JKL-7"), "QJKL", a("Q2XYZ-7"), 150, 6);
        n.restore(&saved, 2);
        let t = n.table();
        assert_eq!(t[&a("Q3DEF-7")].routes[0].obsolescence, 4, "aged by two broadcasts");
        assert!(!t.contains_key(&a("Q4GHI-7")), "ran out while down");
        assert_eq!(t[&a("Q5JKL-7")].routes[0].quality, 150, "what was learned since stands");
        let mut long = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        long.restore(&saved, 6);
        assert!(long.table().is_empty(), "a long outage brings nothing back");
    }

    #[test]
    fn node_table_quality_and_obsolescence() {
        let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        let nodes = Nodes {
            alias: "QXYZ".into(),
            entries: vec![
                NodesEntry {
                    dest: a("Q3DEF-7"),
                    alias: "QDEF".into(),
                    neighbor: a("Q2XYZ-7"),
                    quality: 255,
                },
                // Too weak after scaling: 192 * 203 / 256 = 152 < 160.
                NodesEntry {
                    dest: a("Q4GHI-7"),
                    alias: "QGHI".into(),
                    neighbor: a("Q2XYZ-7"),
                    quality: 192,
                },
                // Learned through us: ignored.
                NodesEntry {
                    dest: a("Q5JKL-7"),
                    alias: "QJKL".into(),
                    neighbor: a("Q1ABC-7"),
                    quality: 255,
                },
            ],
        };
        x.receive_nodes(&a("Q2XYZ-7"), &nodes);
        let t = x.table();
        assert_eq!(t[&a("Q2XYZ-7")].routes[0].quality, 203, "the neighbor at port quality");
        assert_eq!(t[&a("Q3DEF-7")].routes[0].quality, ((255 * 203 + 128) / 256) as u8);
        assert!(!t.contains_key(&a("Q4GHI-7")), "below minimum quality");
        assert!(!t.contains_key(&a("Q5JKL-7")), "split horizon");
        assert_eq!(x.route_to(&a("Q3DEF-7")), Some(a("Q2XYZ-7")));
        let b = x.nodes_broadcast();
        assert_eq!(Nodes::decode(&b[0]).unwrap().entries.len(), 2);
        for _ in 0..6 {
            x.obsolesce();
        }
        assert!(x.table().is_empty(), "unrefreshed routes age out");
    }

    #[test]
    fn connect_times_out_without_an_answer() {
        let (mut x, _) = pair();
        let mut now = Instant::now();
        let (c, _) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        let mut last = Vec::new();
        for _ in 0..6 {
            now += Duration::from_secs(31);
            last = x.tick(now);
        }
        assert_eq!(last, vec![Out::Closed { circuit: c, reason: "timed out" }]);
        assert!(x.connect(&a("Q3DEF"), &a("Q9ZZZ-7"), now).is_err(), "no route");
    }

    #[test]
    fn review_ack_during_close() {
        // F21. Adapted: with a graceful close, the disconnect request goes out
        // once the last data is acknowledged, not from close() itself. Every
        // disconnect request is lost here; the late data acknowledgement must
        // not cancel the retry timer, and the slot must be reclaimed at last.
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let mut first = x.send(c, b"last", now);
        first.extend(x.close(c, now));
        let mut lose_disc =
            |b: &[u8]| Packet::decode(b).is_some_and(|p| p.opcode == Opcode::DisconnectRequest);
        run(&mut x, &mut y, first, true, now, &mut lose_disc);
        assert!(x.next_deadline().is_some(), "lost disconnect has no retry timer");
        let mut closed = false;
        while let Some(d) = x.next_deadline() {
            closed |= x.tick(d).iter().any(|o| matches!(o, Out::Closed { .. }));
        }
        assert!(closed && x.backlog(c) == 0, "the slot is reclaimed after the retries");
    }

    #[test]
    fn review_ack_progress() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let d = ev
            .iter()
            .find_map(|e| if let Out::Incoming { circuit, .. } = e { Some(*circuit) } else { None })
            .unwrap();
        let _lost = x.send(c, b"lost", now);
        let later = now + Duration::from_secs(20);
        let opposite = y.send(d, b"hi", later);
        run(&mut x, &mut y, opposite, false, later, &mut |_| false);
        assert!(!x.tick(now + Duration::from_secs(31)).is_empty(), "no retransmit at 31s");
    }

    /// F26: the last acknowledgement of a closing circuit carries CHOKE. The
    /// circuit must still disconnect, not wait for an unchoke that may never
    /// come.
    #[test]
    fn a_choked_final_ack_still_closes() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let sent = x.send(c, b"last", now);
        x.close(c, now);
        // Deliver the data, then answer for y with a choked acknowledgement.
        let Out::Send { packet, .. } = &sent[0] else { panic!("{sent:?}") };
        let info = Packet::decode(packet).unwrap();
        let ack = Packet {
            origin: info.dest.clone(),
            dest: info.origin.clone(),
            ttl: 7,
            index: info.index,
            id: info.id,
            tx: 0,
            rx: info.tx.wrapping_add(1),
            opcode: Opcode::InfoAck,
            flags: CHOKE,
            payload: vec![],
        };
        // The index/id the ack must carry are x's own circuit numbers.
        let ack = Packet { index: c, id: x.circuits[&c].id, ..ack };
        let outs = x.receive(&a("Q2XYZ-7"), &ack.encode(), now);
        let disc = outs.iter().any(|o| {
            matches!(o, Out::Send { packet, .. }
            if Packet::decode(packet).is_some_and(|p| p.opcode == Opcode::DisconnectRequest))
        });
        assert!(disc, "disconnects despite the choke: {outs:?}");
        assert!(x.next_deadline().is_some(), "and retries it");
        let _ = &mut y;
    }

    /// F22 across the sequence wrap: sequence numbers near 255 wrap to 0, and
    /// an unchanged N(R) still doesn't postpone retransmission; data delivered
    /// across the wrap arrives whole and in order.
    #[test]
    fn sequence_numbers_wrap() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let d = ev
            .iter()
            .find_map(|e| if let Out::Incoming { circuit, .. } = e { Some(*circuit) } else { None })
            .unwrap();
        // Both ends just before the wrap.
        let xc = x.circuits.get_mut(&c).unwrap();
        (xc.vs, xc.va) = (254, 254);
        y.circuits.get_mut(&d).unwrap().vr = 254;
        let payload: Vec<u8> = (0..40u8).collect();
        let outs = x.send(c, &payload, now);
        let (_, got, _) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert_eq!(got, payload, "whole and in order across the wrap");
        assert!(x.circuits[&c].vs < 254, "it wrapped");

        // Lose one packet; reverse traffic with the old N(R) keeps arriving.
        let lost = x.send(c, b"lost", now);
        assert!(!lost.is_empty());
        for s in [10u64, 20, 25] {
            let t = now + Duration::from_secs(s);
            let reverse = y.send(d, b"hi", t);
            run(&mut x, &mut y, reverse, false, t, &mut |_| false);
        }
        assert!(!x.tick(now + Duration::from_secs(31)).is_empty(), "retransmitted on time");
    }

    /// Connects `x` to `to` (`y` answers), returning x's circuit number.
    fn open(x: &mut Node, y: &mut Node, user: &str, now: Instant) -> Circuit {
        let (c, outs) = x.connect(&a(user), &y.call.clone(), now).unwrap();
        run(x, y, outs, true, now, &mut |_| false);
        assert!(x.circuits[&c].state == CState::Connected);
        c
    }

    /// Stopping disconnects every open circuit: the far end closes each,
    /// rather than keeping a session this node has forgotten.
    #[test]
    fn stopping_disconnects_every_circuit() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        open(&mut x, &mut y, "Q3DEF", now);
        open(&mut x, &mut y, "Q4GHI", now);
        assert_eq!(y.circuits.len(), 2);
        let outs = x.abort_all(now);
        let requests = outs
            .iter()
            .filter(|o| {
                matches!(o, Out::Send { packet, .. }
                if Packet::decode(packet).is_some_and(|p| p.opcode == Opcode::DisconnectRequest))
            })
            .count();
        assert_eq!(requests, 2);
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let closed = ev.iter().filter(|e| matches!(e, Out::Closed { .. })).count();
        assert!(closed >= 2, "{ev:?}");
        assert!(y.circuits.is_empty(), "the far end has closed both");
        assert!(x.abort_all(now).is_empty(), "nothing left to disconnect");
    }

    /// A node started again with another first ID doesn't repeat the last
    /// run's circuit index and ID: LinBPQ 6.0.26.1 answered such a repeat
    /// for the old session, still open there after ferrite was killed
    /// (2026-12-25). IDs run on from the start, wrap past 255, and skip 0.
    #[test]
    fn circuit_ids_start_where_told() {
        let now = Instant::now();
        let first_id = |start: Option<(u8, u8)>| {
            let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
            x.add_neighbor(&a("Q3DEF-7"), "QDEF");
            if let Some((index, id)) = start {
                x.start_circuits_at(index, id);
            }
            let ids: Vec<(u8, u8)> = (0..3)
                .map(|_| {
                    let (_, outs) = x.connect(&a("Q1ABC"), &a("Q3DEF-7"), now).unwrap();
                    let p = first_packet(&outs);
                    (p.index, p.id)
                })
                .collect();
            ids
        };
        assert_eq!(first_id(None), [(0, 1), (1, 2), (2, 3)], "a new node starts at (0, 1)");
        assert_eq!(
            first_id(Some((255, 254))),
            [(255, 254), (0, 255), (1, 1)],
            "both wrap past 255; an ID skips 0"
        );
        assert_eq!(first_id(Some((7, 0)))[0], (7, 1), "ID 0 is taken as 1");
    }

    /// An index isn't given again as soon as its circuit closes: the search
    /// starts past the last one given (the lowest free one would be 0).
    #[test]
    fn a_freed_circuit_index_isnt_given_again_at_once() {
        let now = Instant::now();
        let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        let node = a("Q3DEF-7");
        x.add_neighbor(&node, "QDEF");
        let open = |x: &mut Node| first_packet(&x.connect(&a("Q1ABC"), &node, now).unwrap().1);
        let first = open(&mut x);
        assert_eq!((first.index, open(&mut x).index), (0, 1));
        // The peer refuses the first: its index is free at once.
        let refused = Packet {
            origin: node.clone(),
            dest: a("Q1ABC-7"),
            ttl: 25,
            index: first.index,
            id: first.id,
            tx: 0,
            rx: 0,
            opcode: Opcode::ConnectAck,
            flags: CHOKE,
            payload: vec![4],
        };
        let outs = x.receive(&node, &refused.encode(), now);
        assert!(outs.contains(&Out::Closed { circuit: 0, reason: "refused" }), "{outs:?}");
        // But the search goes on past it.
        assert_eq!(open(&mut x).index, 2);
    }

    /// A circuit to a BBS application call on a LinBPQ node (seen with
    /// LinBPQ 6.0.26.1): the Connect Ack comes from the application call we
    /// asked for (Q3DEF), everything after it from the node (Q3DEF-7). Same
    /// circuit numbers, same neighbor: it's the same circuit.
    #[test]
    fn a_circuit_answered_from_the_node_behind_an_application_call() {
        let now = Instant::now();
        let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        let node = a("Q3DEF-7");
        x.add_neighbor(&node, "QDEF");
        let entry = |dest: &str, alias: &str| NodesEntry {
            dest: a(dest),
            alias: alias.into(),
            neighbor: a("Q3DEF-7"),
            quality: 255,
        };
        x.receive_nodes(
            &node,
            &Nodes { alias: "QDEF".into(), entries: vec![entry("Q3DEF", "QDEFBB")] },
        );
        let (c, outs) = x.connect(&a("Q1ABC"), &a("Q3DEF"), now).unwrap();
        let req = first_packet(&outs);
        let from = |origin: &str, op, tx, rx, payload: &[u8]| {
            Packet {
                origin: a(origin),
                dest: a("Q1ABC-7"),
                ttl: 25,
                index: req.index,
                id: req.id,
                tx,
                rx,
                opcode: op,
                flags: 0,
                payload: payload.to_vec(),
            }
            .encode()
        };
        let outs = x.receive(&node, &from("Q3DEF", Opcode::ConnectAck, 0, 11, &[4]), now);
        assert!(outs.contains(&Out::Connected { circuit: c }));
        let outs = x.receive(
            &node,
            &from("Q3DEF-7", Opcode::Info, 0, 0, b"[BPQ-6.0.26.1-B2FWIHJM$]\r"),
            now,
        );
        assert!(
            outs.contains(&Out::Data { circuit: c, data: b"[BPQ-6.0.26.1-B2FWIHJM$]\r".to_vec() }),
            "the node's data reaches the circuit: {outs:?}"
        );
        // Our answers go to the node now, and its disconnect closes the circuit.
        let ack = first_packet(&outs);
        assert_eq!((ack.dest, ack.index, ack.id), (node.clone(), 0, 11));
        let outs = x.receive(&node, &from("Q3DEF-7", Opcode::DisconnectRequest, 0, 0, &[]), now);
        assert!(outs.iter().any(|o| matches!(o, Out::Closed { circuit, .. } if *circuit == c)));
        // Another node's packet with the same numbers, from elsewhere, isn't ours.
        let (c2, outs) = x.connect(&a("Q1ABC"), &a("Q3DEF"), now).unwrap();
        let req = first_packet(&outs);
        x.receive(
            &node,
            &Packet {
                index: req.index,
                id: req.id,
                ..Packet::decode(&from("Q3DEF", Opcode::ConnectAck, 0, 12, &[4])).unwrap()
            }
            .encode(),
            now,
        );
        let stranger = a("Q5JKL-7");
        let outs = x.receive(
            &stranger,
            &Packet {
                index: req.index,
                id: req.id,
                ..Packet::decode(&from("Q5JKL-7", Opcode::Info, 0, 0, b"x")).unwrap()
            }
            .encode(),
            now,
        );
        assert!(!outs.iter().any(|o| matches!(o, Out::Data { circuit, .. } if *circuit == c2)));
    }

    /// The packet in `outs` (the first Send).
    fn first_packet(outs: &[Out]) -> Packet {
        outs.iter()
            .find_map(
                |o| {
                    if let Out::Send { packet, .. } = o { Packet::decode(packet) } else { None }
                },
            )
            .unwrap()
    }

    /// F69: a lost disconnect acknowledgement and the retry. Y answers the
    /// repeat with X's numbers, X closes the right circuit, and another
    /// circuit with the same numbers at Y (to Z) is untouched.
    #[test]
    fn a_retried_disconnect_closes_only_its_circuit() {
        let now = Instant::now();
        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        let mut y = Node::new(a("Q2XYZ-7"), "B", Params::default());
        let mut z = Node::new(a("Q5JKL-7"), "C", Params::default());
        let (xc, yc) = (x.call.clone(), y.call.clone());
        x.add_neighbor(&yc, "B");
        y.add_neighbor(&xc, "A");
        x.add_neighbor(&z.call, "C");
        z.add_neighbor(&x.call, "A");
        let to_z = open(&mut x, &mut z, "Q3DEF", now);
        let to_y = open(&mut x, &mut y, "Q4GHI", now);
        assert_ne!(to_z, to_y);
        let disc = x.close(to_y, now);
        let first = y.receive(&x.call, &first_packet(&disc).encode(), now);
        assert!(first.iter().any(|o| matches!(o, Out::Closed { .. })));
        // That acknowledgement is lost; X tries again.
        let retry = x.tick(x.next_deadline().unwrap());
        let again = y.receive(&x.call, &first_packet(&retry).encode(), now);
        let ack = first_packet(&again);
        assert_eq!((ack.index, ack.id), (to_y, x.circuits[&to_y].id), "X's numbers, not Y's");
        let got = x.receive(&y.call, &ack.encode(), now);
        assert!(
            got.iter().any(|o| matches!(o, Out::Closed { circuit, .. } if *circuit == to_y)),
            "{got:?}"
        );
        assert!(x.circuits.contains_key(&to_z), "the circuit to Z is still open");
        // And it still carries data.
        let outs = x.send(to_z, b"still here", now);
        let (_, got, _) = run(&mut x, &mut z, outs, true, now, &mut |_| false);
        assert_eq!(got, b"still here");
    }

    /// F69: a disconnect acknowledgement from the wrong node, or for a
    /// circuit that isn't disconnecting, changes nothing.
    #[test]
    fn a_stray_disconnect_ack_is_ignored() {
        let now = Instant::now();
        let (mut x, mut y) = pair();
        let c = open(&mut x, &mut y, "Q3DEF", now);
        let id = x.circuits[&c].id;
        let xcall = x.call.clone();
        let stray = |origin: &str| Packet {
            origin: a(origin),
            dest: xcall.clone(),
            ttl: 7,
            index: c,
            id,
            tx: 0,
            rx: 0,
            opcode: Opcode::DisconnectAck,
            flags: 0,
            payload: vec![],
        };
        assert!(
            x.receive(&y.call, &stray("Q2XYZ-7").encode(), now).is_empty(),
            "not disconnecting"
        );
        x.close(c, now);
        assert!(x.receive(&y.call, &stray("Q5JKL-7").encode(), now).is_empty(), "not its remote");
        assert!(x.circuits.contains_key(&c));
    }

    /// The peer's acknowledgement of what it holds, choked.
    fn choked_ack(y: &mut Node, x: &Node, info: &Packet, now: Instant) -> Packet {
        let mut ack = first_packet(&y.receive(&x.call, &info.encode(), now));
        assert_eq!(ack.opcode, Opcode::InfoAck);
        ack.flags |= CHOKE;
        ack
    }

    /// #28: choked, JNOS drops whatever arrives and answers each try with
    /// a choked acknowledgement that takes nothing. As long as it answers,
    /// the circuit outlasts any number of retries, with a close waiting
    /// behind the data or not (the daemon bounds a closing one by what's
    /// acknowledged), and once the choke lifts what waited goes once, in
    /// order (then the close). Only what's taken counts as acknowledged.
    #[test]
    fn a_choked_peer_that_answers_keeps_its_circuit_however_long() {
        for close in [false, true] {
            let now = Instant::now();
            let (mut x, mut y) = pair();
            let c = open(&mut x, &mut y, "Q3DEF", now);
            let info = first_packet(&x.send(c, b"first", now));
            let ack = choked_ack(&mut y, &x, &info, now);
            x.receive(&y.call, &ack.encode(), now);
            assert!(x.send(c, b"one two three four", now).is_empty(), "choked");
            if close {
                assert!(x.close(c, now).is_empty(), "the close waits behind the data");
            }
            let mut t = now;
            let mut tries = 0;
            for _ in 0..x.params.retries * 4 {
                t = x.next_deadline().expect("a timer while data waits");
                let out = x.tick(t);
                assert!(
                    !out.iter().any(|o| matches!(o, Out::Closed { .. })),
                    "close {close}: ended after {tries} tries answered"
                );
                for o in &out {
                    let Out::Send { packet, .. } = o else { continue };
                    let p = Packet::decode(packet).expect("ours");
                    assert_eq!(p.payload, b"one two ", "the probe");
                    tries += 1;
                }
                // Dropped; the answer is the same choked acknowledgement.
                x.receive(&y.call, &ack.encode(), t);
            }
            assert!(tries > x.params.retries as usize + 1, "{tries} tries, all answered");
            assert_eq!(x.acked_frames(c), 1, "only the first frame was taken");

            let mut lifted = ack.clone();
            lifted.flags &= !CHOKE;
            let (mut got, mut ev) = (Vec::new(), Vec::new());
            let outs = x.receive(&y.call, &lifted.encode(), t);
            let (_, at_y, e) = run(&mut x, &mut y, outs, true, t, &mut |_| false);
            got.extend(at_y);
            ev.extend(e);
            while x.backlog(c) > 0 {
                t = x.next_deadline().expect("a timer while data waits");
                let outs = x.tick(t);
                let (_, at_y, e) = run(&mut x, &mut y, outs, true, t, &mut |_| false);
                got.extend(at_y);
                ev.extend(e);
            }
            assert_eq!(got, b"one two three four", "close {close}");
            if !close {
                assert_eq!(x.acked_frames(c), 4, "the first, and the three that waited");
            }
            // (The events are both ends'; the close here is ours.)
            let closed = Out::Closed { circuit: c, reason: "disconnected" };
            assert_eq!(ev.contains(&closed), close, "{ev:?}");
            assert_eq!(x.circuits.contains_key(&c), !close);
        }
    }

    /// A choked acknowledgement doesn't answer a Disconnect Request: a
    /// peer that sends only those still has the disconnect end in its
    /// retries.
    #[test]
    fn a_choked_answer_doesnt_hold_a_disconnect_open() {
        let now = Instant::now();
        let (mut x, mut y) = pair();
        let c = open(&mut x, &mut y, "Q3DEF", now);
        let info = first_packet(&x.send(c, b"first", now));
        let ack = choked_ack(&mut y, &x, &info, now);
        x.receive(&y.call, &ack.encode(), now);
        let disc = first_packet(&x.close(c, now));
        assert_eq!(disc.opcode, Opcode::DisconnectRequest);
        let mut ended = false;
        for _ in 0..x.params.retries + 2 {
            let t = x.next_deadline().expect("the disconnect's timer");
            if x.tick(t).iter().any(|o| matches!(o, Out::Closed { reason: "timed out", .. })) {
                ended = true;
                break;
            }
            x.receive(&y.call, &ack.encode(), t);
        }
        assert!(ended, "the retries end it");
    }

    /// F70: choked with data waiting, a circuit keeps a timer. When it fires
    /// one frame goes as a probe; if the peer takes it, the rest follows; if
    /// the peer never answers, the retries end the circuit.
    #[test]
    fn a_lost_unchoke_doesnt_stall_forever() {
        let now = Instant::now();
        let (mut x, mut y) = pair();
        let c = open(&mut x, &mut y, "Q3DEF", now);
        let sent = x.send(c, b"first", now);
        let info = first_packet(&sent);
        let mut ack = first_packet(&y.receive(&x.call, &info.encode(), now));
        ack.flags |= CHOKE;
        x.receive(&y.call, &ack.encode(), now);
        assert!(x.send(c, b"more", now).is_empty(), "choked: nothing sent");
        let due = x.next_deadline().expect("a timer while data waits");
        let probe = x.tick(due);
        assert_eq!(first_packet(&probe).payload, b"more", "one frame as a probe");
        let (_, got, _) = run(&mut x, &mut y, probe, true, due, &mut |_| false);
        assert_eq!(got, b"more", "the peer took it");
        assert_eq!(x.backlog(c), 0);

        // Choked again, and the peer is gone for good.
        let sent = x.send(c, b"x", due);
        let mut ack = first_packet(&y.receive(&x.call, &first_packet(&sent).encode(), due));
        ack.flags |= CHOKE;
        x.receive(&y.call, &ack.encode(), due);
        x.send(c, b"never", due);
        let mut t = due;
        let mut closed = false;
        for _ in 0..20 {
            let Some(d) = x.next_deadline() else { break };
            t = d.max(t);
            if x.tick(t).iter().any(|o| matches!(o, Out::Closed { reason: "timed out", .. })) {
                closed = true;
                break;
            }
        }
        assert!(closed, "the retries end it");
    }

    #[test]
    fn a_retried_call_takes_the_route_left_after_one_is_withdrawn() {
        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        let (dest, primary, backup) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"));
        let advertise = |x: &mut Node, via: &Address, quality: u8| {
            x.receive_nodes(
                via,
                &Nodes {
                    alias: "VIA".into(),
                    entries: vec![NodesEntry {
                        dest: dest.clone(),
                        alias: "DEST".into(),
                        neighbor: dest.clone(),
                        quality,
                    }],
                },
            )
        };
        advertise(&mut x, &primary, 255);
        advertise(&mut x, &backup, 240);
        let now = Instant::now();
        let (c, first) = x.connect(&a("Q5JKL"), &dest, now).unwrap();
        assert!(matches!(&first[0], Out::Send {neighbor,..} if *neighbor == primary));
        advertise(&mut x, &primary, 100);
        assert_eq!(x.route_to(&dest), Some(backup.clone()));
        let retry = x.tick(x.next_deadline().unwrap());
        let Out::Send { neighbor, packet } = &retry[0] else { panic!("{retry:?}") };
        assert_eq!(neighbor, &backup, "retried via a withdrawn route");
        let Out::Send { packet: original, .. } = &first[0] else { unreachable!() };
        assert_eq!(packet, original, "the retry must identify the same call");
        assert_eq!(x.circuits[&c].neighbor, backup);
    }

    /// N18: a call retried by another route may be answered by both: the
    /// first ack connects it, the other (same numbers) is nothing more,
    /// whichever path's comes first.
    #[test]
    fn a_call_answered_by_both_routes_connects_once() {
        let (dest, primary, backup) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"));
        for primary_first in [true, false] {
            let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
            let advertise = |x: &mut Node, via: &Address, quality: u8| {
                let entry = NodesEntry {
                    dest: dest.clone(),
                    alias: "DEST".into(),
                    neighbor: dest.clone(),
                    quality,
                };
                x.receive_nodes(via, &Nodes { alias: "VIA".into(), entries: vec![entry] })
            };
            advertise(&mut x, &primary, 255);
            advertise(&mut x, &backup, 240);
            let now = Instant::now();
            let (c, _) = x.connect(&a("Q5JKL"), &dest, now).unwrap();
            advertise(&mut x, &primary, 100);
            let retry = x.tick(x.next_deadline().unwrap());
            assert!(matches!(&retry[0], Out::Send { neighbor, .. } if *neighbor == backup));
            // The far node took the request (and its repeat) as one circuit.
            let ack = Packet {
                origin: dest.clone(),
                dest: x.call.clone(),
                ttl: 7,
                index: c,
                id: x.circuits[&c].id,
                tx: 9,
                rx: 42,
                opcode: Opcode::ConnectAck,
                flags: 0,
                payload: vec![4],
            }
            .encode();
            let (first, second) =
                if primary_first { (&primary, &backup) } else { (&backup, &primary) };
            let one = x.receive(first, &ack, now);
            assert_eq!(one, [Out::Connected { circuit: c }], "primary_first {primary_first}");
            let two = x.receive(second, &ack, now);
            assert!(two.is_empty(), "primary_first {primary_first}: a second outcome {two:?}");
            assert_eq!(x.circuits.len(), 1);
            assert_eq!(x.circuits[&c].state, CState::Connected);
        }
    }

    /// A node `dest` advertised to `x` by each of `vias`, at its quality.
    fn routes_to(x: &mut Node, dest: &Address, vias: &[(&Address, u8)]) {
        for (via, quality) in vias {
            let entry = NodesEntry {
                dest: dest.clone(),
                alias: "DEST".into(),
                neighbor: dest.clone(),
                quality: *quality,
            };
            x.receive_nodes(via, &Nodes { alias: "VIA".into(), entries: vec![entry] });
        }
    }

    /// Where each try of an unanswered call goes, the first and `n` retries.
    fn tries(x: &mut Node, dest: &Address, n: usize) -> (Circuit, Vec<Address>) {
        let (c, mut outs) = x.connect(&a("Q5JKL"), dest, Instant::now()).unwrap();
        let mut via = Vec::new();
        for i in 0..=n {
            if i > 0 {
                outs = x.tick(x.next_deadline().unwrap());
            }
            let Some(Out::Send { neighbor, packet }) = outs.first() else { panic!("{outs:?}") };
            assert_eq!(Packet::decode(packet).unwrap().opcode, Opcode::ConnectRequest);
            via.push(neighbor.clone());
        }
        (c, via)
    }

    /// #27: each try of an unanswered call goes by the next route, round
    /// again, so a first hop gone quiet holds it for one try and not until
    /// its link gives up. A neighbor taken for down is passed over while
    /// another is there; with one route, every try takes it.
    #[test]
    fn each_try_of_an_unanswered_call_goes_by_the_next_route() {
        let (dest, one, two, three) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"), a("Q5JKL-7"));
        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        routes_to(&mut x, &dest, &[(&one, 255), (&two, 240)]);
        let (_, via) = tries(&mut x, &dest, 3);
        assert_eq!(via, [one.clone(), two.clone(), one.clone(), two.clone()]);

        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        routes_to(&mut x, &dest, &[(&one, 255), (&two, 240), (&three, 230)]);
        x.set_down(&two, true);
        let (_, via) = tries(&mut x, &dest, 3);
        assert_eq!(via, [one.clone(), three.clone(), one.clone(), three.clone()], "two is down");

        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        routes_to(&mut x, &dest, &[(&one, 255)]);
        let (_, via) = tries(&mut x, &dest, 2);
        assert_eq!(via, [one.clone(), one.clone(), one], "the only route");
    }

    /// #27: an answer that comes over another of our routes to the node (an
    /// earlier try's, after a retry went the next way) takes the circuit
    /// there, a path that works; over a neighbor that isn't a route to it,
    /// the circuit stays where it was.
    #[test]
    fn an_answer_over_another_route_takes_the_circuit_there() {
        let (dest, one, two, other) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"), a("Q5JKL-7"));
        for (over, stays) in [(&one, false), (&other, true)] {
            let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
            routes_to(&mut x, &dest, &[(&one, 255), (&two, 240)]);
            let (c, via) = tries(&mut x, &dest, 1);
            assert_eq!(via, [one.clone(), two.clone()], "the retry went the second way");
            let ack = Packet {
                origin: dest.clone(),
                dest: x.call.clone(),
                ttl: 7,
                index: c,
                id: x.circuits[&c].id,
                tx: 9,
                rx: 42,
                opcode: Opcode::ConnectAck,
                flags: 0,
                payload: vec![4],
            };
            assert_eq!(
                x.receive(over, &ack.encode(), Instant::now()),
                [Out::Connected { circuit: c }]
            );
            let sent = x.send(c, b"hello", Instant::now());
            let Some(Out::Send { neighbor, .. }) = sent.first() else { panic!("{sent:?}") };
            let want = if stays { &two } else { over };
            assert_eq!(neighbor, want, "answered over {over}");
        }
    }

    #[test]
    fn pending_call_loses_its_only_route() {
        let (mut x, y) = pair();
        let (c, _) = x.connect(&a("Q3DEF"), &y.call, Instant::now()).unwrap();
        for _ in 0..Params::default().obsolescence {
            x.obsolesce();
        }
        assert!(x.route_to(&y.call).is_none());
        assert_eq!(
            x.tick(x.next_deadline().unwrap()),
            vec![Out::Closed { circuit: c, reason: "no route to that node" }]
        );
        assert!(x.next_deadline().is_none());
    }

    #[test]
    fn a_cancelled_call_answers_a_late_acceptance_and_can_redial() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let Out::Send { packet, .. } = &outs[0] else { panic!() };
        let replies = y.receive(&x.call, packet, now);
        let Out::Send { packet, .. } = &replies[0] else { panic!() };
        assert_eq!(x.close(c, now), vec![Out::Closed { circuit: c, reason: "connect cancelled" }]);
        let (next, _) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        // The late acceptance: the far end is told to let go, with its own
        // numbers, and the new call is untouched.
        let late = x.receive(&y.call, packet, now);
        let [Out::Send { neighbor, packet: disc }] = &late[..] else { panic!("{late:?}") };
        assert_eq!(neighbor, &y.call);
        assert_eq!(x.circuits[&next].state, CState::Connecting);
        assert_eq!(x.circuits.len(), 1);
        let closed = y.receive(&x.call, disc, now);
        assert!(closed.iter().any(|o| matches!(o, Out::Closed { .. })), "{closed:?}");
        assert!(y.circuits.is_empty(), "the far end let go");
        // Long after, a stray ack for it is just ignored.
        let later = now + Params::default().timeout * (Params::default().retries + 2);
        assert!(x.receive(&y.call, packet, later).is_empty());
    }

    #[test]
    fn a_late_acceptance_after_the_route_is_lost_is_let_go() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        x.params.obsolescence = 1;
        x.add_neighbor(&y.call, "QXYZ");
        let (c, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let Out::Send { packet, .. } = &req[0] else { panic!() };
        let answer = y.receive(&x.call, packet, now);
        let Out::Send { packet: ack, .. } = &answer[0] else { panic!() };
        x.obsolesce();
        let due = x.next_deadline().unwrap();
        assert_eq!(x.tick(due), vec![Out::Closed { circuit: c, reason: "no route to that node" }]);
        let late = x.receive(&y.call, ack, due + Duration::from_millis(1));
        run(&mut x, &mut y, late, true, due, &mut |_| false);
        assert!(y.circuits.is_empty(), "peer still has the accepted circuit after route loss");
    }

    #[test]
    fn a_late_acceptance_after_the_last_retry_is_let_go() {
        let (mut x, mut y) = pair();
        x.params.timeout = Duration::from_secs(5);
        x.params.retries = 1;
        let now = Instant::now();
        let (c, _) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let retry = x.tick(now + Duration::from_secs(5));
        let Out::Send { packet, .. } = &retry[0] else { panic!() };
        let answer = y.receive(&x.call, packet, now + Duration::from_secs(9));
        let Out::Send { packet: ack, .. } = &answer[0] else { panic!() };
        let end = now + Duration::from_secs(10);
        assert_eq!(x.tick(end), vec![Out::Closed { circuit: c, reason: "timed out" }]);
        let late = x.receive(&y.call, ack, end + Duration::from_millis(1));
        run(&mut x, &mut y, late, true, end, &mut |_| false);
        assert!(
            y.circuits.is_empty(),
            "peer still has the accepted circuit after retry exhaustion"
        );
    }

    #[test]
    fn a_late_acceptance_counts_only_from_the_node_called() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let Out::Send { packet, .. } = &req[0] else { panic!() };
        let answer = y.receive(&x.call, packet, now);
        let Out::Send { packet: ack, .. } = &answer[0] else { panic!() };
        x.close(c, now);
        let mut unrelated = Packet::decode(ack).unwrap();
        unrelated.origin = a("Q4GHI-7");
        let unexpected = x.receive(&y.call, &unrelated.encode(), now);
        assert!(
            !unexpected.iter().any(|o| matches!(o, Out::Send { .. })),
            "sent DISC for another origin: {unexpected:?}"
        );
        assert_eq!(first_packet(&x.receive(&y.call, ack, now)).opcode, Opcode::DisconnectRequest);
    }

    /// Stopping: a new circuit is refused (choked ack, nothing allocated),
    /// while one already open still has its repeated request answered.
    #[test]
    fn a_node_that_stops_accepting_refuses_only_new_circuits() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (_, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let Out::Send { packet: open, .. } = &req[0] else { panic!() };
        let first = y.receive(&x.call, open, now);
        assert!(first.iter().any(|o| matches!(o, Out::Incoming { .. })));
        y.stop_accepting();
        // The same request again (our ack lost): answered as before.
        let again = first_packet(&y.receive(&x.call, open, now));
        assert_eq!((again.opcode, again.flags & CHOKE), (Opcode::ConnectAck, 0));
        // A new one: refused, and nothing taken for it.
        let (c, req) = x.connect(&a("Q4GHI"), &y.call, now).unwrap();
        let Out::Send { packet: new, .. } = &req[0] else { panic!() };
        let refusal = y.receive(&x.call, new, now);
        assert_eq!(y.circuits.len(), 1);
        let Out::Send { packet: no, .. } = &refusal[0] else { panic!("{refusal:?}") };
        assert_eq!(x.receive(&y.call, no, now), [Out::Closed { circuit: c, reason: "refused" }]);
    }

    /// A Connect Ack with the call's numbers from another SSID of the node
    /// called (Q2XYZ-9 for Q2XYZ-7): not the answer, whether it accepts,
    /// refuses, or comes after the call was given up. Said, and ignored;
    /// the exact call's answer still counts.
    #[test]
    fn a_connect_ack_counts_only_from_the_exact_call() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let Out::Send { packet, .. } = &req[0] else { panic!() };
        let answer = y.receive(&x.call, packet, now);
        let Out::Send { packet: ack, .. } = &answer[0] else { panic!() };
        let other_ssid = |flags: u8| {
            let mut p = Packet::decode(ack).unwrap();
            p.origin = a("Q2XYZ-9");
            p.flags = flags;
            p.encode()
        };
        let stray = Out::StrayAck { circuit: c, from: a("Q2XYZ-9"), called: y.call.clone() };
        // Accepting, and refusing: neither, and the call goes on.
        assert_eq!(x.receive(&y.call, &other_ssid(0), now), std::slice::from_ref(&stray));
        assert_eq!(x.receive(&y.call, &other_ssid(wire::CHOKE), now), std::slice::from_ref(&stray));
        assert_eq!(x.circuits[&c].state, CState::Connecting);
        // Given up, a late one from the other SSID gets no disconnect.
        x.close(c, now);
        assert_eq!(x.receive(&y.call, &other_ssid(0), now), [stray]);
        // The exact call's late answer still does.
        assert_eq!(first_packet(&x.receive(&y.call, ack, now)).opcode, Opcode::DisconnectRequest);
    }

    /// F71: a neighbor's advertisement below the minimum quality drops its
    /// route, and the backup becomes the route and the one advertised.
    #[test]
    fn a_route_below_minimum_quality_gives_way() {
        let mut x = Node::new(a("Q1ABC-7"), "A", Params::default());
        let (d, primary, backup) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"));
        let advertise = |x: &mut Node, via: &Address, quality: u8| {
            x.receive_nodes(
                via,
                &Nodes {
                    alias: "VIA".into(),
                    entries: vec![NodesEntry {
                        dest: d.clone(),
                        alias: "DEST".into(),
                        neighbor: d.clone(),
                        quality,
                    }],
                },
            )
        };
        advertise(&mut x, &primary, 255);
        advertise(&mut x, &backup, 240);
        assert_eq!(x.route_to(&d), Some(primary.clone()));
        advertise(&mut x, &primary, 100);
        assert_eq!(x.route_to(&d), Some(backup.clone()));
        let ours = Nodes::decode(&x.nodes_broadcast()[0]).unwrap();
        let entry = ours.entries.iter().find(|e| e.dest == d).unwrap();
        assert_eq!(entry.neighbor, backup, "the backup is advertised");
        // A broadcast that leaves the destination out doesn't drop the route.
        x.receive_nodes(&backup, &Nodes { alias: "VIA".into(), entries: vec![] });
        assert_eq!(x.route_to(&d), Some(backup));
    }

    #[test]
    fn review_drain_on_close() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
        run(&mut x, &mut y, outs, true, now, &mut |_| false);
        let payload = b"0123456789abcdef-last";
        let mut events = x.send(c, payload, now);
        events.extend(x.close(c, now));
        let (_, received, _) = run(&mut x, &mut y, events, true, now, &mut |_| false);
        assert_eq!(received, payload);
    }

    fn bare(origin: &str, dest: &str, ttl: u8) -> Vec<u8> {
        Packet {
            origin: a(origin),
            dest: a(dest),
            ttl,
            index: 1,
            id: 1,
            tx: 0,
            rx: 0,
            opcode: Opcode::Info,
            flags: 0,
            payload: b"hi".to_vec(),
        }
        .encode()
    }

    /// x - y - z in a line: x reaches z through y, which passes each packet
    /// on with the TTL one less, both ways, so a circuit runs end to end.
    #[test]
    fn transit_carries_a_circuit_through_the_middle_node() {
        let p = Params { max_info: 8, window: 2, ..Default::default() };
        let mut nodes = [
            Node::new(a("Q1ABC-7"), "QABC", p.clone()),
            Node::new(a("Q2XYZ-7"), "QXYZ", p.clone()),
            Node::new(a("Q3DEF-7"), "QDEF", p.clone()),
        ];
        nodes[0].add_neighbor(&a("Q2XYZ-7"), "QXYZ");
        nodes[2].add_neighbor(&a("Q2XYZ-7"), "QXYZ");
        nodes[1].add_neighbor(&a("Q1ABC-7"), "QABC");
        nodes[1].add_neighbor(&a("Q3DEF-7"), "QDEF");
        let heard = Nodes::decode(&nodes[1].nodes_broadcast()[0]).unwrap();
        nodes[0].receive_nodes(&a("Q2XYZ-7"), &heard);
        nodes[2].receive_nodes(&a("Q2XYZ-7"), &heard);
        assert_eq!(nodes[0].route_to(&a("Q3DEF-7")), Some(a("Q2XYZ-7")));

        let now = Instant::now();
        let (c, outs) = nodes[0].connect(&a("Q4GHI"), &a("Q3DEF-7"), now).unwrap();
        let mut q: VecDeque<(Address, Out)> = outs.into_iter().map(|o| (a("Q1ABC-7"), o)).collect();
        let (mut events, mut ttl_at_z) = (Vec::new(), None);
        while let Some((from, o)) = q.pop_front() {
            let Out::Send { neighbor, packet } = o else {
                events.push(o);
                continue;
            };
            let at = nodes.iter().position(|n| n.call == neighbor).expect("a neighbor");
            if at == 2 {
                ttl_at_z = ttl_at_z.or(Some(packet[14]));
            }
            let outs = nodes[at].receive(&from, &packet, now);
            q.extend(outs.into_iter().map(|o| (neighbor.clone(), o)));
        }
        assert!(events.contains(&Out::Connected { circuit: c }), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(e, Out::Incoming { user, node, .. }
                if *user == a("Q4GHI") && *node == a("Q1ABC-7"))),
            "{events:?}"
        );
        assert_eq!(ttl_at_z, Some(p.ttl - 1), "one hop through the middle");
        assert!(nodes[1].circuits.is_empty(), "the middle node holds no circuit");
    }

    /// What isn't passed on: a TTL that has run out, a destination with no
    /// route, a route back to where it came from, and anything at all with
    /// transit off.
    #[test]
    fn transit_drops_what_it_should() {
        let mut y = Node::new(a("Q2XYZ-7"), "QXYZ", Params::default());
        y.add_neighbor(&a("Q1ABC-7"), "QABC");
        y.add_neighbor(&a("Q3DEF-7"), "QDEF");
        let now = Instant::now();
        let from_x = a("Q1ABC-7");
        let out = y.receive(&from_x, &bare("Q1ABC-7", "Q3DEF-7", 5), now);
        assert_eq!(out.len(), 1);
        let Out::Send { neighbor, packet } = &out[0] else { panic!("{out:?}") };
        assert_eq!((neighbor.clone(), packet[14]), (a("Q3DEF-7"), 4));
        assert_eq!(packet[15..], bare("Q1ABC-7", "Q3DEF-7", 5)[15..], "the rest as it came");
        assert!(y.receive(&from_x, &bare("Q1ABC-7", "Q3DEF-7", 1), now).is_empty(), "TTL");
        assert!(y.receive(&from_x, &bare("Q1ABC-7", "Q5JKL-7", 9), now).is_empty(), "no route");
        assert!(y.receive(&from_x, &bare("Q3DEF-7", "Q1ABC-7", 9), now).is_empty(), "back");
        let mut off =
            Node::new(a("Q2XYZ-7"), "QXYZ", Params { transit: false, ..Default::default() });
        off.add_neighbor(&a("Q3DEF-7"), "QDEF");
        assert!(off.receive(&from_x, &bare("Q1ABC-7", "Q3DEF-7", 5), now).is_empty(), "off");
    }

    #[test]
    fn transit_off_offers_no_route_through_it() {
        let (x, y, z) = (a("Q1ABC-7"), a("Q2XYZ-7"), a("Q3DEF-7"));
        let mut middle =
            Node::new(y.clone(), "QXYZ", Params { transit: false, ..Default::default() });
        middle.add_neighbor(&x, "QABC");
        middle.add_neighbor(&z, "QDEF");
        let mut left = Node::new(x.clone(), "QABC", Params::default());
        for info in middle.nodes_broadcast() {
            left.receive_nodes(&y, &Nodes::decode(&info).unwrap());
        }
        assert_eq!(middle.route_to(&z), Some(z.clone()));
        assert_eq!(left.route_to(&y), Some(y));
        assert!(middle.receive(&x, &bare("Q1ABC-7", "Q3DEF-7", 5), Instant::now()).is_empty());
        assert_eq!(left.route_to(&z), None, "learned a route the middle node will drop");
    }

    #[test]
    fn restore_follows_a_changed_node_filter() {
        let (x, y, z) = (a("Q1ABC-7"), a("Q2XYZ-7"), a("Q3DEF-7"));
        let broadcast = Nodes {
            alias: "QXYZ".into(),
            entries: vec![NodesEntry {
                dest: z.clone(),
                alias: "QDEF".into(),
                neighbor: a("Q5JKL-7"),
                quality: 255,
            }],
        };
        let mut before = Node::new(x.clone(), "QABC", Params::default());
        before.receive_nodes(&y, &broadcast);
        assert_eq!(before.route_to(&z), Some(y.clone()));
        let mut after = Node::new(
            x,
            "QABC",
            Params { node_filter: NodeFilter::Reject(vec![y.clone()]), ..Default::default() },
        );
        after.restore(&before.saved_routes(), 0);
        after.receive_nodes(&y, &broadcast);
        assert_eq!(after.route_to(&y), Some(y));
        assert_eq!(after.route_to(&z), None, "restored a route filtered on a cold start");
    }

    #[test]
    fn restore_follows_a_higher_minimum_quality() {
        let (x, y, z) = (a("Q1ABC-7"), a("Q2XYZ-7"), a("Q3DEF-7"));
        let mut before = Node::new(x.clone(), "QABC", Params::default());
        let broadcast = Nodes {
            alias: "QXYZ".into(),
            entries: vec![NodesEntry {
                dest: z.clone(),
                alias: "QDEF".into(),
                neighbor: a("Q5JKL-7"),
                quality: 220,
            }],
        };
        before.receive_nodes(&y, &broadcast);
        assert_eq!(before.route_to(&z), Some(y.clone()));
        let mut after = Node::new(x, "QABC", Params { min_quality: 190, ..Default::default() });
        after.restore(&before.saved_routes(), 0);
        assert_eq!(after.route_to(&y), Some(y));
        assert_eq!(after.route_to(&z), None, "restored a route below the minimum quality");
    }

    /// `netrom nodefilter`: a rejected neighbor's broadcast teaches nothing
    /// about other nodes, though the neighbor itself stays; with `accept`,
    /// only the listed neighbors' broadcasts count.
    #[test]
    fn the_node_filter_picks_whose_broadcasts_count() {
        let heard = Nodes {
            alias: "QXYZ".into(),
            entries: vec![NodesEntry {
                dest: a("Q3DEF-7"),
                alias: "QDEF".into(),
                neighbor: a("Q5JKL-7"),
                quality: 255,
            }],
        };
        let y = a("Q2XYZ-7");
        let learns = |filter: NodeFilter| {
            let mut x = Node::new(
                a("Q1ABC-7"),
                "QABC",
                Params { node_filter: filter, ..Default::default() },
            );
            x.receive_nodes(&y, &heard);
            assert!(x.table().contains_key(&y), "the neighbor itself stays");
            x.table().contains_key(&a("Q3DEF-7"))
        };
        assert!(learns(NodeFilter::None));
        assert!(!learns(NodeFilter::Reject(vec![y.clone()])));
        assert!(learns(NodeFilter::Reject(vec![a("Q5JKL-7")])));
        assert!(learns(NodeFilter::Accept(vec![y.clone()])));
        assert!(!learns(NodeFilter::Accept(vec![a("Q5JKL-7")])));
    }

    /// `netrom g8bpq`: our Connect Request carries our round-trip time, two
    /// bytes, low first; a request carrying one is answered with our TTL in
    /// the Ack. Off, or to a plain request, both stay plain.
    #[test]
    fn g8bpq_extends_connect_requests_and_acks() {
        let node = |call: &str, g8bpq: bool| {
            let p = Params {
                g8bpq,
                ttl: 9,
                timeout: std::time::Duration::from_secs(45),
                ..Default::default()
            };
            let mut n = Node::new(a(call), "Q", p);
            n.add_neighbor(&a(if call == "Q1ABC-7" { "Q2XYZ-7" } else { "Q1ABC-7" }), "Q");
            n
        };
        let payload = |outs: &[Out]| match &outs[0] {
            Out::Send { packet, .. } => Packet::decode(packet).unwrap().payload,
            other => panic!("{other:?}"),
        };
        let now = Instant::now();
        for (x_on, y_on, request_len, ack) in [
            (true, true, 17, vec![4, 9]),
            (true, false, 17, vec![4]),
            (false, true, 15, vec![4]),
            (false, false, 15, vec![4]),
        ] {
            let (mut x, mut y) = (node("Q1ABC-7", x_on), node("Q2XYZ-7", y_on));
            let (_, outs) = x.connect(&a("Q3DEF"), &a("Q2XYZ-7"), now).unwrap();
            let request = payload(&outs);
            assert_eq!(request.len(), request_len, "x {x_on}, y {y_on}");
            if x_on {
                assert_eq!(request[15..], [45, 0], "45 seconds");
            }
            let Out::Send { packet, .. } = &outs[0] else { unreachable!() };
            let answer = y.receive(&a("Q1ABC-7"), packet, now);
            assert_eq!(payload(&answer), ack, "x {x_on}, y {y_on}");
        }
    }

    /// `dest` as `via` advertises it, at `quality`.
    fn advertised(x: &mut Node, via: &Address, dest: &Address, quality: u8) {
        let entry = NodesEntry {
            dest: dest.clone(),
            alias: "DEST".into(),
            neighbor: dest.clone(),
            quality,
        };
        x.receive_nodes(via, &Nodes { alias: "VIA".into(), entries: vec![entry] });
    }

    /// The destinations in our NODES broadcast, each with the neighbor we
    /// give for it.
    fn advertising(x: &Node) -> Vec<(Address, Address)> {
        x.nodes_broadcast()
            .iter()
            .flat_map(|b| Nodes::decode(b).unwrap().entries)
            .map(|e| (e.dest, e.neighbor))
            .collect()
    }

    /// R06: a neighbor taken for down is the last choice, not gone. With
    /// another neighbor's route, that's used and advertised; with none,
    /// the down one is still tried (one neighbor, still called) but no
    /// longer advertised. Up again, it's first again.
    #[test]
    fn a_down_neighbor_is_the_last_choice() {
        let (dest, only, primary, backup) =
            (a("Q3DEF-7"), a("Q5JKL-7"), a("Q2XYZ-7"), a("Q4GHI-7"));
        let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        advertised(&mut x, &primary, &dest, 255);
        advertised(&mut x, &backup, &dest, 240);
        advertised(&mut x, &primary, &only, 255);
        assert_eq!(x.route_to(&dest), Some(primary.clone()));
        assert!(advertising(&x).contains(&(dest.clone(), primary.clone())));

        assert!(x.set_down(&primary, true));
        assert!(!x.set_down(&primary, true), "already down");
        assert!(x.is_down(&primary));
        assert_eq!(x.route_to(&dest), Some(backup.clone()), "the other neighbor's route");
        assert_eq!(x.route_to(&only), Some(primary.clone()), "no other: still tried");
        let ads = advertising(&x);
        assert!(ads.contains(&(dest.clone(), backup.clone())), "{ads:?}");
        assert!(!ads.iter().any(|(_, n)| *n == primary), "nothing through it: {ads:?}");
        assert!(!ads.iter().any(|(d, _)| *d == only), "{ads:?}");
        assert_eq!(x.table()[&dest].routes.len(), 2, "its routes are kept");

        assert!(x.set_down(&primary, false));
        assert_eq!(x.route_to(&dest), Some(primary.clone()));
        assert!(advertising(&x).contains(&(only.clone(), primary)));
    }

    /// A call's retry goes by a neighbor that isn't down, when one has a
    /// route: one taken for down by silence, with no lost link to move the
    /// call at once, is passed over at the retry.
    #[test]
    fn a_retry_passes_over_a_down_neighbor() {
        let (dest, primary, backup) = (a("Q3DEF-7"), a("Q2XYZ-7"), a("Q4GHI-7"));
        let mut x = Node::new(a("Q1ABC-7"), "QABC", Params::default());
        advertised(&mut x, &primary, &dest, 255);
        advertised(&mut x, &backup, &dest, 240);
        let (c, first) = x.connect(&a("Q5JKL"), &dest, Instant::now()).unwrap();
        assert!(matches!(&first[0], Out::Send { neighbor, .. } if *neighbor == primary));
        x.set_down(&primary, true);
        let retry = x.tick(x.next_deadline().unwrap());
        assert!(
            matches!(&retry[0], Out::Send { neighbor, .. } if *neighbor == backup),
            "{retry:?}"
        );
        assert_eq!(x.circuits[&c].neighbor, backup);
    }

    /// N16: when the link to a neighbor fails, an open circuit through it
    /// (idle: nothing outstanding, no timer) ends at once, with a
    /// disconnect sent its way; it isn't moved to another neighbor. A call
    /// not yet answered goes again at once by the other route, with the
    /// same numbers; one with no other route waits for its retry.
    #[test]
    fn a_lost_link_ends_its_circuits_and_sends_calls_another_way() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (open, outs) = x.connect(&a("Q3DEF"), &y.call.clone(), now).unwrap();
        let (_, _, ev) = run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert!(ev.contains(&Out::Connected { circuit: open }));
        assert!(x.next_deadline().is_none(), "idle: no timer would notice");

        let (far, stuck, backup) = (a("Q3DEF-7"), a("Q5JKL-7"), a("Q4GHI-7"));
        advertised(&mut x, &y.call.clone(), &far, 255);
        advertised(&mut x, &backup, &far, 240);
        advertised(&mut x, &y.call.clone(), &stuck, 255);
        let (calling, first) = x.connect(&a("Q3DEF"), &far, now).unwrap();
        let (waiting, _) = x.connect(&a("Q3DEF"), &stuck, now).unwrap();
        let Out::Send { neighbor, packet: request } = &first[0] else { panic!("{first:?}") };
        assert_eq!(neighbor, &y.call);

        let later = now + Duration::from_secs(1);
        let outs = x.neighbor_lost(&y.call.clone(), later);
        assert!(x.is_down(&y.call));
        assert!(
            outs.contains(&Out::Closed { circuit: open, reason: "link to the neighbor failed" })
        );
        let disc = outs.iter().find_map(|o| match o {
            Out::Send { neighbor, packet } if *neighbor == y.call => Packet::decode(packet),
            _ => None,
        });
        assert_eq!(disc.map(|p| p.opcode), Some(Opcode::DisconnectRequest), "{outs:?}");
        let again = outs.iter().find_map(|o| match o {
            Out::Send { neighbor, packet } if *neighbor == backup => Some(packet),
            _ => None,
        });
        assert_eq!(again, Some(request), "the same call, the other way: {outs:?}");
        assert_eq!(x.circuits[&calling].neighbor, backup);
        assert!(!x.circuits.contains_key(&open));
        assert_eq!(x.circuits[&waiting].neighbor, y.call, "no other route: left to its retry");
        assert_eq!(outs.len(), 3, "{outs:?}");
    }

    /// N21: a call refused (a choked Connect Ack) ends once. The refusal
    /// again is ignored. An acceptance after it, the far end taking a
    /// retried request that crossed the refusal, is no second outcome: it's
    /// told to let go, as for any call given up, so the far end isn't left
    /// a circuit nobody here will use.
    #[test]
    fn a_refused_call_ends_once_and_a_later_acceptance_is_let_go() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        let (c, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        y.stop_accepting();
        let no = first_packet(&y.receive(&x.call, &first_packet(&req).encode(), now));
        assert_eq!((no.opcode, no.flags & CHOKE), (Opcode::ConnectAck, CHOKE), "refused");
        // The retry goes before the refusal arrives, and the far end, able
        // again, takes it.
        let t = x.next_deadline().unwrap();
        let retry = first_packet(&x.tick(t));
        y.refusing = false;
        let yes = first_packet(&y.receive(&x.call, &retry.encode(), t));
        assert_eq!((yes.opcode, yes.flags & CHOKE), (Opcode::ConnectAck, 0), "accepted");
        assert_eq!(y.circuits.len(), 1);

        assert_eq!(
            x.receive(&y.call, &no.encode(), t),
            [Out::Closed { circuit: c, reason: "refused" }]
        );
        assert!(x.receive(&y.call, &no.encode(), t).is_empty(), "the refusal again: nothing");
        let late = x.receive(&y.call, &yes.encode(), t);
        let [Out::Send { neighbor, packet }] = &late[..] else { panic!("{late:?}") };
        let disc = Packet::decode(packet).unwrap();
        assert_eq!((neighbor, disc.opcode), (&y.call, Opcode::DisconnectRequest));
        assert_eq!((disc.index, disc.id), (yes.tx, yes.rx), "with the far end's numbers");
        run(&mut x, &mut y, late, true, t, &mut |_| false);
        assert!(y.circuits.is_empty(), "the far end let go");
        assert!(x.circuits.is_empty(), "and nothing opened here");
    }

    /// N20: an index given again, with another ID, is the new circuit's
    /// alone. What the old circuit's far end still sends with the old
    /// numbers (data, an acknowledgement, a disconnect or its answer, the
    /// Connect Ack again) leaves the new one as it was. NET/ROM names a
    /// circuit by its index and ID and nothing else, so a packet with both
    /// repeated can't be told apart on the wire; since both count on with
    /// every circuit, that takes 65,280 (256 x 255) circuits opened between
    /// the two, far longer than a packet lasts.
    #[test]
    fn a_reused_index_with_another_id_is_the_new_circuits_alone() {
        let (mut x, mut y) = pair();
        let now = Instant::now();
        x.start_circuits_at(5, 9);
        let (old, req) = x.connect(&a("Q3DEF"), &y.call, now).unwrap();
        let answer = y.receive(&x.call, &first_packet(&req).encode(), now);
        let stale_ack = first_packet(&answer);
        let (_, _, ev) = run(&mut x, &mut y, answer, false, now, &mut |_| false);
        let yc = ev
            .iter()
            .find_map(|e| if let Out::Incoming { circuit, .. } = e { Some(*circuit) } else { None })
            .unwrap();
        // The far end's data, and its acknowledgement of ours, held back.
        let stale_info = first_packet(&y.send(yc, b"old", now));
        let ours = first_packet(&x.send(old, b"q", now));
        let replies = y.receive(&x.call, &ours.encode(), now);
        let stale_info_ack = replies
            .iter()
            .find_map(|o| match o {
                Out::Send { packet, .. } => {
                    Packet::decode(packet).filter(|p| p.opcode == Opcode::InfoAck)
                }
                _ => None,
            })
            .unwrap();
        let stale = |opcode| Packet { opcode, payload: vec![], flags: 0, ..stale_info.clone() };
        let (stale_disc, stale_disc_ack) =
            (stale(Opcode::DisconnectRequest), stale(Opcode::DisconnectAck));
        let outs = x.abort(old, now);
        run(&mut x, &mut y, outs, true, now, &mut |_| false);
        assert!(x.circuits.is_empty() && y.circuits.is_empty(), "the old circuit is over");

        // The index again, with the next ID.
        x.start_circuits_at(5, 10);
        let new = open(&mut x, &mut y, "Q4GHI", now);
        assert_eq!((new, x.circuits[&new].id), (old, 10), "the same index, another ID");
        let mine = first_packet(&x.send(new, b"new", now));
        assert_eq!(x.backlog(new), 3, "the new circuit's own data, waiting");
        for p in [&stale_info, &stale_info_ack, &stale_ack, &stale_disc, &stale_disc_ack] {
            let outs = x.receive(&y.call, &p.encode(), now);
            let touched = outs.iter().any(|o| {
                matches!(o, Out::Data { circuit, .. } | Out::Closed { circuit, .. }
                    | Out::Connected { circuit } if *circuit == new)
            });
            assert!(!touched, "{:?}: {outs:?}", p.opcode);
            let c = &x.circuits[&new];
            assert_eq!(
                (c.state, c.vr, x.backlog(new)),
                (CState::Connected, 0, 3),
                "{:?}",
                p.opcode
            );
        }
        // And it carries on: its data arrives, and its far end's
        // acknowledgement counts.
        let got = y.receive(&x.call, &mine.encode(), now);
        let (at_x, at_y, _) = run(&mut x, &mut y, got, false, now, &mut |_| false);
        assert_eq!((at_x.as_slice(), at_y.as_slice()), (&b""[..], &b"new"[..]));
        assert_eq!(x.backlog(new), 0, "acknowledged by the new circuit's own far end");
    }
}
