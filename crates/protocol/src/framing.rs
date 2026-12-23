//! What the two stream codecs share: reading from an untrusted peer without
//! believing a length before its bytes are there.

use std::io::Read;

use crate::wire::WireError;

/// The bytes of the length before a part.
pub(crate) const LENGTH_BYTES: usize = 4;

pub(crate) fn err(message: impl Into<String>) -> WireError {
    WireError(message.into())
}

pub(crate) fn push_part(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Read a length and that many bytes. `what` names them in an error.
pub(crate) fn read_part(
    input: &mut impl Read,
    limit: usize,
    what: &str,
) -> Result<Vec<u8>, WireError> {
    let len = read_u32(input)? as usize;
    if len > limit {
        return Err(err(format!(
            "the stream declares {len} bytes for {what}; the limit is {limit}"
        )));
    }
    let data = read_up_to(input, len)?;
    if data.len() != len {
        return Err(err(format!("the stream ended inside {what}")));
    }
    Ok(data)
}

/// Read until `limit` bytes or the end of input. The buffer grows with the
/// bytes that arrive, never with the length somebody declared.
pub(crate) fn read_up_to(input: &mut impl Read, limit: usize) -> Result<Vec<u8>, WireError> {
    let mut data = Vec::new();
    input
        .take(limit as u64)
        .read_to_end(&mut data)
        .map_err(|error| err(format!("read the stream: {error}")))?;
    Ok(data)
}

pub(crate) fn read_u32(input: &mut impl Read) -> Result<u32, WireError> {
    read_array(input).map(u32::from_le_bytes)
}

pub(crate) fn read_array<const N: usize>(input: &mut impl Read) -> Result<[u8; N], WireError> {
    let mut bytes = [0; N];
    input
        .read_exact(&mut bytes)
        .map_err(|error| err(format!("the stream ended early: {error}")))?;
    Ok(bytes)
}
