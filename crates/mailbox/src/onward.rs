//! Onward connections from the BBS prompt (`C`): a NET/ROM circuit through
//! this station's node to another node, joined to the user's session until
//! either end disconnects, as JNOS's `C` does.
//!
//! The mailbox doesn't know the node: whatever runs one (the daemon) gives
//! the [`Context`](crate::Context) an [`Onward`], and the circuit arrives as
//! bytes each way.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::Terminal;
use crate::gateway::{Overflow, RELAY_QUEUE_LIMIT};

/// A circuit being opened.
pub type Connecting<'a> = Pin<Box<dyn Future<Output = io::Result<OnwardLink>> + Send + 'a>>;

/// Circuits out, from whatever runs the node.
pub trait Onward: Send + Sync + std::fmt::Debug {
    /// Opens a circuit from `user` (a callsign) to the node `dest` (its call
    /// with SSID), waiting until it connects or fails.
    fn connect(&self, user: &str, dest: &str) -> Connecting<'_>;

    /// Opens a direct AX.25 connection from `user` to `dest` on the port
    /// named `port` (JNOS's `C port call`). Not every node can.
    fn connect_on(&self, _user: &str, _port: &str, _dest: &str) -> Connecting<'_> {
        Box::pin(async { Err(io::Error::other("direct AX.25 connections aren't available")) })
    }
}

/// A line for the far end, counted against its relay's
/// [`RELAY_QUEUE_LIMIT`] until it's dropped: once the node has taken it
/// (or given it up), wherever it waited before that, the relay's queue, the
/// channel, or the node's writer.
#[derive(Debug)]
pub struct RelayLine {
    /// The line, with its packet CR.
    pub bytes: Vec<u8>,
    _charge: OwnedSemaphorePermit,
}

/// What one relay may hold for its far end, [`RELAY_QUEUE_LIMIT`] bytes,
/// lent out line by line ([`RelayLine`]).
#[derive(Debug)]
pub struct RelayBudget(Arc<Semaphore>);

impl Default for RelayBudget {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(RELAY_QUEUE_LIMIT)))
    }
}

impl RelayBudget {
    /// `bytes` as a line counted against the limit, at once (reading the
    /// user never waits, so a hang-up is always seen), or an
    /// [`Overflow`] if there isn't room for it.
    pub fn line(&self, bytes: Vec<u8>) -> io::Result<RelayLine> {
        let overflow = || {
            io::Error::other(Overflow { queued: RELAY_QUEUE_LIMIT - self.0.available_permits() })
        };
        let n = u32::try_from(bytes.len()).map_err(|_| overflow())?;
        let charge = self.0.clone().try_acquire_many_owned(n).map_err(|_| overflow())?;
        Ok(RelayLine { bytes, _charge: charge })
    }
}

/// An open circuit, as bytes each way.
#[derive(Debug)]
pub struct OnwardLink {
    /// What the far end sends; closed once the circuit has.
    pub from: mpsc::Receiver<Vec<u8>>,
    /// What goes to the far end. Dropping it closes the circuit.
    pub to: mpsc::Sender<RelayLine>,
}

/// Joins `t` to `link` until either end closes, or nothing passes either
/// way for [`IDLE`](crate::gateway::IDLE); the user closing is
/// [`UserGone`](crate::gateway::UserGone). Each line the user types goes
/// with a CR, the packet line ending; what comes back has its line endings
/// made the terminal's. Prompts without one (`bbs>`) show as they arrive.
///
/// A far end that has stopped taking data holds up only what's typed for
/// it, up to [`RELAY_QUEUE_LIMIT`](crate::gateway::RELAY_QUEUE_LIMIT) bytes
/// (then an [`Overflow`](crate::gateway::Overflow)): the user is still heard
/// (a hang-up ends the relay), and so is the far end, and the idle limit
/// still runs.
pub async fn relay<T: Terminal + ?Sized>(t: &mut T, link: &mut OnwardLink) -> io::Result<()> {
    let mut lines = Lines::default();
    let mut typed = VecDeque::new();
    let budget = RelayBudget::default();
    loop {
        tokio::select! {
            data = link.from.recv() => {
                let Some(data) = data else { return Ok(()) };
                let out = lines.feed(&data);
                if !out.is_empty() {
                    crate::gateway::display(t, &out).await?;
                }
            }
            // Cancel-safe: a place in the queue, nothing sent until it's had.
            room = link.to.reserve(), if !typed.is_empty() => {
                let Ok(room) = room else { return Ok(()) };
                let line = typed.pop_front().expect("not empty");
                room.send(line);
            }
            // Cancel-safe, as Terminal requires: a partial line survives the
            // far end's data arriving first. Always read, so a hang-up is
            // seen however much is queued.
            line = t.read_line_bytes() => {
                let Some(mut line) = line? else {
                    // The user has gone: what they typed last goes if
                    // there's room for it, without waiting.
                    while let Some(line) = typed.pop_front() {
                        if link.to.try_send(line).is_err() {
                            break;
                        }
                    }
                    return Err(crate::gateway::user_gone());
                };
                line.push(b'\r');
                typed.push_back(budget.line(line)?);
            }
            () = tokio::time::sleep(crate::gateway::IDLE) => return Ok(()),
        }
    }
}

/// The far end's CR, CR LF, or LF as CR LF, which is what
/// [`Terminal::write_raw`] takes, across chunks.
#[derive(Debug, Default)]
struct Lines {
    after_cr: bool,
}

impl Lines {
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 8);
        for &b in bytes {
            match b {
                b'\r' => {
                    out.extend_from_slice(b"\r\n");
                    self.after_cr = true;
                }
                b'\n' if self.after_cr => self.after_cr = false,
                b'\n' => out.extend_from_slice(b"\r\n"),
                _ => {
                    self.after_cr = false;
                    out.push(b);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Lines;

    #[test]
    fn line_endings_across_chunks() {
        let mut l = Lines::default();
        assert_eq!(l.feed(b"one\rtwo\r"), b"one\r\ntwo\r\n");
        assert_eq!(l.feed(b"\nthree\r\n"), b"three\r\n", "an LF that ends a CR in the last chunk");
        assert_eq!(l.feed(b"four\nq2xyz> "), b"four\r\nq2xyz> ", "bare LF; a prompt as it is");
    }
}
