//! The NET/ROM node: AXIP/AXUDP ports, AX.25 links, and the NET/ROM state
//! machine, driven by one task.
//!
//! The BBS is reached two ways, and both are the same mailbox session,
//! identified by the caller's link-layer callsign: an incoming NET/ROM
//! circuit, and a direct AX.25 connection (PID 0xF0, plain text), as JNOS's
//! mailbox is. A connection to the station's own call is the mailbox, and is
//! greeted as soon as the link is up. One to the node's call may be either,
//! so the caller's first data says which: NET/ROM (PID 0xCF) is the node's,
//! text starts a mailbox session. A partner that then sends its SID is
//! handed to the forwarder, exactly as over telnet. Outgoing circuits
//! (`connect = "netrom CALL-n"` in routes.toml) are opened by the forwarding
//! scheduler through [`NodeHandle`].

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ferrite_ax25::{
    Address, Control, Event, Frame, Link, PID_NETROM, PID_NONE, Params as LinkParams, State,
    Unnumbered,
};
use ferrite_axip::{Received, Transport};
use ferrite_config::{Axip, AxipKind, NetRom};
use ferrite_fwd::Forwarder;
use ferrite_mailbox::terminal::MAX_LINE;
use ferrite_mailbox::{Context, Ended, Identity, Terminal};
use ferrite_netrom::{Node, Nodes, Opcode, Out, Packet, Params as NodeParams, Route};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

/// An AX.25 link, by its two ends: (ours, theirs). Ours is the node's call
/// or the station's.
type LinkKey = (Address, Address);

/// What a terminal is on: a NET/ROM circuit, or an AX.25 link directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Chan {
    Circuit(u8),
    Link(LinkKey),
}

enum Cmd {
    Connect {
        user: Address,
        dest: Address,
        reply: oneshot::Sender<Result<RadioTerminal, String>>,
    },
    /// A direct AX.25 connection out: from `local` to `dest`, on `port`.
    ConnectAx25 {
        local: Address,
        port: String,
        dest: Address,
        reply: oneshot::Sender<Result<RadioTerminal, String>>,
    },
    /// From a terminal: `epoch` says which use of the circuit slot (or link)
    /// it belongs to, so a late command from an ended session can't reach a
    /// new one in the same place (F76).
    Send {
        chan: Chan,
        epoch: u64,
        data: Vec<u8>,
    },
    Close {
        chan: Chan,
        epoch: u64,
    },
}

/// A handle for opening circuits.
#[derive(Debug, Clone)]
pub struct NodeHandle {
    cmd: mpsc::Sender<Cmd>,
    pub call: Address,
    /// How long [`connect`](Self::connect) waits at most: the call's own
    /// tries and a margin ([`connect_wait`]).
    connect_wait: Duration,
    /// How long [`connect_ax25`](Self::connect_ax25) waits at most on each
    /// port, by name: its link's tries and a margin ([`ax25_wait`]).
    ax25_waits: Arc<[(String, Duration)]>,
}

/// What a caller waits past a call's own tries: the call's answer, its
/// refusal, or its tries running out decides, and the wait covers only a
/// node that never says.
const CONNECT_MARGIN: Duration = Duration::from_secs(30);

/// How long a NET/ROM call is waited for: as long as its own tries take
/// (`timeout` for each of `retries + 1`), and [`CONNECT_MARGIN`] more. A
/// shorter wait would cut off the last tries, the ones that go once the
/// far end, too, has given up a route gone quiet (#27).
pub(crate) fn connect_wait(timeout: Duration, retries: u32) -> Duration {
    timeout.saturating_mul(retries.saturating_add(1)).saturating_add(CONNECT_MARGIN)
}

/// How long a direct AX.25 call on a port with `params` is waited for: as
/// long as its link's tries take to give up ([`LinkParams::setup_time`]:
/// 268 s with the defaults), and [`CONNECT_MARGIN`] more. A flat two
/// minutes cut off the defaults' last four SABMs of eleven.
pub(crate) fn ax25_wait(params: &LinkParams) -> Duration {
    params.setup_time().saturating_add(CONNECT_MARGIN)
}

impl NodeHandle {
    /// Opens a circuit from `user` to the node `dest`, waiting for it to
    /// connect or for its tries to run out.
    pub async fn connect(&self, user: Address, dest: Address) -> io::Result<RadioTerminal> {
        let (reply, wait) = oneshot::channel();
        self.cmd
            .send(Cmd::Connect { user, dest, reply })
            .await
            .map_err(|_| io::Error::other("node stopped"))?;
        match tokio::time::timeout(self.connect_wait, wait).await {
            Ok(Ok(Ok(t))) => Ok(t),
            Ok(Ok(Err(e))) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(io::ErrorKind::TimedOut, "circuit didn't connect")),
        }
    }

    /// Opens a direct AX.25 connection from `local` to `dest` on the port
    /// named `port`, waiting for it to connect, or be refused, or for its
    /// link's tries to run out.
    pub async fn connect_ax25(
        &self,
        local: Address,
        port: &str,
        dest: Address,
    ) -> io::Result<RadioTerminal> {
        let (reply, wait) = oneshot::channel();
        let most = self.ax25_wait_on(port);
        let port = port.to_string();
        self.cmd
            .send(Cmd::ConnectAx25 { local, port, dest, reply })
            .await
            .map_err(|_| io::Error::other("node stopped"))?;
        match tokio::time::timeout(most, wait).await {
            Ok(Ok(Ok(t))) => Ok(t),
            Ok(Ok(Err(e))) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(io::ErrorKind::TimedOut, "link didn't connect")),
        }
    }

    /// How long a direct call on `port` is waited for ([`ax25_wait`]). A
    /// port that isn't there is refused at once; it's given the longest.
    fn ax25_wait_on(&self, port: &str) -> Duration {
        let waits = self.ax25_waits.iter();
        let named = waits.clone().find(|(p, _)| p.eq_ignore_ascii_case(port));
        named
            .or_else(|| waits.max_by_key(|(_, w)| *w))
            .map_or_else(|| ax25_wait(&LinkParams::default()), |(_, w)| *w)
    }
}

/// The far end of a connection that a [`fake_node`] answered, for other
/// modules' tests.
#[cfg(test)]
pub(crate) struct FarEnd {
    /// How it was reached: `ax25 PORT CALL` or `netrom CALL`.
    pub how: String,
    says: mpsc::UnboundedSender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    /// What the near end wrote, piece by piece.
    pub heard: mpsc::UnboundedReceiver<Vec<u8>>,
}

#[cfg(test)]
impl FarEnd {
    /// Sends `text` to the near end.
    pub fn say(&self, text: &str) {
        self.queued.fetch_add(text.len(), Ordering::Relaxed);
        self.says.send(text.as_bytes().to_vec()).unwrap();
    }
}

/// A node with no ports, for other modules' tests: it answers every
/// connect, NET/ROM or AX.25, at once, and hands the test its far end.
#[cfg(test)]
pub(crate) fn fake_node(call: Address) -> (NodeHandle, mpsc::UnboundedReceiver<FarEnd>) {
    let (cmd, mut cmds) = mpsc::channel(32);
    let (ends_tx, ends) = mpsc::unbounded_channel();
    let handle = NodeHandle {
        cmd: cmd.clone(),
        call,
        connect_wait: Duration::from_secs(120),
        ax25_waits: Arc::from([]),
    };
    tokio::spawn(async move {
        let mut open: HashMap<u64, (mpsc::UnboundedSender<Vec<u8>>, Arc<Semaphore>)> =
            HashMap::new();
        let mut epoch = 0;
        while let Some(c) = cmds.recv().await {
            let (how, chan, reply) = match c {
                Cmd::Connect { dest, reply, .. } => {
                    (format!("netrom {dest}"), Chan::Circuit(1), reply)
                }
                Cmd::ConnectAx25 { local, port, dest, reply } => {
                    (format!("ax25 {port} {dest}"), Chan::Link((local, dest)), reply)
                }
                Cmd::Send { epoch, data, .. } => {
                    if let Some((heard, credit)) = open.get(&epoch) {
                        credit.add_permits(data.len());
                        let _ = heard.send(data);
                    }
                    continue;
                }
                Cmd::Close { epoch, .. } => {
                    open.remove(&epoch);
                    continue;
                }
            };
            epoch += 1;
            let (says, rx) = mpsc::unbounded_channel();
            let (heard, heard_rx) = mpsc::unbounded_channel();
            let credit = Arc::new(Semaphore::new(OUTPUT_ALLOWANCE));
            let queued = Arc::new(AtomicUsize::new(0));
            open.insert(epoch, (heard, credit.clone()));
            let t = RadioTerminal {
                chan,
                epoch,
                rx,
                cmd: cmd.clone(),
                buf: Vec::new(),
                after_cr: false,
                cut: None,
                peer: how.clone(),
                queued: queued.clone(),
                credit,
            };
            if reply.send(Ok(t)).is_ok() {
                let _ = ends_tx.send(FarEnd { how, says, queued, heard: heard_rx });
            }
        }
    });
    (handle, ends)
}

/// For tests elsewhere in the crate: a node (Q1ABC-7) that really runs,
/// with one AXUDP port to `neighbor`, whose end of it is the returned
/// [`TestNeighbor`]. Its NET/ROM timer is a second, with one retry, so a
/// call nobody answers is given up within seconds. Stopped by the sender;
/// the task is the radio running.
#[cfg(test)]
pub(crate) async fn test_radio(
    neighbor: &str,
    mailbox: Arc<Context>,
    fwd: Arc<Forwarder>,
    registry: Arc<crate::registry::Registry>,
) -> (NodeHandle, TestNeighbor, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    test_radio_with_port(neighbor, mailbox, fwd, registry, false).await
}

/// [`test_radio`], and with `quick_link` its port's T1 is a second with
/// one retry, so a direct call nobody answers is given up in 3 seconds
/// (the SABM, its retry a second later, and then the backoff's 2), and a
/// late answer to it is told to let go for 2 seconds after (two T1s).
#[cfg(test)]
pub(crate) async fn test_radio_with_port(
    neighbor: &str,
    mailbox: Arc<Context>,
    fwd: Arc<Forwarder>,
    registry: Arc<crate::registry::Registry>,
    quick_link: bool,
) -> (NodeHandle, TestNeighbor, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let cfg: NetRom =
        toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'\ntimeout_seconds = 1\nretries = 1")
            .unwrap();
    let port: Axip = toml::from_str(&format!(
        "name = 'TO-NEIGHBOR'\nkind = 'udp'\nbind = '127.0.0.1:0'\npeer = '{}'\n\
         neighbor = '{neighbor}'",
        socket.local_addr().unwrap()
    ))
    .unwrap();
    let resolver: Resolver =
        Arc::new(|_, _| Box::pin(async { Err(io::Error::other("no lookups in tests")) }));
    let port = if quick_link { Axip { t1_ms: 1000, retries: 1, ..port } } else { port };
    let (stop, rx) = watch::channel(false);
    let (handle, radio) =
        start_with(resolver, &cfg, &[port], None, mailbox, fwd, registry, rx).await.unwrap();
    let task = tokio::spawn(radio);
    let (node, call) = (Address::parse("Q1ABC-7").unwrap(), Address::parse(neighbor).unwrap());
    (handle, TestNeighbor { socket, at: None, node, call, ns: 0, nr: 0 }, stop, task)
}

/// The neighbor's end of [`test_radio`]'s port: it takes the node's link
/// when asked, acknowledges every I frame, and sends NET/ROM packets.
#[cfg(test)]
pub(crate) struct TestNeighbor {
    socket: tokio::net::UdpSocket,
    /// Where the node's frames come from, once one has.
    at: Option<SocketAddr>,
    pub(crate) node: Address,
    pub(crate) call: Address,
    ns: u8,
    nr: u8,
}

#[cfg(test)]
impl TestNeighbor {
    /// Waits (up to 4 seconds) for the station's next frame to this
    /// neighbor, a direct AX.25 call's, and checks it's `kind`, polled.
    /// What the neighbor says from then on goes to the station's call
    /// (Q1ABC), not the node's: a direct call is the station's.
    pub(crate) async fn expect_direct(&mut self, kind: Unnumbered) {
        let mut buf = [0u8; 2048];
        let local = Address::parse("Q1ABC").unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let (n, from) = self.socket.recv_from(&mut buf).await.unwrap();
                let f = Frame::decode_with_fcs(&buf[..n]).unwrap();
                if f.source == local && f.dest == self.call {
                    assert_eq!(f.control, Control::U { kind, pf: true });
                    self.at = Some(from);
                    self.node = local;
                    break;
                }
            }
        })
        .await
        .expect("the expected direct AX.25 frame");
    }

    /// Answers the station's direct call with `kind`, a response, final.
    pub(crate) async fn reply_direct(&self, kind: Unnumbered) {
        let f = Frame {
            dest: self.node.clone(),
            source: self.call.clone(),
            digis: vec![],
            command: false,
            control: Control::U { kind, pf: true },
            pid: None,
            info: vec![],
        };
        self.socket.send_to(&f.encode_with_fcs(), self.at.unwrap()).await.unwrap();
    }

    /// The next NET/ROM packet the node sends within `within`, if one comes.
    pub(crate) async fn next(&mut self, within: Duration) -> Option<Packet> {
        let until = tokio::time::Instant::now() + within;
        let mut buf = [0u8; 2048];
        loop {
            let got = tokio::time::timeout_at(until, self.socket.recv_from(&mut buf)).await;
            let (n, from) = got.ok()?.ok()?;
            self.at = Some(from);
            let Ok(f) = Frame::decode_with_fcs(&buf[..n]) else { continue };
            let ua = Control::U { kind: Unnumbered::Ua, pf: true };
            match f.control {
                Control::U { kind: Unnumbered::Sabm, .. } => {
                    (self.ns, self.nr) = (0, 0);
                    self.say(ua, None, &[]).await;
                }
                Control::U { kind: Unnumbered::Disc, .. } => self.say(ua, None, &[]).await,
                Control::I { ns, .. } => {
                    self.nr = (ns + 1) % 8;
                    let kind = ferrite_ax25::Supervisory::Rr;
                    self.say(Control::S { kind, nr: self.nr, pf: false }, None, &[]).await;
                    if f.pid == Some(PID_NETROM)
                        && let Some(p) = Packet::decode(&f.info)
                    {
                        return Some(p);
                    }
                }
                _ => {}
            }
        }
    }

    /// Sends `p` to the node, over the link.
    pub(crate) async fn send(&mut self, p: &Packet) {
        let i = Control::I { ns: self.ns, nr: self.nr, poll: false };
        self.ns = (self.ns + 1) % 8;
        self.say(i, Some(PID_NETROM), &p.encode()).await;
    }

    async fn say(&self, control: Control, pid: Option<u8>, info: &[u8]) {
        let f = Frame {
            dest: self.node.clone(),
            source: self.call.clone(),
            digis: vec![],
            command: true,
            control,
            pid,
            info: info.to_vec(),
        };
        let at = self.at.expect("the node has sent something");
        self.socket.send_to(&f.encode_with_fcs(), at).await.unwrap();
    }
}

/// A terminal's bytes, both ways, for `C`.
fn onward_link(mut radio: RadioTerminal) -> ferrite_mailbox::OnwardLink {
    let (from_tx, from) = mpsc::channel::<Vec<u8>>(32);
    let (to, mut to_rx) = mpsc::channel::<ferrite_mailbox::onward::RelayLine>(32);
    tokio::spawn(async move {
        // Each way on its own: a write waiting for the allowance (a far end
        // that has stopped taking data) holds up neither what the far end
        // sends nor the mailbox letting go, which ends both.
        let (chan, epoch) = (radio.chan.clone(), radio.epoch);
        let (cmd, credit) = (radio.cmd.clone(), radio.credit.clone());
        let receiving = async {
            while let Some(data) = radio.recv_any().await {
                if from_tx.send(data).await.is_err() {
                    break;
                }
            }
        };
        let sending = async {
            while let Some(data) = to_rx.recv().await {
                if RadioTerminal::send_via(&cmd, &credit, &chan, epoch, &data.bytes).await.is_err()
                {
                    break;
                }
            }
        };
        tokio::select! {
            () = receiving => {}
            () = sending => {}
            () = from_tx.closed() => {}
        }
        // Dropping the terminal closes the circuit (or link), behind what it
        // has sent (a write given up sends what it had room for).
    });
    ferrite_mailbox::OnwardLink { from, to }
}

/// A NET/ROM circuit, or a direct AX.25 connection's text, as a mailbox
/// terminal. Packet radio text uses CR line endings; CR, LF, and CR LF all
/// end a line on input. Both are binary-clean, so a partner's SID can agree
/// on B1; what's written is split into packets at the link's (or the
/// circuit's) size.
#[derive(Debug)]
pub struct RadioTerminal {
    chan: Chan,
    /// Which use of the circuit slot this is.
    epoch: u64,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    cmd: mpsc::Sender<Cmd>,
    buf: Vec<u8>,
    /// The last line ended in a CR at the end of what had arrived: an LF
    /// that starts the next packet belongs to it (F72).
    after_cr: bool,
    /// A line that went past [`MAX_LINE`]: its first `MAX_LINE` bytes, kept
    /// while the rest of it is dropped up to its line ending, so the rest
    /// never becomes a line of its own (a command nobody typed).
    cut: Option<Vec<u8>>,
    peer: String,
    /// Bytes received for all circuits and not yet read: shared with the
    /// driver, which sets the links busy when it grows too large.
    queued: Arc<AtomicUsize>,
    /// What this terminal may still write before the far end has taken
    /// some ([`OUTPUT_ALLOWANCE`]): the driver gives it back as the link or
    /// circuit's data is acknowledged, and closes it when the connection
    /// ends.
    credit: Arc<Semaphore>,
}

impl RadioTerminal {
    async fn recv(&mut self) -> Option<Vec<u8>> {
        let data = self.rx.recv().await?;
        self.queued.fetch_sub(data.len(), Ordering::Relaxed);
        Some(data)
    }

    /// Whatever has arrived: bytes a line read left over first, then the
    /// next packet's. `None` once the circuit has closed.
    async fn recv_any(&mut self) -> Option<Vec<u8>> {
        if !self.buf.is_empty() {
            return Some(std::mem::take(&mut self.buf));
        }
        self.recv().await
    }
}

/// `C` at the BBS prompt: a circuit from the user's call to a node, as bytes
/// each way. The circuit closes when either side lets go.
impl ferrite_mailbox::Onward for NodeHandle {
    fn connect(&self, user: &str, dest: &str) -> ferrite_mailbox::onward::Connecting<'_> {
        let (user, dest) = (Address::parse(user), Address::parse(dest));
        Box::pin(async move {
            let user = user.ok_or_else(|| io::Error::other("not a callsign"))?;
            let dest = dest.ok_or_else(|| io::Error::other("not a node's call or alias"))?;
            Ok(onward_link(NodeHandle::connect(self, user, dest).await?))
        })
    }

    /// `C port call`: from the user's call, straight to `dest` on `port`.
    fn connect_on(
        &self,
        user: &str,
        port: &str,
        dest: &str,
    ) -> ferrite_mailbox::onward::Connecting<'_> {
        let (user, dest, port) = (Address::parse(user), Address::parse(dest), port.to_string());
        Box::pin(async move {
            let user = user.ok_or_else(|| io::Error::other("not a callsign"))?;
            let dest = dest.ok_or_else(|| io::Error::other("not a callsign"))?;
            Ok(onward_link(NodeHandle::connect_ax25(self, user, &port, dest).await?))
        })
    }
}

impl RadioTerminal {
    /// Writes `data` as the far end takes it: in pieces of at most
    /// [`WRITE_CHUNK`], each waiting until this terminal's allowance has
    /// room for it. A writer faster than the link waits here, not with its
    /// data queued in the node.
    async fn send(&self, data: Vec<u8>) -> io::Result<()> {
        Self::send_via(&self.cmd, &self.credit, &self.chan, self.epoch, &data).await
    }

    /// [`send`](Self::send), from a terminal's parts: its command queue,
    /// allowance, connection, and epoch.
    async fn send_via(
        cmd: &mpsc::Sender<Cmd>,
        credit: &Semaphore,
        chan: &Chan,
        epoch: u64,
        data: &[u8],
    ) -> io::Result<()> {
        for piece in data.chunks(WRITE_CHUNK) {
            let room = credit
                .acquire_many(piece.len() as u32)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the connection ended"))?;
            cmd.send(Cmd::Send { chan: chan.clone(), epoch, data: piece.to_vec() })
                .await
                .map_err(|_| io::Error::other("node stopped"))?;
            // The driver has it, and counts it until it's acknowledged.
            room.forget();
        }
        Ok(())
    }
}

impl Drop for RadioTerminal {
    fn drop(&mut self) {
        // No further deliveries may be counted after we drain the receiver.
        self.rx.close();
        while let Ok(data) = self.rx.try_recv() {
            self.queued.fetch_sub(data.len(), Ordering::Relaxed);
        }
        // The close goes behind this terminal's last writes, even when the
        // queue is full: it waits its turn rather than being dropped (F73).
        // (The driver also closes a circuit whose terminal has gone.)
        let close = Cmd::Close { chan: self.chan.clone(), epoch: self.epoch };
        match self.cmd.try_send(close) {
            Err(mpsc::error::TrySendError::Full(close)) => {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let cmd = self.cmd.clone();
                    rt.spawn(async move {
                        let _ = cmd.send(close).await;
                    });
                }
            }
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

impl RadioTerminal {
    /// A line cut to [`MAX_LINE`], said in the log, as telnet does.
    fn cut_short(&self, line: Vec<u8>) -> Vec<u8> {
        match self.chan {
            Chan::Circuit(_) => tracing::warn!(
                event = "netrom.line_cut_short", peer = %self.peer, max_bytes = MAX_LINE,
                "netrom: line cut short",
            ),
            Chan::Link(_) => tracing::warn!(
                event = "ax25.line_cut_short", peer = %self.peer, max_bytes = MAX_LINE,
                "ax25: line cut short",
            ),
        }
        line
    }
}

impl Terminal for RadioTerminal {
    async fn read_line(&mut self) -> io::Result<Option<String>> {
        Ok(self.read_line_bytes().await?.map(|b| match String::from_utf8(b) {
            Ok(s) => s,
            Err(e) => e.into_bytes().iter().map(|&c| char::from(c)).collect(),
        }))
    }

    async fn read_line_bytes(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            // The LF of a CR LF split across packets ends nothing.
            if self.after_cr && !self.buf.is_empty() {
                self.after_cr = false;
                if self.buf[0] == b'\n' {
                    self.buf.remove(0);
                }
            }
            if let Some(i) = self.buf.iter().position(|&b| b == b'\r' || b == b'\n') {
                let line = match self.cut.take() {
                    Some(kept) => self.cut_short(kept),
                    None if i > MAX_LINE => self.cut_short(self.buf[..MAX_LINE].to_vec()),
                    None => self.buf[..i].to_vec(),
                };
                let mut end = i + 1;
                if self.buf[i] == b'\r' {
                    match self.buf.get(end) {
                        Some(b'\n') => end += 1,
                        // A CR that ends what has arrived: answer now (a bare
                        // CR ends a line), and drop an LF if one comes next.
                        None => self.after_cr = true,
                        Some(_) => {}
                    }
                }
                self.buf.drain(..end);
                return Ok(Some(line));
            }
            // No line ending yet: a line past the limit keeps its start and
            // drops the rest as it comes.
            if self.cut.is_some() {
                self.buf.clear();
            } else if self.buf.len() > MAX_LINE {
                self.cut = Some(self.buf[..MAX_LINE].to_vec());
                self.buf.clear();
            }
            match self.recv().await {
                Some(data) => self.buf.extend(data),
                None => {
                    let last = self.cut.take().unwrap_or_else(|| std::mem::take(&mut self.buf));
                    return Ok((!last.is_empty()).then_some(last));
                }
            }
        }
    }

    async fn write_text(&mut self, text: &str) -> io::Result<()> {
        self.send(text.replace('\n', "\r").into_bytes()).await
    }

    async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                out.push(b'\r');
                i += 2;
            } else {
                out.push(if bytes[i] == b'\n' { b'\r' } else { bytes[i] });
                i += 1;
            }
        }
        self.send(out).await
    }

    fn binary(&self) -> bool {
        true
    }

    /// No paging by default over the air: each pause costs a round trip.
    fn default_page_lines(&self) -> u16 {
        0
    }

    async fn read_bytes(&mut self, n: usize) -> io::Result<Option<Vec<u8>>> {
        // Binary data is taken exactly, an LF after the last line included.
        self.after_cr = false;
        while self.buf.len() < n {
            match self.recv().await {
                Some(data) => self.buf.extend(data),
                None => return Ok(None),
            }
        }
        Ok(Some(self.buf.drain(..n).collect()))
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.send(bytes.to_vec()).await
    }

    fn peer(&self) -> String {
        self.peer.clone()
    }
}

/// Frames through one port since the start, and their payload bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PortCount {
    frames_in: u64,
    frames_out: u64,
    bytes_in: u64,
    bytes_out: u64,
}

struct Driver {
    node: Node,
    neighbors: Vec<(Address, String)>,
    /// Each port: its socket (shared by the ports on one local address) and
    /// its peer.
    ports: Vec<Port>,
    /// Where a port's lookup of its peer's name reports ([`Port::lookup`]).
    resolved: mpsc::UnboundedSender<(usize, io::Result<SocketAddr>)>,
    /// How a name is looked up: the system's ([`look_up`]), or a test's.
    resolver: Resolver,
    /// When each configured neighbor was last heard, any frame, or when
    /// the node started: one silent for [`Driver::silence`] is taken for
    /// down ([`Node::set_down`]).
    alive: HashMap<Address, Instant>,
    /// Routes through a neighbor not heard for this long would have aged
    /// out (`obsolescence` broadcasts): a configured neighbor (whose own
    /// route is kept) silent that long is taken for down.
    silence: Duration,
    /// Which port reaches each NET/ROM neighbor: the configured ones, and
    /// any other heard sending NODES (on the port it was first heard on).
    /// Not other stations: a direct link has its own port, `link_port`.
    port_of: HashMap<Address, usize>,
    links: HashMap<LinkKey, Link>,
    /// The port each link is on, for as long as it lasts: its replies,
    /// data, resends, and disconnect all go there, and frames for it from
    /// another port are not its.
    link_port: HashMap<LinkKey, usize>,
    /// Each port's link settings, by port: every link on it uses them.
    port_params: Vec<LinkParams>,
    /// The calls a direct AX.25 connection to is the mailbox, greeted at
    /// once: the station's own, and `[netrom] mailbox_calls` (JNOS's BBS
    /// call and alias). Never the node's.
    mailbox_calls: Vec<Address>,
    /// Each circuit with a terminal: where its data goes, and the generation
    /// of that terminal (F76).
    circuits: HashMap<u8, (mpsc::UnboundedSender<Vec<u8>>, u64)>,
    /// Each link with a direct mailbox session, the same way.
    direct: HashMap<LinkKey, (mpsc::UnboundedSender<Vec<u8>>, u64)>,
    /// Links that have carried NET/ROM: a mailbox session ending on one
    /// leaves it up.
    netrom_links: HashSet<LinkKey>,
    /// Links to disconnect once what's been sent on them is acknowledged
    /// (their session's last words).
    closing: HashSet<LinkKey>,
    /// Terminals seen gone without their close yet, and since when: closed
    /// for them after [`ABANDON_GRACE`].
    abandoned: HashMap<Chan, Instant>,
    next_epoch: u64,
    connecting: HashMap<u8, (oneshot::Sender<Result<RadioTerminal, String>>, RadioTerminal)>,
    /// Direct AX.25 connections out, waiting for their link.
    connecting_links:
        HashMap<LinkKey, (oneshot::Sender<Result<RadioTerminal, String>>, RadioTerminal)>,
    cmd_tx: mpsc::Sender<Cmd>,
    mailbox: Arc<Context>,
    fwd: Arc<Forwarder>,
    registry: Arc<crate::registry::Registry>,
    port_names: Vec<String>,
    /// Frames through each port, by port: published with the links, and
    /// sampled for the web's charts.
    counters: std::sync::Mutex<Vec<PortCount>>,
    /// When a NODES poll was last answered, to answer at most once a minute.
    poll_answered: Option<tokio::time::Instant>,
    /// When each configured neighbor was last heard: any frame, and NODES.
    heard: HashMap<Address, Heard>,
    /// Bytes delivered to circuits and not yet read by their sessions.
    queued: Arc<AtomicUsize>,
    /// The links are set busy (RNR) because `queued` passed [`BUSY_HIGH`].
    busy: bool,
    /// Where the node table is kept across restarts ([`ROUTES_FILE`]).
    routes_file: Option<std::path::PathBuf>,
    /// Between scheduled NODES broadcasts: what a restart's downtime is
    /// counted in, to age the routes it restores.
    every: Duration,
    /// "Mail for:" beacons, if they're on.
    mail_for: Option<MailFor>,
    /// `[netrom] ttylink_call`: direct connections to it leave the sysop a
    /// message.
    ttylink_call: Option<Address>,
    /// `[netrom] convers_call`: direct connections to it go into chat.
    convers_call: Option<Address>,
    /// Every station heard, by port: when last, and how many frames (the
    /// BBS's `JHEARD`). At most [`HEARD_PER_PORT`] a port; the longest
    /// unheard go first.
    heard_calls: HashMap<(usize, Address), (i64, u64)>,
    /// AX.25 links out given up before their UA came (a `C` or forwarding
    /// connect whose caller stopped waiting, or a NET/ROM transport no call
    /// needs any more), by their calls and port: until when a late UA there
    /// is still the SABM's answer. AX.25 2.2 (figure C4.2) requeues a
    /// disconnect asked for while awaiting connection, to be done once
    /// connected: so a late UA brings the link up only to disconnect it.
    cancelled_links: HashMap<(LinkKey, usize), Instant>,
    /// Those links, brought up by a late UA and disconnecting: apart from
    /// `links`, since a new link between the same calls may be on another
    /// port meanwhile. Frames from their port are theirs; nothing on them
    /// reaches a session.
    releasing: HashMap<(LinkKey, usize), Link>,
    /// NET/ROM packets for a link that's disconnecting on its port (a
    /// late answer's, or one ending normally): held here, not in the
    /// retiring link, until its release is done, then sent on a new link.
    waiting: HashMap<(LinkKey, usize), Vec<Vec<u8>>>,
    /// Stopping: nothing new is admitted (links, circuits, sessions), while
    /// what's open winds down.
    stopping: bool,
    /// Each link in `closing` with data still to go: its acknowledged-frame
    /// count when last seen to move, and since when ([`DRAIN_STALL`]).
    draining: HashMap<LinkKey, (u64, Instant)>,
    /// The same for each NET/ROM circuit closing with data still to go.
    draining_circuits: HashMap<u8, (u64, Instant)>,
    /// Each terminal's output allowance ([`OUTPUT_ALLOWANCE`]), by where it
    /// writes: what it has written that's still to be acknowledged.
    credits: HashMap<Chan, Credit>,
}

/// One AXIP port: its socket (shared by the ports on one local address),
/// its peer, and for a peer named by DNS, its lookups.
#[derive(Debug, Clone)]
struct Port {
    transport: Arc<Transport>,
    /// Its socket's local end.
    shared: Shared,
    /// Where its frames go and are taken from: `None` while a name hasn't
    /// resolved.
    peer: Option<SocketAddr>,
    /// The ports on this socket by peer, which its reader goes by.
    by_peer: Arc<std::sync::RwLock<HashMap<SocketAddr, usize>>>,
    lookup: Option<Lookup>,
}

#[cfg(test)]
impl Shared {
    /// A transport's, from the address it's on.
    fn of(t: &Transport) -> Self {
        let local = t.local_addr().expect("a local address");
        match t {
            Transport::RawIp { .. } => Self::Raw(Some(local.ip())),
            Transport::Udp { .. } => Self::Udp(local),
        }
    }
}

impl Port {
    /// A port with a fixed peer, given by address.
    #[cfg(test)]
    fn fixed(transport: Arc<Transport>, peer: SocketAddr) -> Self {
        let shared = Shared::of(&transport);
        Self { transport, shared, peer: Some(peer), by_peer: Default::default(), lookup: None }
    }
}

/// A peer given by name (`host` for raw IP, `host:port` for UDP): looked
/// up again every [`LOOKUP_EVERY`], at once when the link to it fails, and
/// every [`LOOKUP_RETRY`] while the name doesn't resolve, so a peer on
/// dynamic DNS is followed when its address moves. Each lookup is the
/// system's (`getaddrinfo`, as everything else here), and until one
/// succeeds the last address found stays in use.
#[derive(Debug, Clone)]
struct Lookup {
    name: String,
    /// The socket's family: an address of the other can't be sent to.
    v4: bool,
    /// Raw IP: the name has no port, and the address found is keyed by its
    /// IP alone ([`resolve`]).
    raw: bool,
    due: Instant,
    running: bool,
    /// The last lookup failed (said once, when it starts failing).
    failing: bool,
}

/// How often a peer's name is looked up again.
const LOOKUP_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often, while it doesn't resolve.
const LOOKUP_RETRY: Duration = Duration::from_secs(30);
/// How long one lookup may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Looks up a `host:port` name for an address of the family wanted (IPv4
/// if true).
type Resolver = Arc<
    dyn Fn(String, bool) -> std::pin::Pin<Box<dyn Future<Output = io::Result<SocketAddr>> + Send>>
        + Send
        + Sync,
>;

/// `name` looked up by `resolver`. Raw IP has no ports: its name is a
/// host alone, asked for as `host:0`, and the address found has port 0,
/// as raw peers are keyed ([`Shared::peer_key`]).
fn resolve(
    resolver: &Resolver,
    name: &str,
    v4: bool,
    raw: bool,
) -> std::pin::Pin<Box<dyn Future<Output = io::Result<SocketAddr>> + Send>> {
    if !raw {
        return resolver(name.to_string(), v4);
    }
    let found = resolver(format!("{name}:0"), v4);
    Box::pin(async move { found.await.map(|a| SocketAddr::new(a.ip(), 0)) })
}

/// The system's lookups ([`look_up`]).
fn system_resolver() -> Resolver {
    Arc::new(|name, v4| Box::pin(async move { look_up(&name, v4).await }))
}

/// `name` (`host:port`) looked up by the system: its first address of the
/// family wanted.
async fn look_up(name: &str, v4: bool) -> io::Result<SocketAddr> {
    let found = tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host(name))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "lookup timed out"))??;
    let mut found = found.peekable();
    if found.peek().is_none() {
        return Err(io::Error::other("no addresses"));
    }
    found
        .find(|a| a.is_ipv4() == v4)
        .ok_or_else(|| io::Error::other(if v4 { "no IPv4 address" } else { "no IPv6 address" }))
}

/// What an ended session keeps, and where: in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kept {
    /// A link disconnecting once its last data is acknowledged: all of it
    /// is the session's.
    Draining(LinkKey, usize),
    /// A link that stays up after its session (it carries NET/ROM too):
    /// only its text (PID 0xF0) is the session's.
    Shared(LinkKey, usize),
    /// A circuit closing once its last data is acknowledged.
    Circuit(u8, usize),
}

impl Kept {
    fn bytes(&self) -> usize {
        match self {
            Kept::Draining(_, n) | Kept::Shared(_, n) | Kept::Circuit(_, n) => *n,
        }
    }
}

/// A terminal's output allowance, as the driver keeps it. Dropped (the
/// terminal gone, or its connection ended), it's closed: a writer waiting
/// on it is told the connection ended.
struct Credit {
    room: Arc<Semaphore>,
    epoch: u64,
    /// Written and not yet acknowledged.
    owed: usize,
}

impl Drop for Credit {
    fn drop(&mut self) {
        self.room.close();
    }
}

/// What a session answers with: the mailbox, the ttylink call's message
/// for the sysop, or the convers call's chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Mailbox,
    Ttylink,
    Conference,
}

/// How many stations the heard list keeps for each port.
const HEARD_PER_PORT: usize = 100;

/// JNOS's `mbox mailfor`: every `every`, a UI frame to `MAIL` on each of
/// `ports`, from the station's call, saying `Mail for: ` and the mailboxes
/// with unread mail, lower case, a space between (as stock JNOS 2.0r-rc
/// sends it, seen 2026-12-27). None goes out while nobody has mail.
#[derive(Debug)]
struct MailFor {
    every: Duration,
    ports: Vec<usize>,
    exclude: Vec<String>,
    source: Address,
}

/// What a "Mail for:" frame says, split so each fits in a frame of
/// `room` bytes.
fn mail_for_texts(mailboxes: &[String], room: usize) -> Vec<String> {
    const HEAD: &str = "Mail for:";
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::from(HEAD);
    for m in mailboxes {
        if cur.len() + 1 + m.len() > room && cur.len() > HEAD.len() {
            out.push(std::mem::replace(&mut cur, String::from(HEAD)));
        }
        cur.push(' ');
        cur.push_str(m);
    }
    if cur.len() > HEAD.len() {
        out.push(cur);
    }
    out
}

/// A backstop, not routine flow control (NET/ROM chokes per circuit): when
/// sessions fall this far behind, the links say RNR until they catch up to
/// [`BUSY_LOW`]. RNR stops every circuit on a link at once.
/// When a neighbor was last heard from, for `status`.
#[derive(Debug, Clone, Copy, Default)]
struct Heard {
    frame: Option<jiff::Timestamp>,
    nodes: Option<jiff::Timestamp>,
}

const BUSY_HIGH: usize = 256 * 1024;
const BUSY_LOW: usize = 64 * 1024;

/// The node table across restarts, in the data directory: `saved <unix
/// seconds>`, then a route a line, `dest alias neighbor quality
/// obsolescence` (alias `-` when there's none).
pub const ROUTES_FILE: &str = "netrom-routes.txt";

/// How often the table is saved (JNOS's `at ... "netrom save"` ran every 20
/// minutes); it's saved at shutdown too.
const SAVE_EVERY: Duration = Duration::from_secs(20 * 60);

/// A saved route: its destination, the destination's alias, and the route.
type SavedRoute = (Address, String, Route);

/// The routes file's text.
fn routes_text(routes: &[SavedRoute], saved_at: i64, port_quality: u8) -> String {
    let mut out = format!(
        "# ferrite-bbs NET/ROM routes, read at the next start (aged by the time it was down)\n\
         saved {saved_at}\n\
         port_quality {port_quality}\n"
    );
    for (dest, alias, r) in routes {
        let alias = if alias.is_empty() { "-" } else { alias };
        out.push_str(&format!("{dest} {alias} {} {} {}\n", r.neighbor, r.quality, r.obsolescence));
    }
    out
}

/// A routes file read back. `None` if it isn't one.
#[derive(Debug)]
struct SavedTable {
    saved_at: i64,
    /// The port quality the routes were figured with (not in files from
    /// before it was saved).
    port_quality: Option<u8>,
    routes: Vec<SavedRoute>,
}

fn parse_routes(text: &str) -> Option<SavedTable> {
    let mut lines =
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).peekable();
    let saved_at = lines.next()?.strip_prefix("saved ")?.trim().parse().ok()?;
    let port_quality = match lines.peek().and_then(|l| l.strip_prefix("port_quality ")) {
        Some(q) => {
            let q = q.trim().parse().ok()?;
            lines.next();
            Some(q)
        }
        None => None,
    };
    let mut routes = Vec::new();
    for line in lines {
        let w: Vec<&str> = line.split_whitespace().collect();
        let [dest, alias, neighbor, quality, obsolescence] = w[..] else { return None };
        let alias = if alias == "-" { String::new() } else { alias.to_string() };
        routes.push((
            Address::parse(dest)?,
            alias,
            Route {
                neighbor: Address::parse(neighbor)?,
                quality: quality.parse().ok()?,
                obsolescence: obsolescence.parse().ok()?,
            },
        ));
    }
    Some(SavedTable { saved_at, port_quality, routes })
}

/// How long a terminal that has gone is given for its last writes and its
/// own close, already queued, to be handled before the driver closes for it.
const ABANDON_GRACE: Duration = Duration::from_secs(5);

/// How long a link waiting to disconnect after its session (draining what
/// it was sent) may go with none of its data acknowledged before it's
/// disconnected anyway: a peer that keeps answering busy, or acknowledging
/// nothing new, would otherwise hold it for good. A slow link that's moving
/// takes as long as it needs (124 KB took about two minutes over AXIP, and
/// would take many more at 1200 baud). A NET/ROM circuit closing the same
/// way is held to it too: a peer answering choked is there, so the
/// circuit's retries never end it (#28).
const DRAIN_STALL: Duration = Duration::from_secs(5 * 60);

/// How much a radio terminal (a circuit's session, or a direct link's) may
/// have written that the far end hasn't acknowledged: written, waiting in
/// the node, or sent and unacknowledged. A writer past it waits. Well above
/// a window's worth (7 frames of 256 bytes on a link, 4 of 236 on a
/// circuit), so a moving link never waits on it; small enough that a far
/// end that stops taking data holds little: what a session can't get out
/// waits in the session.
const OUTPUT_ALLOWANCE: usize = 16 * 1024;

/// The largest piece a terminal's write goes to the node in, each waiting
/// for room in its allowance.
const WRITE_CHUNK: usize = 4 * 1024;

/// What the node may keep for sessions that have ended, all told: links
/// disconnecting once their last data is acknowledged, and circuits closing
/// the same way. Each holds at most its terminal's [`OUTPUT_ALLOWANCE`]
/// when the session ended; past this, the largest is cut off (the far end
/// keeps the session's end, without its last words).
const RETAINED_BUDGET: usize = 256 * 1024;

/// How long a stopping node goes on reading and answering frames while its
/// links disconnect: well inside the daemon's own wait for its workers.
const STOP_DRAIN: Duration = Duration::from_secs(3);

/// The radio's own work, which the daemon runs as a worker: the driver and
/// a reader per socket. It finishes after a stop once the driver has wound
/// down and every reader has let go of its socket.
pub type Radio = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Starts the node if `[netrom] call` and at least one `[[axip]]` port are set.
pub async fn start(
    nr: &NetRom,
    ports: &[Axip],
    routes_file: Option<std::path::PathBuf>,
    mailbox: Arc<Context>,
    fwd: Arc<Forwarder>,
    registry: Arc<crate::registry::Registry>,
    stop: watch::Receiver<bool>,
) -> Option<(NodeHandle, Radio)> {
    start_with(system_resolver(), nr, ports, routes_file, mailbox, fwd, registry, stop).await
}

/// [`start`], with peers' names looked up by `resolver`.
#[allow(clippy::too_many_arguments)]
async fn start_with(
    resolver: Resolver,
    nr: &NetRom,
    ports: &[Axip],
    routes_file: Option<std::path::PathBuf>,
    mailbox: Arc<Context>,
    fwd: Arc<Forwarder>,
    registry: Arc<crate::registry::Registry>,
    stop: watch::Receiver<bool>,
) -> Option<(NodeHandle, Radio)> {
    let call = Address::parse(nr.call.as_deref()?)?;
    if ports.is_empty() {
        tracing::warn!(
            event = "netrom.no_ports",
            "netrom: a node call is set but there are no [[axip]] ports",
        );
        return None;
    }
    let params = NodeParams {
        port_quality: nr.port_quality,
        min_quality: nr.min_quality,
        window: nr.window.clamp(1, 127),
        ttl: nr.ttl.max(1),
        obsolescence: nr.obsolescence.max(1),
        min_obsolescence_broadcast: nr.min_obsolescence_broadcast,
        timeout: Duration::from_secs(nr.timeout_seconds.max(1)),
        retries: nr.retries.max(1),
        node_filter: {
            let calls = nr.node_filter_neighbors.iter().filter_map(|c| Address::parse(c));
            match nr.node_filter {
                ferrite_config::NodeFilterMode::None => ferrite_netrom::NodeFilter::None,
                ferrite_config::NodeFilterMode::Accept => {
                    ferrite_netrom::NodeFilter::Accept(calls.collect())
                }
                ferrite_config::NodeFilterMode::Reject => {
                    ferrite_netrom::NodeFilter::Reject(calls.collect())
                }
            }
        },
        g8bpq: nr.g8bpq,
        transit: nr.transit,
        ..Default::default()
    };
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (frame_tx, frame_rx) = mpsc::channel::<(usize, Frame)>(256);
    let mailbox_calls: Vec<Address> = std::iter::once(mailbox.station.callsign.to_string())
        .chain(nr.mailbox_calls.iter().cloned())
        .filter_map(|c| Address::parse(&c))
        .filter(|c| *c != call)
        .collect();
    let mut node = Node::new(call.clone(), &nr.alias, params);
    let (index, id) = first_circuit();
    node.start_circuits_at(index, id);
    let (resolved, resolved_rx) = mpsc::unbounded_channel();
    let every = Duration::from_secs(nr.broadcast_minutes.max(1) * 60);
    let mut driver = Driver {
        node,
        neighbors: Vec::new(),
        ports: Vec::new(),
        resolved,
        resolver,
        alive: HashMap::new(),
        silence: every * u32::from(nr.obsolescence.max(1)),
        port_of: HashMap::new(),
        links: HashMap::new(),
        link_port: HashMap::new(),
        port_params: Vec::new(),
        mailbox_calls,
        circuits: HashMap::new(),
        direct: HashMap::new(),
        netrom_links: HashSet::new(),
        closing: HashSet::new(),
        abandoned: HashMap::new(),
        next_epoch: 1,
        connecting: HashMap::new(),
        connecting_links: HashMap::new(),
        cancelled_links: HashMap::new(),
        releasing: HashMap::new(),
        waiting: HashMap::new(),
        stopping: false,
        draining: HashMap::new(),
        draining_circuits: HashMap::new(),
        credits: HashMap::new(),
        cmd_tx: cmd_tx.clone(),
        mailbox,
        fwd,
        registry: registry.clone(),
        port_names: Vec::new(),
        counters: Default::default(),
        poll_answered: None,
        heard: HashMap::new(),
        queued: Arc::new(AtomicUsize::new(0)),
        busy: false,
        routes_file,
        every: Duration::from_secs(nr.broadcast_minutes.max(1) * 60),
        mail_for: None,
        ttylink_call: nr.ttylink_call.as_deref().and_then(Address::parse),
        convers_call: nr.convers_call.as_deref().and_then(Address::parse),
        heard_calls: HashMap::new(),
    };
    // Each port's neighbor, peer, and the local address its socket is on.
    // Each: the port, its neighbor, its socket's local end, its peer (if
    // found), and its lookups (if named).
    type Wanted<'a> = (&'a Axip, Address, Shared, Option<SocketAddr>, Option<Lookup>);
    let mut wanted: Vec<Wanted> = Vec::new();
    for p in ports {
        let Some(neighbor) = Address::parse(&p.neighbor) else {
            tracing::error!(
                event = "axip.bad_neighbor", port = %p.name, neighbor = %p.neighbor,
                "axip: bad neighbor callsign; port skipped",
            );
            continue;
        };
        let (shared, peer) = match where_from(p) {
            Ok(w) => w,
            Err(e) => {
                tracing::error!(
                    event = "axip.port_failed_to_open", port = %p.name, error = %e,
                    "axip: port failed to open",
                );
                continue;
            }
        };
        // A name that doesn't resolve yet leaves the port open, looking it
        // up until it does.
        let (mut peer, mut lookup) = match peer {
            Peer::Fixed(a) => (Some(a), None),
            Peer::Named { name, v4, raw } => {
                let now = Instant::now();
                match resolve(&driver.resolver, &name, v4, raw).await {
                    Ok(a) => (
                        Some(a),
                        Some(Lookup {
                            name,
                            v4,
                            raw,
                            due: now + LOOKUP_EVERY,
                            running: false,
                            failing: false,
                        }),
                    ),
                    Err(e) => {
                        tracing::warn!(
                            event = "axip.peer_unresolved", port = %p.name, target = %name,
                            error = %e, "axip: peer's name doesn't resolve; trying again",
                        );
                        (
                            None,
                            Some(Lookup {
                                name,
                                v4,
                                raw,
                                due: now + LOOKUP_RETRY,
                                running: false,
                                failing: true,
                            }),
                        )
                    }
                }
            }
        };
        // Two ports to one peer on one socket (or raw ones that overlap):
        // its frames couldn't be told apart. A fixed peer keeps it, wherever
        // it is in the config, as it
        // can't move; a named one waits for its name to resolve elsewhere,
        // as a DNS mix-up may pass. Of two fixed, the second is left out;
        // of two named, the first keeps it.
        if let Some(q) = peer
            && let Some(at) =
                wanted.iter().position(|(_, _, s, o, _)| s.overlaps(&shared) && *o == Some(q))
        {
            let earlier = &mut wanted[at];
            let fixed_here = lookup.is_none() && earlier.4.is_some();
            let (waiting, keeping) =
                if fixed_here { (&earlier.0.name, &p.name) } else { (&p.name, &earlier.0.name) };
            tracing::error!(
                event = "axip.duplicate_peer", port = %waiting, other_port = %keeping, peer = %q,
                "axip: another port has this peer; not used",
            );
            let (address, retry) = if fixed_here {
                (&mut earlier.3, &mut earlier.4)
            } else {
                (&mut peer, &mut lookup)
            };
            let Some(l) = retry else { continue };
            l.due = Instant::now() + LOOKUP_RETRY;
            *address = None;
        }
        wanted.push((p, neighbor, shared, peer, lookup));
    }
    // One socket per local address, with all its ports' peers.
    type ByPeer = Arc<std::sync::RwLock<HashMap<SocketAddr, usize>>>;
    let mut sockets: Vec<(Shared, Arc<Transport>, ByPeer)> = Vec::new();
    for (_, _, shared, ..) in &wanted {
        if sockets.iter().any(|(s, ..)| s == shared) {
            continue;
        }
        let peers: Vec<SocketAddr> =
            wanted.iter().filter(|(_, _, s, ..)| s == shared).filter_map(|(.., q, _)| *q).collect();
        match shared.open(peers).await {
            Ok(t) => sockets.push((shared.clone(), Arc::new(t), Default::default())),
            Err(e) => {
                for (p, ..) in wanted.iter().filter(|(_, _, s, ..)| s == shared) {
                    tracing::error!(
                        event = "axip.port_failed_to_open", port = %p.name, error = %e,
                        "axip: port failed to open",
                    );
                }
            }
        }
    }
    let mut used = vec![false; sockets.len()];
    for (p, neighbor, shared, peer, lookup) in wanted {
        let Some(at) = sockets.iter().position(|(s, ..)| *s == shared) else {
            continue;
        };
        let (_, transport, by_peer) = &sockets[at];
        used[at] = true;
        tracing::info!(
            event = "axip.port_open", port = %p.name, transport = p.kind.as_str(), peer = %p.peer,
            %neighbor, "axip: port open",
        );
        let idx = driver.ports.len();
        if let Some(q) = peer {
            by_peer.write().unwrap_or_else(|e| e.into_inner()).insert(q, idx);
        }
        driver.ports.push(Port {
            transport: transport.clone(),
            shared,
            peer,
            by_peer: by_peer.clone(),
            lookup,
        });
        driver.port_names.push(p.name.clone());
        driver.port_of.insert(neighbor.clone(), idx);
        driver.port_params.push(link_params(p));
        let alias = p.neighbor_alias.clone().unwrap_or_default();
        driver.node.add_neighbor(&neighbor, &alias);
        // Nowhere to send yet: down, so it isn't offered as a way to
        // anywhere, until it's heard.
        if peer.is_none() {
            driver.node.set_down(&neighbor, true);
            tracing::warn!(
                event = "netrom.neighbor_down", %neighbor, reason = "no address yet",
                "netrom: neighbor down; routes through others come first",
            );
        }
        driver.alive.insert(neighbor.clone(), Instant::now());
        driver.neighbors.push((neighbor, alias));
    }
    // Once the ports are known: a route through a neighbor with no port
    // here could carry nothing.
    driver.restore_routes(jiff::Timestamp::now().as_second());
    // One reader per socket: each frame once, to the port of the peer that
    // sent it. Each ends when the driver does (its frame channel closes),
    // waiting or not, and lets its socket go: after the stop's wind-down,
    // whose answers it delivers.
    let mut readers = tokio::task::JoinSet::new();
    for ((shared, transport, by_peer), used) in sockets.into_iter().zip(used) {
        if !used {
            continue;
        }
        let tx = frame_tx.clone();
        readers.spawn(async move {
            loop {
                let got = tokio::select! {
                    got = transport.recv() => got,
                    () = tx.closed() => return,
                };
                match got {
                    Ok(Received::Frame { frame, from }) => {
                        let idx = by_peer
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&shared.peer_key(from))
                            .copied();
                        let Some(idx) = idx else { continue };
                        if tx.send((idx, frame)).await.is_err() {
                            return;
                        }
                    }
                    Ok(Received::Dropped { from, why }) => {
                        tracing::debug!(
                            event = "axip.dropped", local = %shared, peer = %from, reason = why,
                            "axip: dropped",
                        )
                    }
                    Err(e) => {
                        tracing::warn!(
                            event = "axip.receive_failed", local = %shared, error = %e,
                            "axip: receive failed",
                        );
                        tokio::select! {
                            () = tokio::time::sleep(Duration::from_secs(1)) => {}
                            () = tx.closed() => return,
                        }
                    }
                }
            }
        });
    }
    drop(frame_tx);
    if driver.ports.is_empty() {
        return None;
    }
    if nr.mail_for_seconds > 0 {
        let ports: Vec<usize> = (0..driver.ports.len())
            .filter(|&i| {
                nr.mail_for_ports.is_empty() || nr.mail_for_ports.contains(&driver.port_names[i])
            })
            .collect();
        let source = Address::new(driver.mailbox.station.callsign.base(), 0);
        if let (false, Some(source)) = (ports.is_empty(), source) {
            driver.mail_for = Some(MailFor {
                every: Duration::from_secs(nr.mail_for_seconds),
                ports,
                exclude: nr.mail_for_exclude.iter().map(|m| m.to_ascii_lowercase()).collect(),
                source,
            });
        }
    }
    let (bc_tx, bc_rx) = mpsc::channel(4);
    registry.set_broadcast(bc_tx);
    let published = Published { registry, mailbox: driver.mailbox.clone() };
    let ax25_waits: Arc<[(String, Duration)]> =
        driver.port_names.iter().cloned().zip(driver.port_params.iter().map(ax25_wait)).collect();
    let radio = Box::pin(supervise(
        driver.run(cmd_rx, frame_rx, bc_rx, resolved_rx, every, stop.clone()),
        readers,
        stop,
        published,
    ));
    let connect_wait =
        connect_wait(Duration::from_secs(nr.timeout_seconds.max(1)), nr.retries.max(1));
    Some((NodeHandle { cmd: cmd_tx, call, connect_wait, ax25_waits }, radio))
}

/// The link settings of an `[[axip]]` port, within what the link takes.
fn link_params(p: &Axip) -> LinkParams {
    LinkParams {
        window: p.maxframe.clamp(1, 7),
        paclen: p.paclen.max(32),
        t1: Duration::from_millis(p.t1_ms.max(100)),
        n2: p.retries.max(1),
        t2: Duration::from_millis(p.t2_ms),
        t3: Duration::from_secs(p.t3_s.max(10)),
    }
}

/// What the radio has published for `status`, the web, and the BBS's
/// `P`, `N`, and `J` (its links and output; its ports, node table, and
/// heard list), taken back when the radio ends, however it ends: at a
/// stop, or mid-service, returned or panicked (A34.2), when the daemon
/// goes on without it. Otherwise its links would still look up, and its
/// nodes known, until a restart (D03).
struct Published {
    registry: Arc<crate::registry::Registry>,
    mailbox: Arc<Context>,
}

impl Drop for Published {
    fn drop(&mut self) {
        self.registry.clear_radio();
        let mailbox = &self.mailbox;
        mailbox.ports.lock().unwrap_or_else(|e| e.into_inner()).clear();
        mailbox.nodes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        mailbox.heard.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Runs the driver to its end (a stop), saying if a reader ends before
/// then; then waits for the readers, which end at the same stop. What it
/// published goes when this does ([`Published`]).
async fn supervise(
    driver: impl std::future::Future<Output = ()>,
    mut readers: tokio::task::JoinSet<()>,
    stop: watch::Receiver<bool>,
    _published: Published,
) {
    tokio::pin!(driver);
    loop {
        tokio::select! {
            () = &mut driver => break,
            Some(done) = readers.join_next() => if !*stop.borrow() {
                tracing::error!(
                    event = "axip.reader_stopped",
                    reason = if done.is_err() { "panicked" } else { "returned" },
                    "axip: a socket's reader stopped; its ports hear nothing until a restart",
                );
            },
        }
    }
    let finished = async { while readers.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(1), finished).await.is_err() {
        readers.abort_all();
    }
}

/// The first NET/ROM circuit's index (0 to 255) and ID (1 to 255), which
/// differ from run to run, so a restarted node doesn't repeat the circuits a
/// peer may still hold open from the last run (`Node::start_circuits_at`).
/// `RandomState` is seeded afresh in each process; the clock is mixed in as
/// well.
fn first_circuit() -> (u8, u8) {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    h.write_u128(now.map(|d| d.as_nanos()).unwrap_or(0));
    let r = h.finish();
    ((r >> 8) as u8, (r % 255) as u8 + 1)
}

/// Resolves once `stop` turns true; the borrow guard stays inside, so the
/// driver future stays `Send`.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// The local end of a socket that ports share: raw IP on a source address
/// (or none), or UDP on a bound address.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shared {
    Raw(Option<std::net::IpAddr>),
    Udp(SocketAddr),
}

impl Shared {
    /// Whether a peer's frames reach both: one socket, or raw ones where
    /// either has no source (or 0.0.0.0), as that gets every protocol 93
    /// packet, a bound one's too. (The config refuses the same peer on
    /// these; a lookup may still find one.)
    fn overlaps(&self, other: &Self) -> bool {
        let any = |s: &Option<std::net::IpAddr>| s.is_none_or(|ip| ip.is_unspecified());
        match (self, other) {
            (Self::Raw(a), Self::Raw(b)) => a == b || any(a) || any(b),
            (Self::Udp(a), Self::Udp(b)) => a == b,
            _ => false,
        }
    }

    async fn open(&self, peers: Vec<SocketAddr>) -> io::Result<Transport> {
        match self {
            Self::Raw(source) => Transport::raw_ip(peers.iter().map(|p| p.ip()).collect(), *source),
            Self::Udp(bind) => Transport::udp(*bind, peers).await,
        }
    }

    /// A sender as the ports are keyed: raw IP has no port numbers.
    fn peer_key(&self, from: SocketAddr) -> SocketAddr {
        match self {
            Self::Raw(_) => SocketAddr::new(from.ip(), 0),
            Self::Udp(_) => from,
        }
    }
}

impl std::fmt::Display for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raw(Some(ip)) => write!(f, "ip {ip}"),
            Self::Raw(None) => f.write_str("ip (any address)"),
            Self::Udp(bind) => write!(f, "udp {bind}"),
        }
    }
}

/// A port's peer as configured: an address, or a name to look up.
#[derive(Debug)]
enum Peer {
    Fixed(SocketAddr),
    /// `raw`: raw IP, whose name is a host alone (no port).
    Named {
        name: String,
        v4: bool,
        raw: bool,
    },
}

/// A port's socket and peer.
fn where_from(p: &Axip) -> io::Result<(Shared, Peer)> {
    match p.kind {
        AxipKind::Ip => {
            // An address, or a host name to look up (raw IP is IPv4 here:
            // the config refuses anything else, with a port or IPv6).
            let peer = match p.peer.trim().parse::<std::net::IpAddr>() {
                Ok(ip) => Peer::Fixed(SocketAddr::new(ip, 0)),
                Err(_) => Peer::Named { name: p.peer.trim().to_string(), v4: true, raw: true },
            };
            Ok((Shared::Raw(p.source), peer))
        }
        AxipKind::Udp => {
            let bind = p.udp_bind();
            let peer = match p.peer.trim().parse::<SocketAddr>() {
                Ok(a) => Peer::Fixed(a),
                Err(_) => {
                    Peer::Named { name: p.peer.trim().to_string(), v4: bind.is_ipv4(), raw: false }
                }
            };
            Ok((Shared::Udp(bind), peer))
        }
    }
}

impl Driver {
    async fn run(
        mut self,
        mut cmds: mpsc::Receiver<Cmd>,
        mut frames: mpsc::Receiver<(usize, Frame)>,
        mut broadcasts: mpsc::Receiver<()>,
        mut resolved: mpsc::UnboundedReceiver<(usize, io::Result<SocketAddr>)>,
        every: Duration,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut broadcast = tokio::time::interval(every);
        let mut save =
            tokio::time::interval_at(tokio::time::Instant::now() + SAVE_EVERY, SAVE_EVERY);
        // The first goes now, as JNOS sends one when the timer is set.
        let mut mail_for = tokio::time::interval(
            self.mail_for.as_ref().map_or(Duration::from_secs(3600), |m| m.every),
        );
        loop {
            self.settle_credits();
            self.close_abandoned().await;
            self.close_drained().await;
            self.check_busy().await;
            self.publish_links();
            let deadline = self
                .links
                .values()
                .chain(self.releasing.values())
                .filter_map(Link::next_deadline)
                .chain(self.node.next_deadline())
                .chain(self.node.forget_by())
                .chain(self.cancelled_links.values().copied())
                .chain(self.draining.values().map(|(_, since)| *since + DRAIN_STALL))
                .chain(self.draining_circuits.values().map(|(_, since)| *since + DRAIN_STALL))
                .chain(self.abandoned.values().map(|since| *since + ABANDON_GRACE))
                .min()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            // Dropping a connect future closes its reply receiver without
            // sending a command. Notice it promptly even on an idle node.
            let deadline =
                if self.busy || !self.connecting.is_empty() || !self.connecting_links.is_empty() {
                    deadline.min(Instant::now() + Duration::from_millis(250))
                } else {
                    deadline
                };
            let lookup_at = self.next_lookup();
            tokio::select! {
                Some((port, frame)) = frames.recv() => self.on_frame(port, frame).await,
                Some(cmd) = cmds.recv() => self.on_cmd(cmd).await,
                () = tokio::time::sleep_until(deadline.into()) => {
                    let now = Instant::now();
                    self.cancel_opens(now).await;
                    self.tick_releasing(now).await;
                    let keys: Vec<LinkKey> = self.links.keys().cloned().collect();
                    for k in keys {
                        let evs = self.links.get_mut(&k).map(|l| l.tick(now)).unwrap_or_default();
                        self.on_link_events(&k, evs).await;
                    }
                    let outs = self.node.tick(now);
                    self.on_node(outs).await;
                }
                _ = broadcast.tick() => self.broadcast().await,
                () = tokio::time::sleep_until(lookup_at.into()) => self.look_up_due(),
                Some((port, found)) = resolved.recv() => self.on_resolved(port, found),
                _ = save.tick() => self.save_routes(jiff::Timestamp::now().as_second()),
                _ = mail_for.tick(), if self.mail_for.is_some() => self.send_mail_for().await,
                Some(()) = broadcasts.recv() => self.requested_broadcast().await,
                () = stopped(&mut stop) => {
                    self.wind_down(&mut cmds, &mut frames).await;
                    self.save_routes(jiff::Timestamp::now().as_second());
                    return;
                }
            }
        }
    }

    /// At a stop: each far end is told, so none keeps a session this node
    /// has forgotten (LinBPQ joins the next connect to it). Nothing new is
    /// admitted from here: a SABM for a new link gets DM, a new circuit is
    /// refused, no session starts, no link opens. Circuits are aborted, and
    /// each link is disconnected once it has sent what it holds; links still
    /// opening are dropped. The readers go on (they end when the driver
    /// does), so the answers are heard; up to [`STOP_DRAIN`]. Then a link
    /// still holding data its far end hasn't taken is disconnected anyway,
    /// and what's left ends with the process: the warning says how many
    /// links and how many bytes.
    async fn wind_down(
        &mut self,
        cmds: &mut mpsc::Receiver<Cmd>,
        frames: &mut mpsc::Receiver<(usize, Frame)>,
    ) {
        let started = Instant::now();
        self.stopping = true;
        // A new circuit is refused by the node itself, before it's
        // acknowledged.
        self.node.stop_accepting();
        self.waiting.clear();
        self.cancelled_links.clear();
        let outs = self.node.abort_all(started);
        self.on_node(outs).await;
        let until = started + STOP_DRAIN;
        loop {
            let now = Instant::now();
            let keys: Vec<LinkKey> = self.links.keys().cloned().collect();
            for key in keys {
                let Some(link) = self.links.get_mut(&key) else { continue };
                let evs = match link.state() {
                    State::Connected | State::TimerRecovery if link.backlog() == 0 => {
                        link.disconnect(now)
                    }
                    State::Disconnected | State::AwaitingConnection => {
                        vec![Event::Disconnected("stopping")]
                    }
                    _ => continue,
                };
                self.on_link_events(&key, evs).await;
            }
            if self.links.is_empty() && self.releasing.is_empty() {
                break;
            }
            if now >= until {
                // A link whose far end hasn't taken what it holds is told
                // even so, once: its far end shouldn't keep a session this
                // node has forgotten. What it held is dropped, and said
                // (D04).
                let bytes: usize = self.links.values().map(Link::backlog).sum();
                let keys: Vec<LinkKey> = self.links.keys().cloned().collect();
                for key in keys {
                    let Some(link) = self.links.get_mut(&key) else { continue };
                    if matches!(link.state(), State::Connected | State::TimerRecovery) {
                        let evs = link.disconnect(now);
                        self.on_link_events(&key, evs).await;
                    }
                }
                tracing::warn!(
                    event = "ax25.links_left_at_stop",
                    entries = self.links.len() + self.releasing.len(),
                    bytes,
                    "ax25: links not disconnected in time at a stop",
                );
                break;
            }
            let deadline = self
                .links
                .values()
                .chain(self.releasing.values())
                .filter_map(Link::next_deadline)
                .chain(self.node.next_deadline())
                .min()
                .map_or(until, |d| d.min(until));
            tokio::select! {
                Some((port, frame)) = frames.recv() => self.on_frame(port, frame).await,
                // Sessions ending say so; nothing new is opened.
                Some(cmd) = cmds.recv() => match cmd {
                    Cmd::Connect { reply, .. } | Cmd::ConnectAx25 { reply, .. } => {
                        let _ = reply.send(Err("the node is stopping".into()));
                    }
                    cmd => self.on_cmd(cmd).await,
                },
                () = tokio::time::sleep_until(deadline.into()) => {
                    let now = Instant::now();
                    self.tick_releasing(now).await;
                    let keys: Vec<LinkKey> = self.links.keys().cloned().collect();
                    for k in keys {
                        let evs = self.links.get_mut(&k).map(|l| l.tick(now)).unwrap_or_default();
                        self.on_link_events(&k, evs).await;
                    }
                    let outs = self.node.tick(now);
                    self.on_node(outs).await;
                }
            }
        }
        // Connects still queued are told why, rather than left to find the
        // channel closed.
        while let Ok(cmd) = cmds.try_recv() {
            if let Cmd::Connect { reply, .. } | Cmd::ConnectAx25 { reply, .. } = cmd {
                let _ = reply.send(Err("the node is stopping".into()));
            }
        }
    }

    /// Sends to a NET/ROM neighbor, on its port.
    async fn transmit(&self, neighbor: &Address, frame: &Frame) {
        let Some(&idx) = self.port_of.get(neighbor) else { return };
        self.transmit_on(idx, neighbor, frame).await;
    }

    async fn transmit_on(&self, idx: usize, neighbor: &Address, frame: &Frame) {
        // A peer whose name hasn't resolved yet: nowhere to send.
        let Some(Port { transport, peer: Some(peer), .. }) = self.ports.get(idx) else { return };
        match transport.send_to(frame, *peer).await {
            Ok(_) => self.count_out(idx, frame),
            Err(e) => {
                tracing::warn!(event = "axip.send_failed", %neighbor, error = %e, "axip: send failed")
            }
        }
    }

    /// Port `idx`'s counts, changed by `f`.
    fn count(&self, idx: usize, f: impl FnOnce(&mut PortCount)) {
        let mut counts = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if counts.len() <= idx {
            counts.resize(idx + 1, PortCount::default());
        }
        f(&mut counts[idx]);
    }

    /// A frame sent on port `idx`.
    fn count_out(&self, idx: usize, frame: &Frame) {
        self.count(idx, |c| {
            c.frames_out += 1;
            c.bytes_out += frame.info.len() as u64;
        });
    }

    /// Port `idx`'s counts so far.
    fn counts(&self, idx: usize) -> PortCount {
        self.counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(idx)
            .copied()
            .unwrap_or_default()
    }

    /// The settings for a link on port `idx`.
    fn params_on(&self, idx: usize) -> LinkParams {
        self.port_params.get(idx).copied().unwrap_or_default()
    }

    /// When the next lookup not already running is due: the driver wakes
    /// for it then, so a retry waits [`LOOKUP_RETRY`], not up to twice that.
    fn next_lookup(&self) -> Instant {
        self.ports
            .iter()
            .filter_map(|p| p.lookup.as_ref())
            .filter(|l| !l.running)
            .map(|l| l.due)
            .min()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
    }

    /// Starts the lookups that are due, each in a task of its own: the
    /// driver never waits on DNS.
    fn look_up_due(&mut self) {
        let now = Instant::now();
        for (idx, port) in self.ports.iter_mut().enumerate() {
            let Some(l) = &mut port.lookup else { continue };
            if l.running || l.due > now {
                continue;
            }
            l.running = true;
            let found = resolve(&self.resolver, &l.name, l.v4, l.raw);
            let tx = self.resolved.clone();
            tokio::spawn(async move {
                let _ = tx.send((idx, found.await));
            });
        }
    }

    /// A lookup's answer for port `idx`. A new address replaces the old,
    /// for sending and for which frames are the port's; a failure keeps the
    /// address in use, if there is one.
    fn on_resolved(&mut self, idx: usize, found: io::Result<SocketAddr>) {
        let now = Instant::now();
        let name = self.port_names.get(idx).cloned().unwrap_or_default();
        let Some(port) = self.ports.get(idx) else { return };
        let Some(l) = &port.lookup else { return };
        let (target, failing) = (l.name.clone(), l.failing);
        let (due, failing) = match found {
            Ok(a) if port.peer == Some(a) => (now + LOOKUP_EVERY, false),
            Ok(a) => {
                let other = self.ports.iter().enumerate().find(|(j, o)| {
                    *j != idx && o.shared.overlaps(&port.shared) && o.peer == Some(a)
                });
                if let Some((j, _)) = other {
                    tracing::error!(
                        event = "axip.duplicate_peer", port = %name,
                        other_port = %self.port_names.get(j).map_or("", String::as_str), peer = %a,
                        "axip: another port has this peer; not used",
                    );
                    // Soon again, as the mix-up may pass.
                    (now + LOOKUP_RETRY, failing)
                } else {
                    tracing::info!(
                        event = "axip.peer_resolved", port = %name, %target, peer = %a,
                        "axip: peer's address found",
                    );
                    self.ports[idx].peer = Some(a);
                    self.refresh_peers(idx);
                    (now + LOOKUP_EVERY, false)
                }
            }
            Err(e) => {
                if !failing {
                    tracing::warn!(
                        event = "axip.peer_unresolved", port = %name, %target, error = %e,
                        "axip: peer's name doesn't resolve; trying again",
                    );
                }
                (now + LOOKUP_RETRY, true)
            }
        };
        if let Some(l) = &mut self.ports[idx].lookup {
            l.running = false;
            l.due = due;
            l.failing = failing;
        }
    }

    /// Gives port `idx`'s socket the peers of all its ports, as they are
    /// now: what it sends to and takes frames from, and which port each
    /// frame is.
    fn refresh_peers(&self, idx: usize) {
        let transport = &self.ports[idx].transport;
        let mine: Vec<(usize, SocketAddr)> = self
            .ports
            .iter()
            .enumerate()
            .filter(|(_, o)| Arc::ptr_eq(&o.transport, transport))
            .filter_map(|(j, o)| o.peer.map(|a| (j, a)))
            .collect();
        transport.set_peers(mine.iter().map(|(_, a)| *a).collect());
        let mut by_peer = self.ports[idx].by_peer.write().unwrap_or_else(|e| e.into_inner());
        by_peer.clear();
        by_peer.extend(mine.into_iter().map(|(j, a)| (a, j)));
    }

    /// The link from the node to `neighbor` failed (`why`): it's taken for
    /// down, and its circuits hear of it ([`Node::neighbor_lost`]). A peer
    /// named by DNS is looked up again at once, in case it moved.
    async fn lost_neighbor(&mut self, neighbor: &Address, why: &str) {
        if !self.port_of.contains_key(neighbor) {
            return;
        }
        if !self.node.is_down(neighbor) {
            tracing::warn!(
                event = "netrom.neighbor_down", %neighbor, reason = why,
                "netrom: neighbor down; routes through others come first",
            );
        }
        let outs = self.node.neighbor_lost(neighbor, Instant::now());
        Box::pin(self.on_node(outs)).await;
        if let Some(l) = self.port_of.get(neighbor).and_then(|&i| self.ports[i].lookup.as_mut()) {
            l.due = Instant::now();
        }
        self.look_up_due();
        self.publish();
    }

    /// Reports each link's state for `status`.
    fn publish_links(&self) {
        let links = self
            .neighbors
            .iter()
            .map(|(n, _)| {
                let link = self.links.get(&(self.node.call.clone(), n.clone()));
                let counts = self.port_of.get(n).map(|&i| self.counts(i)).unwrap_or_default();
                crate::registry::LinkInfo {
                    port: self
                        .port_of
                        .get(n)
                        .and_then(|i| self.port_names.get(*i))
                        .cloned()
                        .unwrap_or_default(),
                    neighbor: n.to_string(),
                    state: link.map_or("disconnected".into(), |l| {
                        format!("{:?}", l.state()).to_ascii_lowercase()
                    }),
                    backlog: link.map_or(0, Link::backlog),
                    circuits: self.circuits.len(),
                    last_heard: self.heard.get(n).and_then(|h| h.frame),
                    last_nodes: self.heard.get(n).and_then(|h| h.nodes),
                    down: self.node.is_down(n),
                    address: self.port_of.get(n).and_then(|&i| self.ports.get(i)).map(|p| {
                        match (p.peer, &p.lookup) {
                            (Some(a), _) if a.port() == 0 => a.ip().to_string(),
                            (Some(a), _) => a.to_string(),
                            (None, _) => "unresolved".into(),
                        }
                    }),
                    frames_in: counts.frames_in,
                    frames_out: counts.frames_out,
                    bytes_in: counts.bytes_in,
                    bytes_out: counts.bytes_out,
                }
            })
            .collect::<Vec<_>>();
        // The same, for the BBS's PORTS.
        let ports = links
            .iter()
            .map(|l| ferrite_mailbox::PortInfo {
                name: l.port.clone(),
                neighbor: l.neighbor.clone(),
                link: l.state.clone(),
                heard: l.last_heard.map(|t| t.as_second()),
            })
            .collect();
        *self.mailbox.ports.lock().unwrap_or_else(|e| e.into_inner()) = ports;
        self.registry.set_links(links);
        let (ended, kept) = self.retained();
        self.registry.set_radio_output(crate::registry::RadioOutput {
            sessions: self.credits.len(),
            held: self.credits.values().map(|c| c.owed).sum(),
            allowance: OUTPUT_ALLOWANCE,
            ended: ended.len(),
            kept,
            budget: RETAINED_BUDGET,
        });
    }

    /// What's kept for ended sessions: each draining link or closing
    /// circuit with data left, and its bytes; and the total.
    fn retained(&self) -> (Vec<Kept>, usize) {
        let mut kept = Vec::new();
        for (key, link) in &self.links {
            if self.closing.contains(key) {
                kept.push(Kept::Draining(key.clone(), link.backlog()));
            } else if !self.direct.contains_key(key) {
                // No session on it now: text still on it is an ended one's.
                kept.push(Kept::Shared(key.clone(), link.backlog_of(PID_NONE)));
            }
        }
        kept.extend(self.node.closing().into_iter().map(|(c, n)| Kept::Circuit(c, n)));
        kept.retain(|k| k.bytes() > 0);
        let total = kept.iter().map(Kept::bytes).sum();
        (kept, total)
    }

    /// Saves the node table ([`ROUTES_FILE`]), all of it or none: written
    /// beside, then renamed over the last.
    fn save_routes(&self, now: i64) {
        let Some(path) = &self.routes_file else { return };
        let tmp = path.with_extension("txt.tmp");
        let text = routes_text(&self.node.saved_routes(), now, self.node.port_quality());
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)) {
            tracing::warn!(
                event = "netrom.routes_not_saved", path = %path.display(), error = %e,
                "netrom: routes not saved",
            );
        }
    }

    /// Puts the last run's table back, aged by the broadcasts missed while
    /// it was down (see [`Node::restore`]). None on a first start.
    fn restore_routes(&mut self, now: i64) {
        let Some(path) = self.routes_file.clone() else { return };
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(
                    event = "netrom.routes_unreadable", path = %path.display(), error = %e,
                    "netrom: saved routes can't be read; starting without them",
                );
                return;
            }
        };
        let Some(SavedTable { saved_at, port_quality, mut routes }) = parse_routes(&text) else {
            tracing::warn!(
                event = "netrom.routes_unreadable", path = %path.display(),
                error = "not a routes file", "netrom: saved routes can't be read; starting without them",
            );
            return;
        };
        let down = u64::try_from(now - saved_at).unwrap_or(0);
        let missed = u8::try_from(down / self.every.as_secs().max(1)).unwrap_or(u8::MAX);
        // Not through a neighbor with no port now (a port taken out); and
        // what was learned at another port quality was figured from it, so
        // only the neighbors themselves come back.
        let requalified = port_quality.is_some_and(|q| q != self.node.port_quality());
        let saved = routes.len();
        routes.retain(|(dest, _, r)| {
            self.port_of.contains_key(&r.neighbor) && (!requalified || *dest == r.neighbor)
        });
        if routes.len() < saved {
            tracing::info!(
                event = "netrom.routes_left_out", path = %path.display(),
                entries = saved - routes.len(),
                "netrom: saved routes left out (a neighbor without a port, or a new port quality)",
            );
        }
        self.node.restore(&routes, missed);
        tracing::info!(
            event = "netrom.routes_restored", path = %path.display(), entries = routes.len(),
            missed, known = self.node.table().len(), "netrom: routes restored from the last run",
        );
        self.publish();
    }

    /// Shows the current table to mailbox users (`NODES`).
    fn publish(&self) {
        let snapshot = self
            .node
            .table()
            .iter()
            .map(|(call, d)| ferrite_mailbox::NodeInfo {
                alias: d.alias.clone(),
                call: call.to_string(),
                // Best first, as the node chooses: a neighbor taken for down
                // is the last choice.
                routes: d
                    .routes
                    .iter()
                    .filter(|r| !self.node.is_down(&r.neighbor))
                    .chain(d.routes.iter().filter(|r| self.node.is_down(&r.neighbor)))
                    .map(|r| (r.neighbor.to_string(), r.quality, r.obsolescence))
                    .collect(),
            })
            .collect();
        *self.mailbox.nodes.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    async fn broadcast(&mut self) {
        // Keep configured neighbors in the table, then age the rest.
        self.node.obsolesce();
        let now = Instant::now();
        for (n, alias) in self.neighbors.clone() {
            self.node.add_neighbor(&n, &alias);
            let quiet = self.alive.get(&n).is_some_and(|t| now.duration_since(*t) >= self.silence);
            if quiet && self.node.set_down(&n, true) {
                tracing::warn!(
                    event = "netrom.neighbor_down", neighbor = %n, reason = "not heard",
                    "netrom: neighbor down; routes through others come first",
                );
                if let Some(l) = self.port_of.get(&n).and_then(|&i| self.ports[i].lookup.as_mut()) {
                    l.due = now;
                }
            }
        }
        self.look_up_due();
        // A learned next hop's port expires with its routes. Configured
        // neighbors were refreshed above. Live links keep their own port.
        let next_hops: HashSet<_> =
            self.node.table().values().flat_map(|d| d.routes.iter().map(|r| &r.neighbor)).collect();
        self.port_of.retain(|n, _| next_hops.contains(n));
        self.publish();
        self.send_nodes().await;
    }

    /// A broadcast asked for (`nodes broadcast`): sent now, without aging
    /// the table. Only the scheduled broadcast ages it, or each request
    /// would bring routes nearer to expiring.
    async fn requested_broadcast(&mut self) {
        self.send_nodes().await;
        tracing::info!(
            event = "netrom.nodes_broadcast_sent",
            neighbors = self.neighbors.len(),
            "netrom: NODES broadcast sent (requested)",
        );
    }

    /// A "Mail for:" beacon on each of its ports, naming the mailboxes with
    /// unread mail; none if there are none.
    async fn send_mail_for(&self) {
        let Some(m) = &self.mail_for else { return };
        let found = self.mailbox.store.read(|s| s.mailboxes_with_unread()).await;
        let Ok(Ok(mut mailboxes)) = found else { return };
        mailboxes.retain(|b| !m.exclude.contains(b));
        for &port in &m.ports {
            let Port { transport, peer: Some(peer), .. } = &self.ports[port] else { continue };
            let room = self.params_on(port).paclen;
            for text in mail_for_texts(&mailboxes, room.clamp(32, 256)) {
                let frame = Frame {
                    dest: Address::parse("MAIL").expect("literal"),
                    source: m.source.clone(),
                    digis: vec![],
                    command: true,
                    control: Control::U { kind: Unnumbered::Ui, pf: false },
                    pid: Some(PID_NONE),
                    info: text.into_bytes(),
                };
                match transport.send_to(&frame, *peer).await {
                    Ok(_) => self.count_out(port, &frame),
                    Err(e) => tracing::warn!(
                        event = "axip.send_failed", port = %self.port_names[port], error = %e,
                        "axip: send failed",
                    ),
                }
            }
            tracing::debug!(
                event = "ax25.mail_for_sent", port = %self.port_names[port],
                entries = mailboxes.len(), "ax25: \"Mail for\" beacon sent",
            );
        }
    }

    /// Sends the NODES broadcast to every neighbor, without aging the table.
    async fn send_nodes(&mut self) {
        for info in self.node.nodes_broadcast() {
            let frame = Frame {
                dest: Address::parse("NODES").expect("literal"),
                source: self.node.call.clone(),
                digis: vec![],
                command: true,
                control: Control::U { kind: Unnumbered::Ui, pf: false },
                pid: Some(PID_NETROM),
                info,
            };
            for (n, _) in &self.neighbors {
                self.transmit(n, &frame).await;
            }
        }
    }

    /// Notes a frame from `call` on `port` for the heard list, and gives the
    /// BBS the list as it is now.
    fn note_heard(&mut self, port: usize, call: &Address) {
        let now = jiff::Timestamp::now().as_second();
        let e = self.heard_calls.entry((port, call.clone())).or_insert((now, 0));
        e.0 = now;
        e.1 += 1;
        if self.heard_calls.keys().filter(|(p, _)| *p == port).count() > HEARD_PER_PORT {
            let oldest = self
                .heard_calls
                .iter()
                .filter(|((p, _), _)| *p == port)
                .min_by_key(|(_, (last, _))| *last)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.heard_calls.remove(&k);
            }
        }
        let list = self
            .heard_calls
            .iter()
            .map(|((p, c), (last, frames))| ferrite_mailbox::HeardInfo {
                call: c.to_string(),
                port: self.port_names.get(*p).cloned().unwrap_or_default(),
                last: *last,
                frames: *frames,
            })
            .collect();
        *self.mailbox.heard.lock().unwrap_or_else(|e| e.into_inner()) = list;
    }

    async fn on_frame(&mut self, port: usize, f: Frame) {
        self.count(port, |c| {
            c.frames_in += 1;
            c.bytes_in += f.info.len() as u64;
        });
        self.note_heard(port, &f.source);
        // A neighbor's call counts only on its own port (its config's, or
        // where its NODES first came): anyone on another port could send
        // it, and it mustn't keep the neighbor up, add routes through it,
        // or take its traffic.
        let elsewhere = self.port_of.get(&f.source).is_some_and(|&p| p != port);
        if !elsewhere && self.neighbors.iter().any(|(n, _)| *n == f.source) {
            self.heard.entry(f.source.clone()).or_default().frame = Some(jiff::Timestamp::now());
            self.alive.insert(f.source.clone(), Instant::now());
        }
        // Heard on its own port: a neighbor taken for down is up.
        if self.port_of.get(&f.source) == Some(&port) && self.node.set_down(&f.source, false) {
            tracing::info!(
                event = "netrom.neighbor_up", neighbor = %f.source, "netrom: neighbor up",
            );
            self.publish();
        }
        if f.dest.call() == "NODES"
            && f.pid == Some(PID_NETROM)
            && matches!(f.control, Control::U { kind: Unnumbered::Ui, .. })
        {
            if let Some(alias) = ferrite_netrom::nodes_poll(&f.info) {
                // A neighbor asks for our routes now (JNOS does this). Answer
                // only neighbors we're configured for, and at most once a
                // minute, so a misbehaving peer can't make us flood the link.
                let known = !elsewhere && self.neighbors.iter().any(|(n, _)| *n == f.source);
                let recent =
                    self.poll_answered.is_some_and(|t| t.elapsed() < Duration::from_secs(60));
                tracing::debug!(
                    event = "netrom.nodes_poll", neighbor = %f.source, %alias, known, recent,
                    "netrom: NODES poll",
                );
                if known && !recent {
                    self.poll_answered = Some(tokio::time::Instant::now());
                    self.send_nodes().await;
                }
                return;
            }
            if elsewhere {
                tracing::debug!(
                    event = "netrom.nodes_from_another_port", neighbor = %f.source,
                    port = %self.port_names.get(port).map_or("", String::as_str),
                    "netrom: NODES from a neighbor's call on another port; ignored",
                );
                return;
            }
            if let Some(nodes) = Nodes::decode(&f.info) {
                tracing::debug!(
                    event = "netrom.nodes_received", neighbor = %f.source,
                    entries = nodes.entries.len(), "netrom: NODES received",
                );
                if let Some(h) = self.heard.get_mut(&f.source) {
                    h.nodes = Some(jiff::Timestamp::now());
                }
                self.port_of.entry(f.source.clone()).or_insert(port);
                self.node.receive_nodes(&f.source, &nodes);
                self.publish();
            }
            return;
        }
        if self.late_answer(port, &f).await {
            return;
        }
        // The node's call, the station's (the mailbox, directly), the
        // ttylink call, or the near end of a link opened from here.
        if f.dest != self.node.call
            && !self.mailbox_calls.contains(&f.dest)
            && self.ttylink_call.as_ref() != Some(&f.dest)
            && self.convers_call.as_ref() != Some(&f.dest)
            && !self.links.contains_key(&(f.dest.clone(), f.source.clone()))
        {
            return;
        }
        let remote = f.source.clone();
        let key: LinkKey = (f.dest.clone(), remote.clone());
        // The node's link to a neighbor belongs on the neighbor's port, as
        // its NET/ROM traffic goes by that link.
        let on = self.link_port.get(&key).copied().or_else(|| {
            if f.dest == self.node.call { self.port_of.get(&remote).copied() } else { None }
        });
        if on.is_some_and(|on| on != port) {
            // This link is on another port: the frame isn't its. A connect
            // request is told no here, and the link goes on as it was.
            tracing::debug!(
                event = "ax25.frame_from_another_port", neighbor = %remote, local = %f.dest,
                port = %self.port_names.get(port).map_or("", String::as_str),
                "ax25: frame for a link on another port; ignored",
            );
            if let Control::U { kind: Unnumbered::Sabm | Unnumbered::Sabme, pf } = f.control {
                let dm = Frame {
                    dest: remote.clone(),
                    source: f.dest.clone(),
                    digis: vec![],
                    command: false,
                    control: Control::U { kind: Unnumbered::Dm, pf },
                    pid: None,
                    info: vec![],
                };
                self.transmit_on(port, &remote, &dm).await;
            }
            return;
        }
        let params = self.params_on(port);
        let sabm =
            matches!(f.control, Control::U { kind: Unnumbered::Sabm | Unnumbered::Sabme, .. });
        if sabm && !self.links.contains_key(&key) && self.stopping {
            // Stopping: no new link.
            let Control::U { pf, .. } = f.control else { unreachable!() };
            let dm = Frame {
                dest: remote.clone(),
                source: f.dest.clone(),
                digis: vec![],
                command: false,
                control: Control::U { kind: Unnumbered::Dm, pf },
                pid: None,
                info: vec![],
            };
            self.transmit_on(port, &remote, &dm).await;
            return;
        }
        if sabm && !self.links.contains_key(&key) {
            // The far end starts a link here: a cancelled open's guard gives
            // way. (A link disconnecting here took this frame already.)
            self.admit(&key, port);
        }
        self.link_port.entry(key.clone()).or_insert(port);
        let link = self
            .links
            .entry(key.clone())
            .or_insert_with(|| Link::new(key.0.clone(), remote, params));
        let now = Instant::now();
        let mut evs = link.receive(&f, now);
        // A new link or an SABM reset can arrive while the driver is
        // already busy. Announce RNR after the UA in that case.
        if self.busy && link.state() == State::Connected {
            evs.extend(link.set_busy(true, now));
        }
        self.on_link_events(&key, evs).await;
        // TEST, repeated DISC and other stateless exchanges can require a
        // reply on this port without ever entering a connected state.
        if self.links.get(&key).is_some_and(|l| l.state() == State::Disconnected) {
            self.links.remove(&key);
            self.link_port.remove(&key);
        }
    }

    /// Sets the links busy when sessions fall behind, and clears them when
    /// they catch up.
    async fn check_busy(&mut self) {
        let queued = self.queued.load(Ordering::Relaxed);
        let busy = if self.busy { queued > BUSY_LOW } else { queued > BUSY_HIGH };
        if busy == self.busy {
            return;
        }
        self.busy = busy;
        tracing::info!(
            event = "ax25.receiver_busy_changed",
            backlog = queued,
            busy,
            "ax25: receiver busy changed",
        );
        let now = Instant::now();
        let keys: Vec<LinkKey> = self.links.keys().cloned().collect();
        for k in keys {
            let evs = self.links.get_mut(&k).map(|l| l.set_busy(busy, now)).unwrap_or_default();
            self.on_link_events(&k, evs).await;
        }
    }

    /// Handles a link's events in order, except that NET/ROM data is passed
    /// up only once this batch's frames are on the wire. The link numbered
    /// those already; whatever NET/ROM sends in answer is numbered after them
    /// and goes out at once, so passing the data up first would send it ahead
    /// of them, out of sequence (seen against JNOS: N(S) 1 before 0, then REJ
    /// and resends).
    ///
    /// Text (PID 0xF0) is the mailbox's. On the station's call the session
    /// starts with the link; on the node's, with the first text, since the
    /// link alone doesn't say whether the caller wants the node or the BBS.
    async fn on_link_events(&mut self, key: &LinkKey, evs: Vec<Event>) {
        let (local, neighbor) = (&key.0, &key.1);
        let node_call = *local == self.node.call;
        let mut received = Vec::new();
        for e in evs {
            match e {
                Event::Transmit(f) => match self.link_port.get(key) {
                    Some(&idx) => self.transmit_on(idx, neighbor, &f).await,
                    None => self.transmit(neighbor, &f).await,
                },
                Event::Data { pid: PID_NETROM, data } if node_call => {
                    self.netrom_links.insert(key.clone());
                    received.push(data);
                }
                Event::Data { pid: PID_NONE, data } => {
                    // A final CR may cross the goodbye before its ACK.
                    // The link still handles ACKs and NET/ROM traffic.
                    if self.closing.contains(key) {
                        continue;
                    }
                    if !self.direct.contains_key(key) {
                        if self.stopping {
                            continue;
                        }
                        self.start_direct(key);
                    }
                    self.deliver_direct(key, data);
                }
                Event::Data { pid, .. } => {
                    tracing::debug!(
                        event = "ax25.unknown_pid", %neighbor, %local, pid,
                        "ax25: data with a PID nothing here handles; ignored",
                    )
                }
                Event::Connected => {
                    tracing::info!(event = "ax25.link_up", %neighbor, %local, "ax25: link up");
                    if let Some((reply, t)) = self.connecting_links.remove(key) {
                        // Ours: its terminal was waiting for it.
                        let _ = reply.send(Ok(t));
                    } else if !node_call && !self.direct.contains_key(key) {
                        self.start_direct(key);
                    }
                }
                Event::Disconnected(why) => {
                    tracing::info!(
                        event = "ax25.link_down", %neighbor, %local, reason = why,
                        "ax25: link down",
                    );
                    // Everything about this link ends with it: its session,
                    // if it has one, reads the end and finishes, and the
                    // next link between the same two starts afresh (whether
                    // it carries NET/ROM is its own to show).
                    if let Some((reply, _)) = self.connecting_links.remove(key) {
                        let _ = reply.send(Err(why.to_string()));
                    }
                    // Its SABMs went unanswered to the last: an answer may
                    // still be on its way, and gets a DISC, as for an open
                    // given up.
                    if why == "no answer" {
                        self.remember_cancelled(key, Instant::now());
                    }
                    self.direct.remove(key);
                    self.closing.remove(key);
                    self.draining.remove(key);
                    self.netrom_links.remove(key);
                    self.abandoned.remove(&Chan::Link(key.clone()));
                    self.links.remove(key);
                    if let Some(port) = self.link_port.remove(key) {
                        Box::pin(self.open_waiting(&(key.clone(), port))).await;
                    }
                    // Unanswered, or out of retries: not a goodbye.
                    if node_call && (why == "no answer" || why.starts_with("link failed")) {
                        Box::pin(self.lost_neighbor(neighbor, why)).await;
                    }
                }
            }
        }
        for data in received {
            let outs = self.node.receive(neighbor, &data, Instant::now());
            Box::pin(self.on_node(outs)).await;
        }
    }

    /// A direct session on `key`'s link: the mailbox, or on the ttylink
    /// call a message for the sysop.
    fn start_direct(&mut self, key: &LinkKey) {
        let (local, user) = key;
        tracing::info!(
            event = "ax25.incoming_session", %user, %local, "ax25: incoming session",
        );
        let t = self.new_terminal(Chan::Link(key.clone()), format!("ax25 {user} to {local}"));
        let what = if self.ttylink_call.as_ref() == Some(local) {
            Answer::Ttylink
        } else if self.convers_call.as_ref() == Some(local) {
            Answer::Conference
        } else {
            Answer::Mailbox
        };
        self.spawn_session(t, user.clone(), "ax25", what);
    }

    /// Text for `key`'s direct session. A session that has gone isn't ended
    /// here: its last writes and its Close may still be in the command
    /// queue, so only the Close or the abandonment sweep ends it.
    fn deliver_direct(&mut self, key: &LinkKey, data: Vec<u8>) {
        let Some((tx, _)) = self.direct.get(key) else { return };
        self.deliver(tx, data);
    }

    /// Hands `data` to a session, counted in the backlog until it's read
    /// (not counted if the session has gone).
    fn deliver(&self, tx: &mpsc::UnboundedSender<Vec<u8>>, data: Vec<u8>) {
        let n = data.len();
        self.queued.fetch_add(n, Ordering::Relaxed);
        if tx.send(data).is_err() {
            self.queued.fetch_sub(n, Ordering::Relaxed);
        }
    }

    /// A direct session has ended: its link is disconnected once its last
    /// words are acknowledged, unless the link carries NET/ROM too.
    fn end_direct(&mut self, key: &LinkKey) {
        if !self.netrom_links.contains(key) {
            self.closing.insert(key.clone());
        }
    }

    /// Disconnects the links waiting to, whose data has all been taken. One
    /// that has started carrying NET/ROM meanwhile stays up. One whose data
    /// hasn't moved (no frame of it acknowledged) for [`DRAIN_STALL`] is
    /// disconnected anyway, and what it still held is said in the log; so
    /// is a NET/ROM circuit closing with data left ([`Self::close_stalled_circuits`]).
    async fn close_drained(&mut self) {
        self.close_drained_at(Instant::now()).await;
        self.keep_to_budget(Instant::now()).await;
    }

    /// Counts what a terminal's write handed over, until it's acknowledged.
    fn owe(&mut self, chan: &Chan, bytes: usize) {
        if let Some(c) = self.credits.get_mut(chan) {
            c.owed += bytes;
        }
    }

    /// Gives each terminal back the allowance its acknowledged data used,
    /// and closes the allowance of each whose connection ended (its writer,
    /// if waiting, is told).
    fn settle_credits(&mut self) {
        let (circuits, direct, links, node) =
            (&self.circuits, &self.direct, &self.links, &self.node);
        self.credits.retain(|chan, credit| {
            let (now, left) = match chan {
                Chan::Circuit(c) => (circuits.get(c), node.backlog(*c)),
                Chan::Link(key) => {
                    (direct.get(key), links.get(key).map_or(0, |l| l.backlog_of(PID_NONE)))
                }
            };
            if !now.is_some_and(|(_, epoch)| *epoch == credit.epoch) {
                return false;
            }
            if credit.owed > left {
                credit.room.add_permits(credit.owed - left);
                credit.owed = left;
            }
            true
        });
    }

    /// What's kept for ended sessions, all told: draining links and closing
    /// circuits. Past [`RETAINED_BUDGET`], the largest are cut off until
    /// it fits.
    async fn keep_to_budget(&mut self, now: Instant) {
        let (mut kept, mut total) = self.retained();
        if total <= RETAINED_BUDGET {
            return;
        }
        kept.sort_by_key(|k| std::cmp::Reverse(k.bytes()));
        for k in kept {
            if total <= RETAINED_BUDGET {
                break;
            }
            match k {
                Kept::Draining(key, bytes) => {
                    total -= bytes;
                    tracing::warn!(
                        event = "ax25.drain_over_budget", neighbor = %key.1, local = %key.0, bytes,
                        "ax25: too much kept for ended sessions; disconnected with data left",
                    );
                    self.closing.remove(&key);
                    self.draining.remove(&key);
                    let evs =
                        self.links.get_mut(&key).map(|l| l.disconnect(now)).unwrap_or_default();
                    self.on_link_events(&key, evs).await;
                }
                // The link carries NET/ROM too: only the ended session's
                // text not yet sent goes; the link, its NET/ROM, and what's
                // out awaiting acknowledgement (a window at most) stay.
                Kept::Shared(key, before) => {
                    let Some(link) = self.links.get_mut(&key) else { continue };
                    link.discard_pending(|pid, _| pid == PID_NONE);
                    let bytes = before - link.backlog_of(PID_NONE);
                    total -= bytes;
                    tracing::warn!(
                        event = "ax25.ended_text_dropped", neighbor = %key.1, local = %key.0,
                        bytes,
                        "ax25: too much kept for ended sessions; their unsent text dropped",
                    );
                }
                Kept::Circuit(circuit, bytes) => {
                    total -= bytes;
                    tracing::warn!(
                        event = "netrom.drain_over_budget",
                        circuit,
                        bytes,
                        "netrom: too much kept for ended sessions; circuit cut off with data left",
                    );
                    let outs = self.node.abort(circuit, now);
                    self.on_node(outs).await;
                }
            }
        }
    }

    async fn close_drained_at(&mut self, now: Instant) {
        let netrom = &self.netrom_links;
        self.closing.retain(|k| !netrom.contains(k));
        let closing = &self.closing;
        self.draining.retain(|k, _| closing.contains(k));
        let mut ready = Vec::new();
        for key in &self.closing {
            let Some(link) = self.links.get(key) else {
                ready.push((key.clone(), 0));
                continue;
            };
            let left = link.backlog();
            if left == 0 {
                ready.push((key.clone(), 0));
                continue;
            }
            let acked = link.acked_frames();
            match self.draining.get_mut(key) {
                // Progress: data acknowledged since last seen.
                Some(seen) if seen.0 != acked => *seen = (acked, now),
                Some((_, since)) if now.duration_since(*since) >= DRAIN_STALL => {
                    ready.push((key.clone(), left))
                }
                Some(_) => {}
                None => {
                    self.draining.insert(key.clone(), (acked, now));
                }
            }
        }
        for (key, left) in ready {
            self.closing.remove(&key);
            self.draining.remove(&key);
            if left > 0 {
                tracing::warn!(
                    event = "ax25.drain_abandoned", neighbor = %key.1, local = %key.0,
                    bytes = left,
                    "ax25: nothing acknowledged while draining; disconnected with data left",
                );
            }
            let evs = self.links.get_mut(&key).map(|l| l.disconnect(now)).unwrap_or_default();
            self.on_link_events(&key, evs).await;
        }
        self.close_stalled_circuits(now).await;
    }

    /// Disconnects each NET/ROM circuit closing after its session whose data
    /// hasn't moved (no frame of it acknowledged) for [`DRAIN_STALL`], from
    /// when it began closing or last moved, and says in the log what it
    /// still held. One that's moving takes as long as it needs; a peer
    /// that stops answering ends one sooner, by the circuit's own retries.
    async fn close_stalled_circuits(&mut self, now: Instant) {
        let closing = self.node.closing();
        self.draining_circuits.retain(|c, _| closing.iter().any(|(k, _)| k == c));
        let mut stalled = Vec::new();
        for (circuit, left) in closing {
            let acked = self.node.acked_frames(circuit);
            match self.draining_circuits.get_mut(&circuit) {
                Some(seen) if seen.0 != acked => *seen = (acked, now),
                Some((_, since)) if now.duration_since(*since) >= DRAIN_STALL => {
                    stalled.push((circuit, left))
                }
                Some(_) => {}
                None => {
                    self.draining_circuits.insert(circuit, (acked, now));
                }
            }
        }
        for (circuit, bytes) in stalled {
            self.draining_circuits.remove(&circuit);
            tracing::warn!(
                event = "netrom.drain_abandoned",
                circuit,
                bytes,
                "netrom: nothing acknowledged while closing; disconnected with data left",
            );
            let outs = self.node.abort(circuit, now);
            self.on_node(outs).await;
        }
    }

    /// Takes back the copies of this node's connect request for `circuit`
    /// still queued on a link (waiting for it to open, or for its window),
    /// when the call is retried or ends; transit packets and other calls on
    /// the same link stay. A link that was opening only for it is dropped,
    /// unless it's where the retry goes (`retry_via`).
    fn discard_request(&mut self, circuit: u8, retry_via: Option<&Address>) {
        let here = &self.node.call;
        let ours = |bytes: &[u8]| {
            Packet::decode(bytes).is_some_and(|p| {
                p.opcode == Opcode::ConnectRequest && &p.origin == here && p.index == circuit
            })
        };
        for packets in self.waiting.values_mut() {
            packets.retain(|b| !ours(b));
        }
        self.waiting.retain(|_, packets| !packets.is_empty());
        let mut idle = Vec::new();
        for (key, link) in &mut self.links {
            if &key.0 != here {
                continue;
            }
            let removed = link.discard_pending(|pid, bytes| {
                pid == PID_NETROM
                    && Packet::decode(bytes).is_some_and(|p| {
                        p.opcode == Opcode::ConnectRequest
                            && &p.origin == here
                            && p.index == circuit
                    })
            });
            if removed
                && retry_via != Some(&key.1)
                && matches!(link.state(), State::AwaitingConnection | State::Disconnected)
                && link.backlog() == 0
                && !self.connecting_links.contains_key(key)
            {
                idle.push(key.clone());
            }
        }
        let now = Instant::now();
        for key in idle {
            // One that sent a SABM may yet be answered.
            if self.links.get(&key).is_some_and(|l| l.state() == State::AwaitingConnection) {
                self.remember_cancelled(&key, now);
            }
            self.links.remove(&key);
            self.link_port.remove(&key);
            self.netrom_links.remove(&key);
        }
    }

    async fn on_node(&mut self, outs: Vec<Out>) {
        let now = Instant::now();
        for o in outs {
            match o {
                Out::Send { neighbor, packet } => {
                    if !self.connecting.is_empty()
                        && let Some(p) = Packet::decode(&packet)
                        && p.opcode == Opcode::ConnectRequest
                        && p.origin == self.node.call
                    {
                        self.discard_request(p.index, Some(&neighbor));
                    }
                    let key: LinkKey = (self.node.call.clone(), neighbor.clone());
                    // A link already up stays where it is; a new one goes
                    // on the neighbor's port.
                    let Some(idx) =
                        self.link_port.get(&key).or_else(|| self.port_of.get(&neighbor)).copied()
                    else {
                        continue;
                    };
                    let params = self.params_on(idx);
                    let state = self.links.get(&key).map(Link::state);
                    // A link disconnecting on that port (ending, or a late
                    // answer's): the packets wait for its release, apart.
                    let slot = (key.clone(), idx);
                    if state == Some(State::AwaitingRelease)
                        || (state.is_none() && self.releasing.contains_key(&slot))
                    {
                        if !self.stopping {
                            self.waiting.entry(slot).or_default().push(packet);
                        }
                        continue;
                    }
                    let down = state.is_none_or(|s| s == State::Disconnected);
                    // Stopping: no new link, not even for a disconnect.
                    if down && self.stopping {
                        continue;
                    }
                    let open = down && self.admit(&key, idx);
                    self.link_port.entry(key.clone()).or_insert(idx);
                    self.netrom_links.insert(key.clone());
                    let link = self
                        .links
                        .entry(key.clone())
                        .or_insert_with(|| Link::new(key.0.clone(), neighbor.clone(), params));
                    let mut evs = Vec::new();
                    if open {
                        evs = link.connect(now);
                    }
                    evs.extend(link.send(PID_NETROM, &packet, now));
                    Box::pin(self.on_link_events(&key, evs)).await;
                }
                Out::Incoming { circuit, user, node } => {
                    tracing::info!(
                        event = "netrom.incoming_circuit", circuit, %user, %node,
                        "netrom: incoming circuit",
                    );
                    let t = self.terminal(circuit, format!("netrom {user} via {node}"));
                    self.spawn_session(t, user, "netrom", Answer::Mailbox);
                }
                Out::Connected { circuit } => {
                    if let Some((reply, t)) = self.connecting.remove(&circuit) {
                        self.discard_request(circuit, None);
                        let _ = reply.send(Ok(t));
                    }
                }
                Out::Data { circuit, data } => {
                    if let Some((tx, _)) = self.circuits.get(&circuit) {
                        self.deliver(tx, data);
                    }
                }
                Out::StrayAck { circuit, from, called } => tracing::debug!(
                    event = "netrom.stray_connect_ack", circuit, node = %from, called = %called,
                    "netrom: connect ack from another call than the one called; ignored",
                ),
                Out::Closed { circuit, reason } => {
                    tracing::info!(
                        event = "netrom.circuit_closed",
                        circuit,
                        reason,
                        "netrom: circuit closed",
                    );
                    self.circuits.remove(&circuit);
                    if let Some((reply, _)) = self.connecting.remove(&circuit) {
                        self.discard_request(circuit, None);
                        let _ = reply.send(Err(reason.to_string()));
                    }
                }
            }
        }
    }

    fn terminal(&mut self, circuit: u8, peer: String) -> RadioTerminal {
        self.new_terminal(Chan::Circuit(circuit), peer)
    }

    fn new_terminal(&mut self, chan: Chan, peer: String) -> RadioTerminal {
        let (tx, rx) = mpsc::unbounded_channel();
        let epoch = self.next_epoch;
        self.next_epoch += 1;
        match &chan {
            Chan::Circuit(c) => self.circuits.insert(*c, (tx, epoch)),
            Chan::Link(key) => self.direct.insert(key.clone(), (tx, epoch)),
        };
        // Text an ended session left on the link (one that stays up for
        // NET/ROM) counts against this one until it's acknowledged: sessions
        // one after another can't each add an allowance of their own.
        let left = match &chan {
            Chan::Link(key) => self.links.get(key).map_or(0, |l| l.backlog_of(PID_NONE)),
            Chan::Circuit(_) => 0,
        }
        .min(OUTPUT_ALLOWANCE);
        let room = Arc::new(Semaphore::new(OUTPUT_ALLOWANCE - left));
        self.credits.insert(chan.clone(), Credit { room: room.clone(), epoch, owed: left });
        RadioTerminal {
            credit: room,
            chan,
            epoch,
            rx,
            cmd: self.cmd_tx.clone(),
            buf: Vec::new(),
            after_cr: false,
            cut: None,
            peer,
            queued: self.queued.clone(),
        }
    }

    /// Whether `epoch` is the terminal now on `chan`.
    fn current(&self, chan: &Chan, epoch: u64) -> bool {
        let now = match chan {
            Chan::Circuit(c) => self.circuits.get(c),
            Chan::Link(key) => self.direct.get(key),
        };
        now.is_some_and(|(_, g)| *g == epoch)
    }

    /// Closes circuits, and direct sessions' links, whose terminal has gone
    /// without saying so (F73). A terminal that has just ended has its last
    /// writes and its own close in the command queue still, so it's given
    /// [`ABANDON_GRACE`] for those first: closing for it at once would cut
    /// off its last words.
    async fn close_abandoned(&mut self) {
        self.close_abandoned_at(Instant::now()).await;
    }

    /// Gives up the connects whose callers have stopped waiting (their
    /// reply channel closed: while a connect is opening, the driver holds
    /// its terminal, so that's the only sign).
    async fn cancel_opens(&mut self, now: Instant) {
        // Cancelled opens past their time are forgotten.
        self.cancelled_links.retain(|_, until| *until > now);
        let cancelled: Vec<_> = self
            .connecting
            .iter()
            .filter(|(_, (reply, _))| reply.is_closed())
            .map(|(&c, _)| c)
            .collect();
        for c in cancelled {
            let outs = self.node.abort(c, now);
            self.on_node(outs).await;
        }
        let cancelled: Vec<_> = self
            .connecting_links
            .iter()
            .filter(|(_, (reply, _))| reply.is_closed())
            .map(|(key, _)| key.clone())
            .collect();
        for key in cancelled {
            if self.netrom_links.contains(&key) {
                self.connecting_links.remove(&key);
                self.direct.remove(&key);
            } else {
                // No more SABM; but its answer may be on the way already.
                self.remember_cancelled(&key, now);
                self.on_link_events(&key, vec![Event::Disconnected("connect cancelled")]).await;
            }
        }
    }

    /// Whether a new link between `key`'s calls may start on `port`: the
    /// one rule for every way a link begins (`C`, forwarding, a NET/ROM
    /// call, an incoming SABM). Not while a link there is disconnecting:
    /// its DISC is out, and the UA that answers it can't be told from one
    /// answering a new SABM. A cancelled open there, which sent no DISC,
    /// gives way to the new link, which takes whatever UA comes next.
    fn admit(&mut self, key: &LinkKey, port: usize) -> bool {
        let slot = (key.clone(), port);
        if self.releasing.contains_key(&slot) {
            return false;
        }
        self.cancelled_links.remove(&slot);
        true
    }

    /// Remembers that the link `key`, opening, was given up: a UA on its
    /// port for a while yet is the answer to a SABM it sent.
    fn remember_cancelled(&mut self, key: &LinkKey, now: Instant) {
        let Some(&port) = self.link_port.get(key) else { return };
        self.cancelled_links.retain(|_, until| *until > now);
        self.cancelled_links.insert((key.clone(), port), now + 2 * self.params_on(port).t1);
    }

    /// A frame for a link that's only disconnecting, or the UA to a link out
    /// given up before it came, if `f` is one. The UA must be what would
    /// have connected the link (F set, as the link itself requires): then
    /// the far end has the link up, so it's taken up here, apart from any
    /// other link between the same calls, and disconnected at once, with
    /// the link's own retries and no session.
    async fn late_answer(&mut self, port: usize, f: &Frame) -> bool {
        let key: LinkKey = (f.dest.clone(), f.source.clone());
        let slot = (key.clone(), port);
        let now = Instant::now();
        if let Some(link) = self.releasing.get_mut(&slot) {
            let evs = link.receive(f, now);
            self.on_releasing_events(&slot, evs).await;
            return true;
        }
        if !matches!(f.control, Control::U { kind: Unnumbered::Ua, .. })
            || !self.cancelled_links.get(&slot).is_some_and(|until| *until > now)
        {
            return false;
        }
        let mut link = Link::new(key.0.clone(), key.1.clone(), self.params_on(port));
        // Its SABM went before.
        let _ = link.connect(now);
        let _ = link.receive(f, now);
        if link.state() != State::Connected {
            // Not an answer that connects (F clear): the next may be.
            return true;
        }
        self.cancelled_links.remove(&slot);
        tracing::info!(
            event = "ax25.late_answer_disconnected", neighbor = %f.source, local = %f.dest,
            port = %self.port_names.get(port).map_or("", String::as_str),
            "ax25: answer to a connect given up; disconnecting",
        );
        let evs = link.disconnect(now);
        self.releasing.insert(slot.clone(), link);
        self.on_releasing_events(&slot, evs).await;
        true
    }

    /// A disconnecting link's events: its frames go out on its port, and it
    /// is gone once down. Anything else (data) has no one to go to.
    async fn on_releasing_events(&mut self, slot: &(LinkKey, usize), evs: Vec<Event>) {
        for e in evs {
            match e {
                Event::Transmit(frame) => self.transmit_on(slot.1, &slot.0.1, &frame).await,
                Event::Disconnected(_) => {
                    self.releasing.remove(slot);
                    self.open_waiting(slot).await;
                }
                _ => {}
            }
        }
    }

    /// A link's release on `slot` is done (a late answer's, or one ending
    /// normally): the NET/ROM packets that waited for it go on a new link
    /// there, once, if any are still wanted and the node isn't stopping.
    /// (A call given up meanwhile took its request back, `discard_request`.)
    async fn open_waiting(&mut self, slot: &(LinkKey, usize)) {
        let Some(packets) = self.waiting.remove(slot) else { return };
        let (key, port) = slot;
        if packets.is_empty() || self.stopping || self.links.contains_key(key) {
            return;
        }
        if !self.admit(key, *port) {
            self.waiting.insert(slot.clone(), packets);
            return;
        }
        let now = Instant::now();
        let mut link = Link::new(key.0.clone(), key.1.clone(), self.params_on(*port));
        let mut evs = link.connect(now);
        for packet in &packets {
            evs.extend(link.send(PID_NETROM, packet, now));
        }
        self.links.insert(key.clone(), link);
        self.link_port.insert(key.clone(), *port);
        self.netrom_links.insert(key.clone());
        Box::pin(self.on_link_events(key, evs)).await;
    }

    async fn tick_releasing(&mut self, now: Instant) {
        let slots: Vec<(LinkKey, usize)> = self.releasing.keys().cloned().collect();
        for slot in slots {
            let evs = self.releasing.get_mut(&slot).map(|l| l.tick(now)).unwrap_or_default();
            self.on_releasing_events(&slot, evs).await;
        }
    }

    async fn close_abandoned_at(&mut self, now: Instant) {
        self.cancel_opens(now).await;
        let gone: Vec<Chan> = self
            .circuits
            .iter()
            .filter(|(c, (tx, _))| tx.is_closed() && !self.connecting.contains_key(c))
            .map(|(c, _)| Chan::Circuit(*c))
            .chain(
                self.direct
                    .iter()
                    .filter(|(_, (tx, _))| tx.is_closed())
                    .map(|(k, _)| Chan::Link(k.clone())),
            )
            .collect();
        // Those that have closed properly since are forgotten.
        self.abandoned.retain(|c, _| gone.contains(c));
        for chan in gone {
            let since = *self.abandoned.entry(chan.clone()).or_insert(now);
            if now.duration_since(since) < ABANDON_GRACE {
                continue;
            }
            self.abandoned.remove(&chan);
            match chan {
                Chan::Circuit(circuit) => {
                    self.circuits.remove(&circuit);
                    let outs = self.node.close(circuit, now);
                    self.on_node(outs).await;
                }
                Chan::Link(key) => {
                    self.direct.remove(&key);
                    self.end_direct(&key);
                }
            }
        }
    }

    /// A mailbox session for `user`, a NET/ROM circuit's or a direct AX.25
    /// connection's (`service` is `netrom` or `ax25`), or with `ttylink` a
    /// message for the sysop. Each takes a place under `[limits]` and shows
    /// in `status`, as a TCP connection does.
    fn spawn_session(
        &self,
        mut t: RadioTerminal,
        user: Address,
        service: &'static str,
        what: Answer,
    ) {
        use tracing::Instrument;
        let (cx, fwd, registry) = (self.mailbox.clone(), self.fwd.clone(), self.registry.clone());
        let places = self.registry.admission(service);
        let span = ferrite_mailbox::connection_span(service, &user.to_string());
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let session = async {
                let Some(_place) = places.try_admit() else {
                    tracing::warn!(
                        event = "daemon.connection_refused_limit", service, peer = %user,
                        "daemon: connection refused: too many at once ([limits])",
                    );
                    t.write_text("Too many sessions at once; try again later.\n").await?;
                    return Ok(());
                };
                let _shown = registry.session(service, &user.to_string());
                let Ok(call) = user.to_string().parse::<ferrite_core::Callsign>() else {
                    t.write_text("Not a callsign.\n").await?;
                    return Ok(());
                };
                match what {
                    Answer::Ttylink => {
                        return ferrite_mailbox::ttylink::leave_message(&mut t, &cx, call).await;
                    }
                    Answer::Conference => {
                        return ferrite_mailbox::conference(&mut t, &cx, call).await;
                    }
                    Answer::Mailbox => {}
                }
                match ferrite_mailbox::run(&mut t, &cx, Identity::Callsign(call)).await? {
                    Ended::Forwarding { login, sid } => {
                        crate::forward::answer(&mut t, &fwd, &login, &sid, service).await
                    }
                    ended if service == "ax25" => tracing::info!(
                        event = "ax25.session_ended", %user, reason = ended.reason(),
                        "ax25: session ended",
                    ),
                    ended => tracing::info!(
                        event = "netrom.session_ended", %user, reason = ended.reason(),
                        "netrom: session ended",
                    ),
                }
                Ok(())
            };
            let result = session.instrument(span.clone()).await;
            span.in_scope(|| crate::listen::log_closed(&result, started));
        });
    }

    /// A direct AX.25 connection out: the link from `local` to `dest` on
    /// the port named `port`, its terminal handed over once it's up.
    async fn open_link(
        &mut self,
        local: Address,
        port: &str,
        dest: Address,
        reply: oneshot::Sender<Result<RadioTerminal, String>>,
        now: Instant,
    ) {
        if reply.is_closed() {
            return;
        }
        self.cancel_opens(now).await;
        let Some(idx) = self.port_names.iter().position(|p| p.eq_ignore_ascii_case(port)) else {
            // Saying which there are, since a user can't look them up.
            let names = self.port_names.join(", ");
            let _ = reply.send(Err(format!(
                "there's no port {port} (the ports here: {names}; C node alone goes by NET/ROM)"
            )));
            return;
        };
        // A neighbor is reached on its own port only: moving it would send
        // its NET/ROM traffic the wrong way.
        let elsewhere = self.neighbors.iter().any(|(n, _)| *n == dest)
            && self.port_of.get(&dest).is_some_and(|&i| i != idx);
        if elsewhere {
            let _ = reply.send(Err(format!("{dest} is on another port")));
            return;
        }
        let key: LinkKey = (local.clone(), dest.clone());
        let busy = self.links.get(&key).is_some_and(|l| l.state() != State::Disconnected)
            || self.direct.contains_key(&key);
        if busy {
            let _ = reply.send(Err(format!("already connected to {dest}")));
            return;
        }
        if !self.admit(&key, idx) {
            let _ = reply.send(Err(format!(
                "still disconnecting from {dest} on {port}; try again in a moment"
            )));
            return;
        }
        let params = self.params_on(idx);
        self.link_port.insert(key.clone(), idx);
        let t = self.new_terminal(Chan::Link(key.clone()), format!("ax25 {dest} on {port}"));
        self.connecting_links.insert(key.clone(), (reply, t));
        let link =
            self.links.entry(key.clone()).or_insert_with(|| Link::new(local, dest.clone(), params));
        let evs = link.connect(now);
        self.on_link_events(&key, evs).await;
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        let now = Instant::now();
        match cmd {
            Cmd::Connect { reply, .. } if reply.is_closed() => {}
            Cmd::Connect { user, dest, reply } => match self.node.connect(&user, &dest, now) {
                Ok((circuit, outs)) => {
                    let t = self.terminal(circuit, format!("netrom {dest}"));
                    self.connecting.insert(circuit, (reply, t));
                    self.on_node(outs).await;
                }
                Err(e) => {
                    let _ = reply.send(Err(e.to_string()));
                }
            },
            Cmd::ConnectAx25 { local, port, dest, reply } => {
                self.open_link(local, &port, dest, reply, now).await
            }
            Cmd::Send { chan, epoch, data } => {
                let current = self.current(&chan, epoch);
                match chan {
                    Chan::Circuit(circuit) if !current => tracing::debug!(
                        event = "netrom.data_after_end",
                        circuit,
                        "netrom: data from an ended session; dropped",
                    ),
                    Chan::Circuit(circuit) => {
                        self.owe(&Chan::Circuit(circuit), data.len());
                        let outs = self.node.send(circuit, &data, now);
                        self.on_node(outs).await;
                    }
                    Chan::Link((local, neighbor)) if !current => tracing::debug!(
                        event = "ax25.data_after_end", %neighbor, %local,
                        "ax25: data from an ended session; dropped",
                    ),
                    Chan::Link(key) => {
                        self.owe(&Chan::Link(key.clone()), data.len());
                        let evs = self
                            .links
                            .get_mut(&key)
                            .map(|l| l.send(PID_NONE, &data, now))
                            .unwrap_or_default();
                        self.on_link_events(&key, evs).await;
                    }
                }
            }
            // Once, and only by the terminal that has the circuit (or link) now.
            Cmd::Close { chan, epoch } => {
                if !self.current(&chan, epoch) {
                    return;
                }
                match chan {
                    Chan::Circuit(circuit) => {
                        self.circuits.remove(&circuit);
                        let outs = self.node.close(circuit, now);
                        self.on_node(outs).await;
                    }
                    Chan::Link(key) => {
                        self.direct.remove(&key);
                        self.end_direct(&key);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First circuit numbers vary, index and ID alike, and an ID is never 0:
    /// a restart doesn't begin where the last run did (20 draws all alike,
    /// in either: about 1 in 10^45).
    #[test]
    fn first_circuits_vary() {
        let draws: Vec<(u8, u8)> = (0..20).map(|_| first_circuit()).collect();
        let indexes: HashSet<u8> = draws.iter().map(|d| d.0).collect();
        let ids: HashSet<u8> = draws.iter().map(|d| d.1).collect();
        assert!(!ids.contains(&0));
        assert!(indexes.len() > 1 && ids.len() > 1, "{draws:?}");
    }

    /// #27: a NET/ROM call is waited for as long as all its tries take, and
    /// a margin: with the defaults (30 s, 5 retries), the sixth try, at
    /// 150 s, still has its answer heard.
    #[test]
    fn a_call_is_waited_for_through_all_its_tries() {
        let s = Duration::from_secs;
        assert_eq!(connect_wait(s(30), 5), s(210));
        assert_eq!(connect_wait(s(1), 1), s(32));
        assert_eq!(connect_wait(s(u64::MAX / 2), u32::MAX), Duration::MAX, "no overflow");
        // The defaults as configured: the last try, at timeout x retries,
        // is inside the wait.
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let wait = connect_wait(s(cfg.timeout_seconds), cfg.retries);
        assert!(wait > s(cfg.timeout_seconds * u64::from(cfg.retries)), "{wait:?}");
    }

    /// A direct AX.25 call is waited for as long as its port's link tries,
    /// and a margin: 298 s with the defaults, whose eleventh SABM goes at
    /// 238 s, past the two minutes it was once given. Each port by its own
    /// settings, and whatever they are, without overflowing.
    #[test]
    fn a_direct_call_is_waited_for_through_all_its_link_tries() {
        let port: Axip =
            toml::from_str("name = 'A'\nkind = 'udp'\npeer = '127.0.0.1:1'\nneighbor = 'Q2XYZ-7'")
                .unwrap();
        let params = link_params(&port);
        assert_eq!(ax25_wait(&params), Duration::from_secs(298));
        let quick = LinkParams { t1: Duration::from_millis(2500), ..params };
        assert_eq!(ax25_wait(&quick), Duration::from_millis(277_500));
        let most = LinkParams { t1: Duration::MAX, n2: u32::MAX, ..params };
        assert_eq!(ax25_wait(&most), Duration::MAX);
    }

    /// `connect_ax25` waits as long as the port it's asked for says (by
    /// name, in any case), and for a port that isn't there, the longest.
    /// Here nothing ever answers.
    #[tokio::test]
    async fn a_direct_call_waits_by_its_port() {
        let (cmd, mut cmds) = mpsc::channel(8);
        let held = tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Some(c) = cmds.recv().await {
                kept.push(c);
            }
            kept.len()
        });
        let waits = [
            ("FAST".to_string(), Duration::from_millis(50)),
            ("SLOW".to_string(), Duration::from_secs(60)),
        ];
        let h = NodeHandle {
            cmd,
            call: Address::parse("Q1ABC-7").unwrap(),
            connect_wait: Duration::from_secs(120),
            ax25_waits: Arc::from(waits),
        };
        let (local, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let call = |port: &'static str| h.connect_ax25(local.clone(), port, far.clone());
        let fast = tokio::time::timeout(Duration::from_secs(10), call("fast")).await;
        let Ok(Err(e)) = fast else { panic!("not given up by its port's wait") };
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        for port in ["SLOW", "nope"] {
            let wait = tokio::time::timeout(Duration::from_millis(300), call(port)).await;
            assert!(wait.is_err(), "{port} not waited for");
        }
        assert_eq!(h.ax25_wait_on("nope"), Duration::from_secs(60));
        let none = NodeHandle { ax25_waits: Arc::from([]), ..h.clone() };
        assert_eq!(none.ax25_wait_on("FAST"), ax25_wait(&LinkParams::default()));
        drop((h, none));
        assert_eq!(held.await.unwrap(), 3, "each asked for once");
    }

    /// A started node waits on each of its ports by that port's settings.
    #[tokio::test]
    async fn a_started_node_waits_by_each_ports_settings() {
        let (d, _cmds) = driver();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let mut ports: Vec<Axip> = Vec::new();
        let mut peers = Vec::new();
        for (name, neighbor, more) in
            [("TO-Q2XYZ", "Q2XYZ-7", ""), ("TO-Q3DEF", "Q3DEF-7", "t1_ms = 2500\nretries = 12")]
        {
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let at = peer.local_addr().unwrap();
            let port = format!("name = '{name}'\nkind = 'udp'\npeer = '{at}'\n");
            let port = format!("{port}bind = '127.0.0.1:0'\nneighbor = '{neighbor}'\n{more}");
            ports.push(toml::from_str(&port).unwrap());
            peers.push(peer);
        }
        let resolver: Resolver =
            Arc::new(|_, _| Box::pin(async { Err(io::Error::other("no lookups in tests")) }));
        let (stop, rx) = watch::channel(false);
        let (handle, radio) =
            start_with(resolver, &cfg, &ports, None, d.mailbox, d.fwd, d.registry, rx)
                .await
                .unwrap();
        let radio = tokio::spawn(radio);
        for p in &ports {
            assert_eq!(handle.ax25_wait_on(&p.name), ax25_wait(&link_params(p)), "{}", p.name);
        }
        assert_ne!(handle.ax25_wait_on("TO-Q2XYZ"), handle.ax25_wait_on("TO-Q3DEF"));
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
    }

    /// A terminal for circuit 7 (generation 1) with `parts` already
    /// received, and the command queue (of `slots`) it writes to.
    fn terminal(parts: &[&[u8]], slots: usize) -> (RadioTerminal, mpsc::Receiver<Cmd>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (cmd, commands) = mpsc::channel(slots);
        let mut n = 0;
        for part in parts {
            n += part.len();
            tx.send(part.to_vec()).unwrap();
        }
        let t = RadioTerminal {
            chan: Chan::Circuit(7),
            epoch: 1,
            rx,
            cmd,
            buf: Vec::new(),
            after_cr: false,
            cut: None,
            peer: "test".into(),
            queued: Arc::new(AtomicUsize::new(n)),
            credit: Arc::new(Semaphore::new(OUTPUT_ALLOWANCE)),
        };
        (t, commands)
    }

    async fn lines(parts: &[&[u8]]) -> Vec<String> {
        let (mut t, _rx) = terminal(parts, 4);
        let mut out = Vec::new();
        while let Some(l) = t.read_line().await.unwrap() {
            out.push(l);
        }
        out
    }

    /// F72: the same input split at every point reads as the same lines; a
    /// bare CR still ends a line at once.
    #[tokio::test]
    async fn line_endings_across_packets() {
        let input = b"one\r\ntwo\rthree\nfour\r\n";
        let whole = lines(&[input]).await;
        assert_eq!(whole, ["one", "two", "three", "four"]);
        for i in 1..input.len() {
            let (a, b) = input.split_at(i);
            assert_eq!(lines(&[a, b]).await, whole, "split at {i}");
        }
        assert_eq!(lines(&[b"one\r", b"\ntwo\r"]).await, ["one", "two"]);
        assert_eq!(lines(&[b"one\r", b"\r"]).await, ["one", ""], "CR CR is an empty line");
    }

    /// S14: a line past MAX_LINE keeps its first MAX_LINE bytes, and the
    /// rest is dropped up to its line ending, never read as a line of its
    /// own; however it arrives. A line of exactly MAX_LINE is whole.
    #[tokio::test]
    async fn a_long_line_is_cut_not_split() {
        let long = vec![b'x'; MAX_LINE + 2000];
        let mut input = long.clone();
        input.extend_from_slice(b"\rnext\r");
        let want = ["x".repeat(MAX_LINE), "next".into()];
        assert_eq!(lines(&[&input]).await, want, "in one packet");
        let pieces: Vec<&[u8]> = input.chunks(700).collect();
        assert_eq!(lines(&pieces).await, want, "in pieces");
        let mut exact = vec![b'y'; MAX_LINE];
        exact.extend_from_slice(b"\r");
        assert_eq!(lines(&[&exact]).await, ["y".repeat(MAX_LINE)]);
        // Cut short, and the circuit closes before its line ending.
        assert_eq!(lines(&[&long]).await, ["x".repeat(MAX_LINE)]);
    }

    /// A line read, then binary: an LF after the CR is data, kept.
    #[tokio::test]
    async fn binary_after_a_line_keeps_every_byte() {
        let (mut t, _rx) = terminal(&[b"SID\r", b"\n\x01\x02"], 4);
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("SID"));
        assert_eq!(t.read_bytes(3).await.unwrap().unwrap(), b"\n\x01\x02");
    }

    /// F73: with the command queue full, dropping the terminal still closes
    /// its circuit, after its last write.
    #[tokio::test]
    async fn the_close_survives_a_full_queue() {
        let (mut t, mut rx) = terminal(&[], 1);
        t.write_bytes(b"last").await.unwrap();
        drop(t);
        assert!(matches!(rx.recv().await, Some(Cmd::Send { chan: Chan::Circuit(7), .. })));
        let close = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
        assert!(
            matches!(close, Ok(Some(Cmd::Close { chan: Chan::Circuit(7), epoch: 1 }))),
            "close lost"
        );
    }

    /// A driver with no ports, and the command queue its terminals write to.
    fn driver() -> (Driver, mpsc::Receiver<Cmd>) {
        let store =
            ferrite_store::StoreHandle::spawn(ferrite_store::Store::open_in_memory().unwrap());
        let station =
            ferrite_routing::Station { callsign: "Q1ABC".parse().unwrap(), hosts: vec![] };
        let routes = ferrite_routing::Routes::default();
        let mailbox = Arc::new(Context::new(
            store.clone(),
            Arc::new(routes.clone()),
            station.clone(),
            None,
            Default::default(),
        ));
        let fwd = Arc::new(Forwarder {
            store,
            routes: ferrite_core::Live::new(routes),
            station,
            hierarchy: "Q1ABC".into(),
            hold_older_than: ferrite_core::Live::new(None),
            session_limit: ferrite_core::Live::new(std::time::Duration::from_secs(3600)),
            sessions: Default::default(),
        });
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'").unwrap();
        let registry = Arc::new(crate::registry::Registry::new("test".into(), &config));
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let d = Driver {
            node: Node::new(Address::parse("Q1ABC-7").unwrap(), "QNODE", NodeParams::default()),
            neighbors: Vec::new(),
            ports: Vec::new(),
            resolved: mpsc::unbounded_channel().0,
            resolver: Arc::new(|_, _| {
                Box::pin(async { Err(io::Error::other("no lookups in tests")) })
            }),
            alive: HashMap::new(),
            silence: Duration::from_secs(6 * 30 * 60),
            port_of: HashMap::new(),
            links: HashMap::new(),
            link_port: HashMap::new(),
            port_params: Vec::new(),
            mailbox_calls: vec![
                Address::parse("Q1ABC").unwrap(),
                Address::parse("Q1ABC-4").unwrap(),
            ],
            circuits: HashMap::new(),
            direct: HashMap::new(),
            netrom_links: HashSet::new(),
            closing: HashSet::new(),
            abandoned: HashMap::new(),
            next_epoch: 1,
            connecting: HashMap::new(),
            connecting_links: HashMap::new(),
            cancelled_links: HashMap::new(),
            releasing: HashMap::new(),
            waiting: HashMap::new(),
            stopping: false,
            draining: HashMap::new(),
            draining_circuits: HashMap::new(),
            credits: HashMap::new(),
            cmd_tx,
            mailbox,
            fwd,
            registry,
            port_names: Vec::new(),
            counters: Default::default(),
            poll_answered: None,
            heard: HashMap::new(),
            queued: Arc::new(AtomicUsize::new(0)),
            busy: false,
            routes_file: None,
            every: Duration::from_secs(30 * 60),
            mail_for: None,
            ttylink_call: Some(Address::parse("Q1ABC-1").unwrap()),
            convers_call: Some(Address::parse("Q1ABC-11").unwrap()),
            heard_calls: HashMap::new(),
        };
        (d, cmd_rx)
    }

    /// A NODES broadcast asked for (`nodes broadcast`) doesn't age the
    /// table, however often it's asked for: only the scheduled one does.
    #[tokio::test]
    async fn a_requested_broadcast_doesnt_age_routes() {
        use ferrite_netrom::{Nodes, NodesEntry};
        let (mut d, _cmds) = driver();
        let (neighbor, far) =
            (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q3DEF-7").unwrap());
        let entry = NodesEntry {
            dest: far.clone(),
            alias: "QDEF".into(),
            neighbor: Address::parse("Q4GHI-7").unwrap(),
            quality: 255,
        };
        d.node.receive_nodes(&neighbor, &Nodes { alias: "QXYZ".into(), entries: vec![entry] });
        assert!(d.node.table().contains_key(&far));
        for _ in 0..20 {
            d.requested_broadcast().await;
        }
        assert!(d.node.table().contains_key(&far), "requests don't age the route");
        for _ in 0..20 {
            d.broadcast().await;
        }
        assert!(!d.node.table().contains_key(&far), "the schedule does");
    }

    /// `status` says when each configured neighbor was last heard, and
    /// when it last sent NODES; a station that isn't a neighbor isn't
    /// recorded.
    #[tokio::test]
    async fn status_says_when_a_neighbor_was_heard() {
        use ferrite_netrom::Nodes;
        let (mut d, _cmds) = driver();
        let neighbor = Address::parse("Q2XYZ-7").unwrap();
        d.neighbors.push((neighbor.clone(), "AXIP".into()));
        d.publish_links();
        let link = d.registry.status().links.remove(0);
        assert_eq!((link.last_heard, link.last_nodes), (None, None));

        let nodes = |source: &Address| Frame {
            dest: Address::parse("NODES").unwrap(),
            source: source.clone(),
            digis: vec![],
            command: true,
            control: Control::U { kind: Unnumbered::Ui, pf: false },
            pid: Some(PID_NETROM),
            info: Nodes { alias: "QXYZ".into(), entries: vec![] }.encode(),
        };
        d.on_frame(0, nodes(&Address::parse("Q5JKL-7").unwrap())).await;
        assert!(d.heard.is_empty(), "not a neighbor");
        d.on_frame(0, nodes(&neighbor)).await;
        d.publish_links();
        let link = d.registry.status().links.remove(0);
        assert!(link.last_heard.is_some() && link.last_nodes.is_some(), "{link:?}");
    }

    /// The frames through a neighbor's port, in and out, and their payload
    /// bytes, are published with its link (and sampled for the charts).
    #[tokio::test]
    async fn status_counts_the_frames_through_a_port() {
        use ferrite_netrom::Nodes;
        let (mut d, _cmds) = driver();
        let neighbor = Address::parse("Q2XYZ-7").unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = Transport::udp("127.0.0.1:0".parse().unwrap(), vec![peer.local_addr().unwrap()])
            .await
            .unwrap();
        d.ports.push(Port::fixed(Arc::new(port), peer.local_addr().unwrap()));
        d.port_names.push("AXIP".into());
        d.neighbors.push((neighbor.clone(), "AXIP".into()));
        d.port_of.insert(neighbor.clone(), 0);
        let info = Nodes { alias: "QXYZ".into(), entries: vec![] }.encode();
        let frame = Frame {
            dest: Address::parse("NODES").unwrap(),
            source: neighbor.clone(),
            digis: vec![],
            command: true,
            control: Control::U { kind: Unnumbered::Ui, pf: false },
            pid: Some(PID_NETROM),
            info: info.clone(),
        };
        d.on_frame(0, frame.clone()).await;
        d.on_frame(0, frame.clone()).await;
        d.transmit(&neighbor, &frame).await;
        d.publish_links();
        let link = d.registry.status().links.remove(0);
        let bytes = info.len() as u64;
        assert_eq!((link.frames_in, link.bytes_in), (2, 2 * bytes), "{link:?}");
        assert_eq!((link.frames_out, link.bytes_out), (1, bytes), "{link:?}");
        // A send that can't go isn't counted: no peer yet.
        let lost = Address::parse("Q3DEF-7").unwrap();
        d.ports.push(Port::fixed(d.ports[0].transport.clone(), peer.local_addr().unwrap()));
        d.ports[1].peer = None;
        d.port_of.insert(lost.clone(), 1);
        d.transmit(&lost, &frame).await;
        assert_eq!(d.counts(1), PortCount::default());
    }

    /// F76: a session that outlives its circuit (closed by the peer) can't
    /// write to or close the next circuit given the same number.
    #[tokio::test]
    async fn an_old_terminal_cant_touch_a_reused_circuit() {
        let (mut d, mut cmds) = driver();
        let mut first = d.terminal(5, "first".into());
        // The peer closes circuit 5; the first session hasn't noticed yet.
        d.on_node(vec![Out::Closed { circuit: 5, reason: "disconnected by peer" }]).await;
        let second = d.terminal(5, "second".into());
        assert_ne!(first.epoch, second.epoch);
        // The first session writes, and is told its connection ended
        // (nothing of it reaches the node), then ends.
        assert!(first.write_bytes(b"late").await.is_err());
        drop(first);
        let cmd = cmds.recv().await.unwrap();
        assert!(matches!(cmd, Cmd::Close { .. }));
        d.on_cmd(cmd).await;
        assert!(d.current(&Chan::Circuit(5), second.epoch), "the second still has circuit 5");
        // The second's own close does close it.
        drop(second);
        let cmd = cmds.recv().await.unwrap();
        d.on_cmd(cmd).await;
        assert!(!d.circuits.contains_key(&5));
    }

    /// An I frame that both opens the window (freeing a waiting frame) and
    /// carries data NET/ROM answers at once: the waiting frame goes out
    /// first. Against JNOS it went second, N(S) 1 before 0, and JNOS
    /// answered with REJ and resends.
    #[tokio::test]
    async fn a_waiting_frame_goes_out_before_the_answer_to_new_data() {
        use ferrite_netrom::{Opcode, Packet, wire::connect_request_payload};
        let (mut d, _cmds) = driver();
        let me = Address::parse("Q1ABC-7").unwrap();
        let neighbor = Address::parse("Q2XYZ-7").unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = Transport::udp("127.0.0.1:0".parse().unwrap(), vec![peer.local_addr().unwrap()])
            .await
            .unwrap();
        d.ports.push(Port::fixed(Arc::new(port), peer.local_addr().unwrap()));
        d.port_of.insert(neighbor.clone(), 0);
        d.node.add_neighbor(&neighbor, "QXYZ");
        let params = LinkParams { window: 2, ..Default::default() };
        d.port_params.push(params);

        // A link that's up, with N(S) 0 and 1 outstanding and a third waiting.
        let now = Instant::now();
        let mut link = Link::new(me.clone(), neighbor.clone(), params);
        link.connect(now);
        let ua = Frame {
            dest: me.clone(),
            source: neighbor.clone(),
            digis: vec![],
            command: false,
            control: Control::U { kind: Unnumbered::Ua, pf: true },
            pid: None,
            info: vec![],
        };
        link.receive(&ua, now);
        for data in [&b"one"[..], b"two", b"three"] {
            link.send(PID_NETROM, data, now);
        }
        d.links.insert((me.clone(), neighbor.clone()), link);

        // The neighbor acknowledges both, and in the same frame asks for a
        // circuit, which the node answers at once with a Connect Ack.
        let request = Packet {
            origin: neighbor.clone(),
            dest: me.clone(),
            ttl: 10,
            index: 1,
            id: 1,
            tx: 0,
            rx: 0,
            opcode: Opcode::ConnectRequest,
            flags: 0,
            payload: connect_request_payload(4, &Address::parse("Q2XYZ").unwrap(), &neighbor),
        };
        let i = Frame {
            dest: me,
            source: neighbor,
            digis: vec![],
            command: true,
            control: Control::I { ns: 0, nr: 2, poll: false },
            pid: Some(PID_NETROM),
            info: request.encode(),
        };
        d.on_frame(0, i).await;

        // The I frames' N(S), in the order they reached the wire. AXUDP
        // carries the frame as is: two addresses, then the control byte.
        let mut sent = Vec::new();
        let mut buf = [0u8; 1024];
        while let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(300), peer.recv_from(&mut buf)).await
        {
            if n > 14 && buf[14] & 1 == 0 {
                sent.push((buf[14] >> 1) & 7);
            }
        }
        assert_eq!(sent, [2, 3], "the waiting frame, then the Connect Ack");
    }

    /// The node table is saved and read back across a restart, aged by how
    /// long the node was down; a file that isn't one is ignored.
    #[tokio::test]
    async fn the_node_table_survives_a_restart_aged() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(ROUTES_FILE);
        let (mut d, _cmds) = driver();
        d.routes_file = Some(file.clone());
        let (neighbor, far) =
            (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q3DEF-7").unwrap());
        d.node.add_neighbor(&neighbor, "QXYZ");
        let entry = ferrite_netrom::NodesEntry {
            dest: far.clone(),
            alias: "QDEF".into(),
            neighbor: Address::parse("Q4GHI-7").unwrap(),
            quality: 255,
        };
        d.node.receive_nodes(&neighbor, &Nodes { alias: "QXYZ".into(), entries: vec![entry] });
        let before = d.node.table()[&far].routes[0].obsolescence;
        d.save_routes(1_000_000);
        assert_eq!(parse_routes(&std::fs::read_to_string(&file).unwrap()).unwrap().routes.len(), 2);

        // Restarted: the neighbor's port is set up first, as at a start.
        let restarted = |port_quality: Option<u8>| {
            let (mut d, c) = driver();
            d.routes_file = Some(file.clone());
            d.port_of.insert(neighbor.clone(), 0);
            if let Some(q) = port_quality {
                let params = NodeParams { port_quality: q, ..Default::default() };
                d.node = Node::new(d.node.call.clone(), &d.node.alias.clone(), params);
            }
            (d, c)
        };
        // Back after two broadcast intervals: two older.
        let (mut again, _c) = restarted(None);
        let two = 2 * again.every.as_secs() as i64;
        again.restore_routes(1_000_000 + two);
        assert_eq!(again.node.table()[&far].routes[0].obsolescence, before - 2);
        assert!(again.node.table().contains_key(&neighbor));
        // Back after far longer: nothing.
        let (mut late, _c) = restarted(None);
        late.restore_routes(1_000_000 + 100 * two);
        assert!(late.node.table().is_empty());
        // The neighbor's port taken out meanwhile: nothing goes through it.
        let (mut portless, _c) = driver();
        portless.routes_file = Some(file.clone());
        portless.restore_routes(1_000_000 + two);
        assert!(portless.node.table().is_empty(), "{:?}", portless.node.table());
        // A new port quality: what was figured from the old one is left
        // out, and the neighbor comes back at the new one.
        let (mut requalified, _c) = restarted(Some(100));
        requalified.restore_routes(1_000_000 + two);
        assert!(!requalified.node.table().contains_key(&far));
        assert_eq!(requalified.node.table()[&neighbor].routes[0].quality, 100);

        std::fs::write(&file, "not a routes file\n").unwrap();
        let (mut bad, _c) = driver();
        bad.routes_file = Some(file);
        bad.restore_routes(1_000_000);
        assert!(bad.node.table().is_empty());
    }

    /// F73: a circuit whose terminal went away is closed by the driver, once,
    /// even if no close command arrived; after a grace, in case it's still
    /// on its way.
    #[tokio::test]
    async fn a_vanished_terminal_is_closed() {
        let (mut d, _cmds) = driver();
        let mut t = d.terminal(9, "gone".into());
        // Its session is gone, and its Close never arrived.
        t.rx.close();
        std::mem::forget(t);
        let now = Instant::now();
        d.close_abandoned_at(now).await;
        assert!(d.circuits.contains_key(&9), "not at once: its close may be queued");
        d.close_abandoned_at(now + ABANDON_GRACE).await;
        assert!(!d.circuits.contains_key(&9));
    }

    /// A driver with one AXUDP port to `caller`, who has an account, and the
    /// socket that stands in for the caller.
    async fn direct(caller: &Address) -> (Driver, mpsc::Receiver<Cmd>, tokio::net::UdpSocket) {
        let (mut d, cmds) = driver();
        let login = caller.call().to_string();
        d.mailbox
            .store
            .call(move |s| s.transaction(|tx| tx.ensure_user(&login, Some(&login)).map(|_| ())))
            .await
            .unwrap()
            .unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = Transport::udp("127.0.0.1:0".parse().unwrap(), vec![peer.local_addr().unwrap()])
            .await
            .unwrap();
        d.ports.push(Port::fixed(Arc::new(port), peer.local_addr().unwrap()));
        d.port_of.insert(caller.clone(), 0);
        (d, cmds, peer)
    }

    /// The "Mail for:" beacon, as the test JNOS sends it: a UI frame from
    /// the station's call to MAIL, PID F0, `Mail for: ` and the mailboxes
    /// with unread mail. An excluded one is left out; none at all, no frame.
    #[tokio::test]
    async fn the_mail_for_beacon() {
        let (mut d, _cmds, peer) = direct(&Address::parse("Q2XYZ-7").unwrap()).await;
        d.port_names.push("TO-Q2".into());
        d.mail_for = Some(MailFor {
            every: Duration::from_secs(600),
            ports: vec![0],
            exclude: vec!["q5jkl".into()],
            source: Address::parse("Q1ABC").unwrap(),
        });
        d.send_mail_for().await;
        assert!(heard(&peer).await.is_empty(), "nobody has mail: no beacon");
        d.mailbox
            .store
            .call(|s| {
                s.transaction(|tx| {
                    for login in ["Q3DEF", "Q4GHI", "Q5JKL"] {
                        tx.upsert_user(&ferrite_store::UserRecord {
                            login: login.into(),
                            ..Default::default()
                        })?;
                        let area = tx.ensure_area(
                            &login.to_lowercase(),
                            None,
                            ferrite_store::AreaKind::Private,
                            false,
                        )?;
                        let m = tx.insert_message(&ferrite_store::NewMessage {
                            kind: Some('P'),
                            raw: b"Subject: hi\r\n\r\nhi\r\n".to_vec(),
                            origin: "test".into(),
                            ..Default::default()
                        })?;
                        tx.add_to_area(m, area, None)?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap()
            .unwrap();
        d.send_mail_for().await;
        let frames = heard(&peer).await;
        assert_eq!(frames.len(), 1, "{frames:?}");
        let f = &frames[0];
        assert_eq!((f.dest.to_string(), f.source.to_string()), ("MAIL".into(), "Q1ABC".into()));
        assert!(f.digis.is_empty());
        assert!(matches!(f.control, Control::U { kind: Unnumbered::Ui, .. }));
        assert_eq!(f.pid, Some(PID_NONE));
        assert_eq!(f.info, b"Mail for: q3def q4ghi");
        // Counted through its port, as any frame sent.
        let c = d.counts(0);
        assert_eq!((c.frames_out, c.bytes_out), (1, f.info.len() as u64));
    }

    /// A UI frame to NODES from `source`, with no entries.
    fn nodes_from(source: &Address) -> Frame {
        Frame {
            dest: Address::parse("NODES").unwrap(),
            source: source.clone(),
            digis: vec![],
            command: true,
            control: Control::U { kind: Unnumbered::Ui, pf: false },
            pid: Some(PID_NETROM),
            info: ferrite_netrom::Nodes { alias: "QXYZ".into(), entries: vec![] }.encode(),
        }
    }

    /// A driver with one port to Q2XYZ-7, named by DNS and found at `at`
    /// (the lookups themselves aren't made here).
    async fn named_port(at: SocketAddr) -> (Driver, mpsc::Receiver<Cmd>, Address) {
        let (mut d, cmds) = driver();
        let neighbor = Address::parse("Q2XYZ-7").unwrap();
        let transport =
            Arc::new(Transport::udp("127.0.0.1:0".parse().unwrap(), vec![at]).await.unwrap());
        let by_peer: Arc<std::sync::RwLock<HashMap<SocketAddr, usize>>> = Default::default();
        by_peer.write().unwrap().insert(at, 0);
        d.ports.push(Port {
            shared: Shared::of(&transport),
            transport,
            peer: Some(at),
            by_peer,
            lookup: Some(Lookup {
                name: "q2xyz.example.org:10093".into(),
                v4: true,
                raw: false,
                due: Instant::now() + LOOKUP_EVERY,
                running: true,
                failing: false,
            }),
        });
        d.port_names.push("TO-Q2XYZ".into());
        d.port_of.insert(neighbor.clone(), 0);
        d.node.add_neighbor(&neighbor, "QXYZ");
        d.neighbors.push((neighbor.clone(), "QXYZ".into()));
        d.alive.insert(neighbor.clone(), Instant::now());
        (d, cmds, neighbor)
    }

    /// A peer named by DNS whose address moves is followed: frames go to
    /// the new address and are taken from it, not the old; status says
    /// where. A lookup that fails keeps the address in use. A new address
    /// another port on the socket already has isn't taken.
    #[tokio::test]
    async fn a_peer_on_dynamic_dns_is_followed() {
        let old = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let new = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (old_at, new_at) = (old.local_addr().unwrap(), new.local_addr().unwrap());
        let (mut d, _cmds, neighbor) = named_port(old_at).await;
        let frame = nodes_from(&d.node.call.clone());

        d.on_resolved(0, Ok(new_at));
        let l = d.ports[0].lookup.clone().unwrap();
        assert!(!l.running && !l.failing, "{l:?}");
        assert_eq!(d.ports[0].peer, Some(new_at));
        let by_peer = d.ports[0].by_peer.read().unwrap().clone();
        assert_eq!(by_peer, HashMap::from([(new_at, 0)]), "frames from the new address are its");
        d.transmit_on(0, &neighbor, &frame).await;
        assert_eq!(heard(&new).await, vec![frame.clone()]);
        assert!(heard(&old).await.is_empty(), "nothing to the old address");
        let here = d.ports[0].transport.local_addr().unwrap();
        old.send_to(&frame.encode_with_fcs(), here).await.unwrap();
        assert!(matches!(
            d.ports[0].transport.recv().await.unwrap(),
            Received::Dropped { why: "not a configured peer", .. }
        ));
        d.publish_links();
        let link = d.registry.status().links.remove(0);
        assert_eq!(link.address, Some(new_at.to_string()));

        d.ports[0].lookup.as_mut().unwrap().running = true;
        d.on_resolved(0, Err(io::Error::other("no such host")));
        let l = d.ports[0].lookup.clone().unwrap();
        assert!(l.failing && !l.running, "{l:?}");
        assert!(l.due <= Instant::now() + LOOKUP_RETRY, "tried again soon");
        assert_eq!(d.ports[0].peer, Some(new_at), "the last address stays in use");
        d.on_resolved(0, Ok(new_at));
        assert!(!d.ports[0].lookup.as_ref().unwrap().failing, "resolving again");

        // A second port on the same socket, at the old address.
        let mut other = d.ports[0].clone();
        other.peer = Some(old_at);
        other.lookup = None;
        d.ports.push(other);
        d.port_names.push("TO-Q4GHI".into());
        d.refresh_peers(0);
        d.ports[0].lookup.as_mut().unwrap().running = true;
        d.on_resolved(0, Ok(old_at));
        assert_eq!(d.ports[0].peer, Some(new_at), "another port's address isn't taken");
        let l = d.ports[0].lookup.clone().unwrap();
        assert!(!l.running && l.due <= Instant::now() + LOOKUP_RETRY, "tried again soon: {l:?}");
        let by_peer = d.ports[0].by_peer.read().unwrap().clone();
        assert_eq!(by_peer, HashMap::from([(new_at, 0), (old_at, 1)]));
    }

    /// The lookups as the driver runs them, with a resolver whose answer
    /// changes partway: a due lookup starts (one at a time), its answer
    /// comes back, and the next frame goes to the new address.
    #[tokio::test]
    async fn due_lookups_run_in_the_background_and_move_the_peer() {
        let old = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let new = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (old_at, new_at) = (old.local_addr().unwrap(), new.local_addr().unwrap());
        let (mut d, _cmds, neighbor) = named_port(old_at).await;
        let answer = Arc::new(std::sync::Mutex::new(old_at));
        let asked = Arc::new(AtomicUsize::new(0));
        let (a, n) = (answer.clone(), asked.clone());
        d.resolver = Arc::new(move |name, v4| {
            assert_eq!((name.as_str(), v4), ("q2xyz.example.org:10093", true));
            n.fetch_add(1, Ordering::SeqCst);
            let at = *a.lock().unwrap();
            Box::pin(async move { Ok(at) })
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        d.resolved = tx;
        d.ports[0].lookup.as_mut().unwrap().running = false;

        d.look_up_due();
        assert_eq!(asked.load(Ordering::SeqCst), 0, "not due yet");
        d.ports[0].lookup.as_mut().unwrap().due = Instant::now();
        *answer.lock().unwrap() = new_at;
        d.look_up_due();
        d.look_up_due();
        assert_eq!(asked.load(Ordering::SeqCst), 1, "one lookup at a time");
        let (idx, found) = rx.recv().await.unwrap();
        d.on_resolved(idx, found);
        let frame = nodes_from(&d.node.call.clone());
        d.transmit(&neighbor, &frame).await;
        assert_eq!(heard(&new).await, vec![frame]);
        assert!(heard(&old).await.is_empty());
        let l = d.ports[0].lookup.clone().unwrap();
        assert!(!l.running && l.due > Instant::now() + LOOKUP_EVERY / 2, "{l:?}");
    }

    /// N16 and R06: a link to a neighbor that fails (out of retries, or
    /// never answered) takes it for down: its open circuits end, its name
    /// is looked up again at once, and status says so. A goodbye doesn't.
    /// Any frame from it on its port brings it back up.
    #[tokio::test]
    async fn a_failed_link_takes_its_neighbor_down_until_it_is_heard() {
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut d, _cmds, neighbor) = named_port(far.local_addr().unwrap()).await;
        d.ports[0].lookup.as_mut().unwrap().running = false;
        let key: LinkKey = (d.node.call.clone(), neighbor.clone());
        let (_, outs) =
            d.node.connect(&Address::parse("Q3DEF").unwrap(), &neighbor, Instant::now()).unwrap();
        d.on_node(outs).await;

        d.on_link_events(&key, vec![Event::Disconnected("disconnected by peer")]).await;
        assert!(!d.node.is_down(&neighbor), "a goodbye isn't a failure");

        let before = Instant::now();
        d.on_link_events(&key, vec![Event::Disconnected("link failed: too many retries")]).await;
        assert!(d.node.is_down(&neighbor));
        let l = d.ports[0].lookup.clone().unwrap();
        assert!(
            l.running && l.due >= before && l.due <= Instant::now(),
            "looked up at once: {l:?}"
        );
        d.publish_links();
        assert!(d.registry.status().links[0].down);

        d.on_frame(1, nodes_from(&neighbor)).await;
        assert!(d.node.is_down(&neighbor), "its call on another port isn't it");
        d.on_frame(0, nodes_from(&neighbor)).await;
        assert!(!d.node.is_down(&neighbor), "heard again");
        d.publish_links();
        assert!(!d.registry.status().links[0].down);

        d.on_link_events(&key, vec![Event::Disconnected("no answer")]).await;
        assert!(d.node.is_down(&neighbor), "never answered");
    }

    /// R06: a configured neighbor (whose own route is always kept) not
    /// heard for as long as routes through it would last is taken for down
    /// at the scheduled broadcast; one heard within that isn't.
    #[tokio::test]
    async fn a_silent_neighbor_is_taken_down_at_the_broadcast() {
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut d, _cmds, neighbor) = named_port(far.local_addr().unwrap()).await;
        d.silence = Duration::from_secs(60);
        d.broadcast().await;
        assert!(!d.node.is_down(&neighbor), "heard lately");
        let long_ago = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
        d.alive.insert(neighbor.clone(), long_ago);
        d.broadcast().await;
        assert!(d.node.is_down(&neighbor), "silent too long");
        assert!(d.node.table().contains_key(&neighbor), "still in the table, as the last choice");
        d.on_frame(0, nodes_from(&neighbor)).await;
        assert!(!d.node.is_down(&neighbor));
        d.broadcast().await;
        assert!(!d.node.is_down(&neighbor), "heard just now");
    }

    /// Two configured neighbors, Q2XYZ-7 on port 0 and Q3DEF-7 on port 1,
    /// each with a peer listening.
    async fn two_neighbors() -> (Driver, [tokio::net::UdpSocket; 2], Address, Address) {
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (q2, q3) = (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q3DEF-7").unwrap());
        for (n, port) in [(&q2, 0), (&q3, 1)] {
            d.node.add_neighbor(n, "QN");
            d.neighbors.push((n.clone(), "QN".into()));
            d.port_of.insert(n.clone(), port);
            d.alive.insert(n.clone(), Instant::now());
        }
        (d, peers, q2, q3)
    }

    /// NODES from `source` with one entry: `dest` at `quality`.
    fn nodes_with(source: &Address, dest: &Address, quality: u8) -> Frame {
        let entry = ferrite_netrom::NodesEntry {
            dest: dest.clone(),
            alias: "QDEST".into(),
            neighbor: dest.clone(),
            quality,
        };
        Frame {
            info: Nodes { alias: "QN".into(), entries: vec![entry] }.encode(),
            ..nodes_from(source)
        }
    }

    /// R06: a neighbor's call heard on another port (anyone there could
    /// send it) doesn't keep the neighbor up: silent on its own port, it's
    /// taken for down at the broadcast all the same.
    #[tokio::test]
    async fn a_neighbors_call_on_another_port_does_not_keep_it_up() {
        let (mut d, _peers, q2, _) = two_neighbors().await;
        d.silence = Duration::from_secs(60);
        let long_ago = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
        d.alive.insert(q2.clone(), long_ago);
        let node = d.node.call.clone();
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 0, pf: false };
        d.on_frame(1, frame(&node, &q2, rr, b"")).await;
        d.on_frame(1, nodes_from(&q2)).await;
        d.broadcast().await;
        assert!(d.node.is_down(&q2), "heard only on another port");
    }

    /// NODES in a neighbor's name on another port adds no routes through it.
    #[tokio::test]
    async fn nodes_in_a_neighbors_name_on_another_port_are_ignored() {
        let (mut d, _peers, q2, _) = two_neighbors().await;
        let q4 = Address::parse("Q4GHI-7").unwrap();
        d.on_frame(1, nodes_with(&q2, &q4, 255)).await;
        assert!(!d.node.table().contains_key(&q4), "no route from the wrong port");
        d.on_frame(0, nodes_with(&q2, &q4, 255)).await;
        assert_eq!(d.node.table()[&q4].routes[0].neighbor, q2, "from its own port, learned");
    }

    /// A link to the node's call in a neighbor's name on another port is
    /// told no (DM): the node's NET/ROM traffic to the neighbor goes by its
    /// own port, not the way of whoever sent it.
    #[tokio::test]
    async fn a_neighbors_link_from_another_port_is_refused() {
        let (mut d, peers, q2, _) = two_neighbors().await;
        let node = d.node.call.clone();
        d.on_frame(1, frame(&node, &q2, sabm(), b"")).await;
        let got = heard(&peers[1]).await;
        assert!(got.iter().any(is(Unnumbered::Dm)), "{got:?}");
        assert!(!got.iter().any(is(Unnumbered::Ua)), "{got:?}");
        let key: LinkKey = (node.clone(), q2.clone());
        assert!(!d.links.contains_key(&key) && !d.link_port.contains_key(&key));
        let (_, outs) =
            d.node.connect(&Address::parse("Q5JKL").unwrap(), &q2, Instant::now()).unwrap();
        d.on_node(outs).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)), "on its own port");
        assert!(heard(&peers[1]).await.is_empty());
    }

    /// The mailbox's NODES shows the way the node would go first: with the
    /// better neighbor down, the backup.
    #[tokio::test]
    async fn the_nodes_list_puts_a_down_neighbor_last() {
        let (mut d, _peers, q2, q3) = two_neighbors().await;
        let q4 = Address::parse("Q4GHI-7").unwrap();
        d.on_frame(0, nodes_with(&q2, &q4, 255)).await;
        d.on_frame(1, nodes_with(&q3, &q4, 240)).await;
        let order = |d: &Driver| {
            let nodes = d.mailbox.nodes.lock().unwrap().clone();
            let n = nodes.into_iter().find(|n| n.call == q4.to_string()).unwrap();
            n.routes.iter().map(|r| r.0.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&d), [q2.to_string(), q3.to_string()]);
        d.node.set_down(&q2, true);
        d.publish();
        assert_eq!(order(&d), [q3.to_string(), q2.to_string()]);
    }

    /// The driver wakes for the next lookup when it's due: a failed one's
    /// retry, [`LOOKUP_RETRY`] on; one already running isn't waited for.
    #[tokio::test]
    async fn the_next_lookup_is_the_earliest_due() {
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut d, _cmds, _) = named_port(far.local_addr().unwrap()).await;
        assert!(d.next_lookup() > Instant::now() + LOOKUP_EVERY, "running: not waited for");
        let before = Instant::now();
        d.on_resolved(0, Err(io::Error::other("no such host")));
        let at = d.next_lookup();
        assert!(at >= before + LOOKUP_RETRY && at <= Instant::now() + LOOKUP_RETRY, "{at:?}");
        assert_eq!(at, d.ports[0].lookup.as_ref().unwrap().due);
    }

    /// Starts a node with two udp ports on one socket: TO-Q2XYZ to the
    /// peer at `fixed`, and TO-Q3DEF named `q3def.example.org`, looked up
    /// by `resolver`; the named one first in the config if `named_first`.
    /// Returns the stop, the registry once the driver has published its
    /// links, and the radio.
    async fn start_two(
        fixed: SocketAddr,
        resolver: Resolver,
        named_first: bool,
    ) -> (watch::Sender<bool>, Arc<crate::registry::Registry>, tokio::task::JoinHandle<()>) {
        let (d, _cmds) = driver();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let mut ports = [
            ("TO-Q2XYZ", fixed.to_string(), "Q2XYZ-7"),
            ("TO-Q3DEF", "q3def.example.org:10093".to_string(), "Q3DEF-7"),
        ];
        if named_first {
            ports.reverse();
        }
        let ports: Vec<Axip> = ports
            .into_iter()
            .map(|(name, peer, neighbor)| {
                toml::from_str(&format!(
                    "name = '{name}'\nkind = 'udp'\npeer = '{peer}'\nbind = '127.0.0.1:0'\n\
                 neighbor = '{neighbor}'"
                ))
                .unwrap()
            })
            .collect();
        let (stop, rx) = watch::channel(false);
        let registry = d.registry.clone();
        let (_handle, radio) =
            start_with(resolver, &cfg, &ports, None, d.mailbox, d.fwd, d.registry, rx)
                .await
                .unwrap();
        let radio = tokio::spawn(radio);
        for _ in 0..100 {
            if !registry.status().links.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (stop, registry, radio)
    }

    /// A neighbor whose name doesn't resolve at startup has nowhere to be
    /// sent: it starts down, and the first NODES doesn't offer it.
    #[tokio::test]
    async fn an_unresolved_neighbor_starts_down_and_is_not_advertised() {
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let resolver: Resolver =
            Arc::new(|_, _| Box::pin(async { Err(io::Error::other("no such host")) }));
        let (stop, registry, radio) = start_two(peer.local_addr().unwrap(), resolver, false).await;
        let sent = heard(&peer).await;
        let nodes: Vec<Nodes> = sent
            .iter()
            .filter(|f| f.dest.call() == "NODES")
            .filter_map(|f| Nodes::decode(&f.info))
            .collect();
        assert!(!nodes.is_empty(), "{sent:?}");
        let q3 = Address::parse("Q3DEF-7").unwrap();
        assert!(nodes.iter().all(|n| n.entries.iter().all(|e| e.dest != q3)), "{nodes:?}");
        let links = registry.status().links;
        let l = links.iter().find(|l| l.neighbor == "Q3DEF-7").unwrap();
        assert!(l.down, "{l:?}");
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
    }

    /// A name that resolves at startup to a fixed port's peer on the same
    /// socket (a DNS mix-up that may pass): the fixed port keeps its peer,
    /// whichever comes first in the config, as it can't move; the named
    /// one stays open, down and waiting, rather than gone until a restart.
    #[tokio::test]
    async fn a_name_resolving_to_a_fixed_ports_peer_waits_for_it() {
        for named_first in [false, true] {
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let at = peer.local_addr().unwrap();
            let resolver: Resolver = Arc::new(move |_, _| Box::pin(async move { Ok(at) }));
            let (stop, registry, radio) = start_two(at, resolver, named_first).await;
            let links = registry.status().links;
            assert_eq!(links.len(), 2, "named first {named_first}: {links:?}");
            let fixed = links.iter().find(|l| l.neighbor == "Q2XYZ-7").unwrap();
            assert_eq!(fixed.address, Some(at.to_string()), "named first {named_first}");
            assert!(!fixed.down, "named first {named_first}: {fixed:?}");
            let named = links.iter().find(|l| l.neighbor == "Q3DEF-7").unwrap();
            assert_eq!(named.address.as_deref(), Some("unresolved"), "{named:?}");
            assert!(named.down, "named first {named_first}: {named:?}");
            let sent = heard(&peer).await;
            assert!(sent.iter().any(|f| f.dest.call() == "NODES"), "the fixed port sends");
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
        }
    }

    /// An `[[axip]]` port from its TOML.
    fn axip(toml_text: &str) -> Axip {
        toml::from_str(toml_text).unwrap()
    }

    /// A raw peer is an address, or a host name (no port) to look up; a
    /// UDP one's name is `host:port`.
    #[test]
    fn a_raw_peer_is_an_address_or_a_name_to_look_up() {
        let raw = |peer: &str| {
            axip(&format!(
                "name = 'A'\nkind = 'ip'\npeer = '{peer}'\nsource = '192.0.2.9'\nneighbor = 'Q2XYZ-7'"
            ))
        };
        let (shared, peer) = where_from(&raw("192.0.2.1")).unwrap();
        assert_eq!(shared, Shared::Raw(Some("192.0.2.9".parse().unwrap())));
        assert!(matches!(peer, Peer::Fixed(a) if a == "192.0.2.1:0".parse().unwrap()), "{peer:?}");
        let (_, peer) = where_from(&raw(" q2xyz.example.org ")).unwrap();
        assert!(
            matches!(&peer, Peer::Named { name, v4: true, raw: true } if name == "q2xyz.example.org"),
            "{peer:?}"
        );
        let udp = axip(
            "name = 'A'\nkind = 'udp'\npeer = 'q2xyz.example.org:10093'\nbind = '127.0.0.1:0'\n\
             neighbor = 'Q2XYZ-7'",
        );
        let (_, peer) = where_from(&udp).unwrap();
        assert!(matches!(peer, Peer::Named { raw: false, .. }), "{peer:?}");
    }

    /// One peer's frames reach two sockets if they're one, or raw ones
    /// where either has no source (or 0.0.0.0): that gets every raw packet.
    #[test]
    fn sockets_overlap_where_a_peers_frames_reach_both() {
        let raw = |s: Option<&str>| Shared::Raw(s.map(|s| s.parse().unwrap()));
        let udp = |s: &str| Shared::Udp(s.parse().unwrap());
        for (a, b, overlap) in [
            (raw(Some("192.0.2.9")), raw(Some("192.0.2.9")), true),
            (raw(Some("192.0.2.9")), raw(Some("192.0.2.8")), false),
            (raw(None), raw(Some("192.0.2.9")), true),
            (raw(Some("0.0.0.0")), raw(Some("192.0.2.9")), true),
            (raw(None), raw(None), true),
            (udp("0.0.0.0:10093"), udp("0.0.0.0:10093"), true),
            (udp("0.0.0.0:10093"), udp("0.0.0.0:10094"), false),
            (raw(None), udp("0.0.0.0:10093"), false),
        ] {
            assert_eq!(a.overlaps(&b), overlap, "{a} {b}");
            assert_eq!(b.overlaps(&a), overlap, "{b} {a}");
        }
    }

    /// A raw peer's name is asked for as `host:0` (the system's lookup
    /// wants a port), and what's found is keyed by its IP alone, as raw
    /// frames are; a UDP name is asked for as given, port and all.
    #[tokio::test]
    async fn a_raw_name_is_looked_up_without_a_port_and_keyed_by_its_ip() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let a = asked.clone();
        let resolver: Resolver = Arc::new(move |name, v4| {
            a.lock().unwrap().push((name, v4));
            Box::pin(async { Ok("192.0.2.7:93".parse().unwrap()) })
        });
        let found = resolve(&resolver, "q2xyz.example.org", true, true).await.unwrap();
        assert_eq!(found, "192.0.2.7:0".parse().unwrap());
        let found = resolve(&resolver, "q2xyz.example.org:10093", false, false).await.unwrap();
        assert_eq!(found, "192.0.2.7:93".parse().unwrap());
        assert_eq!(
            *asked.lock().unwrap(),
            [
                ("q2xyz.example.org:0".to_string(), true),
                ("q2xyz.example.org:10093".to_string(), false)
            ]
        );

        // The driver's own lookups, when one is due, ask the same way.
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut d, _cmds, _) = named_port(far.local_addr().unwrap()).await;
        let l = d.ports[0].lookup.as_mut().unwrap();
        (l.name, l.raw, l.running, l.due) =
            ("q3def.example.org".into(), true, false, Instant::now());
        asked.lock().unwrap().clear();
        d.resolver = resolver;
        let (tx, mut resolved) = mpsc::unbounded_channel();
        d.resolved = tx;
        d.look_up_due();
        let (port, found) =
            tokio::time::timeout(Duration::from_secs(2), resolved.recv()).await.unwrap().unwrap();
        assert_eq!((port, found.unwrap()), (0, "192.0.2.7:0".parse().unwrap()));
        assert_eq!(*asked.lock().unwrap(), [("q3def.example.org:0".to_string(), true)]);
    }

    /// The frames `far` (a raw socket) has been sent since last asked.
    async fn heard_raw(far: &Transport) -> Vec<Frame> {
        let mut out = Vec::new();
        while let Ok(Ok(r)) = tokio::time::timeout(Duration::from_millis(300), far.recv()).await {
            if let Received::Frame { frame, .. } = r {
                out.push(frame);
            }
        }
        out
    }

    /// Starts a node with raw ports from `source` (`(name, peer,
    /// neighbor)`), names looked up by `resolver`. Returns the stop, the
    /// registry once the driver has published its links, and the radio.
    async fn start_raw(
        source: &str,
        ports: &[(&str, &str, &str)],
        resolver: Resolver,
    ) -> (watch::Sender<bool>, Arc<crate::registry::Registry>, tokio::task::JoinHandle<()>) {
        let ports: Vec<Axip> = ports
            .iter()
            .map(|(name, peer, neighbor)| {
                axip(&format!(
                    "name = '{name}'\nkind = 'ip'\npeer = '{peer}'\nsource = '{source}'\n\
                     neighbor = '{neighbor}'"
                ))
            })
            .collect();
        start_ports(&ports, resolver).await
    }

    /// Starts a node with these ports, as [`start_raw`] does.
    async fn start_ports(
        ports: &[Axip],
        resolver: Resolver,
    ) -> (watch::Sender<bool>, Arc<crate::registry::Registry>, tokio::task::JoinHandle<()>) {
        let (d, _cmds) = driver();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let (stop, rx) = watch::channel(false);
        let registry = d.registry.clone();
        let (_handle, radio) =
            start_with(resolver, &cfg, ports, None, d.mailbox, d.fwd, d.registry, rx)
                .await
                .expect("a node");
        let radio = tokio::spawn(radio);
        for _ in 0..100 {
            if !registry.status().links.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (stop, registry, radio)
    }

    /// Raw AXIP to a peer named by DNS, over loopback: the name is looked
    /// up (as `host:0`), NODES goes to the address found, and status shows
    /// it. When a lookup finds it moved, frames go to the new address, and
    /// the old one's are dropped. Needs CAP_NET_RAW: on Linux, run with
    /// `--ignored raw_peer` inside `unshare -rn`, after `ip link set lo up`.
    /// (Its addresses are its own, so the other raw tests' frames don't
    /// reach it.)
    #[tokio::test]
    #[ignore = "needs CAP_NET_RAW: run on Linux in unshare -rn"]
    async fn raw_peer_named_by_dns_is_looked_up_and_followed() {
        let ip = |s: &str| -> std::net::IpAddr { s.parse().unwrap() };
        let (here, old, new) = (ip("127.0.1.1"), ip("127.0.1.2"), ip("127.0.1.3"));
        let far_old = Transport::raw_ip(vec![here], Some(old)).expect("CAP_NET_RAW");
        let far_new = Transport::raw_ip(vec![here], Some(new)).unwrap();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let a = asked.clone();
        let resolver: Resolver = Arc::new(move |name, v4| {
            a.lock().unwrap().push((name, v4));
            Box::pin(async move { Ok(SocketAddr::new(old, 93)) })
        });
        let (stop, registry, radio) =
            start_raw("127.0.1.1", &[("TO-Q3DEF", "q3def.example.org", "Q3DEF-7")], resolver).await;
        assert_eq!(asked.lock().unwrap()[0], ("q3def.example.org:0".to_string(), true));
        let sent = heard_raw(&far_old).await;
        assert!(sent.iter().any(|f| f.dest.call() == "NODES"), "{sent:?}");
        let links = registry.status().links;
        assert_eq!(links[0].address.as_deref(), Some("127.0.1.2"), "{links:?}");
        assert!(!links[0].down, "{links:?}");
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();

        // It moves: the driver's lookup answer, as the background lookup gives it.
        let (mut d, _cmds) = driver();
        let neighbor = Address::parse("Q3DEF-7").unwrap();
        let old_at = SocketAddr::new(old, 0);
        let transport = Arc::new(Transport::raw_ip(vec![old], Some(here)).unwrap());
        let by_peer: Arc<std::sync::RwLock<HashMap<SocketAddr, usize>>> = Default::default();
        by_peer.write().unwrap().insert(old_at, 0);
        d.ports.push(Port {
            shared: Shared::of(&transport),
            transport,
            peer: Some(old_at),
            by_peer,
            lookup: Some(Lookup {
                name: "q3def.example.org".into(),
                v4: true,
                raw: true,
                due: Instant::now() + LOOKUP_EVERY,
                running: true,
                failing: false,
            }),
        });
        d.port_names.push("TO-Q3DEF".into());
        d.port_of.insert(neighbor.clone(), 0);
        d.on_resolved(0, Ok(SocketAddr::new(new, 0)));
        let frame = nodes_from(&d.node.call.clone());
        d.transmit_on(0, &neighbor, &frame).await;
        assert_eq!(heard_raw(&far_new).await, vec![frame.clone()], "to the new address");
        assert!(heard_raw(&far_old).await.is_empty(), "nothing to the old");
        far_old.send(&frame).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), d.ports[0].transport.recv()).await;
        assert!(
            matches!(got, Ok(Ok(Received::Dropped { why: "not a configured peer", .. }))),
            "the old address's frames aren't the port's: {got:?}"
        );
    }

    /// A raw peer's name that resolves at startup to a fixed raw port's
    /// peer on the same socket: the fixed one keeps it, either order; the
    /// named one waits, down. Needs CAP_NET_RAW (see above).
    #[tokio::test]
    #[ignore = "needs CAP_NET_RAW: run on Linux in unshare -rn"]
    async fn raw_peer_name_resolving_to_a_fixed_ports_peer_waits_for_it() {
        let ip = |s: &str| -> std::net::IpAddr { s.parse().unwrap() };
        let (here, at) = (ip("127.0.2.1"), ip("127.0.2.2"));
        let far = Transport::raw_ip(vec![here], Some(at)).expect("CAP_NET_RAW");
        for named_first in [false, true] {
            let resolver: Resolver =
                Arc::new(move |_, _| Box::pin(async move { Ok(SocketAddr::new(at, 0)) }));
            let mut ports = [
                ("TO-Q2XYZ", "127.0.2.2", "Q2XYZ-7"),
                ("TO-Q3DEF", "q3def.example.org", "Q3DEF-7"),
            ];
            if named_first {
                ports.reverse();
            }
            let (stop, registry, radio) = start_raw("127.0.2.1", &ports, resolver).await;
            let links = registry.status().links;
            assert_eq!(links.len(), 2, "named first {named_first}: {links:?}");
            let fixed = links.iter().find(|l| l.neighbor == "Q2XYZ-7").unwrap();
            assert_eq!(fixed.address.as_deref(), Some("127.0.2.2"), "named first {named_first}");
            assert!(!fixed.down, "named first {named_first}: {fixed:?}");
            let named = links.iter().find(|l| l.neighbor == "Q3DEF-7").unwrap();
            assert_eq!(named.address.as_deref(), Some("unresolved"), "{named:?}");
            assert!(named.down, "named first {named_first}: {named:?}");
            let sent = heard_raw(&far).await;
            assert!(sent.iter().any(|f| f.dest.call() == "NODES"), "the fixed port sends");
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
        }
    }

    /// Raw ports whose sockets overlap (one has no source, so it gets the
    /// other's frames too) can't share a peer, as on one socket: a name
    /// found to be a fixed port's peer waits, at startup in either order
    /// and when a later lookup finds it, and the peer's frames stay the
    /// fixed port's. Needs CAP_NET_RAW (see above).
    #[tokio::test]
    #[ignore = "needs CAP_NET_RAW: run on Linux in unshare -rn"]
    async fn raw_ports_whose_sockets_overlap_cant_share_a_peer() {
        let ip = |s: &str| -> std::net::IpAddr { s.parse().unwrap() };
        let (here, at) = (ip("127.0.3.1"), ip("127.0.3.2"));
        let far = Transport::raw_ip(vec![here], Some(at)).expect("CAP_NET_RAW");
        let resolver: Resolver =
            Arc::new(move |_, _| Box::pin(async move { Ok(SocketAddr::new(at, 0)) }));
        let fixed = axip(
            "name = 'TO-Q2XYZ'\nkind = 'ip'\npeer = '127.0.3.2'\nsource = '127.0.3.1'\n\
             neighbor = 'Q2XYZ-7'",
        );
        let named = axip(
            "name = 'TO-Q3DEF'\nkind = 'ip'\npeer = 'q3def.example.org'\nneighbor = 'Q3DEF-7'",
        );
        for named_first in [false, true] {
            let mut ports = vec![fixed.clone(), named.clone()];
            if named_first {
                ports.reverse();
            }
            let (stop, registry, radio) = start_ports(&ports, resolver.clone()).await;
            let links = registry.status().links;
            assert_eq!(links.len(), 2, "named first {named_first}: {links:?}");
            let link = links.iter().find(|l| l.neighbor == "Q2XYZ-7").unwrap();
            assert_eq!(link.address.as_deref(), Some("127.0.3.2"), "named first {named_first}");
            assert!(!link.down, "named first {named_first}: {link:?}");
            let link = links.iter().find(|l| l.neighbor == "Q3DEF-7").unwrap();
            assert_eq!(link.address.as_deref(), Some("unresolved"), "{link:?}");
            assert!(link.down, "named first {named_first}: {link:?}");
            // NODES reaches the peer from the fixed port's source only.
            let mut senders = Vec::new();
            while let Ok(Ok(r)) = tokio::time::timeout(Duration::from_millis(300), far.recv()).await
            {
                if let Received::Frame { frame, from } = r
                    && frame.dest.call() == "NODES"
                {
                    senders.push(from.ip());
                }
            }
            assert!(!senders.is_empty(), "named first {named_first}");
            assert!(senders.iter().all(|f| *f == here), "{senders:?}");
            stop.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
        }

        // A later lookup finds it: the same, and the peer's frames reach
        // the sourceless socket but aren't its port's.
        let (mut d, _cmds) = driver();
        let peer = SocketAddr::new(at, 0);
        let bound = Arc::new(Transport::raw_ip(vec![at], Some(here)).unwrap());
        d.ports.push(Port::fixed(bound, peer));
        let unbound = Arc::new(Transport::raw_ip(vec![], None).unwrap());
        d.ports.push(Port {
            shared: Shared::of(&unbound),
            transport: unbound,
            peer: None,
            by_peer: Default::default(),
            lookup: Some(Lookup {
                name: "q3def.example.org".into(),
                v4: true,
                raw: true,
                due: Instant::now() + LOOKUP_RETRY,
                running: true,
                failing: true,
            }),
        });
        d.port_names.extend(["TO-Q2XYZ".into(), "TO-Q3DEF".into()]);
        d.on_resolved(1, Ok(peer));
        assert_eq!(d.ports[1].peer, None, "the name's port waits");
        let frame = nodes_from(&d.node.call.clone());
        far.send(&frame).await.unwrap();
        // The sourceless socket gets every raw packet here: the peer's only.
        let mut seen = None;
        while let Ok(Ok(r)) =
            tokio::time::timeout(Duration::from_secs(2), d.ports[1].transport.recv()).await
        {
            let (Received::Frame { from, .. } | Received::Dropped { from, .. }) = &r;
            if from.ip() == at {
                seen = Some(r);
                break;
            }
        }
        assert!(
            matches!(seen, Some(Received::Dropped { why: "not a configured peer", .. })),
            "{seen:?}"
        );
        let got = tokio::time::timeout(Duration::from_secs(2), d.ports[0].transport.recv()).await;
        assert!(matches!(got, Ok(Ok(Received::Frame { .. }))), "the fixed port's: {got:?}");
    }

    /// The driver, running and otherwise idle, wakes for a lookup when
    /// it's due, not at some later tick.
    #[tokio::test]
    async fn an_idle_driver_wakes_for_a_lookup_when_it_is_due() {
        let far = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut d, _cmds, _) = named_port(far.local_addr().unwrap()).await;
        let l = d.ports[0].lookup.as_mut().unwrap();
        l.running = false;
        l.due = Instant::now() + Duration::from_millis(150);
        let asked = Arc::new(tokio::sync::Notify::new());
        let ask = asked.clone();
        d.resolver = Arc::new(move |_, _| {
            ask.notify_one();
            Box::pin(async { Err(io::Error::other("no such host")) })
        });
        let (tx, resolved) = mpsc::unbounded_channel();
        d.resolved = tx;
        let (_cmds_tx, cmds) = mpsc::channel(1);
        let (_frames_tx, frames) = mpsc::channel(1);
        let (_broadcasts_tx, broadcasts) = mpsc::channel(1);
        let (stop, stopped) = watch::channel(false);
        let every = Duration::from_secs(900);
        let radio = tokio::spawn(d.run(cmds, frames, broadcasts, resolved, every, stopped));
        let woke = tokio::time::timeout(Duration::from_secs(2), asked.notified()).await;
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
        assert!(woke.is_ok(), "the lookup wasn't made when due");
    }

    /// Every frame counts toward its sender's place in the heard list, by
    /// port, which the BBS's JHEARD shows.
    #[tokio::test]
    async fn the_heard_list() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, _peer) = direct(&far).await;
        d.port_names.push("TO-Q2".into());
        let us = Address::parse("Q1ABC-7").unwrap();
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 0, pf: false };
        for from in ["Q2XYZ-7", "Q2XYZ-7", "Q3DEF"] {
            d.on_frame(0, frame(&us, &Address::parse(from).unwrap(), rr, b"")).await;
        }
        let mut heard = d.mailbox.heard.lock().unwrap().clone();
        heard.sort_by(|a, b| a.call.cmp(&b.call));
        let seen: Vec<(&str, &str, u64)> =
            heard.iter().map(|h| (h.call.as_str(), h.port.as_str(), h.frames)).collect();
        assert_eq!(seen, [("Q2XYZ-7", "TO-Q2", 2), ("Q3DEF", "TO-Q2", 1)]);
    }

    /// The driver gives the BBS its ports for PORTS, as it gives `status`
    /// its links: each port's name, neighbor, and link.
    #[tokio::test]
    async fn the_bbs_sees_the_ports() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, _peer) = direct(&far).await;
        d.port_names.push("TO-Q2".into());
        d.neighbors.push((far.clone(), "QXYZ".into()));
        d.publish_links();
        let ports = d.mailbox.ports.lock().unwrap().clone();
        assert_eq!(
            ports,
            [ferrite_mailbox::PortInfo {
                name: "TO-Q2".into(),
                neighbor: "Q2XYZ-7".into(),
                link: "disconnected".into(),
                heard: None,
            }]
        );
    }

    /// A list too long for one frame goes in several, each its own `Mail
    /// for:` line.
    #[test]
    fn a_long_mail_for_list_is_split() {
        let boxes: Vec<String> = (0..40).map(|i| format!("q{}abc", i % 10)).collect();
        let texts = mail_for_texts(&boxes, 64);
        assert!(texts.len() > 1);
        for t in &texts {
            assert!(t.starts_with("Mail for: ") && t.len() <= 64, "{t}");
        }
        let names: usize = texts.iter().map(|t| t.split(' ').count() - 2).sum();
        assert_eq!(names, 40, "every name once");
        assert!(mail_for_texts(&[], 64).is_empty());
    }

    /// Runs the driver on its sessions' commands until they go quiet.
    async fn pump(d: &mut Driver, cmds: &mut mpsc::Receiver<Cmd>) {
        while let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(300), cmds.recv()).await
        {
            d.on_cmd(cmd).await;
        }
        d.close_abandoned().await;
        d.close_drained().await;
    }

    /// The frames the caller has been sent since last asked.
    async fn heard(peer: &tokio::net::UdpSocket) -> Vec<Frame> {
        let mut out = Vec::new();
        let mut buf = [0u8; 2048];
        while let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(100), peer.recv_from(&mut buf)).await
        {
            out.push(Frame::decode_with_fcs(&buf[..n]).unwrap());
        }
        out
    }

    /// The text (PID 0xF0) in `frames`, and how many I frames carried it.
    fn text(frames: &[Frame]) -> (String, u8) {
        let mut s = String::new();
        let mut n = 0;
        for f in frames {
            if matches!(f.control, Control::I { .. }) && f.pid == Some(PID_NONE) {
                s.push_str(&String::from_utf8_lossy(&f.info));
                n += 1;
            }
        }
        (s, n)
    }

    fn frame(dest: &Address, source: &Address, control: Control, info: &[u8]) -> Frame {
        let pid = matches!(control, Control::I { .. }).then_some(PID_NONE);
        Frame {
            dest: dest.clone(),
            source: source.clone(),
            digis: vec![],
            command: true,
            control,
            pid,
            info: info.to_vec(),
        }
    }

    fn sabm() -> Control {
        Control::U { kind: Unnumbered::Sabm, pf: true }
    }

    fn is(kind: Unnumbered) -> impl Fn(&Frame) -> bool {
        move |f| matches!(f.control, Control::U { kind: k, .. } if k == kind)
    }

    /// Runs the driver and acknowledges what it sends, as a caller does,
    /// until it has nothing more to say: everything heard. `nr` is the
    /// caller's count of I frames received, kept up to date.
    async fn converse(
        d: &mut Driver,
        cmds: &mut mpsc::Receiver<Cmd>,
        peer: &tokio::net::UdpSocket,
        (us, them): (&Address, &Address),
        nr: &mut u8,
    ) -> Vec<Frame> {
        let mut all = Vec::new();
        loop {
            pump(d, cmds).await;
            let got = heard(peer).await;
            let new = text(&got).1;
            all.extend(got);
            if new == 0 {
                return all;
            }
            *nr = (*nr + new) % 8;
            let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: *nr, pf: false };
            d.on_frame(0, frame(us, them, rr, b"")).await;
        }
    }

    /// A direct AX.25 connection to the station's call is the BBS: greeted
    /// as soon as the link is up, as the caller's own account; it runs
    /// commands like any session; and when the caller says bye the link is
    /// disconnected, once the goodbye has been acknowledged.
    #[tokio::test]
    async fn a_direct_connection_to_the_bbs_gets_the_mailbox() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let ends = (&bbs, &caller);
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(got.iter().any(is(Unnumbered::Ua)));
        let (greeting, _) = text(&got);
        assert!(greeting.contains("Hello Q3DEF."), "the caller's own account: {greeting:?}");
        assert!(greeting.trim_end().ends_with('>'), "a prompt: {greeting:?}");
        assert!(!greeting.contains('\n'), "packet text ends lines in CR: {greeting:?}");

        // A command, answered and prompted again.
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"I\r")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(text(&got).0.trim_end().ends_with('>'), "{got:?}");

        // Bye: the goodbye, and the disconnect only once it's acknowledged.
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 1, nr, poll: false }, b"B\r")).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(text(&got).0.contains("73!"), "{got:?}");
        assert!(!got.iter().any(is(Unnumbered::Disc)), "not before the goodbye is acknowledged");
        nr = (nr + text(&got).1) % 8;
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
        d.on_frame(0, frame(&bbs, &caller, rr, b"")).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Disc)), "disconnected: {got:?}");
    }

    /// A direct AX.25 connection out (`connect = "ax25 PORT CALL"`, `C port
    /// call`): SABM to the far end on the named port, the terminal once it
    /// answers UA, its text both ways, and a disconnect when the terminal
    /// goes, once what it sent is acknowledged.
    #[tokio::test]
    async fn a_direct_connection_out() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, mut cmds, peer) = direct(&far).await;
        d.port_names.push("TO-Q2".into());
        let (reply, mut wait) = oneshot::channel();
        let open =
            Cmd::ConnectAx25 { local: bbs.clone(), port: "to-q2".into(), dest: far.clone(), reply };
        d.on_cmd(open).await;
        let got = heard(&peer).await;
        let sabm = got.iter().find(|f| is(Unnumbered::Sabm)(f)).expect("SABM");
        assert_eq!((sabm.dest.clone(), sabm.source.clone()), (far.clone(), bbs.clone()));
        assert!(wait.try_recv().is_err(), "not before the far end answers");

        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
        let mut t = wait.await.unwrap().expect("connected");
        let i = Control::I { ns: 0, nr: 0, poll: false };
        d.on_frame(0, frame(&bbs, &far, i, b"[JNOS-2.0r-rc-B1FHIM$]\r")).await;
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("[JNOS-2.0r-rc-B1FHIM$]"));
        t.write_text("B\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert_eq!(text(&got).0, "B\r", "{got:?}");

        drop(t);
        pump(&mut d, &mut cmds).await;
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 1, pf: false };
        d.on_frame(0, frame(&bbs, &far, rr, b"")).await;
        tokio::time::sleep(ABANDON_GRACE + Duration::from_millis(100)).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Disc)), "disconnected: {got:?}");
    }

    /// Both ends open at once (A06): the far end's SABM crosses ours. The
    /// link comes up once, for the open that was waiting: one terminal, no
    /// mailbox session for the crossing SABM, no SABM resent, and the late
    /// UA to ours changes nothing. What the far end sends next reaches that
    /// terminal, and what it writes goes out on the link.
    #[tokio::test]
    async fn a_simultaneous_open_has_one_terminal() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, mut cmds, peer) = direct(&far).await;
        d.port_names.push("TO-Q2".into());
        let (reply, mut wait) = oneshot::channel();
        let open =
            Cmd::ConnectAx25 { local: bbs.clone(), port: "to-q2".into(), dest: far.clone(), reply };
        d.on_cmd(open).await;
        assert_eq!(heard(&peer).await.iter().filter(|f| is(Unnumbered::Sabm)(f)).count(), 1);

        d.on_frame(0, frame(&bbs, &far, sabm(), b"")).await;
        let mut t = wait.try_recv().expect("the open has its link").expect("connected");
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Ua)), "the crossing SABM answered: {got:?}");
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
        let key = (bbs.clone(), far.clone());
        assert_eq!(d.direct.len(), 1);
        let epoch = d.direct[&key].1;
        assert_eq!(d.links[&key].state(), State::Connected);

        let i = Control::I { ns: 0, nr: 0, poll: false };
        d.on_frame(0, frame(&bbs, &far, i, b"[JNOS-2.0r-rc-B1FHIM$]\r")).await;
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("[JNOS-2.0r-rc-B1FHIM$]"));
        t.write_text("B\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert_eq!(text(&got).0, "B\r", "only the terminal's text, no greeting: {got:?}");
        assert!(!got.iter().any(is(Unnumbered::Sabm)), "{got:?}");
        assert_eq!((d.direct.len(), d.direct[&key].1), (1, epoch), "the same terminal");

        // What's left to time is the link's own (T3, or T1 for the "B"),
        // never our SABM: nothing resets the link.
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 1, pf: false };
        d.on_frame(0, frame(&bbs, &far, rr, b"")).await;
        let due = d.links[&key].next_deadline().expect("T3");
        let evs = d.links.get_mut(&key).unwrap().tick(due);
        let sent: Vec<_> = evs
            .iter()
            .filter_map(|e| if let Event::Transmit(f) = e { Some(f.control) } else { None })
            .collect();
        assert_eq!(
            sent,
            [Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 1, pf: true }],
            "an idle poll, not a SABM"
        );
    }

    /// A direct call's last SABM, past the two minutes it was once given,
    /// is answered inside its caller's wait, and its UA connects it; on
    /// each port by that port's own settings. A DM refuses a call at once.
    #[tokio::test]
    async fn a_direct_calls_last_try_is_still_waited_for() {
        let bbs = Address::parse("Q1ABC").unwrap();
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let slow = LinkParams { t1: Duration::from_millis(2500), n2: 12, ..Default::default() };
        d.port_params = vec![LinkParams::default(), slow];
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        for (idx, (port, far)) in [("FIRST", "Q2XYZ"), ("second", "Q3DEF")].into_iter().enumerate()
        {
            let far = Address::parse(far).unwrap();
            let key = (bbs.clone(), far.clone());
            let params = d.params_on(idx);
            let (reply, mut wait) = oneshot::channel();
            let start = Instant::now();
            d.open_link(bbs.clone(), port, far.clone(), reply, start).await;
            let mut last = start;
            for _ in 0..params.n2 {
                let due = d.links[&key].next_deadline().expect("a retry");
                let evs = d.links.get_mut(&key).unwrap().tick(due);
                d.on_link_events(&key, evs).await;
                last = due;
            }
            let sabms = heard(&peers[idx]).await.iter().filter(|f| is(Unnumbered::Sabm)(f)).count();
            assert_eq!(sabms, params.n2 as usize + 1, "{port}: every try, on its own port");
            let at = last - start;
            assert!(at > Duration::from_secs(120), "{port}: last try at {at:?}");
            assert!(at < ax25_wait(&params), "{port}: {at:?}");
            assert!(wait.try_recv().is_err(), "{port}: not before it's answered");
            d.on_frame(idx, frame(&bbs, &far, ua, b"")).await;
            assert!(wait.try_recv().expect("answered").is_ok(), "{port}: connected");
        }
        let far = Address::parse("Q4GHI").unwrap();
        let (reply, mut wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        let dm = Control::U { kind: Unnumbered::Dm, pf: true };
        d.on_frame(0, frame(&bbs, &far, dm, b"")).await;
        let refused = wait.try_recv().expect("answered at once");
        assert_eq!(refused.err().as_deref(), Some("connection refused"));
        // Nothing answers: the link gives up, and says so, inside the wait.
        let far = Address::parse("Q5JKL").unwrap();
        let key = (bbs.clone(), far.clone());
        let (reply, mut wait) = oneshot::channel();
        let start = Instant::now();
        d.open_link(bbs.clone(), "SECOND", far.clone(), reply, start).await;
        let mut at = start;
        while let Some(due) = d.links.get(&key).and_then(Link::next_deadline) {
            let evs = d.links.get_mut(&key).unwrap().tick(due);
            d.on_link_events(&key, evs).await;
            at = due;
        }
        assert_eq!(wait.try_recv().expect("told").err().as_deref(), Some("no answer"));
        assert_eq!(at - start, slow.setup_time());
        assert!(at - start < ax25_wait(&slow));
    }

    /// Connections out that can't be made: no such port, and a neighbor on
    /// a port that isn't its own.
    #[tokio::test]
    async fn a_direct_connection_out_is_refused_when_it_should_be() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, _peer) = direct(&far).await;
        d.port_names.push("TO-Q2".into());
        d.neighbors.push((far.clone(), "QXYZ".into()));
        let ask = |port: &str, dest: &Address| {
            let (reply, wait) = oneshot::channel();
            let local = Address::parse("Q1ABC").unwrap();
            (Cmd::ConnectAx25 { local, port: port.into(), dest: dest.clone(), reply }, wait)
        };
        let (cmd, wait) = ask("NOPE", &far);
        d.on_cmd(cmd).await;
        assert_eq!(
            wait.await.unwrap().unwrap_err(),
            "there's no port NOPE (the ports here: TO-Q2; C node alone goes by NET/ROM)"
        );
        d.ports.push(d.ports[0].clone());
        d.port_names.push("OTHER".into());
        let (cmd, wait) = ask("OTHER", &far);
        d.on_cmd(cmd).await;
        assert_eq!(wait.await.unwrap().unwrap_err(), "Q2XYZ-7 is on another port");
    }

    /// The convers call (JNOS's `convers mycall`) is answered straight away,
    /// with chat rather than the mailbox; this station has no convers hub, so
    /// the caller is told so.
    #[tokio::test]
    async fn the_convers_call_is_chat_not_the_mailbox() {
        let (conv, caller) =
            (Address::parse("Q1ABC-11").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&conv, &caller, sabm(), b"")).await;
        let got = converse(&mut d, &mut cmds, &peer, (&conv, &caller), &mut nr).await;
        assert!(got.iter().any(is(Unnumbered::Ua)));
        let (said, _) = text(&got);
        assert!(said.contains("There's no convers here."), "{said:?}");
        assert!(!said.contains("Hello"), "not the mailbox: {said:?}");
    }

    /// The ttylink call (JNOS's `ax25 ttycall`): there's no console, so the
    /// caller is told the sysop isn't there and leaves a message, filed as
    /// personal mail to the station's call, from the caller.
    #[tokio::test]
    async fn the_ttylink_call_takes_a_message_for_the_sysop() {
        let (tty, caller) = (Address::parse("Q1ABC-1").unwrap(), Address::parse("Q3DEF").unwrap());
        let ends = (&tty, &caller);
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&tty, &caller, sabm(), b"")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(got.iter().any(is(Unnumbered::Ua)));
        let (greeting, _) = text(&got);
        assert!(greeting.contains("Q1ABC's keyboard, but the sysop isn't here"), "{greeting:?}");
        assert!(!greeting.contains("Hello"), "not the mailbox: {greeting:?}");

        let i = |ns| Control::I { ns, nr, poll: false };
        d.on_frame(0, frame(&tty, &caller, i(0), b"Are you on 2 m tonight?\r")).await;
        d.on_frame(0, frame(&tty, &caller, i(1), b"/EX\r")).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(text(&got).0.contains("the sysop will see it"), "{got:?}");

        let found = d
            .mailbox
            .store
            .call(|s| {
                let area = s.area_id("q1abc")?.expect("the sysop's mailbox");
                let e = s.list_area(area, 0)?.into_iter().next().expect("a message");
                let raw = s.read_message(area, e.uid, 0)?.expect("readable").1.raw;
                Ok::<_, ferrite_store::StoreError>((e, String::from_utf8_lossy(&raw).into_owned()))
            })
            .await
            .unwrap()
            .unwrap();
        let (e, raw) = found;
        assert_eq!(e.subject.as_deref(), Some("ttylink message from Q3DEF"));
        assert_eq!(e.from_addr.as_deref(), Some("q3def"));
        assert!(raw.contains("Are you on 2 m tonight?"), "{raw}");
        assert!(!raw.contains("/EX"), "{raw}");
    }

    /// A telnet gateway over radio relays a line at a time: the far end's
    /// greeting reaches the caller in CR lines with its telnet option
    /// request taken out (and refused), what the caller types reaches the
    /// far end in CR LF, and when the far end closes the caller is back at
    /// the BBS.
    #[tokio::test]
    async fn a_telnet_gateway_relays_over_radio() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let ends = (&bbs, &caller);
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = ferrite_config::Mailbox::default();
        cfg.gateway.push(ferrite_config::Gateway {
            name: "GAMES".into(),
            kind: ferrite_config::GatewayKind::Telnet,
            target: listener.local_addr().unwrap().to_string(),
            description: None,
        });
        d.mailbox.config.set(cfg);
        // The far end: a greeting with DO ECHO in it, one line read, an
        // answer, then it hangs up.
        let far = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(&[b"Welcome\r\n".as_slice(), &[255, 253, 1], b"Your move?\r\n"].concat())
                .await
                .unwrap();
            let mut got = Vec::new();
            let mut b = [0u8; 64];
            while !got.ends_with(b"\r\n") {
                let n = s.read(&mut b).await.unwrap();
                got.extend_from_slice(&b[..n]);
            }
            s.write_all(b"You win.\r\n").await.unwrap();
            got
        });
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let _ = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"GAMES\r"))
            .await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        let (screen, _) = text(&got);
        assert!(screen.contains("Welcome\rYour move?\r"), "{screen:?}");
        assert!(!screen.contains('\u{fffd}') && !screen.contains('\n'), "{screen:?}");
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 1, nr, poll: false }, b"e4\r")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        let (screen, _) = text(&got);
        assert!(screen.contains("You win.\r"), "{screen:?}");
        assert!(screen.contains("Back at"), "back at the BBS: {screen:?}");
        let sent = far.await.unwrap();
        assert!(sent.ends_with(b"e4\r\n"), "{sent:?}");
        assert!(sent.starts_with(&[255, 252, 1]), "DO ECHO refused: {sent:?}");
    }

    /// A gateway the help offers works over radio: it doesn't open the
    /// connection and then say it isn't available here.
    #[tokio::test]
    async fn station_gateway_over_radio() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = ferrite_config::Mailbox::default();
        cfg.gateway.push(ferrite_config::Gateway {
            name: "DX".into(),
            kind: ferrite_config::GatewayKind::Telnet,
            target: listener.local_addr().unwrap().to_string(),
            description: Some("Test DX".into()),
        });
        d.mailbox.config.set(cfg);
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let _ = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"?\r")).await;
        let help = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        assert!(text(&help).0.contains("Test DX"));
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 1, nr, poll: false }, b"DX\r")).await;
        let opened = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.is_ok();
        let result = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        let s = text(&result).0;
        println!(
            "help lists DX=true opened socket={opened} connected notice={} unavailable notice={}",
            s.contains("Connected."),
            s.contains("isn't available")
        );
        assert!(
            !(opened && s.contains("isn't available")),
            "opened a gateway on an unsupported transport"
        );
    }

    /// The BBS's own AX.25 calls (`[netrom] mailbox_calls`: JNOS's BBS
    /// call and alias) are the mailbox too, greeted at once; a call that's
    /// none of the station's isn't answered at all.
    #[tokio::test]
    async fn the_bbs_call_is_the_mailbox_and_others_are_ignored() {
        let (bbs, caller) = (Address::parse("Q1ABC-4").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let got = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        assert!(got.iter().any(is(Unnumbered::Ua)));
        assert!(text(&got).0.contains("Hello Q3DEF."), "{got:?}");

        let other = Address::parse("Q1ABC-9").unwrap();
        d.on_frame(0, frame(&other, &caller, sabm(), b"")).await;
        pump(&mut d, &mut cmds).await;
        assert!(heard(&peer).await.is_empty(), "not one of ours");
    }

    /// On the node's call a link alone doesn't say what the caller wants:
    /// there's no greeting until it sends text, and then it's the mailbox.
    #[tokio::test]
    async fn on_the_node_call_text_starts_the_mailbox() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let ends = (&node, &caller);
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(got.iter().any(is(Unnumbered::Ua)));
        assert_eq!(text(&got).1, 0, "no greeting yet: {got:?}");
        assert!(d.direct.is_empty());

        d.on_frame(0, frame(&node, &caller, Control::I { ns: 0, nr, poll: false }, b"\r")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        let (greeting, _) = text(&got);
        assert!(greeting.contains("Hello Q3DEF."), "the mailbox now: {greeting:?}");
        assert!(greeting.trim_end().ends_with('>'), "{greeting:?}");
        assert_eq!(d.direct.len(), 1);
    }

    /// NET/ROM on the node's call is the node's, as before: no mailbox
    /// session, and the link is one that carries NET/ROM, so a mailbox
    /// session ending on it later leaves it up.
    #[tokio::test]
    async fn netrom_on_the_node_call_is_not_the_mailbox() {
        let (node, neighbor) =
            (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q2XYZ-7").unwrap());
        let (mut d, mut cmds, _peer) = direct(&neighbor).await;
        d.on_frame(0, frame(&node, &neighbor, sabm(), b"")).await;
        let mut i = frame(&node, &neighbor, Control::I { ns: 0, nr: 0, poll: false }, b"x");
        i.pid = Some(PID_NETROM);
        d.on_frame(0, i).await;
        pump(&mut d, &mut cmds).await;
        assert!(d.direct.is_empty());
        let key = (node, neighbor);
        assert!(d.netrom_links.contains(&key));
        d.end_direct(&key);
        assert!(d.closing.is_empty(), "a NET/ROM link isn't disconnected for a session");
    }

    /// The mailbox can finish while the driver is handling another frame,
    /// and the run loop sweeps for vanished terminals before it takes the
    /// next command: the session's last write must still reach the link.
    #[tokio::test]
    async fn queued_goodbye_survives_the_driver_sweep() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let _ = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"B\r")).await;
        let key = (bbs, caller);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !d.direct[&key].0.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(cmds.len() >= 2, "final write and close are both pending");
        d.close_abandoned().await;
        d.close_drained().await;
        while let Ok(cmd) = cmds.try_recv() {
            d.on_cmd(cmd).await;
            d.close_abandoned().await;
            d.close_drained().await;
        }
        let got = heard(&peer).await;
        assert!(
            text(&got).0.contains("73!"),
            "goodbye lost, DISC={}",
            got.iter().any(is(Unnumbered::Disc))
        );
        assert!(!got.iter().any(is(Unnumbered::Disc)));
    }

    fn nr_ack(node: &Address, remote: &Address, ns: u8, nr: u8) -> Frame {
        let packet = ferrite_netrom::Packet {
            origin: remote.clone(),
            dest: node.clone(),
            ttl: 9,
            index: 1,
            id: 2,
            tx: 0,
            rx: 0,
            opcode: ferrite_netrom::Opcode::InfoAck,
            flags: 0,
            payload: vec![],
        };
        let mut f = frame(node, remote, Control::I { ns, nr, poll: false }, &packet.encode());
        f.pid = Some(PID_NETROM);
        f
    }

    #[tokio::test]
    async fn a_repeated_disc_does_not_hold_the_old_port() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let disc = Control::U { kind: Unnumbered::Disc, pf: true };
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        d.on_frame(0, frame(&node, &caller, disc, b"")).await;
        d.on_frame(0, frame(&node, &caller, disc, b"")).await;
        let old = heard(&peers[0]).await;
        assert_eq!(old.iter().filter(|f| is(Unnumbered::Ua)(f)).count(), 2);
        assert!(old.iter().any(is(Unnumbered::Dm)));
        d.on_frame(1, frame(&node, &caller, sabm(), b"")).await;
        let got = heard(&peers[1]).await;
        assert!(got.iter().any(is(Unnumbered::Ua)), "reconnect after repeated DISC: {got:?}");
    }

    /// A direct session at its goodbye, our DISC out, the far end's
    /// crossing it, and that answered (A18), for `releasing_after_crossed_discs`.
    async fn crossed_discs(
        bbs: &Address,
        caller: &Address,
    ) -> (Driver, mpsc::Receiver<Cmd>, tokio::net::UdpSocket) {
        let (mut d, mut cmds, peer) = direct(caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(bbs, caller, sabm(), b"")).await;
        converse(&mut d, &mut cmds, &peer, (bbs, caller), &mut nr).await;
        d.on_frame(0, frame(bbs, caller, Control::I { ns: 0, nr, poll: false }, b"B\r")).await;
        pump(&mut d, &mut cmds).await;
        nr = (nr + text(&heard(&peer).await).1) % 8;
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
        d.on_frame(0, frame(bbs, caller, rr, b"")).await;
        pump(&mut d, &mut cmds).await;
        assert_eq!(heard(&peer).await.iter().filter(|f| is(Unnumbered::Disc)(f)).count(), 1);
        let key = (bbs.clone(), caller.clone());
        assert_eq!(d.links[&key].state(), State::AwaitingRelease);
        let disc = Control::U { kind: Unnumbered::Disc, pf: true };
        for _ in 0..2 {
            d.on_frame(0, frame(bbs, caller, disc, b"")).await;
        }
        let got = heard(&peer).await;
        assert_eq!(got.iter().filter(|f| is(Unnumbered::Ua)(f)).count(), 2, "each DISC: {got:?}");
        assert_eq!(d.links[&key].state(), State::AwaitingRelease, "still waiting for ours");
        (d, cmds, peer)
    }

    /// Whether anything is left of the link between `key`'s two ends.
    fn link_gone(d: &Driver, key: &LinkKey) -> bool {
        !d.links.contains_key(key)
            && !d.link_port.contains_key(key)
            && !d.direct.contains_key(key)
            && !d.closing.contains(key)
            && !d.draining.contains_key(key)
    }

    /// Our DISC and the far end's cross (A18): each of the far end's is
    /// answered UA, and the link waits for the answer to ours. When that
    /// comes, the link, its port, and its session are gone, once: a repeated
    /// UA brings nothing back, a repeated DISC is told DM, and a new SABM is
    /// a new link. If it never comes, the link is let go after its retries,
    /// the same way.
    #[tokio::test]
    async fn releasing_after_crossed_discs() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let key = (bbs.clone(), caller.clone());
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        let disc = Control::U { kind: Unnumbered::Disc, pf: true };

        let (mut d, _cmds, peer) = crossed_discs(&bbs, &caller).await;
        d.on_frame(0, frame(&bbs, &caller, ua, b"")).await;
        assert!(link_gone(&d, &key));
        d.on_frame(0, frame(&bbs, &caller, ua, b"")).await;
        assert!(link_gone(&d, &key));
        assert!(heard(&peer).await.is_empty(), "a repeated UA isn't answered");
        d.on_frame(0, frame(&bbs, &caller, disc, b"")).await;
        assert!(link_gone(&d, &key));
        let got = heard(&peer).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(is(Unnumbered::Dm)(&got[0]), "{got:?}");
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)), "a new link");
        assert_eq!(d.links[&key].state(), State::Connected);

        let (mut d, _cmds, peer) = crossed_discs(&bbs, &caller).await;
        let mut discs = 0;
        while let Some(due) = d.links.get(&key).and_then(Link::next_deadline) {
            let evs = d.links.get_mut(&key).unwrap().tick(due);
            d.on_link_events(&key, evs).await;
            discs += heard(&peer).await.iter().filter(|f| is(Unnumbered::Disc)(f)).count();
        }
        assert!(discs >= 1, "ours is resent until its retries run out");
        assert!(link_gone(&d, &key), "and then the link is let go");
        d.on_frame(0, frame(&bbs, &caller, ua, b"")).await;
        assert!(link_gone(&d, &key) && heard(&peer).await.is_empty(), "a late UA");
    }

    #[tokio::test]
    async fn late_input_does_not_cut_off_the_ax25_goodbye() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let _ = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"B\r")).await;
        let key = (bbs.clone(), caller.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !d.direct[&key].0.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(cmds.len() >= 2);
        // The frame wins the driver's select while final writes and Close are queued.
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 1, nr, poll: false }, b"\r")).await;
        d.close_drained().await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(
            text(&got).0.contains("73!"),
            "goodbye lost, DISC={}",
            got.iter().any(is(Unnumbered::Disc))
        );
        assert!(!got.iter().any(is(Unnumbered::Disc)));
    }

    #[tokio::test]
    async fn late_input_does_not_cut_off_the_last_netrom_write() {
        use ferrite_netrom::{Opcode, Packet};
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let local = d.node.call.clone();
        d.on_frame(0, frame(&local, &far, sabm(), b"")).await;
        d.node.add_neighbor(&far, "QXYZ");
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q3DEF").unwrap(), dest: far.clone(), reply })
            .await;
        let req = heard(&peer).await.into_iter().find_map(|f| Packet::decode(&f.info)).unwrap();
        assert_eq!(req.opcode, Opcode::ConnectRequest);
        let ack = Packet {
            origin: far.clone(),
            dest: local.clone(),
            ttl: 9,
            index: req.index,
            id: req.id,
            tx: 3,
            rx: 4,
            opcode: Opcode::ConnectAck,
            flags: 0,
            payload: vec![4],
        };
        let mut f = frame(&local, &far, Control::I { ns: 0, nr: 1, poll: false }, &ack.encode());
        f.pid = Some(PID_NETROM);
        d.on_frame(0, f).await;
        let mut t =
            tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap().unwrap();
        t.write_bytes(b"last").await.unwrap();
        drop(t);
        assert!(cmds.len() >= 2);
        let data = Packet { opcode: Opcode::Info, tx: 0, rx: 0, payload: vec![13], ..ack };
        let mut f = frame(&local, &far, Control::I { ns: 1, nr: 1, poll: false }, &data.encode());
        f.pid = Some(PID_NETROM);
        d.on_frame(0, f).await;
        pump(&mut d, &mut cmds).await;
        let got: Vec<_> =
            heard(&peer).await.into_iter().filter_map(|f| Packet::decode(&f.info)).collect();
        assert!(
            got.iter().any(|p| p.opcode == Opcode::Info && p.payload == b"last"),
            "received {got:?}"
        );
    }

    #[tokio::test]
    async fn a_new_link_is_told_the_receiver_is_busy() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, _cmds, peer) = direct(&caller).await;
        d.queued.store(BUSY_HIGH + 1, Ordering::Relaxed);
        d.check_busy().await;
        assert!(d.busy);
        let key = (node.clone(), caller.clone());
        for _ in 0..2 {
            // Both the initial connect and a reset clear the link's own busy flag.
            d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
            d.check_busy().await;
            assert!(d.links[&key].busy(), "new link accepts input during receiver busy");
            assert!(heard(&peer).await.iter().any(|f| matches!(
                f.control,
                Control::S { kind: ferrite_ax25::Supervisory::Rnr, .. }
            )));
        }
        d.queued.store(0, Ordering::Relaxed);
        d.check_busy().await;
        assert!(!d.links[&key].busy());
        assert!(
            heard(&peer).await.iter().any(|f| matches!(
                f.control,
                Control::S { kind: ferrite_ax25::Supervisory::Rr, .. }
            ))
        );
    }

    /// `[limits] per_service = 1` for this driver, and that one place for
    /// `service` taken: the next caller there is over the limit.
    fn full_house(d: &mut Driver, service: &str) -> ferrite_core::admission::Ticket {
        let config: ferrite_config::Config =
            toml::from_str("[station]\ncallsign = 'Q1ABC'\n[limits]\nper_service = 1").unwrap();
        d.registry = Arc::new(crate::registry::Registry::new("test".into(), &config));
        d.registry.admission(service).try_admit().expect("the one place")
    }

    /// A direct AX.25 caller over the limit (M07): told so once, and the link
    /// let go once that's acknowledged; the refusal keeps no place, so when
    /// the place that was taken is given back, the next caller gets in.
    #[tokio::test]
    async fn an_ax25_caller_over_the_limit_is_refused_once() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let ends = (&bbs, &caller);
        let key = (bbs.clone(), caller.clone());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let taken = full_house(&mut d, "ax25");
        let places = d.registry.admission("ax25");

        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let mut got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        let (said, _) = text(&got);
        assert_eq!(said.matches("Too many sessions at once").count(), 1, "{said:?}");
        assert!(!said.contains("Hello"), "{said:?}");
        pump(&mut d, &mut cmds).await;
        got.extend(heard(&peer).await);
        assert_eq!(got.iter().filter(|f| is(Unnumbered::Disc)(f)).count(), 1, "{got:?}");
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        d.on_frame(0, frame(&bbs, &caller, ua, b"")).await;
        assert!(link_gone(&d, &key));
        let s = places.stats();
        assert_eq!((s.active, s.refused), (1, 1), "only the place that was taken");

        drop(taken);
        assert_eq!(places.stats().active, 0);
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let (said, _) = text(&converse(&mut d, &mut cmds, &peer, ends, &mut nr).await);
        assert!(said.contains("Hello Q3DEF."), "the next caller gets in: {said:?}");
        let s = places.stats();
        assert_eq!((s.active, s.refused), (1, 1));
    }

    /// The neighbor's end of a link carrying NET/ROM, for tests: its AX.25
    /// sequence numbers, every frame of ours acknowledged.
    struct Neighbor {
        node: Address,
        call: Address,
        ns: u8,
        nr: u8,
    }

    impl Neighbor {
        async fn send(&mut self, d: &mut Driver, p: &ferrite_netrom::Packet) {
            let i = Control::I { ns: self.ns, nr: self.nr, poll: false };
            let mut f = frame(&self.node, &self.call, i, &p.encode());
            f.pid = Some(PID_NETROM);
            d.on_frame(0, f).await;
            self.ns = (self.ns + 1) % 8;
        }

        /// The NET/ROM packets the node has sent since last asked.
        async fn heard(&mut self, peer: &tokio::net::UdpSocket) -> Vec<ferrite_netrom::Packet> {
            let got = heard(peer).await;
            let is = got.iter().filter(|f| matches!(f.control, Control::I { .. })).count();
            self.nr = (self.nr + is as u8) % 8;
            got.iter().filter_map(|f| ferrite_netrom::Packet::decode(&f.info)).collect()
        }

        fn packet(&self, opcode: ferrite_netrom::Opcode) -> ferrite_netrom::Packet {
            ferrite_netrom::Packet {
                origin: self.call.clone(),
                dest: self.node.clone(),
                ttl: 10,
                index: 0,
                id: 0,
                tx: 0,
                rx: 0,
                opcode,
                flags: 0,
                payload: vec![],
            }
        }
    }

    /// N16 through the AX.25 timers themselves: a link that runs out of
    /// retries under an idle circuit ends the circuit (its session hears),
    /// and the next call to that node goes by the backup neighbor, on its
    /// own port.
    #[tokio::test]
    async fn a_link_out_of_retries_ends_its_circuit_and_the_next_call_takes_the_backup() {
        let (mut d, _cmds) = driver();
        let [first, second] = two_ports(&mut d).await;
        let (primary, backup) =
            (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q4GHI-7").unwrap());
        let (node, user) = (d.node.call.clone(), Address::parse("Q5JKL").unwrap());
        let key: LinkKey = (node.clone(), primary.clone());
        d.on_frame(0, nodes_from(&primary)).await;
        d.on_frame(1, nodes_with(&backup, &primary, 230)).await;
        d.on_frame(0, frame(&node, &primary, sabm(), b"")).await;
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: user.clone(), dest: primary.clone(), reply }).await;
        let mut far = Neighbor { node: node.clone(), call: primary.clone(), ns: 0, nr: 0 };
        let sent = far.heard(&first).await;
        let request = sent.iter().find(|p| p.opcode == Opcode::ConnectRequest).unwrap();
        let ack = Packet {
            index: request.index,
            id: request.id,
            tx: 3,
            rx: 4,
            payload: vec![4],
            ..far.packet(Opcode::ConnectAck)
        };
        far.send(&mut d, &ack).await;
        let mut session = wait.await.unwrap().unwrap();

        // Nothing more from the far end: T3, then T1 until N2 runs out.
        for _ in 0..20 {
            let Some(link) = d.links.get_mut(&key) else { break };
            let Some(at) = link.next_deadline() else { break };
            let evs = link.tick(at);
            d.on_link_events(&key, evs).await;
            if d.node.is_down(&primary) {
                break;
            }
        }
        assert!(d.node.is_down(&primary), "out of retries");
        let ended = tokio::time::timeout(Duration::from_secs(1), session.recv_any()).await;
        assert!(ended.unwrap().is_none(), "the idle session hears its circuit ended");

        let (reply, _wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user, dest: primary, reply }).await;
        let got = heard(&second).await;
        assert!(got.iter().any(|f| f.dest == backup && is(Unnumbered::Sabm)(f)), "{got:?}");
    }

    /// A call to `far` over the link it has opened, answered: the circuit's
    /// numbers here (index, ID), and its session.
    async fn call_over(
        d: &mut Driver,
        n: &mut Neighbor,
        peer: &tokio::net::UdpSocket,
    ) -> (u8, u8, RadioTerminal) {
        d.node.add_neighbor(&n.call, "QXYZ");
        d.on_frame(0, frame(&n.node, &n.call, sabm(), b"")).await;
        heard(peer).await;
        let (reply, wait) = oneshot::channel();
        let user = Address::parse("Q3DEF").unwrap();
        d.on_cmd(Cmd::Connect { user, dest: n.call.clone(), reply }).await;
        let sent = n.heard(peer).await;
        let request = sent.iter().find(|p| p.opcode == Opcode::ConnectRequest).unwrap();
        let (index, id) = (request.index, request.id);
        let ack =
            Packet { index, id, tx: 3, rx: 4, payload: vec![4], ..n.packet(Opcode::ConnectAck) };
        n.send(d, &ack).await;
        (index, id, wait.await.unwrap().unwrap())
    }

    /// What the session has been given, until it's quiet.
    async fn received(t: &mut RadioTerminal) -> Vec<u8> {
        let mut got = Vec::new();
        while let Ok(Some(data)) =
            tokio::time::timeout(Duration::from_millis(100), t.recv_any()).await
        {
            got.extend(data);
        }
        got
    }

    /// N17: the link to the next hop dropped under a circuit (the neighbor's
    /// DISC: a goodbye, not a failure), with data unacknowledged both ways,
    /// and back before the circuit's timer runs out. The circuit carries on
    /// over the new link. Ours goes again, and counts as delivered only once
    /// the far end's NET/ROM acknowledges it: the link coming back confirms
    /// nothing. The far end's, sent again, reaches the session once, in
    /// order.
    #[tokio::test]
    async fn a_circuit_rides_out_its_link_dropped_and_back() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key: LinkKey = (node.clone(), far.clone());
        let mut n = Neighbor { node: node.clone(), call: far.clone(), ns: 0, nr: 0 };
        let (c, id, mut session) = call_over(&mut d, &mut n, &peer).await;
        let ours = |n: &Neighbor, opcode, tx, rx, data: &[u8]| Packet {
            index: c,
            id,
            tx,
            rx,
            payload: data.to_vec(),
            ..n.packet(opcode)
        };
        let owed = |d: &mut Driver| {
            d.settle_credits();
            (d.node.backlog(c), d.credits[&Chan::Circuit(c)].owed)
        };

        // Each way, a packet whose NET/ROM acknowledgement is lost with the link.
        session.write_bytes(b"one").await.unwrap();
        pump(&mut d, &mut cmds).await;
        assert_eq!(said(&n.heard(&peer).await), "one");
        n.send(&mut d, &ours(&n, Opcode::Info, 0, 0, b"reply")).await;
        assert_eq!(received(&mut session).await, b"reply");
        let _ = n.heard(&peer).await;
        let disc = Control::U { kind: Unnumbered::Disc, pf: true };
        d.on_frame(0, frame(&node, &far, disc, b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)), "the goodbye answered");
        assert!(!d.links.contains_key(&key), "the link is down");
        assert!(!d.node.is_down(&far), "a goodbye isn't a failure");
        assert!(d.circuits.contains_key(&c), "the circuit outlives its link");
        assert_eq!(owed(&mut d), (3, 3), "ours still waits");

        // The neighbor links again: that confirms nothing.
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)));
        (n.ns, n.nr) = (0, 0);
        assert_eq!(owed(&mut d), (3, 3), "the link coming back doesn't deliver ours");

        // Its packet again, then the next: the session has each once, in order.
        n.send(&mut d, &ours(&n, Opcode::Info, 0, 0, b"reply")).await;
        n.send(&mut d, &ours(&n, Opcode::Info, 1, 0, b"two")).await;
        assert_eq!(received(&mut session).await, b"two", "the repeat isn't given again");
        let acks = n.heard(&peer).await;
        assert!(acks.iter().all(|p| p.opcode == Opcode::InfoAck && p.flags == 0), "{acks:?}");
        assert_eq!(acks.last().map(|p| p.rx), Some(2), "both acknowledged");

        // Ours goes again on its timer, over the new link, and counts once
        // the far end says so.
        let outs = d.node.tick(d.node.next_deadline().expect("ours is unacknowledged"));
        d.on_node(outs).await;
        let again = n.heard(&peer).await;
        assert_eq!(said(&again), "one", "{again:?}");
        assert_eq!(again.iter().find(|p| p.opcode == Opcode::Info).map(|p| p.tx), Some(0));
        assert_eq!(owed(&mut d), (3, 3), "sent again: not yet delivered");
        n.send(&mut d, &ours(&n, Opcode::InfoAck, 0, 1, b"")).await;
        assert_eq!(owed(&mut d), (0, 0), "delivered");
    }

    /// N21 end to end: a call the node called refuses ends once, for its
    /// caller. The refusal again is nothing, and an acceptance after it (a
    /// retry that crossed the refusal) gets a disconnect, with no session
    /// started for it here.
    #[tokio::test]
    async fn a_refused_call_has_one_outcome_and_a_late_acceptance_is_let_go() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let node = d.node.call.clone();
        d.node.add_neighbor(&far, "QXYZ");
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        heard(&peer).await;
        let (reply, wait) = oneshot::channel();
        let user = Address::parse("Q3DEF").unwrap();
        d.on_cmd(Cmd::Connect { user, dest: far.clone(), reply }).await;
        let mut n = Neighbor { node, call: far, ns: 0, nr: 0 };
        let sent = n.heard(&peer).await;
        let request = sent.iter().find(|p| p.opcode == Opcode::ConnectRequest).unwrap();
        let answer = |n: &Neighbor, flags, tx, rx| Packet {
            index: request.index,
            id: request.id,
            tx,
            rx,
            flags,
            payload: vec![4],
            ..n.packet(Opcode::ConnectAck)
        };
        let refusal = answer(&n, ferrite_netrom::wire::CHOKE, 0, 0);
        n.send(&mut d, &refusal).await;
        assert_eq!(wait.await.unwrap().err().as_deref(), Some("refused"));
        n.send(&mut d, &refusal).await;
        n.send(&mut d, &answer(&n, 0, 3, 4)).await;
        pump(&mut d, &mut cmds).await;
        let got = n.heard(&peer).await;
        let discs: Vec<_> = got.iter().filter(|p| p.opcode == Opcode::DisconnectRequest).collect();
        assert_eq!(discs.len(), 1, "{got:?}");
        assert_eq!((discs[0].index, discs[0].id), (3, 4), "with the far end's numbers");
        assert!(d.circuits.is_empty() && d.connecting.is_empty(), "no circuit here");
        assert!(d.direct.is_empty(), "and no session");
    }

    /// D03: the radio ends mid-service while the daemon goes on (here it's
    /// cancelled; a panic drops it the same way). What it published goes
    /// with it: no links, ports, nodes, or heard list left looking live, and
    /// no output figures. A call waiting for it fails at once, and so does
    /// one asked for after.
    #[tokio::test]
    async fn a_radio_that_stops_takes_what_it_published_with_it() {
        let (d, _cmds) = driver();
        let (mailbox, registry) = (d.mailbox.clone(), d.registry.clone());
        let (handle, mut n, _stop, radio) =
            test_radio("Q2XYZ-7", d.mailbox, d.fwd, d.registry).await;
        let user = Address::parse("Q3DEF").unwrap();
        let waiting = {
            let (h, user, dest) = (handle.clone(), user.clone(), n.call.clone());
            tokio::spawn(async move { h.connect(user, dest).await })
        };
        let request = n.next(Duration::from_secs(5)).await.expect("the call, over a new link");
        assert_eq!(request.opcode, Opcode::ConnectRequest);
        let live = || {
            let links = registry.status().links;
            !links.is_empty()
                && links.iter().all(|l| l.state == "connected")
                && registry.status().radio_output.is_some()
                && !mailbox.ports.lock().unwrap().is_empty()
                && !mailbox.nodes.lock().unwrap().is_empty()
                && !mailbox.heard.lock().unwrap().is_empty()
        };
        for _ in 0..100 {
            if live() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(live(), "running: its link up, its neighbor heard and known");

        radio.abort();
        assert!(radio.await.unwrap_err().is_cancelled());
        let s = registry.status();
        assert!(s.links.is_empty() && s.radio_output.is_none(), "{:?}", s.links);
        assert!(mailbox.ports.lock().unwrap().is_empty(), "no ports for P");
        assert!(mailbox.nodes.lock().unwrap().is_empty(), "no nodes for N");
        assert!(mailbox.heard.lock().unwrap().is_empty(), "no heard list for J");
        let failed = tokio::time::timeout(Duration::from_secs(1), waiting).await;
        assert!(failed.expect("at once").unwrap().is_err(), "the waiting call fails");
        let after =
            tokio::time::timeout(Duration::from_secs(1), handle.connect(user, n.call)).await;
        let Err(e) = after.expect("at once") else { panic!("refused") };
        assert!(e.to_string().contains("node stopped"), "{e}");
    }

    /// D04: a stop with a NET/ROM circuit whose window is full on a link
    /// that acknowledges nothing, a direct link to a busy caller (RNR) with
    /// text held for it, and a link already being released; and nobody
    /// answers. The drain runs to its deadline and no further. Every link
    /// has its release (DISC) by the end, the two still holding data too,
    /// and the warning counts the links left and the bytes they held.
    #[tokio::test]
    async fn a_stop_past_its_deadline_releases_every_link_and_counts_what_was_left() {
        use tracing_subscriber::layer::SubscriberExt;
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::logring::Layer),
        );
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let node = d.node.call.clone();
        let far_key = (node.clone(), far.clone());
        let mut n = Neighbor { node: node.clone(), call: far.clone(), ns: 0, nr: 0 };
        let (_, _, mut session) = call_over(&mut d, &mut n, &peer).await;
        session.write_bytes(&[b'n'; 2000]).await.unwrap();
        pump(&mut d, &mut cmds).await;
        let busy = Address::parse("Q3DEF").unwrap();
        let busy_key = (node.clone(), busy.clone());
        d.on_frame(0, frame(&node, &busy, sabm(), b"")).await;
        let rnr = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &busy, rnr, b"")).await;
        let mut t = d.new_terminal(Chan::Link(busy_key.clone()), "Q3DEF".into());
        t.write_text("held for a busy caller\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        let _ = heard(&peer).await;
        let leaving = Address::parse("Q4GHI").unwrap();
        let leaving_key = (node.clone(), leaving.clone());
        d.on_frame(0, frame(&node, &leaving, sabm(), b"")).await;
        let evs = d.links.get_mut(&leaving_key).unwrap().disconnect(Instant::now());
        d.on_link_events(&leaving_key, evs).await;
        assert!(d.links[&far_key].backlog() > 0 && d.links[&busy_key].backlog() > 0, "held");
        assert_eq!(d.links[&leaving_key].state(), State::AwaitingRelease);
        let held: usize = d.links.values().map(Link::backlog).sum();

        let (_cmd_tx, mut no_cmds) = mpsc::channel(4);
        let (_frame_tx, mut no_frames) = mpsc::channel(4);
        let started = Instant::now();
        d.wind_down(&mut no_cmds, &mut no_frames).await;
        let took = started.elapsed();
        assert!(took >= STOP_DRAIN && took < STOP_DRAIN + Duration::from_secs(1), "{took:?}");
        let got = heard(&peer).await;
        for call in [&far, &busy, &leaving] {
            let released = got.iter().any(|f| f.dest == *call && is(Unnumbered::Disc)(f));
            assert!(released, "no DISC to {call}: {got:?}");
        }
        let (lines, _) = crate::logring::query(&crate::logring::Query {
            event: Some("ax25.links_left_at_stop".into()),
            limit: 1,
            ..Default::default()
        });
        let line = lines.first().expect("the warning");
        let field = |k: &str| line.fields.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
        assert_eq!(field("entries").as_deref(), Some("3"), "{line:?}");
        let bytes: usize = field("bytes").expect("bytes").parse().unwrap();
        assert!(bytes >= held, "{bytes} counted, {held} held");
        drop((session, t));
    }

    /// A node that really runs, with one neighbor (Q2XYZ-7) and its table
    /// kept in `routes`: its stop, its task, the neighbor's socket, where
    /// the node's frames come from, and what it shows the BBS.
    async fn running(
        routes: std::path::PathBuf,
    ) -> (
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
        tokio::net::UdpSocket,
        SocketAddr,
        Arc<Context>,
    ) {
        let (d, _cmds) = driver();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let port: Axip = toml::from_str(&format!(
            "name = 'test'\nkind = 'udp'\npeer = '{}'\nbind = '127.0.0.1:0'\nneighbor = 'Q2XYZ-7'",
            peer.local_addr().unwrap()
        ))
        .unwrap();
        let resolver: Resolver =
            Arc::new(|_, _| Box::pin(async { Err(io::Error::other("no lookups in tests")) }));
        let (stop, rx) = watch::channel(false);
        let mailbox = d.mailbox.clone();
        let (_handle, radio) =
            start_with(resolver, &cfg, &[port], Some(routes), d.mailbox, d.fwd, d.registry, rx)
                .await
                .unwrap();
        let radio = tokio::spawn(radio);
        let mut buf = [0u8; 2048];
        let first = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf));
        let (_, bound) = first.await.unwrap().unwrap();
        (stop, radio, peer, bound, mailbox)
    }

    /// D05: a route learned just before a stop is in the file by the time
    /// the radio has ended, so a node started again at once has it; and a
    /// save that fails is said before the radio ends, not lost with it.
    #[tokio::test]
    async fn a_route_learned_just_before_a_stop_is_saved_before_the_radio_ends() {
        use tracing_subscriber::layer::SubscriberExt;
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::logring::Layer),
        );
        let dir = tempfile::tempdir().unwrap();
        let routes = dir.path().join("netrom-routes.txt");
        let (q2, q3) = (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q3DEF-7").unwrap());
        let knows = |m: &Context| m.nodes.lock().unwrap().iter().any(|n| n.call == "Q3DEF-7");
        let until_known = |m: Arc<Context>| async move {
            for _ in 0..100 {
                if knows(&m) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        };

        let (stop, radio, peer, bound, mailbox) = running(routes.clone()).await;
        peer.send_to(&nodes_with(&q2, &q3, 255).encode_with_fcs(), bound).await.unwrap();
        assert!(until_known(mailbox).await, "learned");
        stop.send(true).unwrap();
        radio.await.unwrap();
        let saved = std::fs::read_to_string(&routes).expect("saved by the time the radio ended");
        assert!(saved.contains("Q3DEF-7"), "{saved}");

        let (stop, radio, _peer, _bound, mailbox) = running(routes.clone()).await;
        assert!(until_known(mailbox).await, "started again at once: the route is back");
        stop.send(true).unwrap();
        radio.await.unwrap();

        let nowhere = dir.path().join("missing").join("netrom-routes.txt");
        let (stop, radio, ..) = running(nowhere.clone()).await;
        stop.send(true).unwrap();
        radio.await.unwrap();
        let (lines, _) = crate::logring::query(&crate::logring::Query {
            event: Some("netrom.routes_not_saved".into()),
            text: Some(nowhere.display().to_string()),
            limit: 1,
            ..Default::default()
        });
        assert_eq!(lines.len(), 1, "the failed save, said before the radio ended");
    }

    /// D07: a node started again while its neighbor still holds the last
    /// run's link and circuit. The new run's circuits have numbers of their
    /// own (a random start in service; a set one here), and the last run's
    /// frames, arriving late, touch nothing. An I frame on the old link is
    /// answered DM and starts nothing; over the new link, the old circuit's
    /// data, acknowledgement, and disconnect reach no session, and the
    /// disconnect is acknowledged, so the neighbor can let go.
    #[tokio::test]
    async fn a_restart_leaves_the_last_runs_late_frames_nothing_to_touch() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut old, _old_cmds, old_peer) = direct(&far).await;
        let mut n = Neighbor { node: old.node.call.clone(), call: far.clone(), ns: 0, nr: 0 };
        let (c1, id1, _gone) = call_over(&mut old, &mut n, &old_peer).await;
        let late = |n: &Neighbor, opcode, payload: &[u8]| Packet {
            index: c1,
            id: id1,
            payload: payload.to_vec(),
            ..n.packet(opcode)
        };
        let late_info = late(&n, Opcode::Info, b"from the last run");
        let late_ack = late(&n, Opcode::InfoAck, b"");
        let late_disc = late(&n, Opcode::DisconnectRequest, b"");
        let (old_ns, old_nr) = (n.ns, n.nr);
        drop(old);

        let (mut d, mut cmds, peer) = direct(&far).await;
        d.node.start_circuits_at(77, 200);
        let node = d.node.call.clone();
        d.node.add_neighbor(&far, "QXYZ");
        let mut f = frame(&node, &far, Control::I { ns: old_ns, nr: old_nr, poll: false }, b"");
        (f.pid, f.info) = (Some(PID_NETROM), late_info.encode());
        d.on_frame(0, f).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Dm)), "the old link isn't this run's: {got:?}");
        assert!(d.circuits.is_empty() && d.direct.is_empty(), "nothing started");
        let key = (node.clone(), far.clone());
        assert!(d.links.get(&key).is_none_or(|l| l.state() == State::Disconnected));

        let mut n = Neighbor { node, call: far, ns: 0, nr: 0 };
        let (c2, id2, mut session) = call_over(&mut d, &mut n, &peer).await;
        assert_ne!((c2, id2), (c1, id1), "this run's own numbers");
        for p in [&late_info, &late_ack, &late_disc] {
            n.send(&mut d, p).await;
        }
        pump(&mut d, &mut cmds).await;
        assert!(received(&mut session).await.is_empty(), "nothing from the last run");
        assert!(d.circuits.contains_key(&c2), "this run's circuit is as it was");
        let answers = n.heard(&peer).await;
        let let_go = answers
            .iter()
            .any(|p| p.opcode == Opcode::DisconnectAck && (p.index, p.id) == (c1, id1));
        assert!(let_go, "the old circuit's disconnect is acknowledged: {answers:?}");
        let now =
            Packet { index: c2, id: id2, payload: b"this run".to_vec(), ..n.packet(Opcode::Info) };
        n.send(&mut d, &now).await;
        assert_eq!(received(&mut session).await, b"this run");
    }

    /// The text in `packets`' information.
    fn said(packets: &[ferrite_netrom::Packet]) -> String {
        let bytes: Vec<u8> = packets
            .iter()
            .filter(|p| p.opcode == ferrite_netrom::Opcode::Info)
            .flat_map(|p| p.payload.clone())
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// A NET/ROM caller over the limit (M07): told so on the circuit once,
    /// the circuit disconnected once that's acknowledged, and no place kept;
    /// the link to the neighbor stays up, and once the place that was taken
    /// is given back, the next circuit gets the mailbox.
    #[tokio::test]
    async fn a_netrom_caller_over_the_limit_is_refused_once() {
        use ferrite_netrom::Opcode;
        let call = Address::parse("Q2XYZ-7").unwrap();
        let user = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, peer) = direct(&call).await;
        let taken = full_house(&mut d, "netrom");
        let places = d.registry.admission("netrom");
        let node = d.node.call.clone();
        d.node.add_neighbor(&call, "QXYZ");
        d.on_frame(0, frame(&node, &call, sabm(), b"")).await;
        heard(&peer).await;
        let mut n = Neighbor { node: node.clone(), call: call.clone(), ns: 0, nr: 0 };
        let request = |n: &Neighbor, id| ferrite_netrom::Packet {
            index: 1,
            id,
            payload: ferrite_netrom::wire::connect_request_payload(4, &user, &call),
            ..n.packet(Opcode::ConnectRequest)
        };

        n.send(&mut d, &request(&n, 1)).await;
        pump(&mut d, &mut cmds).await;
        let got = n.heard(&peer).await;
        let ack = got.iter().find(|p| p.opcode == Opcode::ConnectAck).expect("accepted").clone();
        assert_eq!(said(&got).matches("Too many sessions at once").count(), 1, "{got:?}");
        assert!(!said(&got).contains("Hello"), "{got:?}");
        let infos = got.iter().filter(|p| p.opcode == Opcode::Info).count() as u8;

        // Acknowledged: the circuit is disconnected, once.
        let ours =
            |n: &Neighbor, op| ferrite_netrom::Packet { index: ack.tx, id: ack.rx, ..n.packet(op) };
        let info_ack = ferrite_netrom::Packet { rx: infos, ..ours(&n, Opcode::InfoAck) };
        n.send(&mut d, &info_ack).await;
        tokio::time::sleep(ABANDON_GRACE + Duration::from_millis(100)).await;
        pump(&mut d, &mut cmds).await;
        let got = n.heard(&peer).await;
        let discs = got.iter().filter(|p| p.opcode == Opcode::DisconnectRequest).count();
        assert_eq!(discs, 1, "{got:?}");
        let disc_ack = ours(&n, Opcode::DisconnectAck);
        n.send(&mut d, &disc_ack).await;
        assert!(d.circuits.is_empty(), "the circuit is gone");
        assert_eq!(d.links[&(node.clone(), call.clone())].state(), State::Connected);
        let s = places.stats();
        assert_eq!((s.active, s.refused), (1, 1), "only the place that was taken");

        drop(taken);
        n.send(&mut d, &request(&n, 2)).await;
        pump(&mut d, &mut cmds).await;
        let got = n.heard(&peer).await;
        assert!(said(&got).contains("Hello Q3DEF."), "the next caller gets in: {got:?}");
        assert_eq!((places.stats().active, places.stats().refused), (1, 1));
    }

    /// `C`'s side of a connection whose far end has stopped taking data
    /// (M06): a write is waiting for the allowance when the mailbox lets
    /// go. The waiting write is given up and the terminal closed then, not
    /// when the connection fails.
    #[tokio::test]
    async fn an_onward_link_let_go_mid_write_closes_its_terminal() {
        let (mut d, mut cmds) = driver();
        let key = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let t = d.new_terminal(Chan::Link(key), "test".into());
        t.credit.forget_permits(OUTPUT_ALLOWANCE);
        let link = onward_link(t);
        link.to
            .send(
                ferrite_mailbox::onward::RelayBudget::default().line(b"stuck\r".to_vec()).unwrap(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(cmds.try_recv().is_err(), "the write is waiting");
        drop(link);
        let cmd = tokio::time::timeout(Duration::from_secs(1), cmds.recv())
            .await
            .expect("closed once let go")
            .unwrap();
        assert!(matches!(cmd, Cmd::Close { .. }), "the close, and nothing sent");
    }

    /// `C`'s write to a far end that has stopped taking data (M06) holds up
    /// nothing coming the other way: the far end's prompt still reaches the
    /// mailbox, and letting go still closes the terminal.
    #[tokio::test]
    async fn a_waiting_onward_write_lets_the_far_ends_output_through() {
        let (mut d, mut cmds) = driver();
        let key = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let t = d.new_terminal(Chan::Link(key.clone()), "test".into());
        t.credit.forget_permits(OUTPUT_ALLOWANCE);
        let mut link = onward_link(t);
        // Put one item in, then wait for the writer to take it.
        let initial = link.to.capacity();
        let budget = ferrite_mailbox::onward::RelayBudget::default();
        let limit = ferrite_mailbox::gateway::RELAY_QUEUE_LIMIT;
        link.to.send(budget.line(b"typed\r".to_vec()).unwrap()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while link.to.capacity() < initial {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The channel is empty but the radio writer still holds six bytes.
        assert!(budget.line(vec![0; limit - 6]).is_ok());
        assert!(budget.line(vec![0; limit - 5]).is_err());
        d.deliver_direct(&key, b"remote prompt".to_vec());
        let received = tokio::time::timeout(Duration::from_secs(1), link.from.recv()).await;
        drop(link);
        let close = tokio::time::timeout(Duration::from_secs(1), cmds.recv()).await.unwrap();
        assert!(matches!(close, Some(Cmd::Close { .. })));
        assert!(budget.line(vec![0; limit]).is_ok(), "cancelled write returned its charge");
        assert_eq!(
            received.expect("radio output blocked behind a write").unwrap(),
            b"remote prompt"
        );
    }

    /// Receivers dropped while data is still arriving for them, on other
    /// threads, as sessions end (S11): what they never read is given back,
    /// so once the healthy sessions have read theirs the backlog is back to
    /// nothing, and the busy links, theirs too, are clear again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropped_receivers_give_their_backlog_back() {
        let bbs = Address::parse("Q1ABC").unwrap();
        let (mut d, _cmds, _peer) = direct(&Address::parse("Q2XYZ").unwrap()).await;
        d.port_names.push("TO-Q2".into());
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        let mut keys = Vec::new();
        let mut terminals = Vec::new();
        for n in 1..=6 {
            let far = Address::parse(&format!("Q2XYZ-{n}")).unwrap();
            let (reply, wait) = oneshot::channel();
            d.open_link(bbs.clone(), "TO-Q2", far.clone(), reply, Instant::now()).await;
            d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
            terminals.push(wait.await.unwrap().expect("connected"));
            keys.push((bbs.clone(), far));
        }
        let healthy = terminals.split_off(4);
        // Each reads a little, then goes while what came since is unread,
        // and more comes after.
        let (go, gone) = tokio::sync::watch::channel(false);
        let mut dropping = Vec::new();
        for mut t in terminals {
            let mut gone = gone.clone();
            dropping.push(tokio::spawn(async move {
                t.recv().await;
                gone.wait_for(|g| *g).await.unwrap();
                assert!(!t.rx.is_empty(), "some left unread");
                drop(t);
            }));
        }
        let (read, may_read) = tokio::sync::watch::channel(false);
        let mut reading = Vec::new();
        for mut t in healthy {
            let mut may_read = may_read.clone();
            reading.push(tokio::spawn(async move {
                may_read.wait_for(|r| *r).await.unwrap();
                while let Ok(Some(_)) =
                    tokio::time::timeout(Duration::from_millis(500), t.recv()).await
                {
                }
                t
            }));
        }

        let chunk = vec![b'x'; 16 * 1024];
        let mut was_busy = false;
        for round in 0..12u8 {
            for (_, far) in &keys {
                let i = Control::I { ns: round % 8, nr: 0, poll: false };
                d.on_frame(0, frame(&bbs, far, i, &chunk)).await;
            }
            // Gone before the high mark: the rounds after this one are
            // for receivers that have closed.
            if round == 1 {
                assert!(!d.busy);
                go.send(true).unwrap();
                for t in dropping.drain(..) {
                    t.await.unwrap();
                }
            }
            tokio::task::yield_now().await;
            d.check_busy().await;
            was_busy |= d.busy;
        }
        assert!(was_busy, "the backlog went past the high mark");
        read.send(true).unwrap();
        let mut _kept = Vec::new();
        for t in reading {
            _kept.push(t.await.unwrap());
        }

        assert_eq!(d.queued.load(Ordering::Relaxed), 0, "back to the baseline");
        d.check_busy().await;
        assert!(!d.busy);
        for k in &keys {
            assert!(d.links.get(k).is_none_or(|l| !l.busy()), "{k:?} still busy");
        }
    }

    #[tokio::test]
    async fn a_cancelled_ax25_open_stops_calling() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        let start = Instant::now();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, start).await;
        let key = (bbs, far);
        let timeout = start + Duration::from_secs(120);
        while let Some(due) =
            d.links.get(&key).and_then(Link::next_deadline).filter(|t| *t < timeout)
        {
            let events = d.links.get_mut(&key).unwrap().tick(due);
            d.on_link_events(&key, events).await;
        }
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned_at(timeout).await;
        d.close_abandoned_at(timeout + ABANDON_GRACE).await;
        if let Some(l) = d.links.get_mut(&key)
            && let Some(due) = l.next_deadline()
        {
            let events = l.tick(due);
            d.on_link_events(&key, events).await;
        }
        assert!(
            !heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)),
            "retried SABM after caller left"
        );
        let (reply, _wait) = oneshot::channel();
        d.open_link(key.0, "SECOND", key.1, reply, Instant::now()).await;
        assert!(heard(&peers[1]).await.iter().any(is(Unnumbered::Sabm)), "redial was blocked");
    }

    /// A UA to a link out given up meanwhile: the far end has it up, so
    /// it's disconnected at once, with no session; once, on its own port,
    /// and only while the answer can still be the SABM's.
    #[tokio::test]
    async fn a_late_answer_to_a_cancelled_open_is_disconnected() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        let key = (bbs.clone(), far.clone());
        // Opened, then its caller gone.
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        assert!(!d.links.contains_key(&key));
        // Its UA on the other port isn't its answer.
        d.on_frame(1, frame(&bbs, &far, ua, b"")).await;
        assert!(!heard(&peers[1]).await.iter().any(is(Unnumbered::Disc)));
        // On its own: DISC, and no session.
        d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Disc)));
        assert!(!d.direct.contains_key(&key), "a session on a link nobody wanted");
        // The far end's UA to the DISC ends it.
        d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
        assert!(!d.links.contains_key(&key) && d.releasing.is_empty());
        assert!(heard(&peers[0]).await.is_empty(), "disconnected once");
        // Too late: a stray UA is nothing to answer.
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        drop(wait);
        d.close_abandoned().await;
        let _ = heard(&peers[0]).await;
        *d.cancelled_links.get_mut(&(key.clone(), 0)).unwrap() = Instant::now();
        d.on_frame(0, frame(&bbs, &far, ua, b"")).await;
        assert!(!heard(&peers[0]).await.iter().any(is(Unnumbered::Disc)));
    }

    #[tokio::test]
    async fn a_cancelled_netrom_open_stops_calling() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, _peer) = direct(&far).await;
        d.node.add_neighbor(&far, "QXYZ");
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q3DEF").unwrap(), dest: far, reply }).await;
        let timeout = Instant::now() + Duration::from_secs(120);
        while let Some(due) = d.node.next_deadline().filter(|t| *t <= timeout) {
            let outs = d.node.tick(due);
            d.on_node(outs).await;
        }
        drop(wait);
        d.close_abandoned_at(timeout).await;
        d.close_abandoned_at(timeout + ABANDON_GRACE).await;
        assert!(d.node.next_deadline().is_none(), "left a circuit timer running");
        assert!(d.links.is_empty(), "orphan link still trying to connect");
        assert!(d.circuits.is_empty() && d.connecting.is_empty());
    }

    #[tokio::test]
    async fn cancelling_one_netrom_call_preserves_the_other_on_the_same_link() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, peer) = direct(&far).await;
        d.node.add_neighbor(&far, "QXYZ");
        let (first, cancel) = oneshot::channel();
        let (second, _keep) = oneshot::channel();
        for (call, reply) in [("Q3DEF", first), ("Q4GHI", second)] {
            d.on_cmd(Cmd::Connect {
                user: Address::parse(call).unwrap(),
                dest: far.clone(),
                reply,
            })
            .await;
        }
        // Neither request has gone on the wire while the common link is opening.
        drop(cancel);
        d.close_abandoned().await;
        assert_eq!(d.connecting.len(), 1);
        let ua = Control::U { kind: Unnumbered::Ua, pf: true };
        d.on_frame(0, frame(&d.node.call.clone(), &far, ua, b"")).await;
        let packets: Vec<_> =
            heard(&peer).await.into_iter().filter_map(|f| Packet::decode(&f.info)).collect();
        assert_eq!(packets.len(), 1, "unsent request survived cancellation");
        assert_eq!(packets[0].opcode, Opcode::ConnectRequest);
        let (_, user, _) =
            ferrite_netrom::wire::parse_connect_request(&packets[0].payload).unwrap();
        assert_eq!(user, Address::parse("Q4GHI").unwrap());
    }

    #[tokio::test]
    async fn an_aged_neighbor_can_come_back_on_another_port() {
        use ferrite_netrom::Nodes;
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let far = Address::parse("Q2XYZ-7").unwrap();
        let nodes = Nodes { alias: "QXYZ".into(), entries: vec![] };
        let mut broadcast = frame(
            &Address::parse("NODES").unwrap(),
            &far,
            Control::U { kind: Unnumbered::Ui, pf: false },
            &nodes.encode(),
        );
        broadcast.pid = Some(PID_NETROM);
        d.on_frame(0, broadcast.clone()).await;
        assert_eq!(d.node.route_to(&far), Some(far.clone()));
        for _ in 0..20 {
            d.broadcast().await;
        }
        assert!(d.node.route_to(&far).is_none());
        d.on_frame(1, broadcast).await;
        assert_eq!(d.node.route_to(&far), Some(far.clone()));
        let (reply, _wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q3DEF").unwrap(), dest: far, reply }).await;
        let old = heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm));
        let new = heard(&peers[1]).await.iter().any(is(Unnumbered::Sabm));
        assert_eq!((old, new), (false, true), "SABM on (expired port, newly heard port)");
    }

    #[tokio::test]
    async fn text_while_draining_does_not_start_the_mailbox_again() {
        let (bbs, caller) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&bbs, &caller, sabm(), b"")).await;
        let _ = converse(&mut d, &mut cmds, &peer, (&bbs, &caller), &mut nr).await;
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 0, nr, poll: false }, b"B\r")).await;
        pump(&mut d, &mut cmds).await;
        assert!(text(&heard(&peer).await).0.contains("73!"));
        let key = (bbs.clone(), caller.clone());
        assert!(!d.direct.contains_key(&key));
        // Crossing the unacknowledged goodbye, one more CR arrives on the same link.
        d.on_frame(0, frame(&bbs, &caller, Control::I { ns: 1, nr, poll: false }, b"\r")).await;
        pump(&mut d, &mut cmds).await;
        let after = text(&heard(&peer).await).0;
        assert!(
            !d.direct.contains_key(&key) && !after.contains("Hello"),
            "mailbox restarted before DISC: {after:?}"
        );
    }

    /// One owner on a port between two calls, even while a late answer's
    /// link disconnects: a redial there waits or is refused while the DISC
    /// is out; if it sends SABM, the next valid UA is its.
    #[tokio::test]
    async fn a_redial_has_one_owner_while_a_release_is_out() {
        let (here, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(here.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Disc)));

        let (reply, mut next) = oneshot::channel();
        d.open_link(here.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        let sent = heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm));
        if !sent {
            // Complete release. A deferred call must start, or report busy.
            d.on_frame(0, delayed_ua(&here, &far, true)).await;
            if matches!(next.try_recv(), Ok(Err(_))) {
                return;
            }
            assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        }
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(
            matches!(next.try_recv(), Ok(Ok(_))),
            "new SABM went out but release consumed its UA"
        );
    }

    /// A NET/ROM call placed again on the port of a cancelled one (no DISC
    /// sent yet) takes the UA, which opens its link: no DISC.
    #[tokio::test]
    async fn a_netrom_redial_owns_its_links_answer() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, peer) = direct(&far).await;
        let here = d.node.call.clone();
        d.node.add_neighbor(&far, "QXYZ");
        let open = |reply| Cmd::Connect {
            user: Address::parse("Q3DEF").unwrap(),
            dest: far.clone(),
            reply,
        };
        let (reply, wait) = oneshot::channel();
        d.on_cmd(open(reply)).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        let (reply, _next) = oneshot::channel();
        d.on_cmd(open(reply)).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Sabm)));
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        let got = heard(&peer).await;
        assert!(
            !got.iter().any(is(Unnumbered::Disc)),
            "old cancellation disconnected the new NET/ROM transport"
        );
        assert!(got.iter().any(|f| f.pid == Some(PID_NETROM)
            && Packet::decode(&f.info).is_some_and(|p| p.opcode == Opcode::ConnectRequest)));
    }

    /// Stopped, the node lets its sockets go, readers waiting or not.
    #[tokio::test]
    async fn a_stopped_node_lets_its_sockets_go() {
        use tokio::net::UdpSocket;
        let (d, _cmds) = driver();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let port: Axip = toml::from_str(&format!(
            "name = 'test'\nkind = 'udp'\npeer = '{}'\nbind = '127.0.0.1:0'\nneighbor = 'Q2XYZ-7'",
            peer.local_addr().unwrap()
        ))
        .unwrap();
        let (stop, rx) = watch::channel(false);
        let (handle, radio) =
            start(&cfg, &[port], None, d.mailbox, d.fwd, d.registry, rx).await.unwrap();
        let radio = tokio::spawn(radio);
        // Learn the actual ephemeral bind address from the first NODES broadcast.
        let mut bytes = [0u8; 2048];
        let (_, bound) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), radio).await.unwrap().unwrap();
        assert!(handle.cmd.is_closed());
        drop(handle);
        for _ in 0..50 {
            match UdpSocket::bind(bound).await {
                Ok(_) => return,
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(e) => panic!("unexpected bind failure: {e}"),
            }
        }
        panic!("driver stopped but idle receiver still owns the UDP port");
    }

    /// A NET/ROM call whose link is still disconnecting on its port (a late
    /// answer's) waits: no SABM while the DISC is out, then its link opens
    /// and the request goes once the release is done.
    #[tokio::test]
    async fn a_netrom_call_waits_for_a_release_on_its_port() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, peer) = direct(&far).await;
        let here = d.node.call.clone();
        d.node.add_neighbor(&far, "QXYZ");
        let open = |reply| Cmd::Connect {
            user: Address::parse("Q3DEF").unwrap(),
            dest: far.clone(),
            reply,
        };
        let (reply, wait) = oneshot::channel();
        d.on_cmd(open(reply)).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Disc)), "the late answer let go");
        let (reply, _next) = oneshot::channel();
        d.on_cmd(open(reply)).await;
        assert!(heard(&peer).await.is_empty(), "nothing while the DISC is out");
        // The release done, the waiting link opens; its UA lets the request go.
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Sabm)));
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        let got = heard(&peer).await;
        assert!(!got.iter().any(is(Unnumbered::Disc)), "{got:?}");
        assert!(got.iter().any(|f| f.pid == Some(PID_NETROM)
            && Packet::decode(&f.info).is_some_and(|p| p.opcode == Opcode::ConnectRequest)));
    }

    /// The far end starting a link where an open of ours was given up (no
    /// DISC sent): its SABM is answered, and the cancelled open's guard is
    /// gone, so nothing later takes the link's frames for a late answer.
    #[tokio::test]
    async fn an_incoming_sabm_settles_a_cancelled_open() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        assert_eq!(d.cancelled_links.len(), 1);
        d.on_frame(0, frame(&bbs, &far, sabm(), b"")).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Ua)));
        assert!(d.cancelled_links.is_empty());
        assert!(d.links.contains_key(&(bbs, far)));
    }

    /// At a stop, a link that's up is disconnected and its answer heard;
    /// nothing new is opened meanwhile.
    #[tokio::test]
    async fn a_stop_disconnects_the_links() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, _cmds, peer) = direct(&caller).await;
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)));
        let (cmd_tx, mut cmds) = mpsc::channel(4);
        let (frame_tx, mut frames) = mpsc::channel(4);
        let (reply, refused) = oneshot::channel();
        cmd_tx
            .send(Cmd::Connect {
                user: Address::parse("Q4GHI").unwrap(),
                dest: Address::parse("Q2XYZ-7").unwrap(),
                reply,
            })
            .await
            .unwrap();
        let ua = frame(&node, &caller, Control::U { kind: Unnumbered::Ua, pf: true }, b"");
        frame_tx.send((0, ua)).await.unwrap();
        let started = Instant::now();
        d.wind_down(&mut cmds, &mut frames).await;
        assert!(started.elapsed() < STOP_DRAIN, "waited out the bound");
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Disc)));
        assert!(d.links.is_empty());
        assert!(matches!(refused.await, Ok(Err(_))), "opened something while stopping");
    }

    #[tokio::test]
    async fn a_stop_hears_the_answers_to_its_discs() {
        use tokio::net::UdpSocket;
        let (d, _cmds) = driver();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg: NetRom = toml::from_str("call = 'Q1ABC-7'\nalias = 'QABC'").unwrap();
        let port: Axip = toml::from_str(&format!(
            "name = 'test'\nkind = 'udp'\npeer = '{}'\nbind = '127.0.0.1:0'\nneighbor = 'Q2XYZ-7'",
            peer.local_addr().unwrap()
        ))
        .unwrap();
        let (stop, rx) = watch::channel(false);
        let (_handle, radio) =
            start(&cfg, &[port], None, d.mailbox, d.fwd, d.registry, rx).await.unwrap();
        let mut radio = tokio::spawn(radio);
        let mut buf = [0u8; 2048];
        let (_, bound) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let node = Address::parse("Q1ABC-7").unwrap();
        let remote = Address::parse("Q2XYZ-7").unwrap();
        peer.send_to(&frame(&node, &remote, sabm(), b"").encode_with_fcs(), bound).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is(Unnumbered::Ua)(&Frame::decode_with_fcs(&buf[..n]).unwrap()));
        stop.send(true).unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(is(Unnumbered::Disc)(&Frame::decode_with_fcs(&buf[..n]).unwrap()));
        // Only answer once the peer has actually received DISC.
        tokio::time::sleep(Duration::from_millis(50)).await;
        peer.send_to(&delayed_ua(&node, &remote, true).encode_with_fcs(), bound).await.unwrap();
        let prompt = tokio::time::timeout(STOP_DRAIN / 2, &mut radio).await;
        if prompt.is_err() {
            radio.await.unwrap();
            panic!("peer returned UA over UDP but shutdown waited out the drain deadline");
        }
        prompt.unwrap().unwrap();
        let _rebound = UdpSocket::bind(bound).await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_admits_no_new_link() {
        let node = Address::parse("Q1ABC-7").unwrap();
        let remote = Address::parse("Q2XYZ-7").unwrap();
        let newcomer = Address::parse("Q3DEF").unwrap();
        let (mut d, _cmds, peer) = direct(&remote).await;
        d.on_frame(0, frame(&node, &remote, sabm(), b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)));
        let (_tx, mut cmds) = mpsc::channel(4);
        let (tx, mut frames) = mpsc::channel(4);
        tx.send((0, frame(&node, &newcomer, sabm(), b""))).await.unwrap();
        tx.send((0, delayed_ua(&node, &remote, true))).await.unwrap();
        tx.send((0, delayed_ua(&node, &newcomer, true))).await.unwrap();
        d.wind_down(&mut cmds, &mut frames).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(|f| f.dest == remote && is(Unnumbered::Disc)(f)));
        assert!(
            !got.iter().any(|f| f.dest == newcomer && is(Unnumbered::Ua)(f)),
            "shutdown accepted a fresh inbound SABM"
        );
    }

    #[tokio::test]
    async fn a_netrom_call_waits_for_an_ordinary_release() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let here = d.node.call.clone();
        d.node.add_neighbor(&far, "QDEF");
        d.on_frame(0, frame(&here, &far, sabm(), b"")).await;
        d.on_frame(0, frame(&here, &far, Control::I { ns: 0, nr: 0, poll: false }, b"\r")).await;
        let mut nr = 0;
        let welcome = converse(&mut d, &mut cmds, &peer, (&here, &far), &mut nr).await;
        assert!(text(&welcome).0.contains("Hello"));
        d.on_frame(0, frame(&here, &far, Control::I { ns: 1, nr, poll: false }, b"B\r")).await;
        let closing = converse(&mut d, &mut cmds, &peer, (&here, &far), &mut nr).await;
        assert!(text(&closing).0.contains("73!"));
        assert!(closing.iter().any(is(Unnumbered::Disc)));
        let (reply, _next) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q4GHI").unwrap(), dest: far.clone(), reply })
            .await;
        assert!(heard(&peer).await.is_empty(), "no SABM while DISC is outstanding");
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Sabm)), "ordinary release lost the waiting request");
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(heard(&peer).await.iter().any(|f| f.pid == Some(PID_NETROM)
            && Packet::decode(&f.info).is_some_and(|p| p.opcode == Opcode::ConnectRequest)));
    }

    /// A NET/ROM call that waited on an ordinary release and was given up
    /// meanwhile: its request is taken back, and nothing opens once the
    /// release is done.
    #[tokio::test]
    async fn a_call_given_up_while_waiting_opens_nothing() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let here = d.node.call.clone();
        d.node.add_neighbor(&far, "QDEF");
        d.on_frame(0, frame(&here, &far, sabm(), b"")).await;
        d.on_frame(0, frame(&here, &far, Control::I { ns: 0, nr: 0, poll: false }, b"\r")).await;
        let mut nr = 0;
        let _ = converse(&mut d, &mut cmds, &peer, (&here, &far), &mut nr).await;
        d.on_frame(0, frame(&here, &far, Control::I { ns: 1, nr, poll: false }, b"B\r")).await;
        let closing = converse(&mut d, &mut cmds, &peer, (&here, &far), &mut nr).await;
        assert!(closing.iter().any(is(Unnumbered::Disc)));
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q4GHI").unwrap(), dest: far.clone(), reply })
            .await;
        assert_eq!(d.waiting.len(), 1);
        drop(wait);
        d.close_abandoned().await;
        assert!(d.waiting.is_empty(), "the request was taken back");
        d.on_frame(0, delayed_ua(&here, &far, true)).await;
        assert!(heard(&peer).await.is_empty(), "opened a link for a call given up");
        assert!(d.links.is_empty());
    }

    /// A stopping node refuses a new circuit asked for over a link that's
    /// still open (here, in the frame that acknowledges its last output):
    /// the caller hears refused, never connected.
    #[tokio::test]
    async fn a_stopping_node_refuses_a_new_circuit_on_an_open_link() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, socket) = direct(&far).await;
        let here = d.node.call.clone();
        d.on_frame(0, frame(&here, &far, sabm(), b"")).await;
        let outstanding = nr_ack(&far, &here, 0, 0).info;
        d.on_node(vec![Out::Send { neighbor: far.clone(), packet: outstanding }]).await;
        let sent = heard(&socket).await;
        assert!(sent.iter().any(|f| f.pid == Some(PID_NETROM)));

        let mut caller = Node::new(far.clone(), "QXYZ", NodeParams::default());
        caller.add_neighbor(&here, "QABC");
        let (circuit, request) =
            caller.connect(&Address::parse("Q3DEF").unwrap(), &here, Instant::now()).unwrap();
        let Out::Send { packet, .. } = &request[0] else { panic!() };
        let mut incoming = frame(&here, &far, Control::I { ns: 0, nr: 1, poll: false }, packet);
        incoming.pid = Some(PID_NETROM);
        let (_cmd_tx, mut cmds) = mpsc::channel(4);
        let (tx, mut frames) = mpsc::channel(4);
        tx.send((0, incoming)).await.unwrap();
        // End the link after the response, independent of the response length.
        let mut dm = frame(&here, &far, Control::U { kind: Unnumbered::Dm, pf: true }, b"");
        dm.command = false;
        tx.send((0, dm)).await.unwrap();
        d.wind_down(&mut cmds, &mut frames).await;

        let mut events = Vec::new();
        for f in heard(&socket).await {
            if f.pid == Some(PID_NETROM) {
                events.extend(caller.receive(&here, &f.info, Instant::now()));
            }
        }
        assert!(
            !events.contains(&Out::Connected { circuit }),
            "caller saw success during shutdown: {events:?}"
        );
        assert!(events.contains(&Out::Closed { circuit, reason: "refused" }), "{events:?}");
    }

    /// C09: the far end's SABM took over from an open given up; the old
    /// SABM's UA, arriving after, is nothing to the link that's up, and
    /// the next text reaches its one session.
    #[tokio::test]
    async fn an_old_answer_after_a_takeover_leaves_the_new_link_alone() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        drop(wait);
        d.close_abandoned().await;
        d.on_frame(0, frame(&bbs, &far, sabm(), b"")).await;
        let key = (bbs.clone(), far.clone());
        assert_eq!(d.direct.len(), 1, "one session on the far end's link");
        let _ = heard(&peers[0]).await;
        d.on_frame(0, delayed_ua(&bbs, &far, true)).await;
        d.on_frame(0, frame(&bbs, &far, Control::I { ns: 0, nr: 0, poll: false }, b"hi\r")).await;
        let got = heard(&peers[0]).await;
        assert!(!got.iter().any(is(Unnumbered::Disc)), "old cleanup tore it down: {got:?}");
        assert_eq!(d.links[&key].state(), State::Connected);
        assert_eq!(d.direct.len(), 1);
        assert!(d.releasing.is_empty() && d.cancelled_links.is_empty());
    }

    /// C10: an old port's release whose DISC is never answered retries on
    /// that port alone, then ends, while the new link on the other port
    /// carries its data throughout.
    #[tokio::test]
    async fn an_unanswered_release_retries_only_on_its_own_port() {
        let (local, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, mut cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(local.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        drop(wait);
        d.close_abandoned().await;
        let (reply, next) = oneshot::channel();
        d.open_link(local.clone(), "SECOND", far.clone(), reply, Instant::now()).await;
        d.on_frame(0, delayed_ua(&local, &far, true)).await;
        d.on_frame(1, delayed_ua(&local, &far, true)).await;
        let mut terminal = next.await.unwrap().unwrap();
        let (_, _) = (heard(&peers[0]).await, heard(&peers[1]).await);
        // A's DISC never answered: each retry on A, none on B.
        let slot = ((local.clone(), far.clone()), 0);
        let mut discs = 0;
        while let Some(due) = d.releasing.get(&slot).and_then(Link::next_deadline) {
            d.tick_releasing(due).await;
            discs += heard(&peers[0]).await.iter().filter(|f| is(Unnumbered::Disc)(f)).count();
            assert!(!heard(&peers[1]).await.iter().any(is(Unnumbered::Disc)));
        }
        assert!(discs > 0, "A's DISC was retried");
        assert!(d.releasing.is_empty(), "A's release ended");
        // B is up and carries data.
        terminal.write_text("still here\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        assert_eq!(text(&heard(&peers[1]).await).0, "still here\r");
        assert_eq!(d.links[&(local, far)].state(), State::Connected);
    }

    /// C11: the waiter gone and the UA arriving on the same turn, either
    /// way round: no session without an owner, and nothing left after.
    #[tokio::test]
    async fn a_waiter_gone_as_the_answer_comes_leaves_nothing() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let key = (bbs.clone(), far.clone());
        for ua_first in [true, false] {
            let (mut d, mut cmds) = driver();
            let peers = two_ports(&mut d).await;
            let (reply, wait) = oneshot::channel();
            d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
            let _ = heard(&peers[0]).await;
            drop(wait);
            if ua_first {
                // Up, but its terminal has no one: the sweep ends it.
                d.on_frame(0, delayed_ua(&bbs, &far, true)).await;
                let later = Instant::now() + ABANDON_GRACE;
                d.close_abandoned().await;
                d.close_abandoned_at(later).await;
                pump(&mut d, &mut cmds).await;
            } else {
                d.close_abandoned().await;
                d.on_frame(0, delayed_ua(&bbs, &far, true)).await;
            }
            let got = heard(&peers[0]).await;
            assert!(got.iter().any(is(Unnumbered::Disc)), "ua_first {ua_first}: {got:?}");
            d.on_frame(0, delayed_ua(&bbs, &far, true)).await;
            assert!(
                d.links.is_empty()
                    && d.releasing.is_empty()
                    && d.direct.is_empty()
                    && d.connecting_links.is_empty()
                    && d.cancelled_links.is_empty(),
                "ua_first {ua_first}: something left"
            );
            assert!(!d.link_port.contains_key(&key));
        }
    }

    /// C12: an open given up and never answered is forgotten once its time
    /// is past, with nothing else happening; a UA after that is no answer.
    #[tokio::test]
    async fn a_cancelled_open_is_forgotten_on_time() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        drop(wait);
        d.close_abandoned().await;
        let _ = heard(&peers[0]).await;
        let until = *d.cancelled_links.values().next().expect("remembered");
        assert!(until <= Instant::now() + 2 * LinkParams::default().t1);
        d.cancel_opens(until).await;
        assert!(d.cancelled_links.is_empty(), "kept past its time");
    }

    /// C13: an open whose SABMs all went unanswered is remembered as one
    /// given up: a UA just after gets a DISC.
    #[tokio::test]
    async fn an_answer_just_after_the_last_sabm_is_let_go() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        let key = (bbs.clone(), far.clone());
        while let Some(due) = d.links.get(&key).and_then(Link::next_deadline) {
            let evs = d.links.get_mut(&key).unwrap().tick(due);
            d.on_link_events(&key, evs).await;
        }
        assert_eq!(wait.await.unwrap().err().as_deref(), Some("no answer"));
        let _ = heard(&peers[0]).await;
        d.on_frame(0, delayed_ua(&bbs, &far, true)).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Disc)));
        assert!(!d.direct.contains_key(&key), "no session on it");
    }

    /// A17: a link draining after its session is disconnected once none of
    /// its data has been acknowledged for DRAIN_STALL: a peer answering busy
    /// (RNR) acknowledging nothing doesn't count as progress; one that
    /// acknowledges data restarts the wait.
    #[tokio::test]
    async fn a_drain_that_makes_no_progress_is_ended() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let key = (node.clone(), caller.clone());
        let s = |kind, nr| Control::S { kind, nr, pf: false };
        for progress in [false, true] {
            let (mut d, mut cmds, peer) = direct(&caller).await;
            d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
            let mut t = d.new_terminal(Chan::Link(key.clone()), "t".into());
            t.write_text(&"X".repeat(3000)).await.unwrap();
            drop(t);
            pump(&mut d, &mut cmds).await;
            let _ = heard(&peer).await;
            let base = Instant::now();
            assert!(d.closing.contains(&key) && d.links[&key].backlog() > 0);
            let minutes = |m: u64| base + Duration::from_secs(m * 60 + 1);
            let rnr0 = frame(&node, &caller, s(ferrite_ax25::Supervisory::Rnr, 0), b"");
            d.on_frame(0, rnr0).await;
            d.close_drained_at(minutes(4)).await;
            if progress {
                let rr1 = frame(&node, &caller, s(ferrite_ax25::Supervisory::Rr, 1), b"");
                d.on_frame(0, rr1).await;
                d.close_drained_at(minutes(4)).await;
            }
            let _ = heard(&peer).await;
            d.close_drained_at(minutes(5)).await;
            let at_five = heard(&peer).await.iter().any(is(Unnumbered::Disc));
            assert_eq!(at_five, !progress, "progress {progress}: DISC at five minutes");
            if progress {
                d.close_drained_at(minutes(9)).await;
                assert!(heard(&peer).await.iter().any(is(Unnumbered::Disc)), "five more without");
            }
            assert!(!d.closing.contains(&key) && d.draining.is_empty());
        }
    }

    /// S12: far ends that stop taking data (busy) make their writers wait,
    /// rather than the node keep what they write: at most
    /// [`OUTPUT_ALLOWANCE`] of each session's is held, however much it
    /// writes (eight 124 KiB writes each, here). Meanwhile another
    /// session's words still go. Once the writers end, what's kept is what
    /// they had out, and a drain that goes nowhere ends with nothing kept.
    #[tokio::test]
    async fn a_writer_waits_once_the_far_end_stops_taking_data() {
        let (mut d, mut cmds) = driver();
        let peers = two_ports(&mut d).await;
        let node = d.node.call.clone();
        let (mut keys, mut writers) = (Vec::new(), Vec::new());
        for (i, call) in ["Q3DEF", "Q4GHI"].into_iter().enumerate() {
            let far = Address::parse(call).unwrap();
            d.on_frame(i, frame(&node, &far, sabm(), b"")).await;
            let rnr = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
            d.on_frame(i, frame(&node, &far, rnr, b"")).await;
            let key = (node.clone(), far);
            let mut t = d.new_terminal(Chan::Link(key.clone()), call.into());
            keys.push(key);
            writers.push(tokio::spawn(async move {
                let block = "X".repeat(124 * 1024);
                for _ in 0..8 {
                    t.write_text(&block).await?;
                }
                io::Result::Ok(())
            }));
        }
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        for (key, w) in keys.iter().zip(&writers) {
            assert!(!w.is_finished(), "the writer waits");
            let held = d.links[key].backlog();
            assert!(held > 0 && held <= OUTPUT_ALLOWANCE, "held {held}");
        }
        assert!(cmds.is_empty(), "nothing waits in the command queue either");

        // A session on a link that's moving still gets its words out.
        let other = Address::parse("Q5JKL").unwrap();
        d.on_frame(0, frame(&node, &other, sabm(), b"")).await;
        let _ = heard(&peers[0]).await;
        let mut t = d.new_terminal(Chan::Link((node.clone(), other.clone())), "Q5JKL".into());
        t.write_text("still here\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        assert!(text(&heard(&peers[0]).await).0.contains("still here"));

        // The writers end: kept for them, only what they had out.
        for w in &writers {
            w.abort();
        }
        for w in writers {
            let _ = w.await;
        }
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        assert_eq!(d.credits.len(), 1, "only the live session has an allowance");
        let kept: usize = keys.iter().map(|k| d.links[k].backlog()).sum();
        assert!(kept <= 2 * OUTPUT_ALLOWANCE, "kept {kept}");
        assert!(keys.iter().all(|k| d.closing.contains(k)));
        // `status` says so.
        d.publish_links();
        let o = d.registry.status().radio_output.unwrap();
        assert_eq!((o.sessions, o.ended, o.kept), (1, 2, kept), "{o:?}");
        // Nothing acknowledged for DRAIN_STALL: disconnected, nothing kept.
        d.close_drained_at(Instant::now() + DRAIN_STALL + Duration::from_secs(1)).await;
        assert!(keys.iter().all(|k| !d.closing.contains(k)));
        let kept: usize = keys.iter().map(|k| d.links.get(k).map_or(0, Link::backlog)).sum();
        assert_eq!(kept, 0);
        drop(t);
    }

    /// The allowance comes back as the far end acknowledges: a writer with
    /// far more than it to send gets all of it out, in order, on a link
    /// that's moving, and the link never holds more than the allowance.
    #[tokio::test]
    async fn a_writer_goes_on_as_its_data_is_acknowledged() {
        let caller = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let node = d.node.call.clone();
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        let key = (node.clone(), caller.clone());
        let mut t = d.new_terminal(Chan::Link(key.clone()), "Q3DEF".into());
        let sent: Vec<u8> = (0..48 * 1024).map(|i| b'a' + (i % 26) as u8).collect();
        let body = sent.clone();
        let writer = tokio::spawn(async move {
            t.write_bytes(&body).await.unwrap();
            t
        });
        let (mut got, mut nr, mut buf) = (Vec::new(), 0u8, [0u8; 2048]);
        for _ in 0..2000 {
            tokio::task::yield_now().await;
            while let Ok(cmd) = cmds.try_recv() {
                d.on_cmd(cmd).await;
            }
            assert!(d.links[&key].backlog() <= OUTPUT_ALLOWANCE);
            d.settle_credits();
            let mut new = 0;
            while let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(5), peer.recv_from(&mut buf)).await
            {
                let f = Frame::decode_with_fcs(&buf[..n]).unwrap();
                if matches!(f.control, Control::I { .. }) && f.pid == Some(PID_NONE) {
                    got.extend_from_slice(&f.info);
                    new += 1;
                }
            }
            if new > 0 {
                nr = (nr + new) % 8;
                let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
                d.on_frame(0, frame(&node, &caller, rr, b"")).await;
            }
            if writer.is_finished() && got.len() == sent.len() {
                break;
            }
        }
        assert!(writer.is_finished(), "the writer got everything out");
        assert_eq!(got, sent, "all of it, in order, once");
        d.settle_credits();
        assert_eq!(d.credits[&Chan::Link(key)].owed, 0, "nothing still counted against it");
        drop(writer.await.unwrap());
    }

    /// A NET/ROM circuit that takes nothing (no acknowledgement) holds at
    /// most a session's allowance; the writer waits.
    #[tokio::test]
    async fn a_circuit_holds_at_most_the_allowance() {
        use ferrite_netrom::{Opcode, Packet};
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let local = d.node.call.clone();
        d.on_frame(0, frame(&local, &far, sabm(), b"")).await;
        d.node.add_neighbor(&far, "QXYZ");
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q3DEF").unwrap(), dest: far.clone(), reply })
            .await;
        let req = heard(&peer).await.into_iter().find_map(|f| Packet::decode(&f.info)).unwrap();
        let ack = Packet {
            origin: far.clone(),
            dest: local.clone(),
            ttl: 9,
            index: req.index,
            id: req.id,
            tx: 3,
            rx: 4,
            opcode: Opcode::ConnectAck,
            flags: 0,
            payload: vec![4],
        };
        let mut f = frame(&local, &far, Control::I { ns: 0, nr: 1, poll: false }, &ack.encode());
        f.pid = Some(PID_NETROM);
        d.on_frame(0, f).await;
        let mut t =
            tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap().unwrap();
        let Chan::Circuit(circuit) = t.chan else { panic!("a circuit") };
        let writer = tokio::spawn(async move {
            let block = vec![b'X'; 124 * 1024];
            for _ in 0..8 {
                t.write_bytes(&block).await?;
            }
            io::Result::Ok(())
        });
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        assert!(!writer.is_finished(), "the writer waits");
        let held = d.node.backlog(circuit);
        assert!(held > 0 && held <= OUTPUT_ALLOWANCE, "held {held}");
        writer.abort();
        let _ = writer.await;
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        assert!(d.credits.is_empty());
        assert!(d.node.backlog(circuit) <= OUTPUT_ALLOWANCE, "kept for its last words, no more");
    }

    /// The driver wakes for a closing circuit's DRAIN_STALL itself: with
    /// nothing else due (no NET/ROM or link timer until after the test),
    /// a circuit closing choked with a byte outstanding, whose stall is
    /// backdated to end in 350 ms, is disconnected on the wire then: not
    /// before, and not only once some other timer wakes the driver.
    #[tokio::test]
    async fn an_idle_driver_wakes_to_end_a_stalled_closing_circuit() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let mut n = Neighbor { node: d.node.call.clone(), call: far, ns: 0, nr: 0 };
        let (c, id, mut terminal) = call_over(&mut d, &mut n, &peer).await;
        terminal.write_bytes(b"x").await.unwrap();
        drop(terminal);
        pump(&mut d, &mut cmds).await;
        assert_eq!(said(&n.heard(&peer).await), "x");
        // Acknowledge AX.25, leave the NET/ROM byte outstanding.
        let busy = Packet {
            index: c,
            id,
            flags: ferrite_netrom::wire::CHOKE,
            ..n.packet(Opcode::InfoAck)
        };
        n.send(&mut d, &busy).await;
        assert_eq!(d.node.closing(), vec![(c, 1)]);
        // A quiet link, with no delayed link acknowledgement pending.
        let _ = heard(&peer).await;
        for l in d.links.values_mut() {
            let _ = l.tick(Instant::now() + Duration::from_millis(500));
        }
        let due = Instant::now() + Duration::from_millis(350);
        d.draining_circuits.get_mut(&c).unwrap().1 = due - DRAIN_STALL;
        let limit = due + Duration::from_secs(2);
        assert!(d.node.next_deadline().unwrap() > limit);
        assert!(d.links.values().filter_map(Link::next_deadline).all(|t| t > limit));
        let (_tx, resolved) = mpsc::unbounded_channel();
        let (_frames_tx, frames) = mpsc::channel(1);
        let (_broadcast_tx, broadcasts) = mpsc::channel(1);
        let (_stop, stopped) = watch::channel(false);
        let radio = tokio::spawn(d.run(
            cmds,
            frames,
            broadcasts,
            resolved,
            Duration::from_secs(900),
            stopped,
        ));
        let arrived = tokio::time::timeout_at(limit.into(), async {
            let mut buf = [0u8; 2048];
            loop {
                let (n, _) = peer.recv_from(&mut buf).await.unwrap();
                let f = Frame::decode_with_fcs(&buf[..n]).unwrap();
                // To the far end's numbers for the circuit (call_over's).
                if let Some(p) = Packet::decode(&f.info)
                    && p.opcode == Opcode::DisconnectRequest
                    && (p.index, p.id) == (3, 4)
                {
                    break Instant::now();
                }
            }
        })
        .await;
        radio.abort();
        let _ = radio.await;
        let at = arrived.expect("driver slept through the circuit's own drain deadline");
        assert!(at >= due, "cut off early");
    }

    /// #28's other side: a NET/ROM circuit closing after its session is
    /// disconnected once none of its data is acknowledged for DRAIN_STALL,
    /// though its peer answers every try, choked, and the log says what it
    /// held. A frame taken now and then starts the wait again; a choke that
    /// lifts lets it drain and disconnect as usual; a peer that stops
    /// answering ends it sooner, by the circuit's own retries. A live
    /// session's circuit is kept as long as its peer answers.
    #[tokio::test]
    async fn a_closing_circuit_that_takes_nothing_is_ended() {
        use ferrite_netrom::{Opcode, Packet, wire::CHOKE};
        use tracing_subscriber::layer::SubscriberExt;
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::events::Layer),
        );
        let abandoned = || {
            crate::events::snapshot()
                .into_iter()
                .find(|(e, _)| e == "netrom.drain_abandoned")
                .map_or(0, |(_, c)| c.count)
        };
        let far = Address::parse("Q2XYZ-7").unwrap();
        for case in ["stalled", "moving", "relieved", "silent", "live"] {
            let live = case == "live";
            let (mut d, mut cmds, peer) = direct(&far).await;
            let local = d.node.call.clone();
            d.on_frame(0, frame(&local, &far, sabm(), b"")).await;
            d.node.add_neighbor(&far, "QXYZ");
            let (reply, wait) = oneshot::channel();
            let user = Address::parse("Q3DEF").unwrap();
            d.on_cmd(Cmd::Connect { user, dest: far.clone(), reply }).await;
            let req = heard(&peer).await.into_iter().find_map(|f| Packet::decode(&f.info)).unwrap();
            let answer = |opcode, rx: u8, flags: u8| {
                let payload = if opcode == Opcode::ConnectAck { vec![4] } else { vec![] };
                let (index, id) = (req.index, req.id);
                let (origin, dest) = (far.clone(), local.clone());
                Packet { origin, dest, ttl: 9, index, id, tx: 3, rx, opcode, flags, payload }
                    .encode()
            };
            let control = Control::I { ns: 0, nr: 1, poll: false };
            let mut f = frame(&local, &far, control, &answer(Opcode::ConnectAck, 4, 0));
            f.pid = Some(PID_NETROM);
            d.on_frame(0, f).await;
            let mut t =
                tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap().unwrap();
            let Chan::Circuit(circuit) = t.chan else { panic!("a circuit") };
            t.write_bytes(&[b'X'; 3000]).await.unwrap();
            let session = live.then_some(t);
            pump(&mut d, &mut cmds).await;
            d.close_drained_at(Instant::now()).await;
            // From when the wait began, at the pump's own look.
            let base = d.draining_circuits.get(&circuit).map_or_else(Instant::now, |e| e.1);
            let closing = if live { vec![] } else { vec![(circuit, 3000)] };
            assert_eq!(d.node.closing(), closing, "{case}");
            assert_eq!(d.node.backlog(circuit), 3000, "{case}");
            let before = abandoned();
            let minutes = |m: u64| base + Duration::from_secs(m * 60);
            // Each try answered, choked, taking nothing (at four minutes, a
            // frame if moving; or the choke lifts); or never, if silent.
            let mut took = 0u8;
            while let Some(due) = d.node.next_deadline().filter(|due| *due < minutes(5)) {
                let outs = d.node.tick(due);
                d.on_node(outs).await;
                let four = due >= minutes(4);
                if case == "relieved" && four {
                    while !d.node.closing().is_empty() && took < 20 {
                        took += 1;
                        let outs = d.node.receive(&far, &answer(Opcode::InfoAck, took, 0), due);
                        d.on_node(outs).await;
                    }
                } else if case != "silent" {
                    took = took.max(u8::from(case == "moving" && four));
                    let outs = d.node.receive(&far, &answer(Opcode::InfoAck, took, CHOKE), due);
                    d.on_node(outs).await;
                }
                d.close_drained_at(due).await;
                if matches!(case, "stalled" | "moving" | "live") {
                    assert!(d.node.backlog(circuit) > 0, "{case}: ended at {:?}", due - base);
                }
            }
            d.close_drained_at(minutes(5)).await;
            let open = d.node.backlog(circuit) > 0;
            assert_eq!(open, case == "moving" || live, "{case}: at five minutes");
            if case == "moving" {
                assert_eq!(d.node.acked_frames(circuit), 1);
            }
            d.close_drained_at(minutes(10)).await;
            let warned = abandoned() - before;
            assert_eq!(warned, u64::from(matches!(case, "stalled" | "moving")), "{case}");
            assert!(d.draining_circuits.is_empty(), "{case}");
            let kept = if live { 3000 } else { 0 };
            assert_eq!(d.node.backlog(circuit), kept, "{case}: at ten minutes");
            drop(session);
        }
    }

    /// What's kept for ended sessions is bounded all told: past
    /// [`RETAINED_BUDGET`], the largest are cut off until it fits.
    #[tokio::test]
    async fn what_ended_sessions_keep_has_a_budget() {
        let (mut d, _cmds) = driver();
        let _peers = two_ports(&mut d).await;
        let node = d.node.call.clone();
        let now = Instant::now();
        let mut keys = Vec::new();
        // Twenty ended sessions, one allowance each (the last a KiB more):
        // 321 KiB in all.
        let calls =
            (1..=15).map(|n| format!("Q3DEF-{n}")).chain((1..=5).map(|n| format!("Q4GHI-{n}")));
        for (i, call) in calls.enumerate() {
            let far = Address::parse(&call).unwrap();
            d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
            let rnr = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
            d.on_frame(0, frame(&node, &far, rnr, b"")).await;
            let key = (node.clone(), far);
            let n = OUTPUT_ALLOWANCE + usize::from(i == 19) * 1024;
            d.links.get_mut(&key).unwrap().send(PID_NONE, &vec![b'X'; n], now);
            d.closing.insert(key.clone());
            keys.push(key);
        }
        let kept = |d: &Driver| -> usize {
            keys.iter().filter(|k| d.closing.contains(*k)).map(|k| d.links[k].backlog()).sum()
        };
        assert!(kept(&d) > RETAINED_BUDGET);
        d.keep_to_budget(now).await;
        assert!(kept(&d) <= RETAINED_BUDGET, "kept {}", kept(&d));
        assert!(!d.closing.contains(&keys[19]), "the largest goes first");
        // 321 KiB less the largest and three more is 256 KiB: no more cut.
        assert_eq!(d.closing.len(), 16);
    }

    /// A direct mailbox session ends on a link that stays up for NET/ROM,
    /// with text still unacknowledged (the peer busy): that text counts as
    /// kept for an ended session, though the link isn't disconnecting.
    #[tokio::test]
    async fn text_left_on_a_shared_link_counts_as_kept() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, _peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key = (node.clone(), far.clone());
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        d.on_frame(0, nr_ack(&node, &far, 0, 0)).await;
        assert!(d.netrom_links.contains(&key));
        let busy = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &far, busy, b"")).await;
        d.on_frame(0, frame(&node, &far, Control::I { ns: 1, nr: 0, poll: false }, b"B\r")).await;
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        d.close_drained().await;
        assert!(!d.direct.contains_key(&key));
        assert!(d.credits.is_empty());
        let text = d.links[&key].backlog_of(PID_NONE);
        let (_, retained) = d.retained();
        assert_eq!(retained, text, "ended text on the shared link must be charged while pending");
    }

    /// Session after session on a busy shared link, each writing an
    /// allowance and ending: each new one starts charged with what the last
    /// left, so together they hold one allowance, not one each.
    #[tokio::test]
    async fn sessions_on_a_shared_link_share_one_allowance() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, _peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key = (node.clone(), far.clone());
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        d.on_frame(0, nr_ack(&node, &far, 0, 0)).await;
        let busy = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &far, busy, b"")).await;
        for _ in 0..17 {
            if !d.links.contains_key(&key) || d.closing.contains(&key) {
                break;
            }
            let mut terminal = d.new_terminal(Chan::Link(key.clone()), "Q3DEF".into());
            let data = "x".repeat(OUTPUT_ALLOWANCE);
            let _ =
                tokio::time::timeout(Duration::from_millis(300), terminal.write_text(&data)).await;
            drop(terminal);
            while let Ok(cmd) = cmds.try_recv() {
                d.on_cmd(cmd).await;
                d.settle_credits();
            }
            d.close_drained().await;
        }
        let text = d.links.get(&key).map_or(0, |l| l.backlog_of(PID_NONE));
        assert!(text <= RETAINED_BUDGET, "{text} bytes remain, {} reported", d.retained().1);
    }

    /// Our call to a partner and its call to us cross: the call holds the
    /// partner and an offer in flight. The incoming session is answered
    /// receive-only, and touches neither the offer nor its outcome.
    #[tokio::test]
    async fn a_crossed_call_leaves_the_calling_sessions_offers_alone() {
        use ferrite_store::{NewMessage, UserRecord};
        let (mut d, mut cmds) = driver();
        let fwd = d.fwd.clone();
        let guard = fwd.sessions.begin("Q2XYZ").unwrap();
        let id = fwd
            .store
            .call(|s| {
                let id = s
                    .transaction(|tx| {
                        let u = tx.upsert_user(&UserRecord {
                            login: "Q2XYZ".into(),
                            ..Default::default()
                        })?;
                        tx.set_roles(u, "user,bbs")?;
                        let id = tx.insert_message(&NewMessage {
                            bid: Some("F10_Q1ABC".into()),
                            kind: Some('B'),
                            to_addr: Some("tech@ww".into()),
                            from_addr: Some("q1abc@q1abc".into()),
                            raw: b"Subject: F10\r\n\r\nData\r\n".to_vec(),
                            origin: "test".into(),
                            ..Default::default()
                        })?;
                        tx.queue_forward(id, "Q2XYZ")?;
                        Ok(id)
                    })
                    .unwrap();
                assert_eq!(s.claim_offers("Q2XYZ", 0, 1, 1).unwrap().len(), 1);
                id
            })
            .await
            .unwrap();
        // The outgoing session still owns its proposal. The partner calls in and quits.
        let mut incoming = d.terminal(7, "Q2XYZ".into());
        d.on_node(vec![Out::Data { circuit: 7, data: b"FQ\r".to_vec() }]).await;
        crate::forward::answer(&mut incoming, &fwd, "Q2XYZ", ferrite_mailbox::SID_B1, "netrom")
            .await;
        let (rows, _) = fwd
            .store
            .read(|s| s.sessions(&ferrite_store::SessionFilter::default(), 0, 10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].via.as_str(), rows[0].outcome), ("netrom", ferrite_store::Outcome::Ok));
        assert!(rows[0].receive_only, "answered while our call held the partner");
        let state = fwd.store.call(move |s| s.offer_state(id, "Q2XYZ").unwrap()).await.unwrap();
        assert_eq!(
            state.as_deref(),
            Some("offered"),
            "incoming SID released the outgoing session's live claim"
        );
        assert!(fwd.sessions.begin("Q2XYZ").is_none());
        drop(incoming);
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        assert!(d.circuits.is_empty() && d.credits.is_empty());
        // The owner aborts. A subsequent call can retry exactly this offer.
        fwd.store
            .call(move |s| {
                assert!(s.has_offered("Q2XYZ", Some(1)).unwrap());
                assert_eq!(
                    s.transaction(|tx| tx.release_offers(Some("Q2XYZ"), Some(1))).unwrap(),
                    1
                );
                let due = s.forward_queue("Q2XYZ", 10).unwrap();
                assert_eq!(due.len(), 1);
                assert_eq!(due[0].message_id, id);
            })
            .await
            .unwrap();
        drop(guard);
        assert!(fwd.sessions.begin("Q2XYZ").is_some());
    }

    /// Over the budget, a shared link loses only the ended session's text
    /// not yet sent: its NET/ROM frames stay, and so does the link.
    #[tokio::test]
    async fn the_budget_spares_net_rom_on_a_shared_link() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, _cmds, _peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key = (node.clone(), far.clone());
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        d.on_frame(0, nr_ack(&node, &far, 0, 0)).await;
        let busy = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &far, busy, b"")).await;
        let now = Instant::now();
        let link = d.links.get_mut(&key).unwrap();
        link.send(PID_NETROM, &[7u8; 2000], now);
        link.send(PID_NONE, &vec![b'X'; RETAINED_BUDGET + 4096], now);
        d.keep_to_budget(now).await;
        let link = &d.links[&key];
        assert_eq!(link.backlog_of(PID_NETROM), 2000, "NET/ROM untouched");
        assert_eq!(link.backlog_of(PID_NONE), 0, "the text, none of it sent, all dropped");
        assert_eq!(link.state(), State::Connected, "the link stays up");
        assert!(d.retained().1 <= RETAINED_BUDGET);
    }

    /// A link reset (SABM) on a shared link: it drops the text frame out
    /// awaiting acknowledgement and keeps the one not yet sent. The charge
    /// comes back for what was dropped, once, however often it's settled;
    /// the reset isn't taken for an acknowledgement; and a real one later
    /// returns the rest, once.
    #[tokio::test]
    async fn a_reset_returns_only_what_it_dropped_and_only_once() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, _cmds, peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key = (node.clone(), far.clone());
        let chan = Chan::Link(key.clone());
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        d.on_frame(0, nr_ack(&node, &far, 0, 0)).await;
        assert!(d.netrom_links.contains(&key));
        let now = Instant::now();
        let _ = heard(&peer).await;
        // One text frame is outstanding. A busy indication keeps the second pending.
        let ev = d.links.get_mut(&key).unwrap().send(PID_NONE, b"first", now);
        d.on_link_events(&key, ev).await;
        assert_eq!(text(&heard(&peer).await).1, 1);
        let busy = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &far, busy, b"")).await;
        let ev = d.links.get_mut(&key).unwrap().send(PID_NONE, b"second", now);
        assert!(ev.is_empty());
        assert_eq!(d.retained().1, 11);
        let _t = d.new_terminal(chan.clone(), "Q3DEF".into());
        let room = d.credits[&chan].room.clone();
        assert_eq!(room.available_permits(), OUTPUT_ALLOWANCE - 11);
        assert_eq!(d.retained().1, 0);

        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        d.settle_credits();
        d.settle_credits();
        let got = heard(&peer).await;
        assert_eq!(text(&got).1, 1);
        assert!(got.iter().any(|f| f.info == b"second"));
        assert_eq!(d.links[&key].acked_frames(), 0);
        assert_eq!(d.links[&key].backlog_of(PID_NONE), 6);
        assert_eq!(room.available_permits(), OUTPUT_ALLOWANCE - 6);

        let ack = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 1, pf: false };
        d.on_frame(0, frame(&node, &far, ack, b"")).await;
        d.settle_credits();
        d.settle_credits();
        assert_eq!(room.available_permits(), OUTPUT_ALLOWANCE);
        assert_eq!(d.credits[&chan].owed, 0);
    }

    /// The charge a new session starts with for text left on its link comes
    /// back once, as that text is acknowledged, however often it's settled.
    #[tokio::test]
    async fn text_left_on_a_link_is_charged_until_acknowledged() {
        let far = Address::parse("Q3DEF").unwrap();
        let (mut d, mut cmds, peer) = direct(&far).await;
        let node = d.node.call.clone();
        let key = (node.clone(), far.clone());
        let chan = Chan::Link(key.clone());
        d.on_frame(0, frame(&node, &far, sabm(), b"")).await;
        let busy = Control::S { kind: ferrite_ax25::Supervisory::Rnr, nr: 0, pf: false };
        d.on_frame(0, frame(&node, &far, busy, b"")).await;
        d.links.get_mut(&key).unwrap().send(PID_NONE, &[b'X'; 1000], Instant::now());
        let t = d.new_terminal(chan.clone(), "Q3DEF".into());
        assert_eq!(d.credits[&chan].room.available_permits(), OUTPUT_ALLOWANCE - 1000);
        // Ready again: the text goes, and is acknowledged.
        let rr = |nr| Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
        d.on_frame(0, frame(&node, &far, rr(0), b"")).await;
        let sent = text(&heard(&peer).await).1;
        assert!(sent > 0);
        d.on_frame(0, frame(&node, &far, rr(sent % 8), b"")).await;
        d.settle_credits();
        d.settle_credits();
        assert_eq!(d.credits[&chan].room.available_permits(), OUTPUT_ALLOWANCE, "back, once");
        assert_eq!(d.credits[&chan].owed, 0);
        // The session ends: its allowance goes with it, nothing owed.
        drop(t);
        pump(&mut d, &mut cmds).await;
        d.settle_credits();
        assert!(!d.credits.contains_key(&chan));
    }

    fn delayed_ua(local: &Address, remote: &Address, final_bit: bool) -> Frame {
        let mut reply =
            frame(local, remote, Control::U { kind: Unnumbered::Ua, pf: final_bit }, b"");
        reply.command = false;
        reply
    }

    /// F06. The peer gets the whole B1 block, but the last response is
    /// only an AX.25 RR. After losing the link the sender must retry by BID.
    #[tokio::test]
    async fn link_ack_without_b1_confirmation_retries_the_same_bid() {
        use ferrite_fwd::fbb::{FbbProposal, read_message};
        use ferrite_netrom::{Opcode, Packet};
        use ferrite_store::{NewMessage, Store, StoreHandle};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        let mut db = Store::open(&path).unwrap();
        let bid = "F06_Q1ABC";
        let id = db
            .transaction(|tx| {
                let id = tx.insert_message(&NewMessage {
                    bid: Some(bid.into()),
                    kind: Some('B'),
                    to_addr: Some("tech@ww".into()),
                    from_addr: Some("q1abc@q1abc".into()),
                    subject: Some("F06 test".into()),
                    raw: b"Subject: F06 test\r\n\r\nF06 body\r\n".to_vec(),
                    origin: "test".into(),
                    ..Default::default()
                })?;
                tx.queue_forward(id, "Q2XYZ")?;
                Ok(id)
            })
            .unwrap();
        drop(db);
        for retry in [false, true] {
            let far = Address::parse("Q2XYZ-7").unwrap();
            let (mut d, mut cmds, peer) = direct(&far).await;
            let mut db = Store::open(&path).unwrap();
            db.transaction(|tx| tx.recover_offers()).unwrap();
            let due = db.due_queue("Q2XYZ", i64::MAX, 10).unwrap();
            assert_eq!(due.len(), 1);
            assert_eq!((due[0].message_id, due[0].bid.as_deref()), (id, Some(bid)));
            Arc::get_mut(&mut d.fwd).unwrap().store = StoreHandle::spawn(db);
            let fwd = d.fwd.clone();
            let local = d.node.call.clone();
            let key = (local.clone(), far.clone());
            d.on_frame(0, frame(&local, &far, sabm(), b"")).await;
            d.node.add_neighbor(&far, "QXYZ");
            let (reply, wait) = oneshot::channel();
            d.on_cmd(Cmd::Connect {
                user: Address::parse("Q1ABC").unwrap(),
                dest: far.clone(),
                reply,
            })
            .await;
            let req = heard(&peer).await.into_iter().find_map(|f| Packet::decode(&f.info)).unwrap();
            assert_eq!(req.opcode, Opcode::ConnectRequest);
            let ack = Packet {
                origin: far.clone(),
                dest: local.clone(),
                ttl: 9,
                index: req.index,
                id: req.id,
                tx: 3,
                rx: 4,
                opcode: Opcode::ConnectAck,
                flags: 0,
                payload: vec![4],
            };
            let packet = |ns, nr, p: Packet| {
                let mut f = frame(&local, &far, Control::I { ns, nr, poll: false }, &p.encode());
                f.pid = Some(PID_NETROM);
                f
            };
            d.on_frame(0, packet(0, 1, ack.clone())).await;
            let mut t =
                tokio::time::timeout(Duration::from_secs(2), wait).await.unwrap().unwrap().unwrap();
            let data =
                |tx, rx, payload| Packet { opcode: Opcode::Info, tx, rx, payload, ..ack.clone() };
            d.on_frame(
                0,
                packet(1, 1, data(0, 0, format!("{}\r>\r", ferrite_mailbox::SID_B1).into_bytes())),
            )
            .await;
            let mut session = Box::pin(fwd.call(&mut t, "Q2XYZ"));
            let mut nr = 1;
            let mut rx = 0;
            let mut bytes = Vec::new();
            // Read through the proposal, then accept only on the first call.
            let mut accepted = false;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let cmd = tokio::select! {
                        res=&mut session=>panic!("session ended early {res:?}"),
                        c=cmds.recv()=>c.unwrap(),
                    };
                    d.on_cmd(cmd).await;
                    for f in heard(&peer).await {
                        if let Control::I { ns, .. } = f.control {
                            assert_eq!(ns, nr);
                            nr = (nr + 1) % 8;
                            let p = Packet::decode(&f.info).unwrap();
                            if p.opcode == Opcode::Info {
                                assert_eq!(p.tx, rx);
                                rx += 1;
                                bytes.extend_from_slice(&p.payload);
                            }
                        }
                    }
                    if accepted {
                        let (mut decoder, _) = terminal(&[&bytes], 1);
                        let received = read_message(&mut decoder).await.unwrap().unwrap();
                        assert_eq!(received.title, "F06 test");
                        assert!(String::from_utf8_lossy(&received.text).contains("F06 body"));
                        break;
                    }
                    if bytes.ends_with(b"F>\r") {
                        let text = String::from_utf8_lossy(&bytes);
                        let proposal = text.split('\r').find_map(FbbProposal::parse).unwrap();
                        assert_eq!(proposal.bid, bid);
                        if retry {
                            break;
                        }
                        bytes.clear();
                        accepted = true;
                        d.on_frame(0, packet(2, nr, data(1, rx, b"FS +\r".to_vec()))).await;
                    }
                }
            })
            .await
            .unwrap();
            let state = || async {
                fwd.store.call(move |s| s.offer_state(id, "Q2XYZ").unwrap().unwrap()).await.unwrap()
            };
            if retry {
                // The recipient already stored the first transmission.
                d.on_frame(0, packet(2, nr, data(1, rx, b"FS -\rFQ\r".to_vec()))).await;
                let summary = tokio::time::timeout(Duration::from_secs(2), &mut session)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(summary.declined_by_partner, 1);
                assert_eq!(summary.sent, 0);
                assert_eq!(state().await, "declined");
                assert!(cmds.is_empty(), "a declined retry must send no body");
            } else {
                assert!(d.links[&key].backlog() > 0);
                let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
                d.on_frame(0, frame(&local, &far, rr, b"")).await;
                assert_eq!(d.links[&key].backlog(), 0);
                assert!(d.node.backlog(req.index) > 0, "only the link was acknowledged");
                assert_eq!(state().await, "offered");
                let disc = Control::U { kind: Unnumbered::Disc, pf: true };
                d.on_frame(0, frame(&local, &far, disc, b"")).await;
                assert!(!d.links.contains_key(&key));
                // Leave every subsequent retransmission unanswered.
                for _ in 0..=NodeParams::default().retries {
                    let outs = d.node.tick(d.node.next_deadline().unwrap());
                    d.on_node(outs).await;
                }
                assert!(
                    tokio::time::timeout(Duration::from_secs(2), &mut session)
                        .await
                        .unwrap()
                        .is_err()
                );
                assert_eq!(state().await, "pending");
            }
            drop(session);
            fwd.store.shutdown();
            tokio::time::timeout(Duration::from_secs(2), async {
                while fwd.store.is_alive() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        let final_db = Store::open_existing(&path).unwrap();
        assert_eq!(final_db.offer_state(id, "Q2XYZ").unwrap().as_deref(), Some("declined"));
        assert!(final_db.forward_queue("Q2XYZ", 10).unwrap().is_empty());
    }

    /// F07: a B1 confirmation whose write waits on the store while the
    /// session is cut off, its terminal dropped and its circuit number given
    /// to a new one: the write still commits once, logged in the original
    /// session with its BID, and nothing is logged unconfirmed. Ignored for
    /// the ordinary run: it needs a process-wide log subscriber, which
    /// another test here installs; CI runs it on its own.
    #[tokio::test]
    #[ignore = "uses a process-wide logging subscriber; run on its own"]
    async fn a_late_confirmation_after_the_slot_is_reused_is_recorded_once() {
        use ferrite_store::{NewMessage, Store, StoreHandle};
        use tracing::Instrument;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        let log = tmp.path().join("capture.log");
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(std::fs::File::create(&log).unwrap()))
            .try_init()
            .unwrap();
        let (mut d, mut cmds) = driver();
        let mut db = Store::open(&path).unwrap();
        let id = db
            .transaction(|tx| {
                let id = tx.insert_message(&NewMessage {
                    bid: Some("F07_Q1ABC".into()),
                    kind: Some('B'),
                    to_addr: Some("tech@ww".into()),
                    from_addr: Some("q1abc@q1abc".into()),
                    subject: Some("F07 test".into()),
                    raw: b"Subject: F07 test\r\n\r\nData\r\n".to_vec(),
                    origin: "test".into(),
                    ..Default::default()
                })?;
                tx.queue_forward(id, "Q2XYZ")?;
                Ok(id)
            })
            .unwrap();
        Arc::get_mut(&mut d.fwd).unwrap().store = StoreHandle::spawn(db);
        let fwd = d.fwd.clone();
        let mut t = d.terminal(5, "first".into());
        let epoch = t.epoch;
        let input = |text: String| Out::Data { circuit: 5, data: text.into_bytes() };
        d.on_node(vec![input(format!("{}\r>\rFS +\r", ferrite_mailbox::SID_B1))]).await;
        let mut session = Box::pin(
            fwd.call(&mut t, "Q2XYZ").instrument(ferrite_fwd::session_span("Q2XYZ", "out")),
        );
        let mut observed = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    r=&mut session => panic!("ended before peer confirmation: {r:?}"),
                    c=cmds.recv() => {
                        let Some(Cmd::Send{data,..})=c else {panic!("no payload")};
                        let block=data.first()==Some(&1);
                        observed.extend_from_slice(&data);
                        if block {break;}
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(String::from_utf8_lossy(&observed).contains("F07_Q1ABC"));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (ready, blocked) = tokio::sync::oneshot::channel();
        fwd.store.call_later(move |_| {
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        blocked.await.unwrap();
        // The only outstanding read gets its complete confirmation. Poll to the store wait.
        d.on_node(vec![input("FQ\r".into())]).await;
        std::future::poll_fn(|cx| {
            assert!(session.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let read_log = || std::fs::read_to_string(&log).unwrap();
        assert!(!read_log().contains("forwarding.confirmed"));
        drop(session);
        d.on_node(vec![Out::Closed { circuit: 5, reason: "peer closed" }]).await;
        drop(t);
        let second = d.terminal(5, "second".into());
        assert_ne!(epoch, second.epoch);
        let stale = cmds.recv().await.unwrap();
        assert!(matches!(stale, Cmd::Close { .. }));
        d.on_cmd(stale).await;
        let next = ferrite_fwd::session_span("Q3DEF", "out");
        let _guard = next.enter();
        release.send(()).unwrap();
        fwd.store.call(|_| ()).await.unwrap();
        assert!(d.current(&Chan::Circuit(5), second.epoch));
        fwd.store.shutdown();
        let reopened = Store::open_existing(&path).unwrap();
        assert_eq!(reopened.offer_state(id, "Q2XYZ").unwrap().as_deref(), Some("sent"));
        assert_eq!(reopened.message_queue(id).unwrap().len(), 1);
        let logs = read_log();
        let matches: Vec<_> = logs.lines().filter(|l| l.contains("forwarding.confirmed")).collect();
        assert_eq!(matches.len(), 1, "{logs}");
        let transmitted = logs.lines().find(|l| l.contains("forwarding.transmitted")).unwrap();
        let token =
            transmitted.split("session=").nth(1).unwrap().split_whitespace().next().unwrap();
        assert!(
            matches[0].contains(&format!("session={token} "))
                && matches[0].contains("Q2XYZ")
                && matches[0].contains("F07_Q1ABC"),
            "{logs}"
        );
        assert!(!logs.contains("forwarding.unconfirmed"), "{logs}");
    }

    #[tokio::test]
    async fn a_late_answer_to_a_withdrawn_netrom_transport_is_disconnected() {
        let far = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, _cmds, peer) = direct(&far).await;
        let local = d.node.call.clone();
        d.node.add_neighbor(&far, "QXYZ");
        let (reply, wait) = oneshot::channel();
        d.on_cmd(Cmd::Connect { user: Address::parse("Q3DEF").unwrap(), dest: far.clone(), reply })
            .await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        assert!(d.links.is_empty(), "no other call needs this transport");
        d.on_frame(0, delayed_ua(&local, &far, true)).await;
        let got = heard(&peer).await;
        assert!(got.iter().any(is(Unnumbered::Disc)), "no DISC after cancelled transport: {got:?}");
        assert!(got.iter().all(|f| f.pid != Some(PID_NETROM)));
    }

    #[tokio::test]
    async fn a_ua_without_final_is_not_the_late_answer() {
        let (local, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(local.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        d.on_frame(0, delayed_ua(&local, &far, false)).await;
        let stray = heard(&peers[0]).await;
        assert!(!stray.iter().any(is(Unnumbered::Disc)), "UA without F triggered DISC");
        d.on_frame(0, delayed_ua(&local, &far, true)).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Disc)));
    }

    #[tokio::test]
    async fn a_redial_on_another_port_keeps_the_old_ports_cleanup() {
        let (local, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(local.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Sabm)));
        drop(wait);
        d.close_abandoned().await;
        let (reply, mut next) = oneshot::channel();
        d.open_link(local.clone(), "SECOND", far.clone(), reply, Instant::now()).await;
        assert!(heard(&peers[1]).await.iter().any(is(Unnumbered::Sabm)));
        d.on_frame(0, delayed_ua(&local, &far, true)).await;
        let old = heard(&peers[0]).await;
        assert!(old.iter().any(is(Unnumbered::Disc)), "redial erased old-port cleanup: {old:?}");
        assert!(matches!(next.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        // The old port's answer to its DISC ends the cleanup, and doesn't
        // touch the new link.
        d.on_frame(0, delayed_ua(&local, &far, true)).await;
        assert!(d.releasing.is_empty());
        assert!(matches!(next.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(heard(&peers[1]).await.is_empty());
        // The new link comes up on its own UA.
        d.on_frame(1, delayed_ua(&local, &far, true)).await;
        let _t = next.try_recv().unwrap().unwrap();
    }

    /// Two ports, each with a peer listening, and their names.
    async fn two_ports(d: &mut Driver) -> [tokio::net::UdpSocket; 2] {
        let mut peers = Vec::new();
        for name in ["FIRST", "SECOND"] {
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = peer.local_addr().unwrap();
            let port = Transport::udp("127.0.0.1:0".parse().unwrap(), vec![addr]).await.unwrap();
            d.ports.push(Port::fixed(Arc::new(port), addr));
            d.port_names.push(name.into());
            peers.push(peer);
        }
        peers.try_into().unwrap()
    }

    /// Two ports on one socket, one of whose peers can't be sent to (R05):
    /// each failed send is counted for `status` (`axip.send_failed`), and the
    /// other peer's NODES and link go on as before, on its own port.
    #[tokio::test]
    async fn a_failing_peer_on_a_shared_socket_leaves_the_other_alone() {
        use tracing_subscriber::layer::SubscriberExt;
        let _logs = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::events::Layer),
        );
        let failed = || {
            crate::events::snapshot()
                .into_iter()
                .find(|(e, _)| e == "axip.send_failed")
                .map_or(0, |(_, c)| c.count)
        };
        let (mut d, _cmds) = driver();
        let healthy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let good = healthy.local_addr().unwrap();
        // An IPv6 peer for an IPv4 socket: every send to it fails at once.
        let bad: std::net::SocketAddr = "[::1]:9".parse().unwrap();
        let shared = Arc::new(
            Transport::udp("127.0.0.1:0".parse().unwrap(), vec![good, bad]).await.unwrap(),
        );
        d.ports.push(Port::fixed(shared.clone(), good));
        d.ports.push(Port::fixed(shared, bad));
        d.port_names.extend(["GOOD".into(), "BAD".into()]);
        let (q2, q3) = (Address::parse("Q2XYZ-7").unwrap(), Address::parse("Q3DEF-7").unwrap());
        // The failing one first, so a send that stopped at it would starve
        // the other.
        for (n, port) in [(&q3, 1), (&q2, 0)] {
            d.node.add_neighbor(n, "QN");
            d.neighbors.push((n.clone(), "QN".into()));
            d.port_of.insert(n.clone(), port);
        }

        let before = failed();
        d.send_nodes().await;
        let got = heard(&healthy).await;
        assert!(got.iter().any(|f| f.dest.call() == "NODES"), "{got:?}");
        assert!(failed() > before, "the failure counted");

        let node = d.node.call.clone();
        let before = failed();
        d.on_frame(1, frame(&node, &q3, sabm(), b"")).await;
        assert!(failed() > before, "its UA couldn't go");
        d.on_frame(0, frame(&node, &q2, sabm(), b"")).await;
        let got = heard(&healthy).await;
        assert!(got.iter().any(|f| is(Unnumbered::Ua)(f) && f.dest == q2), "{got:?}");
        assert_eq!(d.link_port[&(node.clone(), q2.clone())], 0);
        assert_eq!(d.link_port[&(node.clone(), q3.clone())], 1);
        d.send_nodes().await;
        assert!(heard(&healthy).await.iter().any(|f| f.dest.call() == "NODES"), "still");
    }

    /// A caller gone from one port and back on another is answered on the
    /// new one: the link was the old port's only while it lasted.
    #[tokio::test]
    async fn a_reconnect_on_another_port_is_answered_there() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, _cmds) = driver();
        let peers = two_ports(&mut d).await;
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Ua)));
        d.on_frame(0, frame(&node, &caller, Control::U { kind: Unnumbered::Disc, pf: true }, b""))
            .await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Ua)));
        d.on_frame(1, frame(&node, &caller, sabm(), b"")).await;
        let new = heard(&peers[1]).await.iter().any(is(Unnumbered::Ua));
        let old = heard(&peers[0]).await.iter().any(is(Unnumbered::Ua));
        assert_eq!((new, old), (true, false), "UA on (new port, old port)");
    }

    /// A link out to a station on one port stays there when another call
    /// here opens one to the same station on another port.
    #[tokio::test]
    async fn a_second_call_cannot_move_a_link_to_another_port() {
        let (bbs, far) = (Address::parse("Q1ABC").unwrap(), Address::parse("Q2XYZ").unwrap());
        let (mut d, mut cmds) = driver();
        let [first, second] = two_ports(&mut d).await;
        let (reply, wait) = oneshot::channel();
        d.open_link(bbs.clone(), "FIRST", far.clone(), reply, Instant::now()).await;
        assert!(heard(&first).await.iter().any(is(Unnumbered::Sabm)));
        d.on_frame(0, frame(&bbs, &far, Control::U { kind: Unnumbered::Ua, pf: true }, b"")).await;
        let mut terminal = wait.await.unwrap().unwrap();
        let (reply, _wait) = oneshot::channel();
        d.open_link(Address::parse("Q3DEF").unwrap(), "SECOND", far, reply, Instant::now()).await;
        assert!(heard(&second).await.iter().any(is(Unnumbered::Sabm)), "the other link's own");
        terminal.write_text("first link\n").await.unwrap();
        pump(&mut d, &mut cmds).await;
        let one = text(&heard(&first).await).0;
        let two = text(&heard(&second).await).0;
        assert_eq!((one, two), ("first link\r".to_string(), String::new()));
    }

    /// While a caller's link is up on one port, the same caller on another
    /// is told no (DM), and nothing from there reaches the link: not a
    /// connect, not an acknowledgement.
    #[tokio::test]
    async fn a_link_hears_only_its_own_port() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds) = driver();
        let peers = two_ports(&mut d).await;
        d.port_params = vec![LinkParams { window: 1, ..Default::default() }; 2];
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        assert!(heard(&peers[0]).await.iter().any(is(Unnumbered::Ua)));
        d.on_frame(1, frame(&node, &caller, sabm(), b"")).await;
        let other = heard(&peers[1]).await;
        assert!(other.iter().any(is(Unnumbered::Dm)) && other.len() == 1, "{other:?}");
        // Two frames' worth queued, one sent (window 1).
        let mut terminal = d.new_terminal(Chan::Link((node.clone(), caller.clone())), "t".into());
        let room = LinkParams::default().paclen;
        terminal.write_text(&"X".repeat(2 * room)).await.unwrap();
        pump(&mut d, &mut cmds).await;
        assert_eq!(text(&heard(&peers[0]).await).1, 1);
        // An acknowledgement from the other port moves nothing.
        let rr = |nr| Control::S { kind: ferrite_ax25::Supervisory::Rr, nr, pf: false };
        d.on_frame(1, frame(&node, &caller, rr(1), b"")).await;
        assert_eq!(text(&heard(&peers[0]).await).1, 0, "advanced by the other port");
        assert!(heard(&peers[1]).await.is_empty());
        // From its own, the next frame goes.
        d.on_frame(0, frame(&node, &caller, rr(1), b"")).await;
        assert_eq!(text(&heard(&peers[0]).await).1, 1);
    }

    /// An incoming link takes its port's settings, whoever calls: here
    /// maxframe 1, so the second frame waits for the first's ack.
    #[tokio::test]
    async fn an_incoming_link_takes_its_ports_settings() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let neighbor = Address::parse("Q2XYZ-7").unwrap();
        let (mut d, mut cmds, peer) = direct(&neighbor).await;
        d.port_names.push("TO-Q2".into());
        d.neighbors.push((neighbor, "QXYZ".into()));
        d.port_params.push(LinkParams { paclen: 256, window: 1, ..Default::default() });
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        assert!(heard(&peer).await.iter().any(is(Unnumbered::Ua)));
        let mut terminal = d.new_terminal(Chan::Link((node.clone(), caller.clone())), "t".into());
        terminal.write_text(&"X".repeat(512)).await.unwrap();
        pump(&mut d, &mut cmds).await;
        let (received, count) = text(&heard(&peer).await);
        assert_eq!(count, 1, "maxframe 1: frames sent before the first ack");
        assert_eq!(received, "X".repeat(256));
        let rr = Control::S { kind: ferrite_ax25::Supervisory::Rr, nr: 1, pf: false };
        d.on_frame(0, frame(&node, &caller, rr, b"")).await;
        assert_eq!(text(&heard(&peer).await), ("X".repeat(256), 1), "the second, after it");
    }

    /// Whether a link carries NET/ROM ends with the link: a text session on
    /// the next one is disconnected when it ends.
    #[tokio::test]
    async fn a_new_text_link_does_not_inherit_an_old_netrom_session() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let ends = (&node, &caller);
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        d.on_frame(0, nr_ack(&node, &caller, 0, 0)).await;
        d.on_frame(0, frame(&node, &caller, Control::U { kind: Unnumbered::Disc, pf: true }, b""))
            .await;
        let _ = heard(&peer).await;
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        d.on_frame(0, frame(&node, &caller, Control::I { ns: 0, nr: 0, poll: false }, b"\r")).await;
        let mut nr = 0;
        let welcome = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(text(&welcome).0.contains("Hello"));
        d.on_frame(0, frame(&node, &caller, Control::I { ns: 1, nr, poll: false }, b"B\r")).await;
        let got = converse(&mut d, &mut cmds, &peer, ends, &mut nr).await;
        assert!(text(&got).0.contains("73!"));
        assert!(got.iter().any(is(Unnumbered::Disc)), "a previous link kept this text link open");
    }

    /// NET/ROM that arrives while a direct session's link waits to be
    /// disconnected makes it a shared link: it stays up.
    #[tokio::test]
    async fn netrom_traffic_arrives_before_a_pending_direct_close() {
        let (node, caller) = (Address::parse("Q1ABC-7").unwrap(), Address::parse("Q3DEF").unwrap());
        let (mut d, mut cmds, peer) = direct(&caller).await;
        let mut nr = 0;
        d.on_frame(0, frame(&node, &caller, sabm(), b"")).await;
        d.on_frame(0, frame(&node, &caller, Control::I { ns: 0, nr, poll: false }, b"\r")).await;
        let _ = converse(&mut d, &mut cmds, &peer, (&node, &caller), &mut nr).await;
        d.on_frame(0, frame(&node, &caller, Control::I { ns: 1, nr, poll: false }, b"B\r")).await;
        pump(&mut d, &mut cmds).await;
        let got = heard(&peer).await;
        assert!(text(&got).0.contains("73!"));
        nr = (nr + text(&got).1) % 8;
        // The frame that acknowledges the last text also carries NET/ROM.
        d.on_frame(0, nr_ack(&node, &caller, 2, nr)).await;
        assert!(d.netrom_links.contains(&(node, caller)));
        d.close_drained().await;
        let after = heard(&peer).await;
        assert!(!after.iter().any(is(Unnumbered::Disc)), "disconnected a newly shared link");
    }
}
