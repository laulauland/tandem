//! The framing of `/api/ops:stream`: operations from some heads back to what
//! the caller already has.
//!
//! ```text
//! request   TBHQ | wanted:u32 | held:u32 | { id:[u8;64] }*
//! response  TBHS | record* | 0xFF records:u32 more:u8
//! record    0x00 operation:part view:part count:u32 { id:[u8;20] commit:part }*
//! part      len:u32 data
//! ```
//!
//! Integers are little-endian. Records come newest first, and an operation
//! always comes after an operation that names it as a parent. That lets the
//! reader check each one against an id that it already waits for, so a record
//! carries no operation id.
//!
//! A record names a commit once. It names each that the operation wrote, or none
//! at all, and then some that are new in its view: the views of its parents do not
//! name them. A view or a commit of length 0 was left out. A record is read as a whole, so
//! its size and its number of commits have a limit, and a server leaves out what
//! would go over it. The reader gets all that was left out on its own.
//!
//! A response has a limit for its records and their bytes, so a reader never
//! follows a peer without end.
//!
//! A server may stop after any record and set `more`. Without `more`, what the
//! reader still waits for is not on the server.

use std::io::{Read, Take};

use crate::framing::{err, push_part, read_array, read_part, read_u32, read_up_to, LENGTH_BYTES};
use crate::object_stream::OBJECT_ID_LEN;
use crate::wire::WireError;

/// Operation ids are BLAKE2b-512.
pub const OPERATION_ID_LEN: usize = 64;

pub type OperationKey = [u8; OPERATION_ID_LEN];
pub type CommitKey = [u8; OBJECT_ID_LEN];

/// The most ids one request may name, wanted and held together.
pub const MAX_REQUEST_IDS: usize = 1024;

/// The most operations a server reads for one response, and so the most records
/// in it.
pub const MAX_RESPONSE_RECORDS: usize = 16 * 1024;

/// A response takes no more records once it has this many bytes of them. The
/// last one can go over it.
pub const RESPONSE_BYTE_BUDGET: usize = 32 * 1024 * 1024;

/// The most bytes one record may have, without its tag.
pub const MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;

/// The most commits one record may name.
pub const MAX_RECORD_COMMITS: usize = 16 * 1024;

/// What a record has besides its operation, its view and its commits.
pub const RECORD_BASE_BYTES: usize = 3 * LENGTH_BYTES;

/// What each commit adds besides its bytes.
pub const COMMIT_BASE_BYTES: usize = OBJECT_ID_LEN + LENGTH_BYTES;

const REQUEST_MAGIC: &[u8; 4] = b"TBHQ";
const RESPONSE_MAGIC: &[u8; 4] = b"TBHS";
const REQUEST_HEADER_LEN: usize = 12;

/// The body limit of the route that receives a request.
pub const MAX_REQUEST_BYTES: usize = REQUEST_HEADER_LEN + MAX_REQUEST_IDS * OPERATION_ID_LEN;

const RECORD_OPERATION: u8 = 0x00;
const RECORD_END: u8 = 0xFF;

/// The caller wants `wanted` and their ancestors, without `held` and theirs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryRequest {
    pub wanted: Vec<OperationKey>,
    pub held: Vec<OperationKey>,
}

/// One operation with what jj reads together with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryRecord {
    pub operation: Vec<u8>,
    pub view: Option<Vec<u8>>,
    /// `None` was left out.
    pub commits: Vec<(CommitKey, Option<Vec<u8>>)>,
}

impl HistoryRequest {
    pub fn encode(&self) -> Vec<u8> {
        let ids = self.wanted.len() + self.held.len();
        let mut out = Vec::with_capacity(REQUEST_HEADER_LEN + ids * OPERATION_ID_LEN);
        out.extend_from_slice(REQUEST_MAGIC);
        out.extend_from_slice(&(self.wanted.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.held.len() as u32).to_le_bytes());
        for id in self.wanted.iter().chain(&self.held) {
            out.extend_from_slice(id);
        }
        out
    }

    /// Decode a request from an untrusted caller. The declared counts are
    /// checked against the body before anything is allocated for them.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let (header, ids) = bytes
            .split_at_checked(REQUEST_HEADER_LEN)
            .ok_or_else(|| err("truncated history request"))?;
        if !header.starts_with(REQUEST_MAGIC) {
            return Err(err("not a tandem history request"));
        }
        let count = |at: usize| {
            u32::from_le_bytes(header[at..at + 4].try_into().expect("four count bytes")) as usize
        };
        let (wanted, held) = (count(4), count(8));
        let total = wanted.saturating_add(held);
        if total > MAX_REQUEST_IDS {
            return Err(err(format!(
                "history request names {total} ids; the limit is {MAX_REQUEST_IDS}"
            )));
        }
        let (ids, rest) = ids.as_chunks::<OPERATION_ID_LEN>();
        if ids.len() != total || !rest.is_empty() {
            return Err(err(format!(
                "history request declares {total} ids and has {} and {} bytes",
                ids.len(),
                rest.len()
            )));
        }
        let (wanted, held) = ids.split_at(wanted);
        Ok(Self {
            wanted: wanted.to_vec(),
            held: held.to_vec(),
        })
    }
}

pub fn push_header(out: &mut Vec<u8>) {
    out.extend_from_slice(RESPONSE_MAGIC);
}

/// A reader refuses a `record` over the limits.
pub fn push_record(out: &mut Vec<u8>, record: &HistoryRecord) {
    out.push(RECORD_OPERATION);
    push_part(out, &record.operation);
    push_part(out, record.view.as_deref().unwrap_or_default());
    out.extend_from_slice(&(record.commits.len() as u32).to_le_bytes());
    for (id, commit) in &record.commits {
        out.extend_from_slice(id);
        push_part(out, commit.as_deref().unwrap_or_default());
    }
}

pub fn push_end(out: &mut Vec<u8>, records: usize, more: bool) {
    out.push(RECORD_END);
    out.extend_from_slice(&(records as u32).to_le_bytes());
    out.push(u8::from(more));
}

#[derive(Debug, PartialEq, Eq)]
pub enum HistoryItem {
    Record(HistoryRecord),
    /// The valid end of the response.
    End {
        more: bool,
    },
}

/// Reads a response one record at a time.
pub struct HistoryReader<R> {
    input: R,
    records: usize,
    /// What the records took, their tags included.
    bytes: usize,
}

impl<R: Read> HistoryReader<R> {
    pub fn new(mut input: R) -> Result<Self, WireError> {
        if read_array(&mut input)? != *RESPONSE_MAGIC {
            return Err(err("not a tandem history stream"));
        }
        Ok(Self {
            input,
            records: 0,
            bytes: 0,
        })
    }

    /// The next record, or the end. Do not call it again after the end.
    pub fn next_item(&mut self) -> Result<HistoryItem, WireError> {
        match read_array(&mut self.input)? {
            [RECORD_OPERATION] => {
                if self.records == MAX_RESPONSE_RECORDS || self.bytes >= RESPONSE_BYTE_BUDGET {
                    return Err(err("the history stream goes on past its limit"));
                }
                self.records += 1;
                Ok(HistoryItem::Record(self.read_record()?))
            }
            [RECORD_END] => self.read_end(),
            [other] => Err(err(format!("unknown history stream record {other:#04x}"))),
        }
    }

    fn read_record(&mut self) -> Result<HistoryRecord, WireError> {
        let mut record = self.input.by_ref().take(MAX_RECORD_BYTES as u64);
        let operation = read_record_part(&mut record)?;
        let view = read_optional_part(&mut record)?;
        let count = read_u32(&mut record)? as usize;
        if count > MAX_RECORD_COMMITS {
            return Err(err(format!(
                "history record names {count} commits; the limit is {MAX_RECORD_COMMITS}"
            )));
        }
        // Grows with the commits that arrive, never with the declared count.
        let mut commits = Vec::new();
        for _ in 0..count {
            commits.push((read_array(&mut record)?, read_optional_part(&mut record)?));
        }
        self.bytes += 1 + MAX_RECORD_BYTES - record.limit() as usize;
        Ok(HistoryRecord {
            operation,
            view,
            commits,
        })
    }

    fn read_end(&mut self) -> Result<HistoryItem, WireError> {
        let declared = read_u32(&mut self.input)? as usize;
        if declared != self.records {
            return Err(err(format!(
                "history stream declares {declared} records but carried {}",
                self.records
            )));
        }
        let more = match read_array(&mut self.input)? {
            [0] => false,
            [1] => true,
            [other] => return Err(err(format!("history stream ends with {other:#04x}"))),
        };
        if !read_up_to(&mut self.input, 1)?.is_empty() {
            return Err(err("trailing bytes after the history stream"));
        }
        Ok(HistoryItem::End { more })
    }
}

/// A part can have what is left of its record.
fn read_record_part(record: &mut Take<impl Read>) -> Result<Vec<u8>, WireError> {
    let left = (record.limit() as usize).saturating_sub(LENGTH_BYTES);
    read_part(record, left, "a part")
}

fn read_optional_part(record: &mut Take<impl Read>) -> Result<Option<Vec<u8>>, WireError> {
    Ok(Some(read_record_part(record)?).filter(|part| !part.is_empty()))
}
