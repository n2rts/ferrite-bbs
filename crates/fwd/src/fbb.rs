//! FBB B1 compressed forwarding, both directions, over a binary-clean
//! [`Terminal`] (NET/ROM circuits).
//!
//! Written from the F6FBB forwarding protocol documentation and checked
//! against a capture of two JNOS stations forwarding over NET/ROM. The
//! exchange:
//!
//! ```text
//! answerer: [SID] and a prompt ending in ">"
//! caller:   [SID]
//! caller:   FA B Q3DEF WW TECH 15003_Q4GHI 5494     (up to five proposals)
//! caller:   F>
//! answerer: FS +-=                                  (accept, reject, defer each)
//! caller:   the accepted messages, each a binary block (below)
//! answerer: its own proposals and F>, or FF if it has none
//! ...
//! either:   FQ, after the other side said FF and it has nothing either
//! ```
//!
//! A proposal is `FA <type> <from> <at> <to> <bid> <size>`. Each accepted
//! message is sent as:
//!
//! ```text
//! SOH <len> <title> NUL <offset> NUL      offset is "0": asked to resume, we send it all
//! STX <len> <up to 250 bytes>             as many as needed; len 0 means 256
//! EOT <checksum>                          the data bytes and this sum to 0 mod 256
//! ```
//!
//! The data is a CRC-16 (XMODEM: polynomial 0x1021, initial 0) of the rest,
//! low byte first, then the LZHUF stream (its four-byte length first). The
//! message text inside is the R: lines, a blank line, and the body, with
//! CR LF line endings.

use std::collections::HashSet;
use std::io;

use ferrite_core::MessageType;
use ferrite_mailbox::Terminal;
use ferrite_store::QueuedMessage;

use crate::lzhuf;
use crate::proto::{Forwarder, Proposal, Receipt, Summary, Unconfirmed, closed, read};

/// Proposals per batch, as FBB allows.
const BATCH: usize = 5;
/// Data bytes per STX block, as JNOS sends them.
const BLOCK: usize = 250;
/// The largest message accepted, uncompressed.
const MAX_MESSAGE: usize = 4 << 20;
/// Titles are cut to this many bytes, as FBB does.
const MAX_TITLE: usize = 80;

const SOH: u8 = 0x01;
const STX: u8 = 0x02;
const EOT: u8 = 0x04;

/// An FBB proposal line: `FA <type> <from> <at> <to> <bid> <size>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FbbProposal {
    /// `A` for a compressed message; `B` (a binary file) is always refused.
    pub mode: char,
    pub kind: MessageType,
    pub from: String,
    pub at: String,
    pub to: String,
    pub bid: String,
    pub size: usize,
}

impl FbbProposal {
    pub fn parse(line: &str) -> Option<Self> {
        let w: Vec<&str> = line.split_whitespace().collect();
        let [cmd, kind, from, at, to, bid, size] = w[..] else { return None };
        let mode = cmd.strip_prefix(['F', 'f'])?.chars().next()?.to_ascii_uppercase();
        if cmd.len() != 2 || !matches!(mode, 'A' | 'B') {
            return None;
        }
        let mut k = kind.chars();
        let kind = MessageType::from_letter(k.next()?.to_ascii_uppercase())?;
        if k.next().is_some() {
            return None;
        }
        Some(Self {
            mode,
            kind,
            from: from.into(),
            at: at.into(),
            to: to.into(),
            bid: bid.into(),
            size: size.parse().ok()?,
        })
    }

    pub fn line(&self) -> String {
        format!(
            "F{} {} {} {} {} {} {}",
            self.mode,
            self.kind.letter(),
            self.from.to_uppercase(),
            self.at.to_uppercase(),
            self.to.to_uppercase(),
            self.bid,
            self.size
        )
    }

    /// The same proposal in the form routing and the checks use.
    pub fn as_proposal(&self) -> Proposal {
        Proposal {
            kind: self.kind,
            to: format!("{}@{}", self.to, self.at).to_ascii_lowercase(),
            from: Some(self.from.clone()),
            bid: Some(self.bid.clone()),
        }
    }
}

/// One answer in an `FS` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accept,
    Reject,
    Defer,
    /// `!n` (or `An`): the partner kept the first `n` bytes of an earlier,
    /// interrupted try and asks for the rest. This station doesn't resume:
    /// it sends the whole message, its header saying offset 0, which LinBPQ
    /// 6.0.26.1 takes as the whole message (checked 2026-12-25). Leaving the
    /// answer unanswered isn't an option: the partner waits for the data,
    /// and asks the same on every later call.
    Resume(u64),
}

impl Answer {
    /// Our answers are only ever `+`, `-` or `=`.
    fn letter(self) -> char {
        match self {
            Answer::Accept | Answer::Resume(_) => '+',
            Answer::Reject => '-',
            Answer::Defer => '=',
        }
    }

    /// Whether the message goes now.
    fn sends(self) -> bool {
        matches!(self, Answer::Accept | Answer::Resume(_))
    }
}

/// Parses `FS +-=`. FBB's letter forms (`Y`, `N`, `L`, ...) are accepted too,
/// and a request to resume from an offset (`!n` or `An`).
pub fn parse_answers(line: &str) -> Option<Vec<Answer>> {
    let rest = line.trim().strip_prefix("FS")?.trim();
    let mut out = Vec::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(match c.to_ascii_uppercase() {
            '+' | 'Y' => Answer::Accept,
            '-' | 'N' | 'R' | 'E' => Answer::Reject,
            '=' | 'L' | 'H' => Answer::Defer,
            '!' | 'A' => {
                let mut n: u64 = 0;
                while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                    n = n.saturating_mul(10).saturating_add(u64::from(d));
                    chars.next();
                }
                Answer::Resume(n)
            }
            c if c.is_whitespace() => continue,
            _ => return None,
        });
    }
    Some(out)
}

/// CRC-16/XMODEM.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// Encodes one message for sending: header, blocks, and checksum.
pub fn encode_message(title: &str, text: &[u8]) -> Vec<u8> {
    let lz = lzhuf::compress(text);
    let mut data = crc16(&lz).to_le_bytes().to_vec();
    data.extend_from_slice(&lz);
    let mut title = title.as_bytes();
    if title.len() > MAX_TITLE {
        let mut cut = MAX_TITLE;
        while !std::str::from_utf8(&title[..cut]).is_ok() {
            cut -= 1;
        }
        title = &title[..cut];
    }
    let mut out = vec![SOH, (title.len() + 3) as u8];
    out.extend_from_slice(title);
    out.extend_from_slice(b"\x000\x00");
    for chunk in data.chunks(BLOCK) {
        out.push(STX);
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    let sum = data.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    out.push(EOT);
    out.push(sum.wrapping_neg());
    out
}

/// A received message: its title and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    pub title: String,
    pub text: Vec<u8>,
}

/// Why a received block was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlockError {
    #[error("expected a message header (SOH), got 0x{0:02x}")]
    NoHeader(u8),
    #[error("malformed message header")]
    BadHeader,
    #[error("resuming at offset {0} isn't supported")]
    Resume(u64),
    #[error("expected a data block (STX) or the end (EOT), got 0x{0:02x}")]
    BadBlock(u8),
    #[error("block checksum mismatch")]
    Checksum,
    #[error("CRC mismatch")]
    Crc,
    #[error("too short")]
    Short,
    #[error("decompression failed: {0}")]
    Lzhuf(#[from] lzhuf::LzhufError),
}

/// `n` bytes from `t`, as long as the partner doesn't go quiet for longer
/// than a line may take ([`crate::proto::READ_TIMEOUT`]): a partner gone in
/// the middle of a message, its disconnect lost, mustn't hold the session
/// (and every call to it) open for good.
async fn read_bytes<T: Terminal>(t: &mut T, n: usize) -> io::Result<Vec<u8>> {
    tokio::time::timeout(crate::proto::READ_TIMEOUT, t.read_bytes(n))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "forwarding partner went quiet"))??
        .ok_or_else(closed)
}

/// Reads one message block from `t`.
pub async fn read_message<T: Terminal>(t: &mut T) -> io::Result<Result<Received, BlockError>> {
    let byte = async |t: &mut T| -> io::Result<u8> { Ok(read_bytes(t, 1).await?[0]) };
    // Line ends left over from the text before.
    let mut b = byte(t).await?;
    while b == b'\r' || b == b'\n' {
        b = byte(t).await?;
    }
    if b != SOH {
        return Ok(Err(BlockError::NoHeader(b)));
    }
    let len = usize::from(byte(t).await?);
    let header = read_bytes(t, len).await?;
    let mut fields = header.split(|&b| b == 0);
    let (Some(title), Some(offset)) = (fields.next(), fields.next()) else {
        return Ok(Err(BlockError::BadHeader));
    };
    let offset: u64 = match std::str::from_utf8(offset).ok().and_then(|s| s.trim().parse().ok()) {
        Some(o) => o,
        None => return Ok(Err(BlockError::BadHeader)),
    };
    if offset != 0 {
        return Ok(Err(BlockError::Resume(offset)));
    }
    let title = String::from_utf8_lossy(title).into_owned();
    let mut data = Vec::new();
    loop {
        match byte(t).await? {
            STX => {
                let n = match byte(t).await? {
                    0 => 256,
                    n => usize::from(n),
                };
                if data.len() + n > MAX_MESSAGE {
                    return Ok(Err(BlockError::Lzhuf(lzhuf::LzhufError::BadLength(
                        (data.len() + n) as u32,
                    ))));
                }
                data.extend(read_bytes(t, n).await?);
            }
            EOT => {
                let check = byte(t).await?;
                let sum = data.iter().fold(check, |a, &b| a.wrapping_add(b));
                if sum != 0 {
                    return Ok(Err(BlockError::Checksum));
                }
                break;
            }
            other => return Ok(Err(BlockError::BadBlock(other))),
        }
    }
    Ok(decode_data(&data).map(|text| Received { title, text }))
}

/// The CRC check and decompression of a message's data.
pub fn decode_data(data: &[u8]) -> Result<Vec<u8>, BlockError> {
    if data.len() < 6 {
        return Err(BlockError::Short);
    }
    let (crc, lz) = data.split_at(2);
    if crc16(lz).to_le_bytes() != [crc[0], crc[1]] {
        return Err(BlockError::Crc);
    }
    Ok(lzhuf::decompress(lz, MAX_MESSAGE)?)
}

enum Heard {
    /// Proposals, already answered and received.
    Proposals,
    /// FF: the partner has nothing.
    Nothing,
    /// FQ: the session is over, normally.
    Quit,
    /// `***` from the partner, or the connection dropped.
    Aborted(String),
}

impl Forwarder {
    /// The B1 exchange, once SIDs are swapped. The caller proposes first.
    pub(crate) async fn fbb_exchange<T: Terminal>(
        &self,
        t: &mut T,
        partner: &str,
        caller: bool,
        summary: &mut Summary,
        own: Option<i64>,
    ) -> io::Result<()> {
        // Transmitted, but not yet confirmed: the partner's next normal turn
        // says it got them. An abort, a dropped connection, or the session's
        // time limit leaves them queued, to be offered again (its BID check
        // stops a duplicate), and the log says so for each.
        let mut unconfirmed = Unconfirmed::new(partner);
        let result = self.fbb_turns(t, partner, caller, summary, &mut unconfirmed.sent, own).await;
        if let Err(e) = &result {
            unconfirmed.failed(e);
        }
        result
    }

    async fn fbb_turns<T: Terminal>(
        &self,
        t: &mut T,
        partner: &str,
        caller: bool,
        summary: &mut Summary,
        unconfirmed: &mut Vec<(i64, String)>,
        own: Option<i64>,
    ) -> io::Result<()> {
        // The last message id offered: the session pages through the queue.
        let mut after = 0;
        let mut their_ff = false;
        let mut our_turn = caller;
        loop {
            if our_turn {
                // A receive-only session (`own` none) offers nothing.
                let offered = match own {
                    Some(by) => {
                        self.fbb_propose(t, partner, &mut after, summary, unconfirmed, by).await?
                    }
                    None => false,
                };
                if !offered {
                    if their_ff {
                        t.write_text("FQ\n").await?;
                        return Ok(());
                    }
                    t.write_text("FF\n").await?;
                }
                our_turn = false;
            } else {
                let heard = self.fbb_hear(t, partner, summary).await?;
                if let Heard::Aborted(why) = heard {
                    return Err(io::Error::other(format!(
                        "partner aborted ({why}); {} message(s) stay queued",
                        unconfirmed.len()
                    )));
                }
                self.confirm(partner, unconfirmed, summary).await?;
                match heard {
                    Heard::Proposals => their_ff = false,
                    Heard::Nothing => their_ff = true,
                    Heard::Quit | Heard::Aborted(_) => return Ok(()),
                }
                our_turn = true;
            }
        }
    }

    /// Marks messages the partner has confirmed as sent, emptying `sent`.
    /// Each is logged as it commits ([`Unconfirmed::record`]).
    async fn confirm(
        &self,
        partner: &str,
        sent: &mut Vec<(i64, String)>,
        summary: &mut Summary,
    ) -> io::Result<()> {
        // B1 acknowledges a turn's messages by carrying on normally. They
        // move to a guard of their own, which the store's job takes over.
        let mut confirmed = Unconfirmed::new(partner);
        confirmed.sent = std::mem::take(sent);
        summary.sent += confirmed.record(&self.store).await?;
        Ok(())
    }

    /// Offers the next batch (after message id `after`) and sends what's
    /// accepted, adding each to `unconfirmed` as it goes, to be confirmed by
    /// the partner's next turn. False if there was nothing to offer.
    /// Rejections and deferrals are recorded at once.
    async fn fbb_propose<T: Terminal>(
        &self,
        t: &mut T,
        partner: &str,
        after: &mut i64,
        summary: &mut Summary,
        unconfirmed: &mut Vec<(i64, String)>,
        by: i64,
    ) -> io::Result<bool> {
        // Claimed before they're proposed: from here a withdrawal waits on
        // each one's outcome (see `Offers`).
        let (p, from) = (partner.to_string(), *after);
        let batch = self
            .store
            .call(move |s| s.claim_offers(&p, from, BATCH as i64, by))
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        if batch.is_empty() {
            return Ok(false);
        }
        let mut lines = String::new();
        let mut offers = Vec::new();
        for m in &batch {
            *after = (*after).max(m.message_id);
            let p = self.fbb_proposal(m, partner);
            lines.push_str(&p.line());
            lines.push('\n');
            offers.push(p);
        }
        lines.push_str("F>\n");
        for (m, offer) in batch.iter().zip(&offers) {
            tracing::info!(
                event = "forwarding.offered", %partner, proposal = %offer.line(),
                message_id = m.message_id, bid = %offer.bid, "forwarding: offered",
            );
        }
        t.write_text(&lines).await?;
        let answers = loop {
            let line = read(t).await?.ok_or_else(closed)?;
            let line = line.trim();
            if line.is_empty() || line.ends_with('>') {
                continue;
            }
            if line.starts_with("***") {
                return Err(io::Error::other(format!("partner aborted: {line}")));
            }
            match parse_answers(line) {
                Some(a) if a.len() == batch.len() => break a,
                _ => return Err(io::Error::other(format!("unexpected answer {line:?}"))),
            }
        };
        // Every answer is recorded before anything is transmitted: a
        // transmission that fails must not lose the batch's declines and
        // deferrals.
        let mut states = Vec::new();
        let mut accepted = Vec::new();
        for ((m, a), offer) in batch.iter().zip(&answers).zip(&offers) {
            // B1's `-` doesn't say which: a duplicate (they have it) or refused.
            let answer = match a {
                Answer::Accept => "accepted",
                Answer::Reject => "rejected or duplicate",
                Answer::Defer => "deferred",
                Answer::Resume(_) => "resume asked",
            };
            tracing::info!(
                event = "forwarding.answered", %partner, message_id = m.message_id,
                bid = %offer.bid, %answer, "forwarding: answered",
            );
            match a {
                Answer::Accept | Answer::Resume(_) => accepted.push((m, offer)),
                // They have it or won't take it: either way, not offered
                // again unless a sysop requeues it.
                Answer::Reject => {
                    summary.declined_by_partner += 1;
                    crate::proto::log_declined(partner, m, &offer.bid);
                    states.push((m.message_id, "declined"));
                }
                Answer::Defer => states.push((m.message_id, "deferred")),
            }
        }
        let p = partner.to_string();
        self.store
            .call(move |s| {
                s.transaction(|tx| {
                    for (id, state) in &states {
                        tx.set_offer_state(*id, &p, state)?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        for (m, offer) in accepted {
            let text = self.outgoing_text(m, partner);
            let subject =
                m.subject.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("(no subject)");
            let block = encode_message(subject, &text);
            t.write_bytes(&block).await?;
            // Not yet received: the partner's next turn confirms it.
            tracing::info!(
                event = "forwarding.transmitted", %partner, message_id = m.message_id,
                bid = %offer.bid, bytes = text.len(), compressed = block.len(),
                "forwarding: transmitted",
            );
            unconfirmed.push((m.message_id, offer.bid.clone()));
        }
        Ok(true)
    }

    fn fbb_proposal(&self, m: &QueuedMessage, partner: &str) -> FbbProposal {
        let to = m.recipient.clone().or_else(|| m.to_addr.clone()).unwrap_or_default();
        let (to, at) = match to.split_once('@') {
            Some((u, a)) => (u.to_string(), a.to_string()),
            None => (to.clone(), partner.to_string()),
        };
        FbbProposal {
            mode: 'A',
            kind: m.kind.and_then(MessageType::from_letter).unwrap_or(MessageType::Personal),
            from: m
                .from_addr
                .as_deref()
                .map(|f| f.split('@').next().unwrap_or(f).to_string())
                .unwrap_or_else(|| self.own()),
            at,
            to,
            bid: m.bid.clone().unwrap_or_else(|| format!("{}_{}", m.message_id, self.own())),
            size: m.raw.len(),
        }
    }

    /// Reads the partner's turn: proposals (answered, then received), FF, or FQ.
    async fn fbb_hear<T: Terminal>(
        &self,
        t: &mut T,
        partner: &str,
        summary: &mut Summary,
    ) -> io::Result<Heard> {
        let mut props: Vec<FbbProposal> = Vec::new();
        loop {
            let Some(line) = read(t).await? else {
                return Ok(Heard::Aborted("disconnected".into()));
            };
            let line = line.trim();
            let upper = line.to_ascii_uppercase();
            if line.is_empty() {
                continue;
            }
            if upper.starts_with("F>") {
                break;
            }
            if upper == "FF" && props.is_empty() {
                return Ok(Heard::Nothing);
            }
            if upper == "FQ" {
                return Ok(Heard::Quit);
            }
            if upper.starts_with("***") {
                return Ok(Heard::Aborted(line.to_string()));
            }
            if upper.starts_with("FA ") || upper.starts_with("FB ") {
                match FbbProposal::parse(line) {
                    Some(p) => props.push(p),
                    None => return Err(io::Error::other(format!("bad proposal {line:?}"))),
                }
                continue;
            }
            // A stray prompt or SID.
            if line.ends_with('>') || line.starts_with('[') {
                continue;
            }
            return Err(io::Error::other(format!("unexpected line {line:?}")));
        }
        let mut answers = Vec::new();
        let mut batch_bids: HashSet<String> = HashSet::new();
        for p in &props {
            // Declining comes first: a message already here is refused every
            // time it's offered, repeats included. Only one that would be taken
            // is deferred when the batch offers it again: take the first, ask
            // for the other later. JNOS answers the same (`+=` for a new one
            // offered twice, `--` for one it has), as the live link showed.
            let (a, why) = if p.mode != 'A' {
                (Answer::Reject, Some("a binary file".to_string()))
            } else if let Some(why) = self.decline(&p.as_proposal(), partner).await? {
                summary.declined_by_us += 1;
                (Answer::Reject, Some(why))
            } else if !batch_bids.insert(p.bid.to_ascii_uppercase()) {
                (Answer::Defer, Some("offered twice in this batch".to_string()))
            } else {
                (Answer::Accept, None)
            };
            let answer = match a {
                Answer::Accept | Answer::Resume(_) => "accepted",
                Answer::Reject => "declined",
                Answer::Defer => "deferred",
            };
            match why {
                Some(why) => {
                    tracing::info!(
                        event = "forwarding.offered_to_us", %partner, proposal = %p.line(), %answer,
                        reason = %why, "forwarding: offered to us",
                    )
                }
                None => {
                    tracing::info!(
                        event = "forwarding.offered_to_us", %partner, proposal = %p.line(), %answer,
                        "forwarding: offered to us",
                    )
                }
            }
            answers.push(a);
        }
        let fs: String = answers.iter().map(|a| a.letter()).collect();
        t.write_text(&format!("FS {fs}\n")).await?;
        for (p, a) in props.iter().zip(&answers) {
            if !a.sends() {
                continue;
            }
            let m = match read_message(t).await? {
                Ok(m) => m,
                Err(e) => {
                    let _ = t.write_text(&format!("*** {e}\n")).await;
                    return Err(io::Error::other(format!("message {}: {e}", p.bid)));
                }
            };
            match self
                .store_received(&p.as_proposal(), m.title.trim(), &m.text, partner, summary)
                .await?
            {
                Receipt::Stored | Receipt::Duplicate => {}
                Receipt::Failed(e) => {
                    // The partner must keep it: say so, and end here.
                    let _ = t.write_text(&format!("*** not stored: {e}\n")).await;
                    return Err(io::Error::other(format!("message {} not stored: {e}", p.bid)));
                }
            }
        }
        Ok(Heard::Proposals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposals_round_trip() {
        let line = "FA B Q3DEF WW TECH 15003_Q4GHI 5494";
        let p = FbbProposal::parse(line).unwrap();
        assert_eq!(
            (p.mode, p.kind, p.from.as_str(), p.at.as_str(), p.to.as_str(), p.size),
            ('A', MessageType::Bulletin, "Q3DEF", "WW", "TECH", 5494)
        );
        assert_eq!(p.line(), line);
        assert_eq!(p.as_proposal().to, "tech@ww");
        assert_eq!(FbbProposal::parse("FA P Q2XYZ Q1ABC WP JJT6_Q2XYZ 703").unwrap().to, "WP");
        assert!(FbbProposal::parse("FA B Q3DEF WW TECH 15003_Q4GHI").is_none());
        assert!(FbbProposal::parse("FC B Q3DEF WW TECH 1_Q4GHI 1").is_none());
        assert!(FbbProposal::parse("FA BB Q3DEF WW TECH 1_Q4GHI 1").is_none());
    }

    #[test]
    fn answers() {
        use Answer::*;
        assert_eq!(parse_answers("FS +-="), Some(vec![Accept, Reject, Defer]));
        assert_eq!(parse_answers("FS +"), Some(vec![Accept]));
        assert_eq!(parse_answers("FS YNL"), Some(vec![Accept, Reject, Defer]));
        // LinBPQ 6.0.26.1 after an interrupted message: `!6500=`.
        assert_eq!(parse_answers("FS !6500="), Some(vec![Resume(6500), Defer]));
        assert_eq!(parse_answers("FS A120+"), Some(vec![Resume(120), Accept]));
        assert!(Resume(1).sends() && Accept.sends() && !Defer.sends() && !Reject.sends());
        assert_eq!(parse_answers("FS +?"), None);
        assert_eq!(parse_answers("OK"), None);
    }

    #[test]
    fn crc_is_xmodem() {
        assert_eq!(crc16(b"123456789"), 0x31c3);
    }

    #[test]
    fn a_message_encodes_and_decodes() {
        let text =
            b"R:261221/1200z @:Q1ABC.#NYC.NY.USA.NOAM $:1_Q1ABC\r\n\r\nHello.\r\n".repeat(20);
        let block = encode_message("A test", &text);
        assert_eq!(block[0], SOH);
        assert_eq!(&block[2..2 + 9], b"A test\x000\x00");
        // Blocks of 250, the last one shorter, then EOT and the checksum.
        assert_eq!(block[11], STX);
        assert_eq!(usize::from(block[12]), BLOCK.min(block.len() - 15));
        assert_eq!(block[block.len() - 2], EOT);
        let mut data = Vec::new();
        let mut i = 11;
        while block[i] == STX {
            let n = usize::from(block[i + 1]);
            data.extend_from_slice(&block[i + 2..i + 2 + n]);
            i += 2 + n;
        }
        let sum = data.iter().fold(block[i + 1], |a, &b| a.wrapping_add(b));
        assert_eq!(sum, 0);
        assert_eq!(decode_data(&data).unwrap(), text);
        let mut bad = data.clone();
        bad[10] ^= 1;
        assert_eq!(decode_data(&bad), Err(BlockError::Crc));
    }

    #[test]
    fn long_titles_are_cut_on_a_character_boundary() {
        let title = "é".repeat(60);
        let block = encode_message(&title, b"x\r\n");
        let len = usize::from(block[1]) - 3;
        assert!(len <= MAX_TITLE);
        assert!(std::str::from_utf8(&block[2..2 + len]).is_ok());
    }

    /// A partner that sends the start of a message, then nothing: no more
    /// data, and no disconnect (lost, or never sent).
    struct GoesQuiet(std::collections::VecDeque<u8>);

    impl Terminal for GoesQuiet {
        async fn read_line(&mut self) -> io::Result<Option<String>> {
            std::future::pending().await
        }
        async fn read_line_bytes(&mut self) -> io::Result<Option<Vec<u8>>> {
            std::future::pending().await
        }
        async fn write_text(&mut self, _text: &str) -> io::Result<()> {
            Ok(())
        }
        async fn write_raw(&mut self, _bytes: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn binary(&self) -> bool {
            true
        }
        async fn read_bytes(&mut self, n: usize) -> io::Result<Option<Vec<u8>>> {
            if self.0.len() < n {
                return std::future::pending().await;
            }
            Ok(Some(self.0.drain(..n).collect()))
        }
        async fn write_bytes(&mut self, _bytes: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn peer(&self) -> String {
            "quiet".into()
        }
    }

    /// Seen in the test network at 30% loss: the partner gave up on the
    /// circuit mid-message and never said so. The read gives up after the
    /// time a line may take, so the session ends.
    #[tokio::test(start_paused = true)]
    async fn a_partner_gone_quiet_mid_message_ends_the_read() {
        let mut start = vec![SOH, 4];
        start.extend_from_slice(b"T\x000\x00");
        start.extend_from_slice(&[STX, 10, 1, 2, 3]);
        let mut t = GoesQuiet(start.into());
        let began = tokio::time::Instant::now();
        let e = read_message(&mut t).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert_eq!(began.elapsed(), crate::proto::READ_TIMEOUT);
    }
}
