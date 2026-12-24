//! Immutable zstd-compressed CAS segment bundles (`TDMSEG\0\x01`).
//!
//! A segment stores content-addressed objects sorted by `(kind, id)` so lookups
//! use binary search and the whole bundle is one self-verifying object.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

pub const SEGMENT_MAGIC: &[u8; 8] = b"TDMSEG\0\x01";

const HEADER_LEN: usize = 44;
const MAX_RAW_LEN: usize = 128 * 1024 * 1024;
const MIN_INDEX_ENTRY_LEN: usize = 1 + 4 + 8 + 4 + 4 + 16;
const ZSTD_LEVEL: i32 = 3;
/// What a segment holds before its last object. A reader gets a segment as a
/// whole, and a writer has it in memory.
const FULL_RAW_LEN: u64 = 16 * 1024 * 1024;
const FULL_COUNT: usize = 50_000;

pub fn segment_key(segment_id: &str) -> String {
    format!("segments/{segment_id}.seg")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentEntry {
    pub kind: u8,
    pub id: Vec<u8>,
    pub data: Vec<u8>,
}

fn blake2b_128(data: &[u8]) -> [u8; 16] {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// The first half of a Blake2b-512 digest, which names the immutable files.
pub fn blake2b_256_hex(data: &[u8]) -> String {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in &digest[..32] {
        write!(&mut out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

#[derive(Default)]
pub struct SegmentBuilder {
    entries: BTreeMap<(u8, Vec<u8>), Vec<u8>>,
    raw_bytes: u64,
}

impl SegmentBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, kind: u8, id: Vec<u8>, data: Vec<u8>) {
        self.raw_bytes += data.len() as u64;
        if let Some(old) = self.entries.insert((kind, id), data) {
            self.raw_bytes -= old.len() as u64;
        }
    }

    pub fn contains(&self, kind: u8, id: &[u8]) -> bool {
        self.entries.contains_key(&(kind, id.to_vec()))
    }

    /// The kind and the id of each object.
    pub fn keys(&self) -> impl Iterator<Item = &(u8, Vec<u8>)> {
        self.entries.keys()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether further objects belong in another segment.
    pub fn is_full(&self) -> bool {
        self.raw_bytes >= FULL_RAW_LEN || self.entries.len() >= FULL_COUNT
    }

    pub fn finish(self) -> Result<(String, Vec<u8>, u64)> {
        let raw_bytes = self.raw_bytes;
        let entry_count =
            u32::try_from(self.entries.len()).context("segment has too many entries")?;
        let mut bytes = vec![0u8; HEADER_LEN];
        let mut raw_index = Vec::new();

        for ((kind, id), data) in self.entries {
            let id_len = u32::try_from(id.len()).context("segment entry id is too long")?;
            let raw_len = u32::try_from(data.len()).context("segment entry data is too long")?;
            if data.len() > MAX_RAW_LEN {
                bail!("segment entry data exceeds {MAX_RAW_LEN} bytes");
            }
            let checksum = blake2b_128(&data);
            let compressed =
                zstd::bulk::compress(&data, ZSTD_LEVEL).context("compress segment entry")?;
            let compressed_len =
                u32::try_from(compressed.len()).context("compressed segment entry is too long")?;
            let offset = u64::try_from(bytes.len()).context("segment offset overflow")?;
            bytes.extend_from_slice(&compressed);

            raw_index.push(kind);
            raw_index.extend_from_slice(&id_len.to_le_bytes());
            raw_index.extend_from_slice(&id);
            raw_index.extend_from_slice(&offset.to_le_bytes());
            raw_index.extend_from_slice(&compressed_len.to_le_bytes());
            raw_index.extend_from_slice(&raw_len.to_le_bytes());
            raw_index.extend_from_slice(&checksum);
        }

        if raw_index.len() > MAX_RAW_LEN {
            bail!("segment index exceeds {MAX_RAW_LEN} bytes");
        }
        let index_raw_len = u32::try_from(raw_index.len()).context("segment index is too long")?;
        let index_checksum = blake2b_128(&raw_index);
        let compressed_index =
            zstd::bulk::compress(&raw_index, ZSTD_LEVEL).context("compress segment index")?;
        let index_zstd_len = u32::try_from(compressed_index.len())
            .context("compressed segment index is too long")?;
        let index_offset = u64::try_from(bytes.len()).context("segment index offset overflow")?;
        bytes.extend_from_slice(&compressed_index);

        bytes[0..8].copy_from_slice(SEGMENT_MAGIC);
        bytes[8..12].copy_from_slice(&entry_count.to_le_bytes());
        bytes[12..20].copy_from_slice(&index_offset.to_le_bytes());
        bytes[20..24].copy_from_slice(&index_raw_len.to_le_bytes());
        bytes[24..28].copy_from_slice(&index_zstd_len.to_le_bytes());
        bytes[28..44].copy_from_slice(&index_checksum);

        let segment_id = blake2b_256_hex(&bytes);
        Ok((segment_id, bytes, raw_bytes))
    }
}

#[derive(Debug)]
pub(crate) struct IndexEntry {
    kind: u8,
    id: Vec<u8>,
    offset: u64,
    compressed_len: u32,
    raw_len: u32,
    checksum: [u8; 16],
    /// Somebody has checked that the object is the one that the ID names.
    is_checked: AtomicBool,
}

impl IndexEntry {
    pub(crate) fn is_checked(&self) -> bool {
        self.is_checked.load(Ordering::Relaxed)
    }

    pub(crate) fn set_checked(&self) {
        self.is_checked.store(true, Ordering::Relaxed);
    }

    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    pub(crate) fn compressed_len(&self) -> usize {
        self.compressed_len as usize
    }

    /// The object, from the contents of the whole segment.
    pub(crate) fn read_from(&self, segment: &[u8]) -> Result<Vec<u8>> {
        let offset = usize::try_from(self.offset).context("segment offset overflow")?;
        let end = offset
            .checked_add(self.compressed_len())
            .context("segment entry bounds overflow")?;
        let compressed = segment.get(offset..end);
        self.decode(compressed.context("segment entry bounds outside file")?)
    }

    pub(crate) fn decode(&self, compressed: &[u8]) -> Result<Vec<u8>> {
        let kind = self.kind;
        let raw = zstd::bulk::decompress(compressed, self.raw_len as usize)
            .with_context(|| format!("decompress segment entry kind={kind}"))?;
        if raw.len() != self.raw_len as usize {
            bail!(
                "segment entry decompressed to {} bytes, expected {}",
                raw.len(),
                self.raw_len
            );
        }
        if blake2b_128(&raw) != self.checksum {
            bail!("segment entry checksum mismatch for kind={kind}");
        }
        Ok(raw)
    }
}

/// Where each object of a segment is.
pub(crate) struct SegmentIndex(Vec<IndexEntry>);

impl SegmentIndex {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn find(&self, kind: u8, id: &[u8]) -> Option<&IndexEntry> {
        Some(self.at(self.position(kind, id)?))
    }

    pub(crate) fn position(&self, kind: u8, id: &[u8]) -> Option<usize> {
        let wanted = (kind, id);
        self.0
            .binary_search_by(|entry| (entry.kind, entry.id.as_slice()).cmp(&wanted))
            .ok()
    }

    pub(crate) fn at(&self, position: usize) -> &IndexEntry {
        &self.0[position]
    }
}

pub struct SegmentReader {
    bytes: Vec<u8>,
    index: SegmentIndex,
    segment_id: String,
}

impl SegmentReader {
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            bail!("segment is truncated: header is shorter than {HEADER_LEN} bytes");
        }
        if &bytes[0..8] != SEGMENT_MAGIC {
            bail!("bad segment magic");
        }

        let entry_count = read_u32(&bytes, 8)? as usize;
        let index_offset = read_u64(&bytes, 12)?;
        let index_raw_len = read_u32(&bytes, 20)? as usize;
        let index_zstd_len = read_u32(&bytes, 24)? as usize;
        let index_checksum: [u8; 16] = bytes[28..44]
            .try_into()
            .expect("header slice is exactly 16 bytes");

        if index_raw_len > MAX_RAW_LEN {
            bail!("segment index raw length {index_raw_len} exceeds {MAX_RAW_LEN} bytes");
        }
        let index_offset_usize =
            usize::try_from(index_offset).context("segment index offset does not fit in usize")?;
        if index_offset_usize < HEADER_LEN {
            bail!("segment index overlaps header");
        }
        let expected_end = index_offset_usize
            .checked_add(index_zstd_len)
            .context("segment index length overflow")?;
        if expected_end != bytes.len() {
            bail!(
                "segment index bounds mismatch: header says end {expected_end}, file has {} bytes",
                bytes.len()
            );
        }
        if entry_count > index_raw_len / MIN_INDEX_ENTRY_LEN {
            bail!("segment entry count {entry_count} exceeds index capacity");
        }

        let compressed_index = &bytes[index_offset_usize..];
        let raw_index = zstd::bulk::decompress(compressed_index, index_raw_len)
            .context("decompress segment index")?;
        if raw_index.len() != index_raw_len {
            bail!(
                "segment index decompressed to {} bytes, expected {index_raw_len}",
                raw_index.len()
            );
        }
        if blake2b_128(&raw_index) != index_checksum {
            bail!("segment index checksum mismatch");
        }

        let mut entries = Vec::with_capacity(entry_count);
        let mut cursor = 0usize;
        for _ in 0..entry_count {
            let kind = *raw_index
                .get(cursor)
                .ok_or_else(|| anyhow::anyhow!("segment index truncated"))?;
            cursor += 1;
            let id_len = read_u32(&raw_index, cursor)? as usize;
            cursor += 4;
            let id_end = cursor
                .checked_add(id_len)
                .ok_or_else(|| anyhow::anyhow!("segment index id length overflow"))?;
            if id_end > raw_index.len() {
                bail!("segment index truncated in id");
            }
            let id = raw_index[cursor..id_end].to_vec();
            cursor = id_end;
            let offset = read_u64(&raw_index, cursor)?;
            cursor += 8;
            let compressed_len = read_u32(&raw_index, cursor)?;
            cursor += 4;
            let raw_len = read_u32(&raw_index, cursor)?;
            cursor += 4;
            let checksum: [u8; 16] = raw_index
                .get(cursor..cursor + 16)
                .ok_or_else(|| anyhow::anyhow!("segment index truncated in checksum"))?
                .try_into()
                .expect("checksum slice is exactly 16 bytes");
            cursor += 16;

            if raw_len as usize > MAX_RAW_LEN {
                bail!("segment entry raw length {raw_len} exceeds {MAX_RAW_LEN} bytes");
            }
            if offset < HEADER_LEN as u64 {
                bail!("segment entry offset {offset} overlaps header");
            }
            let entry_end = offset
                .checked_add(compressed_len as u64)
                .ok_or_else(|| anyhow::anyhow!("segment entry bounds overflow"))?;
            if entry_end > index_offset {
                bail!("segment entry [{offset}, {entry_end}) overlaps index at {index_offset}");
            }
            if let Some(previous) = entries.last() {
                let previous: &IndexEntry = previous;
                if (previous.kind, previous.id.as_slice()) >= (kind, id.as_slice()) {
                    bail!("segment index is not strictly sorted by (kind, id)");
                }
            }
            entries.push(IndexEntry {
                kind,
                id,
                offset,
                compressed_len,
                raw_len,
                checksum,
                is_checked: AtomicBool::new(false),
            });
        }
        if cursor != raw_index.len() {
            bail!(
                "segment index has {} trailing bytes",
                raw_index.len() - cursor
            );
        }

        let segment_id = blake2b_256_hex(&bytes);
        Ok(Self {
            bytes,
            index: SegmentIndex(entries),
            segment_id,
        })
    }

    pub(crate) fn into_parts(self) -> (Vec<u8>, SegmentIndex) {
        (self.bytes, self.index)
    }

    pub fn len(&self) -> usize {
        self.index.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.0.is_empty()
    }

    pub fn segment_id(&self) -> &str {
        &self.segment_id
    }

    pub fn get(&self, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        let entry = self.index.find(kind, id);
        entry.map(|entry| entry.read_from(&self.bytes)).transpose()
    }

    pub fn iter_keys(&self) -> impl Iterator<Item = (u8, &[u8])> {
        self.index
            .0
            .iter()
            .map(|entry| (entry.kind, entry.id.as_slice()))
    }

    pub fn iter_entries(&self) -> Result<Vec<SegmentEntry>> {
        let mut out = Vec::with_capacity(self.index.0.len());
        for entry in &self.index.0 {
            let data = self
                .get(entry.kind, &entry.id)?
                .ok_or_else(|| anyhow::anyhow!("segment index entry missing during iteration"))?;
            out.push(SegmentEntry {
                kind: entry.kind,
                id: entry.id.clone(),
                data,
            });
        }
        Ok(out)
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow::anyhow!("segment truncated at offset {offset}"))?;
    Ok(u32::from_le_bytes(
        slice.try_into().expect("slice is 4 bytes"),
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow::anyhow!("segment truncated at offset {offset}"))?;
    Ok(u64::from_le_bytes(
        slice.try_into().expect("slice is 8 bytes"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_segment() -> (String, Vec<u8>) {
        let mut builder = SegmentBuilder::new();
        builder.insert(1, b"beta".to_vec(), b"second".to_vec());
        builder.insert(1, b"alpha".to_vec(), b"first".to_vec());
        builder.insert(2, b"alpha".to_vec(), b"third".to_vec());
        let (id, bytes, _) = builder.finish().unwrap();
        (id, bytes)
    }

    #[test]
    fn segment_key_formats_expected_path() {
        assert_eq!(segment_key("abc123"), "segments/abc123.seg");
    }

    #[test]
    fn round_trips_multiple_kinds_and_ids() {
        let mut builder = SegmentBuilder::new();
        assert!(builder.is_empty());
        let payloads = [
            (1u8, b"alpha".to_vec(), b"first".to_vec()),
            (1, b"beta".to_vec(), b"second".to_vec()),
            (2, b"alpha".to_vec(), b"third".to_vec()),
            (255, b"".to_vec(), b"empty id".to_vec()),
        ];
        let mut expected_raw = 0u64;
        for (kind, id, data) in &payloads {
            expected_raw += data.len() as u64;
            builder.insert(*kind, id.clone(), data.clone());
        }
        assert_eq!(builder.len(), 4);
        assert_eq!(builder.raw_bytes, expected_raw);

        let (id, bytes, raw_bytes) = builder.finish().unwrap();
        assert_eq!(raw_bytes, expected_raw);
        assert_eq!(id.len(), 64);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(&bytes[0..8], SEGMENT_MAGIC);

        let reader = SegmentReader::open(bytes).unwrap();
        assert_eq!(reader.len(), 4);
        assert!(!reader.is_empty());
        assert_eq!(reader.segment_id(), id);
        for (kind, object_id, data) in &payloads {
            assert_eq!(
                reader.get(*kind, object_id).unwrap().as_deref(),
                Some(data.as_slice())
            );
        }
        let entries = reader.iter_entries().unwrap();
        assert_eq!(
            entries,
            payloads
                .iter()
                .map(|(kind, id, data)| SegmentEntry {
                    kind: *kind,
                    id: id.clone(),
                    data: data.clone(),
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(reader.into_parts().1.len(), 4);
    }

    #[test]
    fn deduplicates_and_sorts_entries() {
        let mut builder = SegmentBuilder::new();
        builder.insert(2, b"z".to_vec(), b"old".to_vec());
        builder.insert(1, b"b".to_vec(), b"b-data".to_vec());
        builder.insert(2, b"z".to_vec(), b"new".to_vec());
        builder.insert(1, b"a".to_vec(), b"a-data".to_vec());
        assert_eq!(builder.len(), 3);
        assert_eq!(builder.raw_bytes, 6 + 6 + 3);

        let (_id, bytes, _) = builder.finish().unwrap();
        let reader = SegmentReader::open(bytes).unwrap();
        assert_eq!(
            reader.iter_keys().collect::<Vec<_>>(),
            vec![(1u8, b"a".as_slice()), (1, b"b"), (2, b"z")]
        );
        assert_eq!(reader.get(2, b"z").unwrap().unwrap(), b"new");
    }

    #[test]
    fn a_segment_is_full_by_size_or_by_count() {
        let half = vec![7; FULL_RAW_LEN as usize / 2];
        let mut builder = SegmentBuilder::new();
        builder.insert(1, b"a".to_vec(), half.clone());
        builder.insert(1, b"b".to_vec(), half[1..].to_vec());
        assert!(!builder.is_full());
        // The same object again takes no more room.
        builder.insert(1, b"b".to_vec(), half[1..].to_vec());
        assert!(!builder.is_full());
        builder.insert(1, b"b".to_vec(), half);
        assert!(builder.is_full());

        let mut builder = SegmentBuilder::new();
        for number in 1..FULL_COUNT {
            builder.insert(1, number.to_le_bytes().to_vec(), Vec::new());
        }
        assert!(!builder.is_full());
        builder.insert(2, Vec::new(), Vec::new());
        assert!(builder.is_full());
    }

    #[test]
    fn binary_search_hits_and_misses() {
        let (_id, bytes) = sample_segment();
        let reader = SegmentReader::open(bytes).unwrap();
        assert_eq!(reader.get(1, b"alpha").unwrap().unwrap(), b"first");
        assert_eq!(reader.get(1, b"beta").unwrap().unwrap(), b"second");
        assert_eq!(reader.get(2, b"alpha").unwrap().unwrap(), b"third");
        assert!(reader.get(1, b"missing").unwrap().is_none());
        assert!(reader.get(3, b"alpha").unwrap().is_none());
    }

    #[test]
    fn empty_segment_round_trips() {
        let builder = SegmentBuilder::new();
        assert!(builder.is_empty());
        let (_id, bytes, raw_bytes) = builder.finish().unwrap();
        assert_eq!(raw_bytes, 0);
        let reader = SegmentReader::open(bytes).unwrap();
        assert!(reader.is_empty());
        assert_eq!(reader.len(), 0);
        assert!(reader.get(1, b"anything").unwrap().is_none());
        assert!(reader.iter_entries().unwrap().is_empty());
    }

    #[test]
    fn compresses_repetitive_data() {
        let payload = vec![b'a'; 64 * 1024];
        let mut builder = SegmentBuilder::new();
        builder.insert(1, b"big".to_vec(), payload.clone());
        let (id, bytes, raw_bytes) = builder.finish().unwrap();
        assert_eq!(raw_bytes, payload.len() as u64);
        assert!(
            bytes.len() < payload.len() / 4,
            "segment was {} bytes for {} raw bytes",
            bytes.len(),
            payload.len()
        );
        let reader = SegmentReader::open(bytes).unwrap();
        assert_eq!(reader.segment_id(), id);
        assert_eq!(reader.get(1, b"big").unwrap().unwrap(), payload);
    }

    #[test]
    fn corrupt_payload_byte_fails_integrity_check() {
        let (_id, mut bytes) = sample_segment();
        // The payload area starts right after the 44-byte header.
        let payload_index = HEADER_LEN + 2;
        bytes[payload_index] ^= 0xff;
        let reader = SegmentReader::open(bytes).unwrap();
        let result = reader.get(1, b"alpha");
        assert!(result.is_err(), "corrupt payload must not be returned");
    }

    #[test]
    fn corrupt_index_fails_to_open() {
        let (_id, mut bytes) = sample_segment();
        let index_offset = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
        bytes[index_offset] ^= 0x55;
        assert!(SegmentReader::open(bytes).is_err());
    }

    #[test]
    fn truncated_or_oversized_segments_are_rejected() {
        let (_id, bytes) = sample_segment();

        let mut short_header = bytes.clone();
        short_header.truncate(HEADER_LEN - 1);
        assert!(SegmentReader::open(short_header).is_err());

        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(SegmentReader::open(truncated).is_err());

        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(SegmentReader::open(trailing).is_err());

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 1;
        assert!(SegmentReader::open(bad_magic).is_err());

        let mut oversized_index = bytes.clone();
        let too_large = (MAX_RAW_LEN as u32) + 1;
        oversized_index[20..24].copy_from_slice(&too_large.to_le_bytes());
        assert!(SegmentReader::open(oversized_index).is_err());

        let mut bad_header_index_offset = bytes;
        bad_header_index_offset[12..20].copy_from_slice(&0u64.to_le_bytes());
        assert!(SegmentReader::open(bad_header_index_offset).is_err());
    }
}
