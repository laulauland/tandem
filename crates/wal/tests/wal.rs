//! The WAL framing: what the durable log is written in.
//!
//! This is the one format tandem reads back from storage it does not control,
//! so it is the one format where "arbitrary bytes" is a realistic input. Two
//! properties matter. Anything encoded decodes to itself, or the log is a lie.
//! And anything else is an error — not a panic, and not a reservation the
//! length field asked for and the file could never fill.

use std::collections::BTreeMap;

use jj_tandem_wal::{wal_key, IndexObject, RecordKind, WalEntry, WalRecord, MAGIC, MAGIC_V2};
use proptest::prelude::*;

fn record_kind() -> impl Strategy<Value = RecordKind> {
    prop_oneof![
        Just(RecordKind::File),
        Just(RecordKind::Symlink),
        Just(RecordKind::Tree),
        Just(RecordKind::Commit),
        Just(RecordKind::View),
        Just(RecordKind::Operation),
    ]
}

fn wal_record() -> impl Strategy<Value = WalRecord> {
    (
        record_kind(),
        proptest::collection::vec(any::<u8>(), 0..40),
        proptest::collection::vec(any::<u8>(), 0..2048),
    )
        .prop_map(|(kind, id, data)| WalRecord { kind, id, data })
}

fn wal_entry() -> impl Strategy<Value = WalEntry> {
    (
        proptest::collection::vec(any::<u8>(), 0..64),
        proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..64), 0..4),
        proptest::collection::vec(wal_record(), 0..8),
    )
        .prop_map(|(op_id, parents, records)| WalEntry {
            op_id,
            parents,
            records,
        })
}

proptest! {
    #[test]
    fn a_wal_entry_decodes_to_itself(entry in wal_entry()) {
        let encoded = entry.encode().expect("encode");
        prop_assert_eq!(WalEntry::decode(&encoded).expect("decode"), entry);
    }

    /// v2 entries round-trip, and v1 entries keep decoding identically
    /// alongside them.
    #[test]
    fn a_compressed_wal_entry_decodes_to_itself(entry in wal_entry()) {
        let v1 = entry.encode().expect("encode v1");
        let v2 = entry.encode_compressed().expect("encode v2");
        prop_assert!(v1.starts_with(MAGIC));
        prop_assert!(v2.starts_with(MAGIC_V2));
        prop_assert_eq!(WalEntry::decode(&v1).expect("decode v1"), entry.clone());
        prop_assert_eq!(WalEntry::decode(&v2).expect("decode v2"), entry);
    }

    /// A v2 frame truncated anywhere, including inside its header, is
    /// rejected.
    #[test]
    fn a_truncated_compressed_entry_is_rejected(
        entry in wal_entry(),
        cut in 0.0f64..1.0,
    ) {
        let encoded = entry.encode_compressed().expect("encode");
        let keep = (encoded.len() as f64 * cut) as usize;
        prop_assume!(keep < encoded.len());
        prop_assert!(WalEntry::decode(&encoded[..keep]).is_err());
    }

    /// Arbitrary compressed payloads behind a v2 magic never panic. The
    /// claimed length is kept small so random frames do not reserve the
    /// maximum allowed buffer.
    #[test]
    fn plausible_v2_frames_never_panic(
        checksum in proptest::collection::vec(any::<u8>(), 16),
        raw_len in 0u32..4096,
        compressed in proptest::collection::vec(any::<u8>(), 0..512),
    ) {
        let mut frame = MAGIC_V2.to_vec();
        frame.extend_from_slice(&checksum);
        frame.extend_from_slice(&raw_len.to_be_bytes());
        frame.extend_from_slice(&compressed);
        let _ = WalEntry::decode(&frame);
    }

    /// Arbitrary bytes are an error. Never a panic, and never an allocation
    /// the input only claimed to justify.
    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = WalEntry::decode(&bytes);
    }

    /// The same, for bytes that got the magic right. Random noise almost never
    /// reaches the length fields; these always do.
    #[test]
    fn plausible_frames_never_panic(tail in proptest::collection::vec(any::<u8>(), 0..512)) {
        let mut frame = MAGIC.to_vec();
        frame.extend_from_slice(&tail);
        let _ = WalEntry::decode(&frame);
    }

    /// A truncated entry is rejected, whatever it was truncated in the middle
    /// of. Silently returning the prefix would replay half an operation.
    #[test]
    fn a_truncated_entry_is_rejected(
        entry in wal_entry(),
        cut in 0.0f64..1.0,
    ) {
        let encoded = entry.encode().expect("encode");
        let keep = (encoded.len() as f64 * cut) as usize;
        prop_assume!(keep < encoded.len());
        prop_assert!(WalEntry::decode(&encoded[..keep]).is_err());
    }

    /// Trailing bytes are rejected too: an entry that ignored them would let
    /// a corrupt file decode as a valid one.
    #[test]
    fn trailing_bytes_are_rejected(
        entry in wal_entry(),
        tail in proptest::collection::vec(any::<u8>(), 1..16),
    ) {
        let mut encoded = entry.encode().expect("encode");
        encoded.extend_from_slice(&tail);
        prop_assert!(WalEntry::decode(&encoded).is_err());
    }

    #[test]
    fn an_index_object_decodes_to_itself(
        version in any::<u64>(),
        op_heads in proptest::collection::vec("[0-9a-f]{0,64}", 0..6),
        workspaces in proptest::collection::vec(("[a-z]{1,10}", "[0-9a-f]{0,64}"), 0..6),
    ) {
        let index = IndexObject {
            version,
            op_heads,
            workspace_heads: workspaces.into_iter().collect::<BTreeMap<_, _>>(),
        };
        let encoded = index.encode().expect("encode");
        prop_assert_eq!(IndexObject::decode(&encoded).expect("decode"), index);
    }

    /// Arbitrary JSON-shaped bytes are an error, not a panic.
    #[test]
    fn an_arbitrary_index_object_never_panics(
        bytes in proptest::collection::vec(any::<u8>(), 0..256),
    ) {
        let _ = IndexObject::decode(&bytes);
    }

}

/// A count read off the wire must not be trusted as an allocation size. The
/// generated cases above cannot reach four billion; this one names it.
#[test]
fn a_claimed_count_is_not_an_allocation() {
    let mut hostile = MAGIC.to_vec();
    hostile.extend_from_slice(&0u32.to_be_bytes()); // empty op id
    hostile.extend_from_slice(&u32::MAX.to_be_bytes()); // "four billion parents"
    assert!(WalEntry::decode(&hostile).is_err());

    let mut hostile_records = MAGIC.to_vec();
    hostile_records.extend_from_slice(&0u32.to_be_bytes());
    hostile_records.extend_from_slice(&0u32.to_be_bytes());
    hostile_records.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(WalEntry::decode(&hostile_records).is_err());
}

#[test]
fn wrong_magic_is_rejected() {
    let entry = WalEntry {
        op_id: vec![1],
        parents: Vec::new(),
        records: Vec::new(),
    };
    let mut encoded = entry.encode().expect("encode");
    encoded[0] = b'X';
    assert!(WalEntry::decode(&encoded).is_err());
}

/// Older objects, written before the workspace map existed, still parse.
#[test]
fn a_partial_index_object_still_parses() {
    let minimal = IndexObject::decode(br#"{"version":3}"#).expect("decode");
    assert_eq!(minimal.version, 3);
    assert!(minimal.op_heads.is_empty());
    assert!(minimal.workspace_heads.is_empty());
}

#[test]
fn a_wal_key_is_the_operation_id() {
    assert_eq!(wal_key("deadbeef"), "wal/deadbeef");
}

fn complex_entry() -> WalEntry {
    WalEntry {
        op_id: (0..64).map(|i| i as u8).collect(),
        parents: (0..3)
            .map(|p| (0..64).map(|i| (i * 7 + p) as u8).collect())
            .collect(),
        records: (0..6)
            .map(|r| WalRecord {
                kind: match r % 6 {
                    0 => RecordKind::Operation,
                    1 => RecordKind::View,
                    2 => RecordKind::File,
                    3 => RecordKind::Tree,
                    4 => RecordKind::Commit,
                    _ => RecordKind::Symlink,
                },
                id: (0..32).map(|i| (i * 11 + r) as u8).collect(),
                data: (0..4096).map(|i| (i * 13 + r * 17) as u8).collect(),
            })
            .collect(),
    }
}

#[test]
fn complex_entries_round_trip_in_v1_and_v2() {
    let entry = complex_entry();
    let v1 = entry.encode().expect("encode v1");
    let v2 = entry.encode_compressed().expect("encode v2");
    assert_eq!(WalEntry::decode(&v1).expect("decode v1"), entry);
    assert_eq!(WalEntry::decode(&v2).expect("decode v2"), entry);
}

#[test]
fn repetitive_payloads_compress_significantly() {
    let entry = WalEntry {
        op_id: vec![0x11; 64],
        parents: vec![vec![0x22; 64]],
        records: (0..8)
            .map(|i| WalRecord {
                kind: RecordKind::File,
                id: vec![i as u8; 32],
                data: vec![b'a'; 32 * 1024],
            })
            .collect(),
    };
    let v1 = entry.encode().expect("encode v1");
    let v2 = entry.encode_compressed().expect("encode v2");
    assert_eq!(WalEntry::decode(&v1).expect("decode v1"), entry);
    assert_eq!(WalEntry::decode(&v2).expect("decode v2"), entry);
    assert!(
        v2.len() * 8 < v1.len(),
        "compressed {} bytes vs uncompressed {} bytes",
        v2.len(),
        v1.len()
    );
}

#[test]
fn corrupted_compressed_frames_are_rejected() {
    let entry = complex_entry();
    let encoded = entry.encode_compressed().expect("encode v2");

    // Flip a bit in the checksum.
    for index in [MAGIC_V2.len(), MAGIC_V2.len() + 15] {
        let mut bad = encoded.clone();
        bad[index] ^= 0x01;
        assert!(WalEntry::decode(&bad).is_err());
    }

    // Flip a bit in the compressed payload, at its start and its end.
    for index in [28, 28 + (encoded.len() - 28) / 2, encoded.len() - 1] {
        let mut bad = encoded.clone();
        bad[index] ^= 0x01;
        assert!(WalEntry::decode(&bad).is_err());
    }
}

#[test]
fn hostile_v2_lengths_are_rejected_before_allocating() {
    let entry = complex_entry();
    let valid = entry.encode_compressed().expect("encode v2");
    let compressed = &valid[28..];

    for raw_len in [u32::MAX, 128 * 1024 * 1024 + 1] {
        let mut hostile = MAGIC_V2.to_vec();
        hostile.extend_from_slice(&valid[MAGIC_V2.len()..28 - 4]);
        hostile.extend_from_slice(&raw_len.to_be_bytes());
        hostile.extend_from_slice(compressed);
        assert!(WalEntry::decode(&hostile).is_err());
    }
}

#[test]
fn v2_length_mismatch_is_rejected() {
    let entry = complex_entry();
    let valid = entry.encode_compressed().expect("encode v2");
    let checksum = &valid[MAGIC_V2.len()..MAGIC_V2.len() + 16];
    let compressed = &valid[28..];

    for wrong_len in [0u32, 1, (valid_raw_len(&entry) + 1) as u32] {
        let mut frame = MAGIC_V2.to_vec();
        frame.extend_from_slice(checksum);
        frame.extend_from_slice(&wrong_len.to_be_bytes());
        frame.extend_from_slice(compressed);
        assert!(WalEntry::decode(&frame).is_err());
    }
}

fn valid_raw_len(entry: &WalEntry) -> usize {
    entry.encode().expect("encode v1").len()
}

#[test]
fn compressed_entry_rejects_a_trailing_empty_frame() {
    let mut encoded = complex_entry().encode_compressed().unwrap();
    encoded.extend_from_slice(&zstd::bulk::compress(b"", 3).unwrap());
    assert!(WalEntry::decode(&encoded).is_err());
}
