//! The object stream is read by both sides from an untrusted peer, so the
//! properties here are about refusing bad frames as much as about carrying
//! good ones.

use std::io::Read;

use jj_tandem_protocol::object_stream::*;
use proptest::prelude::*;

fn key() -> impl Strategy<Value = ObjectKey> {
    (0usize..3, any::<[u8; OBJECT_ID_LEN]>()).prop_map(|(kind, id)| ObjectKey {
        kind: ObjectKind::ALL[kind],
        id,
    })
}

fn keys(count: std::ops::Range<usize>) -> impl Strategy<Value = Vec<ObjectKey>> {
    proptest::collection::hash_set(key(), count).prop_map(|keys| keys.into_iter().collect())
}

fn answer() -> impl Strategy<Value = Answer> {
    let data = || proptest::collection::vec(any::<u8>(), 0..200);
    prop_oneof![
        data().prop_map(Answer::Found),
        data().prop_map(Answer::NormalizedTree),
        Just(Answer::Missing),
        Just(Answer::Unavailable),
    ]
}

fn encode_response(answers: &[Answer]) -> Vec<u8> {
    let mut out = Vec::new();
    push_header(&mut out);
    for answer in answers {
        push_answer(&mut out, answer);
    }
    push_end(&mut out, answers.len());
    out
}

fn read_all(input: impl Read, requested: usize) -> Result<Vec<Answer>, String> {
    let mut reader = AnswerReader::new(input, requested).map_err(|e| e.0)?;
    let mut answers = Vec::new();
    while let Some(answer) = reader.next_answer().map_err(|e| e.0)? {
        answers.push(answer);
    }
    assert_eq!(reader.next_answer().unwrap(), None, "the end is final");
    Ok(answers)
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
    fn a_request_round_trips(keys in keys(0..64)) {
        prop_assert_eq!(decode_request(&encode_request(&keys)).unwrap(), keys);
    }

    #[test]
    fn a_response_round_trips_however_it_is_delivered(
        answers in proptest::collection::vec(answer(), 0..24),
        piece in 1usize..40,
        spare in 0usize..3,
    ) {
        let bytes = encode_response(&answers);
        let read = read_all(Trickle(&bytes, piece), answers.len() + spare).unwrap();
        prop_assert_eq!(read, answers);
    }

    #[test]
    fn every_truncated_or_extended_request_is_refused(
        keys in keys(1..8), cut in any::<prop::sample::Index>(), extra in 1usize..30,
    ) {
        let mut bytes = encode_request(&keys);
        prop_assert!(decode_request(&bytes[..cut.index(bytes.len())]).is_err());
        bytes.extend(std::iter::repeat_n(0, extra));
        prop_assert!(decode_request(&bytes).is_err());
    }

    #[test]
    fn every_truncated_or_extended_response_is_refused(
        answers in proptest::collection::vec(answer(), 0..8), cut in any::<prop::sample::Index>(),
    ) {
        let mut bytes = encode_response(&answers);
        prop_assert!(read_all(&bytes[..cut.index(bytes.len())], answers.len()).is_err());
        bytes.push(0);
        prop_assert!(read_all(&bytes[..], answers.len()).is_err());
    }

    #[test]
    fn a_response_may_not_answer_more_than_was_asked(
        answers in proptest::collection::vec(answer(), 1..8),
    ) {
        let bytes = encode_response(&answers);
        let error = read_all(&bytes[..], answers.len() - 1).unwrap_err();
        prop_assert!(error.contains("more ids than were requested"), "{}", error);
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = decode_request(&bytes);
        let _ = read_all(&bytes[..], 16);
        let _ = decode_request(&[b"TBOQ", &bytes[..]].concat());
        let _ = read_all(&[b"TBOS", &bytes[..]].concat()[..], 16);
    }
}

fn numbered_keys(count: usize) -> Vec<ObjectKey> {
    (0..count)
        .map(|number| {
            let mut id = [0; OBJECT_ID_LEN];
            id[..8].copy_from_slice(&(number as u64).to_le_bytes());
            ObjectKey {
                kind: ObjectKind::File,
                id,
            }
        })
        .collect()
}

#[test]
fn the_request_count_limit_is_exact() {
    let full = encode_request(&numbered_keys(MAX_REQUEST_OBJECTS));
    assert_eq!(full.len(), MAX_REQUEST_BYTES);
    assert_eq!(decode_request(&full).unwrap().len(), MAX_REQUEST_OBJECTS);

    let over = encode_request(&numbered_keys(MAX_REQUEST_OBJECTS + 1));
    assert!(decode_request(&over).unwrap_err().0.contains("the limit"));
}

#[test]
fn a_hostile_count_is_refused_from_the_header_alone() {
    let mut bytes = b"TBOQ".to_vec();
    bytes.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_request(&bytes).unwrap_err().0.contains("the limit"));
}

#[test]
fn duplicate_ids_are_refused_but_one_id_may_have_two_kinds() {
    let file = numbered_keys(1)[0];
    let symlink = ObjectKey {
        kind: ObjectKind::Symlink,
        ..file
    };
    assert_eq!(
        decode_request(&encode_request(&[file, symlink])).unwrap(),
        [file, symlink]
    );
    let error = decode_request(&encode_request(&[file, symlink, file])).unwrap_err();
    assert!(error.0.contains("twice"));
}

#[test]
fn only_walkable_kinds_can_be_requested() {
    let mut bytes = encode_request(&numbered_keys(1));
    for (kind, accepted) in [(0, false), (1, true), (2, true), (3, true), (4, false)] {
        bytes[8] = kind;
        assert_eq!(decode_request(&bytes).is_ok(), accepted, "kind {kind}");
    }
}

#[test]
fn kind_names_agree_with_the_rest_of_the_wire() {
    for kind in ObjectKind::ALL {
        assert_eq!(
            jj_tandem_protocol::wire::kind_name(kind.wire_kind()),
            Some(kind.name())
        );
        assert_eq!(ObjectKind::from_wire_kind(kind.wire_kind()), Some(kind));
    }
    assert!(ObjectKind::Tree < ObjectKind::File);
}

#[test]
fn a_hostile_object_length_is_refused_before_its_bytes_are_read() {
    let header = |len: usize| {
        let mut bytes = b"TBOS\0".to_vec();
        bytes.extend_from_slice(&(len as u32).to_le_bytes());
        bytes
    };
    let error = read_all(&header(MAX_OBJECT_BYTES + 1)[..], 1).unwrap_err();
    assert!(error.contains("the limit"), "{error}");
    // At the limit the length is legal, so what fails is the missing data.
    let error = read_all(&header(MAX_OBJECT_BYTES)[..], 1).unwrap_err();
    assert!(error.contains("ended inside an object"), "{error}");
}

#[test]
fn the_object_size_limit_is_exact_when_writing() {
    // Both sides of the wire depend on this number.
    assert_eq!(MAX_OBJECT_BYTES, 67_108_864);
    let mut data = vec![7; MAX_OBJECT_BYTES];
    let bytes = encode_response(&[Answer::Found(data.clone())]);
    assert_eq!(
        read_all(&bytes[..], 1).unwrap(),
        [Answer::Found(data.clone())]
    );
    let bytes = encode_response(&[Answer::NormalizedTree(data.clone())]);
    assert_eq!(
        read_all(&bytes[..], 1).unwrap(),
        [Answer::NormalizedTree(data.clone())]
    );
    data.push(7);
    for answer in [Answer::Found(data.clone()), Answer::NormalizedTree(data)] {
        let bytes = encode_response(&[answer]);
        assert_eq!(read_all(&bytes[..], 1).unwrap(), [Answer::Unavailable]);
    }
}

#[test]
fn an_end_marker_must_count_what_was_sent() {
    let mut bytes = Vec::new();
    push_header(&mut bytes);
    push_answer(&mut bytes, &Answer::Missing);
    push_end(&mut bytes, 2);
    let error = read_all(&bytes[..], 4).unwrap_err();
    assert!(error.contains("declares 2 answers"), "{error}");
}

#[test]
fn unknown_records_are_refused() {
    let error = read_all(&b"TBOS\x04"[..], 4).unwrap_err();
    assert!(error.contains("unknown object stream record"), "{error}");
}
