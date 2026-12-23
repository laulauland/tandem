//! WAL entry and index object formats for the bucket.
//!
//! One publish = one immutable WAL entry, keyed by the operation id, holding
//! the operation, its view, and the blobs that arrived since the previous
//! publish. The op-heads set is one index object, updated by compare-and-swap.
//!
//! On blob attribution: the blob list of an entry is "everything written to the
//! server since the last publish", not "everything this operation introduced".
//! The three client store traits each hold their own connection, so there is no
//! session to attribute blobs to, and under concurrency one agent's entry can
//! carry another agent's not-yet-published blobs. That is intentional. The
//! invariant is that every blob reachable from a published head is durable in
//! the bucket before that head's index write is acknowledged — not a one-to-one
//! mapping between operations and the blobs they introduce. Blobs are
//! content-addressed, so a duplicate write is a no-op.
//!
//! The framing is hand-rolled rather than borrowed from the transport: this is
//! a storage format that outlives the wire protocol.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ─── Bucket keys ──────────────────────────────────────────────────────────────

/// The single compare-and-swapped object naming the current op heads.
pub const INDEX_KEY: &str = "index/heads.json";

/// Key of the immutable WAL entry for an operation.
pub fn wal_key(op_hex: &str) -> String {
    format!("wal/{op_hex}")
}

// ─── WAL entry ────────────────────────────────────────────────────────────────

pub const MAGIC: &[u8; 8] = b"TDMWAL\0\x01";
pub const MAGIC_V2: &[u8; 8] = b"TDMWAL\0\x02";

const MAX_UNCOMPRESSED_WAL_BYTES: usize = 128 * 1024 * 1024;
const CHECKSUM_LEN: usize = 16;
const V2_HEADER_LEN: usize = MAGIC_V2.len() + CHECKSUM_LEN + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordKind {
    Operation,
    View,
    File,
    Tree,
    Commit,
    Symlink,
}

impl RecordKind {
    fn tag(self) -> u8 {
        match self {
            RecordKind::Operation => 1,
            RecordKind::View => 2,
            RecordKind::File => 3,
            RecordKind::Tree => 4,
            RecordKind::Commit => 5,
            RecordKind::Symlink => 6,
        }
    }

    fn from_tag(tag: u8) -> Result<Self> {
        Ok(match tag {
            1 => RecordKind::Operation,
            2 => RecordKind::View,
            3 => RecordKind::File,
            4 => RecordKind::Tree,
            5 => RecordKind::Commit,
            6 => RecordKind::Symlink,
            other => bail!("unknown WAL record kind: {other}"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecord {
    pub kind: RecordKind,
    pub id: Vec<u8>,
    pub data: Vec<u8>,
}

/// One publish, as it is stored in the bucket.
///
/// Records are kept in write order — blobs first, then the view, then the
/// operation — so replaying them writes dependencies before dependents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalEntry {
    pub op_id: Vec<u8>,
    pub parents: Vec<Vec<u8>>,
    pub records: Vec<WalRecord>,
}

impl WalEntry {
    /// Exact encoded size, checked before allocating the output buffer.
    pub fn encoded_len(&self) -> Result<usize> {
        fn framed(total: &mut usize, bytes: &[u8]) -> Result<()> {
            u32::try_from(bytes.len()).context("byte field is too large for WAL framing")?;
            let framed_len = 4usize
                .checked_add(bytes.len())
                .context("WAL encoded size overflow")?;
            *total = total
                .checked_add(framed_len)
                .context("WAL encoded size overflow")?;
            Ok(())
        }
        u32::try_from(self.parents.len()).context("too many WAL parents")?;
        u32::try_from(self.records.len()).context("too many WAL records")?;
        let mut total = MAGIC.len();
        framed(&mut total, &self.op_id)?;
        total = total.checked_add(4).context("WAL encoded size overflow")?;
        for parent in &self.parents {
            framed(&mut total, parent)?;
        }
        total = total.checked_add(4).context("WAL encoded size overflow")?;
        for record in &self.records {
            total = total.checked_add(1).context("WAL encoded size overflow")?;
            framed(&mut total, &record.id)?;
            framed(&mut total, &record.data)?;
        }
        Ok(total)
    }

    /// Fails rather than truncating when a count or a payload does not fit the
    /// 32-bit framing. A silently truncated length would write an entry that
    /// decodes into different bytes than it was given — corruption that only
    /// shows up on replay.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.encoded_len()?);
        out.extend_from_slice(MAGIC);
        push_bytes(&mut out, &self.op_id)?;
        push_u32(&mut out, self.parents.len())?;
        for parent in &self.parents {
            push_bytes(&mut out, parent)?;
        }
        push_u32(&mut out, self.records.len())?;
        for record in &self.records {
            out.push(record.kind.tag());
            push_bytes(&mut out, &record.id)?;
            push_bytes(&mut out, &record.data)?;
        }
        Ok(out)
    }

    /// Encode as a v2 entry: a zstd-compressed v1 payload, prefixed with a
    /// header carrying a checksum and the uncompressed length.
    pub fn encode_compressed(&self) -> Result<Vec<u8>> {
        let v1 = self.encode()?;
        if v1.len() > MAX_UNCOMPRESSED_WAL_BYTES {
            bail!("WAL entry exceeds maximum uncompressed size");
        }
        let checksum = blake2b_128(&v1);
        let compressed = zstd::bulk::compress(&v1, 3).context("compress WAL entry")?;
        let raw_len = u32::try_from(v1.len()).context("WAL entry length overflow")?;
        let mut out = Vec::with_capacity(V2_HEADER_LEN + compressed.len());
        out.extend_from_slice(MAGIC_V2);
        out.extend_from_slice(&checksum);
        out.extend_from_slice(&raw_len.to_be_bytes());
        out.extend_from_slice(&compressed);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(MAGIC_V2) {
            Self::decode_v2(bytes)
        } else if bytes.starts_with(MAGIC) {
            Self::decode_v1(bytes)
        } else {
            bail!("not a tandem WAL entry (bad magic)");
        }
    }

    fn decode_v2(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < V2_HEADER_LEN {
            bail!("WAL v2 entry truncated");
        }
        let stored_checksum = &bytes[MAGIC_V2.len()..MAGIC_V2.len() + CHECKSUM_LEN];
        let len_start = MAGIC_V2.len() + CHECKSUM_LEN;
        let raw_len = u32::from_be_bytes([
            bytes[len_start],
            bytes[len_start + 1],
            bytes[len_start + 2],
            bytes[len_start + 3],
        ]) as usize;
        // Check the claimed length before decompressing so a hostile frame
        // cannot make the decompressor reserve an unbounded buffer.
        if raw_len > MAX_UNCOMPRESSED_WAL_BYTES {
            bail!("WAL v2 entry exceeds maximum uncompressed size");
        }
        let compressed = &bytes[V2_HEADER_LEN..];
        // Bulk decompression accepts concatenated frames, including empty
        // frames that do not change the decoded length or checksum.
        if zstd::zstd_safe::find_frame_compressed_size(compressed) != Ok(compressed.len()) {
            bail!("WAL v2 entry must contain exactly one complete zstd frame");
        }
        let raw = zstd::bulk::decompress(compressed, raw_len).context("decompress WAL entry")?;
        if raw.len() != raw_len {
            bail!("WAL v2 uncompressed length mismatch");
        }
        if blake2b_128(&raw) != *stored_checksum {
            bail!("WAL v2 checksum mismatch");
        }
        Self::decode_v1(&raw)
    }

    fn decode_v1(bytes: &[u8]) -> Result<Self> {
        let mut cursor = Cursor { bytes, pos: 0 };
        let magic = cursor.take(MAGIC.len())?;
        if magic != MAGIC {
            bail!("not a tandem WAL entry (bad magic)");
        }
        let op_id = cursor.take_bytes()?.to_vec();
        // Counts come off the wire, so they are only a hint until the bytes
        // behind them are read: reserve against what is actually there.
        let parent_count = cursor.take_u32()?;
        let mut parents = Vec::with_capacity(cursor.plausible_count(parent_count));
        for _ in 0..parent_count {
            parents.push(cursor.take_bytes()?.to_vec());
        }
        let record_count = cursor.take_u32()?;
        let mut records = Vec::with_capacity(cursor.plausible_count(record_count));
        for _ in 0..record_count {
            let kind = RecordKind::from_tag(cursor.take_u8()?)?;
            let id = cursor.take_bytes()?.to_vec();
            let data = cursor.take_bytes()?.to_vec();
            records.push(WalRecord { kind, id, data });
        }
        if cursor.pos != bytes.len() {
            bail!("trailing bytes after WAL entry");
        }
        Ok(Self {
            op_id,
            parents,
            records,
        })
    }
}

fn blake2b_128(bytes: &[u8]) -> [u8; CHECKSUM_LEN] {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; CHECKSUM_LEN];
    out.copy_from_slice(&digest[..CHECKSUM_LEN]);
    out
}

fn push_u32(out: &mut Vec<u8>, value: usize) -> Result<()> {
    let value = u32::try_from(value)
        .map_err(|_| anyhow!("WAL entry field does not fit 32-bit framing: {value}"))?;
    out.extend_from_slice(&value.to_be_bytes());
    Ok(())
}

fn push_bytes(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    push_u32(out, value.len())?;
    out.extend_from_slice(value);
    Ok(())
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| anyhow!("WAL entry length overflow"))?;
        if end > self.bytes.len() {
            bail!("WAL entry truncated");
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn take_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn take_u32(&mut self) -> Result<usize> {
        let raw = self.take(4)?;
        Ok(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize)
    }

    fn take_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.take_u32()?;
        self.take(len)
    }

    /// An allocation hint that a corrupt or hostile count cannot inflate: every
    /// item costs at least a length prefix, so no more items can follow than
    /// there are quarter-words left in the buffer.
    fn plausible_count(&self, claimed: usize) -> usize {
        let remaining = self.bytes.len().saturating_sub(self.pos);
        claimed.min(remaining / 4)
    }
}

// ─── Index object ─────────────────────────────────────────────────────────────

/// The bucket's view of the repository: which operations are heads, at which
/// CAS version, and which workspace points at which operation.
///
/// The field names mirror `.jj/repo/tandem/heads.json` so the wire protocol's
/// `version` keeps its meaning on both sides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexObject {
    pub version: u64,
    #[serde(default)]
    pub op_heads: Vec<String>,
    #[serde(default)]
    pub workspace_heads: BTreeMap<String, String>,
}

impl IndexObject {
    pub fn encode(&self) -> Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).context("encode index object")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("decode index object")
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The 32-bit framing is a hard limit, not a truncation point.
    ///
    /// The rest of the framing properties live in `crates/wal/tests/wal.rs`,
    /// where they are generated. This one stays here because it reaches a
    /// private function: a record id of `u32::MAX + 1` bytes cannot be framed,
    /// and building one is not worth 4 GiB of RAM.
    #[test]
    fn a_field_too_large_for_the_framing_is_an_error() {
        let mut lengths = Vec::new();
        assert!(push_u32(&mut lengths, u32::MAX as usize + 1).is_err());
        assert!(push_u32(&mut lengths, u32::MAX as usize).is_ok());
    }

    #[test]
    fn encoded_size_is_known_before_the_output_is_allocated() {
        let entry = WalEntry {
            op_id: vec![1; 64],
            parents: vec![vec![2; 64]],
            records: vec![WalRecord {
                kind: RecordKind::File,
                id: vec![3; 20],
                data: vec![0, 255, 10],
            }],
        };
        assert_eq!(entry.encoded_len().unwrap(), entry.encode().unwrap().len());
    }
}
