//! Telnet (RFC 854) as a mailbox [`Terminal`].
//!
//! Only what a line-oriented BBS needs:
//! - Option negotiation is answered so clients settle. Nothing is offered at
//!   the start, so clients stay in line mode: they edit and echo the line
//!   themselves and send it whole. That's what a forwarding partner gets
//!   throughout. Echo (RFC 857) is offered while a password is typed, so the
//!   client stops echoing it locally.
//! - Once a person has logged in ([`Terminal::interactive`]), character mode:
//!   echo and suppress-go-ahead (RFC 858) are offered together, which puts
//!   clients into character-at-a-time mode with the server echoing. The
//!   server echoes only once the client agrees to echo (`DO ECHO`), so a
//!   client that ignores negotiation, such as a script, sees nothing change.
//!   Backspace and DEL erase on screen, Ctrl-U erases the line. (Offering
//!   suppress-go-ahead alone puts Linux `telnet` into character mode with
//!   local echo, where Enter shows as `^M`, so before that it's refused even
//!   when the client asks.) A gateway (`bridge`) hands back to line mode first.
//!   Everything else is refused. Subnegotiations are skipped.
//! - Lines end at CR LF, CR NUL, or a bare LF. Backspace and DEL edit the line.
//! - 0xFF in output is doubled (IAC IAC). Output lines end in CR LF.
//! - For a partner that forwards B1 over telnet as FBB does
//!   ([`Terminal::allow_binary`]), binary data goes with every 0xFF doubled
//!   and nothing else changed: no CR NUL, no line-end translation, and no
//!   BINARY option negotiated (RFC 856). That's what LinFBB 7.0.15's telnet
//!   port sends and expects. JNOS's telnet carries B1 unescaped, so the two
//!   can't run B1 to each other there; with JNOS, telnet stays text.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use ferrite_mailbox::Terminal;
use ferrite_mailbox::gateway::{self, IDLE, LAST_WORDS};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream, ReadBuf,
};

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;
/// Erase Character and Erase Line (RFC 854): what a line-mode client such as
/// Linux `telnet` (its `localchars`) sends for the erase and kill keys.
const EC: u8 = 247;
const EL: u8 = 248;
const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
/// Ctrl-U: erase the line, in character mode.
const KILL: u8 = 0x15;
/// Negotiate About Window Size (RFC 1073): the client reports its screen.
const OPT_NAWS: u8 = 31;

pub use ferrite_mailbox::terminal::MAX_LINE;

pub mod raw;
pub use raw::RawTerminal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Data,
    Iac,
    Option(u8),
    Sub,
    SubIac,
}

#[derive(Debug)]
pub struct TelnetTerminal<S> {
    stream: BufStream<S>,
    peer: String,
    state: State,
    after_cr: bool,
    /// The line being received.
    line: Vec<u8>,
    /// The line went past [`MAX_LINE`]; the rest of it is being dropped.
    overflow: bool,
    /// Options we have agreed to perform.
    will_echo: bool,
    will_sga: bool,
    /// Character mode was asked for ([`Terminal::interactive`]).
    char_mode: bool,
    /// The client agreed that we echo (DO ECHO).
    echo_agreed: bool,
    /// We sent WONT ECHO and its answer (DONT ECHO) hasn't come: when it
    /// does, it's that answer, not a refusal of a WILL ECHO sent since.
    wont_echo_unanswered: bool,
    /// In character mode, input isn't echoed (a password).
    hide_input: bool,
    /// Echo not yet sent; kept until it is, so a dropped read loses none.
    echo_out: Vec<u8>,
    /// A whole line has been read, but its echo not yet sent.
    line_ready: bool,
    /// We asked the client for its window size (DO NAWS).
    naws_asked: bool,
    /// The client's screen, `(columns, rows)`, from NAWS.
    size: Option<(u16, u16)>,
    /// The subnegotiation being received.
    sub: Vec<u8>,
    /// What was last written raw ended in CR (see
    /// [`ferrite_mailbox::terminal::crlf`]).
    raw_after_cr: bool,
    /// Binary data may pass, FBB's way ([`Terminal::allow_binary`]).
    binary: bool,
    /// Binary data read so far, for a read that hasn't finished.
    bin: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TelnetTerminal<S> {
    pub fn new(stream: S, peer: impl Into<String>) -> Self {
        Self {
            stream: BufStream::new(stream),
            peer: peer.into(),
            state: State::Data,
            after_cr: false,
            line: Vec::new(),
            overflow: false,
            will_echo: false,
            will_sga: false,
            char_mode: false,
            echo_agreed: false,
            wont_echo_unanswered: false,
            hide_input: false,
            echo_out: Vec::new(),
            line_ready: false,
            naws_asked: false,
            size: None,
            sub: Vec::new(),
            raw_after_cr: false,
            binary: false,
            bin: Vec::new(),
        }
    }

    /// For a session we answered: asks the client to report its window size,
    /// so long output can be paged to fit. Clients that don't do NAWS refuse,
    /// and nothing changes.
    pub async fn start(&mut self) -> io::Result<()> {
        self.naws_asked = true;
        self.send(&[IAC, DO, OPT_NAWS]).await
    }

    /// One byte of a subnegotiation (after IAC SB). A NAWS report sets the
    /// window size; anything else is skipped.
    fn sub_byte(&mut self, b: u8) {
        match self.state {
            State::Sub if b == IAC => self.state = State::SubIac,
            State::Sub => {
                if self.sub.len() < 64 {
                    self.sub.push(b);
                }
            }
            State::SubIac if b == SE => {
                self.state = State::Data;
                if let [OPT_NAWS, w1, w0, h1, h0, ..] = self.sub[..] {
                    let (cols, rows) = (u16::from_be_bytes([w1, w0]), u16::from_be_bytes([h1, h0]));
                    self.size = (cols > 0 && rows > 0).then_some((cols, rows));
                }
                self.sub.clear();
            }
            State::SubIac => {
                // IAC IAC is a data byte 255; anything else is malformed and
                // skipped.
                if b == IAC && self.sub.len() < 64 {
                    self.sub.push(IAC);
                }
                self.state = State::Sub;
            }
            _ => {}
        }
    }

    /// Reads until one of `needles` appears (compared without regard to ASCII
    /// case), for prompts that don't end in a newline, such as `login: `.
    /// Returns which needle, or `None` if the connection closed first. Telnet
    /// commands are handled as usual meanwhile.
    pub async fn expect(&mut self, needles: &[&str]) -> io::Result<Option<usize>> {
        let needles: Vec<Vec<u8>> =
            needles.iter().map(|n| n.to_ascii_lowercase().into_bytes()).collect();
        let mut seen: Vec<u8> = Vec::new();
        loop {
            let buf = self.stream.fill_buf().await?;
            let Some(&b) = buf.first() else { return Ok(None) };
            self.stream.consume(1);
            match self.state {
                State::Data if b == IAC => self.state = State::Iac,
                State::Data => {
                    seen.push(b.to_ascii_lowercase());
                    if seen.len() > 1024 {
                        seen.drain(..512);
                    }
                    if let Some(i) = needles.iter().position(|n| seen.ends_with(n)) {
                        return Ok(Some(i));
                    }
                }
                State::Iac => {
                    self.state = match b {
                        WILL | WONT | DO | DONT => State::Option(b),
                        SB => {
                            self.sub.clear();
                            State::Sub
                        }
                        _ => State::Data,
                    }
                }
                State::Option(verb) => {
                    self.state = State::Data;
                    self.negotiate(verb, b).await?;
                }
                State::Sub | State::SubIac => self.sub_byte(b),
            }
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes).await?;
        self.stream.flush().await
    }

    /// Answers a negotiation request, only when it changes something, so two
    /// ends can't loop.
    async fn negotiate(&mut self, verb: u8, opt: u8) -> io::Result<()> {
        match (verb, opt) {
            // Suppress-go-ahead is refused like everything else unless we
            // offered it with echo: alone, it puts Linux `telnet` into
            // character mode with local echo.
            (DO, OPT_ECHO) if self.will_echo => {
                self.echo_agreed = true;
                Ok(())
            }
            (DO, OPT_SGA) if self.will_sga => Ok(()),
            (DO, o) => self.send(&[IAC, WONT, o]).await,
            (DONT, OPT_ECHO) if std::mem::take(&mut self.wont_echo_unanswered) => Ok(()),
            (DONT, OPT_ECHO) if self.will_echo => {
                // The client echoes for itself: so we don't.
                self.will_echo = false;
                self.echo_agreed = false;
                self.send(&[IAC, WONT, OPT_ECHO]).await
            }
            (DONT, OPT_SGA) if self.will_sga => {
                self.will_sga = false;
                self.send(&[IAC, WONT, OPT_SGA]).await
            }
            (DONT, _) => Ok(()),
            // The client will report its window size: welcome, and if we
            // didn't ask, say yes.
            (WILL, OPT_NAWS) if self.naws_asked => Ok(()),
            (WILL, OPT_NAWS) => {
                self.naws_asked = true;
                self.send(&[IAC, DO, OPT_NAWS]).await
            }
            // The client offers to do something else: refuse it.
            (WILL, o) => self.send(&[IAC, DONT, o]).await,
            (WONT, _) => Ok(()),
            _ => Ok(()),
        }
    }
}

fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// Doubles IAC bytes, and turns `\n` into CR LF when `text` is set.
fn escape(bytes: &[u8], text: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 8);
    for &b in bytes {
        match b {
            IAC => out.extend_from_slice(&[IAC, IAC]),
            b'\n' if text => out.extend_from_slice(b"\r\n"),
            _ => out.push(b),
        }
    }
    out
}

impl<S> TelnetTerminal<S> {
    /// Adds a byte to the line, or drops it once the line is full.
    fn push(&mut self, b: u8) {
        if self.line.len() < MAX_LINE {
            self.line.push(b);
            if b >= 0x20 || b == b'\t' {
                self.echo(&[b]);
            }
        } else {
            self.overflow = true;
        }
    }

    /// Whether we echo what's typed: character mode, agreed, not a password.
    fn echoing(&self) -> bool {
        self.char_mode && self.echo_agreed && !self.hide_input
    }

    /// Queues echo, to go out before the next read.
    fn echo(&mut self, bytes: &[u8]) {
        if self.echoing() {
            self.echo_out.extend_from_slice(&escape(bytes, false));
        }
    }

    /// Erases the last character of the line, and on screen.
    fn erase(&mut self) {
        if self.overflow || self.line.is_empty() {
            return;
        }
        ferrite_mailbox::terminal::erase_char(&mut self.line);
        self.echo(b"\x08 \x08");
    }

    /// Erases the whole line, and on screen.
    fn kill(&mut self) {
        while !self.line.is_empty() && !self.overflow {
            self.erase();
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Terminal for TelnetTerminal<S> {
    async fn read_line(&mut self) -> io::Result<Option<String>> {
        Ok(self.read_line_bytes().await?.map(|l| decode(&l)))
    }

    async fn read_line_bytes(&mut self) -> io::Result<Option<Vec<u8>>> {
        // One byte at a time, consumed before anything is awaited, and the
        // line so far kept in `self`: dropping this future loses nothing.
        // Echo goes out before the next byte is read, and a finished line
        // waits in `self` until its echo has.
        loop {
            if !self.echo_out.is_empty() {
                self.stream.write_all(&self.echo_out).await?;
                self.stream.flush().await?;
                self.echo_out.clear();
            }
            if std::mem::take(&mut self.line_ready) {
                if std::mem::take(&mut self.overflow) {
                    tracing::warn!(
                        event = "telnet.line_cut_short", peer = %self.peer, max_bytes = MAX_LINE,
                        "telnet: line cut short",
                    );
                }
                return Ok(Some(std::mem::take(&mut self.line)));
            }
            let buf = self.stream.fill_buf().await?;
            let Some(&b) = buf.first() else {
                // Connection closed. A partial last line still counts.
                self.overflow = false;
                let line = std::mem::take(&mut self.line);
                return Ok((!line.is_empty()).then_some(line));
            };
            self.stream.consume(1);
            let mut done = false;
            match self.state {
                State::Data => match b {
                    IAC => self.state = State::Iac,
                    b'\r' => {
                        self.after_cr = true;
                        done = true;
                    }
                    b'\n' | 0 if self.after_cr => self.after_cr = false,
                    b'\n' => done = true,
                    8 | 127 => {
                        self.after_cr = false;
                        self.erase();
                    }
                    KILL if self.char_mode => {
                        self.after_cr = false;
                        self.kill();
                    }
                    _ => {
                        self.after_cr = false;
                        self.push(b);
                    }
                },
                State::Iac => {
                    self.state = State::Data;
                    match b {
                        IAC => self.push(IAC),
                        WILL | WONT | DO | DONT => self.state = State::Option(b),
                        SB => {
                            self.sub.clear();
                            self.state = State::Sub;
                        }
                        EC => self.erase(),
                        EL => self.kill(),
                        _ => {} // NOP, AYT, and the rest: ignored
                    }
                }
                State::Option(verb) => {
                    self.state = State::Data;
                    self.negotiate(verb, b).await?;
                }
                State::Sub | State::SubIac => self.sub_byte(b),
            }
            if done {
                self.echo(b"\r\n");
                self.line_ready = true;
            }
        }
    }

    async fn write_text(&mut self, text: &str) -> io::Result<()> {
        let bytes = escape(text.as_bytes(), true);
        self.send(&bytes).await
    }

    async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        // A new line on a telnet client is CR LF (RFC 854): a bare LF from a
        // gateway's far end, or a stored message, gets its CR.
        let bytes = escape(&ferrite_mailbox::terminal::crlf(bytes, &mut self.raw_after_cr), false);
        self.send(&bytes).await
    }

    async fn set_echo(&mut self, echo: bool) -> io::Result<()> {
        // In character mode we already echo: we just stop for a while.
        if self.char_mode {
            self.hide_input = !echo;
            return Ok(());
        }
        // "Server echoes" (WILL ECHO) makes the client stop echoing locally. The
        // server then doesn't echo either, so the password stays hidden.
        match (echo, self.will_echo) {
            (false, false) => {
                self.will_echo = true;
                self.send(&[IAC, WILL, OPT_ECHO]).await
            }
            (true, true) => {
                self.will_echo = false;
                self.echo_agreed = false;
                self.wont_echo_unanswered = true;
                self.send(&[IAC, WONT, OPT_ECHO]).await
            }
            _ => Ok(()),
        }
    }

    async fn interactive(&mut self) -> io::Result<()> {
        if self.char_mode {
            return Ok(());
        }
        self.char_mode = true;
        self.hide_input = false;
        let mut offer = Vec::new();
        if !self.will_echo {
            self.will_echo = true;
            offer.extend_from_slice(&[IAC, WILL, OPT_ECHO]);
        }
        self.will_sga = true;
        offer.extend_from_slice(&[IAC, WILL, OPT_SGA]);
        self.send(&offer).await
    }

    fn size(&self) -> Option<(u16, u16)> {
        self.size
    }

    fn allow_binary(&mut self) -> bool {
        self.binary = true;
        true
    }

    fn binary(&self) -> bool {
        self.binary
    }

    async fn read_bytes(&mut self, n: usize) -> io::Result<Option<Vec<u8>>> {
        if !self.binary {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "not a binary connection"));
        }
        // As in read_line_bytes: a byte at a time, consumed before anything
        // is awaited, and the data so far kept in `self`, so a dropped read
        // loses nothing.
        while self.bin.len() < n {
            let buf = self.stream.fill_buf().await?;
            let Some(&b) = buf.first() else { return Ok(None) };
            self.stream.consume(1);
            // The LF (or NUL) after the CR that ended the last line isn't
            // data: B1 starts with SOH.
            if std::mem::take(&mut self.after_cr)
                && self.state == State::Data
                && matches!(b, b'\n' | 0)
            {
                continue;
            }
            match self.state {
                State::Data if b == IAC => self.state = State::Iac,
                State::Data => self.bin.push(b),
                State::Iac => {
                    self.state = State::Data;
                    match b {
                        IAC => self.bin.push(IAC),
                        WILL | WONT | DO | DONT => self.state = State::Option(b),
                        SB => {
                            self.sub.clear();
                            self.state = State::Sub;
                        }
                        _ => {}
                    }
                }
                State::Option(verb) => {
                    self.state = State::Data;
                    self.negotiate(verb, b).await?;
                }
                State::Sub | State::SubIac => self.sub_byte(b),
            }
        }
        Ok(Some(self.bin.drain(..n).collect()))
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if !self.binary {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "not a binary connection"));
        }
        self.send(&escape(bytes, false)).await
    }

    async fn bridge(&mut self, mut remote: tokio::net::TcpStream) -> io::Result<()> {
        // Back to line mode, so the far end negotiates with the client as if
        // it had called it directly.
        if self.char_mode {
            self.char_mode = false;
            let mut back = std::mem::take(&mut self.echo_out);
            if std::mem::take(&mut self.will_echo) {
                self.wont_echo_unanswered = true;
                back.extend_from_slice(&[IAC, WONT, OPT_ECHO]);
            }
            if std::mem::take(&mut self.will_sga) {
                back.extend_from_slice(&[IAC, WONT, OPT_SGA]);
            }
            self.echo_agreed = false;
            self.send(&back).await?;
        }
        // Telnet to telnet: bytes pass through untouched, including anything
        // already buffered, until either side closes, or nothing has passed
        // either way for the gateway's idle limit. The far end closing
        // leaves the user's side open: the mailbox prompts there next.
        let base = tokio::time::Instant::now();
        let last = AtomicU64::new(0);
        let mut remote = Watched { inner: &mut remote, base, last: &last };
        let (mut user_in, mut user_out) = tokio::io::split(&mut self.stream);
        let (mut far_in, mut far_out) = tokio::io::split(&mut remote);
        // The far end's output, shown as it comes. At the idle limit, a
        // write the user isn't taking is the user gone (an error, so the
        // mailbox writes nothing more to them); silence both ways is just
        // the gateway ending.
        let mut displaying = false;
        let display = async {
            let mut buf = vec![0; 8192];
            loop {
                let n = far_in.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                displaying = true;
                user_out.write_all(&buf[..n]).await?;
                user_out.flush().await?;
                displaying = false;
            }
        };
        let ended = tokio::select! {
            copied = display => copied,
            sent = pass_on(&mut user_in, &mut far_out) => sent,
            () = idle(base, &last) => {
                if displaying {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the user isn't taking output",
                    ));
                }
                Ok(())
            }
        };
        match ended {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                ) =>
            {
                Ok(())
            }
            other => other,
        }
    }

    fn peer(&self) -> String {
        self.peer.clone()
    }
}

/// A gateway's far end, noting when anything last passed to or from it
/// (milliseconds after `base`).
struct Watched<'a, S> {
    inner: S,
    base: tokio::time::Instant,
    last: &'a AtomicU64,
}

impl<S> Watched<'_, S> {
    fn touch(&self) {
        let ms = u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last.store(ms, Ordering::Relaxed);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<'_, S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(polled, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.touch();
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<'_, S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, data);
        if matches!(polled, Poll::Ready(Ok(n)) if n > 0) {
            self.touch();
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The user's bytes to a gateway's far end until the user closes
/// ([`UserGone`](ferrite_mailbox::gateway::UserGone)). They're
/// queued, up to the relay limit, while the far end isn't taking them, and
/// the user is still read meanwhile, so a hang-up is seen; past the limit,
/// an [`Overflow`](ferrite_mailbox::gateway::Overflow).
async fn pass_on<R, W>(user: &mut R, far: &mut W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut out = Vec::new();
    let mut buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            // Cancel-safe: nothing is read unless it completes.
            n = user.read(&mut buf) => match n? {
                0 => {
                    // What's left goes if it can soon.
                    let _ = tokio::time::timeout(LAST_WORDS, far.write_all(&out)).await;
                    let _ = tokio::time::timeout(LAST_WORDS, far.flush()).await;
                    return Err(gateway::user_gone());
                }
                n => gateway::queue(&mut out, &buf[..n])?,
            },
            // Cancel-safe: nothing is written unless it completes.
            n = far.write(&out), if !out.is_empty() => match n? {
                0 => return Ok(()),
                n => {
                    out.drain(..n);
                }
            },
        }
    }
}

/// Returns once nothing has passed (`last`, after `base`) for the
/// gateway idle limit.
async fn idle(base: tokio::time::Instant, last: &AtomicU64) {
    loop {
        let at = base + Duration::from_millis(last.load(Ordering::Relaxed)) + IDLE;
        if tokio::time::Instant::now() >= at {
            return;
        }
        tokio::time::sleep_until(at).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, duplex};

    /// A telnet gateway whose user has stopped taking its output (M06): at
    /// the idle limit the bridge ends as an error, so the mailbox doesn't
    /// wait for ever on its "Back at" prompt to the same user.
    #[tokio::test(start_paused = true)]
    async fn a_user_taking_no_gateway_output_is_let_go_at_the_idle_limit() {
        let ls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = tokio::net::TcpStream::connect(ls.local_addr().unwrap()).await.unwrap();
        let (mut far, _) = ls.accept().await.unwrap();
        far.write_all(&[b'x'; 32768]).await.unwrap();
        remote.readable().await.unwrap();
        let (_not_reading, server) = duplex(8);
        let mut t = TelnetTerminal::new(server, "test");
        tokio::time::timeout(IDLE + LAST_WORDS * 2, async {
            if t.bridge(remote).await.is_ok() {
                let _ = t.write_text("\nBack at Q1ABC.\n").await;
            }
        })
        .await
        .expect("after the gateway idle timer the BBS prompt still blocks");
    }

    /// A telnet gateway's far end says goodbye and closes (M06): the bridge
    /// ends then, with the goodbye shown, and the user's side still open for
    /// the mailbox's next words.
    #[tokio::test(start_paused = true)]
    async fn the_far_end_closing_hands_the_user_back_to_the_mailbox() {
        let ls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = tokio::net::TcpStream::connect(ls.local_addr().unwrap()).await.unwrap();
        let (mut far, _) = ls.accept().await.unwrap();
        let (mut client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        far.write_all(b"73\r\n").await.unwrap();
        drop(far);
        // Allow the current implementation to reach the idle timeout too,
        // so failure to preserve the BBS write half is observable.
        let started = tokio::time::Instant::now();
        tokio::time::timeout(IDLE * 2, t.bridge(remote)).await.unwrap().unwrap();
        let reply = t.write_text("Back at Q1ABC.\n").await;
        assert!(
            reply.is_ok() && started.elapsed() < Duration::from_secs(10),
            "return took {:?}, mailbox write {reply:?}",
            started.elapsed()
        );
        let expected = b"73\r\nBack at Q1ABC.\r\n";
        let mut got = vec![0; expected.len()];
        tokio::time::timeout(Duration::from_secs(1), client.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, expected);
    }

    /// More typed through a telnet gateway than its far end will take, past
    /// the relay limit (M06): an overflow, which ends the session.
    #[tokio::test(start_paused = true)]
    async fn typing_past_the_relay_limit_overflows() {
        let (mut typing, mut user) = duplex(64 * 1024);
        let (mut far, _deaf) = duplex(64);
        let limit = gateway::RELAY_QUEUE_LIMIT;
        let paste = tokio::spawn(async move {
            let _ = typing.write_all(&vec![b'x'; limit + 128 * 1024]).await;
            typing
        });
        let e = tokio::time::timeout(Duration::from_secs(10), pass_on(&mut user, &mut far))
            .await
            .expect("ended at once")
            .expect_err("an overflow");
        assert!(gateway::overflowed(&e).is_some_and(|q| q <= limit), "{e}");
        drop(user);
        let _ = paste.await;
    }

    /// The user hangs up on a silent far end (M06): the bridge ends then,
    /// not at the idle limit.
    #[tokio::test(start_paused = true)]
    async fn a_hang_up_ends_a_bridge_to_a_silent_far_end() {
        let ls = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = tokio::net::TcpStream::connect(ls.local_addr().unwrap()).await.unwrap();
        let (_far, _) = ls.accept().await.unwrap();
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        drop(client);
        let e = tokio::time::timeout(Duration::from_secs(10), t.bridge(remote))
            .await
            .expect("a caller hang-up must not wait for the idle timer")
            .unwrap_err();
        assert!(gateway::left(&e), "{e}");
    }

    /// A telnet gateway whose far end goes quiet (M06): the bridge ends once
    /// nothing has passed either way for the idle limit, counted from the
    /// last thing that did, rather than holding the session for ever.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_gateway_ends_at_the_idle_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut far, _) = listener.accept().await.unwrap();
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let started = tokio::time::Instant::now();
        let late = IDLE - Duration::from_secs(60);
        let far_end = tokio::spawn(async move {
            tokio::time::sleep(late).await;
            far.write_all(b"x").await.unwrap();
            far
        });
        tokio::time::timeout(IDLE * 3, t.bridge(remote))
            .await
            .expect("ended at the idle limit")
            .unwrap();
        let took = started.elapsed();
        assert!(took >= late + IDLE, "counted from the last byte: {took:?}");
        assert!(took < late + IDLE + Duration::from_secs(5), "{took:?}");
        let _far = far_end.await.unwrap();
        drop(t);
        let (mut cr, _cw) = tokio::io::split(client);
        let mut got = Vec::new();
        cr.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"x");
    }

    async fn lines_from(input: &[u8]) -> (Vec<String>, Vec<u8>) {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let (mut cr, mut cw) = tokio::io::split(client);
        cw.write_all(input).await.unwrap();
        cw.shutdown().await.unwrap();
        let mut lines = Vec::new();
        while let Some(l) = t.read_line().await.unwrap() {
            lines.push(l);
        }
        drop(t);
        let mut replies = Vec::new();
        cr.read_to_end(&mut replies).await.unwrap();
        (lines, replies)
    }

    /// Raw text (a gateway's far end, a stored message) with LF-only lines
    /// reaches the client as CR LF lines, so each starts at the left; CR LF
    /// stays as it is, and 0xFF is still doubled.
    #[tokio::test]
    async fn raw_text_gets_cr_lf_line_endings() {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        t.write_raw(b"one\ntwo\r\nthree\xff\n").await.unwrap();
        t.write_raw(b"four\r").await.unwrap();
        t.write_raw(b"\nfive\n").await.unwrap();
        drop(t);
        let (mut cr, _cw) = tokio::io::split(client);
        let mut got = Vec::new();
        cr.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"one\r\ntwo\r\nthree\xff\xff\r\nfour\r\nfive\r\n");
    }

    #[tokio::test]
    async fn a_dropped_read_keeps_the_partial_line() {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let (_cr, mut cw) = tokio::io::split(client);
        cw.write_all(b"hel").await.unwrap();
        let r = tokio::time::timeout(std::time::Duration::from_millis(50), t.read_line()).await;
        assert!(r.is_err(), "no full line yet");
        cw.write_all(b"lo\r\n").await.unwrap();
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn line_endings_and_editing() {
        let (lines, _) = lines_from(b"one\r\ntwo\r\x00three\nfoo\x08\x08x\r\nlast").await;
        assert_eq!(lines, vec!["one", "two", "three", "fx", "last"]);
    }

    #[tokio::test]
    async fn negotiation_is_stripped_and_answered() {
        // DO TTYPE (24), WILL NAWS (31), a subnegotiation, IAC IAC data, DO SGA.
        let input = [
            &[IAC, DO, 24][..],
            &[IAC, WILL, 31],
            b"he",
            &[IAC, SB, 24, 0, b'x', IAC, SE],
            b"llo",
            &[IAC, IAC],
            b"\r\n",
            &[IAC, DO, OPT_SGA],
        ]
        .concat();
        let (lines, replies) = lines_from(&input).await;
        assert_eq!(lines, vec!["hello\u{ff}"]);
        // Refused TTYPE and SGA; NAWS accepted.
        assert_eq!(replies, [IAC, WONT, 24, IAC, DO, OPT_NAWS, IAC, WONT, OPT_SGA]);
    }

    #[tokio::test]
    async fn naws_reports_the_window_size() {
        // 80 x 255: the 255 is doubled inside the subnegotiation.
        let input = [
            &[IAC, WILL, OPT_NAWS][..],
            &[IAC, SB, OPT_NAWS, 0, 80, 0, IAC, IAC, IAC, SE],
            b"hi\r\n",
            &[IAC, SB, OPT_NAWS, 0, 120, 0, 40, IAC, SE],
            b"again\r\n",
        ]
        .concat();
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let (mut cr, mut cw) = tokio::io::split(client);
        cw.write_all(&input).await.unwrap();
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("hi"));
        assert_eq!(t.size(), Some((80, 255)));
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("again"));
        assert_eq!(t.size(), Some((120, 40)), "a resize");
        let mut reply = [0u8; 3];
        tokio::io::AsyncReadExt::read_exact(&mut cr, &mut reply).await.unwrap();
        assert_eq!(reply, [IAC, DO, OPT_NAWS]);
    }

    /// Binary FBB's way, as LinFBB 7.0.15 sent B1 to a test receiver: after
    /// the `F>` line's CR LF, data with each 0xFF doubled and bare CRs left
    /// alone. Telnet text isn't binary until allowed.
    #[tokio::test]
    async fn binary_only_doubles_iac() {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        assert!(!t.binary());
        assert!(t.read_bytes(1).await.is_err(), "not binary yet");
        assert!(t.allow_binary() && t.binary());
        let (mut cr, mut cw) = tokio::io::split(client);
        let data = [0x01, 0x05, IAC, 0x0d, 0x00, 0x0d, 0x0a, 0x04, IAC];
        let mut wire = b"F> 3E\r\n".to_vec();
        wire.extend_from_slice(&escape(&data, false));
        // a negotiation in the middle is answered, not data
        wire.splice(11..11, [IAC, DO, 24]);
        wire.extend_from_slice(b"FF\r\n");
        // Split so the LF after "F> 3E" and an IAC pair come in separately.
        cw.write_all(&wire[..6]).await.unwrap();
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("F> 3E"));
        cw.write_all(&wire[6..13]).await.unwrap();
        let r = tokio::time::timeout(std::time::Duration::from_millis(50), t.read_bytes(9)).await;
        assert!(r.is_err(), "not all there yet");
        cw.write_all(&wire[13..]).await.unwrap();
        assert_eq!(t.read_bytes(9).await.unwrap().unwrap(), data, "a dropped read lost nothing");
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("FF"));

        t.write_bytes(&data).await.unwrap();
        t.write_text("FQ\n").await.unwrap();
        drop(t);
        let mut out = Vec::new();
        cr.read_to_end(&mut out).await.unwrap();
        let sent = [
            &[IAC, WONT, 24][..],
            &[0x01, 0x05, IAC, IAC, 0x0d, 0x00, 0x0d, 0x0a, 0x04, IAC, IAC],
            b"FQ\r\n",
        ]
        .concat();
        assert_eq!(out, sent);
    }

    #[tokio::test]
    async fn output_escaping_and_echo_control() {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        t.write_text("a\nb").await.unwrap();
        t.write_raw(&[b'x', IAC, b'\r', b'\n']).await.unwrap();
        t.set_echo(false).await.unwrap();
        t.set_echo(false).await.unwrap(); // no duplicate negotiation
        t.set_echo(true).await.unwrap();
        drop(t);
        let mut out = Vec::new();
        let (mut cr, _cw) = tokio::io::split(client);
        cr.read_to_end(&mut out).await.unwrap();
        let expected = [
            &b"a\r\nb"[..],
            &[b'x', IAC, IAC, b'\r', b'\n'],
            &[IAC, WILL, OPT_ECHO],
            &[IAC, WONT, OPT_ECHO],
        ]
        .concat();
        assert_eq!(out, expected);
    }

    #[tokio::test]
    async fn backspace_removes_a_character() {
        let (lines, _) = lines_from("café\x08e\r\n".as_bytes()).await;
        assert_eq!(lines, vec!["cafe"], "UTF-8: the whole character");
        let (lines, _) = lines_from(b"10\xb0\x08C\r\n").await;
        assert_eq!(lines, vec!["10C"], "Latin-1: one byte");
        let (lines, _) = lines_from(b"abd\x7fc\r\n").await;
        assert_eq!(lines, vec!["abc"], "DEL, as most keyboards send");
    }

    /// The Telnet erase commands, as a line-mode client sends its erase and
    /// kill keys: IAC EC removes a character (a whole UTF-8 one), IAC EL the
    /// line so far.
    #[tokio::test]
    async fn telnet_erase_commands() {
        let (lines, _) = lines_from(&[b"abd".as_slice(), &[IAC, EC], b"c\r\n"].concat()).await;
        assert_eq!(lines, vec!["abc"]);
        let (lines, _) = lines_from(&["café".as_bytes(), &[IAC, EC], b"e\r\n"].concat()).await;
        assert_eq!(lines, vec!["cafe"]);
        let (lines, _) =
            lines_from(&[b"wrong".as_slice(), &[IAC, EL], b"right\r\n"].concat()).await;
        assert_eq!(lines, vec!["right"]);
    }

    /// Character mode: `before` runs on the terminal first, then `input` is
    /// read as lines. Returns the lines and everything sent to the client.
    async fn char_mode<F>(before: F, input: &[u8]) -> (Vec<String>, Vec<u8>)
    where
        F: AsyncFnOnce(&mut TelnetTerminal<tokio::io::DuplexStream>),
    {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let (mut cr, mut cw) = tokio::io::split(client);
        before(&mut t).await;
        cw.write_all(input).await.unwrap();
        cw.shutdown().await.unwrap();
        let mut lines = Vec::new();
        while let Some(l) = t.read_line().await.unwrap() {
            lines.push(l);
        }
        drop(t);
        let mut out = Vec::new();
        cr.read_to_end(&mut out).await.unwrap();
        (lines, out)
    }

    const OFFER: [u8; 6] = [IAC, WILL, OPT_ECHO, IAC, WILL, OPT_SGA];
    const AGREE: [u8; 6] = [IAC, DO, OPT_ECHO, IAC, DO, OPT_SGA];

    /// After login, echo and suppress-go-ahead are offered; once the client
    /// agrees, what's typed is echoed, and backspace and Ctrl-U erase on
    /// screen too.
    #[tokio::test]
    async fn character_mode_echoes_and_edits() {
        let input = [&AGREE[..], b"ab\x7fc\r\n", b"x\x15yz\r\n"].concat();
        let (lines, out) = char_mode(async |t| t.interactive().await.unwrap(), &input).await;
        assert_eq!(lines, ["ac", "yz"]);
        let echo = [&OFFER[..], b"ab\x08 \x08c\r\n", b"x\x08 \x08yz\r\n"].concat();
        assert_eq!(out, echo);
    }

    /// A client that never answers (a script, netcat) gets no echo, and one
    /// that refuses echoes for itself.
    #[tokio::test]
    async fn character_mode_only_with_the_clients_agreement() {
        let (lines, out) = char_mode(async |t| t.interactive().await.unwrap(), b"ab\r\n").await;
        assert_eq!((lines, out), (vec!["ab".to_string()], OFFER.to_vec()));
        let input = [&[IAC, DONT, OPT_ECHO, IAC, DONT, OPT_SGA][..], b"ab\r\n"].concat();
        let (lines, out) = char_mode(async |t| t.interactive().await.unwrap(), &input).await;
        assert_eq!(lines, ["ab"]);
        assert_eq!(out, [&OFFER[..], &[IAC, WONT, OPT_ECHO, IAC, WONT, OPT_SGA]].concat());
    }

    /// A password asked for in character mode isn't echoed; the next line is.
    #[tokio::test]
    async fn character_mode_hides_a_password() {
        let (client, server) = duplex(4096);
        let mut t = TelnetTerminal::new(server, "test");
        let (mut cr, mut cw) = tokio::io::split(client);
        t.interactive().await.unwrap();
        cw.write_all(&AGREE).await.unwrap();
        t.set_echo(false).await.unwrap();
        cw.write_all(b"secret\r\n").await.unwrap();
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("secret"));
        t.set_echo(true).await.unwrap();
        cw.write_all(b"ok\r\n").await.unwrap();
        assert_eq!(t.read_line().await.unwrap().as_deref(), Some("ok"));
        drop(t);
        let mut out = Vec::new();
        cr.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, [&OFFER[..], b"ok\r\n"].concat());
    }

    /// Straight after the password: WONT ECHO, then the character-mode
    /// offer, before the client's answer to the first arrives. That late
    /// DONT ECHO answers the WONT; it doesn't refuse the new offer.
    #[tokio::test]
    async fn a_late_answer_doesnt_undo_character_mode() {
        let input = [&[IAC, DO, OPT_ECHO, IAC, DONT, OPT_ECHO][..], &AGREE, b"hi\r\n"].concat();
        let (lines, out) = char_mode(
            async |t| {
                t.set_echo(false).await.unwrap();
                t.set_echo(true).await.unwrap();
                t.interactive().await.unwrap();
            },
            &input,
        )
        .await;
        assert_eq!(lines, ["hi"]);
        let sent = [&[IAC, WILL, OPT_ECHO, IAC, WONT, OPT_ECHO][..], &OFFER, b"hi\r\n"].concat();
        assert_eq!(out, sent);
    }

    /// A line exactly the limit long is one line; a longer one is cut short
    /// and its rest dropped, not made into another line. Line endings split
    /// across reads change nothing.
    #[tokio::test]
    async fn long_lines() {
        for (len, crlf_split) in [
            (MAX_LINE - 1, false),
            (MAX_LINE, false),
            (MAX_LINE, true),
            (MAX_LINE + 1, true),
            (MAX_LINE * 3, false),
        ] {
            let (mut client, server) = duplex(64);
            let mut t = TelnetTerminal::new(server, "test");
            let writer = tokio::spawn(async move {
                client.write_all(&vec![b'x'; len]).await.unwrap();
                client.write_all(b"\r").await.unwrap();
                if crlf_split {
                    client.flush().await.unwrap();
                    tokio::task::yield_now().await;
                }
                client.write_all(b"\nnext\r\n").await.unwrap();
                client
            });
            let first = t.read_line().await.unwrap().unwrap();
            assert_eq!(first.len(), len.min(MAX_LINE), "len {len}");
            assert_eq!(t.read_line().await.unwrap().as_deref(), Some("next"), "len {len}");
            drop(writer.await.unwrap());
        }
    }
}
