//! Both sides read this stream from an untrusted peer.

use std::io::Read;

use jj_tandem_protocol::history_stream::*;
use proptest::collection::vec;
use proptest::prelude::*;

fn ids(count: std::ops::Range<usize>) -> impl Strategy<Value = Vec<OperationKey>> {
    vec(any::<[u8; OPERATION_ID_LEN]>(), count)
}

fn record() -> impl Strategy<Value = HistoryRecord> {
    let data = |least| vec(any::<u8>(), least..100);
    let commits = vec((any::<CommitKey>(), proptest::option::of(data(1))), 0..4);
    (data(0), proptest::option::of(data(1)), commits).prop_map(|(operation, view, commits)| {
        HistoryRecord {
            operation,
            view,
            commits,
        }
    })
}

fn encode(records: &[HistoryRecord], more: bool) -> Vec<u8> {
    let mut out = Vec::new();
    push_header(&mut out);
    for record in records {
        push_record(&mut out, record);
    }
    push_end(&mut out, records.len(), more);
    out
}

fn read_all(input: impl Read) -> Result<(Vec<HistoryRecord>, bool), String> {
    let mut reader = HistoryReader::new(input).map_err(|error| error.0)?;
    let mut records = Vec::new();
    loop {
        match reader.next_item().map_err(|error| error.0)? {
            HistoryItem::Record(record) => records.push(record),
            HistoryItem::End { more } => return Ok((records, more)),
        }
    }
}

/// Delivers its input in small pieces, as a socket does.
struct Trickle<'a>(&'a [u8], usize);

impl Read for Trickle<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = self.1.min(out.len()).min(self.0.len());
        out[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(count)
    }
}

proptest! {
    #[test]
    fn a_request_round_trips(wanted in ids(0..20), held in ids(0..20)) {
        let request = HistoryRequest { wanted, held };
        let bytes = request.encode();
        prop_assert!(bytes.len() <= MAX_REQUEST_BYTES);
        prop_assert_eq!(HistoryRequest::decode(&bytes).unwrap(), request);
    }

    #[test]
    fn a_response_round_trips_however_it_is_delivered(
        records in vec(record(), 0..8),
        more in any::<bool>(),
        piece in 1usize..40,
    ) {
        let bytes = encode(&records, more);
        prop_assert_eq!(read_all(Trickle(&bytes, piece)).unwrap(), (records, more));
    }

    #[test]
    fn a_cut_or_extended_response_is_an_error(
        records in vec(record(), 0..4),
        cut in any::<prop::sample::Index>(),
    ) {
        let mut bytes = encode(&records, false);
        prop_assert!(read_all(&bytes[..cut.index(bytes.len())]).is_err());
        bytes.push(0);
        prop_assert!(read_all(&bytes[..]).is_err());
    }

    #[test]
    fn noise_is_never_a_panic(noise in vec(any::<u8>(), 0..200)) {
        let _ = HistoryRequest::decode(&noise);
        let _ = HistoryRequest::decode(&[b"TBHQ", &noise[..]].concat());
        let _ = read_all(&[b"TBHS", &noise[..]].concat()[..]);
    }
}

#[test]
fn a_request_is_checked_before_it_is_believed() {
    let request = |wanted: usize, held: usize| HistoryRequest {
        wanted: vec![[1; 64]; wanted],
        held: vec![[2; 64]; held],
    };
    let most = request(1, MAX_REQUEST_IDS - 1).encode();
    assert_eq!(most.len(), MAX_REQUEST_BYTES);
    assert!(HistoryRequest::decode(&most).is_ok());
    let error = |bytes: &[u8]| HistoryRequest::decode(bytes).unwrap_err().0;
    assert!(error(&request(1, MAX_REQUEST_IDS).encode()).contains("limit is 1024"));

    let good = request(1, 1).encode();
    assert!(error(&good[..11]).contains("truncated"));
    assert!(error(&good[..good.len() - 1]).contains("declares 2 ids"));
    assert!(error(&[&good[..], b"x"].concat()).contains("declares 2 ids"));
    assert!(error(&[b"TBOQ", &good[4..]].concat()).contains("not a tandem"));
    let mut huge = good;
    huge[4..12].copy_from_slice(&[0xff; 8]);
    assert!(error(&huge).contains("limit is 1024"));
}

#[test]
fn the_bytes_of_a_response_are_fixed() {
    let record = HistoryRecord {
        operation: b"op".to_vec(),
        view: None,
        commits: vec![([7; 20], Some(b"c".to_vec())), ([8; 20], None)],
    };
    let expected = [
        &b"TBHS\x00\x02\0\0\0op\0\0\0\0\x02\0\0\0"[..],
        &[7; 20],
        b"\x01\0\0\0c",
        &[8; 20],
        b"\0\0\0\0\xff\x01\0\0\0\x01",
    ]
    .concat();
    assert_eq!(encode(&[record], true), expected);
}

#[test]
fn a_response_that_lies_is_an_error() {
    let error = |body: &[u8]| read_all(&[b"TBHS", body].concat()[..]).unwrap_err();
    assert!(error(b"\x05").contains("unknown history stream record 0x05"));
    assert!(error(b"\xff\x01\0\0\0\0").contains("declares 1 records but carried 0"));
    assert!(error(b"\xff\0\0\0\0\x02").contains("ends with 0x02"));
    assert!(error(b"\xff\0\0\0\0\0x").contains("trailing"));
    // One byte over the limit is refused for its length. At the limit, the
    // body is what is missing.
    let part = |len: usize| [&b"\0"[..], &(len as u32).to_le_bytes()].concat();
    assert!(error(&part(MAX_RECORD_BYTES - 3)).contains("the limit is"));
    assert!(error(&part(MAX_RECORD_BYTES - 4)).contains("ended inside a part"));
    assert!(read_all(&b"TBOS"[..]).unwrap_err().contains("not a tandem"));
}

/// A record is in memory as a whole.
#[test]
fn a_record_has_a_limit_for_all_its_parts_together() {
    let record = |view: usize| HistoryRecord {
        operation: vec![1; MAX_RECORD_BYTES / 2],
        view: Some(vec![2; view]),
        commits: vec![([7; 20], Some(b"commit".to_vec()))],
    };
    let rest = MAX_RECORD_BYTES / 2 - RECORD_BASE_BYTES - COMMIT_BASE_BYTES - 6;
    let largest = [record(1), record(rest)];
    assert_eq!(
        read_all(&encode(&largest, false)[..]),
        Ok((largest.to_vec(), false))
    );
    let error = read_all(&encode(&[record(rest + 1)], false)[..]).unwrap_err();
    assert!(error.contains("the limit is 5"), "{error}");
}

/// The reader stops where the server stops.
#[test]
fn a_response_has_a_limit_for_its_records_and_their_bytes() {
    assert_eq!(
        (MAX_RESPONSE_RECORDS, RESPONSE_BYTE_BUDGET),
        (16_384, 33_554_432)
    );
    let empty = HistoryRecord::default();
    let most = vec![empty.clone(); MAX_RESPONSE_RECORDS];
    assert_eq!(read_all(&encode(&most, true)[..]), Ok((most.clone(), true)));
    let past = [&most[..], &[empty.clone()]].concat();
    let error = read_all(&encode(&past, true)[..]).unwrap_err();
    assert!(error.contains("past its limit"), "{error}");

    let first = |bytes: usize| HistoryRecord {
        operation: vec![1; bytes - 1 - RECORD_BASE_BYTES],
        ..Default::default()
    };
    let below = [first(RESPONSE_BYTE_BUDGET - 1), empty.clone()];
    assert_eq!(
        read_all(&encode(&below, false)[..]),
        Ok((below.to_vec(), false))
    );
    let full = encode(&[first(RESPONSE_BYTE_BUDGET), empty], false);
    assert!(read_all(&full[..]).unwrap_err().contains("past its limit"));
}

#[test]
fn a_record_with_too_many_commits_is_refused_before_the_first() {
    let mut bytes = b"TBHS\0".to_vec();
    bytes.extend([0; 8]); // no operation and no view
    let rest = [1; 20];
    for (count, unread) in [(MAX_RECORD_COMMITS as u32 + 1, 20), (u32::MAX, 20)] {
        let body = [&bytes[..], &count.to_le_bytes(), &rest].concat();
        let mut input = &body[..];
        let error = HistoryReader::new(&mut input).unwrap().next_item();
        assert!(error.unwrap_err().0.contains("the limit is 16384"));
        assert_eq!(input.len(), unread);
    }
    let record = HistoryRecord {
        commits: vec![([7; 20], None); MAX_RECORD_COMMITS],
        ..Default::default()
    };
    let most = [record];
    assert_eq!(
        read_all(&encode(&most, false)[..]),
        Ok((most.to_vec(), false))
    );
}
