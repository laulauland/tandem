//! The framing of `/api/objects:stream`: a bounded question and a streamed
//! answer.
//!
//! ```text
//! request   TBOQ | count:u32 | { kind:u8, id:[u8;20] }*
//! response  TBOS | record* | 0xFF answered:u32
//! record    0x00 len:u32 data    the object
//!           0x01 len:u32 data    a tree with an old file mode, such as 100664,
//!                                in jj's normalized form. The server checked
//!                                the Git tree against the id; these bytes hash
//!                                to another one
//!           0x02                 no such object
//!           0x03                 exists, but not through this endpoint
//! ```
//!
//! Integers are little-endian. Records answer the request in order, which is
//! why they carry no id: the reader knows what it asked for, and a record in
//! the wrong place fails the content-id check that every object goes through.
//!
//! A server may stop early, after any record. The end marker says how many ids
//! it answered; the caller asks again for the rest. Because the marker is
//! explicit, a connection that dies between two records cannot be mistaken for
//! a server that stopped on purpose.

use std::collections::HashSet;
use std::io::Read;

use crate::wire::{kind_name, WireError, KIND_FILE, KIND_SYMLINK, KIND_TREE};

/// Commit, change and object ids of the Git backend are SHA-1.
pub const OBJECT_ID_LEN: usize = 20;

/// The most ids one request may name.
pub const MAX_REQUEST_OBJECTS: usize = 4096;

/// The most bytes one object may have in a stream. A larger object is answered
/// `Unavailable` and read on its own.
pub const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

const REQUEST_MAGIC: &[u8; 4] = b"TBOQ";
const RESPONSE_MAGIC: &[u8; 4] = b"TBOS";
const REQUEST_HEADER_LEN: usize = 8;
const REQUEST_ITEM_LEN: usize = 1 + OBJECT_ID_LEN;

/// The exact size of the largest legal request, and so the body limit of the
/// route that receives one.
pub const MAX_REQUEST_BYTES: usize = REQUEST_HEADER_LEN + MAX_REQUEST_OBJECTS * REQUEST_ITEM_LEN;

const RECORD_FOUND: u8 = 0x00;
const RECORD_NORMALIZED_TREE: u8 = 0x01;
const RECORD_MISSING: u8 = 0x02;
const RECORD_UNAVAILABLE: u8 = 0x03;
const RECORD_END: u8 = 0xFF;

/// The kinds a content walk can reach. Trees sort first: a tree in hand is what
/// reveals more work, so it is always the most useful thing to ask for next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Tree,
    File,
    Symlink,
}

impl ObjectKind {
    pub const ALL: [Self; 3] = [Self::Tree, Self::File, Self::Symlink];

    pub fn wire_kind(self) -> u16 {
        match self {
            Self::Tree => KIND_TREE,
            Self::File => KIND_FILE,
            Self::Symlink => KIND_SYMLINK,
        }
    }

    pub fn from_wire_kind(kind: u16) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.wire_kind() == kind)
    }

    /// The URL and cache spelling.
    pub fn name(self) -> &'static str {
        kind_name(self.wire_kind()).expect("every streamed kind has a name")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKey {
    pub kind: ObjectKind,
    pub id: [u8; OBJECT_ID_LEN],
}

/// The answer for one requested id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Found(Vec<u8>),
    /// The Git tree has a file mode that jj normalizes, such as 100664, so
    /// these bytes do not hash to the id. The Git tree itself was checked.
    NormalizedTree(Vec<u8>),
    Missing,
    Unavailable,
}

impl Answer {
    /// The bytes of the object, or none.
    pub fn data(&self) -> &[u8] {
        match self {
            Self::Found(data) | Self::NormalizedTree(data) => data,
            Self::Missing | Self::Unavailable => &[],
        }
    }
}

fn err(message: impl Into<String>) -> WireError {
    WireError(message.into())
}

// ─── Request ──────────────────────────────────────────────────────────────────

pub fn encode_request(keys: &[ObjectKey]) -> Vec<u8> {
    let mut out = Vec::with_capacity(REQUEST_HEADER_LEN + keys.len() * REQUEST_ITEM_LEN);
    out.extend_from_slice(REQUEST_MAGIC);
    out.extend_from_slice(&(keys.len() as u32).to_le_bytes());
    for key in keys {
        out.push(key.kind.wire_kind() as u8);
        out.extend_from_slice(&key.id);
    }
    out
}

/// Decode a request from an untrusted caller.
///
/// Items have a fixed size, so the declared count is checked against the body
/// before anything is allocated for it. Duplicates are refused because they
/// would let a small request ask for one large object thousands of times.
pub fn decode_request(bytes: &[u8]) -> Result<Vec<ObjectKey>, WireError> {
    let (header, items) = bytes
        .split_at_checked(REQUEST_HEADER_LEN)
        .ok_or_else(|| err("truncated object request"))?;
    let (magic, count) = header.split_at(REQUEST_MAGIC.len());
    if magic != REQUEST_MAGIC {
        return Err(err("not a tandem object request"));
    }
    let count = u32::from_le_bytes(count.try_into().expect("four count bytes")) as usize;
    if count > MAX_REQUEST_OBJECTS {
        return Err(err(format!(
            "object request names {count} ids; the limit is {MAX_REQUEST_OBJECTS}"
        )));
    }
    if items.len() != count * REQUEST_ITEM_LEN {
        return Err(err(format!(
            "object request declares {count} ids in {} bytes",
            items.len()
        )));
    }

    let mut seen = HashSet::with_capacity(count);
    items
        .chunks_exact(REQUEST_ITEM_LEN)
        .map(|item| {
            let key = ObjectKey {
                kind: ObjectKind::from_wire_kind(u16::from(item[0]))
                    .ok_or_else(|| err(format!("object kind {} cannot be streamed", item[0])))?,
                id: item[1..].try_into().expect("fixed item size"),
            };
            if !seen.insert(key) {
                return Err(err("object request names an id twice"));
            }
            Ok(key)
        })
        .collect()
}

// ─── Response: writing ────────────────────────────────────────────────────────

pub fn push_header(out: &mut Vec<u8>) {
    out.extend_from_slice(RESPONSE_MAGIC);
}

/// Append one record. An object over `MAX_OBJECT_BYTES` is written as
/// `Unavailable`, so no writer can produce a record that a reader must refuse.
pub fn push_answer(out: &mut Vec<u8>, answer: &Answer) {
    let (tag, data) = match answer {
        Answer::Found(data) if data.len() <= MAX_OBJECT_BYTES => (RECORD_FOUND, data),
        Answer::NormalizedTree(data) if data.len() <= MAX_OBJECT_BYTES => {
            (RECORD_NORMALIZED_TREE, data)
        }
        Answer::Missing => return out.push(RECORD_MISSING),
        _ => return out.push(RECORD_UNAVAILABLE),
    };
    out.push(tag);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

pub fn push_end(out: &mut Vec<u8>, answered: usize) {
    out.push(RECORD_END);
    out.extend_from_slice(&(answered as u32).to_le_bytes());
}

// ─── Response: reading ────────────────────────────────────────────────────────

/// Reads a response one record at a time, holding at most one object.
pub struct AnswerReader<R> {
    input: R,
    requested: usize,
    answered: usize,
    finished: bool,
}

impl<R: Read> AnswerReader<R> {
    /// Start reading the answer to a request for `requested` ids.
    pub fn new(mut input: R, requested: usize) -> Result<Self, WireError> {
        if read_array(&mut input)? != *RESPONSE_MAGIC {
            return Err(err("not a tandem object stream"));
        }
        Ok(Self {
            input,
            requested,
            answered: 0,
            finished: false,
        })
    }

    /// The next answer, or `None` after a valid end marker.
    pub fn next_answer(&mut self) -> Result<Option<Answer>, WireError> {
        if self.finished {
            return Ok(None);
        }
        let [tag] = read_array(&mut self.input)?;
        if tag == RECORD_END {
            let declared = u32::from_le_bytes(read_array(&mut self.input)?) as usize;
            if declared != self.answered {
                return Err(err(format!(
                    "object stream declares {declared} answers but carried {}",
                    self.answered
                )));
            }
            if read_up_to(&mut self.input, 1)?.len() != 0 {
                return Err(err("trailing bytes after the object stream"));
            }
            self.finished = true;
            return Ok(None);
        }
        if self.answered == self.requested {
            return Err(err("object stream answers more ids than were requested"));
        }
        let answer = match tag {
            RECORD_FOUND => Answer::Found(self.read_data()?),
            RECORD_NORMALIZED_TREE => Answer::NormalizedTree(self.read_data()?),
            RECORD_MISSING => Answer::Missing,
            RECORD_UNAVAILABLE => Answer::Unavailable,
            other => return Err(err(format!("unknown object stream record {other:#04x}"))),
        };
        self.answered += 1;
        Ok(Some(answer))
    }

    fn read_data(&mut self) -> Result<Vec<u8>, WireError> {
        let len = u32::from_le_bytes(read_array(&mut self.input)?) as usize;
        if len > MAX_OBJECT_BYTES {
            return Err(err(format!(
                "object stream declares a {len}-byte object; the limit is {MAX_OBJECT_BYTES}"
            )));
        }
        let data = read_up_to(&mut self.input, len)?;
        if data.len() != len {
            return Err(err("object stream ended inside an object"));
        }
        Ok(data)
    }
}

/// Read until `limit` bytes or the end of input. The buffer grows with the
/// bytes that arrive, never with the length somebody declared.
fn read_up_to(input: &mut impl Read, limit: usize) -> Result<Vec<u8>, WireError> {
    let mut data = Vec::new();
    input
        .take(limit as u64)
        .read_to_end(&mut data)
        .map_err(|error| err(format!("read object stream: {error}")))?;
    Ok(data)
}

fn read_array<const N: usize>(input: &mut impl Read) -> Result<[u8; N], WireError> {
    let mut bytes = [0; N];
    input
        .read_exact(&mut bytes)
        .map_err(|error| err(format!("object stream ended early: {error}")))?;
    Ok(bytes)
}
