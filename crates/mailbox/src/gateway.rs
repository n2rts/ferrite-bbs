//! A gateway's stream relay for line terminals: AX.25 and NET/ROM, SSH,
//! plain TCP. (Telnet relays bytes as they are, telnet to telnet.)
//!
//! Each line the user types goes to the far end with CR LF; what the far
//! end sends comes back through [`Terminal::write_raw`], so it gets this
//! terminal's line endings (CR over the air). The far end is usually a
//! telnet server: its option requests are refused and its commands taken
//! out of the text (RFC 854), so the user never sees them.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Terminal;

/// A relay with nothing either way for this long ends, so an abandoned one
/// doesn't hold its session for ever (the same as the mailbox's own idle
/// limit).
pub const IDLE: Duration = Duration::from_secs(30 * 60);

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

/// The most a relay (`C`, a gateway) holds for a far end that's taking it
/// slower than it comes, in bytes: what the user has typed, and for a
/// telnet far end the answers to its option requests. A paste under this
/// drains at the link's pace; past it, the session ends ([`Overflow`]), so
/// a hang-up is always seen and memory stays bounded.
pub const RELAY_QUEUE_LIMIT: usize = 256 * 1024;

/// How long what's left for the far end may take to go once the user has.
pub const LAST_WORDS: Duration = Duration::from_secs(5);

/// A relay's queue for its far end would have gone past
/// [`RELAY_QUEUE_LIMIT`]: the session ends, and what was queued, with
/// whatever the user typed after it, is dropped (never read as commands).
#[derive(Debug)]
pub struct Overflow {
    /// What was queued, in bytes.
    pub queued: usize,
}

impl std::fmt::Display for Overflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes queued for a far end that isn't taking them", self.queued)
    }
}

impl std::error::Error for Overflow {}

/// Adds `more` to the queue `out` for the far end, or fails with
/// [`Overflow`] if that would pass [`RELAY_QUEUE_LIMIT`].
pub fn queue(out: &mut Vec<u8>, more: &[u8]) -> io::Result<()> {
    if out.len() + more.len() > RELAY_QUEUE_LIMIT {
        return Err(io::Error::other(Overflow { queued: out.len() }));
    }
    out.extend_from_slice(more);
    Ok(())
}

/// The user hung up during a relay (`C`, a gateway): the session ends as
/// a disconnect, with nothing more written to them.
#[derive(Debug)]
pub struct UserGone;

impl std::fmt::Display for UserGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the user hung up")
    }
}

impl std::error::Error for UserGone {}

/// A relay's end because the user hung up ([`UserGone`]).
pub fn user_gone() -> io::Error {
    io::Error::other(UserGone)
}

/// Whether `e` is a relay's [`UserGone`].
pub fn left(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<UserGone>())
}

/// The bytes queued, if `e` is an [`Overflow`].
pub fn overflowed(e: &io::Error) -> Option<usize> {
    e.get_ref()?.downcast_ref::<Overflow>().map(|o| o.queued)
}

/// Shows the far end's output, unless the user's connection can't take it
/// for [`IDLE`]: then it's taken for gone (an error, so nothing more is
/// written to it).
pub async fn display<T: Terminal + ?Sized>(t: &mut T, data: &[u8]) -> io::Result<()> {
    tokio::time::timeout(IDLE, t.write_raw(data))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the user isn't taking output"))?
}

/// Joins `t` to `remote` until either side closes, or [`IDLE`] passes;
/// the user closing is [`UserGone`].
///
/// A far end that has stopped taking data holds up only what's for it, up
/// to [`RELAY_QUEUE_LIMIT`]: the user is still heard (a hang-up ends the
/// bridge), and so is the far end, and the idle limit still runs.
pub async fn line_bridge<T, S>(t: &mut T, remote: S) -> io::Result<()>
where
    T: Terminal + ?Sized,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut from, mut to) = tokio::io::split(remote);
    let mut filter = TelnetFilter::default();
    let mut buf = vec![0u8; 2048];
    // For the far end: answers to its option requests, and the user's lines.
    let mut out: Vec<u8> = Vec::new();
    loop {
        tokio::select! {
            n = from.read(&mut buf) => {
                let n = match n {
                    Ok(0) => return Ok(()),
                    Ok(n) => n,
                    Err(e) if gone(&e) => return Ok(()),
                    Err(e) => return Err(e),
                };
                let (text, answers) = filter.feed(&buf[..n]);
                queue(&mut out, &answers)?;
                if !text.is_empty() {
                    display(t, &text).await?;
                }
            }
            // Cancel-safe: nothing is written unless it completes.
            n = to.write(&out), if !out.is_empty() => match n {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    out.drain(..n);
                }
                Err(e) if gone(&e) => return Ok(()),
                Err(e) => return Err(e),
            },
            // Cancel-safe, as Terminal requires: a partial line survives the
            // far end's data arriving first. Always read, so a hang-up is
            // seen however much is queued.
            line = t.read_line_bytes() => {
                let Some(line) = line? else {
                    // The user has gone: what's left goes if it can soon.
                    let _ = tokio::time::timeout(LAST_WORDS, to.write_all(&out)).await;
                    return Err(user_gone());
                };
                // A literal 0xFF in what the user typed is doubled for telnet.
                let mut sent = Vec::with_capacity(line.len() + 2);
                for b in line {
                    sent.push(b);
                    if b == IAC {
                        sent.push(IAC);
                    }
                }
                sent.extend_from_slice(b"\r\n");
                queue(&mut out, &sent)?;
            }
            () = tokio::time::sleep(IDLE) => return Ok(()),
        }
    }
}

/// Whether `e` says the other end of a connection has gone.
pub(crate) fn gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
    )
}

/// Takes telnet commands out of a byte stream, answering each option
/// request with a refusal. Keeps its place across reads, since a command
/// can be split between them.
#[derive(Debug, Default)]
struct TelnetFilter {
    state: State,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Text,
    /// After IAC.
    Command,
    /// After IAC and WILL, WONT, DO, or DONT: the option comes next.
    Option(u8),
    /// Inside IAC SB ... IAC SE.
    Sub,
    /// IAC inside a subnegotiation.
    SubCommand,
}

impl TelnetFilter {
    /// The text in `bytes`, and what to send back.
    fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let (mut text, mut answers) = (Vec::new(), Vec::new());
        for &b in bytes {
            self.state = match (self.state, b) {
                (State::Text, IAC) => State::Command,
                (State::Text, b) => {
                    text.push(b);
                    State::Text
                }
                (State::Command, IAC) => {
                    text.push(IAC);
                    State::Text
                }
                (State::Command, WILL | WONT | DO | DONT) => State::Option(b),
                (State::Command, SB) => State::Sub,
                // Any other command (GA, NOP, ...) means nothing here.
                (State::Command, _) => State::Text,
                (State::Option(verb), option) => {
                    // Refuse what it would start; agree to what it stops.
                    match verb {
                        DO => answers.extend_from_slice(&[IAC, WONT, option]),
                        WILL => answers.extend_from_slice(&[IAC, DONT, option]),
                        _ => {}
                    }
                    State::Text
                }
                (State::Sub, IAC) => State::SubCommand,
                (State::Sub, _) => State::Sub,
                (State::SubCommand, SE) => State::Text,
                (State::SubCommand, _) => State::Sub,
            };
        }
        (text, answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines to type, then a hang-up; what came back is kept.
    struct Typist {
        lines: std::collections::VecDeque<String>,
        shown: Vec<u8>,
    }

    impl Terminal for Typist {
        async fn read_line(&mut self) -> io::Result<Option<String>> {
            Ok(self.lines.pop_front())
        }
        async fn write_text(&mut self, text: &str) -> io::Result<()> {
            self.shown.extend_from_slice(text.as_bytes());
            Ok(())
        }
        async fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.shown.extend_from_slice(bytes);
            Ok(())
        }
        fn peer(&self) -> String {
            "test".into()
        }
    }

    /// `C`'s limit counts lines already handed on toward the radio (M06):
    /// with a far end taking nothing and 32 lines in the channel, exactly the
    /// limit is held, one more byte is an overflow, and the line after it is
    /// never read.
    #[tokio::test(start_paused = true)]
    async fn c_counts_lines_already_handed_toward_the_radio() {
        let (_send, from) = tokio::sync::mpsc::channel(1);
        let (to, _rx) = tokio::sync::mpsc::channel(32);
        let mut link = crate::onward::OnwardLink { from, to };
        let line = "x".repeat(4095);
        let mut t = Typist {
            lines: std::iter::repeat_n(line, RELAY_QUEUE_LIMIT / 4096).collect(),
            shown: vec![],
        };
        // Exactly 256 KiB including CR, followed by one more CR and a
        // sentinel that must be left unread.
        t.lines.extend([String::new(), "L".into()]);
        let result = crate::onward::relay(&mut t, &mut link).await;
        assert_eq!(
            result.as_ref().err().and_then(overflowed),
            Some(RELAY_QUEUE_LIMIT),
            "result {result:?}, {} channel slots used, {} lines left",
            link.to.max_capacity() - link.to.capacity(),
            t.lines.len()
        );
        assert_eq!(t.lines, ["L"]);
    }

    /// A user whose connection takes nothing and says nothing.
    struct BlockedCaller;

    impl Terminal for BlockedCaller {
        async fn read_line(&mut self) -> io::Result<Option<String>> {
            std::future::pending().await
        }
        async fn write_text(&mut self, _: &str) -> io::Result<()> {
            std::future::pending().await
        }
        async fn write_raw(&mut self, _: &[u8]) -> io::Result<()> {
            std::future::pending().await
        }
        fn peer(&self) -> String {
            "test".into()
        }
    }

    /// `C` to a user whose connection has stopped taking output (M06): the
    /// write is given up at the idle limit, and the relay ends.
    #[tokio::test(start_paused = true)]
    async fn c_ends_at_the_idle_limit_when_the_user_takes_no_output() {
        let (send, from) = tokio::sync::mpsc::channel(1);
        let (to, _rx) = tokio::sync::mpsc::channel(1);
        let mut link = crate::onward::OnwardLink { from, to };
        send.send(b"prompt".to_vec()).await.unwrap();
        let _ = tokio::time::timeout(
            IDLE + LAST_WORDS,
            crate::onward::relay(&mut BlockedCaller, &mut link),
        )
        .await
        .expect("C stopped polling idle while writing to caller");
    }

    /// The same for a gateway.
    #[tokio::test(start_paused = true)]
    async fn a_gateway_ends_at_the_idle_limit_when_the_user_takes_no_output() {
        let (ours, mut far) = tokio::io::duplex(64);
        far.write_all(b"prompt").await.unwrap();
        let _ = tokio::time::timeout(IDLE + LAST_WORDS, line_bridge(&mut BlockedCaller, ours))
            .await
            .expect("gateway stopped polling idle while writing to caller");
    }

    /// `C` to a far end taking nothing, with lines queued for it (M06): the
    /// user's hang-up is still seen at once.
    #[tokio::test(start_paused = true)]
    async fn c_sees_a_hang_up_behind_queued_lines() {
        let (_send, from) = tokio::sync::mpsc::channel(1);
        let (to, _rx) = tokio::sync::mpsc::channel(1);
        to.send(crate::onward::RelayBudget::default().line(b"waiting".to_vec()).unwrap())
            .await
            .unwrap();
        let mut link = crate::onward::OnwardLink { from, to };
        let mut t = Typist { lines: (0..32).map(|_| "one".to_string()).collect(), shown: vec![] };
        let ended =
            tokio::time::timeout(Duration::from_secs(10), crate::onward::relay(&mut t, &mut link))
                .await
                .expect("C did not notice EOF behind a full queue");
        assert!(ended.is_err_and(|e| left(&e)));
    }

    /// The same for a gateway, with 20 KB queued (after a short try at
    /// sending it).
    #[tokio::test(start_paused = true)]
    async fn a_gateway_sees_a_hang_up_behind_queued_lines() {
        let (ours, _far) = tokio::io::duplex(64);
        let mut t = Typist { lines: (0..5).map(|_| "x".repeat(4000)).collect(), shown: vec![] };
        let ended = tokio::time::timeout(Duration::from_secs(10), line_bridge(&mut t, ours))
            .await
            .expect("gateway did not notice EOF behind a full queue");
        assert!(ended.is_err_and(|e| left(&e)));
    }

    /// A telnet far end asking for options without reading the answers
    /// (M06): the answers count against the relay limit, and past it the
    /// bridge ends with an overflow rather than holding them all.
    #[tokio::test(start_paused = true)]
    async fn answers_to_option_requests_count_against_the_limit() {
        let (ours, mut far) = tokio::io::duplex(64);
        // Past the limit by more than the duplex holds, so the bridge has
        // read past it before the last request can be written.
        let input = [IAC, WILL, 1].repeat(RELAY_QUEUE_LIMIT / 3 + 100);
        let mut caller = BlockedCaller;
        let (far_in, mut far_out) = tokio::io::split(&mut far);
        let _deaf = far_in;
        tokio::select! {
            done = line_bridge(&mut caller, ours) => {
                let e = done.expect_err("an overflow");
                assert!(overflowed(&e).is_some_and(|q| q <= RELAY_QUEUE_LIMIT), "{e}");
            },
            _ = far_out.write_all(&input) => panic!("every request taken, the answers held"),
        }
    }

    /// A far end that has stopped taking data (M06): what the user typed
    /// can't all go, but their hang-up still ends the bridge, after a short
    /// try at the rest; and what the far end sent meanwhile was shown.
    #[tokio::test(start_paused = true)]
    async fn a_hang_up_ends_a_bridge_the_far_end_has_stopped_reading() {
        let (ours, theirs) = tokio::io::duplex(64);
        let (mut far_reads, mut far_writes) = tokio::io::split(theirs);
        far_writes.write_all(b"Welcome\r\n").await.unwrap();
        let mut t = Typist {
            lines: (0..8).map(|n| format!("line {n} {}", "x".repeat(40))).collect(),
            shown: Vec::new(),
        };
        let started = tokio::time::Instant::now();
        let e = tokio::time::timeout(Duration::from_secs(60), line_bridge(&mut t, ours))
            .await
            .expect("the bridge ends with the user")
            .unwrap_err();
        assert!(left(&e), "{e}");
        assert!(
            started.elapsed() <= LAST_WORDS + Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(t.shown, b"Welcome\r\n");
        let mut got = vec![0u8; 64];
        let n = far_reads.read(&mut got).await.unwrap();
        assert!(got[..n].starts_with(b"line 0 "), "what fit went: {:?}", &got[..n]);
    }

    #[test]
    fn telnet_commands_are_taken_out_and_refused() {
        let mut f = TelnetFilter::default();
        // DO ECHO, WILL SGA, a subnegotiation, a doubled 0xFF, and text.
        let input = [
            b"Hi".as_slice(),
            &[IAC, DO, 1, IAC, WILL, 3],
            &[IAC, SB, 24, 1, IAC, SE],
            b"a",
            &[IAC, IAC],
            b"b\r\n",
        ]
        .concat();
        let (text, answers) = f.feed(&input);
        assert_eq!(text, [b"Hia".as_slice(), &[IAC], b"b\r\n"].concat());
        assert_eq!(answers, [IAC, WONT, 1, IAC, DONT, 3]);
    }

    #[test]
    fn a_command_split_between_reads_is_still_one() {
        let mut f = TelnetFilter::default();
        let (t1, a1) = f.feed(&[b'x', IAC]);
        let (t2, a2) = f.feed(&[DO]);
        let (t3, a3) = f.feed(&[24, b'y']);
        assert_eq!((t1, t2, t3), (b"x".to_vec(), vec![], b"y".to_vec()));
        assert_eq!((a1, a2, a3), (vec![], vec![], vec![IAC, WONT, 24]));
    }
}
