//! Which records in the area files are one message, and which BID each
//! keeps: decided once, here, for the import and the drain report alike.
//!
//! A record's BID is the local part of a `<BID@host.bbs>` Message-Id, if it
//! parses as a BID. The same BID on the same bytes and envelope in another
//! area file is a cross-post: one message, filed in both. Any other reuse of
//! a BID (different bytes or envelope, or twice in one file) is a conflict:
//! the later record is kept as its own message, without the BID. The store
//! is new when an import runs, so this matches what it finds there.

use std::collections::{HashMap, HashSet};

use ferrite_core::Bid;

use crate::headers;

/// One record of an area file.
pub(crate) struct Record<'a> {
    /// Which area file it's in (any value distinct per file).
    pub file: usize,
    pub envelope: &'a [u8],
    pub raw: &'a [u8],
    pub message_id: Option<&'a str>,
}

/// What became of a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Planned {
    /// `Some(i)`: a cross-post of record `i` (always a new message).
    pub copy_of: Option<usize>,
    /// The BID it's stored with.
    pub bid: Option<String>,
    pub note: Option<Note>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Note {
    /// Its Message-Id names a BID that doesn't parse as one.
    InvalidBid { bid: String, error: String },
    /// Its BID was taken by record `by`: stored without it.
    Conflict { bid: String, by: usize },
}

pub(crate) fn plan(records: &[Record<'_>]) -> Vec<Planned> {
    let mut first: HashMap<String, usize> = HashMap::new();
    let mut in_file: HashSet<(usize, String)> = HashSet::new();
    let mut out = Vec::with_capacity(records.len());
    for (i, r) in records.iter().enumerate() {
        let mut note = None;
        let mut bid = match r.message_id.and_then(headers::bid_from_message_id) {
            Some(b) => match b.parse::<Bid>() {
                Ok(b) => Some(b.to_string()),
                Err(e) => {
                    note = Some(Note::InvalidBid { bid: b.to_string(), error: e.to_string() });
                    None
                }
            },
            None => None,
        };
        if let Some(b) = &bid
            && let Some(&j) = first.get(b)
        {
            let o = &records[j];
            if o.raw == r.raw && o.envelope == r.envelope && !in_file.contains(&(r.file, b.clone()))
            {
                in_file.insert((r.file, b.clone()));
                out.push(Planned { copy_of: Some(j), bid: bid.clone(), note: None });
                continue;
            }
            note = Some(Note::Conflict { bid: b.clone(), by: j });
            bid = None;
        }
        if let Some(b) = &bid {
            first.insert(b.clone(), i);
            in_file.insert((r.file, b.clone()));
        }
        out.push(Planned { copy_of: None, bid, note });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec<'a>(file: usize, raw: &'a [u8], id: Option<&'a str>) -> Record<'a> {
        Record { file, envelope: b"From x\n", raw, message_id: id }
    }

    #[test]
    fn cross_posts_conflicts_and_bad_bids() {
        let id = Some("<1_Q3DEF@q3def.bbs>");
        let records = [
            rec(0, b"a", id),
            rec(1, b"a", id),                                  // cross-post
            rec(1, b"a", id),                                  // again in that file: conflict
            rec(2, b"b", id),                                  // other bytes: conflict
            rec(2, b"c", Some("<123456789_Q3DEF@q3def.bbs>")), // not a BID
            rec(2, b"d", Some("<7@q1abc.example.org>")),       // no BID at all
        ];
        let p = plan(&records);
        assert_eq!(p[0], Planned { copy_of: None, bid: Some("1_Q3DEF".into()), note: None });
        assert_eq!(p[1].copy_of, Some(0));
        assert_eq!((p[2].copy_of, &p[2].bid), (None, &None));
        assert_eq!(p[2].note, Some(Note::Conflict { bid: "1_Q3DEF".into(), by: 0 }));
        assert_eq!(p[3].note, Some(Note::Conflict { bid: "1_Q3DEF".into(), by: 0 }));
        assert!(matches!(&p[4].note, Some(Note::InvalidBid { .. })) && p[4].bid.is_none());
        assert_eq!(p[5], Planned { copy_of: None, bid: None, note: None });
    }
}
