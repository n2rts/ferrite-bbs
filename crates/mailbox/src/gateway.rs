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

use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

/// Joins `t` to `remote` until either side closes, or [`IDLE`] passes.
pub async fn line_bridge<T: Terminal + ?Sized>(
    t: &mut T,
    remote: tokio::net::TcpStream,
) -> io::Result<()> {
    let (mut from, mut to) = remote.into_split();
    let mut filter = TelnetFilter::default();
    let mut buf = vec![0u8; 2048];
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
                if !answers.is_empty() {
                    to.write_all(&answers).await?;
                }
                if !text.is_empty() {
                    t.write_raw(&text).await?;
                }
            }
            // Cancel-safe, as Terminal requires: a partial line survives the
            // far end's data arriving first.
            line = t.read_line_bytes() => {
                let Some(mut line) = line? else { return Ok(()) };
                // A literal 0xFF in what the user typed is doubled for telnet.
                line = line.iter().flat_map(|&b| if b == IAC { vec![IAC, IAC] } else { vec![b] }).collect();
                line.extend_from_slice(b"\r\n");
                match to.write_all(&line).await {
                    Err(e) if gone(&e) => return Ok(()),
                    other => other?,
                }
            }
            () = tokio::time::sleep(IDLE) => return Ok(()),
        }
    }
}

fn gone(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe)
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
