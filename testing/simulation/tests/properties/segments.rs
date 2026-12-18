//! Segment bundle properties: arbitrary entries survive a round trip, duplicates
//! resolve deterministically, and any single-bit corruption is rejected instead
//! of returned as data or panicking the reader.

use std::collections::BTreeMap;

use anyhow::Result;
use proptest::prelude::*;

use jj_tandem_storage::segments::{SegmentBuilder, SegmentEntry, SegmentReader};

type RawEntry = (u8, Vec<u8>, Vec<u8>);

fn key() -> impl Strategy<Value = (u8, Vec<u8>)> {
    prop_oneof![
        4 => (0u8..4u8, proptest::collection::vec(0u8..4u8, 1..3)),
        1 => (
            any::<u8>(),
            proptest::collection::vec(any::<u8>(), 1..25)
        ),
    ]
}

fn data() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => proptest::collection::vec(any::<u8>(), 0..513),
        1 => (any::<u8>(), 1usize..2049)
            .prop_map(|(byte, len)| vec![byte; len]),
        1 => (
            proptest::collection::vec(any::<u8>(), 1..17),
            4usize..257,
        )
            .prop_map(|(pattern, repeats)| {
                let mut out = Vec::with_capacity(pattern.len() * repeats);
                for _ in 0..repeats {
                    out.extend_from_slice(&pattern);
                }
                out
            }),
    ]
}

fn entries() -> impl Strategy<Value = Vec<RawEntry>> {
    (
        proptest::collection::vec(
            (key(), data()).prop_map(|((kind, id), bytes)| (kind, id, bytes)),
            0..17,
        ),
        proptest::option::of((0usize..17, data())),
    )
        .prop_map(|(mut entries, duplicate)| {
            if let Some((index, bytes)) = duplicate {
                if !entries.is_empty() {
                    let index = index % entries.len();
                    let (kind, id, _) = &entries[index];
                    entries.push((*kind, id.clone(), bytes));
                }
            }
            entries
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    })]

    #[test]
    fn segment_entries_round_trip_and_missing_keys_are_none(entries in entries()) {
        check_roundtrip(entries).expect("segment round trip");
    }

    #[test]
    fn segment_bit_flips_are_rejected_without_panicking(
        entries in entries(),
        region in 0u8..3u8,
        offset in any::<usize>(),
    ) {
        check_bit_flip(entries, region, offset).expect("corrupt segment handling");
    }
}

fn check_roundtrip(entries: Vec<RawEntry>) -> Result<()> {
    let mut builder = SegmentBuilder::new();
    let mut expected: BTreeMap<(u8, Vec<u8>), Vec<u8>> = BTreeMap::new();
    for (kind, id, data) in entries {
        builder.insert(kind, id.clone(), data.clone());
        expected.insert((kind, id), data);
    }

    anyhow::ensure!(
        builder.len() == expected.len(),
        "builder deduplicated {} entries instead of {}",
        builder.len(),
        expected.len()
    );
    let expected_raw_bytes: u64 = expected.values().map(|data| data.len() as u64).sum();
    anyhow::ensure!(
        builder.raw_bytes() == expected_raw_bytes,
        "builder reported {} raw bytes instead of {expected_raw_bytes}",
        builder.raw_bytes()
    );

    let (segment_id, bytes, raw_bytes) = builder.finish()?;
    anyhow::ensure!(
        raw_bytes == expected_raw_bytes,
        "finish reported {raw_bytes} raw bytes instead of {expected_raw_bytes}"
    );
    let reader = SegmentReader::open(bytes)?;
    anyhow::ensure!(
        reader.segment_id() == segment_id,
        "reader segment id did not match builder id"
    );
    anyhow::ensure!(
        reader.len() == expected.len(),
        "reader loaded {} entries instead of {}",
        reader.len(),
        expected.len()
    );

    for ((kind, id), data) in &expected {
        let actual = reader.get(*kind, id)?;
        anyhow::ensure!(
            actual.as_deref() == Some(data.as_slice()),
            "entry kind={kind} id={id:?} did not round-trip byte-identically"
        );
    }

    let expected_entries: Vec<SegmentEntry> = expected
        .iter()
        .map(|((kind, id), data)| SegmentEntry {
            kind: *kind,
            id: id.clone(),
            data: data.clone(),
        })
        .collect();
    let iterated = reader.iter_entries()?;
    anyhow::ensure!(
        iterated == expected_entries,
        "iter_entries did not match the sorted expected entries"
    );

    let keys: Vec<(u8, Vec<u8>)> = reader
        .iter_keys()
        .map(|(kind, id)| (kind, id.to_vec()))
        .collect();
    let expected_keys: Vec<(u8, Vec<u8>)> = expected.keys().cloned().collect();
    anyhow::ensure!(
        keys == expected_keys,
        "iter_keys did not match the sorted expected keys"
    );

    let mut missing_id = vec![b'!'; 8];
    while expected.contains_key(&(0u8, missing_id.clone())) {
        missing_id.push(0);
    }
    anyhow::ensure!(
        reader.get(0, &missing_id)?.is_none(),
        "a missing key must return Ok(None)"
    );
    if let Some((kind, id)) = expected.keys().next() {
        let other_kind = kind.wrapping_add(1);
        if !expected.contains_key(&(other_kind, id.clone())) {
            anyhow::ensure!(
                reader.get(other_kind, id)?.is_none(),
                "an existing id under another kind must return Ok(None)"
            );
        }
        let mut longer_id = id.clone();
        longer_id.push(0);
        while expected.contains_key(&(*kind, longer_id.clone())) {
            longer_id.push(0);
        }
        anyhow::ensure!(
            reader.get(*kind, &longer_id)?.is_none(),
            "a missing id extension must return Ok(None)"
        );
    }
    Ok(())
}

fn check_bit_flip(entries: Vec<RawEntry>, region: u8, offset: usize) -> Result<()> {
    let mut builder = SegmentBuilder::new();
    for (kind, id, data) in entries {
        builder.insert(kind, id, data);
    }
    let (_, mut bytes, _) = builder.finish()?;

    const HEADER_LEN: usize = 44;
    let index_offset = u64::from_le_bytes(
        bytes[12..20]
            .try_into()
            .expect("segment header index offset is 8 bytes"),
    ) as usize;
    let (start, len) = match region {
        0 => (0, HEADER_LEN),
        1 if index_offset > HEADER_LEN => (HEADER_LEN, index_offset - HEADER_LEN),
        _ => (index_offset, bytes.len() - index_offset),
    };
    let position = start + (offset % len);
    bytes[position] ^= 0xff;

    match SegmentReader::open(bytes) {
        Err(_) => Ok(()),
        Ok(reader) => {
            let keys: Vec<(u8, Vec<u8>)> = reader
                .iter_keys()
                .map(|(kind, id)| (kind, id.to_vec()))
                .collect();
            let mut rejected = false;
            for (kind, id) in &keys {
                if reader.get(*kind, id).is_err() {
                    rejected = true;
                    break;
                }
            }
            anyhow::ensure!(
                rejected,
                "bit flip at byte {position} (region {region}) was not rejected"
            );
            Ok(())
        }
    }
}
